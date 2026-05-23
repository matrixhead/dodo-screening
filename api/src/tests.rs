// End-to-end tests for businesses + api-key endpoints.
//
// Each #[sqlx::test] gets its own freshly migrated database, so tests are
// fully isolated and can run in parallel. We drive the Router with
// tower::ServiceExt::oneshot — no TCP listener, no port juggling.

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

use crate::{auth, build_app, psp::PspClient, reconciler, AppState};

/// Build a complete AppState for tests. The PSP URL points at nothing — any
/// test that exercises /pay should construct its own state with a real (or
/// mocked) PSP. None of the tests below ever dial it.
fn test_state(db: PgPool) -> AppState {
    let psp = PspClient::new("http://127.0.0.1:1".into(), Duration::from_millis(50))
        .expect("psp client builder");
    AppState { db, psp }
}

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

/// Convenience: create a customer for the given business and return its id.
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

/// Convenience: create a business and return its first plaintext API key.
async fn bootstrap(app: &Router, name: &str) -> (String, String, String) {
    let resp = app
        .clone()
        .oneshot(post("/businesses", json!({ "name": name }), None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let v = read_json(resp).await;
    let business_id = v["business"]["id"].as_str().unwrap().to_owned();
    let key = v["api_key"]["key"].as_str().unwrap().to_owned();
    let key_id = v["api_key"]["id"].as_str().unwrap().to_owned();
    (business_id, key, key_id)
}

// ---- POST /businesses ------------------------------------------------------

#[sqlx::test]
async fn create_business_returns_business_and_plaintext_key(pool: PgPool) {
    let app = build_app(test_state(pool));
    let resp = app
        .oneshot(post("/businesses", json!({ "name": "Acme" }), None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    let body = read_json(resp).await;
    assert_eq!(body["business"]["name"], "Acme");
    assert!(body["business"]["id"].as_str().is_some());

    let key = body["api_key"]["key"].as_str().unwrap();
    let prefix = body["api_key"]["key_prefix"].as_str().unwrap();
    assert_eq!(key.len(), 44, "44-char base62 (2×22 padded halves)");
    assert_eq!(&key[..8], prefix);
}

#[sqlx::test]
async fn create_business_with_empty_name_returns_400(pool: PgPool) {
    let app = build_app(test_state(pool));
    let resp = app
        .oneshot(post("/businesses", json!({ "name": "" }), None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = read_json(resp).await;
    assert_eq!(body["error"]["code"], "bad_request");
}

// ---- Auth middleware -------------------------------------------------------

#[sqlx::test]
async fn missing_authorization_header_returns_401(pool: PgPool) {
    let app = build_app(test_state(pool));
    let resp = app
        .oneshot(post("/api-keys", json!({}), None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let body = read_json(resp).await;
    assert_eq!(body["error"]["code"], "unauthorized");
}

#[sqlx::test]
async fn unknown_bearer_token_returns_401(pool: PgPool) {
    let app = build_app(test_state(pool));
    let resp = app
        .oneshot(post("/api-keys", json!({}), Some("definitely-not-a-real-key")))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[sqlx::test]
async fn non_bearer_scheme_returns_401(pool: PgPool) {
    let app = build_app(test_state(pool));
    let req = Request::builder()
        .method("POST")
        .uri("/api-keys")
        .header("authorization", "Basic some-base64-stuff")
        .header("content-type", "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

// ---- POST /api-keys (rotation) --------------------------------------------

#[sqlx::test]
async fn rotation_mints_a_new_plaintext_key(pool: PgPool) {
    let app = build_app(test_state(pool));
    let (_biz, owner, _kid) = bootstrap(&app, "Acme").await;

    let resp = app
        .oneshot(post("/api-keys", json!({}), Some(&owner)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = read_json(resp).await;
    let new_key = body["key"].as_str().unwrap();
    assert_eq!(new_key.len(), 44);
    assert_ne!(new_key, owner, "new key must differ from the one used to mint it");
}

#[sqlx::test]
async fn rotation_is_additive_both_keys_authenticate(pool: PgPool) {
    let app = build_app(test_state(pool));
    let (_biz, owner, _kid) = bootstrap(&app, "Acme").await;

    let new_resp = app
        .clone()
        .oneshot(post("/api-keys", json!({}), Some(&owner)))
        .await
        .unwrap();
    let new_key = read_json(new_resp).await["key"].as_str().unwrap().to_owned();

    // Both keys are still active; both must authenticate.
    let r_old = app
        .clone()
        .oneshot(post("/api-keys", json!({}), Some(&owner)))
        .await
        .unwrap();
    assert_eq!(r_old.status(), StatusCode::CREATED, "pre-rotation key must keep working");

    let r_new = app
        .oneshot(post("/api-keys", json!({}), Some(&new_key)))
        .await
        .unwrap();
    assert_eq!(r_new.status(), StatusCode::CREATED, "new key must work");
}

// ---- POST /api-keys/{id}/revoke -------------------------------------------

#[sqlx::test]
async fn revoking_a_key_kills_only_that_key(pool: PgPool) {
    let app = build_app(test_state(pool));
    let (_biz, owner, _kid) = bootstrap(&app, "Acme").await;

    // Mint a second key and revoke it (using owner as authenticator).
    let new_resp = app
        .clone()
        .oneshot(post("/api-keys", json!({}), Some(&owner)))
        .await
        .unwrap();
    let new_body = read_json(new_resp).await;
    let new_key = new_body["key"].as_str().unwrap().to_owned();
    let new_id = new_body["id"].as_str().unwrap().to_owned();

    let revoke = app
        .clone()
        .oneshot(post(
            &format!("/api-keys/{new_id}/revoke"),
            json!({}),
            Some(&owner),
        ))
        .await
        .unwrap();
    assert_eq!(revoke.status(), StatusCode::OK);

    // Revoked key: 401.
    let r_revoked = app
        .clone()
        .oneshot(post("/api-keys", json!({}), Some(&new_key)))
        .await
        .unwrap();
    assert_eq!(r_revoked.status(), StatusCode::UNAUTHORIZED);

    // Owner still authenticates — revocation must not bleed across sibling keys.
    let r_owner = app
        .oneshot(post("/api-keys", json!({}), Some(&owner)))
        .await
        .unwrap();
    assert_eq!(r_owner.status(), StatusCode::CREATED);
}

#[sqlx::test]
async fn revoke_is_idempotent_returns_same_timestamp(pool: PgPool) {
    let app = build_app(test_state(pool));
    let (_biz, owner, _kid) = bootstrap(&app, "Acme").await;
    let new_resp = app
        .clone()
        .oneshot(post("/api-keys", json!({}), Some(&owner)))
        .await
        .unwrap();
    let new_id = read_json(new_resp).await["id"].as_str().unwrap().to_owned();
    let revoke_path = format!("/api-keys/{new_id}/revoke");

    let r1 = app
        .clone()
        .oneshot(post(&revoke_path, json!({}), Some(&owner)))
        .await
        .unwrap();
    let r2 = app
        .oneshot(post(&revoke_path, json!({}), Some(&owner)))
        .await
        .unwrap();
    let b1 = read_json(r1).await;
    let b2 = read_json(r2).await;
    assert_eq!(
        b1["revoked_at"], b2["revoked_at"],
        "revoked_at must not change on idempotent retry"
    );
}

#[sqlx::test]
async fn cross_tenant_revoke_returns_404(pool: PgPool) {
    let app = build_app(test_state(pool));
    let (_a_biz, _a_key, a_kid) = bootstrap(&app, "A").await;
    let (_b_biz, b_key, _b_kid) = bootstrap(&app, "B").await;

    // B tries to revoke A's key.
    let resp = app
        .oneshot(post(
            &format!("/api-keys/{a_kid}/revoke"),
            json!({}),
            Some(&b_key),
        ))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::NOT_FOUND,
        "cross-tenant must look like the key doesn't exist"
    );
}

#[sqlx::test]
async fn revoke_nonexistent_id_returns_404(pool: PgPool) {
    let app = build_app(test_state(pool));
    let (_biz, owner, _kid) = bootstrap(&app, "Acme").await;
    let fake = uuid::Uuid::new_v4();
    let resp = app
        .oneshot(post(
            &format!("/api-keys/{fake}/revoke"),
            json!({}),
            Some(&owner),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

// ---- Unit tests on the auth helpers ---------------------------------------

#[test]
fn generate_key_is_44_char_and_unique() {
    let k1 = auth::generate_key();
    let k2 = auth::generate_key();
    assert_eq!(k1.len(), 44);
    assert_eq!(k2.len(), 44);
    assert_ne!(k1, k2);
}

#[test]
fn hash_key_is_deterministic_64_hex_chars() {
    let h1 = auth::hash_key("some-key");
    let h2 = auth::hash_key("some-key");
    assert_eq!(h1, h2);
    assert_eq!(h1.len(), 64);
    assert!(h1.chars().all(|c| c.is_ascii_hexdigit()));
}

#[test]
fn hash_key_differs_for_different_inputs() {
    assert_ne!(auth::hash_key("a"), auth::hash_key("b"));
}

#[test]
fn key_prefix_is_first_8_chars() {
    assert_eq!(auth::key_prefix("abcdefghijklmnop"), "abcdefgh");
}

// ---- POST /customers, GET /customers/{id}, GET /customers -----------------

#[sqlx::test]
async fn create_customer_returns_201_with_fields(pool: PgPool) {
    let app = build_app(test_state(pool));
    let (_b, key, _kid) = bootstrap(&app, "Acme").await;

    let resp = app
        .oneshot(post(
            "/customers",
            json!({ "name": "Jane", "email": "jane@example.com" }),
            Some(&key),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = read_json(resp).await;
    assert_eq!(body["name"], "Jane");
    assert_eq!(body["email"], "jane@example.com");
    assert!(body["id"].as_str().is_some());
}

#[sqlx::test]
async fn create_customer_rejects_missing_fields(pool: PgPool) {
    let app = build_app(test_state(pool));
    let (_b, key, _kid) = bootstrap(&app, "Acme").await;

    for (body, field) in [
        (json!({ "name": "", "email": "x@example.com" }), "name"),
        (json!({ "name": "Jane", "email": "" }), "email"),
    ] {
        let resp = app
            .clone()
            .oneshot(post("/customers", body, Some(&key)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "missing {field}");
    }
}

#[sqlx::test]
async fn customers_are_tenant_scoped(pool: PgPool) {
    // A creates a customer; B should not see it via list or get.
    let app = build_app(test_state(pool));
    let (_a_biz, a_key, _) = bootstrap(&app, "A").await;
    let (_b_biz, b_key, _) = bootstrap(&app, "B").await;
    let a_cust = make_customer(&app, &a_key, "Alpha").await;

    let list_b = app
        .clone()
        .oneshot(get("/customers", Some(&b_key)))
        .await
        .unwrap();
    let body = read_json(list_b).await;
    assert_eq!(body["data"].as_array().unwrap().len(), 0);

    let get_b = app
        .oneshot(get(&format!("/customers/{a_cust}"), Some(&b_key)))
        .await
        .unwrap();
    assert_eq!(get_b.status(), StatusCode::NOT_FOUND);
}

#[sqlx::test]
async fn list_customers_returns_business_set(pool: PgPool) {
    let app = build_app(test_state(pool));
    let (_b, key, _kid) = bootstrap(&app, "Acme").await;
    make_customer(&app, &key, "alpha").await;
    make_customer(&app, &key, "beta").await;

    let resp = app
        .oneshot(get("/customers", Some(&key)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = read_json(resp).await;
    let names: Vec<&str> = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names.len(), 2);
    assert!(names.contains(&"alpha") && names.contains(&"beta"));
}

// ---- POST /invoices --------------------------------------------------------

#[sqlx::test]
async fn create_invoice_computes_total_server_side(pool: PgPool) {
    let app = build_app(test_state(pool));
    let (_b, key, _kid) = bootstrap(&app, "Acme").await;
    let cid = make_customer(&app, &key, "jane").await;

    // 2*1500 + 1*750 = 3750. Client supplies a wrong total to verify it's ignored.
    let resp = app
        .oneshot(post(
            "/invoices",
            json!({
                "customer_id": cid,
                "total_cents": 999_999,
                "line_items": [
                    { "description": "widget", "quantity": 2, "unit_amount_cents": 1500 },
                    { "description": "setup",  "quantity": 1, "unit_amount_cents": 750 }
                ],
                "due_date": "2026-06-15"
            }),
            Some(&key),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = read_json(resp).await;
    assert_eq!(
        body["total_cents"], 3750,
        "server must compute total, ignoring client-supplied value"
    );
    assert_eq!(body["state"], "open");
    assert_eq!(body["line_items"].as_array().unwrap().len(), 2);
}

#[sqlx::test]
async fn create_invoice_rejects_empty_line_items(pool: PgPool) {
    let app = build_app(test_state(pool));
    let (_b, key, _kid) = bootstrap(&app, "Acme").await;
    let cid = make_customer(&app, &key, "jane").await;

    let resp = app
        .oneshot(post(
            "/invoices",
            json!({
                "customer_id": cid,
                "line_items": [],
                "due_date": "2026-06-15"
            }),
            Some(&key),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[sqlx::test]
async fn create_invoice_rejects_bad_quantity_and_amount(pool: PgPool) {
    let app = build_app(test_state(pool));
    let (_b, key, _kid) = bootstrap(&app, "Acme").await;
    let cid = make_customer(&app, &key, "jane").await;

    let cases = [
        json!({
            "customer_id": cid,
            "line_items": [{ "description": "x", "quantity": 0, "unit_amount_cents": 100 }],
            "due_date": "2026-06-15"
        }),
        json!({
            "customer_id": cid,
            "line_items": [{ "description": "x", "quantity": 1, "unit_amount_cents": -1 }],
            "due_date": "2026-06-15"
        }),
        json!({
            "customer_id": cid,
            "line_items": [{ "description": "", "quantity": 1, "unit_amount_cents": 100 }],
            "due_date": "2026-06-15"
        }),
    ];
    for c in cases {
        let resp = app
            .clone()
            .oneshot(post("/invoices", c, Some(&key)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }
}

#[sqlx::test]
async fn create_invoice_rejects_cross_tenant_customer(pool: PgPool) {
    let app = build_app(test_state(pool));
    let (_a_biz, a_key, _) = bootstrap(&app, "A").await;
    let (_b_biz, b_key, _) = bootstrap(&app, "B").await;
    let a_cust = make_customer(&app, &a_key, "alpha").await;

    // B tries to invoice A's customer.
    let resp = app
        .oneshot(post(
            "/invoices",
            json!({
                "customer_id": a_cust,
                "line_items": [{ "description": "x", "quantity": 1, "unit_amount_cents": 100 }],
                "due_date": "2026-06-15"
            }),
            Some(&b_key),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = read_json(resp).await;
    // Should not leak existence — the error reads as "no such customer".
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("does not exist"),
        "cross-tenant must look like a missing customer"
    );
}

// ---- GET /invoices, GET /invoices/{id} -------------------------------------

#[sqlx::test]
async fn get_invoice_returns_full_record(pool: PgPool) {
    let app = build_app(test_state(pool));
    let (_b, key, _kid) = bootstrap(&app, "Acme").await;
    let cid = make_customer(&app, &key, "jane").await;

    let created = app
        .clone()
        .oneshot(post(
            "/invoices",
            json!({
                "customer_id": cid,
                "line_items": [{ "description": "x", "quantity": 1, "unit_amount_cents": 250 }],
                "due_date": "2026-07-01"
            }),
            Some(&key),
        ))
        .await
        .unwrap();
    let id = read_json(created).await["id"].as_str().unwrap().to_owned();

    let resp = app
        .oneshot(get(&format!("/invoices/{id}"), Some(&key)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = read_json(resp).await;
    assert_eq!(body["total_cents"], 250);
    assert_eq!(body["state"], "open");
    assert_eq!(body["due_date"], "2026-07-01");
}

#[sqlx::test]
async fn list_invoices_filters_by_state(pool: PgPool) {
    let app = build_app(test_state(pool));
    let (_b, key, _kid) = bootstrap(&app, "Acme").await;
    let cid = make_customer(&app, &key, "jane").await;

    for _ in 0..3 {
        app.clone()
            .oneshot(post(
                "/invoices",
                json!({
                    "customer_id": cid,
                    "line_items": [{ "description": "x", "quantity": 1, "unit_amount_cents": 100 }],
                    "due_date": "2026-06-15"
                }),
                Some(&key),
            ))
            .await
            .unwrap();
    }

    let open = app
        .clone()
        .oneshot(get("/invoices?state=open", Some(&key)))
        .await
        .unwrap();
    let body = read_json(open).await;
    assert_eq!(body["data"].as_array().unwrap().len(), 3);

    let paid = app
        .clone()
        .oneshot(get("/invoices?state=paid", Some(&key)))
        .await
        .unwrap();
    let body = read_json(paid).await;
    assert_eq!(body["data"].as_array().unwrap().len(), 0);

    let all = app
        .oneshot(get("/invoices", Some(&key)))
        .await
        .unwrap();
    let body = read_json(all).await;
    assert_eq!(body["data"].as_array().unwrap().len(), 3);
}

#[sqlx::test]
async fn list_invoices_rejects_invalid_state(pool: PgPool) {
    let app = build_app(test_state(pool));
    let (_b, key, _kid) = bootstrap(&app, "Acme").await;
    let resp = app
        .oneshot(get("/invoices?state=bogus", Some(&key)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[sqlx::test]
async fn invoices_are_tenant_scoped(pool: PgPool) {
    let app = build_app(test_state(pool));
    let (_a_biz, a_key, _) = bootstrap(&app, "A").await;
    let (_b_biz, b_key, _) = bootstrap(&app, "B").await;
    let a_cust = make_customer(&app, &a_key, "alpha").await;

    let created = app
        .clone()
        .oneshot(post(
            "/invoices",
            json!({
                "customer_id": a_cust,
                "line_items": [{ "description": "x", "quantity": 1, "unit_amount_cents": 100 }],
                "due_date": "2026-06-15"
            }),
            Some(&a_key),
        ))
        .await
        .unwrap();
    let a_inv = read_json(created).await["id"].as_str().unwrap().to_owned();

    // B cannot see A's invoice list, nor fetch it by id.
    let list_b = app
        .clone()
        .oneshot(get("/invoices", Some(&b_key)))
        .await
        .unwrap();
    assert_eq!(read_json(list_b).await["data"].as_array().unwrap().len(), 0);

    let get_b = app
        .oneshot(get(&format!("/invoices/{a_inv}"), Some(&b_key)))
        .await
        .unwrap();
    assert_eq!(get_b.status(), StatusCode::NOT_FOUND);
}

// ===========================================================================
// Payment tests — the three assignment-mandated tests plus a reconciler test.
// All four use a FakePsp helper that spins up an axum server on a random port
// so the PspClient has something real to call.
// ===========================================================================

#[derive(Default)]
struct FakePspState {
    cache: Mutex<HashMap<String, (StatusCode, Value)>>,
    /// Every HTTP call the FakePsp received (including cache hits).
    calls: AtomicUsize,
    /// Calls that reached token processing (i.e. NOT cache hits).
    /// This is the metric the idempotency test cares about.
    charges: AtomicUsize,
    /// Per-token counter for the `tok_transient_500` behaviour.
    transient_calls: AtomicUsize,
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
            // Abort on drop — we don't care about graceful shutdown.
            let _ = axum::serve(listener, app).await;
        });
        Self { url, state, handle }
    }

    fn charges(&self) -> usize {
        self.state.charges.load(Ordering::SeqCst)
    }

    #[allow(dead_code)]
    fn calls(&self) -> usize {
        self.state.calls.load(Ordering::SeqCst)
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
    state.calls.fetch_add(1, Ordering::SeqCst);

    let key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    // Cache check. Lock is held only across a hashmap lookup; never across an
    // await.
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
        "tok_card_declined" => (
            StatusCode::OK,
            json!({ "status": "failed", "code": "card_declined" }),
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
        // First call returns 500; subsequent calls succeed. Used to exercise
        // the reconciler's recovery path.
        "tok_transient_500" => {
            let n = state.transient_calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": "first_call_fails" }),
                )
            } else {
                (
                    StatusCode::OK,
                    json!({ "status": "succeeded", "psp_ref": Uuid::new_v4() }),
                )
            }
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

fn test_state_with_psp(db: PgPool, psp_url: String, timeout: Duration) -> AppState {
    let psp = PspClient::new(psp_url, timeout).expect("psp client builder");
    AppState { db, psp }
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

// ---- (1) Concurrency test --------------------------------------------------

#[sqlx::test]
async fn concurrent_pays_at_most_one_succeeds_no_double_charge(pool: PgPool) {
    let fake = FakePsp::start().await;
    let app = build_app(test_state_with_psp(
        pool,
        fake.url.clone(),
        Duration::from_secs(2),
    ));

    let (_b, key, _kid) = bootstrap(&app, "Acme").await;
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

    // The PSP must have been charged exactly once. Losers returned 409 before
    // any PSP call (UPDATE precedes INSERT precedes PSP).
    assert_eq!(
        fake.charges(),
        1,
        "PSP must be charged exactly once across {N} concurrent attempts"
    );

    // Final invoice state is consistent — paid, not stuck.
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

    let (_b, key, _kid) = bootstrap(&app, "Acme").await;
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

    // Replay with the exact same key and body.
    let r2 = app
        .oneshot(pay_request(&inv, "same-key", "tok_success", &key))
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    let body2 = read_json(r2).await;

    // Byte-identical replay — the snapshot we stored on the first call.
    assert_eq!(body1, body2, "replay must return identical body");

    // No second PSP call: our handler short-circuits via the snapshot in the
    // payment_attempts table before ever touching the PSP client.
    assert_eq!(
        fake.charges(),
        1,
        "replay must not invoke PSP a second time"
    );
}

// ---- (2b) Multi-tenant: same client key does NOT collide at the PSP -------

#[sqlx::test]
async fn two_businesses_reusing_same_client_key_each_charge_independently(pool: PgPool) {
    // Regression test for a real bug: if we forwarded the client's
    // idempotency_key verbatim to the PSP, Business A and Business B using the
    // same key (say "foo") would collide in the PSP's global keyspace — the
    // second business would get the first's cached response. We forward
    // attempt_id instead, so the keys are disjoint.
    let fake = FakePsp::start().await;
    let app = build_app(test_state_with_psp(
        pool,
        fake.url.clone(),
        Duration::from_secs(2),
    ));

    let (_, key_a, _) = bootstrap(&app, "Acme").await;
    let (_, key_b, _) = bootstrap(&app, "Beta").await;
    let cust_a = make_customer(&app, &key_a, "alice").await;
    let cust_b = make_customer(&app, &key_b, "bob").await;
    let inv_a = make_invoice(&app, &key_a, &cust_a).await;
    let inv_b = make_invoice(&app, &key_b, &cust_b).await;

    // Both tenants use the *same* client-supplied idempotency key.
    let r_a = app
        .clone()
        .oneshot(pay_request(&inv_a, "shared-key", "tok_success", &key_a))
        .await
        .unwrap();
    let r_b = app
        .clone()
        .oneshot(pay_request(&inv_b, "shared-key", "tok_success", &key_b))
        .await
        .unwrap();

    assert_eq!(r_a.status(), StatusCode::OK);
    assert_eq!(r_b.status(), StatusCode::OK);
    let body_a = read_json(r_a).await;
    let body_b = read_json(r_b).await;
    assert_eq!(body_a["invoice_state"], "paid");
    assert_eq!(body_b["invoice_state"], "paid");

    // Distinct psp_refs prove the PSP processed both charges — not one cached
    // replay of the other.
    assert_ne!(
        body_a["attempt"]["psp_ref"], body_b["attempt"]["psp_ref"],
        "each tenant must get its own PSP charge, not a cached replay"
    );
    assert_eq!(
        fake.charges(),
        2,
        "PSP must see two distinct charges (not 1 + cached replay)"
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

    let (_b, key, _kid) = bootstrap(&app, "Acme").await;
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

    let (_b, key, _kid) = bootstrap(&app, "Acme").await;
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

// ---- Bonus: reconciler settles a stuck attempt ----------------------------

#[sqlx::test]
async fn reconciler_settles_pending_attempt_after_psp_recovers(pool: PgPool) {
    let fake = FakePsp::start().await;
    let state = test_state_with_psp(pool, fake.url.clone(), Duration::from_secs(2));
    let app = build_app(state.clone());

    let (_b, key, _kid) = bootstrap(&app, "Acme").await;
    let cust = make_customer(&app, &key, "jane").await;
    let inv = make_invoice(&app, &key, &cust).await;

    // First /pay: FakePsp returns 500 → NetworkError → 202.
    let resp = app
        .clone()
        .oneshot(pay_request(&inv, "k1", "tok_transient_500", &key))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);

    // Invoice in `processing`, attempt `pending`.
    let inv_resp = app
        .clone()
        .oneshot(get(&format!("/invoices/{inv}"), Some(&key)))
        .await
        .unwrap();
    assert_eq!(read_json(inv_resp).await["state"], "processing");

    // Drive one reconciler tick. min_age=0 bypasses the production 10s gate;
    // we want determinism in tests.
    let processed = reconciler::run_once(
        &state,
        reconciler::ReconcilerConfig {
            tick: Duration::from_secs(1),
            min_age: Duration::ZERO,
            batch_size: 10,
        },
    )
    .await
    .unwrap();
    assert_eq!(processed, 1, "reconciler should have picked up the pending attempt");

    // FakePsp's `tok_transient_500` returns 200 on this second call →
    // reconciler settles. Invoice → paid.
    let inv_resp = app
        .oneshot(get(&format!("/invoices/{inv}"), Some(&key)))
        .await
        .unwrap();
    assert_eq!(
        read_json(inv_resp).await["state"],
        "paid",
        "reconciler should have settled the attempt to paid"
    );
}

// ===========================================================================
// Webhook worker tests
// ===========================================================================

#[derive(Clone, Debug)]
struct ReceivedRequest {
    body: Vec<u8>,
    timestamp: String,
    signature: String,
    event_id: String,
}

#[derive(Default)]
struct ReceiverState {
    received: Mutex<Vec<ReceivedRequest>>,
    /// HTTP status code the receiver returns. Defaults to 200.
    status_code: Mutex<u16>,
}

struct FakeReceiver {
    url: String,
    state: Arc<ReceiverState>,
    handle: JoinHandle<()>,
}

impl FakeReceiver {
    async fn start_with_status(code: u16) -> Self {
        let state = Arc::new(ReceiverState {
            received: Mutex::new(Vec::new()),
            status_code: Mutex::new(code),
        });
        let app = Router::new()
            .route("/", axum::routing::post(receive))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}/");
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self { url, state, handle }
    }

    async fn start() -> Self {
        Self::start_with_status(200).await
    }

    fn received(&self) -> Vec<ReceivedRequest> {
        self.state.received.lock().unwrap().clone()
    }
}

impl Drop for FakeReceiver {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn receive(
    State(state): State<Arc<ReceiverState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let h = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned()
    };
    state.received.lock().unwrap().push(ReceivedRequest {
        body: body.to_vec(),
        timestamp: h("webhook-timestamp"),
        signature: h("webhook-signature"),
        event_id: h("webhook-event-id"),
    });
    let code = *state.status_code.lock().unwrap();
    (StatusCode::from_u16(code).unwrap(), ()).into_response()
}

/// Convenience: register endpoint, pay an invoice → produces exactly one
/// pending webhook_deliveries row pointing at the receiver.
async fn setup_pending_webhook(
    app: &Router,
    state: &AppState,
    receiver_url: &str,
) -> String {
    let (_b, key, _kid) = bootstrap(app, "Acme").await;
    let ep_resp = app
        .clone()
        .oneshot(post(
            "/webhook-endpoints",
            json!({ "url": receiver_url }),
            Some(&key),
        ))
        .await
        .unwrap();
    assert_eq!(ep_resp.status(), StatusCode::CREATED);
    let signing_secret = read_json(ep_resp).await["signing_secret"]
        .as_str()
        .unwrap()
        .to_owned();

    let cust = make_customer(app, &key, "jane").await;
    let inv = make_invoice(app, &key, &cust).await;
    let pay = app
        .clone()
        .oneshot(pay_request(&inv, "k1", "tok_success", &key))
        .await
        .unwrap();
    assert_eq!(pay.status(), StatusCode::OK);

    // Sanity: exactly one pending delivery exists.
    let count: (i64,) = sqlx::query_as(
        "SELECT count(*) FROM webhook_deliveries WHERE status = 'pending'",
    )
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert_eq!(count.0, 1, "expected exactly one pending delivery");

    signing_secret
}

#[sqlx::test]
async fn webhook_worker_delivers_with_correct_signature(pool: PgPool) {
    let psp = FakePsp::start().await;
    let receiver = FakeReceiver::start().await;
    let state = test_state_with_psp(pool, psp.url.clone(), Duration::from_secs(2));
    let app = build_app(state.clone());

    let signing_secret = setup_pending_webhook(&app, &state, &receiver.url).await;

    // Drive one tick.
    let processed = crate::webhook_worker::run_once(
        &state,
        crate::webhook_worker::WorkerConfig::default(),
    )
    .await
    .unwrap();
    assert_eq!(processed, 1);

    // Receiver got exactly one POST.
    let received = receiver.received();
    assert_eq!(received.len(), 1, "receiver should have been called once");
    let r = &received[0];

    // Signature must verify against the body the receiver actually saw.
    assert!(!r.signature.is_empty(), "signature header must be set");
    assert!(!r.event_id.is_empty(), "event-id header must be set");
    let timestamp: i64 = r
        .timestamp
        .parse()
        .expect("timestamp header must be numeric");
    let expected =
        crate::webhook_worker::sign_for_test(&signing_secret, timestamp, &r.body);
    assert_eq!(
        r.signature, expected,
        "HMAC must match (secret + timestamp + body bytes the receiver got)"
    );

    // Row is now succeeded.
    let row: (String, i32) =
        sqlx::query_as("SELECT status, attempts FROM webhook_deliveries LIMIT 1")
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert_eq!(row.0, "succeeded");
    assert_eq!(row.1, 1);
}

#[sqlx::test]
async fn webhook_worker_retries_on_5xx_response(pool: PgPool) {
    let psp = FakePsp::start().await;
    let receiver = FakeReceiver::start_with_status(500).await;
    let state = test_state_with_psp(pool, psp.url.clone(), Duration::from_secs(2));
    let app = build_app(state.clone());

    let _ = setup_pending_webhook(&app, &state, &receiver.url).await;

    let processed = crate::webhook_worker::run_once(
        &state,
        crate::webhook_worker::WorkerConfig::default(),
    )
    .await
    .unwrap();
    assert_eq!(processed, 1);

    // Row stays pending, attempts bumped, retry scheduled for the future.
    let row: (String, i32, chrono::DateTime<chrono::Utc>) = sqlx::query_as(
        "SELECT status, attempts, next_attempt_at FROM webhook_deliveries LIMIT 1",
    )
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert_eq!(row.0, "pending");
    assert_eq!(row.1, 1);
    assert!(
        row.2 >= chrono::Utc::now() - chrono::Duration::seconds(1),
        "next_attempt_at must be set to a future or near-now timestamp"
    );
}

#[sqlx::test]
async fn webhook_worker_marks_failed_permanently_after_max_attempts(pool: PgPool) {
    let psp = FakePsp::start().await;
    let receiver = FakeReceiver::start_with_status(500).await;
    let state = test_state_with_psp(pool, psp.url.clone(), Duration::from_secs(2));
    let app = build_app(state.clone());

    let _ = setup_pending_webhook(&app, &state, &receiver.url).await;

    // Override: 3 attempts max, zero backoff so the next tick picks the row
    // up immediately. The compute_backoff base.is_zero() short-circuit returns
    // ZERO so next_attempt_at = now() exactly, which the next tick's
    // `<= now()` filter accepts.
    let config = crate::webhook_worker::WorkerConfig {
        tick: Duration::from_secs(1),
        batch_size: 10,
        request_timeout: Duration::from_secs(2),
        max_attempts: 3,
        backoff_base: Duration::ZERO,
        backoff_cap: Duration::from_secs(1),
    };

    for tick in 0..3 {
        let n = crate::webhook_worker::run_once(&state, config)
            .await
            .unwrap();
        assert_eq!(n, 1, "tick {tick}: expected the row to be picked up");
    }

    let row: (String, i32) =
        sqlx::query_as("SELECT status, attempts FROM webhook_deliveries LIMIT 1")
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert_eq!(row.0, "failed_permanently");
    assert_eq!(row.1, 3);
    assert_eq!(receiver.received().len(), 3, "receiver hit on every retry");
}

#[sqlx::test]
async fn webhook_worker_skips_succeeded_rows_on_subsequent_ticks(pool: PgPool) {
    // A row already succeeded should not be re-delivered.
    let psp = FakePsp::start().await;
    let receiver = FakeReceiver::start().await;
    let state = test_state_with_psp(pool, psp.url.clone(), Duration::from_secs(2));
    let app = build_app(state.clone());

    let _ = setup_pending_webhook(&app, &state, &receiver.url).await;

    let n1 = crate::webhook_worker::run_once(
        &state,
        crate::webhook_worker::WorkerConfig::default(),
    )
    .await
    .unwrap();
    assert_eq!(n1, 1);

    let n2 = crate::webhook_worker::run_once(
        &state,
        crate::webhook_worker::WorkerConfig::default(),
    )
    .await
    .unwrap();
    assert_eq!(n2, 0, "subsequent tick must not re-pick succeeded rows");
    assert_eq!(
        receiver.received().len(),
        1,
        "receiver must be hit exactly once"
    );
}
