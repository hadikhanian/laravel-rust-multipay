//! The `vandar` gateway driver, over the gateway's v3 REST API.
//!
//! What Shetabit Multipay's `Vandar` driver does, ported: a payment starts at `/api/v3/send`,
//! the buyer pays at `/v3/{token}`, and `/api/v3/verify` confirms it against the amount the
//! buyer was charged. Amounts travel in rials.

use std::fmt;
use std::time::Duration;

use serde_json::{Value, json};

use crate::config::{Settings, VandarConfig};
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

const SEND_URL: &str = "https://ipg.vandar.io/api/v3/send";
const VERIFY_URL: &str = "https://ipg.vandar.io/api/v3/verify";
const START_URL: &str = "https://ipg.vandar.io/v3/";

/// Vandar's status for a payment that was confirmed before (`verified-before`).
const VERIFIED_BEFORE: i64 = 53;

/// The gateway that answers at `ipg.vandar.io`.
pub struct Vandar {
    api_key: String,
    callback: Option<String>,
    description: Option<String>,
    timeout: Duration,
}

impl Vandar {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "vandar";

    /// Build the driver from the gateway's and the application's settings.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`] error when the API key is unset.
    pub fn new(config: VandarConfig, settings: &Settings) -> Result<Self> {
        let api_key = config
            .api_key
            .as_ref()
            .map(|secret| secret.expose().trim())
            .filter(|api_key| !api_key.is_empty())
            .ok_or_else(|| {
                Error::config("`vandar` needs `MULTIPAY_VANDAR_API_KEY`").with_gateway(Self::NAME)
            })?
            .to_owned();

        Ok(Self {
            api_key,
            callback: config.callback_url,
            description: config.description,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// Send a JSON request and read the gateway's answer.
    async fn ask(&self, url: &str, stage: Stage, stakes: Stakes, body: Value) -> Result<Value> {
        support::json_request(
            Self::NAME,
            stage,
            stakes,
            http::client()
                .post(url)
                .accept_json()
                .json(&body)
                .timeout(self.timeout),
        )
        .await
    }

    /// The receipt of a payment the gateway confirmed.
    fn receipt(answer: &Value, transaction_id: &str, request: &VerifyRequest) -> Result<Receipt> {
        let text = |name: &str| {
            support::text_of(answer, &[name])
                .filter(|value| !value.trim().is_empty())
                .map(|value| value.trim().to_owned())
        };
        let mut receipt = Receipt::new(transaction_id);

        // As in the PHP driver, the receipt's reference id is the gateway token, not `transId`.
        receipt.reference_id = Some(transaction_id.to_owned());
        receipt.card_pan_masked = text("cardNumber").map(|card| masked_pan(&card));
        receipt.amount = support::paid(
            Self::NAME,
            request,
            support::integer_of(answer, &["amount"]),
        )?;
        for name in ["amount", "realAmount", "wage", "cardNumber"] {
            if let Some(value) = support::field(answer, &[name]) {
                receipt.details.insert(name.to_owned(), value.clone());
            }
        }

        Ok(receipt)
    }
}

impl Driver for Vandar {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("token")
            .filter(|token| !token.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `token`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let amount = invoice.check()?.to_rial()?;
            let callback = support::callback(
                invoice,
                self.callback.as_deref(),
                Self::NAME,
                "MULTIPAY_VANDAR_CALLBACK_URL",
            )?;
            let detail = |names: &[&str]| {
                support::detail(invoice, names)
                    .and_then(support::text)
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty())
            };
            let mut body = json!({
                "api_key": self.api_key,
                "amount": amount.minor(),
                "callback_url": callback,
            });

            for (field, names) in [
                ("description", &["description"][..]),
                ("mobile_number", &["mobile", "phone", "cellphone"][..]),
                ("national_code", &["national_code", "nationalCode"][..]),
                ("valid_card_number", &["valid_card_number"][..]),
                ("factorNumber", &["factorNumber"][..]),
            ] {
                if let Some(value) = detail(names) {
                    body[field] = Value::from(value);
                }
            }
            if let (None, Some(description)) =
                (body.get("description"), self.description.as_deref())
            {
                body["description"] = Value::from(description);
            }

            let answer = self
                .ask(SEND_URL, Stage::Purchase, Stakes::MovesNothing, body)
                .await?;
            match status_of(&answer) {
                Some(1) => {}
                Some(code) => {
                    return Err(refusal(
                        Stage::Purchase,
                        code,
                        gateway_message(&answer),
                        None,
                    ));
                }
                None => return Err(unreadable(Stage::Purchase, None)),
            }
            let token = detail_of(&answer, "token").ok_or_else(transient)?;

            Ok(PurchaseResult {
                transaction_id: token.clone(),
                action: PaymentAction::Redirect(match detail_of(&answer, "payment_url") {
                    Some(url) => http::url_with_query(&url, &[]).map_err(|error| {
                        error.with_stage(Stage::Purchase).with_gateway(Self::NAME)
                    })?,
                    None => format!("{START_URL}{token}"),
                }),
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            // The gateway sends the buyer back with `payment_status=FAILED` when they gave up
            // without paying. A failed payment has nothing to confirm, so the gateway isn't
            // asked. A callback without the flag says nothing, so the gateway is asked as usual.
            if request
                .callback
                .get("payment_status")
                .is_some_and(|status| status.eq_ignore_ascii_case("FAILED"))
            {
                return Err(Error::new(
                    ErrorKind::UserCancelled,
                    Stage::Verify,
                    "پرداخت با شکست مواجه شد.",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(&request.transaction_id));
            }

            // Prefer the stored transaction id over the callback token, as the PHP driver does;
            // the callback token is only a fallback when the application kept none.
            let stored = request.transaction_id.trim();
            let token = if stored.is_empty() {
                request
                    .callback
                    .get("token")
                    .map(str::trim)
                    .filter(|token| !token.is_empty())
                    .unwrap_or(stored)
            } else {
                stored
            };
            let answer = self
                .ask(
                    VERIFY_URL,
                    Stage::Verify,
                    Stakes::MovesMoney,
                    json!({ "api_key": self.api_key, "token": token }),
                )
                .await?;

            match status_of(&answer) {
                Some(1) => Self::receipt(&answer, token, request),
                Some(code) => Err(refusal(
                    Stage::Verify,
                    code,
                    gateway_message(&answer),
                    Some(token),
                )),
                None => Err(unreadable(Stage::Verify, Some(token))),
            }
        })
    }
}

/// What the gateway's `status` says: `1` (`OK`, or `true`) or an error code.
fn status_of(answer: &Value) -> Option<i64> {
    if let Some(value) = support::field(answer, &["status"])
        && let Value::Bool(flag) = value
    {
        return Some(i64::from(*flag));
    }

    support::integer_of(answer, &["status"]).or_else(|| {
        support::text_of(answer, &["status"])
            .filter(|status| status.eq_ignore_ascii_case("OK"))
            .map(|_| 1)
    })
}

/// Why an answer that isn't a payment failed, by the gateway's own code and error text.
fn kind(code: i64, error: Option<&str>) -> ErrorKind {
    let error = error.map(str::to_ascii_lowercase).unwrap_or_default();

    if code == VERIFIED_BEFORE || error.contains("verified-before") || error.contains("قبلا") {
        ErrorKind::AlreadyVerified
    } else if error.contains("api-key") || error.contains("api key") {
        ErrorKind::AuthFailed
    } else {
        ErrorKind::Refused
    }
}

/// A refusal the gateway explained with a status code and, when it sent one, a message.
fn refusal(
    stage: Stage,
    code: i64,
    message: Option<String>,
    transaction_id: Option<&str>,
) -> Error {
    let error = Error::new(
        kind(code, message.as_deref()),
        stage,
        message
            .as_deref()
            .map(http::summarize)
            .unwrap_or_else(|| "خطای ناشناخته ای رخ داده است.".to_owned()),
    )
    .with_gateway(Vandar::NAME)
    .with_provider_code(code.to_string());

    match transaction_id {
        Some(transaction_id) => error.with_transaction_id(transaction_id),
        None => error,
    }
}

/// An answer without a `status`: nothing is known at a step that moves money, and nothing was
/// moved before one.
fn unreadable(stage: Stage, transaction_id: Option<&str>) -> Error {
    let error = Error::new(
        if stage.moves_money() {
            ErrorKind::Uncertain
        } else {
            ErrorKind::Transient
        },
        stage,
        "the gateway's answer names no `status`",
    )
    .with_gateway(Vandar::NAME);

    match transaction_id {
        Some(transaction_id) => error.with_transaction_id(transaction_id),
        None => error,
    }
}

/// A purchase the gateway answered without a `token`, so another attempt may go better.
fn transient() -> Error {
    Error::new(
        ErrorKind::Transient,
        Stage::Purchase,
        "the gateway's answer names no `token`",
    )
    .with_gateway(Vandar::NAME)
}

/// The gateway's message: the last of its `errors`, or its `error`.
fn gateway_message(answer: &Value) -> Option<String> {
    ["errors", "error"].into_iter().find_map(|name| {
        match support::field(answer, &[name])? {
            Value::Array(items) => items.iter().rev().find_map(support::text),
            value => support::text(value),
        }
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    })
}

/// One text field of an answer, when it isn't empty.
fn detail_of(answer: &Value, name: &str) -> Option<String> {
    support::text_of(answer, &[name])
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// A card number with all but its first six and last four digits hidden, when the gateway sent
/// it whole.
fn masked_pan(card: &str) -> String {
    let digits: String = card.chars().filter(char::is_ascii_digit).collect();

    if digits.len() == 16 {
        format!("{}******{}", &digits[..6], &digits[12..])
    } else {
        card.to_owned()
    }
}

impl fmt::Debug for Vandar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Vandar").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::testing::{self, with_env};
    use crate::money::{Currency, Money};
    use laravel::http::client;

    const ENV: &[(&str, &str)] = &[
        ("MULTIPAY_VANDAR_API_KEY", "key-123"),
        ("MULTIPAY_VANDAR_CALLBACK_URL", "https://shop.test/callback"),
    ];

    async fn driver() -> Vandar {
        Vandar::new(
            laravel::config().section::<VandarConfig>().clone(),
            &testing::settings(),
        )
        .unwrap()
    }

    fn rial(minor: i64) -> Invoice {
        Invoice::new().amount(Money::from_minor(minor, Currency::Irr))
    }

    fn callback(payment_status: Option<&str>) -> Callback {
        Callback::from_pairs([
            ("token", "tok-1"),
            ("payment_status", payment_status.unwrap_or("")),
        ])
    }

    fn sent_body(http: &client::HttpFake, url: &str) -> Value {
        http.sent()
            .iter()
            .rev()
            .find(|request| request.url() == url)
            .and_then(|request| request.json::<Value>().ok())
            .expect("the request was sent")
    }

    #[tokio::test]
    async fn a_purchase_asks_for_rials_and_sends_the_buyer_to_the_gateway_page() {
        with_env(ENV.to_vec(), || async {
            let http = client::fake().with(
                "ipg.vandar.io/*",
                client::response().json(json!({ "status": 1, "token": "tok-1" })),
            );
            let vandar = driver().await;
            let purchase = vandar
                .purchase(
                    &rial(12_500)
                        .detail("description", "Book")
                        .detail("mobile", "09121234567"),
                )
                .await
                .unwrap();

            assert_eq!(purchase.transaction_id, "tok-1");
            assert!(matches!(
                purchase.action,
                PaymentAction::Redirect(ref url) if url == "https://ipg.vandar.io/v3/tok-1"
            ));
            assert_eq!(
                sent_body(&http, "https://ipg.vandar.io/api/v3/send"),
                json!({
                    "api_key": "key-123",
                    "amount": 12_500,
                    "callback_url": "https://shop.test/callback",
                    "description": "Book",
                    "mobile_number": "09121234567",
                })
            );

            // A toman invoice is paid in rials too, and the invoice's own address wins.
            vandar
                .purchase(
                    &Invoice::new()
                        .amount(Money::from_minor(1_250, Currency::Irt))
                        .callback_url("https://shop.test/other"),
                )
                .await
                .unwrap();
            let body = sent_body(&http, "https://ipg.vandar.io/api/v3/send");

            assert_eq!(body["amount"], 12_500);
            assert_eq!(body["callback_url"], "https://shop.test/other");
            http.assert_sent_count(2);
        })
        .await;
    }

    #[tokio::test]
    async fn the_description_comes_from_the_settings_and_the_gateways_payment_page_is_used() {
        with_env(
            [("MULTIPAY_VANDAR_DESCRIPTION", "payment using Vandar")]
                .iter()
                .chain(ENV)
                .copied()
                .collect::<Vec<_>>(),
            || async {
                let _http = client::fake().with(
                    "ipg.vandar.io/*",
                    client::response().json(
                        json!({ "status": "OK", "token": "tok-1", "payment_url": "https://ipg.vandar.io/v3/tok-1" }),
                    ),
                );
                let purchase = driver().await.purchase(&rial(2_000)).await.unwrap();

                assert_eq!(
                    sent_body(&_http, "https://ipg.vandar.io/api/v3/send")["description"],
                    "payment using Vandar"
                );
                assert!(matches!(
                    purchase.action,
                    PaymentAction::Redirect(ref url) if url == "https://ipg.vandar.io/v3/tok-1"
                ));
            },
        )
        .await;

        with_env(ENV.to_vec(), || async {
            let _http = client::fake().with(
                "ipg.vandar.io/*",
                json!({ "status": 1, "token": "tok-1", "payment_url": "javascript:alert(1)" }),
            );
            let error = driver().await.purchase(&rial(2_000)).await.unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Purchase);
            assert_eq!(error.gateway(), Some("vandar"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_refused_purchase_carries_the_gateway_code_and_a_lost_one_is_transient() {
        with_env(ENV.to_vec(), || async {
            let _http = client::fake().with(
                "ipg.vandar.io/*",
                json!({ "status": 0, "errors": ["مبلغ ارسالی نامعتبر است."] }),
            );
            let error = driver().await.purchase(&rial(2_000)).await.unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Refused);
            assert_eq!(error.provider_code(), Some("0"));
            assert_eq!(error.message(), "مبلغ ارسالی نامعتبر است.");
            assert_eq!(error.stage(), Stage::Purchase);
        })
        .await;

        for lost in [
            Into::<client::FakeHandler>::into(client::sequence().push(500)),
            client::failed_connection(),
        ] {
            with_env(ENV.to_vec(), || async {
                let _http = client::fake().with("ipg.vandar.io/*", lost);

                let error = driver().await.purchase(&rial(2_000)).await.unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Transient);
                assert!(!error.is_uncertain());
            })
            .await;
        }

        with_env(ENV.to_vec(), || async {
            let _http = client::fake().with("ipg.vandar.io/*", json!({ "status": 1 }));

            assert_eq!(
                driver()
                    .await
                    .purchase(&rial(2_000))
                    .await
                    .unwrap_err()
                    .kind(),
                ErrorKind::Transient,
                "an answer without a token"
            );
            assert_eq!(
                driver()
                    .await
                    .purchase(&rial(2_000).amount(Money::from_major(5, Currency::Usd).unwrap()))
                    .await
                    .unwrap_err()
                    .kind(),
                ErrorKind::Validation,
                "an invoice that isn't in rials or tomans"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_verified_payment_becomes_a_receipt() {
        with_env(ENV.to_vec(), || async {
            let http = client::fake().with(
                "ipg.vandar.io/*",
                client::response().json(json!({
                    "status": 1,
                    "amount": 12_500,
                    "realAmount": 12_000,
                    "wage": 500,
                    "transId": 9876543,
                    "cardNumber": "502229******1234",
                })),
            );
            let vandar = driver().await;
            let receipt = vandar
                .verify(
                    &VerifyRequest::new("tok-1", callback(None))
                        .expect(Money::from_minor(1_250, Currency::Irt)),
                )
                .await
                .unwrap();

            assert_eq!(receipt.transaction_id, "tok-1");
            assert_eq!(receipt.reference_id.as_deref(), Some("tok-1"));
            assert_eq!(receipt.card_pan_masked.as_deref(), Some("502229******1234"));
            assert_eq!(receipt.amount, Some(rial(12_500).amount.unwrap()));
            assert_eq!(receipt.get_detail("realAmount"), Some(&json!(12_000)));
            assert_eq!(receipt.get_detail("wage"), Some(&json!(500)));
            assert_eq!(
                sent_body(&http, "https://ipg.vandar.io/api/v3/verify"),
                json!({ "api_key": "key-123", "token": "tok-1" })
            );
        })
        .await;

        with_env(ENV.to_vec(), || async {
            let _http = client::fake().with(
                "ipg.vandar.io/*",
                json!({ "status": 1, "amount": 2_000, "transId": 1, "cardNumber": "5022291044561234" }),
            );
            let receipt = driver()
                .await
                .verify(&VerifyRequest::new("tok-1", callback(None)))
                .await
                .unwrap();

            assert_eq!(receipt.card_pan_masked.as_deref(), Some("502229******1234"));
        })
        .await;
    }

    #[tokio::test]
    async fn every_verify_failure_is_sorted_by_code_and_message() {
        for (answer, kind, code, message) in [
            (
                json!({ "status": 53 }),
                ErrorKind::AlreadyVerified,
                "53",
                "خطای ناشناخته ای رخ داده است.",
            ),
            (
                json!({ "status": 0, "error": "verified-before" }),
                ErrorKind::AlreadyVerified,
                "0",
                "verified-before",
            ),
            (
                json!({ "status": 0, "error": "تراکنش مورد نظر یافت نشد." }),
                ErrorKind::Refused,
                "0",
                "تراکنش مورد نظر یافت نشد.",
            ),
            (
                json!({ "status": 0, "errors": ["first", "amount is wrong"] }),
                ErrorKind::Refused,
                "0",
                "amount is wrong",
            ),
            (
                json!({ "status": 0, "error": "invalid api key" }),
                ErrorKind::AuthFailed,
                "0",
                "invalid api key",
            ),
        ] {
            with_env(ENV.to_vec(), || async {
                let _http =
                    client::fake().with("ipg.vandar.io/*", client::response().json(answer.clone()));

                let error = driver()
                    .await
                    .verify(&VerifyRequest::new("tok-1", callback(None)))
                    .await
                    .unwrap_err();

                assert_eq!(error.kind(), kind, "{answer}");
                assert_eq!(error.provider_code(), Some(code), "{answer}");
                assert_eq!(error.message(), message, "{answer}");
                assert_eq!(error.gateway(), Some("vandar"));
                assert_eq!(error.transaction_id(), Some("tok-1"));
                assert_eq!(error.stage(), Stage::Verify);
            })
            .await;
        }
    }

    #[tokio::test]
    async fn a_buyer_who_gave_up_is_told_from_the_callback_and_a_missing_flag_asks_the_gateway() {
        with_env(ENV.to_vec(), || async {
            let http = client::fake().with(
                "ipg.vandar.io/*",
                client::response().json(json!({ "status": 1, "amount": 2_000, "transId": 1 })),
            );
            let vandar = driver().await;
            let cancelled = vandar
                .verify(&VerifyRequest::new("tok-1", callback(Some("FAILED"))))
                .await
                .unwrap_err();

            assert!(cancelled.is_user_cancelled());
            assert_eq!(cancelled.transaction_id(), Some("tok-1"));
            assert_eq!(cancelled.gateway(), Some("vandar"));
            http.assert_nothing_sent();

            let receipt = vandar
                .verify(&VerifyRequest::new("tok-1", callback(Some("OK"))))
                .await
                .unwrap();

            assert_eq!(receipt.reference_id.as_deref(), Some("tok-1"));
            http.assert_sent_count(1);
        })
        .await;
    }

    #[tokio::test]
    async fn a_missing_stored_token_falls_back_to_the_callback_and_a_boolean_status_is_success() {
        with_env(ENV.to_vec(), || async {
            let http = client::fake().with(
                "ipg.vandar.io/*",
                client::response().json(json!({
                    "status": true,
                    "amount": 2_000,
                    "realAmount": 2_000,
                    "wage": 0,
                    "cardNumber": "502229******1234",
                })),
            );
            let receipt = driver()
                .await
                .verify(
                    &VerifyRequest::new("", callback(None))
                        .expect(Money::from_minor(200, Currency::Irt)),
                )
                .await
                .unwrap();

            assert_eq!(receipt.transaction_id, "tok-1");
            assert_eq!(receipt.reference_id.as_deref(), Some("tok-1"));
            assert_eq!(
                sent_body(&http, "https://ipg.vandar.io/api/v3/verify")["token"],
                "tok-1"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_verify_answer_leaves_the_payment_uncertain_and_a_wrong_amount_is_refused() {
        for lost in [
            Into::<client::FakeHandler>::into(client::sequence().push(500)),
            client::failed_connection(),
        ] {
            with_env(ENV.to_vec(), || async {
                let _http = client::fake().with("ipg.vandar.io/*", lost);

                let error = driver()
                    .await
                    .verify(&VerifyRequest::new("tok-1", callback(None)))
                    .await
                    .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Uncertain);
                assert!(error.is_uncertain());
                assert_eq!(error.gateway(), Some("vandar"));
            })
            .await;
        }

        with_env(ENV.to_vec(), || async {
            let _http =
                client::fake().with("ipg.vandar.io/*", json!({ "status": 1, "amount": 10_000 }));
            let vandar = driver().await;
            let mismatch = vandar
                .verify(
                    &VerifyRequest::new("tok-1", callback(None))
                        .expect(rial(9_000).amount.unwrap()),
                )
                .await
                .unwrap_err();

            assert_eq!(mismatch.kind(), ErrorKind::AmountMismatch);
            assert_eq!(mismatch.transaction_id(), Some("tok-1"));
        })
        .await;

        with_env(ENV.to_vec(), || async {
            let _http = client::fake().with("ipg.vandar.io/*", json!({ "error": "odd" }));

            assert_eq!(
                driver()
                    .await
                    .verify(&VerifyRequest::new("tok-1", callback(None)))
                    .await
                    .unwrap_err()
                    .kind(),
                ErrorKind::Uncertain,
                "an answer without a status"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn the_callback_names_the_payment_by_its_token() {
        with_env(ENV.to_vec(), || async {
            let vandar = driver().await;

            assert_eq!(
                vandar
                    .extract_transaction_id(&Callback::from_pairs([("token", "tok-1")]))
                    .unwrap(),
                "tok-1"
            );
            let error = vandar
                .extract_transaction_id(&Callback::from_pairs([("token", "")]))
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);
            assert_eq!(error.gateway(), Some("vandar"));
            assert!(vandar.extract_transaction_id(&Callback::new()).is_err());
        })
        .await;
    }

    #[tokio::test]
    async fn an_unset_api_key_is_refused_before_any_request() {
        with_env(
            vec![("MULTIPAY_VANDAR_CALLBACK_URL", "https://shop.test/callback")],
            || async {
                let error = Vandar::new(
                    laravel::config().section::<VandarConfig>().clone(),
                    &testing::settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config);
                assert!(error.message().contains("MULTIPAY_VANDAR_API_KEY"));
                assert_eq!(error.gateway(), Some("vandar"));
            },
        )
        .await;

        with_env(ENV.to_vec(), || async {
            let printed = format!("{:?}", driver().await);

            assert!(!printed.contains("key-123"), "{printed}");
        })
        .await;
    }
}
