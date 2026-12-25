//! The `rayanpay` gateway driver: Rayanpay's internet payment gateway over the Mellat channel.
//!
//! It ports what Shetabit Multipay's `Rayanpay` driver does: an access token for the account, a
//! payment started with a reference number the gateway reports under its own id, a payment page
//! the browser posts the bank's `RefId` to, and a verify that hands the bank's answer back to
//! the gateway to parse. The token is kept in memory until the gateway stops taking it.
//!
//! A payment's id is the application's own reference, which the callback address repeats as
//! `referenceId`.

use std::fmt;
use std::time::Duration;

use laravel::http::client;
use serde_json::{Value, json};

use crate::Settings;
use crate::config::RayanpayConfig;
use crate::drivers::support::{self, Stakes, TokenCache};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::secret::Secret;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// Where the gateway issues an access token, as the PHP config's `apiTokenUrl` names it.
const TOKEN: &str = "https://pms.rayanpay.com/api/v1/auth/token/generate";

/// Where a payment starts, as `apiPayStart` names it.
const START: &str = "https://pms.rayanpay.com/api/v1/ipg/payment/start";

/// Where the bank's answer is parsed, as `apiPayVerify` names it.
const PARSE: &str = "https://pms.rayanpay.com/api/v1/ipg/payment/response/parse";

/// The bank's page the buyer's payment is posted to, as `apiPurchaseUrl` names it.
const PAY: &str = "https://bpm.shaparak.ir/pgwchannel/startpay.mellat";

/// The smallest amount the gateway takes, in rials.
const MINIMUM_RIAL: i64 = 10_000;

// ponytail: the gateway's token lifetime isn't known; fifteen minutes is assumed, and a `401`
// drops the token sooner.
const TOKEN_LIFETIME: Duration = Duration::from_secs(15 * 60);

/// The HTTP status the gateway answers a payment of unknown state with.
const UNKNOWN_STATUS: u16 = 600;

/// Rayanpay's payment gateway.
pub struct Rayanpay {
    config: RayanpayConfig,
    timeout: Duration,
    tokens: TokenCache,
}

impl Rayanpay {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "rayanpay";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails when a credential or the callback address is missing, naming the variable that
    /// should hold it.
    pub fn new(config: RayanpayConfig, settings: &Settings) -> Result<Self> {
        required(config.username.as_deref(), "MULTIPAY_RAYANPAY_USERNAME")?;
        required(config.client_id.as_deref(), "MULTIPAY_RAYANPAY_CLIENT_ID")?;
        required_secret(&config.password, "MULTIPAY_RAYANPAY_PASSWORD")?;
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_RAYANPAY_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
            tokens: TokenCache::new(),
        })
    }

    /// The gateway's access token, kept until it runs out or the gateway stops taking it.
    async fn token(&self, stage: Stage) -> Result<String> {
        self.tokens
            .token(async {
                let request = http::client()
                    .post(TOKEN)
                    .json(json!({
                        "clientId": self.config.client_id.as_deref().unwrap_or_default(),
                        "userName": self.config.username.as_deref().unwrap_or_default(),
                        "password": self.config.password.as_ref().map_or("", Secret::expose),
                    }))
                    .timeout(self.timeout);
                let response =
                    support::send(Self::NAME, stage, Stakes::MovesNothing, request).await?;
                let body = String::from_utf8_lossy(response.bytes());
                let body = body.trim();

                // ponytail: the gateway's answer isn't documented here; a JSON object naming the
                // token is read, and anything else is taken as the token itself, as the PHP
                // driver sends the whole body.
                let answer = serde_json::from_str::<Value>(body).ok();
                let lifetime = answer
                    .as_ref()
                    .and_then(|answer| support::integer_of(answer, &["expires_in", "expiresIn"]))
                    .filter(|seconds| *seconds > 0)
                    .map_or(TOKEN_LIFETIME, |seconds| {
                        Duration::from_secs(seconds.unsigned_abs())
                    });
                let token = match &answer {
                    Some(Value::String(token)) => Some(token.trim().to_owned()),
                    Some(answer) => {
                        support::text_of(answer, &["accessToken", "access_token", "token"])
                            .or_else(|| {
                                support::field(answer, &["data", "result"]).and_then(|nested| {
                                    support::text_of(
                                        nested,
                                        &["accessToken", "access_token", "token"],
                                    )
                                })
                            })
                            .map(|token| token.trim().to_owned())
                    }
                    None => Some(body.to_owned()),
                }
                .filter(|token| !token.is_empty());

                token.map(|token| (token, lifetime)).ok_or_else(|| {
                    Error::new(
                        ErrorKind::AuthFailed,
                        stage,
                        "the gateway's sign-in answer names no access token",
                    )
                    .with_gateway(Self::NAME)
                })
            })
            .await
    }

    /// Send a request with the access token and read its answer. When the gateway stops taking
    /// the token, it's dropped and the request goes out once more under a new one.
    async fn call<F>(&self, stage: Stage, stakes: Stakes, request: F) -> Result<Value>
    where
        F: Fn() -> client::PendingRequest,
    {
        for attempt in 0..2 {
            let token = self.token(stage).await?;
            match support::json_request(
                Self::NAME,
                stage,
                stakes,
                request()
                    .header("Authorization", format!("Bearer {token}"))
                    .timeout(self.timeout),
            )
            .await
            {
                Ok(answer) => return Ok(answer),
                Err(error) if error.http_status() == Some(401) && attempt == 0 => {
                    self.tokens.forget();
                }
                Err(error) => return Err(refused(stage, error)),
            }
        }

        Err(refused(
            stage,
            Error::new(
                ErrorKind::AuthFailed,
                stage,
                "the gateway stopped taking the access token",
            )
            .with_gateway(Self::NAME),
        ))
    }
}

