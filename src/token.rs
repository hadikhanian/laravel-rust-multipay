//! What an application remembers about a payment between purchase and the gateway's answer.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::BoxFuture;
use crate::types::Invoice;

/// The start of every token's key in a store.
pub const TOKEN_KEY_PREFIX: &str = "multipay:token:";

/// How long a cache store keeps a token's claim after one caller takes it.
///
/// The claim outlives the read-and-delete window, so a second caller can't race the first.
pub const TOKEN_CLAIM_TTL: Duration = Duration::from_secs(60);

/// How much shorter than its lifetime a store keeps a token, so one read just before a payment
/// is due never turns out to have expired already.
pub const EXPIRY_SKEW: Duration = Duration::from_secs(30);

/// A payment's invoice and ids, kept from purchase until the gateway answers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaymentToken {
    /// The gateway the payment goes through.
    pub gateway: String,
    /// The gateway's id for the payment.
    pub transaction_id: String,
    /// The invoice the payment started from.
    pub invoice: Invoice,
}

impl PaymentToken {
    /// A token for one payment.
    #[must_use]
    pub fn new(
        gateway: impl Into<String>,
        transaction_id: impl Into<String>,
        invoice: Invoice,
    ) -> Self {
        Self {
            gateway: gateway.into(),
            transaction_id: transaction_id.into(),
            invoice,
        }
    }

    /// The token's key in a store.
    #[must_use]
    pub fn key(&self) -> String {
        token_key(&self.gateway, &self.transaction_id)
    }
}

/// The key a payment's token is kept under.
///
/// The transaction id is hashed, so a store's keys don't list the payments an application took.
#[must_use]
pub fn token_key(gateway: &str, transaction_id: &str) -> String {
    let digest = Sha256::digest(transaction_id.as_bytes());

    format!("{TOKEN_KEY_PREFIX}{gateway}:{}", hex::encode(digest))
}

/// How long a store keeps a token that was given this lifetime.
#[must_use]
pub fn kept_for(ttl: Duration) -> Duration {
    ttl.saturating_sub(EXPIRY_SKEW).max(Duration::from_secs(1))
}

/// Where an application keeps payments between purchase and the gateway's answer.
///
/// A token is read once: a second read finds nothing, so the same callback can't be verified
/// twice with the same stored invoice.
pub trait TokenStore: Send + Sync {
    /// Keep a token for this lifetime.
    fn put<'a>(&'a self, token: &'a PaymentToken, ttl: Duration) -> BoxFuture<'a, Result<()>>;

    /// Take the token of one payment, when it's still kept.
    fn take<'a>(
        &'a self,
        gateway: &'a str,
        transaction_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<PaymentToken>>>;
}

/// A store that keeps tokens in the application's cache.
#[derive(Debug, Clone, Copy, Default)]
pub struct LaravelCacheTokenStore;

impl TokenStore for LaravelCacheTokenStore {
    fn put<'a>(&'a self, token: &'a PaymentToken, ttl: Duration) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let key = token.key();
            let ttl = kept_for(ttl);

            if laravel::cache::add(&key, token, ttl)
                .await
                .map_err(|_| storage(Stage::Purchase))?
            {
                return Ok(());
            }

            let existing: Option<PaymentToken> = laravel::cache::get(&key)
                .await
                .map_err(|_| storage(Stage::Purchase))?;

            match existing {
                Some(existing) if existing == *token => Ok(()),
                Some(_) => Err(conflict(Stage::Purchase)),
                None => {
                    if laravel::cache::add(&key, token, ttl)
                        .await
                        .map_err(|_| storage(Stage::Purchase))?
                    {
                        return Ok(());
                    }

                    let existing: Option<PaymentToken> = laravel::cache::get(&key)
                        .await
                        .map_err(|_| storage(Stage::Purchase))?;

                    match existing {
                        Some(existing) if existing == *token => Ok(()),
                        _ => Err(conflict(Stage::Purchase)),
                    }
                }
            }
        })
    }

    fn take<'a>(
        &'a self,
        gateway: &'a str,
        transaction_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<PaymentToken>>> {
        Box::pin(async move {
            let claim = claimed_key(gateway, transaction_id);
            let claimed = laravel::cache::add(&claim, 1u8, kept_for(TOKEN_CLAIM_TTL))
                .await
                .map_err(|_| storage(Stage::Callback))?;

            if !claimed {
                return Ok(None);
            }

            let key = token_key(gateway, transaction_id);
            let token = laravel::cache::get::<PaymentToken>(&key)
                .await
                .map_err(|_| storage(Stage::Callback))?;

            if token.is_none() {
                let _ = laravel::cache::forget(&claim).await;
                return Ok(None);
            }

            laravel::cache::forget(&key)
                .await
                .map_err(|_| storage(Stage::Callback))?;

            Ok(token)
        })
    }
}

/// A store that keeps tokens in memory, for an application that runs in one process and for tests.
#[derive(Debug, Default)]
pub struct MemoryTokenStore {
    tokens: Mutex<HashMap<String, (PaymentToken, Instant)>>,
}

impl TokenStore for MemoryTokenStore {
    fn put<'a>(&'a self, token: &'a PaymentToken, ttl: Duration) -> BoxFuture<'a, Result<()>> {
        let key = token.key();
        let token = token.clone();
        let Some(expires) = Instant::now().checked_add(kept_for(ttl)) else {
            return Box::pin(async {
                Err(Error::validation(
                    Stage::Purchase,
                    "a payment's lifetime is too long",
                ))
            });
        };
        let now = Instant::now();
        let mut tokens = self.tokens.lock().unwrap_or_else(|lock| lock.into_inner());

        if let Some((existing, existing_expires)) = tokens.get(&key)
            && *existing_expires > now
        {
            return if existing == &token {
                Box::pin(async { Ok(()) })
            } else {
                Box::pin(async { Err(conflict(Stage::Purchase)) })
            };
        }

        tokens.insert(key, (token, expires));

        Box::pin(async { Ok(()) })
    }

