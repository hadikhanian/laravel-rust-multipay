//! The `irankish` gateway driver (Iran Kish's Shaparak gateway).
//!
//! It ports Shetabit Multipay's `Irankish` driver: a purchase request whose authentication
//! envelope seals the terminal, the password and the amount with a random AES key that is itself
//! sealed with the configured RSA key, a token the buyer posts to the gateway's page, and a
//! confirmation call. Amounts travel in rials.
//!
//! A payment's id is the token the gateway answers with, which its callback repeats as `token`.
//! The configured key is the public part (`Modulus`, `Exponent`) of the merchant's XML
//! `<RSAKeyValue>`: the envelope is sealed with it, as the PHP driver seals it with its `pubKey`.

use std::fmt;
use std::time::Duration;

use num_bigint::BigUint;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::Settings;
use crate::config::IrankishConfig;
use crate::crypto;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// The address a token is asked at.
const TOKEN: &str = "https://ikc.shaparak.ir/api/v3/tokenization/make";

/// The gateway's page the buyer posts the token to.
const PAY: &str = "https://ikc.shaparak.ir/iuiv3/IPG/Index/";

/// The address a payment is confirmed at.
const CONFIRM: &str = "https://ikc.shaparak.ir/api/v3/confirmation/purchase";

/// The response codes of a payment the buyer gave up on, as the PHP driver words it.
const CANCELLED_MESSAGE: &str = "از انجام تراکنش صرف نظر شد";

/// Iran Kish's gateway.
pub struct Irankish {
    config: IrankishConfig,
    /// The public part of the configured RSA key, which seals every envelope.
    public_key: (BigUint, BigUint),
    timeout: Duration,
}

impl Irankish {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "irankish";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails when a credential or the callback address is missing, or when the key has no public
    /// part, naming the variable that should hold it.
    pub fn new(config: IrankishConfig, settings: &Settings) -> Result<Self> {
        required(
            config.terminal_id.as_deref(),
            "MULTIPAY_IRANKISH_TERMINAL_ID",
        )?;
        secret(config.password.as_ref(), "MULTIPAY_IRANKISH_PASSWORD")?;
        required(
            config.acceptor_id.as_deref(),
            "MULTIPAY_IRANKISH_ACCEPTOR_ID",
        )?;
        let public_key = config
            .private_key
            .as_ref()
            .filter(|secret| !secret.is_empty())
            .ok_or_else(|| missing("MULTIPAY_IRANKISH_PRIVATE_KEY"))
            .and_then(|key| public_key(key.expose()))?;
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_IRANKISH_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            public_key,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The authentication envelope of a purchase: the terminal, the password and the amount
    /// sealed with a random AES key, and that key with the ciphertext's SHA-256 sealed with the
    /// RSA key, both as hex.
    ///
    /// # Errors
    ///
    /// Fails when the terminal or the password isn't hex, which the gateway's own rule requires, or
    /// when the RSA key is too small to hold the sealed key.
    fn envelope(&self, amount: i64) -> Result<(String, String)> {
        let plaintext = format!(
            "{}{}{amount:012}00",
            self.config
                .terminal_id
                .as_deref()
                .unwrap_or_default()
                .trim(),
            self.config
                .password
                .as_ref()
                .map_or("", |secret| secret.expose())
                .trim(),
        );
        let plaintext = hex::decode(&plaintext).map_err(|_| {
            Error::config(
                "`MULTIPAY_IRANKISH_TERMINAL_ID` and `MULTIPAY_IRANKISH_PASSWORD` have to be hex, \
                 as the gateway seals them",
            )
            .with_gateway(Self::NAME)
        })?;
        let mut key = [0u8; 16];
        let mut iv = [0u8; 16];
        getrandom::fill(&mut key).map_err(|_| random_failure())?;
        getrandom::fill(&mut iv).map_err(|_| random_failure())?;
        let ciphertext = crypto::aes_cbc_encrypt(&key, &iv, &plaintext)?;
        let sealed = crypto::rsa_pkcs1v15_encrypt(
            &self.public_key.0,
            &self.public_key.1,
            &[key.as_slice(), Sha256::digest(&ciphertext).as_slice()].concat(),
        )?;

        Ok((hex::encode(sealed), hex::encode(iv)))
    }

    /// Send a request and read the gateway's answer.
    async fn post(&self, stage: Stage, stakes: Stakes, url: &str, body: &Value) -> Result<Value> {
        support::json_request(
            Self::NAME,
            stage,
            stakes,
            http::client().post(url).json(body).timeout(self.timeout),
        )
        .await
    }
}

/// The modulus and the exponent of an XML key's public part.
fn public_key(xml: &str) -> Result<(BigUint, BigUint)> {
    let part = |name: &str| {
        xml_part(xml, name)
            .filter(|bytes| !bytes.is_empty())
            .map(|bytes| BigUint::from_bytes_be(&bytes))
    };
    part("Modulus").zip(part("Exponent")).ok_or_else(|| {
        Error::config(
            "`MULTIPAY_IRANKISH_PRIVATE_KEY` isn't an XML `<RSAKeyValue>` with a `Modulus` and \
                 an `Exponent`",
        )
        .with_gateway(Irankish::NAME)
    })
}

/// One `<Name>value</Name>` element's value of an XML key, decoded from base64.
fn xml_part(xml: &str, name: &str) -> Option<Vec<u8>> {
    use base64::Engine as _;

    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;

    base64::engine::general_purpose::STANDARD
        .decode(xml[start..end].trim())
        .ok()
}

fn random_failure() -> Error {
    Error::new(
        ErrorKind::Transient,
        Stage::Purchase,
        "the system's random numbers weren't available",
    )
    .with_gateway(Irankish::NAME)
}

/// The request's id: the invoice's own id when it fits the gateway's limit, or a fresh one.
fn request_id(invoice: &Invoice) -> String {
    invoice
        .transaction_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty() && id.chars().count() <= 20)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            uuid::Uuid::new_v4()
                .simple()
                .to_string()
                .chars()
                .take(20)
                .collect()
        })
}

