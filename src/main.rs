use std::io::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use clap::{Parser, Subcommand};
use nutstash::account::AccountId;
use nutstash::http::{router, AppState};
use nutstash::import::{import_cibc_csv, import_rogers_csv};
use sqlx::SqlitePool;
use tower_http::trace::TraceLayer;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(name = "nutstash", version, about = "Personal banking aggregator")]
struct Cli {
    /// Override the database location (also honors NUTSTASH_DB env var).
    #[arg(long, global = true, env = "NUTSTASH_DB")]
    db: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the HTTP server (default).
    Serve {
        /// Address to listen on (also honors NUTSTASH_BIND env var).
        #[arg(long, env = "NUTSTASH_BIND", default_value = "127.0.0.1:4545")]
        bind: String,
    },
    /// Import transactions from a CSV file.
    Import {
        #[command(subcommand)]
        source: ImportSource,
    },
}

#[derive(Debug, Subcommand)]
enum ImportSource {
    /// Import a Rogers Bank credit-card CSV export.
    Rogers {
        /// Target account id. Must be an existing CAD account.
        #[arg(long)]
        account_id: i64,
        /// Path to the CSV file.
        file: PathBuf,
    },
    /// Import a CIBC credit-card CSV export (headerless).
    Cibc {
        /// Target account id. Must be an existing CAD account.
        #[arg(long)]
        account_id: i64,
        /// Path to the CSV file.
        file: PathBuf,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    let db_path = cli.db.unwrap_or_else(default_db_path);
    tracing::info!(path = %db_path.display(), "opening database");
    let pool = nutstash::storage::open(&db_path)
        .await
        .context("open database")?;

    let cmd = cli.command.unwrap_or_else(|| Command::Serve {
        bind: std::env::var("NUTSTASH_BIND").unwrap_or_else(|_| "127.0.0.1:4545".to_string()),
    });
    run(cmd, &pool, &mut std::io::stdout()).await
}

fn default_db_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".nutstash").join("nutstash.db")
}

/// Dispatch a parsed command against an already-open pool. Output a user
/// would see on stdout is written to `out` so tests can assert on it.
async fn run(cmd: Command, pool: &SqlitePool, out: &mut dyn Write) -> anyhow::Result<()> {
    match cmd {
        Command::Serve { bind } => {
            let app = router(AppState {
                pool: Arc::new(pool.clone()),
            })
            .layer(TraceLayer::new_for_http());

            let addr: SocketAddr = bind.parse().context("parse --bind")?;
            tracing::info!(%addr, "listening");
            let listener = tokio::net::TcpListener::bind(addr).await?;
            axum::serve(listener, app).await?;
        }
        Command::Import {
            source: ImportSource::Rogers { account_id, file },
        } => {
            let summary = import_rogers_csv(pool, AccountId(account_id), &file)
                .await
                .with_context(|| format!("import rogers csv {}", file.display()))?;
            writeln!(
                out,
                "rogers: total={} inserted={} skipped_duplicates={}",
                summary.total, summary.inserted, summary.skipped_duplicates
            )?;
        }
        Command::Import {
            source: ImportSource::Cibc { account_id, file },
        } => {
            let summary = import_cibc_csv(pool, AccountId(account_id), &file)
                .await
                .with_context(|| format!("import cibc csv {}", file.display()))?;
            writeln!(
                out,
                "cibc: total={} inserted={} skipped_duplicates={}",
                summary.total, summary.inserted, summary.skipped_duplicates
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nutstash::storage::open_in_memory;
    use sqlx::Row;

    fn fixture_path(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join(name)
    }

    async fn seed_account(pool: &SqlitePool, name: &str, institution: &str, currency: &str) -> i64 {
        sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES (?, ?, 'credit_card', ?)
             RETURNING id",
        )
        .bind(name)
        .bind(institution)
        .bind(currency)
        .fetch_one(pool)
        .await
        .unwrap()
        .get(0)
    }

    fn rogers_cmd(account_id: i64, file: PathBuf) -> Command {
        Command::Import {
            source: ImportSource::Rogers { account_id, file },
        }
    }

    fn cibc_cmd(account_id: i64, file: PathBuf) -> Command {
        Command::Import {
            source: ImportSource::Cibc { account_id, file },
        }
    }

    #[tokio::test]
    async fn import_rogers_prints_summary_and_is_idempotent() {
        let pool = open_in_memory().await.unwrap();
        let acct = seed_account(&pool, "Rogers WE", "Rogers Bank", "CAD").await;
        let file = fixture_path("rogers_sample.csv");

        let mut out = Vec::<u8>::new();
        run(rogers_cmd(acct, file.clone()), &pool, &mut out)
            .await
            .unwrap();
        let stdout = String::from_utf8(out).unwrap();
        assert!(stdout.contains("total=4"), "stdout: {stdout}");
        assert!(stdout.contains("inserted=4"), "stdout: {stdout}");
        assert!(stdout.contains("skipped_duplicates=0"), "stdout: {stdout}");

        let mut out2 = Vec::<u8>::new();
        run(rogers_cmd(acct, file), &pool, &mut out2).await.unwrap();
        let stdout2 = String::from_utf8(out2).unwrap();
        assert!(stdout2.contains("inserted=0"), "stdout: {stdout2}");
        assert!(
            stdout2.contains("skipped_duplicates=4"),
            "stdout: {stdout2}"
        );
    }

    #[tokio::test]
    async fn import_rogers_reports_missing_account() {
        let pool = open_in_memory().await.unwrap();

        let mut out = Vec::<u8>::new();
        let err = run(
            rogers_cmd(42, fixture_path("rogers_sample.csv")),
            &pool,
            &mut out,
        )
        .await
        .unwrap_err();
        let chain = format!("{err:#}");
        assert!(chain.contains("account 42 not found"), "chain: {chain}");
    }

    #[tokio::test]
    async fn import_cibc_prints_summary_and_is_idempotent() {
        let pool = open_in_memory().await.unwrap();
        let acct = seed_account(&pool, "CIBC Dividend", "CIBC", "CAD").await;
        let file = fixture_path("cibc_sample.csv");

        let mut out = Vec::<u8>::new();
        run(cibc_cmd(acct, file.clone()), &pool, &mut out)
            .await
            .unwrap();
        let stdout = String::from_utf8(out).unwrap();
        assert!(stdout.contains("cibc: total=4"), "stdout: {stdout}");
        assert!(stdout.contains("inserted=4"), "stdout: {stdout}");
        assert!(stdout.contains("skipped_duplicates=0"), "stdout: {stdout}");

        let mut out2 = Vec::<u8>::new();
        run(cibc_cmd(acct, file), &pool, &mut out2).await.unwrap();
        let stdout2 = String::from_utf8(out2).unwrap();
        assert!(stdout2.contains("inserted=0"), "stdout: {stdout2}");
        assert!(
            stdout2.contains("skipped_duplicates=4"),
            "stdout: {stdout2}"
        );
    }
}
