# Changelog

## 0.2.0 — 2026-12-27

- Upgraded to `laravel-rust` 0.7.
- Hardened `LaravelCacheTokenStore`: `put` re-inserts an expired token with an atomic `add` and
  reports a conflict when a concurrent caller inserted a different invoice, and `take` releases
  its claim when the token is missing so a premature callback cannot block a later `put`.

## 0.1.3 — 2026-12-25

- Set `homepage` metadata in `Cargo.toml`.

## 0.1.2 — 2026-12-25

- Webhook events now carry the provider's own event id in `WebhookEvent::event_id` across
  Stripe, Paddle, Square, Razorpay, Adyen, Lemon Squeezy, Xendit, Tap, PayTabs and NOWPayments,
  so replay deduplication is unaffected by JSON formatting or whitespace.
- The Persian gateway summary in `README.md` now lists سپ (سامان الکترونیک) and سامان (SOAP)
  separately.

## 0.1.1 — 2026-12-25

- Added a concise Persian gateway summary to `README.md` for crates.io Persian search discoverability.

## 0.1.0 — 2026-12-25

- One API over 62 gateways: Iranian IPGs, buy-now-pay-later and credit providers, legacy and SOAP
  gateways, international, EU, MENA and crypto providers, and the built-in `local` and `offline`
  gateways.
- `purchase`, `verify`, `settle`, `reverse`, `refund`, `cancel`, `status`, eligibility, cart
  updates, delivery reports, balance and webhook verification, each driver answering `Unsupported`
  where its provider has no such capability.
- Feature groups `iran-ipg`, `iran-bnpl`, `iran-legacy`, `soap` and `international`, all on by
  default; `soap` also gates the XML reader.
- A driver trait and registry, so an application registers a driver of its own or replaces a
  shipped one for a test.
- Amounts kept as exact integers in minor units, in rials, tomans, and international currencies.
- Settings read from `MULTIPAY_*` variables, replaceable in code, and a tenant's JSON settings
  through `multipay::with_json_config` over each gateway's own settings struct.
- Errors that name the step, the gateway, its own code and the HTTP status, and say whether the
  outcome is uncertain, already verified, user cancelled, retryable or permanent, with a
  serializable `ErrorReport` that holds no credential or card number.
- Webhook verification for Stripe, Paddle, NOWPayments, PayTabs, Tap, Square, Razorpay, Xendit,
  Adyen and Lemon Squeezy, over the body exactly as it arrived.
- Each provider's published signature scheme is followed: Stripe signs the raw bytes and accepts
  PaymentIntent callbacks; Paddle allows a 5-second timestamp window and maps adjustment events to
  their transaction; NOWPayments uses its official SDK's sorted compact JSON; Tap builds its
  canonical labelled field string with standard currency decimals; Square signs the notification
  URL followed by the body (`MULTIPAY_SQUARE_WEBHOOK_URL`); Adyen decodes its hex HMAC key and
  checks every notification item; Xendit and Lemon Squeezy no longer reject late notifications by
  their creation time.
- Iranian drivers bind callback ids to the saved payment before any request, compare verify
  amounts through the crate's rials helper, and classify gateway refusals into the crate's error
  kinds; request shapes, SOAP envelopes, endpoints and order-id hashes follow the current
  provider specifications.
- International API calls follow current provider contracts: Mollie sends amount values without
  the currency, PayTabs refunds through `/payment/request`, Razorpay reads order payments from the
  documented endpoint, and Adyen reads sessions at `/v71/sessions/{sessionId}`.
- Added `Currency::Omr` and `Currency::Jod` as three-decimal currencies and
  `SquareConfig::webhook_url` (`MULTIPAY_SQUARE_WEBHOOK_URL`).
- Credentials wrapped in `Secret`, redacted in `Debug` output and wiped on drop; the shared HTTP
  client follows no redirect and never retries.
- A per-application `fake` recorder with `assert_purchased`, `assert_verified`, `assert_settled`,
  `assert_refunded`, `assert_nothing_called` and scripted answers.
- A concurrency, idempotency and anti-replay guard (`src/guard.rs`, ADR 0004): atomic cache claims
  through `IdempotencyStore` (`LaravelCacheIdempotencyStore` and `MemoryIdempotencyStore`) cover
  purchase idempotency keys, payment bindings (`Invoice::subject`, `VerifyRequest::subject`, stored
  expected amount), verify single-flight locks with a `Verified`/`Uncertain` ledger, gateway
  `reference_id` ownership, webhook deduplication (`WebhookEvent::event_id` or body hash) and
  single-use token reads. Layer B documents the PostgreSQL unique constraints and atomic
  `UPDATE ... WHERE status = ... RETURNING` transition in the README.
- `ErrorKind::ConcurrentRequest`, `ErrorKind::IdempotencyConflict` and
  `ErrorKind::DuplicateWebhook` with `is_concurrent()`, `is_conflict()` and
  `is_duplicate_webhook()`, plus `MULTIPAY_GUARD_TTL` and `MULTIPAY_LOCK_TTL` settings.
- `tests/security_concurrency.rs` covers 20-way verify and token races, double verify on an
  idempotent gateway, cross-order replay, duplicate bank reference ids, concurrent purchase with
  one idempotency key, concurrent and sequential webhook replay, inherited amount checking,
  uncertain reverification and empty transaction ids.
- CI runs formatting, clippy with all and no default features, the feature matrix tests, rustdoc
  with warnings denied, `cargo deny check` and `cargo audit`.
