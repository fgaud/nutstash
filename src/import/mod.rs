pub mod cibc;
pub mod cibc_pdf;
pub(crate) mod pdf_common;
pub mod rogers;
pub mod rogers_pdf;
pub mod wealthsimple;
pub mod wise;

pub use cibc_pdf::{import_cibc_pdf, import_cibc_pdf_bytes};
pub use rogers_pdf::{import_rogers_pdf, import_rogers_pdf_bytes};

use std::path::Path;
use std::str::FromStr;

use rust_decimal::Decimal;
use sha2::{Digest, Sha256};
use sqlx::sqlite::SqliteConnection;
use sqlx::{Row, SqlitePool};
use thiserror::Error;

use crate::account::AccountId;
use crate::money::Currency;
use crate::storage::StorageError;

/// SHA-256 hex digest of the raw file bytes. Used to reject re-uploads
/// of a byte-identical file with a clear "already imported" message.
pub(crate) fn file_sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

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
    #[error("account {account_id} is {expected} but row is in {actual}")]
    CurrencyMismatch {
        account_id: i64,
        expected: Currency,
        actual: Currency,
    },
    #[error(
        "statement does not reconcile for period {period_start}..{period_end}: \
             expected new - previous = {expected_delta}, got {actual_sum}"
    )]
    StatementDoesNotReconcile {
        period_start: String,
        period_end: String,
        expected_delta: String,
        actual_sum: String,
    },
    #[error("file already imported on {previous_imported_at}{}",
        .prev_path.as_deref().map(|p| format!(" as {p}")).unwrap_or_default())]
    FileAlreadyImported {
        /// ISO-8601 timestamp of the prior successful import.
        previous_imported_at: String,
        /// Path or label recorded on the prior import row, if any.
        prev_path: Option<String>,
    },
    #[error("could not auto-detect file type; pick a source from the dropdown")]
    DetectionFailed,
    #[error(transparent)]
    Storage(#[from] StorageError),
}

/// Identifier for a supported import source. Matches the `source` form
/// field on the web upload form and the subcommand name in the CLI, so the
/// same string flows from UI → handler → importer dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportKind {
    RogersCsv,
    CibcCsv,
    RogersPdf,
    CibcPdf,
    WealthsimpleCsv,
    WiseCsv,
}

impl ImportKind {
    /// Form/CLI value used to select this importer explicitly.
    pub fn as_str(self) -> &'static str {
        match self {
            ImportKind::RogersCsv => "rogers",
            ImportKind::CibcCsv => "cibc",
            ImportKind::RogersPdf => "rogers_pdf",
            ImportKind::CibcPdf => "cibc_pdf",
            ImportKind::WealthsimpleCsv => "wealthsimple",
            ImportKind::WiseCsv => "wise",
        }
    }

    /// Human-readable label for UI dropdowns.
    pub fn label(self) -> &'static str {
        match self {
            ImportKind::RogersCsv => "Rogers CSV",
            ImportKind::CibcCsv => "CIBC CSV",
            ImportKind::RogersPdf => "Rogers PDF statement",
            ImportKind::CibcPdf => "CIBC PDF statement",
            ImportKind::WealthsimpleCsv => "Wealthsimple CSV",
            ImportKind::WiseCsv => "Wise CSV",
        }
    }
}

impl FromStr for ImportKind {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "rogers" => Ok(ImportKind::RogersCsv),
            "cibc" => Ok(ImportKind::CibcCsv),
            "rogers_pdf" => Ok(ImportKind::RogersPdf),
            "cibc_pdf" => Ok(ImportKind::CibcPdf),
            "wealthsimple" => Ok(ImportKind::WealthsimpleCsv),
            "wise" => Ok(ImportKind::WiseCsv),
            _ => Err(()),
        }
    }
}

/// Sniff `bytes` and return the importer that should handle them, or `None`
/// if the content doesn't match any known shape. Detection rules, in order:
///
/// 1. `%PDF-` magic anywhere in the buffer → PDF. Then distinguish issuer
///    by looking for `CIBC` inside a PDF info-dictionary entry
///    (`/Author (CIBC…)`, `/Producer (CIBC…)`, etc.) rather than anywhere
///    in the raw bytes — a Rogers statement whose content stream happens
///    to mention `CIBC` (merchant name on a bill payment, legal text)
///    must still route to the Rogers importer.
/// 2. First non-empty line starts with `Date,Posted Date` → Rogers CSV.
/// 3. First non-empty line starts with `"transaction_date","post_date"` →
///    Wealthsimple CSV (the quoted header is distinctive enough that no
///    other issuer collides).
/// 4. First non-empty line starts with `YYYY-MM-DD,` → CIBC CSV (headerless,
///    first column is always an ISO date).
pub fn detect_source(bytes: &[u8]) -> Option<ImportKind> {
    let head = &bytes[..bytes.len().min(2048)];
    if head.windows(5).any(|w| w == b"%PDF-") {
        if has_cibc_info_dict_marker(bytes) {
            return Some(ImportKind::CibcPdf);
        }
        return Some(ImportKind::RogersPdf);
    }

    let text = String::from_utf8_lossy(head);
    let first_line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");

    if first_line.starts_with("Date,Posted Date") {
        return Some(ImportKind::RogersCsv);
    }
    if first_line.starts_with("\"transaction_date\",\"post_date\"") {
        return Some(ImportKind::WealthsimpleCsv);
    }
    if first_line.starts_with("\"TransferWise ID\",Date") {
        return Some(ImportKind::WiseCsv);
    }
    if looks_like_iso_date_prefixed_csv(first_line) {
        return Some(ImportKind::CibcCsv);
    }
    None
}

