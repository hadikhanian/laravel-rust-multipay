# 0002 — An error names its step, and an unknown outcome isn't a failure

## Status

Accepted.

## Context

A payment fails in ways that need different answers. A buyer who gives up is not an error to
retry, a gateway that answers `500` during a settle may already have moved the money, and a
confirm that runs twice must not deliver twice. A queue or an order state machine has to tell
these apart from the error alone.

## Decision

One `Error` type (`src/error.rs`) with:

- **`Stage`**: the step the error belongs to — `Config`, `Validation`, `Purchase`, `Callback`,
  `Verify`, `Settle`, `Refund`, `Reverse`, `Cancel`, `Status`, `Eligible`, `Update`, `Deliver`,
  `Balance`, `Webhook`.
- **`ErrorKind`**: why it failed — `Config`, `Validation`, `Unsupported`, `UserCancelled`,
  `Refused`, `AlreadyVerified`, `AmountMismatch`, `Uncertain`, `RateLimited`, `Transient`,
  `AuthFailed`, `WebhookInvalid`, `ProductionGuard`.
- The gateway's name, its own code, the transaction id and the HTTP status, so a log line or an
  alert row says which payment on which gateway.
- **`ErrorReport`** (`Error::report()`), a serializable record of exactly those fields. It never
  carries a credential or a card number, so it can be stored in an error table or sent to an
  alerting service.

Three questions have one answer each:

| Question | Answer |
| --- | --- |
| `is_retryable()` | `Transient` and `RateLimited`. |
| `is_uncertain()` | `Uncertain`. |
| `is_permanent()` | Neither of the above. |

**`Uncertain`** means the gateway may have completed the operation. The shared HTTP helpers
(`src/http.rs`) mark a transport failure, an unreadable answer, or a `408`, `409` or `5xx` status
as `Uncertain` when the step is `Verify`, `Settle`, `Refund` or `Reverse`, and as `Transient` on
every other step. An uncertain error is neither retried nor treated as failed: the payment's state
is read with `status`, or settled by hand, before the order moves on.

**`AlreadyVerified`** says a confirm that ran twice found the payment confirmed, so the caller
doesn't deliver again. **`UserCancelled`** says the buyer left the gateway, which is an outcome
of the buyer's choice rather than a gateway fault.

## Consequences

- A caller branches on `kind()` and the three questions, not on a provider's message.
- A driver for a new gateway only has to classify what the gateway answers; the HTTP helpers do
  that for it.
- The library doesn't retry, wait, or poll on its own. That belongs to the application's queue
  or job, which knows the order's state.
