//! A stand-in for every gateway, so a test sees what an application paid and how it ended.
//!
//! The stand-in belongs to one application's container, so two tests that run at the same time
//! never see each other's payments.

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value;

use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::money::{Currency, Money};
use crate::types::{
    BalanceResult, Callback, CancelResult, DeliverRequest, EligibilityRequest, EligibilityResult,
    Invoice, PaymentAction, PaymentStatus, PurchaseResult, Receipt, RefundRequest, RefundResult,
    ReverseResult, SettleRequest, SettleResult, StatusResult, UpdateCartRequest, UpdateCartResult,
    VerifyRequest, WebhookEvent,
};

const CAPABILITIES: &[Capability] = &[
    Capability::Purchase,
    Capability::Verify,
    Capability::Settle,
    Capability::Reverse,
    Capability::Refund,
    Capability::Cancel,
    Capability::Status,
    Capability::Eligible,
    Capability::Update,
    Capability::Deliver,
    Capability::Balance,
    Capability::Webhook,
];

/// One operation an application ran against a gateway.
#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    /// The gateway the application named.
    pub gateway: String,
    /// The operation, as [`Capability::as_str`] names it.
    pub operation: &'static str,
    /// The gateway's id for the payment, when the operation names one.
    pub transaction_id: Option<String>,
    /// What the operation is for, when the application said.
    pub amount: Option<Money>,
    /// The invoice a payment started from.
    pub invoice: Option<Invoice>,
    /// Whether the gateway's answer said the buyer gave up.
    pub cancelled: bool,
}

/// How a confirmation ends when a test scripted it.
#[derive(Clone)]
enum Confirm {
    Receipt(Receipt),
    AlreadyVerified,
    Uncertain,
    Refused,
    Cancelled,
}

/// What a purchase answers when a test scripted it.
type PurchaseAnswer = Box<dyn Fn(&Invoice) -> Result<PurchaseResult> + Send + Sync>;

/// What a test scripted in place of a gateway's answers.
struct Script {
    purchase: Option<PurchaseAnswer>,
    confirm: Option<Confirm>,
    failure: Option<Error>,
}

impl Script {
    fn new() -> Self {
        Self {
            purchase: None,
            confirm: None,
            failure: None,
        }
    }
}

struct Recording {
    active: AtomicBool,
    payments: AtomicU64,
    calls: Mutex<Vec<Call>>,
    script: Mutex<Script>,
}

impl Recording {
    fn new() -> Self {
        Self {
            active: AtomicBool::new(false),
            payments: AtomicU64::new(0),
            calls: Mutex::new(Vec::new()),
            script: Mutex::new(Script::new()),
        }
    }
}

impl fmt::Debug for Recording {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Recording").finish_non_exhaustive()
    }
}

impl Recording {
    pub(crate) fn driver(self: &Arc<Self>, gateway: &str) -> Arc<dyn Driver> {
        Arc::new(FakeDriver {
            recording: Arc::clone(self),
            gateway: gateway.to_owned(),
        })
    }
}

/// The recordings the package keeps in the application's container.
#[derive(Debug, Default)]
pub struct Fakes {
    current: Mutex<Option<Arc<Recording>>>,
}

impl Fakes {
    /// A container service with no active recording.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn install(&self) -> Arc<Recording> {
        let recording = Arc::new(Recording::new());
        recording.active.store(true, Ordering::SeqCst);
        *self.current.lock().unwrap_or_else(|lock| lock.into_inner()) =
            Some(Arc::clone(&recording));

        recording
    }
}

/// The driver that answers in place of a gateway, when a stand-in is active.
pub(crate) async fn driver(gateway: &str) -> Option<Arc<dyn Driver>> {
    active().await.map(|recording| recording.driver(gateway))
}

/// The recording of the current application, when a stand-in is active.
async fn active() -> Option<Arc<Recording>> {
    let fakes = laravel::resolve::<Fakes>().await.ok()?;
    let current = fakes
        .current
        .lock()
        .unwrap_or_else(|lock| lock.into_inner())
        .clone()?;

    current.active.load(Ordering::SeqCst).then_some(current)
}

