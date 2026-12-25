//! Amounts of money, exact and never a float.

use std::fmt;
use std::str::FromStr;

use laravel::numeric::Decimal;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result, Stage};

/// The money an amount is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Currency {
    /// Iranian rials.
    Irr,
    /// Iranian tomans, which are ten rials.
    Irt,
    /// United States dollars.
    Usd,
    /// Euros.
    Eur,
    /// Pounds sterling.
    Gbp,
    /// United Arab Emirates dirhams.
    Aed,
    /// Saudi riyals.
    Sar,
    /// Kuwaiti dinars.
    Kwd,
    /// Bahraini dinars.
    Bhd,
    /// Omani rials.
    Omr,
    /// Jordanian dinars.
    Jod,
    /// Qatari riyals.
    Qar,
    /// Turkish liras.
    Try,
    /// Indian rupees.
    Inr,
    /// Indonesian rupiah.
    Idr,
    /// Australian dollars.
    Aud,
    /// Canadian dollars.
    Cad,
    /// Swiss francs.
    Chf,
    /// Japanese yen.
    Jpy,
    /// A currency this crate doesn't name, with its three-character code and its minor units.
    Custom {
        /// The currency's three-character code.
        code: [u8; 3],
        /// How many minor units one major unit has.
        decimals: u8,
    },
}

impl Currency {
    /// A currency this crate doesn't name.
    ///
    /// # Errors
    ///
    /// Fails when the code isn't three ASCII letters or digits, or when the currency would have
    /// more minor units than an amount can hold.
    pub fn custom(code: &str, decimals: u8) -> Result<Self> {
        if code.len() != 3 || !code.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
            return Err(invalid(format!(
                "`{code}` isn't a three-letter or digit currency code"
            )));
        }
        if decimals > 15 {
            return Err(invalid(format!(
                "a currency needs at most 15 minor digits, and `{decimals}` is given"
            )));
        }

        let mut bytes = [0; 3];
        bytes.copy_from_slice(code.as_bytes());

        Ok(Self::Custom {
            code: bytes,
            decimals,
        })
    }

    /// The currency a code names.
    ///
    /// A code this crate doesn't name becomes a currency with two minor digits.
    ///
    /// # Errors
    ///
    /// Fails the way [`Currency::custom`] does.
    pub fn from_code(code: &str) -> Result<Self> {
        Ok(match code.to_ascii_uppercase().as_str() {
            "IRR" => Self::Irr,
            "IRT" => Self::Irt,
            "USD" => Self::Usd,
            "EUR" => Self::Eur,
            "GBP" => Self::Gbp,
            "AED" => Self::Aed,
            "SAR" => Self::Sar,
            "KWD" => Self::Kwd,
            "BHD" => Self::Bhd,
            "OMR" => Self::Omr,
            "JOD" => Self::Jod,
            "QAR" => Self::Qar,
            "TRY" => Self::Try,
            "INR" => Self::Inr,
            "IDR" => Self::Idr,
            "AUD" => Self::Aud,
            "CAD" => Self::Cad,
            "CHF" => Self::Chf,
            "JPY" => Self::Jpy,
            _ => Self::custom(code.to_ascii_uppercase().as_str(), 2)?,
        })
    }

    /// The currency's three-character code.
    #[must_use]
    pub fn code(&self) -> &str {
        match self {
            Self::Irr => "IRR",
            Self::Irt => "IRT",
            Self::Usd => "USD",
            Self::Eur => "EUR",
            Self::Gbp => "GBP",
            Self::Aed => "AED",
            Self::Sar => "SAR",
            Self::Kwd => "KWD",
            Self::Bhd => "BHD",
            Self::Omr => "OMR",
            Self::Jod => "JOD",
            Self::Qar => "QAR",
            Self::Try => "TRY",
            Self::Inr => "INR",
            Self::Idr => "IDR",
            Self::Aud => "AUD",
            Self::Cad => "CAD",
            Self::Chf => "CHF",
            Self::Jpy => "JPY",
            Self::Custom { code, .. } => std::str::from_utf8(code).unwrap_or("???"),
        }
    }

    /// How many minor units one major unit of the currency has.
    #[must_use]
    pub const fn decimals(&self) -> u8 {
        match self {
            Self::Irr | Self::Irt | Self::Jpy => 0,
            Self::Kwd | Self::Bhd | Self::Omr | Self::Jod => 3,
            Self::Custom { decimals, .. } => *decimals,
            _ => 2,
        }
    }

    /// Whether the currency is an Iranian one.
    #[must_use]
    pub const fn is_iranian(&self) -> bool {
        matches!(self, Self::Irr | Self::Irt)
    }
}

