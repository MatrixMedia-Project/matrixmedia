//! What an operator can do about a reported channel: keep MatrixMedia out of it, and close it.
//!
//! - **Blocked** (can be taken back): nobody broadcasts in it or subscribes to it, its recordings are
//!   not shown, it is in no search and no Feed. People can go on writing in it. The block is a row of
//!   our own ([`mm_db::blocked_channels`]), so it holds whatever Synapse does, and the channel's
//!   owner cannot take it back.
//! - **Closed** (for good): blocked, and Synapse takes everybody of this server out and lets nobody
//!   in again. They find a chat with one message that says so. People of other servers go on without
//!   this one. Without them the channel can never be entered again, not even by us.
//!
//! Nothing is deleted: what was written stays in Synapse, and it may have to be shown to the
//! authorities. What people have paid for stays paid; it is not renewed.
//!
//! Every step can be repeated and then does what is left. What could not be ended in a blocked channel,
//! or slipped in while it was blocked, [`keep_blocked`] ends, and it tells whoever was not told yet.
//! Synapse's answers are read back, as in
//! [`crate::takedown`].

use std::collections::BTreeSet;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use reqwest::Method;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::time::Instant;

use mm_core::error::{ErrorCode, MMError};
use mm_core::http::SendTimed as _;
use mm_db::blocked_channels::{self as blocks, BlockedChannel};
use mm_db::moderation_db::{self, ModerationReport};

use crate::monetization::Stopped;
use crate::state::SharedState;
use crate::takedown::{Outcome, ask, get, refused};

/// So long Synapse may take to get everybody out while the operator waits. Together with [`STOP_WITHIN`]
/// less than the page waits (180 s). It goes on afterwards,
/// and another try looks what has become of it.
const OUT_WITHIN: Duration = Duration::from_secs(100);
const LOOK_EVERY: Duration = Duration::from_millis(500);
/// So long Synapse may take to say what a channel is, where it is only good to know.
const SAY_WITHIN: Duration = Duration::from_secs(4);
/// So long the operator waits for subscriptions to be stopped and their subscribers told. [`keep_blocked`]
/// does the rest.
const STOP_WITHIN: Duration = Duration::from_secs(50);
/// So long for the bot to tell one subscriber, and after so many failures in a row it is the bot.
const TELL_WITHIN: Duration = Duration::from_secs(15);
const STOP_TELLING_AFTER: u32 = 3;
const NAME_LEN: usize = 60;

fn db(e: sqlx::Error) -> MMError {
    MMError::Database(e.to_string())
}

/// Refuses what an operator does not want in this channel: a broadcast, a subscription to it.
pub(crate) async fn refuse_if_blocked(pool: &PgPool, room: Option<&str>) -> Result<(), MMError> {
    let Some(room) = room else { return Ok(()) };
    match blocks::get(pool, room).await.map_err(db)? {
        None => Ok(()),
        Some(channel) => {
            let what = if channel.closing_at.is_some() { "closed" } else { "blocked" };
            let why = format!("This channel was {what} by the operators of this server");
            Err(MMError::api(ErrorCode::Forbidden, why))
        }
    }
}

// ---- What a channel is -------------------------------------------------------------

/// What Synapse says of a channel. Of a closed one it has forgotten the name.
struct Details {
    name: Option<String>,
    topic: Option<String>,
    creator: Option<String>,
    people: usize,
    people_here: usize,
    public: bool,
    encrypted: bool,
}