/// The driver that answers in place of a gateway.
struct FakeDriver {
    recording: Arc<Recording>,
    gateway: String,
}

impl FakeDriver {
    fn call(&self, operation: Capability, transaction_id: Option<String>) -> Call {
        Call {
            gateway: self.gateway.clone(),
            operation: operation.as_str(),
            transaction_id,
            amount: None,
            invoice: None,
            cancelled: false,
        }
    }

    /// The failure a test scripted, as a copy this call can return.
    ///
    /// A scripted error isn't `Clone`, because its source is a boxed error, so what a test
    /// branches on is copied: the kind, the step, the message and the ids.
    fn scripted_failure(&self) -> Option<Error> {
        let script = self
            .recording
            .script
            .lock()
            .unwrap_or_else(|lock| lock.into_inner());
        let error = script.failure.as_ref()?;
        let mut copy = Error::new(error.kind(), error.stage(), error.message());

        if let Some(gateway) = error.gateway() {
            copy = copy.with_gateway(gateway);
        }
        if let Some(code) = error.provider_code() {
            copy = copy.with_provider_code(code);
        }
        if let Some(id) = error.transaction_id() {
            copy = copy.with_transaction_id(id);
        }
        if let Some(status) = error.http_status() {
            copy = copy.with_http_status(status);
        }

        Some(copy)
    }

    /// Record a call and answer it: the scripted failure, or `answer`.
    fn answer<'a, T: Send + 'a>(
        &'a self,
        call: Call,
        answer: impl FnOnce() -> T + Send + 'a,
    ) -> BoxFuture<'a, Result<T>> {
        self.recording
            .calls
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .push(call);

        let failure = self.scripted_failure();

        Box::pin(async move {
            match failure {
                Some(error) => Err(error),
                None => Ok(answer()),
            }
        })
    }

    /// Record a call and answer it with its own outcome, unless a failure was scripted.
    fn tried<'a, T: Send + 'a>(
        &'a self,
        call: Call,
        answer: impl FnOnce() -> Result<T> + Send + 'a,
    ) -> BoxFuture<'a, Result<T>> {
        self.recording
            .calls
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .push(call);

        let failure = self.scripted_failure();

        Box::pin(async move {
            match failure {
                Some(error) => Err(error),
                None => answer(),
            }
        })
    }

    fn receipt(request: &VerifyRequest) -> Receipt {
        let mut receipt = Receipt::new(&request.transaction_id);

        receipt.reference_id = Some(format!("{}-reference", request.transaction_id));
        receipt.amount = request.expected_amount().ok().flatten();

        receipt
    }
}

impl Driver for FakeDriver {
    fn name(&self) -> &'static str {
        "fake"
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("transactionId")
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `transactionId`")
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        let mut call = self.call(Capability::Purchase, None);

        call.amount = invoice.total().ok();
        call.invoice = Some(invoice.clone());
        let number = self.recording.payments.fetch_add(1, Ordering::SeqCst) + 1;
        let invoice = invoice.clone();
        let script = self
            .recording
            .script
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .purchase
            .as_ref()
            .map(|answer| answer(&invoice));

        let transaction_id = format!("{number:07}");

