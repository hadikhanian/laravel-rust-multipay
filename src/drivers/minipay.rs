//! The `minipay` gateway driver: a buy-now-pay-later wallet that pays from credit the buyer
//! holds with Minipay.
//!
//! It does what Shetabit Multipay's `minipay` driver does, in the order the PHP does it: a payment
//! token is asked for at purchase, then verified and confirmed in two calls once the buyer returns,
//! so the wallet's money moves only when the application confirms.

use std::borrow::Cow;
use std::fmt;
use std::time::Duration;

use serde_json::{Value, json};

use crate::config::{MinipayConfig, Settings};
use crate::drivers::support::{self, Stakes};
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

/// Minipay's production API, which [`MinipayConfig::api_url`] overrides.
const DEFAULT_API_URL: &str = "https://v1.minipay.me/cpg/v1";
const TOKEN_VAR: &str = "MULTIPAY_MINIPAY_API_TOKEN";
const API_URL_VAR: &str = "MULTIPAY_MINIPAY_API_URL";
const CALLBACK_VAR: &str = "MULTIPAY_MINIPAY_CALLBACK_URL";

/// The state the gateway's callback carries when the buyer paid.
const PAID_STATE: &str = "100";

/// The `minipay` gateway.
pub struct Minipay {
    config: MinipayConfig,
    api_token: Secret,
    api_url: String,
    timeout: Duration,
}

impl Minipay {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "minipay";

    /// Build the driver from the application's settings, without asking the gateway anything.
    ///
    /// # Errors
    ///
    /// Returns an [`ErrorKind::Config`] error naming the variable when the
    /// API token, the callback address or the API address can't be used.
    pub fn new(config: MinipayConfig, settings: &Settings) -> Result<Self> {
        let api_token = config
            .api_token
            .clone()
            .filter(|token| !token.is_empty())
            .ok_or_else(|| gateway(Error::config(format!("`{TOKEN_VAR}` is unset"))))?;
        support::callback(
            &Invoice::new(),
            config.callback_url.as_deref(),
            Self::NAME,
            CALLBACK_VAR,
        )?;
        let api_url = crate::config::checked_address(
            config.api_url.as_deref().or(Some(DEFAULT_API_URL)),
            API_URL_VAR,
        )
        .map_err(gateway)?
        .trim_end_matches('/')
        .to_owned();

        Ok(Self {
            config,
            api_token,
            api_url,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The gateway's answer to a `2xx` request: its `content`, or the refusal it described.
    fn content<'a>(
        body: &'a Value,
        stage: Stage,
        transaction_id: Option<&str>,
    ) -> Result<&'a Value> {
        if support::flag_of(body, &["success"]) == Some(true) {
            return Ok(&body["content"]);
        }

        let message = support::text_of(&body["meta"], &["Message"])
            .or_else(|| support::text_of(body, &["Message"]))
            .unwrap_or(Cow::Borrowed("the gateway refused the request"));

        Err(refusal(
            stage,
            transaction_id,
            support::text_of(&body["meta"], &["Code"])
                .or_else(|| support::text_of(body, &["Code"]))
                .map(Cow::into_owned),
            &message,
        ))
    }

    /// Send a JSON request with the gateway's bearer token and read its JSON answer.
    async fn post(
        &self,
        stage: Stage,
        stakes: Stakes,
        path: &str,
        body: &Value,
        transaction_id: Option<&str>,
    ) -> Result<Value> {
        let request = http::client()
            .post(format!("{}{path}", self.api_url))
            .header(
                "Authorization",
                format!("Bearer {}", self.api_token.expose()),
            )
            .header("Accept", "application/json")
            .json(body)
            .timeout(self.timeout);

        support::json_request(Self::NAME, stage, stakes, request)
            .await
            .map_err(|error| match transaction_id {
                Some(id) => error.with_transaction_id(id),
                None => error,
            })
    }
}

impl Driver for Minipay {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("payment_token")
            .filter(|token| !token.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `payment_token`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let amount = invoice
                .check()
                .and_then(|total| total.to_rial())
                .map_err(gateway)?
                .minor();
            let callback_url = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                CALLBACK_VAR,
            )?;

