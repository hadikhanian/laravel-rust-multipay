//! A driver for Behpardakht (Mellat), the bank gateway that still answers in SOAP.
//!
//! It does what Shetabit Multipay's `behpardakht` driver does: `bpPayRequest` starts a payment,
//! the buyer's browser posts `RefId` to the gateway's page, and confirming a payment sends
//! `bpVerifyRequest` and then `bpSettleRequest`, so the money moves into the account in the same
//! call that confirms it. A refused confirmation is rolled back with `bpReversalRequest`, as the
//! PHP driver rolls it back.

use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::config::{BehpardakhtConfig, Settings};
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::soap;
use crate::types::{
    Callback, Invoice, PaymentAction, PurchaseResult, Receipt, ReverseResult, VerifyRequest,
};

const CAPABILITIES: &[Capability] = &[
    Capability::Purchase,
    Capability::Verify,
    Capability::Reverse,
];

/// Where the gateway answers its SOAP operations.
pub const API_URL: &str = "https://bpm.shaparak.ir/pgwchannel/services/pgw?wsdl";

/// The page the buyer pays on, which the browser posts `RefId` to.
pub const PAY_URL: &str = "https://bpm.shaparak.ir/pgwchannel/startpay.mellat";

/// The namespace the gateway's WSDL gives its operations.
const NAMESPACE: &str = "http://interfaces.core.sw.bps.com/";

/// The Behpardakht (Mellat) gateway.
///
/// A reversal through [`Driver::reverse`] names the sale as `saleOrderId,saleReferenceId`, which
/// the receipt's `SaleOrderId` detail and `reference_id` hold.
pub struct Behpardakht {
    /// The gateway's settings.
    config: BehpardakhtConfig,
    /// How long one request to the gateway may take.
    timeout: Duration,
}

/// The answer to a Mellat operation: its result code first, then the rest of the `return` text.
struct Answer {
    code: String,
    rest: Vec<String>,
}

impl Behpardakht {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "behpardakht";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`] error naming the variable
    /// when the terminal, its username or its password is unset, or when the callback address is
    /// unset or isn't an absolute `http://` or `https://` one.
    pub fn new(config: BehpardakhtConfig, settings: &Settings) -> Result<Self> {
        fn text(value: &Option<String>) -> &str {
            value.as_deref().unwrap_or_default().trim()
        }

        if text(&config.terminal_id).is_empty() {
            return Err(missing("MULTIPAY_BEHPARDAKHT_TERMINAL_ID", "terminal"));
        }
        if text(&config.username).is_empty() {
            return Err(missing("MULTIPAY_BEHPARDAKHT_USERNAME", "username"));
        }
        if config
            .password
            .as_ref()
            .is_none_or(|password| password.is_empty())
        {
            return Err(missing("MULTIPAY_BEHPARDAKHT_PASSWORD", "password"));
        }
        if let Err(error) = crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_BEHPARDAKHT_CALLBACK_URL",
        ) {
            return Err(error.with_gateway(Self::NAME));
        }

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The operation a payment starts with, which a terminal set up for cumulative dynamic pay
    /// is asked by its own name.
    fn pay_operation(&self) -> &'static str {
        if self.config.cumulative_dynamic_pay == Some(true) {
            "bpCumulativeDynamicPayRequest"
        } else {
            "bpPayRequest"
        }
    }

    /// Send an envelope to the gateway and read the code its answer starts with.
    async fn call(
        &self,
        operation: &str,
        envelope: String,
        stage: Stage,
        stakes: Stakes,
    ) -> Result<Answer> {
        let xml = support::soap_request(
            Self::NAME,
            stage,
            stakes,
            API_URL,
            // The WSDL gives every operation an empty SOAPAction.
            "",
            envelope,
            self.timeout,
        )
        .await?;
        let document = support::soap_answer(Self::NAME, stage, stakes, &xml)?;
        let response = format!("{operation}Response");

        Answer::parse(&document, &[response.as_str(), "return"], stage, stakes)
    }

    /// The envelope of an operation on a sale, which the confirmation, the settlement and the
    /// reversal share field for field.
    fn sale_envelope(
        &self,
        operation: &str,
        sale_order_id: &str,
        sale_reference_id: &str,
    ) -> String {
        soap::envelope(&format!(
            "<ns1:{operation} xmlns:ns1=\"{NAMESPACE}\">\
             <terminalId>{}</terminalId><userName>{}</userName><userPassword>{}</userPassword>\
             <orderId>{order}</orderId><saleOrderId>{order}</saleOrderId>\
             <saleReferenceId>{reference}</saleReferenceId></ns1:{operation}>",
            soap::escape(self.config.terminal_id.as_deref().unwrap_or_default()),
            soap::escape(self.config.username.as_deref().unwrap_or_default()),
            soap::escape(
                self.config
                    .password
                    .as_ref()
                    .map_or("", |secret| secret.expose())
            ),
            order = soap::escape(sale_order_id),
            reference = soap::escape(sale_reference_id),
        ))
    }

    /// Ask the gateway about a sale, which may move money.
    async fn sale(
        &self,
        operation: &str,
        stage: Stage,
        sale_order_id: &str,
        sale_reference_id: &str,
    ) -> Result<Answer> {
        self.call(
            operation,
            self.sale_envelope(operation, sale_order_id, sale_reference_id),
            stage,
            Stakes::MovesMoney,
        )
        .await
    }

    /// Undo a sale the gateway refused to confirm, as the PHP driver rolls it back.
    ///
    /// The rollback's own outcome doesn't change the refusal that caused it, so a failure here is
    /// only logged.
    async fn roll_back(&self, sale_order_id: &str, sale_reference_id: &str) {
        if let Err(error) = self
            .sale(
                "bpReversalRequest",
                Stage::Reverse,
                sale_order_id,
                sale_reference_id,
            )
            .await
        {
            tracing::debug!(gateway = Self::NAME, %error, "the rollback of a refused confirmation failed");
        }
    }

    /// The sale the callback names, once it's bound to the payment being confirmed.
    fn sale_of(&self, request: &VerifyRequest) -> Result<(String, String)> {
        let invalid = |reason: &str| {
            Error::validation(Stage::Callback, format!("the callback {reason}"))
                .with_gateway(Self::NAME)
                .with_transaction_id(&request.transaction_id)
        };

        match request.callback.get("RefId").map(str::trim) {
            Some(ref_id) if !ref_id.is_empty() && ref_id == request.transaction_id => {}
            Some(_) => {
                return Err(invalid(
                    "names another payment than the one being confirmed",
                ));
            }
            None => return Err(invalid("names no `RefId`")),
        }
        let order = request.callback.get("SaleOrderId").map(str::trim);
        let reference = request.callback.get("SaleReferenceId").map(str::trim);

        match (order, reference) {
            (Some(order), Some(reference)) if !order.is_empty() && !reference.is_empty() => {
                Ok((order.to_owned(), reference.to_owned()))
            }
            _ => Err(invalid("names no `SaleOrderId` and `SaleReferenceId`")),
        }
    }
}

