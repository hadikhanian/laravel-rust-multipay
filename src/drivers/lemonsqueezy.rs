//! The `lemonsqueezy` gateway driver: Lemon Squeezy's JSON:API v1.
//!
//! A checkout is created for the invoice's amount against the store and variant the invoice's
//! `store_id` and `variant_id` details name, and the browser goes to the checkout's hosted page.
//! The application's reference travels in the checkout's `custom_data`, which Lemon Squeezy
//! repeats on the order and on every webhook. Orders are read by their id at `/v1/orders/{id}`.
//!
//! Webhooks are signed with HMAC-SHA256 over the raw body in the `X-Signature` header, written
//! in hexadecimal. A signed body's `updated_at`, or else `created_at`, is checked when it carries
//! one, so an old notification can't be replayed.

use std::fmt;
use std::time::{Duration, SystemTime};

use laravel::http::client;
use serde_json::{Value, json};

use crate::Settings;
use crate::config::LemonSqueezyConfig;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::money::Money;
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
const API: &str = "https://api.lemonsqueezy.com/v1";

const MEDIA_TYPE: &str = "application/vnd.api+json";

/// Lemon Squeezy's gateway.
pub struct LemonSqueezy {
    config: LemonSqueezyConfig,
    timeout: Duration,
}

impl LemonSqueezy {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "lemonsqueezy";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`] error naming the variable
    /// when the API key is unset, or when the callback address is missing or not an absolute
    /// `http://` or `https://` one.
    pub fn new(config: LemonSqueezyConfig, settings: &Settings) -> Result<Self> {
        if config.api_key.as_ref().is_none_or(Secret::is_empty) {
            return Err(Error::config(
                "`MULTIPAY_LEMONSQUEEZY_API_KEY` is unset, so the gateway can't authenticate",
            )
            .with_gateway(Self::NAME));
        }
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_LEMONSQUEEZY_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The API key every request carries as a bearer token.
    fn key(&self) -> &str {
        self.config.api_key.as_ref().map_or("", Secret::expose)
    }

    /// Send a request as the account and read the gateway's JSON answer.
    async fn call(
        &self,
        stage: Stage,
        stakes: Stakes,
        request: client::PendingRequest,
    ) -> Result<Value> {
        let request = request
            .header("Authorization", format!("Bearer {}", self.key()))
            .header("Accept", MEDIA_TYPE)
            .timeout(self.timeout);

        support::json_request(Self::NAME, stage, stakes, request).await
    }

    /// Read an order.
    async fn order(&self, stage: Stage, stakes: Stakes, id: &str) -> Result<Value> {
        let answer = self
            .call(
                stage,
                stakes,
                http::client().get(format!("{API}/orders/{id}")),
            )
            .await?;

        Ok(data(&answer).clone())
    }
}

impl fmt::Debug for LemonSqueezy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LemonSqueezy")
            .field("callback_url", &self.config.callback_url)
            .field("api_key", &self.config.api_key)
            .field("webhook_secret", &self.config.webhook_secret)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl Driver for LemonSqueezy {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("order_id")
            .or_else(|| callback.get("checkout_id"))
            .or_else(|| callback.get("id"))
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
                "MULTIPAY_LEMONSQUEEZY_CALLBACK_URL",
            )?;
            let store = support::detail_text(invoice, &["store_id"]).ok_or_else(|| {
                Error::validation(
                    Stage::Purchase,
                    "the invoice names no `store_id` detail for the checkout's store",
                )
                .with_gateway(Self::NAME)
            })?;
            let variant =
                support::detail_text(invoice, &["variant_id", "product_id"]).ok_or_else(|| {
                    Error::validation(
                        Stage::Purchase,
                        "the invoice names no `variant_id` detail for the checkout's variant",
                    )
                    .with_gateway(Self::NAME)
                })?;
            let reference = support::reference(invoice);
            let mut attributes = json!({
                "custom_price": total.minor(),
                "product_options": { "redirect_url": callback },
                "checkout_data": { "custom": { "order_id": reference } },
            });
            if let Some(description) = support::detail_text(invoice, &["description", "name"]) {
                attributes["product_options"]["receipt_description"] = Value::from(description);
            }
            if let Some(email) = support::detail_text(invoice, &["email"]) {
                attributes["checkout_data"]["email"] = Value::from(email);
            }
            let body = json!({
                "data": {
                    "type": "checkouts",
                    "attributes": attributes,
                    "relationships": {
                        "store": { "data": { "type": "stores", "id": store } },
                        "variant": { "data": { "type": "variants", "id": variant } },
                    },
                }
            });
            let answer = self
                .call(
                    Stage::Purchase,
                    Stakes::MovesNothing,
                    http::client()
                        .post(format!("{API}/checkouts"))
                        .header("Content-Type", MEDIA_TYPE)
                        .json(&body),
                )
                .await?;
            let checkout = data(&answer);
            let id = support::text_of(checkout, &["id"])
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Transient,
                        Stage::Purchase,
                        "the gateway's answer names no checkout `id`",
                    )
                    .with_gateway(Self::NAME)
                })?
                .into_owned();
            let url = support::field(checkout, &["attributes"])
                .and_then(|attributes| support::text_of(attributes, &["url"]))
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Transient,
                        Stage::Purchase,
                        "the gateway's answer names no checkout `url`",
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
            let order = self
                .order(Stage::Verify, Stakes::MovesMoney, id)
                .await
                .map_err(at)?;
            let attributes = support::field(&order, &["attributes"]).unwrap_or(&order);
            let state = support::text_of(attributes, &["status"])
                .unwrap_or_default()
                .to_ascii_lowercase();

            if state == "cancelled" || state == "canceled" {
                return Err(at(Error::new(
                    ErrorKind::UserCancelled,
                    Stage::Verify,
                    "Lemon Squeezy says the order was cancelled",
                )
                .with_gateway(Self::NAME)));
            }
            if state != "paid" {
                return Err(at(Error::new(
                    ErrorKind::Refused,
                    Stage::Verify,
                    format!("Lemon Squeezy says the order is `{state}`, not paid"),
                )
                .with_gateway(Self::NAME)));
            }

            let paid = amount(attributes);
            if paid.is_none() && request.expected_amount()?.is_some() {
                return Err(at(Error::new(
                    ErrorKind::AmountMismatch,
                    Stage::Verify,
                    "the gateway's answer names no order total and currency to check the invoice against",
                )
                .with_gateway(Self::NAME)));
            }
            let mut receipt = Receipt::new(id);
            receipt.reference_id = support::text_of(attributes, &["order_number", "identifier"])
                .filter(|number| !number.is_empty())
                .map(String::from);
            receipt.amount = support::paid_in(Self::NAME, request, paid).map_err(at)?;
            receipt.paid_at = support::text_of(attributes, &["created_at"])
                .filter(|time| !time.is_empty())
                .map(String::from);

            Ok(receipt)
        })
    }

    fn status<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<StatusResult>> {
        Box::pin(async move {
            let order = self
                .order(Stage::Status, Stakes::MovesNothing, transaction_id)
                .await
                .map_err(|error| error.with_transaction_id(transaction_id))?;
            let attributes = support::field(&order, &["attributes"]).unwrap_or(&order);
            let state = support::text_of(attributes, &["status"]).map(|state| state.into_owned());

            Ok(StatusResult {
                transaction_id: transaction_id.to_owned(),
                status: payment_status(state.as_deref().unwrap_or_default()),
                provider_status: state,
                amount: amount(attributes),
            })
        })
    }

    fn verify_webhook<'a>(&'a self, callback: &'a Callback) -> BoxFuture<'a, Result<WebhookEvent>> {
        Box::pin(async move {
            let invalid = |message: &str| support::webhook_invalid(Self::NAME, message);
            let Some(secret) = self
                .config
                .webhook_secret
                .as_ref()
                .filter(|secret| !secret.is_empty())
            else {
                return Err(Error::config(
                    "`MULTIPAY_LEMONSQUEEZY_WEBHOOK_SECRET` is unset, so a webhook can't be checked",
                )
                .with_gateway(Self::NAME));
            };
            let body = callback.raw_body();
            if body.is_empty() {
                return Err(invalid("the webhook carries no body"));
            }
            let Some(signature) = callback
                .header("x-signature")
                .filter(|signature| !signature.trim().is_empty())
            else {
                return Err(invalid("the webhook carries no `X-Signature` header"));
            };
            let digest = crate::crypto::hmac_sha256(secret.expose().as_bytes(), body)
                .map_err(|_| invalid("the webhook secret can't sign"))?;
            if !support::hex_matches(&digest, signature) {
                return Err(invalid("the webhook's signature doesn't match its body"));
            }
            let payload: Value =
                serde_json::from_slice(body).map_err(|_| invalid("the body isn't JSON"))?;
            let event = data(&payload);
            let attributes = support::field(event, &["attributes"]).unwrap_or(event);
            if let Some(time) = support::text_of(attributes, &["updated_at", "created_at"])
                && !support::recent(&time, SystemTime::now())
            {
                return Err(invalid("the webhook is too old or too far ahead"));
            }
            let event_name = support::field(&payload, &["meta"])
                .and_then(|meta| support::text_of(meta, &["event_name"]))
                .unwrap_or_default()
                .into_owned();
            let state = support::text_of(attributes, &["status"]).unwrap_or_default();
            let order_id = support::field(&payload, &["meta"])
                .and_then(|meta| support::field(meta, &["custom_data"]))
                .and_then(|custom| support::text_of(custom, &["order_id"]))
                .filter(|id| !id.is_empty())
                .map(String::from)
                .or_else(|| {
                    support::text_of(event, &["id"])
                        .filter(|id| !id.is_empty())
                        .map(String::from)
                });
            let event_id = callback
                .header("x-event-id")
                .and_then(support::trimmed)
                .or_else(|| {
                    support::field(&payload, &["meta"])
                        .and_then(|meta| support::trimmed_of(meta, &["webhook_id"]))
                })
                .or_else(|| {
                    let id = support::trimmed_of(event, &["id"])?;
                    let name = support::trimmed(&event_name)?;
                    let updated_at = support::text_of(attributes, &["updated_at", "created_at"])
                        .map(|value| value.trim().to_owned())
                        .unwrap_or_default();
                    Some(format!("{id}:{name}:{updated_at}"))
                });

            Ok(WebhookEvent {
                event_id,
                transaction_id: order_id,
                status: event_status(&event_name, &state),
                event_type: event_name,
                payload,
            })
        })
    }
}

