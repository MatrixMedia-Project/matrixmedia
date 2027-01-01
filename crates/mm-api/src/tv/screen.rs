//! What a TV asks for. It has no sign-in, only the secret whose fingerprint a person has approved.

use std::sync::LazyLock;
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::http::header::AUTHORIZATION;
use axum::response::{IntoResponse, Response};
use mm_core::config::MediaPath;
use mm_core::error::{ErrorCode, MMError};
use mm_core::fleet::ViewerId;
use mm_core::metrics_global::TV_REFUSALS_TOTAL;
use mm_core::switch_auth::generate_switch_token;
use mm_core::switch_client::switch_source_id;
use mm_core::types::{StreamId, UserId};
use mm_db::models::Stream;
use mm_db::tvs_db::{self, NO_ACCESS, Tv};
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::way;
use super::{Tvs, hang_up, tvs};
use crate::client_ip::extract_client_ip;
use crate::error::ApiError;
use crate::rate_limit::SignupRateLimiter;
use crate::seats::take_viewer_seat;
use crate::state::SharedState;
use crate::switch_proxy::{VIEWER_TOKEN_TTL_SECS, forward_offer, place_viewer};
use crate::viewer_access::{Ask, Still, still_may_watch};

/// How long finding out may take, each time. As long as in the rounds of the cut-off: a Synapse
/// that is only slow must not keep a TV dark. A TV waits 30 seconds for the answer to an offer.
const ASK_LIMIT: Duration = Duration::from_secs(8);

const OFFERS_PER_MINUTE: u32 = 20;
static OFFERS: LazyLock<SignupRateLimiter> =
    LazyLock::new(|| SignupRateLimiter::per_minute(OFFERS_PER_MINUTE));

/// Secrets nobody has approved, from one address. Those that are approved do not count, so a
/// neighbour who guesses stops nobody.
const UNKNOWN_PER_MINUTE: u32 = 30;
static UNKNOWN: LazyLock<SignupRateLimiter> =
    LazyLock::new(|| SignupRateLimiter::per_minute(UNKNOWN_PER_MINUTE));

/// Why a TV gets nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum No {
    /// Nobody has approved this TV, or not any more.
    Stopped,
    /// Its person may not watch the broadcast any more.
    NoAccess,
    Ended,
    /// It could not be found out, or there is no way at the moment.
    AskAgain,
    /// Too often; milliseconds until the next one is allowed.
    Slowly(u64),
}

impl IntoResponse for No {
    fn into_response(self) -> Response {
        let (label, error) = match self {
            No::Stopped => ("stopped", MMError::api(ErrorCode::TvStopped, "nobody has approved this TV")),
            No::NoAccess => ("no_access", MMError::api(ErrorCode::TvNoAccess, "its person may not watch this broadcast")),
            No::Ended => ("ended", MMError::api(ErrorCode::TvEnded, "the broadcast is over")),
            No::AskAgain => ("unsure", MMError::api(ErrorCode::SfuUnavailable, "not now, ask again")),
            No::Slowly(ms) => ("rate_limited", MMError::rate_limited(ms)),
        };
        TV_REFUSALS_TOTAL.with_label_values(&[label]).inc();
        ApiError(error).into_response()
    }
}

/// No clear answer. That is never a "no".
fn unsure(error: impl std::fmt::Display) -> No {
    tracing::warn!(%error, "tv: no clear answer, it asks again");
    No::AskAgain
}

impl From<MMError> for No {
    fn from(error: MMError) -> Self {
        match error {
            MMError::Api { code: ErrorCode::StreamEnded, .. } => No::Ended,
            error => unsure(error),
        }
    }
}

impl From<ApiError> for No {
    fn from(ApiError(error): ApiError) -> Self {
        error.into()
    }
}

impl From<sqlx::Error> for No {
    fn from(error: sqlx::Error) -> Self {
        unsure(error)
    }
}

async fn in_time<T, E: Into<No>>(question: impl Future<Output = Result<T, E>>) -> Result<T, No> {
    match tokio::time::timeout(ASK_LIMIT, question).await {
        Ok(answer) => answer.map_err(Into::into),
        Err(_) => Err(unsure("no answer in time")),
    }
}

/// The fingerprint of the secret in this request: `Authorization: TV {64 hexadecimal digits}`.
fn fingerprint(headers: &HeaderMap) -> Option<[u8; 32]> {
    let secret = headers.get(AUTHORIZATION)?.to_str().ok()?.strip_prefix("TV ")?;
    let is_one = secret.len() == 64 && secret.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    is_one.then(|| Sha256::digest(secret).into())
}

