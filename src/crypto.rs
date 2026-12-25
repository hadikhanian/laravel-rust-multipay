//! The signatures and the encryption gateways ask for.
//!
//! Nothing here authenticates a ciphertext by itself: a gateway's protocol says what else
//! travels with one, such as a signature over it.

use aes::cipher::block_padding::Pkcs7;
use aes::cipher::{BlockModeDecrypt, BlockModeEncrypt, KeyInit, KeyIvInit};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use hmac::{Hmac, Mac};
use num_bigint::BigUint;
use sha1::{Digest as _, Sha1};
use sha2::{Sha256, Sha512};
use subtle::ConstantTimeEq as _;

use crate::error::{Error, ErrorKind, Result, Stage};

type Aes128Cbc = cbc::Encryptor<aes::Aes128>;
type Aes256Cbc = cbc::Encryptor<aes::Aes256>;
type TripleDesEcb = ecb::Encryptor<des::TdesEde3>;
type TripleDesEcbTwoKeys = ecb::Encryptor<des::TdesEde2>;

/// The HMAC-SHA256 of `data` under `key`.
///
/// # Errors
///
/// Fails only for a key the HMAC can't be built from.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> Result<[u8; 32]> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).map_err(|_| unusable_key())?;
    mac.update(data);

    let mut digest = [0; 32];
    digest.copy_from_slice(&mac.finalize().into_bytes());

    Ok(digest)
}

/// The HMAC-SHA512 of `data` under `key`.
///
/// # Errors
///
/// Fails only for a key the HMAC can't be built from.
pub fn hmac_sha512(key: &[u8], data: &[u8]) -> Result<[u8; 64]> {
    let mut mac = Hmac::<Sha512>::new_from_slice(key).map_err(|_| unusable_key())?;
    mac.update(data);

    let mut digest = [0; 64];
    digest.copy_from_slice(&mac.finalize().into_bytes());

    Ok(digest)
}

/// Whether `expected` is the HMAC-SHA256 of `data`, compared in time that doesn't depend on
/// where the two differ.
#[must_use]
pub fn hmac_matches(key: &[u8], data: &[u8], expected: &[u8]) -> bool {
    // A key the MAC can't be built from fails the check, as a wrong signature does.
    Hmac::<Sha256>::new_from_slice(key).is_ok_and(|mut mac| {
        mac.update(data);

        mac.verify_slice(expected).is_ok()
    })
}

/// Whether two values are equal, in time that doesn't depend on where they differ.
#[must_use]
pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    bool::from(left.ct_eq(right))
}

/// Seal `plaintext` with AES-128-CBC or AES-256-CBC and PKCS#7 padding.
///
/// # Errors
///
/// Fails when the key isn't 16 or 32 bytes long.
pub fn aes_cbc_encrypt(key: &[u8], iv: &[u8; 16], plaintext: &[u8]) -> Result<Vec<u8>> {
    Ok(match key.len() {
        16 => Aes128Cbc::new(array(key)?.into(), iv.into()).encrypt_padded_vec::<Pkcs7>(plaintext),
        32 => Aes256Cbc::new(array(key)?.into(), iv.into()).encrypt_padded_vec::<Pkcs7>(plaintext),
        _ => return Err(wrong_key_length(key.len(), "16 or 32")),
    })
}

/// Open what [`aes_cbc_encrypt`] sealed.
///
/// # Errors
///
/// Fails when the key's length is wrong, or when the ciphertext was cut, changed, or sealed with
/// another key or IV.
pub fn aes_cbc_decrypt(key: &[u8], iv: &[u8; 16], ciphertext: &[u8]) -> Result<Vec<u8>> {
    let opened = match key.len() {
        16 => cbc::Decryptor::<aes::Aes128>::new(array(key)?.into(), iv.into())
            .decrypt_padded_vec::<Pkcs7>(ciphertext),
        32 => cbc::Decryptor::<aes::Aes256>::new(array(key)?.into(), iv.into())
            .decrypt_padded_vec::<Pkcs7>(ciphertext),
        _ => return Err(wrong_key_length(key.len(), "16 or 32")),
    };

    opened.map_err(|_| changed())
}

