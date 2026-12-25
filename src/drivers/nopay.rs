//! The `nopay` gateway driver: the BMI "NoPay" buy-now-pay-later service, reached through the
//! bank's JSON wrapper.
//!
//! It does what Shetabit Multipay's `nopay` driver does. The service password travels sealed with
//! AES-128-CBC, keyed by the private key and seeded by the public key, on both calls: one asks
//! for a payment token at purchase, the other verifies it once the buyer returns.

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use laravel::numeric::Decimal;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Value, json};

use crate::config::{NopayConfig, Settings};
use crate::crypto;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::secret::Secret;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// BMI's production wrapper, which [`NopayConfig::api_url`] overrides.
const DEFAULT_API_URL: &str =
    "https://op-cpg-wrapper.bmicc.ir:44377/WEBAPIWrapper/ConsumerExternalWebapiWrapper";
const REQUEST_TOKEN: &str = "CPG/Security/Token/RequestToken";
const VERIFY_TRANSACTION: &str = "BNPL/Financial/CPG/VerifyTransaction";

const USERNAME_VAR: &str = "MULTIPAY_NOPAY_USERNAME";
const PASSWORD_VAR: &str = "MULTIPAY_NOPAY_PASSWORD";
const MERCHANT_VAR: &str = "MULTIPAY_NOPAY_MERCHANT_NUMBER";
const PRIVATE_KEY_VAR: &str = "MULTIPAY_NOPAY_PRIVATE_KEY";
const PUBLIC_KEY_VAR: &str = "MULTIPAY_NOPAY_PUBLIC_KEY";
const CALLBACK_VAR: &str = "MULTIPAY_NOPAY_CALLBACK_URL";
const API_URL_VAR: &str = "MULTIPAY_NOPAY_API_URL";

/// The `nopay` gateway.
pub struct Nopay {
    config: NopayConfig,
    api_url: String,
    timeout: Duration,
}

impl Nopay {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "nopay";

