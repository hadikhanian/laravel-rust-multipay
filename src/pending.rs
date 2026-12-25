//! The facade that picks a gateway and runs one payment operation through it.

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use crate::config::Settings;
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{Capability, Driver, DriverRegistry};
use crate::guard::{self, Guard, IdempotencyStore, PaymentBinding, PurchaseRecord, VerifyState};
use crate::money::Money;
use crate::telemetry::{
    self, LifecycleEvent, Observer as _, PurchaseEvent, VerifyEvent, VerifyOutcome,
};
use crate::token::{PaymentToken, TokenStore};
use crate::types::{
    BalanceResult, Callback, CancelResult, DeliverRequest, EligibilityRequest, EligibilityResult,
    Invoice, PurchaseResult, Receipt, RefundRequest, RefundResult, ReverseResult, SettleRequest,
    SettleResult, StatusResult, UpdateCartRequest, UpdateCartResult, VerifyRequest, WebhookEvent,
};

/// A payment run through one gateway, finished by one of its operations.
#[must_use]
pub struct Pending {
    gateway: Option<String>,
    settings: Option<Settings>,
    /// What JSON changed in the settings, by field name.
    json: Option<serde_json::Map<String, Value>>,
    callback_url: Option<String>,
}

/// A payment that runs through no gateway in particular, with nothing else set.
fn pending() -> Pending {
    Pending {
        gateway: None,
        settings: None,
        json: None,
        callback_url: None,
    }
}

/// Run a payment through this gateway, in place of the default one.
pub fn via(gateway: impl Into<String>) -> Pending {
    Pending {
        gateway: Some(gateway.into()),
        ..pending()
    }
}

/// Run a payment through the default gateway.
pub fn payment() -> Pending {
    pending()
}

/// Run a payment with these settings, in place of the application's.
pub fn with_config(settings: Settings) -> Pending {
    Pending {
        settings: Some(settings),
        ..pending()
    }
}

/// Run a payment with settings read from JSON, such as a tenant's row in a database.
///
/// The JSON holds the settings to change, by the name [`Settings`] serializes, plus a gateway's
/// own settings under its name in `gateways`. A field the JSON leaves out keeps the
/// application's value:
///
/// ```no_run
/// # fn tenant_settings() -> laravel_multipay::Result<()> {
/// let payment = laravel_multipay::multipay::with_json_config(
///     r#"{"gateways":{"zarinpal":{"mode":"sandbox","callback_url":"https://tenant.example/callback"}}}"#,
/// )?;
/// # let _ = payment;
/// # Ok(())
/// # }
/// ```
///
/// # Errors
///
/// Fails when the JSON isn't the shape [`Settings`] reads. A gateway's settings are read when the
/// payment picks its driver, so a malformed one fails that payment instead of this call.
pub fn with_json_config(json: &str) -> Result<Pending> {
    serde_json::from_str::<serde_json::Map<String, Value>>(json)
        .map(|json| Pending {
            json: Some(json),
            ..pending()
        })
        .map_err(|_| Error::config("the JSON isn't the shape the payment settings read"))
}

impl Pending {
    /// Return the buyer to this address, in place of the gateway's configured one.
    pub fn callback_url(mut self, url: impl Into<String>) -> Self {
        self.callback_url = Some(url.into());

        self
    }

    fn settings(&self) -> Result<Settings> {
        let settings = self
            .settings
            .clone()
            .unwrap_or_else(|| laravel::config().section::<Settings>().clone());
        let Some(json) = &self.json else {
            return Ok(settings);
        };
        let mut merged = match serde_json::to_value(&settings) {
            Ok(Value::Object(merged)) => merged,
            _ => return Err(unfit()),
        };

        merged.extend(
            json.iter()
                .map(|(name, value)| (name.clone(), value.clone())),
        );

        serde_json::from_value(Value::Object(merged)).map_err(|_| unfit())
    }

    /// The gateway's name and the driver that answers for it.
    async fn driver(&self) -> Result<(String, Arc<dyn Driver>)> {
        let settings = self.settings()?;
        let name = self
            .gateway
            .clone()
            .unwrap_or_else(|| settings.gateway.clone());

        if let Some(driver) = crate::fake::driver(&name).await {
            return Ok((name, driver));
        }
        let registered = laravel::resolve::<DriverRegistry>()
            .await
            .ok()
            .and_then(|registry| registry.get(&name));

        Ok((
            name.clone(),
            match registered {
                Some(driver) => driver,
                None => crate::drivers::driver_from_json(
                    &name,
                    settings.gateways.get(&name),
                    &settings,
                )?,
            },
        ))
    }

