//! Tara 360 (`pay.tara360.ir`), a gateway the buyer pays at in installments.
//!
//! It does what Shetabit Multipay's `Tara` driver does: the application signs in with a username
//! and a password for an OAuth token, asks the gateway for a payment token, and the buyer goes to
//! the gateway's payment page with that token. Confirming and reading a payment go back through
//! the same OAuth token.

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use laravel::numeric::Decimal;
use serde_json::{Value, json};
use uuid::Uuid;

use super::support::{self, Stakes, TokenCache};
use crate::config::{Settings, TaraConfig};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::money::{Currency, Money};
use crate::secret::Secret;
use crate::types::{
    Callback, Invoice, PaymentAction, PaymentStatus, PurchaseResult, Receipt, StatusResult,
    VerifyRequest,
};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify, Capability::Status];

const OAUTH_URL: &str = "https://pay.tara360.ir/pay/api/v2/authenticate";
const TOKEN_URL: &str = "https://pay.tara360.ir/pay/api/getToken";
const PURCHASE_URL: &str = "https://pay.tara360.ir/pay/api/ipgPurchase";
const VERIFY_URL: &str = "https://pay.tara360.ir/pay/api/purchaseVerify";
const INQUIRY_URL: &str = "https://pay.tara360.ir/pay/api/purchaseInquiry";

/// The service a line is billed under when neither the settings nor the line names one.
const DEFAULT_SERVICE_ID: u64 = 101;
/// The group and title a line is billed under when neither names one.
const DEFAULT_GROUP: i64 = 1;
const DEFAULT_GROUP_TITLE: &str = "کالا های عمومی";

// ponytail: the gateway's sign-in answer doesn't say how long its token lives, so it's kept
// for half an hour; read the expiry from the answer if the gateway turns out to send one.
const TOKEN_LIFETIME: Duration = Duration::from_secs(1_800);

/// The Tara 360 gateway.
pub struct Tara {
    config: TaraConfig,
    timeout: Duration,
    tokens: TokenCache,
}

impl Tara {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "tara";

