//! The `irandargah` gateway driver: Dargaah's REST gateway.
//!
//! It ports what Shetabit Multipay's `IranDargah` driver does: a payment asked for in rials as a
//! form POST under the merchant code, a payment page the gateway's `authority` opens, and a JSON
//! verify that repeats the authority and the order id the callback carries.
//!
//! A payment's id is the gateway's `authority`, which the callback repeats.

use std::borrow::Cow;
use std::fmt;
use std::time::Duration;

use serde_json::{Value, json};

use crate::Settings;
use crate::config::IranDargahConfig;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::money::Money;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// The gateway's endpoints, as the PHP config names them: a payment is asked for at `payment`,
/// started at `ird/startpay/{authority}` and confirmed at `verification`.
const API: &str = "https://dargaah.com";
const SANDBOX_API: &str = "https://dargaah.com/sandbox";

/// The status the gateway answers a successful purchase with.
const PURCHASED: i64 = 200;
/// The status the gateway answers a successful payment and verify with.
const PAID: i64 = 100;
/// The status of a payment that was verified before.
const ALREADY_VERIFIED: i64 = 101;
/// The status of a payment the buyer walked away from.
const CANCELLED: i64 = -1;

/// Dargaah's payment gateway.
pub struct IranDargah {
    config: IranDargahConfig,
    timeout: Duration,
}

impl IranDargah {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "irandargah";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails when the merchant code or the callback address is missing, naming the variable that
    /// should hold it.
    pub fn new(config: IranDargahConfig, settings: &Settings) -> Result<Self> {
        if config
            .merchant_id
            .as_ref()
            .is_none_or(|merchant| merchant.is_empty())
        {
            return Err(Error::config(
                "`MULTIPAY_IRANDARGAH_MERCHANT_ID` is unset, so the gateway can't sign in",
            )
            .with_gateway(Self::NAME));
        }
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_IRANDARGAH_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// Whether the driver talks to the sandbox.
    fn sandbox(&self) -> bool {
        self.config.sandbox == Some(true)
    }

    /// A sandbox or live endpoint.
    fn url(&self, live: &'static str, sandbox: &'static str) -> &'static str {
        if self.sandbox() { sandbox } else { live }
    }

    /// The merchant code every request is sent with.
    fn merchant(&self) -> &str {
        self.config.merchant_id.as_deref().unwrap_or_default()
    }

    /// The invoice's amount in rials, which is what the gateway counts in.
    fn rial(invoice: &Invoice) -> Result<Money> {
        invoice.check()?.to_rial()
    }
}

impl Driver for IranDargah {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("authority")
            .filter(|id| !id.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `authority`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_IRANDARGAH_CALLBACK_URL",
            )?;
            let order_id = invoice
                .transaction_id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let mut form = vec![
                ("merchantID", self.merchant().to_owned()),
                ("amount", Self::rial(invoice)?.minor().to_string()),
                ("callbackURL", callback.to_owned()),
                ("orderId", order_id),
            ];
            // The gateway takes the optional details only when the invoice carries them.
            for name in ["cardNumber", "mobile", "description"] {
                if let Some(value) = text_detail(invoice, &[name]) {
                    form.push((name, value));
                }
            }
            let base = self.url(API, SANDBOX_API);
            let request = http::client()
                .post(format!("{base}/payment"))
                .header("Accept", "application/json")
                .form(form)
                .timeout(self.timeout);

