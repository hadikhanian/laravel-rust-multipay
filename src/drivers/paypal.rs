//! The `paypal` gateway driver: PayPal's Orders v2 REST API.
//!
//! An order is created with `intent: CAPTURE`, the buyer approves it on PayPal's hosted page, and
//! the order is captured back at verify. The order's PayPal id is the transaction id from
//! purchase to callback; PayPal returns it as the `token` query pair, and the capture's id is the
//! reference a refund is made against.
//!
//! The access token is fetched from the OAuth2 endpoint with the application's client id and
//! secret and kept until shortly before PayPal says it expires.

use std::fmt;
use std::time::Duration;

use base64::Engine as _;
use laravel::http::Method;
use serde_json::{Value, json};

use crate::Settings;
use crate::config::PaypalConfig;
use crate::drivers::support::{self, Stakes, TokenCache};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::money::Money;
use crate::secret::Secret;
use crate::types::{
    Callback, Invoice, PaymentAction, PaymentStatus, PurchaseResult, Receipt, RefundRequest,
    RefundResult, StatusResult, VerifyRequest,
};

const CAPABILITIES: &[Capability] = &[
    Capability::Purchase,
    Capability::Verify,
    Capability::Refund,
    Capability::Status,
];

const SANDBOX: &str = "https://api-m.sandbox.paypal.com";
const LIVE: &str = "https://api-m.paypal.com";

/// PayPal's gateway.
pub struct Paypal {
    config: PaypalConfig,
    base: &'static str,
    timeout: Duration,
    tokens: TokenCache,
}