/// True when `bytes` contains a PDF info-dictionary entry whose value begins
/// with `CIBC`. Looks for `/<Key> (CIBC` where `<Key>` is any info-dict key
/// (`Author`, `Producer`, `Creator`, `Title`, …) — CIBC populates these
/// with strings like `(CIBC)` or `(CIBC Print Composer vX)`.
///
/// Scanning only inside the `/Key (value)` shape avoids false positives
/// from a Rogers statement that happens to render the string `CIBC` as
/// visible text (merchant name on a bill payment, legal references,
/// etc.) — visible text lives in content streams, not info-dict values.
fn has_cibc_info_dict_marker(bytes: &[u8]) -> bool {
    // Walk every `/` in the buffer and check whether it introduces a
    // `/Name (CIBC…` pair. Keeping it byte-level avoids the cost of a full
    // PDF parse for what is just a fingerprint check.
    for (i, _) in bytes.iter().enumerate().filter(|(_, b)| **b == b'/') {
        let tail = &bytes[i + 1..];
        // The name token runs to the next non-name byte. PDF names allow
        // letters, digits, and a few punctuation marks; we only care about
        // ASCII letters here since info-dict keys are short identifiers.
        let name_end = tail
            .iter()
            .position(|b| !b.is_ascii_alphabetic())
            .unwrap_or(tail.len());
        if name_end == 0 {
            continue;
        }
        let after_name = &tail[name_end..];
        // Skip whitespace between the name and the opening `(`.
        let paren_offset = after_name
            .iter()
            .position(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'));
        let Some(off) = paren_offset else { continue };
        if after_name.get(off) != Some(&b'(') {
            continue;
        }
        let value_start = &after_name[off + 1..];
        if value_start.starts_with(b"CIBC") {
            return true;
        }
    }
    false
}

/// True when `line` starts with `YYYY-MM-DD,` — the shape of every CIBC row.
/// CIBC's export never quotes the date field, so this checks the raw prefix.
fn looks_like_iso_date_prefixed_csv(line: &str) -> bool {
    let (first, rest) = match line.split_once(',') {
        Some(pair) => pair,
        None => return false,
    };
    if rest.is_empty() {
        // Must have at least one more field after the date.
        return false;
    }
    first.len() == 10
        && first.as_bytes().get(4) == Some(&b'-')
        && first.as_bytes().get(7) == Some(&b'-')
        && first[..4].bytes().all(|b| b.is_ascii_digit())
        && first[5..7].bytes().all(|b| b.is_ascii_digit())
        && first[8..10].bytes().all(|b| b.is_ascii_digit())
}

/// Dispatch to the right importer based on `kind`. Used by both the CLI
/// `import auto` and the web upload form's Auto-detect option.
pub async fn import_bytes_as(
    pool: &SqlitePool,
    account_id: AccountId,
    kind: ImportKind,
    bytes: &[u8],
    source_name: Option<&str>,
) -> Result<ImportSummary, ImportError> {
    match kind {
        ImportKind::RogersCsv => import_rogers_bytes(pool, account_id, bytes, source_name).await,
        ImportKind::CibcCsv => import_cibc_bytes(pool, account_id, bytes, source_name).await,
        ImportKind::RogersPdf => {
            import_rogers_pdf_bytes(pool, account_id, bytes, source_name).await
        }
        ImportKind::CibcPdf => import_cibc_pdf_bytes(pool, account_id, bytes, source_name).await,
        ImportKind::WealthsimpleCsv => {
            import_wealthsimple_bytes(pool, account_id, bytes, source_name).await
        }
        ImportKind::WiseCsv => import_wise_bytes(pool, account_id, bytes, source_name).await,
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImportSummary {
    pub total: usize,
    pub inserted: usize,
    pub skipped_duplicates: usize,
}

/// Importer-neutral view of one row to insert into `transactions`.
///
/// `currency` is the currency of *this row*, not the account. Single-currency
/// importers always set it to the account's currency; the Wise importer fills
/// it from the CSV's per-row `Currency` column so a multi-currency account
/// can hold mixed CAD/USD/EUR rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingInsert {
    pub(crate) account_id: AccountId,
    pub(crate) posted_at_rfc3339: String,
    pub(crate) amount: Decimal,
    pub(crate) currency: Currency,
    pub(crate) description_raw: String,
    pub(crate) merchant: Option<String>,
    pub(crate) memo: String,
    pub(crate) source_row_hash: String,
}

/// Read a Rogers Bank CSV at `path` and insert its rows into `account_id`,
/// skipping rows that are already present (same `source_row_hash`).
pub async fn import_rogers_csv(
    pool: &SqlitePool,
    account_id: AccountId,
    path: &Path,
) -> Result<ImportSummary, ImportError> {
    let bytes = std::fs::read(path)?;
    import_rogers_bytes(pool, account_id, &bytes, Some(&path.display().to_string())).await
}

/// Read a Wealthsimple credit-card CSV at `path` and insert its rows into
/// `account_id`, skipping rows that are already present.
pub async fn import_wealthsimple_csv(
    pool: &SqlitePool,
    account_id: AccountId,
    path: &Path,
) -> Result<ImportSummary, ImportError> {
    let bytes = std::fs::read(path)?;
    import_wealthsimple_bytes(pool, account_id, &bytes, Some(&path.display().to_string())).await
}

/// Parse a Wealthsimple CSV from an in-memory byte slice and import it.
/// There is no PDF companion importer for Wealthsimple (no statement PDF
/// parser yet), so this is a straight CSV-only insert with no PDF-overlap
/// replace step to worry about.
pub async fn import_wealthsimple_bytes(
    pool: &SqlitePool,
    account_id: AccountId,
    bytes: &[u8],
    source_name: Option<&str>,
) -> Result<ImportSummary, ImportError> {
    let rows = wealthsimple::parse_csv(bytes)?;
    let pending: Vec<_> = rows.iter().map(|r| r.to_pending(account_id)).collect();
    let file_sha256 = file_sha256_hex(bytes);

    let mut tx = pool.begin().await.map_err(StorageError::from)?;
    let (summary, _import_id) = import_pending_into(
        &mut tx,
        account_id,
        "wealthsimple_csv",
        source_name,
        Some(&file_sha256),
        &pending,
    )
    .await?;
    tx.commit().await.map_err(StorageError::from)?;
    Ok(summary)
}

/// Read a Wise CSV at `path` and insert its rows into `account_id`, skipping
/// rows that are already present.
pub async fn import_wise_csv(
    pool: &SqlitePool,
    account_id: AccountId,
    path: &Path,
) -> Result<ImportSummary, ImportError> {
    let bytes = std::fs::read(path)?;
    import_wise_bytes(pool, account_id, &bytes, Some(&path.display().to_string())).await
}

/// Parse a Wise CSV from an in-memory byte slice and import it. Running
/// balance reconciliation happens inside `wise::parse_csv` before any DB
/// write, so a tampered file rejects cleanly with nothing persisted.
/// Wise is expected to be used with a `multi_currency = 1` account; if the
/// account is single-currency, `import_pending_into` will reject any row
/// whose currency doesn't match the account.
pub async fn import_wise_bytes(
    pool: &SqlitePool,
    account_id: AccountId,
    bytes: &[u8],
    source_name: Option<&str>,
) -> Result<ImportSummary, ImportError> {
    let rows = wise::parse_csv(bytes)?;
    let pending: Vec<_> = rows.iter().map(|r| r.to_pending(account_id)).collect();
    let file_sha256 = file_sha256_hex(bytes);

    let mut tx = pool.begin().await.map_err(StorageError::from)?;
    let (summary, _import_id) = import_pending_into(
        &mut tx,
        account_id,
        "wise_csv",
        source_name,
        Some(&file_sha256),
        &pending,
    )
    .await?;
    tx.commit().await.map_err(StorageError::from)?;
    Ok(summary)
}

/// Read a CIBC credit-card CSV at `path` and insert its rows into
/// `account_id`, skipping rows that are already present.
pub async fn import_cibc_csv(
    pool: &SqlitePool,
    account_id: AccountId,
    path: &Path,
) -> Result<ImportSummary, ImportError> {
    let bytes = std::fs::read(path)?;
    import_cibc_bytes(pool, account_id, &bytes, Some(&path.display().to_string())).await
}

/// Parse a Rogers CSV from an in-memory byte slice (uploads, tests) and
/// import it. `source_name` is recorded in `imports.file_path` as a label —
/// typically the uploaded filename.
///
/// After inserting the CSV rows, any prior `rogers_pdf` row for this
/// account with the same `(posted_date, amount)` is deleted, so the richer
/// CSV row (reference ID, merchant city) replaces the PDF one instead of
/// duplicating it. Matching on `(posted_date, amount)` — not on a date
/// range — avoids wiping PDF rows on days the CSV simply doesn't cover.
/// CSV wins because the PDF importer already defers to CSV in the other
/// direction.
pub async fn import_rogers_bytes(
    pool: &SqlitePool,
    account_id: AccountId,
    bytes: &[u8],
    source_name: Option<&str>,
) -> Result<ImportSummary, ImportError> {
    let rows = rogers::parse_csv(bytes)?;
    let pending: Vec<_> = rows.iter().map(|r| r.to_pending(account_id)).collect();
    let file_sha256 = file_sha256_hex(bytes);

    // One tx wraps the insert + the PDF-overlap delete so a failure in
    // either half rolls both back. The delete runs AFTER the insert
    // because `import_pending_into` owns the file-hash check and the
    // account-currency check, which must gate the whole operation; if we
    // deleted first and then tripped those, rollback would restore the
    // PDF rows but only after an unnecessary write.
    let mut tx = pool.begin().await.map_err(StorageError::from)?;
    let (summary, _import_id) = import_pending_into(
        &mut tx,
        account_id,
        "rogers_csv",
        source_name,
        Some(&file_sha256),
        &pending,
    )
    .await?;
    delete_matching_pdf_rows(&mut tx, account_id, "rogers_pdf", &pending).await?;
    tx.commit().await.map_err(StorageError::from)?;
    Ok(summary)
}

/// Delete any prior PDF-sourced row for this account whose
/// `(posted_date, amount)` matches one of the just-inserted CSV rows. The
/// CSV rows themselves survive because their `import_id` points at a
/// CSV imports row, not the PDF one. No-op when `rows` is empty or no PDF
/// row happens to match. `pdf_source_kind` lets each issuer target its own
/// PDF importer (`rogers_pdf`, `cibc_pdf`, …).
async fn delete_matching_pdf_rows(
    conn: &mut SqliteConnection,
    account_id: AccountId,
    pdf_source_kind: &str,
    rows: &[PendingInsert],
) -> Result<(), ImportError> {
    for r in rows {
        sqlx::query(
            "DELETE FROM transactions
             WHERE account_id = ?1
               AND substr(posted_at, 1, 10) = ?2
               AND amount = ?3
               AND import_id IN (
                   SELECT id FROM imports WHERE source_kind = ?4
               )",
        )
        .bind(account_id.0)
        .bind(&r.posted_at_rfc3339[..10])
        .bind(r.amount.to_string())
        .bind(pdf_source_kind)
        .execute(&mut *conn)
        .await
        .map_err(StorageError::from)?;
    }
    Ok(())
}

/// Parse a CIBC CSV from an in-memory byte slice (uploads, tests) and
/// import it. `source_name` is recorded in `imports.file_path` as a label —
/// typically the uploaded filename.
///
/// Mirrors `import_rogers_bytes`: after inserting the CSV rows, any prior
/// `cibc_pdf` row for this account with the same `(posted_date, amount)`
/// is deleted so the richer CSV row replaces the PDF one rather than
/// duplicating it.
pub async fn import_cibc_bytes(
    pool: &SqlitePool,
    account_id: AccountId,
    bytes: &[u8],
    source_name: Option<&str>,
) -> Result<ImportSummary, ImportError> {
    let rows = cibc::parse_csv(bytes)?;
    let pending: Vec<_> = rows.iter().map(|r| r.to_pending(account_id)).collect();
    let file_sha256 = file_sha256_hex(bytes);

    let mut tx = pool.begin().await.map_err(StorageError::from)?;
    let (summary, _import_id) = import_pending_into(
        &mut tx,
        account_id,
        "cibc_csv",
        source_name,
        Some(&file_sha256),
        &pending,
    )
    .await?;
    delete_matching_pdf_rows(&mut tx, account_id, "cibc_pdf", &pending).await?;
    tx.commit().await.map_err(StorageError::from)?;
    Ok(summary)
}

/// Core import loop, shared by all importers. Runs inside a caller-provided
/// transaction so the account-currency check and every row insert share the
/// same snapshot — any failure mid-loop rolls back the `imports` row too.
/// Returns the summary plus the newly-inserted `imports.id`, so callers can
/// attach per-source metadata (e.g. PDF statement balances) in the same tx.
pub(crate) async fn import_pending_into(
    conn: &mut SqliteConnection,
    account_id: AccountId,
    source_kind: &str,
    file_path: Option<&str>,
    file_sha256: Option<&str>,
    rows: &[PendingInsert],
) -> Result<(ImportSummary, i64), ImportError> {
    let (account_currency, multi_currency) = load_account_currency(conn, account_id).await?;
    if !multi_currency {
        // Single-currency account: every row must match the account's
        // currency. This keeps the Rogers/CIBC/Wealthsimple safety net —
        // a USD row inside a CAD account's CSV is a loud error.
        for ins in rows {
            if ins.currency != account_currency {
                return Err(ImportError::CurrencyMismatch {
                    account_id: account_id.0,
                    expected: account_currency,
                    actual: ins.currency,
                });
            }
        }
    }

    if let Some(hash) = file_sha256 {
        reject_if_already_imported(conn, account_id, hash).await?;
    }

    let import_id: i64 = sqlx::query(
        "INSERT INTO imports (account_id, source_kind, file_path, file_sha256, row_count, status)
         VALUES (?, ?, ?, ?, ?, 'completed') RETURNING id",
    )
    .bind(account_id.0)
    .bind(source_kind)
    .bind(file_path)
    .bind(file_sha256)
    .bind(rows.len() as i64)
    .fetch_one(&mut *conn)
    .await
    .map_err(StorageError::from)?
    .get(0);

    let mut inserted = 0usize;
    let mut skipped = 0usize;

    for ins in rows {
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
        .bind(ins.currency.code())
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

    Ok((
        ImportSummary {
            total: rows.len(),
            inserted,
            skipped_duplicates: skipped,
        },
        import_id,
    ))
}

/// Return `FileAlreadyImported` if this account already has a completed
/// import with this `file_sha256`. The partial unique index on
/// `(account_id, file_sha256)` guarantees at most one match. Runs inside
/// the caller's tx so the check + insert are atomic.
async fn reject_if_already_imported(
    conn: &mut SqliteConnection,
    account_id: AccountId,
    file_sha256: &str,
) -> Result<(), ImportError> {
    let row = sqlx::query(
        "SELECT imported_at, file_path
         FROM imports
         WHERE account_id = ?
           AND file_sha256 = ?
           AND status      = 'completed'
         LIMIT 1",
    )
    .bind(account_id.0)
    .bind(file_sha256)
    .fetch_optional(&mut *conn)
    .await
    .map_err(StorageError::from)?;

    if let Some(row) = row {
        let imported_at: String = row.get("imported_at");
        let prev_path: Option<String> = row.get("file_path");
        return Err(ImportError::FileAlreadyImported {
            previous_imported_at: imported_at,
            prev_path,
        });
    }
    Ok(())
}

/// Fetch the declared currency and the `multi_currency` opt-in flag for an
/// account. Caller decides how to use them: single-currency importers match
/// every row's currency against the account; multi-currency accounts let
/// rows carry their own currency.
async fn load_account_currency(
    conn: &mut SqliteConnection,
    account_id: AccountId,
) -> Result<(Currency, bool), ImportError> {
    let row = sqlx::query("SELECT currency, multi_currency FROM accounts WHERE id = ?")
        .bind(account_id.0)
        .fetch_optional(&mut *conn)
        .await
        .map_err(StorageError::from)?;

    let row = row.ok_or(ImportError::AccountNotFound {
        account_id: account_id.0,
    })?;
    let currency_str: String = row.get("currency");
    let currency: Currency = currency_str.parse().map_err(|_| {
        StorageError::Decode(format!("unsupported currency {currency_str:?} on account"))
    })?;
    let multi_currency: i64 = row.get("multi_currency");
    Ok((currency, multi_currency != 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::open_in_memory;
    use std::io::Write;
    use tempfile::NamedTempFile;

    const FIXTURE: &str = include_str!("../../tests/fixtures/rogers_sample.csv");
    const CIBC_FIXTURE: &str = include_str!("../../tests/fixtures/cibc_sample.csv");
    const WEALTHSIMPLE_FIXTURE: &str = include_str!("../../tests/fixtures/wealthsimple_sample.csv");
    const WISE_FIXTURE: &str = include_str!("../../tests/fixtures/wise_sample.csv");
    const WISE_USD_FIXTURE: &str = include_str!("../../tests/fixtures/wise_usd_sample.csv");

    #[test]
    fn detect_source_picks_rogers_pdf_on_pdf_magic() {
        assert_eq!(detect_source(b"%PDF-1.7\n..."), Some(ImportKind::RogersPdf));
    }

    #[test]
    fn detect_source_picks_rogers_pdf_when_magic_is_offset() {
        // Rogers prepends a small Java-serialization header before %PDF-.
        let mut bytes = b"\xac\xed\x00\x05t\x00\x0fRogers.Statement".to_vec();
        bytes.extend_from_slice(b"%PDF-1.7\nrest");
        assert_eq!(detect_source(&bytes), Some(ImportKind::RogersPdf));
    }

    #[test]
    fn detect_source_picks_cibc_pdf_when_info_dict_marker_is_present() {
        // CIBC PDFs populate the info dict with `/Author (CIBC)`-style
        // entries. Anywhere in the file, as long as it's the `/Key (value)`
        // shape, counts.
        let mut bytes = b"%PDF-1.7\n".to_vec();
        bytes.extend_from_slice(b"<< /Author (CIBC) /Title (Statement) >>\n");
        assert_eq!(detect_source(&bytes), Some(ImportKind::CibcPdf));

        // `/Producer (CIBC Print Composer v3)` shape from older vintages.
        let mut bytes = b"%PDF-1.7\n".to_vec();
        bytes.extend_from_slice(b"/Producer (CIBC Print Composer v3)\n");
        assert_eq!(detect_source(&bytes), Some(ImportKind::CibcPdf));
    }

    #[test]
    fn detect_source_ignores_cibc_inside_content_stream() {
        // A Rogers statement whose page text happens to contain the word
        // `CIBC` (merchant name on a bill payment, legalese, etc.) must
        // still route to the Rogers importer — the fingerprint is the
        // info-dict entry shape, not any occurrence of the string.
        let mut bytes = b"%PDF-1.7\n".to_vec();
        bytes.extend_from_slice(b"/Author (Rogers Bank)\n");
        bytes.extend_from_slice(b"BT /F1 10 Tf (Payment to CIBC CREDIT CARD) Tj ET\n");
        assert_eq!(detect_source(&bytes), Some(ImportKind::RogersPdf));
    }

    #[test]
    fn detect_source_picks_rogers_csv_from_header() {
        assert_eq!(
            detect_source(FIXTURE.as_bytes()),
            Some(ImportKind::RogersCsv)
        );
    }

    #[test]
    fn detect_source_picks_wealthsimple_csv_from_quoted_header() {
        assert_eq!(
            detect_source(WEALTHSIMPLE_FIXTURE.as_bytes()),
            Some(ImportKind::WealthsimpleCsv)
        );
    }

    #[test]
    fn detect_source_picks_wise_csv_from_transferwise_id_header() {
        assert_eq!(
            detect_source(WISE_FIXTURE.as_bytes()),
            Some(ImportKind::WiseCsv)
        );
    }

    #[test]
    fn detect_source_picks_cibc_csv_from_headerless_iso_date_row() {
        assert_eq!(
            detect_source(CIBC_FIXTURE.as_bytes()),
            Some(ImportKind::CibcCsv)
        );
    }

    #[test]
    fn detect_source_returns_none_on_unknown_shape() {
        assert_eq!(detect_source(b"some,unknown,shape\nfoo,bar,baz\n"), None);
    }

    #[test]
    fn detect_source_returns_none_on_empty_input() {
        assert_eq!(detect_source(b""), None);
    }

    async fn make_rogers_account(pool: &SqlitePool, currency: &str) -> AccountId {
        make_account(pool, "Rogers WE", "Rogers", currency).await
    }

    async fn make_cibc_account(pool: &SqlitePool, currency: &str) -> AccountId {
        make_account(pool, "CIBC Dividend", "CIBC", currency).await
    }

    async fn make_account(
        pool: &SqlitePool,
        name: &str,
        institution: &str,
        currency: &str,
    ) -> AccountId {
        let id: i64 = sqlx::query(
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
    async fn reimport_same_bytes_returns_file_already_imported() {
        // Byte-identical re-upload is rejected before any row dedup runs, so
        // the user gets a loud "already imported" rather than a silent
        // zero-row summary.
        let pool = open_in_memory().await.unwrap();
        let acct = make_rogers_account(&pool, "CAD").await;
        let csv = write_temp_csv(FIXTURE);

        import_rogers_csv(&pool, acct, csv.path()).await.unwrap();
        let err = import_rogers_csv(&pool, acct, csv.path())
            .await
            .unwrap_err();
        assert!(
            matches!(err, ImportError::FileAlreadyImported { .. }),
            "got {err:?}"
        );

        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM transactions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count.0, 4, "second import must not add or remove rows");
    }

    /// Seed one row tied to a `rogers_pdf` imports row owned by `acct`, so
    /// the CSV-after-PDF tests can check which rows survive. `posted` is a
    /// `YYYY-MM-DD` string and `amount` is the decimal string stored in
    /// `transactions.amount` — match it against the CSV fixture to control
    /// whether the CSV import is expected to replace this row.
    async fn seed_pdf_row(pool: &SqlitePool, acct: AccountId, posted: &str, amount: &str) {
        let import_id: i64 = sqlx::query(
            "INSERT INTO imports (account_id, source_kind, file_path, row_count, status)
             VALUES (?, 'rogers_pdf', 'synth.pdf', 1, 'completed') RETURNING id",
        )
        .bind(acct.0)
        .fetch_one(pool)
        .await
        .unwrap()
        .get(0);
        sqlx::query(
            "INSERT INTO transactions
               (account_id, posted_at, amount, currency,
                description_raw, memo, import_id, source_row_hash)
             VALUES (?, ?, ?, 'CAD', 'SEED-PDF', '', ?, ?)",
        )
        .bind(acct.0)
        .bind(format!("{posted}T00:00:00Z"))
        .bind(amount)
        .bind(import_id)
        // source_row_hash must be unique per account; derive it from the seed.
        .bind(format!("pdf-seed-{posted}-{amount}"))
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn csv_replaces_matching_prior_pdf_rows_but_keeps_the_rest() {
        // Regression: before this fix, PDF rows survived a subsequent CSV
        // import even when both referred to the same transaction — PDF and
        // CSV use disjoint `source_row_hash` layouts, so the per-row dedup
        // couldn't match them. CSV now deletes any prior rogers_pdf row
        // with the same (posted_date, amount). PDF rows that don't match
        // any CSV row — including PDF-only days inside the CSV's span —
        // must survive, because the CSV doesn't always cover every day in
        // its span.
        let pool = open_in_memory().await.unwrap();
        let acct = make_rogers_account(&pool, "CAD").await;

        // Fixture has CSV rows on 2026-03-06 (-5.00) and 2026-03-01 (-500.00).
        // Seed four PDF rows:
        //  (a) 2026-03-06 / -5.00 — matches a CSV row → deleted
        //  (b) 2026-03-01 / -500.00 — matches a CSV row → deleted
        //  (c) 2026-03-08 / 99.99 — inside CSV span, PDF-only day → kept
        //  (d) 2026-02-10 / 1.23 — before CSV span → kept
        seed_pdf_row(&pool, acct, "2026-03-06", "-5.00").await;
        seed_pdf_row(&pool, acct, "2026-03-01", "-500.00").await;
        seed_pdf_row(&pool, acct, "2026-03-08", "99.99").await;
        seed_pdf_row(&pool, acct, "2026-02-10", "1.23").await;

        let csv = write_temp_csv(FIXTURE);
        import_rogers_csv(&pool, acct, csv.path()).await.unwrap();

        let surviving: Vec<(String, String)> = sqlx::query_as(
            "SELECT substr(posted_at,1,10), CAST(amount AS TEXT)
             FROM transactions
             ORDER BY posted_at, amount",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        // Expected: the two PDF rows on PDF-only / outside-range days
        // survive; the four CSV rows are present; the two matching PDF
        // rows are gone.
        let expected = vec![
            ("2026-02-10".to_string(), "1.23".to_string()), // PDF kept (before CSV)
            ("2026-03-01".to_string(), "-500".to_string()), // CSV
            ("2026-03-06".to_string(), "-5".to_string()),   // CSV (replaced PDF)
            ("2026-03-08".to_string(), "99.99".to_string()), // PDF kept (PDF-only day)
            ("2026-03-11".to_string(), "100".to_string()),  // CSV
            ("2026-03-16".to_string(), "12.34".to_string()), // CSV
        ];
        assert_eq!(surviving, expected);
    }

    #[tokio::test]
    async fn empty_csv_after_pdf_leaves_pdf_rows_alone() {
        // An empty CSV (header-only) mustn't wipe anything. With no rows
        // in the import, there are no `(posted_date, amount)` keys to
        // match PDF rows against, so the delete loop is a no-op.
        let pool = open_in_memory().await.unwrap();
        let acct = make_rogers_account(&pool, "CAD").await;
        seed_pdf_row(&pool, acct, "2026-03-01", "-500.00").await;
        seed_pdf_row(&pool, acct, "2026-03-06", "-5.00").await;

        let csv = write_temp_csv(FIXTURE.lines().next().unwrap());
        import_rogers_csv(&pool, acct, csv.path()).await.unwrap();

        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM transactions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 2, "PDF rows must survive an empty CSV import");
    }

    #[tokio::test]
    async fn same_bytes_into_different_accounts_both_succeed() {
        // The file-hash guard is per-account: uploading the same CSV to
        // two different accounts is a legitimate workflow (e.g. a joint
        // card split by cardholder) and should not be rejected.
        let pool = open_in_memory().await.unwrap();
        let a = make_account(&pool, "Rogers A", "Rogers", "CAD").await;
        let b = make_account(&pool, "Rogers B", "Rogers", "CAD").await;
        let csv = write_temp_csv(FIXTURE);

        import_rogers_csv(&pool, a, csv.path()).await.unwrap();
        let second = import_rogers_csv(&pool, b, csv.path()).await.unwrap();
        assert_eq!(second.inserted, 4);

        let imports: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM imports")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(imports.0, 2, "each account gets its own imports row");

        for acct in [a, b] {
            let n: (i64,) =
                sqlx::query_as("SELECT COUNT(*) FROM transactions WHERE account_id = ?")
                    .bind(acct.0)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(n.0, 4, "account {} should have 4 transactions", acct.0);
        }
    }

    #[tokio::test]
    async fn reimport_different_bytes_still_dedups_by_row_hash() {
        // Re-exporting the same statement can produce a different byte stream
        // (CRLF vs LF line endings are the classic case) while carrying the
        // same rows. The file-hash guard doesn't apply, but the per-row hash
        // should skip every row.
        let pool = open_in_memory().await.unwrap();
        let acct = make_rogers_account(&pool, "CAD").await;
        let csv = write_temp_csv(FIXTURE);
        let csv_crlf = write_temp_csv(&FIXTURE.replace('\n', "\r\n"));

        import_rogers_csv(&pool, acct, csv.path()).await.unwrap();
        let second = import_rogers_csv(&pool, acct, csv_crlf.path())
            .await
            .unwrap();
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
        // `expected` is now the account's declared currency; `actual` is
        // the row's currency — so a CAD row in a USD account reports
        // expected: Usd, actual: Cad.
        assert!(
            matches!(
                err,
                ImportError::CurrencyMismatch {
                    expected: Currency::Usd,
                    actual: Currency::Cad,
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
        let pending: Vec<_> = rows.iter().map(|r| r.to_pending(acct)).collect();
        let (summary, _import_id) = import_pending_into(
            &mut tx,
            acct,
            "rogers_csv",
            Some("ephemeral.csv"),
            None,
            &pending,
        )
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

    #[tokio::test]
    async fn cibc_import_inserts_all_rows_first_time() {
        let pool = open_in_memory().await.unwrap();
        let acct = make_cibc_account(&pool, "CAD").await;
        let csv = write_temp_csv(CIBC_FIXTURE);

        let summary = import_cibc_csv(&pool, acct, csv.path()).await.unwrap();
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

        let source_kind: (String,) = sqlx::query_as("SELECT source_kind FROM imports")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(source_kind.0, "cibc_csv");
    }

    #[tokio::test]
    async fn cibc_reimport_same_bytes_returns_file_already_imported() {
        let pool = open_in_memory().await.unwrap();
        let acct = make_cibc_account(&pool, "CAD").await;
        let csv = write_temp_csv(CIBC_FIXTURE);

        import_cibc_csv(&pool, acct, csv.path()).await.unwrap();
        let err = import_cibc_csv(&pool, acct, csv.path()).await.unwrap_err();
        assert!(
            matches!(err, ImportError::FileAlreadyImported { .. }),
            "got {err:?}"
        );

        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM transactions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count.0, 4);
    }

    #[tokio::test]
    async fn cibc_rejects_account_with_wrong_currency() {
        let pool = open_in_memory().await.unwrap();
        let acct = make_cibc_account(&pool, "USD").await;
        let csv = write_temp_csv(CIBC_FIXTURE);

        let err = import_cibc_csv(&pool, acct, csv.path()).await.unwrap_err();
        assert!(
            matches!(
                err,
                ImportError::CurrencyMismatch {
                    expected: Currency::Usd,
                    actual: Currency::Cad,
                    ..
                }
            ),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn cibc_rollback_discards_imports_row_and_transactions() {
        let pool = open_in_memory().await.unwrap();
        let acct = make_cibc_account(&pool, "CAD").await;

        let mut tx = pool.begin().await.unwrap();
        let rows = cibc::parse_csv(CIBC_FIXTURE.as_bytes()).unwrap();
        let pending: Vec<_> = rows.iter().map(|r| r.to_pending(acct)).collect();
        let (summary, _import_id) = import_pending_into(
            &mut tx,
            acct,
            "cibc_csv",
            Some("ephemeral.csv"),
            None,
            &pending,
        )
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
        assert_eq!(imports.0, 0);
        assert_eq!(txns.0, 0);
    }

    /// CIBC analogue of `seed_pdf_row`: plant a row tied to a `cibc_pdf`
    /// imports row so the CSV-after-PDF replace tests can tell which rows
    /// survive.
    async fn seed_cibc_pdf_row(pool: &SqlitePool, acct: AccountId, posted: &str, amount: &str) {
        let import_id: i64 = sqlx::query(
            "INSERT INTO imports (account_id, source_kind, file_path, row_count, status)
             VALUES (?, 'cibc_pdf', 'synth.pdf', 1, 'completed') RETURNING id",
        )
        .bind(acct.0)
        .fetch_one(pool)
        .await
        .unwrap()
        .get(0);
        sqlx::query(
            "INSERT INTO transactions
               (account_id, posted_at, amount, currency,
                description_raw, memo, import_id, source_row_hash)
             VALUES (?, ?, ?, 'CAD', 'SEED-PDF', '', ?, ?)",
        )
        .bind(acct.0)
        .bind(format!("{posted}T00:00:00Z"))
        .bind(amount)
        .bind(import_id)
        .bind(format!("cibc-pdf-seed-{posted}-{amount}"))
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn cibc_csv_replaces_matching_prior_pdf_rows_but_keeps_the_rest() {
        // Mirror of `csv_replaces_matching_prior_pdf_rows_but_keeps_the_rest`
        // for CIBC. The CIBC fixture posts rows on 2026-03-{05,10,14,15} with
        // amounts {-5.00, -500.00, 100.00, 12.34}. Seed PDF rows that match
        // two of those — they should be deleted; other PDF rows survive.
        let pool = open_in_memory().await.unwrap();
        let acct = make_cibc_account(&pool, "CAD").await;

        seed_cibc_pdf_row(&pool, acct, "2026-03-05", "-5.00").await;
        seed_cibc_pdf_row(&pool, acct, "2026-03-10", "-500.00").await;
        seed_cibc_pdf_row(&pool, acct, "2026-03-12", "99.99").await;
        seed_cibc_pdf_row(&pool, acct, "2026-02-10", "1.23").await;

        let csv = write_temp_csv(CIBC_FIXTURE);
        import_cibc_csv(&pool, acct, csv.path()).await.unwrap();

        let surviving: Vec<(String, String)> = sqlx::query_as(
            "SELECT substr(posted_at,1,10), CAST(amount AS TEXT)
             FROM transactions
             ORDER BY posted_at, amount",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let expected = vec![
            ("2026-02-10".to_string(), "1.23".to_string()), // PDF kept (before CSV)
            ("2026-03-05".to_string(), "-5".to_string()),   // CSV (replaced PDF)
            ("2026-03-10".to_string(), "-500".to_string()), // CSV (replaced PDF)
            ("2026-03-12".to_string(), "99.99".to_string()), // PDF kept (PDF-only day)
            ("2026-03-14".to_string(), "100".to_string()),  // CSV
            ("2026-03-15".to_string(), "12.34".to_string()), // CSV
        ];
        assert_eq!(surviving, expected);
    }

    async fn make_wealthsimple_account(pool: &SqlitePool, currency: &str) -> AccountId {
        make_account(pool, "Wealthsimple Card", "Wealthsimple", currency).await
    }

    #[tokio::test]
    async fn wealthsimple_imports_rows_and_records_source_kind() {
        let pool = open_in_memory().await.unwrap();
        let acct = make_wealthsimple_account(&pool, "CAD").await;
        let csv = write_temp_csv(WEALTHSIMPLE_FIXTURE);
        let summary = import_wealthsimple_csv(&pool, acct, csv.path())
            .await
            .unwrap();
        assert_eq!(summary.total, 4);
        assert_eq!(summary.inserted, 4);
        assert_eq!(summary.skipped_duplicates, 0);

        let source_kind: (String,) =
            sqlx::query_as("SELECT source_kind FROM imports WHERE account_id = ?")
                .bind(acct.0)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(source_kind.0, "wealthsimple_csv");

        // Description goes into both description_raw and merchant (the
        // `details` field is the only merchant-ish column the export
        // provides).
        let row: (String, Option<String>, String) = sqlx::query_as(
            "SELECT description_raw, merchant, memo
             FROM transactions
             WHERE account_id = ?
             ORDER BY posted_at DESC
             LIMIT 1",
        )
        .bind(acct.0)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0, "TEST CAFE");
        assert_eq!(row.1.as_deref(), Some("TEST CAFE"));
        assert_eq!(row.2, "Purchase");
    }

    #[tokio::test]
    async fn wealthsimple_reimport_same_file_is_rejected() {
        let pool = open_in_memory().await.unwrap();
        let acct = make_wealthsimple_account(&pool, "CAD").await;
        let csv = write_temp_csv(WEALTHSIMPLE_FIXTURE);
        import_wealthsimple_csv(&pool, acct, csv.path())
            .await
            .unwrap();
        let err = import_wealthsimple_csv(&pool, acct, csv.path())
            .await
            .unwrap_err();
        assert!(
            matches!(err, ImportError::FileAlreadyImported { .. }),
            "got {err:?}"
        );
    }

    async fn make_wise_account(pool: &SqlitePool) -> AccountId {
        let id: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency, multi_currency)
             VALUES ('Wise', 'Wise', 'Cash', 'CAD', 1)
             RETURNING id",
        )
        .fetch_one(pool)
        .await
        .unwrap()
        .get(0);
        AccountId(id)
    }

    #[tokio::test]
    async fn wise_importer_persists_cad_rows_into_multi_currency_account() {
        let pool = open_in_memory().await.unwrap();
        let acct = make_wise_account(&pool).await;
        let csv = write_temp_csv(WISE_FIXTURE);

        let summary = import_wise_csv(&pool, acct, csv.path()).await.unwrap();
        assert_eq!(summary.total, 5);
        assert_eq!(summary.inserted, 5);
        assert_eq!(summary.skipped_duplicates, 0);

        let source_kind: (String,) = sqlx::query_as("SELECT source_kind FROM imports")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(source_kind.0, "wise_csv");

        // All Wise-sample rows are CAD.
        let distinct: Vec<(String,)> = sqlx::query_as("SELECT DISTINCT currency FROM transactions")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(distinct.len(), 1);
        assert_eq!(distinct[0].0, "CAD");
    }

    #[tokio::test]
    async fn wise_importer_routes_rows_by_their_own_currency() {
        // A multi-currency account must accept rows in non-account currencies
        // (the USD Wise export lands in the same account as the CAD one).
        let pool = open_in_memory().await.unwrap();
        let acct = make_wise_account(&pool).await;
        let usd_csv = write_temp_csv(WISE_USD_FIXTURE);

        let summary = import_wise_csv(&pool, acct, usd_csv.path()).await.unwrap();
        assert_eq!(summary.inserted, 2);

        let distinct: Vec<(String,)> =
            sqlx::query_as("SELECT DISTINCT currency FROM transactions ORDER BY 1")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(distinct.len(), 1);
        assert_eq!(distinct[0].0, "USD");
    }

    #[tokio::test]
    async fn single_currency_account_rejects_off_currency_wise_row() {
        // Importing Wise's USD CSV into a single-currency CAD account must
        // fail with CurrencyMismatch, preserving the safety net that every
        // non-Wise importer relies on.
        let pool = open_in_memory().await.unwrap();
        let acct: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('Wise (single)', 'Wise', 'Cash', 'CAD')
             RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        let csv = write_temp_csv(WISE_USD_FIXTURE);
        let err = import_wise_csv(&pool, AccountId(acct), csv.path())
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
    async fn cibc_description_stored_as_description_raw_with_null_merchant() {
        let pool = open_in_memory().await.unwrap();
        let acct = make_cibc_account(&pool, "CAD").await;
        let csv = write_temp_csv(CIBC_FIXTURE);
        import_cibc_csv(&pool, acct, csv.path()).await.unwrap();

        let row: (String, Option<String>) = sqlx::query_as(
            "SELECT description_raw, merchant
             FROM transactions
             WHERE account_id = ?
             ORDER BY posted_at DESC
             LIMIT 1",
        )
        .bind(acct.0)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0, "TEST CAFE VANCOUVER, BC");
        assert_eq!(row.1, None, "CIBC has no merchant column");
    }
}