/// The TV, by `look_up` with its fingerprint.
async fn tv_of(
    state: &SharedState,
    headers: &HeaderMap,
    look_up: impl AsyncFnOnce([u8; 32]) -> sqlx::Result<Option<Tv>>,
) -> Result<Tv, No> {
    match tvs(state, &state.config()) {
        Tvs::On => {}
        Tvs::Off => return Err(No::Stopped),
        Tvs::NotKnown => return Err(unsure("the stored settings do not count at the moment")),
    }
    if let Some(hash) = fingerprint(headers)
        && let Some(tv) = in_time(look_up(hash)).await?
    {
        return Ok(tv);
    }
    Err(unknown(headers))
}

/// Nobody has approved this secret.
fn unknown(headers: &HeaderMap) -> No {
    UNKNOWN.allow(&extract_client_ip(headers)).map_or_else(No::Slowly, |()| No::Stopped)
}

// ---------------------------------------------------------------------------
// How things stand
// ---------------------------------------------------------------------------

/// What the TV shows, as it says itself.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Shows {
    Connecting,
    Playing,
    Paused,
    /// This TV cannot show the broadcast.
    Cannot,
    /// It is switched off, or shows something else.
    Away,
    /// The page closes now, and nobody hears of it again.
    Closed,
}

impl Shows {
    fn word(self) -> &'static str {
        match self {
            Shows::Connecting => "connecting",
            Shows::Playing => "playing",
            Shows::Paused => "paused",
            Shows::Cannot => "cannot",
            Shows::Away => "away",
            Shows::Closed => "closed",
        }
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct NowRequest {
    shows: Shows,
    /// The broadcast it shows that of, once it knows.
    stream_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub(super) struct NowAnswer {
    /// Another one than before: the page starts over.
    stream_id: String,
    /// `live` or `paused`.
    state: &'static str,
    /// `live`, `none` (a TV cannot show it), or null: not known now, a TV that plays goes on.
    way: Option<&'static str>,
    /// There is no picture to wait for.
    sound_only: bool,
    title: Option<String>,
    host_name: String,
    ask_again_ms: u64,
}

/// Anything else is no number of ours, and not worth a question: PostgreSQL refuses some of it.
fn could_be_a_stream(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
}

/// POST /tv/now -- How things stand. It says nothing about the right to watch and asks nobody but
/// the own database: every TV asks this every ten seconds. A page asks it from the moment the
/// phone has its fingerprint, so it goes on even if the phone is gone right after approving.
pub(super) async fn now(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Json(body): Json<NowRequest>,
) -> Result<Json<NowAnswer>, No> {
    if matches!(body.shows, Shows::Closed)
        && let Some(hash) = fingerprint(&headers)
    {
        let Some(viewer) = in_time(tvs_db::closes(&state.db_pool, &hash)).await? else {
            return Err(unknown(&headers));
        };
        hang_up(state.switch_pool.as_ref(), viewer);
        return Err(No::Stopped);
    }
    let of = body.stream_id.as_deref().filter(|id| could_be_a_stream(id));
    let tv = tv_of(&state, &headers, async |hash| {
        tvs_db::asked(&state.db_pool, &hash, body.shows.word(), of).await
    })
    .await?;
    if !tv.active {
        return Err(No::Ended);
    }
    let way = way::of(state.switch_pool.as_deref(), &tv.stream_id, &tv.media_type, tv.encrypted).await;
    Ok(Json(NowAnswer {
        state: if tv.paused { "paused" } else { "live" },
        way: way.map(way::Way::word),
        sound_only: tv.media_type == "audio",
        title: tv.title,
        host_name: host_name(tv.host_name, &tv.host_user_id),
        stream_id: tv.stream_id,
        // Spread, so that TVs that were started at the same moment do not go on asking together.
        ask_again_ms: if way.is_some() { rand::rng().random_range(8_000..=12_000) } else { 3_000 },
    }))
}

/// The name from the phone, else what stands before the colon of the Matrix id.
fn host_name(from_the_phone: String, host: &str) -> String {
    if !from_the_phone.is_empty() {
        return from_the_phone;
    }
    host.trim_start_matches('@').split(':').next().unwrap_or_default().to_string()
}

// ---------------------------------------------------------------------------
// A connection
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub(super) struct OfferRequest {
    /// The TV's SDP offer, forwarded verbatim.
    offer: Value,
}

#[derive(Debug, Serialize)]
pub(super) struct OfferAnswer {
    stream_id: String,
    answer: Value,
}

/// The broadcast, if the TV's person may still watch it. A "no" is kept for `GET /tv/mine`: the
/// phone has to say why, also after the TV has closed.
async fn may_watch(state: &SharedState, tv: &Tv, ask: Ask) -> Result<Stream, No> {
    let (word, answer) = match in_time(still_may_watch(state, &tv.stream_id, &tv.user_id, ask)).await? {
        Still::May(stream) if tv.shows == NO_ACCESS => (Shows::Connecting.word(), Ok(*stream)),
        Still::May(stream) => return Ok(*stream),
        Still::MayNot(why) => {
            tracing::info!(stream_id = %tv.stream_id, why, "tv: refused");
            (NO_ACCESS, Err(No::NoAccess))
        }
        Still::Over => return Err(No::Ended),
    };
    in_time(tvs_db::says(&state.db_pool, &tv.viewer_id, word)).await?;
    answer
}

/// POST /tv/offer -- The TV connects, for the first time or again.
pub(super) async fn offer(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Json(body): Json<OfferRequest>,
) -> Result<Json<OfferAnswer>, No> {
    let by_secret = async |hash| tvs_db::of_secret(&state.db_pool, &hash).await;
    let tv = tv_of(&state, &headers, by_secret).await?;
    OFFERS.allow(&tv.user_id).map_err(No::Slowly)?;
    let stream = may_watch(&state, &tv, Ask::Everybody).await?;
    take_viewer_seat(state.db.as_ref(), &stream.id, &UserId(tv.user_id.clone())).await?;

    let cfg = state.config();
    let (Some(pool), Some(secret)) = (&state.switch_pool, cfg.advertising.switch_auth_secret_opt())
    else {
        return Err(unsure("no media server, or none that knows viewers by their id"));
    };
    let stream_id = StreamId(stream.id.clone());
    let viewer = ViewerId::new(tv.viewer_id.as_str());
    let path = MediaPath::parse(&stream.media_path).unwrap_or(MediaPath::Core);
    let relays_stopped = stream.relays_stopped_at.is_some();
    let placed = place_viewer(pool, &cfg, &stream_id, path, relays_stopped, &viewer).await;
    let token = generate_switch_token(secret, "viewer", &tv.viewer_id, VIEWER_TOKEN_TTL_SECS);
    let source = switch_source_id(&stream.id);
    let answer = forward_offer(pool, &stream_id, &viewer, placed, &token, &body.offer, &source).await;

    // Somebody may have pressed Stop meanwhile, or lost the right to watch. Not knowing is no yes
    // here: the TV does not play yet, and asks again. Synapse is not asked twice: whoever was
    // banned in these seconds is found by the next round of the cut-off.
    let still = async {
        let now = tv_of(&state, &headers, by_secret).await?;
        if now.viewer_id != tv.viewer_id {
            return Err(unsure("approved anew while it was connecting"));
        }
        may_watch(&state, &now, Ask::OnlyTheDatabase).await
    };
    if let Err(no) = still.await {
        hang_up(Some(pool), tv.viewer_id);
        return Err(no);
    }
    Ok(Json(OfferAnswer { stream_id: stream.id, answer: answer? }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(value: &str) -> HeaderMap {
        HeaderMap::from_iter([(AUTHORIZATION, value.parse().unwrap())])
    }

    /// `web/packages/mm-tv` has the same pair in `pairing.test.ts`: the page hashes the text of
    /// the secret, not its bytes.
    #[test]
    fn the_fingerprint_is_that_of_the_text() {
        let secret = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
        let hash = fingerprint(&with(&format!("TV {secret}"))).expect("a fingerprint");
        assert_eq!(hex::encode(hash), hex::encode(Sha256::digest(secret.as_bytes())));
    }

    #[test]
    fn only_a_whole_secret_is_looked_up() {
        let secret = "0f".repeat(32);
        for bad in [
            format!("Bearer {secret}"),
            secret.clone(),
            format!("TV {}", &secret[1..]),
            format!("TV {secret}0"),
            format!("TV {}", secret.to_uppercase()),
            format!("TV  {secret}"),
        ] {
            assert!(fingerprint(&with(&bad)).is_none(), "{bad}");
        }
        assert!(fingerprint(&HeaderMap::new()).is_none());
    }

    #[test]
    fn only_what_could_be_a_stream_is_looked_up() {
        assert!(could_be_a_stream("e60fadcb-c151-444b-8315-16f8c5f83936"));
        for bad in ["", "a\u{0}b", "a b", "a'b", "é", &"a".repeat(65)] {
            assert!(!could_be_a_stream(bad), "{bad:?}");
        }
    }

    #[test]
    fn the_host_has_a_name_in_any_case() {
        assert_eq!(host_name("Nova".into(), "@nova:example.org"), "Nova");
        assert_eq!(host_name(String::new(), "@nova:example.org"), "nova");
    }
}
