use serde::{Deserialize, Serialize};

/// Error codes returned by the MatrixMedia API.
///
/// All errors use the envelope:
/// ```json
/// { "error": "MM_NOT_FOUND", "message": "...", "retry_after_ms": null }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub enum ErrorCode {
    #[serde(rename = "MM_NOT_FOUND")]
    NotFound,
    #[serde(rename = "MM_STREAM_ACTIVE")]
    StreamActive,
    #[serde(rename = "MM_STREAM_ENDED")]
    StreamEnded,
    #[serde(rename = "MM_ROOM_FULL")]
    RoomFull,
    #[serde(rename = "MM_RATE_LIMITED")]
    RateLimited,
    #[serde(rename = "MM_SFU_UNAVAILABLE")]
    SfuUnavailable,
    #[serde(rename = "MM_HOMESERVER_UNREACHABLE")]
    HomeserverUnreachable,
    #[serde(rename = "MM_FORBIDDEN")]
    Forbidden,
    #[serde(rename = "MM_FEATURE_DISABLED")]
    FeatureDisabled,
    #[serde(rename = "MM_INTERNAL")]
    Internal,
    #[serde(rename = "MM_MONETIZATION_DISABLED")]
    MonetizationDisabled,
    #[serde(rename = "MM_CREATOR_NOT_ONBOARDED")]
    CreatorNotOnboarded,
    #[serde(rename = "MM_INVALID_AMOUNT")]
    InvalidAmount,
    #[serde(rename = "MM_PAYMENT_FAILED")]
    PaymentFailed,
    #[serde(rename = "MM_WEBHOOK_INVALID")]
    WebhookInvalid,
    #[serde(rename = "MM_INVALID_TOKEN")]
    InvalidToken,
    #[serde(rename = "MM_INSUFFICIENT_TIER")]
    InsufficientTier,
    #[serde(rename = "MM_CONTENT_GATED")]
    ContentGated,
    /// An anonymous share-link viewer must pay the target's Lightning
    /// paywall price first (V059). Distinct from `ContentGated`, which
    /// needs a subscription an anonymous viewer cannot buy: the remedy
    /// here is the in-page paywall sheet.
    #[serde(rename = "MM_PAYMENT_REQUIRED")]
    PaymentRequired,
    /// The subscriber's tier permissions blob forbids this capability.
    #[serde(rename = "MM_PERMISSION_DENIED")]
    PermissionDenied,
    /// The subscriber's tier level is below the content's `min_tier_level`.
    #[serde(rename = "MM_TIER_TOO_LOW")]
    TierTooLow,
    #[serde(rename = "MM_SUBSCRIPTIONS_DISABLED")]
    SubscriptionsDisabled,
    #[serde(rename = "MM_TIER_LIMIT_REACHED")]
    TierLimitReached,
    /// The viewer already holds a live (`active` or `past_due`) subscription
    /// to this creator in this room scope. Manage it (cancel, resume, change
    /// tier) instead of subscribing again.
    #[serde(rename = "MM_ALREADY_SUBSCRIBED")]
    AlreadySubscribed,
    /// The broadcaster's balance does not cover this broadcast, and the demotion
    /// ladder has restricted it (design §17.4) — e.g. recording refused while the
    /// broadcast is on `reduce_quality`. Distinct from `PaymentFailed`, which means a
    /// payment was attempted and failed; here nothing was attempted, and the fix is
    /// to add funds.
    #[serde(rename = "MM_BALANCE_TOO_LOW")]
    BalanceTooLow,
    #[serde(rename = "MM_INVALID_PAYMENT_PROVIDER")]
    InvalidPaymentProvider,
    #[serde(rename = "MM_INVALID_LIGHTNING_ADDRESS")]
    InvalidLightningAddress,
    /// The dollar rate moved away from the sats a Lightning donor has seen. The answer names
    /// the rate now.
    #[serde(rename = "MM_RATE_CHANGED")]
    RateChanged,
    /// What a dollar is worth in sats is not known at the moment.
    #[serde(rename = "MM_RATE_UNAVAILABLE")]
    RateUnavailable,
    /// The `Idempotency-Key` belongs to a tip that is paid. Nobody may be asked for the money
    /// again. The answer names the tip.
    #[serde(rename = "MM_TIP_ALREADY_PAID")]
    TipAlreadyPaid,
    /// The `Idempotency-Key` belongs to a tip whose invoice has expired, or that has failed.
    /// The next one needs a new key. The answer names the tip.
    #[serde(rename = "MM_TIP_NOT_PAYABLE")]
    TipNotPayable,
    /// Nobody has approved this TV, or not any more: somebody has pressed Stop, or another TV of
    /// the same person took over. The TV closes for good.
    #[serde(rename = "MM_TV_STOPPED")]
    TvStopped,
    /// The person who approved this TV may not watch the broadcast any more. The TV closes.
    #[serde(rename = "MM_TV_NO_ACCESS")]
    TvNoAccess,
    /// The broadcast on this TV is over. The TV closes.
    #[serde(rename = "MM_TV_ENDED")]
    TvEnded,
    /// A TV cannot show this broadcast, for example one from OBS.
    #[serde(rename = "MM_TV_CANNOT_SHOW")]
    TvCannotShow,
    #[serde(rename = "MM_INVALID_REQUEST")]
    InvalidRequest,
    /// The ad creative's lifecycle forbids the request (for example, it was deleted). The
    /// same wire string the ad upload and conversion-retry routes answer with.
    #[serde(rename = "MM_AD_CONFLICT")]
    AdConflict,
    #[serde(rename = "M_HONEYPOT_FILLED")]
    HoneypotFilled,
    #[serde(rename = "M_USERNAME_RESERVED")]
    UsernameReserved,
    #[serde(rename = "M_LIMIT_EXCEEDED")]
    RateLimitedSignup,
    #[serde(rename = "M_USERNAME_INVALID")]
    UsernameInvalid,
    #[serde(rename = "M_USERNAME_TAKEN")]
    UsernameTaken,
}

