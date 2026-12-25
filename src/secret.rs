//! A credential that logs and debug output never show.

use std::convert::Infallible;
use std::fmt;
use std::str::FromStr;

use serde::Deserialize;
use zeroize::{Zeroize, ZeroizeOnDrop};

/// A credential, such as a gateway's key or a signing key.
///
/// The value is wiped when the last copy is dropped, and [`Debug`](fmt::Debug) prints
/// `[REDACTED]`, so a settings struct can be logged. Use [`expose`](Secret::expose) where the
/// credential is signed or sent.
#[derive(Deserialize, Zeroize, ZeroizeOnDrop)]
#[serde(transparent)]
#[derive(Default)]
pub struct Secret(String);

impl Secret {
    /// A credential from text.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The credential, for the one place that uses it.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Whether no credential is set.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Clone for Secret {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl From<String> for Secret {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for Secret {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl FromStr for Secret {
    type Err = Infallible;

    /// A credential read from an environment variable, which can't fail to parse.
    fn from_str(value: &str) -> std::result::Result<Self, Infallible> {
        Ok(Self(value.to_owned()))
    }
}

impl PartialEq for Secret {
    fn eq(&self, other: &Self) -> bool {
        subtle::ConstantTimeEq::ct_eq(self.0.as_bytes(), other.0.as_bytes()).into()
    }
}

impl Eq for Secret {}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_credential_is_never_printed() {
        let secret = Secret::from("sk_live_SECRET-123");

        assert_eq!(format!("{secret:?}"), "[REDACTED]");
        assert!(!format!("{secret:?}").contains("SECRET-123"));
        assert_eq!(secret.expose(), "sk_live_SECRET-123");
        assert_eq!(secret.clone(), secret);
        assert_ne!(secret, Secret::from("other"));
        assert!(Secret::default().is_empty());
        assert_eq!(
            serde_json::from_str::<Secret>("\"abc\"").unwrap(),
            Secret::from("abc")
        );
    }
}
