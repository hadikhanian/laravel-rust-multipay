//! The `daric` gateway driver: OmidBoom's Daric credit wallet.
//!
//! It ports what the Ecommerce module's `Daric` driver and `DaricHttpHelper` do: a login token
//! from the API key, username and password; an order that registers the wallet's charge and
//! answers a transaction token; an inquiry that says whether the charge went through; and a wallet
//! balance, a whole and a partial refund. Amounts travel in rials.
//!
//! The gateway has no payment page of its own: the buyer approves the charge in the Daric app.
//! So a purchase registers the order, and the redirect it answers sends the buyer to the
//! application's callback address with the gateway's transaction token, which [`verify`](Driver::verify)
//! and [`status`](Driver::status) ask the gateway about.

use std::fmt;
use std::time::Duration;

use serde_json::{Value, json};

use crate::Settings;
use crate::config::DaricConfig;
use crate::drivers::support::{self, Stakes, TokenCache};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::money::{Currency, Money};
use crate::secret::Secret;
use crate::types::{
    BalanceResult, Callback, Invoice, PaymentAction, PaymentStatus, PurchaseResult, Receipt,
    RefundRequest, RefundResult, StatusResult, VerifyRequest,
};

const CAPABILITIES: &[Capability] = &[
    Capability::Balance,
    Capability::Purchase,
    Capability::Verify,
    Capability::Status,
    Capability::Refund,
];

/// The gateway's API host, as the PHP config's `apiPaymentUrl` default names it.
const API: &str = "https://app.omidboom.ir";

/// How long the login token is kept, of the two hours the gateway lets it live.
const TOKEN_LIFETIME: Duration = Duration::from_secs(110 * 60);

/// The province a sale is reported in when none is configured: Tehran, in the gateway's table.
const DEFAULT_PROVINCE_ID: u64 = 8;

/// Daric's credit wallet.
pub struct Daric {
    config: DaricConfig,
    timeout: Duration,
    tokens: TokenCache,
}

impl Daric {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "daric";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails when a credential or the callback address is missing, naming the variable that
    /// should hold it.
    pub fn new(config: DaricConfig, settings: &Settings) -> Result<Self> {
        secret(config.api_key.as_ref(), "MULTIPAY_DARIC_API_KEY")?;
        required(config.username.as_deref(), "MULTIPAY_DARIC_USERNAME")?;
        secret(config.password.as_ref(), "MULTIPAY_DARIC_PASSWORD")?;
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_DARIC_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
            tokens: TokenCache::new(),
        })
    }

    /// The gateway's login token, kept until shortly before it runs out.
    async fn token(&self, stage: Stage) -> Result<String> {
        self.tokens
            .token(async {
                let request = http::client()
                    .post(format!("{API}/api/v1/Login"))
                    .header(
                        "ApiKey",
                        self.config.api_key.as_ref().map_or("", |s| s.expose()),
                    )
                    .header("Accept", "application/json")
                    .json(json!({
                        "Username": self.config.username.as_deref().unwrap_or_default(),
                        "Password": self.config.password.as_ref().map_or("", |s| s.expose()),
                    }))
                    .timeout(self.timeout);
                let body =
                    support::json_request(Self::NAME, stage, Stakes::MovesNothing, request).await?;
                if status(&body).as_deref() != Some("Success") {
                    return Err(refused(
                        ErrorKind::AuthFailed,
                        stage,
                        None,
                        &body,
                        "the gateway didn't accept the sign-in",
                    ));
                }
                let token = support::text_of(&body, &["token"])
                    .filter(|token| !token.is_empty())
                    .ok_or_else(|| {
                        refused(
                            ErrorKind::AuthFailed,
                            stage,
                            None,
                            &body,
                            "the gateway's sign-in answer names no token",
                        )
                    })?;

                Ok((token.into_owned(), TOKEN_LIFETIME))
            })
            .await
    }

    /// Send a signed request and read its answer. A `401` drops the kept token.
    async fn call(
        &self,
        stage: Stage,
        stakes: Stakes,
        path: &str,
        body: Value,
        transaction: Option<&str>,
    ) -> Result<Value> {
        let token = self.token(stage).await?;
        let request = http::client()
            .post(format!("{API}{path}"))
            .header(
                "ApiKey",
                self.config.api_key.as_ref().map_or("", |s| s.expose()),
            )
            .header("Authorization", format!("Bearer {token}"))
            .header("Accept", "application/json")
            .json(&body)
            .timeout(self.timeout);

        support::json_request(Self::NAME, stage, stakes, request)
            .await
            .map_err(|error| {
                if error.http_status() == Some(401) {
                    self.tokens.forget();
                }
                belong(error, transaction)
            })
    }

    /// Send a request the gateway has to answer `Success`, or refuse the answer it gave.
    async fn succeeded(
        &self,
        stage: Stage,
        stakes: Stakes,
        path: &str,
        body: Value,
        fallback: &str,
        transaction: Option<&str>,
    ) -> Result<Value> {
        let answer = self.call(stage, stakes, path, body, transaction).await?;
        if status(&answer).as_deref() == Some("Success") {
            return Ok(answer);
        }

        Err(refused(
            ErrorKind::Refused,
            stage,
            transaction,
            &answer,
            fallback,
        ))
    }

    /// Ask the gateway about a charge by its transaction token.
    async fn inquiry(&self, stage: Stage, stakes: Stakes, token: &str) -> Result<Value> {
        self.call(
            stage,
            stakes,
            "/api/v1/express/Inquiry",
            json!({ "TransactionToken": token }),
            Some(token),
        )
        .await
    }
}

