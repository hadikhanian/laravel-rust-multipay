//! A driver for Saman (SEP), the gateway that still answers in SOAP.
//!
//! It does what Shetabit Multipay's `saman` driver does: `RequestToken` starts a payment, the
//! buyer's browser posts the `Token` with the `RedirectUrl` to the gateway's page, and
//! `VerifyTransaction` confirms a payment, which moves the money in the same call. A payment whose
//! amount doesn't match the invoice is given back with `reverseTransaction1`, as the PHP driver
//! rolls it back.

use std::fmt;
use std::time::Duration;

use serde_json::Value;

use crate::config::{SamanConfig, Settings};
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::soap;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// Where the gateway answers `RequestToken`; its WSDL is the same address with `?WSDL`.
pub const TOKEN_URL: &str = "https://sep.shaparak.ir/Payments/InitPayment.asmx";

/// Where the gateway answers `verifyTransaction` and `reverseTransaction1`; its WSDL is the same
/// address with `?WSDL`.
pub const VERIFY_URL: &str = "https://sep.shaparak.ir/payments/referencepayment.asmx";

/// The page the buyer pays on, which the browser posts the token to.
pub const PAY_URL: &str = "https://sep.shaparak.ir/payment.aspx";

/// The namespace the gateway's services speak in.
const NAMESPACE: &str = "urn:Foo";

/// The Saman (SEP) gateway.
pub struct Saman {
    /// The gateway's settings.
    config: SamanConfig,
    /// How long one request to the gateway may take.
    timeout: Duration,
}

impl Saman {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "saman";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`] error naming the variable
    /// when the merchant's code or password is unset, or when the callback address is unset or
    /// isn't an absolute `http://` or `https://` one.
    pub fn new(config: SamanConfig, settings: &Settings) -> Result<Self> {
        if config
            .merchant_id
            .as_deref()
            .is_none_or(|merchant| merchant.trim().is_empty())
        {
            return Err(missing("MULTIPAY_SAMAN_MERCHANT_ID", "merchant code"));
        }
        if config
            .password
            .as_ref()
            .is_none_or(|password| password.is_empty())
        {
            return Err(missing("MULTIPAY_SAMAN_PASSWORD", "merchant password"));
        }
        if let Err(error) = crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_SAMAN_CALLBACK_URL",
        ) {
            return Err(error.with_gateway(Self::NAME));
        }

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The merchant's code.
    fn merchant(&self) -> &str {
        self.config
            .merchant_id
            .as_deref()
            .unwrap_or_default()
            .trim()
    }

    /// Send an envelope to the gateway and read the number its answer carries, which is a token,
    /// a paid amount or a status.
    async fn call(
        &self,
        url: &str,
        operation: &str,
        action: &str,
        fields: &[(&str, &str)],
        stage: Stage,
        stakes: Stakes,
    ) -> Result<i64> {
        let fields: String = fields
            .iter()
            .map(|(name, value)| format!("<{name}>{}</{name}>", soap::escape(value)))
            .collect();
        // As in the WSDL's RPC/encoded samples, only the operation is in the service namespace.
        let envelope = soap::envelope(&format!(
            "<ns1:{operation} xmlns:ns1=\"{NAMESPACE}\">{fields}</ns1:{operation}>"
        ));
        let xml = support::soap_request(
            Self::NAME,
            stage,
            stakes,
            url,
            action,
            envelope,
            self.timeout,
        )
        .await?;
        let document = support::soap_answer(Self::NAME, stage, stakes, &xml)?;

        result(&document, operation).ok_or_else(|| {
            Error::new(
                unknown(stage, stakes),
                stage,
                "the gateway's answer names no result",
            )
            .with_gateway(Self::NAME)
        })
    }

    /// Give a payment back, as the PHP driver rolls back a payment whose amount didn't match.
    ///
    /// The rollback's own outcome doesn't change the refusal that caused it, so a failure here is
    /// only logged.
    async fn roll_back(&self, ref_num: &str, amount: i64) {
        if let Err(error) = self
            .call(
                VERIFY_URL,
                "reverseTransaction1",
                "reverseTransaction1",
                &[
                    ("String_1", ref_num),
                    ("String_2", self.merchant()),
                    ("Password", self.password()),
                    ("Amount", &amount.to_string()),
                ],
                Stage::Reverse,
                Stakes::MovesMoney,
            )
            .await
        {
            tracing::debug!(gateway = Self::NAME, %error, "the rollback of a mismatched payment failed");
        }
    }

