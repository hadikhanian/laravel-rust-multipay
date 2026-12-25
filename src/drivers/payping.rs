//! The `payping` gateway driver: Payping's payment API v3.
//!
//! It ports what Shetabit Multipay's `Payping` driver does: a payment asked for in tomans under
//! the merchant code, a payment page at the gateway, and a server-side verify by the reference
//! the gateway sends the buyer back with. The verify sends the payment's reference, the gateway's
//! payment code and the amount in tomans.
//!
//! A payment's id is the application's own reference (`clientRefId`), which the gateway repeats
//! as `clientrefid` in an older callback or inside the `data` JSON of a v3 callback. The gateway's
//! `paymentRefId`, which the verify is keyed by, is reported as the receipt's reference.

use std::borrow::Cow;
use std::fmt;
use std::time::Duration;

use serde_json::{Value, json};

use crate::Settings;
use crate::config::PaypingConfig;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::secret::Secret;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// The API's payment endpoints, as the PHP config names them: a payment is asked for at the
/// root, started at `start/{code}` and confirmed at `verify/`.
const API: &str = "https://api.payping.ir/v3/pay";

/// Payping's payment gateway.
pub struct Payping {
    config: PaypingConfig,
    timeout: Duration,
}

impl Payping {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "payping";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails when the merchant code or the callback address is missing, naming the variable that
    /// should hold it.
    pub fn new(config: PaypingConfig, settings: &Settings) -> Result<Self> {
        if config
            .merchant_id
            .as_ref()
            .is_none_or(|merchant| merchant.is_empty())
        {
            return Err(Error::config(
                "`MULTIPAY_PAYPING_MERCHANT_ID` is unset, so the gateway can't sign in",
            )
            .with_gateway(Self::NAME));
        }
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_PAYPING_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The merchant code every request is signed with.
    fn merchant(&self) -> &str {
        self.config.merchant_id.as_ref().map_or("", Secret::expose)
    }

    /// What the buyer is paying for: the invoice's description, or the configured one.
    fn description<'a>(&'a self, invoice: &'a Invoice) -> Cow<'a, str> {
        text_detail(invoice, &["description"])
            .map(Cow::from)
            .or_else(|| self.config.description.as_deref().map(Cow::from))
            .unwrap_or_default()
    }
}

impl Driver for Payping {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        let data = callback_data(callback);