impl Driver for Daric {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("transactionId")
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `transactionId`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let total = invoice.check()?.to_rial()?;
            let order_id = invoice
                .transaction_id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let wallet = support::detail(invoice, &["walletCode"])
                .and_then(support::text)
                .map(|code| code.into_owned())
                .or_else(|| self.config.wallet_code.clone())
                .filter(|code| !code.trim().is_empty())
                .ok_or_else(|| missing("MULTIPAY_DARIC_WALLET_CODE", "charge a wallet"))?;
            let merchant_code = required_setting(
                self.config.merchant_code_online.as_deref(),
                "MULTIPAY_DARIC_MERCHANT_CODE_ONLINE",
            )?;
            let merchant_group = self
                .config
                .merchant_group_id
                .ok_or_else(|| missing("MULTIPAY_DARIC_MERCHANT_GROUP_ID", "bill a sale"))?;
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_DARIC_CALLBACK_URL",
            )?;
            let description: String = invoice
                .items
                .iter()
                .map(|item| format!("{}× {}", item.quantity, item.name))
                .collect::<Vec<_>>()
                .join("؛ ");
            let mut order = json!({
                "WalletCode": wallet,
                "TotalAmount": total.minor(),
                "PayCreditAmount": total.minor(),
                "ReceiptNumber": order_id,
                "OrderId": format!("ORD-{order_id}"),
                "MerchantCodeOnline": merchant_code,
                "MerchantGroupId": merchant_group,
                "ProvinceId": self.config.province_id.unwrap_or(DEFAULT_PROVINCE_ID),
                "OrderDate": laravel::now().strftime("%Y-%m-%d %H:%M:%S").to_string(),
            });
            if let Some(city) = self.config.city.as_deref().filter(|city| !city.is_empty()) {
                order["City"] = json!(city);
            }
            if !description.is_empty() {
                order["DetailedInfo"] = json!(description.chars().take(2_000).collect::<String>());
            }

            let answer = self
                .succeeded(
                    Stage::Purchase,
                    Stakes::MovesMoney,
                    "/api/v1/express/Order",
                    order,
                    "the gateway didn't register the charge",
                    Some(&order_id),
                )
                .await?;
            let token = support::text_of(&answer, &["TransactionToken", "transactionToken"])
                .filter(|token| !token.is_empty())
                .map(|token| token.into_owned())
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Transient,
                        Stage::Purchase,
                        "the gateway's answer names no transaction token",
                    )
                    .with_gateway(Self::NAME)
                    .with_transaction_id(&order_id)
                })?;

            Ok(PurchaseResult {
                transaction_id: token.clone(),
                action: PaymentAction::Redirect(http::url_with_query(
                    callback,
                    &[("transactionId", &token)],
                )?),
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            if request.callback.flagged("cancel") {
                return Err(cancelled(&request.transaction_id));
            }
            let answer = self
                .inquiry(Stage::Verify, Stakes::MovesMoney, &request.transaction_id)
                .await?;
            let outcome = |kind: ErrorKind| {
                refused(
                    kind,
                    Stage::Verify,
                    Some(&request.transaction_id),
                    &answer,
                    &format!(
                        "the gateway says the charge is {}",
                        status(&answer).unwrap_or_else(|| "in a state it didn't name".into())
                    ),
                )
            };
            match status(&answer).as_deref() {
                Some("Success") => {}
                Some("Canceled" | "Cancelled") => return Err(cancelled(&request.transaction_id)),
                Some("Pending" | "OTP") => return Err(outcome(ErrorKind::Transient)),
                Some(_) | None => return Err(outcome(ErrorKind::Refused)),
            }

            let mut receipt = Receipt::new(&request.transaction_id);
            // The token is the only reference the gateway gives for a charge.
            receipt.reference_id = Some(request.transaction_id.clone());
            receipt.amount = support::paid(Self::NAME, request, paid_rial(&answer))?;
            receipt.paid_at = support::text_of(&answer, &["PayDate", "payDate", "Date", "date"])
                .map(|date| date.into_owned())
                .filter(|date| !date.is_empty());
            // The receipt carries the whole inquiry answer, as the PHP driver's `detail($inquiry)` does.
            if let Some(fields) = answer.as_object() {
                receipt.details.extend(
                    fields
                        .iter()
                        .map(|(name, value)| (name.clone(), value.clone())),
                );
            }

            Ok(receipt)
        })
    }

    fn refund<'a>(&'a self, request: &'a RefundRequest) -> BoxFuture<'a, Result<RefundResult>> {
        Box::pin(async move {
            let (path, body) = match request.amount {
                Some(amount) => (
                    "/api/v1/express/PartialRefund",
                    json!({ "TransactionToken": request.transaction_id, "RefundAmount": amount.to_rial()?.minor() }),
                ),
                None => (
                    "/api/v1/express/Refund",
                    json!({ "TransactionToken": request.transaction_id }),
                ),
            };
            let answer = self
                .succeeded(
                    Stage::Refund,
                    Stakes::MovesMoney,
                    path,
                    body,
                    "the gateway didn't return the money",
                    Some(&request.transaction_id),
                )
                .await?;

            Ok(RefundResult {
                transaction_id: request.transaction_id.clone(),
                // A partial refund answers a new token, which later inquiries have to use.
                reference_id: support::text_of(&answer, &["TransactionToken", "transactionToken"])
                    .filter(|token| !token.is_empty())
                    .map(|token| token.into_owned()),
                amount: match request.amount {
                    Some(amount) => Some(amount.to_rial()?),
                    None => None,
                },
            })
        })
    }

    fn status<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<StatusResult>> {
        Box::pin(async move {
            let answer = self
                .inquiry(Stage::Status, Stakes::MovesNothing, transaction_id)
                .await?;
            let word = status(&answer).map(|word| word.into_owned());
            let failed = || {
                refused(
                    ErrorKind::Refused,
                    Stage::Status,
                    Some(transaction_id),
                    &answer,
                    &format!(
                        "the gateway says the charge is {}",
                        word.as_deref().unwrap_or("in a state it didn't name")
                    ),
                )
            };

            Ok(StatusResult {
                transaction_id: transaction_id.to_owned(),
                status: match word.as_deref() {
                    Some("Success") => PaymentStatus::Paid,
                    Some("Pending") | Some("OTP") => PaymentStatus::Pending,
                    Some("Revert") => PaymentStatus::Refunded,
                    Some("Canceled") | Some("Cancelled") => PaymentStatus::Cancelled,
                    Some("Failed") => PaymentStatus::Failed,
                    Some(_) | None => return Err(failed()),
                },
                provider_status: word,
                amount: paid_rial(&answer).map(|rial| Money::from_minor(rial, Currency::Irr)),
            })
        })
    }

    fn balance(&self) -> BoxFuture<'_, Result<BalanceResult>> {
        Box::pin(async move {
            let wallet = self
                .config
                .wallet_code
                .as_deref()
                .filter(|code| !code.trim().is_empty())
                .ok_or_else(|| missing("MULTIPAY_DARIC_WALLET_CODE", "read a wallet's balance"))?;
            let mobile = self
                .config
                .mobile
                .as_deref()
                .filter(|mobile| !mobile.trim().is_empty())
                .ok_or_else(|| missing("MULTIPAY_DARIC_MOBILE", "read a wallet's balance"))?;
            let answer = self
                .succeeded(
                    Stage::Balance,
                    Stakes::MovesNothing,
                    "/api/v1/express/Balance",
                    json!({ "WalletCode": wallet, "Mobile": mobile }),
                    "the gateway didn't answer the balance",
                    None,
                )
                .await?;

            Ok(BalanceResult {
                amount: Money::from_minor(
                    support::integer_of(&answer, &["Balance"]).ok_or_else(|| {
                        Error::new(
                            ErrorKind::Refused,
                            Stage::Balance,
                            "the gateway's answer names no balance",
                        )
                        .with_gateway(Self::NAME)
                    })?,
                    Currency::Irr,
                ),
            })
        })
    }
}