impl FromStr for Currency {
    type Err = Error;

    fn from_str(code: &str) -> Result<Self> {
        Self::from_code(code)
    }
}

impl fmt::Display for Currency {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

/// An amount of money, in integer minor units.
///
/// An amount is built through one of the constructors, so a decimal string never passes through a
/// float.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Money {
    minor: i64,
    currency: Currency,
}

impl Money {
    /// An amount from minor units.
    #[must_use]
    pub const fn from_minor(minor: i64, currency: Currency) -> Self {
        Self { minor, currency }
    }

    /// Nothing, in one currency.
    #[must_use]
    pub const fn zero(currency: Currency) -> Self {
        Self::from_minor(0, currency)
    }

    /// An amount from major units.
    ///
    /// # Errors
    ///
    /// Fails when the amount in minor units doesn't fit, which happens only near the limit.
    pub fn from_major(major: i64, currency: Currency) -> Result<Self> {
        let minor = i128::from(major)
            .checked_mul(i128::from(base(currency.decimals())))
            .filter(|minor| *minor <= i128::from(i64::MAX))
            .and_then(|minor| i64::try_from(minor).ok())
            .ok_or_else(|| overflow(currency))?;

        Ok(Self::from_minor(minor, currency))
    }

    /// An amount from a decimal string in major units, such as `"1234.56"`.
    ///
    /// # Errors
    ///
    /// Fails when the text isn't a plain decimal number, when it has more fraction digits than the
    /// currency has, or when the amount doesn't fit.
    pub fn parse(text: &str, currency: Currency) -> Result<Self> {
        let trimmed = text.trim();
        let (sign, digits) = match trimmed.strip_prefix('-') {
            Some(rest) => (-1_i128, rest),
            None => (1, trimmed),
        };
        let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
        let plain = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());

        if !(plain(whole) && plain(fraction)) || (whole.is_empty() && fraction.is_empty()) {
            return Err(invalid(format!("`{trimmed}` isn't a plain decimal number")));
        }
        let whole = if whole.is_empty() { "0" } else { whole };
        let decimals = currency.decimals() as usize;
        if fraction.len() > decimals {
            return Err(invalid(format!(
                "`{trimmed}` has more fraction digits than {currency} shows"
            )));
        }

        let value = whole
            .parse::<i128>()
            .ok()
            .and_then(|whole| whole.checked_mul(i128::from(base(currency.decimals()))))
            .and_then(|value| {
                value.checked_add(
                    fraction
                        .parse::<i128>()
                        .unwrap_or(0)
                        .checked_mul(i128::from(base(decimals as u8 - fraction.len() as u8)))?,
                )
            })
            .and_then(|value| value.checked_mul(sign))
            .and_then(|value| i64::try_from(value).ok())
            .ok_or_else(|| overflow(currency))?;

