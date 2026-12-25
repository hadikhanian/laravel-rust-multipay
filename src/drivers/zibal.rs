//! The `zibal` gateway driver, over the gateway's v1 REST API.
//!
//! What Shetabit Multipay's `Zibal` driver and the project's `ZibalHttpHelper` do, ported: a
//! payment starts at `/v1/request`, the buyer pays on `/start/{trackId}`, and `/v1/verify`
//! confirms it and settles it in one step. `/v1/inquiry` reads a payment's state; Zibal has no
//! separate settlement call, so `settle` is an alias of `verify`. Amounts travel in rials.

use std::fmt;
use std::time::Duration;

use serde_json::{Value, json};

use crate::config::{Settings, ZibalConfig};
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::money::{Currency, Money};
use crate::types::{
    Callback, Invoice, PaymentAction, PaymentStatus, PurchaseResult, Receipt, SettleRequest,
    SettleResult, StatusResult, VerifyRequest,
};

const CAPABILITIES: &[Capability] = &[
    Capability::Purchase,
    Capability::Verify,
    Capability::Settle,
    Capability::Status,
];

const REQUEST_URL: &str = "https://gateway.zibal.ir/v1/request";
const VERIFY_URL: &str = "https://gateway.zibal.ir/v1/verify";
const INQUIRY_URL: &str = "https://gateway.zibal.ir/v1/inquiry";
const START_URL: &str = "https://gateway.zibal.ir/start/";

/// Zibal's codes for a payment that was confirmed, one confirmed before, and one that exists at
/// the gateway at all.
const PAID: i64 = 100;
const ALREADY_VERIFIED: i64 = 201;
const UNKNOWN_TRACK: i64 = 203;

/// What Zibal says when it doesn't recognise a code.
const UNKNOWN_MESSAGE: &str = "خطای ناشناخته ای رخ داده است.";

/// The gateway that answers at `gateway.zibal.ir`.
pub struct Zibal {
    merchant: String,
    /// Whether the buyer skips the gateway's own page (`direct` mode).
    direct: bool,
    callback: Option<String>,
    description: Option<String>,
    timeout: Duration,
}

impl Zibal {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "zibal";

