//! A driver for Sizpay, the gateway that answers in SOAP with JSON inside.
//!
//! It does what Shetabit Multipay's `sizpay` driver does: `GetToken2` starts a payment, the buyer's
//! browser posts the `Token` to the gateway's route page, and `Confirm2` confirms a payment, which
//! moves the money in the same call. Both answers are JSON strings inside the SOAP result.

use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::config::{Settings, SizpayConfig};
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::soap;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// Where the gateway answers `GetToken2` and `Confirm2`; its WSDL is the same address with
/// `?WSDL`.
pub const API_URL: &str = "https://rt.sizpay.ir/KimiaIPGRouteService.asmx";

/// The page the buyer pays on, which the browser posts the token to.
pub const PAY_URL: &str = "https://rt.sizpay.ir/Route/Payment";

/// The namespace the gateway's service speaks in.
const NAMESPACE: &str = "https://rt.sizpay.com/";

/// The Sizpay gateway.
pub struct Sizpay {
    /// The gateway's settings.
    config: SizpayConfig,
    /// How long one request to the gateway may take.
    timeout: Duration,
}

impl Sizpay {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "sizpay";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`] error naming the variable
    /// when the merchant's code, the terminal, its username or its password is unset, or when the
    /// callback address is unset or isn't an absolute `http://` or `https://` one.
    pub fn new(config: SizpayConfig, settings: &Settings) -> Result<Self> {
        for (field, variable, what) in [
            (
                &config.merchant_id,
                "MULTIPAY_SIZPAY_MERCHANT_ID",
                "merchant code",
            ),
            (
                &config.terminal_id,
                "MULTIPAY_SIZPAY_TERMINAL_ID",
                "terminal",
            ),
            (&config.username, "MULTIPAY_SIZPAY_USERNAME", "username"),
        ] {
            if field.as_deref().is_none_or(|value| value.trim().is_empty()) {
                return Err(missing(variable, what));
            }
        }
        if config
            .password
            .as_ref()
            .is_none_or(|password| password.is_empty())
        {
            return Err(missing("MULTIPAY_SIZPAY_PASSWORD", "password"));
        }
        if let Err(error) = crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_SIZPAY_CALLBACK_URL",
        ) {
            return Err(error.with_gateway(Self::NAME));
        }

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// Send an envelope to the gateway and read the JSON its result carries.
    async fn call(
        &self,
        operation: &str,
        fields: &[(&str, &str)],
        stage: Stage,
        stakes: Stakes,
    ) -> Result<Value> {
        let fields: String = fields
            .iter()
            .map(|(name, value)| format!("<ns1:{name}>{}</ns1:{name}>", soap::escape(value)))
            .collect();
        let envelope = soap::envelope(&format!(
            "<ns1:{operation} xmlns:ns1=\"{NAMESPACE}\">{fields}</ns1:{operation}>"
        ));
        let xml = support::soap_request(
            Self::NAME,
            stage,
            stakes,
            API_URL,
            &format!("{NAMESPACE}{operation}"),
            envelope,
            self.timeout,
        )
        .await?;
        let document = support::soap_answer(Self::NAME, stage, stakes, &xml)?;

        soap::text(&document, &[&format!("{operation}Result")])
            .filter(|text| !text.trim().is_empty())
            .and_then(|text| serde_json::from_str(text).ok())
            .ok_or_else(|| {
                Error::new(
                    unknown(stage, stakes),
                    stage,
                    "the gateway's answer names no result",
                )
                .with_gateway(Self::NAME)
            })
    }

    /// A setting the settings keep as text, untrimmed and escaped later.
    fn text(value: &Option<String>) -> &str {
        value.as_deref().unwrap_or_default()
    }

    /// A setting the settings keep hidden.
    fn secret(value: &Option<crate::secret::Secret>) -> &str {
        value.as_ref().map_or("", |secret| secret.expose())
    }
}

