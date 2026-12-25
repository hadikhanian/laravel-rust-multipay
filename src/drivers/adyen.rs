//! The `adyen` gateway driver: Adyen's Checkout API v71 Sessions.
//!
//! A session is created at `/v71/sessions` and the browser goes to the session's hosted page.
//! When Adyen sends the buyer back it carries a `sessionId` and a `redirectResult`; the result is
//! read at `/v71/payments/details`. The session's id is the transaction id from purchase to
//! callback and status, which `/v71/sessions/{sessionId}` reads back; the payment's
//! `pspReference` from verify is what a refund names.
//!
//! Webhooks are signed with HMAC-SHA256, using the hex-decoded HMAC key, over the fields Adyen
//! lists in its `hmacSignature` (`pspReference`, `originalReference`, `merchantAccountCode`,
//! `merchantReference`, the amount, the currency, the event code and success), and a
//! notification's `eventDate` is checked when it carries one.

use std::fmt;
use std::time::{Duration, SystemTime};

use base64::Engine as _;
use laravel::http::client;
use serde_json::{Value, json};

use crate::Settings;
use crate::config::AdyenConfig;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::money::Money;
use crate::secret::Secret;
use crate::types::{
    Callback, Invoice, PaymentAction, PaymentStatus, PurchaseResult, Receipt, RefundRequest,
    RefundResult, StatusResult, VerifyRequest, WebhookEvent,
};

const CAPABILITIES: &[Capability] = &[
    Capability::Purchase,
    Capability::Verify,
    Capability::Refund,
    Capability::Status,
    Capability::Webhook,
];

const TEST: &str = "https://checkout-test.adyen.com";

/// Adyen's gateway.
pub struct Adyen {
    config: AdyenConfig,
    base: String,
    timeout: Duration,
}