async fn details(state: &SharedState, room: &str) -> Result<Option<Details>, MMError> {
    let at = urlencoding::encode(room);
    let Some(a) = get(state, &format!("v1/rooms/{at}")).await? else { return Ok(None) };
    // The numbers in the first answer are statistics: they come later, and can be switched off.
    let members = get(state, &format!("v1/rooms/{at}/members")).await?.unwrap_or_default();
    let Some(members) = members["members"].as_array() else {
        return Err(MMError::Homeserver("the Matrix server does not say who is in it".into()));
    };
    let here = |who: &&Value| who.as_str().is_some_and(|who| !crate::moderation::is_from_elsewhere(state, who));
    let text = |name: &str| {
        let written: String = a[name].as_str()?.chars().filter(|c| !c.is_control()).collect();
        Some(written).filter(|t| !t.trim().is_empty())
    };
    Ok(Some(Details {
        name: text("name"),
        topic: text("topic"),
        creator: text("creator"),
        people: members.len(),
        people_here: members.iter().filter(here).count(),
        public: a["join_rules"] == "public",
        encrypted: !a["encryption"].is_null(),
    }))
}

/// For the page and for blocking, which both do without it: a Synapse that hangs is as good as one that
/// answers with an error.
async fn details_soon(state: &SharedState, room: &str) -> Result<Option<Details>, MMError> {
    tokio::time::timeout(SAY_WITHIN, details(state, room))
        .await
        .unwrap_or_else(|_| Err(MMError::Homeserver("the Matrix server does not answer".into())))
}

/// Somebody could report the room in which operators read reports.
async fn belongs_to_the_server(state: &SharedState, room: &str) -> Result<bool, MMError> {
    let is_for_alerts = state.config().matrix.alert_matrix_room.as_deref() == Some(room);
    Ok(is_for_alerts || blocks::is_our_own(&state.db_pool, room).await.map_err(db)?)
}

const OWN_ROOM: &str = "The server itself uses this room to tell people something. It cannot be blocked or closed.";
const UNKNOWN: &str = "The Matrix server does not know this channel.";

/// The channel a report is about, unless it is one of our own rooms.
pub(crate) async fn channel_of<'a>(state: &SharedState, report: &'a ModerationReport) -> Result<&'a str, MMError> {
    if report.target_type != "room" {
        return Err(refused("This report is not about a channel."));
    }
    if belongs_to_the_server(state, &report.target_id).await? {
        return Err(refused(OWN_ROOM));
    }
    Ok(&report.target_id)
}

/// What the page shows of a reported channel, and what can be done about it. Also when Synapse does
/// not answer: blocking does not need it.
pub(crate) async fn describe(state: &SharedState, report: &ModerationReport) -> Result<Value, MMError> {
    let room = report.target_id.as_str();
    let pool = &state.db_pool;
    let blocked = blocks::get(pool, room).await.map_err(db)?;
    let used = blocks::in_use(pool, room).await.map_err(db)?;
    let renewing = blocks::renewing_subscriptions(pool, room).await.map_err(db)?.len();
    let (found, silent) = match details_soon(state, room).await {
        Ok(found) => (found, None),
        Err(e) => (None, Some(e.to_string())),
    };
    let unknown = found.is_none() && silent.is_none();
    let why_not = if belongs_to_the_server(state, room).await? {
        Some(OWN_ROOM)
    } else if unknown && blocked.is_none() {
        Some(UNKNOWN)
    } else {
        None
    };
    let now = match &blocked {
        Some(channel) if channel.closed_at.is_some() => "closed",
        Some(channel) if channel.closing_at.is_some() => "closing",
        Some(_) => "blocked",
        None if unknown => "unknown",
        None => "open",
    };
    let d = found.as_ref();
    Ok(json!({
        "state": now,
        "name": d.and_then(|d| d.name.clone()).or_else(|| blocked.as_ref().and_then(|b| b.name.clone())),
        "topic": d.and_then(|d| d.topic.clone()),
        "creator": d.and_then(|d| d.creator.clone()),
        "people": d.map(|d| d.people),
        "people_here": d.map(|d| d.people_here),
        "public": d.map(|d| d.public),
        "encrypted": d.map(|d| d.encrypted),
        "broadcasts": used.broadcasts, "recordings": used.recordings, "subscribers": used.subscribers,
        // Of a blocked channel: not stopped yet.
        "renewing": if blocked.is_some() { renewing } else { 0 },
        "silent": silent, "can_act": why_not.is_none(), "why_not": why_not,
    }))
}

