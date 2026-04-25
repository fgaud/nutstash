use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use sqlx::SqlitePool;

use crate::storage;
use crate::Account;

#[derive(Clone)]
pub struct AppState {
    pub pool: Arc<SqlitePool>,
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/api/accounts", get(list_accounts))
        .with_state(state)
}

async fn health() -> &'static str {
    "ok"
}

async fn list_accounts(State(state): State<AppState>) -> Result<Json<Vec<Account>>, ApiError> {
    let accounts = storage::repo::list_accounts(&state.pool).await?;
    Ok(Json(accounts))
}

pub struct ApiError(anyhow::Error);

impl<E: Into<anyhow::Error>> From<E> for ApiError {
    fn from(err: E) -> Self {
        ApiError(err.into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> axum::response::Response {
        tracing::error!(error = %self.0, "request failed");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": self.0.to_string() })),
        )
            .into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::open_in_memory;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    async fn test_router() -> Router {
        let pool = open_in_memory().await.unwrap();
        router(AppState {
            pool: Arc::new(pool),
        })
    }

    #[tokio::test]
    async fn health_returns_ok() {
        let app = test_router().await;
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&bytes[..], b"ok");
    }

    #[tokio::test]
    async fn accounts_endpoint_returns_json_list() {
        let app = test_router().await;
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/api/accounts")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let parsed: Vec<Account> = serde_json::from_slice(&bytes).unwrap();
        assert!(parsed.is_empty());
    }

    #[tokio::test]
    async fn accounts_endpoint_reflects_db_rows() {
        let pool = open_in_memory().await.unwrap();
        sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency) \
             VALUES ('Main', 'CIBC', 'checking', 'CAD')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let app = router(AppState {
            pool: Arc::new(pool),
        });

        let res = app
            .oneshot(
                Request::builder()
                    .uri("/api/accounts")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let parsed: Vec<Account> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "Main");
        assert_eq!(parsed[0].institution, "CIBC");
        assert_eq!(parsed[0].currency.code(), "CAD");
    }
}