    /// Build the driver from the gateway's settings and the application's.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`] error naming the variable
    /// when the username or the password is unset, or when the request timeout is zero.
    pub fn new(config: TaraConfig, settings: &Settings) -> Result<Self> {
        let missing = |variable: &str| {
            Error::config(format!(
                "`{variable}` is unset, so the gateway can't sign the application in"
            ))
            .with_gateway(Self::NAME)
        };

        if config
            .username
            .as_deref()
            .unwrap_or_default()
            .trim()
            .is_empty()
        {
            return Err(missing("MULTIPAY_TARA_USERNAME"));
        }
        if config.password.as_ref().is_none_or(Secret::is_empty) {
            return Err(missing("MULTIPAY_TARA_PASSWORD"));
        }
        if settings.timeout_seconds == 0 {
            return Err(Error::config(
                "`MULTIPAY_TIMEOUT` is zero, so a request to the gateway can't wait for an answer",
            )
            .with_gateway(Self::NAME));
        }

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
            tokens: TokenCache::new(),
        })
    }

    /// The OAuth token, kept until it runs out.
    async fn token(&self, stage: Stage) -> Result<String> {
        self.tokens
            .token(async {
                let body = json!({
                    "username": self.config.username,
                    "password": self.config.password.as_ref().map(Secret::expose),
                });
                let request = http::client()
                    .post(OAUTH_URL)
                    .json(&body)
                    .timeout(self.timeout);
                let answer =
                    support::json_request(Self::NAME, stage, Stakes::MovesNothing, request).await?;
                let token = support::text_of(&answer, &["accessToken"])
                    .map(|token| token.into_owned())
                    .ok_or_else(|| {
                        Error::new(
                            ErrorKind::Transient,
                            stage,
                            "the gateway's sign-in answer holds no access token",
                        )
                        .with_gateway(Self::NAME)
                    })?;

                Ok((token, TOKEN_LIFETIME))
            })
            .await
    }

    /// Send a request with the OAuth token and read its answer as JSON. A kept token the
    /// gateway stopped accepting is dropped and the request goes out once more under a new one.
    async fn authorized(
        &self,
        url: &str,
        body: &Value,
        stage: Stage,
        stakes: Stakes,
    ) -> Result<Value> {
        for attempt in 0..2 {
            let token = self.token(stage).await?;
            let request = http::client()
                .post(url)
                .header("Authorization", format!("Bearer {token}"))
                .json(body)
                .timeout(self.timeout);

            match support::json_request(Self::NAME, stage, stakes, request).await {
                Ok(answer) => return Ok(answer),
                Err(error) if attempt == 0 && error.kind() == ErrorKind::AuthFailed => {
                    // The gateway stopped accepting the kept token, so sign in again once.
                    self.tokens.forget();
                }
                Err(error) => return Err(error),
            }
        }

        Err(Error::new(
            ErrorKind::AuthFailed,
            stage,
            "the gateway stopped accepting the access token",
        )
        .with_gateway(Self::NAME))
    }

    /// The answer of a request the gateway accepted, which says `result` `0`.
    fn accepted<'a>(
        &'a self,
        answer: &'a Value,
        stage: Stage,
        transaction_id: Option<&str>,
    ) -> Result<&'a Value> {
        if support::integer_of(answer, &["result"]) == Some(0) {
            return Ok(answer);
        }

        let code = support::text_of(answer, &["result"])
            .map(|code| code.into_owned())
            .unwrap_or_else(|| "missing".to_owned());
        let message = support::text_of(answer, &["description"])
            .map(|description| description.into_owned())
            .unwrap_or_else(|| "the gateway refused the payment".to_owned());

        let mut error = Error::new(ErrorKind::Refused, stage, http::summarize(&message))
            .with_gateway(Self::NAME)
            .with_provider_code(code);
        if let Some(transaction_id) = transaction_id {
            error = error.with_transaction_id(transaction_id);
        }

        Err(error)
    }

    /// The invoice's lines as the gateway reads them: the fee in rials and a group on every line.
    fn items(&self, invoice: &Invoice, tomans: bool) -> Result<Value> {
        let Some(Value::Array(items)) = support::detail(invoice, &["taraInvoiceItemList"]) else {
            return Err(Error::validation(
                Stage::Purchase,
                "the invoice's `taraInvoiceItemList` detail is required",
            )
            .with_gateway(Self::NAME));
        };

        let group = self
            .config
            .group
            .as_deref()
            .map(Value::from)
            .unwrap_or_else(|| json!(DEFAULT_GROUP));
        let group_title = self
            .config
            .group_title
            .as_deref()
            .map(Value::from)
            .unwrap_or_else(|| json!(DEFAULT_GROUP_TITLE));
        let mut items = items.clone();

        for item in &mut items {
            let Value::Object(object) = item else {
                continue;
            };
            if let Some(fee) = object.get("fee").filter(|value| !value.is_null()) {
                let fee = whole(fee).ok_or_else(|| {
                    Error::validation(
                        Stage::Purchase,
                        "the fee of an invoice line isn't a whole number",
                    )
                    .with_gateway(Self::NAME)
                })?;
                let fee = if tomans {
                    fee.checked_mul(10).ok_or_else(|| {
                        Error::validation(
                            Stage::Purchase,
                            "the fee of an invoice line is too large",
                        )
                        .with_gateway(Self::NAME)
                    })?
                } else {
                    fee
                };
                object.insert("fee".to_owned(), json!(fee));
            }
            if object.get("group").is_none_or(Value::is_null) {
                object.insert("group".to_owned(), group.clone());
            }
            if object.get("groupTitle").is_none_or(Value::is_null) {
                object.insert("groupTitle".to_owned(), group_title.clone());
            }
        }

        Ok(Value::Array(items))
    }

    /// The service the amount is billed under: the invoice's own list, or the configured service.
    fn services(&self, invoice: &Invoice, amount: i64) -> Value {
        match support::detail(invoice, &["serviceAmountList"]) {
            Some(list @ Value::Array(_))
                if !list.as_array().is_some_and(|lines| lines.is_empty()) =>
            {
                list.clone()
            }
            _ => {
                json!([{ "serviceId": self.config.service_id.unwrap_or(DEFAULT_SERVICE_ID), "amount": amount }])
            }
        }
    }
}

