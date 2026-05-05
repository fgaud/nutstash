use std::path::Path;
use std::str::FromStr;

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::SqlitePool;
use thiserror::Error;

pub mod repo;

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("sqlx error: {0}")]
    Sqlx(#[from] sqlx::Error),
    #[error("migration error: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("decode error: {0}")]
    Decode(String),
    /// The caller passed a (kind, registration) pair that violates the
    /// invariant enforced by the DB CHECK: `CreditCard` accounts carry
    /// no registration; `Cash` and `Investment` accounts carry one.
    #[error("invalid account: {0}")]
    InvalidAccount(String),
}

/// Open (or create) a SQLite database at `path`, run migrations, return the pool.
pub async fn open(path: &Path) -> Result<SqlitePool, StorageError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let url = format!("sqlite://{}", path.display());
    let opts = SqliteConnectOptions::from_str(&url)?
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .foreign_keys(true);

    let pool = SqlitePoolOptions::new()
        .max_connections(5)
        .connect_with(opts)
        .await?;

    sqlx::migrate!("./migrations").run(&pool).await?;
    Ok(pool)
}

/// Open an in-memory database (for tests).
pub async fn open_in_memory() -> Result<SqlitePool, StorageError> {
    let opts = SqliteConnectOptions::from_str("sqlite::memory:")?.foreign_keys(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await?;
    sqlx::migrate!("./migrations").run(&pool).await?;
    Ok(pool)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn migrations_apply_cleanly() {
        let pool = open_in_memory().await.expect("open in-memory db");
        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM accounts")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count.0, 0);
    }

    #[tokio::test]
    async fn migrations_are_idempotent() {
        let pool = open_in_memory().await.unwrap();
        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .expect("re-running migrations is a no-op");
    }

    #[tokio::test]
    async fn open_creates_parent_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("nested/dir/test.db");
        let pool = open(&db_path).await.expect("open in nested dir");
        assert!(db_path.exists());
        pool.close().await;
    }

    #[tokio::test]
    async fn foreign_keys_are_enforced() {
        let pool = open_in_memory().await.unwrap();
        // Insert a transaction referencing a non-existent account_id.
        let err = sqlx::query(
            "INSERT INTO transactions (account_id, posted_at, amount, currency, description_raw)
             VALUES (999, '2024-01-01T00:00:00Z', '10.00', 'CAD', 'ghost')",
        )
        .execute(&pool)
        .await
        .expect_err("FK should be enforced");
        assert!(err.to_string().to_lowercase().contains("foreign key"));
    }
}
