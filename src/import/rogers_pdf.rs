//! Rogers Bank PDF statement importer.
//!
//! Real statements go back further than the CSV export. Their text layout
//! (once `pdf-extract` is applied) looks like:
//!
//! ```text
//! Statement Period Feb 9, 2026 - Mar 8, 2026
//! ...
//! Card Number XXXX XXXX XXXX 0898
//! Feb 9 Feb 10 PAYPAL *SPOTIFY*P3F2DD 35314369001 GBR 14.21
//! Feb 15 Feb 17 COSTCO WHOLESALE W552 VANCOUVER BC 318.91
//! Mar 2 Mar 2 AUTO PAYMENT-THANK-YOU -1,034.29
//! Card Number XXXX XXXX XXXX 2825
//! Feb 10 Feb 11 TELUS PRE-AUTH PAYMENT EDMONTON AB 72.80
//! ```
//!
//! Each row is tagged with the last-4 digits from the nearest preceding
//! `Card Number` group header, since statements can include supplementary
//! cards. The PDF omits the reference number and merchant city that the CSV
//! provides, so CSV and PDF hashes for the same transaction will differ —
//! dedup against an overlapping CSV import is done by date range instead.

use std::path::Path;

use rust_decimal::Decimal;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use time::macros::format_description;
use time::Date;

use super::pdf_common::{
    csv_date_range, is_in_range, parse_amount_pdf, parse_balance_line, reconcile_statement,
    record_statement_metadata, resolve_date, split_body_amount, split_row_prefix, strip_pdf_prefix,
};
use super::{ImportError, ImportSummary, PendingInsert};
use crate::account::AccountId;
use crate::money::Currency;
use crate::storage::StorageError;

/// Read a Rogers Bank PDF statement at `path` and insert its rows into
/// `account_id`. Rows whose `posted_date` overlaps the range of any prior
/// `rogers_csv` import for the same account are skipped — see module docs.
pub async fn import_rogers_pdf(
    pool: &SqlitePool,
    account_id: AccountId,
    path: &Path,
) -> Result<ImportSummary, ImportError> {
    let bytes = std::fs::read(path)?;
    import_rogers_pdf_bytes(pool, account_id, &bytes, Some(&path.display().to_string())).await
}

/// Parse a Rogers PDF from an in-memory byte slice (uploads, tests) and
/// import it.
pub async fn import_rogers_pdf_bytes(
    pool: &SqlitePool,
    account_id: AccountId,
    bytes: &[u8],
    source_name: Option<&str>,
) -> Result<ImportSummary, ImportError> {
    let text = extract_text(bytes)?;
    let parsed = parse_statement(&text)?;
    let file_sha256 = super::file_sha256_hex(bytes);
    import_parsed_statement(pool, account_id, parsed, source_name, &file_sha256).await
}

/// Post-parse stage: apply the CSV-overlap filter, persist the kept rows,
/// record the statement metadata on the `imports` row, reconcile the
/// statement's math against the stored transactions, and roll the
/// pre-filtered count into the user-visible summary.
async fn import_parsed_statement(
    pool: &SqlitePool,
    account_id: AccountId,
    parsed: ParsedStatement,
    source_name: Option<&str>,
    file_sha256: &str,
) -> Result<ImportSummary, ImportError> {
    let ParsedStatement {
        rows,
        period,
        previous_balance,
        new_balance,
    } = parsed;

    let mut tx = pool.begin().await.map_err(StorageError::from)?;
    let skip_range = csv_date_range(&mut tx, account_id, "rogers_csv").await?;

    let (kept, pre_skipped): (Vec<_>, Vec<_>) = rows
        .into_iter()
        .partition(|r| !is_in_range(r.posted_date, skip_range));

    let pending: Vec<_> = kept.iter().map(|r| r.to_pending(account_id)).collect();
    let (mut summary, import_id) = super::import_pending_into(
        &mut tx,
        account_id,
        super::ImportKind::RogersPdf,
        source_name,
        Some(file_sha256),
        &pending,
    )
    .await?;

    // Record statement metadata on the imports row so account_balances can
    // anchor on the oldest statement's Previous Balance.
    record_statement_metadata(&mut tx, import_id, previous_balance, new_balance, period).await?;

    // Sanity check: on a statement where both balances parsed, the math on
    // the PDF itself must close against the transactions we now have for
    // this account in the period window (including anything a prior CSV
    // import contributed — see note on overlap handling below).
    if let (Some(prev), Some(new)) = (previous_balance, new_balance) {
        reconcile_statement(&mut tx, account_id, period, prev, new).await?;
    }

    tx.commit().await.map_err(StorageError::from)?;

    // Roll the pre-filtered rows into the user-visible summary so `total` and
    // `skipped_duplicates` still reflect every row the PDF actually contained.
    summary.total += pre_skipped.len();
    summary.skipped_duplicates += pre_skipped.len();
    Ok(summary)
}

