//! CIBC credit-card PDF statement importer.
//!
//! Once `pdf-extract` is applied, a CIBC statement looks roughly like:
//!
//! ```text
//! Previous balance $935.81
//! Total balance  = $774.17
//! Transactions from February 20 to March 19, 2026
//! Your payments
//! Trans
//! date Post
//! date Description Amount($)
//! Mar 11 Mar 11 PRE-AUTHORIZED PAYMENT - THANK YOU 935.81
//! Total payments  $935.81
//! Your new charges and credits
//! Card number 4500 XXXX XXXX 3340
//! Feb 18 Feb 20 Ý LOBLAWS CITY MARKET -    VANCOUVER    BC Retail and Grocery 27.00
//! Card number 4500 XXXX XXXX 3549
//! Feb 22 Feb 23 Ý WHOLE FOODS MARKET       VANCOUVER    BC Retail and Grocery 24.21
//! ```
//!
//! Key shape differences vs Rogers PDF:
//!
//! - The **period** line uses full month names (`February`) instead of
//!   abbreviations. Row prefixes still use `MMM` so `resolve_date` from
//!   `pdf_common` applies unchanged once the period is parsed.
//! - Rows are split into two sections: `Your payments` (where amounts are
//!   printed **positive** but represent money leaving the statement) and
//!   `Your new charges and credits` (signs match the
//!   charge-positive/refund-negative convention shared with CSV). The
//!   payments section needs a sign flip at parse time so the stored row
//!   keeps the convention uniform across importers.
//! - The card-group header is `Card number` (lowercase `n`).
//! - Some rows begin with `Ý ` — CIBC's rewards-category marker. Strip it
//!   so it doesn't leak into the merchant string.
//! - Balance labels vary by statement vintage. Older statements use
//!   `New balance $N.NN`, newer ones `Total balance  = $N.NN`. Both are
//!   tried; whichever is found wins.

use std::path::Path;

use rust_decimal::Decimal;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use time::macros::format_description;
use time::Date;

use super::pdf_common::{
    csv_date_range, is_in_range, month_from_full, parse_balance_line, reconcile_statement,
    record_statement_metadata, resolve_date, split_body_amount, split_row_prefix, strip_pdf_prefix,
};
use super::{ImportError, ImportSummary, PendingInsert};
use crate::account::AccountId;
use crate::money::Currency;
use crate::storage::StorageError;

/// Read a CIBC credit-card PDF statement at `path` and insert its rows into
/// `account_id`.
pub async fn import_cibc_pdf(
    pool: &SqlitePool,
    account_id: AccountId,
    path: &Path,
) -> Result<ImportSummary, ImportError> {
    let bytes = std::fs::read(path)?;
    import_cibc_pdf_bytes(pool, account_id, &bytes, Some(&path.display().to_string())).await
}

