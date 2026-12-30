//! A stand-in mm-switch, the recording half of it, that keeps files and recorders the way the
//! real one does. `today` answers like the build before the recording id was checked: it goes
//! on with whatever recorder there is, and closes whatever recorder there is.
//!
//! One switch, any number of sources: every source has a recorder of its own.

#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use mm_core::switch_client::SwitchClient;
use serde_json::{Value, json};
use sqlx::PgPool;

#[derive(Clone, Debug, PartialEq)]
pub struct Recorder {
    pub id: String,
    /// `recording`, `paused`, `failed` or `finished`.
    pub state: &'static str,
}

impl Recorder {
    fn open(&self) -> bool {
        matches!(self.state, "recording" | "paused")
    }
}

#[derive(Default)]
pub struct Switch {
    pub today: bool,
    /// The build before that: no `recorder` in the source list.
    pub very_old: bool,
    pub files: HashSet<String>,
    pub recorders: HashMap<String, Recorder>,
    /// Sources that are not there (any other id is).
    pub gone: HashSet<String>,
    /// Sources whose video cannot be recorded.
    pub not_recordable: HashSet<String>,
    /// Sources whose encoder sends B-frames.
    pub b_frames: HashSet<String>,
    /// Sources whose publisher is an encoder.
    pub whip: HashSet<String>,
    /// The codec of a source's video, where it is known.
    pub codec: HashMap<String, &'static str>,
    /// Sources that are held.
    pub held: HashSet<String>,
    /// The sources `GET /api/sources` lists.
    pub listed: Vec<String>,
    /// Recordings whose files are being deleted.
    pub deleting: HashSet<String>,
    /// Nothing can be written: a start answers 500.
    pub disk_full: bool,
    /// Every new recorder gives up right after the answer.
    pub gives_up: bool,
    /// How long a finalise takes, after the recorder is gone.
    pub slow_finalise: Duration,
    /// Started right after the next finalise.
    pub after_finalise: Option<Recorder>,
    /// A finalise finds no recorder, whatever the source list says.
    pub finalise_finds_nothing: bool,
    /// The next finalise is done, and its answer is lost.
    pub lose_finalise: bool,
    /// The next start is done, and its answer breaks off.
    pub lose_start: bool,
    /// The next pause is done, and its answer is lost.
    pub lose_pause: bool,
    /// Put there right after the next source list.
    pub after_list: Option<(String, Recorder)>,
    /// No request gets a usable answer.
    pub down: bool,
    /// How long a start takes, after the recorder is there.
    pub slow_start: Duration,
    /// Run once, before a start is answered with 200.
    pub on_start: Option<(PgPool, String)>,
    /// Run once, before a pause is answered.
    pub on_pause: Option<(PgPool, String)>,
    /// What every start of a recording and `POST /api/sources/{id}/captions` said about live
    /// captions, in order.
    pub captions: Vec<bool>,
    /// The answer about every MP4; `pending` when empty.
    pub mp4: &'static str,
    /// Every request that changes something, in order, plus `list`.
    pub calls: Vec<String>,
}

pub type Shared = Arc<Mutex<Switch>>;

