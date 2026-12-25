//! What an application sends to a gateway and what the gateway answers.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, ErrorKind, Result, Stage};
use crate::money::Money;

fn invalid(stage: Stage, message: impl Into<String>) -> Error {
    Error::validation(stage, message)
}

/// One line of an invoice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineItem {
    /// The application's id for the line.
    pub id: String,
    /// The line's name, which some gateways show to the buyer.
    pub name: String,
    /// The line's longer description.
    pub description: Option<String>,
    /// How many of the line the invoice bills. It's never zero.
    pub quantity: u32,
    /// The price of one of the line.
    pub unit_price: Money,
    /// The line's category, which some gateways ask for.
    pub categories: Option<String>,
}

impl LineItem {
    /// One of a line at one price.
    #[must_use]
    pub fn new(id: impl Into<String>, name: impl Into<String>, unit_price: Money) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            description: None,
            quantity: 1,
            unit_price,
            categories: None,
        }
    }

    /// Bill several of the line.
    ///
    /// # Errors
    ///
    /// Fails when the quantity is zero.
    pub fn with_quantity(mut self, quantity: u32) -> Result<Self> {
        if quantity == 0 {
            return Err(invalid(
                Stage::Purchase,
                "a line item's quantity is never zero",
            ));
        }
        self.quantity = quantity;

        Ok(self)
    }

    /// What the line bills in total.
    ///
    /// # Errors
    ///
    /// Fails when the total doesn't fit.
    pub fn total(&self) -> Result<Money> {
        i128::from(self.unit_price.minor())
            .checked_mul(i128::from(self.quantity))
            .and_then(|total| i64::try_from(total).ok())
            .map(|total| Money::from_minor(total, self.unit_price.currency()))
            .ok_or_else(|| {
                invalid(
                    Stage::Purchase,
                    format!("the total of line `{}` doesn't fit", self.id),
                )
            })
    }
}

/// What the buyer is asked to pay.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Invoice {
    /// The amount to pay, which wins over the line items when both are set.
    pub amount: Option<Money>,
    /// The lines of the invoice, for gateways that show a basket.
    pub items: Vec<LineItem>,
    /// The application's own id for the payment, which some gateways ask for.
    pub transaction_id: Option<String>,
    /// Where the gateway returns the buyer, in place of the gateway's configured address.
    pub callback_url: Option<String>,
    /// The order or owner the payment belongs to, which verify checks against.
    #[serde(default)]
    pub subject: Option<String>,
    /// A key the application makes up once per payment, so a retried purchase starts only one
    /// payment.
    #[serde(default)]
    pub idempotency_key: Option<String>,
    /// What one gateway asks for and another doesn't, keyed by name.
    pub details: BTreeMap<String, Value>,
}

impl Invoice {
    /// An empty invoice.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the amount to pay.
    #[must_use]
    pub fn amount(mut self, amount: Money) -> Self {
        self.amount = Some(amount);
        self
    }

    /// Add one line.
    #[must_use]
    pub fn item(mut self, item: LineItem) -> Self {
        self.items.push(item);
        self
    }

    /// Set the application's own id for the payment.
    #[must_use]
    pub fn transaction_id(mut self, transaction_id: impl Into<String>) -> Self {
        self.transaction_id = Some(transaction_id.into());
        self
    }

    /// Set where the gateway returns the buyer.
    #[must_use]
    pub fn callback_url(mut self, url: impl Into<String>) -> Self {
        self.callback_url = Some(url.into());
        self
    }

    /// Bind the payment to an order or owner, so another order can't confirm it.
    #[must_use]
    pub fn subject(mut self, subject: impl Into<String>) -> Self {
        self.subject = Some(subject.into());
        self
    }

    /// Set the key that makes a retried purchase start only one payment.
    #[must_use]
    pub fn idempotency_key(mut self, key: impl Into<String>) -> Self {
        self.idempotency_key = Some(key.into());
        self
    }

    /// Set what one gateway asks for.
    #[must_use]
    pub fn detail(mut self, name: impl Into<String>, value: impl Into<Value>) -> Self {
        self.details.insert(name.into(), value.into());
        self
    }

    /// One detail's value, when it is set.
    #[must_use]
    pub fn get_detail(&self, name: &str) -> Option<&Value> {
        self.details.get(name)
    }