    /// Start a payment.
    ///
    /// # Errors
    ///
    /// Fails when the invoice has nothing to pay, the gateway isn't configured, or the gateway
    /// refuses the payment.
    pub async fn purchase(&self, invoice: Invoice) -> Result<PurchaseResult> {
        let mut invoice = invoice;

        if self.callback_url.is_some() {
            invoice.callback_url = self.callback_url.clone();
        }
        let settings = self.settings()?;
        let (gateway, driver) = self.driver().await?;
        let store = guard_store().await?;
        let guard = Guard::new(store.as_ref(), Stage::Purchase, &gateway);
        let guard_ttl = Duration::from_secs(settings.guard_ttl_seconds);
        let lock_ttl = Duration::from_secs(settings.lock_ttl_seconds);
        let transaction_id = invoice.transaction_id.clone();
        let mut claimed = None;

        if let Some(key) = invoice.idempotency_key.clone() {
            let key = guard::purchase_key(&gateway, &key);
            let fingerprint = guard::purchase_fingerprint(&gateway, &invoice);
            let record = guard.encode(&PurchaseRecord::InFlight {
                fingerprint: fingerprint.clone(),
            })?;

            if guard.add(&key, record.clone(), lock_ttl).await? {
                claimed = Some((key, fingerprint));
            } else {
                match guard.get(&key).await? {
                    Some(value) => match guard::decode::<PurchaseRecord>(value) {
                        Some(PurchaseRecord::Completed {
                            fingerprint: seen,
                            result,
                        }) if seen == fingerprint => return Ok(result),
                        Some(PurchaseRecord::Completed { .. }) => {
                            return Err(guard_error(
                                ErrorKind::IdempotencyConflict,
                                Stage::Purchase,
                                &gateway,
                                transaction_id.as_deref(),
                                "the idempotency key was already used for another payment",
                            ));
                        }
                        _ => {
                            return Err(guard_error(
                                ErrorKind::ConcurrentRequest,
                                Stage::Purchase,
                                &gateway,
                                transaction_id.as_deref(),
                                "the payment is already being started",
                            ));
                        }
                    },
                    None => {
                        if guard.add(&key, record, lock_ttl).await? {
                            claimed = Some((key, fingerprint));
                        } else {
                            return Err(guard_error(
                                ErrorKind::ConcurrentRequest,
                                Stage::Purchase,
                                &gateway,
                                transaction_id.as_deref(),
                                "the payment is already being started",
                            ));
                        }
                    }
                }
            }
        }

        let result =
            match telemetry::traced(Stage::Purchase, &gateway, driver.purchase(&invoice)).await {
                Ok(purchase) => {
                    let mut stored = Ok(());
                    if let Some((key, fingerprint)) = &claimed {
                        let completed = PurchaseRecord::Completed {
                            fingerprint: fingerprint.clone(),
                            result: purchase.clone(),
                        };
                        stored = match guard.encode(&completed) {
                            Ok(value) => guard.put(key, value, guard_ttl).await,
                            Err(error) => Err(error),
                        };
                    }
                    if stored.is_ok() {
                        let binding = PaymentBinding {
                            gateway: gateway.clone(),
                            transaction_id: purchase.transaction_id.clone(),
                            expected_amount: invoice.total().ok(),
                            subject: invoice.subject.clone(),
                        };
                        stored = match guard.encode(&binding) {
                            Ok(value) => {
                                guard
                                    .put(
                                        &guard::binding_key(&gateway, &purchase.transaction_id),
                                        value,
                                        guard_ttl,
                                    )
                                    .await
                            }
                            Err(error) => Err(error),
                        };
                    }
                    stored.map(|()| purchase)
                }
                Err(error) => {
                    if !error.is_uncertain()
                        && let Some((key, _)) = &claimed
                    {
                        guard.forget(key).await;
                    }
                    Err(error)
                }
            };

        report(&gateway, Capability::Purchase, result, |purchase| {
            Done::Purchase {
                transaction_id: &purchase.transaction_id,
                amount: invoice.total().ok(),
            }
        })
        .await
    }

