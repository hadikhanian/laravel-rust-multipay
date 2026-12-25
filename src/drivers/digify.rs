//! The `digify` gateway driver: Digify's order API, which Digikala's checkout talks with.
//!
//! It ports what Shetabit Multipay's `Digify` driver does: an order is created at the gateway's
//! address with the API key, the buyer is sent to the `order_start_url` the answer names, and the
//! order is confirmed at `manager/{order_uuid}/verify` by the order the callback names. An order
//! is paid when the gateway says `is_paid` and reports it in status `9`. Amounts travel in
//! rials, converted from the invoice's currency.
//!
//! A payment's id is the gateway's `order_uuid`, which its callback repeats.

use std::fmt;
use std::time::{Duration, SystemTime};

use laravel::http::client;
use serde_json::{Value, json};

use crate::Settings;
use crate::config::DigifyConfig;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::money::Currency;
use crate::secret::Secret;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// Where an order is created, under the gateway's address.
const ORDER_PATH: &str = "/orders/api/v1/create-order/";

/// Where an order is confirmed, under the gateway's address and before the order's id.
const VERIFY_PATH: &str = "/orders/api/v1/manager/";

/// The gateway's status for an order that was paid.
const PAID: i64 = 9;

/// How long the gateway keeps an order waiting for the buyer, as the PHP driver asks.
const RESERVATION: Duration = Duration::from_secs(20 * 60);

/// The Digify payment gateway.
pub struct Digify {
    config: DigifyConfig,
    timeout: Duration,
}

impl Digify {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "digify";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails when the gateway's address, the API key or the callback address is missing, naming
    /// the variable that should hold it.
    pub fn new(config: DigifyConfig, settings: &Settings) -> Result<Self> {
        if config
            .base_url
            .as_deref()
            .is_none_or(|base| base.trim().is_empty())
        {
            return Err(Error::config(
                "`MULTIPAY_DIGIFY_BASE_URL` is unset, so the gateway can't be called",
            )
            .with_gateway(Self::NAME));
        }
        if config.api_key.as_ref().is_none_or(Secret::is_empty) {
            return Err(Error::config(
                "`MULTIPAY_DIGIFY_API_KEY` is unset, so the gateway can't be called",
            )
            .with_gateway(Self::NAME));
        }
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_DIGIFY_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The gateway's address, without the slash the paths are appended to.
    fn base(&self) -> &str {
        self.config
            .base_url
            .as_deref()
            .unwrap_or("")
            .trim()
            .trim_end_matches('/')
    }

    /// The API key every request is signed with.
    fn api_key(&self) -> &str {
        self.config.api_key.as_ref().map_or("", Secret::expose)
    }

    /// Send a JSON request and read the gateway's answer.
    async fn post(&self, stage: Stage, stakes: Stakes, path: &str, body: &Value) -> Result<Value> {
        let request = http::client()
            .post(format!("{}{path}", self.base()))
            .header("Accept", "application/json")
            .header("Authorization", format!("Api-Key {}", self.api_key()))
            .json(body)
            .timeout(self.timeout);

        send_json(stage, stakes, request).await
    }
}

impl Driver for Digify {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        order(callback).map(|order| order.to_owned())
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            // The gateway counts in rials, like the rest of the package.
            let total = invoice.check()?;
            let rials = total.to_rial()?.minor();
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_DIGIFY_CALLBACK_URL",
            )?;
            let discount = support::detail(invoice, &["discountAmount"])
                .and_then(support::integer)
                .unwrap_or(0);
            let discount = if total.currency() == Currency::Irt {
                discount
                    .checked_mul(10)
                    .ok_or_else(|| Error::validation(Stage::Purchase, "the discount doesn't fit"))?
            } else {
                discount
            };
            let reference = invoice
                .transaction_id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let answer = self
                .post(
                    Stage::Purchase,
                    Stakes::MovesNothing,
                    ORDER_PATH,
                    &json!({
                        "merchant_unique_id": reference,
                        "merchant_order_id": reference,
                        "main_amount": rials
                            .checked_add(discount)
                            .ok_or_else(|| Error::validation(Stage::Purchase, "the amount doesn't fit"))?,
                        "discount_amount": discount,
                        "loyalty_amount": 0,
                        "tax_amount": 0,
                        "final_amount": rials,
                        "callback_url": callback,
                        "reservation_expired_at": expires_at(),
                        "items": support::detail(invoice, &["items"]).cloned().unwrap_or(json!([])),
                    }),
                )
                .await?;
            let order = support::text_of(&answer, &["order_uuid"])
                .map(|order| order.trim().to_owned())
                .filter(|order| !order.is_empty())
                .ok_or_else(|| unreadable(Stage::Purchase, "names no `order_uuid`"))?;
            let start = support::text_of(&answer, &["order_start_url"])
                .map(|url| url.trim().to_owned())
                .filter(|url| !url.is_empty())
                .ok_or_else(|| unreadable(Stage::Purchase, "names no `order_start_url`"))?;

