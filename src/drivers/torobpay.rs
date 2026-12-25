//! The `torobpay` gateway: buy now, pay later through TorobPay's online-merchant API.
//!
//! Ported from Shetabit Multipay's `TorobPay` driver and the Ecommerce module's
//! `TorobPayHttpHelper`. The API mirrors SnappPay's, with its own error body, sign-in form and
//! base address, so nothing here is shared with the SnappPay driver.

use std::fmt;
use std::time::Duration;

use laravel::http::client;
use serde_json::{Value, json};

use crate::config::{Settings, TorobPayConfig};
use crate::drivers::support::{self, Stakes, TokenCache};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::money::{Currency, Money};
use crate::types::{
    Callback, CancelResult, EligibilityRequest, EligibilityResult, Invoice, LineItem,
    PaymentAction, PaymentStatus, PurchaseResult, Receipt, ReverseResult, SettleRequest,
    SettleResult, StatusResult, UpdateCartRequest, UpdateCartResult, VerifyRequest,
};

const CAPABILITIES: &[Capability] = &[
    Capability::Eligible,
    Capability::Purchase,
    Capability::Verify,
    Capability::Settle,
    Capability::Reverse,
    Capability::Cancel,
    Capability::Update,
    Capability::Status,
];

/// The gateway API's address, the one Shetabit Multipay's config ships with.
/// `MULTIPAY_TOROBPAY_API_URL` replaces it.
const BASE_URL: &str = "https://cpg.torobpay.com";

const OAUTH: &str = "/api/online/v1/oauth/token";
const ELIGIBLE: &str = "/api/online/offer/v1/eligible";
const TOKEN: &str = "/api/online/payment/v1/token";
const VERIFY: &str = "/api/online/payment/v1/verify";
const SETTLE: &str = "/api/online/payment/v1/settle";
const REVERT: &str = "/api/online/payment/v1/revert";
const STATUS: &str = "/api/online/payment/v1/status";
const CANCEL: &str = "/api/online/payment/v1/cancel";
const UPDATE: &str = "/api/online/payment/v1/update";

const CALLBACK_VARIABLE: &str = "MULTIPAY_TOROBPAY_CALLBACK_URL";
const API_VARIABLE: &str = "MULTIPAY_TOROBPAY_API_URL";

/// The gateway that finances a basket and the buyer pays back later.
pub struct TorobPay {
    config: TorobPayConfig,
    /// The gateway API's address, without a trailing slash.
    base: String,
    timeout: Duration,
    tokens: TokenCache,
}

impl TorobPay {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "torobpay";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`] error naming the variable
    /// when a credential is unset, or when the callback or API address isn't an absolute `http://`
    /// or `https://` one.
    pub fn new(config: TorobPayConfig, settings: &Settings) -> Result<Self> {
        let unset = |variable: &str, what: &str| {
            Error::config(format!(
                "`{variable}` is unset, so the gateway has no {what}"
            ))
            .with_gateway(Self::NAME)
        };
        let blank = |value: Option<&str>| value.is_none_or(|value| value.trim().is_empty());
        let secret = |secret: Option<&crate::secret::Secret>| secret.is_none_or(|s| s.is_empty());

        if blank(config.username.as_deref()) {
            return Err(unset("MULTIPAY_TOROBPAY_USERNAME", "account to sign in as"));
        }
        if secret(config.password.as_ref()) {
            return Err(unset(
                "MULTIPAY_TOROBPAY_PASSWORD",
                "password to sign in with",
            ));
        }
        if blank(config.client_id.as_deref()) {
            return Err(unset("MULTIPAY_TOROBPAY_CLIENT_ID", "OAuth2 client"));
        }
        if secret(config.client_secret.as_ref()) {
            return Err(unset(
                "MULTIPAY_TOROBPAY_CLIENT_SECRET",
                "OAuth2 client secret",
            ));
        }
        let base = match config
            .api_url
            .as_deref()
            .filter(|url| !url.trim().is_empty())
        {
            Some(url) => crate::config::checked_address(Some(url), API_VARIABLE)?.to_owned(),
            None => BASE_URL.to_owned(),
        };
        if config.callback_url.is_some() {
            crate::config::checked_address(config.callback_url.as_deref(), CALLBACK_VARIABLE)?;
        }

        Ok(Self {
            config,
            base: base.trim_end_matches('/').to_owned(),
            timeout: http::timeout(settings.timeout_seconds),
            tokens: TokenCache::new(),
        })
    }

    /// The gateway's access token: the one kept, or one asked for at `stage`, so a sign-in that
    /// fails before money moves is never uncertain.
    async fn token(&self, stage: Stage) -> Result<String> {
        self.tokens
            .token(async {
                let empty = "";
                let request = http::client()
                    .post(format!("{}{OAUTH}", self.base))
                    .basic_auth(
                        self.config.client_id.as_deref().unwrap_or(empty),
                        self.config
                            .client_secret
                            .as_ref()
                            .map(|secret| secret.expose())
                            .unwrap_or(empty),
                    )
                    // The gateway's sign-in takes the username and password as a JSON body,
                    // without a grant type, as the PHP driver and helper send it.
                    .json(json!({
                        "username": self.config.username.as_deref().unwrap_or(empty),
                        "password": self
                            .config
                            .password
                            .as_ref()
                            .map(|secret| secret.expose())
                            .unwrap_or(empty),
                    }))
                    .timeout(self.timeout);
                let body = send_json(stage, Stakes::MovesNothing, request).await?;
                let access = support::text_of(&body, &["access_token"])
                    .filter(|token| !token.is_empty())
                    .ok_or_else(|| {
                        Error::new(
                            ErrorKind::AuthFailed,
                            stage,
                            "the gateway's sign-in answer names no access token",
                        )
                        .with_gateway(Self::NAME)
                    })?
                    .into_owned();
                // ponytail: a lifetime the gateway doesn't send is read as five minutes; the
                // token is asked for again sooner, never sent after it ran out.
                let lifetime = support::integer_of(&body, &["expires_in"])
                    .unwrap_or(300)
                    .max(60);

                Ok((access, Duration::from_secs(lifetime as u64)))
            })
            .await
    }

