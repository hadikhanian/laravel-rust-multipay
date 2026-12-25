//! What a gateway can do, and how one answers.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::error::{Error, Result, Stage};
use crate::types::{
    BalanceResult, Callback, CancelResult, DeliverRequest, EligibilityRequest, EligibilityResult,
    Invoice, PurchaseResult, Receipt, RefundRequest, RefundResult, ReverseResult, SettleRequest,
    SettleResult, StatusResult, UpdateCartRequest, UpdateCartResult, VerifyRequest, WebhookEvent,
};

/// A future a driver returns, so drivers stay object-safe without another dependency.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What a gateway can do.
///
/// A gateway that doesn't support a capability fails with an [`ErrorKind::Unsupported`](crate::ErrorKind::Unsupported) error
/// instead of pretending, so a caller learns about the limit before it moves money.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Capability {
    /// Starting a payment.
    Purchase,
    /// Confirming that the buyer paid.
    Verify,
    /// Moving a verified payment into the account.
    Settle,
    /// Undoing a payment that hasn't settled.
    Reverse,
    /// Giving a payment back.
    Refund,
    /// Cancelling a payment.
    Cancel,
    /// Reading a payment's state.
    Status,
    /// Asking whether a gateway accepts a payment first.
    Eligible,
    /// Changing a payment before the buyer pays.
    Update,
    /// Reporting a delivery to a buy-now-pay-later gateway.
    Deliver,
    /// Reading the account's balance.
    Balance,
    /// Reading a webhook's signature.
    Webhook,
}

impl Capability {
    /// The capability's name, as an error message shows it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Purchase => "purchase",
            Self::Verify => "verify",
            Self::Settle => "settle",
            Self::Reverse => "reverse",
            Self::Refund => "refund",
            Self::Cancel => "cancel",
            Self::Status => "status",
            Self::Eligible => "eligibility",
            Self::Update => "cart updates",
            Self::Deliver => "delivery",
            Self::Balance => "balance",
            Self::Webhook => "webhooks",
        }
    }

    /// The step an operation of this capability belongs to.
    pub(crate) const fn stage(self) -> Stage {
        match self {
            Self::Purchase => Stage::Purchase,
            Self::Verify => Stage::Verify,
            Self::Settle => Stage::Settle,
            Self::Reverse => Stage::Reverse,
            Self::Refund => Stage::Refund,
            Self::Cancel => Stage::Cancel,
            Self::Status => Stage::Status,
            Self::Eligible => Stage::Eligible,
            Self::Update => Stage::Update,
            Self::Deliver => Stage::Deliver,
            Self::Balance => Stage::Balance,
            Self::Webhook => Stage::Webhook,
        }
    }
}

impl fmt::Display for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One gateway's operations.
///
/// A driver implements what its gateway actually offers. Everything else answers an
/// [`ErrorKind::Unsupported`](crate::ErrorKind::Unsupported) error, so a caller never mistakes a silent no-op for a refund.
pub trait Driver: Send + Sync {
    /// The gateway's name, as configuration spells it.
    fn name(&self) -> &'static str;

    /// What the gateway offers.
    fn capabilities(&self) -> &'static [Capability];

    /// Whether the gateway offers this capability.
    fn supports(&self, capability: Capability) -> bool {
        self.capabilities().contains(&capability)
    }

    /// The gateway's id for the payment in a callback.
    ///
    /// # Errors
    ///
    /// Fails when the callback carries no id this gateway sends.
    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        let _ = callback;

        Err(Error::validation(
            Stage::Callback,
            format!(
                "`{}` doesn't name a transaction id in its callback",
                self.name()
            ),
        ))
    }

    /// Start a payment.
    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>>;

    /// Confirm that the buyer paid.
    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>>;

    /// Move a verified payment into the account.
    fn settle<'a>(&'a self, request: &'a SettleRequest) -> BoxFuture<'a, Result<SettleResult>> {
        let _ = request;

        unsupported(self.name(), Capability::Settle)
    }

    /// Undo a payment that hasn't settled.
    fn reverse<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<ReverseResult>> {
        let _ = transaction_id;

        unsupported(self.name(), Capability::Reverse)
    }

    /// Give a payment back.
    fn refund<'a>(&'a self, request: &'a RefundRequest) -> BoxFuture<'a, Result<RefundResult>> {
        let _ = request;

        unsupported(self.name(), Capability::Refund)
    }

    /// Cancel a payment.
    fn cancel<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<CancelResult>> {
        let _ = transaction_id;

        unsupported(self.name(), Capability::Cancel)
    }

    /// Read a payment's state.
    fn status<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<StatusResult>> {
        let _ = transaction_id;

        unsupported(self.name(), Capability::Status)
    }

    /// Ask whether the gateway takes a payment.
    fn eligible<'a>(
        &'a self,
        request: &'a EligibilityRequest,
    ) -> BoxFuture<'a, Result<EligibilityResult>> {
        let _ = request;

        unsupported(self.name(), Capability::Eligible)
    }

    /// Change a payment before the buyer pays.
    fn update<'a>(
        &'a self,
        request: &'a UpdateCartRequest,
    ) -> BoxFuture<'a, Result<UpdateCartResult>> {
        let _ = request;

        unsupported(self.name(), Capability::Update)
    }

    /// Report a delivery to a buy-now-pay-later gateway.
    fn deliver<'a>(&'a self, request: &'a DeliverRequest) -> BoxFuture<'a, Result<()>> {
        let _ = request;

        unsupported(self.name(), Capability::Deliver)
    }

    /// Read the account's balance.
    fn balance(&self) -> BoxFuture<'_, Result<BalanceResult>> {
        unsupported(self.name(), Capability::Balance)
    }

    /// Read a webhook the gateway signed.
    fn verify_webhook<'a>(&'a self, callback: &'a Callback) -> BoxFuture<'a, Result<WebhookEvent>> {
        let _ = callback;

        unsupported(self.name(), Capability::Webhook)
    }
}

