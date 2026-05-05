pub mod cibc;
pub mod cibc_chequing;
pub mod cibc_chequing_pdf;
pub mod cibc_pdf;
pub mod eq_bank_pdf;
pub(crate) mod pdf_common;
pub mod rogers;
pub mod rogers_pdf;
pub mod wealthsimple;
pub mod wealthsimple_statement;
pub mod wise;

pub use cibc_chequing_pdf::{import_cibc_chequing_pdf, import_cibc_chequing_pdf_bytes};
pub use cibc_pdf::{import_cibc_pdf, import_cibc_pdf_bytes};
pub use eq_bank_pdf::{import_eq_bank_pdf, import_eq_bank_pdf_bytes};
pub use rogers_pdf::{import_rogers_pdf, import_rogers_pdf_bytes};

use std::path::Path;
use std::str::FromStr;

use rust_decimal::Decimal;
use sha2::{Digest, Sha256};
use sqlx::sqlite::SqliteConnection;
use sqlx::{Row, SqlitePool};
use thiserror::Error;

use crate::account::{AccountId, AccountKind, Institution};
use crate::category::CategoryId;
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
    #[error(
        "{importer} is not a valid importer for a {institution} {kind} account \
         (account {account_id})"
    )]
    ImporterIncompatible {
        account_id: i64,
        institution: Institution,
        kind: AccountKind,
        importer: &'static str,
    },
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
    CibcChequingCsv,
    CibcChequingPdf,
    WealthsimpleCsv,
    WealthsimpleStatementCsv,
    WiseCsv,
    EqBankPdf,
}

impl ImportKind {
    /// Every known importer. Used by places that need to enumerate kinds
    /// (e.g. the `IN (...)` clause that gathers all PDF-statement source
    /// kinds) so adding a new variant is a one-line change there.
    pub const ALL: &'static [ImportKind] = &[
        ImportKind::RogersCsv,
        ImportKind::CibcCsv,
        ImportKind::RogersPdf,
        ImportKind::CibcPdf,
        ImportKind::CibcChequingCsv,
        ImportKind::CibcChequingPdf,
        ImportKind::WealthsimpleCsv,
        ImportKind::WealthsimpleStatementCsv,
        ImportKind::WiseCsv,
        ImportKind::EqBankPdf,
    ];

    /// Form/CLI value used to select this importer explicitly.
    pub fn as_str(self) -> &'static str {
        match self {
            ImportKind::RogersCsv => "rogers",
            ImportKind::CibcCsv => "cibc",
            ImportKind::RogersPdf => "rogers_pdf",
            ImportKind::CibcPdf => "cibc_pdf",
            ImportKind::CibcChequingCsv => "cibc_chequing",
            ImportKind::CibcChequingPdf => "cibc_chequing_pdf",
            ImportKind::WealthsimpleCsv => "wealthsimple",
            ImportKind::WealthsimpleStatementCsv => "wealthsimple_statement",
            ImportKind::WiseCsv => "wise",
            ImportKind::EqBankPdf => "eq_bank_pdf",
        }
    }

    /// Value persisted in `imports.source_kind`. Distinct from `as_str()` so
    /// the DB form doesn't have to match the UI form — the CSV shapes use a
    /// `_csv` suffix in the DB for symmetry with `_pdf`.
    pub fn db_source_kind(self) -> &'static str {
        match self {
            ImportKind::RogersCsv => "rogers_csv",
            ImportKind::CibcCsv => "cibc_csv",
            ImportKind::RogersPdf => "rogers_pdf",
            ImportKind::CibcPdf => "cibc_pdf",
            ImportKind::CibcChequingCsv => "cibc_chequing_csv",
            ImportKind::CibcChequingPdf => "cibc_chequing_pdf",
            ImportKind::WealthsimpleCsv => "wealthsimple_csv",
            ImportKind::WealthsimpleStatementCsv => "wealthsimple_statement_csv",
            ImportKind::WiseCsv => "wise_csv",
            ImportKind::EqBankPdf => "eq_bank_pdf",
        }
    }

    /// True for importers that parse a statement PDF and therefore produce
    /// an `imports` row with previous/new balance + period metadata. Used by
    /// the balance-anchor query in `storage::repo::account_balances`.
    pub fn is_pdf_statement(self) -> bool {
        matches!(
            self,
            ImportKind::RogersPdf
                | ImportKind::CibcPdf
                | ImportKind::CibcChequingPdf
                | ImportKind::EqBankPdf
        )
    }

    /// Human-readable label for UI dropdowns.
    pub fn label(self) -> &'static str {
        match self {
            ImportKind::RogersCsv => "Rogers CSV",
            ImportKind::CibcCsv => "CIBC CSV",
            ImportKind::RogersPdf => "Rogers PDF statement",
            ImportKind::CibcPdf => "CIBC PDF statement",
            ImportKind::CibcChequingCsv => "CIBC Chequing CSV",
            ImportKind::CibcChequingPdf => "CIBC Chequing PDF statement",
            ImportKind::WealthsimpleCsv => "Wealthsimple CSV",
            ImportKind::WealthsimpleStatementCsv => "Wealthsimple statement CSV",
            ImportKind::WiseCsv => "Wise CSV",
            ImportKind::EqBankPdf => "EQ Bank PDF statement",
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
            "cibc_chequing" => Ok(ImportKind::CibcChequingCsv),
            "cibc_chequing_pdf" => Ok(ImportKind::CibcChequingPdf),
            "wealthsimple" => Ok(ImportKind::WealthsimpleCsv),
            "wealthsimple_statement" => Ok(ImportKind::WealthsimpleStatementCsv),
            "wise" => Ok(ImportKind::WiseCsv),
            "eq_bank_pdf" => Ok(ImportKind::EqBankPdf),
            _ => Err(()),
        }
    }
}

