use serde::{Deserialize, Serialize};
use strum::{Display, EnumString};
use time::OffsetDateTime;

use crate::money::Currency;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AccountId(pub i64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Display, EnumString)]
pub enum AccountKind {
    Cash,
    CreditCard,
    Brokerage,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Account {
    pub id: AccountId,
    pub name: String,
    pub institution: String,
    pub kind: AccountKind,
    pub currency: Currency,
    /// When true, transactions on this account may carry a currency other
    /// than `currency`. Enables multi-currency products like Wise that hold
    /// CAD + USD + EUR pockets under one logical account. Single-currency
    /// imports (Rogers, CIBC, Wealthsimple) leave this false and keep the
    /// hard check that rejects off-currency rows at import time.
    pub multi_currency: bool,
    pub opened_at: Option<OffsetDateTime>,
    pub closed_at: Option<OffsetDateTime>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_kind_serializes_pascal_case() {
        assert_eq!(
            serde_json::to_string(&AccountKind::CreditCard).unwrap(),
            "\"CreditCard\""
        );
        let back: AccountKind = serde_json::from_str("\"Brokerage\"").unwrap();
        assert!(matches!(back, AccountKind::Brokerage));
    }

    #[test]
    fn account_kind_from_str_roundtrip() {
        for kind in [
            AccountKind::Cash,
            AccountKind::CreditCard,
            AccountKind::Brokerage,
        ] {
            let s = kind.to_string();
            let parsed: AccountKind = s.parse().unwrap();
            assert_eq!(parsed, kind);
        }
    }

    #[test]
    fn account_kind_from_str_rejects_unknown() {
        assert!("crypto".parse::<AccountKind>().is_err());
        // Strum is case-sensitive by default: the DB stores the exact
        // PascalCase spelling and we don't want silent coercion.
        assert!("cash".parse::<AccountKind>().is_err());
        assert!("credit_card".parse::<AccountKind>().is_err());
    }

    #[test]
    fn account_roundtrip() {
        let a = Account {
            id: AccountId(42),
            name: "Main".into(),
            institution: "CIBC".into(),
            kind: AccountKind::Cash,
            currency: Currency::Cad,
            multi_currency: false,
            opened_at: None,
            closed_at: None,
        };
        let s = serde_json::to_string(&a).unwrap();
        let back: Account = serde_json::from_str(&s).unwrap();
        assert_eq!(back.id.0, 42);
        assert_eq!(back.name, "Main");
        assert_eq!(back.currency.code(), "CAD");
        assert!(matches!(back.kind, AccountKind::Cash));
    }
}
