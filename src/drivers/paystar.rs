//! The `paystar` gateway driver: Paystar's payment API.
//!
//! It ports what Shetabit Multipay's `Paystar` driver does: a payment created in rials under the
//! gateway id, a payment page the browser posts the gateway's token to, and a server-side verify
//! by the gateway's reference number. Every request carries the HMAC-SHA512 of its fields under
//! the sign key.
//!
//! A payment's id is the `ref_num` the purchase answers with, which the buyer brings back.

use std::borrow::Cow;
use std::fmt;
use std::time::Duration;

use serde_json::{Value, json};

use crate::Settings;
use crate::config::PaystarConfig;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::secret::Secret;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// Where a payment is created, as the PHP config's `apiPurchaseUrl` names it.
const CREATE: &str = "https://core.paystar.ir/api/pardakht/create/";

/// Where the browser posts the payment's token, as `apiPaymentUrl` names it.
const PAYMENT: &str = "https://core.paystar.ir/api/pardakht/payment/";

/// Where a payment is confirmed, as `apiVerificationUrl` names it.
const VERIFY: &str = "https://core.paystar.ir/api/pardakht/verify/";

/// The status the gateway answers a request it took with.
const OK: i64 = 1;

/// The status of a payment the gateway says was confirmed before.
const ALREADY_VERIFIED: i64 = -6;

/// Paystar's payment gateway.
pub struct Paystar {
    config: PaystarConfig,
    timeout: Duration,
}

impl Paystar {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "paystar";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails when the gateway id, the sign key or the callback address is missing, naming the
    /// variable that should hold it.
    pub fn new(config: PaystarConfig, settings: &Settings) -> Result<Self> {
        let gateway_id = config
            .gateway_id
            .as_deref()
            .filter(|id| !id.trim().is_empty());
        if gateway_id.is_none() {
            return Err(missing("MULTIPAY_PAYSTAR_GATEWAY_ID"));
        }
        if config.sign_key.as_ref().is_none_or(|key| key.is_empty()) {
            return Err(missing("MULTIPAY_PAYSTAR_SIGN_KEY"));
        }
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_PAYSTAR_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The HMAC-SHA512 of these fields joined with `#`, as the gateway asks to have its requests
    /// signed.
    fn sign(&self, fields: &[&str]) -> Result<String> {
        let key = self
            .config
            .sign_key
            .as_ref()
            .map_or("", Secret::expose)
            .as_bytes();
        Ok(hex::encode(crate::crypto::hmac_sha512(
            key,
            fields.join("#").as_bytes(),
        )?))
    }

    /// Send a signed JSON request under the gateway id and read the gateway's answer.
    async fn signed(&self, stage: Stage, stakes: Stakes, url: &str, body: &Value) -> Result<Value> {
        let request = http::client()
            .post(url)
            .header("Accept", "application/json")
            .header(
                "Authorization",
                format!(
                    "Bearer {}",
                    self.config.gateway_id.as_deref().unwrap_or_default()
                ),
            )
            .json(body)
            .timeout(self.timeout);

        support::json_request(Self::NAME, stage, stakes, request).await
    }
}

impl Driver for Paystar {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("ref_num")
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `ref_num`")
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
                "MULTIPAY_PAYSTAR_CALLBACK_URL",
            )?;
            let order_id = invoice
                .transaction_id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let amount = rial.minor().to_string();
            let body = json!({
                "amount": rial.minor(),
                "order_id": order_id,
                "mail": text_detail(invoice, &["email"]),
                "phone": text_detail(invoice, &["mobile", "phone"]),
                "description": self.description(invoice),
                "callback": callback,
                "sign": self.sign(&[&amount, &order_id, callback])?,
            });
            let answer = self
                .signed(Stage::Purchase, Stakes::MovesNothing, CREATE, &body)
                .await?;
            refused(Stage::Purchase, &answer)?;