    /// The merchant's password, which the settings keep hidden.
    fn password(&self) -> &str {
        self.config
            .password
            .as_ref()
            .map_or("", |secret| secret.expose())
    }
}

impl Driver for Saman {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("RefNum")
            .map(str::trim)
            .filter(|ref_num| !ref_num.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `RefNum`")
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
                "MULTIPAY_SAMAN_CALLBACK_URL",
            )?;
            let token = self
                .call(
                    TOKEN_URL,
                    "RequestToken",
                    "RequestToken",
                    // The names the gateway's service takes, which is what PHP's SOAP client sends
                    // the PHP driver's `MID`, `ResNum` and `Amount` as; the buyer's mobile has no
                    // field there.
                    &[
                        ("TermID", self.merchant()),
                        ("ResNum", &res_num(invoice)?),
                        ("TotalAmount", &amount.to_string()),
                    ],
                    Stage::Purchase,
                    Stakes::MovesNothing,
                )
                .await?;

            if token < 1 {
                return Err(refused(&token.to_string(), Stage::Purchase));
            }
            let token = token.to_string();

            Ok(PurchaseResult {
                transaction_id: token.clone(),
                action: PaymentAction::PostForm {
                    url: PAY_URL.to_owned(),
                    fields: vec![
                        ("Token".to_owned(), token),
                        ("RedirectUrl".to_owned(), callback.to_owned()),
                    ],
                    cancel_url: None,
                },
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let invalid = |reason: &str| {
                Error::validation(Stage::Callback, format!("the callback {reason}"))
                    .with_gateway(Self::NAME)
                    .with_transaction_id(&request.transaction_id)
            };
            let state = request
                .callback
                .get("State")
                .map(str::trim)
                .unwrap_or_default();

            if !state.is_empty() && !state.eq_ignore_ascii_case("OK") {
                let cancelled = ["canceled", "cancelled", "nok", "-1"]
                    .iter()
                    .any(|value| state.eq_ignore_ascii_case(value));
                let (kind, message) = if cancelled {
                    (
                        ErrorKind::UserCancelled,
                        "the buyer cancelled the payment at the gateway",
                    )
                } else {
                    (ErrorKind::Refused, "the gateway says the payment failed")
                };

                return Err(Error::new(kind, Stage::Verify, message)
                    .with_gateway(Self::NAME)
                    .with_provider_code(state)
                    .with_transaction_id(&request.transaction_id));
            }
            let Some(ref_num) = request
                .callback
                .get("RefNum")
                .map(str::trim)
                .filter(|ref_num| !ref_num.is_empty())
            else {
                return Err(invalid("names no `RefNum`"));
            };
            // The reference the callback brings back has to be the one the payment was started
            // with, when the application named the payment.
            let started = request
                .invoice
                .as_ref()
                .and_then(|invoice| invoice.transaction_id.as_deref())
                .map(str::trim)
                .unwrap_or_default();
            let returned = request
                .callback
                .get("ResNum")
                .map(str::trim)
                .unwrap_or_default();

            if !started.is_empty() && started != returned {
                return Err(invalid(if returned.is_empty() {
                    "names no `ResNum`"
                } else {
                    "names another payment than the one being confirmed"
                }));
            }

            let paid = self
                .call(
                    VERIFY_URL,
                    "verifyTransaction",
                    "verifyTransaction",
                    &[("String_1", ref_num), ("String_2", self.merchant())],
                    Stage::Verify,
                    Stakes::MovesMoney,
                )
                .await?;

            if paid < 1 {
                return Err(refused(&paid.to_string(), Stage::Verify)
                    .with_transaction_id(&request.transaction_id));
            }
            let amount = match support::paid(Self::NAME, request, Some(paid)) {
                Ok(amount) => amount,
                Err(error) => {
                    self.roll_back(ref_num, paid).await;

                    return Err(error.with_provider_code("-100"));
                }
            };
            let mut receipt = Receipt::new(&request.transaction_id);

            receipt.reference_id = Some(ref_num.to_owned());
            receipt.amount = amount;
            receipt.card_pan_masked = request
                .callback
                .get("SecurePan")
                .filter(|pan| !pan.is_empty())
                .map(str::to_owned);
            for (name, detail) in [("TraceNo", "traceNo"), ("RRN", "referenceNo")] {
                if let Some(value) = request.callback.get(name).filter(|value| !value.is_empty()) {
                    receipt
                        .details
                        .insert(detail.to_owned(), Value::from(value));
                }
            }

            Ok(receipt)
        })
    }
}

