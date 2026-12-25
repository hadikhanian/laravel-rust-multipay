//! The `pasargad` gateway driver (Bank Pasargad's Shaparak gateway).
//!
//! It ports what Shetabit Multipay's `Pasargad` driver does on disk: a bearer token asked for with
//! the account's username and password, a purchase that answers with the page the buyer goes to,
//! and a verify that reads the payment first (`payment-inquiry`) and then confirms it
//! (`confirm-transactions`). Amounts travel in rials.
//!
//! A payment's id is the invoice number the driver sent, which the callback repeats as `invoiceId`.
//! The token is kept in memory until the gateway stops accepting it.

use std::fmt;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use serde_json::{Value, json};

use crate::Settings;
use crate::config::PasargadConfig;
use crate::drivers::support::{self, Stakes, TokenCache};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::secret::Secret;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// The gateway's API host, as the PHP config's `baseUrl` names it.
const API: &str = "https://pep.shaparak.ir/dorsa1";

/// The service code of a purchase.
const PURCHASE: u8 = 8;

/// What the gateway says about an inquiry status and service error, as the PHP driver words it
/// and the official error list names them.
const STATUS_MESSAGES: [(i64, &str); 13] = [
    (2, "وضعیت تراکنش نامشخص است"),
    (13_005, "عدم امکان دسترسی موقت به سرور پرداخت بانک"),
    (13_016, "تراکنشی یافت نشد"),
    (13_018, "تراکنشی یافت نشد"),
    (13_021, "پرداخت از پیش لغو شده است"),
    (13_022, "تراکنش پرداخت نشده است"),
    (13_025, "تراکنش ناموفق است"),
    (13_029, "تراکنش موفق و تایید شده است"),
    (13_030, "تراکنش تایید شده و ناموفق است"),
    (13_031, "تراکنش منتظر تایید است"),
    (13_033, "تراکنش اصلاحیه شده است"),
    (13_034, "تاییدیه موفق ارسال شده است"),
    (13_045, "دارنده کارت تراکنش را لغو کرد"),
];

/// How long a sign-in token is kept when it doesn't say when it expires: the service's default.
const TOKEN_LIFETIME: Duration = Duration::from_secs(600);

/// The time zone the gateway reads an invoice date in.
const TEHRAN: &str = "Asia/Tehran";

/// Bank Pasargad's gateway.
pub struct Pasargad {
    config: PasargadConfig,
    timeout: Duration,
    tokens: TokenCache,
}

impl Pasargad {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "pasargad";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails when a credential or the callback address is missing, naming the variable that
    /// should hold it.
    pub fn new(config: PasargadConfig, settings: &Settings) -> Result<Self> {
        required(config.username.as_deref(), "MULTIPAY_PASARGAD_USERNAME")?;
        secret(config.password.as_ref(), "MULTIPAY_PASARGAD_PASSWORD")?;
        required(
            config.terminal_code.as_deref(),
            "MULTIPAY_PASARGAD_TERMINAL_CODE",
        )?;
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_PASARGAD_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
            tokens: TokenCache::new(),
        })
    }

    /// The gateway's bearer token, kept until the gateway rejects it.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::AuthFailed`] error when the gateway answers the sign-in with an
    /// error or without a token.
    async fn token(&self, stage: Stage) -> Result<String> {
        self.tokens
            .token(async {
                let answer = support::json_request(
                    Self::NAME,
                    stage,
                    Stakes::MovesNothing,
                    http::client()
                        .post(format!("{API}/token/getToken"))
                        .json(json!({
                            "username": self.config.username.as_deref().unwrap_or_default().trim(),
                            "password": self.config.password.as_ref().map_or("", |secret| secret.expose()),
                        }))
                        .timeout(self.timeout),
                )
                .await?;
                let code = support::integer_of(&answer, &["resultCode"]);
                let failed = code != Some(0);
                let token = if failed {
                    None
                } else {
                    support::text_of(&answer, &["token"])
                        .map(|token| token.trim().to_owned())
                        .filter(|token| !token.is_empty())
                };
                let token = token.ok_or_else(|| {
                    Error::new(
                        ErrorKind::AuthFailed,
                        stage,
                        if failed {
                            support::text_of(&answer, &["resultMsg"])
                                .map(|message| http::summarize(&message))
                                .unwrap_or_else(|| "Pasargad refused the sign-in".to_owned())
                        } else {
                            "the gateway's sign-in answer names no token".to_owned()
                        },
                    )
                    .with_gateway(Self::NAME)
                    .with_provider_code(code.unwrap_or(0).to_string())
                })?;
                let lifetime = token_lifetime(&token, laravel::now().timestamp().as_second());

                Ok((token, lifetime))
            })
            .await
    }

    /// Send a request with the bearer token and read its answer, refusing a business error the
    /// gateway reports on an otherwise successful answer. An authentication error drops the kept
    /// token.
    async fn answer(
        &self,
        stage: Stage,
        stakes: Stakes,
        path: &str,
        body: Value,
        transaction: &str,
    ) -> Result<Value> {
        let token = self.token(stage).await?;
        let answer = support::json_request(
            Self::NAME,
            stage,
            stakes,
            http::client()
                .post(format!("{API}{path}"))
                .header("Content-Type", "application/json")
                .header("Authorization", format!("Bearer {token}"))
                .json(&body)
                .timeout(self.timeout),
        )
        .await
        .map_err(|error| {
            if error.kind() == ErrorKind::AuthFailed {
                self.tokens.forget();
            }
            error.with_transaction_id(transaction)
        })?;
        let Some(code) = support::integer_of(&answer, &["resultCode"]) else {
            return Err(Error::new(
                if matches!(stakes, Stakes::MovesMoney) && stage.moves_money() {
                    ErrorKind::Uncertain
                } else {
                    ErrorKind::Transient
                },
                stage,
                "the gateway's answer carries no `resultCode`",
            )
            .with_gateway(Self::NAME)
            .with_transaction_id(transaction));
        };
        if code != 0 {
            if kind_for(code, stage) == ErrorKind::AuthFailed {
                self.tokens.forget();
            }
            return Err(refusal(stage, code, &answer, transaction));
        }

        Ok(answer)
    }
}

