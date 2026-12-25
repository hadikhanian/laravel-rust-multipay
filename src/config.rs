//! The package's settings, read from the environment and replaceable in code.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::LazyLock;

use laravel::config::Section;
use laravel::config::app::Environment;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, Result};
#[cfg(any(
    feature = "iran-ipg",
    feature = "soap",
    feature = "iran-bnpl",
    feature = "iran-legacy",
    feature = "international"
))]
use crate::secret::Secret;

/// Fill in, over the application's settings, the ones a JSON config sets.
///
/// Every field is an `Option`: a field the JSON leaves out, or sets to `null`, keeps the value the
/// application's environment gave.
#[cfg(any(
    feature = "iran-ipg",
    feature = "soap",
    feature = "iran-bnpl",
    feature = "iran-legacy",
    feature = "international"
))]
macro_rules! overlaid {
    ($config:ident { $($field:ident),* $(,)? }) => {
        impl crate::config::Overlaid for $config {
            fn overlaid_with(mut self, from_json: &Self) -> Self {
                $(
                    if from_json.$field.is_some() {
                        self.$field = from_json.$field.clone();
                    }
                )*
                self
            }
        }
    };
}

/// A gateway's settings, which a JSON config changes over the application's.
#[cfg(any(
    feature = "iran-ipg",
    feature = "soap",
    feature = "iran-bnpl",
    feature = "iran-legacy",
    feature = "international"
))]
/// What a gateway's settings are: filled in over the application's, and readable from JSON.
pub(crate) trait JsonSettings: Overlaid + serde::de::DeserializeOwned {}
#[cfg_attr(
    not(any(
        feature = "iran-ipg",
        feature = "soap",
        feature = "iran-bnpl",
        feature = "iran-legacy",
        feature = "international"
    )),
    allow(dead_code)
)]
pub(crate) trait Overlaid: Sized {
    /// These settings with every field the other one sets.
    fn overlaid_with(self, from_json: &Self) -> Self;
}

#[cfg(any(
    feature = "iran-ipg",
    feature = "soap",
    feature = "iran-bnpl",
    feature = "iran-legacy",
    feature = "international"
))]
impl<T> JsonSettings for T where T: Overlaid + serde::de::DeserializeOwned {}

/// The gateways this crate ships a driver for, under the features the crate was built with.
pub static GATEWAYS: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
    #[allow(unused_mut)] // nothing is added without a gateway feature
    let mut gateways = vec!["local", "offline"];

    #[cfg(feature = "iran-ipg")]
    gateways.extend([
        "zarinpal",
        "sep",
        "blupay",
        "zibal",
        "vandar",
        "sadad",
        "sepehr",
        "pasargad",
        "irankish",
        "asanpardakht",
        "pna",
        "jibit",
        "payping",
        "paystar",
        "aqayepardakht",
        "bitpay",
        "fanavacard",
        "omidpay",
        "rayanpay",
        "toman",
    ]);
    #[cfg(feature = "iran-legacy")]
    gateways.extend([
        "atipay",
        "daracard",
        "digify",
        "etebarino",
        "gooyapay",
        "irandargah",
        "nextpay",
        "panapal",
        "parspal",
        "payfa",
        "poolam",
        "refah",
        "sepordeh",
        "shepa",
    ]);
    #[cfg(feature = "soap")]
    gateways.extend(["behpardakht", "parsian", "saman", "sizpay", "yekpay"]);
    #[cfg(feature = "iran-bnpl")]
    gateways.extend([
        "snapppay", "torobpay", "digipay", "daric", "tara", "vibe", "minipay", "nopay", "azki",
    ]);
    #[cfg(feature = "international")]
    gateways.extend([
        "adyen",
        "lemonsqueezy",
        "mollie",
        "nowpayments",
        "paddle",
        "paypal",
        "paytabs",
        "razorpay",
        "square",
        "stripe",
        "tap",
        "xendit",
    ]);
    gateways
});

/// Every setting the package reads.
///
/// Each field names its variable with [`#[env]`](macro@laravel::config::Section), so an
/// application changes a setting without code. To change one in code, replace the whole section
/// after the providers run:
///
/// ```no_run
/// laravel::Application::configure().with_config(|config, env| {
///     let mut multipay = laravel_multipay::Settings::from_env(env);
///     multipay.gateway = "offline".into();
///     config.set(multipay);
/// });
/// ```
///
/// A gateway's own settings, such as its merchant code, live in that gateway's own settings struct
/// (such as [`ZarinpalConfig`]), so a settings value this crate
/// serializes never holds a credential. For a payment that runs with other settings than the
/// application's, give the settings in JSON with a `gateways` map keyed by gateway name, whose
/// keys are the gateway's settings fields. A field it leaves out keeps the application's value:
#[derive(Clone, PartialEq, Section, Serialize, Deserialize)]
pub struct Settings {
    /// The gateway a payment uses when it doesn't name one.
    #[env("MULTIPAY_GATEWAY", default = "local")]
    pub gateway: String,
    /// How long one request to a gateway may take, in seconds.
    #[env("MULTIPAY_TIMEOUT", default = 15)]
    pub timeout_seconds: u64,
    /// How long an application keeps a payment between purchase and the gateway's answer, in
    /// seconds.
    #[env("MULTIPAY_TOKEN_TTL", default = 1800)]
    pub token_ttl_seconds: u64,
    /// How long a guard keeps a payment's idempotency, binding, verification and webhook records,
    /// in seconds.
    #[env("MULTIPAY_GUARD_TTL", default = 604800)]
    #[serde(default = "default_guard_ttl")]
    pub guard_ttl_seconds: u64,
    /// How long a guard's lock or in-flight purchase claim lasts, in seconds.
    #[env("MULTIPAY_LOCK_TTL", default = 60)]
    #[serde(default = "default_lock_ttl")]
    pub lock_ttl_seconds: u64,
    /// The environment the application runs in, as the framework reads it.
    #[env("APP_ENV", default = Environment::Production)]
    #[serde(with = "environment_name")]
    pub environment: Environment,
    /// Whether the `local` gateway, which pays without money, may run in production.
    #[env("MULTIPAY_ALLOW_LOCAL_IN_PRODUCTION", default = false)]
    pub allow_local_in_production: bool,
    /// Settings for gateways, keyed by name, which change the application's settings for that
    /// gateway field by field. Each value is an object whose keys are the gateway's settings
    /// fields, as [`crate::multipay::with_json_config`] reads them.
    #[serde(default)]
    pub gateways: BTreeMap<String, Value>,
}

impl Settings {
    /// The environment the application runs in.
    #[must_use]
    pub fn is_production(&self) -> bool {
        self.environment.is_production()
    }

    /// Refuse settings the package can't work with, when the application starts rather than in
    /// the middle of a payment.
    ///
    /// # Errors
    ///
    /// Returns an [`ErrorKind::Config`](crate::ErrorKind::Config) error naming the setting.
    pub fn check(&self) -> Result<()> {
        if !GATEWAYS.contains(&self.gateway.as_str()) {
            return Err(invalid(format!(
                "`{}` isn't a gateway this crate ships; pick one of {}",
                self.gateway,
                GATEWAYS.join(", ")
            )));
        }
        if self.timeout_seconds == 0 {
            return Err(invalid("a gateway request needs a timeout".into()));
        }
        if self.token_ttl_seconds <= crate::token::EXPIRY_SKEW.as_secs() {
            return Err(invalid(format!(
                "a payment needs longer than {} seconds between purchase and the gateway's answer",
                crate::token::EXPIRY_SKEW.as_secs()
            )));
        }
        if self.guard_ttl_seconds == 0 {
            return Err(invalid(
                "a payment guard needs to keep its records for longer than zero seconds".into(),
            ));
        }
        if self.lock_ttl_seconds == 0 {
            return Err(invalid(
                "a payment guard needs to hold its lock for longer than zero seconds".into(),
            ));
        }

        Ok(())
    }
}

fn default_guard_ttl() -> u64 {
    604_800
}

fn default_lock_ttl() -> u64 {
    60
}

