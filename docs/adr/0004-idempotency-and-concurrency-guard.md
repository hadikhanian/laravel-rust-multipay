# 0004 — One caller wins, and a retry names the same payment

## Status

Accepted.

## Context

A white-box review of the payment facade found races that a gateway's own idempotency didn't
cover:

- `take` read a kept token and then deleted it, so two callbacks arriving together could both
  read the same invoice. The same check-then-act gap let a second purchase overwrite a kept
  invoice silently.
- Two concurrent `verify` calls for one payment both reached the gateway. Even a sequential
  second call reached a gateway whose verify is an idempotent `GET` and returned success again,
  so an application could deliver twice.
- A callback for payment A could carry payment B's order `subject` and the same amount, and the
  amount check alone passed.
- Two different payments could report the same bank `reference_id`, so a statement line matched
  two orders.
- Retrying a timed-out `purchase` minted a second payment at the gateway, and replaying a signed
  webhook delivered the same event twice.

## Decision

`src/guard.rs` adds one `IdempotencyStore` service, registered in the container by
`MultipayServiceProvider`, with two implementations:

- `LaravelCacheIdempotencyStore` uses the application's cache and only its atomic operations:
  `add` (`SET NX EX` on Redis, compare-and-swap in the memory driver), `get`, `put` and `forget`.
  It never calls `pull`, which is a non-atomic `get` followed by `forget`.
- `MemoryIdempotencyStore` does the same for one process and for tests.

Every claim is an atomic add. A failed add tells the caller what the winner left behind:

- **Token single use** (`src/token.rs`): `take` claims
  `multipay:token:claimed:{gateway}:{sha256(transaction_id)}`; only the winner reads and deletes
  the token. `put` refuses to replace an unexpired token that belongs to another invoice.
- **Purchase idempotency**: an `Invoice::idempotency_key` is claimed as `InFlight` with a
  fingerprint of gateway, amount, currency, callback URL, subject and invoice transaction id. An
  in-flight duplicate is `ConcurrentRequest`; a completed duplicate with the same fingerprint
  returns the stored `PurchaseResult` without calling the gateway; a different fingerprint is
  `IdempotencyConflict`. A non-uncertain failure releases the claim so the application can retry.
  An uncertain failure keeps it until the lock's TTL ends, so a blind retry can't mint a second
  payment.
- **Payment binding**: every successful purchase stores `PaymentBinding` (gateway, gateway
  transaction id, invoiced amount, subject) for `guard_ttl`. `verify` refuses a request whose
  subject differs from the bound one before calling the gateway, and inherits the bound amount
  when the request names no amount or invoice, so verification always checks the amount.
- **Verify single flight and ledger**: `verify` claims
  `multipay:verify:lock:{gateway}:{sha256(transaction_id)}`. A loser reads
  `multipay:verify:state:{gateway}:{sha256(transaction_id)}` and learns `AlreadyVerified`,
  `Uncertain` or `ConcurrentRequest`. The winner also checks the ledger inside the lock, then
  runs the driver. A verified receipt writes `Verified`; a gateway `AlreadyVerified` writes
  `Verified`; an uncertain outcome writes `Uncertain` and blocks blind reverification until the
  state is settled through `status` or by hand.
- **Gateway reference uniqueness**: a non-empty `reference_id` on a verified receipt claims
  `multipay:ref:{gateway}:{sha256(reference_id)}` with its transaction id as owner. Another
  transaction claiming the same reference gets `IdempotencyConflict`.
- **Webhook replay**: a verified webhook claims
  `multipay:webhook:{gateway}:{sha256(dedup_id)}`. The dedup id is `WebhookEvent::event_id` when
  the gateway sends one, otherwise a hash of gateway, event type, transaction id, reference id
  and the raw body. A repeated event is `DuplicateWebhook`.

The three new `ErrorKind` values are `ConcurrentRequest` (retryable), `IdempotencyConflict`
(permanent) and `DuplicateWebhook` (permanent). `Settings` adds `MULTIPAY_GUARD_TTL` (default
seven days) for completed records and `MULTIPAY_LOCK_TTL` (default 60 seconds) for locks and
in-flight purchases.

### Layer A and Layer B

The crate's guard is **Layer A**: it closes the race inside every process that shares the
application's cache. It is a fast path and a safety net, not the source of truth — a cache flush
or an eviction forgets guard records earlier than their TTL.

**Layer B** lives in the application's database, which is durable and transactional:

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

Insert the `payments` row when the purchase is kept, with its unique key; insert the order's
`subject` and `idempotency_key` before calling `purchase`; insert the `webhook_events` row inside
the same transaction that applies the webhook's state change. If the atomic `UPDATE ... WHERE
status = ... RETURNING` returns no row, another worker already moved the order — skip delivery.

## Consequences

- Retries are safe to send: the same idempotency key and invoice return the same purchase, and a
  second verify never delivers twice.
- A lost callback or an uncertain verify is resolved with `status` or by hand, never by a blind
  retry.
- `LaravelCacheIdempotencyStore` must point at a shared cache (Redis or the database cache) for
  the guard to hold across processes; the memory store covers one process and tests.
- `ConcurrentRequest` is retryable, so a caller can wait briefly and ask again; once the winner
  finishes, the retry sees the completed purchase or `AlreadyVerified`.
- The guard doesn't replace the database constraints: a cache eviction between the gateway's
  answer and the application's write is caught by Layer B's unique indexes and atomic update.
