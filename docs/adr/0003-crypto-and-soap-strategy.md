# 0003 — Crypto the gateways ask for, and SOAP read safely

## Status

Accepted, with one deviation from the plan (see "RSA-SHA1 signing").

## Context

Iranian gateways use older cryptography: RSA-SHA1 signatures over an XML `<RSAKeyValue>`
(Pasargad), RSA public-key encryption of card details given as a modulus and an exponent
(Irankish), 3DES ECB and AES-CBC, HMAC-signed webhooks, and SOAP 1.1 endpoints that answer in XML
with namespaces that differ between gateways. The `rsa 0.9` crate carries RUSTSEC-2023-0071
(Marvin attack, timing of decryption), so it isn't used.

## Decision

- **AES-CBC** (`aes 0.9`, `cbc 0.2`) for AES-128 and AES-256 with PKCS#7. A wrong key, a cut or a
  changed ciphertext fails; it never returns text.
- **3DES ECB** (`des 0.9`, `ecb 0.2`) with PKCS#7, with a 16- or a 24-byte key.
- **HMAC-SHA256 and HMAC-SHA512** (`hmac 0.13`, `sha2 0.11`), compared through the MAC's own
  constant-time check. `subtle` compares everything else that must not leak where it differs.
- **RSA public-key encryption** (`num-bigint`) for Irankish: PKCS#1 v1.5 type-2 padding with
  `getrandom`, then the public operation. No private key is involved, so the Marvin attack
  doesn't apply.
- **SOAP 1.1** (`roxmltree`, behind the `soap` feature). An envelope is built from this crate's
  own text, with every value escaped (`&`, `<`, `>`, `"`, `'`). A response is read by local
  element names in any namespace, and a SOAP 1.1 or 1.2 fault becomes an error instead of an empty
  answer. `roxmltree` is pure Rust, so the crate stays `#![forbid(unsafe_code)]` in its own code.

### RSA-SHA1 signing: deviation

The plan was to sign with `aws-lc-rs`. In `aws-lc-rs 1.20` the public API can't make an RSA-SHA1
signature: the parameter lookup returns none for SHA-1, no public encoding constant or
constructor accepts SHA-1, and no raw private-key operation is exposed. `aws-lc-rs` was therefore
removed from the dependencies rather than kept unused.

`rsa_xml_sign` (`src/crypto.rs`) follows RFC 8017 instead: the SHA-1 digest with its DER prefix is
padded to the modulus, and the private operation runs in a loop of fixed length that squares,
multiplies and reduces on every step, whichever bit the exponent has. The signature it makes is
checked in the tests against one made by OpenSSL's `dgst -sha1 -sign` with the same key.

This loop keeps the time from following the exponent's bits, but `num-bigint` isn't a
constant-time big-number library, so this is weaker than a signature made inside a constant-time
implementation.

## Consequences

- The crate has no dependency with an open advisory, and builds without a C toolchain for crypto.
- RSA-SHA1 signing is the one place whose side-channel resistance is limited. When a release of
  `aws-lc-rs` offers SHA-1 PKCS#1 signing or a raw private operation, the signing moves there and
  the test against the OpenSSL signature proves the change.
- SOAP is optional: an application that doesn't use a SOAP gateway doesn't compile the XML reader.
