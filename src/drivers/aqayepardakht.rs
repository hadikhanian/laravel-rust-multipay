//! The `aqayepardakht` gateway driver.
//!
//! It ports Shetabit Multipay's `Aqayepardakht` driver: a JSON `create` call that answers with a
//! transaction id, which finishes the payment page's address, and a `verify` call that repeats the
//! id and the amount. Amounts travel in tomans, as the gateway's default currency says.
//!
//! In `sandbox` mode the PIN is the word `sandbox`, the real one isn't needed, and the buyer is
//! sent to the sandbox payment page.

use std::fmt;
use std::time::Duration;

use serde_json::{Value, json};

use crate::Settings;
use crate::config::AqayepardakhtConfig;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::money::Money;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// Where a payment starts, as the PHP config's `apiPurchaseUrl` names it.
const CREATE: &str = "https://panel.aqayepardakht.ir/api/v2/create";

/// Where a payment is confirmed, as `apiVerificationUrl` names it.
const VERIFY: &str = "https://panel.aqayepardakht.ir/api/v2/verify";

/// The payment page, which the transaction id finishes.
const START_PAY: &str = "https://panel.aqayepardakht.ir/startpay/";

/// The sandbox payment page, which the transaction id finishes.
const SANDBOX_START_PAY: &str = "https://panel.aqayepardakht.ir/startpay/sandbox/";

/// The PIN the sandbox takes instead of the merchant's.
const SANDBOX_PIN: &str = "sandbox";

/// The code the gateway refuses a second verify with: the transaction was verified before.
const ALREADY_VERIFIED: i64 = 2;

/// The code the gateway refuses a verify whose amount differs from the transaction's with.
const AMOUNT_MISMATCH: i64 = -10;

/// Which panel the driver talks to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// The merchant's panel.
    Normal,
    /// The sandbox panel.
    Sandbox,
}

impl Mode {
    /// The mode a settings value names, case-insensitively. An unset mode is `normal`.
    fn parse(value: Option<&str>) -> Result<Self> {
        match value
            .map(str::trim)
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "" | "normal" => Ok(Self::Normal),
            "sandbox" => Ok(Self::Sandbox),
            other => Err(Error::config(format!(
                "`MULTIPAY_AQAYEPARDAKHT_MODE` is `{other}`, and Aqayepardakht is reached over \
                 `normal` or `sandbox`"
            ))
            .with_gateway(Aqayepardakht::NAME)),
        }
    }

    /// The payment page the transaction id finishes.
    const fn start_pay(self) -> &'static str {
        match self {
            Self::Normal => START_PAY,
            Self::Sandbox => SANDBOX_START_PAY,
        }
    }
}

/// The Aqayepardakht payment gateway.
pub struct Aqayepardakht {
    config: AqayepardakhtConfig,
    mode: Mode,
    timeout: Duration,
}