        self.tried(call, move || match script {
            Some(result) => result,
            None => Ok(PurchaseResult {
                transaction_id: transaction_id.clone(),
                action: PaymentAction::Redirect(format!("https://pay.fake.test/{transaction_id}")),
            }),
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        let id = request.transaction_id.clone();
        let gateway = self.gateway.clone();
        let mut call = self.call(Capability::Verify, Some(request.transaction_id.clone()));

        call.amount = request.expected_amount().ok().flatten();
        call.invoice = request.invoice.clone();
        call.cancelled = request.callback.flagged("cancel");
        let confirm = self
            .recording
            .script
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .confirm
            .clone();
        self.tried(call, move || match confirm {
            Some(Confirm::Receipt(receipt)) => Ok(receipt),
            Some(Confirm::AlreadyVerified) => Err(said(
                ErrorKind::AlreadyVerified,
                "the payment was confirmed before",
                &gateway,
                &id,
            )),
            Some(Confirm::Uncertain) => Err(said(
                ErrorKind::Uncertain,
                "the gateway didn't say whether the payment is confirmed",
                &gateway,
                &id,
            )),
            Some(Confirm::Refused) => Err(said(
                ErrorKind::Refused,
                "the gateway refused the payment",
                &gateway,
                &id,
            )),
            Some(Confirm::Cancelled) => Err(said(
                ErrorKind::UserCancelled,
                "the buyer gave up",
                &gateway,
                &id,
            )),
            None => Ok(Self::receipt(request)),
        })
    }

    fn settle<'a>(&'a self, request: &'a SettleRequest) -> BoxFuture<'a, Result<SettleResult>> {
        let mut settled = SettleResult::new(&request.transaction_id);

        settled.reference_id = Some(format!("{}-settle", request.transaction_id));
        self.answer(
            self.call(Capability::Settle, Some(request.transaction_id.clone())),
            || settled,
        )
    }

    fn reverse<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<ReverseResult>> {
        self.answer(
            self.call(Capability::Reverse, Some(transaction_id.to_owned())),
            || ReverseResult {
                transaction_id: transaction_id.to_owned(),
                reversed: true,
            },
        )
    }

    fn refund<'a>(&'a self, request: &'a RefundRequest) -> BoxFuture<'a, Result<RefundResult>> {
        let mut refunded = RefundResult::new(&request.transaction_id);

        refunded.reference_id = Some(format!("{}-refund", request.transaction_id));
        refunded.amount = request.amount;
        self.answer(
            self.call(Capability::Refund, Some(request.transaction_id.clone())),
            || refunded,
        )
    }

    fn cancel<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<CancelResult>> {
        self.answer(
            self.call(Capability::Cancel, Some(transaction_id.to_owned())),
            || CancelResult {
                transaction_id: transaction_id.to_owned(),
                cancelled: true,
            },
        )
    }

    fn status<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<StatusResult>> {
        self.answer(
            self.call(Capability::Status, Some(transaction_id.to_owned())),
            || StatusResult {
                transaction_id: transaction_id.to_owned(),
                status: PaymentStatus::Paid,
                provider_status: None,
                amount: None,
            },
        )
    }

    fn eligible<'a>(
        &'a self,
        _request: &'a EligibilityRequest,
    ) -> BoxFuture<'a, Result<EligibilityResult>> {
        self.answer(self.call(Capability::Eligible, None), || {
            EligibilityResult::eligible()
        })
    }

    fn update<'a>(
        &'a self,
        request: &'a UpdateCartRequest,
    ) -> BoxFuture<'a, Result<UpdateCartResult>> {
        self.answer(
            self.call(Capability::Update, Some(request.transaction_id.clone())),
            || UpdateCartResult {
                transaction_id: request.transaction_id.clone(),
                action: None,
            },
        )
    }

    fn deliver<'a>(&'a self, request: &'a DeliverRequest) -> BoxFuture<'a, Result<()>> {
        self.answer(
            self.call(Capability::Deliver, Some(request.transaction_id.clone())),
            || (),
        )
    }

    fn balance(&self) -> BoxFuture<'_, Result<BalanceResult>> {
        self.answer(self.call(Capability::Balance, None), || BalanceResult {
            amount: Money::zero(Currency::Irr),
        })
    }

    fn verify_webhook<'a>(&'a self, callback: &'a Callback) -> BoxFuture<'a, Result<WebhookEvent>> {
        let payload = callback.json().unwrap_or(Value::Null);

        self.answer(self.call(Capability::Webhook, None), || WebhookEvent {
            event_id: None,
            event_type: "test".to_owned(),
            transaction_id: payload
                .get("transactionId")
                .and_then(Value::as_str)
                .map(str::to_owned),
            status: PaymentStatus::Pending,
            payload,
        })
    }
}

