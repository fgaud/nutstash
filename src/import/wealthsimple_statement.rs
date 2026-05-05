//! Wealthsimple monthly statement CSV importer.
//!
//! Used by Wealthsimple's Cash, Investment (Non-Registered / RESP / RRSP /
//! Crypto), and USD HISA products. The 6-column CSV shape is the same
//! across all of them:
//!
//! ```text
//! "date","transaction","description","amount","balance","currency"
//! ```
//!
//! This is deliberately distinct from the credit-card export in
//! `wealthsimple.rs` (columns `transaction_date,post_date,type,details,…`).
//! They share an institution but not a shape, so the two importers stay
//! separate.
//!
//! `transaction` is a closed enum of 20 codes observed across the real
//! exports. Amounts are pre-signed from Wealthsimple's perspective —
//! debits negative, credits positive, and three codes (`LOAN`, `RECALL`,
//! `STKDIS`) always zero — so no sign derivation is needed. A running
//! `balance` on every row lets us reconcile `balance[i] - balance[i-1]
//! == amount[i]` before any DB write, the same trick `wise.rs` and
//! `cibc_chequing_pdf.rs` use.

use std::io::Read;

use rust_decimal::Decimal;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use time::macros::format_description;
use time::Date;

use super::{ImportError, PendingInsert};
use crate::account::AccountId;
use crate::category::CategoryId;
use crate::money::Currency;

/// One row of a Wealthsimple statement CSV. `amount` is already correctly
/// signed; `balance` is the running balance *after* this row posts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatementRow {
    pub date: Date,
    pub code: TxnCode,
    pub description: String,
    pub amount: Decimal,
    pub balance: Decimal,
    pub currency: Currency,
    /// Disambiguates legitimate same-day repeats of an identical
    /// `(date, code, description, amount)` — e.g. two `STKDIS` rows on
    /// the same day (one for the outgoing ticker, one for the incoming),
    /// or two dividend payments to the same ETF. Without this they'd
    /// collide on `source_row_hash`.
    pub occurrence: u32,
}

/// Transaction code from the `transaction` column. Closed enum so a new
/// code in a future export rejects with a row number and a reason instead
/// of being silently misclassified.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TxnCode {
    // Always-positive (cash in) codes.
    Cont,
    Div,
    Eft,
    FplInt,
    Giveaway,
    Grant,
    Int,
    MoneyMovementIn,
    Refund,
    Sell,
    TrfIntf,
    // Always-negative (cash out) codes.
    AftOut,
    Buy,
    EftOut,
    TrfOut,
    TrfOutTf,
    Wd,
    // Always-zero notification codes (securities lending + in-kind share
    // reclass). We keep these rows so the account history stays complete;
    // they don't affect running balance because the balance stays put
    // across them.
    Loan,
    Recall,
    StkDis,
}

impl TxnCode {
    /// The exact literal Wealthsimple writes in the `transaction` column.
    /// Folded into both `memo` and `source_row_hash`, so any rename here
    /// would change dedup hashes of already-imported rows.
    pub fn as_str(self) -> &'static str {
        match self {
            TxnCode::Cont => "CONT",
            TxnCode::Div => "DIV",
            TxnCode::Eft => "EFT",
            TxnCode::FplInt => "FPLINT",
            TxnCode::Giveaway => "GIVEAWAY",
            TxnCode::Grant => "GRANT",
            TxnCode::Int => "INT",
            TxnCode::MoneyMovementIn => "MONEY_MOVEMENT_IN",
            TxnCode::Refund => "REFUND",
            TxnCode::Sell => "SELL",
            TxnCode::TrfIntf => "TRFINTF",
            TxnCode::AftOut => "AFT_OUT",
            TxnCode::Buy => "BUY",
            TxnCode::EftOut => "EFTOUT",
            TxnCode::TrfOut => "TRFOUT",
            TxnCode::TrfOutTf => "TRFOUTTF",
            TxnCode::Wd => "WD",
            TxnCode::Loan => "LOAN",
            TxnCode::Recall => "RECALL",
            TxnCode::StkDis => "STKDIS",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "CONT" => TxnCode::Cont,
            "DIV" => TxnCode::Div,
            "EFT" => TxnCode::Eft,
            "FPLINT" => TxnCode::FplInt,
            "GIVEAWAY" => TxnCode::Giveaway,
            "GRANT" => TxnCode::Grant,
            "INT" => TxnCode::Int,
            "MONEY_MOVEMENT_IN" => TxnCode::MoneyMovementIn,
            "REFUND" => TxnCode::Refund,
            "SELL" => TxnCode::Sell,
            "TRFINTF" => TxnCode::TrfIntf,
            "AFT_OUT" => TxnCode::AftOut,
            "BUY" => TxnCode::Buy,
            "EFTOUT" => TxnCode::EftOut,
            "TRFOUT" => TxnCode::TrfOut,
            "TRFOUTTF" => TxnCode::TrfOutTf,
            "WD" => TxnCode::Wd,
            "LOAN" => TxnCode::Loan,
            "RECALL" => TxnCode::Recall,
            "STKDIS" => TxnCode::StkDis,
            _ => return None,
        })
    }

    /// Which auto-category root this code routes to. `Interest` covers
    /// literal interest (`INT`, `FPLINT`) and investment dividends (`DIV`);
    /// `Rewards` covers promos / grants / fee refunds. Everything else is
    /// left for the user to classify — in particular `BUY`/`SELL`/`CONT`
    /// are investment mechanics and transfers, not income or spending.
    fn auto_category(self) -> Option<AutoCategory> {
        match self {
            TxnCode::Int | TxnCode::FplInt | TxnCode::Div => Some(AutoCategory::Interest),
            TxnCode::Giveaway | TxnCode::Grant | TxnCode::Refund => Some(AutoCategory::Rewards),
            _ => None,
        }
    }
}

