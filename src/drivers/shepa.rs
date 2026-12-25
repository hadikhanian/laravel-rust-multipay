//! The `shepa` gateway driver: Shepa's merchant API v1.
//!
//! It ports what Shetabit Multipay's `Shepa` driver does: a token asked for in rials under the
//! merchant's API key, a payment page the gateway's token opens, and a server-side verify by
//! the same token, which the gateway answers with a reference, the amount and the buyer's card.
//! An answer that carries an `error` or `errors`, or says `success` is false, is a refusal, and
//! a callback whose `status` isn't `success` means the buyer gave up. The sandbox flag switches
//! every address to Shepa's sandbox.
//!
//! A payment's id is the gateway's token.

use std::fmt;
use std::time::Duration;

use laravel::http::client;
use serde_json::{Value, json};

use crate::Settings;
use crate::config::ShepaConfig;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::money::Money;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// The live gateway's addresses, which the sandbox's replace when configured.
const API: &str = "https://merchant.shepa.com";
const SANDBOX_API: &str = "https://sandbox.shepa.com";

/// Shepa's payment gateway.
pub struct Shepa {
    config: ShepaConfig,
    timeout: Duration,
}

impl Shepa {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "shepa";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails when the API key or the callback address is missing, naming the variable that
    /// should hold it.
    pub fn new(config: ShepaConfig, settings: &Settings) -> Result<Self> {
        if config.merchant_id.as_deref().is_none_or(str::is_empty) {
            return Err(Error::config(
                "`MULTIPAY_SHEPA_MERCHANT_ID` is unset, so the gateway can't tell the \
                 merchant apart",
            )
            .with_gateway(Self::NAME));
        }
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_SHEPA_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The merchant's API key every request is signed with.
    fn merchant(&self) -> &str {
        self.config.merchant_id.as_deref().unwrap_or_default()
    }

    /// Where the gateway is asked for a token, opened for payment and asked to confirm, on the
    /// host the sandbox flag picked.
    fn addresses(&self) -> (&'static str, String, String) {
        let host = if self.sandbox() { SANDBOX_API } else { API };
        (
            host,
            format!("{host}/api/v1/token"),
            format!("{host}/api/v1/verify"),
        )
    }

    fn sandbox(&self) -> bool {
        self.config.sandbox.unwrap_or(false)
    }

    /// What a payment asks for in rials: the invoice's amount, or the amount the application
    /// expects to be paid.
    ///
    /// # Errors
    ///
    /// Fails when neither is known.
    fn amount(invoice: Option<&Invoice>, expected: Option<Money>) -> Result<i64> {
        match (invoice, expected) {
            (Some(invoice), _) => Ok(invoice.check()?.to_rial()?.minor()),
            (None, Some(expected)) => Ok(expected.to_rial()?.minor()),
            (None, None) => Err(Error::validation(
                Stage::Verify,
                "the payment's amount isn't known: pass the invoice or the expected amount",
            )),
        }
    }

    /// Send a request and read the gateway's answer, refusing one that carries an error.
    async fn send(
        &self,
        stage: Stage,
        stakes: Stakes,
        request: client::PendingRequest,
    ) -> Result<Value> {
        support::json_request(Self::NAME, stage, stakes, request)
            .await
            .and_then(|answer| accepted(Self::NAME, stage, &answer))
    }

    /// A request to the gateway, before its body is set.
    fn post(&self, url: &str) -> client::PendingRequest {
        http::client()
            .post(url)
            .header("Accept", "application/json")
            .timeout(self.timeout)
    }
}

impl Driver for Shepa {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("token")
            .filter(|token| !token.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `token`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_SHEPA_CALLBACK_URL",
            )?;
            let (host, purchase, _) = self.addresses();
            let amount = Self::amount(Some(invoice), None)?.to_string();
            // The buyer's mobile, email and card go only where the invoice has them.
            let mut form = vec![
                ("api".to_owned(), self.merchant().to_owned()),
                ("amount".to_owned(), amount),
                ("callback".to_owned(), callback.to_owned()),
            ];
            for (name, value) in [
                ("mobile", text_detail(invoice, &["mobile"])),
                ("email", text_detail(invoice, &["email"])),
                ("cardnumber", text_detail(invoice, &["cardnumber"])),
                ("description", text_detail(invoice, &["description"])),
            ] {
                if let Some(value) = value {
                    form.push((name.to_owned(), value));
                }
            }
            let answer = self
                .send(
                    Stage::Purchase,
                    Stakes::MovesNothing,
                    self.post(&purchase).form(form),
                )
                .await?;
            let result = support::field(&answer, &["result"]);
            let token = result
                .and_then(|result| support::text_of(result, &["token"]))
                .map(|token| token.trim().to_owned())
                .filter(|token| !token.is_empty())
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Transient,
                        Stage::Purchase,
                        "the gateway's answer names no token",
                    )
                    .with_gateway(Self::NAME)
                })?;
            // The gateway names the payment page, and the address built from the token stands
            // in when an answer leaves it out.
            let page = result
                .and_then(|result| support::text_of(result, &["url"]))
                .map(|url| url.trim().to_owned())
                .filter(|url| !url.is_empty())
                .unwrap_or_else(|| format!("{host}/v1/{token}"));

            Ok(PurchaseResult {
                action: PaymentAction::Redirect(page),
                transaction_id: token,
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let stored = request.transaction_id.trim();
            let callback_token = request
                .callback
                .get("token")
                .map(str::trim)
                .filter(|token| !token.is_empty());
            let token = if stored.is_empty() {
                callback_token.unwrap_or_default()
            } else {
                stored
            };
            // The gateway says how the payment went when it returns the buyer; anything but
            // `success`, a missing status included, is the buyer giving up, as in the PHP driver.
            if !request
                .callback
                .get("status")
                .is_some_and(|status| status.trim() == "success")
            {
                return Err(cancelled(token));
            }
            if token.is_empty() {
                return Err(
                    Error::validation(Stage::Callback, "the callback names no `token`")
                        .with_gateway(Self::NAME),
                );
            }
            if let Some(callback_token) = callback_token
                && !stored.is_empty()
                && callback_token != stored
            {
                return Err(Error::validation(
                    Stage::Callback,
                    "the callback names another payment than the one being confirmed",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(stored));
            }
            let (_, _, verify) = self.addresses();
            let answer = self
                .send(
                    Stage::Verify,
                    Stakes::MovesMoney,
                    self.post(&verify).json(json!({
                        "api": self.merchant(),
                        "token": token,
                        "amount": Self::amount(request.invoice.as_ref(), request.expected_amount)?,
                    })),
                )
                .await
                .map_err(|error| error.with_transaction_id(token))?;
            let result = support::field(&answer, &["result"]);

            let mut receipt = Receipt::new(token);
            receipt.reference_id = result
                .and_then(|result| support::text_of(result, &["refid"]))
                .filter(|id| !id.trim().is_empty())
                .map(|id| id.into_owned());
            receipt.amount = support::paid(
                Self::NAME,
                request,
                result.and_then(|result| support::integer_of(result, &["amount"])),
            )?;
            receipt.card_pan_masked = result
                .and_then(|result| support::text_of(result, &["card_pan"]))
                .filter(|pan| !pan.trim().is_empty())
                .map(|pan| pan.into_owned());
            receipt.paid_at = result
                .and_then(|result| support::text_of(result, &["date"]))
                .filter(|date| !date.trim().is_empty())
                .map(|date| date.into_owned());
            if let Some(transaction) =
                result.and_then(|result| support::field(result, &["transaction_id"]))
            {
                receipt
                    .details
                    .insert("transaction_id".to_owned(), transaction.clone());
            }

            Ok(receipt)
        })
    }
}

