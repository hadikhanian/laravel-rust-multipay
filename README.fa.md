# laravel-rust-multipay

[English](https://github.com/hadikhanian/laravel-rust-multipay/blob/main/README.md) · **فارسی**

[![CI](https://github.com/hadikhanian/laravel-rust-multipay/actions/workflows/ci.yml/badge.svg)](https://github.com/hadikhanian/laravel-rust-multipay/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/laravel-rust-multipay.svg)](https://crates.io/crates/laravel-rust-multipay)
[![docs.rs](https://docs.rs/laravel-rust-multipay/badge.svg)](https://docs.rs/laravel-rust-multipay)
[![license](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#مجوز)
[![MSRV](https://img.shields.io/badge/MSRV-1.99-blue.svg)](https://github.com/hadikhanian/laravel-rust-multipay/blob/main/Cargo.toml)

دریافت و تایید پرداخت‌های آنلاین و آفلاین، برای اپلیکیشن‌هایی که با [Laravel for Rust](https://laravel.com/rust) نوشته می‌شوند.

هر درگاه پرداخت زبان خودش را دارد: توکن متفاوت، کال‌بک متفاوت، تعریف خودش از تسویه، برگشت و بازگشت وجه، و بانک‌های قدیمی‌تر ایرانی که هنوز با SOAP پاسخ می‌دهند. این بسته ۶۲ درگاه — درگاه‌های ایرانی، خرید اقساطی و اعتباری، درگاه‌های قدیمی و SOAP، و سرویس‌دهنده‌های بین‌المللی، اروپایی، خاورمیانه و رمزارز، به‌علاوه دو درگاه داخلی `local` و `offline` — را پشت یک API کوچک می‌آورد: شروع پرداخت، تایید آن، تسویه، بازگشت وجه، برگشت تراکنش، لغو، خواندن وضعیت، گزارش تحویل، خواندن موجودی و بررسی وب‌هوک.

هر درایور بر پایه API منتشرشده سرویس‌دهنده خود، تا **دسامبر ۲۰۲۶**، نوشته شده است.

## درگاه‌ها

قابلیتی که یک سرویس‌دهنده ندارد، یا مستنداتش آن را توصیف نکرده، با خطای `Error::Unsupported` برمی‌گردد؛ پیش از هر درخواست و پیش از هر جابه‌جایی پول.

نام عملیات‌ها همان است که enum [`Capability`](https://docs.rs/laravel-rust-multipay/latest/laravel_multipay/enum.Capability.html) دارد: `purchase`، `verify`، `settle`، `reverse`، `refund`، `cancel`، `status`، `eligible` (اهلیت)، `update` (به‌روزرسانی سبد)، `deliver` (گزارش تحویل)، `balance` و `webhook` (بررسی وب‌هوک).

### درگاه‌های ایرانی (`iran-ipg`)

| درگاه | سرویس‌دهنده | قابلیت‌ها |
|---|---|---|
| `zarinpal` | [زرین‌پال (Zarinpal)](https://www.zarinpal.com) | purchase, verify |
| `sep` | [سامان (SEP)](https://sep.shaparak.ir) | purchase, verify |
| `blupay` | [بلوپی (SEP BluePay)](https://neo-pg.sep.ir) | purchase, verify |
| `zibal` | [زیبال (Zibal)](https://zibal.ir) | purchase, verify, settle, status |
| `vandar` | [وندار (Vandar)](https://vandar.io) | purchase, verify |
| `sadad` | [بانک ملی (سداد)](https://sadad.shaparak.ir) | purchase, verify |
| `sepehr` | [بانک صادرات (سپهر)](https://sepehr.shaparak.ir) | purchase, verify |
| `pasargad` | [بانک پاسارگاد (PEP)](https://pep.shaparak.ir) | purchase, verify |
| `irankish` | [ایران کیش](https://ikc.shaparak.ir) | purchase, verify |
| `asanpardakht` | [آسان پرداخت](https://ipgrest.asanpardakht.ir) | purchase, verify, settle, reverse, cancel, status |
| `pna` | [شاپرک PNA](https://pna.shaparak.ir) | purchase, verify |
| `jibit` | [جیبیت (Jibit)](https://jibit.ir) | purchase, verify |
| `payping` | [پی‌پینگ (Payping)](https://payping.ir) | purchase, verify |
| `paystar` | [پی‌استار (Paystar)](https://paystar.ir) | purchase, verify |
| `aqayepardakht` | [آقای پرداخت](https://aqayepardakht.ir) | purchase, verify |
| `bitpay` | [بیت‌پی (Bitpay)](https://bitpay.ir) | purchase, verify |
| `fanavacard` | [فن‌آوا کارت](https://fcp.shaparak.ir) | purchase, verify, reverse |
| `omidpay` | [امیدپی (سایان‌کارت)](https://sayancard.ir) | purchase, verify |
| `rayanpay` | [رایان‌پی (Rayanpay)](https://rayanpay.com) | purchase, verify |
| `toman` | [تومان (Toman)](https://toman.ir) | purchase, verify |

### خرید اقساطی و اعتباری ایرانی (`iran-bnpl`)

| درگاه | سرویس‌دهنده | قابلیت‌ها |
|---|---|---|
| `snapppay` | [اسنپ‌پی (SnappPay)](https://snapppay.ir) | purchase, verify, settle, reverse, cancel, status, eligible, update |
| `torobpay` | [ترب‌پی (TorobPay)](https://torobpay.com) | purchase, verify, settle, reverse, cancel, status, eligible, update |
| `digipay` | [دیجی‌پی (Digipay)](https://mydigipay.com) | purchase, verify, reverse, refund, status, deliver |
| `daric` | [داریک (امیدبوم)](https://omidboom.ir) | purchase, verify, refund, status, balance |
| `tara` | [تارا ۳۶۰](https://pay.tara360.ir) | purchase, verify, status |
| `vibe` | [وایب (Vibe)](https://credit.vibe.ir) | purchase, verify |
| `minipay` | [مینی‌پی (Minipay)](https://minipay.me) | purchase, verify, status |
| `nopay` | [نوپی بانک ملی (BMI NoPay)](https://bmicc.ir) | purchase, verify |
| `azki` | [آزکی‌وام (AzkiVam)](https://azkivam.ir) | purchase, verify |

### درگاه‌های قدیمی (`iran-legacy`)

| درگاه | سرویس‌دهنده | قابلیت‌ها |
|---|---|---|
| `atipay` | [اتی‌پی (Atipay)](https://atipay.net) | purchase, verify |
| `daracard` | [داراکارت (Dara Card)](https://ipg.daracard.co) | purchase, verify |
| `digify` | [دیجی‌فای (Digikala)](https://docs.rs/laravel-rust-multipay/latest/laravel_multipay/drivers/digify/index.html) | purchase, verify |
| `etebarino` | [اعتبارینو (Etebarino)](https://etebarino.com) | purchase, verify |
| `gooyapay` | [گویاپی (Gooyapay)](https://gooyapay.ir) | purchase, verify |
| `irandargah` | [درگاه (Dargaah)](https://dargaah.com) | purchase, verify |
| `nextpay` | [نکست‌پی (Nextpay)](https://nextpay.org) | purchase, verify |
| `panapal` | [پاناپال (Paanapardakht)](https://paanapardakht.com) | purchase, verify |
| `parspal` | [پارس‌پال (Parspal)](https://parspal.com) | purchase, verify |
| `payfa` | [پی‌فا (Payfa)](https://payfa.com) | purchase, verify |
| `poolam` | [پولام (Poolam)](https://poolam.ir) | purchase, verify |
| `refah` | [رفاه](https://pna.shaparak.ir/refui) | purchase, verify |
| `sepordeh` | [سپرده (Sepordeh)](https://sepordeh.com) | purchase, verify |
| `shepa` | [شپا (Shepa)](https://shepa.com) | purchase, verify |

### درگاه‌های SOAP (`soap`)

| درگاه | سرویس‌دهنده | قابلیت‌ها |
|---|---|---|
| `behpardakht` | [به‌پرداخت ملت](https://bpm.shaparak.ir) | purchase, verify, reverse |
| `parsian` | [پارسیان (PEC)](https://pec.shaparak.ir) | purchase, verify, reverse |
| `saman` | [سامان (SEP)](https://sep.shaparak.ir) | purchase, verify |
| `sizpay` | [سیزپی (Sizpay)](https://rt.sizpay.com) | purchase, verify |
| `yekpay` | [یک‌پی (Yekpay)](https://gate.yekpay.com) | purchase, verify |

### بین‌المللی / اروپا / خاورمیانه / رمزارز (`international`)

| درگاه | سرویس‌دهنده | قابلیت‌ها |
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

### داخلی

| درگاه | سرویس‌دهنده | قابلیت‌ها |
|---|---|---|
| `local` | صفحه پرداخت محلی که بدون پول واقعی پرداخت را انجام می‌دهد | purchase, verify |
| `offline` | دستورالعمل کارت‌به‌کارت که خریدار بیرون از اپلیکیشن پرداخت می‌کند | purchase, verify |

درگاه پیش‌فرض `local` است. این درگاه در production اجرا نمی‌شود، مگر اینکه `MULTIPAY_ALLOW_LOCAL_IN_PRODUCTION=true` باشد. درگاه `offline` شماره حساب یا کارتی را که خریدار باید به آن واریز کند نشان می‌دهد.

## نصب

```sh
cargo add laravel-rust-multipay
```

همه featureها به‌طور پیش‌فرض روشن‌اند. اپلیکیشنی که فقط به بعضی گروه‌های درگاه نیاز دارد می‌تواند بقیه را خاموش کند:

| Feature | درگاه‌ها | توضیح |
|---|---|---|
| `iran-ipg` | ۲۰ درگاه ایرانی | |
| `iran-bnpl` | ۹ درگاه خرید اقساطی و اعتباری ایرانی | |
| `iran-legacy` | ۱۴ درگاه قدیمی ایرانی | |
| `soap` | ۵ درگاه SOAP | خواننده XML `roxmltree` را هم می‌آورد |
| `international` | ۱۲ درگاه بین‌المللی، خاورمیانه و رمزارز | |
| `all` | همه موارد بالا | پیش‌فرض |

```sh
cargo add laravel-rust-multipay --no-default-features --features iran-ipg,soap
# یا فقط یک گروه:
cargo add laravel-rust-multipay --features international --no-default-features
```

درگاه‌های `local` و `offline` همیشه ساخته می‌شوند.

پرووایدر بسته را ثبت کن تا تنظیمات در کانفیگ اپلیکیشن بنشیند و سرویس‌هایش ثبت شوند:

```rust
use laravel::Application;
use laravel_multipay::MultipayServiceProvider;

let app = Application::configure()
    .with_providers(|providers| {
        providers.add(MultipayServiceProvider);
    })
    .create();
```

کلید یک درگاه، آدرس کال‌بک آن و درگاه پیش‌فرض را در محیط بگذار:

```dotenv
MULTIPAY_GATEWAY=zarinpal
MULTIPAY_ZARINPAL_MERCHANT_ID=your-merchant-id
MULTIPAY_ZARINPAL_CALLBACK_URL=https://shop.example/payments/callback
```

## شروع سریع

```rust
use laravel_multipay::{Callback, Currency, Invoice, Money, PaymentAction, VerifyRequest, multipay};

let invoice = Invoice::new()
    .amount(Money::from_minor(12_500_000, Currency::Irr))
    .transaction_id("order-1042");

// شروع پرداخت. اگر درگاهی نام نبری، درگاه پیش‌فرض پاسخ می‌دهد.
let purchase = multipay::via("zarinpal").purchase(invoice.clone()).await?;
let transaction_id = purchase.transaction_id.clone();

match &purchase.action {
    PaymentAction::Redirect(url) => {
        // مرورگر را به صفحه درگاه بفرست.
        let _ = url;
    }
    PaymentAction::PostForm { url, fields, cancel_url } => {
        // این فیلدهای پنهان را به `url` بفرست، یا با `purchase.action.render_html()?` صفحه را بساز.
        let _ = (url, fields, cancel_url);
    }
    PaymentAction::OfflineInstructions(instructions) => {
        // به خریدار بگو چطور بیرون از درگاه پرداخت کند.
        let _ = instructions;
    }
    PaymentAction::ClientSecret(secret) => {
        // این راز را به فرم پرداخت خود اپلیکیشن بده.
        let _ = secret;
    }
}

// وقتی درگاه خریدار را برگرداند، از درخواست رسیده یک کال‌بک بساز.
let callback = Callback::from_query("Authority=A00000000000000000000000000000000000&Status=OK");
let transaction_id = multipay::via("zarinpal").extract_transaction_id(&callback).await?;

// پرداخت را تایید کن. مبلغ فاکتور همان مبلغ مورد انتظار است.
let receipt = multipay::via("zarinpal")
    .verify(VerifyRequest::new(transaction_id, callback).with_invoice(invoice))
    .await?;

assert!(receipt.reference_id.is_some());
```

- **کال‌بک** از درخواستی ساخته می‌شود که اپلیکیشن دریافت کرده — `Callback::from_query`، `Callback::from_form`، `Callback::from_json`، `Callback::from_headers` — نه از حالت سراسری.
- `PaymentAction::render_html()` صفحه ریدایرکت یا فرم را با escape می‌سازد و آدرس‌هایی را که با `http://` یا `https://` شروع نمی‌شوند رد می‌کند.
- `verify` بررسی می‌کند که کال‌بک همان پرداختی را نام می‌برد که تایید می‌شود و مبلغ پرداختی با فاکتور برابر است؛ اختلاف مبلغ خطای `ErrorKind::AmountMismatch` است.
- `Invoice::idempotency_key` باعث می‌شود `purchase` تکراری همان پرداخت اول را برگرداند نه پرداخت تازه، و `Invoice::subject` پرداخت را به یک سفارش پیوند می‌دهد تا سفارش دیگری نتواند آن را تایید کند (`VerifyRequest::subject` همان پیوند را بررسی می‌کند).
- بقیه عملیات از همان facade می‌روند: `settle`، `reverse`، `refund`، `cancel`، `status`، `eligible`، `update`، `deliver`، `balance`، `verify_webhook` و `extract_transaction_id`.
- `multipay::keep(&token)` و `multipay::take(gateway, transaction_id)` فاکتور پرداخت را بین خرید و کال‌بک در کش اپلیکیشن نگه می‌دارند و یک بار می‌خوانند.

## پیکربندی

| متغیر | پیش‌فرض | معنا |
|---|---|---|
| `MULTIPAY_GATEWAY` | `local` | درگاهی که پرداخت بدون نام‌بردن از آن استفاده می‌کند |
| `MULTIPAY_TIMEOUT` | ۱۵ | مهلت هر درخواست به درگاه، ثانیه |
| `MULTIPAY_TOKEN_TTL` | ۱۸۰۰ | مدت نگه‌داری فاکتور پرداخت بین خرید و کال‌بک، ثانیه |
| `MULTIPAY_GUARD_TTL` | ۶۰۴۸۰۰ | ثانیه‌ای که guard رکوردهای idempotency، پیوند، تایید و وب‌هوک را نگه می‌دارد |
| `MULTIPAY_LOCK_TTL` | ۶۰ | ثانیه‌ای که قفل guard یا رزرو خرید در حال اجرا می‌ماند |
| `APP_ENV` | `production` | محیطی که اپلیکیشن در آن اجرا می‌شود |
| `MULTIPAY_ALLOW_LOCAL_IN_PRODUCTION` | `false` | اینکه `local` در production اجرا شود یا نه |

هر درگاه ساختار تنظیمات `<Driver>Config` خودش را دارد (`ZarinpalConfig`، `StripeConfig`، `AdyenConfig` و…) که فیلدهایش از متغیرهای `MULTIPAY_<DRIVER>_<FIELD>` خوانده می‌شوند. نبود کلید فقط همان درگاه را از کار می‌اندازد، نه بوت اپلیکیشن را. `Settings::check()` مقدار نامعتبر را هنگام راه‌اندازی اعلام می‌کند.

کلیدها در `Secret` پیچیده می‌شوند: `Debug` مقدار `[REDACTED]` را چاپ می‌کند و مقدار هنگام drop پاک می‌شود.

### تنظیمات درگاه‌ها

| درگاه | متغیرهای `MULTIPAY_…` |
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

کل بخش تنظیمات را می‌شود در کد هم بازنویسی کرد:

```rust
laravel::Application::configure().with_config(|config, env| {
    let mut multipay = laravel_multipay::Settings::from_env(env);
    multipay.gateway = "offline".into();
    config.set(multipay);
});
```

### پیکربندی پویا و چندمستاجری

یک پرداخت می‌تواند با تنظیمات ردیف یک مستاجر در دیتابیس اجرا شود. `with_json_config` شکل JSON از `Settings` را می‌گیرد، به‌علاوه نقشه `gateways` که کلیدش نام درگاه و مقدارش کلیدهای ساختار تنظیمات همان درگاه است (`ZarinpalConfig`، `StripeConfig` و…). فیلدی که JSON نیاورد مقدار اپلیکیشن را نگه می‌دارد و نام فیلدی که درگاه نمی‌شناسد پرداخت را با `ErrorKind::Config` رد می‌کند، نه اینکه بی‌صدا مقداری را نگه دارد:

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

- `multipay::with_config(settings)` یک مقدار `Settings` را مستقیم به کار می‌برد.
- `payment.callback_url("https://tenant.example/callback")` خریدار را به آدرسی جز آدرس پیکربندی‌شده برمی‌گرداند.
- ساختار تنظیمات هر درگاه در `laravel_multipay::config::<Driver>Config` است، مثل `ZarinpalConfig` یا `StripeConfig`.

## خطا و نامطمئن بودن

`Error` می‌گوید چه شد (`message()`)، در کدام مرحله (`stage()`)، از طریق کدام درگاه (`gateway()`)، با کد خود درگاه (`provider_code()`)، شناسه تراکنش (`transaction_id()`) و وضعیت HTTP (`http_status()`). خطای پشت آن در زنجیره خطا می‌ماند.

| پرسش | پاسخ |
|---|---|
| `is_uncertain()` | `ErrorKind::Uncertain`. در `verify`، `settle`، `refund` و `reverse`، اتصال قطع‌شده، پاسخ ناخوانا یا وضعیت `408`، `409` یا `5xx` می‌تواند یعنی درگاه پول را جابه‌جا کرده است. این پرداخت شکست‌خورده نیست: پیش از حرکت سفارش، با `status` وضعیتش را بخوان یا دستی تسویه کن و هرگز کورکورانه دوباره تلاش نکن. |
| `is_already_verified()` | `ErrorKind::AlreadyVerified`. تایید دوباره اجرا شده و پرداخت را تاییدشده یافته؛ دو بار تحویل نده. |
| `is_user_cancelled()` | `ErrorKind::UserCancelled`. خریدار بدون پرداخت درگاه را ترک کرده است. |
| `is_retryable()` | `ErrorKind::Transient`، `ErrorKind::RateLimited` یا `ErrorKind::ConcurrentRequest`. تلاش دوباره می‌تواند پاسخ دیگری بدهد. |
| `is_permanent()` | نه قابل تلاش دوباره است و نه نامطمئن: همان درخواست با همان ورودی همان‌طور شکست می‌خورد. |
| `is_concurrent()` | `ErrorKind::ConcurrentRequest`. درخواست دیگری برای همان پرداخت در حال اجراست؛ کمی صبر کن و دوباره بپرس. |
| `is_conflict()` | `ErrorKind::IdempotencyConflict`. کلید idempotency، subject یا مرجع درگاه به پرداخت دیگری تعلق دارد. |
| `is_duplicate_webhook()` | `ErrorKind::DuplicateWebhook`. رویداد وب‌هوک پیش‌تر پذیرفته شده است. |

`ErrorKind` یکی از این‌هاست: `Config`، `Validation`، `Unsupported`، `UserCancelled`، `Refused`، `AlreadyVerified`، `AmountMismatch`، `Uncertain`، `RateLimited`، `Transient`، `AuthFailed`، `WebhookInvalid`، `ProductionGuard`، `ConcurrentRequest`، `IdempotencyConflict` و `DuplicateWebhook`.

`error.report()` یک `ErrorReport` برمی‌گرداند؛ رکورد قابل سریال‌سازی همین فیلدها با پرچم‌های `retryable` و `uncertain`. این رکورد هیچ کلید و شماره کارتی ندارد، پس می‌شود آن را در جدول خطا ذخیره کرد یا به سرویس هشدار فرستاد. کتابخانه خودش تلاش دوباره، انتظار یا polling نمی‌کند؛ این کار وظیفه صف یا جاب اپلیکیشن است که وضعیت سفارش را می‌داند.

## هم‌زمانی، idempotency و جلوگیری از تکرار

کتابخانه رقابت‌های دور یک پرداخت را پیش و پس از پاسخ درگاه می‌پوشاند، به‌عنوان **لایه A** (به [ADR 0004](https://github.com/hadikhanian/laravel-rust-multipay/blob/main/docs/adr/0004-idempotency-and-concurrency-guard.md) نگاه کن):

- **خرید**: `Invoice::idempotency_key` به‌صورت اتمیک به‌عنوان در حال اجرا رزرو می‌شود. درخواست دوم `ConcurrentRequest` می‌گیرد؛ تلاش دوباره پس از تکمیل با همان fingerprint (درگاه، مبلغ، ارز، آدرس کال‌بک، subject و شناسه تراکنش فاکتور) همان `PurchaseResult` ذخیره‌شده را بدون تماس با درگاه برمی‌گرداند؛ fingerprint متفاوت `IdempotencyConflict` می‌گیرد. خطای غیرنامطمئن رزرو را آزاد می‌کند تا تلاش دوباره ممکن شود.
- **پیوند**: هر خرید موفق `PaymentBinding` را ذخیره می‌کند: شناسه تراکنش درگاه، مبلغ فاکتور و `subject`. `verify` درخواستی را که `subject` متفاوتی دارد پیش از هر تماس با درگاه رد می‌کند و اگر درخواست مبلغ یا فاکتوری نداشته باشد مبلغ پیوند را به ارث می‌برد، پس دست‌کاری مبلغ باز هم گرفته می‌شود.
- **تایید**: برای هر شناسه تراکنش یک قفل single-flight گرفته می‌شود. بازنده‌ها دفتر وضعیت را می‌خوانند و `AlreadyVerified`، `Uncertain` یا `ConcurrentRequest` می‌گیرند. پس از تایید، تماس دوم حتی با درگاهی که verify آن یک `GET` idempotent است رد می‌شود. نتیجه نامطمئن وضعیت `Uncertain` را می‌نویسد و تایید دوباره کورکورانه را مسدود می‌کند؛ آن را با `status` یا دستی حل کن.
- **مرجع درگاه** (`Receipt::reference_id`) برای یک شناسه تراکنش رزرو می‌شود؛ اگر یک مرجع بانکی برای دو پرداخت گزارش شود، `IdempotencyConflict` برمی‌گردد.
- **وب‌هوک**: هر رویداد یک بار با `event_id` رزرو می‌شود، یا اگر درگاه شناسه نفرستد با هش درگاه، نوع رویداد، شناسه تراکنش، شناسه مرجع و بدنه خام؛ تکرار `DuplicateWebhook` است.
- **توکن نگه‌داری‌شده**: `take` توکن را پیش از خواندن و حذف به‌صورت اتمیک رزرو می‌کند و `put` اجازه نمی‌دهد فاکتور یک پرداخت نگه‌داری‌شده با فاکتور دیگری جایگزین شود.

هر رزرو یک `add` اتمیک کش است (`SET NX EX` در Redis و compare-and-swap در درایور حافظه)، پس `LaravelCacheIdempotencyStore` باید از کش مشترک استفاده کند تا بین پروسه‌ها بماند؛ `MemoryIdempotencyStore` برای یک پروسه و تست‌ها است.

**لایه B** شمای PostgreSQL اپلیکیشن است که از پاک شدن کش عمر بیشتری دارد. این قیدها را اضافه کن و از گذار اتمیک وضعیت استفاده کن:

```sql
-- یک ردیف پرداخت برای هر تراکنش درگاه، و یک مرجع برای هر پرداخت.
CREATE UNIQUE INDEX payments_gateway_transaction
    ON payments (gateway, transaction_id);
CREATE UNIQUE INDEX payments_gateway_reference
    ON payments (gateway, reference_id) WHERE reference_id IS NOT NULL;
CREATE UNIQUE INDEX orders_idempotency_key
    ON orders (idempotency_key) WHERE idempotency_key IS NOT NULL;
CREATE UNIQUE INDEX webhook_events_gateway_event
    ON webhook_events (gateway, event_id) WHERE event_id IS NOT NULL;

-- فقط یک کارگر سفارش را از یک وضعیت به وضعیت بعد می‌برد.
UPDATE orders
   SET status = 'processing', updated_at = now()
 WHERE id = $1 AND status = 'pending'
RETURNING id;
```

کارهایی که اپلیکیشن میزبان باید انجام دهد:

1. `LaravelCacheIdempotencyStore` را به یک کش مشترک (Redis یا کش دیتابیس) وصل کن تا guard بین پروسه‌ها برقرار بماند.
2. ردیف سفارش و پرداخت — همراه با `subject` و `idempotency_key` — را پیش از فراخوانی `purchase` درج کن.
3. قیدهای `UNIQUE` بالا را در PostgreSQL اعمال کن تا پاک شدن یا eviction کش راهی برای ردیف تکراری باز نکند.
4. ردیف وب‌هوک و تغییر وضعیت سفارش را در یک تراکنش دیتابیس commit کن؛ سفارش را فقط وقتی جلو ببر که `UPDATE ... RETURNING` یک ردیف برگرداند.

دلیل آن در [ADR 0004](https://github.com/hadikhanian/laravel-rust-multipay/blob/main/docs/adr/0004-idempotency-and-concurrency-guard.md) آمده است.

## وب‌هوک‌ها

وب‌هوک روی بدنه‌ای بررسی می‌شود که عیناً رسیده است. یک `Callback` با هدرهای درخواست و بدنه خام بساز و `verify_webhook` را صدا بزن:

```rust
use laravel_multipay::{Callback, PaymentStatus, multipay};

let callback = Callback::new()
    .with_headers(headers.iter().map(|(name, value)| (name.clone(), value.clone())))
    .with_raw_body(body);

let event = multipay::via("stripe").verify_webhook(callback).await?;

match event.status {
    PaymentStatus::Paid => {
        // سفارش را پرداخت‌شده ثبت کن؛ guard رویداد تکراری را با DuplicateWebhook رد می‌کند.
    }
    _ => {}
}
```

`verify_webhook` یک `WebhookEvent` با `event_id` درگاه وقتی بفرستد، `event_type` درگاه، `transaction_id` پرداخت وقتی بدنه آن را نام می‌برد، `status` نگاشت‌شده و `payload` پردازش‌شده برمی‌گرداند. امضای بد، بدنه بد یا زمان بد خطای `ErrorKind::WebhookInvalid` در `Stage::Webhook` است؛ کلید تنظیم‌نشده خطای `ErrorKind::Config`. رویداد تکراری خطای `ErrorKind::DuplicateWebhook` در `Stage::Webhook` است (به [هم‌زمانی، idempotency و جلوگیری از تکرار](#هم‌زمانی-idempotency-و-جلوگیری-از-تکرار) نگاه کن).

| درگاه | کلید | هدر / امضا | شیوه بررسی |
|---|---|---|---|
| `stripe` | `MULTIPAY_STRIPE_WEBHOOK_SECRET` | `Stripe-Signature` | HMAC-SHA256 روی `"{t}.{body}"` به‌صورت بایت خام؛ امضاهای hex `v1`، زمان در بازه ۵ دقیقه |
| `paddle` | `MULTIPAY_PADDLE_WEBHOOK_SECRET` | `Paddle-Signature` | HMAC-SHA256 روی `"{ts}:{body}"`؛ امضاهای hex `h1`، زمان در بازه ۵ ثانیه |
| `nowpayments` | `MULTIPAY_NOWPAYMENTS_IPN_SECRET` | `x-nowpayments-sig` | HMAC-SHA512 روی JSON فشرده با کلیدهای مرتب‌شده بازگشتی در هر شیء (همان‌گونه که SDK جاوااسکریپت خود NOWPayments می‌نویسد)؛ `transaction_id` همان `order_id` یا `payment_id` است |
| `paytabs` | سرور کی (`MULTIPAY_PAYTABS_SERVER_KEY`) | `signature` | HMAC-SHA256 به‌صورت hex روی بدنه خام؛ `payment_result.transaction_time` در بازه ۵ دقیقه |
| `tap` | `MULTIPAY_TAP_WEBHOOK_SECRET` (در نبودش `MULTIPAY_TAP_SECRET_KEY`) | `hashstring` | HMAC-SHA256 به‌صورت hex روی رشته فیلدمحور قانونی Tap (برچسب‌های `x_id` تا `x_created` و مبلغ با ارقام استاندارد ارز)؛ `transaction.created` در بازه ۵ دقیقه |
| `square` | `MULTIPAY_SQUARE_WEBHOOK_SIGNATURE_KEY`, `MULTIPAY_SQUARE_WEBHOOK_URL` | `x-square-hmacsha256-signature` | HMAC-SHA256 به‌صورت base64 روی آدرس اعلان و سپس بدنه خام؛ `created_at` در بازه ۵ دقیقه |
| `razorpay` | `MULTIPAY_RAZORPAY_WEBHOOK_SECRET` | `X-Razorpay-Signature` | HMAC-SHA256 به‌صورت hex روی بدنه خام؛ `created_at` در بازه ۵ دقیقه |
| `xendit` | `MULTIPAY_XENDIT_WEBHOOK_TOKEN` | `x-callback-token` | برابری constant-time با توکن تنظیم‌شده؛ زمان‌های `paid_at` یا `updated` در بازه ۵ دقیقه |
| `adyen` | `MULTIPAY_ADYEN_HMAC_KEY` | `additionalData.hmacSignature` در بدنه | HMAC-SHA256 به‌صورت base64 روی فهرست فیلدهای Adyen که با دونقطه جدا شده‌اند، با کلید hex رمزگشایی‌شده؛ همه `NotificationRequestItem`ها بررسی می‌شوند؛ `eventDate` در بازه ۵ دقیقه؛ وضعیت از `eventCode` و `success` |
| `lemonsqueezy` | `MULTIPAY_LEMONSQUEEZY_WEBHOOK_SECRET` | `X-Signature` | HMAC-SHA256 به‌صورت hex روی بدنه خام؛ `updated_at` یا `created_at` در بازه ۵ دقیقه |

بدنه خام را دست‌نخورده رد کن: کدگذاری دوباره JSON بایت‌هایی را که امضا روی آن‌ها حساب شده تغییر می‌دهد. نتیجه را با `event.status` (`Paid`، `Refunded`، `Cancelled`، `Failed`، `Pending`، `Unknown`) به وضعیت سفارش خودت نگاشت کن و با `transaction_id` درگاه پرداخت ذخیره‌شده را پیدا کن.

## تست

`fake()` به‌جای همه درگاه‌ها می‌نشیند و کاری را که اپلیکیشن کرده ضبط می‌کند؛ بدون کلید و بدون درخواست واقعی:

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

// هر پاسخی که تست لازم دارد را بنویس.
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

ضبط برای هر اپلیکیشن جدا است و با Drop خاموش می‌شود. `assert_purchased`، `assert_verified`، `assert_settled`، `assert_refunded`، `assert_nothing_called` و `purchases()` آنچه اجرا شد را پوشش می‌دهند؛ `on_purchase`، `on_verify_*` و `on_error` پاسخ‌ها را می‌نویسند.

## سازگاری

ساخته‌شده برای `laravel-rust` 0.5، با Rust 1.99 و edition 2024. این crate برای `#![forbid(unsafe_code)]` و `#![warn(missing_docs)]` تنظیم شده است. کلاینت HTTP مشترک هیچ ریدایرکتی را دنبال نمی‌کند و هرگز دوباره تلاش نمی‌کند، پس عملیاتی که پول را جابه‌جا می‌کند در هر فراخوانی دقیقاً یک بار فرستاده می‌شود. یادداشت‌های معماری و رمزنگاری در [`docs/adr`](https://github.com/hadikhanian/laravel-rust-multipay/tree/main/docs/adr) است.

## مجوز

MIT OR Apache-2.0.
