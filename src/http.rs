use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use sqlx::SqlitePool;

/// Upper bound on a single multipart upload. Rogers PDF statements are
/// ~700KB each; the form allows multiple files, and multipart envelopes add
/// overhead on top. 128 MiB covers several years of PDFs in one submission
/// while still refusing absurd uploads.
const UPLOAD_BODY_LIMIT: usize = 128 * 1024 * 1024;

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
        .route(
            "/accounts",
            get(web::accounts_page).post(web::create_account),
        )
        .route("/accounts/:id", post(web::update_account))
        .route("/accounts/:id/edit", get(web::edit_account_page))
        .route("/accounts/:id/delete", post(web::delete_account))
        .route(
            "/accounts/:id/import",
            post(web::import_into_account).layer(DefaultBodyLimit::max(UPLOAD_BODY_LIMIT)),
        )
        .route("/transactions", get(web::transactions_page))
        .route("/spending", get(web::spending_page))
        .route("/income", get(web::income_page))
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
             VALUES ('Main', 'CIBC', 'Cash', 'CAD')",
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
        assert_eq!(parsed[0].institution, crate::Institution::Cibc);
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
             VALUES ('Rogers WE', 'Rogers', 'CreditCard', 'CAD') RETURNING id",
        )
        .fetch_one(pool)
        .await
        .unwrap()
        .get(0);
        let cibc: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('CIBC Dividend', 'CIBC', 'CreditCard', 'CAD') RETURNING id",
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
        // Rogers CSV sum = 12.34 + (-500.00) = -487.66. Inverted for the
        // CreditCard holder: they're in credit $487.66, shown green.
        assert!(body.contains("487.66 CAD"), "body: {body}");
        assert!(!body.contains("-487.66 CAD"), "body: {body}");
        assert!(body.contains("100.00 CAD"), "body: {body}");
    }

    #[tokio::test]
    async fn credit_card_balance_flips_sign_and_color() {
        // A CC with a positive CSV sum means the user owes money.
        let pool = open_in_memory().await.unwrap();
        let cc: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('Owed', 'CIBC', 'CreditCard', 'CAD') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        sqlx::query(
            "INSERT INTO transactions (account_id, posted_at, amount, currency, description_raw)
             VALUES (?, '2026-04-10T00:00:00Z', '150.00', 'CAD', 'BIG CHARGE')",
        )
        .bind(cc)
        .execute(&pool)
        .await
        .unwrap();

        let app = router(AppState {
            pool: Arc::new(pool),
        });
        let (status, body) = get_body(app, "/accounts").await;
        assert_eq!(status, StatusCode::OK);
        // Owed $150 shows as -150.00 with neg (red).
        assert!(body.contains("-150.00 CAD"), "body: {body}");
        let owed = body.find("Owed").unwrap();
        let tail = &body[owed..];
        let amt = tail.find("class=\"num").unwrap();
        assert!(
            tail[amt..].starts_with("class=\"num neg\""),
            "owed balance should be red: {}",
            &tail[amt..amt + 40]
        );
    }

    #[tokio::test]
    async fn accounts_page_renders_per_currency_balances_for_multi_currency_account() {
        // Multi-currency accounts render one line per currency pocket, each
        // with its own sign class. No single-number aggregate.
        let pool = open_in_memory().await.unwrap();
        let acct: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency, multi_currency)
             VALUES ('Wise', 'Wise', 'Cash', 'CAD', 1) RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        sqlx::query(
            "INSERT INTO transactions (account_id, posted_at, amount, currency, description_raw)
             VALUES (?, '2026-04-10T00:00:00Z', '100.00', 'CAD', 'a'),
                    (?, '2026-04-11T00:00:00Z', '7.50', 'USD', 'b'),
                    (?, '2026-04-12T00:00:00Z', '-3.00', 'EUR', 'c')",
        )
        .bind(acct)
        .bind(acct)
        .bind(acct)
        .execute(&pool)
        .await
        .unwrap();

        let app = router(AppState {
            pool: Arc::new(pool),
        });
        let (status, body) = get_body(app, "/accounts").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("100.00 CAD"), "body: {body}");
        assert!(body.contains("7.50 USD"), "body: {body}");
        assert!(body.contains("-3.00 EUR"), "body: {body}");
        // The negative EUR pocket should carry the neg class.
        assert!(body.contains("class=\"num neg\">-3.00 EUR"), "body: {body}");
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
    async fn transactions_page_treats_empty_account_id_as_all() {
        // The filter form submits `account_id=` (empty) for "All accounts".
        // That must not 500 on query-string parsing.
        let pool = open_in_memory().await.unwrap();
        seed_data(&pool).await;
        let app = router(AppState {
            pool: Arc::new(pool),
        });
        let (status, body) = get_body(app, "/transactions?account_id=").await;
        assert_eq!(status, StatusCode::OK);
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
    async fn credit_card_charges_are_red_and_payments_are_green() {
        // For a CreditCard account the CSVs store charges as positive (new
        // debt → red) and payments/refunds as negative (money back → green).
        let pool = open_in_memory().await.unwrap();
        let (rogers, _cibc) = seed_data(&pool).await;
        let app = router(AppState {
            pool: Arc::new(pool),
        });
        let (status, body) = get_body(app, &format!("/transactions?account_id={rogers}")).await;
        assert_eq!(status, StatusCode::OK);

        // TEST CAFE: +12.34 on a CreditCard → red (neg class).
        let cafe = body.find("TEST CAFE").expect("TEST CAFE row");
        let cafe_tail = &body[cafe..];
        let next_amount = cafe_tail.find("class=\"num").expect("amount cell");
        assert!(
            cafe_tail[next_amount..].starts_with("class=\"num neg\""),
            "charge should be red: {}",
            &cafe_tail[next_amount..next_amount + 40]
        );

        // AUTO PAYMENT: -500.00 on a CreditCard → green (pos class).
        let pay = body.find("AUTO PAYMENT").expect("AUTO PAYMENT row");
        let pay_tail = &body[pay..];
        let pay_amount = pay_tail.find("class=\"num").expect("amount cell");
        assert!(
            pay_tail[pay_amount..].starts_with("class=\"num pos\""),
            "payment should be green: {}",
            &pay_tail[pay_amount..pay_amount + 40]
        );
    }

    #[tokio::test]
    async fn cash_account_colors_match_sign() {
        // Asset account: positive → green, negative → red.
        let pool = open_in_memory().await.unwrap();
        let cash: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('Chequing', 'CIBC', 'Cash', 'CAD') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        sqlx::query(
            "INSERT INTO transactions (account_id, posted_at, amount, currency, description_raw)
             VALUES (?, '2026-04-01T00:00:00Z', '250.00', 'CAD', 'DEPOSIT'),
                    (?, '2026-04-02T00:00:00Z', '-40.00', 'CAD', 'WITHDRAWAL')",
        )
        .bind(cash)
        .bind(cash)
        .execute(&pool)
        .await
        .unwrap();
        let app = router(AppState {
            pool: Arc::new(pool),
        });
        let (status, body) = get_body(app, &format!("/transactions?account_id={cash}")).await;
        assert_eq!(status, StatusCode::OK);

        let deposit = body.find("DEPOSIT").unwrap();
        let tail = &body[deposit..];
        let amt = tail.find("class=\"num").unwrap();
        assert!(
            tail[amt..].starts_with("class=\"num pos\""),
            "deposit should be green: {}",
            &tail[amt..amt + 40]
        );

        let withdraw = body.find("WITHDRAWAL").unwrap();
        let tail = &body[withdraw..];
        let amt = tail.find("class=\"num").unwrap();
        assert!(
            tail[amt..].starts_with("class=\"num neg\""),
            "withdrawal should be red: {}",
            &tail[amt..amt + 40]
        );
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

    #[tokio::test]
    async fn create_account_inserts_row_and_redirects() {
        let pool = open_in_memory().await.unwrap();
        let app = router(AppState {
            pool: Arc::new(pool.clone()),
        });
        let body = form_urlencoded::Serializer::new(String::new())
            .append_pair("name", "  Brand New  ")
            .append_pair("institution", "CIBC")
            .append_pair("kind", "CreditCard")
            .append_pair("currency", "CAD")
            .finish();
        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/accounts")
                    .header(
                        axum::http::header::CONTENT_TYPE,
                        "application/x-www-form-urlencoded",
                    )
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let location = res.headers().get("location").unwrap().to_str().unwrap();
        assert!(
            location.starts_with("/accounts?created=Brand+New")
                || location.starts_with("/accounts?created=Brand%20New"),
            "location: {location}"
        );

        let name: (String,) = sqlx::query_as("SELECT name FROM accounts")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(name.0, "Brand New", "name must be trimmed");
    }

    #[tokio::test]
    async fn create_account_rejects_blank_name() {
        let pool = open_in_memory().await.unwrap();
        let app = router(AppState {
            pool: Arc::new(pool.clone()),
        });
        let body = form_urlencoded::Serializer::new(String::new())
            .append_pair("name", "   ")
            .append_pair("institution", "CIBC")
            .append_pair("kind", "CreditCard")
            .append_pair("currency", "CAD")
            .finish();
        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/accounts")
                    .header(
                        axum::http::header::CONTENT_TYPE,
                        "application/x-www-form-urlencoded",
                    )
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);

        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM accounts")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count.0, 0);
    }

    fn multipart_body(boundary: &str, source: &str, filename: &str, file_bytes: &[u8]) -> Vec<u8> {
        multipart_body_many(boundary, source, &[(filename, file_bytes)])
    }

    fn multipart_body_many(boundary: &str, source: &str, files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        out.extend_from_slice(b"Content-Disposition: form-data; name=\"source\"\r\n\r\n");
        out.extend_from_slice(source.as_bytes());
        out.extend_from_slice(b"\r\n");
        for (filename, bytes) in files {
            out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
            out.extend_from_slice(
                format!(
                    "Content-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n"
                )
                .as_bytes(),
            );
            out.extend_from_slice(b"Content-Type: text/csv\r\n\r\n");
            out.extend_from_slice(bytes);
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        out
    }

    #[tokio::test]
    async fn import_upload_inserts_rows_and_redirects_with_summary() {
        let pool = open_in_memory().await.unwrap();
        let acct: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('Rogers WE', 'Rogers', 'CreditCard', 'CAD') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        let app = router(AppState {
            pool: Arc::new(pool.clone()),
        });

        let csv = include_bytes!("../tests/fixtures/rogers_sample.csv");
        let boundary = "----nutstashboundary";
        let body = multipart_body(boundary, "rogers", "statement.csv", csv);

        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/accounts/{acct}/import"))
                    .header(
                        axum::http::header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let location = res.headers().get("location").unwrap().to_str().unwrap();
        assert!(
            location.contains("imported=Rogers+WE"),
            "location: {location}"
        );
        assert!(location.contains("total=4"), "location: {location}");
        assert!(location.contains("inserted=4"), "location: {location}");
        assert!(location.contains("skipped=0"), "location: {location}");

        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM transactions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count.0, 4);
    }

    #[tokio::test]
    async fn import_upload_aggregates_multiple_files() {
        let pool = open_in_memory().await.unwrap();
        let acct: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('Rogers WE', 'Rogers', 'CreditCard', 'CAD') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        let app = router(AppState {
            pool: Arc::new(pool.clone()),
        });

        let csv_a = include_bytes!("../tests/fixtures/rogers_sample.csv");
        // Fabricate a second CSV whose rows don't hash-collide with csv_a by
        // using different reference numbers and amounts. Same header.
        let header = "Date,Posted Date,Reference Number,Activity Type,Activity Status,\
            Card Number,Merchant Category Description,Merchant Name,Merchant City,\
            Merchant State or Province,Merchant Country Code,Merchant Postal Code,\
            Amount,Rewards,Name on Card";
        let csv_b = format!(
            "{header}\n\
             2026-04-01,2026-04-02,\"44444444444444444444444\",TRANS,APPROVED,\
             ************1111,Eating Places and Restaurants,TEST CAFE TWO,VANCOUVER,BC,\
             CAN,V6B0A1,$7.50,,TESTER ONE\n\
             2026-04-03,2026-04-04,\"55555555555555555555555\",TRANS,APPROVED,\
             ************1111,Grocery Stores and Supermarkets,TEST GROCER TWO,VANCOUVER,\
             BC,CAN,V6B0A1,$42.00,,TESTER ONE\n"
        );

        let boundary = "----nutstashboundary";
        let body = multipart_body_many(
            boundary,
            "rogers",
            &[("march.csv", csv_a), ("april.csv", csv_b.as_bytes())],
        );

        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/accounts/{acct}/import"))
                    .header(
                        axum::http::header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let location = res.headers().get("location").unwrap().to_str().unwrap();
        assert!(location.contains("files=2"), "location: {location}");
        assert!(location.contains("total=6"), "location: {location}");
        assert!(location.contains("inserted=6"), "location: {location}");
        assert!(location.contains("skipped=0"), "location: {location}");

        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM transactions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count.0, 6);
    }

    #[tokio::test]
    async fn import_upload_auto_detects_rogers_csv() {
        // source=auto (the default) must sniff the CSV header and route to
        // the Rogers importer; the inserted row count is the proof.
        let pool = open_in_memory().await.unwrap();
        let acct: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('Rogers WE', 'Rogers', 'CreditCard', 'CAD') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        let app = router(AppState {
            pool: Arc::new(pool.clone()),
        });

        let csv = include_bytes!("../tests/fixtures/rogers_sample.csv");
        let boundary = "----nutstashboundary";
        let body = multipart_body(boundary, "auto", "statement.csv", csv);

        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/accounts/{acct}/import"))
                    .header(
                        axum::http::header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let location = res.headers().get("location").unwrap().to_str().unwrap();
        assert!(location.contains("inserted=4"), "location: {location}");

        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM transactions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count.0, 4);
    }

    #[tokio::test]
    async fn import_upload_auto_detect_failure_flashes_error() {
        // An unrecognizable file under source=auto must surface a clear
        // "could not auto-detect" flash, not a 500 or a partial import.
        let pool = open_in_memory().await.unwrap();
        let acct: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('Rogers WE', 'Rogers', 'CreditCard', 'CAD') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        let app = router(AppState {
            pool: Arc::new(pool),
        });

        let boundary = "----nutstashboundary";
        let body = multipart_body(
            boundary,
            "auto",
            "weird.txt",
            b"not,a,known,shape\n1,2,3,4\n",
        );

        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/accounts/{acct}/import"))
                    .header(
                        axum::http::header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let location = res.headers().get("location").unwrap().to_str().unwrap();
        assert!(location.starts_with("/accounts?error="), "loc: {location}");
        assert!(location.contains("auto-detect"), "loc: {location}");
    }

    #[tokio::test]
    async fn import_upload_rejects_unknown_source() {
        let pool = open_in_memory().await.unwrap();
        let acct: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('A', 'Rogers', 'CreditCard', 'CAD') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        let app = router(AppState {
            pool: Arc::new(pool.clone()),
        });

        let boundary = "----nutstashboundary";
        let body = multipart_body(boundary, "wellsfargo", "statement.csv", b"x,y,z\n1,2,3\n");

        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/accounts/{acct}/import"))
                    .header(
                        axum::http::header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let location = res.headers().get("location").unwrap().to_str().unwrap();
        assert!(location.starts_with("/accounts?error="), "loc: {location}");
        assert!(location.contains("unknown+source"), "loc: {location}");
    }

    #[tokio::test]
    async fn import_upload_without_files_redirects_with_flash() {
        // Browsers shouldn't let this through thanks to `required`, but the
        // server must not crash if someone submits without a file part.
        let pool = open_in_memory().await.unwrap();
        let acct: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('A', 'Rogers', 'CreditCard', 'CAD') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        let app = router(AppState {
            pool: Arc::new(pool),
        });

        let boundary = "----nutstashboundary";
        let body = multipart_body_many(boundary, "rogers", &[]);

        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/accounts/{acct}/import"))
                    .header(
                        axum::http::header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let location = res.headers().get("location").unwrap().to_str().unwrap();
        assert!(location.starts_with("/accounts?error="), "loc: {location}");
        assert!(location.contains("no+file"), "loc: {location}");
    }

    #[tokio::test]
    async fn import_upload_parse_error_redirects_with_flash() {
        // User picks Rogers in the dropdown but uploads a CIBC file (or any
        // file whose header doesn't match). The handler must redirect to
        // /accounts with an error flash, not return a 500.
        let pool = open_in_memory().await.unwrap();
        let acct: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('A', 'Rogers', 'CreditCard', 'CAD') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        let app = router(AppState {
            pool: Arc::new(pool.clone()),
        });

        // Rogers parser expects headers including `Date`. A CIBC-style
        // headerless file makes line 1 the "header" (no Date column) and
        // line 2 a data row that fails to deserialize — matching the
        // real-world "wrong kind selected" mistake.
        let wrong = b"2026-03-15,TEST GROCER,100.00,,\n2026-03-16,TEST CAFE,50.00,,\n";
        let boundary = "----nutstashboundary";
        let body = multipart_body(boundary, "rogers", "cibc-by-mistake.csv", wrong);

        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/accounts/{acct}/import"))
                    .header(
                        axum::http::header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let location = res.headers().get("location").unwrap().to_str().unwrap();
        assert!(location.starts_with("/accounts?error="), "loc: {location}");
        assert!(
            location.contains("cibc-by-mistake.csv"),
            "error flash should name the offending file; loc: {location}"
        );

        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM transactions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count.0, 0);
    }

    #[tokio::test]
    async fn import_upload_continues_past_bad_file_and_reports_it() {
        // Mixed batch: one good Rogers CSV + one file whose bytes the
        // chosen importer rejects. The good file must still import; the
        // flash must include both the success summary and the error.
        let pool = open_in_memory().await.unwrap();
        let acct: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('Rogers WE', 'Rogers', 'CreditCard', 'CAD') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        let app = router(AppState {
            pool: Arc::new(pool.clone()),
        });

        let good_csv = include_bytes!("../tests/fixtures/rogers_sample.csv");
        // Header-less two-row file: the Rogers deserializer treats line 1
        // as the header and then fails on line 2 because the column names
        // don't include the required `Date`.
        let bad_bytes = b"2026-03-15,TEST GROCER,100.00,,\n2026-03-16,TEST CAFE,50.00,,\n";
        let boundary = "----nutstashboundary";
        let body = multipart_body_many(
            boundary,
            "rogers",
            &[("good.csv", good_csv), ("bad.csv", bad_bytes)],
        );

        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/accounts/{acct}/import"))
                    .header(
                        axum::http::header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let location = res.headers().get("location").unwrap().to_str().unwrap();
        assert!(location.contains("imported="), "loc: {location}");
        assert!(location.contains("files=1"), "loc: {location}");
        assert!(location.contains("inserted=4"), "loc: {location}");
        assert!(location.contains("error="), "loc: {location}");
        assert!(location.contains("bad.csv"), "loc: {location}");

        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM transactions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            count.0, 4,
            "good file must persist even though bad file failed"
        );
    }

    #[tokio::test]
    async fn accounts_page_offers_rogers_pdf_option_and_accepts_pdfs() {
        let pool = open_in_memory().await.unwrap();
        seed_data(&pool).await;
        let app = router(AppState {
            pool: Arc::new(pool),
        });
        let (status, body) = get_body(app, "/accounts").await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains(r#"value="rogers_pdf""#),
            "rogers_pdf dropdown option missing; body: {body}"
        );
        assert!(body.contains(".pdf"), ".pdf accept missing; body: {body}");
        assert!(
            body.contains("application/pdf"),
            "application/pdf accept missing; body: {body}"
        );
    }

    #[tokio::test]
    async fn import_upload_rogers_pdf_with_bad_bytes_redirects_with_flash() {
        // We don't synthesize PDFs in tests; feed bytes that aren't a PDF
        // and expect the parse failure to surface as an error flash rather
        // than a 500.
        let pool = open_in_memory().await.unwrap();
        let acct: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('Rogers WE', 'Rogers', 'CreditCard', 'CAD') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        let app = router(AppState {
            pool: Arc::new(pool.clone()),
        });

        let boundary = "----nutstashboundary";
        let body = multipart_body(boundary, "rogers_pdf", "not-a-pdf.pdf", b"not a pdf");

        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/accounts/{acct}/import"))
                    .header(
                        axum::http::header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let location = res.headers().get("location").unwrap().to_str().unwrap();
        assert!(location.starts_with("/accounts?error="), "loc: {location}");
        assert!(
            location.contains("not-a-pdf.pdf"),
            "error flash should name the offending file; loc: {location}"
        );
    }

    #[tokio::test]
    async fn edit_account_page_renders_current_values() {
        let pool = open_in_memory().await.unwrap();
        let acct: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('Rogers WE', 'Rogers', 'CreditCard', 'CAD') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        let app = router(AppState {
            pool: Arc::new(pool),
        });
        let (status, body) = get_body(app, &format!("/accounts/{acct}/edit")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Rogers WE"), "body: {body}");
        // The Rogers <option> must carry `selected` so the dropdown opens
        // on the account's current institution. Match the full opening tag
        // so a stray `selected` on some other <option> doesn't pass this.
        assert!(
            body.contains(
                r#"<option value="Rogers" data-kinds="CreditCard" data-currencies="CAD" selected"#
            ),
            "Rogers option must be pre-selected; body: {body}"
        );
        // Same for the Kind dropdown.
        assert!(
            body.contains(r#"<option value="CreditCard" selected"#),
            "CreditCard kind must be pre-selected; body: {body}"
        );
        // And the Currency dropdown.
        assert!(
            body.contains(r#"<option value="CAD" selected"#),
            "CAD currency must be pre-selected; body: {body}"
        );
    }

    #[tokio::test]
    async fn new_account_form_exposes_currency_narrowing_for_wealthsimple() {
        // The new-account form must carry `data-currencies` per institution
        // so the JS can narrow the Currency dropdown. Wealthsimple is the
        // only institution today that offers USD; everything else is CAD-
        // only. Test both halves so a regression on either surfaces here.
        let pool = open_in_memory().await.unwrap();
        let app = router(AppState {
            pool: Arc::new(pool),
        });
        let (status, body) = get_body(app, "/accounts").await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains(r#"data-currency-target="new-account-currency""#),
            "institution <select> must carry data-currency-target: {body}"
        );
        assert!(
            body.contains(r#"<option value="Wealthsimple" data-kinds="CreditCard,Cash,Investment" data-currencies="CAD,USD""#),
            "Wealthsimple option must advertise CAD,USD: {body}"
        );
        assert!(
            body.contains(
                r#"<option value="Rogers" data-kinds="CreditCard" data-currencies="CAD""#
            ),
            "Rogers option must advertise CAD only: {body}"
        );
        assert!(
            body.contains(r#"<select id="new-account-currency""#),
            "currency select id must be new-account-currency: {body}"
        );
        assert!(
            body.contains(r#"<option value="USD""#),
            "USD option must appear: {body}"
        );
    }

    #[tokio::test]
    async fn new_account_form_exposes_registration_narrowing_by_kind() {
        // The new-account form must carry the data-attributes the JS uses
        // to hide the registration <select> for `CreditCard` and show it
        // for `Cash` / `Investment`. Also verify all four registration
        // options are rendered, matching the DB CHECK from migration 0012.
        let pool = open_in_memory().await.unwrap();
        let app = router(AppState {
            pool: Arc::new(pool),
        });
        let (status, body) = get_body(app, "/accounts").await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains(r#"data-registration-target="new-account-registration""#),
            "kind <select> must carry data-registration-target: {body}"
        );
        assert!(
            body.contains(r#"<option value="CreditCard" data-registration-required="0""#),
            "CreditCard option must advertise registration-required=0: {body}"
        );
        assert!(
            body.contains(r#"<option value="Cash" data-registration-required="1""#),
            "Cash option must advertise registration-required=1: {body}"
        );
        assert!(
            body.contains(r#"<option value="Investment" data-registration-required="1""#),
            "Investment option must advertise registration-required=1: {body}"
        );
        assert!(
            body.contains(r#"<select id="new-account-registration" name="registration""#),
            "registration <select> must be present with the right id/name: {body}"
        );
        for label in ["RRSP", "TFSA", "RESP", "Non-registered"] {
            assert!(
                body.contains(label),
                "registration option {label:?} missing: {body}"
            );
        }
    }

    #[tokio::test]
    async fn update_account_persists_new_values() {
        // Seed a CIBC/CreditCard account, then flip it to Wise/Cash. Wise's
        // profile also flips `multi_currency` on, so the update round-trip
        // covers the institution-derived fields too.
        let pool = open_in_memory().await.unwrap();
        let acct: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('Old', 'CIBC', 'CreditCard', 'CAD') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        let app = router(AppState {
            pool: Arc::new(pool.clone()),
        });
        let body = form_urlencoded::Serializer::new(String::new())
            .append_pair("name", "New Name")
            .append_pair("institution", "Wise")
            .append_pair("kind", "Cash")
            .append_pair("currency", "CAD")
            .append_pair("registration", "NonRegistered")
            .finish();
        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/accounts/{acct}"))
                    .header(
                        axum::http::header::CONTENT_TYPE,
                        "application/x-www-form-urlencoded",
                    )
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let row: (String, String, String, String, i64) = sqlx::query_as(
            "SELECT name, institution, kind, currency, multi_currency FROM accounts WHERE id = ?",
        )
        .bind(acct)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0, "New Name");
        assert_eq!(row.1, "Wise");
        assert_eq!(row.2, "Cash");
        assert_eq!(row.3, "CAD");
        assert_eq!(row.4, 1);
    }

    #[tokio::test]
    async fn spending_page_renders_empty_state_with_nav_link() {
        let pool = open_in_memory().await.unwrap();
        let app = router(AppState {
            pool: Arc::new(pool),
        });
        let (status, body) = get_body(app, "/spending").await;
        assert_eq!(status, StatusCode::OK);
        // Nav always has Spending and Income.
        assert!(
            body.contains(r#"href="/spending""#),
            "nav link missing: {body}"
        );
        assert!(
            body.contains(r#"href="/income""#),
            "income nav link missing: {body}"
        );
        // Empty state (no transactions in window).
        assert!(body.contains("No spending in this window"), "body: {body}");
        assert!(
            !body.contains("<canvas"),
            "canvas should not render with empty data"
        );
    }

    #[tokio::test]
    async fn income_page_renders_chequing_inflow_with_own_canvas() {
        // A positive row on a chequing account in the current month should
        // appear in the /income Chart.js payload, under its own canvas id so
        // the two charts can coexist in one HTML document if ever embedded
        // together.
        let pool = open_in_memory().await.unwrap();
        let acct: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('Chequing', 'CIBC', 'Cash', 'CAD') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        let today = time::OffsetDateTime::now_utc().date();
        let posted_at = format!("{today}T12:00:00Z");
        sqlx::query(
            "INSERT INTO transactions (account_id, posted_at, amount, currency,
                 description_raw, source_row_hash)
             VALUES (?, ?, '2500.00', 'CAD', 'PAYROLL', 'in-1')",
        )
        .bind(acct)
        .bind(&posted_at)
        .execute(&pool)
        .await
        .unwrap();

        let app = router(AppState {
            pool: Arc::new(pool),
        });
        let (status, body) = get_body(app, "/income").await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains(r#"id="income-chart""#),
            "income canvas missing: {body}"
        );
        assert!(body.contains("Chequing"), "dataset label missing: {body}");
        assert!(
            body.contains("\"2500\"") || body.contains("\"2500.00\""),
            "amount missing in chart data: {body}"
        );
    }

    #[tokio::test]
    async fn income_page_excludes_transfers_between_user_accounts() {
        // A -500 on chequing paired with a +500 on an investment account on
        // an adjacent day is a transfer: neither must show up on /income.
        let pool = open_in_memory().await.unwrap();
        let chequing: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency, registration)
             VALUES ('Chequing', 'CIBC', 'Cash', 'CAD', 'NonRegistered') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        let broker: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency, registration)
             VALUES ('Broker', 'Wealthsimple', 'Investment', 'CAD', 'NonRegistered') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        let today = time::OffsetDateTime::now_utc().date();
        let tomorrow = today + time::Duration::days(1);
        sqlx::query(
            "INSERT INTO transactions (account_id, posted_at, amount, currency,
                 description_raw, source_row_hash)
             VALUES (?, ?, '-500.00', 'CAD', 'transfer out', 'tr-out'),
                    (?, ?, '500.00', 'CAD', 'transfer in', 'tr-in')",
        )
        .bind(chequing)
        .bind(format!("{today}T00:00:00Z"))
        .bind(broker)
        .bind(format!("{tomorrow}T00:00:00Z"))
        .execute(&pool)
        .await
        .unwrap();

        let app = router(AppState {
            pool: Arc::new(pool),
        });
        let (status, body) = get_body(app, "/income").await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains("No income in this window"),
            "expected empty state (transfer should be filtered): {body}"
        );
    }

    #[tokio::test]
    async fn spending_page_renders_chart_payload_with_account_series() {
        // A CAD charge on a credit card within the default monthly window
        // (last 12 months) should land in the Chart.js dataset emitted into
        // the page. Posted in the current month so it's always in-window.
        let pool = open_in_memory().await.unwrap();
        let acct: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('Rogers WE', 'Rogers', 'CreditCard', 'CAD') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        // Use today's date (UTC) so the row is always in the default monthly
        // window regardless of when the suite runs.
        let today = time::OffsetDateTime::now_utc().date();
        let posted_at = format!("{today}T12:00:00Z");
        sqlx::query(
            "INSERT INTO transactions (account_id, posted_at, amount, currency,
                 description_raw, source_row_hash)
             VALUES (?, ?, '42.00', 'CAD', 'x', 'sp-1')",
        )
        .bind(acct)
        .bind(&posted_at)
        .execute(&pool)
        .await
        .unwrap();

        let app = router(AppState {
            pool: Arc::new(pool),
        });
        let (status, body) = get_body(app, "/spending").await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains(r#"id="spending-chart""#),
            "canvas missing: {body}"
        );
        assert!(body.contains("Rogers WE"), "dataset label missing: {body}");
        // Chart.js payload encodes the amount as a decimal string. Accept
        // either "42" (after `Decimal::ZERO += 42.00` normalizes scale) or
        // "42.00" — both are correct numbers that Chart.js will parse.
        assert!(
            body.contains(r#""data":["#) && (body.contains("\"42\"") || body.contains("\"42.00\"")),
            "amount missing in chart data: {body}"
        );
        assert!(
            body.contains("cdn.jsdelivr.net/npm/chart.js"),
            "chart.js cdn link missing: {body}"
        );
    }

    #[tokio::test]
    async fn spending_page_honors_custom_from_to_window() {
        // Two charges: one inside the custom window, one outside. Only the
        // in-window charge should appear in the chart payload.
        let pool = open_in_memory().await.unwrap();
        let acct: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('Rogers WE', 'Rogers', 'CreditCard', 'CAD') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        sqlx::query(
            "INSERT INTO transactions (account_id, posted_at, amount, currency,
                 description_raw, source_row_hash)
             VALUES (?, '2026-03-10T00:00:00Z', '11.00', 'CAD', 'in', 'sp-in'),
                    (?, '2026-05-10T00:00:00Z', '77.00', 'CAD', 'out', 'sp-out')",
        )
        .bind(acct)
        .bind(acct)
        .execute(&pool)
        .await
        .unwrap();

        let app = router(AppState {
            pool: Arc::new(pool),
        });
        let (status, body) = get_body(app, "/spending?g=month&from=2026-03-01&to=2026-03-31").await;
        assert_eq!(status, StatusCode::OK);
        // In-window charge present, out-of-window absent.
        assert!(
            body.contains("\"11\"") || body.contains("\"11.00\""),
            "in-window amount missing: {body}"
        );
        assert!(
            !body.contains("\"77\"") && !body.contains("\"77.00\""),
            "out-of-window amount must not appear: {body}"
        );
        // The date inputs should echo the submitted values.
        assert!(
            body.contains(r#"name="from" value="2026-03-01""#),
            "from input missing submitted value: {body}"
        );
        assert!(
            body.contains(r#"name="to" value="2026-03-31""#),
            "to input missing submitted value: {body}"
        );
    }

    #[tokio::test]
    async fn spending_page_renders_preset_links_preserving_granularity() {
        let pool = open_in_memory().await.unwrap();
        let app = router(AppState {
            pool: Arc::new(pool),
        });
        let (status, body) = get_body(app, "/spending?g=week").await;
        assert_eq!(status, StatusCode::OK);
        // A few representative presets exist and carry the current granularity.
        assert!(body.contains(">1m</a>"), "1m preset missing: {body}");
        assert!(body.contains(">All</a>"), "All preset missing: {body}");
        // Links carry g=week so the preset click keeps the current bucket width.
        assert!(
            body.matches("g=week").count() >= 2,
            "preset links should preserve granularity=week: {body}"
        );
    }

    #[tokio::test]
    async fn spending_page_honors_granularity_query_param() {
        let pool = open_in_memory().await.unwrap();
        let app = router(AppState {
            pool: Arc::new(pool),
        });
        let (status, body) = get_body(app, "/spending?g=week").await;
        assert_eq!(status, StatusCode::OK);
        // The <option> for `week` should be marked `selected`.
        let week_pos = body.find(r#"value="week""#).expect("week option");
        let tail = &body[week_pos..];
        assert!(
            tail.starts_with("value=\"week\" selected"),
            "week should be selected: {}",
            &tail[..40]
        );
    }

    #[tokio::test]
    async fn delete_account_wipes_row_and_redirects() {
        let pool = open_in_memory().await.unwrap();
        let (rogers, _cibc) = seed_data(&pool).await;
        let app = router(AppState {
            pool: Arc::new(pool.clone()),
        });
        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/accounts/{rogers}/delete"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let location = res.headers().get("location").unwrap().to_str().unwrap();
        assert!(
            location.contains("deleted=Rogers+WE"),
            "location: {location}"
        );

        let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM accounts WHERE id = ?")
            .bind(rogers)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(n, 0);
        // Rogers had 2 transactions; the CIBC row should remain.
        let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM transactions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(n, 1);
    }
}