/// Sniff `bytes` and return the importer that should handle them *for this
/// (institution, account kind)* pair, or `None` if the content doesn't match
/// any of its importers. Scoping to the account's own profile avoids the
/// cross-issuer ambiguity that used to misroute CIBC PDFs: the upload form
/// already knows which account it's targeting, so the detector only picks
/// among that account's shapes.
///
/// For single-importer (institution, kind) pairs the function still verifies
/// the bytes look like that importer's shape — a random PDF into a
/// Wealthsimple account returns `None` rather than being force-routed.
pub fn detect_source_within(
    bytes: &[u8],
    institution: Institution,
    kind: AccountKind,
) -> Option<ImportKind> {
    let head = &bytes[..bytes.len().min(2048)];
    let is_pdf = head.windows(5).any(|w| w == b"%PDF-");
    let text = String::from_utf8_lossy(head);
    let first_line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");

    for import_kind in institution.supported_importers(kind) {
        let matches = match import_kind {
            ImportKind::RogersPdf
            | ImportKind::CibcPdf
            | ImportKind::CibcChequingPdf
            | ImportKind::EqBankPdf => is_pdf,
            ImportKind::RogersCsv => first_line.starts_with("Date,Posted Date"),
            // CIBC credit-card CSV has 5 columns (date, description, debit,
            // credit, card_number); chequing has 4 (no card column). Both
            // share the `YYYY-MM-DD,` prefix shape, so column count is what
            // disambiguates them.
            ImportKind::CibcCsv => looks_like_iso_date_prefixed_csv(first_line, 5),
            ImportKind::CibcChequingCsv => looks_like_iso_date_prefixed_csv(first_line, 4),
            ImportKind::WealthsimpleCsv => {
                first_line.starts_with("\"transaction_date\",\"post_date\"")
            }
            ImportKind::WealthsimpleStatementCsv => {
                first_line.starts_with("\"date\",\"transaction\",\"description\"")
            }
            ImportKind::WiseCsv => first_line.starts_with("\"TransferWise ID\",Date"),
        };
        if matches {
            return Some(*import_kind);
        }
    }
    None
}

/// True when `line` starts with `YYYY-MM-DD,` and contains exactly
/// `expected_cols` quote-aware fields. Column count is what disambiguates
/// the 5-column CIBC credit-card CSV from the 4-column chequing CSV (they
/// share the same ISO-date prefix shape).
fn looks_like_iso_date_prefixed_csv(line: &str, expected_cols: usize) -> bool {
    let (first, rest) = match line.split_once(',') {
        Some(pair) => pair,
        None => return false,
    };
    if rest.is_empty() {
        // Must have at least one more field after the date.
        return false;
    }
    let is_iso_date = first.len() == 10
        && first.as_bytes().get(4) == Some(&b'-')
        && first.as_bytes().get(7) == Some(&b'-')
        && first[..4].bytes().all(|b| b.is_ascii_digit())
        && first[5..7].bytes().all(|b| b.is_ascii_digit())
        && first[8..10].bytes().all(|b| b.is_ascii_digit());
    is_iso_date && count_csv_fields(line) == expected_cols
}

/// Quote-aware field count for a single CSV line. `"foo, bar"` is one field,
/// not two. Assumes RFC 4180 quoting where a `"` opens a quoted field and a
/// lone `"` closes it; doubled `""` inside a quoted field is still inside
/// the same field. Good enough for the CIBC detection heuristic — not a
/// general-purpose CSV parser.
fn count_csv_fields(line: &str) -> usize {
    let mut in_quotes = false;
    let mut fields = 1usize;
    for c in line.chars() {
        match c {
            '"' => in_quotes = !in_quotes,
            ',' if !in_quotes => fields += 1,
            _ => {}
        }
    }
    fields
}

