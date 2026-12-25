//! The `tap` gateway driver: Tap Payments' Charges v2 API.
//!
//! A charge is created at `/v2/charges` and the browser goes to the charge's hosted page. Tap's
//! charge id (`chg_…`) is the transaction id from purchase to callback, where Tap repeats it as
//! `tap_id`. The charge is read back at verify and status, and a refund names the charge id.
//!
//! Webhooks carry their HMAC-SHA256 in the `hashstring` header, written in hexadecimal. This
//! driver computes Tap's canonical string: the literal field labels `x_id`, `x_amount`,
//! `x_currency`, `x_gateway_reference`, `x_payment_reference`, `x_status` and `x_created` joined
//! with the payload's values in that order, with the amount formatted to the currency's standard
//! decimal places. The charge's `transaction.created` is checked when it carries one, so an old
//! notification can't be replayed.

use std::fmt;
use std::time::{Duration, SystemTime};

use laravel::http::client;
use serde_json::{Value, json};

use crate::Settings;
use crate::config::TapConfig;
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
const API: &str = "https://api.tap.company/v2";

/// Tap Payments' gateway.
pub struct Tap {
    config: TapConfig,
    timeout: Duration,
}

impl Tap {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "tap";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`] error naming the variable
    /// when the secret key is unset, or when the callback address is missing or not an absolute
    /// `http://` or `https://` one.
    pub fn new(config: TapConfig, settings: &Settings) -> Result<Self> {
        if config.secret_key.as_ref().is_none_or(Secret::is_empty) {
            return Err(Error::config(
                "`MULTIPAY_TAP_SECRET_KEY` is unset, so the gateway can't authenticate",
            )
            .with_gateway(Self::NAME));
        }
        crate::config::checked_address(config.callback_url.as_deref(), "MULTIPAY_TAP_CALLBACK_URL")
            .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The secret key every request carries as a bearer token.
    fn key(&self) -> &str {
        self.config.secret_key.as_ref().map_or("", Secret::expose)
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
            .accept_json()
            .timeout(self.timeout);

        support::exact_request(Self::NAME, stage, stakes, request).await
    }

    /// Read a charge.
    async fn charge(&self, stage: Stage, stakes: Stakes, id: &str) -> Result<Value> {
        self.call(
            stage,
            stakes,
            http::client().get(format!("{API}/charges/{id}")),
        )
        .await
    }
}

impl fmt::Debug for Tap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tap")
            .field("callback_url", &self.config.callback_url)
            .field("secret_key", &self.config.secret_key)
            .field("webhook_secret", &self.config.webhook_secret)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl Driver for Tap {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("tap_id")
            .or_else(|| callback.get("id"))
            .or_else(|| callback.get("charge_id"))
            .filter(|id| !id.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `tap_id`")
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
                "MULTIPAY_TAP_CALLBACK_URL",
            )?;
            let reference = support::reference(invoice);
            let mut customer = json!({
                "first_name": support::detail_text(invoice, &["name", "first_name"])
                    .unwrap_or_else(|| String::from("Customer")),
            });
            if let Some(email) = support::detail_text(invoice, &["email"]) {
                customer["email"] = Value::from(email);
            }
            if let Some(phone) = support::mobile(invoice) {
                customer["phone"] = json!({
                    "country_code": "98",
                    "number": phone.trim_start_matches("+98"),
                });
            }
            let body = json!({
                "amount": support::json_number(total),
                "currency": total.currency().code(),
                "customer": customer,
                "source": {
                    "id": support::detail_text(invoice, &["source_id"]).unwrap_or_else(|| "src_all".to_owned()),
                },
                "redirect": { "url": callback },
                "reference": { "transaction": reference, "order": reference },
                "description": support::detail_text(invoice, &["description", "name"])
                    .unwrap_or_else(|| reference.clone()),
            });
            let answer = self
                .call(
                    Stage::Purchase,
                    Stakes::MovesNothing,
                    http::client().post(format!("{API}/charges")).json(&body),
                )
                .await?;
            let id = support::text_of(&answer, &["id"])
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Transient,
                        Stage::Purchase,
                        "the gateway's answer names no charge `id`",
                    )
                    .with_gateway(Self::NAME)
                })?
                .into_owned();
            let url = support::field(&answer, &["transaction"])
                .and_then(|transaction| support::text_of(transaction, &["url"]))
                .filter(|url| !url.is_empty())
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Transient,
                        Stage::Purchase,
                        "the gateway's answer names no charge `url`",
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
                .charge(Stage::Verify, Stakes::MovesMoney, id)
                .await
                .map_err(at)?;
            let state = support::text_of(&answer, &["status"])
                .unwrap_or_default()
                .to_ascii_uppercase();

            if state == "ABANDONED" {
                return Err(at(Error::new(
                    ErrorKind::UserCancelled,
                    Stage::Verify,
                    "Tap says the buyer abandoned the charge",
                )
                .with_gateway(Self::NAME)));
            }
            if state != "CAPTURED" {
                return Err(at(Error::new(
                    ErrorKind::Refused,
                    Stage::Verify,
                    format!("Tap says the charge is `{state}`, not captured"),
                )
                .with_gateway(Self::NAME)));
            }

            let paid = amount(&answer);
            if paid.is_none() && request.expected_amount()?.is_some() {
                return Err(at(Error::new(
                    ErrorKind::AmountMismatch,
                    Stage::Verify,
                    "the gateway's answer names no captured amount and currency to check the invoice against",
                )
                .with_gateway(Self::NAME)));
            }
            let mut receipt = Receipt::new(id);
            receipt.reference_id = support::field(&answer, &["receipt"])
                .and_then(|receipt| support::text_of(receipt, &["id"]))
                .filter(|reference| !reference.is_empty())
                .map(String::from);
            receipt.amount = support::paid_in(Self::NAME, request, paid).map_err(at)?;
            receipt.paid_at = support::field(&answer, &["transaction"])
                .and_then(|transaction| support::text_of(transaction, &["created"]))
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
                        .charge(Stage::Refund, Stakes::MovesNothing, id)
                        .await
                        .map_err(at)?;
                    amount(&answer).ok_or_else(|| {
                        at(Error::validation(
                            Stage::Refund,
                            "Tap says no amount and currency to refund, and the request names none",
                        )
                        .with_gateway(Self::NAME))
                    })?
                }
            };
            let body = json!({
                "charge_id": id,
                "amount": support::json_number(part),
                "currency": part.currency().code(),
                "reason": "requested_by_customer",
                "reference": { "transaction": id, "order": id },
            });
            let answer = self
                .call(
                    Stage::Refund,
                    Stakes::MovesMoney,
                    http::client().post(format!("{API}/refunds")).json(&body),
                )
                .await
                .map_err(at)?;
            let state = support::text_of(&answer, &["status"])
                .unwrap_or_default()
                .to_ascii_uppercase();
            if matches!(state.as_str(), "FAILED" | "DECLINED" | "CANCELLED") {
                return Err(at(Error::new(
                    ErrorKind::Refused,
                    Stage::Refund,
                    format!("Tap says the refund is `{state}`"),
                )
                .with_gateway(Self::NAME)));
            }
            let mut refunded = RefundResult::new(id);
            refunded.reference_id = support::text_of(&answer, &["id"])
                .filter(|reference| !reference.is_empty())
                .map(String::from);
            refunded.amount = amount(&answer).or(Some(part));

            Ok(refunded)
        })
    }

    fn status<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<StatusResult>> {
        Box::pin(async move {
            let answer = self
                .charge(Stage::Status, Stakes::MovesNothing, transaction_id)
                .await
                .map_err(|error| error.with_transaction_id(transaction_id))?;
            let state = support::text_of(&answer, &["status"]).map(|state| state.into_owned());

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
            let Some(secret) = self
                .config
                .webhook_secret
                .as_ref()
                .filter(|secret| !secret.is_empty())
                .or_else(|| {
                    self.config
                        .secret_key
                        .as_ref()
                        .filter(|secret| !secret.is_empty())
                })
            else {
                return Err(Error::config(
                    "`MULTIPAY_TAP_WEBHOOK_SECRET` and `MULTIPAY_TAP_SECRET_KEY` are unset, so a webhook can't be checked",
                )
                .with_gateway(Self::NAME));
            };
            let body = callback.raw_body();
            if body.is_empty() {
                return Err(invalid("the webhook carries no body"));
            }
            let Some(signature) = callback
                .header("hashstring")
                .filter(|signature| !signature.trim().is_empty())
            else {
                return Err(invalid("the webhook carries no `hashstring` header"));
            };
            let payload: Value =
                serde_json::from_slice(body).map_err(|_| invalid("the body isn't JSON"))?;
            let Some(signed) = signature_base(&payload) else {
                return Err(invalid(
                    "the webhook carries no fields to check its `hashstring` against",
                ));
            };
            let digest = crate::crypto::hmac_sha256(secret.expose().as_bytes(), signed.as_bytes())
                .map_err(|_| invalid("the webhook secret can't sign"))?;
            if !support::hex_matches(&digest, signature) {
                return Err(invalid(
                    "the webhook's `hashstring` doesn't match its fields",
                ));
            }
            let created = support::field(&payload, &["transaction"])
                .and_then(|transaction| support::text_of(transaction, &["created"]))
                .or_else(|| support::text_of(&payload, &["created"]));
            if let Some(time) = created
                && !support::recent(&time, SystemTime::now())
            {
                return Err(invalid("the webhook is too old or too far ahead"));
            }
            let state = support::text_of(&payload, &["status"])
                .unwrap_or_default()
                .into_owned();
            let event_id = support::trimmed_of(&payload, &["event_id"]).or_else(|| {
                let id = support::trimmed_of(&payload, &["id"])?;
                let status = support::trimmed(&state)?;
                Some(format!("{id}:{status}"))
            });

            Ok(WebhookEvent {
                event_id,
                transaction_id: support::text_of(&payload, &["charge_id", "id"])
                    .filter(|id| !id.is_empty())
                    .map(String::from),
                status: payment_status(&state),
                event_type: state,
                payload,
            })
        })
    }
}

