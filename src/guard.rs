//! Guards that keep a payment safe under concurrent requests, retries and replay.
//!
//! An application's container keeps an [`IdempotencyStore`]: [`LaravelCacheIdempotencyStore`] in
//! production, which uses the application's cache, and [`MemoryIdempotencyStore`] for a single
//! process or a test. The facade claims every record with an atomic add, so only one caller wins a
//! race and the others see what the winner left behind.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::BoxFuture;
use crate::money::Money;
use crate::types::{Callback, Invoice, PurchaseResult, WebhookEvent};

/// Where the guard keeps its claims and records.
///
/// Implementations have to make [`add`](IdempotencyStore::add) one atomic operation: checking
/// that a key is missing and storing it either both happen or neither does.
pub trait IdempotencyStore: Send + Sync {
    /// The value of a key, when it's missing or expired it's `None`.
    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<Value>>>;

    /// Store a value only when the key has none, and say whether it was stored.
    fn add<'a>(&'a self, key: &'a str, value: Value, ttl: Duration) -> BoxFuture<'a, Result<bool>>;

    /// Store a value for this lifetime, replacing any value there.
    fn put<'a>(&'a self, key: &'a str, value: Value, ttl: Duration) -> BoxFuture<'a, Result<()>>;

    /// Remove a key.
    fn forget<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<()>>;
}

/// A guard store that keeps every record in the application's cache.
#[derive(Debug, Clone, Copy, Default)]
pub struct LaravelCacheIdempotencyStore;

impl IdempotencyStore for LaravelCacheIdempotencyStore {
    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<Value>>> {
        Box::pin(async move {
            laravel::cache::get::<Value>(key)
                .await
                .map_err(|_| storage())
        })
    }

    fn add<'a>(&'a self, key: &'a str, value: Value, ttl: Duration) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            laravel::cache::add(key, value, ttl)
                .await
                .map_err(|_| storage())
        })
    }

    fn put<'a>(&'a self, key: &'a str, value: Value, ttl: Duration) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            laravel::cache::put(key, value, ttl)
                .await
                .map_err(|_| storage())
        })
    }

    fn forget<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            laravel::cache::forget(key)
                .await
                .map(|_| ())
                .map_err(|_| storage())
        })
    }
}

/// A guard store that keeps records in this process's memory.
#[derive(Debug, Default)]
pub struct MemoryIdempotencyStore {
    entries: Mutex<HashMap<String, Entry>>,
}

#[derive(Debug)]
struct Entry {
    value: Value,
    expires: Instant,
}

impl MemoryIdempotencyStore {
    fn entries(&self) -> std::sync::MutexGuard<'_, HashMap<String, Entry>> {
        self.entries.lock().unwrap_or_else(|lock| lock.into_inner())
    }
}

impl IdempotencyStore for MemoryIdempotencyStore {
    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<Value>>> {
        let now = Instant::now();
        let mut entries = self.entries();

        if entries.get(key).is_some_and(|entry| entry.expires <= now) {
            entries.remove(key);
        }

        let value = entries.get(key).map(|entry| entry.value.clone());

        Box::pin(async move { Ok(value) })
    }

    fn add<'a>(&'a self, key: &'a str, value: Value, ttl: Duration) -> BoxFuture<'a, Result<bool>> {
        if ttl.is_zero() {
            return Box::pin(async { Ok(false) });
        }
        let Some(expires) = Instant::now().checked_add(ttl) else {
            return too_long();
        };
        let now = Instant::now();
        let mut entries = self.entries();

        if entries.get(key).is_some_and(|entry| entry.expires > now) {
            return Box::pin(async { Ok(false) });
        }
        entries.insert(key.to_owned(), Entry { value, expires });

        Box::pin(async { Ok(true) })
    }

    fn put<'a>(&'a self, key: &'a str, value: Value, ttl: Duration) -> BoxFuture<'a, Result<()>> {
        if ttl.is_zero() {
            self.entries().remove(key);
            return Box::pin(async { Ok(()) });
        }
        let Some(expires) = Instant::now().checked_add(ttl) else {
            return too_long();
        };
        self.entries()
            .insert(key.to_owned(), Entry { value, expires });

        Box::pin(async { Ok(()) })
    }