/// The invoice number a payment is asked by: the invoice's own id, or a fresh numeric one.
fn invoice_number(invoice: &Invoice) -> String {
    invoice
        .transaction_id
        .as_deref()
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| (uuid::Uuid::new_v4().as_u128() % 1_000_000_000_000).to_string())
}

/// The invoice's date as the gateway reads it: the invoice's `date` detail, or now in Tehran
/// as `Y/m/d H:i:s` spells it.
fn invoice_date(invoice: &Invoice) -> String {
    support::detail(invoice, &["date"])
        .and_then(support::text)
        .map(|date| date.trim().to_owned())
        .filter(|date| !date.is_empty())
        .unwrap_or_else(|| {
            laravel::now()
                .in_tz(TEHRAN)
                .unwrap_or_else(|_| laravel::now())
                .strftime("%Y/%m/%d %H:%M:%S")
                .to_string()
        })
}

/// How long a sign-in token lives: its JWT `exp` when it carries one, and the service's default
/// ten minutes otherwise.
fn token_lifetime(token: &str, now: i64) -> Duration {
    let exp = token.split('.').nth(1).and_then(|payload| {
        let bytes = URL_SAFE_NO_PAD
            .decode(payload)
            .or_else(|_| URL_SAFE.decode(payload))
            .ok()?;
        let claims: Value = serde_json::from_slice(&bytes).ok()?;

        support::integer_of(&claims, &["exp"])
    });

    exp.map_or(TOKEN_LIFETIME, |exp| {
        Duration::from_secs(u64::try_from(exp.saturating_sub(now)).unwrap_or(0))
    })
}

/// Refuse an answer whose `resultCode` isn't zero, with the gateway's code and message.
fn refusal(stage: Stage, code: i64, answer: &Value, transaction: &str) -> Error {
    let message = support::text_of(answer, &["resultMsg"])
        .map(|message| message.trim().to_owned())
        .filter(|message| !message.is_empty())
        .or_else(|| status_message(code).map(str::to_owned))
        .unwrap_or_else(|| format!("Pasargad refused the request with code {code}"));

    Error::new(kind_for(code, stage), stage, http::summarize(&message))
        .with_gateway(Pasargad::NAME)
        .with_provider_code(code.to_string())
        .with_transaction_id(transaction)
}

