//! The `paytabs` gateway driver: PayTabs' Hosted Payment Page.
//!
//! A payment starts at the region's `/payment/request` endpoint and the browser goes to the
//! hosted page it answers with. PayTabs' `tran_ref` is the transaction id; verify and status ask
//! `/payment/query`, and a refund is another `/payment/request` with `tran_type` `refund` under
//! the same profile.
//!
//! Webhooks are signed with HMAC-SHA256 in the `signature` header under the server key, written
//! in hexadecimal. The payment's `transaction_time` is checked when it carries one, so an old
//! notification can't be replayed.

use std::fmt;
use std::time::{Duration, SystemTime};

use laravel::http::client;
use serde_json::{Value, json};

use crate::Settings;
use crate::config::PaytabsConfig;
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

/// PayTabs' gateway.
pub struct Paytabs {
    config: PaytabsConfig,
    base: &'static str,
    profile: i64,
    timeout: Duration,
}

impl Paytabs {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "paytabs";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`] error naming the variable
    /// when the server key, profile number or callback address is unset or unusable, or when the
    /// region isn't one PayTabs serves.
    pub fn new(config: PaytabsConfig, settings: &Settings) -> Result<Self> {
        if config.server_key.as_ref().is_none_or(Secret::is_empty) {
            return Err(Error::config(
                "`MULTIPAY_PAYTABS_SERVER_KEY` is unset, so the gateway can't authenticate",
            )
            .with_gateway(Self::NAME));
        }
        let profile = config
            .profile_number
            .as_deref()
            .map(str::trim)
            .filter(|profile| !profile.is_empty())
            .ok_or_else(|| {
                Error::config("`MULTIPAY_PAYTABS_PROFILE_NUMBER` is unset").with_gateway(Self::NAME)
            })?
            .parse::<i64>()
            .map_err(|_| {
                Error::config("`MULTIPAY_PAYTABS_PROFILE_NUMBER` isn't a number")
                    .with_gateway(Self::NAME)
            })?;
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_PAYTABS_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;
        let region = config
            .region
            .as_deref()
            .map(str::trim)
            .filter(|region| !region.is_empty())
            .unwrap_or("GLOBAL");
        let base = match region.to_ascii_uppercase().as_str() {
            "GLOBAL" => "https://secure-global.paytabs.com",
            "ARE" => "https://secure.paytabs.com",
            "SAU" => "https://secure.paytabs.sa",
            "OMN" => "https://secure-oman.paytabs.com",
            "JOR" => "https://secure-jordan.paytabs.com",
            "EGY" => "https://secure-egypt.paytabs.com",
            _ => {
                return Err(Error::config(format!(
                    "`MULTIPAY_PAYTABS_REGION` is `{region}`; pick `ARE`, `SAU`, `OMN`, `JOR`, `EGY` or `GLOBAL`"
                ))
                .with_gateway(Self::NAME));
            }
        };

        Ok(Self {
            config,
            base,
            profile,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The server key every request carries in its `authorization` header.
    fn key(&self) -> &str {
        self.config.server_key.as_ref().map_or("", Secret::expose)
    }

    /// Send a request as the account and read the gateway's JSON answer.
    async fn call(
        &self,
        stage: Stage,
        stakes: Stakes,
        request: client::PendingRequest,
    ) -> Result<Value> {
        let request = request
            .header("authorization", self.key())
            .accept_json()
            .timeout(self.timeout);

        support::exact_request(Self::NAME, stage, stakes, request).await
    }

    /// Ask the gateway about a transaction.
    async fn query(&self, stage: Stage, stakes: Stakes, id: &str) -> Result<Value> {
        self.call(
            stage,
            stakes,
            http::client()
                .post(format!("{}/payment/query", self.base))
                .json(json!({ "profile_id": self.profile, "tran_ref": id })),
        )
        .await
    }
}

impl fmt::Debug for Paytabs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Paytabs")
            .field("base", &self.base)
            .field("profile_id", &self.profile)
            .field("callback_url", &self.config.callback_url)
            .field("server_key", &self.config.server_key)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl Driver for Paytabs {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("tranRef")
            .or_else(|| callback.get("tran_ref"))
            .filter(|id| !id.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `tranRef`")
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
                "MULTIPAY_PAYTABS_CALLBACK_URL",
            )?;
            let reference = support::reference(invoice);
            let mut body = json!({
                "profile_id": self.profile,
                "tran_type": "sale",
                "tran_class": "ecom",
                "cart_id": reference,
                "cart_description": support::detail_text(invoice, &["description", "name"])
                    .unwrap_or_else(|| reference.clone()),
                "cart_currency": total.currency().code(),
                "cart_amount": support::json_number(total),
                "return": callback,
                "callback": callback,
            });
            let mut customer = serde_json::Map::new();
            for (field, names) in [
                ("name", &["name", "customer_name"][..]),
                ("email", &["email"]),
                ("phone", &["phone", "mobile"]),
                ("country", &["country", "country_code"]),
            ] {
                if let Some(value) = support::detail_text(invoice, names) {
                    customer.insert(field.to_owned(), Value::from(value));
                }
            }
            if !customer.is_empty() {
                body["customer_details"] = Value::Object(customer);
            }
            let answer = self
                .call(
                    Stage::Purchase,
                    Stakes::MovesNothing,
                    http::client()
                        .post(format!("{}/payment/request", self.base))
                        .json(&body),
                )
                .await?;
            let id = support::text_of(&answer, &["tran_ref"])
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Transient,
                        Stage::Purchase,
                        "the gateway's answer names no `tran_ref`",
                    )
                    .with_gateway(Self::NAME)
                })?
                .into_owned();
            let url = support::text_of(&answer, &["redirect_url"]).ok_or_else(|| {
                Error::new(
                    ErrorKind::Transient,
                    Stage::Purchase,
                    "the gateway's answer names no `redirect_url`",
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
            let answer = self
                .query(Stage::Verify, Stakes::MovesMoney, id)
                .await
                .map_err(at)?;
            let result = support::field(&answer, &["payment_result"]);
            let status = result
                .and_then(|result| support::text_of(result, &["response_status"]))
                .unwrap_or_default()
                .to_ascii_uppercase();

            if status == "C" {
                return Err(at(Error::new(
                    ErrorKind::UserCancelled,
                    Stage::Verify,
                    "PayTabs says the buyer cancelled the payment",
                )
                .with_gateway(Self::NAME)));
            }
            if status != "A" {
                return Err(at(Error::new(
                    ErrorKind::Refused,
                    Stage::Verify,
                    format!("PayTabs says the payment result is `{status}`, not authorised"),
                )
                .with_gateway(Self::NAME)));
            }

            let paid = amount(&answer);
            if paid.is_none() && request.expected_amount()?.is_some() {
                return Err(at(Error::new(
                    ErrorKind::AmountMismatch,
                    Stage::Verify,
                    "the gateway's answer names no authorised amount and currency to check the invoice against",
                )
                .with_gateway(Self::NAME)));
            }
            let mut receipt = Receipt::new(id);
            receipt.reference_id = support::text_of(&answer, &["tran_ref"])
                .filter(|reference| !reference.is_empty())
                .map(String::from);
            receipt.amount = support::paid_in(Self::NAME, request, paid).map_err(at)?;
            receipt.paid_at = result
                .and_then(|result| support::text_of(result, &["transaction_time"]))
                .filter(|time| !time.is_empty())
                .map(String::from);

            Ok(receipt)
        })
    }

    fn refund<'a>(&'a self, request: &'a RefundRequest) -> BoxFuture<'a, Result<RefundResult>> {
        Box::pin(async move {
            let id = &request.transaction_id;
            let at = |error: Error| error.with_transaction_id(id);
            let part = match &request.amount {
                Some(part) => *part,
                None => {
                    let answer = self
                        .query(Stage::Refund, Stakes::MovesNothing, id)
                        .await
                        .map_err(at)?;
                    amount(&answer).ok_or_else(|| {
                        at(Error::validation(
                            Stage::Refund,
                            "PayTabs says no amount and currency to refund, and the request names none",
                        )
                        .with_gateway(Self::NAME))
                    })?
                }
            };
            let body = json!({
                "profile_id": self.profile,
                "tran_type": "refund",
                "tran_class": "ecom",
                "cart_id": format!("refund-{id}"),
                "cart_description": "Refund",
                "cart_currency": part.currency().code(),
                "cart_amount": support::json_number(part),
                "tran_ref": id,
            });
            let answer = self
                .call(
                    Stage::Refund,
                    Stakes::MovesMoney,
                    http::client()
                        .post(format!("{}/payment/request", self.base))
                        .json(&body),
                )
                .await
                .map_err(at)?;
            let status = support::field(&answer, &["payment_result"])
                .and_then(|result| support::text_of(result, &["response_status"]))
                .unwrap_or_default()
                .to_ascii_uppercase();
            if status != "A" {
                return Err(at(Error::new(
                    ErrorKind::Refused,
                    Stage::Refund,
                    format!("PayTabs says the refund result is `{status}`, not authorised"),
                )
                .with_gateway(Self::NAME)));
            }
            let mut refunded = RefundResult::new(id);
            refunded.reference_id = support::text_of(&answer, &["tran_ref"])
                .filter(|reference| !reference.is_empty())
                .map(String::from);
            refunded.amount = amount(&answer).or(Some(part));

            Ok(refunded)
        })
    }

    fn status<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<StatusResult>> {
        Box::pin(async move {
            let answer = self
                .query(Stage::Status, Stakes::MovesNothing, transaction_id)
                .await
                .map_err(|error| error.with_transaction_id(transaction_id))?;
            let state = support::field(&answer, &["payment_result"])
                .and_then(|result| support::text_of(result, &["response_status"]))
                .map(|state| state.into_owned());

            Ok(StatusResult {
                transaction_id: transaction_id.to_owned(),
                status: payment_status(state.as_deref().unwrap_or_default()),
                provider_status: state,
                amount: amount(&answer),
            })
        })
    }

    fn verify_webhook<'a>(&'a self, callback: &'a Callback) -> BoxFuture<'a, Result<WebhookEvent>> {
        Box::pin(async move {
            let invalid = |message: &str| support::webhook_invalid(Self::NAME, message);
            let body = callback.raw_body();
            if body.is_empty() {
                return Err(invalid("the webhook carries no body"));
            }
            let Some(signature) = callback
                .header("signature")
                .filter(|signature| !signature.trim().is_empty())
            else {
                return Err(invalid("the webhook carries no `signature` header"));
            };
            let digest = crate::crypto::hmac_sha256(self.key().as_bytes(), body)
                .map_err(|_| invalid("the server key can't sign"))?;
            if !support::hex_matches(&digest, signature) {
                return Err(invalid("the webhook's signature doesn't match its body"));
            }
            let payload: Value =
                serde_json::from_slice(body).map_err(|_| invalid("the body isn't JSON"))?;
            if let Some(time) = support::field(&payload, &["payment_result"])
                .and_then(|result| support::text_of(result, &["transaction_time"]))
                && !support::recent(&time, SystemTime::now())
            {
                return Err(invalid("the webhook is too old or too far ahead"));
            }
            let state = support::field(&payload, &["payment_result"])
                .and_then(|result| support::text_of(result, &["response_status"]))
                .unwrap_or_default()
                .into_owned();
            let event_id = match (
                support::trimmed_of(&payload, &["tran_ref", "tranRef"]),
                support::trimmed(&state),
            ) {
                (Some(reference), Some(status)) => {
                    Some(match support::trimmed_of(&payload, &["tran_type"]) {
                        Some(kind) => format!("{reference}:{kind}:{status}"),
                        None => format!("{reference}:{status}"),
                    })
                }
                _ => None,
            };

            Ok(WebhookEvent {
                event_id,
                transaction_id: support::text_of(&payload, &["tran_ref", "tranRef"])
                    .filter(|id| !id.is_empty())
                    .map(String::from),
                status: payment_status(&state),
                event_type: state,
                payload,
            })
        })
    }
}

/// What a transaction's `cart_amount` and `cart_currency` say was paid.
fn amount(answer: &Value) -> Option<Money> {
    let currency = support::currency_of(answer, &["cart_currency"])?;

    support::decimal_of(answer, &["cart_amount"], currency)
}

/// PayTabs' response status as this crate names it.
fn payment_status(state: &str) -> PaymentStatus {
    match state.to_ascii_uppercase().as_str() {
        "A" => PaymentStatus::Paid,
        "H" | "P" => PaymentStatus::Pending,
        "V" | "C" => PaymentStatus::Cancelled,
        "D" | "E" => PaymentStatus::Failed,
        _ => PaymentStatus::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use laravel::http::client;

    use crate::money::Currency;

    use super::*;
    use crate::drivers::testing::{settings, with_env};

    const VARS: &[(&str, &str)] = &[
        ("MULTIPAY_PAYTABS_SERVER_KEY", "SJWT-key-1"),
        ("MULTIPAY_PAYTABS_PROFILE_NUMBER", "12345"),
        (
            "MULTIPAY_PAYTABS_CALLBACK_URL",
            "https://shop.test/callback",
        ),
    ];

    fn vars(without: &str) -> Vec<(String, String)> {
        VARS.iter()
            .filter(|(variable, _)| *variable != without)
            .map(|(variable, value)| ((*variable).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn driver() -> Paytabs {
        Paytabs::new(
            laravel::config().section::<PaytabsConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(1_250, Currency::Usd))
            .transaction_id("order-1")
            .detail("description", "A book")
            .detail("email", "buyer@shop.test")
    }

    fn now_text() -> String {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            .to_string()
    }

    fn transaction(status: &str) -> Value {
        json!({
            "tran_ref": "TST20240102030405",
            "profile_id": 12345,
            "cart_id": "order-1",
            "cart_currency": "USD",
            "cart_amount": 12.5,
            "payment_result": {
                "response_status": status,
                "response_code": "G09200",
                "response_message": "Authorised",
                "transaction_time": "2024-01-02 03:04:05",
            },
        })
    }

    fn webhook(body: &Value, signature: Option<String>) -> Callback {
        let raw = serde_json::to_vec(body).unwrap();
        let callback = Callback::from_json(body).unwrap().with_raw_body(raw);
        match signature {
            Some(signature) => callback.with_headers([("signature".to_owned(), signature)]),
            None => callback,
        }
    }

    fn signed(body: &Value, key: &str) -> String {
        let raw = serde_json::to_vec(body).unwrap();
        hex::encode(crate::crypto::hmac_sha256(key.as_bytes(), &raw).unwrap())
    }

    #[tokio::test]
    async fn a_purchase_asks_the_region_for_a_hosted_page_and_redirects() {
        with_env(vars(""), || async {
            let http = client::fake().with(
                "secure-global.paytabs.com/payment/request",
                client::response().json(json!({
                    "tran_ref": "TST20240102030405",
                    "redirect_url": "https://secure-global.paytabs.com/payment/page/abc",
                })),
            );
            let purchase = Driver::purchase(&driver(), &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "TST20240102030405");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect(
                    "https://secure-global.paytabs.com/payment/page/abc".to_owned()
                )
            );
            http.assert_sent(|request| {
                request.method().as_str() == "POST"
                    && request.url() == "https://secure-global.paytabs.com/payment/request"
                    && request.header("authorization") == Some("SJWT-key-1")
                    && request.json::<Value>().unwrap()
                        == json!({
                            "profile_id": 12345,
                            "tran_type": "sale",
                            "tran_class": "ecom",
                            "cart_id": "order-1",
                            "cart_description": "A book",
                            "cart_currency": "USD",
                            "cart_amount": 12.5,
                            "return": "https://shop.test/callback",
                            "callback": "https://shop.test/callback",
                            "customer_details": { "email": "buyer@shop.test" },
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_region_selects_its_own_endpoint() {
        let mut env = vars("");
        env.push(("MULTIPAY_PAYTABS_REGION".to_owned(), "SAU".to_owned()));
        with_env(env, || async {
            let http = client::fake().with(
                "secure.paytabs.sa/payment/request",
                client::response().json(json!({
                    "tran_ref": "TST1",
                    "redirect_url": "https://secure.paytabs.sa/payment/page/abc",
                })),
            );

            Driver::purchase(&driver(), &invoice()).await.unwrap();

            http.assert_sent(|request| {
                request.url() == "https://secure.paytabs.sa/payment/request"
            });
        })
        .await;
    }

    #[tokio::test]
    async fn an_authorised_payment_is_a_receipt_and_its_amount_and_currency_are_checked() {
        with_env(vars(""), || async {
            let http = client::fake().with(
                "secure-global.paytabs.com/payment/query",
                client::response().json(transaction("A")),
            );
            let receipt = Driver::verify(
                &driver(),
                &VerifyRequest::new("TST20240102030405", Callback::new()).with_invoice(invoice()),
            )
            .await
            .unwrap();

            assert_eq!(receipt.transaction_id, "TST20240102030405");
            assert_eq!(receipt.reference_id.as_deref(), Some("TST20240102030405"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(1_250, Currency::Usd))
            );
            assert_eq!(receipt.paid_at.as_deref(), Some("2024-01-02 03:04:05"));
            http.assert_sent(|request| {
                request.method().as_str() == "POST"
                    && request.url() == "https://secure-global.paytabs.com/payment/query"
                    && request.json::<Value>().unwrap()
                        == json!({ "profile_id": 12345, "tran_ref": "TST20240102030405" })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn an_unauthorised_payment_is_refused_and_a_cancelled_one_is_the_buyers() {
        with_env(vars(""), || async {
            for (state, cancelled) in [
                ("D", false),
                ("E", false),
                ("H", false),
                ("P", false),
                ("V", false),
                ("C", true),
            ] {
                let _http = client::fake().with(
                    "secure-global.paytabs.com/payment/query",
                    client::response().json(transaction(state)),
                );
                let error = Driver::verify(
                    &driver(),
                    &VerifyRequest::new("TST20240102030405", Callback::new()),
                )
                .await
                .unwrap_err();

                assert_eq!(
                    error.kind(),
                    if cancelled {
                        ErrorKind::UserCancelled
                    } else {
                        ErrorKind::Refused
                    },
                    "{state}: {error}"
                );
                assert_eq!(error.transaction_id(), Some("TST20240102030405"));
            }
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
                let _http = client::fake().with("secure-global.paytabs.com/**", outage);
                let verify = Driver::verify(
                    &driver(),
                    &VerifyRequest::new("TST20240102030405", Callback::new()),
                )
                .await
                .unwrap_err();
                let refund = Driver::refund(
                    &driver(),
                    &RefundRequest::new("TST20240102030405")
                        .with_amount(Money::from_minor(500, Currency::Usd)),
                )
                .await
                .unwrap_err();
                let purchase = Driver::purchase(&driver(), &invoice()).await.unwrap_err();

                for uncertain in [&verify, &refund] {
                    assert!(uncertain.is_uncertain(), "{uncertain}");
                    assert_eq!(uncertain.transaction_id(), Some("TST20240102030405"));
                }
                assert_eq!(purchase.kind(), ErrorKind::Transient);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn an_authorised_amount_that_differs_from_the_invoice_is_refused() {
        with_env(vars(""), || async {
            for (amount, currency) in [
                (json!(10.0), json!("USD")),
                (json!(12.5), json!("EUR")),
                (Value::Null, json!("USD")),
            ] {
                let mut answer = transaction("A");
                answer["cart_amount"] = amount;
                answer["cart_currency"] = currency;
                let _http = client::fake().with(
                    "secure-global.paytabs.com/payment/query",
                    client::response().json(answer),
                );
                let error = Driver::verify(
                    &driver(),
                    &VerifyRequest::new("TST20240102030405", Callback::new())
                        .with_invoice(invoice()),
                )
                .await
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::AmountMismatch, "{error}");
                assert_eq!(error.transaction_id(), Some("TST20240102030405"));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_refund_names_the_transaction_and_gives_back_all_or_part_of_it() {
        with_env(vars(""), || async {
            let http = client::fake()
                .with(
                    "secure-global.paytabs.com/payment/query",
                    client::response().json(transaction("A")),
                )
                .with(
                    "secure-global.paytabs.com/payment/request",
                    client::response().json(json!({
                        "tran_ref": "REF20240102030406",
                        "cart_currency": "USD",
                        "cart_amount": 12.5,
                        "payment_result": { "response_status": "A" },
                    })),
                );
            let driver = driver();

            let whole = Driver::refund(&driver, &RefundRequest::new("TST20240102030405"))
                .await
                .unwrap();
            let part = Driver::refund(
                &driver,
                &RefundRequest::new("TST20240102030405")
                    .with_amount(Money::from_minor(500, Currency::Usd)),
            )
            .await
            .unwrap();

            assert_eq!(whole.reference_id.as_deref(), Some("REF20240102030406"));
            assert_eq!(whole.amount, Some(Money::from_minor(1_250, Currency::Usd)));
            assert_eq!(part.reference_id, whole.reference_id);
            let bodies: Vec<Value> = http
                .sent()
                .iter()
                .filter(|request| request.url().ends_with("/payment/request"))
                .map(|request| request.json::<Value>().unwrap())
                .collect();
            assert_eq!(bodies.len(), 2);
            assert_eq!(bodies[0]["tran_ref"], "TST20240102030405");
            assert_eq!(bodies[0]["tran_type"], "refund");
            assert_eq!(bodies[0]["tran_class"], "ecom");
            assert_eq!(bodies[0]["cart_amount"], 12.5);
            assert_eq!(bodies[1]["cart_amount"], 5.0);
        })
        .await;
    }

    #[tokio::test]
    async fn a_declined_refund_is_refused() {
        with_env(vars(""), || async {
            let _http = client::fake().with(
                "secure-global.paytabs.com/payment/request",
                client::response().json(json!({
                    "tran_ref": "REF1",
                    "payment_result": { "response_status": "D" },
                })),
            );
            let error = Driver::refund(
                &driver(),
                &RefundRequest::new("TST20240102030405")
                    .with_amount(Money::from_minor(500, Currency::Usd)),
            )
            .await
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Refused);
            assert_eq!(error.stage(), Stage::Refund);
        })
        .await;
    }

    #[tokio::test]
    async fn a_transactions_state_is_read_by_status_and_mapped() {
        with_env(vars(""), || async {
            for (state, expected) in [
                ("A", PaymentStatus::Paid),
                ("H", PaymentStatus::Pending),
                ("P", PaymentStatus::Pending),
                ("V", PaymentStatus::Cancelled),
                ("C", PaymentStatus::Cancelled),
                ("D", PaymentStatus::Failed),
                ("E", PaymentStatus::Failed),
                ("something_new", PaymentStatus::Unknown),
            ] {
                let _http = client::fake().with(
                    "secure-global.paytabs.com/payment/query",
                    client::response().json(transaction(state)),
                );
                let read = Driver::status(&driver(), "TST20240102030405")
                    .await
                    .unwrap();

                assert_eq!(read.status, expected, "{state}");
                assert_eq!(read.provider_status.as_deref(), Some(state));
                assert_eq!(read.amount, Some(Money::from_minor(1_250, Currency::Usd)));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_signed_webhook_is_read_and_any_other_is_refused() {
        with_env(vars(""), || async {
            let driver = driver();
            let mut body = transaction("A");
            body["payment_result"]["transaction_time"] = json!(now_text());
            let event = driver
                .verify_webhook(&webhook(&body, Some(signed(&body, "SJWT-key-1"))))
                .await
                .unwrap();

            assert_eq!(event.event_id.as_deref(), Some("TST20240102030405:A"));
            assert_eq!(event.event_type, "A");
            assert_eq!(event.transaction_id.as_deref(), Some("TST20240102030405"));
            assert_eq!(event.status, PaymentStatus::Paid);

            let mut tampered = body.clone();
            tampered["cart_amount"] = json!(1);
            let mut expired = body.clone();
            expired["payment_result"]["transaction_time"] = json!("2020-01-01 00:00:00");
            let expired = webhook(&expired, Some(signed(&expired, "SJWT-key-1")));
            for (name, callback) in [
                (
                    "tampered body",
                    webhook(&tampered, Some(signed(&body, "SJWT-key-1"))),
                ),
                ("wrong key", webhook(&body, Some(signed(&body, "other")))),
                ("missing signature", webhook(&body, None)),
                ("malformed signature", webhook(&body, Some("zz".to_owned()))),
                ("expired", expired),
            ] {
                let error = driver.verify_webhook(&callback).await.unwrap_err();

                assert_eq!(error.kind(), ErrorKind::WebhookInvalid, "{name}: {error}");
                assert_eq!(error.stage(), Stage::Webhook);
                assert_eq!(error.gateway(), Some("paytabs"));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn the_callback_names_the_transaction() {
        with_env(vars(""), || async {
            let driver = driver();

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("tranRef", "TST1")]))
                    .unwrap(),
                "TST1"
            );
            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("tran_ref", "TST2")]))
                    .unwrap(),
                "TST2"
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
            "MULTIPAY_PAYTABS_SERVER_KEY",
            "MULTIPAY_PAYTABS_PROFILE_NUMBER",
            "MULTIPAY_PAYTABS_CALLBACK_URL",
        ] {
            with_env(vars(variable), || async {
                let error = Paytabs::new(
                    laravel::config().section::<PaytabsConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{variable}");
                assert!(error.message().contains(variable), "{error}");
                assert_eq!(error.gateway(), Some("paytabs"));
            })
            .await;
        }
        let mut env = vars("");
        env.push(("MULTIPAY_PAYTABS_REGION".to_owned(), "IRN".to_owned()));
        with_env(env, || async {
            let error = Paytabs::new(
                laravel::config().section::<PaytabsConfig>().clone(),
                &settings(),
            )
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Config);
            assert!(
                error.message().contains("MULTIPAY_PAYTABS_REGION"),
                "{error}"
            );
        })
        .await;
        let mut env = vars("");
        env.push((
            "MULTIPAY_PAYTABS_PROFILE_NUMBER".to_owned(),
            "abc".to_owned(),
        ));
        with_env(env, || async {
            let error = Paytabs::new(
                laravel::config().section::<PaytabsConfig>().clone(),
                &settings(),
            )
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Config);
            assert!(
                error.message().contains("MULTIPAY_PAYTABS_PROFILE_NUMBER"),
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

            assert!(!printed.contains("SJWT-key-1"), "{printed}");
        })
        .await;
    }
}
