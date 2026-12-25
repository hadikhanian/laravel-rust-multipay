//! The `sepehr` gateway driver (Bank Saderat's Shaparak gateway).
//!
//! It ports Shetabit Multipay's `Sepehr` driver: a token is asked for the payment, the buyer posts
//! the token to the gateway's page, and the payment is confirmed by the digital receipt the
//! callback carries. Amounts travel in rials.
//!
//! A payment's id is the invoice number the driver sent as `InvoiceID`, which the gateway repeats
//! in its callback. The access token only opens the gateway's page, and the confirm call needs
//! the digital receipt and the terminal, so neither is needed again after the purchase.

use std::fmt;
use std::time::Duration;

use serde_json::{Value, json};

use crate::Settings;
use crate::config::SepehrConfig;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::money::Money;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// The address a token is asked at.
const GET_TOKEN: &str = "https://sepehr.shaparak.ir:8081/V1/PeymentApi/GetToken";

/// The gateway's page the buyer posts the token to.
const PAY: &str = "https://sepehr.shaparak.ir:8080/Pay";

/// The address a payment is confirmed at.
const ADVICE: &str = "https://sepehr.shaparak.ir:8081/V1/PeymentApi/Advice";

/// What the gateway says when the buyer gave up.
const CANCELLED: &str = "تراکنش توسط خریدار کنسل شده است.";

/// What the gateway says when a payment didn't go through, as the PHP driver words it.
const NOT_PAID: &str = "تراکنش نا موفق بود در صورت کسر مبلغ از حساب شما حداکثر پس از 72 ساعت مبلغ به حسابتان برمی‌گردد.";

/// Bank Saderat's Sepehr gateway.
pub struct Sepehr {
    config: SepehrConfig,
    timeout: Duration,
}

impl Sepehr {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "sepehr";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails when the terminal or the callback address is missing, naming the variable that
    /// should hold it.
    pub fn new(config: SepehrConfig, settings: &Settings) -> Result<Self> {
        if config
            .terminal_id
            .as_deref()
            .is_none_or(|terminal| terminal.trim().is_empty())
        {
            return Err(missing("MULTIPAY_SEPEHR_TERMINAL_ID"));
        }
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_SEPEHR_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    fn terminal(&self) -> &str {
        self.config
            .terminal_id
            .as_deref()
            .unwrap_or_default()
            .trim()
    }

    /// Post a form to one of the gateway's addresses and read its JSON answer.
    async fn post(
        &self,
        stage: Stage,
        stakes: Stakes,
        url: &str,
        form: &[(&str, &str)],
    ) -> Result<Value> {
        support::json_request(
            Self::NAME,
            stage,
            stakes,
            http::client().post(url).form(form).timeout(self.timeout),
        )
        .await
    }

    /// Ask the gateway for the payment's token.
    async fn token(
        &self,
        invoice: &Invoice,
        amount: Money,
        order: &str,
        callback: &str,
    ) -> Result<String> {
        let amount = amount.minor().to_string();
        let payload = payload(invoice);
        let mobile = support::detail(invoice, &["mobile", "cellphone", "phone"])
            .and_then(support::text)
            .map(|mobile| mobile.trim().to_owned());
        let mut form = vec![
            ("Amount", amount.as_str()),
            ("callbackURL", callback),
            ("InvoiceID", order),
            ("TerminalID", self.terminal()),
            ("Payload", payload.as_str()),
        ];
        if let Some(mobile) = mobile.as_deref() {
            form.push(("CellNumber", mobile));
        }

        let answer = self
            .post(Stage::Purchase, Stakes::MovesNothing, GET_TOKEN, &form)
            .await?;
        let code = support::integer_of(&answer, &["Status"]);
        match code {
            Some(0) => {}
            Some(code) => return Err(refused(Stage::Purchase, code, &answer)),
            None => return Err(no_status(Stage::Purchase)),
        }
        support::text_of(&answer, &["Accesstoken", "accessToken", "AccessToken"])
            .map(|token| token.trim().to_owned())
            .filter(|token| !token.is_empty())
            .ok_or_else(|| {
                Error::new(
                    ErrorKind::Transient,
                    Stage::Purchase,
                    "the gateway's answer names no access token",
                )
                .with_gateway(Self::NAME)
            })
    }
}

/// What the gateway is told about the payment as `Payload`: the invoice's, or nothing.
fn payload(invoice: &Invoice) -> String {
    support::detail(invoice, &["payload"])
        .and_then(support::text)
        .map(|payload| payload.trim().to_owned())
        .unwrap_or_default()
}

/// The invoice number the payment is asked by: the invoice's own id, or a fresh one.
fn order(invoice: &Invoice) -> String {
    invoice
        .transaction_id
        .as_deref()
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
}

/// The gateway refused the request with this status code.
fn refused(stage: Stage, code: i64, answer: &Value) -> Error {
    let message = support::text_of(answer, &["Description", "Message"])
        .map(|message| message.trim().to_owned())
        .filter(|message| !message.is_empty())
        .or_else(|| translated(stage, code).map(str::to_owned))
        .unwrap_or_else(|| format!("Sepehr refused the request with status {code}"));

    Error::new(ErrorKind::Refused, stage, http::summarize(&message))
        .with_gateway(Sepehr::NAME)
        .with_provider_code(code.to_string())
}

/// What the PHP driver says a status code means, by the step it answers.
fn translated(stage: Stage, code: i64) -> Option<&'static str> {
    match stage {
        Stage::Purchase => match code {
            -1 => Some("تراکنش پیدا نشد."),
            -2 => Some("عدم تطابق ip و یا بسته بودن port 8081"),
            -3 => Some("خطای عمومی – Total Error Exception"),
            -4 => Some("امکان انجام درخواست برای این تراکنش وجود ندارد."),
            -5 => Some("آدرس ip نامعتبر می‌باشد."),
            -6 => Some("عدم فعال بودن سرویس برگشت تراکنش برای پذیرنده"),
            _ => None,
        },
        _ => match code {
            -1 => Some(CANCELLED),
            -2 => Some("زمان انجام تراکنش برای کاربر به پایان رسیده است."),
            -3 => Some("خطای عمومی – Total Error Exception"),
            -4 => Some("امکان انجام درخواست برای این تراکنش وجود ندارد."),
            -5 => Some("آدرس ip نامعتبر می‌باشد."),
            -6 => Some("عدم فعال بودن سرویس برگشت تراکنش برای پذیرنده"),
            _ => None,
        },
    }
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
        "the gateway's answer carries no `Status`",
    )
    .with_gateway(Sepehr::NAME)
}

