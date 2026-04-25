use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::account::AccountId;
use crate::category::CategoryId;
use crate::money::Money;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TransactionId(pub i64);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Transaction {
    pub id: TransactionId,
    pub account_id: AccountId,
    pub posted_at: OffsetDateTime,
    pub amount: Money,
    pub description_raw: String,
    pub merchant: Option<String>,
    pub category_id: Option<CategoryId>,
    pub memo: Option<String>,
    pub source_row_hash: Option<String>,
    pub created_at: OffsetDateTime,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::money::Currency;
    use rust_decimal::Decimal;
    use time::macros::datetime;

    #[test]
    fn transaction_roundtrip() {
        let t = Transaction {
            id: TransactionId(7),
            account_id: AccountId(1),
            posted_at: datetime!(2024-01-02 03:04:05 UTC),
            amount: Money::new(Decimal::new(-1234, 2), Currency::Cad),
            description_raw: "STARBUCKS #123".into(),
            merchant: Some("Starbucks".into()),
            category_id: Some(CategoryId(5)),
            memo: None,
            source_row_hash: Some("abc123".into()),
            created_at: datetime!(2024-01-03 00:00:00 UTC),
        };
        let s = serde_json::to_string(&t).unwrap();
        let back: Transaction = serde_json::from_str(&s).unwrap();
        assert_eq!(back.id.0, 7);
        assert_eq!(back.amount.amount, Decimal::new(-1234, 2));
        assert_eq!(back.merchant.as_deref(), Some("Starbucks"));
        assert_eq!(back.memo, None);
    }
}
