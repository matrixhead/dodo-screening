// Assignment-mandated tests for /pay:
//   (1) Concurrency           — at most one /pay succeeds, no double charge
//   (2) Idempotency           — same key returns cached response, no second PSP call
//   (3) PSP failure modes     — network error and timeout leave invoice unstuck
//
// Each #[sqlx::test] gets its own freshly migrated database, so tests are
// fully isolated and can run in parallel. The Router is driven directly via
// tower::ServiceExt::oneshot — no TCP listener on the API side. The FakePsp,
// by contrast, runs as a real axum server on a random port so the PspClient
// (which uses reqwest) has something to dial.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{to_bytes, Body};
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use serde_json::{json, Value};
use sqlx::PgPool;
use tokio::task::JoinHandle;
use tower::ServiceExt;
use uuid::Uuid;

use crate::{build_app, psp::PspClient, AppState};

// ---- helpers ---------------------------------------------------------------

async fn read_json(resp: Response) -> Value {
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn post(uri: &str, body: Value, bearer: Option<&str>) -> Request<Body> {
    let mut b = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json");
    if let Some(token) = bearer {
        b = b.header("authorization", format!("Bearer {token}"));
    }
    b.body(Body::from(body.to_string())).unwrap()
}

fn get(uri: &str, bearer: Option<&str>) -> Request<Body> {
    let mut b = Request::builder().method("GET").uri(uri);
    if let Some(token) = bearer {
        b = b.header("authorization", format!("Bearer {token}"));
    }
    b.body(Body::empty()).unwrap()
}

async fn make_customer(app: &Router, bearer: &str, name: &str) -> String {
    let resp = app
        .clone()
        .oneshot(post(
            "/customers",
            json!({ "name": name, "email": format!("{name}@example.com") }),
            Some(bearer),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    read_json(resp).await["id"].as_str().unwrap().to_owned()
}

async fn bootstrap(app: &Router, name: &str) -> String {
    let resp = app
        .clone()
        .oneshot(post("/businesses", json!({ "name": name }), None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let v = read_json(resp).await;
    v["api_key"]["key"].as_str().unwrap().to_owned()
}

async fn make_invoice(app: &Router, bearer: &str, customer_id: &str) -> String {
    let resp = app
        .clone()
        .oneshot(post(
            "/invoices",
            json!({
                "customer_id": customer_id,
                "line_items": [
                    { "description": "widget", "quantity": 1, "unit_amount_cents": 1000 }
                ],
                "due_date": "2026-07-01"
            }),
            Some(bearer),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    read_json(resp).await["id"].as_str().unwrap().to_owned()
}

fn pay_request(invoice_id: &str, idem_key: &str, card_token: &str, bearer: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(format!("/invoices/{invoice_id}/pay"))
        .header("authorization", format!("Bearer {bearer}"))
        .header("content-type", "application/json")
        .header("idempotency-key", idem_key)
        .body(Body::from(json!({ "card_token": card_token }).to_string()))
        .unwrap()
}

fn test_state_with_psp(db: PgPool, psp_url: String, timeout: Duration) -> AppState {
    let psp = PspClient::new(psp_url, timeout).expect("psp client builder");
    AppState { db, psp }
}

// ---- FakePsp ---------------------------------------------------------------

#[derive(Default)]
struct FakePspState {
    cache: Mutex<HashMap<String, (StatusCode, Value)>>,
    /// Calls that reached token processing (i.e. NOT cache hits). The metric
    /// the idempotency test cares about.
    charges: AtomicUsize,
}

struct FakePsp {
    url: String,
    state: Arc<FakePspState>,
    handle: JoinHandle<()>,
}

impl FakePsp {
    async fn start() -> Self {
        let state = Arc::new(FakePspState::default());
        let app = Router::new()
            .route("/charge", axum::routing::post(fake_charge))
            .with_state(state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}");
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self { url, state, handle }
    }

    fn charges(&self) -> usize {
        self.state.charges.load(Ordering::SeqCst)
    }
}

impl Drop for FakePsp {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn fake_charge(
    State(state): State<Arc<FakePspState>>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    // Cache check. Lock held only across a hashmap lookup; never across await.
    if let Some(k) = &key {
        let cached = {
            let cache = state.cache.lock().unwrap();
            cache.get(k).cloned()
        };
        if let Some((status, body)) = cached {
            return (status, axum::Json(body)).into_response();
        }
    }

    state.charges.fetch_add(1, Ordering::SeqCst);

    let token = body
        .get("card_token")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let (status, response_body) = match token {
        "tok_success" => (
            StatusCode::OK,
            json!({ "status": "succeeded", "psp_ref": Uuid::new_v4() }),
        ),
        "tok_network_error" => (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": "simulated_network_error" }),
        ),
        // Sleeps long enough that the test's tight PspClient timeout fires.
        "tok_slow" => {
            tokio::time::sleep(Duration::from_secs(5)).await;
            (
                StatusCode::OK,
                json!({ "status": "succeeded", "psp_ref": Uuid::new_v4() }),
            )
        }
        _ => (
            StatusCode::BAD_REQUEST,
            json!({ "error": "unknown_token", "token": token }),
        ),
    };

    if status.is_success() {
        if let Some(k) = key {
            state
                .cache
                .lock()
                .unwrap()
                .insert(k, (status, response_body.clone()));
        }
    }

    (status, axum::Json(response_body)).into_response()
}

// ---- (1) Concurrency test --------------------------------------------------

#[sqlx::test]
async fn concurrent_pays_at_most_one_succeeds_no_double_charge(pool: PgPool) {
    let fake = FakePsp::start().await;
    let app = build_app(test_state_with_psp(
        pool,
        fake.url.clone(),
        Duration::from_secs(2),
    ));

    let key = bootstrap(&app, "Acme").await;
    let cust = make_customer(&app, &key, "jane").await;
    let inv = make_invoice(&app, &key, &cust).await;

    // Fire 10 concurrent /pay requests with DIFFERENT idempotency keys.
    // Different keys means the state-conditional UPDATE on the invoice is the
    // sole serializer — exactly one request passes, the rest see 0 rows.
    const N: usize = 10;
    let mut handles = Vec::with_capacity(N);
    for i in 0..N {
        let app = app.clone();
        let key = key.clone();
        let inv = inv.clone();
        handles.push(tokio::spawn(async move {
            app.oneshot(pay_request(&inv, &format!("k-{i}"), "tok_success", &key))
                .await
                .unwrap()
        }));
    }

    let mut ok_count = 0;
    let mut conflict_count = 0;
    for h in handles {
        let resp = h.await.unwrap();
        match resp.status() {
            StatusCode::OK => ok_count += 1,
            StatusCode::CONFLICT => conflict_count += 1,
            other => panic!("unexpected status {other}"),
        }
    }

    assert_eq!(ok_count, 1, "exactly one /pay must succeed");
    assert_eq!(conflict_count, N - 1, "the rest must be 409");

    // PSP must have been charged exactly once. Losers returned 409 before any
    // PSP call (UPDATE precedes INSERT precedes PSP).
    assert_eq!(
        fake.charges(),
        1,
        "PSP must be charged exactly once across {N} concurrent attempts"
    );

    let resp = app
        .oneshot(get(&format!("/invoices/{inv}"), Some(&key)))
        .await
        .unwrap();
    assert_eq!(read_json(resp).await["state"], "paid");
}

// ---- (2) Idempotency test --------------------------------------------------

#[sqlx::test]
async fn same_idempotency_key_returns_cached_response_no_second_psp_call(pool: PgPool) {
    let fake = FakePsp::start().await;
    let app = build_app(test_state_with_psp(
        pool,
        fake.url.clone(),
        Duration::from_secs(2),
    ));

    let key = bootstrap(&app, "Acme").await;
    let cust = make_customer(&app, &key, "jane").await;
    let inv = make_invoice(&app, &key, &cust).await;

    let r1 = app
        .clone()
        .oneshot(pay_request(&inv, "same-key", "tok_success", &key))
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    let body1 = read_json(r1).await;
    assert_eq!(body1["invoice_state"], "paid");

    let r2 = app
        .oneshot(pay_request(&inv, "same-key", "tok_success", &key))
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    let body2 = read_json(r2).await;

    // Byte-identical replay — the snapshot stored on the first call.
    assert_eq!(body1, body2, "replay must return identical body");

    // No second PSP call: handler short-circuits via response_snapshot before
    // touching the PSP client.
    assert_eq!(
        fake.charges(),
        1,
        "replay must not invoke PSP a second time"
    );
}

// ---- (3) PSP-failure tests (two flavours) ---------------------------------

#[sqlx::test]
async fn psp_network_error_leaves_invoice_in_processing_not_paid(pool: PgPool) {
    let fake = FakePsp::start().await;
    let app = build_app(test_state_with_psp(
        pool,
        fake.url.clone(),
        Duration::from_secs(2),
    ));

    let key = bootstrap(&app, "Acme").await;
    let cust = make_customer(&app, &key, "jane").await;
    let inv = make_invoice(&app, &key, &cust).await;

    let resp = app
        .clone()
        .oneshot(pay_request(&inv, "k1", "tok_network_error", &key))
        .await
        .unwrap();
    // 202 — uncertain outcome, NOT a silent commit.
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let body = read_json(resp).await;
    assert_eq!(body["invoice_state"], "processing");
    assert_eq!(body["attempt"]["status"], "pending");

    // Critical: invoice must NOT be `paid` (we never confirmed the charge).
    let inv_resp = app
        .oneshot(get(&format!("/invoices/{inv}"), Some(&key)))
        .await
        .unwrap();
    let inv_body = read_json(inv_resp).await;
    assert_eq!(
        inv_body["state"], "processing",
        "invoice must NOT be paid without a definitive PSP outcome"
    );
}

#[sqlx::test]
async fn psp_timeout_leaves_invoice_in_processing_not_paid(pool: PgPool) {
    let fake = FakePsp::start().await;
    // Tight client timeout (100ms) so the FakePsp's 5s `tok_slow` sleep
    // reliably trips our timeout path.
    let app = build_app(test_state_with_psp(
        pool,
        fake.url.clone(),
        Duration::from_millis(100),
    ));

    let key = bootstrap(&app, "Acme").await;
    let cust = make_customer(&app, &key, "jane").await;
    let inv = make_invoice(&app, &key, &cust).await;

    let resp = app
        .clone()
        .oneshot(pay_request(&inv, "k1", "tok_slow", &key))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let body = read_json(resp).await;
    assert_eq!(body["invoice_state"], "processing");

    let inv_resp = app
        .oneshot(get(&format!("/invoices/{inv}"), Some(&key)))
        .await
        .unwrap();
    let inv_body = read_json(inv_resp).await;
    assert_eq!(
        inv_body["state"], "processing",
        "invoice must NOT be paid when the PSP didn't answer in time"
    );
}
