pub mod rogers;

use std::path::Path;

use sqlx::sqlite::SqliteConnection;
use sqlx::{Row, SqlitePool};
use thiserror::Error;

use crate::account::AccountId;
use crate::money::Currency;
use crate::storage::StorageError;

#[derive(Debug, Error)]
pub enum ImportError {
    #[error("csv parse error: {0}")]
    Csv(#[from] csv::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid row {row}: {reason}")]
    InvalidRow { row: usize, reason: String },
    #[error("account {account_id} not found")]
    AccountNotFound { account_id: i64 },
    #[error("account {account_id} currency is {actual} but importer requires {expected}")]
    CurrencyMismatch {
        account_id: i64,
        expected: Currency,
        actual: Currency,
    },
    #[error(transparent)]
    Storage(#[from] StorageError),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImportSummary {
    pub total: usize,
    pub inserted: usize,
    pub skipped_duplicates: usize,
}

/// Read a Rogers Bank CSV at `path` and insert its rows into `account_id`,
/// skipping rows that are already present (same `source_row_hash`).
pub async fn import_rogers_csv(
    pool: &SqlitePool,
    account_id: AccountId,
    path: &Path,
) -> Result<ImportSummary, ImportError> {
    let file = std::fs::File::open(path)?;
    let rows = rogers::parse_csv(std::io::BufReader::new(file))?;
    let path_str = path.display().to_string();

    let mut tx = pool.begin().await.map_err(StorageError::from)?;
    let summary = import_rogers_into(&mut tx, account_id, &rows, Some(&path_str)).await?;
    tx.commit().await.map_err(StorageError::from)?;
    Ok(summary)
}

/// Core import logic. Runs inside a caller-provided transaction so the
/// account-currency check and all inserts see the same snapshot, and so
/// any failure mid-loop rolls back the `imports` row too.
async fn import_rogers_into(
    conn: &mut SqliteConnection,
    account_id: AccountId,
    rows: &[rogers::RogersRow],
    file_path: Option<&str>,
) -> Result<ImportSummary, ImportError> {
    require_account_currency(conn, account_id, Currency::Cad).await?;

    let import_id: i64 = sqlx::query(
        "INSERT INTO imports (source_kind, file_path, row_count, status)
         VALUES (?, ?, ?, 'completed') RETURNING id",
    )
    .bind("rogers_csv")
    .bind(file_path)
    .bind(rows.len() as i64)
    .fetch_one(&mut *conn)
    .await
    .map_err(StorageError::from)?
    .get(0);

    let mut inserted = 0usize;
    let mut skipped = 0usize;

    for row in rows {
        let ins = row.to_insert(account_id);
        // ON CONFLICT uses the partial UNIQUE index on (account_id, source_row_hash).
        let result = sqlx::query(
            "INSERT INTO transactions
               (account_id, posted_at, amount, currency,
                description_raw, merchant, memo,
                import_id, source_row_hash)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(account_id, source_row_hash)
               WHERE source_row_hash IS NOT NULL
               DO NOTHING",
        )
        .bind(ins.account_id.0)
        .bind(&ins.posted_at_rfc3339)
        .bind(ins.amount.to_string())
        .bind(Currency::Cad.code())
        .bind(&ins.description_raw)
        .bind(&ins.merchant)
        .bind(&ins.memo)
        .bind(import_id)
        .bind(&ins.source_row_hash)
        .execute(&mut *conn)
        .await
        .map_err(StorageError::from)?;

        if result.rows_affected() == 1 {
            inserted += 1;
        } else {
            skipped += 1;
        }
    }

    Ok(ImportSummary {
        total: rows.len(),
        inserted,
        skipped_duplicates: skipped,
    })
}

async fn require_account_currency(
    conn: &mut SqliteConnection,
    account_id: AccountId,
    expected: Currency,
) -> Result<(), ImportError> {
    let row = sqlx::query("SELECT currency FROM accounts WHERE id = ?")
        .bind(account_id.0)
        .fetch_optional(&mut *conn)
        .await
        .map_err(StorageError::from)?;

    let row = row.ok_or(ImportError::AccountNotFound {
        account_id: account_id.0,
    })?;
    let actual_str: String = row.get("currency");
    let actual: Currency = actual_str.parse().map_err(|_| {
        StorageError::Decode(format!("unsupported currency {actual_str:?} on account"))
    })?;
    if actual != expected {
        return Err(ImportError::CurrencyMismatch {
            account_id: account_id.0,
            expected,
            actual,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::open_in_memory;
    use std::io::Write;
    use tempfile::NamedTempFile;

    const FIXTURE: &str = include_str!("../../tests/fixtures/rogers_sample.csv");

    async fn make_rogers_account(pool: &SqlitePool, currency: &str) -> AccountId {
        let id: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('Rogers WE', 'Rogers Bank', 'credit_card', ?)
             RETURNING id",
        )
        .bind(currency)
        .fetch_one(pool)
        .await
        .unwrap()
        .get(0);
        AccountId(id)
    }

    fn write_temp_csv(contents: &str) -> NamedTempFile {
        let mut f = NamedTempFile::new().unwrap();
        f.write_all(contents.as_bytes()).unwrap();
        f
    }

    #[tokio::test]
    async fn import_inserts_all_rows_first_time() {
        let pool = open_in_memory().await.unwrap();
        let acct = make_rogers_account(&pool, "CAD").await;
        let csv = write_temp_csv(FIXTURE);

        let summary = import_rogers_csv(&pool, acct, csv.path()).await.unwrap();
        assert_eq!(
            summary,
            ImportSummary {
                total: 4,
                inserted: 4,
                skipped_duplicates: 0,
            }
        );

        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM transactions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count.0, 4);
    }

    #[tokio::test]
    async fn reimport_is_idempotent() {
        let pool = open_in_memory().await.unwrap();
        let acct = make_rogers_account(&pool, "CAD").await;
        let csv = write_temp_csv(FIXTURE);

        import_rogers_csv(&pool, acct, csv.path()).await.unwrap();
        let second = import_rogers_csv(&pool, acct, csv.path()).await.unwrap();
        assert_eq!(
            second,
            ImportSummary {
                total: 4,
                inserted: 0,
                skipped_duplicates: 4,
            }
        );

        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM transactions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count.0, 4);
    }

    #[tokio::test]
    async fn empty_input_produces_empty_summary() {
        let pool = open_in_memory().await.unwrap();
        let acct = make_rogers_account(&pool, "CAD").await;
        // Header row only.
        let csv = write_temp_csv(FIXTURE.lines().next().unwrap());

        let summary = import_rogers_csv(&pool, acct, csv.path()).await.unwrap();
        assert_eq!(
            summary,
            ImportSummary {
                total: 0,
                inserted: 0,
                skipped_duplicates: 0,
            }
        );
    }

    #[tokio::test]
    async fn rejects_account_with_wrong_currency() {
        let pool = open_in_memory().await.unwrap();
        let acct = make_rogers_account(&pool, "USD").await;
        let csv = write_temp_csv(FIXTURE);

        let err = import_rogers_csv(&pool, acct, csv.path())
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                ImportError::CurrencyMismatch {
                    expected: Currency::Cad,
                    actual: Currency::Usd,
                    ..
                }
            ),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn rejects_missing_account() {
        let pool = open_in_memory().await.unwrap();
        let csv = write_temp_csv(FIXTURE);
        let err = import_rogers_csv(&pool, AccountId(999), csv.path())
            .await
            .unwrap_err();
        assert!(
            matches!(err, ImportError::AccountNotFound { account_id: 999 }),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn import_links_transactions_to_imports_row() {
        let pool = open_in_memory().await.unwrap();
        let acct = make_rogers_account(&pool, "CAD").await;
        let csv = write_temp_csv(FIXTURE);

        import_rogers_csv(&pool, acct, csv.path()).await.unwrap();

        let linked: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM transactions WHERE import_id IS NOT NULL")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(linked.0, 4);

        let file_path: (Option<String>,) = sqlx::query_as("SELECT file_path FROM imports")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            file_path.0.as_deref(),
            Some(csv.path().display().to_string().as_str())
        );
    }

    #[tokio::test]
    async fn rollback_discards_imports_row_and_transactions() {
        // Verify atomicity: if the outer tx rolls back (e.g. because a later
        // row failed mid-loop), neither the `imports` row nor any partially
        // inserted transactions remain.
        let pool = open_in_memory().await.unwrap();
        let acct = make_rogers_account(&pool, "CAD").await;

        let mut tx = pool.begin().await.unwrap();
        let rows = rogers::parse_csv(FIXTURE.as_bytes()).unwrap();
        let summary = import_rogers_into(&mut tx, acct, &rows, Some("ephemeral.csv"))
            .await
            .unwrap();
        assert_eq!(summary.inserted, 4);
        tx.rollback().await.unwrap();

        let imports: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM imports")
            .fetch_one(&pool)
            .await
            .unwrap();
        let txns: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM transactions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(imports.0, 0, "rolled-back imports row must not persist");
        assert_eq!(txns.0, 0, "rolled-back transactions must not persist");
    }
}