    /// The amount to pay: the set amount, or the sum of the lines.
    ///
    /// # Errors
    ///
    /// Fails when the invoice has neither an amount nor lines, when its lines are in different
    /// currencies, or when the sum doesn't fit.
    pub fn total(&self) -> Result<Money> {
        if let Some(amount) = self.amount {
            return Ok(amount);
        }
        let Some(first) = self.items.first() else {
            return Err(invalid(
                Stage::Purchase,
                "an invoice needs an amount or at least one line item",
            ));
        };

        self.items[1..]
            .iter()
            .try_fold(first.total()?, |total, item| {
                total.checked_add(&item.total()?)
            })
    }

    /// Whether the gateway can take the invoice as it stands.
    ///
    /// # Errors
    ///
    /// Fails when the amount isn't more than zero.
    pub fn check(&self) -> Result<Money> {
        let total = self.total()?;

        if !total.is_positive() {
            return Err(invalid(
                Stage::Purchase,
                format!("an invoice's amount is more than zero, and this one is {total}"),
            ));
        }

        Ok(total)
    }
}

/// What a gateway answered when a payment started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurchaseResult {
    /// The gateway's id for the payment, which its callback repeats.
    pub transaction_id: String,
    /// What the buyer does next.
    pub action: PaymentAction,
}

/// What the buyer does to pay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PaymentAction {
    /// The browser goes to this address.
    Redirect(String),
    /// The browser posts these fields to this address, and may follow a link to give up instead.
    PostForm {
        /// The address the fields are posted to.
        url: String,
        /// The hidden fields, in the order they're posted.
        fields: Vec<(String, String)>,
        /// Where the buyer goes to give up, when the gateway's page offers that.
        cancel_url: Option<String>,
    },
    /// Text that tells the buyer how to pay outside the gateway, such as a bank transfer.
    OfflineInstructions(String),
    /// A secret the gateway's own form in the browser needs.
    ClientSecret(String),
}

impl PaymentAction {
    /// The page that takes the buyer to the gateway.
    ///
    /// Every value is escaped and every address has to be `http` or `https`, so a gateway's answer
    /// or an invoice detail can't put a script on the page.
    ///
    /// # Errors
    ///
    /// Fails for instructions and a client secret, which the application shows itself, for an
    /// address that isn't `http` or `https`, and for a field name that isn't a plain form name.
    pub fn render_html(&self) -> Result<String> {
        let (form, script) = match self {
            Self::Redirect(url) => (
                format!(
                    "<p><a href=\"{}\">Continue</a></p>",
                    escape_html(safe_url(url)?)
                ),
                format!("location.replace({});", quote(safe_url(url)?)),
            ),
            Self::PostForm {
                url,
                fields,
                cancel_url,
            } => {
                let mut form = String::from("<form method=\"post\" action=\"");
                form.push_str(&escape_html(safe_url(url)?));
                form.push_str("\">");
                for (name, value) in fields {
                    form.push_str(&format!(
                        "<input type=\"hidden\" name=\"{}\" value=\"{}\" />",
                        escape_html(field_name(name)?),
                        escape_html(value)
                    ));
                }
                form.push_str("<input type=\"submit\" value=\"Continue\" /></form>");
                if let Some(cancel_url) = cancel_url {
                    form.push_str(&format!(
                        "<p><a href=\"{}\">Cancel payment</a></p>",
                        escape_html(safe_url(cancel_url)?)
                    ));
                }

                (form, "document.querySelector('form').submit();".to_owned())
            }
            Self::OfflineInstructions(_) | Self::ClientSecret(_) => {
                return Err(Error::new(
                    ErrorKind::Unsupported,
                    Stage::Purchase,
                    "instructions and a client secret are shown by the application, not as a page",
                ));
            }
        };

        Ok(format!(
            "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\" />\n\
             <title>Redirecting…</title>\n</head>\n<body>\n{form}\n\
             <noscript>Enable JavaScript or press Continue.</noscript>\n\
             <script>{script}</script>\n</body>\n</html>\n"
        ))
    }
}

/// What the gateway sent back about one payment.
///
/// An application builds it from the request it received, so nothing about the request is kept
/// between calls.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Callback {
    params: BTreeMap<String, String>,
    #[serde(skip)]
    headers: BTreeMap<String, String>,
    #[serde(skip)]
    raw_body: Vec<u8>,
}