/// What a charge's `amount` and `currency` say was paid.
fn amount(answer: &Value) -> Option<Money> {
    let currency = support::currency_of(answer, &["currency"])?;

    support::decimal_of(answer, &["amount"], currency)
}

/// The string Tap signs a webhook's fields in: each value preceded by its literal `x_` label and
/// joined with nothing, with the amount rounded to the currency's standard decimal places.
fn signature_base(payload: &Value) -> Option<String> {
    let id = support::text_of(payload, &["id"])?;
    let currency = support::currency_of(payload, &["currency"])?;
    let amount = support::decimal_of(payload, &["amount"], currency)?.to_decimal_string();
    let status = support::text_of(payload, &["status"])?;
    let created = support::field(payload, &["transaction"])
        .and_then(|transaction| support::text_of(transaction, &["created"]))
        .or_else(|| support::text_of(payload, &["created"]))?;
    let invoice = support::text_of(payload, &["object"])
        .is_some_and(|object| object.eq_ignore_ascii_case("invoice"))
        || (support::field(payload, &["transaction"]).is_none()
            && support::field(payload, &["updated"]).is_some());

    if invoice {
        let updated = support::text_of(payload, &["updated"])?;
        return Some(format!(
            "x_id{id}x_amount{amount}x_currency{currency}x_updated{updated}x_status{status}x_created{created}"
        ));
    }

    let reference = support::field(payload, &["reference"]);
    let gateway = reference
        .and_then(|reference| support::text_of(reference, &["gateway"]))
        .unwrap_or_default();
    let payment = reference
        .and_then(|reference| support::text_of(reference, &["payment"]))
        .unwrap_or_default();

    Some(format!(
        "x_id{id}x_amount{amount}x_currency{currency}x_gateway_reference{gateway}x_payment_reference{payment}x_status{status}x_created{created}"
    ))
}

