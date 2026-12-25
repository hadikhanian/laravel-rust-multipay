//! The `razorpay` gateway driver: Razorpay's Payment Links and Orders v1 API.
//!
//! A payment starts as a hosted payment link (`plink_…`), or as an order (`order_…`) the
//! application's own Razorpay Checkout form pays when `MULTIPAY_RAZORPAY_MODE` is `order`. The
//! payment link or order id is the transaction id; both are read back from the API at verify and
//! status, and a refund names the payment (`pay_…`) it gives back.
//!
//! Webhooks carry their HMAC-SHA256 in the `X-Razorpay-Signature` header, written in hexadecimal.
//! The signed event's `created_at` is checked, so an old notification can't be replayed.

use std::fmt;
use std::time::{Duration, SystemTime};

use laravel::http::client;
use serde_json::{Value, json};

use crate::Settings;
use crate::config::RazorpayConfig;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::money::Money;
use crate::secret::Secret;
use crate::types::{
    Callback, Invoice, PaymentAction, PaymentStatus, PurchaseResult, Receipt, RefundRequest,
    RefundResult, StatusResult, VerifyRequest, WebhookEvent,
};

const CAPABILITIES: &[Capability] = &[
    Capability::Purchase,
    Capability::Verify,
    Capability::Refund,
    Capability::Status,
    Capability::Webhook,
];

/// The API's address.
const API: &str = "https://api.razorpay.com/v1";

/// How a payment starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// A hosted payment link.
    PaymentLink,
    /// An order the application's own form pays.
    Order,
}

/// Razorpay's gateway.
pub struct Razorpay {
    config: RazorpayConfig,
    mode: Mode,
    timeout: Duration,
}

