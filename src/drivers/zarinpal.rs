//! The `zarinpal` gateway.
//!
//! In `normal` and `sandbox` mode it talks to the v4 REST API; in `zaringate` mode to the
//! Zaringate SOAP gateway.
//!
//! The REST API takes amounts in rials and says so with `currency: IRR`, so a toman invoice is
//! turned into rials exactly. Zaringate counts in tomans, so a rial invoice that isn't a whole
//! number of tomans is refused before anything is sent.

use std::borrow::Cow;
use std::fmt;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::config::{Settings, ZarinpalConfig};
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::money::{Currency, Money};
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

const REST_REQUEST: &str = "https://api.zarinpal.com/pg/v4/payment/request.json";
const REST_VERIFY: &str = "https://api.zarinpal.com/pg/v4/payment/verify.json";
const START_PAY: &str = "https://www.zarinpal.com/pg/StartPay/";
const SANDBOX_REQUEST: &str = "https://sandbox.zarinpal.com/pg/v4/payment/request.json";
const SANDBOX_VERIFY: &str = "https://sandbox.zarinpal.com/pg/v4/payment/verify.json";
const SANDBOX_START_PAY: &str = "https://sandbox.zarinpal.com/pg/StartPay/";
const WEBGATE: &str = "https://ir.zarinpal.com/pg/services/WebGate/wsdl";

/// What the buyer sees when they give up.
pub const CANCELLED_MESSAGE: &str = "تراکنش توسط خریدار لغو شده است.";

/// Which Zarinpal service the driver talks to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// The v4 REST API.
    Normal,
    /// The v4 REST API's sandbox.
    Sandbox,
    /// The Zaringate SOAP gateway.
    Zaringate,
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
            "sandbox" => Some(Self::Sandbox),
            "zaringate" => Some(Self::Zaringate),
            _ => None,
        }
    }

    /// The address a payment starts at, and the one it's verified at.
    fn api(self) -> (&'static str, &'static str) {
        match self {
            Self::Normal => (REST_REQUEST, REST_VERIFY),
            Self::Sandbox => (SANDBOX_REQUEST, SANDBOX_VERIFY),
            Self::Zaringate => (WEBGATE, WEBGATE),
        }
    }

    /// The payment page, which the authority finishes.
    fn pay(self) -> (&'static str, &'static str) {
        match self {
            Self::Normal => (START_PAY, ""),
            Self::Sandbox => (SANDBOX_START_PAY, ""),
            Self::Zaringate => (START_PAY, "/ZarinGate"),
        }
    }
}

/// The `zarinpal` gateway.
pub struct Zarinpal {
    config: ZarinpalConfig,
    mode: Mode,
    timeout: Duration,
}

impl Zarinpal {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "zarinpal";

    /// Build the driver from the gateway's settings and the application's.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`] error when the merchant code is
    /// unset or the mode isn't `normal`, `sandbox` or `zaringate`.
    pub fn new(config: ZarinpalConfig, settings: &Settings) -> Result<Self> {
        if config
            .merchant_id
            .as_ref()
            .is_none_or(|secret| secret.expose().trim().is_empty())
        {
            return Err(Error::config(
                "`MULTIPAY_ZARINPAL_MERCHANT_ID` is unset, so `zarinpal` has no merchant code",
            )
            .with_gateway(Self::NAME));
        }
        let mode = Mode::parse(config.mode.as_deref()).ok_or_else(|| {
            Error::config(format!(
                "`MULTIPAY_ZARINPAL_MODE` is `{}`, and Zarinpal is reached over `normal`, `sandbox` or `zaringate`",
                config.mode.as_deref().unwrap_or_default().trim()
            ))
            .with_gateway(Self::NAME)
        })?;

        Ok(Self {
            config,
            mode,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The merchant code every request is signed with.
    fn merchant(&self) -> &str {
        self.config
            .merchant_id
            .as_ref()
            .map_or("", |secret| secret.expose())
    }

    /// What the buyer is paying for: the invoice's description, or the configured one.
    fn description<'a>(&'a self, invoice: &'a Invoice) -> Cow<'a, str> {
        support::detail(invoice, &["description"])
            .and_then(support::text)
            .filter(|text| !text.trim().is_empty())
            .or_else(|| self.config.description.as_deref().map(Cow::from))
            .unwrap_or_default()
    }

    /// Start a payment over the REST API and read the authority it answers with.
    async fn request_rest(
        &self,
        invoice: &Invoice,
        amount: Money,
        callback: &str,
    ) -> Result<String> {
        let body = json!({
            "merchant_id": self.merchant(),
            "amount": amount.minor(),
            "currency": "IRR", // Rials, as the invoice was turned into: the gateway would read tomans without this.
            "callback_url": callback,
            "description": self.description(invoice),
            "metadata": metadata(invoice),
        });
        let answer = self
            .rest(
                self.mode.api().0,
                Stage::Purchase,
                Stakes::MovesNothing,
                &body,
            )
            .await?;

        if !errors_present(&answer) && support::integer_of(&answer["data"], &["code"]) == Some(100)
        {
            return support::text_of(&answer["data"], &["authority"])
                .map(|authority| authority.trim().to_owned())
                .filter(|authority| !authority.is_empty())
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Refused,
                        Stage::Purchase,
                        "the gateway's answer names no authority",
                    )
                    .with_gateway(Self::NAME)
                    .with_provider_code("100")
                });
        }

        Err(refusal(
            Stage::Purchase,
            &answer,
            "the gateway didn't accept the payment",
        ))
    }