/// Tap's charge status as this crate names it.
fn payment_status(state: &str) -> PaymentStatus {
    match state.to_ascii_uppercase().as_str() {
        "CAPTURED" => PaymentStatus::Paid,
        "AUTHORIZED" | "INITIATED" | "IN_PROGRESS" | "PENDING" => PaymentStatus::Pending,
        "ABANDONED" | "CANCELLED" | "VOID" => PaymentStatus::Cancelled,
        "DECLINED" | "FAILED" | "RESTRICTED" | "TIMEDOUT" => PaymentStatus::Failed,
        "REFUNDED" | "REFUNDED_PARTIALLY" | "PARTIALLY_REFUNDED" => PaymentStatus::Refunded,
        _ => PaymentStatus::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use laravel::http::client;

    use super::*;
    use crate::drivers::testing::{settings, with_env};
    use crate::money::Currency;

    const VARS: &[(&str, &str)] = &[
        ("MULTIPAY_TAP_SECRET_KEY", "sk_tap-1"),
        ("MULTIPAY_TAP_CALLBACK_URL", "https://shop.test/callback"),
        ("MULTIPAY_TAP_WEBHOOK_SECRET", "whsec-1"),
    ];

    fn vars(without: &str) -> Vec<(String, String)> {
        VARS.iter()
            .filter(|(variable, _)| *variable != without)
            .map(|(variable, value)| ((*variable).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn driver() -> Tap {
        Tap::new(
            laravel::config().section::<TapConfig>().clone(),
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

    fn charge(state: &str) -> Value {
        json!({
            "id": "chg_1",
            "status": state,
            "amount": 12.5,
            "currency": "USD",
            "reference": {
                "gateway": "gw_1",
                "payment": "pay_1",
                "transaction": "order-1",
                "order": "order-1",
            },
            "transaction": { "created": "2024-01-02T03:04:05Z" },
            "receipt": { "id": "rcpt_1" },
        })
    }

    fn webhook(body: &Value, signature: Option<String>) -> Callback {
        let raw = serde_json::to_vec(body).unwrap();
        let callback = Callback::from_json(body).unwrap().with_raw_body(raw);
        match signature {
            Some(signature) => callback.with_headers([("hashstring".to_owned(), signature)]),
            None => callback,
        }
    }

    fn signed(body: &Value, key: &str) -> String {
        let signed = signature_base(body).unwrap();
        hex::encode(crate::crypto::hmac_sha256(key.as_bytes(), signed.as_bytes()).unwrap())
    }

    #[tokio::test]
    async fn a_purchase_creates_a_charge_and_redirects_to_its_page() {
        with_env(vars(""), || async {
            let http = client::fake().with(
                "api.tap.company/v2/charges",
                client::response().json(json!({
                    "id": "chg_1",
                    "status": "INITIATED",
                    "transaction": { "url": "https://checkout.tap.company/chg_1" },
                })),
            );
            let purchase = Driver::purchase(&driver(), &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "chg_1");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect("https://checkout.tap.company/chg_1".to_owned())
            );
            http.assert_sent(|request| {
                request.method().as_str() == "POST"
                    && request.url() == "https://api.tap.company/v2/charges"
                    && request.header("authorization") == Some("Bearer sk_tap-1")
                    && request.json::<Value>().unwrap()
                        == json!({
                            "amount": 12.5,
                            "currency": "USD",
                            "customer": { "first_name": "Customer", "email": "buyer@shop.test" },
                            "source": { "id": "src_all" },
                            "redirect": { "url": "https://shop.test/callback" },
                            "reference": { "transaction": "order-1", "order": "order-1" },
                            "description": "A book",
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_captured_charge_is_a_receipt_and_its_amount_and_currency_are_checked() {
        with_env(vars(""), || async {
            let http = client::fake().with(
                "api.tap.company/v2/charges/chg_1",
                client::response().json(charge("CAPTURED")),
            );
            let receipt = Driver::verify(
                &driver(),
                &VerifyRequest::new("chg_1", Callback::new()).with_invoice(invoice()),
            )
            .await
            .unwrap();

            assert_eq!(receipt.transaction_id, "chg_1");
            assert_eq!(receipt.reference_id.as_deref(), Some("rcpt_1"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(1_250, Currency::Usd))
            );
            assert_eq!(receipt.paid_at.as_deref(), Some("2024-01-02T03:04:05Z"));
            http.assert_sent(|request| {
                request.method().as_str() == "GET"
                    && request.url() == "https://api.tap.company/v2/charges/chg_1"
                    && request.header("authorization") == Some("Bearer sk_tap-1")
            });
        })
        .await;
    }

    #[tokio::test]
    async fn an_uncaptured_charge_is_refused_and_an_abandoned_one_is_the_buyers() {
        with_env(vars(""), || async {
            for (state, cancelled) in [
                ("INITIATED", false),
                ("AUTHORIZED", false),
                ("DECLINED", false),
                ("FAILED", false),
                ("ABANDONED", true),
            ] {
                let _http = client::fake().with(
                    "api.tap.company/v2/charges/chg_1",
                    client::response().json(charge(state)),
                );
                let error =
                    Driver::verify(&driver(), &VerifyRequest::new("chg_1", Callback::new()))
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
                assert_eq!(error.transaction_id(), Some("chg_1"));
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
                let _http = client::fake().with("api.tap.company/**", outage);
                let verify =
                    Driver::verify(&driver(), &VerifyRequest::new("chg_1", Callback::new()))
                        .await
                        .unwrap_err();
                let refund = Driver::refund(
                    &driver(),
                    &RefundRequest::new("chg_1").with_amount(Money::from_minor(500, Currency::Usd)),
                )
                .await
                .unwrap_err();
                let purchase = Driver::purchase(&driver(), &invoice()).await.unwrap_err();

                for uncertain in [&verify, &refund] {
                    assert!(uncertain.is_uncertain(), "{uncertain}");
                    assert_eq!(uncertain.transaction_id(), Some("chg_1"));
                }
                assert_eq!(purchase.kind(), ErrorKind::Transient);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_captured_amount_that_differs_from_the_invoice_is_refused() {
        with_env(vars(""), || async {
            for (amount, currency) in [
                (json!(10.0), json!("USD")),
                (json!(12.5), json!("EUR")),
                (Value::Null, json!("USD")),
            ] {
                let mut answer = charge("CAPTURED");
                answer["amount"] = amount;
                answer["currency"] = currency;
                let _http = client::fake().with(
                    "api.tap.company/v2/charges/chg_1",
                    client::response().json(answer),
                );
                let error = Driver::verify(
                    &driver(),
                    &VerifyRequest::new("chg_1", Callback::new()).with_invoice(invoice()),
                )
                .await
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::AmountMismatch, "{error}");
                assert_eq!(error.transaction_id(), Some("chg_1"));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_refund_gives_back_the_whole_charge_or_part_of_it() {
        with_env(vars(""), || async {
            let http = client::fake()
                .with(
                    "api.tap.company/v2/charges/chg_1",
                    client::response().json(charge("CAPTURED")),
                )
                .with(
                    "api.tap.company/v2/refunds",
                    client::response().json(json!({
                        "id": "ref_1",
                        "status": "PENDING",
                        "amount": 12.5,
                        "currency": "USD",
                    })),
                );
            let driver = driver();

            let whole = Driver::refund(&driver, &RefundRequest::new("chg_1"))
                .await
                .unwrap();
            let part = Driver::refund(
                &driver,
                &RefundRequest::new("chg_1").with_amount(Money::from_minor(500, Currency::Usd)),
            )
            .await
            .unwrap();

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
            assert_eq!(bodies[0]["charge_id"], "chg_1");
            assert_eq!(bodies[0]["amount"], 12.5);
            assert_eq!(bodies[0]["currency"], "USD");
            assert_eq!(bodies[1]["amount"], 5.0);
        })
        .await;
    }

    #[tokio::test]
    async fn a_charges_state_is_read_by_status_and_mapped() {
        with_env(vars(""), || async {
            for (state, expected) in [
                ("CAPTURED", PaymentStatus::Paid),
                ("AUTHORIZED", PaymentStatus::Pending),
                ("INITIATED", PaymentStatus::Pending),
                ("ABANDONED", PaymentStatus::Cancelled),
                ("VOID", PaymentStatus::Cancelled),
                ("DECLINED", PaymentStatus::Failed),
                ("TIMEDOUT", PaymentStatus::Failed),
                ("something_new", PaymentStatus::Unknown),
            ] {
                let _http = client::fake().with(
                    "api.tap.company/v2/charges/chg_1",
                    client::response().json(charge(state)),
                );
                let read = Driver::status(&driver(), "chg_1").await.unwrap();

                assert_eq!(read.status, expected, "{state}");
                assert_eq!(read.provider_status.as_deref(), Some(state));
                assert_eq!(read.amount, Some(Money::from_minor(1_250, Currency::Usd)));
            }
        })
        .await;
    }

    #[test]
    fn the_hashstring_is_tap_canonical_string_with_standard_amount_decimals() {
        let payload = json!({
            "id": "chg_1",
            "amount": 1.0,
            "currency": "SAR",
            "status": "CAPTURED",
            "transaction": { "created": "1698392202943" },
            "reference": { "gateway": "gw", "payment": "pay" },
        });
        assert_eq!(
            signature_base(&payload).unwrap(),
            "x_idchg_1x_amount1.00x_currencySARx_gateway_referencegwx_payment_referencepayx_statusCAPTUREDx_created1698392202943"
        );

        let dinar = json!({
            "id": "chg_2",
            "amount": 1.5,
            "currency": "OMR",
            "status": "CAPTURED",
            "transaction": { "created": "1698392202943" },
            "reference": { "gateway": "gw", "payment": "pay" },
        });
        assert_eq!(
            signature_base(&dinar).unwrap(),
            "x_idchg_2x_amount1.500x_currencyOMRx_gateway_referencegwx_payment_referencepayx_statusCAPTUREDx_created1698392202943"
        );
    }

    #[tokio::test]
    async fn a_signed_webhook_is_read_and_any_other_is_refused() {
        with_env(vars(""), || async {
            let driver = driver();
            let mut body = charge("CAPTURED");
            body["transaction"]["created"] = json!(now_text());
            let event = driver
                .verify_webhook(&webhook(&body, Some(signed(&body, "whsec-1"))))
                .await
                .unwrap();

            assert_eq!(event.event_id.as_deref(), Some("chg_1:CAPTURED"));
            assert_eq!(event.event_type, "CAPTURED");
            assert_eq!(event.transaction_id.as_deref(), Some("chg_1"));
            assert_eq!(event.status, PaymentStatus::Paid);

            let mut tampered = body.clone();
            tampered["amount"] = json!(1);
            let mut expired = body.clone();
            expired["transaction"]["created"] = json!("2020-01-01T00:00:00Z");
            let expired = webhook(&expired, Some(signed(&expired, "whsec-1")));
            for (name, callback) in [
                (
                    "tampered body",
                    webhook(&tampered, Some(signed(&body, "whsec-1"))),
                ),
                ("wrong key", webhook(&body, Some(signed(&body, "other")))),
                ("missing signature", webhook(&body, None)),
                ("malformed signature", webhook(&body, Some("zz".to_owned()))),
                ("expired", expired),
            ] {
                let error = driver.verify_webhook(&callback).await.unwrap_err();

                assert_eq!(error.kind(), ErrorKind::WebhookInvalid, "{name}: {error}");
                assert_eq!(error.stage(), Stage::Webhook);
                assert_eq!(error.gateway(), Some("tap"));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn the_callback_names_the_charge() {
        with_env(vars(""), || async {
            let driver = driver();

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("tap_id", "chg_1")]))
                    .unwrap(),
                "chg_1"
            );
            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("id", "chg_2")]))
                    .unwrap(),
                "chg_2"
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
        for variable in ["MULTIPAY_TAP_SECRET_KEY", "MULTIPAY_TAP_CALLBACK_URL"] {
            with_env(vars(variable), || async {
                let error = Tap::new(
                    laravel::config().section::<TapConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{variable}");
                assert!(error.message().contains(variable), "{error}");
                assert_eq!(error.gateway(), Some("tap"));
            })
            .await;
        }
        // Tap's hashstring uses the secret API key, so `MULTIPAY_TAP_WEBHOOK_SECRET` is an
        // optional separate key; without it the driver falls back to `MULTIPAY_TAP_SECRET_KEY`.
        with_env(vars("MULTIPAY_TAP_WEBHOOK_SECRET"), || async {
            let driver = driver();
            let mut body = charge("CAPTURED");
            body["transaction"]["created"] = json!(now_text());
            let event = driver
                .verify_webhook(&webhook(&body, Some(signed(&body, "sk_tap-1"))))
                .await
                .unwrap();

            assert_eq!(event.status, PaymentStatus::Paid);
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
                !printed.contains("sk_tap-1") && !printed.contains("whsec-1"),
                "{printed}"
            );
        })
        .await;
    }
}
