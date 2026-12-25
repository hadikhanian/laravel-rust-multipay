//! The package's gateway drivers.

pub mod local;
pub mod offline;
#[cfg(test)]
pub(crate) mod testing;

// A gateway uses some of the shared helpers and not the rest, so a build without every gateway
// feature leaves some unused.
#[cfg_attr(
    not(all(
        feature = "iran-ipg",
        feature = "soap",
        feature = "iran-bnpl",
        feature = "iran-legacy",
        feature = "international"
    )),
    allow(dead_code, unused_imports)
)]
pub(crate) mod support;

#[cfg(feature = "international")]
pub mod adyen;
#[cfg(feature = "iran-ipg")]
pub mod aqayepardakht;
#[cfg(feature = "iran-ipg")]
pub mod asanpardakht;
#[cfg(feature = "iran-legacy")]
pub mod atipay;
#[cfg(feature = "iran-bnpl")]
pub mod azki;
#[cfg(feature = "soap")]
pub mod behpardakht;
#[cfg(feature = "iran-ipg")]
pub mod bitpay;
#[cfg(feature = "iran-ipg")]
pub mod blupay;
#[cfg(feature = "iran-legacy")]
pub mod daracard;
#[cfg(feature = "iran-bnpl")]
pub mod daric;
#[cfg(feature = "iran-legacy")]
pub mod digify;
#[cfg(feature = "iran-bnpl")]
pub mod digipay;
#[cfg(feature = "iran-legacy")]
pub mod etebarino;
#[cfg(feature = "iran-ipg")]
pub mod fanavacard;
#[cfg(feature = "iran-legacy")]
pub mod gooyapay;
#[cfg(feature = "iran-legacy")]
pub mod irandargah;
#[cfg(feature = "iran-ipg")]
pub mod irankish;
#[cfg(feature = "iran-ipg")]
pub mod jibit;
#[cfg(feature = "international")]
pub mod lemonsqueezy;
#[cfg(feature = "iran-bnpl")]
pub mod minipay;
#[cfg(feature = "international")]
pub mod mollie;
#[cfg(feature = "iran-legacy")]
pub mod nextpay;
#[cfg(feature = "iran-bnpl")]
pub mod nopay;
#[cfg(feature = "international")]
pub mod nowpayments;
#[cfg(feature = "iran-ipg")]
pub mod omidpay;
#[cfg(feature = "international")]
pub mod paddle;
#[cfg(feature = "iran-legacy")]
pub mod panapal;
#[cfg(feature = "soap")]
pub mod parsian;
#[cfg(feature = "iran-legacy")]
pub mod parspal;
#[cfg(feature = "iran-ipg")]
pub mod pasargad;
#[cfg(feature = "iran-legacy")]
pub mod payfa;
#[cfg(feature = "international")]
pub mod paypal;
#[cfg(feature = "iran-ipg")]
pub mod payping;
#[cfg(feature = "iran-ipg")]
pub mod paystar;
#[cfg(feature = "international")]
pub mod paytabs;
#[cfg(feature = "iran-ipg")]
pub mod pna;
#[cfg(feature = "iran-legacy")]
pub mod poolam;
#[cfg(feature = "iran-ipg")]
pub mod rayanpay;
#[cfg(feature = "international")]
pub mod razorpay;
#[cfg(feature = "iran-legacy")]
pub mod refah;
#[cfg(feature = "iran-ipg")]
pub mod sadad;
#[cfg(feature = "soap")]
pub mod saman;
#[cfg(feature = "iran-ipg")]
pub mod sep;
#[cfg(feature = "iran-ipg")]
pub mod sepehr;
#[cfg(feature = "iran-legacy")]
pub mod sepordeh;
#[cfg(feature = "iran-legacy")]
pub mod shepa;
#[cfg(feature = "soap")]
pub mod sizpay;
#[cfg(feature = "iran-bnpl")]
pub mod snapppay;
#[cfg(feature = "international")]
pub mod square;
#[cfg(feature = "international")]
pub mod stripe;
#[cfg(feature = "international")]
pub mod tap;
#[cfg(feature = "iran-bnpl")]
pub mod tara;
#[cfg(feature = "iran-ipg")]
pub mod toman;
#[cfg(feature = "iran-bnpl")]
pub mod torobpay;
#[cfg(feature = "iran-ipg")]
pub mod vandar;
#[cfg(feature = "iran-bnpl")]
pub mod vibe;
#[cfg(feature = "international")]
pub mod xendit;
#[cfg(feature = "soap")]
pub mod yekpay;
#[cfg(feature = "iran-ipg")]
pub mod zarinpal;
#[cfg(feature = "iran-ipg")]
pub mod zibal;