impl Driver for Sizpay {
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
                "MULTIPAY_SIZPAY_CALLBACK_URL",
            )?;
            let now = now().to_string();
            let answer = self
                .call(
                    "GetToken2",
                    // In the order the gateway's schema lists the fields, which its parser reads them in.
                    &[
                        ("MerchantID", Self::text(&self.config.merchant_id)),
                        ("TerminalID", Self::text(&self.config.terminal_id)),
                        ("Amount", &amount.to_string()),
                        ("DocDate", ""),
                        ("OrderID", &now),
                        ("ReturnURL", callback),
                        ("ExtraInf", &now),
                        ("InvoiceNo", &now),
                        ("AppExtraInf", ""),
                        ("SignData", Self::secret(&self.config.sign_data)),
                        ("UserName", Self::text(&self.config.username)),
                        ("Password", Self::secret(&self.config.password)),
                    ],
                    Stage::Purchase,
                    Stakes::MovesNothing,
                )
                .await?;
            accepted(&answer, Stage::Purchase, Stakes::MovesNothing)?;
            let token = accepted_id(&answer, "Token", Stage::Purchase, Stakes::MovesNothing)?;

            Ok(PurchaseResult {
                transaction_id: token.clone(),
                action: PaymentAction::PostForm {
                    url: PAY_URL.to_owned(),
                    fields: [
                        (
                            "MerchantID".to_owned(),
                            self.config.merchant_id.clone().unwrap_or_default(),
                        ),
                        (
                            "TerminalID".to_owned(),
                            self.config.terminal_id.clone().unwrap_or_default(),
                        ),
                        ("Token".to_owned(), token),
                        (
                            "SignData".to_owned(),
                            self.config
                                .sign_data
                                .as_ref()
                                .map_or_else(String::new, |secret| secret.expose().to_owned()),
                        ),
                    ]
                    .into_iter()
                    .collect(),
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
            // The gateway's own code ends the call early when it says the buyer gave up.
            let code = request
                .callback
                .get("ResCod")
                .map(str::trim)
                .unwrap_or_default();

            if !accepted_code(code) {
                return Err(Error::new(
                    ErrorKind::UserCancelled,
                    Stage::Verify,
                    "the buyer gave up at the gateway",
                )
                .with_gateway(Self::NAME)
                .with_provider_code(code)
                .with_transaction_id(&request.transaction_id));
            }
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
                return Err(invalid("names no `Token`"));
            }
            if !callback_token.is_empty() && callback_token != token {
                return Err(invalid(
                    "names another payment than the one being confirmed",
                ));
            }

            let answer = self
                .call(
                    "Confirm2",
                    &[
                        ("MerchantID", Self::text(&self.config.merchant_id)),
                        ("TerminalID", Self::text(&self.config.terminal_id)),
                        ("Token", token),
                        ("SignData", Self::secret(&self.config.sign_data)),
                        ("UserName", Self::text(&self.config.username)),
                        ("Password", Self::secret(&self.config.password)),
                    ],
                    Stage::Verify,
                    Stakes::MovesMoney,
                )
                .await
                .and_then(|answer| {
                    accepted(&answer, Stage::Verify, Stakes::MovesMoney).map(|()| answer)
                })
                .map_err(|error| error.with_transaction_id(&request.transaction_id))?;
            let reference = accepted_id(&answer, "RefNo", Stage::Verify, Stakes::MovesMoney)
                .map_err(|error| error.with_transaction_id(&request.transaction_id))?;

            let mut receipt = Receipt::new(token);

            receipt.reference_id = Some(reference);
            receipt.amount = match support::field(&answer, &["Amount"]) {
                Some(_) => {
                    let paid = support::integer_of(&answer, &["Amount"]).ok_or_else(|| {
                        Error::new(
                            ErrorKind::Uncertain,
                            Stage::Verify,
                            "the gateway's answer names an amount that isn't a whole number of rials",
                        )
                        .with_gateway(Self::NAME)
                        .with_transaction_id(&request.transaction_id)
                    })?;

                    support::paid(Self::NAME, request, Some(paid))?
                }
                None => request.expected_amount()?,
            };
            receipt.card_pan_masked = support::text_of(&answer, &["CardNo"])
                .map(|card| masked_pan(card.trim()))
                .filter(|card| !card.is_empty());
            receipt.paid_at = support::text_of(&answer, &["TransDate"])
                .map(|date| date.trim().to_owned())
                .filter(|date| !date.is_empty());
            for (detail, name) in [
                ("traceNo", "TraceNo"),
                ("transNo", "TransNo"),
                ("transDate", "TransDate"),
                ("orderId", "OrderID"),
            ] {
                if let Some(value) = support::text_of(&answer, &[name])
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty())
                {
                    receipt
                        .details
                        .insert(detail.to_owned(), Value::from(value));
                }
            }

            Ok(receipt)
        })
    }
}