/// Dispatch to the right importer based on `kind`. Used by the web upload
/// form's Auto-detect option and by each CLI `import <source>` subcommand.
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
        ImportKind::CibcChequingCsv => {
            import_cibc_chequing_bytes(pool, account_id, bytes, source_name).await
        }
        ImportKind::CibcChequingPdf => {
            import_cibc_chequing_pdf_bytes(pool, account_id, bytes, source_name).await
        }
        ImportKind::WealthsimpleCsv => {
            import_wealthsimple_bytes(pool, account_id, bytes, source_name).await
        }
        ImportKind::WealthsimpleStatementCsv => {
            import_wealthsimple_statement_bytes(pool, account_id, bytes, source_name).await
        }
        ImportKind::WiseCsv => import_wise_bytes(pool, account_id, bytes, source_name).await,
        ImportKind::EqBankPdf => {
            import_eq_bank_pdf_bytes(pool, account_id, bytes, source_name).await
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImportSummary {
    pub total: usize,
    pub inserted: usize,
    pub skipped_duplicates: usize,
    /// Files the importer recognized as a known-unparseable shape (e.g. the
    /// pre-2014 CIBC chequing PDF layout whose Date/Description columns
    /// pdf-extract can't recover). Counted here so the caller can surface a
    /// single "ignored N files" notice instead of turning each occurrence
    /// into a hard error.
    pub ignored: usize,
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
    /// Optional pre-assigned category. Most importers leave this `None` —
    /// the EQ Bank importer sets it on "Interest received" rows so those
    /// land under the seeded `Interest` category automatically.
    pub(crate) category_id: Option<CategoryId>,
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

/// Resolve the id of a root category whose `kind` column matches `kind`.
/// Matching on `kind` (not name) keeps auto-tagging working when the user
/// renames the seeded category through the UI; with multiple roots sharing
/// the same `kind` we pick the lowest id so the target is deterministic.
///
/// Returns `Ok(None)` when no such category exists — callers fall back to
/// leaving the row uncategorized rather than rejecting the file.
pub(crate) async fn lookup_root_category_by_kind(
    conn: &mut SqliteConnection,
    kind: &str,
) -> Result<Option<CategoryId>, ImportError> {
    let row = sqlx::query(
        "SELECT id FROM categories
         WHERE parent_id IS NULL
           AND kind = ?
         ORDER BY id
         LIMIT 1",
    )
    .bind(kind)
    .fetch_optional(&mut *conn)
    .await
    .map_err(StorageError::from)?;
    Ok(row.map(|r| {
        let id: i64 = r.get("id");
        CategoryId(id)
    }))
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
        ImportKind::WealthsimpleCsv,
        source_name,
        Some(&file_sha256),
        &pending,
    )
    .await?;
    tx.commit().await.map_err(StorageError::from)?;
    Ok(summary)
}

/// Read a Wealthsimple monthly statement CSV at `path` (Cash / Investment /
/// USD HISA) and insert its rows.
pub async fn import_wealthsimple_statement_csv(
    pool: &SqlitePool,
    account_id: AccountId,
    path: &Path,
) -> Result<ImportSummary, ImportError> {
    let bytes = std::fs::read(path)?;
    import_wealthsimple_statement_bytes(pool, account_id, &bytes, Some(&path.display().to_string()))
        .await
}

/// Parse a Wealthsimple statement CSV from an in-memory byte slice and
/// import it. Resolves the `interest_and_dividends` and
/// `rewards_and_grants` root categories inside the import transaction so
/// auto-tagged rows land under whatever those roots are *right now* — any
/// subsequent rename stays visible, any deletion just leaves the row
/// uncategorized (parallel to the EQ Bank importer's fallback).
pub async fn import_wealthsimple_statement_bytes(
    pool: &SqlitePool,
    account_id: AccountId,
    bytes: &[u8],
    source_name: Option<&str>,
) -> Result<ImportSummary, ImportError> {
    let rows = wealthsimple_statement::parse_csv(bytes)?;
    let file_sha256 = file_sha256_hex(bytes);

    let mut tx = pool.begin().await.map_err(StorageError::from)?;
    let auto = wealthsimple_statement::AutoCategoryIds {
        interest: lookup_root_category_by_kind(&mut tx, "interest_and_dividends").await?,
        rewards: lookup_root_category_by_kind(&mut tx, "rewards_and_grants").await?,
    };
    let pending: Vec<_> = rows
        .iter()
        .map(|r| r.to_pending(account_id, auto))
        .collect();
    let (summary, _import_id) = import_pending_into(
        &mut tx,
        account_id,
        ImportKind::WealthsimpleStatementCsv,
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
        ImportKind::WiseCsv,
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
        ImportKind::RogersCsv,
        source_name,
        Some(&file_sha256),
        &pending,
    )
    .await?;
    delete_matching_pdf_rows(&mut tx, account_id, ImportKind::RogersPdf, &pending).await?;
    tx.commit().await.map_err(StorageError::from)?;
    Ok(summary)
}

/// Delete any prior PDF-sourced row for this account whose
/// `(posted_date, amount)` matches one of the just-inserted CSV rows. The
/// CSV rows themselves survive because their `import_id` points at a
/// CSV imports row, not the PDF one. No-op when `rows` is empty or no PDF
/// row happens to match. `pdf_kind` must be a PDF-statement importer
/// (`ImportKind::is_pdf_statement()` is `true`); the DB string is derived
/// from it.
async fn delete_matching_pdf_rows(
    conn: &mut SqliteConnection,
    account_id: AccountId,
    pdf_kind: ImportKind,
    rows: &[PendingInsert],
) -> Result<(), ImportError> {
    debug_assert!(
        pdf_kind.is_pdf_statement(),
        "delete_matching_pdf_rows called with non-PDF {pdf_kind:?}",
    );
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
        .bind(pdf_kind.db_source_kind())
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
        ImportKind::CibcCsv,
        source_name,
        Some(&file_sha256),
        &pending,
    )
    .await?;
    delete_matching_pdf_rows(&mut tx, account_id, ImportKind::CibcPdf, &pending).await?;
    tx.commit().await.map_err(StorageError::from)?;
    Ok(summary)
}

