//! The `atipay` gateway driver: Atipay's mobile payment gateway.
//!
//! It ports what Shetabit Multipay's `Atipay` driver does: a payment is asked for in rials under
//! the API key at `get-token`, which answers a token the browser posts to `redirect-to-gateway`,
//! and `verify-payment` confirms the payment by the reference the gateway sends the buyer back
//! with, repeating the amount that was paid.
//!
//! A payment's id is the application's own invoice number, as the PHP driver keeps it; the
//! callback repeats it as `reservationNumber` and names the gateway's reference as
//! `referenceNumber`.

use std::fmt;
use std::time::Duration;

use serde_json::{Value, json};

use crate::Settings;
use crate::config::AtipayConfig;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::secret::Secret;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// Where a token is asked for, as the PHP config's `atipayTokenUrl` names it.
const TOKEN_URL: &str = "https://mipg.atipay.net/v1/get-token";

/// Where the token is posted to, as the PHP config's `atipayRedirectGatewayUrl` names it.
const REDIRECT_URL: &str = "https://mipg.atipay.net/v1/redirect-to-gateway";

/// Where a payment is confirmed, as the PHP config's `atipayVerifyUrl` names it.
const VERIFY_URL: &str = "https://mipg.atipay.net/v1/verify-payment";

/// The callback's word for a payment the buyer saw through.
const PAID: &str = "OK";

/// The callback's word for a payment the buyer backed out of.
const CANCELLED: &str = "CanceledByUser";

/// The Atipay payment gateway.
pub struct Atipay {
    config: AtipayConfig,
    timeout: Duration,
}

