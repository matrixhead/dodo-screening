// HTTP handlers. Kept in a single module while the surface is small.

use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    Extension, Json,
};
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{types::Json as DbJson, PgPool};
use uuid::Uuid;

use crate::{
    auth::{generate_key, hash_key, key_prefix, BusinessId},
    error::ApiError,
    psp::PspOutcome,
    AppState,
};

// --- Businesses ---------------------------------------------------------------

#[derive(Deserialize)]
pub struct CreateBusinessRequest {
    pub name: String,
}

#[derive(Serialize)]
pub struct Business {
    pub id: Uuid,
    pub name: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Serialize)]
pub struct ApiKeyMaterial {
    pub id: Uuid,
    /// Plaintext key. Shown exactly once, in the response that creates the key.
    pub key: String,
    pub key_prefix: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Serialize)]
pub struct CreateBusinessResponse {
    pub business: Business,
    pub api_key: ApiKeyMaterial,
}

// `POST /businesses` is unauthenticated by design — businesses need a way to
// bootstrap their first API key. In production this would sit behind an admin
// console or signup flow (see DESIGN.md §7).
pub async fn create_business(
    State(state): State<AppState>,
    Json(req): Json<CreateBusinessRequest>,
) -> Result<(StatusCode, Json<CreateBusinessResponse>), ApiError> {
    if req.name.trim().is_empty() {
        return Err(ApiError::BadRequest("name is required".into()));
    }

    let mut tx = state.db.begin().await?;

    let (biz_id, biz_name, biz_created): (Uuid, String, DateTime<Utc>) = sqlx::query_as(
        "INSERT INTO businesses (name) VALUES ($1) RETURNING id, name, created_at",
    )
    .bind(&req.name)
    .fetch_one(&mut *tx)
    .await?;

    let key = generate_key();
    let hash = hash_key(&key);
    let prefix = key_prefix(&key);

    let (ak_id, ak_created): (Uuid, DateTime<Utc>) = sqlx::query_as(
        "INSERT INTO api_keys (business_id, key_hash, key_prefix)
         VALUES ($1, $2, $3)
         RETURNING id, created_at",
    )
    .bind(biz_id)
    .bind(&hash)
    .bind(&prefix)
    .fetch_one(&mut *tx)
    .await?;

    tx.commit().await?;

    Ok((
        StatusCode::CREATED,
        Json(CreateBusinessResponse {
            business: Business {
                id: biz_id,
                name: biz_name,
                created_at: biz_created,
            },
            api_key: ApiKeyMaterial {
                id: ak_id,
                key,
                key_prefix: prefix,
                created_at: ak_created,
            },
        }),
    ))
}

// --- API keys -----------------------------------------------------------------

pub async fn create_api_key(
    State(state): State<AppState>,
    Extension(business_id): Extension<BusinessId>,
) -> Result<(StatusCode, Json<ApiKeyMaterial>), ApiError> {
    let key = generate_key();
    let hash = hash_key(&key);
    let prefix = key_prefix(&key);

    let (id, created_at): (Uuid, DateTime<Utc>) = sqlx::query_as(
        "INSERT INTO api_keys (business_id, key_hash, key_prefix)
         VALUES ($1, $2, $3)
         RETURNING id, created_at",
    )
    .bind(business_id.0)
    .bind(&hash)
    .bind(&prefix)
    .fetch_one(&state.db)
    .await?;

    Ok((
        StatusCode::CREATED,
        Json(ApiKeyMaterial {
            id,
            key,
            key_prefix: prefix,
            created_at,
        }),
    ))
}

#[derive(Serialize)]
pub struct RevokeResponse {
    pub id: Uuid,
    pub revoked_at: DateTime<Utc>,
}

