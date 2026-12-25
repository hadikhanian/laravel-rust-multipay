//! The `xendit` gateway driver: Xendit's Invoices v2 REST API.
//!
//! An invoice is created for the amount in the invoice's own currency, the buyer pays it on
//! Xendit's hosted page, and the invoice is read back at verify. Xendit's invoice id is the
//! transaction id from purchase to callback; the callback also repeats the application's
//! `external_id`.
//!
//! Webhooks carry a shared token in the `x-callback-token` header, compared in constant time. A
//! notification's timestamp is checked when it carries one, so an old notification can't be
//! replayed.

use std::fmt;
use std::time::{Duration, SystemTime};

use base64::Engine as _;
use laravel::http::client;
use serde_json::{Value, json};

use crate::Settings;
use crate::config::XenditConfig;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::money::Money;
use crate::secret::Secret;
use crate::types::{
    Callback, Invoice, PaymentAction, PaymentStatus, PurchaseResult, Receipt, StatusResult,
    VerifyRequest, WebhookEvent,
};

const CAPABILITIES: &[Capability] = &[
    Capability::Purchase,
    Capability::Verify,
    Capability::Status,
    Capability::Webhook,
];

/// The API's address.
const API: &str = "https://api.xendit.co";

/// Xendit's invoice gateway.
pub struct Xendit {
    config: XenditConfig,
    timeout: Duration,
}