    /// Build the driver from the application's settings, without asking the gateway anything.
    ///
    /// # Errors
    ///
    /// Returns an [`ErrorKind::Config`] error naming the variable when a
    /// credential is unset, when one of the two keys isn't base64 for 16 bytes, or when an address
    /// can't be used.
    pub fn new(config: NopayConfig, settings: &Settings) -> Result<Self> {
        for (value, variable) in [
            (config.username.as_deref(), USERNAME_VAR),
            (config.merchant_number.as_deref(), MERCHANT_VAR),
        ] {
            if value.is_none_or(str::is_empty) {
                return Err(unset(variable));
            }
        }
        if config.password.is_none() {
            return Err(unset(PASSWORD_VAR));
        }
        key(&config.private_key, PRIVATE_KEY_VAR)?;
        key(&config.public_key, PUBLIC_KEY_VAR)?;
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
            api_url,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The service password, sealed the way the bank opens it.
    fn sealed_password(&self) -> Result<String> {
        let key_bytes = key(&self.config.private_key, PRIVATE_KEY_VAR)?;
        let iv = key(&self.config.public_key, PUBLIC_KEY_VAR)?;
        let password = self
            .config
            .password
            .as_ref()
            .map(Secret::expose)
            .ok_or_else(|| unset(PASSWORD_VAR))?;

        let sealed =
            crypto::aes_cbc_encrypt(&key_bytes, &iv, password.as_bytes()).map_err(gateway)?;

        Ok(BASE64.encode(sealed))
    }

    /// Call one of the bank's services and read its answer.
    async fn call(
        &self,
        stage: Stage,
        stakes: Stakes,
        service: &str,
        input: Value,
        transaction_id: Option<&str>,
    ) -> Result<Value> {
        let body = json!({ "InputValue": input, "ServiceName": service });
        let request = http::client()
            .post(&self.api_url)
            .json(&body)
            .timeout(self.timeout);

        support::json_request(Self::NAME, stage, stakes, request)
            .await
            .map_err(|error| match transaction_id {
                Some(id) => error.with_transaction_id(id),
                None => error,
            })
    }
}

impl Driver for Nopay {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("tv")
            .filter(|token| !token.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `tv` token")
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
            let mobile = ["phone", "cellphone", "mobile"]
                .iter()
                .find_map(|name| invoice.get_detail(name).filter(|value| !value.is_null()))
                .cloned()
                .unwrap_or(Value::Null);
            let filled = match &mobile {
                Value::Bool(flag) => *flag,
                _ => {
                    support::text(&mobile).is_some_and(|number| !number.is_empty() && number != "0")
                }
            };
            if !filled {
                return Err(Error::validation(
                    Stage::Purchase,
                    "the invoice needs the buyer's mobile as a `mobile` detail",
                )
                .with_gateway(Self::NAME));
            }

            let answer = self
                .call(
                    Stage::Purchase,
                    Stakes::MovesNothing,
                    REQUEST_TOKEN,
                    json!({
                        "serviceUserName": self.config.username,
                        "servicePassword": self.sealed_password()?,
                        "cellNumber": mobile,
                        "amount": amount,
                        "returnURL": return_url(invoice, callback_url),
                        "merchantNumber": self.config.merchant_number,
                    }),
                    None,
                )
                .await?;
            let missing = Value::Null;
            let entity = entity_of(&answer, Stage::Purchase, None)?.unwrap_or(&missing);
            let token = support::text_of(entity, &["Token"])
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
            let url = support::text_of(entity, &["RedirectURL"])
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
                transaction_id: token,
                action: PaymentAction::Redirect(url),
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let transaction_id = request.transaction_id.as_str();

            if request.callback.flagged("cancel") {
                return Err(cancelled(transaction_id));
            }

            let answer = self
                .call(
                    Stage::Verify,
                    Stakes::MovesMoney,
                    VERIFY_TRANSACTION,
                    json!({
                        "serviceUserName": self.config.username,
                        "servicePassword": self.sealed_password()?,
                        "token": transaction_id,
                    }),
                    Some(transaction_id),
                )
                .await?;
            let missing = Value::Null;
            let entity =
                entity_of(&answer, Stage::Verify, Some(transaction_id))?.unwrap_or(&missing);
            if !approved(entity) {
                return Err(refusal(
                    Stage::Verify,
                    Some(transaction_id),
                    None,
                    "the gateway didn't approve this payment",
                ));
            }

            // The gateway reports the captured amount in rials only since CPG 1.2.
            let paid_amount =
                support::field(entity, &["Amount"]).map(|value| whole(value).unwrap_or(0));
            let amount = match paid_amount {
                Some(paid_rial) if paid_rial > 0 => {
                    support::paid(Self::NAME, request, Some(paid_rial))?
                }
                Some(_) => {
                    return Err(refusal(
                        Stage::Verify,
                        Some(transaction_id),
                        None,
                        "the gateway says nothing was paid",
                    ));
                }
                None => None,
            };
            let reference = support::text_of(entity, &["RefNumber"])
                .filter(|reference| !reference.is_empty())
                .map(Cow::into_owned)
                .ok_or_else(|| {
                    refusal(
                        Stage::Verify,
                        Some(transaction_id),
                        None,
                        "the gateway gave no reference number",
                    )
                })?;

            let mut receipt = Receipt::new(transaction_id);
            receipt.reference_id = Some(reference);
            receipt.amount = amount;
            let details = [
                ("token".to_owned(), json!(transaction_id)),
                ("isApproved".to_owned(), json!(true)),
                ("amount".to_owned(), json!(paid_amount)),
                (
                    "orderId".to_owned(),
                    support::field(entity, &["OrderID"])
                        .cloned()
                        .unwrap_or(Value::Null),
                ),
            ];
            receipt.details.extend(details);

            Ok(receipt)
        })
    }
}

/// Add the gateway's name to an error that came from somewhere shared.
fn gateway(error: Error) -> Error {
    error.with_gateway(Nopay::NAME)
}

/// A setting the gateway can't work without.
fn unset(variable: &str) -> Error {
    gateway(Error::config(format!("`{variable}` is unset")))
}