impl Callback {
    /// A callback with no values, which the builders below fill.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A callback from query or form pairs.
    #[must_use]
    pub fn from_pairs(
        pairs: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    ) -> Self {
        Self {
            params: pairs
                .into_iter()
                .map(|(name, value)| (name.into(), value.into()))
                .collect(),
            ..Self::default()
        }
    }

    /// A callback from a query string or a form body, such as `a=1&b=2`.
    #[must_use]
    pub fn from_query(query: &str) -> Self {
        Self::from_pairs(
            url::form_urlencoded::parse(query.trim_start_matches('?').as_bytes())
                .map(|(name, value)| (name.into_owned(), value.into_owned())),
        )
    }

    /// A callback from a form body's bytes.
    ///
    /// # Errors
    ///
    /// Fails when the bytes aren't UTF-8.
    pub fn from_form(body: &[u8]) -> Result<Self> {
        std::str::from_utf8(body)
            .map(Self::from_query)
            .map_err(|_| invalid(Stage::Callback, "the callback's form body isn't UTF-8"))
    }

    /// A callback from a JSON body. Its scalar values are its pairs, and the whole body stays
    /// readable through [`json`](Callback::json).
    ///
    /// # Errors
    ///
    /// Fails when the body isn't a JSON object.
    pub fn from_json(value: &Value) -> Result<Self> {
        let Some(object) = value.as_object() else {
            return Err(invalid(
                Stage::Callback,
                "the callback's JSON body isn't an object",
            ));
        };

        Ok(Self {
            params: object
                .iter()
                .filter_map(|(name, value)| scalar(value).map(|value| (name.clone(), value)))
                .collect(),
            raw_body: serde_json::to_vec(value).unwrap_or_default(),
            ..Self::default()
        })
    }

    /// A callback that carries headers only, as a webhook does.
    #[must_use]
    pub fn from_headers(
        headers: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    ) -> Self {
        Self {
            headers: headers
                .into_iter()
                .map(|(name, value)| (name.into().to_ascii_lowercase(), value.into()))
                .collect(),
            ..Self::default()
        }
    }

    /// Add the request's headers, which a webhook's signature needs.
    #[must_use]
    pub fn with_headers(mut self, headers: impl IntoIterator<Item = (String, String)>) -> Self {
        self.headers = headers
            .into_iter()
            .map(|(name, value)| (name.to_ascii_lowercase(), value))
            .collect();

        self
    }

    /// Add the request's body as it arrived, which a webhook's signature is computed over.
    #[must_use]
    pub fn with_raw_body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.raw_body = body.into();

        self
    }

    /// One value of the callback, whatever case its name has.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        self.params
            .get(name)
            .or_else(|| {
                self.params
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(name))
                    .map(|(_, value)| value)
            })
            .map(String::as_str)
    }

    /// Whether the callback carries a value with a meaning of yes, such as a `cancel` flag.
    #[must_use]
    pub fn flagged(&self, name: &str) -> bool {
        self.get(name).is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "true" | "1" | "yes" | "on"
            )
        })
    }

    /// Every pair the callback carries.
    #[must_use]
    pub fn params(&self) -> &BTreeMap<String, String> {
        &self.params
    }

    /// One header of the callback, by its lowercase name.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }

    /// The body as it arrived.
    #[must_use]
    pub fn raw_body(&self) -> &[u8] {
        &self.raw_body
    }

    /// The body read as JSON, when it is JSON.
    #[must_use]
    pub fn json(&self) -> Option<Value> {
        serde_json::from_slice(&self.raw_body).ok()
    }
}

fn scalar(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

/// What an application asks a gateway to confirm.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VerifyRequest {
    /// The gateway's id for the payment, as the application saved it at purchase.
    pub transaction_id: String,
    /// What the gateway sent back.
    pub callback: Callback,
    /// The amount the application expects, which the paid amount has to equal.
    pub expected_amount: Option<Money>,
    /// The invoice the payment started from, when the application kept it.
    pub invoice: Option<Invoice>,
    /// The order or owner the application is confirming, when it binds the payment to one.
    #[serde(default)]
    pub subject: Option<String>,
}