    fn take<'a>(
        &'a self,
        gateway: &'a str,
        transaction_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<PaymentToken>>> {
        let key = token_key(gateway, transaction_id);

        let token = self
            .tokens
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .remove(&key)
            .filter(|(_, expires)| *expires > Instant::now())
            .map(|(token, _)| token);

        Box::pin(async move { Ok(token) })
    }
}

/// The key that claims a payment's token for the one caller allowed to read it.
fn claimed_key(gateway: &str, transaction_id: &str) -> String {
    let digest = Sha256::digest(transaction_id.as_bytes());

    format!(
        "{TOKEN_KEY_PREFIX}claimed:{gateway}:{}",
        hex::encode(digest)
    )
}

fn storage(stage: Stage) -> Error {
    Error::new(
        ErrorKind::Transient,
        stage,
        "the store that keeps payments between purchase and the callback didn't answer",
    )
}

fn conflict(stage: Stage) -> Error {
    Error::new(
        ErrorKind::IdempotencyConflict,
        stage,
        "a payment can't be given another invoice while its first one is kept",
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn token(id: &str) -> PaymentToken {
        PaymentToken::new(
            "local",
            id,
            Invoice::new().detail("orderId", serde_json::json!(7)),
        )
    }

    #[tokio::test]
    async fn a_token_is_kept_under_a_hashed_key_and_read_once() {
        let store = Arc::new(MemoryTokenStore::default());

        store
            .put(&token("1234567"), Duration::from_secs(600))
            .await
            .unwrap();
        assert_eq!(
            token_key("local", "1234567"),
            "multipay:token:local:8bb0cf6eb9b17d0f7d22b456f121257dc1254e1f01665370476383ea776df414"
        );
        assert!(!token_key("local", "1234567").contains("1234567"));
        assert_eq!(
            store.take("local", "1234567").await.unwrap(),
            Some(token("1234567"))
        );
        assert_eq!(store.take("local", "1234567").await.unwrap(), None);
        assert_eq!(store.take("offline", "1234567").await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_token_is_kept_for_less_than_its_lifetime() {
        let store = MemoryTokenStore::default();

        assert_eq!(kept_for(Duration::from_secs(600)), Duration::from_secs(570));
        assert_eq!(kept_for(Duration::from_secs(5)), Duration::from_secs(1));

        store
            .put(&token("1"), Duration::from_secs(1))
            .await
            .unwrap();
        assert!(store.take("local", "1").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn a_kept_token_isnt_overwritten_by_another_invoice() {
        use crate::money::{Currency, Money};

        let store = MemoryTokenStore::default();
        let ttl = Duration::from_secs(600);

        store.put(&token("1"), ttl).await.unwrap();
        store.put(&token("1"), ttl).await.unwrap();

        let other = PaymentToken::new(
            "local",
            "1",
            Invoice::new().amount(Money::from_minor(9_000, Currency::Irr)),
        );
        let error = store.put(&other, ttl).await.unwrap_err();

        assert_eq!(error.kind(), ErrorKind::IdempotencyConflict);
    }

    #[tokio::test]
    async fn the_cache_store_refuses_to_replace_a_kept_invoice() {
        use crate::money::{Currency, Money};

        crate::drivers::testing::with_env(
            vec![("CACHE_STORE", "memory"), ("BCRYPT_ROUNDS", "4")],
            || async {
                let store = LaravelCacheTokenStore;
                let ttl = Duration::from_secs(600);

                store.put(&token("1"), ttl).await.unwrap();
                store.put(&token("1"), ttl).await.unwrap();

                let other = PaymentToken::new(
                    "local",
                    "1",
                    Invoice::new().amount(Money::from_minor(9_000, Currency::Irr)),
                );
                let error = store.put(&other, ttl).await.unwrap_err();

                assert_eq!(error.kind(), ErrorKind::IdempotencyConflict);
                assert_eq!(
                    store.take("local", "1").await.unwrap(),
                    Some(token("1")),
                    "the first invoice stays kept"
                );
            },
        )
        .await;
    }

    #[tokio::test]
    async fn a_take_before_a_put_does_not_claim_the_token() {
        crate::drivers::testing::with_env(
            vec![("CACHE_STORE", "memory"), ("BCRYPT_ROUNDS", "4")],
            || async {
                let store = LaravelCacheTokenStore;

                assert_eq!(store.take("local", "1").await.unwrap(), None);

                store
                    .put(&token("1"), Duration::from_secs(600))
                    .await
                    .unwrap();
                assert_eq!(store.take("local", "1").await.unwrap(), Some(token("1")));
            },
        )
        .await;
    }

    #[tokio::test]
    async fn the_cache_store_keeps_a_token_in_the_application() {
        crate::drivers::testing::with_env(
            vec![("CACHE_STORE", "memory"), ("BCRYPT_ROUNDS", "4")],
            || async {
                let store = LaravelCacheTokenStore;

                store
                    .put(&token("1234567"), Duration::from_secs(600))
                    .await
                    .unwrap();
                assert_eq!(
                    store.take("local", "1234567").await.unwrap(),
                    Some(token("1234567"))
                );
                assert_eq!(store.take("local", "1234567").await.unwrap(), None);
            },
        )
        .await;
    }
}
