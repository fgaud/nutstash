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
    pub account_kind: AccountKind,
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

/// Balance per account, counting only transactions whose currency matches
/// the account's currency. Accounts with no matching transactions are
/// omitted from the map; callers should treat absence as zero.
///
/// If a PDF statement has been imported for an account, the oldest such
/// statement's `previous_balance` is used as an anchor and the balance
/// becomes `previous_balance + sum(transactions on/after period_start)`.
/// This is more accurate than summing every imported transaction when the
/// CSV export doesn't reach back to account opening — the oldest statement
/// is the earliest ground truth we have.
///
/// If no such anchor exists (CSV-only accounts, or the oldest PDF is
/// missing a balance line), falls back to summing every transaction.
///
/// Performance: O(N) over transactions because SQLite coerces NUMERIC text
/// to REAL in `SUM()` and would lose cents precision, so the sum is done
/// in Rust over `Decimal`. Acceptable for a personal ledger (thousands of
/// rows).
pub async fn account_balances(
    pool: &SqlitePool,
) -> Result<std::collections::HashMap<i64, Decimal>, StorageError> {
    use std::collections::HashMap;

    // Fetch every (account, previous_balance, period_start) tuple from the
    // rogers_pdf imports that have both values, then pick the minimum
    // period_start per account in Rust. Doing this in SQL with GROUP BY
    // would require a window function or self-join — in-Rust selection is
    // clearer and the cardinality is low (one row per imported statement).
    //
    // The JOIN onto `transactions` is how we discover which account each
    // import belongs to (the `imports` table has no `account_id` column).
    // Side effect: a PDF whose rows were *all* pre-filtered by the CSV-
    // overlap check leaves no linked transactions, so it silently doesn't
    // anchor — the balance falls back to sum-all for that account. That
    // only happens when the CSV fully covers the PDF's period, in which
    // case the CSV sum is already authoritative, so the fallback is fine.
    // Match the account's own currency here so the anchor attaches only
    // to transactions the sum-query below will actually see — otherwise a
    // stray off-currency PDF row (not emitted today, but not blocked by
    // the schema) would anchor the balance without contributing any
    // transactions, skewing the result by `previous_balance`.
    //
    // `period_start` is stored as `YYYY-MM-DD` (Rust `Date::to_string()`),
    // so lexicographic comparison equals chronological order. If the
    // format ever changes, parse into `Date` before comparing.
    let anchor_rows = sqlx::query(
        "SELECT DISTINCT t.account_id,
                i.previous_balance AS prev,
                i.period_start     AS start_date
         FROM imports i
         JOIN transactions t ON t.import_id = i.id
         JOIN accounts     a ON a.id = t.account_id
         WHERE i.source_kind = 'rogers_pdf'
           AND i.previous_balance IS NOT NULL
           AND i.period_start     IS NOT NULL
           AND t.currency = a.currency",
    )
    .fetch_all(pool)
    .await?;

    let mut anchors: HashMap<i64, (Decimal, String)> = HashMap::new();
    for row in anchor_rows {
        let account_id: i64 = row.get("account_id");
        let prev_s: String = row.get("prev");
        let start: String = row.get("start_date");
        let prev: Decimal = prev_s.parse().map_err(|e| {
            StorageError::Decode(format!("invalid previous_balance {prev_s:?}: {e}"))
        })?;
        match anchors.get(&account_id) {
            Some((_, existing)) if existing.as_str() <= start.as_str() => {}
            _ => {
                anchors.insert(account_id, (prev, start));
            }
        }
    }

    let rows = sqlx::query(
        "SELECT t.account_id,
                CAST(t.amount AS TEXT) AS amount,
                substr(t.posted_at, 1, 10) AS posted_date
         FROM transactions t
         JOIN accounts a ON a.id = t.account_id
         WHERE t.currency = a.currency",
    )
    .fetch_all(pool)
    .await?;

    let mut out: HashMap<i64, Decimal> = HashMap::new();
    for row in rows {
        let account_id: i64 = row.get("account_id");
        let amount_str: String = row.get("amount");
        let posted_date: String = row.get("posted_date");
        let amount: Decimal = amount_str
            .parse()
            .map_err(|e| StorageError::Decode(format!("invalid amount {amount_str:?}: {e}")))?;

        // Skip transactions that predate an anchor for this account — the
        // anchor's previous_balance already accounts for them.
        if let Some((_, start)) = anchors.get(&account_id) {
            if posted_date.as_str() < start.as_str() {
                continue;
            }
        }
        *out.entry(account_id).or_insert(Decimal::ZERO) += amount;
    }

    // Add in each account's anchor amount.
    for (account_id, (prev, _)) in &anchors {
        *out.entry(*account_id).or_insert(Decimal::ZERO) += *prev;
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
        "SELECT t.id, t.account_id, a.name AS account_name, a.kind AS account_kind,
                t.posted_at, CAST(t.amount AS TEXT) AS amount, t.currency,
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
            let kind_str: String = row.get("account_kind");
            let account_kind: AccountKind = kind_str
                .parse()
                .map_err(|_| StorageError::Decode(format!("unknown account kind {kind_str:?}")))?;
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
                account_kind,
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

/// Insert a new account and return its id. `name`/`institution` are stored
/// verbatim after trimming. `kind` and `currency` are already validated by
/// the `AccountKind` / `Currency` types.
pub async fn create_account(
    pool: &SqlitePool,
    name: &str,
    institution: &str,
    kind: AccountKind,
    currency: Currency,
) -> Result<AccountId, StorageError> {
    let id: i64 = sqlx::query(
        "INSERT INTO accounts (name, institution, kind, currency)
         VALUES (?, ?, ?, ?) RETURNING id",
    )
    .bind(name.trim())
    .bind(institution.trim())
    .bind(kind.to_string())
    .bind(currency.code())
    .fetch_one(pool)
    .await?
    .get(0);
    Ok(AccountId(id))
}

/// Update an existing account's mutable fields. Returns `Ok(false)` if no
/// row matched `id`.
pub async fn update_account(
    pool: &SqlitePool,
    id: AccountId,
    name: &str,
    institution: &str,
    kind: AccountKind,
    currency: Currency,
) -> Result<bool, StorageError> {
    let result = sqlx::query(
        "UPDATE accounts SET name = ?, institution = ?, kind = ?, currency = ?
         WHERE id = ?",
    )
    .bind(name.trim())
    .bind(institution.trim())
    .bind(kind.to_string())
    .bind(currency.code())
    .bind(id.0)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Delete an account and all its transactions. `imports` rows are kept
/// (their `transactions.import_id` foreign key is `ON DELETE SET NULL`), but
/// we nuke them too so an account's import history isn't orphaned. Runs in
/// a single transaction so a partial failure doesn't leave dangling state.
pub async fn delete_account(pool: &SqlitePool, id: AccountId) -> Result<bool, StorageError> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        "DELETE FROM imports WHERE id IN (
            SELECT DISTINCT import_id FROM transactions
            WHERE account_id = ? AND import_id IS NOT NULL
        )",
    )
    .bind(id.0)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM transactions WHERE account_id = ?")
        .bind(id.0)
        .execute(&mut *tx)
        .await?;
    let result = sqlx::query("DELETE FROM accounts WHERE id = ?")
        .bind(id.0)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(result.rows_affected() == 1)
}