        Ok(Self::from_minor(value, currency))
    }

    /// An amount from a decimal number in major units.
    ///
    /// # Errors
    ///
    /// Fails the way [`Money::parse`] fails.
    pub fn from_decimal(decimal: &Decimal, currency: Currency) -> Result<Self> {
        Self::parse(&decimal.normalized().to_string(), currency)
    }

    /// The same amount as a decimal number in major units.
    #[must_use]
    pub fn to_decimal(&self) -> Decimal {
        self.to_decimal_string()
            .parse()
            .unwrap_or_else(|_| Decimal::from(self.minor))
    }

    /// The amount in major units, as a plain decimal string such as `"1234.56"`.
    #[must_use]
    pub fn to_decimal_string(&self) -> String {
        let minor = self.minor.unsigned_abs();
        let base = base(self.currency.decimals()) as u64;
        let sign = if self.minor < 0 { "-" } else { "" };
        let decimals = usize::from(self.currency.decimals());

        if decimals == 0 {
            format!("{sign}{minor}")
        } else {
            format!("{sign}{}.{:0decimals$}", minor / base, minor % base)
        }
    }

    /// The amount in rials.
    ///
    /// # Errors
    ///
    /// Fails for a currency that isn't rials or tomans, or when tomans don't fit as rials.
    pub fn to_rial(&self) -> Result<Self> {
        match self.currency {
            Currency::Irr => Ok(*self),
            Currency::Irt => self
                .minor
                .checked_mul(10)
                .map(|minor| Self::from_minor(minor, Currency::Irr))
                .ok_or_else(|| overflow(Currency::Irr)),
            _ => Err(invalid(format!(
                "{self} isn't in rials or tomans, so it needs an exchange rate to become rials"
            ))),
        }
    }

    /// The amount in tomans.
    ///
    /// # Errors
    ///
    /// Fails for a currency that isn't rials or tomans, or for rials that aren't a whole number of
    /// tomans.
    pub fn to_toman(&self) -> Result<Self> {
        match self.currency {
            Currency::Irt => Ok(*self),
            Currency::Irr if self.minor % 10 == 0 => {
                Ok(Self::from_minor(self.minor / 10, Currency::Irt))
            }
            _ => Err(invalid(format!(
                "{self} isn't a whole number of tomans, or needs an exchange rate to become tomans"
            ))),
        }
    }

    /// The amount as minor units of another currency.
    ///
    /// Rials and tomans are the same money, so they convert without a rate. Any other pair needs
    /// an exchange rate, which this crate doesn't guess.
    ///
    /// # Errors
    ///
    /// Fails when the currencies aren't both Iranian, or when the result doesn't fit.
    pub fn to_minor_units(&self, currency: Currency) -> Result<i64> {
        if !self.currency.is_iranian() || !currency.is_iranian() {
            return Err(invalid(format!(
                "{self} needs an exchange rate to become {currency}"
            )));
        }

        Ok(if currency == Currency::Irt {
            self.to_toman()?.minor()
        } else {
            self.to_rial()?.minor()
        })
    }

    /// The amount in its currency's minor units.
    #[must_use]
    pub const fn minor(&self) -> i64 {
        self.minor
    }

    /// The currency the amount is in.
    #[must_use]
    pub const fn currency(&self) -> Currency {
        self.currency
    }

    /// Whether the amount is more than zero.
    #[must_use]
    pub const fn is_positive(&self) -> bool {
        self.minor > 0
    }

    /// Whether the amount is zero.
    #[must_use]
    pub const fn is_zero(&self) -> bool {
        self.minor == 0
    }

    /// Add an amount of the same currency.
    ///
    /// # Errors
    ///
    /// Fails when the currencies differ or the sum doesn't fit.
    pub fn checked_add(&self, other: &Self) -> Result<Self> {
        self.same(other)?
            .checked_add(other.minor)
            .map(|minor| Self::from_minor(minor, self.currency))
            .ok_or_else(|| overflow(self.currency))
    }

    /// Subtract an amount of the same currency.
    ///
    /// # Errors
    ///
    /// Fails when the currencies differ or the difference doesn't fit.
    pub fn checked_sub(&self, other: &Self) -> Result<Self> {
        self.same(other)?
            .checked_sub(other.minor)
            .map(|minor| Self::from_minor(minor, self.currency))
            .ok_or_else(|| overflow(self.currency))
    }

    fn same(&self, other: &Self) -> Result<i64> {
        if self.currency != other.currency {
            return Err(invalid(format!(
                "{self} and {other} aren't in the same currency"
            )));
        }

        Ok(self.minor)
    }
}

impl fmt::Display for Money {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.to_decimal_string(), self.currency)
    }
}

/// Ten to the power of a currency's minor digits.
const fn base(decimals: u8) -> i64 {
    let mut value: i64 = 1;
    let mut power = 0;

    while power < decimals {
        value *= 10;
        power += 1;
    }

    value
}

fn invalid(message: String) -> Error {
    Error::validation(Stage::Validation, message)
}