            let mut body = json!({ "amount": amount, "callback_url": callback_url });
            let mobile = ["mobile", "cellphone", "phone"]
                .iter()
                .find_map(|name| invoice.get_detail(name).filter(|value| !value.is_null()))
                .and_then(support::text)
                .map(|mobile| {
                    // Keep the digits only, in the local form the wallet asks for.
                    let digits: String = mobile.chars().filter(char::is_ascii_digit).collect();
                    if digits.len() == 10 {
                        format!("0{digits}")
                    } else {
                        digits
                    }
                });
            if let Some(mobile) = mobile {
                body["mobile"] = json!(mobile);
            }
            if let Some(order) = &invoice.transaction_id {
                body["merchant_order_id"] = json!(order);
            }
            if let Some(details) = invoice
                .get_detail("details")
                .filter(|value| !value.is_null())
            {
                body["details"] = match details {
                    Value::String(text) => json!(text),
                    other => json!(other.to_string()),
                };
            }

            let answer = self
                .post(
                    Stage::Purchase,
                    Stakes::MovesNothing,
                    "/request_payment_token",
                    &body,
                    None,
                )
                .await?;
            let content = Self::content(&answer, Stage::Purchase, None)?;

            let token = support::text_of(content, &["payment_token"])
                .filter(|token| !token.is_empty())
                .map(Cow::into_owned)
                .ok_or_else(|| {
                    refusal(
                        Stage::Purchase,
                        None,
                        None,
                        "the gateway issued no payment token",
                    )
                })?;
            let payment_url = support::text_of(content, &["payment_url"])
                .map(Cow::into_owned)
                .filter(|url| http::url_with_query(url, &[]).is_ok())
                .ok_or_else(|| {
                    Error::validation(
                        Stage::Purchase,
                        "the gateway's payment page address starts with `http://` or `https://`",
                    )
                    .with_gateway(Self::NAME)
                })?;

            Ok(PurchaseResult {
                transaction_id: token.clone(),
                action: PaymentAction::PostForm {
                    url: payment_url,
                    fields: vec![("payment_token".to_owned(), token)],
                    cancel_url: None,
                },
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let transaction_id = request.transaction_id.as_str();
            let callback = &request.callback;

            if callback.flagged("cancel") {
                return Err(cancelled(transaction_id));
            }

            // The callback's state only sorts the obvious outcomes out: what the wallet says
            // below is what counts.
            match callback.get("state").filter(|state| !state.is_empty()) {
                Some(PAID_STATE) => {}
                Some(state)
                    if state.eq_ignore_ascii_case("cancelled")
                        || state.eq_ignore_ascii_case("canceled") =>
                {
                    return Err(cancelled(transaction_id));
                }
                Some(state) => {
                    return Err(refusal(
                        Stage::Verify,
                        Some(transaction_id),
                        Some(state.to_owned()),
                        callback
                            .get("msg")
                            .unwrap_or("the gateway says the payment failed"),
                    ));
                }
                None => {
                    return Err(refusal(
                        Stage::Verify,
                        Some(transaction_id),
                        None,
                        callback
                            .get("msg")
                            .unwrap_or("the callback carries no payment state"),
                    ));
                }
            }

            let receipt_number = callback
                .get("reciept_number")
                .filter(|number| !number.is_empty())
                .ok_or_else(|| {
                    Error::validation(Stage::Callback, "the callback names no `reciept_number`")
                        .with_gateway(Self::NAME)
                        .with_transaction_id(transaction_id)
                })?;
            if transaction_id.is_empty() {
                return Err(Error::validation(
                    Stage::Callback,
                    "the callback names no `payment_token`",
                )
                .with_gateway(Self::NAME));
            }
            if callback
                .get("payment_token")
                .is_some_and(|token| token != transaction_id)
            {
                return Err(Error::validation(
                    Stage::Callback,
                    "the callback names another payment",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(transaction_id));
            }

            let body = json!({ "payment_token": transaction_id, "reciept_number": receipt_number });
            let answer = self
                .post(
                    Stage::Verify,
                    Stakes::MovesMoney,
                    "/verify_transaction",
                    &body,
                    Some(transaction_id),
                )
                .await?;
            let content = Self::content(&answer, Stage::Verify, Some(transaction_id))?;

            let refused =
                |message: &str| refusal(Stage::Verify, Some(transaction_id), None, message);
            if support::flag_of(content, &["Status"]) != Some(true) {
                return Err(refused("the wallet didn't confirm this payment"));
            }
            let credit = support::integer_of(content, &["CreditAmount"]).unwrap_or(0);
            if credit <= 0 {
                return Err(refused("the wallet's credit for this payment isn't valid"));
            }
            let cash = support::integer_of(content, &["CashAmount"]).unwrap_or(0);
            if cash > 0 {
                return Err(refused("the wallet's credit doesn't cover this payment"));
            }
            let paid_rial = support::integer_of(content, &["Amount"])
                .filter(|amount| *amount > 0)
                .ok_or_else(|| refused("the wallet says nothing was paid"))?;
            let amount = support::paid(Self::NAME, request, Some(paid_rial))?;

            let confirmed = self
                .post(
                    Stage::Verify,
                    Stakes::MovesMoney,
                    "/confirm_transaction",
                    &body,
                    Some(transaction_id),
                )
                .await?;
            let confirmed = Self::content(&confirmed, Stage::Verify, Some(transaction_id))?;
            let trace = support::field(confirmed, &["ConfirmTransactionNumber"])
                .filter(|value| {
                    support::text(value).is_some_and(|trace| !trace.is_empty() && trace != "0")
                })
                .cloned()
                .ok_or_else(|| refused("the wallet confirmed no transaction number"))?;

            let mut receipt = Receipt::new(transaction_id);
            receipt.reference_id = Some(receipt_number.to_owned());
            receipt.amount = amount;
            let details = [
                ("payment_token".to_owned(), json!(transaction_id)),
                ("traceNo".to_owned(), trace),
                ("amount".to_owned(), json!(paid_rial)),
                ("credit_amount".to_owned(), json!(credit)),
                ("cash_amount".to_owned(), json!(cash)),
                (
                    "merchant_order_id".to_owned(),
                    support::field(content, &["MerchantOrderID"])
                        .cloned()
                        .unwrap_or(Value::Null),
                ),
            ];
            receipt.details.extend(details);

            Ok(receipt)
        })
    }