    /// Build the driver from the gateway's and the application's settings.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`] error when the merchant code is
    /// unset or the mode is neither `normal` nor `direct`.
    pub fn new(config: ZibalConfig, settings: &Settings) -> Result<Self> {
        let merchant = config
            .merchant_id
            .as_ref()
            .map(|secret| secret.expose().trim())
            .filter(|merchant| !merchant.is_empty())
            .ok_or_else(|| {
                Error::config("`zibal` needs `MULTIPAY_ZIBAL_MERCHANT_ID`").with_gateway(Self::NAME)
            })?
            .to_owned();
        let mode = config
            .mode
            .as_deref()
            .map(|mode| mode.trim().to_ascii_lowercase());
        let direct = match mode.as_deref() {
            None | Some("normal") => false,
            Some("direct") => true,
            Some(_) => {
                return Err(
                    Error::config("`MULTIPAY_ZIBAL_MODE` is `normal` or `direct`")
                        .with_gateway(Self::NAME),
                );
            }
        };

        Ok(Self {
            merchant,
            direct,
            callback: config.callback_url,
            description: config.description,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// Send a JSON request the gateway answers with a `result` code.
    async fn ask(&self, url: &str, stage: Stage, stakes: Stakes, body: Value) -> Result<Value> {
        support::json_request(
            Self::NAME,
            stage,
            stakes,
            http::client().post(url).json(&body).timeout(self.timeout),
        )
        .await
    }

    /// Ask about one payment: the gateway answers with a `result` code and a message.
    async fn inquire(
        &self,
        url: &str,
        stage: Stage,
        stakes: Stakes,
        transaction_id: &str,
    ) -> Result<Value> {
        self.ask(
            url,
            stage,
            stakes,
            json!({ "merchant": self.merchant, "trackId": track_id(transaction_id) }),
        )
        .await
    }

    /// The receipt of a payment the gateway confirmed.
    fn receipt(answer: &Value, request: &VerifyRequest) -> Result<Receipt> {
        let text = |name: &str| {
            support::text_of(answer, &[name])
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        };
        let mut receipt = Receipt::new(&request.transaction_id);

        receipt.reference_id = text("refNumber");
        receipt.card_pan_masked = text("cardNumber").map(|card| masked_pan(&card));
        receipt.paid_at = text("paidAt");
        receipt.amount = support::paid(
            Self::NAME,
            request,
            support::integer_of(answer, &["amount"]),
        )?;
        // The PHP driver keeps the gateway's whole answer on the receipt's details.
        if let Some(fields) = answer.as_object() {
            receipt.details.extend(fields.clone());
        }

        Ok(receipt)
    }

    /// Read a payment's state out of an inquiry answer the gateway gave `result` 100.
    fn status_of(answer: &Value) -> PaymentStatus {
        let filled = |name: &str| {
            support::text_of(answer, &[name]).is_some_and(|value| !value.trim().is_empty())
        };
        let paid_at = || filled("paidAt");

        match support::integer_of(answer, &["status"]) {
            Some(3) => PaymentStatus::Cancelled,
            Some(15) => PaymentStatus::Refunded,
            Some(16 | 18) => PaymentStatus::Reversed,
            Some(-2 | 4..=12) => PaymentStatus::Failed,
            Some(PAID) => PaymentStatus::Settled,
            _ if filled("verifiedAt") => PaymentStatus::Settled,
            Some(2) => PaymentStatus::Paid,
            _ if paid_at() => PaymentStatus::Paid,
            Some(-1..=1) => PaymentStatus::Pending,
            _ => PaymentStatus::Unknown,
        }
    }
}

/// A purchase the gateway answered without a `trackId`, so another attempt may go better.
fn transient() -> Error {
    Error::new(
        ErrorKind::Transient,
        Stage::Purchase,
        "the gateway's answer names no `trackId`",
    )
    .with_gateway(Zibal::NAME)
}

impl Driver for Zibal {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("trackId")
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `trackId`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let amount = invoice.check()?.to_rial()?;
            let callback = support::callback(
                invoice,
                self.callback.as_deref(),
                Self::NAME,
                "MULTIPAY_ZIBAL_CALLBACK_URL",
            )?;
            let detail = |names: &[&str]| {
                support::detail(invoice, names)
                    .and_then(support::text)
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty())
            };
            let mut body = json!({
                "merchant": self.merchant,
                "amount": amount.minor(),
                "callbackUrl": callback,
            });

            if let Some(order) = support::detail(invoice, &["orderId", "order_id"]) {
                body["orderId"] = order.clone();
            } else if let Some(order) = &invoice.transaction_id {
                body["orderId"] = Value::from(order.as_str());
            }
            if let Some(description) = detail(&["description"]).or(self.description.clone()) {
                body["description"] = Value::from(description);
            }
            if let Some(mobile) = detail(&["phone", "cellphone", "mobile"]) {
                body["mobile"] = Value::from(mobile);
            }
            // The PHP driver merges the invoice's `optionalField` object over the request, so
            // fields such as `allowedCards`, `ledgerId`, `nationalCode`, `checkMobileWithCard`,
            // `percentMode`, `feeMode` and `multiplexingInfos` reach the gateway as given.
            if let Some(optional) = invoice
                .get_detail("optionalField")
                .and_then(Value::as_object)
            {
                for (name, value) in optional {
                    body[name] = value.clone();
                }
            }

            let answer = self
                .ask(REQUEST_URL, Stage::Purchase, Stakes::MovesNothing, body)
                .await?;
            match support::integer_of(&answer, &["result"]) {
                Some(PAID) => {}
                Some(result) => {
                    return Err(refusal(
                        Stage::Purchase,
                        result,
                        gateway_message(&answer),
                        None,
                    ));
                }
                None => return Err(transient()),
            }
            let track = support::integer_of(&answer, &["trackId"])
                .or_else(|| {
                    support::text_of(&answer, &["trackId"]).and_then(|track| track.parse().ok())
                })
                .filter(|track| *track > 0)
                .ok_or_else(transient)?;

            Ok(PurchaseResult {
                transaction_id: track.to_string(),
                action: PaymentAction::Redirect(if self.direct {
                    format!("{START_URL}{track}/direct")
                } else {
                    format!("{START_URL}{track}")
                }),
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            // The PHP driver prefers the stored transaction id, falling back to the callback's
            // `trackId` only when the application kept none.
            let stored = request.transaction_id.trim();
            let track = if stored.is_empty() {
                request
                    .callback
                    .get("trackId")
                    .map(str::trim)
                    .filter(|track| !track.is_empty())
                    .unwrap_or(stored)
            } else {
                stored
            };
            let request = VerifyRequest {
                transaction_id: track.to_owned(),
                ..request.clone()
            };
            let request = &request;

            // A callback that says the buyer didn't pay ends here: the gateway's own page sent
            // the buyer back without a payment to confirm. A callback with no `success` key at
            // all says nothing, so the gateway is asked as usual.
            if let Some(success) = request.callback.get("success")
                && !matches!(success.trim(), "1" | "2")
            {
                let status = request
                    .callback
                    .get("status")
                    .and_then(|status| status.trim().parse::<i64>().ok());
                let message = status.and_then(status_message).unwrap_or(UNKNOWN_MESSAGE);
                let kind = match status {
                    None | Some(3) => ErrorKind::UserCancelled,
                    Some(_) => ErrorKind::Refused,
                };
                let error = Error::new(kind, Stage::Verify, message)
                    .with_gateway(Self::NAME)
                    .with_transaction_id(&request.transaction_id);

                return Err(match status {
                    Some(status) => error.with_provider_code(status.to_string()),
                    None => error,
                });
            }

            let answer = self
                .inquire(
                    VERIFY_URL,
                    Stage::Verify,
                    Stakes::MovesMoney,
                    &request.transaction_id,
                )
                .await?;

            match support::integer_of(&answer, &["result"]) {
                Some(PAID) => Self::receipt(&answer, request),
                Some(ALREADY_VERIFIED) => Err(already_verified(
                    Stage::Verify,
                    &request.transaction_id,
                    gateway_message(&answer),
                )),
                Some(result) => Err(refusal(
                    Stage::Verify,
                    result,
                    gateway_message(&answer),
                    Some(&request.transaction_id),
                )),
                None => Err(unreadable(Stage::Verify, &request.transaction_id)),
            }
        })
    }

    fn settle<'a>(&'a self, request: &'a SettleRequest) -> BoxFuture<'a, Result<SettleResult>> {
        Box::pin(async move {
            // On Zibal, verify both captures and settles the payment: there is no separate
            // settlement call, so this is the same request as `verify`.
            let answer = self
                .inquire(
                    VERIFY_URL,
                    Stage::Settle,
                    Stakes::MovesMoney,
                    &request.transaction_id,
                )
                .await?;

            match support::integer_of(&answer, &["result"]) {
                Some(PAID) => Ok(SettleResult {
                    transaction_id: request.transaction_id.clone(),
                    reference_id: support::text_of(&answer, &["refNumber"])
                        .map(|value| value.into_owned()),
                    amount: support::integer_of(&answer, &["amount"])
                        .map(|minor| Money::from_minor(minor, Currency::Irr)),
                }),
                Some(ALREADY_VERIFIED) => Err(already_verified(
                    Stage::Settle,
                    &request.transaction_id,
                    gateway_message(&answer),
                )),
                Some(result) => Err(refusal(
                    Stage::Settle,
                    result,
                    gateway_message(&answer),
                    Some(&request.transaction_id),
                )),
                None => Err(unreadable(Stage::Settle, &request.transaction_id)),
            }
        })
    }

    fn status<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<StatusResult>> {
        Box::pin(async move {
            let answer = self
                .inquire(
                    INQUIRY_URL,
                    Stage::Status,
                    Stakes::MovesNothing,
                    transaction_id,
                )
                .await?;
            let Some(result) = support::integer_of(&answer, &["result"]) else {
                return Err(Error::new(
                    ErrorKind::Transient,
                    Stage::Status,
                    "the gateway's answer names no `result`",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(transaction_id));
            };

            if !matches!(result, PAID | UNKNOWN_TRACK) {
                return Err(refusal(
                    Stage::Status,
                    result,
                    gateway_message(&answer),
                    Some(transaction_id),
                ));
            }

            let status = if result == UNKNOWN_TRACK {
                PaymentStatus::Failed
            } else {
                Self::status_of(&answer)
            };

            Ok(StatusResult {
                transaction_id: transaction_id.to_owned(),
                status,
                provider_status: support::integer_of(&answer, &["status"])
                    .or(Some(result))
                    .map(|code| code.to_string()),
                amount: support::integer_of(&answer, &["amount"])
                    .map(|minor| Money::from_minor(minor, Currency::Irr)),
            })
        })
    }
}

/// The gateway's `trackId`, as the number the gateway expects when the application stored one.
fn track_id(transaction_id: &str) -> Value {
    transaction_id
        .trim()
        .parse::<i64>()
        .map(Value::from)
        .unwrap_or_else(|_| Value::from(transaction_id.trim()))
}

/// A refusal or a confirmation the gateway explained with one of its `result` codes: what
/// Shetabit Multipay's `Zibal` driver says about the code, or else the gateway's own message.
fn explained(result: i64, message: Option<String>) -> String {
    status_message(result)
        .map(str::to_owned)
        .or(message)
        .unwrap_or_else(|| UNKNOWN_MESSAGE.to_owned())
}

/// Why a `result` code is not a plain refusal, as far as the code says.
fn kind_of(result: i64) -> ErrorKind {
    match result {
        102..=104 => ErrorKind::AuthFailed,
        7..=9 => ErrorKind::RateLimited,
        -2 | 11 => ErrorKind::Transient,
        3 => ErrorKind::UserCancelled,
        _ => ErrorKind::Refused,
    }
}

/// A refusal the gateway explained with one of its `result` codes.
fn refusal(
    stage: Stage,
    result: i64,
    message: Option<String>,
    transaction_id: Option<&str>,
) -> Error {
    let text = explained(result, message);
    let kind = kind_of(result);
    let error = Error::new(kind, stage, http::summarize(&text))
        .with_gateway(Zibal::NAME)
        .with_provider_code(result.to_string());

    match transaction_id {
        Some(transaction_id) => error.with_transaction_id(transaction_id),
        None => error,
    }
}

/// An answer the gateway gave without a code to read, at a step where the request may have
/// moved money.
fn unreadable(stage: Stage, transaction_id: &str) -> Error {
    Error::new(
        ErrorKind::Uncertain,
        stage,
        "the gateway's answer names no `result`",
    )
    .with_gateway(Zibal::NAME)
    .with_transaction_id(transaction_id)
}

fn already_verified(stage: Stage, transaction_id: &str, message: Option<String>) -> Error {
    Error::new(
        ErrorKind::AlreadyVerified,
        stage,
        http::summarize(&explained(ALREADY_VERIFIED, message)),
    )
    .with_gateway(Zibal::NAME)
    .with_provider_code(ALREADY_VERIFIED.to_string())
    .with_transaction_id(transaction_id)
}

/// The message the gateway sent, when it sent one.
fn gateway_message(answer: &Value) -> Option<String> {
    support::text_of(answer, &["message"])
        .map(|message| message.trim().to_owned())
        .filter(|message| !message.is_empty())
}

/// What Zibal says about one of its codes, as Shetabit Multipay's `Zibal` driver translates them.
fn status_message(code: i64) -> Option<&'static str> {
    Some(match code {
        -2 => "خطای داخلی",
        -1 => "در انتظار پردخت",
        2 => "پرداخت شده - تاییدنشده",
        3 => "تراکنش توسط کاربر لغو شد.",
        4 => "شماره کارت نامعتبر می‌باشد.",
        5 => "موجودی حساب کافی نمی‌باشد.",
        6 => "رمز واردشده اشتباه می‌باشد.",
        7 => "تعداد درخواست‌ها بیش از حد مجاز می‌باشد.",
        8 => "تعداد پرداخت اینترنتی روزانه بیش از حد مجاز می‌باشد.",
        9 => "مبلغ پرداخت اینترنتی روزانه بیش از حد مجاز می‌باشد.",
        10 => "صادرکننده‌ی کارت نامعتبر می‌باشد.",
        11 => "خطای سوییچ",
        12 => "کارت قابل دسترسی نمی‌باشد.",
        15 => "تراکنش استرداد شده",
        16 => "تراکنش در حال استرداد",
        18 => "تراکنش ریورس شده",
        102 => "merchantیافت نشد.",
        103 => "merchantغیرفعال",
        104 => "merchantنامعتبر",
        105 => "amountبایستی بزرگتر از 1,000 ریال باشد.",
        106 => "callbackUrlنامعتبر می‌باشد. (شروع با http و یا https)",
        113 => "amountمبلغ تراکنش از سقف میزان تراکنش بیشتر است.",
        114 => "کدملی ارسالی نامعتبر است.",
        201 => "قبلا تایید شده",
        202 => "سفارش پرداخت نشده یا ناموفق بوده است.",
        203 => "trackId نامعتبر می‌باشد.",
        _ => return None,
    })
}

/// A card number with all but its first six and last four digits hidden, when the gateway sent
/// it whole.
fn masked_pan(card: &str) -> String {
    let digits: String = card.chars().filter(char::is_ascii_digit).collect();

    if digits.len() == 16 {
        format!("{}******{}", &digits[..6], &digits[12..])
    } else {
        card.to_owned()
    }
}

impl fmt::Debug for Zibal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Zibal")
            .field("mode", &if self.direct { "direct" } else { "normal" })
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::testing::{self, with_env};
    use laravel::http::client::{self, Request};

