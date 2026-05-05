use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use clap::{Parser, Subcommand};
use nutstash::account::AccountId;
use nutstash::http::{router, AppState};
use nutstash::import::{
    import_cibc_chequing_csv, import_cibc_chequing_pdf, import_cibc_csv, import_cibc_pdf,
    import_eq_bank_pdf, import_rogers_csv, import_rogers_pdf, import_wealthsimple_csv,
    import_wealthsimple_statement_csv, import_wise_csv,
};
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
    /// Delete every account, transaction, and import row from the database.
    /// Requires `--yes` so it can't be triggered by accident.
    Wipe {
        /// Confirm destructive action.
        #[arg(long)]
        yes: bool,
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
    /// Import a Rogers Bank credit-card PDF statement.
    RogersPdf {
        /// Target account id. Must be an existing CAD account.
        #[arg(long)]
        account_id: i64,
        /// Path to the PDF file.
        file: PathBuf,
    },
    /// Import a CIBC credit-card PDF statement.
    CibcPdf {
        /// Target account id. Must be an existing CAD account.
        #[arg(long)]
        account_id: i64,
        /// Path to the PDF file.
        file: PathBuf,
    },
    /// Import a CIBC chequing CSV export (headerless, 4-column).
    CibcChequing {
        /// Target account id. Must be an existing CIBC Cash account.
        #[arg(long)]
        account_id: i64,
        /// Path to the CSV file.
        file: PathBuf,
    },
    /// Import a CIBC chequing PDF statement.
    CibcChequingPdf {
        /// Target account id. Must be an existing CIBC Cash account.
        #[arg(long)]
        account_id: i64,
        /// Path to the PDF file.
        file: PathBuf,
    },
    /// Import a Wealthsimple credit-card CSV export.
    Wealthsimple {
        /// Target account id. Must be an existing CAD account.
        #[arg(long)]
        account_id: i64,
        /// Path to the CSV file.
        file: PathBuf,
    },
    /// Import a Wealthsimple monthly statement CSV (Cash, Investment, USD HISA).
    WealthsimpleStatement {
        /// Target account id. Must be an existing Wealthsimple Cash or
        /// Investment account; currency matches the CSV's per-row currency.
        #[arg(long)]
        account_id: i64,
        /// Path to the CSV file.
        file: PathBuf,
    },
    /// Import a Wise (TransferWise) multi-currency CSV export.
    Wise {
        /// Target account id. Must be a multi-currency account.
        #[arg(long)]
        account_id: i64,
        /// Path to the CSV file.
        file: PathBuf,
    },
    /// Import an EQ Bank HISA/chequing PDF statement.
    EqBankPdf {
        /// Target account id. Must be an existing EQ Bank Cash account.
        #[arg(long)]
        account_id: i64,
        /// Path to the PDF file.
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

    let cmd = cli.command.unwrap_or_else(|| Command::Serve {
        bind: std::env::var("NUTSTASH_BIND").unwrap_or_else(|_| "127.0.0.1:4545".to_string()),
    });

    // `wipe` skips the pool: it must work even when migrations can't apply
    // (e.g. the DB has rows that fail a new CHECK constraint). Blowing away
    // the files is simpler and more reliable than issuing DELETEs.
    if let Command::Wipe { yes } = &cmd {
        return wipe(&db_path, *yes, &mut std::io::stdout());
    }

    tracing::info!(path = %db_path.display(), "opening database");
    let pool = nutstash::storage::open(&db_path)
        .await
        .context("open database")?;
    run(cmd, &pool, &mut std::io::stdout()).await
}

/// Delete the SQLite database file and its WAL/shm sidecars. Next start
/// recreates the schema via migrations.
fn wipe(db_path: &Path, yes: bool, out: &mut dyn Write) -> anyhow::Result<()> {
    if !yes {
        anyhow::bail!("refusing to wipe database without --yes");
    }
    let mut removed = Vec::new();
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let p = with_suffix(db_path, suffix);
        match std::fs::remove_file(&p) {
            Ok(()) => removed.push(p),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("remove {}", p.display())),
        }
    }
    if removed.is_empty() {
        writeln!(out, "wiped: nothing to remove at {}", db_path.display())?;
    } else {
        writeln!(
            out,
            "wiped: removed {} file(s) at {}",
            removed.len(),
            db_path.display()
        )?;
    }
    Ok(())
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    if suffix.is_empty() {
        return path.to_path_buf();
    }
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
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
        Command::Import {
            source: ImportSource::RogersPdf { account_id, file },
        } => {
            let summary = import_rogers_pdf(pool, AccountId(account_id), &file)
                .await
                .with_context(|| format!("import rogers pdf {}", file.display()))?;
            writeln!(
                out,
                "rogers_pdf: total={} inserted={} skipped_duplicates={}",
                summary.total, summary.inserted, summary.skipped_duplicates
            )?;
        }
        Command::Import {
            source: ImportSource::CibcPdf { account_id, file },
        } => {
            let summary = import_cibc_pdf(pool, AccountId(account_id), &file)
                .await
                .with_context(|| format!("import cibc pdf {}", file.display()))?;
            writeln!(
                out,
                "cibc_pdf: total={} inserted={} skipped_duplicates={}",
                summary.total, summary.inserted, summary.skipped_duplicates
            )?;
        }
        Command::Import {
            source: ImportSource::CibcChequing { account_id, file },
        } => {
            let summary = import_cibc_chequing_csv(pool, AccountId(account_id), &file)
                .await
                .with_context(|| format!("import cibc chequing csv {}", file.display()))?;
            writeln!(
                out,
                "cibc_chequing: total={} inserted={} skipped_duplicates={}",
                summary.total, summary.inserted, summary.skipped_duplicates
            )?;
        }
        Command::Import {
            source: ImportSource::CibcChequingPdf { account_id, file },
        } => {
            let summary = import_cibc_chequing_pdf(pool, AccountId(account_id), &file)
                .await
                .with_context(|| format!("import cibc chequing pdf {}", file.display()))?;
            writeln!(
                out,
                "cibc_chequing_pdf: total={} inserted={} skipped_duplicates={} ignored={}",
                summary.total, summary.inserted, summary.skipped_duplicates, summary.ignored
            )?;
        }
        Command::Import {
            source: ImportSource::Wealthsimple { account_id, file },
        } => {
            let summary = import_wealthsimple_csv(pool, AccountId(account_id), &file)
                .await
                .with_context(|| format!("import wealthsimple csv {}", file.display()))?;
            writeln!(
                out,
                "wealthsimple: total={} inserted={} skipped_duplicates={}",
                summary.total, summary.inserted, summary.skipped_duplicates
            )?;
        }
        Command::Import {
            source: ImportSource::WealthsimpleStatement { account_id, file },
        } => {
            let summary = import_wealthsimple_statement_csv(pool, AccountId(account_id), &file)
                .await
                .with_context(|| format!("import wealthsimple statement csv {}", file.display()))?;
            writeln!(
                out,
                "wealthsimple_statement: total={} inserted={} skipped_duplicates={}",
                summary.total, summary.inserted, summary.skipped_duplicates
            )?;
        }
        Command::Import {
            source: ImportSource::Wise { account_id, file },
        } => {
            let summary = import_wise_csv(pool, AccountId(account_id), &file)
                .await
                .with_context(|| format!("import wise csv {}", file.display()))?;
            writeln!(
                out,
                "wise: total={} inserted={} skipped_duplicates={}",
                summary.total, summary.inserted, summary.skipped_duplicates
            )?;
        }
        Command::Import {
            source: ImportSource::EqBankPdf { account_id, file },
        } => {
            let summary = import_eq_bank_pdf(pool, AccountId(account_id), &file)
                .await
                .with_context(|| format!("import eq bank pdf {}", file.display()))?;
            writeln!(
                out,
                "eq_bank_pdf: total={} inserted={} skipped_duplicates={}",
                summary.total, summary.inserted, summary.skipped_duplicates
            )?;
        }
        Command::Wipe { .. } => unreachable!("Wipe is handled before opening the pool"),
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
             VALUES (?, ?, 'CreditCard', ?)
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

    fn cibc_chequing_cmd(account_id: i64, file: PathBuf) -> Command {
        Command::Import {
            source: ImportSource::CibcChequing { account_id, file },
        }
    }

    async fn seed_cibc_chequing_account(pool: &SqlitePool) -> i64 {
        sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('CIBC Chequing', 'CIBC', 'Cash', 'CAD')
             RETURNING id",
        )
        .fetch_one(pool)
        .await
        .unwrap()
        .get(0)
    }

    fn wise_cmd(account_id: i64, file: PathBuf) -> Command {
        Command::Import {
            source: ImportSource::Wise { account_id, file },
        }
    }

    async fn seed_wise_account(pool: &SqlitePool) -> i64 {
        sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency, multi_currency)
             VALUES ('Wise', 'Wise', 'Cash', 'CAD', 1)
             RETURNING id",
        )
        .fetch_one(pool)
        .await
        .unwrap()
        .get(0)
    }

    #[tokio::test]
    async fn import_wise_prints_summary_then_rejects_reimport() {
        let pool = open_in_memory().await.unwrap();
        let acct = seed_wise_account(&pool).await;
        let file = fixture_path("wise_sample.csv");

        let mut out = Vec::<u8>::new();
        run(wise_cmd(acct, file.clone()), &pool, &mut out)
            .await
            .unwrap();
        let stdout = String::from_utf8(out).unwrap();
        assert!(stdout.contains("total=5"), "stdout: {stdout}");
        assert!(stdout.contains("inserted=5"), "stdout: {stdout}");

        let mut out2 = Vec::<u8>::new();
        let err = run(wise_cmd(acct, file), &pool, &mut out2)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("file already imported"),
            "chain: {err:#}"
        );
    }

    #[tokio::test]
    async fn import_rogers_prints_summary_then_rejects_reimport() {
        let pool = open_in_memory().await.unwrap();
        let acct = seed_account(&pool, "Rogers WE", "Rogers", "CAD").await;
        let file = fixture_path("rogers_sample.csv");

        let mut out = Vec::<u8>::new();
        run(rogers_cmd(acct, file.clone()), &pool, &mut out)
            .await
            .unwrap();
        let stdout = String::from_utf8(out).unwrap();
        assert!(stdout.contains("total=4"), "stdout: {stdout}");
        assert!(stdout.contains("inserted=4"), "stdout: {stdout}");
        assert!(stdout.contains("skipped_duplicates=0"), "stdout: {stdout}");

        // Re-importing the exact same file is rejected with a clear error
        // rather than silently running with a zero-row summary.
        let mut out2 = Vec::<u8>::new();
        let err = run(rogers_cmd(acct, file), &pool, &mut out2)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("file already imported"),
            "chain: {err:#}"
        );
    }

    #[tokio::test]
    async fn wipe_requires_yes_flag() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("nutstash.db");
        {
            let pool = nutstash::storage::open(&db_path).await.unwrap();
            seed_account(&pool, "A", "Rogers", "CAD").await;
            pool.close().await;
        }
        let mut out = Vec::<u8>::new();
        let err = wipe(&db_path, false, &mut out).unwrap_err();
        assert!(
            format!("{err}").contains("--yes"),
            "expected --yes hint, got {err:?}"
        );
        assert!(db_path.exists(), "db file must not have been removed");
    }

    #[tokio::test]
    async fn wipe_removes_db_files_and_prints_summary() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("nutstash.db");
        {
            let pool = nutstash::storage::open(&db_path).await.unwrap();
            let acct = seed_account(&pool, "Rogers WE", "Rogers", "CAD").await;
            run(
                rogers_cmd(acct, fixture_path("rogers_sample.csv")),
                &pool,
                &mut Vec::<u8>::new(),
            )
            .await
            .unwrap();
            pool.close().await;
        }
        assert!(db_path.exists());

        let mut out = Vec::<u8>::new();
        wipe(&db_path, true, &mut out).unwrap();
        let stdout = String::from_utf8(out).unwrap();
        assert!(stdout.contains("wiped"), "stdout: {stdout}");
        assert!(!db_path.exists(), "db file must be gone");

        // Re-opening creates a fresh DB that the app can use again.
        let pool = nutstash::storage::open(&db_path).await.unwrap();
        let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM accounts")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(n, 0);
    }

    #[tokio::test]
    async fn wipe_on_missing_db_is_a_noop() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("does-not-exist.db");
        let mut out = Vec::<u8>::new();
        wipe(&db_path, true, &mut out).unwrap();
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("nothing to remove"));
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
    async fn import_cibc_chequing_prints_summary_then_rejects_reimport() {
        let pool = open_in_memory().await.unwrap();
        let acct = seed_cibc_chequing_account(&pool).await;
        let file = fixture_path("cibc_chequing_sample.csv");

        let mut out = Vec::<u8>::new();
        run(cibc_chequing_cmd(acct, file.clone()), &pool, &mut out)
            .await
            .unwrap();
        let stdout = String::from_utf8(out).unwrap();
        assert!(
            stdout.contains("cibc_chequing: total=4"),
            "stdout: {stdout}"
        );
        assert!(stdout.contains("inserted=4"), "stdout: {stdout}");
        assert!(stdout.contains("skipped_duplicates=0"), "stdout: {stdout}");

        let mut out2 = Vec::<u8>::new();
        let err = run(cibc_chequing_cmd(acct, file), &pool, &mut out2)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("file already imported"),
            "chain: {err:#}"
        );
    }

    #[tokio::test]
    async fn import_cibc_prints_summary_then_rejects_reimport() {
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
        let err = run(cibc_cmd(acct, file), &pool, &mut out2)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("file already imported"),
            "chain: {err:#}"
        );
    }

    fn wealthsimple_statement_cmd(account_id: i64, file: PathBuf) -> Command {
        Command::Import {
            source: ImportSource::WealthsimpleStatement { account_id, file },
        }
    }

    async fn seed_wealthsimple_cash_account(pool: &SqlitePool, currency: &str) -> i64 {
        sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('WS Cash', 'Wealthsimple', 'Cash', ?)
             RETURNING id",
        )
        .bind(currency)
        .fetch_one(pool)
        .await
        .unwrap()
        .get(0)
    }

    #[tokio::test]
    async fn import_wealthsimple_statement_prints_summary_then_rejects_reimport() {
        let pool = open_in_memory().await.unwrap();
        let acct = seed_wealthsimple_cash_account(&pool, "CAD").await;
        let file = fixture_path("wealthsimple_statement_cad_cash_sample.csv");

        let mut out = Vec::<u8>::new();
        run(
            wealthsimple_statement_cmd(acct, file.clone()),
            &pool,
            &mut out,
        )
        .await
        .unwrap();
        let stdout = String::from_utf8(out).unwrap();
        assert!(
            stdout.contains("wealthsimple_statement: total=6"),
            "stdout: {stdout}"
        );
        assert!(stdout.contains("inserted=6"), "stdout: {stdout}");
        assert!(stdout.contains("skipped_duplicates=0"), "stdout: {stdout}");

        let mut out2 = Vec::<u8>::new();
        let err = run(wealthsimple_statement_cmd(acct, file), &pool, &mut out2)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("file already imported"),
            "chain: {err:#}"
        );
    }
}
