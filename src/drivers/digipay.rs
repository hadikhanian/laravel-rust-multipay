//! The `digipay` gateway driver: Digipay's universal payment gateway (UPG).
//!
//! It ports what Shetabit Multipay's `Digipay` driver and the Ecommerce module's
//! `DigiPayHttpHelper` do: an OAuth2 password grant, a ticket per purchase, a server-side verify by
//! tracking code, and reverse, delivery, refund and status calls. Amounts travel in rials.
//!
//! A payment's id is the `providerId` the purchase sends and the callback repeats. The gateway's
//! `trackingCode`, which only the callback carries, is reported as the receipt's reference and is
//! the id a reversal, a refund's `reference_id` or a delivery is keyed by.

use std::fmt;
use std::time::Duration;

use serde_json::{Value, json};

use crate::Settings;
use crate::config::DigipayConfig;
use crate::drivers::support::{self, Stakes, TokenCache};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::money::{Currency, Money};
use crate::secret::Secret;
use crate::types::{
    Callback, DeliverRequest, Invoice, PaymentAction, PaymentStatus, PurchaseResult, Receipt,
    RefundRequest, RefundResult, ReverseResult, StatusResult, VerifyRequest,
};

const CAPABILITIES: &[Capability] = &[
    Capability::Purchase,
    Capability::Verify,
    Capability::Reverse,
    Capability::Deliver,
    Capability::Refund,
    Capability::Status,
];

/// The gateway's API host, as the PHP config's `apiPaymentUrl` default names it.
const API: &str = "https://api.mydigipay.com";

/// The API contract version the gateway asks for in `Digipay-Version`, which its docs dictate.
const VERSION: &str = "2022-02-02";

/// The ticket type a request goes under when nothing else names one: the wallet.
const WALLET_TICKET: u64 = 11;

/// The credit ticket types a delivery may be reported for: credit and buy-now-pay-later.
const DELIVERABLE_TICKETS: [u64; 2] = [5, 13];

/// The gateway's universal payment gateway.
pub struct Digipay {
    config: DigipayConfig,
    timeout: Duration,
    tokens: TokenCache,
}

impl Digipay {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "digipay";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails when a credential or the callback address is missing, naming the variable that
    /// should hold it.
    pub fn new(config: DigipayConfig, settings: &Settings) -> Result<Self> {
        required(config.username.as_deref(), "MULTIPAY_DIGIPAY_USERNAME")?;
        secret(config.password.as_ref(), "MULTIPAY_DIGIPAY_PASSWORD")?;
        required(config.client_id.as_deref(), "MULTIPAY_DIGIPAY_CLIENT_ID")?;
        secret(
            config.client_secret.as_ref(),
            "MULTIPAY_DIGIPAY_CLIENT_SECRET",
        )?;
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_DIGIPAY_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
            tokens: TokenCache::new(),
        })
    }

    /// The gateway's access token, kept until it runs out.
    async fn token(&self, stage: Stage) -> Result<String> {
        self.tokens
            .token(async {
                let request = http::client()
                    .post(format!("{API}/digipay/api/oauth/token"))
                    .basic_auth(
                        self.config.client_id.as_deref().unwrap_or_default(),
                        self.config
                            .client_secret
                            .as_ref()
                            .map_or("", |secret| secret.expose()),
                    )
                    .form([
                        ("grant_type", "password"),
                        (
                            "username",
                            self.config.username.as_deref().unwrap_or_default(),
                        ),
                        (
                            "password",
                            self.config
                                .password
                                .as_ref()
                                .map_or("", |secret| secret.expose()),
                        ),
                    ])
                    .timeout(self.timeout);
                let body =
                    support::json_request(Self::NAME, stage, Stakes::MovesNothing, request).await?;
                let token = support::text_of(&body, &["access_token"])
                    .filter(|token| !token.is_empty())
                    .ok_or_else(|| {
                        Error::new(
                            ErrorKind::AuthFailed,
                            stage,
                            "the gateway's sign-in answer names no access token",
                        )
                        .with_gateway(Self::NAME)
                    })?;

                // ponytail: the gateway doesn't always state a lifetime; half an hour is
                // assumed, and a `401` drops the token sooner.
                let lifetime = support::integer_of(&body, &["expires_in", "expiresIn"])
                    .filter(|seconds| *seconds > 0)
                    .map(|seconds| Duration::from_secs(seconds.unsigned_abs()))
                    .unwrap_or(Duration::from_secs(1_800));

                Ok((token.into_owned(), lifetime))
            })
            .await
    }

    /// Send a signed request and read its answer, refusing a business error the gateway reports
    /// on an otherwise successful answer. A `401` drops the kept token.
    async fn answer(
        &self,
        stage: Stage,
        stakes: Stakes,
        path: &str,
        body: Value,
        ticket_type: Option<u64>,
        transaction: Option<&str>,
    ) -> Result<Value> {
        let token = self.token(stage).await?;
        let mut request = http::client()
            .post(format!("{API}{path}"))
            .header("Accept", "application/json")
            .header("Authorization", format!("Bearer {token}"))
            .header("Digipay-Version", VERSION)
            .json(&body)
            .timeout(self.timeout);
        if let Some(ticket_type) = ticket_type {
            request = request.query([("type", ticket_type)]);
        }

        let answer = support::json_request(Self::NAME, stage, stakes, request)
            .await
            .map_err(|error| {
                if error.http_status() == Some(401) {
                    self.tokens.forget();
                }
                belong(error, transaction)
            })?;
        refused(stage, transaction, &answer)?;

        Ok(answer)
    }

    /// The ticket type a request goes under, as an invoice detail or a callback names it, or else
    /// the configured or default one.
    fn ticket_type(&self, named: Option<&Value>) -> u64 {
        named
            .and_then(support::integer)
            .and_then(|value| u64::try_from(value).ok())
            .or(self.config.ticket_type)
            .unwrap_or(WALLET_TICKET)
    }

    /// Read a sale's record from the gateway, as its status endpoint answers it.
    async fn sale(&self, stage: Stage, tracking_code: &str) -> Result<Value> {
        let tracking_code = path_segment(tracking_code, stage)?;
        self.answer(
            stage,
            Stakes::MovesNothing,
            &format!("/digipay/api/purchases/verify/{tracking_code}"),
            json!({ "type": self.ticket_type(None) }),
            None,
            Some(tracking_code),
        )
        .await
    }
}