/// The `local` gateway's settings, which fill the page the buyer pays on.
#[derive(Clone, PartialEq, Eq, Section)]
pub struct LocalConfig {
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_LOCAL_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// The payment page's title.
    #[env("MULTIPAY_LOCAL_TITLE", default = "درگاه پرداخت تست")]
    pub title: String,
    /// The payment page's description.
    #[env(
        "MULTIPAY_LOCAL_DESCRIPTION",
        default = "این درگاه صرفا برای تست صحت روند پرداخت و لغو پرداخت می‌باشد"
    )]
    pub description: String,
    /// The name of the field that shows the order's id.
    #[env("MULTIPAY_LOCAL_ORDER_LABEL", default = "شماره سفارش")]
    pub order_label: String,
    /// The name of the field that shows the amount.
    #[env("MULTIPAY_LOCAL_AMOUNT_LABEL", default = "مبلغ قابل پرداخت")]
    pub amount_label: String,
    /// The text of the button that pays.
    #[env("MULTIPAY_LOCAL_PAY_BUTTON", default = "پرداخت موفق")]
    pub pay_button: String,
    /// The text of the button that gives up.
    #[env("MULTIPAY_LOCAL_CANCEL_BUTTON", default = "پرداخت ناموفق")]
    pub cancel_button: String,
}

impl LocalConfig {
    /// The address the gateway returns the buyer to.
    ///
    /// # Errors
    ///
    /// Fails when the address isn't set, isn't absolute, or isn't `http` or `https`.
    pub fn callback_url(&self) -> Result<&str> {
        checked_address(self.callback_url.as_deref(), "MULTIPAY_LOCAL_CALLBACK_URL")
    }
}

/// The `offline` gateway's settings, which tell the buyer where to send money.
#[derive(Clone, PartialEq, Eq, Section)]
pub struct OfflineConfig {
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_OFFLINE_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// The payment page's title.
    #[env("MULTIPAY_OFFLINE_TITLE", default = "درگاه کارت به کارت")]
    pub title: String,
    /// The payment page's description.
    #[env(
        "MULTIPAY_OFFLINE_DESCRIPTION",
        default = "لطفا مبلغ سفارش را کارت‌به‌کارت واریز کنید و رسید را ارسال نمایید."
    )]
    pub description: String,
    /// The account or card the buyer sends money to.
    #[env("MULTIPAY_OFFLINE_CARD_DATA")]
    pub card_data: Option<String>,
    /// The number or address the buyer sends the receipt to.
    #[env("MULTIPAY_OFFLINE_MOBILE")]
    pub mobile: Option<String>,
    /// The name of the field that shows the order's id.
    #[env("MULTIPAY_OFFLINE_ORDER_LABEL", default = "شناسه سبد خرید")]
    pub order_label: String,
    /// The name of the field that shows the amount.
    #[env("MULTIPAY_OFFLINE_AMOUNT_LABEL", default = "مبلغ قابل پرداخت")]
    pub amount_label: String,
    /// The text of the button that says the money was sent.
    #[env("MULTIPAY_OFFLINE_PAY_BUTTON", default = "پرداخت شد، ثبت سفارش")]
    pub pay_button: String,
    /// The text of the button that gives up.
    #[env("MULTIPAY_OFFLINE_CANCEL_BUTTON", default = "لغو کن")]
    pub cancel_button: String,
}

impl OfflineConfig {
    /// The address the gateway returns the buyer to.
    ///
    /// # Errors
    ///
    /// Fails when the address isn't set, isn't absolute, or isn't `http` or `https`.
    pub fn callback_url(&self) -> Result<&str> {
        checked_address(
            self.callback_url.as_deref(),
            "MULTIPAY_OFFLINE_CALLBACK_URL",
        )
    }
}

/// The `snapppay` gateway's settings.
#[cfg(feature = "iran-bnpl")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnappPayConfig {
    /// The account's username.
    #[env("MULTIPAY_SNAPPPAY_USERNAME")]
    pub username: Option<String>,
    /// The account's password.
    #[env("MULTIPAY_SNAPPPAY_PASSWORD")]
    pub password: Option<Secret>,
    /// The OAuth2 client's id.
    #[env("MULTIPAY_SNAPPPAY_CLIENT_ID")]
    pub client_id: Option<String>,
    /// The OAuth2 client's secret.
    #[env("MULTIPAY_SNAPPPAY_CLIENT_SECRET")]
    pub client_secret: Option<Secret>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_SNAPPPAY_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// The gateway API's address, when it isn't the one this crate ships with.
    #[env("MULTIPAY_SNAPPPAY_API_URL")]
    pub api_url: Option<String>,
}
#[cfg(feature = "iran-bnpl")]
overlaid!(SnappPayConfig {
    username,
    password,
    client_id,
    client_secret,
    callback_url,
    api_url
});
/// The `torobpay` gateway's settings.
#[cfg(feature = "iran-bnpl")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TorobPayConfig {
    /// The account's username.
    #[env("MULTIPAY_TOROBPAY_USERNAME")]
    pub username: Option<String>,
    /// The account's password.
    #[env("MULTIPAY_TOROBPAY_PASSWORD")]
    pub password: Option<Secret>,
    /// The OAuth2 client's id.
    #[env("MULTIPAY_TOROBPAY_CLIENT_ID")]
    pub client_id: Option<String>,
    /// The OAuth2 client's secret.
    #[env("MULTIPAY_TOROBPAY_CLIENT_SECRET")]
    pub client_secret: Option<Secret>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_TOROBPAY_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// The gateway API's address, when it isn't the one this crate ships with.
    #[env("MULTIPAY_TOROBPAY_API_URL")]
    pub api_url: Option<String>,
}
#[cfg(feature = "iran-bnpl")]
overlaid!(TorobPayConfig {
    username,
    password,
    client_id,
    client_secret,
    callback_url,
    api_url
});
/// The `digipay` gateway's settings.
#[cfg(feature = "iran-bnpl")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DigipayConfig {
    /// The account's username.
    #[env("MULTIPAY_DIGIPAY_USERNAME")]
    pub username: Option<String>,
    /// The account's password.
    #[env("MULTIPAY_DIGIPAY_PASSWORD")]
    pub password: Option<Secret>,
    /// The OAuth2 client's id.
    #[env("MULTIPAY_DIGIPAY_CLIENT_ID")]
    pub client_id: Option<String>,
    /// The OAuth2 client's secret.
    #[env("MULTIPAY_DIGIPAY_CLIENT_SECRET")]
    pub client_secret: Option<Secret>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_DIGIPAY_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// The ticket type a reversal, a refund, a delivery or a status request goes under (`type`),
    /// when an invoice or a callback names none: `0` for a card payment, `11` for the wallet,
    /// `5` for credit, `13` for buy-now-pay-later, `24` for a credit card. Unset means `11`.
    #[env("MULTIPAY_DIGIPAY_TICKET_TYPE")]
    pub ticket_type: Option<u64>,
}
#[cfg(feature = "iran-bnpl")]
overlaid!(DigipayConfig {
    username,
    password,
    client_id,
    client_secret,
    callback_url,
    ticket_type
});

/// The `daric` gateway's settings.
#[cfg(feature = "iran-bnpl")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaricConfig {
    /// The API key OmidBoom (Daric) issued.
    #[env("MULTIPAY_DARIC_API_KEY")]
    pub api_key: Option<Secret>,
    /// The account's username.
    #[env("MULTIPAY_DARIC_USERNAME")]
    pub username: Option<String>,
    /// The account's password.
    #[env("MULTIPAY_DARIC_PASSWORD")]
    pub password: Option<Secret>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_DARIC_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// The merchant's code for online sales, which every order names.
    #[env("MULTIPAY_DARIC_MERCHANT_CODE_ONLINE")]
    pub merchant_code_online: Option<String>,
    /// The group the merchant's sales are billed under.
    #[env("MULTIPAY_DARIC_MERCHANT_GROUP_ID")]
    pub merchant_group_id: Option<u64>,
    /// The province the sale is reported in, from the gateway's province table. Unset means
    /// Tehran (`8`).
    #[env("MULTIPAY_DARIC_PROVINCE_ID")]
    pub province_id: Option<u64>,
    /// The city the sale is reported in, when the gateway asks for one.
    #[env("MULTIPAY_DARIC_CITY")]
    pub city: Option<String>,
    /// The wallet whose balance [`balance`](crate::Driver::balance) is read, and the wallet an
    /// invoice with no `walletCode` detail is charged.
    #[env("MULTIPAY_DARIC_WALLET_CODE")]
    pub wallet_code: Option<String>,
    /// The mobile number the configured wallet belongs to, in local form such as `09121234567`.
    #[env("MULTIPAY_DARIC_MOBILE")]
    pub mobile: Option<String>,
}
#[cfg(feature = "iran-bnpl")]
overlaid!(DaricConfig {
    api_key,
    username,
    password,
    callback_url,
    merchant_code_online,
    merchant_group_id,
    province_id,
    city,
    wallet_code,
    mobile
});