// ---- Blocking -------------------------------------------------------------------------

/// Keeps MatrixMedia out of a reported channel. This does not need Synapse.
pub(crate) async fn block(state: &SharedState, report: &ModerationReport, by: &str) -> Result<Outcome, MMError> {
    let room = channel_of(state, report).await?;
    let name = match details_soon(state, room).await {
        Ok(Some(d)) => d.name,
        Ok(None) => return Err(MMError::api(ErrorCode::NotFound, UNKNOWN)),
        Err(e) => {
            tracing::warn!(error = %e, "moderation: a channel is blocked without its name");
            None
        }
    };
    block_it(state, room, name.as_deref(), by).await
}

/// An `Err` means that nothing was done; what fails later is in the outcome.
async fn block_it(state: &SharedState, room: &str, name: Option<&str>, by: &str) -> Result<Outcome, MMError> {
    let pool = &state.db_pool;
    // First of all, so that nothing new begins while the rest is taken away.
    blocks::block(pool, room, name, by).await.map_err(db)?;
    let name = blocks::get(pool, room).await.map_err(db)?.and_then(|b| b.name);
    Ok(end_what_runs(state, room, name.as_deref(), Some(Instant::now() + STOP_WITHIN)).await)
}

/// Is it still blocked? Asked before each step, because somebody may take the block back meanwhile.
async fn still_blocked(state: &SharedState, room: &str) -> bool {
    matches!(blocks::get(&state.db_pool, room).await, Ok(Some(_)))
}

/// Ends the broadcasts in a blocked channel and the subscriptions to it, and tells their subscribers.
async fn end_what_runs(state: &SharedState, room: &str, name: Option<&str>, until: Option<Instant>) -> Outcome {
    let mut outcome = Outcome { metadata: json!({ "name": name }), ..Outcome::default() };
    let (mut ended, mut withheld) = (Vec::new(), Vec::new());
    match blocks::running_broadcasts(&state.db_pool, room).await {
        Ok(running) => {
            for stream in running {
                if !still_blocked(state, room).await {
                    break;
                }
                match crate::moderation::actuate_force_stop_stream(state, &stream).await {
                    Ok(recordings) => {
                        withheld.extend(recordings);
                        ended.push(stream);
                    }
                    Err(e) => {
                        tracing::error!(%stream, error = %e.0, "moderation: a broadcast was not ended");
                        outcome.left(format!("Broadcast {stream} could not be ended. {AGAIN}"));
                    }
                }
            }
        }
        Err(e) => outcome.left(format!("Whether a broadcast is running is not known: {e}. {AGAIN}")),
    }
    outcome.metadata["ended_streams"] = json!(ended);
    outcome.metadata["withheld_recordings"] = json!(withheld);
    stop_subscriptions(state, room, until, &mut outcome).await;
    tell_subscribers(state, room, name, until, &mut outcome).await;
    outcome
}

const AGAIN: &str = "The server tries again every few minutes.";

