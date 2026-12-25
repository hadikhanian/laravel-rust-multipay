//! The `jibit` gateway driver: Jibit's payment gateway (PPG) v3.
//!
//! It ports what Shetabit Multipay's `Jibit` driver and its `JibitClient` do: an access token
//! exchanged for the API key and secret, a purchase in rials, a server-side verify of the
//! purchase, and a read of the purchase that names the payer's card. The access token and the
//! refresh token are kept in memory for as long as the PHP client caches them, and an access
//! token the gateway stops taking is refreshed before it is asked for again.
//!
//! A payment's id is the `purchaseId` the purchase answers with, which the buyer brings back.

use std::borrow::Cow;
use std::fmt;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use laravel::http::client;
use serde_json::{Value, json};

use crate::Settings;
use crate::config::JibitConfig;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::secret::Secret;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// The API host, as the PHP config's `apiPaymentUrl` names it.
const API: &str = "https://napi.jibit.ir/ppg/v3";

/// The user agent the PHP client sends with every request.
const USER_AGENT: &str = "Jibit.class Rest Api";

/// How long the PHP client caches an access token.
const ACCESS_TOKEN_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60 - 60);

/// How long the PHP client caches a refresh token.
const REFRESH_TOKEN_LIFETIME: Duration = Duration::from_secs(48 * 60 * 60 - 60);

/// The error code the gateway answers with when the access token is no longer taken.
const AUTH_REQUIRED: &str = "security.auth_required";

/// The error code the gateway answers with when the access token was rejected as invalid.
const TOKEN_INVALID: &str = "token.verification_failed";

/// The error code the gateway answers with when the purchase was verified before.
const ALREADY_VERIFIED_CODE: &str = "payment.already_verified";

/// The tokens the gateway issued, with the time each stops being cached.
#[derive(Default)]
struct Tokens {
    /// The access token sent as a bearer token, and when it expires.
    access: Option<(String, Instant)>,
    /// The refresh token, and when it expires.
    refresh: Option<(String, Instant)>,
    /// The last access token issued, sent with a refresh request as the PHP client does.
    last_access: Option<String>,
}

impl fmt::Debug for Tokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let now = Instant::now();
        f.debug_struct("Tokens")
            .field(
                "access",
                &self
                    .access
                    .as_ref()
                    .is_some_and(|(_, expires)| *expires > now),
            )
            .field(
                "refresh",
                &self
                    .refresh
                    .as_ref()
                    .is_some_and(|(_, expires)| *expires > now),
            )
            .finish()
    }
}

/// Jibit's payment gateway.
pub struct Jibit {
    config: JibitConfig,
    timeout: Duration,
    tokens: Mutex<Tokens>,
}