impl Driver for Rayanpay {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("referenceId")
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `referenceId`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let rial = invoice.check()?.to_rial()?;
            if rial.minor() <= MINIMUM_RIAL {
                return Err(Error::validation(
                    Stage::Purchase,
                    "the gateway takes more than 10,000 rials",
                )
                .with_gateway(Self::NAME));
            }
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_RAYANPAY_CALLBACK_URL",
            )?;
            // The PHP driver sends `hexdec(uniqid())`; this crate keeps the application's own
            // reference (or a uuid) as a string.
            let reference = invoice
                .transaction_id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let price = rial.minor().to_string();
            let mobile = mobile(invoice).ok_or_else(|| {
                Error::validation(
                    Stage::Purchase,
                    "the gateway needs the buyer's mobile number as an invoice detail",
                )
                .with_gateway(Self::NAME)
            })?;
            // The gateway takes a mobile number only as `98912…` or `912…`, as the PHP driver
            // checks it; any other number is sent empty.
            let mobile = if mobile_format(mobile) { mobile } else { "" };
            // The gateway sends the buyer back with nothing, so the reference rides on the
            // callback address.
            let callback = http::url_with_query(
                callback,
                &[
                    ("referenceId", reference.as_str()),
                    ("price", price.as_str()),
                    ("mobile", mobile),
                ],
            )
            .map_err(|error| error.with_gateway(Self::NAME))?;

            let answer = self
                .call(Stage::Purchase, Stakes::MovesNothing, || {
                    http::client().post(START).json(json!({
                        "referenceId": reference,
                        "amount": rial.minor(),
                        "msisdn": mobile,
                        "gatewayId": 100,
                        "callbackUrl": callback,
                        "gateSwitchingAllowed": true,
                    }))
                })
                .await?;
            let form = support::text_of(&answer, &["bankRedirectHtml"]).ok_or_else(|| {
                Error::new(
                    ErrorKind::Transient,
                    Stage::Purchase,
                    "the gateway's answer names no payment form",
                )
                .with_gateway(Self::NAME)
            })?;
            let reference_id = form_input(&form, "RefId")
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Transient,
                        Stage::Purchase,
                        "the gateway's payment form names no `RefId`",
                    )
                    .with_gateway(Self::NAME)
                })?;

            Ok(PurchaseResult {
                transaction_id: reference,
                action: PaymentAction::PostForm {
                    url: PAY.to_owned(),
                    fields: vec![
                        ("x_GateChanged".to_owned(), "0".to_owned()),
                        ("RefId".to_owned(), reference_id),
                    ],
                    cancel_url: None,
                },
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let stored = request.transaction_id.trim();
            let callback_reference = request
                .callback
                .get("referenceId")
                .map(str::trim)
                .unwrap_or_default();
            let transaction = if stored.is_empty() {
                callback_reference
            } else {
                stored
            };
            if transaction.is_empty() {
                return Err(Error::validation(
                    Stage::Callback,
                    "the callback names no `referenceId`",
                )
                .with_gateway(Self::NAME));
            }
            if !callback_reference.is_empty() && callback_reference != transaction {
                return Err(Error::validation(
                    Stage::Callback,
                    "the callback names another payment than the one being confirmed",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(transaction));
            }
            // The bank's answer to the buyer's payment is what the gateway parses.
            if let Some(error) = bank_refusal(&request.callback) {
                return Err(error.with_transaction_id(transaction));
            }
            let content =
                serde_urlencoded::to_string(request.callback.params()).unwrap_or_default();
            let answer = self
                .call(Stage::Verify, Stakes::MovesMoney, || {
                    http::client().post(PARSE).json(json!({
                        // The PHP driver casts this to an integer; this crate's reference is a
                        // string, as it was sent at purchase.
                        "referenceId": transaction,
                        "header": "",
                        "content": content,
                    }))
                })
                .await
                .map_err(|error| error.with_transaction_id(transaction))?;
            let payment_id = support::text_of(&answer, &["paymentId"])
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Uncertain,
                        Stage::Verify,
                        "the gateway's answer names no payment",
                    )
                    .with_gateway(Self::NAME)
                    .with_transaction_id(transaction)
                })?;

            let mut receipt = Receipt::new(transaction);
            receipt.reference_id = Some(payment_id.into_owned());
            receipt.card_pan_masked = support::text_of(&answer, &["cardNumber", "cardPan"])
                .filter(|pan| !pan.is_empty())
                .map(|pan| pan.into_owned());
            for name in ["paymentId", "hashedBankCardNumber", "endDate"] {
                if let Some(value) = answer.get(name).filter(|value| !value.is_null()) {
                    receipt.details.insert(name.to_owned(), value.clone());
                }
            }
            receipt.amount = support::paid(
                Self::NAME,
                request,
                support::integer_of(&answer, &["amount"]),
            )?;

            Ok(receipt)
        })
    }
}

