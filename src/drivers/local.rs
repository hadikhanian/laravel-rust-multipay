//! A gateway that pays without money, for checking an application's payment flow.
//!
//! It does what Shetabit Multipay's `local` driver does: the buyer's browser posts back to the
//! application's callback address, once to pay and once to give up.

use std::fmt;

use serde_json::Value;

use crate::config::{LocalConfig, Settings};
use crate::drivers::support;
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::money::Money;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// What the buyer sees when they give up.
pub const CANCELLED_MESSAGE: &str = "تراکنش توسط خریدار لغو شده است.";

/// The gateway that pays without money.
pub struct Local {
    page: LocalConfig,
    callback: String,
}

impl Local {
    /// The gateway's name, as configuration spells it.
    const NAME: &'static str = "local";

    /// Build the driver from the application's settings.
    ///
    /// # Errors
    ///
    /// Fails when the application runs in production and hasn't allowed this gateway, or when
    /// the gateway has no address to return the buyer to.
    pub fn from_settings(settings: &Settings) -> Result<Self> {
        if settings.is_production() && !settings.allow_local_in_production {
            return Err(Error::new(
                ErrorKind::ProductionGuard,
                Stage::Config,
                "the `local` gateway pays without money, so it doesn't run in production; \
                 set `MULTIPAY_ALLOW_LOCAL_IN_PRODUCTION=true` to allow it",
            )
            .with_gateway(Self::NAME));
        }

        let page = laravel::config().section::<LocalConfig>().clone();
        let callback = page.callback_url()?.to_owned();

        Ok(Self { page, callback })
    }

    /// The page the buyer pays on, which posts back to the callback address.
    fn form(&self, invoice: &Invoice, total: Money, transaction_id: &str) -> Result<PaymentAction> {
        let callback = invoice.callback_url.as_deref().unwrap_or(&self.callback);
        let order = support::detail(invoice, &["orderId"])
            .and_then(support::text)
            .map(|text| text.into_owned())
            .unwrap_or_default();

        Ok(PaymentAction::PostForm {
            url: http::url_with_query(callback, &[("transactionId", transaction_id)])?,
            fields: vec![
                ("orderId".to_owned(), order),
                ("price".to_owned(), format_price(total)),
                ("title".to_owned(), self.page.title.clone()),
                ("description".to_owned(), self.page.description.clone()),
                ("orderLabel".to_owned(), self.page.order_label.clone()),
                ("amountLabel".to_owned(), self.page.amount_label.clone()),
                ("payButton".to_owned(), self.page.pay_button.clone()),
                ("cancelButton".to_owned(), self.page.cancel_button.clone()),
            ],
            cancel_url: Some(http::url_with_query(
                callback,
                &[("transactionId", transaction_id), ("cancel", "true")],
            )?),
        })
    }

    /// Confirm that the callback names the payment being confirmed.
    fn belongs(&self, request: &VerifyRequest) -> Result<()> {
        match self.extract_transaction_id(&request.callback) {
            Ok(id) if id == request.transaction_id => Ok(()),
            Ok(_) => Err(self.callback_mismatch(request, "names another payment")),
            Err(_) => Err(self.callback_mismatch(request, "names no payment")),
        }
    }
}

impl Driver for Local {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn extract_transaction_id(&self, callback: &Callback) -> Result<String> {
        callback
            .get("transactionId")
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::validation(Stage::Callback, "the callback names no `transactionId`")
                    .with_gateway(Self::NAME)
            })
    }

    fn purchase<'a>(&'a self, invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            if let Some(message) = failed_purchase(invoice) {
                return Err(Error::new(
                    ErrorKind::Refused,
                    Stage::Purchase,
                    http::summarize(&message),
                )
                .with_gateway(Self::NAME));
            }
            let total = invoice.check()?;

            let transaction_id = match &invoice.transaction_id {
                Some(id) => id.clone(),
                None => random_id()?,
            };

            Ok(PurchaseResult {
                transaction_id: transaction_id.clone(),
                action: self.form(invoice, total, &transaction_id)?,
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            if request.callback.flagged("cancel") {
                return Err(
                    Error::new(ErrorKind::UserCancelled, Stage::Verify, CANCELLED_MESSAGE)
                        .with_gateway(Self::NAME)
                        .with_transaction_id(&request.transaction_id),
                );
            }
            self.belongs(request)?;

            let mut receipt = Receipt::new(&request.transaction_id);

            receipt.reference_id = Some(request.transaction_id.clone());
            receipt.amount = request.expected_amount()?;
            receipt.details.insert(
                "referenceNo".to_owned(),
                Value::from(request.transaction_id.as_str()),
            );
            let detail = |name: &str| {
                request
                    .invoice
                    .as_ref()
                    .and_then(|invoice| invoice.get_detail(name))
                    .filter(|value| !value.is_null())
                    .cloned()
            };
            let order_id = match detail("orderId") {
                Some(value) => value,
                None => Value::from(random_number(1_111, 9_999, Stage::Verify)?),
            };
            let trace_no = match detail("traceNo") {
                Some(value) => value,
                None => Value::from(random_number(11_111, 99_999, Stage::Verify)?),
            };
            let card_no = match detail("cartNo") {
                Some(value) => value,
                None => Value::from(random_number(1_111, 9_999, Stage::Verify)?),
            };

            receipt.details.insert("orderId".to_owned(), order_id);
            receipt.details.insert("traceNo".to_owned(), trace_no);
            receipt.details.insert("cardNo".to_owned(), card_no);

            Ok(receipt)
        })
    }
}