    /// Send a JSON body to a REST address and read the answer.
    ///
    /// The PHP driver sends with `http_errors => false` and reads the v4 error object whatever
    /// the HTTP status, so a `4xx` that carries `data` or `errors` is returned to the caller to
    /// classify by its provider code; only an answer that isn't JSON falls back to the shared
    /// HTTP-status classification.
    async fn rest(&self, url: &str, stage: Stage, stakes: Stakes, body: &Value) -> Result<Value> {
        let response = http::client()
            .post(url)
            .header("Content-Type", "application/json")
            .json(body)
            .timeout(self.timeout)
            .send()
            .await
            .map_err(|error| {
                http::classify_transport(Self::NAME, stage, error).with_stage(stage)
            })?;

        if response.successful() {
            return support::json_of(Self::NAME, stage, stakes, &response);
        }
        if let Ok(answer) = response.json::<Value>()
            && (errors_present(&answer) || answer.get("data").is_some_and(|data| !data.is_null()))
        {
            return Ok(answer);
        }
        support::checked(Self::NAME, stage, stakes, &response, None)?;

        support::json_of(Self::NAME, stage, stakes, &response)
    }

    /// Call the Zaringate gateway and read its XML answer.
    async fn webgate(
        &self,
        call: &str,
        fields: &[(&str, &str)],
        stage: Stage,
        stakes: Stakes,
    ) -> Result<String> {
        support::text_request(
            Self::NAME,
            stage,
            stakes,
            http::client()
                .post(WEBGATE)
                .header("Content-Type", "text/xml; charset=utf-8")
                .header("SOAPAction", format!("#{call}"))
                .timeout(self.timeout)
                .body(envelope(call, fields), "text/xml; charset=utf-8"),
        )
        .await
    }

    /// Start a payment over Zaringate and read the authority it answers with.
    async fn request_zaringate(
        &self,
        invoice: &Invoice,
        amount: Money,
        callback: &str,
    ) -> Result<String> {
        let detail = |name: &str| {
            support::detail(invoice, &[name])
                .and_then(support::text)
                .map(|text| text.trim().to_owned())
                .unwrap_or_default()
        };
        let amount = amount.minor().to_string();
        let description = self.description(invoice);
        let merchant = self.merchant();
        // `PaymentRequest`'s schema order in the WebGate WSDL, which document/literal SOAP
        // requires: MerchantID, Amount, Description, Email, Mobile, CallbackURL.
        let fields = [
            ("MerchantID", merchant),
            ("Amount", &amount),
            ("Description", description.as_ref()),
            ("Email", &detail("email")),
            ("Mobile", &detail("mobile")),
            ("CallbackURL", callback),
        ];
        let answer = self
            .webgate(
                "PaymentRequest",
                &fields,
                Stage::Purchase,
                Stakes::MovesNothing,
            )
            .await?;
        let status = status(&answer).ok_or_else(|| no_status(Stage::Purchase))?;

        if status == 100 {
            return xml_text(&answer, "Authority")
                .map(str::trim)
                .filter(|authority| !authority.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Refused,
                        Stage::Purchase,
                        "the gateway's answer names no authority",
                    )
                    .with_gateway(Self::NAME)
                    .with_provider_code("100")
                });
        }

        Err(provider_refusal(Stage::Purchase, status, None, None))
    }

    /// Confirm a payment over the REST API.
    async fn verify_rest(&self, request: &VerifyRequest, amount: Money) -> Result<Receipt> {
        let body = json!({
            "merchant_id": self.merchant(),
            "amount": amount.minor(),
            "authority": request.transaction_id,
        });
        let answer = self
            .rest(self.mode.api().1, Stage::Verify, Stakes::MovesMoney, &body)
            .await?;
        let code = support::integer_of(&answer["data"], &["code"]).ok_or_else(|| {
            refusal(
                Stage::Verify,
                &answer,
                "the gateway's answer carries no status",
            )
        })?;
        let data = &answer["data"];

        match code {
            100 => {
                // The PHP driver only accepts the answer when `ref_id` is present, as well as a
                // code of 100 or 101.
                let Some(ref_id) = support::text_of(data, &["ref_id"]) else {
                    return Err(Error::new(
                        ErrorKind::Refused,
                        Stage::Verify,
                        "the gateway's answer names no `ref_id`",
                    )
                    .with_gateway(Self::NAME)
                    .with_provider_code("100")
                    .with_transaction_id(&request.transaction_id));
                };
                receipt(request, data, &ref_id, amount)
            }
            101 => Err(already_verified(request).with_provider_code(code.to_string())),
            _ => Err(refusal(
                Stage::Verify,
                &answer,
                "the gateway didn't confirm the payment",
            )
            .with_transaction_id(&request.transaction_id)),
        }
    }

    /// Confirm a payment over Zaringate.
    async fn verify_zaringate(&self, request: &VerifyRequest, amount: Money) -> Result<Receipt> {
        let amount_text = amount.minor().to_string();
        let merchant = self.merchant();
        let fields = [
            ("MerchantID", merchant),
            ("Authority", request.transaction_id.as_str()),
            ("Amount", amount_text.as_str()),
        ];
        let answer = self
            .webgate(
                "PaymentVerification",
                &fields,
                Stage::Verify,
                Stakes::MovesMoney,
            )
            .await?;
        let code = status(&answer).ok_or_else(|| no_status(Stage::Verify))?;

        match code {
            100 => {
                let mut receipt = Receipt::new(&request.transaction_id);
                receipt.reference_id = xml_text(&answer, "RefID").map(str::trim).map(str::to_owned);
                // Zaringate reports tomans, so both reach the buyer's statement in rials.
                let rials = if amount.currency() == Currency::Irt {
                    amount.minor().checked_mul(10)
                } else {
                    Some(amount.minor())
                };
                receipt.amount = support::paid(Self::NAME, request, rials)?;

                Ok(receipt)
            }
            101 => Err(already_verified(request).with_provider_code(code.to_string())),
            _ => Err(provider_refusal(
                Stage::Verify,
                code,
                None,
                Some(&request.transaction_id),
            )),
        }
    }
}

