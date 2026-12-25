//! The `refah` gateway driver.
//!
//! It ports Shetabit Multipay's `Refah` driver: a payment asked for in rials under the
//! account's username and password, which the gateway answers with a token; a payment page
//! the token opens; and a confirm of the token that answers with the retrieval reference
//! number. The gateway sends the buyer back with that number as `RRN`, the token as `Token`,
//! and a `status` that is `0` when the buyer paid.

use std::fmt;
use std::time::Duration;

use serde_json::{Value, json};

use crate::Settings;
use crate::config::RefahConfig;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::secret::Secret;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// Where a payment is asked for, as the PHP config's `apiPurchaseUrl` names it.
const PURCHASE: &str = "https://pna.shaparak.ir/refipg/api/purchase";

/// The payment page, which the token opens as a query parameter.
const PAYMENT: &str = "https://pna.shaparak.ir/refui";

/// Where a payment is confirmed, as `apiVerificationUrl` names it.
const CONFIRM: &str = "https://pna.shaparak.ir/refipg/api/confirm-transaction";

/// The `status` the gateway sends the buyer back with when they paid.
const PAID: &str = "0";

/// The Refah payment gateway.
pub struct Refah {
    config: RefahConfig,
    timeout: Duration,
}

impl Refah {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "refah";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`] error when the username,
    /// the password, the terminal number or the callback address is unset, or when the address
    /// isn't an absolute `http://` or `https://` one.
    pub fn new(config: RefahConfig, settings: &Settings) -> Result<Self> {
        for (missing, set) in [
            (
                "MULTIPAY_REFAH_USERNAME",
                config
                    .username
                    .as_deref()
                    .is_some_and(|name| !name.trim().is_empty()),
            ),
            (
                "MULTIPAY_REFAH_PASSWORD",
                !config.password.as_ref().is_none_or(Secret::is_empty),
            ),
            (
                "MULTIPAY_REFAH_TERMINAL_NUMBER",
                config
                    .terminal_number
                    .as_deref()
                    .is_some_and(|number| !number.trim().is_empty()),
            ),
        ] {
            if !set {
                return Err(Error::config(format!(
                    "`{missing}` is unset, so the gateway can't sign in"
                ))
                .with_gateway(Self::NAME));
            }
        }
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_REFAH_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The account's password.
    fn password(&self) -> &str {
        self.config.password.as_ref().map_or("", Secret::expose)
    }

    /// What the buyer is paying for: the invoice's description, or the configured one.
    fn description<'a>(&'a self, invoice: &'a Invoice) -> Option<&'a str> {
        text(invoice, &["description"]).or(self.config.description.as_deref())
    }
}

impl Driver for Refah {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("Token")
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `Token`")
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
                "MULTIPAY_REFAH_CALLBACK_URL",
            )?;
            // The gateway takes a numeric order id: the checksum of the application's own id.
            let order_id = crc32(
                invoice
                    .transaction_id
                    .as_deref()
                    .unwrap_or(&uuid::Uuid::new_v4().to_string()),
            )
            .to_string();
            let answer = self
                .json(
                    Stage::Purchase,
                    Stakes::MovesNothing,
                    PURCHASE,
                    &json!({
                        "userName": self.config.username.as_deref(),
                        "password": self.password(),
                        "amount": rials.minor(),
                        "callBack": callback,
                        "celNo": text(invoice, &["mobile", "phone"]),
                        "additionalData": self.description(invoice),
                        "terminalNumber": self.config.terminal_number.as_deref(),
                        "orderId": order_id,
                    }),
                )
                .await?;
            taken(Stage::Purchase, &answer)?;
            let token = token(&answer).ok_or_else(|| {
                Error::new(
                    ErrorKind::Transient,
                    Stage::Purchase,
                    "the gateway's answer names no payment token",
                )
                .with_gateway(Self::NAME)
            })?;