fn overflow(currency: Currency) -> Error {
    invalid(format!("the amount in {currency} is too large"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_decimal_string_becomes_exact_minor_units() {
        let amount = Money::parse("1234.56", Currency::Usd).unwrap();

        assert_eq!(amount.minor(), 123_456);
        assert_eq!(amount.to_decimal_string(), "1234.56");
        assert_eq!(Money::parse("0.03", Currency::Usd).unwrap().minor(), 3);
        assert_eq!(Money::parse("-2.5", Currency::Kwd).unwrap().minor(), -2500);
        assert_eq!(Money::parse("1", Currency::Jpy).unwrap().minor(), 1);
        assert_eq!(Money::from_major(-7, Currency::Usd).unwrap().minor(), -700);
    }

    #[test]
    fn money_with_more_precision_than_its_currency_is_refused() {
        for (text, currency) in [
            ("1.234", Currency::Usd),
            ("1.5", Currency::Irt),
            ("1e5", Currency::Usd),
            ("1,000", Currency::Usd),
            ("", Currency::Usd),
            (".", Currency::Usd),
        ] {
            assert!(Money::parse(text, currency).is_err(), "{text}");
        }
        assert!(Money::parse("0.00", Currency::Usd).is_ok());
    }

    #[test]
    fn an_amount_that_doesnt_fit_is_refused_not_wrapped() {
        assert!(Money::from_major(i64::MAX, Currency::Usd).is_err());
        assert!(
            Money::from_minor(i64::MAX, Currency::Irr)
                .checked_add(&Money::from_minor(1, Currency::Irr))
                .is_err()
        );
    }

    #[test]
    fn rials_and_tomans_convert_losslessly_and_others_need_a_rate() {
        let rial = Money::parse("1000", Currency::Irr).unwrap();

        assert_eq!(rial.to_toman().unwrap().to_decimal_string(), "100");
        assert_eq!(rial.to_rial().unwrap().to_decimal_string(), "1000");
        assert!(
            Money::parse("1001", Currency::Irr)
                .unwrap()
                .to_toman()
                .is_err()
        );
        assert_eq!(
            Money::from_minor(125, Currency::Irt)
                .to_rial()
                .unwrap()
                .minor(),
            1250
        );
        assert_eq!(
            rial.to_minor_units(Currency::Irt).unwrap(),
            Money::parse("100", Currency::Irt).unwrap().minor()
        );
        assert!(rial.to_minor_units(Currency::Usd).is_err());
        assert!(Money::parse("1", Currency::Usd).unwrap().to_rial().is_err());
    }

    #[test]
    fn an_amount_round_trips_through_a_decimal_number() {
        for (text, currency) in [
            ("1234.56", Currency::Usd),
            ("-0.07", Currency::Eur),
            ("1000", Currency::Irr),
            ("1.234", Currency::Bhd),
        ] {
            let amount = Money::parse(text, currency).unwrap();

            assert_eq!(amount.to_decimal_string(), text);
            assert_eq!(
                Money::from_decimal(&amount.to_decimal(), currency).unwrap(),
                amount
            );
            assert_eq!(amount.to_decimal().to_string(), text);
        }
        assert_eq!(
            Money::from_minor(1, Currency::Usd).to_decimal_string(),
            "0.01"
        );
    }

    #[test]
    fn amounts_add_and_subtract_only_in_one_currency() {
        let first = Money::parse("10.50", Currency::Eur).unwrap();
        let second = Money::parse("0.5", Currency::Eur).unwrap();

        assert_eq!(
            first.checked_add(&second).unwrap().to_decimal_string(),
            "11.00"
        );
        assert_eq!(
            first.checked_sub(&second).unwrap().to_decimal_string(),
            "10.00"
        );
        assert!(first.checked_sub(&second).unwrap().is_positive());
        assert!(
            first
                .checked_add(&Money::parse("1", Currency::Usd).unwrap())
                .is_err()
        );
        assert!(Money::zero(Currency::Eur).is_zero());
        assert_eq!(first.to_string(), "10.50 EUR");
    }

    #[test]
    fn a_currency_codes_name_round_trips() {
        for currency in [
            Currency::Irr,
            Currency::Irt,
            Currency::Usd,
            Currency::Eur,
            Currency::Gbp,
            Currency::Aed,
            Currency::Sar,
            Currency::Kwd,
            Currency::Bhd,
            Currency::Qar,
            Currency::Try,
            Currency::Inr,
            Currency::Idr,
            Currency::Aud,
            Currency::Cad,
            Currency::Chf,
            Currency::Jpy,
            Currency::custom("XT1", 4).unwrap(),
        ] {
            let code = currency.code();

            assert_eq!(Currency::from_code(code).unwrap().code(), code, "{code}");
        }
        assert_eq!(Currency::from_code("kwd").unwrap().decimals(), 3);
        assert_eq!(Currency::from_code("btc").unwrap().decimals(), 2);
        assert!(Currency::custom("AB", 2).is_err());
        assert!(Currency::custom("A-C", 2).is_err());
        assert!(Currency::custom("ABC", 16).is_err());
        assert_eq!(serde_json::to_string(&Currency::Irr).unwrap(), "\"Irr\"");
    }
}
