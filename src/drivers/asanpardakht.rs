//! The `asanpardakht` gateway driver: Asan Pardakht's REST payment gateway.
//!
//! It ports what Shetabit Multipay's `Asanpardakht` driver does: a `Token` per purchase read
//! after the gateway's server date (`Time`), a page the browser posts the token to, a transaction
//! result read by the merchant's own invoice id, and then the `Verify` and `Settlement` calls
//! keyed by the gateway's transaction id, with `Reverse` and `Cancel` beside them. Amounts travel
//! in rials. Credentials go in the `usr` and `pwd` headers.
//!
//! The gateway only takes a numeric local invoice id, so a payment's id is the numeric id the
//! purchase sent (the invoice's own id when it is numeric, otherwise a random one), which the
//! callback repeats as the `invoice` query pair. The gateway reports a refusal as its HTTP status,
//! which the error keeps as the provider code.

use std::fmt;
use std::time::Duration;

use serde_json::{Value, json};

use crate::Settings;
use crate::config::AsanpardakhtConfig;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::money::{Currency, Money};
use crate::secret::Secret;
use crate::types::{
    Callback, CancelResult, Invoice, PaymentAction, PaymentStatus, PurchaseResult, Receipt,
    ReverseResult, SettleRequest, SettleResult, StatusResult, VerifyRequest,
};

const CAPABILITIES: &[Capability] = &[
    Capability::Purchase,
    Capability::Verify,
    Capability::Settle,
    Capability::Reverse,
    Capability::Cancel,
    Capability::Status,
];

/// Where the gateway answers its REST calls, as the PHP config's `apiRestPaymentUrl` names it.
const API: &str = "https://ipgrest.asanpardakht.ir/v1";

/// The page the buyer pays on, which the browser posts `RefID` to.
const PAY: &str = "https://asan.shaparak.ir";

/// Asan Pardakht's payment gateway.
pub struct Asanpardakht {
    config: AsanpardakhtConfig,
    timeout: Duration,
}