    fn forget<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<()>> {
        self.entries().remove(key);

        Box::pin(async { Ok(()) })
    }
}

fn storage() -> Error {
    Error::new(
        ErrorKind::Transient,
        Stage::Purchase,
        "the store that guards payments didn't answer",
    )
}

fn too_long<T: Send + 'static>() -> BoxFuture<'static, Result<T>> {
    Box::pin(async {
        Err(Error::validation(
            Stage::Purchase,
            "a guard's lifetime is too long",
        ))
    })
}

/// What a purchase bound to a gateway's payment, kept until the guard's lifetime ends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaymentBinding {
    /// The gateway the payment goes through.
    pub gateway: String,
    /// The gateway's id for the payment.
    pub transaction_id: String,
    /// The amount the purchase invoiced, when it had one.
    pub expected_amount: Option<Money>,
    /// The order or owner the purchase bound the payment to.
    pub subject: Option<String>,
}

/// A purchase's idempotency record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum PurchaseRecord {
    /// A request is talking to the gateway now.
    InFlight {
        /// The fingerprint of the invoice being paid.
        fingerprint: String,
    },
    /// The gateway started the payment.
    Completed {
        /// The fingerprint of the invoice that paid.
        fingerprint: String,
        /// What the gateway answered.
        result: PurchaseResult,
    },
}

/// Where a payment's verification stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum VerifyState {
    /// The payment was confirmed.
    Verified,
    /// The gateway may have confirmed the payment, so its state is unknown.
    Uncertain,
}

/// Calls one guard store, naming the step and gateway an error belongs to.
pub(crate) struct Guard<'a> {
    store: &'a dyn IdempotencyStore,
    stage: Stage,
    gateway: &'a str,
}

impl<'a> Guard<'a> {
    pub(crate) fn new(store: &'a dyn IdempotencyStore, stage: Stage, gateway: &'a str) -> Self {
        Self {
            store,
            stage,
            gateway,
        }
    }

    pub(crate) async fn get(&self, key: &str) -> Result<Option<Value>> {
        self.store.get(key).await.map_err(|error| self.own(error))
    }

    pub(crate) async fn add(&self, key: &str, value: Value, ttl: Duration) -> Result<bool> {
        self.store
            .add(key, value, ttl)
            .await
            .map_err(|error| self.own(error))
    }

    pub(crate) async fn put(&self, key: &str, value: Value, ttl: Duration) -> Result<()> {
        self.store
            .put(key, value, ttl)
            .await
            .map_err(|error| self.own(error))
    }

    pub(crate) async fn forget(&self, key: &str) {
        let _ = self.store.forget(key).await;
    }

    pub(crate) fn encode<T: Serialize>(&self, value: &T) -> Result<Value> {
        serde_json::to_value(value).map_err(|_| {
            Error::new(
                ErrorKind::Transient,
                self.stage,
                "a payment guard's record couldn't be encoded",
            )
            .with_gateway(self.gateway)
        })
    }

    fn own(&self, error: Error) -> Error {
        error.with_stage(self.stage).with_gateway(self.gateway)
    }
}

/// Decode a guard record, or `None` when the stored value isn't one.
pub(crate) fn decode<T: DeserializeOwned>(value: Value) -> Option<T> {
    serde_json::from_value(value).ok()
}

/// The hex SHA-256 digest of some bytes.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// The key a purchase's idempotency record is kept under.
pub(crate) fn purchase_key(gateway: &str, key: &str) -> String {
    format!(
        "multipay:idemp:purchase:{gateway}:{}",
        sha256_hex(key.as_bytes())
    )
}

/// The fingerprint of what a purchase asks for, so the same idempotency key with another invoice
/// is refused instead of answered with the earlier payment.
pub(crate) fn purchase_fingerprint(gateway: &str, invoice: &Invoice) -> String {
    let (amount, currency) = match invoice.total() {
        Ok(total) => (
            total.minor().to_string(),
            total.currency().code().to_owned(),
        ),
        Err(_) => (String::new(), String::new()),
    };
    let source = format!(
        "{}|{}|{}|{}|{}|{}",
        field(gateway),
        field(&amount),
        field(&currency),
        field(invoice.callback_url.as_deref().unwrap_or("")),
        field(invoice.subject.as_deref().unwrap_or("")),
        field(invoice.transaction_id.as_deref().unwrap_or("")),
    );

    sha256_hex(source.as_bytes())
}

