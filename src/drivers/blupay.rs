//! The `blupay` gateway: SEP's neo-pg fast-payment service.
//!
//! It shares the [`sep`](super::Sep) flow and settings. The one difference is where the buyer is
//! sent to pay: the token answer's `X-IPG-Url` header, which the OnlinePG address replaces when
//! the answer carries none.

use std::fmt;

use crate::config::{SepConfig, Settings};
use crate::drivers::sep::{OnlinePg, PayUrl};
use crate::error::Result;
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::types::{Callback, Invoice, PurchaseResult, Receipt, VerifyRequest};

/// The `blupay` gateway.
pub struct BluPay(OnlinePg);

impl BluPay {
    /// The gateway's name, as configuration spells it.
    pub const NAME: &'static str = "blupay";

    /// Build the driver from the gateway's settings and the application's.
    ///
    /// # Errors
    ///
    /// Fails with an [`ErrorKind::Config`](crate::ErrorKind::Config) error when the terminal id is unset.
    pub fn new(config: SepConfig, settings: &Settings) -> Result<Self> {
        OnlinePg::new(Self::NAME, config, settings, PayUrl::FromHeader).map(Self)
    }
}

impl Driver for BluPay {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        super::sep::CAPABILITIES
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

impl fmt::Debug for BluPay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BluPay")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::testing::{settings, with_env};
    use crate::error::ErrorKind;
    use crate::money::{Currency, Money};
    use crate::types::PaymentAction;
    use laravel::http::client;

    const ENV: &[(&str, &str)] = &[
        ("MULTIPAY_SEP_TERMINAL_ID", "11223344"),
        ("MULTIPAY_SEP_CALLBACK_URL", "https://shop.test/callback"),
    ];

    fn invoice() -> Invoice {
        Invoice::new().amount(Money::from_minor(12_500, Currency::Irr))
    }

    async fn blupay() -> BluPay {
        BluPay::new(
            laravel::config().section::<SepConfig>().clone(),
            &settings(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn the_payment_page_comes_from_the_token_answer() {
        with_env(ENV.to_vec(), || async {
            let _http = client::fake().with(
                "sep.shaparak.ir/onlinepg/*",
                client::response()
                    .header("X-IPG-Url", " https://neo-pg.sep.ir/pay ")
                    .json(serde_json::json!({ "status": 1, "token": "T1" })),
            );
            let purchase = Driver::purchase(&blupay().await, &invoice()).await.unwrap();

            assert_eq!(purchase.transaction_id, "T1");
            assert_eq!(
                purchase.action,
                PaymentAction::PostForm {
                    url: "https://neo-pg.sep.ir/pay".to_owned(),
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
    async fn a_token_answer_without_the_header_falls_back_to_the_onlinepg_page() {
        with_env(ENV.to_vec(), || async {
            for answer in [
                client::response().json(serde_json::json!({ "status": 1, "token": "T1" })),
                client::response()
                    .header("X-IPG-Url", "")
                    .json(serde_json::json!({ "status": 1, "token": "T1" })),
            ] {
                let _http = client::fake().with("sep.shaparak.ir/onlinepg/*", answer);
                let purchase = Driver::purchase(&blupay().await, &invoice()).await.unwrap();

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
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_header_that_isnt_a_web_address_is_never_followed() {
        for url in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "neo-pg.sep.ir/pay",
        ] {
            with_env(ENV.to_vec(), || async {
                let _http = client::fake().with(
                    "sep.shaparak.ir/onlinepg/*",
                    client::response()
                        .header("X-IPG-Url", url)
                        .json(serde_json::json!({ "status": 1, "token": "T1" })),
                );
                let error = Driver::purchase(&blupay().await, &invoice())
                    .await
                    .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Validation, "{url}");
                assert_eq!(error.gateway(), Some("blupay"));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn verify_and_errors_run_under_the_blupay_name() {
        with_env(ENV.to_vec(), || async {
            let _http = client::fake().with(
                "sep.shaparak.ir/verifyTxnRandomSessionkey/*",
                client::response().json(serde_json::json!({
                    "ResultCode": -2,
                })),
            );
            let request =
                VerifyRequest::new("T1", Callback::from_query("?token=T1&Status=2&RefNum=77"));
            let error = Driver::verify(&blupay().await, &request).await.unwrap_err();

            assert_eq!(error.kind(), ErrorKind::AlreadyVerified);
            assert_eq!(error.gateway(), Some("blupay"));
            assert_eq!(error.transaction_id(), Some("T1"));

            let _http = client::fake().with(
                "sep.shaparak.ir/onlinepg/*",
                client::response().json(serde_json::json!({ "status": 0, "errorCode": 12 })),
            );
            let error = Driver::purchase(&blupay().await, &invoice())
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Refused);
            assert_eq!(error.provider_code(), Some("13"));
            assert_eq!(error.gateway(), Some("blupay"));
            assert!(!format!("{:?}", blupay().await).contains("11223344"));
        })
        .await;

        with_env(
            vec![("MULTIPAY_SEP_CALLBACK_URL", "https://shop.test/callback")],
            || async {
                let error = BluPay::new(
                    laravel::config().section::<SepConfig>().clone(),
                    &settings(),
                )
                .unwrap_err();

                assert_eq!(error.kind(), ErrorKind::Config);
                assert!(error.message().contains("MULTIPAY_SEP_TERMINAL_ID"));
                assert_eq!(error.gateway(), Some("blupay"));
            },
        )
        .await;
    }
}
