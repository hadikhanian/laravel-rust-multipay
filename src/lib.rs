//! Online and offline payments for Laravel for Rust applications.
//!
//! A gateway driver runs one payment operation through one provider: starting a payment,
//! confirming that the buyer paid, settling, refunding, reversing or cancelling it, reading its
//! state, and the rest. Every operation goes through the same facade, so an application changes
//! gateway without changing how it pays.
//!
//! An amount is an integer in minor units, a callback is built from the request the application
//! received rather than read from global state, and an error says which step failed and whether
//! the outcome is known.
//!
//! ```
//! use laravel_multipay::{Invoice, Money, Currency};
//!
//! let invoice = Invoice::new().amount(Money::from_minor(12_500, Currency::Irr));
//!
//! assert_eq!(invoice.total().unwrap().to_decimal_string(), "12500");
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod config;
pub mod crypto;
pub mod drivers;
pub mod error;
pub mod fake;
pub mod gateway;
pub mod guard;
pub mod http;
pub mod money;
pub mod pending;
pub mod provider;
pub mod secret;
#[cfg(feature = "soap")]
pub mod soap;
pub mod telemetry;
pub mod token;
pub mod types;

pub use config::{GATEWAYS, LocalConfig, OfflineConfig, Settings};
pub use error::{Error, ErrorKind, ErrorReport, Result, Stage};
pub use fake::{Fakes, MultipayFake, fake};
pub use gateway::{BoxFuture, Capability, Driver, DriverRegistry};
pub use guard::{
    IdempotencyStore, LaravelCacheIdempotencyStore, MemoryIdempotencyStore, PaymentBinding,
};
pub use money::{Currency, Money};
pub use pending as multipay;
pub use provider::MultipayServiceProvider;
pub use secret::Secret;
pub use token::{LaravelCacheTokenStore, MemoryTokenStore, PaymentToken, TokenStore};
pub use types::{
    Callback, Invoice, LineItem, PaymentAction, PurchaseResult, Receipt, VerifyRequest,
};
