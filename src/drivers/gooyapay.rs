//! The `gooyapay` gateway driver: Gooyapay's REST gateway, which answers like Zarinpal's.
//!
//! It ports what Shetabit Multipay's `Gooyapay` driver does: a payment is asked for in tomans
//! under the merchant's code and answered with an `Authority` and status `100`, the browser is
//! sent to `startPay/{authority}`, and `PaymentVerification` confirms it by the authority and the
//! amount, answering a `RefID` and the amount the gateway saw. A callback whose `PaymentStatus`
//! isn't `OK` is a payment the buyer gave up on, as the PHP driver reads it.
//!
//! A payment's id is the gateway's `Authority`, which its callback repeats.

use std::borrow::Cow;
use std::fmt;
use std::time::Duration;

use serde_json::{Value, json};

use crate::Settings;
use crate::config::GooyapayConfig;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// Where a payment is asked for, as the PHP config's `apiPurchaseUrl` names it.
const PURCHASE_URL: &str = "https://gooyapay.ir/webservice/rest/PaymentRequest";

/// Where a payment is confirmed, as the PHP config's `apiVerificationUrl` names it.
const VERIFY_URL: &str = "https://gooyapay.ir/webservice/rest/PaymentVerification";

/// The page the buyer pays on, before the authority, as the PHP config's `apiPaymentUrl` names it.
const PAY_URL: &str = "https://gooyapay.ir/startPay/";

/// The gateway's status for a call it carried out.
const SUCCEEDED: i64 = 100;

/// The gateway's status for a payment it verified before.
const ALREADY_VERIFIED: i64 = 101;

/// The callback's word for a payment the buyer saw through.
const PAID: &str = "OK";

/// The Gooyapay payment gateway.
pub struct Gooyapay {
    config: GooyapayConfig,
    timeout: Duration,
}

impl Gooyapay {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "gooyapay";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails when the merchant's code or the callback address is missing, naming the variable
    /// that should hold it.
    pub fn new(config: GooyapayConfig, settings: &Settings) -> Result<Self> {
        if config
            .merchant_id
            .as_deref()
            .is_none_or(|merchant| merchant.trim().is_empty())
        {
            return Err(Error::config(
                "`MULTIPAY_GOOYAPAY_MERCHANT_ID` is unset, so the gateway can't be called",
            )
            .with_gateway(Self::NAME));
        }
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_GOOYAPAY_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// Send a JSON request and read the gateway's answer.
    async fn json(&self, stage: Stage, stakes: Stakes, url: &str, body: &Value) -> Result<Value> {
        let request = http::client().post(url).json(body).timeout(self.timeout);

        support::json_request(Self::NAME, stage, stakes, request).await
    }
}

impl Driver for Gooyapay {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("Authority")
            .map(str::trim)
            .filter(|authority| !authority.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `Authority`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            // The gateway counts in tomans, as the invoice does.
            let toman = invoice.check()?.to_toman()?.minor();
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_GOOYAPAY_CALLBACK_URL",
            )?;
            let reference = invoice
                .transaction_id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let answer = self
                .json(
                    Stage::Purchase,
                    Stakes::MovesNothing,
                    PURCHASE_URL,
                    &json!({
                        "MerchantID": self.merchant(),
                        "Amount": toman,
                        // The order number is the invoice's, or PHP's `crc32` of its id, as a number.
                        "InvoiceID": detail(invoice, &["orderId", "order_id"])
                            .map(|order| json!(order))
                            .unwrap_or_else(|| json!(crc32(&reference))),
                        "Description": detail(invoice, &["desc", "description"]).unwrap_or_default(),
                        "FullName": detail(invoice, &["name"]).unwrap_or_default(),
                        "Email": detail(invoice, &["mail", "email"]).unwrap_or_default(),
                        "Mobile": detail(invoice, &["mobile", "phone"]).unwrap_or_default(),
                        "CallbackURL": callback,
                    }),
                )
                .await?;
            succeeded(&answer, Stage::Purchase)?;
            let authority = support::text_of(&answer, &["Authority"])
                .map(|authority| authority.trim().to_owned())
                .filter(|authority| !authority.is_empty())
                .ok_or_else(|| unreadable(Stage::Purchase, "names no `Authority`"))?;

