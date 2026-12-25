//! A driver for Parsian (PASARGAD E-Commerce, PEC), the gateway that answers in SOAP.
//!
//! It does what Shetabit Multipay's `parsian` driver does: `SalePaymentRequest` starts a payment,
//! the buyer's browser opens the gateway's page with the `Token` in the query string, and
//! `ConfirmPayment` confirms a payment, which moves the money in the same call. `ReversalRequest`
//! gives a payment back.

use std::fmt;
use std::time::Duration;

use serde_json::Value;

use crate::config::{ParsianConfig, Settings};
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

/// Where the gateway answers `SalePaymentRequest`.
pub const SALE_URL: &str = "https://pec.shaparak.ir/NewIPGServices/Sale/SaleService.asmx?wsdl";

/// Where the gateway answers `ConfirmPayment`.
pub const CONFIRM_URL: &str =
    "https://pec.shaparak.ir/NewIPGServices/Confirm/ConfirmService.asmx?wsdl";

/// Where the gateway answers `ReversalRequest`.
pub const REVERSAL_URL: &str =
    "https://pec.shaparak.ir/NewIPGServices/Reverse/ReversalService.asmx?wsdl";

/// The page the buyer pays on, which the browser opens with `Token` in the query string.
pub const PAY_URL: &str = "https://pec.shaparak.ir/NewIPG/";

/// The namespace of the `SaleService` WSDL.
const SALE_NAMESPACE: &str = "https://pec.Shaparak.ir/NewIPGServices/Sale/SaleService";

/// The namespace of the `ConfirmService` WSDL.
const CONFIRM_NAMESPACE: &str = "https://pec.Shaparak.ir/NewIPGServices/Confirm/ConfirmService";

/// The namespace of the `ReversalService` WSDL.
const REVERSAL_NAMESPACE: &str = "https://pec.Shaparak.ir/NewIPGServices/Reversal/ReversalService";

/// The fields of a result the gateway answered with.
struct Answer {
    status: Option<String>,
    token: String,
    reference: String,
    amount: Option<i64>,
    card: Option<String>,
    message: Option<String>,
}

/// The Parsian (PEC) gateway.
pub struct Parsian {
    /// The gateway's settings.
    config: ParsianConfig,
    /// How long one request to the gateway may take.
    timeout: Duration,
}

impl Parsian {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "parsian";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`] error naming the variable
    /// when the merchant's login account or the callback address is unset, or when the address
    /// isn't an absolute `http://` or `https://` one.
    pub fn new(config: ParsianConfig, settings: &Settings) -> Result<Self> {
        if config
            .merchant_id
            .as_ref()
            .is_none_or(|merchant| merchant.is_empty())
        {
            return Err(Error::config(
                "`MULTIPAY_PARSIAN_MERCHANT_ID` is unset, so the gateway has no login account",
            )
            .with_gateway(Self::NAME));
        }
        if let Err(error) = crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_PARSIAN_CALLBACK_URL",
        ) {
            return Err(error.with_gateway(Self::NAME));
        }

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// Send an envelope to one of the gateway's services and read the result it answers with.
    async fn call(
        &self,
        url: &str,
        namespace: &str,
        operation: &str,
        data: &str,
        stage: Stage,
        stakes: Stakes,
    ) -> Result<Answer> {
        let envelope = soap::envelope(&format!(
            "<tem:{operation} xmlns:tem=\"{namespace}\"><tem:requestData>{data}</tem:requestData></tem:{operation}>"
        ));
        let xml = support::soap_request(
            Self::NAME,
            stage,
            stakes,
            url,
            // The WSDL's SOAPAction is the service namespace followed by the operation.
            &format!("{namespace}/{operation}"),
            envelope,
            self.timeout,
        )
        .await?;
        let document = support::soap_answer(Self::NAME, stage, stakes, &xml)?;

        Ok(Answer::read(&document, &format!("{operation}Result")))
    }