/// Intermediate tag resolved to a category id by the importer once it's
/// looked up the seeded roots. Separate from `TxnCode` so the hash-stable
/// enum doesn't need to know about DB state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutoCategory {
    Interest,
    Rewards,
}

#[derive(Debug, Deserialize)]
struct RawRow {
    date: String,
    transaction: String,
    description: String,
    amount: String,
    balance: String,
    currency: String,
}

pub fn parse_csv<R: Read>(reader: R) -> Result<Vec<StatementRow>, ImportError> {
    let mut rdr = csv::ReaderBuilder::new()
        .has_headers(true)
        .flexible(false)
        .from_reader(reader);

    let mut out: Vec<StatementRow> = Vec::new();
    for (i, rec) in rdr.deserialize::<RawRow>().enumerate() {
        let raw = rec?;
        let row_num = i + 2; // 1-based + header
                             // Wealthsimple always appends a trailing all-empty row. Drop it
                             // rather than surfacing "bad date ''" errors to the user.
        if raw.date.trim().is_empty()
            && raw.transaction.trim().is_empty()
            && raw.description.trim().is_empty()
            && raw.amount.trim().is_empty()
            && raw.balance.trim().is_empty()
            && raw.currency.trim().is_empty()
        {
            continue;
        }
        out.push(normalize(raw, row_num)?);
    }

    // Real-world Wealthsimple statements vary in ordering: some exports
    // are newest-first, some are oldest-first, and — confirmed on the
    // 2024-07 Family Checking export — some correctly sort days
    // ascending but present rows within a single date in an order that
    // doesn't chain by balance (e.g. an `EFT` that ends at 10108.77
    // listed before the `TRFINTF` that funded the 108.77 starting
    // balance). Sort stable by date to normalize the inter-day axis,
    // then repair intra-day order by walking the balance chain
    // (`row.balance - row.amount` is the starting balance; follow the
    // row whose starting balance equals the running balance). Repair
    // is best-effort — if a group can't be chained we leave it as-is
    // and let `reconcile_running_balance` surface a clean error.
    out.sort_by_key(|r| r.date);
    repair_intraday_chain(&mut out);
    reconcile_running_balance(&out)?;

    assign_occurrences(&mut out);
    Ok(out)
}

fn normalize(raw: RawRow, row_num: usize) -> Result<StatementRow, ImportError> {
    let invalid = |reason: String| ImportError::InvalidRow {
        row: row_num,
        reason,
    };
    let date_fmt = format_description!("[year]-[month]-[day]");
    let date = Date::parse(raw.date.trim(), date_fmt)
        .map_err(|e| invalid(format!("bad date {:?}: {e}", raw.date)))?;
    let code = TxnCode::parse(raw.transaction.trim()).ok_or_else(|| {
        invalid(format!(
            "unknown transaction code {:?}; update the TxnCode enum if Wealthsimple added a new one",
            raw.transaction
        ))
    })?;
    let amount: Decimal = raw
        .amount
        .trim()
        .parse()
        .map_err(|e| invalid(format!("bad amount {:?}: {e}", raw.amount)))?;
    let balance: Decimal = raw
        .balance
        .trim()
        .parse()
        .map_err(|e| invalid(format!("bad balance {:?}: {e}", raw.balance)))?;
    let currency: Currency = raw
        .currency
        .trim()
        .parse()
        .map_err(|_| invalid(format!("unsupported currency {:?}", raw.currency)))?;

    Ok(StatementRow {
        date,
        code,
        description: raw.description.trim().to_string(),
        amount,
        balance,
        currency,
        occurrence: 0,
    })
}

