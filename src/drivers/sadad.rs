//! The `sadad` gateway driver (Bank Melli's Shaparak gateway).
//!
//! It ports Shetabit Multipay's `Sadad` driver: a payment request signed with Triple DES, which the
//! buyer opens on the gateway's page with the token, and a verify that repeats the token signed
//! the same way. A payment's id is the token the gateway answers with, which its callback
//! repeats. Amounts travel in rials.
//!
//! In `PaymentByIdentity` mode the payment is credited to one identity; in `PaymentByMultiIdentity`
//! mode it is split over the invoice's `MultiIdentityRows` rows (`IbanNumber`, `Amount`,
//! `PaymentIdentity`), whose amounts are turned into rials the way the invoice's total is.

use std::fmt;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};

use crate::Settings;
use crate::config::SadadConfig;
use crate::crypto;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::money::Currency;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// The gateway's page the buyer opens with the token.
const PAYMENT: &str = "https://sadad.shaparak.ir/Purchase";

/// The address a payment is verified at.
const VERIFY: &str = "https://sadad.shaparak.ir/VPG/api/v0/Advice/Verify";

/// The addresses a payment is requested at, one per mode.
const PAYMENT_REQUEST: &str = "https://sadad.shaparak.ir/api/v0/Request/PaymentRequest";
const PAYMENT_REQUEST_BY_IDENTITY: &str =
    "https://sadad.shaparak.ir/api/v0/PaymentByIdentity/PaymentRequest";
const PAYMENT_REQUEST_BY_MULTI_IDENTITY: &str =
    "https://sadad.shaparak.ir/VPG/api/v0/PaymentByMultiIdentityRequest";

/// The time zone the gateway reads `LocalDateTime` in.
const TEHRAN: &str = "Asia/Tehran";

/// Which request a payment is asked by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// A payment credited to the merchant's own account.
    Normal,
    /// A payment credited to one identity.
    ByIdentity,
    /// A payment split over the invoice's rows.
    ByMultiIdentity,
}

impl Mode {
    /// The mode a settings value names, case-insensitively. An unset mode is `normal`.
    fn parse(value: Option<&str>) -> Option<Self> {
        match value
            .map(str::trim)
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "" | "normal" => Some(Self::Normal),
            "paymentbyidentity" => Some(Self::ByIdentity),
            "paymentbymultiidentity" => Some(Self::ByMultiIdentity),
            _ => None,
        }
    }

    /// The address a payment is requested at in this mode.
    const fn api(self) -> &'static str {
        match self {
            Self::Normal => PAYMENT_REQUEST,
            Self::ByIdentity => PAYMENT_REQUEST_BY_IDENTITY,
            Self::ByMultiIdentity => PAYMENT_REQUEST_BY_MULTI_IDENTITY,
        }
    }
}

/// Bank Melli's Sadad gateway.
pub struct Sadad {
    config: SadadConfig,
    /// The shared key as its base64 decodes: 16 or 24 bytes.
    key: Vec<u8>,
    mode: Mode,
    timeout: Duration,
}