impl Atipay {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "atipay";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails when the API key or the callback address is missing, naming the variable that should
    /// hold it.
    pub fn new(config: AtipayConfig, settings: &Settings) -> Result<Self> {
        if config.api_key.as_ref().is_none_or(Secret::is_empty) {
            return Err(Error::config(
                "`MULTIPAY_ATIPAY_API_KEY` is unset, so the gateway can't be called",
            )
            .with_gateway(Self::NAME));
        }
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_ATIPAY_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// Send a JSON request and read the gateway's answer.
    async fn json(&self, stage: Stage, stakes: Stakes, url: &str, body: &Value) -> Result<Value> {
        let request = http::client()
            .post(url)
            .header("Content-Type", "application/json")
            .json(body)
            .timeout(self.timeout);

        support::json_request(Self::NAME, stage, stakes, request).await
    }
}

impl Driver for Atipay {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("referenceNumber")
            .map(str::trim)
            .filter(|reference| !reference.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `referenceNumber`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            // The gateway counts in rials, whatever the invoice does.
            let rials = invoice.check()?.to_rial()?.minor();
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_ATIPAY_CALLBACK_URL",
            )?;
            let reference = invoice
                .transaction_id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let answer = self
                .json(
                    Stage::Purchase,
                    Stakes::MovesNothing,
                    TOKEN_URL,
                    &json!({
                        "apiKey": self.api_key(),
                        "redirectUrl": callback,
                        "invoiceNumber": reference,
                        "amount": rials,
                        "cellNumber": support::detail(invoice, &["mobile"])
                            .and_then(support::text)
                            .map(|mobile| mobile.trim().to_owned())
                            .filter(|mobile| !mobile.is_empty())
                            .map_or(Value::Null, Value::String),
                    }),
                )
                .await?;
            let status = support::integer_of(&answer, &["status"]);
            let success = support::flag_of(&answer, &["success"]);
            let issued = match status {
                Some(status) => status == 1,
                None => success == Some(true),
            };
            if !issued {
                let mut refusal = Error::new(
                    ErrorKind::Refused,
                    Stage::Purchase,
                    format!(
                        "the gateway refused the token: {}",
                        support::text_of(&answer, &["errorDescription", "faMessage"])
                            .map(|message| message.trim().to_owned())
                            .filter(|message| !message.is_empty())
                            .unwrap_or_else(|| "no token was issued".to_owned())
                    ),
                )
                .with_gateway(Self::NAME);
                if let Some(code) = status.map(|status| status.to_string()).or_else(|| {
                    support::text_of(&answer, &["errorCode"]).map(|code| code.into_owned())
                }) {
                    refusal = refusal.with_provider_code(code);
                }

                return Err(refusal);
            }
            let token = support::text_of(&answer, &["token"])
                .map(|token| token.trim().to_owned())
                .filter(|token| !token.is_empty())
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Transient,
                        Stage::Purchase,
                        "the gateway's answer names no token",
                    )
                    .with_gateway(Self::NAME)
                })?;

            Ok(PurchaseResult {
                transaction_id: reference,
                action: PaymentAction::PostForm {
                    url: REDIRECT_URL.to_owned(),
                    fields: vec![("token".to_owned(), token)],
                    cancel_url: None,
                },
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let transaction = |error: Error| error.with_transaction_id(&request.transaction_id);
            let callback = |message: &str| -> Error {
                Error::validation(Stage::Callback, message)
                    .with_gateway(Self::NAME)
                    .with_transaction_id(&request.transaction_id)
            };

            // The gateway's word for how the buyer left the gateway comes first.
            let state = request
                .callback
                .get("state")
                .map(str::trim)
                .filter(|state| !state.is_empty())
                .ok_or_else(|| callback("the callback names no `state`"))?;
            if state != PAID {
                return Err(if state == CANCELLED {
                    cancelled(&request.transaction_id)
                } else {
                    Error::new(
                        ErrorKind::Refused,
                        Stage::Verify,
                        format!("the gateway says the payment {}", state_text(state)),
                    )
                    .with_gateway(Self::NAME)
                    .with_provider_code(state)
                    .with_transaction_id(&request.transaction_id)
                });
            }
            let stored = request.transaction_id.trim();
            if let Some(reservation) = request
                .callback
                .get("reservationNumber")
                .map(str::trim)
                .filter(|reservation| !reservation.is_empty())
                && !stored.is_empty()
                && reservation != stored
            {
                return Err(callback(
                    "the callback names another payment than the one being confirmed",
                ));
            }
            let reference = self
                .extract_transaction_id(&request.callback)
                .map_err(transaction)?;
            let answer = self
                .json(
                    Stage::Verify,
                    Stakes::MovesMoney,
                    VERIFY_URL,
                    &json!({
                        "apiKey": self.api_key(),
                        "referenceNumber": reference,
                    }),
                )
                .await
                .map_err(transaction)?;
            // The verify answer repeats the amount in rials; an answer without one confirms
            // nothing.
            let paid = support::integer_of(&answer, &["amount"])
                .filter(|amount| *amount > 0)
                .ok_or_else(|| {
                    transaction(
                        Error::new(
                            ErrorKind::Refused,
                            Stage::Verify,
                            "the gateway didn't confirm the payment amount",
                        )
                        .with_gateway(Self::NAME),
                    )
                })?;

            let mut receipt = Receipt::new(&request.transaction_id);
            receipt.reference_id = Some(reference);
            receipt.amount = support::paid(Self::NAME, request, Some(paid)).map_err(transaction)?;
            let pan = request
                .callback
                .get("maskedPan")
                .map(str::trim)
                .filter(|pan| !pan.is_empty())
                .map(str::to_owned);
            receipt.card_pan_masked = pan.clone();
            if let Some(pan) = pan {
                receipt.details.insert("pan".to_owned(), Value::String(pan));
            }
            for (name, from) in [("referenceNo", "referenceNumber"), ("rrn", "rrn")] {
                if let Some(value) = request.callback.get(from).filter(|value| !value.is_empty()) {
                    receipt
                        .details
                        .insert(name.to_owned(), Value::String(value.to_owned()));
                }
            }

            Ok(receipt)
        })
    }
}

impl Atipay {
    /// The API key every request carries.
    fn api_key(&self) -> &str {
        self.config.api_key.as_ref().map_or("", Secret::expose)
    }
}

/// What the gateway's state says, as an error message words it.
fn state_text(state: &str) -> &'static str {
    match state {
        "Failed" => "failed",
        "SessionIsNull" => "got no answer in time",
        "InvalidParameters" => "was asked for with invalid parameters",
        "MerchantIpAddressIsInvalid" => "came from an address the gateway doesn't accept",
        "TokenNotFound" => "names a token the gateway doesn't know",
        "TokenRequired" => "needs a token",
        "TerminalNotFound" => "names a terminal the gateway doesn't know",
        _ => "failed for an unknown reason",
    }
}

/// What the buyer sees when they give up.
fn cancelled(transaction_id: &str) -> Error {
    Error::new(
        ErrorKind::UserCancelled,
        Stage::Verify,
        "the buyer left the gateway without paying",
    )
    .with_gateway(Atipay::NAME)
    .with_transaction_id(transaction_id)
}