/// Strip the ~27-byte Java serialization header Rogers prepends and run
/// `pdf-extract` on the rest.
fn extract_text(bytes: &[u8]) -> Result<String, ImportError> {
    let stripped = strip_pdf_prefix(bytes);
    pdf_extract::extract_text_from_mem(stripped).map_err(|e| ImportError::InvalidRow {
        row: 0,
        reason: format!("pdf text extraction failed: {e}"),
    })
}

/// One row of a parsed PDF statement. Mirrors `rogers::RogersRow` enough to
/// produce the same `PendingInsert`, but with the fields a PDF omits left
/// empty: `reference = None`, `merchant_city = None`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PdfRow {
    date: Date,
    posted_date: Date,
    card_last4: String,
    merchant: String,
    amount: Decimal,
    /// 0-based index among rows in this statement that share the same
    /// (date, posted_date, card, merchant, amount). Statements legitimately
    /// contain same-day repeat charges (e.g. two pairs of shoes, two transit
    /// top-ups); the PDF drops the reference number that would distinguish
    /// them, so we disambiguate by occurrence order to keep the source-row
    /// hash unique. Re-importing the same PDF stays idempotent because the
    /// ordering is deterministic.
    occurrence: u32,
}

impl PdfRow {
    fn to_pending(&self, account_id: AccountId) -> PendingInsert {
        // PDF-specific hash layout (prefixed `pdf|`) so it can't collide with
        // a CSV hash for the same transaction and so the two formats are
        // free to evolve independently. CSV↔PDF dedup is handled by the
        // date-range filter in `import_rogers_pdf_bytes`, not by hash match.
        let mut h = Sha256::new();
        h.update(b"pdf|");
        h.update(self.date.to_string().as_bytes());
        h.update(b"|");
        h.update(self.posted_date.to_string().as_bytes());
        h.update(b"|");
        h.update(self.card_last4.as_bytes());
        h.update(b"|");
        h.update(self.amount.to_string().as_bytes());
        h.update(b"|");
        h.update(self.merchant.as_bytes());
        h.update(b"|");
        h.update(self.occurrence.to_string().as_bytes());
        let hash = format!("{:x}", h.finalize());

        let posted_at_rfc3339 = format!("{}T00:00:00Z", self.posted_date);
        let memo = format!("card ****{} (pdf)", self.card_last4);

        PendingInsert {
            account_id,
            posted_at_rfc3339,
            amount: self.amount,
            currency: Currency::Cad,
            description_raw: self.merchant.clone(),
            merchant: Some(self.merchant.clone()),
            memo,
            category_id: None,
            source_row_hash: hash,
        }
    }
}

/// One fully parsed statement: rows + period + the Previous/New Balance
/// anchors, when present. Balance fields are optional because older scans
/// may be missing them.
#[derive(Debug)]
struct ParsedStatement {
    rows: Vec<PdfRow>,
    period: (Date, Date),
    previous_balance: Option<Decimal>,
    new_balance: Option<Decimal>,
}

