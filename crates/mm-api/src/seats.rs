//! Viewers' seats: taking one, and giving back those whose viewer is gone.
//!
//! A broadcast has a fixed number of seats (`mm_rooms.max_participants`), and a join takes one.
//! A closed tab says nothing, so without this module its seat stays taken until the broadcast
//! ends, and a share link takes a new one with every reload.
//!
//! The pool sync asks every media server who is on it anyway. [`run_once`] compares that with the
//! seats: a viewer no media server lists for [`SEAT_LIMIT`] loses theirs. Absence is only what was
//! really seen:
//!
//! * While a media server that can have the viewer does not answer, their clock stands still.
//! * While the broadcast is paused there is no clock: everybody gets the full time afterwards.
//! * Somebody whose TV is there is listed too: [`crate::tv::keep`] sees to that.
//! * A seat is freed only when the main media server carries the broadcast. Viewers of one that is
//!   published another way (LiveKit) are on no list.
//!
//! The clocks are in memory: after a restart they start at zero, which only frees a seat later.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Path, State};
use chrono::{DateTime, Utc};
use mm_core::error::{ErrorCode, ErrorResponse, MMError};
use mm_core::fleet::{NodeId, ViewerId};
use mm_core::switch_client::{SwitchClient, switch_source_id, switch_viewer_id, switch_viewer_prefix};
use mm_core::types::{ParticipantId, StreamId, UserId};
use mm_db::models::Participant;
use mm_db::seats_db::{self, ViewerSeat};
use mm_db::{Database, PgDatabase, SeatAnswer};
use serde::Deserialize;
use sqlx::PgPool;

use crate::client::{OkResponse, canonical_grant_id};
use crate::error::ApiError;
use crate::rate_limit::SignupRateLimiter;
use crate::state::SharedState;
use crate::stream_lifecycle::SWITCH_LIST_TIMEOUT_SECS;
use crate::stream_pause::switch_source_states_within;
use crate::switch_pool::SwitchPool;

/// How long a viewer may be on no media server before their seat is freed.
pub const SEAT_LIMIT: Duration = Duration::from_secs(5 * 60);

/// The most absence one look adds. The pool sync looks every 10 seconds; a longer gap means that
/// nobody looked (the computer slept, the database was away), not that nobody was there.
const MAX_STEP: Duration = Duration::from_secs(30);

/// New viewers one share link lets in per minute. More than a broadcast has seats (50), so that
/// everybody can come at once when the link is posted.
pub const LINK_JOINS_PER_MINUTE: u32 = 60;

/// Time limit for telling a media server to hang up on a viewer.
const HANG_UP_TIMEOUT: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------
// Taking a seat
// ---------------------------------------------------------------------------

/// A seat somebody has just taken, or still had.
pub struct TakenSeat {
    pub participant: Participant,
    /// How long the database took.
    pub took: Duration,
}

/// Seat a viewer who may watch the stream: 409 `MM_ROOM_FULL` without a free seat, 410 when the
/// stream has ended meanwhile.
pub async fn take_viewer_seat(
    db: &dyn Database,
    stream_id: &str,
    user_id: &UserId,
) -> Result<TakenSeat, ApiError> {
    let start = Instant::now();
    match db.take_seat(&StreamId(stream_id.to_string()), user_id).await? {
        SeatAnswer::Seated(participant) => Ok(TakenSeat { participant, took: start.elapsed() }),
        SeatAnswer::Full => {
            Err(MMError::api(ErrorCode::RoomFull, "room has reached maximum capacity").into())
        }
        SeatAnswer::Ended => Err(MMError::api(ErrorCode::StreamEnded, "stream has ended").into()),
    }
}

/// One more new viewer over the share link `grant_id`: 429 past [`LINK_JOINS_PER_MINUTE`].
pub(crate) fn link_join_allowed(grant_id: &str) -> Result<(), ApiError> {
    static LIMITER: OnceLock<SignupRateLimiter> = OnceLock::new();
    LIMITER
        .get_or_init(|| SignupRateLimiter::per_minute(LINK_JOINS_PER_MINUTE))
        .allow(&canonical_grant_id(grant_id))
        .map_err(|retry_after_ms| MMError::rate_limited(retry_after_ms).into())
}