/// The `data` object of a JSON:API answer, or the answer itself when it has none.
fn data(answer: &Value) -> &Value {
    match support::field(answer, &["data"]) {
        Some(inner @ Value::Object(_)) => inner,
        _ => answer,
    }
}

/// What an order's `total` and `currency` say was paid.
fn amount(attributes: &Value) -> Option<Money> {
    let currency = support::currency_of(attributes, &["currency"])?;

    support::integer_of(attributes, &["total", "total_formatted_minor"])
        .map(|minor| Money::from_minor(minor, currency))
}

/// The order's state as this crate names it.
fn payment_status(state: &str) -> PaymentStatus {
    match state.to_ascii_lowercase().as_str() {
        "paid" => PaymentStatus::Paid,
        "pending" | "open" => PaymentStatus::Pending,
        "refunded" | "partial_refund" => PaymentStatus::Refunded,
        "cancelled" | "canceled" => PaymentStatus::Cancelled,
        "fraudulent" | "failed" => PaymentStatus::Failed,
        _ => PaymentStatus::Unknown,
    }
}

/// What a webhook's event name and the order's state report.
fn event_status(event_name: &str, state: &str) -> PaymentStatus {
    let event = event_name.to_ascii_lowercase();
    if event.contains("refund") {
        return PaymentStatus::Refunded;
    }
    if event.ends_with("payment_failed") {
        return PaymentStatus::Failed;
    }
    if !state.is_empty() {
        return payment_status(state);
    }
    if event.ends_with("payment_success") || event == "order_created" {
        return PaymentStatus::Paid;
    }

    PaymentStatus::Unknown
}

