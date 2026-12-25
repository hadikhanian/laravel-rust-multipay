//! What the gateway drivers share: addresses, the values in a JSON answer, failed requests, and
//! access tokens a gateway issues for a while.

use std::borrow::Cow;
use std::fmt;
use std::future::Future;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use laravel::http::client;
use serde_json::Value;

use crate::config::checked_address;
use crate::error::{Error, ErrorKind, Result, Stage};
use crate::http;
use crate::money::{Currency, Money};
use crate::types::{Invoice, VerifyRequest};

/// How long before it expires a gateway's access token is dropped, so a request never leaves
/// with a token that runs out on the way.
const TOKEN_SKEW: Duration = Duration::from_secs(60);

/// What a request can leave behind when the gateway doesn't answer it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stakes {
    /// The request may have moved money, so a lost answer leaves the outcome unknown.
    MovesMoney,
    /// The request runs before the one that moves money, such as signing in or asking whether
    /// a payment is taken: a lost answer leaves nothing moved.
    MovesNothing,
}

impl Stakes {
    /// What an answer that never arrived leaves behind at this step.
    fn unknown(self, stage: Stage) -> ErrorKind {
        match self {
            Self::MovesMoney if stage.moves_money() => ErrorKind::Uncertain,
            _ => ErrorKind::Transient,
        }
    }

    /// The step a request that moves nothing is classified at, because nothing is unknown when
    /// it fails.
    const fn stage(self, stage: Stage) -> Stage {
        match self {
            Self::MovesMoney => stage,
            Self::MovesNothing => Stage::Validation,
        }
    }
}

/// An integer the gateway sent, as a JSON number or as a string of digits.
///
/// An amount never passes through a float: a number with a fraction is an integer only when the
/// fraction is zero.
#[must_use]
pub fn integer(value: &Value) -> Option<i64> {
    let digits = match value {
        Value::Number(number) => Cow::Owned(number.to_string()),
        Value::String(text) => Cow::Borrowed(text.trim()),
        _ => return None,
    };
    let (whole, fraction) = digits.split_once('.').unwrap_or((&digits, ""));

    (fraction.is_empty() || fraction.bytes().all(|byte| byte == b'0'))
        .then(|| whole.parse().ok())
        .flatten()
}

/// Text the gateway sent, whatever it sent it as.
#[must_use]
pub fn text(value: &Value) -> Option<Cow<'_, str>> {
    match value {
        Value::String(text) => Some(Cow::Borrowed(text)),
        Value::Number(number) => Some(Cow::Owned(number.to_string())),
        Value::Bool(flag) => Some(Cow::Owned(flag.to_string())),
        _ => None,
    }
}

/// A field of a JSON object, by the first of these names the object has.
///
/// Names match whatever case the gateway wrote them in, as gateways are inconsistent about it.
#[must_use]
pub fn field<'a>(object: &'a Value, names: &[&str]) -> Option<&'a Value> {
    let fields = object.as_object()?;
    let found = |name: &str| {
        fields
            .get(name)
            .filter(|value| !value.is_null())
            .or_else(|| {
                fields
                    .iter()
                    .find(|(key, value)| key.eq_ignore_ascii_case(name) && !value.is_null())
                    .map(|(_, value)| value)
            })
    };

    names.iter().find_map(|name| found(name))
}

/// Text of a field of a JSON object, by the first of these names the object has.
#[must_use]
pub fn text_of<'a>(object: &'a Value, names: &[&str]) -> Option<Cow<'a, str>> {
    field(object, names).and_then(text)
}

/// Trimmed text of a field of a JSON object, when anything is left.
#[must_use]
pub fn trimmed_of(object: &Value, names: &[&str]) -> Option<String> {
    text_of(object, names).and_then(|text| trimmed(&text))
}

/// Text trimmed of surrounding whitespace, when anything is left.
#[must_use]
pub fn trimmed(text: &str) -> Option<String> {
    let text = text.trim();

    (!text.is_empty()).then(|| text.to_owned())
}

/// An integer field of a JSON object, by the first of these names the object has.
#[must_use]
pub fn integer_of(object: &Value, names: &[&str]) -> Option<i64> {
    field(object, names).and_then(integer)
}

/// A yes-or-no field of a JSON object, by the first of these names the object has.
#[must_use]
pub fn flag_of(object: &Value, names: &[&str]) -> Option<bool> {
    match field(object, names)? {
        Value::Bool(flag) => Some(*flag),
        Value::Number(number) => number.as_i64().map(|number| number == 1),
        Value::String(text) => Some(matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "1" | "true"
        )),
        _ => None,
    }
}