    /// Send a payment request with the kept token and read the gateway's response.
    async fn payment(
        &self,
        stage: Stage,
        stakes: Stakes,
        path: &str,
        body: &Value,
    ) -> Result<Value> {
        let request = http::client()
            .post(format!("{}{path}", self.base))
            .token(self.token(stage).await?)
            .header("Accept", "application/json")
            .json(body)
            .timeout(self.timeout);

        send_json(stage, stakes, request)
            .await
            .map_err(|error| self.expire(error))
            .and_then(|answer| response(&answer, stage, stakes))
    }

    /// Send a query the gateway answers with the kept token.
    async fn read(
        &self,
        stage: Stage,
        stakes: Stakes,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<Value> {
        let request = http::client()
            .get(format!("{}{path}", self.base))
            .token(self.token(stage).await?)
            .header("Accept", "application/json")
            .query(query)
            .timeout(self.timeout);

        send_json(stage, stakes, request)
            .await
            .map_err(|error| self.expire(error))
            .and_then(|answer| response(&answer, stage, stakes))
    }

    /// A token the gateway stopped accepting is dropped, so the next request asks for another.
    fn expire(&self, error: Error) -> Error {
        if error.http_status() == Some(401) {
            self.tokens.forget();
        }

        error
    }
}

impl Driver for TorobPay {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("paymentToken")
            .filter(|token| !token.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `paymentToken`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let basket = Basket::of(invoice)?;
            let mobile = support::mobile(invoice)
                .ok_or_else(|| invalid("the invoice needs the buyer's `mobile` detail"))?;
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                CALLBACK_VARIABLE,
            )?;
            let mut body = json!({
                "amount": basket.payable()?,
                "mobile": mobile,
                "returnURL": callback,
                "paymentMethodTypeDto": "INSTALLMENT",
                "cartList": basket.carts,
            });
            if let Some(id) = &invoice.transaction_id {
                body["transactionId"] = Value::from(id.as_str());
            }
            basket.add(&mut body);

            let answer = self
                .payment(Stage::Purchase, Stakes::MovesNothing, TOKEN, &body)
                .await?;
            let payment_token = required(&answer, "paymentToken", Stage::Purchase)?;
            let payment_page = support::text_of(&answer, &["paymentPageUrl"])
                .ok_or_else(|| invalid("the gateway's answer names no payment page"))?;

            Ok(PurchaseResult {
                transaction_id: payment_token,
                action: PaymentAction::Redirect(page(&payment_page)?),
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let id = &request.transaction_id;
            let at = |error: Error| error.with_transaction_id(id);

            if cancelled(&request.callback) {
                return Err(
                    Error::new(ErrorKind::UserCancelled, Stage::Verify, CANCELLED)
                        .with_gateway(Self::NAME)
                        .with_transaction_id(id),
                );
            }
            let answer = self
                .payment(
                    Stage::Verify,
                    Stakes::MovesMoney,
                    VERIFY,
                    &json!({ "paymentToken": id }),
                )
                .await
                .map_err(at)?;

            let mut receipt = Receipt::new(id);
            receipt.reference_id = support::text_of(&answer, &["transactionId"]).map(String::from);
            receipt.card_pan_masked = support::text_of(&answer, &["cardPan"]).map(String::from);
            receipt.amount = support::paid(
                Self::NAME,
                request,
                support::integer_of(&answer, &["amount"]),
            )
            .map_err(at)?;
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

    fn settle<'a>(&'a self, request: &'a SettleRequest) -> BoxFuture<'a, Result<SettleResult>> {
        Box::pin(async move {
            let answer = self
                .payment(
                    Stage::Settle,
                    Stakes::MovesMoney,
                    SETTLE,
                    &json!({ "paymentToken": request.transaction_id }),
                )
                .await
                .map_err(|error| error.with_transaction_id(&request.transaction_id))?;
            let mut settled = SettleResult::new(&request.transaction_id);
            settled.reference_id = support::text_of(&answer, &["transactionId"]).map(String::from);
            settled.amount = amount(&answer);

            Ok(settled)
        })
    }

    fn reverse<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<ReverseResult>> {
        Box::pin(async move {
            self.payment(
                Stage::Reverse,
                Stakes::MovesMoney,
                REVERT,
                &json!({ "paymentToken": transaction_id }),
            )
            .await
            .map_err(|error| error.with_transaction_id(transaction_id))?;

            Ok(ReverseResult {
                transaction_id: transaction_id.to_owned(),
                reversed: true,
            })
        })
    }

    fn cancel<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<CancelResult>> {
        Box::pin(async move {
            self.payment(
                Stage::Cancel,
                Stakes::MovesMoney,
                CANCEL,
                &json!({ "paymentToken": transaction_id }),
            )
            .await
            .map_err(|error| error.with_transaction_id(transaction_id))?;

            Ok(CancelResult {
                transaction_id: transaction_id.to_owned(),
                cancelled: true,
            })
        })
    }

    fn status<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<StatusResult>> {
        Box::pin(async move {
            let answer = self
                .read(
                    Stage::Status,
                    Stakes::MovesMoney,
                    STATUS,
                    &[("paymentToken", transaction_id)],
                )
                .await
                .map_err(|error| error.with_transaction_id(transaction_id))?;
            let word = support::text_of(&answer, &["status"]).map(|word| word.to_ascii_uppercase());

            Ok(StatusResult {
                transaction_id: transaction_id.to_owned(),
                status: word
                    .as_deref()
                    .map_or(PaymentStatus::Unknown, payment_status),
                provider_status: word,
                amount: amount(&answer),
            })
        })
    }

    fn eligible<'a>(
        &'a self,
        request: &'a EligibilityRequest,
    ) -> BoxFuture<'a, Result<EligibilityResult>> {
        Box::pin(async move {
            let amount = total(&request.invoice)?.to_decimal_string();
            let answer = self
                .read(
                    Stage::Eligible,
                    Stakes::MovesNothing,
                    ELIGIBLE,
                    &[("amount", amount.as_str())],
                )
                .await;

            eligibility(answer)
        })
    }

