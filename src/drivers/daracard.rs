//! The `daracard` gateway driver: Dara Card's IPG REST API (v0).
//!
//! It ports what Shetabit Multipay's `Daracard` driver does: a payment asked for in rials under
//! the terminal and merchant codes, with `TerminalId;OrderId;Amount` sealed in Triple DES as the
//! signature, a payment page the gateway's `PurchaseToken` opens, and a server-side verify by
//! the `Token` the gateway sends the buyer back with.
//!
//! A payment's id is the purchase answer's `PurchaseToken`.

use std::borrow::Cow;
use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};

use crate::Settings;
use crate::config::DaracardConfig;
use crate::crypto;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// Where a payment is asked for.
const PURCHASE: &str = "https://ipg.daracard.co/api/v0/Request/PaymentRequest/";
/// The page the buyer pays at; its single-page app reads the token from the path after the
/// `#/purchase/` fragment.
const PAY: &str = "https://ipg.daracard.co/#/purchase/";
/// Where a payment is confirmed.
const VERIFY: &str = "https://ipg.daracard.co/api/v0/Advice/Verify/";

/// Dara Card's payment gateway.
pub struct Daracard {
    config: DaracardConfig,
    /// The merchant code as its base64 decodes: the 16 or 24 bytes the signature is sealed with.
    key: Vec<u8>,
    timeout: Duration,
}

impl Daracard {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "daracard";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails when the merchant code, the terminal code or the callback address is missing, when
    /// the merchant code isn't base64 for a 16- or 24-byte Triple DES key, naming the variable
    /// that should hold it.
    pub fn new(config: DaracardConfig, _settings: &Settings) -> Result<Self> {
        if config.terminal_id.as_deref().is_none_or(str::is_empty) {
            return Err(Error::config(
                "`MULTIPAY_DARACARD_TERMINAL_ID` is unset, so the gateway can't tell the \
                 terminal apart",
            )
            .with_gateway(Self::NAME));
        }
        let key = config
            .merchant_id
            .as_ref()
            .filter(|merchant| !merchant.is_empty())
            .and_then(|merchant| BASE64.decode(merchant.expose().trim()).ok())
            .filter(|key: &Vec<u8>| matches!(key.len(), 16 | 24))
            .ok_or_else(|| {
                Error::config(
                    "`MULTIPAY_DARACARD_MERCHANT_ID` is unset, or isn't a base64 Triple DES \
                     key of 16 or 24 bytes",
                )
                .with_gateway(Self::NAME)
            })?;
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_DARACARD_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            key,
            timeout: http::timeout(_settings.timeout_seconds),
        })
    }

    /// The signature of a purchase request: `TerminalId;OrderId;Amount` sealed with Triple DES
    /// in ECB, sent as base64 and then in base64 again, as the PHP driver's two encodings ask.
    ///
    /// # Errors
    ///
    /// Fails only when the key can't seal the text, which a key [`new`](Self::new) accepted never
    /// does.
    fn sign(&self, order_id: &str, amount: i64) -> Result<String> {
        let text = format!("{};{order_id};{amount}", self.terminal());
        crypto::triple_des_ecb_encrypt(&self.key, text.as_bytes())
            .map(|sealed| {
                let encoded = BASE64.encode(sealed);
                BASE64.encode(encoded.as_bytes())
            })
            .map_err(|_| {
                Error::config(
                    "`MULTIPAY_DARACARD_MERCHANT_ID` isn't a base64 Triple DES key of 16 or 24 \
                     bytes",
                )
                .with_gateway(Self::NAME)
            })
    }

    /// The terminal code every purchase request carries.
    fn terminal(&self) -> &str {
        self.config.terminal_id.as_deref().unwrap_or_default()
    }

    /// The merchant code as the setting holds it: base64 text the signature is sealed with.
    fn merchant_id(&self) -> &str {
        self.config
            .merchant_id
            .as_ref()
            .map_or("", |merchant| merchant.expose())
    }

    /// The order id the request is signed with: the configured one, the payment's own id, or a
    /// fresh uuid when the application set neither.
    fn order_id(&self, invoice: &Invoice) -> String {
        if let Some(order_id) = self
            .config
            .order_id
            .as_deref()
            .map(str::trim)
            .filter(|order_id| !order_id.is_empty())
        {
            return order_id.to_owned();
        }
        if let Some(order_id) = invoice
            .transaction_id
            .as_deref()
            .map(str::trim)
            .filter(|order_id| !order_id.is_empty())
        {
            return order_id.to_owned();
        }

        uuid::Uuid::new_v4().to_string()
    }

    /// Send a JSON request and read the gateway's answer.
    async fn request(&self, stage: Stage, stakes: Stakes, url: &str, body: Value) -> Result<Value> {
        let request = http::client()
            .post(url)
            .header("Content-Type", "application/json")
            .json(body)
            .timeout(self.timeout);

        support::json_request(Self::NAME, stage, stakes, request).await
    }
}

