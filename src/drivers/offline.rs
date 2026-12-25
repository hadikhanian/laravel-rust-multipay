//! A gateway for money the buyer sends outside the application, by a card-to-card transfer.
//!
//! It does what Shetabit Multipay's `offline` driver does: the page tells the buyer which account
//! to send money to, and the buyer posts back to say the money was sent.

use std::fmt;
use std::sync::Arc;

use serde_json::Value;

use crate::config::OfflineConfig;
use crate::drivers::support;
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::gateway::{BoxFuture, Capability, Driver};
use crate::http;
use crate::money::Money;
use crate::types::{Callback, Invoice, PaymentAction, PurchaseResult, Receipt, VerifyRequest};

const CAPABILITIES: &[Capability] = &[Capability::Purchase, Capability::Verify];

/// What the buyer sees when they give up.
pub const CANCELLED_MESSAGE: &str = "تراکنش توسط خریدار لغو شده است.";

/// What the buyer sees when an earlier order of theirs is still open.
pub const PENDING_ORDER_MESSAGE: &str = "کاربر گرامی، تا زمانی که وضعیت سفارش قبلی شما مشخص نشود قادر به ثبت سفارش جدید از طریق این روش پرداخت نمی باشید.";

/// The gateway for money sent by a card-to-card transfer.
pub struct Offline {
    page: OfflineConfig,
    callback: String,
    pending_order: Option<Arc<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>>,
}

impl Offline {
    /// Build the driver from the application's settings.
    ///
    /// # Errors
    ///
    /// Fails when the gateway has no address to return the buyer to.
    pub fn new() -> Result<Self> {
        let page = laravel::config().section::<OfflineConfig>().clone();
        let callback = page.callback_url()?.to_owned();

        Ok(Self {
            page,
            callback,
            pending_order: None,
        })
    }

    /// Refuse a new payment while `check` says the buyer has an earlier order that's still open.
    #[must_use]
    pub fn refuse_while(
        mut self,
        check: impl Fn() -> BoxFuture<'static, bool> + Send + Sync + 'static,
    ) -> Self {
        self.pending_order = Some(Arc::new(check));

        self
    }

    /// The page that tells the buyer where to send the money.
    fn form(&self, invoice: &Invoice, total: Money, transaction_id: &str) -> Result<PaymentAction> {
        let callback = invoice.callback_url.as_deref().unwrap_or(&self.callback);
        let order = support::detail(invoice, &["orderId"])
            .and_then(support::text)
            .map(|text| text.into_owned())
            .unwrap_or_default();
        let mut fields = vec![
            ("orderId".to_owned(), order),
            ("price".to_owned(), format_price(total)),
            ("title".to_owned(), self.page.title.clone()),
            ("description".to_owned(), self.page.description.clone()),
        ];
        if let Some(card) = &self.page.card_data {
            fields.push(("card_data".to_owned(), card.clone()));
        }
        if let Some(mobile) = &self.page.mobile {
            fields.push(("mobile".to_owned(), mobile.clone()));
        }
        fields.extend([
            ("orderLabel".to_owned(), self.page.order_label.clone()),
            ("amountLabel".to_owned(), self.page.amount_label.clone()),
            ("payButton".to_owned(), self.page.pay_button.clone()),
            ("cancelButton".to_owned(), self.page.cancel_button.clone()),
        ]);

        Ok(PaymentAction::PostForm {
            url: http::url_with_query(callback, &[("transactionId", transaction_id)])?,
            fields,
            cancel_url: Some(http::url_with_query(
                callback,
                &[("transactionId", transaction_id), ("cancel", "true")],
            )?),
        })
    }
}

impl Driver for Offline {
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
            let mismatch = |reason: &str| {
                Error::validation(
                    Stage::Callback,
                    format!("the callback {reason}, so it doesn't confirm this payment"),
                )
                .with_gateway(Self::NAME)
                .with_transaction_id(&request.transaction_id)
            };

            match self.extract_transaction_id(&request.callback) {
                Ok(id) if id == request.transaction_id => {}
                Ok(_) => return Err(mismatch("names another payment")),
                Err(_) => return Err(mismatch("names no payment")),
            }
            if let Some(pending) = &self.pending_order
                && pending().await
            {
                return Err(
                    Error::new(ErrorKind::Refused, Stage::Verify, PENDING_ORDER_MESSAGE)
                        .with_provider_code("1")
                        .with_gateway(Self::NAME)
                        .with_transaction_id(&request.transaction_id),
                );
            }

            let mut receipt = Receipt::new(&request.transaction_id);

            receipt.reference_id = Some(request.transaction_id.clone());
            receipt.amount = request.expected_amount()?;
            receipt.details.insert(
                "transactionId".to_owned(),
                Value::from(request.transaction_id.as_str()),
            );

            Ok(receipt)
        })
    }
}

