# laravel-rust-multipay

**English** · [فارسی](https://github.com/hadikhanian/laravel-rust-multipay/blob/main/README.fa.md)

[![CI](https://github.com/hadikhanian/laravel-rust-multipay/actions/workflows/ci.yml/badge.svg)](https://github.com/hadikhanian/laravel-rust-multipay/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/laravel-rust-multipay.svg)](https://crates.io/crates/laravel-rust-multipay)
[![docs.rs](https://docs.rs/laravel-rust-multipay/badge.svg)](https://docs.rs/laravel-rust-multipay)
[![license](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)
[![MSRV](https://img.shields.io/badge/MSRV-1.99-blue.svg)](https://github.com/hadikhanian/laravel-rust-multipay/blob/main/Cargo.toml)

Take and confirm online and offline payments from applications written with [Laravel for Rust](https://laravel.com/rust).

Every payment gateway speaks its own language: a different token, a different callback, its own idea of settling, reversing or refunding, and older Iranian banks that still answer in SOAP. This package puts 62 gateways — Iranian IPGs, buy-now-pay-later and credit providers, legacy and SOAP gateways, international, EU, MENA and crypto providers, and the built-in `local` and `offline` gateways — behind one small API: start a payment, confirm it, settle, refund, reverse, cancel, read its state, report a delivery, read a balance, and verify webhooks.

Each driver follows its provider's published API as of **December 2026**.

## Gateways

A capability a provider doesn't offer, or one its documentation doesn't describe, answers `Error::Unsupported`: before any request is sent and before any money moves.

Operations are named as the [`Capability`](https://docs.rs/laravel-rust-multipay/latest/laravel_multipay/enum.Capability.html) enum names them: `purchase`, `verify`, `settle`, `reverse`, `refund`, `cancel`, `status`, `eligible` (eligibility), `update` (cart updates), `deliver` (delivery report), `balance`, and `webhook` (webhook verification).

### Iranian IPGs (`iran-ipg`)

| Gateway | Provider | Capabilities |
|---|---|---|
| `zarinpal` | [Zarinpal](https://www.zarinpal.com) | purchase, verify |
| `sep` | [Saman Electronic Payment (SEP)](https://sep.shaparak.ir) | purchase, verify |
| `blupay` | [SEP BluePay](https://neo-pg.sep.ir) | purchase, verify |
| `zibal` | [Zibal](https://zibal.ir) | purchase, verify, settle, status |
| `vandar` | [Vandar](https://vandar.io) | purchase, verify |
| `sadad` | [Bank Melli (Sadad)](https://sadad.shaparak.ir) | purchase, verify |
| `sepehr` | [Bank Saderat (Sepehr)](https://sepehr.shaparak.ir) | purchase, verify |
| `pasargad` | [Bank Pasargad (PEP)](https://pep.shaparak.ir) | purchase, verify |
| `irankish` | [Iran Kish (Irankish)](https://ikc.shaparak.ir) | purchase, verify |
| `asanpardakht` | [Asan Pardakht](https://ipgrest.asanpardakht.ir) | purchase, verify, settle, reverse, cancel, status |
| `pna` | [Shaparak PNA](https://pna.shaparak.ir) | purchase, verify |
| `jibit` | [Jibit](https://jibit.ir) | purchase, verify |
| `payping` | [Payping](https://payping.ir) | purchase, verify |
| `paystar` | [Paystar](https://paystar.ir) | purchase, verify |
| `aqayepardakht` | [Aqaye Pardakht](https://aqayepardakht.ir) | purchase, verify |
| `bitpay` | [Bitpay](https://bitpay.ir) | purchase, verify |
| `fanavacard` | [Fanavacard](https://fcp.shaparak.ir) | purchase, verify, reverse |
| `omidpay` | [Omidpay (Sayancard)](https://sayancard.ir) | purchase, verify |
| `rayanpay` | [Rayanpay](https://rayanpay.com) | purchase, verify |
| `toman` | [Toman](https://toman.ir) | purchase, verify |

### Iranian BNPL & Credit (`iran-bnpl`)

| Gateway | Provider | Capabilities |
|---|---|---|
| `snapppay` | [SnappPay](https://snapppay.ir) | purchase, verify, settle, reverse, cancel, status, eligible, update |
| `torobpay` | [TorobPay](https://torobpay.com) | purchase, verify, settle, reverse, cancel, status, eligible, update |
| `digipay` | [Digipay](https://mydigipay.com) | purchase, verify, reverse, refund, status, deliver |
| `daric` | [OmidBoom Daric](https://omidboom.ir) | purchase, verify, refund, status, balance |
| `tara` | [Tara 360](https://pay.tara360.ir) | purchase, verify, status |
| `vibe` | [Vibe](https://credit.vibe.ir) | purchase, verify |
| `minipay` | [Minipay](https://minipay.me) | purchase, verify, status |
| `nopay` | [BMI NoPay](https://bmicc.ir) | purchase, verify |
| `azki` | [AzkiVam](https://azkivam.ir) | purchase, verify |

### Legacy gateways (`iran-legacy`)

| Gateway | Provider | Capabilities |
|---|---|---|
| `atipay` | [Atipay](https://atipay.net) | purchase, verify |
| `daracard` | [Dara Card](https://ipg.daracard.co) | purchase, verify |
| `digify` | [Digify (Digikala checkout)](https://docs.rs/laravel-rust-multipay/latest/laravel_multipay/drivers/digify/index.html) | purchase, verify |
| `etebarino` | [Etebarino](https://etebarino.com) | purchase, verify |
| `gooyapay` | [Gooyapay](https://gooyapay.ir) | purchase, verify |
| `irandargah` | [Dargaah](https://dargaah.com) | purchase, verify |
| `nextpay` | [Nextpay](https://nextpay.org) | purchase, verify |
| `panapal` | [Paanapardakht](https://paanapardakht.com) | purchase, verify |
| `parspal` | [Parspal](https://parspal.com) | purchase, verify |
| `payfa` | [Payfa](https://payfa.com) | purchase, verify |
| `poolam` | [Poolam](https://poolam.ir) | purchase, verify |
| `refah` | [Refah](https://pna.shaparak.ir/refui) | purchase, verify |
| `sepordeh` | [Sepordeh](https://sepordeh.com) | purchase, verify |
| `shepa` | [Shepa](https://shepa.com) | purchase, verify |

### SOAP gateways (`soap`)

| Gateway | Provider | Capabilities |
|---|---|---|
| `behpardakht` | [Behpardakht (Mellat)](https://bpm.shaparak.ir) | purchase, verify, reverse |
| `parsian` | [Parsian (PEC)](https://pec.shaparak.ir) | purchase, verify, reverse |
| `saman` | [Saman (SEP)](https://sep.shaparak.ir) | purchase, verify |
| `sizpay` | [Sizpay](https://rt.sizpay.com) | purchase, verify |
| `yekpay` | [Yekpay](https://gate.yekpay.com) | purchase, verify |

### International / EU / MENA / Crypto (`international`)

| Gateway | Provider | Capabilities |
|---|---|---|
| `adyen` | [Adyen](https://www.adyen.com) | purchase, verify, refund, status, webhook |
| `lemonsqueezy` | [Lemon Squeezy](https://www.lemonsqueezy.com) | purchase, verify, status, webhook |
| `mollie` | [Mollie](https://www.mollie.com) | purchase, verify, refund, cancel, status |
| `nowpayments` | [NOWPayments](https://nowpayments.io) | purchase, verify, status, webhook |
| `paddle` | [Paddle](https://www.paddle.com) | purchase, verify, refund, status, webhook |
| `paypal` | [PayPal](https://www.paypal.com) | purchase, verify, refund, status |
| `paytabs` | [PayTabs](https://paytabs.com) | purchase, verify, refund, status, webhook |
| `razorpay` | [Razorpay](https://razorpay.com) | purchase, verify, refund, status, webhook |
| `square` | [Square](https://squareup.com) | purchase, verify, refund, status, webhook |
| `stripe` | [Stripe](https://stripe.com) | purchase, verify, refund, status, webhook |
| `tap` | [Tap Payments](https://www.tap.company) | purchase, verify, refund, status, webhook |
| `xendit` | [Xendit](https://xendit.co) | purchase, verify, status, webhook |

### Built-in

| Gateway | Provider | Capabilities |
|---|---|---|
| `local` | A local payment page that pays without money | purchase, verify |
| `offline` | Card-to-card instructions the buyer pays outside the application | purchase, verify |

The default gateway is `local`. It refuses to run in production unless `MULTIPAY_ALLOW_LOCAL_IN_PRODUCTION=true`, and `offline` renders the account or card the buyer sends money to.

## Install

```sh
cargo add laravel-rust-multipay
```

Every feature is on by default. An application that only needs some gateway groups can turn the rest off:

| Feature | Gateways | Notes |
|---|---|---|
| `iran-ipg` | 20 Iranian IPGs | |
| `iran-bnpl` | 9 Iranian BNPL and credit gateways | |
| `iran-legacy` | 14 legacy Iranian gateways | |
| `soap` | 5 SOAP gateways | Also gates the `roxmltree` XML reader |
| `international` | 12 international, MENA and crypto gateways | |
| `all` | All of the above | Default |

```sh
cargo add laravel-rust-multipay --no-default-features --features iran-ipg,soap
# or pick one group:
cargo add laravel-rust-multipay --features international --no-default-features
```

`local` and `offline` are always built.

Register the package's provider, which puts the settings in the application's configuration and registers its services:

```rust
use laravel::Application;
use laravel_multipay::MultipayServiceProvider;

let app = Application::configure()
    .with_providers(|providers| {
        providers.add(MultipayServiceProvider);
    })
    .create();
```

Set one gateway's credentials, its callback address, and the default gateway:

```dotenv
MULTIPAY_GATEWAY=zarinpal
MULTIPAY_ZARINPAL_MERCHANT_ID=your-merchant-id
MULTIPAY_ZARINPAL_CALLBACK_URL=https://shop.example/payments/callback
```

## Quick start

```rust
use laravel_multipay::{Callback, Currency, Invoice, Money, PaymentAction, VerifyRequest, multipay};

let invoice = Invoice::new()
    .amount(Money::from_minor(12_500_000, Currency::Irr))
    .transaction_id("order-1042");

// Start a payment. The default gateway answers unless another is named.
let purchase = multipay::via("zarinpal").purchase(invoice.clone()).await?;
let transaction_id = purchase.transaction_id.clone();

match &purchase.action {
    PaymentAction::Redirect(url) => {
        // Send the browser to the gateway's page.
        let _ = url;
    }
    PaymentAction::PostForm { url, fields, cancel_url } => {
        // Post these hidden fields to `url`, or render a page with `purchase.action.render_html()?`.
        let _ = (url, fields, cancel_url);
    }
    PaymentAction::OfflineInstructions(instructions) => {
        // Show the buyer how to pay outside the gateway.
        let _ = instructions;
    }
    PaymentAction::ClientSecret(secret) => {
        // Hand the secret to the application's own payment form.
        let _ = secret;
    }
}

// When the gateway sends the buyer back, build a callback from the request.
let callback = Callback::from_query("Authority=A00000000000000000000000000000000000&Status=OK");
let transaction_id = multipay::via("zarinpal").extract_transaction_id(&callback).await?;

// Confirm the payment. The invoiced amount is the expected one.
let receipt = multipay::via("zarinpal")
    .verify(VerifyRequest::new(transaction_id, callback).with_invoice(invoice))
    .await?;

assert!(receipt.reference_id.is_some());
```

- The **callback** is built from the request the application received — `Callback::from_query`, `Callback::from_form`, `Callback::from_json`, `Callback::from_headers` — rather than read from global state.
- `PaymentAction::render_html()` renders an escaped redirect or form page; it refuses addresses that aren't `http://` or `https://`.
- `verify` checks that the callback names the payment being confirmed and that the paid amount matches the invoice; a mismatch is an `ErrorKind::AmountMismatch`.
- `Invoice::idempotency_key` makes a retried `purchase` return the first payment instead of starting another, and `Invoice::subject` binds the payment to an order so another order can't confirm it (`VerifyRequest::subject` checks the same binding).
- Every other operation goes through the same facade: `settle`, `reverse`, `refund`, `cancel`, `status`, `eligible`, `update`, `deliver`, `balance`, `verify_webhook`, and `extract_transaction_id`.
- `multipay::keep(&token)` and `multipay::take(gateway, transaction_id)` keep a payment's invoice between purchase and the callback in the application's cache, reading it once.

## Configuration

| Variable | Default | Meaning |
|---|---|---|
| `MULTIPAY_GATEWAY` | `local` | The gateway a payment uses when it names none |
| `MULTIPAY_TIMEOUT` | `15` | Seconds one request to a gateway may take |
| `MULTIPAY_TOKEN_TTL` | `1800` | Seconds a payment's invoice is kept between purchase and callback |
| `MULTIPAY_GUARD_TTL` | `604800` | Seconds the guard keeps idempotency, binding, verification and webhook records |
| `MULTIPAY_LOCK_TTL` | `60` | Seconds a guard's lock or in-flight purchase claim lasts |
| `APP_ENV` | `production` | The environment the application runs in |
| `MULTIPAY_ALLOW_LOCAL_IN_PRODUCTION` | `false` | Whether `local` may run in production |

Each gateway has its own `<Driver>Config` settings struct (`ZarinpalConfig`, `StripeConfig`, `AdyenConfig`, …), whose fields are read from `MULTIPAY_<DRIVER>_<FIELD>` variables. A missing credential leaves its gateway unusable; it never stops the application from booting. `Settings::check()` refuses values the package can't work with when the application starts.

Credentials are wrapped in `Secret`: `Debug` prints `[REDACTED]`, and the value is wiped on drop.

### Gateway settings

| Gateway | `MULTIPAY_…` variables |
|---|---|
| `local` | `LOCAL_CALLBACK_URL`, `LOCAL_TITLE`, `LOCAL_DESCRIPTION`, `LOCAL_ORDER_LABEL`, `LOCAL_AMOUNT_LABEL`, `LOCAL_PAY_BUTTON`, `LOCAL_CANCEL_BUTTON` |
| `offline` | `OFFLINE_CALLBACK_URL`, `OFFLINE_TITLE`, `OFFLINE_DESCRIPTION`, `OFFLINE_CARD_DATA`, `OFFLINE_MOBILE`, `OFFLINE_ORDER_LABEL`, `OFFLINE_AMOUNT_LABEL`, `OFFLINE_PAY_BUTTON`, `OFFLINE_CANCEL_BUTTON` |
| `zarinpal` | `ZARINPAL_MERCHANT_ID`, `ZARINPAL_MODE`, `ZARINPAL_CALLBACK_URL`, `ZARINPAL_DESCRIPTION` |
| `sep`, `blupay` | `SEP_TERMINAL_ID`, `SEP_CALLBACK_URL`, `SEP_DESCRIPTION` |
| `zibal` | `ZIBAL_MERCHANT_ID`, `ZIBAL_MODE`, `ZIBAL_CALLBACK_URL`, `ZIBAL_DESCRIPTION` |
| `vandar` | `VANDAR_API_KEY`, `VANDAR_CALLBACK_URL`, `VANDAR_DESCRIPTION` |
| `sadad` | `SADAD_KEY`, `SADAD_MERCHANT_ID`, `SADAD_TERMINAL_ID`, `SADAD_MODE`, `SADAD_PAYMENT_IDENTITY`, `SADAD_CALLBACK_URL`, `SADAD_DESCRIPTION` |
| `sepehr` | `SEPEHR_TERMINAL_ID`, `SEPEHR_CALLBACK_URL`, `SEPEHR_DESCRIPTION` |
| `pasargad` | `PASARGAD_USERNAME`, `PASARGAD_PASSWORD`, `PASARGAD_TERMINAL_CODE`, `PASARGAD_CALLBACK_URL` |
| `irankish` | `IRANKISH_TERMINAL_ID`, `IRANKISH_PASSWORD`, `IRANKISH_ACCEPTOR_ID`, `IRANKISH_PRIVATE_KEY`, `IRANKISH_CALLBACK_URL`, `IRANKISH_DESCRIPTION` |
| `asanpardakht` | `ASANPARDAKHT_USERNAME`, `ASANPARDAKHT_PASSWORD`, `ASANPARDAKHT_MERCHANT_CONFIG_ID`, `ASANPARDAKHT_CALLBACK_URL`, `ASANPARDAKHT_DESCRIPTION` |
| `pna` | `PNA_CORPORATION_PIN`, `PNA_CALLBACK_URL`, `PNA_DESCRIPTION` |
| `jibit` | `JIBIT_API_KEY`, `JIBIT_API_SECRET`, `JIBIT_CALLBACK_URL`, `JIBIT_DESCRIPTION` |
| `payping` | `PAYPING_MERCHANT_ID`, `PAYPING_CALLBACK_URL`, `PAYPING_DESCRIPTION` |
| `paystar` | `PAYSTAR_GATEWAY_ID`, `PAYSTAR_SIGN_KEY`, `PAYSTAR_CALLBACK_URL`, `PAYSTAR_DESCRIPTION` |
| `aqayepardakht` | `AQAYEPARDAKHT_PIN`, `AQAYEPARDAKHT_MODE`, `AQAYEPARDAKHT_CALLBACK_URL`, `AQAYEPARDAKHT_DESCRIPTION`, `AQAYEPARDAKHT_MOBILE`, `AQAYEPARDAKHT_EMAIL` |
| `bitpay` | `BITPAY_API_TOKEN`, `BITPAY_CALLBACK_URL`, `BITPAY_DESCRIPTION` |
| `fanavacard` | `FANAVACARD_USERNAME`, `FANAVACARD_PASSWORD`, `FANAVACARD_CALLBACK_URL` |
| `omidpay` | `OMIDPAY_USERNAME`, `OMIDPAY_MERCHANT_ID`, `OMIDPAY_PASSWORD`, `OMIDPAY_CALLBACK_URL`, `OMIDPAY_DESCRIPTION` |
| `rayanpay` | `RAYANPAY_USERNAME`, `RAYANPAY_CLIENT_ID`, `RAYANPAY_PASSWORD`, `RAYANPAY_CALLBACK_URL` |
| `toman` | `TOMAN_SHOP_SLUG`, `TOMAN_AUTH_CODE` |
| `snapppay` | `SNAPPPAY_USERNAME`, `SNAPPPAY_PASSWORD`, `SNAPPPAY_CLIENT_ID`, `SNAPPPAY_CLIENT_SECRET`, `SNAPPPAY_CALLBACK_URL`, `SNAPPPAY_API_URL` |
| `torobpay` | `TOROBPAY_USERNAME`, `TOROBPAY_PASSWORD`, `TOROBPAY_CLIENT_ID`, `TOROBPAY_CLIENT_SECRET`, `TOROBPAY_CALLBACK_URL`, `TOROBPAY_API_URL` |
| `digipay` | `DIGIPAY_USERNAME`, `DIGIPAY_PASSWORD`, `DIGIPAY_CLIENT_ID`, `DIGIPAY_CLIENT_SECRET`, `DIGIPAY_CALLBACK_URL`, `DIGIPAY_TICKET_TYPE` |
| `daric` | `DARIC_API_KEY`, `DARIC_USERNAME`, `DARIC_PASSWORD`, `DARIC_CALLBACK_URL`, `DARIC_MERCHANT_CODE_ONLINE`, `DARIC_MERCHANT_GROUP_ID`, `DARIC_PROVINCE_ID`, `DARIC_CITY`, `DARIC_WALLET_CODE`, `DARIC_MOBILE` |
| `tara` | `TARA_USERNAME`, `TARA_PASSWORD`, `TARA_SERVICE_ID`, `TARA_GROUP`, `TARA_GROUP_TITLE`, `TARA_CALLBACK_URL` |
| `vibe` | `VIBE_API_KEY`, `VIBE_CALLBACK_URL` |
| `minipay` | `MINIPAY_API_TOKEN`, `MINIPAY_CALLBACK_URL`, `MINIPAY_API_URL` |
| `nopay` | `NOPAY_USERNAME`, `NOPAY_PASSWORD`, `NOPAY_MERCHANT_NUMBER`, `NOPAY_PRIVATE_KEY`, `NOPAY_PUBLIC_KEY`, `NOPAY_CALLBACK_URL`, `NOPAY_API_URL` |
| `azki` | `AZKI_MERCHANT_ID`, `AZKI_KEY`, `AZKI_CALLBACK_URL`, `AZKI_FALLBACK_URL`, `AZKI_DESCRIPTION` |
| `atipay` | `ATIPAY_API_KEY`, `ATIPAY_CALLBACK_URL` |
| `daracard` | `DARACARD_MERCHANT_ID`, `DARACARD_TERMINAL_ID`, `DARACARD_ORDER_ID`, `DARACARD_CALLBACK_URL` |
| `digify` | `DIGIFY_BASE_URL`, `DIGIFY_API_KEY`, `DIGIFY_CALLBACK_URL` |
| `etebarino` | `ETEBARINO_MERCHANT_ID`, `ETEBARINO_TERMINAL_ID`, `ETEBARINO_USERNAME`, `ETEBARINO_PASSWORD`, `ETEBARINO_CALLBACK_URL` |
| `gooyapay` | `GOOYAPAY_MERCHANT_ID`, `GOOYAPAY_CALLBACK_URL` |
| `irandargah` | `IRANDARGAH_MERCHANT_ID`, `IRANDARGAH_SANDBOX`, `IRANDARGAH_CALLBACK_URL` |
| `nextpay` | `NEXTPAY_MERCHANT_ID`, `NEXTPAY_CALLBACK_URL` |
| `panapal` | `PANAPAL_MERCHANT_ID`, `PANAPAL_CALLBACK_URL` |
| `parspal` | `PARSPAL_MERCHANT_ID`, `PARSPAL_SANDBOX`, `PARSPAL_CALLBACK_URL` |
| `payfa` | `PAYFA_API_KEY`, `PAYFA_CALLBACK_URL` |
| `poolam` | `POOLAM_MERCHANT_ID`, `POOLAM_CALLBACK_URL` |
| `refah` | `REFAH_USERNAME`, `REFAH_PASSWORD`, `REFAH_TERMINAL_NUMBER`, `REFAH_CALLBACK_URL`, `REFAH_DESCRIPTION` |
| `sepordeh` | `SEPORDEH_MERCHANT_ID`, `SEPORDEH_MODE`, `SEPORDEH_CALLBACK_URL`, `SEPORDEH_DESCRIPTION` |
| `shepa` | `SHEPA_MERCHANT_ID`, `SHEPA_SANDBOX`, `SHEPA_CALLBACK_URL` |
| `behpardakht` | `BEHPARDAKHT_TERMINAL_ID`, `BEHPARDAKHT_USERNAME`, `BEHPARDAKHT_PASSWORD`, `BEHPARDAKHT_CALLBACK_URL`, `BEHPARDAKHT_DESCRIPTION`, `BEHPARDAKHT_CUMULATIVE_DYNAMIC_PAY` |
| `parsian` | `PARSIAN_MERCHANT_ID`, `PARSIAN_CALLBACK_URL`, `PARSIAN_DESCRIPTION` |
| `saman` | `SAMAN_MERCHANT_ID`, `SAMAN_PASSWORD`, `SAMAN_CALLBACK_URL` |
| `sizpay` | `SIZPAY_MERCHANT_ID`, `SIZPAY_TERMINAL_ID`, `SIZPAY_USERNAME`, `SIZPAY_PASSWORD`, `SIZPAY_SIGN_DATA`, `SIZPAY_CALLBACK_URL` |
| `yekpay` | `YEKPAY_MERCHANT_ID`, `YEKPAY_FROM_CURRENCY_CODE`, `YEKPAY_TO_CURRENCY_CODE`, `YEKPAY_CALLBACK_URL`, `YEKPAY_DESCRIPTION` |
| `adyen` | `ADYEN_API_KEY`, `ADYEN_MERCHANT_ACCOUNT`, `ADYEN_ENVIRONMENT`, `ADYEN_LIVE_URL_PREFIX`, `ADYEN_CALLBACK_URL`, `ADYEN_HMAC_KEY` |
| `lemonsqueezy` | `LEMONSQUEEZY_API_KEY`, `LEMONSQUEEZY_CALLBACK_URL`, `LEMONSQUEEZY_WEBHOOK_SECRET` |
| `mollie` | `MOLLIE_API_KEY`, `MOLLIE_CALLBACK_URL` |
| `nowpayments` | `NOWPAYMENTS_API_KEY`, `NOWPAYMENTS_IPN_SECRET`, `NOWPAYMENTS_CALLBACK_URL`, `NOWPAYMENTS_IPN_URL` |
| `paddle` | `PADDLE_API_KEY`, `PADDLE_SANDBOX`, `PADDLE_CALLBACK_URL`, `PADDLE_WEBHOOK_SECRET` |
| `paypal` | `PAYPAL_CLIENT_ID`, `PAYPAL_CLIENT_SECRET`, `PAYPAL_MODE`, `PAYPAL_CALLBACK_URL` |
| `paytabs` | `PAYTABS_SERVER_KEY`, `PAYTABS_PROFILE_NUMBER`, `PAYTABS_REGION`, `PAYTABS_CALLBACK_URL` |
| `razorpay` | `RAZORPAY_KEY_ID`, `RAZORPAY_KEY_SECRET`, `RAZORPAY_MODE`, `RAZORPAY_CALLBACK_URL`, `RAZORPAY_WEBHOOK_SECRET` |
| `square` | `SQUARE_ACCESS_TOKEN`, `SQUARE_LOCATION_ID`, `SQUARE_CALLBACK_URL`, `SQUARE_WEBHOOK_URL`, `SQUARE_WEBHOOK_SIGNATURE_KEY` |
| `stripe` | `STRIPE_SECRET_KEY`, `STRIPE_CALLBACK_URL`, `STRIPE_CANCEL_URL`, `STRIPE_WEBHOOK_SECRET`, `STRIPE_PAYMENT_INTENTS` |
| `tap` | `TAP_SECRET_KEY`, `TAP_CALLBACK_URL`, `TAP_WEBHOOK_SECRET` |
| `xendit` | `XENDIT_SECRET_KEY`, `XENDIT_CALLBACK_URL`, `XENDIT_WEBHOOK_TOKEN` |

The whole section can also be replaced in code:

```rust
laravel::Application::configure().with_config(|config, env| {
    let mut multipay = laravel_multipay::Settings::from_env(env);
    multipay.gateway = "offline".into();
    config.set(multipay);
});
```

### Dynamic and tenant configuration

A payment can run with settings from a tenant's row in a database. `with_json_config` takes the JSON form of `Settings` plus a `gateways` map keyed by gateway name, whose keys are that gateway's own settings struct (`ZarinpalConfig`, `StripeConfig`, …). A field the JSON leaves out keeps the application's value, and a field name the gateway doesn't know fails that payment with `ErrorKind::Config` rather than silently keeping a value:

```rust
use laravel_multipay::multipay;

let payment = multipay::with_json_config(r#"{
    "gateway": "zarinpal",
    "timeout_seconds": 10,
    "gateways": {
        "zarinpal": {
            "merchant_id": "tenant-merchant-id",
            "mode": "sandbox",
            "description": "Order 1042"
        }
    }
}"#)?;

let purchase = payment.purchase(invoice).await?;
```

- `multipay::with_config(settings)` uses a `Settings` value directly.
- `payment.callback_url("https://tenant.example/callback")` returns the buyer to an address other than the configured one.
- Each gateway's settings struct is available as `laravel_multipay::config::<Driver>Config`, such as `ZarinpalConfig` or `StripeConfig`.

## Errors and uncertainty

`Error` says what went wrong (`message()`), at which step (`stage()`), through which gateway (`gateway()`), with the gateway's own code (`provider_code()`), the transaction id (`transaction_id()`), and the HTTP status (`http_status()`). The error behind it stays in the error chain.

| Question | Answer |
|---|---|
| `is_uncertain()` | `ErrorKind::Uncertain`. At `verify`, `settle`, `refund` and `reverse`, a dropped connection, an unreadable answer, or a `408`, `409` or `5xx` status can mean the gateway already moved the money. The payment isn't failed: read its state with `status`, or settle it by hand, before the order moves on. Never retry it blindly. |
| `is_already_verified()` | `ErrorKind::AlreadyVerified`. Confirmation ran twice and found the payment confirmed; don't deliver twice. |
| `is_user_cancelled()` | `ErrorKind::UserCancelled`. The buyer left the gateway without paying. |
| `is_retryable()` | `ErrorKind::Transient`, `ErrorKind::RateLimited` or `ErrorKind::ConcurrentRequest`. Asking again can give another answer. |
| `is_permanent()` | Neither retryable nor uncertain: the same call with the same input fails the same way. |
| `is_concurrent()` | `ErrorKind::ConcurrentRequest`. Another request for the same payment is already running; wait briefly and ask again. |
| `is_conflict()` | `ErrorKind::IdempotencyConflict`. The idempotency key, subject or gateway reference belongs to another payment. |
| `is_duplicate_webhook()` | `ErrorKind::DuplicateWebhook`. The webhook event was already accepted. |

`ErrorKind` is one of `Config`, `Validation`, `Unsupported`, `UserCancelled`, `Refused`, `AlreadyVerified`, `AmountMismatch`, `Uncertain`, `RateLimited`, `Transient`, `AuthFailed`, `WebhookInvalid`, `ProductionGuard`, `ConcurrentRequest`, `IdempotencyConflict` and `DuplicateWebhook`.

`error.report()` returns an `ErrorReport`, a serializable record of those fields with `retryable` and `uncertain` flags. It never holds a credential or a card number, so it can be stored in an error table or sent to an alerting service. The library never retries, waits or polls on its own; that belongs to the application's queue or job, which knows the order's state.

## Concurrency, idempotency and replay

The crate guards the races around one payment before and after the gateway answers, as **Layer A** (see
[ADR 0004](https://github.com/hadikhanian/laravel-rust-multipay/blob/main/docs/adr/0004-idempotency-and-concurrency-guard.md)):

- **Purchase** claims the invoice's `idempotency_key` atomically as in-flight. A second caller gets
  `ConcurrentRequest`; a completed retry with the same fingerprint (gateway, amount, currency, callback
  URL, subject, invoice transaction id) returns the stored `PurchaseResult` without calling the
  gateway; a different fingerprint gets `IdempotencyConflict`. A non-uncertain failure releases the
  claim so a retry can start again.
- **Binding** is stored on every successful purchase: the gateway transaction id, the invoiced amount
  and the `subject`. `verify` refuses a request whose `subject` differs before any gateway call and
  inherits the bound amount when the request names none, so amount tampering is still caught.
- **Verify** takes a single-flight lock per gateway transaction id. Losers read the ledger and get
  `AlreadyVerified`, `Uncertain` or `ConcurrentRequest`. Once verified, a second call is refused even
  against a gateway whose verify is an idempotent `GET`. An uncertain outcome writes `Uncertain` and
  blocks blind reverification; settle it with `status` or by hand.
- **Gateway reference** (`Receipt::reference_id`) is claimed for one transaction id, so a bank
  reference reported for two payments gets `IdempotencyConflict`.
- **Webhook** events are claimed once by `event_id`, or by a hash of gateway, event type, transaction
  id, reference id and raw body when the gateway sends no id; a replay is `DuplicateWebhook`.
- **Kept token** `take` claims the token atomically before reading and deleting it, and `put` refuses
  to replace a kept payment's invoice with another one.

Every claim is an atomic cache `add` (`SET NX EX` on Redis, compare-and-swap on the memory driver), so
`LaravelCacheIdempotencyStore` must use a shared cache to hold across processes; `MemoryIdempotencyStore`
covers one process and tests.

**Layer B** is the application's PostgreSQL schema, which outlives a cache flush. Add these constraints
and use the atomic state transition:

```sql
-- One payment row per gateway transaction, and one reference per payment.
CREATE UNIQUE INDEX payments_gateway_transaction
    ON payments (gateway, transaction_id);
CREATE UNIQUE INDEX payments_gateway_reference
    ON payments (gateway, reference_id) WHERE reference_id IS NOT NULL;
CREATE UNIQUE INDEX orders_idempotency_key
    ON orders (idempotency_key) WHERE idempotency_key IS NOT NULL;
CREATE UNIQUE INDEX webhook_events_gateway_event
    ON webhook_events (gateway, event_id) WHERE event_id IS NOT NULL;

-- Only one worker moves an order from one state to the next.
UPDATE orders
   SET status = 'processing', updated_at = now()
 WHERE id = $1 AND status = 'pending'
RETURNING id;
```

What the host application must do:

1. Point `LaravelCacheIdempotencyStore` at a shared cache (Redis or the database cache) so the guard holds across processes.
2. Insert the order and payment rows — with their `subject` and `idempotency_key` — before calling `purchase`.
3. Enforce the `UNIQUE` indexes above in PostgreSQL, so a cache flush or eviction cannot let a duplicate through.
4. Commit the webhook row and the order's state change in one database transaction; move the order only when `UPDATE ... RETURNING` returns a row.

The rationale is in [ADR 0004](https://github.com/hadikhanian/laravel-rust-multipay/blob/main/docs/adr/0004-idempotency-and-concurrency-guard.md).

## Webhooks

A webhook is checked over the body exactly as it arrived. Build a `Callback` with the request's headers and raw body, and call `verify_webhook`:

```rust
use laravel_multipay::{Callback, PaymentStatus, multipay};

let callback = Callback::new()
    .with_headers(headers.iter().map(|(name, value)| (name.clone(), value.clone())))
    .with_raw_body(body);

let event = multipay::via("stripe").verify_webhook(callback).await?;

match event.status {
    PaymentStatus::Paid => {
        // Mark the order paid; the guard rejects a replayed event with DuplicateWebhook.
    }
    _ => {}
}
```

`verify_webhook` returns a `WebhookEvent` with the gateway's `event_id` when it sends one, its `event_type`, the payment's `transaction_id` when the body names one, the mapped `status`, and the parsed `payload`. A bad signature, body or timestamp is `ErrorKind::WebhookInvalid` at `Stage::Webhook`; an unset secret is `ErrorKind::Config`. A replayed event is `ErrorKind::DuplicateWebhook` at `Stage::Webhook` (see [Concurrency, idempotency and replay](#concurrency-idempotency-and-replay)).

| Gateway | Secret | Header / signature | How it is checked |
|---|---|---|---|
| `stripe` | `MULTIPAY_STRIPE_WEBHOOK_SECRET` | `Stripe-Signature` | HMAC-SHA256 over `"{t}.{body}"` as raw bytes; `v1` hex signatures, timestamp within 5 minutes |
| `paddle` | `MULTIPAY_PADDLE_WEBHOOK_SECRET` | `Paddle-Signature` | HMAC-SHA256 over `"{ts}:{body}"`; `h1` hex signatures, timestamp within 5 seconds |
| `nowpayments` | `MULTIPAY_NOWPAYMENTS_IPN_SECRET` | `x-nowpayments-sig` | HMAC-SHA512 over compact JSON with every object's keys sorted recursively (as NOWPayments' own JavaScript SDK writes it); `transaction_id` is the `order_id` or `payment_id` |
| `paytabs` | server key (`MULTIPAY_PAYTABS_SERVER_KEY`) | `signature` | HMAC-SHA256 hex over the raw body; `payment_result.transaction_time` within 5 minutes |
| `tap` | `MULTIPAY_TAP_WEBHOOK_SECRET` (falls back to `MULTIPAY_TAP_SECRET_KEY`) | `hashstring` | HMAC-SHA256 hex over Tap's canonical labelled field string (`x_id`…`x_created`, amount at the currency's standard decimals); `transaction.created` within 5 minutes |
| `square` | `MULTIPAY_SQUARE_WEBHOOK_SIGNATURE_KEY`, `MULTIPAY_SQUARE_WEBHOOK_URL` | `x-square-hmacsha256-signature` | HMAC-SHA256 base64 over the notification URL followed by the raw body; `created_at` within 5 minutes |
| `razorpay` | `MULTIPAY_RAZORPAY_WEBHOOK_SECRET` | `X-Razorpay-Signature` | HMAC-SHA256 hex over the raw body; `created_at` within 5 minutes |
| `xendit` | `MULTIPAY_XENDIT_WEBHOOK_TOKEN` | `x-callback-token` | Constant-time equality with the configured token; timestamps in `paid_at` or `updated` within 5 minutes |
| `adyen` | `MULTIPAY_ADYEN_HMAC_KEY` | `additionalData.hmacSignature` in the body | Base64 HMAC-SHA256 over Adyen's colon-joined field list, using the hex-decoded key; every `NotificationRequestItem` is checked; `eventDate` within 5 minutes; status from `eventCode` and `success` |
| `lemonsqueezy` | `MULTIPAY_LEMONSQUEEZY_WEBHOOK_SECRET` | `X-Signature` | HMAC-SHA256 hex over the raw body; `updated_at` or `created_at` within 5 minutes |

Pass the raw body through untouched: re-encoding JSON changes the bytes a signature covers. Map the result to the application's own state by `event.status` (`Paid`, `Refunded`, `Cancelled`, `Failed`, `Pending`, `Unknown`), and use the gateway's `transaction_id` to match the saved payment.

## Testing

`fake()` stands in for every gateway and records what the application did, with no key and no real request:

```rust
use laravel_multipay::{Callback, Currency, Invoice, Money, VerifyRequest, fake, multipay};

let stand_in = fake().await;
let invoice = Invoice::new().amount(Money::from_minor(12_500, Currency::Irr));

let purchase = multipay::purchase(invoice.clone()).await?;
let receipt = multipay::verify(
    VerifyRequest::new(
        purchase.transaction_id.clone(),
        Callback::from_query(&format!("transactionId={}", purchase.transaction_id)),
    )
    .with_invoice(invoice),
)
.await?;

stand_in
    .assert_purchased(|invoice| invoice.total().unwrap().minor() == 12_500)
    .assert_verified(&purchase.transaction_id);
let calls = stand_in.calls();

// Script any answer a test needs.
stand_in.on_verify_receipt(receipt);
stand_in.on_verify_already_verified();
stand_in.on_verify_uncertain();
stand_in.on_verify_refused();
stand_in.on_verify_cancelled();
stand_in.on_error(
    laravel_multipay::Error::new(laravel_multipay::ErrorKind::RateLimited, laravel_multipay::Stage::Status, "slow down")
        .with_http_status(429),
);
```

The recording belongs to one application and stops when the fake is dropped. `assert_purchased`, `assert_verified`, `assert_settled`, `assert_refunded`, `assert_nothing_called` and `purchases()` cover what ran; `on_purchase`, `on_verify_*` and `on_error` script the answers.

## فارسی (درگاه‌های پرداخت ایرانی و بین‌المللی)

پکیج جامع اتصال به ۶۲ درگاه پرداخت بانکی، خرید اقساطی (BNPL)، کیف پول اعتباری و درگاه‌های بین‌المللی برای Laravel for Rust با پشتیبانی از ریال و تومان، گارد اتمیک هم‌زمانی و تایید وب‌هوک.
برای راهنمای کامل به [مستندات کامل فارسی](https://github.com/hadikhanian/laravel-rust-multipay/blob/main/README.fa.md) مراجعه کنید.

- **درگاه‌های بانکی و پرداخت‌یار ایران (`iran-ipg` و `soap`)**: زرین پال، زیبال، سپ (سامان الکترونیک)، سامان (SOAP)، بلو پی، وندار، به پرداخت ملت، پارسیان، سداد (بانک ملی)، سپهر (بانک صادرات)، پاسارگاد، ایران کیش، آسان پرداخت، پرداخت نوین، جیبیت، پی پینگ، پی استار، آقای پرداخت، بیت پی، فن آوا کارت، امید پی، رایان پی، تومان، سیزپی، یک پی
- **خرید اقساطی و کیف پول اعتباری (`iran-bnpl`)**: اسنپ پی، ترب پی، دیجی پی، داریک، تارا، وایب، مینی پی، نوپی، ازکی وام
- **سایر درگاه‌های ایرانی (`iran-legacy` و پیش‌فرض)**: آتی پی، داراکارت، دیجی فای، اعتبارینو، گویا پی، ایران درگاه، نکست پی، پاناپال، پارس پال، پی فا، پولام، رفاه، سپرده، شپا، کارت به کارت (آفلاین)، درگاه تست محلی
- **درگاه‌های بین‌المللی و رمزارز (`international`)**: استرایپ، پی پال، مالی، پدل، ادین، نوپیمنتز (کریپتو)، زندیت، لمون اسکوییزی، پی تبز، تپ، اسکوئر، ریزورپی

## Compatibility

Built for `laravel-rust` 0.5, with Rust 1.99 and edition 2024. The crate is `#![forbid(unsafe_code)]` and `#![warn(missing_docs)]`. The shared HTTP client follows no redirect and never retries, so an operation that moves money is sent exactly once per call. Architecture and crypto notes live in [`docs/adr`](https://github.com/hadikhanian/laravel-rust-multipay/tree/main/docs/adr).

## License

MIT OR Apache-2.0.
