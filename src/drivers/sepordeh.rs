//! The `sepordeh` gateway driver: Sepordeh's merchant invoice API.
//!
//! It ports what Shetabit Multipay's `Sepordeh` driver does: an invoice asked for in tomans under
//! the merchant code, a payment page the gateway's invoice id opens (in `normal` mode, where
//! the buyer starts the payment, or `direct` mode, where it starts on its own), and a
//! server-side verify by the `authority` the gateway sends the buyer back with. The gateway
//! answers in a body whose `status` says whether it took the request, whatever the HTTP status.
//! Status `101` at verify means the payment was already confirmed.
//!
//! A payment's id is the gateway's `invoice_id`, which is also the receipt's reference. The
//! callback's `authority` is a separate value, and is what verify sends.

use std::borrow::Cow;
use std::fmt;
use std::time::Duration;

use serde_json::Value;

use crate::Settings;
use crate::config::SepordehConfig;
use crate::drivers::support::{self, Stakes};
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// Where an invoice is asked for.
const PURCHASE: &str = "https://sepordeh.com/merchant/invoices/add";
/// The pages an invoice is paid at, in `normal` and `direct` mode, each followed by the invoice id.
const PAY: &str = "https://sepordeh.com/merchant/invoices/pay/id:";
const PAY_DIRECT: &str = "https://sepordeh.com/merchant/invoices/pay/automatic:true/id:";
/// Where an invoice is confirmed.
const VERIFY: &str = "https://sepordeh.com/merchant/invoices/verify";

/// Sepordeh's payment gateway.
pub struct Sepordeh {
    config: SepordehConfig,
    /// Whether the payment page starts the payment on its own (`direct`) or waits for the buyer.
    direct: bool,
    timeout: Duration,
}

impl Sepordeh {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "sepordeh";

    /// Build the driver from the gateway's settings.
    ///
    /// # Errors
    ///
    /// Fails when the merchant code or the callback address is missing, or when the mode isn't
    /// `normal` or `direct`, naming the variable that should hold it.
    pub fn new(config: SepordehConfig, settings: &Settings) -> Result<Self> {
        if config.merchant_id.as_deref().is_none_or(str::is_empty) {
            return Err(Error::config(
                "`MULTIPAY_SEPORDEH_MERCHANT_ID` is unset, so the gateway can't tell the \
                 merchant apart",
            )
            .with_gateway(Self::NAME));
        }
        let mode = config.mode.as_deref().unwrap_or_default().trim();
        let direct = match mode {
            "" | "normal" => false,
            "direct" => true,
            _ => {
                return Err(Error::config(format!(
                    "`MULTIPAY_SEPORDEH_MODE` is `{mode}`, and Sepordeh is paid in `normal` or \
                     `direct` mode"
                ))
                .with_gateway(Self::NAME));
            }
        };
        crate::config::checked_address(
            config.callback_url.as_deref(),
            "MULTIPAY_SEPORDEH_CALLBACK_URL",
        )
        .map_err(|error| error.with_gateway(Self::NAME))?;

        Ok(Self {
            config,
            direct,
            timeout: http::timeout(settings.timeout_seconds),
        })
    }

    /// What the buyer is paying for: the invoice's description, or the configured one.
    fn description<'a>(&'a self, invoice: &'a Invoice) -> Cow<'a, str> {
        text_detail(invoice, &["description"])
            .map(Cow::from)
            .or_else(|| self.config.description.as_deref().map(Cow::from))
            .unwrap_or_default()
    }

    /// Send a form request and read the gateway's answer.
    async fn request(
        &self,
        stage: Stage,
        stakes: Stakes,
        url: &str,
        form: Vec<(String, String)>,
    ) -> Result<Value> {
        let request = http::client()
            .post(url)
            .header("Accept", "application/json")
            .form(form)
            .timeout(self.timeout);

        support::json_request(Self::NAME, stage, stakes, request).await
    }
}

