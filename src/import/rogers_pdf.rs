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
use sqlx::sqlite::SqliteConnection;
use sqlx::{Row, SqlitePool};
use time::macros::format_description;
use time::{Date, Month};

use super::{ImportError, ImportSummary, PendingInsert};
use crate::account::AccountId;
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
    let rows = parse_statement_text(&text)?;
    import_parsed_rows(pool, account_id, rows, source_name).await
}

/// Post-parse stage: apply the CSV-overlap filter, persist the kept rows, and
/// roll the pre-filtered count into the user-visible summary.
async fn import_parsed_rows(
    pool: &SqlitePool,
    account_id: AccountId,
    rows: Vec<PdfRow>,
    source_name: Option<&str>,
) -> Result<ImportSummary, ImportError> {
    let mut tx = pool.begin().await.map_err(StorageError::from)?;
    let skip_range = csv_date_range(&mut tx, account_id).await?;

    let (kept, pre_skipped): (Vec<_>, Vec<_>) = rows
        .into_iter()
        .partition(|r| !is_in_range(r.posted_date, skip_range));

    let pending: Vec<_> = kept.iter().map(|r| r.to_pending(account_id)).collect();
    let mut summary =
        super::import_pending_into(&mut tx, account_id, "rogers_pdf", source_name, &pending)
            .await?;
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

/// Find the `%PDF-` magic and slice from there. Returns the original slice
/// if the magic is absent — let `pdf-extract` produce the real error.
fn strip_pdf_prefix(bytes: &[u8]) -> &[u8] {
    match bytes.windows(5).position(|w| w == b"%PDF-") {
        Some(i) => &bytes[i..],
        None => bytes,
    }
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
        let hash = format!("{:x}", h.finalize());

        let posted_at_rfc3339 = format!("{}T00:00:00Z", self.posted_date);
        let memo = format!("card ****{} (pdf)", self.card_last4);

        PendingInsert {
            account_id,
            posted_at_rfc3339,
            amount: self.amount,
            description_raw: self.merchant.clone(),
            merchant: Some(self.merchant.clone()),
            memo,
            source_row_hash: hash,
        }
    }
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
                split_merchant_amount(prefix.rest).ok_or_else(|| ImportError::InvalidRow {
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
            });
        }
    }
    Ok(rows)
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

/// Parsed `MMM D MMM D <rest>` prefix of a transaction row.
struct RowPrefix<'a> {
    trans: (&'a str, u8),
    post: (&'a str, u8),
    rest: &'a str,
}

/// A transaction row starts with `MMM D MMM D …`. Returns `None` if it
/// doesn't match that shape.
fn split_row_prefix(line: &str) -> Option<RowPrefix<'_>> {
    let mut it = line.splitn(5, ' ');
    let m1 = it.next()?;
    let d1 = it.next()?;
    let m2 = it.next()?;
    let d2 = it.next()?;
    let rest = it.next()?;

    if !is_month_abbrev(m1) || !is_month_abbrev(m2) {
        return None;
    }
    let d1: u8 = d1.parse().ok()?;
    let d2: u8 = d2.parse().ok()?;
    Some(RowPrefix {
        trans: (m1, d1),
        post: (m2, d2),
        rest,
    })
}

/// The trailing amount is the last whitespace-separated token; the merchant
/// is everything before it. Returns `None` if the line ends in something
/// that doesn't parse as an amount.
fn split_merchant_amount(rest: &str) -> Option<(&str, &str)> {
    let (merchant, amount) = rest.trim_end().rsplit_once(char::is_whitespace)?;
    if parse_amount_pdf(amount).is_ok() {
        Some((merchant.trim_end(), amount))
    } else {
        None
    }
}

/// Amount tokens in a Rogers PDF are bare decimals (no `$`), may use commas
/// as thousands separators, and may be negative. A decimal point is required
/// — Rogers always prints `100.00`, never `100` — so trailing merchant
/// integers (e.g. store numbers) aren't mistaken for amounts.
fn parse_amount_pdf(s: &str) -> Result<Decimal, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("empty amount".into());
    }
    if !s.contains('.') {
        return Err("amount must contain a decimal point".into());
    }
    let cleaned: String = s.chars().filter(|c| *c != ',').collect();
    cleaned
        .parse::<Decimal>()
        .map_err(|e| format!("not a decimal: {e}"))
}

