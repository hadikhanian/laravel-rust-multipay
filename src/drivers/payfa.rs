//! The `payfa` gateway driver.
//!
//! It ports Shetabit Multipay's `Payfa` driver: a payment asked for in rials under the API key,
//! a payment page the gateway's `paymentId` finishes, and a server-side verify of that id.
//! The buyer comes back with the same `paymentId`.

use std::fmt;
use std::time::Duration;

use serde_json::{Value, json};

use crate::Settings;
use crate::config::PayfaConfig;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::secret::Secret;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// Where a payment is asked for, as the PHP config's `apiPurchaseUrl` names it.
const REQUEST: &str = "https://payment.payfa.com/v2/api/Transaction/Request";

/// The payment page, which the payment id finishes.
const PAY: &str = "https://payment.payfa.ir/v2/api/Transaction/Pay/";

/// Where a payment is confirmed, which the payment id finishes.
const VERIFY: &str = "https://payment.payfa.com/v2/api/Transaction/Verify/";

/// The Payfa payment gateway.
pub struct Payfa {
    config: PayfaConfig,
    timeout: Duration,
}

impl Payfa {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "payfa";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`] error when the API key or
    /// the callback address is unset, or when the address isn't an absolute `http://` or
    /// `https://` one.
    pub fn new(config: PayfaConfig, settings: &Settings) -> Result<Self> {
        if config
            .api_key
            .as_ref()
            .is_none_or(|key| key.expose().trim().is_empty())
        {
            return Err(Error::config(
                "`MULTIPAY_PAYFA_API_KEY` is unset, so the gateway has no key to take payments with",
            )
            .with_gateway(Self::NAME));
        }
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_PAYFA_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The API key every request is signed with.
    fn api_key(&self) -> &str {
        self.config.api_key.as_ref().map_or("", Secret::expose)
    }

    /// The payment the callback belongs to: the one the application saved, or the `paymentId`
    /// the gateway sent the buyer back with.
    fn payment_id(request: &VerifyRequest) -> Result<String> {
        let saved = request.transaction_id.trim();
        let sent = request
            .callback
            .get("paymentId")
            .map(str::trim)
            .filter(|id| !id.is_empty());

        if saved.is_empty() {
            return sent.map(str::to_owned).ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `paymentId`")
                    .with_gateway(Self::NAME)
                    .with_transaction_id(&request.transaction_id)
            });
        }
        if sent.is_some_and(|id| id != saved) {
            return Err(Error::validation(
                Stage::Callback,
                "the callback names another payment than the one being confirmed",
            )
            .with_gateway(Self::NAME)
            .with_transaction_id(saved));
        }
        Ok(saved.to_owned())
    }
}

impl Driver for Payfa {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("paymentId")
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `paymentId`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let rials = invoice.check()?.to_rial()?;
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_PAYFA_CALLBACK_URL",
            )?;
            // The gateway keeps the application's own id as the invoice's id.
            let invoice_id = invoice
                .transaction_id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let answer = self
                .json(
                    Stage::Purchase,
                    Stakes::MovesNothing,
                    REQUEST,
                    &json!({
                        "amount": rials.minor(),
                        "callbackUrl": callback,
                        "mobileNumber": text(invoice, &["mobile"]),
                        "invoiceId": invoice_id,
                        "cardNumber": text(invoice, &["cardNumber"]),
                    }),
                )
                .await?;
            let payment_id = support::text_of(&answer, &["paymentId"])
                .map(|id| id.trim().to_owned())
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Transient,
                        Stage::Purchase,
                        "the gateway's answer names no payment id",
                    )
                    .with_gateway(Self::NAME)
                })?;

            Ok(PurchaseResult {
                action: PaymentAction::Redirect(format!("{PAY}{payment_id}")),
                transaction_id: payment_id,
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let payment_id = Self::payment_id(request)?;
            let answer = self
                .empty(Stage::Verify, &format!("{VERIFY}{payment_id}"))
                .await
                .map_err(|error| error.with_transaction_id(&payment_id))?;

            let mut receipt = Receipt::new(&payment_id);
            receipt.reference_id = support::text_of(&answer, &["transactionId"])
                .map(|id| id.trim().to_owned())
                .filter(|id| !id.is_empty());
            // The verify answer repeats the amount in rials.
            receipt.amount = support::paid(
                Self::NAME,
                request,
                support::integer_of(&answer, &["amount"]),
            )?;
            receipt.card_pan_masked = support::text_of(&answer, &["cardNumber", "cardnumber"])
                .map(|pan| pan.trim().to_owned())
                .filter(|pan| !pan.is_empty());

            Ok(receipt)
        })
    }
}