impl fmt::Debug for Shepa {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Shepa")
            .field("callback_url", &self.config.callback_url)
            .field("sandbox", &self.sandbox())
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

/// Text of an invoice detail, trimmed.
fn text_detail(invoice: &Invoice, names: &[&str]) -> Option<String> {
    support::detail(invoice, names)
        .and_then(support::text)
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// Refuse an answer that carries an `error` or `errors` or says `success` is false, as the
/// gateway documents and the PHP driver checks the error fields.
fn accepted(gateway: &str, stage: Stage, answer: &Value) -> Result<Value> {
    let refused = support::field(answer, &["error"])
        .filter(|value| non_empty(value))
        .or_else(|| support::field(answer, &["errors"]).filter(|value| non_empty(value)))
        .and_then(messages);
    if let Some(message) = refused {
        return Err(
            Error::new(ErrorKind::Refused, stage, http::summarize(&message)).with_gateway(gateway),
        );
    }
    if support::flag_of(answer, &["success"]).is_some_and(|success| !success) {
        return Err(
            Error::new(ErrorKind::Refused, stage, "the gateway refused the request")
                .with_gateway(gateway),
        );
    }

    Ok(answer.clone())
}

/// Whether a value says anything, as PHP's `empty()` sees it.
fn non_empty(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::String(text) => !matches!(text.trim(), "" | "0"),
        Value::Number(number) => number.as_f64().is_some_and(|number| number.abs() > 0.0),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}

/// What an error field says: a message, or the messages of a list or map joined by commas.
fn messages(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.trim().to_owned()).filter(|text| !text.is_empty()),
        Value::Array(items) => joined(items.iter().map(messages)),
        Value::Object(fields) => joined(fields.values().map(messages)),
        _ => None,
    }
}

