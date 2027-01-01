//! A person's TV (`mm_api::tv`) against a stand-in media server, the real routes, a stub
//! homeserver and a real Postgres.

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;
#[path = "support/watching.rs"]
mod watching;

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use mm_api::pool_sync::sync_once;
use mm_api::settings_service::{BootOptions, SettingsService};
use mm_api::stream_pause::run_pause_watch;
use mm_api::tv::keep::TvKeeper;
use mm_core::config::Config;
use mm_core::metrics_global::TVS_PLAYING;
use mm_core::switch_client::{switch_source_id, switch_viewer_id};
use mm_core::types::{PauseReason, StreamId};
use mm_db::Database;
use mm_db::test_support::require_or_try_pool;
use watching::{CAST_APP_ID, PATIENCE, SERIAL, Shared, World, world};

macro_rules! world_or_skip {
    ($tier:expr) => {
        match world($tier).await {
            Some(w) => {
                w.host_sends(Some("VP8")).await;
                w
            }
            None => {
                eprintln!("MM_DATABASE_URL not set — skipping");
                return;
            }
        }
    };
}

/// The page on a TV, in a home of its own.
struct Tv {
    secret: String,
    address: String,
}

impl Tv {
    fn new() -> Self {
        let id = || Uuid::new_v4().simple().to_string();
        Self { secret: id() + &id(), address: id() }
    }

    fn hash(&self) -> String {
        hex::encode(Sha256::digest(&self.secret))
    }
}

const OK: StatusCode = StatusCode::OK;

/// What somebody is refused with.
fn refusal((status, body): &(StatusCode, Value)) -> (u16, String) {
    (status.as_u16(), body["error"].as_str().unwrap_or_default().to_string())
}

fn stopped() -> (u16, String) {
    (403, "MM_TV_STOPPED".into())
}

fn no_access() -> (u16, String) {
    (403, "MM_TV_NO_ACCESS".into())
}

fn ended() -> (u16, String) {
    (403, "MM_TV_ENDED".into())
}

fn ask_again() -> (u16, String) {
    (503, "MM_SFU_UNAVAILABLE".into())
}

impl World {
    /// What the media server gets from the host, as the pause watcher has read it.
    async fn host_sends(&self, codec: Option<&str>) {
        let mut source =
            json!({ "id": switch_source_id(&self.stream), "type": "webrtc", "active": true, "paused": false });
        if let Some(codec) = codec {
            source["video_codec"] = json!(codec);
        }
        self.switch.lock().await.sources = vec![source];
        run_pause_watch(&self.s.state).await;
    }

    async fn sends(&self, who: &str, tv: Option<&Tv>, stream: &str) -> (StatusCode, Value) {
        let mut body = json!({ "stream_id": stream, "name": "Living Room", "host_name": "Nova" });
        if let Some(tv) = tv {
            body["hash"] = json!(tv.hash());
        }
        self.s.call("POST", "/tv/approve", Some(who), Some(body)).await
    }

    /// `who` approves `tv` for the broadcast.
    async fn approves(&self, who: &str, tv: &Tv) {
        let answer = self.sends(who, Some(tv), &self.stream).await;
        assert_eq!(answer, (OK, json!({ "approved": true })));
    }

    async fn stops(&self, who: &str) {
        let answer = self.s.call("POST", "/tv/stop", Some(who), Some(json!({}))).await;
        assert_eq!(answer, (OK, json!({ "ok": true })));
    }

    /// What `who` is told about their TV, null without one.
    async fn mine(&self, who: &str) -> Value {
        let (status, body) = self.s.call("GET", "/tv/mine", Some(who), None).await;
        assert_eq!(status, OK, "{body}");
        assert_eq!(body["cast_app_id"], CAST_APP_ID);
        body["tv"].clone()
    }

    async fn from_tv(&self, tv: &Tv, what: &str, body: Value) -> (StatusCode, Value) {
        let url = format!("{}/_mm/client/v1/tv/{what}", self.s.root);
        let request = reqwest::Client::new()
            .post(url)
            .header("Authorization", format!("TV {}", tv.secret))
            .header("X-Forwarded-For", &tv.address)
            .json(&body);
        let answer = request.send().await.expect("request");
        (answer.status(), answer.json().await.unwrap_or(Value::Null))
    }

    async fn now(&self, tv: &Tv, shows: &str) -> (StatusCode, Value) {
        self.from_tv(tv, "now", json!({ "shows": shows, "stream_id": self.stream })).await
    }

    async fn connects(&self, tv: &Tv) -> (StatusCode, Value) {
        self.from_tv(tv, "offer", json!({ "offer": { "type": "offer", "sdp": "v=0\r\n" } })).await
    }

