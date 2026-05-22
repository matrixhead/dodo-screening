// Webhook delivery worker — in-process background task.
//
// Polls webhook_deliveries for pending rows whose next_attempt_at has elapsed,
// signs the payload with the endpoint's HMAC secret, POSTs it, and updates the
// row based on the outcome. Backoff is exponential with full jitter, capped at
// 12h, with a hard ceiling of 8 attempts before flipping to failed_permanently.
//
// See DESIGN.md §4 for the signing scheme, retry policy, and worker shape.

use std::time::Duration;

use chrono::Utc;
use hmac::{Hmac, Mac};
use rand::Rng;
use reqwest::Client;
use sha2::Sha256;
use sqlx::PgPool;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::AppState;

type HmacSha256 = Hmac<Sha256>;

#[derive(Clone, Copy)]
pub struct WorkerConfig {
    pub tick: Duration,
    pub batch_size: i64,
    pub request_timeout: Duration,
    pub max_attempts: i32,
    pub backoff_base: Duration,
    pub backoff_cap: Duration,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            tick: Duration::from_secs(5),
            batch_size: 50,
            request_timeout: Duration::from_secs(10),
            max_attempts: 8,
            // base × 2^(attempts-1), capped — total budget ≈ 24h across 8 tries
            // when jitter samples near the upper bound.
            backoff_base: Duration::from_secs(60),
            backoff_cap: Duration::from_secs(12 * 3600),
        }
    }
}

pub fn spawn(state: AppState, config: WorkerConfig) -> JoinHandle<()> {
    tokio::spawn(async move {
        tracing::info!(
            tick_secs = config.tick.as_secs(),
            max_attempts = config.max_attempts,
            request_timeout_secs = config.request_timeout.as_secs(),
            "webhook worker started"
        );
        loop {
            tokio::time::sleep(config.tick).await;
            match run_once(&state, config).await {
                Ok(0) => {}
                Ok(n) => tracing::debug!(processed = n, "webhook worker tick"),
                Err(e) => tracing::error!(error = %e, "webhook worker tick failed"),
            }
        }
    })
}

#[derive(sqlx::FromRow)]
struct DeliveryRow {
    id: Uuid,
    event_type: String,
    payload: serde_json::Value,
    attempts: i32,
    url: String,
    signing_secret: String,
}

pub async fn run_once(state: &AppState, config: WorkerConfig) -> sqlx::Result<usize> {
    // One client per tick. reqwest::Client is Arc-internally; cheap to build.
    let http = Client::builder()
        .timeout(config.request_timeout)
        .build()
        .expect("reqwest client builder");

    let rows: Vec<DeliveryRow> = sqlx::query_as(
        "SELECT d.id, d.event_type, d.payload, d.attempts, e.url, e.signing_secret
         FROM webhook_deliveries d
         JOIN webhook_endpoints e ON e.id = d.endpoint_id
         WHERE d.status = 'pending' AND d.next_attempt_at <= now()
         ORDER BY d.next_attempt_at
         LIMIT $1",
    )
    .bind(config.batch_size)
    .fetch_all(&state.db)
    .await?;

    let total = rows.len();
    for row in rows {
        deliver_one(&state.db, &http, &config, row).await;
    }
    Ok(total)
}

async fn deliver_one(db: &PgPool, http: &Client, config: &WorkerConfig, row: DeliveryRow) {
    let timestamp = Utc::now().timestamp();
    let body_bytes = match serde_json::to_vec(&row.payload) {
        Ok(b) => b,
        Err(e) => {
            tracing::error!(delivery_id = %row.id, error = %e, "payload serialize failed");
            return;
        }
    };

    let signature = sign(&row.signing_secret, timestamp, &body_bytes);

    let result = http
        .post(&row.url)
        .header("content-type", "application/json")
        .header("Webhook-Timestamp", timestamp.to_string())
        .header("Webhook-Signature", signature)
        .header("Webhook-Event-Id", row.id.to_string())
        .body(body_bytes)
        .send()
        .await;

    let succeeded = match &result {
        Ok(r) if r.status().is_success() => true,
        Ok(r) => {
            tracing::warn!(
                delivery_id = %row.id,
                url = %row.url,
                status = %r.status(),
                "webhook non-2xx"
            );
            false
        }
        Err(e) => {
            tracing::warn!(
                delivery_id = %row.id,
                url = %row.url,
                error = %e,
                "webhook transport error"
            );
            false
        }
    };

    let new_attempts = row.attempts + 1;

    let update = if succeeded {
        sqlx::query(
            "UPDATE webhook_deliveries
             SET status = 'succeeded', attempts = $1
             WHERE id = $2 AND status = 'pending'",
        )
        .bind(new_attempts)
        .bind(row.id)
        .execute(db)
        .await
    } else if new_attempts >= config.max_attempts {
        tracing::warn!(
            delivery_id = %row.id,
            url = %row.url,
            event_type = %row.event_type,
            attempts = new_attempts,
            "webhook failed_permanently — operator-visible only"
        );
        sqlx::query(
            "UPDATE webhook_deliveries
             SET status = 'failed_permanently', attempts = $1
             WHERE id = $2 AND status = 'pending'",
        )
        .bind(new_attempts)
        .bind(row.id)
        .execute(db)
        .await
    } else {
        let delay_secs = compute_backoff(new_attempts, config.backoff_base, config.backoff_cap)
            .as_secs() as i32;
        sqlx::query(
            "UPDATE webhook_deliveries
             SET attempts = $1,
                 next_attempt_at = now() + make_interval(secs => $2)
             WHERE id = $3 AND status = 'pending'",
        )
        .bind(new_attempts)
        .bind(delay_secs)
        .bind(row.id)
        .execute(db)
        .await
    };

    if let Err(e) = update {
        tracing::error!(delivery_id = %row.id, error = %e, "webhook delivery update failed");
    }
}

/// HMAC-SHA256 over `"{timestamp}.{body}"`, hex-encoded. See DESIGN.md §4.
fn sign(secret: &str, timestamp: i64, body: &[u8]) -> String {
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key length");
    mac.update(format!("{timestamp}.").as_bytes());
    mac.update(body);
    hex::encode(mac.finalize().into_bytes())
}

/// Exponential backoff with full jitter (Marc Brooker / AWS variant):
///   delay = uniform(0, min(cap, base × 2^(attempts-1)))
///
/// `base == 0` returns ZERO — tests use this to drive retries without waiting.
fn compute_backoff(attempts: i32, base: Duration, cap: Duration) -> Duration {
    if base.is_zero() {
        return Duration::ZERO;
    }
    let base_secs = base.as_secs();
    let cap_secs = cap.as_secs().max(1);
    let shift = (attempts as u32).saturating_sub(1);
    let exp = base_secs
        .checked_shl(shift)
        .unwrap_or(cap_secs)
        .min(cap_secs);
    let upper = exp.max(1);
    let jitter = rand::thread_rng().gen_range(0..=upper);
    Duration::from_secs(jitter)
}

#[cfg(test)]
pub(crate) fn sign_for_test(secret: &str, timestamp: i64, body: &[u8]) -> String {
    sign(secret, timestamp, body)
}