/// The first value an invoice carries under one of these detail names.
#[must_use]
pub fn detail<'a>(invoice: &'a Invoice, names: &[&str]) -> Option<&'a Value> {
    names.iter().find_map(|name| invoice.get_detail(name))
}

/// The buyer's mobile number, which gateways ask for in international form.
///
/// It's the invoice's `phone`, `cellphone` or `mobile` detail, a local number such as
/// `09121234567` rewritten as `+989121234567`.
#[must_use]
pub fn mobile(invoice: &Invoice) -> Option<String> {
    let number = text(detail(invoice, &["phone", "cellphone", "mobile"])?)?
        .trim()
        .to_owned();
    let digits: String = number.chars().filter(char::is_ascii_digit).collect();
    // `0098912…` and `+98912…` lose their prefix, a local `0912…` its trunk `0`, and a bare
    // `912…` is a local number without it.
    if number.starts_with('+') && !number.starts_with("+98") {
        return Some(number);
    }
    let rest = digits
        .strip_prefix("0098")
        .or_else(|| {
            digits
                .strip_prefix("98")
                .filter(|_| number.starts_with('+'))
        })
        .map(String::from)
        .or_else(|| digits.strip_prefix('0').map(String::from))
        .or_else(|| (!digits.starts_with('0') && digits.len() == 10).then(|| digits.clone()));

    rest.map(|rest| format!("+98{rest}"))
}

/// The address the gateway returns the buyer to: the invoice's, or the gateway's configured one.
///
/// # Errors
///
/// Returns an [`ErrorKind::Config`] error naming `variable` when
/// neither is set, or when the address isn't an absolute `http://` or `https://` one.
pub fn callback<'a>(
    invoice: &'a Invoice,
    configured: Option<&'a str>,
    gateway: &str,
    variable: &str,
) -> Result<&'a str> {
    let from_invoice = invoice
        .callback_url
        .as_deref()
        .filter(|url| !url.trim().is_empty());

    checked_address(from_invoice.or(configured), variable).map_err(|error| {
        if from_invoice.is_some() {
            Error::validation(
                Stage::Purchase,
                "the invoice's `callback_url` has to be an absolute `http://` or `https://` address",
            )
            .with_gateway(gateway)
        } else {
            error.with_gateway(gateway)
        }
    })
}

/// What the gateway says was paid, next to what the application expects.
///
/// # Errors
///
/// Returns an [`ErrorKind::AmountMismatch`](crate::ErrorKind::AmountMismatch) error when the
/// gateway says an amount and it differs from the expected one, in rials or in tomans.
pub fn paid(
    gateway: &str,
    request: &VerifyRequest,
    paid_rial: Option<i64>,
) -> Result<Option<Money>> {
    let Some(paid_rial) = paid_rial else {
        return Ok(None);
    };
    let paid = Money::from_minor(paid_rial, Currency::Irr);
    if let Some(expected) = request.expected_amount()? {
        let same = paid == expected
            || paid
                .to_minor_units(expected.currency())
                .is_ok_and(|minor| minor == expected.minor());

        if !same {
            return Err(Error::new(
                ErrorKind::AmountMismatch,
                Stage::Verify,
                format!("the gateway says {paid} was paid, and the invoice is {expected}"),
            )
            .with_gateway(gateway)
            .with_transaction_id(&request.transaction_id));
        }
    }

    Ok(Some(paid))
}

/// Send a request and refuse an answer the gateway didn't give `2xx` to.
///
/// # Errors
///
/// A lost answer leaves an [`ErrorKind::Uncertain`](crate::ErrorKind::Uncertain) error when the
/// request may have moved money and a retryable one otherwise.
pub async fn send(
    gateway: &str,
    stage: Stage,
    stakes: Stakes,
    request: client::PendingRequest,
) -> Result<client::Response> {
    request
        .send()
        .await
        .map_err(|error| {
            http::classify_transport(gateway, stakes.stage(stage), error).with_stage(stage)
        })
        .and_then(|response| checked(gateway, stage, stakes, &response, None).map(|()| response))
}

/// Refuse an answer the gateway didn't give `2xx` to.
///
/// # Errors
///
/// A server error leaves an [`ErrorKind::Uncertain`](crate::ErrorKind::Uncertain) error when the
/// request may have moved money, and a retryable one otherwise.
pub fn checked(
    gateway: &str,
    stage: Stage,
    stakes: Stakes,
    response: &client::Response,
    provider_code: Option<&str>,
) -> Result<()> {
    if response.successful() {
        return Ok(());
    }
    Err(http::classify_http_status(
        gateway,
        stakes.stage(stage),
        response.status().as_u16(),
        provider_code,
        &summarize_body(response),
    )
    .with_stage(stage))
}