    /// The TV connects and plays: its viewer id.
    async fn plays(&self, tv: &Tv) -> String {
        let (status, body) = self.connects(tv).await;
        assert_eq!(status, OK, "{body}");
        assert_eq!(body["stream_id"], self.stream);
        assert_eq!(body["answer"]["type"], "answer");
        assert_eq!(self.now(tv, "playing").await.0, OK);
        let tvs = self.tvs_on(&self.switch).await;
        tvs.last().expect("a TV on the media server").clone()
    }

    /// The viewer ids of TVs on a media server.
    async fn tvs_on(&self, switch: &Shared) -> Vec<String> {
        let prefix = format!("viewer-{}-tv-", self.stream);
        let viewers = &switch.lock().await.viewers;
        viewers.iter().map(|(id, _)| id.clone()).filter(|id| id.starts_with(&prefix)).collect()
    }

    /// Somebody in the channel who approves a TV, and it plays: their name, the TV, its viewer id.
    async fn somebody_with_a_tv(&self, name: &str) -> (String, Tv, String) {
        let (who, _) = self.member(name).await;
        let tv = Tv::new();
        self.approves(&who, &tv).await;
        let viewer = self.plays(&tv).await;
        (who, tv, viewer)
    }

    /// Wait until the media server was told to hang up on `viewer`.
    async fn hangs_up_on(&self, viewer: &str) {
        let start = Instant::now();
        while !self.switch.lock().await.hung_up.iter().any(|v| v == viewer) {
            assert!(start.elapsed() < PATIENCE, "nobody hung up on {viewer}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn nobody_is_hung_up_on(&self) {
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(self.switch.lock().await.hung_up.is_empty());
    }

    fn set(&self, change: impl FnOnce(&mut Config)) {
        let mut config = (*self.s.state.config()).clone();
        change(&mut config);
        self.s.state.config_handle.store(config);
    }

    /// The TV of `who` was heard of for the last time so long ago.
    async fn silent_for(&self, who: &str, time: Duration) {
        let secs = time.as_secs();
        self.sql(&format!("UPDATE mm_tvs SET seen_at = now() - interval '{secs} seconds' WHERE user_id = $1"), who).await;
    }

    async fn holds_a_seat(&self, who: &str) -> bool {
        let seats = self.s.db.list_participants(&StreamId(self.stream.clone())).await.unwrap();
        seats.iter().any(|seat| seat.user_id == who)
    }
}

const GONE: Duration = Duration::from_secs(40);
const LONG_GONE: Duration = Duration::from_secs(11 * 60);

// ---- the person -----------------------------------------------------------------------------

#[tokio::test]
async fn somebody_in_the_channel_approves_a_tv_and_it_plays() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let (ann, _) = w.member("ann").await;
    assert_eq!(w.mine(&ann).await, Value::Null);
    let tv = Tv::new();
    assert_eq!(refusal(&w.now(&tv, "connecting").await), stopped(), "nobody has approved it yet");
    w.approves(&ann, &tv).await;
    assert_eq!(w.mine(&ann).await["state"], "connecting");

    let viewer = w.plays(&tv).await;
    let mine = w.mine(&ann).await;
    let told = |key: &str| mine[key].as_str().unwrap_or_default().to_string();
    assert_eq!((told("name"), told("host_name"), told("title")), ("Living Room".into(), "Nova".into(), "a stream".into()));
    assert_eq!((told("stream_id"), told("room_id"), told("state")), (w.stream.clone(), w.room.clone(), "playing".into()));

    // Only one that plays is counted as such.
    w.round().await;
    let playing = TVS_PLAYING.get();
    assert!(playing >= 1, "other tests may have left some");
    w.now(&tv, "away").await;
    w.round().await;
    assert!(TVS_PLAYING.get() < playing);

    let offer = w.switch.lock().await.offers.last().unwrap().clone();
    assert_eq!(offer["id"], viewer);
    assert_eq!(offer["source_id"], switch_source_id(&w.stream));
    assert_eq!(offer["offer"]["sdp"], "v=0\r\n");
    w.ends().await;
}

/// It hands out the broadcast, so it is refused like a join.
#[tokio::test]
async fn approving_is_refused_like_joining() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(Some(1));
    let tv = Tv::new();
    let stranger = api_server::user("stranger");
    w.s.joins(&stranger, &[]);
    let without = api_server::user("without");
    w.enters_the_channel(&without);
    let (blocked, _) = w.subscriber("blocked", 1).await;
    w.suspend(&blocked).await;
    for (who, expected) in [
        (&stranger, (404, "MM_NOT_FOUND")),
        (&w.host, (401, "MM_FORBIDDEN")),
        (&blocked, (401, "MM_FORBIDDEN")),
    ] {
        let join = w.post("join", Some(who), json!({})).await;
        let approval = w.sends(who, Some(&tv), &w.stream).await;
        assert_eq!(refusal(&approval), (expected.0, expected.1.to_string()), "{who}");
        assert_eq!(refusal(&approval), refusal(&join), "{who}");
    }
    let join = w.post("join", Some(&without), json!({})).await;
    let approval = w.sends(&without, Some(&tv), &w.stream).await;
    assert!(matches!(approval.0.as_u16(), 402 | 403), "{approval:?}");
    assert_eq!(refusal(&approval), refusal(&join));
    assert_eq!(w.s.call("POST", "/tv/approve", None, Some(json!({}))).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(refusal(&w.connects(&tv).await), stopped());

    let (ann, _) = w.subscriber("ann", 1).await;
    w.s.db.end_stream_if_active(&StreamId(w.stream.clone())).await.unwrap();
    assert_eq!(refusal(&w.sends(&ann, Some(&tv), &w.stream).await), (410, "MM_STREAM_ENDED".into()));
}

/// The seat is taken with the approval: a TV that finds none would only ask again and again.
#[tokio::test]
async fn in_a_full_broadcast_the_phone_hears_it() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let (ann, tv, _) = w.somebody_with_a_tv("ann").await;
    sqlx::query("UPDATE mm_rooms SET max_participants = 2 WHERE id = $1")
        .bind(w.room_row)
        .execute(&w.s.pool)
        .await
        .unwrap();
    let late = api_server::user("late");
    w.enters_the_channel(&late);
    assert_eq!(refusal(&w.sends(&late, Some(&Tv::new()), &w.stream).await), (409, "MM_ROOM_FULL".into()));
    // Whoever is in comes back.
    w.plays(&tv).await;
    assert!(w.holds_a_seat(&ann).await);
    let stream = w.s.db.get_stream(&StreamId(w.stream.clone())).await.unwrap().unwrap();
    assert_eq!(stream.participant_count, 2, "the host and Ann: a TV is nobody more");
    w.ends().await;
}

