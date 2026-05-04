use std::io::Read;

use rust_decimal::Decimal;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use time::macros::format_description;
use time::Date;

use super::{ImportError, PendingInsert};
use crate::account::AccountId;
use crate::money::Currency;

/// One row of a CIBC credit-card CSV export. The CSV is headerless with the
/// column order `[date, description, debit, credit, card_number]`; exactly
/// one of `debit` / `credit` is populated on each row.
///
/// Stored as a single signed `amount` that matches the Rogers convention:
/// positive for charges, negative for payments/refunds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CibcRow {
    pub date: Date,
    pub description: String,
    pub amount: Decimal,
    pub card_last4: String,
    /// Disambiguates legitimate same-day repeats of an identical charge
    /// (e.g. two `$5.24 PETROCAN` fills on the same day). The CSV has no
    /// reference number, so without this two such rows would collide on
    /// `source_row_hash` and the second would be skipped as a duplicate —
    /// which later breaks PDF reconciliation because `csv_date_range` then
    /// pre-skips both PDF counterparts. Assigned in CSV order.
    pub occurrence: u32,
}

/// Headerless 5-column shape emitted by CIBC.
#[derive(Debug, Deserialize)]
struct RawCibcRow {
    date: String,
    description: String,
    debit: String,
    credit: String,
    card_number: String,
}

pub fn parse_csv<R: Read>(reader: R) -> Result<Vec<CibcRow>, ImportError> {
    let mut rdr = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(false)
        .from_reader(reader);

    let mut out = Vec::new();
    for (i, rec) in rdr.deserialize::<RawCibcRow>().enumerate() {
        let raw = rec?;
        let row_num = i + 1;
        out.push(normalize(raw, row_num)?);
    }
    assign_occurrences(&mut out);
    Ok(out)
}

/// Count repeats of `(date, description, amount, card_last4)` and stamp
/// each with an ascending `occurrence` index. Singletons get `0`, the
/// second repeat gets `1`, etc. Only the repeat index enters the hash, so
/// a row that has no duplicates keeps the same hash it had before this
/// field existed.
fn assign_occurrences(rows: &mut [CibcRow]) {
    use std::collections::HashMap;
    let mut seen: HashMap<(Date, String, Decimal, String), u32> = HashMap::new();
    for r in rows.iter_mut() {
        let key = (
            r.date,
            r.description.clone(),
            r.amount,
            r.card_last4.clone(),
        );
        let slot = seen.entry(key).or_insert(0);
        r.occurrence = *slot;
        *slot += 1;
    }
}

fn normalize(raw: RawCibcRow, row_num: usize) -> Result<CibcRow, ImportError> {
    let invalid = |reason: String| ImportError::InvalidRow {
        row: row_num,
        reason,
    };
    let date_fmt = format_description!("[year]-[month]-[day]");
    let date = Date::parse(raw.date.trim(), date_fmt)
        .map_err(|e| invalid(format!("bad date {:?}: {e}", raw.date)))?;

    let amount = signed_amount(&raw.debit, &raw.credit).map_err(invalid)?;

    let card_last4 = last4(&raw.card_number).ok_or_else(|| ImportError::InvalidRow {
        row: row_num,
        reason: format!("cannot extract last4 from {:?}", raw.card_number),
    })?;

    Ok(CibcRow {
        date,
        description: raw.description.trim().to_string(),
        amount,
        card_last4,
        occurrence: 0,
    })
}

impl CibcRow {
    /// Build the neutral `PendingInsert`. CIBC has no dedicated merchant
    /// column, so `merchant` is `None` — the Description is the only textual
    /// identifier and goes into `description_raw`.
    pub(crate) fn to_pending(&self, account_id: AccountId) -> PendingInsert {
        let mut h = Sha256::new();
        h.update(self.date.to_string().as_bytes());
        h.update(b"|");
        h.update(self.description.as_bytes());
        h.update(b"|");
        h.update(self.amount.to_string().as_bytes());
        h.update(b"|");
        h.update(self.card_last4.as_bytes());
        // Only mix in `occurrence` when it's non-zero so hashes for the
        // common case (no duplicates) stay identical to what was stored
        // before this field existed — avoids churning every dedup key in
        // existing databases.
        if self.occurrence > 0 {
            h.update(b"|");
            h.update(self.occurrence.to_string().as_bytes());
        }
        let hash = format!("{:x}", h.finalize());

        let posted_at_rfc3339 = format!("{}T00:00:00Z", self.date);
        let memo = format!("card ****{}", self.card_last4);

        PendingInsert {
            account_id,
            posted_at_rfc3339,
            amount: self.amount,
            currency: Currency::Cad,
            description_raw: self.description.clone(),
            merchant: None,
            memo,
            category_id: None,
            source_row_hash: hash,
        }
    }
}

/// Exactly one of (debit, credit) must be populated. Debit is stored as the
/// positive charge; credit becomes a negative amount (matches Rogers).
fn signed_amount(debit: &str, credit: &str) -> Result<Decimal, String> {
    let debit = debit.trim();
    let credit = credit.trim();
    match (debit.is_empty(), credit.is_empty()) {
        (false, true) => debit
            .parse::<Decimal>()
            .map_err(|e| format!("bad debit {debit:?}: {e}")),
        (true, false) => credit
            .parse::<Decimal>()
            .map(|d| -d)
            .map_err(|e| format!("bad credit {credit:?}: {e}")),
        (true, true) => Err("row has neither debit nor credit".into()),
        (false, false) => Err(format!(
            "row has both debit {debit:?} and credit {credit:?}"
        )),
    }
}