/// The body of an answer, kept to one short line.
fn summarize_body(response: &client::Response) -> String {
    http::summarize(&String::from_utf8_lossy(response.bytes()))
}

/// Send a request and read its answer as JSON.
///
/// # Errors
///
/// Fails the way [`send`] fails, and with an [`ErrorKind::Uncertain`](
/// crate::ErrorKind::Uncertain) error when the answer isn't JSON and the request may have moved
/// money.
pub async fn json_request(
    gateway: &str,
    stage: Stage,
    stakes: Stakes,
    request: client::PendingRequest,
) -> Result<Value> {
    let response = send(gateway, stage, stakes, request).await?;

    json_of(gateway, stage, stakes, &response)
}

/// Read an answer that arrived as JSON.
///
/// # Errors
///
/// Fails as [`send`] does when the answer isn't a `2xx`, or when its body isn't JSON.
pub fn json_of(
    gateway: &str,
    stage: Stage,
    stakes: Stakes,
    response: &client::Response,
) -> Result<Value> {
    response
        .json()
        .map_err(|error| unreadable(gateway, stage, stakes, &error.to_string()))
}

/// Send a request and read its answer as text, for a gateway that answers in something other
/// than JSON.
pub async fn text_request(
    gateway: &str,
    stage: Stage,
    stakes: Stakes,
    request: client::PendingRequest,
) -> Result<String> {
    send(gateway, stage, stakes, request)
        .await
        .map(|response| String::from_utf8_lossy(response.bytes()).into_owned())
}

/// Send a SOAP envelope and refuse an answer the gateway didn't give `2xx` to.
///
/// # Errors
///
/// Fails the way [`send`] fails.
#[cfg(feature = "soap")]
pub async fn soap_request(
    gateway: &str,
    stage: Stage,
    stakes: Stakes,
    url: &str,
    action: &str,
    envelope: String,
    timeout: Duration,
) -> Result<String> {
    let request = http::client()
        .post(url)
        .header("Content-Type", "text/xml; charset=utf-8")
        .header("SOAPAction", action)
        .timeout(timeout)
        .body(envelope, "text/xml; charset=utf-8");

    text_request(gateway, stage, stakes, request).await
}

/// Read a SOAP answer.
///
/// # Errors
///
/// A SOAP fault is an [`ErrorKind::Refused`](crate::ErrorKind::Refused) error carrying the
/// fault's code. An answer that isn't XML leaves the outcome unknown when the request may have
/// moved money.
#[cfg(feature = "soap")]
pub fn soap_answer<'a>(
    gateway: &str,
    stage: Stage,
    stakes: Stakes,
    xml: &'a str,
) -> Result<roxmltree::Document<'a>> {
    let document = crate::soap::parse(xml)
        .map_err(|_| unreadable(gateway, stage, stakes, "the gateway's answer isn't XML"))?;
    if let Some(fault) = crate::soap::fault(&document) {
        return Err(Error::new(
            ErrorKind::Refused,
            stage,
            http::summarize(&fault.to_string()),
        )
        .with_gateway(gateway));
    }

    Ok(document)
}

/// How far from now a webhook may say it was signed, so one captured earlier can't be replayed.
#[cfg(feature = "international")]
pub const WEBHOOK_TOLERANCE: Duration = Duration::from_secs(300);

/// An amount an international gateway is asked for: in any currency but rials and tomans, which
/// need an exchange rate this crate doesn't guess.
///
/// # Errors
///
/// Returns an [`ErrorKind::Validation`](crate::ErrorKind::Validation) error for an Iranian
/// currency.
#[cfg(feature = "international")]
pub fn iso(amount: Money) -> Result<Money> {
    if amount.currency().is_iranian() {
        return Err(Error::validation(
            Stage::Purchase,
            format!(
                "{amount} is an Iranian currency, which an international gateway can't convert; \
                 the invoice names the gateway's own currency instead"
            ),
        ));
    }

    Ok(amount)
}

/// A decimal amount the gateway sent, in a currency's minor units.
///
/// The digits are read as they are: a decimal that reaches a float first arrives quoted by
/// [`exact_json`], so none ever passes through one.
#[cfg(feature = "international")]
#[must_use]
pub fn decimal(value: &Value, currency: Currency) -> Option<Money> {
    text(value).and_then(|digits| Money::parse(&digits, currency).ok())
}

/// A decimal field of a JSON object, by the first of these names the object has.
#[cfg(feature = "international")]
#[must_use]
pub fn decimal_of(object: &Value, names: &[&str], currency: Currency) -> Option<Money> {
    field(object, names).and_then(|value| decimal(value, currency))
}