impl fmt::Debug for Sizpay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sizpay")
            .field("callback_url", &self.config.callback_url)
            .field("terminal_id", &self.config.terminal_id)
            .finish_non_exhaustive()
    }
}

/// Whether the gateway's code says an operation went through.
fn accepted_code(code: &str) -> bool {
    matches!(code, "0" | "00")
}

/// Whether the answer's `ResCod` says the operation went through, or else its refusal.
fn accepted(answer: &Value, stage: Stage, stakes: Stakes) -> Result<()> {
    let code = support::text_of(answer, &["ResCod"]).map(|code| code.trim().to_owned());

    match code.as_deref() {
        Some(code) if !accepted_code(code) => Err(Error::new(
            ErrorKind::Refused,
            stage,
            match support::text_of(answer, &["Message"]).map(|message| message.trim().to_owned()) {
                Some(message) if !message.is_empty() => {
                    format!("the gateway refused the operation: {message}")
                }
                _ => "the gateway refused the operation".to_owned(),
            },
        )
        .with_gateway(Sizpay::NAME)
        .with_provider_code(code)),
        Some(_) => Ok(()),
        None => Err(Error::new(
            unknown(stage, stakes),
            stage,
            "the gateway's answer names no `ResCod`",
        )
        .with_gateway(Sizpay::NAME)),
    }
}

/// The `Token` or `RefNo` of an answer that was accepted, which leaves the outcome where
/// [`unknown`] puts it when the answer names none.
fn accepted_id(answer: &Value, name: &str, stage: Stage, stakes: Stakes) -> Result<String> {
    support::text_of(answer, &[name])
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty())
        .ok_or_else(|| {
            Error::new(
                unknown(stage, stakes),
                stage,
                format!("the gateway accepted the payment but named no `{name}`"),
            )
            .with_gateway(Sizpay::NAME)
        })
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
    .with_gateway(Sizpay::NAME)
}