    /// Confirm that the buyer paid.
    ///
    /// # Errors
    ///
    /// Fails when the callback names another payment, the buyer gave up, the gateway refused or
    /// didn't confirm the payment, or the paid amount differs from the invoiced one.
    pub async fn verify(&self, request: VerifyRequest) -> Result<Receipt> {
        if request.transaction_id.trim().is_empty() {
            return Err(Error::validation(
                Stage::Callback,
                "a payment needs a transaction id to confirm",
            ));
        }
        let settings = self.settings()?;
        let (gateway, driver) = self.driver().await?;

        if let Some(named) = request
            .callback
            .get("transactionId")
            .filter(|id| !id.is_empty())
            && named != request.transaction_id
        {
            return Err(Error::validation(
                Stage::Callback,
                "the callback names another payment than the one being confirmed",
            )
            .with_gateway(&gateway)
            .with_transaction_id(&request.transaction_id));
        }

        let store = guard_store().await?;
        let guard = Guard::new(store.as_ref(), Stage::Verify, &gateway);
        let result = verify_guarded(&gateway, driver.as_ref(), &guard, &settings, request).await;

        report(&gateway, Capability::Verify, result, |receipt| {
            Done::Confirm { receipt }
        })
        .await
    }

    /// Move a verified payment into the account.
    ///
    /// # Errors
    ///
    /// Fails when the gateway doesn't settle payments, or the settlement fails or is unknown.
    pub async fn settle(&self, request: SettleRequest) -> Result<SettleResult> {
        self.on(Capability::Settle, Stage::Settle, |driver| {
            let request = request.clone();

            Box::pin(async move { driver.settle(&request).await })
        })
        .await
    }

    /// Undo a payment that hasn't settled.
    ///
    /// # Errors
    ///
    /// Fails when the gateway doesn't reverse payments, or the reversal fails or is unknown.
    pub async fn reverse(&self, transaction_id: &str) -> Result<ReverseResult> {
        self.on(Capability::Reverse, Stage::Reverse, |driver| {
            let id = transaction_id.to_owned();

            Box::pin(async move { driver.reverse(&id).await })
        })
        .await
    }

    /// Cancel a payment.
    ///
    /// # Errors
    ///
    /// Fails when the gateway doesn't cancel payments, or the cancellation fails.
    pub async fn cancel(&self, transaction_id: &str) -> Result<CancelResult> {
        self.on(Capability::Cancel, Stage::Cancel, |driver| {
            let id = transaction_id.to_owned();

            Box::pin(async move { driver.cancel(&id).await })
        })
        .await
    }

    /// Give a payment back.
    ///
    /// # Errors
    ///
    /// Fails when the gateway doesn't refund payments, or the refund fails or is unknown.
    pub async fn refund(&self, request: RefundRequest) -> Result<RefundResult> {
        self.on(Capability::Refund, Stage::Refund, |driver| {
            let request = request.clone();

            Box::pin(async move { driver.refund(&request).await })
        })
        .await
    }

    /// Read where a payment is, which settles an uncertain outcome.
    ///
    /// # Errors
    ///
    /// Fails when the gateway doesn't report a payment's state, or the gateway fails.
    pub async fn status(&self, transaction_id: &str) -> Result<StatusResult> {
        self.on(Capability::Status, Stage::Status, |driver| {
            let id = transaction_id.to_owned();

            Box::pin(async move { driver.status(&id).await })
        })
        .await
    }

    /// Ask whether a gateway takes a payment before the buyer is sent to it.
    ///
    /// # Errors
    ///
    /// Fails when the gateway doesn't answer eligibility, or the gateway fails.
    pub async fn eligible(&self, request: EligibilityRequest) -> Result<EligibilityResult> {
        self.on(Capability::Eligible, Stage::Eligible, |driver| {
            let request = request.clone();

            Box::pin(async move { driver.eligible(&request).await })
        })
        .await
    }

    /// Change a payment before the buyer pays.
    ///
    /// # Errors
    ///
    /// Fails when the gateway doesn't change payments, or the change fails.
    pub async fn update(&self, request: UpdateCartRequest) -> Result<UpdateCartResult> {
        self.on(Capability::Update, Stage::Update, |driver| {
            let request = request.clone();

            Box::pin(async move { driver.update(&request).await })
        })
        .await
    }

    /// Report a delivery to a buy-now-pay-later gateway.
    ///
    /// # Errors
    ///
    /// Fails when the gateway doesn't take deliveries, or the report fails.
    pub async fn deliver(&self, request: DeliverRequest) -> Result<()> {
        self.on(Capability::Deliver, Stage::Deliver, |driver| {
            let request = request.clone();

            Box::pin(async move { driver.deliver(&request).await })
        })
        .await
    }