/// The RSA-SHA1 signature of `message`, made with the private key of an XML `<RSAKeyValue>`.
///
/// Some Iranian gateways take a signature made this way. The key needs `Modulus`, `Exponent`,
/// `P`, `Q`, and `D`, which is derived from `P` and `Q` when it's missing.
///
/// # Errors
///
/// Fails when the key has a part missing or unreadable, or when the key is too small to sign.
pub fn rsa_xml_sign(xml: &str, message: &[u8]) -> Result<Vec<u8>> {
    sign_xml(xml, message)
}

/// Check an RSA-SHA1 signature made with the public part of an XML `<RSAKeyValue>`.
///
/// # Errors
///
/// Fails when the key has a part missing or unreadable, or when the signature has another length
/// than the key.
pub fn rsa_xml_verify(xml: &str, message: &[u8], signature: &[u8]) -> Result<bool> {
    let (modulus, exponent) = public_key(xml)?;

    rsa_pkcs1v15_verify(&modulus, &exponent, &Sha1::digest(message), signature)
}

/// Encrypt `plaintext` with an RSA public key and PKCS#1 v1.5 padding, for a gateway that takes
/// card details encrypted with a modulus and an exponent.
///
/// # Errors
///
/// Fails when the plaintext is longer than the key can hold, or when the key is too small.
pub fn rsa_pkcs1v15_encrypt(
    modulus: &BigUint,
    exponent: &BigUint,
    plaintext: &[u8],
) -> Result<Vec<u8>> {
    let modulus_bytes = modulus.to_bytes_be();
    let size = modulus_bytes.len();
    // RFC 8017, section 7.2.1: `00 02`, at least eight random non-zero bytes, `00`, the message.
    let random = size
        .checked_sub(plaintext.len() + 3)
        .filter(|random| size >= 256 && *random >= 8)
        .ok_or_else(|| {
            invalid("the plaintext is too long for the RSA key, or the key is too small")
        })?;
    let mut padded = vec![0; size];

    padded[1] = 2;
    for byte in &mut padded[2..2 + random] {
        // PKCS#1 padding has no zero byte, so a drawn zero draws again.
        loop {
            getrandom::fill(std::slice::from_mut(byte)).map_err(|_| unavailable())?;
            if *byte != 0 {
                break;
            }
        }
    }
    padded[2 + random] = 0;
    padded[3 + random..].copy_from_slice(plaintext);

    let sealed = BigUint::from_bytes_be(&padded)
        .modpow(exponent, modulus)
        .to_bytes_be();
    let mut ciphertext = vec![0; size];
    ciphertext[size - sealed.len()..].copy_from_slice(&sealed);

    Ok(ciphertext)
}

/// Check an RSA PKCS#1 v1.5 signature over a SHA-1 digest, given the public key's numbers.
///
/// # Errors
///
/// Fails when the signature has another length than the modulus.
pub fn rsa_pkcs1v15_verify(
    modulus: &BigUint,
    exponent: &BigUint,
    digest: &[u8],
    signature: &[u8],
) -> Result<bool> {
    let size = modulus.to_bytes_be().len();

    if signature.len() != size {
        return Err(invalid("the signature has another length than the RSA key"));
    }

    let mut tail = vec![0];
    tail.extend(signature_prefix(digest.len()));
    tail.extend(digest);

    let mut expected = vec![0xff; size];
    expected[0] = 0;
    expected[1] = 1;
    let at = size
        .checked_sub(tail.len())
        .filter(|at| *at >= 8)
        .ok_or_else(|| invalid("the RSA key is too small for this digest"))?;
    expected[at..].copy_from_slice(&tail);

    let recovered = BigUint::from_bytes_be(signature)
        .modpow(exponent, modulus)
        .to_bytes_be();
    let mut decoded = vec![0; size - recovered.len()];
    decoded.extend(recovered);

    Ok(constant_time_eq(&decoded, &expected))
}

/// The DER `DigestInfo` that PKCS#1 v1.5 puts in front of a SHA-1 digest.
fn signature_prefix(digest_length: usize) -> Vec<u8> {
    const SHA1: &[u8] = &[
        0x30, 0x21, 0x30, 0x09, 0x06, 0x05, 0x2b, 0x0e, 0x03, 0x02, 0x1a, 0x05, 0x00, 0x04, 0x14,
    ];

    if digest_length == 20 {
        SHA1.to_vec()
    } else {
        Vec::new()
    }
}