/// What the invoice says about the buyer, which the REST API reads as `metadata`.
///
/// The PHP driver's `metadata()` copies mobile and email out of the invoice's details and then
/// merges the whole details map, so every detail (including `mobile`, `email`, `orderId` and
/// `order_id`) travels as the invoice named it.
fn metadata(invoice: &Invoice) -> Value {
    let mut metadata = Map::new();

    for (name, value) in &invoice.details {
        metadata.insert(name.clone(), value.clone());
    }
    for name in ["mobile", "email"] {
        if let Some(text) = support::detail(invoice, &[name]).and_then(support::text)
            && !text.trim().is_empty()
        {
            metadata.insert(name.to_owned(), Value::String(text.into_owned()));
        }
    }

    Value::Object(metadata)
}

/// A SOAP envelope for one Zaringate call, whose elements live in the gateway's namespace.
fn envelope(call: &str, fields: &[(&str, &str)]) -> String {
    let body = fields
        .iter()
        .map(|(name, value)| {
            format!(
                "<{name}>{}</{name}>",
                value
                    .replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;")
            )
        })
        .collect::<String>();

    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>\
           <soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/"><soap:Body>\
           <{call} xmlns="http://zarinpal.com/">{body}</{call}></soap:Body></soap:Envelope>"#
    )
}

/// The gateway's status in a Zaringate answer, or `None` when the answer carries none.
fn status(answer: &str) -> Option<i64> {
    xml_text(answer, "Status").and_then(|status| status.trim().parse().ok())
}

/// The text of the first element with this local name, whatever its namespace and prefix.
///
/// It reads well-formed SOAP answers. It doesn't decode entities, which the numbers and codes
/// it reads never contain.
fn xml_text<'a>(xml: &'a str, local: &str) -> Option<&'a str> {
    let mut cursor = 0;
    let mut depth = 0usize;
    let mut found: Option<(usize, usize)> = None;

    while let Some(open) = xml[cursor..].find('<') {
        let start = cursor + open;
        let inside_start = start + 1;
        let end = match xml[inside_start..].chars().next() {
            Some('!') if xml[inside_start..].starts_with("!--") => {
                xml[start + 4..].find("-->")? + start + 4 + 2
            }
            Some('!') if xml[inside_start..].starts_with("![CDATA[") => {
                xml[start + 9..].find("]]>")? + start + 9 + 2
            }
            _ => xml[inside_start..].find('>')? + inside_start,
        };
        let inside = &xml[inside_start..end];
        cursor = end + 1;

        if inside.starts_with('?') {
            continue;
        }
        if let Some(name) = inside.strip_prefix('/') {
            if found.is_some_and(|(at, _)| at == depth)
                && name
                    .rsplit_once(':')
                    .map_or(name, |(_, local_name)| local_name)
                    == local
            {
                return Some(&xml[found?.1..start]);
            }
            depth = depth.saturating_sub(1);
            continue;
        }

        let tag = inside.trim_end_matches('/');
        let name = tag.split([' ', '\t', '\n', '\r']).next()?;
        let name = name
            .rsplit_once(':')
            .map_or(name, |(_, local_name)| local_name);

        if inside.ends_with('/') {
            if name == local {
                return Some("");
            }
        } else {
            depth += 1;
            if name == local && found.is_none() {
                found = Some((depth, cursor));
            }
        }
    }

    None
}

/// The receipt of a payment the REST API confirmed, with its paid amount checked.
fn receipt(
    request: &VerifyRequest,
    data: &Value,
    reference_id: &str,
    amount: Money,
) -> Result<Receipt> {
    let mut receipt = Receipt::new(&request.transaction_id);

    receipt.reference_id = Some(reference_id.trim().to_owned());
    receipt.card_pan_masked = support::text_of(data, &["card_pan"])
        .map(|card| card.trim().to_owned())
        .filter(|card| !card.is_empty());
    // The REST API reports rials; a toman amount still reaches the statement in rials.
    let rials = if amount.currency() == Currency::Irt {
        amount.minor().checked_mul(10)
    } else {
        Some(amount.minor())
    };
    receipt.amount = support::paid(Zarinpal::NAME, request, rials)?;
    // The PHP driver keeps these fields on the receipt's details.
    for name in [
        "code",
        "message",
        "card_hash",
        "card_pan",
        "ref_id",
        "fee_type",
        "fee",
        "order_id",
    ] {
        if let Some(value) = support::field(data, &[name]) {
            receipt.details.insert(name.to_owned(), value.clone());
        }
    }

    Ok(receipt)
}

/// Whether a REST answer carries the gateway's `errors`, as PHP's `!empty($result['errors'])`
/// reads it.
fn errors_present(answer: &Value) -> bool {
    match answer.get("errors") {
        None | Some(Value::Null) => false,
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(fields)) => !fields.is_empty(),
        Some(Value::String(text)) => !text.is_empty() && text != "0",
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_i64() != Some(0),
    }
}

/// The `ErrorKind` Zarinpal's code stands for, where the code says more than a refusal.
fn kind_for(code: i64) -> ErrorKind {
    match code {
        -10 | -11 | -15 | -53 => ErrorKind::AuthFailed,
        -12 => ErrorKind::RateLimited,
        -50 => ErrorKind::AmountMismatch,
        -52 => ErrorKind::Transient,
        _ => ErrorKind::Refused,
    }
}

