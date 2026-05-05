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
    Investment,
}

/// Tax-registration tag on a `Cash` or `Investment` account. `CreditCard`
/// accounts never carry a registration — the pairing invariant is enforced
/// in the DB with a CHECK and re-checked in Rust by
/// `repo::validate_registration` (so a bad pairing surfaces as
/// `StorageError::InvalidAccount` rather than a raw SQLite CHECK failure).
/// Strum serializes the three abbreviations in uppercase to match the DB
/// stored form; `NonRegistered` stays PascalCase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Display, EnumString)]
pub enum Registration {
    #[strum(serialize = "RRSP")]
    #[serde(rename = "RRSP")]
    Rrsp,
    #[strum(serialize = "TFSA")]
    #[serde(rename = "TFSA")]
    Tfsa,
    #[strum(serialize = "RESP")]
    #[serde(rename = "RESP")]
    Resp,
    NonRegistered,
}

impl Registration {
    pub const ALL: &'static [Registration] = &[
        Registration::Rrsp,
        Registration::Tfsa,
        Registration::Resp,
        Registration::NonRegistered,
    ];

    /// Human-readable label for form markup. Strum's `Display` is the DB
    /// stored form and is also fine for abbreviations, but `NonRegistered`
    /// reads better as "Non-registered" in the UI.
    pub fn label(self) -> &'static str {
        match self {
            Registration::Rrsp => "RRSP",
            Registration::Tfsa => "TFSA",
            Registration::Resp => "RESP",
            Registration::NonRegistered => "Non-registered",
        }
    }
}

/// Closed list of supported institutions. The variant name is stored in
/// `accounts.institution` (via `as_str`), so renaming a variant would change
/// the DB representation — prefer a migration over a rename.
///
/// Institutions act as a profile: each one derives the account's default
/// currency, the multi-currency opt-in flag, and the set of account kinds
/// the institution actually issues. The web form uses these to keep the
/// user from creating, say, a Wise CreditCard or a Rogers investment
/// account.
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

    /// Default account currency for a new account at this institution. The
    /// form uses this as the initial selection; the user can then pick any
    /// value from `supported_currencies()`.
    pub fn default_currency(self) -> Currency {
        Currency::Cad
    }

    /// Currencies this institution can denominate an account in. Wealthsimple
    /// offers a USD HISA ("US Dollar Account") alongside its CAD products;
    /// all other institutions are CAD-only today. Wise is still CAD-only at
    /// the account level — its per-row multi-currency behavior is controlled
    /// by `is_multi_currency()`, not by this list.
    pub fn supported_currencies(self) -> &'static [Currency] {
        match self {
            Institution::Wealthsimple => &[Currency::Cad, Currency::Usd],
            _ => &[Currency::Cad],
        }
    }

    /// Account kinds this institution actually issues. CIBC issues both a
    /// credit card and a chequing (cash) product, each with its own pair of
    /// importers — so the slice carries more than one element for CIBC.
    pub fn supported_kinds(self) -> &'static [AccountKind] {
        match self {
            Institution::Rogers => &[AccountKind::CreditCard],
            Institution::Cibc => &[AccountKind::CreditCard, AccountKind::Cash],
            Institution::Wealthsimple => &[
                AccountKind::CreditCard,
                AccountKind::Cash,
                AccountKind::Investment,
            ],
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
            (Institution::Wealthsimple, AccountKind::Cash)
            | (Institution::Wealthsimple, AccountKind::Investment) => {
                &[ImportKind::WealthsimpleStatementCsv]
            }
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
    /// Tax-registration tag. `None` iff `kind == CreditCard` (the
    /// invariant is enforced in the DB CHECK and re-checked by
    /// `repo::create_account` / `update_account`).
    pub registration: Option<Registration>,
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
        let back: AccountKind = serde_json::from_str("\"Investment\"").unwrap();
        assert!(matches!(back, AccountKind::Investment));
    }

    #[test]
    fn account_kind_from_str_roundtrip() {
        for kind in [
            AccountKind::Cash,
            AccountKind::CreditCard,
            AccountKind::Investment,
        ] {
            let s = kind.to_string();
            let parsed: AccountKind = s.parse().unwrap();
            assert_eq!(parsed, kind);
        }
    }

    #[test]
    fn registration_round_trips_through_strum_and_serde() {
        for reg in Registration::ALL {
            let s = reg.to_string();
            let parsed: Registration = s.parse().unwrap();
            assert_eq!(parsed, *reg);
            let json = serde_json::to_string(reg).unwrap();
            let back: Registration = serde_json::from_str(&json).unwrap();
            assert_eq!(back, *reg);
        }
    }

    #[test]
    fn registration_stored_forms_match_db_check() {
        // The DB CHECK accepts exactly these four spellings.
        assert_eq!(Registration::Rrsp.to_string(), "RRSP");
        assert_eq!(Registration::Tfsa.to_string(), "TFSA");
        assert_eq!(Registration::Resp.to_string(), "RESP");
        assert_eq!(Registration::NonRegistered.to_string(), "NonRegistered");
    }

    #[test]
    fn registration_from_str_rejects_unknown() {
        // Strum is case-sensitive; we don't want silent coercion.
        assert!("rrsp".parse::<Registration>().is_err());
        assert!("FHSA".parse::<Registration>().is_err());
        assert!("Non-registered".parse::<Registration>().is_err());
        assert!("non_registered".parse::<Registration>().is_err());
    }

    #[test]
    fn account_kind_from_str_rejects_unknown() {
        assert!("crypto".parse::<AccountKind>().is_err());
        // Strum is case-sensitive by default: the DB stores the exact
        // PascalCase spelling and we don't want silent coercion.
        assert!("cash".parse::<AccountKind>().is_err());
        assert!("credit_card".parse::<AccountKind>().is_err());
        // Old spelling — must be rejected so stale callers fail loud
        // rather than silently round-trip.
        assert!("Brokerage".parse::<AccountKind>().is_err());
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
        assert_eq!(
            Institution::Wealthsimple.supported_kinds(),
            &[
                AccountKind::CreditCard,
                AccountKind::Cash,
                AccountKind::Investment,
            ],
        );
        assert_eq!(
            Institution::Wealthsimple.supported_currencies(),
            &[Currency::Cad, Currency::Usd],
        );
        assert_eq!(Institution::Rogers.supported_currencies(), &[Currency::Cad]);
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
            registration: None,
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
        assert_eq!(back.registration, None);
    }
}