impl Local {
    /// Confirm that a callback's payload names the payment being confirmed.
    fn callback_mismatch(&self, request: &VerifyRequest, reason: &str) -> Error {
        Error::validation(
            Stage::Callback,
            format!("the callback {reason}, so it doesn't confirm this payment"),
        )
        .with_gateway(Self::NAME)
        .with_transaction_id(&request.transaction_id)
    }
}

/// The message an invoice asks the purchase to fail with, as PHP's truthy `failedPurchase`.
fn failed_purchase(invoice: &Invoice) -> Option<String> {
    let value = invoice.get_detail("failedPurchase")?;
    let truthy = match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_i64().map_or_else(
            || {
                number
                    .to_string()
                    .chars()
                    .any(|digit| matches!(digit, '1'..='9'))
            },
            |number| number != 0,
        ),
        Value::String(text) => !text.is_empty() && text != "0",
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    };

    truthy.then(|| {
        support::text(value).map_or_else(
            || String::from("the invoice asks the purchase to fail"),
            |text| text.into_owned(),
        )
    })
}

/// The amount in the page's major units, grouped as PHP's `number_format` writes it.
fn format_price(amount: Money) -> String {
    let text = amount.to_decimal_string();
    let (sign, digits) = match text.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", text.as_str()),
    };
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    let mut grouped = String::with_capacity(whole.len() + whole.len() / 3);

    for (index, digit) in whole.chars().enumerate() {
        if index > 0 && (whole.len() - index) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    if fraction.is_empty() {
        format!("{sign}{grouped}")
    } else {
        format!("{sign}{grouped}.{fraction}")
    }
}

/// A number the PHP driver draws for a receipt detail when the invoice names none.
fn random_number(low: u64, high: u64, stage: Stage) -> Result<u64> {
    getrandom::u64()
        .map(|draw| low + draw % (high - low + 1))
        .map_err(|_| {
            Error::new(
                ErrorKind::Transient,
                stage,
                "the system's random numbers weren't available",
            )
            .with_gateway(Local::NAME)
        })
}

/// A seven-digit payment id, as the PHP driver draws one.
fn random_id() -> Result<String> {
    random_number(1_000_000, 9_999_999, Stage::Purchase).map(|draw| draw.to_string())
}

impl fmt::Debug for Local {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Local")
            .field("title", &self.page.title)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Settings;
    use crate::drivers::testing::with_env;
    use crate::error::ErrorKind;
    use crate::money::{Currency, Money};
    use crate::types::{Callback, Invoice, PaymentAction, VerifyRequest};

    fn invoice() -> Invoice {
        Invoice::new()
            .amount(Money::from_minor(12_500, Currency::Irr))
            .detail("orderId", serde_json::json!(41))
    }

    fn callback(cancel: bool, transaction_id: &str) -> Callback {
        if cancel {
            Callback::from_pairs([("transactionId", transaction_id), ("cancel", "true")])
        } else {
            Callback::from_pairs([("transactionId", transaction_id)])
        }
    }

    async fn local() -> Local {
        let settings = laravel::config().section::<Settings>().clone();

        Local::from_settings(&settings).unwrap()
    }

