// HTTP handlers. Kept in a single module while the surface is small.

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    Extension, Json,
};
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use sqlx::types::Json as DbJson;
use uuid::Uuid;

use crate::{
    auth::{generate_key, hash_key, key_prefix, BusinessId},
    error::ApiError,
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
