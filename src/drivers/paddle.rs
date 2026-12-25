//! The `paddle` gateway driver: Paddle Billing's API.
//!
//! A payment is a transaction with one item priced per request, and the browser is sent to Paddle
//! Checkout. The transaction's Paddle id (`txn_…`) is the transaction id; Paddle appends it to the
//! configured return address as `?_txn=txn_…`, which the callback reads. The application's own
//! reference travels in the transaction's `custom_data`.
//!
//! A refund is an adjustment of `action` `refund` against the transaction's line items, which are
//! read from the transaction first. Paddle requires a `reason` for every adjustment; this driver
//! sends `REFUND_REASON`.
//!
//! Webhooks: Paddle signs the body as it arrived, so the callback has to carry it through
//! [`raw_body`](crate::types::Callback::raw_body); a body parsed and written again doesn't verify.

use std::fmt;
use std::str::FromStr;
use std::time::{Duration, SystemTime};

use laravel::http::client;
use serde_json::{Value, json};

use crate::Settings;
use crate::config::PaddleConfig;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::money::{Currency, Money};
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

/// The live API's address. Sandbox accounts use the same API under another address.
const LIVE: &str = "https://api.paddle.com";
const SANDBOX: &str = "https://sandbox-api.paddle.com";

/// Why an adjustment is made, which Paddle requires and this driver has no setting for.
const REFUND_REASON: &str = "Refund requested through the merchant's application";

/// How close Paddle's signature timestamp has to be to now. Paddle's SDKs reject events more than
/// five seconds old.
const SIGNATURE_TOLERANCE: Duration = Duration::from_secs(5);

const CANCELLED: &str =
    "the buyer left Paddle Checkout without paying, or the transaction was canceled";

/// Paddle Billing's gateway.
pub struct Paddle {
    config: PaddleConfig,
    base: &'static str,
    timeout: Duration,
}

impl Paddle {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "paddle";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`] error naming the variable
    /// when the API key is unset or the callback address is missing or not an absolute `http://`
    /// or `https://` one.
    pub fn new(config: PaddleConfig, settings: &Settings) -> Result<Self> {
        if config.api_key.as_ref().is_none_or(|key| key.is_empty()) {
            return Err(Error::config(
                "`MULTIPAY_PADDLE_API_KEY` is unset, so the gateway can't authenticate",
            )
            .with_gateway(Self::NAME));
        }
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_PADDLE_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            base: if config.sandbox == Some(true) {
                SANDBOX
            } else {
                LIVE
            },
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// Send a JSON request as the account and read the gateway's answer.
    async fn call(
        &self,
        stage: Stage,
        stakes: Stakes,
        request: client::PendingRequest,
    ) -> Result<Value> {
        let request = request
            .header("Authorization", format!("Bearer {}", self.key()))
            .timeout(self.timeout);

        support::json_request(Self::NAME, stage, stakes, request).await
    }

    /// Read a transaction.
    async fn transaction(&self, stage: Stage, stakes: Stakes, id: &str) -> Result<Value> {
        let answer = self
            .call(
                stage,
                stakes,
                http::client()
                    .get(format!("{}/transactions/{id}", self.base))
                    .accept_json(),
            )
            .await?;

        Ok(data(&answer).clone())
    }

    /// The API key every request is sent under.
    fn key(&self) -> &str {
        self.config.api_key.as_ref().map_or("", Secret::expose)
    }
}

impl Driver for Paddle {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        let id = callback
            .get("_txn")
            .or_else(|| callback.get("txn"))
            .filter(|id| !id.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `_txn` transaction")
                    .with_gateway(Self::NAME)
            })?;

