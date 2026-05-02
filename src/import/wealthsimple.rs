use std::io::Read;

use rust_decimal::Decimal;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use time::macros::format_description;
use time::Date;

use super::{ImportError, PendingInsert};
use crate::account::AccountId;
use crate::money::Currency;

/// One row of a Wealthsimple credit-card CSV export.
///
/// The export has a header row and six columns:
/// `transaction_date, post_date, type, details, amount, currency`. Amounts
/// are already signed from Wealthsimple's perspective: `Purchase` rows are
/// positive (new debt), `Payment` and `Refund settled` rows are negative.
/// That matches our storage convention, so `amount` flows through unchanged.
///
/// There is no card-number column — Wealthsimple's credit card is a single
/// account per user, so cardholder/last4 don't appear in the export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WealthsimpleRow {
    pub transaction_date: Date,
    pub posted_date: Date,
    pub row_type: RowType,
    pub details: String,
    pub amount: Decimal,
}

/// Categorical event type a Wealthsimple row can carry. Declared as a
/// closed enum so the parser fails loudly when a new category shows up
/// (e.g. a future "Fee" or "Reversal") rather than quietly mapping it to
/// whatever sign convention the caller last assumed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowType {
    Purchase,
    Payment,
    RefundSettled,
}

impl RowType {
    /// The exact label Wealthsimple writes in the `type` column. Used for
    /// both the per-row `memo` and the `source_row_hash`, so any rename
    /// here would change dedup hashes of already-imported rows.
    pub fn as_str(self) -> &'static str {
        match self {
            RowType::Purchase => "Purchase",
            RowType::Payment => "Payment",
            RowType::RefundSettled => "Refund settled",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "Purchase" => RowType::Purchase,
            "Payment" => RowType::Payment,
            "Refund settled" => RowType::RefundSettled,
            _ => return None,
        })
    }
}

/// Headered 6-column shape emitted by the Wealthsimple credit-card export.
#[derive(Debug, Deserialize)]
struct RawWealthsimpleRow {
    transaction_date: String,
    post_date: String,
    #[serde(rename = "type")]
    row_type: String,
    details: String,
    amount: String,
    currency: String,
}

pub fn parse_csv<R: Read>(reader: R) -> Result<Vec<WealthsimpleRow>, ImportError> {
    let mut rdr = csv::ReaderBuilder::new()
        .has_headers(true)
        .flexible(false)
        .from_reader(reader);

    let mut out = Vec::new();
    for (i, rec) in rdr.deserialize::<RawWealthsimpleRow>().enumerate() {
        let raw = rec?;
        let row_num = i + 2; // 1-based + header
        out.push(normalize(raw, row_num)?);
    }
    Ok(out)
}

fn normalize(raw: RawWealthsimpleRow, row_num: usize) -> Result<WealthsimpleRow, ImportError> {
    let invalid = |reason: String| ImportError::InvalidRow {
        row: row_num,
        reason,
    };
    let date_fmt = format_description!("[year]-[month]-[day]");
    let transaction_date = Date::parse(raw.transaction_date.trim(), date_fmt).map_err(|e| {
        invalid(format!(
            "bad transaction_date {:?}: {e}",
            raw.transaction_date
        ))
    })?;
    let posted_date = Date::parse(raw.post_date.trim(), date_fmt)
        .map_err(|e| invalid(format!("bad post_date {:?}: {e}", raw.post_date)))?;

    // The account is declared as CAD at creation time; rejecting non-CAD
    // rows here is cheaper and more localized than letting them flow into
    // the generic currency check after insert. If Wealthsimple ever adds
    // a multi-currency card, we'll hear about it here.
    let currency = raw.currency.trim();
    if currency != "CAD" {
        return Err(invalid(format!(
            "unexpected currency {currency:?}; importer only supports CAD"
        )));
    }

    let row_type = RowType::parse(raw.row_type.trim()).ok_or_else(|| {
        invalid(format!(
            "unknown type {:?}; expected Purchase, Payment, or Refund settled",
            raw.row_type
        ))
    })?;

    let amount: Decimal = raw
        .amount
        .trim()
        .parse()
        .map_err(|e| invalid(format!("bad amount {:?}: {e}", raw.amount)))?;

    Ok(WealthsimpleRow {
        transaction_date,
        posted_date,
        row_type,
        details: raw.details.trim().to_string(),
        amount,
    })
}