/// A response code as the gateway means it: digits without leading zeros, so `"00"`, `"0"` and
/// `0` all mean success and `"05"` is `"5"`.
fn canonical_code(code: &str) -> String {
    let code = code.trim();
    if !code.is_empty() && code.bytes().all(|byte| byte.is_ascii_digit()) {
        let stripped = code.trim_start_matches('0');

        if stripped.is_empty() {
            "0".to_owned()
        } else {
            stripped.to_owned()
        }
    } else {
        code.to_owned()
    }
}

/// Whether a response code takes the request.
fn response_ok(code: &str) -> bool {
    canonical_code(code) == "0"
}

/// Whether a response code is a payment the buyer gave up on.
fn is_cancelled(code: &str) -> bool {
    matches!(canonical_code(code).as_str(), "5" | "17")
}

/// Whether the answer's `status` says the request failed.
fn status_failed(answer: &Value) -> bool {
    support::flag_of(answer, &["status"]) == Some(false)
}

/// The gateway's verdict on a request: `00` takes it, anything else is a refusal with its code.
fn refused(stage: Stage, code: &str, description: Option<&str>) -> Error {
    let code = canonical_code(code);
    let message = if is_cancelled(&code) {
        CANCELLED_MESSAGE.to_owned()
    } else {
        description
            .filter(|description| !description.trim().is_empty())
            .map(http::summarize)
            .or_else(|| status_message(&code).map(str::to_owned))
            .unwrap_or_else(|| format!("Irankish refused the request with response code {code}"))
    };

    Error::new(kind_for(&code, stage), stage, message)
        .with_gateway(Irankish::NAME)
        .with_provider_code(code)
}

/// What the PHP driver's `notVerified` says a response code means.
fn status_message(code: &str) -> Option<&'static str> {
    Some(match canonical_code(code).as_str() {
        "5" => "از انجام تراکنش صرف نظر شد",
        "17" => "از انجام تراکنش صرف نظر شد",
        "3" => "پذیرنده فروشگاهی نامعتبر است",
        "64" => "مبلغ تراکنش نادرست است، جمع مبالغ تقسیم وجوه برابر مبلغ کل تراکنش نمی باشد",
        "94" => "تراکنش تکراری است",
        "25" => "تراکنش اصلی یافت نشد",
        "77" => "روز مالی تراکنش نا معتبر است",
        "63" => "کد اعتبار سنجی پیام نا معتبر است",
        "97" => "کد تولید کد اعتبار سنجی نا معتبر است",
        "30" => "فرمت پیام نادرست است",
        "86" => "شتاب در حال  Off Sign است",
        "55" => "رمز کارت نادرست است",
        "40" => "عمل درخواستی پشتیبانی نمی شود",
        "57" => "انجام تراکنش مورد درخواست توسط پایانه انجام دهنده مجاز نمی باشد",
        "58" => "انجام تراکنش مورد درخواست توسط پایانه انجام دهنده مجاز نمی باشد",
        "96" => "قوانین سامانه نقض گردیده است ، خطای داخلی سامانه",
        "2" => "تراکنش قبال برگشت شده است",
        "54" => "تاریخ انقضا کارت سررسید شده است",
        "62" => "کارت محدود شده است",
        "75" => "تعداد دفعات ورود رمز اشتباه از حد مجاز فراتر رفته است",
        "14" => "اطالعات کارت صحیح نمی باشد",
        "51" => "موجودی حساب کافی نمی باشد",
        "56" => "اطالعات کارت یافت نشد",
        "61" => "مبلغ تراکنش بیش از حد مجاز است",
        "65" => "تعداد دفعات انجام تراکنش بیش از حد مجاز است",
        "78" => "کارت فعال نیست",
        "79" => "حساب متصل به کارت بسته یا دارای اشکال است",
        "42" => "کارت یا حساب مبدا در وضعیت پذیرش نمی باشد",
        "31" => "عدم تطابق کد ملی خریدار با دارنده کارت",
        "98" => "سقف استفاده از رمز دوم ایستا به پایان رسیده است",
        "901" => "درخواست نا معتبر است )Tokenization(",
        "902" => "پارامترهای اضافی درخواست نامعتبر می باشد )Tokenization(",
        "903" => "شناسه پرداخت نامعتبر می باشد )Tokenization(",
        "904" => "اطالعات مرتبط با قبض نا معتبر می باشد )Tokenization(",
        "905" => "شناسه درخواست نامعتبر می باشد )Tokenization(",
        "906" => "درخواست تاریخ گذشته است )Tokenization(",
        "907" => "آدرس بازگشت نتیجه پرداخت نامعتبر می باشد )Tokenization(",
        "909" => "پذیرنده نامعتبر می باشد)Tokenization(",
        "910" => "پارامترهای مورد انتظار پرداخت تسهیمی تامین نگردیده است)Tokenization(",
        "911" => {
            "پارامترهای مورد انتظار پرداخت تسهیمی نا معتبر یا دارای اشکال می باشد)Tokenization("
        }
        "912" => "تراکنش درخواستی برای پذیرنده فعال نیست )Tokenization(",
        "913" => "تراکنش تسهیم برای پذیرنده فعال نیست )Tokenization(",
        "914" => "آدرس آی پی دریافتی درخواست نا معتبر می باشد",
        "915" => "شماره پایانه نامعتبر می باشد )Tokenization(",
        "916" => "شماره پذیرنده نا معتبر می باشد )Tokenization(",
        "917" => "نوع تراکنش اعالم شده در خواست نا معتبر می باشد )Tokenization(",
        "918" => "پذیرنده فعال نیست)Tokenization(",
        "919" => {
            "مبالغ تسهیمی ارائه شده با توجه به قوانین حاکم بر وضعیت تسهیم پذیرنده ، نا معتبر است )Tokenization("
        }
        "920" => "شناسه نشانه نامعتبر می باشد",
        "921" => "شناسه نشانه نامعتبر و یا منقضی شده است",
        "922" => "نقض امنیت درخواست )Tokenization(",
        "923" => "ارسال شناسه پرداخت در تراکنش قبض مجاز نیست)Tokenization(",
        "928" => "مبلغ مبادله شده نا معتبر می باشد)Tokenization(",
        "929" => "شناسه پرداخت ارائه شده با توجه به الگوریتم متناظر نا معتبر می باشد)Tokenization(",
        "936" => "دامنه آدرس بازگشت با وب سایت ثبت شده پذیرنده مطابقت ندارد",
        "937" => "کد ملی رمزنگاری شده ارسال نشده است",
        _ => return None,
    })
}