/// Why the gateway's code says more than a refusal.
fn kind_for(code: i64, stage: Stage) -> ErrorKind {
    match code {
        401 | 13_001 | 13_002 | 13_004 | 13_008 | 13_352 | 13_353 | 13_354 | 13_366 | 13_368
        | 13_407 | 13_427 | 13_429 | 13_430 => ErrorKind::AuthFailed,
        13_005 | 13_084 | 13_085 | 13_087 | 13_090 | 13_091 | 13_096 | 13_097 | 13_319 | 13_329
        | 13_372 => ErrorKind::Transient,
        13_029 | 13_034 | 13_428 => ErrorKind::AlreadyVerified,
        13_021 | 13_045 => ErrorKind::UserCancelled,
        2 if stage == Stage::Verify => ErrorKind::Uncertain,
        2 => ErrorKind::Transient,
        _ => ErrorKind::Refused,
    }
}

/// What the gateway says about an inquiry status, or nothing for a status it doesn't name.
fn status_message(status: i64) -> Option<&'static str> {
    STATUS_MESSAGES
        .iter()
        .find(|(code, _)| *code == status)
        .map(|(_, message)| *message)
}

/// A setting that has to be set, or an error naming the variable that should hold it.
fn required(value: Option<&str>, variable: &str) -> Result<()> {
    value
        .filter(|value| !value.trim().is_empty())
        .map(|_| ())
        .ok_or_else(|| missing(variable))
}

/// A credential that has to be set, or an error naming the variable that should hold it.
fn secret(value: Option<&Secret>, variable: &str) -> Result<()> {
    value
        .filter(|secret| !secret.is_empty())
        .map(|_| ())
        .ok_or_else(|| missing(variable))
}

fn missing(variable: &str) -> Error {
    Error::config(format!(
        "`{variable}` is unset, so the gateway can't be reached"
    ))
    .with_gateway(Pasargad::NAME)
}