impl Sadad {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "sadad";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails when a credential, the callback address or the key is unusable, or when the mode isn't
    /// one the gateway knows, naming the variable that should hold it.
    pub fn new(config: SadadConfig, settings: &Settings) -> Result<Self> {
        required(config.merchant_id.as_deref(), "MULTIPAY_SADAD_MERCHANT_ID")?;
        required(config.terminal_id.as_deref(), "MULTIPAY_SADAD_TERMINAL_ID")?;
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_SADAD_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;
        let key = config
            .key
            .as_ref()
            .filter(|secret| !secret.is_empty())
            .and_then(|secret| BASE64.decode(secret.expose().trim()).ok())
            .filter(|key: &Vec<u8>| matches!(key.len(), 16 | 24))
            .ok_or_else(|| {
                Error::config(
                    "`MULTIPAY_SADAD_KEY` is unset, or isn't a base64 Triple DES key of 16 or 24 \
                     bytes",
                )
                .with_gateway(Self::NAME)
            })?;
        let mode = Mode::parse(config.mode.as_deref()).ok_or_else(|| {
            Error::config(format!(
                "`MULTIPAY_SADAD_MODE` is `{}`, and Sadad is reached over `normal`, \
                 `PaymentByIdentity` or `PaymentByMultiIdentity`",
                config.mode.as_deref().unwrap_or_default().trim()
            ))
            .with_gateway(Self::NAME)
        })?;

        Ok(Self {
            config,
            key,
            mode,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The signature of a request: `TerminalId;OrderId;Amount` at purchase and the token at
    /// verify, sealed with Triple DES in ECB and sent as base64.
    ///
    /// # Errors
    ///
    /// Fails only when the key can't seal the text, which a key [`new`](Self::new) accepted never does.
    fn sign(&self, text: &str) -> Result<String> {
        crypto::triple_des_ecb_encrypt(&self.key, text.as_bytes())
            .map(|sealed| BASE64.encode(sealed))
            .map_err(|_| {
                Error::config("`MULTIPAY_SADAD_KEY` isn't a Triple DES key of 16 or 24 bytes")
                    .with_gateway(Self::NAME)
            })
    }

    /// Send a signed request and read the gateway's answer.
    async fn request(
        &self,
        stage: Stage,
        stakes: Stakes,
        url: &str,
        body: &Value,
    ) -> Result<Value> {
        let answer = support::json_request(
            Self::NAME,
            stage,
            stakes,
            http::client()
                .post(url)
                // The gateway answers the PHP driver only when the client names no user agent.
                .header("User-Agent", "")
                .json(body)
                .timeout(self.timeout),
        )
        .await?;

        refused(stage, &answer, None)?;

        Ok(answer)
    }

    /// The identity a `PaymentByIdentity` payment is credited to, or the error naming the setting.
    fn identity(&self, invoice: &Invoice) -> Result<String> {
        support::detail(invoice, &["payment_identity"])
            .and_then(support::text)
            .map(|identity| identity.trim().to_owned())
            .filter(|identity| !identity.is_empty())
            .or_else(|| {
                self.config
                    .payment_identity
                    .as_deref()
                    .map(|identity| identity.trim().to_owned())
                    .filter(|identity| !identity.is_empty())
            })
            .ok_or_else(|| {
                Error::config(
                    "`MULTIPAY_SADAD_PAYMENT_IDENTITY` is unset, so the payment names no identity \
                     to be credited to",
                )
                .with_gateway(Self::NAME)
            })
    }
}

/// The merchant's order number: the invoice's id when it is a 32-bit number, else a random one.
fn order_id(invoice: &Invoice) -> u32 {
    invoice
        .transaction_id
        .as_deref()
        .and_then(|id| id.trim().parse().ok())
        .unwrap_or_else(|| ((uuid::Uuid::new_v4().as_u128() & u128::from(u32::MAX)) as u32).max(1))
}

/// What the buyer is paying for: the invoice's description, or the configured one.
fn description(invoice: &Invoice, configured: Option<&str>) -> String {
    support::detail(invoice, &["description"])
        .and_then(support::text)
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
        .or_else(|| configured.map(|text| text.trim().to_owned()))
        .unwrap_or_default()
}

/// The buyer's mobile number as the invoice gives it, for the gateway to show the buyer's cards.
fn mobile(invoice: &Invoice) -> String {
    support::detail(invoice, &["mobile"])
        .and_then(support::text)
        .map(|mobile| mobile.trim().to_owned())
        .unwrap_or_default()
}

/// Now in Tehran, as the gateway's `m/d/Y g:i:s a` spells it, such as `12/25/2026 3:05:09 pm`.
fn local_date_time() -> String {
    let now = laravel::now()
        .in_tz(TEHRAN)
        .unwrap_or_else(|_| laravel::now());
    let hour = now.hour() % 12;

    format!(
        "{:02}/{:02}/{} {}:{:02}:{:02} {}",
        now.month(),
        now.day(),
        now.year(),
        if hour == 0 { 12 } else { hour },
        now.minute(),
        now.second(),
        if now.hour() < 12 { "am" } else { "pm" }
    )
}

/// The rows a `PaymentByMultiIdentity` payment is split over, with their amounts in rials when
/// `in_tomans` says the invoice counts in tomans.
///
/// # Errors
///
/// Fails when the invoice names no rows, or a row isn't an object with an integer `Amount`.
fn rows(invoice: &Invoice, in_tomans: bool) -> Result<Value> {
    let invalid = |what: &str| {
        Error::validation(
            Stage::Purchase,
            format!("the invoice's `MultiIdentityRows` detail {what}"),
        )
        .with_gateway(Sadad::NAME)
    };
    let rows = support::detail(invoice, &["MultiIdentityRows", "multi_identity_rows"])
        .and_then(Value::as_array)
        .filter(|rows| !rows.is_empty())
        .ok_or_else(|| invalid("is unset, or isn't a non-empty list"))?;
    let mut rials = Vec::with_capacity(rows.len());

    for row in rows {
        let amount = support::integer_of(row, &["Amount"])
            .ok_or_else(|| invalid("has a row without an integer `Amount`"))?;
        let amount = if in_tomans {
            amount
                .checked_mul(10)
                .ok_or_else(|| invalid("has an amount too large to be paid"))?
        } else {
            amount
        };
        let Some(object) = row.as_object() else {
            return Err(invalid("has a row that isn't an object"));
        };
        let mut row = object.clone();

        row.insert("Amount".to_owned(), json!(amount));
        rials.push(Value::Object(row));
    }

    Ok(json!({ "MultiIdentityRows": rials }))
}

/// What the buyer sees when they give up at the gateway.
const CANCELLED: &str = "تراکنش توسط خریدار لغو شده است.";

/// Refuse an answer or a callback the gateway marked as failed, with its code and description.
///
/// An answer without a `ResCode` says nothing about the payment: it leaves the outcome unknown
/// where money may have moved, and is a momentary failure elsewhere.
fn refused(stage: Stage, answer: &Value, transaction: Option<&str>) -> Result<()> {
    let error = |kind: ErrorKind, message: &str| -> Error {
        let mut error = Error::new(kind, stage, message).with_gateway(Sadad::NAME);
        if let Some(transaction) = transaction {
            error = error.with_transaction_id(transaction);
        }
        error
    };
    let Some(code) = support::integer_of(answer, &["ResCode"]) else {
        return Err(error(
            if stage.moves_money() {
                ErrorKind::Uncertain
            } else {
                ErrorKind::Transient
            },
            "the gateway's answer carries no `ResCode`",
        ));
    };
    if code == 0 {
        return Ok(());
    }
    let message = support::text_of(answer, &["Description"])
        .map(|description| description.trim().to_owned())
        .filter(|description| !description.is_empty())
        .or_else(|| {
            if code == 17 && stage == Stage::Verify {
                Some(CANCELLED.to_owned())
            } else {
                status_message(code).map(str::to_owned)
            }
        })
        .unwrap_or_else(|| format!("Sadad refused the request with ResCode {code}"));
    let kind = if code == 17 && stage == Stage::Verify {
        ErrorKind::UserCancelled
    } else {
        kind_for(code)
    };
    let mut refusal = error(kind, &http::summarize(&message));
    refusal = refusal.with_provider_code(code.to_string());

    Err(refusal)
}

/// Why the gateway refused the request, where its code says more than a refusal.
fn kind_for(code: i64) -> ErrorKind {
    match code {
        1003 | 1004 | 1012 | 1025 | 1027 | 1028 | 1037 | 1053 => ErrorKind::AuthFailed,
        1005 | 1006 | 1015 | 1056 | 1058 | 1061 | 1064 | 1065 | 1066 | 1068 => ErrorKind::Transient,
        _ => ErrorKind::Refused,
    }
}

/// What the PHP driver's `translateStatus` says about a response code.
fn status_message(code: i64) -> Option<&'static str> {
    Some(match code {
        0 => "تراکنش با موفقیت انجام شد",
        3 => "پذيرنده کارت فعال نیست لطفا با بخش امور پذيرندگان، تماس حاصل فرمائید",
        23 => "پذيرنده کارت نا معتبر لطفا با بخش امور پذيرندگان، تماس حاصل فرمائید",
        58 => "انجام تراکنش مربوطه توسط پايانه ی انجام دهنده مجاز نمی باشد",
        61 => "مبلغ تراکنش از حد مجاز بالاتر است",
        101 => "مهلت ارسال تراکنش به پايان رسیده است",
        1000 => "ترتیب پارامترهای ارسالی اشتباه می باشد",
        1001 => "پارامترهای پرداخت اشتباه می باشد",
        1002 => "خطا در سیستم- تراکنش ناموفق",
        1003 => "IP پذيرنده اشتباه است",
        1004 => "شماره پذيرنده اشتباه است",
        1005 => "خطای دسترسی:لطفا بعدا تلاش فرمايید",
        1006 => "خطا در سیستم",
        1011 => "درخواست تکراری- شماره سفارش تکراری می باشد",
        1012 => "اطلاعات پذيرنده صحیح نیست، يکی از موارد تاريخ،زمان يا کلید تراکنش اشتباه است",
        1015 => "پاسخ خطای نامشخص از سمت مرکز",
        1017 => "مبلغ درخواستی شما جهت پرداخت از حد مجاز تعريف شده برای اين پذيرنده بیشتر است",
        1018 => "اشکال در تاريخ و زمان سیستم. لطفا تاريخ و زمان سرور خود را با بانک هماهنگ نمايید",
        1019 => "امکان پرداخت از طريق سیستم شتاب برای اين پذيرنده امکان پذير نیست",
        1020 => "پذيرنده غیرفعال شده است",
        1023 => "آدرس بازگشت پذيرنده نامعتبر است",
        1024 => "مهر زمانی پذيرنده نامعتبر است",
        1025 => "امضا تراکنش نامعتبر است",
        1026 => "شماره سفارش تراکنش نامعتبر است",
        1027 => "شماره پذيرنده نامعتبر است",
        1028 => "شماره ترمینال پذيرنده نامعتبر است",
        1029 => "آدرس IP پرداخت در محدوده آدرس های معتبر اعلام شده توسط پذيرنده نیست",
        1030 => "آدرس Domain پرداخت در محدوده آدرس های معتبر اعلام شده توسط پذيرنده نیست",
        1031 => "مهلت زمانی شما جهت پرداخت به پايان رسیده است.لطفا مجددا سعی بفرمایید",
        1032 => "پرداخت با اين کارت , برای پذيرنده مورد نظر شما امکان پذير نیست",
        1033 => "به علت مشکل در سايت پذيرنده, پرداخت برای اين پذيرنده غیرفعال شده است",
        1036 => "اطلاعات اضافی ارسال نشده يا دارای اشکال است",
        1037 => "شماره پذيرنده يا شماره ترمینال پذيرنده صحیح نمیباشد",
        1053 => {
            "خطا: درخواست معتبر، از سمت پذيرنده صورت نگرفته است لطفا اطلاعات پذيرنده خود را چک کنید"
        }
        1055 => "مقدار غیرمجاز در ورود اطلاعات",
        1056 => "سیستم موقتا قطع میباشد.لطفا بعدا تلاش فرمايید",
        1058 => "سرويس پرداخت اينترنتی خارج از سرويس می باشد.لطفا بعدا سعی بفرمايید",
        1061 => {
            "اشکال در تولید کد يکتا. لطفا مرورگر خود را بسته و با اجرای مجدد عملیات پرداخت را انجام دهید"
        }
        1064 => "لطفا مجددا سعی بفرمايید",
        1065 => "ارتباط ناموفق .لطفا چند لحظه ديگر مجددا سعی کنید",
        1066 => "سیستم سرويس دهی پرداخت موقتا غیر فعال شده است",
        1068 => "با عرض پوزش به علت بروزرسانی , سیستم موقتا قطع میباشد",
        1072 => "خطا در پردازش پارامترهای اختیاری پذيرنده",
        1101 => "مبلغ تراکنش نامعتبر است",
        1103 => "توکن ارسالی نامعتبر است",
        1104 => "اطلاعات تسهیم صحیح نیست",
        1105 => "تراکنش بازگشت داده شده است(مهلت زمانی به پايان رسیده است)",
        _ => return None,
    })
}

/// The callback's own verdict, which the verify request repeats to the gateway.
fn callback_result(callback: &Callback, transaction: &str) -> Result<()> {
    let code = callback
        .get("ResCode")
        .map(str::trim)
        .filter(|code| !code.is_empty())
        .and_then(|code| code.parse::<i64>().ok())
        .ok_or_else(|| {
            Error::validation(Stage::Callback, "the callback names no `ResCode`")
                .with_gateway(Sadad::NAME)
                .with_transaction_id(transaction)
        })?;

    refused(
        Stage::Verify,
        &json!({ "ResCode": code }),
        Some(transaction),
    )
}

/// A setting that has to be set, or an error naming the variable that should hold it.
fn required(value: Option<&str>, variable: &str) -> Result<()> {
    value
        .filter(|value| !value.trim().is_empty())
        .map(|_| ())
        .ok_or_else(|| missing(variable))
}

fn missing(variable: &str) -> Error {
    Error::config(format!(
        "`{variable}` is unset, so the gateway can't be reached"
    ))
    .with_gateway(Sadad::NAME)
}

impl Driver for Sadad {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("token")
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `token`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let total = invoice
                .check()
                .and_then(|total| total.to_rial())
                .map_err(|error| error.with_gateway(Self::NAME))?;
            // The rows travel in the invoice's own unit, turned into rials the way its total is.
            let in_tomans = invoice.check()?.currency() == Currency::Irt;
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_SADAD_CALLBACK_URL",
            )?;
            let terminal = self
                .config
                .terminal_id
                .as_deref()
                .unwrap_or_default()
                .trim();
            let order = order_id(invoice);
            let mut body = json!({
                "MerchantId": self.config.merchant_id.as_deref().unwrap_or_default().trim(),
                "ReturnUrl": callback,
                "LocalDateTime": local_date_time(),
                "SignData": self.sign(&format!("{terminal};{order};{}", total.minor()))?,
                "TerminalId": terminal,
                "Amount": total.minor(),
                "OrderId": order,
                "additionalData": description(invoice, self.config.description.as_deref()),
                "UserId": mobile(invoice),
            });
            match self.mode {
                Mode::ByIdentity => body["PaymentIdentity"] = json!(self.identity(invoice)?),
                Mode::ByMultiIdentity => {
                    body["MultiIdentityData"] = rows(invoice, in_tomans)?;
                }
                Mode::Normal => {}
            }

            let answer = self
                .request(
                    Stage::Purchase,
                    Stakes::MovesNothing,
                    self.mode.api(),
                    &body,
                )
                .await?;
            let token = support::text_of(&answer, &["Token"])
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

            let page = http::url_with_query(PAYMENT, &[("Token", &token)])?;
            Ok(PurchaseResult {
                transaction_id: token,
                action: PaymentAction::Redirect(page),
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let stored = request.transaction_id.trim();
            let callback_token = request
                .callback
                .get("token")
                .map(str::trim)
                .unwrap_or_default();
            // The saved token wins, with the callback's standing in for it when the application
            // kept none, as the PHP driver reads them.
            let transaction = if stored.is_empty() {
                callback_token
            } else {
                stored
            };
            if transaction.is_empty() {
                return Err(
                    Error::validation(Stage::Callback, "the callback names no `token`")
                        .with_gateway(Self::NAME),
                );
            }
            if !callback_token.is_empty() && callback_token != transaction {
                return Err(Error::validation(
                    Stage::Callback,
                    "the callback's `token` isn't the one this payment was issued",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(transaction));
            }
            callback_result(&request.callback, transaction)?;

            let answer = self
                .request(
                    Stage::Verify,
                    Stakes::MovesMoney,
                    VERIFY,
                    &json!({
                        "Token": transaction,
                        "SignData": self.sign(transaction)?,
                    }),
                )
                .await
                .map_err(|error| error.with_transaction_id(transaction))?;

            let mut receipt = Receipt::new(transaction);
            receipt.reference_id = support::text_of(&answer, &["SystemTraceNo"])
                .map(|trace| trace.trim().to_owned())
                .filter(|trace| !trace.is_empty());
            receipt.card_pan_masked = support::text_of(&answer, &["CardNumberMasked"])
                .map(|pan| pan.trim().to_owned())
                .filter(|pan| !pan.is_empty());
            receipt.paid_at = support::text_of(&answer, &["TransactionDate"])
                .map(|date| date.trim().to_owned())
                .filter(|date| !date.is_empty());
            for (name, field) in [
                ("orderId", "OrderId"),
                ("traceNo", "SystemTraceNo"),
                ("referenceNo", "RetrivalRefNo"),
                ("description", "Description"),
            ] {
                if let Some(text) = support::text_of(&answer, &[field]) {
                    receipt.details.insert(name.to_owned(), json!(text.trim()));
                }
            }
            // Some versions of the verify answer leave `Amount` out or send zero; a stated amount
            // is in rials and has to match the invoice.
            receipt.amount = support::paid(
                Self::NAME,
                request,
                support::integer_of(&answer, &["Amount"]).filter(|amount| *amount > 0),
            )
            .map_err(|error| error.with_transaction_id(transaction))?;

            Ok(receipt)
        })
    }
}

impl fmt::Debug for Sadad {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sadad")
            .field("mode", &self.mode)
            .field(
                "callback_url",
                &self
                    .config
                    .callback_url
                    .as_deref()
                    .map_or("missing", |_| "set"),
            )
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use laravel::http::client;

