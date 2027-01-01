//! How reports come in, and how somebody gets to know.
//!
//! Matrix has calls of its own for reports of a message, a channel and a person, and every Matrix
//! app uses them. They go to the homeserver, and Synapse makes three different things of them:
//!
//! - It lists reports of messages, and of people with an account there (since version 1.152), in
//!   its admin API. [`run_sync`] fetches both lists.
//! - It keeps reports of channels, but no version can list them.
//! - It answers "ok" to a report of a person from another server and forgets it.
//!
//! So the proxy in front hands the calls for channels and people to this server
//! ([`matrix_routes`]), as it is usual for moderation bots. They are kept here and not passed on,
//! so none of them is in Synapse's lists as well. Where the proxy does not do that, reports of
//! people still come through the list.
//!
//! Our own route for broadcasts and recordings is in [`crate::moderation`].
//!
//! [`tell`] posts what is new into the operators' room.

use std::collections::HashSet;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use mm_core::error::MMError;
use mm_core::http::SendTimed as _;
use mm_db::moderation_db::{self, NewReport, SynapseList, Untold};

use crate::state::SharedState;

const SYNAPSE_PAGE: usize = 100;
const ANSWER_WITHIN: Duration = Duration::from_secs(5);
/// As long as in Synapse.
const MAX_REASON: usize = 1000;
/// The longest id of a room or a person in Matrix.
const MAX_ID: usize = 255;
/// So many reports are named in one message; the others are counted.
const NAMED_AT_ONCE: usize = 10;

/// Every minute: fetch what is new in Synapse, then tell about everything that is new.
pub async fn check_reports(state: &SharedState) {
    if !state.config().matrix.synapse_admin_token.is_empty() {
        match run_sync(state).await {
            Ok(0) => {}
            Ok(n) => tracing::info!(fetched = n, "moderation: new reports from Synapse"),
            Err(e) => tracing::warn!(error = %e, "moderation: Synapse's reports were not fetched"),
        }
    }
    if let Err(e) = tell(state).await {
        tracing::error!(error = %e, "moderation: nobody was told about new reports; trying again");
    }
}

fn db(e: sqlx::Error) -> MMError {
    MMError::Database(e.to_string())
}

// ---- Synapse's lists -------------------------------------------------------

/// A report in one of Synapse's lists. What is missing stays empty, so that one odd report does
/// not hold up the others.
#[derive(Debug, Deserialize)]
struct SynapseReport {
    id: i64,
    /// Who reported.
    user_id: Option<String>,
    reason: Option<String>,
    // Of a message:
    event_id: Option<String>,
    room_id: Option<String>,
    sender: Option<String>,
    // Of a person:
    target_user_id: Option<String>,
}

/// Fetches the new reports from both lists and returns how many there were. When one list fails
/// the other is still fetched.
pub async fn run_sync(state: &SharedState) -> Result<u64, MMError> {
    let messages = fetch_new(state, SynapseList::Messages).await;
    let people = fetch_new(state, SynapseList::People).await;
    Ok(messages? + people?)
}

/// From the newest back to the first page with one that is here already. The oldest is written
/// first: whatever interrupts this, all that is older than a known report is known.
async fn fetch_new(state: &SharedState, list: SynapseList) -> Result<u64, MMError> {
    let mut new: Vec<SynapseReport> = Vec::new();
    let mut seen = HashSet::new();
    let mut from = 0;
    while let Some((page, next)) = fetch_page(state, list, from).await? {
        let ids: Vec<i64> = page.iter().map(|r| r.id).collect();
        let known = moderation_db::known_from_synapse(&state.db_pool, list, &ids).await.map_err(db)?;
        // A report that arrives meanwhile moves the others, so one may come twice.
        new.extend(page.into_iter().filter(|r| !known.contains(&r.id) && seen.insert(r.id)));
        match next {
            Some(next) if known.is_empty() && next > from => from = next,
            _ => break,
        }
    }
    new.sort_by_key(|r| r.id);

    let mut written = 0;
    for r in &new {
        let (kind, target) = match list {
            SynapseList::Messages => ("event", r.event_id.as_deref()),
            SynapseList::People => ("user", r.target_user_id.as_deref()),
        };
        let id = moderation_db::insert_report(
            &state.db_pool,
            &NewReport {
                source: "matrix",
                target_type: kind,
                target_id: target.unwrap_or_default(),
                room_id: r.room_id.as_deref(),
                reported_user_id: r.sender.as_deref().or(r.target_user_id.as_deref()),
                reporter_id: r.user_id.as_deref(),
                reason: reason_or_none(r.reason.as_deref().unwrap_or_default()),
                details: None,
                in_synapse: Some((list, r.id)),
            },
        )
        .await
        .map_err(db)?;
        written += u64::from(id.is_some());
    }
    Ok(written)
}