    fn update<'a>(
        &'a self,
        request: &'a UpdateCartRequest,
    ) -> BoxFuture<'a, Result<UpdateCartResult>> {
        Box::pin(async move {
            let basket = Basket::of(&request.invoice)?;
            let mut body = json!({
                "amount": basket.payable()?,
                "paymentMethodTypeDto": "INSTALLMENT",
                "paymentToken": request.transaction_id,
                "cartList": basket.carts,
            });
            basket.add(&mut body);
            let answer = self
                .payment(Stage::Update, Stakes::MovesNothing, UPDATE, &body)
                .await
                .map_err(|error| error.with_transaction_id(&request.transaction_id))?;
            let action = match support::text_of(&answer, &["paymentPageUrl"]) {
                Some(payment_page) => Some(PaymentAction::Redirect(page(&payment_page)?)),
                None => None,
            };

            Ok(UpdateCartResult {
                transaction_id: request.transaction_id.clone(),
                action,
            })
        })
    }
}

impl fmt::Debug for TorobPay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TorobPay")
            .field("base", &self.base)
            .field("username", &set(self.config.username.as_deref()))
            .field("client_id", &set(self.config.client_id.as_deref()))
            .finish_non_exhaustive()
    }
}

fn set(value: Option<&str>) -> &'static str {
    if value.is_some_and(|value| !value.is_empty()) {
        "set"
    } else {
        "missing"
    }
}

/// The gateway's answer to a request about a payment.
const CANCELLED: &str = "the buyer left the gateway without completing the payment";

fn invalid(message: impl Into<String>) -> Error {
    Error::validation(Stage::Purchase, message).with_gateway(TorobPay::NAME)
}

/// The invoice's amount in rials.
fn total(invoice: &Invoice) -> Result<Money> {
    invoice
        .check()
        .and_then(|total| total.to_rial())
        .map_err(|error| error.with_gateway(TorobPay::NAME))
}

/// The basket the gateway finances: its carts and the parts paid outside it, all in rials.
struct Basket {
    /// The invoice total, which the carts' `totalAmount` add up to.
    total: i64,
    /// The carts, with every amount in rials.
    carts: Value,
    /// The part the buyer pays from the application's wallet or credit, when the invoice names one.
    external: Option<i64>,
    /// The part the application takes off the price, when the invoice names one.
    discount: Option<i64>,
}

impl Basket {
    /// The invoice's `cartList` detail when it has one, or one cart built from its lines.
    fn of(invoice: &Invoice) -> Result<Self> {
        let total = invoice
            .check()
            .map_err(|error| error.with_gateway(TorobPay::NAME))?;
        // A detail amount is in the invoice's currency, as the PHP driver's `currency` setting
        // decides for every amount at once, so it's turned into rials the way the total is.
        let factor = if total.currency() == Currency::Irt {
            10
        } else {
            1
        };
        let rials = total
            .to_rial()
            .map_err(|error| error.with_gateway(TorobPay::NAME))?
            .minor();
        let part = |name: &str| match support::detail(invoice, &[name]) {
            None => Ok(None),
            Some(value) if value.is_null() => Ok(None),
            Some(value) => support::integer(value)
                .and_then(|minor| minor.checked_mul(factor))
                .map(Some)
                .ok_or_else(|| invalid(format!("the invoice's `{name}` isn't a whole amount"))),
        };
        let carts = match support::detail(invoice, &["cartList"]) {
            None => from_lines(invoice, rials)?,
            Some(value) if value.is_null() => from_lines(invoice, rials)?,
            Some(list @ Value::Array(_)) => scale(list.clone(), factor)?,
            // One cart given on its own, which the PHP driver wraps in a list.
            Some(cart @ Value::Object(_)) => scale(json!([cart]), factor)?,
            Some(_) => {
                return Err(invalid(
                    "the invoice's `cartList` is a list of carts, each with `cartItems`",
                ));
            }
        };

        Ok(Self {
            total: rials,
            carts,
            external: part("externalSourceAmount")?,
            discount: part("discountAmount")?,
        })
    }

    /// What the gateway finances: the invoice total minus the parts paid outside it, which the
    /// carts' `totalAmount` still add up to.
    fn payable(&self) -> Result<i64> {
        let payable = self.total - self.external.unwrap_or(0) - self.discount.unwrap_or(0);

        if payable > 0 {
            Ok(payable)
        } else {
            Err(invalid(
                "after the external source and the discount, nothing is left for the gateway to finance",
            ))
        }
    }

    /// Add the parts paid outside the gateway, when the invoice names them.
    fn add(&self, body: &mut Value) {
        if let Some(external) = self.external {
            body["externalSourceAmount"] = json!(external);
        }
        if let Some(discount) = self.discount {
            body["discountAmount"] = json!(discount);
        }
    }
}

/// One cart from the invoice's lines, or one item for the whole amount when there are none.
fn from_lines(invoice: &Invoice, total: i64) -> Result<Value> {
    let cart_id = invoice.transaction_id.as_deref().unwrap_or("cart");
    let mut items = Vec::new();
    for line in &invoice.items {
        items.push(line_item(line)?);
    }
    if items.is_empty() {
        items.push(json!({
            "id": cart_id,
            "name": "Order",
            "count": 1,
            "amount": total,
            "commissionType": 100,
        }));
    }

    Ok(json!([{
        "cartId": cart_id,
        "totalAmount": total,
        "shippingAmount": 0,
        "taxAmount": 0,
        "isShipmentIncluded": true,
        "isTaxIncluded": true,
        "cartItems": items,
    }]))
}

fn line_item(line: &LineItem) -> Result<Value> {
    let amount = line
        .unit_price
        .to_rial()
        .map_err(|error| error.with_gateway(TorobPay::NAME))?
        .minor();
    let mut item = json!({
        "id": line.id,
        "name": line.name,
        "count": line.quantity,
        "amount": amount,
        "commissionType": 100,
    });
    if let Some(category) = &line.categories {
        item["category"] = Value::from(category.as_str());
    }

    Ok(item)
}

