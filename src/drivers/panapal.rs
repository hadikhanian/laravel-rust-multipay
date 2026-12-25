//! The `panapal` gateway driver: Paanapardakht's REST gateway.
//!
//! It ports what Shetabit Multipay's `Panapal` driver does: a payment asked for in tomans as a
//! JSON POST under the merchant code, a payment page the gateway's `Authority` opens, and a JSON
//! verify that repeats the authority and the amount, which the callback's `PaymentStatus` has
//! to have said `OK` for.
//!
//! A payment's id is the gateway's `Authority`, which the callback repeats.

use std::borrow::Cow;
use std::fmt;
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::Settings;
use crate::config::PanapalConfig;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// The gateway's endpoints, as the PHP config names them: a payment is asked for at
/// `PaymentRequest`, started at `startPay/{authority}` and confirmed at `PaymentVerification`.
const PURCHASE_URL: &str = "https://paanapardakht.com/webservice/rest/PaymentRequest";
const PAYMENT_URL: &str = "https://paanapardakht.com/startPay/";
const VERIFICATION_URL: &str = "https://paanapardakht.com/webservice/rest/PaymentVerification";

/// The status the gateway answers a successful request with.
const OK: i64 = 100;
/// The status of a payment that was verified before.
const ALREADY_VERIFIED: i64 = 101;

/// Paanapardakht's payment gateway.
pub struct Panapal {
    config: PanapalConfig,
    timeout: Duration,
}

impl Panapal {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "panapal";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails when the merchant code or the callback address is missing, naming the variable that
    /// should hold it.
    pub fn new(config: PanapalConfig, settings: &Settings) -> Result<Self> {
        if config
            .merchant_id
            .as_ref()
            .is_none_or(|merchant| merchant.is_empty())
        {
            return Err(Error::config(
                "`MULTIPAY_PANAPAL_MERCHANT_ID` is unset, so the gateway can't sign in",
            )
            .with_gateway(Self::NAME));
        }
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_PANAPAL_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The merchant code every request is sent with.
    fn merchant(&self) -> &str {
        self.config.merchant_id.as_deref().unwrap_or_default()
    }

    /// Send a JSON POST and read the gateway's answer.
    async fn json(&self, stage: Stage, stakes: Stakes, url: &str, body: &Value) -> Result<Value> {
        let request = http::client()
            .post(url)
            .header("Accept", "application/json")
            .json(body)
            .timeout(self.timeout);

        support::json_request(Self::NAME, stage, stakes, request).await
    }
}

impl Driver for Panapal {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("Authority")
            .filter(|id| !id.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `Authority`")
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
                "MULTIPAY_PANAPAL_CALLBACK_URL",
            )?;
            let answer = self
                .json(
                    Stage::Purchase,
                    Stakes::MovesNothing,
                    PURCHASE_URL,
                    &json!({
                        "MerchantID": self.merchant(),
                        "Amount": toman.minor(),
                        "InvoiceID": order_id(invoice)?,
                        "Description": text(invoice, &["desc", "description"]),
                        "FullName": text(invoice, &["name"]),
                        "Email": text(invoice, &["mail", "email"]),
                        "Mobile": text(invoice, &["mobile", "phone"]),
                        "CallbackURL": callback,
                    }),
                )
                .await?;
            let Some(status) = support::integer_of(&answer, &["Status"]) else {
                return Err(Error::new(
                    ErrorKind::Transient,
                    Stage::Purchase,
                    "the gateway's answer names no status",
                )
                .with_gateway(Self::NAME));
            };
            if status != OK {
                return Err(failed(
                    Stage::Purchase,
                    status,
                    "the gateway didn't open a payment",
                ));
            }
            let authority = text_of(&answer, &["Authority"]).ok_or_else(|| {
                Error::new(
                    ErrorKind::Transient,
                    Stage::Purchase,
                    "the gateway's answer names no `Authority`",
                )
                .with_gateway(Self::NAME)
            })?;