/// What the callback says about the payment: nothing, a cancellation, or a failure with its code.
fn callback_result(callback: &Callback, transaction: &str) -> Result<()> {
    let code = callback
        .get("respcode")
        .map(str::trim)
        .filter(|code| !code.is_empty())
        .and_then(|code| code.parse::<i64>().ok())
        .ok_or_else(|| {
            Error::validation(Stage::Callback, "the callback names no `respcode`")
                .with_gateway(Sepehr::NAME)
                .with_transaction_id(transaction)
        })?;
    match code {
        0 => Ok(()),
        -1 => Err(cancelled(transaction)),
        _ => Err(refused(Stage::Verify, code, &json!({})).with_transaction_id(transaction)),
    }
}

/// What the buyer sees when they give up.
fn cancelled(transaction: &str) -> Error {
    Error::new(ErrorKind::UserCancelled, Stage::Verify, CANCELLED)
        .with_gateway(Sepehr::NAME)
        .with_provider_code("-1")
        .with_transaction_id(transaction)
}

/// The gateway refused the advice with a status other than `Ok` or `Nok`.
fn not_paid(answer: &Value, status: &str, transaction: &str) -> Error {
    let message = support::text_of(answer, &["Description", "Message"])
        .map(|message| message.trim().to_owned())
        .filter(|message| !message.is_empty())
        .unwrap_or_else(|| NOT_PAID.to_owned());

    Error::new(ErrorKind::Refused, Stage::Verify, http::summarize(&message))
        .with_gateway(Sepehr::NAME)
        .with_provider_code(status.to_owned())
        .with_transaction_id(transaction)
}

fn missing(variable: &str) -> Error {
    Error::config(format!(
        "`{variable}` is unset, so the gateway can't be reached"
    ))
    .with_gateway(Sepehr::NAME)
}