/// The `tara` gateway's settings.
#[cfg(feature = "iran-bnpl")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaraConfig {
    /// The account's username.
    #[env("MULTIPAY_TARA_USERNAME")]
    pub username: Option<String>,
    /// The account's password.
    #[env("MULTIPAY_TARA_PASSWORD")]
    pub password: Option<Secret>,
    /// The id of the service the payment is billed under, when an invoice names none.
    #[env("MULTIPAY_TARA_SERVICE_ID")]
    pub service_id: Option<u64>,
    /// The group the invoice's lines are billed under, when the lines name none.
    #[env("MULTIPAY_TARA_GROUP")]
    pub group: Option<String>,
    /// The title of that group.
    #[env("MULTIPAY_TARA_GROUP_TITLE")]
    pub group_title: Option<String>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_TARA_CALLBACK_URL")]
    pub callback_url: Option<String>,
}
#[cfg(feature = "iran-bnpl")]
overlaid!(TaraConfig {
    username,
    password,
    service_id,
    group,
    group_title,
    callback_url
});

/// The `vibe` gateway's settings.
#[cfg(feature = "iran-bnpl")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VibeConfig {
    /// The API key, which travels in the `X-API-Key` header.
    #[env("MULTIPAY_VIBE_API_KEY")]
    pub api_key: Option<Secret>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_VIBE_CALLBACK_URL")]
    pub callback_url: Option<String>,
}
#[cfg(feature = "iran-bnpl")]
overlaid!(VibeConfig {
    api_key,
    callback_url
});

/// The `minipay` gateway's settings.
#[cfg(feature = "iran-bnpl")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MinipayConfig {
    /// The API token, which travels as a bearer token.
    #[env("MULTIPAY_MINIPAY_API_TOKEN")]
    pub api_token: Option<Secret>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_MINIPAY_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// The gateway's API address, which its endpoints are appended to. Defaults to Minipay's
    /// production API when unset.
    #[env("MULTIPAY_MINIPAY_API_URL")]
    pub api_url: Option<String>,
}
#[cfg(feature = "iran-bnpl")]
overlaid!(MinipayConfig {
    api_token,
    callback_url,
    api_url
});

/// The `nopay` gateway's settings.
#[cfg(feature = "iran-bnpl")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NopayConfig {
    /// The username of the bank service.
    #[env("MULTIPAY_NOPAY_USERNAME")]
    pub username: Option<String>,
    /// The password of the bank service.
    #[env("MULTIPAY_NOPAY_PASSWORD")]
    pub password: Option<Secret>,
    /// The merchant's number.
    #[env("MULTIPAY_NOPAY_MERCHANT_NUMBER")]
    pub merchant_number: Option<String>,
    /// The AES key the gateway and the merchant share, as the private key.
    #[env("MULTIPAY_NOPAY_PRIVATE_KEY")]
    pub private_key: Option<Secret>,
    /// The second AES key the messages are sealed with, as the public key.
    #[env("MULTIPAY_NOPAY_PUBLIC_KEY")]
    pub public_key: Option<Secret>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_NOPAY_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// The bank's API wrapper address, which both services are called at. Defaults to BMI's
    /// production wrapper when unset.
    #[env("MULTIPAY_NOPAY_API_URL")]
    pub api_url: Option<String>,
}
#[cfg(feature = "iran-bnpl")]
overlaid!(NopayConfig {
    username,
    password,
    merchant_number,
    private_key,
    public_key,
    callback_url,
    api_url
});

/// The `zarinpal` gateway's settings.
#[cfg(feature = "iran-ipg")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ZarinpalConfig {
    /// The merchant code Zarinpal issued, which every request signs with.
    #[env("MULTIPAY_ZARINPAL_MERCHANT_ID")]
    pub merchant_id: Option<Secret>,
    /// Which Zarinpal service to talk to: `normal` (v4 REST), `sandbox` or `zaringate`.
    #[env("MULTIPAY_ZARINPAL_MODE")]
    pub mode: Option<String>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_ZARINPAL_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// What the buyer is paying for, when an invoice doesn't describe itself.
    #[env("MULTIPAY_ZARINPAL_DESCRIPTION")]
    pub description: Option<String>,
}
#[cfg(feature = "iran-ipg")]
overlaid!(ZarinpalConfig {
    merchant_id,
    mode,
    callback_url,
    description
});

/// The `sep` and `blupay` gateways' settings.
#[cfg(feature = "iran-ipg")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SepConfig {
    /// The terminal's number.
    #[env("MULTIPAY_SEP_TERMINAL_ID")]
    pub terminal_id: Option<String>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_SEP_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// What the buyer is paying for, when an invoice doesn't describe itself.
    #[env("MULTIPAY_SEP_DESCRIPTION")]
    pub description: Option<String>,
}
#[cfg(feature = "iran-ipg")]
overlaid!(SepConfig {
    terminal_id,
    callback_url,
    description
});

/// The `zibal` gateway's settings.
#[cfg(feature = "iran-ipg")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ZibalConfig {
    /// The merchant code Zibal issued.
    #[env("MULTIPAY_ZIBAL_MERCHANT_ID")]
    pub merchant_id: Option<Secret>,
    /// Which Zibal payment page to send the buyer to: `normal` or `direct`.
    #[env("MULTIPAY_ZIBAL_MODE")]
    pub mode: Option<String>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_ZIBAL_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// What the buyer is paying for, when an invoice doesn't describe itself.
    #[env("MULTIPAY_ZIBAL_DESCRIPTION")]
    pub description: Option<String>,
}
#[cfg(feature = "iran-ipg")]
overlaid!(ZibalConfig {
    merchant_id,
    mode,
    callback_url,
    description
});

/// The `vandar` gateway's settings.
#[cfg(feature = "iran-ipg")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VandarConfig {
    /// The API key Vandar issued.
    #[env("MULTIPAY_VANDAR_API_KEY")]
    pub api_key: Option<Secret>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_VANDAR_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// What the buyer is paying for, when an invoice doesn't describe itself.
    #[env("MULTIPAY_VANDAR_DESCRIPTION")]
    pub description: Option<String>,
}
#[cfg(feature = "iran-ipg")]
overlaid!(VandarConfig {
    api_key,
    callback_url,
    description
});

/// The `behpardakht` gateway's settings.
#[cfg(feature = "soap")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BehpardakhtConfig {
    /// The terminal's number.
    #[env("MULTIPAY_BEHPARDAKHT_TERMINAL_ID")]
    pub terminal_id: Option<String>,
    /// The terminal's username.
    #[env("MULTIPAY_BEHPARDAKHT_USERNAME")]
    pub username: Option<String>,
    /// The terminal's password.
    #[env("MULTIPAY_BEHPARDAKHT_PASSWORD")]
    pub password: Option<Secret>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_BEHPARDAKHT_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// What the buyer is paying for, when an invoice doesn't describe itself.
    #[env("MULTIPAY_BEHPARDAKHT_DESCRIPTION")]
    pub description: Option<String>,
    /// Whether the terminal takes payments whose amount is added up over several requests
    /// (cumulative dynamic pay), as Mellat enables per terminal.
    #[env("MULTIPAY_BEHPARDAKHT_CUMULATIVE_DYNAMIC_PAY")]
    pub cumulative_dynamic_pay: Option<bool>,
}
#[cfg(feature = "soap")]
overlaid!(BehpardakhtConfig {
    terminal_id,
    username,
    password,
    callback_url,
    description,
    cumulative_dynamic_pay
});

/// The `parsian` gateway's settings.
#[cfg(feature = "soap")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParsianConfig {
    /// The PEC merchant's login account.
    #[env("MULTIPAY_PARSIAN_MERCHANT_ID")]
    pub merchant_id: Option<Secret>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_PARSIAN_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// What the buyer is paying for, when an invoice doesn't describe itself.
    #[env("MULTIPAY_PARSIAN_DESCRIPTION")]
    pub description: Option<String>,
}
#[cfg(feature = "soap")]
overlaid!(ParsianConfig {
    merchant_id,
    callback_url,
    description
});

/// The `sadad` gateway's settings.
#[cfg(feature = "iran-ipg")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SadadConfig {
    /// The Triple DES key the gateway and the merchant share.
    #[env("MULTIPAY_SADAD_KEY")]
    pub key: Option<Secret>,
    /// The merchant's code.
    #[env("MULTIPAY_SADAD_MERCHANT_ID")]
    pub merchant_id: Option<String>,
    /// The terminal's number.
    #[env("MULTIPAY_SADAD_TERMINAL_ID")]
    pub terminal_id: Option<String>,
    /// Which Sadad request to send: `normal`, `PaymentByIdentity` or `PaymentByMultiIdentity`. Unset means `normal`.
    #[env("MULTIPAY_SADAD_MODE")]
    pub mode: Option<String>,
    /// The identity a `PaymentByIdentity` payment is credited to.
    #[env("MULTIPAY_SADAD_PAYMENT_IDENTITY")]
    pub payment_identity: Option<String>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_SADAD_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// What the buyer is paying for, when an invoice doesn't describe itself.
    #[env("MULTIPAY_SADAD_DESCRIPTION")]
    pub description: Option<String>,
}
#[cfg(feature = "iran-ipg")]
overlaid!(SadadConfig {
    key,
    merchant_id,
    terminal_id,
    mode,
    payment_identity,
    callback_url,
    description
});