/// One of the two AES keys, as the 16 bytes the bank derives from its base64 text.
fn key(secret: &Option<Secret>, variable: &str) -> Result<[u8; 16]> {
    let decoded = secret
        .as_ref()
        .map(Secret::expose)
        .and_then(|text| BASE64.decode(text.trim()).ok())
        .filter(|bytes| bytes.len() == 16)
        .and_then(|bytes| bytes.try_into().ok());

    decoded.ok_or_else(|| {
        gateway(Error::config(format!(
            "`{variable}` has to be base64 for 16 bytes"
        )))
    })
}

/// The callback address the bank returns the buyer to, as a bare URL with the payment's id in
/// the path. The wrapper appends `?tv=<token>` by raw string concatenation, so a query string on
/// the return address would be malformed.
fn return_url(invoice: &Invoice, callback: &str) -> String {
    const UNRESERVED: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'.')
        .remove(b'_')
        .remove(b'~');

    let Ok(parsed) = url::Url::parse(callback) else {
        return callback.to_owned();
    };
    let Some(host) = parsed.host_str() else {
        return callback.to_owned();
    };
    let id = parsed
        .query_pairs()
        .find(|(name, _)| name == "uuid")
        .map(|(_, value)| value.into_owned())
        .or_else(|| invoice.transaction_id.clone().filter(|id| !id.is_empty()));
    let Some(id) = id else {
        return callback.to_owned();
    };

    let mut base = format!("{}://{host}", parsed.scheme());
    if let Some(port) = parsed.port() {
        base.push_str(&format!(":{port}"));
    }
    let path = parsed.path().trim_end_matches('/');

    format!("{base}{path}/{}", utf8_percent_encode(&id, UNRESERVED))
}

/// A JSON number or numeric string as PHP's `(int)` cast reads it: a decimal's fraction dropped.
fn whole(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(flag) => Some(i64::from(*flag)),
        _ => support::integer(value).or_else(|| {
            support::text(value)
                .and_then(|text| Decimal::from_str(text.trim()).ok())
                .and_then(|decimal| decimal.to_i64())
        }),
    }
}

/// Whether the gateway approved the transaction, as PHP's `FILTER_VALIDATE_BOOLEAN` reads it.
fn approved(entity: &Value) -> bool {
    support::field(entity, &["IsApproved"]).is_some_and(|value| match value {
        Value::Bool(flag) => *flag,
        Value::Number(_) => support::integer(value) == Some(1),
        Value::String(text) => matches!(
            text.to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "yes"
        ),
        _ => false,
    })
}

/// The `entity` the bank answered with, or the error it described instead.
fn entity_of<'a>(
    body: &'a Value,
    stage: Stage,
    transaction_id: Option<&str>,
) -> Result<Option<&'a Value>> {
    let result = support::field(body, &["Result"]);
    let body_notification = support::field(body, &["Notification"]);
    let result_notification = result.and_then(|result| support::field(result, &["Notification"]));
    let notification = body_notification.or(result_notification);
    let reported = result
        .and_then(|result| support::field(result, &["HasErrors"]))
        .or_else(|| {
            notification.and_then(|notification| support::field(notification, &["HasErrors"]))
        });

    if reported.is_some_and(|value| matches!(value, Value::Bool(true))) {
        let found = body_notification
            .into_iter()
            .chain(result_notification)
            .chain(result)
            .chain(Some(body))
            .filter_map(error_of)
            .next();

        return match found {
            Some((code, message)) => Err(refusal(
                stage,
                transaction_id,
                code.map(Cow::into_owned),
                &message,
            )),
            None => Err(refusal(
                stage,
                transaction_id,
                None,
                "the gateway reported an error without a message",
            )),
        };
    }

    Ok(result.and_then(|result| support::field(result, &["entity"])))
}

/// The code and the message of the first error a notification, a result or the body carries.
fn error_of(source: &Value) -> Option<(Option<Cow<'_, str>>, Cow<'_, str>)> {
    let first = support::field(source, &["Errors"]).map(|errors| {
        errors
            .as_array()
            .and_then(|list| list.first())
            .unwrap_or(errors)
    });
    let message = first
        .and_then(|first| support::text_of(first, &["Message"]))
        .or_else(|| support::text_of(source, &["Message"]))?;

    Some((
        first.and_then(|first| support::text_of(first, &["Code"])),
        message,
    ))
}

