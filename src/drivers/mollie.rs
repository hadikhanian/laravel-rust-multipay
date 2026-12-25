//! The `mollie` gateway driver: Mollie's Payments API v2.
//!
//! A payment is created at the API, the browser is redirected to Mollie's hosted checkout, and
//! the payment is read back from the API when Mollie returns the buyer. The application's own
//! reference travels in the `Idempotency-Key` of the create request, so a purchase that's asked
//! again can't make two payments; the payment's Mollie `id` (`tr_…`) is the transaction id from
//! then on, and Mollie repeats it as `id` in the callback.

use std::fmt;
use std::time::Duration;

use laravel::http::client;
use serde_json::{Value, json};

use crate::Settings;
use crate::config::MollieConfig;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::money::{Currency, Money};
use crate::secret::Secret;
use crate::types::{
    Callback, CancelResult, Invoice, PaymentAction, PaymentStatus, PurchaseResult, Receipt,
    RefundRequest, RefundResult, StatusResult, VerifyRequest,
};

const CAPABILITIES: &[Capability] = &[
    Capability::Purchase,
    Capability::Verify,
    Capability::Refund,
    Capability::Cancel,
    Capability::Status,
];

/// The Payments API's address.
const API: &str = "https://api.mollie.com/v2";

/// The buyer left the payment unpaid and Mollie closed it.
const CANCELLED: &str = "the buyer left Mollie without paying, or the payment ran out of time";

/// Mollie's payment gateway.
pub struct Mollie {
    config: MollieConfig,
    timeout: Duration,
}