impl Driver for Pasargad {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("invoiceId")
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `invoiceId`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let total = invoice
                .check()
                .and_then(|total| total.to_rial())
                .map_err(|error| error.with_gateway(Self::NAME))?;
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_PASARGAD_CALLBACK_URL",
            )?;
            let invoice_number = invoice_number(invoice);
            let answer = self
                .answer(
                    Stage::Purchase,
                    Stakes::MovesNothing,
                    "/api/payment/purchase",
                    json!({
                        "invoice": invoice_number,
                        "invoiceDate": invoice_date(invoice),
                        "amount": total.minor(),
                        "serviceCode": PURCHASE,
                        "serviceType": "PURCHASE",
                        "terminalNumber": self.config.terminal_code.as_deref().unwrap_or_default().trim(),
                        "callbackApi": callback,
                    }),
                    &invoice_number,
                )
                .await?;
            let page = support::text_of(&answer["data"], &["url"])
                .map(|url| url.trim().to_owned())
                .filter(|url| !url.is_empty())
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Transient,
                        Stage::Purchase,
                        "the gateway's answer names no payment page",
                    )
                    .with_gateway(Pasargad::NAME)
                    .with_transaction_id(&invoice_number)
                })?;

            Ok(PurchaseResult {
                transaction_id: invoice_number,
                action: PaymentAction::Redirect(page),
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let stored = request.transaction_id.trim();
            let callback_invoice = request
                .callback
                .get("invoiceId")
                .map(str::trim)
                .unwrap_or_default();
            // The callback's invoice is the payment's own id; the saved one is checked against it.
            let transaction = if stored.is_empty() {
                callback_invoice
            } else {
                stored
            };
            if transaction.is_empty() {
                return Err(Error::validation(
                    Stage::Callback,
                    "the callback names no `invoiceId`",
                )
                .with_gateway(Self::NAME));
            }
            if !callback_invoice.is_empty() && callback_invoice != transaction {
                return Err(Error::validation(
                    Stage::Callback,
                    "the callback's `invoiceId` isn't the one this payment was issued",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(transaction));
            }
            if let Some(status) = request.callback.get("status").map(str::trim) {
                match status.to_ascii_lowercase().as_str() {
                    "cancel" => {
                        return Err(Error::new(
                            ErrorKind::UserCancelled,
                            Stage::Verify,
                            "the buyer cancelled the payment at the gateway",
                        )
                        .with_gateway(Self::NAME)
                        .with_provider_code(status)
                        .with_transaction_id(transaction));
                    }
                    "expire" | "failed" => {
                        return Err(Error::new(
                            ErrorKind::Refused,
                            Stage::Verify,
                            format!("the gateway reported the payment status `{status}`"),
                        )
                        .with_gateway(Self::NAME)
                        .with_provider_code(status)
                        .with_transaction_id(transaction));
                    }
                    _ => {}
                }
            }

            let inquiry = self
                .answer(
                    Stage::Verify,
                    Stakes::MovesNothing,
                    "/api/payment/payment-inquiry",
                    json!({ "invoiceId": transaction }),
                    transaction,
                )
                .await?;
            let details = inquiry.get("data").filter(|data| data.is_object());
            let details = details.ok_or_else(|| {
                Error::new(
                    ErrorKind::Transient,
                    Stage::Verify,
                    "the gateway's inquiry names no payment",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(transaction)
            })?;
            let status = support::integer_of(details, &["status"]).ok_or_else(|| {
                Error::new(
                    ErrorKind::Transient,
                    Stage::Verify,
                    "the gateway's inquiry names no payment status",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(transaction)
            })?;
            if status != 0 {
                let message = status_message(status)
                    .map(str::to_owned)
                    .or_else(|| {
                        support::text_of(details, &["message", "resultMsg"])
                            .map(|message| message.trim().to_owned())
                            .filter(|message| !message.is_empty())
                    })
                    .unwrap_or_else(|| format!("Pasargad reported transaction status {status}"));
                let kind = kind_for(status, Stage::Verify);

                return Err(Error::new(kind, Stage::Verify, http::summarize(&message))
                    .with_gateway(Self::NAME)
                    .with_provider_code(status.to_string())
                    .with_transaction_id(transaction));
            }
            let amount = support::paid(
                Self::NAME,
                request,
                support::integer_of(details, &["amount"]),
            )?;
            if amount.is_none() && request.expected_amount()?.is_some() {
                return Err(Error::new(
                    ErrorKind::AmountMismatch,
                    Stage::Verify,
                    "the gateway's inquiry names no amount to check the invoice against",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(transaction));
            }
            let page = support::text_of(details, &["url", "urlId"])
                .map(|url| url.trim().to_owned())
                .filter(|url| !url.is_empty())
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Transient,
                        Stage::Verify,
                        "the gateway's inquiry names no payment page to confirm",
                    )
                    .with_gateway(Self::NAME)
                    .with_transaction_id(transaction)
                })?;

            let confirmed = self
                .answer(
                    Stage::Verify,
                    Stakes::MovesMoney,
                    "/api/payment/confirm-transactions",
                    json!({ "invoice": transaction, "urlId": page }),
                    transaction,
                )
                .await?;
            let confirmed_data = &confirmed["data"];

            let mut receipt = Receipt::new(transaction);
            receipt.reference_id = support::text_of(details, &["transactionId"])
                .or_else(|| support::text_of(confirmed_data, &["referenceNumber"]))
                .map(|id| id.trim().to_owned())
                .filter(|id| !id.is_empty());
            receipt.card_pan_masked = support::text_of(confirmed_data, &["maskedCardNumber"])
                .or_else(|| support::text_of(details, &["cardNumber"]))
                .map(|pan| pan.trim().to_owned())
                .filter(|pan| !pan.is_empty());
            for field in ["trackId", "referenceNumber"] {
                if let Some(text) = support::text_of(details, &[field])
                    .or_else(|| support::text_of(confirmed_data, &[field]))
                {
                    receipt.details.insert(field.to_owned(), json!(text.trim()));
                }
            }
            receipt.details.insert("urlId".to_owned(), json!(page));
            receipt.amount = amount;

            Ok(receipt)
        })
    }
}

impl fmt::Debug for Pasargad {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pasargad")
            .field(
                "callback_url",
                &self
                    .config
                    .callback_url
                    .as_deref()
                    .map_or("missing", |_| "set"),
            )
            .field("timeout", &self.timeout)
            .field("tokens", &self.tokens)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use laravel::http::client::{self, HttpFake, Request};

    use super::*;
    use crate::drivers::testing::{settings, with_env};
    use crate::money::{Currency, Money};

    const TOKEN: &str = "https://pep.shaparak.ir/dorsa1/token/getToken";
    const PURCHASE: &str = "https://pep.shaparak.ir/dorsa1/api/payment/purchase";
    const INQUIRY: &str = "https://pep.shaparak.ir/dorsa1/api/payment/payment-inquiry";
    const CONFIRM: &str = "https://pep.shaparak.ir/dorsa1/api/payment/confirm-transactions";
    const PAGE: &str = "https://pep.shaparak.ir/payment?id=1";