impl fmt::Debug for Atipay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Atipay")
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

    const KEY: &str = "k3y-s3cr3t-atipay";

    fn vars() -> Vec<(String, String)> {
        [
            ("MULTIPAY_ATIPAY_API_KEY", KEY),
            ("MULTIPAY_ATIPAY_CALLBACK_URL", "https://shop.test/callback"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
    }

    async fn driver() -> Atipay {
        Atipay::new(
            laravel::config().section::<AtipayConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(10_000, Currency::Irt))
            .transaction_id("order-1")
            .detail("mobile", "09120000000")
    }

    fn callback(state: &str) -> Callback {
        Callback::from_pairs([
            ("state", state),
            ("reservationNumber", "order-1"),
            ("referenceNumber", "ref-1"),
            ("maskedPan", "5022-29**-****-1569"),
            ("rrn", "8801"),
        ])
    }

    fn verify_request() -> VerifyRequest {
        VerifyRequest::new("order-1", callback("OK")).with_invoice(invoice())
    }

    fn outage() -> Vec<client::FakeHandler> {
        [
            client::FakeHandler::from(client::response().status(500)),
            client::failed_connection(),
        ]
        .into()
    }

    #[tokio::test]
    async fn a_purchase_asks_for_a_token_in_rials_and_posts_it_to_the_gateway() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "https://mipg.atipay.net/v1/get-token",
                client::response().json(json!({ "status": 1, "token": "tok-1" })),
            );
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "order-1");
            assert_eq!(
                purchase.action,
                PaymentAction::PostForm {
                    url: REDIRECT_URL.to_owned(),
                    fields: vec![("token".to_owned(), "tok-1".to_owned())],
                    cancel_url: None,
                }
            );
            http.assert_sent(|request| {
                request.url() == TOKEN_URL
                    && request
                        .header("content-type")
                        .is_some_and(|kind| kind.starts_with("application/json"))
                    && request.json::<Value>().unwrap()
                        == json!({
                            "apiKey": KEY,
                            "redirectUrl": "https://shop.test/callback",
                            "invoiceNumber": "order-1",
                            "amount": 100_000,
                            "cellNumber": "09120000000",
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_verified_payment_reports_its_reference_and_card() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "https://mipg.atipay.net/v1/verify-payment",
                client::response().json(json!({ "amount": 100_000 })),
            );
            let receipt = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap();

            assert_eq!(receipt.transaction_id, "order-1");
            assert_eq!(receipt.reference_id.as_deref(), Some("ref-1"));
            // The gateway confirms in rials, which is what the receipt reports whatever the
            // invoice's currency.
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(100_000, Currency::Irr))
            );
            assert_eq!(
                receipt.card_pan_masked.as_deref(),
                Some("5022-29**-****-1569")
            );
            assert_eq!(
                receipt.get_detail("pan"),
                Some(&json!("5022-29**-****-1569"))
            );
            assert_eq!(receipt.get_detail("rrn"), Some(&json!("8801")));
            assert_eq!(receipt.get_detail("referenceNo"), Some(&json!("ref-1")));
            http.assert_sent(|request| {
                request.url() == VERIFY_URL
                    && request.json::<Value>().unwrap()
                        == json!({ "apiKey": KEY, "referenceNumber": "ref-1" })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_refused_token_or_verify_is_reported_with_its_code() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                "https://mipg.atipay.net/v1/get-token",
                client::response()
                    .status(200)
                    .json(json!({ "status": 0, "errorDescription": "bad key" })),
            );
            let purchase = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(purchase.kind(), ErrorKind::Refused);
            assert_eq!(purchase.provider_code(), Some("0"));
            assert!(purchase.message().contains("bad key"), "{purchase}");

            let _http = client::fake().with(
                "https://mipg.atipay.net/v1/verify-payment",
                client::response()
                    .status(400)
                    .json(json!({ "errorDescription": "unknown reference" })),
            );
            let verify = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(verify.kind(), ErrorKind::Refused);
            assert_eq!(verify.stage(), Stage::Verify);
            assert_eq!(verify.transaction_id(), Some("order-1"));

            let _http = client::fake().with(
                "https://mipg.atipay.net/v1/*",
                client::response().json(json!({ "status": 1 })),
            );
            let silent = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(silent.kind(), ErrorKind::Transient, "{silent}");

            let _http = client::fake().with(
                "https://mipg.atipay.net/v1/get-token",
                client::response()
                    .status(200)
                    .json(json!({ "success": false, "faMessage": "bad key" })),
            );
            let boolean = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(boolean.kind(), ErrorKind::Refused, "{boolean}");
            assert!(boolean.message().contains("bad key"), "{boolean}");
        })
        .await;
    }

    #[tokio::test]
    async fn a_token_of_a_boolean_success_answer_is_taken() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                "https://mipg.atipay.net/v1/get-token",
                client::response().json(json!({ "success": true, "token": "tok-1" })),
            );
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "order-1");
            assert_eq!(
                purchase.action,
                PaymentAction::PostForm {
                    url: REDIRECT_URL.to_owned(),
                    fields: vec![("token".to_owned(), "tok-1".to_owned())],
                    cancel_url: None,
                }
            );
        })
        .await;
    }

    #[tokio::test]
    async fn the_callback_state_tells_a_cancelled_payment_from_a_failed_one() {
        with_env(vars(), || async {
            let driver = driver().await;
            let http = client::fake().with(
                "https://mipg.atipay.net/v1/verify-payment",
                client::response().json(json!({ "amount": 100_000 })),
            );

            let cancelled = Driver::verify(
                &driver,
                &VerifyRequest::new("order-1", callback("CanceledByUser")).with_invoice(invoice()),
            )
            .await
            .unwrap_err();
            assert!(cancelled.is_user_cancelled());
            assert_eq!(cancelled.transaction_id(), Some("order-1"));

            let failed = Driver::verify(
                &driver,
                &VerifyRequest::new("order-1", callback("Failed")).with_invoice(invoice()),
            )
            .await
            .unwrap_err();
            assert_eq!(failed.kind(), ErrorKind::Refused);
            assert_eq!(failed.provider_code(), Some("Failed"));
            assert_eq!(http.sent().len(), 0, "nothing is confirmed");

            let unnamed = Driver::verify(
                &driver,
                &VerifyRequest::new(
                    "order-1",
                    Callback::from_pairs([("referenceNumber", "ref-1")]),
                ),
            )
            .await
            .unwrap_err();
            assert_eq!(unnamed.kind(), ErrorKind::Validation);
            assert_eq!(unnamed.stage(), Stage::Callback);
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_verify_is_uncertain_and_a_lost_token_request_is_transient() {
        with_env(vars(), || async {
            for answer in outage() {
                let _http = client::fake().with("https://mipg.atipay.net/v1/*", answer);
                let driver = driver().await;
                let verify = Driver::verify(&driver, &verify_request())
                    .await
                    .unwrap_err();
                assert!(verify.is_uncertain(), "{verify}");
                assert_eq!(verify.transaction_id(), Some("order-1"));

                let purchase = Driver::purchase(&driver, &invoice()).await.unwrap_err();
                assert_eq!(purchase.kind(), ErrorKind::Transient, "{purchase}");
            }

            for answer in [json!({ "status": 1 }), json!({ "amount": 0 })] {
                let _http = client::fake().with(
                    "https://mipg.atipay.net/v1/verify-payment",
                    client::response().json(answer),
                );
                let silent = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();
                assert_eq!(silent.kind(), ErrorKind::Refused, "{silent}");
                assert_eq!(silent.stage(), Stage::Verify);
                assert_eq!(silent.transaction_id(), Some("order-1"));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_paid_amount_that_differs_from_the_invoice_is_refused() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                "https://mipg.atipay.net/v1/verify-payment",
                client::response().json(json!({ "amount": 90_000 })),
            );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
            assert_eq!(error.transaction_id(), Some("order-1"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_names_the_payment_by_its_reference() {
        with_env(vars(), || async {
            let driver = driver().await;

            assert_eq!(
                driver.extract_transaction_id(&callback("OK")).unwrap(),
                "ref-1"
            );
            let error = driver
                .extract_transaction_id(&Callback::from_pairs([("state", "OK")]))
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);
            assert_eq!(error.gateway(), Some("atipay"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_of_another_reservation_is_refused_before_verifying() {
        with_env(vars(), || async {
            let http = client::fake();
            let error = Driver::verify(
                &driver().await,
                &VerifyRequest::new(
                    "order-1",
                    Callback::from_pairs([
                        ("state", "OK"),
                        ("reservationNumber", "order-2"),
                        ("referenceNumber", "ref-1"),
                    ]),
                )
                .with_invoice(invoice()),
            )
            .await
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Validation, "{error}");
            assert_eq!(error.stage(), Stage::Callback);
            assert_eq!(error.transaction_id(), Some("order-1"));
            assert_eq!(
                http.sent().len(),
                0,
                "nothing is verified for another order"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_setting_is_named() {
        for missing in ["MULTIPAY_ATIPAY_API_KEY", "MULTIPAY_ATIPAY_CALLBACK_URL"] {
            let vars: Vec<(String, String)> = vars()
                .into_iter()
                .filter(|(name, _)| name != missing)
                .collect();
            with_env(vars, || async {
                let error = Atipay::new(
                    laravel::config().section::<AtipayConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{missing}");
                assert!(error.message().contains(missing), "{error}");
                assert_eq!(error.gateway(), Some("atipay"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn debug_never_shows_the_api_key() {
        with_env(vars(), || async {
            let shown = format!("{:?}", driver().await);
            assert!(shown.contains("Atipay"));
            assert!(!shown.contains(KEY));
        })
        .await;
    }
}