    fn status<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<StatusResult>> {
        Box::pin(async move {
            // The gateway reads a payment by its token and its receipt number, which the
            // callback alone carries, so the application passes both as `token:receipt`.
            let (token, receipt_number) = transaction_id.split_once(':').ok_or_else(|| {
                Error::validation(
                    Stage::Status,
                    "`minipay` reads a payment by `payment_token:reciept_number`",
                )
                .with_gateway(Self::NAME)
            })?;
            if token.is_empty() || receipt_number.is_empty() {
                return Err(Error::validation(
                    Stage::Status,
                    "`minipay` reads a payment by `payment_token:reciept_number`",
                )
                .with_gateway(Self::NAME));
            }
            let body = json!({ "payment_token": token, "reciept_number": receipt_number });
            let answer = self
                .post(
                    Stage::Status,
                    Stakes::MovesNothing,
                    "/get_transaction",
                    &body,
                    Some(transaction_id),
                )
                .await?;
            let content = Self::content(&answer, Stage::Status, Some(transaction_id))?;

            let provider_status =
                support::text_of(content, &["Status", "State"]).map(Cow::into_owned);

            Ok(StatusResult {
                transaction_id: transaction_id.to_owned(),
                status: payment_status(provider_status.as_deref()),
                provider_status,
                amount: support::integer_of(content, &["Amount"])
                    .map(|rial| Money::from_minor(rial, Currency::Irr)),
            })
        })
    }
}

/// Add the gateway's name to an error that came from somewhere shared.
fn gateway(error: Error) -> Error {
    error.with_gateway(Minipay::NAME)
}

/// A refusal the gateway described in its own words.
fn refusal(
    stage: Stage,
    transaction_id: Option<&str>,
    code: Option<String>,
    message: &str,
) -> Error {
    let error =
        Error::new(ErrorKind::Refused, stage, http::summarize(message)).with_gateway(Minipay::NAME);

    match (code, transaction_id) {
        (Some(code), Some(id)) => error.with_provider_code(code).with_transaction_id(id),
        (Some(code), None) => error.with_provider_code(code),
        (None, Some(id)) => error.with_transaction_id(id),
        (None, None) => error,
    }
}

/// The buyer left the gateway without paying.
fn cancelled(transaction_id: &str) -> Error {
    Error::new(
        ErrorKind::UserCancelled,
        Stage::Verify,
        "the payment was cancelled",
    )
    .with_gateway(Minipay::NAME)
    .with_transaction_id(transaction_id)
}

/// The gateway's own word for a payment's state, as this crate names it.
fn payment_status(provider_status: Option<&str>) -> PaymentStatus {
    match provider_status
        .map(|status| status.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("pending" | "created" | "new" | "initiated") => PaymentStatus::Pending,
        Some("paid" | "approved" | "success" | "successful" | PAID_STATE | "true") => {
            PaymentStatus::Paid
        }
        Some("confirmed" | "verified" | "completed" | "settled") => PaymentStatus::Verified,
        Some("cancelled" | "canceled") => PaymentStatus::Cancelled,
        Some("refunded") => PaymentStatus::Refunded,
        Some("reversed") => PaymentStatus::Reversed,
        Some("failed" | "rejected" | "error") => PaymentStatus::Failed,
        _ => PaymentStatus::Unknown,
    }
}

impl fmt::Debug for Minipay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Minipay")
            .field("api_url", &self.api_url)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::testing::{settings, with_env};
    use laravel::http::client;