/// The drivers an application can call by name, beyond the ones this crate ships.
///
/// ```no_run
/// use std::sync::Arc;
/// # struct Custom;
/// # impl laravel_multipay::Driver for Custom {
/// #     fn name(&self) -> &'static str { "custom" }
/// #     fn capabilities(&self) -> &'static [laravel_multipay::Capability] { &[] }
/// #     fn purchase<'a>(&'a self, _: &'a laravel_multipay::Invoice)
/// #         -> laravel_multipay::BoxFuture<'a, laravel_multipay::Result<laravel_multipay::PurchaseResult>> {
/// #         unimplemented!()
/// #     }
/// #     fn verify<'a>(&'a self, _: &'a laravel_multipay::VerifyRequest)
/// #         -> laravel_multipay::BoxFuture<'a, laravel_multipay::Result<laravel_multipay::Receipt>> {
/// #         unimplemented!()
/// #     }
/// # }
/// # async fn register() {
/// use laravel_multipay::DriverRegistry;
///
/// let registry = laravel::resolve::<DriverRegistry>().await.unwrap();
/// registry.register("custom", Arc::new(Custom));
/// # }
/// ```
#[derive(Debug, Default)]
pub struct DriverRegistry {
    drivers: std::sync::Mutex<BTreeMap<String, Arc<dyn Driver>>>,
}

impl DriverRegistry {
    /// A registry with no driver of its own.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a driver under a name, replacing the one under that name.
    ///
    /// A name this crate ships is answered by this driver from then on in the application.
    pub fn register(&self, name: impl Into<String>, driver: Arc<dyn Driver>) {
        self.drivers
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .insert(name.into(), driver);
    }

    /// The driver under a name, when the application registered one.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<Arc<dyn Driver>> {
        self.drivers
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .get(name)
            .cloned()
    }

    /// The names of the drivers the application registered.
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        self.drivers
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .keys()
            .cloned()
            .collect()
    }
}

fn unsupported<T: 'static>(
    gateway: &'static str,
    capability: Capability,
) -> BoxFuture<'static, Result<T>> {
    Box::pin(async move { Err(Error::unsupported(gateway, capability, capability.stage())) })
}

impl fmt::Debug for dyn Driver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Driver")
            .field("name", &self.name())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorKind;

    struct PurchaseOnly;

    impl Driver for PurchaseOnly {
        fn name(&self) -> &'static str {
            "purchase-only"
        }

        fn capabilities(&self) -> &'static [Capability] {
            &[Capability::Purchase, Capability::Verify]
        }

        fn purchase<'a>(&'a self, _: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
            Box::pin(async { Err(Error::new(ErrorKind::Refused, Stage::Purchase, "not today")) })
        }

        fn verify<'a>(&'a self, _: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
            Box::pin(async { Ok(Receipt::new("1")) })
        }
    }

    #[tokio::test]
    async fn an_operation_a_driver_lacks_fails_before_any_request() {
        let driver = PurchaseOnly;

        assert!(!driver.supports(Capability::Refund));
        assert!(driver.supports(Capability::Verify));

        for error in [
            driver.settle(&SettleRequest::new("1")).await.unwrap_err(),
            driver.reverse("1").await.unwrap_err(),
            driver.refund(&RefundRequest::new("1")).await.unwrap_err(),
            driver.cancel("1").await.unwrap_err(),
            driver.status("1").await.unwrap_err(),
            driver.balance().await.unwrap_err(),
            driver.verify_webhook(&Callback::new()).await.unwrap_err(),
        ] {
            assert_eq!(error.kind(), ErrorKind::Unsupported, "{error}");
            assert_eq!(error.gateway(), Some("purchase-only"));
        }
        assert!(driver.extract_transaction_id(&Callback::new()).is_err());
        assert_eq!(
            driver
                .verify(&VerifyRequest::new("1", Callback::new()))
                .await
                .unwrap(),
            Receipt::new("1")
        );
    }

    #[test]
    fn a_registry_holds_the_drivers_an_application_adds() {
        let registry = DriverRegistry::new();

        assert!(registry.get("purchase-only").is_none());
        registry.register("purchase-only", Arc::new(PurchaseOnly));
        assert_eq!(registry.names(), ["purchase-only"]);
        assert_eq!(
            registry.get("purchase-only").unwrap().name(),
            "purchase-only"
        );
    }
}
