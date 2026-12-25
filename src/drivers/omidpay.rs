//! The `omidpay` gateway driver: Omidpay's payment service, which is Sayancard's.
//!
//! It ports what Shetabit Multipay's `Omidpay` driver does: `generateTokenWithNoSign` starts a
//! payment and answers with a token, the browser posts the token to the gateway's page, and
//! `verifyMerchantTrans` confirms it by the token and the reference the callback carries.
//! Amounts travel in rials, and the username, password and merchant id travel in the body.
//!
//! A payment's id is the gateway's token, which the callback repeats; the callback's `RefNum`
//! is the receipt's reference.

use std::fmt;
use std::time::Duration;

use serde_json::{Value, json};

use crate::Settings;
use crate::config::OmidpayConfig;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// Where a payment starts, as the PHP config's `apiGenerateTokenUrl` names it.
const TOKEN_URL: &str =
    "https://ref.sayancard.ir/ref-payment/RestServices/mts/generateTokenWithNoSign/";

/// Where a payment is confirmed, as the PHP config's `apiVerificationUrl` names it.
const VERIFY_URL: &str =
    "https://ref.sayancard.ir/ref-payment/RestServices/mts/verifyMerchantTrans/";

/// The page the buyer pays on, as the PHP config's `apiPaymentUrl` names it.
const PAY: &str = "https://say.shaparak.ir/_ipgw_/MainTemplate/payment/";

/// The gateway's word for a call it carried out.
const SUCCEEDED: &str = "erSucceed";

/// The Omidpay payment gateway.
pub struct Omidpay {
    config: OmidpayConfig,
    timeout: Duration,
}

impl Omidpay {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "omidpay";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails when a credential, the merchant id or the callback address is missing, naming the
    /// variable that should hold it.
    pub fn new(config: OmidpayConfig, settings: &Settings) -> Result<Self> {
        required(config.username.as_deref(), "MULTIPAY_OMIDPAY_USERNAME")?;
        secret(config.password.as_ref(), "MULTIPAY_OMIDPAY_PASSWORD")?;
        required(
            config.merchant_id.as_deref(),
            "MULTIPAY_OMIDPAY_MERCHANT_ID",
        )?;
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_OMIDPAY_CALLBACK_URL",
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
        let request = http::client()
            .post(url)
            .header("Accept", "application/json")
            // The gateway's own PHP driver sends an empty User-Agent.
            .header("User-Agent", "")
            .json(&body)
            .timeout(self.timeout);

        support::json_request(Self::NAME, stage, stakes, request).await
    }
}

impl Driver for Omidpay {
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
                "MULTIPAY_OMIDPAY_CALLBACK_URL",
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
                        "MerchantId": self.config.merchant_id.as_deref().unwrap_or_default(),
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
            if backed_out(&request.callback) {
                return Err(cancelled(&request.transaction_id));
            }
            // The saved transaction id wins, with the callback's token standing in for it when
            // the application kept none, as the PHP driver reads them.
            let token = match request.transaction_id.trim() {
                "" => request
                    .callback
                    .get("token")
                    .map(str::trim)
                    .unwrap_or_default(),
                token => token,
            };
            let transaction = |error: Error| {
                if token.is_empty() {
                    error
                } else {
                    error.with_transaction_id(token)
                }
            };
            if token.is_empty() {
                return Err(transaction(
                    Error::validation(Stage::Callback, "the callback names no `token`")
                        .with_gateway(Self::NAME),
                ));
            }
            if request
                .callback
                .get("token")
                .map(str::trim)
                .is_some_and(|sent| !sent.is_empty() && sent != token)
            {
                return Err(transaction(
                    Error::validation(
                        Stage::Callback,
                        "the callback names another payment than the one being confirmed",
                    )
                    .with_gateway(Self::NAME),
                ));
            }
            let reference = request
                .callback
                .get("RefNum")
                .map(str::trim)
                .filter(|reference| !reference.is_empty())
                .ok_or_else(|| {
                    transaction(
                        Error::validation(Stage::Callback, "the callback names no `RefNum`")
                            .with_gateway(Self::NAME),
                    )
                })?;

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

            let mut receipt = Receipt::new(token);
            // The gateway repeats the reference it confirmed; the callback's is the fallback.
            receipt.reference_id = Some(
                support::text_of(&answer, &["RefNum"])
                    .map(|reference| reference.trim().to_owned())
                    .filter(|reference| !reference.is_empty())
                    .unwrap_or_else(|| reference.to_owned()),
            );
            receipt.amount = support::paid(
                Self::NAME,
                request,
                support::integer_of(&answer, &["Amount"]),
            )
            .map_err(transaction)?;
            receipt.card_pan_masked = request
                .callback
                .get("CardMaskPan")
                .filter(|pan| !pan.is_empty())
                .map(str::to_owned);