/// The guest who had a seat on the stream and lost it, by the viewer id made from their name.
pub(crate) async fn freed_guest(
    db: &PgPool,
    stream_id: &str,
    viewer_id: &str,
) -> Result<Option<UserId>, MMError> {
    let guests = seats_db::freed_guest_seats(db, stream_id)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;
    Ok(guests.into_iter().find(|g| switch_viewer_id(stream_id, g) == viewer_id).map(UserId))
}

// ---------------------------------------------------------------------------
// Giving seats back: who is gone
// ---------------------------------------------------------------------------

/// What the media servers answered in one pass of the pool sync.
#[derive(Debug, Default)]
pub struct Look {
    /// Every viewer id listed, connected or still connecting, with the relay that lists it
    /// (`None`: the main media server).
    pub listed: HashMap<String, Option<NodeId>>,
    /// The main media server answered.
    pub origin_answered: bool,
    /// Every relay that can have viewers answered.
    pub relays_answered: bool,
}

impl Look {
    fn lists(&self, seat: &ViewerSeat) -> bool {
        self.listed.contains_key(&switch_viewer_id(&seat.stream_id, &seat.user_id))
    }

    /// Was every media server asked that this viewer can be on, and did it answer?
    fn covers(&self, seat: &ViewerSeat) -> bool {
        self.origin_answered && (self.relays_answered || !seat.on_relays)
    }
}

/// A viewer nobody has seen for a while.
#[derive(Debug)]
struct Absence {
    /// The join the seat is from. Another one means that the viewer joined again.
    joined_at: DateTime<Utc>,
    /// How long looks have not found them.
    unseen: Duration,
}

/// How long each seat's viewer has been on no media server.
#[derive(Debug, Default)]
pub struct SeatWatch {
    absences: HashMap<String, Absence>,
    /// When the last look was.
    last: Option<Instant>,
    /// Guests without a seat whom the last look found watching.
    strays: HashSet<String>,
}

impl SeatWatch {
    /// Judge every live seat by one look at `now`. Returns those whose viewer has not been seen
    /// for `limit`, with how long.
    pub fn look<'a>(
        &mut self,
        seats: &'a [ViewerSeat],
        look: &Look,
        now: Instant,
        limit: Duration,
    ) -> Vec<(&'a ViewerSeat, Duration)> {
        let step = self.last.map_or(Duration::ZERO, |last| (now - last).min(MAX_STEP));
        self.last = Some(now);
        let mut before = std::mem::take(&mut self.absences);
        let mut due = Vec::new();
        for seat in seats {
            if seat.paused || look.lists(seat) {
                continue;
            }
            let known = before.remove(&seat.id).filter(|a| a.joined_at == seat.joined_at);
            let absence = match known {
                Some(a) if look.covers(seat) => Absence { unseen: a.unseen + step, ..a },
                Some(a) => a,
                None if look.covers(seat) => {
                    Absence { joined_at: seat.joined_at, unseen: Duration::ZERO }
                }
                None => continue,
            };
            if look.covers(seat) && absence.unseen >= limit {
                due.push((seat, absence.unseen));
            }
            self.absences.insert(seat.id.clone(), absence);
        }
        due
    }

    /// Forget how long the seat's viewer was away.
    pub fn start_over(&mut self, seat: &ViewerSeat) {
        self.absences.remove(&seat.id);
    }

    /// The guests of live broadcasts who are listed and hold no seat, now and at the last look:
    /// one look can be a goodbye in progress. `streams` are the live ones.
    fn strays<'a>(
        &mut self,
        streams: impl Iterator<Item = &'a str>,
        seats: &[ViewerSeat],
        look: &Look,
    ) -> Vec<(String, String)> {
        let seated: HashSet<String> =
            seats.iter().map(|s| switch_viewer_id(&s.stream_id, &s.user_id)).collect();
        let found: Vec<(String, String)> = streams
            .flat_map(|stream| {
                let guests = format!("{}guest-", switch_viewer_prefix(stream));
                look.listed
                    .keys()
                    .filter(move |v| v.starts_with(&guests))
                    .map(move |v| (stream.to_string(), v.clone()))
            })
            .filter(|(_, viewer)| !seated.contains(viewer))
            .collect();
        let before = std::mem::replace(
            &mut self.strays,
            found.iter().map(|(_, viewer)| viewer.clone()).collect(),
        );
        found.into_iter().filter(|(_, viewer)| before.contains(viewer)).collect()
    }
}