pub use local::Local;
pub use offline::Offline;
#[cfg(feature = "iran-ipg")]
pub use {
    aqayepardakht::Aqayepardakht, asanpardakht::Asanpardakht, bitpay::Bitpay, blupay::BluPay,
    fanavacard::Fanavacard, irankish::Irankish, jibit::Jibit, omidpay::Omidpay, pasargad::Pasargad,
    payping::Payping, paystar::Paystar, pna::Pna, rayanpay::Rayanpay, sadad::Sadad, sep::Sep,
    sepehr::Sepehr, toman::Toman, vandar::Vandar, zarinpal::Zarinpal, zibal::Zibal,
};
#[cfg(feature = "iran-legacy")]
pub use {
    atipay::Atipay, daracard::Daracard, digify::Digify, etebarino::Etebarino, gooyapay::Gooyapay,
    irandargah::IranDargah, nextpay::Nextpay, panapal::Panapal, parspal::Parspal, payfa::Payfa,
    poolam::Poolam, refah::Refah, sepordeh::Sepordeh, shepa::Shepa,
};
#[cfg(feature = "iran-bnpl")]
pub use {
    azki::Azki, daric::Daric, digipay::Digipay, minipay::Minipay, nopay::Nopay, snapppay::SnappPay,
    tara::Tara, torobpay::TorobPay, vibe::Vibe,
};
#[cfg(feature = "soap")]
pub use {
    behpardakht::Behpardakht, parsian::Parsian, saman::Saman, sizpay::Sizpay, yekpay::Yekpay,
};

#[cfg(feature = "international")]
pub use {
    adyen::Adyen, lemonsqueezy::LemonSqueezy, mollie::Mollie, nowpayments::NowPayments,
    paddle::Paddle, paypal::Paypal, paytabs::Paytabs, razorpay::Razorpay, square::Square,
    stripe::Stripe, tap::Tap, xendit::Xendit,
};

use std::sync::Arc;

use serde_json::Value;

use crate::Result;
use crate::config::Settings;
use crate::error::Error;
use crate::gateway::Driver;

/// Build the driver this crate ships under a name, from the application's settings.
///
/// # Errors
///
/// Returns an error naming what can't be used: a name that isn't a gateway this crate ships (or
/// whose feature is off), or a gateway whose settings are missing or unusable.
pub fn driver(name: &str, settings: &Settings) -> Result<Arc<dyn Driver>> {
    driver_from_json(name, None, settings)
}

