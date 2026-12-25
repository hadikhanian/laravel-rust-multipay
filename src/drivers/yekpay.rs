//! A driver for Yekpay, the gateway that takes foreign currency and answers in SOAP with JSON
//! inside.
//!
//! It does what Shetabit Multipay's `yekpay` driver does: `request` starts a payment in one
//! currency and settles it in another, the buyer's browser opens the gateway's start page with
//! the `Authority` in the path, and `verify` confirms a payment, which moves the money in the
//! same call. Both answers are JSON strings inside the SOAP result.

use std::fmt;
use std::time::Duration;

use serde_json::Value;

use crate::config::{Settings, YekpayConfig};
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::money::{Currency, Money};
use crate::soap;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// Where the gateway answers `request` and `verify`; its WSDL is the same address with `?wsdl`.
pub const API_URL: &str = "https://gate.yekpay.com/api/payment/server";

/// The page the buyer pays on, which the browser opens with the authority in the path.
pub const PAY_URL: &str = "https://gate.yekpay.com/api/payment/start/";

/// The ISO 4217 number of the Iranian rial, which is the currency both sides default to.
pub const IRR: u32 = 364;

/// The namespace the gateway's service speaks in, which its actions are built on too.
const NAMESPACE: &str =
    "https://gate.yekpay.com/api/payment/server/app/http/controllers/api/paymentcontroller";

/// The code the gateway answers a successful request or verification with.
const SUCCESS: i64 = 100;

/// The Yekpay gateway.
pub struct Yekpay {
    /// The gateway's settings.
    config: YekpayConfig,
    /// How long one request to the gateway may take.
    timeout: Duration,
}

impl Yekpay {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "yekpay";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`] error naming the variable
    /// when the merchant's code is unset, or when the callback address is unset or isn't an
    /// absolute `http://` or `https://` one.
    pub fn new(config: YekpayConfig, settings: &Settings) -> Result<Self> {
        if config
            .merchant_id
            .as_deref()
            .is_none_or(|merchant| merchant.trim().is_empty())
        {
            return Err(missing("MULTIPAY_YEKPAY_MERCHANT_ID", "merchant code"));
        }
        if let Err(error) = crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_YEKPAY_CALLBACK_URL",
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
            .map(|(name, value)| format!("<{name}>{}</{name}>", soap::escape(value)))
            .collect();
        // The gateway's WSDL takes the fields inside one `parameters` part, which is what PHP's
        // SOAP client sends too.
        let envelope = soap::envelope(&format!(
            "<ns1:{operation} xmlns:ns1=\"{NAMESPACE}\"><parameters>{fields}</parameters></ns1:{operation}>"
        ));
        let xml = support::soap_request(
            Self::NAME,
            stage,
            stakes,
            API_URL,
            &format!("{NAMESPACE}/#{operation}"),
            envelope,
            self.timeout,
        )
        .await?;
        let document = support::soap_answer(Self::NAME, stage, stakes, &xml)?;

        // The WSDL names the answer's part `result`; the gateway may spell it `return`.
        ["result", "return"]
            .into_iter()
            .find_map(|name| soap::text(&document, &[name]))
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

    /// The code the buyer pays in and the code the account is paid in.
    fn currencies(&self) -> (u32, u32) {
        (
            self.config.from_currency_code.unwrap_or(IRR),
            self.config.to_currency_code.unwrap_or(IRR),
        )
    }
}

impl Driver for Yekpay {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("authority")
            .map(str::trim)
            .filter(|authority| !authority.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `authority`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let (from_currency_code, to_currency_code) = self.currencies();
            let total = invoice.check()?;
            // A rial payment is asked for in rials, whatever the invoice counts in. Any other
            // currency is asked for in its major units as a decimal, such as `12.50`.
            let amount = if from_currency_code == IRR {
                total.to_rial()?.to_decimal_string()
            } else {
                if let Some(charged) = currency(from_currency_code)
                    && charged != total.currency()
                {
                    return Err(Error::validation(
                        Stage::Purchase,
                        format!(
                            "the invoice is in {}, and the gateway charges in {charged}",
                            total.currency()
                        ),
                    )
                    .with_gateway(Self::NAME));
                }
                total.to_decimal_string()
            };
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_YEKPAY_CALLBACK_URL",
            )?;
            let description = support::detail(invoice, &["description"])
                .and_then(support::text)
                .map(|text| text.trim().to_owned())
                .filter(|text| !text.is_empty())
                .or_else(|| self.config.description.clone())
                .unwrap_or_default();
            let detail = |names: &[&str]| {
                support::detail(invoice, names)
                    .and_then(support::text)
                    .map(|text| text.trim().to_owned())
                    .filter(|text| !text.is_empty())
                    .unwrap_or_default()
            };
            let order_number = order_number(invoice)?;
            let (first, last, email, mobile, address, country, postal, city) = (
                detail(&["firstName"]),
                detail(&["lastName"]),
                detail(&["email"]),
                detail(&["mobile", "phone", "cellphone"]),
                detail(&["address"]),
                detail(&["country"]),
                detail(&["postalCode"]),
                detail(&["city"]),
            );
            let answer = self
                .call(
                    "request",
                    &[
                        (
                            "merchantId",
                            self.config
                                .merchant_id
                                .as_deref()
                                .unwrap_or_default()
                                .trim(),
                        ),
                        ("amount", &amount),
                        ("callback", callback),
                        ("orderNumber", &order_number),
                        ("fromCurrencyCode", &from_currency_code.to_string()),
                        ("toCurrencyCode", &to_currency_code.to_string()),
                        ("firstName", &first),
                        ("lastName", &last),
                        ("email", &email),
                        ("mobile", &mobile),
                        ("address", &address),
                        ("country", &country),
                        ("postalCode", &postal),
                        ("city", &city),
                        ("description", &description),
                    ],
                    Stage::Purchase,
                    Stakes::MovesNothing,
                )
                .await?;
            let authority = successful(&answer, Stage::Purchase, Stakes::MovesNothing)?;