impl Paypal {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "paypal";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`] error naming the variable
    /// when the client id or secret is unset, when `mode` isn't `sandbox` or `live`, or when the
    /// callback address is missing or not an absolute `http://` or `https://` one.
    pub fn new(config: PaypalConfig, settings: &Settings) -> Result<Self> {
        if config
            .client_id
            .as_deref()
            .is_none_or(|id| id.trim().is_empty())
        {
            return Err(Error::config(
                "`MULTIPAY_PAYPAL_CLIENT_ID` is unset, so the gateway can't authenticate",
            )
            .with_gateway(Self::NAME));
        }
        if config.client_secret.as_ref().is_none_or(Secret::is_empty) {
            return Err(Error::config(
                "`MULTIPAY_PAYPAL_CLIENT_SECRET` is unset, so the gateway can't authenticate",
            )
            .with_gateway(Self::NAME));
        }
        let mode = config
            .mode
            .as_deref()
            .map(str::trim)
            .filter(|mode| !mode.is_empty())
            .unwrap_or("sandbox");
        let base = match mode.to_ascii_lowercase().as_str() {
            "sandbox" => SANDBOX,
            "live" => LIVE,
            _ => {
                return Err(Error::config(format!(
                    "`MULTIPAY_PAYPAL_MODE` is `{mode}`; pick `sandbox` or `live`"
                ))
                .with_gateway(Self::NAME));
            }
        };
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_PAYPAL_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            base,
            timeout: http::timeout(settings.timeout_seconds),
            tokens: TokenCache::new(),
        })
    }

    /// The client id every token request is sent under.
    fn client_id(&self) -> &str {
        self.config.client_id.as_deref().unwrap_or("")
    }

    /// The client secret every token request is sent under.
    fn secret(&self) -> &str {
        self.config
            .client_secret
            .as_ref()
            .map_or("", Secret::expose)
    }

    /// The OAuth2 access token, fetched once and kept until it nearly expires.
    async fn token(&self, stage: Stage) -> Result<String> {
        self.tokens
            .token(async {
                let credentials = base64::engine::general_purpose::STANDARD.encode(format!(
                    "{}:{}",
                    self.client_id(),
                    self.secret()
                ));
                let answer = support::json_request(
                    Self::NAME,
                    stage,
                    Stakes::MovesNothing,
                    http::client()
                        .post(format!("{}/v1/oauth2/token", self.base))
                        .header("Authorization", format!("Basic {credentials}"))
                        .header("Accept", "application/json")
                        .form([("grant_type", "client_credentials")])
                        .timeout(self.timeout),
                )
                .await?;
                let token = support::text_of(&answer, &["access_token"])
                    .filter(|token| !token.is_empty())
                    .ok_or_else(|| {
                        Error::new(
                            ErrorKind::Transient,
                            stage,
                            "the gateway's token answer names no `access_token`",
                        )
                        .with_gateway(Self::NAME)
                    })?;
                let lifetime = support::integer_of(&answer, &["expires_in"])
                    .filter(|seconds| *seconds > 0)
                    .map_or(Duration::from_secs(3_600), |seconds| {
                        Duration::from_secs(u64::try_from(seconds).unwrap_or(3_600))
                    });

                Ok((token.into_owned(), lifetime))
            })
            .await
    }

    /// Send a request as the account and read its JSON answer.
    async fn json(
        &self,
        stage: Stage,
        stakes: Stakes,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value> {
        let token = self.token(stage).await?;
        let mut request = http::client()
            .request(method, format!("{}{path}", self.base))
            .header("Authorization", format!("Bearer {token}"))
            .accept_json()
            .timeout(self.timeout);
        if let Some(body) = body {
            request = request.json(body);
        }

        support::json_request(Self::NAME, stage, stakes, request).await
    }

    /// Read an order.
    async fn order(&self, stage: Stage, stakes: Stakes, id: &str) -> Result<Value> {
        self.json(
            stage,
            stakes,
            Method::GET,
            &format!("/v2/checkout/orders/{id}"),
            None,
        )
        .await
    }

    /// Capture an approved order, or read it when PayPal says it's already captured.
    async fn capture(&self, id: &str) -> Result<Value> {
        let token = self.token(Stage::Verify).await?;
        let response = http::client()
            .post(format!("{}/v2/checkout/orders/{id}/capture", self.base))
            .header("Authorization", format!("Bearer {token}"))
            .accept_json()
            .timeout(self.timeout)
            .send()
            .await
            .map_err(|error| http::classify_transport(Self::NAME, Stage::Verify, error))?;
        // A capture asked for twice is refused with 422; the order still says whether it was paid.
        if response.status().as_u16() == 422 {
            return self
                .order(Stage::Verify, Stakes::MovesNothing, id)
                .await
                .map_err(|error| error.with_transaction_id(id));
        }
        support::checked(
            Self::NAME,
            Stage::Verify,
            Stakes::MovesMoney,
            &response,
            None,
        )?;

        support::json_of(Self::NAME, Stage::Verify, Stakes::MovesMoney, &response)
    }
}