impl Asanpardakht {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "asanpardakht";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails when a credential, the merchant configuration id or the callback address is
    /// missing, naming the variable that should hold it, and when the merchant id isn't a
    /// number, as every call after the token sends it as one.
    pub fn new(config: AsanpardakhtConfig, settings: &Settings) -> Result<Self> {
        required(config.username.as_deref(), "MULTIPAY_ASANPARDAKHT_USERNAME")?;
        secret(config.password.as_ref(), "MULTIPAY_ASANPARDAKHT_PASSWORD")?;
        let merchant = required(
            config.merchant_config_id.as_deref(),
            "MULTIPAY_ASANPARDAKHT_MERCHANT_CONFIG_ID",
        )?;
        if !digits(merchant) {
            return Err(Error::config(
                "`MULTIPAY_ASANPARDAKHT_MERCHANT_CONFIG_ID` is not a number, and the gateway \
                 names the merchant by a number",
            )
            .with_gateway(Self::NAME));
        }
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_ASANPARDAKHT_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The merchant configuration id, as the calls after the token send it.
    fn merchant(&self) -> u64 {
        self.config
            .merchant_config_id
            .as_deref()
            .and_then(|id| id.parse().ok())
            // `new` refuses an id that isn't a number.
            .unwrap_or(0)
    }

    /// The credentials the gateway takes in the `usr` and `pwd` headers.
    fn signed(
        &self,
        request: laravel::http::client::PendingRequest,
    ) -> laravel::http::client::PendingRequest {
        request
            .header("usr", self.config.username.as_deref().unwrap_or_default())
            .header(
                "pwd",
                self.config
                    .password
                    .as_ref()
                    .map_or("", |secret| secret.expose()),
            )
    }

    /// Send a JSON call with the credentials and read its answer.
    ///
    /// The gateway answers `Verify`, `Settlement`, `Reverse` and `Cancel` with an empty body on
    /// success, which reads as [`Value::Null`].
    async fn call(
        &self,
        stage: Stage,
        stakes: Stakes,
        path: &str,
        query: &[(&str, &str)],
        body: Option<Value>,
        transaction: Option<&str>,
    ) -> Result<Value> {
        let url = http::url_with_query(&format!("{API}{path}"), query)
            .map_err(|error| error.with_gateway(Self::NAME))?;
        let request = match body {
            Some(body) => http::client().post(url).json(&body),
            None => http::client().get(url),
        };
        let request = self.signed(request).timeout(self.timeout);
        let response = support::send(Self::NAME, stage, stakes, request)
            .await
            .map_err(|error| coded(error, transaction))?;
        if response
            .bytes()
            .iter()
            .all(|byte| byte.is_ascii_whitespace())
        {
            return Ok(Value::Null);
        }

        support::json_of(Self::NAME, stage, stakes, &response)
            .map_err(|error| coded(error, transaction))
    }

    /// Send a call the gateway answers with one piece of text, such as the token or the server's
    /// date, which may arrive as a JSON string or as plain text.
    async fn scalar(
        &self,
        stage: Stage,
        path: &str,
        body: Option<Value>,
        what: &str,
    ) -> Result<String> {
        let url = format!("{API}{path}");
        let request = match body {
            Some(body) => http::client().post(url).json(&body),
            None => http::client().get(url),
        };
        let request = self.signed(request).timeout(self.timeout);
        let body = support::text_request(Self::NAME, stage, Stakes::MovesNothing, request)
            .await
            .map_err(|error| coded(error, None))?;

        scalar_text(&body).ok_or_else(|| {
            Error::new(
                ErrorKind::Transient,
                stage,
                format!("the gateway's answer names no {what}"),
            )
            .with_gateway(Self::NAME)
        })
    }

    /// The gateway's record of a payment, which `TranResult` answers for the merchant's own
    /// invoice id.
    async fn record(&self, stage: Stage, local_invoice_id: &str) -> Result<Value> {
        if !digits(local_invoice_id) {
            return Err(Error::validation(
                stage,
                "a payment is named by the numeric local invoice id its purchase sent",
            )
            .with_gateway(Self::NAME)
            .with_transaction_id(local_invoice_id));
        }
        let merchant = self.merchant().to_string();
        let answer = self
            .call(
                stage,
                Stakes::MovesNothing,
                "/TranResult",
                &[
                    ("merchantConfigurationId", merchant.as_str()),
                    ("localInvoiceId", local_invoice_id),
                ],
                None,
                Some(local_invoice_id),
            )
            .await?;
        record_body(&answer).cloned().ok_or_else(|| {
            Error::new(
                ErrorKind::Transient,
                stage,
                "the gateway's answer names no transaction",
            )
            .with_gateway(Self::NAME)
            .with_transaction_id(local_invoice_id)
        })
    }

    /// Send a call about a payment the gateway knows, by its own transaction id.
    async fn gate(
        &self,
        stage: Stage,
        stakes: Stakes,
        path: &str,
        record: &Value,
        transaction: &str,
    ) -> Result<Value> {
        let pay_gate_tran_id =
            support::integer_of(record, &["payGateTranID"]).ok_or_else(|| {
                Error::new(
                    ErrorKind::Transient,
                    stage,
                    "the gateway's record of the payment names no `payGateTranID`",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(transaction)
            })?;

        self.call(
            stage,
            stakes,
            path,
            &[],
            Some(json!({
                "merchantConfigurationId": self.merchant(),
                "payGateTranId": pay_gate_tran_id,
            })),
            Some(transaction),
        )
        .await
    }
}

impl Driver for Asanpardakht {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("invoice")
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `invoice`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let rials = invoice.check()?.to_rial()?.minor();
            let local = local_invoice_id(invoice);
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_ASANPARDAKHT_CALLBACK_URL",
            )?;
            // The gateway returns the buyer to the address as it was given, so the invoice id
            // travels back with them.
            let callback = http::url_with_query(callback, &[("invoice", local.as_str())])
                .map_err(|error| error.with_gateway(Self::NAME))?;

            let local_date = self
                .scalar(Stage::Purchase, "/Time", None, "local date")
                .await?;
            let token = self
                .scalar(
                    Stage::Purchase,
                    "/Token",
                    Some(json!({
                        "serviceTypeId": 1,
                        "merchantConfigurationId": self.merchant(),
                        "localInvoiceId": local,
                        "amountInRials": rials,
                        "localDate": local_date,
                        "callbackURL": callback,
                        "paymentId": "0",
                        "additionalData": "",
                    })),
                    "token",
                )
                .await?;

            let mut fields = vec![("RefID".to_owned(), token)];
            if let Some(mobile) = support::detail(invoice, &["mobile"])
                .and_then(support::text)
                .filter(|mobile| !mobile.trim().is_empty())
            {
                // The gateway's wallet shows the buyer's own cards by this number.
                fields.push(("mobileap".to_owned(), mobile.into_owned()));
            }

            Ok(PurchaseResult {
                transaction_id: local,
                action: PaymentAction::PostForm {
                    url: PAY.to_owned(),
                    fields,
                    cancel_url: None,
                },
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let stored = request.transaction_id.trim();
            let callback_invoice = request
                .callback
                .get("invoice")
                .map(str::trim)
                .unwrap_or_default();
            let transaction = if stored.is_empty() {
                callback_invoice
            } else {
                stored
            };
            if transaction.is_empty() {
                return Err(
                    Error::validation(Stage::Callback, "the callback names no `invoice`")
                        .with_gateway(Self::NAME),
                );
            }
            if !callback_invoice.is_empty() && callback_invoice != transaction {
                return Err(Error::validation(
                    Stage::Callback,
                    "the callback names another payment than the one being confirmed",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(transaction));
            }
            if backed_out(&request.callback) {
                return Err(cancelled(transaction));
            }
            let record = self.record(Stage::Verify, transaction).await?;
            if cancelled_word(support::text_of(&record, &["status"]).as_deref()) {
                return Err(cancelled(transaction));
            }
            // The amount is checked before anything is confirmed.
            let amount = support::paid(
                Self::NAME,
                request,
                support::integer_of(&record, &["amount", "amountInRials"]),
            )?;
            self.gate(
                Stage::Verify,
                Stakes::MovesMoney,
                "/Verify",
                &record,
                transaction,
            )
            .await
            .map_err(|error| verified_before(error, transaction))?;

            // The PHP driver settles the payment right after confirming it. A settlement that
            // fails leaves the payment confirmed; the gateway settles it later on its own.
            let _ = self
                .gate(
                    Stage::Settle,
                    Stakes::MovesMoney,
                    "/Settlement",
                    &record,
                    transaction,
                )
                .await;

            let mut receipt = Receipt::new(transaction);
            let pay_gate_tran_id = support::text_of(&record, &["payGateTranID"])
                .map(|id| id.trim().to_owned())
                .filter(|id| !id.is_empty());
            receipt.reference_id = pay_gate_tran_id
                .clone()
                .or_else(|| support::text_of(&record, &["rrn"]).map(|rrn| rrn.into_owned()));
            receipt.amount = amount;
            receipt.card_pan_masked =
                support::text_of(&record, &["cardNumber"]).map(|pan| pan.into_owned());
            for (name, field) in [
                ("traceNo", "payGateTranID"),
                ("referenceNo", "rrn"),
                ("transactionId", "refID"),
                ("cardNo", "cardNumber"),
            ] {
                if let Some(value) = support::field(&record, &[field]) {
                    receipt.details.insert(name.to_owned(), value.clone());
                }
            }

            Ok(receipt)
        })
    }

    fn settle<'a>(&'a self, request: &'a SettleRequest) -> BoxFuture<'a, Result<SettleResult>> {
        Box::pin(async move {
            let record = self.record(Stage::Settle, &request.transaction_id).await?;
            // 474 and 476 say the payment was settled before.
            match self
                .gate(
                    Stage::Settle,
                    Stakes::MovesMoney,
                    "/Settlement",
                    &record,
                    &request.transaction_id,
                )
                .await
            {
                Ok(_) => {}
                Err(error) if has_code(&error, &["474", "476"]) => {}
                Err(error) => return Err(error),
            }

            Ok(SettleResult::new(&request.transaction_id))
        })
    }

    fn reverse<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<ReverseResult>> {
        Box::pin(async move {
            let record = self.record(Stage::Reverse, transaction_id).await?;
            self.gate(
                Stage::Reverse,
                Stakes::MovesMoney,
                "/Reverse",
                &record,
                transaction_id,
            )
            .await?;

            Ok(ReverseResult {
                transaction_id: transaction_id.to_owned(),
                reversed: true,
            })
        })
    }

    fn cancel<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<CancelResult>> {
        Box::pin(async move {
            let record = self.record(Stage::Cancel, transaction_id).await?;
            self.gate(
                Stage::Cancel,
                Stakes::MovesNothing,
                "/Cancel",
                &record,
                transaction_id,
            )
            .await?;

            Ok(CancelResult {
                transaction_id: transaction_id.to_owned(),
                cancelled: true,
            })
        })
    }

    fn status<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<StatusResult>> {
        Box::pin(async move {
            let record = self.record(Stage::Status, transaction_id).await?;
            let word = support::text_of(&record, &["status"])
                .filter(|word| !word.trim().is_empty())
                .map(|word| word.into_owned());

            Ok(StatusResult {
                transaction_id: transaction_id.to_owned(),
                status: word.as_deref().map_or(PaymentStatus::Paid, payment_status),
                provider_status: word,
                amount: support::integer_of(&record, &["amount", "amountInRials"])
                    .map(|rial| Money::from_minor(rial, Currency::Irr)),
            })
        })
    }
}

/// The payment state the gateway's word names, `Unknown` for a word this crate doesn't know.
fn payment_status(word: &str) -> PaymentStatus {
    match word.trim().to_ascii_lowercase().as_str() {
        "cancelled" | "canceled" | "cancel" | "canceled by user" => PaymentStatus::Cancelled,
        "failed" | "rejected" | "error" => PaymentStatus::Failed,
        "verified" => PaymentStatus::Verified,
        "settled" => PaymentStatus::Settled,
        "reversed" => PaymentStatus::Reversed,
        "paid" | "ok" | "success" => PaymentStatus::Paid,
        _ => PaymentStatus::Unknown,
    }
}

/// Whether the gateway's word for a payment says the buyer backed out.
fn cancelled_word(word: Option<&str>) -> bool {
    word.is_some_and(|word| payment_status(word) == PaymentStatus::Cancelled)
}

/// Whether the callback says the buyer left the gateway without paying.
fn backed_out(callback: &Callback) -> bool {
    callback.flagged("cancel")
        || cancelled_word(callback.get("state").or_else(|| callback.get("status")))
}

/// The numeric local invoice id the gateway is given: the invoice's own id when it is a number
/// of up to 18 digits, otherwise a random one.
fn local_invoice_id(invoice: &Invoice) -> String {
    invoice
        .transaction_id
        .as_deref()
        .filter(|id| digits(id))
        .map(str::to_owned)
        // ponytail: 15 random digits; a repeat is refused by the gateway as a duplicate, not paid twice.
        .unwrap_or_else(|| (uuid::Uuid::new_v4().as_u128() % 1_000_000_000_000_000).to_string())
}

/// Whether the text is a number of up to 18 digits, the largest id the gateway is sent.
fn digits(text: &str) -> bool {
    !text.is_empty() && text.len() <= 18 && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// The gateway reports a refusal as its HTTP status, so keep it as the provider's code.
fn coded(mut error: Error, transaction: Option<&str>) -> Error {
    if let Some(status) = error
        .http_status()
        .filter(|_| error.provider_code().is_none())
    {
        error = error.with_provider_code(status.to_string());
    }
    match transaction {
        Some(transaction) => error.with_transaction_id(transaction),
        None => error,
    }
}

/// The transaction record in an answer, whether the gateway wraps it under `content` or returns
/// it at the top level.
fn record_body(answer: &Value) -> Option<&Value> {
    if let Some(content) = answer.get("content").filter(|value| value.is_object()) {
        return Some(content);
    }

    answer.is_object().then_some(answer)
}

/// The text of a scalar answer: a JSON string, plain text, or an object holding it under
/// `content`.
fn scalar_text(body: &str) -> Option<String> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        let text = match value {
            Value::String(text) => Some(text),
            Value::Object(_) => {
                support::text_of(&value, &["content"]).map(|text| text.into_owned())
            }
            _ => None,
        }?;
        let text = text.trim();

        return (!text.is_empty()).then(|| text.to_owned());
    }
    let plain = trimmed.trim_matches('"').trim();

