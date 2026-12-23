//! Money as integer minor units. No floats anywhere in this crate.

use serde::{Deserialize, Serialize};
use std::fmt;

/// ISO-4217 currencies the platform bills in. `minor_units` is the number of
/// decimal places of the smallest unit (0 for JPY: one unit is one yen).
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Currency {
    Usd,
    Eur,
    Gbp,
    Cad,
    Aud,
    Jpy,
}

impl Currency {
    /// Lower-case ISO code, as Stripe spells it.
    pub fn code(self) -> &'static str {
        match self {
            Currency::Usd => "usd",
            Currency::Eur => "eur",
            Currency::Gbp => "gbp",
            Currency::Cad => "cad",
            Currency::Aud => "aud",
            Currency::Jpy => "jpy",
        }
    }

    /// The currency for an ISO code in any case, if the platform bills in it.
    pub fn from_code(code: &str) -> Option<Self> {
        [
            Currency::Usd,
            Currency::Eur,
            Currency::Gbp,
            Currency::Cad,
            Currency::Aud,
            Currency::Jpy,
        ]
        .into_iter()
        .find(|c| c.code().eq_ignore_ascii_case(code.trim()))
    }

    /// The smallest amount Stripe will charge a card, in minor units, for an
    /// account that settles in this currency
    /// (<https://docs.stripe.com/currencies#minimum-and-maximum-charge-amounts>,
    /// read 2026-12-23: 0.50 USD, EUR, CAD and AUD, 0.30 GBP, 50 JPY). An
    /// account that settles in another currency has that currency's minimum,
    /// converted, which can be higher; that is not modelled.
    pub fn minimum_charge(self) -> i64 {
        match self {
            Currency::Gbp => 30,
            _ => 50,
        }
    }

    /// Decimal places of the minor unit.
    pub fn minor_units(self) -> u32 {
        match self {
            Currency::Jpy => 0,
            _ => 2,
        }
    }
}

/// An amount in the minor unit of a currency (cents for USD, yen for JPY).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Money {
    pub amount: i64,
    pub currency: Currency,
}

impl Money {
    pub const fn new(amount: i64, currency: Currency) -> Self {
        Money { amount, currency }
    }
    pub const fn usd(cents: i64) -> Self {
        Money::new(cents, Currency::Usd)
    }
}

impl fmt::Display for Money {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.amount < 0 { "-" } else { "" };
        let abs = self.amount.unsigned_abs();
        match self.currency.minor_units() {
            0 => write!(f, "{sign}{abs} {}", self.currency.code()),
            _ => write!(
                f,
                "{sign}{}.{:02} {}",
                abs / 100,
                abs % 100,
                self.currency.code()
            ),
        }
    }
}

/// How a fraction of a minor unit is resolved. Every place the engine divides
/// names one of these explicitly.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rounding {
    /// Nearest unit; exactly half rounds up (away from zero for the
    /// non-negative amounts this is applied to).
    HalfUp,
    /// Nearest unit; exactly half rounds to the even neighbour (banker's).
    HalfEven,
    /// Truncate: the payer of the fee keeps the fraction.
    Down,
    /// Always up to the next unit when there is any fraction.
    Up,
}

/// `amount * num / den` in exact integer arithmetic, rounded by `rule`.
/// All three inputs must be non-negative and `den` positive.
pub fn mul_div(amount: i64, num: i64, den: i64, rule: Rounding) -> i64 {
    assert!(amount >= 0 && num >= 0 && den > 0, "mul_div domain");
    let p = i128::from(amount) * i128::from(num);
    let d = i128::from(den);
    let q = p / d;
    let r = p % d;
    let up = match rule {
        Rounding::Down => false,
        Rounding::Up => r > 0,
        Rounding::HalfUp => 2 * r >= d,
        Rounding::HalfEven => 2 * r > d || (2 * r == d && q % 2 == 1),
    };
    i64::try_from(q + i128::from(up)).expect("mul_div overflow")
}

/// Basis points in one whole (100% = 10,000 bps).
pub const BPS: i64 = 10_000;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounding_rules() {
        // 25 * 1/2 = 12.5
        assert_eq!(mul_div(25, 1, 2, Rounding::HalfUp), 13);
        assert_eq!(mul_div(25, 1, 2, Rounding::HalfEven), 12);
        assert_eq!(mul_div(27, 1, 2, Rounding::HalfEven), 14);
        assert_eq!(mul_div(25, 1, 2, Rounding::Down), 12);
        assert_eq!(mul_div(25, 1, 2, Rounding::Up), 13);
        assert_eq!(mul_div(1, 1, 3, Rounding::Up), 1);
        assert_eq!(mul_div(2000, 1, 3, Rounding::HalfUp), 667);
        assert_eq!(mul_div(i64::MAX / 2, 2, 2, Rounding::HalfUp), i64::MAX / 2);
    }

    #[test]
    fn display() {
        assert_eq!(Money::usd(-1234).to_string(), "-12.34 usd");
        assert_eq!(Money::new(500, Currency::Jpy).to_string(), "500 jpy");
    }
}