impl Driver for Behpardakht {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("RefId")
            .map(str::trim)
            .filter(|ref_id| !ref_id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `RefId`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let amount = invoice.check()?.to_rial()?.minor();
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_BEHPARDAKHT_CALLBACK_URL",
            )?;
            let (local_date, local_time) = local_date_time();
            let operation = self.pay_operation();
            let description = support::detail(invoice, &["description"])
                .and_then(support::text)
                .map(|text| text.trim().to_owned())
                .filter(|text| !text.is_empty())
                .or_else(|| self.config.description.clone())
                .unwrap_or_default();
            let escape = |text: &str| soap::escape(text);
            // The WSDL's element order: `orderId` precedes `amount`, and
            // `bpCumulativeDynamicPayRequest` has no `payerId` element, so PHP's SOAP
            // client drops it there.
            let payer = if operation == "bpPayRequest" {
                format!("<payerId>{}</payerId>", escape(&payer_id(invoice)))
            } else {
                String::new()
            };

            let answer = self
                .call(
                    operation,
                    soap::envelope(&format!(
                        "<ns1:{operation} xmlns:ns1=\"{NAMESPACE}\">\
                         <terminalId>{}</terminalId><userName>{}</userName><userPassword>{}</userPassword>\
                         <orderId>{}</orderId><amount>{amount}</amount>\
                         <localDate>{}</localDate><localTime>{}</localTime>\
                         <additionalData>{}</additionalData><callBackUrl>{}</callBackUrl>\
                         {payer}</ns1:{operation}>",
                        escape(self.config.terminal_id.as_deref().unwrap_or_default()),
                        escape(self.config.username.as_deref().unwrap_or_default()),
                        escape(self.config.password.as_ref().map_or("", |secret| secret.expose())),
                        escape(&order_id(invoice)),
                        escape(&local_date),
                        escape(&local_time),
                        escape(&description),
                        escape(callback),
                    )),
                    Stage::Purchase,
                    Stakes::MovesNothing,
                )
                .await?;

            if answer.code != "0" {
                return Err(refused(&answer.code, Stage::Purchase));
            }
            let Some(ref_id) = answer.rest.first().filter(|ref_id| !ref_id.is_empty()) else {
                return Err(Error::new(
                    ErrorKind::Transient,
                    Stage::Purchase,
                    "the gateway accepted the payment but named no `RefId`",
                )
                .with_gateway(Self::NAME)
                .with_provider_code(&answer.code));
            };