    const ENV: &[(&str, &str)] = &[
        ("MULTIPAY_ZIBAL_MERCHANT_ID", "merchant"),
        ("MULTIPAY_ZIBAL_CALLBACK_URL", "https://shop.test/callback"),
    ];

    async fn driver() -> Zibal {
        Zibal::new(
            laravel::config().section::<ZibalConfig>().clone(),
            &testing::settings(),
        )
        .unwrap()
    }

    fn rial(minor: i64) -> Invoice {
        Invoice::new().amount(Money::from_minor(minor, Currency::Irr))
    }

    fn callback(success: Option<&str>) -> Callback {
        let mut pairs = vec![("trackId", "7")];
        if let Some(success) = success {
            pairs.push(("success", success));
        }
        Callback::from_pairs(pairs)
    }

    fn sent_body(http: &client::HttpFake, url: &str) -> Value {
        http.sent()
            .iter()
            .rev()
            .find(|request| request.url() == url)
            .and_then(|request| request.json::<Value>().ok())
            .expect("the request was sent")
    }

    #[tokio::test]
    async fn a_purchase_asks_for_rials_and_sends_the_buyer_to_the_gateway_page() {
        with_env(ENV.to_vec(), || async {
            let http = client::fake().with(
                "gateway.zibal.ir/*",
                client::response().json(json!({ "result": 100, "trackId": 7 })),
            );
            let zibal = driver().await;
            let invoice = rial(12_500)
                .transaction_id("41")
                .detail("description", "Book")
                .detail("mobile", "09121234567");
            let purchase = zibal.purchase(&invoice).await.unwrap();

            assert_eq!(purchase.transaction_id, "7");
            assert!(matches!(
                purchase.action,
                PaymentAction::Redirect(ref url) if url == "https://gateway.zibal.ir/start/7"
            ));
            assert_eq!(
                sent_body(&http, "https://gateway.zibal.ir/v1/request"),
                json!({
                    "merchant": "merchant",
                    "amount": 12_500,
                    "callbackUrl": "https://shop.test/callback",
                    "orderId": "41",
                    "description": "Book",
                    "mobile": "09121234567",
                })
            );

            // A toman invoice is paid in rials too, and the invoice's own address wins.
            zibal
                .purchase(
                    &Invoice::new()
                        .amount(Money::from_minor(1_250, Currency::Irt))
                        .callback_url("https://shop.test/other"),
                )
                .await
                .unwrap();
            let body = sent_body(&http, "https://gateway.zibal.ir/v1/request");

            assert_eq!(body["amount"], 12_500);
            assert_eq!(body["callbackUrl"], "https://shop.test/other");
            assert!(body.get("orderId").is_none() && body.get("description").is_none());

            // Optional fields are merged over the request, as the PHP driver does.
            zibal
                .purchase(&rial(2_000).detail(
                    "optionalField",
                    json!({
                        "allowedCards": ["6037991234567890"],
                        "nationalCode": "0012345678",
                        "feeMode": 0
                    }),
                ))
                .await
                .unwrap();
            let body = sent_body(&http, "https://gateway.zibal.ir/v1/request");

            assert_eq!(body["allowedCards"], json!(["6037991234567890"]));
            assert_eq!(body["nationalCode"], "0012345678");
            assert_eq!(body["feeMode"], 0);
            http.assert_sent_count(3);
        })
        .await;
    }

