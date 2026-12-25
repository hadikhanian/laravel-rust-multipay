//! The `sep` gateway, Saman Electronic Payment's OnlinePG.
//!
//! A payment starts with a token, which the buyer carries to the payment page and the gateway
//! echoes back, and is confirmed through the gateway's verify service. The [`blupay`](super::BluPay)
//! gateway runs the same flow.

use std::fmt;
use std::time::Duration;

use serde_json::{Value, json};
use uuid::Uuid;

use crate::config::{SepConfig, Settings};
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::money::Money;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

pub(crate) const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

const TOKEN_URL: &str = "https://sep.shaparak.ir/onlinepg/onlinepg";
const VERIFY_URL: &str = "https://sep.shaparak.ir/verifyTxnRandomSessionkey/ipg/VerifyTransaction";
const PAY_URL: &str = "https://sep.shaparak.ir/OnlinePG/OnlinePG";

/// What the buyer sees when they give up.
pub const CANCELLED_MESSAGE: &str = "تراکنش توسط خریدار لغو شده است.";

/// Where the buyer is sent to pay once a token is issued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PayUrl {
    /// The OnlinePG address the settings name.
    Configured,
    /// The token answer's `X-IPG-Url` header when it carries one, and the OnlinePG address otherwise.
    FromHeader,
}

/// One OnlinePG flow, which [`Sep`] and [`BluPay`](super::BluPay) run under their own names.
pub(crate) struct OnlinePg {
    config: SepConfig,
    name: &'static str,
    pay_url: PayUrl,
    timeout: Duration,
}

impl OnlinePg {
    /// Build the flow for a gateway, from the gateway's settings and the application's.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`] error when the terminal id is unset.
    pub(crate) fn new(
        name: &'static str,
        config: SepConfig,
        settings: &Settings,
        pay_url: PayUrl,
    ) -> Result<Self> {
        if config
            .terminal_id
            .as_deref()
            .is_none_or(|id| id.trim().is_empty())
        {
            return Err(Error::config(format!(
                "`MULTIPAY_SEP_TERMINAL_ID` is unset, so `{name}` has no terminal"
            ))
            .with_gateway(name));
        }

        Ok(Self {
            config,
            name,
            pay_url,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The token the gateway echoes back to the application, which names the payment.
    pub(crate) fn transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("token")
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `token`")
                    .with_gateway(self.name)
            })
    }

    /// Start a payment: ask for a token, and send the buyer to the page it opens.
    pub(crate) async fn purchase(&self, invoice: &Invoice) -> Result<PurchaseResult> {
        let callback = support::callback(
            invoice,
            self.config.callback_url.as_deref(),
            self.name,
            "MULTIPAY_SEP_CALLBACK_URL",
        )?;
        let terminal = self.config.terminal_id.as_deref().unwrap_or_default();
        let res_num = |name: &str| {
            invoice
                .details
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .and_then(|(_, value)| support::text(value))
                .filter(|text| !text.trim().is_empty())
                .map(|text| text.trim().to_owned())
                .unwrap_or_default()
        };
        let body = json!({
            "action": "token",
            "TerminalId": terminal,
            "Amount": self.amount(invoice.check())?.minor(),
            "ResNum": invoice.transaction_id.clone().unwrap_or_else(|| Uuid::new_v4().to_string()),
            "RedirectUrl": callback,
            "CellNumber": support::detail(invoice, &["mobile"])
                .and_then(support::text)
                .map(|mobile| mobile.trim().to_owned())
                .unwrap_or_default(),
            "ResNum1": res_num("ResNum1"),
            "ResNum2": res_num("ResNum2"),
            "ResNum3": res_num("ResNum3"),
            "ResNum4": res_num("ResNum4"),
        });
        let response = support::send(
            self.name,
            Stage::Purchase,
            Stakes::MovesNothing,
            http::client()
                .post(TOKEN_URL)
                .header("Content-Type", "application/json")
                .json(&body)
                .timeout(self.timeout),
        )
        .await?;
        let answer = support::json_of(self.name, Stage::Purchase, Stakes::MovesNothing, &response)?;
        let page = match self.pay_url {
            PayUrl::Configured => PAY_URL.to_owned(),
            PayUrl::FromHeader => self.pay_page(&response)?,
        };

        // The PHP driver tells an empty `status` apart from a refusal that names
        // `errorCode`: `empty()` is true for a missing status, `0` and `"0"`.
        if empty(support::field(&answer, &["status"])) {
            return Err(Error::new(
                ErrorKind::Refused,
                Stage::Purchase,
                "the gateway's answer names no status",
            )
            .with_gateway(self.name)
            .with_provider_code("13"));
        }
        if support::integer_of(&answer, &["status"]) != Some(1) {
            return Err(self.refused(
                Stage::Purchase,
                &answer,
                "errorCode",
                "the gateway didn't issue a token",
            ));
        }
        let token = support::text_of(&answer, &["token"])
            .map(|token| token.trim().to_owned())
            .filter(|token| !token.is_empty())
            .ok_or_else(|| {
                self.refused(
                    Stage::Purchase,
                    &answer,
                    "errorCode",
                    "the gateway's answer names no token",
                )
            })?;

        Ok(PurchaseResult {
            transaction_id: token.clone(),
            action: PaymentAction::PostForm {
                url: page,
                fields: vec![
                    ("Token".to_owned(), token),
                    ("GetMethod".to_owned(), "false".to_owned()),
                ],
                cancel_url: None,
            },
        })
    }

