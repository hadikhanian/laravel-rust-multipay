//! The `etebarino` gateway driver: Etebarino's credit payment gateway.
//!
//! It ports what Shetabit Multipay's `Etebarino` driver does: a payment is asked for at
//! `request-payment` under the terminal's code, user and password and the merchant's code,
//! numbered by a numeric id derived from the invoice's own id; the answer is the token, which
//! the browser carries to the gateway page in the query; and `verify-payment` confirms it by
//! the reference the callback carries. The PHP driver reads nothing from the verify answer but
//! its status, so neither does this one. Amounts travel in `paymentItems`, as the invoice's
//! own detail describes them, so no amount is converted here.
//!
//! A payment's id is the gateway's token; the callback names the payment by its
//! `referenceCode`.

use std::fmt;
use std::time::Duration;

use laravel::http::client::Response;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::Settings;
use crate::config::EtebarinoConfig;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::secret::Secret;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// Where a payment is asked for, as the PHP config's `apiPurchaseUrl` names it.
const PURCHASE_URL: &str = "https://api.etebarino.com/public/merchant/request-payment";

/// Where a payment is confirmed, as the PHP config's `apiVerificationUrl` names it.
const VERIFY_URL: &str = "https://api.etebarino.com/public/merchant/verify-payment";

/// The page the buyer pays on, as the PHP config's `apiPaymentUrl` names it.
const PAY_URL: &str = "https://panel.etebarino.com/gateway/public/ipg";

/// The Etebarino payment gateway.
pub struct Etebarino {
    config: EtebarinoConfig,
    timeout: Duration,
}

impl Etebarino {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "etebarino";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails when a credential or the callback address is missing, naming the variable that
    /// should hold it.
    pub fn new(config: EtebarinoConfig, settings: &Settings) -> Result<Self> {
        for (value, variable) in [
            (&config.merchant_id, "MULTIPAY_ETEBARINO_MERCHANT_ID"),
            (&config.terminal_id, "MULTIPAY_ETEBARINO_TERMINAL_ID"),
            (&config.username, "MULTIPAY_ETEBARINO_USERNAME"),
        ] {
            if value.as_deref().is_none_or(|value| value.trim().is_empty()) {
                return Err(missing(variable));
            }
        }
        if config.password.as_ref().is_none_or(Secret::is_empty) {
            return Err(missing("MULTIPAY_ETEBARINO_PASSWORD"));
        }
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_ETEBARINO_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The credentials every call carries, as the gateway names them.
    fn credentials(&self) -> Value {
        json!({
            "terminalCode": self.config.terminal_id.as_deref().unwrap_or(""),
            "terminalUser": self.config.username.as_deref().unwrap_or(""),
            "merchantCode": self.config.merchant_id.as_deref().unwrap_or(""),
            "terminalPass": self.config.password.as_ref().map_or("", Secret::expose),
        })
    }

    /// Send a JSON call and let the gateway's status decide, as the PHP driver does.
    async fn send(
        &self,
        stage: Stage,
        stakes: Stakes,
        url: &str,
        body: &Value,
    ) -> Result<Response> {
        let request = http::client().post(url).json(body).timeout(self.timeout);

        support::send(Self::NAME, stage, stakes, request).await
    }
}

impl Driver for Etebarino {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("referenceCode")
            .map(str::trim)
            .filter(|reference| !reference.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `referenceCode`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            invoice.check()?;
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_ETEBARINO_CALLBACK_URL",
            )?;
            let reference = invoice
                .transaction_id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let mut body = self.credentials();
            body["merchantRefCode"] = json!(numeric_id(&reference));
            body["description"] = support::detail(invoice, &["description"])
                .cloned()
                .unwrap_or(Value::Null);
            body["returnUrl"] = json!(callback);
            body["paymentItems"] = support::detail(invoice, &["paymentItems"])
                .or_else(|| support::detail(invoice, &["items"]))
                .cloned()
                .unwrap_or(json!([]));
            let response = self
                .send(Stage::Purchase, Stakes::MovesNothing, PURCHASE_URL, &body)
                .await?;
            let token = token_of(&response);
            if token.is_empty() {
                return Err(Error::new(
                    ErrorKind::Transient,
                    Stage::Purchase,
                    "the gateway's answer names no token",
                )
                .with_gateway(Self::NAME));
            }
            let page = http::url_with_query(PAY_URL, &[("token", &token)])
                .map_err(|error| error.with_gateway(Self::NAME))?;