impl Payfa {
    /// Send a JSON request under the API key and read the gateway's answer.
    async fn json(&self, stage: Stage, stakes: Stakes, url: &str, body: &Value) -> Result<Value> {
        let request = http::client()
            .post(url)
            .header("Accept", "application/json")
            .header("X-API-Key", self.api_key())
            .json(body)
            .timeout(self.timeout);

        support::json_request(Self::NAME, stage, stakes, request).await
    }

    /// Send an empty JSON POST under the API key, as the PHP driver sends its verify.
    async fn empty(&self, stage: Stage, url: &str) -> Result<Value> {
        let request = http::client()
            .post(url)
            .header("Accept", "application/json")
            .header("X-API-Key", self.api_key())
            .body(String::new(), "application/json")
            .timeout(self.timeout);

        support::json_request(Self::NAME, stage, Stakes::MovesMoney, request).await
    }
}

/// Text of an invoice detail, trimmed and never empty.
fn text<'a>(invoice: &'a Invoice, names: &[&str]) -> Option<&'a str> {
    support::detail(invoice, names)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

impl fmt::Debug for Payfa {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Payfa")
            .field("callback_url", &self.config.callback_url)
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
            ("MULTIPAY_PAYFA_API_KEY", "key-secret"),
            ("MULTIPAY_PAYFA_CALLBACK_URL", "https://shop.test/callback"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
    }

    async fn driver() -> Payfa {
        Payfa::new(
            laravel::config().section::<PayfaConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(10_000, Currency::Irt))
            .transaction_id("3f2b8c1e-0000-4000-8000-000000000001")
            .detail("mobile", "09120000000")
            .detail("cardNumber", "6037-99**-****-1234")
    }