// Idempotent: COALESCE keeps the existing revoked_at if the key was already
// revoked, otherwise stamps now(). Scoped by business_id so one business can't
// revoke another's keys.
pub async fn revoke_api_key(
    State(state): State<AppState>,
    Extension(business_id): Extension<BusinessId>,
    Path(id): Path<Uuid>,
) -> Result<Json<RevokeResponse>, ApiError> {
    let row: Option<(Uuid, Option<DateTime<Utc>>)> = sqlx::query_as(
        "UPDATE api_keys
         SET revoked_at = COALESCE(revoked_at, now())
         WHERE id = $1 AND business_id = $2
         RETURNING id, revoked_at",
    )
    .bind(id)
    .bind(business_id.0)
    .fetch_optional(&state.db)
    .await?;

    let (id, revoked_at) = row.ok_or(ApiError::NotFound)?;
    Ok(Json(RevokeResponse {
        id,
        revoked_at: revoked_at.expect("revoked_at is non-null after COALESCE UPDATE"),
    }))
}

// --- Common ------------------------------------------------------------------

#[derive(Serialize)]
pub struct ListResponse<T> {
    pub data: Vec<T>,
}

// --- Customers ---------------------------------------------------------------

#[derive(Deserialize)]
pub struct CreateCustomerRequest {
    pub name: String,
    pub email: String,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Customer {
    pub id: Uuid,
    pub name: String,
    pub email: String,
    pub created_at: DateTime<Utc>,
}

pub async fn create_customer(
    State(state): State<AppState>,
    Extension(business_id): Extension<BusinessId>,
    Json(req): Json<CreateCustomerRequest>,
) -> Result<(StatusCode, Json<Customer>), ApiError> {
    let name = req.name.trim();
    let email = req.email.trim();
    if name.is_empty() {
        return Err(ApiError::BadRequest("name is required".into()));
    }
    if email.is_empty() {
        return Err(ApiError::BadRequest("email is required".into()));
    }

    let row: Customer = sqlx::query_as(
        "INSERT INTO customers (business_id, name, email)
         VALUES ($1, $2, $3)
         RETURNING id, name, email, created_at",
    )
    .bind(business_id.0)
    .bind(name)
    .bind(email)
    .fetch_one(&state.db)
    .await?;

    Ok((StatusCode::CREATED, Json(row)))
}

pub async fn get_customer(
    State(state): State<AppState>,
    Extension(business_id): Extension<BusinessId>,
    Path(id): Path<Uuid>,
) -> Result<Json<Customer>, ApiError> {
    let row: Option<Customer> = sqlx::query_as(
        "SELECT id, name, email, created_at
         FROM customers WHERE id = $1 AND business_id = $2",
    )
    .bind(id)
    .bind(business_id.0)
    .fetch_optional(&state.db)
    .await?;
    row.map(Json).ok_or(ApiError::NotFound)
}

pub async fn list_customers(
    State(state): State<AppState>,
    Extension(business_id): Extension<BusinessId>,
) -> Result<Json<ListResponse<Customer>>, ApiError> {
    let rows: Vec<Customer> = sqlx::query_as(
        "SELECT id, name, email, created_at
         FROM customers WHERE business_id = $1
         ORDER BY created_at DESC",
    )
    .bind(business_id.0)
    .fetch_all(&state.db)
    .await?;
    Ok(Json(ListResponse { data: rows }))
}

// --- Invoices ----------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LineItem {
    pub description: String,
    pub quantity: i32,
    pub unit_amount_cents: i64,
}