/// The epoch second a payment is asked with, which the gateway takes as the order's number.
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// A card number with its middle digits hidden, when the gateway sends it whole.
fn masked_pan(card: &str) -> String {
    let digits: String = card.chars().filter(char::is_ascii_digit).collect();

    if digits.len() == 16 {
        format!("{}******{}", &digits[..6], &digits[12..])
    } else {
        card.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Settings;
    use crate::drivers::testing::with_env;
    use crate::money::{Currency, Money};
    use laravel::http::client;

    const SETTINGS: &[(&str, &str)] = &[
        ("MULTIPAY_SIZPAY_MERCHANT_ID", "M-123"),
        ("MULTIPAY_SIZPAY_TERMINAL_ID", "T<45>"),
        ("MULTIPAY_SIZPAY_USERNAME", "user & <co>"),
        ("MULTIPAY_SIZPAY_PASSWORD", "pass\"'word"),
        ("MULTIPAY_SIZPAY_SIGN_DATA", "sign<ature>"),
        ("MULTIPAY_SIZPAY_CALLBACK_URL", "http://shop.test/callback"),
    ];

    const FAULT: &str = "<?xml version=\"1.0\"?><soapenv:Envelope xmlns:soapenv=\"http://schemas.xmlsoap.org/soap/envelope/\">\
        <soapenv:Body><soapenv:Fault><faultcode>soap:Server</faultcode><faultstring>merchant not found</faultstring></soapenv:Fault></soapenv:Body></soapenv:Envelope>";

    /// The gateway's answer to one operation, with this JSON in its result.
    fn answer(operation: &str, json: &str) -> String {
        format!(
            "<?xml version=\"1.0\"?><soap:Envelope xmlns:soap=\"http://schemas.xmlsoap.org/soap/envelope/\">\
             <soap:Body><ns1:{operation}Response xmlns:ns1=\"https://rt.sizpay.com/\">\
             <ns1:{operation}Result>{json}</ns1:{operation}Result>\
             </ns1:{operation}Response></soap:Body></soap:Envelope>"
        )
    }

    fn body(request: &client::Request) -> String {
        String::from_utf8_lossy(request.body()).into_owned()
    }

    fn driver() -> Sizpay {
        Sizpay::new(
            laravel::config().section::<SizpayConfig>().clone(),
            &laravel::config().section::<Settings>().clone(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new().amount(Money::from_minor(1_250, Currency::Irt))
    }

    fn confirm(res_code: &str, token: &str) -> VerifyRequest {
        VerifyRequest::new(
            "T1",
            Callback::from_pairs([("ResCod", res_code), ("Token", token)]),
        )
        .with_invoice(invoice())
    }

    #[tokio::test]
    async fn a_purchase_posts_the_token_to_the_payment_page() {
        with_env(SETTINGS.to_vec(), || async {
            let http = client::fake().with(
                "rt.sizpay.ir/*",
                client::response().body(answer(
                    "GetToken2",
                    r#"{"ResCod":"0","Token":"TOK1","Message":"OK"}"#,
                )),
            );
            let purchase = driver().purchase(&invoice()).await.unwrap();

            let requests = http.sent();
            let body = body(&requests[0]);

            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].url(), API_URL);
            assert_eq!(requests[0].header("SOAPAction"), Some("https://rt.sizpay.com/GetToken2"));
            // The epoch second fills OrderID, ExtraInf and InvoiceNo; the rest of the envelope is
            // exactly what the gateway's schema orders.
            let stamp = body
                .split_once("<ns1:OrderID>")
                .and_then(|(_, rest)| rest.split_once("</ns1:OrderID>"))
                .map(|(stamp, _)| stamp)
                .unwrap();

            assert!(!stamp.is_empty() && stamp.bytes().all(|byte| byte.is_ascii_digit()));
            assert_eq!(
                body.replace(stamp, "{now}"),
                soap::envelope(
                    "<ns1:GetToken2 xmlns:ns1=\"https://rt.sizpay.com/\">\
                     <ns1:MerchantID>M-123</ns1:MerchantID><ns1:TerminalID>T&lt;45&gt;</ns1:TerminalID>\
                     <ns1:Amount>12500</ns1:Amount><ns1:DocDate></ns1:DocDate><ns1:OrderID>{now}</ns1:OrderID>\
                     <ns1:ReturnURL>http://shop.test/callback</ns1:ReturnURL><ns1:ExtraInf>{now}</ns1:ExtraInf>\
                     <ns1:InvoiceNo>{now}</ns1:InvoiceNo><ns1:AppExtraInf></ns1:AppExtraInf>\
                     <ns1:SignData>sign&lt;ature&gt;</ns1:SignData><ns1:UserName>user &amp; &lt;co&gt;</ns1:UserName>\
                     <ns1:Password>pass&quot;&apos;word</ns1:Password></ns1:GetToken2>"
                ),
                "{body}"
            );
            assert!(!body.contains("<co>") && !body.contains("<ature>"), "{body}");

            assert_eq!(purchase.transaction_id, "TOK1");
            let PaymentAction::PostForm {
                url,
                fields,
                cancel_url,
            } = purchase.action
            else {
                panic!("Sizpay takes the token as a posted form")
            };
            assert_eq!(url, PAY_URL);
            assert_eq!(
                fields,
                [
                    ("MerchantID".to_owned(), "M-123".to_owned()),
                    ("TerminalID".to_owned(), "T<45>".to_owned()),
                    ("Token".to_owned(), "TOK1".to_owned()),
                    ("SignData".to_owned(), "sign<ature>".to_owned()),
                ]
            );
            assert_eq!(cancel_url, None);
        })
        .await;
    }

    #[tokio::test]
    async fn a_refused_purchase_names_the_code_and_message() {
        with_env(SETTINGS.to_vec(), || async {
            for (json, code, message) in [
                (
                    r#"{"ResCod":"-1","Message":"merchant not found"}"#,
                    Some("-1"),
                    "merchant not found",
                ),
                (
                    r#"{"ResCod":501}"#,
                    Some("501"),
                    "the gateway refused the operation",
                ),
            ] {
                let _http = client::fake().with(
                    "rt.sizpay.ir/*",
                    client::response().body(answer("GetToken2", json)),
                );
                let error = driver().purchase(&invoice()).await.unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Refused);
                assert_eq!(error.provider_code(), code, "{json}");
                assert!(error.message().contains(message), "{}", error.message());
                assert_eq!(error.gateway(), Some("sizpay"));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_confirmation_reads_the_amount_and_card_when_the_gateway_names_them() {
        with_env(SETTINGS.to_vec(), || async {
            let _http = client::fake().with(
                "rt.sizpay.ir/*",
                client::response().body(answer(
                    "Confirm2",
                    r#"{"ResCod":"0","RefNo":"1234567","Amount":12500,"CardNo":"6037991234567890","TraceNo":"99","TransDate":"1402/01/01 10:00:00","TransNo":"88"}"#,
                )),
            );
            let receipt = driver().verify(&confirm("0", "T1")).await.unwrap();

            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(12_500, Currency::Irr))
            );
            assert_eq!(
                receipt.card_pan_masked.as_deref(),
                Some("603799******7890")
            );
            assert_eq!(receipt.paid_at.as_deref(), Some("1402/01/01 10:00:00"));
            assert_eq!(receipt.get_detail("traceNo"), Some(&Value::from("99")));
            assert_eq!(receipt.get_detail("transNo"), Some(&Value::from("88")));
        })
        .await;
    }

    #[tokio::test]
    async fn a_confirmation_of_another_amount_is_a_mismatch() {
        with_env(SETTINGS.to_vec(), || async {
            let _http = client::fake().with(
                "rt.sizpay.ir/*",
                client::response().body(answer(
                    "Confirm2",
                    r#"{"ResCod":"0","RefNo":"1234567","Amount":10000}"#,
                )),
            );
            let error = driver().verify(&confirm("0", "T1")).await.unwrap_err();

            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
            assert_eq!(error.transaction_id(), Some("T1"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_confirmation_reads_what_the_gateway_answered() {
        with_env(SETTINGS.to_vec(), || async {
            let http = client::fake().with(
                "rt.sizpay.ir/*",
                client::response().body(answer(
                    "Confirm2",
                    r#"{"ResCod":"0","RefNo":"1234567","Message":"OK"}"#,
                )),
            );
            let receipt = driver().verify(&confirm("0", "T1")).await.unwrap();

            let requests = http.sent();
            let body = body(&requests[0]);

            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].url(), API_URL);
            assert_eq!(requests[0].header("SOAPAction"), Some("https://rt.sizpay.com/Confirm2"));
            assert!(
                body.contains(
                    "<ns1:Confirm2 xmlns:ns1=\"https://rt.sizpay.com/\">\
                     <ns1:MerchantID>M-123</ns1:MerchantID><ns1:TerminalID>T&lt;45&gt;</ns1:TerminalID>\
                     <ns1:Token>T1</ns1:Token><ns1:SignData>sign&lt;ature&gt;</ns1:SignData>\
                     <ns1:UserName>user &amp; &lt;co&gt;</ns1:UserName><ns1:Password>pass&quot;&apos;word</ns1:Password>\
                     </ns1:Confirm2></soapenv:Body>"
                ),
                "{body}"
            );
            assert!(!body.contains("pass\"'word"), "{body}");

            assert_eq!(receipt.transaction_id, "T1");
            assert_eq!(receipt.reference_id.as_deref(), Some("1234567"));
            assert_eq!(receipt.amount, Some(Money::from_minor(1_250, Currency::Irt)));
            assert_eq!(receipt.card_pan_masked, None);
        })
        .await;
    }

    #[tokio::test]
    async fn a_refused_confirmation_and_a_cancelled_one_are_told_apart() {
        with_env(SETTINGS.to_vec(), || async {
            let driver = driver();
            let http = client::fake().with(
                "rt.sizpay.ir/*",
                client::response().body(answer(
                    "Confirm2",
                    r#"{"ResCod":"-12","Message":"token not found"}"#,
                )),
            );

            let refused = driver.verify(&confirm("0", "T1")).await.unwrap_err();

            assert_eq!(refused.kind(), ErrorKind::Refused);
            assert_eq!(refused.provider_code(), Some("-12"));
            assert!(refused.message().contains("token not found"));
            assert_eq!(refused.transaction_id(), Some("T1"));
            assert_eq!(http.sent().len(), 1);

            for res_code in ["", "-5", "17"] {
                let error = driver.verify(&confirm(res_code, "")).await.unwrap_err();

                assert!(error.is_user_cancelled(), "{res_code}");
                assert_eq!(error.provider_code(), Some(res_code));
                assert_eq!(error.stage(), Stage::Verify);
            }
            assert_eq!(
                http.sent().len(),
                1,
                "a cancelled callback never reaches the gateway"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_is_bound_to_the_payment_it_confirms() {
        with_env(SETTINGS.to_vec(), || async {
            let driver = driver();
            let http = client::fake().with("rt.sizpay.ir/*", client::response());
            let other = VerifyRequest::new(
                "T1",
                Callback::from_pairs([("ResCod", "0"), ("Token", "T2")]),
            );
            let missing_token = VerifyRequest::new("", Callback::from_pairs([("ResCod", "0")]));

            assert_eq!(
                driver.verify(&other).await.unwrap_err().kind(),
                ErrorKind::Validation
            );
            assert_eq!(
                driver.verify(&missing_token).await.unwrap_err().stage(),
                Stage::Callback
            );
            assert!(http.sent().is_empty());

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("Token", " T1 ")]))
                    .unwrap(),
                "T1"
            );
            let missing = driver
                .extract_transaction_id(&Callback::from_pairs([("ResCod", "0")]))
                .unwrap_err();

            assert_eq!(missing.kind(), ErrorKind::Validation);
            assert_eq!(missing.stage(), Stage::Callback);
            assert_eq!(missing.gateway(), Some("sizpay"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_answer_is_uncertain_at_verify_and_transient_at_purchase() {
        with_env(SETTINGS.to_vec(), || async {
            let driver = driver();

            async fn lost(driver: &Sizpay, fake: impl Into<client::FakeHandler>) {
                let _http = client::fake().with("rt.sizpay.ir/*", fake);
                let verify = driver.verify(&confirm("0", "T1")).await.unwrap_err();
                let purchase = driver.purchase(&invoice()).await.unwrap_err();

                assert!(verify.is_uncertain(), "{verify}");
                assert_eq!(verify.stage(), Stage::Verify);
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
                client::response().body(answer("Confirm2", "not json")),
            )
            .await;
            lost(
                &driver,
                client::response().body(answer("Confirm2", r#"{"RefNo":"1"}"#)),
            )
            .await;
        })
        .await;
    }

    #[tokio::test]
    async fn a_fault_is_a_refusal() {
        with_env(SETTINGS.to_vec(), || async {
            let _http = client::fake().with("rt.sizpay.ir/*", client::response().body(FAULT));
            let verify = driver().verify(&confirm("0", "T1")).await.unwrap_err();
            let purchase = driver().purchase(&invoice()).await.unwrap_err();

            assert_eq!(verify.kind(), ErrorKind::Refused);
            assert_eq!(purchase.kind(), ErrorKind::Refused);
            assert!(verify.message().contains("merchant not found"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_terminal_without_a_signature_still_starts_and_confirms() {
        let vars: Vec<_> = SETTINGS
            .iter()
            .copied()
            .filter(|(name, _)| *name != "MULTIPAY_SIZPAY_SIGN_DATA")
            .collect();

        with_env(vars, || async {
            let http = client::fake().with(
                "rt.sizpay.ir/*",
                client::response().body(answer(
                    "GetToken2",
                    r#"{"ResCod":"0","Token":"TOK1","Message":"OK"}"#,
                )),
            );
            let purchase = driver().purchase(&invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "TOK1");
            assert!(body(&http.sent()[0]).contains("<ns1:SignData></ns1:SignData>"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_confirmation_without_a_reference_is_uncertain() {
        with_env(SETTINGS.to_vec(), || async {
            let _http = client::fake().with(
                "rt.sizpay.ir/*",
                client::response().body(answer("Confirm2", r#"{"ResCod":"0"}"#)),
            );
            let error = driver().verify(&confirm("0", "T1")).await.unwrap_err();

            assert!(error.is_uncertain());
            assert_eq!(error.transaction_id(), Some("T1"));
        })
        .await;
    }

    #[tokio::test]
    async fn every_setting_the_gateway_needs_is_named() {
        // The signature is optional: the WSDL lets it be empty and some terminals send none.
        for missing in SETTINGS
            .iter()
            .map(|(name, _)| *name)
            .filter(|name| *name != "MULTIPAY_SIZPAY_SIGN_DATA")
        {
            let vars: Vec<_> = SETTINGS
                .iter()
                .copied()
                .filter(|(set, _)| *set != missing)
                .collect();

            with_env(vars, || async {
                let error = Sizpay::new(
                    laravel::config().section::<SizpayConfig>().clone(),
                    &laravel::config().section::<Settings>().clone(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{missing}");
                assert!(error.message().contains(missing), "{}", error.message());
                assert_eq!(error.gateway(), Some("sizpay"));
            })
            .await;
        }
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
            assert_eq!(driver.name(), "sizpay");
            assert!(
                debug.starts_with("Sizpay {")
                    && !debug.contains("pass")
                    && !debug.contains("sign<ature>"),
                "{debug}"
            );
        })
        .await;
    }
}