impl Razorpay {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "razorpay";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`] error naming the variable
    /// when the key id or secret is unset, when `mode` isn't `payment_link` or `order`, or when
    /// the callback address is missing or not an absolute `http://` or `https://` one.
    pub fn new(config: RazorpayConfig, settings: &Settings) -> Result<Self> {
        if config
            .key_id
            .as_deref()
            .is_none_or(|id| id.trim().is_empty())
        {
            return Err(Error::config(
                "`MULTIPAY_RAZORPAY_KEY_ID` is unset, so the gateway can't authenticate",
            )
            .with_gateway(Self::NAME));
        }
        if config.key_secret.as_ref().is_none_or(Secret::is_empty) {
            return Err(Error::config(
                "`MULTIPAY_RAZORPAY_KEY_SECRET` is unset, so the gateway can't authenticate",
            )
            .with_gateway(Self::NAME));
        }
        let mode = match config
            .mode
            .as_deref()
            .map(str::trim)
            .filter(|mode| !mode.is_empty())
            .unwrap_or("payment_link")
            .to_ascii_lowercase()
            .as_str()
        {
            "payment_link" => Mode::PaymentLink,
            "order" => Mode::Order,
            other => {
                return Err(Error::config(format!(
                    "`MULTIPAY_RAZORPAY_MODE` is `{other}`; pick `payment_link` or `order`"
                ))
                .with_gateway(Self::NAME));
            }
        };
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_RAZORPAY_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            mode,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The key id every request authenticates with.
    fn key_id(&self) -> &str {
        self.config.key_id.as_deref().unwrap_or("")
    }

    /// The key secret every request authenticates with.
    fn secret(&self) -> &str {
        self.config.key_secret.as_ref().map_or("", Secret::expose)
    }

    /// Send a request as the account and read the gateway's JSON answer.
    async fn call(
        &self,
        stage: Stage,
        stakes: Stakes,
        request: client::PendingRequest,
    ) -> Result<Value> {
        let request = request
            .basic_auth(self.key_id(), self.secret())
            .accept_json()
            .timeout(self.timeout);

        support::json_request(Self::NAME, stage, stakes, request).await
    }

    /// Read the payment link or order a transaction id names.
    async fn read(&self, stage: Stage, stakes: Stakes, id: &str) -> Result<Value> {
        let path = if id.starts_with("plink_") {
            format!("/payment_links/{id}")
        } else {
            format!("/orders/{id}")
        };

        self.call(stage, stakes, http::client().get(format!("{API}{path}")))
            .await
    }
}

impl fmt::Debug for Razorpay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Razorpay")
            .field("mode", &self.mode)
            .field("callback_url", &self.config.callback_url)
            .field("key_id", &self.config.key_id)
            .field("key_secret", &self.config.key_secret)
            .field("webhook_secret", &self.config.webhook_secret)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl Driver for Razorpay {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("razorpay_payment_link_id")
            .or_else(|| callback.get("razorpay_order_id"))
            .or_else(|| callback.get("order_id"))
            .or_else(|| callback.get("payment_link_id"))
            .filter(|id| !id.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(
                    Stage::Callback,
                    "the callback names no payment link or order id",
                )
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
                "MULTIPAY_RAZORPAY_CALLBACK_URL",
            )?;
            let reference = support::reference(invoice);
            let description = support::detail_text(invoice, &["description", "name"])
                .unwrap_or_else(|| reference.clone());
            match self.mode {
                Mode::PaymentLink => {
                    let body = json!({
                        "amount": total.minor(),
                        "currency": total.currency().code(),
                        "description": description,
                        "reference_id": reference,
                        "callback_url": callback,
                        "callback_method": "get",
                        "notes": { "order_id": reference },
                    });
                    let answer = self
                        .call(
                            Stage::Purchase,
                            Stakes::MovesNothing,
                            http::client()
                                .post(format!("{API}/payment_links"))
                                .json(&body),
                        )
                        .await?;
                    let id = support::text_of(&answer, &["id"])
                        .filter(|id| !id.is_empty())
                        .ok_or_else(|| {
                            Error::new(
                                ErrorKind::Transient,
                                Stage::Purchase,
                                "the gateway's answer names no payment link `id`",
                            )
                            .with_gateway(Self::NAME)
                        })?
                        .into_owned();
                    let url = support::text_of(&answer, &["short_url"]).ok_or_else(|| {
                        Error::new(
                            ErrorKind::Transient,
                            Stage::Purchase,
                            "the gateway's answer names no payment link `short_url`",
                        )
                        .with_gateway(Self::NAME)
                    })?;

                    Ok(PurchaseResult {
                        transaction_id: id,
                        action: PaymentAction::Redirect(support::page(Self::NAME, &url)?),
                    })
                }
                Mode::Order => {
                    let body = json!({
                        "amount": total.minor(),
                        "currency": total.currency().code(),
                        "receipt": reference,
                        "notes": { "order_id": reference },
                    });
                    let answer = self
                        .call(
                            Stage::Purchase,
                            Stakes::MovesNothing,
                            http::client().post(format!("{API}/orders")).json(&body),
                        )
                        .await?;
                    let id = support::text_of(&answer, &["id"])
                        .filter(|id| !id.is_empty())
                        .ok_or_else(|| {
                            Error::new(
                                ErrorKind::Transient,
                                Stage::Purchase,
                                "the gateway's answer names no order `id`",
                            )
                            .with_gateway(Self::NAME)
                        })?
                        .into_owned();

                    Ok(PurchaseResult {
                        transaction_id: id.clone(),
                        action: PaymentAction::ClientSecret(id),
                    })
                }
            }
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let id = &request.transaction_id;
            let at = |error: Error| error.with_transaction_id(id);
            let answer = self
                .read(Stage::Verify, Stakes::MovesMoney, id)
                .await
                .map_err(at)?;
            let state = support::text_of(&answer, &["status"])
                .unwrap_or_default()
                .to_ascii_lowercase();

            if matches!(state.as_str(), "cancelled" | "expired") {
                return Err(at(Error::new(
                    ErrorKind::UserCancelled,
                    Stage::Verify,
                    format!("Razorpay says the payment link is `{state}`"),
                )
                .with_gateway(Self::NAME)));
            }
            if state != "paid" {
                return Err(at(Error::new(
                    ErrorKind::Refused,
                    Stage::Verify,
                    format!("Razorpay says the payment is `{state}`, not paid"),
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
            let callback_payment = request.callback.get("razorpay_payment_id");
            receipt.reference_id = callback_payment
                .filter(|payment| !payment.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    support::field(&answer, &["payments"])
                        .and_then(Value::as_array)
                        .and_then(|payments| payments.first())
                        .and_then(|payment| support::text_of(payment, &["payment_id", "id"]))
                        .filter(|payment| !payment.is_empty())
                        .map(String::from)
                })
                .or_else(|| {
                    support::text_of(&answer, &["payment_id", "receipt"])
                        .filter(|reference| !reference.is_empty())
                        .map(String::from)
                });
            receipt.amount = support::paid_in(Self::NAME, request, paid).map_err(at)?;
            receipt.paid_at = support::text_of(&answer, &["paid_at", "created_at"])
                .filter(|time| !time.is_empty())
                .map(String::from);

            Ok(receipt)
        })
    }

    fn refund<'a>(&'a self, request: &'a RefundRequest) -> BoxFuture<'a, Result<RefundResult>> {
        Box::pin(async move {
            let id = &request.transaction_id;
            let at = |error: Error| error.with_transaction_id(id);
            let payment_id = match request.reference_id.as_deref() {
                Some(reference) if !reference.trim().is_empty() => reference.to_owned(),
                _ if id.starts_with("pay_") => id.clone(),
                _ if id.starts_with("plink_") => {
                    let link = self
                        .read(Stage::Refund, Stakes::MovesNothing, id)
                        .await
                        .map_err(at)?;
                    support::text_of(&link, &["payment_id"])
                        .filter(|payment| !payment.is_empty())
                        .map(String::from)
                        .or_else(|| {
                            support::field(&link, &["payments"])
                                .and_then(Value::as_array)
                                .and_then(|payments| payments.first())
                                .and_then(|payment| {
                                    support::text_of(payment, &["payment_id", "id"])
                                })
                                .filter(|payment| !payment.is_empty())
                                .map(String::from)
                        })
                        .ok_or_else(|| {
                            at(Error::new(
                                ErrorKind::Refused,
                                Stage::Refund,
                                "the payment link names no payment to refund",
                            )
                            .with_gateway(Self::NAME))
                        })?
                }
                _ => {
                    let listed = self
                        .call(
                            Stage::Refund,
                            Stakes::MovesNothing,
                            http::client().get(format!("{API}/orders/{id}/payments")),
                        )
                        .await
                        .map_err(at)?;
                    support::field(&listed, &["items"])
                        .and_then(Value::as_array)
                        .and_then(|items| items.first())
                        .and_then(|payment| support::text_of(payment, &["id"]))
                        .filter(|payment| !payment.is_empty())
                        .map(String::from)
                        .ok_or_else(|| {
                            at(Error::new(
                                ErrorKind::Refused,
                                Stage::Refund,
                                "the order names no payment to refund",
                            )
                            .with_gateway(Self::NAME))
                        })?
                }
            };
            let mut body = json!({
                "speed": "normal",
                "notes": { "order_id": id },
            });
            if let Some(part) = request.amount {
                body["amount"] = json!(part.minor());
            }
            let answer = self
                .call(
                    Stage::Refund,
                    Stakes::MovesMoney,
                    http::client()
                        .post(format!("{API}/payments/{payment_id}/refund"))
                        .json(&body),
                )
                .await
                .map_err(at)?;
            let state = support::text_of(&answer, &["status"])
                .unwrap_or_default()
                .to_ascii_lowercase();
            if state == "failed" {
                return Err(at(Error::new(
                    ErrorKind::Refused,
                    Stage::Refund,
                    "Razorpay says the refund failed",
                )
                .with_gateway(Self::NAME)));
            }
            let mut refunded = RefundResult::new(id);
            refunded.reference_id = support::text_of(&answer, &["id"])
                .filter(|reference| !reference.is_empty())
                .map(String::from);
            refunded.amount = support::currency_of(&answer, &["currency"])
                .and_then(|currency| {
                    support::integer_of(&answer, &["amount"])
                        .map(|minor| Money::from_minor(minor, currency))
                })
                .or(request.amount);

            Ok(refunded)
        })
    }

    fn status<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<StatusResult>> {
        Box::pin(async move {
            let answer = self
                .read(Stage::Status, Stakes::MovesNothing, transaction_id)
                .await
                .map_err(|error| error.with_transaction_id(transaction_id))?;
            let state = support::text_of(&answer, &["status"]).map(|state| state.into_owned());

            Ok(StatusResult {
                transaction_id: transaction_id.to_owned(),
                status: payment_status(state.as_deref().unwrap_or_default()),
                provider_status: state,
                amount: paid_or_total(&answer),
            })
        })
    }

    fn verify_webhook<'a>(&'a self, callback: &'a Callback) -> BoxFuture<'a, Result<WebhookEvent>> {
        Box::pin(async move {
            let invalid = |message: &str| support::webhook_invalid(Self::NAME, message);
            let Some(secret) = self
                .config
                .webhook_secret
                .as_ref()
                .filter(|secret| !secret.is_empty())
            else {
                return Err(Error::config(
                    "`MULTIPAY_RAZORPAY_WEBHOOK_SECRET` is unset, so a webhook can't be checked",
                )
                .with_gateway(Self::NAME));
            };
            let body = callback.raw_body();
            if body.is_empty() {
                return Err(invalid("the webhook carries no body"));
            }
            let Some(signature) = callback
                .header("x-razorpay-signature")
                .filter(|signature| !signature.trim().is_empty())
            else {
                return Err(invalid(
                    "the webhook carries no `X-Razorpay-Signature` header",
                ));
            };
            let digest = crate::crypto::hmac_sha256(secret.expose().as_bytes(), body)
                .map_err(|_| invalid("the webhook secret can't sign"))?;
            if !support::hex_matches(&digest, signature) {
                return Err(invalid("the webhook's signature doesn't match its body"));
            }
            let payload: Value =
                serde_json::from_slice(body).map_err(|_| invalid("the body isn't JSON"))?;
            let created = support::integer_of(&payload, &["created_at"])
                .map(|time| time.to_string())
                .or_else(|| support::text_of(&payload, &["created_at"]).map(String::from));
            if let Some(created) = created
                && !support::recent(&created, SystemTime::now())
            {
                return Err(invalid("the webhook is too old or too far ahead"));
            }
            let event = support::text_of(&payload, &["event"])
                .unwrap_or_default()
                .into_owned();
            let entities = support::field(&payload, &["payload"]);
            let subject = entities.and_then(|entities| {
                ["payment", "order", "payment_link", "refund"]
                    .iter()
                    .find_map(|name| {
                        support::field(entities, &[name])
                            .and_then(|entity| support::field(entity, &["entity"]))
                    })
            });
            let event_id = callback
                .header("x-razorpay-event-id")
                .and_then(support::trimmed)
                .or_else(|| support::trimmed_of(&payload, &["event_id", "id"]));

            Ok(WebhookEvent {
                event_id,
                transaction_id: subject
                    .and_then(|subject| support::text_of(subject, &["order_id", "id"]))
                    .filter(|id| !id.is_empty())
                    .map(String::from),
                status: event_status(&event, subject),
                event_type: event,
                payload,
            })
        })
    }
}

/// What an order or a payment link says was paid.
fn paid_amount(answer: &Value) -> Option<Money> {
    let currency = support::currency_of(answer, &["currency"])?;

    support::integer_of(answer, &["amount_paid", "amount"])
        .map(|minor| Money::from_minor(minor, currency))
}

/// The paid amount when one was taken, else the payment's total.
fn paid_or_total(answer: &Value) -> Option<Money> {
    let currency = support::currency_of(answer, &["currency"])?;
    let minor = support::integer_of(answer, &["amount_paid"])
        .filter(|minor| *minor > 0)
        .or_else(|| support::integer_of(answer, &["amount"]))?;

    Some(Money::from_minor(minor, currency))
}

/// Razorpay's state as this crate names it.
fn payment_status(state: &str) -> PaymentStatus {
    match state.to_ascii_lowercase().as_str() {
        "paid" | "captured" => PaymentStatus::Paid,
        "created" | "attempted" | "partially_paid" | "authorized" => PaymentStatus::Pending,
        "cancelled" | "canceled" | "expired" => PaymentStatus::Cancelled,
        "failed" => PaymentStatus::Failed,
        "refunded" => PaymentStatus::Refunded,
        _ => PaymentStatus::Unknown,
    }
}

/// What a webhook's event and its subject report.
fn event_status(event: &str, subject: Option<&Value>) -> PaymentStatus {
    match event.to_ascii_lowercase().as_str() {
        "payment.captured" | "order.paid" | "payment_link.paid" => return PaymentStatus::Paid,
        "payment.authorized" => return PaymentStatus::Pending,
        "payment.failed" => return PaymentStatus::Failed,
        "refund.created" | "refund.processed" => return PaymentStatus::Refunded,
        "payment_link.cancelled" | "payment_link.expired" => return PaymentStatus::Cancelled,
        _ => {}
    }
    let state = subject.and_then(|subject| support::text_of(subject, &["status"]));

    state.map_or(PaymentStatus::Unknown, |state| payment_status(&state))
}

#[cfg(test)]
mod tests {
    use laravel::http::client;