impl Driver for Sepordeh {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("authority")
            .filter(|id| !id.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `authority`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let callback = support::callback(
                invoice,
                self.config.callback_url.as_deref(),
                Self::NAME,
                "MULTIPAY_SEPORDEH_CALLBACK_URL",
            )?;
            let toman = invoice.check()?.to_toman()?.minor().to_string();
            let mut form = vec![
                ("merchant".to_owned(), self.merchant().to_owned()),
                ("amount".to_owned(), toman),
                ("callback".to_owned(), callback.to_owned()),
                (
                    "description".to_owned(),
                    self.description(invoice).into_owned(),
                ),
            ];
            // The buyer's phone and the order id go only where the invoice has them.
            for (name, value) in [
                ("phone", text_detail(invoice, &["phone"])),
                ("orderId", text_detail(invoice, &["orderId"])),
            ] {
                if let Some(value) = value {
                    form.push((name.to_owned(), value));
                }
            }

            let answer = self
                .request(Stage::Purchase, Stakes::MovesNothing, PURCHASE, form)
                .await?;
            accepted(Self::NAME, Stage::Purchase, &answer)?;
            let invoice_id = invoice_id(&answer).ok_or_else(|| {
                Error::new(
                    ErrorKind::Transient,
                    Stage::Purchase,
                    "the gateway's answer names no invoice",
                )
                .with_gateway(Self::NAME)
            })?;
            let pay = if self.direct { PAY_DIRECT } else { PAY };

            Ok(PurchaseResult {
                transaction_id: invoice_id.clone(),
                action: PaymentAction::Redirect(format!("{pay}{invoice_id}")),
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            // The callback's `authority` is the token verify takes. A transaction id saved at
            // purchase is the invoice id, which is a different value, so the callback wins when
            // it names one and the transaction id stands in otherwise.
            let authority = request
                .callback
                .get("authority")
                .map(str::trim)
                .filter(|authority| !authority.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| request.transaction_id.trim().to_owned());
            if authority.is_empty() {
                return Err(Error::validation(
                    Stage::Callback,
                    "the callback names no `authority`",
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(&request.transaction_id));
            }
            let answer = self
                .request(
                    Stage::Verify,
                    Stakes::MovesMoney,
                    VERIFY,
                    vec![
                        ("merchant".to_owned(), self.merchant().to_owned()),
                        ("authority".to_owned(), authority.clone()),
                    ],
                )
                .await
                .map_err(|error| error.with_transaction_id(&request.transaction_id))?;
            accepted(Self::NAME, Stage::Verify, &answer)
                .map_err(|error| error.with_transaction_id(&request.transaction_id))?;
            let reference = invoice_id(&answer).unwrap_or_default();

            // The saved id is the invoice id the payment started under; an unsaved payment is
            // named by the callback's authority.
            let saved = request.transaction_id.trim();
            let receipt_id = if saved.is_empty() {
                authority.as_str()
            } else {
                saved
            };
            let mut receipt = Receipt::new(receipt_id);
            receipt.reference_id = Some(reference);
            receipt.card_pan_masked = support::field(&answer, &["information"])
                .and_then(|information| support::text_of(information, &["card"]))
                .filter(|card| !card.trim().is_empty())
                .map(|card| card.into_owned());
            if let Some(order) = request.callback.get("orderId") {
                receipt.details.insert("orderId".to_owned(), order.into());
            }

            Ok(receipt)
        })
    }
}

impl Sepordeh {
    /// The merchant code every request is signed with.
    fn merchant(&self) -> &str {
        self.config.merchant_id.as_deref().unwrap_or_default()
    }
}

impl fmt::Debug for Sepordeh {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sepordeh")
            .field("callback_url", &self.config.callback_url)
            .field("direct", &self.direct)
            .field("description", &self.config.description)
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

/// The invoice the gateway answered with, as text.
fn invoice_id(answer: &Value) -> Option<String> {
    support::field(answer, &["information"])
        .and_then(|information| support::text_of(information, &["invoice_id"]))
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty())
}

/// Refuse an answer whose `status` isn't 200, with the gateway's message and status.
fn accepted(gateway: &str, stage: Stage, answer: &Value) -> Result<()> {
    let status = support::integer_of(answer, &["status"]).unwrap_or_default();
    if status == 200 {
        return Ok(());
    }

    let message = support::text_of(answer, &["message"])
        .map(|message| message.trim().to_owned())
        .filter(|message| !message.is_empty())
        .unwrap_or_else(|| status_message(stage, status).to_owned());

    Err(
        Error::new(kind_for(stage, status), stage, http::summarize(&message))
            .with_gateway(gateway)
            .with_provider_code(status.to_string()),
    )
}

/// What a status means: an access or rate refusal says so, a server error leaves the outcome
/// unknown at verify and is worth retrying otherwise, and `101` at verify is a payment already
/// confirmed.
fn kind_for(stage: Stage, status: i64) -> ErrorKind {
    match (stage, status) {
        (Stage::Verify, 101) => ErrorKind::AlreadyVerified,
        (_, 401 | 403) => ErrorKind::AuthFailed,
        (_, 429) => ErrorKind::RateLimited,
        (stage, 408 | 409 | 500..=599) => {
            if stage.moves_money() {
                ErrorKind::Uncertain
            } else {
                ErrorKind::Transient
            }
        }
        _ => ErrorKind::Refused,
    }
}

/// What the PHP driver says a status code means, and what the gateway's own plugin says `101`
/// at verify means.
fn status_message(stage: Stage, status: i64) -> &'static str {
    match (stage, status) {
        (Stage::Verify, 101) => "این تراکنش قبلا تایید شده است",
        (_, 400) => "مشکلی در ارسال درخواست وجود دارد",
        (_, 401) => "عدم دسترسی",
        (_, 403) => "دسترسی غیر مجاز",
        (_, 404) => "آیتم درخواستی مورد نظر موجود نمی باشد",
        (_, 500) => "مشکلی در سرور درگاه پرداخت رخ داده است",
        (_, 503) => "سرور درگاه پرداخت در حال حاضر قادر به پاسخگویی نمی باشد",
        _ => "خطای ناشناخته ای در درگاه پرداخت رخ داده است",
    }
}

