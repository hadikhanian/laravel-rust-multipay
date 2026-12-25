//! The `bitpay` gateway driver.
//!
//! It ports Shetabit Multipay's `Bitpay` driver: a form POST that answers with the transaction's
//! id as plain text, a payment page the id finishes, and a form POST that confirms the payment
//! and answers with its amount and card. Amounts travel in rials, as the gateway's default
//! currency says.

use std::fmt;
use std::time::Duration;

use serde_json::Value;

use crate::Settings;
use crate::config::BitpayConfig;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::money::Money;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// Where a payment starts, as the PHP config's `apiPurchaseUrl` names it.
const PURCHASE: &str = "https://bitpay.ir/payment/gateway-send";

/// Where a payment is confirmed, as `apiVerificationUrl` names it.
const VERIFY: &str = "https://bitpay.ir/payment/gateway-result-second";

/// The payment page, which the transaction id finishes in place of `{id_get}`.
const PAYMENT_PAGE: &str = "https://bitpay.ir/payment/gateway-{id_get}-get";

/// The status the gateway confirms a payment with.
const PAID: i64 = 1;

/// The status the gateway refuses a second verify with: the transaction was verified before.
const ALREADY_VERIFIED: i64 = 11;

/// The Bitpay payment gateway.
pub struct Bitpay {
    config: BitpayConfig,
    timeout: Duration,
}

impl Bitpay {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "bitpay";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`] error when the API token or
    /// the callback address is unset, or when the address isn't an absolute `http://` or
    /// `https://` one.
    pub fn new(config: BitpayConfig, settings: &Settings) -> Result<Self> {
        if config
            .api_token
            .as_ref()
            .is_none_or(|token| token.expose().trim().is_empty())
        {
            return Err(Error::config(
                "`MULTIPAY_BITPAY_API_TOKEN` is unset, so the gateway has no token to take \
                 payments with",
            )
            .with_gateway(Self::NAME));
        }
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_BITPAY_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The API token every request is signed with.
    fn token(&self) -> &str {
        self.config
            .api_token
            .as_ref()
            .map_or("", |token| token.expose())
    }

    /// What the buyer is paying for: the invoice's description, or the configured one.
    fn description<'a>(&'a self, invoice: &'a Invoice) -> &'a str {
        text(invoice, &["description"])
            .or(self.config.description.as_deref())
            .unwrap_or_default()
    }
}

impl Driver for Bitpay {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("id_get")
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `id_get`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_BITPAY_CALLBACK_URL",
            )?;
            let amount = rials(invoice.check())?.minor().to_string();
            let description = self.description(invoice);
            let request = http::client()
                .post(PURCHASE)
                .form([
                    ("api", self.token()),
                    ("amount", amount.as_str()),
                    ("redirect", callback),
                    ("factorId", factor(invoice)),
                    ("name", text(invoice, &["name"]).unwrap_or_default()),
                    ("email", text(invoice, &["email"]).unwrap_or_default()),
                    ("description", description),
                ])
                .timeout(self.timeout);
            let answer =
                support::text_request(Self::NAME, Stage::Purchase, Stakes::MovesNothing, request)
                    .await?;

            purchase_id(answer.trim())
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let stored = request.transaction_id.trim();
            let callback_id = request
                .callback
                .get("id_get")
                .map(str::trim)
                .unwrap_or_default();
            // The saved id wins, with the callback's standing in for it when the application
            // kept none.
            let transaction = if stored.is_empty() {
                callback_id
            } else {
                stored
            };
            if transaction.is_empty() {
                return Err(
                    Error::validation(Stage::Callback, "the callback names no `id_get`")
                        .with_gateway(Self::NAME),
                );
            }
            if !callback_id.is_empty() && callback_id != transaction {
                return Err(Error::validation(
                    Stage::Callback,
                    "the callback names another payment than the one being confirmed",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(transaction));
            }
            if request.callback.flagged("cancel") {
                return Err(cancelled(transaction));
            }
            let Some(trans_id) = request
                .callback
                .get("trans_id")
                .map(str::trim)
                .filter(|id| !id.is_empty())
            else {
                return Err(
                    Error::validation(Stage::Callback, "the callback names no `trans_id`")
                        .with_gateway(Self::NAME)
                        .with_transaction_id(transaction),
                );
            };

            let call = http::client()
                .post(VERIFY)
                .form([
                    ("api", self.token()),
                    ("id_get", transaction),
                    ("trans_id", trans_id),
                    ("json", "1"),
                ])
                .timeout(self.timeout);
            let answer = support::json_request(Self::NAME, Stage::Verify, Stakes::MovesMoney, call)
                .await
                .map_err(|error| belong(error, transaction))?;
            match support::integer_of(&answer, &["status"]) {
                Some(PAID) => {}
                Some(ALREADY_VERIFIED) => {
                    return Err(Error::new(
                        ErrorKind::AlreadyVerified,
                        Stage::Verify,
                        status_message(Stage::Verify, ALREADY_VERIFIED)
                            .unwrap_or("the payment was verified before"),
                    )
                    .with_gateway(Self::NAME)
                    .with_provider_code(ALREADY_VERIFIED.to_string())
                    .with_transaction_id(transaction));
                }
                Some(status) => {
                    return Err(
                        refused(Stage::Verify, status, &answer).with_transaction_id(transaction)
                    );
                }
                None => {
                    return Err(no_status(Stage::Verify).with_transaction_id(transaction));
                }
            }

            let mut receipt = Receipt::new(transaction);
            receipt.reference_id = Some(trans_id.to_owned());
            receipt.amount = support::paid(
                Self::NAME,
                request,
                support::integer_of(&answer, &["amount"]),
            )?;
            receipt.card_pan_masked = support::text_of(&answer, &["cardNum"])
                .map(|pan| pan.trim().to_owned())
                .filter(|pan| !pan.is_empty());
            if let Some(factor) = support::field(&answer, &["factorId"]) {
                receipt
                    .details
                    .insert("factorId".to_owned(), factor.clone());
            }

            Ok(receipt)
        })
    }
}