/// Nobody is charged again for a channel in which there is nothing any more. What is paid stays
/// paid, and nothing is given back: the money is the creator's.
async fn stop_subscriptions(state: &SharedState, room: &str, until: Option<Instant>, outcome: &mut Outcome) {
    let pool = &state.db_pool;
    let renewing = match blocks::renewing_subscriptions(pool, room).await {
        Ok(renewing) => renewing,
        Err(e) => return outcome.left(format!("Its subscriptions could not be looked up: {e}. {AGAIN}")),
    };
    let (mut later, mut stopped, mut only_here) = (renewing.len(), 0, 0);
    for s in renewing {
        if until.is_some_and(|until| Instant::now() > until) {
            break;
        }
        later -= 1;
        let how = async {
            // The list grows old while this goes on, so each is looked at again.
            let Some(unfinished) = blocks::begin_stopping(pool, s.id).await.map_err(db)? else {
                return Ok(());
            };
            let how = crate::monetization::stop_for_blocked_channel(state, s.id).await?;
            match how {
                None => later += 1,
                // There is nothing at Stripe that could go on.
                Some(Stopped::OnlyHere) if !unfinished => {
                    (stopped, only_here) = (stopped + 1, only_here + 1);
                    tracing::error!(subscription_id = %s.id, "moderation: a subscription to a blocked channel ended here only. Its creator's Stripe account is disconnected; if it still runs there, its subscriber has to cancel it with Stripe");
                    blocks::it_may_go_on(pool, s.id).await.map_err(db)?;
                }
                Some(_) => stopped += 1,
            }
            Ok::<_, MMError>(())
        };
        if let Err(e) = how.await {
            tracing::error!(subscription_id = %s.id, error = %e, "moderation: a subscription to a blocked channel could not be stopped");
            outcome.left(format!("A subscription of {} may still be charged: {e}. {AGAIN}", s.subscriber));
        }
    }
    outcome.metadata["stopped_subscriptions"] = json!(stopped);
    if only_here > 0 {
        outcome.metadata["subscriptions_ended_only_here"] = json!(only_here);
        outcome.tell(format!(
            "{only_here} subscriptions ended here only, because the creator's Stripe account is disconnected. If \
             they still run there, their subscribers have to cancel them with Stripe. The bot tells them so."
        ));
    }
    if later > 0 {
        outcome.metadata["subscriptions_still_to_stop"] = json!(later);
        outcome.tell(format!("{later} subscriptions are still to be stopped. The server goes on with that by itself."));
    }
}

/// Ends what still runs in a blocked channel: a payment that was under way when it was blocked, a call
/// to Stripe that failed, more subscriptions than an operator waits for. And finishes what Synapse was
/// still closing when the operator stopped waiting. Runs every few minutes.
pub async fn keep_blocked(state: &SharedState) {
    finish_closing(state).await;
    let left = match blocks::with_something_left(&state.db_pool).await {
        Ok(left) => left,
        Err(e) => return tracing::error!(error = %e, "moderation: what runs in blocked channels is not known"),
    };
    for channel in left {
        let BlockedChannel { room_id, name, .. } = channel;
        let done = end_what_runs(state, &room_id, name.as_deref(), None).await;
        let nothing = done.metadata["stopped_subscriptions"] == 0 && done.metadata["ended_streams"] == json!([]);
        tracing::warn!(room = %room_id, done = %done.metadata, unfinished = ?done.unfinished, "moderation: something was left in a blocked channel");
        if nothing {
            continue;
        }
        write_down(state, &room_id, "block_channel", "Something still ran in this blocked channel.", done.metadata).await;
    }
    // Their subscription was stopped, and the block taken back before the bot came to them.
    match blocks::unblocked_with_somebody_to_tell(&state.db_pool).await {
        Ok(open) => {
            for (room, name) in open {
                tell_subscribers(state, &room, name.as_deref(), None, &mut Outcome::default()).await;
            }
        }
        Err(e) => tracing::error!(error = %e, "moderation: who has to be told of a stopped subscription is not known"),
    }
}

/// Writes down what the job did, on the report because of which the channel is blocked: there the operator
/// sees it.
async fn write_down(state: &SharedState, room: &str, action_type: &str, reason: &str, metadata: Value) {
    let report_id = blocks::report_of(&state.db_pool, room).await.unwrap_or_default();
    let action = moderation_db::NewAction {
        report_id,
        action_type,
        target_type: "room",
        target_id: room,
        operator_id: "mm-core",
        reason,
        metadata,
    };
    if let Err(e) = moderation_db::append_action(&state.db_pool, &action).await {
        tracing::error!(error = %e, "moderation: an action could not be written down");
    }
}