/// The `sepehr` gateway's settings.
#[cfg(feature = "iran-ipg")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SepehrConfig {
    /// The terminal's number.
    #[env("MULTIPAY_SEPEHR_TERMINAL_ID")]
    pub terminal_id: Option<String>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_SEPEHR_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// What the buyer is paying for, when an invoice doesn't describe itself.
    #[env("MULTIPAY_SEPEHR_DESCRIPTION")]
    pub description: Option<String>,
}
#[cfg(feature = "iran-ipg")]
overlaid!(SepehrConfig {
    terminal_id,
    callback_url,
    description
});

/// The `pasargad` gateway's settings.
#[cfg(feature = "iran-ipg")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PasargadConfig {
    /// The account's username.
    #[env("MULTIPAY_PASARGAD_USERNAME")]
    pub username: Option<String>,
    /// The account's password.
    #[env("MULTIPAY_PASARGAD_PASSWORD")]
    pub password: Option<Secret>,
    /// The terminal's code.
    #[env("MULTIPAY_PASARGAD_TERMINAL_CODE")]
    pub terminal_code: Option<String>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_PASARGAD_CALLBACK_URL")]
    pub callback_url: Option<String>,
}
#[cfg(feature = "iran-ipg")]
overlaid!(PasargadConfig {
    username,
    password,
    terminal_code,
    callback_url
});

/// The `irankish` gateway's settings.
#[cfg(feature = "iran-ipg")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IrankishConfig {
    /// The terminal's number.
    #[env("MULTIPAY_IRANKISH_TERMINAL_ID")]
    pub terminal_id: Option<String>,
    /// The terminal's password.
    #[env("MULTIPAY_IRANKISH_PASSWORD")]
    pub password: Option<Secret>,
    /// The acceptor's id.
    #[env("MULTIPAY_IRANKISH_ACCEPTOR_ID")]
    pub acceptor_id: Option<String>,
    /// The merchant's RSA key as an XML `<RSAKeyValue>`, which signs the purchase.
    #[env("MULTIPAY_IRANKISH_PRIVATE_KEY")]
    pub private_key: Option<Secret>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_IRANKISH_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// What the buyer is paying for, when an invoice doesn't describe itself.
    #[env("MULTIPAY_IRANKISH_DESCRIPTION")]
    pub description: Option<String>,
}
#[cfg(feature = "iran-ipg")]
overlaid!(IrankishConfig {
    terminal_id,
    password,
    acceptor_id,
    private_key,
    callback_url,
    description
});

/// The `asanpardakht` gateway's settings.
#[cfg(feature = "iran-ipg")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AsanpardakhtConfig {
    /// The account's username.
    #[env("MULTIPAY_ASANPARDAKHT_USERNAME")]
    pub username: Option<String>,
    /// The account's password.
    #[env("MULTIPAY_ASANPARDAKHT_PASSWORD")]
    pub password: Option<Secret>,
    /// The merchant configuration's id.
    #[env("MULTIPAY_ASANPARDAKHT_MERCHANT_CONFIG_ID")]
    pub merchant_config_id: Option<String>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_ASANPARDAKHT_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// What the buyer is paying for, when an invoice doesn't describe itself.
    #[env("MULTIPAY_ASANPARDAKHT_DESCRIPTION")]
    pub description: Option<String>,
}
#[cfg(feature = "iran-ipg")]
overlaid!(AsanpardakhtConfig {
    username,
    password,
    merchant_config_id,
    callback_url,
    description
});

/// The `pna` gateway's settings.
#[cfg(feature = "iran-ipg")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PnaConfig {
    /// The corporation's PIN.
    #[env("MULTIPAY_PNA_CORPORATION_PIN")]
    pub corporation_pin: Option<Secret>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_PNA_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// What the buyer is paying for, when an invoice doesn't describe itself.
    #[env("MULTIPAY_PNA_DESCRIPTION")]
    pub description: Option<String>,
}
#[cfg(feature = "iran-ipg")]
overlaid!(PnaConfig {
    corporation_pin,
    callback_url,
    description
});

/// The `jibit` gateway's settings.
#[cfg(feature = "iran-ipg")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JibitConfig {
    /// The API key Jibit issued.
    #[env("MULTIPAY_JIBIT_API_KEY")]
    pub api_key: Option<Secret>,
    /// The API secret Jibit issued.
    #[env("MULTIPAY_JIBIT_API_SECRET")]
    pub api_secret: Option<Secret>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_JIBIT_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// What the buyer is paying for, when an invoice doesn't describe itself.
    #[env("MULTIPAY_JIBIT_DESCRIPTION")]
    pub description: Option<String>,
}
#[cfg(feature = "iran-ipg")]
overlaid!(JibitConfig {
    api_key,
    api_secret,
    callback_url,
    description
});

/// The `payping` gateway's settings.
#[cfg(feature = "iran-ipg")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PaypingConfig {
    /// The merchant code Payping issued.
    #[env("MULTIPAY_PAYPING_MERCHANT_ID")]
    pub merchant_id: Option<Secret>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_PAYPING_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// What the buyer is paying for, when an invoice doesn't describe itself.
    #[env("MULTIPAY_PAYPING_DESCRIPTION")]
    pub description: Option<String>,
}
#[cfg(feature = "iran-ipg")]
overlaid!(PaypingConfig {
    merchant_id,
    callback_url,
    description
});

/// The `paystar` gateway's settings.
#[cfg(feature = "iran-ipg")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PaystarConfig {
    /// The gateway's id.
    #[env("MULTIPAY_PAYSTAR_GATEWAY_ID")]
    pub gateway_id: Option<String>,
    /// The key every request is signed with.
    #[env("MULTIPAY_PAYSTAR_SIGN_KEY")]
    pub sign_key: Option<Secret>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_PAYSTAR_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// What the buyer is paying for, when an invoice doesn't describe itself.
    #[env("MULTIPAY_PAYSTAR_DESCRIPTION")]
    pub description: Option<String>,
}
#[cfg(feature = "iran-ipg")]
overlaid!(PaystarConfig {
    gateway_id,
    sign_key,
    callback_url,
    description
});

/// The `aqayepardakht` gateway's settings.
#[cfg(feature = "iran-ipg")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AqayepardakhtConfig {
    /// The gateway's PIN.
    #[env("MULTIPAY_AQAYEPARDAKHT_PIN")]
    pub pin: Option<Secret>,
    /// Which panel to talk to: `normal` or `sandbox`. Unset means `normal`.
    #[env("MULTIPAY_AQAYEPARDAKHT_MODE")]
    pub mode: Option<String>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_AQAYEPARDAKHT_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// What the buyer is paying for, when an invoice doesn't describe itself.
    #[env("MULTIPAY_AQAYEPARDAKHT_DESCRIPTION")]
    pub description: Option<String>,
    /// The mobile number the gateway reports a payment to, when an invoice names none.
    #[env("MULTIPAY_AQAYEPARDAKHT_MOBILE")]
    pub mobile: Option<String>,
    /// The address the gateway reports a payment to, when an invoice names none.
    #[env("MULTIPAY_AQAYEPARDAKHT_EMAIL")]
    pub email: Option<String>,
}
#[cfg(feature = "iran-ipg")]
overlaid!(AqayepardakhtConfig {
    pin,
    mode,
    callback_url,
    description,
    mobile,
    email
});

/// The `bitpay` gateway's settings.
#[cfg(feature = "iran-ipg")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BitpayConfig {
    /// The API token Bitpay issued.
    #[env("MULTIPAY_BITPAY_API_TOKEN")]
    pub api_token: Option<Secret>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_BITPAY_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// What the buyer is paying for, when an invoice doesn't describe itself.
    #[env("MULTIPAY_BITPAY_DESCRIPTION")]
    pub description: Option<String>,
}
#[cfg(feature = "iran-ipg")]
overlaid!(BitpayConfig {
    api_token,
    callback_url,
    description
});

