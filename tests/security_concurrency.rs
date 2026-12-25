//! Concurrency, idempotency, cross-order binding and anti-replay tests for the payment guards.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use laravel::Application;
use laravel_multipay::types::{PaymentStatus, WebhookEvent};
use laravel_multipay::{
    BoxFuture, Callback, Capability, Currency, Driver, DriverRegistry, Error, ErrorKind, Invoice,
    LaravelCacheTokenStore, Money, MultipayServiceProvider, PaymentAction, PaymentToken,
    PurchaseResult, Receipt, Result, Stage, TokenStore, VerifyRequest, multipay,
};

fn rial(minor: i64) -> Money {
    Money::from_minor(minor, Currency::Irr)
}

async fn with_app(callback: impl AsyncFnOnce() -> ()) {
    let app = Application::configure()
        .with_providers(|providers| {
            providers.add(MultipayServiceProvider);
        })
        .create();

    app.scope(async || {
        let _gateway = laravel::http::client::fake().prevent_stray_requests();

        callback().await;
    })
    .await;
}

async fn register(name: &str, driver: Arc<dyn Driver>) {
    laravel::resolve::<DriverRegistry>()
        .await
        .unwrap()
        .register(name, driver);
}

#[derive(Debug)]
enum VerifyAnswer {
    Echo,
    UncertainFirst,
    FixedReference(String),
    TamperedAmount(Money),
}

struct TestDriver {
    purchase_id: String,
    purchase_delay: Duration,
    verify_delay: Duration,
    verify_answer: VerifyAnswer,
    webhook_event_id: Option<String>,
    purchase_calls: AtomicUsize,
    verify_calls: AtomicUsize,
    webhook_calls: AtomicUsize,
}

impl TestDriver {
    fn new() -> Self {
        Self {
            purchase_id: String::new(),
            purchase_delay: Duration::ZERO,
            verify_delay: Duration::ZERO,
            verify_answer: VerifyAnswer::Echo,
            webhook_event_id: None,
            purchase_calls: AtomicUsize::new(0),
            verify_calls: AtomicUsize::new(0),
            webhook_calls: AtomicUsize::new(0),
        }
    }

    fn purchase_id(mut self, id: &str) -> Self {
        self.purchase_id = id.to_owned();
        self
    }

    fn purchase_delay(mut self, delay: Duration) -> Self {
        self.purchase_delay = delay;
        self
    }

    fn verify_delay(mut self, delay: Duration) -> Self {
        self.verify_delay = delay;
        self
    }

    fn verify_answer(mut self, answer: VerifyAnswer) -> Self {
        self.verify_answer = answer;
        self
    }

    fn webhook_event_id(mut self, id: Option<&str>) -> Self {
        self.webhook_event_id = id.map(str::to_owned);
        self
    }
}

const CAPABILITIES: &[Capability] = &[
    Capability::Purchase,
    Capability::Verify,
    Capability::Webhook,
];

fn receipt_for(request: &VerifyRequest) -> Receipt {
    let mut receipt = Receipt::new(&request.transaction_id);

    receipt.amount = request.expected_amount().ok().flatten();

    receipt
}

fn uncertain_for(request: &VerifyRequest) -> Error {
    Error::new(
        ErrorKind::Uncertain,
        Stage::Verify,
        "the gateway didn't say whether the payment is confirmed",
    )
    .with_gateway("test")
    .with_transaction_id(&request.transaction_id)
}