    /// Read what the gateway says is in the account.
    ///
    /// # Errors
    ///
    /// Fails when the gateway doesn't report a balance, or the gateway fails.
    pub async fn balance(&self) -> Result<BalanceResult> {
        self.on(Capability::Balance, Stage::Balance, |driver| {
            Box::pin(async move { driver.balance().await })
        })
        .await
    }

    /// Read a webhook the gateway signed.
    ///
    /// # Errors
    ///
    /// Fails when the gateway doesn't sign webhooks, or the signature or the body doesn't hold.
    pub async fn verify_webhook(&self, callback: Callback) -> Result<WebhookEvent> {
        let settings = self.settings()?;
        let (gateway, driver) = self.driver().await?;
        let store = guard_store().await?;
        let guard = Guard::new(store.as_ref(), Stage::Webhook, &gateway);
        let guard_ttl = Duration::from_secs(settings.guard_ttl_seconds);
        let result =
            match telemetry::traced(Stage::Webhook, &gateway, driver.verify_webhook(&callback))
                .await
            {
                Ok(event) => {
                    let key = guard::webhook_key(&gateway, &event, &callback);
                    match guard.add(&key, Value::Bool(true), guard_ttl).await {
                        Ok(true) => Ok(event),
                        Ok(false) => Err(guard_error(
                            ErrorKind::DuplicateWebhook,
                            Stage::Webhook,
                            &gateway,
                            event.transaction_id.as_deref(),
                            "the webhook event was already accepted",
                        )),
                        Err(error) => Err(error),
                    }
                }
                Err(error) => Err(error),
            };

        report(&gateway, Capability::Webhook, result, |_| Done::Other).await
    }

    /// The gateway's id for the payment in a callback.
    ///
    /// # Errors
    ///
    /// Fails when the callback carries no id the gateway sends.
    pub async fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        let (gateway, driver) = self.driver().await?;

        driver
            .extract_transaction_id(callback)
            .map_err(|error| error.with_gateway(&gateway))
    }

    /// Run one operation, trace it, and report how it ended.
    async fn on<T: Send + Sync>(
        &self,
        operation: Capability,
        stage: Stage,
        run: impl for<'a> FnOnce(&'a dyn Driver) -> crate::gateway::BoxFuture<'a, Result<T>>,
    ) -> Result<T> {
        let (gateway, driver) = self.driver().await?;
        let result = telemetry::traced(stage, &gateway, run(driver.as_ref())).await;

        report(&gateway, operation, result, |_| Done::Other).await
    }
}

/// Start a payment through the default gateway.
///
/// # Errors
///
/// Fails the way [`Pending::purchase`] fails.
pub async fn purchase(invoice: Invoice) -> Result<PurchaseResult> {
    payment().purchase(invoice).await
}

/// Confirm a payment through the default gateway.
///
/// # Errors
///
/// Fails the way [`Pending::verify`] fails.
pub async fn verify(request: VerifyRequest) -> Result<Receipt> {
    payment().verify(request).await
}

/// Settle a payment through the default gateway.
///
/// # Errors
///
/// Fails the way [`Pending::settle`] fails.
pub async fn settle(request: SettleRequest) -> Result<SettleResult> {
    payment().settle(request).await
}

/// Reverse a payment through the default gateway.
///
/// # Errors
///
/// Fails the way [`Pending::reverse`] fails.
pub async fn reverse(transaction_id: &str) -> Result<ReverseResult> {
    payment().reverse(transaction_id).await
}

/// Cancel a payment through the default gateway.
///
/// # Errors
///
/// Fails the way [`Pending::cancel`] fails.
pub async fn cancel(transaction_id: &str) -> Result<CancelResult> {
    payment().cancel(transaction_id).await
}

/// Refund a payment through the default gateway.
///
/// # Errors
///
/// Fails the way [`Pending::refund`] fails.
pub async fn refund(request: RefundRequest) -> Result<RefundResult> {
    payment().refund(request).await
}

/// Read a payment's state through the default gateway.
///
/// # Errors
///
/// Fails the way [`Pending::status`] fails.
pub async fn status(transaction_id: &str) -> Result<StatusResult> {
    payment().status(transaction_id).await
}

/// Ask about eligibility through the default gateway.
///
/// # Errors
///
/// Fails the way [`Pending::eligible`] fails.
pub async fn eligible(request: EligibilityRequest) -> Result<EligibilityResult> {
    payment().eligible(request).await
}

/// Change a payment through the default gateway.
///
/// # Errors
///
/// Fails the way [`Pending::update`] fails.
pub async fn update(request: UpdateCartRequest) -> Result<UpdateCartResult> {
    payment().update(request).await
}