impl Driver for Tara {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("token")
            .filter(|token| !token.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `token`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let gateway = |error: Error| error.with_gateway(Self::NAME);
            let total = invoice.check().map_err(gateway)?;
            let amount = total.to_rial().map_err(gateway)?.minor();
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_TARA_CALLBACK_URL",
            )?;
            let items = self.items(invoice, total.currency() == Currency::Irt)?;
            let order_id = invoice
                .transaction_id
                .clone()
                .unwrap_or_else(|| Uuid::new_v4().to_string());
            let vat = support::detail(invoice, &["vat"])
                .filter(|value| !value.is_null())
                .cloned()
                .unwrap_or_else(|| json!(""));
            let body = json!({
                "ip": ip(Some(invoice)),
                "amount": amount,
                "mobile": mobile(invoice),
                "orderId": order_id,
                "callBackUrl": callback,
                "vat": vat,
                "additionalData": format!("Oder number #{order_id}"),
                "serviceAmountList": self.services(invoice, amount),
                "taraInvoiceItemList": items,
            });
            let answer = self
                .authorized(TOKEN_URL, &body, Stage::Purchase, Stakes::MovesMoney)
                .await?;
            self.accepted(&answer, Stage::Purchase, None)?;

            let token = support::text_of(&answer, &["token"])
                .map(|token| token.into_owned())
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Transient,
                        Stage::Purchase,
                        "the gateway's answer holds no payment token",
                    )
                    .with_gateway(Self::NAME)
                })?;
            let url = http::url_with_query(
                PURCHASE_URL,
                &[
                    ("token", &token),
                    ("username", self.config.username.as_deref().unwrap_or("")),
                ],
            )
            .map_err(gateway)?;

            Ok(PurchaseResult {
                transaction_id: token,
                action: PaymentAction::Redirect(url),
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let id = &request.transaction_id;

            if request.callback.flagged("cancel") {
                return Err(cancelled(id));
            }

            let body = json!({ "ip": ip(request.invoice.as_ref()), "token": id });
            let answer = self
                .authorized(VERIFY_URL, &body, Stage::Verify, Stakes::MovesMoney)
                .await?;
            self.accepted(&answer, Stage::Verify, Some(id))?;

            let mut receipt = Receipt::new(id);

            receipt.reference_id = support::text_of(&answer, &["rrn"]).map(|rrn| rrn.into_owned());
            receipt.amount = support::paid(
                Self::NAME,
                request,
                support::integer_of(&answer, &["amount"]),
            )?;
            receipt
                .details
                .insert("response".to_owned(), answer.clone());

            Ok(receipt)
        })
    }

    fn status<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<StatusResult>> {
        Box::pin(async move {
            let body = json!({ "ip": "UNKNOWN", "token": transaction_id });
            let answer = self
                .authorized(INQUIRY_URL, &body, Stage::Status, Stakes::MovesNothing)
                .await?;
            let tracked = support::field(&answer, &["trackPurchaseList"]).ok_or_else(|| {
                Error::new(
                    ErrorKind::Transient,
                    Stage::Status,
                    "the gateway's answer holds no payment to read",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(transaction_id)
            })?;
            self.accepted(tracked, Stage::Status, Some(transaction_id))?;
            let status = payment_status(tracked);

            Ok(StatusResult {
                transaction_id: transaction_id.to_owned(),
                status: status.0,
                provider_status: status.1,
                amount: support::integer_of(tracked, &["amount"])
                    .map(|amount| Money::from_minor(amount, Currency::Irr)),
            })
        })
    }
}

/// The buyer's address the gateway asks for, from the invoice's `ip` detail.
fn ip(invoice: Option<&Invoice>) -> String {
    invoice
        .and_then(|invoice| support::detail(invoice, &["ip"]).and_then(support::text))
        .map(|ip| ip.trim().to_owned())
        .unwrap_or_else(|| "UNKNOWN".to_owned())
}