/// Why the gateway's code says more than a refusal.
fn kind_for(code: &str, stage: Stage) -> ErrorKind {
    if is_cancelled(code) && stage == Stage::Verify {
        return ErrorKind::UserCancelled;
    }

    match canonical_code(code).as_str() {
        "3" | "909" | "914" | "915" | "916" | "918" | "922" => ErrorKind::AuthFailed,
        "86" | "96" => ErrorKind::Transient,
        _ => ErrorKind::Refused,
    }
}

/// A refusal of the confirmation: a duplicate confirmation means the payment was verified before.
fn confirm_refused(code: &str, description: Option<&str>) -> Error {
    let code = canonical_code(code);

    if code == "94" {
        return Error::new(
            ErrorKind::AlreadyVerified,
            Stage::Verify,
            "the payment was confirmed before",
        )
        .with_gateway(Irankish::NAME)
        .with_provider_code(code);
    }

    refused(Stage::Verify, &code, description)
}

/// The answer says the request failed although its response code took it.
fn failed_status(stage: Stage, code: &str, description: Option<&str>) -> Error {
    let code = canonical_code(code);
    let message = description
        .filter(|description| !description.trim().is_empty())
        .map(http::summarize)
        .unwrap_or_else(|| "the gateway's answer says the request failed".to_owned());

    Error::new(ErrorKind::Refused, stage, message)
        .with_gateway(Irankish::NAME)
        .with_provider_code(code)
}

/// A setting that has to be set, or an error naming the variable that should hold it.
fn required(value: Option<&str>, variable: &str) -> Result<()> {
    value
        .filter(|value| !value.trim().is_empty())
        .map(|_| ())
        .ok_or_else(|| missing(variable))
}

/// A credential that has to be set, or an error naming the variable that should hold it.
fn secret(value: Option<&crate::secret::Secret>, variable: &str) -> Result<()> {
    value
        .filter(|secret| !secret.is_empty())
        .map(|_| ())
        .ok_or_else(|| missing(variable))
}

fn missing(variable: &str) -> Error {
    Error::config(format!(
        "`{variable}` is unset, so the gateway can't be reached"
    ))
    .with_gateway(Irankish::NAME)
}

