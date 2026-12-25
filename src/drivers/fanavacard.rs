//! The `fanavacard` gateway driver: Fanavacard's payment service, which talks like Sayancard's.
//!
//! It ports what Shetabit Multipay's `Fanavacard` driver does: `generateTokenWithNoSign` starts a
//! payment and answers with a token, the browser posts the token to the gateway's page, and
//! `verifyMerchantTrans` confirms it by the token and the reference the callback carries. When
//! the confirmed amount differs from the invoice, the payment is reversed with
//! `reverseMerchantTrans` before the mismatch is reported, as the PHP driver reverses it.
//! Amounts travel in rials, and the username and password travel in a `WSContext` object.
//!
//! A payment's id is the gateway's token, which the callback repeats; the callback's `RefNum`
//! is the receipt's reference. A reversal through [`Driver::reverse`] names the payment as
//! `token,refNum`.

use std::fmt;
use std::time::Duration;

use serde_json::{Value, json};

use crate::Settings;
use crate::config::FanavacardConfig;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::types::{
    Callback, Invoice, PaymentAction, PurchaseResult, Receipt, ReverseResult, VerifyRequest,
};

const CAPABILITIES: &[Capability] = &[
    Capability::Purchase,
    Capability::Verify,
    Capability::Reverse,
];

/// Where a payment starts, as the PHP config's `apiPurchaseUrl` names it.
const TOKEN_URL: &str =
    "https://fcp.shaparak.ir/ref-payment/RestServices/mts/generateTokenWithNoSign/";

/// Where a payment is confirmed, as the PHP config's `apiVerificationUrl` names it.
const VERIFY_URL: &str =
    "https://fcp.shaparak.ir/ref-payment/RestServices/mts/verifyMerchantTrans/";

/// Where a payment is reversed, as the PHP config's `apiReverseAmountUrl` names it.
const REVERSE_URL: &str =
    "https://fcp.shaparak.ir/ref-payment/RestServices/mts/reverseMerchantTrans/";

/// The page the buyer pays on: the PHP config's `baseUri` and `apiPaymentUrl`, whose doubled
/// slash resolves to the same page.
const PAY: &str = "https://fcp.shaparak.ir/_ipgw_/payment/";

/// The gateway's word for a call it carried out.
const SUCCEEDED: &str = "erSucceed";

/// The callback pairs the PHP driver keeps on the receipt, by the gateway's names.
const RECEIPT_DETAILS: [&str; 8] = [
    "ResNum",
    "RefNum",
    "token",
    "CustomerRefNum",
    "CardMaskPan",
    "transactionAmount",
    "emailAddress",
    "mobileNo",
];

/// The Fanavacard payment gateway.
pub struct Fanavacard {
    config: FanavacardConfig,
    timeout: Duration,
}

impl Fanavacard {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "fanavacard";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails when a credential or the callback address is missing, naming the variable that
    /// should hold it.
    pub fn new(config: FanavacardConfig, settings: &Settings) -> Result<Self> {
        required(config.username.as_deref(), "MULTIPAY_FANAVACARD_USERNAME")?;
        secret(config.password.as_ref(), "MULTIPAY_FANAVACARD_PASSWORD")?;
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_FANAVACARD_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The credentials, as every call carries them.
    fn context(&self) -> Value {
        json!({
            "UserId": self.config.username.as_deref().unwrap_or_default(),
            "Password": self.config.password.as_ref().map_or("", |secret| secret.expose()),
        })
    }

    /// Send a JSON call and read the gateway's answer.
    async fn call(&self, stage: Stage, stakes: Stakes, url: &str, body: Value) -> Result<Value> {
        let request = http::client().post(url).json(&body).timeout(self.timeout);

        support::json_request(Self::NAME, stage, stakes, request).await
    }

    /// Reverse a payment by its token and reference.
    ///
    /// The PHP driver nests `Token` and `RefNum` under a numeric key in its reverse body by
    /// accident; the gateway's verify and reverse take both at the root, as this sends them.
    async fn reverse_call(&self, token: &str, reference: &str, stage: Stage) -> Result<()> {
        let answer = self
            .call(
                stage,
                Stakes::MovesMoney,
                REVERSE_URL,
                json!({
                    "WSContext": self.context(),
                    "Token": token,
                    "RefNum": reference,
                }),
            )
            .await?;
        succeeded(&answer, stage)?;

        Ok(())
    }
}

impl Driver for Fanavacard {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("token")
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `token`")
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
                "MULTIPAY_FANAVACARD_CALLBACK_URL",
            )?;

