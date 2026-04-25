use std::io::Read;

use rust_decimal::Decimal;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use time::macros::format_description;
use time::Date;

use super::ImportError;
use crate::account::AccountId;

/// One row of a Rogers Bank credit-card CSV export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RogersRow {
    pub date: Date,
    pub posted_date: Date,
    pub reference: Option<String>,
    pub card_last4: String,
    pub merchant: String,
    pub merchant_city: Option<String>,
    pub amount: Decimal,
    pub name_on_card: String,
}

/// Shape emitted by the Rogers CSV export. Deserialized then normalized into
/// `RogersRow` so callers never see the raw quirks (`$` amounts, masked PAN).
#[derive(Debug, Deserialize)]
struct RawRogersRow {
    #[serde(rename = "Date")]
    date: String,
    #[serde(rename = "Posted Date")]
    posted_date: String,
    #[serde(rename = "Reference Number")]
    reference: String,
    #[serde(rename = "Card Number")]
    card_number: String,
    #[serde(rename = "Merchant Name")]
    merchant: String,
    #[serde(rename = "Merchant City")]
    merchant_city: String,
    #[serde(rename = "Amount")]
    amount: String,
    #[serde(rename = "Name on Card")]
    name_on_card: String,
}

pub fn parse_csv<R: Read>(reader: R) -> Result<Vec<RogersRow>, ImportError> {
    let mut rdr = csv::ReaderBuilder::new()
        .has_headers(true)
        .flexible(false)
        .from_reader(reader);

    let mut out = Vec::new();
    for (i, rec) in rdr.deserialize::<RawRogersRow>().enumerate() {
        let raw = rec?;
        let row_num = i + 2; // 1-based + header
        out.push(normalize(raw, row_num)?);
    }
    Ok(out)
}

fn normalize(raw: RawRogersRow, row_num: usize) -> Result<RogersRow, ImportError> {
    let invalid = |reason: String| ImportError::InvalidRow {
        row: row_num,
        reason,
    };
    let date_fmt = format_description!("[year]-[month]-[day]");
    let date = Date::parse(raw.date.trim(), date_fmt)
        .map_err(|e| invalid(format!("bad Date {:?}: {e}", raw.date)))?;
    let posted_date = Date::parse(raw.posted_date.trim(), date_fmt)
        .map_err(|e| invalid(format!("bad Posted Date {:?}: {e}", raw.posted_date)))?;

    let amount = parse_amount(&raw.amount).map_err(invalid)?;

    let card_last4 = last4(&raw.card_number).ok_or_else(|| ImportError::InvalidRow {
        row: row_num,
        reason: format!("cannot extract last4 from {:?}", raw.card_number),
    })?;

    let reference = {
        let t = raw.reference.trim();
        if t.is_empty() {
            None
        } else {
            Some(t.to_string())
        }
    };
    let merchant_city = {
        let t = raw.merchant_city.trim();
        if t.is_empty() {
            None
        } else {
            Some(t.to_string())
        }
    };

    Ok(RogersRow {
        date,
        posted_date,
        reference,
        card_last4,
        merchant: raw.merchant.trim().to_string(),
        merchant_city,
        amount,
        name_on_card: raw.name_on_card.trim().to_string(),
    })
}

/// Values ready to write into `transactions`. Currency comes from the account,
/// not the CSV (Rogers exports no currency column).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RogersInsert {
    pub(crate) account_id: AccountId,
    pub(crate) posted_at_rfc3339: String,
    pub(crate) amount: Decimal,
    pub(crate) description_raw: String,
    pub(crate) merchant: Option<String>,
    pub(crate) memo: String,
    pub(crate) source_row_hash: String,
}

