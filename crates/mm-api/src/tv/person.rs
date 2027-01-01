//! What a person does with their TV, signed in on any device.

use std::sync::LazyLock;

use axum::Json;
use axum::extract::State;
use mm_core::config::Config;
use mm_core::error::{ErrorCode, MMError};
use mm_core::metrics_global::TV_APPROVALS_TOTAL;
use mm_core::switch_client::tv_viewer_prefix;
use mm_core::types::UserId;
use mm_db::tvs_db::{self, Approved, NO_ACCESS, NewTv, Tv};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::way::{self, Way};
use super::{SILENT_AFTER, Tvs, hang_up, tvs};
use crate::client::{OkResponse, ViewerGate, authorize_viewer};
use crate::error::ApiError;
use crate::middleware::AuthUser;
use crate::rate_limit::SignupRateLimiter;
use crate::seats::take_viewer_seat;
use crate::state::SharedState;

/// Approvals of one person in a minute.
const APPROVALS_PER_MINUTE: u32 = 20;
static APPROVALS: LazyLock<SignupRateLimiter> =
    LazyLock::new(|| SignupRateLimiter::per_minute(APPROVALS_PER_MINUTE));

/// The longest name that is kept, as people count it.
const NAME_MAX: usize = 80;

fn db(e: sqlx::Error) -> MMError {
    MMError::Database(e.to_string())
}