    fn vars() -> Vec<(String, String)> {
        [
            ("MULTIPAY_PASARGAD_USERNAME", "user".to_owned()),
            ("MULTIPAY_PASARGAD_PASSWORD", "pass".to_owned()),
            ("MULTIPAY_PASARGAD_TERMINAL_CODE", "TERM".to_owned()),
            (
                "MULTIPAY_PASARGAD_CALLBACK_URL",
                "https://shop.test/callback".to_owned(),
            ),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect()
    }

    /// The gateway's settings read from these variables, the way the provider reads them.
    fn config(vars: Vec<(String, String)>) -> PasargadConfig {
        PasargadConfig::from_env(&vars.into_iter().collect())
    }

    async fn driver() -> Pasargad {
        Pasargad::new(config(vars()), &settings()).unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(10_000, Currency::Irt))
            .transaction_id("123456")
    }

    fn verify_request() -> VerifyRequest {
        VerifyRequest::new("123456", Callback::from_pairs([("invoiceId", "123456")]))
            .with_invoice(invoice())
    }

    fn token_answer() -> client::FakeHandler {
        client::response()
            .json(json!({ "resultCode": 0, "token": "tok" }))
            .into()
    }

    fn purchase_answer() -> client::FakeHandler {
        client::response()
            .json(json!({ "resultCode": 0, "data": { "url": PAGE } }))
            .into()
    }

    fn inquiry_answer(status: i64, amount: i64) -> client::FakeHandler {
        client::response()
            .json(json!({
                "resultCode": 0,
                "data": {
                    "status": status,
                    "amount": amount,
                    "url": PAGE,
                    "transactionId": "871234",
                    "trackId": "TRK",
                    "referenceNumber": "REF",
                },
            }))
            .into()
    }

    fn confirm_answer() -> client::FakeHandler {
        client::response()
            .json(json!({
                "resultCode": 0,
                "data": { "maskedCardNumber": "5022-29**-1569" },
            }))
            .into()
    }

    /// A JSON answer as a handler.
    fn sign_in(body: Value) -> client::FakeHandler {
        client::response().json(body).into()
    }

    /// Route the gateway's endpoints to answers, keyed by what the URL starts with; the rest,
    fn gateway(
        routes: Vec<(&'static str, client::FakeHandler)>,
        rest: client::FakeHandler,
    ) -> HttpFake {
        client::fake().with("pep.shaparak.ir/*", move |request: &Request| {
            routes
                .iter()
                .find(|(prefix, _)| request.url().starts_with(prefix))
                .map_or_else(|| rest.clone(), |(_, answer)| answer.clone())
        })
    }

    /// A server error and a lost connection: the two ways a gateway stops answering.
    fn outage() -> Vec<client::FakeHandler> {
        vec![
            client::response().status(500).into(),
            client::failed_connection(),
        ]
    }

    fn sent(http: &HttpFake, url: &str) -> usize {
        http.sent()
            .iter()
            .filter(|request| request.url() == url)
            .count()
    }

    #[tokio::test]
    async fn a_purchase_signs_in_then_asks_for_the_payment_page() {
        with_env(vars(), || async {
            let http = gateway(
                vec![(PURCHASE, purchase_answer()), (TOKEN, token_answer())],
                client::response().status(404).into(),
            );
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "123456");
            assert_eq!(purchase.action, PaymentAction::Redirect(PAGE.to_owned()));
            http.assert_sent(|request| {
                request.url() == TOKEN
                    && request.json::<Value>().unwrap()
                        == json!({ "username": "user", "password": "pass" })
            });
            http.assert_sent(|request| {
                let body = request.json::<Value>().unwrap();
                request.url() == PURCHASE
                    && request.header("authorization") == Some("Bearer tok")
                    && body["invoice"] == "123456"
                    && body["amount"] == 100_000
                    && body["serviceCode"] == 8
                    && body["serviceType"] == "PURCHASE"
                    && body["terminalNumber"] == "TERM"
                    && body["callbackApi"] == "https://shop.test/callback"
                    && body["invoiceDate"]
                        .as_str()
                        .is_some_and(|date| date.len() == 19)
            });
            assert_eq!(sent(&http, TOKEN), 1);

            let http = gateway(
                vec![(PURCHASE, purchase_answer()), (TOKEN, token_answer())],
                client::response().status(404).into(),
            );
            let purchase = Driver::purchase(
                &driver().await,
                &Invoice::new()
                    .amount(Money::from_minor(100_000, Currency::Irr))
                    .detail("date", "2024/01/02 03:04:05"),
            )
            .await
            .unwrap();
            assert!(
                purchase
                    .transaction_id
                    .bytes()
                    .all(|byte| byte.is_ascii_digit()),
                "an invoice without an id gets a numeric one"
            );
            let body = http.sent()[1].json::<Value>().unwrap();
            assert_eq!(body["amount"], 100_000);
            assert_eq!(body["invoiceDate"], "2024/01/02 03:04:05");
        })
        .await;
    }