/// Pick the year for a `MMM D` date so the result falls inside (or just
/// adjacent to) the statement period. Months earlier than the period start
/// use the start year unless the period crosses a year boundary, in which
/// case December rows take the earlier year and January rows the later.
fn resolve_date(month_abbrev: &str, day: u8, period: (Date, Date)) -> Result<Date, String> {
    let month = month_from_abbrev(month_abbrev)
        .ok_or_else(|| format!("unknown month abbrev {month_abbrev:?}"))?;

    // Candidates: year of the period start, year of the period end (may be
    // the same). Pick the one whose resulting date is inside `[start, end]`;
    // fall back to whichever is closest to the period.
    let (start, end) = period;
    let candidates = [start.year(), end.year()];
    let mut best: Option<(Date, i64)> = None;
    for y in candidates {
        if let Ok(d) = Date::from_calendar_date(y, month, day) {
            let dist = if d < start {
                (start - d).whole_days().abs()
            } else if d > end {
                (d - end).whole_days().abs()
            } else {
                0
            };
            best = match best {
                None => Some((d, dist)),
                Some((_, prev)) if dist < prev => Some((d, dist)),
                other => other,
            };
        }
    }
    best.map(|(d, _)| d)
        .ok_or_else(|| format!("no valid date for {month_abbrev} {day} in period {start}..{end}"))
}

fn month_from_abbrev(s: &str) -> Option<Month> {
    Some(match s {
        "Jan" => Month::January,
        "Feb" => Month::February,
        "Mar" => Month::March,
        "Apr" => Month::April,
        "May" => Month::May,
        "Jun" => Month::June,
        "Jul" => Month::July,
        "Aug" => Month::August,
        "Sep" => Month::September,
        "Oct" => Month::October,
        "Nov" => Month::November,
        "Dec" => Month::December,
        _ => return None,
    })
}

fn is_month_abbrev(s: &str) -> bool {
    month_from_abbrev(s).is_some()
}

/// Fetch the `[min, max]` `posted_at` date range of all `rogers_csv`
/// imports for this account. `None` if there are none.
async fn csv_date_range(
    conn: &mut SqliteConnection,
    account_id: AccountId,
) -> Result<Option<(Date, Date)>, ImportError> {
    let row = sqlx::query(
        "SELECT MIN(posted_at) AS min_pa, MAX(posted_at) AS max_pa
         FROM transactions
         WHERE account_id = ?1
           AND import_id IN (SELECT id FROM imports WHERE source_kind = 'rogers_csv')",
    )
    .bind(account_id.0)
    .fetch_one(&mut *conn)
    .await
    .map_err(StorageError::from)?;

    let min_s: Option<String> = row.get("min_pa");
    let max_s: Option<String> = row.get("max_pa");
    match (min_s, max_s) {
        (Some(min_s), Some(max_s)) => {
            let min = parse_date_prefix(&min_s)?;
            let max = parse_date_prefix(&max_s)?;
            Ok(Some((min, max)))
        }
        _ => Ok(None),
    }
}

/// `posted_at` is stored as RFC3339 (`YYYY-MM-DDTHH:MM:SSZ`). Take just the
/// date portion — this module only compares dates.
fn parse_date_prefix(s: &str) -> Result<Date, ImportError> {
    let fmt = format_description!("[year]-[month]-[day]");
    let head = s.get(..10).unwrap_or(s);
    Date::parse(head, fmt).map_err(|e| {
        ImportError::Storage(StorageError::Decode(format!(
            "bad date prefix {head:?}: {e}"
        )))
    })
}