            Ok(PurchaseResult {
                transaction_id: token,
                action: PaymentAction::Redirect(page),
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let transaction_id = request.transaction_id.as_str();
            if let Some(result) = request
                .callback
                .get("result")
                .map(str::trim)
                .filter(|result| !result.is_empty())
            {
                if result.eq_ignore_ascii_case("canceled_by_user") {
                    return Err(cancelled(transaction_id));
                }
                if !result.eq_ignore_ascii_case("ok") {
                    return Err(Error::new(
                        ErrorKind::Refused,
                        Stage::Verify,
                        format!(
                            "the gateway says the payment failed: {}",
                            http::summarize(result)
                        ),
                    )
                    .with_gateway(Self::NAME)
                    .with_transaction_id(transaction_id));
                }
            }
            let reference = self
                .extract_transaction_id(&request.callback)
                .map_err(|error| error.with_transaction_id(transaction_id))?;
            let expected = request
                .invoice
                .as_ref()
                .and_then(|invoice| invoice.transaction_id.as_deref())
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(numeric_id);
            let callback_ref = request
                .callback
                .get("merchantRefCode")
                .map(str::trim)
                .filter(|order| !order.is_empty());
            if let (Some(expected), Some(number)) =
                (expected, callback_ref.and_then(callback_number))
                && number != expected
            {
                return Err(Error::validation(
                    Stage::Callback,
                    "the callback names another payment than the one being confirmed",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(transaction_id));
            }
            let merchant_ref = match expected {
                Some(expected) => Value::from(expected),
                None => callback_ref.map(ref_value).unwrap_or(Value::Null),
            };
            let mut body = self.credentials();
            body["merchantRefCode"] = merchant_ref;
            body["referenceCode"] = json!(reference);
            self.send(Stage::Verify, Stakes::MovesMoney, VERIFY_URL, &body)
                .await
                .map_err(|error| error.with_transaction_id(transaction_id))?;

            let mut receipt = Receipt::new(transaction_id);
            receipt.reference_id = Some(reference.clone());
            receipt
                .details
                .insert("referenceNo".to_owned(), json!(reference));

            Ok(receipt)
        })
    }
}

/// The numeric merchant reference of an order id, as PHP's `numericUuid()` makes it: a number
/// of at most 18 digits as it is, and any other id as a 15-digit number derived from its
/// SHA-256 hash.
fn numeric_id(uuid: &str) -> i64 {
    if !uuid.is_empty()
        && uuid.len() <= 18
        && !uuid.starts_with('0')
        && uuid.bytes().all(|byte| byte.is_ascii_digit())
        && let Ok(number) = uuid.parse::<i64>()
    {
        return number;
    }

    let digest = Sha256::digest(uuid.as_bytes());
    let hex = hex::encode(digest);
    let prefix = hex
        .get(..15)
        .and_then(|prefix| u64::from_str_radix(prefix, 16).ok())
        .map_or(0, |prefix| prefix % 900_000_000_000_000);

    100_000_000_000_000 + i64::try_from(prefix).unwrap_or(0)
}

/// The merchant reference echoed in a callback, as a number when it is one.
fn callback_number(text: &str) -> Option<i64> {
    let text = text.trim();
    if let Ok(number) = text.parse::<i64>() {
        return Some(number);
    }

    match serde_json::from_str::<Value>(text) {
        Ok(Value::Number(number)) => number.as_i64(),
        Ok(Value::String(text)) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// A callback's merchant reference as the JSON value to send back.
fn ref_value(text: &str) -> Value {
    callback_number(text).map_or_else(|| Value::String(text.trim().to_owned()), Value::from)
}

/// The token of a purchase answer: the whole body when it is plain text, or the token a JSON
/// answer names.
fn token_of(response: &Response) -> String {
    let bytes = response.bytes();
    match serde_json::from_slice::<Value>(bytes) {
        Ok(Value::String(token)) => token.trim().to_owned(),
        Ok(value @ Value::Object(_)) => support::text_of(&value, &["token"])
            .map(|token| token.trim().to_owned())
            .unwrap_or_default(),
        _ => String::from_utf8_lossy(bytes).trim().to_owned(),
    }
}

/// What the buyer sees when they give up.
fn cancelled(transaction_id: &str) -> Error {
    Error::new(
        ErrorKind::UserCancelled,
        Stage::Verify,
        "the buyer left the gateway without paying",
    )
    .with_gateway(Etebarino::NAME)
    .with_transaction_id(transaction_id)
}

/// A setting that has to be set, or an error naming the variable that should hold it.
fn missing(variable: &str) -> Error {
    Error::config(format!(
        "`{variable}` is unset, so the gateway can't be called"
    ))
    .with_gateway(Etebarino::NAME)
}

impl fmt::Debug for Etebarino {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Etebarino")
            .field("callback_url", &self.config.callback_url)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use laravel::http::client;

    use super::*;
    use crate::drivers::testing::{settings, with_env};
    use crate::money::{Currency, Money};

    const PASSWORD: &str = "pw-s3cr3t-etebarino";

    fn vars() -> Vec<(String, String)> {
        [
            ("MULTIPAY_ETEBARINO_MERCHANT_ID", "m-1"),
            ("MULTIPAY_ETEBARINO_TERMINAL_ID", "t-1"),
            ("MULTIPAY_ETEBARINO_USERNAME", "u-1"),
            ("MULTIPAY_ETEBARINO_PASSWORD", PASSWORD),
            (
                "MULTIPAY_ETEBARINO_CALLBACK_URL",
                "https://shop.test/callback",
            ),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
    }

    async fn driver() -> Etebarino {
        Etebarino::new(
            laravel::config().section::<EtebarinoConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(10_000, Currency::Irt))
            .transaction_id("order-1")
            .detail("description", "A book")
            .detail(
                "items",
                json!([{ "productGroup": 1000, "amount": 100_000, "description": "A book" }]),
            )
    }

    fn verify_request() -> VerifyRequest {
        VerifyRequest::new(
            "tok-1",
            Callback::from_pairs([
                ("referenceCode", "ref-1"),
                ("merchantRefCode", "533768010000024"),
            ]),
        )
        .with_invoice(invoice())
    }

    fn outage() -> Vec<client::FakeHandler> {
        [
            client::FakeHandler::from(client::response().status(500)),
            client::failed_connection(),
        ]
        .into()
    }

    #[test]
    fn numeric_id_matches_phps() {
        assert_eq!(numeric_id("order-1"), 533_768_010_000_024);
        assert_eq!(numeric_id("12345"), 12345);
        assert_eq!(numeric_id("3271625171"), 3_271_625_171);
        assert_eq!(numeric_id("123456789012345678"), 123_456_789_012_345_678);
        assert_eq!(numeric_id(""), 426_827_051_516_353);
        assert_eq!(numeric_id("0123"), 588_714_226_636_704);
    }

    #[tokio::test]
    async fn a_purchase_asks_for_a_token_numbered_by_a_numeric_id() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "https://api.etebarino.com/public/merchant/request-payment",
                client::response().body("tok-1"),
            );
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "tok-1");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect(
                    "https://panel.etebarino.com/gateway/public/ipg?token=tok-1".to_owned()
                )
            );
            http.assert_sent(|request| {
                request.url() == PURCHASE_URL
                    && request
                        .header("content-type")
                        .is_some_and(|kind| kind.starts_with("application/json"))
                    && request.json::<Value>().unwrap()
                        == json!({
                            "terminalCode": "t-1",
                            "terminalUser": "u-1",
                            "merchantCode": "m-1",
                            "terminalPass": PASSWORD,
                            "merchantRefCode": 533_768_010_000_024_i64,
                            "description": "A book",
                            "returnUrl": "https://shop.test/callback",
                            "paymentItems": [{ "productGroup": 1000, "amount": 100_000, "description": "A book" }],
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_token_in_a_json_answer_is_read() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                "https://api.etebarino.com/public/merchant/request-payment",
                client::response().json(json!({ "token": "tok-1" })),
            );
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "tok-1");
        })
        .await;
    }