/// The gateway's word for an answer's state, which its docs spell `Status` and `status`.
fn status(answer: &Value) -> Option<std::borrow::Cow<'_, str>> {
    support::text_of(answer, &["Status", "status"]).filter(|status| !status.is_empty())
}

/// What an inquiry's answer says was charged, in rials.
fn paid_rial(answer: &Value) -> Option<i64> {
    support::integer_of(answer, &["PayCreditAmount", "TotalAmount"])
}

/// Refuse an answer the gateway gave, carrying its own code for the refusal.
fn refused(
    kind: ErrorKind,
    stage: Stage,
    transaction: Option<&str>,
    answer: &Value,
    fallback: &str,
) -> Error {
    let mut error = Error::new(
        kind,
        stage,
        support::text_of(answer, &["message", "Message"])
            .filter(|message| !message.trim().is_empty())
            .map_or_else(|| fallback.to_owned(), |message| message.into_owned()),
    )
    .with_gateway(Daric::NAME)
    .with_provider_code(
        support::text_of(answer, &["errorKey", "ErrorKey"])
            .or_else(|| status(answer))
            .map_or_else(|| "Failed".to_owned(), |code| code.into_owned()),
    );
    if let Some(transaction) = transaction {
        error = error.with_transaction_id(transaction);
    }
    error
}

