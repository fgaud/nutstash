use std::io::Read;

use rust_decimal::Decimal;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use time::macros::format_description;

use super::{ImportError, PendingInsert};
use crate::account::AccountId;
use crate::money::Currency;

/// One row of a Wise (TransferWise) multi-currency statement.
///
/// Wise exports one CSV per currency pocket. The `Amount` column is already
/// signed in the CSV's native currency (`Currency` column), so a single
/// multi-currency "Wise" account holds the union of rows from the CAD, USD,
/// and EUR exports. `Running Balance` is a native-currency ledger that
/// reconciles by `running_balance[i] = running_balance[i-1] + amount[i]`
/// once the rows are sorted ascending.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WiseRow {
    pub transferwise_id: String,
    pub datetime_rfc3339: String,
    pub details_type: DetailsType,
    pub amount: Decimal,
    pub currency: Currency,
    pub description: String,
    pub running_balance: Decimal,
    pub exchange_from: Option<Currency>,
    pub exchange_to: Option<Currency>,
    pub exchange_rate: Option<Decimal>,
    pub exchange_to_amount: Option<Decimal>,
    pub merchant: Option<String>,
    pub payee_name: Option<String>,
    /// Raw CSV line number (1-based, counting the header). Used for
    /// `InvalidRow` row numbers so the user's error references the file,
    /// not the sorted index.
    pub csv_row_num: usize,
}

/// Closed `Transaction Details Type` enum. A new Wise category (a future
/// `FEE`, `REVERSAL`, etc.) fails loudly during parse rather than quietly
/// landing under whatever default we picked last. `as_str` is used for the
/// per-row memo AND the hash, so renaming a variant would change the
/// `source_row_hash` of already-imported rows — don't do that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetailsType {
    Card,
    Conversion,
    Deposit,
    MoneyAdded,
    Transfer,
}

impl DetailsType {
    pub fn as_str(self) -> &'static str {
        match self {
            DetailsType::Card => "CARD",
            DetailsType::Conversion => "CONVERSION",
            DetailsType::Deposit => "DEPOSIT",
            DetailsType::MoneyAdded => "MONEY_ADDED",
            DetailsType::Transfer => "TRANSFER",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "CARD" => DetailsType::Card,
            "CONVERSION" => DetailsType::Conversion,
            "DEPOSIT" => DetailsType::Deposit,
            "MONEY_ADDED" => DetailsType::MoneyAdded,
            "TRANSFER" => DetailsType::Transfer,
            _ => return None,
        })
    }
}

/// 23-column shape emitted by Wise's CSV export.
#[derive(Debug, Deserialize)]
struct RawWiseRow {
    #[serde(rename = "TransferWise ID")]
    transferwise_id: String,
    #[serde(rename = "Date")]
    _date: String,
    #[serde(rename = "Date Time")]
    datetime: String,
    #[serde(rename = "Amount")]
    amount: String,
    #[serde(rename = "Currency")]
    currency: String,
    #[serde(rename = "Description")]
    description: String,
    #[serde(rename = "Payment Reference")]
    _payment_reference: String,
    #[serde(rename = "Running Balance")]
    running_balance: String,
    #[serde(rename = "Exchange From")]
    exchange_from: String,
    #[serde(rename = "Exchange To")]
    exchange_to: String,
    #[serde(rename = "Exchange Rate")]
    exchange_rate: String,
    #[serde(rename = "Payer Name")]
    payer_name: String,
    #[serde(rename = "Payee Name")]
    payee_name: String,
    #[serde(rename = "Payee Account Number")]
    _payee_account_number: String,
    #[serde(rename = "Merchant")]
    merchant: String,
    #[serde(rename = "Card Last Four Digits")]
    _card_last_four_digits: String,
    #[serde(rename = "Card Holder Full Name")]
    _card_holder_full_name: String,
    #[serde(rename = "Attachment")]
    _attachment: String,
    #[serde(rename = "Note")]
    _note: String,
    #[serde(rename = "Total fees")]
    _total_fees: String,
    #[serde(rename = "Exchange To Amount")]
    exchange_to_amount: String,
    #[serde(rename = "Transaction Type")]
    _transaction_type: String,
    #[serde(rename = "Transaction Details Type")]
    details_type: String,
}