impl Driver for Sepehr {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("invoiceid")
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(
                    Stage::Callback,
                    "the callback names no `invoiceid`, so the payment isn't identified",
                )
                .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let amount = invoice
                .check()
                .and_then(|total| total.to_rial())
                .map_err(|error| error.with_gateway(Self::NAME))?;
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_SEPEHR_CALLBACK_URL",
            )?;
            let order = order(invoice);
            let token = self.token(invoice, amount, &order, callback).await?;

            Ok(PurchaseResult {
                transaction_id: order,
                action: PaymentAction::PostForm {
                    url: PAY.to_owned(),
                    fields: vec![
                        ("token".to_owned(), token),
                        ("terminalID".to_owned(), self.terminal().to_owned()),
                    ],
                    cancel_url: None,
                },
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let stored = request.transaction_id.trim();
            let callback_invoice = request
                .callback
                .get("invoiceid")
                .map(str::trim)
                .unwrap_or_default();
            // The callback's invoice is the payment's own id; the saved one is checked against it.
            let transaction = if stored.is_empty() {
                callback_invoice
            } else {
                stored
            };
            if transaction.is_empty() {
                return Err(Error::validation(
                    Stage::Callback,
                    "the callback names no `invoiceid`",
                )
                .with_gateway(Self::NAME));
            }
            if !callback_invoice.is_empty() && callback_invoice != transaction {
                return Err(Error::validation(
                    Stage::Callback,
                    "the callback's `invoiceid` isn't the one this payment was issued",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(transaction));
            }
            callback_result(&request.callback, transaction)?;
            if let Some(amount) = request
                .callback
                .get("amount")
                .map(str::trim)
                .filter(|amount| !amount.is_empty())
                .and_then(|amount| amount.parse::<i64>().ok())
            {
                support::paid(Self::NAME, request, Some(amount))
                    .map_err(|error| error.with_transaction_id(transaction))?;
            }
            let receipt = request
                .callback
                .get("digitalreceipt")
                .map(str::trim)
                .filter(|receipt| !receipt.is_empty())
                .ok_or_else(|| {
                    Error::validation(
                        Stage::Callback,
                        "the callback names no `digitalreceipt`, so the payment can't be confirmed",
                    )
                    .with_gateway(Self::NAME)
                    .with_transaction_id(transaction)
                })?;

            let answer = self
                .post(
                    Stage::Verify,
                    Stakes::MovesMoney,
                    ADVICE,
                    &[("digitalreceipt", receipt), ("Tid", self.terminal())],
                )
                .await
                .map_err(|error| error.with_transaction_id(transaction))?;
            let Some(status) = support::text_of(&answer, &["Status"]) else {
                return Err(no_status(Stage::Verify).with_transaction_id(transaction));
            };
            let status = status.trim().to_owned();
            match status.to_ascii_lowercase().as_str() {
                "ok" => {}
                "duplicate" => {
                    return Err(Error::new(
                        ErrorKind::AlreadyVerified,
                        Stage::Verify,
                        "the gateway confirmed the payment before",
                    )
                    .with_gateway(Self::NAME)
                    .with_provider_code(status)
                    .with_transaction_id(transaction));
                }
                "nok" => {
                    return match support::integer_of(&answer, &["ReturnId"]) {
                        Some(-1) => Err(cancelled(transaction)),
                        Some(code) => {
                            Err(refused(Stage::Verify, code, &answer)
                                .with_transaction_id(transaction))
                        }
                        None => Err(not_paid(&answer, &status, transaction)),
                    };
                }
                _ => return Err(not_paid(&answer, &status, transaction)),
            }
            let paid = support::integer_of(&answer, &["ReturnId"]);
            if paid.is_none() && request.expected_amount()?.is_some() {
                return Err(Error::new(
                    ErrorKind::Uncertain,
                    Stage::Verify,
                    "the gateway confirmed the receipt but named no `ReturnId` amount to check \
                     the invoice against",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(transaction));
            }
            let mut receipt = Receipt::new(transaction);
            receipt.reference_id = request
                .callback
                .get("rrn")
                .map(str::trim)
                .filter(|rrn| !rrn.is_empty())
                .map(str::to_owned);
            receipt.amount = support::paid(Self::NAME, request, paid)
                .map_err(|error| error.with_transaction_id(transaction))?;

            Ok(receipt)
        })
    }
}