    #[tokio::test]
    async fn a_verified_payment_reports_its_reference() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "https://api.etebarino.com/public/merchant/verify-payment",
                client::response().json(json!({ "status": "ok" })),
            );
            let receipt = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap();

            assert_eq!(receipt.transaction_id, "tok-1");
            assert_eq!(receipt.reference_id.as_deref(), Some("ref-1"));
            assert_eq!(receipt.get_detail("referenceNo"), Some(&json!("ref-1")));
            assert_eq!(receipt.amount, None);
            // The order reference goes back as the numeric id it was sent as.
            http.assert_sent(|request| {
                request.url() == VERIFY_URL
                    && request.json::<Value>().unwrap()
                        == json!({
                            "terminalCode": "t-1",
                            "terminalUser": "u-1",
                            "merchantCode": "m-1",
                            "terminalPass": PASSWORD,
                            "merchantRefCode": 533_768_010_000_024_i64,
                            "referenceCode": "ref-1",
                        })
            });

            let http = client::fake().with(
                "https://api.etebarino.com/public/merchant/verify-payment",
                client::response().body(""),
            );
            Driver::verify(
                &driver().await,
                &VerifyRequest::new("tok-1", Callback::from_pairs([("referenceCode", "ref-1")])),
            )
            .await
            .unwrap();
            // Without the order reference in the callback or an invoice, PHP's
            // `getDetail('uuid')` is null.
            http.assert_sent(|request| {
                request.json::<Value>().unwrap()["merchantRefCode"] == Value::Null
            });

            let http = client::fake().with(
                "https://api.etebarino.com/public/merchant/verify-payment",
                client::response().json(json!({ "status": "OK" })),
            );
            Driver::verify(
                &driver().await,
                &VerifyRequest::new("tok-1", Callback::from_pairs([("referenceCode", "ref-1")]))
                    .with_invoice(invoice()),
            )
            .await
            .unwrap();
            http.assert_sent(|request| {
                request.json::<Value>().unwrap()["merchantRefCode"]
                    == json!(533_768_010_000_024_i64)
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_canceled_or_failed_callback_is_told_apart() {
        with_env(vars(), || async {
            let http = client::fake();
            let canceled = Driver::verify(
                &driver().await,
                &VerifyRequest::new(
                    "tok-1",
                    Callback::from_pairs([("result", "canceled_by_user")]),
                ),
            )
            .await
            .unwrap_err();
            assert!(canceled.is_user_cancelled(), "{canceled}");
            assert_eq!(canceled.transaction_id(), Some("tok-1"));

            let failed = Driver::verify(
                &driver().await,
                &VerifyRequest::new(
                    "tok-1",
                    Callback::from_pairs([("result", "not_enough_credit")]),
                ),
            )
            .await
            .unwrap_err();
            assert_eq!(failed.kind(), ErrorKind::Refused, "{failed}");
            assert!(failed.message().contains("not_enough_credit"), "{failed}");
            assert_eq!(failed.transaction_id(), Some("tok-1"));
            assert_eq!(
                http.sent().len(),
                0,
                "nothing is verified for a failed payment"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_of_another_order_is_refused_before_verifying() {
        with_env(vars(), || async {
            let http = client::fake();
            let error = Driver::verify(
                &driver().await,
                &VerifyRequest::new(
                    "tok-1",
                    Callback::from_pairs([
                        ("result", "ok"),
                        ("referenceCode", "ref-1"),
                        ("merchantRefCode", "123456"),
                    ]),
                )
                .with_invoice(invoice()),
            )
            .await
            .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation, "{error}");
            assert_eq!(error.stage(), Stage::Callback);
            assert_eq!(error.transaction_id(), Some("tok-1"));
            assert_eq!(
                http.sent().len(),
                0,
                "nothing is verified for another order"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_refused_call_is_reported_at_its_step() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                "https://api.etebarino.com/public/merchant/request-payment",
                client::response()
                    .status(400)
                    .json(json!({ "message": "terminal is closed" })),
            );
            let purchase = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(purchase.kind(), ErrorKind::Refused);
            assert_eq!(purchase.stage(), Stage::Purchase);
            assert!(
                purchase.message().contains("terminal is closed"),
                "{purchase}"
            );

            let _http = client::fake().with(
                "https://api.etebarino.com/public/merchant/verify-payment",
                client::response().status(401).json(json!("bad terminal")),
            );
            let verify = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(verify.kind(), ErrorKind::AuthFailed);
            assert_eq!(verify.transaction_id(), Some("tok-1"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_verify_is_uncertain_and_a_lost_request_is_transient() {
        with_env(vars(), || async {
            for answer in outage() {
                let _http = client::fake().with("https://api.etebarino.com/*", answer);
                let driver = driver().await;
                let verify = Driver::verify(&driver, &verify_request())
                    .await
                    .unwrap_err();
                assert!(verify.is_uncertain(), "{verify}");
                assert_eq!(verify.transaction_id(), Some("tok-1"));

                let purchase = Driver::purchase(&driver, &invoice()).await.unwrap_err();
                assert_eq!(purchase.kind(), ErrorKind::Transient, "{purchase}");
            }

            let _http = client::fake().with(
                "https://api.etebarino.com/public/merchant/request-payment",
                client::response().status(204),
            );
            let silent = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(
                silent.kind(),
                ErrorKind::Transient,
                "an empty answer names no token"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_names_the_payment_by_its_reference() {
        with_env(vars(), || async {
            let driver = driver().await;

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("referenceCode", "ref-1")]))
                    .unwrap(),
                "ref-1"
            );
            let error = driver.extract_transaction_id(&Callback::new()).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);
            assert_eq!(error.gateway(), Some("etebarino"));

            let _http = client::fake().with(
                "https://api.etebarino.com/public/merchant/verify-payment",
                client::response().body(""),
            );
            let unnamed = Driver::verify(&driver, &VerifyRequest::new("tok-1", Callback::new()))
                .await
                .unwrap_err();
            assert_eq!(unnamed.stage(), Stage::Callback);
            assert_eq!(unnamed.transaction_id(), Some("tok-1"));
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_setting_is_named() {
        for missing in [
            "MULTIPAY_ETEBARINO_MERCHANT_ID",
            "MULTIPAY_ETEBARINO_TERMINAL_ID",
            "MULTIPAY_ETEBARINO_USERNAME",
            "MULTIPAY_ETEBARINO_PASSWORD",
            "MULTIPAY_ETEBARINO_CALLBACK_URL",
        ] {
            let vars: Vec<(String, String)> = vars()
                .into_iter()
                .filter(|(name, _)| name != missing)
                .collect();
            with_env(vars, || async {
                let error = Etebarino::new(
                    laravel::config().section::<EtebarinoConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{missing}");
                assert!(error.message().contains(missing), "{error}");
                assert_eq!(error.gateway(), Some("etebarino"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn debug_never_shows_the_password() {
        with_env(vars(), || async {
            let shown = format!("{:?}", driver().await);
            assert!(shown.contains("Etebarino"));
            assert!(!shown.contains(PASSWORD));
        })
        .await;
    }
}