            Ok(receipt)
        })
    }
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
        .with_gateway(Omidpay::NAME));
    };
    let result = result.trim().to_owned();
    if result == SUCCEEDED {
        return Ok(());
    }
    // The gateway's codes for a wrong username, password, session or signature are the ones
    // about credentials.
    let kind = if auth_result(&result) {
        ErrorKind::AuthFailed
    } else {
        ErrorKind::Refused
    };

    Err(
        Error::new(kind, stage, format!("the gateway answered `{result}`"))
            .with_gateway(Omidpay::NAME)
            .with_provider_code(result),
    )
}

/// Whether the gateway's result code refuses the caller's credentials or signature.
fn auth_result(result: &str) -> bool {
    const MARKERS: &[&str] = &[
        "UseridOrPass",
        "InvalidUser",
        "UserExpired",
        "UserNotActive",
        "UserTemporaryInActive",
        "UserPass",
        "InvalidPassword",
        "InvalidSession",
        "SessionIsExpired",
        "SessionGenerateError",
        "NotAllowedToService",
        "InvalidSignature",
        "InvalidToken",
        "InvalidSourceIp",
        "InvalidChannelId",
        "AASError",
    ];

    MARKERS.iter().any(|marker| result.contains(marker))
}

/// The reserve number the gateway is given: the invoice's own id, or a random one.
///
/// The PHP driver sends the invoice's uuid, which this crate's invoice doesn't carry; its own
/// transaction id takes that place.
fn reserve_number(invoice: &Invoice) -> String {
    invoice
        .transaction_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
}

/// Whether the gateway's word for a payment says the buyer backed out.
fn backed_out(callback: &Callback) -> bool {
    callback.flagged("cancel")
        || callback
            .get("state")
            .or_else(|| callback.get("status"))
            .is_some_and(|word| {
                matches!(
                    word.trim().to_ascii_lowercase().as_str(),
                    "cancelled" | "canceled" | "cancel" | "canceled by user"
                )
            })
}

/// What the buyer sees when they give up.
fn cancelled(transaction_id: &str) -> Error {
    Error::new(
        ErrorKind::UserCancelled,
        Stage::Verify,
        "the buyer left the gateway without paying",
    )
    .with_gateway(Omidpay::NAME)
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
    .with_gateway(Omidpay::NAME)
}