/// What Zarinpal says about one of its status codes, as the PHP strategies translate them.
fn status_message(code: i64) -> Option<&'static str> {
    Some(match code {
        100 => "تراکنش با موفقیت انجام گردید",
        101 => "عملیات پرداخت موفق بوده و قبلا عملیات وریفای تراکنش انجام شده است",
        -9 => "خطای اعتبار سنجی - مقادیر ورودی ها را کنترل کنید!",
        -10 => "ای پی و یا مرچنت کد پذیرنده صحیح نمی باشد",
        -11 => "مرچنت کد فعال نیست لطفا با تیم پشتیبانی ما تماس بگیرید",
        -12 => "تلاش بیش از حد در یک بازه زمانی کوتاه",
        -15 => "ترمینال شما به حالت تعلیق در آمده با تیم پشتیبانی تماس بگیرید",
        -16 => "سطح تایید پذیرنده پایین تر از سطح نقره ای می باشد",
        -18 => "دامنه callback با دامنه ثبت شده یکسان نمی باشد",
        -30 => "اجازه دسترسی به تسویه اشتراکی شناور ندارید",
        -31 => "حساب بانکی تسویه را به پنل اضافه کنید مقادیر وارد شده برای تسهیم صحیح نمی باشد",
        -32 => "مقادیر وارد شده برای تسهیم صحیح نمی باشد",
        -33 => "درصد های وارد شده صحیح نمی باشد",
        -34 => "مبلغ از کل تراکنش بیشتر است",
        -35 => "تعداد افراد دریافت کننده تسهیم بیش از حد مجاز است",
        -39 => "Wages خطا دارد",
        -40 => "پارامترهای اضافی نامعتبر، expire_in معتبر نیست",
        -50 => "مبلغ پرداخت شده با مقدار مبلغ در وریفای متفاوت است",
        -51 => "پرداخت ناموفق",
        -52 => "خطای غیر منتظره با پشتیبانی تماس بگیرید",
        -53 => "اتوریتی برای این مرچنت کد نیست",
        -54 => "اتوریتی نامعتبر است",
        _ => return None,
    })
}

/// The message Zarinpal's code names, or the gateway's own wording for an unknown code.
const UNKNOWN_STATUS: &str =
    "خطای ناشناخته رخ داده است. در صورت کسر مبلغ از حساب حداکثر پس از 72 ساعت به حسابتان برمیگردد";

/// A refusal by provider code: the message PHP's `translateStatus` gives, or the gateway's own
/// message when the code isn't in the table.
fn provider_refusal(
    stage: Stage,
    code: i64,
    api_message: Option<String>,
    transaction_id: Option<&str>,
) -> Error {
    let message = status_message(code)
        .map(str::to_owned)
        .or_else(|| {
            api_message
                .map(|message| message.trim().to_owned())
                .filter(|message| !message.is_empty())
        })
        .unwrap_or_else(|| UNKNOWN_STATUS.to_owned());
    let error = Error::new(kind_for(code), stage, http::summarize(&message))
        .with_gateway(Zarinpal::NAME)
        .with_provider_code(code.to_string());

    match transaction_id {
        Some(transaction_id) => error.with_transaction_id(transaction_id),
        None => error,
    }
}

/// The gateway's refusal of a REST answer: its code and message, from `data` or from `errors`.
fn refusal(stage: Stage, answer: &Value, fallback: &str) -> Error {
    let errors = answer.get("errors");
    let first = errors
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .or_else(|| errors.filter(|value| value.is_object()));
    let code = first
        .and_then(|error| support::integer_of(error, &["code"]))
        .or_else(|| support::integer_of(&answer["data"], &["code"]));
    let message = first
        .and_then(|error| support::text_of(error, &["message"]))
        .or_else(|| support::text_of(&answer["data"], &["message"]))
        .map(|message| message.into_owned());

    match code {
        Some(code) => provider_refusal(stage, code, message, None),
        None => Error::new(
            ErrorKind::Refused,
            stage,
            http::summarize(
                &message
                    .filter(|message| !message.trim().is_empty())
                    .unwrap_or_else(|| fallback.to_owned()),
            ),
        )
        .with_gateway(Zarinpal::NAME),
    }
}

/// The payment was confirmed before.
fn already_verified(request: &VerifyRequest) -> Error {
    Error::new(
        ErrorKind::AlreadyVerified,
        Stage::Verify,
        "the payment was verified before",
    )
    .with_gateway(Zarinpal::NAME)
    .with_transaction_id(&request.transaction_id)
}

/// The gateway's answer carries no status, so nothing is known about the payment.
fn no_status(stage: Stage) -> Error {
    Error::new(
        if stage.moves_money() {
            ErrorKind::Uncertain
        } else {
            ErrorKind::Transient
        },
        stage,
        "the gateway's answer carries no status",
    )
    .with_gateway(Zarinpal::NAME)
}

/// The invoice's total in rials, which the REST API is told they are.
fn rials(amount: Result<Money>) -> Result<Money> {
    amount
        .and_then(|total| total.to_rial())
        .map_err(|error| error.with_gateway(Zarinpal::NAME))
}

/// The invoice's total in whole tomans, the unit Zaringate counts in.
fn tomans(amount: Result<Money>) -> Result<Money> {
    amount
        .and_then(|total| total.to_toman())
        .map_err(|error| error.with_gateway(Zarinpal::NAME))
}

/// The invoice's total in the unit the mode counts in.
fn amount(mode: Mode, total: Result<Money>) -> Result<Money> {
    match mode {
        Mode::Zaringate => tomans(total),
        _ => rials(total),
    }
}

impl Driver for Zarinpal {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("Authority")
            .map(str::trim)
            .filter(|authority| !authority.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `Authority`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_ZARINPAL_CALLBACK_URL",
            )?;
            let amount = amount(self.mode, invoice.check())?;
            let authority = match self.mode {
                Mode::Zaringate => self.request_zaringate(invoice, amount, callback).await?,
                _ => self.request_rest(invoice, amount, callback).await?,
            };
            let (page, suffix) = self.mode.pay();

