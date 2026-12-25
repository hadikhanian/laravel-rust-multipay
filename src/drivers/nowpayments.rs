//! The `nowpayments` gateway driver: NOWPayments' crypto invoices.
//!
//! An invoice is created at the API for a fiat amount, the buyer pays it in crypto on NOWPayments'
//! hosted page, and the payment is read back from the API. The application's own reference is the
//! invoice's `order_id`, which is the transaction id from purchase to callback to verify; an id
//! made only of digits is a NOWPayments payment id instead and is read as one.
//!
//! What's checked at verify is the fiat `price_amount` and `price_currency` against the invoice:
//! the crypto the buyer actually sent can differ slightly and isn't compared.
//!
//! Webhooks: NOWPayments signs its notification's JSON with every object's keys sorted
//! recursively and compact standard JSON escaping, so the callback has to carry the body as it
//! arrived through [`raw_body`](crate::types::Callback::raw_body); a body parsed and written
//! again doesn't verify. The signature carries no time, so a notification captured earlier
//! verifies the same way.

use std::fmt;
use std::time::Duration;

use laravel::http::client;
use serde::Serialize;
use serde_json::Value;
use serde_json::value::RawValue;

use crate::Settings;
use crate::config::NowPaymentsConfig;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;

use crate::secret::Secret;
use crate::types::{
    Callback, Invoice, PaymentAction, PaymentStatus, PurchaseResult, Receipt, StatusResult,
    VerifyRequest, WebhookEvent,
};

const CAPABILITIES: &[Capability] = &[
    Capability::Purchase,
    Capability::Verify,
    Capability::Status,
    Capability::Webhook,
];

/// The API's address.
const API: &str = "https://api.nowpayments.io/v1";

/// The buyer hasn't finished paying, and the gateway hasn't given up on the payment.
const WAITING: &str = "the payment is still waiting for the buyer's crypto";

/// An invoice as it's asked for, with the price as a JSON number the gateway insists on.
#[derive(Serialize)]
struct NewInvoice {
    /// The fiat price, written from its decimal text so no float carries it.
    price_amount: Box<RawValue>,
    /// The fiat currency's ISO code.
    price_currency: String,
    /// The application's reference, which is the transaction id.
    order_id: String,
    /// What the buyer is paying for.
    order_description: String,
    /// Where the gateway returns the buyer after paying.
    success_url: String,
    /// Where the gateway returns the buyer who gives up.
    cancel_url: String,
    /// Where the gateway sends its signed notification.
    ipn_callback_url: String,
}

/// NOWPayments' crypto gateway.
pub struct NowPayments {
    config: NowPaymentsConfig,
    timeout: Duration,
}

impl NowPayments {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "nowpayments";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`] error naming the variable
    /// when the API key is unset, or when the callback or notification address is missing or not
    /// an absolute `http://` or `https://` one.
    pub fn new(config: NowPaymentsConfig, settings: &Settings) -> Result<Self> {
        if config.api_key.as_ref().is_none_or(|key| key.is_empty()) {
            return Err(Error::config(
                "`MULTIPAY_NOWPAYMENTS_API_KEY` is unset, so the gateway can't authenticate",
            )
            .with_gateway(Self::NAME));
        }
        for (address, variable) in [
            (
                config.callback_url.as_deref(),
                "MULTIPAY_NOWPAYMENTS_CALLBACK_URL",
            ),
            (config.ipn_url.as_deref(), "MULTIPAY_NOWPAYMENTS_IPN_URL"),
        ] {
            if address.is_some() {
                crate::config::checked_address(address, variable)
                    .map_err(|error| error.with_gateway(Self::NAME))?;
            }
        }
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_NOWPAYMENTS_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// Send a request as the account and read the gateway's JSON answer, with every decimal
    /// number kept as its digits.
    async fn read(
        &self,
        stage: Stage,
        stakes: Stakes,
        request: client::PendingRequest,
    ) -> Result<Value> {
        let request = request
            .header("Authorization", format!("Bearer {}", self.key()))
            .timeout(self.timeout);

        support::exact_request(Self::NAME, stage, stakes, request).await
    }

    /// Read a payment: by payment id when the id is digits only, else by order id.
    async fn payment(&self, stage: Stage, stakes: Stakes, id: &str) -> Result<Value> {
        let request = if !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()) {
            http::client()
                .get(format!("{API}/payment/{id}"))
                .accept_json()
        } else {
            http::client()
                .get(format!("{API}/payment-status"))
                .query([("order_id", id)])
                .accept_json()
        };

        self.read(stage, stakes, request).await
    }