        callback
            .get("clientrefid")
            .map(str::to_owned)
            .or_else(|| {
                data.as_ref()
                    .and_then(|data| support::text_of(data, &["clientRefId"]))
                    .map(|id| id.into_owned())
            })
            .or_else(|| {
                data.as_ref()
                    .and_then(|data| support::text_of(data, &["paymentCode"]))
                    .map(|id| id.into_owned())
            })
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `clientrefid`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let toman = invoice.check()?.to_toman()?;
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_PAYPING_CALLBACK_URL",
            )?;
            let reference = invoice
                .transaction_id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let body = json!({
                "amount": toman.minor(),
                "returnUrl": callback,
                "payerIdentity": text_detail(invoice, &["mobile"])
                    .or_else(|| text_detail(invoice, &["email"])),
                "payerName": text_detail(invoice, &["name"]),
                "description": self.description(invoice),
                "clientRefId": reference,
            });
            let answer = self
                .json(Stage::Purchase, Stakes::MovesNothing, API, &body)
                .await?;
            let payment_code = support::text_of(&answer, &["paymentCode"])
                .filter(|code| !code.trim().is_empty())
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Transient,
                        Stage::Purchase,
                        "the gateway's answer names no payment code",
                    )
                    .with_gateway(Self::NAME)
                })?;

            Ok(PurchaseResult {
                transaction_id: reference,
                action: PaymentAction::Redirect(format!("{API}/start/{payment_code}")),
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let data = callback_data(&request.callback);
            let client_ref = callback_client_ref(&request.callback, data.as_ref());
            // The gateway sends the buyer back without a payment reference when they didn't pay.
            let reference =
                callback_reference(&request.callback, data.as_ref()).ok_or_else(|| {
                    if client_ref.is_some() {
                        cancelled(&request.transaction_id)
                    } else {
                        Error::validation(Stage::Callback, "the callback names no `refid`")
                            .with_gateway(Self::NAME)
                            .with_transaction_id(&request.transaction_id)
                    }
                })?;
            let data_payment_code = data
                .as_ref()
                .and_then(|data| support::text_of(data, &["paymentCode"]))
                .map(|code| code.trim().to_owned())
                .filter(|code| !code.is_empty());
            let expected = request.transaction_id.trim();
            if data_payment_code.is_some()
                && !expected.is_empty()
                && client_ref.as_deref() != Some(expected)
                && data_payment_code.as_deref() != Some(expected)
            {
                return Err(Error::validation(
                    Stage::Callback,
                    "the callback names another payment than the one being confirmed",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(&request.transaction_id));
            }
            let payment_code =
                data_payment_code.unwrap_or_else(|| request.transaction_id.trim().to_owned());
            if payment_code.is_empty() {
                return Err(Error::validation(
                    Stage::Callback,
                    "the callback names no payment code",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(&request.transaction_id));
            }
            let payment_ref: i64 = reference.parse().map_err(|_| {
                Error::validation(Stage::Callback, "a payment reference is a number")
                    .with_gateway(Self::NAME)
                    .with_transaction_id(&request.transaction_id)
            })?;
            let callback_amount = data
                .as_ref()
                .and_then(|data| support::integer_of(data, &["amount"]));
            let toman = match (request.expected_amount()?, callback_amount) {
                (Some(amount), Some(said)) => {
                    let expected_toman = amount.to_toman()?.minor();
                    if said != expected_toman {
                        return Err(Error::new(
                            ErrorKind::AmountMismatch,
                            Stage::Verify,
                            "the callback's amount differs from the invoice's",
                        )
                        .with_gateway(Self::NAME)
                        .with_transaction_id(&request.transaction_id));
                    }
                    expected_toman
                }
                (Some(amount), None) => amount.to_toman()?.minor(),
                (None, Some(said)) => said,
                (None, None) => {
                    return Err(Error::validation(
                        Stage::Verify,
                        "a Payping verify needs the invoice's amount in tomans",
                    )
                    .with_gateway(Self::NAME)
                    .with_transaction_id(&request.transaction_id));
                }
            };
            let answer = self
                .json(
                    Stage::Verify,
                    Stakes::MovesMoney,
                    &format!("{API}/verify/"),
                    &json!({
                        "paymentRefId": payment_ref,
                        "paymentCode": payment_code,
                        "amount": toman,
                    }),
                )
                .await
                .map_err(|error| error.with_transaction_id(&request.transaction_id))?;

            let mut receipt = Receipt::new(&request.transaction_id);
            receipt.reference_id = Some(reference);
            // The verify answer repeats the amount in tomans.
            let paid = support::integer_of(&answer, &["amount"]);
            receipt.amount = support::paid(
                Self::NAME,
                request,
                paid.and_then(|toman| toman.checked_mul(10)),
            )?;
            receipt.card_pan_masked = support::text_of(&answer, &["cardNumber"])
                .filter(|pan| !pan.trim().is_empty())
                .map(|pan| pan.into_owned());
            if let Some(pan) = &receipt.card_pan_masked {
                receipt.details.insert("cardNumber".to_owned(), json!(pan));
            }

            Ok(receipt)
        })
    }
}

impl Payping {
    /// Send a JSON request under the merchant code and read the gateway's answer, reading the
    /// gateway's error code and message from its problem-details body.
    async fn json(&self, stage: Stage, stakes: Stakes, url: &str, body: &Value) -> Result<Value> {
        let request = http::client()
            .post(url)
            .header("Accept", "application/json")
            .header("Authorization", format!("Bearer {}", self.merchant()))
            .json(body)
            .timeout(self.timeout);
        let response = request.send().await.map_err(|error| {
            http::classify_transport(Self::NAME, stage, error).with_stage(stage)
        })?;
        let status = response.status().as_u16();
        // While the gateway is still verifying a payment, it asks to verify it again.
        if stage == Stage::Verify && matches!(status, 202 | 502) {
            return Err(Error::new(
                ErrorKind::Uncertain,
                stage,
                "the gateway is still verifying the payment; verify it again",
            )
            .with_gateway(Self::NAME)
            .with_provider_code(status.to_string())
            .with_http_status(status));
        }
        if response.successful() {
            return support::json_of(Self::NAME, stage, stakes, &response);
        }

        let answer = response.json::<Value>().ok();
        let code = answer.as_ref().and_then(error_code);
        if stage == Stage::Verify && status == 409 && code.as_deref() == Some("110") {
            let message = answer
                .as_ref()
                .and_then(error_message)
                .unwrap_or_else(|| "the gateway verified the payment before".to_owned());

            return Err(Error::new(ErrorKind::AlreadyVerified, stage, message)
                .with_gateway(Self::NAME)
                .with_provider_code("110")
                .with_http_status(status));
        }
        let provider_code = code.unwrap_or_else(|| status.to_string());
        let message = answer
            .as_ref()
            .and_then(error_message)
            .unwrap_or_else(|| http::summarize(&String::from_utf8_lossy(response.bytes())));

        Err(
            http::classify_http_status(Self::NAME, stage, status, Some(&provider_code), &message)
                .with_stage(stage),
        )
    }
}

