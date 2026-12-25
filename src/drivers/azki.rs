//! The `azki` gateway driver: AzkiVam's payment API.
//!
//! It ports Shetabit Multipay's `Azki` driver: a `purchase` call opens a ticket and answers with
//! the page the buyer pays at, and `verify` reads the ticket's status, which has to be `Done`,
//! before it confirms the payment. Every request carries the merchant's id and a signature: the
//! request's path, a timestamp, the method and the key, sealed with AES-256-CBC under the key
//! itself and sent as hex. Amounts travel in rials, as the gateway's default currency says.

use std::fmt;
use std::time::Duration;

use serde_json::{Value, json};

use crate::Settings;
use crate::config::AzkiConfig;
use crate::crypto;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::money::Money;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// The gateway's API, as the PHP config's `apiPaymentUrl` default names it.
const API: &str = "https://api.azkivam.com";

/// The paths the driver signs and calls, as the PHP driver's `subUrls` name them.
const PURCHASE: &str = "/payment/purchase";
const STATUS: &str = "/payment/status";
const VERIFY: &str = "/payment/verify";

/// The length, in hex digits, of the AES-256 key the signature is sealed with.
const KEY_HEX_LEN: usize = 64;

/// The status of a ticket that was paid for: `STATUS_DONE`.
const DONE: i64 = 8;

/// The status of a ticket that was verified before.
const VERIFIED: i64 = 2;

/// The status of a ticket the buyer gave up on.
const CANCELED: i64 = 5;

/// AzkiVam's payment gateway.
pub struct Azki {
    config: AzkiConfig,
    timeout: Duration,
}

impl Azki {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "azki";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`] error when the merchant's
    /// id, the key or the callback address is unset, when the key isn't 64 hex digits (the 32
    /// bytes AES-256 takes), or when an address isn't an absolute `http://` or `https://` one.
    pub fn new(config: AzkiConfig, settings: &Settings) -> Result<Self> {
        if config
            .merchant_id
            .as_deref()
            .is_none_or(|id| id.trim().is_empty())
        {
            return Err(Error::config(
                "`MULTIPAY_AZKI_MERCHANT_ID` is unset, so the gateway has no merchant to open \
                 a ticket with",
            )
            .with_gateway(Self::NAME));
        }
        let key = config.key.as_ref().map_or("", |key| key.expose());
        if key.trim().is_empty() {
            return Err(Error::config(
                "`MULTIPAY_AZKI_KEY` is unset, so the gateway has no key to seal a signature \
                 with",
            )
            .with_gateway(Self::NAME));
        }
        if key.len() != KEY_HEX_LEN || !key.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(Error::config(format!(
                "`MULTIPAY_AZKI_KEY` has to be {KEY_HEX_LEN} hex digits, the 32 bytes AES-256 \
                 seals a signature with"
            ))
            .with_gateway(Self::NAME));
        }
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_AZKI_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;
        if let Some(url) = config
            .fallback_url
            .as_deref()
            .filter(|url| !url.trim().is_empty())
        {
            crate::config::checked_address(Some(url), "MULTIPAY_AZKI_FALLBACK_URL")
                .map_err(|error| error.with_gateway(Self::NAME))?;
        }

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The merchant's id every request names.
    fn merchant(&self) -> &str {
        self.config.merchant_id.as_deref().unwrap_or_default()
    }

    /// The key, both as the hex text the signature quotes and as the bytes it is sealed with.
    fn key(&self) -> (&str, Vec<u8>) {
        let text = self.config.key.as_ref().map_or("", |key| key.expose());
        let bytes = hex::decode(text).unwrap_or_default();
        (text, bytes)
    }

    /// The address the buyer returns to when the callback one fails: the configured one, or else
    /// the callback's.
    ///
    /// The PHP driver's condition for its configured fallback URL never holds for a real one, so
    /// it always falls back to the callback; this reads the configured address as intended.
    fn fallback<'a>(&'a self, callback: &'a str) -> &'a str {
        self.config
            .fallback_url
            .as_deref()
            .filter(|url| !url.trim().is_empty())
            .unwrap_or(callback)
    }

