# 0001 — One crate, one driver trait, one facade

## Status

Accepted.

## Context

Shetabit Multipay (PHP) puts every gateway behind one `Driver` abstract, and `laravel-rust` 0.5
ships no payment layer a package can add a gateway to. Gateways differ far more than SMS
providers: some only start and confirm a payment, some settle or reverse it, some answer in SOAP,
and some are buy-now-pay-later. Iranian gateways need RSA-SHA1 XML keys, 3DES and AES-CBC, and a
currency that is integer rials or tomans.

## Decision

One crate, `laravel-rust-multipay` (library `laravel_multipay`), with four parts:

- **`Driver` trait** (`src/gateway.rs`), object-safe through `BoxFuture`. `name`, `capabilities`,
  `purchase` and `verify` are required; every other operation has a default that answers an
  `Unsupported` error, so a gateway that lacks an operation fails instead of doing nothing.
  `DriverRegistry` lets an application register a driver of its own, under a shipped name or a
  new one.
- **`Pending` facade** (`src/pending.rs`, re-exported as `multipay`). It picks the gateway, runs
  one operation inside a tracing span, tells the application's observers, and applies the checks
  every gateway needs: a callback that names another payment is refused, and a paid amount that
  differs from the invoiced one is an `AmountMismatch`.
- **Typed and JSON settings** (`src/config.rs`). `Settings`, `LocalConfig` and `OfflineConfig`
  derive `Section` and read `MULTIPAY_*` variables. `multipay::with_json_config` reads the same
  `Settings` from JSON, so a tenant's row in a database configures a payment.
- **Feature groups**, all on by default: `iran-ipg`, `iran-bnpl`, `iran-legacy`, `soap`,
  `international`. Each group gates its drivers and settings; `soap` also gates the `roxmltree`
  reader.

A driver answers with what the gateway said and nothing else. It never retries and never
queues: the HTTP client follows no redirect and never retries, so an operation that moves money
is sent exactly once per call.

## Consequences

- An application changes gateway by changing one setting or one `via(..)` call.
- A gateway this crate doesn't ship can be registered without forking, and can replace a shipped
  one for a test.
- A fake answers every operation through the same facade, because it implements the same trait.
- `local` and `offline` are always built; the feature groups add 60 drivers, 62 in all.