    (!plain.is_empty()).then(|| plain.to_owned())
}

/// Whether the gateway's answer carries one of these status codes.
fn has_code(error: &Error, codes: &[&str]) -> bool {
    error
        .provider_code()
        .is_some_and(|code| codes.contains(&code))
}

/// The gateway's answer says the payment was verified before.
fn verified_before(error: Error, transaction: &str) -> Error {
    if !has_code(&error, &["472", "473", "475"]) {
        return error.with_transaction_id(transaction);
    }
    let mut mapped = Error::new(
        ErrorKind::AlreadyVerified,
        Stage::Verify,
        error.message().to_owned(),
    )
    .with_gateway(Asanpardakht::NAME)
    .with_provider_code(error.provider_code().unwrap_or_default())
    .with_transaction_id(transaction);
    if let Some(status) = error.http_status() {
        mapped = mapped.with_http_status(status);
    }

    mapped
}

/// What the buyer sees when they give up.
fn cancelled(transaction_id: &str) -> Error {
    Error::new(
        ErrorKind::UserCancelled,
        Stage::Verify,
        "the buyer left the gateway without paying",
    )
    .with_gateway(Asanpardakht::NAME)
    .with_transaction_id(transaction_id)
}

/// A setting that has to be set, or an error naming the variable that should hold it.
fn required<'a>(value: Option<&'a str>, variable: &str) -> Result<&'a str> {
    value
        .filter(|value| !value.trim().is_empty())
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
        "`{variable}` is unset, so the gateway can't be called"
    ))
    .with_gateway(Asanpardakht::NAME)
}

