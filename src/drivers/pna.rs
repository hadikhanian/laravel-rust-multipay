//! The `pna` gateway driver: the Shaparak PNA direct payment page (MHIPG).
//!
//! It ports what Shetabit Multipay's `Pna` driver does: a `NormalSale` that answers with a token,
//! a payment page the browser goes to by that token, and a `confirm` that moves the money and
//! answers with the reference number. Amounts travel in rials, and the corporation's PIN travels
//! in the body of both calls.
//!
//! A payment's id is the gateway's token. The gateway returns the buyer to the callback with the
//! same token and a `status`, which is `0` when they paid; any other status means they backed out.

use std::fmt;
use std::time::Duration;

use serde_json::{Value, json};

use crate::Settings;
use crate::config::PnaConfig;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// Where a sale starts, as the PHP config's `apiNormalSale` names it.
const SALE: &str = "https://pna.shaparak.ir/mhipg/api/Payment/NormalSale";

/// Where a sale is confirmed, as the PHP config's `apiConfirmationUrl` names it.
const CONFIRM: &str = "https://pna.shaparak.ir/mhipg/api/Payment/confirm";

/// The page the buyer pays on, which the token is added to, as `apiPaymentUrl` names it.
const PAY: &str = "https://pna.shaparak.ir/mhui/home/index/";

/// The PNA payment gateway.
pub struct Pna {
    config: PnaConfig,
    timeout: Duration,
}

impl Pna {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "pna";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails when the corporation's PIN or the callback address is missing, naming the variable
    /// that should hold it.
    pub fn new(config: PnaConfig, settings: &Settings) -> Result<Self> {
        if config
            .corporation_pin
            .as_ref()
            .is_none_or(|pin| pin.is_empty())
        {
            return Err(missing("MULTIPAY_PNA_CORPORATION_PIN"));
        }
        crate::config::checked_address(config.callback_url.as_deref(), "MULTIPAY_PNA_CALLBACK_URL")
            .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The corporation's PIN, which every call carries.
    fn pin(&self) -> &str {
        self.config
            .corporation_pin
            .as_ref()
            .map_or("", |pin| pin.expose())
    }

    /// What the buyer is paying for: the invoice's description, or the configured one.
    fn description<'a>(&'a self, invoice: &'a Invoice) -> std::borrow::Cow<'a, str> {
        support::detail(invoice, &["description"])
            .and_then(support::text)
            .filter(|text| !text.trim().is_empty())
            .or_else(|| {
                self.config
                    .description
                    .as_deref()
                    .filter(|text| !text.trim().is_empty())
                    .map(std::borrow::Cow::from)
            })
            .unwrap_or_default()
    }

    /// Send a JSON call and read the gateway's answer.
    async fn call(&self, stage: Stage, stakes: Stakes, url: &str, body: Value) -> Result<Value> {
        let request = http::client().post(url).json(&body).timeout(self.timeout);

        support::json_request(Self::NAME, stage, stakes, request).await
    }
}

impl Driver for Pna {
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
            let rials = invoice.check()?.to_rial()?.minor();
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_PNA_CALLBACK_URL",
            )?;
            let mut body = json!({
                "CorporationPin": self.pin(),
                "Amount": rials,
                "OrderId": order_id(invoice),
                "CallBackUrl": callback,
                "AdditionalData": self.description(invoice),
            });
            if let Some(mobile) = support::detail(invoice, &["mobile"])
                .and_then(support::text)
                .filter(|mobile| !mobile.trim().is_empty())
            {
                body["Originator"] = Value::String(mobile.into_owned());
            }

            let answer = self
                .call(Stage::Purchase, Stakes::MovesNothing, SALE, body)
                .await?;
            let status = status(&answer).ok_or_else(|| no_status(Stage::Purchase))?;
            refused(Stage::Purchase, &answer, &status)?;

