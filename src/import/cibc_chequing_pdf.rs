//! CIBC chequing-account PDF statement importer.
//!
//! Once `pdf-extract` is applied, a chequing statement looks roughly like:
//!
//! ```text
//! For Jun 1 to Jun 30, 2016
//! Opening balance on Jun 1, 2016 $3,596.10
//! Closing balance on Jun 30, 2016 = $8,018.42
//! Transaction details
//! Date Description Withdrawals ($) Deposits ($) Balance ($)
//! Jun 1 Opening balance $3,596.10
//! Jun 1 PREAUTHORIZED DEBIT
//! PRE-AUTHORIZED
//! BKLP
//!  1,569.00 2,027.10
//!
//! Jun 7 RETAIL PURCHASE   247001001104
//! TEST GROCER VANCOUVER BC 14.10 2,013.00
//! ...
//! (continued on next page)
//! 10774E PER-2018/09 Page 1 of 2
//! Transaction details (continued)  Date Description Withdrawals ($) Deposits ($) Balance ($)
//! Jun 20 Balance forward $2,427.76
//! ...
//! Closing balance $8,018.42
//! ```
//!
//! Key shape differences vs the credit-card PDF:
//!
//! - Row prefixes carry **one** date (`MMM D`), not two. The cash account
//!   has no "posted" column — the transaction date is the only date.
//! - Descriptions span **multiple lines**: a row opens on a date-prefixed
//!   line and closes on the line whose trailing tokens are the amount and
//!   running balance (`14.10 2,013.00`). Everything in between accumulates
//!   into the description.
//! - Sparse dates: once a date is set, subsequent rows on the same day omit
//!   it. Carry the last-seen date forward until the next explicit `MMM D`.
//! - No sign column — withdrawals and deposits both render as bare
//!   decimals after text extraction. The sign is derived from the delta
//!   between the row's running balance and the previous row's. A mismatch
//!   between `|delta|` and the printed amount rejects the statement.
//! - Balance labels are `Opening balance on <Mmm D, YYYY> $X` and
//!   `Closing balance on <Mmm D, YYYY> = $X`. The credit-card helpers don't
//!   match those shapes, so we roll a narrow custom parser here.

use std::path::Path;

use rust_decimal::Decimal;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use time::Date;

use super::pdf_common::{
    csv_date_range, is_in_range, is_month_abbrev, month_from_abbrev, parse_amount_pdf,
    parse_balance_pdf, reconcile_statement, record_statement_metadata, resolve_date,
    strip_pdf_prefix,
};
use super::{ImportError, ImportSummary, PendingInsert};
use crate::account::AccountId;
use crate::money::Currency;
use crate::storage::StorageError;

/// Read a CIBC chequing PDF statement at `path` and insert its rows.
pub async fn import_cibc_chequing_pdf(
    pool: &SqlitePool,
    account_id: AccountId,
    path: &Path,
) -> Result<ImportSummary, ImportError> {
    let bytes = std::fs::read(path)?;
    import_cibc_chequing_pdf_bytes(pool, account_id, &bytes, Some(&path.display().to_string()))
        .await
}

/// Parse a CIBC chequing PDF from an in-memory byte slice and import it.
pub async fn import_cibc_chequing_pdf_bytes(
    pool: &SqlitePool,
    account_id: AccountId,
    bytes: &[u8],
    source_name: Option<&str>,
) -> Result<ImportSummary, ImportError> {
    let text = extract_text(bytes)?;
    // Older CIBC chequing PDFs (roughly 2011–2013) render the detail table in
    // a way that `pdf-extract` cannot recover the Date and Description
    // columns — only the numeric Withdrawals/Deposits/Balance columns come
    // through. Rather than erroring and halting a batch import, log a
    // warning and return an empty summary so the user can skip these files
    // and move on. They can be re-imported later from a CSV or a newer
    // statement format if one becomes available.
    if detail_table_has_no_transaction_dates(&text) {
        tracing::warn!(
            source = source_name.unwrap_or("<bytes>"),
            "skipping CIBC chequing PDF: text extraction dropped the Date/Description \
             columns (older statement format); no rows imported"
        );
        return Ok(ImportSummary {
            ignored: 1,
            ..ImportSummary::default()
        });
    }
    let parsed = parse_statement(&text)?;
    let file_sha256 = super::file_sha256_hex(bytes);
    import_parsed_statement(pool, account_id, parsed, source_name, &file_sha256).await
}