impl Jibit {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "jibit";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails when a credential or the callback address is missing, naming the variable that
    /// should hold it.
    pub fn new(config: JibitConfig, settings: &Settings) -> Result<Self> {
        required(&config.api_key, "MULTIPAY_JIBIT_API_KEY")?;
        required(&config.api_secret, "MULTIPAY_JIBIT_API_SECRET")?;
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_JIBIT_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
            tokens: Mutex::new(Tokens::default()),
        })
    }

    /// The kept tokens, with the lock released when the guard is dropped.
    fn held(&self) -> std::sync::MutexGuard<'_, Tokens> {
        self.tokens.lock().unwrap_or_else(|lock| lock.into_inner())
    }

    /// The kept access token, when it hasn't run out.
    fn cached_access(&self) -> Option<String> {
        let now = Instant::now();

        self.held()
            .access
            .as_ref()
            .filter(|(_, expires)| *expires > now)
            .map(|(token, _)| token.clone())
    }

    /// The kept refresh token and the last access token, when the refresh token hasn't run out.
    fn cached_refresh(&self) -> Option<(String, String)> {
        let now = Instant::now();
        let held = self.held();

        held.refresh
            .as_ref()
            .filter(|(_, expires)| *expires > now)
            .map(|(refresh, _)| {
                (
                    refresh.clone(),
                    held.last_access.clone().unwrap_or_default(),
                )
            })
    }

    /// Keep the tokens the gateway issued, for as long as the PHP client caches them.
    fn store(&self, access: &str, refresh: Option<&str>) {
        let now = Instant::now();
        let mut held = self.held();

        held.access = Some((access.to_owned(), now + ACCESS_TOKEN_LIFETIME));
        held.last_access = Some(access.to_owned());
        if let Some(refresh) = refresh.filter(|refresh| !refresh.is_empty()) {
            held.refresh = Some((refresh.to_owned(), now + REFRESH_TOKEN_LIFETIME));
        }
    }

    /// Drop the access token, keeping the refresh token to ask for a new pair with.
    fn forget_access(&self) {
        self.held().access = None;
    }

    /// Drop the refresh token, when the gateway no longer takes it.
    fn forget_refresh(&self) {
        self.held().refresh = None;
    }

    /// The gateway's access token, kept until it runs out, and refreshed when it does.
    async fn token(&self, stage: Stage) -> Result<String> {
        if let Some(token) = self.cached_access() {
            return Ok(token);
        }

        let (access, refresh) = match self.cached_refresh() {
            Some((refresh, access)) => match self.refresh(&refresh, &access, stage).await {
                Ok(pair) => pair,
                Err(_) => {
                    // The refresh token isn't taken anymore: sign in again.
                    self.forget_refresh();
                    self.sign_in(stage).await?
                }
            },
            None => self.sign_in(stage).await?,
        };
        self.store(&access, refresh.as_deref());

        Ok(access)
    }

    /// Sign in with the API key and secret, as the PHP client does.
    async fn sign_in(&self, stage: Stage) -> Result<(String, Option<String>)> {
        let request = http::client()
            .post(format!("{API}/tokens"))
            .header("User-Agent", USER_AGENT)
            .json(json!({
                "apiKey": self.config.api_key.as_ref().map_or("", Secret::expose),
                "secretKey": self.config.api_secret.as_ref().map_or("", Secret::expose),
            }))
            .timeout(self.timeout);
        let body = support::json_request(Self::NAME, stage, Stakes::MovesNothing, request)
            .await
            .map_err(|error| token_failure(error, stage))?;

        token_answer(&body, stage, "sign-in")
    }

    /// Ask for a new token pair with the refresh token, as the PHP client does.
    async fn refresh(
        &self,
        refresh: &str,
        access: &str,
        stage: Stage,
    ) -> Result<(String, Option<String>)> {
        let request = http::client()
            .post(format!("{API}/tokens/refresh"))
            .header("User-Agent", USER_AGENT)
            .json(json!({
                "accessToken": access,
                "refreshToken": refresh,
            }))
            .timeout(self.timeout);
        let body = support::json_request(Self::NAME, stage, Stakes::MovesNothing, request)
            .await
            .map_err(|error| token_failure(error, stage))?;

        token_answer(&body, stage, "refresh")
    }

    /// Send a request with the access token and read its answer, refusing an error the gateway
    /// reports on an otherwise successful answer. When the gateway stops taking the token, it's
    /// dropped and the request goes out once more under a refreshed one.
    async fn call<F>(&self, stage: Stage, stakes: Stakes, request: F) -> Result<Value>
    where
        F: Fn() -> client::PendingRequest,
    {
        for attempt in 0..2 {
            let token = self.token(stage).await?;
            let answer = support::json_request(
                Self::NAME,
                stage,
                stakes,
                request()
                    .header("Authorization", format!("Bearer {token}"))
                    .header("User-Agent", USER_AGENT)
                    .timeout(self.timeout),
            )
            .await;

            let answer = match answer {
                Ok(answer) => answer,
                Err(error) if error.http_status() == Some(401) && attempt == 0 => {
                    self.forget_access();
                    continue;
                }
                Err(error) => return Err(error),
            };
            if let Err(error) = refused(stage, &answer) {
                if error.kind() == ErrorKind::AuthFailed && attempt == 0 {
                    self.forget_access();
                    continue;
                }

                return Err(error);
            }

            return Ok(answer);
        }

        Err(Error::new(
            ErrorKind::AuthFailed,
            stage,
            "the gateway stopped taking the access token",
        )
        .with_gateway(Self::NAME))
    }

    /// What the buyer is paying for: the invoice's description, or the configured one.
    fn description<'a>(&'a self, invoice: &'a Invoice) -> Cow<'a, str> {
        support::detail(invoice, &["description"])
            .and_then(support::text)
            .filter(|text| !text.trim().is_empty())
            .or_else(|| self.config.description.as_deref().map(Cow::from))
            .unwrap_or_default()
    }
}

