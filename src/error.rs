//! What can go wrong, at which step, and whether asking again can help.

use std::error::Error as StdError;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::gateway::Capability;

/// The result of every payment operation.
pub type Result<T> = std::result::Result<T, Error>;

/// The step of a payment an error belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Stage {
    /// The settings can't be used.
    Config,
    /// The input is wrong before anything reaches a gateway.
    Validation,
    /// Starting a payment.
    Purchase,
    /// Reading the gateway's answer.
    Callback,
    /// Confirming that the buyer paid.
    Verify,
    /// Moving a verified payment into the account.
    Settle,
    /// Giving a payment back.
    Refund,
    /// Undoing a payment that hasn't settled.
    Reverse,
    /// Cancelling a payment.
    Cancel,
    /// Reading a payment's state.
    Status,
    /// Asking whether a gateway accepts a payment first.
    Eligible,
    /// Changing a payment before the buyer pays.
    Update,
    /// Reporting a delivery to a buy-now-pay-later gateway.
    Deliver,
    /// Reading the account's balance.
    Balance,
    /// Reading a webhook.
    Webhook,
}

impl Stage {
    /// The step's name, as [`ErrorReport`] writes it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::Validation => "validation",
            Self::Purchase => "purchase",
            Self::Callback => "callback",
            Self::Verify => "verify",
            Self::Settle => "settle",
            Self::Refund => "refund",
            Self::Reverse => "reverse",
            Self::Cancel => "cancel",
            Self::Status => "status",
            Self::Eligible => "eligible",
            Self::Update => "update",
            Self::Deliver => "deliver",
            Self::Balance => "balance",
            Self::Webhook => "webhook",
        }
    }

    /// Whether an error at this step leaves the payment's outcome unknown.
    pub(crate) const fn moves_money(self) -> bool {
        matches!(
            self,
            Self::Verify | Self::Settle | Self::Refund | Self::Reverse
        )
    }
}

impl fmt::Display for Stage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a payment operation failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ErrorKind {
    /// The settings can't be used as they stand.
    Config,
    /// The input can't be paid, verified or read.
    Validation,
    /// The gateway doesn't offer this operation.
    Unsupported,
    /// The buyer left the gateway without paying.
    UserCancelled,
    /// The gateway said no.
    Refused,
    /// The payment was verified before.
    AlreadyVerified,
    /// The paid amount differs from the invoiced amount.
    AmountMismatch,
    /// The gateway may have completed the operation, so its outcome is unknown.
    Uncertain,
    /// The gateway asked to wait before asking again.
    RateLimited,
    /// The gateway failed in a way another attempt can fix.
    Transient,
    /// The gateway didn't accept the credentials or the signature.
    AuthFailed,
    /// A webhook's signature or body doesn't hold.
    WebhookInvalid,
    /// A gateway that pays without money was asked to work in production.
    ProductionGuard,
    /// Another request for the same payment is already running.
    ConcurrentRequest,
    /// The input conflicts with a payment that was already started or verified.
    IdempotencyConflict,
    /// The webhook event was already accepted.
    DuplicateWebhook,
}

impl ErrorKind {
    /// The kind's name, as [`ErrorReport`] writes it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::Validation => "validation",
            Self::Unsupported => "unsupported",
            Self::UserCancelled => "user_cancelled",
            Self::Refused => "refused",
            Self::AlreadyVerified => "already_verified",
            Self::AmountMismatch => "amount_mismatch",
            Self::Uncertain => "uncertain",
            Self::RateLimited => "rate_limited",
            Self::Transient => "transient",
            Self::AuthFailed => "auth_failed",
            Self::WebhookInvalid => "webhook_invalid",
            Self::ProductionGuard => "production_guard",
            Self::ConcurrentRequest => "concurrent_request",
            Self::IdempotencyConflict => "idempotency_conflict",
            Self::DuplicateWebhook => "duplicate_webhook",
        }
    }
}

impl fmt::Display for ErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a payment operation failed.
///
/// An error carries the step it happened at, the gateway and transaction it belongs to, and the
/// gateway's own code, so [`report`](Error::report) can be stored or sent to an alerting service.
/// The message never holds a credential.
#[derive(Debug, thiserror::Error)]
pub struct Error {
    kind: ErrorKind,
    stage: Stage,
    message: String,
    gateway: Option<String>,
    provider_code: Option<String>,
    transaction_id: Option<String>,
    http_status: Option<u16>,
    #[source]
    source: Option<Box<dyn StdError + Send + Sync>>,
}