            let token = support::text_of(&answer["data"], &["token"])
                .filter(|token| !token.trim().is_empty())
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Transient,
                        Stage::Purchase,
                        "the gateway's answer names no payment token",
                    )
                    .with_gateway(Self::NAME)
                })?;

            Ok(PurchaseResult {
                transaction_id: support::text_of(&answer["data"], &["ref_num"])
                    .map_or(order_id.clone(), |reference| reference.into_owned()),
                action: PaymentAction::PostForm {
                    url: PAYMENT.to_owned(),
                    fields: vec![("token".to_owned(), token.into_owned())],
                    cancel_url: None,
                },
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            // The buyer came back with a status other than the gateway's success.
            if let Some(status) = callback_status(&request.callback).filter(|status| *status != OK)
            {
                return Err(Error::new(
                    ErrorKind::UserCancelled,
                    Stage::Verify,
                    translated(status),
                )
                .with_gateway(Self::NAME)
                .with_provider_code(status.to_string())
                .with_transaction_id(&request.transaction_id));
            }
            let tracking_code = request
                .callback
                .get("tracking_code")
                .filter(|code| !code.trim().is_empty())
                .ok_or_else(|| {
                    Error::validation(Stage::Callback, "the callback names no `tracking_code`")
                        .with_gateway(Self::NAME)
                        .with_transaction_id(&request.transaction_id)
                })?;
            let reference = request
                .callback
                .get("ref_num")
                .filter(|reference| !reference.is_empty())
                .unwrap_or(&request.transaction_id);
            let card_number = request.callback.get("card_number").unwrap_or("");
            // The gateway checks the signature against the payment's amount, so a verify can't
            // go out without the invoiced one.
            let amount = request
                .expected_amount()
                .map_err(|error| error.with_gateway(Self::NAME))?
                .ok_or_else(|| {
                    Error::validation(
                        Stage::Verify,
                        "the gateway signs the verify with the amount, so the request names the \
                         expected one",
                    )
                    .with_gateway(Self::NAME)
                    .with_transaction_id(&request.transaction_id)
                })?
                .to_rial()
                .map_err(|error| {
                    error
                        .with_stage(Stage::Verify)
                        .with_gateway(Self::NAME)
                        .with_transaction_id(&request.transaction_id)
                })?
                .minor();

            let answer = self
                .signed(
                    Stage::Verify,
                    Stakes::MovesMoney,
                    VERIFY,
                    &json!({
                        "amount": amount,
                        "ref_num": reference,
                        "tracking_code": tracking_code,
                        "sign": self.sign(&[&amount.to_string(), reference, card_number, tracking_code])?,
                    }),
                )
                .await
                .map_err(|error| error.with_transaction_id(&request.transaction_id))?;
            if unauthenticated(&answer) {
                return Err(auth_failed(Stage::Verify, &answer)
                    .with_transaction_id(&request.transaction_id));
            }
            let status = status_of(&answer).ok_or_else(|| {
                Error::new(
                    ErrorKind::Uncertain,
                    Stage::Verify,
                    "the gateway's answer names no status for the payment",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(&request.transaction_id)
            })?;
            if status != OK {
                return Err(Error::new(
                    if status == ALREADY_VERIFIED {
                        ErrorKind::AlreadyVerified
                    } else {
                        ErrorKind::Refused
                    },
                    Stage::Verify,
                    translated(status),
                )
                .with_gateway(Self::NAME)
                .with_provider_code(status.to_string())
                .with_transaction_id(&request.transaction_id));
            }

            let transaction = if request.transaction_id.trim().is_empty() {
                reference
            } else {
                request.transaction_id.trim()
            };
            let mut receipt = Receipt::new(transaction);
            receipt.reference_id = Some(reference.to_owned());
            receipt.card_pan_masked = (!card_number.is_empty()).then(|| card_number.to_owned());
            // The verify answer names the paid amount `price`, under `data`; the old spelling was
            // `amount`.
            receipt.amount = support::paid(
                Self::NAME,
                request,
                support::integer_of(&answer["data"], &["price", "amount"])
                    .or_else(|| support::integer_of(&answer, &["price", "amount"])),
            )?;

            Ok(receipt)
        })
    }
}