/// The JSON object the gateway posts to the callback as `data`.
fn callback_data(callback: &Callback) -> Option<Value> {
    if let Some(raw) = callback.get("data")
        && let Ok(value) = serde_json::from_str::<Value>(raw.trim())
        && value.is_object()
    {
        return Some(value);
    }

    callback
        .json()
        .and_then(|body| body.get("data").filter(|data| data.is_object()).cloned())
}

/// The merchant's reference the callback carries, or the payment code when it names none.
fn callback_client_ref(callback: &Callback, data: Option<&Value>) -> Option<String> {
    let from_data = data.and_then(|data| support::text_of(data, &["clientRefId"]));
    from_data
        .as_deref()
        .or_else(|| callback.get("clientrefid"))
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty())
}

/// The gateway's payment reference the callback carries, from its JSON body or an older callback.
fn callback_reference(callback: &Callback, data: Option<&Value>) -> Option<String> {
    let from_data = data.and_then(|data| support::text_of(data, &["paymentRefId"]));
    from_data
        .as_deref()
        .or_else(|| callback.get("refid"))
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty())
}

/// The error code of a problem-details answer.
fn error_code(answer: &Value) -> Option<String> {
    let meta = support::field(answer, &["metaData"])?;

    support::integer_of(meta, &["code"])
        .map(|code| code.to_string())
        .or_else(|| {
            support::text_of(meta, &["code"])
                .map(|code| code.trim().to_owned())
                .filter(|code| !code.is_empty())
        })
}

/// The message of a problem-details answer.
fn error_message(answer: &Value) -> Option<String> {
    if let Some(meta) = support::field(answer, &["metaData"]) {
        if let Some(errors) = support::field(meta, &["errors"]).and_then(Value::as_array) {
            let messages: Vec<String> = errors
                .iter()
                .filter_map(|error| support::text_of(error, &["message"]))
                .map(|message| message.trim().to_owned())
                .filter(|message| !message.is_empty())
                .collect();
            if !messages.is_empty() {
                return Some(http::summarize(&messages.join("; ")));
            }
        }
        if let Some(message) = support::text_of(meta, &["message"])
            .map(|message| message.trim().to_owned())
            .filter(|message| !message.is_empty())
        {
            return Some(http::summarize(&message));
        }
    }
    ["detail", "title", "message"].iter().find_map(|name| {
        support::text_of(answer, &[name])
            .map(|message| message.trim().to_owned())
            .filter(|message| !message.is_empty())
            .map(|message| http::summarize(&message))
    })
}

