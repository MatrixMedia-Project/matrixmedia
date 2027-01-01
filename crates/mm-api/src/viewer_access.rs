//! Whoever loses the right to watch a live broadcast stops receiving it.
//!
//! A media server checks a viewer when they connect and never again. The pool sync asks every
//! media server who is on it anyway, so each round this asks of everybody listed: may they still
//! watch? The rules are those of the gate they came in through ([`crate::client::authorize_viewer`],
//! [`crate::client::authorize_public_viewer`]), without the ones that are only for who comes in:
//! a free seat, a link's price, its time, and that it is used up.
//!
//! * **Only a clear "no" cuts somebody off.** A Synapse, database or media server that does not
//!   answer says nothing about anybody.
//! * Synapse is asked once per channel and round (and once more while a relay with viewers of the
//!   channel's broadcast is being shut down). Whoever is missing on its list is asked about
//!   the way a join asks, so this never disconnects somebody a join would let in again.
//! * A "no" from memory is not enough: before anybody goes for want of a subscription, the
//!   database is asked. A subscription that is just being renewed is not over
//!   ([`mm_payment::entitlement::renewal_on_its_way`]).
//! * The person behind a viewer id is found through the seats, given-back ones included. An id
//!   nobody ever had a seat for is left alone: whoever hands out viewer ids seats their owner.
//! * A TV ([`crate::tv`]) has an id of its own and may watch as long as its person may. One that
//!   nobody has approved (any more) is hung up on in the second round that finds it: that is also
//!   how a Stop is made good whose hang-up got lost.
//!
//! [`still_may_watch`] asks the same about one person, for a TV that connects again.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures::StreamExt;
use mm_core::error::{ErrorCode, MMError};
use mm_core::fleet::NodeId;
use mm_core::metrics_global::TV_CUTOFFS_TOTAL;
use mm_core::switch_client::{SwitchClient, switch_viewer_id, switch_viewer_prefix, tv_viewer_prefix};
use mm_core::types::StreamId;
use mm_db::models::Stream;
use mm_db::moderation_db::ShutOut;
use mm_db::{PgDatabase, seats_db, share_grants_db, tvs_db};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use uuid::Uuid;

use crate::client::{
    ViewerGate, link_opens, reject_public_stream_tier_gate, require_tier, shut_out,
    stream_content_gate,
};
use crate::error::ApiError;
use crate::membership::{synapse_joined_rooms, synapse_room_members};
use crate::middleware::tier_gate;
use crate::seats::hang_up;
use crate::state::SharedState;
use crate::switch_pool::SwitchPool;

/// A round that takes longer than this is given up, so that the next one can begin.
const ROUND_LIMIT: Duration = Duration::from_secs(120);

/// How long each question may take: one to Synapse, to a relay that is being shut down, or one
/// part of what the database (and Redis before it) knows about a broadcast.
const ANSWER_LIMIT: Duration = Duration::from_secs(8);

/// When PostgreSQL itself ends a question of this check. Before [`ANSWER_LIMIT`]: a question that
/// is only given up here goes on there, and keeps its connection.
const STATEMENT_TIMEOUT: &str = "SET statement_timeout = '7s'";

/// Connections to the database, used by nothing else: a table that is locked for long can stop
/// this check, but not take the connections of the requests.
const CONNECTIONS: u32 = 4;

/// After so many questions without an answer Synapse is left alone until the next round,
/// whichever broadcast they were about.
const SILENCES: usize = 3;

/// Broadcasts looked at, people asked about, and viewers hung up on, at the same time.
const AT_ONCE: usize = 8;

/// The check, as the pool sync holds it.
#[derive(Clone)]
pub struct ViewerAccess {
    state: SharedState,
    db: PgPool,
    /// Held by the round that is running.
    running: Arc<tokio::sync::Mutex<()>>,
    /// How many there were. Each begins with the next broadcast, so that those a round does not
    /// reach are not always the same ones.
    rounds: Arc<AtomicUsize>,
    strays: Arc<Strays>,
}

/// The ids of TVs that are on a media server without anybody having approved them: the round that
/// found each first, and the last one that did. One round is not enough to judge by, because its
/// list is older than what the database says.
#[derive(Default)]
struct Strays(Mutex<HashMap<String, (usize, usize)>>);