impl Driver for Digipay {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("providerId")
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `providerId`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let total = invoice.check()?.to_rial()?;
            let provider_id = invoice
                .transaction_id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_DIGIPAY_CALLBACK_URL",
            )?;
            let mut body = json!({
                "amount": total.minor(),
                "providerId": provider_id,
                "callbackUrl": callback,
            });

            if let Some(mobile) = support::mobile(invoice) {
                body["cellNumber"] = json!(mobile);
            }
            if let Some(basket) = support::detail(invoice, &["basketDetailsDto"]) {
                body["basketDetailsDto"] = basket.clone();
            }
            // `preferredGateway` travels inside `additionalInfo`, as the gateway's docs ask, and
            // an invoice's own `additionalInfo` fills the rest of it.
            let mut additional = json!({});
            if let Some(preferred) = support::detail(invoice, &["preferredGateway"]) {
                additional["preferredGateway"] = preferred.clone();
            }
            if let Some(info) =
                support::detail(invoice, &["additionalInfo"]).and_then(Value::as_object)
            {
                for (name, value) in info {
                    additional[name] = value.clone();
                }
            }
            if let Some(info) = additional.as_object().filter(|info| !info.is_empty()) {
                body["additionalInfo"] = Value::Object(info.clone());
            }
            if let Some(split) = support::detail(invoice, &["splitDetailsList"]) {
                body["splitDetailsList"] = split.clone();
            }

            let token = self.token(Stage::Purchase).await?;
            let agent = support::detail(invoice, &["agent"])
                .and_then(Value::as_str)
                .unwrap_or("WEB");
            let request = http::client()
                .post(format!("{API}/digipay/api/tickets/business"))
                .header("Agent", agent)
                .header("Authorization", format!("Bearer {token}"))
                .header("Digipay-Version", VERSION)
                .query([(
                    "type",
                    self.ticket_type(support::detail(invoice, &["digipayType"])),
                )])
                .json(&body)
                .timeout(self.timeout);
            let answer =
                support::json_request(Self::NAME, Stage::Purchase, Stakes::MovesNothing, request)
                    .await
                    .inspect_err(|error| {
                        if error.http_status() == Some(401) {
                            self.tokens.forget();
                        }
                    })?;
            refused(Stage::Purchase, None, &answer)?;

            Ok(PurchaseResult {
                transaction_id: provider_id,
                action: payment_page(support::text_of(&answer, &["redirectUrl"]).as_deref())?,
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            if request.callback.flagged("cancel") {
                return Err(cancelled(&request.transaction_id));
            }
            let tracking_code = request
                .callback
                .get("trackingCode")
                .filter(|code| !code.is_empty())
                .ok_or_else(|| {
                    Error::validation(Stage::Callback, "the callback names no `trackingCode`")
                        .with_gateway(Self::NAME)
                        .with_transaction_id(&request.transaction_id)
                })?;
            let ticket_type =
                self.ticket_type(request.callback.get("type").map(Value::from).as_ref());
            let answer = self
                .answer(
                    Stage::Verify,
                    Stakes::MovesMoney,
                    "/digipay/api/purchases/verify",
                    json!({
                        "trackingCode": tracking_code,
                        "providerId": request.transaction_id,
                    }),
                    Some(ticket_type),
                    Some(&request.transaction_id),
                )
                .await?;

            let mut receipt = Receipt::new(&request.transaction_id);
            receipt.reference_id = Some(
                support::text_of(&answer, &["trackingCode"])
                    .map(|code| code.into_owned())
                    .unwrap_or_else(|| tracking_code.to_owned()),
            );
            receipt.amount = support::paid(
                Self::NAME,
                request,
                support::integer_of(&answer, &["amount"]),
            )?;
            receipt.card_pan_masked = support::text_of(&answer, &["cardPan", "cardPanMasked"])
                .map(|pan| pan.into_owned());
            // The receipt carries the whole verify answer, as the PHP driver's `detail($body)` does.
            if let Some(fields) = answer.as_object() {
                receipt.details.extend(
                    fields
                        .iter()
                        .map(|(name, value)| (name.clone(), value.clone())),
                );
            }
            // The verify answer doesn't echo the ticket type, which a later delivery needs.
            if !receipt.details.contains_key("type") {
                receipt
                    .details
                    .insert("type".to_owned(), json!(ticket_type));
            }

            Ok(receipt)
        })
    }

    fn reverse<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<ReverseResult>> {
        Box::pin(async move {
            // ponytail: `providerId` isn't sent, as a reversal carries one id: the sale's
            // tracking code, which the receipt reports as its reference. Add the field when
            // the gateway refuses a reversal for it.
            self.answer(
                Stage::Reverse,
                Stakes::MovesMoney,
                "/digipay/api/reverse",
                json!({ "trackingCode": transaction_id }),
                Some(self.ticket_type(None)),
                Some(transaction_id),
            )
            .await?;

            Ok(ReverseResult {
                transaction_id: transaction_id.to_owned(),
                reversed: true,
            })
        })
    }

    fn refund<'a>(&'a self, request: &'a RefundRequest) -> BoxFuture<'a, Result<RefundResult>> {
        Box::pin(async move {
            let tracking_code = request
                .reference_id
                .as_deref()
                .filter(|code| !code.is_empty())
                .ok_or_else(|| {
                    Error::validation(
                        Stage::Refund,
                        "a refund names the sale's tracking code as its `reference_id`",
                    )
                    .with_gateway(Self::NAME)
                    .with_transaction_id(&request.transaction_id)
                })?;
            // The gateway's refund call always names an amount, so a whole refund reads the
            // sale's amount first.
            let rial = match request.amount {
                Some(amount) => amount.to_rial()?,
                None => sale_amount(
                    &self.sale(Stage::Refund, tracking_code).await?,
                    Stage::Refund,
                )?,
            };
            let answer = self
                .answer(
                    Stage::Refund,
                    Stakes::MovesMoney,
                    "/digipay/api/refunds",
                    json!({
                        // The gateway refuses a refund whose id repeats the purchase's.
                        "providerId": uuid::Uuid::new_v4().to_string(),
                        "amount": rial.minor(),
                        "saleTrackingCode": tracking_code,
                    }),
                    Some(self.ticket_type(None)),
                    Some(&request.transaction_id),
                )
                .await?;

            Ok(RefundResult {
                transaction_id: request.transaction_id.clone(),
                reference_id: support::text_of(&answer, &["trackingCode"])
                    .map(|code| code.into_owned()),
                amount: Some(rial),
            })
        })
    }

    fn deliver<'a>(&'a self, request: &'a DeliverRequest) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let ticket_type = self.ticket_type(None);
            if !DELIVERABLE_TICKETS.contains(&ticket_type) {
                return Err(Error::new(
                    ErrorKind::Unsupported,
                    Stage::Deliver,
                    format!(
                        "`{}` reports a delivery for a credit (5) or a buy-now-pay-later (13) \
                         ticket, and this one is {ticket_type}",
                        Self::NAME
                    ),
                )
                .with_gateway(Self::NAME));
            }
            let products: Vec<&str> = request.items.iter().map(|item| item.id.as_str()).collect();
            if products.is_empty() {
                return Err(Error::validation(
                    Stage::Deliver,
                    "the gateway needs the delivered products, and the delivery names none",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(&request.transaction_id));
            }

            // ponytail: `invoiceNumber` is sent as the sale's tracking code, which is the id a
            // delivery carries, as the request names no order number. Add one when the gateway
            // refuses the delivery for it.
            self.answer(
                Stage::Deliver,
                Stakes::MovesNothing,
                "/digipay/api/purchases/deliver",
                json!({
                    "invoiceNumber": request.transaction_id,
                    "deliveryDate": laravel::now().strftime("%Y-%m-%d").to_string(),
                    "trackingCode": request.transaction_id,
                    "products": products,
                }),
                Some(ticket_type),
                Some(&request.transaction_id),
            )
            .await?;

            Ok(())
        })
    }

    fn status<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<StatusResult>> {
        Box::pin(async move {
            let sale = self.sale(Stage::Status, transaction_id).await?;
            let word = support::text_of(&sale, &["status", "state"]).map(|word| word.into_owned());

            Ok(StatusResult {
                transaction_id: transaction_id.to_owned(),
                status: word.as_deref().map_or(PaymentStatus::Paid, payment_status),
                provider_status: word,
                amount: Some(sale_amount(&sale, Stage::Status)?),
            })
        })
    }
}