/// Extract the last 4 digits from a masked PAN like `4500********3340`.
fn last4(card: &str) -> Option<String> {
    let digits: String = card.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() >= 4 {
        Some(digits[digits.len() - 4..].to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::date;

    const FIXTURE: &str = include_str!("../../tests/fixtures/cibc_sample.csv");

    #[test]
    fn parses_fixture_rows() {
        let rows = parse_csv(FIXTURE.as_bytes()).unwrap();
        assert_eq!(rows.len(), 4);

        let r0 = &rows[0];
        assert_eq!(r0.date, date!(2026 - 03 - 15));
        assert_eq!(r0.description, "TEST CAFE VANCOUVER, BC");
        assert_eq!(r0.amount, Decimal::new(1234, 2));
        assert_eq!(r0.card_last4, "1111");
    }

    #[test]
    fn credit_becomes_negative() {
        let rows = parse_csv(FIXTURE.as_bytes()).unwrap();
        let payment = &rows[2];
        assert_eq!(payment.description, "PRE-AUTHORIZED PAYMENT - THANK YOU");
        assert_eq!(payment.amount, Decimal::new(-50000, 2));

        let refund = &rows[3];
        assert_eq!(refund.amount, Decimal::new(-500, 2));
    }

    #[test]
    fn signed_amount_requires_exactly_one_column() {
        assert!(signed_amount("", "").is_err());
        assert!(signed_amount("1.00", "2.00").is_err());
        assert_eq!(signed_amount("12.34", "").unwrap(), Decimal::new(1234, 2));
        assert_eq!(signed_amount("", "5.00").unwrap(), Decimal::new(-500, 2));
    }

    #[test]
    fn to_pending_is_deterministic_and_fields_are_mapped() {
        let rows = parse_csv(FIXTURE.as_bytes()).unwrap();
        let a = rows[0].to_pending(AccountId(9));
        let b = rows[0].to_pending(AccountId(9));
        assert_eq!(a, b);
        assert_eq!(a.account_id, AccountId(9));
        assert_eq!(a.posted_at_rfc3339, "2026-03-15T00:00:00Z");
        assert_eq!(a.amount, Decimal::new(1234, 2));
        assert_eq!(a.memo, "card ****1111");
        assert_eq!(a.description_raw, "TEST CAFE VANCOUVER, BC");
        assert_eq!(a.merchant, None, "CIBC has no merchant column");
        assert_eq!(a.source_row_hash.len(), 64);
    }

    #[test]
    fn hash_changes_when_key_fields_change() {
        let rows = parse_csv(FIXTURE.as_bytes()).unwrap();
        let base = rows[0].to_pending(AccountId(1)).source_row_hash;

        let mut diff = rows[0].clone();
        diff.amount = Decimal::new(9999, 2);
        assert_ne!(base, diff.to_pending(AccountId(1)).source_row_hash);

        let mut diff = rows[0].clone();
        diff.description = "OTHER".into();
        assert_ne!(base, diff.to_pending(AccountId(1)).source_row_hash);
    }

    #[test]
    fn last4_extracts_digits() {
        assert_eq!(last4("4500********3340").as_deref(), Some("3340"));
        assert_eq!(last4("3340").as_deref(), Some("3340"));
        assert_eq!(last4("***").as_deref(), None);
    }

    #[test]
    fn repeated_same_day_rows_get_ascending_occurrence() {
        // Two PETROCAN fills, same day, same amount, same card: without
        // `occurrence` they'd share a hash and dedup would drop the second.
        let csv = "\
2019-08-26,\"TEST FUEL\",5.24,,4500********1111
2019-08-26,\"TEST FUEL\",5.24,,4500********1111
2019-08-27,\"TEST FUEL\",5.24,,4500********1111
";
        let rows = parse_csv(csv.as_bytes()).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].occurrence, 0);
        assert_eq!(rows[1].occurrence, 1);
        // Next day resets the counter — different key.
        assert_eq!(rows[2].occurrence, 0);

        let h0 = rows[0].to_pending(AccountId(1)).source_row_hash;
        let h1 = rows[1].to_pending(AccountId(1)).source_row_hash;
        let h2 = rows[2].to_pending(AccountId(1)).source_row_hash;
        assert_ne!(h0, h1, "duplicate rows must not collide on hash");
        assert_ne!(h0, h2);
    }

    #[test]
    fn singleton_hash_is_stable_across_feature() {
        // `occurrence == 0` must NOT enter the hash, so pre-existing rows
        // keep matching after this field was added. Lock this by checking
        // the hash against a known value computed from the pre-feature
        // formula: sha256("2026-03-15|TEST CAFE VANCOUVER, BC|12.34|1111").
        let rows = parse_csv(FIXTURE.as_bytes()).unwrap();
        assert_eq!(rows[0].occurrence, 0);
        let got = rows[0].to_pending(AccountId(1)).source_row_hash;

        let mut h = Sha256::new();
        h.update(b"2026-03-15|TEST CAFE VANCOUVER, BC|12.34|1111");
        let expected = format!("{:x}", h.finalize());
        assert_eq!(got, expected);
    }

    #[test]
    fn bad_date_is_reported_with_row_number() {
        let bad = "notadate,\"X\",1.00,,4500********1111\n";
        let err = parse_csv(bad.as_bytes()).unwrap_err();
        match err {
            ImportError::InvalidRow { row, reason } => {
                assert_eq!(row, 1);
                assert!(reason.contains("date"), "got {reason}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }
}
