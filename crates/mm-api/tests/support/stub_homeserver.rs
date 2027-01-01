//! A recording stub homeserver for the Matrix-write tests.
//!
//! It answers the calls mm-core makes on the start, resume and end paths
//! (state PUTs, timeline sends, the bot-invite sequence, power levels and
//! the create event (by default a v10 room a person created, so no
//! privileged creators), account data, room creation) and records every
//! request with its path, query and body, plus the event id it handed back,
//! so a test can tell which write a stored id belongs to.

#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

#[path = "stub_chat.rs"]
pub mod chat;

#[derive(Debug, Clone)]
pub struct Recorded {
    pub method: String,
    pub path: String,
    pub query: String,
    pub body: Value,
    /// The event id this stub answered with, when it answered with one.
    pub event_id: Option<String>,
}

impl Recorded {
    /// For `PUT .../state/{type}/{state_key}`: `(type, state_key)`.
    pub fn state_target(&self) -> Option<(String, String)> {
        if self.method != "PUT" {
            return None;
        }
        let rest = self.path.split("/state/").nth(1)?;
        let mut parts = rest.splitn(2, '/');
        let t = parts.next()?.to_string();
        let key = parts.next().unwrap_or("").to_string();
        Some((t, key))
    }

    /// For `PUT .../send/{type}/{txn}`: the event type.
    pub fn send_type(&self) -> Option<String> {
        if self.method != "PUT" {
            return None;
        }
        let rest = self.path.split("/send/").nth(1)?;
        rest.split('/').next().map(str::to_string)
    }

    /// The `user_id` the appservice impersonated (the event's sender).
    pub fn as_user(&self) -> Option<String> {
        self.query.split('&').find_map(|kv| {
            kv.strip_prefix("user_id=")
                .map(|v| urlencoding::decode(v).unwrap().into_owned())
        })
    }
}

/// The bot at the door of the rooms, as Synapse 1.163 lets it in (measured): outside a room it
/// can read and write nothing there, and only so many invitations of it count.
struct Doors {
    bot: String,
    inside: HashSet<String>,
    invited: HashSet<String>,
    public: HashSet<String>,
    invites_left: usize,
    retry_after_ms: u64,
}

impl Doors {
    /// The answer, where the bot's place decides it. An invitation counts also when it is
    /// needless; one that is refused by the limit does not count.
    fn answer(&mut self, rec: &Recorded) -> Option<(StatusCode, Value)> {
        let forbidden = |error: String| {
            Some((StatusCode::FORBIDDEN, json!({ "errcode": "M_FORBIDDEN", "error": error })))
        };
        let (room, rest) = rec.path.split("/rooms/").nth(1)?.split_once('/')?;
        let inside = self.inside.contains(room);
        if rec.method == "POST" && rest == "invite" && rec.body["user_id"] == self.bot.as_str() {
            if self.invites_left == 0 {
                return Some((
                    StatusCode::TOO_MANY_REQUESTS,
                    json!({
                        "errcode": "M_LIMIT_EXCEEDED",
                        "error": "Too Many Requests",
                        "retry_after_ms": self.retry_after_ms,
                    }),
                ));
            }
            self.invites_left -= 1;
            if inside {
                return forbidden(format!("{} is already in the room.", self.bot));
            }
            self.invited.insert(room.to_string());
            return Some((StatusCode::OK, json!({})));
        }
        if rec.as_user().as_deref() != Some(self.bot.as_str()) {
            return None;
        }
        if rest == "join" {
            if !inside && !self.invited.contains(room) && !self.public.contains(room) {
                return forbidden("You are not invited to this room.".into());
            }
            self.inside.insert(room.to_string());
            return Some((StatusCode::OK, json!({ "room_id": room })));
        }
        if !inside {
            return forbidden(format!(
                "User {} not in room {room}, and room previews are disabled",
                self.bot
            ));
        }
        (rest == format!("state/m.room.member/{}", self.bot))
            .then(|| (StatusCode::OK, json!({ "membership": "join" })))
    }
}