/// Report a delivery through the default gateway.
///
/// # Errors
///
/// Fails the way [`Pending::deliver`] fails.
pub async fn deliver(request: DeliverRequest) -> Result<()> {
    payment().deliver(request).await
}

/// Read the balance through the default gateway.
///
/// # Errors
///
/// Fails the way [`Pending::balance`] fails.
pub async fn balance() -> Result<BalanceResult> {
    payment().balance().await
}

/// Read a webhook through the default gateway.
///
/// # Errors
///
/// Fails the way [`Pending::verify_webhook`] fails.
pub async fn verify_webhook(callback: Callback) -> Result<WebhookEvent> {
    payment().verify_webhook(callback).await
}

/// Read a payment's id from a callback through the default gateway.
///
/// # Errors
///
/// Fails the way [`Pending::extract_transaction_id`] fails.
pub async fn extract_transaction_id(callback: &Callback) -> Result<String> {
    payment().extract_transaction_id(callback).await
}

/// Keep a payment's invoice and ids for the gateway's answer.
///
/// # Errors
///
/// Fails when the application didn't register the package's provider, or the store didn't answer.
pub async fn keep(token: &PaymentToken) -> Result<()> {
    let ttl =
        std::time::Duration::from_secs(laravel::config().section::<Settings>().token_ttl_seconds);
    let store = laravel::resolve::<dyn TokenStore>()
        .await
        .map_err(|_| unregistered())?;

    store.put(token, ttl).await
}

/// Take back what [`keep`] kept for one payment.
///
/// # Errors
///
/// Fails the way [`keep`] fails.
pub async fn take(gateway: &str, transaction_id: &str) -> Result<Option<PaymentToken>> {
    let store = laravel::resolve::<dyn TokenStore>()
        .await
        .map_err(|_| unregistered())?;

    store.take(gateway, transaction_id).await
}

fn unfit() -> Error {
    Error::config("the JSON isn't the shape the payment settings read")
}

fn unregistered() -> Error {
    Error::config("the application didn't register `MultipayServiceProvider`")
}

async fn guard_store() -> Result<Arc<dyn IdempotencyStore>> {
    laravel::resolve::<dyn IdempotencyStore>()
        .await
        .map(Arc::from)
        .map_err(|_| unregistered())
}

fn guard_error(
    kind: ErrorKind,
    stage: Stage,
    gateway: &str,
    transaction_id: Option<&str>,
    message: &str,
) -> Error {
    let error = Error::new(kind, stage, message).with_gateway(gateway);

    match transaction_id {
        Some(transaction_id) => error.with_transaction_id(transaction_id),
        None => error,
    }
}

fn already_verified(gateway: &str, transaction_id: &str) -> Error {
    guard_error(
        ErrorKind::AlreadyVerified,
        Stage::Verify,
        gateway,
        Some(transaction_id),
        "the payment was already confirmed",
    )
}

fn uncertain(gateway: &str, transaction_id: &str) -> Error {
    guard_error(
        ErrorKind::Uncertain,
        Stage::Verify,
        gateway,
        Some(transaction_id),
        "the payment's outcome is unknown, so its state has to be read before trying again",
    )
}

fn concurrent(gateway: &str, transaction_id: &str) -> Error {
    guard_error(
        ErrorKind::ConcurrentRequest,
        Stage::Verify,
        gateway,
        Some(transaction_id),
        "another request is confirming this payment",
    )
}

async fn write_state(
    guard: &Guard<'_>,
    key: &str,
    state: VerifyState,
    ttl: Duration,
) -> Result<()> {
    let value = guard.encode(&state)?;

    guard.put(key, value, ttl).await
}