impl Driver for Daracard {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("Token")
            .filter(|token| !token.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `Token`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_DARACARD_CALLBACK_URL",
            )?;
            let amount = invoice.check()?.to_rial()?.minor();
            let order_id = self.order_id(invoice);
            let sign_data = self.sign(&order_id, amount)?;
            let answer = self
                .request(
                    Stage::Purchase,
                    Stakes::MovesNothing,
                    PURCHASE,
                    json!({
                        "TerminalId": self.terminal(),
                        "MerchantId": self.merchant_id(),
                        "description": text_detail(invoice, &["description"]),
                        "Amount": amount,
                        "OrderId": order_id,
                        "LocalDateTime": local_date_time(),
                        "SignData": sign_data,
                        "ReturnUrl": callback,
                    }),
                )
                .await?;
            if let Some(code) =
                support::integer_of(&answer, &["resultCode"]).filter(|code| *code != 0)
            {
                return Err(refused(&answer, &code.to_string()));
            }
            if let Some(status) = support::integer_of(&answer, &["status_code", "statusCode"])
                .filter(|status| *status != 200)
            {
                return Err(refused(&answer, &status.to_string()));
            }
            let token = purchase_token(&answer)
                .filter(|token| !token.trim().is_empty())
                .map(|token| token.trim().to_owned())
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Transient,
                        Stage::Purchase,
                        "the gateway's answer names no purchase token",
                    )
                    .with_gateway(Self::NAME)
                })?;
            let pay = format!("{PAY}{token}");

            Ok(PurchaseResult {
                transaction_id: token,
                action: PaymentAction::Redirect(pay),
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let stored = request.transaction_id.trim();
            let callback_token = request
                .callback
                .get("Token")
                .map(str::trim)
                .filter(|token| !token.is_empty());
            if let Some(token) = callback_token
                && !stored.is_empty()
                && token != stored
            {
                return Err(Error::validation(
                    Stage::Callback,
                    "the callback names another payment than the one being confirmed",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(stored));
            }
            let token = callback_token
                .filter(|_| stored.is_empty())
                .unwrap_or(stored);
            if token.is_empty() {
                return Err(
                    Error::validation(Stage::Callback, "the callback names no `Token`")
                        .with_gateway(Self::NAME),
                );
            }
            let answer = self
                .request(
                    Stage::Verify,
                    Stakes::MovesMoney,
                    VERIFY,
                    json!({ "Token": token }),
                )
                .await
                .map_err(|error| error.with_transaction_id(token))?;
            let code = support::integer_of(&answer, &["resultCode"]);
            if code != Some(0) {
                let message = support::text_of(&answer, &["resultMessage"])
                    .map(|message| message.trim().to_owned())
                    .filter(|message| !message.is_empty())
                    .unwrap_or_else(|| "the gateway didn't confirm the payment".to_owned());
                let mut refusal = Error::new(ErrorKind::Refused, Stage::Verify, message)
                    .with_gateway(Self::NAME)
                    .with_transaction_id(token);
                if let Some(code) = code {
                    refusal = refusal.with_provider_code(code.to_string());
                }

                return Err(refusal);
            }

            let issuer = support::text_of(&answer, &["IssuerRRN"])
                .map(|text| text.trim().to_owned())
                .filter(|text| !text.is_empty());
            let acquirer = support::text_of(&answer, &["AcquirerRRN"])
                .map(|text| text.trim().to_owned())
                .filter(|text| !text.is_empty());
            let mut receipt = Receipt::new(token);
            receipt.reference_id = request
                .callback
                .get("referenceCode")
                .map(str::trim)
                .filter(|code| !code.is_empty())
                .map(str::to_owned)
                .or_else(|| issuer.clone())
                .or_else(|| acquirer.clone());
            // The verify answer is asked for in rials too, as the purchase was.
            receipt.amount = support::paid(
                Self::NAME,
                request,
                support::integer_of(&answer, &["Amount"]),
            )?;
            receipt.details.insert(
                "referenceNo".to_owned(),
                json!(format!(
                    "IssuerRRN: {}, AcquirerRRN: {}",
                    issuer.unwrap_or_default(),
                    acquirer.unwrap_or_default()
                )),
            );

            Ok(receipt)
        })
    }
}

