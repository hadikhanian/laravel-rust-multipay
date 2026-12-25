//! Vibe (`credit.vibe.ir`), a gateway the buyer pays at in installments.
//!
//! It does what Shetabit Multipay's `Vibe` driver does: the application creates an order under
//! a fresh id for every payment and the buyer goes to the payment page the gateway answers.
//! The gateway returns the buyer with `result=OK|NOK` and the order's id, and confirming the
//! payment asks the gateway about that id. It offers no status, settle or refund endpoint.

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use laravel::numeric::Decimal;
use serde_json::{Value, json};
use uuid::Uuid;

use super::support::{self, Stakes};
use crate::config::{Settings, VibeConfig};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::secret::Secret;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

const CREATE_URL: &str = "https://credit.vibe.ir/merchants/api/v1/orders/";
const VERIFY_URL: &str = "https://credit.vibe.ir/merchants/api/v1/orders/verify";

/// The Vibe gateway.
pub struct Vibe {
    config: VibeConfig,
    timeout: Duration,
}

impl Vibe {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "vibe";

    /// Build the driver from the gateway's settings and the application's.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`] error naming the variable
    /// when the API key is unset, or when the request timeout is zero.
    pub fn new(config: VibeConfig, settings: &Settings) -> Result<Self> {
        if config.api_key.as_ref().is_none_or(Secret::is_empty) {
            return Err(Error::config(
                "`MULTIPAY_VIBE_API_KEY` is unset, so the gateway can't tell who is paying",
            )
            .with_gateway(Self::NAME));
        }
        if settings.timeout_seconds == 0 {
            return Err(Error::config(
                "`MULTIPAY_TIMEOUT` is zero, so a request to the gateway can't wait for an answer",
            )
            .with_gateway(Self::NAME));
        }

        Ok(Self {
            config,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// Send a request the API key signs and read its answer as JSON.
    async fn request(
        &self,
        url: &str,
        body: &Value,
        stage: Stage,
        stakes: Stakes,
    ) -> Result<Value> {
        let request = http::client()
            .post(url)
            .header(
                "X-API-Key",
                self.config
                    .api_key
                    .as_ref()
                    .map(Secret::expose)
                    .unwrap_or_default(),
            )
            .json(body)
            .timeout(self.timeout);

        support::json_request(Self::NAME, stage, stakes, request).await
    }
}

impl Driver for Vibe {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("ref_id")
            .filter(|ref_id| !ref_id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `ref_id`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let gateway = |error: Error| error.with_gateway(Self::NAME);
            let total = invoice.check().map_err(gateway)?;
            let cart_amount = total.to_rial().map_err(gateway)?.minor();
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_VIBE_CALLBACK_URL",
            )?;
            let data = support::detail(invoice, &["vibeOrderData"])
                .filter(|value| !value.is_null())
                .cloned()
                .ok_or_else(|| {
                    Error::validation(
                        Stage::Purchase,
                        "the invoice's `vibeOrderData` detail is required for this gateway",
                    )
                    .with_gateway(Self::NAME)
                })?;
            // A fresh id for every payment: the gateway refuses an order id it has seen.
            let order_id = Uuid::new_v4().to_string();
            let mut body = json!({
                "order_id": order_id,
                "cart_amount": cart_amount,
                "callback_url": callback,
                "data": data,
            });

            if let Some(amount) = installment_amount(invoice, cart_amount)? {
                body["cart_amount_installment"] = json!(amount);
            }
            if let Some(installments) =
                support::detail(invoice, &["installments"]).and_then(support::integer)
            {
                body["installments"] = json!(installments);
            }

            let answer = self
                .request(CREATE_URL, &body, Stage::Purchase, Stakes::MovesMoney)
                .await?;
            let url = support::text_of(&answer, &["payment_url"])
                .map(|url| url.trim().to_owned())
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Transient,
                        Stage::Purchase,
                        "the gateway's answer holds no payment page",
                    )
                    .with_gateway(Self::NAME)
                })?;
            if !url.starts_with("https://") && !url.starts_with("http://") {
                return Err(Error::validation(
                    Stage::Purchase,
                    "the gateway's payment page address starts with `http://` or `https://`",
                )
                .with_gateway(Self::NAME));
            }

