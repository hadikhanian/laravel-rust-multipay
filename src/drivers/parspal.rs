//! The `parspal` gateway driver: Parspal's payment API.
//!
//! It ports what Shetabit Multipay's `Parspal` driver does: a payment asked for in rials as a
//! JSON POST under the `ApiKey` header, a payment link the gateway hands back, and a JSON verify
//! keyed by the `receipt_number` the callback carries once its `status` says the buyer paid.
//!
//! A payment's id is the gateway's `payment_id`; the callback identifies the payment by the
//! `order_id` the purchase asked for.

use std::fmt;
use std::time::Duration;

use serde_json::{Value, json};

use crate::Settings;
use crate::config::ParspalConfig;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::secret::Secret;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// The gateway's endpoints, as the PHP config names them.
const API: &str = "https://api.parspal.com/v1/payment";
const SANDBOX_API: &str = "https://sandbox.api.parspal.com/v1/payment";

/// The status a purchase is accepted with, and a verify succeeds with.
const PURCHASED: &str = "ACCEPTED";
const VERIFIED: &str = "SUCCESSFUL";
/// The status the callback carries for a paid payment.
const PAID: i64 = 100;
/// The statuses the callback carries when the buyer gave up.
const CANCELLED: [i64; 2] = [99, 77];

/// Parspal's payment gateway.
pub struct Parspal {
    config: ParspalConfig,
    timeout: Duration,
}

impl Parspal {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "parspal";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails when the API key or the callback address is missing, naming the variable that
    /// should hold it.
    pub fn new(config: ParspalConfig, settings: &Settings) -> Result<Self> {
        if config
            .merchant_id
            .as_ref()
            .is_none_or(|key| key.expose().is_empty())
        {
            return Err(Error::config(
                "`MULTIPAY_PARSPAL_MERCHANT_ID` is unset, so the gateway can't sign in",
            )
            .with_gateway(Self::NAME));
        }
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_PARSPAL_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The API key every request is signed with.
    fn key(&self) -> &str {
        self.config.merchant_id.as_ref().map_or("", Secret::expose)
    }

    /// The live or sandbox address of a `request` or `verify` call.
    fn url(&self, call: &str) -> String {
        let base = if self.config.sandbox == Some(true) {
            SANDBOX_API
        } else {
            API
        };
        format!("{base}/{call}")
    }

    /// Send a JSON request under the API key and read the gateway's answer.
    async fn json(&self, stage: Stage, stakes: Stakes, url: &str, body: &Value) -> Result<Value> {
        let request = http::client()
            .post(url)
            .header("ApiKey", self.key())
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .json(body)
            .timeout(self.timeout);

        support::json_request(Self::NAME, stage, stakes, request).await
    }
}

impl Driver for Parspal {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("order_id")
            .filter(|id| !id.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `order_id`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let rial = invoice.check()?.to_rial()?;
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_PARSPAL_CALLBACK_URL",
            )?;
            let order_id = invoice
                .transaction_id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let answer = self
                .json(
                    Stage::Purchase,
                    Stakes::MovesNothing,
                    &self.url("request"),
                    &json!({
                        "amount": rial.minor(),
                        "return_url": callback,
                        "order_id": order_id,
                        "description": text(invoice, &["description"]),
                        "payer": {
                            "name": text(invoice, &["name"]),
                            "mobile": text(invoice, &["mobile"]),
                            "email": text(invoice, &["email"]),
                        },
                    }),
                )
                .await?;
            if support::text_of(&answer, &["status"]).as_deref() != Some(PURCHASED) {
                return Err(refusal(
                    Stage::Purchase,
                    &answer,
                    "the gateway didn't accept the payment",
                ));
            }
            let payment_id = text_of(&answer, &["payment_id"]).ok_or_else(|| {
                Error::new(
                    ErrorKind::Transient,
                    Stage::Purchase,
                    "the gateway's answer names no `payment_id`",
                )
                .with_gateway(Self::NAME)
            })?;
            let link = text_of(&answer, &["link"]).ok_or_else(|| {
                Error::new(
                    ErrorKind::Transient,
                    Stage::Purchase,
                    "the gateway's answer names no payment `link`",
                )
                .with_gateway(Self::NAME)
            })?;