impl fmt::Debug for Daracard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Daracard")
            .field("callback_url", &self.config.callback_url)
            .field("order_id", &self.config.order_id)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

/// Text of an invoice detail, trimmed.
fn text_detail(invoice: &Invoice, names: &[&str]) -> Option<String> {
    support::detail(invoice, names)
        .and_then(support::text)
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// The purchase token as the PHP driver reads it: `ResultData.PurchaseToken`, or `Token` as
/// some integrations spell it.
fn purchase_token(answer: &Value) -> Option<Cow<'_, str>> {
    support::field(answer, &["ResultData"])
        .and_then(|result| support::text_of(result, &["PurchaseToken", "Token"]))
}

/// A purchase the gateway refused with a business code in a `2xx` answer.
fn refused(answer: &Value, code: &str) -> Error {
    let message = support::text_of(answer, &["resultMessage", "content", "message"])
        .map(|message| message.trim().to_owned())
        .filter(|message| !message.is_empty())
        .unwrap_or_else(|| "the gateway refused the purchase".to_owned());

    Error::new(ErrorKind::Refused, Stage::Purchase, message)
        .with_gateway(Daracard::NAME)
        .with_provider_code(code)
}

/// Iran's clock zone: three and a half hours past UTC, with no daylight saving since 2022.
const IRAN_OFFSET: u64 = 3 * 3_600 + 1_800;

/// The local date and time the payment is asked with, as `Y-m-d H:i:s` in Iran's time.
fn local_date_time() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
        .saturating_add(IRAN_OFFSET);

    local_date_time_at(seconds)
}

/// The calendar date and clock time of a moment in Iran, as `Y-m-d H:i:s`.
fn local_date_time_at(seconds: u64) -> String {
    const DAY: u64 = 86_400;
    let (year, month, day) = civil_from_days(i64::try_from(seconds / DAY).unwrap_or(0));
    let time = seconds % DAY;

    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}",
        time / 3_600,
        time % 3_600 / 60,
        time % 60
    )
}

/// The civil date of a day since the Unix epoch (Howard Hinnant's `civil_from_days`).
fn civil_from_days(day: i64) -> (i64, u64, u64) {
    let day = day + 719_468;
    let era = day.div_euclid(146_097);
    let day_of_era = day.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };

    (
        year + i64::from(month <= 2),
        u64::try_from(month).unwrap_or(1),
        u64::try_from(day).unwrap_or(1),
    )
}

#[cfg(test)]
mod tests {
    use laravel::http::client;

    use super::*;
    use crate::drivers::testing::{settings, with_env};
    use crate::money::{Currency, Money};

    const KEY: [u8; 24] = [7; 24];

    fn merchant_id() -> String {
        BASE64.encode(KEY)
    }

