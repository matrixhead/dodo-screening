// Mock Payment Service Provider.
//
// Single endpoint: POST /charge. Outcome is driven entirely by the card_token
// string in the request body — see the table below or the assignment spec.
//
// We also honor an Idempotency-Key header (an extension over the assignment
// spec, called out in DESIGN.md §2). With a key, retries deduplicate against
// the original call: the same (committed) response is returned on replay, and
// retries that arrive while the original is still in flight get 409 +
// Retry-After. Without a key, every call runs from scratch.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

#[derive(Clone)]
struct AppState {
    // (idempotency_key) -> Entry. In-memory only; restart clears it.
    idempotency: Arc<Mutex<HashMap<String, Entry>>>,
}

enum Entry {
    InFlight,
    Completed { status: StatusCode, body: Value },
}

#[derive(Deserialize)]
struct ChargeRequest {
    #[allow(dead_code)] // accepted but unused — the mock decides on token alone.
    amount_cents: i64,
    card_token: String,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "mock_psp=info".into()),
        )
        .init();

    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4000);

    let app = build_app();

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    tracing::info!(%addr, "mock-psp listening");
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

fn build_app() -> Router {
    let state = AppState {
        idempotency: Arc::new(Mutex::new(HashMap::new())),
    };
    Router::new()
        .route("/health", get(health))
        .route("/charge", post(charge))
        .with_state(state)
}

async fn health() -> impl IntoResponse {
    (StatusCode::OK, Json(json!({"status": "ok"})))
}

async fn charge(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<ChargeRequest>,
) -> axum::response::Response {
    let key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    // No key: run inline, no idempotency tracking.
    let Some(k) = key else {
        let (status, body) = process_charge(&req.card_token).await;
        return (status, Json(body)).into_response();
    };

    // Idempotency check + reservation. Lock is held only across a hashmap
    // op; we never await while holding it.
    let waiter = {
        let mut map = state.idempotency.lock().unwrap();
        match map.get(&k) {
            Some(Entry::InFlight) => {
                return (
                    StatusCode::CONFLICT,
                    [("retry-after", "2")],
                    Json(json!({
                        "error": "in_flight",
                        "message": "previous request with this idempotency key is still processing"
                    })),
                )
                    .into_response();
            }
            Some(Entry::Completed { status, body }) => {
                return (*status, Json(body.clone())).into_response();
            }
            None => {
                // Reserve and spawn the work on a detached task. A real PSP
                // doesn't lose state if the client hangs up mid-charge, so
                // we run process_charge to completion regardless of whether
                // this request handler is still around to observe the result.
                map.insert(k.clone(), Entry::InFlight);
                let (tx, rx) = tokio::sync::oneshot::channel();
                let map_arc = state.idempotency.clone();
                let token = req.card_token.clone();
                let k_task = k.clone();
                tokio::spawn(async move {
                    let (status, body) = process_charge(&token).await;
                    {
                        let mut map = map_arc.lock().unwrap();
                        if status.is_success() {
                            map.insert(
                                k_task,
                                Entry::Completed {
                                    status,
                                    body: body.clone(),
                                },
                            );
                        } else {
                            // Non-2xx (e.g. tok_network_error) → don't cache;
                            // client is free to retry.
                            map.remove(&k_task);
                        }
                    }
                    let _ = tx.send((status, body));
                });
                rx
            }
        }
    };

    match waiter.await {
        Ok((status, body)) => (status, Json(body)).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "charge task dropped"})),
        )
            .into_response(),
    }
}

