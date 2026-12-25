//! What a payment operation tells a log and an application that watches payments.

use std::sync::{Arc, Mutex};

use tracing::Instrument;

use crate::error::{Error, ErrorReport, Stage};
use crate::gateway::Capability;
use crate::money::Money;

const TARGET: &str = "laravel_multipay";

/// A payment started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PurchaseEvent<'a> {
    /// The gateway the payment goes through.
    pub gateway: &'a str,
    /// The gateway's id for the payment.
    pub transaction_id: &'a str,
    /// What the payment is for.
    pub amount: Option<Money>,
}

/// How confirming a payment ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyOutcome {
    /// The gateway confirmed the payment.
    Paid,
    /// The buyer left without paying.
    Cancelled,
    /// The gateway didn't confirm the payment.
    Refused,
    /// The payment was confirmed before.
    AlreadyVerified,
    /// The gateway's answer couldn't be checked, so the payment's state is unknown.
    Uncertain,
}

impl VerifyOutcome {
    /// What an error at verify ended in.
    #[must_use]
    pub fn from_error(error: &Error) -> Self {
        match error.kind() {
            crate::error::ErrorKind::UserCancelled => Self::Cancelled,
            crate::error::ErrorKind::AlreadyVerified => Self::AlreadyVerified,
            crate::error::ErrorKind::Uncertain => Self::Uncertain,
            _ => Self::Refused,
        }
    }
}

/// A confirmation of a payment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyEvent<'a> {
    /// The gateway the payment goes through.
    pub gateway: &'a str,
    /// The gateway's id for the payment, when it's known.
    pub transaction_id: Option<&'a str>,
    /// How the confirmation ended.
    pub outcome: VerifyOutcome,
}

/// Any other operation on a payment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LifecycleEvent<'a> {
    /// The gateway the payment goes through.
    pub gateway: &'a str,
    /// The operation that ran.
    pub operation: Capability,
    /// The gateway's id for the payment, when it's known.
    pub transaction_id: Option<&'a str>,
    /// Whether the gateway did the operation.
    pub succeeded: bool,
}

/// An application's own record of payments.
///
/// An observer receives ids, amounts and outcomes. It never receives a credential, a callback's
/// values, or a card number.
///
/// ```no_run
/// use std::sync::Arc;
/// use laravel_multipay::telemetry::{Observer, Observers};
///
/// struct Audit;
///
/// impl Observer for Audit {
///     fn on_error(&self, report: &laravel_multipay::ErrorReport<'_>) {
///         eprintln!("{report:?}");
///     }
/// }
///
/// # async fn watch() {
/// let observers = laravel::resolve::<Observers>().await.unwrap();
/// observers.add(Arc::new(Audit));
/// # }
/// ```
pub trait Observer: Send + Sync {
    /// A payment started.
    fn on_purchase(&self, event: &PurchaseEvent<'_>) {
        let _ = event;
    }

    /// A payment was confirmed, or wasn't.
    fn on_verify(&self, event: &VerifyEvent<'_>) {
        let _ = event;
    }

    /// An operation failed.
    fn on_error(&self, report: &ErrorReport<'_>) {
        let _ = report;
    }

    /// Another operation ran on a payment.
    fn on_lifecycle(&self, event: &LifecycleEvent<'_>) {
        let _ = event;
    }
}

/// The observers the package registers in the application's container.
#[derive(Default)]
pub struct Observers {
    observers: Mutex<Vec<Arc<dyn Observer>>>,
}

impl Observers {
    /// A container service with no observer.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add an observer, which every later operation reports to.
    pub fn add(&self, observer: Arc<dyn Observer>) {
        self.observers
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .push(observer);
    }
}

impl Observer for Observers {
    fn on_purchase(&self, event: &PurchaseEvent<'_>) {
        self.each(|observer| observer.on_purchase(event));
    }

    fn on_verify(&self, event: &VerifyEvent<'_>) {
        self.each(|observer| observer.on_verify(event));
    }

    fn on_error(&self, report: &ErrorReport<'_>) {
        self.each(|observer| observer.on_error(report));
    }

    fn on_lifecycle(&self, event: &LifecycleEvent<'_>) {
        self.each(|observer| observer.on_lifecycle(event));
    }
}

impl Observers {
    fn each(&self, notify: impl Fn(&dyn Observer)) {
        for observer in self
            .observers
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .iter()
        {
            notify(observer.as_ref());
        }
    }
}

impl std::fmt::Debug for Observers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Observers")
            .field(
                "count",
                &self
                    .observers
                    .lock()
                    .unwrap_or_else(|lock| lock.into_inner())
                    .len(),
            )
            .finish()
    }
}