    use base64::Engine as _;

    use super::*;
    use crate::drivers::testing::{settings, with_env};
    use crate::money::Currency;

    const VARS: &[(&str, &str)] = &[
        ("MULTIPAY_RAZORPAY_KEY_ID", "rzp_key-1"),
        ("MULTIPAY_RAZORPAY_KEY_SECRET", "rzp_secret-1"),
        (
            "MULTIPAY_RAZORPAY_CALLBACK_URL",
            "https://shop.test/callback",
        ),
        ("MULTIPAY_RAZORPAY_WEBHOOK_SECRET", "whsec-1"),
    ];

    fn vars(without: &str) -> Vec<(String, String)> {
        VARS.iter()
            .filter(|(variable, _)| *variable != without)
            .map(|(variable, value)| ((*variable).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn driver() -> Razorpay {
        Razorpay::new(
            laravel::config().section::<RazorpayConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(1_250, Currency::Inr))
            .transaction_id("order-1")
            .detail("description", "A book")
    }

    fn now_text() -> String {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            .to_string()
    }

    fn link(state: &str) -> Value {
        json!({
            "id": "plink_1",
            "status": state,
            "amount": 1250,
            "amount_paid": 1250,
            "currency": "INR",
            "payments": [{ "payment_id": "pay_1", "amount": 1250, "status": "captured" }],
        })
    }

    fn order(state: &str) -> Value {
        json!({
            "id": "order_1",
            "status": state,
            "amount": 1250,
            "amount_paid": 1250,
            "currency": "INR",
            "receipt": "order-1",
        })
    }

    fn webhook(body: &Value, signature: Option<String>) -> Callback {
        let raw = serde_json::to_vec(body).unwrap();
        let callback = Callback::from_json(body).unwrap().with_raw_body(raw);
        match signature {
            Some(signature) => {
                callback.with_headers([("X-Razorpay-Signature".to_owned(), signature)])
            }
            None => callback,
        }
    }

    fn signed(body: &Value, key: &str) -> String {
        let raw = serde_json::to_vec(body).unwrap();
        hex::encode(crate::crypto::hmac_sha256(key.as_bytes(), &raw).unwrap())
    }

    #[tokio::test]
    async fn a_purchase_creates_a_payment_link_and_redirects_to_it() {
        with_env(vars(""), || async {
            let http = client::fake().with(
                "api.razorpay.com/v1/payment_links",
                client::response().json(json!({
                    "id": "plink_1",
                    "short_url": "https://rzp.io/i/abc",
                    "status": "created",
                })),
            );
            let purchase = Driver::purchase(&driver(), &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "plink_1");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect("https://rzp.io/i/abc".to_owned())
            );
            let credentials =
                base64::engine::general_purpose::STANDARD.encode("rzp_key-1:rzp_secret-1");
            http.assert_sent(|request| {
                request.method().as_str() == "POST"
                    && request.url() == "https://api.razorpay.com/v1/payment_links"
                    && request.header("authorization") == Some(&format!("Basic {credentials}"))
                    && request.json::<Value>().unwrap()
                        == json!({
                            "amount": 1250,
                            "currency": "INR",
                            "description": "A book",
                            "reference_id": "order-1",
                            "callback_url": "https://shop.test/callback",
                            "callback_method": "get",
                            "notes": { "order_id": "order-1" },
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn order_mode_creates_an_order_the_applications_form_pays() {
        let mut env = vars("");
        env.push(("MULTIPAY_RAZORPAY_MODE".to_owned(), "order".to_owned()));
        with_env(env, || async {
            let http = client::fake().with(
                "api.razorpay.com/v1/orders",
                client::response().json(json!({ "id": "order_1", "status": "created" })),
            );
            let purchase = Driver::purchase(&driver(), &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "order_1");
            assert_eq!(
                purchase.action,
                PaymentAction::ClientSecret("order_1".to_owned())
            );
            http.assert_sent(|request| {
                request.method().as_str() == "POST"
                    && request.url() == "https://api.razorpay.com/v1/orders"
                    && request.json::<Value>().unwrap()
                        == json!({
                            "amount": 1250,
                            "currency": "INR",
                            "receipt": "order-1",
                            "notes": { "order_id": "order-1" },
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_paid_payment_link_is_a_receipt_and_its_amount_and_currency_are_checked() {
        with_env(vars(""), || async {
            let http = client::fake().with(
                "api.razorpay.com/v1/payment_links/plink_1",
                client::response().json(link("paid")),
            );
            let receipt = Driver::verify(
                &driver(),
                &VerifyRequest::new(
                    "plink_1",
                    Callback::from_pairs([("razorpay_payment_id", "pay_from_callback")]),
                )
                .with_invoice(invoice()),
            )
            .await
            .unwrap();

            assert_eq!(receipt.transaction_id, "plink_1");
            assert_eq!(receipt.reference_id.as_deref(), Some("pay_from_callback"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(1_250, Currency::Inr))
            );
            http.assert_sent(|request| {
                request.method().as_str() == "GET"
                    && request.url() == "https://api.razorpay.com/v1/payment_links/plink_1"
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_paid_order_is_a_receipt() {
        with_env(vars(""), || async {
            let _http = client::fake().with(
                "api.razorpay.com/v1/orders/order_1",
                client::response().json(order("paid")),
            );
            let receipt = Driver::verify(
                &driver(),
                &VerifyRequest::new("order_1", Callback::new()).with_invoice(invoice()),
            )
            .await
            .unwrap();

            assert_eq!(receipt.transaction_id, "order_1");
            assert_eq!(receipt.reference_id.as_deref(), Some("order-1"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(1_250, Currency::Inr))
            );
        })
        .await;
    }

    #[tokio::test]
    async fn an_unpaid_payment_is_refused_and_a_cancelled_link_is_the_buyers() {
        with_env(vars(""), || async {
            for (id, answer, cancelled) in [
                ("plink_1", link("created"), false),
                ("plink_1", link("partially_paid"), false),
                ("plink_1", link("cancelled"), true),
                ("plink_1", link("expired"), true),
                ("order_1", order("created"), false),
                ("order_1", order("attempted"), false),
            ] {
                let pattern = if id.starts_with("plink_") {
                    "api.razorpay.com/v1/payment_links/*"
                } else {
                    "api.razorpay.com/v1/orders/*"
                };
                let _http = client::fake().with(pattern, client::response().json(answer));
                let error = Driver::verify(&driver(), &VerifyRequest::new(id, Callback::new()))
                    .await
                    .unwrap_err();

                assert_eq!(
                    error.kind(),
                    if cancelled {
                        ErrorKind::UserCancelled
                    } else {
                        ErrorKind::Refused
                    },
                    "{id}: {error}"
                );
                assert_eq!(error.transaction_id(), Some(id));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_answer_at_verify_or_refund_is_uncertain() {
        with_env(vars(""), || async {
            for outage in [
                client::FakeHandler::from(client::response().status(500)),
                client::failed_connection(),
            ] {
                let _http = client::fake().with("api.razorpay.com/**", outage);
                let verify =
                    Driver::verify(&driver(), &VerifyRequest::new("order_1", Callback::new()))
                        .await
                        .unwrap_err();
                let mut refund = RefundRequest::new("order_1")
                    .with_amount(Money::from_minor(500, Currency::Inr));
                refund.reference_id = Some("pay_1".to_owned());
                let refund = Driver::refund(&driver(), &refund).await.unwrap_err();
                let purchase = Driver::purchase(&driver(), &invoice()).await.unwrap_err();

                for uncertain in [&verify, &refund] {
                    assert!(uncertain.is_uncertain(), "{uncertain}");
                    assert_eq!(uncertain.transaction_id(), Some("order_1"));
                }
                assert_eq!(purchase.kind(), ErrorKind::Transient);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_paid_amount_that_differs_from_the_invoice_is_refused() {
        with_env(vars(""), || async {
            for (amount, currency) in [(1000, "INR"), (1250, "USD")] {
                let mut answer = order("paid");
                answer["amount_paid"] = json!(amount);
                answer["currency"] = json!(currency);
                let _http = client::fake().with(
                    "api.razorpay.com/v1/orders/order_1",
                    client::response().json(answer),
                );
                let error = Driver::verify(
                    &driver(),
                    &VerifyRequest::new("order_1", Callback::new()).with_invoice(invoice()),
                )
                .await
                .unwrap_err();

                assert_eq!(
                    error.kind(),
                    ErrorKind::AmountMismatch,
                    "{amount} {currency}"
                );
                assert_eq!(error.transaction_id(), Some("order_1"));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_refund_gives_back_the_whole_payment_or_part_of_it() {
        with_env(vars(""), || async {
            let http = client::fake().with(
                "api.razorpay.com/v1/payments/pay_1/refund",
                client::response().json(json!({
                    "id": "rfnd_1",
                    "entity": "refund",
                    "amount": 1250,
                    "currency": "INR",
                    "payment_id": "pay_1",
                    "status": "created",
                })),
            );
            let driver = driver();
            let mut whole = RefundRequest::new("order_1");
            whole.reference_id = Some("pay_1".to_owned());

            let whole = Driver::refund(&driver, &whole).await.unwrap();
            let mut partial =
                RefundRequest::new("order_1").with_amount(Money::from_minor(500, Currency::Inr));
            partial.reference_id = Some("pay_1".to_owned());
            let part = Driver::refund(&driver, &partial).await.unwrap();

            assert_eq!(whole.reference_id.as_deref(), Some("rfnd_1"));
            assert_eq!(whole.amount, Some(Money::from_minor(1_250, Currency::Inr)));
            assert_eq!(part.reference_id, whole.reference_id);
            let bodies: Vec<Value> = http
                .sent()
                .iter()
                .filter(|request| request.url().ends_with("/refund"))
                .map(|request| request.json::<Value>().unwrap())
                .collect();
            assert_eq!(
                bodies,
                [
                    json!({ "speed": "normal", "notes": { "order_id": "order_1" } }),
                    json!({ "speed": "normal", "notes": { "order_id": "order_1" }, "amount": 500 }),
                ]
            );
            assert_eq!(
                http.sent()[0].url(),
                "https://api.razorpay.com/v1/payments/pay_1/refund"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_refund_without_a_payment_reference_reads_the_link_for_its_payment() {
        with_env(vars(""), || async {
            let http = client::fake()
                .with(
                    "api.razorpay.com/v1/payment_links/plink_1",
                    client::response().json(link("paid")),
                )
                .with(
                    "api.razorpay.com/v1/payments/pay_1/refund",
                    client::response().json(json!({
                        "id": "rfnd_1", "amount": 1250, "currency": "INR", "status": "created",
                    })),
                );

            Driver::refund(&driver(), &RefundRequest::new("plink_1"))
                .await
                .unwrap();

            http.assert_sent(|request| request.url().ends_with("/v1/payments/pay_1/refund"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_payments_state_is_read_by_status_and_mapped() {
        with_env(vars(""), || async {
            for (id, answer, expected) in [
                ("plink_1", link("created"), PaymentStatus::Pending),
                ("plink_1", link("paid"), PaymentStatus::Paid),
                ("plink_1", link("cancelled"), PaymentStatus::Cancelled),
                ("plink_1", link("expired"), PaymentStatus::Cancelled),
                ("plink_1", link("something_new"), PaymentStatus::Unknown),
                ("order_1", order("created"), PaymentStatus::Pending),
                ("order_1", order("attempted"), PaymentStatus::Pending),
                ("order_1", order("paid"), PaymentStatus::Paid),
            ] {
                let pattern = if id.starts_with("plink_") {
                    "api.razorpay.com/v1/payment_links/*"
                } else {
                    "api.razorpay.com/v1/orders/*"
                };
                let _http = client::fake().with(pattern, client::response().json(answer));
                let read = Driver::status(&driver(), id).await.unwrap();

                assert_eq!(read.status, expected, "{id}: {read:?}");
                assert_eq!(read.amount, Some(Money::from_minor(1_250, Currency::Inr)));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_signed_webhook_reports_its_event_and_its_payment() {
        with_env(vars(""), || async {
            let driver = driver();
            let body = json!({
                "entity": "event",
                "id": "evt_1",
                "event": "payment.captured",
                "created_at": now_text().parse::<u64>().unwrap(),
                "payload": { "payment": { "entity": {
                    "id": "pay_1", "order_id": "order_1", "status": "captured",
                    "amount": 1250, "currency": "INR",
                } } }
            });
            let event = driver
                .verify_webhook(&webhook(&body, Some(signed(&body, "whsec-1"))))
                .await
                .unwrap();

            assert_eq!(event.event_id.as_deref(), Some("evt_1"));
            assert_eq!(event.event_type, "payment.captured");
            assert_eq!(event.transaction_id.as_deref(), Some("order_1"));
            assert_eq!(event.status, PaymentStatus::Paid);

            let raw = serde_json::to_vec(&body).unwrap();
            let callback = Callback::from_json(&body)
                .unwrap()
                .with_raw_body(raw)
                .with_headers([
                    ("X-Razorpay-Signature".to_owned(), signed(&body, "whsec-1")),
                    ("X-Razorpay-Event-Id".to_owned(), "evt_header".to_owned()),
                ]);
            let event = driver.verify_webhook(&callback).await.unwrap();

            assert_eq!(event.event_id.as_deref(), Some("evt_header"));

            let refund = json!({
                "event": "refund.processed",
                "created_at": now_text().parse::<u64>().unwrap(),
                "payload": { "refund": { "entity": {
                    "id": "rfnd_1", "payment_id": "pay_1", "status": "processed",
                } } }
            });
            let event = driver
                .verify_webhook(&webhook(&refund, Some(signed(&refund, "whsec-1"))))
                .await
                .unwrap();

            assert_eq!(event.status, PaymentStatus::Refunded);
            assert_eq!(event.transaction_id.as_deref(), Some("rfnd_1"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_webhook_that_isnt_signed_right_is_refused() {
        with_env(vars(""), || async {
            let driver = driver();
            let body = json!({
                "event": "payment.captured",
                "created_at": now_text().parse::<u64>().unwrap(),
                "payload": { "payment": { "entity": {
                    "id": "pay_1", "order_id": "order_1", "status": "captured",
                } } }
            });
            let mut tampered = body.clone();
            tampered["payload"]["payment"]["entity"]["status"] = json!("failed");
            let expired = json!({
                "event": "payment.captured",
                "created_at": 1_600_000_000,
                "payload": { "payment": { "entity": {
                    "id": "pay_1", "order_id": "order_1", "status": "captured",
                } } }
            });
            for (name, callback) in [
                (
                    "tampered body",
                    webhook(&tampered, Some(signed(&body, "whsec-1"))),
                ),
                ("wrong key", webhook(&body, Some(signed(&body, "other")))),
                ("missing signature", webhook(&body, None)),
                ("malformed signature", webhook(&body, Some("zz".to_owned()))),
                (
                    "expired",
                    webhook(&expired, Some(signed(&expired, "whsec-1"))),
                ),
            ] {
                let error = driver.verify_webhook(&callback).await.unwrap_err();

                assert_eq!(error.kind(), ErrorKind::WebhookInvalid, "{name}: {error}");
                assert_eq!(error.stage(), Stage::Webhook);
                assert_eq!(error.gateway(), Some("razorpay"));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn the_callback_names_the_payment_link_or_order() {
        with_env(vars(""), || async {
            let driver = driver();

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([(
                        "razorpay_payment_link_id",
                        "plink_1"
                    )]))
                    .unwrap(),
                "plink_1"
            );
            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([(
                        "razorpay_order_id",
                        "order_1"
                    )]))
                    .unwrap(),
                "order_1"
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
        for variable in [
            "MULTIPAY_RAZORPAY_KEY_ID",
            "MULTIPAY_RAZORPAY_KEY_SECRET",
            "MULTIPAY_RAZORPAY_CALLBACK_URL",
        ] {
            with_env(vars(variable), || async {
                let error = Razorpay::new(
                    laravel::config().section::<RazorpayConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{variable}");
                assert!(error.message().contains(variable), "{error}");
                assert_eq!(error.gateway(), Some("razorpay"));
            })
            .await;
        }
        let mut env = vars("");
        env.push((
            "MULTIPAY_RAZORPAY_MODE".to_owned(),
            "subscription".to_owned(),
        ));
        with_env(env, || async {
            let error = Razorpay::new(
                laravel::config().section::<RazorpayConfig>().clone(),
                &settings(),
            )
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Config);
            assert!(
                error.message().contains("MULTIPAY_RAZORPAY_MODE"),
                "{error}"
            );
        })
        .await;
        with_env(vars("MULTIPAY_RAZORPAY_WEBHOOK_SECRET"), || async {
            let error =
                Driver::verify_webhook(&driver(), &Callback::new().with_raw_body(b"{}".to_vec()))
                    .await
                    .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Config);
            assert!(
                error.message().contains("MULTIPAY_RAZORPAY_WEBHOOK_SECRET"),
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
                !printed.contains("rzp_secret-1") && !printed.contains("whsec-1"),
                "{printed}"
            );
        })
        .await;
    }
}