/// The buyer's mobile number as the invoice carries it: the first of `phone`, `cellphone` and
/// `mobile` that is set, unchanged.
fn mobile(invoice: &Invoice) -> Value {
    ["phone", "cellphone", "mobile"]
        .iter()
        .find_map(|name| invoice.get_detail(name).filter(|value| !value.is_null()))
        .cloned()
        .unwrap_or(Value::Null)
}

/// A JSON number or numeric string as PHP's `(int)` cast reads it: a decimal's fraction dropped.
fn whole(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(flag) => Some(i64::from(*flag)),
        _ => support::integer(value).or_else(|| {
            support::text(value)
                .and_then(|text| Decimal::from_str(text.trim()).ok())
                .and_then(|decimal| decimal.to_i64())
        }),
    }
}

/// The error of a buyer who left the gateway without paying.
fn cancelled(transaction_id: &str) -> Error {
    Error::new(
        ErrorKind::UserCancelled,
        Stage::Verify,
        "the buyer left the gateway without paying",
    )
    .with_gateway(Tara::NAME)
    .with_transaction_id(transaction_id)
}

/// Where the gateway says the payment is, from its own word for the state.
fn payment_status(tracked: &Value) -> (PaymentStatus, Option<String>) {
    let provider_status = support::text_of(tracked, &["status", "purchaseStatus", "state"])
        .map(|status| status.into_owned());
    let status = provider_status
        .as_deref()
        .map(|status| {
            let lower = status.to_ascii_lowercase();
            let says = |words: &[&str]| words.iter().any(|word| lower.contains(word));

            if lower.contains("cancel") {
                PaymentStatus::Cancelled
            } else if lower.contains("revers") {
                PaymentStatus::Reversed
            } else if lower.contains("refund") {
                PaymentStatus::Refunded
            } else if lower.contains("settle") {
                PaymentStatus::Settled
            } else if says(&["fail", "reject", "nok", "declin"]) {
                PaymentStatus::Failed
            } else if says(&["paid", "ok", "success", "confirm", "verify", "done"]) {
                PaymentStatus::Paid
            } else if says(&["pending", "wait", "init"]) {
                PaymentStatus::Pending
            } else {
                PaymentStatus::Unknown
            }
        })
        .unwrap_or(PaymentStatus::Unknown);

    (status, provider_status)
}

impl fmt::Debug for Tara {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tara")
            .field("service_id", &self.config.service_id)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::testing::{settings, with_env};
    use laravel::http::client::{self, Request};

    fn env() -> Vec<(&'static str, &'static str)> {
        vec![
            ("MULTIPAY_TARA_USERNAME", "merchant"),
            ("MULTIPAY_TARA_PASSWORD", "secret-1"),
            ("MULTIPAY_TARA_CALLBACK_URL", "https://shop.test/callback"),
        ]
    }