#[cfg(test)]
mod tests {
    use laravel::http::client;
    use laravel::http::client::Request;

    use super::*;
    use crate::drivers::testing::{settings, with_env};
    use crate::money::{Currency, Money};

    fn vars(mode: Option<&str>) -> Vec<(String, String)> {
        [
            ("MULTIPAY_SEPORDEH_MERCHANT_ID", "merchant-1"),
            (
                "MULTIPAY_SEPORDEH_CALLBACK_URL",
                "https://shop.test/callback",
            ),
        ]
        .into_iter()
        .chain(mode.map(|mode| ("MULTIPAY_SEPORDEH_MODE", mode)))
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
    }

    async fn driver() -> Sepordeh {
        Sepordeh::new(
            laravel::config().section::<SepordehConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(10_000, Currency::Irr))
            .detail("phone", "09120000000")
            .detail("orderId", "order-1")
    }

    fn verify_request() -> VerifyRequest {
        VerifyRequest::new(
            "invoice-7",
            Callback::from_pairs([("authority", "invoice-7"), ("orderId", "order-1")]),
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
    async fn a_purchase_opens_the_invoice_page_in_tomans_in_both_modes() {
        for (mode, pay) in [
            (None, "https://sepordeh.com/merchant/invoices/pay/id:"),
            (
                Some("direct"),
                "https://sepordeh.com/merchant/invoices/pay/automatic:true/id:",
            ),
        ] {
            with_env(vars(mode), || async {
                let http = client::fake().with(
                    "sepordeh.com/merchant/invoices/add",
                    client::response().json(serde_json::json!({
                        "status": 200,
                        "message": "ok",
                        "information": { "invoice_id": 777 }
                    })),
                );
                let purchase = Driver::purchase(&driver().await, &invoice()).await.unwrap();

                assert_eq!(purchase.transaction_id, "777");
                assert_eq!(
                    purchase.action,
                    PaymentAction::Redirect(format!("{pay}777"))
                );
                http.assert_sent(|request: &Request| {
                    request.url() == "https://sepordeh.com/merchant/invoices/add"
                        && request.data()
                            == serde_json::json!({
                                "merchant": "merchant-1",
                                "amount": "1000",
                                "callback": "https://shop.test/callback",
                                "description": "",
                                "phone": "09120000000",
                                "orderId": "order-1",
                            })
                });
            })
            .await;
        }
    }

    #[tokio::test]
    async fn a_verified_payment_reports_its_card() {
        with_env(vars(None), || async {
            let http = client::fake().with(
                "sepordeh.com/merchant/invoices/verify",
                client::response().json(serde_json::json!({
                    "status": 200,
                    "information": { "invoice_id": 777, "card": "5022-29**" }
                })),
            );
            let receipt = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap();

            assert_eq!(receipt.transaction_id, "invoice-7");
            assert_eq!(receipt.reference_id.as_deref(), Some("777"));
            assert_eq!(receipt.card_pan_masked.as_deref(), Some("5022-29**"));
            assert_eq!(receipt.get_detail("orderId"), Some(&Value::from("order-1")));
            http.assert_sent(|request| {
                request.url() == "https://sepordeh.com/merchant/invoices/verify"
                    && request.data()
                        == serde_json::json!({ "merchant": "merchant-1", "authority": "invoice-7" })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_refusal_is_reported_with_the_gateway_status() {
        with_env(vars(None), || async {
            let _http = client::fake().with(
                "sepordeh.com/merchant/invoices/add",
                client::response()
                    .json(serde_json::json!({ "status": 403, "message": "دسترسی غیر مجاز" })),
            );
            let error = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AuthFailed, "{error}");
            assert_eq!(error.provider_code(), Some("403"));
            assert_eq!(error.stage(), Stage::Purchase);

            let _http = client::fake().with(
                "sepordeh.com/merchant/invoices/verify",
                client::response().json(serde_json::json!({ "status": 404, "message": null })),
            );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Refused, "{error}");
            assert_eq!(error.provider_code(), Some("404"));
            assert_eq!(error.transaction_id(), Some("invoice-7"));
            assert!(error.message().contains("آیتم درخواستی"), "{error}");

            let _http = client::fake().with(
                "sepordeh.com/merchant/invoices/verify",
                client::response().json(serde_json::json!({ "status": 101 })),
            );
            let error = Driver::verify(&driver().await, &verify_request())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AlreadyVerified, "{error}");
            assert_eq!(error.provider_code(), Some("101"));
            assert!(error.message().contains("قبلا تایید شده"), "{error}");

            for (status, stage, kind) in [
                (500, Stage::Verify, ErrorKind::Uncertain),
                (503, Stage::Verify, ErrorKind::Uncertain),
                (500, Stage::Purchase, ErrorKind::Transient),
                (429, Stage::Purchase, ErrorKind::RateLimited),
            ] {
                let _http = client::fake().with(
                    "sepordeh.com/*",
                    client::response().json(serde_json::json!({ "status": status })),
                );
                let failure = if stage == Stage::Purchase {
                    Driver::purchase(&driver().await, &invoice())
                        .await
                        .unwrap_err()
                } else {
                    Driver::verify(&driver().await, &verify_request())
                        .await
                        .unwrap_err()
                };
                assert_eq!(failure.kind(), kind, "{status} at {stage}: {failure}");
            }

            let _http = client::fake().with(
                "sepordeh.com/*",
                client::response().status(401).body("unauthorized"),
            );
            let error = Driver::purchase(&driver().await, &invoice())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AuthFailed, "{error}");
        })
        .await;
    }

    #[tokio::test]
    async fn the_callback_authority_is_what_verify_sends() {
        with_env(vars(None), || async {
            let http = client::fake().with(
                "sepordeh.com/merchant/invoices/verify",
                client::response().json(serde_json::json!({
                    "status": 200,
                    "information": { "invoice_id": 4, "card": "6104********4510" }
                })),
            );
            // The saved transaction id is the invoice id from purchase, while the callback
            // carries the separate authority the verify endpoint expects.
            let request = VerifyRequest::new(
                "4",
                Callback::from_pairs([("authority", "35684"), ("orderId", "14886")]),
            );
            let receipt = Driver::verify(&driver().await, &request).await.unwrap();

            assert_eq!(receipt.transaction_id, "4");
            assert_eq!(receipt.reference_id.as_deref(), Some("4"));
            http.assert_sent(|request| {
                request.data()
                    == serde_json::json!({ "merchant": "merchant-1", "authority": "35684" })
            });
        })
        .await;
    }

    #[tokio::test]
    async fn a_lost_verify_answer_is_uncertain_and_a_lost_purchase_is_transient() {
        with_env(vars(None), || async {
            for answer in outage() {
                let _http = client::fake().with("sepordeh.com/*", answer);
                let error = Driver::verify(&driver().await, &verify_request())
                    .await
                    .unwrap_err();
                assert!(error.is_uncertain(), "{error}");
                assert_eq!(error.transaction_id(), Some("invoice-7"));
            }
            for answer in outage() {
                let _http = client::fake().with("sepordeh.com/*", answer);
                let error = Driver::purchase(&driver().await, &invoice())
                    .await
                    .unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Transient, "{error}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_callback_names_the_payment_by_its_authority() {
        with_env(vars(None), || async {
            let driver = driver().await;

            assert_eq!(
                driver
                    .extract_transaction_id(&Callback::from_pairs([("Authority", "a-1")]))
                    .unwrap(),
                "a-1"
            );
            let error = driver.extract_transaction_id(&Callback::new()).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);

            let error = Driver::verify(&driver, &VerifyRequest::new("", Callback::new()))
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);
        })
        .await;
    }

    #[tokio::test]
    async fn every_missing_setting_is_named() {
        let names = [
            "MULTIPAY_SEPORDEH_MERCHANT_ID",
            "MULTIPAY_SEPORDEH_CALLBACK_URL",
        ];
        for missing in names {
            let vars: Vec<(String, String)> = vars(None)
                .into_iter()
                .filter(|(name, _)| name != missing)
                .collect();
            with_env(vars, || async {
                let error = Sepordeh::new(
                    laravel::config().section::<SepordehConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config, "{missing}");
                assert!(error.message().contains(missing), "{error}");
                assert_eq!(error.gateway(), Some("sepordeh"));
            })
            .await;
        }
        with_env(vars(Some("fast")), || async {
            let error = Sepordeh::new(
                laravel::config().section::<SepordehConfig>().clone(),
                &settings(),
            )
            .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Config);
            assert!(
                error.message().contains("MULTIPAY_SEPORDEH_MODE"),
                "{error}"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn debug_never_shows_the_merchant_code() {
        with_env(vars(None), || async {
            let debug = format!("{:?}", driver().await);
            assert!(!debug.contains("merchant-1"));
            assert!(debug.contains("direct: false"));
        })
        .await;
    }
}