            let answer = self
                .call(
                    Stage::Purchase,
                    Stakes::MovesNothing,
                    TOKEN_URL,
                    json!({
                        "WSContext": self.context(),
                        "TransType": "EN_GOODS",
                        "ReserveNum": reserve_number(invoice),
                        "Amount": rials,
                        "RedirectUrl": callback,
                    }),
                )
                .await?;
            succeeded(&answer, Stage::Purchase)?;
            let token = support::text_of(&answer, &["Token"])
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

            Ok(PurchaseResult {
                transaction_id: token.clone(),
                action: PaymentAction::PostForm {
                    url: PAY.to_owned(),
                    fields: vec![
                        ("token".to_owned(), token),
                        ("language".to_owned(), "fa".to_owned()),
                    ],
                    cancel_url: None,
                },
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
                .unwrap_or_default();
            // The saved token wins, with the callback's standing in for it when the application
            // kept none.
            let token = if stored.is_empty() {
                callback_token
            } else {
                stored
            };
            if token.is_empty() {
                return Err(
                    Error::validation(Stage::Callback, "the callback names no `token`")
                        .with_gateway(Self::NAME),
                );
            }
            if !callback_token.is_empty() && callback_token != token {
                return Err(Error::validation(
                    Stage::Callback,
                    "the callback names another payment than the one being confirmed",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(token));
            }
            if backed_out(&request.callback) {
                return Err(cancelled(token));
            }
            let transaction = |error: Error| error.with_transaction_id(token);
            let reference = request
                .callback
                .get("RefNum")
                .map(str::trim)
                .filter(|reference| !reference.is_empty())
                .ok_or_else(|| {
                    Error::validation(Stage::Callback, "the callback names no `RefNum`")
                        .with_gateway(Self::NAME)
                        .with_transaction_id(token)
                })?;
            let expected = expected_rials(request).map_err(transaction)?;

            // The callback's amount is checked before anything is confirmed.
            if request
                .callback
                .get("transactionAmount")
                .and_then(|amount| amount.trim().parse::<i64>().ok())
                .is_some_and(|paid| expected.is_some_and(|expected| expected != paid))
            {
                return Err(mismatch(request));
            }

            let answer = self
                .call(
                    Stage::Verify,
                    Stakes::MovesMoney,
                    VERIFY_URL,
                    json!({
                        "WSContext": self.context(),
                        "Token": token,
                        "RefNum": reference,
                    }),
                )
                .await
                .map_err(transaction)?;
            succeeded(&answer, Stage::Verify).map_err(transaction)?;
            let paid = support::integer_of(&answer, &["Amount"]);
            if expected.is_some_and(|expected| paid != Some(expected)) {
                // The PHP driver gives the money back before reporting a difference (including
                // an answer that names no amount); the mismatch is the error reported, so a
                // failed reversal isn't hidden by it.
                let _ = self.reverse_call(token, reference, Stage::Verify).await;
                return Err(mismatch(request));
            }

            let mut receipt = Receipt::new(token);
            receipt.reference_id = Some(reference.to_owned());
            receipt.amount = support::paid(Self::NAME, request, paid).map_err(transaction)?;
            receipt.card_pan_masked = request
                .callback
                .get("CardMaskPan")
                .filter(|pan| !pan.is_empty())
                .map(str::to_owned);
            for name in RECEIPT_DETAILS {
                if let Some(value) = request.callback.get(name).filter(|value| !value.is_empty()) {
                    receipt
                        .details
                        .insert(name.to_owned(), Value::String(value.to_owned()));
                }
            }

            Ok(receipt)
        })
    }