impl VerifyRequest {
    /// A request to confirm one payment.
    #[must_use]
    pub fn new(transaction_id: impl Into<String>, callback: Callback) -> Self {
        Self {
            transaction_id: transaction_id.into(),
            callback,
            expected_amount: None,
            invoice: None,
            subject: None,
        }
    }

    /// Bind the confirmation to an order or owner, refused when the purchase bound another.
    #[must_use]
    pub fn subject(mut self, subject: impl Into<String>) -> Self {
        self.subject = Some(subject.into());
        self
    }

    /// Refuse the payment unless this amount was paid.
    #[must_use]
    pub fn expect(mut self, amount: Money) -> Self {
        self.expected_amount = Some(amount);
        self
    }

    /// Confirm the payment this invoice started, so the invoiced amount is the expected one.
    #[must_use]
    pub fn with_invoice(mut self, invoice: Invoice) -> Self {
        self.invoice = Some(invoice);
        self
    }

    /// The amount the payment has to equal: the one set, or the invoice's.
    ///
    /// # Errors
    ///
    /// Fails when the invoice has no amount to read.
    pub fn expected_amount(&self) -> Result<Option<Money>> {
        match (self.expected_amount, &self.invoice) {
            (Some(amount), _) => Ok(Some(amount)),
            (None, Some(invoice)) => invoice.total().map(Some),
            (None, None) => Ok(None),
        }
    }
}

/// The gateway's proof that a payment was paid.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Receipt {
    /// The gateway's id for the payment.
    pub transaction_id: String,
    /// The gateway's reference for the payment, which the buyer's statement shows.
    pub reference_id: Option<String>,
    /// What was paid, when the gateway says.
    pub amount: Option<Money>,
    /// The buyer's card number, masked by the gateway.
    pub card_pan_masked: Option<String>,
    /// When the gateway says the payment was made, as the gateway reports it.
    pub paid_at: Option<String>,
    /// What one gateway adds and another doesn't, keyed by name.
    pub details: BTreeMap<String, Value>,
}

impl Receipt {
    /// A receipt with no more than the payment's id.
    #[must_use]
    pub fn new(transaction_id: impl Into<String>) -> Self {
        Self {
            transaction_id: transaction_id.into(),
            reference_id: None,
            amount: None,
            card_pan_masked: None,
            paid_at: None,
            details: BTreeMap::new(),
        }
    }

    /// One detail's value, when it is set.
    #[must_use]
    pub fn get_detail(&self, name: &str) -> Option<&Value> {
        self.details.get(name)
    }
}

/// What an application asks a gateway to settle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettleRequest {
    /// The gateway's id for the payment.
    pub transaction_id: String,
    /// The gateway's reference for the payment, which some gateways ask for again.
    pub reference_id: Option<String>,
}

impl SettleRequest {
    /// A request to settle one payment.
    #[must_use]
    pub fn new(transaction_id: impl Into<String>) -> Self {
        Self {
            transaction_id: transaction_id.into(),
            reference_id: None,
        }
    }

    /// Name the gateway's reference, when the gateway asks for it.
    #[must_use]
    pub fn with_reference(mut self, reference_id: impl Into<String>) -> Self {
        self.reference_id = Some(reference_id.into());
        self
    }
}

/// What the gateway answered about a settlement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettleResult {
    /// The gateway's id for the payment.
    pub transaction_id: String,
    /// The gateway's reference for the settlement.
    pub reference_id: Option<String>,
    /// What was settled, when the gateway says.
    pub amount: Option<Money>,
}

impl SettleResult {
    /// A settlement with no more than the payment's id.
    #[must_use]
    pub fn new(transaction_id: impl Into<String>) -> Self {
        Self {
            transaction_id: transaction_id.into(),
            reference_id: None,
            amount: None,
        }
    }
}

/// What an application asks a gateway to refund.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefundRequest {
    /// The gateway's id for the payment.
    pub transaction_id: String,
    /// The gateway's reference for the payment, which some gateways ask for again.
    pub reference_id: Option<String>,
    /// What to give back. `None` asks for the whole payment.
    pub amount: Option<Money>,
}

impl RefundRequest {
    /// A request to give back a whole payment.
    #[must_use]
    pub fn new(transaction_id: impl Into<String>) -> Self {
        Self {
            transaction_id: transaction_id.into(),
            reference_id: None,
            amount: None,
        }
    }