/// Build the driver this crate ships under a name, with a gateway's settings changed by JSON.
///
/// `json` is an object whose keys are the gateway's settings fields, as its `…Config` struct
/// names them. A field it leaves out keeps the value the application's settings gave.
///
/// # Errors
///
/// Returns an error naming what can't be used: a name that isn't a gateway this crate ships (or
/// whose feature is off), JSON that isn't that gateway's settings, or missing or unusable
/// settings.
#[cfg_attr(
    not(any(
        feature = "iran-ipg",
        feature = "soap",
        feature = "iran-bnpl",
        feature = "iran-legacy",
        feature = "international"
    )),
    allow(unused_variables)
)]
pub fn driver_from_json(
    name: &str,
    json: Option<&Value>,
    settings: &Settings,
) -> Result<Arc<dyn Driver>> {
    Ok(match name {
        "local" => Arc::new(Local::from_settings(settings)?) as Arc<dyn Driver>,
        "offline" => Arc::new(Offline::new()?) as Arc<dyn Driver>,
        #[cfg(feature = "iran-ipg")]
        "zarinpal" => {
            built::<crate::config::ZarinpalConfig, _>(name, json, settings, Zarinpal::new)?
        }
        #[cfg(feature = "iran-ipg")]
        "sep" => built::<crate::config::SepConfig, _>(name, json, settings, Sep::new)?,
        #[cfg(feature = "iran-ipg")]
        "blupay" => built::<crate::config::SepConfig, _>(name, json, settings, BluPay::new)?,
        #[cfg(feature = "iran-ipg")]
        "zibal" => built::<crate::config::ZibalConfig, _>(name, json, settings, Zibal::new)?,
        #[cfg(feature = "iran-ipg")]
        "vandar" => built::<crate::config::VandarConfig, _>(name, json, settings, Vandar::new)?,
        #[cfg(feature = "soap")]
        "behpardakht" => {
            built::<crate::config::BehpardakhtConfig, _>(name, json, settings, Behpardakht::new)?
        }
        #[cfg(feature = "soap")]
        "parsian" => built::<crate::config::ParsianConfig, _>(name, json, settings, Parsian::new)?,
        #[cfg(feature = "iran-bnpl")]
        "snapppay" => {
            built::<crate::config::SnappPayConfig, _>(name, json, settings, SnappPay::new)?
        }
        #[cfg(feature = "iran-bnpl")]
        "torobpay" => {
            built::<crate::config::TorobPayConfig, _>(name, json, settings, TorobPay::new)?
        }
        #[cfg(feature = "iran-bnpl")]
        "digipay" => built::<crate::config::DigipayConfig, _>(name, json, settings, Digipay::new)?,
        #[cfg(feature = "iran-bnpl")]
        "daric" => built::<crate::config::DaricConfig, _>(name, json, settings, Daric::new)?,
        #[cfg(feature = "iran-bnpl")]
        "tara" => built::<crate::config::TaraConfig, _>(name, json, settings, Tara::new)?,
        #[cfg(feature = "iran-bnpl")]
        "vibe" => built::<crate::config::VibeConfig, _>(name, json, settings, Vibe::new)?,
        #[cfg(feature = "iran-bnpl")]
        "minipay" => built::<crate::config::MinipayConfig, _>(name, json, settings, Minipay::new)?,
        #[cfg(feature = "iran-bnpl")]
        "nopay" => built::<crate::config::NopayConfig, _>(name, json, settings, Nopay::new)?,
        #[cfg(feature = "iran-ipg")]
        "sadad" => built::<crate::config::SadadConfig, _>(name, json, settings, Sadad::new)?,
        #[cfg(feature = "iran-ipg")]
        "sepehr" => built::<crate::config::SepehrConfig, _>(name, json, settings, Sepehr::new)?,
        #[cfg(feature = "iran-ipg")]
        "pasargad" => {
            built::<crate::config::PasargadConfig, _>(name, json, settings, Pasargad::new)?
        }
        #[cfg(feature = "iran-ipg")]
        "irankish" => {
            built::<crate::config::IrankishConfig, _>(name, json, settings, Irankish::new)?
        }
        #[cfg(feature = "iran-ipg")]
        "asanpardakht" => {
            built::<crate::config::AsanpardakhtConfig, _>(name, json, settings, Asanpardakht::new)?
        }
        #[cfg(feature = "iran-ipg")]
        "pna" => built::<crate::config::PnaConfig, _>(name, json, settings, Pna::new)?,
        #[cfg(feature = "iran-ipg")]
        "jibit" => built::<crate::config::JibitConfig, _>(name, json, settings, Jibit::new)?,
        #[cfg(feature = "iran-ipg")]
        "payping" => built::<crate::config::PaypingConfig, _>(name, json, settings, Payping::new)?,
        #[cfg(feature = "iran-ipg")]
        "paystar" => built::<crate::config::PaystarConfig, _>(name, json, settings, Paystar::new)?,
        #[cfg(feature = "iran-ipg")]
        "aqayepardakht" => built::<crate::config::AqayepardakhtConfig, _>(
            name,
            json,
            settings,
            Aqayepardakht::new,
        )?,
        #[cfg(feature = "iran-ipg")]
        "bitpay" => built::<crate::config::BitpayConfig, _>(name, json, settings, Bitpay::new)?,
        #[cfg(feature = "iran-ipg")]
        "fanavacard" => {
            built::<crate::config::FanavacardConfig, _>(name, json, settings, Fanavacard::new)?
        }
        #[cfg(feature = "iran-ipg")]
        "omidpay" => built::<crate::config::OmidpayConfig, _>(name, json, settings, Omidpay::new)?,
        #[cfg(feature = "iran-ipg")]
        "rayanpay" => {
            built::<crate::config::RayanpayConfig, _>(name, json, settings, Rayanpay::new)?
        }
        #[cfg(feature = "iran-ipg")]
        "toman" => built::<crate::config::TomanConfig, _>(name, json, settings, Toman::new)?,
        #[cfg(feature = "iran-bnpl")]
        "azki" => built::<crate::config::AzkiConfig, _>(name, json, settings, Azki::new)?,
        #[cfg(feature = "iran-legacy")]
        "atipay" => built::<crate::config::AtipayConfig, _>(name, json, settings, Atipay::new)?,
        #[cfg(feature = "iran-legacy")]
        "daracard" => {
            built::<crate::config::DaracardConfig, _>(name, json, settings, Daracard::new)?
        }
        #[cfg(feature = "iran-legacy")]
        "digify" => built::<crate::config::DigifyConfig, _>(name, json, settings, Digify::new)?,
        #[cfg(feature = "iran-legacy")]
        "etebarino" => {
            built::<crate::config::EtebarinoConfig, _>(name, json, settings, Etebarino::new)?
        }
        #[cfg(feature = "iran-legacy")]
        "gooyapay" => {
            built::<crate::config::GooyapayConfig, _>(name, json, settings, Gooyapay::new)?
        }
        #[cfg(feature = "iran-legacy")]
        "irandargah" => {
            built::<crate::config::IranDargahConfig, _>(name, json, settings, IranDargah::new)?
        }
        #[cfg(feature = "iran-legacy")]
        "nextpay" => built::<crate::config::NextpayConfig, _>(name, json, settings, Nextpay::new)?,
        #[cfg(feature = "iran-legacy")]
        "panapal" => built::<crate::config::PanapalConfig, _>(name, json, settings, Panapal::new)?,
        #[cfg(feature = "iran-legacy")]
        "parspal" => built::<crate::config::ParspalConfig, _>(name, json, settings, Parspal::new)?,
        #[cfg(feature = "iran-legacy")]
        "payfa" => built::<crate::config::PayfaConfig, _>(name, json, settings, Payfa::new)?,
        #[cfg(feature = "iran-legacy")]
        "poolam" => built::<crate::config::PoolamConfig, _>(name, json, settings, Poolam::new)?,
        #[cfg(feature = "iran-legacy")]
        "refah" => built::<crate::config::RefahConfig, _>(name, json, settings, Refah::new)?,
        #[cfg(feature = "soap")]
        "saman" => built::<crate::config::SamanConfig, _>(name, json, settings, Saman::new)?,
        #[cfg(feature = "iran-legacy")]
        "sepordeh" => {
            built::<crate::config::SepordehConfig, _>(name, json, settings, Sepordeh::new)?
        }
        #[cfg(feature = "iran-legacy")]
        "shepa" => built::<crate::config::ShepaConfig, _>(name, json, settings, Shepa::new)?,
        #[cfg(feature = "soap")]
        "sizpay" => built::<crate::config::SizpayConfig, _>(name, json, settings, Sizpay::new)?,
        #[cfg(feature = "soap")]
        "yekpay" => built::<crate::config::YekpayConfig, _>(name, json, settings, Yekpay::new)?,
        #[cfg(feature = "international")]
        "adyen" => built::<crate::config::AdyenConfig, _>(name, json, settings, Adyen::new)?,
        #[cfg(feature = "international")]
        "lemonsqueezy" => {
            built::<crate::config::LemonSqueezyConfig, _>(name, json, settings, LemonSqueezy::new)?
        }
        #[cfg(feature = "international")]
        "mollie" => built::<crate::config::MollieConfig, _>(name, json, settings, Mollie::new)?,
        #[cfg(feature = "international")]
        "nowpayments" => {
            built::<crate::config::NowPaymentsConfig, _>(name, json, settings, NowPayments::new)?
        }
        #[cfg(feature = "international")]
        "paddle" => built::<crate::config::PaddleConfig, _>(name, json, settings, Paddle::new)?,
        #[cfg(feature = "international")]
        "paypal" => built::<crate::config::PaypalConfig, _>(name, json, settings, Paypal::new)?,
        #[cfg(feature = "international")]
        "paytabs" => built::<crate::config::PaytabsConfig, _>(name, json, settings, Paytabs::new)?,
        #[cfg(feature = "international")]
        "razorpay" => {
            built::<crate::config::RazorpayConfig, _>(name, json, settings, Razorpay::new)?
        }
        #[cfg(feature = "international")]
        "square" => built::<crate::config::SquareConfig, _>(name, json, settings, Square::new)?,
        #[cfg(feature = "international")]
        "stripe" => built::<crate::config::StripeConfig, _>(name, json, settings, Stripe::new)?,
        #[cfg(feature = "international")]
        "tap" => built::<crate::config::TapConfig, _>(name, json, settings, Tap::new)?,
        #[cfg(feature = "international")]
        "xendit" => built::<crate::config::XenditConfig, _>(name, json, settings, Xendit::new)?,
        other => {
            return Err(Error::config(format!(
                "`{other}` isn't a gateway this crate ships; pick one of {}",
                crate::config::GATEWAYS.join(", ")
            ))
            .with_gateway(other));
        }
    })
}