impl fmt::Debug for Asanpardakht {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Asanpardakht")
            .field("merchant_config_id", &self.config.merchant_config_id)
            .field("callback_url", &self.config.callback_url)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use laravel::http::client::{self, Request};

    use super::*;
    use crate::drivers::testing::{settings, with_env};
    use crate::money::Currency;

    const TIME: &str = "https://ipgrest.asanpardakht.ir/v1/Time";
    const TOKEN: &str = "https://ipgrest.asanpardakht.ir/v1/Token";
    const RESULT: &str = "https://ipgrest.asanpardakht.ir/v1/TranResult";
    const VERIFY: &str = "https://ipgrest.asanpardakht.ir/v1/Verify";
    const SETTLEMENT: &str = "https://ipgrest.asanpardakht.ir/v1/Settlement";
    const REVERSE: &str = "https://ipgrest.asanpardakht.ir/v1/Reverse";
    const CANCEL: &str = "https://ipgrest.asanpardakht.ir/v1/Cancel";
    const RESULT_URL: &str = "https://ipgrest.asanpardakht.ir/v1/TranResult?merchantConfigurationId=1234567&localInvoiceId=1001";
    const PASSWORD: &str = "pw-s3cr3t-x";
    const DATE: &str = "2024-06-01 12:34:56";