/// Synapse needs its time for a big channel. Only when everybody is out: to have it begin anew is for the
/// operator.
async fn finish_closing(state: &SharedState) {
    let rooms = match blocks::being_closed(&state.db_pool).await {
        Ok(rooms) => rooms,
        Err(e) => return tracing::error!(error = %e, "moderation: which channels are being closed is not known"),
    };
    for room in rooms {
        let Some(_under_way) = UnderWay::begin(&room) else { continue };
        if !matches!(details(state, &room).await, Ok(Some(d)) if d.people_here == 0) {
            continue;
        }
        let mut outcome = Outcome { metadata: json!({}), ..Outcome::default() };
        let done = get_everybody_out(state, &room, 0, &mut true, &mut outcome).await;
        let closed = matches!(blocks::get(&state.db_pool, &room).await, Ok(Some(c)) if c.closed_at.is_some());
        if closed {
            write_down(state, &room, "close_channel", "Everybody is out of it now.", outcome.metadata).await;
        } else {
            tracing::warn!(%room, error = ?done.err(), unfinished = ?outcome.unfinished, "moderation: a channel is still not closed");
        }
    }
}

/// When [`keep_blocked`] looks.
pub fn schedule() -> tokio::time::Interval {
    let mut due = tokio::time::interval(Duration::from_secs(180));
    due.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    due
}

/// Tells everybody whose subscription was stopped and who does not know it yet.
async fn tell_subscribers(
    state: &SharedState,
    room: &str,
    name: Option<&str>,
    until: Option<Instant>,
    outcome: &mut Outcome,
) {
    let pool = &state.db_pool;
    let to_tell = match blocks::to_tell(pool, room).await {
        Ok(to_tell) => to_tell,
        Err(e) => return outcome.left(format!("Whom to tell could not be looked up: {e}. {AGAIN}")),
    };
    let (mut untold, mut failed_in_a_row) = (to_tell.len(), 0);
    for s in to_tell {
        let Some(bot) = &state.subscriber_notifier else { break };
        if failed_in_a_row == STOP_TELLING_AFTER || until.is_some_and(|until| Instant::now() > until) {
            break;
        }
        if !matches!(blocks::begin_telling(pool, s.id).await, Ok(true)) {
            continue;
        }
        // Somebody may open it again while the bot goes from one to the next.
        let (channel, blocked, has_paid) = (plain(name), still_blocked(state, room).await, !s.is_free);
        let text =
            crate::account_notices::blocked_channel_notice(&channel, blocked, s.paid_until, has_paid, s.may_go_on);
        let sent = tokio::time::timeout(TELL_WITHIN, bot.sender.send(&s.subscriber, &text)).await;
        if matches!(sent, Ok(Ok(()))) {
            (untold, failed_in_a_row) = (untold - 1, 0);
            continue;
        }
        failed_in_a_row += 1;
        if let Err(e) = blocks::was_not_told(pool, s.id).await {
            tracing::error!(subscription_id = %s.id, error = %e, "moderation: a subscriber was not told, and will not be");
        }
    }
    if untold > 0 {
        outcome.metadata["not_told_yet"] = json!(untold);
        outcome.tell(format!(
            "{untold} subscribers do not know yet that their subscription does not renew. The bot tries again for a day."
        ));
    }
}

/// The name of a channel as the bot may write it. Its owner has chosen it, and apps make links and
/// mentions of what looks like one.
fn plain(name: Option<&str>) -> String {
    let kept = |c: char| if c.is_alphanumeric() || "-_'!?,&()+".contains(c) { c } else { ' ' };
    let words: String = name.unwrap_or_default().chars().map(kept).collect();
    let words = words.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut: String = words.chars().take(NAME_LEN).collect();
    if cut.is_empty() { "a channel you were in".into() } else { format!("the channel “{}”", cut.trim_end()) }
}

/// Lets MatrixMedia into a blocked channel again. Payments have to be started again by those who pay.
pub(crate) async fn unblock(state: &SharedState, report: &ModerationReport) -> Result<Outcome, MMError> {
    let room = channel_of(state, report).await?;
    let pool = &state.db_pool;
    let Some(blocked) = blocks::get(pool, room).await.map_err(db)? else {
        return Err(refused("This channel is not blocked."));
    };
    if !blocks::unblock(pool, room).await.map_err(db)? {
        return Err(refused("This channel is closed or being closed, and that cannot be taken back."));
    }
    Ok(Outcome { metadata: json!({ "name": blocked.name }), ..Outcome::default() })
}