/// The unified error type for MatrixMedia.
#[derive(Debug, thiserror::Error)]
pub enum MMError {
    #[error("{code:?}: {message}")]
    Api {
        code: ErrorCode,
        message: String,
        retry_after_ms: Option<u64>,
    },

    #[error("database error: {0}")]
    Database(String),

    #[error("SFU error: {0}")]
    Sfu(String),

    #[error("Matrix homeserver error: {0}")]
    Homeserver(String),

    #[error("configuration error: {0}")]
    Config(String),

    #[error("internal error: {0}")]
    Internal(String),

    #[error("Stripe error: {0}")]
    Stripe(String),

    #[error("Lightning error: {0}")]
    Lightning(String),

    #[error("Redis error: {0}")]
    Redis(String),
}

impl MMError {
    /// Create an API error with the given code and message.
    pub fn api(code: ErrorCode, message: impl Into<String>) -> Self {
        Self::Api {
            code,
            message: message.into(),
            retry_after_ms: None,
        }
    }

    /// Create a rate-limited error with a retry hint.
    pub fn rate_limited(retry_after_ms: u64) -> Self {
        Self::Api {
            code: ErrorCode::RateLimited,
            message: "Rate limit exceeded".to_string(),
            retry_after_ms: Some(retry_after_ms),
        }
    }
}

/// JSON-serializable error response envelope.
#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ErrorResponse {
    pub error: ErrorCode,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
}

impl ErrorCode {
    /// All monetization-related error codes for exhaustive testing.
    pub fn monetization_variants() -> &'static [ErrorCode] {
        &[
            ErrorCode::MonetizationDisabled,
            ErrorCode::CreatorNotOnboarded,
            ErrorCode::InvalidAmount,
            ErrorCode::PaymentFailed,
            ErrorCode::WebhookInvalid,
        ]
    }
}