    /// Ask `ConfirmPayment` or `ReversalRequest` about a sale, at the step the operation belongs
    /// to.
    async fn confirm(
        &self,
        url: &str,
        namespace: &str,
        operation: &str,
        token: &str,
        stage: Stage,
    ) -> Result<Answer> {
        self.call(
            url,
            namespace,
            operation,
            &self.data(&[("LoginAccount", self.login()), ("Token", token)]),
            stage,
            Stakes::MovesMoney,
        )
        .await
    }

    /// The login account, which the settings keep hidden.
    fn login(&self) -> &str {
        self.config
            .merchant_id
            .as_ref()
            .map_or("", |secret| secret.expose())
    }

    /// The fields the gateway asks for, escaped and in the service's namespace.
    fn data(&self, fields: &[(&str, &str)]) -> String {
        fields
            .iter()
            .map(|(name, value)| format!("<tem:{name}>{}</tem:{name}>", soap::escape(value)))
            .collect()
    }
}

impl Driver for Parsian {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("Token")
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `Token`")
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
                "MULTIPAY_PARSIAN_CALLBACK_URL",
            )?;
            let description = support::detail(invoice, &["description"])
                .and_then(support::text)
                .map(|text| text.trim().to_owned())
                .filter(|text| !text.is_empty())
                .or_else(|| self.config.description.clone())
                .unwrap_or_default();
            let originator = support::detail(invoice, &["phone", "cellphone", "mobile"])
                .and_then(support::text)
                .map(|text| text.trim().to_owned())
                .unwrap_or_default();
            let order_id = order_id(invoice);
            // The WSDL's element order: `AdditionalData` precedes `Originator`.
            let data = self.data(&[
                ("LoginAccount", self.login()),
                ("Amount", &amount.to_string()),
                ("OrderId", &order_id),
                ("CallBackUrl", callback),
                ("AdditionalData", &description),
                ("Originator", &originator),
            ]);
            let answer = self
                .call(
                    SALE_URL,
                    SALE_NAMESPACE,
                    "SalePaymentRequest",
                    &data,
                    Stage::Purchase,
                    Stakes::MovesNothing,
                )
                .await?;

            let token = answer.token.trim();
            if answer
                .status
                .as_deref()
                .and_then(|status| status.parse::<i64>().ok())
                != Some(0)
                || token.is_empty()
                || token == "0"
            {
                return Err(answer.refused(Stage::Purchase, Stakes::MovesNothing));
            }
            let action = PaymentAction::Redirect(http::url_with_query(
                PAY_URL,
                &[("Token", &answer.token)],
            )?);

            Ok(PurchaseResult {
                transaction_id: answer.token.clone(),
                action,
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            // The callback's token is bound to the payment being confirmed, and the gateway alone
            // says whether it was paid.
            let invalid = |reason: &str| {
                Error::validation(Stage::Callback, format!("the callback {reason}"))
                    .with_gateway(Self::NAME)
                    .with_transaction_id(&request.transaction_id)
            };
            let callback_token = request
                .callback
                .get("Token")
                .map(str::trim)
                .unwrap_or_default();
            let token = match request.transaction_id.trim() {
                "" => callback_token,
                _ => request.transaction_id.trim(),
            };

            if token.is_empty() {
                return Err(Error::new(
                    ErrorKind::UserCancelled,
                    Stage::Verify,
                    "the buyer gave up at the gateway",
                )
                .with_gateway(Self::NAME)
                .with_provider_code(request.callback.get("status").unwrap_or_default())
                .with_transaction_id(&request.transaction_id));
            }
            if !callback_token.is_empty() && callback_token != token {
                return Err(invalid(
                    "names another payment than the one being confirmed",
                ));
            }

            let answer = self
                .confirm(
                    CONFIRM_URL,
                    CONFIRM_NAMESPACE,
                    "ConfirmPayment",
                    token,
                    Stage::Verify,
                )
                .await?;
            let reference = &answer.reference;
            let status = answer
                .status
                .as_deref()
                .and_then(|status| status.parse::<i64>().ok());
            let rrn = reference.trim().parse::<i64>().ok().filter(|rrn| *rrn > 0);

            match status {
                Some(-1531) => {
                    return Err(Error::new(
                        ErrorKind::UserCancelled,
                        Stage::Verify,
                        "the buyer gave up at the gateway",
                    )
                    .with_gateway(Self::NAME)
                    .with_provider_code("-1531")
                    .with_transaction_id(&request.transaction_id));
                }
                Some(-1533) => {
                    return Err(Error::new(
                        ErrorKind::AlreadyVerified,
                        Stage::Verify,
                        "the payment was confirmed before",
                    )
                    .with_gateway(Self::NAME)
                    .with_provider_code("-1533")
                    .with_transaction_id(&request.transaction_id));
                }
                Some(0) if rrn.is_some() => {}
                _ => {
                    return Err(answer
                        .refused(Stage::Verify, Stakes::MovesMoney)
                        .with_transaction_id(&request.transaction_id));
                }
            }

            let mut receipt = Receipt::new(&request.transaction_id);

            receipt.reference_id = Some(reference.clone());
            receipt.amount = support::paid(Self::NAME, request, answer.amount)?;
            receipt.card_pan_masked = answer.card.clone();
            if let Some(message) = &answer.message {
                receipt
                    .details
                    .insert("Message".to_owned(), Value::from(message.as_str()));
            }

            Ok(receipt)
        })
    }

    fn reverse<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<ReverseResult>> {
        Box::pin(async move {
            let token = transaction_id.trim();

            if token.is_empty() {
                return Err(Error::validation(
                    Stage::Reverse,
                    "a reversal names the payment by its token",
                )
                .with_gateway(Self::NAME));
            }
            let answer = self
                .confirm(
                    REVERSAL_URL,
                    REVERSAL_NAMESPACE,
                    "ReversalRequest",
                    token,
                    Stage::Reverse,
                )
                .await?;

            match answer
                .status
                .as_deref()
                .and_then(|status| status.parse::<i64>().ok())
            {
                Some(0) => Ok(ReverseResult {
                    transaction_id: token.to_owned(),
                    reversed: true,
                }),
                _ => Err(answer
                    .refused(Stage::Reverse, Stakes::MovesMoney)
                    .with_transaction_id(token)),
            }
        })
    }
}