// ---- Closing ----------------------------------------------------------------------------

/// The channels that are being closed at this moment. Two orders at the same time would take its people
/// into two chats.
static UNDER_WAY: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

struct UnderWay(String);

impl UnderWay {
    fn begin(room: &str) -> Option<Self> {
        let mut all = UNDER_WAY.lock().unwrap_or_else(PoisonError::into_inner);
        all.insert(room.to_owned()).then(|| Self(room.to_owned()))
    }
}

impl Drop for UnderWay {
    fn drop(&mut self) {
        UNDER_WAY.lock().unwrap_or_else(PoisonError::into_inner).remove(&self.0);
    }
}

/// Closes a reported channel for good: blocks it, and has Synapse take everybody out.
pub(crate) async fn close(state: &SharedState, report: &ModerationReport, by: &str) -> Result<Outcome, MMError> {
    let room = channel_of(state, report).await?;
    let Some(_under_way) = UnderWay::begin(room) else {
        return Err(refused("This channel is being closed at this moment."));
    };
    // Synapse says "complete" also of a channel that never existed.
    let about = details(state, room).await?.ok_or_else(|| MMError::api(ErrorCode::NotFound, UNKNOWN))?;
    let mut outcome = block_it(state, room, about.name.as_deref(), by).await?;
    outcome.metadata["people_here"] = json!(about.people_here);
    outcome.metadata["people_elsewhere"] = json!(about.people - about.people_here);
    // Before Synapse is asked: from then on nobody can unblock it.
    let begins = match blocks::begin_closing(&state.db_pool, room).await {
        Ok(begins) => begins,
        Err(e) => {
            outcome.left(format!("It is not closed: {e}."));
            return Ok(outcome);
        }
    };
    let mut asked = false;
    if let Err(e) = get_everybody_out(state, room, about.people_here, &mut asked, &mut outcome).await {
        outcome.left(format!("It is not closed: {e}."));
        // Only if Synapse was not asked now, and not in an earlier try: it may have taken it on although
        // its answer did not arrive.
        if begins
            && !asked
            && let Err(e) = blocks::stop_closing(&state.db_pool, room).await
        {
            tracing::error!(error = %e, "moderation: a channel that is only blocked looks as if it was being closed");
        }
    }
    Ok(outcome)
}

/// Does Synapse let nobody of this server in?
async fn shut(state: &SharedState, room: &str) -> Result<bool, MMError> {
    let answer = get(state, &format!("v1/rooms/{}/block", urlencoding::encode(room))).await?;
    Ok(answer.is_some_and(|b| b["block"] == true))
}

fn is_under_way(task: &Value) -> bool {
    matches!(task["status"].as_str(), Some("scheduled" | "active"))
}