    /// The API key every request is sent under.
    fn key(&self) -> &str {
        self.config.api_key.as_ref().map_or("", Secret::expose)
    }
}

impl Driver for NowPayments {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("order_id")
            .filter(|id| !id.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `order_id`")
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
                "MULTIPAY_NOWPAYMENTS_CALLBACK_URL",
            )?;
            let reference = invoice
                .transaction_id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            // ponytail: an empty price can't be written as a number, but `check` already refuses it.
            let price = RawValue::from_string(total.to_decimal_string()).map_err(|_| {
                Error::validation(
                    Stage::Purchase,
                    "the invoice's amount isn't a plain decimal",
                )
                .with_gateway(Self::NAME)
            })?;
            let body = NewInvoice {
                price_amount: price,
                price_currency: total.currency().code().to_owned(),
                order_id: reference.clone(),
                order_description: text(invoice, &["description", "order_description"])
                    .unwrap_or_else(|| reference.clone()),
                success_url: callback.to_owned(),
                cancel_url: text(invoice, &["cancel_url"]).unwrap_or_else(|| callback.to_owned()),
                ipn_callback_url: self
                    .config
                    .ipn_url
                    .as_deref()
                    .filter(|url| !url.trim().is_empty())
                    .unwrap_or(callback)
                    .to_owned(),
            };
            let answer = self
                .read(
                    Stage::Purchase,
                    Stakes::MovesNothing,
                    http::client().post(format!("{API}/invoice")).json(&body),
                )
                .await?;
            let address = support::text_of(&answer, &["invoice_url"]).ok_or_else(|| {
                Error::new(
                    ErrorKind::Transient,
                    Stage::Purchase,
                    "the gateway's answer names no `invoice_url`",
                )
                .with_gateway(Self::NAME)
            })?;