            Ok(PurchaseResult {
                transaction_id: ref_id.clone(),
                action: PaymentAction::PostForm {
                    url: PAY_URL.to_owned(),
                    fields: [("RefId".to_owned(), ref_id.clone())]
                        .into_iter()
                        .chain(
                            support::detail(invoice, &["mobile"])
                                .and_then(support::text)
                                .map(|mobile| mobile.trim().to_owned())
                                .filter(|mobile| !mobile.is_empty())
                                .map(|mobile| ("MobileNo".to_owned(), mobile)),
                        )
                        .collect(),
                    cancel_url: None,
                },
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            // The callback's own code only ends the call early: what the gateway answers below is
            // what counts.
            if let Some(error) = callback_refusal(&request.callback) {
                return Err(error.with_transaction_id(&request.transaction_id));
            }
            let (sale_order_id, sale_reference_id) = self.sale_of(request)?;

            let verify = self
                .sale(
                    "bpVerifyRequest",
                    Stage::Verify,
                    &sale_order_id,
                    &sale_reference_id,
                )
                .await?;
            let verify_code = verify.code.parse::<i64>().ok();
            if verify_code != Some(0) {
                if verify_code != Some(43) {
                    self.roll_back(&sale_order_id, &sale_reference_id).await;
                }

                return Err(refused_confirmation(verify_code, &verify.code)
                    .with_transaction_id(&request.transaction_id));
            }

            let settle = self
                .sale(
                    "bpSettleRequest",
                    Stage::Settle,
                    &sale_order_id,
                    &sale_reference_id,
                )
                .await?;
            let settle_code = settle.code.parse::<i64>().ok();
            if settle_code != Some(0) {
                if settle_code != Some(45) && settle_code != Some(48) {
                    self.roll_back(&sale_order_id, &sale_reference_id).await;
                }

                return Err(refused(&settle.code, Stage::Settle)
                    .with_transaction_id(&request.transaction_id));
            }

            let mut receipt = Receipt::new(&request.transaction_id);

            receipt.reference_id = Some(sale_reference_id);
            // The gateway's answer names no amount, so what the sale was asked for is what it paid.
            receipt.amount = request
                .expected_amount()?
                .map(|amount| amount.to_rial())
                .transpose()?;
            receipt.card_pan_masked = request
                .callback
                .get("CardHolderPan")
                .filter(|pan| !pan.is_empty())
                .map(str::to_owned);
            for name in [
                "RefId",
                "SaleOrderId",
                "CardHolderPan",
                "CardHolderInfo",
                "SaleReferenceId",
            ] {
                if let Some(value) = request.callback.get(name) {
                    receipt.details.insert(name.to_owned(), Value::from(value));
                }
            }

            Ok(receipt)
        })
    }

    fn reverse<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<ReverseResult>> {
        Box::pin(async move {
            let id = transaction_id.trim();
            let (order, reference) = id
                .split_once(',')
                .filter(|(order, reference)| numeric(order) && numeric(reference))
                .ok_or_else(|| {
                    Error::validation(
                        Stage::Reverse,
                        "a reversal names the sale as `saleOrderId,saleReferenceId`, as the receipt gives them",
                    )
                    .with_gateway(Self::NAME)
                    .with_transaction_id(id)
                })?;

            let answer = self
                .sale("bpReversalRequest", Stage::Reverse, order, reference)
                .await?;

            match answer.code.parse::<i64>().ok() {
                Some(0) => Ok(ReverseResult {
                    transaction_id: id.to_owned(),
                    reversed: true,
                }),
                _ => Err(refused(&answer.code, Stage::Reverse).with_transaction_id(id)),
            }
        })
    }
}

impl fmt::Debug for Behpardakht {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Behpardakht")
            .field("terminal_id", &self.config.terminal_id)
            .field("callback_url", &self.config.callback_url)
            .field(
                "cumulative_dynamic_pay",
                &self.config.cumulative_dynamic_pay,
            )
            .finish_non_exhaustive()
    }
}

impl Answer {
    /// Read the `return` text of an operation's answer, which the gateway separates with commas.
    fn parse(
        document: &roxmltree::Document<'_>,
        path: &[&str],
        stage: Stage,
        stakes: Stakes,
    ) -> Result<Self> {
        let Some(text) = soap::text(document, path).filter(|text| !text.trim().is_empty()) else {
            return Err(Error::new(
                unknown(stage, stakes),
                stage,
                "the gateway's answer names no result",
            )
            .with_gateway(Behpardakht::NAME));
        };
        let mut fields = text.split(',').map(|field| field.trim().to_owned());

        Ok(Self {
            code: fields.next().unwrap_or_default(),
            rest: fields.collect(),
        })
    }
}

/// A refusal of the confirmation itself, which says whether the payment was confirmed before or
/// the buyer gave up.
fn refused_confirmation(code: Option<i64>, raw: &str) -> Error {
    match code {
        Some(17) => Error::new(
            ErrorKind::UserCancelled,
            Stage::Verify,
            "the buyer gave up at the gateway",
        )
        .with_provider_code(raw),
        Some(43) => Error::new(
            ErrorKind::AlreadyVerified,
            Stage::Verify,
            "the payment was confirmed before",
        )
        .with_provider_code(raw),
        _ => refused(raw, Stage::Verify),
    }
}