#[derive(Default)]
pub struct StubHomeserver {
    records: Mutex<Vec<Recorded>>,
    counter: AtomicUsize,
    /// Numbers the room ids `createRoom` answers with (kept apart from `counter`,
    /// so event ids number the same as before rooms could be created).
    rooms_created: AtomicUsize,
    /// Paths containing any of these substrings answer 500 (`fail_always`) …
    fail_always: Mutex<Vec<String>>,
    /// … or 500 the first `n` times (`fail_times`).
    fail_times: Mutex<HashMap<String, usize>>,
    /// `GET` answers by path suffix (account data, power levels, state).
    get_answers: Mutex<Vec<(String, StatusCode, Value)>>,
    /// Files by path suffix, with the type they are sent as.
    files: Mutex<Vec<(String, String, Vec<u8>)>>,
    /// `POST` answers by path suffix; the first match wins over the defaults.
    post_answers: Mutex<Vec<(String, StatusCode, Value)>>,
    /// Requests whose path contains the text wait until the sender says `true` (`hold`).
    held: Mutex<Vec<(String, tokio::sync::watch::Receiver<bool>)>>,
    /// `None`: the bot is in every room (`close_doors`).
    doors: Mutex<Option<Doors>>,
    /// The reports in Synapse's admin lists (`event_reports`, `user_reports`), oldest first. A
    /// list that is not here is not known, as in an older Synapse.
    report_lists: Mutex<HashMap<String, Vec<Value>>>,
    /// Channels with messages and files (`open_chat`).
    chat: Mutex<Option<chat::Chat>>,
}

impl StubHomeserver {
    pub fn recorded(&self) -> Vec<Recorded> {
        self.records.lock().unwrap().clone()
    }

    /// Every state PUT for `event_type`, in order.
    pub fn state_puts(&self, event_type: &str) -> Vec<Recorded> {
        self.recorded()
            .into_iter()
            .filter(|r| r.state_target().is_some_and(|(t, _)| t == event_type))
            .collect()
    }

    /// Every timeline send of `event_type`, in order.
    pub fn sends(&self, event_type: &str) -> Vec<Recorded> {
        self.recorded()
            .into_iter()
            .filter(|r| r.send_type().as_deref() == Some(event_type))
            .collect()
    }

    /// Every Matrix write (state PUT or timeline send), in order.
    pub fn writes(&self) -> Vec<Recorded> {
        self.recorded()
            .into_iter()
            .filter(|r| r.state_target().is_some() || r.send_type().is_some())
            .collect()
    }

    pub fn fail_always(&self, path_part: &str) {
        self.fail_always.lock().unwrap().push(path_part.to_string());
    }

    pub fn fail_times(&self, path_part: &str, n: usize) {
        self.fail_times
            .lock()
            .unwrap()
            .insert(path_part.to_string(), n);
    }

    /// Answer `GET` requests whose path ends with `suffix`.
    pub fn answer_get(&self, suffix: &str, status: StatusCode, body: Value) {
        self.get_answers
            .lock()
            .unwrap()
            .push((suffix.to_string(), status, body));
    }

    /// Answer `GET` requests whose path ends with `suffix` with a file.
    pub fn answer_file(&self, suffix: &str, content_type: &str, bytes: &[u8]) {
        self.files.lock().unwrap().push((suffix.into(), content_type.into(), bytes.into()));
    }

    /// Answer `POST` requests whose path ends with `suffix`.
    pub fn answer_post(&self, suffix: &str, status: StatusCode, body: Value) {
        self.post_answers
            .lock()
            .unwrap()
            .push((suffix.to_string(), status, body));
    }

    /// Requests whose path contains `path_part` are recorded, and answered when the returned
    /// sender sends `true`.
    pub fn hold(&self, path_part: &str) -> tokio::sync::watch::Sender<bool> {
        let (release, held) = tokio::sync::watch::channel(false);
        self.held.lock().unwrap().push((path_part.to_string(), held));
        release
    }