fn parse_statement(text: &str) -> Result<ParsedStatement, ImportError> {
    let period = parse_statement_period(text)?;
    let rows = parse_statement_text(text)?;
    let previous_balance = parse_balance_line(text, "previous balance")
        .map_err(|reason| ImportError::InvalidRow { row: 0, reason })?;
    let new_balance = parse_balance_line(text, "new balance")
        .map_err(|reason| ImportError::InvalidRow { row: 0, reason })?;
    Ok(ParsedStatement {
        rows,
        period,
        previous_balance,
        new_balance,
    })
}

fn parse_statement_text(text: &str) -> Result<Vec<PdfRow>, ImportError> {
    let period = parse_statement_period(text)?;
    let mut rows = Vec::new();
    let mut current_last4: Option<String> = None;

    for (line_idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }

        if let Some(last4) = parse_card_number_line(line) {
            current_last4 = Some(last4);
            continue;
        }

        if let Some(prefix) = split_row_prefix(line) {
            // A row line starts with two `MMM D` dates. If we see one before
            // any `Card Number` group header, the PDF is malformed (or our
            // assumption about layout is wrong): refuse rather than guess.
            let last4 = current_last4
                .as_ref()
                .ok_or_else(|| ImportError::InvalidRow {
                    row: line_idx + 1,
                    reason: format!(
                        "transaction row {line:?} appears before any `Card Number` header"
                    ),
                })?;
            let (merchant, amount) =
                split_body_amount(prefix.rest).ok_or_else(|| ImportError::InvalidRow {
                    row: line_idx + 1,
                    reason: format!("could not split merchant/amount in {line:?}"),
                })?;

            let (m1, d1) = prefix.trans;
            let (m2, d2) = prefix.post;
            let date = resolve_date(m1, d1, period).map_err(|e| ImportError::InvalidRow {
                row: line_idx + 1,
                reason: format!("bad trans date {m1}/{d1}: {e}"),
            })?;
            let posted_date =
                resolve_date(m2, d2, period).map_err(|e| ImportError::InvalidRow {
                    row: line_idx + 1,
                    reason: format!("bad post date {m2}/{d2}: {e}"),
                })?;
            let amount = parse_amount_pdf(amount).map_err(|e| ImportError::InvalidRow {
                row: line_idx + 1,
                reason: format!("bad amount {amount:?}: {e}"),
            })?;

            rows.push(PdfRow {
                date,
                posted_date,
                card_last4: last4.clone(),
                merchant: merchant.to_string(),
                amount,
                occurrence: 0,
            });
        }
    }
    assign_occurrences(&mut rows);
    Ok(rows)
}

/// Stamp each row with its index among otherwise-identical rows in the
/// statement. Two rows share an identity if all of (date, posted_date,
/// card, merchant, amount) match — the same tuple the source-row hash
/// covers. We need this because a Rogers PDF drops the reference number
/// that would normally distinguish same-day repeat charges, and the
/// resulting hash collision would cause `ON CONFLICT DO NOTHING` to
/// silently drop legitimate rows.
fn assign_occurrences(rows: &mut [PdfRow]) {
    use std::collections::HashMap;
    let mut seen: HashMap<(Date, Date, String, String, Decimal), u32> = HashMap::new();
    for r in rows.iter_mut() {
        let key = (
            r.date,
            r.posted_date,
            r.card_last4.clone(),
            r.merchant.clone(),
            r.amount,
        );
        let slot = seen.entry(key).or_insert(0);
        r.occurrence = *slot;
        *slot += 1;
    }
}