#[tokio::test]
async fn the_second_tv_of_a_person_stops_the_first_and_nobody_elses() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let (ann, living_room, first) = w.somebody_with_a_tv("ann").await;
    let (_, bobs, bobs_viewer) = w.somebody_with_a_tv("bob").await;
    let kitchen = Tv::new();
    w.approves(&ann, &kitchen).await;
    w.hangs_up_on(&first).await;
    assert_eq!(refusal(&w.connects(&living_room).await), stopped());
    assert_eq!(refusal(&w.now(&living_room, "playing").await), stopped());
    w.plays(&kitchen).await;
    assert_eq!(w.now(&bobs, "playing").await.0, OK);
    assert!(w.tvs_on(&w.switch).await.contains(&bobs_viewer));
    w.ends().await;
}

/// The answer to an approval can get lost. Asking again must not cost the picture.
#[tokio::test]
async fn approving_again_leaves_the_picture_alone() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let (ann, tv, viewer) = w.somebody_with_a_tv("ann").await;
    w.approves(&ann, &tv).await;
    assert_eq!(w.sends(&ann, None, &w.stream).await.0, OK);
    w.nobody_is_hung_up_on().await;
    assert_eq!(w.tvs_on(&w.switch).await, [viewer]);
    assert_eq!(w.mine(&ann).await["state"], "playing");
    w.ends().await;
}

/// "Show this one instead", also from a second phone that knows nothing of the secret.
#[tokio::test]
async fn the_same_tv_goes_on_to_another_broadcast() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let (ann, tv, first) = w.somebody_with_a_tv("ann").await;
    let other = w.s.stream(w.room_row, &api_server::user("other-host"), None).await.id;
    assert_eq!(w.sends(&ann, None, &other).await.0, OK);
    w.hangs_up_on(&first).await;
    let (status, now) = w.now(&tv, "playing").await;
    assert_eq!((status, now["stream_id"].as_str()), (OK, Some(other.as_str())));
    assert_eq!(w.mine(&ann).await["state"], "connecting", "it still spoke of the old one");
    let (status, answer) = w.connects(&tv).await;
    assert_eq!((status, answer["stream_id"].as_str()), (OK, Some(other.as_str())));

    // A TV that nobody has heard of is not there to go on.
    w.silent_for(&ann, GONE).await;
    assert_eq!(refusal(&w.sends(&ann, None, &w.stream).await), stopped());
    // Nor does it cost a seat to hear so.
    let bob = api_server::user("bob");
    w.enters_the_channel(&bob);
    assert_eq!(refusal(&w.sends(&bob, None, &w.stream).await), stopped());
    assert!(!w.holds_a_seat(&bob).await);
    w.s.db.end_stream_if_active(&StreamId(other)).await.unwrap();
    w.ends().await;
}

#[tokio::test]
async fn stop_works_from_every_device_of_the_person_and_for_nobody_else() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let (ann, tv, viewer) = w.somebody_with_a_tv("ann").await;
    w.stops(&w.member("bob").await.0).await;
    w.nobody_is_hung_up_on().await;
    assert_eq!(w.now(&tv, "playing").await.0, OK);

    w.stops(&ann).await;
    w.hangs_up_on(&viewer).await;
    assert_eq!(w.mine(&ann).await, Value::Null);
    assert_eq!(refusal(&w.now(&tv, "playing").await), stopped());
    assert_eq!(refusal(&w.connects(&tv).await), stopped());
    w.stops(&ann).await;
    w.ends().await;
}