impl Xendit {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "xendit";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`] error naming the variable
    /// when the secret key is unset, or when the callback address is missing or not an absolute
    /// `http://` or `https://` one.
    pub fn new(config: XenditConfig, settings: &Settings) -> Result<Self> {
        if config.secret_key.as_ref().is_none_or(Secret::is_empty) {
            return Err(Error::config(
                "`MULTIPAY_XENDIT_SECRET_KEY` is unset, so the gateway can't authenticate",
            )
            .with_gateway(Self::NAME));
        }
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_XENDIT_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The secret key, sent as the basic-auth user with an empty password.
    fn key(&self) -> &str {
        self.config.secret_key.as_ref().map_or("", Secret::expose)
    }

    /// Send a request as the account and read the gateway's JSON answer.
    async fn call(
        &self,
        stage: Stage,
        stakes: Stakes,
        request: client::PendingRequest,
    ) -> Result<Value> {
        let credentials =
            base64::engine::general_purpose::STANDARD.encode(format!("{}:", self.key()));
        let request = request
            .header("Authorization", format!("Basic {credentials}"))
            .timeout(self.timeout);

        support::exact_request(Self::NAME, stage, stakes, request).await
    }

    /// Read an invoice.
    async fn invoice(&self, stage: Stage, stakes: Stakes, id: &str) -> Result<Value> {
        self.call(
            stage,
            stakes,
            http::client()
                .get(format!("{API}/v2/invoices/{id}"))
                .accept_json(),
        )
        .await
    }
}

impl fmt::Debug for Xendit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Xendit")
            .field("callback_url", &self.config.callback_url)
            .field("secret_key", &self.config.secret_key)
            .field("webhook_token", &self.config.webhook_token)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl Driver for Xendit {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("id")
            .or_else(|| callback.get("invoice_id"))
            .or_else(|| callback.get("external_id"))
            .filter(|id| !id.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no invoice `id`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let total =
                support::iso(invoice.check()?).map_err(|error| error.with_gateway(Self::NAME))?;
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_XENDIT_CALLBACK_URL",
            )?;
            let reference = support::reference(invoice);
            let cancel = support::detail_text(invoice, &["cancel_url"])
                .unwrap_or_else(|| callback.to_owned());
            let mut body = json!({
                "external_id": reference,
                "amount": support::json_number(total),
                "currency": total.currency().code(),
                "description": support::detail_text(invoice, &["description", "name"])
                    .unwrap_or_else(|| reference.clone()),
                "invoice_duration": 86_400,
                "success_redirect_url": callback,
                "failure_redirect_url": cancel,
            });
            if let Some(email) = support::detail_text(invoice, &["email", "payer_email"]) {
                body["payer_email"] = Value::from(email);
            }
            let answer = self
                .call(
                    Stage::Purchase,
                    Stakes::MovesNothing,
                    http::client()
                        .post(format!("{API}/v2/invoices"))
                        .json(&body),
                )
                .await?;
            let id = support::text_of(&answer, &["id"])
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Transient,
                        Stage::Purchase,
                        "the gateway's answer names no invoice `id`",
                    )
                    .with_gateway(Self::NAME)
                })?
                .into_owned();
            let url = support::text_of(&answer, &["invoice_url"]).ok_or_else(|| {
                Error::new(
                    ErrorKind::Transient,
                    Stage::Purchase,
                    "the gateway's answer names no `invoice_url`",
                )
                .with_gateway(Self::NAME)
            })?;

            Ok(PurchaseResult {
                transaction_id: id,
                action: PaymentAction::Redirect(support::page(Self::NAME, &url)?),
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let id = &request.transaction_id;
            let at = |error: Error| error.with_transaction_id(id);
            let answer = self
                .invoice(Stage::Verify, Stakes::MovesMoney, id)
                .await
                .map_err(at)?;
            let state = support::text_of(&answer, &["status"])
                .unwrap_or_default()
                .to_ascii_uppercase();

            if matches!(state.as_str(), "EXPIRED") {
                return Err(at(Error::new(
                    ErrorKind::UserCancelled,
                    Stage::Verify,
                    format!("Xendit says the invoice is `{state}`: the buyer didn't pay in time"),
                )
                .with_gateway(Self::NAME)));
            }
            if !matches!(state.as_str(), "PAID" | "SETTLED") {
                return Err(at(Error::new(
                    ErrorKind::Refused,
                    Stage::Verify,
                    format!("Xendit says the invoice is `{state}`, not paid"),
                )
                .with_gateway(Self::NAME)));
            }

            let paid = paid_amount(&answer);
            if paid.is_none() && request.expected_amount()?.is_some() {
                return Err(at(Error::new(
                    ErrorKind::AmountMismatch,
                    Stage::Verify,
                    "the gateway's answer names no paid amount and currency to check the invoice against",
                )
                .with_gateway(Self::NAME)));
            }
            let mut receipt = Receipt::new(id);
            receipt.reference_id = support::text_of(&answer, &["payment_id"])
                .filter(|payment| !payment.is_empty())
                .map(String::from);
            receipt.amount = support::paid_in(Self::NAME, request, paid).map_err(at)?;
            receipt.paid_at = support::text_of(&answer, &["paid_at"])
                .filter(|time| !time.is_empty())
                .map(String::from);

            Ok(receipt)
        })
    }

    fn status<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<StatusResult>> {
        Box::pin(async move {
            let answer = self
                .invoice(Stage::Status, Stakes::MovesNothing, transaction_id)
                .await
                .map_err(|error| error.with_transaction_id(transaction_id))?;
            let state = support::text_of(&answer, &["status"]).map(|state| state.into_owned());

            Ok(StatusResult {
                transaction_id: transaction_id.to_owned(),
                status: payment_status(state.as_deref().unwrap_or_default()),
                provider_status: state,
                amount: paid_amount(&answer),
            })
        })
    }

    fn verify_webhook<'a>(&'a self, callback: &'a Callback) -> BoxFuture<'a, Result<WebhookEvent>> {
        Box::pin(async move {
            let invalid = |message: &str| support::webhook_invalid(Self::NAME, message);
            let Some(expected) = self
                .config
                .webhook_token
                .as_ref()
                .filter(|token| !token.is_empty())
            else {
                return Err(Error::config(
                    "`MULTIPAY_XENDIT_WEBHOOK_TOKEN` is unset, so a webhook can't be checked",
                )
                .with_gateway(Self::NAME));
            };
            let Some(token) = callback
                .header("x-callback-token")
                .filter(|token| !token.is_empty())
            else {
                return Err(invalid("the webhook carries no `x-callback-token` header"));
            };
            if !crate::crypto::constant_time_eq(token.as_bytes(), expected.expose().as_bytes()) {
                return Err(invalid("the webhook's callback token doesn't match"));
            }
            let body = callback.raw_body();
            if body.is_empty() {
                return Err(invalid("the webhook carries no body"));
            }
            let payload: Value =
                serde_json::from_slice(body).map_err(|_| invalid("the body isn't JSON"))?;
            let now = SystemTime::now();
            // An invoice can be paid long after it was created, so only its payment and update
            // times say when the notification's event happened.
            for name in ["paid_at", "updated"] {
                if let Some(time) = support::text_of(&payload, &[name])
                    && !support::recent(&time, now)
                {
                    return Err(invalid("the webhook is too old or too far ahead"));
                }
            }
            let state = support::text_of(&payload, &["status"])
                .unwrap_or_default()
                .into_owned();
            let event_id = callback
                .header("webhook-id")
                .and_then(support::trimmed)
                .or_else(|| {
                    let id = support::trimmed_of(&payload, &["id"])?;
                    let status = support::trimmed(&state)?;
                    Some(format!("{id}:{status}"))
                });

            Ok(WebhookEvent {
                event_id,
                transaction_id: support::text_of(&payload, &["id", "invoice_id", "external_id"])
                    .filter(|id| !id.is_empty())
                    .map(String::from),
                status: payment_status(&state),
                event_type: state,
                payload,
            })
        })
    }
}