/// The order's id the gateway keeps: the invoice's `factorId` detail, or else its transaction id.
fn factor(invoice: &Invoice) -> &str {
    text(invoice, &["factorId"])
        .or(invoice.transaction_id.as_deref())
        .unwrap_or_default()
}

/// Text of an invoice detail, trimmed.
fn text<'a>(invoice: &'a Invoice, names: &[&str]) -> Option<&'a str> {
    support::detail(invoice, names)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// The invoice's total in rials, the unit the gateway counts in.
fn rials(total: Result<Money>) -> Result<Money> {
    total
        .and_then(|total| total.to_rial())
        .map_err(|error| error.with_gateway(Bitpay::NAME))
}

/// The transaction the purchase started, from the gateway's plain-text answer: an id, or a
/// refusal's code.
fn purchase_id(answer: &str) -> Result<PurchaseResult> {
    match answer.parse::<i64>() {
        Ok(id) if id > 0 => Ok(PurchaseResult {
            transaction_id: id.to_string(),
            action: PaymentAction::Redirect(PAYMENT_PAGE.replace("{id_get}", &id.to_string())),
        }),
        Ok(code) => Err(refused(Stage::Purchase, code, &Value::Null)),
        Err(_) => Err(Error::new(
            ErrorKind::Transient,
            Stage::Purchase,
            "the gateway's answer isn't a transaction id",
        )
        .with_gateway(Bitpay::NAME)),
    }
}

/// The gateway's refusal, with its status code, message and the kind the code says.
fn refused(stage: Stage, status: i64, answer: &Value) -> Error {
    let message = status_message(stage, status)
        .map(str::to_owned)
        .or_else(|| {
            support::text_of(answer, &["message", "msg"])
                .map(|message| message.trim().to_owned())
                .filter(|message| !message.is_empty())
        })
        .unwrap_or_else(|| UNKNOWN_ERROR.to_owned());

    Error::new(kind_for(stage, status), stage, http::summarize(&message))
        .with_gateway(Bitpay::NAME)
        .with_provider_code(status.to_string())
}

/// What the gateway says when a status isn't in its table.
const UNKNOWN_ERROR: &str =
    "خطای ناشناخته رخ داده است. در صورت کسر مبلغ از حساب حداکثر پس از 72 ساعت به حسابتان برمیگردد";

/// The `ErrorKind` a status stands for, where it says more than a refusal.
fn kind_for(stage: Stage, status: i64) -> ErrorKind {
    match (stage, status) {
        (Stage::Purchase, -1 | -4) => ErrorKind::AuthFailed,
        (Stage::Purchase, -5) => ErrorKind::Transient,
        (Stage::Verify, -1) => ErrorKind::AuthFailed,
        _ => ErrorKind::Refused,
    }
}

/// What Bitpay says about one of its statuses, as the PHP driver translates them for purchase
/// and for verify separately.
fn status_message(stage: Stage, status: i64) -> Option<&'static str> {
    let message = match stage {
        Stage::Purchase => match status {
            -1 => "Api ارسالی با نوع Api تعریف شده در bitpay سازگار نیست",
            -2 => "مقدار amount داده عددی نمی‌باشد و یا کمتر از ۱۰۰۰ ریال است",
            -3 => "مقدار redirect رشته null است",
            -4 => "درگاهی با اطلاعات ارسالی شما وجود ندارد و یا در حالت انتظار می‌باشد",
            -5 => "خطا در اتصال به درگاه، لطفا مجدد تلاش کنید",
            _ => return None,
        },
        _ => match status {
            -1 => "Api ارسالی با نوع Api تعریف شده در bitpay سازگار نیست",
            -2 => "tran_id ارسال شده، داده عددی نمی‌باشد",
            -3 => "id_get ارسال شده، داده عددی نمی‌باشد",
            -4 => "چنین تراکنشی در پایگاه داده وجود ندارد و یا موفقیت آمیز نبوده است",
            ALREADY_VERIFIED => "تراکنش از قبل وریفای شده است",
            _ => return None,
        },
    };

    Some(message)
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
    .with_gateway(Bitpay::NAME)
}