#[tokio::test]
async fn names_are_kept_as_one_line_and_bad_fingerprints_are_refused() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let (ann, _) = w.member("ann").await;
    let approve = async |body: Value| w.s.call("POST", "/tv/approve", Some(&ann), Some(body)).await;
    for (sent, kept) in
        [("Гостиная 📺", "Гостиная 📺".to_string()), ("Living\nRoom\u{7}", "Living Room".into()), (&"ш".repeat(300), "ш".repeat(80))]
    {
        let body = json!({ "stream_id": w.stream, "hash": Tv::new().hash(), "name": sent });
        assert_eq!(approve(body).await.0, OK);
        assert_eq!(w.mine(&ann).await["name"], kept.as_str());
    }
    for bad in ["", "abc", &"zz".repeat(32), &"00".repeat(33)] {
        let answer = approve(json!({ "stream_id": w.stream, "hash": bad })).await;
        assert_eq!(refusal(&answer), (400, "MM_INVALID_REQUEST".into()), "{bad:?}");
    }
    let (_, bobs, _) = w.somebody_with_a_tv("bob").await;
    assert_eq!(refusal(&w.sends(&ann, Some(&bobs), &w.stream).await), (400, "MM_INVALID_REQUEST".into()));
    w.ends().await;
}

#[tokio::test]
async fn a_person_approves_so_many_times_a_minute() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let (ann, _) = w.member("ann").await;
    let tv = Tv::new();
    let mut allowed = 0;
    // The quota refills while this runs.
    let refused = loop {
        let answer = w.sends(&ann, Some(&tv), &w.stream).await;
        if answer.0 != OK {
            break answer;
        }
        allowed += 1;
        assert!(allowed < 200, "there is no limit");
    };
    assert_eq!(refusal(&refused), (429, "MM_RATE_LIMITED".into()));
    assert!(allowed >= 20, "{allowed}");
    assert_eq!(w.sends(&w.member("bob").await.0, Some(&Tv::new()), &w.stream).await.0, OK);
    w.ends().await;
}

// ---- which broadcasts -----------------------------------------------------------------------

#[tokio::test]
async fn the_apps_learn_whether_a_tv_can_show_a_broadcast() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let (ann, _) = w.member("ann").await;
    let room = w.room.replace('!', "%21").replace(':', "%3A");
    let told = async || {
        let details = w.s.call("GET", &format!("/streams/{}", w.stream), Some(&ann), None).await.1;
        let list = w.s.call("GET", &format!("/rooms/{room}/streams"), Some(&ann), None).await.1;
        let mine = w.s.call("GET", "/streams/active-mine", Some(&ann), None).await.1;
        let listed = list["streams"].as_array().unwrap().iter().find(|s| s["id"] == w.stream).unwrap().clone();
        let active =
            mine["active_streams"].as_array().unwrap().iter().find(|s| s["stream_id"] == w.stream).unwrap().clone();
        assert_eq!(details.get("tv_way"), listed.get("tv_way"));
        assert_eq!(details.get("tv_way"), active.get("tv_way"));
        details.get("tv_way").cloned()
    };
    assert_eq!(told().await, Some(json!("live")));
    w.host_sends(Some("H264")).await;
    assert_eq!(told().await, Some(json!("none")));
    let answer = w.sends(&ann, Some(&Tv::new()), &w.stream).await;
    assert_eq!(refusal(&answer), (409, "MM_TV_CANNOT_SHOW".into()));

    // The host's phone takes over from OBS, and then the camera is off.
    w.host_sends(Some("VP8")).await;
    assert_eq!(told().await, Some(json!("live")));
    w.host_sends(None).await;
    assert_eq!(told().await, Some(json!("live")));
    // Somebody restarts the media server, and the list is empty.
    w.switch.lock().await.sources.clear();
    run_pause_watch(&w.s.state).await;
    assert_eq!(told().await, None);

    w.host_sends(Some("VP8")).await;
    w.set(|c| c.tv.enabled = false);
    assert_eq!(told().await, None);
    w.ends().await;
}