pub async fn get_account(
    pool: &SqlitePool,
    id: AccountId,
) -> Result<Option<Account>, StorageError> {
    let row = sqlx::query(
        "SELECT id, name, institution, kind, currency, opened_at, closed_at
         FROM accounts WHERE id = ?",
    )
    .bind(id.0)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else { return Ok(None) };

    let currency_str: String = row.get("currency");
    let currency: Currency = currency_str
        .parse()
        .map_err(|_| StorageError::Decode(format!("unsupported currency {currency_str:?}")))?;
    let kind_str: String = row.get("kind");
    let kind: AccountKind = kind_str
        .parse()
        .map_err(|_| StorageError::Decode(format!("unknown account kind {kind_str:?}")))?;
    let opened_at: Option<String> = row.get("opened_at");
    let closed_at: Option<String> = row.get("closed_at");
    Ok(Some(Account {
        id: AccountId(row.get::<i64, _>("id")),
        name: row.get("name"),
        institution: row.get("institution"),
        kind,
        currency,
        opened_at: parse_dt(opened_at.as_deref())?,
        closed_at: parse_dt(closed_at.as_deref())?,
    }))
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
        insert_account(&pool, "Zeta", "CIBC", "Cash", "CAD", None).await;
        insert_account(
            &pool,
            "Alpha",
            "Rogers",
            "CreditCard",
            "CAD",
            Some("2024-01-02T03:04:05Z"),
        )
        .await;
        insert_account(&pool, "Middle", "Questrade", "Brokerage", "USD", None).await;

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
        .bind("Cash")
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
             VALUES ('A', 'B', 'CreditCard', 'CAD') RETURNING id",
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

    async fn row_count(pool: &SqlitePool, table: &str) -> i64 {
        let (n,): (i64,) = sqlx::query_as(&format!("SELECT COUNT(*) FROM {table}"))
            .fetch_one(pool)
            .await
            .unwrap();
        n
    }

    #[tokio::test]
    async fn update_account_overwrites_mutable_fields() {
        let pool = open_in_memory().await.unwrap();
        let id = create_account(&pool, "Old", "CIBC", AccountKind::Cash, Currency::Cad)
            .await
            .unwrap();
        let changed = update_account(
            &pool,
            id,
            "New",
            "Rogers",
            AccountKind::CreditCard,
            Currency::Usd,
        )
        .await
        .unwrap();
        assert!(changed);
        let got = get_account(&pool, id).await.unwrap().unwrap();
        assert_eq!(got.name, "New");
        assert_eq!(got.institution, "Rogers");
        assert!(matches!(got.kind, AccountKind::CreditCard));
        assert_eq!(got.currency.code(), "USD");
    }

    #[tokio::test]
    async fn update_account_returns_false_when_missing() {
        let pool = open_in_memory().await.unwrap();
        let changed = update_account(
            &pool,
            AccountId(999),
            "X",
            "Y",
            AccountKind::Cash,
            Currency::Cad,
        )
        .await
        .unwrap();
        assert!(!changed);
    }

    #[tokio::test]
    async fn delete_account_removes_account_and_its_transactions() {
        let pool = open_in_memory().await.unwrap();
        let a = create_account(&pool, "A", "B", AccountKind::CreditCard, Currency::Cad)
            .await
            .unwrap();
        let b = create_account(&pool, "B", "C", AccountKind::CreditCard, Currency::Cad)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO transactions (account_id, posted_at, amount, currency, description_raw)
             VALUES (?, '2026-03-15T00:00:00Z', '1.00', 'CAD', 'a'),
                    (?, '2026-03-15T00:00:00Z', '2.00', 'CAD', 'b')",
        )
        .bind(a.0)
        .bind(b.0)
        .execute(&pool)
        .await
        .unwrap();

        assert!(delete_account(&pool, a).await.unwrap());
        assert!(get_account(&pool, a).await.unwrap().is_none());
        assert_eq!(row_count(&pool, "transactions").await, 1);
        assert!(get_account(&pool, b).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn delete_account_returns_false_when_missing() {
        let pool = open_in_memory().await.unwrap();
        assert!(!delete_account(&pool, AccountId(999)).await.unwrap());
    }

    /// Insert a `rogers_pdf` import row with the given statement metadata and
    /// return its id. The companion `seed_pdf_txn` pegs transactions to it.
    async fn seed_pdf_import(
        pool: &SqlitePool,
        previous_balance: &str,
        new_balance: &str,
        period_start: &str,
        period_end: &str,
    ) -> i64 {
        sqlx::query(
            "INSERT INTO imports
               (source_kind, file_path, row_count, status,
                previous_balance, new_balance, period_start, period_end)
             VALUES ('rogers_pdf', 'synth.pdf', 0, 'completed', ?, ?, ?, ?)
             RETURNING id",
        )
        .bind(previous_balance)
        .bind(new_balance)
        .bind(period_start)
        .bind(period_end)
        .fetch_one(pool)
        .await
        .unwrap()
        .get(0)
    }

    async fn seed_pdf_txn(
        pool: &SqlitePool,
        account_id: i64,
        import_id: i64,
        posted_at: &str,
        amount: &str,
        tag: &str,
    ) {
        sqlx::query(
            "INSERT INTO transactions
               (account_id, posted_at, amount, currency,
                description_raw, import_id, source_row_hash)
             VALUES (?, ?, ?, 'CAD', ?, ?, ?)",
        )
        .bind(account_id)
        .bind(posted_at)
        .bind(amount)
        .bind(tag)
        .bind(import_id)
        .bind(format!("seed-{tag}"))
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn account_balance_anchors_on_oldest_rogers_pdf_statement() {
        // Two PDF imports: one covers Jan (previous=500), one covers Feb.
        // The Jan import is the oldest anchor — the balance
        // must equal 500 + sum(transactions on/after 2026-01-01), and a
        // transaction dated before 2026-01-01 must be ignored (its effect is
        // already folded into Jan's Previous Balance).
        let pool = open_in_memory().await.unwrap();
        let acct: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('A', 'Rogers', 'CreditCard', 'CAD') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);

        let jan = seed_pdf_import(&pool, "500.00", "600.00", "2026-01-01", "2026-01-31").await;
        let feb = seed_pdf_import(&pool, "600.00", "650.00", "2026-02-01", "2026-02-28").await;

        // Predates the anchor — must be excluded from the sum.
        seed_pdf_txn(&pool, acct, jan, "2025-12-15T00:00:00Z", "42.00", "old").await;
        // In Jan and Feb — both included in the sum.
        seed_pdf_txn(&pool, acct, jan, "2026-01-10T00:00:00Z", "100.00", "jan").await;
        seed_pdf_txn(&pool, acct, feb, "2026-02-15T00:00:00Z", "50.00", "feb").await;

        let balances = account_balances(&pool).await.unwrap();
        // 500 (anchor) + 100 (Jan) + 50 (Feb) = 650.00
        assert_eq!(balances.get(&acct).copied(), Some(Decimal::new(65000, 2)));
    }

    #[tokio::test]
    async fn account_balance_without_pdf_falls_back_to_sum_all() {
        // CSV-only account: no `rogers_pdf` anchor, so the balance is the
        // sum of every transaction.
        let pool = open_in_memory().await.unwrap();
        let acct: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('A', 'CIBC', 'Cash', 'CAD') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        sqlx::query(
            "INSERT INTO transactions (account_id, posted_at, amount, currency, description_raw)
             VALUES (?, '2026-03-15T00:00:00Z', '10.00', 'CAD', 'a'),
                    (?, '2026-03-16T00:00:00Z', '-3.00', 'CAD', 'b')",
        )
        .bind(acct)
        .bind(acct)
        .execute(&pool)
        .await
        .unwrap();

        let balances = account_balances(&pool).await.unwrap();
        assert_eq!(balances.get(&acct).copied(), Some(Decimal::new(700, 2)));
    }

    #[tokio::test]
    async fn account_balance_ignores_anchor_when_pdf_rows_are_off_currency() {
        // Defensive case: a `rogers_pdf` import on a CAD account whose only
        // linked transaction happens to be USD. The sum query filters by the
        // account's currency, so that USD row is excluded; the anchor join
        // must also filter by currency, otherwise the anchor would attach
        // without contributing any transactions and the balance would be
        // skewed by `previous_balance` alone. Today the importer hardcodes
        // CAD so this can't occur in practice — the test pins the invariant
        // in case that ever relaxes.
        let pool = open_in_memory().await.unwrap();
        let acct: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('A', 'Rogers', 'CreditCard', 'CAD') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);

        let jan = seed_pdf_import(&pool, "500.00", "600.00", "2026-01-01", "2026-01-31").await;
        // USD transaction — currency-mismatched; neither sum nor anchor
        // should see it.
        sqlx::query(
            "INSERT INTO transactions
               (account_id, posted_at, amount, currency,
                description_raw, import_id, source_row_hash)
             VALUES (?, '2026-01-10T00:00:00Z', '100.00', 'USD', 'x', ?, 'seed-x')",
        )
        .bind(acct)
        .bind(jan)
        .execute(&pool)
        .await
        .unwrap();

        let balances = account_balances(&pool).await.unwrap();
        // No CAD transactions, no anchor → account omitted from the map.
        assert_eq!(balances.get(&acct).copied(), None);
    }
}