impl Driver for Jibit {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("purchaseId")
            .or_else(|| callback.get("purchaseIdStr"))
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `purchaseId`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let rial = invoice.check()?.to_rial()?;
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_JIBIT_CALLBACK_URL",
            )?;
            let body = json!({
                "amount": rial.minor(),
                "callbackUrl": callback,
                "clientReferenceNumber": invoice
                    .transaction_id
                    .clone()
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                "currency": "IRR",
                "userIdentifier": support::detail(invoice, &["mobile"]),
                "description": self.description(invoice),
            });
            let answer = self
                .call(Stage::Purchase, Stakes::MovesNothing, || {
                    http::client()
                        .post(format!("{API}/purchases"))
                        .header("Accept", "application/json")
                        .json(&body)
                })
                .await?;
            let purchase_id = support::text_of(&answer, &["purchaseId", "purchaseIdStr"])
                .filter(|id| !id.trim().is_empty())
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Transient,
                        Stage::Purchase,
                        "the gateway's answer names no purchase",
                    )
                    .with_gateway(Self::NAME)
                })?;

            Ok(PurchaseResult {
                transaction_id: purchase_id.into_owned(),
                action: payment_page(support::text_of(&answer, &["pspSwitchingUrl"]).as_deref())?,
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            if let Some(named) = request
                .callback
                .get("purchaseId")
                .map(str::trim)
                .filter(|id| !id.is_empty())
                && named != request.transaction_id
            {
                return Err(Error::validation(
                    Stage::Callback,
                    "the callback names another payment than the one being confirmed",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(&request.transaction_id));
            }

            let purchase_id = purchase_id(&request.transaction_id)?;
            let answer = self
                .call(Stage::Verify, Stakes::MovesMoney, || {
                    http::client()
                        .get(format!("{API}/purchases/{purchase_id}/verify"))
                        .header("Accept", "application/json")
                })
                .await
                .map_err(|error| error.with_transaction_id(&request.transaction_id))?;

            let status = support::text_of(&answer, &["status"])
                .map(|status| status.trim().to_ascii_uppercase())
                .ok_or_else(|| no_status(&request.transaction_id))?;
            match status.as_str() {
                "SUCCESSFUL" => {}
                "ALREADY_VERIFIED" => return Err(already_verified(&request.transaction_id)),
                "UNKNOWN" => {
                    return Err(Error::new(
                        ErrorKind::Uncertain,
                        Stage::Verify,
                        "the gateway says the payment's verification is unknown",
                    )
                    .with_gateway(Self::NAME)
                    .with_provider_code(status.as_str())
                    .with_transaction_id(&request.transaction_id));
                }
                "CANCELED" | "CANCELLED" => return Err(cancelled(&request.transaction_id)),
                _ => {
                    return Err(Error::new(
                        ErrorKind::Refused,
                        Stage::Verify,
                        format!("the gateway says the payment is `{status}`"),
                    )
                    .with_gateway(Self::NAME)
                    .with_provider_code(status.as_str())
                    .with_transaction_id(&request.transaction_id));
                }
            }

            // The payment was verified; its record only adds the payer's card and amount, so a
            // record that can't be read doesn't fail the payment.
            let order = self
                .call(Stage::Verify, Stakes::MovesNothing, || {
                    http::client()
                        .get(format!("{API}/purchases"))
                        .query([("purchaseId", purchase_id)])
                        .header("Accept", "application/json")
                })
                .await
                .ok();
            let purchase = order
                .as_ref()
                .and_then(|answer| select_purchase(answer, purchase_id));

            let mut receipt = Receipt::new(&request.transaction_id);
            receipt.reference_id = Some(request.transaction_id.clone());
            receipt.card_pan_masked = purchase.and_then(card_number);
            if let Some(card) = &receipt.card_pan_masked {
                receipt.details.insert("payerCard".to_owned(), json!(card));
            }
            receipt.amount = support::paid(Self::NAME, request, purchase.and_then(amount))?;

            Ok(receipt)
        })
    }
}

/// A purchase id as a path segment or a query value, refused when it could leave its place.
fn purchase_id(id: &str) -> Result<&str> {
    if !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        Ok(id)
    } else {
        Err(Error::validation(
            Stage::Callback,
            "a purchase id is made of letters, digits, `-` and `_`",
        )
        .with_gateway(Jibit::NAME))
    }
}

