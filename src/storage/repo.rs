use rust_decimal::Decimal;
use sqlx::{Row, SqlitePool};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::storage::StorageError;
use crate::{Account, AccountId, AccountKind, Currency};

/// A row shaped for the transactions list view: joins `accounts.name` and
/// drops the fields the UI doesn't need (category, import_id, hashes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransactionListItem {
    pub id: i64,
    pub account_id: AccountId,
    pub account_name: String,
    pub posted_at: OffsetDateTime,
    pub amount: Decimal,
    pub currency: Currency,
    pub description_raw: String,
    pub merchant: Option<String>,
    pub memo: Option<String>,
}

fn parse_dt(s: Option<&str>) -> Result<Option<OffsetDateTime>, StorageError> {
    match s {
        None => Ok(None),
        Some(v) => OffsetDateTime::parse(v, &Rfc3339)
            .map(Some)
            .map_err(|e| StorageError::Decode(format!("invalid RFC3339 timestamp {v:?}: {e}"))),
    }
}

/// Sum of `amount` per account, counting only transactions whose currency
/// matches the account's currency. Accounts with no matching transactions
/// are omitted from the map; callers should treat absence as zero.
///
/// Performance: scales O(N) with the total transaction count because SQLite
/// coerces NUMERIC text to REAL in `SUM()` and would lose cents precision,
/// so the sum is done in Rust over `Decimal`. Acceptable for a personal
/// ledger (thousands of rows); a running-balance cache would be the next
/// step if this turns into a hot path.
pub async fn account_balances(
    pool: &SqlitePool,
) -> Result<std::collections::HashMap<i64, Decimal>, StorageError> {
    let rows = sqlx::query(
        "SELECT t.account_id, CAST(t.amount AS TEXT) AS amount
         FROM transactions t
         JOIN accounts a ON a.id = t.account_id
         WHERE t.currency = a.currency",
    )
    .fetch_all(pool)
    .await?;

    let mut out: std::collections::HashMap<i64, Decimal> = std::collections::HashMap::new();
    for row in rows {
        let account_id: i64 = row.get("account_id");
        let amount_str: String = row.get("amount");
        let amount: Decimal = amount_str
            .parse()
            .map_err(|e| StorageError::Decode(format!("invalid amount {amount_str:?}: {e}")))?;
        *out.entry(account_id).or_insert(Decimal::ZERO) += amount;
    }
    Ok(out)
}

/// List transactions, newest first. `account_id` filters to a single account.
pub async fn list_transactions(
    pool: &SqlitePool,
    account_id: Option<AccountId>,
    limit: i64,
) -> Result<Vec<TransactionListItem>, StorageError> {
    // One query handles both the filtered and unfiltered case: a NULL bind
    // short-circuits the account filter.
    let rows = sqlx::query(
        "SELECT t.id, t.account_id, a.name AS account_name, t.posted_at,
                CAST(t.amount AS TEXT) AS amount, t.currency,
                t.description_raw, t.merchant, t.memo
         FROM transactions t
         JOIN accounts a ON a.id = t.account_id
         WHERE (?1 IS NULL OR t.account_id = ?1)
         ORDER BY t.posted_at DESC, t.id DESC
         LIMIT ?2",
    )
    .bind(account_id.map(|a| a.0))
    .bind(limit)
    .fetch_all(pool)
    .await?;

    rows.into_iter()
        .map(|row| {
            let currency_str: String = row.get("currency");
            let currency: Currency = currency_str.parse().map_err(|_| {
                StorageError::Decode(format!("unsupported currency {currency_str:?}"))
            })?;
            let amount_str: String = row.get("amount");
            let amount: Decimal = amount_str
                .parse()
                .map_err(|e| StorageError::Decode(format!("invalid amount {amount_str:?}: {e}")))?;
            let posted_at_str: String = row.get("posted_at");
            let posted_at = OffsetDateTime::parse(&posted_at_str, &Rfc3339).map_err(|e| {
                StorageError::Decode(format!("invalid posted_at {posted_at_str:?}: {e}"))
            })?;
            Ok(TransactionListItem {
                id: row.get("id"),
                account_id: AccountId(row.get::<i64, _>("account_id")),
                account_name: row.get("account_name"),
                posted_at,
                amount,
                currency,
                description_raw: row.get("description_raw"),
                merchant: row.get("merchant"),
                memo: row.get("memo"),
            })
        })
        .collect()
}