/// Seal `plaintext` with Triple DES in ECB and PKCS#7 padding.
///
/// # Errors
///
/// Fails when the key isn't 16 or 24 bytes long.
pub fn triple_des_ecb_encrypt(key: &[u8], plaintext: &[u8]) -> Result<Vec<u8>> {
    Ok(match key.len() {
        16 => TripleDesEcbTwoKeys::new(array(key)?.into()).encrypt_padded_vec::<Pkcs7>(plaintext),
        24 => TripleDesEcb::new(array(key)?.into()).encrypt_padded_vec::<Pkcs7>(plaintext),
        _ => return Err(wrong_key_length(key.len(), "16 or 24")),
    })
}

/// Open what [`triple_des_ecb_encrypt`] sealed.
///
/// # Errors
///
/// Fails when the key's length is wrong, or when the ciphertext was cut, changed, or sealed with
/// another key.
pub fn triple_des_ecb_decrypt(key: &[u8], ciphertext: &[u8]) -> Result<Vec<u8>> {
    let opened = match key.len() {
        16 => ecb::Decryptor::<des::TdesEde2>::new(array(key)?.into())
            .decrypt_padded_vec::<Pkcs7>(ciphertext),
        24 => ecb::Decryptor::<des::TdesEde3>::new(array(key)?.into())
            .decrypt_padded_vec::<Pkcs7>(ciphertext),
        _ => return Err(wrong_key_length(key.len(), "16 or 24")),
    };

    opened.map_err(|_| changed())
}

fn sign_xml(xml: &str, message: &[u8]) -> Result<Vec<u8>> {
    let number = |part: &str| -> Result<BigUint> {
        xml_value(xml, part)
            .filter(|bytes| !bytes.is_empty())
            .map(|bytes| BigUint::from_bytes_be(&bytes))
            .ok_or_else(|| missing(part))
    };
    let (modulus, exponent) = public_key(xml)?;
    let private = match xml_value(xml, "D").filter(|bytes| !bytes.is_empty()) {
        Some(bytes) => BigUint::from_bytes_be(&bytes),
        None => derive_exponent(&exponent, &number("P")?, &number("Q")?)?,
    };
    let size = modulus.to_bytes_be().len();
    let digest = Sha1::digest(message);
    let mut tail = vec![0];
    tail.extend(signature_prefix(digest.len()));
    tail.extend(digest);
    if tail.len() + 8 > size || size < 128 {
        return Err(invalid("the XML RSA key is too small to sign with"));
    }

    // RFC 8017, sections 9.2 and 8.2.1: the digest with its prefix, padded, then the private operation.
    let mut encoded = vec![0xff; size];
    encoded[0] = 0;
    encoded[1] = 1;
    encoded[size - tail.len()..].copy_from_slice(&tail);
    let signature = private_operation(&BigUint::from_bytes_be(&encoded), &private, &modulus);
    let mut signed = vec![0; size];
    signed[size - signature.to_bytes_be().len()..].copy_from_slice(&signature.to_bytes_be());

    Ok(signed)
}

/// The private RSA operation, `base` to the `exponent` modulo `modulus`.
///
/// Every step of the fixed-length loop squares, multiplies by a factor, and reduces, whichever
/// bit the exponent has, so the time doesn't follow the exponent's bits.
fn private_operation(base: &BigUint, exponent: &BigUint, modulus: &BigUint) -> BigUint {
    let one = BigUint::from(1u8);
    let bits = modulus.bits() as usize;
    let exponent = exponent.to_bytes_be();
    let mut result = one.clone();
    let mut power = base.clone();

    let length = exponent.len();

    for bit in 0..bits {
        let set =
            u8::from(length > bit / 8 && exponent[length - 1 - bit / 8] & (1 << (bit % 8)) != 0);
        let factor = &one + ((&power - &one) * BigUint::from(set));

        result = (&result * &factor) % modulus;
        power = (&power * &power) % modulus;
    }

    result
}

fn derive_exponent(exponent: &BigUint, p: &BigUint, q: &BigUint) -> Result<BigUint> {
    use num_integer::Integer as _;

    let one = BigUint::from(1u8);
    if *p <= one || *q <= one {
        return Err(invalid("the XML RSA key's `P` and `Q` are too small"));
    }
    let (p, q) = (p - &one, q - &one);

    exponent
        .modinv(&p.lcm(&q))
        .ok_or_else(|| invalid("the XML RSA key's `D` can't be derived from its parts"))
}