/// Repairs intra-day ordering by walking the running-balance chain.
///
/// Wealthsimple's 2024-07 Family Checking export — and presumably
/// others — sorts days ascending but doesn't guarantee the rows within
/// a single date are listed in balance-chain order (seen: an `EFT`
/// ending at 10108.77 listed before the `TRFINTF` that started at 0
/// and left balance at 108.77). Rows are grouped by date; within each
/// group we greedily pick the row whose starting balance
/// (`balance - amount`) equals the running balance, swap it into
/// place, and advance. The first group has no predecessor, so its
/// entry point is the one starting balance in the group that doesn't
/// appear as any row's ending balance (if unique); otherwise the
/// group is left alone and `reconcile_running_balance` surfaces an
/// error.
fn repair_intraday_chain(rows: &mut [StatementRow]) {
    use std::collections::HashMap;
    if rows.is_empty() {
        return;
    }
    let mut i = 0;
    let mut prev_balance: Option<Decimal> = None;
    while i < rows.len() {
        let mut j = i + 1;
        while j < rows.len() && rows[j].date == rows[i].date {
            j += 1;
        }
        // Single-row group: nothing to reorder; advance the chain.
        if j - i == 1 {
            prev_balance = Some(rows[i].balance);
            i = j;
            continue;
        }
        let starting = match prev_balance {
            Some(p) => p,
            None => {
                let mut ends: HashMap<Decimal, usize> = HashMap::new();
                for r in &rows[i..j] {
                    *ends.entry(r.balance).or_insert(0) += 1;
                }
                let mut candidates: Vec<Decimal> = rows[i..j]
                    .iter()
                    .map(|r| r.balance - r.amount)
                    .filter(|s| !ends.contains_key(s))
                    .collect();
                candidates.sort();
                candidates.dedup();
                if candidates.len() == 1 {
                    candidates[0]
                } else {
                    // Ambiguous — leave group order as-is.
                    prev_balance = Some(rows[j - 1].balance);
                    i = j;
                    continue;
                }
            }
        };
        let mut running = starting;
        let mut k = i;
        while k < j {
            if let Some(m) = (k..j).find(|&m| rows[m].balance - rows[m].amount == running) {
                rows.swap(k, m);
                running = rows[k].balance;
                k += 1;
            } else {
                break;
            }
        }
        prev_balance = Some(rows[j - 1].balance);
        i = j;
    }
}

/// `balance[i] - balance[i-1] == amount[i]` for every pair. Skips the
/// first row (no predecessor). Zero-amount rows (`LOAN`, `RECALL`,
/// `STKDIS`) satisfy the check trivially because balance stays put.
fn reconcile_running_balance(rows: &[StatementRow]) -> Result<(), ImportError> {
    for i in 1..rows.len() {
        let delta = rows[i].balance - rows[i - 1].balance;
        if delta != rows[i].amount {
            return Err(ImportError::InvalidRow {
                row: i + 2, // 1-based + header; row[i] is CSV line i+2
                reason: format!(
                    "running balance does not advance by amount: \
                     {} -> {} (delta {}) but amount is {}",
                    rows[i - 1].balance,
                    rows[i].balance,
                    delta,
                    rows[i].amount,
                ),
            });
        }
    }
    Ok(())
}

fn assign_occurrences(rows: &mut [StatementRow]) {
    use std::collections::HashMap;
    let mut seen: HashMap<(Date, TxnCode, String, Decimal), u32> = HashMap::new();
    for r in rows.iter_mut() {
        let key = (r.date, r.code, r.description.clone(), r.amount);
        let slot = seen.entry(key).or_insert(0);
        r.occurrence = *slot;
        *slot += 1;
    }
}