/// The currency a gateway names by its code, such as `EUR`.
#[cfg(feature = "international")]
#[must_use]
pub fn currency_of(object: &Value, names: &[&str]) -> Option<Currency> {
    text_of(object, names)
        .and_then(|code| Currency::from_code(code.trim()).ok())
        .filter(|currency| !currency.is_iranian())
}

/// What a gateway says was paid, next to what the application expects, both in the gateway's
/// currency.
///
/// # Errors
///
/// Returns an [`ErrorKind::AmountMismatch`](crate::ErrorKind::AmountMismatch) error when the
/// gateway says an amount and it differs from the expected one in currency or in value.
#[cfg(feature = "international")]
pub fn paid_in(
    gateway: &str,
    request: &VerifyRequest,
    paid: Option<Money>,
) -> Result<Option<Money>> {
    let (Some(paid), Some(expected)) = (paid, request.expected_amount()?) else {
        return Ok(paid);
    };

    if paid.currency() != expected.currency() || paid.minor() != expected.minor() {
        return Err(Error::new(
            ErrorKind::AmountMismatch,
            Stage::Verify,
            format!("the gateway says {paid} was paid, and the invoice is {expected}"),
        )
        .with_gateway(gateway)
        .with_transaction_id(&request.transaction_id));
    }

    Ok(Some(paid))
}

/// Send a request and read its answer as JSON, with every decimal number left as its digits.
///
/// # Errors
///
/// Fails as [`json_request`] does.
#[cfg(feature = "international")]
pub async fn exact_request(
    gateway: &str,
    stage: Stage,
    stakes: Stakes,
    request: client::PendingRequest,
) -> Result<Value> {
    let response = send(gateway, stage, stakes, request).await?;

    exact_json(gateway, stage, stakes, &response)
}

/// Read an answer as JSON with every decimal number the gateway sent as its digits.
///
/// A JSON number with a fraction is read as a float before a driver sees it. This quotes each
/// one first, so it arrives as text such as `"12.34"`, which [`decimal`] reads exactly.
///
/// # Errors
///
/// Fails as [`json_of`] does.
#[cfg(feature = "international")]
pub fn exact_json(
    gateway: &str,
    stage: Stage,
    stakes: Stakes,
    response: &client::Response,
) -> Result<Value> {
    serde_json::from_slice(&quote_decimals(response.bytes()))
        .map_err(|error| unreadable(gateway, stage, stakes, &error.to_string()))
}

/// A JSON body with every number that has a fraction or an exponent in quotes.
#[cfg(feature = "international")]
fn quote_decimals(body: &[u8]) -> Vec<u8> {
    const NUMBER: &[u8] = b"-+.eE0123456789";

    let mut quoted = Vec::with_capacity(body.len());
    let mut index = 0;
    let mut in_text = false;

    while let Some(&byte) = body.get(index) {
        index += 1;

        if in_text {
            quoted.push(byte);
            // An escaped quote is part of the text, not its end.
            if byte == b'\\' {
                if let Some(&escaped) = body.get(index) {
                    quoted.push(escaped);
                    index += 1;
                }
            } else {
                in_text = byte != b'"';
            }
        } else if byte == b'"' {
            quoted.push(byte);
            in_text = true;
        } else if byte == b'-' || byte.is_ascii_digit() {
            let rest = body
                .get(index..)
                .unwrap_or_default()
                .iter()
                .take_while(|byte| NUMBER.contains(byte))
                .count();
            let number = &body[index - 1..index + rest];
            index += rest;

            // A whole number stays a number; only one that a float would blur is quoted.
            let decimal = number.iter().any(|byte| b".eE".contains(byte));
            if decimal {
                quoted.push(b'"');
            }
            quoted.extend_from_slice(number);
            if decimal {
                quoted.push(b'"');
            }
        } else {
            quoted.push(byte);
        }
    }

    quoted
}

/// Whether `expected` is the digest, written in hexadecimal, compared in time that doesn't
/// depend on where the two differ. A value that isn't hexadecimal fails the check.
#[cfg(feature = "international")]
#[must_use]
pub fn hex_matches(digest: &[u8], expected: &str) -> bool {
    fn nibble(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }

    let expected = expected.trim();
    let decoded = expected.as_bytes().as_chunks::<2>().0.iter().map(|pair| {
        match (nibble(pair[0]), nibble(pair[1])) {
            (Some(high), Some(low)) => Some(high << 4 | low),
            _ => None,
        }
    });

    // The length of a signature is public, so a shorter or longer one is simply wrong.
    expected.len().is_multiple_of(2)
        && expected.len() / 2 == digest.len()
        && decoded.clone().all(|byte| byte.is_some())
        && decoded.zip(digest).fold(0u8, |difference, (byte, digest)| {
            difference | (byte.unwrap_or(0) ^ digest)
        }) == 0
}