fn reason_or_none(reason: &str) -> &str {
    if reason.trim().is_empty() { "(none)" } else { reason }
}

/// One page, newest first, and where the next one starts. `None`: this Synapse has no such list.
async fn fetch_page(
    state: &SharedState,
    list: SynapseList,
    from: i64,
) -> Result<Option<(Vec<SynapseReport>, Option<i64>)>, MMError> {
    let name = match list {
        SynapseList::Messages => "event_reports",
        SynapseList::People => "user_reports",
    };
    let config = state.config();
    let base = config.matrix.homeserver_url.trim_end_matches('/');
    let failed = |why: String| MMError::Homeserver(format!("{name}: {why}"));
    let answer = mm_core::http::shared()
        .get(format!("{base}/_synapse/admin/v1/{name}?dir=b&limit={SYNAPSE_PAGE}&from={from}"))
        .bearer_auth(&config.matrix.synapse_admin_token)
        .send_timed(mm_core::http::DEP_SYNAPSE)
        .await
        .map_err(|e| failed(e.to_string()))?;
    let status = answer.status();
    if list == SynapseList::People && status == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !status.is_success() {
        return Err(failed(format!("Synapse answered {status}")));
    }
    let mut page: Value = answer.json().await.map_err(|e| failed(e.to_string()))?;
    let reports = page.get_mut(name).map(Value::take).unwrap_or_default();
    let reports = serde_json::from_value(reports).map_err(|e| failed(e.to_string()))?;
    Ok(Some((reports, page["next_token"].as_i64())))
}

// ---- Matrix's own calls ----------------------------------------------------

/// Matrix's calls to report a channel and a person, under `/_matrix/client/v3`.
pub fn matrix_routes(state: SharedState) -> Router {
    Router::new()
        .route("/rooms/{room_id}/report", post(report_room))
        .route("/users/{user_id}/report", post(report_person))
        .with_state(state)
}

/// Is this the address of one of [`matrix_routes`]? Matrix apps in a browser call it from any site.
pub fn is_matrix_report(path: &str) -> bool {
    path.strip_prefix("/_matrix/client/v3/").is_some_and(|rest| {
        (rest.starts_with("rooms/") || rest.starts_with("users/")) && rest.ends_with("/report")
    })
}

/// A refusal in the words of Matrix.
struct Refusal(StatusCode, Value);

impl Refusal {
    fn new(status: StatusCode, code: &str, why: &str) -> Self {
        Self(status, json!({ "errcode": code, "error": why }))
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        (self.0, Json(self.1)).into_response()
    }
}