impl Strays {
    /// Round `n` found `viewer`. Had the round before it found it too?
    fn again(&self, viewer: &str, n: usize) -> bool {
        let mut known = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (first, last) = known.entry(viewer.to_string()).or_insert((n, n));
        if n > *last + 1 {
            *first = n;
        }
        *last = n;
        n > *first
    }

    /// Whom round `n` did not find starts over.
    fn end_of(&self, n: usize) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).retain(|_, (_, last)| *last == n);
    }
}

/// Who is watching, as one pass of the pool sync found it.
pub(crate) struct Round {
    /// The live broadcasts.
    pub live: Vec<String>,
    /// Every viewer id listed, with each relay that lists it (`None`: the main media server).
    pub listed: Vec<(String, Option<NodeId>)>,
    /// The relays that are being shut down. They are not in the pool any more, and their last
    /// viewers are on no list.
    pub leaving: Vec<Arc<SwitchClient>>,
}

impl ViewerAccess {
    pub fn new(state: SharedState) -> Self {
        let db = PgPoolOptions::new()
            .max_connections(CONNECTIONS)
            .acquire_timeout(Duration::from_secs(5))
            .idle_timeout(Duration::from_secs(60))
            .after_connect(|connection, _| {
                Box::pin(async move {
                    sqlx::query(STATEMENT_TIMEOUT).execute(connection).await.map(|_| ())
                })
            })
            .connect_lazy_with(state.db_pool.connect_options().as_ref().clone());
        Self {
            state,
            db,
            running: Arc::default(),
            rounds: Arc::default(),
            strays: Arc::default(),
        }
    }

    /// Check everybody, in a task of its own: a slow Synapse must not hold up the pool sync. Does
    /// nothing while the round before is still running.
    pub(crate) fn start(&self, pool: &Arc<SwitchPool>, mut round: Round) {
        let Ok(turn) = self.running.clone().try_lock_owned() else {
            tracing::warn!("viewer access: the last round is still running, this one is left out");
            return;
        };
        let n = self.rounds.fetch_add(1, Ordering::Relaxed);
        let first = n.checked_rem(round.live.len()).unwrap_or(0);
        round.live.sort_unstable();
        round.live.rotate_left(first);
        let (state, db, pool) = (self.state.clone(), self.db.clone(), pool.clone());
        let strays = self.strays.clone();
        tokio::spawn(async move {
            let _turn = turn;
            let run = run(&state, &db, &pool, round, (&strays, n));
            if tokio::time::timeout(ROUND_LIMIT, run).await.is_err() {
                tracing::warn!("viewer access: the round took too long and was given up");
            }
            strays.end_of(n);
        });
    }
}

type Watching = Vec<(String, Arc<SwitchClient>)>;

/// Who may not watch any more, by user id, and why, for the log.
type Refused = HashMap<String, &'static str>;

async fn run(
    state: &SharedState,
    db: &PgPool,
    pool: &SwitchPool,
    round: Round,
    strays: (&Strays, usize),
) {
    let Round { live, listed, leaving } = round;
    let cfg = state.config();
    // The gate of a join, on this check's own connections.
    let database = PgDatabase::from_pool(db.clone());
    let entitlements = state.entitlement_service.as_ref().map(|e| e.on_pool(db.clone()));
    let gate = ViewerGate {
        db: &database,
        share_pool: db,
        payments_pool: state.payments_pool().map(|_| db),
        entitlements: entitlements.as_ref(),
        ..ViewerGate::from_state(state, &cfg)
    };
    let synapse = Synapse { gate: &gate, silences: AtomicUsize::new(0) };
    let look = async |watching: Watching| {
        let (gate, synapse, watching) = (&gate, &synapse, &watching);
        futures::stream::iter(&live)
            .for_each_concurrent(AT_ONCE, |stream| check(gate, synapse, stream, watching, strays))
            .await;
    };
    let on_the_lists = async {
        let mut watching = Vec::new();
        for (viewer, node) in listed {
            if let Some(client) = pool.client_for_node(node.as_ref()).await {
                watching.push((viewer, client));
            }
        }
        look(watching).await;
    };
    // Beside the others: a relay that is being shut down often does not answer.
    let on_leaving_relays = async { look(viewers_of(&leaving).await).await };
    futures::join!(on_the_lists, on_leaving_relays);
}

async fn viewers_of(relays: &[Arc<SwitchClient>]) -> Watching {
    let lists = relays.iter().map(|client| async move {
        match tokio::time::timeout(ANSWER_LIMIT, client.list_viewers()).await {
            Ok(Ok(viewers)) => viewers.into_iter().map(|v| (v.id, client.clone())).collect(),
            _ => Vec::new(),
        }
    });
    futures::future::join_all(lists).await.concat()
}