            Ok(PurchaseResult {
                transaction_id: order_id,
                action: PaymentAction::Redirect(url),
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let id = &request.transaction_id;

            // The gateway answers `NOK` when the buyer left without completing the payment.
            if request.callback.flagged("cancel")
                || request
                    .callback
                    .get("result")
                    .is_some_and(|result| result.eq_ignore_ascii_case("NOK"))
            {
                return Err(cancelled(id));
            }

            let body = json!({ "ref_id": id });
            let answer = self
                .request(VERIFY_URL, &body, Stage::Verify, Stakes::MovesMoney)
                .await?;

            if support::flag_of(&answer, &["status"]) != Some(true) {
                return Err(Error::new(
                    ErrorKind::Refused,
                    Stage::Verify,
                    "the gateway hasn't finalised the order",
                )
                .with_gateway(Self::NAME)
                .with_provider_code(
                    support::text_of(&answer, &["code", "errorCode", "error_code"])
                        .map(|code| code.into_owned())
                        .unwrap_or_else(|| "0".to_owned()),
                )
                .with_transaction_id(id));
            }

            let mut receipt = Receipt::new(id);

            receipt.reference_id = Some(id.to_owned());
            receipt.amount = support::paid(
                Self::NAME,
                request,
                support::integer_of(&answer, &["cart_amount", "amount"]),
            )?;
            receipt
                .details
                .insert("response".to_owned(), answer.clone());

            Ok(receipt)
        })
    }
}

/// What the buyer pays back per installment: the invoice's `cart_amount_installment`, or the cart
/// amount grown by the invoice's `markup`, when either is set.
fn installment_amount(invoice: &Invoice, cart_amount: i64) -> Result<Option<i64>> {
    if let Some(amount) =
        support::detail(invoice, &["cart_amount_installment"]).filter(|value| !value.is_null())
    {
        return support::integer(amount).map(Some).ok_or_else(|| {
            invalid("the invoice's `cart_amount_installment` detail isn't a whole number")
        });
    }

    let Some(markup) = support::detail(invoice, &["markup"]).and_then(support::text) else {
        return Ok(None);
    };
    let markup = Decimal::from_str(markup.trim())
        .map_err(|_| invalid("the invoice's `markup` detail isn't a decimal number"))?;
    let grown = (Decimal::from(cart_amount) * (Decimal::from(1) + markup)).round(0);

    grown
        .to_i64()
        .map(Some)
        .ok_or_else(|| invalid("the cart amount grown by the invoice's `markup` is too large"))
}

/// The error of a buyer who left the gateway without paying.
fn cancelled(transaction_id: &str) -> Error {
    Error::new(
        ErrorKind::UserCancelled,
        Stage::Verify,
        "the buyer left the gateway without completing the payment",
    )
    .with_gateway(Vibe::NAME)
    .with_transaction_id(transaction_id)
}

/// An invoice detail the gateway can't read.
fn invalid(message: &str) -> Error {
    Error::validation(Stage::Purchase, message).with_gateway(Vibe::NAME)
}