/// The modulus and the exponent of an XML key's public part.
fn public_key(xml: &str) -> Result<(BigUint, BigUint)> {
    let part = |name: &str| -> Result<BigUint> {
        xml_value(xml, name)
            .filter(|bytes| !bytes.is_empty())
            .map(|bytes| BigUint::from_bytes_be(&bytes))
            .ok_or_else(|| missing(name))
    };

    Ok((part("Modulus")?, part("Exponent")?))
}

/// One `<Name>value</Name>` element's value of an XML key, decoded from base64.
fn xml_value(xml: &str, name: &str) -> Option<Vec<u8>> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;

    BASE64.decode(xml[start..end].trim()).ok()
}

fn array<const N: usize>(key: &[u8]) -> Result<&[u8; N]> {
    key.try_into().map_err(|_| wrong_key_length(key.len(), ""))
}

fn changed() -> Error {
    invalid("the ciphertext was cut or changed, or sealed with another key or IV")
}

fn missing(part: &str) -> Error {
    invalid(format!("the XML RSA key has no readable `<{part}>`"))
}

fn wrong_key_length(length: usize, expected: &str) -> Error {
    invalid(format!(
        "an encryption key is {expected} bytes long, and this one is {length}"
    ))
}

fn invalid(message: impl Into<String>) -> Error {
    Error::validation(Stage::Validation, message)
}

fn unusable_key() -> Error {
    invalid("the HMAC can't be built from this key")
}