impl Driver for TestDriver {
    fn name(&self) -> &'static str {
        "test"
    }

    fn capabilities(&self) -> &'static [Capability] {
        CAPABILITIES
    }

    fn purchase<'a>(&'a self, _invoice: &'a Invoice) -> BoxFuture<'a, Result<PurchaseResult>> {
        Box::pin(async move {
            let call = self.purchase_calls.fetch_add(1, Ordering::SeqCst) + 1;

            if !self.purchase_delay.is_zero() {
                tokio::time::sleep(self.purchase_delay).await;
            }

            let transaction_id = if self.purchase_id.is_empty() {
                format!("tx-{call}")
            } else {
                self.purchase_id.clone()
            };

            Ok(PurchaseResult {
                transaction_id,
                action: PaymentAction::Redirect("https://pay.test/start".into()),
            })
        })
    }

    fn verify<'a>(&'a self, request: &'a VerifyRequest) -> BoxFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let call = self.verify_calls.fetch_add(1, Ordering::SeqCst) + 1;

            if !self.verify_delay.is_zero() {
                tokio::time::sleep(self.verify_delay).await;
            }

            match &self.verify_answer {
                VerifyAnswer::Echo => Ok(receipt_for(request)),
                VerifyAnswer::UncertainFirst if call == 1 => Err(uncertain_for(request)),
                VerifyAnswer::UncertainFirst => Ok(receipt_for(request)),
                VerifyAnswer::FixedReference(reference) => {
                    let mut receipt = receipt_for(request);

                    receipt.reference_id = Some(reference.clone());

                    Ok(receipt)
                }
                VerifyAnswer::TamperedAmount(amount) => {
                    let mut receipt = receipt_for(request);

                    receipt.amount = Some(*amount);

                    Ok(receipt)
                }
            }
        })
    }

    fn verify_webhook<'a>(&'a self, callback: &'a Callback) -> BoxFuture<'a, Result<WebhookEvent>> {
        Box::pin(async move {
            self.webhook_calls.fetch_add(1, Ordering::SeqCst);

            let payload = callback.json().unwrap_or(serde_json::Value::Null);
            let transaction_id = callback.get("transactionId").map(str::to_owned);

            Ok(WebhookEvent {
                event_id: self.webhook_event_id.clone(),
                event_type: "payment.paid".to_owned(),
                transaction_id,
                status: PaymentStatus::Paid,
                payload,
            })
        })
    }
}