/// Synapse, as one round asks it.
struct Synapse<'a> {
    gate: &'a ViewerGate<'a>,
    silences: AtomicUsize,
}

impl Synapse<'_> {
    /// It did not answer [`SILENCES`] questions.
    fn is_left_alone(&self) -> bool {
        self.silences.load(Ordering::Relaxed) >= SILENCES
    }

    async fn answers<T>(
        &self,
        question: impl Future<Output = Result<T, MMError>>,
    ) -> Result<T, MMError> {
        let answer = in_time(question).await;
        if answer.is_err() {
            self.silences.fetch_add(1, Ordering::Relaxed);
        }
        answer
    }
}

async fn in_time<T>(question: impl Future<Output = Result<T, MMError>>) -> Result<T, MMError> {
    tokio::time::timeout(ANSWER_LIMIT, question)
        .await
        .unwrap_or_else(|_| Err(MMError::Internal("no answer in time".to_string())))
}

/// Hang up on everybody who watches the live broadcast `stream_id` and may not any more: after
/// each question, because the next one can take long. A part that fails or takes too long keeps
/// what it has found out until then.
async fn check(
    gate: &ViewerGate<'_>,
    synapse: &Synapse<'_>,
    stream_id: &str,
    watching: &Watching,
    (strays, round): (&Strays, usize),
) {
    let prefix = switch_viewer_prefix(stream_id);
    let mut sessions: Vec<&(String, Arc<SwitchClient>)> =
        watching.iter().filter(|(viewer, _)| viewer.starts_with(&prefix)).collect();
    if sessions.is_empty() {
        return;
    }
    let audience = match in_time(Audience::of(gate, stream_id, &sessions)).await {
        Ok(Some(audience)) => audience,
        Ok(None) => return,
        Err(e) => return unanswered(stream_id, &e),
    };
    let or_go_on = |part: Result<(), MMError>| part.unwrap_or_else(|e| unanswered(stream_id, &e));
    let mut why = Refused::new();
    for tv in &audience.unknown_tvs {
        if strays.again(tv, round) {
            why.insert(tv.clone(), "a TV that nobody has approved");
        }
    }
    or_go_on(in_time(guests_out(gate, &audience, &mut why)).await);
    audience.hang_up(&mut sessions, &why).await;
    or_go_on(in_time(shut_out_members(gate, &audience, &mut why)).await);
    audience.hang_up(&mut sessions, &why).await;
    or_go_on(in_time(without_the_tier(gate, &audience, &mut why)).await);
    audience.hang_up(&mut sessions, &why).await;

    // Members who are not in the channel any more: banned, removed, or left.
    let missing = match missing_on_the_list(synapse, &audience, &why).await {
        Ok(missing) => missing,
        Err(e) => return unanswered(stream_id, &e),
    };
    for some in missing.chunks(AT_ONCE) {
        if synapse.is_left_alone() {
            return;
        }
        let asked = some.iter().map(|user| is_out(synapse, &audience, user));
        for (user, out) in some.iter().zip(futures::future::join_all(asked).await) {
            match out {
                Ok(true) => _ = why.insert(user.to_string(), "not in the channel"),
                Ok(false) => {}
                Err(e) => unanswered(stream_id, &e),
            }
        }
        audience.hang_up(&mut sessions, &why).await;
    }
}

fn unanswered(stream_id: &str, error: &MMError) {
    tracing::warn!(stream_id, %error, "viewer access: no answer, whoever it is about watches on");
}

fn database(e: sqlx::Error) -> MMError {
    MMError::Database(e.to_string())
}

/// The broadcast and its channel. `None` when it is over.
async fn live_broadcast(
    gate: &ViewerGate<'_>,
    stream_id: &str,
) -> Result<Option<(Stream, String)>, MMError> {
    let stream = gate.db.get_stream(&StreamId(stream_id.to_string())).await?;
    let Some(stream) = stream.filter(|s| s.status == "active") else {
        return Ok(None);
    };
    let room = gate.db.get_room(stream.room_id).await?;
    let matrix_room_id = room
        .map(|r| r.matrix_room_id)
        .ok_or_else(|| MMError::Internal("room not found for stream".to_string()))?;
    Ok(Some((stream, matrix_room_id)))
}