/// 501 while TVs are switched off, 503 when that is not known.
fn must_be_on(state: &SharedState, cfg: &Config) -> Result<(), MMError> {
    match tvs(state, cfg) {
        Tvs::On => Ok(()),
        Tvs::Off => Err(MMError::api(
            ErrorCode::FeatureDisabled,
            "watching on a TV is switched off on this server",
        )),
        Tvs::NotKnown => Err(MMError::api(
            ErrorCode::SfuUnavailable,
            "the stored settings of this server do not count at the moment",
        )),
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct ApproveRequest {
    stream_id: String,
    /// SHA-256 of the TV's secret, 64 hexadecimal digits. Without it: the TV the person already
    /// has, which goes on to this broadcast. 403 `MM_TV_STOPPED` when there is none that can: then
    /// the phone has to open it again.
    hash: Option<String>,
    /// What the phone calls the TV.
    #[serde(default)]
    name: String,
    /// The name of the host, as the phone shows it. The TV says it too.
    #[serde(default)]
    host_name: String,
}

#[derive(Debug, Serialize)]
pub(super) struct ApproveAnswer {
    approved: bool,
}

/// A name as it is shown on one line.
fn one_line(name: &str) -> String {
    let words = name.split(|c: char| c.is_whitespace() || c.is_control()).filter(|w| !w.is_empty());
    words.collect::<Vec<_>>().join(" ").chars().take(NAME_MAX).collect()
}

fn fingerprint(hash: &str) -> Result<[u8; 32], MMError> {
    hex::decode(hash)
        .ok()
        .and_then(|hash| hash.try_into().ok())
        .ok_or_else(|| MMError::api(ErrorCode::InvalidRequest, "hash must be a SHA-256 in hexadecimal"))
}

/// POST /tv/approve -- This TV may show this broadcast. Refused like `POST /streams/{id}/join`,
/// because it hands out the broadcast too. Asking the same again changes nothing.
pub(super) async fn approve(
    auth: AuthUser,
    State(state): State<SharedState>,
    Json(body): Json<ApproveRequest>,
) -> Result<Json<ApproveAnswer>, ApiError> {
    let cfg = state.config();
    must_be_on(&state, &cfg)?;
    let person = &auth.user_id;
    APPROVALS.allow(&person.0).map_err(MMError::rate_limited)?;
    let secret_hash = body.hash.as_deref().map(fingerprint).transpose()?;

    let stream = authorize_viewer(&ViewerGate::from_state(&state, &cfg), &body.stream_id, person).await?;
    let pool = state.switch_pool.as_deref();
    if way::of(pool, &stream.id, &stream.media_type, stream.e2ee_enabled).await == Some(Way::None) {
        return Err(MMError::api(ErrorCode::TvCannotShow, "a TV cannot show this broadcast").into());
    }
    let new = NewTv {
        user_id: &person.0,
        stream_id: &stream.id,
        viewer_id: &format!("{}{}", tv_viewer_prefix(&stream.id), Uuid::new_v4().simple()),
        secret_hash: secret_hash.as_ref(),
        silent: SILENT_AFTER,
        name: &one_line(&body.name),
        host_name: &one_line(&body.host_name),
    };
    if let Some(no) = tvs_db::refused(&state.db_pool, &new).await.map_err(db)? {
        return Err(refusal(no).into());
    }
    // The TV sits on it. Taken now, so that "every seat is taken" is said on the phone.
    take_viewer_seat(state.db.as_ref(), &stream.id, person).await?;
    match tvs_db::approve(&state.db_pool, &new).await.map_err(db)? {
        Approved::Same => {}
        Approved::New { old_viewer } => {
            TV_APPROVALS_TOTAL.inc();
            if let Some(old) = old_viewer {
                hang_up(state.switch_pool.as_ref(), old);
            }
        }
        // Since the question above, which is rare.
        no @ (Approved::NoTv | Approved::NotYours) => return Err(refusal(no).into()),
    }
    Ok(Json(ApproveAnswer { approved: true }))
}

fn refusal(no: Approved) -> MMError {
    match no {
        Approved::NotYours => {
            MMError::api(ErrorCode::InvalidRequest, "somebody else has approved this TV")
        }
        _ => MMError::api(ErrorCode::TvStopped, "you have no TV that could go on to this broadcast"),
    }
}

/// POST /tv/stop -- The person's TV is out, also one that was approved on another device. Works
/// while TVs are switched off. The row goes first: an offer that is on its way looks for it after
/// the media server has answered.
pub(super) async fn stop(
    auth: AuthUser,
    State(state): State<SharedState>,
) -> Result<Json<OkResponse>, ApiError> {
    if let Some(viewer) = tvs_db::stop(&state.db_pool, &auth.user_id.0).await.map_err(db)? {
        hang_up(state.switch_pool.as_ref(), viewer);
    }
    Ok(Json(OkResponse { ok: true }))
}

#[derive(Debug, Serialize)]
pub(super) struct MineAnswer {
    /// The number of this server's TV page at Google. An app that was built with another one
    /// cannot open it.
    cast_app_id: String,
    tv: Option<MyTv>,
}

#[derive(Debug, Serialize)]
struct MyTv {
    name: String,
    stream_id: String,
    room_id: String,
    title: Option<String>,
    host_name: String,
    /// `connecting`, `playing`, `paused`, `cannot` or `away`, as the TV says itself; `no_access`
    /// when it was refused; `silent` when it says nothing any more; `over` when the broadcast is.
    state: String,
    since: String,
}

impl From<Tv> for MyTv {
    fn from(tv: Tv) -> Self {
        let state = if !tv.active {
            "over".to_string()
        } else if tv.shows != NO_ACCESS && tv.silent_secs > SILENT_AFTER.as_secs_f64() {
            "silent".to_string()
        } else {
            tv.shows
        };
        Self {
            name: tv.name,
            stream_id: tv.stream_id,
            room_id: tv.room_id,
            title: tv.title,
            host_name: tv.host_name,
            state,
            since: tv.approved_at.to_rfc3339(),
        }
    }
}

/// GET /tv/mine -- What plays where. 501 while TVs are switched off.
pub(super) async fn mine(
    auth: AuthUser,
    State(state): State<SharedState>,
) -> Result<Json<MineAnswer>, ApiError> {
    let cfg = state.config();
    must_be_on(&state, &cfg)?;
    let UserId(person) = &auth.user_id;
    let tv = tvs_db::of_person(&state.db_pool, person).await.map_err(db)?;
    Ok(Json(MineAnswer { cast_app_id: cfg.tv.cast_app_id.clone(), tv: tv.map(MyTv::from) }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_one_line_of_at_most_eighty_characters() {
        assert_eq!(one_line("  Living\n Room\u{7} "), "Living Room");
        assert_eq!(one_line("Гостиная 📺"), "Гостиная 📺");
        assert_eq!(one_line(&"📺".repeat(300)), "📺".repeat(80));
        assert_eq!(one_line("\u{0}"), "");
    }

    #[test]
    fn a_fingerprint_has_64_hexadecimal_digits() {
        assert_eq!(fingerprint(&"0f".repeat(32)).unwrap(), [15; 32]);
        for bad in [String::new(), "0f".repeat(31), "0f".repeat(33), "zz".repeat(32)] {
            assert!(fingerprint(&bad).is_err(), "{bad:?}");
        }
    }
}
