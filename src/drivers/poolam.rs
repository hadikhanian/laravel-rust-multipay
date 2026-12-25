//! The `poolam` gateway driver.
//!
//! It ports Shetabit Multipay's `Poolam` driver: a form POST that asks for a payment in rials
//! under the merchant's API key and answers with an `invoice_key`, a payment page that key
//! finishes, and a form POST that checks the payment and answers with its bank code. Both
//! answers say `status` `1` when they succeeded.

use std::fmt;
use std::time::Duration;

use serde_json::Value;

use crate::Settings;
use crate::config::PoolamConfig;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::secret::Secret;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// Where a payment is asked for, as the PHP config's `apiPurchaseUrl` names it.
const REQUEST: &str = "https://poolam.ir/invoice/request/";

/// The payment page, which the invoice key finishes.
const PAY: &str = "https://poolam.ir/invoice/pay/";

/// Where a payment is checked, which the invoice key finishes.
const CHECK: &str = "https://poolam.ir/invoice/check/";

/// The status the gateway answers a request it took with.
const OK: i64 = 1;

/// The Poolam payment gateway.
pub struct Poolam {
    config: PoolamConfig,
    timeout: Duration,
}

impl Poolam {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "poolam";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`] error when the merchant id
    /// or the callback address is unset, or when the address isn't an absolute `http://` or
    /// `https://` one.
    pub fn new(config: PoolamConfig, settings: &Settings) -> Result<Self> {
        if config
            .merchant_id
            .as_ref()
            .is_none_or(|key| key.expose().trim().is_empty())
        {
            return Err(Error::config(
                "`MULTIPAY_POOLAM_MERCHANT_ID` is unset, so the gateway has no key to take payments with",
            )
            .with_gateway(Self::NAME));
        }
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_POOLAM_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// The API key every request is signed with.
    fn api_key(&self) -> &str {
        self.config.merchant_id.as_ref().map_or("", Secret::expose)
    }
}

impl Driver for Poolam {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("invoice_key")
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `invoice_key`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let rials = invoice.check()?.to_rial()?.minor().to_string();
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_POOLAM_CALLBACK_URL",
            )?;
            let request = http::client()
                .post(REQUEST)
                .form([
                    ("api_key", self.api_key()),
                    ("amount", rials.as_str()),
                    ("return_url", callback),
                ])
                .timeout(self.timeout);
            let answer =
                support::json_request(Self::NAME, Stage::Purchase, Stakes::MovesNothing, request)
                    .await?;
            match support::integer_of(&answer, &["status"]) {
                Some(OK) => {}
                Some(status) => return Err(refused(Stage::Purchase, status, &answer)),
                None => return Err(no_status(Stage::Purchase)),
            }

            let key = support::text_of(&answer, &["invoice_key"])
                .map(|key| key.trim().to_owned())
                .filter(|key| !key.is_empty())
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Transient,
                        Stage::Purchase,
                        "the gateway's answer names no invoice key",
                    )
                    .with_gateway(Self::NAME)
                })?;

            Ok(PurchaseResult {
                action: PaymentAction::Redirect(format!("{PAY}{key}")),
                transaction_id: key,
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            // The invoice key the application saved, or the `invoice_key` the gateway sent back.
            let saved = request.transaction_id.trim();
            let sent = request
                .callback
                .get("invoice_key")
                .map(str::trim)
                .filter(|key| !key.is_empty());
            if !saved.is_empty() && sent.is_some_and(|key| key != saved) {
                return Err(Error::validation(
                    Stage::Callback,
                    "the callback names another payment than the one being confirmed",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(saved));
            }
            let key = if saved.is_empty() {
                sent.ok_or_else(|| {
                    Error::validation(Stage::Callback, "the callback names no `invoice_key`")
                        .with_gateway(Self::NAME)
                })?
                .to_owned()
            } else {
                saved.to_owned()
            };
            let call = http::client()
                .post(format!("{CHECK}{key}"))
                .form([("api_key", self.api_key())])
                .timeout(self.timeout);
            let answer = support::json_request(Self::NAME, Stage::Verify, Stakes::MovesMoney, call)
                .await
                .map_err(|error| error.with_transaction_id(&key))?;
            match support::integer_of(&answer, &["status"]) {
                Some(OK) => {}
                Some(status) => {
                    return Err(refused(Stage::Verify, status, &answer).with_transaction_id(&key));
                }
                None => return Err(no_status(Stage::Verify).with_transaction_id(&key)),
            }

            let mut receipt = Receipt::new(&key);
            receipt.reference_id = support::text_of(&answer, &["bank_code"])
                .map(|code| code.trim().to_owned())
                .filter(|code| !code.is_empty());

            Ok(receipt)
        })
    }
}