impl Mollie {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "mollie";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`] error naming the variable
    /// when the API key is unset or the callback address is missing or not an absolute `http://`
    /// or `https://` one.
    pub fn new(config: MollieConfig, settings: &Settings) -> Result<Self> {
        if config.api_key.as_ref().is_none_or(|key| key.is_empty()) {
            return Err(Error::config(
                "`MULTIPAY_MOLLIE_API_KEY` is unset, so the gateway can't authenticate",
            )
            .with_gateway(Self::NAME));
        }
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_MOLLIE_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// Send a request as the account and read the gateway's JSON answer.
    async fn json(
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

    /// Read a payment from the API.
    async fn payment(&self, stage: Stage, stakes: Stakes, id: &str) -> Result<Value> {
        self.json(
            stage,
            stakes,
            http::client()
                .get(format!("{API}/payments/{id}"))
                .accept_json(),
        )
        .await
    }

    /// The API key every request is sent under.
    fn key(&self) -> &str {
        self.config.api_key.as_ref().map_or("", Secret::expose)
    }
}

impl Driver for Mollie {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("id")
            .filter(|id| !id.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no payment `id`")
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
                "MULTIPAY_MOLLIE_CALLBACK_URL",
            )?;
            let reference = reference(invoice);
            let mut body = json!({
                "amount": {
                    "currency": total.currency().code(),
                    "value": total.to_decimal_string(),
                },
                "description": text(invoice, &["description"]).unwrap_or_else(|| reference.clone()),
                "redirectUrl": callback,
            });
            // The invoice may preset the checkout's language and the payment method shown.
            for (field, names) in [("locale", &["locale"][..]), ("method", &["method"])] {
                if let Some(value) = text(invoice, names) {
                    body[field] = Value::from(value);
                }
            }

            let answer = self
                .json(
                    Stage::Purchase,
                    Stakes::MovesNothing,
                    http::client()
                        .post(format!("{API}/payments"))
                        // The same reference asked again makes the same payment, never a second.
                        .header("Idempotency-Key", &reference)
                        .json(&body),
                )
                .await?;
            let id = support::text_of(&answer, &["id"])
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Transient,
                        Stage::Purchase,
                        "the gateway's answer names no payment `id`",
                    )
                    .with_gateway(Self::NAME)
                })?
                .into_owned();
            let checkout = support::field(&answer, &["_links"])
                .and_then(|links| support::field(links, &["checkout"]))
                .and_then(|checkout| support::text_of(checkout, &["href"]))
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
            let answer = self
                .payment(Stage::Verify, Stakes::MovesMoney, id)
                .await
                .map_err(at)?;
            let state = support::text_of(&answer, &["status"])
                .unwrap_or_default()
                .to_ascii_lowercase();

            if matches!(state.as_str(), "canceled" | "expired") {
                return Err(Error::new(
                    ErrorKind::UserCancelled,
                    Stage::Verify,
                    format!("Mollie says the payment is `{state}`: {CANCELLED}"),
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(id));
            }
            if state != "paid" {
                return Err(Error::new(
                    ErrorKind::Refused,
                    Stage::Verify,
                    format!("Mollie says the payment is `{state}`, not paid"),
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(id));
            }

            let mut receipt = Receipt::new(id);
            // The settlement reference is what the buyer's statement shows; before settlement
            // there's only the payment.
            receipt.reference_id = Some(
                support::text_of(&answer, &["settlementId"])
                    .filter(|settlement| !settlement.is_empty())
                    .map_or_else(|| id.clone(), |settlement| settlement.into_owned()),
            );
            receipt.amount = support::paid_in(
                Self::NAME,
                request,
                amount(&answer).and_then(|(digits, currency)| Money::parse(&digits, currency).ok()),
            )
            .map_err(at)?;

            Ok(receipt)
        })
    }

    fn refund<'a>(&'a self, request: &'a RefundRequest) -> BoxFuture<'a, Result<RefundResult>> {
        Box::pin(async move {
            let id = &request.transaction_id;
            let at = |error: Error| error.with_transaction_id(id);
            // A refund with no amount gives the whole payment back; a partial one names its part.
            let body = match &request.amount {
                Some(part) => json!({
                    "amount": {
                        "currency": part.currency().code(),
                        "value": part.to_decimal_string(),
                    }
                }),
                None => json!({}),
            };
            let answer = self
                .json(
                    Stage::Refund,
                    Stakes::MovesMoney,
                    http::client()
                        .post(format!("{API}/payments/{id}/refunds"))
                        .json(&body),
                )
                .await
                .map_err(at)?;
            let mut refunded = RefundResult::new(id);
            refunded.reference_id = support::text_of(&answer, &["id"])
                .filter(|refund| !refund.is_empty())
                .map(String::from);
            refunded.amount =
                amount(&answer).and_then(|(digits, currency)| Money::parse(&digits, currency).ok());

            Ok(refunded)
        })
    }

    fn cancel<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<CancelResult>> {
        Box::pin(async move {
            let answer = self
                .json(
                    Stage::Cancel,
                    Stakes::MovesNothing,
                    http::client()
                        .delete(format!("{API}/payments/{transaction_id}"))
                        .accept_json(),
                )
                .await
                .map_err(|error| error.with_transaction_id(transaction_id))?;

            Ok(CancelResult {
                transaction_id: transaction_id.to_owned(),
                cancelled: support::text_of(&answer, &["status"])
                    .is_some_and(|state| state.eq_ignore_ascii_case("canceled")),
            })
        })
    }

    fn status<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<StatusResult>> {
        Box::pin(async move {
            let answer = self
                .payment(Stage::Status, Stakes::MovesNothing, transaction_id)
                .await
                .map_err(|error| error.with_transaction_id(transaction_id))?;
            let state = support::text_of(&answer, &["status"]).map(|state| state.into_owned());

            Ok(StatusResult {
                transaction_id: transaction_id.to_owned(),
                status: payment_status(state.as_deref().unwrap_or_default()),
                provider_status: state,
                amount: amount(&answer)
                    .and_then(|(digits, currency)| Money::parse(&digits, currency).ok()),
            })
        })
    }
}