    /// Ask to give back part of the payment.
    #[must_use]
    pub fn with_amount(mut self, amount: Money) -> Self {
        self.amount = Some(amount);
        self
    }
}

/// What the gateway answered about a refund.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefundResult {
    /// The gateway's id for the payment.
    pub transaction_id: String,
    /// The gateway's reference for the refund.
    pub reference_id: Option<String>,
    /// What the gateway is giving back, when it says.
    pub amount: Option<Money>,
}

impl RefundResult {
    /// A refund with no more than the payment's id.
    #[must_use]
    pub fn new(transaction_id: impl Into<String>) -> Self {
        Self {
            transaction_id: transaction_id.into(),
            reference_id: None,
            amount: None,
        }
    }
}

/// What the gateway answered about a cancellation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelResult {
    /// The gateway's id for the payment.
    pub transaction_id: String,
    /// Whether the gateway cancelled the payment. It didn't when the buyer already paid.
    pub cancelled: bool,
}

/// What the gateway answered about a reversal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReverseResult {
    /// The gateway's id for the payment.
    pub transaction_id: String,
    /// Whether the gateway reversed the payment. It didn't when the buyer already paid.
    pub reversed: bool,
}

/// Where a payment is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum PaymentStatus {
    /// The gateway accepted the payment and the buyer hasn't paid.
    Pending,
    /// The buyer paid and the gateway holds the money.
    Paid,
    /// The application confirmed the payment.
    Verified,
    /// The money moved to the application's account.
    Settled,
    /// The money went back to the buyer.
    Refunded,
    /// The gateway gave the money back before it settled.
    Reversed,
    /// The gateway cancelled the payment.
    Cancelled,
    /// The gateway gave up on the payment.
    Failed,
    /// The gateway's answer isn't one this crate knows.
    Unknown,
}

/// What the gateway answered about a payment's state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusResult {
    /// The gateway's id for the payment.
    pub transaction_id: String,
    /// Where the payment is.
    pub status: PaymentStatus,
    /// The gateway's own word for the state, when it sends one.
    pub provider_status: Option<String>,
    /// What the payment is for, when the gateway says.
    pub amount: Option<Money>,
}

/// What an application asks a buy-now-pay-later gateway about a payment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EligibilityRequest {
    /// The invoice the buyer wants to pay through the gateway.
    pub invoice: Invoice,
    /// The buyer's mobile number, in E.164 form such as `+989121234567`.
    pub mobile: String,
}

/// What the gateway answered about whether it takes a payment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EligibilityResult {
    /// Whether the gateway takes the payment.
    pub eligible: bool,
    /// Why the gateway doesn't take it, in a form an application can branch on.
    pub reason: Option<String>,
}

impl EligibilityResult {
    /// An answer that takes the payment.
    #[must_use]
    pub fn eligible() -> Self {
        Self {
            eligible: true,
            reason: None,
        }
    }

    /// An answer that refuses the payment for one reason.
    #[must_use]
    pub fn refused(reason: impl Into<String>) -> Self {
        Self {
            eligible: false,
            reason: Some(reason.into()),
        }
    }
}

/// What an application sends to change a payment before the buyer pays.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdateCartRequest {
    /// The gateway's id for the payment.
    pub transaction_id: String,
    /// The invoice as it now stands.
    pub invoice: Invoice,
}

impl UpdateCartRequest {
    /// A request to change one payment to this invoice.
    #[must_use]
    pub fn new(transaction_id: impl Into<String>, invoice: Invoice) -> Self {
        Self {
            transaction_id: transaction_id.into(),
            invoice,
        }
    }
}

/// What the gateway answered about a change.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdateCartResult {
    /// The gateway's id for the payment.
    pub transaction_id: String,
    /// What the buyer does next, when the gateway issues a new form secret for the changed payment.
    pub action: Option<PaymentAction>,
}

/// One line of a delivery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveredItem {
    /// The invoice line's id.
    pub id: String,
    /// How many of the line were delivered.
    pub quantity: u32,
}

/// What an application sends to report a delivery to a buy-now-pay-later gateway.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliverRequest {
    /// The gateway's id for the payment.
    pub transaction_id: String,
    /// What was delivered. An empty list reports the whole payment.
    pub items: Vec<DeliveredItem>,
}