/// A payment page address the gateway returned, refused unless it's `http` or `https`.
fn payment_page(url: Option<&str>) -> Result<PaymentAction> {
    let url = url.filter(|url| !url.trim().is_empty()).ok_or_else(|| {
        Error::new(
            ErrorKind::Transient,
            Stage::Purchase,
            "the gateway's answer names no payment page",
        )
        .with_gateway(Jibit::NAME)
    })?;

    if url.starts_with("https://") || url.starts_with("http://") {
        Ok(PaymentAction::Redirect(url.to_owned()))
    } else {
        Err(Error::validation(
            Stage::Purchase,
            "a payment page address starts with `http://` or `https://`",
        )
        .with_gateway(Jibit::NAME))
    }
}

/// The gateway's refusal of a `2xx` answer, which reports its errors in the body.
fn refused(stage: Stage, answer: &Value) -> Result<()> {
    let Some(errors) = answer.get("errors").and_then(Value::as_array) else {
        return Ok(());
    };
    let codes: Vec<String> = errors
        .iter()
        .filter_map(|error| support::text_of(error, &["code"]))
        .map(|code| code.into_owned())
        .collect();
    if codes.is_empty() {
        return Ok(());
    }
    let auth = codes
        .iter()
        .any(|code| matches!(code.as_str(), AUTH_REQUIRED | TOKEN_INVALID));
    let already_verified = stage == Stage::Verify
        && codes
            .iter()
            .any(|code| code.as_str() == ALREADY_VERIFIED_CODE);

    Err(Error::new(
        if auth {
            ErrorKind::AuthFailed
        } else if already_verified {
            ErrorKind::AlreadyVerified
        } else {
            ErrorKind::Refused
        },
        stage,
        errors
            .iter()
            .filter_map(|error| support::text_of(error, &["message"]))
            .map(|message| http::summarize(&message))
            .find(|message| !message.is_empty())
            .unwrap_or_else(|| codes.join(", ")),
    )
    .with_gateway(Jibit::NAME)
    .with_provider_code(codes[0].clone()))
}

/// What a token endpoint answers: the new access token and refresh token, or an auth failure.
fn token_answer(answer: &Value, stage: Stage, call: &str) -> Result<(String, Option<String>)> {
    if let Some(errors) = answer.get("errors").and_then(Value::as_array) {
        let codes: Vec<String> = errors
            .iter()
            .filter_map(|error| support::text_of(error, &["code"]))
            .map(|code| code.into_owned())
            .collect();
        if !codes.is_empty() {
            let message = errors
                .iter()
                .filter_map(|error| support::text_of(error, &["message"]))
                .map(|message| http::summarize(&message))
                .find(|message| !message.is_empty())
                .unwrap_or_else(|| codes.join(", "));

            return Err(Error::new(ErrorKind::AuthFailed, stage, message)
                .with_gateway(Jibit::NAME)
                .with_provider_code(codes[0].clone()));
        }
    }
    let access = support::text_of(answer, &["accessToken"])
        .map(|token| token.trim().to_owned())
        .filter(|token| !token.is_empty())
        .ok_or_else(|| {
            Error::new(
                ErrorKind::AuthFailed,
                stage,
                format!("the gateway's {call} answer names no access token"),
            )
            .with_gateway(Jibit::NAME)
        })?;
    let refresh = support::text_of(answer, &["refreshToken"])
        .map(|token| token.trim().to_owned())
        .filter(|token| !token.is_empty());

    Ok((access, refresh))
}

/// Keep credential failures at signing in an [`ErrorKind::AuthFailed`], whatever status they came
/// with, while a retryable outage stays retryable.
fn token_failure(error: Error, stage: Stage) -> Error {
    if matches!(error.kind(), ErrorKind::Transient | ErrorKind::RateLimited) {
        return error;
    }
    let mut failed = Error::new(ErrorKind::AuthFailed, stage, error.message().to_owned())
        .with_gateway(Jibit::NAME);
    if let Some(code) = error.provider_code() {
        failed = failed.with_provider_code(code);
    }
    if let Some(status) = error.http_status() {
        failed = failed.with_http_status(status);
    }

    failed
}

