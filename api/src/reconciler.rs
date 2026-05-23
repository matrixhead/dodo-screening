// Reconciler — in-process background task.
//
// Picks up pending payment_attempts that are old enough that the sync
// handler must have given up (timeout / network error / 409 in-flight), and
// replays the PSP call with the same Idempotency-Key. The PSP's idempotency
// cache returns the original result, so we either settle terminally or stay
// pending (for next tick).
//
// Concurrency safety with the sync handler comes from settle_terminal's
// status-conditional UPDATEs: whichever path settles first wins, the other
// no-ops cleanly. See DESIGN.md §2.

use std::time::Duration;

use sqlx::PgPool;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::{
    handlers::{settle_terminal, Terminal},
    psp::{PspClient, PspOutcome},
    AppState,
};

#[derive(Clone, Copy)]
pub struct ReconcilerConfig {
    /// How often the loop wakes up.
    pub tick: Duration,
    /// Only attempts older than this are picked up. Must be >= PSP sync
    /// timeout so the sync handler can't still be racing us.
    pub min_age: Duration,
    /// Max attempts processed per tick.
    pub batch_size: i64,
}

impl Default for ReconcilerConfig {
    fn default() -> Self {
        Self {
            tick: Duration::from_secs(10),
            min_age: Duration::from_secs(10),
            batch_size: 50,
        }
    }
}

/// Spawn the reconciler loop. Returns the JoinHandle; in production we just
/// drop it and let the task live until process exit.
pub fn spawn(state: AppState, config: ReconcilerConfig) -> JoinHandle<()> {
    tokio::spawn(async move {
        tracing::info!(
            tick_secs = config.tick.as_secs(),
            min_age_secs = config.min_age.as_secs(),
            batch_size = config.batch_size,
            "reconciler started"
        );
        loop {
            tokio::time::sleep(config.tick).await;
            match run_once(&state, config).await {
                Ok(0) => {}
                Ok(n) => tracing::debug!(processed = n, "reconciler tick"),
                Err(e) => tracing::error!(error = %e, "reconciler tick failed"),
            }
        }
    })
}

#[derive(sqlx::FromRow)]
struct PendingAttempt {
    id: Uuid,
    invoice_id: Uuid,
    business_id: Uuid,
    card_token: String,
    total_cents: i64,
}

/// Run one tick of the reconciler. Exposed for tests so we don't have to
/// sleep through the live `spawn` loop.
pub async fn run_once(state: &AppState, config: ReconcilerConfig) -> sqlx::Result<usize> {
    let min_age_secs: i32 = config.min_age.as_secs().min(i32::MAX as u64) as i32;

    let pending: Vec<PendingAttempt> = sqlx::query_as(
        "SELECT pa.id, pa.invoice_id, pa.business_id,
                pa.card_token, i.total_cents
         FROM payment_attempts pa
         JOIN invoices i ON i.id = pa.invoice_id
         WHERE pa.status = 'pending'
           AND pa.created_at < now() - make_interval(secs => $1)
         ORDER BY pa.created_at
         LIMIT $2",
    )
    .bind(min_age_secs)
    .bind(config.batch_size)
    .fetch_all(&state.db)
    .await?;

    let total = pending.len();
    for p in pending {
        replay_one(&state.db, &state.psp, &p).await;
    }
    Ok(total)
}

async fn replay_one(db: &PgPool, psp: &PspClient, p: &PendingAttempt) {
    // PSP key = attempt_id (same as the sync /pay path; see handlers.rs).
    // Replay safety hinges on this matching what the sync path sent: the PSP
    // returns its cached response keyed by attempt_id, so we never double-charge.
    let psp_idem = p.id.to_string();
    let outcome = psp
        .charge(p.total_cents, &p.card_token, &psp_idem)
        .await;

    let terminal = match outcome {
        PspOutcome::Succeeded { psp_ref } => Terminal::Succeeded { psp_ref },
        PspOutcome::Failed { code } => Terminal::Failed { code },
        PspOutcome::InFlight | PspOutcome::Timeout | PspOutcome::NetworkError(_) => {
            // Non-terminal — leave state as-is. Next tick will retry.
            tracing::debug!(
                attempt_id = %p.id,
                outcome = ?outcome,
                "reconciler: still non-terminal"
            );
            return;
        }
    };

    if let Err(e) = settle_terminal(db, p.business_id, p.invoice_id, p.id, &terminal).await {
        // RowNotFound here means the sync handler (or a prior tick) already
        // won the race and settled this attempt. That's expected, not a bug.
        match e {
            sqlx::Error::RowNotFound => {
                tracing::debug!(attempt_id = %p.id, "reconciler: attempt already settled");
            }
            other => {
                tracing::warn!(attempt_id = %p.id, error = %other, "reconciler: settle failed");
            }
        }
    }
}