/// Parse a CIBC PDF from an in-memory byte slice (uploads, tests) and
/// import it.
pub async fn import_cibc_pdf_bytes(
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

    // Mirror `import_rogers_pdf_bytes`: skip PDF rows whose posted_date
    // falls inside the range covered by any prior `cibc_csv` import for
    // this account. Without this, re-importing a PDF on top of existing
    // CSV rows silently doubles the period's transaction sum — which the
    // reconciliation check then rejects as a 2× mismatch.
    let skip_range = csv_date_range(&mut tx, account_id, "cibc_csv").await?;
    let (kept, pre_skipped): (Vec<_>, Vec<_>) = rows
        .into_iter()
        .partition(|r| !is_in_range(r.posted_date, skip_range));

    let pending: Vec<_> = kept.iter().map(|r| r.to_pending(account_id)).collect();
    let (mut summary, import_id) = super::import_pending_into(
        &mut tx,
        account_id,
        super::ImportKind::CibcPdf,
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
    posted_date: Date,
    card_last4: String,
    merchant: String,
    amount: Decimal,
    /// See `rogers_pdf::PdfRow::occurrence`. Same rationale: PDF layouts
    /// omit the reference number, so same-day repeats of an identical
    /// charge would otherwise collide on `source_row_hash`.
    occurrence: u32,
}

impl PdfRow {
    fn to_pending(&self, account_id: AccountId) -> PendingInsert {
        let mut h = Sha256::new();
        h.update(b"cibc_pdf|");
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

#[derive(Debug)]
struct ParsedStatement {
    rows: Vec<PdfRow>,
    period: (Date, Date),
    previous_balance: Option<Decimal>,
    new_balance: Option<Decimal>,
}

fn parse_statement(text: &str) -> Result<ParsedStatement, ImportError> {
    let period = parse_statement_period(text)?;
    let rows = parse_statement_text(text, period)?;
    let previous_balance = parse_balance_line(text, "previous balance")
        .map_err(|reason| ImportError::InvalidRow { row: 0, reason })?;
    // Vintage statements (≤ ~2019) print `New balance $N.NN`; newer ones
    // print `Total balance = $N.NN`. Prefer the newer label first —
    // vintages that carry both, if any, should resolve to the same value.
    let new_balance = match parse_balance_line(text, "total balance")
        .map_err(|reason| ImportError::InvalidRow { row: 0, reason })?
    {
        Some(v) => Some(v),
        None => parse_balance_line(text, "new balance")
            .map_err(|reason| ImportError::InvalidRow { row: 0, reason })?,
    };
    Ok(ParsedStatement {
        rows,
        period,
        previous_balance,
        new_balance,
    })
}

/// Which transaction section the parser is currently inside.
///
/// `None` means we're between sections (header, summary, legalese) —
/// transaction rows here are ignored because the sign rule isn't defined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    Payments,
    Charges,
}

fn parse_statement_text(text: &str, period: (Date, Date)) -> Result<Vec<PdfRow>, ImportError> {
    let mut rows = Vec::new();
    let mut current_last4: Option<String> = None;
    let mut section: Option<Section> = None;

    let lines: Vec<&str> = text.lines().collect();
    let mut line_idx = 0;
    while line_idx < lines.len() {
        let raw_line = lines[line_idx];
        let line = raw_line.trim();
        if line.is_empty() {
            line_idx += 1;
            continue;
        }

        // Section markers end their respective sections when the next
        // section header or the statement's legalese is reached.
        // "Your payments" opens the payments block; "Your new charges and
        // credits" opens the charges block; "Total payments" closes
        // payments (charges section is ended implicitly when the first
        // post-transactions heading is reached).
        if line == "Your payments" {
            section = Some(Section::Payments);
            line_idx += 1;
            continue;
        }
        if line.starts_with("Your new charges and credits") {
            section = Some(Section::Charges);
            line_idx += 1;
            continue;
        }
        if line.starts_with("Total payments") || line.starts_with("Total for ") {
            // "Total for 4500 XXXX XXXX 3340 $635.63" is a per-card
            // subtotal; "Total payments" closes the payments block.
            // In either case the card group is complete.
            current_last4 = None;
            line_idx += 1;
            continue;
        }

        if let Some(last4) = parse_card_number_line(line) {
            current_last4 = Some(last4);
            line_idx += 1;
            continue;
        }

        let Some(prefix) = split_row_prefix(line) else {
            line_idx += 1;
            continue;
        };
        // CIBC marks eligible transactions with a `Ý ` between the posted
        // date and the description (cash-back multiplier). Strip it from
        // the row body so it doesn't contaminate the merchant string.
        let rest = prefix.rest.strip_prefix("Ý ").unwrap_or(prefix.rest);
        // Last row on a page sometimes trails page-footer barcode markup:
        // `...10.08*0302440102**0302440102*`. The real amount is what
        // comes before the first `*`. Strip the suffix so the amount
        // parser sees a clean tail.
        let rest_owned = strip_trailing_barcode(rest);
        let rest = rest_owned.as_str();
        let Some(section) = section else {
            // Row-shaped line before any section header. CIBC never
            // places transactions outside these sections in practice, so
            // bail rather than guess the sign convention.
            return Err(ImportError::InvalidRow {
                row: line_idx + 1,
                reason: format!(
                    "transaction row {line:?} appears before `Your payments` or `Your new charges and credits`"
                ),
            });
        };

        // Foreign-currency rows are split across two lines:
        //   `Apr 17 Apr 22 HYATT REGENCY SEATTLE    SEATTLE      WA`
        //   `174.24  USD @ 1.373679982** Foreign Currency Transactions 239.35`
        // The first line has no amount; the amount lives at the end of the
        // continuation. Detect this shape by trying to split body/amount on
        // the first line — if that fails, peek ahead for an FX-continuation
        // line and use its trailing amount instead.
        let mut consumed = 1;
        let (body, amount_str_owned): (String, String) = match split_body_amount(rest) {
            Some((body, amt)) => (body.to_string(), amt.to_string()),
            None => {
                // Find the next non-empty line.
                let mut j = line_idx + 1;
                while j < lines.len() && lines[j].trim().is_empty() {
                    j += 1;
                }
                let cont = lines.get(j).map(|s| s.trim()).unwrap_or("");
                if !looks_like_fx_continuation(cont) {
                    return Err(ImportError::InvalidRow {
                        row: line_idx + 1,
                        reason: format!("could not split body/amount in {line:?}"),
                    });
                }
                let cont_clean = strip_trailing_barcode(cont);
                let (_, amt) =
                    split_body_amount(&cont_clean).ok_or_else(|| ImportError::InvalidRow {
                        row: j + 1,
                        reason: format!(
                            "fx continuation line has no trailing CAD amount: {cont:?}"
                        ),
                    })?;
                consumed = (j - line_idx) + 1;
                (rest.to_string(), amt.to_string())
            }
        };
        let merchant = cleanup_merchant(&body);
        let amount_str = amount_str_owned.as_str();

        let (m1, d1) = prefix.trans;
        let (m2, d2) = prefix.post;
        let date = resolve_date(m1, d1, period).map_err(|e| ImportError::InvalidRow {
            row: line_idx + 1,
            reason: format!("bad trans date {m1}/{d1}: {e}"),
        })?;
        let posted_date = resolve_date(m2, d2, period).map_err(|e| ImportError::InvalidRow {
            row: line_idx + 1,
            reason: format!("bad post date {m2}/{d2}: {e}"),
        })?;
        let raw_amount = super::pdf_common::parse_amount_pdf(amount_str).map_err(|e| {
            ImportError::InvalidRow {
                row: line_idx + 1,
                reason: format!("bad amount {amount_str:?}: {e}"),
            }
        })?;

        // Payments in the CIBC PDF are printed positive (the amount you
        // paid toward the balance). Flip sign so the stored row matches
        // the convention: positive = new debt, negative = money back.
        let amount = match section {
            Section::Payments => -raw_amount,
            Section::Charges => raw_amount,
        };

        // Row appears in a payments-only block (e.g. period before any
        // `Card number` subheader). CIBC includes payments under the
        // primary card only, but the section doesn't itself repeat the
        // header — fall back to "unknown" last4.
        let last4 = current_last4.clone().unwrap_or_else(|| "????".to_string());

        rows.push(PdfRow {
            date,
            posted_date,
            card_last4: last4,
            merchant,
            amount,
            occurrence: 0,
        });
        line_idx += consumed;
    }

    assign_occurrences(&mut rows);
    Ok(rows)
}

/// A CIBC foreign-currency continuation line looks like
/// `174.24  USD @ 1.373679982** Foreign Currency Transactions 239.35` — the
/// original-currency amount, the ISO code, `@`, the conversion rate, then
/// the spend-category label and finally the CAD amount. The shape we key
/// off is: a decimal, whitespace, a 3-letter uppercase currency code,
/// whitespace, `@`, whitespace, another decimal. That's specific enough
/// not to collide with ordinary merchant trailers.
fn looks_like_fx_continuation(line: &str) -> bool {
    let mut it = line.split_whitespace();
    let Some(orig) = it.next() else {
        return false;
    };
    if orig.parse::<Decimal>().is_err() {
        return false;
    }
    let Some(ccy) = it.next() else {
        return false;
    };
    if ccy.len() != 3 || !ccy.chars().all(|c| c.is_ascii_uppercase()) {
        return false;
    }
    if it.next() != Some("@") {
        return false;
    }
    let Some(rate) = it.next() else {
        return false;
    };
    // The rate token is often glued to trailing `**` (e.g.
    // `1.373679982**`). Strip them before parsing.
    let rate = rate.trim_end_matches('*');
    rate.parse::<Decimal>().is_ok()
}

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

/// Collapse repeated whitespace inside the merchant/description blob. CIBC
/// pads fields with spaces (`LOBLAWS CITY MARKET -    VANCOUVER    BC
/// Retail and Grocery`) which would otherwise hash unstably if the exact
/// column widths ever changed between statement vintages.
fn cleanup_merchant(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Strip trailing page-footer markup that CIBC embeds on page breaks and
/// that `pdf-extract` attaches to the last row on the page. Two shapes
/// show up across vintages:
///
/// - `*0302440102**0302440102*` (pre-2017) — sequence of `*<alnum>*`
///   groups (uppercase letters + digits) with no spaces in between.
/// - `*030296G000*` (2017+) — same shape, letter inside.
/// - `-188-002958` (some 2018 FX continuations) — one or more `-<digits>`
///   groups glued to the end of the line with no separator.
///
/// Returns the input with the trailing markup (and any immediately
/// preceding spaces) removed.
fn strip_trailing_barcode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut end = bytes.len();
    // First peel off `*<alnum>*` barcode groups.
    loop {
        if end == 0 || bytes[end - 1] != b'*' {
            break;
        }
        let mut i = end - 1;
        while i > 0 && (bytes[i - 1].is_ascii_digit() || bytes[i - 1].is_ascii_uppercase()) {
            i -= 1;
        }
        if i == end - 1 || i == 0 || bytes[i - 1] != b'*' {
            // Either nothing between the asterisks, or no opening `*`
            // — not a barcode group.
            break;
        }
        end = i - 1;
    }
    // Then peel off `-<digits>` reference groups (2018 FX shape). Must
    // follow a digit so we don't swallow a negative amount (`-239.35`).
    loop {
        let mut i = end;
        while i > 0 && bytes[i - 1].is_ascii_digit() {
            i -= 1;
        }
        if i == end || i == 0 || bytes[i - 1] != b'-' {
            break;
        }
        // Require the char before the `-` to be a digit, else we'd strip
        // a signed amount like `TEST MERCHANT -24.45`.
        if i < 2 || !bytes[i - 2].is_ascii_digit() {
            break;
        }
        end = i - 1;
    }
    s[..end].trim_end().to_string()
}

/// Parse `Transactions from <Month D[, YYYY]> to <Month D, YYYY>` and
/// return the date pair. The start month may omit the year when both
/// endpoints share one (the common case).
///
/// No-activity statements (no transactions, no payments) omit the
/// `Transactions from` line entirely and instead print only the page-1
/// summary shape: `<Month> statement period\n<Month D> to <Month D>, <Year>`.
/// Fall back to that if the primary label is missing — the period line is
/// still present, just under a different heading.
fn parse_statement_period(text: &str) -> Result<(Date, Date), ImportError> {
    let invalid = |reason: String| ImportError::InvalidRow { row: 0, reason };

    let line = if let Some(idx) = text.find("Transactions from ") {
        let tail = &text[idx + "Transactions from ".len()..];
        tail.lines().next().unwrap_or("").trim().to_string()
    } else if let Some(idx) = text.find(" statement period") {
        // The period line is the next non-empty line after the heading.
        let after_heading = text[idx..].lines().nth(1).unwrap_or("").trim();
        after_heading.to_string()
    } else {
        return Err(invalid(
            "missing `Transactions from` / `statement period` line in PDF text".into(),
        ));
    };
    let (start_s, end_s) = line
        .split_once(" to ")
        .ok_or_else(|| invalid(format!("cannot split period line {line:?} on ` to `")))?;

    // The end is always `Month D, YYYY`. The start may or may not carry
    // a year of its own — when it doesn't, it shares the end's year.
    let end = parse_full_date(end_s.trim())
        .map_err(|e| invalid(format!("bad period end {end_s:?}: {e}")))?;
    let start = if start_s.contains(',') {
        parse_full_date(start_s.trim())
            .map_err(|e| invalid(format!("bad period start {start_s:?}: {e}")))?
    } else {
        parse_partial_date(start_s.trim(), end.year())
            .map_err(|e| invalid(format!("bad period start {start_s:?}: {e}")))?
    };
    // Straddle a year boundary: if start > end, the start belongs to the
    // previous calendar year (e.g. `December 20 to January 19, 2025`).
    let start = if start > end {
        parse_partial_date(start_s.trim(), end.year() - 1)
            .map_err(|e| invalid(format!("bad period start {start_s:?}: {e}")))?
    } else {
        start
    };
    Ok((start, end))
}

fn parse_full_date(s: &str) -> Result<Date, String> {
    // Examples: "February 20, 2026", "May 20, 2016"
    let fmt = format_description!("[month repr:long] [day padding:none], [year]");
    Date::parse(s, fmt).map_err(|e| format!("parse {s:?}: {e}"))
}

fn parse_partial_date(s: &str, year: i32) -> Result<Date, String> {
    // Example: "February 20"
    let (month_s, day_s) = s
        .split_once(' ')
        .ok_or_else(|| format!("{s:?} missing space between month and day"))?;
    let month = month_from_full(month_s).ok_or_else(|| format!("unknown month {month_s:?}"))?;
    let day: u8 = day_s
        .parse()
        .map_err(|e| format!("bad day {day_s:?}: {e}"))?;
    Date::from_calendar_date(year, month, day).map_err(|e| format!("{s:?} year={year}: {e}"))
}

/// If `line` begins with `Card number` (lowercase `n`) and ends with 4
/// digits, return them. CIBC uses `Card number` — `Card Number` is the
/// Rogers spelling.
fn parse_card_number_line(line: &str) -> Option<String> {
    let rest = line.strip_prefix("Card number")?.trim();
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

    // Synthesized CIBC statement text mirroring the shape `pdf-extract`
    // produces. All data is fake per CLAUDE.md.
    //
    // Amounts (after sign rules):
    //   payments section:  -500.00  (flipped from +500.00)
    //   charges:            +27.00 +19.00 +75.15 -5.73  (card 1111)
    //                       +24.21                      (card 2222)
    // Sum: -500 + 27 + 19 + 75.15 - 5.73 + 24.21 = -360.37
    // Previous $600.00 → New $239.63
    const SYNTH_TEXT: &str = "\
Previous balance $600.00
Total balance  = $239.63
Transactions from February 20 to March 19, 2026
Your payments
Trans
date Post
date Description Amount($)
Mar 11 Mar 11 PRE-AUTHORIZED PAYMENT - THANK YOU 500.00
Total payments  $500.00
Your new charges and credits
Trans
date Post
date Description Spend Categories Amount($)
Card number 4500 XXXX XXXX 1111
Feb 18 Feb 20 Ý TEST GROCER VANCOUVER BC Retail and Grocery 27.00
Feb 19 Feb 23 Ý TEST GROCER VANCOUVER BC Retail and Grocery 19.00
Feb 21 Feb 23 Ý TEST TRANSIT SQUAMISH BC Transportation 75.15
Mar 06 Mar 06 TEST PROMO CREDIT Professional and Financial Services -5.73
Total for 4500 XXXX XXXX 1111 $115.42
Card number 4500 XXXX XXXX 2222
Feb 22 Feb 23 Ý TEST OTHER VANCOUVER BC Retail and Grocery 24.21
Total for 4500 XXXX XXXX 2222 $24.21
";

    #[test]
    fn parse_statement_period_reads_from_to_line() {
        let (start, end) = parse_statement_period(SYNTH_TEXT).unwrap();
        assert_eq!(start, date!(2026 - 02 - 20));
        assert_eq!(end, date!(2026 - 03 - 19));
    }

    #[test]
    fn parse_statement_period_falls_back_to_statement_period_heading() {
        // No-activity statements lack `Transactions from`; the period still
        // appears under `<Month> statement period`.
        let text = "\
July statement period
June 22 to July 21, 2019
";
        let (start, end) = parse_statement_period(text).unwrap();
        assert_eq!(start, date!(2019 - 06 - 22));
        assert_eq!(end, date!(2019 - 07 - 21));
    }

    #[test]
    fn parse_statement_period_handles_year_rollover() {
        // December → January without the start carrying a year.
        let text = "Transactions from December 20 to January 19, 2025\n";
        let (start, end) = parse_statement_period(text).unwrap();
        assert_eq!(start, date!(2024 - 12 - 20));
        assert_eq!(end, date!(2025 - 01 - 19));
    }

    #[test]
    fn parse_statement_period_handles_start_with_year() {
        // Vintage layout sometimes spells both endpoints with a year.
        let text = "Transactions from February 20, 2016 to March 19, 2016\n";
        let (start, end) = parse_statement_period(text).unwrap();
        assert_eq!(start, date!(2016 - 02 - 20));
        assert_eq!(end, date!(2016 - 03 - 19));
    }

    #[test]
    fn parses_balances_and_rows_with_sign_rules() {
        let parsed = parse_statement(SYNTH_TEXT).unwrap();
        assert_eq!(parsed.previous_balance, Some(Decimal::new(60000, 2)));
        assert_eq!(parsed.new_balance, Some(Decimal::new(23963, 2)));

        // 1 payment + 5 charges = 6 rows.
        assert_eq!(parsed.rows.len(), 6);

        let payment = &parsed.rows[0];
        assert_eq!(payment.merchant, "PRE-AUTHORIZED PAYMENT - THANK YOU");
        // Sign flipped.
        assert_eq!(payment.amount, Decimal::new(-50000, 2));

        // First charges-section row is on card 1111 with the `Ý` marker.
        let first_charge = &parsed.rows[1];
        assert_eq!(first_charge.card_last4, "1111");
        assert_eq!(first_charge.amount, Decimal::new(2700, 2));
        assert!(
            !first_charge.merchant.starts_with("Ý"),
            "Ý marker must be stripped, got {:?}",
            first_charge.merchant
        );
        // Repeated whitespace collapsed.
        assert!(first_charge.merchant.contains("TEST GROCER"));

        // The negative credit row keeps its sign.
        let credit = parsed
            .rows
            .iter()
            .find(|r| r.merchant.contains("PROMO CREDIT"))
            .unwrap();
        assert_eq!(credit.amount, Decimal::new(-573, 2));

        // Second card subheader switches the last4.
        let other_card = parsed
            .rows
            .iter()
            .find(|r| r.merchant.contains("TEST OTHER"))
            .unwrap();
        assert_eq!(other_card.card_last4, "2222");
    }

    #[test]
    fn prefers_total_balance_over_new_balance() {
        // When both labels appear (won't happen in the wild, but guard
        // against preference inversion), `Total balance` wins.
        let text = "Previous balance $0.00\nNew balance $99.99\nTotal balance  = $123.45\n";
        let parsed = parse_balance_line(text, "total balance").unwrap();
        assert_eq!(parsed, Some(Decimal::new(12345, 2)));
    }

    #[test]
    fn accepts_new_balance_when_total_balance_missing() {
        // Older statements only have `New balance $...`. Wire up through
        // parse_statement to exercise the fallback path.
        let text = "\
Previous balance $1,000.00
New balance $800.00
Transactions from May 20, 2016 to June 19, 2016
";
        let parsed = parse_statement(text).unwrap();
        assert_eq!(parsed.previous_balance, Some(Decimal::new(100000, 2)));
        assert_eq!(parsed.new_balance, Some(Decimal::new(80000, 2)));
    }

    #[test]
    fn accepts_cr_suffix_for_credit_balances() {
        // Some accounts end up in credit → balances are rendered `$X CR`.
        let text = "\
Previous balance $655.69 CR
New balance $705.99
Transactions from May 20 to June 19, 2018
";
        let parsed = parse_statement(text).unwrap();
        assert_eq!(parsed.previous_balance, Some(Decimal::new(-65569, 2)));
        assert_eq!(parsed.new_balance, Some(Decimal::new(70599, 2)));
    }

    #[test]
    fn strip_trailing_barcode_handles_page_footer_noise() {
        // Real shape from a CIBC PDF: `24.45*0302400010**0302400010*`.
        assert_eq!(
            strip_trailing_barcode("TEST MERCHANT 24.45*0302400010**0302400010*"),
            "TEST MERCHANT 24.45"
        );
        // Single group variant.
        assert_eq!(
            strip_trailing_barcode("TEST MERCHANT 13.65*0302080200*"),
            "TEST MERCHANT 13.65"
        );
        // 2017+ CIBC PDFs embed a letter inside the barcode token:
        // `29.09*030296G000**030296G000*`. The inner letter must not
        // defeat the strip.
        assert_eq!(
            strip_trailing_barcode("TEST MERCHANT 29.09*030296G000**030296G000*"),
            "TEST MERCHANT 29.09"
        );
        // 2018 FX-continuation variant trails a `-NNN-NNNNNN` reference
        // glued to the amount — must be peeled back to the CAD amount.
        assert_eq!(
            strip_trailing_barcode(
                "11.00 USD @ 1.351818182** Foreign Currency Transactions 14.87-188-002958"
            ),
            "11.00 USD @ 1.351818182** Foreign Currency Transactions 14.87"
        );
        // Both suffix shapes combined — barcode then reference, any order.
        assert_eq!(
            strip_trailing_barcode("TEST MERCHANT 24.45-188-002958*030296G000*"),
            "TEST MERCHANT 24.45"
        );
        // A negative amount by itself must not be eaten: the `-` sign is
        // not preceded by a digit, so the reference peeler leaves it alone.
        assert_eq!(
            strip_trailing_barcode("TEST MERCHANT -24.45"),
            "TEST MERCHANT -24.45"
        );
        // No barcode → unchanged (aside from trailing whitespace trim).
        assert_eq!(
            strip_trailing_barcode("TEST MERCHANT 24.45"),
            "TEST MERCHANT 24.45"
        );
        // Asterisks inside the merchant shouldn't be mistaken for markup.
        assert_eq!(
            strip_trailing_barcode("PAYPAL *THANK YOU 10.00"),
            "PAYPAL *THANK YOU 10.00"
        );
    }

    #[test]
    fn parses_row_with_trailing_barcode_markup() {
        // Synthesize a row with the trailing `*digits*` markup and verify
        // the amount still parses and the merchant is clean.
        let text = "\
Previous balance $0.00
Total balance  = $10.08
Transactions from April 10 to May 9, 2018
Your payments
Total payments  $0.00
Your new charges and credits
Card number 4500 XXXX XXXX 1111
Apr 10 Apr 11 PAYPAL *SIMPLETAX 4029357733 BC Home and Office Improvement 10.08*0302440102**0302440102*
";
        let parsed = parse_statement(text).unwrap();
        assert_eq!(parsed.rows.len(), 1);
        let r = &parsed.rows[0];
        assert_eq!(r.amount, Decimal::new(1008, 2));
        // The trailing `*0302...*` markup must be gone; asterisks inside
        // the merchant name (`PAYPAL *SIMPLETAX`) are fine.
        assert!(
            !r.merchant.ends_with('*'),
            "merchant should not end in `*`: {:?}",
            r.merchant
        );
        assert!(
            !r.merchant.contains("0302"),
            "barcode digits should be stripped: {:?}",
            r.merchant
        );
    }

    #[test]
    fn parses_foreign_currency_row_with_continuation() {
        // CIBC splits FX transactions across two lines — the merchant line
        // has no amount, and the continuation carries original amount +
        // currency + rate, ending with the CAD amount. Parser must fold
        // them into a single row using the CAD amount at the end.
        let text = "\
Previous balance $0.00
Total balance  = $239.35
Transactions from April 10 to May 9, 2018
Your payments
Total payments  $0.00
Your new charges and credits
Card number 4500 XXXX XXXX 1111
Apr 17 Apr 22 TEST HOTEL SEATTLE WA
174.24  USD @ 1.373679982** Foreign Currency Transactions 239.35
";
        let parsed = parse_statement(text).unwrap();
        assert_eq!(parsed.rows.len(), 1);
        let r = &parsed.rows[0];
        assert_eq!(r.amount, Decimal::new(23935, 2));
        assert!(
            r.merchant.contains("TEST HOTEL"),
            "merchant should come from first line, got {:?}",
            r.merchant
        );
        // The continuation's FX fragment must not leak into the merchant.
        assert!(
            !r.merchant.contains("USD"),
            "FX continuation leaked into merchant: {:?}",
            r.merchant
        );
    }

    #[test]
    fn looks_like_fx_continuation_matches_only_fx_shape() {
        assert!(looks_like_fx_continuation(
            "174.24  USD @ 1.373679982** Foreign Currency Transactions 239.35"
        ));
        assert!(looks_like_fx_continuation(
            "12.00 EUR @ 1.50 Foreign Currency Transactions 18.00"
        ));
        // Ordinary merchant tail — not an FX continuation.
        assert!(!looks_like_fx_continuation(
            "TEST MERCHANT VANCOUVER BC Retail and Grocery 24.21"
        ));
        // Has `@` but no currency code in slot 2.
        assert!(!looks_like_fx_continuation("12.00 some @ thing"));
    }

    #[test]
    fn cleanup_merchant_collapses_padding() {
        assert_eq!(
            cleanup_merchant("LOBLAWS CITY MARKET -    VANCOUVER    BC Retail and Grocery"),
            "LOBLAWS CITY MARKET - VANCOUVER BC Retail and Grocery"
        );
    }

    #[test]
    fn parse_card_number_line_requires_lowercase_number() {
        assert_eq!(
            parse_card_number_line("Card number 4500 XXXX XXXX 3340").as_deref(),
            Some("3340")
        );
        // Rogers' uppercase variant must not match here.
        assert_eq!(
            parse_card_number_line("Card Number XXXX XXXX XXXX 0898"),
            None
        );
    }

    async fn make_account(pool: &SqlitePool) -> AccountId {
        let id: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('CIBC Dividend', 'CIBC', 'CreditCard', 'CAD')
             RETURNING id",
        )
        .fetch_one(pool)
        .await
        .unwrap()
        .get(0);
        AccountId(id)
    }

    #[tokio::test]
    async fn end_to_end_populates_statement_metadata_on_imports_row() {
        let pool = open_in_memory().await.unwrap();
        let acct = make_account(&pool).await;

        let parsed = parse_statement(SYNTH_TEXT).unwrap();
        import_parsed_statement(&pool, acct, parsed, Some("synth.pdf"), "cibc-sha-1")
            .await
            .unwrap();

        let row: (
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = sqlx::query_as(
            "SELECT previous_balance, new_balance, period_start, period_end
             FROM imports WHERE source_kind = 'cibc_pdf'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0.as_deref(), Some("600.00"));
        assert_eq!(row.1.as_deref(), Some("239.63"));
        assert_eq!(row.2.as_deref(), Some("2026-02-20"));
        assert_eq!(row.3.as_deref(), Some("2026-03-19"));
    }

    #[tokio::test]
    async fn statement_reconciles_when_sum_matches() {
        let pool = open_in_memory().await.unwrap();
        let acct = make_account(&pool).await;
        let parsed = parse_statement(SYNTH_TEXT).unwrap();
        let summary = import_parsed_statement(&pool, acct, parsed, Some("synth.pdf"), "cibc-sha-2")
            .await
            .unwrap();
        assert_eq!(summary.inserted, 6);
    }

    #[tokio::test]
    async fn statement_reconciliation_fails_when_sum_mismatches() {
        let pool = open_in_memory().await.unwrap();
        let acct = make_account(&pool).await;
        // Inflate the new balance so prev + sum(rows) != new.
        let bad_text = SYNTH_TEXT.replace("Total balance  = $239.63", "Total balance  = $999.99");
        let parsed = parse_statement(&bad_text).unwrap();
        let err = import_parsed_statement(&pool, acct, parsed, Some("synth.pdf"), "cibc-sha-3")
            .await
            .unwrap_err();
        assert!(
            matches!(err, ImportError::StatementDoesNotReconcile { .. }),
            "got {err:?}"
        );

        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM transactions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count.0, 0, "rows must not persist on mismatch");
    }

    /// Seed a fake `cibc_csv` import covering a single day so the PDF
    /// overlap filter has a date range to check against.
    async fn seed_csv_import_matching(
        pool: &SqlitePool,
        account_id: AccountId,
        date: &str,
        amount: Decimal,
    ) {
        let import_id: i64 = sqlx::query(
            "INSERT INTO imports (source_kind, file_path, row_count, status)
             VALUES ('cibc_csv', 'seed.csv', 1, 'completed') RETURNING id",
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
        // Mirror the Rogers overlap test: a PDF imported on top of an
        // existing CSV must skip rows whose posted_date falls inside the
        // CSV's date range. Without this filter, the period's transaction
        // sum doubles and reconciliation rejects the import. The CSV
        // seed matches the PDF's payment row exactly so the overall
        // in-period sum still reconciles.
        let pool = open_in_memory().await.unwrap();
        let acct = make_account(&pool).await;
        // SYNTH_TEXT's payment row is Mar 11 / -500.00. Seed a matching
        // CSV row on the same day and amount so (a) the PDF's Mar 11
        // payment falls in the CSV range and gets pre-filtered, and
        // (b) the overall in-period sum still reconciles (the CSV seed
        // replaces the payment the PDF would otherwise have contributed).
        seed_csv_import_matching(&pool, acct, "2026-03-11", Decimal::new(-50000, 2)).await;

        let parsed = parse_statement(SYNTH_TEXT).unwrap();
        assert_eq!(parsed.rows.len(), 6);

        let summary =
            import_parsed_statement(&pool, acct, parsed, Some("synth.pdf"), "cibc-sha-ov")
                .await
                .unwrap();

        // The Mar 11 payment row falls inside [2026-03-11, 2026-03-11] and
        // is pre-filtered. The five charges are inserted.
        assert_eq!(summary.total, 6);
        assert_eq!(summary.inserted, 5);
        assert_eq!(summary.skipped_duplicates, 1);

        let persisted: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM transactions
             WHERE account_id = ?
               AND import_id IN (SELECT id FROM imports WHERE source_kind = 'cibc_pdf')",
        )
        .bind(acct.0)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(persisted.0, 5);
    }

    #[tokio::test]
    async fn reimport_same_bytes_rejected_as_already_imported() {
        let pool = open_in_memory().await.unwrap();
        let acct = make_account(&pool).await;
        let parsed = parse_statement(SYNTH_TEXT).unwrap();
        import_parsed_statement(&pool, acct, parsed, Some("synth.pdf"), "dup-sha")
            .await
            .unwrap();

        let parsed_again = parse_statement(SYNTH_TEXT).unwrap();
        let err = import_parsed_statement(&pool, acct, parsed_again, Some("synth.pdf"), "dup-sha")
            .await
            .unwrap_err();
        assert!(
            matches!(err, ImportError::FileAlreadyImported { .. }),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn row_before_any_section_is_rejected() {
        // A `MMM D MMM D …` line outside the Payments or Charges sections
        // has no defined sign rule; parser refuses rather than guess.
        let text = "\
Transactions from February 20 to March 19, 2026
Feb 18 Feb 20 TEST STRAY VANCOUVER BC Retail and Grocery 27.00
";
        let err =
            parse_statement_text(text, (date!(2026 - 02 - 20), date!(2026 - 03 - 19))).unwrap_err();
        match err {
            ImportError::InvalidRow { reason, .. } => {
                assert!(reason.contains("before"), "got {reason}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }
}