/// The payment state a gateway word names, `Unknown` for a word this crate doesn't know.
fn payment_status(word: &str) -> PaymentStatus {
    match word.trim().to_ascii_lowercase().as_str() {
        "pending" | "otp" => PaymentStatus::Pending,
        "paid" | "success" => PaymentStatus::Paid,
        "verified" | "delivered" => PaymentStatus::Verified,
        "settled" => PaymentStatus::Settled,
        "refunded" => PaymentStatus::Refunded,
        "reversed" => PaymentStatus::Reversed,
        "canceled" | "cancelled" => PaymentStatus::Cancelled,
        "failed" => PaymentStatus::Failed,
        _ => PaymentStatus::Unknown,
    }
}

/// A payment page address the gateway returned, refused unless it's `http` or `https`.
fn payment_page(url: Option<&str>) -> Result<PaymentAction> {
    let url = url.filter(|url| !url.trim().is_empty()).ok_or_else(|| {
        Error::new(
            ErrorKind::Transient,
            Stage::Purchase,
            "the gateway's answer names no payment page",
        )
        .with_gateway(Digipay::NAME)
    })?;

    if url.starts_with("https://") || url.starts_with("http://") {
        Ok(PaymentAction::Redirect(url.to_owned()))
    } else {
        Err(Error::validation(
            Stage::Purchase,
            "a payment page address starts with `http://` or `https://`",
        )
        .with_gateway(Digipay::NAME))
    }
}