impl Aqayepardakht {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "aqayepardakht";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`] error when the mode isn't
    /// `normal` or `sandbox`, when the PIN is unset outside the sandbox, or when the callback
    /// address is unset or isn't an absolute `http://` or `https://` one.
    pub fn new(config: AqayepardakhtConfig, settings: &Settings) -> Result<Self> {
        let mode = Mode::parse(config.mode.as_deref())?;
        if mode == Mode::Normal
            && config
                .pin
                .as_ref()
                .is_none_or(|pin| pin.expose().trim().is_empty())
        {
            return Err(Error::config(
                "`MULTIPAY_AQAYEPARDAKHT_PIN` is unset, so the gateway has no PIN to take \
                 payments with",
            )
            .with_gateway(Self::NAME));
        }
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_AQAYEPARDAKHT_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            mode,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The PIN every request is signed with.
    ///
    /// The PHP driver sends the configured PIN on verify even in sandbox, while create takes
    /// `sandbox`; both calls take the sandbox PIN here.
    fn pin(&self) -> &str {
        match self.mode {
            Mode::Sandbox => SANDBOX_PIN,
            Mode::Normal => self.config.pin.as_ref().map_or("", |pin| pin.expose()),
        }
    }

    /// Send a JSON call and read its answer, keeping the gateway's refusal code on a 4xx answer.
    async fn call(&self, stage: Stage, stakes: Stakes, url: &str, body: &Value) -> Result<Value> {
        let request = http::client()
            .post(url)
            .header("Accept", "application/json")
            .json(body)
            .timeout(self.timeout);
        let response = request.send().await.map_err(|error| {
            http::classify_transport(Self::NAME, stage, error).with_stage(stage)
        })?;
        if response.successful() {
            return support::json_of(Self::NAME, stage, stakes, &response);
        }
        // The gateway answers a refused request with HTTP 422 and a JSON body naming the same
        // status and code as a 200 answer. Auth, rate-limit, timeout and server errors keep the
        // shared classification: at verify a server error leaves the outcome unknown.
        if matches!(response.status().as_u16(), 400 | 422)
            && let Ok(answer) = response.json::<Value>()
            && support::text_of(&answer, &["status"]).is_some()
        {
            return Ok(answer);
        }
        support::checked(Self::NAME, stage, stakes, &response, None)?;

        support::json_of(Self::NAME, stage, stakes, &response)
    }
}

impl Driver for Aqayepardakht {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("transid")
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `transid`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_AQAYEPARDAKHT_CALLBACK_URL",
            )?;
            let mut body = json!({
                "pin": self.pin(),
                "amount": tomans(invoice.check())?.minor(),
                "callback": callback,
            });
            // The gateway takes the order's own id and the buyer's number and address, which an
            // invoice names or else the settings do.
            let buyer = |names: &[&str], configured: Option<&str>| {
                buyer(invoice, names).or_else(|| {
                    configured
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                })
            };
            // PHP reads `invoice_id` from a static setting; here the invoice's own transaction
            // id names the order.
            for (name, value) in [
                ("invoice_id", invoice.transaction_id.clone()),
                (
                    "mobile",
                    buyer(
                        &["mobile", "phone", "cellphone"],
                        self.config.mobile.as_deref(),
                    ),
                ),
                ("email", buyer(&["email"], self.config.email.as_deref())),
            ] {
                if let Some(value) = value {
                    body[name] = json!(value);
                }
            }

            let answer = self
                .call(Stage::Purchase, Stakes::MovesNothing, CREATE, &body)
                .await?;
            accepted(Stage::Purchase, &answer)?;
            let transid = transaction_id(support::text_of(&answer, &["transid"]).as_deref())?;