            Ok(PurchaseResult {
                action: PaymentAction::Redirect(format!("{PAYMENT_URL}{authority}")),
                transaction_id: authority,
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            if request.callback.get("PaymentStatus") != Some("OK") {
                return Err(Error::new(
                    ErrorKind::UserCancelled,
                    Stage::Callback,
                    "the buyer left the gateway without paying",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(&request.transaction_id));
            }
            // The callback's authority has to be the one the application saved at purchase.
            match request.callback.get("Authority") {
                Some(authority) if authority == request.transaction_id => {}
                _ => {
                    return Err(Error::validation(
                        Stage::Callback,
                        "the callback's `Authority` isn't the authority saved at purchase",
                    )
                    .with_gateway(Self::NAME)
                    .with_transaction_id(&request.transaction_id));
                }
            }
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
                    .with_transaction_id(&request.transaction_id)
                })?;
            let answer = self
                .json(
                    Stage::Verify,
                    Stakes::MovesMoney,
                    VERIFICATION_URL,
                    &json!({
                        "MerchantID": self.merchant(),
                        "Authority": request.transaction_id,
                        "Amount": toman.minor(),
                    }),
                )
                .await
                .map_err(|error| error.with_transaction_id(&request.transaction_id))?;

            let Some(status) = support::integer_of(&answer, &["Status"]) else {
                return Err(Error::new(
                    ErrorKind::Uncertain,
                    Stage::Verify,
                    "the gateway's answer names no status",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(&request.transaction_id));
            };
            if status != OK {
                return Err(failed(
                    Stage::Verify,
                    status,
                    "the gateway didn't confirm the payment",
                )
                .with_transaction_id(&request.transaction_id));
            }

            let mut receipt = Receipt::new(&request.transaction_id);
            receipt.reference_id = text_of(&answer, &["RefID"]);
            // The verify answer repeats the amount in tomans.
            receipt.amount = support::paid(
                Self::NAME,
                request,
                support::integer_of(&answer, &["Amount"]).and_then(|toman| toman.checked_mul(10)),
            )?;
            receipt.card_pan_masked = text_of(&answer, &["MaskCardNumber"]);
            receipt
                .details
                .insert("Authority".to_owned(), json!(request.transaction_id));
            receipt
                .details
                .insert("Amount1".to_owned(), json!(toman.minor()));
            if let Some(invoice) = request
                .callback
                .get("InvoiceID")
                .filter(|invoice| !invoice.is_empty())
            {
                receipt
                    .details
                    .insert("InvoiceID1".to_owned(), json!(invoice));
            }
            for (name, field) in [
                ("InvoiceID2", "InvoiceID"),
                ("Amount2", "Amount"),
                ("CardNumber", "MaskCardNumber"),
                ("PaymentTime", "PaymentTime"),
                ("PaymenterIP", "BuyerIP"),
            ] {
                if let Some(value) = support::field(&answer, &[field]) {
                    receipt.details.insert(name.to_owned(), value.clone());
                }
            }

            Ok(receipt)
        })
    }
}

/// The order id the gateway is asked under: the invoice's `orderId` or `order_id` detail, or else
/// the magnitude of the first 64 bits of the SHA-256 of the order's id, as PHP's `unpack('J', …)`
/// and `abs()` read them, followed by a random four-digit number.
fn order_id(invoice: &Invoice) -> Result<String> {
    let detail = text(invoice, &["orderId", "order_id"]).trim().to_owned();
    if !detail.is_empty() {
        return Ok(detail);
    }
    let uuid = invoice
        .transaction_id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
        .replace('-', "");
    let digest = Sha256::digest(uuid.as_bytes());
    // PHP's `unpack('J', …)` reads the first 64 bits as a signed big-endian integer, and
    // `abs()` turns a negative one into its magnitude.
    let hash = i64::from_be_bytes(digest[..8].try_into().unwrap_or([0; 8])).unsigned_abs();
    getrandom::u32()
        .map(|draw| format!("{hash}{}", 1_000 + draw % 9_000))
        .map_err(|_| {
            Error::new(
                ErrorKind::Transient,
                Stage::Purchase,
                "the system's random numbers weren't available",
            )
            .with_gateway(Panapal::NAME)
        })
}

/// Text of an invoice detail, by the first of these names the invoice has, or `""`.
fn text<'a>(invoice: &'a Invoice, names: &[&str]) -> Cow<'a, str> {
    support::text(support::detail(invoice, names).unwrap_or(&Value::Null)).unwrap_or_default()
}