    /// The payment page of a token answer: its `X-IPG-Url` header when it carries a usable one,
    /// and the OnlinePG address otherwise. A header that isn't an `http` or `https` address is
    /// refused, never followed.
    fn pay_page(&self, response: &laravel::http::client::Response) -> Result<String> {
        response
            .header("X-IPG-Url")
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map_or_else(|| Ok(PAY_URL.to_owned()), |url| {
                http::url_with_query(url, &[]).map_err(|_| {
                    Error::validation(
                        Stage::Purchase,
                        "the gateway's `X-IPG-Url` header isn't an absolute `http://` or `https://` address",
                    )
                    .with_gateway(self.name)
                })
            })
    }

    /// Confirm that the buyer paid, by asking the gateway about the callback's `RefNum`.
    pub(crate) async fn verify(&self, request: &VerifyRequest) -> Result<Receipt> {
        // The PHP driver casts `Status` to an int: a missing status is `0`, and only
        // `2` means the payment completed at the gateway.
        let status = request
            .callback
            .get("Status")
            .map(str::trim)
            .and_then(|status| status.parse::<i64>().ok())
            .unwrap_or(0);
        if status != 2 {
            let error = if status == 1 {
                Error::new(ErrorKind::UserCancelled, Stage::Verify, CANCELLED_MESSAGE)
            } else {
                Error::new(
                    ErrorKind::Refused,
                    Stage::Verify,
                    format!("the gateway didn't complete the payment (status {status})"),
                )
            };

            return Err(error
                .with_gateway(self.name)
                .with_transaction_id(&request.transaction_id)
                .with_provider_code(status.to_string()));
        }

        // The gateway's verify endpoint resolves the payment by the callback's `RefNum`,
        // not by the purchase token the application stored as its transaction id.
        let invalid = |reason: &str| {
            Error::validation(Stage::Callback, format!("the callback {reason}"))
                .with_gateway(self.name)
                .with_transaction_id(&request.transaction_id)
        };
        let ref_num = request
            .callback
            .get("RefNum")
            .map(str::trim)
            .filter(|ref_num| !ref_num.is_empty())
            .ok_or_else(|| invalid("names no `RefNum`"))?;

        let body = json!({
            "RefNum": ref_num,
            "TerminalNumber": self.config.terminal_id,
        });
        let answer = support::json_request(
            self.name,
            Stage::Verify,
            Stakes::MovesMoney,
            http::client()
                .post(VERIFY_URL)
                .header("Content-Type", "application/json")
                .json(&body)
                .timeout(self.timeout),
        )
        .await?;
        let code = support::integer_of(&answer, &["ResultCode"]).ok_or_else(|| {
            Error::new(
                ErrorKind::Uncertain,
                Stage::Verify,
                "the gateway's answer carries no result code",
            )
            .with_gateway(self.name)
            .with_transaction_id(&request.transaction_id)
        })?;

        match code {
            0 => {}
            -2 => {
                return Err(Error::new(
                    ErrorKind::AlreadyVerified,
                    Stage::Verify,
                    "the payment was verified before",
                )
                .with_gateway(self.name)
                .with_transaction_id(&request.transaction_id)
                .with_provider_code("-2"));
            }
            -107 => {
                return Err(Error::new(
                    ErrorKind::AmountMismatch,
                    Stage::Verify,
                    "the gateway says the paid amount doesn't match the invoice",
                )
                .with_gateway(self.name)
                .with_transaction_id(&request.transaction_id)
                .with_provider_code("-107"));
            }
            code => {
                return Err(Error::new(
                    ErrorKind::Refused,
                    Stage::Verify,
                    format!("the gateway didn't confirm the payment (result code {code})"),
                )
                .with_gateway(self.name)
                .with_transaction_id(&request.transaction_id)
                .with_provider_code(code.to_string()));
            }
        }

        let detail = &answer["TransactionDetail"];
        let mut receipt = Receipt::new(&request.transaction_id);

        // The PHP receipt's reference is the callback's `RefNum`, which is what was
        // sent to verify.
        receipt.reference_id = Some(ref_num.to_owned());
        receipt.card_pan_masked =
            support::text_of(detail, &["MaskedPan"]).map(|pan| pan.trim().to_owned());
        let paid_rial = support::integer_of(detail, &["AffectiveAmount"]);
        if paid_rial.is_none() && request.expected_amount()?.is_some() {
            return Err(Error::new(
                ErrorKind::AmountMismatch,
                Stage::Verify,
                "the gateway's answer names no paid amount",
            )
            .with_gateway(self.name)
            .with_transaction_id(&request.transaction_id)
            .with_provider_code("-107"));
        }
        receipt.amount = match support::paid(self.name, request, paid_rial) {
            Ok(amount) => amount,
            Err(error) => return Err(error.with_provider_code("-107")),
        };
        for (name, field) in [
            ("traceNo", "StraceNo"),
            ("referenceNo", "RRN"),
            ("RefNum", "RefNum"),
            ("cardNo", "MaskedPan"),
            ("TerminalNumber", "TerminalNumber"),
            ("OrginalAmount", "OrginalAmount"),
            ("AffectiveAmount", "AffectiveAmount"),
            ("StraceDate", "StraceDate"),
        ] {
            if let Some(value) = support::field(detail, &[field]) {
                receipt.details.insert(name.to_owned(), value.clone());
            }
        }
        // SEP documents and answers disagree on the amount's name; the PHP driver
        // exposes `OrginalAmount` as `Amount` as well.
        if let Some(value) = support::field(detail, &["OrginalAmount"]) {
            receipt.details.insert("Amount".to_owned(), value.clone());
        }
        if let Some(res_num) = request.callback.get("ResNum") {
            receipt
                .details
                .insert("transactionId".to_owned(), Value::from(res_num));
        }

        Ok(receipt)
    }