    fn reverse<'a>(&'a self, transaction_id: &'a str) -> BoxFuture<'a, Result<ReverseResult>> {
        Box::pin(async move {
            let (token, reference) = sale(transaction_id)?;
            self.reverse_call(token, reference, Stage::Reverse)
                .await
                .map_err(|error| error.with_transaction_id(transaction_id))?;

            Ok(ReverseResult {
                transaction_id: transaction_id.to_owned(),
                reversed: true,
            })
        })
    }
}

/// The sale a reversal names, as `token,refNum`.
fn sale(transaction_id: &str) -> Result<(&str, &str)> {
    let (token, reference) = transaction_id
        .trim()
        .split_once(',')
        .unwrap_or((transaction_id.trim(), ""));
    if token.is_empty() || reference.is_empty() {
        return Err(Error::validation(
            Stage::Reverse,
            "a reversal names the payment as `token,refNum`, as the receipt gives them",
        )
        .with_gateway(Fanavacard::NAME)
        .with_transaction_id(transaction_id));
    }

    Ok((token, reference))
}

/// The invoice's expected amount in rials, when the application expects one.
fn expected_rials(request: &VerifyRequest) -> Result<Option<i64>> {
    request
        .expected_amount()?
        .map(|amount| amount.to_rial().map(|rial| rial.minor()))
        .transpose()
}

/// The paid amount differs from the invoiced amount.
fn mismatch(request: &VerifyRequest) -> Error {
    Error::new(
        ErrorKind::AmountMismatch,
        Stage::Verify,
        "the gateway says another amount was paid than the invoice asks",
    )
    .with_gateway(Fanavacard::NAME)
    .with_transaction_id(&request.transaction_id)
}

/// Refuse an answer the gateway didn't mark as carried out.
fn succeeded(answer: &Value, stage: Stage) -> Result<()> {
    let Some(result) = support::text_of(answer, &["Result"]).map(|result| result.into_owned())
    else {
        return Err(Error::new(
            if stage.moves_money() {
                ErrorKind::Uncertain
            } else {
                ErrorKind::Transient
            },
            stage,
            "the gateway's answer carries no result",
        )
        .with_gateway(Fanavacard::NAME));
    };
    if result.trim() == SUCCEEDED {
        return Ok(());
    }

    let trimmed = result.trim();
    Err(Error::new(
        kind_for(trimmed),
        stage,
        format!("the gateway answered `{trimmed}`"),
    )
    .with_gateway(Fanavacard::NAME)
    .with_provider_code(trimmed))
}

/// The `ErrorKind` a gateway result stands for: a rejected user id or password is an auth
/// failure, and anything else is a refusal.
fn kind_for(result: &str) -> ErrorKind {
    let result = result.to_ascii_lowercase();

    if result.contains("userid") || result.contains("password") {
        ErrorKind::AuthFailed
    } else {
        ErrorKind::Refused
    }
}

/// The reserve number the gateway is given: the invoice's `invoice_number` detail, else its own
/// numeric id, else the CRC-32 of its id, as the PHP driver sends a number.
fn reserve_number(invoice: &Invoice) -> String {
    support::detail(invoice, &["invoice_number"])
        .and_then(support::text)
        .map(|number| number.trim().to_owned())
        .filter(|number| !number.is_empty())
        .or_else(|| {
            invoice
                .transaction_id
                .as_deref()
                .filter(|id| numeric(id))
                .map(str::to_owned)
        })
        .unwrap_or_else(|| {
            let reference = invoice
                .transaction_id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            crc32(reference.as_bytes()).to_string()
        })
}

/// The CRC-32 of the order's id, as PHP's `crc32` computes it.
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            let odd = crc & 1;
            crc >>= 1;
            if odd == 1 {
                crc ^= 0xEDB8_8320;
            }
        }
    }
    !crc
}

