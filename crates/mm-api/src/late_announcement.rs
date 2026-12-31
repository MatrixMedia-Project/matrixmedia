//! The announcement of a broadcast in a channel the bot may not enter yet.
//!
//! The homeserver takes only so many invitations of one account (Synapse: 5 in a row, then one
//! in 5.5 minutes, for the whole server), and every new channel needs one, of the bot. While it
//! takes none the broadcast runs all the same. What the bot has to say in the channel waits here,
//! as long as the homeserver asks for, and then says what is true by then.
//!
//! Kept in memory: a restart of mm-core in that time leaves the broadcast without announcement.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use mm_core::types::StreamId;
use mm_db::models::Stream;

use crate::state::SharedState;

/// A broadcast whose announcement waits.
struct Waiting {
    source: Option<String>,
    /// Held while the announcement is being written.
    writing: tokio::sync::Mutex<()>,
}

static WAITING: LazyLock<Mutex<HashMap<String, Arc<Waiting>>>> = LazyLock::new(Mutex::default);

fn waiting() -> MutexGuard<'static, HashMap<String, Arc<Waiting>>> {
    WAITING.lock().expect("nothing panics with this lock")
}

fn of(stream_id: &str) -> Option<Arc<Waiting>> {
    waiting().get(stream_id).cloned()
}

/// While the announcement waits: what its marker will name as the publisher (`whip`: an encoder;
/// `None`: an app).
pub(crate) fn source_of(stream_id: &str) -> Option<Option<String>> {
    Some(of(stream_id)?.source.clone())
}

/// For the end of a broadcast, after it is stored as ended: when its announcement is being
/// written now, waits until it is out, so that the channel hears the end last. One that is
/// written later finds the broadcast ended and says nothing.
pub(crate) async fn is_out(stream_id: &str) {
    if let Some(waiting) = of(stream_id) {
        let _ = waiting.writing.lock().await;
    }
}

/// Takes the broadcast off the list, however its announcement went.
struct Listed(String);

impl Drop for Listed {
    fn drop(&mut self) {
        waiting().remove(&self.0);
    }
}

/// Announce `stream` when the homeserver, which takes no invitation of the bot for `wait`, lets
/// it in.
pub(crate) fn spawn(
    state: &SharedState,
    stream: &Stream,
    matrix_room_id: &str,
    has_video: bool,
    source: Option<&str>,
    wait: Duration,
) {
    tracing::warn!(
        stream_id = %stream.id,
        room_id = %matrix_room_id,
        wait_secs = wait.as_secs(),
        "the homeserver takes no invitation of the bot now: this broadcast is announced later \
         (docs/troubleshooting.md, \"announced late\")"
    );
    let entry = Arc::new(Waiting { source: source.map(str::to_string), writing: Default::default() });
    waiting().insert(stream.id.clone(), entry.clone());
    let listed = Listed(stream.id.clone());
    let state = state.clone();
    let host = stream.host_user_id.clone();
    let room = matrix_room_id.to_string();
    tokio::spawn(async move {
        let stream_id = listed.0.as_str();
        if !let_in(&state, stream_id, &host, &room, wait).await {
            return;
        }
        let _writing = entry.writing.lock().await;
        // Read again under the lock: an end from here on waits until this is written.
        let Ok(Some(stream)) = live(&state, stream_id).await else { return };
        crate::room_marker::ensure_room_marker_for(&state, &room).await;
        crate::client::announce_late(&state, &stream, &room, has_video, entry.source.as_deref()).await;
        tracing::info!(stream_id, room_id = %room, "the bot is in the channel: broadcast announced");
    });
}

/// Invites the bot until the homeserver takes it; false when the broadcast is over before. A
/// failure of another kind ends the waiting too: the writes are then tried as at any start.
async fn let_in(
    state: &SharedState,
    stream_id: &str,
    host: &str,
    room: &str,
    mut wait: Duration,
) -> bool {
    loop {
        tokio::time::sleep(wait.max(Duration::from_secs(1))).await;
        match live(state, stream_id).await {
            Ok(Some(_)) => {}
            Ok(None) => return false,
            Err(e) => {
                tracing::warn!(stream_id, error = %e, "late announcement: the stream cannot be read; trying again");
                continue;
            }
        }
        match crate::rooms::ensure_bot_in_room(state, host, room).await {
            Ok(_) => return true,
            Err(e) => match crate::rooms::invites_refused_for(&e) {
                Some(longer) => wait = longer,
                None => {
                    tracing::warn!(stream_id, room_id = room, error = %e.0,
                        "late announcement: could not bring the bot in; writing anyway");
                    return true;
                }
            },
        }
    }
}

/// The broadcast as stored, while it runs.
async fn live(state: &SharedState, stream_id: &str) -> Result<Option<Stream>, mm_core::error::MMError> {
    let stream = state.db.get_stream(&StreamId(stream_id.to_string())).await?;
    Ok(stream.filter(|s| s.status == "active"))
}