impl RogersRow {
    pub(crate) fn to_insert(&self, account_id: AccountId) -> RogersInsert {
        let mut h = Sha256::new();
        h.update(self.date.to_string().as_bytes());
        h.update(b"|");
        h.update(self.posted_date.to_string().as_bytes());
        h.update(b"|");
        h.update(self.reference.as_deref().unwrap_or("").as_bytes());
        h.update(b"|");
        h.update(self.card_last4.as_bytes());
        h.update(b"|");
        h.update(self.amount.to_string().as_bytes());
        h.update(b"|");
        h.update(self.merchant.as_bytes());
        h.update(b"|");
        h.update(self.merchant_city.as_deref().unwrap_or("").as_bytes());
        let hash = format!("{:x}", h.finalize());

        // Use posted_date as the transaction timestamp (the day the charge
        // actually affected the balance). Midnight UTC keeps the column
        // deterministic; we only care about the date in this project.
        let posted_at_rfc3339 = format!("{}T00:00:00Z", self.posted_date);

        let memo = format!("card ****{} ({})", self.card_last4, self.name_on_card);

        RogersInsert {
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

/// Accepts `$12.34` or `-$12.34` (the two forms Rogers emits).
fn parse_amount(s: &str) -> Result<Decimal, String> {
    let s = s.trim();
    let (sign, rest) = match s.strip_prefix('-') {
        Some(r) => ("-", r),
        None => ("", s),
    };
    let rest = rest
        .strip_prefix('$')
        .ok_or_else(|| format!("amount {s:?} missing $ prefix (expected `$N.NN` or `-$N.NN`)"))?;
    let normalized = format!("{sign}{rest}");
    normalized
        .parse::<Decimal>()
        .map_err(|e| format!("amount {s:?} is not a valid decimal: {e}"))
}

/// Extract the last 4 digits from a masked PAN like `************0898`.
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

    const FIXTURE: &str = include_str!("../../tests/fixtures/rogers_sample.csv");

    #[test]
    fn parses_fixture_rows() {
        let rows = parse_csv(FIXTURE.as_bytes()).unwrap();
        assert_eq!(rows.len(), 4);

        let r0 = &rows[0];
        assert_eq!(r0.date, date!(2026 - 03 - 15));
        assert_eq!(r0.posted_date, date!(2026 - 03 - 16));
        assert_eq!(r0.reference.as_deref(), Some("11111111111111111111111"));
        assert_eq!(r0.card_last4, "1111");
        assert_eq!(r0.merchant, "TEST CAFE");
        assert_eq!(r0.merchant_city.as_deref(), Some("VANCOUVER"));
        assert_eq!(r0.amount, Decimal::new(1234, 2));
        assert_eq!(r0.name_on_card, "TESTER ONE");
    }

    #[test]
    fn refund_is_negative() {
        let rows = parse_csv(FIXTURE.as_bytes()).unwrap();
        assert_eq!(rows[2].amount, Decimal::new(-500, 2));
    }

    #[test]
    fn auto_payment_has_no_reference_and_empty_city() {
        let rows = parse_csv(FIXTURE.as_bytes()).unwrap();
        let pay = &rows[3];
        assert_eq!(pay.reference, None);
        assert_eq!(pay.merchant_city, None);
        assert_eq!(pay.merchant, "AUTO PAYMENT-THANK-YOU");
        assert_eq!(pay.amount, Decimal::new(-50000, 2));
    }

    #[test]
    fn amount_parser_accepts_rogers_forms() {
        assert_eq!(parse_amount("$12.34").unwrap(), Decimal::new(1234, 2));
        assert_eq!(parse_amount("-$12.34").unwrap(), Decimal::new(-1234, 2));
        assert_eq!(parse_amount("  $0.00  ").unwrap(), Decimal::ZERO);
    }

    #[test]
    fn amount_parser_rejects_bad_input() {
        assert!(parse_amount("12.34").is_err());
        assert!(parse_amount("").is_err());
        assert!(parse_amount("$").is_err());
        assert!(parse_amount("$abc").is_err());
    }

    #[test]
    fn last4_extracts_digits_from_masked_pan() {
        assert_eq!(last4("************0898").as_deref(), Some("0898"));
        assert_eq!(last4("1234").as_deref(), Some("1234"));
        assert_eq!(last4("abc").as_deref(), None);
    }

    #[test]
    fn to_insert_is_deterministic_and_fields_are_mapped() {
        let rows = parse_csv(FIXTURE.as_bytes()).unwrap();
        let a = rows[0].to_insert(AccountId(7));
        let b = rows[0].to_insert(AccountId(7));
        assert_eq!(a, b, "same row must produce same insert");

        assert_eq!(a.account_id, AccountId(7));
        assert_eq!(a.posted_at_rfc3339, "2026-03-16T00:00:00Z");
        assert_eq!(a.amount, Decimal::new(1234, 2));
        assert_eq!(a.description_raw, "TEST CAFE");
        assert_eq!(a.merchant.as_deref(), Some("TEST CAFE"));
        assert_eq!(a.memo, "card ****1111 (TESTER ONE)");
        assert_eq!(a.source_row_hash.len(), 64); // sha256 hex
    }

    #[test]
    fn source_row_hash_differs_when_any_key_field_changes() {
        let rows = parse_csv(FIXTURE.as_bytes()).unwrap();
        let base = rows[0].to_insert(AccountId(1)).source_row_hash;

        let mut diff_amount = rows[0].clone();
        diff_amount.amount = Decimal::new(1235, 2);
        assert_ne!(base, diff_amount.to_insert(AccountId(1)).source_row_hash);

        let mut diff_ref = rows[0].clone();
        diff_ref.reference = Some("different".into());
        assert_ne!(base, diff_ref.to_insert(AccountId(1)).source_row_hash);

        let mut diff_card = rows[0].clone();
        diff_card.card_last4 = "9999".into();
        assert_ne!(base, diff_card.to_insert(AccountId(1)).source_row_hash);
    }

    #[test]
    fn auto_payment_without_reference_still_hashes() {
        let rows = parse_csv(FIXTURE.as_bytes()).unwrap();
        let ins = rows[3].to_insert(AccountId(1));
        assert_eq!(ins.source_row_hash.len(), 64);
        assert_eq!(ins.memo, "card ****1111 (TESTER ONE)");
        assert_eq!(ins.description_raw, "AUTO PAYMENT-THANK-YOU");
    }

    #[test]
    fn bad_date_is_reported_with_row_number() {
        let bad = "Date,Posted Date,Reference Number,Activity Type,Activity Status,Card Number,Merchant Category Description,Merchant Name,Merchant City,Merchant State or Province,Merchant Country Code,Merchant Postal Code,Amount,Rewards,Name on Card\n\
                   nope,2026-03-16,,TRANS,APPROVED,************1111,,X,,,,,$1.00,,T\n";
        let err = parse_csv(bad.as_bytes()).unwrap_err();
        match err {
            ImportError::InvalidRow { row, reason } => {
                assert_eq!(row, 2);
                assert!(reason.contains("Date"), "got {reason}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }
}