    async fn tara() -> Tara {
        Tara::new(
            laravel::config().section::<TaraConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    /// Fake every endpoint of the gateway; `overrides` answer before this closure does.
    fn gateway(
        overrides: impl FnOnce(laravel::http::client::HttpFake) -> laravel::http::client::HttpFake,
    ) -> laravel::http::client::HttpFake {
        overrides(client::fake()).with("pay.tara360.ir/*", |request: &Request| {
            match request.url() {
                OAUTH_URL => json!({ "accessToken": "oauth-token" }),
                TOKEN_URL => json!({ "result": 0, "token": "payment-token" }),
                VERIFY_URL => json!({ "result": 0, "rrn": "123456", "amount": 12_500 }),
                INQUIRY_URL => json!({ "trackPurchaseList": { "result": 0, "status": "PAID", "amount": 12_500 } }),
                _ => json!({}),
            }
        })
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(1_250, Currency::Irt))
            .detail("cellphone", "09121234567")
            .detail("vat", "9")
            .detail("ip", "203.0.113.7")
            .detail(
                "taraInvoiceItemList",
                json!([{ "title": "Book", "fee": 1_250, "quantity": 1 }]),
            )
            .transaction_id("order-41")
    }

    fn sent(http: &laravel::http::client::HttpFake, url: &str) -> Value {
        http.sent()
            .iter()
            .find(|request| request.url() == url)
            .unwrap()
            .json::<Value>()
            .unwrap()
    }

    #[tokio::test]
    async fn a_purchase_signs_in_once_asks_for_a_token_and_redirects_to_the_payment_page() {
        with_env(
            [
                ("MULTIPAY_TARA_SERVICE_ID", "63"),
                ("MULTIPAY_TARA_GROUP", "books"),
                ("MULTIPAY_TARA_GROUP_TITLE", "Books"),
            ]
            .into_iter()
            .chain(env())
            .collect::<Vec<_>>(),
            || async {
                let http = gateway(|fake| fake);
                let tara = tara().await;

                let purchase = Driver::purchase(&tara, &invoice()).await.unwrap();
                let in_rials = Driver::purchase(
                    &tara,
                    &Invoice::new()
                        .amount(Money::from_minor(12_500, Currency::Irr))
                        .detail("taraInvoiceItemList", json!([{ "fee": 12_500 }])),
                )
                .await
                .unwrap();

                assert_eq!(
                    purchase.action,
                    PaymentAction::Redirect(
                        "https://pay.tara360.ir/pay/api/ipgPurchase?token=payment-token&username=merchant"
                            .to_owned()
                    )
                );
                assert_eq!(purchase.transaction_id, "payment-token");

                assert_eq!(
                    sent(&http, OAUTH_URL),
                    json!({ "username": "merchant", "password": "secret-1" })
                );
                let token = sent(&http, TOKEN_URL);
                assert_eq!(token["amount"], 12_500, "tomans become rials");
                assert_eq!(token["mobile"], "09121234567");
                assert_eq!(token["ip"], "203.0.113.7");
                assert_eq!(token["orderId"], "order-41");
                assert_eq!(token["callBackUrl"], "https://shop.test/callback");
                assert_eq!(token["vat"], "9");
                assert_eq!(token["additionalData"], "Oder number #order-41");
                assert_eq!(
                    token["serviceAmountList"],
                    json!([{ "serviceId": 63, "amount": 12_500 }])
                );
                assert_eq!(
                    token["taraInvoiceItemList"],
                    json!([{ "title": "Book", "fee": 12_500, "quantity": 1, "group": "books", "groupTitle": "Books" }])
                );
                http.assert_sent(|request| {
                    request.url() == TOKEN_URL
                        && request.header("authorization") == Some("Bearer oauth-token")
                });

                assert_eq!(in_rials.transaction_id, "payment-token");
                assert_eq!(
                    http.sent()
                        .iter()
                        .filter(|request| request.url() == OAUTH_URL)
                        .count(),
                    1,
                    "the OAuth token is kept across purchases"
                );
            },
        )
        .await;
    }

    #[tokio::test]
    async fn a_line_without_a_group_and_a_service_without_settings_get_the_defaults() {
        with_env(env(), || async {
            let http = gateway(|fake| fake);
            let invoice = Invoice::new()
                .amount(Money::from_minor(100, Currency::Irr))
                .detail(
                    "serviceAmountList",
                    json!([{ "serviceId": 7, "amount": 100 }]),
                )
                .detail(
                    "taraInvoiceItemList",
                    json!([
                        { "fee": 100, "group": "own" },
                        { "fee": 50 },
                        { "fee": 25, "group": null, "groupTitle": null }
                    ]),
                );
            let purchase = Driver::purchase(&tara().await, &invoice).await.unwrap();

            assert_eq!(purchase.transaction_id, "payment-token");
            let token = sent(&http, TOKEN_URL);
            assert_eq!(
                token["serviceAmountList"],
                json!([{ "serviceId": 7, "amount": 100 }]),
                "the invoice's own list is sent as it is"
            );
            assert_eq!(
                token["taraInvoiceItemList"],
                json!([
                    { "fee": 100, "group": "own", "groupTitle": DEFAULT_GROUP_TITLE },
                    { "fee": 50, "group": DEFAULT_GROUP, "groupTitle": DEFAULT_GROUP_TITLE },
                    { "fee": 25, "group": DEFAULT_GROUP, "groupTitle": DEFAULT_GROUP_TITLE },
                ])
            );
            assert!(token["taraInvoiceItemList"][1]["group"].is_i64());
            assert_eq!(token["mobile"], Value::Null);
            assert_eq!(token["vat"], "");
            assert_eq!(token["ip"], "UNKNOWN");
            let order = token["orderId"].as_str().unwrap();
            assert!(uuid::Uuid::parse_str(order).is_ok(), "{order}");
        })
        .await;
    }

    #[tokio::test]
    async fn a_fractional_line_fee_is_truncated_before_tomans_become_rials() {
        with_env(env(), || async {
            let http = gateway(|fake| fake);
            let invoice = Invoice::new()
                .amount(Money::from_minor(1_250, Currency::Irt))
                .detail(
                    "taraInvoiceItemList",
                    json!([{ "fee": 4166.6667, "groupTitle": "Books" }]),
                )
                .detail("vat", 9);
            Driver::purchase(&tara().await, &invoice).await.unwrap();

            let token = sent(&http, TOKEN_URL);
            assert_eq!(
                token["taraInvoiceItemList"][0]["fee"], 41_660,
                "PHP casts the fee to an integer before multiplying by ten"
            );
            assert_eq!(token["vat"], 9, "a numeric vat keeps its type");
        })
        .await;
    }

    #[tokio::test]
    async fn a_stale_access_token_signs_in_again_once() {
        with_env(env(), || async {
            let http = client::fake()
                .with(OAUTH_URL, json!({ "accessToken": "oauth-token" }))
                .with(
                    TOKEN_URL,
                    client::sequence()
                        .push(401)
                        .push(json!({ "result": 0, "token": "payment-token" })),
                );
            let purchase = Driver::purchase(&tara().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "payment-token");
            assert_eq!(
                http.sent()
                    .iter()
                    .filter(|request| request.url() == OAUTH_URL)
                    .count(),
                2,
                "the rejected token is dropped and a fresh one fetched"
            );
            assert_eq!(
                http.sent()
                    .iter()
                    .filter(|request| request.url() == TOKEN_URL)
                    .count(),
                2
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_refused_purchase_and_an_invoice_without_lines_fail() {
        with_env(env(), || async {
            let _http = gateway(|fake| {
                fake.with(
                    TOKEN_URL,
                    json!({ "result": 417, "description": "card 5022291044561569 was declined" }),
                )
            });
            let refused = Driver::purchase(&tara().await, &invoice())
                .await
                .unwrap_err();
            let no_lines = Driver::purchase(
                &tara().await,
                &Invoice::new().amount(Money::from_minor(1_000, Currency::Irr)),
            )
            .await
            .unwrap_err();

            assert_eq!(refused.kind(), ErrorKind::Refused);
            assert_eq!(refused.provider_code(), Some("417"));
            assert_eq!(refused.message(), "card 502229…1569 was declined");
            assert_eq!(refused.gateway(), Some("tara"));
            assert_eq!(no_lines.kind(), ErrorKind::Validation);
            assert_eq!(no_lines.stage(), Stage::Purchase);
        })
        .await;
    }

    #[tokio::test]
    async fn a_failed_token_request_is_transient_and_never_uncertain() {
        for answered in [false, true] {
            with_env(env(), || async {
                let http = gateway(|fake| {
                    let refused = client::response()
                        .status(500)
                        .json(json!({ "description": "down" }));

                    fake.with(
                        OAUTH_URL,
                        if answered {
                            refused.into()
                        } else {
                            client::failed_connection()
                        },
                    )
                });
                let error = Driver::purchase(&tara().await, &invoice())
                    .await
                    .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Transient, "{error}");
                assert!(!error.is_uncertain());
                assert_eq!(error.stage(), Stage::Purchase);
                assert_eq!(error.gateway(), Some("tara"));
                http.assert_not_sent(|request| request.url() == TOKEN_URL);
            })
            .await;
        }
    }

    #[tokio::test]
    async fn a_failed_purchase_connection_is_transient_not_uncertain() {
        with_env(env(), || async {
            let _http = gateway(|fake| fake.with(TOKEN_URL, client::failed_connection()));
            let error = Driver::purchase(&tara().await, &invoice())
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Transient);
            assert!(!error.is_uncertain());
            assert_eq!(error.stage(), Stage::Purchase);
        })
        .await;
    }

    #[tokio::test]
    async fn a_verified_payment_is_a_receipt_and_a_changed_amount_is_refused() {
        with_env(env(), || async {
            let http = gateway(|fake| fake);
            let tara = tara().await;
            let receipt = Driver::verify(
                &tara,
                &VerifyRequest::new(
                    "payment-token",
                    Callback::from_pairs([("token", "payment-token")]),
                )
                .with_invoice(invoice()),
            )
            .await
            .unwrap();
            let mismatch = Driver::verify(
                &tara,
                &VerifyRequest::new("payment-token", Callback::new())
                    .expect(Money::from_minor(9_000, Currency::Irr)),
            )
            .await
            .unwrap_err();

            assert_eq!(receipt.transaction_id, "payment-token");
            assert_eq!(receipt.reference_id.as_deref(), Some("123456"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(12_500, Currency::Irr))
            );
            assert!(receipt.card_pan_masked.is_none() && receipt.paid_at.is_none());
            assert_eq!(receipt.get_detail("response").unwrap()["rrn"], "123456");
            assert_eq!(
                sent(&http, VERIFY_URL),
                json!({ "ip": "203.0.113.7", "token": "payment-token" })
            );

            assert_eq!(mismatch.kind(), ErrorKind::AmountMismatch);
            assert_eq!(mismatch.transaction_id(), Some("payment-token"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_cancelled_buyer_is_told_from_a_refused_payment() {
        with_env(env(), || async {
            let http = gateway(|fake| {
                fake.with(
                    VERIFY_URL,
                    json!({ "result": 512, "description": "not paid" }),
                )
            });
            let tara = tara().await;
            let cancelled = Driver::verify(
                &tara,
                &VerifyRequest::new(
                    "payment-token",
                    Callback::from_pairs([("token", "payment-token"), ("cancel", "true")]),
                ),
            )
            .await
            .unwrap_err();
            let refused = Driver::verify(
                &tara,
                &VerifyRequest::new(
                    "payment-token",
                    Callback::from_pairs([("token", "payment-token")]),
                ),
            )
            .await
            .unwrap_err();

            assert!(cancelled.is_user_cancelled());
            assert_eq!(cancelled.gateway(), Some("tara"));
            assert_eq!(cancelled.transaction_id(), Some("payment-token"));
            assert_eq!(
                http.sent()
                    .iter()
                    .filter(|request| request.url() == VERIFY_URL)
                    .count(),
                1,
                "a cancelled buyer costs no request to the gateway"
            );

            assert_eq!(refused.kind(), ErrorKind::Refused);
            assert_eq!(refused.provider_code(), Some("512"));
            assert_eq!(refused.message(), "not paid");
            assert_eq!(refused.stage(), Stage::Verify);
            assert_eq!(refused.transaction_id(), Some("payment-token"));
        })
        .await;
    }

    #[tokio::test]
    async fn an_unanswered_verify_leaves_the_outcome_unknown() {
        for answered in [false, true] {
            with_env(env(), || async {
                let _http = gateway(|fake| {
                    fake.with(
                        VERIFY_URL,
                        if answered {
                            client::response()
                                .status(500)
                                .json(json!({ "description": "down" }))
                                .into()
                        } else {
                            client::failed_connection()
                        },
                    )
                });
                let error = Driver::verify(
                    &tara().await,
                    &VerifyRequest::new("payment-token", Callback::new()),
                )
                .await
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Uncertain, "{error}");
                assert_eq!(error.stage(), Stage::Verify);
                assert_eq!(error.gateway(), Some("tara"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn an_inquiry_maps_the_gateway_state() {
        with_env(env(), || async {
            let http = gateway(|fake| fake);
            let status = tara().await.status("payment-token").await.unwrap();

            assert_eq!(status.transaction_id, "payment-token");
            assert_eq!(status.status, PaymentStatus::Paid);
            assert_eq!(status.provider_status.as_deref(), Some("PAID"));
            assert_eq!(
                status.amount,
                Some(Money::from_minor(12_500, Currency::Irr))
            );
            assert_eq!(
                sent(&http, INQUIRY_URL),
                json!({ "ip": "UNKNOWN", "token": "payment-token" })
            );
            http.assert_sent(|request| {
                request.url() == INQUIRY_URL
                    && request.header("authorization") == Some("Bearer oauth-token")
            });
        })
        .await;

        with_env(env(), || async {
            let _http = gateway(|fake| {
                fake.with(
                    INQUIRY_URL,
                    json!({ "trackPurchaseList": { "result": 9, "description": "unknown token" } }),
                )
            });
            let refused = tara().await.status("payment-token").await.unwrap_err();

            assert_eq!(refused.kind(), ErrorKind::Refused);
            assert_eq!(refused.provider_code(), Some("9"));
            assert_eq!(refused.transaction_id(), Some("payment-token"));
        })
        .await;

        with_env(env(), || async {
            let _http = gateway(|fake| fake.with(INQUIRY_URL, client::failed_connection()));
            let error = tara().await.status("payment-token").await.unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Transient);
            assert_eq!(error.stage(), Stage::Status);
        })
        .await;

        for (word, expected) in [
            ("CANCELLED_BY_USER", PaymentStatus::Cancelled),
            ("reversed", PaymentStatus::Reversed),
            ("refunded", PaymentStatus::Refunded),
            ("settled", PaymentStatus::Settled),
            ("NOK", PaymentStatus::Failed),
            ("successful", PaymentStatus::Paid),
            ("pending", PaymentStatus::Pending),
            ("weird", PaymentStatus::Unknown),
        ] {
            assert_eq!(
                payment_status(&json!({ "status": word })).0,
                expected,
                "{word}"
            );
        }
        assert_eq!(
            payment_status(&json!({ "result": 0 })),
            (PaymentStatus::Unknown, None)
        );
    }

    #[tokio::test]
    async fn the_callback_token_is_the_transaction_id() {
        with_env(env(), || async {
            let tara = tara().await;
            let found = Driver::extract_transaction_id(
                &tara,
                &Callback::from_pairs([("Token", "payment-token")]),
            );
            let missing =
                Driver::extract_transaction_id(&tara, &Callback::from_pairs([("cancel", "true")]))
                    .unwrap_err();

            assert_eq!(found.unwrap(), "payment-token");
            assert_eq!(missing.kind(), ErrorKind::Validation);
            assert_eq!(missing.stage(), Stage::Callback);
            assert_eq!(missing.gateway(), Some("tara"));
        })
        .await;
    }

    #[tokio::test]
    async fn missing_settings_name_their_variable() {
        for (unset, variable) in [
            ("MULTIPAY_TARA_USERNAME", "MULTIPAY_TARA_USERNAME"),
            ("MULTIPAY_TARA_PASSWORD", "MULTIPAY_TARA_PASSWORD"),
        ] {
            with_env(
                env()
                    .into_iter()
                    .filter(|(name, _)| *name != unset)
                    .collect::<Vec<_>>(),
                || async {
                    let error = Tara::new(
                        laravel::config().section::<TaraConfig>().clone(),
                        &settings(),
                    )
                    .unwrap_err();

                    assert_eq!(error.kind(), ErrorKind::Config);
                    assert!(error.message().contains(variable), "{error}");
                },
            )
            .await;
        }

        with_env(
            env()
                .into_iter()
                .filter(|(name, _)| *name != "MULTIPAY_TARA_CALLBACK_URL")
                .collect::<Vec<_>>(),
            || async {
                let _http = gateway(|fake| fake);
                let error = Driver::purchase(
                    &tara().await,
                    &Invoice::new().amount(Money::from_minor(1_000, Currency::Irr)),
                )
                .await
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config);
                assert!(
                    error.message().contains("MULTIPAY_TARA_CALLBACK_URL"),
                    "{error}"
                );
            },
        )
        .await;
    }
}