impl fmt::Debug for Paypal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Paypal")
            .field("base", &self.base)
            .field("callback_url", &self.config.callback_url)
            .field("client_id", &self.config.client_id)
            .field("client_secret", &self.config.client_secret)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl Driver for Paypal {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("token")
            .or_else(|| callback.get("order_id"))
            .or_else(|| callback.get("id"))
            .filter(|id| !id.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no order `token`")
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
                "MULTIPAY_PAYPAL_CALLBACK_URL",
            )?;
            let reference = support::reference(invoice);
            let cancel = support::detail_text(invoice, &["cancel_url"])
                .unwrap_or_else(|| callback.to_owned());
            let mut unit = json!({
                "reference_id": reference,
                "amount": {
                    "currency_code": total.currency().code(),
                    "value": total.to_decimal_string(),
                },
            });
            if let Some(description) = support::detail_text(invoice, &["description", "name"]) {
                unit["description"] = Value::from(description);
            }
            let body = json!({
                "intent": "CAPTURE",
                "purchase_units": [unit],
                "application_context": {
                    "user_action": "PAY_NOW",
                    "shipping_preference": "NO_SHIPPING",
                    "return_url": callback,
                    "cancel_url": cancel,
                },
            });
            let answer = self
                .json(
                    Stage::Purchase,
                    Stakes::MovesNothing,
                    Method::POST,
                    "/v2/checkout/orders",
                    Some(&body),
                )
                .await?;
            let id = support::text_of(&answer, &["id"])
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Transient,
                        Stage::Purchase,
                        "the gateway's answer names no order `id`",
                    )
                    .with_gateway(Self::NAME)
                })?
                .into_owned();
            let approve = support::field(&answer, &["links"])
                .and_then(Value::as_array)
                .and_then(|links| {
                    links.iter().find(|link| {
                        support::text_of(link, &["rel"]).is_some_and(|rel| rel == "approve")
                    })
                })
                .and_then(|link| support::text_of(link, &["href"]))
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Transient,
                        Stage::Purchase,
                        "the gateway's answer names no approval address",
                    )
                    .with_gateway(Self::NAME)
                })?;

            Ok(PurchaseResult {
                transaction_id: id,
                action: PaymentAction::Redirect(support::page(Self::NAME, &approve)?),
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let id = &request.transaction_id;
            let at = |error: Error| error.with_transaction_id(id);
            let answer = self.capture(id).await.map_err(at)?;
            let state = support::text_of(&answer, &["status"]).unwrap_or_default();

            if !state.eq_ignore_ascii_case("COMPLETED") {
                return Err(at(Error::new(
                    ErrorKind::Refused,
                    Stage::Verify,
                    format!("PayPal says the order is `{state}`, not captured"),
                )
                .with_gateway(Self::NAME)));
            }

            let paid = order_amount(&answer);
            if paid.is_none() && request.expected_amount()?.is_some() {
                return Err(at(Error::new(
                    ErrorKind::AmountMismatch,
                    Stage::Verify,
                    "the gateway's answer names no captured amount to check the invoice against",
                )
                .with_gateway(Self::NAME)));
            }
            let mut receipt = Receipt::new(id);
            receipt.reference_id = capture(&answer)
                .and_then(|capture| support::text_of(capture, &["id"]))
                .filter(|capture| !capture.is_empty())
                .map(String::from);
            receipt.amount = support::paid_in(Self::NAME, request, paid).map_err(at)?;
            receipt.paid_at = capture(&answer)
                .and_then(|capture| {
                    support::text_of(capture, &["create_time", "update_time"])
                        .or_else(|| support::text_of(&answer, &["create_time", "update_time"]))
                })
                .filter(|time| !time.is_empty())
                .map(String::from);

            Ok(receipt)
        })
    }

    fn refund<'a>(&'a self, request: &'a RefundRequest) -> BoxFuture<'a, Result<RefundResult>> {
        Box::pin(async move {
            let id = &request.transaction_id;
            let at = |error: Error| error.with_transaction_id(id);
            let capture_id = match request.reference_id.as_deref() {
                Some(capture) if !capture.trim().is_empty() => capture.to_owned(),
                _ => {
                    let order = self
                        .order(Stage::Refund, Stakes::MovesNothing, id)
                        .await
                        .map_err(at)?;
                    capture(&order)
                        .and_then(|capture| support::text_of(capture, &["id"]))
                        .filter(|capture| !capture.is_empty())
                        .map(String::from)
                        .ok_or_else(|| {
                            at(Error::new(
                                ErrorKind::Refused,
                                Stage::Refund,
                                "the order names no captured payment to refund",
                            )
                            .with_gateway(Self::NAME))
                        })?
                }
            };
            let body = match &request.amount {
                Some(part) => json!({
                    "amount": {
                        "currency_code": part.currency().code(),
                        "value": part.to_decimal_string(),
                    }
                }),
                None => json!({}),
            };
            let answer = self
                .json(
                    Stage::Refund,
                    Stakes::MovesMoney,
                    Method::POST,
                    &format!("/v2/payments/captures/{capture_id}/refund"),
                    Some(&body),
                )
                .await
                .map_err(at)?;
            let state = support::text_of(&answer, &["status"]).unwrap_or_default();
            if matches!(state.to_ascii_uppercase().as_str(), "FAILED" | "CANCELLED") {
                return Err(at(Error::new(
                    ErrorKind::Refused,
                    Stage::Refund,
                    format!("PayPal says the refund is `{state}`"),
                )
                .with_gateway(Self::NAME)));
            }
            let mut refunded = RefundResult::new(id);
            refunded.reference_id = support::text_of(&answer, &["id"])
                .filter(|refund| !refund.is_empty())
                .map(String::from);
            refunded.amount = support::field(&answer, &["amount"])
                .and_then(amount_of)
                .or(request.amount);

            Ok(refunded)
        })
    }

    fn status<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<StatusResult>> {
        Box::pin(async move {
            let answer = self
                .order(Stage::Status, Stakes::MovesNothing, transaction_id)
                .await
                .map_err(|error| error.with_transaction_id(transaction_id))?;
            let state = support::text_of(&answer, &["status"]).map(|state| state.into_owned());

            Ok(StatusResult {
                transaction_id: transaction_id.to_owned(),
                status: payment_status(state.as_deref().unwrap_or_default()),
                provider_status: state,
                amount: order_amount(&answer),
            })
        })
    }
}