#[derive(Deserialize)]
pub struct CreateInvoiceRequest {
    pub customer_id: Uuid,
    pub line_items: Vec<LineItem>,
    pub due_date: NaiveDate,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Invoice {
    pub id: Uuid,
    pub customer_id: Uuid,
    pub state: String,
    pub total_cents: i64,
    pub line_items: DbJson<Vec<LineItem>>,
    pub due_date: NaiveDate,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

// Server computes total_cents from line_items; client-supplied totals are not
// trusted. Integer math throughout with checked_mul/checked_add — any overflow
// is rejected at the API edge rather than silently wrapping.
pub async fn create_invoice(
    State(state): State<AppState>,
    Extension(business_id): Extension<BusinessId>,
    Json(req): Json<CreateInvoiceRequest>,
) -> Result<(StatusCode, Json<Invoice>), ApiError> {
    if req.line_items.is_empty() {
        return Err(ApiError::BadRequest("line_items cannot be empty".into()));
    }

    let mut total: i64 = 0;
    for (idx, item) in req.line_items.iter().enumerate() {
        if item.description.trim().is_empty() {
            return Err(ApiError::BadRequest(format!(
                "line_items[{idx}].description is required"
            )));
        }
        if item.quantity < 1 {
            return Err(ApiError::BadRequest(format!(
                "line_items[{idx}].quantity must be >= 1"
            )));
        }
        if item.unit_amount_cents < 0 {
            return Err(ApiError::BadRequest(format!(
                "line_items[{idx}].unit_amount_cents must be >= 0"
            )));
        }
        let line = i64::from(item.quantity)
            .checked_mul(item.unit_amount_cents)
            .ok_or_else(|| {
                ApiError::BadRequest(format!("line_items[{idx}] amount overflows i64"))
            })?;
        total = total
            .checked_add(line)
            .ok_or_else(|| ApiError::BadRequest("invoice total overflows i64".into()))?;
    }

    // Tenant-scoped customer check. If the id is unknown OR belongs to another
    // business we return the same 400 — we don't leak existence across tenants.
    let owner: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM customers WHERE id = $1 AND business_id = $2",
    )
    .bind(req.customer_id)
    .bind(business_id.0)
    .fetch_optional(&state.db)
    .await?;
    if owner.is_none() {
        return Err(ApiError::BadRequest("customer_id does not exist".into()));
    }

    let row: Invoice = sqlx::query_as(
        "INSERT INTO invoices
            (business_id, customer_id, state, total_cents, line_items, due_date)
         VALUES ($1, $2, 'open', $3, $4, $5)
         RETURNING id, customer_id, state, total_cents, line_items, due_date,
                   created_at, updated_at",
    )
    .bind(business_id.0)
    .bind(req.customer_id)
    .bind(total)
    .bind(DbJson(req.line_items))
    .bind(req.due_date)
    .fetch_one(&state.db)
    .await?;

    Ok((StatusCode::CREATED, Json(row)))
}

pub async fn get_invoice(
    State(state): State<AppState>,
    Extension(business_id): Extension<BusinessId>,
    Path(id): Path<Uuid>,
) -> Result<Json<Invoice>, ApiError> {
    let row: Option<Invoice> = sqlx::query_as(
        "SELECT id, customer_id, state, total_cents, line_items, due_date,
                created_at, updated_at
         FROM invoices WHERE id = $1 AND business_id = $2",
    )
    .bind(id)
    .bind(business_id.0)
    .fetch_optional(&state.db)
    .await?;
    row.map(Json).ok_or(ApiError::NotFound)
}

#[derive(Deserialize)]
pub struct ListInvoicesQuery {
    pub state: Option<String>,
}

pub async fn list_invoices(
    State(state): State<AppState>,
    Extension(business_id): Extension<BusinessId>,
    Query(q): Query<ListInvoicesQuery>,
) -> Result<Json<ListResponse<Invoice>>, ApiError> {
    if let Some(s) = q.state.as_deref() {
        if !matches!(s, "open" | "processing" | "paid") {
            return Err(ApiError::BadRequest(format!(
                "invalid state '{s}': must be open|processing|paid"
            )));
        }
    }

    // Two near-identical queries instead of dynamic SQL — sqlx compile-time
    // checks stay sharp and there are only two cases.
    let rows: Vec<Invoice> = match q.state {
        Some(s) => sqlx::query_as(
            "SELECT id, customer_id, state, total_cents, line_items, due_date,
                    created_at, updated_at
             FROM invoices
             WHERE business_id = $1 AND state = $2
             ORDER BY created_at DESC",
        )
        .bind(business_id.0)
        .bind(s)
        .fetch_all(&state.db)
        .await?,
        None => sqlx::query_as(
            "SELECT id, customer_id, state, total_cents, line_items, due_date,
                    created_at, updated_at
             FROM invoices
             WHERE business_id = $1
             ORDER BY created_at DESC",
        )
        .bind(business_id.0)
        .fetch_all(&state.db)
        .await?,
    };

    Ok(Json(ListResponse { data: rows }))
}

// --- Payment attempts --------------------------------------------------------

#[derive(Deserialize)]
pub struct PayRequest {
    pub card_token: String,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct PaymentAttempt {
    pub id: Uuid,
    pub invoice_id: Uuid,
    pub status: String,
    pub psp_ref: Option<String>,
    pub failure_code: Option<String>,
    pub created_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
}

fn sha256_hex(s: &str) -> String {
    let digest = Sha256::digest(s.as_bytes());
    hex::encode(digest)
}

fn require_idempotency_key(headers: &HeaderMap) -> Result<String, ApiError> {
    let raw = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| ApiError::BadRequest("idempotency-key header is required".into()))?;
    if raw.trim().is_empty() {
        return Err(ApiError::BadRequest("idempotency-key cannot be empty".into()));
    }
    Ok(raw.to_owned())
}

// Existing-attempt projection. response_snapshot is JSONB; we read it as Value
// and either replay it (terminal) or ignore it (pending).
#[derive(sqlx::FromRow)]
struct ExistingAttempt {
    id: Uuid,
    status: String,
    request_hash: String,
    response_snapshot: Option<Value>,
}

// 0-row gate: either the invoice doesn't exist for this tenant (→ 404) or it's
// not in `open` (→ 409 with the current_state so the caller knows what to do).
async fn classify_gate_failure(
    db: &PgPool,
    business_id: Uuid,
    invoice_id: Uuid,
) -> (StatusCode, Json<Value>) {
    let state: Option<String> = sqlx::query_scalar(
        "SELECT state FROM invoices WHERE id = $1 AND business_id = $2",
    )
    .bind(invoice_id)
    .bind(business_id)
    .fetch_optional(db)
    .await
    .ok()
    .flatten();

    match state {
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": { "code": "not_found", "message": "invoice not found" } })),
        ),
        Some(s) => (
            StatusCode::CONFLICT,
            Json(json!({
                "error": {
                    "code": "conflict",
                    "message": "invoice not in open state",
                    "current_state": s,
                }
            })),
        ),
    }
}