    /// Send a signed JSON request and read the gateway's `result`, refusing a business error the
    /// gateway reports on an otherwise successful answer.
    async fn call(
        &self,
        stage: Stage,
        stakes: Stakes,
        path: &str,
        body: Value,
        transaction: Option<&str>,
    ) -> Result<Value> {
        let sealed = {
            let (text, bytes) = self.key();
            signature(text, &bytes, path, timestamp())
                .map_err(|error| belong(error, transaction))?
        };
        let request = http::client()
            .post(format!("{}{path}", API))
            .header("MerchantId", self.merchant())
            .header("Signature", sealed)
            .json(&body)
            .timeout(self.timeout);
        let answer = support::json_request(Self::NAME, stage, stakes, request)
            .await
            .map_err(|error| belong(error, transaction))?;

        let Some(code) = support::integer_of(&answer, &["rsCode"]) else {
            return Err(belong(
                Error::new(
                    match stakes {
                        Stakes::MovesMoney => ErrorKind::Uncertain,
                        Stakes::MovesNothing => ErrorKind::Transient,
                    },
                    stage,
                    "the gateway's answer carries no status",
                )
                .with_gateway(Self::NAME),
                transaction,
            ));
        };
        if code != 0 {
            return Err(belong(refusal(stage, stakes, code), transaction));
        }

        Ok(answer["result"].clone())
    }
}

impl Driver for Azki {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("ticket_id")
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `ticket_id`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_AZKI_CALLBACK_URL",
            )?;
            // The phone or mobile detail, rewritten to international form as the crate's phone
            // details are; the PHP driver forwards the detail unchanged.
            let mobile = support::mobile(invoice).ok_or_else(|| {
                Error::validation(
                    Stage::Purchase,
                    "`azki` needs the buyer's mobile number as an invoice detail",
                )
                .with_gateway(Self::NAME)
            })?;
            let description = support::detail(invoice, &["description"])
                .and_then(support::text)
                .filter(|text| !text.trim().is_empty())
                .map(|text| text.trim().to_owned())
                .or_else(|| {
                    self.config
                        .description
                        .clone()
                        .filter(|text| !text.trim().is_empty())
                });
            let result = self
                .call(
                    Stage::Purchase,
                    Stakes::MovesNothing,
                    PURCHASE,
                    json!({
                        "amount": rials(invoice.check())?.minor(),
                        "redirect_uri": callback,
                        "fallback_uri": self.fallback(callback),
                        "provider_id": invoice
                            .transaction_id
                            .clone()
                            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                        "mobile_number": mobile,
                        "merchant_id": self.merchant(),
                        "description": description,
                        "items": items(invoice)?,
                    }),
                    None,
                )
                .await?;
            let ticket_id = support::text_of(&result, &["ticket_id"])
                .map(|id| id.trim().to_owned())
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Transient,
                        Stage::Purchase,
                        "the gateway's answer names no ticket",
                    )
                    .with_gateway(Self::NAME)
                })?;
            let page = support::text_of(&result, &["payment_uri"])
                .map(|page| page.trim().to_owned())
                .filter(|page| !page.is_empty())
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Transient,
                        Stage::Purchase,
                        "the gateway's answer names no payment page",
                    )
                    .with_gateway(Self::NAME)
                })?;

            Ok(PurchaseResult {
                transaction_id: ticket_id.clone(),
                action: PaymentAction::Redirect(
                    http::url_with_query(&page, &[("ticketId", &ticket_id)])
                        .map_err(|error| error.with_gateway(Self::NAME))?,
                ),
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let stored = request.transaction_id.trim();
            let callback_ticket = request
                .callback
                .get("ticket_id")
                .map(str::trim)
                .unwrap_or_default();
            let ticket_id = if stored.is_empty() {
                callback_ticket
            } else {
                stored
            };
            if ticket_id.is_empty() {
                return Err(Error::validation(
                    Stage::Callback,
                    "the callback names no `ticket_id`",
                )
                .with_gateway(Self::NAME));
            }
            if !callback_ticket.is_empty() && callback_ticket != ticket_id {
                return Err(Error::validation(
                    Stage::Callback,
                    "the callback names another payment than the one being confirmed",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(ticket_id));
            }
            let ticket = json!({ "ticket_id": ticket_id });
            let status = self
                .call(
                    Stage::Verify,
                    Stakes::MovesNothing,
                    STATUS,
                    ticket.clone(),
                    Some(ticket_id),
                )
                .await?;
            let Some(code) = support::integer_of(&status, &["status"]) else {
                return Err(Error::new(
                    ErrorKind::Transient,
                    Stage::Verify,
                    "the gateway's answer names no ticket status",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(ticket_id));
            };
            let failure = |kind| {
                Error::new(
                    kind,
                    Stage::Verify,
                    format!("the ticket is in the state {code}: {}", state_name(code)),
                )
                .with_gateway(Self::NAME)
                .with_provider_code(code.to_string())
                .with_transaction_id(ticket_id)
            };
            match code {
                DONE => {}
                VERIFIED => return Err(failure(ErrorKind::AlreadyVerified)),
                CANCELED => {
                    return Err(Error::new(
                        ErrorKind::UserCancelled,
                        Stage::Verify,
                        "the buyer left the gateway without paying",
                    )
                    .with_gateway(Self::NAME)
                    .with_provider_code(code.to_string())
                    .with_transaction_id(ticket_id));
                }
                _ => return Err(failure(ErrorKind::Refused)),
            }

            // A status answer that names the paid amount is held to the invoice before the
            // payment is confirmed.
            let paid = support::paid(
                Self::NAME,
                request,
                support::integer_of(&status, &["amount"]),
            )?;

            // The gateway's answer isn't read: a ticket it confirmed is paid, whatever it says.
            self.call(
                Stage::Verify,
                Stakes::MovesMoney,
                VERIFY,
                ticket,
                Some(ticket_id),
            )
            .await?;

            let mut receipt = Receipt::new(ticket_id);
            receipt.reference_id = Some(ticket_id.to_owned());
            receipt.amount = paid;

            Ok(receipt)
        })
    }
}