/// The `fanavacard` gateway's settings.
#[cfg(feature = "iran-ipg")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FanavacardConfig {
    /// The account's username.
    #[env("MULTIPAY_FANAVACARD_USERNAME")]
    pub username: Option<String>,
    /// The account's password.
    #[env("MULTIPAY_FANAVACARD_PASSWORD")]
    pub password: Option<Secret>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_FANAVACARD_CALLBACK_URL")]
    pub callback_url: Option<String>,
}
#[cfg(feature = "iran-ipg")]
overlaid!(FanavacardConfig {
    username,
    password,
    callback_url
});

/// The `omidpay` gateway's settings.
#[cfg(feature = "iran-ipg")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OmidpayConfig {
    /// The account's username.
    #[env("MULTIPAY_OMIDPAY_USERNAME")]
    pub username: Option<String>,
    /// The merchant's code.
    #[env("MULTIPAY_OMIDPAY_MERCHANT_ID")]
    pub merchant_id: Option<String>,
    /// The account's password.
    #[env("MULTIPAY_OMIDPAY_PASSWORD")]
    pub password: Option<Secret>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_OMIDPAY_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// What the buyer is paying for, when an invoice doesn't describe itself.
    #[env("MULTIPAY_OMIDPAY_DESCRIPTION")]
    pub description: Option<String>,
}
#[cfg(feature = "iran-ipg")]
overlaid!(OmidpayConfig {
    username,
    merchant_id,
    password,
    callback_url,
    description
});

/// The `rayanpay` gateway's settings.
#[cfg(feature = "iran-ipg")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RayanpayConfig {
    /// The account's username.
    #[env("MULTIPAY_RAYANPAY_USERNAME")]
    pub username: Option<String>,
    /// The OAuth2 client's id.
    #[env("MULTIPAY_RAYANPAY_CLIENT_ID")]
    pub client_id: Option<String>,
    /// The account's password.
    #[env("MULTIPAY_RAYANPAY_PASSWORD")]
    pub password: Option<Secret>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_RAYANPAY_CALLBACK_URL")]
    pub callback_url: Option<String>,
}
#[cfg(feature = "iran-ipg")]
overlaid!(RayanpayConfig {
    username,
    client_id,
    password,
    callback_url
});

/// The `toman` gateway's settings.
#[cfg(feature = "iran-ipg")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TomanConfig {
    /// The shop's slug.
    #[env("MULTIPAY_TOMAN_SHOP_SLUG")]
    pub shop_slug: Option<String>,
    /// The authorization code Toman issued.
    #[env("MULTIPAY_TOMAN_AUTH_CODE")]
    pub auth_code: Option<Secret>,
}
#[cfg(feature = "iran-ipg")]
overlaid!(TomanConfig {
    shop_slug,
    auth_code
});

/// The `azki` gateway's settings.
#[cfg(feature = "iran-bnpl")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AzkiConfig {
    /// The merchant's code.
    #[env("MULTIPAY_AZKI_MERCHANT_ID")]
    pub merchant_id: Option<String>,
    /// The AES key the request's signature is sealed with.
    #[env("MULTIPAY_AZKI_KEY")]
    pub key: Option<Secret>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_AZKI_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// Where the gateway returns the buyer when the callback address fails.
    #[env("MULTIPAY_AZKI_FALLBACK_URL")]
    pub fallback_url: Option<String>,
    /// What the buyer is paying for, when an invoice doesn't describe itself.
    #[env("MULTIPAY_AZKI_DESCRIPTION")]
    pub description: Option<String>,
}
#[cfg(feature = "iran-bnpl")]
overlaid!(AzkiConfig {
    merchant_id,
    key,
    callback_url,
    fallback_url,
    description
});