            let token = support::text_of(&answer, &["token"])
                .map(|token| token.trim().to_owned())
                .filter(|token| {
                    // The gateway's token is base64: letters, digits and `=`, `+`, `/`.
                    !token.is_empty()
                        && token.bytes().all(|byte| {
                            byte.is_ascii_alphanumeric()
                                || matches!(byte, b'-' | b'_' | b'=' | b'+' | b'/')
                        })
                })
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Transient,
                        Stage::Purchase,
                        "the gateway's answer names no token",
                    )
                    .with_gateway(Self::NAME)
                })?;

            Ok(PurchaseResult {
                transaction_id: token.clone(),
                action: PaymentAction::Redirect(format!("{PAY}{token}")),
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            if request
                .callback
                .get("status")
                .is_some_and(|status| status.trim() != "0")
            {
                return Err(cancelled(&request.transaction_id));
            }
            let stored = request.transaction_id.trim();
            let callback_token = request
                .callback
                .get("Token")
                .or_else(|| request.callback.get("token"))
                .map(str::trim)
                .unwrap_or_default();
            // The saved token wins, with the callback's standing in for it when the application
            // kept none, as the PHP driver reads them.
            let transaction = if stored.is_empty() {
                callback_token
            } else {
                stored
            };
            if transaction.is_empty() {
                return Err(
                    Error::validation(Stage::Callback, "the callback names no `Token`")
                        .with_gateway(Self::NAME),
                );
            }
            if !callback_token.is_empty() && callback_token != transaction {
                return Err(Error::validation(
                    Stage::Callback,
                    "the callback names another payment than the one being confirmed",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(transaction));
            }

            let answer = self
                .call(
                    Stage::Verify,
                    Stakes::MovesMoney,
                    CONFIRM,
                    json!({
                        "CorporationPin": self.pin(),
                        "Token": transaction,
                    }),
                )
                .await
                .map_err(|error| belong(error, transaction))?;
            let status = status(&answer).ok_or_else(|| no_status(Stage::Verify))?;
            // The PHP driver takes `0` and `2` as a confirmation.
            if status.trim() != "0" && status.trim() != "2" {
                return Err(Error::new(
                    ErrorKind::Refused,
                    Stage::Verify,
                    support::text_of(&answer, &["message"])
                        .map(|message| crate::http::summarize(&message))
                        .unwrap_or_else(|| "the gateway didn't confirm the payment".to_owned()),
                )
                .with_gateway(Self::NAME)
                .with_provider_code(status.trim())
                .with_transaction_id(transaction));
            }
            let rrn = support::text_of(&answer, &["rrn"])
                .map(|rrn| rrn.trim().to_owned())
                .filter(|rrn| !rrn.is_empty() && rrn != "0")
                .ok_or_else(|| {
                    // A reference of `0` is the gateway's no. No reference at all, after a
                    // confirmation the gateway accepted, means the money may have moved.
                    let refused =
                        support::text_of(&answer, &["rrn"]).is_some_and(|rrn| rrn.trim() == "0");
                    let (kind, message) = if refused {
                        (
                            ErrorKind::Refused,
                            "the gateway named a payment it didn't confirm",
                        )
                    } else {
                        (
                            ErrorKind::Uncertain,
                            "the gateway's answer names no reference number",
                        )
                    };
                    Error::new(kind, Stage::Verify, message)
                        .with_gateway(Self::NAME)
                        .with_provider_code(status.trim())
                        .with_transaction_id(transaction)
                })?;

            let mut receipt = Receipt::new(transaction);
            receipt.reference_id = Some(rrn);
            receipt.amount = support::paid(
                Self::NAME,
                request,
                support::integer_of(&answer, &["Amount", "amount"]),
            )
            .map_err(|error| belong(error, transaction))?;
            receipt.card_pan_masked =
                support::text_of(&answer, &["cardNumberMasked"]).map(|pan| pan.into_owned());
            if let Some(pan) = &receipt.card_pan_masked {
                receipt
                    .details
                    .insert("cardNumberMasked".to_owned(), json!(pan));
            }
            receipt.details.insert(
                "token".to_owned(),
                support::field(&answer, &["token"])
                    .cloned()
                    .unwrap_or_else(|| json!(transaction)),
            );

            Ok(receipt)
        })
    }
}

/// The order id the gateway is given: the invoice's own id when it is a number of up to 18
/// digits, otherwise a random one, as the gateway takes a numeric order id.
fn order_id(invoice: &Invoice) -> String {
    invoice
        .transaction_id
        .as_deref()
        .filter(|id| numeric(id))
        .map(str::to_owned)
        // ponytail: 15 random digits; a repeat is refused by the gateway as a duplicate, not paid twice.
        .unwrap_or_else(|| (uuid::Uuid::new_v4().as_u128() % 1_000_000_000_000_000).to_string())
}