/// A tracking code as a path segment, refused when it could leave the path.
fn path_segment(code: &str, stage: Stage) -> Result<&str> {
    if !code.is_empty()
        && code
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        Ok(code)
    } else {
        Err(Error::validation(
            stage,
            "a tracking code is made of letters, digits, `-` and `_`",
        )
        .with_gateway(Digipay::NAME))
    }
}

/// The amount a sale's record names, in rials.
fn sale_amount(sale: &Value, stage: Stage) -> Result<Money> {
    support::integer_of(sale, &["amount"])
        .map(|minor| Money::from_minor(minor, Currency::Irr))
        .ok_or_else(|| {
            Error::new(
                ErrorKind::Refused,
                stage,
                "the gateway's answer names no amount",
            )
            .with_gateway(Digipay::NAME)
        })
}

/// Refuse an answer the gateway marks as failed, as it does on an otherwise successful answer.
fn refused(stage: Stage, transaction: Option<&str>, body: &Value) -> Result<()> {
    let result = support::field(body, &["result"]);
    let Some(status) = result
        .and_then(|result| support::integer_of(result, &["status"]))
        .filter(|status| *status != 0)
    else {
        return Ok(());
    };
    let mut error = Error::new(
        ErrorKind::Refused,
        stage,
        result
            .and_then(|result| support::text_of(result, &["message"]))
            .map(|message| message.into_owned())
            .unwrap_or_else(|| "the gateway refused the request".to_owned()),
    )
    .with_gateway(Digipay::NAME)
    .with_provider_code(status.to_string());
    if let Some(transaction) = transaction {
        error = error.with_transaction_id(transaction);
    }

    Err(error)
}

/// What the buyer sees when they give up.
fn cancelled(transaction_id: &str) -> Error {
    Error::new(
        ErrorKind::UserCancelled,
        Stage::Verify,
        "the buyer left the gateway without paying",
    )
    .with_gateway(Digipay::NAME)
    .with_transaction_id(transaction_id)
}

/// A setting that has to be set, or an error naming the variable that should hold it.
fn required(value: Option<&str>, variable: &str) -> Result<()> {
    value
        .filter(|value| !value.trim().is_empty())
        .map(|_| ())
        .ok_or_else(|| missing(variable))
}

/// A credential that has to be set, or an error naming the variable that should hold it.
fn secret(value: Option<&Secret>, variable: &str) -> Result<()> {
    value
        .filter(|secret| !secret.is_empty())
        .map(|_| ())
        .ok_or_else(|| missing(variable))
}

fn missing(variable: &str) -> Error {
    Error::config(format!(
        "`{variable}` is unset, so the gateway can't sign in"
    ))
    .with_gateway(Digipay::NAME)
}

/// Name the transaction an error belongs to, when there is one.
fn belong(mut error: Error, transaction: Option<&str>) -> Error {
    if let Some(transaction) = transaction {
        error = error.with_transaction_id(transaction);
    }
    error
}