/// The `atipay` gateway's settings.
#[cfg(feature = "iran-legacy")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AtipayConfig {
    /// The API key Atipay issued.
    #[env("MULTIPAY_ATIPAY_API_KEY")]
    pub api_key: Option<Secret>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_ATIPAY_CALLBACK_URL")]
    pub callback_url: Option<String>,
}
#[cfg(feature = "iran-legacy")]
overlaid!(AtipayConfig {
    api_key,
    callback_url,
});
/// The `daracard` gateway's settings.
#[cfg(feature = "iran-legacy")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaracardConfig {
    /// The merchant's code: the base64 of the 16- or 24-byte key the purchase request's signature is sealed with.
    #[env("MULTIPAY_DARACARD_MERCHANT_ID")]
    pub merchant_id: Option<Secret>,
    /// The terminal's number.
    #[env("MULTIPAY_DARACARD_TERMINAL_ID")]
    pub terminal_id: Option<String>,
    /// The order id every purchase request carries.
    #[env("MULTIPAY_DARACARD_ORDER_ID")]
    pub order_id: Option<String>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_DARACARD_CALLBACK_URL")]
    pub callback_url: Option<String>,
}
#[cfg(feature = "iran-legacy")]
overlaid!(DaracardConfig {
    merchant_id,
    terminal_id,
    order_id,
    callback_url,
});
/// The `digify` gateway's settings.
#[cfg(feature = "iran-legacy")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DigifyConfig {
    /// The gateway API's address, which Digify gives each merchant.
    #[env("MULTIPAY_DIGIFY_BASE_URL")]
    pub base_url: Option<String>,
    /// The API key Digify issued.
    #[env("MULTIPAY_DIGIFY_API_KEY")]
    pub api_key: Option<Secret>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_DIGIFY_CALLBACK_URL")]
    pub callback_url: Option<String>,
}
#[cfg(feature = "iran-legacy")]
overlaid!(DigifyConfig {
    base_url,
    api_key,
    callback_url,
});
/// The `etebarino` gateway's settings.
#[cfg(feature = "iran-legacy")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EtebarinoConfig {
    /// The merchant's code.
    #[env("MULTIPAY_ETEBARINO_MERCHANT_ID")]
    pub merchant_id: Option<String>,
    /// The terminal's number.
    #[env("MULTIPAY_ETEBARINO_TERMINAL_ID")]
    pub terminal_id: Option<String>,
    /// The terminal's username.
    #[env("MULTIPAY_ETEBARINO_USERNAME")]
    pub username: Option<String>,
    /// The terminal's password.
    #[env("MULTIPAY_ETEBARINO_PASSWORD")]
    pub password: Option<Secret>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_ETEBARINO_CALLBACK_URL")]
    pub callback_url: Option<String>,
}
#[cfg(feature = "iran-legacy")]
overlaid!(EtebarinoConfig {
    merchant_id,
    terminal_id,
    username,
    password,
    callback_url,
});
/// The `gooyapay` gateway's settings.
#[cfg(feature = "iran-legacy")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GooyapayConfig {
    /// The merchant's code.
    #[env("MULTIPAY_GOOYAPAY_MERCHANT_ID")]
    pub merchant_id: Option<String>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_GOOYAPAY_CALLBACK_URL")]
    pub callback_url: Option<String>,
}
#[cfg(feature = "iran-legacy")]
overlaid!(GooyapayConfig {
    merchant_id,
    callback_url,
});
/// The `irandargah` gateway's settings.
#[cfg(feature = "iran-legacy")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IranDargahConfig {
    /// The merchant's code.
    #[env("MULTIPAY_IRANDARGAH_MERCHANT_ID")]
    pub merchant_id: Option<String>,
    /// Whether to talk to the sandbox instead of the live gateway.
    #[env("MULTIPAY_IRANDARGAH_SANDBOX")]
    pub sandbox: Option<bool>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_IRANDARGAH_CALLBACK_URL")]
    pub callback_url: Option<String>,
}
#[cfg(feature = "iran-legacy")]
overlaid!(IranDargahConfig {
    merchant_id,
    sandbox,
    callback_url,
});
/// The `nextpay` gateway's settings.
#[cfg(feature = "iran-legacy")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NextpayConfig {
    /// The API key Nextpay issued.
    #[env("MULTIPAY_NEXTPAY_MERCHANT_ID")]
    pub merchant_id: Option<Secret>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_NEXTPAY_CALLBACK_URL")]
    pub callback_url: Option<String>,
}
#[cfg(feature = "iran-legacy")]
overlaid!(NextpayConfig {
    merchant_id,
    callback_url,
});
/// The `panapal` gateway's settings.
#[cfg(feature = "iran-legacy")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PanapalConfig {
    /// The merchant's code.
    #[env("MULTIPAY_PANAPAL_MERCHANT_ID")]
    pub merchant_id: Option<String>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_PANAPAL_CALLBACK_URL")]
    pub callback_url: Option<String>,
}
#[cfg(feature = "iran-legacy")]
overlaid!(PanapalConfig {
    merchant_id,
    callback_url,
});
/// The `parspal` gateway's settings.
#[cfg(feature = "iran-legacy")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParspalConfig {
    /// The API key Parspal issued.
    #[env("MULTIPAY_PARSPAL_MERCHANT_ID")]
    pub merchant_id: Option<Secret>,
    /// Whether to talk to the sandbox instead of the live gateway.
    #[env("MULTIPAY_PARSPAL_SANDBOX")]
    pub sandbox: Option<bool>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_PARSPAL_CALLBACK_URL")]
    pub callback_url: Option<String>,
}
#[cfg(feature = "iran-legacy")]
overlaid!(ParspalConfig {
    merchant_id,
    sandbox,
    callback_url,
});
/// The `payfa` gateway's settings.
#[cfg(feature = "iran-legacy")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PayfaConfig {
    /// The API key Payfa issued.
    #[env("MULTIPAY_PAYFA_API_KEY")]
    pub api_key: Option<Secret>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_PAYFA_CALLBACK_URL")]
    pub callback_url: Option<String>,
}
#[cfg(feature = "iran-legacy")]
overlaid!(PayfaConfig {
    api_key,
    callback_url,
});
/// The `poolam` gateway's settings.
#[cfg(feature = "iran-legacy")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PoolamConfig {
    /// The API key Poolam issued.
    #[env("MULTIPAY_POOLAM_MERCHANT_ID")]
    pub merchant_id: Option<Secret>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_POOLAM_CALLBACK_URL")]
    pub callback_url: Option<String>,
}
#[cfg(feature = "iran-legacy")]
overlaid!(PoolamConfig {
    merchant_id,
    callback_url,
});
/// The `refah` gateway's settings.
#[cfg(feature = "iran-legacy")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefahConfig {
    /// The account's username.
    #[env("MULTIPAY_REFAH_USERNAME")]
    pub username: Option<String>,
    /// The account's password.
    #[env("MULTIPAY_REFAH_PASSWORD")]
    pub password: Option<Secret>,
    /// The terminal's number.
    #[env("MULTIPAY_REFAH_TERMINAL_NUMBER")]
    pub terminal_number: Option<String>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_REFAH_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// What the buyer is paying for, when an invoice does not describe itself.
    #[env("MULTIPAY_REFAH_DESCRIPTION")]
    pub description: Option<String>,
}
#[cfg(feature = "iran-legacy")]
overlaid!(RefahConfig {
    username,
    password,
    terminal_number,
    callback_url,
    description,
});
/// The `sepordeh` gateway's settings.
#[cfg(feature = "iran-legacy")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SepordehConfig {
    /// The merchant's code.
    #[env("MULTIPAY_SEPORDEH_MERCHANT_ID")]
    pub merchant_id: Option<String>,
    /// Which payment page opens: `normal`, where the buyer starts the payment, or `direct`, where it starts on its own. Unset means `normal`.
    #[env("MULTIPAY_SEPORDEH_MODE")]
    pub mode: Option<String>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_SEPORDEH_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// What the buyer is paying for, when an invoice does not describe itself.
    #[env("MULTIPAY_SEPORDEH_DESCRIPTION")]
    pub description: Option<String>,
}
#[cfg(feature = "iran-legacy")]
overlaid!(SepordehConfig {
    merchant_id,
    mode,
    callback_url,
    description,
});
/// The `shepa` gateway's settings.
#[cfg(feature = "iran-legacy")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShepaConfig {
    /// The merchant's API key.
    #[env("MULTIPAY_SHEPA_MERCHANT_ID")]
    pub merchant_id: Option<String>,
    /// Whether to talk to the sandbox instead of the live gateway.
    #[env("MULTIPAY_SHEPA_SANDBOX")]
    pub sandbox: Option<bool>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_SHEPA_CALLBACK_URL")]
    pub callback_url: Option<String>,
}
#[cfg(feature = "iran-legacy")]
overlaid!(ShepaConfig {
    merchant_id,
    sandbox,
    callback_url,
});
/// The `saman` gateway's settings.
#[cfg(feature = "soap")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SamanConfig {
    /// The merchant's code.
    #[env("MULTIPAY_SAMAN_MERCHANT_ID")]
    pub merchant_id: Option<String>,
    /// The merchant's password.
    #[env("MULTIPAY_SAMAN_PASSWORD")]
    pub password: Option<Secret>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_SAMAN_CALLBACK_URL")]
    pub callback_url: Option<String>,
}
#[cfg(feature = "soap")]
overlaid!(SamanConfig {
    merchant_id,
    password,
    callback_url,
});
/// The `sizpay` gateway's settings.
#[cfg(feature = "soap")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SizpayConfig {
    /// The merchant's code.
    #[env("MULTIPAY_SIZPAY_MERCHANT_ID")]
    pub merchant_id: Option<String>,
    /// The terminal's id.
    #[env("MULTIPAY_SIZPAY_TERMINAL_ID")]
    pub terminal_id: Option<String>,
    /// The terminal's username.
    #[env("MULTIPAY_SIZPAY_USERNAME")]
    pub username: Option<String>,
    /// The terminal's password.
    #[env("MULTIPAY_SIZPAY_PASSWORD")]
    pub password: Option<Secret>,
    /// The signature every request carries, when the terminal has one.
    #[env("MULTIPAY_SIZPAY_SIGN_DATA")]
    pub sign_data: Option<Secret>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_SIZPAY_CALLBACK_URL")]
    pub callback_url: Option<String>,
}
#[cfg(feature = "soap")]
overlaid!(SizpayConfig {
    merchant_id,
    terminal_id,
    username,
    password,
    sign_data,
    callback_url,
});
/// The `yekpay` gateway's settings.
#[cfg(feature = "soap")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct YekpayConfig {
    /// The merchant's code.
    #[env("MULTIPAY_YEKPAY_MERCHANT_ID")]
    pub merchant_id: Option<String>,
    /// The ISO 4217 number of the currency the buyer pays in, such as `978` for euros. Unset means rials (`364`).
    #[env("MULTIPAY_YEKPAY_FROM_CURRENCY_CODE")]
    pub from_currency_code: Option<u32>,
    /// The ISO 4217 number of the currency the account is paid in, such as `364` for rials. Unset means rials.
    #[env("MULTIPAY_YEKPAY_TO_CURRENCY_CODE")]
    pub to_currency_code: Option<u32>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_YEKPAY_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// What the buyer is paying for, when an invoice does not describe itself.
    #[env("MULTIPAY_YEKPAY_DESCRIPTION")]
    pub description: Option<String>,
}
#[cfg(feature = "soap")]
overlaid!(YekpayConfig {
    merchant_id,
    from_currency_code,
    to_currency_code,
    callback_url,
    description,
});

/// The `adyen` gateway's settings.
#[cfg(feature = "international")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdyenConfig {
    /// The API key, which every request carries in its `x-API-key` header.
    #[env("MULTIPAY_ADYEN_API_KEY")]
    pub api_key: Option<Secret>,
    /// The account's merchant account name.
    #[env("MULTIPAY_ADYEN_MERCHANT_ACCOUNT")]
    pub merchant_account: Option<String>,
    /// Whether payments go to the test (`test`) or the live (`live`) gateway. Unset means `test`.
    #[env("MULTIPAY_ADYEN_ENVIRONMENT")]
    pub environment: Option<String>,
    /// The prefix of the live gateway's address, such as `1234567890` for `https://1234567890-checkout-live.adyen.com`, when the environment is `live`.
    #[env("MULTIPAY_ADYEN_LIVE_URL_PREFIX")]
    pub live_url_prefix: Option<String>,
    /// Where the gateway returns the buyer after paying.
    #[env("MULTIPAY_ADYEN_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// The key the gateway signs webhooks with, which `verify_webhook` checks.
    #[env("MULTIPAY_ADYEN_HMAC_KEY")]
    pub hmac_key: Option<Secret>,
}
#[cfg(feature = "international")]
overlaid!(AdyenConfig {
    api_key,
    merchant_account,
    environment,
    live_url_prefix,
    callback_url,
    hmac_key,
});

/// The `lemonsqueezy` gateway's settings.
#[cfg(feature = "international")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LemonSqueezyConfig {
    /// The API key, which every request carries as a bearer token.
    #[env("MULTIPAY_LEMONSQUEEZY_API_KEY")]
    pub api_key: Option<Secret>,
    /// Where the gateway returns the buyer after paying, when the gateway's settings don't name one.
    #[env("MULTIPAY_LEMONSQUEEZY_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// The signing secret webhooks carry their `X-Signature` under, which `verify_webhook` checks.
    #[env("MULTIPAY_LEMONSQUEEZY_WEBHOOK_SECRET")]
    pub webhook_secret: Option<Secret>,
}
#[cfg(feature = "international")]
overlaid!(LemonSqueezyConfig {
    api_key,
    callback_url,
    webhook_secret,
});