/// Locate the `Statement Period <MMM D, YYYY> - <MMM D, YYYY>` header.
fn parse_statement_period(text: &str) -> Result<(Date, Date), ImportError> {
    let invalid = |reason: String| ImportError::InvalidRow { row: 0, reason };

    let idx = text
        .find("Statement Period")
        .ok_or_else(|| invalid("missing `Statement Period` in PDF text".into()))?;
    let tail = &text[idx + "Statement Period".len()..];
    // End at the first newline so we don't swallow the rest of the document.
    let line = tail.lines().next().unwrap_or("").trim();
    let (start_s, end_s) = line
        .split_once(" - ")
        .ok_or_else(|| invalid(format!("cannot split period line {line:?} on ` - `")))?;

    let fmt = format_description!("[month repr:short] [day padding:none], [year]");
    let start = Date::parse(start_s.trim(), fmt)
        .map_err(|e| invalid(format!("bad period start {start_s:?}: {e}")))?;
    let end = Date::parse(end_s.trim(), fmt)
        .map_err(|e| invalid(format!("bad period end {end_s:?}: {e}")))?;
    Ok((start, end))
}

/// If `line` begins with `Card Number` and ends with 4 digits, return them.
fn parse_card_number_line(line: &str) -> Option<String> {
    let rest = line.strip_prefix("Card Number")?.trim();
    let digits: String = rest.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() >= 4 {
        Some(digits[digits.len() - 4..].to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::open_in_memory;
    use sqlx::Row as _;
    use time::macros::date;
    use time::Month;

    // Synthesized text that matches the shape `pdf-extract` emits for a real
    // statement. Two card groups, one crossing the Feb→Mar boundary, one
    // supplementary. Per CLAUDE.md all data is fake.
    // Sum of amounts: 14.21 + 100.00 + (-1000.00) + 50.00 + 2.10 = -833.69,
    // so New Balance - Previous Balance must equal -833.69 for the
    // reconciliation check to pass. Previous $1,000.00 → New $166.31.
    const SYNTH_TEXT: &str = "\
Website www.rogersbank.com
Account Number XXXX XXXX XXXX 1111 Account Holder TESTER ONE Page 1 of 2

Statement Period Feb 9, 2026 - Mar 8, 2026

Account Details
Minimum payment $15.00
Previous balance $1,000.00
New Balance $166.31

Transaction Details

Trans
Date Post
Date Description Amount ($)

Card Number XXXX XXXX XXXX 1111

Feb 9 Feb 10 TEST CAFE VANCOUVER BC 14.21
Feb 15 Feb 17 TEST GROCER VANCOUVER BC 100.00
Mar 2 Mar 2 AUTO PAYMENT-THANK-YOU -1,000.00

Card Number XXXX XXXX XXXX 2222

Feb 10 Feb 11 TEST TELCO EDMONTON AB 50.00
Feb 12 Feb 13 TEST NEWSPAPER NEW YORK NY 2.10
";

    #[test]
    fn parse_statement_period_reads_header_line() {
        let (start, end) = parse_statement_period(SYNTH_TEXT).unwrap();
        assert_eq!(start, date!(2026 - 02 - 09));
        assert_eq!(end, date!(2026 - 03 - 08));
    }

    #[test]
    fn parse_statement_period_missing_is_invalid_row() {
        let err = parse_statement_period("no header here").unwrap_err();
        assert!(matches!(err, ImportError::InvalidRow { .. }));
    }

    #[test]
    fn parse_statement_text_single_card_rows() {
        let rows = parse_statement_text(SYNTH_TEXT).unwrap();
        assert_eq!(rows.len(), 5);

        // First three rows are on the primary card.
        assert_eq!(rows[0].card_last4, "1111");
        assert_eq!(rows[0].date, date!(2026 - 02 - 09));
        assert_eq!(rows[0].posted_date, date!(2026 - 02 - 10));
        assert_eq!(rows[0].merchant, "TEST CAFE VANCOUVER BC");
        assert_eq!(rows[0].amount, Decimal::new(1421, 2));

        assert_eq!(rows[2].merchant, "AUTO PAYMENT-THANK-YOU");
        assert_eq!(rows[2].amount, Decimal::new(-100000, 2));

        // Supplementary card rows.
        assert_eq!(rows[3].card_last4, "2222");
        assert_eq!(rows[4].card_last4, "2222");
    }

    #[test]
    fn same_day_duplicate_rows_get_distinct_hashes() {
        // A Rogers PDF drops the reference number, so two genuine same-day
        // charges at the same merchant for the same amount would otherwise
        // share a source_row_hash and the second would be silently dropped
        // by the ON CONFLICT DO NOTHING guard. The occurrence index keeps
        // them unique.
        let text = "\
Statement Period Feb 9, 2026 - Mar 8, 2026
Card Number XXXX XXXX XXXX 1111
Feb 9 Feb 10 TEST CAFE VANCOUVER BC 14.21
Feb 9 Feb 10 TEST CAFE VANCOUVER BC 14.21
Feb 10 Feb 11 TEST CAFE VANCOUVER BC 14.21
";
        let rows = parse_statement_text(text).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].occurrence, 0);
        assert_eq!(rows[1].occurrence, 1);
        // Different posted_date → separate identity key → back to 0.
        assert_eq!(rows[2].occurrence, 0);

        let acct = AccountId(1);
        let h0 = rows[0].to_pending(acct).source_row_hash;
        let h1 = rows[1].to_pending(acct).source_row_hash;
        let h2 = rows[2].to_pending(acct).source_row_hash;
        assert_ne!(h0, h1, "same-day duplicates must hash differently");
        assert_ne!(h0, h2);
        assert_ne!(h1, h2);
    }

    #[test]
    fn reimporting_same_pdf_is_idempotent_with_occurrence_hashes() {
        // Re-parsing the same text assigns the same occurrence indices in
        // the same order, so the hashes match and the second import skips
        // every row.
        let text = "\
Statement Period Feb 9, 2026 - Mar 8, 2026
Card Number XXXX XXXX XXXX 1111
Feb 9 Feb 10 TEST CAFE VANCOUVER BC 14.21
Feb 9 Feb 10 TEST CAFE VANCOUVER BC 14.21
";
        let a = parse_statement_text(text).unwrap();
        let b = parse_statement_text(text).unwrap();
        let acct = AccountId(1);
        let ha: Vec<_> = a
            .iter()
            .map(|r| r.to_pending(acct).source_row_hash)
            .collect();
        let hb: Vec<_> = b
            .iter()
            .map(|r| r.to_pending(acct).source_row_hash)
            .collect();
        assert_eq!(ha, hb);
    }

    #[test]
    fn parse_statement_text_rejects_row_before_any_card_header() {
        let text = "\
Statement Period Feb 9, 2026 - Mar 8, 2026
Feb 9 Feb 10 TEST CAFE VANCOUVER BC 14.21
";
        let err = parse_statement_text(text).unwrap_err();
        match err {
            ImportError::InvalidRow { reason, .. } => {
                assert!(reason.contains("before any"), "got {reason}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn parse_card_number_line_variants() {
        assert_eq!(
            parse_card_number_line("Card Number XXXX XXXX XXXX 0898").as_deref(),
            Some("0898")
        );
        // Bullet-style mask is also accepted since we filter to digits.
        assert_eq!(
            parse_card_number_line("Card Number •••• •••• •••• 2825").as_deref(),
            Some("2825")
        );
        assert_eq!(parse_card_number_line("Card Number X"), None);
        assert_eq!(
            parse_card_number_line("Account Number XXXX XXXX XXXX 0898"),
            None
        );
    }

    // ---- End-to-end dedup against an existing CSV import ------------------

    async fn make_account(pool: &SqlitePool) -> AccountId {
        let id: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('Rogers WE', 'Rogers', 'CreditCard', 'CAD')
             RETURNING id",
        )
        .fetch_one(pool)
        .await
        .unwrap()
        .get(0);
        AccountId(id)
    }

    /// Seed a fake `rogers_csv` import covering a single day range.
    async fn seed_csv_import(pool: &SqlitePool, account_id: AccountId, date: &str) {
        seed_csv_import_matching(pool, account_id, date, Decimal::new(100, 2)).await;
    }

    /// Seed a fake `rogers_csv` import whose amount the caller controls —
    /// needed when the test mixes CSV + PDF and the reconciliation check
    /// must see the right overall sum.
    async fn seed_csv_import_matching(
        pool: &SqlitePool,
        account_id: AccountId,
        date: &str,
        amount: Decimal,
    ) {
        let import_id: i64 = sqlx::query(
            "INSERT INTO imports (source_kind, file_path, row_count, status)
             VALUES ('rogers_csv', 'seed.csv', 1, 'completed') RETURNING id",
        )
        .fetch_one(pool)
        .await
        .unwrap()
        .get(0);
        sqlx::query(
            "INSERT INTO transactions
               (account_id, posted_at, amount, currency,
                description_raw, import_id, source_row_hash)
             VALUES (?, ?, ?, 'CAD', 'seed', ?, ?)",
        )
        .bind(account_id.0)
        .bind(format!("{date}T00:00:00Z"))
        .bind(amount.to_string())
        .bind(import_id)
        .bind(format!("seed-{date}"))
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn pdf_rows_overlapping_csv_range_are_skipped() {
        let pool = open_in_memory().await.unwrap();
        let acct = make_account(&pool).await;

        // CSV covers a single day in March. All three March-posted rows in
        // the synthetic text fall inside [2026-03-02, 2026-03-02]? No — only
        // the `Mar 2 Mar 2` payment row does. Seed a wider CSV range instead
        // so Feb rows survive but the Mar payment is filtered.
        seed_csv_import(&pool, acct, "2026-03-01").await;
        seed_csv_import(&pool, acct, "2026-03-08").await;

        // Directly parse + import the synthetic text via the same code path
        // the bytes function uses, minus the pdf-extract call.
        let rows = parse_statement_text(SYNTH_TEXT).unwrap();
        let mut tx = pool.begin().await.unwrap();
        let range = csv_date_range(&mut tx, acct, "rogers_csv").await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(range, Some((date!(2026 - 03 - 01), date!(2026 - 03 - 08))));

        let kept: Vec<_> = rows
            .iter()
            .filter(|r| !is_in_range(r.posted_date, range))
            .collect();
        // The `Mar 2 Mar 2 AUTO PAYMENT` row falls inside the seeded CSV
        // range; Feb rows don't.
        assert_eq!(kept.len(), 4);
        assert!(kept
            .iter()
            .all(|r| r.posted_date.month() == Month::February));
    }

    #[tokio::test]
    async fn import_parsed_statement_rolls_pre_filtered_into_summary() {
        // End-to-end on the post-extract path: seed a CSV import that covers
        // one of the five synthetic PDF rows by posted_date, and verify both
        // `total` and `skipped_duplicates` reflect every row in the PDF —
        // not just the ones that reached `import_pending_into`. The CSV seed
        // matches the PDF's March AUTO PAYMENT amount exactly so the overall
        // in-period sum still reconciles (see `seed_csv_import_matching`).
        let pool = open_in_memory().await.unwrap();
        let acct = make_account(&pool).await;
        seed_csv_import_matching(
            &pool,
            acct,
            "2026-03-02",
            Decimal::new(-100000, 2), // mirrors the PDF's AUTO PAYMENT row
        )
        .await;

        let parsed = parse_statement(SYNTH_TEXT).unwrap();
        assert_eq!(parsed.rows.len(), 5);

        let summary =
            import_parsed_statement(&pool, acct, parsed, Some("synth.pdf"), "synth-sha-1")
                .await
                .unwrap();

        // One March row was pre-filtered by the CSV-overlap range; four Feb
        // rows were actually inserted. Both counts must surface.
        assert_eq!(summary.total, 5);
        assert_eq!(summary.inserted, 4);
        assert_eq!(summary.skipped_duplicates, 1);

        let persisted: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM transactions
             WHERE account_id = ?
               AND import_id IN (SELECT id FROM imports WHERE source_kind = 'rogers_pdf')",
        )
        .bind(acct.0)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(persisted.0, 4);
    }

    #[tokio::test]
    async fn pdf_rows_with_no_csv_history_all_go_through() {
        let pool = open_in_memory().await.unwrap();
        let acct = make_account(&pool).await;

        let rows = parse_statement_text(SYNTH_TEXT).unwrap();
        let mut tx = pool.begin().await.unwrap();
        let range = csv_date_range(&mut tx, acct, "rogers_csv").await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(range, None);

        let kept: Vec<_> = rows
            .iter()
            .filter(|r| !is_in_range(r.posted_date, range))
            .collect();
        assert_eq!(kept.len(), 5);
    }

    #[test]
    fn parse_statement_text_extracts_previous_and_new_balance() {
        let parsed = parse_statement(SYNTH_TEXT).unwrap();
        assert_eq!(parsed.previous_balance, Some(Decimal::new(100000, 2)));
        assert_eq!(parsed.new_balance, Some(Decimal::new(16631, 2)));
    }

    #[test]
    fn parse_statement_text_without_balance_lines_returns_none() {
        // SYNTH_TEXT minus the two balance lines still parses rows but the
        // balance fields come back `None`.
        let stripped: String = SYNTH_TEXT
            .lines()
            .filter(|l| {
                let lower = l.to_lowercase();
                !lower.starts_with("previous balance") && !lower.starts_with("new balance")
            })
            .collect::<Vec<_>>()
            .join("\n");
        let parsed = parse_statement(&stripped).unwrap();
        assert_eq!(parsed.rows.len(), 5);
        assert_eq!(parsed.previous_balance, None);
        assert_eq!(parsed.new_balance, None);
    }

    #[test]
    fn parse_statement_surfaces_balance_parse_errors_as_invalid_row() {
        // A summary line is present but the amount is garbage — better to
        // fail the import than silently skip the reconciliation check.
        let text = "\
Statement Period Feb 9, 2026 - Mar 8, 2026
Previous balance $100.00
New Balance $not-a-number
";
        let err = parse_statement(text).unwrap_err();
        match err {
            ImportError::InvalidRow { reason, .. } => {
                assert!(reason.contains("new balance"), "got {reason}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[tokio::test]
    async fn end_to_end_populates_statement_metadata_on_imports_row() {
        // Walk the post-extract path and assert the imports row ends up with
        // all four metadata columns set.
        let pool = open_in_memory().await.unwrap();
        let acct = make_account(&pool).await;

        let parsed = parse_statement(SYNTH_TEXT).unwrap();
        import_parsed_statement(&pool, acct, parsed, Some("synth.pdf"), "synth-sha-2")
            .await
            .unwrap();

        let row: (
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = sqlx::query_as(
            "SELECT previous_balance, new_balance, period_start, period_end
                 FROM imports WHERE source_kind = 'rogers_pdf'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0.as_deref(), Some("1000.00"));
        assert_eq!(row.1.as_deref(), Some("166.31"));
        assert_eq!(row.2.as_deref(), Some("2026-02-09"));
        assert_eq!(row.3.as_deref(), Some("2026-03-08"));
    }

    #[tokio::test]
    async fn statement_reconciliation_passes_when_sum_matches() {
        // SYNTH_TEXT is already engineered so previous + sum(rows) == new.
        let pool = open_in_memory().await.unwrap();
        let acct = make_account(&pool).await;
        let parsed = parse_statement(SYNTH_TEXT).unwrap();
        let summary =
            import_parsed_statement(&pool, acct, parsed, Some("synth.pdf"), "synth-sha-3")
                .await
                .unwrap();
        assert_eq!(summary.inserted, 5);
    }

    #[tokio::test]
    async fn statement_reconciliation_fails_when_sum_mismatches() {
        // Tweak the New Balance so `new - previous` no longer equals the row
        // sum. Import must roll back: no imports row, no transactions.
        let pool = open_in_memory().await.unwrap();
        let acct = make_account(&pool).await;

        let bad_text = SYNTH_TEXT.replace("New Balance $166.31", "New Balance $999.99");
        let parsed = parse_statement(&bad_text).unwrap();
        let err = import_parsed_statement(&pool, acct, parsed, Some("synth.pdf"), "synth-sha-4")
            .await
            .unwrap_err();
        match err {
            ImportError::StatementDoesNotReconcile {
                period_start,
                period_end,
                ..
            } => {
                assert_eq!(period_start, "2026-02-09");
                assert_eq!(period_end, "2026-03-08");
            }
            other => panic!("unexpected: {other:?}"),
        }

        let imports: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM imports")
            .fetch_one(&pool)
            .await
            .unwrap();
        let txns: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM transactions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(imports.0, 0, "imports row must not persist on mismatch");
        assert_eq!(txns.0, 0, "no transactions may persist on mismatch");
    }

    #[tokio::test]
    async fn statement_without_balance_lines_skips_reconciliation() {
        // If either balance is None we have no ground truth to compare
        // against — the import succeeds regardless of row math.
        let pool = open_in_memory().await.unwrap();
        let acct = make_account(&pool).await;

        let stripped: String = SYNTH_TEXT
            .lines()
            .filter(|l| {
                let lower = l.to_lowercase();
                !lower.starts_with("previous balance") && !lower.starts_with("new balance")
            })
            .collect::<Vec<_>>()
            .join("\n");
        let parsed = parse_statement(&stripped).unwrap();
        assert!(parsed.previous_balance.is_none());
        assert!(parsed.new_balance.is_none());

        let summary =
            import_parsed_statement(&pool, acct, parsed, Some("synth.pdf"), "synth-sha-5")
                .await
                .unwrap();
        assert_eq!(summary.inserted, 5);

        let row: (Option<String>, Option<String>) = sqlx::query_as(
            "SELECT previous_balance, new_balance FROM imports WHERE source_kind = 'rogers_pdf'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(row.0.is_none());
        assert!(row.1.is_none());
    }

    #[tokio::test]
    async fn statement_reconciliation_uses_all_account_rows_when_overlapping_csv() {
        // A CSV import covers one of the PDF's rows (the March AUTO PAYMENT).
        // That row is pre-filtered out before insert, but reconciliation must
        // still pass because it sums ALL transactions in the period — including
        // the one the CSV already put in place.
        let pool = open_in_memory().await.unwrap();
        let acct = make_account(&pool).await;
        seed_csv_import_matching(&pool, acct, "2026-03-02", Decimal::new(-100000, 2)).await;

        let parsed = parse_statement(SYNTH_TEXT).unwrap();
        let summary =
            import_parsed_statement(&pool, acct, parsed, Some("synth.pdf"), "synth-sha-6")
                .await
                .unwrap();
        // 4 PDF rows inserted, 1 pre-filtered (already present via CSV).
        assert_eq!(summary.total, 5);
        assert_eq!(summary.inserted, 4);
        assert_eq!(summary.skipped_duplicates, 1);
    }

    #[tokio::test]
    async fn reimport_same_pdf_bytes_returns_file_already_imported() {
        // A PDF upload identical at the byte level to one we already have
        // must be rejected up front — this is what caught the user's dual-
        // import incident in production.
        let pool = open_in_memory().await.unwrap();
        let acct = make_account(&pool).await;

        let parsed = parse_statement(SYNTH_TEXT).unwrap();
        import_parsed_statement(&pool, acct, parsed, Some("synth.pdf"), "same-sha")
            .await
            .unwrap();

        let parsed_again = parse_statement(SYNTH_TEXT).unwrap();
        let err = import_parsed_statement(&pool, acct, parsed_again, Some("synth.pdf"), "same-sha")
            .await
            .unwrap_err();
        assert!(
            matches!(err, ImportError::FileAlreadyImported { .. }),
            "got {err:?}"
        );
    }
}
