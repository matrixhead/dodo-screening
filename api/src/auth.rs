// API-key generation, hashing, and the Bearer-token middleware.
// See DESIGN.md §5 for the model: 32 bytes from OsRng → base62, SHA-256 stored,
// plaintext shown exactly once.

use axum::{
    extract::{Request, State},
    http::header::AUTHORIZATION,
    middleware::Next,
    response::Response,
};
use rand::{rngs::OsRng, RngCore};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{error::ApiError, AppState};

#[derive(Clone, Copy, Debug)]
pub struct BusinessId(pub Uuid);

/// 32 cryptographic random bytes (256 bits) encoded as base62.
///
/// The `base62` crate only encodes `u128`, so we split the 32 bytes into two
/// halves, encode each, and zero-pad to a fixed 22 chars (the width of
/// `base62::encode(u128::MAX)`) so concatenation is unambiguous.
pub fn generate_key() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    let hi = u128::from_be_bytes(bytes[..16].try_into().unwrap());
    let lo = u128::from_be_bytes(bytes[16..].try_into().unwrap());
    format!("{:0>22}{:0>22}", base62::encode(hi), base62::encode(lo))
}

/// SHA-256 of the plaintext key, hex-encoded. The plaintext never lands in the DB.
pub fn hash_key(key: &str) -> String {
    let digest = Sha256::digest(key.as_bytes());
    hex::encode(digest)
}

/// First 8 characters of the key — stored for display ("dk_…") in list responses.
pub fn key_prefix(key: &str) -> String {
    key.chars().take(8).collect()
}

/// Resolve `Authorization: Bearer <key>` → `BusinessId`, reject on miss or revoked.
/// Injects `BusinessId` into request extensions for downstream handlers.
pub async fn require_api_key(
    State(state): State<AppState>,
    mut req: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let key = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .ok_or(ApiError::Unauthorized)?
        .to_owned();

    let hash = hash_key(&key);
    let business_id: Option<Uuid> = sqlx::query_scalar(
        "SELECT business_id FROM api_keys WHERE key_hash = $1 AND revoked_at IS NULL",
    )
    .bind(&hash)
    .fetch_optional(&state.db)
    .await?;

    let business_id = business_id.ok_or(ApiError::Unauthorized)?;
    req.extensions_mut().insert(BusinessId(business_id));
    Ok(next.run(req).await)
}
