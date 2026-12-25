//! The `toman` gateway driver: Toman's escrow API.
//!
//! It ports Shetabit Multipay's `Toman` driver: a deal is opened for the invoice's items, the buyer
//! is sent to the deal's payment page, and the gateway's callback is answered with a verify the
//! deal's trace number is keyed by. Every request is signed with the shop's slug and
//! authorization code as basic credentials. Amounts travel in tomans.

use std::fmt;
use std::time::Duration;

use serde_json::{Value, json};

use crate::Settings;
use crate::config::TomanConfig;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// The escrow API's address, as the PHP config's `base_url` default names it.
const API: &str = "https://escrow-api.toman.ir/api/v1";

/// The state a deal's callback reports once the buyer has paid.
const FUNDED: &str = "funded";

/// Toman's escrow payment gateway.
pub struct Toman {
    config: TomanConfig,
    timeout: Duration,
}

impl Toman {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "toman";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`] error when the shop's slug or
    /// the authorization code is unset, or when the slug holds characters that don't belong in
    /// an address.
    pub fn new(config: TomanConfig, settings: &Settings) -> Result<Self> {
        let slug = config
            .shop_slug
            .as_deref()
            .map(str::trim)
            .unwrap_or_default();
        if slug.is_empty() {
            return Err(Error::config(
                "`MULTIPAY_TOMAN_SHOP_SLUG` is unset, so the gateway has no shop to open a \
                 deal with",
            )
            .with_gateway(Self::NAME));
        }
        if !plain(slug) {
            return Err(Error::config(
                "`MULTIPAY_TOMAN_SHOP_SLUG` is made of letters, digits, `-` and `_`",
            )
            .with_gateway(Self::NAME));
        }
        if config
            .auth_code
            .as_ref()
            .is_none_or(|code| code.expose().trim().is_empty())
        {
            return Err(Error::config(
                "`MULTIPAY_TOMAN_AUTH_CODE` is unset, so the gateway has no code to sign \
                 requests with",
            )
            .with_gateway(Self::NAME));
        }

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The shop's slug, which every address names.
    fn slug(&self) -> &str {
        self.config.shop_slug.as_deref().unwrap_or_default().trim()
    }

    /// The authorization code every request is signed with.
    fn code(&self) -> &str {
        self.config
            .auth_code
            .as_ref()
            .map_or("", |code| code.expose())
    }

    /// The address the shop's deals live at, and the one this deal does.
    fn deals(&self) -> String {
        format!("{API}/users/me/shops/{}/deals", self.slug())
    }
}

impl Driver for Toman {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("trace_number")
            .map(str::trim)
            .filter(|number| !number.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `trace_number`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let body = deal(invoice)?;
            let request = http::client()
                .post(self.deals())
                .header("Content-Type", "application/json")
                .basic_auth(self.slug(), self.code())
                .json(&body)
                .timeout(self.timeout);
            let answer =
                support::json_request(Self::NAME, Stage::Purchase, Stakes::MovesNothing, request)
                    .await?;
            let trace_number = support::text_of(&answer, &["trace_number"])
                .map(|number| number.trim().to_owned())
                .filter(|number| plain(number))
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Refused,
                        Stage::Purchase,
                        support::text_of(&answer, &["message", "error"])
                            .map(|message| http::summarize(message.as_ref()))
                            .unwrap_or_else(|| "the gateway opened no deal".to_owned()),
                    )
                    .with_gateway(Self::NAME)
                })?;

            Ok(PurchaseResult {
                action: PaymentAction::Redirect(format!("{API}/deals/{trace_number}/redirect")),
                transaction_id: trace_number,
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let stored = request.transaction_id.trim();
            let callback_trace = request
                .callback
                .get("trace_number")
                .map(str::trim)
                .unwrap_or_default();
            let trace = if stored.is_empty() {
                callback_trace
            } else {
                stored
            };
            if trace.is_empty() {
                return Err(Error::validation(
                    Stage::Callback,
                    "the callback names no `trace_number`",
                )
                .with_gateway(Self::NAME));
            }
            if !callback_trace.is_empty() && callback_trace != trace {
                return Err(Error::validation(
                    Stage::Callback,
                    "the callback names another payment than the one being confirmed",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(trace));
            }
            let Some(state) = request.callback.get("state").map(str::trim) else {
                return Err(
                    Error::validation(Stage::Callback, "the callback names no `state`")
                        .with_gateway(Self::NAME)
                        .with_transaction_id(trace),
                );
            };
            if state.eq_ignore_ascii_case("canceled") || state.eq_ignore_ascii_case("cancelled") {
                return Err(cancelled(trace));
            }
            if !state.eq_ignore_ascii_case(FUNDED) {
                return Err(Error::new(
                    ErrorKind::Refused,
                    Stage::Verify,
                    "the buyer didn't fund the deal",
                )
                .with_gateway(Self::NAME)
                .with_provider_code(state)
                .with_transaction_id(trace));
            }
            if !plain(trace) {
                return Err(Error::validation(
                    Stage::Verify,
                    "the gateway's trace number is made of letters, digits, `-` and `_`",
                )
                .with_gateway(Self::NAME));
            }

            // The gateway's answer isn't read: a deal it confirmed is paid, whatever it says.
            support::send(
                Self::NAME,
                Stage::Verify,
                Stakes::MovesMoney,
                http::client()
                    .patch(format!("{}/{trace}/verify", self.deals()))
                    .header("Content-Type", "application/json")
                    .basic_auth(self.slug(), self.code())
                    .timeout(self.timeout),
            )
            .await
            .map_err(|error| error.with_transaction_id(trace))?;

            let mut receipt = Receipt::new(trace);
            receipt.reference_id = Some(trace.to_owned());

            Ok(receipt)
        })
    }
}

/// The deal an invoice opens: its lines, in tomans, and what it says about the buyer.
fn deal(invoice: &Invoice) -> Result<Value> {
    let mut items = Vec::with_capacity(invoice.items.len());
    for item in &invoice.items {
        let unit_price = item
            .unit_price
            .to_toman()
            .map_err(|error| error.with_gateway(Toman::NAME))?;
        let mut line = json!({
            "name": item.name,
            "unit_price": unit_price.minor(),
            "quantity": item.quantity,
        });
        if let Some(description) = item.description.as_deref().filter(|text| !text.is_empty()) {
            line["description"] = json!(description);
        }
        items.push(line);
    }
    if items.is_empty() {
        return Err(Error::validation(
            Stage::Purchase,
            "`toman` opens a deal for an invoice's items, and this invoice has none",
        )
        .with_gateway(Toman::NAME));
    }

    let mut deal = json!({ "items": items });
    let mut payer = json!({});
    for name in ["mobile", "name", "email"] {
        if let Some(text) = support::detail(invoice, &[name]).and_then(support::text) {
            payer[name] = json!(text.trim());
        }
    }
    if payer.as_object().is_some_and(|payer| !payer.is_empty()) {
        deal["payer"] = payer;
    }

    Ok(deal)
}

/// Whether a value is made only of characters that can't move an address elsewhere.
fn plain(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// What the buyer sees when they give up.
fn cancelled(transaction_id: &str) -> Error {
    Error::new(
        ErrorKind::UserCancelled,
        Stage::Verify,
        "the buyer left the gateway without paying",
    )
    .with_gateway(Toman::NAME)
    .with_transaction_id(transaction_id)
}

impl fmt::Debug for Toman {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Toman")
            .field("shop_slug", &self.config.shop_slug)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;

    use laravel::http::client::{self, Request};

    use super::*;
    use crate::drivers::testing::{settings, with_env};
    use crate::money::{Currency, Money};
    use crate::types::LineItem;

    const DEALS: &str = "https://escrow-api.toman.ir/api/v1/users/me/shops/my-shop/deals";

    fn vars() -> Vec<(String, String)> {
        [
            ("MULTIPAY_TOMAN_SHOP_SLUG", "my-shop"),
            ("MULTIPAY_TOMAN_AUTH_CODE", "code-secret"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
    }

    fn basic() -> String {
        format!(
            "Basic {}",
            base64::prelude::BASE64_STANDARD.encode("my-shop:code-secret")
        )
    }

    async fn driver() -> Toman {
        Toman::new(
            laravel::config().section::<TomanConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(10_000, Currency::Irt))
            .transaction_id("order-1")
            .item(
                LineItem::new("book-1", "Book", Money::from_minor(4_000, Currency::Irt))
                    .with_quantity(2)
                    .unwrap(),
            )
            .detail("mobile", "09120000000")
            .detail("email", "buyer@test")
    }

    fn verify_request(state: Option<&str>) -> VerifyRequest {
        let callback = match state {
            Some(state) => Callback::from_pairs([("trace_number", "trace-1"), ("state", state)]),
            None => Callback::from_pairs([("trace_number", "trace-1")]),
        };
        VerifyRequest::new("trace-1", callback)
    }

    #[tokio::test]
    async fn a_purchase_opens_a_deal_in_tomans_and_sends_the_buyer_to_its_page() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "escrow-api.toman.ir/*",
                json!({ "trace_number": "trace-1" }),
            );
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "trace-1");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect(
                    "https://escrow-api.toman.ir/api/v1/deals/trace-1/redirect".to_owned()
                )
            );
            http.assert_sent(|request: &Request| {
                request.url() == DEALS
                    && request.header("authorization") == Some(basic().as_str())
                    && request.header("content-type") == Some("application/json")
                    && request.json::<Value>().unwrap()
                        == json!({
                            "items": [{
                                "name": "Book",
                                "unit_price": 4_000,
                                "quantity": 2,
                            }],
                            "payer": {
                                "mobile": "09120000000",
                                "email": "buyer@test",
                            },
                        })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_purchase_without_items_or_without_a_deal_is_refused() {
        with_env(vars(), || async {
            let no_items = Driver::purchase(
                &driver().await,
                &Invoice::new().amount(Money::from_minor(10_000, Currency::Irt)),
            )
            .await
            .unwrap_err();
            assert_eq!(no_items.kind(), ErrorKind::Validation);
            assert_eq!(no_items.stage(), Stage::Purchase);

            let http = client::fake().with("escrow-api.toman.ir/*", json!({ "error": "nope" }));
            let refused = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(refused.kind(), ErrorKind::Refused);
            assert_eq!(refused.message(), "nope");
            assert_eq!(refused.stage(), Stage::Purchase);
            http.assert_sent_count(1);
        })
        .await;
    }

    #[tokio::test]
    async fn a_funded_deal_is_verified_by_its_trace_number() {
        with_env(vars(), || async {
            let http =
                client::fake().with("escrow-api.toman.ir/*", json!({ "status": "verified" }));
            let receipt = Driver::verify(&driver().await, &verify_request(Some("funded")))
                .await
                .unwrap();

            assert_eq!(receipt.transaction_id, "trace-1");
            assert_eq!(receipt.reference_id.as_deref(), Some("trace-1"));
            assert_eq!(
                receipt.amount, None,
                "the gateway's verify answer isn't read"
            );
            let sent = http.sent();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].url(), format!("{DEALS}/trace-1/verify"));
            assert_eq!(sent[0].method().as_str(), "PATCH");
            assert_eq!(sent[0].header("authorization"), Some(basic().as_str()));
            assert_eq!(sent[0].header("content-type"), Some("application/json"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_deal_that_isn_t_funded_is_a_cancellation_or_a_refusal() {
        with_env(vars(), || async {
            for (state, kind, code) in [
                (Some("canceled"), ErrorKind::UserCancelled, None),
                (Some("failed"), ErrorKind::Refused, Some("failed")),
                (None, ErrorKind::Validation, None),
            ] {
                let http = client::fake().with("escrow-api.toman.ir/*", json!({}));
                let error = Driver::verify(&driver().await, &verify_request(state))
                    .await
                    .unwrap_err();

                assert_eq!(error.kind(), kind, "{state:?}");
                assert_eq!(error.provider_code(), code, "{state:?}");
                assert_eq!(error.transaction_id(), Some("trace-1"));
                http.assert_nothing_sent();
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_trace_number_that_could_leave_the_path_is_refused() {
        with_env(vars(), || async {
            let http = client::fake().with("escrow-api.toman.ir/*", json!({}));
            let error = Driver::verify(
                &driver().await,
                &VerifyRequest::new(
                    "../shops/other/deals/1",
                    Callback::from_pairs([("state", "funded")]),
                ),
            )
            .await
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Validation);
            http.assert_nothing_sent();
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_that_names_another_trace_is_refused() {
        with_env(vars(), || async {
            let http = client::fake().with("escrow-api.toman.ir/*", json!({}));
            let error = Driver::verify(
                &driver().await,
                &VerifyRequest::new(
                    "trace-1",
                    Callback::from_pairs([("trace_number", "trace-2"), ("state", "funded")]),
                ),
            )
            .await
            .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);
            assert_eq!(error.transaction_id(), Some("trace-1"));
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
                let _http = client::fake().with("escrow-api.toman.ir/*", answer.clone());
                let error = Driver::verify(&driver().await, &verify_request(Some("funded")))
                    .await
                    .unwrap_err();
                assert!(error.is_uncertain(), "{error}");
                assert_eq!(error.transaction_id(), Some("trace-1"));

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
    async fn a_callback_names_the_deal_by_its_trace_number() {
        with_env(vars(), || async {
            let driver = driver().await;

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([
                        ("trace_number", "trace-1"),
                        ("state", "funded")
                    ]))
                    .unwrap(),
                "trace-1"
            );
            let error = driver
                .extract_transaction_id(&Callback::from_pairs([("state", "funded")]))
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_setting_is_named() {
        for missing in ["MULTIPAY_TOMAN_SHOP_SLUG", "MULTIPAY_TOMAN_AUTH_CODE"] {
            let vars: Vec<(String, String)> = vars()
                .into_iter()
                .filter(|(name, _)| name != missing)
                .collect();
            with_env(vars, || async {
                let error = Toman::new(
                    laravel::config().section::<TomanConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{missing}");
                assert!(error.message().contains(missing), "{error}");
                assert_eq!(error.gateway(), Some("toman"));
            })
            .await;
        }

        let vars: Vec<(String, String)> = [
            ("MULTIPAY_TOMAN_SHOP_SLUG", "../other"),
            ("MULTIPAY_TOMAN_AUTH_CODE", "code-secret"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect();
        with_env(vars, || async {
            let error = Toman::new(
                laravel::config().section::<TomanConfig>().clone(),
                &settings(),
            )
            .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Config);
            assert!(error.message().contains("MULTIPAY_TOMAN_SHOP_SLUG"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_debug_print_never_shows_the_authorization_code() {
        with_env(vars(), || async {
            let driver = driver().await;

            assert!(!format!("{driver:?}").contains("code-secret"));
            assert!(format!("{driver:?}").contains("Toman"));
        })
        .await;
    }
}