impl Driver for Irankish {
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
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_IRANKISH_CALLBACK_URL",
            )?;
            let (data, iv) = self.envelope(total.minor())?;
            let request = json!({
                "acceptorId": self.config.acceptor_id.as_deref().unwrap_or_default().trim(),
                "amount": total.minor(),
                "billInfo": null,
                "paymentId": null,
                "requestId": request_id(invoice),
                "requestTimestamp": laravel::now().timestamp().as_second(),
                "revertUri": callback,
                "terminalId": self.config.terminal_id.as_deref().unwrap_or_default().trim(),
                "transactionType": "Purchase",
            });
            let answer = self
                .post(
                    Stage::Purchase,
                    Stakes::MovesNothing,
                    TOKEN,
                    &json!({
                        "request": request,
                        "authenticationEnvelope": { "data": data, "iv": iv },
                    }),
                )
                .await?;
            let code = support::text_of(&answer, &["responseCode"])
                .ok_or_else(|| no_verdict(Stage::Purchase))?;
            let description = support::text_of(&answer, &["description"]);
            if status_failed(&answer) {
                return Err(failed_status(
                    Stage::Purchase,
                    &code,
                    description.as_deref(),
                ));
            }
            if !response_ok(&code) {
                return Err(refused(Stage::Purchase, &code, description.as_deref()));
            }
            let token = support::text_of(&answer["result"], &["token"])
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
                transaction_id: token.clone(),
                action: PaymentAction::PostForm {
                    url: PAY.to_owned(),
                    fields: vec![("tokenIdentity".to_owned(), token)],
                    cancel_url: None,
                },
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
            // The callback's token is the payment's own id; the saved one is checked against it.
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
            let code = request
                .callback
                .get("responseCode")
                .map(str::trim)
                .filter(|code| !code.is_empty())
                .ok_or_else(|| {
                    Error::validation(Stage::Callback, "the callback names no `responseCode`")
                        .with_gateway(Self::NAME)
                        .with_transaction_id(transaction)
                })?;
            if !response_ok(code) {
                return Err(refused(Stage::Verify, code, None).with_transaction_id(transaction));
            }
            let retrieval = request
                .callback
                .get("retrievalReferenceNumber")
                .map(str::trim)
                .filter(|number| !number.is_empty())
                .ok_or_else(|| {
                    Error::validation(
                        Stage::Callback,
                        "the callback names no `retrievalReferenceNumber`, so the payment can't be \
                         confirmed",
                    )
                    .with_gateway(Self::NAME)
                    .with_transaction_id(transaction)
                })?;
            let trace = request
                .callback
                .get("systemTraceAuditNumber")
                .map(str::trim)
                .filter(|trace| !trace.is_empty())
                .ok_or_else(|| {
                    Error::validation(
                        Stage::Callback,
                        "the callback names no `systemTraceAuditNumber`, so the payment can't be \
                         confirmed",
                    )
                    .with_gateway(Self::NAME)
                    .with_transaction_id(transaction)
                })?;
            let callback_amount = request
                .callback
                .get("amount")
                .map(str::trim)
                .filter(|amount| !amount.is_empty())
                .and_then(|amount| amount.parse::<i64>().ok());
            if let Some(paid) = callback_amount {
                support::paid(Self::NAME, request, Some(paid))
                    .map_err(|error| error.with_transaction_id(transaction))?;
            }

            let answer = self
                .post(
                    Stage::Verify,
                    Stakes::MovesMoney,
                    CONFIRM,
                    &json!({
                        "terminalId": self.config.terminal_id.as_deref().unwrap_or_default().trim(),
                        "retrievalReferenceNumber": retrieval,
                        "systemTraceAuditNumber": trace,
                        "tokenIdentity": transaction,
                    }),
                )
                .await
                .map_err(|error| error.with_transaction_id(transaction))?;
            let code = support::text_of(&answer, &["responseCode"])
                .ok_or_else(|| no_verdict(Stage::Verify).with_transaction_id(transaction))?;
            let description = support::text_of(&answer, &["description"]);
            if status_failed(&answer) {
                return Err(failed_status(Stage::Verify, &code, description.as_deref())
                    .with_transaction_id(transaction));
            }
            if !response_ok(&code) {
                return Err(
                    confirm_refused(&code, description.as_deref()).with_transaction_id(transaction)
                );
            }
            let result = answer.get("result").filter(|result| result.is_object());
            if let Some(inner) = result
                .and_then(|result| support::text_of(result, &["responseCode"]))
                .map(|code| code.trim().to_owned())
                .filter(|code| !code.is_empty())
                && !response_ok(&inner)
            {
                return Err(confirm_refused(&inner, description.as_deref())
                    .with_transaction_id(transaction));
            }
            let result = result.unwrap_or(&Value::Null);
            let paid = support::integer_of(result, &["amount"]).or(callback_amount);
            let paid = support::paid(Self::NAME, request, paid)
                .map_err(|error| error.with_transaction_id(transaction))?;

            let mut receipt = Receipt::new(transaction);
            receipt.reference_id = support::text_of(result, &["retrievalReferenceNumber"])
                .map(|number| number.trim().to_owned())
                .filter(|number| !number.is_empty())
                .or_else(|| Some(retrieval.to_owned()));
            receipt.card_pan_masked = support::text_of(result, &["maskedPan"])
                .map(|pan| pan.trim().to_owned())
                .filter(|pan| !pan.is_empty())
                .or_else(|| {
                    request
                        .callback
                        .get("maskedPan")
                        .map(str::trim)
                        .filter(|pan| !pan.is_empty())
                        .map(str::to_owned)
                });
            receipt.amount = paid;
            let trace = support::text_of(result, &["systemTraceAuditNumber"])
                .map(|number| number.trim().to_owned())
                .filter(|number| !number.is_empty())
                .unwrap_or_else(|| trace.to_owned());
            if !trace.is_empty() {
                receipt
                    .details
                    .insert("systemTraceAuditNumber".to_owned(), json!(trace));
            }
            if let Some(hash) = request
                .callback
                .get("sha256OfPan")
                .map(str::trim)
                .filter(|hash| !hash.is_empty())
            {
                receipt
                    .details
                    .insert("sha256OfPan".to_owned(), json!(hash));
            }

            Ok(receipt)
        })
    }
}