/// The buyer's mobile number, the invoice's `phone` before its `mobile`, as the PHP driver reads it.
fn mobile(invoice: &Invoice) -> Option<&str> {
    match support::detail(invoice, &["phone", "mobile"])? {
        Value::String(number) => Some(number.trim()).filter(|number| !number.is_empty()),
        _ => None,
    }
}

/// Whether the gateway takes the number: `9121234567` or `989121234567`.
fn mobile_format(number: &str) -> bool {
    number.bytes().all(|byte| byte.is_ascii_digit())
        && (number.len() == 10 && number.starts_with('9')
            || number.len() == 12 && number.starts_with("989"))
}

/// The refusal the bank's answer names, when it names one.
fn bank_refusal(callback: &Callback) -> Option<Error> {
    match callback.get("ResCode").map(str::trim) {
        None | Some("" | "0" | "00") => None,
        Some(code @ "17") => Some(
            Error::new(
                ErrorKind::UserCancelled,
                Stage::Verify,
                "the buyer gave up at the gateway",
            )
            .with_gateway(Rayanpay::NAME)
            .with_provider_code(code),
        ),
        Some(code) => Some(
            Error::new(
                ErrorKind::Refused,
                Stage::Verify,
                format!("the bank refused the payment (`ResCode` {code})"),
            )
            .with_gateway(Rayanpay::NAME)
            .with_provider_code(code),
        ),
    }
}

/// A failed answer, with the gateway's status as its code; a payment of unknown state is
/// unknown rather than failed when money may have moved.
fn refused(stage: Stage, mut error: Error) -> Error {
    if let Some(status) = error.http_status() {
        match status {
            UNKNOWN_STATUS => {
                error = Error::new(
                    if stage.moves_money() {
                        ErrorKind::Uncertain
                    } else {
                        ErrorKind::Transient
                    },
                    stage,
                    "the gateway says the payment's state is unknown",
                )
                .with_gateway(Rayanpay::NAME)
                .with_http_status(status);
            }
            // The gateway reports a declined or missing payment with 6xx codes, which the shared
            // HTTP classification would otherwise read as a server outage.
            601 | 602 | 608 | 609 => {
                let message = match status {
                    601 => "the gateway says the payment failed",
                    602 => "the gateway found no payment to confirm",
                    608 => "the gateway found no payment rules",
                    _ => "the gateway says the payment's state is invalid",
                };
                error = Error::new(ErrorKind::Refused, stage, message)
                    .with_gateway(Rayanpay::NAME)
                    .with_http_status(status);
            }
            _ => {}
        }
        if error.provider_code().is_none() {
            error = error.with_provider_code(status.to_string());
        }
    }
    error
}