/// The refusal the callback's own `ResCode` names.
///
/// The PHP driver refuses any callback whose `ResCode` isn't `0`, including a
/// callback that carries none.
fn callback_refusal(callback: &Callback) -> Option<Error> {
    let code = callback.get("ResCode").map(str::trim).unwrap_or_default();
    if support::integer(&Value::String(code.to_owned())) == Some(0) {
        return None;
    }
    if code.is_empty() {
        return Some(
            Error::new(
                ErrorKind::Refused,
                Stage::Verify,
                "the callback names no `ResCode`",
            )
            .with_gateway(Behpardakht::NAME),
        );
    }

    match code {
        "17" => Some(
            Error::new(
                ErrorKind::UserCancelled,
                Stage::Verify,
                "the buyer gave up at the gateway",
            )
            .with_gateway(Behpardakht::NAME)
            .with_provider_code(code),
        ),
        "43" => Some(
            Error::new(
                ErrorKind::AlreadyVerified,
                Stage::Verify,
                "the payment was confirmed before",
            )
            .with_gateway(Behpardakht::NAME)
            .with_provider_code(code),
        ),
        code => Some(refused(code, Stage::Verify)),
    }
}

/// The kind an answer that names no result leaves at this step.
fn unknown(stage: Stage, stakes: Stakes) -> ErrorKind {
    match stakes {
        Stakes::MovesMoney if stage.moves_money() => ErrorKind::Uncertain,
        _ => ErrorKind::Transient,
    }
}

/// The settings lack a value the gateway needs.
fn missing(variable: &str, what: &str) -> Error {
    Error::config(format!(
        "`{variable}` is unset, so the gateway has no {what}"
    ))
    .with_gateway(Behpardakht::NAME)
}

/// A refusal that names the gateway's own code.
fn refused(code: &str, stage: Stage) -> Error {
    Error::new(
        ErrorKind::Refused,
        stage,
        format!("the gateway refused the operation with code `{code}`"),
    )
    .with_gateway(Behpardakht::NAME)
    .with_provider_code(code)
}