/// The error a scripted confirmation ends with.
fn said(kind: ErrorKind, message: &str, gateway: &str, id: &str) -> Error {
    Error::new(kind, Stage::Verify, message)
        .with_gateway(gateway)
        .with_transaction_id(id)
}

impl fmt::Debug for FakeDriver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FakeDriver")
            .field("gateway", &self.gateway)
            .finish()
    }
}

/// Answer every payment operation in the current application in place of a gateway.
///
/// The recording lasts until the value is dropped, so a test holds it while the application pays
/// and asserts afterwards. Without a script, a purchase succeeds, a confirmation returns a receipt
/// for the expected amount, and every other operation succeeds.
///
/// # Panics
///
/// Panics outside an application that registered the package's provider.
pub async fn fake() -> MultipayFake {
    let fakes = laravel::resolve::<Fakes>()
        .await
        .expect("the application didn't register `MultipayServiceProvider`");

    MultipayFake {
        recording: fakes.install(),
    }
}

/// The stand-in for every gateway, and what it recorded.
#[must_use = "a stand-in records only while it's held"]
pub struct MultipayFake {
    recording: Arc<Recording>,
}

impl MultipayFake {
    /// Every operation the application recorded.
    #[must_use]
    pub fn calls(&self) -> Vec<Call> {
        self.recording
            .calls
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .clone()
    }

    /// The invoice of every payment the application started.
    #[must_use]
    pub fn purchases(&self) -> Vec<Invoice> {
        self.calls()
            .into_iter()
            .filter(|call| call.operation == Capability::Purchase.as_str())
            .filter_map(|call| call.invoice)
            .collect()
    }

    /// Script what a purchase answers, in place of a successful one.
    pub fn on_purchase(
        &self,
        answer: impl Fn(&Invoice) -> Result<PurchaseResult> + Send + Sync + 'static,
    ) -> &Self {
        self.recording
            .script
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .purchase = Some(Box::new(answer));

        self
    }

    /// Script every later confirmation to return this receipt.
    pub fn on_verify_receipt(&self, receipt: Receipt) -> &Self {
        self.confirm(Confirm::Receipt(receipt))
    }

    /// Script every later confirmation to say the payment was confirmed before.
    pub fn on_verify_already_verified(&self) -> &Self {
        self.confirm(Confirm::AlreadyVerified)
    }

    /// Script every later confirmation to leave the payment's state unknown.
    pub fn on_verify_uncertain(&self) -> &Self {
        self.confirm(Confirm::Uncertain)
    }

    /// Script every later confirmation to say the gateway refused the payment.
    pub fn on_verify_refused(&self) -> &Self {
        self.confirm(Confirm::Refused)
    }

    /// Script every later confirmation to say the buyer gave up.
    pub fn on_verify_cancelled(&self) -> &Self {
        self.confirm(Confirm::Cancelled)
    }

    /// Script every operation to fail with this error. A confirmation script of its own wins.
    pub fn on_error(&self, error: Error) -> &Self {
        self.recording
            .script
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .failure = Some(error);

        self
    }

    fn confirm(&self, answer: Confirm) -> &Self {
        self.recording
            .script
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .confirm = Some(answer);

        self
    }

    /// Assert that one started payment matches.
    ///
    /// # Panics
    ///
    /// Panics when no payment matches, naming what was recorded.
    pub fn assert_purchased(&self, matches: impl Fn(&Invoice) -> bool) -> &Self {
        let purchases = self.purchases();

        assert!(
            purchases.iter().any(matches),
            "no payment matched, and the application started {purchases:?}"
        );

        self
    }

    /// Assert that a payment was confirmed.
    ///
    /// # Panics
    ///
    /// Panics when the payment wasn't confirmed, naming what was recorded.
    pub fn assert_verified(&self, transaction_id: &str) -> &Self {
        self.assert_ran(Capability::Verify, Some(transaction_id))
    }