    const API: &str = "https://v1.minipay.me/cpg/v1";
    const CALLBACK: &str = "https://shop.test/callback";

    fn invoice(currency: Currency, minor: i64) -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(minor, currency))
            .transaction_id("order-7")
            .detail("mobile", "09121234567")
            .detail("details", json!({ "cart": 41 }))
    }

    fn minipay() -> Minipay {
        Minipay::new(
            laravel::config().section::<MinipayConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn token_answer(url: &str) -> client::FakeResponse {
        client::response().json(json!({
            "success": true,
            "content": { "payment_token": "tok-1", "payment_url": url }
        }))
    }

    fn paid_answer() -> serde_json::Value {
        json!({
            "success": true,
            "content": {
                "status": true,
                "CreditAmount": 12_500,
                "CashAmount": 0,
                "Amount": 12_500,
                "MerchantOrderID": "order-7",
            }
        })
    }

    fn confirm_answer() -> serde_json::Value {
        json!({ "success": true, "content": { "ConfirmTransactionNumber": "CN-9" } })
    }

    fn callback(state: Option<&str>) -> Callback {
        let mut pairs = vec![
            ("payment_token".to_owned(), "tok-1".to_owned()),
            ("reciept_number".to_owned(), "R-1".to_owned()),
        ];
        if let Some(state) = state {
            pairs.push(("state".to_owned(), state.to_owned()));
        }
        Callback::from_pairs(pairs)
    }

    #[tokio::test]
    async fn a_purchase_asks_for_a_token_in_rials_and_posts_it_to_the_payment_page() {
        with_env(
            vec![
                ("MULTIPAY_MINIPAY_API_TOKEN", "t"),
                ("MULTIPAY_MINIPAY_CALLBACK_URL", CALLBACK),
            ],
            || async {
                let http = client::fake().with(
                    "*/request_payment_token",
                    token_answer("https://pay.minipay.test/pay"),
                );
                let driver = minipay();

                let purchase = Driver::purchase(&driver, &invoice(Currency::Irr, 12_500))
                    .await
                    .unwrap();

                let PaymentAction::PostForm {
                    url,
                    fields,
                    cancel_url,
                } = purchase.action
                else {
                    panic!("minipay posts the token to its payment page")
                };
                assert_eq!(purchase.transaction_id, "tok-1");
                assert_eq!(url, "https://pay.minipay.test/pay");
                assert_eq!(fields, [("payment_token".to_owned(), "tok-1".to_owned())]);
                assert_eq!(cancel_url, None);

                Driver::purchase(&driver, &invoice(Currency::Irt, 1_250))
                    .await
                    .unwrap();
                let bodies: Vec<Value> = http
                    .sent()
                    .iter()
                    .map(|request| request.json::<Value>().unwrap())
                    .collect();

                assert_eq!(
                    bodies[0],
                    json!({
                        "amount": 12_500,
                        "callback_url": CALLBACK,
                        "mobile": "09121234567",
                        "merchant_order_id": "order-7",
                        "details": "{\"cart\":41}",
                    })
                );
                assert_eq!(bodies[1]["amount"], 12_500, "tomans become rials");
                http.assert_sent(|request| {
                    request.url() == format!("{API}/request_payment_token")
                        && request.header("authorization") == Some("Bearer t")
                        && request.header("accept") == Some("application/json")
                });
            },
        )
        .await;
    }

    #[tokio::test]
    async fn the_mobile_number_is_digits_in_local_form_and_null_details_are_omitted() {
        for (given, expected) in [
            ("09121234567", "09121234567"),
            ("9121234567", "09121234567"),
            ("+98 912 123 4567", "989121234567"),
        ] {
            with_env(
                vec![
                    ("MULTIPAY_MINIPAY_API_TOKEN", "t"),
                    ("MULTIPAY_MINIPAY_CALLBACK_URL", CALLBACK),
                ],
                || async {
                    let http = client::fake()
                        .with("minipay.me/*", token_answer("https://pay.minipay.test/pay"));
                    let invoice = Invoice::new()
                        .amount(Money::from_minor(1_000, Currency::Irr))
                        .detail("mobile", given)
                        .detail("details", Value::Null);
                    Driver::purchase(&minipay(), &invoice).await.unwrap();
                    let body = http.sent()[0].json::<Value>().unwrap();

                    assert_eq!(body["mobile"], expected, "{given}");
                    assert!(
                        !body.as_object().unwrap().contains_key("details"),
                        "a null detail is left out"
                    );
                },
            )
            .await;
        }
    }

    #[tokio::test]
    async fn a_refused_or_unreachable_purchase_is_not_uncertain() {
        with_env(
            vec![
                ("MULTIPAY_MINIPAY_API_TOKEN", "t"),
                ("MULTIPAY_MINIPAY_CALLBACK_URL", CALLBACK),
            ],
            || async {
                let http = client::fake()
                    .with("*/request_payment_token", client::response().json(json!({
                        "success": false, "message": "bad", "meta": { "code": 42, "message": "wallet is off" }
                    })));
                let refused = Driver::purchase(&minipay(), &invoice(Currency::Irr, 12_500)).await.unwrap_err();

                assert_eq!(refused.kind(), ErrorKind::Refused);
                assert_eq!(refused.provider_code(), Some("42"));
                assert_eq!(refused.message(), "wallet is off");
                assert_eq!(refused.gateway(), Some("minipay"));
                drop(http);

                let http = client::fake()
                    .with("minipay.me/*", client::failed_connection());
                let down = Driver::purchase(&minipay(), &invoice(Currency::Irr, 12_500)).await.unwrap_err();

                assert_eq!(down.kind(), ErrorKind::Transient);
                drop(http);

                let http = client::fake()
                    .with("minipay.me/*", token_answer("javascript:alert(1)"));
                let unsafe_url = Driver::purchase(&minipay(), &invoice(Currency::Irr, 12_500)).await.unwrap_err();

                assert_eq!(unsafe_url.kind(), ErrorKind::Validation);
                assert_eq!(unsafe_url.stage(), Stage::Purchase);
                drop(http);

                let no_mobile = Invoice::new().amount(Money::from_minor(12_500, Currency::Irr));
                let http = client::fake().with("minipay.me/*", token_answer("https://pay.minipay.test/pay"));
                let body = Driver::purchase(&minipay(), &no_mobile).await.unwrap();
                assert_eq!(body.transaction_id, "tok-1");
                assert!(!http.sent()[0].json::<Value>().unwrap().as_object().unwrap().contains_key("mobile"));
            },
        )
        .await;
    }

    #[tokio::test]
    async fn a_payment_is_verified_then_confirmed_before_it_is_trusted() {
        with_env(
            vec![
                ("MULTIPAY_MINIPAY_API_TOKEN", "t"),
                ("MULTIPAY_MINIPAY_CALLBACK_URL", CALLBACK),
            ],
            || async {
                let http = client::fake()
                    .with(
                        "*/verify_transaction",
                        client::response().json(paid_answer()),
                    )
                    .with(
                        "*/confirm_transaction",
                        client::response().json(confirm_answer()),
                    );
                let driver = minipay();
                let request = VerifyRequest::new("tok-1", callback(Some("100")))
                    .expect(Money::from_minor(12_500, Currency::Irr));

                let receipt = Driver::verify(&driver, &request).await.unwrap();

                assert_eq!(receipt.transaction_id, "tok-1");
                assert_eq!(receipt.reference_id.as_deref(), Some("R-1"));
                assert_eq!(
                    receipt.amount,
                    Some(Money::from_minor(12_500, Currency::Irr))
                );
                assert_eq!(receipt.get_detail("payment_token"), Some(&json!("tok-1")));
                assert_eq!(receipt.get_detail("traceNo"), Some(&json!("CN-9")));
                assert_eq!(receipt.get_detail("amount"), Some(&json!(12_500)));
                assert_eq!(receipt.get_detail("credit_amount"), Some(&json!(12_500)));
                assert_eq!(receipt.get_detail("cash_amount"), Some(&json!(0)));
                assert_eq!(
                    receipt.get_detail("merchant_order_id"),
                    Some(&json!("order-7"))
                );

                http.assert_sent_count(2);
                for request in http.sent() {
                    assert_eq!(
                        request.json::<Value>().unwrap(),
                        json!({
                            "payment_token": "tok-1", "reciept_number": "R-1"
                        })
                    );
                }
                assert_eq!(http.sent()[0].url(), format!("{API}/verify_transaction"));
                assert_eq!(http.sent()[1].url(), format!("{API}/confirm_transaction"));

                let toman_request = VerifyRequest::new("tok-1", callback(Some("100")))
                    .with_invoice(Invoice::new().amount(Money::from_minor(1_250, Currency::Irt)));
                assert_eq!(
                    Driver::verify(&driver, &toman_request)
                        .await
                        .unwrap()
                        .amount
                        .unwrap()
                        .minor(),
                    12_500
                );
            },
        )
        .await;
    }

    #[tokio::test]
    async fn a_cancel_flag_stops_before_the_state_and_a_numeric_merchant_order_keeps_its_type() {
        with_env(
            vec![
                ("MULTIPAY_MINIPAY_API_TOKEN", "t"),
                ("MULTIPAY_MINIPAY_CALLBACK_URL", CALLBACK),
            ],
            || async {
                let http = client::fake()
                    .with(
                        "*/verify_transaction",
                        client::response().json(json!({
                            "success": true,
                            "content": {
                                "status": true,
                                "CreditAmount": 12_500,
                                "CashAmount": 0,
                                "Amount": 12_500,
                                "MerchantOrderID": 41,
                            }
                        })),
                    )
                    .with(
                        "*/confirm_transaction",
                        client::response().json(confirm_answer()),
                    );
                let driver = minipay();
                let cancelled = Driver::verify(
                    &driver,
                    &VerifyRequest::new(
                        "tok-1",
                        Callback::from_pairs([
                            ("payment_token", "tok-1"),
                            ("reciept_number", "R-1"),
                            ("state", "100"),
                            ("cancel", "true"),
                        ]),
                    ),
                )
                .await
                .unwrap_err();

                assert!(cancelled.is_user_cancelled());
                http.assert_nothing_sent();

                let receipt =
                    Driver::verify(&driver, &VerifyRequest::new("tok-1", callback(Some("100"))))
                        .await
                        .unwrap();
                assert_eq!(
                    receipt.get_detail("merchant_order_id"),
                    Some(&json!(41)),
                    "the wallet's numeric order id keeps its type"
                );
            },
        )
        .await;
    }

    #[tokio::test]
    async fn a_payment_the_wallet_didnt_pay_is_refused_with_its_code() {
        with_env(
            vec![
                ("MULTIPAY_MINIPAY_API_TOKEN", "t"),
                ("MULTIPAY_MINIPAY_CALLBACK_URL", CALLBACK),
            ],
            || async {
                let http = client::fake()
                    .with(
                        "*/verify_transaction",
                        client::response().json(paid_answer()),
                    )
                    .with(
                        "*/confirm_transaction",
                        client::response().json(confirm_answer()),
                    );
                let driver = minipay();
                let refused = |callback: Callback| VerifyRequest::new("tok-1", callback);

                let declined = Driver::verify(&driver, &refused(callback(Some("101"))))
                    .await
                    .unwrap_err();
                assert_eq!(declined.kind(), ErrorKind::Refused);
                assert_eq!(declined.provider_code(), Some("101"));
                assert_eq!(declined.transaction_id(), Some("tok-1"));

                let cancelled = Driver::verify(&driver, &refused(callback(Some("cancelled"))))
                    .await
                    .unwrap_err();
                assert!(cancelled.is_user_cancelled());

                let missing_receipt =
                    Driver::verify(&driver, &refused(Callback::from_pairs([("state", "100")])))
                        .await
                        .unwrap_err();
                assert_eq!(missing_receipt.kind(), ErrorKind::Validation);
                assert_eq!(missing_receipt.stage(), Stage::Callback);

                let other = Callback::from_pairs([
                    ("payment_token", "tok-2"),
                    ("reciept_number", "R-1"),
                    ("state", "100"),
                ]);
                let forged = Driver::verify(&driver, &refused(other)).await.unwrap_err();
                assert_eq!(forged.kind(), ErrorKind::Validation);

                let no_state = Driver::verify(&driver, &refused(callback(None)))
                    .await
                    .unwrap_err();
                assert_eq!(no_state.kind(), ErrorKind::Refused);

                http.assert_nothing_sent();
            },
        )
        .await;

        for (content, kind) in [
            (json!({ "status": false }), ErrorKind::Refused),
            (
                json!({ "status": true, "CreditAmount": 0, "CashAmount": 0, "Amount": 12_500 }),
                ErrorKind::Refused,
            ),
            (
                json!({ "status": true, "CreditAmount": 12_500, "CashAmount": 1, "Amount": 12_500 }),
                ErrorKind::Refused,
            ),
            (
                json!({ "status": true, "CreditAmount": 12_500, "CashAmount": 0, "Amount": 0 }),
                ErrorKind::Refused,
            ),
            (
                json!({ "status": true, "CreditAmount": 12_500, "CashAmount": 0, "Amount": 10_000 }),
                ErrorKind::AmountMismatch,
            ),
        ] {
            with_env(
                vec![
                    ("MULTIPAY_MINIPAY_API_TOKEN", "t"),
                    ("MULTIPAY_MINIPAY_CALLBACK_URL", CALLBACK),
                ],
                || async {
                    let http = client::fake().with(
                        "*/verify_transaction",
                        client::response().json(json!({ "success": true, "content": content })),
                    );
                    let driver = minipay();
                    let request = VerifyRequest::new("tok-1", callback(Some("100")))
                        .expect(Money::from_minor(12_500, Currency::Irr));

                    let error = Driver::verify(&driver, &request).await.unwrap_err();
                    assert_eq!(error.kind(), kind, "{content}");
                    assert_eq!(error.transaction_id(), Some("tok-1"));
                    assert_eq!(error.gateway(), Some("minipay"));
                    http.assert_sent_count(1);
                },
            )
            .await;
        }
    }

    #[tokio::test]
    async fn a_lost_verify_or_confirm_answer_leaves_the_outcome_unknown() {
        with_env(
            vec![
                ("MULTIPAY_MINIPAY_API_TOKEN", "t"),
                ("MULTIPAY_MINIPAY_CALLBACK_URL", CALLBACK),
            ],
            || async {
                let request = VerifyRequest::new("tok-1", callback(Some("100")));
                let http = client::fake().with("minipay.me/*", client::failed_connection());
                let error = Driver::verify(&minipay(), &request).await.unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Uncertain);

                drop(http);
                let http = client::fake().with("minipay.me/*", client::response().status(500));
                let error = Driver::verify(&minipay(), &request).await.unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Uncertain);
                assert_eq!(error.http_status(), Some(500));

                drop(http);
                let http = client::fake()
                    .with(
                        "*/verify_transaction",
                        client::response().json(paid_answer()),
                    )
                    .with("*/confirm_transaction", client::response().status(500));
                let error = Driver::verify(&minipay(), &request).await.unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Uncertain);
                assert_eq!(error.http_status(), Some(500));
                http.assert_sent_count(2);
            },
        )
        .await;
    }

    #[tokio::test]
    async fn a_status_reads_the_gateway_and_maps_its_word() {
        for (word, status) in [
            ("pending", PaymentStatus::Pending),
            ("paid", PaymentStatus::Paid),
            ("confirmed", PaymentStatus::Verified),
            ("cancelled", PaymentStatus::Cancelled),
            ("failed", PaymentStatus::Failed),
            ("refunded", PaymentStatus::Refunded),
            ("reversed", PaymentStatus::Reversed),
            ("whatever", PaymentStatus::Unknown),
        ] {
            with_env(
                vec![
                    ("MULTIPAY_MINIPAY_API_TOKEN", "t"),
                    ("MULTIPAY_MINIPAY_CALLBACK_URL", CALLBACK),
                ],
                || async {
                    let http = client::fake().with(
                        "*/get_transaction",
                        client::response().json(json!({
                            "success": true, "content": { "status": word, "Amount": 12_500 }
                        })),
                    );
                    let driver = minipay();
                    let result = Driver::status(&driver, "tok-1:R-1").await.unwrap();

                    assert_eq!(result.status, status, "{word}");
                    assert_eq!(result.provider_status.as_deref(), Some(word));
                    assert_eq!(
                        result.amount,
                        Some(Money::from_minor(12_500, Currency::Irr))
                    );
                    assert_eq!(result.transaction_id, "tok-1:R-1");
                    http.assert_sent(|request| {
                        request.url() == format!("{API}/get_transaction")
                            && request.json::<Value>().unwrap()
                                == json!({ "payment_token": "tok-1", "reciept_number": "R-1" })
                    });
                },
            )
            .await;
        }

        with_env(
            vec![
                ("MULTIPAY_MINIPAY_API_TOKEN", "t"),
                ("MULTIPAY_MINIPAY_CALLBACK_URL", CALLBACK),
            ],
            || async {
                let http = client::fake().with("minipay.me/*", "unused");
                for id in ["tok-1", ":R-1", "tok-1:"] {
                    let error = Driver::status(&minipay(), id).await.unwrap_err();
                    assert_eq!(error.kind(), ErrorKind::Validation, "{id}");
                }
                http.assert_nothing_sent();
            },
        )
        .await;
    }

    #[tokio::test]
    async fn a_callback_and_the_settings_are_read_or_refused() {
        with_env(
            vec![
                ("MULTIPAY_MINIPAY_API_TOKEN", "t"),
                ("MULTIPAY_MINIPAY_CALLBACK_URL", CALLBACK),
            ],
            || async {
                let driver = minipay();

                assert_eq!(
                    driver
                        .extract_transaction_id(&Callback::from_pairs([("payment_token", "tok-1")]))
                        .unwrap(),
                    "tok-1"
                );
                let missing = driver.extract_transaction_id(&Callback::new()).unwrap_err();
                assert_eq!(missing.kind(), ErrorKind::Validation);
                assert_eq!(missing.stage(), Stage::Callback);
                assert_eq!(missing.gateway(), Some("minipay"));
            },
        )
        .await;

        for (vars, variable) in [
            (
                vec![("MULTIPAY_MINIPAY_CALLBACK_URL", CALLBACK)],
                "MULTIPAY_MINIPAY_API_TOKEN",
            ),
            (
                vec![("MULTIPAY_MINIPAY_API_TOKEN", "t")],
                "MULTIPAY_MINIPAY_CALLBACK_URL",
            ),
            (
                vec![
                    ("MULTIPAY_MINIPAY_API_TOKEN", "t"),
                    ("MULTIPAY_MINIPAY_CALLBACK_URL", CALLBACK),
                    ("MULTIPAY_MINIPAY_API_URL", "minipay.me"),
                ],
                "MULTIPAY_MINIPAY_API_URL",
            ),
        ] {
            with_env(vars, || async {
                let error = Minipay::new(
                    laravel::config().section::<MinipayConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{variable}");
                assert!(error.message().contains(variable), "{}", error.message());
                assert_eq!(error.gateway(), Some("minipay"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn debug_never_shows_the_token() {
        with_env(
            vec![
                ("MULTIPAY_MINIPAY_API_TOKEN", "secret-token-xyz"),
                ("MULTIPAY_MINIPAY_CALLBACK_URL", CALLBACK),
            ],
            || async {
                let printed = format!("{:?}", minipay());

                assert!(printed.contains("api_url"));
                assert!(!printed.contains("secret-token-xyz"), "{printed}");
            },
        )
        .await;
    }
}