    fn vars() -> Vec<(String, String)> {
        [
            ("MULTIPAY_DARACARD_MERCHANT_ID", merchant_id().as_str()),
            ("MULTIPAY_DARACARD_TERMINAL_ID", "12345678"),
            (
                "MULTIPAY_DARACARD_CALLBACK_URL",
                "https://shop.test/callback",
            ),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
    }

    async fn driver() -> Daracard {
        Daracard::new(
            laravel::config().section::<DaracardConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(10_000, Currency::Irt))
            .transaction_id("order-1")
            .detail("description", "An order")
    }

    fn verify_request() -> VerifyRequest {
        VerifyRequest::new(
            "purchase-token-1",
            Callback::from_pairs([("Token", "purchase-token-1"), ("referenceCode", "ref-1")]),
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
    async fn a_purchase_is_signed_in_rials_and_opens_the_page_by_its_token() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "ipg.daracard.co/api/v0/Request/PaymentRequest/",
                client::response().json(json!({
                    "status_code": 200,
                    "ResultData": { "PurchaseToken": "purchase-token-1" }
                })),
            );
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "purchase-token-1");
            // The page's single-page app reads the token from the route's path, after the
            // `#/purchase/` fragment.
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect(
                    "https://ipg.daracard.co/#/purchase/purchase-token-1".to_owned()
                )
            );
            http.assert_sent(|request| {
                let mut body = request.json::<Value>().unwrap();
                let local = body["LocalDateTime"].as_str().unwrap();
                assert_eq!(local.len(), 19, "{local}");
                body["LocalDateTime"] = json!("");
                request.url() == "https://ipg.daracard.co/api/v0/Request/PaymentRequest/"
                    && request.header("content-type") == Some("application/json")
                    && body
                        == json!({
                            "TerminalId": "12345678",
                            "MerchantId": merchant_id(),
                            "description": "An order",
                            "Amount": 100_000,
                            "OrderId": "order-1",
                            "LocalDateTime": "",
                            // What Triple DES seals `12345678;order-1;100000` with, in base64
                            // and then in base64 again, as PHP's `openssl_encrypt(..., 0)`
                            // followed by `base64_encode` gives for the key `[7; 24]`.
                            "SignData": "Q3Zja3FnZC9qVlpkc1RRcm9WTVVpK1B0SVQzeU5BcEg=",
                            "ReturnUrl": "https://shop.test/callback",
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_verified_payment_reports_its_references() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "ipg.daracard.co/api/v0/Advice/Verify/",
                client::response().json(json!({
                    "resultCode": 0,
                    "resultMessage": "Ok",
                    "Amount": 100_000,
                    "IssuerRRN": "123",
                    "AcquirerRRN": "456"
                })),
            );
            let receipt = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap();

            assert_eq!(receipt.transaction_id, "purchase-token-1");
            assert_eq!(receipt.reference_id.as_deref(), Some("ref-1"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(100_000, Currency::Irr))
            );
            assert_eq!(
                receipt.get_detail("referenceNo"),
                Some(&json!("IssuerRRN: 123, AcquirerRRN: 456"))
            );
            http.assert_sent(|request| {
                request.url() == "https://ipg.daracard.co/api/v0/Advice/Verify/"
                    && request.json::<Value>().unwrap() == json!({ "Token": "purchase-token-1" })
            });

            let _http = client::fake().with(
                "ipg.daracard.co/api/v0/Advice/Verify/",
                client::response().json(json!({
                    "resultCode": 0,
                    "IssuerRRN": "123",
                    "AcquirerRRN": "456"
                })),
            );
            let without_reference = Driver::verify(
                &driver().await,
                &VerifyRequest::new(
                    "purchase-token-1",
                    Callback::from_pairs([("Token", "purchase-token-1")]),
                ),
            )
            .await
            .unwrap();
            assert_eq!(
                without_reference.reference_id.as_deref(),
                Some("123"),
                "the issuer's reference names the receipt when the callback has none"
            );
            assert_eq!(without_reference.amount, None);
        })
        .await;
    }