    /// The invoice's total in rials, which is the unit the gateway counts in.
    fn amount(&self, total: Result<Money>) -> Result<Money> {
        total
            .and_then(|total| total.to_rial())
            .map_err(|error| error.with_gateway(self.name))
    }

    /// The gateway's refusal of an answer, with its own code when the answer carries one.
    fn refused(&self, stage: Stage, answer: &Value, code: &str, fallback: &str) -> Error {
        let refusal = Error::new(ErrorKind::Refused, stage, fallback).with_gateway(self.name);

        match support::text_of(answer, &[code]) {
            Some(code) => refusal.with_provider_code(code.into_owned()),
            None => refusal,
        }
    }
}

/// Whether a scalar JSON value is what PHP's `empty()` calls empty.
fn empty(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::Bool(flag)) => !*flag,
        Some(Value::String(text)) => text.is_empty() || text == "0",
        Some(Value::Number(_)) => support::integer(value.unwrap_or(&Value::Null)) == Some(0),
        Some(Value::Array(items)) => items.is_empty(),
        Some(Value::Object(map)) => map.is_empty(),
    }
}

/// The `sep` gateway.
pub struct Sep(OnlinePg);

impl Sep {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "sep";

    /// Build the driver from the gateway's settings and the application's.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`] error when the terminal id is unset.
    pub fn new(config: SepConfig, settings: &Settings) -> Result<Self> {
        OnlinePg::new(Self::NAME, config, settings, PayUrl::Configured).map(Self)
    }
}

impl Driver for Sep {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        self.0.transaction_id(callback)
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move { self.0.purchase(invoice).await })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move { self.0.verify(request).await })
    }
}