impl DeliverRequest {
    /// A request to report a delivery.
    #[must_use]
    pub fn new(transaction_id: impl Into<String>) -> Self {
        Self {
            transaction_id: transaction_id.into(),
            items: Vec::new(),
        }
    }

    /// Report one delivered line.
    #[must_use]
    pub fn item(mut self, id: impl Into<String>, quantity: u32) -> Self {
        self.items.push(DeliveredItem {
            id: id.into(),
            quantity,
        });
        self
    }
}

/// What the gateway says is in the account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BalanceResult {
    /// The amount, exact and in the gateway's currency.
    pub amount: Money,
}

/// A webhook the gateway signed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookEvent {
    /// The gateway's own id for the event, when it sends one.
    #[serde(default)]
    pub event_id: Option<String>,
    /// The gateway's name for what happened, such as an event type.
    pub event_type: String,
    /// The payment the event belongs to, when the body names one.
    pub transaction_id: Option<String>,
    /// The payment's state the event reports.
    pub status: PaymentStatus,
    /// The body as the gateway sent it.
    pub payload: Value,
}

/// A relative or absolute address that starts a browser navigation can't be `javascript:` or
/// `data:`, so it has to name a scheme a payment lives on.
fn safe_url(url: &str) -> Result<&str> {
    let lower = url.trim_start().to_ascii_lowercase();

    if lower.starts_with("https://") || lower.starts_with("http://") {
        Ok(url)
    } else {
        Err(invalid(
            Stage::Purchase,
            "a payment page address starts with `http://` or `https://`",
        ))
    }
}

/// A form field's name, which has to be a plain name so the HTML attribute can't be left.
fn field_name(name: &str) -> Result<&str> {
    if !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'[' | b']'))
    {
        Ok(name)
    } else {
        Err(invalid(
            Stage::Purchase,
            "a form field's name is made of letters, digits, `-`, `_`, `[` and `]`",
        ))
    }
}

/// Text inside HTML, with every character that could open a tag or end an attribute escaped.
fn escape_html(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());

    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(character),
        }
    }

    escaped
}

/// Text inside a JavaScript string literal.
fn quote(text: &str) -> String {
    let mut quoted = String::from("'");

    for character in text.chars() {
        match character {
            '\'' | '\\' => {
                quoted.push('\\');
                quoted.push(character);
            }
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            '<' | '>' | '&' => {
                for byte in character.to_string().bytes() {
                    quoted.push_str(&format!("\\u{{{byte:04x}}}"));
                }
            }
            _ => quoted.push(character),
        }
    }

    quoted.push('\'');
    quoted
}