/// The values a signature header gives a key, from parts such as `t=..,v1=..` or `ts=..;h1=..`.
#[cfg(feature = "international")]
#[must_use]
pub fn signature_values<'a>(header: &'a str, key: &str) -> Vec<&'a str> {
    header
        .split([',', ';'])
        .filter_map(|part| part.trim().split_once('='))
        .filter(|(name, _)| name.trim().eq_ignore_ascii_case(key))
        .map(|(_, value)| value.trim())
        .collect()
}

/// The time a signature header says the payload was signed at, in seconds since the epoch.
#[cfg(feature = "international")]
#[must_use]
pub fn signed_at(header: &str) -> Option<i64> {
    ["t", "ts"].iter().find_map(|key| {
        signature_values(header, key)
            .into_iter()
            .next()
            .and_then(|value| value.parse().ok())
    })
}

/// Whether a webhook's time is close enough to now, in either direction.
#[cfg(feature = "international")]
#[must_use]
pub fn is_fresh(time: i64, now: std::time::SystemTime) -> bool {
    is_fresh_within(time, now, WEBHOOK_TOLERANCE)
}

/// Whether a webhook's time is within `tolerance` of now, in either direction.
#[cfg(feature = "international")]
#[must_use]
pub fn is_fresh_within(time: i64, now: std::time::SystemTime, tolerance: Duration) -> bool {
    now.duration_since(std::time::UNIX_EPOCH).is_ok_and(|now| {
        u64::try_from(time).is_ok_and(|time| now.as_secs().abs_diff(time) <= tolerance.as_secs())
    })
}

/// A webhook whose signature, time or body doesn't hold.
#[cfg(feature = "international")]
#[must_use]
pub fn webhook_invalid(gateway: &str, message: &str) -> Error {
    Error::new(ErrorKind::WebhookInvalid, Stage::Webhook, message).with_gateway(gateway)
}

/// The application's own reference for a payment: the invoice's transaction id, or a fresh uuid.
#[cfg(feature = "international")]
#[must_use]
pub fn reference(invoice: &Invoice) -> String {
    invoice
        .transaction_id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
}