impl WealthsimpleRow {
    /// Build the neutral `PendingInsert`. `details` is the only merchant-ish
    /// string the export provides; use it for both `description_raw` and
    /// `merchant` (matches Rogers's behavior where the merchant column is
    /// the source-of-truth description).
    pub(crate) fn to_pending(&self, account_id: AccountId) -> PendingInsert {
        let mut h = Sha256::new();
        h.update(self.transaction_date.to_string().as_bytes());
        h.update(b"|");
        h.update(self.posted_date.to_string().as_bytes());
        h.update(b"|");
        h.update(self.row_type.as_str().as_bytes());
        h.update(b"|");
        h.update(self.details.as_bytes());
        h.update(b"|");
        h.update(self.amount.to_string().as_bytes());
        let hash = format!("{:x}", h.finalize());

        let posted_at_rfc3339 = format!("{}T00:00:00Z", self.posted_date);
        let memo = self.row_type.as_str().to_string();

        PendingInsert {
            account_id,
            posted_at_rfc3339,
            amount: self.amount,
            currency: Currency::Cad,
            description_raw: self.details.clone(),
            merchant: Some(self.details.clone()),
            memo,
            source_row_hash: hash,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::date;

    const FIXTURE: &str = include_str!("../../tests/fixtures/wealthsimple_sample.csv");

    #[test]
    fn parses_fixture_rows() {
        let rows = parse_csv(FIXTURE.as_bytes()).unwrap();
        assert_eq!(rows.len(), 4);

        let r0 = &rows[0];
        assert_eq!(r0.transaction_date, date!(2026 - 03 - 15));
        assert_eq!(r0.posted_date, date!(2026 - 03 - 16));
        assert_eq!(r0.row_type, RowType::Purchase);
        assert_eq!(r0.details, "TEST CAFE");
        assert_eq!(r0.amount, Decimal::new(1234, 2));
    }

    #[test]
    fn amounts_pass_through_signed() {
        let rows = parse_csv(FIXTURE.as_bytes()).unwrap();
        // Payment row is already negative in the file.
        let payment = rows
            .iter()
            .find(|r| r.row_type == RowType::Payment)
            .unwrap();
        assert_eq!(payment.amount, Decimal::new(-50000, 2));

        // Refund rows likewise.
        let refund = rows
            .iter()
            .find(|r| r.row_type == RowType::RefundSettled)
            .unwrap();
        assert_eq!(refund.amount, Decimal::new(-500, 2));
    }

    #[test]
    fn rejects_non_cad_rows() {
        // Unsupported currency is a hard error, not a silent pass-through —
        // the account is a CAD account and a USD row would reconcile wrong.
        let bad =
            "\"transaction_date\",\"post_date\",\"type\",\"details\",\"amount\",\"currency\"\n\
                   \"2026-03-15\",\"2026-03-16\",\"Purchase\",\"TEST\",\"1.00\",\"USD\"\n";
        let err = parse_csv(bad.as_bytes()).unwrap_err();
        match err {
            ImportError::InvalidRow { row, reason } => {
                assert_eq!(row, 2);
                assert!(reason.contains("USD"), "got {reason}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn rejects_unknown_type() {
        let bad =
            "\"transaction_date\",\"post_date\",\"type\",\"details\",\"amount\",\"currency\"\n\
                   \"2026-03-15\",\"2026-03-16\",\"Mystery\",\"TEST\",\"1.00\",\"CAD\"\n";
        let err = parse_csv(bad.as_bytes()).unwrap_err();
        match err {
            ImportError::InvalidRow { row, reason } => {
                assert_eq!(row, 2);
                assert!(reason.contains("Mystery"), "got {reason}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn row_type_round_trips_through_as_str() {
        // Guard the hash/memo stability: every enum variant must survive
        // parse → as_str → parse unchanged. If anyone renames `as_str`
        // output, this catches it before dedup hashes diverge.
        for t in [RowType::Purchase, RowType::Payment, RowType::RefundSettled] {
            assert_eq!(RowType::parse(t.as_str()), Some(t));
        }
    }

    #[test]
    fn to_pending_is_deterministic_and_fields_are_mapped() {
        let rows = parse_csv(FIXTURE.as_bytes()).unwrap();
        let a = rows[0].to_pending(AccountId(3));
        let b = rows[0].to_pending(AccountId(3));
        assert_eq!(a, b);
        assert_eq!(a.account_id, AccountId(3));
        // posted_at uses post_date, not transaction_date.
        assert_eq!(a.posted_at_rfc3339, "2026-03-16T00:00:00Z");
        assert_eq!(a.amount, Decimal::new(1234, 2));
        assert_eq!(a.description_raw, "TEST CAFE");
        assert_eq!(a.merchant.as_deref(), Some("TEST CAFE"));
        assert_eq!(a.memo, "Purchase");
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
        diff.details = "OTHER".into();
        assert_ne!(base, diff.to_pending(AccountId(1)).source_row_hash);

        // Same day, same amount, different type — must still hash
        // differently (e.g. a $0.00 Purchase vs a $0.00 Payment).
        let mut diff = rows[0].clone();
        diff.row_type = RowType::Payment;
        assert_ne!(base, diff.to_pending(AccountId(1)).source_row_hash);
    }

    #[test]
    fn bad_date_is_reported_with_row_number() {
        let bad =
            "\"transaction_date\",\"post_date\",\"type\",\"details\",\"amount\",\"currency\"\n\
                   \"notadate\",\"2026-03-16\",\"Purchase\",\"X\",\"1.00\",\"CAD\"\n";
        let err = parse_csv(bad.as_bytes()).unwrap_err();
        match err {
            ImportError::InvalidRow { row, reason } => {
                assert_eq!(row, 2);
                assert!(reason.contains("transaction_date"), "got {reason}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }
}