/// Parse the CSV bytes, then verify `running_balance` reconciles with
/// `amount` for every consecutive pair of rows. The reconciliation runs on
/// the parsed rows sorted ascending by `(datetime, running_balance)`, so a
/// tampered or corrupted file fails before any database write.
pub fn parse_csv<R: Read>(reader: R) -> Result<Vec<WiseRow>, ImportError> {
    let mut rdr = csv::ReaderBuilder::new()
        .has_headers(true)
        .flexible(false)
        .from_reader(reader);

    let mut out = Vec::new();
    for (i, rec) in rdr.deserialize::<RawWiseRow>().enumerate() {
        let raw = rec?;
        let row_num = i + 2; // 1-based + header
        out.push(normalize(raw, row_num)?);
    }

    // Wise exports rows descending by time; reconciliation needs ascending.
    // Ties on datetime are broken by running_balance so a same-second pair
    // follows the ledger order.
    out.sort_by(|a, b| {
        a.datetime_rfc3339
            .cmp(&b.datetime_rfc3339)
            .then(a.running_balance.cmp(&b.running_balance))
    });

    reconcile_running_balance(&out)?;
    Ok(out)
}

fn reconcile_running_balance(rows: &[WiseRow]) -> Result<(), ImportError> {
    for window in rows.windows(2) {
        let prev = &window[0];
        let curr = &window[1];
        let expected = prev.running_balance + curr.amount;
        if expected != curr.running_balance {
            return Err(ImportError::InvalidRow {
                row: curr.csv_row_num,
                reason: format!(
                    "running balance does not advance by amount: \
                     prev balance {} + amount {} = {} but running balance is {}",
                    prev.running_balance, curr.amount, expected, curr.running_balance
                ),
            });
        }
    }
    Ok(())
}

fn normalize(raw: RawWiseRow, row_num: usize) -> Result<WiseRow, ImportError> {
    let invalid = |reason: String| ImportError::InvalidRow {
        row: row_num,
        reason,
    };

    let datetime_fmt =
        format_description!("[day]-[month]-[year] [hour]:[minute]:[second].[subsecond]");
    let dt = time::PrimitiveDateTime::parse(raw.datetime.trim(), datetime_fmt)
        .map_err(|e| invalid(format!("bad Date Time {:?}: {e}", raw.datetime)))?;
    // Wise doesn't publish a timezone; use UTC midnight convention the
    // other importers follow, but keep the clock so same-day rows preserve
    // ledger order.
    let datetime_rfc3339 = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        dt.year(),
        dt.month() as u8,
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second()
    );

    let details_type = DetailsType::parse(raw.details_type.trim()).ok_or_else(|| {
        invalid(format!(
            "unknown Transaction Details Type {:?}",
            raw.details_type
        ))
    })?;

    let currency = parse_currency(&raw.currency, "Currency").map_err(&invalid)?;
    let amount: Decimal = raw
        .amount
        .trim()
        .parse()
        .map_err(|e| invalid(format!("bad Amount {:?}: {e}", raw.amount)))?;
    let running_balance: Decimal = raw.running_balance.trim().parse().map_err(|e| {
        invalid(format!(
            "bad Running Balance {:?}: {e}",
            raw.running_balance
        ))
    })?;

    let exchange_from =
        parse_optional_currency(&raw.exchange_from, "Exchange From").map_err(&invalid)?;
    let exchange_to = parse_optional_currency(&raw.exchange_to, "Exchange To").map_err(&invalid)?;
    let exchange_rate =
        parse_optional_decimal(&raw.exchange_rate, "Exchange Rate").map_err(&invalid)?;
    let exchange_to_amount =
        parse_optional_decimal(&raw.exchange_to_amount, "Exchange To Amount").map_err(&invalid)?;

    let merchant = empty_to_none(&raw.merchant);
    let payer_name = empty_to_none(&raw.payer_name);
    let payee_name = empty_to_none(&raw.payee_name);

    let description = {
        let d = raw.description.trim();
        if !d.is_empty() {
            d.to_string()
        } else if let Some(p) = payee_name.as_deref() {
            format!("To {p}")
        } else if let Some(p) = payer_name.as_deref() {
            format!("From {p}")
        } else {
            String::new()
        }
    };

    Ok(WiseRow {
        transferwise_id: raw.transferwise_id.trim().to_string(),
        datetime_rfc3339,
        details_type,
        amount,
        currency,
        description,
        running_balance,
        exchange_from,
        exchange_to,
        exchange_rate,
        exchange_to_amount,
        merchant,
        payee_name,
        csv_row_num: row_num,
    })
}