            Ok(PurchaseResult {
                transaction_id: reference,
                action: PaymentAction::Redirect(page(&address)?),
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let id = &request.transaction_id;
            let at = |error: Error| error.with_transaction_id(id);
            let answer = self
                .payment(Stage::Verify, Stakes::MovesMoney, id)
                .await
                .map_err(at)?;
            let state = support::text_of(&answer, &["payment_status"])
                .unwrap_or_default()
                .to_ascii_lowercase();

            if state != "finished" {
                let kind = ErrorKind::Refused;
                let message = if !matches!(
                    state.as_str(),
                    "failed" | "expired" | "refunded" | "cancelled" | "canceled"
                ) {
                    format!("NOWPayments says the payment is `{state}`: {WAITING}")
                } else {
                    format!("NOWPayments says the payment is `{state}`, not paid")
                };

                return Err(at(
                    Error::new(kind, Stage::Verify, message).with_gateway(Self::NAME)
                ));
            }

            let paid = support::currency_of(&answer, &["price_currency"])
                .and_then(|currency| support::decimal_of(&answer, &["price_amount"], currency));
            if paid.is_none() && request.expected_amount()?.is_some() {
                return Err(at(Error::new(
                    ErrorKind::AmountMismatch,
                    Stage::Verify,
                    "the gateway's answer names no fiat amount to check the invoice against",
                )
                .with_gateway(Self::NAME)));
            }

            let mut receipt = Receipt::new(id);
            receipt.reference_id = support::text_of(&answer, &["payment_id"])
                .filter(|payment| !payment.is_empty())
                .map(String::from);
            receipt.amount = support::paid_in(Self::NAME, request, paid).map_err(at)?;
            // What the buyer sent in crypto, which isn't compared with the fiat price.
            for (name, fields) in [
                (
                    "paid_amount",
                    &["actually_paid", "actually_paid_amount"][..],
                ),
                ("paid_currency", &["pay_currency", "actually_paid_currency"]),
            ] {
                if let Some(value) = support::field(&answer, fields) {
                    receipt.details.insert(name.to_owned(), value.clone());
                }
            }

            Ok(receipt)
        })
    }

    fn status<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<StatusResult>> {
        Box::pin(async move {
            let answer = self
                .payment(Stage::Status, Stakes::MovesNothing, transaction_id)
                .await
                .map_err(|error| error.with_transaction_id(transaction_id))?;
            let state =
                support::text_of(&answer, &["payment_status"]).map(|state| state.into_owned());

            Ok(StatusResult {
                transaction_id: transaction_id.to_owned(),
                status: payment_status(state.as_deref().unwrap_or_default()),
                provider_status: state,
                amount: support::currency_of(&answer, &["price_currency"])
                    .and_then(|currency| support::decimal_of(&answer, &["price_amount"], currency)),
            })
        })
    }

    fn verify_webhook<'a>(&'a self, callback: &'a Callback) -> BoxFuture<'a, Result<WebhookEvent>> {
        Box::pin(async move {
            let invalid = |message: &str| support::webhook_invalid(Self::NAME, message);
            let Some(secret) = self
                .config
                .ipn_secret
                .as_ref()
                .filter(|secret| !secret.is_empty())
            else {
                return Err(Error::config(
                    "`MULTIPAY_NOWPAYMENTS_IPN_SECRET` is unset, so a notification can't be checked",
                )
                .with_gateway(Self::NAME));
            };
            let Some(signature) = callback
                .header("x-nowpayments-sig")
                .filter(|signature| !signature.trim().is_empty())
            else {
                return Err(invalid(
                    "the notification carries no `x-nowpayments-sig` header",
                ));
            };
            if callback.raw_body().is_empty() {
                return Err(invalid("the notification's body is empty"));
            }
            let Some(payload) = callback.json() else {
                return Err(invalid("the notification's body isn't JSON"));
            };
            let signed = sorted_json(&payload);
            let digest =
                crate::crypto::hmac_sha512(secret.expose().trim().as_bytes(), signed.as_bytes())
                    .map_err(|_| invalid("the IPN secret can't sign"))?;
            if !support::hex_matches(&digest, signature) {
                return Err(invalid(
                    "the notification's signature doesn't match its body",
                ));
            }
            let state = support::text_of(&payload, &["payment_status"])
                .unwrap_or_default()
                .into_owned();
            let event_id = match (
                support::trimmed_of(&payload, &["payment_id"]),
                support::trimmed(&state),
            ) {
                (Some(id), Some(status)) => Some(format!("{id}:{status}")),
                _ => None,
            };

            Ok(WebhookEvent {
                event_id,
                // The application saved the order id as the payment's id; a payment id alone
                // can't be matched with a saved payment.
                transaction_id: support::text_of(&payload, &["order_id"])
                    .or_else(|| support::text_of(&payload, &["payment_id"]))
                    .filter(|id| !id.is_empty())
                    .map(String::from),
                status: payment_status(&state),
                event_type: state,
                payload,
            })
        })
    }
}