            Ok(PurchaseResult {
                action: PaymentAction::Redirect(format!("{PAY_URL}{authority}")),
                transaction_id: authority,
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
            let callback_authority = request
                .callback
                .get("authority")
                .map(str::trim)
                .unwrap_or_default();
            let authority = match request.transaction_id.trim() {
                "" => callback_authority,
                _ => request.transaction_id.trim(),
            };

            if authority.is_empty() {
                return Err(invalid("names no `authority`"));
            }
            if !callback_authority.is_empty() && callback_authority != authority {
                return Err(invalid(
                    "names another payment than the one being confirmed",
                ));
            }
            let status = request
                .callback
                .get("status")
                .map(str::trim)
                .unwrap_or_default();

            if status.eq_ignore_ascii_case("NOK") || status == "-1" {
                return Err(Error::new(
                    ErrorKind::UserCancelled,
                    Stage::Verify,
                    "the buyer cancelled the payment at the gateway",
                )
                .with_gateway(Self::NAME)
                .with_provider_code(status)
                .with_transaction_id(&request.transaction_id));
            }

            let (from_currency_code, _) = self.currencies();
            let answer = self
                .call(
                    "verify",
                    &[
                        (
                            "merchantId",
                            self.config
                                .merchant_id
                                .as_deref()
                                .unwrap_or_default()
                                .trim(),
                        ),
                        ("authority", authority),
                    ],
                    Stage::Verify,
                    Stakes::MovesMoney,
                )
                .await
                .map_err(|error| error.with_transaction_id(&request.transaction_id))?;
            let reference = successful(&answer, Stage::Verify, Stakes::MovesMoney)
                .map_err(|error| error.with_transaction_id(&request.transaction_id))?;

            let amount = verified_amount(from_currency_code, request, &answer)?;
            let mut receipt = Receipt::new(authority);

            receipt.reference_id = Some(reference);
            receipt.amount = amount;
            for (detail, name) in [("orderNo", "OrderNo"), ("gateway", "Gateway")] {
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

impl fmt::Debug for Yekpay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Yekpay")
            .field("callback_url", &self.config.callback_url)
            .field("from_currency_code", &self.config.from_currency_code)
            .field("to_currency_code", &self.config.to_currency_code)
            .finish_non_exhaustive()
    }
}

/// The code an answer names, read as a number whatever way the gateway wrote it.
fn code(answer: &Value) -> Option<i64> {
    support::integer_of(answer, &["Code", "code"])
}

/// The `Authority` or `Reference` of an answer whose code says it went through, or its refusal.
///
/// An answer that says yes but names neither leaves the outcome where [`unknown`] puts it.
///
/// # Errors
///
/// Returns the refusal with the gateway's code, or an error of the kind an unreadable answer has
/// when the answer names no id.
fn successful(answer: &Value, stage: Stage, stakes: Stakes) -> Result<String> {
    let value = |names: &[&str]| support::text_of(answer, names).map(|text| text.trim().to_owned());
    let id: &[&str] = match stage {
        Stage::Verify => &["Reference", "reference"],
        _ => &["Authority", "authority"],
    };

    match code(answer) {
        Some(SUCCESS) => value(id).filter(|id| !id.is_empty()).ok_or_else(|| {
            Error::new(
                unknown(stage, stakes),
                stage,
                match stage {
                    Stage::Verify => "the gateway accepted the payment but named no `Reference`",
                    _ => "the gateway accepted the payment but named no `Authority`",
                },
            )
            .with_gateway(Yekpay::NAME)
        }),
        Some(code) => Err(Error::new(
            failure(stage, code),
            stage,
            match value(&["Description", "message", "Message"]) {
                Some(message) if !message.is_empty() => {
                    format!("the gateway refused the operation: {message}")
                }
                _ => "the gateway refused the operation".to_owned(),
            },
        )
        .with_gateway(Yekpay::NAME)
        .with_provider_code(code.to_string())),
        None => Err(Error::new(
            unknown(stage, stakes),
            stage,
            "the gateway's answer names no `Code`",
        )
        .with_gateway(Yekpay::NAME)),
    }
}

/// The kind a failed answer's code names at this step.
fn failure(stage: Stage, code: i64) -> ErrorKind {
    match (stage, code) {
        (Stage::Purchase, -2 | -3 | -6) | (Stage::Verify, -2 | -3 | -10) => ErrorKind::AuthFailed,
        _ => ErrorKind::Refused,
    }
}

/// The amount the verification confirmed, in the currency the buyer paid in.
///
/// A gateway that names no amount leaves what the invoice asks for as the receipt's amount. A
/// named amount has to equal what the invoice expects.
fn verified_amount(
    from_currency_code: u32,
    request: &VerifyRequest,
    answer: &Value,
) -> Result<Option<Money>> {
    let Some(raw) = support::field(answer, &["Amount"]) else {
        return request.expected_amount();
    };

    if from_currency_code == IRR {
        let paid = support::integer(raw).ok_or_else(|| {
            uncertain(
                request,
                "the gateway's answer names an amount that isn't a whole number of rials",
            )
        })?;

        return support::paid(Yekpay::NAME, request, Some(paid));
    }
    let Some(charged) = currency(from_currency_code) else {
        return request.expected_amount();
    };
    let paid = if charged.decimals() == 0 {
        support::integer(raw).map(|minor| Money::from_minor(minor, charged))
    } else {
        support::text(raw).and_then(|text| Money::parse(text.trim(), charged).ok())
    }
    .ok_or_else(|| {
        uncertain(
            request,
            "the gateway's answer names an amount that isn't a decimal in the currency the buyer paid in",
        )
    })?;

    if let Some(expected) = request.expected_amount()?
        && (expected.currency() != charged || expected.minor() != paid.minor())
    {
        return Err(Error::new(
            ErrorKind::AmountMismatch,
            Stage::Verify,
            format!("the gateway says {paid} was paid, and the invoice is {expected}"),
        )
        .with_gateway(Yekpay::NAME)
        .with_transaction_id(&request.transaction_id));
    }

    Ok(Some(paid))
}

/// The currency a Yekpay numeric currency code names, when this crate knows it.
fn currency(code: u32) -> Option<Currency> {
    let name = match code {
        364 => "IRR",
        978 => "EUR",
        840 => "USD",
        826 => "GBP",
        784 => "AED",
        756 => "CHF",
        392 => "JPY",
        643 => "RUB",
        156 => "CNY",
        949 | 494 => "TRY",
        _ => return None,
    };

    Currency::from_code(name).ok()
}

/// An answer that names an amount this crate can't read leaves the verification uncertain.
fn uncertain(request: &VerifyRequest, message: &str) -> Error {
    Error::new(ErrorKind::Uncertain, Stage::Verify, message)
        .with_gateway(Yekpay::NAME)
        .with_transaction_id(&request.transaction_id)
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
    .with_gateway(Yekpay::NAME)
}

/// The order number a payment starts with: the invoice's own id when it's a number, and a drawn
/// one otherwise, as the PHP driver derives one from the invoice.
fn order_number(invoice: &Invoice) -> Result<String> {
    if let Some(id) = invoice
        .transaction_id
        .as_deref()
        .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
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
            .with_gateway(Yekpay::NAME)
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
        ("MULTIPAY_YEKPAY_MERCHANT_ID", "M-123"),
        ("MULTIPAY_YEKPAY_CALLBACK_URL", "http://shop.test/callback"),
    ];

    const FAULT: &str = "<?xml version=\"1.0\"?><soapenv:Envelope xmlns:soapenv=\"http://schemas.xmlsoap.org/soap/envelope/\">\
        <soapenv:Body><soapenv:Fault><faultcode>soap:Server</faultcode><faultstring>merchant not found</faultstring></soapenv:Fault></soapenv:Body></soapenv:Envelope>";

    /// The gateway's answer to one operation, as its WSDL shapes it: the JSON is the `result`
    /// part, a string.
    fn answer(operation: &str, json: &str) -> String {
        format!(
            "<?xml version=\"1.0\"?><soap:Envelope xmlns:soap=\"http://schemas.xmlsoap.org/soap/envelope/\" \
             xmlns:ns1=\"{NAMESPACE}\" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" \
             xmlns:xsd=\"http://www.w3.org/2001/XMLSchema\">\
             <soap:Body><ns1:{operation}Response><result xsi:type=\"xsd:string\">{json}</result>\
             </ns1:{operation}Response></soap:Body></soap:Envelope>"
        )
    }

    fn body(request: &client::Request) -> String {
        String::from_utf8_lossy(request.body()).into_owned()
    }

    fn driver() -> Yekpay {
        Yekpay::new(
            laravel::config().section::<YekpayConfig>().clone(),
            &laravel::config().section::<Settings>().clone(),
        )
        .unwrap()
    }

    fn confirm() -> VerifyRequest {
        VerifyRequest::new(
            "A1",
            Callback::from_pairs([("authority", "A1"), ("code", "100")]),
        )
        .with_invoice(Invoice::new().amount(Money::from_minor(1_250, Currency::Irt)))
    }

    #[tokio::test]
    async fn a_purchase_in_euros_redirects_the_buyer_with_its_authority() {
        with_env(
            SETTINGS
                .iter()
                .copied()
                .chain([
                    ("MULTIPAY_YEKPAY_FROM_CURRENCY_CODE", "978"),
                    ("MULTIPAY_YEKPAY_TO_CURRENCY_CODE", "364"),
                    ("MULTIPAY_YEKPAY_DESCRIPTION", "a <book> & a pen"),
                ])
                .collect(),
            || async {
                let http = client::fake().with(
                    "gate.yekpay.com/*",
                    client::response().body(answer(
                        "request",
                        r#"{"Code":100,"Description":"ok","Authority":"A1"}"#,
                    )),
                );
                let invoice = Invoice::new()
                    .amount(Money::from_minor(12_50, Currency::Eur))
                    .transaction_id("77")
                    .detail("firstName", "Hadi & <co>")
                    .detail("mobile", "+4915123456789");
                let purchase = driver().purchase(&invoice).await.unwrap();

                let requests = http.sent();
                let body = body(&requests[0]);

                assert_eq!(requests.len(), 1);
                assert_eq!(requests[0].url(), API_URL);
                assert_eq!(
                    requests[0].header("SOAPAction"),
                    Some("https://gate.yekpay.com/api/payment/server/app/http/controllers/api/paymentcontroller/#request")
                );
                assert_eq!(
                    body,
                    soap::envelope(&format!(
                        "<ns1:request xmlns:ns1=\"{NAMESPACE}\"><parameters>\
                         <merchantId>M-123</merchantId><amount>12.50</amount>\
                         <callback>http://shop.test/callback</callback><orderNumber>77</orderNumber>\
                         <fromCurrencyCode>978</fromCurrencyCode><toCurrencyCode>364</toCurrencyCode>\
                         <firstName>Hadi &amp; &lt;co&gt;</firstName><lastName></lastName><email></email>\
                         <mobile>+4915123456789</mobile><address></address><country></country>\
                         <postalCode></postalCode><city></city><description>a &lt;book&gt; &amp; a pen</description>\
                         </parameters></ns1:request>"
                    )),
                    "{body}"
                );
                assert!(!body.contains("<co>") && !body.contains("<book>"), "{body}");

                assert_eq!(purchase.transaction_id, "A1");
                assert_eq!(
                    purchase.action,
                    PaymentAction::Redirect("https://gate.yekpay.com/api/payment/start/A1".to_owned())
                );
            },
        )
        .await;
    }

    #[tokio::test]
    async fn a_rial_payment_is_asked_for_in_rials_whatever_the_invoice_counts_in() {
        with_env(SETTINGS.to_vec(), || async {
            let http = client::fake().with(
                "gate.yekpay.com/*",
                client::response().body(answer("request", r#"{"Code":100,"Authority":"A2"}"#)),
            );
            let purchase = driver()
                .purchase(&Invoice::new().amount(Money::from_minor(1_250, Currency::Irt)))
                .await
                .unwrap();
            let body = body(&http.sent()[0]);

            assert!(
                body.contains("<amount>12500</amount>")
                    && body.contains("<fromCurrencyCode>364</fromCurrencyCode>"),
                "{body}"
            );
            assert!(
                body.contains("<description></description>"),
                "nothing is described when nothing was set: {body}"
            );
            assert_eq!(purchase.transaction_id, "A2");
        })
        .await;
    }

    #[tokio::test]
    async fn a_refused_purchase_names_the_code() {
        with_env(SETTINGS.to_vec(), || async {
            let _http = client::fake().with(
                "gate.yekpay.com/*",
                client::response().body(answer(
                    "request",
                    r#"{"Code":404,"Description":"merchant not found"}"#,
                )),
            );
            let error = driver()
                .purchase(&Invoice::new().amount(Money::from_minor(1_250, Currency::Irt)))
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Refused);
            assert_eq!(error.provider_code(), Some("404"));
            assert!(error.message().contains("merchant not found"));
            assert_eq!(error.stage(), Stage::Purchase);
            assert_eq!(error.gateway(), Some("yekpay"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_confirmation_reads_what_the_gateway_answered() {
        with_env(SETTINGS.to_vec(), || async {
            let http = client::fake().with(
                "gate.yekpay.com/*",
                client::response().body(answer(
                    "verify",
                    r#"{"Code":100,"Authority":115162456765,"Reference":"1234567","OrderNo":"1001","Gateway":"mellat","message":"paid"}"#,
                )),
            );
            let receipt = driver().verify(&confirm()).await.unwrap();

            let requests = http.sent();
            let body = body(&requests[0]);

            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].url(), API_URL);
            assert_eq!(
                requests[0].header("SOAPAction"),
                Some("https://gate.yekpay.com/api/payment/server/app/http/controllers/api/paymentcontroller/#verify")
            );
            assert_eq!(
                body,
                soap::envelope(&format!(
                    "<ns1:verify xmlns:ns1=\"{NAMESPACE}\"><parameters>\
                     <merchantId>M-123</merchantId><authority>A1</authority></parameters></ns1:verify>"
                )),
                "{body}"
            );

            assert_eq!(receipt.transaction_id, "A1");
            assert_eq!(receipt.reference_id.as_deref(), Some("1234567"));
            assert_eq!(receipt.amount, Some(Money::from_minor(1_250, Currency::Irt)));
            assert_eq!(receipt.card_pan_masked, None);
            assert_eq!(receipt.get_detail("orderNo"), Some(&Value::from("1001")));
            assert_eq!(receipt.get_detail("gateway"), Some(&Value::from("mellat")));
        })
        .await;
    }

    #[tokio::test]
    async fn a_confirmation_compares_the_amount_the_gateway_names() {
        with_env(SETTINGS.to_vec(), || async {
            let http = client::fake().with(
                "gate.yekpay.com/*",
                client::sequence()
                    .push(answer(
                        "verify",
                        r#"{"Code":100,"Reference":"R1","Amount":"12500.00"}"#,
                    ))
                    .push(answer(
                        "verify",
                        r#"{"Code":100,"Reference":"R1","Amount":"10000.00"}"#,
                    )),
            );
            let driver = driver();
            let paid = driver.verify(&confirm()).await.unwrap();
            let mismatch = driver.verify(&confirm()).await.unwrap_err();

            assert_eq!(paid.amount, Some(Money::from_minor(12_500, Currency::Irr)));
            assert_eq!(mismatch.kind(), ErrorKind::AmountMismatch);
            assert_eq!(mismatch.transaction_id(), Some("A1"));
            assert_eq!(http.sent().len(), 2);
        })
        .await;

        with_env(
            SETTINGS
                .iter()
                .copied()
                .chain([("MULTIPAY_YEKPAY_FROM_CURRENCY_CODE", "978")])
                .collect(),
            || async {
                let http = client::fake().with(
                    "gate.yekpay.com/*",
                    client::sequence()
                        .push(answer(
                            "verify",
                            r#"{"Code":100,"Reference":"R1","Amount":"12.50"}"#,
                        ))
                        .push(answer(
                            "verify",
                            r#"{"Code":100,"Reference":"R1","Amount":"13.00"}"#,
                        )),
                );
                let invoice = Invoice::new().amount(Money::from_minor(1_250, Currency::Eur));
                let request = || {
                    VerifyRequest::new("A1", Callback::from_pairs([("authority", "A1")]))
                        .with_invoice(invoice.clone())
                };
                let driver = driver();
                let paid = driver.verify(&request()).await.unwrap();
                let mismatch = driver.verify(&request()).await.unwrap_err();

                assert_eq!(paid.amount, Some(Money::from_minor(1_250, Currency::Eur)));
                assert_eq!(mismatch.kind(), ErrorKind::AmountMismatch);
                assert_eq!(http.sent().len(), 2);
            },
        )
        .await;
    }

    #[tokio::test]
    async fn a_foreign_currency_invoice_must_match_the_currency_the_buyer_pays_in() {
        with_env(
            SETTINGS
                .iter()
                .copied()
                .chain([("MULTIPAY_YEKPAY_FROM_CURRENCY_CODE", "978")])
                .collect(),
            || async {
                let http = client::fake().with("gate.yekpay.com/*", client::response());
                let error = driver()
                    .purchase(&Invoice::new().amount(Money::from_minor(1_250, Currency::Irt)))
                    .await
                    .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Validation);
                assert_eq!(error.stage(), Stage::Purchase);
                assert_eq!(error.gateway(), Some("yekpay"));
                assert!(http.sent().is_empty());
            },
        )
        .await;
    }

    #[tokio::test]
    async fn bad_credentials_are_an_auth_failure() {
        with_env(SETTINGS.to_vec(), || async {
            for (verify, code) in [
                (false, -2),
                (false, -3),
                (false, -6),
                (true, -2),
                (true, -3),
                (true, -10),
            ] {
                let json = format!(r#"{{"Code":{code},"Description":"denied"}}"#);
                let operation = if verify { "verify" } else { "request" };
                let _http = client::fake().with(
                    "gate.yekpay.com/*",
                    client::response().body(answer(operation, &json)),
                );
                let error = if verify {
                    driver().verify(&confirm()).await.unwrap_err()
                } else {
                    driver()
                        .purchase(&Invoice::new().amount(Money::from_minor(1_250, Currency::Irt)))
                        .await
                        .unwrap_err()
                };
                let code = code.to_string();

                assert_eq!(error.kind(), ErrorKind::AuthFailed, "{code}: {error}");
                assert_eq!(error.provider_code(), Some(code.as_str()));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_refused_confirmation_names_the_code() {
        with_env(SETTINGS.to_vec(), || async {
            let _http = client::fake().with(
                "gate.yekpay.com/*",
                client::response().body(answer("verify", r#"{"Code":404}"#)),
            );
            let error = driver().verify(&confirm()).await.unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Refused);
            assert_eq!(error.provider_code(), Some("404"));
            assert_eq!(error.message(), "the gateway refused the operation");
            assert_eq!(error.stage(), Stage::Verify);
            assert_eq!(error.transaction_id(), Some("A1"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_is_bound_to_the_payment_it_confirms() {
        with_env(SETTINGS.to_vec(), || async {
            let driver = driver();
            let http = client::fake().with("gate.yekpay.com/*", client::response());
            let other = VerifyRequest::new("A1", Callback::from_pairs([("authority", "A2")]));
            let missing_authority = VerifyRequest::new("", Callback::new());
            let cancelled = VerifyRequest::new(
                "A1",
                Callback::from_pairs([("authority", "A1"), ("Status", "NOK")]),
            )
            .with_invoice(Invoice::new().amount(Money::from_minor(1_250, Currency::Irt)));

            assert_eq!(
                driver.verify(&other).await.unwrap_err().kind(),
                ErrorKind::Validation
            );
            assert_eq!(
                driver.verify(&missing_authority).await.unwrap_err().stage(),
                Stage::Callback
            );
            let error = driver.verify(&cancelled).await.unwrap_err();

            assert!(error.is_user_cancelled());
            assert_eq!(error.provider_code(), Some("NOK"));
            assert_eq!(error.stage(), Stage::Verify);
            assert!(http.sent().is_empty());

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("authority", " A1 ")]))
                    .unwrap(),
                "A1"
            );
            let missing = driver
                .extract_transaction_id(&Callback::from_pairs([("code", "100")]))
                .unwrap_err();

            assert_eq!(missing.kind(), ErrorKind::Validation);
            assert_eq!(missing.stage(), Stage::Callback);
            assert_eq!(missing.gateway(), Some("yekpay"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_answer_is_uncertain_at_verify_and_transient_at_purchase() {
        with_env(SETTINGS.to_vec(), || async {
            let driver = driver();

            async fn lost(driver: &Yekpay, fake: impl Into<client::FakeHandler>) {
                let _http = client::fake().with("gate.yekpay.com/*", fake);
                let verify = driver.verify(&confirm()).await.unwrap_err();
                let purchase = driver
                    .purchase(&Invoice::new().amount(Money::from_minor(1_250, Currency::Irt)))
                    .await
                    .unwrap_err();

                assert!(verify.is_uncertain(), "{verify}");
                assert_eq!(verify.stage(), Stage::Verify);
                assert_eq!(verify.transaction_id(), Some("A1"));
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
                client::response().body(answer("verify", "not json")),
            )
            .await;
            lost(
                &driver,
                client::response().body(answer("verify", r#"{"Reference":"1"}"#)),
            )
            .await;
            lost(
                &driver,
                client::response().body(answer("verify", r#"{"Code":100}"#)),
            )
            .await;
        })
        .await;
    }

    #[tokio::test]
    async fn a_fault_is_a_refusal() {
        with_env(SETTINGS.to_vec(), || async {
            let _http = client::fake().with("gate.yekpay.com/*", client::response().body(FAULT));
            let verify = driver().verify(&confirm()).await.unwrap_err();
            let purchase = driver()
                .purchase(&Invoice::new().amount(Money::from_minor(1_250, Currency::Irt)))
                .await
                .unwrap_err();

            assert_eq!(verify.kind(), ErrorKind::Refused);
            assert_eq!(purchase.kind(), ErrorKind::Refused);
            assert!(verify.message().contains("merchant not found"));
        })
        .await;
    }

    #[tokio::test]
    async fn every_setting_the_gateway_needs_is_named() {
        for missing in [
            "MULTIPAY_YEKPAY_MERCHANT_ID",
            "MULTIPAY_YEKPAY_CALLBACK_URL",
        ] {
            let vars: Vec<_> = SETTINGS
                .iter()
                .copied()
                .filter(|(set, _)| *set != missing)
                .collect();

            with_env(vars, || async {
                let error = Yekpay::new(
                    laravel::config().section::<YekpayConfig>().clone(),
                    &laravel::config().section::<Settings>().clone(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{missing}");
                assert!(error.message().contains(missing), "{}", error.message());
                assert_eq!(error.gateway(), Some("yekpay"));
            })
            .await;
        }
    }

    #[test]
    fn a_drawn_order_number_is_a_ten_digit_number() {
        let number = order_number(&Invoice::new()).unwrap();

        assert_eq!(number.len(), 10);
        assert!(number.bytes().all(|byte| byte.is_ascii_digit()));
    }

    #[tokio::test]
    async fn the_driver_offers_what_it_implements_and_hides_its_merchant_code() {
        with_env(SETTINGS.to_vec(), || async {
            let driver = driver();
            let debug = format!("{driver:?}");

            assert_eq!(
                driver.capabilities(),
                [Capability::Purchase, Capability::Verify]
            );
            assert_eq!(driver.name(), "yekpay");
            assert!(
                debug.starts_with("Yekpay {") && !debug.contains("M-123"),
                "{debug}"
            );
        })
        .await;
    }
}