impl Paystar {
    /// What the buyer is paying for: the invoice's description, or the configured one.
    fn description<'a>(&'a self, invoice: &'a Invoice) -> Option<Cow<'a, str>> {
        text_detail(invoice, &["description"])
            .map(Cow::from)
            .or_else(|| self.config.description.as_deref().map(Cow::from))
    }
}

/// Text of an invoice detail, trimmed.
fn text_detail(invoice: &Invoice, names: &[&str]) -> Option<String> {
    support::detail(invoice, names)
        .and_then(support::text)
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// The status the gateway sent the buyer back with, when it sent one.
fn callback_status(callback: &Callback) -> Option<i64> {
    callback
        .get("status")
        .and_then(|status| support::integer(&Value::String(status.trim().to_owned())))
}

/// The status of a JSON answer, at its root or under `data`.
fn status_of(answer: &Value) -> Option<i64> {
    support::integer_of(answer, &["status"])
        .or_else(|| support::integer_of(&answer["data"], &["status"]))
}

/// Refuse an answer the gateway marks as failed, as it does on an otherwise successful answer.
fn refused(stage: Stage, answer: &Value) -> Result<()> {
    if unauthenticated(answer) {
        return Err(auth_failed(stage, answer));
    }
    let Some(status) = status_of(answer).filter(|status| *status != OK) else {
        return Ok(());
    };

    Err(Error::new(ErrorKind::Refused, stage, translated(status))
        .with_gateway(Paystar::NAME)
        .with_provider_code(status.to_string()))
}

/// Whether the gateway's answer names an unauthenticated gateway or signature.
fn unauthenticated(answer: &Value) -> bool {
    support::text_of(answer, &["status"])
        .is_some_and(|status| status.trim().eq_ignore_ascii_case("unauthenticated"))
}

/// The error for an answer whose gateway id or signature the gateway didn't accept.
fn auth_failed(stage: Stage, answer: &Value) -> Error {
    let message = support::text_of(answer, &["message"])
        .map(|message| http::summarize(message.trim()))
        .filter(|message| !message.is_empty())
        .unwrap_or_else(|| "the gateway didn't accept the gateway's id or signature".to_owned());

    Error::new(ErrorKind::AuthFailed, stage, message)
        .with_gateway(Paystar::NAME)
        .with_provider_code("unauthenticated")
}

/// What a status means, as the PHP driver translates it.
fn translated(status: i64) -> &'static str {
    match status {
        1 => "موفق",
        -1 => "درخواست نامعتبر (خطا در پارامترهای ورودی)",
        -2 => "درگاه فعال نیست",
        -3 => "توکن تکراری است",
        -4 => "مبلغ بیشتر از سقف مجاز درگاه است",
        -5 => "شناسه ref_num معتبر نیست",
        -6 => "تراکنش قبلا وریفای شده است",
        -7 => "پارامترهای ارسال شده نامعتبر است",
        -8 => "تراکنش را نمیتوان وریفای کرد",
        -9 => "تراکنش وریفای نشد",
        -16 => "موجودی کیف پول کارمزد درگاه کافی نیست",
        -98 => "تراکنش ناموفق",
        -99 => "خطای سامانه",
        _ => "خطای ناشناخته رخ داده است.",
    }
}

fn missing(variable: &str) -> Error {
    Error::config(format!(
        "`{variable}` is unset, so the gateway can't sign in"
    ))
    .with_gateway(Paystar::NAME)
}