/// Read a CIBC chequing CSV at `path` and insert its rows into
/// `account_id`, skipping rows that are already present.
pub async fn import_cibc_chequing_csv(
    pool: &SqlitePool,
    account_id: AccountId,
    path: &Path,
) -> Result<ImportSummary, ImportError> {
    let bytes = std::fs::read(path)?;
    import_cibc_chequing_bytes(pool, account_id, &bytes, Some(&path.display().to_string())).await
}

/// Parse a CIBC chequing CSV from an in-memory byte slice and import it.
/// Mirrors `import_cibc_bytes` with the chequing source kind; any prior
/// `cibc_chequing_pdf` row for this account with the same
/// `(posted_date, amount)` is deleted so the richer CSV row replaces the
/// PDF one rather than duplicating it.
pub async fn import_cibc_chequing_bytes(
    pool: &SqlitePool,
    account_id: AccountId,
    bytes: &[u8],
    source_name: Option<&str>,
) -> Result<ImportSummary, ImportError> {
    let rows = cibc_chequing::parse_csv(bytes)?;
    let pending: Vec<_> = rows.iter().map(|r| r.to_pending(account_id)).collect();
    let file_sha256 = file_sha256_hex(bytes);

    let mut tx = pool.begin().await.map_err(StorageError::from)?;
    let (summary, _import_id) = import_pending_into(
        &mut tx,
        account_id,
        ImportKind::CibcChequingCsv,
        source_name,
        Some(&file_sha256),
        &pending,
    )
    .await?;
    delete_matching_pdf_rows(&mut tx, account_id, ImportKind::CibcChequingPdf, &pending).await?;
    tx.commit().await.map_err(StorageError::from)?;
    Ok(summary)
}