/// The invoice's lines as the gateway reads them: each line's amount in rials.
fn items(invoice: &Invoice) -> Result<Value> {
    let mut items = Vec::with_capacity(invoice.items.len());
    for item in &invoice.items {
        let unit_price = item
            .unit_price
            .to_rial()
            .map_err(|error| error.with_gateway(Azki::NAME))?;
        let mut line = json!({
            "name": item.name,
            "count": item.quantity,
            "amount": unit_price.minor(),
        });
        if let Some(description) = item.description.as_deref().filter(|text| !text.is_empty()) {
            line["description"] = json!(description);
        }
        items.push(line);
    }
    if items.is_empty() {
        return Err(Error::validation(
            Stage::Purchase,
            "`azki` opens a ticket for an invoice's items, and this invoice has none",
        )
        .with_gateway(Azki::NAME));
    }

    Ok(Value::Array(items))
}

/// The invoice's total in rials, the unit the gateway counts in.
fn rials(total: Result<Money>) -> Result<Money> {
    total
        .and_then(|total| total.to_rial())
        .map_err(|error| error.with_gateway(Azki::NAME))
}

/// The signature of a request, as the PHP driver seals it: the path, the time, the method and
/// the key as hex text, sealed with AES-256-CBC under the key's bytes with a zero IV, as hex.
///
/// # Errors
///
/// Fails when the key isn't the 32 bytes AES-256 takes, which [`Azki::new`] refuses before.
fn signature(key_text: &str, key: &[u8], path: &str, time: i64) -> Result<String> {
    let plain = format!("{path}#{time}#POST#{key_text}");
    let sealed = crypto::aes_cbc_encrypt(key, &[0; 16], plain.as_bytes())?;

    Ok(hex::encode(sealed))
}