impl fmt::Display for PaymentAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Redirect(url) => write!(f, "redirect to {url}"),
            Self::PostForm { url, .. } => write!(f, "post a form to {url}"),
            Self::OfflineInstructions(instructions) => f.write_str(instructions),
            Self::ClientSecret(_) => f.write_str("a client secret"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::money::Currency;

    fn rial(minor: i64) -> Money {
        Money::from_minor(minor, Currency::Irr)
    }

    #[test]
    fn an_invoice_pays_its_amount_or_its_lines() {
        let invoice = Invoice::new().amount(rial(1_000));
        let basket = Invoice::new()
            .item(
                LineItem::new("a", "Book", rial(2_000))
                    .with_quantity(3)
                    .unwrap(),
            )
            .item(LineItem::new("b", "Pen", rial(500)));

        assert_eq!(invoice.total().unwrap().to_decimal_string(), "1000");
        assert_eq!(basket.total().unwrap().to_decimal_string(), "6500");
        assert!(Invoice::new().total().is_err());
        assert!(Invoice::new().amount(rial(0)).check().is_err());
        assert!(basket.check().is_ok());
        assert!(
            LineItem::new("a", "Book", rial(1))
                .with_quantity(0)
                .is_err()
        );
    }

    #[test]
    fn a_form_page_escapes_what_the_gateway_and_the_invoice_sent() {
        let page = PaymentAction::PostForm {
            url: "https://shop.test/callback?transactionId=1&cancel=true".into(),
            fields: vec![("orderId".into(), "\"><script>alert(1)</script>'&".into())],
            cancel_url: Some("javascript:alert(1)".into()),
        }
        .render_html();

        assert_eq!(
            page.unwrap_err().kind(),
            ErrorKind::Validation,
            "a cancel address that isn't a page is refused"
        );

        let page = PaymentAction::PostForm {
            url: "https://shop.test/callback".into(),
            fields: vec![
                ("orderId".into(), "\"><script>alert(1)</script>'&".into()),
                ("onload=x a".into(), "value".into()),
            ],
            cancel_url: None,
        }
        .render_html()
        .unwrap_err();

        assert_eq!(page.kind(), ErrorKind::Validation, "a field name is a name");

        let page = PaymentAction::Redirect("https://pay.test/x?a=1&b=' '".into())
            .render_html()
            .unwrap();

        // Each apostrophe is escaped in the attribute, and inside the script's string.
        assert!(
            page.contains("href=\"https://pay.test/x?a=1&amp;b=&#39; &#39;\""),
            "{page}"
        );
        assert!(
            page.contains("location.replace('https://pay.test/x?a=1\\u{0026}b=\\' \\'');"),
            "{page}"
        );
        assert!(!page.contains("<script>alert"), "{page}");
        assert!(
            PaymentAction::OfflineInstructions("call us".into())
                .render_html()
                .is_err()
        );
        assert!(
            PaymentAction::Redirect("data:text/html,x".into())
                .render_html()
                .is_err()
        );
    }

    #[test]
    fn a_posted_form_carries_its_fields_and_its_cancel_link() {
        let page = PaymentAction::PostForm {
            url: "https://shop.test/callback".into(),
            fields: vec![("amount".into(), "1000".into())],
            cancel_url: Some("https://shop.test/cancel".into()),
        }
        .render_html()
        .unwrap();

        assert!(page.contains("<form method=\"post\" action=\"https://shop.test/callback\">"));
        assert!(page.contains("name=\"amount\" value=\"1000\""));
        assert!(page.contains("<a href=\"https://shop.test/cancel\">Cancel payment</a>"));
    }

    #[test]
    fn a_callback_reads_a_query_a_form_and_json_without_shared_state() {
        let query = Callback::from_query("?transactionId=1234567&cancel=true&note=a%2Bb%26c");
        let form = Callback::from_form(b"transactionId=1234567").unwrap();
        let json = Callback::from_json(&serde_json::json!({
            "Authority": "A1",
            "amount": 10000,
            "nested": { "id": 1 }
        }))
        .unwrap();
        let first = Callback::from_pairs([("transactionId", "1")]);
        let second = Callback::from_pairs([("TRANSACTIONID", "2")]);

        assert_eq!(query.get("transactionId"), Some("1234567"));
        assert_eq!(query.get("TRANSACTIONID"), Some("1234567"));
        assert_eq!(query.get("note"), Some("a+b&c"));
        assert!(query.flagged("cancel") && !form.flagged("cancel"));
        assert_eq!(json.get("Authority"), Some("A1"));
        assert_eq!(json.get("amount"), Some("10000"));
        assert_eq!(json.json().unwrap()["nested"]["id"], 1);
        assert_eq!(first.get("transactionid"), Some("1"));
        assert_eq!(second.get("transactionId"), Some("2"));
        assert!(Callback::from_json(&serde_json::json!([])).is_err());
        assert!(Callback::from_form(&[0xff]).is_err());
        assert!(!Callback::new().flagged("cancel"));
    }

    #[test]
    fn a_callback_keeps_the_headers_and_the_body_a_webhook_signs() {
        let callback = Callback::from_pairs([("a", "1")])
            .with_headers([("X-Signature".to_owned(), "abc".to_owned())])
            .with_raw_body(b"{\"a\":1}");

        assert_eq!(callback.header("x-signature"), Some("abc"));
        assert_eq!(callback.raw_body(), b"{\"a\":1}");
    }

    #[test]
    fn a_verify_request_expects_the_amount_it_was_given_or_its_invoice() {
        let invoice = Invoice::new().amount(rial(900));
        let explicit = VerifyRequest::new("1", Callback::new()).expect(rial(700));
        let from_invoice = VerifyRequest::new("1", Callback::new()).with_invoice(invoice);
        let none = VerifyRequest::new("1", Callback::new());

        assert_eq!(explicit.expected_amount().unwrap().unwrap().minor(), 700);
        assert_eq!(
            from_invoice.expected_amount().unwrap().unwrap().minor(),
            900
        );
        assert!(none.expected_amount().unwrap().is_none());
    }
}