            Ok(PurchaseResult {
                transaction_id: token.clone(),
                action: PaymentAction::Redirect(http::url_with_query(
                    PAYMENT,
                    &[("token", &token)],
                )?),
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let token = self.extract_transaction_id(&request.callback)?;
            let saved = request.transaction_id.trim();
            if !saved.is_empty() && saved != token {
                return Err(Error::validation(
                    Stage::Callback,
                    "the callback names another payment than the one being confirmed",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(saved));
            }
            // The gateway's own word for the payment comes first: a paid one returns with a
            // retrieval reference number and status `0`.
            let status = request.callback.get("status").unwrap_or_default().trim();
            let paid = request
                .callback
                .get("RRN")
                .and_then(|rrn| rrn.trim().parse::<i64>().ok())
                .is_some_and(|rrn| rrn > 0);
            if !paid || status != PAID {
                return Err(refused(
                    Stage::Callback,
                    &format!("the gateway returned the buyer with status code {status}"),
                    status,
                )
                .with_transaction_id(&token));
            }
            let amount = request
                .expected_amount()?
                .ok_or_else(|| {
                    Error::validation(
                        Stage::Verify,
                        "the gateway confirms a payment against its amount, which is unknown here",
                    )
                    .with_gateway(Self::NAME)
                    .with_transaction_id(&token)
                })?
                .to_rial()?;
            let answer = self
                .json(
                    Stage::Verify,
                    Stakes::MovesMoney,
                    CONFIRM,
                    &json!({
                        "userName": self.config.username.as_deref(),
                        "password": self.password(),
                        "amount": amount.minor(),
                        "token": token,
                    }),
                )
                .await
                .map_err(|error| error.with_transaction_id(&token))?;
            taken(Stage::Verify, &answer).map_err(|error| error.with_transaction_id(&token))?;

            let mut receipt = Receipt::new(&token);
            receipt.reference_id = answer
                .pointer("/data/rrn")
                .and_then(support::text)
                .map(|rrn| rrn.trim().to_owned())
                .filter(|rrn| !rrn.is_empty());

            Ok(receipt)
        })
    }
}

impl Refah {
    /// Send a JSON request and read the gateway's answer.
    async fn json(&self, stage: Stage, stakes: Stakes, url: &str, body: &Value) -> Result<Value> {
        let request = http::client()
            .post(url)
            .header("Accept", "application/json")
            .json(body)
            .timeout(self.timeout);

        support::json_request(Self::NAME, stage, stakes, request).await
    }
}

/// Text of an invoice detail, trimmed and never empty.
fn text<'a>(invoice: &'a Invoice, names: &[&str]) -> Option<&'a str> {
    support::detail(invoice, names)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// The CRC-32 checksum PHP's `crc32` gives a text: the number the gateway takes as an order id.
fn crc32(text: &str) -> u32 {
    let mut crc = u32::MAX;
    for byte in text.bytes() {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 * (crc & 1));
        }
    }
    !crc
}

/// Whether the gateway took the request; its refusal names the first error when it didn't, and
/// an answer without `success` says nothing.
fn taken(stage: Stage, answer: &Value) -> Result<()> {
    match support::flag_of(answer, &["success"]) {
        Some(true) => Ok(()),
        Some(false) => {
            let first = answer.pointer("/errors/0");
            let mut error = Error::new(
                ErrorKind::Refused,
                stage,
                first
                    .and_then(|error| support::text_of(error, &["message"]))
                    .map(|message| http::summarize(&message))
                    .unwrap_or_else(|| "the gateway refused the request".to_owned()),
            );
            if let Some(code) = first.and_then(|error| support::text_of(error, &["code"])) {
                error = error.with_provider_code(code);
            }
            Err(error.with_gateway(Refah::NAME))
        }
        None => Err(Error::new(
            if stage.moves_money() {
                ErrorKind::Uncertain
            } else {
                ErrorKind::Transient
            },
            stage,
            "the gateway's answer says no `success`",
        )
        .with_gateway(Refah::NAME)),
    }
}

/// The payment token the gateway issued: a positive one, as a number or as text.
fn token(answer: &Value) -> Option<String> {
    answer
        .pointer("/data/token")
        .or_else(|| answer.get("token"))
        .and_then(support::text)
        .map(|token| token.trim().to_owned())
        .filter(|token| token.parse::<i64>().is_ok_and(|token| token > 0))
}

/// The gateway's refusal, with its status code.
fn refused(stage: Stage, message: &str, code: &str) -> Error {
    let mut error = Error::new(ErrorKind::Refused, stage, message).with_gateway(Refah::NAME);
    if !code.is_empty() {
        error = error.with_provider_code(code);
    }
    error
}

impl fmt::Debug for Refah {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Refah")
            .field("callback_url", &self.config.callback_url)
            .field("description", &self.config.description)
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
            ("MULTIPAY_REFAH_USERNAME", "user-1"),
            ("MULTIPAY_REFAH_PASSWORD", "pass-secret"),
            ("MULTIPAY_REFAH_TERMINAL_NUMBER", "term-1"),
            ("MULTIPAY_REFAH_CALLBACK_URL", "https://shop.test/callback"),
            ("MULTIPAY_REFAH_DESCRIPTION", "an order"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
    }