/// Start one, and a client for it.
pub async fn spawn(today: bool) -> (Shared, Arc<SwitchClient>) {
    let switch = Shared::default();
    switch.lock().unwrap().today = today;
    let app = axum::Router::new()
        .route("/api/sources", get(list))
        .route("/api/sources/{id}/record", post(record).delete(pause))
        .route("/api/sources/{id}/record/finalise", post(finalise))
        .route("/api/sources/{id}", delete(remove_source))
        .route("/api/recordings/{id}", delete(delete_recording))
        .route("/api/sources/{id}/captions", post(captions))
        .route("/api/recordings/{id}/mp4", get(mp4))
        .with_state(switch.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (switch, Arc::new(SwitchClient::new(&url)))
}

impl Switch {
    pub fn recorder(&self, source: &str) -> Option<Recorder> {
        self.recorders.get(source).cloned()
    }

    /// What a restart leaves: the files.
    pub fn restart(&mut self) {
        self.recorders.clear();
    }

    pub fn starts(&self) -> Vec<String> {
        self.calls.iter().filter_map(|c| c.strip_prefix("start ").map(str::to_owned)).collect()
    }

    pub fn finalised(&self) -> Vec<String> {
        self.calls.iter().filter_map(|c| c.strip_prefix("finalise ").map(str::to_owned)).collect()
    }

    fn answer(&self, source: &str, rec: &Recorder) -> Response {
        let mut body = json!({
            "id": source,
            "state": rec.state,
            "path": format!("/data/recordings/{}.webm", rec.id),
        });
        if !self.today {
            body["recording_id"] = json!(rec.id);
            if let Some(codec) = self.codec.get(source) {
                body["video_codec"] = json!(codec);
            }
        }
        Json(body).into_response()
    }
}

fn refused(status: StatusCode, error: &str, recording: Option<&str>) -> Response {
    let body = match recording {
        Some(id) => json!({ "error": error, "recording_id": id }),
        None => json!({ "error": error }),
    };
    // As Go's http.Error writes it: plain text with a line end.
    (status, format!("{body}\n")).into_response()
}

fn down() -> Response {
    (StatusCode::BAD_GATEWAY, "nobody is there").into_response()
}

async fn record(State(shared): State<Shared>, Path(source): Path<String>, body: Json<Value>) -> Response {
    let (answer, on_start, wait) = 'answer: {
        let mut s = shared.lock().unwrap();
        if s.down {
            return down();
        }
        let asked = body["recording_id"].as_str().unwrap_or_default().to_owned();
        s.calls.push(format!("start {asked}"));
        s.captions.extend(body["captions"].as_bool());
        if let Some(mut rec) = s.recorder(&source) {
            if s.today {
                if rec.state == "paused" {
                    rec.state = "recording";
                    s.recorders.insert(source.clone(), rec.clone());
                }
                break 'answer (s.answer(&source, &rec), s.on_start.take(), Duration::ZERO);
            }
            let another = !asked.is_empty() && asked != rec.id;
            if rec.open() {
                if another {
                    return refused(StatusCode::CONFLICT, "recording_id_mismatch", Some(&rec.id));
                }
                rec.state = "recording";
                s.recorders.insert(source.clone(), rec.clone());
                break 'answer (s.answer(&source, &rec), s.on_start.take(), Duration::ZERO);
            }
            s.recorders.remove(&source);
            if !another {
                let error = if rec.state == "failed" { "recording_failed" } else { "recording_exists" };
                return refused(StatusCode::CONFLICT, error, Some(&rec.id));
            }
        }
        if s.gone.contains(&source) {
            return (StatusCode::NOT_FOUND, "source not found\n").into_response();
        }
        if s.deleting.contains(&asked) {
            return refused(StatusCode::CONFLICT, "recording_in_use", None);
        }
        if s.b_frames.contains(&source) {
            return refused(StatusCode::UNPROCESSABLE_ENTITY, "b_frames", None);
        }
        if s.not_recordable.contains(&source) {
            return refused(StatusCode::UNPROCESSABLE_ENTITY, "unsupported_codec", None);
        }
        if s.files.contains(&asked) {
            return refused(StatusCode::CONFLICT, "recording_exists", None);
        }
        if s.disk_full {
            return refused(StatusCode::INTERNAL_SERVER_ERROR, "could not create the recording", None);
        }
        s.files.insert(asked.clone());
        let mut rec = Recorder { id: asked, state: "recording" };
        let answer = s.answer(&source, &rec);
        if s.gives_up {
            rec.state = "failed";
        }
        s.recorders.insert(source, rec);
        (answer, s.on_start.take(), s.slow_start)
    };
    run(on_start).await;
    tokio::time::sleep(wait).await;
    match std::mem::take(&mut shared.lock().unwrap().lose_start) {
        true => {
            let broken = futures::stream::iter([Err::<&str, _>(std::io::Error::other("gone"))]);
            axum::body::Body::from_stream(broken).into_response()
        }
        false => answer,
    }
}

async fn pause(State(shared): State<Shared>, Path(source): Path<String>) -> Response {
    let (answer, on_pause) = {
        let mut s = shared.lock().unwrap();
        if s.down {
            return down();
        }
        s.calls.push(format!("pause {source}"));
        let answer = match s.recorders.get_mut(&source) {
            None => (StatusCode::NOT_FOUND, "no active recording\n").into_response(),
            Some(rec) => {
                if rec.state == "recording" {
                    rec.state = "paused";
                }
                Json(json!({ "id": source, "state": rec.state })).into_response()
            }
        };
        (answer, s.on_pause.take())
    };
    run(on_pause).await;
    match std::mem::take(&mut shared.lock().unwrap().lose_pause) {
        true => down(),
        false => answer,
    }
}