impl Adyen {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "adyen";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`] error naming the variable
    /// when the API key, the merchant account or the callback address is unset or unusable, or
    /// when the environment is unknown or a live one names no URL prefix.
    pub fn new(config: AdyenConfig, settings: &Settings) -> Result<Self> {
        if config.api_key.as_ref().is_none_or(Secret::is_empty) {
            return Err(Error::config(
                "`MULTIPAY_ADYEN_API_KEY` is unset, so the gateway can't authenticate",
            )
            .with_gateway(Self::NAME));
        }
        if config
            .merchant_account
            .as_deref()
            .is_none_or(|account| account.trim().is_empty())
        {
            return Err(Error::config(
                "`MULTIPAY_ADYEN_MERCHANT_ACCOUNT` is unset, so the gateway doesn't know the account",
            )
            .with_gateway(Self::NAME));
        }
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_ADYEN_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;
        let environment = config
            .environment
            .as_deref()
            .map(str::trim)
            .filter(|environment| !environment.is_empty())
            .unwrap_or("test");
        let base = match environment.to_ascii_lowercase().as_str() {
            "test" => TEST.to_owned(),
            "live" => {
                let prefix = config
                    .live_url_prefix
                    .as_deref()
                    .map(str::trim)
                    .filter(|prefix| !prefix.is_empty())
                    .ok_or_else(|| {
                        Error::config(
                            "`MULTIPAY_ADYEN_LIVE_URL_PREFIX` is unset, so the live gateway's address is unknown",
                        )
                        .with_gateway(Self::NAME)
                    })?;
                format!("https://{prefix}-checkout-live.adyen.com")
            }
            _ => {
                return Err(Error::config(format!(
                    "`MULTIPAY_ADYEN_ENVIRONMENT` is `{environment}`; pick `test` or `live`"
                ))
                .with_gateway(Self::NAME));
            }
        };

        Ok(Self {
            config,
            base,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The API key every request carries.
    fn key(&self) -> &str {
        self.config.api_key.as_ref().map_or("", Secret::expose)
    }

    /// The merchant account every request is billed under.
    fn account(&self) -> &str {
        self.config.merchant_account.as_deref().unwrap_or("")
    }

    /// Send a request as the account and read the gateway's JSON answer.
    async fn call(
        &self,
        stage: Stage,
        stakes: Stakes,
        request: client::PendingRequest,
    ) -> Result<Value> {
        let request = request
            .header("x-API-key", self.key())
            .accept_json()
            .timeout(self.timeout);

        support::json_request(Self::NAME, stage, stakes, request).await
    }

    /// Read a session by its id.
    async fn session(&self, stage: Stage, stakes: Stakes, id: &str) -> Result<Value> {
        self.call(
            stage,
            stakes,
            http::client().get(format!("{}/v71/sessions/{id}", self.base)),
        )
        .await
    }
}

impl fmt::Debug for Adyen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Adyen")
            .field("base", &self.base)
            .field("merchant_account", &self.config.merchant_account)
            .field("callback_url", &self.config.callback_url)
            .field("api_key", &self.config.api_key)
            .field("hmac_key", &self.config.hmac_key)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl Driver for Adyen {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("sessionId")
            .or_else(|| callback.get("session_id"))
            .filter(|id| !id.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `sessionId`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let total =
                support::iso(invoice.check()?).map_err(|error| error.with_gateway(Self::NAME))?;
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_ADYEN_CALLBACK_URL",
            )?;
            let reference = support::reference(invoice);
            let mut body = json!({
                "amount": { "currency": total.currency().code(), "value": total.minor() },
                "reference": reference,
                "returnUrl": callback,
                "merchantAccount": self.account(),
            });
            if let Some(country) =
                support::detail_text(invoice, &["country_code", "countryCode", "country"])
            {
                body["countryCode"] = Value::from(country);
            }
            if let Some(email) = support::detail_text(invoice, &["email", "shopper_email"]) {
                body["shopperEmail"] = Value::from(email);
            }
            if let Some(shopper) =
                support::detail_text(invoice, &["shopper_reference", "customer_id"])
            {
                body["shopperReference"] = Value::from(shopper);
            }
            let answer = self
                .call(
                    Stage::Purchase,
                    Stakes::MovesNothing,
                    http::client()
                        .post(format!("{}/v71/sessions", self.base))
                        .json(&body),
                )
                .await?;
            let id = support::text_of(&answer, &["id"])
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Transient,
                        Stage::Purchase,
                        "the gateway's answer names no session `id`",
                    )
                    .with_gateway(Self::NAME)
                })?
                .into_owned();
            let url = support::text_of(&answer, &["url"]).ok_or_else(|| {
                Error::new(
                    ErrorKind::Transient,
                    Stage::Purchase,
                    "the gateway's answer names no session `url`",
                )
                .with_gateway(Self::NAME)
            })?;

            Ok(PurchaseResult {
                transaction_id: id,
                action: PaymentAction::Redirect(support::page(Self::NAME, &url)?),
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let id = &request.transaction_id;
            let at = |error: Error| error.with_transaction_id(id);
            let redirect_result = request
                .callback
                .get("redirectResult")
                .or_else(|| request.callback.get("redirect_result"))
                .filter(|result| !result.trim().is_empty())
                .ok_or_else(|| {
                    at(Error::validation(
                        Stage::Verify,
                        "the callback names no `redirectResult` to read the payment result",
                    )
                    .with_gateway(Self::NAME))
                })?;
            let answer = self
                .call(
                    Stage::Verify,
                    Stakes::MovesMoney,
                    http::client()
                        .post(format!("{}/v71/payments/details", self.base))
                        .json(json!({ "details": { "redirectResult": redirect_result } })),
                )
                .await
                .map_err(at)?;
            let code = support::text_of(&answer, &["resultCode"])
                .unwrap_or_default()
                .into_owned();
            if code.eq_ignore_ascii_case("Cancelled") {
                return Err(at(Error::new(
                    ErrorKind::UserCancelled,
                    Stage::Verify,
                    "the buyer cancelled the payment at Adyen",
                )
                .with_gateway(Self::NAME)));
            }
            if !code.eq_ignore_ascii_case("Authorised") {
                return Err(at(Error::new(
                    ErrorKind::Refused,
                    Stage::Verify,
                    format!("Adyen says the payment result is `{code}`, not authorised"),
                )
                .with_gateway(Self::NAME)));
            }

            let paid = amount(&answer);
            if paid.is_none() && request.expected_amount()?.is_some() {
                return Err(at(Error::new(
                    ErrorKind::AmountMismatch,
                    Stage::Verify,
                    "the gateway's answer names no authorised amount to check the invoice against",
                )
                .with_gateway(Self::NAME)));
            }
            let mut receipt = Receipt::new(id);
            receipt.reference_id = support::text_of(&answer, &["pspReference"])
                .filter(|reference| !reference.is_empty())
                .map(String::from);
            receipt.amount = support::paid_in(Self::NAME, request, paid).map_err(at)?;
            if let Some(pan) = support::field(&answer, &["paymentMethod"])
                .and_then(|method| support::text_of(method, &["brand", "type"]))
                .filter(|brand| !brand.is_empty())
            {
                receipt
                    .details
                    .insert("payment_method".to_owned(), Value::from(pan.into_owned()));
            }

            Ok(receipt)
        })
    }

    fn refund<'a>(&'a self, request: &'a RefundRequest) -> BoxFuture<'a, Result<RefundResult>> {
        Box::pin(async move {
            let id = &request.transaction_id;
            let at = |error: Error| error.with_transaction_id(id);
            let Some(part) = &request.amount else {
                return Err(at(Error::validation(
                    Stage::Refund,
                    "Adyen needs the amount to refund",
                )
                .with_gateway(Self::NAME)));
            };
            let psp = request
                .reference_id
                .as_deref()
                .filter(|reference| !reference.trim().is_empty())
                .unwrap_or(id);
            let body = json!({
                "merchantAccount": self.account(),
                "amount": { "currency": part.currency().code(), "value": part.minor() },
                "reference": format!("refund-{id}"),
            });
            let answer = self
                .call(
                    Stage::Refund,
                    Stakes::MovesMoney,
                    http::client()
                        .post(format!("{}/v71/payments/{psp}/refunds", self.base))
                        .json(&body),
                )
                .await
                .map_err(at)?;
            let mut refunded = RefundResult::new(id);
            refunded.reference_id = support::text_of(&answer, &["pspReference"])
                .filter(|reference| !reference.is_empty())
                .map(String::from);
            refunded.amount = amount(&answer).or(Some(*part));

            Ok(refunded)
        })
    }

    fn status<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<StatusResult>> {
        Box::pin(async move {
            let answer = self
                .session(Stage::Status, Stakes::MovesNothing, transaction_id)
                .await
                .map_err(|error| error.with_transaction_id(transaction_id))?;
            let session_status =
                support::text_of(&answer, &["status"]).map(|state| state.into_owned());
            let payment = support::field(&answer, &["payments"])
                .and_then(Value::as_array)
                .and_then(|payments| payments.first());
            let result_code = payment
                .and_then(|payment| support::text_of(payment, &["resultCode"]))
                .map(|code| code.into_owned());
            let provider_status = result_code.clone().or_else(|| session_status.clone());

            Ok(StatusResult {
                transaction_id: transaction_id.to_owned(),
                status: session_result(
                    session_status.as_deref().unwrap_or_default(),
                    result_code.as_deref(),
                ),
                provider_status,
                amount: payment.and_then(amount),
            })
        })
    }

    fn verify_webhook<'a>(&'a self, callback: &'a Callback) -> BoxFuture<'a, Result<WebhookEvent>> {
        Box::pin(async move {
            let invalid = |message: &str| support::webhook_invalid(Self::NAME, message);
            let Some(secret) = self.config.hmac_key.as_ref().filter(|key| !key.is_empty()) else {
                return Err(Error::config(
                    "`MULTIPAY_ADYEN_HMAC_KEY` is unset, so a webhook can't be checked",
                )
                .with_gateway(Self::NAME));
            };
            let key = hex_bytes(secret.expose()).ok_or_else(|| {
                Error::config(
                    "`MULTIPAY_ADYEN_HMAC_KEY` isn't hexadecimal, so a webhook can't be checked",
                )
                .with_gateway(Self::NAME)
            })?;
            let body = callback.raw_body();
            if body.is_empty() {
                return Err(invalid("the webhook carries no body"));
            }
            let payload: Value =
                serde_json::from_slice(body).map_err(|_| invalid("the body isn't JSON"))?;
            let items = support::field(&payload, &["notificationItems"])
                .and_then(Value::as_array)
                .filter(|items| !items.is_empty())
                .ok_or_else(|| invalid("the webhook carries no notification item"))?;
            let mut first = None;
            for wrapper in items {
                let item = support::field(wrapper, &["NotificationRequestItem"])
                    .ok_or_else(|| invalid("the webhook carries no notification item"))?;
                let signature = support::field(item, &["additionalData"])
                    .and_then(|data| support::text_of(data, &["hmacSignature"]))
                    .ok_or_else(|| invalid("the notification carries no `hmacSignature`"))?;
                let signed = signature_base(item);
                let digest = crate::crypto::hmac_sha256(&key, signed.as_bytes())
                    .map_err(|_| invalid("the HMAC key can't sign"))?;
                let expected = base64::engine::general_purpose::STANDARD
                    .decode(signature.trim())
                    .map_err(|_| invalid("the `hmacSignature` isn't base64"))?;
                if !crate::crypto::constant_time_eq(&digest, &expected) {
                    return Err(invalid(
                        "the notification's signature doesn't match its body",
                    ));
                }
                if let Some(date) = support::text_of(item, &["eventDate"])
                    && !support::recent(&date, SystemTime::now())
                {
                    return Err(invalid("the notification is too old or too far ahead"));
                }
                if first.is_none() {
                    first = Some(item);
                }
            }
            let item = first.ok_or_else(|| invalid("the webhook carries no notification item"))?;
            let event_code = support::text_of(item, &["eventCode"])
                .unwrap_or_default()
                .into_owned();
            let success = support::flag_of(item, &["success"]).unwrap_or(false);
            let original = support::text_of(item, &["originalReference"])
                .filter(|reference| !reference.is_empty())
                .map(|reference| reference.into_owned());
            let event_id = match (
                support::trimmed_of(item, &["pspReference"]),
                support::trimmed(&event_code),
            ) {
                (Some(psp), Some(code)) => Some(format!("{psp}:{code}")),
                (Some(psp), None) => Some(psp),
                (None, Some(code)) => Some(code),
                (None, None) => None,
            };

            Ok(WebhookEvent {
                event_id,
                transaction_id: original.or_else(|| {
                    support::text_of(item, &["pspReference"])
                        .filter(|reference| !reference.is_empty())
                        .map(String::from)
                }),
                status: event_status(&event_code, success),
                event_type: event_code,
                payload,
            })
        })
    }
}

/// What a money object in an Adyen answer says, in minor units and its currency.
fn amount(object: &Value) -> Option<Money> {
    let money = support::field(object, &["amount"])?;
    let currency = support::currency_of(money, &["currency"])?;

    support::integer_of(money, &["value"]).map(|minor| Money::from_minor(minor, currency))
}

/// The bytes of a hexadecimal HMAC key, or `None` when the text isn't an even run of hex digits.
fn hex_bytes(text: &str) -> Option<Vec<u8>> {
    fn nibble(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }

    let text = text.trim();
    if text.is_empty() || !text.len().is_multiple_of(2) {
        return None;
    }

    text.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| Some((nibble(pair[0])? << 4) | nibble(pair[1])?))
        .collect()
}

/// The string Adyen signs with its HMAC key: the notification's fields joined by `:`, with `\`
/// and `:` escaped.
fn signature_base(item: &Value) -> String {
    let text = |names: &[&str]| {
        support::text_of(item, names)
            .unwrap_or_default()
            .into_owned()
    };
    let amount = support::field(item, &["amount"]);
    let value = amount
        .and_then(|amount| support::text_of(amount, &["value"]))
        .unwrap_or_default();
    let currency = amount
        .and_then(|amount| support::text_of(amount, &["currency"]))
        .unwrap_or_default();
    [
        text(&["pspReference"]),
        text(&["originalReference"]),
        text(&["merchantAccountCode"]),
        text(&["merchantReference"]),
        value.into_owned(),
        currency.into_owned(),
        text(&["eventCode"]),
        text(&["success"]),
    ]
    .map(|part| part.replace('\\', "\\\\").replace(':', "\\:"))
    .join(":")
}

/// A session's state and its authorised payment's result code as this crate names them.
fn session_result(session_status: &str, result_code: Option<&str>) -> PaymentStatus {
    if let Some(code) = result_code {
        return payment_status(code);
    }

    match session_status.to_ascii_lowercase().as_str() {
        "completed" => PaymentStatus::Paid,
        "active" | "paymentpending" => PaymentStatus::Pending,
        "refused" => PaymentStatus::Failed,
        "canceled" | "cancelled" | "expired" => PaymentStatus::Cancelled,
        _ => PaymentStatus::Unknown,
    }
}

/// The payment's state as this crate names it.
fn payment_status(state: &str) -> PaymentStatus {
    match state.to_ascii_lowercase().as_str() {
        "authorised" | "settled" | "captured" => PaymentStatus::Paid,
        "pending" | "received" | "presenttoshopper" => PaymentStatus::Pending,
        "cancelled" => PaymentStatus::Cancelled,
        "refused" | "error" | "failed" => PaymentStatus::Failed,
        _ => PaymentStatus::Unknown,
    }
}

/// What a notification's event code and success flag report.
fn event_status(event_code: &str, success: bool) -> PaymentStatus {
    match event_code.to_ascii_uppercase().as_str() {
        "AUTHORISATION" if success => PaymentStatus::Paid,
        "AUTHORISATION" => PaymentStatus::Failed,
        "CAPTURE" if success => PaymentStatus::Paid,
        "CAPTURE" | "CAPTURE_FAILED" => PaymentStatus::Failed,
        "REFUND" if success => PaymentStatus::Refunded,
        "REFUND" | "REFUND_FAILED" => PaymentStatus::Failed,
        "CANCELLATION" | "ORDER_CLOSED" => PaymentStatus::Cancelled,
        _ => PaymentStatus::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use laravel::http::client;

    use crate::money::Currency;

    use super::*;
    use crate::drivers::testing::{settings, with_env};

    const HMAC: &str = "44782DEF547AAA06C910C43932B1EB0C";

    const VARS: &[(&str, &str)] = &[
        ("MULTIPAY_ADYEN_API_KEY", "adyen_key-1"),
        ("MULTIPAY_ADYEN_MERCHANT_ACCOUNT", "ShopECOM"),
        ("MULTIPAY_ADYEN_CALLBACK_URL", "https://shop.test/callback"),
        ("MULTIPAY_ADYEN_HMAC_KEY", HMAC),
    ];

    fn vars(without: &str) -> Vec<(String, String)> {
        VARS.iter()
            .filter(|(variable, _)| *variable != without)
            .map(|(variable, value)| ((*variable).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn driver() -> Adyen {
        Adyen::new(
            laravel::config().section::<AdyenConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(1_250, Currency::Usd))
            .transaction_id("order-1")
            .detail("country_code", "US")
    }

    fn now_text() -> String {
        let seconds = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        format!("{seconds}")
    }

    fn result(code: &str) -> Value {
        json!({
            "pspReference": "881500000000001",
            "resultCode": code,
            "amount": { "value": 1250, "currency": "USD" },
            "merchantReference": "order-1",
            "paymentMethod": { "brand": "visa", "type": "scheme" },
        })
    }

    fn notification(event_code: &str, success: &str) -> Value {
        json!({
            "live": "false",
            "notificationItems": [{
                "NotificationRequestItem": {
                    "additionalData": { "hmacSignature": "" },
                    "amount": { "value": 1250, "currency": "USD" },
                    "eventCode": event_code,
                    "eventDate": now_text(),
                    "merchantAccountCode": "ShopECOM",
                    "merchantReference": "order-1",
                    "originalReference": "",
                    "pspReference": "881500000000001",
                    "success": success,
                }
            }],
        })
    }

    fn sign(item: &Value, key: &str) -> Value {
        let key = hex_bytes(key).unwrap();
        let inner = &item["notificationItems"][0]["NotificationRequestItem"];
        let digest = crate::crypto::hmac_sha256(&key, signature_base(inner).as_bytes()).unwrap();
        let mut signed = item.clone();
        signed["notificationItems"][0]["NotificationRequestItem"]["additionalData"]["hmacSignature"] =
            Value::from(base64::engine::general_purpose::STANDARD.encode(digest));
        signed
    }

    fn webhook(body: &Value) -> Callback {
        Callback::from_json(body)
            .unwrap()
            .with_raw_body(serde_json::to_vec(body).unwrap())
    }

    fn verify_request(redirect_result: &str) -> VerifyRequest {
        VerifyRequest::new(
            "CS123",
            Callback::from_pairs([("sessionId", "CS123"), ("redirectResult", redirect_result)]),
        )
        .with_invoice(invoice())
    }

    #[tokio::test]
    async fn a_purchase_creates_a_session_and_redirects_to_its_page() {
        with_env(vars(""), || async {
            let http = client::fake().with(
                "checkout-test.adyen.com/v71/sessions",
                client::response().json(json!({
                    "id": "CS123",
                    "sessionData": "Ab02b4c0!BQABAg...",
                    "url": "https://checkoutshopper-test.adyen.com/checkoutshopper/?sessionId=CS123",
                })),
            );
            let purchase = Driver::purchase(&driver(), &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "CS123");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect(
                    "https://checkoutshopper-test.adyen.com/checkoutshopper/?sessionId=CS123"
                        .to_owned()
                )
            );
            http.assert_sent(|request| {
                request.method().as_str() == "POST"
                    && request.url() == "https://checkout-test.adyen.com/v71/sessions"
                    && request.header("x-api-key") == Some("adyen_key-1")
                    && request.json::<Value>().unwrap()
                        == json!({
                            "amount": { "currency": "USD", "value": 1250 },
                            "reference": "order-1",
                            "returnUrl": "https://shop.test/callback",
                            "merchantAccount": "ShopECOM",
                            "countryCode": "US",
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn live_mode_uses_the_prefixed_live_address() {
        let mut env = vars("");
        env.push(("MULTIPAY_ADYEN_ENVIRONMENT".to_owned(), "live".to_owned()));
        env.push((
            "MULTIPAY_ADYEN_LIVE_URL_PREFIX".to_owned(),
            "123456".to_owned(),
        ));
        with_env(env, || async {
            let http = client::fake().with(
                "123456-checkout-live.adyen.com/v71/sessions",
                client::response().json(json!({
                    "id": "CS123",
                    "url": "https://checkoutshopper-live.adyen.com/checkout/?sessionId=CS123",
                })),
            );

            Driver::purchase(&driver(), &invoice()).await.unwrap();

            http.assert_sent(|request| {
                request.url() == "https://123456-checkout-live.adyen.com/v71/sessions"
            });
        })
        .await;
    }

    #[tokio::test]
    async fn an_authorised_result_is_a_receipt_and_its_amount_and_currency_are_checked() {
        with_env(vars(""), || async {
            let http = client::fake().with(
                "checkout-test.adyen.com/v71/payments/details",
                client::response().json(result("Authorised")),
            );
            let receipt = Driver::verify(&driver(), &verify_request("Ab02b4c0"))
                .await
                .unwrap();

            assert_eq!(receipt.transaction_id, "CS123");
            assert_eq!(receipt.reference_id.as_deref(), Some("881500000000001"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(1_250, Currency::Usd))
            );
            http.assert_sent(|request| {
                request.method().as_str() == "POST"
                    && request.url() == "https://checkout-test.adyen.com/v71/payments/details"
                    && request.header("x-api-key") == Some("adyen_key-1")
                    && request.json::<Value>().unwrap()
                        == json!({ "details": { "redirectResult": "Ab02b4c0" } })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_result_that_isnt_authorised_is_refused_or_the_buyers_cancellation() {
        with_env(vars(""), || async {
            for (code, cancelled) in [
                ("Pending", false),
                ("Refused", false),
                ("Error", false),
                ("Cancelled", true),
            ] {
                let _http = client::fake().with(
                    "checkout-test.adyen.com/v71/payments/details",
                    client::response().json(result(code)),
                );
                let error = Driver::verify(&driver(), &verify_request("Ab02b4c0"))
                    .await
                    .unwrap_err();

                assert_eq!(
                    error.kind(),
                    if cancelled {
                        ErrorKind::UserCancelled
                    } else {
                        ErrorKind::Refused
                    },
                    "{code}: {error}"
                );
                assert_eq!(error.transaction_id(), Some("CS123"));
            }
            let nothing = client::fake();
            let error = Driver::verify(
                &driver(),
                &VerifyRequest::new("CS123", Callback::from_pairs([("sessionId", "CS123")])),
            )
            .await
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Verify);
            nothing.assert_nothing_sent();
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_answer_at_verify_or_refund_is_uncertain() {
        with_env(vars(""), || async {
            for outage in [
                client::FakeHandler::from(client::response().status(500)),
                client::failed_connection(),
            ] {
                let _http = client::fake().with("checkout-test.adyen.com/**", outage);
                let verify = Driver::verify(&driver(), &verify_request("Ab02b4c0"))
                    .await
                    .unwrap_err();
                let refund = Driver::refund(
                    &driver(),
                    &RefundRequest::new("881500000000001")
                        .with_amount(Money::from_minor(500, Currency::Usd)),
                )
                .await
                .unwrap_err();
                let purchase = Driver::purchase(&driver(), &invoice()).await.unwrap_err();

                for uncertain in [&verify, &refund] {
                    assert!(uncertain.is_uncertain(), "{uncertain}");
                }
                assert_eq!(verify.transaction_id(), Some("CS123"));
                assert_eq!(refund.transaction_id(), Some("881500000000001"));
                assert_eq!(purchase.kind(), ErrorKind::Transient);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn an_authorised_amount_that_differs_from_the_invoice_is_refused() {
        with_env(vars(""), || async {
            for (value, currency) in [(1000, "USD"), (1250, "EUR")] {
                let mut answer = result("Authorised");
                answer["amount"] = json!({ "value": value, "currency": currency });
                let _http = client::fake().with(
                    "checkout-test.adyen.com/v71/payments/details",
                    client::response().json(answer),
                );
                let error = Driver::verify(&driver(), &verify_request("Ab02b4c0"))
                    .await
                    .unwrap_err();

                assert_eq!(
                    error.kind(),
                    ErrorKind::AmountMismatch,
                    "{value} {currency}"
                );
                assert_eq!(error.transaction_id(), Some("CS123"));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_refund_names_its_psp_reference_and_the_amount_to_give_back() {
        with_env(vars(""), || async {
            let http = client::fake().with(
                "checkout-test.adyen.com/v71/payments/*/refunds",
                client::response().json(json!({
                    "pspReference": "881500000000099",
                    "status": "received",
                    "amount": { "value": 500, "currency": "USD" },
                })),
            );
            let mut request =
                RefundRequest::new("CS123").with_amount(Money::from_minor(500, Currency::Usd));
            request.reference_id = Some("881500000000001".to_owned());
            let refunded = Driver::refund(&driver(), &request).await.unwrap();

            assert_eq!(refunded.transaction_id, "CS123");
            assert_eq!(refunded.reference_id.as_deref(), Some("881500000000099"));
            assert_eq!(refunded.amount, Some(Money::from_minor(500, Currency::Usd)));
            http.assert_sent(|request| {
                request.method().as_str() == "POST"
                    && request.url()
                        == "https://checkout-test.adyen.com/v71/payments/881500000000001/refunds"
                    && request.json::<Value>().unwrap()
                        == json!({
                            "merchantAccount": "ShopECOM",
                            "amount": { "currency": "USD", "value": 500 },
                            "reference": "refund-CS123",
                        })
            });
            let error = Driver::refund(&driver(), &RefundRequest::new("CS123"))
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Refund);
        })
        .await;
    }

    #[tokio::test]
    async fn a_payments_state_is_read_by_status_and_mapped() {
        with_env(vars(""), || async {
            for (state, expected) in [
                ("paymentPending", PaymentStatus::Pending),
                ("refused", PaymentStatus::Failed),
                ("canceled", PaymentStatus::Cancelled),
                ("expired", PaymentStatus::Cancelled),
                ("something_new", PaymentStatus::Unknown),
            ] {
                let _http = client::fake().with(
                    "checkout-test.adyen.com/v71/sessions/CS123",
                    client::response().json(json!({
                        "id": "CS123",
                        "status": state,
                    })),
                );
                let read = Driver::status(&driver(), "CS123").await.unwrap();

                assert_eq!(read.status, expected, "{state}");
                assert_eq!(read.provider_status.as_deref(), Some(state));
                assert_eq!(read.amount, None);
            }
            for (code, expected) in [
                ("Authorised", PaymentStatus::Paid),
                ("Received", PaymentStatus::Pending),
                ("Pending", PaymentStatus::Pending),
                ("Cancelled", PaymentStatus::Cancelled),
                ("Refused", PaymentStatus::Failed),
                ("Error", PaymentStatus::Failed),
                ("something_new", PaymentStatus::Unknown),
            ] {
                let _http = client::fake().with(
                    "checkout-test.adyen.com/v71/sessions/CS123",
                    client::response().json(json!({
                        "id": "CS123",
                        "status": "completed",
                        "payments": [{
                            "pspReference": "881500000000001",
                            "resultCode": code,
                            "amount": { "value": 1250, "currency": "USD" },
                        }],
                    })),
                );
                let read = Driver::status(&driver(), "CS123").await.unwrap();

                assert_eq!(read.status, expected, "{code}");
                assert_eq!(read.provider_status.as_deref(), Some(code));
                assert_eq!(read.amount, Some(Money::from_minor(1_250, Currency::Usd)));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_signed_notification_reports_its_event_and_its_payment() {
        with_env(vars(""), || async {
            let driver = driver();
            for (code, success, expected) in [
                ("AUTHORISATION", "true", PaymentStatus::Paid),
                ("AUTHORISATION", "false", PaymentStatus::Failed),
                ("CAPTURE", "true", PaymentStatus::Paid),
                ("REFUND", "true", PaymentStatus::Refunded),
                ("CANCELLATION", "true", PaymentStatus::Cancelled),
                ("ORDER_CLOSED", "true", PaymentStatus::Cancelled),
                ("SOMETHING_NEW", "true", PaymentStatus::Unknown),
            ] {
                let body = sign(&notification(code, success), HMAC);
                let event = driver.verify_webhook(&webhook(&body)).await.unwrap();

                assert_eq!(
                    event.event_id.as_deref(),
                    Some(format!("881500000000001:{code}").as_str())
                );
                assert_eq!(event.event_type, code);
                assert_eq!(event.transaction_id.as_deref(), Some("881500000000001"));
                assert_eq!(event.status, expected, "{code} {success}");
            }
            // Every notification item in a batch has to carry its own valid signature.
            let mut batch = notification("AUTHORISATION", "true");
            let mut second = notification("CAPTURE", "true")["notificationItems"][0].clone();
            second["NotificationRequestItem"]["pspReference"] = json!("881500000000002");
            batch["notificationItems"]
                .as_array_mut()
                .unwrap()
                .push(second.clone());
            let key = hex_bytes(HMAC).unwrap();
            for wrapper in batch["notificationItems"].as_array_mut().unwrap() {
                let item = &wrapper["NotificationRequestItem"];
                let digest =
                    crate::crypto::hmac_sha256(&key, signature_base(item).as_bytes()).unwrap();
                wrapper["NotificationRequestItem"]["additionalData"]["hmacSignature"] =
                    json!(base64::engine::general_purpose::STANDARD.encode(digest));
            }
            assert_eq!(
                driver
                    .verify_webhook(&webhook(&batch))
                    .await
                    .unwrap()
                    .event_type,
                "AUTHORISATION"
            );
            batch["notificationItems"][1]["NotificationRequestItem"]["amount"]["value"] = json!(1);
            assert_eq!(
                driver
                    .verify_webhook(&webhook(&batch))
                    .await
                    .unwrap_err()
                    .kind(),
                ErrorKind::WebhookInvalid
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_notification_that_isnt_signed_right_is_refused() {
        with_env(vars(""), || async {
            let driver = driver();
            let signed = sign(&notification("AUTHORISATION", "true"), HMAC);
            let mut tampered = signed.clone();
            tampered["notificationItems"][0]["NotificationRequestItem"]["amount"]["value"] =
                json!(1);
            let mut unreadable = signed.clone();
            unreadable["notificationItems"][0]["NotificationRequestItem"]["additionalData"]
                ["hmacSignature"] = json!("not base64!");
            let mut expired = signed.clone();
            expired["notificationItems"][0]["NotificationRequestItem"]["eventDate"] =
                json!("2020-01-01T00:00:00Z");
            let expired = sign(&expired, HMAC);
            let wrong_key = sign(
                &notification("AUTHORISATION", "true"),
                "0123456789ABCDEF0123456789ABCDEF",
            );
            let mut raw_key_signed = notification("AUTHORISATION", "true");
            let raw_digest = crate::crypto::hmac_sha256(
                HMAC.as_bytes(),
                signature_base(&raw_key_signed["notificationItems"][0]["NotificationRequestItem"])
                    .as_bytes(),
            )
            .unwrap();
            raw_key_signed["notificationItems"][0]["NotificationRequestItem"]["additionalData"]
                ["hmacSignature"] = Value::from(
                base64::engine::general_purpose::STANDARD.encode(raw_digest),
            );
            let mut missing = signed.clone();
            missing["notificationItems"][0]["NotificationRequestItem"]
                .as_object_mut()
                .unwrap()
                .remove("additionalData");
            let empty = json!({ "live": "false", "notificationItems": [] });

            for (name, body) in [
                ("tampered body", tampered),
                ("wrong key", wrong_key),
                ("hex key treated as raw text", raw_key_signed),
                ("malformed signature", unreadable),
                ("expired", expired),
                ("missing signature", missing),
                ("no notification", empty),
            ] {
                let error = driver.verify_webhook(&webhook(&body)).await.unwrap_err();

                assert_eq!(error.kind(), ErrorKind::WebhookInvalid, "{name}: {error}");
                assert_eq!(error.stage(), Stage::Webhook);
                assert_eq!(error.gateway(), Some("adyen"));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn the_callback_names_the_session() {
        with_env(vars(""), || async {
            let driver = driver();

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("sessionId", "CS123")]))
                    .unwrap(),
                "CS123"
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
        for variable in [
            "MULTIPAY_ADYEN_API_KEY",
            "MULTIPAY_ADYEN_MERCHANT_ACCOUNT",
            "MULTIPAY_ADYEN_CALLBACK_URL",
        ] {
            with_env(vars(variable), || async {
                let error = Adyen::new(
                    laravel::config().section::<AdyenConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{variable}");
                assert!(error.message().contains(variable), "{error}");
                assert_eq!(error.gateway(), Some("adyen"));
            })
            .await;
        }
        let mut env = vars("");
        env.push(("MULTIPAY_ADYEN_ENVIRONMENT".to_owned(), "live".to_owned()));
        with_env(env, || async {
            let error = Adyen::new(
                laravel::config().section::<AdyenConfig>().clone(),
                &settings(),
            )
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Config);
            assert!(
                error.message().contains("MULTIPAY_ADYEN_LIVE_URL_PREFIX"),
                "{error}"
            );
        })
        .await;
        let mut env = vars("");
        env.push((
            "MULTIPAY_ADYEN_ENVIRONMENT".to_owned(),
            "staging".to_owned(),
        ));
        with_env(env, || async {
            let error = Adyen::new(
                laravel::config().section::<AdyenConfig>().clone(),
                &settings(),
            )
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Config);
            assert!(
                error.message().contains("MULTIPAY_ADYEN_ENVIRONMENT"),
                "{error}"
            );
        })
        .await;
        with_env(vars("MULTIPAY_ADYEN_HMAC_KEY"), || async {
            let error =
                Driver::verify_webhook(&driver(), &webhook(&notification("AUTHORISATION", "true")))
                    .await
                    .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Config);
            assert!(
                error.message().contains("MULTIPAY_ADYEN_HMAC_KEY"),
                "{error}"
            );
        })
        .await;
        let mut invalid_key = vars("");
        invalid_key.push(("MULTIPAY_ADYEN_HMAC_KEY".to_owned(), "not-hex".to_owned()));
        with_env(invalid_key, || async {
            let error =
                Driver::verify_webhook(&driver(), &webhook(&notification("AUTHORISATION", "true")))
                    .await
                    .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Config);
            assert!(
                error.message().contains("MULTIPAY_ADYEN_HMAC_KEY"),
                "{error}"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_rial_invoice_is_refused_before_any_request() {
        with_env(vars(""), || async {
            let nothing = client::fake();
            let error = Driver::purchase(
                &driver(),
                &Invoice::new().amount(Money::from_minor(1_250_000, Currency::Irr)),
            )
            .await
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Purchase);
            nothing.assert_nothing_sent();
        })
        .await;
    }

    #[tokio::test]
    async fn debug_never_shows_a_credential() {
        with_env(vars(""), || async {
            let printed = format!("{:?}", driver());

            assert!(
                !printed.contains("adyen_key-1") && !printed.contains(HMAC),
                "{printed}"
            );
        })
        .await;
    }
}