/// The purchase the list lookup names, or its first row when the gateway names none.
fn select_purchase<'a>(answer: &'a Value, purchase_id: &str) -> Option<&'a Value> {
    if let Some(elements) = answer.get("elements") {
        if let Some(records) = elements.as_array() {
            return records
                .iter()
                .find(|record| names_purchase(record, purchase_id))
                .or_else(|| records.first());
        }
        if elements.is_object() {
            // An older answer holds the purchase's fields directly under `elements`.
            return Some(answer);
        }
    }
    if let Some(records) = answer.as_array() {
        return records
            .iter()
            .find(|record| names_purchase(record, purchase_id))
            .or_else(|| records.first());
    }

    answer.is_object().then_some(answer)
}

/// Whether a purchase row names this purchase.
fn names_purchase(record: &Value, purchase_id: &str) -> bool {
    ["purchaseId", "purchaseIdStr"]
        .iter()
        .any(|name| support::text_of(record, &[name]).is_some_and(|id| id.trim() == purchase_id))
}

/// The masked card that paid a purchase, out of the row the lookup returned.
fn card_number(record: &Value) -> Option<String> {
    let nested = record.get("elements").filter(|value| value.is_object());

    support::text_of(record, &["pspMaskedCardNumber"])
        .or_else(|| {
            nested.and_then(|elements| {
                support::text_of(elements, &["pspMaskedCardNumber", "payerCardNumber"])
            })
        })
        .or_else(|| support::text_of(record, &["payerCardNumber"]))
        .map(|card| card.trim().to_owned())
        .filter(|card| !card.is_empty())
}

/// The amount paid for a purchase, in rials.
fn amount(record: &Value) -> Option<i64> {
    let nested = record.get("elements").filter(|value| value.is_object());

    support::integer_of(record, &["amount"])
        .or_else(|| nested.and_then(|elements| support::integer_of(elements, &["amount"])))
}

/// The gateway's answer carries no status, so nothing is known about the payment.
fn no_status(transaction_id: &str) -> Error {
    Error::new(
        ErrorKind::Uncertain,
        Stage::Verify,
        "the gateway's answer names no status for the payment",
    )
    .with_gateway(Jibit::NAME)
    .with_transaction_id(transaction_id)
}

/// The gateway says the payment was verified before.
fn already_verified(transaction_id: &str) -> Error {
    Error::new(
        ErrorKind::AlreadyVerified,
        Stage::Verify,
        "the gateway says the payment was already verified",
    )
    .with_gateway(Jibit::NAME)
    .with_provider_code("ALREADY_VERIFIED")
    .with_transaction_id(transaction_id)
}

/// What the buyer sees when they give up.
fn cancelled(transaction_id: &str) -> Error {
    Error::new(
        ErrorKind::UserCancelled,
        Stage::Verify,
        "the buyer left the gateway without paying",
    )
    .with_gateway(Jibit::NAME)
    .with_transaction_id(transaction_id)
}

/// A credential that has to be set, or an error naming the variable that should hold it.
fn required(secret: &Option<Secret>, variable: &str) -> Result<()> {
    secret
        .as_ref()
        .filter(|secret| !secret.is_empty())
        .map(|_| ())
        .ok_or_else(|| {
            Error::config(format!(
                "`{variable}` is unset, so the gateway can't sign in"
            ))
            .with_gateway(Jibit::NAME)
        })
}

