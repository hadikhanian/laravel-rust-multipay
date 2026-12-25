//! The `nextpay` gateway driver: Nextpay's gateway.
//!
//! It ports what Shetabit Multipay's `Nextpay` driver does: a payment asked for in tomans as a
//! form POST under the API key, a payment page the gateway's `trans_id` opens, and a form verify
//! that repeats the transaction id and the order id the callback carries.
//!
//! A payment's id is the gateway's `trans_id`, which the callback repeats.

use std::fmt;
use std::time::Duration;

use serde_json::Value;

use crate::Settings;
use crate::config::NextpayConfig;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::secret::Secret;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// The gateway's endpoints, as the PHP config names them.
const TOKEN_URL: &str = "https://nextpay.org/nx/gateway/token";
const PAYMENT_URL: &str = "https://nextpay.org/nx/gateway/payment/";
const VERIFICATION_URL: &str = "https://nextpay.org/nx/gateway/verify";

/// The code the gateway answers a payment waiting for the buyer with.
const TOKEN_ISSUED: i64 = -1;
/// The code the gateway answers a confirmed payment with.
const VERIFIED: i64 = 0;
/// The code of a payment that was called off.
const CANCELLED: i64 = -4;

/// Nextpay's payment gateway.
pub struct Nextpay {
    config: NextpayConfig,
    timeout: Duration,
}

impl Nextpay {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "nextpay";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails when the API key or the callback address is missing, naming the variable that
    /// should hold it.
    pub fn new(config: NextpayConfig, settings: &Settings) -> Result<Self> {
        if config
            .merchant_id
            .as_ref()
            .is_none_or(|key| key.expose().is_empty())
        {
            return Err(Error::config(
                "`MULTIPAY_NEXTPAY_MERCHANT_ID` is unset, so the gateway can't sign in",
            )
            .with_gateway(Self::NAME));
        }
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_NEXTPAY_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The API key every request is sent with.
    fn key(&self) -> &str {
        self.config.merchant_id.as_ref().map_or("", Secret::expose)
    }

    /// Send a form POST and read the gateway's answer.
    async fn form(
        &self,
        stage: Stage,
        stakes: Stakes,
        url: &str,
        fields: Vec<(&str, String)>,
    ) -> Result<Value> {
        let request = http::client()
            .post(url)
            .header("Accept", "application/json")
            .form(fields)
            .timeout(self.timeout);

        support::json_request(Self::NAME, stage, stakes, request).await
    }
}

impl Driver for Nextpay {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("trans_id")
            .filter(|id| !id.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `trans_id`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let toman = invoice.check()?.to_toman()?;
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_NEXTPAY_CALLBACK_URL",
            )?;
            let uuid = invoice
                .transaction_id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let mut fields = vec![
                ("api_key", self.key().to_owned()),
                ("order_id", format!("1{}", crc32(uuid.as_bytes()))),
                ("amount", toman.minor().to_string()),
                ("callback_uri", callback.to_owned()),
            ];
            for (name, detail) in OPTIONAL_DETAILS {
                if let Some(value) = detail_text(invoice, detail) {
                    fields.push((name, value));
                }
            }

            let answer = self
                .form(Stage::Purchase, Stakes::MovesNothing, TOKEN_URL, fields)
                .await?;
            let code = support::integer_of(&answer, &["code"]);
            if code != Some(TOKEN_ISSUED) {
                return Err(refused(
                    Stage::Purchase,
                    code,
                    "the gateway didn't open a payment",
                ));
            }
            let trans_id = text_of(&answer, &["trans_id"]).ok_or_else(|| {
                Error::new(
                    ErrorKind::Transient,
                    Stage::Purchase,
                    "the gateway's answer names no `trans_id`",
                )
                .with_gateway(Self::NAME)
            })?;

