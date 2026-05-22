mod auth;
mod error;
mod handlers;
mod psp;
mod reconciler;
mod webhook_worker;

#[cfg(test)]
mod tests;

use std::{net::SocketAddr, time::Duration};

use axum::{
    extract::State,
    http::StatusCode,
    middleware,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use serde_json::json;
use sqlx::{postgres::PgPoolOptions, PgPool};
use tower_http::trace::TraceLayer;

#[derive(Clone)]
pub struct AppState {
    pub db: PgPool,
    pub psp: psp::PspClient,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "api=info,tower_http=info,sqlx=warn".into()),
        )
        .init();

    let database_url = std::env::var("DATABASE_URL")
        .map_err(|_| anyhow::anyhow!("DATABASE_URL must be set"))?;
    let psp_url =
        std::env::var("PSP_URL").map_err(|_| anyhow::anyhow!("PSP_URL must be set"))?;
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3000);

    let db = PgPoolOptions::new()
        .max_connections(10)
        .acquire_timeout(Duration::from_secs(5))
        .connect(&database_url)
        .await?;

    sqlx::migrate!("./migrations").run(&db).await?;
    tracing::info!("migrations applied");

    let psp = psp::PspClient::new(psp_url, Duration::from_secs(5))?;
    let state = AppState { db, psp };

    // Background reconciler — settles attempts the sync /pay path couldn't
    // resolve (PSP timeout, network error, in-flight 409).
    let _reconciler = reconciler::spawn(state.clone(), reconciler::ReconcilerConfig::default());

    // Webhook delivery worker — drains webhook_deliveries with HMAC-signed
    // POSTs, retries with exponential+jitter backoff, gives up at 8 attempts.
    let _webhook = webhook_worker::spawn(state.clone(), webhook_worker::WorkerConfig::default());

    let app = build_app(state);

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    tracing::info!(%addr, "api listening");
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

pub fn build_app(state: AppState) -> Router {
    // Routes that require a valid, non-revoked API key.
    let protected = Router::<AppState>::new()
        .route("/api-keys", post(handlers::create_api_key))
        .route("/api-keys/{id}/revoke", post(handlers::revoke_api_key))
        .route(
            "/customers",
            post(handlers::create_customer).get(handlers::list_customers),
        )
        .route("/customers/{id}", get(handlers::get_customer))
        .route(
            "/invoices",
            post(handlers::create_invoice).get(handlers::list_invoices),
        )
        .route("/invoices/{id}", get(handlers::get_invoice))
        .route("/invoices/{id}/pay", post(handlers::pay_invoice))
        .route(
            "/webhook-endpoints",
            post(handlers::create_webhook_endpoint),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_api_key,
        ));

    Router::<AppState>::new()
        .route("/health", get(health))
        .route("/businesses", post(handlers::create_business))
        .merge(protected)
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

async fn health(State(state): State<AppState>) -> impl IntoResponse {
    match sqlx::query_scalar::<_, i32>("SELECT 1")
        .fetch_one(&state.db)
        .await
    {
        Ok(_) => (StatusCode::OK, Json(json!({"status": "ok", "db": "ok"}))),
        Err(e) => {
            tracing::error!(error = %e, "health: db check failed");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"status": "degraded", "db": "down"})),
            )
        }
    }
}
