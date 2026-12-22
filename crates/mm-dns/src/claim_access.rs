//! Who may call `POST /v1/claim`, and how often: decided once at startup from the
//! configuration ([`ClaimAccess::load`]), then asked by [`ClaimAllowed`] before the handler
//! reads anything else of the request.
//!
//! | `MM_DNS_CLAIM_SECRET_FILE` | `MM_DNS_OPEN_CLAIMS` | the call |
//! |---|---|---|
//! | usable file | any | needs the `X-MM-Claim-Secret` header |
//! | set, but the file cannot be used | any | the process does not start |
//! | unset | `true` | open, for local tests |
//! | unset | anything else | closed: `403 claims_disabled` |

use std::sync::Arc;

use axum::extract::FromRequestParts;
use axum::http::request::Parts;

use crate::api::{ApiError, AppState};
use crate::config::Config;

/// The header a caller of `POST /v1/claim` presents the shared secret in.
const CLAIM_SECRET_HEADER: &str = "X-MM-Claim-Secret";
/// A shorter secret is a mistake (an empty mount, a placeholder), not a secret.
const MIN_SECRET_CHARS: usize = 32;
/// Claims per day for the whole service when a secret is used.
const DEFAULT_PER_DAY_WITH_SECRET: u32 = 50;
/// Claims per day for each address when the call is open.
const DEFAULT_PER_DAY_OPEN: u32 = 3;
/// What the claims of a service-wide limit are counted under, where the open mode has the
/// caller's address. Not a valid address, so the two can never mix.
const WHOLE_SERVICE: &str = "*";

#[derive(Debug, thiserror::Error)]
pub enum ClaimAccessError {
    #[error("MM_DNS_CLAIM_SECRET_FILE names a file that cannot be read: {0}")]
    Unreadable(#[from] std::io::Error),
    #[error(
        "the file MM_DNS_CLAIM_SECRET_FILE names must hold at least {MIN_SECRET_CHARS} characters"
    )]
    TooShort,
    #[error("MM_DNS_CLAIMS_PER_DAY must be a whole number above 0")]
    BadLimit,
}

#[derive(Clone)]
enum Mode {
    Closed,
    Open,
    Secret(Arc<str>),
}

/// The claim policy this process runs with.
#[derive(Clone)]
pub struct ClaimAccess {
    mode: Mode,
    /// Claims per day: of the whole service with a secret, of each address when open.
    pub per_day: u32,
}

/// Hand-rolled so that a stray `{:?}` can never print the secret.
impl std::fmt::Debug for ClaimAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClaimAccess")
            .field("mode", &self.mode_name())
            .field("per_day", &self.per_day)
            .finish()
    }
}

impl ClaimAccess {
    /// Reads the policy. A secret that is configured but cannot be used is an error, never a
    /// weaker mode: the caller must not start.
    pub fn load(cfg: &Config) -> Result<Self, ClaimAccessError> {
        let mode = match &cfg.claim_secret_file {
            Some(path) => {
                let raw = std::fs::read_to_string(path)?;
                let secret = raw.trim();
                if secret.chars().count() < MIN_SECRET_CHARS {
                    return Err(ClaimAccessError::TooShort);
                }
                Mode::Secret(secret.into())
            }
            None if cfg.open_claims => Mode::Open,
            None => Mode::Closed,
        };
        let per_day = match &cfg.claims_per_day {
            Some(raw) => raw
                .trim()
                .parse()
                .ok()
                .filter(|n| *n > 0)
                .ok_or(ClaimAccessError::BadLimit)?,
            None => match mode {
                Mode::Secret(_) => DEFAULT_PER_DAY_WITH_SECRET,
                Mode::Open | Mode::Closed => DEFAULT_PER_DAY_OPEN,
            },
        };
        Ok(Self { mode, per_day })
    }

    /// For the startup log.
    pub fn mode_name(&self) -> &'static str {
        match self.mode {
            Mode::Closed => "closed",
            Mode::Open => "open",
            Mode::Secret(_) => "secret",
        }
    }

    /// What a claim counts against. With a secret all claims share one budget: behind a proxy
    /// every caller has the proxy's address anyway.
    pub fn counted_under(&self, source: std::net::IpAddr) -> String {
        match self.mode {
            Mode::Secret(_) => WHOLE_SERVICE.to_string(),
            Mode::Open | Mode::Closed => source.to_string(),
        }
    }

    fn check(&self, presented: Option<&[u8]>) -> Result<(), ApiError> {
        match &self.mode {
            Mode::Open => Ok(()),
            Mode::Closed => Err(ApiError::ClaimsDisabled),
            Mode::Secret(secret) => match presented {
                Some(p) if constant_time_eq(p, secret.as_bytes()) => Ok(()),
                _ => Err(ApiError::Unauthorized),
            },
        }
    }
}

/// Compares every byte presented, whatever the first difference is, so the time taken says
/// nothing about how much of the secret was right. `secret` is never empty
/// ([`MIN_SECRET_CHARS`]).
fn constant_time_eq(presented: &[u8], secret: &[u8]) -> bool {
    let mut diff = presented.len() ^ secret.len();
    for (i, b) in presented.iter().enumerate() {
        diff |= usize::from(b ^ secret[i % secret.len()]);
    }
    std::hint::black_box(diff) == 0
}

/// Proof that the caller may claim a name. As an extractor it runs before the request body is
/// read, so a refused caller learns nothing about names or addresses.
pub struct ClaimAllowed;

impl FromRequestParts<AppState> for ClaimAllowed {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let presented = parts.headers.get(CLAIM_SECRET_HEADER);
        state.claim_access.check(presented.map(|v| v.as_bytes()))?;
        Ok(Self)
    }
}

#[cfg(test)]
impl ClaimAccess {
    /// The open mode, for tests of everything that comes after the access check.
    pub(crate) fn open_for_tests() -> Self {
        Self {
            mode: Mode::Open,
            per_day: DEFAULT_PER_DAY_OPEN,
        }
    }

    pub(crate) fn with_secret_for_tests(secret: &str, per_day: u32) -> Self {
        Self {
            mode: Mode::Secret(secret.into()),
            per_day,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_same_bytes_are_equal() {
        assert!(constant_time_eq(b"abcd", b"abcd"));
        for other in [&b""[..], b"abc", b"abce", b"xbcd", b"abcdabcd", b"abcda"] {
            assert!(!constant_time_eq(other, b"abcd"), "{other:?}");
        }
    }

    #[test]
    fn debug_never_prints_the_secret() {
        let access = ClaimAccess::with_secret_for_tests("a-secret-that-must-not-be-printed", 5);
        let text = format!("{access:?}");
        assert!(!text.contains("must-not-be-printed"), "{text}");
        assert!(text.contains("secret") && text.contains('5'), "{text}");
    }
}