/// True when the detail table (between the header `Date Description
/// Withdrawals …` line and the terminator `Closing balance $X`) contains no
/// date-prefixed transaction row other than the `Opening balance` /
/// `Balance forward` noise anchors. Signature of the older CIBC layout
/// where `pdf-extract` can't recover the left-hand columns.
fn detail_table_has_no_transaction_dates(text: &str) -> bool {
    let mut in_table = false;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if !in_table {
            if line.contains("Date Description Withdrawals") {
                in_table = true;
            }
            continue;
        }
        if is_closing_balance_terminator(line) {
            break;
        }
        let Some((_, _, rest)) = split_date_prefix(line) else {
            continue;
        };
        if !is_noise_body(rest) {
            return false;
        }
    }
    in_table
}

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

    // Skip PDF rows whose posted_date falls inside the range covered by any
    // prior `cibc_chequing_csv` import for this account. Mirrors the
    // overlap filter in the credit-card PDF importer — without it, a
    // re-imported PDF over existing CSV rows would double the period's
    // sum and fail reconciliation.
    let skip_range = csv_date_range(&mut tx, account_id, "cibc_chequing_csv").await?;
    let (kept, pre_skipped): (Vec<_>, Vec<_>) = rows
        .into_iter()
        .partition(|r| !is_in_range(r.date, skip_range));

    let pending: Vec<_> = kept.iter().map(|r| r.to_pending(account_id)).collect();
    let (mut summary, import_id) = super::import_pending_into(
        &mut tx,
        account_id,
        super::ImportKind::CibcChequingPdf,
        source_name,
        Some(file_sha256),
        &pending,
    )
    .await?;

    record_statement_metadata(&mut tx, import_id, previous_balance, new_balance, period).await?;

    if let (Some(prev), Some(new)) = (previous_balance, new_balance) {
        reconcile_statement(&mut tx, account_id, period, prev, new).await?;
    }

    tx.commit().await.map_err(StorageError::from)?;

    summary.total += pre_skipped.len();
    summary.skipped_duplicates += pre_skipped.len();
    Ok(summary)
}