/// Report to the application's observers, when it registered any.
pub(crate) async fn notify(report: impl FnOnce(&Observers)) {
    if let Ok(observers) = laravel::resolve::<Observers>().await {
        report(&observers);
    }
}

/// The span an operation runs inside, which names its step and its gateway.
#[must_use]
pub fn span(stage: Stage, gateway: &str) -> tracing::Span {
    tracing::info_span!(
        target: TARGET,
        "multipay",
        otel.name = format!("multipay {}", stage.as_str()),
        multipay.stage = stage.as_str(),
        multipay.gateway = gateway,
    )
}

/// Run an operation inside its span.
pub(crate) async fn traced<T>(
    stage: Stage,
    gateway: &str,
    operation: impl std::future::Future<Output = T> + Send,
) -> T {
    operation.instrument(span(stage, gateway)).await
}

/// Log that a gateway did an operation.
pub(crate) fn succeeded(stage: Stage, gateway: &str, transaction_id: Option<&str>) {
    tracing::info!(
        target: TARGET,
        stage = stage.as_str(),
        gateway,
        transaction_id,
        "the gateway did the operation",
    );
}

/// Log that an operation failed. The error's message is the only text logged, and drivers keep
/// credentials and card numbers out of it.
pub(crate) fn failed(error: &Error) {
    tracing::warn!(
        target: TARGET,
        kind = error.kind().as_str(),
        stage = error.stage().as_str(),
        gateway = error.gateway(),
        transaction_id = error.transaction_id(),
        http_status = error.http_status(),
        "{}",
        error.message(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::testing::with_env;
    use crate::error::ErrorKind;

    #[derive(Default)]
    struct Recorder(Mutex<Vec<String>>);

    impl Recorder {
        fn seen(&self) -> Vec<String> {
            self.0.lock().unwrap().clone()
        }
    }

    impl Observer for Recorder {
        fn on_purchase(&self, event: &PurchaseEvent<'_>) {
            self.0.lock().unwrap().push(format!(
                "purchase {} {:?}",
                event.transaction_id, event.amount
            ));
        }

        fn on_verify(&self, event: &VerifyEvent<'_>) {
            self.0.lock().unwrap().push(format!(
                "verify {:?} {:?}",
                event.transaction_id, event.outcome
            ));
        }

        fn on_error(&self, report: &ErrorReport<'_>) {
            self.0.lock().unwrap().push(format!("error {report:?}"));
        }

        fn on_lifecycle(&self, event: &LifecycleEvent<'_>) {
            self.0.lock().unwrap().push(format!(
                "lifecycle {} {}",
                event.operation.as_str(),
                event.succeeded
            ));
        }
    }

    #[tokio::test]
    async fn observers_of_an_application_see_ids_and_outcomes() {
        with_env(Vec::<(&str, &str)>::new(), || async {
            let observers = laravel::resolve::<Observers>().await.unwrap();
            let recorder = Arc::new(Recorder::default());

            observers.add(Arc::clone(&recorder) as Arc<dyn Observer>);
            notify(|observers| {
                observers.on_purchase(&PurchaseEvent {
                    gateway: "local",
                    transaction_id: "1234567",
                    amount: Some(Money::from_minor(1_000, crate::money::Currency::Irr)),
                });
                observers.on_verify(&VerifyEvent {
                    gateway: "local",
                    transaction_id: Some("1234567"),
                    outcome: VerifyOutcome::from_error(&Error::new(
                        ErrorKind::Uncertain,
                        Stage::Verify,
                        "no answer",
                    )),
                });
                observers.on_lifecycle(&LifecycleEvent {
                    gateway: "local",
                    operation: Capability::Refund,
                    transaction_id: None,
                    succeeded: false,
                });
            })
            .await;

            let seen = recorder.seen();
            assert_eq!(
                seen,
                [
                    "purchase 1234567 Some(Money { minor: 1000, currency: Irr })".to_owned(),
                    "verify Some(\"1234567\") Uncertain".to_owned(),
                    "lifecycle refund false".to_owned(),
                ]
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_verify_error_names_how_the_confirmation_ended() {
        for (kind, outcome) in [
            (ErrorKind::UserCancelled, VerifyOutcome::Cancelled),
            (ErrorKind::AlreadyVerified, VerifyOutcome::AlreadyVerified),
            (ErrorKind::Uncertain, VerifyOutcome::Uncertain),
            (ErrorKind::AmountMismatch, VerifyOutcome::Refused),
        ] {
            assert_eq!(
                VerifyOutcome::from_error(&Error::new(kind, Stage::Verify, "x")),
                outcome
            );
        }
    }
}