async fn run(sql: Option<(PgPool, String)>) {
    if let Some((pool, sql)) = sql {
        sqlx::raw_sql(&sql).execute(&pool).await.expect("SQL of the test");
    }
}

async fn finalise(State(shared): State<Shared>, Path(source): Path<String>, body: String) -> Response {
    let wait = shared.lock().unwrap().slow_finalise;
    let answer = finalise_now(&shared, source, body);
    tokio::time::sleep(wait).await;
    match std::mem::take(&mut shared.lock().unwrap().lose_finalise) {
        true => down(),
        false => answer,
    }
}

fn finalise_now(shared: &Shared, source: String, body: String) -> Response {
    let mut s = shared.lock().unwrap();
    if s.down {
        return down();
    }
    let body: Value = serde_json::from_str(&body).unwrap_or_default();
    let asked = body["recording_id"].as_str().unwrap_or_default().to_owned();
    s.calls.push(format!("finalise {}", if asked.is_empty() { "whatever runs" } else { &asked }));
    let nothing = (StatusCode::NOT_FOUND, "no active recording\n").into_response();
    let Some(mut rec) = s.recorder(&source).filter(|_| !s.finalise_finds_nothing) else {
        return nothing;
    };
    if !s.today && !asked.is_empty() && asked != rec.id {
        return match rec.open() {
            true => refused(StatusCode::CONFLICT, "recording_id_mismatch", Some(&rec.id)),
            false => nothing,
        };
    }
    s.recorders.remove(&source);
    if rec.open() {
        rec.state = "finished";
    }
    let answer = s.answer(&source, &rec);
    if let Some(next) = s.after_finalise.take() {
        s.recorders.insert(source, next);
    }
    answer
}

async fn remove_source(State(shared): State<Shared>, Path(source): Path<String>) -> Response {
    let mut s = shared.lock().unwrap();
    s.calls.push(format!("remove {source}"));
    // The recorder of a removed source is closed; the build before that left it as it was.
    if !s.today && let Some(rec) = s.recorders.get_mut(&source) && rec.open() {
        rec.state = "finished";
    }
    s.gone.insert(source);
    Json(json!({ "ok": "true" })).into_response()
}

async fn captions(State(shared): State<Shared>, body: Json<Value>) -> Response {
    shared.lock().unwrap().captions.extend(body["on"].as_bool());
    Json(json!({ "ok": "true" })).into_response()
}

async fn mp4(State(shared): State<Shared>) -> Response {
    let status = shared.lock().unwrap().mp4;
    Json(json!({ "status": if status.is_empty() { "pending" } else { status } })).into_response()
}

async fn delete_recording(State(shared): State<Shared>, Path(id): Path<String>) -> Response {
    let mut s = shared.lock().unwrap();
    if s.down {
        return down();
    }
    s.calls.push(format!("delete {id}"));
    if s.recorders.values().any(|r| r.id == id && r.open()) {
        return refused(StatusCode::CONFLICT, "recording_in_use", None);
    }
    let deleted = usize::from(s.files.remove(&id));
    Json(json!({ "id": id, "deleted": deleted })).into_response()
}

async fn list(State(shared): State<Shared>) -> Response {
    let mut s = shared.lock().unwrap();
    s.calls.push("list".into());
    if s.down {
        return down();
    }
    let sources: Vec<Value> = s
        .listed
        .iter()
        .map(|id| {
            let held = s.held.contains(id);
            let mut source = json!({ "id": id, "type": "webrtc", "active": !held, "paused": held });
            let rec = s.recorders.get(id);
            if !s.very_old {
                source["recorder"] = json!(rec.map_or("none", |r| r.state));
            }
            if let Some(rec) = rec && !s.today {
                source["recording_id"] = json!(rec.id);
            }
            if let Some(codec) = s.codec.get(id) {
                source["video_codec"] = json!(codec);
            }
            if s.whip.contains(id) {
                source["whip"] = json!(true);
            }
            source
        })
        .collect();
    if let Some((source, recorder)) = s.after_list.take() {
        s.recorders.insert(source, recorder);
    }
    Json(json!({ "sources": sources })).into_response()
}