/// The first text detail of an invoice under these names, trimmed and never empty.
#[cfg(feature = "international")]
#[must_use]
pub fn detail_text(invoice: &Invoice, names: &[&str]) -> Option<String> {
    detail(invoice, names)
        .and_then(text)
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// A payment page the browser opens, which has to be an `http://` or `https://` address.
///
/// # Errors
///
/// Returns an [`ErrorKind::Validation`](crate::ErrorKind::Validation) error when the address
/// isn't one a browser can be sent to.
#[cfg(feature = "international")]
pub fn page(gateway: &str, address: &str) -> Result<String> {
    let page = address.trim();
    let open = url::Url::parse(page).is_ok_and(|url| matches!(url.scheme(), "http" | "https"));

    open.then(|| page.to_owned()).ok_or_else(|| {
        Error::validation(
            Stage::Purchase,
            "the gateway's checkout isn't an `http://` or `https://` address",
        )
        .with_gateway(gateway)
    })
}

/// An exact decimal amount as a JSON number, never through a float.
#[cfg(feature = "international")]
#[must_use]
pub fn json_number(amount: Money) -> Value {
    serde_json::from_str(&amount.to_decimal_string()).unwrap_or(Value::Null)
}

/// The seconds since the epoch a gateway's timestamp names.
///
/// Reads an integer of seconds or milliseconds, an ISO-8601 time with or without an offset, and a
/// bare `YYYY-MM-DD HH:MM:SS` as UTC. Anything else is `None`.
#[cfg(feature = "international")]
#[must_use]
pub fn timestamp_seconds(value: &str) -> Option<i64> {
    let text = value.trim();
    if let Ok(number) = text.parse::<i64>() {
        return Some(if number.abs() >= 1_000_000_000_000 {
            number / 1_000
        } else {
            number
        });
    }
    let bytes = text.as_bytes();
    if bytes.len() < 19
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year: i64 = text.get(0..4)?.parse().ok()?;
    let month: i64 = text.get(5..7)?.parse().ok()?;
    let day: i64 = text.get(8..10)?.parse().ok()?;
    let hour: i64 = text.get(11..13)?.parse().ok()?;
    let minute: i64 = text.get(14..16)?.parse().ok()?;
    let second: i64 = text.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let mut epoch =
        days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second;
    let rest = text.get(19..).unwrap_or("").trim_start_matches('.');
    let rest = if rest.starts_with(|character: char| character.is_ascii_digit()) {
        &rest[rest
            .find(|character: char| !character.is_ascii_digit())
            .unwrap_or(rest.len())..]
    } else {
        rest
    };
    let zone = rest
        .strip_prefix('+')
        .map(|zone| (1, zone))
        .or_else(|| rest.strip_prefix('-').map(|zone| (-1, zone)));
    if let Some((sign, zone)) = zone {
        let (hours, minutes) = zone.split_once(':').unwrap_or((zone, "00"));
        let hours: i64 = hours.parse().ok()?;
        let minutes: i64 = minutes.parse().ok()?;
        epoch -= sign * (hours * 3_600 + minutes * 60);
    }

    Some(epoch)
}

/// Whether a timestamp a signed body carries is close enough to now, in either direction.
///
/// A value that isn't a timestamp this crate reads isn't checked, so a gateway's own format
/// never refuses its webhook.
#[cfg(feature = "international")]
#[must_use]
pub fn recent(value: &str, now: std::time::SystemTime) -> bool {
    timestamp_seconds(value).is_none_or(|time| is_fresh(time, now))
}

/// Days since the epoch for a civil date, as Howard Hinnant's algorithm counts them.
#[cfg(feature = "international")]
const fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let shifted = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * shifted + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn unreadable(gateway: &str, stage: Stage, stakes: Stakes, message: &str) -> Error {
    Error::new(stakes.unknown(stage), stage, http::summarize(message)).with_gateway(gateway)
}

/// An access token a gateway issued, kept until shortly before it runs out.
///
/// One cache belongs to one driver, so a token is fetched once while it lasts. Two requests that
/// arrive before the first token exists each fetch one.
// ponytail: no single flight; add one if a cold start under load reaches the gateway too often.
#[derive(Default)]
pub struct TokenCache(Mutex<Option<(String, Instant)>>);

impl TokenCache {
    /// A cache that holds no token.
    #[must_use]
    pub const fn new() -> Self {
        Self(Mutex::new(None))
    }

    /// The gateway's access token: the one kept, or one `fetch` asks for.
    ///
    /// `fetch` answers with the token and how long the gateway lets it live.
    ///
    /// # Errors
    ///
    /// Fails the way `fetch` fails.
    pub async fn token<F>(&self, fetch: F) -> Result<String>
    where
        F: Future<Output = Result<(String, Duration)>>,
    {
        if let Some(token) = self
            .0
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .as_ref()
            .filter(|(_, expires)| *expires > Instant::now())
            .map(|(token, _)| token.clone())
        {
            return Ok(token);
        }

        let (token, lifetime) = fetch.await?;
        let expires = Instant::now() + lifetime.saturating_sub(TOKEN_SKEW);
        *self.0.lock().unwrap_or_else(|lock| lock.into_inner()) = Some((token.clone(), expires));

        Ok(token)
    }

    /// Drop the kept token, when the gateway stopped accepting it.
    pub fn forget(&self) {
        *self.0.lock().unwrap_or_else(|lock| lock.into_inner()) = None;
    }
}

impl fmt::Debug for TokenCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            if self.0.lock().map(|token| token.is_some()).unwrap_or(false) {
                "TokenCache(set)"
            } else {
                "TokenCache(missing)"
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn empty_callback() -> crate::types::Callback {
        crate::types::Callback::new()
    }

    #[test]
    fn an_integer_is_read_from_a_number_or_digits_never_through_a_float() {
        let value =
            serde_json::json!({"Amount": 12500, "code": "101", "x": " 42 ", "f": "12.5", "g": -1});

        assert_eq!(integer_of(&value, &["amount"]), Some(12_500));
        assert_eq!(integer_of(&value, &["missing", "CODE"]), Some(101));
        assert_eq!(integer_of(&value, &["x"]), Some(42));
        assert_eq!(integer_of(&value, &["f"]), None);
        assert_eq!(integer_of(&value, &["g"]), Some(-1));
        assert_eq!(integer(&serde_json::json!(1000.0)), Some(1_000));
        assert_eq!(integer(&serde_json::json!("1e5")), None);
        assert_eq!(text_of(&value, &["code"]).as_deref(), Some("101"));
        assert_eq!(flag_of(&serde_json::json!({"ok": 1}), &["OK"]), Some(true));
        assert_eq!(
            flag_of(&serde_json::json!({"ok": "false"}), &["ok"]),
            Some(false)
        );
        assert_eq!(
            integer_of(&serde_json::json!({"a": null, "A": 5}), &["a"]),
            Some(5)
        );
    }

    #[test]
    fn a_mobile_number_becomes_international() {
        let invoice = |number: &str| Invoice::new().detail("cellphone", number);

        assert_eq!(
            mobile(&invoice("09121234567")).as_deref(),
            Some("+989121234567")
        );
        assert_eq!(
            mobile(&invoice("00989121234567")).as_deref(),
            Some("+989121234567")
        );
        assert_eq!(
            mobile(&invoice("+98 912 123-4567")).as_deref(),
            Some("+989121234567")
        );
        assert_eq!(
            mobile(&invoice("9121234567")).as_deref(),
            Some("+989121234567")
        );
        assert_eq!(
            mobile(&invoice("+447911123456")).as_deref(),
            Some("+447911123456")
        );
        assert_eq!(mobile(&Invoice::new()), None);
        assert_eq!(mobile(&invoice("abc")), None);
    }

    #[tokio::test]
    async fn a_cached_token_is_asked_for_once_until_it_nearly_expires() {
        let cache = Arc::new(TokenCache::new());
        let fetch =
            || async { Ok::<_, Error>((String::from("token"), Duration::from_secs(3_600))) };

        assert_eq!(cache.token(fetch()).await.unwrap(), "token");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let second = || async {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            fetch().await
        };
        assert_eq!(cache.token(second()).await.unwrap(), "token");
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the kept token is reused"
        );
        cache.forget();
        cache.token(second()).await.unwrap();
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a dropped token is fetched again"
        );
        assert_eq!(format!("{cache:?}"), "TokenCache(set)");
        assert!(!format!("{cache:?}").contains("token"));
    }

    #[test]
    fn the_paid_amount_is_compared_in_rials_and_in_tomans() {
        let request = |expected: Option<Money>| {
            VerifyRequest::new("A1", empty_callback())
                .expect(expected.unwrap_or_else(|| Money::zero(Currency::Irr)))
        };
        let ten = Some(Money::from_minor(10_000, Currency::Irr));
        let paid_in_tomans = VerifyRequest::new("A1", empty_callback())
            .with_invoice(Invoice::new().amount(Money::from_minor(1_000, Currency::Irt)));

        assert_eq!(paid("zarinpal", &request(ten), Some(10_000)).unwrap(), ten);
        assert!(paid("zarinpal", &paid_in_tomans, Some(10_000)).is_ok());
        assert_eq!(paid("zarinpal", &request(ten), None).unwrap(), None);
        let error = paid(
            "zarinpal",
            &request(Some(Money::from_minor(9_000, Currency::Irr))),
            Some(10_000),
        )
        .unwrap_err();

        assert_eq!(error.kind(), ErrorKind::AmountMismatch);
        assert_eq!(error.transaction_id(), Some("A1"));
    }

    #[test]
    fn a_callback_address_comes_from_the_invoice_or_the_settings() {
        let invoice = Invoice::new();
        let configured = Some("https://shop.test/callback");

        assert_eq!(
            callback(&invoice, configured, "zarinpal", "VAR").unwrap(),
            "https://shop.test/callback"
        );
        assert_eq!(
            callback(
                &invoice.clone().callback_url("https://other.test"),
                None,
                "zarinpal",
                "VAR"
            )
            .unwrap(),
            "https://other.test"
        );
        let missing =
            callback(&invoice, None, "zarinpal", "MULTIPAY_ZARINPAL_CALLBACK_URL").unwrap_err();

        assert_eq!(missing.kind(), ErrorKind::Config);
        assert!(missing.message().contains("MULTIPAY_ZARINPAL_CALLBACK_URL"));
        let wrong = callback(
            &invoice.callback_url("javascript:alert(1)"),
            configured,
            "zarinpal",
            "VAR",
        )
        .unwrap_err();

        assert_eq!(wrong.kind(), ErrorKind::Validation);
        assert_eq!(wrong.gateway(), Some("zarinpal"));
    }

    #[cfg(feature = "international")]
    #[test]
    fn an_international_amount_is_read_and_compared_in_its_own_currency() {
        let invoice = || Invoice::new().amount(Money::from_minor(1_250, Currency::Eur));
        let request = VerifyRequest::new("S1", empty_callback()).with_invoice(invoice());

        assert_eq!(
            decimal_of(
                &serde_json::json!({"amount": "12.50"}),
                &["amount"],
                Currency::Eur
            ),
            Some(Money::from_minor(1_250, Currency::Eur))
        );
        assert_eq!(
            decimal(&serde_json::json!(12), Currency::Jpy),
            Some(Money::from_minor(12, Currency::Jpy))
        );
        assert_eq!(decimal(&serde_json::json!("12.505"), Currency::Eur), None);
        assert_eq!(
            paid_in(
                "stripe",
                &request,
                Some(Money::from_minor(1_250, Currency::Eur))
            )
            .unwrap(),
            Some(Money::from_minor(1_250, Currency::Eur))
        );
        assert_eq!(paid_in("stripe", &request, None).unwrap(), None);
        for paid in [
            Money::from_minor(1_200, Currency::Eur),
            Money::from_minor(1_250, Currency::Usd),
        ] {
            let error = paid_in("stripe", &request, Some(paid)).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AmountMismatch);
            assert_eq!(error.transaction_id(), Some("S1"));
        }
        assert_eq!(
            iso(Money::from_minor(1_250, Currency::Eur))
                .unwrap()
                .minor(),
            1_250
        );
        let rials = Invoice::new().amount(Money::from_minor(1_250, Currency::Irr));
        assert_eq!(
            iso(rials.total().unwrap()).unwrap_err().kind(),
            ErrorKind::Validation
        );
        assert_eq!(
            iso(Money::from_minor(10, Currency::Irt))
                .unwrap_err()
                .kind(),
            ErrorKind::Validation
        );
        assert_eq!(
            currency_of(&serde_json::json!({"currency": "kwd"}), &["currency"]),
            Some(Currency::Kwd)
        );
        assert_eq!(
            currency_of(&serde_json::json!({"currency": "irr"}), &["currency"]),
            None
        );
    }

    #[cfg(feature = "international")]
    #[tokio::test]
    async fn decimals_in_an_answer_are_quoted_before_any_float_reads_them() {
        let body =
            br#"{"a": 12.34, "b": -1.5e-3, "c": 100, "d": "12.34 \" quote", "e": {"a": 0.10}}"#;
        let quoted: Value = serde_json::from_slice(&quote_decimals(body)).unwrap();

        assert_eq!(quoted["a"], "12.34");
        assert_eq!(quoted["b"], "-1.5e-3");
        assert_eq!(quoted["c"], 100);
        assert_eq!(quoted["d"], "12.34 \" quote");
        assert_eq!(quoted["e"]["a"], "0.10");
        crate::drivers::testing::with_env(Vec::<(String, String)>::new(), || async {
            let _http =
                client::fake().with("*", client::response().body(body.to_vec()).status(200));
            let response = client::get("https://gateway.test/answer")
                .send()
                .await
                .unwrap();
            let answer = exact_json("tap", Stage::Verify, Stakes::MovesMoney, &response).unwrap();

            assert_eq!(answer["a"], "12.34");
            assert_eq!(answer["c"], 100);
        })
        .await;
    }

    #[cfg(feature = "international")]
    #[test]
    fn signatures_are_compared_without_leaking_and_webhook_times_expire() {
        assert!(hex_matches(&[0xab, 0xcd], "abcd"));
        assert!(hex_matches(&[0xab, 0xcd], " ABCD "));
        assert!(!hex_matches(&[0xab, 0xcd], "abcf"));
        assert!(!hex_matches(&[0xab, 0xcd], "abc"));
        assert!(!hex_matches(&[0xab, 0xcd], "zzcd"));
        assert!(!hex_matches(&[], "zz"));

        let header = "t=1700000000,v1=aaa, v1=bbb";
        assert_eq!(signature_values(header, "v1"), ["aaa", "bbb"]);
        assert_eq!(signature_values("ts=1700000000;h1=aaa", "H1"), ["aaa"]);
        assert_eq!(signed_at(header), Some(1_700_000_000));
        assert_eq!(signed_at("v1=aaa"), None);

        let now = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_500);
        assert!(is_fresh(1_700_000_200, now));
        assert!(is_fresh(1_700_000_800, now));
        assert!(!is_fresh(1_700_000_199, now));
        assert!(!is_fresh(1_700_000_801, now));
        assert_eq!(
            webhook_invalid("stripe", "x").kind(),
            ErrorKind::WebhookInvalid
        );
    }

    #[cfg(feature = "soap")]
    #[test]
    fn a_soap_fault_is_a_refusal_and_a_non_xml_answer_is_unknown() {
        let fault = r#"<?xml version="1.0"?><soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
            <soap:Body><soap:Fault><faultcode>soap:Server</faultcode><faultstring>busy</faultstring></soap:Fault></soap:Body></soap:Envelope>"#;
        let error = soap_answer("parsian", Stage::Verify, Stakes::MovesMoney, fault).unwrap_err();

        assert_eq!(error.kind(), ErrorKind::Refused);
        assert_eq!(
            soap_answer("parsian", Stage::Verify, Stakes::MovesMoney, "<html>")
                .unwrap_err()
                .kind(),
            ErrorKind::Uncertain
        );
        assert_eq!(
            soap_answer("parsian", Stage::Purchase, Stakes::MovesNothing, "<html>")
                .unwrap_err()
                .kind(),
            ErrorKind::Transient
        );
    }
}