    #[tokio::test]
    async fn a_purchase_posts_back_to_the_callback_address() {
        with_env(
            vec![
                ("APP_ENV", "testing"),
                ("MULTIPAY_LOCAL_CALLBACK_URL", "https://shop.test/callback"),
            ],
            || async {
                let local = local().await;
                let invoice = invoice().transaction_id("1234567");
                let purchase = Driver::purchase(&local, &invoice).await.unwrap();
                let PaymentAction::PostForm {
                    url,
                    fields,
                    cancel_url,
                } = purchase.action
                else {
                    panic!("the local gateway posts a form")
                };

                assert_eq!(purchase.transaction_id, "1234567");
                assert_eq!(url, "https://shop.test/callback?transactionId=1234567");
                assert_eq!(
                    cancel_url.as_deref(),
                    Some("https://shop.test/callback?transactionId=1234567&cancel=true")
                );
                assert_eq!(fields[0], ("orderId".to_owned(), "41".to_owned()));
                assert_eq!(fields[1], ("price".to_owned(), "12,500".to_owned()));
            },
        )
        .await;
    }

    #[tokio::test]
    async fn a_purchase_form_groups_the_price_and_leaves_an_absent_order_empty() {
        with_env(
            vec![
                ("APP_ENV", "testing"),
                ("MULTIPAY_LOCAL_CALLBACK_URL", "https://shop.test/callback"),
            ],
            || async {
                let local = local().await;
                let named = Driver::purchase(
                    &local,
                    &Invoice::new()
                        .amount(Money::from_minor(1_250_000, Currency::Irr))
                        .detail("orderId", "ORD-7"),
                )
                .await
                .unwrap();
                let unnamed = Driver::purchase(
                    &local,
                    &Invoice::new().amount(Money::from_minor(1_000, Currency::Irt)),
                )
                .await
                .unwrap();
                let PaymentAction::PostForm { fields, .. } = named.action else {
                    panic!("the local gateway posts a form")
                };
                let PaymentAction::PostForm {
                    fields: unnamed_fields,
                    ..
                } = unnamed.action
                else {
                    panic!("the local gateway posts a form")
                };

                assert_eq!(fields[0], ("orderId".to_owned(), "ORD-7".to_owned()));
                assert_eq!(fields[1], ("price".to_owned(), "1,250,000".to_owned()));
                assert_eq!(unnamed_fields[0], ("orderId".to_owned(), String::new()));
                assert_eq!(unnamed_fields[1], ("price".to_owned(), "1,000".to_owned()));
            },
        )
        .await;
    }

    #[tokio::test]
    async fn a_purchase_without_an_id_draws_a_seven_digit_one() {
        with_env(
            vec![
                ("APP_ENV", "testing"),
                ("MULTIPAY_LOCAL_CALLBACK_URL", "https://shop.test/callback"),
            ],
            || async {
                let local = local().await;

                for _ in 0..20 {
                    let purchase = Driver::purchase(&local, &invoice()).await.unwrap();

                    assert!(
                        (1_000_000..10_000_000)
                            .contains(&purchase.transaction_id.parse::<u32>().unwrap()),
                        "{}",
                        purchase.transaction_id
                    );
                }
            },
        )
        .await;
    }

    #[tokio::test]
    async fn a_cancelled_payment_and_a_forged_callback_are_told_apart() {
        with_env(
            vec![
                ("APP_ENV", "testing"),
                ("MULTIPAY_LOCAL_CALLBACK_URL", "https://shop.test/callback"),
            ],
            || async {
                let local = local().await;

                let cancelled = Driver::verify(
                    &local,
                    &VerifyRequest::new("1234567", callback(true, "1234567")),
                )
                .await
                .unwrap_err();
                assert!(cancelled.is_user_cancelled());
                assert_eq!(cancelled.message(), CANCELLED_MESSAGE);

                for other in [callback(false, "7654321"), Callback::new()] {
                    let forged = Driver::verify(&local, &VerifyRequest::new("1234567", other))
                        .await
                        .unwrap_err();

                    assert_eq!(forged.kind(), ErrorKind::Validation);
                    assert_eq!(forged.stage(), Stage::Callback);
                }

                for other in [callback(true, "7654321"), callback(true, "")] {
                    let shown = format!("{other:?}");
                    let cancelled = Driver::verify(&local, &VerifyRequest::new("1234567", other))
                        .await
                        .unwrap_err();

                    assert!(cancelled.is_user_cancelled(), "{shown}");
                }

                let receipt = Driver::verify(
                    &local,
                    &VerifyRequest::new("1234567", callback(false, "1234567"))
                        .with_invoice(invoice()),
                )
                .await
                .unwrap();

                assert_eq!(receipt.reference_id.as_deref(), Some("1234567"));
                assert_eq!(receipt.amount.unwrap().minor(), 12_500);
                assert_eq!(
                    receipt.get_detail("referenceNo"),
                    Some(&serde_json::json!("1234567"))
                );
                assert_eq!(receipt.get_detail("orderId"), Some(&serde_json::json!(41)));
            },
        )
        .await;
    }