/// The value of the input named `name` in an HTML form, as the bank's payment page carries it.
fn form_input(html: &str, name: &str) -> Option<String> {
    let mut rest = html;
    while let Some(open) = rest.find('<') {
        let close = open + rest[open..].find('>')?;
        let tag = rest[open + 1..close].trim();
        rest = &rest[close + 1..];

        let (word, attributes) = tag.split_at(5.min(tag.len()));
        if !word.eq_ignore_ascii_case("input") {
            continue;
        }
        let mut wanted = false;
        let mut attributes = attributes.trim_start();
        while let Some(eq) = attributes.find('=') {
            let key = attributes[..eq].trim();
            let value = attributes[eq + 1..].trim_start();
            let quote = value.chars().next().filter(|c| matches!(c, '"' | '\''));
            let end = match quote {
                Some(quote) => value[1..].find(quote).map(|end| end + 2),
                None => Some(value.find(char::is_whitespace).unwrap_or(value.len())),
            }?;
            let (value, after) = value.split_at(end);

            match key.to_ascii_lowercase().as_str() {
                "name" => wanted = value.trim_matches(['"', '\'']) == name,
                "value" if wanted => return Some(unescape(value.trim_matches(['"', '\'']))),
                _ => {}
            }
            attributes = after.trim_start();
        }
    }
    None
}