/// What the buyer sees when they give up.
fn cancelled(transaction_id: &str) -> Error {
    Error::new(
        ErrorKind::UserCancelled,
        Stage::Verify,
        "the buyer cancelled the charge",
    )
    .with_gateway(Daric::NAME)
    .with_transaction_id(transaction_id)
}

/// A setting that has to be set, or an error naming the variable that should hold it.
fn required(value: Option<&str>, variable: &str) -> Result<()> {
    value
        .filter(|value| !value.trim().is_empty())
        .map(|_| ())
        .ok_or_else(|| missing(variable, "sign in"))
}

/// A credential that has to be set, or an error naming the variable that should hold it.
fn secret(value: Option<&Secret>, variable: &str) -> Result<()> {
    value
        .filter(|secret| !secret.is_empty())
        .map(|_| ())
        .ok_or_else(|| missing(variable, "sign in"))
}

/// A setting an operation needs, returned as text.
fn required_setting<'a>(value: Option<&'a str>, variable: &str) -> Result<&'a str> {
    value
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| missing(variable, "bill a sale"))
}

fn missing(variable: &str, to: &str) -> Error {
    Error::config(format!("`{variable}` is unset, so the gateway can't {to}"))
        .with_gateway(Daric::NAME)
}

/// Name the transaction an error belongs to, when there is one.
fn belong(mut error: Error, transaction: Option<&str>) -> Error {
    if let Some(transaction) = transaction {
        error = error.with_transaction_id(transaction);
    }
    error
}

impl fmt::Debug for Daric {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Daric")
            .field("callback_url", &self.config.callback_url)
            .field("timeout", &self.timeout)
            .field("tokens", &self.tokens)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use laravel::http::client::{self, Request};

    use super::*;
    use crate::drivers::testing::{settings, with_env};