/// The gateway's answer carries no response code, so nothing is known about the payment.
fn no_verdict(stage: Stage) -> Error {
    Error::new(
        if stage.moves_money() {
            ErrorKind::Uncertain
        } else {
            ErrorKind::Transient
        },
        stage,
        "the gateway's answer carries no `responseCode`",
    )
    .with_gateway(Irankish::NAME)
}

impl fmt::Debug for Irankish {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Irankish")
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
    use crate::money::{Currency, Money};

    /// A key generated in `/tmp` for these tests and used nowhere else.
    const XML_KEY: &str = concat!(
        "<RSAKeyValue><Modulus>srGBSXIYYQwsh2tjgO6fDOLGe7jxF0SMCu+blgh2eCrS6zVK/zvjvP+zTZhowKtfbbJ1Fdi3v1+hHfg4AmrjI13ih1YrC2Vu3Q3oxl9F0SvIAPzuwUgbjdUwzhU7dCJwbB6xnqFSYn3TfAiq/4fYK09dpvVtWzy8fi1U+Snh3wjVGZ7zAT0jn3y52BWcGb5kFucdulkIip/4bcQzaKtY2k5qShxiVyMXZoiv39a/QHu6ewcLnZhXbBJenzRgFPO7CmZKtJUJcLeyLgPL0AJEIAkBIaAwh8IglI/SrB+GQ9vG8gphXw88rMxfg97Am7kNmZAGkmM2+A0Kwxy4+10vvQ==</Modulus><Exponent>AQAB</Exponent>",
        "<D>EuTc4DitpjlEzg7HRx8z9wdVaEiOSWEIk7FxGISNjjgs9Ay/AMzC0D2TJl26mcClBvLLGYPALf59CS+xMGQ/3wHyzU+JnptbhQkO90akmbDQ5XXZAtvOegk0L14kWqu3il8Wdcjl7p8SSPebqQgijbXHF7u0k+SQo6DEbtIEXXIi4VlRzrR9BhoV3SKwZSDwtoDthgT/dEL8PC7tkSOjna5ZY9W5c0C721tzH4syzstd4Rk6FPfkCqCcAH1EBaYPLJHICqXWpT51klOokRCTAkE2WK1U5ObtyqOlpiKZcmOlaP4gmLsuap5C6Ffsu9brbnUYVpKyhWtiGPihDr46oQ==</D><P>3NQu/F7AICyU+NtAyVW+f57UE21J4QSK2q74NVder3r2U+JNQDN0g8d6oqVKU25rxP8QW36Uqp21BjpVMBIXfeXoGgmXjyvUf+6xg+z3+paP2waQaszqPdTxmCZTPxYwCFXDEugn/J20rOvKfn2zOBIPau6Uv8ezQ75m0SKtpq0=</P><Q>zydW6PI9CY9GG9xIO9I6mf42BlTfOJ53qcFEGuGK2LjgweP0GnAAG13pg+jyaMEnfErX447JtdaPfcb3JR2yXrNyjH5d6GUGQzGgFnd5VjJMAAodzuuPUlC8A0zXIus0wchQVfzZpkn+DtHT+UX9cBr/kmXVHKeNbH5k4zI+n1E=</Q></RSAKeyValue>"
    );

    const TERMINAL: &str = "123456";
    const PASSWORD: &str = "AbCdEf12";
    const CALLBACK: &str = "https://shop.test/callback";

    fn vars() -> Vec<(String, String)> {
        [
            ("MULTIPAY_IRANKISH_TERMINAL_ID", TERMINAL.to_owned()),
            ("MULTIPAY_IRANKISH_PASSWORD", PASSWORD.to_owned()),
            ("MULTIPAY_IRANKISH_ACCEPTOR_ID", "ACC".to_owned()),
            ("MULTIPAY_IRANKISH_PRIVATE_KEY", XML_KEY.to_owned()),
            ("MULTIPAY_IRANKISH_CALLBACK_URL", CALLBACK.to_owned()),
            ("MULTIPAY_IRANKISH_DESCRIPTION", "configured".to_owned()),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect()
    }

    /// The gateway's settings read from these variables, the way the provider reads them.
    fn config(vars: Vec<(String, String)>) -> IrankishConfig {
        IrankishConfig::from_env(&vars.into_iter().collect())
    }

    async fn driver() -> Irankish {
        Irankish::new(config(vars()), &settings()).unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(10_000, Currency::Irt))
            .transaction_id("req-1")
    }

    fn verify_request() -> VerifyRequest {
        VerifyRequest::new(
            "tok-1",
            Callback::from_pairs([
                ("responseCode", "00"),
                ("token", "tok-1"),
                ("retrievalReferenceNumber", "123456"),
                ("systemTraceAuditNumber", "987"),
            ]),
        )
        .with_invoice(invoice())
    }