impl Error {
    /// An error at one step, with the message a log shows.
    #[must_use]
    pub fn new(kind: ErrorKind, stage: Stage, message: impl Into<String>) -> Self {
        Self {
            kind,
            stage,
            message: message.into(),
            gateway: None,
            provider_code: None,
            transaction_id: None,
            http_status: None,
            source: None,
        }
    }

    /// The settings can't be used.
    #[must_use]
    pub fn config(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Config, Stage::Config, message)
    }

    /// The input is wrong at this step.
    #[must_use]
    pub fn validation(stage: Stage, message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Validation, stage, message)
    }

    /// The gateway doesn't offer an operation.
    #[must_use]
    pub fn unsupported(gateway: &str, capability: Capability, stage: Stage) -> Self {
        Self::new(
            ErrorKind::Unsupported,
            stage,
            format!("`{gateway}` doesn't support {}", capability.as_str()),
        )
        .with_gateway(gateway)
    }

    /// Add the gateway the error came from.
    #[must_use]
    pub fn with_gateway(mut self, gateway: impl Into<String>) -> Self {
        self.gateway = Some(gateway.into());
        self
    }

    /// Add the gateway's own error code.
    #[must_use]
    pub fn with_provider_code(mut self, code: impl Into<String>) -> Self {
        self.provider_code = Some(code.into());
        self
    }

    /// Add the transaction the error belongs to.
    #[must_use]
    pub fn with_transaction_id(mut self, transaction_id: impl Into<String>) -> Self {
        self.transaction_id = Some(transaction_id.into());
        self
    }

    /// Name another step for the error, such as when a request that prepares a payment fails
    /// before the request that moves it.
    #[must_use]
    pub fn with_stage(mut self, stage: Stage) -> Self {
        self.stage = stage;
        self
    }

    /// Add the HTTP status the gateway answered with.
    #[must_use]
    pub fn with_http_status(mut self, status: u16) -> Self {
        self.http_status = Some(status);
        self
    }

    /// Add the error behind this one, such as the transport error.
    #[must_use]
    pub fn with_source(mut self, source: impl Into<Box<dyn StdError + Send + Sync>>) -> Self {
        self.source = Some(source.into());
        self
    }

    /// Why the operation failed.
    #[must_use]
    pub const fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// The step the error happened at.
    #[must_use]
    pub const fn stage(&self) -> Stage {
        self.stage
    }

    /// The gateway the error came from.
    #[must_use]
    pub fn gateway(&self) -> Option<&str> {
        self.gateway.as_deref()
    }

    /// The gateway's own error code, when it sends one.
    #[must_use]
    pub fn provider_code(&self) -> Option<&str> {
        self.provider_code.as_deref()
    }

    /// The HTTP status the gateway answered with, when it answered.
    #[must_use]
    pub const fn http_status(&self) -> Option<u16> {
        self.http_status
    }

    /// The transaction the error belongs to.
    #[must_use]
    pub fn transaction_id(&self) -> Option<&str> {
        self.transaction_id.as_deref()
    }

    /// What went wrong, with credentials and card numbers removed.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Whether asking the same gateway again can give another answer.
    ///
    /// A rate limit and a gateway that failed for a moment get better on their own. An uncertain
    /// outcome doesn't: it's settled by reading the payment's status, not by repeating the call.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        matches!(
            self.kind,
            ErrorKind::Transient | ErrorKind::RateLimited | ErrorKind::ConcurrentRequest
        )
    }

    /// Whether the same call with the same input fails the same way.
    #[must_use]
    pub fn is_permanent(&self) -> bool {
        !self.is_retryable() && !self.is_uncertain()
    }

    /// Whether the gateway may have completed the operation.
    ///
    /// A payment with an uncertain verify, settle, refund or reverse isn't failed: its state
    /// has to be read with [`status`](crate::multipay::status) or settled by hand before the
    /// order moves on.
    #[must_use]
    pub fn is_uncertain(&self) -> bool {
        self.kind == ErrorKind::Uncertain
    }

    /// Whether the buyer left the gateway without paying.
    #[must_use]
    pub fn is_user_cancelled(&self) -> bool {
        self.kind == ErrorKind::UserCancelled
    }

    /// Whether the payment was verified before.
    #[must_use]
    pub fn is_already_verified(&self) -> bool {
        self.kind == ErrorKind::AlreadyVerified
    }

    /// Whether another request for the same payment is already running.
    #[must_use]
    pub fn is_concurrent(&self) -> bool {
        self.kind == ErrorKind::ConcurrentRequest
    }

    /// Whether the input conflicts with a payment that was already started or verified.
    #[must_use]
    pub fn is_conflict(&self) -> bool {
        self.kind == ErrorKind::IdempotencyConflict
    }

    /// Whether the webhook event was already accepted.
    #[must_use]
    pub fn is_duplicate_webhook(&self) -> bool {
        self.kind == ErrorKind::DuplicateWebhook
    }

    /// The error behind this one, when there is one.
    #[must_use]
    pub fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.source
            .as_ref()
            .map(|source| source.as_ref() as &(dyn StdError + 'static))
    }

    /// A plain record of the error, for an error table or an alerting service.
    #[must_use]
    pub fn report(&self) -> ErrorReport<'_> {
        ErrorReport {
            kind: self.kind.as_str(),
            stage: self.stage.as_str(),
            message: self.message.as_str(),
            gateway: self.gateway.as_deref(),
            provider_code: self.provider_code.as_deref(),
            transaction_id: self.transaction_id.as_deref(),
            http_status: self.http_status,
            retryable: self.is_retryable(),
            uncertain: self.is_uncertain(),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} at {}", self.message, self.stage)
    }
}

