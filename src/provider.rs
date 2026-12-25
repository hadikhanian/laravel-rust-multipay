//! The package's gateway drivers and the provider that registers them.

use std::sync::Arc;

use laravel::config::{Config, Env};
use laravel::container::Registrar;
use laravel::foundation::ServiceProvider;

use crate::config::{LocalConfig, OfflineConfig, Settings};
use crate::fake::Fakes;
use crate::gateway::DriverRegistry;
use crate::guard::{IdempotencyStore, LaravelCacheIdempotencyStore};
use crate::telemetry::Observers;
use crate::token::{LaravelCacheTokenStore, TokenStore};

/// Registers the package's settings, its drivers and the services tests use.
///
/// ```no_run
/// use laravel::Application;
/// use laravel_multipay::MultipayServiceProvider;
///
/// let _app = Application::configure()
///     .with_providers(|providers| {
///         providers.add(MultipayServiceProvider);
///     })
///     .create();
/// ```
pub struct MultipayServiceProvider;

impl ServiceProvider for MultipayServiceProvider {
    fn config(&self, config: &mut Config, env: &Env) {
        config.set(Settings::from_env(env));
        config.set(LocalConfig::from_env(env));
        config.set(OfflineConfig::from_env(env));

        #[cfg(feature = "iran-ipg")]
        {
            config.set(crate::config::ZarinpalConfig::from_env(env));
            config.set(crate::config::SepConfig::from_env(env));
            config.set(crate::config::ZibalConfig::from_env(env));
            config.set(crate::config::VandarConfig::from_env(env));
            config.set(crate::config::SadadConfig::from_env(env));
            config.set(crate::config::SepehrConfig::from_env(env));
            config.set(crate::config::PasargadConfig::from_env(env));
            config.set(crate::config::IrankishConfig::from_env(env));
            config.set(crate::config::AsanpardakhtConfig::from_env(env));
            config.set(crate::config::PnaConfig::from_env(env));
            config.set(crate::config::JibitConfig::from_env(env));
            config.set(crate::config::PaypingConfig::from_env(env));
            config.set(crate::config::PaystarConfig::from_env(env));
            config.set(crate::config::AqayepardakhtConfig::from_env(env));
            config.set(crate::config::BitpayConfig::from_env(env));
            config.set(crate::config::FanavacardConfig::from_env(env));
            config.set(crate::config::OmidpayConfig::from_env(env));
            config.set(crate::config::RayanpayConfig::from_env(env));
            config.set(crate::config::TomanConfig::from_env(env));
        }
        #[cfg(feature = "soap")]
        {
            config.set(crate::config::BehpardakhtConfig::from_env(env));
            config.set(crate::config::ParsianConfig::from_env(env));
            config.set(crate::config::SamanConfig::from_env(env));
            config.set(crate::config::SizpayConfig::from_env(env));
            config.set(crate::config::YekpayConfig::from_env(env));
        }
        #[cfg(feature = "iran-legacy")]
        {
            config.set(crate::config::AtipayConfig::from_env(env));
            config.set(crate::config::DaracardConfig::from_env(env));
            config.set(crate::config::DigifyConfig::from_env(env));
            config.set(crate::config::EtebarinoConfig::from_env(env));
            config.set(crate::config::GooyapayConfig::from_env(env));
            config.set(crate::config::IranDargahConfig::from_env(env));
            config.set(crate::config::NextpayConfig::from_env(env));
            config.set(crate::config::PanapalConfig::from_env(env));
            config.set(crate::config::ParspalConfig::from_env(env));
            config.set(crate::config::PayfaConfig::from_env(env));
            config.set(crate::config::PoolamConfig::from_env(env));
            config.set(crate::config::RefahConfig::from_env(env));
            config.set(crate::config::SepordehConfig::from_env(env));
            config.set(crate::config::ShepaConfig::from_env(env));
        }
        #[cfg(feature = "iran-bnpl")]
        {
            config.set(crate::config::SnappPayConfig::from_env(env));
            config.set(crate::config::TorobPayConfig::from_env(env));
            config.set(crate::config::DigipayConfig::from_env(env));
            config.set(crate::config::DaricConfig::from_env(env));
            config.set(crate::config::TaraConfig::from_env(env));
            config.set(crate::config::VibeConfig::from_env(env));
            config.set(crate::config::MinipayConfig::from_env(env));
            config.set(crate::config::NopayConfig::from_env(env));
            config.set(crate::config::AzkiConfig::from_env(env));
        }
        #[cfg(feature = "international")]
        {
            config.set(crate::config::AdyenConfig::from_env(env));
            config.set(crate::config::LemonSqueezyConfig::from_env(env));
            config.set(crate::config::MollieConfig::from_env(env));
            config.set(crate::config::NowPaymentsConfig::from_env(env));
            config.set(crate::config::PaddleConfig::from_env(env));
            config.set(crate::config::PaypalConfig::from_env(env));
            config.set(crate::config::PaytabsConfig::from_env(env));
            config.set(crate::config::RazorpayConfig::from_env(env));
            config.set(crate::config::SquareConfig::from_env(env));
            config.set(crate::config::StripeConfig::from_env(env));
            config.set(crate::config::TapConfig::from_env(env));
            config.set(crate::config::XenditConfig::from_env(env));
        }
    }