/// Multiply the amounts of the carts the invoice carries by the factor that turns their currency
/// into rials, as the PHP driver's `normalizerCartList` does. One cart given as an object is
/// wrapped in a list, as the PHP driver wraps it.
fn scale(cart: Value, factor: i64) -> Result<Value> {
    let amount = |value: &Value| -> Result<Value> {
        support::integer(value)
            .and_then(|minor| minor.checked_mul(factor))
            .map(|minor| json!(minor))
            .ok_or_else(|| invalid("a `cartList` amount isn't a whole amount"))
    };
    match cart {
        Value::Array(carts) => Ok(Value::Array(
            carts
                .into_iter()
                .map(|cart| scale(cart, factor))
                .collect::<Result<Vec<_>>>()?,
        )),
        Value::Object(_) if factor == 1 => Ok(cart),
        Value::Object(_) => {
            let mut scaled = cart;
            let object = scaled
                .as_object_mut()
                .ok_or_else(|| invalid("a cart is an object"))?;
            for name in ["shippingAmount", "taxAmount", "totalAmount"] {
                if let Some(value) = object.get_mut(name)
                    && !value.is_null()
                {
                    *value = amount(value)?;
                }
            }
            if let Some(items) = object.get_mut("cartItems").and_then(Value::as_array_mut) {
                for item in items {
                    if let Some(value) = item.get_mut("amount") {
                        *value = amount(value)?;
                    }
                }
            }

            Ok(scaled)
        }
        other => Ok(other),
    }
}

fn amount(answer: &Value) -> Option<Money> {
    support::integer_of(answer, &["amount"]).map(|rial| Money::from_minor(rial, Currency::Irr))
}

/// A text the gateway's answer has to name.
fn required(answer: &Value, name: &str, stage: Stage) -> Result<String> {
    support::text_of(answer, &[name])
        .map(String::from)
        .ok_or_else(|| {
            Error::new(
                ErrorKind::Refused,
                stage,
                format!("the gateway's answer names no `{name}`"),
            )
            .with_gateway(TorobPay::NAME)
        })
}

/// The gateway's payment page, which a browser can only open over `http` or `https`.
fn page(address: &str) -> Result<String> {
    url::Url::parse(address.trim())
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https"))
        .map(|_| address.trim().to_owned())
        .ok_or_else(|| {
            invalid("the gateway's payment page isn't an `http://` or `https://` address")
        })
}

/// Whether the gateway returned the buyer without a payment: a `FAILED` state, as the gateway
/// sends, or a `cancel` flag.
fn cancelled(callback: &Callback) -> bool {
    callback.flagged("cancel")
        || callback
            .get("state")
            .is_some_and(|state| state.eq_ignore_ascii_case("FAILED"))
}

/// The payment's state as this crate names it.
fn payment_status(word: &str) -> PaymentStatus {
    match word {
        "VERIFY" | "SUCCESSFUL_PAYMENT" | "PAID" => PaymentStatus::Paid,
        "SETTLE" | "SETTLED" => PaymentStatus::Settled,
        "REVERT" | "REVERTED" => PaymentStatus::Reversed,
        "CANCEL" | "CANCELLED" => PaymentStatus::Cancelled,
        "FAILED" => PaymentStatus::Failed,
        "PENDING" => PaymentStatus::Pending,
        _ => PaymentStatus::Unknown,
    }
}

/// The gateway's error object: `errorData`, or `error` when `errorData` is absent or empty.
fn error_of(body: &Value) -> Option<&Value> {
    ["errorData", "error"].into_iter().find_map(|name| {
        support::field(body, &[name])
            .filter(|value| value.as_object().is_none_or(|object| !object.is_empty()))
    })
}

/// The cancel and update lifecycle errors, which the PHP helper explains in place of the
/// gateway's own message.
fn lifecycle_message(code: &str) -> Option<&'static str> {
    match code {
        "1054" => Some(
            "ترب پی - پنجره ۳۰ روزه ویرایش/لغو سفارش منقضی شده است و این تراکنش دیگر از طریق API قابل مرجوع کردن نیست؛ مرجوعی باید از پنل پذیرندگان ترب‌پی درخواست شود.",
        ),
        "1053" => Some("ترب پی - وضعیت سفارش قابل تغییر نیست."),
        _ => None,
    }
}

/// Send a request and read its answer as JSON, reading the gateway's error body from a
/// non-`2xx` answer so its message and code are kept, as the PHP helper does.
async fn send_json(stage: Stage, stakes: Stakes, request: client::PendingRequest) -> Result<Value> {
    let classified = if stakes == Stakes::MovesNothing {
        Stage::Validation
    } else {
        stage
    };
    let response = request.send().await.map_err(|error| {
        http::classify_transport(TorobPay::NAME, classified, error).with_stage(stage)
    })?;
    if response.successful() {
        return support::json_of(TorobPay::NAME, stage, stakes, &response);
    }

    let body: Option<Value> = serde_json::from_slice(response.bytes()).ok();
    let failure = body.as_ref().and_then(error_of);
    let code = failure.and_then(|failure| support::text_of(failure, &["errorCode", "code"]));
    let message = code
        .as_deref()
        .and_then(lifecycle_message)
        .map(str::to_owned)
        .or_else(|| {
            failure
                .and_then(|failure| support::text_of(failure, &["message"]))
                .map(|message| message.into_owned())
        })
        .unwrap_or_else(|| String::from_utf8_lossy(response.bytes()).into_owned());

    Err(http::classify_http_status(
        TorobPay::NAME,
        classified,
        response.status().as_u16(),
        code.as_deref(),
        &message,
    )
    .with_stage(stage))
}