    #[tokio::test]
    async fn a_refused_purchase_and_a_refused_sign_in_carry_their_codes() {
        with_env(vars(), || async {
            let _http = gateway(
                vec![(
                    PURCHASE,
                    client::response()
                        .json(json!({
                            "resultCode": 130_001,
                            "resultMsg": "merchant not found",
                        }))
                        .into(),
                )],
                token_answer(),
            );
            let error = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Refused);
            assert_eq!(error.provider_code(), Some("130001"));
            assert_eq!(error.message(), "merchant not found");
            assert_eq!(error.transaction_id(), Some("123456"));

            let _http = gateway(
                vec![(
                    PURCHASE,
                    client::response()
                        .json(json!({ "resultCode": 0, "resultMsg": "no page" }))
                        .into(),
                )],
                token_answer(),
            );
            let error = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Transient, "{error}");
        })
        .await;

        for (answer, code) in [
            (
                sign_in(json!({ "resultCode": 40_001, "resultMsg": "bad login" })),
                "40001",
            ),
            (sign_in(json!({ "resultCode": 0 })), "0"),
        ] {
            with_env(vars(), || async {
                let _http = gateway(vec![], answer.clone());
                let error = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();
                assert_eq!(error.kind(), ErrorKind::AuthFailed, "{error}");
                assert_eq!(error.provider_code(), Some(code));
                assert_eq!(
                    error.message(),
                    if code == "0" {
                        "the gateway's sign-in answer names no token"
                    } else {
                        "bad login"
                    }
                );
            })
            .await;
        }
    }

    #[tokio::test]
    async fn a_verified_payment_is_confirmed_after_its_inquiry_and_reports_its_receipt() {
        with_env(vars(), || async {
            let http = gateway(
                vec![
                    (INQUIRY, inquiry_answer(0, 100_000)),
                    (CONFIRM, confirm_answer()),
                ],
                token_answer(),
            );
            let receipt = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap();

            assert_eq!(receipt.transaction_id, "123456");
            assert_eq!(receipt.reference_id.as_deref(), Some("871234"));
            assert_eq!(receipt.card_pan_masked.as_deref(), Some("5022-29**-1569"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(100_000, Currency::Irr))
            );
            assert_eq!(receipt.get_detail("trackId"), Some(&json!("TRK")));
            assert_eq!(receipt.get_detail("referenceNumber"), Some(&json!("REF")));
            assert_eq!(receipt.get_detail("urlId"), Some(&json!(PAGE)));
            http.assert_sent(|request| {
                request.url() == INQUIRY
                    && request.header("authorization") == Some("Bearer tok")
                    && request.json::<Value>().unwrap() == json!({ "invoiceId": "123456" })
            });
            http.assert_sent(|request| {
                request.url() == CONFIRM
                    && request.json::<Value>().unwrap()
                        == json!({ "invoice": "123456", "urlId": PAGE })
            });
            assert_eq!(sent(&http, TOKEN), 1, "the kept token is reused");
        })
        .await;
    }

    #[tokio::test]
    async fn a_cancelled_payment_and_a_refused_one_are_told_apart() {
        for (status, kind) in [
            (13_021, ErrorKind::UserCancelled),
            (13_045, ErrorKind::UserCancelled),
            (13_022, ErrorKind::Refused),
            (13_030, ErrorKind::Refused),
            (13_029, ErrorKind::AlreadyVerified),
            (13_034, ErrorKind::AlreadyVerified),
            (13_005, ErrorKind::Transient),
            (2, ErrorKind::Uncertain),
        ] {
            with_env(vars(), || async {
                let http = gateway(
                    vec![(INQUIRY, inquiry_answer(status, 100_000))],
                    token_answer(),
                );
                let error = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();
                assert_eq!(error.kind(), kind, "{status}");
                assert_eq!(error.provider_code(), Some(status.to_string().as_str()));
                assert_eq!(error.transaction_id(), Some("123456"));
                assert_eq!(
                    sent(&http, CONFIRM),
                    0,
                    "a payment that wasn't paid is never confirmed"
                );
            })
            .await;
        }

        with_env(vars(), || async {
            let _http = gateway(
                vec![
                    (
                        CONFIRM,
                        client::response()
                            .json(json!({ "resultCode": 13_025, "resultMsg": "failed" }))
                            .into(),
                    ),
                    (INQUIRY, inquiry_answer(0, 100_000)),
                ],
                token_answer(),
            );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Refused);
            assert_eq!(error.provider_code(), Some("13025"));
            assert_eq!(error.transaction_id(), Some("123456"));

            let _http = gateway(
                vec![
                    (
                        CONFIRM,
                        client::response()
                            .json(json!({ "resultCode": 13_029, "resultMsg": "confirmed" }))
                            .into(),
                    ),
                    (INQUIRY, inquiry_answer(0, 100_000)),
                ],
                token_answer(),
            );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AlreadyVerified, "{error}");
            assert_eq!(error.provider_code(), Some("13029"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_forged_invoice_id_and_a_missing_payment_are_refused_before_anything_is_confirmed() {
        with_env(vars(), || async {
            let http = client::fake();
            let error = Driver::verify(
                &driver().await,
                &VerifyRequest::new("123456", Callback::from_pairs([("invoiceId", "999")])),
            )
            .await
            .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);
            http.assert_nothing_sent();

            let http = gateway(
                vec![(INQUIRY, sign_in(json!({ "resultCode": 0 })))],
                token_answer(),
            );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Transient, "{error}");
            assert_eq!(sent(&http, CONFIRM), 0);
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_confirm_is_uncertain_but_a_lost_inquiry_or_sign_in_is_not() {
        for answer in outage() {
            with_env(vars(), || async {
                let _http = gateway(
                    vec![(INQUIRY, inquiry_answer(0, 100_000)), (CONFIRM, answer)],
                    token_answer(),
                );
                let error = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();
                assert!(error.is_uncertain(), "{error}");
                assert_eq!(error.transaction_id(), Some("123456"));
            })
            .await;
        }
        for answer in outage() {
            with_env(vars(), || async {
                let _http = gateway(vec![(INQUIRY, answer.clone())], token_answer());
                let error = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Transient, "{error}");

                let _http = gateway(vec![(PURCHASE, answer)], token_answer());
                let error = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Transient, "{error}");
            })
            .await;
        }
        with_env(vars(), || async {
            let _http = gateway(
                vec![(INQUIRY, inquiry_answer(0, 100_000))],
                client::failed_connection(),
            );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Transient, "{error}");
        })
        .await;
    }

    #[tokio::test]
    async fn a_paid_amount_that_differs_from_the_invoice_is_refused() {
        with_env(vars(), || async {
            let http = gateway(vec![(INQUIRY, inquiry_answer(0, 90_000))], token_answer());
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
            assert_eq!(sent(&http, CONFIRM), 0);
        })
        .await;

        with_env(vars(), || async {
            let http = gateway(
                vec![(
                    INQUIRY,
                    client::response()
                        .json(json!({
                            "resultCode": 0,
                            "data": { "status": 0, "url": PAGE },
                        }))
                        .into(),
                )],
                token_answer(),
            );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
            assert!(error.message().contains("no amount"), "{error}");
            assert_eq!(sent(&http, CONFIRM), 0);
        })
        .await;
    }

    #[tokio::test]
    async fn an_answer_without_a_result_code_is_a_failed_request_and_a_bad_token_is_asked_for_again()
     {
        with_env(vars(), || async {
            let http = gateway(
                vec![(
                    PURCHASE,
                    client::response()
                        .json(json!({ "resultMsg": "no code" }))
                        .into(),
                )],
                token_answer(),
            );
            let error = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Transient);
            assert_eq!(error.transaction_id(), Some("123456"));
            assert_eq!(sent(&http, PURCHASE), 1);

            let http = gateway(
                vec![
                    (
                        CONFIRM,
                        client::response()
                            .json(json!({ "resultMsg": "no code" }))
                            .into(),
                    ),
                    (INQUIRY, inquiry_answer(0, 100_000)),
                ],
                token_answer(),
            );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert!(error.is_uncertain(), "{error}");
            assert_eq!(error.transaction_id(), Some("123456"));
            assert_eq!(sent(&http, CONFIRM), 1);
        })
        .await;

        with_env(vars(), || async {
            let http = gateway(
                vec![(
                    PURCHASE,
                    client::sequence()
                        .push(
                            client::response()
                                .json(json!({ "resultCode": 401, "resultMsg": "unauthorized" })),
                        )
                        .push(purchase_answer())
                        .into(),
                )],
                token_answer(),
            );
            let driver = driver().await;
            let error = Driver::purchase(&driver, &invoice()).await.unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AuthFailed);
            assert_eq!(error.provider_code(), Some("401"));
            assert_eq!(sent(&http, TOKEN), 1);

            Driver::purchase(&driver, &invoice()).await.unwrap();
            assert_eq!(sent(&http, TOKEN), 2, "a rejected token is asked for again");
        })
        .await;
    }

    #[test]
    fn a_token_lifetime_comes_from_its_jwt_expiry_and_defaults_to_ten_minutes() {
        let token = |payload: &str| {
            format!(
                "eyJhbGciOiJIUzI1NiJ9.{}.sig",
                URL_SAFE_NO_PAD.encode(payload)
            )
        };
        let now = 1_700_000_000;

        assert_eq!(
            token_lifetime(&token(r#"{"exp":1700000600}"#), now),
            Duration::from_secs(600)
        );
        assert_eq!(
            token_lifetime(&token(r#"{"exp":1700000300}"#), now),
            Duration::from_secs(300)
        );
        assert_eq!(
            token_lifetime(&token(r#"{"exp":1699999900}"#), now),
            Duration::ZERO
        );
        assert_eq!(token_lifetime("not-a-jwt", now), TOKEN_LIFETIME);
        assert_eq!(token_lifetime(&token("not json"), now), TOKEN_LIFETIME);
    }

    #[tokio::test]
    async fn a_callback_whose_status_cancelled_or_failed_the_payment_is_refused_before_inquiry() {
        with_env(vars(), || async {
            let http = client::fake();
            let driver = driver().await;
            for (status, kind) in [
                ("cancel", ErrorKind::UserCancelled),
                ("failed", ErrorKind::Refused),
                ("expire", ErrorKind::Refused),
            ] {
                let request = VerifyRequest::new(
                    "123456",
                    Callback::from_pairs([("invoiceId", "123456"), ("status", status)]),
                );
                let error = Driver::verify(&driver, &request).await.unwrap_err();
                assert_eq!(error.kind(), kind, "{status}");
                assert_eq!(error.provider_code(), Some(status));
                assert_eq!(error.transaction_id(), Some("123456"));
            }
            http.assert_nothing_sent();
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_names_the_payment_by_its_invoice_number() {
        with_env(vars(), || async {
            let driver = driver().await;
            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_query("?invoiceId=123456"))
                    .unwrap(),
                "123456"
            );
            let error = driver
                .extract_transaction_id(&Callback::from_pairs([("rrn", "1")]))
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.gateway(), Some("pasargad"));
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_setting_is_named() {
        for variable in [
            "MULTIPAY_PASARGAD_USERNAME",
            "MULTIPAY_PASARGAD_PASSWORD",
            "MULTIPAY_PASARGAD_TERMINAL_CODE",
            "MULTIPAY_PASARGAD_CALLBACK_URL",
        ] {
            let vars: Vec<(String, String)> = vars()
                .into_iter()
                .filter(|(name, _)| name != variable)
                .collect();
            with_env(vars.clone(), || async {
                let error = Pasargad::new(config(vars), &settings()).unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Config, "{variable}");
                assert!(error.message().contains(variable), "{error}");
                assert_eq!(error.gateway(), Some("pasargad"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn a_rejected_token_is_asked_for_again_and_debug_hides_it() {
        with_env(vars(), || async {
            for status in [401, 403] {
                let http = gateway(
                    vec![(
                        PURCHASE,
                        client::sequence()
                            .push(status)
                            .push(purchase_answer())
                            .into(),
                    )],
                    token_answer(),
                );
                let driver = driver().await;
                assert_eq!(
                    Driver::purchase(&driver, &invoice())
                        .await
                        .unwrap_err()
                        .kind(),
                    ErrorKind::AuthFailed,
                    "{status}"
                );
                Driver::purchase(&driver, &invoice()).await.unwrap();
                assert_eq!(
                    sent(&http, TOKEN),
                    2,
                    "{status}: a rejected token is asked for again"
                );
                assert!(!format!("{driver:?}").contains("pass"));
            }
        })
        .await;
    }
}
