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
    use crate::web;
    Router::new()
        .route("/health", get(health))
        .route("/api/accounts", get(list_accounts))
        .route("/", get(web::index))
        .route("/accounts", get(web::accounts_page))
        .route("/transactions", get(web::transactions_page))
        .with_state(state)
}

async fn health() -> &'static str {
    "ok"
}

async fn list_accounts(State(state): State<AppState>) -> Result<Json<Vec<Account>>, ApiError> {
    let accounts = storage::repo::list_accounts(&state.pool).await?;
    Ok(Json(accounts))
}

/// Error wrapper for JSON API handlers under `/api/*`. Renders as a 500 with
/// a `{"error": "..."}` body.
pub struct ApiError(pub(crate) anyhow::Error);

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

/// Error wrapper for HTML page handlers. Renders a minimal HTML error page
/// instead of JSON so a browser shows something usable.
pub struct WebError(pub(crate) anyhow::Error);

impl<E: Into<anyhow::Error>> From<E> for WebError {
    fn from(err: E) -> Self {
        WebError(err.into())
    }
}

impl IntoResponse for WebError {
    fn into_response(self) -> axum::response::Response {
        tracing::error!(error = %self.0, "web request failed");
        let body = format!(
            "<!DOCTYPE html><html><head><meta charset=\"utf-8\">\
             <title>nutstash — error</title></head><body>\
             <h1>Something went wrong</h1><pre>{}</pre></body></html>",
            html_escape(&self.0.to_string()),
        );
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
            body,
        )
            .into_response()
    }
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::open_in_memory;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use sqlx::Row;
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

    async fn get_body(app: Router, uri: &str) -> (StatusCode, String) {
        let res = app
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    async fn seed_data(pool: &SqlitePool) -> (i64, i64) {
        let rogers: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('Rogers WE', 'Rogers Bank', 'credit_card', 'CAD') RETURNING id",
        )
        .fetch_one(pool)
        .await
        .unwrap()
        .get(0);
        let cibc: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('CIBC Dividend', 'CIBC', 'credit_card', 'CAD') RETURNING id",
        )
        .fetch_one(pool)
        .await
        .unwrap()
        .get(0);

        sqlx::query(
            "INSERT INTO transactions (account_id, posted_at, amount, currency,
                 description_raw, merchant, memo)
             VALUES (?, '2026-03-15T00:00:00Z', '12.34', 'CAD',
                     'TEST CAFE', 'TEST CAFE', 'card ****1111'),
                    (?, '2026-03-10T00:00:00Z', '-500.00', 'CAD',
                     'AUTO PAYMENT', NULL, 'card ****1111')",
        )
        .bind(rogers)
        .bind(rogers)
        .execute(pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO transactions (account_id, posted_at, amount, currency,
                 description_raw, merchant, memo)
             VALUES (?, '2026-03-14T00:00:00Z', '100.00', 'CAD',
                     'TEST GROCER, BC', NULL, 'card ****2222')",
        )
        .bind(cibc)
        .execute(pool)
        .await
        .unwrap();

        (rogers, cibc)
    }

    #[tokio::test]
    async fn root_redirects_to_accounts() {
        let pool = open_in_memory().await.unwrap();
        let app = router(AppState {
            pool: Arc::new(pool),
        });
        let res = app
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            res.headers().get("location").unwrap().to_str().unwrap(),
            "/accounts"
        );
    }

    #[tokio::test]
    async fn accounts_page_shows_names_and_balances() {
        let pool = open_in_memory().await.unwrap();
        seed_data(&pool).await;
        let app = router(AppState {
            pool: Arc::new(pool),
        });
        let (status, body) = get_body(app, "/accounts").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Accounts"), "body: {body}");
        assert!(body.contains("Rogers WE"), "body: {body}");
        assert!(body.contains("CIBC Dividend"), "body: {body}");
        // Rogers: 12.34 + (-500.00) = -487.66
        assert!(body.contains("-487.66 CAD"), "body: {body}");
        assert!(body.contains("100.00 CAD"), "body: {body}");
    }

    #[tokio::test]
    async fn transactions_page_lists_all_when_unfiltered() {
        let pool = open_in_memory().await.unwrap();
        seed_data(&pool).await;
        let app = router(AppState {
            pool: Arc::new(pool),
        });
        let (status, body) = get_body(app, "/transactions").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("TEST CAFE"), "body: {body}");
        assert!(body.contains("AUTO PAYMENT"), "body: {body}");
        assert!(body.contains("TEST GROCER, BC"), "body: {body}");
        assert!(body.contains("3 row(s)"), "body: {body}");
    }

    #[tokio::test]
    async fn transactions_page_filters_by_account_id() {
        let pool = open_in_memory().await.unwrap();
        let (rogers, _cibc) = seed_data(&pool).await;
        let app = router(AppState {
            pool: Arc::new(pool),
        });
        let (status, body) = get_body(app, &format!("/transactions?account_id={rogers}")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("TEST CAFE"), "body: {body}");
        assert!(body.contains("AUTO PAYMENT"), "body: {body}");
        assert!(!body.contains("TEST GROCER, BC"), "body: {body}");
        assert!(body.contains("Rogers WE"), "body: {body}");
        assert!(body.contains("2 row(s)"), "body: {body}");
    }

    #[tokio::test]
    async fn transactions_page_shows_empty_state_when_no_rows() {
        let pool = open_in_memory().await.unwrap();
        let app = router(AppState {
            pool: Arc::new(pool),
        });
        let (status, body) = get_body(app, "/transactions").await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains("No transactions match this filter."),
            "body: {body}"
        );
    }
}