/// A refusal the gateway described in its own words.
fn refusal(
    stage: Stage,
    transaction_id: Option<&str>,
    code: Option<String>,
    message: &str,
) -> Error {
    let error =
        Error::new(ErrorKind::Refused, stage, http::summarize(message)).with_gateway(Nopay::NAME);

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
    .with_gateway(Nopay::NAME)
    .with_transaction_id(transaction_id)
}

impl fmt::Debug for Nopay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Nopay")
            .field("api_url", &self.api_url)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::testing::{settings, with_env};
    use crate::money::{Currency, Money};
    use laravel::http::client;

    const CALLBACK: &str = "https://shop.test/callback";
    /// The service password sealed under the test keys below, as PHP's OpenSSL seals it.
    const SEALED_PASSWORD: &str = "AblmToZhRnuuz62Cav3omg==";

    fn vars() -> Vec<(&'static str, &'static str)> {
        vec![
            ("MULTIPAY_NOPAY_USERNAME", "svc-user"),
            ("MULTIPAY_NOPAY_PASSWORD", "s3cret-pass"),
            ("MULTIPAY_NOPAY_MERCHANT_NUMBER", "2200087"),
            ("MULTIPAY_NOPAY_PRIVATE_KEY", "MDEyMzQ1Njc4OWFiY2RlZg=="),
            ("MULTIPAY_NOPAY_PUBLIC_KEY", "ZmVkY2JhOTg3NjU0MzIxMA=="),
            ("MULTIPAY_NOPAY_CALLBACK_URL", CALLBACK),
        ]
    }

    fn nopay() -> Nopay {
        Nopay::new(
            laravel::config().section::<NopayConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice(currency: Currency, minor: i64) -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(minor, currency))
            .detail("mobile", "09121234567")
    }

    fn token_answer() -> serde_json::Value {
        json!({ "Result": { "entity": { "Token": "tok-1", "RedirectURL": "https://pay.bmicc.ir/?t=tok-1&rt=x" } } })
    }

    fn approved_answer(amount: i64) -> serde_json::Value {
        json!({ "Result": { "entity": { "IsApproved": true, "Amount": amount, "RefNumber": "RN-1", "OrderID": 41 } } })
    }

    #[tokio::test]
    async fn a_purchase_seals_the_password_and_sends_the_buyer_to_the_bank() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "*/ConsumerExternalWebapiWrapper",
                client::response().json(token_answer()),
            );
            let driver = nopay();

            let purchase = Driver::purchase(&driver, &invoice(Currency::Irr, 12_500))
                .await
                .unwrap();

            assert_eq!(purchase.transaction_id, "tok-1");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect("https://pay.bmicc.ir/?t=tok-1&rt=x".into())
            );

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
                    "InputValue": {
                        "serviceUserName": "svc-user",
                        "servicePassword": SEALED_PASSWORD,
                        "cellNumber": "09121234567",
                        "amount": 12_500,
                        "returnURL": CALLBACK,
                        "merchantNumber": "2200087",
                    },
                    "ServiceName": "CPG/Security/Token/RequestToken",
                })
            );
            assert_eq!(
                bodies[1]["InputValue"]["amount"], 12_500,
                "tomans become rials"
            );
            http.assert_sent(|request| {
                request.url() == DEFAULT_API_URL
                    && request.header("content-type") == Some("application/json")
            });
        })
        .await;
    }

    #[tokio::test]
    async fn the_return_url_carries_the_payment_id_in_its_path_and_the_mobile_is_sent_as_given() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "*/ConsumerExternalWebapiWrapper",
                client::response().json(token_answer()),
            );
            let query = Invoice::new()
                .amount(Money::from_minor(10_000, Currency::Irr))
                .detail("phone", "09120000000")
                .detail("mobile", "09991112222")
                .callback_url(
                    "https://shop.test/payment/callback?driver=nopay&uuid=11111111-2222-3333-4444-555555555555",
                )
                .transaction_id("order-1");
            Driver::purchase(&nopay(), &query).await.unwrap();

            let body = http.sent()[0].json::<Value>().unwrap();
            assert_eq!(
                body["InputValue"]["returnURL"],
                "https://shop.test/payment/callback/11111111-2222-3333-4444-555555555555"
            );
            assert_eq!(
                body["InputValue"]["cellNumber"], "09120000000",
                "the first mobile detail is sent as it is"
            );

            let by_reference = Invoice::new()
                .amount(Money::from_minor(10_000, Currency::Irr))
                .detail("phone", "09120000000")
                .transaction_id("order-uuid-1");
            Driver::purchase(&nopay(), &by_reference).await.unwrap();
            assert_eq!(
                http.sent()[1].json::<Value>().unwrap()["InputValue"]["returnURL"],
                "https://shop.test/callback/order-uuid-1"
            );
        })
        .await;

        assert_eq!(
            return_url(&Invoice::new(), "https://shop.test/payment/callback"),
            "https://shop.test/payment/callback"
        );
    }

    #[tokio::test]
    async fn a_purchase_the_bank_refuses_or_cant_reach_is_not_uncertain() {
        with_env(vars(), || async {
            let http = client::fake()
                .with("*/ConsumerExternalWebapiWrapper", client::failed_connection());
            let down = Driver::purchase(&nopay(), &invoice(Currency::Irr, 12_500)).await.unwrap_err();
            assert_eq!(down.kind(), ErrorKind::Transient);
            drop(http);

            let http = client::fake().with("*/ConsumerExternalWebapiWrapper", client::response().status(401));
            let unauthorized = Driver::purchase(&nopay(), &invoice(Currency::Irr, 12_500)).await.unwrap_err();
            assert_eq!(unauthorized.kind(), ErrorKind::AuthFailed);
            drop(http);

            let http = client::fake().with("*/ConsumerExternalWebapiWrapper", client::response().json(json!({
                "Result": { "HasErrors": true, "notification": { "Errors": [{ "code": "E-7", "message": "no credit for this mobile" }] } }
            })));
            let refused = Driver::purchase(&nopay(), &invoice(Currency::Irr, 12_500)).await.unwrap_err();
            assert_eq!(refused.kind(), ErrorKind::Refused);
            assert_eq!(refused.provider_code(), Some("E-7"));
            assert_eq!(refused.message(), "no credit for this mobile");
            drop(http);

            let http = client::fake().with("*/ConsumerExternalWebapiWrapper", client::response().json(json!({
                "Result": { "entity": { "Token": "tok-1", "RedirectURL": "javascript:alert(1)" } }
            })));
            let unsafe_url = Driver::purchase(&nopay(), &invoice(Currency::Irr, 12_500)).await.unwrap_err();
            assert_eq!(unsafe_url.kind(), ErrorKind::Validation);
            assert_eq!(unsafe_url.stage(), Stage::Purchase);
            drop(http);

            let http = client::fake().with("*/ConsumerExternalWebapiWrapper", client::response().json(token_answer()));
            let no_mobile = Driver::purchase(&nopay(), &Invoice::new().amount(Money::from_minor(12_500, Currency::Irr))).await.unwrap_err();
            assert_eq!(no_mobile.kind(), ErrorKind::Validation);
            http.assert_nothing_sent();
        })
        .await;
    }

    #[tokio::test]
    async fn an_approved_payment_with_the_right_amount_gives_a_receipt() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "*/ConsumerExternalWebapiWrapper",
                client::response().json(approved_answer(12_500)),
            );
            let driver = nopay();
            let request = VerifyRequest::new("tok-1", Callback::from_query("tv=tok-1"))
                .expect(Money::from_minor(12_500, Currency::Irr));

            let receipt = Driver::verify(&driver, &request).await.unwrap();

            assert_eq!(receipt.transaction_id, "tok-1");
            assert_eq!(receipt.reference_id.as_deref(), Some("RN-1"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(12_500, Currency::Irr))
            );
            assert_eq!(receipt.get_detail("token"), Some(&json!("tok-1")));
            assert_eq!(receipt.get_detail("isApproved"), Some(&json!(true)));
            assert_eq!(receipt.get_detail("amount"), Some(&json!(12_500)));
            assert_eq!(receipt.get_detail("orderId"), Some(&json!(41)));

            http.assert_sent(|request| {
                request.url() == DEFAULT_API_URL
                    && request.json::<Value>().unwrap()
                        == json!({
                            "InputValue": {
                                "serviceUserName": "svc-user",
                                "servicePassword": SEALED_PASSWORD,
                                "token": "tok-1",
                            },
                            "ServiceName": "BNPL/Financial/CPG/VerifyTransaction",
                        })
            });

            let toman = VerifyRequest::new("tok-1", Callback::from_query("tv=tok-1"))
                .with_invoice(Invoice::new().amount(Money::from_minor(1_250, Currency::Irt)));
            assert!(Driver::verify(&driver, &toman).await.is_ok());
        })
        .await;

        with_env(vars(), || async {
            let http = client::fake().with(
                "*/ConsumerExternalWebapiWrapper",
                client::response().json(approved_answer(10_000)),
            );
            let request = VerifyRequest::new("tok-1", Callback::new())
                .expect(Money::from_minor(12_500, Currency::Irr));
            let mismatch = Driver::verify(&nopay(), &request).await.unwrap_err();
            assert_eq!(mismatch.kind(), ErrorKind::AmountMismatch);
            assert_eq!(mismatch.transaction_id(), Some("tok-1"));
            drop(http);

            let _http = client::fake().with(
                "*/ConsumerExternalWebapiWrapper",
                client::response().json(json!({
                    "Result": { "entity": { "IsApproved": true, "RefNumber": "RN-1" } }
                })),
            );
            let request = VerifyRequest::new("tok-1", Callback::new());
            let without_amount = Driver::verify(&nopay(), &request).await.unwrap();
            assert_eq!(
                without_amount.amount, None,
                "a gateway that reports no amount isn't second-guessed"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_payment_the_bank_didnt_approve_is_refused_and_a_lost_answer_is_unknown() {
        with_env(vars(), || async {
            let http = client::fake().with("*/ConsumerExternalWebapiWrapper", client::response().json(json!({
                "Result": { "entity": { "IsApproved": false } }
            })));
            let request = VerifyRequest::new("tok-1", Callback::from_query("tv=tok-1"));
            let refused = Driver::verify(&nopay(), &request).await.unwrap_err();
            assert_eq!(refused.kind(), ErrorKind::Refused);
            assert_eq!(refused.transaction_id(), Some("tok-1"));
            drop(http);

            let http = client::fake().with("*/ConsumerExternalWebapiWrapper", client::response().json(json!({
                "Notification": { "HasErrors": true, "Errors": [{ "Code": "E-9", "Message": "token unknown" }] }
            })));
            let error = Driver::verify(&nopay(), &request).await.unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Refused);
            assert_eq!(error.provider_code(), Some("E-9"));
            assert_eq!(error.message(), "token unknown");
            drop(http);

            let http = client::fake().with("*/ConsumerExternalWebapiWrapper", client::response().json(json!({
                "Result": { "entity": { "IsApproved": "true" } }
            })));
            let no_reference = Driver::verify(&nopay(), &request).await.unwrap_err();
            assert_eq!(no_reference.kind(), ErrorKind::Refused);
            drop(http);

            let http = client::fake().with("*/ConsumerExternalWebapiWrapper", client::response().status(500));
            let unknown = Driver::verify(&nopay(), &request).await.unwrap_err();
            assert_eq!(unknown.kind(), ErrorKind::Uncertain);
            assert_eq!(unknown.transaction_id(), Some("tok-1"));
            drop(http);

            let http = client::fake().with("*/ConsumerExternalWebapiWrapper", client::failed_connection());
            let unknown = Driver::verify(&nopay(), &request).await.unwrap_err();
            assert_eq!(unknown.kind(), ErrorKind::Uncertain);
            drop(http);

            let http = client::fake().with("*/ConsumerExternalWebapiWrapper", client::response().json(approved_answer(12_500)));
            let cancelled = Driver::verify(&nopay(), &VerifyRequest::new("tok-1", Callback::from_query("tv=tok-1&cancel=true"))).await.unwrap_err();
            assert!(cancelled.is_user_cancelled());
            http.assert_nothing_sent();
        })
        .await;
    }

    #[tokio::test]
    async fn a_lowercase_result_and_entity_are_read_and_a_fractional_amount_is_truncated() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "*/ConsumerExternalWebapiWrapper",
                client::response().json(json!({
                    "result": { "entity": {
                        "isApproved": true,
                        "amount": 12_500.9,
                        "refNumber": "RN-2",
                        "orderID": 42
                    } }
                })),
            );
            let request = VerifyRequest::new("tok-1", Callback::from_query("tv=tok-1"))
                .expect(Money::from_minor(12_500, Currency::Irr));

            let receipt = Driver::verify(&nopay(), &request).await.unwrap();

            assert_eq!(receipt.reference_id.as_deref(), Some("RN-2"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(12_500, Currency::Irr))
            );
            assert_eq!(receipt.get_detail("orderId"), Some(&json!(42)));
            assert_eq!(receipt.get_detail("amount"), Some(&json!(12_500)));
            assert_eq!(
                http.sent()[0].json::<Value>().unwrap()["InputValue"]["token"],
                "tok-1"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_and_the_settings_are_read_or_refused() {
        with_env(vars(), || async {
            let driver = nopay();

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_query("tv=tok-1"))
                    .unwrap(),
                "tok-1"
            );
            let missing = driver.extract_transaction_id(&Callback::new()).unwrap_err();
            assert_eq!(missing.kind(), ErrorKind::Validation);
            assert_eq!(missing.stage(), Stage::Callback);
            assert_eq!(missing.gateway(), Some("nopay"));

            let printed = format!("{driver:?}");
            assert!(printed.contains("api_url"));
            assert!(!printed.contains("s3cret-pass"), "{printed}");
            assert!(!driver.supports(Capability::Status));
        })
        .await;

        for (unset, variable) in [
            ("MULTIPAY_NOPAY_USERNAME", USERNAME_VAR),
            ("MULTIPAY_NOPAY_PASSWORD", PASSWORD_VAR),
            ("MULTIPAY_NOPAY_MERCHANT_NUMBER", MERCHANT_VAR),
            ("MULTIPAY_NOPAY_PRIVATE_KEY", PRIVATE_KEY_VAR),
            ("MULTIPAY_NOPAY_PUBLIC_KEY", PUBLIC_KEY_VAR),
            ("MULTIPAY_NOPAY_CALLBACK_URL", CALLBACK_VAR),
            ("MULTIPAY_NOPAY_API_URL", API_URL_VAR),
        ] {
            let mut vars = vars();
            if unset == "MULTIPAY_NOPAY_API_URL" {
                vars.push(("MULTIPAY_NOPAY_API_URL", "bmicc.ir"));
            } else {
                vars.retain(|(name, _)| *name != unset);
            }
            with_env(vars, || async {
                let error = Nopay::new(
                    laravel::config().section::<NopayConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config);
                assert!(error.message().contains(variable), "{}", error.message());
                assert_eq!(error.gateway(), Some("nopay"));
            })
            .await;
        }

        let mut short_key = vars();
        short_key.retain(|(name, _)| *name != "MULTIPAY_NOPAY_PRIVATE_KEY");
        short_key.push(("MULTIPAY_NOPAY_PRIVATE_KEY", "MDEyMzQ1Njc4OWFiY2Q="));
        with_env(short_key, || async {
            let error = Nopay::new(
                laravel::config().section::<NopayConfig>().clone(),
                &settings(),
            )
            .unwrap_err();
            assert!(error.message().contains(PRIVATE_KEY_VAR));
        })
        .await;
    }
}