    /// From now on `bot` is in no room, and `invites_left` more invitations of it are taken. The
    /// next ones are refused with `retry_after_ms`.
    pub fn close_doors(&self, bot: &str, invites_left: usize, retry_after_ms: u64) {
        *self.doors.lock().unwrap() = Some(Doors {
            bot: bot.to_string(),
            inside: HashSet::new(),
            invited: HashSet::new(),
            public: HashSet::new(),
            invites_left,
            retry_after_ms,
        });
    }

    /// From now on there are channels with messages and files, empty at first.
    pub fn open_chat(&self, bot: &str) {
        *self.chat.lock().unwrap() = Some(chat::Chat::new(bot));
    }

    pub fn with_chat<T>(&self, f: impl FnOnce(&mut chat::Chat) -> T) -> T {
        f(self.chat.lock().unwrap().as_mut().expect("open_chat was called"))
    }

    /// Adds to Synapse's admin list `list`, which exists from now on.
    pub fn add_reports(&self, list: &str, reports: impl IntoIterator<Item = Value>) {
        self.report_lists.lock().unwrap().entry(list.to_string()).or_default().extend(reports);
    }

    /// A page of an admin list as Synapse 1.163 cuts it: `from` is a place in the list, not an
    /// id, and the newest come first unless `dir=f`.
    fn report_page(&self, rec: &Recorded) -> Option<Value> {
        let list = rec.path.strip_prefix("/_synapse/admin/v1/")?;
        let mut reports = self.report_lists.lock().unwrap().get(list)?.clone();
        let asked = |name: &str| {
            rec.query.split('&').find_map(|kv| kv.strip_prefix(&format!("{name}=")).map(str::to_owned))
        };
        let number = |name: &str, default| asked(name).map_or(default, |n| n.parse().unwrap());
        let (from, limit): (usize, usize) = (number("from", 0), number("limit", 100));
        if asked("dir").as_deref() != Some("f") {
            reports.reverse();
        }
        let total = reports.len();
        let page: Vec<Value> = reports.into_iter().skip(from).take(limit).collect();
        let mut answer = json!({ "total": total });
        if from + limit < total {
            answer["next_token"] = json!(from + page.len());
        }
        answer[list] = page.into();
        Some(answer)
    }

    fn with_doors<T>(&self, f: impl FnOnce(&mut Doors) -> T) -> T {
        f(self.doors.lock().unwrap().as_mut().expect("close_doors was called"))
    }

    pub fn take_invites(&self, count: usize) {
        self.with_doors(|d| d.invites_left = count);
    }

    pub fn put_bot_into(&self, room: &str) {
        self.with_doors(|d| d.inside.insert(room.to_string()));
    }

    pub fn make_public(&self, room: &str) {
        self.with_doors(|d| d.public.insert(room.to_string()));
    }

    /// The invitations sent into `room`, taken or refused.
    pub fn invites_into(&self, room: &str) -> usize {
        self.recorded().iter().filter(|r| r.path.ends_with(&format!("{room}/invite"))).count()
    }

    fn should_fail(&self, path: &str) -> bool {
        if self
            .fail_always
            .lock()
            .unwrap()
            .iter()
            .any(|p| path.contains(p.as_str()))
        {
            return true;
        }
        let mut times = self.fail_times.lock().unwrap();
        for (part, left) in times.iter_mut() {
            if path.contains(part.as_str()) && *left > 0 {
                *left -= 1;
                return true;
            }
        }
        false
    }
}

