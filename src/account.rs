use serde::{Deserialize, Serialize};
use strum::{Display, EnumString};
use time::OffsetDateTime;

use crate::import::ImportKind;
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

/// Closed list of supported institutions. The variant name is stored in
/// `accounts.institution` (via `as_str`), so renaming a variant would change
/// the DB representation — prefer a migration over a rename.
///
/// Institutions act as a profile: each one derives the account's default
/// currency, the multi-currency opt-in flag, and the set of account kinds
/// the institution actually issues. The web form uses these to keep the
/// user from creating, say, a Wise CreditCard or a Rogers brokerage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Display, EnumString)]
pub enum Institution {
    #[strum(serialize = "Rogers")]
    Rogers,
    #[serde(rename = "CIBC")]
    #[strum(serialize = "CIBC")]
    Cibc,
    #[strum(serialize = "Wealthsimple")]
    Wealthsimple,
    #[strum(serialize = "Wise")]
    Wise,
    /// Equitable Bank's online cash / HISA product.
    #[serde(rename = "EQBank")]
    #[strum(serialize = "EQBank")]
    EqBank,
}

impl Institution {
    pub const ALL: &'static [Institution] = &[
        Institution::Rogers,
        Institution::Cibc,
        Institution::Wealthsimple,
        Institution::Wise,
        Institution::EqBank,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Institution::Rogers => "Rogers",
            Institution::Cibc => "CIBC",
            Institution::Wealthsimple => "Wealthsimple",
            Institution::Wise => "Wise",
            Institution::EqBank => "EQBank",
        }
    }

    /// Default account currency for a new account at this institution. All
    /// four issuers today are CAD-denominated; Wise rows land in CAD/USD/EUR
    /// but the parent account's declared currency is still CAD.
    pub fn default_currency(self) -> Currency {
        Currency::Cad
    }

    /// Account kinds this institution actually issues. CIBC issues both a
    /// credit card and a chequing (cash) product, each with its own pair of
    /// importers — so the slice carries more than one element for CIBC.
    pub fn supported_kinds(self) -> &'static [AccountKind] {
        match self {
            Institution::Rogers => &[AccountKind::CreditCard],
            Institution::Cibc => &[AccountKind::CreditCard, AccountKind::Cash],
            Institution::Wealthsimple => &[AccountKind::CreditCard],
            Institution::Wise => &[AccountKind::Cash],
            Institution::EqBank => &[AccountKind::Cash],
        }
    }

    /// Whether this institution's accounts hold rows in currencies other than
    /// the account's declared `currency`. Wise is the only one today.
    pub fn is_multi_currency(self) -> bool {
        matches!(self, Institution::Wise)
    }

    /// Importers that can produce rows for an account with this institution
    /// and this kind. CIBC is the only institution today whose importer set
    /// varies by kind — chequing has its own CSV and PDF parsers distinct
    /// from the credit-card ones. For any (institution, kind) pair the
    /// institution doesn't issue, the slice is empty.
    pub fn supported_importers(self, kind: AccountKind) -> &'static [ImportKind] {
        match (self, kind) {
            (Institution::Rogers, AccountKind::CreditCard) => {
                &[ImportKind::RogersCsv, ImportKind::RogersPdf]
            }
            (Institution::Cibc, AccountKind::CreditCard) => {
                &[ImportKind::CibcCsv, ImportKind::CibcPdf]
            }
            (Institution::Cibc, AccountKind::Cash) => {
                &[ImportKind::CibcChequingCsv, ImportKind::CibcChequingPdf]
            }
            (Institution::Wealthsimple, AccountKind::CreditCard) => &[ImportKind::WealthsimpleCsv],
            (Institution::Wise, AccountKind::Cash) => &[ImportKind::WiseCsv],
            (Institution::EqBank, AccountKind::Cash) => &[ImportKind::EqBankPdf],
            _ => &[],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Account {
    pub id: AccountId,
    pub name: String,
    pub institution: Institution,
    pub kind: AccountKind,
    pub currency: Currency,
    /// When true, transactions on this account may carry a currency other
    /// than `currency`. Derived from `institution.is_multi_currency()` on
    /// create/update and persisted so reads don't need the institution
    /// profile in scope.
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
    fn institution_round_trips_through_as_str() {
        for inst in Institution::ALL {
            assert_eq!(inst.as_str().parse::<Institution>().unwrap(), *inst);
            assert_eq!(inst.to_string().parse::<Institution>().unwrap(), *inst);
        }
    }

    #[test]
    fn institution_profile_matches_expected_products() {
        assert_eq!(
            Institution::Rogers.supported_kinds(),
            &[AccountKind::CreditCard]
        );
        assert_eq!(Institution::Wise.supported_kinds(), &[AccountKind::Cash]);
        assert!(Institution::Wise.is_multi_currency());
        assert!(!Institution::Rogers.is_multi_currency());
        assert!(!Institution::Cibc.is_multi_currency());
        assert!(!Institution::Wealthsimple.is_multi_currency());
    }

    #[test]
    fn institution_from_str_rejects_legacy_aliases() {
        // `Rogers Bank` used to be the stored form; after migration 0008
        // the canonical stored form is `Rogers`. Parsing must be exact so
        // callers get a loud error if they're holding onto stale data.
        assert!("Rogers Bank".parse::<Institution>().is_err());
        assert!("rogers".parse::<Institution>().is_err());
        assert!("Questrade".parse::<Institution>().is_err());
    }

    #[test]
    fn account_roundtrip() {
        let a = Account {
            id: AccountId(42),
            name: "Main".into(),
            institution: Institution::Cibc,
            kind: AccountKind::CreditCard,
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
        assert_eq!(back.institution, Institution::Cibc);
        assert!(matches!(back.kind, AccountKind::CreditCard));
    }
}
