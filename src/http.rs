//! The shared HTTP client the gateway drivers use, and how its failures are classified.

use std::sync::LazyLock;
use std::time::Duration;

use laravel::http::client;
use url::Url;

use crate::error::{Error, ErrorKind, Result, Stage};

static CLIENT: LazyLock<client::Client> = LazyLock::new(|| {
    client::Client::new().configure_transport(|transport| {
        transport
            .redirect(client::reqwest::redirect::Policy::none())
            .retry(client::reqwest::retry::never())
    })
});

/// The client each driver shares: it follows no redirect, so a key reaches only the gateway,
/// and it never retries, so an operation that moves money is never sent twice by the client.
#[must_use]
pub fn client() -> &'static client::Client {
    &CLIENT
}

/// How long a request may take before the client gives up.
#[must_use]
pub const fn timeout(seconds: u64) -> Duration {
    Duration::from_secs(seconds)
}

/// Turn a request that never produced a usable answer into an error.
///
/// At verify, settle, refund and reverse the gateway may have done the work before the
/// connection dropped, so the outcome is [`ErrorKind::Uncertain`] and never a plain failure.
pub fn classify_transport(gateway: &str, stage: Stage, error: client::Error) -> Error {
    let (kind, message) = match error {
        client::Error::Invalid(_) => (
            ErrorKind::Config,
            "the request to the gateway couldn't be sent",
        ),
        client::Error::Decode(_) => (
            after_a_request(stage),
            "the gateway's answer wasn't the shape this crate reads",
        ),
        _ => (
            after_a_request(stage),
            "the request to the gateway didn't complete",
        ),
    };

    Error::new(kind, stage, message)
        .with_gateway(gateway)
        .with_source(error)
}

/// What a request without a usable answer leaves behind at this step.
fn after_a_request(stage: Stage) -> ErrorKind {
    if stage.moves_money() {
        ErrorKind::Uncertain
    } else {
        ErrorKind::Transient
    }
}

/// Turn a status the gateway refused with into an error.
///
#[must_use]
pub fn classify_http_status(
    gateway: &str,
    stage: Stage,
    status: u16,
    provider_code: Option<&str>,
    message: &str,
) -> Error {
    let kind = match status {
        401 | 403 => ErrorKind::AuthFailed,
        429 => ErrorKind::RateLimited,
        408 | 409 | 500.. => after_a_request(stage),
        _ => ErrorKind::Refused,
    };
    let failure = Error::new(kind, stage, summarize(message))
        .with_gateway(gateway)
        .with_http_status(status);

    match provider_code {
        Some(code) => failure.with_provider_code(code),
        None => failure,
    }
}

/// Keep a gateway's answer to one short line.
#[must_use]
pub fn summarize(message: &str) -> String {
    let masked = masked(message.trim());
    let mut short: String = masked.chars().take(200).collect();

    if masked.chars().count() > 200 {
        short.push('…');
    }

    short
}

/// Take card and account numbers out of a gateway's answer, which is all a log keeps.
#[must_use]
pub fn masked(text: &str) -> String {
    let mut masked = String::with_capacity(text.len());
    let mut run = String::new();

    for character in text.chars() {
        if character.is_ascii_digit() {
            run.push(character);
            continue;
        }
        mask_run(&mut masked, &run);
        run.clear();
        masked.push(character);
    }

    mask_run(&mut masked, &run);

    masked
}

fn mask_run(masked: &mut String, run: &str) {
    if (9..=19).contains(&run.len()) {
        let (head, tail) = if run.len() >= 13 { (6, 4) } else { (2, 2) };

        masked.extend(run.chars().take(head));
        masked.push('…');
        masked.extend(run.chars().skip(run.len() - tail));
    } else {
        masked.push_str(run);
    }
}

/// A gateway address with query pairs added, encoded as a URL needs.
///
/// # Errors
///
/// Fails when the address isn't an absolute `http` or `https` URL.
pub fn url_with_query(base: &str, pairs: &[(&str, &str)]) -> Result<String> {
    let mut url = Url::parse(base.trim()).map_err(|_| {
        Error::validation(
            Stage::Validation,
            format!("`{base}` isn't an address a browser can open"),
        )
    })?;

    if !matches!(url.scheme(), "http" | "https") {
        return Err(Error::validation(
            Stage::Validation,
            "a gateway address starts with `http://` or `https://`",
        ));
    }

    for (name, value) in pairs {
        url.query_pairs_mut().append_pair(name, value);
    }

    Ok(url.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_status_tells_a_refusal_from_a_limit_and_an_outage() {
        let refused =
            classify_http_status("local", Stage::Verify, 400, Some("-22"), "amount mismatch");
        let limited = classify_http_status("local", Stage::Purchase, 429, None, "slow down");
        let broken = classify_http_status("local", Stage::Refund, 503, None, "down");
        let unauthorized = classify_http_status("local", Stage::Settle, 401, None, "key");
        let broken_purchase = classify_http_status("local", Stage::Purchase, 500, None, "down");

        assert!(refused.is_permanent());
        assert_eq!(refused.provider_code(), Some("-22"));
        assert!(limited.is_retryable());
        assert!(broken.is_uncertain());
        assert_eq!(unauthorized.kind(), ErrorKind::AuthFailed);
        assert!(broken_purchase.is_retryable() && !broken_purchase.is_uncertain());
    }

    #[test]
    fn a_gateway_answer_loses_its_card_numbers_and_its_length() {
        let summary = summarize(
            "card 5022291044561569 paid 123456 rials, ref 6037997100000000123, phone 09121234567",
        );

        assert_eq!(
            summary,
            "card 502229…1569 paid 123456 rials, ref 603799…0123, phone 09…67"
        );
        assert_eq!(summarize(&"x".repeat(300)).chars().count(), 201);
    }

    #[test]
    fn an_address_gains_encoded_query_pairs() {
        let url = url_with_query(
            "https://shop.test/callback",
            &[("transactionId", "1234567"), ("cancel", "true")],
        );

        assert_eq!(
            url.unwrap(),
            "https://shop.test/callback?transactionId=1234567&cancel=true"
        );
        assert!(url_with_query("shop.test/callback", &[]).is_err());
        assert!(url_with_query("javascript:alert(1)", &[]).is_err());
    }
}