impl fmt::Debug for Jibit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Jibit")
            .field("callback_url", &self.config.callback_url)
            .field("description", &self.config.description)
            .field("timeout", &self.timeout)
            .field("tokens", &self.tokens)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use laravel::http::client;

    use super::*;
    use crate::drivers::testing::{settings, with_env};
    use crate::money::{Currency, Money};

    const TOKEN: &str = "https://napi.jibit.ir/ppg/v3/tokens";
    const REFRESH: &str = "https://napi.jibit.ir/ppg/v3/tokens/refresh";
    const PURCHASES: &str = "https://napi.jibit.ir/ppg/v3/purchases";
    const VERIFY: &str = "https://napi.jibit.ir/ppg/v3/purchases/pur-1/verify";

    fn vars() -> Vec<(String, String)> {
        [
            ("MULTIPAY_JIBIT_API_KEY", "key-1"),
            ("MULTIPAY_JIBIT_API_SECRET", "secret-1"),
            ("MULTIPAY_JIBIT_CALLBACK_URL", "https://shop.test/callback"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
    }

    fn token_answer() -> client::FakeResponse {
        client::response().json(json!({ "accessToken": "tok", "refreshToken": "refresh" }))
    }

    fn purchase_answer() -> Value {
        json!({
            "purchaseId": "pur-1",
            "clientReferenceNumber": "order-1",
            "pspSwitchingUrl": "https://pay.jibit.ir/psp/abc",
        })
    }

    fn verified(status: &str) -> Value {
        json!({ "status": status, "purchaseId": "pur-1" })
    }

    async fn driver() -> Jibit {
        Jibit::new(
            laravel::config().section::<JibitConfig>().clone(),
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
            "pur-1",
            Callback::from_pairs([("clientReferenceNumber", "order-1")]),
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

    fn sent(http: &client::HttpFake, prefix: &str) -> usize {
        http.sent()
            .iter()
            .filter(|request| request.url().starts_with(prefix))
            .count()
    }

    fn called(http: &client::HttpFake, url: &str) -> usize {
        http.sent()
            .iter()
            .filter(|request| request.url() == url)
            .count()
    }

    #[tokio::test]
    async fn a_purchase_signs_in_then_asks_for_a_payment() {
        with_env(vars(), || async {
            let http = client::fake()
                .with(TOKEN, token_answer())
                .with(PURCHASES, purchase_answer());
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "pur-1");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect("https://pay.jibit.ir/psp/abc".to_owned())
            );
            http.assert_sent(|request| {
                request.url() == TOKEN
                    && request.header("user-agent") == Some("Jibit.class Rest Api")
                    && request.json::<Value>().unwrap()
                        == json!({ "apiKey": "key-1", "secretKey": "secret-1" })
            });
            http.assert_sent(|request| {
                request.url() == "https://napi.jibit.ir/ppg/v3/purchases"
                    && request.header("user-agent") == Some("Jibit.class Rest Api")
                    && request.header("authorization") == Some("Bearer tok")
                    && request.json::<Value>().unwrap()
                        == json!({
                            "amount": 100_000,
                            "callbackUrl": "https://shop.test/callback",
                            "clientReferenceNumber": "order-1",
                            "currency": "IRR",
                            "userIdentifier": "09120000000",
                            "description": "",
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_purchase_answer_without_a_page_or_with_errors_is_refused() {
        with_env(vars(), || async {
            for (answer, kind) in [
                (json!({ "purchaseId": "pur-1" }), ErrorKind::Transient),
                (
                    json!({ "purchaseId": "pur-1", "pspSwitchingUrl": "javascript:alert(1)" }),
                    ErrorKind::Validation,
                ),
                (
                    json!({ "errors": [{ "code": "purchase.amount.invalid", "message": "amount" }] }),
                    ErrorKind::Refused,
                ),
            ] {
                let _http = client::fake()
                    .with(TOKEN, token_answer())
                    .with(PURCHASES, answer.clone());
                let error = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();

                assert_eq!(error.kind(), kind, "{answer}");
                assert_eq!(error.stage(), Stage::Purchase);
                assert_eq!(error.gateway(), Some("jibit"));
                assert_eq!(
                    error.provider_code(),
                    (kind == ErrorKind::Refused).then_some("purchase.amount.invalid")
                );
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_verified_payment_reports_its_card() {
        with_env(vars(), || async {
            let http = client::fake()
                .with(TOKEN, token_answer())
                .with(VERIFY, verified("SUCCESSFUL"))
                .with(
                    "https://napi.jibit.ir/ppg/v3/purchases?*",
                    client::response().json(json!({
                        "elements": [
                            { "purchaseId": "pur-0", "pspMaskedCardNumber": "6037-00**-****-0000", "amount": 1 },
                            { "purchaseId": "pur-1", "pspMaskedCardNumber": "5022-29**-****-1569", "amount": 100_000 },
                        ],
                        "hasNext": false,
                    })),
                );
            let receipt = Driver::verify(&driver().await, &verify_request()).await.unwrap();

            assert_eq!(receipt.transaction_id, "pur-1");
            assert_eq!(receipt.reference_id.as_deref(), Some("pur-1"));
            assert_eq!(
                receipt.card_pan_masked.as_deref(),
                Some("5022-29**-****-1569")
            );
            assert_eq!(
                receipt.get_detail("payerCard"),
                Some(&json!("5022-29**-****-1569"))
            );
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(100_000, Currency::Irr))
            );
            http.assert_sent(|request| {
                request.method() == "GET"
                    && request.url() == VERIFY
                    && request.header("authorization") == Some("Bearer tok")
                    && request.header("user-agent") == Some("Jibit.class Rest Api")
                    && request.body().is_empty()
            });
            http.assert_sent(|request| {
                request.url() == "https://napi.jibit.ir/ppg/v3/purchases?purchaseId=pur-1"
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_cancelled_payment_and_a_refused_one_are_told_apart() {
        with_env(vars(), || async {
            let driver = driver().await;
            for (status, kind, code) in [
                ("CANCELED", ErrorKind::UserCancelled, None),
                ("FAILED", ErrorKind::Refused, Some("FAILED")),
                (
                    "ALREADY_VERIFIED",
                    ErrorKind::AlreadyVerified,
                    Some("ALREADY_VERIFIED"),
                ),
                ("UNKNOWN", ErrorKind::Uncertain, Some("UNKNOWN")),
            ] {
                let _http = client::fake()
                    .with(TOKEN, token_answer())
                    .with(VERIFY, verified(status));
                let error = Driver::verify(&driver, &verify_request())
                    .await
                    .unwrap_err();

                assert_eq!(error.kind(), kind, "{status}");
                assert_eq!(error.provider_code(), code);
                assert_eq!(error.transaction_id(), Some("pur-1"));
                assert_eq!(error.stage(), Stage::Verify);
            }

            let _http = client::fake().with(TOKEN, token_answer()).with(
                VERIFY,
                client::response().json(json!({
                    "errors": [
                        { "code": "payment.already_verified", "message": "already verified" }
                    ]
                })),
            );
            let already = Driver::verify(&driver, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(already.kind(), ErrorKind::AlreadyVerified);
            assert_eq!(already.provider_code(), Some("payment.already_verified"));
            assert_eq!(already.transaction_id(), Some("pur-1"));

            let mismatch = Driver::verify(
                &driver,
                &VerifyRequest::new("pur-1", Callback::from_pairs([("purchaseId", "pur-2")])),
            )
            .await
            .unwrap_err();
            assert_eq!(mismatch.kind(), ErrorKind::Validation);
            assert_eq!(mismatch.stage(), Stage::Callback);

            let _http = client::fake()
                .with(TOKEN, token_answer())
                .with(VERIFY, client::response().json(json!({})));
            assert_eq!(
                Driver::verify(&driver, &verify_request())
                    .await
                    .unwrap_err()
                    .kind(),
                ErrorKind::Uncertain
            );
            let unsafe_id =
                Driver::verify(&driver, &VerifyRequest::new("../tokens", Callback::new()))
                    .await
                    .unwrap_err();
            assert_eq!(unsafe_id.kind(), ErrorKind::Validation);
            assert_eq!(unsafe_id.stage(), Stage::Callback);
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_verify_answer_is_uncertain_and_a_lost_purchase_is_transient() {
        with_env(vars(), || async {
            for answer in outage() {
                let _http = client::fake()
                    .with(TOKEN, token_answer())
                    .with(VERIFY, answer);
                let error = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();
                assert!(error.is_uncertain(), "{error}");
                assert_eq!(error.transaction_id(), Some("pur-1"));
            }
            for answer in outage() {
                let _http = client::fake()
                    .with(TOKEN, token_answer())
                    .with(PURCHASES, answer);
                let error = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Transient, "{error}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_paid_amount_that_differs_from_the_invoice_is_refused() {
        with_env(vars(), || async {
            let _http = client::fake()
                .with(TOKEN, token_answer())
                .with(VERIFY, verified("SUCCESSFUL"))
                .with(
                    "https://napi.jibit.ir/ppg/v3/purchases?*",
                    client::response().json(json!({ "amount": 90_000 })),
                );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_names_the_payment_by_its_purchase_id() {
        with_env(vars(), || async {
            let driver = driver().await;

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("purchaseId", "pur-1")]))
                    .unwrap(),
                "pur-1"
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
            "MULTIPAY_JIBIT_API_KEY",
            "MULTIPAY_JIBIT_API_SECRET",
            "MULTIPAY_JIBIT_CALLBACK_URL",
        ];
        for missing in names {
            let vars: Vec<(String, String)> = vars()
                .into_iter()
                .filter(|(name, _)| name != missing)
                .collect();
            with_env(vars, || async {
                let error = Jibit::new(
                    laravel::config().section::<JibitConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{missing}");
                assert!(error.message().contains(missing), "{error}");
                assert_eq!(error.gateway(), Some("jibit"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn a_token_is_asked_for_once_and_refreshed_while_its_refresh_token_lasts() {
        with_env(vars(), || async {
            let secret_token = || {
                client::response().json(json!({
                    "accessToken": "hidden-token",
                    "refreshToken": "hidden-refresh",
                }))
            };
            let http = client::fake()
                .with(TOKEN, secret_token())
                .with(
                    REFRESH,
                    client::sequence()
                        .push(json!({
                            "accessToken": "tok-2",
                            "refreshToken": "refresh-2",
                        }))
                        .push(json!({
                            "accessToken": "tok-3",
                            "refreshToken": "refresh-3",
                        })),
                )
                .with(
                    PURCHASES,
                    client::sequence()
                        .push(401)
                        .push(purchase_answer())
                        .push(purchase_answer()),
                )
                .with(
                    VERIFY,
                    client::sequence()
                        .push(json!({ "errors": [{ "code": "security.auth_required", "message": "expired" }] }))
                        .push(verified("SUCCESSFUL")),
                );
            let driver = driver().await;

            Driver::purchase(&driver, &invoice()).await.unwrap();
            assert_eq!(called(&http, TOKEN), 1);
            assert_eq!(sent(&http, REFRESH), 1, "a rejected token is refreshed at once");
            http.assert_sent(|request| {
                request.url() == REFRESH
                    && request.header("user-agent") == Some("Jibit.class Rest Api")
                    && request.json::<Value>().unwrap()
                        == json!({
                            "accessToken": "hidden-token",
                            "refreshToken": "hidden-refresh",
                        })
            });

            Driver::purchase(&driver, &invoice()).await.unwrap();
            assert_eq!(called(&http, TOKEN), 1, "the kept token is reused");
            assert_eq!(sent(&http, REFRESH), 1);

            Driver::verify(&driver, &verify_request()).await.unwrap();
            assert_eq!(sent(&http, REFRESH), 2, "a token refused in the body is refreshed");
            assert_eq!(sent(&http, VERIFY), 2);
            let shown = format!("{driver:?}");
            assert!(!shown.contains("secret-1"));
            assert!(!shown.contains("hidden-token"), "{shown}");
            assert!(!shown.contains("hidden-refresh"), "{shown}");
        })
        .await;
    }

    #[tokio::test]
    async fn a_refresh_token_that_is_refused_signs_in_again() {
        with_env(vars(), || async {
            let http = client::fake()
                .with(
                    TOKEN,
                    client::sequence()
                        .push(json!({
                            "accessToken": "tok-1",
                            "refreshToken": "refresh-1",
                        }))
                        .push(json!({
                            "accessToken": "tok-2",
                            "refreshToken": "refresh-2",
                        })),
                )
                .with(REFRESH, client::response().status(400))
                .with(
                    PURCHASES,
                    client::sequence().push(401).push(purchase_answer()),
                );

            Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(called(&http, TOKEN), 2);
            assert_eq!(sent(&http, REFRESH), 1);
            http.assert_sent(|request| {
                request.url() == PURCHASES
                    && request.header("authorization") == Some("Bearer tok-2")
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_failed_sign_in_is_not_a_payment_failure() {
        with_env(vars(), || async {
            for (answer, kind) in [
                (
                    client::FakeHandler::from(client::response().json(json!({}))),
                    ErrorKind::AuthFailed,
                ),
                (
                    client::FakeHandler::from(client::response().status(401)),
                    ErrorKind::AuthFailed,
                ),
                (
                    client::FakeHandler::from(client::response().status(500)),
                    ErrorKind::Transient,
                ),
                (client::failed_connection(), ErrorKind::Transient),
            ] {
                let _http = client::fake().with("napi.jibit.ir/*", answer);
                let error = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();
                assert_eq!(error.kind(), kind, "{error}");
                assert!(!error.is_uncertain());
            }
        })
        .await;
    }
}