fn numeric(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// The order id a payment starts with: the CRC-32 of the invoice's own reference, as the PHP
/// driver computes `crc32($invoice->getUuid())`.
fn order_id(invoice: &Invoice) -> String {
    let reference = invoice
        .transaction_id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    crc32(&reference).to_string()
}

/// The CRC-32 of the text, as PHP's `crc32` numbers the order the gateway is asked for.
fn crc32(text: &str) -> u32 {
    let mut crc = u32::MAX;
    for byte in text.bytes() {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

/// The payer's id at the gateway: the invoice's, or the gateway's "no payer" of `0`.
fn payer_id(invoice: &Invoice) -> String {
    support::detail(invoice, &["payerId"])
        .and_then(support::text)
        .map(|text| text.trim().to_owned())
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| "0".to_owned())
}

/// The local date and time the payment is asked with, as `Ymd` and `Gis` in Iran's time, which
/// is what the gateway compares them to.
fn local_date_time() -> (String, String) {
    const DAY: u64 = 86_400;
    const IRAN: u64 = 3 * 3_600 + 1_800;
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
        .saturating_add(IRAN);
    let (year, month, day) = civil_from_days(i64::try_from(seconds / DAY).unwrap_or(0));
    let time = seconds % DAY;

    (
        format!("{year:04}{month:02}{day:02}"),
        format!("{}{:02}{:02}", time / 3_600, time % 3_600 / 60, time % 60),
    )
}

/// The civil date of a day since the Unix epoch (Howard Hinnant's `civil_from_days`).
fn civil_from_days(day: i64) -> (i64, u64, u64) {
    let day = day + 719_468;
    let era = day.div_euclid(146_097);
    let day_of_era = day.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };

    (
        year + i64::from(month <= 2),
        u64::try_from(month).unwrap_or(1),
        u64::try_from(day).unwrap_or(1),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Settings;
    use crate::drivers::testing::with_env;
    use crate::error::ErrorKind;
    use crate::money::{Currency, Money};
    use laravel::http::client;

    const SETTINGS: &[(&str, &str)] = &[
        ("MULTIPAY_BEHPARDAKHT_TERMINAL_ID", "12345"),
        ("MULTIPAY_BEHPARDAKHT_USERNAME", "user & <co>"),
        ("MULTIPAY_BEHPARDAKHT_PASSWORD", "pass\"'word"),
        (
            "MULTIPAY_BEHPARDAKHT_CALLBACK_URL",
            "http://shop.test/callback",
        ),
    ];

    const FAULT: &str = "<?xml version=\"1.0\"?><soapenv:Envelope xmlns:soapenv=\"http://schemas.xmlsoap.org/soap/envelope/\">\
        <soapenv:Body><soapenv:Fault><faultcode>soap:Server</faultcode><faultstring>merchant not found</faultstring></soapenv:Fault></soapenv:Body></soapenv:Envelope>";

    /// The gateway's answer to one operation, with this `return` text.
    fn answer(operation: &str, text: &str) -> String {
        format!(
            "<?xml version=\"1.0\"?><soapenv:Envelope xmlns:soapenv=\"http://schemas.xmlsoap.org/soap/envelope/\">\
             <soapenv:Body><ns1:{operation}Response xmlns:ns1=\"http://interfaces.core.sw.bps.com/\">\
             <return>{text}</return></ns1:{operation}Response></soapenv:Body></soapenv:Envelope>"
        )
    }

    fn body(request: &client::Request) -> String {
        String::from_utf8_lossy(request.body()).into_owned()
    }

    fn settled() -> String {
        answer("bpSettleRequest", "0,83921,83921,1234567,REF1")
    }

    fn confirmed() -> String {
        answer("bpVerifyRequest", "0,83921,83921,1234567,REF1")
    }

    fn driver() -> Behpardakht {
        Behpardakht::new(
            laravel::config().section::<BehpardakhtConfig>().clone(),
            &laravel::config().section::<Settings>().clone(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(1_250, Currency::Irt))
            .detail("description", "a <book> & a pen")
    }

    fn callback(res_code: &str, ref_id: &str) -> Callback {
        Callback::from_pairs([
            ("ResCode", res_code),
            ("RefId", ref_id),
            ("SaleOrderId", "83921"),
            ("SaleReferenceId", "1234567"),
            ("CardHolderPan", "603799**9999"),
            ("CardHolderInfo", "buyer"),
        ])
    }

    fn confirm(res_code: &str) -> VerifyRequest {
        VerifyRequest::new("REF1", callback(res_code, "REF1")).with_invoice(invoice())
    }

    #[tokio::test]
    async fn a_purchase_posts_the_reference_to_the_payment_page() {
        with_env(SETTINGS.to_vec(), || async {
            let http = client::fake().with(
                "bpm.shaparak.ir/*",
                client::response().body(answer("bpPayRequest", "0,REF1")),
            );
            let invoice = invoice()
                .transaction_id("77")
                .detail("mobile", "09121234567")
                .detail("payerId", "9");
            let purchase = driver().purchase(&invoice).await.unwrap();

            let requests = http.sent();
            let body = body(&requests[0]);

            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].url(), API_URL);
            assert_eq!(requests[0].header("SOAPAction"), Some(""));
            assert!(
                body.contains(
                    "<ns1:bpPayRequest xmlns:ns1=\"http://interfaces.core.sw.bps.com/\">"
                )
            );
            assert!(body.contains("<terminalId>12345</terminalId>"));
            assert!(body.contains("<userName>user &amp; &lt;co&gt;</userName>"));
            assert!(body.contains("<userPassword>pass&quot;&apos;word</userPassword>"));
            assert!(
                body.contains("<orderId>1768101828</orderId><amount>12500</amount>"),
                "the crc32 of the reference precedes the rial amount: {body}"
            );
            assert!(body.contains("<additionalData>a &lt;book&gt; &amp; a pen</additionalData>"));
            assert!(body.contains("<callBackUrl>http://shop.test/callback</callBackUrl>"));
            assert!(body.contains("<payerId>9</payerId>"));
            assert!(
                body.contains("<localDate>") && body.contains("<localTime>"),
                "{body}"
            );
            assert!(
                !body.contains("pass\"'word") && !body.contains("<co>"),
                "{body}"
            );

            assert_eq!(purchase.transaction_id, "REF1");
            let PaymentAction::PostForm {
                url,
                fields,
                cancel_url,
            } = purchase.action
            else {
                panic!("Mellat takes the reference as a posted form")
            };
            assert_eq!(url, PAY_URL);
            assert_eq!(fields.len(), 2);
            assert_eq!(fields[0], ("RefId".to_owned(), "REF1".to_owned()));
            assert_eq!(fields[1], ("MobileNo".to_owned(), "09121234567".to_owned()));
            assert_eq!(cancel_url, None);
        })
        .await;
    }

    #[tokio::test]
    async fn a_cumulative_terminal_asks_under_its_own_operation() {
        with_env(
            SETTINGS
                .iter()
                .copied()
                .chain([("MULTIPAY_BEHPARDAKHT_CUMULATIVE_DYNAMIC_PAY", "true")])
                .collect(),
            || async {
                let http = client::fake().with(
                    "bpm.shaparak.ir/*",
                    client::response().body(answer("bpCumulativeDynamicPayRequest", "0,REF9")),
                );

                assert_eq!(
                    driver()
                        .purchase(&invoice().detail("payerId", "9"))
                        .await
                        .unwrap()
                        .transaction_id,
                    "REF9"
                );
                assert_eq!(http.sent()[0].header("SOAPAction"), Some(""));
                let body = body(&http.sent()[0]);
                assert!(
                    body.contains(
                        "<ns1:bpCumulativeDynamicPayRequest xmlns:ns1=\"http://interfaces.core.sw.bps.com/\">"
                    ),
                    "{body}"
                );
                assert!(
                    !body.contains("<payerId>"),
                    "the cumulative operation has no payerId element: {body}"
                );
            },
        )
        .await;
    }

    #[tokio::test]
    async fn a_confirmation_confirms_and_then_settles_the_sale() {
        with_env(
            SETTINGS.to_vec(),
            || async {
                let http = client::fake().with(
                    "bpm.shaparak.ir/*",
                    client::sequence().push(confirmed()).push(settled()),
                );
                let receipt = driver().verify(&confirm("0")).await.unwrap();
                let requests = http.sent();

                assert_eq!(requests.len(), 2, "the confirmation settles in the same call");
                assert_eq!(requests[0].header("SOAPAction"), Some(""));
                assert_eq!(requests[1].header("SOAPAction"), Some(""));
                assert!(body(&requests[0]).contains("<ns1:bpVerifyRequest xmlns:ns1=\"http://interfaces.core.sw.bps.com/\">"));
                assert!(body(&requests[1]).contains("<ns1:bpSettleRequest xmlns:ns1=\"http://interfaces.core.sw.bps.com/\">"));
                for request in &requests {
                    let body = body(request);

                    assert_eq!(request.url(), API_URL);
                    assert!(body.contains("<orderId>83921</orderId><saleOrderId>83921</saleOrderId><saleReferenceId>1234567</saleReferenceId>"), "{body}");
                    assert!(!body.contains("pass\"'word"), "{body}");
                }

                assert_eq!(receipt.transaction_id, "REF1");
                assert_eq!(receipt.reference_id.as_deref(), Some("1234567"));
                assert_eq!(receipt.amount, Some(Money::from_minor(12_500, Currency::Irr)));
                assert_eq!(receipt.card_pan_masked.as_deref(), Some("603799**9999"));
                assert_eq!(receipt.paid_at, None);
                assert_eq!(receipt.get_detail("SaleOrderId"), Some(&Value::from("83921")));
                assert_eq!(receipt.get_detail("CardHolderInfo"), Some(&Value::from("buyer")));
                assert_eq!(receipt.get_detail("RefId"), Some(&Value::from("REF1")));
            },
        )
        .await;
    }

    #[tokio::test]
    async fn a_refused_confirmation_is_rolled_back_and_a_repeated_one_isnt() {
        with_env(SETTINGS.to_vec(), || async {
            let driver = driver();
            let http = client::fake().with(
                "bpm.shaparak.ir/*",
                client::sequence()
                    .push(answer("bpVerifyRequest", "34,83921,83921,1234567,REF1"))
                    .push(answer("bpReversalRequest", "0,83921,83921,1234567,REF1"))
                    .push(answer("bpVerifyRequest", "43,83921,83921,1234567,REF1"))
                    .push(answer("bpVerifyRequest", "17,83921,83921,1234567,REF1")),
            );
            let refused = driver.verify(&confirm("0")).await.unwrap_err();
            let repeated = driver.verify(&confirm("0")).await.unwrap_err();
            let cancelled = driver.verify(&confirm("0")).await.unwrap_err();

            assert_eq!(refused.kind(), ErrorKind::Refused);
            assert_eq!(refused.provider_code(), Some("34"));
            assert_eq!(refused.transaction_id(), Some("REF1"));
            assert_eq!(refused.gateway(), Some("behpardakht"));
            assert!(repeated.is_already_verified());
            assert_eq!(repeated.provider_code(), Some("43"));
            assert!(cancelled.is_user_cancelled());
            assert_eq!(cancelled.provider_code(), Some("17"));

            let sent = http.sent();
            let actions: Vec<_> = sent
                .iter()
                .map(|request| request.header("SOAPAction"))
                .collect();
            assert_eq!(
                actions,
                [Some(""); 5],
                "the WSDL gives every operation an empty SOAPAction"
            );
            let operations: Vec<_> = sent
                .iter()
                .map(|request| {
                    let body = body(request);
                    if body.contains("<ns1:bpVerifyRequest ") {
                        "bpVerifyRequest"
                    } else if body.contains("<ns1:bpReversalRequest ") {
                        "bpReversalRequest"
                    } else {
                        "other"
                    }
                })
                .collect();
            assert_eq!(
                operations,
                [
                    "bpVerifyRequest",
                    "bpReversalRequest",
                    "bpVerifyRequest",
                    "bpVerifyRequest",
                    "bpReversalRequest",
                ],
                "every refusal but a repeated confirmation is rolled back"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_refused_settlement_is_rolled_back_unless_the_sale_is_already_settled() {
        with_env(SETTINGS.to_vec(), || async {
            let http = client::fake().with(
                "bpm.shaparak.ir/*",
                client::sequence()
                    .push(confirmed())
                    .push(answer("bpSettleRequest", "45,83921,83921,1234567,REF1"))
                    .push(confirmed())
                    .push(answer("bpSettleRequest", "34,83921,83921,1234567,REF1"))
                    .push(answer("bpReversalRequest", "0,83921,83921,1234567,REF1")),
            );
            let settled_before = driver().verify(&confirm("0")).await.unwrap_err();
            let refused = driver().verify(&confirm("0")).await.unwrap_err();

            assert_eq!(settled_before.provider_code(), Some("45"));
            assert_eq!(settled_before.kind(), ErrorKind::Refused);
            assert_eq!(refused.provider_code(), Some("34"));
            assert_eq!(refused.stage(), Stage::Settle);
            assert_eq!(
                http.sent().len(),
                5,
                "only the second refusal is rolled back"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_is_bound_to_the_payment_it_confirms() {
        with_env(SETTINGS.to_vec(), || async {
            let driver = driver();
            let http = client::fake().with("bpm.shaparak.ir/*", client::response());

            let other = VerifyRequest::new("REF1", callback("0", "REF2")).with_invoice(invoice());
            let other = driver.verify(&other).await.unwrap_err();
            let no_sale = VerifyRequest::new(
                "REF1",
                Callback::from_pairs([("ResCode", "0"), ("RefId", "REF1")]),
            );
            let no_sale = driver.verify(&no_sale).await.unwrap_err();
            let cancelled = driver.verify(&confirm("17")).await.unwrap_err();
            let refused = driver.verify(&confirm("21")).await.unwrap_err();

            assert_eq!(other.kind(), ErrorKind::Validation);
            assert_eq!(other.stage(), Stage::Callback);
            assert_eq!(other.transaction_id(), Some("REF1"));
            assert_eq!(no_sale.kind(), ErrorKind::Validation);
            assert!(cancelled.is_user_cancelled());
            assert_eq!(cancelled.provider_code(), Some("17"));
            assert_eq!(refused.kind(), ErrorKind::Refused);
            assert_eq!(refused.provider_code(), Some("21"));
            let missing_code = driver
                .verify(&VerifyRequest::new(
                    "REF1",
                    Callback::from_pairs([
                        ("RefId", "REF1"),
                        ("SaleOrderId", "83921"),
                        ("SaleReferenceId", "1234567"),
                    ]),
                ))
                .await
                .unwrap_err();

            assert_eq!(missing_code.kind(), ErrorKind::Refused);
            assert_eq!(missing_code.stage(), Stage::Verify);
            assert!(
                http.sent().is_empty(),
                "a refused callback never reaches the gateway"
            );

            assert_eq!(
                driver
                    .extract_transaction_id(&callback("0", "REF1"))
                    .unwrap(),
                "REF1"
            );
            let missing = driver
                .extract_transaction_id(&Callback::from_pairs([("SaleOrderId", "83921")]))
                .unwrap_err();
            assert_eq!(missing.kind(), ErrorKind::Validation);
            assert_eq!(missing.stage(), Stage::Callback);
            assert_eq!(missing.gateway(), Some("behpardakht"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_refused_purchase_names_the_code() {
        with_env(SETTINGS.to_vec(), || async {
            let _http = client::fake().with(
                "bpm.shaparak.ir/*",
                client::response().body(answer("bpPayRequest", "21,")),
            );
            let error = driver().purchase(&invoice()).await.unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Refused);
            assert_eq!(error.provider_code(), Some("21"));
            assert_eq!(error.stage(), Stage::Purchase);
            assert_eq!(error.gateway(), Some("behpardakht"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_refused_reversal_names_the_code() {
        with_env(SETTINGS.to_vec(), || async {
            let http = client::fake().with(
                "bpm.shaparak.ir/*",
                client::response().body(answer("bpReversalRequest", "48,83921,83921,1234567,REF1")),
            );
            let error = driver().reverse("83921,1234567").await.unwrap_err();
            let malformed = driver().reverse("REF1").await.unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Refused);
            assert_eq!(error.provider_code(), Some("48"));
            assert_eq!(error.stage(), Stage::Reverse);
            assert_eq!(error.transaction_id(), Some("83921,1234567"));
            assert_eq!(malformed.kind(), ErrorKind::Validation);
            assert_eq!(
                http.sent().len(),
                1,
                "a malformed reversal is refused before it's sent"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_reversal_is_sent_with_the_sale_it_names() {
        with_env(SETTINGS.to_vec(), || async {
            let http = client::fake().with(
                "bpm.shaparak.ir/*",
                client::response().body(answer("bpReversalRequest", "0,83921,83921,1234567,REF1")),
            );

            assert!(driver().reverse("83921,1234567").await.unwrap().reversed);
            let request = &http.sent()[0];
            let body = body(request);

            assert_eq!(request.header("SOAPAction"), Some(""));
            assert!(body.contains(
                "<ns1:bpReversalRequest xmlns:ns1=\"http://interfaces.core.sw.bps.com/\">"
            ));
            assert!(body.contains("<saleReferenceId>1234567</saleReferenceId>"));
            assert!(!body.contains("pass\"'word"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_answer_is_uncertain_at_verify_and_transient_at_purchase() {
        with_env(SETTINGS.to_vec(), || async {
            let driver = driver();

            async fn lost(driver: &Behpardakht, fake: impl Into<client::FakeHandler>) {
                let _http = client::fake().with("bpm.shaparak.ir/*", fake);
                let verify = driver.verify(&confirm("0")).await.unwrap_err();
                let purchase = driver.purchase(&invoice()).await.unwrap_err();

                assert!(verify.is_uncertain(), "{verify}");
                assert_eq!(verify.stage(), Stage::Verify);
                assert_eq!(verify.gateway(), Some("behpardakht"));
                assert_eq!(purchase.kind(), ErrorKind::Transient, "{purchase}");
                assert_eq!(purchase.stage(), Stage::Purchase);
                assert!(!purchase.is_uncertain());
            }

            lost(&driver, client::failed_connection()).await;
            lost(
                &driver,
                client::response().status(500).body("<html>busy</html>"),
            )
            .await;
            lost(
                &driver,
                client::response().body(answer("bpVerifyRequest", "")),
            )
            .await;
        })
        .await;
    }

    #[tokio::test]
    async fn a_fault_is_a_refusal() {
        with_env(SETTINGS.to_vec(), || async {
            let _http = client::fake().with("bpm.shaparak.ir/*", client::response().body(FAULT));
            let verify = driver().verify(&confirm("0")).await.unwrap_err();
            let purchase = driver().purchase(&invoice()).await.unwrap_err();

            assert_eq!(verify.kind(), ErrorKind::Refused);
            assert_eq!(purchase.kind(), ErrorKind::Refused);
            assert!(
                verify.message().contains("merchant not found"),
                "{}",
                verify.message()
            );
        })
        .await;
    }

    #[tokio::test]
    async fn every_credential_the_settings_lack_is_named() {
        for (variable, _) in SETTINGS {
            let vars: Vec<_> = SETTINGS
                .iter()
                .copied()
                .filter(|(set, _)| set != variable)
                .collect();

            with_env(vars, || async {
                let error = Behpardakht::new(
                    laravel::config().section::<BehpardakhtConfig>().clone(),
                    &laravel::config().section::<Settings>().clone(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{variable}");
                assert!(error.message().contains(variable), "{}", error.message());
                assert_eq!(error.gateway(), Some("behpardakht"));
            })
            .await;
        }

        with_env(
            SETTINGS
                .iter()
                .copied()
                .filter(|(set, _)| *set != "MULTIPAY_BEHPARDAKHT_CALLBACK_URL")
                .chain([("MULTIPAY_BEHPARDAKHT_CALLBACK_URL", "javascript:alert(1)")])
                .collect(),
            || async {
                let error = Behpardakht::new(
                    laravel::config().section::<BehpardakhtConfig>().clone(),
                    &laravel::config().section::<Settings>().clone(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config);
                assert!(
                    error
                        .message()
                        .contains("MULTIPAY_BEHPARDAKHT_CALLBACK_URL")
                );
            },
        )
        .await;
    }

    #[tokio::test]
    async fn the_driver_offers_what_it_implements_and_hides_its_password() {
        with_env(SETTINGS.to_vec(), || async {
            let driver = driver();

            assert_eq!(
                driver.capabilities(),
                [Capability::Purchase, Capability::Verify, Capability::Reverse]
            );
            assert!(!driver.supports(Capability::Settle), "settling is part of confirming");
            assert_eq!(driver.name(), "behpardakht");
            assert_eq!(
                format!("{driver:?}"),
                "Behpardakht { terminal_id: Some(\"12345\"), callback_url: Some(\"http://shop.test/callback\"), cumulative_dynamic_pay: None, .. }"
            );
            assert!(!format!("{driver:?}").contains("pass"));
        })
        .await;
    }

    #[test]
    fn the_local_date_is_irans_calendar_date() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_723), (2024, 1, 1));
        let (date, time) = local_date_time();

        assert_eq!(date.len(), 8);
        assert!((5..=6).contains(&time.len()));
    }

    #[test]
    fn crc32_matches_phps() {
        assert_eq!(crc32("77"), 1_768_101_828);
        assert_eq!(crc32("order-1"), 3_769_860_079);
        assert_eq!(crc32("a"), 0xE8B7_BE43);
        assert_eq!(crc32(""), 0);
    }
}