            Ok(PurchaseResult {
                transaction_id: authority.clone(),
                action: PaymentAction::Redirect(format!("{PAY_URL}{authority}")),
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let transaction = |error: Error| error.with_transaction_id(&request.transaction_id);
            // The gateway's word for how the buyer left the gateway comes first.
            if request.callback.get("PaymentStatus") != Some(PAID) {
                return Err(cancelled(&request.transaction_id));
            }
            let authority = self
                .extract_transaction_id(&request.callback)
                .map_err(transaction)?;
            if authority != request.transaction_id {
                return Err(transaction(Error::validation(
                    Stage::Callback,
                    "the callback names another payment than the one being confirmed",
                ))
                .with_gateway(Self::NAME));
            }
            let toman = request
                .expected_amount()?
                .map(|expected| expected.to_toman().map(|toman| toman.minor()))
                .transpose()?
                .ok_or_else(|| {
                    transaction(
                        Error::validation(
                            Stage::Verify,
                            "the invoiced amount has to be known to confirm the payment",
                        )
                        .with_gateway(Self::NAME),
                    )
                })?;
            let answer = self
                .json(
                    Stage::Verify,
                    Stakes::MovesMoney,
                    VERIFY_URL,
                    &json!({
                        "MerchantID": self.merchant(),
                        "Authority": authority,
                        "Amount": toman,
                    }),
                )
                .await
                .map_err(transaction)?;
            succeeded(&answer, Stage::Verify).map_err(transaction)?;

            let mut receipt = Receipt::new(&request.transaction_id);
            receipt.reference_id = text(&answer, &["RefID"]);
            // The verify answer repeats the amount in tomans.
            receipt.amount = support::paid(
                Self::NAME,
                request,
                support::integer_of(&answer, &["Amount"]).and_then(|toman| toman.checked_mul(10)),
            )
            .map_err(transaction)?;
            receipt.card_pan_masked = text(&answer, &["MaskCardNumber"]);
            receipt
                .details
                .insert("Authority".to_owned(), json!(authority));
            receipt.details.insert("Amount1".to_owned(), json!(toman));
            if let Some(invoice) = request
                .callback
                .get("InvoiceID")
                .filter(|invoice| !invoice.is_empty())
            {
                receipt
                    .details
                    .insert("InvoiceID1".to_owned(), json!(invoice));
            }
            for (name, from) in [
                ("InvoiceID2", "InvoiceID"),
                ("Amount2", "Amount"),
                ("CardNumber", "MaskCardNumber"),
                ("PaymentTime", "PaymentTime"),
                ("PaymenterIP", "BuyerIP"),
            ] {
                if let Some(value) = support::field(&answer, &[from]) {
                    receipt.details.insert(name.to_owned(), value.clone());
                }
            }

            Ok(receipt)
        })
    }
}

impl Gooyapay {
    /// The merchant's code every request carries.
    fn merchant(&self) -> &str {
        self.config.merchant_id.as_deref().unwrap_or("")
    }
}

/// Refuse an answer the gateway didn't mark as carried out.
fn succeeded(answer: &Value, stage: Stage) -> Result<()> {
    let Some(status) = support::integer_of(answer, &["Status"]) else {
        return Err(unreadable(stage, "names no status"));
    };
    if status == SUCCEEDED {
        return Ok(());
    }

    Err(failed(answer, stage, status))
}

/// Why a gateway status isn't a plain refusal, as far as the status code says.
fn kind_of(stage: Stage, status: i64) -> ErrorKind {
    match status {
        ALREADY_VERIFIED if stage == Stage::Verify => ErrorKind::AlreadyVerified,
        // The merchant code is unknown, inactive or not allowed to call the webservice.
        -6 | -7 | -8 | -9 | -17 => ErrorKind::AuthFailed,
        -16 if stage == Stage::Verify => ErrorKind::AmountMismatch,
        -18 | -19 if stage == Stage::Verify => ErrorKind::Uncertain,
        102 => ErrorKind::Transient,
        _ => ErrorKind::Refused,
    }
}