/// The messages of a list or map, joined by commas.
fn joined(items: impl Iterator<Item = Option<String>>) -> Option<String> {
    items
        .flatten()
        .reduce(|left, right| format!("{left}, {right}"))
}

/// What the buyer sees when they give up.
fn cancelled(transaction_id: &str) -> Error {
    Error::new(
        ErrorKind::UserCancelled,
        Stage::Verify,
        "the buyer left the gateway without paying",
    )
    .with_gateway(Shepa::NAME)
    .with_transaction_id(transaction_id)
}

#[cfg(test)]
mod tests {
    use laravel::http::client::{self, Request};

    use super::*;
    use crate::drivers::testing::{settings, with_env};
    use crate::money::{Currency, Money};

    fn vars(sandbox: bool) -> Vec<(String, String)> {
        [
            ("MULTIPAY_SHEPA_MERCHANT_ID", "merchant-1"),
            ("MULTIPAY_SHEPA_CALLBACK_URL", "https://shop.test/callback"),
        ]
        .into_iter()
        .chain(sandbox.then_some(("MULTIPAY_SHEPA_SANDBOX", "true")))
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
    }

    async fn driver() -> Shepa {
        Shepa::new(
            laravel::config().section::<ShepaConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(10_000, Currency::Irt))
            .transaction_id("order-1")
            .detail("mobile", "09120000000")
            .detail("description", "An order")
    }

