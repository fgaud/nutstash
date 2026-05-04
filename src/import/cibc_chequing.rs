use std::io::Read;

use rust_decimal::Decimal;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use time::macros::format_description;
use time::Date;

use super::{ImportError, PendingInsert};
use crate::account::AccountId;
use crate::money::Currency;

/// One row of a CIBC chequing-account CSV export. The CSV is headerless with
/// the column order `[date, description, debit, credit]`; exactly one of
/// `debit` / `credit` is populated on each row.
///
/// `amount` follows the Cash-account convention: positive = money in,
/// negative = money out. Debits become negative; credits become positive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CibcChequingRow {
    pub date: Date,
    pub description: String,
    pub amount: Decimal,
    /// Disambiguates legitimate same-day repeats of an identical amount
    /// (e.g. two `$5.00 ATM WITHDRAWAL` entries on the same day). Without
    /// this, duplicates would share a `source_row_hash` and the second
    /// would silently drop — which then breaks PDF reconciliation on top
    /// of the CSV. Assigned in CSV order.
    pub occurrence: u32,
}

/// Headerless 4-column shape emitted by CIBC's chequing export.
#[derive(Debug, Deserialize)]
struct RawCibcChequingRow {
    date: String,
    description: String,
    debit: String,
    credit: String,
}

pub fn parse_csv<R: Read>(reader: R) -> Result<Vec<CibcChequingRow>, ImportError> {
    let mut rdr = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(false)
        .from_reader(reader);

    let mut out = Vec::new();
    for (i, rec) in rdr.deserialize::<RawCibcChequingRow>().enumerate() {
        let raw = rec?;
        let row_num = i + 1;
        out.push(normalize(raw, row_num)?);
    }
    assign_occurrences(&mut out);
    Ok(out)
}

fn assign_occurrences(rows: &mut [CibcChequingRow]) {
    use std::collections::HashMap;
    let mut seen: HashMap<(Date, String, Decimal), u32> = HashMap::new();
    for r in rows.iter_mut() {
        let key = (r.date, r.description.clone(), r.amount);
        let slot = seen.entry(key).or_insert(0);
        r.occurrence = *slot;
        *slot += 1;
    }
}

fn normalize(raw: RawCibcChequingRow, row_num: usize) -> Result<CibcChequingRow, ImportError> {
    let invalid = |reason: String| ImportError::InvalidRow {
        row: row_num,
        reason,
    };
    let date_fmt = format_description!("[year]-[month]-[day]");
    let date = Date::parse(raw.date.trim(), date_fmt)
        .map_err(|e| invalid(format!("bad date {:?}: {e}", raw.date)))?;

    let amount = signed_amount(&raw.debit, &raw.credit).map_err(invalid)?;

    Ok(CibcChequingRow {
        date,
        description: raw.description.trim().to_string(),
        amount,
        occurrence: 0,
    })
}

impl CibcChequingRow {
    /// Build the neutral `PendingInsert`. Chequing has no dedicated merchant
    /// column — the description is the only textual identifier and goes into
    /// `description_raw` with `merchant` left `None`.
    pub(crate) fn to_pending(&self, account_id: AccountId) -> PendingInsert {
        let mut h = Sha256::new();
        h.update(b"cibc_chequing|");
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
            memo: "chequing".to_string(),
            category_id: None,
            source_row_hash: hash,
        }
    }
}