impl Offline {
    /// The gateway's name, as configuration spells it.
    const NAME: &'static str = "offline";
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

/// A seven-digit payment id, as the PHP driver draws one.
fn random_id() -> Result<String> {
    getrandom::u64()
        .map(|draw| (1_000_000 + draw % 9_000_000).to_string())
        .map_err(|_| {
            Error::new(
                ErrorKind::Transient,
                Stage::Purchase,
                "the system's random numbers weren't available",
            )
            .with_gateway(Offline::NAME)
        })
}

impl fmt::Debug for Offline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Offline")
            .field("title", &self.page.title)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::testing::with_env;
    use crate::money::Currency;

    fn confirm() -> VerifyRequest {
        VerifyRequest::new("1234567", Callback::from_query("transactionId=1234567"))
            .expect(Money::from_minor(1_000, Currency::Irr))
    }

    #[tokio::test]
    async fn a_buyer_with_an_earlier_open_order_is_refused_until_it_closes() {
        with_env(
            vec![
                (
                    "MULTIPAY_OFFLINE_CALLBACK_URL",
                    "https://shop.test/callback",
                ),
                ("MULTIPAY_OFFLINE_CARD_DATA", "5022 1234"),
                ("MULTIPAY_OFFLINE_MOBILE", "09128000984"),
            ],
            || async {
                let refused = Offline::new()
                    .unwrap()
                    .refuse_while(|| Box::pin(async { true }))
                    .verify(&confirm())
                    .await
                    .unwrap_err();

                assert_eq!(refused.kind(), ErrorKind::Refused);
                assert_eq!(refused.provider_code(), Some("1"));
                assert_eq!(
                    refused.message(),
                    "کاربر گرامی، تا زمانی که وضعیت سفارش قبلی شما مشخص نشود قادر به ثبت سفارش جدید از طریق این روش پرداخت نمی باشید."
                );
                assert_eq!(refused.message(), PENDING_ORDER_MESSAGE);
                assert_eq!(refused.gateway(), Some("offline"));

                let offline = Offline::new()
                    .unwrap()
                    .refuse_while(|| Box::pin(async { false }));
                let receipt = Driver::verify(&offline, &confirm()).await.unwrap();
                let purchase = Driver::purchase(
                    &offline,
                    &Invoice::new().amount(Money::from_minor(1_000, Currency::Irr)),
                )
                .await
                .unwrap();
                let PaymentAction::PostForm { fields, .. } = purchase.action else {
                    panic!("the offline gateway posts a form")
                };

                assert_eq!(receipt.amount.unwrap().minor(), 1_000);
                assert_eq!(
                    receipt.get_detail("transactionId"),
                    Some(&Value::from("1234567"))
                );
                assert_eq!(fields[0], ("orderId".to_owned(), String::new()));
                assert_eq!(fields[1], ("price".to_owned(), "1,000".to_owned()));
                assert_eq!(fields[4], ("card_data".to_owned(), "5022 1234".to_owned()));
                assert_eq!(fields[5], ("mobile".to_owned(), "09128000984".to_owned()));
                assert_eq!(
                    fields[6],
                    (
                        "orderLabel".to_owned(),
                        "شناسه سبد خرید".to_owned()
                    )
                );
                assert_eq!(fields.len(), 10);

                for callback in [
                    Callback::from_query("transactionId=1234567&cancel=true"),
                    Callback::from_query("transactionId=7654321&cancel=true"),
                    Callback::from_query("cancel=true"),
                ] {
                    let cancelled = Driver::verify(
                        &offline,
                        &VerifyRequest::new("1234567", callback),
                    )
                    .await
                    .unwrap_err();

                    assert!(cancelled.is_user_cancelled());
                }
            },
        )
        .await;
    }

    #[tokio::test]
    async fn a_purchase_form_groups_the_price_and_reads_the_order_id_as_text() {
        with_env(
            vec![(
                "MULTIPAY_OFFLINE_CALLBACK_URL",
                "https://shop.test/callback",
            )],
            || async {
                let offline = Offline::new().unwrap();
                let purchase = Driver::purchase(
                    &offline,
                    &Invoice::new()
                        .amount(Money::from_minor(12_500, Currency::Irt))
                        .detail("orderId", "ORD-7"),
                )
                .await
                .unwrap();
                let PaymentAction::PostForm { fields, .. } = purchase.action else {
                    panic!("the offline gateway posts a form")
                };

                assert_eq!(fields[0], ("orderId".to_owned(), "ORD-7".to_owned()));
                assert_eq!(fields[1], ("price".to_owned(), "12,500".to_owned()));
                assert_eq!(
                    fields.len(),
                    8,
                    "no card or mobile is set, so neither is posted"
                );

                let failed =
                    Driver::purchase(&offline, &Invoice::new().detail("failedPurchase", 42))
                        .await
                        .unwrap_err();

                assert_eq!(failed.kind(), ErrorKind::Refused);
                assert_eq!(failed.stage(), Stage::Purchase);
                assert_eq!(failed.message(), "42");
            },
        )
        .await;
    }
}