    const LOGIN: &str = "https://app.omidboom.ir/api/v1/Login";
    const BALANCE: &str = "https://app.omidboom.ir/api/v1/express/Balance";
    const ORDER: &str = "https://app.omidboom.ir/api/v1/express/Order";
    const INQUIRY: &str = "https://app.omidboom.ir/api/v1/express/Inquiry";
    const REFUND: &str = "https://app.omidboom.ir/api/v1/express/Refund";
    const PARTIAL_REFUND: &str = "https://app.omidboom.ir/api/v1/express/PartialRefund";

    fn vars() -> Vec<(String, String)> {
        [
            ("MULTIPAY_DARIC_API_KEY", "key"),
            ("MULTIPAY_DARIC_USERNAME", "u"),
            ("MULTIPAY_DARIC_PASSWORD", "p"),
            ("MULTIPAY_DARIC_CALLBACK_URL", "https://shop.test/callback"),
            ("MULTIPAY_DARIC_MERCHANT_CODE_ONLINE", "M-1"),
            ("MULTIPAY_DARIC_MERCHANT_GROUP_ID", "7"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
    }

    /// Route the gateway's endpoints to answers, keyed by what the URL starts with.
    fn gateway(
        routes: Vec<(&'static str, serde_json::Value)>,
        rest: impl Fn() -> serde_json::Value + Send + Sync + 'static,
    ) -> client::HttpFake {
        let rest = std::sync::Arc::new(rest);
        client::fake().with("app.omidboom.ir/*", move |request: &Request| {
            routes
                .iter()
                .find(|(prefix, _)| request.url().starts_with(prefix))
                .map_or_else(|| rest(), |(_, answer)| answer.clone())
        })
    }

    fn login_answer() -> Value {
        json!({ "Status": "Success", "token": "tok" })
    }

    fn inquiry_answer(status: &str, amount: i64) -> Value {
        json!({ "Status": status, "PayCreditAmount": amount, "TotalAmount": amount })
    }

    async fn driver() -> Daric {
        Daric::new(
            laravel::config().section::<DaricConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(10_000, Currency::Irt))
            .transaction_id("42")
            .detail("walletCode", "5800000000000000")
            .item(crate::types::LineItem::new(
                "1",
                "Book",
                Money::from_minor(10_000, Currency::Irt),
            ))
    }

    fn sent(http: &client::HttpFake, prefix: &str) -> usize {
        http.sent()
            .iter()
            .filter(|request| request.url().starts_with(prefix))
            .count()
    }

    #[tokio::test]
    async fn a_purchase_signs_in_then_registers_the_charge() {
        with_env(vars(), || async {
            let http = gateway(
                vec![(
                    ORDER,
                    json!({ "Status": "Success", "TransactionToken": "tok-1" }),
                )],
                login_answer,
            );
            // The order is stamped between these two reads of the clock, second by second.
            let before = laravel::now().strftime("%Y-%m-%d %H:%M:%S").to_string();
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();
            let after = laravel::now().strftime("%Y-%m-%d %H:%M:%S").to_string();

            assert_eq!(purchase.transaction_id, "tok-1");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect(
                    "https://shop.test/callback?transactionId=tok-1".to_owned()
                )
            );
            http.assert_sent(|request| {
                request.url() == LOGIN
                    && request.header("apikey") == Some("key")
                    && request.json::<Value>().unwrap()
                        == json!({ "Username": "u", "Password": "p" })
            });
            http.assert_sent(|request| {
                let order = request.json::<Value>().unwrap();
                request.url() == ORDER
                    && request.header("apikey") == Some("key")
                    && request.header("authorization") == Some("Bearer tok")
                    && order["WalletCode"] == json!("5800000000000000")
                    && order["TotalAmount"] == json!(100_000)
                    && order["PayCreditAmount"] == json!(100_000)
                    && order["ReceiptNumber"] == json!("42")
                    && order["OrderId"] == json!("ORD-42")
                    && order["MerchantCodeOnline"] == json!("M-1")
                    && order["MerchantGroupId"] == json!(7)
                    && order["ProvinceId"] == json!(8)
                    && order.get("City").is_none()
                    && order["DetailedInfo"] == json!("1× Book")
                    && order["OrderDate"]
                        .as_str()
                        .is_some_and(|date| before.as_str() <= date && date <= after.as_str())
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_refused_order_and_a_missing_setting_are_refused() {
        with_env(vars(), || async {
            let refused = gateway(
                vec![(
                    ORDER,
                    json!({ "status": "Failed", "message": "insufficient", "errorKey": "BALANCE" }),
                )],
                login_answer,
            );
            let error = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Refused);
            assert_eq!(error.provider_code(), Some("BALANCE"));
            assert_eq!(error.message(), "insufficient");
            assert_eq!(error.stage(), Stage::Purchase);
            assert_eq!(error.transaction_id(), Some("42"));
            assert_eq!(sent(&refused, ORDER), 1);

            let no_wallet = gateway(vec![], login_answer);
            let error = Driver::purchase(
                &driver().await,
                &Invoice::new().amount(Money::from_minor(10_000, Currency::Irt)),
            )
            .await
            .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Config);
            assert!(
                error.message().contains("MULTIPAY_DARIC_WALLET_CODE"),
                "{error}"
            );
            no_wallet.assert_nothing_sent();
        })
        .await;

        let without_group: Vec<(String, String)> = vars()
            .into_iter()
            .filter(|(name, _)| name != "MULTIPAY_DARIC_MERCHANT_GROUP_ID")
            .collect();
        with_env(without_group, || async {
            let error = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Config);
            assert!(
                error.message().contains("MULTIPAY_DARIC_MERCHANT_GROUP_ID"),
                "{error}"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_verified_charge_reports_its_receipt() {
        with_env(vars(), || async {
            let http = gateway(
                vec![(INQUIRY, inquiry_answer("Success", 100_000))],
                login_answer,
            );
            let receipt = Driver::verify(
                &driver().await,
                &VerifyRequest::new("tok-1", Callback::from_pairs([("transactionId", "tok-1")]))
                    .with_invoice(invoice()),
            )
            .await
            .unwrap();

            assert_eq!(receipt.transaction_id, "tok-1");
            assert_eq!(receipt.reference_id.as_deref(), Some("tok-1"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(100_000, Currency::Irr))
            );
            assert_eq!(receipt.card_pan_masked, None);
            assert_eq!(receipt.paid_at, None);
            assert_eq!(receipt.get_detail("Status"), Some(&json!("Success")));
            assert_eq!(receipt.get_detail("PayCreditAmount"), Some(&json!(100_000)));
            http.assert_sent(|request| {
                request.url() == INQUIRY
                    && request.header("apikey") == Some("key")
                    && request.header("authorization") == Some("Bearer tok")
                    && request.json::<Value>().unwrap() == json!({ "TransactionToken": "tok-1" })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_cancelled_charge_and_a_failed_one_are_told_apart() {
        with_env(vars(), || async {
            let driver = driver().await;
            let cancelled = Driver::verify(
                &driver,
                &VerifyRequest::new("tok-1", Callback::from_pairs([("cancel", "true")])),
            )
            .await
            .unwrap_err();
            assert!(cancelled.is_user_cancelled());
            assert_eq!(cancelled.transaction_id(), Some("tok-1"));

            for (status, kind, code) in [
                ("Canceled", ErrorKind::UserCancelled, None),
                ("Failed", ErrorKind::Refused, Some("Failed")),
                ("Revert", ErrorKind::Refused, Some("Revert")),
                ("Pending", ErrorKind::Transient, Some("Pending")),
            ] {
                let _http = gateway(
                    vec![(INQUIRY, inquiry_answer(status, 100_000))],
                    login_answer,
                );
                let error = Driver::verify(
                    &driver,
                    &VerifyRequest::new(
                        "tok-1",
                        Callback::from_pairs([("transactionId", "tok-1")]),
                    ),
                )
                .await
                .unwrap_err();
                assert_eq!(error.kind(), kind, "{status}");
                assert_eq!(error.provider_code(), code);
                assert_eq!(error.stage(), Stage::Verify);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_inquiry_answer_is_uncertain_but_a_lost_login_is_not() {
        let outage = [
            client::FakeHandler::from(client::response().status(500)),
            client::failed_connection(),
        ];
        with_env(vars(), || async {
            for answer in outage.clone() {
                let _http = client::fake()
                    .with("app.omidboom.ir/api/v1/Login", login_answer())
                    .with("app.omidboom.ir/api/v1/express/Inquiry", answer);
                let error = Driver::verify(
                    &driver().await,
                    &VerifyRequest::new(
                        "tok-1",
                        Callback::from_pairs([("transactionId", "tok-1")]),
                    ),
                )
                .await
                .unwrap_err();
                assert!(error.is_uncertain(), "{error}");
                assert_eq!(error.transaction_id(), Some("tok-1"));
            }
            for answer in outage {
                let _http = client::fake()
                    .with("app.omidboom.ir/api/v1/Login", answer)
                    .with("app.omidboom.ir/*", client::response().status(500));
                let error = Driver::verify(
                    &driver().await,
                    &VerifyRequest::new(
                        "tok-1",
                        Callback::from_pairs([("transactionId", "tok-1")]),
                    ),
                )
                .await
                .unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Transient, "{error}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_charged_amount_that_differs_from_the_invoice_is_refused() {
        with_env(vars(), || async {
            let _http = gateway(
                vec![(INQUIRY, inquiry_answer("Success", 90_000))],
                login_answer,
            );
            let error = Driver::verify(
                &driver().await,
                &VerifyRequest::new("tok-1", Callback::from_pairs([("transactionId", "tok-1")]))
                    .with_invoice(invoice()),
            )
            .await
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
            assert_eq!(error.transaction_id(), Some("tok-1"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_names_the_charge_by_its_transaction_token() {
        with_env(vars(), || async {
            let driver = driver().await;

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("transactionId", "tok-1")]))
                    .unwrap(),
                "tok-1"
            );
            let error = driver
                .extract_transaction_id(&Callback::from_pairs([("token", "tok-1")]))
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);
            assert_eq!(error.gateway(), Some("daric"));
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_setting_is_named() {
        for missing in [
            "MULTIPAY_DARIC_API_KEY",
            "MULTIPAY_DARIC_USERNAME",
            "MULTIPAY_DARIC_PASSWORD",
            "MULTIPAY_DARIC_CALLBACK_URL",
        ] {
            let vars: Vec<(String, String)> = vars()
                .into_iter()
                .filter(|(name, _)| name != missing)
                .collect();
            with_env(vars, || async {
                let error = Daric::new(
                    laravel::config().section::<DaricConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{missing}");
                assert!(error.message().contains(missing), "{error}");
                assert_eq!(error.gateway(), Some("daric"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn a_login_token_is_asked_for_once_until_the_gateway_rejects_it() {
        with_env(vars(), || async {
            let http = client::fake()
                .with("app.omidboom.ir/api/v1/Login", login_answer())
                .with(
                    "app.omidboom.ir/api/v1/express/Inquiry",
                    client::sequence()
                        .push(401)
                        .push(inquiry_answer("Success", 100_000))
                        .push(inquiry_answer("Success", 100_000)),
                );
            let driver = driver().await;

            assert_eq!(
                Driver::status(&driver, "tok-1").await.unwrap_err().kind(),
                ErrorKind::AuthFailed
            );
            Driver::status(&driver, "tok-1").await.unwrap();
            Driver::status(&driver, "tok-1").await.unwrap();
            assert_eq!(
                sent(&http, LOGIN),
                2,
                "a rejected token is asked for again, then kept"
            );
            assert!(!format!("{driver:?}").contains("key"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_refund_is_whole_or_partial() {
        with_env(vars(), || async {
            let http = client::fake()
                .with("app.omidboom.ir/api/v1/Login", login_answer())
                .with("app.omidboom.ir/api/v1/express/Refund", json!({ "Status": "Success" }))
                .with(
                    "app.omidboom.ir/api/v1/express/PartialRefund",
                    json!({ "Status": "Success", "TransactionToken": "tok-2" }),
                );
            let driver = driver().await;

            let whole = Driver::refund(&driver, &RefundRequest::new("tok-1")).await.unwrap();
            assert_eq!(whole, RefundResult::new("tok-1"));
            http.assert_sent(|request| {
                request.url() == REFUND
                    && request.header("authorization") == Some("Bearer tok")
                    && request.json::<Value>().unwrap() == json!({ "TransactionToken": "tok-1" })
            });

            let partial = Driver::refund(
                &driver,
                &RefundRequest::new("tok-1").with_amount(Money::from_minor(2_000, Currency::Irt)),
            )
            .await
            .unwrap();
            assert_eq!(partial.reference_id.as_deref(), Some("tok-2"), "a partial refund answers a new token");
            assert_eq!(partial.amount, Some(Money::from_minor(20_000, Currency::Irr)));
            http.assert_sent(|request| {
                request.url() == PARTIAL_REFUND
                    && request.json::<Value>().unwrap()
                        == json!({ "TransactionToken": "tok-1", "RefundAmount": 20_000 })
            });

            let refused = gateway(
                vec![(REFUND, json!({ "Status": "Failed", "message": "window closed", "errorKey": "EXPIRED" }))],
                login_answer,
            );
            let error = Driver::refund(&driver, &RefundRequest::new("tok-1")).await.unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Refused);
            assert_eq!(error.provider_code(), Some("EXPIRED"));
            assert_eq!(error.stage(), Stage::Refund);
            assert_eq!(error.transaction_id(), Some("tok-1"));
            drop(refused);
        })
        .await;
    }

    #[tokio::test]
    async fn a_balance_is_read_in_rials() {
        with_env(
            vars()
                .into_iter()
                .chain([
                    ("MULTIPAY_DARIC_WALLET_CODE".to_owned(), "5800000000000000".to_owned()),
                    ("MULTIPAY_DARIC_MOBILE".to_owned(), "09121234567".to_owned()),
                ])
                .collect(),
            || async {
                let http = gateway(
                    vec![(BALANCE, json!({ "Status": "Success", "Balance": "166000000", "WalletName": "wallet" }))],
                    login_answer,
                );
                let balance = Driver::balance(&driver().await).await.unwrap();

                assert_eq!(balance.amount, Money::from_minor(166_000_000, Currency::Irr));
                http.assert_sent(|request| {
                    request.url() == BALANCE
                        && request.json::<Value>().unwrap()
                            == json!({ "WalletCode": "5800000000000000", "Mobile": "09121234567" })
                });
            },
        )
        .await;

        with_env(vars(), || async {
            let error = Driver::balance(&driver().await).await.unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Config);
            assert!(
                error.message().contains("MULTIPAY_DARIC_WALLET_CODE"),
                "{error}"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_sign_in_that_is_not_success_is_refused_even_with_a_token() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                "app.omidboom.ir/api/v1/Login",
                json!({
                    "Status": "Failed",
                    "token": "stale",
                    "message": "invalid credentials",
                    "errorKey": "BadCredentials",
                }),
            );
            let error = Driver::status(&driver().await, "tok-1").await.unwrap_err();

            assert_eq!(error.kind(), ErrorKind::AuthFailed);
            assert_eq!(error.stage(), Stage::Status);
            assert_eq!(error.provider_code(), Some("BadCredentials"));
            assert_eq!(error.message(), "invalid credentials");
        })
        .await;
    }

    #[tokio::test]
    async fn a_status_read_maps_the_gateway_word() {
        with_env(vars(), || async {
            let _http = client::fake()
                .with("app.omidboom.ir/api/v1/Login", login_answer())
                .with(
                    "app.omidboom.ir/api/v1/express/Inquiry",
                    client::sequence()
                        .push(inquiry_answer("Success", 100_000))
                        .push(inquiry_answer("OTP", 0))
                        .push(inquiry_answer("Revert", 0))
                        .push(inquiry_answer("Mystery", 0)),
                );
            let driver = driver().await;

            let paid = Driver::status(&driver, "tok-1").await.unwrap();
            assert_eq!(
                paid,
                StatusResult {
                    transaction_id: "tok-1".to_owned(),
                    status: PaymentStatus::Paid,
                    provider_status: Some("Success".to_owned()),
                    amount: Some(Money::from_minor(100_000, Currency::Irr)),
                }
            );
            assert_eq!(
                Driver::status(&driver, "tok-1").await.unwrap().status,
                PaymentStatus::Pending
            );
            assert_eq!(
                Driver::status(&driver, "tok-1").await.unwrap().status,
                PaymentStatus::Refunded
            );
            let unknown = Driver::status(&driver, "tok-1").await.unwrap_err();
            assert_eq!(unknown.kind(), ErrorKind::Refused);
            assert_eq!(unknown.provider_code(), Some("Mystery"));
        })
        .await;
    }
}