    #[tokio::test]
    async fn the_description_comes_from_the_settings_and_the_direct_mode_changes_the_page() {
        with_env(
            [
                ENV,
                &[
                    ("MULTIPAY_ZIBAL_DESCRIPTION", "payment using zibal"),
                    ("MULTIPAY_ZIBAL_MODE", "Direct"),
                ],
            ]
            .concat()
            .to_vec(),
            || async {
                let _http = client::fake().with(
                    "gateway.zibal.ir/*",
                    client::response().json(json!({ "result": 100, "trackId": "7" })),
                );
                let zibal = driver().await;
                let purchase = zibal.purchase(&rial(2_000)).await.unwrap();

                assert!(matches!(
                    purchase.action,
                    PaymentAction::Redirect(ref url) if url == "https://gateway.zibal.ir/start/7/direct"
                ));
                assert!(format!("{zibal:?}").contains("direct"));
            },
        )
        .await;
    }

    #[tokio::test]
    async fn a_refused_purchase_carries_the_gateway_code_and_a_lost_one_is_transient() {
        for (answer, kind, code, message) in [
            (
                json!({ "result": 106, "message": "callbackUrl invalid" }),
                ErrorKind::Refused,
                "106",
                "callbackUrlنامعتبر می‌باشد. (شروع با http و یا https)",
            ),
            (
                json!({ "result": 102 }),
                ErrorKind::AuthFailed,
                "102",
                "merchantیافت نشد.",
            ),
            (
                json!({ "result": 999, "message": "odd answer" }),
                ErrorKind::Refused,
                "999",
                "odd answer",
            ),
        ] {
            with_env(ENV.to_vec(), || async {
                let _http = client::fake().with(
                    "gateway.zibal.ir/*",
                    client::response().json(answer.clone()),
                );

                let error = driver().await.purchase(&rial(2_000)).await.unwrap_err();

                assert_eq!(error.kind(), kind, "{answer}");
                assert_eq!(error.provider_code(), Some(code), "{answer}");
                assert_eq!(error.message(), message, "{answer}");
                assert_eq!(error.gateway(), Some("zibal"));
                assert_eq!(error.stage(), Stage::Purchase);
            })
            .await;
        }

        for lost in [
            Into::<client::FakeHandler>::into(client::sequence().push(500)),
            client::failed_connection(),
        ] {
            with_env(ENV.to_vec(), || async {
                let _http = client::fake().with("gateway.zibal.ir/*", lost);

                let error = driver().await.purchase(&rial(2_000)).await.unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Transient);
                assert!(!error.is_uncertain());
            })
            .await;
        }