impl fmt::Debug for Sep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sep")
            .field(
                "terminal_id",
                &self
                    .0
                    .config
                    .terminal_id
                    .as_deref()
                    .map_or("missing", |_| "set"),
            )
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::testing::{settings, with_env};
    use crate::money::Currency;
    use laravel::http::client;

    const ENV: &[(&str, &str)] = &[
        ("MULTIPAY_SEP_TERMINAL_ID", "11223344"),
        ("MULTIPAY_SEP_CALLBACK_URL", "https://shop.test/callback"),
    ];

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(12_500, Currency::Irr))
            .detail("mobile", "09121234567")
            .detail("ResNum2", "basket-7")
    }

    async fn sep() -> Sep {
        Sep::new(
            laravel::config().section::<SepConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn verify_request(amount: Option<i64>) -> VerifyRequest {
        let request = VerifyRequest::new(
            "T1",
            Callback::from_query("?token=T1&ResNum=41&Status=2&RefNum=77&RRN=9"),
        );

        match amount {
            Some(amount) => request.expect(Money::from_minor(amount, Currency::Irr)),
            None => request,
        }
    }

    const VERIFIED: fn() -> Value = || {
        json!({
            "ResultCode": 0,
            "TransactionDetail": {
                "AffectiveAmount": 12500, "OrginalAmount": 12500, "RefNum": 77,
                "RRN": "101910011390", "StraceNo": "2000", "MaskedPan": "5022-29**-****-1569", "TerminalNumber": "11223344"
            }
        })
    };

    #[tokio::test]
    async fn a_purchase_asks_for_a_token_in_rials_and_sends_the_buyer_to_the_page() {
        with_env(ENV.to_vec(), || async {
            let http = laravel::http::client::fake().with(
                "sep.shaparak.ir/onlinepg/*",
                client::response().json(json!({ "status": 1, "token": "T1" })),
            );
            let purchase = Driver::purchase(
                &sep().await,
                &invoice().callback_url("https://shop.test/other"),
            )
            .await
            .unwrap();

            http.assert_sent(|request| {
                let body = request.json::<Value>().unwrap();
                request.url() == TOKEN_URL
                    && body["action"] == "token"
                    && body["TerminalId"] == "11223344"
                    && body["Amount"] == 12_500
                    && body["RedirectUrl"] == "https://shop.test/other"
                    && body["CellNumber"] == "09121234567"
                    && body["ResNum2"] == "basket-7"
                    && body["ResNum1"] == ""
                    && body["ResNum"]
                        .as_str()
                        .is_some_and(|res_num| Uuid::parse_str(res_num).is_ok())
            });
            assert_eq!(purchase.transaction_id, "T1");
            assert_eq!(
                purchase.action,
                PaymentAction::PostForm {
                    url: "https://sep.shaparak.ir/OnlinePG/OnlinePG".to_owned(),
                    fields: vec![
                        ("Token".to_owned(), "T1".to_owned()),
                        ("GetMethod".to_owned(), "false".to_owned()),
                    ],
                    cancel_url: None,
                }
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_toman_invoice_is_sent_as_rials_and_the_invoice_names_its_own_res_num() {
        with_env(ENV.to_vec(), || async {
            let http = laravel::http::client::fake()
                .with("sep.shaparak.ir/*", json!({ "status": 1, "token": "T1" }));
            let purchase = Driver::purchase(
                &sep().await,
                &Invoice::new()
                    .amount(Money::from_minor(1_250, Currency::Irt))
                    .transaction_id("order-9"),
            )
            .await
            .unwrap();

            http.assert_sent(|request| {
                let body = request.json::<Value>().unwrap();
                body["Amount"] == 12_500 && body["ResNum"] == "order-9"
            });
            assert_eq!(purchase.transaction_id, "T1");
        })
        .await;
    }

    #[tokio::test]
    async fn a_token_the_gateway_refuses_to_issue_carries_its_code() {
        with_env(ENV.to_vec(), || async {
            // `empty(0)` in PHP is true: a zero status is the "empty status" code 13,
            // before the `errorCode` branch.
            let _http = laravel::http::client::fake().with(
                "sep.shaparak.ir/*",
                json!({ "status": 0, "errorCode": 12, "errorDesc": "terminal not found" }),
            );
            let error = Driver::purchase(&sep().await, &invoice())
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Refused);
            assert_eq!(error.provider_code(), Some("13"));
            assert_eq!(error.gateway(), Some("sep"));

            let _http = laravel::http::client::fake()
                .with("sep.shaparak.ir/*", json!({ "status": 2, "errorCode": 12 }));
            let error = Driver::purchase(&sep().await, &invoice())
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Refused);
            assert_eq!(error.provider_code(), Some("12"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_verify_reads_the_receipt_and_checks_the_amount() {
        with_env(ENV.to_vec(), || async {
            let http = laravel::http::client::fake().with(
                "sep.shaparak.ir/verifyTxnRandomSessionkey/*",
                client::response().json(VERIFIED()),
            );
            let receipt = Driver::verify(&sep().await, &verify_request(Some(12_500)))
                .await
                .unwrap();

            http.assert_sent(|request| {
                let body = request.json::<Value>().unwrap();
                request.url() == VERIFY_URL
                    && body["RefNum"] == "77"
                    && body["TerminalNumber"] == "11223344"
            });
            assert_eq!(receipt.transaction_id, "T1");
            assert_eq!(receipt.reference_id.as_deref(), Some("77"));
            assert_eq!(
                receipt.card_pan_masked.as_deref(),
                Some("5022-29**-****-1569")
            );
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(12_500, Currency::Irr))
            );
            assert_eq!(
                receipt.get_detail("traceNo"),
                Some(&serde_json::json!("2000"))
            );
            assert_eq!(
                receipt.get_detail("referenceNo"),
                Some(&serde_json::json!("101910011390"))
            );
            assert_eq!(receipt.get_detail("RefNum"), Some(&json!(77)));
            assert_eq!(
                receipt.get_detail("cardNo"),
                Some(&json!("5022-29**-****-1569"))
            );
            assert_eq!(receipt.get_detail("transactionId"), Some(&json!("41")));
            assert_eq!(
                receipt.get_detail("TerminalNumber"),
                Some(&json!("11223344"))
            );
            assert_eq!(receipt.get_detail("OrginalAmount"), Some(&json!(12_500)));
            assert_eq!(receipt.get_detail("AffectiveAmount"), Some(&json!(12_500)));
            assert_eq!(receipt.get_detail("Amount"), Some(&json!(12_500)));

            let mismatch = Driver::verify(&sep().await, &verify_request(Some(9_000)))
                .await
                .unwrap_err();

            assert_eq!(mismatch.kind(), ErrorKind::AmountMismatch);
            assert_eq!(mismatch.gateway(), Some("sep"));
            assert_eq!(mismatch.transaction_id(), Some("T1"));

            let unpriced = Driver::verify(&sep().await, &verify_request(None))
                .await
                .unwrap();
            assert_eq!(
                unpriced.amount,
                Some(Money::from_minor(12_500, Currency::Irr))
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_verify_that_ran_before_and_one_the_gateway_refuses() {
        with_env(ENV.to_vec(), || async {
            let _http = laravel::http::client::fake()
                .with("sep.shaparak.ir/*", json!({ "ResultCode": -2 }));
            let error = Driver::verify(&sep().await, &verify_request(Some(12_500)))
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::AlreadyVerified);
            assert_eq!(error.provider_code(), Some("-2"));
            assert_eq!(error.transaction_id(), Some("T1"));

            let http = laravel::http::client::fake()
                .with("sep.shaparak.ir/*", json!({ "ResultCode": -104 }));
            let error = Driver::verify(&sep().await, &verify_request(Some(12_500)))
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Refused);
            assert_eq!(error.provider_code(), Some("-104"));
            http.assert_sent_count(1);

            let _http = laravel::http::client::fake()
                .with("sep.shaparak.ir/*", json!({ "detail": "no code" }));
            let error = Driver::verify(&sep().await, &verify_request(Some(12_500)))
                .await
                .unwrap_err();

            assert_eq!(
                error.kind(),
                ErrorKind::Uncertain,
                "an answer without a result code says nothing"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_provider_amount_mismatch_and_a_missing_amount_are_amount_mismatches() {
        with_env(ENV.to_vec(), || async {
            let _http = laravel::http::client::fake()
                .with("sep.shaparak.ir/*", json!({ "ResultCode": -107 }));
            let error = Driver::verify(&sep().await, &verify_request(Some(12_500)))
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
            assert_eq!(error.provider_code(), Some("-107"));
            assert_eq!(error.transaction_id(), Some("T1"));

            let _http = laravel::http::client::fake().with(
                "sep.shaparak.ir/*",
                json!({ "ResultCode": 0, "TransactionDetail": { "RefNum": 77 } }),
            );
            let error = Driver::verify(&sep().await, &verify_request(Some(12_500)))
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
            assert_eq!(error.provider_code(), Some("-107"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_buyer_who_left_and_a_forged_token_are_told_apart() {
        with_env(ENV.to_vec(), || async {
            let http = laravel::http::client::fake();
            let sep = sep().await;
            let cancelled = Driver::verify(
                &sep,
                &VerifyRequest::new("T1", Callback::from_query("?token=T1&Status=1")),
            )
            .await
            .unwrap_err();

            assert!(cancelled.is_user_cancelled());
            assert_eq!(cancelled.message(), CANCELLED_MESSAGE);
            assert_eq!(cancelled.transaction_id(), Some("T1"));

            let failed = Driver::verify(
                &sep,
                &VerifyRequest::new("T1", Callback::from_query("?token=T1&Status=3")),
            )
            .await
            .unwrap_err();

            assert_eq!(failed.kind(), ErrorKind::Refused);
            assert_eq!(failed.provider_code(), Some("3"));
            let missing_status = Driver::verify(
                &sep,
                &VerifyRequest::new("T1", Callback::from_query("?token=T1&RefNum=77")),
            )
            .await
            .unwrap_err();

            assert_eq!(missing_status.kind(), ErrorKind::Refused);
            let no_ref_num = Driver::verify(
                &sep,
                &VerifyRequest::new("T1", Callback::from_query("?token=T1&Status=2")),
            )
            .await
            .unwrap_err();

            assert_eq!(no_ref_num.kind(), ErrorKind::Validation);
            assert_eq!(no_ref_num.stage(), Stage::Callback);
            http.assert_nothing_sent();

            assert_eq!(
                sep.extract_transaction_id(&Callback::from_query("?token=T1&Status=2"))
                    .unwrap(),
                "T1"
            );
            let missing = sep
                .extract_transaction_id(&Callback::from_query("?Status=2"))
                .unwrap_err();

            assert_eq!(missing.kind(), ErrorKind::Validation);
            assert_eq!(missing.stage(), Stage::Callback);
            assert_eq!(missing.gateway(), Some("sep"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_verify_answer_is_uncertain_and_a_lost_purchase_is_transient() {
        for fake in [
            client::response().status(500).into(),
            client::failed_connection(),
        ] {
            with_env(ENV.to_vec(), || async {
                let http = laravel::http::client::fake().with("sep.shaparak.ir/*", fake);
                let error = Driver::verify(&sep().await, &verify_request(Some(12_500)))
                    .await
                    .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Uncertain, "{error}");
                assert_eq!(error.gateway(), Some("sep"));
                http.assert_sent_count(1);
            })
            .await;
        }

        for fake in [
            client::response().status(500).into(),
            client::failed_connection(),
        ] {
            with_env(ENV.to_vec(), || async {
                let http = laravel::http::client::fake().with("sep.shaparak.ir/*", fake);
                let error = Driver::purchase(&sep().await, &invoice())
                    .await
                    .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Transient, "{error}");
                assert!(!error.is_uncertain());
                http.assert_sent_count(1);
            })
            .await;
        }
    }

    #[tokio::test]
    async fn a_missing_terminal_and_a_missing_callback_are_config_errors() {
        with_env(
            vec![("MULTIPAY_SEP_CALLBACK_URL", "https://shop.test/callback")],
            || async {
                let error = Sep::new(
                    laravel::config().section::<SepConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config);
                assert!(error.message().contains("MULTIPAY_SEP_TERMINAL_ID"));
                assert_eq!(error.gateway(), Some("sep"));
            },
        )
        .await;

        with_env(vec![("MULTIPAY_SEP_TERMINAL_ID", " ")], || async {
            let error = Sep::new(
                laravel::config().section::<SepConfig>().clone(),
                &settings(),
            )
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Config);
        })
        .await;

        with_env(vec![("MULTIPAY_SEP_TERMINAL_ID", "11223344")], || async {
            let error = Driver::purchase(&sep().await, &invoice())
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Config);
            assert!(error.message().contains("MULTIPAY_SEP_CALLBACK_URL"));
        })
        .await;
    }

    #[tokio::test]
    async fn debug_never_prints_the_terminal() {
        with_env(ENV.to_vec(), || async {
            let printed = format!("{:?}", sep().await);

            assert!(!printed.contains("11223344"), "{printed}");
        })
        .await;
    }
}