fn extract_text(bytes: &[u8]) -> Result<String, ImportError> {
    let stripped = strip_pdf_prefix(bytes);
    pdf_extract::extract_text_from_mem(stripped).map_err(|e| ImportError::InvalidRow {
        row: 0,
        reason: format!("pdf text extraction failed: {e}"),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PdfRow {
    date: Date,
    description: String,
    amount: Decimal,
    /// Disambiguates legitimate same-day repeats of an identical amount/
    /// description (e.g. two `INSTANT TELLER WITHDRAWAL` $20 on the same
    /// day). Only folded into the hash when `> 0` so singletons keep a
    /// stable hash across parser iterations.
    occurrence: u32,
}

impl PdfRow {
    fn to_pending(&self, account_id: AccountId) -> PendingInsert {
        let mut h = Sha256::new();
        h.update(b"cibc_chequing_pdf|");
        h.update(self.date.to_string().as_bytes());
        h.update(b"|");
        h.update(self.description.as_bytes());
        h.update(b"|");
        h.update(self.amount.to_string().as_bytes());
        if self.occurrence > 0 {
            h.update(b"|");
            h.update(self.occurrence.to_string().as_bytes());
        }
        let hash = format!("{:x}", h.finalize());

        let posted_at_rfc3339 = format!("{}T00:00:00Z", self.date);

        PendingInsert {
            account_id,
            posted_at_rfc3339,
            amount: self.amount,
            currency: Currency::Cad,
            description_raw: self.description.clone(),
            merchant: None,
            memo: "chequing (pdf)".to_string(),
            category_id: None,
            source_row_hash: hash,
        }
    }
}

#[derive(Debug)]
struct ParsedStatement {
    rows: Vec<PdfRow>,
    period: (Date, Date),
    previous_balance: Option<Decimal>,
    new_balance: Option<Decimal>,
}

fn parse_statement(text: &str) -> Result<ParsedStatement, ImportError> {
    let period = parse_statement_period(text)?;
    let previous_balance = parse_chequing_balance(text, "Opening balance on")
        .map_err(|reason| ImportError::InvalidRow { row: 0, reason })?;
    let new_balance = parse_chequing_balance(text, "Closing balance on")
        .map_err(|reason| ImportError::InvalidRow { row: 0, reason })?;

    // Row parsing derives each row's sign from the running-balance delta,
    // so it needs the opening balance as its starting point.
    let opening = previous_balance.ok_or_else(|| ImportError::InvalidRow {
        row: 0,
        reason: "missing `Opening balance on ...` line".into(),
    })?;
    let rows = parse_statement_text(text, period, opening)?;
    Ok(ParsedStatement {
        rows,
        period,
        previous_balance,
        new_balance,
    })
}

/// Single-date row prefix: `MMM D <rest>`. Returns the month abbrev, day,
/// and the rest of the line on match.
fn split_date_prefix(line: &str) -> Option<(&str, u8, &str)> {
    let mut it = line.splitn(3, ' ');
    let m = it.next()?;
    let d = it.next()?;
    let rest = it.next().unwrap_or("");
    if !is_month_abbrev(m) {
        return None;
    }
    let day: u8 = d.parse().ok()?;
    Some((m, day, rest))
}

/// Split the trailing amount + running balance off the end of a row's
/// closing line. Both must parse via `parse_amount_pdf` (i.e. a decimal
/// point is required). Returns `(body_without_tail, amount, balance)`.
/// `body_without_tail` is empty when the line is just `<amount> <balance>`
/// (the closing line of a multi-line transaction whose description fully
/// lives on the preceding lines).
fn split_trailing_amount_and_balance(line: &str) -> Option<(&str, &str, &str)> {
    let line = line.trim_end();
    let (head, balance) = line.rsplit_once(char::is_whitespace)?;
    if parse_amount_pdf(balance).is_err() {
        return None;
    }
    let head = head.trim_end();
    match head.rsplit_once(char::is_whitespace) {
        Some((body, amount)) if parse_amount_pdf(amount).is_ok() => {
            Some((body.trim_end(), amount, balance))
        }
        // No whitespace left in `head` — the whole head is the amount and
        // the body is empty (e.g. the ` 100.00 900.00` closing line of a
        // multi-line transaction whose description fills prior lines).
        None if parse_amount_pdf(head).is_ok() => Some(("", head, balance)),
        _ => None,
    }
}

/// Anchor lines that appear inside the details table but aren't
/// transactions: opening/closing/balance-forward repeats and page footers.
/// Checked after stripping any leading date prefix.
fn is_noise_body(body: &str) -> bool {
    const NOISE_PREFIXES: &[&str] = &[
        "Opening balance",
        "Closing balance",
        "Balance forward",
        "Transaction details",
        "Date Description",
        "(continued on next page)",
        "Account number",
        "Branch transit number",
        "CIBC Account Statement",
    ];
    let b = body.trim();
    if b.is_empty() {
        return true;
    }
    for p in NOISE_PREFIXES {
        if b.starts_with(p) {
            return true;
        }
    }
    // Page footer `10774E PER-2016/04 Page 1 of 2` — tolerate varying
    // form codes with the `NNNNNE PER-` shape.
    if let Some(rest) = b.find("E PER-") {
        if rest > 0 && b[..rest].bytes().all(|c| c.is_ascii_digit()) {
            return true;
        }
    }
    false
}

fn parse_statement_text(
    text: &str,
    period: (Date, Date),
    opening_balance: Decimal,
) -> Result<Vec<PdfRow>, ImportError> {
    let mut rows: Vec<PdfRow> = Vec::new();
    let mut desc_lines: Vec<String> = Vec::new();
    let mut current_date: Option<Date> = None;
    let mut prev_balance = opening_balance;
    let mut in_table = false;

    for (i, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim();
        let line_num = i + 1;
        if line.is_empty() {
            continue;
        }

        // Enter the transactions region on the first table-header line.
        // This gates out the summary section and the contact-info column,
        // both of which appear before the detail table and contain noise
        // that would otherwise accumulate into desc_lines.
        if !in_table {
            if line.contains("Date Description Withdrawals") {
                in_table = true;
            }
            continue;
        }

        // The bare "Closing balance $X" line (no `on <date>`) marks the
        // end of the detail table. Everything after is legalese.
        if is_closing_balance_terminator(line) {
            break;
        }

        // Detect and consume a leading date prefix.
        let body = if let Some((m, d, rest)) = split_date_prefix(line) {
            let date = resolve_date(m, d, period).map_err(|e| ImportError::InvalidRow {
                row: line_num,
                reason: format!("bad date {m} {d}: {e}"),
            })?;
            current_date = Some(date);
            rest
        } else {
            line
        };

        if is_noise_body(body) {
            // Noise anchors (Opening balance, Balance forward, …) inside
            // the detail table aren't transactions. Drop any accumulated
            // description — if one was mid-flight, a noise line this
            // early means the PDF's shape drifted and the prior row was
            // malformed; better to drop fragments than to emit a garbled
            // row.
            desc_lines.clear();
            continue;
        }

        match split_trailing_amount_and_balance(body) {
            Some((body_head, amount_str, balance_str)) => {
                let date = current_date.ok_or_else(|| ImportError::InvalidRow {
                    row: line_num,
                    reason: format!("transaction row {body:?} before any date prefix"),
                })?;
                let body_head = body_head.trim();
                if !body_head.is_empty() {
                    desc_lines.push(body_head.to_string());
                }
                let description = cleanup_description(&desc_lines);
                desc_lines.clear();

                let raw_amount =
                    parse_amount_pdf(amount_str).map_err(|e| ImportError::InvalidRow {
                        row: line_num,
                        reason: format!("bad amount {amount_str:?}: {e}"),
                    })?;
                let balance =
                    parse_amount_pdf(balance_str).map_err(|e| ImportError::InvalidRow {
                        row: line_num,
                        reason: format!("bad running balance {balance_str:?}: {e}"),
                    })?;

                // Sign derivation: the row's signed amount must equal the
                // change in running balance. This is the core consistency
                // check — if the PDF is malformed or `pdf-extract` drops a
                // column, the mismatch surfaces row-by-row instead of only
                // at the final reconcile step.
                let delta = balance - prev_balance;
                if delta.abs() != raw_amount {
                    return Err(ImportError::InvalidRow {
                        row: line_num,
                        reason: format!(
                            "running-balance delta {delta} does not match amount {raw_amount} \
                             (prev balance {prev_balance}, new balance {balance}, desc {description:?})"
                        ),
                    });
                }
                let amount = if delta.is_sign_negative() {
                    -raw_amount
                } else {
                    raw_amount
                };

                if description.is_empty() {
                    return Err(ImportError::InvalidRow {
                        row: line_num,
                        reason: "transaction has no description".into(),
                    });
                }

                rows.push(PdfRow {
                    date,
                    description,
                    amount,
                    occurrence: 0,
                });
                prev_balance = balance;
            }
            None => {
                // A line that didn't close the transaction is a
                // description continuation. Accumulate and move on.
                desc_lines.push(body.to_string());
            }
        }
    }

    if !desc_lines.is_empty() {
        return Err(ImportError::InvalidRow {
            row: 0,
            reason: format!(
                "unclosed transaction at end of PDF; dangling description {desc_lines:?}"
            ),
        });
    }

    assign_occurrences(&mut rows);
    Ok(rows)
}

/// True when `line` matches the bare `Closing balance $X.XX` terminator that
/// ends the detail table. The summary's `Closing balance on <date> = $X.XX`
/// must NOT match, since it appears before the table starts.
fn is_closing_balance_terminator(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("Closing balance") else {
        return false;
    };
    let rest = rest.trim_start();
    // The summary variant has `on ` after the label.
    !rest.starts_with("on ") && rest.starts_with('$')
}

fn assign_occurrences(rows: &mut [PdfRow]) {
    use std::collections::HashMap;
    let mut seen: HashMap<(Date, String, Decimal), u32> = HashMap::new();
    for r in rows.iter_mut() {
        let key = (r.date, r.description.clone(), r.amount);
        let slot = seen.entry(key).or_insert(0);
        r.occurrence = *slot;
        *slot += 1;
    }
}

/// Join accumulated description fragments into a single string with
/// single-space separators. Collapses any internal runs of whitespace the
/// PDF layout inserted for column padding.
fn cleanup_description(parts: &[String]) -> String {
    parts
        .iter()
        .flat_map(|p| p.split_whitespace())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Parse `For <Mmm D> to <Mmm D, YYYY>` — the period header on page 1 of
/// every chequing statement. The start endpoint never carries its own year;
/// it shares the year from the end endpoint, falling back one year if the
/// resulting start would land after the end (December → January rollover).
fn parse_statement_period(text: &str) -> Result<(Date, Date), ImportError> {
    let invalid = |reason: String| ImportError::InvalidRow { row: 0, reason };

    let period_line = text
        .lines()
        .map(str::trim)
        .find_map(|l| l.strip_prefix("For "))
        .ok_or_else(|| invalid("missing `For Mmm D to Mmm D, YYYY` line in PDF text".into()))?;

    let (start_s, end_s) = period_line.split_once(" to ").ok_or_else(|| {
        invalid(format!(
            "cannot split period line {period_line:?} on ` to `"
        ))
    })?;

    let end = parse_full_chequing_date(end_s.trim())
        .map_err(|e| invalid(format!("bad period end {end_s:?}: {e}")))?;
    let start = parse_partial_chequing_date(start_s.trim(), end.year())
        .map_err(|e| invalid(format!("bad period start {start_s:?}: {e}")))?;
    let start = if start > end {
        parse_partial_chequing_date(start_s.trim(), end.year() - 1)
            .map_err(|e| invalid(format!("bad period start {start_s:?}: {e}")))?
    } else {
        start
    };
    Ok((start, end))
}

/// `Mmm D, YYYY` (CIBC uses 3-letter month abbreviations in chequing
/// statements, unlike the credit-card layout which uses full month names).
fn parse_full_chequing_date(s: &str) -> Result<Date, String> {
    let (date_part, year_part) = s
        .rsplit_once(", ")
        .ok_or_else(|| format!("{s:?} missing `, YYYY` tail"))?;
    let year: i32 = year_part
        .parse()
        .map_err(|e| format!("bad year {year_part:?}: {e}"))?;
    parse_partial_chequing_date(date_part, year)
}

fn parse_partial_chequing_date(s: &str, year: i32) -> Result<Date, String> {
    let (month_s, day_s) = s
        .split_once(' ')
        .ok_or_else(|| format!("{s:?} missing space between month and day"))?;
    let month = month_from_abbrev(month_s).ok_or_else(|| format!("unknown month {month_s:?}"))?;
    let day: u8 = day_s
        .parse()
        .map_err(|e| format!("bad day {day_s:?}: {e}"))?;
    Date::from_calendar_date(year, month, day).map_err(|e| format!("{s:?} year={year}: {e}"))
}

/// Find the summary line whose prefix is `label` and return its value.
///
/// Two layouts exist in the wild:
///
/// - **Post-2014 (inline).** The label and amount sit on one line, e.g.
///   `Opening balance on Jan 1, 2026 $1,000.00` or
///   `Closing balance on Jan 31, 2026 = $812.34`.
/// - **2011–2013 (stacked).** The four summary labels appear first in a
///   column, then the four values in another column below them, preserving
///   their order: `$0.00`, `- 237.29`, `+ 408.20`, `= $170.91`. We fall
///   back to a forward scan: from the label's line, skip past non-value
///   lines (blanks, sibling labels, contact text) until the first line
///   that starts with `$` (for Opening) or `=` (for Closing — its value is
///   the one prefixed with `= $`, the only way to tell Closing's value
///   apart from Opening's).
fn parse_chequing_balance(text: &str, label: &str) -> Result<Option<Decimal>, String> {
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    for (i, line) in lines.iter().enumerate() {
        if !line.starts_with(label) {
            continue;
        }
        // Require a space after the label to differentiate from the
        // detail-table terminator `Closing balance $X` (parse_statement_text
        // handles that one).
        if !line[label.len()..].starts_with(' ') {
            continue;
        }

        // Inline layout: same-line `$` suffix.
        if let Some(dollar_idx) = line.rfind('$') {
            let value = line[dollar_idx..].trim();
            return parse_balance_pdf(value)
                .map(Some)
                .map_err(|e| format!("could not parse {label:?} line {value:?}: {e}"));
        }

        // Stacked layout: scan forward for the first value line matching
        // this label's prefix glyph.
        let want_equals = label.starts_with("Closing");
        for candidate in lines[i + 1..].iter() {
            if candidate.is_empty() {
                continue;
            }
            // Stop if we reach the detail table — the value we're after
            // always precedes it. This guards against pathological PDFs
            // where the value is missing.
            if candidate.contains("Date Description") {
                break;
            }
            let matches = if want_equals {
                candidate.starts_with('=')
            } else {
                candidate.starts_with('$')
            };
            if !matches {
                continue;
            }
            let value = candidate.strip_prefix('=').unwrap_or(candidate).trim();
            return parse_balance_pdf(value)
                .map(Some)
                .map_err(|e| format!("could not parse {label:?} value {value:?}: {e}"));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::open_in_memory;
    use sqlx::Row as _;
    use time::macros::date;

    // Synthesized chequing statement text in the shape `pdf-extract` emits.
    // All data is fake per CLAUDE.md. Amounts and running balances are
    // arranged so each row's delta matches its signed amount.
    //
    // Opening:  $1,000.00
    // Jan  2:  -100.00 (PREAUTHORIZED DEBIT, 3-line desc)  → 900.00
    // Jan 10:  +500.00 (DEPOSIT, 2-line desc)              → 1,400.00
    // Jan 15:   -60.00 (INSTANT TELLER, single-line row)   → 1,340.00
    // Jan 20:  -527.66 (INTERNET TRANSFER, single-line)    → 812.34
    // Closing: $812.34
    const SYNTH_TEXT: &str = "\
CIBC Account Statement

For Jan 1 to Jan 31, 2026

Opening balance on Jan 1, 2026 $1,000.00

Withdrawals - 687.66

Deposits + 500.00

Closing balance on Jan 31, 2026 = $812.34

Transaction details

Date Description Withdrawals ($) Deposits ($) Balance ($)
Jan 1 Opening balance $1,000.00
Jan 2 PREAUTHORIZED DEBIT
TEST VENDOR
ABC123
 100.00 900.00

Jan 10 DEPOSIT
TEST EMPLOYER 500.00 1,400.00

Jan 15 INSTANT TELLER WITHDRAWAL
TESTVILLE               1A2B 60.00 1,340.00

Jan 20 INTERNET TRANSFER 123456789 527.66 812.34
(continued on next page)

10774E PER-2018/09 Page 1 of 2

Transaction details (continued)  Date Description Withdrawals ($) Deposits ($) Balance ($)
Jan 20 Balance forward $812.34
Closing balance $812.34
";

    #[test]
    fn parses_period_from_for_line() {
        let (start, end) = parse_statement_period(SYNTH_TEXT).unwrap();
        assert_eq!(start, date!(2026 - 01 - 01));
        assert_eq!(end, date!(2026 - 01 - 31));
    }

    #[test]
    fn parses_period_handles_year_rollover() {
        let text = "For Dec 20 to Jan 19, 2025\n";
        let (start, end) = parse_statement_period(text).unwrap();
        assert_eq!(start, date!(2024 - 12 - 20));
        assert_eq!(end, date!(2025 - 01 - 19));
    }

    #[test]
    fn parses_opening_and_closing_balances() {
        let parsed = parse_statement(SYNTH_TEXT).unwrap();
        assert_eq!(parsed.previous_balance, Some(Decimal::new(100000, 2)));
        assert_eq!(parsed.new_balance, Some(Decimal::new(81234, 2)));
    }

    #[test]
    fn parses_rows_and_derives_sign_from_balance_delta() {
        let parsed = parse_statement(SYNTH_TEXT).unwrap();
        assert_eq!(parsed.rows.len(), 4);

        // Jan 2 withdrawal: 3-line description collapsed into one.
        let jan2 = &parsed.rows[0];
        assert_eq!(jan2.date, date!(2026 - 01 - 02));
        assert_eq!(jan2.amount, Decimal::new(-10000, 2));
        assert_eq!(jan2.description, "PREAUTHORIZED DEBIT TEST VENDOR ABC123");

        // Jan 10 deposit: positive.
        let jan10 = &parsed.rows[1];
        assert_eq!(jan10.date, date!(2026 - 01 - 10));
        assert_eq!(jan10.amount, Decimal::new(50000, 2));
        assert_eq!(jan10.description, "DEPOSIT TEST EMPLOYER");

        // Jan 15 withdrawal: single-line row with a trailing reference code.
        let jan15 = &parsed.rows[2];
        assert_eq!(jan15.amount, Decimal::new(-6000, 2));
        assert!(jan15.description.contains("TESTVILLE"));

        // Jan 20 single-line row with thousands-separated amount.
        let jan20 = &parsed.rows[3];
        assert_eq!(jan20.amount, Decimal::new(-52766, 2));
        assert_eq!(jan20.description, "INTERNET TRANSFER 123456789");
    }

    #[test]
    fn delta_mismatch_rejects_the_statement() {
        // Tamper the running balance on a row so delta ≠ printed amount.
        // The parser should refuse rather than silently mislabel the sign.
        let bad = SYNTH_TEXT.replace("100.00 900.00", "100.00 950.00");
        let err = parse_statement(&bad).unwrap_err();
        match err {
            ImportError::InvalidRow { reason, .. } => {
                assert!(reason.contains("running-balance delta"), "got {reason}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn sparse_dates_carry_forward_across_same_day_rows() {
        // Two rows on the same day, the second without a date prefix.
        // Both must land on the earlier date.
        let text = "\
For Jan 1 to Jan 31, 2026
Opening balance on Jan 1, 2026 $100.00
Closing balance on Jan 31, 2026 = $70.00
Transaction details
Date Description Withdrawals ($) Deposits ($) Balance ($)
Jan 5 TEST ONE 10.00 90.00
TEST TWO 20.00 70.00
Closing balance $70.00
";
        let parsed = parse_statement(text).unwrap();
        assert_eq!(parsed.rows.len(), 2);
        assert_eq!(parsed.rows[0].date, date!(2026 - 01 - 05));
        assert_eq!(parsed.rows[1].date, date!(2026 - 01 - 05));
        assert_eq!(parsed.rows[1].description, "TEST TWO");
    }

    #[test]
    fn service_charge_pair_nets_to_zero() {
        // SERVICE CHARGE / SERVICE CHARGE DISCOUNT is a real CIBC pair on
        // the last transaction day. Without date prefixes, they still
        // parse correctly via the carried-forward current_date.
        let text = "\
For Jan 1 to Jan 31, 2026
Opening balance on Jan 1, 2026 $100.00
Closing balance on Jan 31, 2026 = $100.00
Transaction details
Date Description Withdrawals ($) Deposits ($) Balance ($)
Jan 31 TEST PAYROLL 0.00 100.00
SERVICE CHARGE 3.90 96.10
SERVICE CHARGE DISCOUNT 3.90 100.00
Closing balance $100.00
";
        // TEST PAYROLL has zero delta — guard against that edge (0.00 is
        // a valid row shape even if it's degenerate).
        let parsed = parse_statement(text).unwrap();
        // 3 rows; first is a no-op, second is -3.90, third is +3.90.
        assert_eq!(parsed.rows.len(), 3);
        assert_eq!(parsed.rows[1].amount, Decimal::new(-390, 2));
        assert_eq!(parsed.rows[2].amount, Decimal::new(390, 2));
    }

    #[test]
    fn repeated_same_day_rows_get_ascending_occurrence() {
        // Two identical ATM withdrawals on the same day: both must be
        // captured and get distinct `source_row_hash` values.
        let text = "\
For Jan 1 to Jan 31, 2026
Opening balance on Jan 1, 2026 $100.00
Closing balance on Jan 31, 2026 = $60.00
Transaction details
Date Description Withdrawals ($) Deposits ($) Balance ($)
Jan 10 INSTANT TELLER WITHDRAWAL 20.00 80.00
INSTANT TELLER WITHDRAWAL 20.00 60.00
Closing balance $60.00
";
        let parsed = parse_statement(text).unwrap();
        assert_eq!(parsed.rows.len(), 2);
        assert_eq!(parsed.rows[0].occurrence, 0);
        assert_eq!(parsed.rows[1].occurrence, 1);
        let h0 = parsed.rows[0].to_pending(AccountId(1)).source_row_hash;
        let h1 = parsed.rows[1].to_pending(AccountId(1)).source_row_hash;
        assert_ne!(h0, h1);
    }

    #[test]
    fn to_pending_hash_is_distinct_from_csv_hash() {
        // The CSV and the PDF importer may target the same account if a
        // user imports both. Their hashes must never collide — the
        // importer prefix takes care of that.
        let row = PdfRow {
            date: date!(2026 - 01 - 02),
            description: "TEST".into(),
            amount: Decimal::new(-10000, 2),
            occurrence: 0,
        };
        let pdf_hash = row.to_pending(AccountId(1)).source_row_hash;

        // Re-derive what the CSV importer would produce for the same key
        // fields. (Prefix `cibc_chequing|` vs `cibc_chequing_pdf|`.)
        let mut sha = Sha256::new();
        sha.update(b"cibc_chequing|2026-01-02|TEST|-100.00");
        let csv_hash = format!("{:x}", sha.finalize());

        assert_ne!(pdf_hash, csv_hash);
    }

    #[test]
    fn singleton_hash_omits_occurrence() {
        // `occurrence == 0` must NOT enter the hash so rows without a
        // same-day duplicate keep a stable hash across importer iterations.
        let row = PdfRow {
            date: date!(2026 - 01 - 02),
            description: "TEST VENDOR".into(),
            amount: Decimal::new(-10000, 2),
            occurrence: 0,
        };
        let got = row.to_pending(AccountId(1)).source_row_hash;
        let mut sha = Sha256::new();
        sha.update(b"cibc_chequing_pdf|2026-01-02|TEST VENDOR|-100.00");
        let expected = format!("{:x}", sha.finalize());
        assert_eq!(got, expected);
    }

    #[test]
    fn split_date_prefix_requires_month_abbrev() {
        assert_eq!(
            split_date_prefix("Jan 5 TEST ONE 10.00 90.00"),
            Some(("Jan", 5, "TEST ONE 10.00 90.00"))
        );
        // Single-token lines (amount + balance only) have no date and
        // must not accidentally parse.
        assert_eq!(split_date_prefix("TEST 1.00 99.00"), None);
        // Numeric second token but invalid month.
        assert_eq!(split_date_prefix("XYZ 5 rest"), None);
    }

    #[test]
    fn split_trailing_amount_and_balance_requires_two_decimals() {
        let out = split_trailing_amount_and_balance("TEST 14.10 2,013.00").unwrap();
        assert_eq!(out, ("TEST", "14.10", "2,013.00"));
        // Only one trailing decimal — not a closing line.
        assert_eq!(split_trailing_amount_and_balance("TEST $1,000.00"), None);
        assert_eq!(split_trailing_amount_and_balance("TEST VENDOR"), None);
        // A whole-line pair with no body.
        let out = split_trailing_amount_and_balance("1,569.00 2,027.10").unwrap();
        assert_eq!(out.1, "1,569.00");
        assert_eq!(out.2, "2,027.10");
    }

    #[test]
    fn detail_table_has_no_transaction_dates_recognizes_old_layout() {
        // Shape `pdf-extract` produces for pre-2014 CIBC PDFs: the Date
        // and Description columns are dropped, leaving only amount/balance
        // pairs between the header and `Closing balance $X`.
        let old_layout = "\
For Sep 1 to Sep 30, 2011
Opening balance on Sep 1, 2011
$0.00
Closing balance on Sep 30, 2011
= $170.91
Transaction details
Date Description Withdrawals ($) Deposits ($) Balance ($)
Sep 1 Opening balance     $0.00
  400.00 400.00
 7.50 392.50
 64.00 328.50
Closing balance $170.91
";
        assert!(detail_table_has_no_transaction_dates(old_layout));

        // New layout: at least one row carries a `Mmm D` prefix, so the
        // detector should return false and the normal parser takes over.
        assert!(!detail_table_has_no_transaction_dates(SYNTH_TEXT));
    }

    #[test]
    fn missing_opening_balance_rejects() {
        let text = "\
For Jan 1 to Jan 31, 2026
Closing balance on Jan 31, 2026 = $0.00
Transaction details
Date Description Withdrawals ($) Deposits ($) Balance ($)
";
        let err = parse_statement(text).unwrap_err();
        match err {
            ImportError::InvalidRow { reason, .. } => {
                assert!(reason.contains("Opening balance"), "got {reason}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    async fn make_account(pool: &SqlitePool) -> AccountId {
        let id: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('CIBC Chequing', 'CIBC', 'Cash', 'CAD')
             RETURNING id",
        )
        .fetch_one(pool)
        .await
        .unwrap()
        .get(0);
        AccountId(id)
    }

    #[tokio::test]
    async fn end_to_end_inserts_rows_and_records_metadata() {
        let pool = open_in_memory().await.unwrap();
        let acct = make_account(&pool).await;
        let parsed = parse_statement(SYNTH_TEXT).unwrap();
        let summary =
            import_parsed_statement(&pool, acct, parsed, Some("synth.pdf"), "cheq-pdf-sha-1")
                .await
                .unwrap();
        assert_eq!(summary.inserted, 4);

        let row: (
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = sqlx::query_as(
            "SELECT previous_balance, new_balance, period_start, period_end
             FROM imports WHERE source_kind = 'cibc_chequing_pdf'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0.as_deref(), Some("1000.00"));
        assert_eq!(row.1.as_deref(), Some("812.34"));
        assert_eq!(row.2.as_deref(), Some("2026-01-01"));
        assert_eq!(row.3.as_deref(), Some("2026-01-31"));
    }

    #[tokio::test]
    async fn statement_reconciles_when_sum_matches() {
        let pool = open_in_memory().await.unwrap();
        let acct = make_account(&pool).await;
        let parsed = parse_statement(SYNTH_TEXT).unwrap();
        // Purely exercises the reconcile_statement call inside
        // import_parsed_statement — any failure throws.
        import_parsed_statement(&pool, acct, parsed, Some("synth.pdf"), "cheq-pdf-sha-2")
            .await
            .unwrap();
    }

    /// Seed a fake `cibc_chequing_csv` import covering one day so the
    /// PDF overlap filter has a range to test against.
    async fn seed_chequing_csv_import(
        pool: &SqlitePool,
        account_id: AccountId,
        date: &str,
        amount: Decimal,
    ) {
        let import_id: i64 = sqlx::query(
            "INSERT INTO imports (source_kind, file_path, row_count, status)
             VALUES ('cibc_chequing_csv', 'seed.csv', 1, 'completed') RETURNING id",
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
        .bind(format!("cheq-csv-seed-{date}"))
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn pdf_rows_overlapping_csv_range_are_skipped() {
        // Seed a CSV row on Jan 10 that duplicates the PDF's deposit —
        // the PDF's Jan 10 row must be pre-filtered so the period still
        // reconciles (the CSV row carries the same -100.00 contribution
        // to the in-period sum).
        let pool = open_in_memory().await.unwrap();
        let acct = make_account(&pool).await;
        seed_chequing_csv_import(&pool, acct, "2026-01-10", Decimal::new(50000, 2)).await;

        let parsed = parse_statement(SYNTH_TEXT).unwrap();
        let summary =
            import_parsed_statement(&pool, acct, parsed, Some("synth.pdf"), "cheq-pdf-sha-ov")
                .await
                .unwrap();

        assert_eq!(summary.total, 4);
        assert_eq!(summary.inserted, 3);
        assert_eq!(summary.skipped_duplicates, 1);

        let persisted: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM transactions
             WHERE account_id = ?
               AND import_id IN (SELECT id FROM imports WHERE source_kind = 'cibc_chequing_pdf')",
        )
        .bind(acct.0)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(persisted.0, 3);
    }

    #[tokio::test]
    async fn reimport_same_bytes_rejected_as_already_imported() {
        let pool = open_in_memory().await.unwrap();
        let acct = make_account(&pool).await;
        let parsed = parse_statement(SYNTH_TEXT).unwrap();
        import_parsed_statement(&pool, acct, parsed, Some("synth.pdf"), "cheq-pdf-dup")
            .await
            .unwrap();

        let parsed_again = parse_statement(SYNTH_TEXT).unwrap();
        let err =
            import_parsed_statement(&pool, acct, parsed_again, Some("synth.pdf"), "cheq-pdf-dup")
                .await
                .unwrap_err();
        assert!(
            matches!(err, ImportError::FileAlreadyImported { .. }),
            "got {err:?}"
        );
    }
}