    fn verify_request() -> VerifyRequest {
        VerifyRequest::new("pay-1", Callback::from_pairs([("paymentId", "pay-1")]))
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
    async fn a_purchase_asks_for_a_payment_in_rials() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "payment.payfa.com/v2/api/Transaction/Request",
                client::response().json(json!({ "paymentId": "pay-1" })),
            );
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "pay-1");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect(
                    "https://payment.payfa.ir/v2/api/Transaction/Pay/pay-1".to_owned()
                )
            );
            http.assert_sent(|request| {
                request.url() == "https://payment.payfa.com/v2/api/Transaction/Request"
                    && request.header("x-api-key") == Some("key-secret")
                    && request.header("content-type") == Some("application/json")
                    && request.json::<Value>().unwrap()
                        == json!({
                            "amount": 100_000,
                            "callbackUrl": "https://shop.test/callback",
                            "mobileNumber": "09120000000",
                            "invoiceId": "3f2b8c1e-0000-4000-8000-000000000001",
                            "cardNumber": "6037-99**-****-1234",
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_purchase_without_details_sends_an_invoice_id_of_its_own() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "payment.payfa.com/*",
                client::response().json(json!({ "paymentId": 7 })),
            );
            let purchase = Driver::purchase(
                &driver().await,
                &Invoice::new().amount(Money::from_minor(1_000, Currency::Irr)),
            )
            .await
            .unwrap();

            assert_eq!(purchase.transaction_id, "7");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect(
                    "https://payment.payfa.ir/v2/api/Transaction/Pay/7".to_owned()
                )
            );
            http.assert_sent(|request| {
                let body = request.json::<Value>().unwrap();
                body["amount"] == 1_000
                    && body["mobileNumber"].is_null()
                    && body["cardNumber"].is_null()
                    && body["invoiceId"]
                        .as_str()
                        .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_verified_payment_reports_its_reference_and_amount() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "payment.payfa.com/v2/api/Transaction/Verify/pay-1",
                client::response().json(
                    json!({ "transactionId": "txn-9", "amount": 100_000, "cardNumber": "6037-99**" }),
                ),
            );
            let receipt = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap();

            assert_eq!(receipt.transaction_id, "pay-1");
            assert_eq!(receipt.reference_id.as_deref(), Some("txn-9"));
            assert_eq!(receipt.card_pan_masked.as_deref(), Some("6037-99**"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(100_000, Currency::Irr))
            );
            http.assert_sent(|request| {
                request.url() == "https://payment.payfa.com/v2/api/Transaction/Verify/pay-1"
                    && request.header("x-api-key") == Some("key-secret")
                    && request.header("content-type") == Some("application/json")
                    && request.body().is_empty()
            });

            // The application lost the id: the callback's `paymentId` names the payment.
            let _http = client::fake().with(
                "payment.payfa.com/v2/api/Transaction/Verify/pay-2",
                client::response().json(json!({ "transactionId": "txn-10" })),
            );
            let receipt = Driver::verify(
                &driver().await,
                &VerifyRequest::new("", Callback::from_pairs([("paymentId", "pay-2")])),
            )
            .await
            .unwrap();
            assert_eq!(receipt.transaction_id, "pay-2");
        })
        .await;
    }

    #[tokio::test]
    async fn a_gateway_refusal_is_reported_with_its_status() {
        with_env(vars(), || async {
            for (answer, kind, stage) in [
                (
                    client::response()
                        .status(400)
                        .json(json!({ "title": "Amount is not valid" })),
                    ErrorKind::Refused,
                    Stage::Purchase,
                ),
                (
                    client::response()
                        .status(401)
                        .json(json!({ "title": "Unauthorized" })),
                    ErrorKind::AuthFailed,
                    Stage::Purchase,
                ),
                (
                    client::response()
                        .status(404)
                        .json(json!({ "message": "not found" })),
                    ErrorKind::Refused,
                    Stage::Verify,
                ),
                (
                    client::response().json(json!({ "title": "no payment here" })),
                    ErrorKind::Transient,
                    Stage::Purchase,
                ),
            ] {
                let _http = client::fake().with("payment.payfa.com/*", answer);
                let error = match stage {
                    Stage::Purchase => Driver::purchase(&driver().await, &invoice())
                        .await
                        .unwrap_err(),
                    _ => Driver::verify(&driver().await, &verify_request())
                        .await
                        .unwrap_err(),
                };
                assert_eq!(error.kind(), kind, "{error}");
                assert_eq!(error.stage(), stage);
                assert_eq!(error.gateway(), Some("payfa"));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_verify_answer_is_uncertain_and_a_lost_purchase_is_transient() {
        with_env(vars(), || async {
            for answer in outage() {
                let _http = client::fake().with("payment.payfa.com/*", answer);
                let error = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();
                assert!(error.is_uncertain(), "{error}");
                assert_eq!(error.transaction_id(), Some("pay-1"));
            }
            for answer in outage() {
                let _http = client::fake().with("payment.payfa.com/*", answer);
                let error = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Transient, "{error}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_paid_amount_that_differs_from_the_invoice_is_refused() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                "payment.payfa.com/v2/api/Transaction/Verify/*",
                client::response().json(json!({ "amount": 90_000 })),
            );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_names_the_payment_by_its_payment_id() {
        with_env(vars(), || async {
            let driver = driver().await;

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("paymentId", "pay-1")]))
                    .unwrap(),
                "pay-1"
            );
            let error = driver.extract_transaction_id(&Callback::new()).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);

            let unnamed = Driver::verify(
                &driver,
                &VerifyRequest::new("", Callback::from_pairs([("invoiceId", "x")])),
            )
            .await
            .unwrap_err();
            assert_eq!(unnamed.kind(), ErrorKind::Validation);
            assert_eq!(unnamed.stage(), Stage::Callback);

            let mismatch = Driver::verify(
                &driver,
                &VerifyRequest::new("pay-1", Callback::from_pairs([("paymentId", "pay-2")])),
            )
            .await
            .unwrap_err();
            assert_eq!(mismatch.kind(), ErrorKind::Validation);
            assert_eq!(mismatch.stage(), Stage::Callback);
            assert_eq!(mismatch.transaction_id(), Some("pay-1"));
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_setting_is_named() {
        for missing in ["MULTIPAY_PAYFA_API_KEY", "MULTIPAY_PAYFA_CALLBACK_URL"] {
            let vars: Vec<(String, String)> = vars()
                .into_iter()
                .filter(|(name, _)| name != missing)
                .collect();
            with_env(vars, || async {
                let error = Payfa::new(
                    laravel::config().section::<PayfaConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{missing}");
                assert!(error.message().contains(missing), "{error}");
                assert_eq!(error.gateway(), Some("payfa"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn debug_never_shows_the_api_key() {
        with_env(vars(), || async {
            assert!(!format!("{:?}", driver().await).contains("key-secret"));
        })
        .await;
    }
}