/// The `response` object of an answer the gateway gave `2xx`, or its refusal.
fn response(body: &Value, stage: Stage, stakes: Stakes) -> Result<Value> {
    if support::flag_of(body, &["successful"]) == Some(false) {
        // The gateway's error is `errorData` with an `errorCode`, or `error` with a `code`, as
        // its two generations of the API spell it.
        let error = error_of(body).unwrap_or(&Value::Null);
        let code = support::text_of(error, &["errorCode", "code"]);
        let message = code
            .as_deref()
            .and_then(lifecycle_message)
            .map(str::to_owned)
            .or_else(|| support::text_of(error, &["message"]).map(|message| message.into_owned()))
            .map_or_else(
                || String::from("the gateway refused the request"),
                |message| http::summarize(&message),
            );
        let mut refusal =
            Error::new(ErrorKind::Refused, stage, message).with_gateway(TorobPay::NAME);
        if let Some(code) = code {
            refusal = refusal.with_provider_code(code.as_ref());
        }

        return Err(refusal);
    }
    let answer = support::field(body, &["response"]);

    match (support::flag_of(body, &["successful"]), answer) {
        (Some(true), _) | (_, Some(Value::Object(_))) => Ok(answer.cloned().unwrap_or(Value::Null)),
        _ => Err(Error::new(
            if stakes == Stakes::MovesMoney && stage.moves_money() {
                ErrorKind::Uncertain
            } else {
                ErrorKind::Transient
            },
            stage,
            "the gateway's answer names no response",
        )
        .with_gateway(TorobPay::NAME)),
    }
}