    /// Assert that a payment was settled.
    ///
    /// # Panics
    ///
    /// Panics when the payment wasn't settled, naming what was recorded.
    pub fn assert_settled(&self, transaction_id: &str) -> &Self {
        self.assert_ran(Capability::Settle, Some(transaction_id))
    }

    /// Assert that a payment was refunded.
    ///
    /// # Panics
    ///
    /// Panics when the payment wasn't refunded, naming what was recorded.
    pub fn assert_refunded(&self, transaction_id: &str) -> &Self {
        self.assert_ran(Capability::Refund, Some(transaction_id))
    }

    /// Assert that the application ran no operation at all.
    ///
    /// # Panics
    ///
    /// Panics when an operation was recorded.
    pub fn assert_nothing_called(&self) -> &Self {
        let calls = self.calls();

        assert!(calls.is_empty(), "the application ran {calls:?}");

        self
    }

    fn assert_ran(&self, operation: Capability, transaction_id: Option<&str>) -> &Self {
        let calls = self.calls();

        assert!(
            calls.iter().any(|call| {
                call.operation == operation.as_str()
                    && call.transaction_id.as_deref() == transaction_id
            }),
            "no {} ran for {transaction_id:?}, and the application ran {calls:?}",
            operation.as_str()
        );

        self
    }
}