pub async fn list_accounts(pool: &SqlitePool) -> Result<Vec<Account>, StorageError> {
    let rows = sqlx::query(
        "SELECT id, name, institution, kind, currency, opened_at, closed_at
         FROM accounts ORDER BY name",
    )
    .fetch_all(pool)
    .await?;

    rows.into_iter()
        .map(|row| {
            let currency_str: String = row.get("currency");
            let currency: Currency = currency_str.parse().map_err(|_| {
                StorageError::Decode(format!("unsupported currency {currency_str:?}"))
            })?;
            let kind_str: String = row.get("kind");
            let kind: AccountKind = kind_str
                .parse()
                .map_err(|_| StorageError::Decode(format!("unknown account kind {kind_str:?}")))?;
            let opened_at: Option<String> = row.get("opened_at");
            let closed_at: Option<String> = row.get("closed_at");
            Ok(Account {
                id: AccountId(row.get::<i64, _>("id")),
                name: row.get("name"),
                institution: row.get("institution"),
                kind,
                currency,
                opened_at: parse_dt(opened_at.as_deref())?,
                closed_at: parse_dt(closed_at.as_deref())?,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::open_in_memory;

    async fn insert_account(
        pool: &SqlitePool,
        name: &str,
        institution: &str,
        kind: &str,
        currency: &str,
        opened_at: Option<&str>,
    ) {
        sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency, opened_at)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(name)
        .bind(institution)
        .bind(kind)
        .bind(currency)
        .bind(opened_at)
        .execute(pool)
        .await
        .expect("insert account");
    }

    #[tokio::test]
    async fn list_accounts_empty() {
        let pool = open_in_memory().await.unwrap();
        assert!(list_accounts(&pool).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn list_accounts_returns_rows_sorted_by_name() {
        let pool = open_in_memory().await.unwrap();
        insert_account(&pool, "Zeta", "CIBC", "checking", "CAD", None).await;
        insert_account(
            &pool,
            "Alpha",
            "Rogers",
            "credit_card",
            "CAD",
            Some("2024-01-02T03:04:05Z"),
        )
        .await;
        insert_account(&pool, "Middle", "Questrade", "brokerage", "USD", None).await;

        let got = list_accounts(&pool).await.unwrap();
        let names: Vec<_> = got.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, vec!["Alpha", "Middle", "Zeta"]);

        let alpha = &got[0];
        assert_eq!(alpha.institution, "Rogers");
        assert!(matches!(alpha.kind, AccountKind::CreditCard));
        assert_eq!(alpha.currency.code(), "CAD");
        assert!(alpha.opened_at.is_some());
        assert!(alpha.closed_at.is_none());

        assert!(matches!(got[1].kind, AccountKind::Brokerage));
        assert_eq!(got[1].currency.code(), "USD");
    }

    #[tokio::test]
    async fn schema_rejects_bad_timestamp_on_insert() {
        // The CHECK constraint on opened_at should reject non-RFC3339 strings
        // before they ever reach `list_accounts`.
        let pool = open_in_memory().await.unwrap();
        let err = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency, opened_at)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind("A")
        .bind("X")
        .bind("checking")
        .bind("CAD")
        .bind("not-a-timestamp")
        .execute(&pool)
        .await
        .expect_err("CHECK should reject bogus timestamp");
        assert!(
            err.to_string().to_lowercase().contains("check"),
            "got {err}"
        );
    }

    #[test]
    fn parse_dt_rejects_bad_strings() {
        let err = parse_dt(Some("nope")).unwrap_err();
        assert!(matches!(err, StorageError::Decode(_)), "got {err:?}");
        assert_eq!(parse_dt(None).unwrap(), None);
    }

    #[tokio::test]
    async fn account_balances_skips_currency_mismatches() {
        // Two CAD rows and one stray USD row on the same CAD account. The
        // balance must ignore the USD row so it doesn't silently corrupt
        // the displayed total.
        let pool = open_in_memory().await.unwrap();
        let acct: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('A', 'B', 'credit_card', 'CAD') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        sqlx::query(
            "INSERT INTO transactions (account_id, posted_at, amount, currency, description_raw)
             VALUES (?, '2026-03-15T00:00:00Z', '10.00', 'CAD', 'CAD row'),
                    (?, '2026-03-16T00:00:00Z', '-3.00', 'CAD', 'CAD row'),
                    (?, '2026-03-17T00:00:00Z', '9999.00', 'USD', 'stray USD row')",
        )
        .bind(acct)
        .bind(acct)
        .bind(acct)
        .execute(&pool)
        .await
        .unwrap();

        let balances = account_balances(&pool).await.unwrap();
        assert_eq!(balances.get(&acct).copied(), Some(Decimal::new(700, 2)));
    }
}