/// Confirm one payment under a single-flight lock, keeping its state and reference bound.
async fn verify_guarded(
    gateway: &str,
    driver: &dyn Driver,
    guard: &Guard<'_>,
    settings: &Settings,
    mut request: VerifyRequest,
) -> Result<Receipt> {
    let guard_ttl = Duration::from_secs(settings.guard_ttl_seconds);
    let lock_ttl = Duration::from_secs(settings.lock_ttl_seconds);

    let binding = guard
        .get(&guard::binding_key(gateway, &request.transaction_id))
        .await?;
    if let Some(binding) = binding.and_then(guard::decode::<PaymentBinding>) {
        if let (Some(bound), Some(requested)) =
            (binding.subject.as_deref(), request.subject.as_deref())
            && bound != requested
        {
            return Err(guard_error(
                ErrorKind::IdempotencyConflict,
                Stage::Verify,
                gateway,
                Some(&request.transaction_id),
                "the payment was started for another order",
            ));
        }
        if request.expected_amount.is_none() && request.invoice.is_none() {
            request.expected_amount = binding.expected_amount;
        }
    }

    let lock_key = guard::verify_lock_key(gateway, &request.transaction_id);
    let state_key = guard::verify_state_key(gateway, &request.transaction_id);

    if !guard.add(&lock_key, Value::Bool(true), lock_ttl).await? {
        return Err(match guard.get(&state_key).await? {
            Some(value) => match guard::decode::<VerifyState>(value) {
                Some(VerifyState::Verified) => already_verified(gateway, &request.transaction_id),
                Some(VerifyState::Uncertain) => uncertain(gateway, &request.transaction_id),
                None => concurrent(gateway, &request.transaction_id),
            },
            None => concurrent(gateway, &request.transaction_id),
        });
    }

    let state = match guard.get(&state_key).await {
        Ok(state) => state,
        Err(error) => {
            guard.forget(&lock_key).await;
            return Err(error);
        }
    };
    if let Some(value) = state {
        guard.forget(&lock_key).await;
        return Err(match guard::decode::<VerifyState>(value) {
            Some(VerifyState::Verified) => already_verified(gateway, &request.transaction_id),
            Some(VerifyState::Uncertain) => uncertain(gateway, &request.transaction_id),
            None => concurrent(gateway, &request.transaction_id),
        });
    }

    let result = telemetry::traced(Stage::Verify, gateway, driver.verify(&request)).await;

    match result {
        Ok(receipt) => {
            if let Err(error) = paid_as_invoiced(&receipt, &request) {
                guard.forget(&lock_key).await;
                return Err(error);
            }
            if let Some(reference_id) = receipt
                .reference_id
                .as_deref()
                .map(str::trim)
                .filter(|reference_id| !reference_id.is_empty())
            {
                let reference_key = guard::reference_key(gateway, reference_id);
                let claimed = match guard
                    .add(
                        &reference_key,
                        Value::String(request.transaction_id.clone()),
                        guard_ttl,
                    )
                    .await
                {
                    Ok(claimed) => claimed,
                    Err(error) => {
                        guard.forget(&lock_key).await;
                        return Err(error);
                    }
                };
                if !claimed {
                    let owned = match guard.get(&reference_key).await {
                        Ok(Some(Value::String(owner))) => owner == request.transaction_id,
                        Ok(_) => false,
                        Err(error) => {
                            guard.forget(&lock_key).await;
                            return Err(error);
                        }
                    };
                    if !owned {
                        guard.forget(&lock_key).await;
                        return Err(guard_error(
                            ErrorKind::IdempotencyConflict,
                            Stage::Verify,
                            gateway,
                            Some(&request.transaction_id),
                            "the gateway's reference belongs to another payment",
                        ));
                    }
                }
            }
            if let Err(error) =
                write_state(guard, &state_key, VerifyState::Verified, guard_ttl).await
            {
                guard.forget(&lock_key).await;
                return Err(error);
            }
            guard.forget(&lock_key).await;
            Ok(receipt)
        }
        Err(error) => {
            if error.is_already_verified()
                && let Err(write) =
                    write_state(guard, &state_key, VerifyState::Verified, guard_ttl).await
            {
                guard.forget(&lock_key).await;
                return Err(write);
            }
            if error.is_uncertain()
                && let Err(write) =
                    write_state(guard, &state_key, VerifyState::Uncertain, guard_ttl).await
            {
                guard.forget(&lock_key).await;
                return Err(write);
            }
            guard.forget(&lock_key).await;
            Err(error)
        }
    }
}

/// What a successful operation ended with, for the application's observers.
enum Done<'a> {
    Purchase {
        transaction_id: &'a str,
        amount: Option<Money>,
    },
    Confirm {
        receipt: &'a Receipt,
    },
    Other,
}