    use super::*;
    use crate::drivers::testing::{settings, with_env};
    use crate::money::Money;

    /// A key made for these tests, as the application's setting holds it.
    const KEY: [u8; 24] = [7; 24];
    const CALLBACK: &str = "https://shop.test/callback";

    /// The key, base64 as the setting holds it.
    fn key() -> String {
        BASE64.encode(KEY)
    }

    fn vars() -> Vec<(String, String)> {
        [
            ("MULTIPAY_SADAD_KEY", key()),
            ("MULTIPAY_SADAD_MERCHANT_ID", "M-1".to_owned()),
            ("MULTIPAY_SADAD_TERMINAL_ID", "T-1".to_owned()),
            ("MULTIPAY_SADAD_CALLBACK_URL", CALLBACK.to_owned()),
            ("MULTIPAY_SADAD_DESCRIPTION", "configured".to_owned()),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect()
    }

    fn vars_without(missing: &str) -> Vec<(String, String)> {
        vars()
            .into_iter()
            .filter(|(name, _)| name != missing)
            .collect()
    }

    fn with_vars(extra: &[(&str, &str)]) -> Vec<(String, String)> {
        vars()
            .into_iter()
            .chain(
                extra
                    .iter()
                    .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
            )
            .collect()
    }

    fn purchase_answer() -> Value {
        json!({ "ResCode": 0, "Token": "tok-1", "Description": "ok" })
    }

    fn verified_answer() -> Value {
        json!({
            "ResCode": "0",
            "SystemTraceNo": 871_234,
            "RetrivalRefNo": "123456",
            "OrderId": "41",
            "Description": "تراکنش با موفقیت انجام شد",
        })
    }

    /// Open a `SignData` the driver sent, with the key it was sealed with.
    fn opened(sign_data: &str) -> Vec<u8> {
        crypto::triple_des_ecb_decrypt(&KEY, &BASE64.decode(sign_data).unwrap()).unwrap()
    }

    /// The gateway's settings read from these variables, the way the provider reads them.
    fn config(vars: Vec<(String, String)>) -> SadadConfig {
        SadadConfig::from_env(&vars.into_iter().collect())
    }

    async fn driver() -> Sadad {
        driver_with(vars()).await
    }

    /// A driver built from these variables inside the application.
    async fn driver_with(vars: Vec<(String, String)>) -> Sadad {
        Sadad::new(config(vars), &settings()).unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(10_000, Currency::Irt))
            .transaction_id("41")
            .detail("mobile", "09121234567")
            .detail("description", "Book & pen")
    }