            Ok(PurchaseResult {
                transaction_id: payment_id,
                action: PaymentAction::Redirect(link),
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let status = callback_status(&request.callback)?;
            if CANCELLED.contains(&status) {
                return Err(Error::new(
                    ErrorKind::UserCancelled,
                    Stage::Callback,
                    "the buyer left the gateway without paying",
                )
                .with_gateway(Self::NAME)
                .with_provider_code(status.to_string())
                .with_transaction_id(&request.transaction_id));
            }
            if status != PAID {
                return Err(refused(
                    Stage::Callback,
                    status.to_string(),
                    "the gateway didn't confirm the payment",
                )
                .with_transaction_id(&request.transaction_id));
            }
            let receipt_number = request
                .callback
                .get("receipt_number")
                .filter(|number| !number.trim().is_empty())
                .ok_or_else(|| {
                    Error::validation(Stage::Callback, "the callback names no `receipt_number`")
                        .with_gateway(Self::NAME)
                        .with_transaction_id(&request.transaction_id)
                })?;
            let Some(expected) = request.expected_amount()? else {
                return Err(Error::validation(
                    Stage::Verify,
                    "a verify needs the invoice's amount, and this payment has none",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(&request.transaction_id));
            };
            let answer = self
                .json(
                    Stage::Verify,
                    Stakes::MovesMoney,
                    &self.url("verify"),
                    &json!({
                        "amount": expected.to_rial()?.minor(),
                        "receipt_number": receipt_number,
                    }),
                )
                .await
                .map_err(|error| error.with_transaction_id(&request.transaction_id))?;
            if support::text_of(&answer, &["status"]).as_deref() != Some(VERIFIED) {
                return Err(refusal(
                    Stage::Verify,
                    &answer,
                    "the gateway didn't confirm the payment",
                )
                .with_transaction_id(&request.transaction_id));
            }

            let mut receipt = Receipt::new(&request.transaction_id);
            receipt.reference_id = Some(receipt_number.to_owned());
            // The verify answer reports what was paid, in rials.
            receipt.amount = support::paid(
                Self::NAME,
                request,
                support::integer_of(&answer, &["paid_amount"]),
            )?;
            if let Some(id) = text_of(&answer, &["id"]) {
                receipt.details.insert("id".to_owned(), Value::String(id));
            }
            if let Some(paid) = support::field(&answer, &["paid_amount"]) {
                receipt
                    .details
                    .insert("paid_amount".to_owned(), paid.clone());
            }
            if let Some(message) = text_of(&answer, &["message"]) {
                receipt
                    .details
                    .insert("message".to_owned(), Value::String(message));
            }

            Ok(receipt)
        })
    }
}

/// Text of an invoice detail, or null as the PHP driver sends it.
fn text(invoice: &Invoice, names: &[&str]) -> Option<String> {
    support::detail(invoice, names)
        .and_then(support::text)
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// The `error_code` an answer carries, as its provider code.
fn error_code(answer: &Value) -> String {
    support::text_of(answer, &["error_code"])
        .map_or_else(|| "none".to_owned(), |code| code.trim().to_owned())
}

/// Text of a field of a JSON answer, trimmed and non-empty.
fn text_of(answer: &Value, names: &[&str]) -> Option<String> {
    support::text_of(answer, names)
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// The status the callback reports, as a number.
fn callback_status(callback: &Callback) -> Result<i64> {
    let raw = callback.get("status").ok_or_else(|| {
        Error::validation(Stage::Callback, "the callback names no `status`")
            .with_gateway(Parspal::NAME)
    })?;
    raw.trim().parse().map_err(|_| {
        Error::validation(
            Stage::Callback,
            format!("the callback's `status` isn't a number: {raw}"),
        )
        .with_gateway(Parspal::NAME)
    })
}

/// A refusal of a gateway answer, carrying its `message` and `error_code`.
fn refusal(stage: Stage, answer: &Value, fallback: &str) -> Error {
    let message = text_of(answer, &["message"])
        .map(|message| http::summarize(&message))
        .unwrap_or_else(|| fallback.to_owned());
    refused(stage, error_code(answer), &message)
}

/// A gateway refusal carrying the status or error code it was refused with.
fn refused(stage: Stage, code: String, message: &str) -> Error {
    Error::new(ErrorKind::Refused, stage, message)
        .with_gateway(Parspal::NAME)
        .with_provider_code(code)
}

impl fmt::Debug for Parspal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Parspal")
            .field("callback_url", &self.config.callback_url)
            .field("sandbox", &self.config.sandbox)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use laravel::http::client;

    use super::*;
    use crate::drivers::testing::{settings, with_env};
    use crate::money::{Currency, Money};

    fn vars() -> Vec<(String, String)> {
        [
            ("MULTIPAY_PARSPAL_MERCHANT_ID", "key-1"),
            (
                "MULTIPAY_PARSPAL_CALLBACK_URL",
                "https://shop.test/callback",
            ),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
    }

    async fn driver() -> Parspal {
        Parspal::new(
            laravel::config().section::<ParspalConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(1_000, Currency::Irt))
            .transaction_id("order-1")
            .detail("name", "Buyer")
            .detail("description", "An order")
    }

    fn verify_request() -> VerifyRequest {
        VerifyRequest::new(
            "pay-1",
            Callback::from_pairs([
                ("status", "100"),
                ("receipt_number", "rcpt-1"),
                ("order_id", "order-1"),
            ]),
        )
        .with_invoice(invoice())
    }

    fn outage() -> Vec<client::FakeHandler> {
        [
            client::FakeHandler::from(client::response().status(500)),
            client::failed_connection(),
        ]
        .into()
    }

    #[tokio::test]
    async fn a_purchase_asks_for_a_payment_in_rials_and_redirects_to_its_link() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "https://api.parspal.com/v1/payment/request",
                client::response().json(
                    json!({ "status": "ACCEPTED", "payment_id": "pay-1", "link": "https://pay.parspal.com/x" }),
                ),
            );
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "pay-1");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect("https://pay.parspal.com/x".to_owned())
            );
            http.assert_sent(|request| {
                request.url() == "https://api.parspal.com/v1/payment/request"
                    && request.header("apikey") == Some("key-1")
                    && request.header("content-type") == Some("application/json")
                    && request.json::<Value>().unwrap()
                        == json!({
                            "amount": 10_000,
                            "return_url": "https://shop.test/callback",
                            "order_id": "order-1",
                            "description": "An order",
                            "payer": { "name": "Buyer", "mobile": null, "email": null },
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn the_sandbox_endpoints_are_used_when_configured() {
        let mut vars = vars();
        vars.push(("MULTIPAY_PARSPAL_SANDBOX".to_owned(), "true".to_owned()));
        with_env(vars, || async {
            let _http = client::fake().with(
                "https://sandbox.api.parspal.com/v1/payment/request",
                client::response().json(
                    json!({ "status": "ACCEPTED", "payment_id": "pay-1", "link": "https://sb.parspal.com/x" }),
                ),
            );
            Driver::purchase(&driver().await, &invoice()).await.unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn a_verified_payment_reports_its_receipt_and_amount() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "https://api.parspal.com/v1/payment/verify",
                client::response().json(
                    json!({ "status": "SUCCESSFUL", "id": "r-9", "paid_amount": 10000, "message": "ok" }),
                ),
            );
            let receipt = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap();

            assert_eq!(receipt.transaction_id, "pay-1");
            assert_eq!(receipt.reference_id.as_deref(), Some("rcpt-1"));
            // The gateway is asked and answers in rials, so the receipt is in rials too.
            assert_eq!(receipt.amount, Some(Money::from_minor(10_000, Currency::Irr)));
            assert_eq!(receipt.get_detail("id"), Some(&json!("r-9")));
            assert_eq!(receipt.get_detail("paid_amount"), Some(&json!(10_000)));
            assert_eq!(receipt.get_detail("message"), Some(&json!("ok")));
            http.assert_sent(|request| {
                request.url() == "https://api.parspal.com/v1/payment/verify"
                    && request.header("apikey") == Some("key-1")
                    && request.json::<Value>().unwrap()
                        == json!({ "amount": 10_000, "receipt_number": "rcpt-1" })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_refusal_is_reported_with_the_gateway_code() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                "https://api.parspal.com/*",
                client::response()
                    .json(json!({ "status": "ERROR", "error_code": 422, "message": "bad" })),
            );
            let purchase = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(purchase.kind(), ErrorKind::Refused);
            assert_eq!(purchase.provider_code(), Some("422"));
            assert_eq!(purchase.stage(), Stage::Purchase);
            assert_eq!(purchase.message(), "bad");

            let _http = client::fake().with(
                "https://api.parspal.com/*",
                client::response().json(json!({ "status": "FAILED", "message": "bad" })),
            );
            let verify = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(verify.kind(), ErrorKind::Refused);
            assert_eq!(verify.message(), "bad");
            assert_eq!(verify.transaction_id(), Some("pay-1"));

            let _http =
                client::fake().with("https://api.parspal.com/*", client::response().status(401));
            let verify = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(verify.kind(), ErrorKind::AuthFailed);
        })
        .await;
    }

    #[tokio::test]
    async fn a_buyer_who_walked_away_is_reported_as_cancelled() {
        with_env(vars(), || async {
            for code in ["99", "77"] {
                let error = Driver::verify(
                    &driver().await,
                    &VerifyRequest::new(
                        "pay-1",
                        Callback::from_pairs([("status", code), ("order_id", "order-1")]),
                    ),
                )
                .await
                .unwrap_err();
                assert!(error.is_user_cancelled(), "{code}");
                assert_eq!(error.provider_code(), Some(code));
                assert_eq!(error.transaction_id(), Some("pay-1"));
            }
            let failed = Driver::verify(
                &driver().await,
                &VerifyRequest::new(
                    "pay-1",
                    Callback::from_pairs([("status", "88"), ("order_id", "order-1")]),
                ),
            )
            .await
            .unwrap_err();
            assert_eq!(failed.kind(), ErrorKind::Refused);
            assert_eq!(failed.provider_code(), Some("88"));

            let unnamed = Driver::verify(
                &driver().await,
                &VerifyRequest::new("pay-1", Callback::new()).with_invoice(invoice()),
            )
            .await
            .unwrap_err();
            assert_eq!(unnamed.kind(), ErrorKind::Validation);
            assert_eq!(unnamed.stage(), Stage::Callback);
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_verify_answer_is_uncertain_and_a_lost_purchase_is_transient() {
        with_env(vars(), || async {
            for answer in outage() {
                let _http = client::fake().with("https://api.parspal.com/*", answer);
                let error = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();
                assert!(error.is_uncertain(), "{error}");
            }
            for answer in outage() {
                let _http = client::fake().with("https://api.parspal.com/*", answer);
                let error = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Transient, "{error}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_names_the_payment_by_its_order_id() {
        with_env(vars(), || async {
            let driver = driver().await;
            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("order_id", "order-1")]))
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
    async fn a_paid_amount_that_differs_from_the_invoice_is_refused() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                "https://api.parspal.com/v1/payment/verify",
                client::response().json(json!({ "status": "SUCCESSFUL", "paid_amount": 9000 })),
            );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_setting_is_named() {
        for missing in [
            "MULTIPAY_PARSPAL_MERCHANT_ID",
            "MULTIPAY_PARSPAL_CALLBACK_URL",
        ] {
            let vars: Vec<(String, String)> = vars()
                .into_iter()
                .filter(|(name, _)| name != missing)
                .collect();
            with_env(vars, || async {
                let error = Parspal::new(
                    laravel::config().section::<ParspalConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{missing}");
                assert!(error.message().contains(missing), "{error}");
                assert_eq!(error.gateway(), Some("parspal"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn debug_never_shows_the_api_key() {
        with_env(vars(), || async {
            let debug = format!("{:?}", driver().await);
            assert!(debug.contains("Parspal"));
            assert!(!debug.contains("key-1"));
        })
        .await;
    }
}