/// The gateway's refusal, with its status code.
fn refused(stage: Stage, status: i64, answer: &Value) -> Error {
    Error::new(
        ErrorKind::Refused,
        stage,
        support::text_of(answer, &["errorDescription", "message"])
            .map(|message| http::summarize(message.as_ref()))
            .unwrap_or_else(|| format!("the gateway refused the request with status {status}")),
    )
    .with_gateway(Poolam::NAME)
    .with_provider_code(status.to_string())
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
    .with_gateway(Poolam::NAME)
}

impl fmt::Debug for Poolam {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Poolam")
            .field("callback_url", &self.config.callback_url)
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
    use crate::money::{Currency, Money};

    fn vars() -> Vec<(String, String)> {
        [
            ("MULTIPAY_POOLAM_MERCHANT_ID", "key-secret"),
            ("MULTIPAY_POOLAM_CALLBACK_URL", "https://shop.test/callback"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
    }

    async fn driver() -> Poolam {
        Poolam::new(
            laravel::config().section::<PoolamConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(10_000, Currency::Irt))
            .transaction_id("order-1")
    }

    fn verify_request() -> VerifyRequest {
        VerifyRequest::new("inv-1", Callback::from_pairs([("invoice_key", "inv-1")]))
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
    async fn a_purchase_sends_rials_as_a_form_and_sends_the_buyer_to_the_payment_page() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "https://poolam.ir/invoice/request/",
                client::response().json(json!({ "status": 1, "invoice_key": "inv-1" })),
            );
            let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "inv-1");
            assert_eq!(
                purchase.action,
                PaymentAction::Redirect("https://poolam.ir/invoice/pay/inv-1".to_owned())
            );
            http.assert_sent(|request: &Request| {
                let form = request.data();
                request.url() == "https://poolam.ir/invoice/request/"
                    && form["api_key"] == "key-secret"
                    && form["amount"] == "100000"
                    && form["return_url"] == "https://shop.test/callback"
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_purchase_the_gateway_refuses_is_refused_with_its_status() {
        with_env(vars(), || async {
            for (answer, kind, code) in [
                (
                    json!({ "status": 0, "errorDescription": "amount is invalid" }),
                    ErrorKind::Refused,
                    Some("0"),
                ),
                (json!({ "status": "12" }), ErrorKind::Refused, Some("12")),
                (json!({ "status": 1 }), ErrorKind::Transient, None),
                (json!({}), ErrorKind::Transient, None),
            ] {
                let _http =
                    client::fake().with("poolam.ir/*", client::response().json(answer.clone()));
                let error = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();

                assert_eq!(error.kind(), kind, "{answer}");
                assert_eq!(error.provider_code(), code, "{answer}");
                assert_eq!(error.stage(), Stage::Purchase);
                assert_eq!(error.gateway(), Some("poolam"));
            }

            let _http = client::fake().with(
                "poolam.ir/*",
                client::response()
                    .status(401)
                    .json(json!({ "message": "bad key" })),
            );
            assert_eq!(
                Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err()
                    .kind(),
                ErrorKind::AuthFailed
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_verified_payment_reports_its_bank_code() {
        with_env(vars(), || async {
            let http = client::fake().with(
                "poolam.ir/invoice/check/inv-1",
                client::response().json(json!({ "status": 1, "bank_code": "bc-7" })),
            );
            let receipt = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap();

            assert_eq!(receipt.transaction_id, "inv-1");
            assert_eq!(receipt.reference_id.as_deref(), Some("bc-7"));
            assert_eq!(receipt.amount, None, "the gateway says no amount");
            http.assert_sent(|request: &Request| {
                request.url() == "https://poolam.ir/invoice/check/inv-1"
                    && request.data()["api_key"] == "key-secret"
            });

            // The application lost the key: the callback's `invoice_key` names the payment.
            let _http = client::fake().with(
                "poolam.ir/invoice/check/inv-2",
                client::response().json(json!({ "status": 1 })),
            );
            let receipt = Driver::verify(
                &driver().await,
                &VerifyRequest::new("", Callback::from_pairs([("invoice_key", "inv-2")])),
            )
            .await
            .unwrap();
            assert_eq!(receipt.transaction_id, "inv-2");
            assert_eq!(receipt.reference_id, None);
        })
        .await;
    }

    #[tokio::test]
    async fn a_verify_the_gateway_refuses_is_refused_with_its_status() {
        with_env(vars(), || async {
            for (answer, kind, code) in [
                (
                    json!({ "status": 0, "errorDescription": "not paid" }),
                    ErrorKind::Refused,
                    Some("0"),
                ),
                (json!({ "status": -1 }), ErrorKind::Refused, Some("-1")),
                (json!({}), ErrorKind::Uncertain, None),
                (json!({ "status": "paid" }), ErrorKind::Uncertain, None),
            ] {
                let _http =
                    client::fake().with("poolam.ir/*", client::response().json(answer.clone()));
                let error = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();

                assert_eq!(error.kind(), kind, "{answer}");
                assert_eq!(error.provider_code(), code, "{answer}");
                assert_eq!(error.transaction_id(), Some("inv-1"));
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_verify_answer_is_uncertain_and_a_lost_purchase_is_transient() {
        with_env(vars(), || async {
            for answer in outage() {
                let _http = client::fake().with("poolam.ir/*", answer);
                let error = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();
                assert!(error.is_uncertain(), "{error}");
                assert_eq!(error.transaction_id(), Some("inv-1"));

                let error = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Transient, "{error}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_names_the_payment_by_its_invoice_key() {
        with_env(vars(), || async {
            let driver = driver().await;

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("invoice_key", "inv-1")]))
                    .unwrap(),
                "inv-1"
            );
            let error = driver
                .extract_transaction_id(&Callback::from_pairs([("status", "1")]))
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);

            let unnamed = Driver::verify(&driver, &VerifyRequest::new("", Callback::new()))
                .await
                .unwrap_err();
            assert_eq!(unnamed.kind(), ErrorKind::Validation);
            assert_eq!(unnamed.stage(), Stage::Callback);

            let mismatch = Driver::verify(
                &driver,
                &VerifyRequest::new("inv-1", Callback::from_pairs([("invoice_key", "inv-2")])),
            )
            .await
            .unwrap_err();
            assert_eq!(mismatch.kind(), ErrorKind::Validation);
            assert_eq!(mismatch.stage(), Stage::Callback);
            assert_eq!(mismatch.transaction_id(), Some("inv-1"));
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_setting_is_named() {
        for missing in [
            "MULTIPAY_POOLAM_MERCHANT_ID",
            "MULTIPAY_POOLAM_CALLBACK_URL",
        ] {
            let vars: Vec<(String, String)> = vars()
                .into_iter()
                .filter(|(name, _)| name != missing)
                .collect();
            with_env(vars, || async {
                let error = Poolam::new(
                    laravel::config().section::<PoolamConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{missing}");
                assert!(error.message().contains(missing), "{error}");
                assert_eq!(error.gateway(), Some("poolam"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn debug_never_shows_the_merchant_id() {
        with_env(vars(), || async {
            assert!(!format!("{:?}", driver().await).contains("key-secret"));
        })
        .await;
    }
}
