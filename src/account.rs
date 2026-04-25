use serde::{Deserialize, Serialize};
use strum::{Display, EnumString};
use time::OffsetDateTime;

use crate::money::Currency;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AccountId(pub i64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Display, EnumString)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum AccountKind {
    Checking,
    Savings,
    CreditCard,
    Brokerage,
    Cash,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Account {
    pub id: AccountId,
    pub name: String,
    pub institution: String,
    pub kind: AccountKind,
    pub currency: Currency,
    pub opened_at: Option<OffsetDateTime>,
    pub closed_at: Option<OffsetDateTime>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_kind_serializes_snake_case() {
        assert_eq!(
            serde_json::to_string(&AccountKind::CreditCard).unwrap(),
            "\"credit_card\""
        );
        let back: AccountKind = serde_json::from_str("\"brokerage\"").unwrap();
        assert!(matches!(back, AccountKind::Brokerage));
    }

    #[test]
    fn account_kind_from_str_roundtrip() {
        for kind in [
            AccountKind::Checking,
            AccountKind::Savings,
            AccountKind::CreditCard,
            AccountKind::Brokerage,
            AccountKind::Cash,
        ] {
            let s = kind.to_string();
            let parsed: AccountKind = s.parse().unwrap();
            assert_eq!(parsed, kind);
        }
    }

    #[test]
    fn account_kind_from_str_rejects_unknown() {
        assert!("crypto".parse::<AccountKind>().is_err());
        // Strum is case-sensitive by default, which matches what we want: the
        // DB stores lowercase and we don't want silent coercion.
        assert!("Checking".parse::<AccountKind>().is_err());
    }

    #[test]
    fn account_roundtrip() {
        let a = Account {
            id: AccountId(42),
            name: "Main".into(),
            institution: "CIBC".into(),
            kind: AccountKind::Checking,
            currency: Currency::Cad,
            opened_at: None,
            closed_at: None,
        };
        let s = serde_json::to_string(&a).unwrap();
        let back: Account = serde_json::from_str(&s).unwrap();
        assert_eq!(back.id.0, 42);
        assert_eq!(back.name, "Main");
        assert_eq!(back.currency.code(), "CAD");
        assert!(matches!(back.kind, AccountKind::Checking));
    }
}