/// Name the transaction an error belongs to.
fn belong(mut error: Error, transaction: &str) -> Error {
    error = error.with_transaction_id(transaction);
    error
}

/// What the buyer sees when they give up.
fn cancelled(transaction_id: &str) -> Error {
    Error::new(
        ErrorKind::UserCancelled,
        Stage::Verify,
        "the buyer left the gateway without paying",
    )
    .with_gateway(Bitpay::NAME)
    .with_transaction_id(transaction_id)
}

impl fmt::Debug for Bitpay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Bitpay")
            .field(
                "callback_url",
                &self
                    .config
                    .callback_url
                    .as_deref()
                    .map_or("missing", |_| "set"),
            )
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use laravel::http::client::{self, Request};
    use serde_json::json;

    use super::*;
    use crate::drivers::testing::{settings, with_env};
    use crate::money::Currency;

    fn vars() -> Vec<(String, String)> {
        [
            ("MULTIPAY_BITPAY_API_TOKEN", "token-secret"),
            ("MULTIPAY_BITPAY_CALLBACK_URL", "https://shop.test/callback"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
    }

    async fn driver() -> Bitpay {
        Bitpay::new(
            laravel::config().section::<BitpayConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(10_000, Currency::Irt))
            .transaction_id("order-1")
            .detail("name", "Buyer")
            .detail("email", "buyer@test")
    }

    fn verify_request(callback: Callback, expected: Option<i64>) -> VerifyRequest {
        let request = VerifyRequest::new("123456", callback);
        match expected {
            Some(minor) => request.expect(Money::from_minor(minor, Currency::Irt)),
            None => request,
        }
    }

    fn paid_callback() -> Callback {
        Callback::from_pairs([("id_get", "123456"), ("trans_id", "987654")])
    }

    fn paid_answer(amount: i64) -> Value {
        json!({
            "status": 1,
            "amount": amount,
            "cardNum": "5022-29****-****-1569",
            "factorId": "order-1",
        })
    }

    #[tokio::test]
    async fn a_purchase_sends_rials_as_a_form_and_sends_the_buyer_to_the_payment_page() {
        with_env(vars(), || async {
            let http = client::fake().with("bitpay.ir/*", client::response().body("123456\n"));
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "123456");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect("https://bitpay.ir/payment/gateway-123456-get".to_owned())
            );
            http.assert_sent(|request: &Request| {
                let form = request.data();
                request.url() == PURCHASE
                    && form["api"] == "token-secret"
                    && form["amount"] == "100000"
                    && form["redirect"] == "https://shop.test/callback"
                    && form["factorId"] == "order-1"
                    && form["name"] == "Buyer"
                    && form["email"] == "buyer@test"
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_purchase_the_gateway_refuses_is_refused_with_its_code() {
        with_env(vars(), || async {
            for (answer, kind, code) in [
                ("-1", ErrorKind::AuthFailed, Some("-1")),
                ("-4", ErrorKind::AuthFailed, Some("-4")),
                ("-5", ErrorKind::Transient, Some("-5")),
                ("-2", ErrorKind::Refused, Some("-2")),
                ("", ErrorKind::Transient, None),
                ("<html>busy</html>", ErrorKind::Transient, None),
            ] {
                let _http = client::fake().with("bitpay.ir/*", client::response().body(answer));
                let error = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();

                assert_eq!(error.kind(), kind, "{answer}");
                assert_eq!(error.provider_code(), code, "{answer}");
                assert_eq!(error.stage(), Stage::Purchase);
                assert_eq!(error.gateway(), Some("bitpay"));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_verified_payment_reports_its_amount_and_card() {
        with_env(vars(), || async {
            let http = client::fake().with("bitpay.ir/*", paid_answer(100_000));
            let receipt = Driver::verify(
                &driver().await,
                &verify_request(paid_callback(), Some(10_000)),
            )
            .await
            .unwrap();

            assert_eq!(receipt.transaction_id, "123456");
            assert_eq!(receipt.reference_id.as_deref(), Some("987654"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(100_000, Currency::Irr))
            );
            assert_eq!(
                receipt.card_pan_masked.as_deref(),
                Some("5022-29****-****-1569")
            );
            assert_eq!(receipt.get_detail("factorId"), Some(&json!("order-1")));
            http.assert_sent(|request: &Request| {
                let form = request.data();
                request.url() == VERIFY
                    && form["api"] == "token-secret"
                    && form["id_get"] == "123456"
                    && form["trans_id"] == "987654"
                    && form["json"] == "1"
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_refusal_a_double_verify_and_a_mismatching_amount_are_told_apart() {
        with_env(vars(), || async {
            for (answer, kind, code) in [
                (
                    json!({ "status": 11 }),
                    ErrorKind::AlreadyVerified,
                    Some("11"),
                ),
                (json!({ "status": -1 }), ErrorKind::AuthFailed, Some("-1")),
                (json!({ "status": -4 }), ErrorKind::Refused, Some("-4")),
                (json!({}), ErrorKind::Uncertain, None),
            ] {
                let _http = client::fake().with("bitpay.ir/*", answer.clone());
                let error = Driver::verify(
                    &driver().await,
                    &verify_request(paid_callback(), Some(10_000)),
                )
                .await
                .unwrap_err();

                assert_eq!(error.kind(), kind, "{answer}");
                assert_eq!(error.provider_code(), code, "{answer}");
                assert_eq!(error.transaction_id(), Some("123456"));
            }

            let _http = client::fake().with("bitpay.ir/*", paid_answer(90_000));
            let error = Driver::verify(
                &driver().await,
                &verify_request(paid_callback(), Some(10_000)),
            )
            .await
            .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
        })
        .await;
    }

    #[tokio::test]
    async fn a_buyer_who_left_without_paying_cancelled_and_asked_nothing() {
        with_env(vars(), || async {
            let http = client::fake().with("bitpay.ir/*", paid_answer(100_000));
            let cancelled = Driver::verify(
                &driver().await,
                &verify_request(
                    Callback::from_pairs([("id_get", "123456"), ("cancel", "true")]),
                    None,
                ),
            )
            .await
            .unwrap_err();
            assert!(cancelled.is_user_cancelled());
            assert_eq!(cancelled.transaction_id(), Some("123456"));

            let unnamed = Driver::verify(
                &driver().await,
                &verify_request(Callback::from_pairs([("id_get", "123456")]), None),
            )
            .await
            .unwrap_err();
            assert_eq!(unnamed.kind(), ErrorKind::Validation);
            assert_eq!(unnamed.stage(), Stage::Callback);

            let foreign = Driver::verify(
                &driver().await,
                &verify_request(
                    Callback::from_pairs([("id_get", "654321"), ("trans_id", "987654")]),
                    None,
                ),
            )
            .await
            .unwrap_err();
            assert_eq!(foreign.kind(), ErrorKind::Validation);
            assert_eq!(foreign.stage(), Stage::Callback);
            http.assert_nothing_sent();
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_answer_is_uncertain_at_verify_and_transient_at_purchase() {
        with_env(vars(), || async {
            let outage: [client::FakeHandler; 2] = [
                client::response().status(500).into(),
                client::failed_connection(),
            ];
            for answer in outage {
                let _http = client::fake().with("bitpay.ir/*", answer.clone());
                let error = Driver::verify(
                    &driver().await,
                    &verify_request(paid_callback(), Some(10_000)),
                )
                .await
                .unwrap_err();
                assert!(error.is_uncertain(), "{error}");
                assert_eq!(error.transaction_id(), Some("123456"));

                let error = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Transient, "{error}");
                assert_eq!(error.stage(), Stage::Purchase);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_names_the_payment_by_its_transaction_id() {
        with_env(vars(), || async {
            let driver = driver().await;

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([
                        ("id_get", "123456"),
                        ("trans_id", "987654")
                    ]))
                    .unwrap(),
                "123456"
            );
            let error = driver
                .extract_transaction_id(&Callback::from_pairs([("trans_id", "987654")]))
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_setting_is_named() {
        for missing in ["MULTIPAY_BITPAY_API_TOKEN", "MULTIPAY_BITPAY_CALLBACK_URL"] {
            let vars: Vec<(String, String)> = vars()
                .into_iter()
                .filter(|(name, _)| name != missing)
                .collect();
            with_env(vars, || async {
                let error = Bitpay::new(
                    laravel::config().section::<BitpayConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{missing}");
                assert!(error.message().contains(missing), "{error}");
                assert_eq!(error.gateway(), Some("bitpay"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn a_debug_print_never_shows_the_token() {
        with_env(vars(), || async {
            let driver = driver().await;

            assert!(!format!("{driver:?}").contains("token-secret"));
            assert!(format!("{driver:?}").contains("Bitpay"));
        })
        .await;
    }
}