    #[tokio::test]
    async fn a_receipt_fills_the_details_php_draws_and_reads_cart_no_from_the_invoice() {
        with_env(
            vec![
                ("APP_ENV", "testing"),
                ("MULTIPAY_LOCAL_CALLBACK_URL", "https://shop.test/callback"),
            ],
            || async {
                let local = local().await;
                let bare = Driver::verify(
                    &local,
                    &VerifyRequest::new("1234567", callback(false, "1234567")),
                )
                .await
                .unwrap();
                let drawn = |name: &str, low: i64, high: i64| {
                    let number = bare
                        .get_detail(name)
                        .and_then(serde_json::Value::as_i64)
                        .unwrap_or_else(|| panic!("{name} isn't a number: {bare:?}"));

                    assert!((low..=high).contains(&number), "{name}={number}");
                };
                drawn("orderId", 1_111, 9_999);
                drawn("traceNo", 11_111, 99_999);
                drawn("cardNo", 1_111, 9_999);
                assert_eq!(bare.details.len(), 4);
                assert_eq!(
                    bare.get_detail("referenceNo"),
                    Some(&serde_json::json!("1234567"))
                );

                let named = invoice()
                    .detail("traceNo", serde_json::json!(7))
                    .detail("cartNo", "5022 1234")
                    .detail("mobile", "09128000984");
                let receipt = Driver::verify(
                    &local,
                    &VerifyRequest::new("1234567", callback(false, "1234567")).with_invoice(named),
                )
                .await
                .unwrap();

                assert_eq!(receipt.get_detail("orderId"), Some(&serde_json::json!(41)));
                assert_eq!(receipt.get_detail("traceNo"), Some(&serde_json::json!(7)));
                assert_eq!(
                    receipt.get_detail("cardNo"),
                    Some(&serde_json::json!("5022 1234"))
                );
                assert!(receipt.get_detail("mobile").is_none());
                assert_eq!(receipt.details.len(), 4);
            },
        )
        .await;
    }

    #[tokio::test]
    async fn a_failed_purchase_and_an_unpayable_invoice_are_refused() {
        with_env(
            vec![
                ("APP_ENV", "testing"),
                ("MULTIPAY_LOCAL_CALLBACK_URL", "https://shop.test/callback"),
            ],
            || async {
                let local = local().await;
                let refused = Driver::purchase(
                    &local,
                    &Invoice::new()
                        .amount(Money::from_minor(1, Currency::Irr))
                        .detail("failedPurchase", "card 5022291044561569 was declined"),
                )
                .await
                .unwrap_err();
                let empty = Driver::purchase(&local, &Invoice::new()).await.unwrap_err();
                let unpayable =
                    Driver::purchase(&local, &Invoice::new().detail("failedPurchase", true))
                        .await
                        .unwrap_err();
                let zero = Driver::purchase(
                    &local,
                    &Invoice::new()
                        .amount(Money::from_minor(1, Currency::Irr))
                        .detail("failedPurchase", "0"),
                )
                .await
                .unwrap();

                assert_eq!(refused.kind(), ErrorKind::Refused);
                assert_eq!(refused.message(), "card 502229…1569 was declined");
                assert_eq!(empty.kind(), ErrorKind::Validation);
                assert_eq!(empty.stage(), Stage::Purchase);
                assert_eq!(unpayable.kind(), ErrorKind::Refused);
                assert_eq!(unpayable.stage(), Stage::Purchase);
                assert_eq!(zero.transaction_id.len(), 7);
            },
        )
        .await;
    }

    #[tokio::test]
    async fn the_gateway_is_blocked_in_production_unless_the_application_allows_it() {
        let vars = |allow: &str| {
            vec![
                (
                    "MULTIPAY_LOCAL_CALLBACK_URL".to_owned(),
                    "https://shop.test/callback".to_owned(),
                ),
                (
                    "MULTIPAY_ALLOW_LOCAL_IN_PRODUCTION".to_owned(),
                    allow.to_owned(),
                ),
            ]
        };

        with_env(vars("false"), || async {
            let settings = laravel::config().section::<Settings>().clone();
            let error = Local::from_settings(&settings).unwrap_err();

            assert_eq!(error.kind(), ErrorKind::ProductionGuard);
            assert_eq!(error.gateway(), Some("local"));
        })
        .await;

        with_env(vars("true"), || async {
            assert!(Local::from_settings(&laravel::config().section::<Settings>().clone()).is_ok());
        })
        .await;
    }
}