    fn token_answer() -> client::FakeHandler {
        client::response()
            .json(json!({ "responseCode": "00", "result": { "token": "tok-1" } }))
            .into()
    }

    fn confirm_answer() -> client::FakeHandler {
        client::response()
            .json(
                json!({ "responseCode": "00", "result": { "retrievalReferenceNumber": "123456" } }),
            )
            .into()
    }

    /// A server error and a lost connection: the two ways a gateway stops answering.
    fn outage() -> Vec<client::FakeHandler> {
        vec![
            client::response().status(500).into(),
            client::failed_connection(),
        ]
    }

    /// Open the envelope's `data` with the key's private part: the block it decodes to ends
    /// with the AES key and the ciphertext's SHA-256.
    fn opened(data: &str) -> (Vec<u8>, [u8; 32]) {
        let block = BigUint::from_bytes_be(&hex::decode(data).unwrap())
            .modpow(
                &BigUint::from_bytes_be(&xml_part(XML_KEY, "D").unwrap()),
                &BigUint::from_bytes_be(&xml_part(XML_KEY, "Modulus").unwrap()),
            )
            .to_bytes_be();
        let block = vec![0u8; 256 - block.len()]
            .into_iter()
            .chain(block)
            .collect::<Vec<_>>();

        assert_eq!(block[1], 2, "a PKCS#1 v1.5 encryption block");
        assert!(block[2..14].iter().all(|byte| *byte != 0), "random padding");
        let (key, sent_digest) = block.split_at(256 - 32);
        let mut key = key[256 - 32 - 16..].to_vec();
        key.truncate(16);
        let mut digest = [0u8; 32];
        digest.copy_from_slice(sent_digest);

        (key, digest)
    }

    #[tokio::test]
    async fn a_purchase_seals_the_envelope_and_opens_the_gateway_page_with_the_token() {
        with_env(vars(), || async {
            let http = client::fake().with("ikc.shaparak.ir/*", token_answer());
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "tok-1");
            assert_eq!(
                purchase.action,
                PaymentAction::PostForm {
                    url: PAY.to_owned(),
                    fields: vec![("tokenIdentity".to_owned(), "tok-1".to_owned())],
                    cancel_url: None,
                }
            );
            let body = http.sent()[0].json::<Value>().unwrap();
            let request = &body["request"];
            assert_eq!(http.sent()[0].url(), TOKEN);
            assert_eq!(request["acceptorId"], "ACC");
            assert_eq!(request["amount"], 100_000);
            assert_eq!(request["requestId"], "req-1");
            assert_eq!(request["revertUri"], CALLBACK);
            assert_eq!(request["terminalId"], TERMINAL);
            assert_eq!(request["transactionType"], "Purchase");
            assert!(request["billInfo"].is_null() && request["paymentId"].is_null());
            assert!(
                request["requestTimestamp"]
                    .as_i64()
                    .is_some_and(|time| time > 1_700_000_000)
            );
            let envelope = &body["authenticationEnvelope"];
            let iv = hex::decode(envelope["iv"].as_str().unwrap()).unwrap();
            assert_eq!(iv.len(), 16);
            let (key, digest) = opened(envelope["data"].as_str().unwrap());
            let ciphertext = crypto::aes_cbc_encrypt(
                &key,
                &iv[..16].try_into().unwrap(),
                &hex::decode(format!("{TERMINAL}{PASSWORD}00000010000000")).unwrap(),
            )
            .unwrap();
            assert_eq!(
                digest.as_slice(),
                Sha256::digest(&ciphertext).as_slice(),
                "the RSA-sealed digest is of the AES ciphertext of terminal, password and amount"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_purchase_the_gateway_refuses_carries_its_code() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                "ikc.shaparak.ir/*",
                client::response().json(json!({
                    "responseCode": "915",
                    "description": "terminal invalid",
                })),
            );
            let error = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AuthFailed);
            assert_eq!(error.provider_code(), Some("915"));
            assert_eq!(error.message(), "terminal invalid");

            let _http = client::fake().with(
                "ikc.shaparak.ir/*",
                client::response().json(json!({ "responseCode": "86", "description": "sign off" })),
            );
            let error = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Transient);
            assert_eq!(error.provider_code(), Some("86"));