/// Whether the text is a number of up to 18 digits.
fn numeric(text: &str) -> bool {
    !text.is_empty() && text.len() <= 18 && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// Whether the gateway's word for a payment says the buyer backed out.
fn cancelled_word(word: Option<&str>) -> bool {
    word.is_some_and(|word| {
        matches!(
            word.trim().to_ascii_lowercase().as_str(),
            "cancelled" | "canceled" | "cancel" | "canceled by user" | "cancelled by user"
        )
    })
}

/// Whether the callback says the buyer left the gateway without paying.
fn backed_out(callback: &Callback) -> bool {
    callback.flagged("cancel")
        || cancelled_word(callback.get("state").or_else(|| callback.get("status")))
}

/// What the buyer sees when they give up.
fn cancelled(transaction_id: &str) -> Error {
    Error::new(
        ErrorKind::UserCancelled,
        Stage::Verify,
        "the buyer left the gateway without paying",
    )
    .with_gateway(Fanavacard::NAME)
    .with_transaction_id(transaction_id)
}

/// A setting that has to be set, or an error naming the variable that should hold it.
fn required(value: Option<&str>, variable: &str) -> Result<()> {
    value
        .filter(|value| !value.trim().is_empty())
        .map(|_| ())
        .ok_or_else(|| missing(variable))
}

/// A credential that has to be set, or an error naming the variable that should hold it.
fn secret(value: Option<&crate::secret::Secret>, variable: &str) -> Result<()> {
    value
        .filter(|secret| !secret.is_empty())
        .map(|_| ())
        .ok_or_else(|| missing(variable))
}

fn missing(variable: &str) -> Error {
    Error::config(format!(
        "`{variable}` is unset, so the gateway can't be called"
    ))
    .with_gateway(Fanavacard::NAME)
}

impl fmt::Debug for Fanavacard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Fanavacard")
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

    const PASSWORD: &str = "pw-s3cr3t-x";

    fn vars() -> Vec<(String, String)> {
        [
            ("MULTIPAY_FANAVACARD_USERNAME", "u"),
            ("MULTIPAY_FANAVACARD_PASSWORD", PASSWORD),
            (
                "MULTIPAY_FANAVACARD_CALLBACK_URL",
                "https://shop.test/callback",
            ),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
    }

    /// Route the gateway's endpoints to answers, keyed by what the URL starts with.
    fn gateway(routes: Vec<(&'static str, serde_json::Value)>) -> laravel::http::client::HttpFake {
        client::fake().with("fcp.shaparak.ir/*", move |request: &Request| {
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

    async fn driver() -> Fanavacard {
        Fanavacard::new(
            laravel::config().section::<FanavacardConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(10_000, Currency::Irt))
            .detail("invoice_number", "4401")
    }

    fn callback() -> Callback {
        Callback::from_pairs([
            ("token", "tok-1"),
            ("RefNum", "9001"),
            ("ResNum", "4401"),
            ("CardMaskPan", "5022-29**-****-1569"),
            ("transactionAmount", "100000"),
            ("mobileNo", "09120000000"),
        ])
    }

    fn verify_request() -> VerifyRequest {
        VerifyRequest::new("tok-1", callback()).with_invoice(invoice())
    }

    fn verified(amount: i64) -> serde_json::Value {
        json!({ "Result": "erSucceed", "Amount": amount, "RefNum": "9001" })
    }

    fn sent(http: &laravel::http::client::HttpFake, prefix: &str) -> usize {
        http.sent()
            .iter()
            .filter(|request| request.url().starts_with(prefix))
            .count()
    }

    #[tokio::test]
    async fn a_purchase_asks_for_a_token_and_posts_it_to_the_gateway_page() {
        with_env(vars(), || async {
            let http = gateway(vec![(
                TOKEN_URL,
                json!({ "Result": "erSucceed", "Token": "tok-1" }),
            )]);
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "tok-1");
            assert_eq!(
                purchase.action,
                PaymentAction::PostForm {
                    url: "https://fcp.shaparak.ir/_ipgw_/payment/".to_owned(),
                    fields: vec![
                        ("token".to_owned(), "tok-1".to_owned()),
                        ("language".to_owned(), "fa".to_owned()),
                    ],
                    cancel_url: None,
                }
            );
            http.assert_sent(|request| {
                request.url() == TOKEN_URL
                    && request
                        .header("content-type")
                        .is_some_and(|kind| kind.starts_with("application/json"))
                    && request.json::<Value>().unwrap()
                        == json!({
                            "WSContext": { "UserId": "u", "Password": PASSWORD },
                            "TransType": "EN_GOODS",
                            "ReserveNum": "4401",
                            "Amount": 100_000,
                            "RedirectUrl": "https://shop.test/callback",
                        })
            });

            Driver::purchase(
                &driver().await,
                &Invoice::new()
                    .amount(Money::from_minor(10_000, Currency::Irt))
                    .transaction_id("order-1"),
            )
            .await
            .unwrap();
            let body = http.sent()[1].json::<Value>().unwrap();
            assert_eq!(
                body["ReserveNum"], "3769860079",
                "the CRC-32 of the order's id is a number, as the PHP driver sends: {body}"
            );
            assert!(
                numeric(body["ReserveNum"].as_str().unwrap_or_default()),
                "a reserve number is a number: {body}"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_verified_payment_reports_its_receipt() {
        with_env(vars(), || async {
            let http = gateway(vec![(VERIFY_URL, verified(100_000))]);
            let receipt = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap();

            assert_eq!(receipt.transaction_id, "tok-1");
            assert_eq!(receipt.reference_id.as_deref(), Some("9001"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(100_000, Currency::Irr))
            );
            assert_eq!(
                receipt.card_pan_masked.as_deref(),
                Some("5022-29**-****-1569")
            );
            assert_eq!(receipt.get_detail("ResNum"), Some(&json!("4401")));
            http.assert_sent(|request| {
                request.url() == VERIFY_URL
                    && request.json::<Value>().unwrap()
                        == json!({
                            "WSContext": { "UserId": "u", "Password": PASSWORD },
                            "Token": "tok-1",
                            "RefNum": "9001",
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_refusal_keeps_the_gateway_result_as_its_code() {
        with_env(vars(), || async {
            let _http = gateway(vec![(
                TOKEN_URL,
                json!({ "Result": "erAAS_InvalidUseridOrPass" }),
            )]);
            let purchase = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(purchase.kind(), ErrorKind::AuthFailed);
            assert_eq!(purchase.provider_code(), Some("erAAS_InvalidUseridOrPass"));
            assert_eq!(purchase.stage(), Stage::Purchase);

            let _http = gateway(vec![(
                VERIFY_URL,
                json!({ "Result": "erMts_InvalidToken" }),
            )]);
            let verify = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(verify.kind(), ErrorKind::Refused);
            assert_eq!(verify.provider_code(), Some("erMts_InvalidToken"));
            assert_eq!(verify.transaction_id(), Some("tok-1"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_payment_the_buyer_gave_up_on_is_theirs() {
        with_env(vars(), || async {
            let http = gateway(vec![(VERIFY_URL, verified(100_000))]);
            let error = Driver::verify(
                &driver().await,
                &VerifyRequest::new(
                    "tok-1",
                    Callback::from_pairs([("token", "tok-1"), ("state", "Canceled")]),
                ),
            )
            .await
            .unwrap_err();
            assert!(error.is_user_cancelled());
            assert_eq!(error.transaction_id(), Some("tok-1"));
            assert_eq!(sent(&http, VERIFY_URL), 0, "nothing is confirmed");

            let unnamed = Driver::verify(
                &driver().await,
                &VerifyRequest::new("tok-1", Callback::from_pairs([("token", "tok-1")])),
            )
            .await
            .unwrap_err();
            assert_eq!(unnamed.kind(), ErrorKind::Validation);
            assert_eq!(unnamed.stage(), Stage::Callback);
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_verify_is_uncertain_and_a_lost_token_request_is_transient() {
        with_env(vars(), || async {
            let mut answers = outage().into_iter().cycle();
            let _http = client::fake()
                .with(VERIFY_URL, answers.next().unwrap())
                .with(TOKEN_URL, answers.next().unwrap());
            let driver = driver().await;

            let verify = Driver::verify(&driver, &verify_request())
                .await
                .unwrap_err();
            assert!(verify.is_uncertain(), "{verify}");
            assert_eq!(verify.transaction_id(), Some("tok-1"));
            let purchase = Driver::purchase(&driver, &invoice()).await.unwrap_err();
            assert_eq!(purchase.kind(), ErrorKind::Transient);

            let _http = client::fake().with("fcp.shaparak.ir/*", json!({}));
            let silent = Driver::verify(&driver, &verify_request())
                .await
                .unwrap_err();
            assert!(
                silent.is_uncertain(),
                "an answer with no result leaves the outcome unknown"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn an_amount_that_differs_from_the_invoice_is_reversed_and_refused() {
        with_env(vars(), || async {
            let http = gateway(vec![
                (VERIFY_URL, verified(90_000)),
                (REVERSE_URL, json!({ "Result": "erSucceed" })),
            ]);
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
            http.assert_sent(|request| {
                request.url() == REVERSE_URL
                    && request.json::<Value>().unwrap()["RefNum"] == json!("9001")
            });

            // A confirmed payment whose answer names no amount can't be matched, so it is
            // reversed and reported as a mismatch.
            let silent = gateway(vec![
                (VERIFY_URL, json!({ "Result": "erSucceed" })),
                (REVERSE_URL, json!({ "Result": "erSucceed" })),
            ]);
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
            assert!(
                silent
                    .sent()
                    .iter()
                    .any(|request| request.url() == REVERSE_URL),
                "the unconfirmed amount is reversed"
            );

            let _http = gateway(vec![(VERIFY_URL, verified(100_000))]);
            let early = Driver::verify(
                &driver().await,
                &VerifyRequest::new(
                    "tok-1",
                    Callback::from_pairs([
                        ("token", "tok-1"),
                        ("RefNum", "9001"),
                        ("transactionAmount", "90000"),
                    ]),
                )
                .with_invoice(invoice()),
            )
            .await
            .unwrap_err();
            assert_eq!(early.kind(), ErrorKind::AmountMismatch);
            assert_eq!(
                sent(&_http, VERIFY_URL),
                0,
                "the callback's amount is checked first"
            );
        })
        .await;
    }

    #[test]
    fn the_crc32_matches_phps() {
        // Values from PHP's `crc32`.
        assert_eq!(crc32(b"order-1"), 3_769_860_079);
        assert_eq!(crc32(b""), 0);
    }

    #[tokio::test]
    async fn a_callback_names_the_payment_by_its_token() {
        with_env(vars(), || async {
            let driver = driver().await;

            assert_eq!(driver.extract_transaction_id(&callback()).unwrap(), "tok-1");
            let error = driver
                .extract_transaction_id(&Callback::from_pairs([("RefNum", "9001")]))
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);
            assert_eq!(error.gateway(), Some("fanavacard"));
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_setting_is_named() {
        let names = [
            "MULTIPAY_FANAVACARD_USERNAME",
            "MULTIPAY_FANAVACARD_PASSWORD",
            "MULTIPAY_FANAVACARD_CALLBACK_URL",
        ];
        for missing in names {
            let vars: Vec<(String, String)> = vars()
                .into_iter()
                .filter(|(name, _)| name != missing)
                .collect();
            with_env(vars, || async {
                let error = Fanavacard::new(
                    laravel::config().section::<FanavacardConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{missing}");
                assert!(error.message().contains(missing), "{error}");
                assert_eq!(error.gateway(), Some("fanavacard"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn a_reversal_names_the_sale_by_its_token_and_reference() {
        with_env(vars(), || async {
            let http = gateway(vec![(REVERSE_URL, json!({ "Result": "erSucceed" }))]);
            let driver = driver().await;

            let reversed = Driver::reverse(&driver, "tok-1,9001").await.unwrap();
            assert_eq!(
                reversed,
                ReverseResult {
                    transaction_id: "tok-1,9001".to_owned(),
                    reversed: true
                }
            );
            http.assert_sent(|request| {
                request.url() == REVERSE_URL
                    && request.json::<Value>().unwrap()
                        == json!({
                            "WSContext": { "UserId": "u", "Password": PASSWORD },
                            "Token": "tok-1",
                            "RefNum": "9001",
                        })
            });
            let unnamed = Driver::reverse(&driver, "tok-1").await.unwrap_err();
            assert_eq!(unnamed.kind(), ErrorKind::Validation);
            assert_eq!(unnamed.stage(), Stage::Reverse);
            assert_eq!(sent(&http, REVERSE_URL), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn debug_output_shows_no_credential() {
        with_env(vars(), || async {
            let shown = format!("{:?}", driver().await);
            assert!(shown.contains("Fanavacard"));
            assert!(!shown.contains(PASSWORD) && !shown.contains("username"));
        })
        .await;
    }
}