impl fmt::Debug for Saman {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Saman")
            .field("callback_url", &self.config.callback_url)
            .finish_non_exhaustive()
    }
}

/// The number an operation's answer carries, read by the names the gateway writes the result
/// under.
fn result(document: &roxmltree::Document<'_>, operation: &str) -> Option<i64> {
    let names = [
        format!("{operation}Result"),
        "return".to_owned(),
        "result".to_owned(),
    ];

    names
        .iter()
        .find_map(|name| soap::text(document, &[name]).and_then(number))
}

/// The integer a result carries, whether the gateway wrote an integer or a whole double.
fn number(text: &str) -> Option<i64> {
    let text = text.trim();
    if let Ok(number) = text.parse() {
        return Some(number);
    }
    let (whole, fraction) = text.split_once('.')?;
    fraction
        .bytes()
        .all(|byte| byte == b'0')
        .then(|| whole.parse::<i64>().ok())
        .flatten()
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
    .with_gateway(Saman::NAME)
}

/// A refusal that names the gateway's own status.
fn refused(code: &str, stage: Stage) -> Error {
    let kind = match code {
        "-4" | "-18" => ErrorKind::AuthFailed,
        _ => ErrorKind::Refused,
    };
    let message = match kind {
        ErrorKind::AuthFailed => {
            format!("the gateway didn't accept the merchant's credentials with status `{code}`")
        }
        _ => format!("the gateway refused the operation with status `{code}`"),
    };

    Error::new(kind, stage, message)
        .with_gateway(Saman::NAME)
        .with_provider_code(code)
}