    fn register(&self, app: &mut Registrar) {
        app.instance(Fakes::new());
        app.instance(Observers::new());
        app.instance(DriverRegistry::new());
        app.instance_as::<dyn TokenStore>(Arc::new(LaravelCacheTokenStore));
        app.instance_as::<dyn IdempotencyStore>(Arc::new(LaravelCacheIdempotencyStore));
    }

    async fn boot(&self, app: &laravel::container::Container) -> laravel::Result<()> {
        app.config()
            .section::<Settings>()
            .check()
            .map_err(laravel::Error::from)
    }
}

#[cfg(test)]
mod tests {
    use laravel::Application;

    use super::MultipayServiceProvider;
    use crate::{GATEWAYS, Settings};

    #[tokio::test]
    async fn the_provider_registers_the_settings_the_environment_names() {
        let app = Application::configure()
            .with_envs([
                ("MULTIPAY_GATEWAY", "offline"),
                ("MULTIPAY_TIMEOUT", "4"),
                (
                    "MULTIPAY_OFFLINE_CALLBACK_URL",
                    "https://shop.test/callback",
                ),
            ])
            .with_providers(|providers| {
                providers.add(MultipayServiceProvider);
            })
            .create();

        app.scope(async || {
            let config = laravel::config();
            let settings = config.section::<Settings>();

            assert_eq!(settings.gateway, "offline");
            assert_eq!(settings.timeout_seconds, 4);
            assert_eq!(GATEWAYS.first(), Some(&"local"));
            #[cfg(feature = "iran-ipg")]
            assert!(
                GATEWAYS.contains(&"zarinpal") && GATEWAYS.contains(&"sadad"),
                "the gateways built are {GATEWAYS:?}"
            );
            #[cfg(feature = "iran-legacy")]
            assert!(
                GATEWAYS.contains(&"atipay"),
                "the gateways built are {GATEWAYS:?}"
            );
            #[cfg(feature = "soap")]
            assert!(
                GATEWAYS.contains(&"sizpay"),
                "the gateways built are {GATEWAYS:?}"
            );
            #[cfg(feature = "iran-bnpl")]
            assert!(
                GATEWAYS.contains(&"azki"),
                "the gateways built are {GATEWAYS:?}"
            );
            assert!(settings.check().is_ok());
            assert!(crate::drivers::driver("stripe", settings).is_err());
            #[cfg(feature = "international")]
            assert!(
                GATEWAYS.contains(&"stripe") && GATEWAYS.contains(&"razorpay"),
                "the gateways built are {GATEWAYS:?}"
            );
            assert!(crate::drivers::driver("offline", settings).is_ok());
            assert!(
                crate::drivers::driver("local", settings).is_err(),
                "blocked in production by default"
            );
        })
        .await;
    }
}
