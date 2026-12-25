//! The `stripe` gateway driver: Stripe's API at `https://api.stripe.com/v1`.
//!
//! It ports what Shetabit Multipay's `Stripe` driver does and adds refunds, a payment's status and
//! webhooks. A payment starts as a hosted Checkout Session (`cs_…`), or as a PaymentIntent
//! (`pi_…`) the application's own Stripe.js form confirms with the client secret when
//! `MULTIPAY_STRIPE_PAYMENT_INTENTS` is set or the invoice carries a `payment_intents` detail.
//! Both are read back by their id, so the id the purchase returned is what the callback carries
//! and what `verify`, `status` and `refund` use.
//!
//! The success and cancel addresses gain `session_id={CHECKOUT_SESSION_ID}`, which the gateway
//! fills in, so the callback carries the session's id as `session_id`; a PaymentIntent return
//! carries the intent's id as `payment_intent`.
//!
//! A webhook has to carry its body exactly as Stripe sent it (`callback.raw_body()`): the
//! signature is computed over the raw bytes, so a body that was parsed and written out again, or
//! an empty one, fails the check.

use std::fmt;
use std::time::{Duration, SystemTime};

use laravel::http::Method;
use laravel::http::client;
use serde_json::{Value, json};

use crate::Settings;
use crate::config::StripeConfig;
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

/// The gateway's API.
const API: &str = "https://api.stripe.com/v1";

/// The placeholder the gateway replaces with the Checkout Session's id in a return address.
const SESSION_PLACEHOLDER: &str = "{CHECKOUT_SESSION_ID}";

/// Stripe's payment gateway.
pub struct Stripe {
    config: StripeConfig,
    timeout: Duration,
}

impl Stripe {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "stripe";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`] error naming the variable
    /// when the secret key is unset, or when the callback or cancel address isn't an absolute
    /// `http://` or `https://` one.
    pub fn new(config: StripeConfig, settings: &Settings) -> Result<Self> {
        if config.secret_key.as_ref().is_none_or(Secret::is_empty) {
            return Err(Error::config(
                "`MULTIPAY_STRIPE_SECRET_KEY` is unset, so the gateway can't identify the account",
            )
            .with_gateway(Self::NAME));
        }
        for (address, variable) in [
            (
                config.callback_url.as_deref(),
                "MULTIPAY_STRIPE_CALLBACK_URL",
            ),
            (config.cancel_url.as_deref(), "MULTIPAY_STRIPE_CANCEL_URL"),
        ] {
            if address.is_some() {
                crate::config::checked_address(address, variable)
                    .map_err(|error| error.with_gateway(Self::NAME))?;
            }
        }

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The key every request is sent under.
    fn secret(&self) -> &str {
        self.config.secret_key.as_ref().map_or("", Secret::expose)
    }

    /// A request to the gateway under the secret key, which is the basic-auth user with an empty
    /// password.
    fn signed(&self, method: Method, path: &str) -> client::PendingRequest {
        http::client()
            .request(method, format!("{API}{path}"))
            .basic_auth(self.secret(), "")
            .timeout(self.timeout)
    }

    /// Whether a payment starts as a PaymentIntent instead of a Checkout Session.
    fn intents(&self, invoice: &Invoice) -> bool {
        self.config.payment_intents == Some(true)
            || support::detail(invoice, &["payment_intents"]).is_some_and(|value| {
                support::flag_of(&json!({ "flag": value }), &["flag"]) == Some(true)
            })
    }

    /// Read a payment back: a PaymentIntent by a `pi_` id, and a Checkout Session otherwise.
    async fn read(&self, stage: Stage, stakes: Stakes, id: &str) -> Result<Value> {
        let path = if id.starts_with("pi_") {
            format!("/payment_intents/{id}")
        } else {
            format!("/checkout/sessions/{id}")
        };

        support::json_request(Self::NAME, stage, stakes, self.signed(Method::GET, &path)).await
    }
}

/// Where a Stripe payment stands, by what the gateway says about it.
enum State {
    /// The money is in the account.
    Paid,
    /// The buyer gave up, or the gateway let the payment expire.
    Cancelled(String),
    /// The buyer hasn't paid, or the payment failed.
    Unpaid(String),
}

impl State {
    /// The payment's state in a Checkout Session's or a PaymentIntent's answer.
    fn of(id: &str, answer: &Value) -> Self {
        let word = |names: &[&str]| {
            support::text_of(answer, names).map_or_else(String::new, |word| word.into_owned())
        };

        if id.starts_with("pi_") {
            let status = word(&["status"]);

            return match status.as_str() {
                "succeeded" => Self::Paid,
                "canceled" => Self::Cancelled(status),
                _ => Self::Unpaid(status),
            };
        }

        match word(&["status"]).as_str() {
            "expired" | "canceled" => Self::Cancelled(word(&["status"])),
            _ if word(&["payment_status"]) == "paid" => Self::Paid,
            _ => Self::Unpaid(word(&["payment_status"])),
        }
    }