impl fmt::Debug for Omidpay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Omidpay")
            .field("merchant_id", &self.config.merchant_id)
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
            ("MULTIPAY_OMIDPAY_USERNAME", "u"),
            ("MULTIPAY_OMIDPAY_PASSWORD", PASSWORD),
            ("MULTIPAY_OMIDPAY_MERCHANT_ID", "1234567"),
            (
                "MULTIPAY_OMIDPAY_CALLBACK_URL",
                "https://shop.test/callback",
            ),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
    }

    /// Route the gateway's endpoints to answers, keyed by what the URL starts with.
    fn gateway(routes: Vec<(&'static str, serde_json::Value)>) -> laravel::http::client::HttpFake {
        client::fake().with("ref.sayancard.ir/*", move |request: &Request| {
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

    async fn driver() -> Omidpay {
        Omidpay::new(
            laravel::config().section::<OmidpayConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(10_000, Currency::Irt))
            .transaction_id("order-1")
    }

    fn callback() -> Callback {
        Callback::from_pairs([
            ("token", "tok-1"),
            ("RefNum", "9001"),
            ("CardMaskPan", "5022-29**-****-1569"),
        ])
    }

    fn verify_request() -> VerifyRequest {
        VerifyRequest::new("tok-1", callback()).with_invoice(invoice())
    }

    fn context() -> serde_json::Value {
        json!({ "UserId": "u", "Password": PASSWORD })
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
                    url: "https://say.shaparak.ir/_ipgw_/MainTemplate/payment/".to_owned(),
                    fields: vec![
                        ("token".to_owned(), "tok-1".to_owned()),
                        ("language".to_owned(), "fa".to_owned()),
                    ],
                    cancel_url: None,
                }
            );
            http.assert_sent(|request| {
                request.url() == TOKEN_URL
                    && request.header("accept") == Some("application/json")
                    && request.header("user-agent") == Some("")
                    && request.json::<Value>().unwrap()
                        == json!({
                            "WSContext": context(),
                            "TransType": "EN_GOODS",
                            "ReserveNum": "order-1",
                            "MerchantId": "1234567",
                            "Amount": 100_000,
                            "RedirectUrl": "https://shop.test/callback",
                        })
            });

            Driver::purchase(
                &driver().await,
                &Invoice::new().amount(Money::from_minor(10_000, Currency::Irt)),
            )
            .await
            .unwrap();
            let reserve = http.sent()[1].json::<Value>().unwrap()["ReserveNum"]
                .as_str()
                .unwrap()
                .to_owned();
            assert!(
                uuid::Uuid::parse_str(&reserve).is_ok(),
                "an invoice without an id reserves under a random uuid: {reserve}"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_verified_payment_reports_its_receipt() {
        with_env(vars(), || async {
            let http = gateway(vec![(
                VERIFY_URL,
                json!({ "Result": "erSucceed", "RefNum": "9001", "Amount": 100_000 }),
            )]);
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
            http.assert_sent(|request| {
                request.url() == VERIFY_URL
                    && request.json::<Value>().unwrap()
                        == json!({
                            "WSContext": context(),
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
                json!({ "Result": "erMts_InvalidMerchantGoodsReferenceIdLen" }),
            )]);
            let purchase = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(purchase.kind(), ErrorKind::Refused);
            assert_eq!(
                purchase.provider_code(),
                Some("erMts_InvalidMerchantGoodsReferenceIdLen")
            );
            assert_eq!(purchase.stage(), Stage::Purchase);

            for code in [
                "erAAS_InvalidUseridOrPass",
                "erAAS_UseridOrPassIsRequired",
                "erAAS_InvalidSignature",
                "erAAS_SessionIsExpired",
                "erMts_InvalidToken",
                "erMts_InvalidSignature",
                "erMts_AASError",
            ] {
                let _http = gateway(vec![(VERIFY_URL, json!({ "Result": code }))]);
                let verify = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();
                assert_eq!(verify.kind(), ErrorKind::AuthFailed, "{code}");
                assert_eq!(verify.provider_code(), Some(code));
                assert_eq!(verify.transaction_id(), Some("tok-1"));
            }

            let _http = gateway(vec![(
                VERIFY_URL,
                json!({ "Result": "erAAS_InvalidParam" }),
            )]);
            let refused = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(refused.kind(), ErrorKind::Refused);
        })
        .await;
    }

    #[tokio::test]
    async fn a_payment_the_buyer_gave_up_on_is_theirs() {
        with_env(vars(), || async {
            let http = gateway(vec![(VERIFY_URL, json!({ "Result": "erSucceed" }))]);
            let error = Driver::verify(
                &driver().await,
                &VerifyRequest::new(
                    "tok-1",
                    Callback::from_pairs([("token", "tok-1"), ("cancel", "true")]),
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

            let _http = client::fake().with("ref.sayancard.ir/*", json!({}));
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
    async fn a_paid_amount_that_differs_from_the_invoice_is_refused() {
        with_env(vars(), || async {
            let _http = gateway(vec![(
                VERIFY_URL,
                json!({ "Result": "erSucceed", "Amount": 90_000 }),
            )]);
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
        })
        .await;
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
            assert_eq!(error.gateway(), Some("omidpay"));

            // A callback's token stands in when the application saved no transaction id.
            let http = gateway(vec![(
                VERIFY_URL,
                json!({ "Result": "erSucceed", "RefNum": "9001" }),
            )]);
            let receipt = Driver::verify(&driver, &VerifyRequest::new("", callback()))
                .await
                .unwrap();
            assert_eq!(receipt.transaction_id, "tok-1");
            http.assert_sent(|request| request.json::<Value>().unwrap()["Token"] == json!("tok-1"));

            let missing = Driver::verify(
                &driver,
                &VerifyRequest::new("", Callback::from_pairs([("RefNum", "9001")])),
            )
            .await
            .unwrap_err();
            assert_eq!(missing.kind(), ErrorKind::Validation);
            assert_eq!(missing.stage(), Stage::Callback);
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_setting_is_named() {
        let names = [
            "MULTIPAY_OMIDPAY_USERNAME",
            "MULTIPAY_OMIDPAY_PASSWORD",
            "MULTIPAY_OMIDPAY_MERCHANT_ID",
            "MULTIPAY_OMIDPAY_CALLBACK_URL",
        ];
        for missing in names {
            let vars: Vec<(String, String)> = vars()
                .into_iter()
                .filter(|(name, _)| name != missing)
                .collect();
            with_env(vars, || async {
                let error = Omidpay::new(
                    laravel::config().section::<OmidpayConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{missing}");
                assert!(error.message().contains(missing), "{error}");
                assert_eq!(error.gateway(), Some("omidpay"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn debug_output_shows_no_credential() {
        with_env(vars(), || async {
            let shown = format!("{:?}", driver().await);
            assert!(shown.contains("Omidpay"));
            assert!(!shown.contains(PASSWORD) && !shown.contains("username"));
        })
        .await;
    }
}