            Ok(PurchaseResult {
                transaction_id: trans_id.clone(),
                action: PaymentAction::Redirect(format!("{PAYMENT_URL}{trans_id}")),
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            // The callback's transaction has to be the one the application saved at purchase;
            // an unsaved payment falls back to the one the callback names.
            let stored = request.transaction_id.trim();
            let callback_id = request
                .callback
                .get("trans_id")
                .map(str::trim)
                .filter(|id| !id.is_empty());
            if let Some(named) = callback_id
                && !stored.is_empty()
                && named != stored
            {
                return Err(Error::validation(
                    Stage::Callback,
                    "the callback names another payment than the one being confirmed",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(stored));
            }
            let transaction = if stored.is_empty() {
                callback_id.unwrap_or_default()
            } else {
                stored
            };
            if transaction.is_empty() {
                return Err(
                    Error::validation(Stage::Callback, "the callback names no `trans_id`")
                        .with_gateway(Self::NAME),
                );
            }
            let transaction = transaction.to_owned();
            let toman = request
                .expected_amount()?
                .map(|amount| amount.to_toman())
                .transpose()?
                .ok_or_else(|| {
                    Error::validation(
                        Stage::Verify,
                        "a verify needs the invoice's amount, and this payment has none",
                    )
                    .with_gateway(Self::NAME)
                    .with_transaction_id(&transaction)
                })?;
            let mut fields = vec![("api_key", self.key().to_owned())];
            if let Some(order_id) = request.callback.get("order_id") {
                fields.push(("order_id", order_id.to_owned()));
            }
            fields.push(("amount", toman.minor().to_string()));
            fields.push(("trans_id", transaction.clone()));
            let answer = self
                .form(Stage::Verify, Stakes::MovesMoney, VERIFICATION_URL, fields)
                .await
                .map_err(|error| error.with_transaction_id(&transaction))?;

            let code = support::integer_of(&answer, &["code"]);
            if code != Some(VERIFIED) {
                return Err(refused(
                    Stage::Verify,
                    code,
                    "the gateway didn't confirm the payment",
                )
                .with_transaction_id(&transaction));
            }
            let mut receipt = Receipt::new(&transaction);
            receipt.reference_id = text_of(&answer, &["Shaparak_Ref_Id"]);
            // The verify answer repeats the amount in tomans, which the receipt reports in rials.
            receipt.amount = support::paid(
                Self::NAME,
                request,
                support::integer_of(&answer, &["amount"]).and_then(|toman| toman.checked_mul(10)),
            )?;
            receipt.card_pan_masked = text_of(&answer, &["card_holder"]);
            receipt.paid_at = text_of(&answer, &["created_at"]);

            Ok(receipt)
        })
    }
}

/// The invoice details the gateway takes optionally, by the name the gateway knows them.
const OPTIONAL_DETAILS: &[(&str, &str)] = &[
    ("customer_phone", "customer_phone"),
    ("custom_json_fields", "custom_json_fields"),
    ("payer_name", "payer_name"),
    ("payer_desc", "payer_desc"),
    ("auto_verify", "auto_verify"),
    ("allowed_card", "allowed_card"),
];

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

/// Text of an invoice detail, trimmed and non-empty.
fn detail_text(invoice: &Invoice, name: &str) -> Option<String> {
    support::text(invoice.get_detail(name)?)
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// Text of a field of a JSON answer, trimmed and non-empty.
fn text_of(answer: &Value, names: &[&str]) -> Option<String> {
    support::text_of(answer, names)
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// Why a gateway code isn't a plain refusal, as far as the code says.
fn kind_of(stage: Stage, code: i64) -> ErrorKind {
    match (stage, code) {
        (Stage::Verify, CANCELLED | -2) => ErrorKind::UserCancelled,
        (Stage::Verify, -25) => ErrorKind::AlreadyVerified,
        (Stage::Verify, -24) => ErrorKind::AmountMismatch,
        (Stage::Verify, -3 | -72) => ErrorKind::Transient,
        (_, -42 | -44 | -72) => ErrorKind::Transient,
        (_, -20 | -33 | -35 | -39 | -40 | -47 | -52) => ErrorKind::AuthFailed,
        _ => ErrorKind::Refused,
    }
}

/// The gateway's answer with a code it didn't accept.
fn refused(stage: Stage, code: Option<i64>, message: &str) -> Error {
    let kind = code.map_or(ErrorKind::Refused, |code| kind_of(stage, code));
    let code = code.map_or_else(|| "none".to_owned(), |code| code.to_string());
    let message = match kind {
        ErrorKind::UserCancelled => "the buyer left the gateway without paying",
        ErrorKind::AlreadyVerified => "the gateway verified this payment before",
        ErrorKind::AmountMismatch => "the gateway says another amount was paid",
        ErrorKind::AuthFailed => "the gateway refused the API key",
        ErrorKind::Transient => "the gateway couldn't reach the bank",
        _ => message,
    };
    Error::new(kind, stage, message)
        .with_gateway(Nextpay::NAME)
        .with_provider_code(code)
}

impl fmt::Debug for Nextpay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Nextpay")
            .field("callback_url", &self.config.callback_url)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use laravel::http::client;
    use serde_json::json;

    use super::*;
    use crate::drivers::testing::{settings, with_env};
    use crate::money::{Currency, Money};

    fn vars() -> Vec<(String, String)> {
        [
            ("MULTIPAY_NEXTPAY_MERCHANT_ID", "key-1"),
            (
                "MULTIPAY_NEXTPAY_CALLBACK_URL",
                "https://shop.test/callback",
            ),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
    }

    async fn driver() -> Nextpay {
        Nextpay::new(
            laravel::config().section::<NextpayConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(10_000, Currency::Irr))
            .transaction_id("order-1")
            .detail("customer_phone", "09120000000")
            .detail("payer_name", "Buyer")
            .detail("auto_verify", "yes")
    }

    fn verify_request() -> VerifyRequest {
        VerifyRequest::new(
            "trans-1",
            Callback::from_pairs([("trans_id", "trans-1"), ("order_id", "13769860079")]),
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
    async fn a_purchase_asks_for_a_payment_in_tomans() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "https://nextpay.org/nx/gateway/token",
                client::response().json(json!({ "code": -1, "trans_id": "trans-1" })),
            );
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "trans-1");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect(
                    "https://nextpay.org/nx/gateway/payment/trans-1".to_owned()
                )
            );
            http.assert_sent(|request| {
                let form = request.data();
                request.url() == "https://nextpay.org/nx/gateway/token"
                    && form["api_key"] == "key-1"
                    // PHP's `1 . crc32($uuid)`.
                    && form["order_id"] == "13769860079"
                    && form["amount"] == "1000"
                    && form["callback_uri"] == "https://shop.test/callback"
                    && form["customer_phone"] == "09120000000"
                    && form["payer_name"] == "Buyer"
                    && form["auto_verify"] == "yes"
                    && form.get("payer_desc").is_none()
            });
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
    async fn a_verified_payment_reports_its_reference() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "https://nextpay.org/nx/gateway/verify",
                client::response().json(json!({
                    "code": 0,
                    "Shaparak_Ref_Id": "ref-1",
                    "amount": 1_000,
                    "card_holder": "5022-29**-****-5020",
                    "created_at": "1404-10-04 12:00:00"
                })),
            );
            let receipt = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap();

            assert_eq!(receipt.transaction_id, "trans-1");
            assert_eq!(receipt.reference_id.as_deref(), Some("ref-1"));
            // The gateway confirms in tomans, which the receipt reports in rials.
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(10_000, Currency::Irr))
            );
            assert_eq!(
                receipt.card_pan_masked.as_deref(),
                Some("5022-29**-****-5020")
            );
            assert_eq!(receipt.paid_at.as_deref(), Some("1404-10-04 12:00:00"));
            http.assert_sent(|request| {
                let form = request.data();
                request.url() == "https://nextpay.org/nx/gateway/verify"
                    && form["api_key"] == "key-1"
                    && form["order_id"] == "13769860079"
                    && form["amount"] == "1000"
                    && form["trans_id"] == "trans-1"
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_refusal_is_reported_with_its_code() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                "https://nextpay.org/*",
                client::response().json(json!({ "code": -33 })),
            );
            let purchase = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(purchase.kind(), ErrorKind::AuthFailed);
            assert_eq!(purchase.provider_code(), Some("-33"));
            assert_eq!(purchase.stage(), Stage::Purchase);

            let _http = client::fake().with(
                "https://nextpay.org/*",
                client::response().json(json!({ "code": -37 })),
            );
            let verify = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(verify.kind(), ErrorKind::Refused);
            assert_eq!(verify.provider_code(), Some("-37"));
            assert_eq!(verify.transaction_id(), Some("trans-1"));

            let _http =
                client::fake().with("https://nextpay.org/*", client::response().status(403));
            let verify = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(verify.kind(), ErrorKind::AuthFailed);
        })
        .await;
    }

    #[tokio::test]
    async fn a_payment_called_off_is_reported_as_cancelled() {
        with_env(vars(), || async {
            for code in [-4, -2] {
                let _http = client::fake().with(
                    "https://nextpay.org/nx/gateway/verify",
                    client::response().json(json!({ "code": code })),
                );
                let error = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();
                assert!(error.is_user_cancelled(), "code {code}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn provider_codes_are_classified_beyond_a_plain_refusal() {
        with_env(vars(), || async {
            for (code, kind) in [
                (-20, ErrorKind::AuthFailed),
                (-40, ErrorKind::AuthFailed),
                (-42, ErrorKind::Transient),
                (-24, ErrorKind::AmountMismatch),
                (-25, ErrorKind::AlreadyVerified),
                (-3, ErrorKind::Transient),
            ] {
                let _http = client::fake().with(
                    "https://nextpay.org/nx/gateway/verify",
                    client::response().json(json!({ "code": code })),
                );
                let error = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();
                let code_text = code.to_string();
                assert_eq!(error.kind(), kind, "code {code}");
                assert_eq!(error.provider_code(), Some(code_text.as_str()));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_paid_amount_that_differs_from_the_invoice_is_refused() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                "https://nextpay.org/nx/gateway/verify",
                client::response().json(json!({
                    "code": 0,
                    "Shaparak_Ref_Id": "ref-1",
                    "amount": 900
                })),
            );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
            assert_eq!(error.transaction_id(), Some("trans-1"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_naming_another_transaction_is_refused_before_verifying() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "https://nextpay.org/*",
                client::response().json(json!({ "code": 0 })),
            );
            let error = Driver::verify(
                &driver().await,
                &VerifyRequest::new(
                    "trans-1",
                    Callback::from_pairs([("trans_id", "trans-2"), ("order_id", "13769860079")]),
                )
                .with_invoice(invoice()),
            )
            .await
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);
            assert_eq!(error.transaction_id(), Some("trans-1"));
            assert_eq!(http.sent().len(), 0, "nothing is confirmed");
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_verify_answer_is_uncertain_and_a_lost_purchase_is_transient() {
        with_env(vars(), || async {
            for answer in outage() {
                let _http = client::fake().with("https://nextpay.org/*", answer);
                let error = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();
                assert!(error.is_uncertain(), "{error}");
            }
            for answer in outage() {
                let _http = client::fake().with("https://nextpay.org/*", answer);
                let error = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Transient, "{error}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_verify_without_a_saved_transaction_uses_the_callbacks() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "https://nextpay.org/nx/gateway/verify",
                client::response().json(json!({ "code": 0, "Shaparak_Ref_Id": "ref-1" })),
            );
            let receipt = Driver::verify(
                &driver().await,
                &VerifyRequest::new(
                    "",
                    Callback::from_pairs([("trans_id", "trans-1"), ("order_id", "13769860079")]),
                )
                .with_invoice(invoice()),
            )
            .await
            .unwrap();

            assert_eq!(receipt.transaction_id, "trans-1");
            http.assert_sent(|request| request.data()["trans_id"] == "trans-1");
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_names_the_payment_by_its_transaction() {
        with_env(vars(), || async {
            let driver = driver().await;
            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("trans_id", "trans-1")]))
                    .unwrap(),
                "trans-1"
            );
            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::new())
                    .unwrap_err()
                    .kind(),
                ErrorKind::Validation
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_verify_without_an_amount_is_refused() {
        with_env(vars(), || async {
            let error = Driver::verify(
                &driver().await,
                &VerifyRequest::new("trans-1", Callback::new()),
            )
            .await
            .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Verify);
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_setting_is_named() {
        for missing in [
            "MULTIPAY_NEXTPAY_MERCHANT_ID",
            "MULTIPAY_NEXTPAY_CALLBACK_URL",
        ] {
            let vars: Vec<(String, String)> = vars()
                .into_iter()
                .filter(|(name, _)| name != missing)
                .collect();
            with_env(vars, || async {
                let error = Nextpay::new(
                    laravel::config().section::<NextpayConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{missing}");
                assert!(error.message().contains(missing), "{error}");
                assert_eq!(error.gateway(), Some("nextpay"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn debug_never_shows_the_api_key() {
        with_env(vars(), || async {
            let debug = format!("{:?}", driver().await);
            assert!(debug.contains("Nextpay"));
            assert!(!debug.contains("key-1"));
        })
        .await;
    }
}