            let _http = client::fake().with(
                "ikc.shaparak.ir/*",
                client::response().json(json!({ "result": { "token": "t" } })),
            );
            let error = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Transient);
        })
        .await;
    }

    #[tokio::test]
    async fn a_confirmed_payment_reports_its_receipt() {
        with_env(vars(), || async {
            let http = client::fake().with("ikc.shaparak.ir/*", confirm_answer());
            let receipt = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap();

            assert_eq!(receipt.transaction_id, "tok-1");
            assert_eq!(receipt.reference_id.as_deref(), Some("123456"));
            assert_eq!(receipt.amount, None, "the gateway names no amount");
            assert_eq!(
                receipt.get_detail("systemTraceAuditNumber"),
                Some(&json!("987"))
            );
            http.assert_sent(|request| {
                request.url() == CONFIRM
                    && request.json::<Value>().unwrap()
                        == json!({
                            "terminalId": TERMINAL,
                            "retrievalReferenceNumber": "123456",
                            "systemTraceAuditNumber": "987",
                            "tokenIdentity": "tok-1",
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_cancelled_buyer_and_a_refused_one_are_told_apart() {
        with_env(vars(), || async {
            let http = client::fake();
            let driver = driver().await;
            for code in ["5", "17"] {
                let cancelled = Driver::verify(
                    &driver,
                    &VerifyRequest::new(
                        "tok-1",
                        Callback::from_pairs([("responseCode", code), ("token", "tok-1")]),
                    ),
                )
                .await
                .unwrap_err();
                assert!(cancelled.is_user_cancelled(), "{code}");
                assert_eq!(cancelled.provider_code(), Some(code));
                assert_eq!(cancelled.transaction_id(), Some("tok-1"));
            }
            let refused = Driver::verify(
                &driver,
                &VerifyRequest::new(
                    "tok-1",
                    Callback::from_pairs([("responseCode", "51"), ("token", "tok-1")]),
                ),
            )
            .await
            .unwrap_err();
            assert_eq!(refused.kind(), ErrorKind::Refused);
            assert_eq!(refused.provider_code(), Some("51"));
            http.assert_nothing_sent();
        })
        .await;

        with_env(vars(), || async {
            let http = client::fake().with(
                "ikc.shaparak.ir/*",
                client::response()
                    .json(json!({ "responseCode": "94", "description": "duplicate" })),
            );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AlreadyVerified);
            assert_eq!(error.provider_code(), Some("94"));
            assert_eq!(error.transaction_id(), Some("tok-1"));
            assert_eq!(http.sent().len(), 1);

            let http = client::fake().with(
                "ikc.shaparak.ir/*",
                client::response().json(json!({ "description": "no code" })),
            );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert!(error.is_uncertain(), "{error}");
            assert_eq!(http.sent().len(), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn a_confirmation_reads_the_inner_result_code_amount_and_card() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                "ikc.shaparak.ir/*",
                client::response().json(json!({
                    "responseCode": "00",
                    "status": true,
                    "result": { "responseCode": "34", "amount": 100000 },
                })),
            );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Refused);
            assert_eq!(error.provider_code(), Some("34"));
            assert_eq!(error.transaction_id(), Some("tok-1"));

            let _http = client::fake().with(
                "ikc.shaparak.ir/*",
                client::response().json(json!({
                    "responseCode": "00",
                    "result": { "responseCode": "94" },
                })),
            );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AlreadyVerified);
            assert_eq!(error.provider_code(), Some("94"));

            let _http = client::fake().with(
                "ikc.shaparak.ir/*",
                client::response().json(json!({
                    "responseCode": "00",
                    "result": {
                        "responseCode": "00",
                        "retrievalReferenceNumber": "RRN-2",
                        "systemTraceAuditNumber": "987",
                        "amount": "100000",
                        "maskedPan": "603799******7418",
                    },
                })),
            );
            let receipt = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap();
            assert_eq!(receipt.reference_id.as_deref(), Some("RRN-2"));
            assert_eq!(receipt.card_pan_masked.as_deref(), Some("603799******7418"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(100_000, Currency::Irr))
            );

            let _http = client::fake().with(
                "ikc.shaparak.ir/*",
                client::response().json(json!({
                    "responseCode": "00",
                    "result": { "responseCode": "00", "amount": 90000 },
                })),
            );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
            assert_eq!(error.transaction_id(), Some("tok-1"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_without_a_trace_or_with_another_amount_is_refused_before_confirmation() {
        with_env(vars(), || async {
            let http = client::fake();
            let driver = driver().await;
            let no_trace = VerifyRequest::new(
                "tok-1",
                Callback::from_pairs([
                    ("responseCode", "00"),
                    ("token", "tok-1"),
                    ("retrievalReferenceNumber", "123456"),
                ]),
            );
            let error = Driver::verify(&driver, &no_trace).await.unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);

            let wrong_amount = VerifyRequest::new(
                "tok-1",
                Callback::from_pairs([
                    ("responseCode", "00"),
                    ("token", "tok-1"),
                    ("retrievalReferenceNumber", "123456"),
                    ("systemTraceAuditNumber", "987"),
                    ("amount", "90000"),
                ]),
            )
            .with_invoice(invoice());
            let error = Driver::verify(&driver, &wrong_amount).await.unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
            assert_eq!(error.transaction_id(), Some("tok-1"));
            http.assert_nothing_sent();
        })
        .await;
    }

    #[tokio::test]
    async fn response_codes_are_read_with_or_without_leading_zeros() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                "ikc.shaparak.ir/*",
                client::response().json(json!({
                    "responseCode": "0",
                    "status": true,
                    "result": { "responseCode": "0", "retrievalReferenceNumber": "1" },
                })),
            );
            let receipt = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap();
            assert_eq!(receipt.reference_id.as_deref(), Some("1"));

            let http = client::fake();
            let error = Driver::verify(
                &driver().await,
                &VerifyRequest::new(
                    "tok-1",
                    Callback::from_pairs([("responseCode", "05"), ("token", "tok-1")]),
                ),
            )
            .await
            .unwrap_err();
            assert!(error.is_user_cancelled(), "{error}");
            assert_eq!(error.provider_code(), Some("5"));
            http.assert_nothing_sent();
        })
        .await;
    }

    #[tokio::test]
    async fn a_long_invoice_id_is_replaced_with_a_request_id_that_fits() {
        with_env(vars(), || async {
            let http = client::fake().with("ikc.shaparak.ir/*", token_answer());
            Driver::purchase(
                &driver().await,
                &invoice().transaction_id("this-invoice-id-is-longer-than-twenty"),
            )
            .await
            .unwrap();
            let request_id = http.sent()[0].json::<Value>().unwrap()["request"]["requestId"]
                .as_str()
                .unwrap()
                .to_owned();
            assert_eq!(request_id.chars().count(), 20);
            assert_ne!(request_id, "this-invoice-id-is-longer-than-twenty");
        })
        .await;
    }

    #[tokio::test]
    async fn a_forged_token_and_a_callback_without_a_reference_are_refused_before_the_gateway_is_asked()
     {
        with_env(vars(), || async {
            let http = client::fake().with("ikc.shaparak.ir/*", confirm_answer());
            let driver = driver().await;
            let forged = VerifyRequest::new(
                "tok-1",
                Callback::from_pairs([
                    ("responseCode", "00"),
                    ("token", "someone-elses"),
                    ("retrievalReferenceNumber", "1"),
                ]),
            );
            let error = Driver::verify(&driver, &forged).await.unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);

            let unnamed = VerifyRequest::new(
                "tok-1",
                Callback::from_pairs([("responseCode", "00"), ("token", "tok-1")]),
            );
            let error = Driver::verify(&driver, &unnamed).await.unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation);
            http.assert_nothing_sent();
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_confirm_is_uncertain_and_a_lost_token_request_is_transient() {
        for answer in outage() {
            with_env(vars(), || async {
                let http = client::fake().with("ikc.shaparak.ir/*", answer);
                let error = Driver::verify(&driver().await, &verify_request())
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
                let http = client::fake().with("ikc.shaparak.ir/*", answer);
                let error = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Transient, "{error}");
                assert_eq!(http.sent().len(), 1);
            })
            .await;
        }
    }

    #[tokio::test]
    async fn a_callback_names_the_payment_by_its_token() {
        with_env(vars(), || async {
            let driver = driver().await;
            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_query("?token=tok-1&responseCode=00"))
                    .unwrap(),
                "tok-1"
            );
            let error = driver
                .extract_transaction_id(&Callback::from_pairs([("responseCode", "00")]))
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.gateway(), Some("irankish"));
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_or_unusable_setting_is_named() {
        for variable in [
            "MULTIPAY_IRANKISH_TERMINAL_ID",
            "MULTIPAY_IRANKISH_PASSWORD",
            "MULTIPAY_IRANKISH_ACCEPTOR_ID",
            "MULTIPAY_IRANKISH_PRIVATE_KEY",
            "MULTIPAY_IRANKISH_CALLBACK_URL",
        ] {
            let vars: Vec<(String, String)> = vars()
                .into_iter()
                .filter(|(name, _)| name != variable)
                .collect();
            with_env(vars.clone(), || async {
                let error = Irankish::new(config(vars), &settings()).unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Config, "{variable}");
                assert!(error.message().contains(variable), "{error}");
                assert_eq!(error.gateway(), Some("irankish"));
            })
            .await;
        }
        for key in [
            "not a key",
            "<RSAKeyValue><Modulus>####</Modulus></RSAKeyValue>",
            "<RSAKeyValue><Modulus></Modulus><Exponent>AQAB</Exponent></RSAKeyValue>",
        ] {
            let vars: Vec<(String, String)> = vars()
                .into_iter()
                .filter(|(name, _)| name != "MULTIPAY_IRANKISH_PRIVATE_KEY")
                .chain([("MULTIPAY_IRANKISH_PRIVATE_KEY".to_owned(), key.to_owned())])
                .collect();
            with_env(vars.clone(), || async {
                let error = Irankish::new(config(vars), &settings()).unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Config, "{key}");
                assert!(
                    error.message().contains("MULTIPAY_IRANKISH_PRIVATE_KEY"),
                    "{error}"
                );
            })
            .await;
        }
        with_env(
            vars()
                .into_iter()
                .filter(|(name, _)| name != "MULTIPAY_IRANKISH_PASSWORD")
                .chain([("MULTIPAY_IRANKISH_PASSWORD".to_owned(), "zz".to_owned())])
                .collect(),
            || async {
                let error = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();
                assert_eq!(
                    error.kind(),
                    ErrorKind::Config,
                    "the password has to be hex"
                );
                assert!(
                    !error.message().contains("zz"),
                    "no credential in a message"
                );
            },
        )
        .await;
    }

    #[tokio::test]
    async fn debug_never_prints_a_credential() {
        with_env(vars(), || async {
            let printed = format!("{:?}", driver().await);

            assert!(!printed.contains(PASSWORD), "{printed}");
            assert!(!printed.contains("srGBSXIYYQwsh2tj"), "{printed}");
            assert!(printed.contains("Irankish"));
        })
        .await;
    }
}