impl From<&MMError> for ErrorResponse {
    fn from(err: &MMError) -> Self {
        match err {
            MMError::Api {
                code,
                message,
                retry_after_ms,
            } => ErrorResponse {
                error: *code,
                message: message.clone(),
                retry_after_ms: *retry_after_ms,
            },
            MMError::Database(msg) => {
                tracing::error!(error = %msg, "Database error (sanitized from client response)");
                ErrorResponse {
                    error: ErrorCode::Internal,
                    message: "Internal server error".to_string(),
                    retry_after_ms: None,
                }
            }
            MMError::Sfu(msg) => ErrorResponse {
                error: ErrorCode::SfuUnavailable,
                message: msg.clone(),
                retry_after_ms: None,
            },
            MMError::Homeserver(msg) => ErrorResponse {
                error: ErrorCode::HomeserverUnreachable,
                message: msg.clone(),
                retry_after_ms: None,
            },
            MMError::Config(msg) => {
                tracing::error!(error = %msg, "Config error (sanitized from client response)");
                ErrorResponse {
                    error: ErrorCode::Internal,
                    message: "Internal server error".to_string(),
                    retry_after_ms: None,
                }
            }
            MMError::Internal(msg) => {
                tracing::error!(error = %msg, "Internal error (sanitized from client response)");
                ErrorResponse {
                    error: ErrorCode::Internal,
                    message: "Internal server error".to_string(),
                    retry_after_ms: None,
                }
            }
            MMError::Stripe(msg) => {
                tracing::error!(error = %msg, "Stripe error (sanitized from client response)");
                ErrorResponse {
                    error: ErrorCode::PaymentFailed,
                    message: "Payment processing failed".to_string(),
                    retry_after_ms: None,
                }
            }
            MMError::Lightning(msg) => {
                tracing::error!(error = %msg, "Lightning error (sanitized from client response)");
                ErrorResponse {
                    error: ErrorCode::PaymentFailed,
                    message: "Lightning payment processing failed".to_string(),
                    retry_after_ms: None,
                }
            }
            MMError::Redis(msg) => {
                tracing::error!(error = %msg, "Redis error (sanitized from client response)");
                ErrorResponse {
                    error: ErrorCode::Internal,
                    message: "Internal server error".to_string(),
                    retry_after_ms: None,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_monetization_error_codes_serialize() {
        // Each monetization ErrorCode must serialize to "MM_*" string.
        let pairs = [
            (ErrorCode::MonetizationDisabled, "MM_MONETIZATION_DISABLED"),
            (ErrorCode::CreatorNotOnboarded, "MM_CREATOR_NOT_ONBOARDED"),
            (ErrorCode::InvalidAmount, "MM_INVALID_AMOUNT"),
            (ErrorCode::PaymentFailed, "MM_PAYMENT_FAILED"),
            (ErrorCode::WebhookInvalid, "MM_WEBHOOK_INVALID"),
        ];
        for (code, expected) in &pairs {
            let json = serde_json::to_string(code).unwrap();
            assert_eq!(json, format!("\"{expected}\""), "code: {code:?}");
            // Roundtrip
            let decoded: ErrorCode = serde_json::from_str(&json).unwrap();
            assert_eq!(decoded, *code);
        }
    }

    #[test]
    fn test_stripe_error_conversion() {
        let err = MMError::Stripe("card_declined".to_string());
        let resp = ErrorResponse::from(&err);
        assert_eq!(resp.error, ErrorCode::PaymentFailed);
        // H8: Stripe details must be sanitized -- never leak raw Stripe messages
        assert_eq!(resp.message, "Payment processing failed");
        assert!(resp.retry_after_ms.is_none());
    }

    #[test]
    fn test_error_response_serialization_roundtrip() {
        let resp = ErrorResponse {
            error: ErrorCode::MonetizationDisabled,
            message: "monetization is disabled".to_string(),
            retry_after_ms: None,
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains("MM_MONETIZATION_DISABLED"));
        assert!(json.contains("monetization is disabled"));
        // retry_after_ms should be absent (skip_serializing_if)
        assert!(!json.contains("retry_after_ms"));
    }
}