impl fmt::Debug for Digipay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Digipay")
            .field("callback_url", &self.config.callback_url)
            .field("ticket_type", &self.config.ticket_type)
            .field("timeout", &self.timeout)
            .field("tokens", &self.tokens)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use laravel::http::client::{self, Request};

    use super::*;
    use crate::drivers::testing::{settings, with_env};
    use crate::money::Currency;

    const TOKEN: &str = "https://api.mydigipay.com/digipay/api/oauth/token";
    const TICKETS: &str = "https://api.mydigipay.com/digipay/api/tickets/business";
    const VERIFY: &str = "https://api.mydigipay.com/digipay/api/purchases/verify";
    const REVERSE: &str = "https://api.mydigipay.com/digipay/api/reverse";
    const REFUNDS: &str = "https://api.mydigipay.com/digipay/api/refunds";
    const DELIVER: &str = "https://api.mydigipay.com/digipay/api/purchases/deliver";

    fn vars() -> Vec<(String, String)> {
        [
            ("MULTIPAY_DIGIPAY_USERNAME", "u"),
            ("MULTIPAY_DIGIPAY_PASSWORD", "p"),
            ("MULTIPAY_DIGIPAY_CLIENT_ID", "id"),
            ("MULTIPAY_DIGIPAY_CLIENT_SECRET", "secret"),
            (
                "MULTIPAY_DIGIPAY_CALLBACK_URL",
                "https://shop.test/callback",
            ),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
    }

    /// Route the gateway's endpoints to answers, keyed by what the URL starts with.
    fn gateway(
        routes: Vec<(&'static str, serde_json::Value)>,
        rest: impl Fn() -> serde_json::Value + Send + Sync + 'static,
    ) -> laravel::http::client::HttpFake {
        let rest = std::sync::Arc::new(rest);
        client::fake().with("api.mydigipay.com/*", move |request: &Request| {
            routes
                .iter()
                .find(|(prefix, _)| request.url().starts_with(prefix))
                .map_or_else(|| rest(), |(_, answer)| answer.clone())
        })
    }

    fn outage() -> Vec<laravel::http::client::FakeHandler> {
        [
            laravel::http::client::FakeHandler::from(client::response().status(500)),
            client::failed_connection(),
        ]
        .into()
    }

    fn token_answer() -> serde_json::Value {
        json!({ "access_token": "tok", "expires_in": 3600 })
    }

    fn purchase_answer() -> serde_json::Value {
        json!({ "ticket": "v2:ticket123", "redirectUrl": "https://pay.test/v2:ticket123" })
    }

    fn verified_answer(amount: i64) -> serde_json::Value {
        json!({
            "result": { "status": 0, "message": "ok" },
            "trackingCode": "track-123",
            "amount": amount,
            "cardPan": "5022-29**-****-1569",
        })
    }

    async fn driver() -> Digipay {
        Digipay::new(
            laravel::config().section::<DigipayConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(10_000, Currency::Irt))
            .transaction_id("order-1")
            .detail("phone", "09120000000")
            .detail("preferredGateway", 2)
            .detail("digipayType", 13)
    }

    fn refund(tracking_code: &str) -> RefundRequest {
        RefundRequest {
            transaction_id: "order-1".to_owned(),
            reference_id: Some(tracking_code.to_owned()),
            amount: None,
        }
    }

    fn sent(http: &laravel::http::client::HttpFake, prefix: &str) -> usize {
        http.sent()
            .iter()
            .filter(|request| request.url().starts_with(prefix))
            .count()
    }

    #[tokio::test]
    async fn a_purchase_signs_in_then_asks_for_a_ticket() {
        with_env(vars(), || async {
            let http = gateway(vec![(TICKETS, purchase_answer())], token_answer);
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "order-1");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect("https://pay.test/v2:ticket123".to_owned())
            );
            http.assert_sent(|request| {
                request.url() == TOKEN
                    && request.header("authorization")
                        == Some(
                            format!(
                                "Basic {}",
                                base64::prelude::BASE64_STANDARD.encode("id:secret")
                            )
                            .as_str(),
                        )
                    && request.data()["grant_type"] == "password"
                    && request.data()["username"] == "u"
                    && request.data()["password"] == "p"
            });
            http.assert_sent(|request| {
                request.url() == format!("{TICKETS}?type=13")
                    && request.header("authorization") == Some("Bearer tok")
                    && request.header("digipay-version") == Some(VERSION)
                    && request.header("agent") == Some("WEB")
                    && request.json::<Value>().unwrap()
                        == json!({
                            "amount": 100_000,
                            "providerId": "order-1",
                            "callbackUrl": "https://shop.test/callback",
                            "cellNumber": "+989120000000",
                            "additionalInfo": { "preferredGateway": 2 },
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_purchase_without_a_usable_page_is_refused() {
        with_env(vars(), || async {
            for (answer, kind) in [
                (
                    json!({ "redirectUrl": "javascript:alert(1)" }),
                    ErrorKind::Validation,
                ),
                (json!({ "ticket": "t" }), ErrorKind::Transient),
                (
                    json!({ "result": { "status": 9008, "message": "repeat" } }),
                    ErrorKind::Refused,
                ),
            ] {
                let _http = gateway(vec![(TICKETS, answer.clone())], token_answer);
                let error = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();

                assert_eq!(error.kind(), kind, "{answer}");
                assert_eq!(error.stage(), Stage::Purchase);
                assert_eq!(error.gateway(), Some("digipay"));
                assert_eq!(
                    error.provider_code(),
                    (kind == ErrorKind::Refused).then_some("9008")
                );
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_verified_payment_reports_its_receipt() {
        with_env(vars(), || async {
            let http = gateway(vec![(VERIFY, verified_answer(100_000))], token_answer);
            let callback = Callback::from_pairs([
                ("providerId", "order-1"),
                ("trackingCode", "track-123"),
                ("type", "13"),
            ]);
            let receipt = Driver::verify(
                &driver().await,
                &VerifyRequest::new("order-1", callback).with_invoice(invoice()),
            )
            .await
            .unwrap();

            assert_eq!(receipt.transaction_id, "order-1");
            assert_eq!(receipt.reference_id.as_deref(), Some("track-123"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(100_000, Currency::Irr))
            );
            assert_eq!(
                receipt.card_pan_masked.as_deref(),
                Some("5022-29**-****-1569")
            );
            assert_eq!(receipt.paid_at, None);
            assert_eq!(receipt.get_detail("type"), Some(&json!(13)));
            assert_eq!(
                receipt.get_detail("trackingCode"),
                Some(&json!("track-123")),
                "the receipt keeps the verify answer's fields"
            );
            assert!(receipt.get_detail("result").is_some());
            http.assert_sent(|request| {
                request.url() == format!("{VERIFY}?type=13")
                    && request.header("authorization") == Some("Bearer tok")
                    && request.json::<Value>().unwrap()
                        == json!({ "trackingCode": "track-123", "providerId": "order-1" })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_cancelled_payment_and_a_refused_one_are_told_apart() {
        with_env(vars(), || async {
            let driver = driver().await;
            let cancelled = Driver::verify(
                &driver,
                &VerifyRequest::new("order-1", Callback::from_pairs([("cancel", "true")])),
            )
            .await
            .unwrap_err();
            assert!(cancelled.is_user_cancelled());
            assert_eq!(cancelled.transaction_id(), Some("order-1"));

            let http = gateway(
                vec![(
                    VERIFY,
                    json!({ "result": { "status": 9007, "message": "not paid" } }),
                )],
                token_answer,
            );
            let refused = Driver::verify(
                &driver,
                &VerifyRequest::new(
                    "order-1",
                    Callback::from_pairs([("trackingCode", "track-123")]),
                ),
            )
            .await
            .unwrap_err();
            assert_eq!(refused.kind(), ErrorKind::Refused);
            assert_eq!(refused.provider_code(), Some("9007"));
            assert_eq!(refused.message(), "not paid");
            assert_eq!(refused.transaction_id(), Some("order-1"));
            assert_eq!(refused.stage(), Stage::Verify);

            let unnamed = Driver::verify(&driver, &VerifyRequest::new("order-1", Callback::new()))
                .await
                .unwrap_err();
            assert_eq!(unnamed.kind(), ErrorKind::Validation);
            assert_eq!(unnamed.stage(), Stage::Callback);
            assert_eq!(
                sent(&http, VERIFY),
                1,
                "a callback without a tracking code asks nothing"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_verify_answer_is_uncertain_but_a_lost_sign_in_is_not() {
        with_env(vars(), || async {
            for answer in outage() {
                let _http = client::fake()
                    .with("api.mydigipay.com/digipay/api/oauth/token", token_answer())
                    .with("api.mydigipay.com/digipay/api/purchases/verify*", answer);
                let error = Driver::verify(
                    &driver().await,
                    &VerifyRequest::new(
                        "order-1",
                        Callback::from_pairs([("trackingCode", "track-123")]),
                    ),
                )
                .await
                .unwrap_err();
                assert!(error.is_uncertain(), "{error}");
                assert_eq!(error.transaction_id(), Some("order-1"));
            }
            for answer in outage() {
                let _http = client::fake()
                    .with("api.mydigipay.com/digipay/api/oauth/token", answer)
                    .with("api.mydigipay.com/*", client::response().status(500));
                let error = Driver::verify(
                    &driver().await,
                    &VerifyRequest::new(
                        "order-1",
                        Callback::from_pairs([("trackingCode", "track-123")]),
                    ),
                )
                .await
                .unwrap_err();
                assert!(!error.is_uncertain(), "{error}");
                assert_eq!(error.kind(), ErrorKind::Transient);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_paid_amount_that_differs_from_the_invoice_is_refused() {
        with_env(vars(), || async {
            let _http = gateway(vec![(VERIFY, verified_answer(90_000))], token_answer);
            let error = Driver::verify(
                &driver().await,
                &VerifyRequest::new(
                    "order-1",
                    Callback::from_pairs([("trackingCode", "track-123")]),
                )
                .with_invoice(invoice()),
            )
            .await
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
            assert_eq!(error.transaction_id(), Some("order-1"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_names_the_payment_by_its_provider_id() {
        with_env(vars(), || async {
            let driver = driver().await;

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([
                        ("providerId", "order-1"),
                        ("trackingCode", "t")
                    ]))
                    .unwrap(),
                "order-1"
            );
            let error = driver
                .extract_transaction_id(&Callback::from_pairs([("trackingCode", "t")]))
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);
            assert_eq!(error.gateway(), Some("digipay"));
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_setting_is_named() {
        let names = [
            "MULTIPAY_DIGIPAY_USERNAME",
            "MULTIPAY_DIGIPAY_PASSWORD",
            "MULTIPAY_DIGIPAY_CLIENT_ID",
            "MULTIPAY_DIGIPAY_CLIENT_SECRET",
            "MULTIPAY_DIGIPAY_CALLBACK_URL",
        ];
        for missing in names {
            let vars: Vec<(String, String)> = vars()
                .into_iter()
                .filter(|(name, _)| name != missing)
                .collect();
            with_env(vars, || async {
                let error = Digipay::new(
                    laravel::config().section::<DigipayConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{missing}");
                assert!(error.message().contains(missing), "{error}");
                assert_eq!(error.gateway(), Some("digipay"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn a_token_is_asked_for_once_until_the_gateway_stops_taking_it() {
        with_env(vars(), || async {
            let http = client::fake()
                .with("api.mydigipay.com/digipay/api/oauth/token", token_answer())
                .with(
                    "api.mydigipay.com/digipay/api/tickets/business*",
                    purchase_answer(),
                )
                .with(
                    "api.mydigipay.com/digipay/api/purchases/verify*",
                    client::sequence().push(401).push(verified_answer(100_000)),
                );
            let driver = driver().await;

            Driver::purchase(&driver, &invoice()).await.unwrap();
            Driver::purchase(&driver, &invoice()).await.unwrap();
            assert_eq!(sent(&http, TOKEN), 1, "the kept token is reused");

            let verify = VerifyRequest::new(
                "order-1",
                Callback::from_pairs([("trackingCode", "track-123")]),
            );
            assert_eq!(
                Driver::verify(&driver, &verify).await.unwrap_err().kind(),
                ErrorKind::AuthFailed
            );
            Driver::verify(&driver, &verify).await.unwrap();
            assert_eq!(sent(&http, TOKEN), 2, "a rejected token is asked for again");
            assert!(!format!("{driver:?}").contains("secret"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_reversal_and_a_refund_go_back_through_the_tracking_code() {
        with_env(vars(), || async {
            let http = client::fake()
                .with("api.mydigipay.com/digipay/api/oauth/token", token_answer())
                .with(
                    "api.mydigipay.com/digipay/api/purchases/verify/track-123",
                    verified_answer(100_000),
                )
                .with(
                    "api.mydigipay.com/digipay/api/reverse*",
                    json!({ "result": { "status": 0 }, "trackingCode": "track-123" }),
                )
                .with(
                    "api.mydigipay.com/digipay/api/refunds*",
                    json!({ "result": { "status": 0 }, "trackingCode": "refund-1" }),
                );
            let driver = driver().await;

            let reversed = Driver::reverse(&driver, "track-123").await.unwrap();
            assert_eq!(
                reversed,
                ReverseResult {
                    transaction_id: "track-123".to_owned(),
                    reversed: true
                }
            );
            http.assert_sent(|request| {
                request.url() == format!("{REVERSE}?type=11")
                    && request.json::<Value>().unwrap() == json!({ "trackingCode": "track-123" })
            });

            let partial = Driver::refund(
                &driver,
                &refund("track-123").with_amount(Money::from_minor(2_000, Currency::Irt)),
            )
            .await
            .unwrap();
            assert_eq!(partial.reference_id.as_deref(), Some("refund-1"));
            assert_eq!(
                partial.amount,
                Some(Money::from_minor(20_000, Currency::Irr))
            );
            let refund_request = http
                .sent()
                .into_iter()
                .find(|request| request.url().starts_with(REFUNDS))
                .unwrap();
            let body = refund_request.json::<Value>().unwrap();
            assert_eq!(body["amount"], json!(20_000));
            assert_eq!(body["saleTrackingCode"], json!("track-123"));
            assert_ne!(
                body["providerId"],
                json!("order-1"),
                "a refund has its own id"
            );
            assert!(refund_request.url().ends_with("?type=11"));

            let whole = Driver::refund(&driver, &refund("track-123")).await.unwrap();
            assert_eq!(
                whole.amount,
                Some(Money::from_minor(100_000, Currency::Irr))
            );
            let refunds = http
                .sent()
                .into_iter()
                .filter(|request| request.url().starts_with(REFUNDS))
                .count();
            assert_eq!(
                refunds, 2,
                "a whole refund asks the sale's amount first, then refunds it"
            );

            let unnamed = Driver::refund(&driver, &RefundRequest::new("order-1"))
                .await
                .unwrap_err();
            assert_eq!(unnamed.kind(), ErrorKind::Validation);
            assert_eq!(unnamed.stage(), Stage::Refund);

            let unsafe_code = Driver::refund(&driver, &refund("../track-123"))
                .await
                .unwrap_err();
            assert_eq!(unsafe_code.kind(), ErrorKind::Validation);
            assert_eq!(unsafe_code.stage(), Stage::Refund);
        })
        .await;
    }

    #[tokio::test]
    async fn a_whole_refund_without_a_sale_amount_fails_at_the_refund_stage() {
        with_env(vars(), || async {
            let _http = client::fake()
                .with("api.mydigipay.com/digipay/api/oauth/token", token_answer())
                .with(
                    "api.mydigipay.com/digipay/api/purchases/verify/track-123",
                    json!({ "result": { "status": 0 }, "trackingCode": "track-123" }),
                );
            let error = Driver::refund(&driver().await, &refund("track-123"))
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Refused);
            assert_eq!(error.stage(), Stage::Refund);
        })
        .await;
    }

    #[tokio::test]
    async fn a_rejected_token_on_purchase_is_dropped_too() {
        with_env(vars(), || async {
            let http = client::fake()
                .with("api.mydigipay.com/digipay/api/oauth/token", token_answer())
                .with(
                    "api.mydigipay.com/digipay/api/tickets/business*",
                    client::sequence().push(401).push(purchase_answer()),
                );
            let driver = driver().await;

            assert_eq!(
                Driver::purchase(&driver, &invoice())
                    .await
                    .unwrap_err()
                    .kind(),
                ErrorKind::AuthFailed
            );
            Driver::purchase(&driver, &invoice()).await.unwrap();
            assert_eq!(sent(&http, TOKEN), 2, "a rejected token is asked for again");
        })
        .await;
    }

    #[tokio::test]
    async fn a_delivery_is_reported_for_credit_tickets_only() {
        with_env(vars(), || async {
            let http = client::fake()
                .with("api.mydigipay.com/digipay/api/oauth/token", token_answer())
                .with(
                    "api.mydigipay.com/digipay/api/purchases/deliver*",
                    json!({ "result": { "status": 0 } }),
                );
            let driver = driver().await;
            let delivery = DeliverRequest::new("track-123").item("Book", 1);

            let unsupported = Driver::deliver(&driver, &delivery).await.unwrap_err();
            assert_eq!(unsupported.kind(), ErrorKind::Unsupported);
            assert_eq!(sent(&http, DELIVER), 0);
            let empty = Digipay::new(
                DigipayConfig {
                    ticket_type: Some(5),
                    ..laravel::config().section::<DigipayConfig>().clone()
                },
                &settings(),
            )
            .unwrap();
            let empty = Driver::deliver(&empty, &DeliverRequest::new("track-123"))
                .await
                .unwrap_err();
            assert_eq!(empty.kind(), ErrorKind::Validation);
        })
        .await;

        with_env(
            vars()
                .into_iter()
                .chain([("MULTIPAY_DIGIPAY_TICKET_TYPE".to_owned(), "5".to_owned())])
                .collect(),
            || async {
                let http = client::fake()
                    .with("api.mydigipay.com/digipay/api/oauth/token", token_answer())
                    .with(
                        "api.mydigipay.com/digipay/api/purchases/deliver*",
                        json!({ "result": { "status": 0 } }),
                    );
                Driver::deliver(
                    &driver().await,
                    &DeliverRequest::new("track-123").item("Book", 1),
                )
                .await
                .unwrap();
                let body = http.sent()[1].json::<Value>().unwrap();
                assert_eq!(body["trackingCode"], json!("track-123"));
                assert_eq!(body["products"], json!(["Book"]));
                assert!(http.sent()[1].url().ends_with("?type=5"));
                assert_eq!(
                    body["deliveryDate"],
                    json!(laravel::now().strftime("%Y-%m-%d").to_string())
                );
            },
        )
        .await;
    }

    #[tokio::test]
    async fn a_status_read_maps_the_gateway_word() {
        with_env(vars(), || async {
            let _http = client::fake()
                .with("api.mydigipay.com/digipay/api/oauth/token", token_answer())
                .with(
                    "api.mydigipay.com/digipay/api/purchases/verify/track-123*",
                    client::sequence()
                        .push(verified_answer(100_000))
                        .push(json!({ "amount": 100_000, "status": "REFUNDED" }))
                        .push(json!({ "result": { "status": 9007, "message": "no such sale" } })),
                );
            let driver = driver().await;

            let paid = Driver::status(&driver, "track-123").await.unwrap();
            assert_eq!(
                paid,
                StatusResult {
                    transaction_id: "track-123".to_owned(),
                    status: PaymentStatus::Paid,
                    provider_status: None,
                    amount: Some(Money::from_minor(100_000, Currency::Irr)),
                }
            );
            let refunded = Driver::status(&driver, "track-123").await.unwrap();
            assert_eq!(refunded.status, PaymentStatus::Refunded);
            assert_eq!(refunded.provider_status.as_deref(), Some("REFUNDED"));

            let missing = Driver::status(&driver, "track-123").await.unwrap_err();
            assert_eq!(missing.kind(), ErrorKind::Refused);
            assert_eq!(missing.provider_code(), Some("9007"));
            assert_eq!(missing.stage(), Stage::Status);
            let unsafe_code = Driver::status(&driver, "../track").await.unwrap_err();
            assert_eq!(unsafe_code.kind(), ErrorKind::Validation);
        })
        .await;
    }
}