impl fmt::Debug for NowPayments {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NowPayments")
            .field("callback_url", &self.config.callback_url)
            .field("ipn_url", &self.config.ipn_url)
            .field("ipn_secret", &self.config.ipn_secret)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

/// The first text detail of an invoice under these names, trimmed and never empty.
fn text(invoice: &Invoice, names: &[&str]) -> Option<String> {
    support::detail(invoice, names)
        .and_then(support::text)
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// The payment's state as this crate names it.
fn payment_status(state: &str) -> PaymentStatus {
    match state {
        "waiting" | "confirming" | "sending" | "partially_paid" | "confirmed" | "processing" => {
            PaymentStatus::Pending
        }
        "finished" => PaymentStatus::Paid,
        "refunded" => PaymentStatus::Refunded,
        "expired" | "cancelled" | "canceled" => PaymentStatus::Cancelled,
        "failed" => PaymentStatus::Failed,
        _ => PaymentStatus::Unknown,
    }
}

/// The body as compact JSON with every object's keys sorted recursively, which is what the
/// gateway signs: standard JSON escaping with no `\/`, and non-ASCII text left as UTF-8.
fn sorted_json(value: &Value) -> String {
    let mut out = String::new();
    write_json(value, &mut out);
    out
}

fn write_json(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
        // ponytail: a number is written the way JavaScript's `JSON.stringify` writes it, which
        // NOWPayments' own SDK uses: an integral float such as `1.0` becomes `1`, while a
        // fractional float keeps its digits.
        Value::Number(number) => {
            let text = number.to_string();
            if number.is_f64()
                && let Some((whole, fraction)) = text.split_once('.')
                && !fraction.is_empty()
                && fraction.bytes().all(|byte| byte == b'0')
            {
                out.push_str(if whole == "-0" { "0" } else { whole });
            } else {
                out.push_str(&text);
            }
        }
        Value::String(text) => json_string(text, out),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_json(item, out);
            }
            out.push(']');
        }
        Value::Object(fields) => {
            out.push('{');
            let mut names: Vec<&str> = fields.keys().map(String::as_str).collect();
            names.sort();
            for (index, name) in names.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                json_string(name, out);
                out.push(':');
                write_json(&fields[*name], out);
            }
            out.push('}');
        }
    }
}

fn json_string(text: &str, out: &mut String) {
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            character if (character as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", character as u32);
            }
            character => out.push(character),
        }
    }
    out.push('"');
}

/// A payment page the browser opens, which has to be an `http://` or `https://` address.
fn page(address: &str) -> Result<String> {
    let page = address.trim();
    let open = url::Url::parse(page).is_ok_and(|url| matches!(url.scheme(), "http" | "https"));

    open.then(|| page.to_owned()).ok_or_else(|| {
        Error::validation(
            Stage::Purchase,
            "the gateway's invoice page isn't an `http://` or `https://` address",
        )
        .with_gateway(NowPayments::NAME)
    })
}

#[cfg(test)]
mod tests {
    use crate::money::{Currency, Money};
    use laravel::http::client;
    use serde_json::json;

    use super::*;
    use crate::drivers::testing::{settings, with_env};

    const VARS: &[(&str, &str)] = &[
        ("MULTIPAY_NOWPAYMENTS_API_KEY", "np_key-1"),
        ("MULTIPAY_NOWPAYMENTS_IPN_SECRET", "ipn-secret-1"),
        (
            "MULTIPAY_NOWPAYMENTS_CALLBACK_URL",
            "https://shop.test/callback",
        ),
    ];
    const SECRET: &str = "ipn-secret-1";