/// Whether the gateway takes a payment: a refusal is an answer, not a failure.
fn eligibility(answer: Result<Value>) -> Result<EligibilityResult> {
    match answer {
        Ok(answer) if support::flag_of(&answer, &["eligible"]) == Some(true) => {
            Ok(EligibilityResult::eligible())
        }
        Ok(_) => Ok(EligibilityResult::refused(
            "the gateway doesn't take this payment",
        )),
        Err(error) if error.kind() == ErrorKind::Refused => {
            Ok(EligibilityResult::refused(http::summarize(error.message())))
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use laravel::http::client;

    use super::*;
    use crate::drivers::testing::{settings, with_env};

    const ENV: &[(&str, &str)] = &[
        ("MULTIPAY_TOROBPAY_USERNAME", "u"),
        ("MULTIPAY_TOROBPAY_PASSWORD", "p"),
        ("MULTIPAY_TOROBPAY_CLIENT_ID", "id"),
        ("MULTIPAY_TOROBPAY_CLIENT_SECRET", "secret"),
        (
            "MULTIPAY_TOROBPAY_CALLBACK_URL",
            "https://shop.test/callback",
        ),
        ("MULTIPAY_TOROBPAY_API_URL", "https://gateway.test/"),
    ];

    fn vars(without: &str) -> Vec<(String, String)> {
        ENV.iter()
            .filter(|(variable, _)| *variable != without)
            .map(|(variable, value)| ((*variable).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn gateway() -> client::HttpFake {
        client::fake()
            .with(
                "online/v1/oauth/token",
                json!({ "access_token": "oauth-token", "expires_in": 3600 }),
            )
            .with(
                "payment/v1/token",
                json!({ "successful": true, "response": {
                    "paymentToken": "PT-1",
                    "paymentPageUrl": "https://pay.test/checkout?paymentToken=PT-1",
                }}),
            )
            .with(
                "payment/v1/verify",
                json!({ "successful": true, "response": {
                    "transactionId": "TX-9", "amount": 100_000, "status": "VERIFY",
                }}),
            )
            .with(
                "payment/v1/settle",
                json!({ "successful": true, "response": {
                    "transactionId": "TX-9", "amount": 100_000, "status": "SETTLE",
                }}),
            )
            .with(
                "payment/v1/revert",
                json!({ "successful": true, "response": { "status": "REVERT" } }),
            )
            .with(
                "payment/v1/cancel",
                json!({ "successful": true, "response": { "status": "CANCEL" } }),
            )
            .with(
                "payment/v1/update",
                json!({ "successful": true, "response": { "paymentToken": "PT-1" } }),
            )
            .with(
                "payment/v1/status*",
                json!({ "successful": true, "response": {
                    "transactionId": "TX-9", "status": "SETTLE", "amount": 100_000,
                }}),
            )
            .with(
                "offer/v1/eligible*",
                json!({ "successful": true, "response": { "eligible": true } }),
            )
    }

    fn config() -> TorobPayConfig {
        laravel::config().section::<TorobPayConfig>().clone()
    }

    /// A basket of 10,000 tomans, 1,000 of which the buyer pays from the application's wallet.
    fn invoice() -> Invoice {
        Invoice::new()
            .item(LineItem::new(
                "1",
                "Book",
                Money::from_minor(6_000, Currency::Irt),
            ))
            .item(
                LineItem::new("2", "Pen", Money::from_minor(2_000, Currency::Irt))
                    .with_quantity(2)
                    .unwrap(),
            )
            .detail("mobile", "09121234567")
            .detail("externalSourceAmount", 1_000)
            .transaction_id("ORDER-1")
    }

    fn callback(pairs: &[(&str, &str)]) -> Callback {
        Callback::from_pairs(pairs.iter().copied())
    }

    #[tokio::test]
    async fn a_purchase_signs_in_once_and_redirects_to_the_gateways_page() {
        with_env(vars(""), || async {
            let http = gateway();
            let driver = TorobPay::new(config(), &settings()).unwrap();
            let first = Driver::purchase(&driver, &invoice()).await.unwrap();
            let second = Driver::purchase(&driver, &invoice()).await.unwrap();

            assert_eq!(first, second);
            assert_eq!(first.transaction_id, "PT-1");
            assert_eq!(
                first.action,
                PaymentAction::Redirect("https://pay.test/checkout?paymentToken=PT-1".into())
            );
            let basic = format!(
                "Basic {}",
                base64::prelude::BASE64_STANDARD.encode("id:secret")
            );
            let sent = http.sent();
            let signed_in = sent.iter().filter(|request| {
                request.url() == "https://gateway.test/api/online/v1/oauth/token"
                    && request.header("authorization") == Some(basic.as_str())
                    && request.header("content-type") == Some("application/json")
                    && request.json::<Value>().ok()
                        == Some(json!({ "username": "u", "password": "p" }))
            });
            assert_eq!(signed_in.count(), 1, "the token is asked for once");
            http.assert_sent(|request| {
                request.url() == "https://gateway.test/api/online/payment/v1/token"
                    && request.header("authorization") == Some("Bearer oauth-token")
                    && request.json::<Value>().unwrap()
                        == json!({
                            "amount": 90_000,
                            "mobile": "+989121234567",
                            "returnURL": "https://shop.test/callback",
                            "paymentMethodTypeDto": "INSTALLMENT",
                            "transactionId": "ORDER-1",
                            "externalSourceAmount": 10_000,
                            "cartList": [{
                                "cartId": "ORDER-1",
                                "totalAmount": 100_000,
                                "shippingAmount": 0,
                                "taxAmount": 0,
                                "isShipmentIncluded": true,
                                "isTaxIncluded": true,
                                "cartItems": [
                                    { "id": "1", "name": "Book", "count": 1, "amount": 60_000, "commissionType": 100 },
                                    { "id": "2", "name": "Pen", "count": 2, "amount": 20_000, "commissionType": 100 },
                                ],
                            }],
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_purchase_without_a_mobile_or_a_usable_page_is_refused() {
        with_env(vars(""), || async {
            let nothing = client::fake();
            let driver = TorobPay::new(config(), &settings()).unwrap();

            let no_mobile = Driver::purchase(&driver, &Invoice::new().amount(Money::from_minor(1_000, Currency::Irr)))
                .await
                .unwrap_err();

            assert_eq!(no_mobile.kind(), ErrorKind::Validation);
            assert!(no_mobile.message().contains("`mobile`"), "{no_mobile}");
            nothing.assert_nothing_sent();
            drop(nothing);
            let script_page = client::fake()
                .with("online/v1/oauth/token", json!({ "access_token": "t" }))
                .with(
                "payment/v1/token",
                json!({ "successful": true, "response": { "paymentToken": "PT-1", "paymentPageUrl": "javascript:alert(1)" } }),
            );
            let script = Driver::purchase(&driver, &invoice()).await.unwrap_err();

            assert_eq!(script.kind(), ErrorKind::Validation);
            assert_eq!(script.stage(), Stage::Purchase);
            assert!(script.message().contains("http"), "{script}");
            script_page.assert_sent(|request| request.url().contains("payment/v1/token"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_cart_list_the_invoice_carries_is_sent_in_rials() {
        with_env(vars(""), || async {
            let http = gateway();
            let driver = TorobPay::new(config(), &settings()).unwrap();
            let carried = Invoice::new()
                .amount(Money::from_minor(10_000, Currency::Irt))
                .detail("mobile", "09121234567")
                .detail(
                    "cartList",
                    json!({
                        "cartId": 7, "totalAmount": 10_000, "shippingAmount": 500,
                        "cartItems": [{ "id": 1, "amount": 9_500 }],
                    }),
                );

            Driver::purchase(&driver, &carried).await.unwrap();

            http.assert_sent(|request| {
                request.url().contains("payment/v1/token")
                    && request.json::<Value>().unwrap()["cartList"]
                        == json!([{
                            "cartId": 7, "totalAmount": 100_000, "shippingAmount": 5_000,
                            "cartItems": [{ "id": 1, "amount": 95_000 }],
                        }])
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_verified_payment_is_a_receipt_and_a_cancelled_one_is_not() {
        with_env(vars(""), || async {
            let http = gateway();
            let driver = TorobPay::new(config(), &settings()).unwrap();
            let request = VerifyRequest::new(
                "PT-1",
                callback(&[("paymentToken", "PT-1"), ("state", "OK")]),
            )
            .with_invoice(invoice());

            let receipt = Driver::verify(&driver, &request).await.unwrap();
            let cancelled = Driver::verify(
                &driver,
                &VerifyRequest::new(
                    "PT-1",
                    callback(&[("paymentToken", "PT-1"), ("state", "FAILED")]),
                ),
            )
            .await
            .unwrap_err();
            let flagged = Driver::verify(
                &driver,
                &VerifyRequest::new("PT-1", callback(&[("cancel", "true")])),
            )
            .await
            .unwrap_err();

            assert_eq!(receipt.transaction_id, "PT-1");
            assert_eq!(receipt.reference_id.as_deref(), Some("TX-9"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(100_000, Currency::Irr))
            );
            assert_eq!(receipt.get_detail("status"), Some(&json!("VERIFY")));
            assert!(cancelled.is_user_cancelled() && flagged.is_user_cancelled());
            assert_eq!(cancelled.transaction_id(), Some("PT-1"));
            http.assert_sent(|request| {
                request.url().ends_with("payment/v1/verify")
                    && request.json::<Value>().unwrap() == json!({ "paymentToken": "PT-1" })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_refusal_carries_the_gateways_code() {
        with_env(vars(""), || async {
            let http = client::fake()
                .with("online/v1/oauth/token", json!({ "access_token": "t" }))
                .with(
                    "payment/v1/verify",
                    json!({ "successful": false, "errorData": { "errorCode": 1011, "message": "تراکنش تایید نشده است." } }),
                );
            let driver = TorobPay::new(config(), &settings()).unwrap();

            let refused = Driver::verify(&driver, &VerifyRequest::new("PT-1", callback(&[("paymentToken", "PT-1")])))
                .await
                .unwrap_err();

            assert_eq!(refused.kind(), ErrorKind::Refused);
            assert_eq!(refused.provider_code(), Some("1011"));
            assert_eq!(refused.transaction_id(), Some("PT-1"));
            assert_eq!(refused.gateway(), Some("torobpay"));
            assert_eq!(refused.message(), "تراکنش تایید نشده است.");
            http.assert_sent(|request| request.url().ends_with("payment/v1/verify"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_verify_answer_is_uncertain_and_a_lost_sign_in_is_not() {
        with_env(vars(""), || async {
            let broken = client::fake()
                .with("online/v1/oauth/token", json!({ "access_token": "t" }))
                .with("payment/v1/verify", client::response().status(500));
            let driver = TorobPay::new(config(), &settings()).unwrap();
            let request = VerifyRequest::new("PT-1", callback(&[("paymentToken", "PT-1")]));

            let server = Driver::verify(&driver, &request).await.unwrap_err();
            drop(broken);
            let dropped = client::fake()
                .with("online/v1/oauth/token", json!({ "access_token": "t" }))
                .with("payment/v1/verify", client::failed_connection());
            let connection = Driver::verify(&driver, &request).await.unwrap_err();
            drop(dropped);
            let refused_sign_in =
                client::fake().with("online/v1/oauth/token", client::response().status(401));
            let cold = TorobPay::new(config(), &settings()).unwrap();
            let unauthorized = Driver::verify(&cold, &request).await.unwrap_err();
            drop(refused_sign_in);
            // A fresh driver holds no token, so the sign-in is asked for again.
            let _lost_sign_in =
                client::fake().with("online/v1/oauth/token", client::failed_connection());
            let transient = Driver::verify(&cold, &request).await.unwrap_err();

            for uncertain in [&server, &connection] {
                assert_eq!(uncertain.kind(), ErrorKind::Uncertain, "{uncertain}");
                assert_eq!(uncertain.transaction_id(), Some("PT-1"));
            }
            assert_eq!(server.http_status(), Some(500));
            assert_eq!(unauthorized.kind(), ErrorKind::AuthFailed);
            assert_eq!(unauthorized.stage(), Stage::Verify);
            assert_eq!(transient.kind(), ErrorKind::Transient);
            assert_eq!(transient.stage(), Stage::Verify);
        })
        .await;
    }

    #[tokio::test]
    async fn a_payment_must_have_been_paid_in_the_invoiced_amount() {
        with_env(vars(""), || async {
            let http = client::fake()
                .with("online/v1/oauth/token", json!({ "access_token": "t" }))
                .with("payment/v1/verify", json!({ "successful": true, "response": { "transactionId": "TX-9", "amount": 90_000 } }));
            let driver = TorobPay::new(config(), &settings()).unwrap();

            let error = Driver::verify(
                &driver,
                &VerifyRequest::new("PT-1", callback(&[("paymentToken", "PT-1")])).with_invoice(invoice()),
            )
            .await
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
            assert_eq!(error.transaction_id(), Some("PT-1"));
            http.assert_sent(|request| request.url().ends_with("payment/v1/verify"));
        })
        .await;
    }

    #[tokio::test]
    async fn the_callback_names_the_payment_token() {
        with_env(vars(""), || async {
            let driver = TorobPay::new(config(), &settings()).unwrap();
            let found =
                Driver::extract_transaction_id(&driver, &callback(&[("paymentToken", "PT-1")]))
                    .unwrap();
            let missing =
                Driver::extract_transaction_id(&driver, &callback(&[("state", "OK")])).unwrap_err();

            assert_eq!(found, "PT-1");
            assert_eq!(missing.kind(), ErrorKind::Validation);
            assert_eq!(missing.stage(), Stage::Callback);
        })
        .await;
    }

    #[tokio::test]
    async fn eligibility_is_an_answer_either_way() {
        with_env(vars(""), || async {
            let http = client::fake()
                .with("online/v1/oauth/token", json!({ "access_token": "t" }))
                .with("offer/v1/eligible*", json!({ "successful": true, "response": { "eligible": false } }));
            let driver = TorobPay::new(config(), &settings()).unwrap();
            let request = EligibilityRequest { invoice: invoice(), mobile: "09121234567".into() };

            assert_eq!(
                driver.eligible(&request).await.unwrap(),
                EligibilityResult::refused("the gateway doesn't take this payment")
            );
            http.assert_sent(|request| {
                request.url() == "https://gateway.test/api/online/offer/v1/eligible?amount=100000"
                    && request.header("authorization") == Some("Bearer t")
            });
            drop(http);
            let low = client::fake()
                .with("online/v1/oauth/token", json!({ "access_token": "t" }))
                .with("offer/v1/eligible*", client::response().status(400).json(json!({ "errorData": { "errorCode": 1200, "message": "کمتر از حداقل مبلغ" } })));

            assert!(!driver.eligible(&request).await.unwrap().eligible, "a `400` is an answer too");
            drop(low);
            let _taken = gateway();

            assert_eq!(driver.eligible(&request).await.unwrap(), EligibilityResult::eligible());
        })
        .await;
    }

    #[tokio::test]
    async fn settle_reverse_cancel_and_update_talk_to_the_gateways_endpoints() {
        with_env(vars(""), || async {
            let http = gateway();
            let driver = TorobPay::new(config(), &settings()).unwrap();

            let settled = Driver::settle(&driver, &SettleRequest::new("PT-1"))
                .await
                .unwrap();
            let reversed = Driver::reverse(&driver, "PT-1").await.unwrap();
            let cancelled = Driver::cancel(&driver, "PT-1").await.unwrap();
            let updated = Driver::update(&driver, &UpdateCartRequest::new("PT-1", invoice()))
                .await
                .unwrap();

            assert_eq!(
                settled,
                SettleResult {
                    transaction_id: "PT-1".into(),
                    reference_id: Some("TX-9".into()),
                    amount: Some(Money::from_minor(100_000, Currency::Irr))
                }
            );
            assert!(reversed.reversed && cancelled.cancelled);
            assert_eq!(updated.transaction_id, "PT-1");
            for path in ["settle", "revert", "cancel"] {
                http.assert_sent(|request| {
                    request.url() == format!("https://gateway.test/api/online/payment/v1/{path}")
                        && request.header("authorization") == Some("Bearer oauth-token")
                        && request.json::<Value>().unwrap() == json!({ "paymentToken": "PT-1" })
                });
            }
            http.assert_sent(|request| {
                request.url() == "https://gateway.test/api/online/payment/v1/update"
                    && request.json::<Value>().unwrap()["amount"] == 90_000
                    && request.json::<Value>().unwrap()["paymentMethodTypeDto"] == "INSTALLMENT"
            });
            drop(http);
            let refused = client::fake()
                .with("online/v1/oauth/token", json!({ "access_token": "t" }))
                .with(
                    "payment/v1/cancel",
                    json!({ "successful": false, "error": { "code": 1054, "message": "no" } }),
                );
            let error = Driver::cancel(&driver, "PT-1").await.unwrap_err();

            assert_eq!(
                (error.kind(), error.provider_code(), error.transaction_id()),
                (ErrorKind::Refused, Some("1054"), Some("PT-1"))
            );
            refused.assert_sent(|request| request.url().ends_with("payment/v1/cancel"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_status_is_read_from_the_gateways_word_for_it() {
        with_env(vars(""), || async {
            let driver = TorobPay::new(config(), &settings()).unwrap();
            for (word, status) in [
                ("PENDING", PaymentStatus::Pending),
                ("VERIFY", PaymentStatus::Paid),
                ("SUCCESSFUL_PAYMENT", PaymentStatus::Paid),
                ("SETTLE", PaymentStatus::Settled),
                ("REVERT", PaymentStatus::Reversed),
                ("CANCEL", PaymentStatus::Cancelled),
                ("FAILED", PaymentStatus::Failed),
                ("SOMETHING_ELSE", PaymentStatus::Unknown),
            ] {
                let http = client::fake()
                    .with("online/v1/oauth/token", json!({ "access_token": "t" }))
                    .with("payment/v1/status*", json!({ "successful": true, "response": { "status": word, "amount": 100_000 } }));

                let read = Driver::status(&driver, "PT-1").await.unwrap();

                assert_eq!(read.status, status, "{word}");
                assert_eq!(read.provider_status.as_deref(), Some(word));
                assert_eq!(read.amount, Some(Money::from_minor(100_000, Currency::Irr)));
                http.assert_sent(|request| {
                    request.url() == "https://gateway.test/api/online/payment/v1/status?paymentToken=PT-1"
                        && request.method().as_str() == "GET"
                });
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_token_the_gateway_stops_accepting_is_asked_for_again() {
        with_env(vars(""), || async {
            let http = client::fake()
                .with(
                    "online/v1/oauth/token",
                    client::sequence()
                        .push(json!({ "access_token": "first" }))
                        .push(json!({ "access_token": "second" })),
                )
                .with(
                    "payment/v1/status*",
                    client::sequence()
                        .push(client::response().status(401))
                        .push(json!({ "successful": true, "response": { "status": "PENDING" } })),
                );
            let driver = TorobPay::new(config(), &settings()).unwrap();

            let unauthorized = Driver::status(&driver, "PT-1").await.unwrap_err();
            let read = Driver::status(&driver, "PT-1").await.unwrap();

            assert_eq!(unauthorized.kind(), ErrorKind::AuthFailed);
            assert_eq!(read.status, PaymentStatus::Pending);
            let sent: Vec<_> = http
                .sent()
                .iter()
                .filter(|request| request.url().contains("status"))
                .map(|request| request.header("authorization").unwrap().to_owned())
                .collect();
            assert_eq!(sent, ["Bearer first", "Bearer second"]);
        })
        .await;
    }

    #[tokio::test]
    async fn a_refusal_on_a_non_2xx_status_keeps_the_gateways_message_and_code() {
        with_env(vars(""), || async {
            let http = client::fake()
                .with("online/v1/oauth/token", json!({ "access_token": "t" }))
                .with(
                    "payment/v1/cancel",
                    client::response().status(400).json(json!({
                        "error": { "message": "پنجره منقضی شده", "code": 1054 }
                    })),
                );
            let driver = TorobPay::new(config(), &settings()).unwrap();

            let error = Driver::cancel(&driver, "PT-1").await.unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Refused);
            assert_eq!(error.provider_code(), Some("1054"));
            assert_eq!(error.http_status(), Some(400));
            assert_eq!(error.transaction_id(), Some("PT-1"));
            assert!(
                error.message().starts_with("ترب پی - پنجره ۳۰ روزه"),
                "{error}"
            );
            http.assert_sent(|request| request.url().ends_with("payment/v1/cancel"));
        })
        .await;
    }

    #[tokio::test]
    async fn an_eligibility_answer_without_eligible_is_refused() {
        with_env(vars(""), || async {
            let http = client::fake()
                .with("online/v1/oauth/token", json!({ "access_token": "t" }))
                .with(
                    "offer/v1/eligible*",
                    json!({ "successful": true, "response": {} }),
                );
            let driver = TorobPay::new(config(), &settings()).unwrap();
            let request = EligibilityRequest {
                invoice: invoice(),
                mobile: "09121234567".into(),
            };

            assert_eq!(
                driver.eligible(&request).await.unwrap(),
                EligibilityResult::refused("the gateway doesn't take this payment")
            );
            http.assert_sent(|request| request.url().contains("offer/v1/eligible"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_line_item_in_a_currency_other_than_the_invoice_is_refused() {
        with_env(vars(""), || async {
            let nothing = client::fake();
            let driver = TorobPay::new(config(), &settings()).unwrap();
            let foreign = Invoice::new()
                .amount(Money::from_minor(1_000, Currency::Irr))
                .item(LineItem::new(
                    "1",
                    "Book",
                    Money::from_minor(5, Currency::Usd),
                ))
                .detail("mobile", "09121234567");

            let error = Driver::purchase(&driver, &foreign).await.unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.gateway(), Some("torobpay"));
            nothing.assert_nothing_sent();
        })
        .await;
    }

    #[tokio::test]
    async fn unset_settings_are_refused_before_any_request() {
        for variable in [
            "MULTIPAY_TOROBPAY_USERNAME",
            "MULTIPAY_TOROBPAY_PASSWORD",
            "MULTIPAY_TOROBPAY_CLIENT_ID",
            "MULTIPAY_TOROBPAY_CLIENT_SECRET",
        ] {
            with_env(vars(variable), || async {
                let error = TorobPay::new(config(), &settings()).unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config);
                assert!(error.message().contains(variable), "{error}");
                assert_eq!(error.gateway(), Some("torobpay"));
            })
            .await;
        }
        let mut misplaced = vars("MULTIPAY_TOROBPAY_API_URL");
        misplaced.push((
            "MULTIPAY_TOROBPAY_API_URL".to_owned(),
            "gateway.test".to_owned(),
        ));
        with_env(misplaced, || async {
            let error = TorobPay::new(config(), &settings()).unwrap_err();
            assert!(
                (
                    error.kind(),
                    error.message().contains("MULTIPAY_TOROBPAY_API_URL")
                ) == (ErrorKind::Config, true),
                "{error}"
            );
        })
        .await;
    }
}