fn is_in_range(d: Date, range: Option<(Date, Date)>) -> bool {
    match range {
        Some((min, max)) => d >= min && d <= max,
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::open_in_memory;
    use time::macros::date;

    // Synthesized text that matches the shape `pdf-extract` emits for a real
    // statement. Two card groups, one crossing the Feb→Mar boundary, one
    // supplementary. Per CLAUDE.md all data is fake.
    const SYNTH_TEXT: &str = "\
Website www.rogersbank.com
Account Number XXXX XXXX XXXX 1111 Account Holder TESTER ONE Page 1 of 2

Statement Period Feb 9, 2026 - Mar 8, 2026

Account Details
Minimum payment $15.00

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
    fn strip_pdf_prefix_handles_java_header_and_clean_pdf() {
        let garbage = b"\xac\xed\x00\x05xx junk";
        let pdf = b"%PDF-1.7\nhello";
        let mut combined = Vec::new();
        combined.extend_from_slice(garbage);
        combined.extend_from_slice(pdf);
        assert_eq!(strip_pdf_prefix(&combined), pdf);
        assert_eq!(strip_pdf_prefix(pdf), pdf);
        // No magic: returned unchanged so pdf-extract can produce the error.
        assert_eq!(strip_pdf_prefix(b"no magic here"), b"no magic here");
    }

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
    fn resolve_date_picks_period_year_for_in_range_month() {
        let period = (date!(2026 - 02 - 09), date!(2026 - 03 - 08));
        assert_eq!(
            resolve_date("Feb", 15, period).unwrap(),
            date!(2026 - 02 - 15)
        );
        assert_eq!(
            resolve_date("Mar", 2, period).unwrap(),
            date!(2026 - 03 - 02)
        );
    }

    #[test]
    fn resolve_date_handles_dec_to_jan_rollover() {
        // Statement period Dec 9, 2024 - Jan 8, 2025. A `Dec` row belongs to
        // 2024, a `Jan` row to 2025.
        let period = (date!(2024 - 12 - 09), date!(2025 - 01 - 08));
        assert_eq!(
            resolve_date("Dec", 20, period).unwrap(),
            date!(2024 - 12 - 20)
        );
        assert_eq!(
            resolve_date("Jan", 3, period).unwrap(),
            date!(2025 - 01 - 03)
        );
    }

    #[test]
    fn parse_amount_pdf_accepts_commas_and_sign() {
        assert_eq!(parse_amount_pdf("14.21").unwrap(), Decimal::new(1421, 2));
        assert_eq!(
            parse_amount_pdf("-1,034.29").unwrap(),
            Decimal::new(-103429, 2)
        );
        assert_eq!(
            parse_amount_pdf("1,701.64").unwrap(),
            Decimal::new(170164, 2)
        );
        assert!(parse_amount_pdf("").is_err());
        assert!(parse_amount_pdf("abc").is_err());
        // Bare integers are rejected so trailing merchant numerics (store
        // ids, phone numbers) can't be stolen as the amount.
        assert!(parse_amount_pdf("123").is_err());
        assert!(parse_amount_pdf("-5").is_err());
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

    #[test]
    fn split_merchant_amount_peels_last_numeric_token() {
        assert_eq!(
            split_merchant_amount("TEST CAFE VANCOUVER BC 14.21"),
            Some(("TEST CAFE VANCOUVER BC", "14.21"))
        );
        assert_eq!(
            split_merchant_amount("AUTO PAYMENT-THANK-YOU -1,000.00"),
            Some(("AUTO PAYMENT-THANK-YOU", "-1,000.00"))
        );
        // Trailing non-numeric fails.
        assert_eq!(split_merchant_amount("FOO BAR"), None);
    }

    // ---- End-to-end dedup against an existing CSV import ------------------

    async fn make_account(pool: &SqlitePool) -> AccountId {
        let id: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('Rogers WE', 'Rogers Bank', 'CreditCard', 'CAD')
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
             VALUES (?, ?, '1.00', 'CAD', 'seed', ?, ?)",
        )
        .bind(account_id.0)
        .bind(format!("{date}T00:00:00Z"))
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
        let range = csv_date_range(&mut tx, acct).await.unwrap();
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
    async fn import_parsed_rows_rolls_pre_filtered_into_summary() {
        // End-to-end on the post-extract path: seed a CSV import that covers
        // one of the five synthetic PDF rows by posted_date, and verify both
        // `total` and `skipped_duplicates` reflect every row in the PDF —
        // not just the ones that reached `import_pending_into`.
        let pool = open_in_memory().await.unwrap();
        let acct = make_account(&pool).await;
        seed_csv_import(&pool, acct, "2026-03-02").await;

        let rows = parse_statement_text(SYNTH_TEXT).unwrap();
        assert_eq!(rows.len(), 5);

        let summary = import_parsed_rows(&pool, acct, rows, Some("synth.pdf"))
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
        let range = csv_date_range(&mut tx, acct).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(range, None);

        let kept: Vec<_> = rows
            .iter()
            .filter(|r| !is_in_range(r.posted_date, range))
            .collect();
        assert_eq!(kept.len(), 5);
    }
}