#[tokio::test]
async fn the_tv_hears_how_the_broadcast_stands() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let (_, tv, _) = w.somebody_with_a_tv("ann").await;
    let id = StreamId(w.stream.clone());
    let (status, now) = w.now(&tv, "playing").await;
    assert_eq!(status, OK);
    assert!((8_000..=12_000).contains(&now["ask_again_ms"].as_u64().unwrap()), "{now}");
    assert_eq!((&now["state"], &now["way"], &now["sound_only"]), (&json!("live"), &json!("live"), &json!(false)));
    assert_eq!((&now["title"], &now["host_name"]), (&json!("a stream"), &json!("Nova")));

    w.s.db.mark_stream_paused(&id, PauseReason::Host, chrono::Utc::now()).await.unwrap();
    assert_eq!(w.now(&tv, "playing").await.1["state"], "paused");
    w.s.db.clear_stream_pause(&id).await.unwrap();

    w.host_sends(Some("H264")).await;
    assert_eq!(w.now(&tv, "playing").await.1["way"], "none");
    w.switch.lock().await.sources.clear();
    run_pause_watch(&w.s.state).await;
    let now = w.now(&tv, "playing").await.1;
    assert_eq!((&now["way"], &now["ask_again_ms"]), (&Value::Null, &json!(3_000)));

    w.sql("UPDATE mm_streams SET media_type = 'audio' WHERE id = $1", &w.stream).await;
    w.host_sends(None).await;
    let now = w.now(&tv, "playing").await.1;
    assert_eq!((&now["way"], &now["sound_only"]), (&json!("live"), &json!(true)));
    w.ends().await;
}

// ---- the TV alone ---------------------------------------------------------------------------

#[tokio::test]
async fn the_tv_comes_back_by_itself() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let (_, tv, viewer) = w.somebody_with_a_tv("ann").await;
    for _ in 0..3 {
        w.switch.lock().await.viewers.clear();
        assert_eq!(w.plays(&tv).await, viewer);
    }
    w.switch.lock().await.broken = true;
    assert_eq!(refusal(&w.connects(&tv).await), ask_again());
    w.switch.lock().await.broken = false;
    w.plays(&tv).await;
    w.ends().await;
}

/// The fingerprint is no secret: it goes over the phone. Neither it nor a guess opens anything.
#[tokio::test]
async fn only_the_secret_opens_the_broadcast() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let (_, tv, _) = w.somebody_with_a_tv("ann").await;
    let offers = w.switch.lock().await.offers.len();
    let thief = Tv { secret: tv.hash(), address: tv.address.clone() };
    for (what, body) in [("offer", json!({ "offer": {} })), ("now", json!({ "shows": "playing" }))] {
        assert_eq!(refusal(&w.from_tv(&thief, what, body).await), stopped());
    }
    let url = format!("{}/_mm/client/v1/tv/offer", w.s.root);
    let bare = reqwest::Client::new().post(url).json(&json!({ "offer": {} })).send().await.unwrap();
    assert!(matches!(bare.status().as_u16(), 403 | 429), "no header at all");

    // Guessing from Ann's own home stops the guesser, and not her.
    let closed = json!({ "shows": "closed" });
    for (what, body) in [("now", closed), ("offer", json!({ "offer": {} }))] {
        let mut guesses = 0;
        let refused = loop {
            let guess = Tv { address: tv.address.clone(), ..Tv::new() };
            let answer = w.from_tv(&guess, what, body.clone()).await;
            if answer.0 != StatusCode::FORBIDDEN {
                break answer;
            }
            guesses += 1;
            assert!(guesses < 200, "there is no limit for {what}");
        };
        assert_eq!(refusal(&refused), (429, "MM_RATE_LIMITED".into()));
    }
    assert_eq!(w.switch.lock().await.offers.len(), offers, "nothing reached the media server");
    w.plays(&tv).await;
    w.ends().await;
}

/// Somebody presses Stop, or takes another TV, while the media server is still answering.
#[tokio::test]
async fn what_happens_while_the_tv_connects_counts() {
    let _serial = SERIAL.lock().await;
    let w = Arc::new(world_or_skip!(None));
    for (what, expected) in [("stop", stopped()), ("another", stopped()), ("moved", ask_again()), ("suspended", no_access())] {
        let (ann, _) = w.member(what).await;
        let tv = Tv::new();
        w.approves(&ann, &tv).await;
        let (answer_now, held) = watch::channel(false);
        let asked = {
            let mut switch = w.switch.lock().await;
            switch.held = Some(held);
            switch.offers.len()
        };
        let connecting = {
            let (w, secret) = (w.clone(), tv.secret.clone());
            let address = tv.address.clone();
            tokio::spawn(async move { w.connects(&Tv { secret, address }).await })
        };
        while w.switch.lock().await.offers.len() == asked {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let viewer = w.switch.lock().await.offers.last().unwrap()["id"].as_str().unwrap().to_string();
        match what {
            "stop" => w.stops(&ann).await,
            "another" => w.approves(&ann, &Tv::new()).await,
            "moved" => {
                let other = w.s.stream(w.room_row, &api_server::user("other-host"), None).await.id;
                assert_eq!(w.sends(&ann, None, &other).await.0, OK);
            }
            _ => w.suspend(&ann).await,
        }
        // The hang-up of the Stop itself came too early: the media server did not have it yet.
        tokio::time::sleep(Duration::from_millis(100)).await;
        w.switch.lock().await.hung_up.clear();
        answer_now.send(true).unwrap();
        assert_eq!(refusal(&connecting.await.unwrap()), expected, "{what}");
        w.hangs_up_on(&viewer).await;
        assert!(!w.tvs_on(&w.switch).await.contains(&viewer), "{what}");
        w.switch.lock().await.held = None;
    }
    w.s.db.end_stream_if_active(&StreamId(w.stream.clone())).await.unwrap();
}

#[tokio::test]
async fn a_tv_that_closes_is_forgotten_at_once() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let (ann, tv, viewer) = w.somebody_with_a_tv("ann").await;
    w.now(&tv, "away").await;
    assert_eq!(w.mine(&ann).await["state"], "away");
    w.now(&tv, "closed").await;
    assert_eq!(w.mine(&ann).await, Value::Null);
    w.hangs_up_on(&viewer).await;
    w.ends().await;
}