/// A record of one error, with no credential in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ErrorReport<'a> {
    /// Why the operation failed, as [`ErrorKind::as_str`] names it.
    pub kind: &'a str,
    /// The step it failed at, as [`Stage::as_str`] names it.
    pub stage: &'a str,
    /// What went wrong.
    pub message: &'a str,
    /// The gateway the error came from.
    pub gateway: Option<&'a str>,
    /// The gateway's own error code.
    pub provider_code: Option<&'a str>,
    /// The transaction the error belongs to.
    pub transaction_id: Option<&'a str>,
    /// The HTTP status the gateway answered with.
    pub http_status: Option<u16>,
    /// Whether asking again can give another answer.
    pub retryable: bool,
    /// Whether the gateway may have completed the operation.
    pub uncertain: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_outage_is_retryable_and_only_an_unknown_outcome_is_uncertain() {
        let limited = Error::new(ErrorKind::RateLimited, Stage::Purchase, "wait");
        let refused = Error::new(ErrorKind::Refused, Stage::Verify, "no");
        let uncertain = Error::new(ErrorKind::Uncertain, Stage::Settle, "no answer");

        assert!(limited.is_retryable() && !limited.is_permanent() && !limited.is_uncertain());
        assert!(refused.is_permanent() && !refused.is_retryable());
        assert!(!uncertain.is_permanent() && !uncertain.is_retryable());
        assert!(uncertain.is_uncertain());
    }

    #[test]
    fn a_report_names_everything_but_a_credential() {
        let error = Error::new(
            ErrorKind::AmountMismatch,
            Stage::Verify,
            "paid 100, invoiced 90",
        )
        .with_gateway("local")
        .with_provider_code("-1")
        .with_transaction_id("1234567")
        .with_http_status(400);

        assert_eq!(
            serde_json::to_value(error.report()).unwrap(),
            serde_json::json!({
                "kind": "amount_mismatch",
                "stage": "verify",
                "message": "paid 100, invoiced 90",
                "gateway": "local",
                "provider_code": "-1",
                "transaction_id": "1234567",
                "http_status": 400,
                "retryable": false,
                "uncertain": false,
            })
        );
        assert_eq!(error.gateway(), Some("local"));
        assert_eq!(error.provider_code(), Some("-1"));
        assert_eq!(error.http_status(), Some(400));
        assert_eq!(error.transaction_id(), Some("1234567"));
    }

    #[test]
    fn the_outcomes_a_caller_branches_on_are_named() {
        let cancelled = Error::new(ErrorKind::UserCancelled, Stage::Verify, "left");
        let verified = Error::new(ErrorKind::AlreadyVerified, Stage::Verify, "twice");
        let concurrent = Error::new(ErrorKind::ConcurrentRequest, Stage::Verify, "busy");
        let conflict = Error::new(ErrorKind::IdempotencyConflict, Stage::Verify, "another");
        let duplicate = Error::new(ErrorKind::DuplicateWebhook, Stage::Webhook, "seen");

        assert!(cancelled.is_user_cancelled());
        assert!(verified.is_already_verified());
        assert!(concurrent.is_concurrent() && concurrent.is_retryable());
        assert!(!concurrent.is_permanent() && !concurrent.is_uncertain());
        assert!(conflict.is_conflict() && conflict.is_permanent());
        assert!(!conflict.is_retryable() && !conflict.is_uncertain());
        assert!(duplicate.is_duplicate_webhook() && duplicate.is_permanent());
        assert!(Error::unsupported("local", Capability::Refund, Stage::Refund).is_permanent());
    }

    #[test]
    fn an_error_keeps_the_error_behind_it() {
        let error = Error::new(ErrorKind::Transient, Stage::Purchase, "down")
            .with_source(std::io::Error::other("connection reset"));

        assert_eq!(error.source().unwrap().to_string(), "connection reset");
    }
}