/// The gateway's answer with a status it didn't accept.
fn failed(answer: &Value, stage: Stage, status: i64) -> Error {
    let kind = kind_of(stage, status);
    let message = support::text_of(answer, &["Message"])
        .map(|message| message.trim().to_owned())
        .filter(|message| !message.is_empty())
        .unwrap_or_else(|| match kind {
            ErrorKind::AlreadyVerified => "the gateway verified this payment before".to_owned(),
            ErrorKind::AuthFailed => "the gateway refused the merchant's credentials".to_owned(),
            ErrorKind::AmountMismatch => "the gateway says another amount was paid".to_owned(),
            ErrorKind::Uncertain => "the gateway says the payment's status is unknown".to_owned(),
            ErrorKind::Transient => "the gateway couldn't reach the bank".to_owned(),
            _ => format!("the gateway refused the request (status {status})"),
        });

    Error::new(kind, stage, message)
        .with_gateway(Gooyapay::NAME)
        .with_provider_code(status.to_string())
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

/// The first of an invoice's text details, trimmed, or an empty text.
fn detail<'a>(invoice: &'a Invoice, names: &[&str]) -> Option<Cow<'a, str>> {
    support::detail(invoice, names)
        .and_then(support::text)
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
        .map(Cow::from)
}

/// A trimmed text field of the gateway's answer, when it isn't empty.
fn text(answer: &Value, names: &[&str]) -> Option<String> {
    support::text_of(answer, names)
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// The gateway's answer can't be read at this step.
fn unreadable(stage: Stage, what: &str) -> Error {
    Error::new(
        if stage.moves_money() {
            ErrorKind::Uncertain
        } else {
            ErrorKind::Transient
        },
        stage,
        format!("the gateway's answer {what}"),
    )
    .with_gateway(Gooyapay::NAME)
}

/// What the buyer sees when they give up.
fn cancelled(transaction_id: &str) -> Error {
    Error::new(
        ErrorKind::UserCancelled,
        Stage::Verify,
        "the buyer left the gateway without paying",
    )
    .with_gateway(Gooyapay::NAME)
    .with_transaction_id(transaction_id)
}

impl fmt::Debug for Gooyapay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Gooyapay")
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

    const MERCHANT: &str = "merchant-s3cr3t";

    fn vars() -> Vec<(String, String)> {
        [
            ("MULTIPAY_GOOYAPAY_MERCHANT_ID", MERCHANT),
            (
                "MULTIPAY_GOOYAPAY_CALLBACK_URL",
                "https://shop.test/callback",
            ),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
    }

    async fn driver() -> Gooyapay {
        Gooyapay::new(
            laravel::config().section::<GooyapayConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(10_000, Currency::Irt))
            .transaction_id("order-1")
            .detail("mobile", "09120000000")
            .detail("name", "Buyer")
            .detail("desc", "A book")
    }

    fn callback(status: &str) -> Callback {
        Callback::from_pairs([
            ("PaymentStatus", status),
            ("Authority", "auth-1"),
            ("InvoiceID", "1001"),
        ])
    }

    fn verify_request() -> VerifyRequest {
        VerifyRequest::new("auth-1", callback("OK")).with_invoice(invoice())
    }

    fn outage() -> Vec<client::FakeHandler> {
        [
            client::FakeHandler::from(client::response().status(500)),
            client::failed_connection(),
        ]
        .into()
    }

    #[test]
    fn crc32_matches_phps() {
        assert_eq!(crc32("a"), 0xE8B7_BE43);
        assert_eq!(crc32("123456789"), 0xCBF4_3926);
        assert_eq!(crc32(""), 0);
    }

    #[tokio::test]
    async fn a_purchase_asks_for_a_payment_in_tomans() {
        with_env(vars(), || async {
            let http = client::fake().with(
                PURCHASE_URL,
                client::response().json(json!({ "Status": 100, "Authority": "auth-1" })),
            );
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "auth-1");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect("https://gooyapay.ir/startPay/auth-1".to_owned())
            );
            http.assert_sent(|request| {
                request.url() == PURCHASE_URL
                    && request
                        .header("content-type")
                        .is_some_and(|kind| kind.starts_with("application/json"))
                    && request.json::<Value>().unwrap()
                        == json!({
                            "MerchantID": MERCHANT,
                            "Amount": 10_000,
                            "InvoiceID": crc32("order-1"),
                            "Description": "A book",
                            "FullName": "Buyer",
                            "Email": "",
                            "Mobile": "09120000000",
                            "CallbackURL": "https://shop.test/callback",
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_verified_payment_reports_its_reference_amount_and_card() {
        with_env(vars(), || async {
            let http = client::fake().with(
                VERIFY_URL,
                client::response().json(
                    json!({ "Status": 100, "RefID": "ref-1", "Amount": 10_000, "MaskCardNumber": "5022-29**-1569", "InvoiceID": 1001 }),
                ),
            );
            let receipt = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap();

            assert_eq!(receipt.transaction_id, "auth-1");
            assert_eq!(receipt.reference_id.as_deref(), Some("ref-1"));
            // The gateway confirms in tomans, which the receipt reports in rials.
            assert_eq!(receipt.amount, Some(Money::from_minor(100_000, Currency::Irr)));
            assert_eq!(receipt.card_pan_masked.as_deref(), Some("5022-29**-1569"));
            assert_eq!(receipt.get_detail("Authority"), Some(&json!("auth-1")));
            assert_eq!(receipt.get_detail("InvoiceID1"), Some(&json!("1001")));
            assert_eq!(receipt.get_detail("InvoiceID2"), Some(&json!(1001)));
            assert_eq!(receipt.get_detail("Amount1"), Some(&json!(10_000)));
            assert_eq!(receipt.get_detail("Amount2"), Some(&json!(10_000)));
            http.assert_sent(|request| {
                request.url() == VERIFY_URL
                    && request.json::<Value>().unwrap()
                        == json!({ "MerchantID": MERCHANT, "Authority": "auth-1", "Amount": 10_000 })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_refused_status_is_reported_with_its_code() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                PURCHASE_URL,
                client::response().json(json!({ "Status": -1, "Message": "amount is too low" })),
            );
            let purchase = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(purchase.kind(), ErrorKind::Refused);
            assert_eq!(purchase.provider_code(), Some("-1"));
            assert!(
                purchase.message().contains("amount is too low"),
                "{purchase}"
            );

            let _http = client::fake().with(
                VERIFY_URL,
                client::response().json(json!({ "Status": 101, "Message": "already verified" })),
            );
            let verify = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(verify.kind(), ErrorKind::AlreadyVerified);
            assert_eq!(verify.provider_code(), Some("101"));
            assert_eq!(verify.transaction_id(), Some("auth-1"));

            let _http = client::fake().with(
                VERIFY_URL,
                client::response()
                    .status(400)
                    .json(json!({ "Message": "bad merchant" })),
            );
            let refused = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(refused.kind(), ErrorKind::Refused);
        })
        .await;
    }

    #[tokio::test]
    async fn provider_codes_are_classified_beyond_a_plain_refusal() {
        with_env(vars(), || async {
            for (status, kind) in [
                (-6, ErrorKind::AuthFailed),
                (-7, ErrorKind::AuthFailed),
                (-9, ErrorKind::AuthFailed),
                (-16, ErrorKind::AmountMismatch),
                (-18, ErrorKind::Uncertain),
                (-19, ErrorKind::Uncertain),
                (102, ErrorKind::Transient),
            ] {
                let _http = client::fake().with(
                    VERIFY_URL,
                    client::response().json(json!({ "Status": status })),
                );
                let error = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();
                let code = status.to_string();
                assert_eq!(error.kind(), kind, "status {status}");
                assert_eq!(error.provider_code(), Some(code.as_str()));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_that_isnt_ok_or_names_another_payment_gave_up_or_is_invalid() {
        with_env(vars(), || async {
            let driver = driver().await;
            let http = client::fake().with(
                VERIFY_URL,
                client::response().json(json!({ "Status": 100, "RefID": "ref-1" })),
            );

            for status in ["NOK", ""] {
                let error = Driver::verify(
                    &driver,
                    &VerifyRequest::new("auth-1", callback(status)).with_invoice(invoice()),
                )
                .await
                .unwrap_err();
                assert!(error.is_user_cancelled(), "{status}");
                assert_eq!(error.transaction_id(), Some("auth-1"));
            }
            let other = Driver::verify(
                &driver,
                &VerifyRequest::new(
                    "auth-1",
                    Callback::from_pairs([("PaymentStatus", "OK"), ("Authority", "auth-2")]),
                )
                .with_invoice(invoice()),
            )
            .await
            .unwrap_err();
            assert_eq!(other.kind(), ErrorKind::Validation);
            assert_eq!(other.stage(), Stage::Callback);
            assert_eq!(http.sent().len(), 0, "nothing is confirmed");

            let unnamed = Driver::verify(
                &driver,
                &VerifyRequest::new("auth-1", Callback::from_pairs([("PaymentStatus", "OK")])),
            )
            .await
            .unwrap_err();
            assert_eq!(unnamed.kind(), ErrorKind::Validation);
            assert_eq!(unnamed.stage(), Stage::Callback);
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_verify_is_uncertain_and_a_lost_purchase_is_transient() {
        with_env(vars(), || async {
            for answer in outage() {
                let _http = client::fake().with("https://gooyapay.ir/*", answer);
                let driver = driver().await;
                let verify = Driver::verify(&driver, &verify_request())
                    .await
                    .unwrap_err();
                assert!(verify.is_uncertain(), "{verify}");
                assert_eq!(verify.transaction_id(), Some("auth-1"));

                let purchase = Driver::purchase(&driver, &invoice()).await.unwrap_err();
                assert_eq!(purchase.kind(), ErrorKind::Transient, "{purchase}");
            }

            let _http = client::fake().with(
                VERIFY_URL,
                client::response().json(json!({ "RefID": "ref-1" })),
            );
            let silent = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert!(
                silent.is_uncertain(),
                "an answer with no status confirms nothing"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_paid_amount_that_differs_from_the_invoice_is_refused() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                VERIFY_URL,
                client::response().json(json!({ "Status": 100, "Amount": 9_000 })),
            );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
            assert_eq!(error.transaction_id(), Some("auth-1"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_names_the_payment_by_its_authority() {
        with_env(vars(), || async {
            let driver = driver().await;

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("Authority", "auth-1")]))
                    .unwrap(),
                "auth-1"
            );
            let error = driver.extract_transaction_id(&Callback::new()).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);
            assert_eq!(error.gateway(), Some("gooyapay"));

            let _http = client::fake().with(
                VERIFY_URL,
                client::response().json(json!({ "Status": 100 })),
            );
            let unknown = Driver::verify(&driver, &VerifyRequest::new("auth-1", callback("OK")))
                .await
                .unwrap_err();
            assert_eq!(
                unknown.kind(),
                ErrorKind::Validation,
                "the amount to confirm has to be known"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_setting_is_named() {
        for missing in [
            "MULTIPAY_GOOYAPAY_MERCHANT_ID",
            "MULTIPAY_GOOYAPAY_CALLBACK_URL",
        ] {
            let vars: Vec<(String, String)> = vars()
                .into_iter()
                .filter(|(name, _)| name != missing)
                .collect();
            with_env(vars, || async {
                let error = Gooyapay::new(
                    laravel::config().section::<GooyapayConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{missing}");
                assert!(error.message().contains(missing), "{error}");
                assert_eq!(error.gateway(), Some("gooyapay"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn debug_never_shows_the_merchant_code() {
        with_env(vars(), || async {
            let shown = format!("{:?}", driver().await);
            assert!(shown.contains("Gooyapay"));
            assert!(!shown.contains(MERCHANT));
        })
        .await;
    }
}