impl Drop for MultipayFake {
    fn drop(&mut self) {
        self.recording.active.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use laravel::Application;

    use crate::drivers::testing::with_env;
    use crate::error::ErrorKind;
    use crate::money::{Currency, Money};
    use crate::types::{Callback, Invoice, Receipt, RefundRequest, SettleRequest, VerifyRequest};
    use crate::{Error, MultipayServiceProvider, Stage, fake, multipay};

    fn invoice() -> Invoice {
        Invoice::new().amount(Money::from_minor(12_500, Currency::Irr))
    }

    fn confirm(transaction_id: &str) -> VerifyRequest {
        VerifyRequest::new(
            transaction_id,
            Callback::from_query(&format!("transactionId={transaction_id}")),
        )
        .expect(Money::from_minor(12_500, Currency::Irr))
    }

    #[tokio::test]
    async fn a_stand_in_answers_every_operation_and_records_it() {
        with_env(Vec::<(&str, &str)>::new(), || async {
            let stand_in = fake().await;
            let purchase = multipay::via("local").purchase(invoice()).await.unwrap();
            let id = purchase.transaction_id.clone();

            multipay::verify(confirm(&id)).await.unwrap();
            multipay::settle(SettleRequest::new(&id)).await.unwrap();
            multipay::refund(RefundRequest::new(&id)).await.unwrap();
            multipay::via("offline").balance().await.unwrap();

            assert_eq!(id, "0000001");
            stand_in
                .assert_purchased(|invoice| invoice.total().unwrap().minor() == 12_500)
                .assert_verified(&id)
                .assert_settled(&id)
                .assert_refunded(&id);
            let calls = stand_in.calls();
            let operations: Vec<_> = calls.iter().map(|call| call.operation).collect();

            assert_eq!(
                operations,
                ["purchase", "verify", "settle", "refund", "balance"]
            );
            assert_eq!(calls[4].gateway, "offline");
            assert!(calls[..4].iter().all(|call| call.gateway == "local"));
            assert_eq!(calls[1].amount.unwrap().minor(), 12_500);
        })
        .await;
    }

    #[tokio::test]
    async fn a_confirmation_ends_the_way_a_test_scripts_it() {
        with_env(Vec::<(&str, &str)>::new(), || async {
            let stand_in = fake().await;
            let mut receipt = Receipt::new("1");

            receipt.reference_id = Some("ref-1".to_owned());
            stand_in.on_verify_receipt(receipt.clone());
            assert_eq!(multipay::verify(confirm("1")).await.unwrap(), receipt);

            for (kind, script) in [
                (ErrorKind::AlreadyVerified, 0),
                (ErrorKind::Uncertain, 1),
                (ErrorKind::Refused, 2),
                (ErrorKind::UserCancelled, 3),
            ] {
                match script {
                    0 => {
                        stand_in.on_verify_already_verified();
                    }
                    1 => {
                        stand_in.on_verify_uncertain();
                    }
                    2 => {
                        stand_in.on_verify_refused();
                    }
                    _ => {
                        stand_in.on_verify_cancelled();
                    }
                }
                let id = format!("scenario-{script}");
                let error = multipay::verify(confirm(&id)).await.unwrap_err();

                assert_eq!(error.kind(), kind, "{kind}");
                assert_eq!(error.stage(), Stage::Verify);
                assert_eq!(error.transaction_id(), Some(id.as_str()));
                assert_eq!(error.gateway(), Some("local"));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_purchase_and_any_operation_can_be_scripted_to_fail() {
        with_env(Vec::<(&str, &str)>::new(), || async {
            let stand_in = fake().await;

            stand_in.on_purchase(|invoice| {
                Err(Error::new(
                    ErrorKind::Refused,
                    Stage::Purchase,
                    format!(
                        "{} isn't payable",
                        invoice
                            .amount
                            .map_or_else(String::new, |amount| amount.to_string())
                    ),
                ))
            });
            let refused = multipay::purchase(invoice()).await.unwrap_err();

            assert_eq!(refused.kind(), ErrorKind::Refused);
            assert!(
                refused.message().contains("12500 IRR"),
                "{}",
                refused.message()
            );

            let stand_in = fake().await;

            stand_in.on_error(
                Error::new(ErrorKind::RateLimited, Stage::Status, "slow down")
                    .with_http_status(429),
            );
            let limited = multipay::status("1").await.unwrap_err();

            assert_eq!(limited.kind(), ErrorKind::RateLimited);
            assert_eq!(limited.http_status(), Some(429));
            assert!(limited.is_retryable());
        })
        .await;
    }

    #[tokio::test]
    async fn dropping_the_stand_in_lets_payments_reach_the_gateway_again() {
        with_env(
            vec![
                ("APP_ENV", "testing"),
                ("MULTIPAY_LOCAL_CALLBACK_URL", "https://shop.test/callback"),
            ],
            || async {
                let first = fake().await;

                multipay::purchase(invoice()).await.unwrap();
                assert_eq!(first.calls().len(), 1);
                drop(first);

                // With no stand-in held, the gateway answers.
                let reached = multipay::purchase(invoice()).await.unwrap();

                assert_ne!(reached.transaction_id, "0000001");

                // A new stand-in starts with an empty recording of its own.
                let second = fake().await;

                second.assert_nothing_called();
                multipay::purchase(invoice()).await.unwrap();
                assert_eq!(second.calls().len(), 1);
            },
        )
        .await;
    }

    #[tokio::test]
    async fn two_applications_record_their_own_payments() {
        let application = || {
            Application::configure()
                .with_envs([("MULTIPAY_GATEWAY", "local")])
                .with_providers(|providers| {
                    providers.add(MultipayServiceProvider);
                })
                .create()
        };
        let first = application();
        let second = application();

        let (first_calls, second_calls) = tokio::join!(
            first.scope(async || {
                let stand_in = fake().await;

                multipay::purchase(Invoice::new().amount(Money::from_minor(1, Currency::Irr)))
                    .await
                    .unwrap();
                stand_in.calls()
            }),
            second.scope(async || {
                let stand_in = fake().await;

                multipay::purchase(Invoice::new().amount(Money::from_minor(2, Currency::Irr)))
                    .await
                    .unwrap();
                stand_in.calls()
            }),
        );

        assert_eq!(first_calls.len(), 1);
        assert_eq!(second_calls.len(), 1);
        assert_eq!(first_calls[0].amount.unwrap().minor(), 1);
        assert_eq!(second_calls[0].amount.unwrap().minor(), 2);
    }
}