#[tokio::test]
async fn a_tv_connects_so_many_times_a_minute() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let (_, tv, _) = w.somebody_with_a_tv("ann").await;
    let (_, bobs, _) = w.somebody_with_a_tv("bob").await;
    let mut tries = 0;
    let refused = loop {
        let answer = w.connects(&tv).await;
        if answer.0 != OK {
            break answer;
        }
        tries += 1;
        assert!(tries < 200, "there is no limit");
    };
    assert_eq!(refusal(&refused), (429, "MM_RATE_LIMITED".into()));
    assert!(tries >= 15, "{tries}");
    assert_eq!(w.now(&tv, "connecting").await.0, OK, "it still hears how things stand");
    assert_eq!(w.connects(&bobs).await.0, OK);
    w.ends().await;
}

// ---- the right to watch ---------------------------------------------------------------------

/// What the round of the cut-off says about somebody, a TV that connects again hears too.
#[tokio::test]
async fn whoever_loses_access_loses_the_tv_like_the_phone() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(Some(1));
    let mut gone = Vec::new();
    for what in ["left", "suspended", "blocked", "cancelled", "past-due"] {
        let (who, phone) = w.subscriber(what, 1).await;
        let tv = Tv::new();
        w.approves(&who, &tv).await;
        let viewer = w.plays(&tv).await;
        match what {
            "left" => w.is_out_of_the_channel(&who),
            "suspended" => w.suspend(&who).await,
            "blocked" => {
                let block = format!("/discover/block/{who}");
                let (status, body) = w.s.call("POST", &block, Some(&w.host), None).await;
                assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
            }
            "cancelled" => w.subscription("status = 'cancelled'", &who).await,
            _ => {
                w.subscription("status = 'past_due'", &who).await;
                w.subscription("past_due_since = now() - interval '4 days'", &who).await;
            }
        }
        assert_eq!(refusal(&w.connects(&tv).await), no_access(), "{what}");
        assert_eq!(w.mine(&who).await["state"], "no_access", "{what}");
        // And the phone is told so for as long as the TV is known, also when it has closed.
        w.silent_for(&who, GONE).await;
        assert_eq!(w.mine(&who).await["state"], "no_access", "{what}");
        // The page closes now, so it cannot go on either.
        assert_ne!(w.sends(&who, None, &w.stream).await.0, OK, "{what}");
        gone.extend([phone, viewer]);
    }
    let (stays, _) = w.subscriber("stays", 1).await;
    let tv = Tv::new();
    w.approves(&stays, &tv).await;
    w.plays(&tv).await;
    w.cut_off(&gone.iter().map(String::as_str).collect::<Vec<_>>()).await;
    assert_eq!(w.now(&tv, "playing").await.0, OK);
    w.ends().await;
}

/// Everything that is not a clear "no" spares a paying viewer: the TV never hears a final word.
#[tokio::test]
async fn a_cut_at_a_bad_moment_does_not_end_the_evening() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(Some(1));
    let (ann, _) = w.subscriber("ann", 1).await;
    let tv = Tv::new();
    w.approves(&ann, &tv).await;
    w.plays(&tv).await;

    // The subscription renews just now, and the news of the payment is not here yet.
    w.subscription("current_period_end = now() - interval '2 hours'", &ann).await;
    w.plays(&tv).await;

    // Synapse answers with errors. The TV asks again, and is back with it.
    let joined = format!("/users/{ann}/joined_rooms");
    w.synapse_fails(&joined);
    assert_eq!(refusal(&w.connects(&tv).await), ask_again());
    assert_eq!(w.now(&tv, "connecting").await.0, OK);
    w.s.joins(&ann, &[&w.room]);
    w.plays(&tv).await;
    w.cut_off(&[]).await;
    w.ends().await;
}