        with_env(ENV.to_vec(), || async {
            let _http = client::fake().with("gateway.zibal.ir/*", json!({ "result": 100 }));

            assert_eq!(
                driver()
                    .await
                    .purchase(&rial(2_000))
                    .await
                    .unwrap_err()
                    .kind(),
                ErrorKind::Transient,
                "an answer without a trackId"
            );
            assert_eq!(
                driver()
                    .await
                    .purchase(&rial(2_000).amount(Money::from_major(5, Currency::Usd).unwrap()))
                    .await
                    .unwrap_err()
                    .kind(),
                ErrorKind::Validation,
                "an invoice that isn't in rials or tomans"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_verified_payment_becomes_a_receipt() {
        with_env(ENV.to_vec(), || async {
            let http = client::fake().with(
                "gateway.zibal.ir/*",
                client::response().json(json!({
                    "result": 100,
                    "trackId": 7,
                    "refNumber": 123456,
                    "amount": 12_500,
                    "cardNumber": "5022291044561569",
                    "paidAt": "2024-01-01 10:00:00",
                })),
            );
            let zibal = driver().await;
            let receipt = zibal
                .verify(
                    &VerifyRequest::new("7", callback(Some("1")))
                        .expect(Money::from_minor(1_250, Currency::Irt)),
                )
                .await
                .unwrap();

            assert_eq!(receipt.transaction_id, "7");
            assert_eq!(receipt.reference_id.as_deref(), Some("123456"));
            assert_eq!(receipt.card_pan_masked.as_deref(), Some("502229******1569"));
            assert_eq!(receipt.paid_at.as_deref(), Some("2024-01-01 10:00:00"));
            assert_eq!(receipt.amount, Some(rial(12_500).amount.unwrap()));
            assert_eq!(
                sent_body(&http, "https://gateway.zibal.ir/v1/verify"),
                json!({ "merchant": "merchant", "trackId": 7 })
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_payment_the_gateway_didnt_confirm_is_refused_with_its_code() {
        for (answer, kind, code, message) in [
            (
                json!({ "result": 201 }),
                ErrorKind::AlreadyVerified,
                "201",
                "قبلا تایید شده",
            ),
            (
                json!({ "result": 202 }),
                ErrorKind::Refused,
                "202",
                "سفارش پرداخت نشده یا ناموفق بوده است.",
            ),
            (
                json!({ "result": 203, "message": "trackId invalid" }),
                ErrorKind::Refused,
                "203",
                "trackId نامعتبر می‌باشد.",
            ),
        ] {
            with_env(ENV.to_vec(), || async {
                let _http = client::fake().with(
                    "gateway.zibal.ir/*",
                    client::response().json(answer.clone()),
                );

                let error = driver()
                    .await
                    .verify(&VerifyRequest::new("7", callback(None)))
                    .await
                    .unwrap_err();

                assert_eq!(error.kind(), kind, "{answer}");
                assert_eq!(error.provider_code(), Some(code), "{answer}");
                assert_eq!(error.message(), message, "{answer}");
                assert_eq!(error.gateway(), Some("zibal"));
                assert_eq!(error.transaction_id(), Some("7"));
                assert_eq!(error.stage(), Stage::Verify);
            })
            .await;
        }
    }

    #[tokio::test]
    async fn a_cancelled_buyer_is_told_from_the_callback_and_a_missing_flag_asks_the_gateway() {
        with_env(ENV.to_vec(), || async {
            let http = client::fake().with(
                "gateway.zibal.ir/*",
                client::response().json(json!({ "result": 100, "refNumber": 1, "amount": 2_000 })),
            );
            let zibal = driver().await;
            let cancelled = zibal
                .verify(&VerifyRequest::new("7", callback(Some("0"))))
                .await
                .unwrap_err();

            assert!(cancelled.is_user_cancelled());
            assert_eq!(cancelled.transaction_id(), Some("7"));
            assert_eq!(cancelled.gateway(), Some("zibal"));
            http.assert_nothing_sent();

            let with_status = zibal
                .verify(&VerifyRequest::new(
                    "7",
                    Callback::from_pairs([("trackId", "7"), ("success", "0"), ("status", "3")]),
                ))
                .await
                .unwrap_err();

            assert!(with_status.is_user_cancelled());
            assert_eq!(with_status.provider_code(), Some("3"));
            assert_eq!(with_status.message(), "تراکنش توسط کاربر لغو شد.");

            let refused = zibal
                .verify(&VerifyRequest::new(
                    "7",
                    Callback::from_pairs([("trackId", "7"), ("success", "0"), ("status", "4")]),
                ))
                .await
                .unwrap_err();

            assert_eq!(refused.kind(), ErrorKind::Refused);
            assert_eq!(refused.provider_code(), Some("4"));
            http.assert_nothing_sent();

            // A callback with no `success` key asks the gateway.
            let receipt = zibal
                .verify(&VerifyRequest::new("7", callback(None)))
                .await
                .unwrap();

            assert_eq!(receipt.reference_id.as_deref(), Some("1"));
            http.assert_sent_count(1);
        })
        .await;
    }

    #[tokio::test]
    async fn a_missing_stored_track_id_falls_back_to_the_callback() {
        with_env(ENV.to_vec(), || async {
            let http = client::fake().with(
                "gateway.zibal.ir/*",
                client::response().json(json!({ "result": 100, "refNumber": 1, "amount": 2_000 })),
            );
            let receipt = driver()
                .await
                .verify(&VerifyRequest::new("", callback(None)).expect(rial(2_000).amount.unwrap()))
                .await
                .unwrap();

            assert_eq!(receipt.transaction_id, "7");
            assert_eq!(
                sent_body(&http, "https://gateway.zibal.ir/v1/verify"),
                json!({ "merchant": "merchant", "trackId": 7 })
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_verify_answer_leaves_the_payment_uncertain_and_a_wrong_amount_is_refused() {
        for lost in [
            Into::<client::FakeHandler>::into(client::sequence().push(500)),
            client::failed_connection(),
        ] {
            with_env(ENV.to_vec(), || async {
                let _http = client::fake().with("gateway.zibal.ir/*", lost);

                let error = driver()
                    .await
                    .verify(&VerifyRequest::new("7", callback(None)))
                    .await
                    .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Uncertain);
                assert!(error.is_uncertain());
                assert_eq!(error.gateway(), Some("zibal"));
            })
            .await;
        }

        with_env(ENV.to_vec(), || async {
            let _http = client::fake().with(
                "gateway.zibal.ir/*",
                client::response().json(json!({ "result": 100, "amount": 10_000 })),
            );
            let zibal = driver().await;
            let mismatch = zibal
                .verify(
                    &VerifyRequest::new("7", callback(None)).expect(rial(9_000).amount.unwrap()),
                )
                .await
                .unwrap_err();

            assert_eq!(mismatch.kind(), ErrorKind::AmountMismatch);
            assert_eq!(mismatch.transaction_id(), Some("7"));
        })
        .await;

        with_env(ENV.to_vec(), || async {
            let _http = client::fake().with("gateway.zibal.ir/*", json!({ "message": "odd" }));

            assert_eq!(
                driver()
                    .await
                    .verify(&VerifyRequest::new("7", callback(None)))
                    .await
                    .unwrap_err()
                    .kind(),
                ErrorKind::Uncertain,
                "an answer without a `result`"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn an_inquiry_maps_the_gateway_codes_to_a_payment_state() {
        let answers: Vec<(i64, Value)> = vec![
            (1, json!({ "result": 100, "status": 100, "amount": 12_500 })),
            (
                2,
                json!({ "result": 100, "status": 2, "paidAt": "2024-01-01" }),
            ),
            (3, json!({ "result": 100, "status": -1 })),
            (4, json!({ "result": 100, "status": 3 })),
            (5, json!({ "result": 100, "status": 18 })),
            (6, json!({ "result": 100, "status": 15 })),
            (7, json!({ "result": 100, "status": 5 })),
            (8, json!({ "result": 100, "status": 16 })),
            (9, json!({ "result": 100, "status": 99 })),
            (10, json!({ "result": 203 })),
            (11, json!({ "result": 100 })),
        ];

        with_env(ENV.to_vec(), || async {
            let http = client::fake().with("gateway.zibal.ir/*", move |request: &Request| {
                let track = request.json::<Value>().unwrap()["trackId"]
                    .as_i64()
                    .unwrap_or(-1);

                answers
                    .iter()
                    .find(|(id, _)| *id == track)
                    .map(|(_, answer)| answer.clone())
                    .unwrap_or(Value::Null)
            });
            let zibal = driver().await;

            for (track, status) in [
                (1, PaymentStatus::Settled),
                (2, PaymentStatus::Paid),
                (3, PaymentStatus::Pending),
                (4, PaymentStatus::Cancelled),
                (5, PaymentStatus::Reversed),
                (6, PaymentStatus::Refunded),
                (7, PaymentStatus::Failed),
                (8, PaymentStatus::Reversed),
                (9, PaymentStatus::Unknown),
                (10, PaymentStatus::Failed),
                (11, PaymentStatus::Unknown),
            ] {
                let result = zibal.status(&track.to_string()).await.unwrap();

                assert_eq!(result.status, status, "track {track}");
                assert_eq!(result.transaction_id, track.to_string());
            }
            let settled = zibal.status("1").await.unwrap();
            let unknown = zibal.status("10").await.unwrap();

            assert_eq!(settled.provider_status.as_deref(), Some("100"));
            assert_eq!(settled.amount, Some(rial(12_500).amount.unwrap()));
            assert_eq!(unknown.provider_status.as_deref(), Some("203"));
            http.assert_sent(|request| {
                request.url() == "https://gateway.zibal.ir/v1/inquiry"
                    && request.json::<Value>().ok()
                        == Some(json!({ "merchant": "merchant", "trackId": 1 }))
            });
            http.assert_sent_count(13);
        })
        .await;

        with_env(ENV.to_vec(), || async {
            let _http = client::fake().with(
                "gateway.zibal.ir/*",
                json!({ "result": 103, "message": "merchant is inactive" }),
            );
            let error = driver().await.status("7").await.unwrap_err();

            assert_eq!(error.kind(), ErrorKind::AuthFailed);
            assert_eq!(error.provider_code(), Some("103"));
            assert_eq!(error.transaction_id(), Some("7"));
            assert_eq!(error.stage(), Stage::Status);
        })
        .await;
    }

    #[tokio::test]
    async fn a_settlement_is_confirmed_or_refused_and_a_lost_answer_is_uncertain() {
        with_env(ENV.to_vec(), || async {
            let http = client::fake().with(
                "gateway.zibal.ir/*",
                client::response()
                    .json(json!({ "result": 100, "refNumber": "123456", "amount": 12_500 })),
            );
            let settled = driver()
                .await
                .settle(&SettleRequest::new("7"))
                .await
                .unwrap();

            assert_eq!(
                settled,
                SettleResult {
                    transaction_id: "7".into(),
                    reference_id: Some("123456".into()),
                    amount: Some(rial(12_500).amount.unwrap()),
                }
            );
            assert_eq!(
                sent_body(&http, "https://gateway.zibal.ir/v1/verify"),
                json!({ "merchant": "merchant", "trackId": 7 })
            );
        })
        .await;

        with_env(ENV.to_vec(), || async {
            let _http = client::fake().with(
                "gateway.zibal.ir/*",
                json!({ "result": 202, "message": "not paid" }),
            );
            let refused = driver()
                .await
                .settle(&SettleRequest::new("7"))
                .await
                .unwrap_err();

            assert_eq!(refused.kind(), ErrorKind::Refused);
            assert_eq!(refused.provider_code(), Some("202"));
            assert_eq!(refused.transaction_id(), Some("7"));
            assert_eq!(refused.stage(), Stage::Settle);
        })
        .await;

        with_env(ENV.to_vec(), || async {
            let _http = client::fake().with("gateway.zibal.ir/*", json!({ "result": 201 }));
            let already = driver()
                .await
                .settle(&SettleRequest::new("7"))
                .await
                .unwrap_err();

            assert_eq!(already.kind(), ErrorKind::AlreadyVerified);
            assert_eq!(already.provider_code(), Some("201"));
            assert_eq!(already.stage(), Stage::Settle);
        })
        .await;

        for lost in [
            Into::<client::FakeHandler>::into(client::sequence().push(503)),
            client::failed_connection(),
        ] {
            with_env(ENV.to_vec(), || async {
                let _http = client::fake().with("gateway.zibal.ir/*", lost);

                assert_eq!(
                    driver()
                        .await
                        .settle(&SettleRequest::new("7"))
                        .await
                        .unwrap_err()
                        .kind(),
                    ErrorKind::Uncertain
                );
            })
            .await;
        }
    }

    #[tokio::test]
    async fn the_callback_names_the_payment_by_its_track_id() {
        with_env(ENV.to_vec(), || async {
            let zibal = driver().await;

            assert_eq!(
                zibal
                    .extract_transaction_id(&Callback::from_pairs([("trackId", "7")]))
                    .unwrap(),
                "7"
            );
            let error = zibal
                .extract_transaction_id(&Callback::from_pairs([("trackId", "")]))
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);
            assert_eq!(error.gateway(), Some("zibal"));
            assert!(zibal.extract_transaction_id(&Callback::new()).is_err());
        })
        .await;
    }

    #[tokio::test]
    async fn unusable_settings_are_refused_before_any_request() {
        with_env(
            vec![("MULTIPAY_ZIBAL_CALLBACK_URL", "https://shop.test/callback")],
            || async {
                let error = Zibal::new(
                    laravel::config().section::<ZibalConfig>().clone(),
                    &testing::settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config);
                assert!(error.message().contains("MULTIPAY_ZIBAL_MERCHANT_ID"));
                assert_eq!(error.gateway(), Some("zibal"));
            },
        )
        .await;

        with_env(
            [ENV, &[("MULTIPAY_ZIBAL_MODE", "sandbox")]]
                .concat()
                .to_vec(),
            || async {
                let error = Zibal::new(
                    laravel::config().section::<ZibalConfig>().clone(),
                    &testing::settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config);
                assert!(error.message().contains("MULTIPAY_ZIBAL_MODE"));
            },
        )
        .await;

        with_env(ENV.to_vec(), || async {
            let printed = format!("{:?}", driver().await);

            assert!(!printed.contains("merchant"), "{printed}");
        })
        .await;
    }
}