async fn report_room(
    State(state): State<SharedState>,
    Path(room): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, Refusal> {
    take_matrix_report(&state, "room", &room, &headers, &body).await
}

async fn report_person(
    State(state): State<SharedState>,
    Path(person): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, Refusal> {
    take_matrix_report(&state, "user", &person, &headers, &body).await
}

/// Like Synapse, it does not say whether the channel or the person exists.
async fn take_matrix_report(
    state: &SharedState,
    kind: &str,
    target: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<Json<Value>, Refusal> {
    let bad = |code: &str, why: &str| Refusal::new(StatusCode::BAD_REQUEST, code, why);
    let reporter = who_reports(state, headers).await?;
    let body: Value =
        serde_json::from_slice(body).map_err(|_| bad("M_NOT_JSON", "Content not JSON."))?;
    let reason =
        body["reason"].as_str().ok_or_else(|| bad("M_BAD_JSON", "'reason' must be a string"))?;
    if reason.chars().count() > MAX_REASON {
        return Err(bad("M_BAD_JSON", "Reason must be less than 1000 characters"));
    }
    if !is_id(kind, target) {
        return Err(bad("M_INVALID_PARAM", "This is not the id of a room or a user"));
    }
    state.moderation_report_limiter.allow(&reporter).map_err(|wait| {
        let mut refusal =
            Refusal::new(StatusCode::TOO_MANY_REQUESTS, "M_LIMIT_EXCEEDED", "Too many reports");
        refusal.1["retry_after_ms"] = wait.into();
        refusal
    })?;
    keep(state, "matrix", kind, target, &reporter, reason, None).await.map_err(|e| {
        tracing::error!(error = %e, kind, "moderation: a report was not kept");
        Refusal::new(StatusCode::INTERNAL_SERVER_ERROR, "M_UNKNOWN", "Internal server error")
    })?;
    Ok(Json(json!({})))
}

/// The owner of the Matrix token. Apps sign people out when they hear that their token is
/// unknown, so a refusal of the homeserver is passed on as it is, and when the homeserver cannot
/// say, neither does this server.
async fn who_reports(state: &SharedState, headers: &HeaderMap) -> Result<String, Refusal> {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok()?.strip_prefix("Bearer "))
        .filter(|token| !token.is_empty())
        // `deploy/lib/smoke.sh` knows by these words that the call arrives here.
        .ok_or_else(|| {
            Refusal::new(StatusCode::UNAUTHORIZED, "M_MISSING_TOKEN", "Sign in to report to MatrixMedia")
        })?;
    let config = state.config();
    let base = config.matrix.homeserver_url.trim_end_matches('/');
    let cannot_say = || {
        Refusal::new(StatusCode::SERVICE_UNAVAILABLE, "M_UNKNOWN", "The homeserver does not answer")
    };
    let answer = mm_core::http::shared()
        .get(format!("{base}/_matrix/client/v3/account/whoami"))
        .bearer_auth(token)
        .timeout(ANSWER_WITHIN)
        .send_timed(mm_core::http::DEP_SYNAPSE)
        .await
        .map_err(|_| cannot_say())?;
    let status = answer.status();
    let who: Value = answer.json().await.map_err(|_| cannot_say())?;
    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) && who["errcode"].is_string() {
        return Err(Refusal(status, who));
    }
    if who["is_guest"] == true {
        return Err(Refusal::new(
            StatusCode::FORBIDDEN,
            "M_GUEST_ACCESS_FORBIDDEN",
            "Guest access not allowed",
        ));
    }
    who["user_id"]
        .as_str()
        .filter(|_| status.is_success())
        .map(str::to_owned)
        .ok_or_else(cannot_say)
}

/// Can `id` be what it is said to be? Other servers name rooms and people in ways of their own,
/// and nobody should get out of being reported by an odd name. Our own ids are plain.
pub(crate) fn is_id(kind: &str, id: &str) -> bool {
    let named = |start: char| {
        id.strip_prefix(start).is_some_and(|rest| !rest.is_empty())
            && !id.contains(|c: char| c.is_whitespace() || c.is_control())
    };
    id.len() <= MAX_ID
        && match kind {
            "room" => named('!'),
            "user" => named('@'),
            _ => {
                !id.is_empty()
                    && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            }
        }
}

/// Keeps a report that somebody sent to this server.
pub(crate) async fn keep(
    state: &SharedState,
    source: &str,
    kind: &str,
    target: &str,
    reporter: &str,
    reason: &str,
    details: Option<&str>,
) -> Result<Option<uuid::Uuid>, MMError> {
    moderation_db::insert_report(
        &state.db_pool,
        &NewReport {
            source,
            target_type: kind,
            target_id: target,
            room_id: (kind == "room").then_some(target),
            reported_user_id: (kind == "user").then_some(target),
            reporter_id: Some(reporter),
            reason: reason_or_none(reason),
            details,
            in_synapse: None,
        },
    )
    .await
    .map_err(db)
}

// ---- Telling somebody ------------------------------------------------------

/// One message about all new reports into `matrix.alert_matrix_room`. They count as told when the
/// homeserver has taken it; without a room they wait for one.
async fn tell(state: &SharedState) -> Result<(), MMError> {
    let config = state.config();
    let Some(room) = config.matrix.alert_matrix_room.as_deref().filter(|room| !room.is_empty())
    else {
        return Ok(());
    };
    let mut tx = state.db_pool.begin().await.map_err(db)?;
    let new = moderation_db::take_untold(&mut tx).await.map_err(db)?;
    if !new.is_empty() {
        let text = words(&new, config.server.public_url.as_deref());
        crate::internal::post_to_matrix_room(&config, room, &text)
            .await
            .map_err(MMError::Homeserver)?;
    }
    tx.commit().await.map_err(db)
}

/// An id as it may stand in a message of the bot. Whoever reports chooses it, and apps make links
/// of what looks like one.
fn shown(id: &str) -> &str {
    let plain = id.chars().all(|c| c.is_ascii_graphic() && c != '/');
    if plain { id } else { "with an unusual name, see the page" }
}

/// What was reported and where to look. Who reported, and their words, stay on the page.
fn words(new: &[Untold], public_url: Option<&str>) -> String {
    let count = |n: usize| if n == 1 { "1 new report".to_owned() } else { format!("{n} new reports") };
    let urgent = new.iter().filter(|r| r.child_safety).count();
    let mut lines = vec![match urgent {
        0 => count(new.len()),
        _ => format!("CHILD SAFETY: {}, {urgent} about the safety of a child", count(new.len())),
    }];
    lines.extend(new.iter().take(NAMED_AT_ONCE).map(|r| {
        let mark = if r.child_safety { "CHILD SAFETY: " } else { "" };
        let id = shown(&r.target_id);
        let what = match r.target_type.as_str() {
            "event" => format!(
                "message of {} in {} ({id})",
                r.reported_user_id.as_deref().map_or("somebody", shown),
                r.room_id.as_deref().map_or("a channel", shown),
            ),
            "room" => format!("channel {id}"),
            "user" => format!("person {id}"),
            "stream" => format!("broadcast {id}"),
            kind => format!("{kind} {id}"),
        };
        format!("- {mark}{what}")
    }));
    if new.len() > NAMED_AT_ONCE {
        lines.push(format!("- and {} more", new.len() - NAMED_AT_ONCE));
    }
    lines.push(match public_url {
        Some(url) => format!("{}/_mm/dashboard/moderation", url.trim_end_matches('/')),
        None => "See Moderation in the Operator Console.".to_owned(),
    });
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_is_one_word_of_its_kind() {
        assert!(is_id("room", "!abc:example.org"));
        assert!(is_id("room", "!31hneApxJ_1o-63DmFrpeqnkFfWppnzWso1JvH3ogLM"), "room version 12");
        assert!(is_id("user", "@ana:example.org"));
        assert!(is_id("stream", "9a1f"));
        assert!(is_id("user", "@a/б:elsewhere.example"), "odd, but it can be reported");
        for (kind, id) in [
            ("room", "!"),
            ("room", "@ana:hs"),
            ("user", "ana"),
            ("user", "@a\nb:hs"),
            ("stream", ""),
            ("stream", "https://evil.example"),
            ("recording", "a.b"),
        ] {
            assert!(!is_id(kind, id), "{kind} {id:?}");
        }
        assert!(!is_id("user", &format!("@{}", "a".repeat(255))));
    }

    #[test]
    fn only_the_two_calls_are_open_to_every_site() {
        assert!(is_matrix_report("/_matrix/client/v3/rooms/%21a%3Ahs/report"));
        assert!(is_matrix_report("/_matrix/client/v3/users/%40a%3Ahs/report"));
        for path in [
            "/_mm/client/v1/moderation/report",
            "/_matrix/app/v1/transactions/report",
            "/_matrix/client/v3/rooms/%21a%3Ahs/report/%24event",
        ] {
            assert!(!is_matrix_report(path), "{path}");
        }
    }

    fn report(target_type: &str, target_id: &str) -> Untold {
        Untold {
            target_type: target_type.into(),
            target_id: target_id.into(),
            room_id: None,
            reported_user_id: None,
            child_safety: false,
        }
    }

    #[test]
    fn the_message_names_what_was_reported_and_where_to_look() {
        let one = [report("recording", "r1")];
        assert_eq!(
            words(&one, Some("https://mm.example/")),
            "1 new report\n- recording r1\nhttps://mm.example/_mm/dashboard/moderation"
        );
        let many: Vec<_> = (0..12).map(|n| report("stream", &n.to_string())).collect();
        let text = words(&many, None);
        assert!(text.starts_with("12 new reports\n- broadcast 0\n"), "{text}");
        assert!(text.contains("\n- and 2 more\n"), "{text}");
    }

    #[test]
    fn nobody_makes_the_bot_post_a_link() {
        for id in ["@https://evil.example/:hs", "@www.evil.example/x:hs", "@\u{202e}ana:hs"] {
            let text = words(&[report("user", id)], None);
            assert!(text.contains("- person with an unusual name, see the page\n"), "{text}");
            assert!(!text.contains("evil"), "{text}");
        }
    }
}