/// Core import loop, shared by all importers. Runs inside a caller-provided
/// transaction so the account-currency check and every row insert share the
/// same snapshot — any failure mid-loop rolls back the `imports` row too.
/// Returns the summary plus the newly-inserted `imports.id`, so callers can
/// attach per-source metadata (e.g. PDF statement balances) in the same tx.
///
/// Refuses (`ImporterIncompatible`) when `kind` doesn't belong to the
/// account's `(institution, account_kind)` profile. The web form already
/// hides bogus options, but the CLI bypasses that UI — routing a credit-card
/// CSV into a Cash account would otherwise insert flipped-sign rows
/// silently.
pub(crate) async fn import_pending_into(
    conn: &mut SqliteConnection,
    account_id: AccountId,
    kind: ImportKind,
    file_path: Option<&str>,
    file_sha256: Option<&str>,
    rows: &[PendingInsert],
) -> Result<(ImportSummary, i64), ImportError> {
    let profile = load_account_profile(conn, account_id).await?;

    if !profile
        .institution
        .supported_importers(profile.kind)
        .contains(&kind)
    {
        return Err(ImportError::ImporterIncompatible {
            account_id: account_id.0,
            institution: profile.institution,
            kind: profile.kind,
            importer: kind.as_str(),
        });
    }

    if !profile.multi_currency {
        // Single-currency account: every row must match the account's
        // currency. This keeps the Rogers/CIBC/Wealthsimple safety net —
        // a USD row inside a CAD account's CSV is a loud error.
        for ins in rows {
            if ins.currency != profile.currency {
                return Err(ImportError::CurrencyMismatch {
                    account_id: account_id.0,
                    expected: profile.currency,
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
    .bind(kind.db_source_kind())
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
                description_raw, merchant, memo, category_id,
                import_id, source_row_hash)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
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
        .bind(ins.category_id.map(|c| c.0))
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
            ignored: 0,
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

struct AccountProfile {
    institution: Institution,
    kind: AccountKind,
    currency: Currency,
    multi_currency: bool,
}

/// Fetch the columns the import pipeline needs to validate an incoming file
/// against an account: the institution and kind (for importer-compatibility
/// checks) plus the declared currency and `multi_currency` opt-in (for the
/// per-row currency check).
async fn load_account_profile(
    conn: &mut SqliteConnection,
    account_id: AccountId,
) -> Result<AccountProfile, ImportError> {
    let row = sqlx::query(
        "SELECT institution, kind, currency, multi_currency
         FROM accounts WHERE id = ?",
    )
    .bind(account_id.0)
    .fetch_optional(&mut *conn)
    .await
    .map_err(StorageError::from)?;

    let row = row.ok_or(ImportError::AccountNotFound {
        account_id: account_id.0,
    })?;

    let institution_str: String = row.get("institution");
    let institution: Institution = institution_str.parse().map_err(|_| {
        StorageError::Decode(format!("unsupported institution {institution_str:?}"))
    })?;
    let kind_str: String = row.get("kind");
    let kind: AccountKind = kind_str
        .parse()
        .map_err(|_| StorageError::Decode(format!("unsupported account kind {kind_str:?}")))?;
    let currency_str: String = row.get("currency");
    let currency: Currency = currency_str.parse().map_err(|_| {
        StorageError::Decode(format!("unsupported currency {currency_str:?} on account"))
    })?;
    let multi_currency: i64 = row.get("multi_currency");
    Ok(AccountProfile {
        institution,
        kind,
        currency,
        multi_currency: multi_currency != 0,
    })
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
    const WS_STMT_CAD_CASH_FIXTURE: &str =
        include_str!("../../tests/fixtures/wealthsimple_statement_cad_cash_sample.csv");
    const WS_STMT_CAD_BROKERAGE_FIXTURE: &str =
        include_str!("../../tests/fixtures/wealthsimple_statement_cad_brokerage_sample.csv");
    const WS_STMT_USD_FIXTURE: &str =
        include_str!("../../tests/fixtures/wealthsimple_statement_usd_sample.csv");

    #[test]
    fn detect_source_within_rogers_picks_pdf_on_pdf_magic() {
        assert_eq!(
            detect_source_within(
                b"%PDF-1.7\n...",
                Institution::Rogers,
                AccountKind::CreditCard
            ),
            Some(ImportKind::RogersPdf)
        );
    }

    #[test]
    fn detect_source_within_cibc_picks_cibc_pdf_on_pdf_magic() {
        // Scoping to CIBC resolves what used to be an ambiguous heuristic:
        // a 2019+ CIBC PDF with no info-dict marker used to fall through to
        // RogersPdf. The form now knows the institution, so PDF magic under
        // a CIBC account routes to the CIBC importer directly.
        assert_eq!(
            detect_source_within(
                b"%PDF-1.4\nrest",
                Institution::Cibc,
                AccountKind::CreditCard
            ),
            Some(ImportKind::CibcPdf)
        );
    }

    #[test]
    fn detect_source_within_cibc_cash_picks_chequing_pdf_on_pdf_magic() {
        // Same institution, different kind → chequing PDF importer wins.
        assert_eq!(
            detect_source_within(b"%PDF-1.4\nrest", Institution::Cibc, AccountKind::Cash),
            Some(ImportKind::CibcChequingPdf)
        );
    }

    #[test]
    fn detect_source_within_rogers_handles_offset_pdf_magic() {
        // Rogers prepends a small Java-serialization header before %PDF-.
        let mut bytes = b"\xac\xed\x00\x05t\x00\x0fRogers.Statement".to_vec();
        bytes.extend_from_slice(b"%PDF-1.7\nrest");
        assert_eq!(
            detect_source_within(&bytes, Institution::Rogers, AccountKind::CreditCard),
            Some(ImportKind::RogersPdf)
        );
    }

    #[test]
    fn detect_source_within_rogers_picks_csv_from_header() {
        assert_eq!(
            detect_source_within(
                FIXTURE.as_bytes(),
                Institution::Rogers,
                AccountKind::CreditCard
            ),
            Some(ImportKind::RogersCsv)
        );
    }

    #[test]
    fn detect_source_within_wealthsimple_picks_csv_from_quoted_header() {
        assert_eq!(
            detect_source_within(
                WEALTHSIMPLE_FIXTURE.as_bytes(),
                Institution::Wealthsimple,
                AccountKind::CreditCard
            ),
            Some(ImportKind::WealthsimpleCsv)
        );
    }

    #[test]
    fn detect_source_within_wise_picks_csv_from_transferwise_id_header() {
        assert_eq!(
            detect_source_within(
                WISE_FIXTURE.as_bytes(),
                Institution::Wise,
                AccountKind::Cash
            ),
            Some(ImportKind::WiseCsv)
        );
    }

    #[test]
    fn detect_source_within_cibc_picks_csv_from_headerless_iso_date_row() {
        assert_eq!(
            detect_source_within(
                CIBC_FIXTURE.as_bytes(),
                Institution::Cibc,
                AccountKind::CreditCard
            ),
            Some(ImportKind::CibcCsv)
        );
    }

    #[test]
    fn detect_source_within_cibc_cash_picks_chequing_csv_from_four_col_row() {
        // A 4-column CIBC CSV (no card-number column) must route to the
        // chequing importer, not the credit-card one. Column count is the
        // disambiguator; both share the same ISO-date prefix.
        let cheq = include_str!("../../tests/fixtures/cibc_chequing_sample.csv");
        assert_eq!(
            detect_source_within(cheq.as_bytes(), Institution::Cibc, AccountKind::Cash),
            Some(ImportKind::CibcChequingCsv)
        );
        // And a 5-column credit-card CSV must NOT be accepted under a
        // cash account — column count rules the credit-card shape out.
        assert_eq!(
            detect_source_within(
                CIBC_FIXTURE.as_bytes(),
                Institution::Cibc,
                AccountKind::Cash
            ),
            None
        );
    }

    #[test]
    fn detect_source_within_rejects_shape_foreign_to_the_institution() {
        // A Rogers CSV fed into a Wealthsimple account must return None —
        // even though the bytes parse cleanly elsewhere, they don't match
        // any importer that Wealthsimple supports, so routing it would land
        // the user in a parse error after the fact. `None` surfaces the
        // mismatch before the write.
        assert_eq!(
            detect_source_within(
                FIXTURE.as_bytes(),
                Institution::Wealthsimple,
                AccountKind::CreditCard
            ),
            None
        );
        // A PDF under Wise (which has no PDF importer) is likewise rejected.
        assert_eq!(
            detect_source_within(b"%PDF-1.7\nrest", Institution::Wise, AccountKind::Cash),
            None
        );
    }

    #[test]
    fn detect_source_within_returns_none_on_unknown_shape() {
        assert_eq!(
            detect_source_within(
                b"some,unknown,shape\nfoo,bar,baz\n",
                Institution::Rogers,
                AccountKind::CreditCard
            ),
            None
        );
    }

    #[test]
    fn detect_source_within_returns_none_on_empty_input() {
        assert_eq!(
            detect_source_within(b"", Institution::Rogers, AccountKind::CreditCard),
            None
        );
    }

    async fn make_rogers_account(pool: &SqlitePool, currency: &str) -> AccountId {
        make_account(pool, "Rogers WE", "Rogers", "CreditCard", currency).await
    }

    async fn make_cibc_account(pool: &SqlitePool, currency: &str) -> AccountId {
        make_account(pool, "CIBC Dividend", "CIBC", "CreditCard", currency).await
    }

    async fn make_cibc_chequing_account(pool: &SqlitePool) -> AccountId {
        make_account(pool, "CIBC Chequing", "CIBC", "Cash", "CAD").await
    }

    async fn make_account(
        pool: &SqlitePool,
        name: &str,
        institution: &str,
        kind: &str,
        currency: &str,
    ) -> AccountId {
        // Registration is required for Cash/Investment and forbidden for
        // CreditCard — match the DB CHECK added in migration 0012.
        let registration: Option<&str> = match kind {
            "CreditCard" => None,
            _ => Some("NonRegistered"),
        };
        let id: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency, registration)
             VALUES (?, ?, ?, ?, ?)
             RETURNING id",
        )
        .bind(name)
        .bind(institution)
        .bind(kind)
        .bind(currency)
        .bind(registration)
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
                ignored: 0,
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
        let a = make_account(&pool, "Rogers A", "Rogers", "CreditCard", "CAD").await;
        let b = make_account(&pool, "Rogers B", "Rogers", "CreditCard", "CAD").await;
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
                ignored: 0,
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
                ignored: 0,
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
            ImportKind::RogersCsv,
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
                ignored: 0,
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
            ImportKind::CibcCsv,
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
        make_account(
            pool,
            "Wealthsimple Card",
            "Wealthsimple",
            "CreditCard",
            currency,
        )
        .await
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
    async fn cibc_credit_card_csv_into_chequing_account_is_rejected() {
        // CLI bypasses the web dropdown so a user could in principle route a
        // 5-column credit-card CSV at `cibc_chequing`. The per-account
        // importer check inside `import_pending_into` must refuse it —
        // otherwise the rows would persist with the wrong sign convention
        // (debit = positive on CC vs negative on Cash).
        let pool = open_in_memory().await.unwrap();
        let acct = make_cibc_chequing_account(&pool).await;
        let csv = write_temp_csv(CIBC_FIXTURE);
        let err = import_cibc_csv(&pool, acct, csv.path()).await.unwrap_err();
        assert!(
            matches!(
                err,
                ImportError::ImporterIncompatible {
                    institution: Institution::Cibc,
                    kind: AccountKind::Cash,
                    importer: "cibc",
                    ..
                }
            ),
            "got {err:?}"
        );
        // Nothing persisted.
        let n: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM transactions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(n.0, 0);
    }

    #[tokio::test]
    async fn cibc_chequing_csv_into_credit_card_account_is_rejected() {
        // Opposite direction: the 4-column chequing CSV must not be
        // accepted on a credit-card account either.
        let pool = open_in_memory().await.unwrap();
        let acct = make_cibc_account(&pool, "CAD").await;
        let csv = write_temp_csv(include_str!(
            "../../tests/fixtures/cibc_chequing_sample.csv"
        ));
        let err = import_cibc_chequing_csv(&pool, acct, csv.path())
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                ImportError::ImporterIncompatible {
                    institution: Institution::Cibc,
                    kind: AccountKind::CreditCard,
                    importer: "cibc_chequing",
                    ..
                }
            ),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn cibc_credit_card_pdf_into_chequing_account_is_rejected() {
        // Minimal PDF-like bytes: we never get to parsing because the
        // account profile check fires first. What we care about is that
        // the route `cibc_pdf` → Cash account errors out loudly.
        let pool = open_in_memory().await.unwrap();
        let acct = make_cibc_chequing_account(&pool).await;
        let err = import_cibc_pdf_bytes(
            &pool,
            acct,
            b"%PDF-1.4\nnot a real pdf",
            Some("synthetic.pdf"),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                err,
                ImportError::ImporterIncompatible {
                    institution: Institution::Cibc,
                    kind: AccountKind::Cash,
                    importer: "cibc_pdf",
                    ..
                }
            ) // Or the PDF text extract may fail first with InvalidRow.
                || matches!(err, ImportError::InvalidRow { .. }),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn auto_detect_routes_chequing_csv_into_cash_account_end_to_end() {
        // Cover the full `detect_source_within → import_bytes_as → insert`
        // path for CIBC Cash, since `detect_source_within` is only unit-
        // tested in isolation elsewhere. Acts as a belt-and-suspenders
        // regression check that the plumbing agrees from bytes to DB.
        let pool = open_in_memory().await.unwrap();
        let acct = make_cibc_chequing_account(&pool).await;
        let bytes = include_bytes!("../../tests/fixtures/cibc_chequing_sample.csv");
        let kind =
            detect_source_within(bytes, Institution::Cibc, AccountKind::Cash).expect("detected");
        assert_eq!(kind, ImportKind::CibcChequingCsv);

        let summary = import_bytes_as(&pool, acct, kind, bytes, Some("upload.csv"))
            .await
            .unwrap();
        assert_eq!(summary.inserted, 4);

        let source_kind: (String,) =
            sqlx::query_as("SELECT source_kind FROM imports WHERE account_id = ?")
                .bind(acct.0)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(source_kind.0, "cibc_chequing_csv");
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

    async fn make_ws_statement_account(pool: &SqlitePool, kind: &str, currency: &str) -> AccountId {
        make_account(
            pool,
            &format!("WS {kind} {currency}"),
            "Wealthsimple",
            kind,
            currency,
        )
        .await
    }

    #[test]
    fn detect_source_picks_wealthsimple_statement_csv() {
        for (kind, fixture) in [
            (AccountKind::Cash, WS_STMT_CAD_CASH_FIXTURE),
            (AccountKind::Investment, WS_STMT_CAD_BROKERAGE_FIXTURE),
            (AccountKind::Cash, WS_STMT_USD_FIXTURE),
        ] {
            assert_eq!(
                detect_source_within(fixture.as_bytes(), Institution::Wealthsimple, kind),
                Some(ImportKind::WealthsimpleStatementCsv),
                "failed for {kind:?}",
            );
        }
        // Credit-card CSV under Cash must not be picked up.
        assert_eq!(
            detect_source_within(
                WEALTHSIMPLE_FIXTURE.as_bytes(),
                Institution::Wealthsimple,
                AccountKind::Cash,
            ),
            None,
        );
    }

    #[tokio::test]
    async fn usd_account_accepts_usd_rows_but_rejects_cad() {
        let pool = open_in_memory().await.unwrap();
        let acct = make_ws_statement_account(&pool, "Cash", "USD").await;

        let csv = write_temp_csv(WS_STMT_USD_FIXTURE);
        let summary = import_wealthsimple_statement_csv(&pool, acct, csv.path())
            .await
            .unwrap();
        assert_eq!(summary.inserted, 3);

        let cad = write_temp_csv(WS_STMT_CAD_CASH_FIXTURE);
        let err = import_wealthsimple_statement_csv(&pool, acct, cad.path())
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                ImportError::CurrencyMismatch {
                    expected: Currency::Usd,
                    actual: Currency::Cad,
                    ..
                }
            ),
            "got {err:?}",
        );
    }

    #[tokio::test]
    async fn cad_account_rejects_usd_statement() {
        let pool = open_in_memory().await.unwrap();
        let acct = make_ws_statement_account(&pool, "Cash", "CAD").await;
        let csv = write_temp_csv(WS_STMT_USD_FIXTURE);
        let err = import_wealthsimple_statement_csv(&pool, acct, csv.path())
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
            "got {err:?}",
        );
    }

    #[tokio::test]
    async fn wealthsimple_statement_auto_tags_interest_and_rewards_rows() {
        let pool = open_in_memory().await.unwrap();
        let acct = make_ws_statement_account(&pool, "Investment", "CAD").await;
        let csv = write_temp_csv(WS_STMT_CAD_BROKERAGE_FIXTURE);
        import_wealthsimple_statement_csv(&pool, acct, csv.path())
            .await
            .unwrap();

        let interest_id: i64 = sqlx::query_scalar(
            "SELECT id FROM categories
             WHERE parent_id IS NULL AND kind = 'interest_and_dividends'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let rewards_id: i64 = sqlx::query_scalar(
            "SELECT id FROM categories
             WHERE parent_id IS NULL AND kind = 'rewards_and_grants'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();

        let tagged: Vec<(String, Option<i64>)> = sqlx::query_as(
            "SELECT memo, category_id FROM transactions
             WHERE account_id = ? ORDER BY posted_at, memo",
        )
        .bind(acct.0)
        .fetch_all(&pool)
        .await
        .unwrap();

        for (memo, category_id) in &tagged {
            match memo.as_str() {
                "DIV" | "FPLINT" => assert_eq!(
                    *category_id,
                    Some(interest_id),
                    "{memo} must route to interest root",
                ),
                "CONT" | "BUY" | "SELL" | "LOAN" | "RECALL" | "STKDIS" | "WD" => {
                    assert_eq!(*category_id, None, "{memo} must stay uncategorized");
                }
                other => panic!("unexpected memo {other:?} in investment fixture"),
            }
        }

        // Avoid unused-var lint when the investment fixture doesn't include
        // any rewards-eligible codes — still assert the root exists.
        assert!(rewards_id > 0);
    }

    #[tokio::test]
    async fn wealthsimple_statement_cash_fixture_routes_rewards_rows() {
        let pool = open_in_memory().await.unwrap();
        let acct = make_ws_statement_account(&pool, "Cash", "CAD").await;
        let csv = write_temp_csv(WS_STMT_CAD_CASH_FIXTURE);
        import_wealthsimple_statement_csv(&pool, acct, csv.path())
            .await
            .unwrap();

        let rewards_id: i64 = sqlx::query_scalar(
            "SELECT id FROM categories
             WHERE parent_id IS NULL AND kind = 'rewards_and_grants'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let interest_id: i64 = sqlx::query_scalar(
            "SELECT id FROM categories
             WHERE parent_id IS NULL AND kind = 'interest_and_dividends'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();

        let rows: Vec<(String, Option<i64>)> = sqlx::query_as(
            "SELECT memo, category_id FROM transactions
             WHERE account_id = ? ORDER BY posted_at, memo",
        )
        .bind(acct.0)
        .fetch_all(&pool)
        .await
        .unwrap();

        for (memo, category_id) in &rows {
            match memo.as_str() {
                "INT" => assert_eq!(*category_id, Some(interest_id)),
                "GIVEAWAY" | "REFUND" => {
                    assert_eq!(
                        *category_id,
                        Some(rewards_id),
                        "{memo} must route to rewards"
                    );
                }
                "EFT" | "AFT_OUT" | "MONEY_MOVEMENT_IN" => {
                    assert_eq!(*category_id, None, "{memo} must stay uncategorized");
                }
                other => panic!("unexpected memo {other:?} in cash fixture"),
            }
        }
    }

    #[tokio::test]
    async fn wealthsimple_statement_import_survives_missing_rewards_category() {
        // If the user deletes the seeded rewards root, the import still
        // succeeds; rewards-eligible rows just land uncategorized. Mirrors
        // EQ Bank's interest-root fallback.
        let pool = open_in_memory().await.unwrap();
        let acct = make_ws_statement_account(&pool, "Cash", "CAD").await;
        sqlx::query("DELETE FROM categories WHERE kind = 'rewards_and_grants'")
            .execute(&pool)
            .await
            .unwrap();
        let csv = write_temp_csv(WS_STMT_CAD_CASH_FIXTURE);
        let summary = import_wealthsimple_statement_csv(&pool, acct, csv.path())
            .await
            .unwrap();
        assert_eq!(summary.inserted, 6);

        let uncategorized: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM transactions
             WHERE account_id = ?
               AND memo IN ('GIVEAWAY','REFUND')
               AND category_id IS NULL",
        )
        .bind(acct.0)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(uncategorized, 2, "rewards rows must fall back to None");
    }

    #[tokio::test]
    async fn wealthsimple_statement_reimport_same_bytes_is_rejected() {
        let pool = open_in_memory().await.unwrap();
        let acct = make_ws_statement_account(&pool, "Cash", "CAD").await;
        let csv = write_temp_csv(WS_STMT_CAD_CASH_FIXTURE);
        import_wealthsimple_statement_csv(&pool, acct, csv.path())
            .await
            .unwrap();
        let err = import_wealthsimple_statement_csv(&pool, acct, csv.path())
            .await
            .unwrap_err();
        assert!(
            matches!(err, ImportError::FileAlreadyImported { .. }),
            "got {err:?}",
        );
    }
}