    fn verify_request(callback: Callback) -> VerifyRequest {
        VerifyRequest::new("tok-1", callback).with_invoice(invoice())
    }

    /// A server error and a lost connection: the two ways a gateway stops answering.
    fn outage() -> Vec<client::FakeHandler> {
        vec![
            client::response().status(500).into(),
            client::failed_connection(),
        ]
    }

    #[tokio::test]
    async fn a_purchase_is_signed_and_opens_the_gateway_page_with_its_token() {
        with_env(vars(), || async {
            let http = client::fake().with("sadad.shaparak.ir/*", purchase_answer());
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "tok-1");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect(
                    "https://sadad.shaparak.ir/Purchase?Token=tok-1".to_owned()
                )
            );
            http.assert_sent(|request| {
                let body = request.json::<Value>().unwrap();
                request.url() == PAYMENT_REQUEST
                    && request.header("user-agent") == Some("")
                    && opened(body["SignData"].as_str().unwrap()) == b"T-1;41;100000"
                    && body["MerchantId"] == "M-1"
                    && body["TerminalId"] == "T-1"
                    && body["ReturnUrl"] == CALLBACK
                    && body["Amount"] == 100_000
                    && body["OrderId"] == 41
                    && body["additionalData"] == "Book & pen"
                    && body["UserId"] == "09121234567"
                    && body.get("PaymentIdentity").is_none()
                    && body.get("MultiIdentityData").is_none()
                    && body["LocalDateTime"]
                        .as_str()
                        .is_some_and(|time| time.ends_with(" am") || time.ends_with(" pm"))
            });

            // A rial invoice is sent as it is, and the configured description fills in an empty one.
            let http = client::fake().with("sadad.shaparak.ir/*", purchase_answer());
            Driver::purchase(
                &driver().await,
                &Invoice::new()
                    .amount(Money::from_minor(100_000, Currency::Irr))
                    .detail("description", "  "),
            )
            .await
            .unwrap();
            let body = http.sent()[0].json::<Value>().unwrap();
            assert_eq!(body["Amount"], 100_000);
            assert_eq!(body["additionalData"], "configured");
            assert_ne!(
                body["OrderId"], 0,
                "an invoice without an id gets a random one"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn the_identity_modes_add_what_they_credit() {
        let vars = with_vars(&[
            ("MULTIPAY_SADAD_MODE", "PaymentByIdentity"),
            ("MULTIPAY_SADAD_PAYMENT_IDENTITY", "0001"),
        ]);
        with_env(vars.clone(), || async {
            let http = client::fake().with("sadad.shaparak.ir/*", purchase_answer());
            Driver::purchase(&driver_with(vars).await, &invoice())
                .await
                .unwrap();
            http.assert_sent(|request| {
                request.url() == PAYMENT_REQUEST_BY_IDENTITY
                    && request.json::<Value>().unwrap()["PaymentIdentity"] == "0001"
            });
        })
        .await;

        let vars = with_vars(&[("MULTIPAY_SADAD_MODE", "paymentbymultiidentity")]);
        with_env(vars.clone(), || async {
            let http = client::fake().with("sadad.shaparak.ir/*", purchase_answer());
            let rows = json!([
                { "IbanNumber": "IR0001", "Amount": 3_000, "PaymentIdentity": "a" },
                { "IbanNumber": "IR0002", "Amount": "7000", "PaymentIdentity": "b" },
            ]);
            Driver::purchase(
                &driver_with(vars).await,
                &invoice().detail("MultiIdentityRows", rows.clone()),
            )
            .await
            .unwrap();
            http.assert_sent(|request| {
                let body = request.json::<Value>().unwrap();
                request.url() == PAYMENT_REQUEST_BY_MULTI_IDENTITY
                    && body["MultiIdentityData"]["MultiIdentityRows"][0]["Amount"] == 30_000
                    && body["MultiIdentityData"]["MultiIdentityRows"][0]["IbanNumber"] == "IR0001"
                    && body["MultiIdentityData"]["MultiIdentityRows"][1]["Amount"] == 70_000
                    && body.get("PaymentIdentity").is_none()
            });
        })
        .await;

        let vars = with_vars(&[("MULTIPAY_SADAD_MODE", "PaymentByMultiIdentity")]);
        with_env(vars.clone(), || async {
            let http = client::fake().with("sadad.shaparak.ir/*", purchase_answer());
            let driver = driver_with(vars).await;
            for rows in [None, Some(json!([])), Some(json!([{ "IbanNumber": "IR" }]))] {
                let invoice = match rows {
                    Some(rows) => invoice().detail("MultiIdentityRows", rows),
                    None => invoice(),
                };
                let error = Driver::purchase(&driver, &invoice).await.unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Validation, "{error}");
                assert_eq!(error.gateway(), Some("sadad"));
            }
            http.assert_nothing_sent();
        })
        .await;

        let vars = with_vars(&[
            ("MULTIPAY_SADAD_MODE", "PaymentByIdentity"),
            ("MULTIPAY_SADAD_PAYMENT_IDENTITY", "  "),
        ]);
        with_env(vars.clone(), || async {
            let http = client::fake().with("sadad.shaparak.ir/*", purchase_answer());
            let error = Driver::purchase(&driver_with(vars).await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Config);
            assert!(
                error.message().contains("MULTIPAY_SADAD_PAYMENT_IDENTITY"),
                "{error}"
            );
            http.assert_nothing_sent();

            let vars = with_vars(&[
                ("MULTIPAY_SADAD_MODE", "PaymentByIdentity"),
                ("MULTIPAY_SADAD_PAYMENT_IDENTITY", "  "),
            ]);
            let http = client::fake().with("sadad.shaparak.ir/*", purchase_answer());
            Driver::purchase(
                &driver_with(vars).await,
                &invoice().detail("payment_identity", "from-invoice"),
            )
            .await
            .unwrap();
            assert_eq!(
                http.sent()[0].json::<Value>().unwrap()["PaymentIdentity"],
                "from-invoice"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_verified_payment_reports_its_receipt() {
        with_env(vars(), || async {
            let http = client::fake().with("sadad.shaparak.ir/*", verified_answer());
            let receipt = Driver::verify(
                &driver().await,
                &verify_request(Callback::from_pairs([
                    ("token", "tok-1"),
                    ("ResCode", "0"),
                    ("OrderId", "41"),
                ])),
            )
            .await
            .unwrap();

            assert_eq!(receipt.transaction_id, "tok-1");
            assert_eq!(receipt.reference_id.as_deref(), Some("871234"));
            assert_eq!(receipt.amount, None, "the gateway names no amount");
            assert_eq!(receipt.card_pan_masked, None);
            assert_eq!(receipt.paid_at, None);
            assert_eq!(receipt.get_detail("orderId"), Some(&json!("41")));
            assert_eq!(receipt.get_detail("traceNo"), Some(&json!("871234")));
            assert_eq!(receipt.get_detail("referenceNo"), Some(&json!("123456")));
            http.assert_sent(|request| {
                let body = request.json::<Value>().unwrap();
                request.url() == VERIFY
                    && body["Token"] == "tok-1"
                    && opened(body["SignData"].as_str().unwrap()) == b"tok-1"
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_failed_callback_and_a_refused_verify_carry_the_gateway_code() {
        with_env(vars(), || async {
            let http = client::fake().with("sadad.shaparak.ir/*", verified_answer());
            let error = Driver::verify(
                &driver().await,
                &verify_request(Callback::from_pairs([
                    ("token", "tok-1"),
                    ("ResCode", "1011"),
                ])),
            )
            .await
            .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Refused);
            assert_eq!(error.provider_code(), Some("1011"));
            assert_eq!(error.transaction_id(), Some("tok-1"));
            http.assert_nothing_sent();

            let _http = client::fake().with(
                "sadad.shaparak.ir/*",
                json!({ "ResCode": 1011, "Description": "درخواست تکراری" }),
            );
            let error = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Refused);
            assert_eq!(error.provider_code(), Some("1011"));
            assert_eq!(error.message(), "درخواست تکراری");
        })
        .await;

        with_env(vars(), || async {
            let _http = client::fake().with(
                "sadad.shaparak.ir/VPG/api/v0/Advice/Verify",
                json!({ "ResCode": 1105, "Description": "expired" }),
            );
            let error = Driver::verify(
                &driver().await,
                &verify_request(Callback::from_pairs([("token", "tok-1"), ("ResCode", "0")])),
            )
            .await
            .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Refused);
            assert_eq!(error.provider_code(), Some("1105"));
            assert_eq!(error.message(), "expired");
            assert_eq!(error.transaction_id(), Some("tok-1"));
        })
        .await;

        with_env(vars(), || async {
            let http = client::fake().with(
                "sadad.shaparak.ir/VPG/api/v0/Advice/Verify",
                json!({ "ResCode": "17", "Description": "left" }),
            );
            let error = Driver::verify(
                &driver().await,
                &verify_request(Callback::from_pairs([("token", "tok-1")])),
            )
            .await
            .unwrap_err();
            assert_eq!(
                error.kind(),
                ErrorKind::Validation,
                "a callback without a `ResCode` says nothing"
            );
            assert_eq!(error.stage(), Stage::Callback);
            http.assert_nothing_sent();
        })
        .await;
    }

    #[tokio::test]
    async fn a_token_that_isnt_the_payments_is_refused_before_the_gateway_is_asked() {
        with_env(vars(), || async {
            let http = client::fake().with("sadad.shaparak.ir/*", verified_answer());
            let error = Driver::verify(
                &driver().await,
                &verify_request(Callback::from_pairs([
                    ("token", "someone-elses"),
                    ("ResCode", "0"),
                ])),
            )
            .await
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);
            assert_eq!(error.transaction_id(), Some("tok-1"));
            http.assert_nothing_sent();
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_token_stands_in_for_a_transaction_the_application_didnt_save() {
        with_env(vars(), || async {
            let http = client::fake().with("sadad.shaparak.ir/*", verified_answer());
            let receipt = Driver::verify(
                &driver().await,
                &VerifyRequest::new(
                    "",
                    Callback::from_pairs([("token", "tok-1"), ("ResCode", "0")]),
                )
                .with_invoice(invoice()),
            )
            .await
            .unwrap();

            assert_eq!(receipt.transaction_id, "tok-1");
            http.assert_sent(|request| request.json::<Value>().unwrap()["Token"] == "tok-1");
        })
        .await;
    }

    #[tokio::test]
    async fn a_verified_payment_reports_its_card_amount_and_date() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                "sadad.shaparak.ir/VPG/api/v0/Advice/Verify",
                json!({
                    "ResCode": 0,
                    "SystemTraceNo": "871234",
                    "RetrivalRefNo": "123456",
                    "OrderId": 41,
                    "Amount": 100_000,
                    "CardNumberMasked": "603799******1234",
                    "TransactionDate": "2026/12/25 12:00:00",
                    "Description": "ok",
                }),
            );
            let receipt = Driver::verify(
                &driver().await,
                &verify_request(Callback::from_pairs([("token", "tok-1"), ("ResCode", "0")])),
            )
            .await
            .unwrap();

            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(100_000, Currency::Irr))
            );
            assert_eq!(receipt.card_pan_masked.as_deref(), Some("603799******1234"));
            assert_eq!(receipt.paid_at.as_deref(), Some("2026/12/25 12:00:00"));
        })
        .await;

        with_env(vars(), || async {
            let http = client::fake().with(
                "sadad.shaparak.ir/VPG/api/v0/Advice/Verify",
                json!({ "ResCode": 0, "SystemTraceNo": "1", "Amount": 90_000 }),
            );
            let error = Driver::verify(
                &driver().await,
                &verify_request(Callback::from_pairs([("token", "tok-1"), ("ResCode", "0")])),
            )
            .await
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
            assert_eq!(error.transaction_id(), Some("tok-1"));
            assert_eq!(http.sent().len(), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn a_cancelled_callback_is_the_buyers_choice_and_codes_say_why() {
        with_env(vars(), || async {
            let http = client::fake();
            let cancelled = Driver::verify(
                &driver().await,
                &verify_request(Callback::from_pairs([
                    ("token", "tok-1"),
                    ("ResCode", "17"),
                ])),
            )
            .await
            .unwrap_err();
            assert!(cancelled.is_user_cancelled());
            assert_eq!(cancelled.provider_code(), Some("17"));
            assert_eq!(cancelled.transaction_id(), Some("tok-1"));
            http.assert_nothing_sent();
        })
        .await;

        with_env(vars(), || async {
            let _http = client::fake().with(
                "sadad.shaparak.ir/api/*",
                json!({ "ResCode": 1003, "Description": "bad ip" }),
            );
            let error = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AuthFailed);
            assert_eq!(error.provider_code(), Some("1003"));

            let _http = client::fake().with(
                "sadad.shaparak.ir/api/*",
                json!({ "ResCode": 1056, "Description": "down" }),
            );
            let error = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Transient);
            assert_eq!(error.provider_code(), Some("1056"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_verify_is_uncertain_and_a_lost_purchase_is_transient() {
        for answer in outage() {
            with_env(vars(), || async {
                let http = client::fake().with("sadad.shaparak.ir/*", answer);
                let error = Driver::verify(
                    &driver().await,
                    &verify_request(Callback::from_pairs([("token", "tok-1"), ("ResCode", "0")])),
                )
                .await
                .unwrap_err();
                assert!(error.is_uncertain(), "{error}");
                assert_eq!(error.transaction_id(), Some("tok-1"));
                assert_eq!(http.sent().len(), 1);
            })
            .await;
        }
        for answer in outage() {
            with_env(vars(), || async {
                let http = client::fake().with("sadad.shaparak.ir/*", answer);
                let error = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Transient, "{error}");
                assert_eq!(error.gateway(), Some("sadad"));
                assert_eq!(http.sent().len(), 1);
            })
            .await;
        }
    }

    #[tokio::test]
    async fn an_answer_without_a_verdict_leaves_the_payment_unknown_at_verify_only() {
        with_env(vars(), || async {
            let _http = client::fake().with("sadad.shaparak.ir/*", json!({ "Description": "?" }));
            let error = Driver::verify(
                &driver().await,
                &verify_request(Callback::from_pairs([("token", "tok-1"), ("ResCode", "0")])),
            )
            .await
            .unwrap_err();
            assert!(error.is_uncertain(), "{error}");

            let _http = client::fake().with(
                "sadad.shaparak.ir/api/*",
                json!({ "ResCode": 0, "Description": "no token" }),
            );
            let error = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Transient, "{error}");
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_names_the_payment_by_its_token() {
        with_env(vars(), || async {
            let driver = driver().await;
            let callback = Callback::from_query("?token=tok-1&ResCode=0&OrderId=41");

            assert_eq!(driver.extract_transaction_id(&callback).unwrap(), "tok-1");
            let error = driver
                .extract_transaction_id(&Callback::from_pairs([("ResCode", "0")]))
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);
            assert_eq!(error.gateway(), Some("sadad"));
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_or_unusable_setting_is_named() {
        for variable in [
            "MULTIPAY_SADAD_KEY",
            "MULTIPAY_SADAD_MERCHANT_ID",
            "MULTIPAY_SADAD_TERMINAL_ID",
            "MULTIPAY_SADAD_CALLBACK_URL",
        ] {
            with_env(vars_without(variable), || async {
                let error = Sadad::new(config(vars_without(variable)), &settings()).unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Config, "{variable}");
                assert!(error.message().contains(variable), "{error}");
                assert_eq!(error.gateway(), Some("sadad"));
            })
            .await;
        }
        with_env(with_vars(&[("MULTIPAY_SADAD_MODE", "other")]), || async {
            let error = Sadad::new(
                config(with_vars(&[("MULTIPAY_SADAD_MODE", "other")])),
                &settings(),
            )
            .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Config);
            assert!(error.message().contains("MULTIPAY_SADAD_MODE"), "{error}");
        })
        .await;
        for key in ["not base64!", "c2hvcnQ=", "BwcHBwcHBwcHBwcHBwcHBwc"] {
            let vars: Vec<(String, String)> = vars_without("MULTIPAY_SADAD_KEY")
                .into_iter()
                .chain([("MULTIPAY_SADAD_KEY".to_owned(), key.to_owned())])
                .collect();
            with_env(vars.clone(), || async {
                let error = Sadad::new(config(vars), &settings()).unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Config, "{key}");
                assert!(error.message().contains("MULTIPAY_SADAD_KEY"), "{error}");
            })
            .await;
        }
    }

    #[tokio::test]
    async fn the_local_time_is_written_the_way_the_gateway_reads_it() {
        with_env(vars(), || async {
            let time = local_date_time();
            let mut parts = time.split(' ');
            let (date, clock, hour) = (parts.next().unwrap(), parts.next_back().unwrap(), {
                let clock = parts.next().unwrap();
                clock.split(':').next().unwrap()
            });

            assert!(clock == "am" || clock == "pm", "{time}");
            let hour: u8 = hour.parse().unwrap();
            assert!(
                (1..=12).contains(&hour),
                "a 12-hour clock without a leading zero: {time}"
            );
            assert_eq!(date.len(), 10, "{time}");
        })
        .await;
    }

    #[tokio::test]
    async fn debug_never_prints_a_credential() {
        with_env(vars(), || async {
            let printed = format!("{:?}", driver().await);

            assert!(!printed.contains(&key()), "{printed}");
            assert!(!printed.contains("M-1"), "{printed}");
            assert!(printed.contains("Normal"));
        })
        .await;
    }
}