            Ok(PurchaseResult {
                transaction_id: transid.clone(),
                action: PaymentAction::Redirect(format!("{}{transid}", self.mode.start_pay())),
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let stored = request.transaction_id.trim();
            let callback_transid = request
                .callback
                .get("transid")
                .map(str::trim)
                .unwrap_or_default();
            // The saved id wins, with the callback's standing in for it when the application
            // kept none.
            let transaction = if stored.is_empty() {
                callback_transid
            } else {
                stored
            };
            if transaction.is_empty() {
                return Err(
                    Error::validation(Stage::Callback, "the callback names no `transid`")
                        .with_gateway(Self::NAME),
                );
            }
            if !callback_transid.is_empty() && callback_transid != transaction {
                return Err(Error::validation(
                    Stage::Callback,
                    "the callback names another payment than the one being confirmed",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(transaction));
            }
            // The gateway sends `status` 1 for a paid transaction and 0 for a failed one, and
            // advises not to verify a failed one when the callback says so.
            if let Some(status) = request
                .callback
                .get("status")
                .map(str::trim)
                .filter(|status| !status.is_empty())
                && status != "1"
            {
                return Err(cancelled(transaction));
            }
            // The gateway sends the tracking number back only for a payment that was made, so
            // a callback without one reports a buyer who left without paying.
            let Some(tracking_number) = request
                .callback
                .get("tracking_number")
                .map(str::trim)
                .filter(|number| !number.is_empty())
            else {
                return Err(cancelled(transaction));
            };
            let amount = tomans(request.expected_amount()?.ok_or_else(|| {
                Error::validation(
                    Stage::Verify,
                    "the payment's amount isn't known, so `aqayepardakht` can't confirm it",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(transaction)
            }))?;

            let body = json!({
                "pin": self.pin(),
                "amount": amount.minor(),
                "transid": transaction,
            });
            let answer = self
                .call(Stage::Verify, Stakes::MovesMoney, VERIFY, &body)
                .await
                .map_err(|error| belong(error, transaction))?;
            accepted(Stage::Verify, &answer)
                .map_err(|error| error.with_transaction_id(transaction))?;

            let mut receipt = Receipt::new(transaction);
            receipt.reference_id = Some(tracking_number.to_owned());
            receipt.card_pan_masked = request
                .callback
                .get("cardnumber")
                .map(str::trim)
                .filter(|pan| !pan.is_empty())
                .map(str::to_owned);

            Ok(receipt)
        })
    }
}

/// The buyer's number or address, as an invoice detail names it.
fn buyer(invoice: &Invoice, names: &[&str]) -> Option<String> {
    support::detail(invoice, names)
        .and_then(support::text)
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// The invoice's total in whole tomans, the unit the gateway counts in.
fn tomans(total: Result<Money>) -> Result<Money> {
    total
        .and_then(|total| total.to_toman())
        .map_err(|error| error.with_gateway(Aqayepardakht::NAME))
}

/// Refuse an answer the gateway marks as failed.
fn accepted(stage: Stage, answer: &Value) -> Result<()> {
    match support::text_of(answer, &["status"]) {
        Some(status) if status.trim().eq_ignore_ascii_case("success") => Ok(()),
        Some(_) => Err(refused(stage, answer)),
        None => Err(Error::new(
            if stage.moves_money() {
                ErrorKind::Uncertain
            } else {
                ErrorKind::Transient
            },
            stage,
            "the gateway's answer carries no status",
        )
        .with_gateway(Aqayepardakht::NAME)),
    }
}

/// The gateway's refusal, with its code. A verify that was done before and one whose amount
/// differs from the transaction's are told apart by the gateway's codes, as are a wrong or
/// empty PIN.
fn refused(stage: Stage, answer: &Value) -> Error {
    let code = support::integer_of(answer, &["code"]);
    let message = code
        .and_then(status_message)
        .map(str::to_owned)
        .or_else(|| {
            support::text_of(answer, &["message", "msg"])
                .map(|message| message.trim().to_owned())
                .filter(|message| !message.is_empty())
        })
        .unwrap_or_else(|| match code {
            Some(code) => format!("the gateway refused the request with code {code}"),
            None => "the gateway refused the request".to_owned(),
        });
    let mut error = Error::new(
        code.map_or(ErrorKind::Refused, |code| kind_for(stage, code)),
        stage,
        http::summarize(&message),
    )
    .with_gateway(Aqayepardakht::NAME);
    if let Some(code) = code {
        error = error.with_provider_code(code.to_string());
    }
    error
}

/// The `ErrorKind` a gateway code stands for, where the code says more than a refusal.
fn kind_for(stage: Stage, code: i64) -> ErrorKind {
    match (stage, code) {
        (Stage::Verify, ALREADY_VERIFIED) => ErrorKind::AlreadyVerified,
        (Stage::Verify, AMOUNT_MISMATCH) => ErrorKind::AmountMismatch,
        (_, -2 | -6 | -9 | -11) => ErrorKind::AuthFailed,
        _ => ErrorKind::Refused,
    }
}

/// What the gateway says about one of its codes, as the PHP driver translates them, with the
/// codes the gateway's documentation adds.
fn status_message(code: i64) -> Option<&'static str> {
    Some(match code {
        -1 => "مبلغ نباید خالی باشد.",
        -2 => "کد پین درگاه نمیتواند خالی باشد.",
        -3 => "آدرس بازگشت نمیتواند خالی باشد.",
        -4 => "مبلغ وارد شده اشتباه است.",
        -5 => "مبلع باید بین 100 تومان تا 50 میلیون تومان باشد.",
        -6 => "کد پین وارد شده اشتباه است.",
        -7 => "کد تراکنش نمیتواند خالی باشد.",
        -8 => "تراکنش مورد نظر وجود ندارد.",
        -9 => "کد پین درگاه با درگاه تراکنش مطابقت ندارد.",
        -10 => "مبلغ با مبلغ تراکنش مطابقت ندارد.",
        -11 => "درگاه در انتظار تایید و یا غیرفعال است.",
        -12 => "امکان ارسال درخواست برای این پذیرنده وجود ندارد.",
        -13 => "شماره کارت باید 16 رقم چسبیده بهم باشد.",
        -14 => "درگاه بر روی سایت دیگری در حال استفاده است.",
        -15 => "آدرس کال بک ارسال شده با دامنه تایید شده درگاه پرداخت مغایرت دارد.",
        -16 => "ارجاع دهنده نامعتبر است (Referrer ارسال نشده است).",
        -17 => "مقدار ارسال شده برای پارامتر callback_method باید POST یا GET باشد.",
        0 => "پرداخت انجام نشد.",
        1 => "پرداخت با موفقیت انجام شد.",
        2 => "تراکنش قبلا وریفای شده است.",
        _ => return None,
    })
}

/// The transaction id the gateway answers a purchase with, kept to characters that can't move
/// the payment page's address elsewhere.
fn transaction_id(id: Option<&str>) -> Result<String> {
    id.map(str::trim)
        .filter(|id| {
            !id.is_empty()
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        })
        .map(str::to_owned)
        .ok_or_else(|| {
            Error::new(
                ErrorKind::Transient,
                Stage::Purchase,
                "the gateway's answer names no transaction id",
            )
            .with_gateway(Aqayepardakht::NAME)
        })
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
    .with_gateway(Aqayepardakht::NAME)
    .with_transaction_id(transaction_id)
}

impl fmt::Debug for Aqayepardakht {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Aqayepardakht")
            .field("mode", &self.mode)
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

