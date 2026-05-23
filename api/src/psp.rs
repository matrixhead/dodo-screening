// HTTP client for the mock PSP.
//
// Two design choices worth flagging:
//
// * Tight 5s timeout (see DESIGN.md §3(b)). The /pay handler treats `Timeout`
//   and `NetworkError` identically: leave the attempt `pending`, leave the
//   invoice `processing`, return 202. We never flip processing→open on a
//   non-definitive PSP outcome.
//
// * The `Idempotency-Key` header sent to the PSP is the **payment_attempt id**,
//   not the client-supplied key. Our idempotency is tenant-scoped
//   (UNIQUE business_id, idempotency_key); the PSP's keyspace is global. Using
//   attempt_id keeps them decoupled — two tenants reusing the same client key
//   don't collide on the PSP — while still making the reconciler's replay safe
//   (same attempt_id ⇒ same cached PSP response).

use std::time::Duration;

use reqwest::{Client, StatusCode};
use serde::Deserialize;
use serde_json::json;

#[derive(Clone)]
pub struct PspClient {
    http: Client,
    base_url: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PspOutcome {
    /// Terminal: PSP accepted and confirmed the charge.
    Succeeded { psp_ref: String },
    /// Terminal: PSP rejected (e.g. `insufficient_funds`, `card_declined`).
    Failed { code: String },
    /// Non-terminal: PSP has the same idempotency key in flight (HTTP 409).
    /// The reconciler will pick this up later.
    InFlight,
    /// Non-terminal: local HTTP timeout. State of the charge is unknown.
    Timeout,
    /// Non-terminal: 5xx or transport error. State of the charge is unknown.
    NetworkError(String),
}

#[derive(Deserialize)]
struct PspResponse {
    status: Option<String>,
    psp_ref: Option<String>,
    code: Option<String>,
}

impl PspClient {
    pub fn new(base_url: String, timeout: Duration) -> anyhow::Result<Self> {
        let http = Client::builder().timeout(timeout).build()?;
        Ok(Self { http, base_url })
    }

    pub async fn charge(
        &self,
        amount_cents: i64,
        card_token: &str,
        idempotency_key: &str,
    ) -> PspOutcome {
        let url = format!("{}/charge", self.base_url);

        let send = self
            .http
            .post(&url)
            .header("idempotency-key", idempotency_key)
            .json(&json!({
                "amount_cents": amount_cents,
                "card_token": card_token,
            }))
            .send()
            .await;

        let resp = match send {
            Ok(r) => r,
            Err(e) => {
                if e.is_timeout() {
                    tracing::warn!(url = %url, "psp call timed out");
                    return PspOutcome::Timeout;
                }
                tracing::warn!(error = %e, url = %url, "psp transport error");
                return PspOutcome::NetworkError(e.to_string());
            }
        };

        // 409 means the PSP has our idempotency key in flight. Treat as
        // non-terminal — the reconciler will replay later.
        if resp.status() == StatusCode::CONFLICT {
            return PspOutcome::InFlight;
        }
        if !resp.status().is_success() {
            let status = resp.status();
            tracing::warn!(%status, "psp non-success response");
            return PspOutcome::NetworkError(format!("psp http {status}"));
        }

        let body = match resp.json::<PspResponse>().await {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(error = %e, "psp body parse failed");
                return PspOutcome::NetworkError(format!("psp body parse: {e}"));
            }
        };

        match body.status.as_deref() {
            Some("succeeded") => match body.psp_ref {
                Some(psp_ref) => PspOutcome::Succeeded { psp_ref },
                None => PspOutcome::NetworkError("succeeded without psp_ref".into()),
            },
            Some("failed") => PspOutcome::Failed {
                code: body.code.unwrap_or_else(|| "unknown".into()),
            },
            other => PspOutcome::NetworkError(format!("unexpected psp status: {other:?}")),
        }
    }
}