        Ok(id)
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let total =
                support::iso(invoice.check()?).map_err(|error| error.with_gateway(Self::NAME))?;
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_PADDLE_CALLBACK_URL",
            )?;
            let reference = invoice
                .transaction_id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let body = json!({
                "items": [{
                    "quantity": 1,
                    "price": {
                        "custom_price": {
                            "amount": total.to_decimal_string(),
                            "currency_code": total.currency().code(),
                        },
                    },
                }],
                "custom_data": { "order_id": reference },
                "checkout": { "settings": { "success_url": callback } },
            });
            let answer = self
                .call(
                    Stage::Purchase,
                    Stakes::MovesNothing,
                    http::client()
                        .post(format!("{}/transactions", self.base))
                        .json(&body),
                )
                .await?;
            let transaction = data(&answer);
            let id = support::text_of(transaction, &["id"])
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Transient,
                        Stage::Purchase,
                        "the gateway's answer names no transaction `id`",
                    )
                    .with_gateway(Self::NAME)
                })?
                .into_owned();
            let checkout = support::field(transaction, &["checkout"])
                .and_then(|checkout| support::text_of(checkout, &["url"]))
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Transient,
                        Stage::Purchase,
                        "the gateway's answer names no checkout address",
                    )
                    .with_gateway(Self::NAME)
                })?;

            Ok(PurchaseResult {
                transaction_id: id,
                action: PaymentAction::Redirect(page(&checkout)?),
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let id = &request.transaction_id;
            let at = |error: Error| error.with_transaction_id(id);
            let transaction = self
                .transaction(Stage::Verify, Stakes::MovesMoney, id)
                .await
                .map_err(at)?;
            let state = state(&transaction);

            if !matches!(state.as_str(), "billed" | "completed" | "paid") {
                return Err(at(unpaid(&state)));
            }

            let mut receipt = Receipt::new(id);
            // The invoice number is what the buyer's statement and invoice show.
            receipt.reference_id = support::text_of(&transaction, &["invoice_number"])
                .filter(|number| !number.is_empty())
                .map(String::from);
            receipt.amount =
                support::paid_in(Self::NAME, request, paid(&transaction)).map_err(at)?;

            Ok(receipt)
        })
    }

    fn refund<'a>(&'a self, request: &'a RefundRequest) -> BoxFuture<'a, Result<RefundResult>> {
        Box::pin(async move {
            let id = &request.transaction_id;
            let at = |error: Error| error.with_transaction_id(id);
            // The items an adjustment names are read from the transaction first.
            let transaction = self
                .transaction(Stage::Refund, Stakes::MovesNothing, id)
                .await
                .map_err(at)?;
            let items = line_items(&transaction);
            let Some(first) = items.first() else {
                return Err(at(Error::validation(
                    Stage::Refund,
                    "the transaction names no line item to refund",
                )
                .with_gateway(Self::NAME)));
            };
            let entries = match &request.amount {
                None => items
                    .iter()
                    .map(|item| json!({ "item_id": item, "type": "full" }))
                    .collect::<Vec<_>>(),
                Some(part) => {
                    let currency = currency(&transaction);
                    if currency.is_some_and(|currency| currency != part.currency()) {
                        return Err(at(Error::validation(
                            Stage::Refund,
                            format!(
                                "{part} is to be given back in the transaction's currency, {}",
                                currency.map_or_else(String::new, |currency| currency
                                    .code()
                                    .to_owned())
                            ),
                        )
                        .with_gateway(Self::NAME)));
                    }
                    // ponytail: a partial refund of several items is taken from the first one;
                    // name each part when an application needs them split.
                    vec![json!({
                        "item_id": first,
                        "type": "partial",
                        "amount": part.to_decimal_string(),
                    })]
                }
            };
            let body = json!({
                "action": "refund",
                "transaction_id": id,
                "reason": REFUND_REASON,
                "items": entries,
            });
            let answer = self
                .call(
                    Stage::Refund,
                    Stakes::MovesMoney,
                    http::client()
                        .post(format!("{}/adjustments", self.base))
                        .header("Paddle-Request-Id", uuid::Uuid::new_v4().to_string())
                        .json(&body),
                )
                .await
                .map_err(at)?;
            let adjustment = data(&answer);
            let mut refunded = RefundResult::new(id);
            refunded.reference_id = support::text_of(adjustment, &["id"])
                .filter(|adjustment| !adjustment.is_empty())
                .map(String::from);
            refunded.amount = paid(adjustment);

            Ok(refunded)
        })
    }

    fn status<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<StatusResult>> {
        Box::pin(async move {
            let transaction = self
                .transaction(Stage::Status, Stakes::MovesNothing, transaction_id)
                .await
                .map_err(|error| error.with_transaction_id(transaction_id))?;
            let state = state(&transaction);

            Ok(StatusResult {
                transaction_id: transaction_id.to_owned(),
                status: payment_status(&state),
                provider_status: Some(state),
                amount: paid(&transaction),
            })
        })
    }

    fn verify_webhook<'a>(&'a self, callback: &'a Callback) -> BoxFuture<'a, Result<WebhookEvent>> {
        Box::pin(async move {
            let Some(secret) = self
                .config
                .webhook_secret
                .as_ref()
                .filter(|secret| !secret.is_empty())
            else {
                return Err(Error::config(
                    "`MULTIPAY_PADDLE_WEBHOOK_SECRET` is unset, so a webhook can't be checked",
                )
                .with_gateway(Self::NAME));
            };
            let invalid = |message: &str| support::webhook_invalid(Self::NAME, message);
            let Some(header) = callback
                .header("paddle-signature")
                .filter(|header| !header.trim().is_empty())
            else {
                return Err(invalid("the webhook carries no `Paddle-Signature` header"));
            };
            let Some(time) = support::signed_at(header) else {
                return Err(invalid("the webhook's signature names no time"));
            };
            if !support::is_fresh_within(time, SystemTime::now(), SIGNATURE_TOLERANCE) {
                return Err(invalid(
                    "the webhook's signature is too old or too far ahead",
                ));
            }
            let body = callback.raw_body();
            let Ok(body) = std::str::from_utf8(body) else {
                return Err(invalid("the webhook's body isn't text"));
            };
            if body.trim().is_empty() {
                return Err(invalid("the webhook's body is empty"));
            }
            let signatures = support::signature_values(header, "h1");
            if signatures.is_empty() {
                return Err(invalid("the webhook's signature carries no hash"));
            }
            let signed = format!("{time}:{body}");
            let digest = crate::crypto::hmac_sha256(secret.expose().as_bytes(), signed.as_bytes())
                .map_err(|_| invalid("the webhook secret can't sign"))?;
            if !signatures
                .iter()
                .any(|signature| support::hex_matches(&digest, signature))
            {
                return Err(invalid("the webhook's signature doesn't match its body"));
            }
            let payload: Value = serde_json::from_slice(body.as_bytes())
                .map_err(|_| invalid("the webhook's body isn't JSON"))?;
            let data = data(&payload);
            let event_type = support::text_of(&payload, &["event_type"])
                .unwrap_or_default()
                .into_owned();

            Ok(WebhookEvent {
                event_id: support::trimmed_of(&payload, &["event_id"]),
                transaction_id: support::text_of(data, &["transaction_id", "id"])
                    .filter(|id| !id.is_empty())
                    .map(String::from),
                status: if event_type.to_ascii_lowercase().contains("refund")
                    || (event_type.to_ascii_lowercase().contains("adjustment")
                        && support::text_of(data, &["action"])
                            .is_some_and(|action| action.eq_ignore_ascii_case("refund")))
                {
                    PaymentStatus::Refunded
                } else if event_type.eq_ignore_ascii_case("transaction.payment_failed") {
                    PaymentStatus::Failed
                } else {
                    payment_status(&state(data))
                },
                event_type,
                payload,
            })
        })
    }
}