/// Exactly one of (debit, credit) must be populated. Debit is money out
/// (negative); credit is money in (positive). This is the asset-account
/// convention used by Cash accounts, and is the opposite of CIBC's
/// credit-card CSV where the debit column holds the positive charge.
fn signed_amount(debit: &str, credit: &str) -> Result<Decimal, String> {
    let debit = debit.trim();
    let credit = credit.trim();
    match (debit.is_empty(), credit.is_empty()) {
        (false, true) => debit
            .parse::<Decimal>()
            .map(|d| -d)
            .map_err(|e| format!("bad debit {debit:?}: {e}")),
        (true, false) => credit
            .parse::<Decimal>()
            .map_err(|e| format!("bad credit {credit:?}: {e}")),
        (true, true) => Err("row has neither debit nor credit".into()),
        (false, false) => Err(format!(
            "row has both debit {debit:?} and credit {credit:?}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::date;

    const FIXTURE: &str = include_str!("../../tests/fixtures/cibc_chequing_sample.csv");

    #[test]
    fn parses_fixture_rows() {
        let rows = parse_csv(FIXTURE.as_bytes()).unwrap();
        assert_eq!(rows.len(), 4);

        let r0 = &rows[0];
        assert_eq!(r0.date, date!(2026 - 03 - 15));
        assert_eq!(r0.description, "TEST GROCER VANCOUVER BC");
        // Debit → negative on a chequing account.
        assert_eq!(r0.amount, Decimal::new(-4567, 2));
    }

    #[test]
    fn debit_is_negative_credit_is_positive() {
        let rows = parse_csv(FIXTURE.as_bytes()).unwrap();
        // Row 0: debit 45.67 → -45.67
        assert_eq!(rows[0].amount, Decimal::new(-4567, 2));
        // Row 1: debit 1500.00 → -1500.00
        assert_eq!(rows[1].amount, Decimal::new(-150000, 2));
        // Row 2: credit 12.34 → +12.34
        assert_eq!(rows[2].amount, Decimal::new(1234, 2));
        // Row 3: credit 3500.00 → +3500.00
        assert_eq!(rows[3].amount, Decimal::new(350000, 2));
    }

    #[test]
    fn signed_amount_requires_exactly_one_column() {
        assert!(signed_amount("", "").is_err());
        assert!(signed_amount("1.00", "2.00").is_err());
        // Debit becomes negative.
        assert_eq!(signed_amount("12.34", "").unwrap(), Decimal::new(-1234, 2));
        // Credit stays positive.
        assert_eq!(signed_amount("", "5.00").unwrap(), Decimal::new(500, 2));
    }

    #[test]
    fn to_pending_is_deterministic_and_fields_are_mapped() {
        let rows = parse_csv(FIXTURE.as_bytes()).unwrap();
        let a = rows[0].to_pending(AccountId(9));
        let b = rows[0].to_pending(AccountId(9));
        assert_eq!(a, b);
        assert_eq!(a.account_id, AccountId(9));
        assert_eq!(a.posted_at_rfc3339, "2026-03-15T00:00:00Z");
        assert_eq!(a.amount, Decimal::new(-4567, 2));
        assert_eq!(a.memo, "chequing");
        assert_eq!(a.description_raw, "TEST GROCER VANCOUVER BC");
        assert_eq!(a.merchant, None);
        assert_eq!(a.source_row_hash.len(), 64);
    }

    #[test]
    fn hash_changes_when_key_fields_change() {
        let rows = parse_csv(FIXTURE.as_bytes()).unwrap();
        let base = rows[0].to_pending(AccountId(1)).source_row_hash;

        let mut diff = rows[0].clone();
        diff.amount = Decimal::new(-9999, 2);
        assert_ne!(base, diff.to_pending(AccountId(1)).source_row_hash);

        let mut diff = rows[0].clone();
        diff.description = "OTHER".into();
        assert_ne!(base, diff.to_pending(AccountId(1)).source_row_hash);
    }

    #[test]
    fn hash_is_distinct_from_credit_card_prefix() {
        // The chequing hash is prefixed `cibc_chequing|` while the
        // credit-card hash has no prefix. A row with otherwise-identical
        // key fields must not collide across importers on the same
        // account — defensive, since a chequing and a credit-card account
        // should never share an account row, but the hashes are only
        // scoped per-account in the schema.
        let row = CibcChequingRow {
            date: date!(2026 - 03 - 01),
            description: "TEST".into(),
            amount: Decimal::new(-1234, 2),
            occurrence: 0,
        };
        let h = row.to_pending(AccountId(1)).source_row_hash;
        // Re-derive the legacy (credit-card) form to prove they differ.
        let mut sha = Sha256::new();
        sha.update(b"2026-03-01|TEST|-12.34");
        let legacy = format!("{:x}", sha.finalize());
        assert_ne!(h, legacy);
    }

    #[test]
    fn repeated_same_day_rows_get_ascending_occurrence() {
        let csv = "\
2019-08-26,\"ATM WITHDRAWAL\",20.00,
2019-08-26,\"ATM WITHDRAWAL\",20.00,
2019-08-27,\"ATM WITHDRAWAL\",20.00,
";
        let rows = parse_csv(csv.as_bytes()).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].occurrence, 0);
        assert_eq!(rows[1].occurrence, 1);
        assert_eq!(rows[2].occurrence, 0);

        let h0 = rows[0].to_pending(AccountId(1)).source_row_hash;
        let h1 = rows[1].to_pending(AccountId(1)).source_row_hash;
        let h2 = rows[2].to_pending(AccountId(1)).source_row_hash;
        assert_ne!(h0, h1);
        assert_ne!(h0, h2);
    }

    #[test]
    fn singleton_hash_is_stable_across_feature() {
        // `occurrence == 0` must NOT enter the hash so rows without
        // duplicates keep their pre-feature hash. Lock the formula by
        // checking against an independently-computed value.
        let rows = parse_csv(FIXTURE.as_bytes()).unwrap();
        assert_eq!(rows[0].occurrence, 0);
        let got = rows[0].to_pending(AccountId(1)).source_row_hash;

        let mut h = Sha256::new();
        h.update(b"cibc_chequing|2026-03-15|TEST GROCER VANCOUVER BC|-45.67");
        let expected = format!("{:x}", h.finalize());
        assert_eq!(got, expected);
    }

    #[test]
    fn bad_date_is_reported_with_row_number() {
        let bad = "notadate,\"X\",1.00,\n";
        let err = parse_csv(bad.as_bytes()).unwrap_err();
        match err {
            ImportError::InvalidRow { row, reason } => {
                assert_eq!(row, 1);
                assert!(reason.contains("date"), "got {reason}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn row_without_debit_or_credit_is_rejected() {
        let bad = "2026-03-01,\"NEITHER\",,\n";
        let err = parse_csv(bad.as_bytes()).unwrap_err();
        match err {
            ImportError::InvalidRow { row, reason } => {
                assert_eq!(row, 1);
                assert!(reason.contains("neither debit nor credit"), "got {reason}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }
}
