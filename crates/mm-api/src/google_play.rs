//! Nothing is sold to people whose app was installed from Google Play, unless the operator
//! allows it (`monetization.google_play_payments`, off at first).
//!
//! Google wants a share of what is sold in apps from its store. Whether to sell there all the
//! same, and to answer for it, is a decision of the operator, so a server does not do it by
//! itself. This file is the whole block: how such an app is recognised, and the checks that stand in front of every sale.
//! What is refused, what goes on and what switching it on means: `docs/google-play-payments.md`.

use std::convert::Infallible;

use axum::extract::FromRequestParts;
use axum::http::request::Parts;

use mm_core::config::Config;
use mm_core::error::{ErrorCode, MMError};

use crate::guards::{require_monetization, require_subscriptions};
use crate::middleware::X_MM_CLIENT;
use crate::state::SharedState;

/// Whether the app that sends a request says that it was installed from Google Play.
///
/// It says so in the line every app of ours sends:
/// `X-MM-Client: matrixmedia-android/0.3.0 (android; build 18; source google-play)`.
/// Without that note, as in every version from before it, nothing changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FromGooglePlay(bool);

impl<S: Send + Sync> FromRequestParts<S> for FromGooglePlay {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Infallible> {
        let mut lines = parts.headers.get_all(&X_MM_CLIENT).iter();
        Ok(Self(lines.any(|line| line.to_str().is_ok_and(says_google_play))))
    }
}

/// `source google-play` as one of the entries between the brackets, in exactly these words. The
/// name of the app does not count: also somebody else's app can come from Google Play.
fn says_google_play(line: &str) -> bool {
    line.split_once('(')
        .and_then(|(_, rest)| rest.split_once(')'))
        .is_some_and(|(entries, _)| entries.split(';').any(|e| e.trim() == "source google-play"))
}

/// Before a subscription is offered, sold or changed.
pub(crate) fn require_subscription_sale(
    state: &SharedState,
    from: FromGooglePlay,
) -> Result<(), MMError> {
    require_subscriptions(state)?;
    if sells_to(&state.config(), from) {
        return Ok(());
    }
    // The code of a server without subscriptions: released apps know what to say then.
    Err(MMError::api(
        ErrorCode::SubscriptionsDisabled,
        "Subscriptions are not sold in the app from Google Play",
    ))
}

/// Before somebody gets an invoice for a paid share link.
pub(crate) fn require_link_sale(state: &SharedState, from: FromGooglePlay) -> Result<(), MMError> {
    require_monetization(state)?;
    if sells_to(&state.config(), from) {
        return Ok(());
    }
    Err(MMError::api(
        ErrorCode::MonetizationDisabled,
        "Paid links are not sold in the app from Google Play",
    ))
}

/// Whether this server sells to whoever asks.
pub(crate) fn sells_to(config: &Config, from: FromGooglePlay) -> bool {
    !from.0 || config.monetization.google_play_payments
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;

    #[test]
    fn only_the_exact_note_between_the_brackets_counts() {
        for line in [
            "matrixmedia-android/0.3.0 (android; build 18; source google-play)",
            "matrixmedia-android/unknown (source google-play)",
            "matrixmedia-android/0.3.0 (android;build 18;source google-play)",
            "matrixmedia-android/0.3.0 ( source google-play ; android)",
            "somebody-elses-app/1.0 (android; source google-play)",
        ] {
            assert!(says_google_play(line), "{line}");
        }
        for line in [
            "",
            "matrixmedia-android/0.2.0 (android; build 17)",
            "matrixmedia-android/0.3.0 (android; build 18; source f-droid)",
            "matrixmedia-android/0.3.0 (android; build 18; source google-play-beta)",
            "matrixmedia-android/0.3.0 (android; build 18; Source Google-Play)",
            "matrixmedia-android/0.3.0 (android; build 18; google-play)",
            "matrixmedia-android/0.3.0 (android; build 18; not source google-play)",
            "matrixmedia-android/0.3.0 (android; build 18; source google-play",
            "matrixmedia-android/0.3.0 source google-play",
            "matrixmedia-android/0.3.0 (android) (source google-play)",
        ] {
            assert!(!says_google_play(line), "{line}");
        }
    }

    async fn asked_with(lines: &[&[u8]]) -> FromGooglePlay {
        let mut request = Request::builder();
        for line in lines {
            request = request.header("X-MM-Client", *line);
        }
        let (mut parts, ()) = request.body(()).unwrap().into_parts();
        let Ok(from) = FromGooglePlay::from_request_parts(&mut parts, &()).await;
        from
    }

    #[tokio::test]
    async fn the_note_is_read_from_the_request() {
        let play: &[u8] = b"matrixmedia-android/0.3.0 (android; build 18; source google-play)";
        let other: &[u8] = b"matrixmedia-web/0.13.0";
        assert_eq!(asked_with(&[]).await, FromGooglePlay(false));
        assert_eq!(asked_with(&[other]).await, FromGooglePlay(false));
        assert_eq!(asked_with(&[play]).await, FromGooglePlay(true));
        assert_eq!(asked_with(&[other, play]).await, FromGooglePlay(true), "a second line");
        assert_eq!(asked_with(&[b"app/1 (\xff; source google-play)"]).await, FromGooglePlay(false));
    }

    #[test]
    fn only_the_switch_opens_the_sale_to_them() {
        let mut config = Config::default();
        assert!(!config.monetization.google_play_payments, "off at first");
        assert!(sells_to(&config, FromGooglePlay(false)));
        assert!(!sells_to(&config, FromGooglePlay(true)));
        config.monetization.google_play_payments = true;
        assert!(sells_to(&config, FromGooglePlay(true)));
    }
}