/// The `mollie` gateway's settings.
#[cfg(feature = "international")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MollieConfig {
    /// The API key, which every request carries as a bearer token.
    #[env("MULTIPAY_MOLLIE_API_KEY")]
    pub api_key: Option<Secret>,
    /// Where the gateway returns the buyer.
    #[env("MULTIPAY_MOLLIE_CALLBACK_URL")]
    pub callback_url: Option<String>,
}
#[cfg(feature = "international")]
overlaid!(MollieConfig {
    api_key,
    callback_url,
});

/// The `nowpayments` gateway's settings.
#[cfg(feature = "international")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NowPaymentsConfig {
    /// The API key, which every request carries as a bearer token.
    #[env("MULTIPAY_NOWPAYMENTS_API_KEY")]
    pub api_key: Option<Secret>,
    /// The key payment notifications are signed with, which `verify_webhook` checks.
    #[env("MULTIPAY_NOWPAYMENTS_IPN_SECRET")]
    pub ipn_secret: Option<Secret>,
    /// Where the gateway returns the buyer after paying.
    #[env("MULTIPAY_NOWPAYMENTS_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// The address the gateway sends payment notifications to. Unset means the callback address.
    #[env("MULTIPAY_NOWPAYMENTS_IPN_URL")]
    pub ipn_url: Option<String>,
}
#[cfg(feature = "international")]
overlaid!(NowPaymentsConfig {
    api_key,
    ipn_secret,
    callback_url,
    ipn_url,
});

/// The `paddle` gateway's settings.
#[cfg(feature = "international")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PaddleConfig {
    /// The API key, which every request carries as a bearer token.
    #[env("MULTIPAY_PADDLE_API_KEY")]
    pub api_key: Option<Secret>,
    /// Set (`true`) to send payments to the sandbox instead of the live gateway.
    #[env("MULTIPAY_PADDLE_SANDBOX")]
    pub sandbox: Option<bool>,
    /// Where the gateway returns the buyer after paying.
    #[env("MULTIPAY_PADDLE_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// The secret webhooks carry their `Paddle-Signature` under, which `verify_webhook` checks.
    #[env("MULTIPAY_PADDLE_WEBHOOK_SECRET")]
    pub webhook_secret: Option<Secret>,
}
#[cfg(feature = "international")]
overlaid!(PaddleConfig {
    api_key,
    sandbox,
    callback_url,
    webhook_secret,
});

/// The `paypal` gateway's settings.
#[cfg(feature = "international")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PaypalConfig {
    /// The application's client id.
    #[env("MULTIPAY_PAYPAL_CLIENT_ID")]
    pub client_id: Option<String>,
    /// The application's client secret.
    #[env("MULTIPAY_PAYPAL_CLIENT_SECRET")]
    pub client_secret: Option<Secret>,
    /// Whether payments go to the sandbox (`sandbox`) or the live (`live`) gateway. Unset means `sandbox`.
    #[env("MULTIPAY_PAYPAL_MODE")]
    pub mode: Option<String>,
    /// Where the gateway returns the buyer after approving the payment.
    #[env("MULTIPAY_PAYPAL_CALLBACK_URL")]
    pub callback_url: Option<String>,
}
#[cfg(feature = "international")]
overlaid!(PaypalConfig {
    client_id,
    client_secret,
    mode,
    callback_url,
});

/// The `paytabs` gateway's settings.
#[cfg(feature = "international")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PaytabsConfig {
    /// The server key, which every request carries in its `authorization` header.
    #[env("MULTIPAY_PAYTABS_SERVER_KEY")]
    pub server_key: Option<Secret>,
    /// The profile the payments are billed under.
    #[env("MULTIPAY_PAYTABS_PROFILE_NUMBER")]
    pub profile_number: Option<String>,
    /// The region the account is registered in: `ARE`, `SAU`, `OMN`, `JOR`, `EGY` or `GLOBAL`. Unset means `GLOBAL`.
    #[env("MULTIPAY_PAYTABS_REGION")]
    pub region: Option<String>,
    /// The address the gateway reports the payment's result to.
    #[env("MULTIPAY_PAYTABS_CALLBACK_URL")]
    pub callback_url: Option<String>,
}
#[cfg(feature = "international")]
overlaid!(PaytabsConfig {
    server_key,
    profile_number,
    region,
    callback_url,
});

/// The `razorpay` gateway's settings.
#[cfg(feature = "international")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RazorpayConfig {
    /// The key id.
    #[env("MULTIPAY_RAZORPAY_KEY_ID")]
    pub key_id: Option<String>,
    /// The key secret.
    #[env("MULTIPAY_RAZORPAY_KEY_SECRET")]
    pub key_secret: Option<Secret>,
    /// How payments start: a hosted payment link (`payment_link`, the default) or an order the application's own form pays (`order`).
    #[env("MULTIPAY_RAZORPAY_MODE")]
    pub mode: Option<String>,
    /// Where the gateway returns the buyer after paying.
    #[env("MULTIPAY_RAZORPAY_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// The secret webhooks carry their `X-Razorpay-Signature` under, which `verify_webhook` checks.
    #[env("MULTIPAY_RAZORPAY_WEBHOOK_SECRET")]
    pub webhook_secret: Option<Secret>,
}
#[cfg(feature = "international")]
overlaid!(RazorpayConfig {
    key_id,
    key_secret,
    mode,
    callback_url,
    webhook_secret,
});

/// The `square` gateway's settings.
#[cfg(feature = "international")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SquareConfig {
    /// The access token, which every request carries as a bearer token.
    #[env("MULTIPAY_SQUARE_ACCESS_TOKEN")]
    pub access_token: Option<Secret>,
    /// The location the orders are created under.
    #[env("MULTIPAY_SQUARE_LOCATION_ID")]
    pub location_id: Option<String>,
    /// Where the gateway returns the buyer after paying.
    #[env("MULTIPAY_SQUARE_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// The notification URL configured on the Square webhook subscription, which Square signs
    /// together with the raw request body.
    #[env("MULTIPAY_SQUARE_WEBHOOK_URL")]
    pub webhook_url: Option<String>,
    /// The key webhooks carry their `x-square-hmacsha256-signature` under, which `verify_webhook` checks.
    #[env("MULTIPAY_SQUARE_WEBHOOK_SIGNATURE_KEY")]
    pub webhook_signature_key: Option<Secret>,
}
#[cfg(feature = "international")]
overlaid!(SquareConfig {
    access_token,
    location_id,
    callback_url,
    webhook_url,
    webhook_signature_key,
});

/// The `stripe` gateway's settings.
#[cfg(feature = "international")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StripeConfig {
    /// The secret key, which every request is sent under.
    #[env("MULTIPAY_STRIPE_SECRET_KEY")]
    pub secret_key: Option<Secret>,
    /// Where the gateway returns the buyer after paying.
    #[env("MULTIPAY_STRIPE_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// Where the gateway returns the buyer who gives up. Unset means the callback address.
    #[env("MULTIPAY_STRIPE_CANCEL_URL")]
    pub cancel_url: Option<String>,
    /// The key the gateway signs webhooks with, which `verify_webhook` checks.
    #[env("MULTIPAY_STRIPE_WEBHOOK_SECRET")]
    pub webhook_secret: Option<Secret>,
    /// Set (`true`) to start payments as Payment Intents, which the application's own form
    /// confirms with the client secret, instead of a hosted Checkout Session.
    #[env("MULTIPAY_STRIPE_PAYMENT_INTENTS")]
    pub payment_intents: Option<bool>,
}
#[cfg(feature = "international")]
overlaid!(StripeConfig {
    secret_key,
    callback_url,
    cancel_url,
    webhook_secret,
    payment_intents,
});

/// The `tap` gateway's settings.
#[cfg(feature = "international")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TapConfig {
    /// The secret key, which every request carries as a bearer token.
    #[env("MULTIPAY_TAP_SECRET_KEY")]
    pub secret_key: Option<Secret>,
    /// Where the gateway returns the buyer after paying.
    #[env("MULTIPAY_TAP_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// The secret webhook bodies carry their `hashstring` under, which `verify_webhook` checks;
    /// unset means the secret key signs them.
    #[env("MULTIPAY_TAP_WEBHOOK_SECRET")]
    pub webhook_secret: Option<Secret>,
}
#[cfg(feature = "international")]
overlaid!(TapConfig {
    secret_key,
    callback_url,
    webhook_secret,
});