pub async fn pay_invoice(
    State(state): State<AppState>,
    Extension(business_id): Extension<BusinessId>,
    Path(invoice_id): Path<Uuid>,
    headers: HeaderMap,
    Json(req): Json<PayRequest>,
) -> Result<axum::response::Response, ApiError> {
    // ---- [1] Validate inputs.
    let idem_key = require_idempotency_key(&headers)?;
    if req.card_token.trim().is_empty() {
        return Err(ApiError::BadRequest("card_token is required".into()));
    }

    // Canonical hash includes invoice_id so reusing a key across invoices is a
    // hash mismatch → 422 (caller bug).
    let canonical = json!({
        "invoice_id": invoice_id,
        "card_token": req.card_token,
    })
    .to_string();
    let request_hash = sha256_hex(&canonical);

    // ---- [2] Idempotency lookup. Catches same-key replays before we touch
    // the invoice gate.
    let existing: Option<ExistingAttempt> = sqlx::query_as(
        "SELECT id, status, request_hash, response_snapshot
         FROM payment_attempts
         WHERE business_id = $1 AND idempotency_key = $2",
    )
    .bind(business_id.0)
    .bind(&idem_key)
    .fetch_optional(&state.db)
    .await?;

    if let Some(prev) = existing {
        if prev.request_hash != request_hash {
            return Err(ApiError::Unprocessable(
                "idempotency_key was used with a different request body".into(),
            ));
        }
        match prev.status.as_str() {
            "succeeded" | "failed" => {
                // Terminal: replay byte-identical snapshot. Snapshot is written
                // in the same tx as the terminal update so it's always present
                // for terminal rows.
                let snap = prev.response_snapshot.ok_or(ApiError::Internal)?;
                return Ok((StatusCode::OK, Json(snap)).into_response());
            }
            "pending" => {
                // Still in flight (sync path returned 202, reconciler hasn't
                // settled yet). Per DESIGN.md §1: 409 with attempt_id so caller
                // polls instead of opening a parallel attempt.
                return Ok((
                    StatusCode::CONFLICT,
                    Json(json!({
                        "error": {
                            "code": "in_flight",
                            "message": "previous attempt with this idempotency key is still in flight",
                            "attempt_id": prev.id,
                        }
                    })),
                )
                    .into_response());
            }
            _ => return Err(ApiError::Internal),
        }
    }

    // ---- [3] Gate + reserve attempt, atomically.
    // The state-conditional UPDATE serializes concurrent /pay on the same
    // invoice — exactly one transaction sees a row. UPDATE precedes INSERT so
    // losers leave no garbage payment_attempt rows (DESIGN.md §3a).
    let mut tx = state.db.begin().await?;

    let gate: Option<(i64,)> = sqlx::query_as(
        "UPDATE invoices SET state = 'processing', updated_at = now()
         WHERE id = $1 AND business_id = $2 AND state = 'open'
         RETURNING total_cents",
    )
    .bind(invoice_id)
    .bind(business_id.0)
    .fetch_optional(&mut *tx)
    .await?;

    let amount_cents = match gate {
        Some((cents,)) => cents,
        None => {
            tx.rollback().await?;
            let (status, body) =
                classify_gate_failure(&state.db, business_id.0, invoice_id).await;
            return Ok((status, body).into_response());
        }
    };

    let attempt_id: Uuid = sqlx::query_scalar(
        "INSERT INTO payment_attempts
            (invoice_id, business_id, idempotency_key, request_hash, status, card_token)
         VALUES ($1, $2, $3, $4, 'pending', $5)
         RETURNING id",
    )
    .bind(invoice_id)
    .bind(business_id.0)
    .bind(&idem_key)
    .bind(&request_hash)
    .bind(&req.card_token)
    .fetch_one(&mut *tx)
    .await?;

    tx.commit().await?;

    // ---- [4] PSP call outside the tx. 5s hard timeout (see DESIGN.md §3b).
    // We forward `attempt_id` (not the client's idempotency_key) as the PSP's
    // Idempotency-Key. Our (business_id, idempotency_key) uniqueness is tenant-
    // scoped; the PSP's keyspace is global from its POV. Using attempt_id keeps
    // them decoupled — two businesses can reuse the same client key without
    // colliding at the PSP. See DESIGN.md §2 ("PSP extension").
    let psp_idem = attempt_id.to_string();
    let outcome = state
        .psp
        .charge(amount_cents, &req.card_token, &psp_idem)
        .await;

    // ---- [5] Settle.
    match outcome {
        PspOutcome::Succeeded { psp_ref } => {
            let body = settle_terminal(
                &state.db,
                business_id.0,
                invoice_id,
                attempt_id,
                &Terminal::Succeeded { psp_ref },
            )
            .await?;
            Ok((StatusCode::OK, Json(body)).into_response())
        }
        PspOutcome::Failed { code } => {
            let body = settle_terminal(
                &state.db,
                business_id.0,
                invoice_id,
                attempt_id,
                &Terminal::Failed { code },
            )
            .await?;
            Ok((StatusCode::OK, Json(body)).into_response())
        }
        PspOutcome::InFlight | PspOutcome::Timeout | PspOutcome::NetworkError(_) => {
            // Non-terminal: leave attempt pending, leave invoice processing.
            // The reconciler will settle later.
            let attempt = read_attempt(&state.db, attempt_id).await?;
            let body = json!({
                "attempt": attempt,
                "invoice_state": "processing",
                "message": "payment in flight; the reconciler will settle and a webhook will fire",
            });
            Ok((StatusCode::ACCEPTED, Json(body)).into_response())
        }
    }
}