/// What [`still_may_watch`] found out.
#[derive(Debug)]
pub(crate) enum Still {
    May(Box<Stream>),
    /// And why, for the log.
    MayNot(&'static str),
    Over,
}

/// Who is asked about a person.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ask {
    /// The database and Synapse.
    Everybody,
    /// Only the database: for the second look at somebody about whom Synapse has just answered.
    OnlyTheDatabase,
}

/// May `person`, whom the gate of a join let in before, still watch? By the rules of the round,
/// and with its patience: an error is no answer, never a "no".
pub(crate) async fn still_may_watch(
    state: &SharedState,
    stream_id: &str,
    person: &str,
    ask: Ask,
) -> Result<Still, MMError> {
    let cfg = state.config();
    let gate = ViewerGate::from_state(state, &cfg);
    let Some(audience) = Audience::only(&gate, stream_id, person).await? else {
        return Ok(Still::Over);
    };
    if audience.stream.host_user_id == person {
        return Ok(Still::MayNot("the host"));
    }
    let mut why = Refused::new();
    guests_out(&gate, &audience, &mut why).await?;
    shut_out_members(&gate, &audience, &mut why).await?;
    without_the_tier(&gate, &audience, &mut why).await?;
    if ask == Ask::Everybody && !audience.members(&why).is_empty() {
        if gate.synapse_admin_token.is_empty() {
            return Err(MMError::Config("MM_SYNAPSE_ADMIN_TOKEN is not set".to_string()));
        }
        let synapse = Synapse { gate: &gate, silences: AtomicUsize::new(0) };
        if is_out(&synapse, &audience, person).await? {
            why.insert(person.to_string(), "not in the channel");
        }
    }
    Ok(match why.get(person) {
        Some(why) => Still::MayNot(why),
        None => Still::May(Box::new(audience.stream)),
    })
}

/// The people behind the viewer ids of one live broadcast.
struct Audience {
    stream: Stream,
    matrix_room_id: String,
    /// The people a viewer id can stand for. Two names can make one id, almost never.
    people: HashMap<String, Vec<String>>,
    /// The viewer ids of TVs that nobody has approved. Each stands for itself in `people`.
    unknown_tvs: Vec<String>,
}

impl Audience {
    /// `None` when the broadcast is over.
    async fn of(
        gate: &ViewerGate<'_>,
        stream_id: &str,
        sessions: &[&(String, Arc<SwitchClient>)],
    ) -> Result<Option<Self>, MMError> {
        let Some((stream, matrix_room_id)) = live_broadcast(gate, stream_id).await? else {
            return Ok(None);
        };
        let viewers: HashSet<&str> = sessions.iter().map(|(viewer, _)| viewer.as_str()).collect();
        let seated =
            seats_db::everybody_seated(gate.share_pool, stream_id).await.map_err(database)?;
        let mut people: HashMap<String, Vec<String>> = HashMap::new();
        // The host cannot watch their own broadcast, so no viewer id is theirs.
        for user in seated.into_iter().filter(|user| *user != stream.host_user_id) {
            let viewer = switch_viewer_id(stream_id, &user);
            if viewers.contains(viewer.as_str()) {
                people.entry(viewer).or_default().push(user);
            }
        }
        let ids: Vec<&str> = viewers.iter().copied().collect();
        // Without an answer about the TVs only they are left alone: everybody else is checked.
        let mut unknown_tvs = Vec::new();
        match tvs_db::among(gate.share_pool, &ids).await {
            Ok(tvs) => {
                for tv in tvs {
                    people.entry(tv.viewer_id).or_default().push(tv.user_id);
                }
                // No name makes such an id: those of Matrix begin with an @, which is a dash there.
                let of_a_tv = tv_viewer_prefix(stream_id);
                let unknown = |id: &&&str| id.starts_with(&of_a_tv) && !people.contains_key(**id);
                unknown_tvs.extend(ids.iter().filter(unknown).map(|id| id.to_string()));
                people.extend(unknown_tvs.iter().map(|tv| (tv.clone(), vec![tv.clone()])));
            }
            Err(error) => unanswered(stream_id, &database(error)),
        }
        let strangers = viewers.len() - people.len();
        if strangers > 0 {
            tracing::warn!(stream_id, strangers, "viewer access: viewers who never had a seat are not checked");
        }
        Ok(Some(Self { stream, matrix_room_id, people, unknown_tvs }))
    }