/// What an invoice says was paid, in its own currency.
fn paid_amount(invoice: &Value) -> Option<Money> {
    let currency = support::currency_of(invoice, &["currency"])?;

    support::decimal_of(invoice, &["paid_amount", "amount"], currency)
}

/// The invoice's state as this crate names it.
fn payment_status(state: &str) -> PaymentStatus {
    match state.to_ascii_uppercase().as_str() {
        "PAID" | "SETTLED" => PaymentStatus::Paid,
        "PENDING" => PaymentStatus::Pending,
        "EXPIRED" => PaymentStatus::Cancelled,
        _ => PaymentStatus::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use laravel::http::client;

    use crate::money::Currency;

    use super::*;
    use crate::drivers::testing::{settings, with_env};

    const VARS: &[(&str, &str)] = &[
        ("MULTIPAY_XENDIT_SECRET_KEY", "xnd_secret-1"),
        ("MULTIPAY_XENDIT_CALLBACK_URL", "https://shop.test/callback"),
        ("MULTIPAY_XENDIT_WEBHOOK_TOKEN", "callback-token-1"),
    ];

    fn vars(without: &str) -> Vec<(String, String)> {
        VARS.iter()
            .filter(|(variable, _)| *variable != without)
            .map(|(variable, value)| ((*variable).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn driver() -> Xendit {
        Xendit::new(
            laravel::config().section::<XenditConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(1_250, Currency::Usd))
            .transaction_id("order-1")
            .detail("description", "A book")
    }

    fn now_text() -> String {
        let seconds = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        format!("{seconds}")
    }

    fn invoice_answer(status: &str) -> Value {
        json!({
            "id": "inv_1",
            "external_id": "order-1",
            "status": status,
            "amount": 12.5,
            "paid_amount": 12.5,
            "currency": "USD",
            "payment_id": "py_1",
            "paid_at": "2026-12-25T12:00:00.000Z",
            "updated": now_text(),
        })
    }

    fn webhook(body: Value, token: Option<&str>) -> Callback {
        let mut callback = Callback::from_json(&body)
            .unwrap()
            .with_raw_body(serde_json::to_vec(&body).unwrap());
        if let Some(token) = token {
            callback = callback.with_headers([("x-callback-token".to_owned(), token.to_owned())]);
        }
        callback
    }

    #[tokio::test]
    async fn a_purchase_creates_an_invoice_and_redirects_to_xendit() {
        with_env(vars(""), || async {
            let http = client::fake().with(
                "api.xendit.co/v2/invoices",
                client::response().json(json!({
                    "id": "inv_1",
                    "invoice_url": "https://checkout.xendit.co/web/inv_1",
                    "status": "PENDING",
                })),
            );
            let purchase = Driver::purchase(&driver(), &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "inv_1");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect("https://checkout.xendit.co/web/inv_1".to_owned())
            );
            let credentials = base64::engine::general_purpose::STANDARD.encode("xnd_secret-1:");
            http.assert_sent(|request| {
                request.method().as_str() == "POST"
                    && request.url() == "https://api.xendit.co/v2/invoices"
                    && request.header("authorization") == Some(&format!("Basic {credentials}"))
                    && request.json::<Value>().unwrap()
                        == json!({
                            "external_id": "order-1",
                            "amount": 12.5,
                            "currency": "USD",
                            "description": "A book",
                            "invoice_duration": 86_400,
                            "success_redirect_url": "https://shop.test/callback",
                            "failure_redirect_url": "https://shop.test/callback",
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_paid_invoice_is_a_receipt_and_its_amount_and_currency_are_checked() {
        with_env(vars(""), || async {
            let http = client::fake().with(
                "api.xendit.co/v2/invoices/inv_1",
                client::response().json(invoice_answer("PAID")),
            );
            let receipt = Driver::verify(
                &driver(),
                &VerifyRequest::new("inv_1", Callback::new()).with_invoice(invoice()),
            )
            .await
            .unwrap();

            assert_eq!(receipt.transaction_id, "inv_1");
            assert_eq!(receipt.reference_id.as_deref(), Some("py_1"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(1_250, Currency::Usd))
            );
            assert_eq!(receipt.paid_at.as_deref(), Some("2026-12-25T12:00:00.000Z"));
            http.assert_sent(|request| {
                request.method().as_str() == "GET"
                    && request.url() == "https://api.xendit.co/v2/invoices/inv_1"
            });
        })
        .await;
    }

    #[tokio::test]
    async fn an_unpaid_invoice_is_refused_and_an_expired_one_is_the_buyers() {
        with_env(vars(""), || async {
            for (state, cancelled) in [("PENDING", false), ("EXPIRED", true)] {
                let _http = client::fake().with(
                    "api.xendit.co/v2/invoices/inv_1",
                    client::response().json(invoice_answer(state)),
                );
                let error =
                    Driver::verify(&driver(), &VerifyRequest::new("inv_1", Callback::new()))
                        .await
                        .unwrap_err();

                assert_eq!(
                    error.kind(),
                    if cancelled {
                        ErrorKind::UserCancelled
                    } else {
                        ErrorKind::Refused
                    },
                    "{state}: {error}"
                );
                assert_eq!(error.transaction_id(), Some("inv_1"));
                assert!(error.message().contains(state), "{error}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_answer_at_verify_is_uncertain_and_at_purchase_is_transient() {
        with_env(vars(""), || async {
            for outage in [
                client::FakeHandler::from(client::response().status(500)),
                client::failed_connection(),
            ] {
                let _http = client::fake().with("api.xendit.co/**", outage);
                let verify =
                    Driver::verify(&driver(), &VerifyRequest::new("inv_1", Callback::new()))
                        .await
                        .unwrap_err();
                let purchase = Driver::purchase(&driver(), &invoice()).await.unwrap_err();

                assert!(verify.is_uncertain(), "{verify}");
                assert_eq!(verify.transaction_id(), Some("inv_1"));
                assert_eq!(purchase.kind(), ErrorKind::Transient);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_paid_amount_that_differs_from_the_invoice_is_refused() {
        with_env(vars(""), || async {
            for (amount, currency) in [
                (json!(10.0), json!("USD")),
                (json!(12.5), json!("EUR")),
                (Value::Null, json!("USD")),
                (json!(12.5), Value::Null),
            ] {
                let mut answer = invoice_answer("PAID");
                answer["paid_amount"] = amount.clone();
                answer["amount"] = amount;
                answer["currency"] = currency;
                let _http = client::fake().with(
                    "api.xendit.co/v2/invoices/inv_1",
                    client::response().json(answer),
                );
                let error = Driver::verify(
                    &driver(),
                    &VerifyRequest::new("inv_1", Callback::new()).with_invoice(invoice()),
                )
                .await
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::AmountMismatch, "{error}");
                assert_eq!(error.transaction_id(), Some("inv_1"));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn an_invoices_state_is_read_by_status_and_mapped() {
        with_env(vars(""), || async {
            for (state, expected) in [
                ("PENDING", PaymentStatus::Pending),
                ("PAID", PaymentStatus::Paid),
                ("SETTLED", PaymentStatus::Paid),
                ("EXPIRED", PaymentStatus::Cancelled),
                ("something_new", PaymentStatus::Unknown),
            ] {
                let _http = client::fake().with(
                    "api.xendit.co/v2/invoices/inv_1",
                    client::response().json(invoice_answer(state)),
                );
                let read = Driver::status(&driver(), "inv_1").await.unwrap();

                assert_eq!(read.status, expected, "{state}");
                assert_eq!(read.provider_status.as_deref(), Some(state));
                assert_eq!(read.amount, Some(Money::from_minor(1_250, Currency::Usd)));
            }
            assert_eq!(
                Driver::refund(&driver(), &crate::types::RefundRequest::new("inv_1"))
                    .await
                    .unwrap_err()
                    .kind(),
                ErrorKind::Unsupported
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_with_the_right_token_is_read_and_one_without_it_is_refused() {
        with_env(vars(""), || async {
            let driver = driver();
            let body = json!({
                "id": "inv_1", "external_id": "order-1", "status": "PAID",
                "amount": 12.5, "paid_amount": 12.5, "currency": "USD",
                "paid_at": now_text(),
                "created": "2020-01-01T00:00:00.000Z",
            });
            let event = driver
                .verify_webhook(&webhook(body.clone(), Some("callback-token-1")))
                .await
                .unwrap();

            assert_eq!(event.event_id.as_deref(), Some("inv_1:PAID"));
            assert_eq!(event.event_type, "PAID");
            assert_eq!(event.transaction_id.as_deref(), Some("inv_1"));
            assert_eq!(event.status, PaymentStatus::Paid);

            let mut changed = body.clone();
            changed["status"] = json!("EXPIRED");
            let mut expired = body.clone();
            expired["paid_at"] = json!("2020-01-01T00:00:00.000Z");
            for (name, callback) in [
                (
                    "tampered body, wrong token",
                    webhook(changed, Some("other")),
                ),
                ("wrong token", webhook(body.clone(), Some("other"))),
                ("missing token", webhook(body.clone(), None)),
                ("expired", webhook(expired, Some("callback-token-1"))),
            ] {
                let error = driver.verify_webhook(&callback).await.unwrap_err();

                assert_eq!(error.kind(), ErrorKind::WebhookInvalid, "{name}: {error}");
                assert_eq!(error.stage(), Stage::Webhook);
                assert_eq!(error.gateway(), Some("xendit"));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn the_callback_names_the_invoice_by_its_id() {
        with_env(vars(""), || async {
            let driver = driver();

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("id", "inv_1")]))
                    .unwrap(),
                "inv_1"
            );
            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("external_id", "order-1")]))
                    .unwrap(),
                "order-1"
            );
            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::new())
                    .unwrap_err()
                    .kind(),
                ErrorKind::Validation
            );
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_setting_is_named() {
        for variable in ["MULTIPAY_XENDIT_SECRET_KEY", "MULTIPAY_XENDIT_CALLBACK_URL"] {
            with_env(vars(variable), || async {
                let error = Xendit::new(
                    laravel::config().section::<XenditConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{variable}");
                assert!(error.message().contains(variable), "{error}");
                assert_eq!(error.gateway(), Some("xendit"));
            })
            .await;
        }
        with_env(vars("MULTIPAY_XENDIT_WEBHOOK_TOKEN"), || async {
            let error =
                Driver::verify_webhook(&driver(), &Callback::new().with_raw_body(b"{}".to_vec()))
                    .await
                    .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Config);
            assert!(
                error.message().contains("MULTIPAY_XENDIT_WEBHOOK_TOKEN"),
                "{error}"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_rial_invoice_is_refused_before_any_request() {
        with_env(vars(""), || async {
            let nothing = client::fake();
            let error = Driver::purchase(
                &driver(),
                &Invoice::new().amount(Money::from_minor(1_250_000, Currency::Irr)),
            )
            .await
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Purchase);
            nothing.assert_nothing_sent();
        })
        .await;
    }

    #[tokio::test]
    async fn debug_never_shows_a_credential() {
        with_env(vars(""), || async {
            let printed = format!("{:?}", driver());

            assert!(
                !printed.contains("xnd_secret-1") && !printed.contains("callback-token-1"),
                "{printed}"
            );
        })
        .await;
    }
}