            Ok(PurchaseResult {
                transaction_id: order,
                action: PaymentAction::Redirect(start),
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let order = order(&request.callback)?;
            let stored = request.transaction_id.trim();
            if !stored.is_empty() && order != stored {
                return Err(Error::validation(
                    Stage::Callback,
                    "the callback names another payment than the one being confirmed",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(stored));
            }
            let transaction = if stored.is_empty() { order } else { stored };
            let transaction = transaction.to_owned();
            let belongs = |error: Error| error.with_transaction_id(&transaction);
            let callback_order_id = request
                .callback
                .get("merchant_order_id")
                .map(str::trim)
                .filter(|id| !id.is_empty());
            let expected_order_id = request
                .invoice
                .as_ref()
                .and_then(|invoice| invoice.transaction_id.as_deref())
                .map(str::trim)
                .filter(|id| !id.is_empty());
            if let (Some(expected), Some(got)) = (expected_order_id, callback_order_id)
                && expected != got
            {
                return Err(Error::validation(
                    Stage::Callback,
                    "the callback names another order than the one being confirmed",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(&transaction));
            }
            let answer = self
                .post(
                    Stage::Verify,
                    Stakes::MovesMoney,
                    &format!("{VERIFY_PATH}{order}/verify/"),
                    &json!({
                        "merchant_unique_id": callback_order_id
                            .map_or(Value::Null, |id| Value::String(id.to_owned())),
                    }),
                )
                .await
                .map_err(belongs)?;
            let status = support::integer_of(&answer, &["status"]);
            let paid = support::flag_of(&answer, &["is_paid"]) == Some(true);
            if !(status == Some(PAID) && paid) {
                let reason = support::text_of(&answer, &["status_display"])
                    .map(|text| text.trim().to_owned())
                    .filter(|text| !text.is_empty())
                    .unwrap_or_else(|| "پرداخت تایید نشد".to_owned());
                let mut refusal = Error::new(ErrorKind::Refused, Stage::Verify, reason)
                    .with_gateway(Self::NAME)
                    .with_transaction_id(&transaction);
                if let Some(status) = status {
                    refusal = refusal.with_provider_code(status.to_string());
                }

                return Err(refusal);
            }

            let mut receipt = Receipt::new(&transaction);
            receipt.reference_id = Some(
                support::text_of(&answer, &["reference_code"])
                    .map(|code| code.trim().to_owned())
                    .filter(|code| !code.is_empty())
                    .unwrap_or_else(|| order.to_owned()),
            );
            receipt.amount = support::paid(
                Self::NAME,
                request,
                support::integer_of(&answer, &["final_amount"]),
            )
            .map_err(belongs)?;
            if let Some(fields) = answer.as_object() {
                for (name, value) in fields {
                    receipt.details.insert(name.clone(), value.clone());
                }
            }

            Ok(receipt)
        })
    }
}

/// Send a JSON request and read the gateway's answer, keeping the gateway's own message from a
/// refused answer.
async fn send_json(stage: Stage, stakes: Stakes, request: client::PendingRequest) -> Result<Value> {
    let classified = if stakes == Stakes::MovesNothing {
        Stage::Validation
    } else {
        stage
    };
    let response = request.send().await.map_err(|error| {
        http::classify_transport(Digify::NAME, classified, error).with_stage(stage)
    })?;
    if response.successful() {
        return support::json_of(Digify::NAME, stage, stakes, &response);
    }

    let status = response.status().as_u16();
    let body: Option<Value> = serde_json::from_slice(response.bytes()).ok();
    let message = body
        .as_ref()
        .and_then(error_message)
        .or_else(|| {
            body.is_none()
                .then(|| String::from_utf8_lossy(response.bytes()).into_owned())
        })
        .unwrap_or_else(|| "خطا در ارتباط با سرویس دیجی‌فای".to_owned());

    Err(http::classify_http_status(
        Digify::NAME,
        classified,
        status,
        Some(&status.to_string()),
        &message,
    )
    .with_stage(stage))
}

/// The message the gateway gives for a refused answer: the first field error, `detail` or
/// `message`.
fn error_message(body: &Value) -> Option<String> {
    if let Some(text) = support::field(body, &["non_field_errors"])
        .and_then(Value::as_array)
        .and_then(|errors| errors.first())
        .and_then(support::text)
    {
        let text = text.trim().to_owned();
        if !text.is_empty() {
            return Some(text);
        }
    }

    support::text_of(body, &["detail", "message"])
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// The order the callback names: a plain id, so it can't carry the request elsewhere.
fn order(callback: &Callback) -> Result<&str> {
    callback
        .get("order_uuid")
        .map(str::trim)
        .filter(|order| {
            !order.is_empty()
                && order
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        })
        .ok_or_else(|| {
            Error::validation(
                Stage::Callback,
                "the callback names no `order_uuid`, or one that isn't an order id",
            )
            .with_gateway(Digify::NAME)
        })
}

/// When the gateway may stop waiting for the buyer, as a Unix timestamp.
fn expires_at() -> u64 {
    SystemTime::now()
        .checked_add(RESERVATION)
        .and_then(|at| at.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |at| at.as_secs())
}

/// The gateway's answer can't be read at this step.
fn unreadable(stage: Stage, what: &str) -> Error {
    Error::new(
        if stage.moves_money() {
            ErrorKind::Uncertain
        } else {
            ErrorKind::Transient
        },
        stage,
        format!("the gateway's answer {what}"),
    )
    .with_gateway(Digify::NAME)
}

impl fmt::Debug for Digify {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Digify")
            .field("base_url", &self.config.base_url)
            .field("callback_url", &self.config.callback_url)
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

    const BASE: &str = "https://api.digify.test/";
    const KEY: &str = "k3y-s3cr3t-digify";

    fn vars() -> Vec<(String, String)> {
        [
            ("MULTIPAY_DIGIFY_BASE_URL", BASE),
            ("MULTIPAY_DIGIFY_API_KEY", KEY),
            ("MULTIPAY_DIGIFY_CALLBACK_URL", "https://shop.test/callback"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
    }

    async fn driver() -> Digify {
        Digify::new(
            laravel::config().section::<DigifyConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(10_000, Currency::Irt))
            .transaction_id("order-1")
            .detail("discountAmount", 2_000)
    }

    fn verify_request() -> VerifyRequest {
        VerifyRequest::new(
            "ord-1",
            Callback::from_pairs([("order_uuid", "ord-1"), ("merchant_order_id", "order-1")]),
        )
        .with_invoice(invoice())
    }

    fn outage() -> Vec<client::FakeHandler> {
        [
            client::FakeHandler::from(client::response().status(500)),
            client::failed_connection(),
        ]
        .into()
    }

    #[tokio::test]
    async fn a_purchase_creates_an_order_in_rials_and_sends_the_buyer_to_its_page() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "https://api.digify.test/orders/api/v1/create-order/",
                client::response().json(
                    json!({ "order_uuid": "ord-1", "order_start_url": "https://pay.digify.test/s/ord-1" }),
                ),
            );
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "ord-1");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect("https://pay.digify.test/s/ord-1".to_owned())
            );
            http.assert_sent(|request| {
                let body = request.json::<Value>().unwrap();
                let expires = body["reservation_expired_at"].as_u64().unwrap_or(0);
                let now = SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap()
                    .as_secs();
                request.url() == "https://api.digify.test/orders/api/v1/create-order/"
                    && request.header("authorization") == Some("Api-Key k3y-s3cr3t-digify")
                    && request.header("accept") == Some("application/json")
                    && (now + 1_140..=now + 1_260).contains(&expires)
                    && body["reservation_expired_at"].is_u64()
                    && body == json!({
                        "merchant_unique_id": "order-1",
                        "merchant_order_id": "order-1",
                        "main_amount": 120_000,
                        "discount_amount": 20_000,
                        "loyalty_amount": 0,
                        "tax_amount": 0,
                        "final_amount": 100_000,
                        "callback_url": "https://shop.test/callback",
                        "reservation_expired_at": expires,
                        "items": [],
                    })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn an_invoice_in_rials_keeps_its_amounts() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "https://api.digify.test/orders/api/v1/create-order/",
                client::response().json(
                    json!({ "order_uuid": "ord-1", "order_start_url": "https://pay.digify.test/s/ord-1" }),
                ),
            );
            let invoice = Invoice::new()
                .amount(Money::from_minor(100_000, Currency::Irr))
                .transaction_id("order-1")
                .detail("discountAmount", 20_000);
            Driver::purchase(&driver().await, &invoice).await.unwrap();

            http.assert_sent(|request| {
                let body = request.json::<Value>().unwrap();
                body["main_amount"] == json!(120_000)
                    && body["discount_amount"] == json!(20_000)
                    && body["final_amount"] == json!(100_000)
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_verified_order_reports_its_reference() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "https://api.digify.test/orders/api/v1/manager/ord-1/verify/",
                client::response().json(json!({
                    "is_paid": true,
                    "status": 9,
                    "status_display": "پرداخت شده",
                    "reference_code": "RC-1",
                    "final_amount": 100_000
                })),
            );
            let receipt = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap();

            assert_eq!(receipt.transaction_id, "ord-1");
            assert_eq!(receipt.reference_id.as_deref(), Some("RC-1"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(100_000, Currency::Irr))
            );
            assert_eq!(receipt.get_detail("status"), Some(&json!(9)));
            assert_eq!(
                receipt.get_detail("status_display"),
                Some(&json!("پرداخت شده"))
            );
            assert_eq!(receipt.get_detail("final_amount"), Some(&json!(100_000)));
            http.assert_sent(|request| {
                request.url() == "https://api.digify.test/orders/api/v1/manager/ord-1/verify/"
                    && request.header("authorization") == Some("Api-Key k3y-s3cr3t-digify")
                    && request.json::<Value>().unwrap()
                        == json!({ "merchant_unique_id": "order-1" })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn an_unpaid_order_or_a_refused_request_is_refused_with_its_code() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                "https://api.digify.test/orders/api/v1/manager/*",
                client::response()
                    .json(json!({ "is_paid": false, "status": 5, "status_display": "pending" })),
            );
            let pending = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(pending.kind(), ErrorKind::Refused);
            assert_eq!(pending.provider_code(), Some("5"));
            assert!(pending.message().contains("pending"), "{pending}");
            assert_eq!(pending.transaction_id(), Some("ord-1"));

            let _http = client::fake().with(
                "https://api.digify.test/orders/api/v1/manager/*",
                client::response().json(json!({ "is_paid": true, "status": 9 })),
            );
            let paid = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap();
            assert_eq!(
                paid.reference_id.as_deref(),
                Some("ord-1"),
                "no reference code: the order names the receipt"
            );

            let _http = client::fake().with(
                "https://api.digify.test/orders/api/v1/create-order/",
                client::response()
                    .status(400)
                    .json(json!({ "non_field_errors": ["amount is required"] })),
            );
            let purchase = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(purchase.kind(), ErrorKind::Refused);
            assert_eq!(purchase.stage(), Stage::Purchase);
            assert_eq!(purchase.message(), "amount is required");
            assert_eq!(purchase.provider_code(), Some("400"));

            let _http = client::fake().with(
                "https://api.digify.test/orders/api/v1/manager/*",
                client::response()
                    .status(404)
                    .json(json!({ "detail": "the order was not found" })),
            );
            let verify = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(verify.kind(), ErrorKind::Refused);
            assert_eq!(verify.stage(), Stage::Verify);
            assert_eq!(verify.message(), "the order was not found");
            assert_eq!(verify.transaction_id(), Some("ord-1"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_verify_is_uncertain_and_a_lost_order_request_is_transient() {
        with_env(vars(), || async {
            for answer in outage() {
                let _http = client::fake().with("https://api.digify.test/*", answer);
                let driver = driver().await;
                let verify = Driver::verify(&driver, &verify_request())
                    .await
                    .unwrap_err();
                assert!(verify.is_uncertain(), "{verify}");
                assert_eq!(verify.transaction_id(), Some("ord-1"));

                let purchase = Driver::purchase(&driver, &invoice()).await.unwrap_err();
                assert_eq!(purchase.kind(), ErrorKind::Transient, "{purchase}");
            }

            let _http = client::fake().with(
                "https://api.digify.test/orders/api/v1/manager/*",
                client::response().json(json!({ "is_paid": true })),
            );
            let silent = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(silent.kind(), ErrorKind::Refused, "{silent}");
            assert_eq!(silent.stage(), Stage::Verify);
            assert_eq!(silent.message(), "پرداخت تایید نشد");
            assert_eq!(silent.transaction_id(), Some("ord-1"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_paid_amount_that_differs_from_the_invoice_is_refused() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                "https://api.digify.test/orders/api/v1/manager/*",
                client::response()
                    .json(json!({ "is_paid": true, "status": 9, "final_amount": 90_000 })),
            );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
            assert_eq!(error.transaction_id(), Some("ord-1"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_of_another_order_is_refused_before_verifying() {
        with_env(vars(), || async {
            let http = client::fake();
            let other_order = Driver::verify(
                &driver().await,
                &VerifyRequest::new("ord-1", Callback::from_pairs([("order_uuid", "ord-2")]))
                    .with_invoice(invoice()),
            )
            .await
            .unwrap_err();
            assert_eq!(other_order.kind(), ErrorKind::Validation, "{other_order}");
            assert_eq!(other_order.stage(), Stage::Callback);
            assert_eq!(other_order.transaction_id(), Some("ord-1"));

            let other_merchant_order = Driver::verify(
                &driver().await,
                &VerifyRequest::new(
                    "ord-1",
                    Callback::from_pairs([
                        ("order_uuid", "ord-1"),
                        ("merchant_order_id", "order-2"),
                    ]),
                )
                .with_invoice(invoice()),
            )
            .await
            .unwrap_err();
            assert_eq!(
                other_merchant_order.kind(),
                ErrorKind::Validation,
                "{other_merchant_order}"
            );
            assert_eq!(other_merchant_order.stage(), Stage::Callback);
            assert_eq!(
                http.sent().len(),
                0,
                "nothing is verified for another order"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_names_the_payment_by_its_order() {
        with_env(vars(), || async {
            let driver = driver().await;

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("order_uuid", "ord-1")]))
                    .unwrap(),
                "ord-1"
            );
            for unnamed in [
                Callback::new(),
                Callback::from_pairs([("order_uuid", "../1?x=1")]),
            ] {
                let error = driver.extract_transaction_id(&unnamed).unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Validation);
                assert_eq!(error.stage(), Stage::Callback);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_setting_is_named() {
        for missing in [
            "MULTIPAY_DIGIFY_BASE_URL",
            "MULTIPAY_DIGIFY_API_KEY",
            "MULTIPAY_DIGIFY_CALLBACK_URL",
        ] {
            let vars: Vec<(String, String)> = vars()
                .into_iter()
                .filter(|(name, _)| name != missing)
                .collect();
            with_env(vars, || async {
                let error = Digify::new(
                    laravel::config().section::<DigifyConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{missing}");
                assert!(error.message().contains(missing), "{error}");
                assert_eq!(error.gateway(), Some("digify"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn debug_never_shows_the_api_key() {
        with_env(vars(), || async {
            let shown = format!("{:?}", driver().await);
            assert!(shown.contains("Digify"));
            assert!(!shown.contains(KEY));
        })
        .await;
    }
}