/// The first capture of an order's first purchase unit, when the order has one.
fn capture(order: &Value) -> Option<&Value> {
    let units = support::field(order, &["purchase_units"])?.as_array()?;
    let payments = support::field(units.first()?, &["payments"])?;
    let captures = support::field(payments, &["captures"])?.as_array()?;

    captures.first()
}

/// What an order or a capture says was paid.
fn order_amount(order: &Value) -> Option<Money> {
    let capture = capture(order);
    let amount = capture
        .and_then(|capture| support::field(capture, &["amount"]))
        .or_else(|| {
            support::field(order, &["purchase_units"])?
                .as_array()?
                .first()
                .and_then(|unit| support::field(unit, &["amount"]))
        })?;

    amount_of(amount)
}

/// A PayPal money object's `currency_code` and `value`.
fn amount_of(money: &Value) -> Option<Money> {
    let currency = support::currency_of(money, &["currency_code"])?;

    support::decimal_of(money, &["value"], currency)
}

/// The order's state as this crate names it.
fn payment_status(state: &str) -> PaymentStatus {
    match state.to_ascii_uppercase().as_str() {
        "COMPLETED" => PaymentStatus::Paid,
        "CREATED" | "SAVED" | "APPROVED" | "PAYER_ACTION_REQUIRED" => PaymentStatus::Pending,
        "VOIDED" => PaymentStatus::Cancelled,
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
        ("MULTIPAY_PAYPAL_CLIENT_ID", "client-1"),
        ("MULTIPAY_PAYPAL_CLIENT_SECRET", "secret-1"),
        ("MULTIPAY_PAYPAL_CALLBACK_URL", "https://shop.test/callback"),
    ];

    fn vars(without: &str) -> Vec<(String, String)> {
        VARS.iter()
            .filter(|(variable, _)| *variable != without)
            .map(|(variable, value)| ((*variable).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn driver() -> Paypal {
        Paypal::new(
            laravel::config().section::<PaypalConfig>().clone(),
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

    fn token() -> client::FakeResponse {
        client::response().json(json!({
            "access_token": "A21aa-token",
            "token_type": "Bearer",
            "expires_in": 32_400,
        }))
    }

    fn refund_with(transaction_id: &str, reference_id: &str) -> RefundRequest {
        let mut request = RefundRequest::new(transaction_id);
        request.reference_id = Some(reference_id.to_owned());
        request
    }

    fn order(status: &str) -> Value {
        json!({
            "id": "5O190127TN364715T",
            "status": status,
            "purchase_units": [{
                "reference_id": "order-1",
                "amount": { "currency_code": "USD", "value": "12.50" },
                "payments": { "captures": [{
                    "id": "CAP-1",
                    "status": "COMPLETED",
                    "create_time": "2024-01-02T03:04:05Z",
                    "amount": { "currency_code": "USD", "value": "12.50" },
                }] },
            }],
            "links": [
                { "rel": "self", "href": "https://api-m.sandbox.paypal.com/v2/checkout/orders/5O190127TN364715T" },
                { "rel": "approve", "href": "https://www.sandbox.paypal.com/checkoutnow?token=5O190127TN364715T" },
            ],
        })
    }

    #[tokio::test]
    async fn a_purchase_signs_in_and_redirects_to_paypals_checkout() {
        with_env(vars(""), || async {
            let http = client::fake()
                .with("api-m.sandbox.paypal.com/v1/oauth2/token", token())
                .with(
                    "api-m.sandbox.paypal.com/v2/checkout/orders",
                    client::response().json(order("CREATED")),
                );
            let purchase = Driver::purchase(&driver(), &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "5O190127TN364715T");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect(
                    "https://www.sandbox.paypal.com/checkoutnow?token=5O190127TN364715T".to_owned()
                )
            );
            assert_eq!(
                http.sent()
                    .iter()
                    .filter(|request| request.url().ends_with("/v2/checkout/orders"))
                    .count(),
                1
            );
            http.assert_sent(|request| {
                request.method().as_str() == "POST"
                    && request.url() == "https://api-m.sandbox.paypal.com/v2/checkout/orders"
                    && request.header("authorization") == Some("Bearer A21aa-token")
                    && request.json::<Value>().unwrap()["intent"] == "CAPTURE"
                    && request.json::<Value>().unwrap()["purchase_units"][0]["reference_id"]
                        == "order-1"
                    && request.json::<Value>().unwrap()["purchase_units"][0]["amount"]
                        == json!({ "currency_code": "USD", "value": "12.50" })
                    && request.json::<Value>().unwrap()["application_context"]
                        == json!({
                            "user_action": "PAY_NOW",
                            "shipping_preference": "NO_SHIPPING",
                            "return_url": "https://shop.test/callback",
                            "cancel_url": "https://shop.test/callback",
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn the_token_is_fetched_once_and_carries_the_basic_credentials() {
        with_env(vars(""), || async {
            let http = client::fake()
                .with("api-m.sandbox.paypal.com/v1/oauth2/token", token())
                .with(
                    "api-m.sandbox.paypal.com/v2/checkout/orders/*",
                    client::response().json(order("COMPLETED")),
                );
            let driver = driver();

            Driver::status(&driver, "5O1").await.unwrap();
            Driver::status(&driver, "5O1").await.unwrap();

            assert_eq!(
                http.sent()
                    .iter()
                    .filter(|request| request.url().ends_with("/v1/oauth2/token"))
                    .count(),
                1,
                "the token is kept between requests"
            );
            let credentials = base64::engine::general_purpose::STANDARD.encode("client-1:secret-1");
            http.assert_sent(|request| {
                request.url().ends_with("/v1/oauth2/token")
                    && request.method().as_str() == "POST"
                    && request.header("authorization") == Some(&format!("Basic {credentials}"))
                    && request.body() == b"grant_type=client_credentials"
            });
        })
        .await;
    }

    #[tokio::test]
    async fn live_mode_uses_the_live_address() {
        let mut env = vars("");
        env.push(("MULTIPAY_PAYPAL_MODE".to_owned(), "live".to_owned()));
        with_env(env, || async {
            let http = client::fake()
                .with("api-m.paypal.com/v1/oauth2/token", token())
                .with(
                    "api-m.paypal.com/v2/checkout/orders",
                    client::response().json(order("CREATED")),
                );

            Driver::purchase(&driver(), &invoice()).await.unwrap();

            http.assert_sent(|request| request.url().starts_with("https://api-m.paypal.com/"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_captured_order_is_a_receipt_in_its_own_currency() {
        with_env(vars(""), || async {
            let http = client::fake()
                .with("api-m.sandbox.paypal.com/v1/oauth2/token", token())
                .with(
                    "api-m.sandbox.paypal.com/v2/checkout/orders/*/capture",
                    client::response().json(order("COMPLETED")),
                );
            let receipt = Driver::verify(
                &driver(),
                &VerifyRequest::new("5O190127TN364715T", Callback::new()).with_invoice(invoice()),
            )
            .await
            .unwrap();

            assert_eq!(receipt.transaction_id, "5O190127TN364715T");
            assert_eq!(receipt.reference_id.as_deref(), Some("CAP-1"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(1_250, Currency::Usd))
            );
            assert_eq!(receipt.paid_at.as_deref(), Some("2024-01-02T03:04:05Z"));
            http.assert_sent(|request| {
                request.method().as_str() == "POST"
                    && request.url()
                        == "https://api-m.sandbox.paypal.com/v2/checkout/orders/5O190127TN364715T/capture"
                    && request.header("authorization") == Some("Bearer A21aa-token")
            });
        })
        .await;
    }

    #[tokio::test]
    async fn an_order_already_captured_is_read_instead_of_refused() {
        with_env(vars(""), || async {
            let _http = client::fake()
                .with("api-m.sandbox.paypal.com/v1/oauth2/token", token())
                .with(
                    "api-m.sandbox.paypal.com/v2/checkout/orders/*/capture",
                    client::response().status(422).json(json!({
                        "name": "UNPROCESSABLE_ENTITY",
                        "details": [{ "issue": "ORDER_ALREADY_CAPTURED" }],
                    })),
                )
                .with(
                    "api-m.sandbox.paypal.com/v2/checkout/orders/*",
                    client::response().json(order("COMPLETED")),
                );
            let receipt = Driver::verify(
                &driver(),
                &VerifyRequest::new("5O190127TN364715T", Callback::new()).with_invoice(invoice()),
            )
            .await
            .unwrap();

            assert_eq!(receipt.reference_id.as_deref(), Some("CAP-1"));
        })
        .await;
    }

    #[tokio::test]
    async fn an_uncaptured_order_is_refused() {
        with_env(vars(""), || async {
            let _http = client::fake()
                .with("api-m.sandbox.paypal.com/v1/oauth2/token", token())
                .with(
                    "api-m.sandbox.paypal.com/v2/checkout/orders/*/capture",
                    client::response().json(order("CREATED")),
                );
            let error = Driver::verify(
                &driver(),
                &VerifyRequest::new("5O190127TN364715T", Callback::new()),
            )
            .await
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Refused);
            assert_eq!(error.transaction_id(), Some("5O190127TN364715T"));
            assert!(error.message().contains("CREATED"), "{error}");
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
                let _http = client::fake()
                    .with("api-m.sandbox.paypal.com/v1/oauth2/token", token())
                    .with("api-m.sandbox.paypal.com/v2/checkout/orders/**", outage);
                let verify = Driver::verify(
                    &driver(),
                    &VerifyRequest::new("5O190127TN364715T", Callback::new()),
                )
                .await
                .unwrap_err();
                let refund = Driver::refund(&driver(), &refund_with("5O190127TN364715T", "CAP-1"))
                    .await
                    .unwrap_err();

                for uncertain in [&verify, &refund] {
                    assert!(uncertain.is_uncertain(), "{uncertain}");
                    assert_eq!(uncertain.transaction_id(), Some("5O190127TN364715T"));
                }
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_answer_at_purchase_is_transient() {
        with_env(vars(""), || async {
            let _http = client::fake()
                .with("api-m.sandbox.paypal.com/v1/oauth2/token", token())
                .with(
                    "api-m.sandbox.paypal.com/v2/checkout/orders",
                    client::response().status(503),
                );
            let error = Driver::purchase(&driver(), &invoice()).await.unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Transient);
            assert_eq!(error.stage(), Stage::Purchase);
        })
        .await;
    }

    #[tokio::test]
    async fn a_captured_amount_that_differs_from_the_invoice_is_refused() {
        with_env(vars(""), || async {
            for (value, currency) in [("10.00", "USD"), ("12.50", "EUR")] {
                let mut answer = order("COMPLETED");
                answer["purchase_units"][0]["payments"]["captures"][0]["amount"] =
                    json!({ "currency_code": currency, "value": value });
                let _http = client::fake()
                    .with("api-m.sandbox.paypal.com/v1/oauth2/token", token())
                    .with(
                        "api-m.sandbox.paypal.com/v2/checkout/orders/*/capture",
                        client::response().json(answer),
                    );
                let error = Driver::verify(
                    &driver(),
                    &VerifyRequest::new("5O190127TN364715T", Callback::new())
                        .with_invoice(invoice()),
                )
                .await
                .unwrap_err();

                assert_eq!(
                    error.kind(),
                    ErrorKind::AmountMismatch,
                    "{value} {currency}"
                );
                assert_eq!(error.transaction_id(), Some("5O190127TN364715T"));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_refund_gives_back_the_whole_capture_or_part_of_it() {
        with_env(vars(""), || async {
            let http = client::fake()
                .with("api-m.sandbox.paypal.com/v1/oauth2/token", token())
                .with(
                    "api-m.sandbox.paypal.com/v2/payments/captures/*/refund",
                    client::response().json(json!({
                        "id": "1JU08902781691411",
                        "status": "COMPLETED",
                        "amount": { "currency_code": "USD", "value": "12.50" },
                    })),
                )
                .with(
                    "api-m.sandbox.paypal.com/v2/checkout/orders/*",
                    client::response().json(order("COMPLETED")),
                );
            let driver = driver();

            let whole = Driver::refund(&driver, &refund_with("5O190127TN364715T", "CAP-1"))
                .await
                .unwrap();
            let part = Driver::refund(
                &driver,
                &RefundRequest::new("5O190127TN364715T")
                    .with_amount(Money::from_minor(500, Currency::Usd)),
            )
            .await
            .unwrap();

            assert_eq!(whole.reference_id.as_deref(), Some("1JU08902781691411"));
            assert_eq!(whole.amount, Some(Money::from_minor(1_250, Currency::Usd)));
            assert_eq!(part.reference_id, whole.reference_id);
            let bodies: Vec<Value> = http
                .sent()
                .iter()
                .filter(|request| request.url().ends_with("/refund"))
                .map(|request| request.json::<Value>().unwrap())
                .collect();
            assert_eq!(
                bodies,
                [
                    json!({}),
                    json!({ "amount": { "currency_code": "USD", "value": "5.00" } })
                ]
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_orders_state_is_read_by_status_and_mapped() {
        with_env(vars(""), || async {
            for (state, expected) in [
                ("CREATED", PaymentStatus::Pending),
                ("APPROVED", PaymentStatus::Pending),
                ("PAYER_ACTION_REQUIRED", PaymentStatus::Pending),
                ("COMPLETED", PaymentStatus::Paid),
                ("VOIDED", PaymentStatus::Cancelled),
                ("something_new", PaymentStatus::Unknown),
            ] {
                let _http = client::fake()
                    .with("api-m.sandbox.paypal.com/v1/oauth2/token", token())
                    .with(
                        "api-m.sandbox.paypal.com/v2/checkout/orders/*",
                        client::response().json(order(state)),
                    );
                let read = Driver::status(&driver(), "5O190127TN364715T")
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
    async fn the_callback_names_the_order_by_its_token() {
        with_env(vars(""), || async {
            let driver = driver();

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([
                        ("token", "5O190127TN364715T"),
                        ("PayerID", "XYZ"),
                    ]))
                    .unwrap(),
                "5O190127TN364715T"
            );
            let error = driver.extract_transaction_id(&Callback::new()).unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_setting_is_named() {
        for variable in [
            "MULTIPAY_PAYPAL_CLIENT_ID",
            "MULTIPAY_PAYPAL_CLIENT_SECRET",
            "MULTIPAY_PAYPAL_CALLBACK_URL",
        ] {
            with_env(vars(variable), || async {
                let error = Paypal::new(
                    laravel::config().section::<PaypalConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{variable}");
                assert!(error.message().contains(variable), "{error}");
                assert_eq!(error.gateway(), Some("paypal"));
            })
            .await;
        }
        let mut env = vars("");
        env.push(("MULTIPAY_PAYPAL_MODE".to_owned(), "staging".to_owned()));
        with_env(env, || async {
            let error = Paypal::new(
                laravel::config().section::<PaypalConfig>().clone(),
                &settings(),
            )
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Config);
            assert!(error.message().contains("MULTIPAY_PAYPAL_MODE"), "{error}");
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
                !printed.contains("secret-1") && !printed.contains("A21aa-token"),
                "{printed}"
            );
        })
        .await;
    }
}