            let answer =
                support::json_request(Self::NAME, Stage::Purchase, Stakes::MovesNothing, request)
                    .await?;
            let Some(status) = support::integer_of(&answer, &["status"]) else {
                return Err(unreadable(Stage::Purchase, "names no status"));
            };
            if status != PURCHASED {
                return Err(refused(
                    Stage::Purchase,
                    Some(status),
                    "the gateway didn't open a payment",
                ));
            }
            let authority = support::text_of(&answer, &["authority"])
                .filter(|authority| !authority.trim().is_empty())
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Transient,
                        Stage::Purchase,
                        "the gateway's answer names no authority",
                    )
                    .with_gateway(Self::NAME)
                })?;

            Ok(PurchaseResult {
                transaction_id: authority.to_string(),
                action: PaymentAction::Redirect(format!("{base}/ird/startpay/{authority}")),
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let status = callback_status(&request.callback)?;
            if status != PAID {
                return Err(refused(
                    Stage::Callback,
                    Some(status),
                    "the gateway didn't confirm the payment",
                )
                .with_transaction_id(&request.transaction_id));
            }
            // The callback's authority has to be the one the application saved at purchase;
            // an unsaved payment falls back to the one the callback names.
            let stored = request.transaction_id.trim();
            let callback_authority = request
                .callback
                .get("authority")
                .map(str::trim)
                .filter(|authority| !authority.is_empty());
            if let Some(named) = callback_authority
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
            let authority = if stored.is_empty() {
                callback_authority.unwrap_or_default()
            } else {
                stored
            };
            if authority.is_empty() {
                return Err(Error::validation(
                    Stage::Callback,
                    "the callback names no `authority`",
                )
                .with_gateway(Self::NAME));
            }
            let Some(expected) = request.expected_amount()? else {
                return Err(Error::validation(
                    Stage::Verify,
                    "a verify needs the invoice's amount, and this payment has none",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(authority));
            };
            let amount = expected.to_rial()?;
            let answer = self
                .json(
                    Stage::Verify,
                    Stakes::MovesMoney,
                    &format!("{}/verification", self.url(API, SANDBOX_API)),
                    &json!({
                        "merchantID": self.merchant(),
                        "authority": authority,
                        "amount": amount.minor(),
                        "orderId": request
                            .callback
                            .get("orderId")
                            .map_or(Value::Null, |id| Value::String(id.to_owned())),
                    }),
                )
                .await
                .map_err(|error| error.with_transaction_id(authority))?;

            let Some(status) = support::integer_of(&answer, &["status"]) else {
                return Err(
                    unreadable(Stage::Verify, "names no status").with_transaction_id(authority)
                );
            };
            if status != PAID {
                return Err(refused(
                    Stage::Verify,
                    Some(status),
                    "the gateway didn't confirm the payment",
                )
                .with_transaction_id(authority));
            }

            let mut receipt = Receipt::new(authority);
            receipt.reference_id = text_detail_of(&answer, &["refId"]).map(String::from);
            receipt.card_pan_masked = text_detail_of(&answer, &["cardNumber"]).map(String::from);
            for (name, field) in [
                ("message", "message"),
                ("status", "status"),
                ("refId", "refId"),
                ("orderId", "orderId"),
                ("cardNumber", "cardNumber"),
            ] {
                if let Some(value) = support::field(&answer, &[field]) {
                    receipt.details.insert(name.to_owned(), value.clone());
                }
            }

            Ok(receipt)
        })
    }
}

impl IranDargah {
    /// Send a JSON request and read the gateway's answer.
    async fn json(&self, stage: Stage, stakes: Stakes, url: &str, body: &Value) -> Result<Value> {
        let request = http::client()
            .post(url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .json(body)
            .timeout(self.timeout);

        support::json_request(Self::NAME, stage, stakes, request).await
    }
}

/// Text of an invoice detail, trimmed.
fn text_detail(invoice: &Invoice, names: &[&str]) -> Option<String> {
    support::detail(invoice, names)
        .and_then(support::text)
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// Text of a field of a JSON answer, trimmed and non-empty.
fn text_detail_of<'a>(answer: &'a Value, names: &[&str]) -> Option<Cow<'a, str>> {
    support::text_of(answer, names).filter(|text| !text.trim().is_empty())
}

/// The status the callback reports, as a number.
fn callback_status(callback: &Callback) -> Result<i64> {
    let raw = callback
        .get("code")
        .ok_or_else(|| Error::validation(Stage::Callback, "the callback names no `code`"))?;
    raw.trim().parse().map_err(|_| {
        Error::validation(
            Stage::Callback,
            format!("the callback's `code` isn't a number: {raw}"),
        )
    })
}

/// Why a gateway status isn't a plain refusal, as far as the status code says.
fn kind_of(stage: Stage, status: i64) -> ErrorKind {
    match status {
        ALREADY_VERIFIED if matches!(stage, Stage::Verify | Stage::Callback) => {
            ErrorKind::AlreadyVerified
        }
        CANCELLED if matches!(stage, Stage::Verify | Stage::Callback) => ErrorKind::UserCancelled,
        -11 if stage == Stage::Verify => ErrorKind::AmountMismatch,
        403 => ErrorKind::AuthFailed,
        -23 => ErrorKind::Transient,
        _ => ErrorKind::Refused,
    }
}

/// The gateway's answer with a status it didn't accept.
fn refused(stage: Stage, status: Option<i64>, message: &str) -> Error {
    let kind = status.map_or(ErrorKind::Refused, |status| kind_of(stage, status));
    let code = status.map_or_else(|| "none".to_owned(), |status| status.to_string());
    let message = match kind {
        ErrorKind::AlreadyVerified => "the gateway verified this payment before",
        ErrorKind::UserCancelled => "the buyer left the gateway without paying",
        ErrorKind::AmountMismatch => "the gateway says another amount was paid",
        ErrorKind::AuthFailed => "the gateway refused the merchant's credentials",
        ErrorKind::Transient => "the gateway couldn't reach the bank",
        _ => message,
    };
    Error::new(kind, stage, message)
        .with_gateway(IranDargah::NAME)
        .with_provider_code(code)
}