/// The `xendit` gateway's settings.
#[cfg(feature = "international")]
#[derive(Clone, Debug, PartialEq, Section, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct XenditConfig {
    /// The secret key, which every request is sent under as HTTP basic authentication.
    #[env("MULTIPAY_XENDIT_SECRET_KEY")]
    pub secret_key: Option<Secret>,
    /// Where the gateway returns the buyer after paying.
    #[env("MULTIPAY_XENDIT_CALLBACK_URL")]
    pub callback_url: Option<String>,
    /// The token webhooks carry in their `x-callback-token` header, which `verify_webhook` checks.
    #[env("MULTIPAY_XENDIT_WEBHOOK_TOKEN")]
    pub webhook_token: Option<Secret>,
}
#[cfg(feature = "international")]
overlaid!(XenditConfig {
    secret_key,
    callback_url,
    webhook_token,
});

/// A gateway's settings: the ones the application's environment gave, with every field a JSON
/// config sets.
///
/// # Errors
///
/// Returns an [`ErrorKind::Config`](crate::ErrorKind::Config) error when the JSON isn't an object
/// of the settings the gateway reads.
#[cfg(any(
    feature = "iran-ipg",
    feature = "soap",
    feature = "iran-bnpl",
    feature = "iran-legacy",
    feature = "international"
))]
pub(crate) fn resolved<T>(gateway: &str, json: Option<&Value>) -> Result<T>
where
    T: JsonSettings + Clone + Send + Sync + 'static,
{
    let configured = laravel::config().section::<T>().clone();
    let Some(json) = json else {
        return Ok(configured);
    };

    serde_json::from_value::<T>(json.clone())
        .map(|from_json| configured.overlaid_with(&from_json))
        .map_err(|error| {
            Error::config(format!(
                "the JSON settings for `{gateway}` aren't ones this gateway reads: {error}"
            ))
            .with_gateway(gateway)
        })
}

pub(crate) fn checked_address<'a>(address: Option<&'a str>, variable: &str) -> Result<&'a str> {
    let Some(address) = address.filter(|address| !address.trim().is_empty()) else {
        return Err(Error::config(format!(
            "`{variable}` is unset, so the gateway has no address to return the buyer to"
        )));
    };
    let parsed = url::Url::parse(address).map_err(|_| address_invalid(variable))?;

    if matches!(parsed.scheme(), "http" | "https") {
        Ok(address)
    } else {
        Err(address_invalid(variable))
    }
}

fn address_invalid(variable: &str) -> Error {
    Error::config(format!(
        "`{variable}` has to be an absolute `http://` or `https://` address"
    ))
}

fn invalid(message: String) -> Error {
    Error::config(message)
}

/// The environment's name, as a JSON settings file spells it.
mod environment_name {
    use super::Environment;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(
        environment: &Environment,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(environment.as_str())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Environment, D::Error> {
        let name = String::deserialize(deserializer)?;

        // A name the framework doesn't know stays `Other`, as it does when read from the environment.
        Ok(name.parse().unwrap_or(Environment::Production))
    }
}

impl fmt::Debug for Settings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Settings")
            .field("gateway", &self.gateway)
            .field("timeout_seconds", &self.timeout_seconds)
            .field("token_ttl_seconds", &self.token_ttl_seconds)
            .field("guard_ttl_seconds", &self.guard_ttl_seconds)
            .field("lock_ttl_seconds", &self.lock_ttl_seconds)
            .field("environment", &self.environment)
            .field("allow_local_in_production", &self.allow_local_in_production)
            .finish()
    }
}

impl fmt::Debug for LocalConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalConfig")
            .field("callback_url", &set(self.callback_url.as_deref()))
            .field("title", &self.title)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for OfflineConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OfflineConfig")
            .field("callback_url", &set(self.callback_url.as_deref()))
            .field("card_data", &set(self.card_data.as_deref()))
            .field("mobile", &set(self.mobile.as_deref()))
            .finish_non_exhaustive()
    }
}

fn set(value: Option<&str>) -> &'static str {
    if value.is_some_and(|value| !value.is_empty()) {
        "set"
    } else {
        "missing"
    }
}

#[cfg(test)]
mod tests {
    use laravel::config::Env;
    use laravel::config::app::Environment;

    use super::*;

    fn settings(pairs: &[(&str, &str)]) -> Settings {
        Settings::from_env(&Env::from_iter(pairs.iter().copied()))
    }

    #[test]
    fn defaults_leave_the_local_gateway_out_of_production() {
        let defaults = settings(&[]);

        assert_eq!(defaults.gateway, "local");
        assert_eq!(defaults.timeout_seconds, 15);
        assert_eq!(defaults.token_ttl_seconds, 1_800);
        assert_eq!(defaults.guard_ttl_seconds, 604_800);
        assert_eq!(defaults.lock_ttl_seconds, 60);
        assert!(defaults.is_production());
        assert!(!defaults.allow_local_in_production);
        assert!(defaults.check().is_ok());
        assert!(!settings(&[("APP_ENV", "local")]).is_production());
        assert_eq!(
            settings(&[("APP_ENV", "testing")]).environment,
            Environment::Testing
        );
    }

    #[test]
    fn every_setting_reads_its_variable() {
        let settings = settings(&[
            ("MULTIPAY_GATEWAY", "offline"),
            ("MULTIPAY_TIMEOUT", "4"),
            ("MULTIPAY_TOKEN_TTL", "90"),
            ("MULTIPAY_GUARD_TTL", "3600"),
            ("MULTIPAY_LOCK_TTL", "30"),
            ("APP_ENV", "staging"),
            ("MULTIPAY_ALLOW_LOCAL_IN_PRODUCTION", "true"),
        ]);

        assert_eq!(settings.gateway, "offline");
        assert_eq!(settings.timeout_seconds, 4);
        assert_eq!(settings.token_ttl_seconds, 90);
        assert_eq!(settings.guard_ttl_seconds, 3_600);
        assert_eq!(settings.lock_ttl_seconds, 30);
        assert_eq!(settings.environment, Environment::Staging);
        assert!(settings.allow_local_in_production);
        assert!(settings.check().is_ok());
    }

    #[test]
    fn settings_a_payment_couldnt_use_are_refused_at_startup() {
        for (pairs, wanted) in [
            (
                vec![("MULTIPAY_GATEWAY", "no-such-gateway")],
                "isn't a gateway",
            ),
            (vec![("MULTIPAY_TIMEOUT", "0")], "timeout"),
            (vec![("MULTIPAY_TOKEN_TTL", "30")], "longer than 30"),
            (vec![("MULTIPAY_GUARD_TTL", "0")], "guard"),
            (vec![("MULTIPAY_LOCK_TTL", "0")], "lock"),
        ] {
            let error = settings(&pairs).check().unwrap_err();

            assert_eq!(error.kind(), crate::ErrorKind::Config);
            assert!(error.to_string().contains(wanted), "{pairs:?}: {error}");
        }
    }

    #[test]
    fn a_gateway_needs_an_address_to_return_the_buyer_to() {
        let env = Env::from_iter([(
            "MULTIPAY_OFFLINE_CALLBACK_URL",
            "https://shop.test/callback",
        )]);
        let offline = OfflineConfig::from_env(&env);
        let local = LocalConfig::from_env(&env);

        assert_eq!(
            offline.callback_url().unwrap(),
            "https://shop.test/callback"
        );
        assert!(
            local
                .callback_url()
                .unwrap_err()
                .to_string()
                .contains("MULTIPAY_LOCAL_CALLBACK_URL")
        );
        assert_eq!(offline.card_data, None);
        assert_eq!(local.title, "درگاه پرداخت تست");
        for bad in ["shop.test/callback", "javascript:alert(1)", " "] {
            let env = Env::from_iter([("MULTIPAY_LOCAL_CALLBACK_URL", bad)]);
            assert!(LocalConfig::from_env(&env).callback_url().is_err(), "{bad}");
        }
    }

    #[test]
    fn debug_never_prints_an_account_or_a_card() {
        let env = Env::from_iter([
            (
                "MULTIPAY_OFFLINE_CALLBACK_URL",
                "https://shop.test/callback",
            ),
            ("MULTIPAY_OFFLINE_CARD_DATA", "5022291044561569"),
            ("MULTIPAY_OFFLINE_MOBILE", "09128000984"),
        ]);
        let printed = format!("{:?}", OfflineConfig::from_env(&env));

        assert!(!printed.contains("5022291044561569"), "{printed}");
        assert!(!printed.contains("09128000984"), "{printed}");
        assert!(printed.contains("set"));
    }
}