/// The HTML entities a form value may carry.
fn unescape(value: &str) -> String {
    value
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

/// A setting that has to be set, or an error naming the variable that should hold it.
fn required(value: Option<&str>, variable: &str) -> Result<()> {
    value
        .filter(|value| !value.trim().is_empty())
        .map(|_| ())
        .ok_or_else(|| missing(variable))
}

/// A credential that has to be set, or an error naming the variable that should hold it.
fn required_secret(secret: &Option<Secret>, variable: &str) -> Result<()> {
    secret
        .as_ref()
        .filter(|secret| !secret.is_empty())
        .map(|_| ())
        .ok_or_else(|| missing(variable))
}

fn missing(variable: &str) -> Error {
    Error::config(format!(
        "`{variable}` is unset, so the gateway can't sign in"
    ))
    .with_gateway(Rayanpay::NAME)
}

impl fmt::Debug for Rayanpay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Rayanpay")
            .field("username", &self.config.username)
            .field("client_id", &self.config.client_id)
            .field("callback_url", &self.config.callback_url)
            .field("timeout", &self.timeout)
            .field("tokens", &self.tokens)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::testing::{settings, with_env};
    use crate::money::{Currency, Money};

    const STARTED: &str = "<form method=\"post\" action=\"https://bpm.shaparak.ir/pgwchannel/startpay.mellat\"><input type=\"hidden\" name=\"x_GateChanged\" value=\"0\"><input type='hidden' name='RefId' value='123456789'></form>";

    fn vars() -> Vec<(String, String)> {
        [
            ("MULTIPAY_RAYANPAY_USERNAME", "u"),
            ("MULTIPAY_RAYANPAY_CLIENT_ID", "client-1"),
            ("MULTIPAY_RAYANPAY_PASSWORD", "p"),
            (
                "MULTIPAY_RAYANPAY_CALLBACK_URL",
                "https://shop.test/callback",
            ),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
    }

    fn token_answer() -> Value {
        json!({ "access_token": "tok", "token_type": "Bearer", "expires_in": 900 })
    }

    fn start_answer() -> Value {
        json!({ "bankRedirectHtml": STARTED })
    }

    fn parsed_answer() -> Value {
        json!({
            "paymentId": "pay-1",
            "hashedBankCardNumber": "ABC123=",
            "endDate": "2026-01-01 10:00:00",
            "amount": 100_000,
        })
    }

    async fn driver() -> Rayanpay {
        Rayanpay::new(
            laravel::config().section::<RayanpayConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(10_000, Currency::Irt))
            .transaction_id("order-1")
            .detail("mobile", "989121234567")
    }

    fn paid_callback() -> Callback {
        Callback::from_pairs([
            ("referenceId", "order-1"),
            ("ResCode", "0"),
            ("RefId", "123456789"),
        ])
    }

    fn verify_request() -> VerifyRequest {
        VerifyRequest::new("order-1", paid_callback()).with_invoice(invoice())
    }

    fn outage() -> Vec<client::FakeHandler> {
        [
            client::FakeHandler::from(client::response().status(500)),
            client::failed_connection(),
        ]
        .into()
    }

    fn sent(http: &client::HttpFake, url: &str) -> usize {
        http.sent()
            .iter()
            .filter(|request| request.url() == url)
            .count()
    }

    #[tokio::test]
    async fn a_purchase_signs_in_then_starts_a_payment_over_the_bank_form() {
        with_env(vars(), || async {
            let http = client::fake()
                .with(TOKEN, client::response().json(token_answer()))
                .with(START, client::response().json(start_answer()));
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "order-1");
            assert_eq!(
                purchase.action,
                PaymentAction::PostForm {
                    url: PAY.to_owned(),
                    fields: vec![
                        ("x_GateChanged".to_owned(), "0".to_owned()),
                        ("RefId".to_owned(), "123456789".to_owned()),
                    ],
                    cancel_url: None,
                }
            );
            http.assert_sent(|request| {
                request.url() == TOKEN
                    && request.json::<Value>().unwrap()
                        == json!({ "clientId": "client-1", "userName": "u", "password": "p" })
                    && request.header("authorization").is_none()
            });
            http.assert_sent(|request| {
                request.url() == START
                    && request.header("authorization") == Some("Bearer tok")
                    && request.json::<Value>().unwrap()
                        == json!({
                            "referenceId": "order-1",
                            "amount": 100_000,
                            "msisdn": "989121234567",
                            "gatewayId": 100,
                            "callbackUrl": "https://shop.test/callback?referenceId=order-1&price=100000&mobile=989121234567",
                            "gateSwitchingAllowed": true,
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_local_mobile_number_is_sent_empty_and_a_small_amount_is_refused() {
        with_env(vars(), || async {
            let http = client::fake()
                .with(TOKEN, client::response().json(token_answer()))
                .with(START, client::response().json(start_answer()));
            let local = invoice().detail("mobile", "09121234567");
            let purchase = Driver::purchase(&driver().await, &local).await.unwrap();

            assert_eq!(purchase.transaction_id, "order-1");
            http.assert_sent(|request| {
                request.url() == START
                    && request.json::<Value>().unwrap()["msisdn"] == json!("")
                    && request.json::<Value>().unwrap()["callbackUrl"]
                        == json!(
                            "https://shop.test/callback?referenceId=order-1&price=100000&mobile="
                        )
            });
            let small = Driver::purchase(
                &driver().await,
                &Invoice::new().amount(Money::from_minor(9_000, Currency::Irr)),
            )
            .await
            .unwrap_err();
            assert_eq!(small.kind(), ErrorKind::Validation);
        })
        .await;
    }

    #[tokio::test]
    async fn a_purchase_without_a_mobile_number_is_refused_before_anything_is_sent() {
        with_env(vars(), || async {
            let http = client::fake()
                .with(TOKEN, client::response().json(token_answer()))
                .with(START, client::response().json(start_answer()));
            let error = Driver::purchase(
                &driver().await,
                &Invoice::new().amount(Money::from_minor(10_000, Currency::Irt)),
            )
            .await
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Purchase);
            assert_eq!(error.gateway(), Some("rayanpay"));
            http.assert_nothing_sent();

            // `phone` wins over `mobile`, as the PHP driver reads them.
            let both = invoice()
                .detail("mobile", "989121234567")
                .detail("phone", "09121234567");
            Driver::purchase(&driver().await, &both).await.unwrap();
            http.assert_sent(|request| {
                request.url() == START && request.json::<Value>().unwrap()["msisdn"] == json!("")
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_start_that_names_no_form_or_no_ref_id_is_retryable() {
        with_env(vars(), || async {
            for answer in [
                json!({}),
                json!({ "bankRedirectHtml": "<input name='RefId'>" }),
            ] {
                let _http = client::fake()
                    .with(TOKEN, client::response().json(token_answer()))
                    .with(START, client::response().json(answer.clone()));
                let error = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Transient, "{answer}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_verified_payment_reports_the_gateway_payment() {
        with_env(vars(), || async {
            let http = client::fake()
                .with(TOKEN, client::response().json(token_answer()))
                .with(PARSE, client::response().json(parsed_answer()));
            let receipt = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap();

            assert_eq!(receipt.transaction_id, "order-1");
            assert_eq!(receipt.reference_id.as_deref(), Some("pay-1"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(100_000, Currency::Irr))
            );
            assert_eq!(receipt.get_detail("paymentId"), Some(&json!("pay-1")));
            assert_eq!(
                receipt.get_detail("endDate"),
                Some(&json!("2026-01-01 10:00:00"))
            );
            http.assert_sent(|request| {
                request.url() == PARSE
                    && request.header("authorization") == Some("Bearer tok")
                    && request.json::<Value>().unwrap()
                        == json!({
                            "referenceId": "order-1",
                            "header": "",
                            "content": "RefId=123456789&ResCode=0&referenceId=order-1",
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_refused_payment_reports_the_gateway_status() {
        with_env(vars(), || async {
            for (status, kind) in [
                (404, ErrorKind::Refused),
                (600, ErrorKind::Uncertain),
                (601, ErrorKind::Refused),
                (602, ErrorKind::Refused),
                (608, ErrorKind::Refused),
                (609, ErrorKind::Refused),
                (401, ErrorKind::AuthFailed),
            ] {
                let _http = client::fake()
                    .with(TOKEN, client::response().json(token_answer()))
                    .with(PARSE, client::response().status(status));
                let error = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();
                assert_eq!(error.kind(), kind, "{status}");
                assert_eq!(error.provider_code(), Some(status.to_string()).as_deref());
                assert_eq!(error.transaction_id(), Some("order-1"));
            }
            for (status, kind) in [
                (400, ErrorKind::Refused),
                (401, ErrorKind::AuthFailed),
                (601, ErrorKind::Refused),
            ] {
                let _http = client::fake()
                    .with(TOKEN, client::response().json(token_answer()))
                    .with(START, client::response().status(status));
                let error = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();
                assert_eq!(error.kind(), kind, "{status}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_the_bank_refused_means_the_buyer_gave_up_or_was_refused() {
        with_env(vars(), || async {
            let driver = driver().await;
            for (code, kind) in [("17", ErrorKind::UserCancelled), ("51", ErrorKind::Refused)] {
                let callback =
                    Callback::from_pairs([("referenceId", "order-1"), ("ResCode", code)]);
                let error = Driver::verify(
                    &driver,
                    &VerifyRequest::new("order-1", callback).with_invoice(invoice()),
                )
                .await
                .unwrap_err();
                assert_eq!(error.kind(), kind);
                assert_eq!(error.provider_code(), Some(code));
                assert_eq!(error.stage(), Stage::Verify);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_verify_answer_is_uncertain_and_a_lost_purchase_is_transient() {
        with_env(vars(), || async {
            for answer in outage() {
                let _http = client::fake()
                    .with(TOKEN, client::response().json(token_answer()))
                    .with(PARSE, answer);
                let error = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();
                assert!(error.is_uncertain(), "{error}");
                assert_eq!(error.transaction_id(), Some("order-1"));
            }
            for answer in outage() {
                let _http = client::fake()
                    .with(TOKEN, client::response().json(token_answer()))
                    .with(START, answer);
                let error = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Transient, "{error}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_parse_that_names_no_payment_leaves_the_outcome_unknown() {
        with_env(vars(), || async {
            let _http = client::fake()
                .with(TOKEN, client::response().json(token_answer()))
                .with(
                    PARSE,
                    client::response().json(json!({ "status": "FAILED" })),
                );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert!(error.is_uncertain());
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_names_the_payment_by_its_reference() {
        with_env(vars(), || async {
            let driver = driver().await;

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_query(
                        "?referenceId=order-1&price=100000"
                    ))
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

            let http = client::fake().with(TOKEN, client::response().json(token_answer()));
            let mismatch = Driver::verify(
                &driver,
                &VerifyRequest::new(
                    "order-1",
                    Callback::from_pairs([("referenceId", "order-2"), ("ResCode", "0")]),
                ),
            )
            .await
            .unwrap_err();
            assert_eq!(mismatch.kind(), ErrorKind::Validation);
            assert_eq!(mismatch.stage(), Stage::Callback);
            assert_eq!(mismatch.transaction_id(), Some("order-1"));
            http.assert_nothing_sent();
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_setting_is_named() {
        let names = [
            "MULTIPAY_RAYANPAY_USERNAME",
            "MULTIPAY_RAYANPAY_CLIENT_ID",
            "MULTIPAY_RAYANPAY_PASSWORD",
            "MULTIPAY_RAYANPAY_CALLBACK_URL",
        ];
        for missing in names {
            let vars: Vec<(String, String)> = vars()
                .into_iter()
                .filter(|(name, _)| name != missing)
                .collect();
            with_env(vars, || async {
                let error = Rayanpay::new(
                    laravel::config().section::<RayanpayConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{missing}");
                assert!(error.message().contains(missing), "{error}");
                assert_eq!(error.gateway(), Some("rayanpay"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn a_token_is_asked_for_once_until_the_gateway_stops_taking_it() {
        with_env(vars(), || async {
            let http = client::fake()
                .with(
                    TOKEN,
                    client::response().json(json!({ "access_token": "hidden-token" })),
                )
                .with(
                    PARSE,
                    client::sequence()
                        .push(client::response().status(401))
                        .push(parsed_answer()),
                )
                .with(START, client::response().json(start_answer()));
            let driver = driver().await;

            Driver::purchase(&driver, &invoice()).await.unwrap();
            Driver::purchase(&driver, &invoice()).await.unwrap();
            assert_eq!(sent(&http, TOKEN), 1, "the kept token is reused");

            Driver::verify(&driver, &verify_request()).await.unwrap();
            assert_eq!(sent(&http, TOKEN), 2, "a rejected token is asked for again");
            assert_eq!(sent(&http, PARSE), 2);
            let shown = format!("{driver:?}");
            assert!(!shown.contains("\"p\""), "{shown}");
            assert!(!shown.contains("hidden-token"), "{shown}");
        })
        .await;
    }

    #[tokio::test]
    async fn a_bare_token_body_and_a_failed_sign_in() {
        with_env(vars(), || async {
            for (answer, token) in [
                (client::response().body("bare-token"), "bare-token"),
                (client::response().json(json!("json-token")), "json-token"),
                (
                    client::response().json(json!({ "data": { "accessToken": "nested-token" } })),
                    "nested-token",
                ),
            ] {
                let http = client::fake()
                    .with(TOKEN, answer)
                    .with(START, client::response().json(start_answer()));
                Driver::purchase(&driver().await, &invoice()).await.unwrap();
                let expected = format!("Bearer {token}");
                http.assert_sent(|request| {
                    request.url() == START
                        && request.header("authorization") == Some(expected.as_str())
                });
            }

            let _http =
                client::fake().with("pms.rayanpay.ir/*", client::response().json(json!({})));
            let error = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AuthFailed);
        })
        .await;
    }

    #[tokio::test]
    async fn a_form_is_read_by_its_input_name_and_its_entities_are_undone() {
        assert_eq!(
            form_input(r#"<div>&lt;</div><INPUT type=hidden NAME = 'RefId' value="a&amp;b&#39;c"><input name="RefId" value="later">"#, "RefId").as_deref(),
            Some("a&b'c")
        );
        assert_eq!(form_input("<input name='Other' value='x'>", "RefId"), None);
        assert_eq!(form_input("<input name='RefId' value>", "RefId"), None);
        assert_eq!(
            form_input("<input name='RefId' value=abc />", "RefId").as_deref(),
            Some("abc")
        );
    }

    #[tokio::test]
    async fn debug_never_shows_the_password() {
        with_env(vars(), || async {
            let shown = format!("{:?}", driver().await);
            assert!(!shown.contains("\"p\""));
            assert!(shown.contains("username"));
        })
        .await;
    }
}