#[tokio::test]
async fn when_the_broadcast_is_over_the_tv_hears_it_whatever_synapse_says() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let (ann, tv, _) = w.somebody_with_a_tv("ann").await;
    w.synapse_fails(&format!("/users/{ann}/joined_rooms"));
    w.s.db.end_stream_if_active(&StreamId(w.stream.clone())).await.unwrap();
    assert_eq!(refusal(&w.now(&tv, "playing").await), ended());
    assert_eq!(refusal(&w.connects(&tv).await), ended());
    assert_eq!(w.mine(&ann).await["state"], "over");
}

/// Every TV asks this every ten seconds.
#[tokio::test]
async fn asking_how_things_stand_costs_synapse_nothing() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let (_, tv, _) = w.somebody_with_a_tv("ann").await;
    let before = w.s.homeserver.recorded().len();
    for _ in 0..5 {
        assert_eq!(w.now(&tv, "playing").await.0, OK);
    }
    assert_eq!(w.s.homeserver.recorded().len(), before);
    w.ends().await;
}

// ---- the rounds -----------------------------------------------------------------------------

/// Its Stop got lost, or the server was restarted in that moment.
#[tokio::test]
async fn a_tv_that_nobody_has_approved_goes_after_two_rounds() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let (ann, _, viewer) = w.somebody_with_a_tv("ann").await;
    // Her name makes an id that looks like that of a TV.
    let fan = format!("@tv-fan-{}:hs", Uuid::new_v4().simple());
    let fan_viewer = w.joins_as(&fan).await;
    sqlx::query("DELETE FROM mm_tvs WHERE user_id = $1").bind(&ann).execute(&w.s.pool).await.unwrap();
    w.round().await;
    w.nobody_is_hung_up_on().await;
    w.cut_off(&[&viewer]).await;
    assert!(w.switch.lock().await.viewers.iter().any(|(id, _)| *id == fan_viewer));
    w.ends().await;
}

/// Trouble with the table of the TVs protects nobody else, and costs nobody a TV.
#[tokio::test]
async fn while_the_tvs_cannot_be_read_everybody_else_is_checked() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let (_, _, viewer) = w.somebody_with_a_tv("ann").await;
    let (banned, phone) = w.member("banned").await;
    w.is_out_of_the_channel(&banned);
    let locks = require_or_try_pool().await.expect("a connection for the lock");
    let mut lock = locks.begin().await.unwrap();
    sqlx::query("LOCK TABLE mm_tvs IN ACCESS EXCLUSIVE MODE").execute(&mut *lock).await.unwrap();
    let start = Instant::now();
    while !w.switch.lock().await.hung_up.contains(&phone) {
        assert!(start.elapsed() < Duration::from_secs(30), "the banned phone watches on");
        w.round().await;
    }
    w.round().await;
    assert_eq!(w.switch.lock().await.hung_up, [phone]);
    assert!(w.tvs_on(&w.switch).await.contains(&viewer));
    lock.rollback().await.unwrap();
    w.ends().await;
}

#[tokio::test]
async fn a_tv_on_a_relay_is_hung_up_on_there() {
    let _serial = SERIAL.lock().await;
    let mut w = world_or_skip!(None);
    let (node, relay) = w.relay().await;
    let (ann, _, anns) = w.somebody_with_a_tv("ann").await;
    let (bob, _, bobs) = w.somebody_with_a_tv("bob").await;
    let moved = std::mem::take(&mut w.switch.lock().await.viewers);
    relay.lock().await.viewers = moved;
    w.round().await;
    // This server does not know where the TV is, as after a restart.
    w.stops(&ann).await;
    let start = Instant::now();
    while !relay.lock().await.hung_up.contains(&anns) {
        assert!(start.elapsed() < PATIENCE, "the relay was not told");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    w.sql("UPDATE mm_fleet_nodes SET state = 'draining' WHERE mm_node_id = $1", &node).await;
    w.is_out_of_the_channel(&bob);
    w.cut_off_from(&relay, &[&anns, &bobs, &switch_viewer_id(&w.stream, &bob)]).await;
    w.sql("UPDATE mm_fleet_nodes SET state = 'gone' WHERE mm_node_id = $1", &node).await;
    w.ends().await;
}

#[tokio::test]
async fn a_tv_nobody_hears_of_is_silent_and_then_forgotten() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let (ann, tv, viewer) = w.somebody_with_a_tv("ann").await;
    w.silent_for(&ann, LONG_GONE).await;
    w.round().await;
    assert_eq!(w.mine(&ann).await["state"], "playing", "the media server has it");

    w.switch.lock().await.viewers.retain(|(id, _)| *id != viewer);
    w.silent_for(&ann, GONE).await;
    w.round().await;
    assert_eq!(w.mine(&ann).await["state"], "silent");
    assert_eq!(w.now(&tv, "playing").await.0, OK, "it has found its way back");
    assert_eq!(w.mine(&ann).await["state"], "playing");

    w.silent_for(&ann, LONG_GONE).await;
    w.round().await;
    assert_eq!(w.mine(&ann).await, Value::Null);
    assert_eq!(refusal(&w.now(&tv, "playing").await), stopped());
    w.ends().await;
}