/// Text of an invoice detail, trimmed.
fn text_detail(invoice: &Invoice, names: &[&str]) -> Option<String> {
    support::detail(invoice, names)
        .and_then(support::text)
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// What the buyer sees when they give up.
fn cancelled(transaction_id: &str) -> Error {
    Error::new(
        ErrorKind::UserCancelled,
        Stage::Verify,
        "the buyer left the gateway without paying",
    )
    .with_gateway(Payping::NAME)
    .with_transaction_id(transaction_id)
}

impl fmt::Debug for Payping {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Payping")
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
            ("MULTIPAY_PAYPING_MERCHANT_ID", "merchant-1"),
            (
                "MULTIPAY_PAYPING_CALLBACK_URL",
                "https://shop.test/callback",
            ),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
    }

    async fn driver() -> Payping {
        Payping::new(
            laravel::config().section::<PaypingConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(10_000, Currency::Irr))
            .transaction_id("order-1")
            .detail("mobile", "09120000000")
            .detail("name", "Buyer")
    }

    fn callback(payment_ref: i64) -> Callback {
        Callback::from_pairs([
            ("status", "1".to_owned()),
            (
                "data",
                json!({
                    "clientRefId": "order-1",
                    "paymentCode": "pc-1",
                    "paymentRefId": payment_ref,
                    "amount": 1000,
                })
                .to_string(),
            ),
        ])
    }

    fn verify_request() -> VerifyRequest {
        VerifyRequest::new("order-1", callback(1_111_004_003)).with_invoice(invoice())
    }

    fn outage() -> Vec<client::FakeHandler> {
        [
            client::FakeHandler::from(client::response().status(500)),
            client::failed_connection(),
        ]
        .into()
    }

    #[tokio::test]
    async fn a_purchase_asks_for_a_payment_in_tomans() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "https://api.payping.ir/v3/pay",
                client::response().json(json!({ "paymentCode": "pc-1" })),
            );
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "order-1");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect("https://api.payping.ir/v3/pay/start/pc-1".to_owned())
            );
            http.assert_sent(|request| {
                request.url() == "https://api.payping.ir/v3/pay"
                    && request.header("authorization") == Some("Bearer merchant-1")
                    && request.header("accept") == Some("application/json")
                    && request.json::<Value>().unwrap()
                        == json!({
                            "amount": 1_000,
                            "returnUrl": "https://shop.test/callback",
                            "payerIdentity": "09120000000",
                            "payerName": "Buyer",
                            "description": "",
                            "clientRefId": "order-1",
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_verified_payment_reports_its_card_and_amount() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "api.payping.ir/v3/pay/verify/",
                client::response().json(json!({
                    "paymentRefId": 1_111_004_003_i64,
                    "cardNumber": "5022-29**",
                    "amount": 1000,
                })),
            );
            let receipt = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap();

            assert_eq!(receipt.transaction_id, "order-1");
            assert_eq!(receipt.reference_id.as_deref(), Some("1111004003"));
            assert_eq!(receipt.card_pan_masked.as_deref(), Some("5022-29**"));
            assert_eq!(receipt.get_detail("cardNumber"), Some(&json!("5022-29**")));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(10_000, Currency::Irr))
            );
            http.assert_sent(|request| {
                request.url() == "https://api.payping.ir/v3/pay/verify/"
                    && request.header("authorization") == Some("Bearer merchant-1")
                    && request.json::<Value>().unwrap()
                        == json!({
                            "paymentRefId": 1_111_004_003_i64,
                            "paymentCode": "pc-1",
                            "amount": 1000,
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_legacy_callback_verifies_with_the_stored_payment_code() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "api.payping.ir/v3/pay/verify/",
                client::response().json(json!({ "amount": 1000 })),
            );
            let request = VerifyRequest::new(
                "pc-1",
                Callback::from_pairs([("clientrefid", "order-1"), ("refid", "1111004003")]),
            )
            .with_invoice(invoice());

            Driver::verify(&driver().await, &request).await.unwrap();
            http.assert_sent(|request| {
                request.json::<Value>().unwrap()
                    == json!({
                        "paymentRefId": 1_111_004_003_i64,
                        "paymentCode": "pc-1",
                        "amount": 1000,
                    })
            });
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
                        .json(json!({ "message": "amount is required" })),
                    ErrorKind::Refused,
                    Stage::Purchase,
                ),
                (
                    client::response()
                        .status(401)
                        .json(json!({ "message": "invalid token" })),
                    ErrorKind::AuthFailed,
                    Stage::Purchase,
                ),
                (
                    client::response().status(404),
                    ErrorKind::Refused,
                    Stage::Verify,
                ),
            ] {
                let _http = client::fake().with("api.payping.ir/*", answer);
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
                assert_eq!(error.gateway(), Some("payping"));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_gateway_error_keeps_its_problem_details_code_and_message() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                "api.payping.ir/*",
                client::response().status(400).json(json!({
                    "title": "ValidationException",
                    "metaData": {
                        "code": 101,
                        "errors": [{ "message": "amount is required" }],
                    }
                })),
            );
            let error = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Refused);
            assert_eq!(error.provider_code(), Some("101"));
            assert_eq!(error.message(), "amount is required");
            assert_eq!(error.http_status(), Some(400));
        })
        .await;
    }

    #[tokio::test]
    async fn a_payment_verified_before_is_already_verified() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                "api.payping.ir/v3/pay/verify/",
                client::response().status(409).json(json!({
                    "title": "ConflictException",
                    "metaData": { "code": 110 },
                })),
            );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::AlreadyVerified);
            assert_eq!(error.provider_code(), Some("110"));
            assert_eq!(error.transaction_id(), Some("order-1"));
            assert_eq!(error.stage(), Stage::Verify);
        })
        .await;
    }

    #[tokio::test]
    async fn a_verify_the_gateway_still_processes_is_uncertain() {
        with_env(vars(), || async {
            for status in [202, 502] {
                let _http = client::fake().with(
                    "api.payping.ir/v3/pay/verify/",
                    client::response().status(status),
                );
                let error = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Uncertain, "{status}");
                assert_eq!(error.provider_code(), Some(status.to_string().as_str()));
                assert_eq!(error.transaction_id(), Some("order-1"));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_buyer_without_a_reference_gave_up() {
        with_env(vars(), || async {
            let driver = driver().await;
            let cancelled = Driver::verify(
                &driver,
                &VerifyRequest::new(
                    "order-1",
                    Callback::from_pairs([("clientrefid", "order-1")]),
                ),
            )
            .await
            .unwrap_err();
            assert!(cancelled.is_user_cancelled());
            assert_eq!(cancelled.transaction_id(), Some("order-1"));

            let v3_failed = Driver::verify(
                &driver,
                &VerifyRequest::new(
                    "order-1",
                    Callback::from_pairs([(
                        "data",
                        json!({
                            "clientRefId": "order-1",
                            "paymentCode": "pc-1",
                            "amount": 1000,
                        })
                        .to_string(),
                    )]),
                ),
            )
            .await
            .unwrap_err();
            assert!(v3_failed.is_user_cancelled());

            let unnamed = Driver::verify(&driver, &VerifyRequest::new("order-1", Callback::new()))
                .await
                .unwrap_err();
            assert_eq!(unnamed.kind(), ErrorKind::Validation);
            assert_eq!(unnamed.stage(), Stage::Callback);
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_of_another_payment_or_amount_is_refused_before_verify() {
        with_env(vars(), || async {
            let driver = driver().await;
            let other = VerifyRequest::new(
                "order-1",
                Callback::from_pairs([(
                    "data",
                    json!({
                        "clientRefId": "order-1",
                        "paymentCode": "pc-1",
                        "paymentRefId": 1,
                        "amount": 900,
                    })
                    .to_string(),
                )]),
            )
            .with_invoice(invoice());
            let error = Driver::verify(&driver, &other).await.unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
            assert_eq!(error.transaction_id(), Some("order-1"));

            let mismatch = VerifyRequest::new(
                "order-1",
                Callback::from_pairs([(
                    "data",
                    json!({
                        "clientRefId": "order-2",
                        "paymentCode": "pc-2",
                        "paymentRefId": 1,
                        "amount": 1000,
                    })
                    .to_string(),
                )]),
            )
            .with_invoice(invoice());
            let error = Driver::verify(&driver, &mismatch).await.unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_verify_answer_is_uncertain_and_a_lost_purchase_is_transient() {
        with_env(vars(), || async {
            for answer in outage() {
                let _http = client::fake().with("api.payping.ir/*", answer);
                let error = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();
                assert!(error.is_uncertain(), "{error}");
                assert_eq!(error.transaction_id(), Some("order-1"));
            }
            for answer in outage() {
                let _http = client::fake().with("api.payping.ir/*", answer);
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
                "api.payping.ir/v3/pay/verify/",
                client::response().json(json!({ "amount": 900 })),
            );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_names_the_payment_by_its_reference() {
        with_env(vars(), || async {
            let driver = driver().await;

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("clientrefid", "order-1")]))
                    .unwrap(),
                "order-1"
            );
            assert_eq!(
                driver.extract_transaction_id(&callback(1)).unwrap(),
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
        let names = [
            "MULTIPAY_PAYPING_MERCHANT_ID",
            "MULTIPAY_PAYPING_CALLBACK_URL",
        ];
        for missing in names {
            let vars: Vec<(String, String)> = vars()
                .into_iter()
                .filter(|(name, _)| name != missing)
                .collect();
            with_env(vars, || async {
                let error = Payping::new(
                    laravel::config().section::<PaypingConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{missing}");
                assert!(error.message().contains(missing), "{error}");
                assert_eq!(error.gateway(), Some("payping"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn debug_never_shows_the_merchant_code() {
        with_env(vars(), || async {
            assert!(!format!("{:?}", driver().await).contains("merchant-1"));
        })
        .await;
    }
}