// ---------------------------------------------------------------------------
// Giving seats back: the step of the pool sync
// ---------------------------------------------------------------------------

/// One step after each census of the pool sync: free the seats of viewers who are gone, and see
/// to it that every guest who watches has one. `streams` are the live broadcasts.
pub(crate) async fn run_once<'a>(
    watch: &tokio::sync::Mutex<SeatWatch>,
    pool: &SwitchPool,
    db: &PgPool,
    look: &Look,
    streams: impl Iterator<Item = &'a str>,
    limit: Duration,
) {
    let seats = match seats_db::live_viewer_seats(db).await {
        Ok(seats) => seats,
        Err(e) => {
            tracing::warn!(error = %e, "viewer seats: reading them failed, none is freed this tick");
            return;
        }
    };
    let mut watch = watch.lock().await;
    let due = watch.look(&seats, look, Instant::now(), limit);
    if !due.is_empty() {
        free(&mut watch, pool, db, due).await;
    }
    for (stream, viewer) in watch.strays(streams, &seats, look) {
        seat_or_hang_up(pool, db, look, &stream, &viewer).await;
    }
}

/// Free the seats that are due, if the main media server carries their broadcast. This asks it
/// for its sources, once however many seats are due, and never without a seat that is.
async fn free(
    watch: &mut SeatWatch,
    pool: &SwitchPool,
    db: &PgPool,
    due: Vec<(&ViewerSeat, Duration)>,
) {
    let Some(sources) = switch_source_states_within(
        Some(pool.origin_ref().as_ref()),
        Duration::from_secs(SWITCH_LIST_TIMEOUT_SECS),
        "no viewer's seat is freed this tick",
    )
    .await
    else {
        return;
    };
    let mut by_stream: HashMap<&str, Vec<(&ViewerSeat, Duration)>> = HashMap::new();
    for (seat, unseen) in due {
        by_stream.entry(&seat.stream_id).or_default().push((seat, unseen));
    }
    for (stream, gone) in by_stream {
        let running = sources.get(&switch_source_id(stream)).is_some_and(|s| s.active && !s.paused);
        if !running {
            gone.iter().for_each(|(seat, _)| watch.start_over(seat));
            continue;
        }
        match seats_db::give_back(db, stream, &gone).await {
            Ok(freed) => tracing::info!(stream_id = %stream, freed, "viewer seats: freed, their viewers are gone"),
            Err(e) => tracing::warn!(stream_id = %stream, error = %e, "viewer seats: freeing failed, the next tick tries again"),
        }
    }
}

/// A guest who watches without a seat: they gave it back and stayed, or came back past mm-core.
/// They get one, or the media server hangs up on them: otherwise leaving would be a way around
/// the number of seats.
async fn seat_or_hang_up(pool: &SwitchPool, db: &PgPool, look: &Look, stream: &str, viewer: &str) {
    let seated = match freed_guest(db, stream, viewer).await {
        Ok(Some(guest)) => {
            match take_viewer_seat(&PgDatabase::from_pool(db.clone()), stream, &guest).await {
                Ok(_) => true,
                Err(ApiError(MMError::Api { code: ErrorCode::RoomFull, .. })) => false,
                Err(_) => return,
            }
        }
        // Nobody this server ever seated, or the database did not say: leave them alone.
        Ok(None) | Err(_) => return,
    };
    if !seated
        && let Some(node) = look.listed.get(viewer)
        && let Some(client) = pool.client_for_node(node.as_ref()).await
    {
        tracing::info!(stream_id = %stream, "viewer seats: a guest without a seat is disconnected");
        hang_up(&client, viewer).await;
    }
}