/// Log how an operation ended, tell the application's observers, and answer with it.
async fn report<T>(
    gateway: &str,
    operation: Capability,
    result: Result<T>,
    done: impl FnOnce(&T) -> Done<'_>,
) -> Result<T> {
    match result {
        Ok(value) => {
            telemetry::succeeded(operation.stage(), gateway, None);
            telemetry::notify(|observers| match done(&value) {
                Done::Purchase {
                    transaction_id,
                    amount,
                } => observers.on_purchase(&PurchaseEvent {
                    gateway,
                    transaction_id,
                    amount,
                }),
                Done::Confirm { receipt } => observers.on_verify(&VerifyEvent {
                    gateway,
                    transaction_id: Some(receipt.transaction_id.as_str()),
                    outcome: VerifyOutcome::Paid,
                }),
                Done::Other => observers.on_lifecycle(&LifecycleEvent {
                    gateway,
                    operation,
                    transaction_id: None,
                    succeeded: true,
                }),
            })
            .await;

            Ok(value)
        }
        Err(mut error) => {
            if error.gateway().is_none() {
                error = error.with_gateway(gateway);
            }
            telemetry::failed(&error);
            telemetry::notify(|observers| {
                if operation == Capability::Verify {
                    observers.on_verify(&VerifyEvent {
                        gateway,
                        transaction_id: error.transaction_id(),
                        outcome: VerifyOutcome::from_error(&error),
                    });
                }
                observers.on_lifecycle(&LifecycleEvent {
                    gateway,
                    operation,
                    transaction_id: error.transaction_id(),
                    succeeded: false,
                });
                observers.on_error(&error.report());
            })
            .await;

            Err(error)
        }
    }
}