    /// Only `person`. `None` when the broadcast is over.
    async fn only(
        gate: &ViewerGate<'_>,
        stream_id: &str,
        person: &str,
    ) -> Result<Option<Self>, MMError> {
        Ok(live_broadcast(gate, stream_id).await?.map(|(stream, matrix_room_id)| {
            let people = HashMap::from([(person.to_string(), vec![person.to_string()])]);
            Self { stream, matrix_room_id, people, unknown_tvs: Vec::new() }
        }))
    }

    fn guests(&self) -> Vec<&str> {
        self.everybody().filter(|user| user.starts_with("guest:")).collect()
    }

    /// Those with a Matrix account who are not in `why` yet.
    fn members<'a>(&'a self, why: &Refused) -> Vec<&'a str> {
        self.everybody()
            .filter(|user| !user.starts_with("guest:") && !why.contains_key(*user))
            .filter(|user| !self.unknown_tvs.iter().any(|tv| tv == user))
            .collect()
    }

    fn everybody(&self) -> impl Iterator<Item = &str> {
        self.people.values().flatten().map(String::as_str)
    }

    /// End the connections of everybody in `why` and take them off `sessions`. A connection that
    /// can be one of two people's ends when neither may watch: nobody can tell whose it is.
    async fn hang_up(
        &self,
        sessions: &mut Vec<&(String, Arc<SwitchClient>)>,
        why: &Refused,
    ) {
        let reason = |viewer: &str| {
            let people = self.people.get(viewer)?;
            people.iter().all(|user| why.contains_key(user)).then(|| why[&people[0]])
        };
        let (gone, stay): (Vec<_>, Vec<_>) =
            sessions.drain(..).partition(|(viewer, _)| reason(viewer).is_some());
        *sessions = stay;
        futures::stream::iter(gone)
            .for_each_concurrent(AT_ONCE, |(viewer, client)| {
                let why = reason(viewer);
                async move {
                    if hang_up(client, viewer).await {
                        if viewer.starts_with(&tv_viewer_prefix(&self.stream.id)) {
                            TV_CUTOFFS_TOTAL.inc();
                        }
                        tracing::info!(stream_id = %self.stream.id, why, "viewer access: a viewer who may not watch any more was disconnected");
                    }
                }
            })
            .await;
    }
}

/// Members a moderator has suspended or the host has blocked.
async fn shut_out_members(
    gate: &ViewerGate<'_>,
    audience: &Audience,
    why: &mut Refused,
) -> Result<(), MMError> {
    let members = audience.members(why);
    if members.is_empty() {
        return Ok(());
    }
    for (user, reason) in shut_out(gate, &audience.stream, &members).await? {
        let reason = match reason {
            ShutOut::Suspended => "suspended",
            ShutOut::Blocked => "blocked by the host",
        };
        why.insert(user, reason);
    }
    Ok(())
}

/// The refusals of the gate and the tier. Anything else is no answer.
fn tier_is_missing(error: &MMError) -> bool {
    matches!(
        error,
        MMError::Api {
            code: ErrorCode::ContentGated
                | ErrorCode::InsufficientTier
                | ErrorCode::PermissionDenied
                | ErrorCode::TierTooLow,
            ..
        }
    )
}

/// Members who do not have (any more) what the broadcast asks for now.
async fn without_the_tier(
    gate: &ViewerGate<'_>,
    audience: &Audience,
    why: &mut Refused,
) -> Result<(), MMError> {
    let members = audience.members(why);
    if members.is_empty() {
        return Ok(());
    }
    let (stream, room) = (&audience.stream, &audience.matrix_room_id);
    let content_gate = stream_content_gate(gate, stream).await?;
    let has_it = async |user: &str| match require_tier(gate, stream, room, content_gate.as_ref(), user).await {
        Ok(()) => Ok(true),
        Err(e) if tier_is_missing(&e) => Ok(false),
        Err(e) => Err(e),
    };
    let level = content_gate.as_ref().map(|g| g.min_tier_level).max(stream.min_tier_level);
    let is_renewing = async |user: &str| match (gate.payments_pool, level) {
        (Some(db), Some(level)) => {
            mm_payment::entitlement::renewal_on_its_way(db, user, &stream.host_user_id, level)
                .await
                .map_err(database)
        }
        _ => Ok(false),
    };
    'members: for user in members {
        if has_it(user).await? {
            continue;
        }
        // That "no" can be a minute old, so the database is asked. Twice, because the renewal can
        // be stored just between its two questions.
        for _ in 0..2 {
            if let Some(entitlements) = gate.entitlements {
                entitlements.refresh(user, &stream.host_user_id).await.map_err(database)?;
                // The gate names its creator: the host, but nothing in the database says so.
                if let Some(gate) = content_gate.as_ref()
                    && gate.creator_user_id != stream.host_user_id
                {
                    entitlements.refresh(user, &gate.creator_user_id).await.map_err(database)?;
                }
            }
            tier_gate::invalidate(gate.permissions_cache, user, room).await;
            if has_it(user).await? || is_renewing(user).await? {
                continue 'members;
            }
        }
        why.insert(user.to_string(), "no subscription, or too low a tier");
    }
    Ok(())
}