            Ok(PurchaseResult {
                transaction_id: authority.clone(),
                action: PaymentAction::Redirect(format!("{page}{authority}{suffix}")),
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            if request
                .callback
                .get("Status")
                .is_some_and(|status| status.eq_ignore_ascii_case("NOK"))
            {
                return Err(
                    Error::new(ErrorKind::UserCancelled, Stage::Verify, CANCELLED_MESSAGE)
                        .with_gateway(Self::NAME)
                        .with_transaction_id(&request.transaction_id),
                );
            }

            // The PHP driver prefers the stored transaction id, falling back to the callback's
            // `Authority` only when the application kept none.
            let stored = request.transaction_id.trim();
            let authority = if stored.is_empty() {
                request
                    .callback
                    .get("Authority")
                    .map(str::trim)
                    .filter(|authority| !authority.is_empty())
                    .unwrap_or(stored)
            } else {
                stored
            };
            let request = VerifyRequest {
                transaction_id: authority.to_owned(),
                ..request.clone()
            };
            let request = &request;

            let amount = amount(
                self.mode,
                request.expected_amount()?.ok_or_else(|| {
                    Error::validation(
                        Stage::Verify,
                        "the payment's amount isn't known, so `zarinpal` can't confirm it",
                    )
                    .with_gateway(Self::NAME)
                    .with_transaction_id(&request.transaction_id)
                }),
            )?;

            match self.mode {
                Mode::Zaringate => self.verify_zaringate(request, amount).await,
                _ => self.verify_rest(request, amount).await,
            }
        })
    }
}