impl fmt::Debug for Vibe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Vibe")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::testing::{settings, with_env};
    use crate::money::{Currency, Money};
    use laravel::http::client::{self, Request};

    fn env() -> Vec<(&'static str, &'static str)> {
        vec![
            ("MULTIPAY_VIBE_API_KEY", "key-1"),
            ("MULTIPAY_VIBE_CALLBACK_URL", "https://shop.test/callback"),
        ]
    }

    async fn vibe() -> Vibe {
        Vibe::new(
            laravel::config().section::<VibeConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    /// Fake every endpoint of the gateway; `overrides` answer before this closure does.
    fn gateway(overrides: impl FnOnce(client::HttpFake) -> client::HttpFake) -> client::HttpFake {
        overrides(client::fake()).with("credit.vibe.ir/*", |request: &Request| {
            match request.url() {
                CREATE_URL => json!({ "payment_url": "https://credit.vibe.ir/pay/abc" }),
                VERIFY_URL => json!({ "status": true, "ref_id": "order-1", "cart_amount": 12_500 }),
                _ => json!({}),
            }
        })
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(1_250, Currency::Irt))
            .detail("vibeOrderData", json!({ "sku": "book-1" }))
    }

    fn sent(http: &client::HttpFake, url: &str) -> Value {
        http.sent()
            .iter()
            .find(|request| request.url() == url)
            .unwrap()
            .json::<Value>()
            .unwrap()
    }

    #[tokio::test]
    async fn a_purchase_creates_an_order_under_a_fresh_uuid_with_the_amount_in_rials() {
        with_env(env(), || async {
            let http = gateway(|fake| fake);
            let vibe = vibe().await;
            let first = Driver::purchase(&vibe, &invoice()).await.unwrap();
            let second = Driver::purchase(&vibe, &invoice()).await.unwrap();
            let in_rials = Driver::purchase(
                &vibe,
                &Invoice::new()
                    .amount(Money::from_minor(12_500, Currency::Irr))
                    .detail("vibeOrderData", json!("anything")),
            )
            .await
            .unwrap();

            assert_eq!(
                first.action,
                PaymentAction::Redirect("https://credit.vibe.ir/pay/abc".to_owned())
            );
            assert!(
                uuid::Uuid::parse_str(&first.transaction_id).is_ok(),
                "{}",
                first.transaction_id
            );
            assert!(uuid::Uuid::parse_str(&second.transaction_id).is_ok());
            assert_ne!(
                first.transaction_id, second.transaction_id,
                "every purchase gets its own id"
            );
            assert!(uuid::Uuid::parse_str(&in_rials.transaction_id).is_ok());

            let bodies: Vec<Value> = http
                .sent()
                .iter()
                .map(|request| request.json::<Value>().unwrap())
                .collect();
            assert_eq!(bodies.len(), 3);
            for (body, id) in bodies
                .iter()
                .zip([&first.transaction_id, &second.transaction_id])
            {
                assert_eq!(body["order_id"], id.as_str());
                assert_eq!(body["cart_amount"], 12_500, "tomans become rials");
                assert_eq!(body["callback_url"], "https://shop.test/callback");
                assert_eq!(body["data"], json!({ "sku": "book-1" }));
                assert!(
                    body.get("installments").is_none()
                        && body.get("cart_amount_installment").is_none(),
                    "nothing dynamic is sent when nothing is set"
                );
            }
            assert_eq!(bodies[2]["cart_amount"], 12_500);
            http.assert_sent(|request| {
                request.url() == CREATE_URL && request.header("x-api-key") == Some("key-1")
            });
            assert!(
                http.sent()
                    .iter()
                    .all(|request| request.header("x-api-key") == Some("key-1"))
            );
        })
        .await;
    }

    #[tokio::test]
    async fn installments_and_the_installment_amount_follow_the_invoice_details() {
        for (details, expected_installments, expected_amount) in [
            (json!({}), None, None),
            (json!({ "installments": 4 }), Some(4), None),
            (json!({ "cart_amount_installment": null }), None, None),
            (
                json!({ "cart_amount_installment": 13_000 }),
                None,
                Some(13_000),
            ),
            (json!({ "markup": "0.05" }), None, Some(13_125)),
            (json!({ "markup": 0.1 }), None, Some(13_750)),
        ] {
            with_env(env(), || async {
                let http = gateway(|fake| fake);
                let mut order = invoice();
                for (name, value) in details.as_object().unwrap() {
                    order = order.detail(name, value.clone());
                }
                Driver::purchase(&vibe().await, &order).await.unwrap();
                let body = sent(&http, CREATE_URL);

                assert_eq!(
                    body.get("installments").and_then(Value::as_i64),
                    expected_installments,
                    "{details}"
                );
                assert_eq!(
                    body.get("cart_amount_installment").and_then(Value::as_i64),
                    expected_amount,
                    "{details}"
                );
            })
            .await;
        }
    }

    #[tokio::test]
    async fn an_answer_without_a_payment_page_is_transient_and_a_page_that_isnt_a_page_is_refused()
    {
        for payment_url in [
            None,
            Some("javascript:alert(1)"),
            Some("credit.vibe.ir/pay"),
        ] {
            with_env(env(), || async {
                let answer = match payment_url {
                    Some(url) => json!({ "payment_url": url }),
                    None => json!({ "detail": [{ "msg": "duplicate order id" }] }),
                };
                let _http = gateway(|fake| fake.with(CREATE_URL, answer));
                let error = Driver::purchase(&vibe().await, &invoice())
                    .await
                    .unwrap_err();

                match payment_url {
                    Some(_) => {
                        assert_eq!(error.kind(), ErrorKind::Validation, "{payment_url:?}");
                        assert_eq!(error.stage(), Stage::Purchase);
                    }
                    None => assert_eq!(error.kind(), ErrorKind::Transient),
                }
                assert_eq!(error.gateway(), Some("vibe"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn an_invoice_without_order_data_is_refused() {
        for order_data in [None, Some(Value::Null)] {
            with_env(env(), || async {
                let mut invoice = Invoice::new().amount(Money::from_minor(1_000, Currency::Irr));
                if let Some(order_data) = order_data.clone() {
                    invoice = invoice.detail("vibeOrderData", order_data);
                }
                let error = Driver::purchase(&vibe().await, &invoice).await.unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Validation);
                assert_eq!(error.stage(), Stage::Purchase);
            })
            .await;
        }
    }

    #[tokio::test]
    async fn a_failed_purchase_connection_is_transient_not_uncertain() {
        with_env(env(), || async {
            let _http = gateway(|fake| fake.with(CREATE_URL, client::failed_connection()));
            let error = Driver::purchase(&vibe().await, &invoice())
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Transient);
            assert!(!error.is_uncertain());
            assert_eq!(error.stage(), Stage::Purchase);
        })
        .await;
    }

    #[tokio::test]
    async fn a_verified_order_is_a_receipt_and_a_changed_amount_is_refused() {
        with_env(env(), || async {
            let http = gateway(|fake| fake);
            let vibe = vibe().await;
            let receipt = Driver::verify(
                &vibe,
                &VerifyRequest::new(
                    "order-1",
                    Callback::from_pairs([("ref_id", "order-1"), ("result", "OK")]),
                )
                .with_invoice(invoice()),
            )
            .await
            .unwrap();
            let mismatch = Driver::verify(
                &vibe,
                &VerifyRequest::new(
                    "order-1",
                    Callback::from_pairs([("ref_id", "order-1"), ("result", "OK")]),
                )
                .expect(Money::from_minor(1, Currency::Irt)),
            )
            .await
            .unwrap_err();

            assert_eq!(receipt.transaction_id, "order-1");
            assert_eq!(receipt.reference_id.as_deref(), Some("order-1"));
            assert_eq!(
                receipt.amount,
                Some(Money::from_minor(12_500, Currency::Irr))
            );
            assert!(receipt.card_pan_masked.is_none() && receipt.paid_at.is_none());
            assert_eq!(receipt.get_detail("response").unwrap()["status"], true);
            assert_eq!(sent(&http, VERIFY_URL), json!({ "ref_id": "order-1" }));
            http.assert_sent(|request| {
                request.url() == VERIFY_URL && request.header("x-api-key") == Some("key-1")
            });

            assert_eq!(mismatch.kind(), ErrorKind::AmountMismatch);
            assert_eq!(mismatch.transaction_id(), Some("order-1"));
        })
        .await;
    }

    #[tokio::test]
    async fn the_receipt_is_keyed_by_the_order_id_and_a_cancel_flag_skips_the_gateway() {
        for callback in [
            Callback::from_pairs([("ref_id", "order-1"), ("cancel", "true")]),
            Callback::from_pairs([("ref_id", "order-1"), ("result", "NOK")]),
        ] {
            with_env(env(), || async {
                let http = gateway(|fake| fake);
                let error = Driver::verify(
                    &vibe().await,
                    &VerifyRequest::new("order-1", callback.clone()),
                )
                .await
                .unwrap_err();

                assert!(error.is_user_cancelled());
                http.assert_nothing_sent();
            })
            .await;
        }

        with_env(env(), || async {
            let _http = gateway(|fake| {
                fake.with(
                    VERIFY_URL,
                    json!({ "status": true, "ref_id": "an-echoed-other-id" }),
                )
            });
            let receipt = Driver::verify(
                &vibe().await,
                &VerifyRequest::new("order-1", Callback::new()),
            )
            .await
            .unwrap();

            assert_eq!(receipt.reference_id.as_deref(), Some("order-1"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_cancelled_buyer_is_told_from_a_refused_order() {
        with_env(env(), || async {
            let http = gateway(|fake| {
                fake.with(
                    VERIFY_URL,
                    json!({ "status": false, "code": "ORDER_NOT_FINAL" }),
                )
            });
            let vibe = vibe().await;
            let cancelled = Driver::verify(
                &vibe,
                &VerifyRequest::new(
                    "order-1",
                    Callback::from_pairs([("ref_id", "order-1"), ("result", "NOK")]),
                ),
            )
            .await
            .unwrap_err();
            let refused = Driver::verify(
                &vibe,
                &VerifyRequest::new(
                    "order-1",
                    Callback::from_pairs([("ref_id", "order-1"), ("result", "OK")]),
                ),
            )
            .await
            .unwrap_err();

            assert!(cancelled.is_user_cancelled());
            assert_eq!(cancelled.transaction_id(), Some("order-1"));
            assert_eq!(
                http.sent()
                    .iter()
                    .filter(|request| request.url() == VERIFY_URL)
                    .count(),
                1,
                "a cancelled buyer costs no request to the gateway"
            );

            assert_eq!(refused.kind(), ErrorKind::Refused);
            assert_eq!(refused.provider_code(), Some("ORDER_NOT_FINAL"));
            assert_eq!(refused.stage(), Stage::Verify);
            assert_eq!(refused.transaction_id(), Some("order-1"));
        })
        .await;
    }

    #[tokio::test]
    async fn an_unanswered_verify_leaves_the_outcome_unknown() {
        for answered in [false, true] {
            with_env(env(), || async {
                let _http = gateway(|fake| {
                    fake.with(
                        VERIFY_URL,
                        if answered {
                            client::response()
                                .status(500)
                                .json(json!({ "detail": "down" }))
                                .into()
                        } else {
                            client::failed_connection()
                        },
                    )
                });
                let error = Driver::verify(
                    &vibe().await,
                    &VerifyRequest::new("order-1", Callback::new()),
                )
                .await
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Uncertain, "{error}");
                assert_eq!(error.stage(), Stage::Verify);
                assert_eq!(error.gateway(), Some("vibe"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn the_callback_ref_id_is_the_transaction_id_and_missing_settings_name_their_variable() {
        with_env(env(), || async {
            let vibe = vibe().await;
            let found = Driver::extract_transaction_id(
                &vibe,
                &Callback::from_pairs([("Ref_Id", "order-1")]),
            );
            let missing =
                Driver::extract_transaction_id(&vibe, &Callback::from_pairs([("result", "OK")]))
                    .unwrap_err();

            assert_eq!(found.unwrap(), "order-1");
            assert_eq!(missing.kind(), ErrorKind::Validation);
            assert_eq!(missing.stage(), Stage::Callback);
        })
        .await;

        with_env(
            vec![("MULTIPAY_VIBE_CALLBACK_URL", "https://shop.test/callback")],
            || async {
                let error = Vibe::new(
                    laravel::config().section::<VibeConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config);
                assert!(error.message().contains("MULTIPAY_VIBE_API_KEY"), "{error}");
                assert_eq!(error.gateway(), Some("vibe"));
            },
        )
        .await;

        with_env(vec![("MULTIPAY_VIBE_API_KEY", "key-1")], || async {
            let _http = gateway(|fake| fake);
            let error = Driver::purchase(&vibe().await, &invoice())
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Config);
            assert!(
                error.message().contains("MULTIPAY_VIBE_CALLBACK_URL"),
                "{error}"
            );
        })
        .await;
    }
}