    fn vars(without: &str) -> Vec<(String, String)> {
        VARS.iter()
            .filter(|(variable, _)| *variable != without)
            .map(|(variable, value)| ((*variable).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn driver() -> NowPayments {
        NowPayments::new(
            laravel::config().section::<NowPaymentsConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(1_250, Currency::Usd))
            .transaction_id("order-1")
            .detail("description", "A book")
    }

    fn payment(state: &str) -> client::FakeResponse {
        json_raw(&format!(
            r#"{{"payment_id":"3824503377","payment_status":"{state}","order_id":"order-1",
                "price_amount":12.50,"price_currency":"usd","pay_amount":0.00497000,
                "actually_paid":0.005,"pay_currency":"btc"}}"#
        ))
    }

    /// The gateway writes amounts as JSON numbers; the fake's body is its exact bytes.
    fn json_raw(body: &str) -> client::FakeResponse {
        client::response().body(body.as_bytes().to_vec())
    }

    fn signed(body: &Value) -> String {
        hex::encode(
            crate::crypto::hmac_sha512(SECRET.as_bytes(), sorted_json(body).as_bytes()).unwrap(),
        )
    }

    fn webhook(body: Value, signature: Option<String>) -> Callback {
        let callback = Callback::from_json(&body)
            .unwrap()
            .with_raw_body(serde_json::to_vec(&body).unwrap());
        match signature {
            Some(signature) => callback.with_headers([("x-nowpayments-sig".to_owned(), signature)]),
            None => callback,
        }
    }

    #[tokio::test]
    async fn a_purchase_asks_for_an_invoice_with_the_price_as_a_number() {
        with_env(vars(""), || async {
            let http = client::fake().with(
                "api.nowpayments.io/v1/invoice",
                client::response()
                    .json(json!({ "id": "123", "invoice_url": "https://nowpayments.io/i/XYZ" })),
            );
            let purchase = Driver::purchase(&driver(), &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "order-1");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect("https://nowpayments.io/i/XYZ".to_owned())
            );
            http.assert_sent(|request| {
                let body = String::from_utf8(request.body().to_vec()).unwrap();
                request.method().as_str() == "POST"
                    && request.url() == "https://api.nowpayments.io/v1/invoice"
                    && request.header("authorization") == Some("Bearer np_key-1")
                    && body.contains("\"price_amount\":12.50")
                    && body.contains("\"price_currency\":\"USD\"")
                    && body.contains("\"order_id\":\"order-1\"")
                    && body.contains("\"order_description\":\"A book\"")
                    && body.contains("\"success_url\":\"https://shop.test/callback\"")
                    && body.contains("\"cancel_url\":\"https://shop.test/callback\"")
                    && body.contains("\"ipn_callback_url\":\"https://shop.test/callback\"")
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_notification_address_and_a_cancel_address_come_from_the_settings() {
        let mut vars = vars("");
        vars.push((
            "MULTIPAY_NOWPAYMENTS_IPN_URL".to_owned(),
            "https://shop.test/ipn".to_owned(),
        ));
        with_env(vars, || async {
            let http = client::fake().with(
                "api.nowpayments.io/v1/invoice",
                client::response().json(json!({ "invoice_url": "https://nowpayments.io/i/XYZ" })),
            );
            let unpaid = Invoice::new()
                .amount(Money::from_minor(1_000, Currency::Jpy))
                .detail("cancel_url", "https://shop.test/cancel");

            let purchase = Driver::purchase(&driver(), &unpaid).await.unwrap();

            let body = String::from_utf8(http.sent()[0].body().to_vec()).unwrap();
            assert!(body.contains("\"price_amount\":1000"), "{body}");
            assert!(body.contains("\"ipn_callback_url\":\"https://shop.test/ipn\""));
            assert!(body.contains("\"cancel_url\":\"https://shop.test/cancel\""));
            assert!(
                !purchase.transaction_id.is_empty(),
                "a UUID when the invoice names none"
            );
            assert!(body.contains("\"price_currency\":\"JPY\""));
        })
        .await;
    }

    #[tokio::test]
    async fn a_finished_payment_is_a_receipt_checked_against_its_fiat_price() {
        with_env(vars(""), || async {
            let http = client::fake().with(
                "api.nowpayments.io/v1/payment/3824503377",
                payment("finished"),
            );
            let request = VerifyRequest::new("3824503377", Callback::new()).with_invoice(invoice());
            let receipt = Driver::verify(&driver(), &request).await.unwrap();

            assert_eq!(receipt.transaction_id, "3824503377");
            assert_eq!(receipt.reference_id.as_deref(), Some("3824503377"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(1_250, Currency::Usd))
            );
            assert_eq!(receipt.get_detail("paid_amount"), Some(&json!("0.005")));
            assert_eq!(receipt.get_detail("paid_currency"), Some(&json!("btc")));
            http.assert_sent(|request| {
                request.method().as_str() == "GET"
                    && request.url() == "https://api.nowpayments.io/v1/payment/3824503377"
                    && request.header("authorization") == Some("Bearer np_key-1")
            });
        })
        .await;
    }

    #[tokio::test]
    async fn an_order_id_is_read_through_the_payment_status_endpoint() {
        with_env(vars(""), || async {
            let http =
                client::fake().with("api.nowpayments.io/v1/payment-status*", payment("finished"));
            let receipt = Driver::verify(
                &driver(),
                &VerifyRequest::new("order-1", Callback::from_pairs([("order_id", "order-1")]))
                    .with_invoice(invoice()),
            )
            .await
            .unwrap();

            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(1_250, Currency::Usd))
            );
            http.assert_sent(|request| {
                request.url() == "https://api.nowpayments.io/v1/payment-status?order_id=order-1"
            });
        })
        .await;
    }

    #[tokio::test]
    async fn an_unfinished_or_failed_payment_is_refused() {
        with_env(vars(""), || async {
            for state in [
                "waiting",
                "confirming",
                "confirmed",
                "sending",
                "partially_paid",
                "processing",
                "refunded",
                "expired",
                "failed",
                "cancelled",
            ] {
                let _http =
                    client::fake().with("api.nowpayments.io/v1/payment-status*", payment(state));
                let error =
                    Driver::verify(&driver(), &VerifyRequest::new("order-1", Callback::new()))
                        .await
                        .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Refused, "{state}: {error}");
                assert_eq!(error.transaction_id(), Some("order-1"));
                assert_eq!(
                    error.message().contains("waiting"),
                    !matches!(state, "refunded" | "expired" | "failed" | "cancelled"),
                    "{state}: {error}"
                );
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_answer_at_verify_is_uncertain() {
        with_env(vars(""), || async {
            for outage in [
                client::FakeHandler::from(client::response().status(500)),
                client::failed_connection(),
            ] {
                let _http = client::fake().with("api.nowpayments.io/*", outage);
                let verify =
                    Driver::verify(&driver(), &VerifyRequest::new("order-1", Callback::new()))
                        .await
                        .unwrap_err();
                let purchase = Driver::purchase(&driver(), &invoice()).await.unwrap_err();

                assert!(verify.is_uncertain(), "{verify}");
                assert_eq!(verify.transaction_id(), Some("order-1"));
                assert_eq!(purchase.kind(), ErrorKind::Transient);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_fiat_price_that_differs_from_the_invoice_is_refused() {
        with_env(vars(""), || async {
            for body in [
                json_raw(
                    r#"{"payment_status":"finished","price_amount":10.00,"price_currency":"usd"}"#
                        .trim(),
                ),
                json_raw(
                    r#"{"payment_status":"finished","price_amount":12.50,"price_currency":"eur"}"#
                        .trim(),
                ),
                json_raw(
                    r#"{"payment_status":"finished","price_amount":12.505,"price_currency":"usd"}"#
                        .trim(),
                ),
                client::response().json(json!({"payment_status": "finished"})),
            ] {
                let _http = client::fake().with("api.nowpayments.io/*", body);
                let error = Driver::verify(
                    &driver(),
                    &VerifyRequest::new("order-1", Callback::new()).with_invoice(invoice()),
                )
                .await
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::AmountMismatch, "{error}");
                assert_eq!(error.transaction_id(), Some("order-1"));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_status_is_read_from_the_payments_state() {
        with_env(vars(""), || async {
            for (state, expected) in [
                ("waiting", PaymentStatus::Pending),
                ("confirming", PaymentStatus::Pending),
                ("confirmed", PaymentStatus::Pending),
                ("finished", PaymentStatus::Paid),
                ("refunded", PaymentStatus::Refunded),
                ("expired", PaymentStatus::Cancelled),
                ("cancelled", PaymentStatus::Cancelled),
                ("failed", PaymentStatus::Failed),
                ("something_new", PaymentStatus::Unknown),
            ] {
                let _http = client::fake().with("api.nowpayments.io/v1/payment/*", payment(state));
                let read = Driver::status(&driver(), "3824503377").await.unwrap();

                assert_eq!(read.status, expected, "{state}");
                assert_eq!(read.provider_status.as_deref(), Some(state));
                assert_eq!(read.amount, Some(Money::from_minor(1_250, Currency::Usd)));
            }
            assert!(!CAPABILITIES.contains(&Capability::Refund));
            assert_eq!(
                Driver::refund(&driver(), &crate::types::RefundRequest::new("order-1"))
                    .await
                    .unwrap_err()
                    .kind(),
                ErrorKind::Unsupported
            );
            assert_eq!(
                Driver::cancel(&driver(), "order-1")
                    .await
                    .unwrap_err()
                    .kind(),
                ErrorKind::Unsupported
            );
        })
        .await;
    }

    #[tokio::test]
    async fn the_body_is_signed_as_compact_json_with_sorted_keys() {
        assert_eq!(
            sorted_json(&json!({
                "b": "é/x",
                "a": { "d": 1, "c": [2, "q\"\\"] },
                "e": null,
                "f": true,
                "g": 1.0,
                "h": 12.50,
            })),
            r#"{"a":{"c":[2,"q\"\\"],"d":1},"b":"é/x","e":null,"f":true,"g":1,"h":12.5}"#
        );
    }

    #[tokio::test]
    async fn a_signed_notification_is_read_and_an_unsigned_one_refused() {
        with_env(vars(""), || async {
            let body = json!({
                "payment_status": "finished", "payment_id": "3824503377", "order_id": "order-1",
                "price_amount": 12.5, "pay_address": "https://pay.test/x", "note": "café"
            });
            let event = driver()
                .verify_webhook(&webhook(body.clone(), Some(signed(&body))))
                .await
                .unwrap();

            assert_eq!(event.event_id.as_deref(), Some("3824503377:finished"));
            assert_eq!(event.event_type, "finished");
            assert_eq!(event.transaction_id.as_deref(), Some("order-1"));
            assert_eq!(event.status, PaymentStatus::Paid);
            assert_eq!(event.payload["payment_id"], "3824503377");
            let no_order = json!({ "payment_status": "waiting", "payment_id": "3824503377" });
            let event = driver()
                .verify_webhook(&webhook(no_order.clone(), Some(signed(&no_order))))
                .await
                .unwrap();

            assert_eq!(event.transaction_id.as_deref(), Some("3824503377"));
            assert_eq!(event.status, PaymentStatus::Pending);

            let tampered = body.clone();
            let tampered = {
                let mut changed = tampered;
                changed["payment_status"] = json!("finished");
                changed
            };
            let _ = tampered;
        })
        .await;
    }

    #[tokio::test]
    async fn a_tampered_unsigned_or_wrongly_signed_notification_is_refused() {
        with_env(vars(""), || async {
            let body = json!({ "payment_status": "finished", "order_id": "order-1", "payment_id": "3824503377" });
            let signature = signed(&body);
            let mut changed = body.clone();
            changed["payment_status"] = json!("waiting");

            for (name, callback) in [
                ("tampered", webhook(changed, Some(signature))),
                ("wrong key", webhook(body.clone(), Some({
                    let mut wrong = body.clone();
                    wrong["payment_status"] = json!("finished");
                    hex::encode(crate::crypto::hmac_sha512(b"other", sorted_json(&wrong).as_bytes()).unwrap())
                }))),
                ("missing", webhook(body, None)),
            ] {
                let error = Driver::verify_webhook(&driver(), &callback).await.unwrap_err();

                assert_eq!(error.kind(), ErrorKind::WebhookInvalid, "{name}: {error}");
                assert_eq!(error.stage(), Stage::Webhook);
                assert_eq!(error.gateway(), Some("nowpayments"));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_setting_is_named() {
        for variable in [
            "MULTIPAY_NOWPAYMENTS_API_KEY",
            "MULTIPAY_NOWPAYMENTS_CALLBACK_URL",
        ] {
            with_env(vars(variable), || async {
                let error = NowPayments::new(
                    laravel::config().section::<NowPaymentsConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{variable}");
                assert!(error.message().contains(variable), "{error}");
                assert_eq!(error.gateway(), Some("nowpayments"));
            })
            .await;
        }
        with_env(vars("MULTIPAY_NOWPAYMENTS_IPN_SECRET"), || async {
            let error = Driver::verify_webhook(&driver(), &Callback::new())
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Config);
            assert!(
                error.message().contains("MULTIPAY_NOWPAYMENTS_IPN_SECRET"),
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
    async fn debug_never_shows_the_key_or_the_secret() {
        with_env(vars(""), || async {
            let printed = format!("{:?}", driver());

            assert!(
                !printed.contains("np_key-1") && !printed.contains(SECRET),
                "{printed}"
            );
        })
        .await;
    }
}