// Token table (from assignment spec):
//   tok_success            → 200 succeeded after ~100ms
//   tok_insufficient_funds → 200 failed/insufficient_funds after ~100ms
//   tok_card_declined      → 200 failed/card_declined after ~100ms
//   tok_timeout            → 200 succeeded after 30s
//   tok_network_error      → 500
async fn process_charge(token: &str) -> (StatusCode, Value) {
    match token {
        "tok_success" => {
            tokio::time::sleep(Duration::from_millis(100)).await;
            (
                StatusCode::OK,
                json!({"status": "succeeded", "psp_ref": Uuid::new_v4()}),
            )
        }
        "tok_insufficient_funds" => {
            tokio::time::sleep(Duration::from_millis(100)).await;
            (
                StatusCode::OK,
                json!({"status": "failed", "code": "insufficient_funds"}),
            )
        }
        "tok_card_declined" => {
            tokio::time::sleep(Duration::from_millis(100)).await;
            (
                StatusCode::OK,
                json!({"status": "failed", "code": "card_declined"}),
            )
        }
        "tok_timeout" => {
            tokio::time::sleep(Duration::from_secs(30)).await;
            (
                StatusCode::OK,
                json!({"status": "succeeded", "psp_ref": Uuid::new_v4()}),
            )
        }
        "tok_network_error" => (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": "simulated_network_error"}),
        ),
        _ => (
            StatusCode::BAD_REQUEST,
            json!({"error": "unknown_token", "token": token}),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{to_bytes, Body};
    use axum::http::Request;
    use axum::response::Response;
    use serde_json::Value;
    use tower::ServiceExt;

    fn req(token: &str, key: Option<&str>) -> Request<Body> {
        let body = json!({"amount_cents": 1000, "card_token": token}).to_string();
        let mut b = Request::builder()
            .method("POST")
            .uri("/charge")
            .header("content-type", "application/json");
        if let Some(k) = key {
            b = b.header("idempotency-key", k);
        }
        b.body(Body::from(body)).unwrap()
    }

    async fn read_json(resp: Response) -> Value {
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn tok_success_returns_succeeded_with_psp_ref() {
        let app = build_app();
        let resp = app.oneshot(req("tok_success", None)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = read_json(resp).await;
        assert_eq!(body["status"], "succeeded");
        assert!(
            body["psp_ref"].as_str().is_some(),
            "psp_ref should be a string, got {:?}",
            body
        );
    }

    #[tokio::test]
    async fn tok_insufficient_funds_returns_failed_with_code() {
        let app = build_app();
        let resp = app
            .oneshot(req("tok_insufficient_funds", None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = read_json(resp).await;
        assert_eq!(body["status"], "failed");
        assert_eq!(body["code"], "insufficient_funds");
    }

    #[tokio::test]
    async fn tok_card_declined_returns_failed_with_code() {
        let app = build_app();
        let resp = app.oneshot(req("tok_card_declined", None)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = read_json(resp).await;
        assert_eq!(body["status"], "failed");
        assert_eq!(body["code"], "card_declined");
    }

    #[tokio::test]
    async fn tok_network_error_returns_500() {
        let app = build_app();
        let resp = app.oneshot(req("tok_network_error", None)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn unknown_token_returns_400() {
        let app = build_app();
        let resp = app.oneshot(req("tok_made_up", None)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn idempotent_replay_returns_byte_identical_response() {
        let app = build_app();
        let r1 = app
            .clone()
            .oneshot(req("tok_success", Some("k-replay")))
            .await
            .unwrap();
        let b1 = read_json(r1).await;
        let r2 = app
            .oneshot(req("tok_success", Some("k-replay")))
            .await
            .unwrap();
        let b2 = read_json(r2).await;
        // Same psp_ref proves we returned the cached response, not re-ran the charge.
        assert_eq!(b1, b2);
        assert_eq!(b1["status"], "succeeded");
    }

    #[tokio::test]
    async fn distinct_keys_get_distinct_results() {
        let app = build_app();
        let r1 = app
            .clone()
            .oneshot(req("tok_success", Some("k-a")))
            .await
            .unwrap();
        let r2 = app
            .oneshot(req("tok_success", Some("k-b")))
            .await
            .unwrap();
        let b1 = read_json(r1).await;
        let b2 = read_json(r2).await;
        assert_ne!(b1["psp_ref"], b2["psp_ref"]);
    }

    #[tokio::test]
    async fn retry_while_inflight_returns_409_with_retry_after() {
        let app = build_app();
        // Kick off tok_timeout (30s sleep) and don't await it; spawn so it
        // actually runs, claims the lock, and inserts the InFlight marker.
        let inflight = tokio::spawn(
            app.clone()
                .oneshot(req("tok_timeout", Some("k-inflight"))),
        );
        // Yield briefly so the spawned task can register itself before we retry.
        tokio::time::sleep(Duration::from_millis(50)).await;

        let resp = app
            .oneshot(req("tok_timeout", Some("k-inflight")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert_eq!(
            resp.headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok()),
            Some("2")
        );

        // Cleanup: don't wait the full 30s for the in-flight charge to complete.
        inflight.abort();
    }

    #[tokio::test]
    async fn non_2xx_responses_are_not_cached() {
        // tok_network_error returns 500, which we deliberately do NOT cache —
        // the client should be free to retry. Two calls with the same key must
        // both reach the handler (no 409, no cached replay).
        let app = build_app();
        let r1 = app
            .clone()
            .oneshot(req("tok_network_error", Some("k-err")))
            .await
            .unwrap();
        assert_eq!(r1.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let r2 = app
            .oneshot(req("tok_network_error", Some("k-err")))
            .await
            .unwrap();
        assert_eq!(r2.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
}