    fn vars() -> Vec<(String, String)> {
        [
            ("MULTIPAY_ASANPARDAKHT_USERNAME", "u"),
            ("MULTIPAY_ASANPARDAKHT_PASSWORD", PASSWORD),
            ("MULTIPAY_ASANPARDAKHT_MERCHANT_CONFIG_ID", "1234567"),
            (
                "MULTIPAY_ASANPARDAKHT_CALLBACK_URL",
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
        rest: fn() -> serde_json::Value,
    ) -> laravel::http::client::HttpFake {
        client::fake().with("ipgrest.asanpardakht.ir/*", move |request: &Request| {
            if request.url() == TIME {
                return json!(DATE);
            }
            routes
                .iter()
                .find(|(prefix, _)| request.url().starts_with(prefix))
                .map_or_else(rest, |(_, answer)| answer.clone())
        })
    }

    fn outage() -> Vec<laravel::http::client::FakeHandler> {
        [
            laravel::http::client::FakeHandler::from(client::response().status(500)),
            client::failed_connection(),
        ]
        .into()
    }

    fn record() -> serde_json::Value {
        json!({
            "payGateTranID": "987654",
            "rrn": "85821012345",
            "refID": "105",
            "cardNumber": "5022-29**-****-1569",
            "amount": "100000",
        })
    }

    async fn driver() -> Asanpardakht {
        Asanpardakht::new(
            laravel::config().section::<AsanpardakhtConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(10_000, Currency::Irt))
            .transaction_id("1001")
            .detail("mobile", "09120000000")
    }

    fn verify_request() -> VerifyRequest {
        VerifyRequest::new("1001", Callback::from_pairs([("invoice", "1001")]))
            .with_invoice(invoice())
    }

    fn sent(http: &laravel::http::client::HttpFake, prefix: &str) -> usize {
        http.sent()
            .iter()
            .filter(|request| request.url().starts_with(prefix))
            .count()
    }

    #[tokio::test]
    async fn a_purchase_asks_for_a_token_and_posts_it_to_the_gateway_page() {
        with_env(vars(), || async {
            let http = gateway(vec![(TOKEN, json!("tok-1"))], record);
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "1001");
            assert_eq!(
                purchase.action,
                PaymentAction::PostForm {
                    url: "https://asan.shaparak.ir".to_owned(),
                    fields: vec![
                        ("RefID".to_owned(), "tok-1".to_owned()),
                        ("mobileap".to_owned(), "09120000000".to_owned()),
                    ],
                    cancel_url: None,
                }
            );
            http.assert_sent(|request| {
                request.url() == TIME
                    && request.method() == "GET"
                    && request.header("usr") == Some("u")
                    && request.header("pwd") == Some(PASSWORD)
            });
            http.assert_sent(|request| {
                request.url() == TOKEN
                    && request.header("usr") == Some("u")
                    && request.header("pwd") == Some(PASSWORD)
                    && request.json::<Value>().unwrap()
                        == json!({
                            "serviceTypeId": 1,
                            "merchantConfigurationId": 1234567,
                            "localInvoiceId": "1001",
                            "amountInRials": 100_000,
                            "localDate": DATE,
                            "callbackURL": "https://shop.test/callback?invoice=1001",
                            "paymentId": "0",
                            "additionalData": "",
                        })
            });

            let nameless = Driver::purchase(
                &driver().await,
                &Invoice::new()
                    .amount(Money::from_minor(10_000, Currency::Irt))
                    .transaction_id("order-1"),
            )
            .await
            .unwrap();
            assert!(
                nameless.transaction_id.len() <= 15
                    && nameless
                        .transaction_id
                        .bytes()
                        .all(|byte| byte.is_ascii_digit()),
                "an invoice id the gateway can't take is replaced by a numeric one"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_verified_payment_reports_its_receipt() {
        with_env(vars(), || async {
            let http = gateway(vec![(RESULT, record())], || json!({}));
            let receipt = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap();

            assert_eq!(receipt.transaction_id, "1001");
            assert_eq!(receipt.reference_id.as_deref(), Some("987654"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(100_000, Currency::Irr))
            );
            assert_eq!(
                receipt.card_pan_masked.as_deref(),
                Some("5022-29**-****-1569")
            );
            assert_eq!(receipt.get_detail("traceNo"), Some(&json!("987654")));
            assert_eq!(
                receipt.get_detail("referenceNo"),
                Some(&json!("85821012345"))
            );
            assert_eq!(receipt.get_detail("transactionId"), Some(&json!("105")));
            assert_eq!(
                receipt.get_detail("cardNo"),
                Some(&json!("5022-29**-****-1569"))
            );
            http.assert_sent(|request| {
                request.url() == RESULT_URL
                    && request.header("usr") == Some("u")
                    && request.header("pwd") == Some(PASSWORD)
            });
            http.assert_sent(|request| {
                request.url() == VERIFY
                    && request.json::<Value>().unwrap()
                        == json!({ "merchantConfigurationId": 1234567, "payGateTranId": 987654 })
            });
            http.assert_sent(|request| {
                request.url() == SETTLEMENT
                    && request.json::<Value>().unwrap()
                        == json!({ "merchantConfigurationId": 1234567, "payGateTranId": 987654 })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_refusal_keeps_the_gateway_status_as_its_code() {
        with_env(vars(), || async {
            let _http = client::fake()
                .with(TIME, json!(DATE))
                .with(TOKEN, client::response().status(489))
                .with("ipgrest.asanpardakht.ir/*", client::response().status(472));
            let driver = driver().await;

            let purchase = Driver::purchase(&driver, &invoice()).await.unwrap_err();
            assert_eq!(purchase.kind(), ErrorKind::Refused);
            assert_eq!(purchase.provider_code(), Some("489"));
            assert_eq!(purchase.stage(), Stage::Purchase);

            let verify = Driver::verify(&driver, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(verify.kind(), ErrorKind::Refused);
            assert_eq!(verify.provider_code(), Some("472"));
            assert_eq!(verify.transaction_id(), Some("1001"));

            let unnamed = Driver::status(&driver, "not-1").await.unwrap_err();
            assert_eq!(unnamed.kind(), ErrorKind::Validation);
            assert_eq!(unnamed.stage(), Stage::Status);
        })
        .await;
    }

    #[tokio::test]
    async fn a_payment_the_buyer_gave_up_on_is_theirs() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "ipgrest.asanpardakht.ir/*",
                json!({ "status": "Cancelled", "payGateTranID": 1 }),
            );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert!(error.is_user_cancelled());
            assert_eq!(error.transaction_id(), Some("1001"));

            let flag = Driver::verify(
                &driver().await,
                &VerifyRequest::new(
                    "1001",
                    Callback::from_pairs([("invoice", "1001"), ("cancel", "true")]),
                ),
            )
            .await
            .unwrap_err();
            assert!(flag.is_user_cancelled());
            assert_eq!(sent(&http, RESULT), 1, "a flagged callback asks nothing");
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_answer_is_uncertain_only_once_money_may_have_moved() {
        with_env(vars(), || async {
            let mut answers = outage().into_iter().cycle();
            let _http = client::fake()
                .with(TIME, json!(DATE))
                .with("https://ipgrest.asanpardakht.ir/v1/TranResult*", record())
                .with(VERIFY, answers.next().unwrap())
                .with(SETTLEMENT, answers.next().unwrap())
                .with(TOKEN, answers.next().unwrap());
            let verify = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert!(verify.is_uncertain(), "{verify}");
            assert_eq!(verify.transaction_id(), Some("1001"));
            let settle = Driver::settle(&driver().await, &SettleRequest::new("1001"))
                .await
                .unwrap_err();
            assert!(settle.is_uncertain(), "{settle}");
            let purchase = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(purchase.kind(), ErrorKind::Transient);
        })
        .await;

        for answer in outage() {
            with_env(vars(), || async {
                let _http = client::fake().with("ipgrest.asanpardakht.ir/*", answer);
                let error = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();
                assert!(
                    !error.is_uncertain(),
                    "a record that can't be read leaves nothing moved: {error}"
                );
            })
            .await;
        }
    }

    #[tokio::test]
    async fn a_paid_amount_that_differs_from_the_invoice_is_refused() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                "ipgrest.asanpardakht.ir/*",
                json!({ "payGateTranID": 1, "amount": 90_000 }),
            );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
            assert_eq!(sent(&_http, VERIFY), 0, "nothing is confirmed");
        })
        .await;

        with_env(vars(), || async {
            let _http = client::fake().with(
                "ipgrest.asanpardakht.ir/*",
                json!({ "payGateTranID": 1, "rrn": "8582", "amount": 100_000 }),
            );
            let receipt = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap();
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(100_000, Currency::Irr))
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_names_the_payment_by_its_invoice_id() {
        with_env(vars(), || async {
            let driver = driver().await;

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("Invoice", " 1001 ")]))
                    .unwrap(),
                "1001"
            );
            let error = driver
                .extract_transaction_id(&Callback::from_pairs([("RefID", "tok-1")]))
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);
            assert_eq!(error.gateway(), Some("asanpardakht"));
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_setting_is_named() {
        let names = [
            "MULTIPAY_ASANPARDAKHT_USERNAME",
            "MULTIPAY_ASANPARDAKHT_PASSWORD",
            "MULTIPAY_ASANPARDAKHT_MERCHANT_CONFIG_ID",
            "MULTIPAY_ASANPARDAKHT_CALLBACK_URL",
        ];
        for missing in names {
            let vars: Vec<(String, String)> = vars()
                .into_iter()
                .filter(|(name, _)| name != missing)
                .collect();
            with_env(vars, || async {
                let error = Asanpardakht::new(
                    laravel::config().section::<AsanpardakhtConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{missing}");
                assert!(error.message().contains(missing), "{error}");
                assert_eq!(error.gateway(), Some("asanpardakht"));
            })
            .await;
        }
        let words: Vec<(String, String)> = vars()
            .into_iter()
            .map(|(name, value)| {
                let value = if name == "MULTIPAY_ASANPARDAKHT_MERCHANT_CONFIG_ID" {
                    "merchant-1".to_owned()
                } else {
                    value
                };
                (name, value)
            })
            .collect();
        with_env(words, || async {
            let error = Asanpardakht::new(
                laravel::config().section::<AsanpardakhtConfig>().clone(),
                &settings(),
            )
            .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Config);
            assert!(error.message().contains("MERCHANT_CONFIG_ID"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_settlement_a_reversal_a_cancellation_and_a_status_read_go_through_the_gateway_id() {
        with_env(vars(), || async {
            let http = client::fake().with("ipgrest.asanpardakht.ir/*", record());
            let driver = driver().await;

            let settled = Driver::settle(&driver, &SettleRequest::new("1001"))
                .await
                .unwrap();
            assert_eq!(settled, SettleResult::new("1001"));
            let reversed = Driver::reverse(&driver, "1001").await.unwrap();
            assert_eq!(
                reversed,
                ReverseResult {
                    transaction_id: "1001".to_owned(),
                    reversed: true
                }
            );
            let cancelled = Driver::cancel(&driver, "1001").await.unwrap();
            assert!(cancelled.cancelled);
            for path in [SETTLEMENT, REVERSE, CANCEL] {
                http.assert_sent(|request| {
                    request.url() == path
                        && request.json::<Value>().unwrap()
                            == json!({ "merchantConfigurationId": 1234567, "payGateTranId": 987654 })
                });
            }

            let paid = Driver::status(&driver, "1001").await.unwrap();
            assert_eq!(
                paid,
                StatusResult {
                    transaction_id: "1001".to_owned(),
                    status: PaymentStatus::Paid,
                    provider_status: None,
                    amount: Some(Money::from_minor(100_000, Currency::Irr)),
                }
            );
            assert_eq!(sent(&http, RESULT), 4, "each call reads the payment first");
        })
        .await;
    }

    #[tokio::test]
    async fn a_payment_verified_or_settled_before_is_reported_as_such() {
        with_env(vars(), || async {
            for code in [472, 475] {
                let _http = client::fake()
                    .with("https://ipgrest.asanpardakht.ir/v1/TranResult*", record())
                    .with(VERIFY, client::response().status(code));
                let error = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();
                let code = code.to_string();

                assert_eq!(error.kind(), ErrorKind::AlreadyVerified, "{code}: {error}");
                assert_eq!(error.provider_code(), Some(code.as_str()));
                assert_eq!(error.transaction_id(), Some("1001"));
            }

            let _http = client::fake()
                .with("https://ipgrest.asanpardakht.ir/v1/TranResult*", record())
                .with(SETTLEMENT, client::response().status(474));
            let settled = Driver::settle(&driver().await, &SettleRequest::new("1001"))
                .await
                .unwrap();
            assert_eq!(settled, SettleResult::new("1001"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_of_another_invoice_is_refused_before_any_call() {
        with_env(vars(), || async {
            let error = Driver::verify(
                &driver().await,
                &VerifyRequest::new("1001", Callback::from_pairs([("invoice", "2002")]))
                    .with_invoice(invoice()),
            )
            .await
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);
            assert_eq!(error.transaction_id(), Some("1001"));
        })
        .await;
    }

    #[tokio::test]
    async fn debug_output_shows_no_credential() {
        with_env(vars(), || async {
            let shown = format!("{:?}", driver().await);
            assert!(shown.contains("Asanpardakht"));
            assert!(!shown.contains(PASSWORD) && !shown.contains("username"));
        })
        .await;
    }
}
