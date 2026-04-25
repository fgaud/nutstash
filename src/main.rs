use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use nutstash::http::{router, AppState};
use tower_http::trace::TraceLayer;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let db_path = std::env::var("NUTSTASH_DB")
        .map(PathBuf::from)
        .unwrap_or_else(|_| default_db_path());
    tracing::info!(path = %db_path.display(), "opening database");
    let pool = nutstash::storage::open(&db_path)
        .await
        .context("open database")?;

    let app = router(AppState {
        pool: Arc::new(pool),
    })
    .layer(TraceLayer::new_for_http());

    let addr: SocketAddr = std::env::var("NUTSTASH_BIND")
        .unwrap_or_else(|_| "127.0.0.1:4545".to_string())
        .parse()
        .context("parse NUTSTASH_BIND")?;
    tracing::info!(%addr, "listening");
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

fn default_db_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".nutstash").join("nutstash.db")
}