impl fmt::Debug for Parsian {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Parsian")
            .field("callback_url", &self.config.callback_url)
            .finish_non_exhaustive()
    }
}

impl Answer {
    /// The fields of the result the gateway answered with, read by their local names.
    fn read(document: &roxmltree::Document<'_>, result: &str) -> Self {
        let field = |name| soap::text(document, &[result, name]).map(str::trim);

        Self {
            status: field("Status").map(str::to_owned),
            token: field("Token").unwrap_or_default().to_owned(),
            reference: field("RRN").unwrap_or_default().to_owned(),
            amount: field("Amount").and_then(|amount| amount.parse().ok()),
            card: field("CardNumberMasked").map(str::to_owned),
            message: field("Message")
                .filter(|message| !message.is_empty())
                .map(str::to_owned),
        }
    }

    /// A refusal that names the gateway's own status and message, or the unknown outcome of an
    /// answer that names no status.
    fn refused(&self, stage: Stage, stakes: Stakes) -> Error {
        let Some(status) = self.status.as_deref() else {
            let kind = match stakes {
                Stakes::MovesMoney if stage.moves_money() => ErrorKind::Uncertain,
                _ => ErrorKind::Transient,
            };

            return Error::new(kind, stage, "the gateway's answer names no status")
                .with_gateway(Parsian::NAME);
        };
        let message = match self.message.as_deref() {
            Some(message) => format!("the gateway refused the operation: {message}"),
            None => "the gateway refused the operation".to_owned(),
        };

        Error::new(ErrorKind::Refused, stage, http::summarize(&message))
            .with_gateway(Parsian::NAME)
            .with_provider_code(status)
    }
}