/// Whether the text is a number of up to 18 digits, the largest id the gateway is sent.
fn numeric(text: &str) -> bool {
    !text.is_empty() && text.len() <= 18 && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// The status word the gateway answered with.
fn status(answer: &Value) -> Option<String> {
    support::text_of(answer, &["status"])
        .map(|status| status.trim().to_owned())
        .filter(|status| !status.is_empty())
}

/// Refuse a sale the gateway marks as failed: an answer with an error block, or with a status
/// other than `0`.
fn refused(stage: Stage, answer: &Value, status: &str) -> Result<()> {
    let errors = support::field(answer, &["errors"]);
    if errors.is_none() && status.trim() == "0" {
        return Ok(());
    }
    let (code, message) = match errors {
        Some(_) => (
            support::text_of(answer, &["status"])
                .map(|code| code.into_owned())
                .unwrap_or_else(|| "400".to_owned()),
            support::text_of(answer, &["title"])
                .map(|title| title.into_owned())
                .unwrap_or_else(|| "the gateway refused the sale".to_owned()),
        ),
        None => (
            status.trim().to_owned(),
            support::text_of(answer, &["message"])
                .map(|message| crate::http::summarize(&message))
                .unwrap_or_else(|| "the gateway refused the sale".to_owned()),
        ),
    };

    Err(Error::new(ErrorKind::Refused, stage, message)
        .with_gateway(Pna::NAME)
        .with_provider_code(code))
}

/// The gateway's answer carries no status, so nothing is known about the payment.
fn no_status(stage: Stage) -> Error {
    Error::new(
        if stage.moves_money() {
            ErrorKind::Uncertain
        } else {
            ErrorKind::Transient
        },
        stage,
        "the gateway's answer carries no status",
    )
    .with_gateway(Pna::NAME)
}

/// What the buyer sees when they give up.
fn cancelled(transaction_id: &str) -> Error {
    Error::new(
        ErrorKind::UserCancelled,
        Stage::Verify,
        "the buyer left the gateway without paying",
    )
    .with_gateway(Pna::NAME)
    .with_transaction_id(transaction_id)
}

/// Name the transaction an error belongs to.
fn belong(error: Error, transaction: &str) -> Error {
    error.with_transaction_id(transaction)
}

fn missing(variable: &str) -> Error {
    Error::config(format!(
        "`{variable}` is unset, so the gateway can't be called"
    ))
    .with_gateway(Pna::NAME)
}

impl fmt::Debug for Pna {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pna")
            .field("callback_url", &self.config.callback_url)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use laravel::http::client::{self, Request};

    use super::*;
    use crate::Money;
    use crate::drivers::testing::{settings, with_env};
    use crate::money::Currency;

    const PIN: &str = "pin-s3cr3t";

    fn vars() -> Vec<(String, String)> {
        [
            ("MULTIPAY_PNA_CORPORATION_PIN", PIN),
            ("MULTIPAY_PNA_CALLBACK_URL", "https://shop.test/callback"),
            ("MULTIPAY_PNA_DESCRIPTION", "a book"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
    }

    /// Route the gateway's endpoints to answers, keyed by what the URL starts with.
    fn gateway(routes: Vec<(&'static str, serde_json::Value)>) -> laravel::http::client::HttpFake {
        client::fake().with("pna.shaparak.ir/*", move |request: &Request| {
            routes
                .iter()
                .find(|(prefix, _)| request.url().starts_with(prefix))
                .map_or_else(|| json!({}), |(_, answer)| answer.clone())
        })
    }

    fn outage() -> Vec<laravel::http::client::FakeHandler> {
        [
            laravel::http::client::FakeHandler::from(client::response().status(500)),
            client::failed_connection(),
        ]
        .into()
    }

    async fn driver() -> Pna {
        Pna::new(
            laravel::config().section::<PnaConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(10_000, Currency::Irt))
            .transaction_id("5001")
            .detail("mobile", "09120000000")
    }

    fn callback() -> Callback {
        Callback::from_pairs([("status", "0"), ("Token", "tok-1")])
    }

    fn verify_request() -> VerifyRequest {
        VerifyRequest::new("tok-1", callback()).with_invoice(invoice())
    }

    fn confirmed() -> serde_json::Value {
        json!({
            "status": "0",
            "rrn": "85821012345",
            "cardNumberMasked": "5022-29**-****-1569",
            "token": "tok-1",
        })
    }

    fn sent(http: &laravel::http::client::HttpFake, prefix: &str) -> usize {
        http.sent()
            .iter()
            .filter(|request| request.url().starts_with(prefix))
            .count()
    }

    #[tokio::test]
    async fn a_purchase_starts_a_sale_and_sends_the_buyer_to_the_gateway_page() {
        with_env(vars(), || async {
            let http = gateway(vec![(SALE, json!({ "status": "0", "token": "tok-1" }))]);
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "tok-1");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect("https://pna.shaparak.ir/mhui/home/index/tok-1".to_owned())
            );
            http.assert_sent(|request| {
                request.url() == SALE
                    && request
                        .header("content-type")
                        .is_some_and(|kind| kind.starts_with("application/json"))
                    && request.json::<Value>().unwrap()
                        == json!({
                            "CorporationPin": PIN,
                            "Amount": 100_000,
                            "OrderId": "5001",
                            "CallBackUrl": "https://shop.test/callback",
                            "AdditionalData": "a book",
                            "Originator": "09120000000",
                        })
            });

            Driver::purchase(
                &driver().await,
                &Invoice::new()
                    .amount(Money::from_minor(10_000, Currency::Irt))
                    .detail("description", "a pen")
                    .callback_url("https://shop.test/other"),
            )
            .await
            .unwrap();
            let body = http.sent()[1].json::<Value>().unwrap();
            assert_eq!(body["AdditionalData"], json!("a pen"));
            assert_eq!(body["CallBackUrl"], json!("https://shop.test/other"));
            assert!(
                body["OrderId"].as_str().is_some_and(numeric),
                "an invoice id the gateway can't take is replaced by a numeric one: {body}"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_confirmed_payment_reports_its_receipt() {
        with_env(vars(), || async {
            let http = gateway(vec![(CONFIRM, confirmed())]);
            let receipt = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap();

            assert_eq!(receipt.transaction_id, "tok-1");
            assert_eq!(receipt.reference_id.as_deref(), Some("85821012345"));
            assert_eq!(receipt.amount, None);
            assert_eq!(
                receipt.card_pan_masked.as_deref(),
                Some("5022-29**-****-1569")
            );
            assert_eq!(receipt.get_detail("token"), Some(&json!("tok-1")));
            assert_eq!(
                receipt.get_detail("cardNumberMasked"),
                Some(&json!("5022-29**-****-1569"))
            );
            http.assert_sent(|request| {
                request.url() == CONFIRM
                    && request.json::<Value>().unwrap()
                        == json!({ "CorporationPin": PIN, "Token": "tok-1" })
            });

            let paid = gateway(vec![(
                CONFIRM,
                json!({ "status": "2", "rrn": "8582", "Amount": 100_000 }),
            )]);
            Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap();
            assert_eq!(
                sent(&paid, CONFIRM),
                1,
                "status 2 confirms too, as the PHP driver reads it"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_base64_token_is_kept_and_redirected_to() {
        with_env(vars(), || async {
            let token = "MjE4MjU2MzM0MTI5ODk=";
            let _http = gateway(vec![(SALE, json!({ "status": "0", "token": token }))]);
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, token);
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect(format!("https://pna.shaparak.ir/mhui/home/index/{token}"))
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_refusal_keeps_the_gateway_status_as_its_code() {
        with_env(vars(), || async {
            let driver = driver().await;
            let _http = gateway(vec![(
                SALE,
                json!({ "status": 20, "errors": { "status": 20 }, "title": "wrong pin" }),
            )]);
            let purchase = Driver::purchase(&driver, &invoice()).await.unwrap_err();
            assert_eq!(purchase.kind(), ErrorKind::Refused);
            assert_eq!(purchase.provider_code(), Some("20"));
            assert_eq!(purchase.message(), "wrong pin");

            let _http = gateway(vec![(
                SALE,
                json!({ "status": "11", "message": "duplicate order" }),
            )]);
            let refused = Driver::purchase(&driver, &invoice()).await.unwrap_err();
            assert_eq!(refused.kind(), ErrorKind::Refused);
            assert_eq!(refused.provider_code(), Some("11"));
            assert_eq!(refused.message(), "duplicate order");

            let _http = gateway(vec![(CONFIRM, json!({ "status": "1" }))]);
            let verify = Driver::verify(&driver, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(verify.kind(), ErrorKind::Refused);
            assert_eq!(verify.provider_code(), Some("1"));
            assert_eq!(verify.transaction_id(), Some("tok-1"));
            assert_eq!(verify.stage(), Stage::Verify);

            let _http = gateway(vec![(CONFIRM, json!({ "status": "0", "rrn": "0" }))]);
            let no_reference = Driver::verify(&driver, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(no_reference.kind(), ErrorKind::Refused);
        })
        .await;
    }

    #[tokio::test]
    async fn a_payment_the_buyer_gave_up_on_is_theirs() {
        with_env(vars(), || async {
            let http = gateway(vec![(CONFIRM, confirmed())]);
            let error = Driver::verify(
                &driver().await,
                &VerifyRequest::new(
                    "tok-1",
                    Callback::from_pairs([("status", "2"), ("Token", "tok-1")]),
                ),
            )
            .await
            .unwrap_err();
            assert!(error.is_user_cancelled());
            assert_eq!(error.transaction_id(), Some("tok-1"));
            assert_eq!(sent(&http, CONFIRM), 0, "nothing is confirmed");

            let other = Driver::verify(
                &driver().await,
                &VerifyRequest::new(
                    "tok-1",
                    Callback::from_pairs([("status", "0"), ("Token", "tok-2")]),
                ),
            )
            .await
            .unwrap_err();
            assert_eq!(other.kind(), ErrorKind::Validation);
            assert_eq!(other.stage(), Stage::Callback);
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_confirm_is_uncertain_and_a_lost_sale_is_transient() {
        with_env(vars(), || async {
            let mut answers = outage().into_iter().cycle();
            let _http = client::fake()
                .with(CONFIRM, answers.next().unwrap())
                .with(SALE, answers.next().unwrap());
            let driver = driver().await;

            let verify = Driver::verify(&driver, &verify_request())
                .await
                .unwrap_err();
            assert!(verify.is_uncertain(), "{verify}");
            assert_eq!(verify.transaction_id(), Some("tok-1"));
            let purchase = Driver::purchase(&driver, &invoice()).await.unwrap_err();
            assert_eq!(purchase.kind(), ErrorKind::Transient);

            let _http = client::fake().with("pna.shaparak.ir/*", json!({}));
            let silent = Driver::verify(&driver, &verify_request())
                .await
                .unwrap_err();
            assert!(
                silent.is_uncertain(),
                "an answer with no status leaves the outcome unknown"
            );
            let sale = Driver::purchase(&driver, &invoice()).await.unwrap_err();
            assert_eq!(sale.kind(), ErrorKind::Transient);
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_names_the_payment_by_its_token() {
        with_env(vars(), || async {
            let driver = driver().await;

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([
                        ("token", "tok-1"),
                        ("status", "0")
                    ]))
                    .unwrap(),
                "tok-1"
            );
            let error = driver
                .extract_transaction_id(&Callback::from_pairs([("status", "0")]))
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);
            assert_eq!(error.gateway(), Some("pna"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_token_stands_in_for_a_transaction_the_application_didnt_save() {
        with_env(vars(), || async {
            let http = gateway(vec![(CONFIRM, confirmed())]);
            let receipt = Driver::verify(
                &driver().await,
                &VerifyRequest::new("", callback()).with_invoice(invoice()),
            )
            .await
            .unwrap();

            assert_eq!(receipt.transaction_id, "tok-1");
            http.assert_sent(|request| {
                request.url() == CONFIRM && request.json::<Value>().unwrap()["Token"] == "tok-1"
            });
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_setting_is_named() {
        let names = ["MULTIPAY_PNA_CORPORATION_PIN", "MULTIPAY_PNA_CALLBACK_URL"];
        for missing in names {
            let vars: Vec<(String, String)> = vars()
                .into_iter()
                .filter(|(name, _)| name != missing)
                .collect();
            with_env(vars, || async {
                let error = Pna::new(
                    laravel::config().section::<PnaConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{missing}");
                assert!(error.message().contains(missing), "{error}");
                assert_eq!(error.gateway(), Some("pna"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn a_paid_amount_that_differs_from_the_invoice_is_refused() {
        with_env(vars(), || async {
            let _http = gateway(vec![(
                CONFIRM,
                json!({ "status": "0", "rrn": "85821012345", "Amount": 90_000 }),
            )]);
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
        })
        .await;
    }

    #[tokio::test]
    async fn debug_output_shows_no_credential() {
        with_env(vars(), || async {
            let shown = format!("{:?}", driver().await);
            assert!(shown.contains("Pna"));
            assert!(!shown.contains(PIN));
        })
        .await;
    }
}