    /// The error for a payment that didn't end in money arriving.
    fn error(self, transaction_id: &str) -> Error {
        let (kind, what) = match &self {
            Self::Paid => (ErrorKind::Refused, String::from("the payment isn't paid")),
            Self::Cancelled(word) => (
                ErrorKind::UserCancelled,
                format!("the payment ended as `{word}`"),
            ),
            Self::Unpaid(word) => (
                ErrorKind::Refused,
                format!("the payment is `{word}`, not paid"),
            ),
        };

        Error::new(kind, Stage::Verify, what)
            .with_gateway(Stripe::NAME)
            .with_transaction_id(transaction_id)
    }
}

/// What a payment is for, as the invoice's description or name detail.
fn description(invoice: &Invoice) -> Option<String> {
    support::text(support::detail(invoice, &["description", "name"])?)
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// A return address with the session id the gateway fills in.
fn with_session(url: &str) -> String {
    format!(
        "{url}{}session_id={SESSION_PLACEHOLDER}",
        if url.contains('?') { "&" } else { "?" }
    )
}

/// The id in a gateway answer.
fn id_of(answer: &Value) -> Result<String> {
    support::text_of(answer, &["id"])
        .filter(|id| !id.is_empty())
        .map(|id| id.into_owned())
        .ok_or_else(|| unreadable("names no payment"))
}

/// The client secret in a PaymentIntent's answer.
fn client_secret_of(answer: &Value) -> Result<String> {
    support::text_of(answer, &["client_secret"])
        .filter(|secret| !secret.is_empty())
        .map(|secret| secret.into_owned())
        .ok_or_else(|| unreadable("names no client secret"))
}

/// The checkout page in a Checkout Session's answer.
fn page_of(answer: &Value) -> Result<String> {
    support::text_of(answer, &["url"])
        .filter(|url| !url.is_empty())
        .map(|url| url.into_owned())
        .ok_or_else(|| unreadable("names no checkout page"))
}

/// An error for an answer that doesn't name what the purchase needs.
fn unreadable(what: &str) -> Error {
    Error::new(
        ErrorKind::Transient,
        Stage::Purchase,
        format!("the gateway's answer {what}"),
    )
    .with_gateway(Stripe::NAME)
}

/// The amount in a refund's answer, in the currency the gateway names.
fn amount_in(answer: &Value) -> Option<Money> {
    let currency = support::currency_of(answer, &["currency"])?;

    support::integer_of(answer, &["amount"]).map(|minor| Money::from_minor(minor, currency))
}

/// The state an event type reports.
fn event_status(event_type: &str) -> PaymentStatus {
    match event_type {
        "checkout.session.completed"
        | "checkout.session.async_payment_succeeded"
        | "payment_intent.succeeded" => PaymentStatus::Paid,
        "charge.refunded" | "refund.created" => PaymentStatus::Refunded,
        "payment_intent.payment_failed" | "checkout.session.async_payment_failed" => {
            PaymentStatus::Failed
        }
        "checkout.session.expired" | "payment_intent.canceled" => PaymentStatus::Cancelled,
        _ => PaymentStatus::Unknown,
    }
}

impl fmt::Debug for Stripe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Stripe")
            .field("callback_url", &self.config.callback_url)
            .field("cancel_url", &self.config.cancel_url)
            .field("payment_intents", &self.config.payment_intents)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl Driver for Stripe {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("session_id")
            .or_else(|| callback.get("checkout_session"))
            .or_else(|| callback.get("payment_intent"))
            .or_else(|| callback.get("payment_intent_id"))
            .filter(|id| !id.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(
                    Stage::Callback,
                    "the callback names no `session_id` or `payment_intent`",
                )
                .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let total = support::iso(invoice.check()?)?;
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_STRIPE_CALLBACK_URL",
            )?;
            let currency = total.currency().code().to_ascii_lowercase();
            let intents = self.intents(invoice);
            let path = if intents {
                "/payment_intents"
            } else {
                "/checkout/sessions"
            };
            let body = if intents {
                json!({
                    "amount": total.minor(),
                    "currency": currency,
                    "confirm": true,
                    "automatic_payment_methods[enabled]": true,
                    "return_url": callback,
                })
            } else {
                let name = description(invoice).unwrap_or_else(|| "Order".to_owned());
                let cancel = self.config.cancel_url.as_deref().unwrap_or(callback);

                json!({
                    "mode": "payment",
                    "success_url": with_session(callback),
                    "cancel_url": with_session(cancel),
                    "line_items[0][quantity]": 1,
                    "line_items[0][price_data][currency]": currency,
                    "line_items[0][price_data][unit_amount]": total.minor(),
                    "line_items[0][price_data][product_data][name]": name,
                })
            };
            let answer = support::json_request(
                Self::NAME,
                Stage::Purchase,
                Stakes::MovesNothing,
                self.signed(Method::POST, path).form(&body),
            )
            .await?;

            let id = id_of(&answer)?;
            Ok(if intents {
                PurchaseResult {
                    transaction_id: id,
                    action: PaymentAction::ClientSecret(client_secret_of(&answer)?),
                }
            } else {
                PurchaseResult {
                    transaction_id: id,
                    action: PaymentAction::Redirect(page_of(&answer)?),
                }
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let id = &request.transaction_id;
            let answer = self
                .read(Stage::Verify, Stakes::MovesMoney, id)
                .await
                .map_err(|error| error.with_transaction_id(id))?;
            if let State::Paid = State::of(id, &answer) {
                let mut receipt = Receipt::new(id);
                // A Session's reference is the PaymentIntent it was paid by.
                receipt.reference_id = if id.starts_with("pi_") {
                    Some(id.clone())
                } else {
                    support::text_of(&answer, &["payment_intent"])
                        .filter(|intent| !intent.is_empty())
                        .map(|intent| intent.into_owned())
                };
                receipt.amount = support::paid_in(Self::NAME, request, paid_amount(id, &answer))?;

                return Ok(receipt);
            }

            Err(State::of(id, &answer).error(id))
        })
    }

    fn refund<'a>(&'a self, request: &'a RefundRequest) -> BoxFuture<'a, Result<RefundResult>> {
        Box::pin(async move {
            let id = &request.transaction_id;
            let mut fields = Vec::new();
            // A charge or a PaymentIntent named as the reference is refunded directly.
            match request
                .reference_id
                .as_deref()
                .filter(|reference| reference.starts_with("ch_") || reference.starts_with("pi_"))
            {
                Some(charge) if charge.starts_with("ch_") => {
                    fields.push(("charge", charge.to_owned()));
                }
                Some(intent) => fields.push(("payment_intent", intent.to_owned())),
                None => {
                    // A Session is refunded through the PaymentIntent it was paid by.
                    let intent = if id.starts_with("pi_") {
                        id.clone()
                    } else {
                        // A Session is refunded through the PaymentIntent it was paid by.
                        self.read(Stage::Refund, Stakes::MovesNothing, id)
                            .await
                            .and_then(|answer| {
                                support::text_of(&answer, &["payment_intent"])
                                    .filter(|intent| !intent.is_empty())
                                    .map(|intent| intent.into_owned())
                                    .ok_or_else(|| {
                                        Error::new(
                                            ErrorKind::Refused,
                                            Stage::Refund,
                                            "the payment names no PaymentIntent to refund",
                                        )
                                        .with_gateway(Self::NAME)
                                    })
                            })
                            .map_err(|error| error.with_transaction_id(id))?
                    };

                    fields.push(("payment_intent", intent));
                }
            }
            if let Some(amount) = request.amount {
                fields.push(("amount", amount.minor().to_string()));
            }
            let answer = support::json_request(
                Self::NAME,
                Stage::Refund,
                Stakes::MovesMoney,
                self.signed(Method::POST, "/refunds").form(&fields),
            )
            .await
            .map_err(|error| error.with_transaction_id(id))?;

            let mut result = RefundResult::new(id);
            result.reference_id = support::text_of(&answer, &["id"])
                .filter(|reference| !reference.is_empty())
                .map(|reference| reference.into_owned());
            result.amount = amount_in(&answer);

            Ok(result)
        })
    }

    fn status<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<StatusResult>> {
        Box::pin(async move {
            let answer = self
                .read(Stage::Status, Stakes::MovesNothing, transaction_id)
                .await
                .map_err(|error| error.with_transaction_id(transaction_id))?;
            let word =
                |names: &[&str]| support::text_of(&answer, names).map(|word| word.into_owned());
            let status = if !transaction_id.starts_with("pi_")
                && !word(&["status"])
                    .is_some_and(|status| matches!(status.as_str(), "expired" | "canceled"))
            {
                word(&["payment_status"])
            } else {
                word(&["status"])
            };

            Ok(StatusResult {
                transaction_id: transaction_id.to_owned(),
                status: match State::of(transaction_id, &answer) {
                    State::Paid => PaymentStatus::Paid,
                    State::Cancelled(_) => PaymentStatus::Cancelled,
                    State::Unpaid(_) => pending(&status),
                },
                provider_status: status,
                amount: paid_amount(transaction_id, &answer),
            })
        })
    }

    fn verify_webhook<'a>(&'a self, callback: &'a Callback) -> BoxFuture<'a, Result<WebhookEvent>> {
        Box::pin(async move {
            let invalid = |what: &str| support::webhook_invalid(Self::NAME, what);
            let body = callback.raw_body();
            if body.is_empty() {
                return Err(invalid("the webhook carries no body"));
            }
            let Some(secret) = self
                .config
                .webhook_secret
                .as_ref()
                .filter(|secret| !secret.is_empty())
            else {
                return Err(Error::config(
                    "`MULTIPAY_STRIPE_WEBHOOK_SECRET` is unset, so a webhook can't be checked",
                )
                .with_gateway(Self::NAME));
            };
            let signature = callback
                .header("stripe-signature")
                .ok_or_else(|| invalid("the webhook carries no `Stripe-Signature`"))?;
            let time = support::signed_at(signature)
                .ok_or_else(|| invalid("the signature names no signing time"))?;
            if !support::is_fresh(time, SystemTime::now()) {
                return Err(invalid("the signature was made too far from now"));
            }
            let mut signed = format!("{time}.").into_bytes();
            signed.extend_from_slice(body);
            let digest = crate::crypto::hmac_sha256(secret.expose().as_bytes(), &signed)
                .map_err(|_| invalid("the webhook secret can't sign"))?;
            if !support::signature_values(signature, "v1")
                .iter()
                .any(|expected| support::hex_matches(&digest, expected))
            {
                return Err(invalid("the signature doesn't match the body"));
            }
            let payload: Value =
                serde_json::from_slice(body).map_err(|_| invalid("the body isn't JSON"))?;
            let event_type = support::text_of(&payload, &["type"])
                .map(|event_type| event_type.into_owned())
                .unwrap_or_default();

            let object = &payload["data"]["object"];
            // Asynchronous Checkout Session payment methods can complete the session before
            // their payment settles, so the session's own payment status decides.
            let status = if event_type == "checkout.session.completed"
                && support::text_of(object, &["payment_status"]).as_deref() != Some("paid")
            {
                PaymentStatus::Pending
            } else {
                event_status(&event_type)
            };

            Ok(WebhookEvent {
                event_id: support::trimmed_of(&payload, &["id"]),
                transaction_id: support::text_of(object, &["id"])
                    .filter(|id| !id.is_empty())
                    .map(|id| id.into_owned()),
                status,
                event_type,
                payload,
            })
        })
    }
}

/// What the gateway says a payment took, in the currency it names.
fn paid_amount(id: &str, answer: &Value) -> Option<Money> {
    let currency = support::currency_of(answer, &["currency"])?;
    let minor = support::integer_of(
        answer,
        if id.starts_with("pi_") {
            &["amount"]
        } else {
            &["amount_total"]
        },
    )?;

    Some(Money::from_minor(minor, currency))
}

/// The status of a payment the gateway says is neither paid nor cancelled.
fn pending(word: &Option<String>) -> PaymentStatus {
    match word.as_deref() {
        Some(
            "open"
            | "unpaid"
            | "no_payment_required"
            | "requires_payment_method"
            | "requires_confirmation"
            | "requires_action"
            | "processing"
            | "requires_capture",
        ) => PaymentStatus::Pending,
        _ => PaymentStatus::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use base64::Engine as _;
    use laravel::http::client;

    use super::*;
    use crate::drivers::testing::{form, settings, with_env};
    use crate::money::Currency;

    fn vars(extra: &[(&str, &str)]) -> Vec<(String, String)> {
        [
            ("MULTIPAY_STRIPE_SECRET_KEY", "sk_test_1"),
            ("MULTIPAY_STRIPE_CALLBACK_URL", "https://shop.test/callback"),
        ]
        .into_iter()
        .chain(extra.iter().copied())
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
    }

    /// The driver built from the environment a test is running in.
    async fn driver() -> Stripe {
        Stripe::new(
            laravel::config().section::<StripeConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(1_250, Currency::Usd))
            .detail("description", "A book")
    }

    fn verify_request(id: &str) -> VerifyRequest {
        VerifyRequest::new(id, Callback::from_pairs([("session_id", id)])).with_invoice(invoice())
    }

    fn paid(id: &str) -> serde_json::Value {
        if id.starts_with("pi_") {
            json!({
                "id": id, "object": "payment_intent", "status": "succeeded",
                "amount": 1250, "currency": "usd", "client_secret": "pi_1_secret",
            })
        } else {
            json!({
                "id": id, "object": "checkout.session", "status": "complete",
                "payment_status": "paid", "amount_total": 1250, "currency": "usd",
                "payment_intent": "pi_1", "url": "https://checkout.stripe.com/c1",
            })
        }
    }

    /// The basic-auth header a key is sent under: the key as the user, an empty password.
    fn basic(key: &str) -> String {
        let credentials = base64::engine::general_purpose::STANDARD.encode(format!("{key}:"));

        format!("Basic {credentials}")
    }

    fn pairs(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[tokio::test]
    async fn a_checkout_session_is_asked_for_and_its_page_is_the_action() {
        with_env(vars(&[]), || async {
            let http = client::fake().with(
                "api.stripe.com/v1/checkout/sessions",
                client::response().json(paid("cs_1")),
            );
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "cs_1");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect("https://checkout.stripe.com/c1".to_owned())
            );
            http.assert_sent(|request| {
                request.url() == "https://api.stripe.com/v1/checkout/sessions"
                    && request.method().as_str() == "POST"
                    && request.header("authorization") == Some(basic("sk_test_1").as_str())
                    && form(request)
                        == pairs(&[
                            ("mode", "payment"),
                            (
                                "success_url",
                                "https://shop.test/callback?session_id={CHECKOUT_SESSION_ID}",
                            ),
                            (
                                "cancel_url",
                                "https://shop.test/callback?session_id={CHECKOUT_SESSION_ID}",
                            ),
                            ("line_items[0][quantity]", "1"),
                            ("line_items[0][price_data][currency]", "usd"),
                            ("line_items[0][price_data][unit_amount]", "1250"),
                            ("line_items[0][price_data][product_data][name]", "A book"),
                        ])
            });
        })
        .await;
    }

    #[tokio::test]
    async fn the_cancel_address_comes_from_the_settings_when_they_have_one() {
        let env = vars(&[("MULTIPAY_STRIPE_CANCEL_URL", "https://shop.test/cancel")]);
        with_env(env, || async {
            let http = client::fake().with(
                "api.stripe.com/v1/checkout/sessions",
                client::response().json(paid("cs_1")),
            );
            Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(
                form(&http.sent()[0])["cancel_url"],
                "https://shop.test/cancel?session_id={CHECKOUT_SESSION_ID}"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_payment_intent_is_asked_for_when_the_settings_or_the_invoice_ask() {
        let env = vars(&[("MULTIPAY_STRIPE_PAYMENT_INTENTS", "true")]);
        with_env(env, || async {
            let http = client::fake().with(
                "api.stripe.com/v1/payment_intents",
                client::response().json(paid("pi_1")),
            );
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "pi_1");
            assert_eq!(
                purchase.action,
                PaymentAction::ClientSecret("pi_1_secret".to_owned())
            );
            assert_eq!(
                http.sent()[0].url(),
                "https://api.stripe.com/v1/payment_intents"
            );
            assert_eq!(
                form(&http.sent()[0]),
                pairs(&[
                    ("amount", "1250"),
                    ("currency", "usd"),
                    ("confirm", "true"),
                    ("automatic_payment_methods[enabled]", "true"),
                    ("return_url", "https://shop.test/callback"),
                ])
            );
        })
        .await;
        with_env(vars(&[]), || async {
            let http = client::fake().with(
                "api.stripe.com/v1/payment_intents",
                client::response().json(paid("pi_2")),
            );
            let detailed = invoice().detail("payment_intents", true);
            let purchase = Driver::purchase(&driver().await, &detailed).await.unwrap();

            assert_eq!(purchase.transaction_id, "pi_2");
            assert!(http.sent()[0].url().ends_with("/payment_intents"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_paid_session_is_verified_by_its_payment_intent_and_its_amount() {
        with_env(vars(&[]), || async {
            let http = client::fake().with(
                "api.stripe.com/v1/checkout/sessions/cs_1",
                client::response().json(paid("cs_1")),
            );
            let receipt = Driver::verify(&driver().await, &verify_request("cs_1"))
                .await
                .unwrap();

            assert_eq!(receipt.transaction_id, "cs_1");
            assert_eq!(receipt.reference_id.as_deref(), Some("pi_1"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(1_250, Currency::Usd))
            );
            http.assert_sent(|request| {
                request.url() == "https://api.stripe.com/v1/checkout/sessions/cs_1"
                    && request.method().as_str() == "GET"
                    && request.header("authorization") == Some(basic("sk_test_1").as_str())
                    && request.body().is_empty()
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_succeeded_payment_intent_is_verified_by_its_own_amount() {
        with_env(vars(&[]), || async {
            let _http = client::fake().with(
                "api.stripe.com/v1/payment_intents/pi_1",
                client::response().json(paid("pi_1")),
            );
            let receipt = Driver::verify(&driver().await, &verify_request("pi_1"))
                .await
                .unwrap();

            assert_eq!(receipt.transaction_id, "pi_1");
            assert_eq!(receipt.reference_id.as_deref(), Some("pi_1"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(1_250, Currency::Usd))
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_payment_that_isnt_paid_is_refused_and_one_the_buyer_left_is_cancelled() {
        with_env(vars(&[]), || async {
            let driver = driver().await;
            for (id, answer, kind) in [
                (
                    "cs_1",
                    json!({ "id": "cs_1", "status": "complete", "payment_status": "unpaid" }),
                    ErrorKind::Refused,
                ),
                (
                    "cs_1",
                    json!({ "id": "cs_1", "status": "expired", "payment_status": "unpaid" }),
                    ErrorKind::UserCancelled,
                ),
                (
                    "pi_1",
                    json!({ "id": "pi_1", "status": "requires_payment_method" }),
                    ErrorKind::Refused,
                ),
                (
                    "pi_1",
                    json!({ "id": "pi_1", "status": "canceled" }),
                    ErrorKind::UserCancelled,
                ),
            ] {
                let _http =
                    client::fake().with("api.stripe.com/v1/*", client::response().json(answer));
                let error = Driver::verify(&driver, &verify_request(id))
                    .await
                    .unwrap_err();

                assert_eq!(error.kind(), kind, "{error}");
                assert_eq!(error.stage(), Stage::Verify);
                assert_eq!(error.gateway(), Some("stripe"));
                assert_eq!(error.transaction_id(), Some(id));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_refund_goes_to_the_payment_intent_or_the_charge() {
        with_env(vars(&[]), || async {
            let driver = driver().await;
            let refunded = |minor| {
                client::response().json(
                    json!({ "id": "re_1", "object": "refund", "amount": minor, "currency": "usd" }),
                )
            };
            // A Session is read for its PaymentIntent, and the whole payment is given back.
            let whole = client::fake()
                .with(
                    "api.stripe.com/v1/checkout/sessions/*",
                    client::response().json(paid("cs_1")),
                )
                .with("api.stripe.com/v1/refunds", refunded(1250));
            let result = Driver::refund(&driver, &RefundRequest::new("cs_1"))
                .await
                .unwrap();

            assert_eq!(result.transaction_id, "cs_1");
            assert_eq!(result.reference_id.as_deref(), Some("re_1"));
            assert_eq!(result.amount, Some(Money::from_minor(1_250, Currency::Usd)));
            whole.assert_sent(|request| {
                request.url() == "https://api.stripe.com/v1/refunds"
                    && request.method().as_str() == "POST"
                    && request.header("authorization") == Some(basic("sk_test_1").as_str())
                    && form(request) == pairs(&[("payment_intent", "pi_1")])
            });
            assert_eq!(whole.sent().len(), 2);
            drop(whole);
            // Part of a PaymentIntent is given back, by the intent's own id.
            let part = client::fake().with("api.stripe.com/v1/refunds", refunded(500));
            let result = Driver::refund(
                &driver,
                &RefundRequest::new("pi_1").with_amount(Money::from_minor(500, Currency::Usd)),
            )
            .await
            .unwrap();

            assert_eq!(result.amount, Some(Money::from_minor(500, Currency::Usd)));
            assert_eq!(
                form(&part.sent()[0]),
                pairs(&[("payment_intent", "pi_1"), ("amount", "500")])
            );
            // A charge or an intent named as the reference is refunded directly.
            let charge = client::fake().with("api.stripe.com/v1/refunds", refunded(1250));
            Driver::refund(
                &driver,
                &RefundRequest {
                    transaction_id: "order-1".to_owned(),
                    reference_id: Some("ch_1".to_owned()),
                    amount: None,
                },
            )
            .await
            .unwrap();
            assert_eq!(form(&charge.sent()[0]), pairs(&[("charge", "ch_1")]));
            assert_eq!(charge.sent().len(), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn a_status_reads_the_payment_back() {
        with_env(vars(&[]), || async {
            let driver = driver().await;
            for (id, answer, status, word) in [
                (
                    "cs_1",
                    json!({ "id": "cs_1", "status": "open", "payment_status": "unpaid" }),
                    PaymentStatus::Pending,
                    "unpaid",
                ),
                (
                    "cs_1",
                    json!({ "id": "cs_1", "status": "expired", "payment_status": "unpaid" }),
                    PaymentStatus::Cancelled,
                    "expired",
                ),
                ("cs_1", paid("cs_1"), PaymentStatus::Paid, "paid"),
                (
                    "pi_1",
                    json!({ "id": "pi_1", "status": "processing" }),
                    PaymentStatus::Pending,
                    "processing",
                ),
                ("pi_1", paid("pi_1"), PaymentStatus::Paid, "succeeded"),
                (
                    "pi_1",
                    json!({ "id": "pi_1", "status": "canceled" }),
                    PaymentStatus::Cancelled,
                    "canceled",
                ),
                (
                    "pi_1",
                    json!({ "id": "pi_1", "status": "something.new" }),
                    PaymentStatus::Unknown,
                    "something.new",
                ),
            ] {
                let _http =
                    client::fake().with("api.stripe.com/v1/*", client::response().json(answer));
                let read = Driver::status(&driver, id).await.unwrap();

                assert_eq!(read.transaction_id, id);
                assert_eq!(read.status, status, "{word}");
                assert_eq!(read.provider_status.as_deref(), Some(word));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_verify_or_refund_answer_is_uncertain_and_any_other_is_only_retryable() {
        with_env(vars(&[]), || async {
            let driver = driver().await;
            for lost in [
                client::FakeHandler::from(client::response().status(500)),
                client::failed_connection(),
            ] {
                let _http = client::fake().with("api.stripe.com/v1/*", lost);
                let error = Driver::verify(&driver, &verify_request("cs_1"))
                    .await
                    .unwrap_err();

                assert!(error.is_uncertain(), "{error}");
                assert_eq!(error.transaction_id(), Some("cs_1"));
                let _http =
                    client::fake().with("api.stripe.com/v1/*", client::response().status(500));
                let error = Driver::refund(&driver, &RefundRequest::new("pi_1"))
                    .await
                    .unwrap_err();

                assert!(error.is_uncertain(), "{error}");
                assert_eq!(error.transaction_id(), Some("pi_1"));
                assert_eq!(error.stage(), Stage::Refund);
            }
            // Nothing moves at purchase or status, so a lost answer is only retryable.
            let _http = client::fake().with("api.stripe.com/v1/*", client::response().status(503));
            let error = Driver::purchase(&driver, &invoice()).await.unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Transient, "{error}");
            let error = Driver::status(&driver, "cs_1").await.unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Transient, "{error}");
        })
        .await;
    }

    #[tokio::test]
    async fn an_amount_or_a_currency_that_differs_from_the_invoice_is_refused() {
        with_env(vars(&[]), || async {
            let driver = driver().await;
            for (amount, currency) in [(1_200, "usd"), (1_250, "eur")] {
                let mut answer = paid("cs_1");
                answer["amount_total"] = json!(amount);
                answer["currency"] = json!(currency);
                let _http = client::fake().with(
                    "api.stripe.com/v1/checkout/sessions/*",
                    client::response().json(answer),
                );
                let error = Driver::verify(&driver, &verify_request("cs_1"))
                    .await
                    .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::AmountMismatch, "{error}");
                assert_eq!(error.transaction_id(), Some("cs_1"));
            }
        })
        .await;
    }

    fn webhook(body: &str, signature: Option<String>) -> Callback {
        Callback::new()
            .with_headers(signature.map(|value| ("Stripe-Signature".to_owned(), value)))
            .with_raw_body(body.as_bytes().to_vec())
    }

    fn now() -> i64 {
        i64::try_from(
            SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .unwrap()
    }

    /// The `v1` signature of a body signed at `time` under `key`.
    fn signed(key: &str, time: i64, body: &str) -> String {
        hex::encode(
            crate::crypto::hmac_sha256(key.as_bytes(), format!("{time}.{body}").as_bytes())
                .unwrap(),
        )
    }

    fn signature(key: &str, time: i64, body: &str) -> String {
        format!("t={time},v1={}", signed(key, time, body))
    }

    #[tokio::test]
    async fn a_signed_webhook_reports_its_event_and_its_payment() {
        let vars = vars(&[("MULTIPAY_STRIPE_WEBHOOK_SECRET", "whsec_1")]);
        with_env(vars, || async {
            let driver = driver().await;
            let body = r#"{"id":"evt_1","type":"checkout.session.completed","data":{"object":{"id":"cs_1","payment_status":"paid"}}}"#;
            let event = Driver::verify_webhook(
                &driver,
                &webhook(body, Some(signature("whsec_1", now(), body))),
            )
            .await
            .unwrap();

            assert_eq!(event.event_id.as_deref(), Some("evt_1"));
            assert_eq!(event.event_type, "checkout.session.completed");
            assert_eq!(event.transaction_id.as_deref(), Some("cs_1"));
            assert_eq!(event.status, PaymentStatus::Paid);
            assert_eq!(event.payload["id"], "evt_1");

            for (event_type, status) in [
                ("payment_intent.succeeded", PaymentStatus::Paid),
                ("charge.refunded", PaymentStatus::Refunded),
                ("refund.created", PaymentStatus::Refunded),
                ("payment_intent.payment_failed", PaymentStatus::Failed),
                ("checkout.session.expired", PaymentStatus::Cancelled),
                ("payment_intent.canceled", PaymentStatus::Cancelled),
                ("customer.created", PaymentStatus::Unknown),
            ] {
                let body = format!(r#"{{"id":"evt_2","type":"{event_type}","data":{{"object":{{"id":"obj_1"}}}}}}"#);
                let event = Driver::verify_webhook(
                    &driver,
                    &webhook(&body, Some(signature("whsec_1", now(), &body))),
                )
                .await
                .unwrap();

                assert_eq!(event.event_type, event_type);
                assert_eq!(event.transaction_id.as_deref(), Some("obj_1"));
                assert_eq!(event.status, status, "{event_type}");
            }
            // The gateway signs with several secrets during a rotation: any one is enough.
            let rotated = format!(
                "t={},v1={},v1={}",
                now(),
                signed("whsec_old", now(), body),
                signed("whsec_1", now(), body)
            );
            let event = Driver::verify_webhook(&driver, &webhook(body, Some(rotated)))
                .await
                .unwrap();

            assert_eq!(event.status, PaymentStatus::Paid);
        })
        .await;
    }

    #[tokio::test]
    async fn a_webhook_that_isnt_signed_right_is_refused() {
        let vars = vars(&[("MULTIPAY_STRIPE_WEBHOOK_SECRET", "whsec_1")]);
        with_env(vars, || async {
            let driver = driver().await;
            let body = r#"{"id":"evt_1","type":"checkout.session.completed","data":{"object":{"id":"cs_1"}}}"#;
            let tampered = r#"{"id":"evt_1","type":"checkout.session.completed","data":{"object":{"id":"cs_2"}}}"#;

            for callback in [
                // The body changed after it was signed.
                webhook(tampered, Some(signature("whsec_1", now(), body))),
                // Signed with another key.
                webhook(body, Some(signature("whsec_2", now(), body))),
                // No header, or one without a signature or a time.
                webhook(body, None),
                webhook(body, Some(format!("t={}", now()))),
                webhook(body, Some(format!("v1={}", signed("whsec_1", now(), body)))),
                // Signed too long ago.
                webhook(body, Some(signature("whsec_1", now() - 3_600, body))),
                // Not JSON, though signed.
                webhook("not json", Some(signature("whsec_1", now(), "not json"))),
            ] {
                let error = Driver::verify_webhook(&driver, &callback)
                    .await
                    .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::WebhookInvalid, "{error}");
                assert_eq!(error.stage(), Stage::Webhook);
                assert_eq!(error.gateway(), Some("stripe"));
            }
            let empty = Callback::new()
                .with_headers([("Stripe-Signature".to_owned(), signature("whsec_1", now(), ""))]);
            let error = Driver::verify_webhook(&driver, &empty).await.unwrap_err();

            assert_eq!(error.kind(), ErrorKind::WebhookInvalid);
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_names_the_session_by_its_id() {
        with_env(vars(&[]), || async {
            let driver = driver().await;

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("session_id", "cs_1")]))
                    .unwrap(),
                "cs_1"
            );
            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("checkout_session", "cs_2")]))
                    .unwrap(),
                "cs_2"
            );
            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([(
                        "payment_intent",
                        "pi_3MtwBwLkdIwHu7ix28a3tqPa"
                    )]))
                    .unwrap(),
                "pi_3MtwBwLkdIwHu7ix28a3tqPa"
            );
            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("session_id", " ")]))
                    .unwrap_err()
                    .kind(),
                ErrorKind::Validation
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
        let env: Vec<(String, String)> = vars(&[])
            .into_iter()
            .filter(|(name, _)| name != "MULTIPAY_STRIPE_SECRET_KEY")
            .collect();
        with_env(env, || async {
            let error = Stripe::new(
                laravel::config().section::<StripeConfig>().clone(),
                &settings(),
            )
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Config);
            assert!(
                error.message().contains("MULTIPAY_STRIPE_SECRET_KEY"),
                "{error}"
            );
            assert_eq!(error.gateway(), Some("stripe"));
        })
        .await;
        let no_callback: Vec<(String, String)> = vars(&[])
            .into_iter()
            .filter(|(name, _)| name != "MULTIPAY_STRIPE_CALLBACK_URL")
            .collect();
        with_env(no_callback, || async {
            // The callback address is asked for when neither the settings nor the invoice has one.
            let driver = driver().await;
            let error = Driver::purchase(
                &driver,
                &Invoice::new().amount(Money::from_minor(1, Currency::Usd)),
            )
            .await
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Config);
            assert!(
                error.message().contains("MULTIPAY_STRIPE_CALLBACK_URL"),
                "{error}"
            );
            // A webhook without a secret can't be checked.
            let error = Driver::verify_webhook(&driver, &webhook("{}", None))
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Config);
            assert!(
                error.message().contains("MULTIPAY_STRIPE_WEBHOOK_SECRET"),
                "{error}"
            );
        })
        .await;
        for (variable, config) in [
            (
                "MULTIPAY_STRIPE_CANCEL_URL",
                StripeConfig {
                    cancel_url: Some("javascript:alert(1)".to_owned()),
                    ..unset()
                },
            ),
            (
                "MULTIPAY_STRIPE_CALLBACK_URL",
                StripeConfig {
                    callback_url: Some("shop.test/callback".to_owned()),
                    ..unset()
                },
            ),
        ] {
            with_env(vars(&[]), || async {
                let config = StripeConfig {
                    secret_key: Some(Secret::from("sk_test_1")),
                    ..config
                };
                let error = Stripe::new(config, &settings()).unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config);
                assert!(error.message().contains(variable), "{error}");
            })
            .await;
        }
    }

    /// Settings with nothing set, as `StripeConfig` can't be built field by field in a test
    /// without them all.
    fn unset() -> StripeConfig {
        StripeConfig {
            secret_key: None,
            callback_url: None,
            cancel_url: None,
            webhook_secret: None,
            payment_intents: None,
        }
    }

    #[tokio::test]
    async fn an_invoice_in_rials_is_refused_before_any_request() {
        with_env(vars(&[]), || async {
            let error = Driver::purchase(
                &driver().await,
                &Invoice::new().amount(Money::from_minor(1_250, Currency::Irr)),
            )
            .await
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Purchase);
        })
        .await;
    }

    #[tokio::test]
    async fn debug_never_shows_a_credential() {
        let vars = vars(&[("MULTIPAY_STRIPE_WEBHOOK_SECRET", "whsec_1")]);
        with_env(vars, || async {
            let shown = format!("{:?}", driver().await);

            assert!(shown.contains("callback_url"));
            assert!(!shown.contains("sk_test_1"));
            assert!(!shown.contains("whsec_1"));
        })
        .await;
    }
}