/// `asked`: from here on Synapse may have taken it on.
async fn get_everybody_out(
    state: &SharedState,
    room: &str,
    people_here: usize,
    asked: &mut bool,
    outcome: &mut Outcome,
) -> Result<(), MMError> {
    let pool = &state.db_pool;
    let at = urlencoding::encode(room);
    let Some(channel) = blocks::get(pool, room).await.map_err(db)?.filter(|c| c.closing_at.is_some()) else {
        return Err(refused("somebody has unblocked it in the meantime"));
    };
    // An earlier try may still be at it. Asked by the channel, Synapse does not name one that waits for
    // its turn.
    let mut task = match &channel.delete_id {
        Some(id) => look_at(state, id).await?,
        None => None,
    };
    if task.is_none() {
        let earlier = get(state, &format!("v2/rooms/{at}/delete_status")).await?.unwrap_or_default();
        task = earlier["results"].as_array().and_then(|all| all.iter().rfind(|t| is_under_way(t)).or(all.last())).cloned();
    }
    // One that is through, and somebody is in it all the same.
    task = task.filter(|t| is_under_way(t) || people_here == 0);
    if task.is_none() && people_here > 0 {
        let text = format!(
            "{} was closed by the operators of this server. Nobody of this server can enter it any more.",
            capitalised(&plain(channel.name.as_deref()))
        );
        let order = json!({
            "block": true, "purge": false, "new_room_user_id": state.hs_client.bot_user_id(),
            "room_name": "Channel closed", "message": text,
        });
        *asked = true;
        let answer = as_admin(state, Method::DELETE, &format!("_synapse/admin/v2/rooms/{at}"), Some(order)).await?;
        let status = answer.status();
        let begun: Value = answer.json().await.unwrap_or_default();
        if status.is_client_error() {
            *asked = false;
            let why = begun["error"].as_str().unwrap_or("no reason given");
            return Err(MMError::Homeserver(format!("the Matrix server refused ({status}): {why}")));
        }
        let Some(id) = begun["delete_id"].as_str() else {
            return Err(MMError::Homeserver(format!("the Matrix server does not say whether it has begun ({status})")));
        };
        blocks::set_delete_id(pool, room, id).await.map_err(db)?;
        task = Some(json!({ "delete_id": id, "status": "scheduled" }));
    }
    *asked |= task.is_some();
    let until = Instant::now() + OUT_WITHIN;
    while let Some(now) = task.as_mut().filter(|t| is_under_way(t)) {
        let id = now["delete_id"].as_str().unwrap_or_default().to_owned();
        *now = look_at(state, &id)
            .await?
            .ok_or_else(|| MMError::Homeserver("the Matrix server has forgotten about it".into()))?;
        remember_notice(pool, room, now).await?;
        if Instant::now() > until {
            outcome.left("The Matrix server is still taking people out of it. The page says when it is through.");
            return Ok(());
        }
        tokio::time::sleep(LOOK_EVERY).await;
    }
    if let Some(done) = &task {
        // Also of an earlier try, which may be through since.
        remember_notice(pool, room, done).await?;
    }
    // Also when nobody of this server was in it. From here on they cannot enter it.
    *asked = true;
    ask(state, Method::PUT, &format!("v1/rooms/{at}/block"), Some(json!({ "block": true }))).await?;
    if let Some(done) = task.filter(|t| t["status"] == "failed") {
        outcome.left(format!("The Matrix server says: {}.", done["error"].as_str().unwrap_or("it failed")));
    }
    let notices = blocks::get(pool, room).await.map_err(db)?.map(|c| c.notice_rooms).unwrap_or_default();
    tidy_up(state, room, &notices, outcome).await;
    // Synapse names a suspended member as one who could not be taken out, although they are.
    let still_in = details(state, room).await?.map_or(0, |d| d.people_here);
    let shut = shut(state, room).await?;
    if still_in > 0 {
        outcome.left(format!("{still_in} people of this server are still in it."));
    }
    if !shut {
        outcome.left("People of this server can still enter it.");
    }
    if still_in == 0 && shut {
        blocks::set_closed(pool, room).await.map_err(db)?;
    }
    Ok(())
}

/// What has become of something that Synapse has taken on. `None`: it has forgotten about it.
async fn look_at(state: &SharedState, delete_id: &str) -> Result<Option<Value>, MMError> {
    let task = get(state, &format!("v2/rooms/delete_status/{}", urlencoding::encode(delete_id))).await?;
    Ok(task.map(|mut task| {
        task["delete_id"] = delete_id.into();
        task
    }))
}

/// The chat that Synapse has made for the people of the channel: one of our own rooms from now on.
async fn remember_notice(pool: &PgPool, room: &str, task: &Value) -> Result<(), MMError> {
    match task["shutdown_room"]["new_room_id"].as_str() {
        Some(notice) => blocks::add_notice_room(pool, room, notice).await.map_err(db),
        None => Ok(()),
    }
}