    fn verify_request() -> VerifyRequest {
        VerifyRequest::new(
            "token-1",
            Callback::from_pairs([("token", "token-1"), ("status", "success")]),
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

    #[tokio::test]
    async fn a_purchase_asks_for_a_token_in_rials_and_opens_the_page_by_it() {
        with_env(vars(false), || async {
            let http = client::fake().with(
                "merchant.shepa.com/api/v1/token",
                client::response().json(json!({ "result": { "token": "token-1" } })),
            );
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "token-1");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect("https://merchant.shepa.com/v1/token-1".to_owned())
            );
            // The form carries the amount in rials, read back as the text it was sent as.
            http.assert_sent(|request: &Request| {
                request.url() == "https://merchant.shepa.com/api/v1/token"
                    && request.method() == "POST"
                    && request.data()
                        == json!({
                            "api": "merchant-1",
                            "amount": "100000",
                            "callback": "https://shop.test/callback",
                            "mobile": "09120000000",
                            "description": "An order",
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn the_gateway_names_the_payment_page_when_it_answers_with_one() {
        with_env(vars(false), || async {
            let _http = client::fake().with(
                "merchant.shepa.com/api/v1/token",
                client::response().json(json!({
                    "success": "True",
                    "result": {
                        "token": "token-1",
                        "url": "https://pay.shepa.test/gateway/token-1"
                    }
                })),
            );
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(
                purchase.action,
                PaymentAction::Redirect("https://pay.shepa.test/gateway/token-1".to_owned())
            );
        })
        .await;
    }

    #[tokio::test]
    async fn the_sandbox_switches_every_address() {
        with_env(vars(true), || async {
            let http = client::fake().with(
                "sandbox.shepa.com/api/v1/token",
                client::response().json(json!({ "result": { "token": "token-1" } })),
            );
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(
                purchase.action,
                PaymentAction::Redirect("https://sandbox.shepa.com/v1/token-1".to_owned())
            );
            http.assert_sent(|request: &Request| {
                request.url() == "https://sandbox.shepa.com/api/v1/token"
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_verified_payment_reports_its_reference_card_and_amount() {
        with_env(vars(false), || async {
            let http = client::fake().with(
                "merchant.shepa.com/api/v1/verify",
                client::response().json(json!({
                    "result": {
                        "refid": "ref-1",
                        "transaction_id": 501,
                        "amount": 100_000,
                        "card_pan": "5022-29**",
                        "date": "2026-01-01 10:00:00"
                    }
                })),
            );
            let receipt = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap();

            assert_eq!(receipt.transaction_id, "token-1");
            assert_eq!(receipt.reference_id.as_deref(), Some("ref-1"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(100_000, Currency::Irr))
            );
            assert_eq!(receipt.card_pan_masked.as_deref(), Some("5022-29**"));
            assert_eq!(receipt.paid_at.as_deref(), Some("2026-01-01 10:00:00"));
            assert_eq!(
                receipt.get_detail("transaction_id"),
                Some(&Value::from(501))
            );
            http.assert_sent(|request: &Request| {
                request.url() == "https://merchant.shepa.com/api/v1/verify"
                    && request.header("content-type") == Some("application/json")
                    && request.json::<Value>().unwrap()
                        == json!({ "api": "merchant-1", "token": "token-1", "amount": 100_000 })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_refusal_is_reported_with_the_gateway_message() {
        with_env(vars(false), || async {
            let _http = client::fake().with(
                "merchant.shepa.com/api/v1/*",
                client::response().json(json!({ "error": "merchant is invalid" })),
            );
            let error = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Refused, "{error}");
            assert_eq!(error.stage(), Stage::Purchase);

            let _http = client::fake().with(
                "merchant.shepa.com/api/v1/*",
                client::response()
                    .status(401)
                    .json(json!({ "errors": ["amount is invalid", "token is invalid"] })),
            );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AuthFailed, "{error}");
            assert_eq!(error.transaction_id(), Some("token-1"));

            let _http = client::fake().with(
                "merchant.shepa.com/api/v1/*",
                client::response().json(json!({ "errors": ["token is invalid"] })),
            );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Refused, "{error}");
            assert!(error.message().contains("token is invalid"), "{error}");
            assert_eq!(error.transaction_id(), Some("token-1"));

            let _http = client::fake().with(
                "merchant.shepa.com/api/v1/*",
                client::response().json(json!({ "success": "false" })),
            );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Refused, "{error}");
        })
        .await;
    }

    #[tokio::test]
    async fn a_buyer_the_gateway_didnt_say_succeeded_gave_up() {
        with_env(vars(false), || async {
            let error = Driver::verify(
                &driver().await,
                &VerifyRequest::new(
                    "token-1",
                    Callback::from_pairs([("token", "token-1"), ("status", "failed")]),
                ),
            )
            .await
            .unwrap_err();
            assert!(error.is_user_cancelled());
            assert_eq!(error.transaction_id(), Some("token-1"));
            assert_eq!(error.stage(), Stage::Verify);

            // A callback without the gateway's word counts the same.
            let error = Driver::verify(
                &driver().await,
                &VerifyRequest::new("token-1", Callback::from_pairs([("token", "token-1")])),
            )
            .await
            .unwrap_err();
            assert!(error.is_user_cancelled());
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_verify_answer_is_uncertain_and_a_lost_purchase_is_transient() {
        with_env(vars(false), || async {
            for answer in outage() {
                let _http = client::fake().with("merchant.shepa.com/*", answer);
                let error = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();
                assert!(error.is_uncertain(), "{error}");
                assert_eq!(error.transaction_id(), Some("token-1"));
            }
            for answer in outage() {
                let _http = client::fake().with("merchant.shepa.com/*", answer);
                let error = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Transient, "{error}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_paid_amount_that_differs_from_the_invoice_is_refused() {
        with_env(vars(false), || async {
            let _http = client::fake().with(
                "merchant.shepa.com/api/v1/verify",
                client::response().json(json!({ "result": { "refid": "ref-1", "amount": 1 } })),
            );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_names_the_payment_by_its_token() {
        with_env(vars(false), || async {
            let driver = driver().await;

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("Token", "t-1")]))
                    .unwrap(),
                "t-1"
            );
            let error = driver.extract_transaction_id(&Callback::new()).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);

            // A callback's token stands in when the application saved no transaction id.
            let http = client::fake().with(
                "merchant.shepa.com/api/v1/verify",
                client::response().json(json!({
                    "result": { "refid": "ref-1", "amount": 100_000 }
                })),
            );
            let request = VerifyRequest::new(
                "",
                Callback::from_pairs([("token", "token-9"), ("status", "success")]),
            )
            .with_invoice(invoice());
            let receipt = Driver::verify(&driver, &request).await.unwrap();
            assert_eq!(receipt.transaction_id, "token-9");
            http.assert_sent(|request: &Request| {
                request.json::<Value>().unwrap()["token"] == json!("token-9")
            });

            let error = Driver::verify(
                &driver,
                &VerifyRequest::new("", Callback::from_pairs([("status", "success")]))
                    .with_invoice(invoice()),
            )
            .await
            .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);

            let error = Driver::verify(
                &driver,
                &VerifyRequest::new(
                    "token-1",
                    Callback::from_pairs([("token", "token-2"), ("status", "success")]),
                )
                .with_invoice(invoice()),
            )
            .await
            .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);
            assert_eq!(error.transaction_id(), Some("token-1"));
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_setting_is_named() {
        let names = ["MULTIPAY_SHEPA_MERCHANT_ID", "MULTIPAY_SHEPA_CALLBACK_URL"];
        for missing in names {
            let vars: Vec<(String, String)> = vars(false)
                .into_iter()
                .filter(|(name, _)| name != missing)
                .collect();
            with_env(vars, || async {
                let error = Shepa::new(
                    laravel::config().section::<ShepaConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{missing}");
                assert!(error.message().contains(missing), "{error}");
                assert_eq!(error.gateway(), Some("shepa"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn debug_never_shows_the_merchant_code() {
        with_env(vars(false), || async {
            assert!(!format!("{:?}", driver().await).contains("merchant-1"));
        })
        .await;
    }

    #[test]
    fn an_error_is_read_from_any_shape_the_gateway_writes() {
        assert_eq!(messages(&json!("bad")), Some("bad".to_owned()));
        assert_eq!(
            messages(&json!({ "amount": ["too small"], "api": "wrong" })),
            Some("too small, wrong".to_owned())
        );
        assert_eq!(messages(&json!([])), None);
        assert!(!non_empty(&json!("0")));
        assert!(!non_empty(&json!(false)));
        assert!(!non_empty(&json!(0.0)));
        assert!(!non_empty(&json!({})));
        assert!(non_empty(&json!({ "a": 1 })));
        assert!(
            accepted(
                "shepa",
                Stage::Purchase,
                &json!({ "error": {}, "errors": ["amount is invalid"] })
            )
            .unwrap_err()
            .message()
            .contains("amount is invalid")
        );
    }
}