impl fmt::Debug for Paystar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Paystar")
            .field("gateway_id", &self.config.gateway_id)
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
            ("MULTIPAY_PAYSTAR_GATEWAY_ID", "gw-1"),
            ("MULTIPAY_PAYSTAR_SIGN_KEY", "s3cr3t"),
            (
                "MULTIPAY_PAYSTAR_CALLBACK_URL",
                "https://shop.test/callback",
            ),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
    }

    fn created() -> Value {
        json!({ "status": 1, "data": { "ref_num": "ref-1", "token": "tok-1" } })
    }

    async fn driver() -> Paystar {
        Paystar::new(
            laravel::config().section::<PaystarConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(10_000, Currency::Irt))
            .transaction_id("order-1")
            .detail("mobile", "09120000000")
            .detail("email", "buyer@test.com")
            .detail("description", "Book")
    }

    fn paid_callback() -> Callback {
        Callback::from_pairs([
            ("ref_num", "ref-1"),
            ("card_number", "5022-29**-****-1234"),
            ("tracking_code", "trk-1"),
        ])
    }

    fn verify_request() -> VerifyRequest {
        VerifyRequest::new("ref-1", paid_callback()).with_invoice(invoice())
    }

    fn outage() -> Vec<client::FakeHandler> {
        [
            client::FakeHandler::from(client::response().status(500)),
            client::failed_connection(),
        ]
        .into()
    }

    #[tokio::test]
    async fn a_purchase_is_signed_over_its_amount_order_and_callback() {
        with_env(vars(), || async {
            let http = client::fake().with(CREATE, client::response().json(created()));
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "ref-1");
            assert_eq!(
                purchase.action,
                PaymentAction::PostForm {
                    url: PAYMENT.to_owned(),
                    fields: vec![("token".to_owned(), "tok-1".to_owned())],
                    cancel_url: None,
                }
            );
            // `php -r 'echo hash_hmac("sha512", "100000#order-1#https://shop.test/callback", "s3cr3t");'`
            const SIGN: &str = "7fec53e25afb808070038d64883828027fb7e9e8bbb0aa786be48e2484094333270d64ace4acc933f3aa4931f1c6abea314ac1d9d53dce957e1832f8155b72fa";
            http.assert_sent(|request| {
                request.url() == CREATE
                    && request.header("authorization") == Some("Bearer gw-1")
                    && request.json::<Value>().unwrap()
                        == json!({
                            "amount": 100_000,
                            "order_id": "order-1",
                            "mail": "buyer@test.com",
                            "phone": "09120000000",
                            "description": "Book",
                            "callback": "https://shop.test/callback",
                            "sign": SIGN,
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_verify_is_signed_over_its_amount_reference_card_and_tracking_code() {
        with_env(vars(), || async {
            let http = client::fake().with(
                VERIFY,
                client::response().json(json!({ "status": 1, "data": { "price": 100_000 } })),
            );
            let receipt = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap();

            assert_eq!(receipt.transaction_id, "ref-1");
            assert_eq!(receipt.reference_id.as_deref(), Some("ref-1"));
            assert_eq!(
                receipt.card_pan_masked.as_deref(),
                Some("5022-29**-****-1234")
            );
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(100_000, Currency::Irr))
            );
            // `php -r 'echo hash_hmac("sha512", "100000#ref-1#5022-29**-****-1234#trk-1", "s3cr3t");'`
            const SIGN: &str = "e099584ccd38c36d70b33b50a5bee9d443526d3ecbb2bf1ce6cbcdcae2de4c93484053c4439f9c2354dca14c29a3810958681c5077305e039d5210b4840f1784";
            http.assert_sent(|request| {
                request.url() == VERIFY
                    && request.header("authorization") == Some("Bearer gw-1")
                    && request.json::<Value>().unwrap()
                        == json!({
                            "amount": 100_000,
                            "ref_num": "ref-1",
                            "tracking_code": "trk-1",
                            "sign": SIGN,
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_refused_request_reports_its_status() {
        with_env(vars(), || async {
            for (status, kind) in [
                (-3, ErrorKind::Refused),
                (-16, ErrorKind::Refused),
                (-99, ErrorKind::Refused),
                (-6, ErrorKind::AlreadyVerified),
            ] {
                let _http = client::fake()
                    .with(VERIFY, client::response().json(json!({ "status": status })));
                let error = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();
                assert_eq!(error.kind(), kind, "{status}");
                assert_eq!(error.provider_code(), Some(status.to_string()).as_deref());
                assert_eq!(error.transaction_id(), Some("ref-1"));
            }
            let _http =
                client::fake().with(CREATE, client::response().json(json!({ "status": -2 })));
            let error = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Refused);
            assert_eq!(error.provider_code(), Some("-2"));
            assert_eq!(error.message(), "درگاه فعال نیست");

            let _http = client::fake().with(
                "core.paystar.ir/*",
                client::response().status(401).json(json!({ "status": -7 })),
            );
            let unauthorized = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(unauthorized.kind(), ErrorKind::AuthFailed);
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_with_another_status_means_the_buyer_gave_up() {
        with_env(vars(), || async {
            let _http = client::fake().with("core.paystar.ir/*", client::response().status(500));
            let driver = driver().await;

            let cancelled = Driver::verify(
                &driver,
                &VerifyRequest::new(
                    "ref-1",
                    Callback::from_pairs([("status", "-98"), ("ref_num", "ref-1")]),
                ),
            )
            .await
            .unwrap_err();
            assert!(cancelled.is_user_cancelled());
            assert_eq!(cancelled.provider_code(), Some("-98"));

            let unnamed = Driver::verify(
                &driver,
                &VerifyRequest::new("ref-1", Callback::from_pairs([("ref_num", "ref-1")])),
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
                let _http = client::fake().with(VERIFY, answer);
                let error = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();
                assert!(error.is_uncertain(), "{error}");
                assert_eq!(error.transaction_id(), Some("ref-1"));
            }
            for answer in outage() {
                let _http = client::fake().with(CREATE, answer);
                let error = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Transient, "{error}");
            }
            let _http = client::fake().with(VERIFY, client::response().json(json!({})));
            assert_eq!(
                Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err()
                    .kind(),
                ErrorKind::Uncertain
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_names_the_payment_by_its_reference() {
        with_env(vars(), || async {
            let driver = driver().await;

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("ref_num", "ref-1")]))
                    .unwrap(),
                "ref-1"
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
            "MULTIPAY_PAYSTAR_GATEWAY_ID",
            "MULTIPAY_PAYSTAR_SIGN_KEY",
            "MULTIPAY_PAYSTAR_CALLBACK_URL",
        ];
        for missing in names {
            let vars: Vec<(String, String)> = vars()
                .into_iter()
                .filter(|(name, _)| name != missing)
                .collect();
            with_env(vars, || async {
                let error = Paystar::new(
                    laravel::config().section::<PaystarConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{missing}");
                assert!(error.message().contains(missing), "{error}");
                assert_eq!(error.gateway(), Some("paystar"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn a_paid_amount_that_differs_from_the_invoice_is_refused() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                VERIFY,
                client::response().json(json!({ "status": 1, "data": { "price": 90_000 } })),
            );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
        })
        .await;
    }

    #[test]
    fn a_status_is_translated_as_the_php_driver_translates_it() {
        assert_eq!(translated(-99), "خطای سامانه");
        assert_eq!(translated(-16), "موجودی کیف پول کارمزد درگاه کافی نیست");
    }

    #[tokio::test]
    async fn an_unauthenticated_gateway_is_an_auth_failure() {
        with_env(vars(), || async {
            let answer = json!({
                "status": "unauthenticated",
                "message": "gateway id invalid",
                "data": [],
            });
            let _http = client::fake().with(CREATE, client::response().json(answer.clone()));
            let purchase = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(purchase.kind(), ErrorKind::AuthFailed);
            assert_eq!(purchase.provider_code(), Some("unauthenticated"));
            assert_eq!(purchase.message(), "gateway id invalid");

            let _http = client::fake().with(VERIFY, client::response().json(answer));
            let verify = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(verify.kind(), ErrorKind::AuthFailed);
            assert_eq!(verify.provider_code(), Some("unauthenticated"));
            assert_eq!(verify.transaction_id(), Some("ref-1"));
        })
        .await;
    }

    #[tokio::test]
    async fn debug_never_shows_the_sign_key() {
        with_env(vars(), || async {
            assert!(!format!("{:?}", driver().await).contains("s3cr3t"));
        })
        .await;
    }
}