fn confirm(transaction_id: &str) -> VerifyRequest {
    VerifyRequest::new(
        transaction_id,
        Callback::from_query(&format!("transactionId={transaction_id}")),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_verify_single_packet_race_only_one_wins() {
    with_app(|| async {
        let driver = Arc::new(TestDriver::new().verify_delay(Duration::from_millis(50)));

        register("test", driver.clone()).await;

        let request = confirm("race-1").expect(rial(1_000));
        let mut handles = Vec::new();
        for _ in 0..20 {
            let request = request.clone();

            handles.push(laravel::task::spawn(async move {
                multipay::via("test").verify(request).await
            }));
        }

        let mut won = 0;
        let mut blocked = 0;
        for handle in handles {
            match handle.await.unwrap() {
                Ok(receipt) => {
                    assert_eq!(receipt.transaction_id, "race-1");
                    won += 1;
                }
                Err(error) => {
                    assert!(
                        error.is_concurrent() || error.is_already_verified(),
                        "unexpected error: {error}"
                    );
                    blocked += 1;
                }
            }
        }

        assert_eq!(won, 1);
        assert_eq!(blocked, 19);
        assert_eq!(driver.verify_calls.load(Ordering::SeqCst), 1);
    })
    .await;
}

#[tokio::test]
async fn sequential_double_verify_blocked_even_on_idempotent_get_gateway() {
    with_app(|| async {
        let driver = Arc::new(TestDriver::new());

        register("test", driver.clone()).await;

        let request = confirm("seq-1").expect(rial(1_000));

        multipay::via("test").verify(request.clone()).await.unwrap();
        let error = multipay::via("test").verify(request).await.unwrap_err();

        assert_eq!(error.kind(), ErrorKind::AlreadyVerified);
        assert!(error.is_already_verified());
        assert_eq!(error.stage(), Stage::Verify);
        assert_eq!(driver.verify_calls.load(Ordering::SeqCst), 1);
    })
    .await;
}

#[tokio::test]
async fn cross_order_replay_with_same_amount_is_blocked() {
    with_app(|| async {
        let driver = Arc::new(TestDriver::new().purchase_id("tx-cross"));

        register("test", driver.clone()).await;

        let invoice = Invoice::new()
            .amount(rial(5_000))
            .transaction_id("order-a")
            .subject("order-A");
        let purchase = multipay::via("test").purchase(invoice).await.unwrap();

        assert_eq!(purchase.transaction_id, "tx-cross");

        let replay = multipay::via("test")
            .verify(confirm("tx-cross").expect(rial(5_000)).subject("order-B"))
            .await
            .unwrap_err();

        assert_eq!(replay.kind(), ErrorKind::IdempotencyConflict);
        assert!(replay.is_conflict());
        assert_eq!(driver.verify_calls.load(Ordering::SeqCst), 0);

        multipay::via("test")
            .verify(confirm("tx-cross").expect(rial(5_000)).subject("order-A"))
            .await
            .unwrap();
        assert_eq!(driver.verify_calls.load(Ordering::SeqCst), 1);
    })
    .await;
}

#[tokio::test]
async fn duplicate_bank_reference_id_across_two_transactions_is_blocked() {
    with_app(|| async {
        let driver = Arc::new(
            TestDriver::new().verify_answer(VerifyAnswer::FixedReference("BANK-RRN-1".to_owned())),
        );

        register("test", driver.clone()).await;

        let first = multipay::via("test")
            .verify(confirm("pay-1").expect(rial(1_000)))
            .await
            .unwrap();

        assert_eq!(first.reference_id.as_deref(), Some("BANK-RRN-1"));

        let second = multipay::via("test")
            .verify(confirm("pay-2").expect(rial(1_000)))
            .await
            .unwrap_err();

        assert_eq!(second.kind(), ErrorKind::IdempotencyConflict);
        assert!(second.is_conflict());
        assert_eq!(driver.verify_calls.load(Ordering::SeqCst), 2);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_purchase_with_same_idempotency_key_mints_only_once() {
    with_app(|| async {
        let driver = Arc::new(
            TestDriver::new()
                .purchase_id("mint-1")
                .purchase_delay(Duration::from_millis(50)),
        );

        register("test", driver.clone()).await;

        let invoice = Invoice::new()
            .amount(rial(2_000))
            .transaction_id("order-42")
            .subject("order-42")
            .idempotency_key("idem-key-1");

        let mut handles = Vec::new();
        for _ in 0..10 {
            let invoice = invoice.clone();

            handles.push(laravel::task::spawn(async move {
                multipay::via("test").purchase(invoice).await
            }));
        }

        let mut minted = 0;
        for handle in handles {
            match handle.await.unwrap() {
                Ok(purchase) => {
                    assert_eq!(purchase.transaction_id, "mint-1");
                    minted += 1;
                }
                Err(error) => assert!(error.is_concurrent(), "unexpected error: {error}"),
            }
        }
        assert!(minted >= 1);
        assert_eq!(driver.purchase_calls.load(Ordering::SeqCst), 1);

        let replay = multipay::via("test")
            .purchase(invoice.clone())
            .await
            .unwrap();
        assert_eq!(replay.transaction_id, "mint-1");

        let conflict = multipay::via("test")
            .purchase(invoice.amount(rial(3_000)))
            .await
            .unwrap_err();
        assert_eq!(conflict.kind(), ErrorKind::IdempotencyConflict);
        assert!(conflict.is_conflict());
        assert_eq!(driver.purchase_calls.load(Ordering::SeqCst), 1);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn laravel_cache_token_store_take_is_atomic_under_concurrency() {
    let app = Application::configure()
        .with_envs([("CACHE_STORE", "memory")])
        .with_providers(|providers| {
            providers.add(MultipayServiceProvider);
        })
        .create();

    app.scope(async || {
        let token = PaymentToken::new("local", "tok-race", Invoice::new().amount(rial(1_000)));

        LaravelCacheTokenStore
            .put(&token, Duration::from_secs(600))
            .await
            .unwrap();

        let mut handles = Vec::new();
        for _ in 0..20 {
            handles.push(laravel::task::spawn(async {
                LaravelCacheTokenStore.take("local", "tok-race").await
            }));
        }

        let mut taken = 0;
        let mut missing = 0;
        for handle in handles {
            match handle.await.unwrap().unwrap() {
                Some(found) => {
                    assert_eq!(found, token);
                    taken += 1;
                }
                None => missing += 1,
            }
        }

        assert_eq!(taken, 1);
        assert_eq!(missing, 19);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_and_sequential_webhook_replay_blocked() {
    with_app(|| async {
        let driver = Arc::new(TestDriver::new().webhook_event_id(Some("evt-1")));

        register("test", driver.clone()).await;

        let callback = Callback::from_pairs([("id", "evt-1"), ("transactionId", "tx-wh")])
            .with_raw_body(br#"{"id":"evt-1","transactionId":"tx-wh"}"#.to_vec());

        let mut handles = Vec::new();
        for _ in 0..10 {
            let callback = callback.clone();

            handles.push(laravel::task::spawn(async move {
                multipay::via("test").verify_webhook(callback).await
            }));
        }

        let mut accepted = 0;
        let mut duplicates = 0;
        for handle in handles {
            match handle.await.unwrap() {
                Ok(event) => {
                    assert_eq!(event.event_id.as_deref(), Some("evt-1"));
                    accepted += 1;
                }
                Err(error) => {
                    assert_eq!(error.kind(), ErrorKind::DuplicateWebhook);
                    assert!(error.is_duplicate_webhook());
                    duplicates += 1;
                }
            }
        }

        let sequential = multipay::via("test")
            .verify_webhook(callback)
            .await
            .unwrap_err();
        assert_eq!(sequential.kind(), ErrorKind::DuplicateWebhook);

        assert_eq!(accepted, 1);
        assert_eq!(duplicates + 1, 10);
        assert_eq!(driver.webhook_calls.load(Ordering::SeqCst), 11);
    })
    .await;
}

#[tokio::test]
async fn implicit_expected_amount_from_purchase_blocks_amount_tampering() {
    with_app(|| async {
        let driver = Arc::new(
            TestDriver::new()
                .purchase_id("tx-amt")
                .verify_answer(VerifyAnswer::TamperedAmount(rial(10_000))),
        );

        register("test", driver.clone()).await;

        let invoice = Invoice::new()
            .amount(rial(12_500))
            .transaction_id("order-amt");

        multipay::via("test").purchase(invoice).await.unwrap();

        let error = multipay::via("test")
            .verify(confirm("tx-amt"))
            .await
            .unwrap_err();

        assert_eq!(error.kind(), ErrorKind::AmountMismatch);
        assert_eq!(error.stage(), Stage::Verify);
    })
    .await;
}

#[tokio::test]
async fn uncertain_verify_blocks_blind_reverify() {
    with_app(|| async {
        let driver = Arc::new(TestDriver::new().verify_answer(VerifyAnswer::UncertainFirst));

        register("test", driver.clone()).await;

        let request = confirm("tx-unc").expect(rial(1_000));

        let first = multipay::via("test")
            .verify(request.clone())
            .await
            .unwrap_err();
        assert_eq!(first.kind(), ErrorKind::Uncertain);
        assert!(first.is_uncertain());

        let second = multipay::via("test").verify(request).await.unwrap_err();
        assert_eq!(second.kind(), ErrorKind::Uncertain);
        assert!(second.is_uncertain());
        assert_eq!(driver.verify_calls.load(Ordering::SeqCst), 1);
    })
    .await;
}

#[tokio::test]
async fn empty_transaction_id_rejected_at_verify_boundary() {
    with_app(|| async {
        let driver = Arc::new(TestDriver::new());

        register("test", driver.clone()).await;

        for id in ["", "   ", "\t"] {
            let error = multipay::via("test")
                .verify(VerifyRequest::new(id, Callback::new()))
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ErrorKind::Validation);
            assert_eq!(error.stage(), Stage::Callback);
        }

        assert_eq!(driver.verify_calls.load(Ordering::SeqCst), 0);
    })
    .await;
}

#[cfg(feature = "international")]
#[tokio::test]
async fn stripe_webhook_replayed_with_different_whitespace_is_refused() {
    with_app(|| async {
        let payment = multipay::with_json_config(
            r#"{"gateway":"stripe","gateways":{"stripe":{"secret_key":"sk_test_1","webhook_secret":"whsec_replay"}}}"#,
        )
        .unwrap();
        let time = i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .unwrap();
        let signed = |body: &str| {
            let digest = laravel_multipay::crypto::hmac_sha256(
                b"whsec_replay",
                format!("{time}.{body}").as_bytes(),
            )
            .unwrap();

            Callback::new()
                .with_headers([(
                    "Stripe-Signature".to_owned(),
                    format!("t={time},v1={}", hex::encode(digest)),
                )])
                .with_raw_body(body.as_bytes().to_vec())
        };
        let first_body = r#"{"id":"evt_replay_test","type":"payment_intent.succeeded","data":{"object":{"id":"pi_1"}}}"#;
        let replay_body = "{\n  \"type\": \"payment_intent.succeeded\",\n  \"id\": \"evt_replay_test\",\n  \"data\": {\n    \"object\": { \"id\": \"pi_1\" }\n  }\n}";

        let event = payment.verify_webhook(signed(first_body)).await.unwrap();
        assert_eq!(event.event_id.as_deref(), Some("evt_replay_test"));

        let error = payment
            .verify_webhook(signed(replay_body))
            .await
            .unwrap_err();

        assert_eq!(error.kind(), ErrorKind::DuplicateWebhook);
        assert!(error.is_duplicate_webhook());
    })
    .await;
}