impl fmt::Debug for Sepehr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sepehr")
            .field(
                "terminal_id",
                &self
                    .config
                    .terminal_id
                    .as_deref()
                    .map_or("missing", |_| "set"),
            )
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
    use laravel::http::client;

    use super::*;
    use crate::drivers::testing::{settings, with_env};
    use crate::money::Currency;

    const CALLBACK: &str = "https://shop.test/callback";
    const TERMINAL: &str = "12345678";

    fn vars() -> Vec<(String, String)> {
        [
            ("MULTIPAY_SEPEHR_TERMINAL_ID", TERMINAL.to_owned()),
            ("MULTIPAY_SEPEHR_CALLBACK_URL", CALLBACK.to_owned()),
            ("MULTIPAY_SEPEHR_DESCRIPTION", "configured".to_owned()),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect()
    }

    /// The gateway's settings read from these variables, the way the provider reads them.
    fn config(vars: Vec<(String, String)>) -> SepehrConfig {
        SepehrConfig::from_env(&vars.into_iter().collect())
    }

    async fn driver_with(vars: Vec<(String, String)>) -> Sepehr {
        Sepehr::new(config(vars), &settings()).unwrap()
    }

    async fn driver() -> Sepehr {
        driver_with(vars()).await
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(10_000, Currency::Irt))
            .transaction_id("inv-7")
            .detail("mobile", "09121234567")
    }

    fn verify_request(callback: Callback) -> VerifyRequest {
        VerifyRequest::new("inv-7", callback).with_invoice(invoice())
    }

    fn paid_callback() -> Callback {
        Callback::from_pairs([
            ("respcode", "0"),
            ("digitalreceipt", "DR-1"),
            ("rrn", "871234"),
            ("invoiceid", "inv-7"),
        ])
    }

    fn token_answer() -> Value {
        serde_json::json!({ "Status": 0, "Accesstoken": "tok-1" })
    }

    /// A server error and a lost connection: the two ways a gateway stops answering.
    fn outage() -> Vec<client::FakeHandler> {
        vec![
            client::response().status(500).into(),
            client::failed_connection(),
        ]
    }

    #[tokio::test]
    async fn a_purchase_asks_for_a_token_and_posts_it_to_the_gateway_page() {
        with_env(vars(), || async {
            let http = client::fake().with("sepehr.shaparak.ir:8081/*", token_answer());
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "inv-7");
            assert_eq!(
                purchase.action,
                PaymentAction::PostForm {
                    url: PAY.to_owned(),
                    fields: vec![
                        ("token".to_owned(), "tok-1".to_owned()),
                        ("terminalID".to_owned(), TERMINAL.to_owned()),
                    ],
                    cancel_url: None,
                }
            );
            http.assert_sent(|request| {
                let form = request.data();
                request.url() == GET_TOKEN
                    && form["Amount"] == "100000"
                    && form["callbackURL"] == CALLBACK
                    && form["InvoiceID"] == "inv-7"
                    && form["TerminalID"] == TERMINAL
                    && form["Payload"] == ""
                    && form["CellNumber"] == "09121234567"
            });

            let purchase = Driver::purchase(
                &driver().await,
                &Invoice::new().amount(Money::from_minor(100_000, Currency::Irr)),
            )
            .await
            .unwrap();
            assert_ne!(
                purchase.transaction_id, "",
                "an invoice without an id gets a fresh one"
            );
            let form = http.sent()[1].data();
            assert_eq!(form["Amount"], "100000");
            assert!(form.get("CellNumber").is_none());
            assert_ne!(
                form["InvoiceID"], "inv-7",
                "an invoice without an id gets a fresh one"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_purchase_the_gateway_refuses_carries_its_code_and_a_tokenless_answer_is_transient() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                "sepehr.shaparak.ir:8081/*",
                client::response().json(json!({ "Status": -2, "Description": "ip mismatch" })),
            );
            let error = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Refused);
            assert_eq!(error.provider_code(), Some("-2"));
            assert_eq!(error.message(), "ip mismatch");

            let _http = client::fake().with(
                "sepehr.shaparak.ir:8081/*",
                client::response().json(json!({ "Status": 0 })),
            );
            let error = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Transient);

            let _http = client::fake().with(
                "sepehr.shaparak.ir:8081/*",
                client::response().json(json!({ "Accesstoken": "t" })),
            );
            let error = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Transient);
        })
        .await;
    }

    #[tokio::test]
    async fn a_verified_payment_reports_its_receipt_and_checks_the_amount() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "sepehr.shaparak.ir:8081/V1/PeymentApi/Advice",
                client::response().json(json!({ "Status": "Ok", "ReturnId": 100_000 })),
            );
            let receipt = Driver::verify(&driver().await, &verify_request(paid_callback()))
                .await
                .unwrap();

            assert_eq!(receipt.transaction_id, "inv-7");
            assert_eq!(receipt.reference_id.as_deref(), Some("871234"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(100_000, Currency::Irr))
            );
            http.assert_sent(|request| {
                request.url() == ADVICE
                    && request.data()["digitalreceipt"] == "DR-1"
                    && request.data()["Tid"] == TERMINAL
            });

            let _http = client::fake().with(
                "sepehr.shaparak.ir:8081/V1/PeymentApi/Advice",
                client::response().json(json!({ "Status": "Ok", "ReturnId": 90_000 })),
            );
            let error = Driver::verify(&driver().await, &verify_request(paid_callback()))
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
            assert_eq!(error.transaction_id(), Some("inv-7"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_cancelled_buyer_and_a_failed_one_are_told_apart() {
        with_env(vars(), || async {
            let http = client::fake();
            let driver = driver().await;
            let cancelled = Driver::verify(
                &driver,
                &verify_request(Callback::from_pairs([("respcode", "-1")])),
            )
            .await
            .unwrap_err();
            assert!(cancelled.is_user_cancelled());
            assert_eq!(cancelled.provider_code(), Some("-1"));
            assert_eq!(cancelled.transaction_id(), Some("inv-7"));

            let refused = Driver::verify(
                &driver,
                &verify_request(Callback::from_pairs([("respcode", "-5")])),
            )
            .await
            .unwrap_err();
            assert_eq!(refused.kind(), ErrorKind::Refused);
            assert_eq!(refused.provider_code(), Some("-5"));

            let unnamed = Driver::verify(
                &driver,
                &verify_request(Callback::from_pairs([("rrn", "1")])),
            )
            .await
            .unwrap_err();
            assert_eq!(unnamed.kind(), ErrorKind::Validation);
            assert_eq!(unnamed.stage(), Stage::Callback);

            let no_receipt = Driver::verify(
                &driver,
                &verify_request(Callback::from_pairs([("respcode", "0")])),
            )
            .await
            .unwrap_err();
            assert_eq!(no_receipt.kind(), ErrorKind::Validation);
            http.assert_nothing_sent();
        })
        .await;

        with_env(vars(), || async {
            let _http = client::fake().with(
                "sepehr.shaparak.ir:8081/V1/PeymentApi/Advice",
                client::response().json(json!({ "Status": "Error" })),
            );
            let error = Driver::verify(&driver().await, &verify_request(paid_callback()))
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Refused);
            assert_eq!(error.provider_code(), Some("Error"));
            assert_eq!(error.message(), NOT_PAID);
            assert_eq!(error.transaction_id(), Some("inv-7"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_repeated_advice_is_already_verified_and_advice_statuses_are_read_by_case() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                "sepehr.shaparak.ir:8081/V1/PeymentApi/Advice",
                client::response().json(json!({ "Status": "Duplicate", "ReturnId": 100_000 })),
            );
            let error = Driver::verify(&driver().await, &verify_request(paid_callback()))
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AlreadyVerified);
            assert_eq!(error.provider_code(), Some("Duplicate"));
            assert_eq!(error.transaction_id(), Some("inv-7"));

            let _http = client::fake().with(
                "sepehr.shaparak.ir:8081/V1/PeymentApi/Advice",
                client::response().json(json!({ "Status": "OK", "ReturnId": "100000" })),
            );
            let receipt = Driver::verify(&driver().await, &verify_request(paid_callback()))
                .await
                .unwrap();
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(100_000, Currency::Irr))
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_nok_advice_names_its_code_and_a_missing_return_id_is_uncertain() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                "sepehr.shaparak.ir:8081/V1/PeymentApi/Advice",
                client::response().json(json!({ "Status": "Nok", "ReturnId": "-2" })),
            );
            let error = Driver::verify(&driver().await, &verify_request(paid_callback()))
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Refused);
            assert_eq!(error.provider_code(), Some("-2"));
            assert!(
                error.message().contains("پایان رسیده"),
                "{}",
                error.message()
            );

            let _http = client::fake().with(
                "sepehr.shaparak.ir:8081/V1/PeymentApi/Advice",
                client::response().json(json!({ "Status": "Nok", "ReturnId": "-1" })),
            );
            let error = Driver::verify(&driver().await, &verify_request(paid_callback()))
                .await
                .unwrap_err();
            assert!(error.is_user_cancelled());
            assert_eq!(error.provider_code(), Some("-1"));

            let _http = client::fake().with(
                "sepehr.shaparak.ir:8081/V1/PeymentApi/Advice",
                client::response().json(json!({ "Status": "Ok" })),
            );
            let error = Driver::verify(&driver().await, &verify_request(paid_callback()))
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Uncertain);
            assert!(error.message().contains("ReturnId"), "{}", error.message());
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_for_another_invoice_or_amount_is_refused_before_advice() {
        with_env(vars(), || async {
            let http = client::fake();
            let driver = driver().await;
            let other = Callback::from_pairs([
                ("respcode", "0"),
                ("digitalreceipt", "DR-1"),
                ("invoiceid", "inv-8"),
            ]);
            let error = Driver::verify(&driver, &verify_request(other))
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);
            assert_eq!(error.transaction_id(), Some("inv-7"));

            let short = Callback::from_pairs([
                ("respcode", "0"),
                ("digitalreceipt", "DR-1"),
                ("invoiceid", "inv-7"),
                ("amount", "90000"),
            ]);
            let error = Driver::verify(&driver, &verify_request(short))
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
            assert_eq!(error.transaction_id(), Some("inv-7"));
            http.assert_nothing_sent();
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_confirm_is_uncertain_and_a_lost_token_request_is_transient() {
        for answer in outage() {
            with_env(vars(), || async {
                let http = client::fake().with("sepehr.shaparak.ir:8081/*", answer);
                let error = Driver::verify(&driver().await, &verify_request(paid_callback()))
                    .await
                    .unwrap_err();
                assert!(error.is_uncertain(), "{error}");
                assert_eq!(error.transaction_id(), Some("inv-7"));
                assert_eq!(http.sent().len(), 1);
            })
            .await;
        }
        for answer in outage() {
            with_env(vars(), || async {
                let http = client::fake().with("sepehr.shaparak.ir:8081/*", answer);
                let error = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Transient, "{error}");
                assert_eq!(http.sent().len(), 1);
            })
            .await;
        }
        with_env(vars(), || async {
            let _http = client::fake().with(
                "sepehr.shaparak.ir:8081/V1/PeymentApi/Advice",
                client::response().body("<html>busy</html>"),
            );
            let error = Driver::verify(&driver().await, &verify_request(paid_callback()))
                .await
                .unwrap_err();
            assert!(error.is_uncertain(), "{error}");
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_names_the_payment_by_its_invoice_number() {
        with_env(vars(), || async {
            let driver = driver().await;
            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_query(
                        "?respcode=0&rrn=1&invoiceid=inv-7"
                    ))
                    .unwrap(),
                "inv-7"
            );
            let error = driver
                .extract_transaction_id(&Callback::from_pairs([("respcode", "0")]))
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.gateway(), Some("sepehr"));
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_setting_is_named() {
        for variable in [
            "MULTIPAY_SEPEHR_TERMINAL_ID",
            "MULTIPAY_SEPEHR_CALLBACK_URL",
        ] {
            let vars: Vec<(String, String)> = vars()
                .into_iter()
                .filter(|(name, _)| name != variable)
                .collect();
            with_env(vars.clone(), || async {
                let error = Sepehr::new(config(vars), &settings()).unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Config, "{variable}");
                assert!(error.message().contains(variable), "{error}");
                assert_eq!(error.gateway(), Some("sepehr"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn debug_never_prints_the_terminal() {
        with_env(vars(), || async {
            let printed = format!("{:?}", driver().await);

            assert!(!printed.contains(TERMINAL), "{printed}");
            assert!(printed.contains("Sepehr"));
        })
        .await;
    }
}