fn empty_to_none(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

fn parse_currency(s: &str, field: &str) -> Result<Currency, String> {
    let t = s.trim();
    t.parse::<Currency>()
        .map_err(|_| format!("unsupported {field} {t:?}"))
}

fn parse_optional_currency(s: &str, field: &str) -> Result<Option<Currency>, String> {
    let t = s.trim();
    if t.is_empty() {
        return Ok(None);
    }
    Ok(Some(parse_currency(t, field)?))
}

fn parse_optional_decimal(s: &str, field: &str) -> Result<Option<Decimal>, String> {
    let t = s.trim();
    if t.is_empty() {
        return Ok(None);
    }
    t.parse::<Decimal>()
        .map(Some)
        .map_err(|e| format!("bad {field} {t:?}: {e}"))
}

impl WiseRow {
    pub(crate) fn to_pending(&self, account_id: AccountId) -> PendingInsert {
        let mut h = Sha256::new();
        h.update(self.transferwise_id.as_bytes());
        h.update(b"|");
        h.update(self.datetime_rfc3339.as_bytes());
        h.update(b"|");
        h.update(self.details_type.as_str().as_bytes());
        h.update(b"|");
        h.update(self.currency.code().as_bytes());
        h.update(b"|");
        h.update(self.amount.to_string().as_bytes());
        h.update(b"|");
        h.update(self.running_balance.to_string().as_bytes());
        h.update(b"|");
        h.update(
            self.exchange_from
                .map(|c| c.code())
                .unwrap_or("")
                .as_bytes(),
        );
        h.update(b"|");
        h.update(self.exchange_to.map(|c| c.code()).unwrap_or("").as_bytes());
        h.update(b"|");
        h.update(
            self.exchange_to_amount
                .map(|a| a.to_string())
                .unwrap_or_default()
                .as_bytes(),
        );
        let hash = format!("{:x}", h.finalize());

        let memo = self.details_type.as_str().to_string();

        PendingInsert {
            account_id,
            posted_at_rfc3339: self.datetime_rfc3339.clone(),
            amount: self.amount,
            currency: self.currency,
            description_raw: self.description.clone(),
            merchant: self.merchant.clone(),
            memo,
            category_id: None,
            source_row_hash: hash,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("../../tests/fixtures/wise_sample.csv");
    const USD_FIXTURE: &str = include_str!("../../tests/fixtures/wise_usd_sample.csv");

    #[test]
    fn parses_fixture_rows() {
        let rows = parse_csv(FIXTURE.as_bytes()).unwrap();
        assert_eq!(rows.len(), 5);
        // After sorting ascending, the 2026-03-05 DEPOSIT is first.
        assert_eq!(rows[0].details_type, DetailsType::Deposit);
        assert_eq!(rows[0].amount, Decimal::new(10000, 2));
        assert_eq!(rows[0].running_balance, Decimal::new(10000, 2));
        assert_eq!(rows[0].currency, Currency::Cad);
    }

    #[test]
    fn amounts_and_running_balance_pass_through_signed() {
        let rows = parse_csv(FIXTURE.as_bytes()).unwrap();
        let transfer = rows
            .iter()
            .find(|r| r.details_type == DetailsType::Transfer)
            .unwrap();
        assert_eq!(transfer.amount, Decimal::new(-5000, 2));
        let last = rows.last().unwrap();
        // Last row ascending is the CARD refund on 2026-03-15.
        assert_eq!(last.details_type, DetailsType::Card);
        assert_eq!(last.amount, Decimal::new(500, 2));
    }

    #[test]
    fn conversion_row_captures_exchange_fields() {
        let rows = parse_csv(FIXTURE.as_bytes()).unwrap();
        let conv = rows
            .iter()
            .find(|r| r.details_type == DetailsType::Conversion)
            .unwrap();
        assert_eq!(conv.exchange_from, Some(Currency::Cad));
        assert_eq!(conv.exchange_to, Some(Currency::Usd));
        assert_eq!(conv.exchange_rate, Some("0.75000".parse().unwrap()));
        assert_eq!(conv.exchange_to_amount, Some(Decimal::new(750, 2)));
    }

    #[test]
    fn details_type_round_trips_through_as_str() {
        for t in [
            DetailsType::Card,
            DetailsType::Conversion,
            DetailsType::Deposit,
            DetailsType::MoneyAdded,
            DetailsType::Transfer,
        ] {
            assert_eq!(DetailsType::parse(t.as_str()), Some(t));
        }
    }

    #[test]
    fn to_pending_hashes_differ_across_key_fields() {
        let rows = parse_csv(FIXTURE.as_bytes()).unwrap();
        let base = rows[0].to_pending(AccountId(1)).source_row_hash;

        let mut diff = rows[0].clone();
        diff.amount = Decimal::new(9999, 2);
        // mutate the running_balance in lockstep so we don't accidentally
        // retrigger reconciliation when checking the hash alone
        diff.running_balance += Decimal::new(9999, 2) - rows[0].amount;
        assert_ne!(base, diff.to_pending(AccountId(1)).source_row_hash);

        let mut diff = rows[0].clone();
        diff.currency = Currency::Usd;
        assert_ne!(base, diff.to_pending(AccountId(1)).source_row_hash);

        let mut diff = rows[0].clone();
        diff.transferwise_id = "OTHER-ID".into();
        assert_ne!(base, diff.to_pending(AccountId(1)).source_row_hash);

        let mut diff = rows[0].clone();
        diff.details_type = DetailsType::Transfer;
        assert_ne!(base, diff.to_pending(AccountId(1)).source_row_hash);
    }

    #[test]
    fn reconciliation_fails_when_running_balance_is_tampered() {
        // Mutate the second-oldest row's Running Balance so the ledger
        // doesn't advance correctly from the DEPOSIT before it.
        let tampered = FIXTURE.replace("87.66", "99.99");
        let err = parse_csv(tampered.as_bytes()).unwrap_err();
        match err {
            ImportError::InvalidRow { reason, .. } => {
                assert!(reason.contains("running balance"), "got {reason}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn reconciliation_accepts_single_row_file() {
        let only = "\"TransferWise ID\",Date,\"Date Time\",Amount,Currency,Description,\"Payment Reference\",\"Running Balance\",\"Exchange From\",\"Exchange To\",\"Exchange Rate\",\"Payer Name\",\"Payee Name\",\"Payee Account Number\",Merchant,\"Card Last Four Digits\",\"Card Holder Full Name\",Attachment,Note,\"Total fees\",\"Exchange To Amount\",\"Transaction Type\",\"Transaction Details Type\"\n\
             TRANSFER-9001,05-03-2026,\"05-03-2026 08:00:00.000\",42.00,CAD,\"Received money\",,42.00,,,,\"TESTER\",,,,,,,,0.00,,CREDIT,DEPOSIT\n";
        let rows = parse_csv(only.as_bytes()).unwrap();
        assert_eq!(rows.len(), 1);
    }

    #[test]
    fn rejects_unknown_details_type() {
        let bad =
            "\"TransferWise ID\",Date,\"Date Time\",Amount,Currency,Description,\"Payment Reference\",\"Running Balance\",\"Exchange From\",\"Exchange To\",\"Exchange Rate\",\"Payer Name\",\"Payee Name\",\"Payee Account Number\",Merchant,\"Card Last Four Digits\",\"Card Holder Full Name\",Attachment,Note,\"Total fees\",\"Exchange To Amount\",\"Transaction Type\",\"Transaction Details Type\"\n\
             X-1,05-03-2026,\"05-03-2026 08:00:00.000\",1.00,CAD,\"X\",,1.00,,,,,,,,,,,,0.00,,CREDIT,MYSTERY\n";
        let err = parse_csv(bad.as_bytes()).unwrap_err();
        match err {
            ImportError::InvalidRow { reason, .. } => {
                assert!(reason.contains("MYSTERY"), "got {reason}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn parses_usd_fixture() {
        let rows = parse_csv(USD_FIXTURE.as_bytes()).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.currency == Currency::Usd));
    }
}