fn capitalised(text: &str) -> String {
    let mut letters = text.chars();
    letters.next().map_or_else(String::new, |first| first.to_uppercase().collect::<String>() + letters.as_str())
}

/// Synapse makes the notice a public room and lets the old addresses of the channel lead to it. Nobody
/// else has to read there what the channel was called. Without a notice the channel keeps them.
async fn tidy_up(state: &SharedState, room: &str, notices: &[String], outcome: &mut Outcome) {
    for notice in notices {
        let invite_only = json!({ "join_rule": "invite" });
        if let Err(e) = state.hs_client.send_state_event(notice, "m.room.join_rules", "", &invite_only).await {
            tracing::warn!(error = %e, "moderation: the notice of a closed channel stayed public");
            outcome.tell("The chat that tells people of it could not be made private.");
        }
    }
    for place in std::iter::once(room).chain(notices.iter().map(String::as_str)) {
        let gone = async {
            for address in addresses(state, place).await? {
                remove_address(state, &address).await?;
            }
            Ok::<(), MMError>(())
        };
        if let Err(e) = gone.await {
            tracing::warn!(error = %e, "moderation: the address of a closed channel stayed");
            outcome.tell("Its address could not be removed.");
        }
    }
}

/// What this server calls a channel (`#name:server`).
async fn addresses(state: &SharedState, room: &str) -> Result<Vec<String>, MMError> {
    let answer = as_admin(state, Method::GET, &format!("{APPS}/rooms/{}/aliases", urlencoding::encode(room)), None).await?;
    if !answer.status().is_success() {
        return Err(MMError::Homeserver(format!("the Matrix server refused ({})", answer.status())));
    }
    let listed: Value = answer.json().await.map_err(|e| MMError::Homeserver(e.to_string()))?;
    Ok(listed["aliases"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect())
}

/// Where the calls are that every app can make.
const APPS: &str = "_matrix/client/v3";

/// A call in the name of the server's admin, with the answer as it came.
async fn as_admin(
    state: &SharedState,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> Result<reqwest::Response, MMError> {
    let config = state.config();
    let base = config.matrix.homeserver_url.trim_end_matches('/');
    let mut request = mm_core::http::shared()
        .request(method, format!("{base}/{path}"))
        .bearer_auth(&config.matrix.synapse_admin_token);
    if let Some(body) = body {
        request = request.json(&body);
    }
    request.send_timed(mm_core::http::DEP_SYNAPSE).await.map_err(|e| MMError::Homeserver(e.to_string()))
}

/// One that is gone already is fine.
async fn remove_address(state: &SharedState, address: &str) -> Result<(), MMError> {
    let path = format!("{APPS}/directory/room/{}", urlencoding::encode(address));
    let status = as_admin(state, Method::DELETE, &path, None).await?.status();
    if status.is_success() || status == reqwest::StatusCode::NOT_FOUND {
        return Ok(());
    }
    Err(MMError::Homeserver(format!("the Matrix server refused ({status})")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bot_writes_no_link_and_no_mention_for_the_owner_of_a_channel() {
        assert_eq!(plain(Some("Cats & Dogs (live)!")), "the channel “Cats & Dogs (live)!”");
        assert_eq!(plain(Some("https://evil.example/x")), "the channel “https evil example x”");
        assert_eq!(plain(Some("@admin:hs #room:hs")), "the channel “admin hs room hs”");
        assert_eq!(plain(Some("\u{202e}gnp.exe")), "the channel “gnp exe”");
        for nothing in [None, Some(""), Some(" \n"), Some("🔥🔥")] {
            assert_eq!(plain(nothing), "a channel you were in", "{nothing:?}");
        }
        assert_eq!(plain(Some(&"ä".repeat(500))).chars().filter(|c| *c == 'ä').count(), NAME_LEN);
        assert_eq!(capitalised("a channel you were in"), "A channel you were in");
    }
}