/// End the viewer's connection. `false`: the media server did not confirm it. One that has no
/// such viewer (any more) does.
pub(crate) async fn hang_up(client: &SwitchClient, viewer: &str) -> bool {
    match tokio::time::timeout(HANG_UP_TIMEOUT, client.remove_viewer(viewer)).await {
        Ok(Ok(())) => return true,
        Ok(Err(e)) => tracing::warn!(error = %e, "hanging up on a viewer failed"),
        Err(_) => tracing::warn!("hanging up on a viewer timed out"),
    }
    false
}

// ---------------------------------------------------------------------------
// A guest leaves
// ---------------------------------------------------------------------------

/// Request body for `POST /streams/{id}/public-leave`.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct PublicLeaveRequest {
    /// The `switch_viewer_token` the guest's `public-join` answered with. It may have expired:
    /// it proves whose seat this is, and a visit is longer than the token's life.
    pub viewer_token: String,
}

/// POST /streams/{id}/public-leave -- A share-link guest gives their seat back. No auth: the
/// token of their join is the credential.
///
/// The media server closes the guest's connection, if it is still open. Leaving twice, or after
/// the stream has ended, is no error.
#[utoipa::path(
    post,
    path = "/streams/{id}/public-leave",
    tag = "streams",
    params(("id" = String, Path, description = "Stream id")),
    request_body = PublicLeaveRequest,
    responses(
        (status = 200, description = "The guest holds no seat", body = OkResponse),
        (status = 401, description = "The token is not one a join of this stream answered with", body = ErrorResponse),
        (status = 501, description = "The switch auth secret is not configured, so no join answers with a token", body = ErrorResponse),
    ),
)]
pub(crate) async fn public_leave(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(body): Json<PublicLeaveRequest>,
) -> Result<Json<OkResponse>, ApiError> {
    let cfg = state.config();
    let Some(secret) = cfg.advertising.switch_auth_secret_opt() else {
        return Err(MMError::api(
            ErrorCode::FeatureDisabled,
            "leaving as a guest requires MM_SWITCH_AUTH_SECRET",
        )
        .into());
    };
    let viewer =
        mm_core::switch_auth::verify_switch_token_of_any_age(secret, &body.viewer_token, "viewer")?
            .sub;
    if !viewer.starts_with(&switch_viewer_prefix(&id)) {
        return Err(
            MMError::api(ErrorCode::InvalidToken, "viewer token is for a different stream").into()
        );
    }
    if free_guest_seat(state.db.as_ref(), &StreamId(id), &viewer).await? {
        state.metrics.participant_leaves_total.inc();
        state.metrics.participant_count.dec();
        if let Some(pool) = state.switch_pool.clone() {
            // Not waited for: the page that asks is closing.
            tokio::spawn(async move { say_goodbye(&pool, viewer).await });
        }
    }
    Ok(Json(OkResponse { ok: true }))
}

/// Free the seat of the guest with this viewer id, if they hold one on a live stream. An ended
/// stream keeps its last number of viewers.
async fn free_guest_seat(
    db: &dyn Database,
    stream_id: &StreamId,
    viewer_id: &str,
) -> Result<bool, MMError> {
    if !db.get_stream(stream_id).await?.is_some_and(|s| s.status == "active") {
        return Ok(false);
    }
    let seats = db.list_participants(stream_id).await?;
    let Some(seat) = seats.iter().find(|p| {
        p.user_id.starts_with("guest:") && switch_viewer_id(&stream_id.0, &p.user_id) == viewer_id
    }) else {
        return Ok(false);
    };
    db.remove_participant(stream_id, &ParticipantId(seat.id.clone())).await?;
    Ok(true)
}

