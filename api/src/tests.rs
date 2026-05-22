// End-to-end tests for businesses + api-key endpoints.
//
// Each #[sqlx::test] gets its own freshly migrated database, so tests are
// fully isolated and can run in parallel. We drive the Router with
// tower::ServiceExt::oneshot — no TCP listener, no port juggling.

use std::time::Duration;

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use axum::Router;
use serde_json::{json, Value};
use sqlx::PgPool;
use tower::ServiceExt;

use crate::{auth, build_app, psp::PspClient, AppState};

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