/// An answer the gateway gave without a status to read.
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
    .with_gateway(IranDargah::NAME)
}

impl fmt::Debug for IranDargah {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IranDargah")
            .field("callback_url", &self.config.callback_url)
            .field("sandbox", &self.sandbox())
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
            ("MULTIPAY_IRANDARGAH_MERCHANT_ID", "merchant-1"),
            (
                "MULTIPAY_IRANDARGAH_CALLBACK_URL",
                "https://shop.test/callback",
            ),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
    }

    async fn driver() -> IranDargah {
        IranDargah::new(
            laravel::config().section::<IranDargahConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(10_000, Currency::Irt))
            .transaction_id("order-1")
            .detail("mobile", "09120000000")
    }

    fn verify_request() -> VerifyRequest {
        VerifyRequest::new(
            "auth-1",
            Callback::from_pairs([
                ("code", "100"),
                ("authority", "auth-1"),
                ("orderId", "order-1"),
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
    async fn a_purchase_asks_for_a_payment_in_rials() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "https://dargaah.com/payment",
                client::response().json(json!({ "status": 200, "authority": "auth-1" })),
            );
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "auth-1");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect("https://dargaah.com/ird/startpay/auth-1".to_owned())
            );
            http.assert_sent(|request| {
                let form = request.data();
                request.url() == "https://dargaah.com/payment"
                    && request.header("accept") == Some("application/json")
                    && form["merchantID"] == "merchant-1"
                    && form["amount"] == "100000"
                    && form["callbackURL"] == "https://shop.test/callback"
                    && form["orderId"] == "order-1"
                    && form["mobile"] == "09120000000"
                    && form.get("cardNumber").is_none()
                    && form.get("description").is_none()
            });
        })
        .await;
    }

    #[tokio::test]
    async fn the_sandbox_endspoints_are_used_when_configured() {
        let mut vars = vars();
        vars.push(("MULTIPAY_IRANDARGAH_SANDBOX".to_owned(), "true".to_owned()));
        with_env(vars, || async {
            let _http = client::fake().with(
                "https://dargaah.com/sandbox/payment",
                client::response().json(json!({ "status": 200, "authority": "auth-1" })),
            );
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(
                purchase.action,
                PaymentAction::Redirect(
                    "https://dargaah.com/sandbox/ird/startpay/auth-1".to_owned()
                )
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_verified_payment_reports_its_card_and_reference() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "https://dargaah.com/verification",
                client::response().json(
                    json!({ "status": 100, "refId": 123456, "orderId": "order-1", "cardNumber": "603799**5546", "message": "ok" }),
                ),
            );
            let receipt = Driver::verify(&driver().await, &verify_request()).await.unwrap();

            assert_eq!(receipt.transaction_id, "auth-1");
            assert_eq!(receipt.reference_id.as_deref(), Some("123456"));
            assert_eq!(receipt.card_pan_masked.as_deref(), Some("603799**5546"));
            assert_eq!(receipt.get_detail("message"), Some(&json!("ok")));
            assert_eq!(receipt.get_detail("refId"), Some(&json!(123456)));
            assert_eq!(receipt.get_detail("orderId"), Some(&json!("order-1")));
            assert_eq!(
                receipt.get_detail("cardNumber"),
                Some(&json!("603799**5546"))
            );
            http.assert_sent(|request| {
                request.url() == "https://dargaah.com/verification"
                    && request.header("content-type") == Some("application/json")
                    && request.json::<Value>().unwrap()
                        == json!({
                            "merchantID": "merchant-1",
                            "authority": "auth-1",
                            "amount": 100_000,
                            "orderId": "order-1",
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_refusal_is_reported_with_its_status() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                "https://dargaah.com/*",
                client::response().json(json!({ "status": 403 })),
            );
            let purchase = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(purchase.kind(), ErrorKind::AuthFailed);
            assert_eq!(purchase.provider_code(), Some("403"));
            assert_eq!(purchase.stage(), Stage::Purchase);

            let _http = client::fake().with(
                "https://dargaah.com/*",
                client::response().json(json!({ "status": -2 })),
            );
            let verify = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(verify.kind(), ErrorKind::Refused);
            assert_eq!(verify.provider_code(), Some("-2"));
            assert_eq!(verify.transaction_id(), Some("auth-1"));

            let _http =
                client::fake().with("https://dargaah.com/*", client::response().status(401));
            let verify = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(verify.kind(), ErrorKind::AuthFailed);
        })
        .await;
    }

    #[tokio::test]
    async fn an_already_verified_payment_is_reported_as_such() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                "https://dargaah.com/verification",
                client::response().json(json!({ "status": 101 })),
            );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AlreadyVerified);
            assert_eq!(error.provider_code(), Some("101"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_buyer_who_walked_away_is_reported_as_cancelled() {
        with_env(vars(), || async {
            let error = Driver::verify(
                &driver().await,
                &VerifyRequest::new(
                    "auth-1",
                    Callback::from_pairs([("code", "-1"), ("authority", "auth-1")]),
                )
                .with_invoice(invoice()),
            )
            .await
            .unwrap_err();
            assert!(error.is_user_cancelled());
            assert_eq!(error.transaction_id(), Some("auth-1"));

            let unnamed = Driver::verify(
                &driver().await,
                &VerifyRequest::new("auth-1", Callback::new()).with_invoice(invoice()),
            )
            .await
            .unwrap_err();
            assert_eq!(unnamed.kind(), ErrorKind::Validation);
            assert_eq!(unnamed.stage(), Stage::Callback);
        })
        .await;
    }

    #[tokio::test]
    async fn provider_codes_are_classified_beyond_a_plain_refusal() {
        with_env(vars(), || async {
            for (status, kind) in [
                (-11, ErrorKind::AmountMismatch),
                (-23, ErrorKind::Transient),
            ] {
                let _http = client::fake().with(
                    "https://dargaah.com/verification",
                    client::response().json(json!({ "status": status })),
                );
                let error = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();
                let code = status.to_string();
                assert_eq!(error.kind(), kind, "status {status}");
                assert_eq!(error.provider_code(), Some(code.as_str()));
            }

            let error = Driver::verify(
                &driver().await,
                &VerifyRequest::new(
                    "auth-1",
                    Callback::from_pairs([("code", "101"), ("authority", "auth-1")]),
                )
                .with_invoice(invoice()),
            )
            .await
            .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AlreadyVerified);
            assert_eq!(error.provider_code(), Some("101"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_naming_another_payment_is_refused_before_verifying() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "https://dargaah.com/*",
                client::response().json(json!({ "status": 100 })),
            );
            let error = Driver::verify(
                &driver().await,
                &VerifyRequest::new(
                    "auth-1",
                    Callback::from_pairs([("code", "100"), ("authority", "auth-2")]),
                )
                .with_invoice(invoice()),
            )
            .await
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);
            assert_eq!(error.transaction_id(), Some("auth-1"));
            assert_eq!(http.sent().len(), 0, "nothing is confirmed");
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_verify_answer_is_uncertain_and_a_lost_purchase_is_transient() {
        with_env(vars(), || async {
            for answer in outage() {
                let _http = client::fake().with("https://dargaah.com/*", answer);
                let error = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();
                assert!(error.is_uncertain(), "{error}");
                assert_eq!(error.transaction_id(), Some("auth-1"));
            }
            for answer in outage() {
                let _http = client::fake().with("https://dargaah.com/*", answer);
                let error = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Transient, "{error}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_verify_without_a_saved_authority_uses_the_callbacks() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "https://dargaah.com/verification",
                client::response().json(json!({ "status": 100, "refId": 1 })),
            );
            let receipt = Driver::verify(
                &driver().await,
                &VerifyRequest::new(
                    "",
                    Callback::from_pairs([
                        ("code", "100"),
                        ("authority", "auth-1"),
                        ("orderId", "order-1"),
                    ]),
                )
                .with_invoice(invoice()),
            )
            .await
            .unwrap();

            assert_eq!(receipt.transaction_id, "auth-1");
            http.assert_sent(|request| request.json::<Value>().unwrap()["authority"] == "auth-1");
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_names_the_payment_by_its_authority() {
        with_env(vars(), || async {
            let driver = driver().await;
            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("authority", "auth-1")]))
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
    async fn every_missing_setting_is_named() {
        for missing in [
            "MULTIPAY_IRANDARGAH_MERCHANT_ID",
            "MULTIPAY_IRANDARGAH_CALLBACK_URL",
        ] {
            let vars: Vec<(String, String)> = vars()
                .into_iter()
                .filter(|(name, _)| name != missing)
                .collect();
            with_env(vars, || async {
                let error = IranDargah::new(
                    laravel::config().section::<IranDargahConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{missing}");
                assert!(error.message().contains(missing), "{error}");
                assert_eq!(error.gateway(), Some("irandargah"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn debug_never_shows_the_merchant_code() {
        with_env(vars(), || async {
            let debug = format!("{:?}", driver().await);
            assert!(debug.contains("IranDargah"));
            assert!(!debug.contains("merchant-1"));
        })
        .await;
    }
}