    async fn driver() -> Refah {
        Refah::new(
            laravel::config().section::<RefahConfig>().clone(),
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

    fn paid_callback() -> Callback {
        Callback::from_pairs([("RRN", "8800123"), ("Token", "tok-1"), ("status", "0")])
    }

    fn verify_request(callback: Callback) -> VerifyRequest {
        VerifyRequest::new("tok-1", callback).with_invoice(invoice())
    }

    fn outage() -> Vec<client::FakeHandler> {
        [
            client::FakeHandler::from(client::response().status(500)),
            client::failed_connection(),
        ]
        .into()
    }

    #[test]
    fn crc32_matches_php() {
        assert_eq!(crc32("123456789"), 3_421_780_262);
        assert_eq!(crc32("order-1"), 3_769_860_079);
        assert_eq!(crc32(""), 0);
    }

    #[tokio::test]
    async fn a_purchase_asks_for_a_payment_in_rials_under_a_numeric_order_id() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "https://pna.shaparak.ir/refipg/api/purchase",
                client::response().json(json!({ "success": true, "data": { "token": 7171 } })),
            );
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "7171");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect("https://pna.shaparak.ir/refui?token=7171".to_owned())
            );
            http.assert_sent(|request| {
                request.url() == "https://pna.shaparak.ir/refipg/api/purchase"
                    && request.header("content-type") == Some("application/json")
                    && request.json::<Value>().unwrap()
                        == json!({
                            "userName": "user-1",
                            "password": "pass-secret",
                            "amount": 100_000,
                            "callBack": "https://shop.test/callback",
                            "celNo": "09120000000",
                            "additionalData": "an order",
                            "terminalNumber": "term-1",
                            "orderId": "3769860079",
                        })
            });

            // An invoice that describes itself and names no mobile number.
            let http = client::fake().with(
                "pna.shaparak.ir/*",
                client::response().json(json!({ "success": true, "data": { "token": "88" } })),
            );
            Driver::purchase(
                &driver().await,
                &Invoice::new()
                    .amount(Money::from_minor(1_000, Currency::Irr))
                    .transaction_id("order-2")
                    .detail("description", "Two"),
            )
            .await
            .unwrap();
            http.assert_sent(|request| {
                let body = request.json::<Value>().unwrap();
                let order_id = crc32("order-2").to_string();
                body["celNo"].is_null()
                    && body["additionalData"] == "Two"
                    && body["orderId"].as_str() == Some(order_id.as_str())
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_purchase_the_gateway_refuses_is_refused() {
        with_env(vars(), || async {
            for (answer, kind, code) in [
                (
                    json!({
                        "success": false,
                        "errors": [{ "code": "-1", "message": "amount is invalid" }],
                    }),
                    ErrorKind::Refused,
                    Some("-1"),
                ),
                (
                    json!({ "success": true, "data": { "token": 0 } }),
                    ErrorKind::Transient,
                    None,
                ),
                (json!({ "success": true }), ErrorKind::Transient, None),
                (json!({}), ErrorKind::Transient, None),
            ] {
                let _http = client::fake()
                    .with("pna.shaparak.ir/*", client::response().json(answer.clone()));
                let error = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();

                assert_eq!(error.kind(), kind, "{answer}");
                assert_eq!(error.provider_code(), code, "{answer}");
                assert_eq!(error.stage(), Stage::Purchase);
                assert_eq!(error.gateway(), Some("refah"));
            }

            let _http = client::fake().with(
                "pna.shaparak.ir/*",
                client::response()
                    .status(401)
                    .json(json!({ "success": false, "errors": [{ "message": "bad user" }] })),
            );
            assert_eq!(
                Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err()
                    .kind(),
                ErrorKind::AuthFailed
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_confirmed_payment_reports_its_retrieval_reference() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "https://pna.shaparak.ir/refipg/api/confirm-transaction",
                client::response().json(json!({ "success": true, "data": { "rrn": "8800123" } })),
            );
            let receipt = Driver::verify(&driver().await, &verify_request(paid_callback()))
                .await
                .unwrap();

            assert_eq!(receipt.transaction_id, "tok-1");
            assert_eq!(receipt.reference_id.as_deref(), Some("8800123"));
            assert_eq!(receipt.amount, None, "the gateway says no amount");
            http.assert_sent(|request| {
                request.url() == "https://pna.shaparak.ir/refipg/api/confirm-transaction"
                    && request.json::<Value>().unwrap()
                        == json!({
                            "userName": "user-1",
                            "password": "pass-secret",
                            "amount": 100_000,
                            "token": "tok-1",
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_without_a_paid_status_is_refused_before_the_gateway_is_asked() {
        with_env(vars(), || async {
            let http = client::fake().with("pna.shaparak.ir/*", client::response().status(500));
            for (callback, kind, code) in [
                (
                    Callback::from_pairs([("Token", "tok-1"), ("status", "17")]),
                    ErrorKind::Refused,
                    Some("17"),
                ),
                (
                    Callback::from_pairs([("Token", "tok-1"), ("status", "0")]),
                    ErrorKind::Refused,
                    Some("0"),
                ),
                (
                    Callback::from_pairs([("RRN", "1"), ("status", "0")]),
                    ErrorKind::Validation,
                    None,
                ),
            ] {
                let error = Driver::verify(&driver().await, &verify_request(callback))
                    .await
                    .unwrap_err();

                assert_eq!(error.kind(), kind, "{code:?} {error}");
                assert_eq!(error.provider_code(), code, "{error}");
                assert_eq!(error.stage(), Stage::Callback);
            }
            http.assert_nothing_sent();
        })
        .await;
    }

    #[tokio::test]
    async fn a_verify_the_gateway_refuses_or_can_not_answer_is_unknown_or_refused() {
        with_env(vars(), || async {
            for (answer, kind, code) in [
                (
                    json!({ "success": false, "errors": [{ "code": "5", "message": "not found" }] }),
                    ErrorKind::Refused,
                    Some("5"),
                ),
                (json!({}), ErrorKind::Uncertain, None),
            ] {
                let _http = client::fake().with("pna.shaparak.ir/*", client::response().json(answer.clone()));
                let error = Driver::verify(&driver().await, &verify_request(paid_callback()))
                    .await
                    .unwrap_err();

                assert_eq!(error.kind(), kind, "{answer}");
                assert_eq!(error.provider_code(), code, "{answer}");
                assert_eq!(error.transaction_id(), Some("tok-1"));
            }

            let unnamed = VerifyRequest::new("tok-1", Callback::new()).with_invoice(invoice());
            let no_amount = VerifyRequest::new("tok-1", paid_callback());
            for request in [unnamed, no_amount] {
                let error = Driver::verify(&driver().await, &request).await.unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Validation, "{error}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_verify_answer_is_uncertain_and_a_lost_purchase_is_transient() {
        with_env(vars(), || async {
            for answer in outage() {
                let _http = client::fake().with("pna.shaparak.ir/*", answer);
                let error = Driver::verify(&driver().await, &verify_request(paid_callback()))
                    .await
                    .unwrap_err();
                assert!(error.is_uncertain(), "{error}");
                assert_eq!(error.transaction_id(), Some("tok-1"));

                let error = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Transient, "{error}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_names_the_payment_by_its_token() {
        with_env(vars(), || async {
            let driver = driver().await;

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([
                        ("RRN", "1"),
                        ("Token", "tok-1")
                    ]))
                    .unwrap(),
                "tok-1"
            );
            let error = driver
                .extract_transaction_id(&Callback::from_pairs([("RRN", "1")]))
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);

            let mismatch = Driver::verify(
                &driver,
                &VerifyRequest::new(
                    "tok-1",
                    Callback::from_pairs([("RRN", "8800123"), ("Token", "tok-2"), ("status", "0")]),
                ),
            )
            .await
            .unwrap_err();
            assert_eq!(mismatch.kind(), ErrorKind::Validation);
            assert_eq!(mismatch.stage(), Stage::Callback);
            assert_eq!(mismatch.transaction_id(), Some("tok-1"));
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_setting_is_named() {
        for missing in [
            "MULTIPAY_REFAH_USERNAME",
            "MULTIPAY_REFAH_PASSWORD",
            "MULTIPAY_REFAH_TERMINAL_NUMBER",
            "MULTIPAY_REFAH_CALLBACK_URL",
        ] {
            let vars: Vec<(String, String)> = vars()
                .into_iter()
                .filter(|(name, _)| name != missing)
                .collect();
            with_env(vars, || async {
                let error = Refah::new(
                    laravel::config().section::<RefahConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{missing}");
                assert!(error.message().contains(missing), "{error}");
                assert_eq!(error.gateway(), Some("refah"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn debug_never_shows_the_password_or_the_username() {
        with_env(vars(), || async {
            let printed = format!("{:?}", driver().await);
            assert!(!printed.contains("pass-secret"));
            assert!(!printed.contains("user-1"));
        })
        .await;
    }
}