impl fmt::Debug for Mollie {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Mollie")
            .field("callback_url", &self.config.callback_url)
            .field("api_key", &self.config.api_key)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

/// The application's own reference for the payment.
fn reference(invoice: &Invoice) -> String {
    invoice
        .transaction_id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
}

/// The first text detail of an invoice under these names, trimmed and never empty.
fn text(invoice: &Invoice, names: &[&str]) -> Option<String> {
    support::detail(invoice, names)
        .and_then(support::text)
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// An amount Mollie sends as `"12.34"` next to its currency, as its digits and its currency.
fn amount(object: &Value) -> Option<(String, Currency)> {
    let amount = support::field(object, &["amount"])?;
    let digits = support::text_of(amount, &["value"])?
        .split_whitespace()
        .next()?
        .to_owned();

    Some((digits, support::currency_of(amount, &["currency"])?))
}

/// The payment's state as this crate names it.
fn payment_status(state: &str) -> PaymentStatus {
    match state {
        "paid" => PaymentStatus::Paid,
        "open" | "pending" | "authorized" => PaymentStatus::Pending,
        "canceled" | "expired" => PaymentStatus::Cancelled,
        "failed" => PaymentStatus::Failed,
        _ => PaymentStatus::Unknown,
    }
}

/// A payment page the browser opens, which has to be an `http://` or `https://` address.
fn page(address: &str) -> Result<String> {
    let page = address.trim();
    let open = url::Url::parse(page).is_ok_and(|url| matches!(url.scheme(), "http" | "https"));

    open.then(|| page.to_owned()).ok_or_else(|| {
        Error::validation(
            Stage::Purchase,
            "the gateway's checkout isn't an `http://` or `https://` address",
        )
        .with_gateway(Mollie::NAME)
    })
}

#[cfg(test)]
mod tests {
    use laravel::http::client;

    use super::*;
    use crate::drivers::testing::{settings, with_env};

    const VARS: &[(&str, &str)] = &[
        ("MULTIPAY_MOLLIE_API_KEY", "live_key-1"),
        ("MULTIPAY_MOLLIE_CALLBACK_URL", "https://shop.test/callback"),
    ];

    fn vars(without: &str) -> Vec<(String, String)> {
        VARS.iter()
            .filter(|(variable, _)| *variable != without)
            .map(|(variable, value)| ((*variable).to_owned(), (*value).to_owned()))
            .collect()
    }

    async fn driver() -> Mollie {
        Mollie::new(
            laravel::config().section::<MollieConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(1_250, Currency::Eur))
            .transaction_id("order-1")
            .detail("description", "A book")
            .detail("locale", "de_DE")
    }

    fn callback(id: &str) -> Callback {
        Callback::from_pairs([("id", id)])
    }

    fn payment(state: &str) -> client::FakeResponse {
        client::response().json(json!({
            "id": "tr_7UhNs1",
            "status": state,
            "amount": { "currency": "EUR", "value": "12.50" },
            "settlementId": "stl_9k2",
            "_links": { "checkout": { "href": "https://www.mollie.com/checkout/xyz" } },
        }))
    }

    #[tokio::test]
    async fn a_purchase_asks_mollie_for_a_payment_and_redirects_to_its_checkout() {
        with_env(vars(""), || async {
            let http = client::fake().with("api.mollie.com/v2/payments", payment("open"));
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "tr_7UhNs1");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect("https://www.mollie.com/checkout/xyz".to_owned())
            );
            http.assert_sent(|request| {
                request.method().as_str() == "POST"
                    && request.url() == "https://api.mollie.com/v2/payments"
                    && request.header("authorization") == Some("Bearer live_key-1")
                    && request.header("idempotency-key") == Some("order-1")
                    && request.json::<Value>().unwrap()
                        == json!({
                            "amount": { "currency": "EUR", "value": "12.50" },
                            "description": "A book",
                            "redirectUrl": "https://shop.test/callback",
                            "locale": "de_DE",
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_purchase_without_details_uses_the_reference_and_no_locale() {
        with_env(vars(""), || async {
            let http = client::fake().with("api.mollie.com/*", payment("open"));
            let described = Invoice::new().amount(Money::from_minor(2_000, Currency::Usd));

            let purchase = Driver::purchase(&driver().await, &described).await.unwrap();

            assert!(!purchase.transaction_id.is_empty());
            let body = http.sent()[0].json::<Value>().unwrap();
            let body = body.as_object().unwrap();
            let description = body["description"].as_str().unwrap();

            assert!(body.get("locale").is_none() && body.get("method").is_none());
            assert!(!description.is_empty(), "Mollie requires a description");
            assert_eq!(
                http.sent()[0].header("idempotency-key"),
                Some(description),
                "the description falls back to the reference"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_paid_payment_is_a_receipt_in_its_own_currency() {
        with_env(vars(""), || async {
            let http = client::fake().with("api.mollie.com/v2/payments/tr_7UhNs1", payment("paid"));
            let receipt = Driver::verify(
                &driver().await,
                &VerifyRequest::new("tr_7UhNs1", callback("tr_7UhNs1")).with_invoice(invoice()),
            )
            .await
            .unwrap();

            assert_eq!(receipt.transaction_id, "tr_7UhNs1");
            assert_eq!(receipt.reference_id.as_deref(), Some("stl_9k2"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(1_250, Currency::Eur))
            );
            http.assert_sent(|request| {
                request.url() == "https://api.mollie.com/v2/payments/tr_7UhNs1"
                    && request.method().as_str() == "GET"
                    && request.header("authorization") == Some("Bearer live_key-1")
            });
        })
        .await;
    }

    #[tokio::test]
    async fn an_unpaid_payment_is_a_refusal_and_an_abandoned_one_is_the_buyers() {
        with_env(vars(""), || async {
            let driver = driver().await;
            for (state, cancelled) in [
                ("canceled", true),
                ("expired", true),
                ("failed", false),
                ("open", false),
                ("pending", false),
                ("authorized", false),
            ] {
                let _http =
                    client::fake().with("api.mollie.com/v2/payments/tr_7UhNs1", payment(state));
                let error = Driver::verify(
                    &driver,
                    &VerifyRequest::new("tr_7UhNs1", callback("tr_7UhNs1")),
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
                assert_eq!(error.transaction_id(), Some("tr_7UhNs1"));
                assert!(error.message().contains(state), "{error}");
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
                let _http = client::fake().with("api.mollie.com/*", outage);
                let verify = Driver::verify(
                    &driver().await,
                    &VerifyRequest::new("tr_7UhNs1", callback("tr_7UhNs1")),
                )
                .await
                .unwrap_err();
                let refund = Driver::refund(&driver().await, &RefundRequest::new("tr_7UhNs1"))
                    .await
                    .unwrap_err();
                let purchase = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();

                for uncertain in [&verify, &refund] {
                    assert!(uncertain.is_uncertain(), "{uncertain}");
                    assert_eq!(uncertain.transaction_id(), Some("tr_7UhNs1"));
                }
                assert_eq!(purchase.kind(), ErrorKind::Transient, "{purchase}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_paid_amount_that_differs_from_the_invoice_is_refused() {
        with_env(vars(""), || async {
            for (value, currency) in [("10.00", "EUR"), ("12.50", "USD")] {
                let _http = client::fake().with(
                    "api.mollie.com/v2/payments/tr_7UhNs1",
                    client::response().json(json!({
                        "id": "tr_7UhNs1", "status": "paid",
                        "amount": { "currency": currency, "value": value },
                    })),
                );
                let error = Driver::verify(
                    &driver().await,
                    &VerifyRequest::new("tr_7UhNs1", callback("tr_7UhNs1")).with_invoice(invoice()),
                )
                .await
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::AmountMismatch, "{value}");
                assert_eq!(error.transaction_id(), Some("tr_7UhNs1"));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_refund_gives_back_the_whole_payment_or_part_of_it() {
        with_env(vars(""), || async {
            let http = client::fake()
                .with(
                    "api.mollie.com/v2/payments/tr_7UhNs1/refunds",
                    client::response().json(json!({
                        "id": "re_4g2",
                        "amount": { "currency": "EUR", "value": "12.50" },
                    })),
                )
                .with("api.mollie.com/v2/payments/tr_7UhNs1", payment("paid"));
            let driver = driver().await;

            let whole = Driver::refund(&driver, &RefundRequest::new("tr_7UhNs1"))
                .await
                .unwrap();
            let part = Driver::refund(
                &driver,
                &RefundRequest::new("tr_7UhNs1").with_amount(Money::from_minor(500, Currency::Eur)),
            )
            .await
            .unwrap();

            assert_eq!(whole.reference_id.as_deref(), Some("re_4g2"));
            assert_eq!(whole.amount, Some(Money::from_minor(1_250, Currency::Eur)));
            assert_eq!(part.reference_id.as_deref(), Some("re_4g2"));
            let bodies: Vec<Value> = http
                .sent()
                .iter()
                .filter(|request| request.url().ends_with("/refunds"))
                .map(|request| request.json::<Value>().unwrap())
                .collect();
            assert_eq!(
                bodies,
                [
                    json!({}),
                    json!({ "amount": { "currency": "EUR", "value": "5.00" } })
                ]
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_payment_is_cancelled_by_its_status_and_read_by_status() {
        with_env(vars(""), || async {
            let http =
                client::fake().with("api.mollie.com/v2/payments/tr_7UhNs1", payment("canceled"));
            let driver = driver().await;

            let cancelled = Driver::cancel(&driver, "tr_7UhNs1").await.unwrap();
            let read = Driver::status(&driver, "tr_7UhNs1").await.unwrap();

            assert!(cancelled.cancelled);
            http.assert_sent(|request| {
                request.method().as_str() == "DELETE"
                    && request.url() == "https://api.mollie.com/v2/payments/tr_7UhNs1"
            });
            assert_eq!(read.status, PaymentStatus::Cancelled);
            assert_eq!(read.provider_status.as_deref(), Some("canceled"));
            assert_eq!(read.amount, Some(Money::from_minor(1_250, Currency::Eur)));
        })
        .await;
    }

    #[tokio::test]
    async fn every_other_state_is_mapped() {
        with_env(vars(""), || async {
            let driver = driver().await;
            for (state, expected) in [
                ("paid", PaymentStatus::Paid),
                ("open", PaymentStatus::Pending),
                ("pending", PaymentStatus::Pending),
                ("expired", PaymentStatus::Cancelled),
                ("failed", PaymentStatus::Failed),
                ("something_new", PaymentStatus::Unknown),
            ] {
                let _http =
                    client::fake().with("api.mollie.com/v2/payments/tr_7UhNs1", payment(state));

                assert_eq!(
                    Driver::status(&driver, "tr_7UhNs1").await.unwrap().status,
                    expected,
                    "{state}"
                );
            }
            let _paid =
                client::fake().with("api.mollie.com/v2/payments/tr_7UhNs1", payment("paid"));

            assert!(
                !Driver::cancel(&driver, "tr_7UhNs1")
                    .await
                    .unwrap()
                    .cancelled
            );
        })
        .await;
    }

    #[tokio::test]
    async fn the_callback_names_the_payment_by_its_id() {
        with_env(vars(""), || async {
            let driver = driver().await;

            assert_eq!(
                driver
                    .extract_transaction_id(&callback("tr_7UhNs1"))
                    .unwrap(),
                "tr_7UhNs1"
            );
            let error = driver.extract_transaction_id(&Callback::new()).unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_setting_is_named() {
        for variable in ["MULTIPAY_MOLLIE_API_KEY", "MULTIPAY_MOLLIE_CALLBACK_URL"] {
            with_env(vars(variable), || async {
                let error = Mollie::new(
                    laravel::config().section::<MollieConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{variable}");
                assert!(error.message().contains(variable), "{error}");
                assert_eq!(error.gateway(), Some("mollie"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn a_rial_invoice_is_refused_before_any_request() {
        with_env(vars(""), || async {
            let nothing = client::fake();
            let rials = Invoice::new().amount(Money::from_minor(125_000, Currency::Irr));
            let tomans = Invoice::new().amount(Money::from_minor(12_500, Currency::Irt));

            for invoice in [rials, tomans] {
                let error = Driver::purchase(&driver().await, &invoice)
                    .await
                    .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Validation, "{error}");
                assert_eq!(error.stage(), Stage::Purchase);
            }
            nothing.assert_nothing_sent();
        })
        .await;
    }

    #[tokio::test]
    async fn debug_never_shows_the_api_key() {
        with_env(vars(""), || async {
            assert!(!format!("{:?}", driver().await).contains("live_key-1"));
        })
        .await;
    }
}