    use super::*;
    use crate::drivers::testing::{settings, with_env};
    use crate::money::Currency;

    fn vars(mode: Option<&str>) -> Vec<(String, String)> {
        [
            Some(("MULTIPAY_AQAYEPARDAKHT_PIN", "pin-secret")),
            Some((
                "MULTIPAY_AQAYEPARDAKHT_CALLBACK_URL",
                "https://shop.test/callback",
            )),
            mode.map(|mode| ("MULTIPAY_AQAYEPARDAKHT_MODE", mode)),
        ]
        .into_iter()
        .flatten()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
    }

    fn purchase_answer() -> Value {
        json!({ "status": "success", "transid": "abc123" })
    }

    fn paid_callback() -> Callback {
        Callback::from_pairs([
            ("transid", "abc123"),
            ("tracking_number", "123456789"),
            ("status", "1"),
            ("cardnumber", "5022-29**-****-1234"),
        ])
    }

    fn verify_request(callback: Callback, expected: Option<i64>) -> VerifyRequest {
        let request = VerifyRequest::new("abc123", callback);
        match expected {
            Some(minor) => request.expect(Money::from_minor(minor, Currency::Irt)),
            None => request,
        }
    }

    async fn driver() -> Aqayepardakht {
        Aqayepardakht::new(
            laravel::config().section::<AqayepardakhtConfig>().clone(),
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

    #[tokio::test]
    async fn a_purchase_sends_tomans_and_sends_the_buyer_to_the_payment_page() {
        with_env(vars(None), || async {
            let http = client::fake().with("panel.aqayepardakht.ir/api/v2/*", purchase_answer());
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "abc123");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect(
                    "https://panel.aqayepardakht.ir/startpay/abc123".to_owned()
                )
            );
            http.assert_sent(|request: &Request| {
                request.url() == CREATE
                    && request.header("accept") == Some("application/json")
                    && request.json::<Value>().unwrap()
                        == json!({
                            "pin": "pin-secret",
                            "amount": 10_000,
                            "callback": "https://shop.test/callback",
                            "invoice_id": "order-1",
                            "mobile": "09120000000",
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn the_sandbox_mode_takes_the_sandbox_pin_and_payment_page() {
        // The sandbox needs no real PIN.
        let vars: Vec<(String, String)> = vars(Some("sandbox"))
            .into_iter()
            .filter(|(name, _)| name != "MULTIPAY_AQAYEPARDAKHT_PIN")
            .collect();
        with_env(vars, || async {
            let http = client::fake().with("panel.aqayepardakht.ir/api/v2/*", purchase_answer());
            let driver = driver().await;
            let purchase = Driver::purchase(&driver, &invoice()).await.unwrap();

            assert_eq!(
                purchase.action,
                PaymentAction::Redirect(
                    "https://panel.aqayepardakht.ir/startpay/sandbox/abc123".to_owned()
                )
            );
            Driver::verify(&driver, &verify_request(paid_callback(), Some(10_000)))
                .await
                .unwrap();
            let sent = http.sent();
            assert_eq!(sent.len(), 2);
            assert!(
                sent.iter()
                    .all(|request| request.json::<Value>().unwrap()["pin"] == "sandbox"),
                "both create and verify take the sandbox PIN"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_purchase_the_gateway_refuses_is_refused_with_its_code() {
        with_env(vars(None), || async {
            for (answer, kind, code) in [
                (
                    json!({ "status": "error", "code": -6 }),
                    ErrorKind::AuthFailed,
                    Some("-6"),
                ),
                (
                    json!({ "status": "error", "code": -11 }),
                    ErrorKind::AuthFailed,
                    Some("-11"),
                ),
                (
                    json!({ "status": "error", "code": -5 }),
                    ErrorKind::Refused,
                    Some("-5"),
                ),
                (json!({ "status": "error" }), ErrorKind::Refused, None),
                (json!({ "transid": "abc123" }), ErrorKind::Transient, None),
                (json!({ "status": "success" }), ErrorKind::Transient, None),
                (
                    json!({ "status": "success", "transid": "../other" }),
                    ErrorKind::Transient,
                    None,
                ),
            ] {
                let _http = client::fake().with("panel.aqayepardakht.ir/*", answer.clone());
                let error = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();

                assert_eq!(error.kind(), kind, "{answer}");
                assert_eq!(error.provider_code(), code, "{answer}");
                assert_eq!(error.stage(), Stage::Purchase);
                assert_eq!(error.gateway(), Some("aqayepardakht"));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_422_answer_keeps_its_status_code_and_message() {
        with_env(vars(None), || async {
            let http = client::fake().with(
                CREATE,
                client::response()
                    .status(422)
                    .json(json!({ "status": "error", "code": -6 })),
            );
            let purchase = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(purchase.kind(), ErrorKind::AuthFailed);
            assert_eq!(purchase.provider_code(), Some("-6"));
            assert_eq!(purchase.message(), "کد پین وارد شده اشتباه است.");
            assert_eq!(purchase.stage(), Stage::Purchase);

            let _http = client::fake().with(
                VERIFY,
                client::response()
                    .status(422)
                    .json(json!({ "status": "error", "code": "-10" })),
            );
            let verify = Driver::verify(
                &driver().await,
                &verify_request(paid_callback(), Some(10_000)),
            )
            .await
            .unwrap_err();
            assert_eq!(verify.kind(), ErrorKind::AmountMismatch);
            assert_eq!(verify.provider_code(), Some("-10"));
            assert_eq!(verify.message(), "مبلغ با مبلغ تراکنش مطابقت ندارد.");
            assert_eq!(verify.transaction_id(), Some("abc123"));
            http.assert_sent(|request: &Request| request.url() == CREATE);
        })
        .await;
    }

    #[tokio::test]
    async fn a_verified_payment_keeps_its_tracking_number() {
        with_env(vars(None), || async {
            let http = client::fake().with(
                "panel.aqayepardakht.ir/*",
                json!({ "status": "success", "code": 1 }),
            );
            let receipt = Driver::verify(
                &driver().await,
                &verify_request(paid_callback(), Some(10_000)),
            )
            .await
            .unwrap();

            assert_eq!(receipt.transaction_id, "abc123");
            assert_eq!(receipt.reference_id.as_deref(), Some("123456789"));
            assert_eq!(
                receipt.card_pan_masked.as_deref(),
                Some("5022-29**-****-1234")
            );
            assert_eq!(
                receipt.amount, None,
                "the gateway doesn't say what was paid"
            );
            http.assert_sent(|request: &Request| {
                request.url() == VERIFY
                    && request.header("accept") == Some("application/json")
                    && request.json::<Value>().unwrap()
                        == json!({ "pin": "pin-secret", "amount": 10_000, "transid": "abc123" })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_double_verify_an_amount_mismatch_and_a_refusal_are_told_apart() {
        with_env(vars(None), || async {
            for (answer, kind, code) in [
                (
                    json!({ "status": "error", "code": 2 }),
                    ErrorKind::AlreadyVerified,
                    Some("2"),
                ),
                (
                    json!({ "status": "error", "code": "-10" }),
                    ErrorKind::AmountMismatch,
                    Some("-10"),
                ),
                (
                    json!({ "status": "error", "code": -9, "message": "wrong pin" }),
                    ErrorKind::AuthFailed,
                    Some("-9"),
                ),
                (json!({}), ErrorKind::Uncertain, None),
            ] {
                let _http = client::fake().with("panel.aqayepardakht.ir/*", answer.clone());
                let error = Driver::verify(
                    &driver().await,
                    &verify_request(paid_callback(), Some(10_000)),
                )
                .await
                .unwrap_err();

                assert_eq!(error.kind(), kind, "{answer}");
                assert_eq!(error.provider_code(), code, "{answer}");
                assert_eq!(error.transaction_id(), Some("abc123"));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_buyer_who_left_without_paying_cancelled_and_asked_nothing() {
        with_env(vars(None), || async {
            let http = client::fake().with("panel.aqayepardakht.ir/*", json!({}));
            let driver = driver().await;
            let cancelled = Driver::verify(
                &driver,
                &verify_request(Callback::from_pairs([("transid", "abc123")]), None),
            )
            .await
            .unwrap_err();

            assert!(cancelled.is_user_cancelled());
            assert_eq!(cancelled.transaction_id(), Some("abc123"));

            // The callback's `status` says the transaction failed, even with a tracking number.
            let failed = Driver::verify(
                &driver,
                &verify_request(
                    Callback::from_pairs([
                        ("transid", "abc123"),
                        ("tracking_number", "123456789"),
                        ("status", "0"),
                    ]),
                    Some(10_000),
                ),
            )
            .await
            .unwrap_err();
            assert!(failed.is_user_cancelled());

            let foreign = Driver::verify(
                &driver,
                &verify_request(
                    Callback::from_pairs([("transid", "other"), ("tracking_number", "123456789")]),
                    Some(10_000),
                ),
            )
            .await
            .unwrap_err();
            assert_eq!(foreign.kind(), ErrorKind::Validation);
            assert_eq!(foreign.stage(), Stage::Callback);
            assert_eq!(foreign.transaction_id(), Some("abc123"));

            let unknown_amount = Driver::verify(&driver, &verify_request(paid_callback(), None))
                .await
                .unwrap_err();
            assert_eq!(unknown_amount.kind(), ErrorKind::Validation);
            assert_eq!(unknown_amount.stage(), Stage::Verify);
            http.assert_nothing_sent();
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_answer_is_uncertain_at_verify_and_transient_at_purchase() {
        with_env(vars(None), || async {
            let outage: [client::FakeHandler; 2] = [
                client::response().status(500).into(),
                client::failed_connection(),
            ];
            for answer in outage {
                let _http = client::fake().with("panel.aqayepardakht.ir/*", answer.clone());
                let error = Driver::verify(
                    &driver().await,
                    &verify_request(paid_callback(), Some(10_000)),
                )
                .await
                .unwrap_err();
                assert!(error.is_uncertain(), "{error}");
                assert_eq!(error.transaction_id(), Some("abc123"));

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
        with_env(vars(None), || async {
            let driver = driver().await;

            assert_eq!(
                driver.extract_transaction_id(&paid_callback()).unwrap(),
                "abc123"
            );
            let error = driver
                .extract_transaction_id(&Callback::from_pairs([("tracking_number", "1")]))
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);
            assert_eq!(error.gateway(), Some("aqayepardakht"));
        })
        .await;
    }

    #[tokio::test]
    async fn an_amount_that_isn_t_whole_tomans_is_refused_before_anything_is_sent() {
        with_env(vars(None), || async {
            let http = client::fake().with("panel.aqayepardakht.ir/*", purchase_answer());
            let error = Driver::purchase(
                &driver().await,
                &Invoice::new().amount(Money::from_minor(10_005, Currency::Irr)),
            )
            .await
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Validation);
            http.assert_nothing_sent();
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_setting_is_named() {
        for missing in [
            "MULTIPAY_AQAYEPARDAKHT_PIN",
            "MULTIPAY_AQAYEPARDAKHT_CALLBACK_URL",
        ] {
            let vars: Vec<(String, String)> = vars(None)
                .into_iter()
                .filter(|(name, _)| name != missing)
                .collect();
            with_env(vars, || async {
                let error = Aqayepardakht::new(
                    laravel::config().section::<AqayepardakhtConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{missing}");
                assert!(error.message().contains(missing), "{error}");
                assert_eq!(error.gateway(), Some("aqayepardakht"));
            })
            .await;
        }

        let vars = vars(Some("goofy"));
        with_env(vars, || async {
            let error = Aqayepardakht::new(
                laravel::config().section::<AqayepardakhtConfig>().clone(),
                &settings(),
            )
            .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Config);
            assert!(
                error.message().contains("MULTIPAY_AQAYEPARDAKHT_MODE"),
                "{error}"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_debug_print_never_shows_the_pin() {
        with_env(vars(None), || async {
            let driver = driver().await;

            assert!(!format!("{driver:?}").contains("pin-secret"));
            assert!(format!("{driver:?}").contains("Aqayepardakht"));
        })
        .await;
    }
}