/// Close the connection of a guest who left. Their viewer id is never used again, so this
/// cannot hit a later visit.
async fn say_goodbye(pool: &Arc<SwitchPool>, viewer: String) {
    let id = ViewerId::new(viewer.as_str());
    let client = pool.route_viewer(&id).await.client;
    pool.unbind_viewer(&id).await;
    hang_up(&client, &viewer).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};
    use mm_core::switch_client::switch_viewer_id;

    const LIMIT: Duration = Duration::from_secs(300);

    fn seat(user: &str) -> ViewerSeat {
        ViewerSeat {
            id: format!("seat-{user}"),
            stream_id: "s1".into(),
            user_id: user.into(),
            joined_at: DateTime::<Utc>::UNIX_EPOCH,
            paused: false,
            on_relays: false,
        }
    }

    /// The media servers' answers, with `users` of stream `s1` listed on the origin.
    fn listing(users: &[&str]) -> Look {
        Look {
            listed: users.iter().map(|u| (switch_viewer_id("s1", u), None)).collect(),
            origin_answered: true,
            relays_answered: true,
        }
    }

    /// The watch and a clock that moves one tick of the pool sync at a time.
    struct Run {
        watch: SeatWatch,
        now: Instant,
    }

    impl Run {
        fn new() -> Self {
            Self { watch: SeatWatch::default(), now: Instant::now() }
        }

        /// Ticks for `secs` with these seats and answers; who is due at the last tick.
        fn go(&mut self, secs: u64, seats: &[ViewerSeat], look: &Look) -> Vec<String> {
            let mut due = Vec::new();
            for _ in 0..secs / 10 {
                self.now += Duration::from_secs(10);
                due = self
                    .watch
                    .look(seats, look, self.now, LIMIT)
                    .into_iter()
                    .map(|(s, _)| s.user_id.clone())
                    .collect();
            }
            due
        }
    }

    #[test]
    fn a_closed_tab_is_due_after_five_minutes_and_a_watching_viewer_never() {
        let mut run = Run::new();
        let seats = [seat("@ann:hs"), seat("@bob:hs")];
        assert!(run.go(3600, &seats, &listing(&["@ann:hs", "@bob:hs"])).is_empty());
        let only_ann = listing(&["@ann:hs"]);
        assert!(run.go(300, &seats, &only_ann).is_empty(), "the first look starts the clock");
        assert_eq!(run.go(10, &seats, &only_ann), ["@bob:hs"]);
        assert!(run.go(3600, &seats[..1], &only_ann).is_empty());
    }

    #[test]
    fn a_viewer_who_joined_and_never_connected_is_due_too() {
        let mut run = Run::new();
        assert_eq!(run.go(310, &[seat("@ann:hs")], &listing(&[])), ["@ann:hs"]);
    }

    #[test]
    fn the_absence_says_how_long_nobody_saw_the_viewer() {
        let mut run = Run::new();
        let seats = [seat("@ann:hs")];
        run.go(300, &seats, &listing(&[]));
        run.now += Duration::from_secs(10);
        let due = run.watch.look(&seats, &listing(&[]), run.now, LIMIT);
        assert_eq!(due[0].1, Duration::from_secs(300));
    }

    #[test]
    fn a_viewer_who_comes_back_or_joins_again_starts_over() {
        let mut run = Run::new();
        let seats = [seat("@ann:hs")];
        run.go(290, &seats, &listing(&[]));
        run.go(10, &seats, &listing(&["@ann:hs"]));
        assert!(run.go(300, &seats, &listing(&[])).is_empty(), "seen once in between");

        // A reload: the same seat, joined anew, not connected yet.
        let again = [ViewerSeat { joined_at: Utc::now(), ..seat("@ann:hs") }];
        assert!(run.go(300, &again, &listing(&[])).is_empty(), "joined again");
        assert_eq!(run.go(10, &again, &listing(&[])), ["@ann:hs"]);
    }

    #[test]
    fn the_clock_stands_still_while_the_main_media_server_is_silent() {
        let mut run = Run::new();
        let seats = [seat("@ann:hs")];
        run.go(200, &seats, &listing(&[]));
        let silent = Look { origin_answered: false, ..listing(&[]) };
        assert!(run.go(600, &seats, &silent).is_empty());
        assert!(run.go(90, &seats, &listing(&[])).is_empty(), "190 s seen absent, then 90");
        assert_eq!(run.go(20, &seats, &listing(&[])), ["@ann:hs"]);
    }

    #[test]
    fn a_silent_relay_holds_the_seats_of_broadcasts_that_can_be_on_relays() {
        let mut run = Run::new();
        let seats = [
            seat("@core:hs"),
            ViewerSeat { on_relays: true, ..seat("@relay:hs") },
        ];
        let silent = Look { relays_answered: false, ..listing(&[]) };
        assert_eq!(run.go(600, &seats, &silent), ["@core:hs"]);
        assert_eq!(run.go(310, &seats[1..], &listing(&[])), ["@relay:hs"]);
    }

    #[test]
    fn a_viewer_on_a_relay_is_present() {
        let mut run = Run::new();
        let seats = [ViewerSeat { on_relays: true, ..seat("@ann:hs") }];
        let mut look = listing(&[]);
        look.listed.insert(switch_viewer_id("s1", "@ann:hs"), Some(NodeId::new("relay-1")));
        assert!(run.go(3600, &seats, &look).is_empty());
    }

    #[test]
    fn after_a_pause_everybody_gets_the_full_five_minutes() {
        let mut run = Run::new();
        let seats = [seat("@ann:hs")];
        run.go(290, &seats, &listing(&[]));
        let paused = [ViewerSeat { paused: true, ..seat("@ann:hs") }];
        assert!(run.go(600, &paused, &listing(&[])).is_empty());
        assert!(run.go(300, &seats, &listing(&[])).is_empty());
        assert_eq!(run.go(10, &seats, &listing(&[])), ["@ann:hs"]);
    }

    #[test]
    fn time_in_which_nobody_looked_is_not_absence() {
        let mut run = Run::new();
        let seats = [seat("@ann:hs")];
        run.go(10, &seats, &listing(&[]));
        // The computer slept, or the database was away: no look for an hour.
        run.now += Duration::from_secs(3600);
        assert!(run.go(200, &seats, &listing(&[])).is_empty());
        assert_eq!(run.go(100, &seats, &listing(&[])), ["@ann:hs"]);
    }

    #[test]
    fn a_seat_told_to_start_over_does() {
        let mut run = Run::new();
        let seats = [seat("@ann:hs")];
        assert_eq!(run.go(310, &seats, &listing(&[])), ["@ann:hs"]);
        run.watch.start_over(&seats[0]);
        assert!(run.go(300, &seats, &listing(&[])).is_empty());
        assert_eq!(run.go(10, &seats, &listing(&[])), ["@ann:hs"]);
    }

    #[test]
    fn one_link_takes_so_many_joins_a_minute_whatever_its_spelling() {
        let link = uuid::Uuid::new_v4().to_string();
        for n in 0..LINK_JOINS_PER_MINUTE {
            let spelled = if n % 2 == 0 { link.clone() } else { link.to_uppercase() };
            assert!(link_join_allowed(&spelled).is_ok(), "join {n}");
        }
        let Err(ApiError(MMError::Api { code, retry_after_ms, .. })) = link_join_allowed(&link)
        else {
            panic!("one more is refused")
        };
        assert_eq!(code, ErrorCode::RateLimited);
        assert!(retry_after_ms.is_some_and(|ms| ms > 0 && ms <= 60_000));
        assert!(link_join_allowed(&uuid::Uuid::new_v4().to_string()).is_ok(), "another link");
    }
}