/// Category ids resolved from the `categories` table at import time. When
/// a root doesn't exist (user deleted it) the corresponding auto-tag
/// becomes `None` and the row lands uncategorized — matches EQ Bank's
/// behavior.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct AutoCategoryIds {
    pub interest: Option<CategoryId>,
    pub rewards: Option<CategoryId>,
}

impl AutoCategoryIds {
    fn resolve(&self, code: TxnCode) -> Option<CategoryId> {
        match code.auto_category()? {
            AutoCategory::Interest => self.interest,
            AutoCategory::Rewards => self.rewards,
        }
    }
}

impl StatementRow {
    pub(crate) fn to_pending(&self, account_id: AccountId, auto: AutoCategoryIds) -> PendingInsert {
        let mut h = Sha256::new();
        // Hash-domain separator: a statement row must never collide with
        // a credit-card row (different importer, different column shape).
        h.update(b"wealthsimple_statement|");
        h.update(self.date.to_string().as_bytes());
        h.update(b"|");
        h.update(self.code.as_str().as_bytes());
        h.update(b"|");
        h.update(self.description.as_bytes());
        h.update(b"|");
        h.update(self.amount.to_string().as_bytes());
        h.update(b"|");
        // Currency in the hash so accidentally re-importing the same file
        // into a wrong-currency sibling account doesn't silently dedup
        // against the original.
        h.update(self.currency.code().as_bytes());
        if self.occurrence > 0 {
            h.update(b"|");
            h.update(self.occurrence.to_string().as_bytes());
        }
        let hash = format!("{:x}", h.finalize());

        PendingInsert {
            account_id,
            posted_at_rfc3339: format!("{}T00:00:00Z", self.date),
            amount: self.amount,
            currency: self.currency,
            description_raw: self.description.clone(),
            merchant: None,
            memo: self.code.as_str().to_string(),
            category_id: auto.resolve(self.code),
            source_row_hash: hash,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::date;

    const CASH_FIXTURE: &str =
        include_str!("../../tests/fixtures/wealthsimple_statement_cad_cash_sample.csv");
    const BROKERAGE_FIXTURE: &str =
        include_str!("../../tests/fixtures/wealthsimple_statement_cad_brokerage_sample.csv");
    const USD_FIXTURE: &str =
        include_str!("../../tests/fixtures/wealthsimple_statement_usd_sample.csv");

    #[test]
    fn parses_fixture_rows() {
        let rows = parse_csv(CASH_FIXTURE.as_bytes()).unwrap();
        assert_eq!(rows.len(), 6);
        let r0 = &rows[0];
        assert_eq!(r0.date, date!(2026 - 03 - 01));
        assert_eq!(r0.code, TxnCode::Eft);
        assert_eq!(r0.amount, Decimal::new(100000, 2));
        assert_eq!(r0.balance, Decimal::new(100000, 2));
        assert_eq!(r0.currency, Currency::Cad);
    }

    #[test]
    fn amounts_pass_through_signed() {
        let rows = parse_csv(BROKERAGE_FIXTURE.as_bytes()).unwrap();
        let buy = rows.iter().find(|r| r.code == TxnCode::Buy).unwrap();
        assert!(buy.amount.is_sign_negative());
        let wd = rows.iter().find(|r| r.code == TxnCode::Wd).unwrap();
        assert!(wd.amount.is_sign_negative());
        let sell = rows.iter().find(|r| r.code == TxnCode::Sell).unwrap();
        assert!(sell.amount.is_sign_positive());
        let div = rows.iter().find(|r| r.code == TxnCode::Div).unwrap();
        assert!(div.amount.is_sign_positive());
        for code in [TxnCode::Loan, TxnCode::Recall, TxnCode::StkDis] {
            let r = rows.iter().find(|r| r.code == code).unwrap();
            assert_eq!(r.amount, Decimal::ZERO, "{code:?} must be zero");
        }
    }

    #[test]
    fn txncode_round_trips_through_as_str() {
        for t in [
            TxnCode::Cont,
            TxnCode::Div,
            TxnCode::Eft,
            TxnCode::FplInt,
            TxnCode::Giveaway,
            TxnCode::Grant,
            TxnCode::Int,
            TxnCode::MoneyMovementIn,
            TxnCode::Refund,
            TxnCode::Sell,
            TxnCode::TrfIntf,
            TxnCode::AftOut,
            TxnCode::Buy,
            TxnCode::EftOut,
            TxnCode::TrfOut,
            TxnCode::TrfOutTf,
            TxnCode::Wd,
            TxnCode::Loan,
            TxnCode::Recall,
            TxnCode::StkDis,
        ] {
            assert_eq!(TxnCode::parse(t.as_str()), Some(t));
        }
    }

    #[test]
    fn unknown_code_is_rejected() {
        let bad = "\"date\",\"transaction\",\"description\",\"amount\",\"balance\",\"currency\"\n\
                   \"2026-03-15\",\"WEIRD\",\"test\",\"1.00\",\"1.00\",\"CAD\"\n";
        let err = parse_csv(bad.as_bytes()).unwrap_err();
        match err {
            ImportError::InvalidRow { row, reason } => {
                assert_eq!(row, 2);
                assert!(reason.contains("WEIRD"), "got {reason}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn running_balance_mismatch_rejects_file() {
        // Second row's balance should be 500.00 but we tamper it to
        // 600.00 — delta (500) != amount (-500).
        let bad = "\"date\",\"transaction\",\"description\",\"amount\",\"balance\",\"currency\"\n\
                   \"2026-03-01\",\"EFT\",\"deposit\",\"1000.00\",\"1000.00\",\"CAD\"\n\
                   \"2026-03-05\",\"AFT_OUT\",\"rent\",\"-500.00\",\"600.00\",\"CAD\"\n";
        let err = parse_csv(bad.as_bytes()).unwrap_err();
        match err {
            ImportError::InvalidRow { row, reason } => {
                assert_eq!(row, 3);
                assert!(
                    reason.contains("running balance"),
                    "reason must name the check: {reason}"
                );
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn newest_first_csv_is_normalized_before_reconcile() {
        // Real-world Wealthsimple monthly statements are exported with
        // rows in reverse chronological order (newest on top). The
        // reconciler walks balance deltas forward, so a newest-first
        // file would fail unless we flip it on parse.
        let newest_first =
            "\"date\",\"transaction\",\"description\",\"amount\",\"balance\",\"currency\"\n\
             \"2026-03-05\",\"AFT_OUT\",\"rent\",\"-500.00\",\"500.00\",\"CAD\"\n\
             \"2026-03-01\",\"EFT\",\"deposit\",\"1000.00\",\"1000.00\",\"CAD\"\n";
        let rows = parse_csv(newest_first.as_bytes()).expect("must reconcile after flip");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].date, date!(2026 - 03 - 01));
        assert_eq!(rows[1].date, date!(2026 - 03 - 05));
    }

    #[test]
    fn intra_day_rows_are_reordered_by_balance_chain() {
        // Regression: the 2024-07 Family Checking export had two
        // rows on 2024-07-11 listed in an order that doesn't chain
        // by balance — an EFT ending at 10108.77 listed before the
        // TRFINTF that started at 0 and ended at 108.77. Parsing
        // must reorder the two so TRFINTF comes first, or the
        // running-balance check fails.
        let csv = "\"date\",\"transaction\",\"description\",\"amount\",\"balance\",\"currency\"\n\
             \"2024-07-11\",\"EFT\",\"deposit\",\"10000.0\",\"10108.77\",\"CAD\"\n\
             \"2024-07-11\",\"TRFINTF\",\"transfer in\",\"108.77\",\"108.77\",\"CAD\"\n\
             \"2024-07-30\",\"AFT_OUT\",\"debit\",\"-2105.87\",\"8002.90\",\"CAD\"\n";
        let rows = parse_csv(csv.as_bytes()).expect("must reconcile after intra-day repair");
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].code, TxnCode::TrfIntf);
        assert_eq!(rows[1].code, TxnCode::Eft);
        assert_eq!(rows[2].code, TxnCode::AftOut);
    }

    #[test]
    fn trailing_blank_row_is_skipped() {
        // Fixture already ends with "" * 6 — if that triggered the bad-
        // date path, parses_fixture_rows would fail. Re-assert explicitly
        // so a future parser regression shows up loudly here.
        let rows = parse_csv(CASH_FIXTURE.as_bytes()).unwrap();
        assert_eq!(rows.len(), 6);
    }

    #[test]
    fn to_pending_is_deterministic_and_mixes_currency_into_hash() {
        let rows = parse_csv(CASH_FIXTURE.as_bytes()).unwrap();
        let base = rows[0].to_pending(AccountId(1), AutoCategoryIds::default());
        let same = rows[0].to_pending(AccountId(1), AutoCategoryIds::default());
        assert_eq!(base, same);

        let mut flipped = rows[0].clone();
        flipped.currency = Currency::Usd;
        let other = flipped.to_pending(AccountId(1), AutoCategoryIds::default());
        assert_ne!(
            base.source_row_hash, other.source_row_hash,
            "currency must be part of the hash"
        );
    }

    #[test]
    fn repeated_same_day_rows_get_ascending_occurrence() {
        // Two STKDIS rows on the same day with different descriptions
        // (the negative-leg and positive-leg of a share-class rename)
        // already differ by description — the true collision risk is
        // two truly identical rows, which we synthesize here.
        let csv = "\"date\",\"transaction\",\"description\",\"amount\",\"balance\",\"currency\"\n\
                   \"2026-03-15\",\"DIV\",\"TEST ETF\",\"5.00\",\"5.00\",\"CAD\"\n\
                   \"2026-03-15\",\"DIV\",\"TEST ETF\",\"5.00\",\"10.00\",\"CAD\"\n";
        let rows = parse_csv(csv.as_bytes()).unwrap();
        assert_eq!(rows[0].occurrence, 0);
        assert_eq!(rows[1].occurrence, 1);

        let h0 = rows[0]
            .to_pending(AccountId(1), AutoCategoryIds::default())
            .source_row_hash;
        let h1 = rows[1]
            .to_pending(AccountId(1), AutoCategoryIds::default())
            .source_row_hash;
        assert_ne!(h0, h1);
    }

    #[test]
    fn hash_changes_when_key_fields_change() {
        let rows = parse_csv(CASH_FIXTURE.as_bytes()).unwrap();
        let base = rows[0]
            .to_pending(AccountId(1), AutoCategoryIds::default())
            .source_row_hash;

        for mutate in [
            |r: &mut StatementRow| r.date = date!(2099 - 01 - 01),
            |r: &mut StatementRow| r.code = TxnCode::Int,
            |r: &mut StatementRow| r.description = "OTHER".into(),
            |r: &mut StatementRow| r.amount = Decimal::new(999999, 2),
        ] {
            let mut diff = rows[0].clone();
            mutate(&mut diff);
            assert_ne!(
                base,
                diff.to_pending(AccountId(1), AutoCategoryIds::default())
                    .source_row_hash
            );
        }
    }

    #[test]
    fn auto_category_for_interest_and_dividend_codes() {
        let auto = AutoCategoryIds {
            interest: Some(CategoryId(7)),
            rewards: Some(CategoryId(8)),
        };
        assert_eq!(auto.resolve(TxnCode::Int), Some(CategoryId(7)));
        assert_eq!(auto.resolve(TxnCode::Div), Some(CategoryId(7)));
        assert_eq!(auto.resolve(TxnCode::FplInt), Some(CategoryId(7)));
        assert_eq!(auto.resolve(TxnCode::Grant), Some(CategoryId(8)));
        assert_eq!(auto.resolve(TxnCode::Giveaway), Some(CategoryId(8)));
        assert_eq!(auto.resolve(TxnCode::Refund), Some(CategoryId(8)));
        // Non-tagged codes.
        for code in [
            TxnCode::Buy,
            TxnCode::Sell,
            TxnCode::Cont,
            TxnCode::Eft,
            TxnCode::Loan,
            TxnCode::Recall,
            TxnCode::StkDis,
            TxnCode::Wd,
            TxnCode::MoneyMovementIn,
        ] {
            assert_eq!(auto.resolve(code), None, "{code:?} must not auto-tag");
        }
    }

    #[test]
    fn category_id_is_not_part_of_hash() {
        let rows = parse_csv(CASH_FIXTURE.as_bytes()).unwrap();
        let without = rows[0]
            .to_pending(AccountId(1), AutoCategoryIds::default())
            .source_row_hash;
        let with = rows[0]
            .to_pending(
                AccountId(1),
                AutoCategoryIds {
                    interest: Some(CategoryId(99)),
                    rewards: Some(CategoryId(100)),
                },
            )
            .source_row_hash;
        assert_eq!(
            without, with,
            "auto-category must not enter the hash — reimports would otherwise diverge"
        );
    }

    #[test]
    fn usd_fixture_parses_with_usd_currency() {
        let rows = parse_csv(USD_FIXTURE.as_bytes()).unwrap();
        assert_eq!(rows.len(), 3);
        for r in &rows {
            assert_eq!(r.currency, Currency::Usd);
        }
    }
}