/// The members whom Synapse does not list among the joined members of the channel.
async fn missing_on_the_list<'a>(
    synapse: &Synapse<'_>,
    audience: &'a Audience,
    why: &Refused,
) -> Result<Vec<&'a str>, MMError> {
    let gate = synapse.gate;
    let mut members = audience.members(why);
    // Without the token nobody can join, and nothing can be found out.
    if members.is_empty() || gate.synapse_admin_token.is_empty() || synapse.is_left_alone() {
        return Ok(Vec::new());
    }
    let listed = synapse
        .answers(synapse_room_members(
            gate.http,
            gate.homeserver_url,
            gate.synapse_admin_token,
            &audience.matrix_room_id,
        ))
        .await?;
    members.retain(|user| !listed.contains(*user));
    Ok(members)
}

/// Is `user` out of the channel, asked the way a join asks?
async fn is_out(synapse: &Synapse<'_>, audience: &Audience, user: &str) -> Result<bool, MMError> {
    let gate = synapse.gate;
    let rooms = synapse
        .answers(synapse_joined_rooms(
            gate.http,
            gate.homeserver_url,
            gate.synapse_admin_token,
            user,
        ))
        .await?;
    Ok(!rooms.contains(&audience.matrix_room_id))
}

/// Guests of share links: all of them when the broadcast is not open to links any more or asks
/// for a subscription, and those whose link the host has revoked.
async fn guests_out(
    gate: &ViewerGate<'_>,
    audience: &Audience,
    why: &mut Refused,
) -> Result<(), MMError> {
    let (stream, guests) = (&audience.stream, audience.guests());
    if guests.is_empty() {
        return Ok(());
    }
    let mut all_out = |reason| why.extend(guests.iter().map(|guest| (guest.to_string(), reason)));
    if stream.link_access != "public" {
        all_out("closed to share links");
        return Ok(());
    }
    match reject_public_stream_tier_gate(gate, stream).await {
        Ok(()) => {}
        Err(ApiError(e)) if tier_is_missing(&e) => {
            all_out("for subscribers");
            return Ok(());
        }
        Err(ApiError(e)) => return Err(e),
    }
    // `guest:{link}:{join}`, or `guest:{link}` from an older version.
    let link_of = |guest: &str| Uuid::parse_str(guest.split(':').nth(1)?).ok();
    let links: HashSet<Uuid> = guests.iter().filter_map(|guest| link_of(guest)).collect();
    let links: Vec<Uuid> = links.into_iter().collect();
    let closed: HashSet<Uuid> = share_grants_db::grants_by_ids(gate.share_pool, &links)
        .await
        .map_err(database)?
        .into_iter()
        // A link that is not there had run out and was tidied away by an older version.
        .filter(|link| !link_opens(stream, link))
        .map(|link| link.id)
        .collect();
    for guest in guests {
        if link_of(guest).is_some_and(|link| closed.contains(&link)) {
            why.insert(guest.to_string(), "share link revoked");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::Strays;

    #[test]
    fn a_stray_tv_has_to_be_found_in_two_rounds_in_a_row() {
        let strays = Strays::default();
        // Twice in one round: also on a relay that is being shut down.
        assert!(!strays.again("tv", 7));
        assert!(!strays.again("tv", 7));
        strays.end_of(7);
        assert!(strays.again("tv", 8));

        // Approved in round 9, or the database did not say: it starts over.
        strays.end_of(9);
        assert!(!strays.again("tv", 10));
        // A round that was given up before its end.
        assert!(!strays.again("tv", 12));
        assert!(strays.again("tv", 13));
    }
}