    #[tokio::test]
    async fn a_refusal_is_reported_with_its_status() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                "ipg.daracard.co/api/v0/Advice/Verify/",
                client::response()
                    .json(json!({ "resultCode": -1, "resultMessage": "Already verified" })),
            );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Refused, "{error}");
            assert_eq!(error.provider_code(), Some("-1"));
            assert_eq!(error.transaction_id(), Some("purchase-token-1"));
            assert_eq!(error.stage(), Stage::Verify);

            let _http = client::fake().with(
                PURCHASE,
                client::response().status(400).body("Invalid signature"),
            );
            let error = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Refused, "{error}");
            assert_eq!(error.stage(), Stage::Purchase);

            let _http = client::fake().with(
                PURCHASE,
                client::response()
                    .status(401)
                    .json(json!({ "status_code": 401, "content": "unknown terminal" })),
            );
            let error = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AuthFailed, "{error}");

            let _http = client::fake().with(
                PURCHASE,
                client::response()
                    .status(200)
                    .json(json!({ "status_code": 400, "content": "unknown terminal" })),
            );
            let error = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Refused, "{error}");
            assert_eq!(error.provider_code(), Some("400"));
            assert!(error.message().contains("unknown terminal"), "{error}");

            let _http = client::fake().with(
                PURCHASE,
                client::response()
                    .status(200)
                    .json(json!({ "resultCode": -1, "resultMessage": "Invalid signature" })),
            );
            let error = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Refused, "{error}");
            assert_eq!(error.provider_code(), Some("-1"));
            assert!(error.message().contains("Invalid signature"), "{error}");
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_of_another_token_is_refused_before_verifying() {
        with_env(vars(), || async {
            let http = client::fake();
            let error = Driver::verify(
                &driver().await,
                &VerifyRequest::new(
                    "purchase-token-1",
                    Callback::from_pairs([("Token", "another-token")]),
                ),
            )
            .await
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Validation, "{error}");
            assert_eq!(error.stage(), Stage::Callback);
            assert_eq!(error.transaction_id(), Some("purchase-token-1"));
            assert_eq!(
                http.sent().len(),
                0,
                "nothing is verified for another token"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_verify_answer_is_uncertain_and_a_lost_purchase_is_transient() {
        with_env(vars(), || async {
            for answer in outage() {
                let _http = client::fake().with("ipg.daracard.co/*", answer);
                let error = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();
                assert!(error.is_uncertain(), "{error}");
                assert_eq!(error.transaction_id(), Some("purchase-token-1"));
            }
            for answer in outage() {
                let _http = client::fake().with("ipg.daracard.co/*", answer);
                let error = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Transient, "{error}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn an_answer_without_a_token_is_retryable() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                PURCHASE,
                client::response().json(json!({ "status_code": 200, "ResultData": {} })),
            );
            let error = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Transient, "{error}");
        })
        .await;
    }

    #[tokio::test]
    async fn a_paid_amount_that_differs_from_the_invoice_is_refused() {
        with_env(vars(), || async {
            let _http = client::fake().with(
                "ipg.daracard.co/api/v0/Advice/Verify/*",
                client::response().json(json!({ "resultCode": 0, "Amount": 90_000 })),
            );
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

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("token", "t-1")]))
                    .unwrap(),
                "t-1"
            );
            let error = driver.extract_transaction_id(&Callback::new()).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_setting_is_named() {
        let names = [
            "MULTIPAY_DARACARD_MERCHANT_ID",
            "MULTIPAY_DARACARD_TERMINAL_ID",
            "MULTIPAY_DARACARD_CALLBACK_URL",
        ];
        for missing in names {
            let vars: Vec<(String, String)> = vars()
                .into_iter()
                .filter(|(name, _)| name != missing)
                .collect();
            with_env(vars, || async {
                let error = Daracard::new(
                    laravel::config().section::<DaracardConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{missing}");
                assert!(error.message().contains(missing), "{error}");
                assert_eq!(error.gateway(), Some("daracard"));
            })
            .await;
        }
        for key in ["not base64!", "c2hvcHk=", ""] {
            let vars: Vec<(String, String)> = vars()
                .into_iter()
                .filter(|(name, _)| name != "MULTIPAY_DARACARD_MERCHANT_ID")
                .chain([("MULTIPAY_DARACARD_MERCHANT_ID".to_owned(), key.to_owned())])
                .collect();
            with_env(vars, || async {
                let error = Daracard::new(
                    laravel::config().section::<DaracardConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Config, "{key}");
                assert!(error.message().contains("MULTIPAY_DARACARD_MERCHANT_ID"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn debug_never_shows_the_merchant_code() {
        with_env(vars(), || async {
            let debug = format!("{:?}", driver().await);
            assert!(!debug.contains(&merchant_id()));
            assert!(!debug.contains("12345678"));
        })
        .await;
    }

    #[test]
    fn the_local_date_is_irans_calendar_date() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_723), (2024, 1, 1));
        // Midnight UTC is half past three in Iran, zero-padded as `toDateTimeString()` writes it.
        assert_eq!(local_date_time_at(IRAN_OFFSET), "1970-01-01 03:30:00");
        // 2026-03-20 20:30 UTC, which is Nowruz 1405 in Iran.
        assert_eq!(
            local_date_time_at(1_774_038_600 + IRAN_OFFSET),
            "2026-03-21 00:00:00"
        );
        // The clock time stays in Iran when it's still the day before in UTC.
        assert_eq!(
            local_date_time_at(1_774_038_599 + IRAN_OFFSET),
            "2026-03-20 23:59:59"
        );
        assert_eq!(local_date_time().len(), 19);
    }
}