/// The number the gateway knows a payment by: the invoice's own id when it has one, and a drawn
/// one otherwise, as the PHP driver derives one from the invoice.
fn res_num(invoice: &Invoice) -> Result<String> {
    if let Some(id) = invoice
        .transaction_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        return Ok(id.to_owned());
    }
    getrandom::u64()
        .map(|draw| (1_000_000_000 + draw % 9_000_000_000).to_string())
        .map_err(|_| {
            Error::new(
                ErrorKind::Transient,
                Stage::Purchase,
                "the system's random numbers weren't available",
            )
            .with_gateway(Saman::NAME)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Settings;
    use crate::drivers::testing::with_env;
    use crate::money::{Currency, Money};
    use laravel::http::client;

    const SETTINGS: &[(&str, &str)] = &[
        ("MULTIPAY_SAMAN_MERCHANT_ID", "123456"),
        ("MULTIPAY_SAMAN_PASSWORD", "pass\"'word & <co>"),
        ("MULTIPAY_SAMAN_CALLBACK_URL", "http://shop.test/callback"),
    ];

    const FAULT: &str = "<?xml version=\"1.0\"?><soapenv:Envelope xmlns:soapenv=\"http://schemas.xmlsoap.org/soap/envelope/\">\
        <soapenv:Body><soapenv:Fault><faultcode>soap:Server</faultcode><faultstring>merchant not found</faultstring></soapenv:Fault></soapenv:Body></soapenv:Envelope>";

    /// The gateway's answer to one operation, as its WSDL shapes it: the number is the `result`
    /// part, a double.
    fn answer(operation: &str, result: &str) -> String {
        format!(
            "<?xml version=\"1.0\"?><soap:Envelope xmlns:soap=\"http://schemas.xmlsoap.org/soap/envelope/\">\
             <soap:Body><{operation}Response xmlns=\"urn:Foo\">\
             <result xsi:type=\"xsd:double\" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" \
             xmlns:xsd=\"http://www.w3.org/2001/XMLSchema\">{result}</result>\
             </{operation}Response></soap:Body></soap:Envelope>"
        )
    }

    fn body(request: &client::Request) -> String {
        String::from_utf8_lossy(request.body()).into_owned()
    }

    fn driver() -> Saman {
        Saman::new(
            laravel::config().section::<SamanConfig>().clone(),
            &laravel::config().section::<Settings>().clone(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new().amount(Money::from_minor(1_250, Currency::Irt))
    }

    fn callback() -> Callback {
        Callback::from_pairs([
            ("ResNum", "77"),
            ("RefNum", " REF1 "),
            ("TraceNo", "98765"),
            ("RRN", "1234567"),
            ("SecurePan", "502229******1569"),
            ("State", "OK"),
        ])
    }

    fn confirm() -> VerifyRequest {
        VerifyRequest::new("123456789", callback()).with_invoice(invoice().transaction_id("77"))
    }

    #[tokio::test]
    async fn a_purchase_posts_the_token_to_the_payment_page() {
        with_env(SETTINGS.to_vec(), || async {
            let http = client::fake().with(
                "sep.shaparak.ir/*",
                client::response().body(answer("RequestToken", "839218392")),
            );
            let purchase = driver()
                .purchase(&invoice().transaction_id("77"))
                .await
                .unwrap();

            let requests = http.sent();
            let body = body(&requests[0]);

            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].url(), TOKEN_URL);
            assert_eq!(requests[0].header("SOAPAction"), Some("RequestToken"));
            assert_eq!(
                requests[0].header("Content-Type"),
                Some("text/xml; charset=utf-8")
            );
            assert_eq!(
                body,
                soap::envelope(
                    "<ns1:RequestToken xmlns:ns1=\"urn:Foo\"><TermID>123456</TermID>\
                     <ResNum>77</ResNum><TotalAmount>12500</TotalAmount></ns1:RequestToken>"
                ),
                "{body}"
            );

            assert_eq!(purchase.transaction_id, "839218392");
            let PaymentAction::PostForm {
                url,
                fields,
                cancel_url,
            } = purchase.action
            else {
                panic!("Saman takes the token as a posted form")
            };
            assert_eq!(url, PAY_URL);
            assert_eq!(
                fields,
                [
                    ("Token".to_owned(), "839218392".to_owned()),
                    (
                        "RedirectUrl".to_owned(),
                        "http://shop.test/callback".to_owned()
                    ),
                ]
            );
            assert_eq!(cancel_url, None);
        })
        .await;
    }

    #[tokio::test]
    async fn a_purchase_escapes_the_merchant_code_and_names_a_refusal() {
        with_env(
            SETTINGS
                .iter()
                .copied()
                .map(|(name, value)| {
                    (
                        name,
                        if name.ends_with("MERCHANT_ID") {
                            "<m>&1"
                        } else {
                            value
                        },
                    )
                })
                .collect(),
            || async {
                let http = client::fake().with(
                    "sep.shaparak.ir/*",
                    client::response().body(answer("RequestToken", "-51")),
                );
                let error = driver().purchase(&invoice()).await.unwrap_err();
                let body = body(&http.sent()[0]);

                assert!(body.contains("<TermID>&lt;m&gt;&amp;1</TermID>"), "{body}");
                assert!(!body.contains("<m>"), "{body}");
                assert!(!body.contains("<co>"), "{body}");
                assert_eq!(error.kind(), ErrorKind::Refused);
                assert_eq!(error.provider_code(), Some("-51"));
                assert_eq!(error.stage(), Stage::Purchase);
                assert_eq!(error.gateway(), Some("saman"));
            },
        )
        .await;

        with_env(SETTINGS.to_vec(), || async {
            let _http = client::fake().with(
                "sep.shaparak.ir/*",
                client::response().body(answer("RequestToken", "0")),
            );

            assert_eq!(
                driver().purchase(&invoice()).await.unwrap_err().kind(),
                ErrorKind::Refused,
                "a token of zero pays nothing"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_confirmation_reads_what_the_gateway_answered() {
        with_env(SETTINGS.to_vec(), || async {
            let http = client::fake().with(
                "sep.shaparak.ir/*",
                client::response().body(answer("VerifyTransaction", "12500.0")),
            );
            let receipt = driver().verify(&confirm()).await.unwrap();
            let requests = http.sent();

            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].url(), VERIFY_URL);
            assert_eq!(requests[0].header("SOAPAction"), Some("verifyTransaction"));
            assert_eq!(
                body(&requests[0]),
                soap::envelope(
                    "<ns1:verifyTransaction xmlns:ns1=\"urn:Foo\"><String_1>REF1</String_1>\
                     <String_2>123456</String_2></ns1:verifyTransaction>"
                )
            );

            assert_eq!(receipt.transaction_id, "123456789");
            assert_eq!(receipt.reference_id.as_deref(), Some("REF1"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(12_500, Currency::Irr))
            );
            assert_eq!(receipt.card_pan_masked.as_deref(), Some("502229******1569"));
            assert_eq!(receipt.paid_at, None);
            assert_eq!(receipt.get_detail("traceNo"), Some(&Value::from("98765")));
            assert_eq!(
                receipt.get_detail("referenceNo"),
                Some(&Value::from("1234567"))
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_refused_confirmation_names_the_status() {
        with_env(SETTINGS.to_vec(), || async {
            let driver = driver();

            for (status, kind) in [
                ("-3", ErrorKind::Refused),
                ("-4", ErrorKind::AuthFailed),
                ("-18", ErrorKind::AuthFailed),
            ] {
                let _http = client::fake().with(
                    "sep.shaparak.ir/*",
                    client::response().body(answer("VerifyTransaction", status)),
                );
                let error = driver.verify(&confirm()).await.unwrap_err();

                assert_eq!(error.kind(), kind, "{status}: {error}");
                assert_eq!(error.provider_code(), Some(status));
                assert_eq!(error.stage(), Stage::Verify);
                assert_eq!(error.transaction_id(), Some("123456789"));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn bad_credentials_are_an_auth_failure_at_purchase_too() {
        with_env(SETTINGS.to_vec(), || async {
            for status in ["-4", "-18"] {
                let _http = client::fake().with(
                    "sep.shaparak.ir/*",
                    client::response().body(answer("RequestToken", status)),
                );
                let error = driver().purchase(&invoice()).await.unwrap_err();

                assert_eq!(error.kind(), ErrorKind::AuthFailed, "{status}: {error}");
                assert_eq!(error.provider_code(), Some(status));
                assert_eq!(error.stage(), Stage::Purchase);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_payment_of_another_amount_is_given_back() {
        with_env(SETTINGS.to_vec(), || async {
            let http = client::fake().with(
                "sep.shaparak.ir/*",
                client::sequence()
                    .push(answer("VerifyTransaction", "10000"))
                    .push(answer("reverseTransaction1", "10000")),
            );
            let error = driver().verify(&confirm()).await.unwrap_err();
            let requests = http.sent();

            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
            assert_eq!(error.provider_code(), Some("-100"));
            assert_eq!(error.transaction_id(), Some("123456789"));
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[1].header("SOAPAction"), Some("reverseTransaction1"));
            let rollback = body(&requests[1]);

            assert!(
                rollback.contains(
                    "<ns1:reverseTransaction1 xmlns:ns1=\"urn:Foo\"><String_1>REF1</String_1>\
                     <String_2>123456</String_2><Password>pass&quot;&apos;word &amp; &lt;co&gt;</Password>\
                     <Amount>10000</Amount></ns1:reverseTransaction1>"
                ),
                "{rollback}"
            );
            assert!(!rollback.contains("<co>"), "{rollback}");
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_is_bound_to_the_payment_it_confirms() {
        with_env(SETTINGS.to_vec(), || async {
            let driver = driver();
            let http = client::fake().with("sep.shaparak.ir/*", client::response());
            let other = VerifyRequest::new(
                "T1",
                Callback::from_pairs([("RefNum", "REF1"), ("ResNum", "78")]),
            )
            .with_invoice(invoice().transaction_id("77"));
            let no_reference = VerifyRequest::new("T1", Callback::from_pairs([("ResNum", "77")]));
            let no_order = VerifyRequest::new("T1", Callback::from_pairs([("RefNum", "REF1")]))
                .with_invoice(invoice().transaction_id("77"));

            assert_eq!(
                driver.verify(&other).await.unwrap_err().kind(),
                ErrorKind::Validation
            );
            assert_eq!(
                driver.verify(&no_reference).await.unwrap_err().stage(),
                Stage::Callback
            );
            assert_eq!(
                driver.verify(&no_order).await.unwrap_err().kind(),
                ErrorKind::Validation,
                "a callback without the payment's `ResNum` is refused"
            );
            assert!(
                http.sent().is_empty(),
                "a mismatched callback never reaches the gateway"
            );

            assert_eq!(driver.extract_transaction_id(&callback()).unwrap(), "REF1");
            let missing = driver
                .extract_transaction_id(&Callback::from_pairs([("ResNum", "77")]))
                .unwrap_err();

            assert_eq!(missing.kind(), ErrorKind::Validation);
            assert_eq!(missing.stage(), Stage::Callback);
            assert_eq!(missing.gateway(), Some("saman"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_answer_is_uncertain_at_verify_and_transient_at_purchase() {
        with_env(SETTINGS.to_vec(), || async {
            let driver = driver();

            async fn lost(driver: &Saman, fake: impl Into<client::FakeHandler>) {
                let _http = client::fake().with("sep.shaparak.ir/*", fake);
                let verify = driver.verify(&confirm()).await.unwrap_err();
                let purchase = driver.purchase(&invoice()).await.unwrap_err();

                assert!(verify.is_uncertain(), "{verify}");
                assert_eq!(verify.stage(), Stage::Verify);
                assert_eq!(verify.gateway(), Some("saman"));
                assert_eq!(purchase.kind(), ErrorKind::Transient, "{purchase}");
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
                client::response().body(answer("VerifyTransaction", "")),
            )
            .await;
        })
        .await;
    }

    #[tokio::test]
    async fn a_fault_is_a_refusal() {
        with_env(SETTINGS.to_vec(), || async {
            let _http = client::fake().with("sep.shaparak.ir/*", client::response().body(FAULT));
            let verify = driver().verify(&confirm()).await.unwrap_err();
            let purchase = driver().purchase(&invoice()).await.unwrap_err();

            assert_eq!(verify.kind(), ErrorKind::Refused);
            assert_eq!(purchase.kind(), ErrorKind::Refused);
            assert_eq!(
                verify.message(),
                "the gateway answered with a fault, `soap:Server`: merchant not found"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn every_setting_the_gateway_needs_is_named() {
        for missing in [
            "MULTIPAY_SAMAN_MERCHANT_ID",
            "MULTIPAY_SAMAN_PASSWORD",
            "MULTIPAY_SAMAN_CALLBACK_URL",
        ] {
            let vars: Vec<_> = SETTINGS
                .iter()
                .copied()
                .filter(|(set, _)| *set != missing)
                .collect();

            with_env(vars, || async {
                let error = Saman::new(
                    laravel::config().section::<SamanConfig>().clone(),
                    &laravel::config().section::<Settings>().clone(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{missing}");
                assert!(error.message().contains(missing), "{}", error.message());
                assert_eq!(error.gateway(), Some("saman"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn a_non_ok_callback_names_a_cancellation_or_a_failure() {
        with_env(SETTINGS.to_vec(), || async {
            let driver = driver();
            let http = client::fake().with("sep.shaparak.ir/*", client::response());

            for (state, kind) in [
                ("Canceled", ErrorKind::UserCancelled),
                ("NOK", ErrorKind::UserCancelled),
                ("Failed", ErrorKind::Refused),
            ] {
                let request = VerifyRequest::new(
                    "T1",
                    Callback::from_pairs([("State", state), ("ResNum", "77")]),
                );
                let error = driver.verify(&request).await.unwrap_err();

                assert_eq!(error.kind(), kind, "{state}: {error}");
                assert_eq!(error.provider_code(), Some(state));
                assert_eq!(error.stage(), Stage::Verify);
            }
            assert!(
                http.sent().is_empty(),
                "a failed callback never reaches the gateway"
            );
        })
        .await;
    }

    #[test]
    fn a_whole_double_is_read_as_a_number() {
        assert_eq!(number("12500"), Some(12_500));
        assert_eq!(number("12500.0"), Some(12_500));
        assert_eq!(number("-4.0"), Some(-4));
        assert_eq!(number("12500.5"), None);
        assert_eq!(number(""), None);
    }

    #[tokio::test]
    async fn the_driver_offers_what_it_implements_and_hides_its_secrets() {
        with_env(SETTINGS.to_vec(), || async {
            let driver = driver();
            let debug = format!("{driver:?}");

            assert_eq!(
                driver.capabilities(),
                [Capability::Purchase, Capability::Verify]
            );
            assert!(
                !driver.supports(Capability::Reverse),
                "the rollback is part of confirming"
            );
            assert_eq!(driver.name(), "saman");
            assert!(
                debug.starts_with("Saman {")
                    && !debug.contains("123456")
                    && !debug.contains("pass"),
                "{debug}"
            );
        })
        .await;
    }
}
