//! The `square` gateway driver: Square's Online Checkout payment links.
//!
//! A payment link is created with a quick pay amount under the configured location, and the
//! browser goes to the link's hosted page. The link's Square order id is the transaction id; the
//! order is read back at verify and status, where its completed tenders say what was paid and
//! name the payment a refund gives back.
//!
//! Webhooks carry their HMAC-SHA256 in the `x-square-hmacsha256-signature` header, written in
//! base64. Square signs the subscription's notification URL followed by the raw request body;
//! `MULTIPAY_SQUARE_WEBHOOK_URL` names that URL. The event's `created_at` is checked when it
//! carries one, so an old notification can't be replayed.

use std::fmt;
use std::time::{Duration, SystemTime};

use base64::Engine as _;
use laravel::http::client;
use serde_json::{Value, json};

use crate::Settings;
use crate::config::SquareConfig;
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

/// The API's address.
const API: &str = "https://connect.squareup.com";

/// The API version every request names.
const VERSION: &str = "2024-06-04";

const REFUND_REASON: &str = "Refund requested through the merchant's application";

/// Square's gateway.
pub struct Square {
    config: SquareConfig,
    timeout: Duration,
}

impl Square {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "square";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`] error naming the variable
    /// when the access token, the location id or the callback address is unset or unusable.
    pub fn new(config: SquareConfig, settings: &Settings) -> Result<Self> {
        if config.access_token.as_ref().is_none_or(Secret::is_empty) {
            return Err(Error::config(
                "`MULTIPAY_SQUARE_ACCESS_TOKEN` is unset, so the gateway can't authenticate",
            )
            .with_gateway(Self::NAME));
        }
        if config
            .location_id
            .as_deref()
            .is_none_or(|location| location.trim().is_empty())
        {
            return Err(Error::config(
                "`MULTIPAY_SQUARE_LOCATION_ID` is unset, so the gateway doesn't know the location",
            )
            .with_gateway(Self::NAME));
        }
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_SQUARE_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;
        if config.webhook_url.is_some() {
            crate::config::checked_address(
                config.webhook_url.as_deref(),
                "MULTIPAY_SQUARE_WEBHOOK_URL",
            )
            .map_err(|error| error.with_gateway(Self::NAME))?;
        }

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The access token every request carries.
    fn token(&self) -> &str {
        self.config.access_token.as_ref().map_or("", Secret::expose)
    }

    /// The location the orders are created under.
    fn location(&self) -> &str {
        self.config.location_id.as_deref().unwrap_or("")
    }

    /// Send a request as the account and read the gateway's JSON answer.
    async fn call(
        &self,
        stage: Stage,
        stakes: Stakes,
        request: client::PendingRequest,
    ) -> Result<Value> {
        let request = request
            .header("Authorization", format!("Bearer {}", self.token()))
            .header("Square-Version", VERSION)
            .accept_json()
            .timeout(self.timeout);

        support::json_request(Self::NAME, stage, stakes, request).await
    }

    /// Read an order.
    async fn order(&self, stage: Stage, stakes: Stakes, id: &str) -> Result<Value> {
        let answer = self
            .call(
                stage,
                stakes,
                http::client().get(format!("{API}/v2/orders/{id}")),
            )
            .await?;

        Ok(data(&answer, "order").clone())
    }
}

impl fmt::Debug for Square {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Square")
            .field("location_id", &self.config.location_id)
            .field("callback_url", &self.config.callback_url)
            .field("webhook_url", &self.config.webhook_url)
            .field("access_token", &self.config.access_token)
            .field("webhook_signature_key", &self.config.webhook_signature_key)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl Driver for Square {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("orderId")
            .or_else(|| callback.get("order_id"))
            .or_else(|| callback.get("order"))
            .filter(|id| !id.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `orderId`")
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
                "MULTIPAY_SQUARE_CALLBACK_URL",
            )?;
            let reference = support::reference(invoice);
            let body = json!({
                "idempotency_key": reference,
                "quick_pay": {
                    "name": support::detail_text(invoice, &["description", "name"])
                        .unwrap_or_else(|| reference.clone()),
                    "price_money": {
                        "amount": total.minor(),
                        "currency": total.currency().code(),
                    },
                    "location_id": self.location(),
                },
                "checkout_options": {
                    "redirect_url": callback,
                    "ask_for_shipping_address": false,
                },
            });
            let answer = self
                .call(
                    Stage::Purchase,
                    Stakes::MovesNothing,
                    http::client()
                        .post(format!("{API}/v2/online-checkout/payment-links"))
                        .json(&body),
                )
                .await?;
            let link = support::field(&answer, &["payment_link"]).unwrap_or(&answer);
            let id = support::text_of(link, &["order_id"])
                .or_else(|| support::text_of(link, &["id"]))
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Transient,
                        Stage::Purchase,
                        "the gateway's answer names no payment link order",
                    )
                    .with_gateway(Self::NAME)
                })?
                .into_owned();
            let url = support::text_of(link, &["url", "long_url"]).ok_or_else(|| {
                Error::new(
                    ErrorKind::Transient,
                    Stage::Purchase,
                    "the gateway's answer names no payment link `url`",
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
            let state = support::text_of(&order, &["state"])
                .unwrap_or_default()
                .to_ascii_uppercase();

            if state == "CANCELED" {
                return Err(at(Error::new(
                    ErrorKind::UserCancelled,
                    Stage::Verify,
                    "Square says the order was canceled",
                )
                .with_gateway(Self::NAME)));
            }
            if state != "COMPLETED" {
                return Err(at(Error::new(
                    ErrorKind::Refused,
                    Stage::Verify,
                    format!("Square says the order is `{state}`, not completed"),
                )
                .with_gateway(Self::NAME)));
            }

            let paid = paid_amount(&order);
            if paid.is_none() && request.expected_amount()?.is_some() {
                return Err(at(Error::new(
                    ErrorKind::AmountMismatch,
                    Stage::Verify,
                    "the gateway's answer names no paid amount and currency to check the invoice against",
                )
                .with_gateway(Self::NAME)));
            }
            let tender = tender(&order);
            let mut receipt = Receipt::new(id);
            receipt.reference_id = tender
                .and_then(|tender| support::text_of(tender, &["payment_id", "id"]))
                .filter(|reference| !reference.is_empty())
                .map(String::from);
            receipt.amount = support::paid_in(Self::NAME, request, paid).map_err(at)?;
            receipt.paid_at = tender
                .and_then(|tender| support::text_of(tender, &["created_at"]))
                .or_else(|| support::text_of(&order, &["closed_at"]))
                .filter(|time| !time.is_empty())
                .map(String::from);
            receipt.card_pan_masked = tender
                .and_then(|tender| support::field(tender, &["card_details"]))
                .and_then(|details| support::field(details, &["card"]))
                .and_then(|card| support::text_of(card, &["last_4"]))
                .filter(|last| !last.is_empty())
                .and_then(|last| card_mask(tender?, &last));

            Ok(receipt)
        })
    }

    fn refund<'a>(&'a self, request: &'a RefundRequest) -> BoxFuture<'a, Result<RefundResult>> {
        Box::pin(async move {
            let id = &request.transaction_id;
            let at = |error: Error| error.with_transaction_id(id);
            let order = if request.reference_id.is_none() || request.amount.is_none() {
                Some(
                    self.order(Stage::Refund, Stakes::MovesNothing, id)
                        .await
                        .map_err(at)?,
                )
            } else {
                None
            };
            let payment_id = match request.reference_id.as_deref() {
                Some(reference) if !reference.trim().is_empty() => reference.to_owned(),
                _ => order
                    .as_ref()
                    .and_then(tender)
                    .and_then(|tender| support::text_of(tender, &["payment_id", "id"]))
                    .filter(|reference| !reference.is_empty())
                    .map(String::from)
                    .ok_or_else(|| {
                        at(Error::new(
                            ErrorKind::Refused,
                            Stage::Refund,
                            "the order names no payment to refund",
                        )
                        .with_gateway(Self::NAME))
                    })?,
            };
            let part = match &request.amount {
                Some(part) => *part,
                None => order.as_ref().and_then(paid_amount).ok_or_else(|| {
                    at(Error::validation(
                        Stage::Refund,
                        "Square says no paid amount to refund, and the request names none",
                    )
                    .with_gateway(Self::NAME))
                })?,
            };
            let body = json!({
                "idempotency_key": uuid::Uuid::new_v4().to_string(),
                "payment_id": payment_id,
                "amount_money": {
                    "amount": part.minor(),
                    "currency": part.currency().code(),
                },
                "reason": REFUND_REASON,
            });
            let answer = self
                .call(
                    Stage::Refund,
                    Stakes::MovesMoney,
                    http::client().post(format!("{API}/v2/refunds")).json(&body),
                )
                .await
                .map_err(at)?;
            let refund = data(&answer, "refund");
            let state = support::text_of(refund, &["status"])
                .unwrap_or_default()
                .to_ascii_uppercase();
            if matches!(state.as_str(), "REJECTED" | "FAILED") {
                return Err(at(Error::new(
                    ErrorKind::Refused,
                    Stage::Refund,
                    format!("Square says the refund is `{state}`"),
                )
                .with_gateway(Self::NAME)));
            }
            let mut refunded = RefundResult::new(id);
            refunded.reference_id = support::text_of(refund, &["id"])
                .filter(|reference| !reference.is_empty())
                .map(String::from);
            refunded.amount = support::field(refund, &["amount_money"])
                .and_then(money_of)
                .or(Some(part));

            Ok(refunded)
        })
    }

    fn status<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<StatusResult>> {
        Box::pin(async move {
            let order = self
                .order(Stage::Status, Stakes::MovesNothing, transaction_id)
                .await
                .map_err(|error| error.with_transaction_id(transaction_id))?;
            let state = support::text_of(&order, &["state"]).map(|state| state.into_owned());

            Ok(StatusResult {
                transaction_id: transaction_id.to_owned(),
                status: order_state(state.as_deref().unwrap_or_default()),
                provider_status: state,
                amount: paid_amount(&order),
            })
        })
    }

    fn verify_webhook<'a>(&'a self, callback: &'a Callback) -> BoxFuture<'a, Result<WebhookEvent>> {
        Box::pin(async move {
            let invalid = |message: &str| support::webhook_invalid(Self::NAME, message);
            let Some(secret) = self
                .config
                .webhook_signature_key
                .as_ref()
                .filter(|key| !key.is_empty())
            else {
                return Err(Error::config(
                    "`MULTIPAY_SQUARE_WEBHOOK_SIGNATURE_KEY` is unset, so a webhook can't be checked",
                )
                .with_gateway(Self::NAME));
            };
            let Some(webhook_url) = self
                .config
                .webhook_url
                .as_deref()
                .map(str::trim)
                .filter(|url| !url.is_empty())
            else {
                return Err(Error::config(
                    "`MULTIPAY_SQUARE_WEBHOOK_URL` is unset, so a webhook can't be checked",
                )
                .with_gateway(Self::NAME));
            };
            crate::config::checked_address(Some(webhook_url), "MULTIPAY_SQUARE_WEBHOOK_URL")
                .map_err(|error| error.with_gateway(Self::NAME))?;
            let body = callback.raw_body();
            if body.is_empty() {
                return Err(invalid("the webhook carries no body"));
            }
            let Some(signature) = callback
                .header("x-square-hmacsha256-signature")
                .filter(|signature| !signature.trim().is_empty())
            else {
                return Err(invalid(
                    "the webhook carries no `x-square-hmacsha256-signature` header",
                ));
            };
            let mut signed = Vec::with_capacity(webhook_url.len() + body.len());
            signed.extend_from_slice(webhook_url.as_bytes());
            signed.extend_from_slice(body);
            let digest = crate::crypto::hmac_sha256(secret.expose().as_bytes(), &signed)
                .map_err(|_| invalid("the webhook signature key can't sign"))?;
            let expected = base64::engine::general_purpose::STANDARD
                .decode(signature.trim())
                .map_err(|_| invalid("the signature isn't base64"))?;
            if !crate::crypto::constant_time_eq(&digest, &expected) {
                return Err(invalid("the webhook's signature doesn't match its body"));
            }
            let payload: Value =
                serde_json::from_slice(body).map_err(|_| invalid("the body isn't JSON"))?;
            if let Some(time) = support::text_of(&payload, &["created_at"])
                && !support::recent(&time, SystemTime::now())
            {
                return Err(invalid("the webhook is too old or too far ahead"));
            }
            let event_type = support::text_of(&payload, &["type"])
                .unwrap_or_default()
                .into_owned();
            let data_object = support::field(&payload, &["data"])
                .and_then(|data| support::field(data, &["object"]))
                .unwrap_or(&payload);
            let subject = ["payment", "order", "refund"]
                .iter()
                .find_map(|name| support::field(data_object, &[name]))
                .unwrap_or(data_object);

            Ok(WebhookEvent {
                event_id: support::trimmed_of(&payload, &["event_id"]),
                transaction_id: support::text_of(subject, &["order_id", "id"])
                    .filter(|id| !id.is_empty())
                    .map(String::from)
                    .or_else(|| {
                        support::field(&payload, &["data"])
                            .and_then(|data| support::text_of(data, &["id"]))
                            .filter(|id| !id.is_empty())
                            .map(String::from)
                    }),
                status: event_status(&event_type, subject),
                event_type,
                payload,
            })
        })
    }
}

/// The object under `name` in an answer, or the answer itself when there's none.
fn data<'a>(answer: &'a Value, name: &str) -> &'a Value {
    match support::field(answer, &[name]) {
        Some(inner @ Value::Object(_)) => inner,
        _ => answer,
    }
}

/// The first tender of an order.
fn tender(order: &Value) -> Option<&Value> {
    support::field(order, &["tenders"])?.as_array()?.first()
}

/// What an order's first tender, or its total, says was paid.
fn paid_amount(order: &Value) -> Option<Money> {
    tender(order)
        .and_then(|tender| support::field(tender, &["amount_money"]))
        .and_then(money_of)
        .or_else(|| support::field(order, &["total_money"]).and_then(money_of))
}

/// A Square money object's `amount` in minor units and `currency`.
fn money_of(money: &Value) -> Option<Money> {
    let currency = support::currency_of(money, &["currency"])?;

    support::integer_of(money, &["amount"]).map(|minor| Money::from_minor(minor, currency))
}

/// A card's masked number from the tender's card details.
fn card_mask(tender: &Value, last_four: &str) -> Option<String> {
    let brand = support::field(tender, &["card_details"])
        .and_then(|details| support::field(details, &["card"]))
        .and_then(|card| support::text_of(card, &["card_brand"]));

    Some(match brand {
        Some(brand) => format!("{brand} •••• {last_four}"),
        None => format!("•••• {last_four}"),
    })
}

/// An order's state as this crate names it.
fn order_state(state: &str) -> PaymentStatus {
    match state.to_ascii_uppercase().as_str() {
        "OPEN" | "DRAFT" => PaymentStatus::Pending,
        "COMPLETED" => PaymentStatus::Paid,
        "CANCELED" => PaymentStatus::Cancelled,
        _ => PaymentStatus::Unknown,
    }
}

/// A payment's status as this crate names it.
fn payment_state(state: &str) -> PaymentStatus {
    match state.to_ascii_uppercase().as_str() {
        "COMPLETED" => PaymentStatus::Paid,
        "APPROVED" | "PENDING" => PaymentStatus::Pending,
        "CANCELED" => PaymentStatus::Cancelled,
        "FAILED" => PaymentStatus::Failed,
        _ => PaymentStatus::Unknown,
    }
}

/// What a webhook's type and subject report.
fn event_status(event_type: &str, subject: &Value) -> PaymentStatus {
    let state = support::text_of(subject, &["status", "state"]).unwrap_or_default();
    let kind = event_type.to_ascii_lowercase();
    if kind.starts_with("refund.") {
        return match state.to_ascii_uppercase().as_str() {
            "APPROVED" | "COMPLETED" => PaymentStatus::Refunded,
            "REJECTED" | "FAILED" => PaymentStatus::Failed,
            "PENDING" => PaymentStatus::Pending,
            _ => PaymentStatus::Refunded,
        };
    }
    if kind.starts_with("order.") {
        return order_state(&state);
    }

    payment_state(&state)
}

#[cfg(test)]
mod tests {
    use laravel::http::client;

    use super::*;
    use crate::drivers::testing::{settings, with_env};
    use crate::money::Currency;

    const WEBHOOK_URL: &str = "https://shop.test/webhooks/square";

    const VARS: &[(&str, &str)] = &[
        ("MULTIPAY_SQUARE_ACCESS_TOKEN", "EAAA-square-token"),
        ("MULTIPAY_SQUARE_LOCATION_ID", "L123"),
        ("MULTIPAY_SQUARE_CALLBACK_URL", "https://shop.test/callback"),
        ("MULTIPAY_SQUARE_WEBHOOK_URL", WEBHOOK_URL),
        ("MULTIPAY_SQUARE_WEBHOOK_SIGNATURE_KEY", "sig-key-1"),
    ];

    fn vars(without: &str) -> Vec<(String, String)> {
        VARS.iter()
            .filter(|(variable, _)| *variable != without)
            .map(|(variable, value)| ((*variable).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn driver() -> Square {
        Square::new(
            laravel::config().section::<SquareConfig>().clone(),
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

    fn now_text() -> String {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            .to_string()
    }

    fn order(state: &str) -> Value {
        json!({
            "order": {
                "id": "ord_1",
                "state": state,
                "total_money": { "amount": 1250, "currency": "USD" },
                "closed_at": "2024-01-02T03:05:00Z",
                "tenders": [{
                    "id": "tender_1",
                    "payment_id": "pay_1",
                    "amount_money": { "amount": 1250, "currency": "USD" },
                    "created_at": "2024-01-02T03:04:05Z",
                    "card_details": {
                        "status": "CAPTURED",
                        "card": { "card_brand": "VISA", "last_4": "1111" },
                    },
                }],
            }
        })
    }

    fn webhook(body: &Value, signature: Option<String>) -> Callback {
        let raw = serde_json::to_vec(body).unwrap();
        let callback = Callback::from_json(body).unwrap().with_raw_body(raw);
        match signature {
            Some(signature) => {
                callback.with_headers([("x-square-hmacsha256-signature".to_owned(), signature)])
            }
            None => callback,
        }
    }

    fn signed(body: &Value, key: &str) -> String {
        let raw = serde_json::to_vec(body).unwrap();
        let mut payload = WEBHOOK_URL.as_bytes().to_vec();
        payload.extend_from_slice(&raw);
        base64::engine::general_purpose::STANDARD
            .encode(crate::crypto::hmac_sha256(key.as_bytes(), &payload).unwrap())
    }

    #[tokio::test]
    async fn a_purchase_creates_a_payment_link_and_redirects_to_it() {
        with_env(vars(""), || async {
            let http = client::fake().with(
                "connect.squareup.com/v2/online-checkout/payment-links",
                client::response().json(json!({
                    "payment_link": {
                        "id": "L1",
                        "version": 1,
                        "order_id": "ord_1",
                        "url": "https://square.link/u/abc",
                        "long_url": "https://checkout.square.site/merchant/ML1/checkout/abc",
                        "created_at": "2024-01-02T03:04:05Z",
                    }
                })),
            );
            let purchase = Driver::purchase(&driver(), &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "ord_1");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect("https://square.link/u/abc".to_owned())
            );
            http.assert_sent(|request| {
                request.method().as_str() == "POST"
                    && request.url()
                        == "https://connect.squareup.com/v2/online-checkout/payment-links"
                    && request.header("authorization") == Some("Bearer EAAA-square-token")
                    && request.header("square-version") == Some(VERSION)
                    && request.json::<Value>().unwrap()
                        == json!({
                            "idempotency_key": "order-1",
                            "quick_pay": {
                                "name": "A book",
                                "price_money": { "amount": 1250, "currency": "USD" },
                                "location_id": "L123",
                            },
                            "checkout_options": {
                                "redirect_url": "https://shop.test/callback",
                                "ask_for_shipping_address": false,
                            },
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_completed_order_is_a_receipt_and_its_amount_and_currency_are_checked() {
        with_env(vars(""), || async {
            let http = client::fake().with(
                "connect.squareup.com/v2/orders/ord_1",
                client::response().json(order("COMPLETED")),
            );
            let receipt = Driver::verify(
                &driver(),
                &VerifyRequest::new("ord_1", Callback::new()).with_invoice(invoice()),
            )
            .await
            .unwrap();

            assert_eq!(receipt.transaction_id, "ord_1");
            assert_eq!(receipt.reference_id.as_deref(), Some("pay_1"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(1_250, Currency::Usd))
            );
            assert_eq!(receipt.card_pan_masked.as_deref(), Some("VISA •••• 1111"));
            assert_eq!(receipt.paid_at.as_deref(), Some("2024-01-02T03:04:05Z"));
            http.assert_sent(|request| {
                request.method().as_str() == "GET"
                    && request.url() == "https://connect.squareup.com/v2/orders/ord_1"
                    && request.header("authorization") == Some("Bearer EAAA-square-token")
            });
        })
        .await;
    }

    #[tokio::test]
    async fn an_unpaid_order_is_refused_and_a_canceled_one_is_the_buyers() {
        with_env(vars(""), || async {
            for (state, cancelled) in [("OPEN", false), ("DRAFT", false), ("CANCELED", true)] {
                let _http = client::fake().with(
                    "connect.squareup.com/v2/orders/ord_1",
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
    async fn a_lost_answer_at_verify_or_refund_is_uncertain() {
        with_env(vars(""), || async {
            for outage in [
                client::FakeHandler::from(client::response().status(500)),
                client::failed_connection(),
            ] {
                let _http = client::fake().with("connect.squareup.com/**", outage);
                let verify =
                    Driver::verify(&driver(), &VerifyRequest::new("ord_1", Callback::new()))
                        .await
                        .unwrap_err();
                let mut request =
                    RefundRequest::new("ord_1").with_amount(Money::from_minor(500, Currency::Usd));
                request.reference_id = Some("pay_1".to_owned());
                let refund = Driver::refund(&driver(), &request).await.unwrap_err();
                let purchase = Driver::purchase(&driver(), &invoice()).await.unwrap_err();

                for uncertain in [&verify, &refund] {
                    assert!(uncertain.is_uncertain(), "{uncertain}");
                    assert_eq!(uncertain.transaction_id(), Some("ord_1"));
                }
                assert_eq!(purchase.kind(), ErrorKind::Transient);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_paid_amount_that_differs_from_the_invoice_is_refused() {
        with_env(vars(""), || async {
            for (amount, currency) in [(1000, "USD"), (1250, "EUR")] {
                let mut answer = order("COMPLETED");
                answer["order"]["total_money"] = json!({ "amount": amount, "currency": currency });
                answer["order"]["tenders"][0]["amount_money"] =
                    json!({ "amount": amount, "currency": currency });
                let _http = client::fake().with(
                    "connect.squareup.com/v2/orders/ord_1",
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
                    "{amount} {currency}"
                );
                assert_eq!(error.transaction_id(), Some("ord_1"));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_refund_gives_back_the_whole_order_or_part_of_a_payment() {
        with_env(vars(""), || async {
            let http = client::fake()
                .with(
                    "connect.squareup.com/v2/orders/ord_1",
                    client::response().json(order("COMPLETED")),
                )
                .with(
                    "connect.squareup.com/v2/refunds",
                    client::response().json(json!({
                        "refund": {
                            "id": "ref_1",
                            "status": "PENDING",
                            "payment_id": "pay_1",
                            "amount_money": { "amount": 1250, "currency": "USD" },
                        }
                    })),
                );
            let driver = driver();

            let whole = Driver::refund(&driver, &RefundRequest::new("ord_1"))
                .await
                .unwrap();
            let mut partial =
                RefundRequest::new("ord_1").with_amount(Money::from_minor(500, Currency::Usd));
            partial.reference_id = Some("pay_1".to_owned());
            let part = Driver::refund(&driver, &partial).await.unwrap();

            assert_eq!(whole.reference_id.as_deref(), Some("ref_1"));
            assert_eq!(whole.amount, Some(Money::from_minor(1_250, Currency::Usd)));
            assert_eq!(part.reference_id, whole.reference_id);
            let bodies: Vec<Value> = http
                .sent()
                .iter()
                .filter(|request| request.url().ends_with("/v2/refunds"))
                .map(|request| request.json::<Value>().unwrap())
                .collect();
            assert_eq!(bodies.len(), 2);
            assert_eq!(bodies[0]["payment_id"], "pay_1");
            assert_eq!(
                bodies[0]["amount_money"],
                json!({ "amount": 1250, "currency": "USD" })
            );
            assert_eq!(bodies[1]["payment_id"], "pay_1");
            assert_eq!(
                bodies[1]["amount_money"],
                json!({ "amount": 500, "currency": "USD" })
            );
            assert_ne!(bodies[0]["idempotency_key"], bodies[1]["idempotency_key"]);
        })
        .await;
    }

    #[tokio::test]
    async fn a_rejected_refund_is_refused() {
        with_env(vars(""), || async {
            let _http = client::fake().with(
                "connect.squareup.com/v2/refunds",
                client::response().json(json!({
                    "refund": { "id": "ref_1", "status": "REJECTED" }
                })),
            );
            let mut request =
                RefundRequest::new("ord_1").with_amount(Money::from_minor(500, Currency::Usd));
            request.reference_id = Some("pay_1".to_owned());
            let error = Driver::refund(&driver(), &request).await.unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Refused);
            assert_eq!(error.stage(), Stage::Refund);
        })
        .await;
    }

    #[tokio::test]
    async fn an_orders_state_is_read_by_status_and_mapped() {
        with_env(vars(""), || async {
            for (state, expected) in [
                ("OPEN", PaymentStatus::Pending),
                ("DRAFT", PaymentStatus::Pending),
                ("COMPLETED", PaymentStatus::Paid),
                ("CANCELED", PaymentStatus::Cancelled),
                ("something_new", PaymentStatus::Unknown),
            ] {
                let _http = client::fake().with(
                    "connect.squareup.com/v2/orders/ord_1",
                    client::response().json(order(state)),
                );
                let read = Driver::status(&driver(), "ord_1").await.unwrap();

                assert_eq!(read.status, expected, "{state}");
                assert_eq!(read.provider_status.as_deref(), Some(state));
                assert_eq!(read.amount, Some(Money::from_minor(1_250, Currency::Usd)));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_signed_webhook_reports_its_event_and_its_order() {
        with_env(vars(""), || async {
            let driver = driver();
            let body = json!({
                "type": "payment.updated",
                "event_id": "evt_1",
                "created_at": now_text(),
                "data": {
                    "type": "payment",
                    "id": "pay_1",
                    "object": { "payment": {
                        "id": "pay_1",
                        "order_id": "ord_1",
                        "status": "COMPLETED",
                        "amount_money": { "amount": 1250, "currency": "USD" },
                    } }
                }
            });
            let event = driver
                .verify_webhook(&webhook(&body, Some(signed(&body, "sig-key-1"))))
                .await
                .unwrap();

            assert_eq!(event.event_id.as_deref(), Some("evt_1"));
            assert_eq!(event.event_type, "payment.updated");
            assert_eq!(event.transaction_id.as_deref(), Some("ord_1"));
            assert_eq!(event.status, PaymentStatus::Paid);

            let refund = json!({
                "type": "refund.updated",
                "created_at": now_text(),
                "data": { "type": "refund", "object": { "refund": {
                    "id": "ref_1", "payment_id": "pay_1", "status": "APPROVED",
                } } }
            });
            let event = driver
                .verify_webhook(&webhook(&refund, Some(signed(&refund, "sig-key-1"))))
                .await
                .unwrap();

            assert_eq!(event.status, PaymentStatus::Refunded);
            assert_eq!(event.transaction_id.as_deref(), Some("ref_1"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_webhook_that_isnt_signed_right_is_refused() {
        with_env(vars(""), || async {
            let driver = driver();
            let body = json!({
                "type": "payment.updated",
                "created_at": now_text(),
                "data": { "type": "payment", "object": { "payment": {
                    "id": "pay_1", "status": "COMPLETED",
                } } }
            });
            let mut tampered = body.clone();
            tampered["data"]["object"]["payment"]["status"] = json!("FAILED");
            let expired = json!({
                "type": "payment.updated",
                "created_at": "2020-01-01T00:00:00Z",
                "data": { "type": "payment", "object": { "payment": {
                    "id": "pay_1", "status": "COMPLETED",
                } } }
            });
            for (name, callback) in [
                (
                    "tampered body",
                    webhook(&tampered, Some(signed(&body, "sig-key-1"))),
                ),
                ("wrong key", webhook(&body, Some(signed(&body, "other")))),
                (
                    "body signed without the notification URL",
                    webhook(
                        &body,
                        Some(
                            base64::engine::general_purpose::STANDARD.encode(
                                crate::crypto::hmac_sha256(
                                    b"sig-key-1",
                                    &serde_json::to_vec(&body).unwrap(),
                                )
                                .unwrap(),
                            ),
                        ),
                    ),
                ),
                ("missing signature", webhook(&body, None)),
                (
                    "malformed signature",
                    webhook(&body, Some("not base64!".to_owned())),
                ),
                (
                    "expired",
                    webhook(&expired, Some(signed(&expired, "sig-key-1"))),
                ),
            ] {
                let error = driver.verify_webhook(&callback).await.unwrap_err();

                assert_eq!(error.kind(), ErrorKind::WebhookInvalid, "{name}: {error}");
                assert_eq!(error.stage(), Stage::Webhook);
                assert_eq!(error.gateway(), Some("square"));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn the_callback_names_the_order() {
        with_env(vars(""), || async {
            let driver = driver();

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("orderId", "ord_1")]))
                    .unwrap(),
                "ord_1"
            );
            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("order_id", "ord_2")]))
                    .unwrap(),
                "ord_2"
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
            "MULTIPAY_SQUARE_ACCESS_TOKEN",
            "MULTIPAY_SQUARE_LOCATION_ID",
            "MULTIPAY_SQUARE_CALLBACK_URL",
        ] {
            with_env(vars(variable), || async {
                let error = Square::new(
                    laravel::config().section::<SquareConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{variable}");
                assert!(error.message().contains(variable), "{error}");
                assert_eq!(error.gateway(), Some("square"));
            })
            .await;
        }
        with_env(vars("MULTIPAY_SQUARE_WEBHOOK_SIGNATURE_KEY"), || async {
            let error =
                Driver::verify_webhook(&driver(), &Callback::new().with_raw_body(b"{}".to_vec()))
                    .await
                    .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Config);
            assert!(
                error
                    .message()
                    .contains("MULTIPAY_SQUARE_WEBHOOK_SIGNATURE_KEY"),
                "{error}"
            );
        })
        .await;
        with_env(vars("MULTIPAY_SQUARE_WEBHOOK_URL"), || async {
            let driver = driver();
            let body = json!({ "type": "payment.updated", "created_at": now_text() });
            let error =
                Driver::verify_webhook(&driver, &webhook(&body, Some(signed(&body, "sig-key-1"))))
                    .await
                    .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Config);
            assert!(
                error.message().contains("MULTIPAY_SQUARE_WEBHOOK_URL"),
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
                !printed.contains("EAAA-square-token") && !printed.contains("sig-key-1"),
                "{printed}"
            );
        })
        .await;
    }
}
