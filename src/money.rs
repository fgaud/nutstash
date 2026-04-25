use std::fmt;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use strum::{Display, EnumString, IntoStaticStr};
use thiserror::Error;

/// Supported ISO-4217 currencies. Intentionally narrow for now to avoid bugs
/// elsewhere (FX tables, parsers, rounding rules). Add variants as needed.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    Display,
    EnumString,
    IntoStaticStr,
)]
#[serde(rename_all = "UPPERCASE")]
#[strum(serialize_all = "UPPERCASE", ascii_case_insensitive)]
pub enum Currency {
    Cad,
    Usd,
    Eur,
}

impl Currency {
    pub fn code(self) -> &'static str {
        self.into()
    }
}

/// A monetary amount with an explicit currency.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Money {
    pub amount: Decimal,
    pub currency: Currency,
}

#[derive(Debug, Error)]
pub enum MoneyError {
    #[error("cannot operate on mismatched currencies: {0} vs {1}")]
    CurrencyMismatch(Currency, Currency),
    #[error("arithmetic overflow")]
    Overflow,
}

impl Money {
    pub fn new(amount: Decimal, currency: Currency) -> Self {
        Self { amount, currency }
    }

    pub fn checked_add(&self, other: &Money) -> Result<Money, MoneyError> {
        if self.currency != other.currency {
            return Err(MoneyError::CurrencyMismatch(self.currency, other.currency));
        }
        let amount = self
            .amount
            .checked_add(other.amount)
            .ok_or(MoneyError::Overflow)?;
        Ok(Money::new(amount, self.currency))
    }

    pub fn checked_sub(&self, other: &Money) -> Result<Money, MoneyError> {
        if self.currency != other.currency {
            return Err(MoneyError::CurrencyMismatch(self.currency, other.currency));
        }
        let amount = self
            .amount
            .checked_sub(other.amount)
            .ok_or(MoneyError::Overflow)?;
        Ok(Money::new(amount, self.currency))
    }
}

impl fmt::Display for Money {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.amount, self.currency)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn currency_from_str_accepts_supported_codes_case_insensitive() {
        assert_eq!("CAD".parse::<Currency>().unwrap(), Currency::Cad);
        assert_eq!("cad".parse::<Currency>().unwrap(), Currency::Cad);
        assert_eq!("Usd".parse::<Currency>().unwrap(), Currency::Usd);
        assert_eq!("eur".parse::<Currency>().unwrap(), Currency::Eur);
    }

    #[test]
    fn currency_from_str_rejects_unsupported_codes() {
        assert!("GBP".parse::<Currency>().is_err());
        assert!("".parse::<Currency>().is_err());
        assert!("CAD ".parse::<Currency>().is_err());
        assert!("CADX".parse::<Currency>().is_err());
    }

    #[test]
    fn currency_code_and_display_are_uppercase() {
        assert_eq!(Currency::Cad.code(), "CAD");
        assert_eq!(format!("{}", Currency::Usd), "USD");
        assert_eq!(format!("{}", Currency::Eur), "EUR");
    }

    #[test]
    fn currency_serde_roundtrip() {
        let s = serde_json::to_string(&Currency::Cad).unwrap();
        assert_eq!(s, "\"CAD\"");
        let back: Currency = serde_json::from_str(&s).unwrap();
        assert_eq!(back, Currency::Cad);
    }

    #[test]
    fn currency_serde_rejects_unknown() {
        assert!(serde_json::from_str::<Currency>("\"GBP\"").is_err());
    }

    #[test]
    fn money_add_same_currency() {
        let a = Money::new(Decimal::new(100, 2), Currency::Cad);
        let b = Money::new(Decimal::new(50, 2), Currency::Cad);
        let sum = a.checked_add(&b).unwrap();
        assert_eq!(sum.amount, Decimal::new(150, 2));
        assert_eq!(sum.currency, Currency::Cad);
    }

    #[test]
    fn money_sub_same_currency() {
        let a = Money::new(Decimal::new(100, 2), Currency::Cad);
        let b = Money::new(Decimal::new(30, 2), Currency::Cad);
        let diff = a.checked_sub(&b).unwrap();
        assert_eq!(diff.amount, Decimal::new(70, 2));
    }

    #[test]
    fn money_rejects_mismatched_currencies() {
        let a = Money::new(Decimal::new(100, 2), Currency::Cad);
        let b = Money::new(Decimal::new(50, 2), Currency::Usd);
        assert!(matches!(
            a.checked_add(&b),
            Err(MoneyError::CurrencyMismatch(Currency::Cad, Currency::Usd))
        ));
        assert!(matches!(
            a.checked_sub(&b),
            Err(MoneyError::CurrencyMismatch(Currency::Cad, Currency::Usd))
        ));
    }

    #[test]
    fn money_overflow_is_reported() {
        let a = Money::new(Decimal::MAX, Currency::Cad);
        let b = Money::new(Decimal::MAX, Currency::Cad);
        assert!(matches!(a.checked_add(&b), Err(MoneyError::Overflow)));
        let a = Money::new(Decimal::MIN, Currency::Cad);
        let b = Money::new(Decimal::MAX, Currency::Cad);
        assert!(matches!(a.checked_sub(&b), Err(MoneyError::Overflow)));
    }

    #[test]
    fn money_serde_roundtrip() {
        let m = Money::new(Decimal::new(1234, 2), Currency::Cad);
        let s = serde_json::to_string(&m).unwrap();
        let back: Money = serde_json::from_str(&s).unwrap();
        assert_eq!(back, m);
    }

    #[test]
    fn money_display() {
        let m = Money::new(Decimal::new(1234, 2), Currency::Cad);
        assert_eq!(format!("{m}"), "12.34 CAD");
    }
}