/// Text of a field of a JSON answer, trimmed and non-empty.
fn text_of(answer: &Value, names: &[&str]) -> Option<String> {
    support::text_of(answer, names)
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// Why a gateway status isn't a plain refusal, as far as the status code says.
fn kind_of(stage: Stage, status: i64) -> ErrorKind {
    match (stage, status) {
        (Stage::Verify, ALREADY_VERIFIED) => ErrorKind::AlreadyVerified,
        (Stage::Verify, -16) => ErrorKind::AmountMismatch,
        (_, -6 | -7 | -8 | -9 | -17 | -26) => ErrorKind::AuthFailed,
        (Stage::Verify, -18 | -19) => ErrorKind::Uncertain,
        (_, 102) => ErrorKind::Transient,
        _ => ErrorKind::Refused,
    }
}

/// The gateway's answer with a status it didn't accept.
fn failed(stage: Stage, status: i64, message: &str) -> Error {
    let kind = kind_of(stage, status);
    let message = match kind {
        ErrorKind::AlreadyVerified => "the gateway verified this payment before",
        ErrorKind::AmountMismatch => "the gateway says another amount was paid",
        ErrorKind::AuthFailed => "the gateway refused the merchant's credentials",
        ErrorKind::Uncertain => "the gateway says the payment's status is unknown",
        ErrorKind::Transient => "the gateway couldn't be reached",
        _ => message,
    };
    Error::new(kind, stage, message)
        .with_gateway(Panapal::NAME)
        .with_provider_code(status.to_string())
}

impl fmt::Debug for Panapal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Panapal")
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

    fn vars() -> Vec<(String, String)> {
        [
            ("MULTIPAY_PANAPAL_MERCHANT_ID", "merchant-1"),
            (
                "MULTIPAY_PANAPAL_CALLBACK_URL",
                "https://shop.test/callback",
            ),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
    }

    async fn driver() -> Panapal {
        Panapal::new(
            laravel::config().section::<PanapalConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(10_000, Currency::Irr))
            .transaction_id("order-1")
            .detail("name", "Buyer")
            .detail("mobile", "09120000000")
            .detail("description", "An order")
    }

    fn verify_request() -> VerifyRequest {
        VerifyRequest::new(
            "auth-1",
            Callback::from_pairs([
                ("PaymentStatus", "OK"),
                ("Authority", "auth-1"),
                ("InvoiceID", "842140288160000396"),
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

    #[tokio::test]
    async fn a_purchase_asks_for_a_payment_in_tomans() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "https://paanapardakht.com/webservice/rest/PaymentRequest",
                client::response().json(json!({ "Status": 100, "Authority": "auth-1" })),
            );
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "auth-1");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect("https://paanapardakht.com/startPay/auth-1".to_owned())
            );
            // PHP: `abs(unpack('J', sha256(uuid))[1]) . random_int(1000, 9999)`.
            const HASH: &str = "22266222688808307";
            http.assert_sent(|request| {
                let body = request.json::<Value>().unwrap();
                let invoice_id = body["InvoiceID"].as_str().unwrap();
                request.url() == "https://paanapardakht.com/webservice/rest/PaymentRequest"
                    && request.header("content-type") == Some("application/json")
                    && invoice_id.strip_prefix(HASH).is_some_and(|tail| {
                        (4 == tail.len()) && tail.bytes().all(|byte| byte.is_ascii_digit())
                    })
                    && body
                        == json!({
                            "MerchantID": "merchant-1",
                            "Amount": 1_000,
                            "InvoiceID": invoice_id,
                            "Description": "An order",
                            "FullName": "Buyer",
                            "Email": "",
                            "Mobile": "09120000000",
                            "CallbackURL": "https://shop.test/callback",
                        })
            });
        })
        .await;
    }

    #[test]
    fn an_invoice_can_name_its_own_order_id() {
        assert_eq!(order_id(&invoice().detail("order_id", "77")).unwrap(), "77");
    }

    #[tokio::test]
    async fn a_verified_payment_reports_its_card_and_amount() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "https://paanapardakht.com/webservice/rest/PaymentVerification",
                client::response().json(json!({
                    "Status": 100, "RefID": "ref-1", "InvoiceID": "842140288160000396",
                    "Amount": 1000, "MaskCardNumber": "603799-**-5546", "PaymentTime": "12:00", "BuyerIP": "1.2.3.4"
                })),
            );
            let receipt = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap();

            assert_eq!(receipt.transaction_id, "auth-1");
            assert_eq!(receipt.reference_id.as_deref(), Some("ref-1"));
            assert_eq!(receipt.card_pan_masked.as_deref(), Some("603799-**-5546"));
            assert_eq!(receipt.amount, Some(Money::from_minor(10_000, Currency::Irr)));
            assert_eq!(receipt.get_detail("Authority"), Some(&json!("auth-1")));
            assert_eq!(
                receipt.get_detail("InvoiceID1"),
                Some(&json!("842140288160000396"))
            );
            assert_eq!(
                receipt.get_detail("InvoiceID2"),
                Some(&json!("842140288160000396"))
            );
            assert_eq!(receipt.get_detail("Amount1"), Some(&json!(1_000)));
            assert_eq!(receipt.get_detail("Amount2"), Some(&json!(1_000)));
            assert_eq!(
                receipt.get_detail("CardNumber"),
                Some(&json!("603799-**-5546"))
            );
            assert_eq!(receipt.get_detail("PaymentTime"), Some(&json!("12:00")));
            assert_eq!(receipt.get_detail("PaymenterIP"), Some(&json!("1.2.3.4")));
            http.assert_sent(|request| {
                request.url() == "https://paanapardakht.com/webservice/rest/PaymentVerification"
                    && request.json::<Value>().unwrap()
                        == json!({
                            "MerchantID": "merchant-1",
                            "Authority": "auth-1",
                            "Amount": 1_000,
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_refusal_is_reported_with_its_status() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                "https://paanapardakht.com/*",
                client::response().json(json!({ "Status": -7 })),
            );
            let purchase = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(purchase.kind(), ErrorKind::AuthFailed);
            assert_eq!(purchase.provider_code(), Some("-7"));
            assert_eq!(purchase.stage(), Stage::Purchase);

            let _http = client::fake().with(
                "https://paanapardakht.com/*",
                client::response().json(json!({ "Status": -16 })),
            );
            let verify = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(verify.kind(), ErrorKind::AmountMismatch);
            assert_eq!(verify.provider_code(), Some("-16"));
            assert_eq!(verify.transaction_id(), Some("auth-1"));

            let _http = client::fake().with(
                "https://paanapardakht.com/*",
                client::response().json(json!({ "Status": 101 })),
            );
            let verify = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(verify.kind(), ErrorKind::AlreadyVerified);

            let _http = client::fake().with(
                "https://paanapardakht.com/*",
                client::response().status(401),
            );
            let verify = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(verify.kind(), ErrorKind::AuthFailed);
        })
        .await;
    }

    #[tokio::test]
    async fn provider_codes_are_classified_beyond_a_plain_refusal() {
        with_env(vars(), || async {
            for (status, kind) in [
                (-6, ErrorKind::AuthFailed),
                (-9, ErrorKind::AuthFailed),
                (-19, ErrorKind::Uncertain),
                (-18, ErrorKind::Uncertain),
                (102, ErrorKind::Transient),
            ] {
                let _http = client::fake().with(
                    "https://paanapardakht.com/webservice/rest/PaymentVerification",
                    client::response().json(json!({ "Status": status })),
                );
                let error = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();
                let code = status.to_string();
                assert_eq!(error.kind(), kind, "status {status}");
                assert_eq!(error.provider_code(), Some(code.as_str()));
            }

            let _http = client::fake().with(
                "https://paanapardakht.com/webservice/rest/PaymentVerification",
                client::response().json(json!({})),
            );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Uncertain);
            assert_eq!(error.transaction_id(), Some("auth-1"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_buyer_who_did_not_pay_is_reported_as_cancelled() {
        with_env(vars(), || async {
            let error = Driver::verify(
                &driver().await,
                &VerifyRequest::new(
                    "auth-1",
                    Callback::from_pairs([("PaymentStatus", "NOK"), ("Authority", "auth-1")]),
                ),
            )
            .await
            .unwrap_err();
            assert!(error.is_user_cancelled());
            assert_eq!(error.transaction_id(), Some("auth-1"));

            let other = Driver::verify(
                &driver().await,
                &VerifyRequest::new(
                    "auth-1",
                    Callback::from_pairs([("PaymentStatus", "OK"), ("Authority", "auth-2")]),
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
    async fn a_lost_verify_answer_is_uncertain_and_a_lost_purchase_is_transient() {
        with_env(vars(), || async {
            for answer in outage() {
                let _http = client::fake().with("https://paanapardakht.com/*", answer);
                let error = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();
                assert!(error.is_uncertain(), "{error}");
            }
            for answer in outage() {
                let _http = client::fake().with("https://paanapardakht.com/*", answer);
                let error = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Transient, "{error}");
            }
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
    async fn a_paid_amount_that_differs_from_the_invoice_is_refused() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                "https://paanapardakht.com/webservice/rest/PaymentVerification",
                client::response().json(json!({ "Status": 100, "Amount": 900 })),
            );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_setting_is_named() {
        for missing in [
            "MULTIPAY_PANAPAL_MERCHANT_ID",
            "MULTIPAY_PANAPAL_CALLBACK_URL",
        ] {
            let vars: Vec<(String, String)> = vars()
                .into_iter()
                .filter(|(name, _)| name != missing)
                .collect();
            with_env(vars, || async {
                let error = Panapal::new(
                    laravel::config().section::<PanapalConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{missing}");
                assert!(error.message().contains(missing), "{error}");
                assert_eq!(error.gateway(), Some("panapal"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn debug_never_shows_the_merchant_code() {
        with_env(vars(), || async {
            let debug = format!("{:?}", driver().await);
            assert!(debug.contains("Panapal"));
            assert!(!debug.contains("merchant-1"));
        })
        .await;
    }
}