/// Refuse a payment whose paid amount isn't the invoiced one.
fn paid_as_invoiced(receipt: &Receipt, request: &VerifyRequest) -> Result<()> {
    let Some(paid) = &receipt.amount else {
        return Ok(());
    };
    let Some(expected) = request.expected_amount()? else {
        return Ok(());
    };
    let same = paid == &expected
        || paid
            .to_minor_units(expected.currency())
            .is_ok_and(|minor| minor == expected.minor());

    if same {
        return Ok(());
    }

    Err(Error::new(
        ErrorKind::AmountMismatch,
        Stage::Verify,
        format!("the gateway says {paid} was paid, and the invoice is {expected}"),
    )
    .with_transaction_id(&request.transaction_id))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::drivers::testing::with_env;
    use crate::error::ErrorKind;
    use crate::gateway::DriverRegistry;
    use crate::money::{Currency, Money};
    use crate::token::PaymentToken;
    use crate::types::{Callback, Invoice, Receipt, RefundRequest, VerifyRequest};
    use crate::{Stage, fake, multipay};

    fn invoice() -> Invoice {
        Invoice::new().amount(Money::from_minor(12_500, Currency::Irr))
    }

    async fn local_app(callback: impl AsyncFnOnce() -> ()) {
        with_env(
            vec![
                ("APP_ENV", "testing"),
                ("MULTIPAY_LOCAL_CALLBACK_URL", "https://shop.test/callback"),
                (
                    "MULTIPAY_OFFLINE_CALLBACK_URL",
                    "https://shop.test/callback",
                ),
            ],
            callback,
        )
        .await
    }

    #[tokio::test]
    async fn a_payment_runs_through_the_local_gateway() {
        local_app(|| async {
            let purchase = multipay::purchase(invoice().transaction_id("1234567"))
                .await
                .unwrap();
            let receipt = multipay::verify(
                VerifyRequest::new("1234567", Callback::from_query("transactionId=1234567"))
                    .with_invoice(invoice()),
            )
            .await
            .unwrap();

            assert_eq!(purchase.transaction_id, "1234567");
            assert_eq!(receipt.reference_id.as_deref(), Some("1234567"));
            assert_eq!(receipt.amount.unwrap().minor(), 12_500);
        })
        .await;
    }

    #[tokio::test]
    async fn what_a_gateway_cant_do_and_what_it_didnt_receive_fail_clearly() {
        local_app(|| async {
            let unsupported = multipay::refund(RefundRequest::new("1234567"))
                .await
                .unwrap_err();
            let unknown = multipay::via("stripe").status("1").await.unwrap_err();
            let cancelled = multipay::verify(VerifyRequest::new(
                "1234567",
                Callback::from_query("transactionId=1234567&cancel=true"),
            ))
            .await
            .unwrap_err();
            let forged = multipay::verify(VerifyRequest::new(
                "1234567",
                Callback::from_query("transactionId=7654321"),
            ))
            .await
            .unwrap_err();

            assert_eq!(unsupported.kind(), ErrorKind::Unsupported);
            assert_eq!(unsupported.gateway(), Some("local"));
            assert_eq!(unsupported.stage(), Stage::Refund);
            assert_eq!(unknown.kind(), ErrorKind::Config);
            assert_eq!(unknown.gateway(), Some("stripe"));
            assert!(cancelled.is_user_cancelled());
            assert_eq!(forged.kind(), ErrorKind::Validation);
            assert_eq!(forged.stage(), Stage::Callback);
        })
        .await;
    }

    #[tokio::test]
    async fn settings_come_from_json_and_a_driver_can_replace_a_shipped_one() {
        local_app(|| async {
            let settings = multipay::with_json_config(concat!(
                r#"{"gateway":"local","timeout_seconds":5,"token_ttl_seconds":600,"#,
                r#""environment":"testing","allow_local_in_production":false}"#
            ))
            .unwrap();
            let purchase = settings.purchase(invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id.len(), 7);
            assert!(multipay::with_json_config("{").is_err());

            let registry = laravel::resolve::<DriverRegistry>().await.unwrap();
            registry.register("local", Arc::new(crate::drivers::Offline::new().unwrap()));
            let replaced = multipay::purchase(invoice()).await.unwrap();

            assert!(matches!(
                replaced.action,
                crate::types::PaymentAction::PostForm { .. }
            ));
        })
        .await;
    }

    #[tokio::test]
    async fn a_payments_invoice_is_kept_for_the_callback_and_read_once() {
        local_app(|| async {
            let token = PaymentToken::new("local", "1234567", invoice());

            multipay::keep(&token).await.unwrap();

            assert_eq!(
                multipay::take("local", "1234567").await.unwrap(),
                Some(token)
            );
            assert_eq!(multipay::take("local", "1234567").await.unwrap(), None);
        })
        .await;
    }

    #[cfg(feature = "iran-ipg")]
    #[tokio::test]
    async fn a_gateways_settings_come_from_json_over_the_applications() {
        use laravel::http::client;
        use serde_json::json;

        with_env(
            vec![
                ("MULTIPAY_ZARINPAL_MERCHANT_ID", "env-merchant"),
                ("MULTIPAY_ZARINPAL_CALLBACK_URL", "https://shop.test/callback"),
                ("MULTIPAY_ZARINPAL_DESCRIPTION", "an order"),
            ],
            || async {
                let http = client::fake().with(
                    "zarinpal.com/*",
                    client::response().json(json!({ "data": { "code": 100, "authority": "A1" } })),
                );
                let payment = multipay::with_json_config(
                    r#"{"gateway":"zarinpal","gateways":{"zarinpal":{"mode":"sandbox","merchant_id":"json-merchant"}}}"#,
                )
                .unwrap();

                let purchase = payment.purchase(invoice()).await.unwrap();

                assert_eq!(
                    purchase.action,
                    crate::types::PaymentAction::Redirect(
                        "https://sandbox.zarinpal.com/pg/StartPay/A1".to_owned()
                    )
                );
                http.assert_sent(|request| {
                    let body = request.json::<serde_json::Value>().unwrap();

                    request.url() == "https://sandbox.zarinpal.com/pg/v4/payment/request.json"
                        && body["merchant_id"] == "json-merchant"
                        && body["callback_url"] == "https://shop.test/callback"
                        && body["description"] == "an order"
                });
                http.assert_sent_count(1);

                // A key that isn't one of the gateway's settings never silently keeps a value.
                let mistyped = multipay::with_json_config(
                    r#"{"gateway":"zarinpal","gateways":{"zarinpal":{"merchantId":"typo"}}}"#,
                )
                .unwrap();
                let error = mistyped.purchase(invoice()).await.unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config);
                assert_eq!(error.stage(), Stage::Config);
                assert_eq!(error.gateway(), Some("zarinpal"));
                assert!(error.message().contains("merchantId"), "{}", error);
                http.assert_sent_count(1);

                // The application's own settings stay as they were.
                let purchase = multipay::via("zarinpal").purchase(invoice()).await.unwrap();

                assert_eq!(purchase.transaction_id, "A1");
                http.assert_sent(|request| request.json::<serde_json::Value>().unwrap()["merchant_id"] == "env-merchant");
            },
        )
        .await;
    }

    #[tokio::test]
    async fn an_amount_the_gateway_reports_differently_from_the_invoice_is_refused() {
        local_app(|| async {
            let stand_in = fake().await;
            let mut paid = Receipt::new("1234567");

            paid.amount = Some(Money::from_minor(10_000, Currency::Irr));
            stand_in.on_verify_receipt(paid);
            let error = multipay::verify(
                VerifyRequest::new("1234567", Callback::from_query("transactionId=1234567"))
                    .with_invoice(invoice()),
            )
            .await
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
            assert_eq!(error.stage(), Stage::Verify);
            assert_eq!(error.transaction_id(), Some("1234567"));
        })
        .await;
    }
}