fn unavailable() -> Error {
    Error::new(
        ErrorKind::Transient,
        Stage::Purchase,
        "the system's random numbers or RSA provider weren't available",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fixed_length_private_operation_matches_a_plain_one() {
        let (modulus, private) = (BigUint::from(999_999_733u32), BigUint::from(987_654_321u32));
        let base = BigUint::from(12_345u32);

        assert_eq!(
            private_operation(&base, &private, &modulus),
            base.modpow(&private, &modulus)
        );

        let modulus = BigUint::from_bytes_be(&xml_value(XML_PRIVATE_KEY, "Modulus").unwrap());
        let private = BigUint::from_bytes_be(&xml_value(XML_PRIVATE_KEY, "D").unwrap());

        assert_eq!(
            private_operation(&BigUint::from(12_345u32), &private, &modulus),
            BigUint::from(12_345u32).modpow(&private, &modulus)
        );
    }

    fn hex(text: &str) -> Vec<u8> {
        hex::decode(text).unwrap()
    }

    #[test]
    fn hmacs_match_the_reference_vectors() {
        // RFC 4231, test cases 1 and 2.
        let key = [0x0b; 20];

        assert_eq!(
            hex::encode(hmac_sha256(&key, b"Hi There").unwrap()),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        assert_eq!(
            hex::encode(hmac_sha512(&key, b"Hi There").unwrap()),
            "87aa7cdea5ef619d4ff0b4241a1d6cb02379f4e2ce4ec2787ad0b30545e17cdedaa833b7d6b8a702038b274eaea3f4e4be9d914eeb61f1702e696c203a126854"
        );
        assert_eq!(
            hex::encode(hmac_sha256(b"Jefe", b"what do ya want for nothing?").unwrap()),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        assert_eq!(
            hex::encode(hmac_sha512(b"Jefe", b"what do ya want for nothing?").unwrap()),
            "164b7a7bfcf819e2e395fbe73b56e0a387bd64222e831fd610270cd7ea2505549758bf75c05a994a6d034f65f8f0e6fdcaeab1a34d4a6b4b636e070a38bce737"
        );
    }

    #[test]
    fn a_webhook_signature_is_compared_without_leaking_its_value() {
        let key = b"whsec_test";
        let body = b"{\"paid\":true}";
        let digest = hex::encode(hmac_sha256(key, body).unwrap());

        assert!(hmac_matches(key, body, &hex::decode(&digest).unwrap()));
        let wrong_body = hmac_matches(key, b"{\"paid\":false}", digest.as_bytes());
        let mut flipped = digest.into_bytes();
        flipped[63] = if flipped[63] == b'0' { b'1' } else { b'0' };
        assert!(!hmac_matches(key, body, &flipped));
        assert!(!wrong_body);
        assert!(!hmac_matches(key, body, b"short"));
        assert!(constant_time_eq(b"same", b"same"));
        assert!(!constant_time_eq(b"same", b"other"));
    }

    #[test]
    fn aes_cbc_matches_the_reference_vectors() {
        // NIST SP 800-38A, F.2.1 and F.2.3, with PKCS#7 padding.
        let iv: [u8; 16] = hex("000102030405060708090a0b0c0d0e0f").try_into().unwrap();
        let plaintext = hex(
            "6bc1bee22e409f96e93d7e117393172aae2d8a571e03ac9c9eb76fac45af8e5130c81c46a35ce411e5fbc1191a0a52eff69f2445df4f9b17ad2b417be66c3710",
        );

        let sealed =
            aes_cbc_encrypt(&hex("2b7e151628aed2a6abf7158809cf4f3c"), &iv, &plaintext).unwrap();
        assert_eq!(
            hex::encode(&sealed),
            "7649abac8119b246cee98e9b12e9197d5086cb9b507219ee95db113a917678b273bed6b8e3c1743b7116e69e222295163ff1caa1681fac09120eca307586e1a78cb82807230e1321d3fae00d18cc2012"
        );

        let sealed = aes_cbc_encrypt(
            &hex("603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4"),
            &iv,
            &plaintext,
        )
        .unwrap();
        assert_eq!(
            hex::encode(&sealed),
            "f58c4c04d6e5f1ba779eabfb5f7bfbd69cfc4e967edb808d679f777bc6702c7d39f23369a9d9bacfa530e26304231461b2eb05e2c39be9fcda6c19078c6a9d1b3f461796d6b0d6b2e0c2a72b4d80e644"
        );
        assert_eq!(
            aes_cbc_decrypt(
                &hex("603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4"),
                &iv,
                &sealed
            )
            .unwrap(),
            plaintext
        );
    }

    #[test]
    fn a_wrong_key_or_a_tampered_ciphertext_fails_instead_of_returning_text() {
        let iv = [7; 16];
        let sealed = aes_cbc_encrypt(&[9; 16], &iv, b"5022291044561569").unwrap();
        let mut tampered = sealed.clone();
        tampered[0] ^= 1;

        assert!(aes_cbc_decrypt(&[9; 16], &iv, &sealed).unwrap() == b"5022291044561569");
        assert!(aes_cbc_decrypt(&[8; 16], &iv, &sealed).is_err());
        assert!(aes_cbc_decrypt(&[9; 16], &iv, &tampered).is_err());
        assert!(aes_cbc_decrypt(&[9; 16], &iv, &sealed[..15]).is_err());
        assert!(aes_cbc_encrypt(&[9; 24], &iv, b"x").is_err());
        assert!(aes_cbc_encrypt(&[9; 15], &iv, b"x").is_err());
    }

    #[test]
    fn triple_des_ecb_matches_the_reference_vector() {
        // OpenSSL's `des-ede3-ecb` over the same key and text, with PKCS#7 padding.
        let key = hex("0123456789abcdef23456789abcdef01456789abcdef0123");
        let text = b"The quick brown fox jumps over the lazy dog";
        let sealed = triple_des_ecb_encrypt(&key, text).unwrap();

        assert_eq!(
            hex::encode(&sealed),
            "1ccf23869d09333ecce21c8112256fe668d5c05dd9b6b9006654a8e95d9d9288adc8bc4b8d7d5bfe1658878a799b1056"
        );
        assert_eq!(triple_des_ecb_decrypt(&key, &sealed).unwrap(), text);
        assert!(triple_des_ecb_decrypt(&key, &sealed[..8]).is_err());
        assert_eq!(
            triple_des_ecb_encrypt(&key[..16], text).unwrap().len(),
            sealed.len()
        );
        assert!(triple_des_ecb_encrypt(&key[..15], text).is_err());
        assert!(triple_des_ecb_encrypt(&key[..20], text).is_err());
    }

    /// A key generated in `/tmp` for this test and used nowhere else.
    const XML_PRIVATE_KEY: &str = concat!(
        "<RSAKeyValue><Modulus>y+P3o0+1fPsdN4xUSQ2F1m/bqzqQSoDEJvIo4p/cL+ywAS51MDEqz3xwhgIgkRgSxq5MvDMDvikA5I",
        "WRTbu640Wl41VnBlQt7cq7dAua8mDqmcksZPOJqEoOQM63Ab16QF3uEOwwbFXAjU7K0mGJE1hx8QAa6Cq4Mi+sEoIy7uzORU7xNw",
        "jRY1zwNaOraeukgnv2qmLZt5sg2JkbPZIrsltqhVTUmAi6bYZGOEGeBl6xpsy28fkGyT0UXHGudx53er8h8BOibCmfXqJICfgjZY",
        "nB3PmhZlisD3tvsoNf7vEvV5OYGv4PTFSwQEihWcQcATkRYOPik5nabYMTKFCaoQ==</Modulus><Exponent>AQAB</Exponent",
        "><D>AySU/AC/O4wdJrQIVf3cxJnshbSz61MVxaOAA/d1VTeJkm4XIZEwyk+eMNb3mKxO40lF6WotpkdzEiK5MydypZIsoO70xRR5",
        "0Vo0USZ55X80aelqWytvds9emIBbPQjmPte30w1/VQHYziYobW1nl8DPn6ikpt7RiwQAkSKOHZApwFCzZ34zmm0YfDM7EqkCujNe",
        "0Vy1NQVsuSD10Og583qQOSo+SC8GhU9J/Jup8ryK6uiDrmXJ/s9JQ92S70AEzyy8WAkOjkT3MZMQIahqE+OCy6gvhk9pI7p3/KVo",
        "Ie8CGAXpQpxizueEK1uqrckKvtuJnaJFSOACQc+3lS7eEQ==</D><P>6anQAazlOcQlDlDn4hBU2Wq/apSUOPaUFumSu33sBD1i2",
        "7UDWCM1w5CsoSwxeHnXT9GX84CEXC84xorpjvx90UKwfLAlI3xQ5AV0VbqO6J6IQx8OIi/62pg3GFOjZF8xKt00QesItwT82XVx6",
        "JhBdo7ZRGPbCObVXPbc0O28G9E=</P><Q>32GOid+7fb3yRpnYJYMwqrKvvXpNoY53MxlS7YAmKTiVELDUjb5YZn5gk/EYVMripN",
        "L6yMbIUsq5+nuWi0Ds++KYNaZgMzj4cY3lrapIeZqRgWcAIUnys+n1mSti3E0Ck94EvCQ2N3UZ76BgXD4VYfnaxLQ1Zu8XX6+kHa",
        "BJ1dE=</Q><DP>Yv0htdP9OD+0QyBbXBX3HDRw60IOmSM9EYfaNbve5NzsqI9C32/rMvJzb8Q9IQDdCl+MtAfaCwOmVdY7o+urkZ",
        "9jDS/CTAo6ap807ayfJkUjDOx3HFyfNUQO8ytbqQX62mHj5ZkglAh05dsvao42DXfu614ySM8hzMR4P7q3WkE=</DP><DQ>ZnHvV",
        "PvumLRMMGTN5CZOY3qfbl5wy+7ya9TpW1KyLaVtd8IhOQBaumarFC414m1JlB3ONdY0eQPQVzfmyuZzyPEarUAoTlWKW0mgVA0MP",
        "/jLUnVScfHgBPL/V8e2ByKqU/Y2ZbKVyslBo8wBZUxzsgNMeXnMI/Dy30dGFPA17IE=</DQ><InverseQ>VbMmgGB6ReqHnqV5Hz",
        "tiuMixCR9pZtlD3XYecb5h6p3Ctshml12y0kXMmmp0yqvqoNoRdrxMk6H6A/CXvG4XqIiweyuobsvB9RjU7cRZNBHrFy7wdMHIkX",
        "2LHMyRyRr7C0aIg0lQStKpyWYXTAbl3+JFEd1zN8708fPep7nTV2w=</InverseQ></RSAKeyValue>",
    );

    /// The same key without its `D`, as a gateway may send it.
    const XML_PRIVATE_KEY_WITHOUT_D: &str = concat!(
        "<RSAKeyValue><Modulus>y+P3o0+1fPsdN4xUSQ2F1m/bqzqQSoDEJvIo4p/cL+ywAS51MDEqz3xwhgIgkRgSxq5MvDMDvikA5I",
        "WRTbu640Wl41VnBlQt7cq7dAua8mDqmcksZPOJqEoOQM63Ab16QF3uEOwwbFXAjU7K0mGJE1hx8QAa6Cq4Mi+sEoIy7uzORU7xNw",
        "jRY1zwNaOraeukgnv2qmLZt5sg2JkbPZIrsltqhVTUmAi6bYZGOEGeBl6xpsy28fkGyT0UXHGudx53er8h8BOibCmfXqJICfgjZY",
        "nB3PmhZlisD3tvsoNf7vEvV5OYGv4PTFSwQEihWcQcATkRYOPik5nabYMTKFCaoQ==</Modulus><Exponent>AQAB</Exponent",
        "><P>6anQAazlOcQlDlDn4hBU2Wq/apSUOPaUFumSu33sBD1i27UDWCM1w5CsoSwxeHnXT9GX84CEXC84xorpjvx90UKwfLAlI3xQ",
        "5AV0VbqO6J6IQx8OIi/62pg3GFOjZF8xKt00QesItwT82XVx6JhBdo7ZRGPbCObVXPbc0O28G9E=</P><Q>32GOid+7fb3yRpnYJ",
        "YMwqrKvvXpNoY53MxlS7YAmKTiVELDUjb5YZn5gk/EYVMripNL6yMbIUsq5+nuWi0Ds++KYNaZgMzj4cY3lrapIeZqRgWcAIUnys",
        "+n1mSti3E0Ck94EvCQ2N3UZ76BgXD4VYfnaxLQ1Zu8XX6+kHaBJ1dE=</Q><DP>Yv0htdP9OD+0QyBbXBX3HDRw60IOmSM9EYfaN",
        "bve5NzsqI9C32/rMvJzb8Q9IQDdCl+MtAfaCwOmVdY7o+urkZ9jDS/CTAo6ap807ayfJkUjDOx3HFyfNUQO8ytbqQX62mHj5Zkgl",
        "Ah05dsvao42DXfu614ySM8hzMR4P7q3WkE=</DP><DQ>ZnHvVPvumLRMMGTN5CZOY3qfbl5wy+7ya9TpW1KyLaVtd8IhOQBaumar",
        "FC414m1JlB3ONdY0eQPQVzfmyuZzyPEarUAoTlWKW0mgVA0MP/jLUnVScfHgBPL/V8e2ByKqU/Y2ZbKVyslBo8wBZUxzsgNMeXnM",
        "I/Dy30dGFPA17IE=</DQ><InverseQ>VbMmgGB6ReqHnqV5HztiuMixCR9pZtlD3XYecb5h6p3Ctshml12y0kXMmmp0yqvqoNoRd",
        "rxMk6H6A/CXvG4XqIiweyuobsvB9RjU7cRZNBHrFy7wdMHIkX2LHMyRyRr7C0aIg0lQStKpyWYXTAbl3+JFEd1zN8708fPep7nTV",
        "2w=</InverseQ></RSAKeyValue>",
    );

    const XML_PUBLIC_KEY: &str = concat!(
        "<RSAKeyValue><Modulus>y+P3o0+1fPsdN4xUSQ2F1m/bqzqQSoDEJvIo4p/cL+ywAS51MDEqz3xwhgIgkRgSxq5MvDMDvikA5I",
        "WRTbu640Wl41VnBlQt7cq7dAua8mDqmcksZPOJqEoOQM63Ab16QF3uEOwwbFXAjU7K0mGJE1hx8QAa6Cq4Mi+sEoIy7uzORU7xNw",
        "jRY1zwNaOraeukgnv2qmLZt5sg2JkbPZIrsltqhVTUmAi6bYZGOEGeBl6xpsy28fkGyT0UXHGudx53er8h8BOibCmfXqJICfgjZY",
        "nB3PmhZlisD3tvsoNf7vEvV5OYGv4PTFSwQEihWcQcATkRYOPik5nabYMTKFCaoQ==</Modulus><Exponent>AQAB</Exponent",
        "></RSAKeyValue>",
    );

    /// The signature OpenSSL's `dgst -sha1 -sign` made over `SIGNED` with that key.
    const OPENSSL_SHA1_SIGNATURE: &str = concat!(
        "86532339d62b7700c45558b86c5d9cfc1b54af16be3ee79627352c74ede534db423fb84c893a4f44cedb4852e24c3a0b1b54",
        "ab7668a09bef83fccc433d8068c16f6c9f311a328168bac0fae2d3d70d3dadc1ef222a17d00cf55a053645e7a18c76fab931",
        "33907034f6a2253e014d58b59237e65b68d789b528714c710892fed25369e957c1311e27673173fc7391f3fa13304c22d3fa",
        "6dcf2d10f2b367d7d7d8fb87db724935f4410a1d4ed1f89ab353d24f7576a0752e1f7b47ece755e16906ac1b49c8f4e19a89",
        "9f9686951dff9fd9365d29112fcad33556959e8e8bc11b2605c4772348dd9b7fabee6903c052ae5d7e2f0b38616fc4b26e6a",
        "b4aedfe3bb4b",
    );

    const SIGNED: &[u8] = b"laravel-rust-multipay";
    const DECIMAL_MODULUS: &str = concat!(
        "2573879079109556915699530450754069982817257898591144575843056883120788590037607518311893884274975901",
        "8589079514627355815061296009439307697233026374715380306616272142934271368791706454797428121117547809",
        "6345369307010076902880795990325389846854233364409897549471550706214102801717384306843329530080382845",
        "5748229235650114701636351981161016627170243763151751349578021215442091144807693829187027856783682031",
        "0687324669523129174411966685496304097947825956818157181726384531015329065393674370301757597777065805",
        "3077722375557554170559033054098684489268200824595717262097651836625756264233476971810072610838122507",
        "29173391468698273",
    );

    const DECIMAL_EXPONENT: &str = "65537";

    fn parts(xml: &str) -> (Vec<u8>, Vec<u8>, BigUint, BigUint) {
        let modulus = BigUint::parse_bytes(DECIMAL_MODULUS.as_bytes(), 10).unwrap();
        let exponent = BigUint::parse_bytes(DECIMAL_EXPONENT.as_bytes(), 10).unwrap();

        (
            xml_value(xml, "Modulus").unwrap(),
            xml_value(xml, "Exponent").unwrap(),
            modulus,
            exponent,
        )
    }

    #[test]
    fn an_xml_key_signs_like_openssl_and_a_derived_private_part_matches() {
        let signature = rsa_xml_sign(XML_PRIVATE_KEY, SIGNED).unwrap();

        assert_eq!(hex::encode(&signature), OPENSSL_SHA1_SIGNATURE);
        assert_eq!(
            rsa_xml_sign(XML_PRIVATE_KEY_WITHOUT_D, SIGNED).unwrap(),
            signature
        );
        assert!(rsa_xml_verify(XML_PUBLIC_KEY, SIGNED, &signature).unwrap());
        assert!(!rsa_xml_verify(XML_PUBLIC_KEY, b"other message", &signature).unwrap());
        let mut flipped = signature;
        flipped[200] ^= 1;
        assert!(!rsa_xml_verify(XML_PUBLIC_KEY, SIGNED, &flipped).unwrap());

        let (modulus, exponent, n, e) = parts(XML_PUBLIC_KEY);

        assert_eq!(modulus, n.to_bytes_be());
        assert_eq!(exponent, e.to_bytes_be());
    }

    #[test]
    fn a_key_that_cannot_sign_is_refused() {
        for broken in [
            XML_PUBLIC_KEY,
            "<RSAKeyValue><Modulus>####</Modulus></RSAKeyValue>",
            "<RSAKeyValue />",
        ] {
            assert!(rsa_xml_sign(broken, SIGNED).is_err());
        }
        assert!(!rsa_xml_verify(XML_PUBLIC_KEY, SIGNED, &[0; 256]).unwrap());
        assert!(rsa_xml_verify("<RSAKeyValue />", SIGNED, &[0; 256]).is_err());
    }

    #[test]
    fn a_public_key_encrypts_what_the_private_key_opens() {
        let (_, _, modulus, exponent) = parts(XML_PUBLIC_KEY);

        let sealed = rsa_pkcs1v15_encrypt(&modulus, &exponent, b"card=5022-1234").unwrap();

        assert_eq!(sealed.len(), 256);
        assert_ne!(
            rsa_pkcs1v15_encrypt(&modulus, &exponent, b"card=5022-1234").unwrap(),
            sealed
        );
        assert!(rsa_pkcs1v15_encrypt(&modulus, &exponent, &[0; 246]).is_err());
        assert!(rsa_pkcs1v15_encrypt(&BigUint::from(3u32), &exponent, b"x").is_err());

        // The private key opens it: the private exponent turns the ciphertext into the PKCS#1
        // v1.5 block, whose end is the plaintext.
        let private = BigUint::from_bytes_be(&xml_value(XML_PRIVATE_KEY, "D").unwrap());
        let modulus = BigUint::from_bytes_be(&modulus.to_bytes_be());
        let opened = BigUint::from_bytes_be(&sealed)
            .modpow(&private, &modulus)
            .to_bytes_be();
        let block = vec![0; 256 - opened.len()];
        let mut block = block;
        block.extend(opened);

        assert_eq!(block[1], 2);
        assert!(block[2..14].iter().all(|byte| *byte != 0));
        assert_eq!(&block[242..], b"card=5022-1234");
    }
}