/// The time the gateway checks a signature against, in seconds.
fn timestamp() -> i64 {
    laravel::now().timestamp().as_second()
}

/// The name the PHP driver gives a ticket's status.
fn state_name(status: i64) -> &'static str {
    match status {
        1 => "Created",
        2 => "Verified",
        3 => "Reversed",
        4 => "Failed",
        5 => "Canceled",
        6 => "Settled",
        7 => "Expired",
        8 => "Done",
        9 => "Settle Queue",
        _ => "unknown",
    }
}

/// What the gateway's refusal code means: a refused signature or access is a sign-in failure, a
/// server error is worth another attempt, and everything else is refused.
fn refusal(stage: Stage, stakes: Stakes, code: i64) -> Error {
    let kind = match code {
        15 | 18 => ErrorKind::AuthFailed,
        1 => match stakes {
            Stakes::MovesMoney => ErrorKind::Uncertain,
            Stakes::MovesNothing => ErrorKind::Transient,
        },
        _ => ErrorKind::Refused,
    };

    Error::new(
        kind,
        stage,
        format!("the gateway refused the request with code {code}"),
    )
    .with_gateway(Azki::NAME)
    .with_provider_code(code.to_string())
}

/// Name the transaction an error belongs to, when there is one.
fn belong(mut error: Error, transaction: Option<&str>) -> Error {
    if let Some(transaction) = transaction {
        error = error.with_transaction_id(transaction);
    }
    error
}

impl fmt::Debug for Azki {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Azki")
            .field("merchant_id", &self.config.merchant_id)
            .field(
                "key",
                &self.config.key.as_ref().map_or("missing", |_| "set"),
            )
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

/// A key the tests share: 32 bytes as hex digits.
#[cfg(test)]
const KEY: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";

#[cfg(test)]
mod tests {
    use laravel::http::client::{self, Request};

    use super::*;
    use crate::drivers::testing::{settings, with_env};
    use crate::money::Currency;
    use crate::types::LineItem;