impl fmt::Debug for Zarinpal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Zarinpal")
            .field("mode", &self.mode)
            .field(
                "callback_url",
                &self
                    .config
                    .callback_url
                    .as_deref()
                    .map_or("missing", |_| "set"),
            )
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::testing::{settings, with_env};
    use crate::error::ErrorKind;
    use crate::money::Currency;
    use crate::types::PaymentAction;
    use laravel::http::client;

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(12_500, Currency::Irr))
            .detail("mobile", "09121234567")
            .detail("orderId", serde_json::json!(41))
    }

    fn env(mode: Option<&'static str>) -> Vec<(&'static str, &'static str)> {
        let vars = vec![
            ("MULTIPAY_ZARINPAL_MERCHANT_ID", "merchant-secret"),
            (
                "MULTIPAY_ZARINPAL_CALLBACK_URL",
                "https://shop.test/callback",
            ),
        ];
        let mode = mode
            .map(|mode| vec![("MULTIPAY_ZARINPAL_MODE", mode)])
            .unwrap_or_default();

        [vars, mode].concat()
    }

    async fn driver() -> Zarinpal {
        Zarinpal::new(
            laravel::config().section::<ZarinpalConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn verify_request(amount: Option<i64>) -> VerifyRequest {
        let request = VerifyRequest::new(
            "A1",
            Callback::from_pairs([("Authority", "A1"), ("Status", "OK")]),
        );

        match amount {
            Some(amount) => request.expect(Money::from_minor(amount, Currency::Irr)),
            None => request,
        }
    }

    #[tokio::test]
    async fn a_rest_purchase_sends_rials_and_redirects_to_the_payment_page() {
        with_env(env(None), || async {
            let http = laravel::http::client::fake().with(
                "api.zarinpal.com/*",
                laravel::http::client::response()
                    .json(json!({ "data": { "code": 100, "authority": "A1" } })),
            );
            let driver = driver().await;
            let purchase = Driver::purchase(
                &driver,
                &invoice().callback_url("https://shop.test/other?x=1"),
            )
            .await
            .unwrap();

            http.assert_sent(|request| {
                let body = request.json::<Value>().unwrap();
                request.url() == "https://api.zarinpal.com/pg/v4/payment/request.json"
                    && request.header("content-type") == Some("application/json")
                    && body["merchant_id"] == "merchant-secret"
                    && body["amount"] == 12_500
                    && body["currency"] == "IRR"
                    && body["callback_url"] == "https://shop.test/other?x=1"
                    && body["metadata"]["mobile"] == "09121234567"
                    && body["metadata"]["orderId"] == 41
                    && body["metadata"].get("order_id").is_none()
                    && body.get("description").is_some()
            });
            assert_eq!(purchase.transaction_id, "A1");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect("https://www.zarinpal.com/pg/StartPay/A1".to_owned())
            );

            let toman = Driver::purchase(
                &driver,
                &Invoice::new().amount(Money::from_minor(1_250, Currency::Irt)),
            )
            .await
            .unwrap();
            assert_eq!(
                toman.transaction_id, "A1",
                "the fake answers again, and the toman invoice became rials"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_toman_invoice_becomes_rials() {
        with_env(env(None), || async {
            let http = laravel::http::client::fake().with(
                "api.zarinpal.com/*",
                laravel::http::client::response()
                    .json(json!({ "data": { "code": 100, "authority": "A1" } })),
            );

            Driver::purchase(
                &driver().await,
                &Invoice::new().amount(Money::from_minor(1_250, Currency::Irt)),
            )
            .await
            .unwrap();

            http.assert_sent(|request| request.json::<Value>().unwrap()["amount"] == 12_500);
        })
        .await;
    }

    #[tokio::test]
    async fn odd_rials_and_a_missing_callback_are_refused_before_any_request() {
        with_env(
            vec![
                ("MULTIPAY_ZARINPAL_MERCHANT_ID", "merchant-secret"),
                ("MULTIPAY_ZARINPAL_MODE", "zaringate"),
                (
                    "MULTIPAY_ZARINPAL_CALLBACK_URL",
                    "https://shop.test/callback",
                ),
            ],
            || async {
                let http = laravel::http::client::fake();
                let driver = driver().await;
                let odd = Driver::purchase(
                    &driver,
                    &Invoice::new().amount(Money::from_minor(12_501, Currency::Irr)),
                )
                .await
                .unwrap_err();

                assert_eq!(
                    odd.kind(),
                    ErrorKind::Validation,
                    "Zaringate counts in tomans"
                );
                assert_eq!(odd.gateway(), Some("zarinpal"));
                http.assert_nothing_sent();
            },
        )
        .await;

        with_env(
            vec![("MULTIPAY_ZARINPAL_MERCHANT_ID", "merchant-secret")],
            || async {
                let error = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config);
                assert!(error.message().contains("MULTIPAY_ZARINPAL_CALLBACK_URL"));
            },
        )
        .await;
    }

    #[tokio::test]
    async fn a_rest_purchase_the_gateway_refuses_carries_its_code() {
        with_env(env(None), || async {
            let _http = laravel::http::client::fake().with(
                "api.zarinpal.com/*",
                json!({ "data": { "code": -10, "message": "merchant not found" }, "errors": [{ "code": -10, "message": "Inactive merchant id" }] }),
            );

            let error = Driver::purchase(&driver().await, &invoice()).await.unwrap_err();

            assert_eq!(error.kind(), ErrorKind::AuthFailed);
            assert_eq!(error.provider_code(), Some("-10"));
            assert_eq!(error.message(), "ای پی و یا مرچنت کد پذیرنده صحیح نمی باشد");
            assert_eq!(error.gateway(), Some("zarinpal"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_rest_verify_reads_the_receipt_and_checks_the_amount() {
        with_env(env(None), || async {
            let http = laravel::http::client::fake().with(
                "api.zarinpal.com/*",
                client::sequence()
                    .push(json!({
                        "data": { "code": 100, "ref_id": 123456789, "card_pan": "5022-29**-****-1569", "card_hash": "abc123", "message": "paid" }
                    }))
                    .push(json!({ "data": { "code": -50, "message": "paid amount differs from the amount in verify" } })),
            );
            let driver = driver().await;
            let receipt = Driver::verify(&driver, &verify_request(Some(12_500))).await.unwrap();

            http.assert_sent(|request| {
                let body = request.json::<Value>().unwrap();
                request.url() == "https://api.zarinpal.com/pg/v4/payment/verify.json"
                    && body["merchant_id"] == "merchant-secret"
                    && body["amount"] == 12_500
                    && body["authority"] == "A1"
            });
            assert_eq!(receipt.transaction_id, "A1");
            assert_eq!(receipt.reference_id.as_deref(), Some("123456789"));
            assert_eq!(receipt.card_pan_masked.as_deref(), Some("5022-29**-****-1569"));
            assert_eq!(receipt.amount, Some(Money::from_minor(12_500, Currency::Irr)));
            assert_eq!(receipt.get_detail("card_hash"), Some(&json!("abc123")));
            assert_eq!(receipt.get_detail("card_pan"), Some(&json!("5022-29**-****-1569")));
            assert_eq!(receipt.get_detail("code"), Some(&json!(100)));

            let mismatch = Driver::verify(
                &driver,
                &VerifyRequest::new("A1", Callback::from_pairs([("Authority", "A1")]))
                    .with_invoice(Invoice::new().amount(Money::from_minor(900, Currency::Irt))),
            )
            .await
            .unwrap_err();

            assert_eq!(mismatch.kind(), ErrorKind::AmountMismatch);
            assert_eq!(mismatch.provider_code(), Some("-50"));
            assert_eq!(mismatch.gateway(), Some("zarinpal"));
            assert_eq!(mismatch.transaction_id(), Some("A1"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_rest_verify_that_ran_before_and_one_the_gateway_refuses() {
        with_env(env(None), || async {
            let _http = laravel::http::client::fake().with(
                "api.zarinpal.com/*",
                json!({ "data": { "code": 101, "message": "verified before" } }),
            );
            let driver = driver().await;
            let again = Driver::verify(&driver, &verify_request(Some(12_500)))
                .await
                .unwrap_err();

            assert_eq!(again.kind(), ErrorKind::AlreadyVerified);
            assert_eq!(again.provider_code(), Some("101"));
            assert_eq!(again.transaction_id(), Some("A1"));
            assert_eq!(again.gateway(), Some("zarinpal"));
        })
        .await;

        with_env(env(None), || async {
            let _http = laravel::http::client::fake().with(
                "api.zarinpal.com/*",
                json!({ "data": { "code": -51, "message": "payment failed" }, "errors": [{ "code": -51, "message": "payment failed" }] }),
            );
            let error = Driver::verify(&driver().await, &verify_request(Some(12_500)))
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Refused);
            assert_eq!(error.provider_code(), Some("-51"));
            assert_eq!(error.transaction_id(), Some("A1"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_verify_without_a_known_amount_is_refused_before_any_request() {
        with_env(env(None), || async {
            let http = laravel::http::client::fake();
            let error = Driver::verify(&driver().await, &verify_request(None))
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Verify);
            http.assert_nothing_sent();
        })
        .await;
    }

    #[tokio::test]
    async fn a_cancelled_buyer_and_a_forged_authority_are_told_apart() {
        with_env(env(None), || async {
            let http = laravel::http::client::fake();
            let driver = driver().await;
            let cancelled = Driver::verify(
                &driver,
                &VerifyRequest::new(
                    "A1",
                    Callback::from_pairs([("Authority", "A1"), ("Status", "NOK")]),
                ),
            )
            .await
            .unwrap_err();

            assert!(cancelled.is_user_cancelled());
            assert_eq!(cancelled.message(), CANCELLED_MESSAGE);
            assert_eq!(cancelled.transaction_id(), Some("A1"));
            http.assert_nothing_sent();

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_query("?Authority=A1&Status=OK"))
                    .unwrap(),
                "A1"
            );
            for callback in [Callback::new(), Callback::from_pairs([("Authority", " ")])] {
                let missing = driver.extract_transaction_id(&callback).unwrap_err();

                assert_eq!(missing.kind(), ErrorKind::Validation);
                assert_eq!(missing.stage(), Stage::Callback);
                assert_eq!(missing.gateway(), Some("zarinpal"));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_missing_stored_authority_falls_back_to_the_callback() {
        with_env(env(None), || async {
            let http = laravel::http::client::fake().with(
                "api.zarinpal.com/*",
                json!({ "data": { "code": 100, "ref_id": "R1" } }),
            );
            let request = VerifyRequest::new(
                "",
                Callback::from_pairs([("Authority", "A1"), ("Status", "OK")]),
            )
            .expect(Money::from_minor(12_500, Currency::Irr));
            let receipt = Driver::verify(&driver().await, &request).await.unwrap();

            assert_eq!(receipt.transaction_id, "A1");
            assert_eq!(receipt.reference_id.as_deref(), Some("R1"));
            http.assert_sent(|request| request.json::<Value>().unwrap()["authority"] == "A1");
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_verify_answer_is_uncertain_and_a_lost_purchase_is_transient() {
        for (fake, kind) in [
            (
                laravel::http::client::response().status(500).into(),
                ErrorKind::Uncertain,
            ),
            (
                laravel::http::client::failed_connection(),
                ErrorKind::Uncertain,
            ),
        ] {
            with_env(env(None), || async {
                let http = laravel::http::client::fake().with("api.zarinpal.com/*", fake);
                let error = Driver::verify(&driver().await, &verify_request(Some(12_500)))
                    .await
                    .unwrap_err();

                assert_eq!(error.kind(), kind, "{error}");
                assert_eq!(error.gateway(), Some("zarinpal"));
                http.assert_sent_count(1);
            })
            .await;
        }

        for fake in [
            laravel::http::client::response().status(500).into(),
            laravel::http::client::failed_connection(),
        ] {
            with_env(env(None), || async {
                let http = laravel::http::client::fake().with("api.zarinpal.com/*", fake);
                let error = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Transient, "{error}");
                assert!(!error.is_uncertain());
                http.assert_sent_count(1);
            })
            .await;
        }
    }

    #[tokio::test]
    async fn the_sandbox_mode_talks_to_the_sandbox() {
        with_env(env(Some("sandbox")), || async {
            let http = laravel::http::client::fake()
                .with(
                    "sandbox.zarinpal.com/pg/v4/payment/request.json",
                    json!({ "data": { "code": 100, "authority": "S1" } }),
                )
                .with(
                    "sandbox.zarinpal.com/pg/v4/payment/verify.json",
                    json!({ "data": { "code": 100, "ref_id": "S1" } }),
                );
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(
                purchase.action,
                PaymentAction::Redirect("https://sandbox.zarinpal.com/pg/StartPay/S1".to_owned())
            );
            Driver::verify(&driver().await, &verify_request(Some(12_500)))
                .await
                .unwrap();
            let urls = http
                .sent()
                .iter()
                .map(|request| request.url().to_owned())
                .collect::<Vec<_>>();

            assert_eq!(
                urls,
                [
                    "https://sandbox.zarinpal.com/pg/v4/payment/request.json",
                    "https://sandbox.zarinpal.com/pg/v4/payment/verify.json",
                ]
            );
        })
        .await;
    }

    #[tokio::test]
    async fn the_zaringate_mode_sends_soap_and_reads_its_answer() {
        with_env(env(Some("zaringate")), || async {
            let http = laravel::http::client::fake()
                .with(
                    "ir.zarinpal.com/*",
                    client::response().body(r#"<?xml version="1.0"?><soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/"><soap:Body>
                        <ns1:PaymentRequestResponse xmlns:ns1="http://zarinpal.com/"><ns1:Status>100</ns1:Status><ns1:Authority>A1</ns1:Authority></ns1:PaymentRequestResponse>
                    </soap:Body></soap:Envelope>"#),
                )
                .with(
                    "api.zarinpal.com/*",
                    client::response().body("a REST answer, which zaringate never reads"),
                );
            let purchase = Driver::purchase(
                &driver().await,
                &invoice().detail("email", "a&b <c>@shop.test").detail("description", "Book <& pen"),
            )
            .await
            .unwrap();

            http.assert_sent(|request| {
                let body = String::from_utf8_lossy(request.body()).into_owned();
                let order = [
                    "<MerchantID>merchant-secret</MerchantID>",
                    "<Amount>1250</Amount>",
                    "<Description>Book &lt;&amp; pen</Description>",
                    "<Email>a&amp;b &lt;c&gt;@shop.test</Email>",
                    "<Mobile>09121234567</Mobile>",
                    "<CallbackURL>https://shop.test/callback</CallbackURL>",
                ];
                let positions: Vec<usize> = order
                    .iter()
                    .map(|tag| body.find(tag).expect("the WSDL field is sent"))
                    .collect();
                request.url() == WEBGATE
                    && request.header("content-type") == Some("text/xml; charset=utf-8")
                    && request.header("soapaction") == Some("#PaymentRequest")
                    && body.contains("<PaymentRequest xmlns=\"http://zarinpal.com/\">")
                    && positions.windows(2).all(|pair| pair[0] < pair[1])
            });
            assert_eq!(purchase.transaction_id, "A1");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect("https://www.zarinpal.com/pg/StartPay/A1/ZarinGate".to_owned())
            );

            let xml = |status: &str| {
                format!(
                    r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/"><soap:Body><PaymentVerificationResponse xmlns="http://zarinpal.com/"><Status>{status}</Status><RefID> 765 </RefID></PaymentVerificationResponse></soap:Body></soap:Envelope>"#
                )
            };
            let verify_sent = |http: &laravel::http::client::HttpFake| {
                http.assert_sent(|request| {
                    let body = String::from_utf8_lossy(request.body()).into_owned();
                    request.header("soapaction") == Some("#PaymentVerification")
                        && body.contains("<Amount>1250</Amount>")
                        && body.contains("<Authority>A1</Authority>")
                });
            };

            let http = laravel::http::client::fake().with("ir.zarinpal.com/*", client::response().body(xml("100")));
            let receipt = Driver::verify(&driver().await, &verify_request(Some(12_500))).await.unwrap();
            assert_eq!(receipt.reference_id.as_deref(), Some("765"), "the text is trimmed");
            assert_eq!(receipt.card_pan_masked, None, "WebGate reports no card pan");
            assert_eq!(receipt.amount, Some(Money::from_minor(12_500, Currency::Irr)));
            verify_sent(&http);

            let http = laravel::http::client::fake().with("ir.zarinpal.com/*", client::response().body(xml("101")));
            let error = Driver::verify(&driver().await, &verify_request(Some(12_500))).await.unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AlreadyVerified);
            assert_eq!(error.provider_code(), Some("101"));
            verify_sent(&http);

            let _http = laravel::http::client::fake().with("ir.zarinpal.com/*", client::response().body(xml("-51")));
            let error = Driver::verify(&driver().await, &verify_request(Some(12_500))).await.unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Refused);
            assert_eq!(error.provider_code(), Some("-51"));
            assert_eq!(error.transaction_id(), Some("A1"));

            let http = laravel::http::client::fake().with(
                "ir.zarinpal.com/*",
                client::response().body("<soap:Envelope><soap:Body><soap:Fault><faultcode>soap:Server</faultcode></soap:Fault></soap:Body></soap:Envelope>"),
            );
            let error = Driver::verify(&driver().await, &verify_request(Some(12_500))).await.unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Uncertain, "a SOAP fault leaves the payment unknown");
            verify_sent(&http);
        })
        .await;
    }

    #[tokio::test]
    async fn a_refused_zaringate_purchase_and_a_lost_zaringate_purchase() {
        with_env(env(Some("zaringate")), || async {
            let _http = laravel::http::client::fake().with(
                "ir.zarinpal.com/*",
                client::response()
                    .body("<PaymentRequestResponse><Status>-11</Status></PaymentRequestResponse>"),
            );
            let error = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::AuthFailed);
            assert_eq!(error.provider_code(), Some("-11"));
            assert_eq!(
                error.message(),
                "مرچنت کد فعال نیست لطفا با تیم پشتیبانی ما تماس بگیرید"
            );

            let http = laravel::http::client::fake().with(
                "ir.zarinpal.com/*",
                client::response().body("<html>busy</html>"),
            );
            let error = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Transient, "{error}");
            http.assert_sent_count(1);
        })
        .await;
    }

    #[tokio::test]
    async fn the_xml_reader_finds_a_local_name_in_any_namespace() {
        let xml = r#"<a:Envelope xmlns:a="http://schemas.xmlsoap.org/soap/envelope/"><!-- <Status>-1</Status> --><a:Body><Status>
            100 </Status><b:Status xmlns:b="urn:x">-1</b:Status><Empty/></a:Body></a:Envelope>"#;

        assert_eq!(xml_text(xml, "Status"), Some("\n            100 "));
        assert_eq!(
            xml_text(xml, "status"),
            None,
            "the name is case-sensitive, as XML is"
        );
        assert_eq!(xml_text(xml, "Empty"), Some(""));
        assert_eq!(xml_text(xml, "Missing"), None);
        assert!(
            xml_text(xml, "Body").is_some_and(|body| body.trim_start().starts_with("<Status>"))
        );
    }

    #[tokio::test]
    async fn settings_the_driver_cannot_work_with_are_refused_when_it_is_built() {
        with_env(
            vec![(
                "MULTIPAY_ZARINPAL_CALLBACK_URL",
                "https://shop.test/callback",
            )],
            || async {
                let error = Zarinpal::new(
                    laravel::config().section::<ZarinpalConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config);
                assert!(error.message().contains("MULTIPAY_ZARINPAL_MERCHANT_ID"));
                assert_eq!(error.gateway(), Some("zarinpal"));
            },
        )
        .await;

        with_env(env(Some("ZarinGate")), || async {
            let error = Zarinpal::new(
                laravel::config().section::<ZarinpalConfig>().clone(),
                &settings(),
            )
            .unwrap();

            assert!(
                format!("{error:?}").contains("Zaringate"),
                "the mode is read case-insensitively"
            );
        })
        .await;

        with_env(env(Some("other")), || async {
            let error = Zarinpal::new(
                laravel::config().section::<ZarinpalConfig>().clone(),
                &settings(),
            )
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Config);
            assert!(error.message().contains("MULTIPAY_ZARINPAL_MODE"));
        })
        .await;
    }

    #[tokio::test]
    async fn debug_never_prints_the_merchant_code() {
        with_env(env(None), || async {
            let printed = format!("{:?}", driver().await);

            assert!(!printed.contains("merchant-secret"), "{printed}");
            assert!(printed.contains("Normal"));
        })
        .await;
    }
}
