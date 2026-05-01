//! Helpers shared by the Rogers and CIBC PDF importers.
//!
//! Both issuers emit bank-statement PDFs that, once run through
//! `pdf-extract`, contain a predictable shape: a `Statement Period` / period
//! header, one or more `Card Number` group headers, then transaction rows
//! that start with two `MMM D` dates. The per-issuer parsers differ in the
//! surrounding structure (section markers, sign conventions, balance line
//! labels) but share the low-level token recognition consolidated here.

use rust_decimal::Decimal;
use sqlx::sqlite::SqliteConnection;
use sqlx::Row;
use time::macros::format_description;
use time::{Date, Month};

use super::ImportError;
use crate::account::AccountId;
use crate::money::Currency;
use crate::storage::StorageError;

/// Find the `%PDF-` magic in `bytes` and return the slice starting there.
/// Rogers prepends a ~27-byte Java-serialization header to some exports; a
/// clean PDF passes through unchanged. Returns the original slice if the
/// magic is absent — let `pdf-extract` surface the real error downstream.
pub(crate) fn strip_pdf_prefix(bytes: &[u8]) -> &[u8] {
    match bytes.windows(5).position(|w| w == b"%PDF-") {
        Some(i) => &bytes[i..],
        None => bytes,
    }
}

/// `MMM D MMM D <rest>` prefix of a transaction row.
pub(crate) struct RowPrefix<'a> {
    pub trans: (&'a str, u8),
    pub post: (&'a str, u8),
    pub rest: &'a str,
}

/// A transaction row starts with `MMM D MMM D …`. Returns `None` if it
/// doesn't match that shape.
pub(crate) fn split_row_prefix(line: &str) -> Option<RowPrefix<'_>> {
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

/// The trailing amount is the last whitespace-separated token; the body
/// (merchant + whatever else the issuer packs in there) is everything
/// before it. Returns `None` if the line ends in something that doesn't
/// parse as an amount.
pub(crate) fn split_body_amount(rest: &str) -> Option<(&str, &str)> {
    let (body, amount) = rest.trim_end().rsplit_once(char::is_whitespace)?;
    if parse_amount_pdf(amount).is_ok() {
        Some((body.trim_end(), amount))
    } else {
        None
    }
}

/// Amount tokens in a bank-statement PDF are bare decimals (no `$`), may
/// use commas as thousands separators, and may be negative. A decimal
/// point is required — issuers always print `100.00`, never `100` — so
/// trailing merchant integers (store numbers, phone numbers) aren't
/// mistaken for amounts.
pub(crate) fn parse_amount_pdf(s: &str) -> Result<Decimal, String> {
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

/// Parse a statement balance amount: may start with `$`, may have commas,
/// may carry a trailing `CR` suffix when the account is in credit (treat
/// as negative). Unlike `parse_amount_pdf`, a balance of `$0.00` is valid
/// and the `$` is mandatory by the label convention.
pub(crate) fn parse_balance_pdf(s: &str) -> Result<Decimal, String> {
    let s = s.trim();
    let (s, credit) = match s.strip_suffix("CR").or_else(|| s.strip_suffix("cr")) {
        Some(head) => (head.trim_end(), true),
        None => (s, false),
    };
    let s = s.strip_prefix('$').unwrap_or(s).trim();
    let cleaned: String = s.chars().filter(|c| *c != ',').collect();
    let value: Decimal = cleaned.parse().map_err(|e| format!("not a decimal: {e}"))?;
    Ok(if credit { -value } else { value })
}

/// Pick the year for a `MMM D` date so the result falls inside (or just
/// adjacent to) the statement period. Months earlier than the period start
/// use the start year unless the period crosses a year boundary, in which
/// case December rows take the earlier year and January rows the later.
pub(crate) fn resolve_date(
    month_abbrev: &str,
    day: u8,
    period: (Date, Date),
) -> Result<Date, String> {
    let month = month_from_abbrev(month_abbrev)
        .ok_or_else(|| format!("unknown month abbrev {month_abbrev:?}"))?;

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

pub(crate) fn month_from_abbrev(s: &str) -> Option<Month> {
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

pub(crate) fn is_month_abbrev(s: &str) -> bool {
    month_from_abbrev(s).is_some()
}

pub(crate) fn month_from_full(s: &str) -> Option<Month> {
    Some(match s {
        "January" => Month::January,
        "February" => Month::February,
        "March" => Month::March,
        "April" => Month::April,
        "May" => Month::May,
        "June" => Month::June,
        "July" => Month::July,
        "August" => Month::August,
        "September" => Month::September,
        "October" => Month::October,
        "November" => Month::November,
        "December" => Month::December,
        _ => return None,
    })
}

/// Write the four statement-metadata columns (`previous_balance`,
/// `new_balance`, `period_start`, `period_end`) onto the `imports` row
/// identified by `import_id`. Balances are `None` when an older statement
/// layout doesn't expose them.
pub(crate) async fn record_statement_metadata(
    conn: &mut SqliteConnection,
    import_id: i64,
    previous_balance: Option<Decimal>,
    new_balance: Option<Decimal>,
    period: (Date, Date),
) -> Result<(), ImportError> {
    let (period_start, period_end) = period;
    sqlx::query(
        "UPDATE imports
         SET previous_balance = ?,
             new_balance      = ?,
             period_start     = ?,
             period_end       = ?
         WHERE id = ?",
    )
    .bind(previous_balance.map(|d| d.to_string()))
    .bind(new_balance.map(|d| d.to_string()))
    .bind(period_start.to_string())
    .bind(period_end.to_string())
    .bind(import_id)
    .execute(&mut *conn)
    .await
    .map_err(StorageError::from)?;
    Ok(())
}

/// Verify `previous + sum(account rows in period) == new`. Sums **all**
/// CAD transactions for the account whose posted date is in `[period_start,
/// period_end]`, regardless of which import inserted them — so a PDF whose
/// period overlaps an existing CSV import still reconciles against the
/// full picture. Sums in Rust to preserve `Decimal` precision rather than
/// letting SQLite coerce `NUMERIC TEXT` to `REAL`.
pub(crate) async fn reconcile_statement(
    conn: &mut SqliteConnection,
    account_id: AccountId,
    period: (Date, Date),
    previous_balance: Decimal,
    new_balance: Decimal,
) -> Result<(), ImportError> {
    let (start, end) = period;
    let rows = sqlx::query(
        "SELECT CAST(amount AS TEXT) AS amount
         FROM transactions
         WHERE account_id = ?1
           AND currency   = ?2
           AND substr(posted_at, 1, 10) >= ?3
           AND substr(posted_at, 1, 10) <= ?4",
    )
    .bind(account_id.0)
    .bind(Currency::Cad.code())
    .bind(start.to_string())
    .bind(end.to_string())
    .fetch_all(&mut *conn)
    .await
    .map_err(StorageError::from)?;

    let mut sum = Decimal::ZERO;
    for r in rows {
        let amount_str: String = r.get("amount");
        let amount: Decimal = amount_str.parse().map_err(|e| {
            ImportError::Storage(StorageError::Decode(format!(
                "bad amount {amount_str:?}: {e}"
            )))
        })?;
        sum += amount;
    }

    let expected_delta = new_balance - previous_balance;
    if sum != expected_delta {
        return Err(ImportError::StatementDoesNotReconcile {
            period_start: start.to_string(),
            period_end: end.to_string(),
            expected_delta: expected_delta.to_string(),
            actual_sum: sum.to_string(),
        });
    }
    Ok(())
}

/// Fetch the `[min, max]` `posted_at` date range of all imports for this
/// account whose `source_kind` matches. `None` if there are none. Used by
/// both PDF importers to decide which rows would be redundant with a prior
/// CSV import for the same account.
pub(crate) async fn csv_date_range(
    conn: &mut SqliteConnection,
    account_id: crate::account::AccountId,
    csv_source_kind: &str,
) -> Result<Option<(Date, Date)>, ImportError> {
    let row = sqlx::query(
        "SELECT MIN(posted_at) AS min_pa, MAX(posted_at) AS max_pa
         FROM transactions
         WHERE account_id = ?1
           AND import_id IN (SELECT id FROM imports WHERE source_kind = ?2)",
    )
    .bind(account_id.0)
    .bind(csv_source_kind)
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
/// date portion — this helper is only used for date comparisons.
fn parse_date_prefix(s: &str) -> Result<Date, ImportError> {
    let fmt = format_description!("[year]-[month]-[day]");
    let head = s.get(..10).unwrap_or(s);
    Date::parse(head, fmt).map_err(|e| {
        ImportError::Storage(StorageError::Decode(format!(
            "bad date prefix {head:?}: {e}"
        )))
    })
}

pub(crate) fn is_in_range(d: Date, range: Option<(Date, Date)>) -> bool {
    match range {
        Some((min, max)) => d >= min && d <= max,
        None => false,
    }
}

/// Scan `text` for a line beginning with `label` (case-insensitive) and
/// parse the trailing amount. Only matches when the label is followed by
/// whitespace and `$` on the same line, so narrative mentions
/// (e.g. "New balance shown on this statement") don't trip it.
///
/// Returns `Ok(None)` when no matching summary line exists. Returns `Err`
/// when the summary line *is* present but the value doesn't parse —
/// swallowing that would silently disable reconciliation.
pub(crate) fn parse_balance_line(text: &str, label: &str) -> Result<Option<Decimal>, String> {
    let label_lower = label.to_lowercase();
    for line in text.lines() {
        let trimmed = line.trim();
        let trimmed_lower = trimmed.to_lowercase();
        let Some(rest) = trimmed_lower.strip_prefix(&label_lower) else {
            continue;
        };
        let rest = rest.trim_start();
        // Some CIBC layouts print `Total balance  = $638.90` — skip the
        // `=` after the label so the same helper handles both shapes.
        let rest = rest.strip_prefix('=').map(str::trim_start).unwrap_or(rest);
        if !rest.starts_with('$') {
            continue;
        }
        let value = trimmed[trimmed.len() - rest.len()..].trim();
        return parse_balance_pdf(value)
            .map(Some)
            .map_err(|e| format!("could not parse {label:?} line {value:?}: {e}"));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_pdf_prefix_handles_java_header_and_clean_pdf() {
        let garbage = b"\xac\xed\x00\x05xx junk";
        let pdf = b"%PDF-1.7\nhello";
        let mut combined = Vec::new();
        combined.extend_from_slice(garbage);
        combined.extend_from_slice(pdf);
        assert_eq!(strip_pdf_prefix(&combined), pdf);
        assert_eq!(strip_pdf_prefix(pdf), pdf);
        assert_eq!(strip_pdf_prefix(b"no magic here"), b"no magic here");
    }

    #[test]
    fn parse_amount_pdf_accepts_commas_and_sign() {
        assert_eq!(parse_amount_pdf("14.21").unwrap(), Decimal::new(1421, 2));
        assert_eq!(
            parse_amount_pdf("-1,034.29").unwrap(),
            Decimal::new(-103429, 2)
        );
        assert!(parse_amount_pdf("").is_err());
        assert!(parse_amount_pdf("abc").is_err());
        assert!(parse_amount_pdf("123").is_err());
    }

    #[test]
    fn parse_balance_pdf_handles_dollar_commas_and_cr() {
        assert_eq!(
            parse_balance_pdf("$1,234.56").unwrap(),
            Decimal::new(123456, 2)
        );
        assert_eq!(parse_balance_pdf("$0.00").unwrap(), Decimal::ZERO);
        assert_eq!(
            parse_balance_pdf("$12.34 CR").unwrap(),
            Decimal::new(-1234, 2)
        );
        assert!(parse_balance_pdf("").is_err());
    }

    #[test]
    fn parse_balance_line_accepts_plain_and_equals_forms() {
        // Rogers / CIBC newer layout: `Previous balance $N.NN`
        assert_eq!(
            parse_balance_line("Previous balance $123.45\n", "previous balance").unwrap(),
            Some(Decimal::new(12345, 2))
        );
        // CIBC older layout: `Total balance  = $638.90`
        assert_eq!(
            parse_balance_line("Total balance  = $638.90\n", "total balance").unwrap(),
            Some(Decimal::new(63890, 2))
        );
        // Narrative text mentioning the label must not match.
        assert_eq!(
            parse_balance_line("new balance shown on this statement\n", "new balance").unwrap(),
            None
        );
    }

    #[test]
    fn resolve_date_picks_period_year_for_in_range_month() {
        use time::macros::date;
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
        use time::macros::date;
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
}