async fn handle(State(stub): State<Arc<StubHomeserver>>, req: Request<Body>) -> Response {
    let method = req.method().to_string();
    // Decoded, so a test can match a room id however the caller encoded it.
    let path = urlencoding::decode(req.uri().path())
        .map(|p| p.into_owned())
        .unwrap_or_else(|_| req.uri().path().to_string());
    let query = req.uri().query().unwrap_or("").to_string();
    let bytes = axum::body::to_bytes(req.into_body(), 1_000_000)
        .await
        .unwrap_or_default();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);

    let mut rec = Recorded {
        method: method.clone(),
        path: path.clone(),
        query,
        body,
        event_id: None,
    };

    // Failures apply to every PUT, and to the two POSTs a test needs refused
    // (room creation and invites); other POSTs always succeed.
    let can_fail = method == "PUT"
        || (method == "POST" && (path.ends_with("/createRoom") || path.ends_with("/invite")));
    let response = if can_fail && stub.should_fail(&path) {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({ "errcode": "M_UNKNOWN", "error": "stub failure" })),
        )
            .into_response()
    } else if let Some((status, body)) =
        stub.doors.lock().unwrap().as_mut().and_then(|doors| doors.answer(&rec))
    {
        (status, axum::Json(body)).into_response()
    } else if let Some((status, body)) =
        stub.chat.lock().unwrap().as_mut().and_then(|chat| chat.answer(&rec))
    {
        (status, axum::Json(body)).into_response()
    } else if method == "POST"
        && path.contains("/_synapse/admin/v1/users/")
        && path.ends_with("/login")
    {
        axum::Json(json!({ "access_token": "syn_user_tok" })).into_response()
    } else if let Some((_, status, body)) = (method == "POST")
        .then(|| {
            stub.post_answers
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find(|(suffix, _, _)| path.ends_with(suffix.as_str()))
                .cloned()
        })
        .flatten()
    {
        (status, axum::Json(body)).into_response()
    } else if method == "POST" && path.ends_with("/publicRooms") {
        axum::Json(json!({ "chunk": [] })).into_response()
    } else if method == "POST" && path.ends_with("/createRoom") {
        let n = stub.rooms_created.fetch_add(1, Ordering::SeqCst);
        axum::Json(json!({ "room_id": format!("!room-{n}:stub.example.org") })).into_response()
    } else if method == "POST" && path.ends_with("/invite") {
        axum::Json(json!({})).into_response()
    } else if method == "POST" && path.contains("/join") {
        axum::Json(json!({ "room_id": "!stub:room" })).into_response()
    } else if let Some((_, content_type, bytes)) = (method == "GET")
        .then(|| stub.files.lock().unwrap().iter().rev().find(|(s, _, _)| path.ends_with(s.as_str())).cloned())
        .flatten()
    {
        ([(axum::http::header::CONTENT_TYPE, content_type)], bytes).into_response()
    } else if let Some(page) = (method == "GET").then(|| stub.report_page(&rec)).flatten() {
        axum::Json(page).into_response()
    } else if method == "GET" {
        let answer = stub
            .get_answers
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(suffix, _, _)| path.ends_with(suffix.as_str()))
            .cloned();
        match answer {
            Some((_, status, body)) => (status, axum::Json(body)).into_response(),
            None if path.contains("/state/m.room.power_levels") => {
                axum::Json(json!({ "users": {} })).into_response()
            }
            None if path.contains("/state/m.room.create") => axum::Json(json!({
                "type": "m.room.create",
                "state_key": "",
                "sender": "@creator:stub.example.org",
                "content": { "room_version": "10" }
            }))
            .into_response(),
            None => (
                StatusCode::NOT_FOUND,
                axum::Json(json!({ "errcode": "M_NOT_FOUND", "error": "not found" })),
            )
                .into_response(),
        }
    } else if method == "PUT" && (path.contains("/state/") || path.contains("/send/")) {
        let n = stub.counter.fetch_add(1, Ordering::SeqCst);
        let kind = if path.contains("/state/") {
            "state"
        } else {
            "send"
        };
        let id = format!("${kind}-{n}:stub");
        rec.event_id = Some(id.clone());
        axum::Json(json!({ "event_id": id })).into_response()
    } else {
        axum::Json(json!({})).into_response()
    };

    stub.records.lock().unwrap().push(rec);
    let held = stub.held.lock().unwrap().iter().find(|(p, _)| path.contains(p.as_str())).cloned();
    if let Some((_, mut held)) = held {
        let _ = held.wait_for(|released| *released).await;
    }
    response
}

/// Start a stub on an ephemeral port; returns it and its base URL.
pub async fn spawn() -> (Arc<StubHomeserver>, String) {
    let stub = Arc::new(StubHomeserver::default());
    let app = axum::Router::new()
        .fallback(handle)
        .with_state(stub.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub");
    let addr = listener.local_addr().expect("stub addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (stub, format!("http://{addr}"))
}