    fn vars() -> Vec<(String, String)> {
        [
            ("MULTIPAY_AZKI_MERCHANT_ID", "merchant-1"),
            ("MULTIPAY_AZKI_KEY", KEY),
            ("MULTIPAY_AZKI_CALLBACK_URL", "https://shop.test/callback"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
    }

    fn purchase_answer() -> Value {
        json!({
            "rsCode": 0,
            "result": {
                "ticket_id": "ticket-1",
                "payment_uri": "https://azkivam.ir/payment",
            },
        })
    }

    fn status_answer(status: i64) -> Value {
        json!({
            "rsCode": 0,
            "result": { "status": status, "amount": 100_000 },
        })
    }

    async fn driver() -> Azki {
        Azki::new(
            laravel::config().section::<AzkiConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(10_000, Currency::Irt))
            .transaction_id("order-1")
            .item(
                LineItem::new("book-1", "Book", Money::from_minor(10_000, Currency::Irt))
                    .with_quantity(1)
                    .unwrap(),
            )
            .detail("mobile", "09120000000")
    }

    fn verify_request() -> VerifyRequest {
        VerifyRequest::new(
            "ticket-1",
            Callback::from_pairs([("ticket_id", "ticket-1"), ("status", "8")]),
        )
        .with_invoice(invoice())
    }

    /// The plaintext a signature on a sent request seals.
    fn sealed(request: &Request) -> String {
        let sealed = hex::decode(request.header("signature").unwrap()).unwrap();
        let opened =
            crypto::aes_cbc_decrypt(&hex::decode(KEY).unwrap(), &[0; 16], &sealed).unwrap();

        String::from_utf8(opened).unwrap()
    }

    #[tokio::test]
    async fn a_signature_matches_what_php_openssl_seals() {
        let bytes = hex::decode(KEY).unwrap();
        let sealed = signature(KEY, &bytes, "/payment/purchase", 1_700_000_000).unwrap();

        assert_eq!(
            sealed,
            "c299081e7624b31e7c4dcb528e4e1881ad5135ece43fa3484f6290fe25ae5e5b60fe05e0f7ac475c3aa8a81bfcf8d30edc18707ffbff91c33bc19d8fb2b9d92cdd96485bdf4190e301209fd00476b4ebd18b639ac0d7dba975b99ffac51fbc21498c151deb662bdc476c118ad180e294"
        );
        let opened =
            crypto::aes_cbc_decrypt(&bytes, &[0; 16], &hex::decode(sealed).unwrap()).unwrap();
        assert_eq!(
            String::from_utf8(opened).unwrap(),
            format!("/payment/purchase#1700000000#POST#{KEY}")
        );
    }

    #[tokio::test]
    async fn a_purchase_opens_a_ticket_with_a_signed_request() {
        with_env(vars(), || async {
            let before = timestamp();
            let http = client::fake().with("api.azkivam.com/*", purchase_answer());
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "ticket-1");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect("https://azkivam.ir/payment?ticketId=ticket-1".to_owned())
            );
            http.assert_sent(|request: &Request| {
                request.url() == "https://api.azkivam.com/payment/purchase"
                    && request.header("merchantid") == Some("merchant-1")
                    && request.header("content-type") == Some("application/json")
                    && request.json::<Value>().unwrap()
                        == json!({
                            "amount": 100_000,
                            "redirect_uri": "https://shop.test/callback",
                            "fallback_uri": "https://shop.test/callback",
                            "provider_id": "order-1",
                            "mobile_number": "+989120000000",
                            "merchant_id": "merchant-1",
                            "description": null,
                            "items": [{ "name": "Book", "count": 1, "amount": 100_000 }],
                        })
            });
            let sealed = sealed(&http.sent()[0]);
            let time: i64 = sealed
                .split('#')
                .nth(1)
                .and_then(|time| time.parse().ok())
                .unwrap();
            assert!(
                (before..=timestamp() + 1).contains(&time),
                "the signature is sealed for now: {sealed}"
            );
            assert!(
                sealed.starts_with("/payment/purchase#") && sealed.ends_with(&format!("#{KEY}"))
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_purchase_without_items_or_a_mobile_number_is_refused_before_anything_is_sent() {
        with_env(vars(), || async {
            let http = client::fake().with("api.azkivam.com/*", purchase_answer());
            let driver = driver().await;
            let bare = Invoice::new().amount(Money::from_minor(10_000, Currency::Irt));

            for error in [
                Driver::purchase(&driver, &bare.clone()).await.unwrap_err(),
                Driver::purchase(&driver, &bare.detail("mobile", "09120000000"))
                    .await
                    .unwrap_err(),
            ] {
                assert_eq!(error.kind(), ErrorKind::Validation);
                assert_eq!(error.stage(), Stage::Purchase);
                assert_eq!(error.gateway(), Some("azki"));
            }
            http.assert_nothing_sent();
        })
        .await;
    }

    #[tokio::test]
    async fn a_purchase_the_gateway_refuses_is_refused_with_its_code() {
        with_env(vars(), || async {
            for (answer, kind, code) in [
                (json!({ "rsCode": 18 }), ErrorKind::AuthFailed, Some("18")),
                (json!({ "rsCode": 1 }), ErrorKind::Transient, Some("1")),
                (json!({ "rsCode": 44 }), ErrorKind::Refused, Some("44")),
                (
                    json!({ "rsCode": 0, "result": {} }),
                    ErrorKind::Transient,
                    None,
                ),
                (json!({}), ErrorKind::Transient, None),
            ] {
                let _http = client::fake().with("api.azkivam.com/*", answer.clone());
                let error = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();

                assert_eq!(error.kind(), kind, "{answer}");
                assert_eq!(error.provider_code(), code, "{answer}");
                assert_eq!(error.stage(), Stage::Purchase);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_fallback_address_takes_the_place_of_the_callback_one() {
        let vars: Vec<(String, String)> = vars()
            .into_iter()
            .chain([(
                "MULTIPAY_AZKI_FALLBACK_URL".to_owned(),
                "https://shop.test/other".to_owned(),
            )])
            .collect();
        with_env(vars, || async {
            let http = client::fake().with("api.azkivam.com/*", purchase_answer());
            Driver::purchase(&driver().await, &invoice()).await.unwrap();
            let body = http.sent()[0].json::<Value>().unwrap();
            assert_eq!(body["fallback_uri"], "https://shop.test/other");
            assert_eq!(body["redirect_uri"], "https://shop.test/callback");
        })
        .await;
    }

    #[tokio::test]
    async fn a_paid_ticket_is_verified_after_its_status_says_done() {
        with_env(vars(), || async {
            let http = client::fake().with("api.azkivam.com/*", status_answer(DONE));
            let receipt = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap();

            assert_eq!(receipt.transaction_id, "ticket-1");
            assert_eq!(receipt.reference_id.as_deref(), Some("ticket-1"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(100_000, Currency::Irr))
            );
            let sent = http.sent();
            assert_eq!(sent.len(), 2);
            assert_eq!(sent[0].url(), "https://api.azkivam.com/payment/status");
            assert_eq!(sent[1].url(), "https://api.azkivam.com/payment/verify");
            for request in sent {
                assert!(request.header("merchantid") == Some("merchant-1"));
                assert!(
                    request
                        .header("signature")
                        .is_some_and(|sealed| sealed.len() % 32 == 0),
                    "a hex signature"
                );
                assert!(request.json::<Value>().unwrap() == json!({ "ticket_id": "ticket-1" }));
            }
            assert!(sealed(&http.sent()[1]).starts_with("/payment/verify#"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_ticket_that_isn_t_done_is_refused_by_its_status() {
        with_env(vars(), || async {
            for (status, kind, code) in [
                (VERIFIED, ErrorKind::AlreadyVerified, Some("2")),
                (CANCELED, ErrorKind::UserCancelled, Some("5")),
                (4, ErrorKind::Refused, Some("4")),
            ] {
                let http = client::fake().with("api.azkivam.com/*", status_answer(status));
                let error = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();

                assert_eq!(error.kind(), kind, "{status}");
                assert_eq!(error.provider_code(), code, "{status}");
                assert_eq!(error.transaction_id(), Some("ticket-1"));
                assert_eq!(http.sent().len(), 1, "only the status was read");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_status_the_gateway_refuses_is_refused_with_its_code() {
        with_env(vars(), || async {
            for (answer, kind, code) in [
                (json!({ "rsCode": 28 }), ErrorKind::Refused, Some("28")),
                (json!({ "rsCode": 18 }), ErrorKind::AuthFailed, Some("18")),
                (json!({ "rsCode": 15 }), ErrorKind::AuthFailed, Some("15")),
                (json!({ "rsCode": 1 }), ErrorKind::Transient, Some("1")),
                (
                    json!({ "rsCode": 0, "result": {} }),
                    ErrorKind::Transient,
                    None,
                ),
                (json!({ "rsCode": 0 }), ErrorKind::Transient, None),
            ] {
                let http = client::fake().with("api.azkivam.com/*", answer.clone());
                let error = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();

                assert_eq!(error.kind(), kind, "{answer}");
                assert_eq!(error.provider_code(), code, "{answer}");
                assert_eq!(error.stage(), Stage::Verify);
                assert_eq!(error.transaction_id(), Some("ticket-1"), "{answer}");
                assert_eq!(http.sent().len(), 1);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_verify_that_fails_on_the_signature_or_server_is_classified_and_named() {
        with_env(vars(), || async {
            for (answer, kind, code) in [
                (json!({ "rsCode": 18 }), ErrorKind::AuthFailed, "18"),
                (json!({ "rsCode": 1 }), ErrorKind::Uncertain, "1"),
                (json!({ "rsCode": 28 }), ErrorKind::Refused, "28"),
            ] {
                let http = client::fake()
                    .with("api.azkivam.com/payment/status*", status_answer(DONE))
                    .with("api.azkivam.com/payment/verify*", answer);
                let error = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();

                assert_eq!(error.kind(), kind, "{code}");
                assert_eq!(error.provider_code(), Some(code));
                assert_eq!(error.stage(), Stage::Verify);
                assert_eq!(error.transaction_id(), Some("ticket-1"));
                assert_eq!(http.sent().len(), 2);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_paid_amount_that_differs_from_the_invoice_is_refused() {
        with_env(vars(), || async {
            let mut paid = status_answer(DONE);
            paid["result"]["amount"] = json!(90_000);
            let http = client::fake().with("api.azkivam.com/*", paid);
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
            assert_eq!(error.transaction_id(), Some("ticket-1"));
            assert_eq!(http.sent().len(), 1, "nothing is verified after a mismatch");
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_that_names_another_ticket_is_refused() {
        with_env(vars(), || async {
            let http = client::fake().with("api.azkivam.com/*", status_answer(DONE));
            let error = Driver::verify(
                &driver().await,
                &VerifyRequest::new(
                    "ticket-1",
                    Callback::from_pairs([("ticket_id", "ticket-2")]),
                )
                .with_invoice(invoice()),
            )
            .await
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);
            assert_eq!(error.transaction_id(), Some("ticket-1"));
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
                // The verify, which moves the money, is lost.
                let _http = client::fake()
                    .with("api.azkivam.com/payment/status*", status_answer(DONE))
                    .with("api.azkivam.com/payment/verify*", answer.clone());
                let error = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();
                assert!(error.is_uncertain(), "{error}");
                assert_eq!(error.transaction_id(), Some("ticket-1"));

                // A status read that is lost leaves nothing moved.
                let _http = client::fake().with("api.azkivam.com/*", answer.clone());
                let error = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Transient, "{error}");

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
    async fn a_callback_names_the_ticket_by_its_id() {
        with_env(vars(), || async {
            let driver = driver().await;

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("ticket_id", "ticket-1")]))
                    .unwrap(),
                "ticket-1"
            );
            let error = driver
                .extract_transaction_id(&Callback::from_pairs([("status", "8")]))
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_setting_is_named() {
        for missing in [
            "MULTIPAY_AZKI_MERCHANT_ID",
            "MULTIPAY_AZKI_KEY",
            "MULTIPAY_AZKI_CALLBACK_URL",
        ] {
            let vars: Vec<(String, String)> = vars()
                .into_iter()
                .filter(|(name, _)| name != missing)
                .collect();
            with_env(vars, || async {
                let error = Azki::new(
                    laravel::config().section::<AzkiConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{missing}");
                assert!(error.message().contains(missing), "{error}");
                assert_eq!(error.gateway(), Some("azki"));
            })
            .await;
        }

        let short: Vec<(String, String)> = vars()
            .into_iter()
            .map(|(name, value)| {
                (
                    name.clone(),
                    if name == "MULTIPAY_AZKI_KEY" {
                        "abcd".to_owned()
                    } else {
                        value
                    },
                )
            })
            .collect();
        with_env(short, || async {
            let error = Azki::new(
                laravel::config().section::<AzkiConfig>().clone(),
                &settings(),
            )
            .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Config);
            assert!(error.message().contains("MULTIPAY_AZKI_KEY"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_debug_print_never_shows_the_key() {
        with_env(vars(), || async {
            let driver = driver().await;

            assert!(!format!("{driver:?}").contains(KEY));
            assert!(format!("{driver:?}").contains("Azki"));
        })
        .await;
    }
}