#[cfg(test)]
mod tests {
    use laravel::http::client;

    use crate::money::Currency;

    use super::*;
    use crate::drivers::testing::{settings, with_env};

    const VARS: &[(&str, &str)] = &[
        ("MULTIPAY_LEMONSQUEEZY_API_KEY", "ls_key-1"),
        (
            "MULTIPAY_LEMONSQUEEZY_CALLBACK_URL",
            "https://shop.test/callback",
        ),
        ("MULTIPAY_LEMONSQUEEZY_WEBHOOK_SECRET", "whsec-1"),
    ];

    fn vars(without: &str) -> Vec<(String, String)> {
        VARS.iter()
            .filter(|(variable, _)| *variable != without)
            .map(|(variable, value)| ((*variable).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn driver() -> LemonSqueezy {
        LemonSqueezy::new(
            laravel::config().section::<LemonSqueezyConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(1_250, Currency::Usd))
            .transaction_id("order-1")
            .detail("store_id", "10")
            .detail("variant_id", "20")
    }

    fn now_text() -> String {
        let seconds = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        format!("{seconds}")
    }

    fn order(state: &str) -> Value {
        json!({
            "data": {
                "type": "orders",
                "id": "ord_1",
                "attributes": {
                    "status": state,
                    "total": 1250,
                    "currency": "USD",
                    "order_number": 1234,
                    "created_at": "2024-01-02T03:04:05.000000Z",
                },
            }
        })
    }

    fn webhook(body: &str, signature: Option<String>) -> Callback {
        let callback = Callback::from_json(&serde_json::from_str(body).unwrap())
            .unwrap()
            .with_raw_body(body.as_bytes().to_vec());
        match signature {
            Some(signature) => callback.with_headers([("X-Signature".to_owned(), signature)]),
            None => callback,
        }
    }

    fn signed(body: &str, key: &str) -> String {
        hex::encode(crate::crypto::hmac_sha256(key.as_bytes(), body.as_bytes()).unwrap())
    }

    #[tokio::test]
    async fn a_purchase_creates_a_checkout_for_the_store_and_variant_and_redirects() {
        with_env(vars(""), || async {
            let http = client::fake().with(
                "api.lemonsqueezy.com/v1/checkouts",
                client::response().json(json!({
                    "data": {
                        "type": "checkouts",
                        "id": "co_1",
                        "attributes": {
                            "url": "https://my-store.lemonsqueezy.com/checkout/custom/abc",
                        },
                    }
                })),
            );
            let purchase = Driver::purchase(&driver(), &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "co_1");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect(
                    "https://my-store.lemonsqueezy.com/checkout/custom/abc".to_owned()
                )
            );
            http.assert_sent(|request| {
                request.method().as_str() == "POST"
                    && request.url() == "https://api.lemonsqueezy.com/v1/checkouts"
                    && request.header("authorization") == Some("Bearer ls_key-1")
                    && request.header("accept") == Some("application/vnd.api+json")
                    && request.json::<Value>().unwrap()
                        == json!({
                            "data": {
                                "type": "checkouts",
                                "attributes": {
                                    "custom_price": 1250,
                                    "product_options": {
                                        "redirect_url": "https://shop.test/callback",
                                    },
                                    "checkout_data": {
                                        "custom": { "order_id": "order-1" },
                                    },
                                },
                                "relationships": {
                                    "store": { "data": { "type": "stores", "id": "10" } },
                                    "variant": { "data": { "type": "variants", "id": "20" } },
                                },
                            }
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_checkout_without_a_store_or_variant_is_refused_before_any_request() {
        with_env(vars(""), || async {
            let nothing = client::fake();
            for (invoice, wanted) in [
                (
                    Invoice::new().amount(Money::from_minor(100, Currency::Usd)),
                    "store_id",
                ),
                (
                    Invoice::new()
                        .amount(Money::from_minor(100, Currency::Usd))
                        .detail("store_id", "10"),
                    "variant_id",
                ),
            ] {
                let error = Driver::purchase(&driver(), &invoice).await.unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Validation);
                assert_eq!(error.stage(), Stage::Purchase);
                assert!(error.message().contains(wanted), "{error}");
            }
            nothing.assert_nothing_sent();
        })
        .await;
    }

    #[tokio::test]
    async fn a_paid_order_is_a_receipt_and_its_amount_and_currency_are_checked() {
        with_env(vars(""), || async {
            let http = client::fake().with(
                "api.lemonsqueezy.com/v1/orders/ord_1",
                client::response().json(order("paid")),
            );
            let receipt = Driver::verify(
                &driver(),
                &VerifyRequest::new("ord_1", Callback::new()).with_invoice(invoice()),
            )
            .await
            .unwrap();

            assert_eq!(receipt.transaction_id, "ord_1");
            assert_eq!(receipt.reference_id.as_deref(), Some("1234"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(1_250, Currency::Usd))
            );
            assert_eq!(
                receipt.paid_at.as_deref(),
                Some("2024-01-02T03:04:05.000000Z")
            );
            http.assert_sent(|request| {
                request.method().as_str() == "GET"
                    && request.url() == "https://api.lemonsqueezy.com/v1/orders/ord_1"
                    && request.header("authorization") == Some("Bearer ls_key-1")
            });
        })
        .await;
    }

    #[tokio::test]
    async fn an_unpaid_order_is_refused_and_a_cancelled_one_is_the_buyers() {
        with_env(vars(""), || async {
            for (state, cancelled) in [
                ("pending", false),
                ("refunded", false),
                ("partial_refund", false),
                ("fraudulent", false),
                ("cancelled", true),
            ] {
                let _http = client::fake().with(
                    "api.lemonsqueezy.com/v1/orders/ord_1",
                    client::response().json(order(state)),
                );
                let error =
                    Driver::verify(&driver(), &VerifyRequest::new("ord_1", Callback::new()))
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
                assert_eq!(error.transaction_id(), Some("ord_1"));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_answer_at_verify_is_uncertain_and_at_purchase_is_transient() {
        with_env(vars(""), || async {
            for outage in [
                client::FakeHandler::from(client::response().status(500)),
                client::failed_connection(),
            ] {
                let _http = client::fake().with("api.lemonsqueezy.com/**", outage);
                let verify =
                    Driver::verify(&driver(), &VerifyRequest::new("ord_1", Callback::new()))
                        .await
                        .unwrap_err();
                let purchase = Driver::purchase(&driver(), &invoice()).await.unwrap_err();

                assert!(verify.is_uncertain(), "{verify}");
                assert_eq!(verify.transaction_id(), Some("ord_1"));
                assert_eq!(purchase.kind(), ErrorKind::Transient);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn an_order_total_that_differs_from_the_invoice_is_refused() {
        with_env(vars(""), || async {
            for (total, currency) in [(1000, "USD"), (1250, "EUR")] {
                let mut answer = order("paid");
                answer["data"]["attributes"]["total"] = json!(total);
                answer["data"]["attributes"]["currency"] = json!(currency);
                let _http = client::fake().with(
                    "api.lemonsqueezy.com/v1/orders/ord_1",
                    client::response().json(answer),
                );
                let error = Driver::verify(
                    &driver(),
                    &VerifyRequest::new("ord_1", Callback::new()).with_invoice(invoice()),
                )
                .await
                .unwrap_err();

                assert_eq!(
                    error.kind(),
                    ErrorKind::AmountMismatch,
                    "{total} {currency}"
                );
                assert_eq!(error.transaction_id(), Some("ord_1"));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn an_orders_state_is_read_by_status_and_mapped() {
        with_env(vars(""), || async {
            for (state, expected) in [
                ("pending", PaymentStatus::Pending),
                ("paid", PaymentStatus::Paid),
                ("refunded", PaymentStatus::Refunded),
                ("partial_refund", PaymentStatus::Refunded),
                ("cancelled", PaymentStatus::Cancelled),
                ("fraudulent", PaymentStatus::Failed),
                ("something_new", PaymentStatus::Unknown),
            ] {
                let _http = client::fake().with(
                    "api.lemonsqueezy.com/v1/orders/ord_1",
                    client::response().json(order(state)),
                );
                let read = Driver::status(&driver(), "ord_1").await.unwrap();

                assert_eq!(read.status, expected, "{state}");
                assert_eq!(read.provider_status.as_deref(), Some(state));
                assert_eq!(read.amount, Some(Money::from_minor(1_250, Currency::Usd)));
            }
            assert_eq!(
                Driver::refund(&driver(), &crate::types::RefundRequest::new("ord_1"))
                    .await
                    .unwrap_err()
                    .kind(),
                ErrorKind::Unsupported
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_signed_webhook_reports_its_event_and_its_order() {
        with_env(vars(""), || async {
            let driver = driver();
            let now = now_text();
            let body = format!(
                r#"{{"meta":{{"event_name":"order_created","custom_data":{{"order_id":"order-1"}}}},"data":{{"type":"orders","id":"ord_1","attributes":{{"status":"paid","total":1250,"currency":"USD","created_at":"{now}","updated_at":"{now}"}}}}}}"#
            );
            let event = Driver::verify_webhook(&driver, &webhook(&body, Some(signed(&body, "whsec-1"))))
                .await
                .unwrap();

            assert_eq!(
                event.event_id,
                Some(format!("ord_1:order_created:{now}"))
            );
            assert_eq!(event.event_type, "order_created");
            assert_eq!(event.transaction_id.as_deref(), Some("order-1"));
            assert_eq!(event.status, PaymentStatus::Paid);

            let body = format!(
                r#"{{"meta":{{"event_name":"order_refunded"}},"data":{{"type":"orders","id":"ord_1","attributes":{{"status":"refunded","created_at":"{}"}}}}}}"#,
                now_text()
            );
            let event = Driver::verify_webhook(&driver, &webhook(&body, Some(signed(&body, "whsec-1"))))
                .await
                .unwrap();

            assert_eq!(event.status, PaymentStatus::Refunded);
            assert_eq!(event.transaction_id.as_deref(), Some("ord_1"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_webhook_that_isnt_signed_right_is_refused() {
        with_env(vars(""), || async {
            let driver = driver();
            let body = format!(
                r#"{{"meta":{{"event_name":"order_created"}},"data":{{"type":"orders","id":"ord_1","attributes":{{"status":"paid","created_at":"{}"}}}}}}"#,
                now_text()
            );
            let tampered = body.replace("\"paid\"", "\"pending\"");
            let expired = r#"{"meta":{"event_name":"order_created"},"data":{"type":"orders","id":"ord_1","attributes":{"status":"paid","created_at":"2020-01-01T00:00:00Z"}}}"#;

            for (name, callback) in [
                ("tampered body", webhook(&tampered, Some(signed(&body, "whsec-1")))),
                ("wrong key", webhook(&body, Some(signed(&body, "whsec-2")))),
                ("missing signature", webhook(&body, None)),
                ("malformed signature", webhook(&body, Some("zz".to_owned()))),
                ("expired", webhook(expired, Some(signed(expired, "whsec-1")))),
                ("not JSON", webhook_raw("not json", signed("not json", "whsec-1"))),
            ] {
                let error = driver.verify_webhook(&callback).await.unwrap_err();

                assert_eq!(error.kind(), ErrorKind::WebhookInvalid, "{name}: {error}");
                assert_eq!(error.stage(), Stage::Webhook);
                assert_eq!(error.gateway(), Some("lemonsqueezy"));
            }
        })
        .await;
    }

    fn webhook_raw(body: &str, signature: String) -> Callback {
        Callback::new()
            .with_headers([("X-Signature".to_owned(), signature)])
            .with_raw_body(body.as_bytes().to_vec())
    }

    #[tokio::test]
    async fn the_callback_names_the_order() {
        with_env(vars(""), || async {
            let driver = driver();

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("order_id", "ord_1")]))
                    .unwrap(),
                "ord_1"
            );
            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("checkout_id", "co_1")]))
                    .unwrap(),
                "co_1"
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
            "MULTIPAY_LEMONSQUEEZY_API_KEY",
            "MULTIPAY_LEMONSQUEEZY_CALLBACK_URL",
        ] {
            with_env(vars(variable), || async {
                let error = LemonSqueezy::new(
                    laravel::config().section::<LemonSqueezyConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{variable}");
                assert!(error.message().contains(variable), "{error}");
                assert_eq!(error.gateway(), Some("lemonsqueezy"));
            })
            .await;
        }
        with_env(vars("MULTIPAY_LEMONSQUEEZY_WEBHOOK_SECRET"), || async {
            let error =
                Driver::verify_webhook(&driver(), &Callback::new().with_raw_body(b"{}".to_vec()))
                    .await
                    .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Config);
            assert!(
                error
                    .message()
                    .contains("MULTIPAY_LEMONSQUEEZY_WEBHOOK_SECRET"),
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
                !printed.contains("ls_key-1") && !printed.contains("whsec-1"),
                "{printed}"
            );
        })
        .await;
    }
}