/// The order id a payment starts with: the CRC-32 of the invoice's own id, as the PHP driver
/// computes `crc32($invoice->getTransactionId())`.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Settings;
    use crate::drivers::testing::with_env;
    use crate::money::{Currency, Money};
    use laravel::http::client;

    const SETTINGS: &[(&str, &str)] = &[
        ("MULTIPAY_PARSIAN_MERCHANT_ID", "<merchant> & co"),
        ("MULTIPAY_PARSIAN_CALLBACK_URL", "http://shop.test/callback"),
    ];

    const FAULT: &str = "<?xml version=\"1.0\"?><soapenv:Envelope xmlns:soapenv=\"http://schemas.xmlsoap.org/soap/envelope/\">\
        <soapenv:Body><soapenv:Fault><faultcode>soap:Server</faultcode><faultstring>merchant not found</faultstring></soapenv:Fault></soapenv:Body></soapenv:Envelope>";

    /// The gateway's answer to one operation, with this result inside.
    fn answer(operation: &str, result: &str, fields: &[(&str, &str)]) -> String {
        let fields: String = fields
            .iter()
            .map(|(name, value)| format!("<{name}>{value}</{name}>"))
            .collect();
        let namespace = match operation {
            "SalePaymentRequest" => SALE_NAMESPACE,
            "ConfirmPayment" => CONFIRM_NAMESPACE,
            "ReversalRequest" => REVERSAL_NAMESPACE,
            _ => "",
        };

        format!(
            "<?xml version=\"1.0\"?><soap:Envelope xmlns:soap=\"http://schemas.xmlsoap.org/soap/envelope/\">\
             <soap:Body><{operation}Response xmlns=\"{namespace}\"><{result}>{fields}</{result}>\
             </{operation}Response></soap:Body></soap:Envelope>"
        )
    }

    fn body(request: &client::Request) -> String {
        String::from_utf8_lossy(request.body()).into_owned()
    }

    fn sold(token: &str) -> String {
        answer(
            "SalePaymentRequest",
            "SalePaymentRequestResult",
            &[("Status", "0"), ("Token", token)],
        )
    }

    fn confirmed(status: &str, rrn: &str, amount: &str) -> String {
        answer(
            "ConfirmPayment",
            "ConfirmPaymentResult",
            &[
                ("Status", status),
                ("Token", "T1"),
                ("RRN", rrn),
                ("Amount", amount),
                ("CardNumberMasked", "502229******1569"),
                ("Message", ""),
            ],
        )
    }

    fn driver() -> Parsian {
        Parsian::new(
            laravel::config().section::<ParsianConfig>().clone(),
            &laravel::config().section::<Settings>().clone(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(1_250, Currency::Irt))
            .detail("description", "a <book> & a pen")
    }

    fn confirm(amount: i64) -> VerifyRequest {
        VerifyRequest::new(
            "T1",
            Callback::from_pairs([("Token", "T1"), ("status", "0")]),
        )
        .with_invoice(Invoice::new().amount(Money::from_minor(amount, Currency::Irr)))
    }

    #[tokio::test]
    async fn a_purchase_redirects_the_buyer_with_its_token() {
        with_env(SETTINGS.to_vec(), || async {
            let http =
                client::fake().with("pec.shaparak.ir/*", client::response().body(sold("T1")));
            let invoice = invoice()
                .transaction_id("77")
                .detail("cellphone", "09121234567");
            let purchase = driver().purchase(&invoice).await.unwrap();
            let requests = http.sent();
            let body = body(&requests[0]);

            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].url(), SALE_URL);
            assert_eq!(
                requests[0].header("SOAPAction"),
                Some("https://pec.Shaparak.ir/NewIPGServices/Sale/SaleService/SalePaymentRequest")
            );
            assert!(
                body.contains(
                    "<tem:SalePaymentRequest xmlns:tem=\"https://pec.Shaparak.ir/NewIPGServices/Sale/SaleService\"><tem:requestData>"
                ),
                "{body}"
            );
            assert!(
                body.contains("<tem:LoginAccount>&lt;merchant&gt; &amp; co</tem:LoginAccount>")
            );
            assert!(
                body.contains("<tem:Amount>12500</tem:Amount>"),
                "tomans become rials: {body}"
            );
            assert!(
                body.contains("<tem:OrderId>1768101828</tem:OrderId>"),
                "the crc32 of the invoice id: {body}"
            );
            assert!(body.contains("<tem:CallBackUrl>http://shop.test/callback</tem:CallBackUrl>"));
            assert!(
                body.contains(
                    "<tem:AdditionalData>a &lt;book&gt; &amp; a pen</tem:AdditionalData>\
                     <tem:Originator>09121234567</tem:Originator>"
                ),
                "the WSDL's element order: {body}"
            );

            assert_eq!(purchase.transaction_id, "T1");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect("https://pec.shaparak.ir/NewIPG/?Token=T1".to_owned())
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_refused_purchase_names_the_status() {
        with_env(SETTINGS.to_vec(), || async {
            let _http = client::fake().with(
                "pec.shaparak.ir/*",
                client::response().body(answer(
                    "SalePaymentRequest",
                    "SalePaymentRequestResult",
                    &[
                        ("Status", "-101"),
                        ("Message", "merchant not authenticated"),
                    ],
                )),
            );
            let error = driver().purchase(&invoice()).await.unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Refused);
            assert_eq!(error.provider_code(), Some("-101"));
            assert!(error.message().contains("merchant not authenticated"));
            assert_eq!(error.stage(), Stage::Purchase);
            assert_eq!(error.gateway(), Some("parsian"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_confirmation_reads_what_the_gateway_answered() {
        with_env(SETTINGS.to_vec(), || async {
            let http = client::fake().with(
                "pec.shaparak.ir/*",
                client::response().body(confirmed("0", "1234567", "12500")),
            );
            let receipt = driver().verify(&confirm(12500)).await.unwrap();
            let requests = http.sent();

            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].url(), CONFIRM_URL);
            assert_eq!(
                requests[0].header("SOAPAction"),
                Some("https://pec.Shaparak.ir/NewIPGServices/Confirm/ConfirmService/ConfirmPayment")
            );
            assert!(body(&requests[0]).contains(
                "<tem:ConfirmPayment xmlns:tem=\"https://pec.Shaparak.ir/NewIPGServices/Confirm/ConfirmService\">"
            ));
            assert!(body(&requests[0]).contains("<tem:Token>T1</tem:Token>"));
            assert!(
                !body(&requests[0]).contains("<merchant>"),
                "the login account is escaped"
            );

            assert_eq!(receipt.transaction_id, "T1");
            assert_eq!(receipt.reference_id.as_deref(), Some("1234567"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(12_500, Currency::Irr))
            );
            assert_eq!(receipt.card_pan_masked.as_deref(), Some("502229******1569"));
            assert_eq!(receipt.paid_at, None);
            assert!(receipt.get_detail("Message").is_none());
        })
        .await;
    }

    #[tokio::test]
    async fn a_cancelled_or_repeated_confirmation_and_an_unpaid_one_are_told_apart() {
        with_env(SETTINGS.to_vec(), || async {
            let driver = driver();

            for (status, rrn, kind) in [
                ("-1531", "0", ErrorKind::UserCancelled),
                ("-1533", "1234567", ErrorKind::AlreadyVerified),
                ("-1540", "1234567", ErrorKind::Refused),
                ("0", "0", ErrorKind::Refused),
            ] {
                let _http = client::fake().with(
                    "pec.shaparak.ir/*",
                    client::response().body(confirmed(status, rrn, "12500")),
                );
                let error = driver.verify(&confirm(12500)).await.unwrap_err();

                assert_eq!(error.kind(), kind, "{status}");
                assert_eq!(error.provider_code(), Some(status));
                assert_eq!(error.stage(), Stage::Verify);
                assert_eq!(error.transaction_id(), Some("T1"));
            }

            let _http = client::fake().with("pec.shaparak.ir/*", client::response());
            let cancelled = driver
                .verify(&VerifyRequest::new(
                    "",
                    Callback::from_pairs([("status", "-138")]),
                ))
                .await
                .unwrap_err();

            assert!(
                cancelled.is_user_cancelled(),
                "a callback without a token is a payment given up"
            );
            assert_eq!(cancelled.transaction_id(), Some(""));
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_is_bound_to_the_payment_it_confirms() {
        with_env(SETTINGS.to_vec(), || async {
            let driver = driver();
            let http = client::fake().with("pec.shaparak.ir/*", client::response());
            let other = VerifyRequest::new(
                "T1",
                Callback::from_pairs([("Token", "T2"), ("status", "0")]),
            );
            let error = driver.verify(&other).await.unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);
            assert_eq!(error.transaction_id(), Some("T1"));
            assert!(http.sent().is_empty());
            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("Token", " T1 ")]))
                    .unwrap(),
                "T1"
            );
            let missing = driver
                .extract_transaction_id(&Callback::from_pairs([("status", "0")]))
                .unwrap_err();
            assert_eq!(missing.kind(), ErrorKind::Validation);
            assert_eq!(missing.stage(), Stage::Callback);
            assert_eq!(missing.gateway(), Some("parsian"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_paid_amount_other_than_the_invoiced_one_is_refused() {
        with_env(SETTINGS.to_vec(), || async {
            let _http = client::fake().with(
                "pec.shaparak.ir/*",
                client::response().body(confirmed("0", "1234567", "10000")),
            );
            let error = driver().verify(&confirm(12500)).await.unwrap_err();

            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
            assert_eq!(error.transaction_id(), Some("T1"));
            assert_eq!(error.gateway(), Some("parsian"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_answer_is_uncertain_at_verify_and_transient_at_purchase() {
        with_env(SETTINGS.to_vec(), || async {
            let driver = driver();

            async fn lost(driver: &Parsian, fake: impl Into<client::FakeHandler>) {
                let _http = client::fake().with("pec.shaparak.ir/*", fake);
                let verify = driver.verify(&confirm(12500)).await.unwrap_err();
                let purchase = driver.purchase(&invoice()).await.unwrap_err();

                assert!(verify.is_uncertain(), "{verify}");
                assert_eq!(verify.stage(), Stage::Verify);
                assert_eq!(purchase.kind(), ErrorKind::Transient, "{purchase}");
                assert!(!purchase.is_uncertain());
            }

            lost(&driver, client::failed_connection()).await;
            lost(&driver, client::response().status(502).body("<html>")).await;
            lost(
                &driver,
                client::response().body(answer("ConfirmPayment", "ConfirmPaymentResult", &[])),
            )
            .await;
        })
        .await;
    }

    #[tokio::test]
    async fn a_fault_is_a_refusal() {
        with_env(SETTINGS.to_vec(), || async {
            let _http = client::fake().with("pec.shaparak.ir/*", client::response().body(FAULT));
            let verify = driver().verify(&confirm(12500)).await.unwrap_err();
            let purchase = driver().purchase(&invoice()).await.unwrap_err();

            assert_eq!(verify.kind(), ErrorKind::Refused);
            assert_eq!(purchase.kind(), ErrorKind::Refused);
            assert!(verify.message().contains("merchant not found"));
        })
        .await;
    }

    #[tokio::test]
    async fn every_setting_the_gateway_needs_is_named() {
        for missing in [
            "MULTIPAY_PARSIAN_MERCHANT_ID",
            "MULTIPAY_PARSIAN_CALLBACK_URL",
        ] {
            let vars: Vec<_> = SETTINGS
                .iter()
                .copied()
                .filter(|(set, _)| *set != missing)
                .collect();

            with_env(vars, || async {
                let error = Parsian::new(
                    laravel::config().section::<ParsianConfig>().clone(),
                    &laravel::config().section::<Settings>().clone(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{missing}");
                assert!(error.message().contains(missing));
                assert_eq!(error.gateway(), Some("parsian"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn a_reversal_gives_the_payment_back() {
        with_env(SETTINGS.to_vec(), || async {
            let driver = driver();
            let http = client::fake().with(
                "pec.shaparak.ir/*",
                client::response().body(answer(
                    "ReversalRequest",
                    "ReversalRequestResult",
                    &[("Status", "0")],
                )),
            );

            assert!(driver.reverse("T1").await.unwrap().reversed);
            let request = &http.sent()[0];

            assert_eq!(request.url(), REVERSAL_URL);
            assert_eq!(
                request.header("SOAPAction"),
                Some("https://pec.Shaparak.ir/NewIPGServices/Reversal/ReversalService/ReversalRequest")
            );
            assert!(body(request).contains(
                "<tem:ReversalRequest xmlns:tem=\"https://pec.Shaparak.ir/NewIPGServices/Reversal/ReversalService\">"
            ));
            assert!(body(request).contains("<tem:Token>T1</tem:Token>"));

            let _http = client::fake().with(
                "pec.shaparak.ir/*",
                client::response().body(answer(
                    "ReversalRequest",
                    "ReversalRequestResult",
                    &[("Status", "-1551"), ("Message", "reversed before")],
                )),
            );
            let error = driver.reverse("T1").await.unwrap_err();
            let empty = driver.reverse(" ").await.unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Refused);
            assert_eq!(error.provider_code(), Some("-1551"));
            assert_eq!(error.stage(), Stage::Reverse);
            assert_eq!(empty.kind(), ErrorKind::Validation);
        })
        .await;
    }

    #[tokio::test]
    async fn a_confirmation_needs_a_positive_rrn() {
        with_env(SETTINGS.to_vec(), || async {
            for rrn in ["0", "-5", ""] {
                let _http = laravel::http::client::fake().with(
                    "pec.shaparak.ir/*",
                    client::response().body(confirmed("0", rrn, "12500")),
                );
                let error = driver().verify(&confirm(12500)).await.unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Refused, "{rrn}");
                assert_eq!(error.provider_code(), Some("0"));
                assert_eq!(error.stage(), Stage::Verify);
            }
        })
        .await;
    }

    #[test]
    fn crc32_matches_phps() {
        assert_eq!(crc32("77"), 1_768_101_828);
        assert_eq!(crc32("order-1"), 3_769_860_079);
        assert_eq!(crc32("a"), 0xE8B7_BE43);
        assert_eq!(crc32(""), 0);
    }

    #[tokio::test]
    async fn the_driver_offers_what_it_implements_and_hides_its_login() {
        with_env(SETTINGS.to_vec(), || async {
            let driver = driver();

            assert_eq!(
                driver.capabilities(),
                [
                    Capability::Purchase,
                    Capability::Verify,
                    Capability::Reverse
                ]
            );
            assert!(
                !driver.supports(Capability::Settle),
                "confirming settles in the same call"
            );
            assert_eq!(driver.name(), "parsian");
            let debug = format!("{driver:?}");

            assert!(
                debug.starts_with("Parsian {") && !debug.contains("merchant"),
                "{debug}"
            );
        })
        .await;
    }
}