/// The key a purchase's binding is kept under.
pub(crate) fn binding_key(gateway: &str, transaction_id: &str) -> String {
    format!(
        "multipay:binding:{gateway}:{}",
        sha256_hex(transaction_id.as_bytes())
    )
}

/// The key a verify's single-flight lock is kept under.
pub(crate) fn verify_lock_key(gateway: &str, transaction_id: &str) -> String {
    format!(
        "multipay:verify:lock:{gateway}:{}",
        sha256_hex(transaction_id.as_bytes())
    )
}

/// The key a verify's state is kept under.
pub(crate) fn verify_state_key(gateway: &str, transaction_id: &str) -> String {
    format!(
        "multipay:verify:state:{gateway}:{}",
        sha256_hex(transaction_id.as_bytes())
    )
}

/// The key that claims a gateway's reference for one transaction.
pub(crate) fn reference_key(gateway: &str, reference_id: &str) -> String {
    format!(
        "multipay:ref:{gateway}:{}",
        sha256_hex(reference_id.as_bytes())
    )
}

/// The key a webhook event is deduplicated under.
pub(crate) fn webhook_key(gateway: &str, event: &WebhookEvent, callback: &Callback) -> String {
    let digest = match event
        .event_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        Some(id) => sha256_hex(id.as_bytes()),
        None => {
            let transaction_id = event.transaction_id.as_deref().unwrap_or("");
            let reference_id = payload_reference(&event.payload).unwrap_or_default();
            let body = String::from_utf8_lossy(callback.raw_body());
            let source = format!(
                "{}|{}|{}|{}|{}",
                field(gateway),
                field(&event.event_type),
                field(transaction_id),
                field(&reference_id),
                field(&body),
            );

            sha256_hex(source.as_bytes())
        }
    };

    format!("multipay:webhook:{gateway}:{digest}")
}

/// A length-prefixed field, so `"ab"` and `"c"` never join the way `"a"` and `"bc"` do.
fn field(text: &str) -> String {
    format!("{}:{text}", text.len())
}

fn payload_reference(payload: &Value) -> Option<String> {
    let object = payload.as_object()?;

    for name in [
        "reference_id",
        "referenceId",
        "reference",
        "ref_id",
        "rrn",
        "RRN",
        "tracking_id",
        "trackId",
    ] {
        match object.get(name) {
            Some(Value::String(text)) if !text.is_empty() => return Some(text.clone()),
            Some(Value::Number(number)) => return Some(number.to_string()),
            _ => {}
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn memory_store_claims_once_and_expires() {
        let store = MemoryIdempotencyStore::default();

        assert!(
            store
                .add("k", Value::Bool(true), Duration::from_secs(60))
                .await
                .unwrap()
        );
        assert!(
            !store
                .add("k", Value::Bool(false), Duration::from_secs(60))
                .await
                .unwrap()
        );
        assert_eq!(store.get("k").await.unwrap(), Some(Value::Bool(true)));
        store.forget("k").await.unwrap();
        assert_eq!(store.get("k").await.unwrap(), None);
        assert!(
            store
                .add("k", Value::Bool(false), Duration::from_secs(60))
                .await
                .unwrap()
        );
        assert!(
            !store
                .add("z", Value::Bool(true), Duration::ZERO)
                .await
                .unwrap()
        );
    }

    #[test]
    fn a_fingerprint_names_every_part_of_the_purchase() {
        use crate::money::Currency;

        let base = Invoice::new()
            .amount(Money::from_minor(1_000, Currency::Irr))
            .transaction_id("order-1")
            .subject("owner-1")
            .callback_url("https://shop.test/callback");
        let first = purchase_fingerprint("local", &base);

        assert_eq!(first, purchase_fingerprint("local", &base));
        assert_ne!(first, purchase_fingerprint("offline", &base));
        assert_ne!(
            first,
            purchase_fingerprint("local", &base.clone().subject("owner-2"))
        );
        assert_ne!(
            first,
            purchase_fingerprint(
                "local",
                &base.clone().amount(Money::from_minor(1_001, Currency::Irr))
            )
        );
        assert_ne!(purchase_key("local", "key"), purchase_key("local", "other"));
    }
}
