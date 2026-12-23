//! Price text to integer minor units, without guessing.

use crate::dates::clean_cell;

/// A parsed amount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Money {
    /// Amount in the currency's minor unit (cents; whole units for JPY/KRW).
    pub minor: i64,
    /// ISO currency code if the text named one unambiguously.
    pub currency: Option<String>,
    /// A `$` was present (dollar family, not a specific currency).
    pub dollar_sign: bool,
}

/// Why a price could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoneyProblem {
    /// Empty.
    Empty,
    /// Not a number.
    Unparseable,
    /// A bare integer such as `999`: 999 units or 999 cents cannot be told.
    BareInteger,
    /// Grouping that can be read two ways, such as `1,234` with no decimals.
    AmbiguousSeparator,
}

fn zero_decimal(cur: &str) -> bool {
    matches!(cur, "JPY" | "KRW" | "VND" | "CLP" | "ISK" | "HUF")
}

/// Whether a `$` sign is compatible with the currency code.
pub fn dollar_family(cur: &str) -> bool {
    matches!(
        cur,
        "USD" | "CAD" | "AUD" | "NZD" | "SGD" | "HKD" | "MXN" | "ARS" | "CLP" | "COP" | "BRL"
    )
}

/// Parse a displayed price such as `$9.99`, `9,99 €`, `EUR 1.234,50`.
///
/// `stated_currency` is the currency given elsewhere (for zero-decimal
/// handling). A bare integer is refused: use the `cents` field for those.
pub fn parse_price(raw: &str, stated_currency: Option<&str>) -> Result<Money, MoneyProblem> {
    let s = clean_cell(raw);
    if s.is_empty() {
        return Err(MoneyProblem::Empty);
    }
    let mut currency: Option<String> = None;
    let mut dollar_sign = false;
    let mut num = String::new();
    let mut letters = String::new();
    let mut negative = false;
    for ch in s.chars() {
        match ch {
            '0'..='9' | '.' | ',' => num.push(ch),
            '\u{00A0}' | '\u{202F}' | ' ' | '\'' => {
                if !num.is_empty() && !letters.is_empty() {
                    // letters then digits or digits then letters: fine
                }
            }
            '$' => dollar_sign = true,
            '\u{20AC}' => currency = Some("EUR".into()),
            '\u{00A3}' => currency = Some("GBP".into()),
            '\u{00A5}' => currency = Some("JPY".into()),
            '-' | '\u{2212}' => negative = true,
            c if c.is_ascii_alphabetic() => letters.push(c.to_ascii_uppercase()),
            _ => return Err(MoneyProblem::Unparseable),
        }
    }
    if !letters.is_empty() {
        if letters.len() == 3 {
            currency = Some(letters);
        } else if letters == "US" || letters == "CA" || letters == "AU" {
            // "US$", "CA$"
            currency = Some(format!("{letters}D"));
        } else {
            return Err(MoneyProblem::Unparseable);
        }
    }
    if num.is_empty() || negative || !num.bytes().any(|b| b.is_ascii_digit()) {
        return Err(MoneyProblem::Unparseable);
    }
    let cur_for_decimals = currency.as_deref().or(stated_currency);
    let zero_dec = cur_for_decimals.is_some_and(zero_decimal);
    // Decide the decimal separator.
    let last_sep = num.rfind(['.', ',']);
    let (int_part, frac_part): (String, String) = match last_sep {
        None => {
            if zero_dec || currency.is_some() || dollar_sign {
                (num.clone(), String::new())
            } else {
                return Err(MoneyProblem::BareInteger);
            }
        }
        Some(pos) => {
            let sep = num.as_bytes()[pos];
            let after = &num[pos + 1..];
            let before = &num[..pos];
            let other = if sep == b'.' { ',' } else { '.' };
            let same_count = num.bytes().filter(|b| *b == sep).count();
            if after.is_empty() || before.is_empty() {
                return Err(MoneyProblem::Unparseable);
            }
            if same_count > 1 {
                // 1.234.567 : grouping only
                if after.len() != 3 || before.contains(other) {
                    return Err(MoneyProblem::Unparseable);
                }
                (num.replace(sep as char, ""), String::new())
            } else if after.len() == 3 && !before.contains(other) {
                // "1,234" or "1.234": thousands or three decimals?
                return Err(MoneyProblem::AmbiguousSeparator);
            } else if after.len() <= 2 {
                let int: String = before.chars().filter(|c| c.is_ascii_digit()).collect();
                // Grouping in the integer part must be in threes.
                if before.contains(other) {
                    let groups: Vec<&str> = before.split(other).collect();
                    if groups[1..].iter().any(|g| g.len() != 3) || groups[0].is_empty() {
                        return Err(MoneyProblem::Unparseable);
                    }
                }
                (int, after.to_string())
            } else {
                return Err(MoneyProblem::Unparseable);
            }
        }
    };
    if int_part.is_empty() || int_part.len() > 12 {
        return Err(MoneyProblem::Unparseable);
    }
    let units: i64 = int_part.parse().map_err(|_| MoneyProblem::Unparseable)?;
    let minor = if zero_dec {
        if frac_part.bytes().any(|b| b != b'0') {
            return Err(MoneyProblem::Unparseable);
        }
        units
    } else {
        let frac: i64 = match frac_part.len() {
            0 => 0,
            1 => {
                frac_part
                    .parse::<i64>()
                    .map_err(|_| MoneyProblem::Unparseable)?
                    * 10
            }
            _ => frac_part.parse().map_err(|_| MoneyProblem::Unparseable)?,
        };
        units * 100 + frac
    };
    Ok(Money {
        minor,
        currency,
        dollar_sign,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forms() {
        let p = |s| parse_price(s, None).map(|m| (m.minor, m.currency));
        assert_eq!(p("$9.99"), Ok((999, None)));
        assert_eq!(p("9,99 \u{20AC}"), Ok((999, Some("EUR".into()))));
        assert_eq!(p("\u{20AC}1.234,50"), Ok((123450, Some("EUR".into()))));
        assert_eq!(p("USD 1,234.50"), Ok((123450, Some("USD".into()))));
        assert_eq!(p("$8"), Ok((800, None)));
        assert_eq!(p("\u{00A3}12.5"), Ok((1250, Some("GBP".into()))));
        assert_eq!(p("\u{00A5}980"), Ok((980, Some("JPY".into()))));
        assert_eq!(p("999"), Err(MoneyProblem::BareInteger));
        assert_eq!(p("$1,234"), Err(MoneyProblem::AmbiguousSeparator));
        assert_eq!(p("free"), Err(MoneyProblem::Unparseable));
        assert_eq!(p(""), Err(MoneyProblem::Empty));
    }
}