pub(crate) enum Terminal {
    Succeeded { psp_ref: String },
    Failed { code: String },
}

// Terminal settlement, one transaction:
//   - UPDATE payment_attempt (conditional on status='pending')
//   - UPDATE invoice (conditional on state='processing')
//   - INSERT webhook_deliveries rows for each registered endpoint
//   - UPDATE payment_attempt.response_snapshot with the final response body
//
// All conditional UPDATEs use the status/state filter so a race with the
// reconciler resolves cleanly: whoever loses no-ops, neither overwrites
// the other, no double webhooks (DESIGN.md §2 reconciler section).
pub(crate) async fn settle_terminal(
    db: &PgPool,
    business_id: Uuid,
    invoice_id: Uuid,
    attempt_id: Uuid,
    outcome: &Terminal,
) -> sqlx::Result<Value> {
    let mut tx = db.begin().await?;

    let (next_status, next_state, event_type, psp_ref, failure_code) = match outcome {
        Terminal::Succeeded { psp_ref } => (
            "succeeded",
            "paid",
            "invoice.paid",
            Some(psp_ref.as_str()),
            None,
        ),
        Terminal::Failed { code } => (
            "failed",
            "open",
            "invoice.payment_failed",
            None,
            Some(code.as_str()),
        ),
    };

    let attempt: PaymentAttempt = sqlx::query_as(
        "UPDATE payment_attempts
         SET status = $1, psp_ref = $2, failure_code = $3, completed_at = now()
         WHERE id = $4 AND status = 'pending'
         RETURNING id, invoice_id, status, psp_ref, failure_code, created_at, completed_at",
    )
    .bind(next_status)
    .bind(psp_ref)
    .bind(failure_code)
    .bind(attempt_id)
    .fetch_one(&mut *tx)
    .await?;

    sqlx::query(
        "UPDATE invoices
         SET state = $1, updated_at = now()
         WHERE id = $2 AND business_id = $3 AND state = 'processing'",
    )
    .bind(next_state)
    .bind(invoice_id)
    .bind(business_id)
    .execute(&mut *tx)
    .await?;

    // Webhook fan-out. Same transaction as the state change — DESIGN.md §4's
    // correctness pin: commit ⇒ delivery guaranteed-eventually, rollback ⇒
    // no ghost notification.
    let payload = json!({
        "event": event_type,
        "invoice_id": invoice_id,
        "attempt_id": attempt_id,
        "psp_ref": psp_ref,
        "failure_code": failure_code,
    });
    sqlx::query(
        "INSERT INTO webhook_deliveries (endpoint_id, event_type, payload)
         SELECT id, $1, $2::jsonb FROM webhook_endpoints WHERE business_id = $3",
    )
    .bind(event_type)
    .bind(&payload)
    .bind(business_id)
    .execute(&mut *tx)
    .await?;

    // Store the response snapshot for future idempotent replays.
    let response = json!({
        "attempt": attempt,
        "invoice_state": next_state,
    });
    sqlx::query("UPDATE payment_attempts SET response_snapshot = $1 WHERE id = $2")
        .bind(&response)
        .bind(attempt_id)
        .execute(&mut *tx)
        .await?;

    tx.commit().await?;
    Ok(response)
}