/// A gateway's driver built from its settings, as the application's environment gave them and as
/// JSON changed them.
#[cfg(any(
    feature = "iran-ipg",
    feature = "soap",
    feature = "iran-bnpl",
    feature = "iran-legacy",
    feature = "international"
))]
fn built<C, D>(
    name: &str,
    json: Option<&Value>,
    settings: &Settings,
    new: fn(C, &Settings) -> Result<D>,
) -> Result<Arc<dyn Driver>>
where
    C: crate::config::Overlaid + crate::config::JsonSettings + Clone + Send + Sync + 'static,
    D: Driver + 'static,
{
    let config = crate::config::resolved(name, json)?;

    Ok(Arc::new(new(config, settings)?) as Arc<dyn Driver>)
}

#[cfg(all(
    test,
    any(
        feature = "iran-ipg",
        feature = "soap",
        feature = "iran-bnpl",
        feature = "iran-legacy",
        feature = "international"
    )
))]
mod tests {
    use crate::drivers::testing::{settings, with_env};

    #[tokio::test]
    async fn every_gateway_the_features_ship_is_reachable_by_name() {
        with_env(Vec::<(String, String)>::new(), || async {
            let settings = settings();

            for name in crate::GATEWAYS.iter() {
                let error = super::driver(name, &settings)
                    .err()
                    .map(|error| error.to_string())
                    .unwrap_or_default();

                assert!(
                    !error.contains("isn't a gateway this crate ships"),
                    "`{name}` isn't wired: {error}"
                );
            }
            // A name this crate doesn't ship is refused.
            let error = super::driver("no-such-gateway", &settings).unwrap_err();
            assert!(error.to_string().contains("isn't a gateway"));
        })
        .await;
    }
}