/// The stand-in media server does not answer: then silence says nothing.
#[tokio::test]
async fn nobody_is_forgotten_while_nobody_can_be_heard() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let (ann, tv, _) = w.somebody_with_a_tv("ann").await;
    w.switch.lock().await.silent = true;
    w.silent_for(&ann, LONG_GONE).await;
    w.round().await;
    assert_eq!(w.mine(&ann).await["state"], "silent");
    assert_eq!(w.now(&tv, "playing").await.0, OK);
    w.switch.lock().await.silent = false;
    w.ends().await;
}

// ---- the switch -----------------------------------------------------------------------------

#[tokio::test]
async fn switching_off_stops_every_tv() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let (ann, tv, viewer) = w.somebody_with_a_tv("ann").await;
    w.set(|c| c.tv.enabled = false);
    let off = (501, "MM_FEATURE_DISABLED".to_string());
    assert_eq!(refusal(&w.sends(&ann, Some(&tv), &w.stream).await), off);
    assert_eq!(refusal(&w.s.call("GET", "/tv/mine", Some(&ann), None).await), off);
    assert_eq!(refusal(&w.now(&tv, "playing").await), stopped());
    assert_eq!(refusal(&w.connects(&tv).await), stopped());
    w.stops(&w.member("bob").await.0).await;
    w.round().await;
    w.hangs_up_on(&viewer).await;
    w.set(|c| c.tv.enabled = true);
    assert_eq!(w.mine(&ann).await, Value::Null, "on again is not where it was");
    w.ends().await;
}

/// One bad setting after an update, and none of the stored ones counts. That is no "off".
#[tokio::test]
async fn stored_settings_that_do_not_count_stop_no_tv() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let (ann, tv, _) = w.somebody_with_a_tv("ann").await;
    let since = w.mine(&ann).await["since"].clone();

    // A second server on the same database, started with the stored settings set aside.
    let settings = SettingsService::boot(
        w.s.pool.clone(),
        Config::default(),
        None,
        BootOptions { break_glass: true, ..BootOptions::for_tests() },
        CancellationToken::new(),
    )
    .await
    .expect("settings boot");
    let pool = w.pool.clone();
    let second = api_server::start_custom(
        |c| c.advertising.switch_auth_secret = watching::SECRET.into(),
        |state| {
            state.switch_pool = Some(pool);
            state.settings = settings;
        },
    )
    .await
    .expect("a second server");
    let keeper = TvKeeper::new(second.state.clone()).with_settle(Duration::ZERO);
    sync_once(&w.pool, &w.s.pool, &w.ctx.clone().with_tvs(keeper)).await;
    let asks = reqwest::Client::new()
        .post(format!("{}/_mm/client/v1/tv/now", second.root))
        .header("Authorization", format!("TV {}", tv.secret))
        .json(&json!({ "shows": "playing" }));
    assert_eq!(asks.send().await.unwrap().status(), StatusCode::SERVICE_UNAVAILABLE);
    let (status, _) = second.call("GET", "/tv/mine", Some(&ann), None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(w.mine(&ann).await["since"], since, "nothing was deleted");
    w.ends().await;
}

// ---- seats and ads --------------------------------------------------------------------------

#[tokio::test]
async fn leaving_on_the_phone_keeps_the_seat_while_the_tv_plays() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let (ann, _, _) = w.somebody_with_a_tv("ann").await;
    let leave = async || w.post("leave", Some(&ann), json!({})).await;
    assert_eq!(leave().await, (OK, json!({ "ok": true })));
    assert!(w.holds_a_seat(&ann).await);
    w.stops(&ann).await;
    assert_eq!(leave().await.0, OK);
    assert!(!w.holds_a_seat(&ann).await);
    w.ends().await;
}

#[tokio::test]
async fn a_tv_that_is_there_keeps_its_persons_seat() {
    let _serial = SERIAL.lock().await;
    let mut w = world_or_skip!(None);
    w.ctx = w.ctx.clone().with_seat_limit(Duration::from_millis(300));
    let (ann, _, viewer) = w.somebody_with_a_tv("ann").await;
    let phone = switch_viewer_id(&w.stream, &ann);
    w.switch.lock().await.viewers.retain(|(id, _)| *id != phone);
    let rounds = async |n: usize| {
        for _ in 0..n {
            w.round().await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    rounds(10).await;
    assert!(w.holds_a_seat(&ann).await, "the TV plays");
    // Connecting again, or the host sends what it cannot show: it is on no list, but it asks.
    w.switch.lock().await.viewers.retain(|(id, _)| *id != viewer);
    rounds(10).await;
    assert!(w.holds_a_seat(&ann).await, "the TV is there");
    w.stops(&ann).await;
    rounds(10).await;
    assert!(!w.holds_a_seat(&ann).await, "nobody is");
    w.ends().await;
}