async fn read_attempt(db: &PgPool, attempt_id: Uuid) -> Result<PaymentAttempt, ApiError> {
    let row: PaymentAttempt = sqlx::query_as(
        "SELECT id, invoice_id, status, psp_ref, failure_code, created_at, completed_at
         FROM payment_attempts WHERE id = $1",
    )
    .bind(attempt_id)
    .fetch_one(db)
    .await?;
    Ok(row)
}

// --- Webhook endpoints -------------------------------------------------------

#[derive(Deserialize)]
pub struct CreateWebhookEndpointRequest {
    pub url: String,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct WebhookEndpoint {
    pub id: Uuid,
    pub url: String,
    /// Returned exactly once at creation, like the API key secret.
    pub signing_secret: String,
    pub created_at: DateTime<Utc>,
}

pub async fn create_webhook_endpoint(
    State(state): State<AppState>,
    Extension(business_id): Extension<BusinessId>,
    Json(req): Json<CreateWebhookEndpointRequest>,
) -> Result<(StatusCode, Json<WebhookEndpoint>), ApiError> {
    if req.url.trim().is_empty() {
        return Err(ApiError::BadRequest("url is required".into()));
    }
    // Re-use the 256-bit base62 key generator for the HMAC secret. Same
    // entropy/format as API keys, same one-time-disclosure pattern.
    let secret = generate_key();

    let row: WebhookEndpoint = sqlx::query_as(
        "INSERT INTO webhook_endpoints (business_id, url, signing_secret)
         VALUES ($1, $2, $3)
         RETURNING id, url, signing_secret, created_at",
    )
    .bind(business_id.0)
    .bind(req.url.trim())
    .bind(&secret)
    .fetch_one(&state.db)
    .await?;

    Ok((StatusCode::CREATED, Json(row)))
}