impl fmt::Debug for Paddle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Paddle")
            .field("base", &self.base)
            .field("callback_url", &self.config.callback_url)
            .field("webhook_secret", &self.config.webhook_secret)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

/// The `data` object of an answer, or the answer itself when the gateway sent it without one.
fn data(answer: &Value) -> &Value {
    match support::field(answer, &["data"]) {
        Some(inner @ Value::Object(_)) => inner,
        _ => answer,
    }
}

/// The currency the transaction's amounts are in, which a refund is given back in.
fn currency(transaction: &Value) -> Option<Currency> {
    let details = support::field(transaction, &["details"]).unwrap_or(transaction);

    support::currency_of(details, &["currency_code"]).or_else(|| {
        support::field(details, &["totals"])
            .and_then(|totals| support::currency_of(totals, &["currency_code"]))
    })
}

/// The transaction's status, in the spelling this crate compares in.
fn state(transaction: &Value) -> String {
    support::text_of(transaction, &["status"])
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

/// Why a transaction that isn't paid isn't: the buyer's doing, or the gateway's.
fn unpaid(state: &str) -> Error {
    let (kind, message) = if state == "canceled" || state == "cancelled" {
        (ErrorKind::UserCancelled, CANCELLED.to_owned())
    } else {
        (
            ErrorKind::Refused,
            format!("Paddle says the payment is `{state}`, not paid"),
        )
    };

    Error::new(kind, Stage::Verify, message).with_gateway(Paddle::NAME)
}

/// The transaction's state as this crate names it.
fn payment_status(state: &str) -> PaymentStatus {
    match state {
        "draft" | "ready" | "ready_to_bill" => PaymentStatus::Pending,
        "billed" | "completed" | "paid" => PaymentStatus::Paid,
        "canceled" | "cancelled" => PaymentStatus::Cancelled,
        "past_due" => PaymentStatus::Failed,
        _ => PaymentStatus::Unknown,
    }
}

/// The ids of the transaction's line items, which an adjustment is made against.
fn line_items(transaction: &Value) -> Vec<String> {
    let items = support::field(transaction, &["details"])
        .and_then(|details| support::field(details, &["line_items"]))
        .or_else(|| support::field(transaction, &["items"]))
        .and_then(Value::as_array);
    items
        .map(|items| {
            items
                .iter()
                .filter_map(|item| support::text_of(item, &["id"]))
                .filter(|id| !id.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

/// What the gateway says a transaction (or an adjustment) is worth: its totals in their currency,
/// or the amount that was billed when the gateway names one.
fn paid(object: &Value) -> Option<Money> {
    let billed = support::field(object, &["billed"]).and_then(|billed| {
        let currency = support::currency_of(billed, &["currency_code"])?;
        support::decimal_of(billed, &["amount"], currency)
    });
    billed.or_else(|| {
        let totals = support::field(
            support::field(object, &["details"]).unwrap_or(object),
            &["totals"],
        )?;
        let currency = support::currency_of(totals, &["currency_code"])
            .or_else(|| support::currency_of(object, &["currency_code"]))?;
        support::decimal_of(totals, &["grand_total", "total"], currency)
    })
}

/// A payment page the browser opens, which has to be an `http://` or `https://` address.
fn page(address: &str) -> Result<String> {
    let page = address.trim();
    let open = url::Url::from_str(page).is_ok_and(|url| matches!(url.scheme(), "http" | "https"));

    open.then(|| page.to_owned()).ok_or_else(|| {
        Error::validation(
            Stage::Purchase,
            "the gateway's checkout isn't an `http://` or `https://` address",
        )
        .with_gateway(Paddle::NAME)
    })
}

#[cfg(test)]
mod tests {
    use laravel::http::client;

    use super::*;
    use crate::drivers::testing::{settings, with_env};

    const VARS: &[(&str, &str)] = &[
        ("MULTIPAY_PADDLE_API_KEY", "paddle_key-1"),
        ("MULTIPAY_PADDLE_CALLBACK_URL", "https://shop.test/callback"),
        ("MULTIPAY_PADDLE_WEBHOOK_SECRET", "whsec-1"),
    ];

    const SECRET: &str = "whsec-1";

    fn vars(without: &str) -> Vec<(String, String)> {
        VARS.iter()
            .filter(|(variable, _)| *variable != without)
            .map(|(variable, value)| ((*variable).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn config() -> PaddleConfig {
        laravel::config().section::<PaddleConfig>().clone()
    }

    fn driver() -> Paddle {
        Paddle::new(config(), &settings()).unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(1_250, Currency::Usd))
            .transaction_id("order-1")
    }

    fn transaction(state: &str) -> client::FakeResponse {
        client::response().json(json!({ "data": {
            "id": "txn_01hvcc93znj3mpqt1tenkjb04y",
            "status": state,
            "invoice_number": "INV-2024-0001",
            "checkout": { "url": "https://checkout.paddle.com/txn-1" },
            "details": {
                "currency_code": "usd",
                "totals": { "total": "12.50", "grand_total": "12.50", "currency_code": "usd" },
                "line_items": [
                    { "id": "txnitm_01hvcc94b7qgz60qmrqmbm19zw", "quantity": 1 },
                    { "id": "txnitm_01hvcc94b7qgz60qmrqmbm19zx", "quantity": 2 },
                ],
            },
        }}))
    }

    fn hash(body: &str, time: u64, secret: &str) -> String {
        let digest =
            crate::crypto::hmac_sha256(secret.as_bytes(), format!("{time}:{body}").as_bytes())
                .unwrap();
        hex::encode(digest)
    }

    fn signed(body: &str, time: u64, secret: &str) -> String {
        format!("ts={time};h1={}", hash(body, time, secret))
    }

    fn now() -> u64 {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    fn webhook(body: &str, signature: Option<String>) -> Callback {
        let callback = Callback::from_json(&serde_json::from_str(body).unwrap()).unwrap();
        let callback = callback.with_raw_body(body.as_bytes().to_vec());
        match signature {
            Some(signature) => callback.with_headers([("Paddle-Signature".to_owned(), signature)]),
            None => callback,
        }
    }

    #[tokio::test]
    async fn a_purchase_asks_for_a_transaction_priced_per_request() {
        with_env(vars(""), || async {
            let http = client::fake().with("api.paddle.com/transactions", transaction("draft"));
            let purchase = Driver::purchase(&driver(), &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "txn_01hvcc93znj3mpqt1tenkjb04y");
            http.assert_sent(|request| {
                request.method().as_str() == "POST"
                    && request.url() == "https://api.paddle.com/transactions"
                    && request.header("authorization") == Some("Bearer paddle_key-1")
                    && request.json::<Value>().unwrap()
                        == json!({
                            "items": [{
                                "quantity": 1,
                                "price": { "custom_price": { "amount": "12.50", "currency_code": "USD" } },
                            }],
                            "custom_data": { "order_id": "order-1" },
                            "checkout": { "settings": { "success_url": "https://shop.test/callback" } },
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_purchase_is_sent_to_the_sandbox_and_its_checkout_opened() {
        let mut sandbox = vars("");
        sandbox.push(("MULTIPAY_PADDLE_SANDBOX".to_owned(), "true".to_owned()));
        with_env(sandbox, || async {
            let http = client::fake().with("sandbox-api.paddle.com/transactions", client::response().json(json!({
                "data": { "id": "txn_01hvcc93znj3mpqt1tenkjb04y", "checkout": { "url": "https://checkout.paddle.com/txn-1" } },
            })));

            let purchase = Driver::purchase(&driver(), &invoice()).await.unwrap();

            assert_eq!(
                purchase.action,
                PaymentAction::Redirect("https://checkout.paddle.com/txn-1".to_owned())
            );
            http.assert_sent(|request| {
                request.url() == "https://sandbox-api.paddle.com/transactions"
                    && request.header("authorization") == Some("Bearer paddle_key-1")
            });
        })
        .await;
        with_env(vars(""), || async {
            assert_eq!(driver().base, LIVE);
        })
        .await;
    }

    #[tokio::test]
    async fn a_paid_transaction_is_a_receipt_and_its_totals_are_checked() {
        with_env(vars(""), || async {
            let http = client::fake().with(
                "api.paddle.com/transactions/txn_01hvcc93znj3mpqt1tenkjb04y",
                transaction("completed"),
            );
            let request = VerifyRequest::new(
                "txn_01hvcc93znj3mpqt1tenkjb04y",
                Callback::from_query("_txn=txn_01hvcc93znj3mpqt1tenkjb04y"),
            )
            .with_invoice(invoice());
            let receipt = Driver::verify(&driver(), &request).await.unwrap();

            assert_eq!(receipt.transaction_id, "txn_01hvcc93znj3mpqt1tenkjb04y");
            assert_eq!(receipt.reference_id.as_deref(), Some("INV-2024-0001"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(1_250, Currency::Usd))
            );
            http.assert_sent(|request| {
                request.method().as_str() == "GET"
                    && request.url()
                        == "https://api.paddle.com/transactions/txn_01hvcc93znj3mpqt1tenkjb04y"
                    && request.header("authorization") == Some("Bearer paddle_key-1")
            });
        })
        .await;
    }

    #[tokio::test]
    async fn an_unpaid_transaction_is_a_refusal_and_a_canceled_one_the_buyers() {
        with_env(vars(""), || async {
            let driver = driver();
            for (state, kind) in [
                ("canceled", ErrorKind::UserCancelled),
                ("cancelled", ErrorKind::UserCancelled),
                ("draft", ErrorKind::Refused),
                ("ready", ErrorKind::Refused),
                ("ready_to_bill", ErrorKind::Refused),
                ("pending", ErrorKind::Refused),
                ("past_due", ErrorKind::Refused),
            ] {
                let _http =
                    client::fake().with("api.paddle.com/transactions/*", transaction(state));
                let error = Driver::verify(
                    &driver,
                    &VerifyRequest::new("txn_01hvcc93znj3mpqt1tenkjb04y", Callback::new()),
                )
                .await
                .unwrap_err();

                assert_eq!(error.kind(), kind, "{state}: {error}");
                assert_eq!(
                    error.transaction_id(),
                    Some("txn_01hvcc93znj3mpqt1tenkjb04y")
                );
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_answer_at_verify_or_refund_is_uncertain() {
        with_env(vars(""), || async {
            let id = "txn_01hvcc93znj3mpqt1tenkjb04y";
            for outage in [
                client::FakeHandler::from(client::response().status(500)),
                client::failed_connection(),
            ] {
                let _http = client::fake().with("api.paddle.com/*", outage);
                let verify = Driver::verify(&driver(), &VerifyRequest::new(id, Callback::new()))
                    .await
                    .unwrap_err();
                let refund = Driver::refund(&driver(), &RefundRequest::new(id))
                    .await
                    .unwrap_err();

                assert!(verify.is_uncertain(), "{verify}");
                assert_eq!(verify.transaction_id(), Some(id));
                // The refund's first request reads the transaction and moved nothing.
                assert_eq!(refund.kind(), ErrorKind::Transient, "{refund}");
                assert_eq!(refund.stage(), Stage::Refund);
            }
            let _http = client::fake()
                .with("api.paddle.com/transactions/*", transaction("paid"))
                .with("api.paddle.com/adjustments", client::response().status(500));
            let error = Driver::refund(&driver(), &RefundRequest::new(id))
                .await
                .unwrap_err();

            assert!(error.is_uncertain(), "{error}");
            assert_eq!(error.transaction_id(), Some(id));
        })
        .await;
    }

    #[tokio::test]
    async fn a_paid_amount_that_differs_from_the_invoice_is_refused() {
        with_env(vars(""), || async {
            for (total, currency) in [("10.00", "usd"), ("12.50", "eur")] {
                let _http = client::fake().with(
                    "api.paddle.com/transactions/*",
                    client::response().json(json!({ "data": {
                        "id": "txn_1", "status": "paid",
                        "details": { "totals": { "total": total, "currency_code": currency } },
                    }})),
                );
                let error = Driver::verify(
                    &driver(),
                    &VerifyRequest::new("txn_1", Callback::new()).with_invoice(invoice()),
                )
                .await
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::AmountMismatch, "{total} {currency}");
                assert_eq!(error.transaction_id(), Some("txn_1"));
            }
            // An amount the gateway billed, in the currency it names.
            let _http = client::fake().with(
                "api.paddle.com/transactions/*",
                client::response().json(json!({ "data": {
                    "id": "txn_1", "status": "paid", "billed": { "amount": "12.50", "currency_code": "USD" },
                }})),
            );
            let receipt = Driver::verify(
                &driver(),
                &VerifyRequest::new("txn_1", Callback::new()).with_invoice(invoice()),
            )
            .await
            .unwrap();

            assert_eq!(receipt.amount, Some(Money::from_minor(1_250, Currency::Usd)));
        })
        .await;
    }

    #[tokio::test]
    async fn a_refund_adjusts_every_item_or_part_of_the_first_one() {
        with_env(vars(""), || async {
            let http = client::fake()
                .with("api.paddle.com/transactions/*", transaction("paid"))
                .with(
                    "api.paddle.com/adjustments",
                    client::response().json(json!({ "data": {
                        "id": "adj_01hvgf2s84dr6reszzg29zbvcm",
                        "action": "refund",
                        "totals": { "grand_total": "12.50", "currency_code": "USD" },
                    }})),
                );
            let driver = driver();

            let whole = Driver::refund(&driver, &RefundRequest::new("txn_01hvcc93znj3mpqt1tenkjb04y"))
                .await
                .unwrap();
            let part = Driver::refund(
                &driver,
                &RefundRequest::new("txn_01hvcc93znj3mpqt1tenkjb04y")
                    .with_amount(Money::from_minor(500, Currency::Usd)),
            )
            .await
            .unwrap();

            assert_eq!(
                whole.reference_id.as_deref(),
                Some("adj_01hvgf2s84dr6reszzg29zbvcm")
            );
            assert_eq!(whole.amount, Some(Money::from_minor(1_250, Currency::Usd)));
            let sent = http.sent();
            let adjustments: Vec<Value> = sent
                .iter()
                .filter(|request| request.url() == "https://api.paddle.com/adjustments")
                .map(|request| request.json::<Value>().unwrap())
                .collect();
            let ids: Vec<String> = sent
                .iter()
                .filter(|request| request.url().ends_with("/adjustments"))
                .filter_map(|request| request.header("paddle-request-id").map(str::to_owned))
                .collect();

            assert_eq!(ids.len(), 2);
            assert_ne!(ids[0], ids[1], "every adjustment has its own request id");
            assert_eq!(
                adjustments,
                [
                    json!({
                        "action": "refund",
                        "transaction_id": "txn_01hvcc93znj3mpqt1tenkjb04y",
                        "reason": REFUND_REASON,
                        "items": [
                            { "item_id": "txnitm_01hvcc94b7qgz60qmrqmbm19zw", "type": "full" },
                            { "item_id": "txnitm_01hvcc94b7qgz60qmrqmbm19zx", "type": "full" },
                        ],
                    }),
                    json!({
                        "action": "refund",
                        "transaction_id": "txn_01hvcc93znj3mpqt1tenkjb04y",
                        "reason": REFUND_REASON,
                        "items": [
                            { "item_id": "txnitm_01hvcc94b7qgz60qmrqmbm19zw", "type": "partial", "amount": "5.00" },
                        ],
                    }),
                ]
            );
            assert_eq!(part.reference_id, whole.reference_id);
        })
        .await;
    }

    #[tokio::test]
    async fn a_partial_refund_in_another_currency_or_without_items_is_refused() {
        with_env(vars(""), || async {
            let driver = driver();
            let _http = client::fake().with("api.paddle.com/transactions/*", transaction("paid"));
            let error = Driver::refund(
                &driver,
                &RefundRequest::new("txn_1").with_amount(Money::from_minor(500, Currency::Eur)),
            )
            .await
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Refund);
            drop(_http);
            let nothing = client::fake().with(
                "api.paddle.com/transactions/*",
                client::response().json(json!({ "data": {
                    "id": "txn_1", "status": "paid", "details": { "line_items": [] },
                }})),
            );

            let error = Driver::refund(&driver, &RefundRequest::new("txn_1"))
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Validation);
            assert!(error.message().contains("line item"), "{error}");
            nothing.assert_not_sent(|request| request.url().ends_with("/adjustments"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_status_is_read_from_the_transactions_state() {
        with_env(vars(""), || async {
            let driver = driver();
            for (state, expected) in [
                ("draft", PaymentStatus::Pending),
                ("ready_to_bill", PaymentStatus::Pending),
                ("billed", PaymentStatus::Paid),
                ("completed", PaymentStatus::Paid),
                ("paid", PaymentStatus::Paid),
                ("canceled", PaymentStatus::Cancelled),
                ("past_due", PaymentStatus::Failed),
                ("something_new", PaymentStatus::Unknown),
            ] {
                let _http =
                    client::fake().with("api.paddle.com/transactions/*", transaction(state));
                let read = Driver::status(&driver, "txn_01hvcc93znj3mpqt1tenkjb04y")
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
    async fn the_callback_names_the_transaction_paddle_appends_to_the_return_address() {
        with_env(vars(""), || async {
            let driver = driver();

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_query(
                        "_txn=txn_01hvcc93znj3mpqt1tenkjb04y&_pmt=pay_1"
                    ))
                    .unwrap(),
                "txn_01hvcc93znj3mpqt1tenkjb04y"
            );
            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("txn", "txn_2")]))
                    .unwrap(),
                "txn_2"
            );
            let error = driver.extract_transaction_id(&Callback::new()).unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);
        })
        .await;
    }

    #[tokio::test]
    async fn a_signed_webhook_is_read_and_an_unsigned_one_refused() {
        with_env(vars(""), || async {
            let driver = driver();
            let body = r#"{"event_id":"evt_1","event_type":"transaction.completed","data":{"id":"txn_01hvcc93znj3mpqt1tenkjb04y","status":"completed","totals":{"total":"12.50"}}}"#;
            let event = driver
                .verify_webhook(&webhook(body, Some(signed(body, now(), SECRET))))
                .await
                .unwrap();

            assert_eq!(event.event_id.as_deref(), Some("evt_1"));
            assert_eq!(event.event_type, "transaction.completed");
            assert_eq!(event.transaction_id.as_deref(), Some("txn_01hvcc93znj3mpqt1tenkjb04y"));
            assert_eq!(event.status, PaymentStatus::Paid);
            assert_eq!(event.payload["data"]["status"], "completed");
            // A second `h1` during a secret rotation is accepted too.
            let time = now();
            let rotating = format!(
                "ts={time};h1={};h1={}",
                hash(body, time, "whsec-old"),
                hash(body, time, SECRET)
            );

            assert!(
                driver
                    .verify_webhook(&webhook(body, Some(rotating)))
                    .await
                    .is_ok()
            );
            let refund = r#"{"event_type":"adjustment.created","data":{"id":"adj_1","transaction_id":"txn_1","action":"refund"}}"#;
            let event = driver
                .verify_webhook(&webhook(refund, Some(signed(refund, now(), SECRET))))
                .await
                .unwrap();

            assert_eq!(event.status, PaymentStatus::Refunded);
            assert_eq!(event.transaction_id.as_deref(), Some("txn_1"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_tampered_unsigned_or_replayed_webhook_is_refused() {
        with_env(vars(""), || async {
            let driver = driver();
            let body = r#"{"event_type":"transaction.completed","data":{"id":"txn_1","status":"completed"}}"#;
            let valid = signed(body, now(), SECRET);
            let tampered = webhook(
                r#"{"event_type":"transaction.completed","data":{"id":"txn_1","status":"paid"}}"#,
                Some(valid.clone()),
            );
            let stale = webhook(body, Some(signed(body, now() - 6, SECRET)));

            for (name, callback) in [
                ("tampered", tampered),
                ("wrong key", webhook(body, Some(signed(body, now(), "whsec-other")))),
                ("missing", webhook(body, None)),
                ("replayed", stale),
            ] {
                let error = driver.verify_webhook(&callback).await.unwrap_err();

                assert_eq!(error.kind(), ErrorKind::WebhookInvalid, "{name}: {error}");
                assert_eq!(error.stage(), Stage::Webhook);
                assert_eq!(error.gateway(), Some("paddle"));
            }
            let unsigned = Callback::from_json(&json!({ "event_type": "transaction.completed" }))
                .unwrap();
            let error = driver.verify_webhook(&unsigned).await.unwrap_err();

            assert_eq!(error.kind(), ErrorKind::WebhookInvalid);
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_setting_is_named() {
        for variable in ["MULTIPAY_PADDLE_API_KEY", "MULTIPAY_PADDLE_CALLBACK_URL"] {
            with_env(vars(variable), || async {
                let error = Paddle::new(config(), &settings()).unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{variable}");
                assert!(error.message().contains(variable), "{error}");
                assert_eq!(error.gateway(), Some("paddle"));
            })
            .await;
        }
        with_env(vars("MULTIPAY_PADDLE_WEBHOOK_SECRET"), || async {
            let driver = Paddle::new(config(), &settings()).unwrap();
            let error = driver
                .verify_webhook(&webhook("{}", None))
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Config);
            assert!(
                error.message().contains("MULTIPAY_PADDLE_WEBHOOK_SECRET"),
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
    async fn debug_never_shows_the_api_key_or_the_webhook_secret() {
        with_env(vars(""), || async {
            let printed = format!("{:?}", driver());

            assert!(
                !printed.contains("paddle_key-1") && !printed.contains(SECRET),
                "{printed}"
            );
        })
        .await;
    }
}
