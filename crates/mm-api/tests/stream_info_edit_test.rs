//! `PATCH /streams/{id}` on the real client router: who may edit, title validation, the
//! per-stream edit limit, clearing fields with `null`, and the marker an edit republishes.
//!
//! The router needs a full `AppState` against a real Postgres: the tests skip without
//! `MM_DATABASE_URL` and fail loudly with `MM_REQUIRE_DB` set, like the other DB tests.
//! The homeserver is the recording stub; a stream goes live through the same marker write
//! the go-live path uses, so its ids and its marker are the ones a real start leaves.

use std::collections::HashMap;
use std::sync::Arc;

use reqwest::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use mm_api::middleware::AuthConfig;
use mm_api::settings_service::{BootOptions, SettingsService};
use mm_api::state::{AppState, SharedState};
use mm_api::stream_lifecycle::MarkerContext;
use mm_core::cache::TokenCache;
use mm_core::config::Config;
use mm_core::config_handle::ConfigHandle;
use mm_core::event_namespace::EventSuffix;
use mm_core::metrics::Metrics;
use mm_core::types::{ParticipantRole, RoomId, StreamId, UserId};
use mm_db::PgDatabase;
use mm_db::test_support::require_or_try_pool;
use mm_matrix::appservice::AppserviceHandler;
use mm_matrix::client::HomeserverClient;
use mm_matrix::events::WriteNames;
use mm_sfu::CircuitBreakerAdapter;
use mm_sfu::livekit::LiveKitAdapter;

#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;
use stub_homeserver::StubHomeserver;

const JWT_KEY: &str = "jwt-key-0123456789abcdefghijklmnopqrstuvwxyzABCDEF";
const ADMIN_TOKEN: &str = "admin-token-0123456789abcdef0123456789abcdef";
/// Nothing listens on the discard port, so no outbound call reaches a real service.
const DEAD: &str = "http://127.0.0.1:9";

const TITLE_ERROR: &str = "title must be 1 to 140 characters";
const LIMIT_ERROR: &str = "too many changes to this stream; try again in a minute";

struct Server {
    base: String,
    state: SharedState,
    pool: PgPool,
    stub: Arc<StubHomeserver>,
}

impl Server {
    /// The stream marker's names, legacy first (when the legacy contract is active).
    fn names(&self) -> (String, String) {
        let names = WriteNames::from_config(&self.state.config().matrix);
        (
            EventSuffix::Stream.legacy_name().unwrap().to_string(),
            names.current(EventSuffix::Stream),
        )
    }

    /// The bodies of every marker PUT under `event_type` naming `stream`, in order.
    fn markers(&self, event_type: &str, stream: &str) -> Vec<Value> {
        self.stub
            .state_puts(event_type)
            .into_iter()
            .map(|r| r.body)
            .filter(|b| b["stream_id"] == stream)
            .collect()
    }
}

async fn start() -> Option<Server> {
    start_with(|_| {}).await
}

async fn start_with(tweak: impl FnOnce(&mut Config)) -> Option<Server> {
    let pool = require_or_try_pool().await?;
    mm_db::run_pg_migrations(&pool).await.expect("migrations");
    let database_url = std::env::var("MM_DATABASE_URL").expect("require_or_try_pool saw it");
    let db = PgDatabase::new(&database_url).await.expect("database");

    let (stub, hs_url) = stub_homeserver::spawn().await;
    let mut config = Config::default();
    config.matrix.homeserver_url = hs_url.clone();
    config.sfu.livekit_url = Some(DEAD.into());
    config.server.public_url = Some("https://mm.example.org".into());
    tweak(&mut config);
    let settings = SettingsService::boot(
        db.pool().clone(),
        config.clone(),
        None,
        BootOptions::for_tests(),
        CancellationToken::new(),
    )
    .await
    .expect("settings boot");

    let hs_client = HomeserverClient::new(hs_url, String::new(), "@bot:example.org".into());
    let db_pool = db.pool().clone();
    let state: SharedState = Arc::new(AppState {
        sfu: Box::new(CircuitBreakerAdapter::new(LiveKitAdapter::new(
            DEAD.into(),
            "key".into(),
            "secret".into(),
            None,
        ))),
        appservice_handler: AppserviceHandler::new(hs_client.clone()),
        hs_client,
        db: Box::new(db),
        token_cache: TokenCache::default(),
        config_handle: ConfigHandle::new(config),
        settings,
        metrics: Metrics::new(),
        started_at: std::time::Instant::now(),
        payments_on: true,
        stripe_client: None,
        payment_registry: None,
        lnurl_client: mm_payment::lnurl::LnurlPayClient::new(),
        lightning_rate: mm_payment::rate::LightningRate::without_page(),
        entitlement_service: None,
        redis: None,
        ad_engine: None,
        switch_pool: None,
        broadcast_servers: Arc::new(mm_api::broadcast_servers::SnapshotCell::new()),
        ad_switches: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        signup_limiter: mm_api::rate_limit::LiveQuotaLimiter::new(5),
        signup_avail_limiter: mm_api::rate_limit::SignupRateLimiter::new(60),
        synapse_admin: Arc::new(mm_core::synapse_admin::SynapseAdminClient::new(
            DEAD,
            String::new(),
        )),
        db_pool,
        announcement_cache: Arc::new(moka::future::Cache::builder().max_capacity(1).build()),
        feed_cache: Arc::new(moka::future::Cache::builder().max_capacity(10).build()),
        feed_limiter: mm_api::rate_limit::SignupRateLimiter::new(1800),
        search_limiter: mm_api::rate_limit::LiveQuotaLimiter::per_minute(60),
        moderation_report_limiter: mm_api::rate_limit::SignupRateLimiter::new(10),
        stream_edit_limiter: mm_api::rate_limit::SignupRateLimiter::per_minute(
            mm_api::rate_limit::STREAM_EDITS_PER_MINUTE,
        ),
        permissions_cache: Arc::new(moka::future::Cache::builder().max_capacity(10).build()),
        trending_engine: None,
        subscriber_notifier: None,
        media_storage: std::sync::Arc::new(mm_core::media::LocalStorage::new(
            std::env::temp_dir().join("mm-test-media"),
        )),
    });

    let auth = AuthConfig {
        jwt_signing_key: JWT_KEY.into(),
        admin_token: ADMIN_TOKEN.into(),
        hs_token: String::new(),
        matrix_homeserver_url: String::new(),
    };
    let router = mm_api::client_router(state.clone()).layer(axum::Extension(auth));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Some(Server {
        base: format!("http://{addr}"),
        state,
        pool,
        stub,
    })
}

fn bearer(user: &str) -> String {
    mm_core::auth::issue_session_token(user, JWT_KEY).unwrap().0
}

/// Fresh ids per test, so tests sharing the database never see each other's rows.
fn user(tag: &str) -> String {
    format!("@edit_{tag}_{}:s", Uuid::new_v4().simple())
}

/// A server that can ask Synapse who is in a room. The one of [`start`] cannot: what the
/// host does there works without that question.
async fn start_with_membership() -> Option<Server> {
    start_with(|c| c.matrix.synapse_admin_token = "synapse-admin".into()).await
}

/// Synapse answers that `who` has joined exactly `rooms`.
fn joins(server: &Server, who: &str, rooms: &[&str]) {
    server.stub.answer_get(
        &format!("/users/{who}/joined_rooms"),
        StatusCode::OK,
        json!({ "joined_rooms": rooms, "total": rooms.len() }),
    );
}

/// `PATCH /streams/{id}` with `body` as `who`.
async fn patch(server: &Server, stream: &str, who: &str, body: Value) -> (StatusCode, Value) {
    let resp = reqwest::Client::new()
        .patch(format!("{}/_mm/client/v1/streams/{stream}", server.base))
        .bearer_auth(bearer(who))
        .json(&body)
        .send()
        .await
        .expect("request");
    let status = resp.status();
    (status, resp.json().await.unwrap_or(Value::Null))
}

struct Live {
    matrix_room: String,
    stream: String,
}

/// A room and a live video stream hosted by `host`, started through the go-live marker
/// write (`source` as a WHIP ingest start passes it): the stub records that marker, answers
/// reads of the room's marker with it, and the stream row holds the ids that write left.
async fn go_live(server: &Server, host: &str, source: Option<&str>) -> Live {
    let db = server.state.db.as_ref();
    let matrix_room = format!("!edit-{}:s", Uuid::new_v4().simple());
    let room = db
        .get_or_create_room(&RoomId(matrix_room.clone()))
        .await
        .expect("room");
    let stream = db
        .create_stream(
            room.id,
            &UserId(host.into()),
            Some("Before"),
            "video",
            None,
            None,
            "core",
        )
        .await
        .expect("stream");
    // The go-live route makes the host the stream's first participant before the marker.
    db.add_participant(
        &StreamId(stream.id.clone()),
        &UserId(host.into()),
        ParticipantRole::Host,
        None,
    )
    .await
    .expect("host participant");
    let cfg = server.state.config();
    let ctx = MarkerContext::from_state(&server.state, &cfg);
    let anchor = mm_api::client::publish_stream_started_with(
        &ctx,
        &cfg,
        &stream,
        &matrix_room,
        Some("Before"),
        "video",
        true,
        &None,
        source,
    )
    .await;
    assert!(!anchor.is_empty(), "the go-live marker was written");
    let live = Live {
        matrix_room,
        stream: stream.id,
    };
    let (_, current) = server.names();
    let went_live = server.markers(&current, &live.stream)[0].clone();
    answer_marker_reads(server, &live, StatusCode::OK, went_live);
    live
}

/// Make the stub answer reads of `live`'s room marker, under both names, with `body`.
/// A later answer replaces an earlier one.
fn answer_marker_reads(server: &Server, live: &Live, status: StatusCode, body: Value) {
    let (legacy, current) = server.names();
    for name in [legacy, current] {
        server.stub.answer_get(
            &format!("{}/state/{name}/", live.matrix_room),
            status,
            body.clone(),
        );
    }
}

/// The stream's stored `(state_event_id, current_state_event_id)`.
async fn anchor_ids(server: &Server, stream: &str) -> (Option<String>, Option<String>) {
    let id = StreamId(stream.to_string());
    let row = server.state.db.get_stream(&id).await.unwrap().unwrap();
    let (current, _) = server
        .state
        .db
        .get_stream_current_event_ids(&id)
        .await
        .unwrap();
    (row.state_event_id, current)
}

/// The stream's stored `(title, category_id, language, tags)`.
async fn stored_info(
    pool: &PgPool,
    stream: &str,
) -> (Option<String>, Option<Uuid>, Option<String>, Vec<String>) {
    sqlx::query_as("SELECT title, category_id, language, tags FROM mm_streams WHERE id = $1")
        .bind(stream)
        .fetch_one(pool)
        .await
        .expect("stream row")
}

#[tokio::test]
async fn host_edits_title_and_viewers_get_a_new_marker() {
    let Some(server) = start().await else { return };
    let host = user("host");
    let live = go_live(&server, &host, None).await;
    let (legacy, current) = server.names();

    let (status, body) = patch(&server, &live.stream, &host, json!({ "title": "New" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["title"], "New", "{body}");

    for name in [&legacy, &current] {
        let markers = server.markers(name, &live.stream);
        assert_eq!(
            markers.len(),
            2,
            "go-live and the edit under {name}: {markers:?}"
        );
        let (before, after) = (&markers[0], &markers[1]);
        assert_eq!(after["title"], "New", "{name}: {after}");
        assert_eq!(after["status"], "active", "{name}: {after}");
        assert!(
            after["marker_generation"].as_u64().unwrap()
                > before["marker_generation"].as_u64().unwrap(),
            "{name}: the generation must grow: {before} -> {after}"
        );
        assert!(
            after["updated_at_ms"].as_i64().unwrap() >= before["updated_at_ms"].as_i64().unwrap()
        );
    }
    let puts = server.stub.state_puts(&current);
    let target = puts.last().unwrap().state_target().unwrap();
    assert_eq!(target.1, "", "the marker's state key is empty");
    assert!(
        puts.last().unwrap().path.contains(&live.matrix_room),
        "written to the stream's room"
    );
}

#[tokio::test]
async fn edit_keeps_the_comment_anchor() {
    let Some(server) = start().await else { return };
    let host = user("host");
    let live = go_live(&server, &host, None).await;
    let (legacy, current) = server.names();
    let before = anchor_ids(&server, &live.stream).await;
    assert_eq!(
        before.0,
        server.stub.state_puts(&legacy)[0].event_id,
        "go-live anchors comments on the legacy marker"
    );
    assert_eq!(before.1, server.stub.state_puts(&current)[0].event_id);

    for title in ["One", "Two"] {
        let (status, body) = patch(&server, &live.stream, &host, json!({ "title": title })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    assert_eq!(
        server.markers(&current, &live.stream).len(),
        3,
        "both edits republished"
    );
    assert_eq!(
        anchor_ids(&server, &live.stream).await,
        before,
        "an edit moves neither state_event_id nor current_state_event_id"
    );
    let (_, body) = patch(&server, &live.stream, &host, json!({ "title": "Three" })).await;
    assert_eq!(body["state_event_id"], before.0.clone().unwrap(), "{body}");
}

/// After the legacy contract is retired, a stream starts under the current name only. Its
/// edits must stay there: an edit that moved only one of the two ids would make the stream
/// look legacy-anchored and send later writes out under the legacy name too.
#[tokio::test]
async fn edit_after_the_legacy_contract_retired_stays_on_the_current_name() {
    let Some(server) = start_with(|c| c.matrix.event_legacy_contract = "retired".into()).await
    else {
        return;
    };
    let host = user("host");
    let live = go_live(&server, &host, None).await;
    let (legacy, current) = server.names();
    let before = anchor_ids(&server, &live.stream).await;

    for title in ["One", "Two"] {
        let (status, body) = patch(&server, &live.stream, &host, json!({ "title": title })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    assert_eq!(server.markers(&current, &live.stream).len(), 3);
    assert!(
        server.markers(&legacy, &live.stream).is_empty(),
        "no legacy marker"
    );
    assert_eq!(anchor_ids(&server, &live.stream).await, before);
}

#[tokio::test]
async fn edit_keeps_source_and_video_config() {
    let Some(server) = start().await else { return };
    let host = user("host");
    let live = go_live(&server, &host, Some("whip")).await;
    let (legacy, current) = server.names();
    let went_live = server.markers(&current, &live.stream)[0].clone();
    assert_eq!(went_live["source"], "whip", "{went_live}");
    assert!(went_live["video_config"].is_object(), "{went_live}");

    let (status, body) = patch(&server, &live.stream, &host, json!({ "title": "Edited" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    for name in [&legacy, &current] {
        let edited = server.markers(name, &live.stream).pop().unwrap();
        assert_eq!(edited["title"], "Edited", "{name}: {edited}");
        // Everything go-live wrote is kept but the edited field, the generation and the
        // update time.
        let mut expected = went_live.clone();
        for key in ["title", "marker_generation", "updated_at_ms"] {
            expected[key] = edited[key].clone();
        }
        assert_eq!(edited, expected, "{name}");
        assert_eq!(edited["source"], "whip", "{name}: {edited}");
        assert_eq!(edited["video_config"], went_live["video_config"], "{name}");
    }
}

/// A failed read of the current marker must not publish a marker without the fields only
/// the marker holds: that loss would be permanent (every later edit copies it), and a WHIP
/// stream whose marker lost `source` can no longer be ended by its encoder. The edit is
/// stored and answers 200; the marker waits for the next edit that can read it.
#[tokio::test]
async fn failed_marker_read_skips_the_republish() {
    let Some(server) = start().await else { return };
    let host = user("host");
    let live = go_live(&server, &host, Some("whip")).await;
    let (legacy, current) = server.names();
    let went_live = server.markers(&current, &live.stream)[0].clone();

    answer_marker_reads(
        &server,
        &live,
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({ "errcode": "M_UNKNOWN", "error": "stub failure" }),
    );
    let (status, body) = patch(&server, &live.stream, &host, json!({ "title": "Unread" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["title"], "Unread", "{body}");
    assert_eq!(
        stored_info(&server.pool, &live.stream).await.0.as_deref(),
        Some("Unread")
    );
    for name in [&legacy, &current] {
        let markers = server.markers(name, &live.stream);
        assert_eq!(
            markers.len(),
            1,
            "no marker write under {name}: {markers:?}"
        );
        assert_eq!(markers[0]["source"], "whip", "{name}: {}", markers[0]);
    }

    // The homeserver answers again: the next edit republishes the full marker.
    answer_marker_reads(&server, &live, StatusCode::OK, went_live.clone());
    let (status, body) = patch(&server, &live.stream, &host, json!({ "title": "Back" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for name in [&legacy, &current] {
        let markers = server.markers(name, &live.stream);
        assert_eq!(markers.len(), 2, "{name}: {markers:?}");
        assert_eq!(markers[1]["title"], "Back", "{name}: {}", markers[1]);
        assert_eq!(markers[1]["source"], "whip", "{name}: {}", markers[1]);
        assert_eq!(
            markers[1]["video_config"], went_live["video_config"],
            "{name}"
        );
    }
}

/// No marker of this stream in the room (none at all, or another stream's): its fields
/// cannot be read either, so the edit is stored and no marker is written. Another stream's
/// marker is never overwritten.
#[tokio::test]
async fn a_missing_or_foreign_marker_skips_the_republish() {
    let Some(server) = start().await else { return };
    let host = user("host");
    let live = go_live(&server, &host, Some("whip")).await;
    let (legacy, current) = server.names();
    let went_live = server.markers(&current, &live.stream)[0].clone();

    answer_marker_reads(
        &server,
        &live,
        StatusCode::NOT_FOUND,
        json!({ "errcode": "M_NOT_FOUND", "error": "not found" }),
    );
    let (status, body) = patch(&server, &live.stream, &host, json!({ "title": "Missing" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let mut foreign = went_live.clone();
    foreign["stream_id"] = json!("another-stream");
    answer_marker_reads(&server, &live, StatusCode::OK, foreign);
    let (status, body) = patch(&server, &live.stream, &host, json!({ "title": "Foreign" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    assert_eq!(
        stored_info(&server.pool, &live.stream).await.0.as_deref(),
        Some("Foreign")
    );
    for name in [&legacy, &current] {
        assert_eq!(
            server.stub.state_puts(name).len(),
            1,
            "only go-live wrote under {name}"
        );
    }
}

#[tokio::test]
async fn null_clears_category_and_language() {
    let Some(server) = start().await else { return };
    let host = user("host");
    let live = go_live(&server, &host, None).await;
    let (_, current) = server.names();
    let category = Uuid::new_v4();

    let (status, body) = patch(
        &server,
        &live.stream,
        &host,
        json!({ "category_id": category, "language": "de", "tags": ["music"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        stored_info(&server.pool, &live.stream).await,
        (
            Some("Before".into()),
            Some(category),
            Some("de".into()),
            vec!["music".into()]
        )
    );

    // Absent fields are left alone.
    let (status, body) = patch(
        &server,
        &live.stream,
        &host,
        json!({ "title": "Only title" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        stored_info(&server.pool, &live.stream).await,
        (
            Some("Only title".into()),
            Some(category),
            Some("de".into()),
            vec!["music".into()]
        )
    );
    assert_eq!(body["category_id"], category.to_string(), "{body}");
    assert_eq!(body["language"], "de", "{body}");

    // `null` clears.
    let (status, body) = patch(
        &server,
        &live.stream,
        &host,
        json!({ "category_id": null, "language": null }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        stored_info(&server.pool, &live.stream).await,
        (Some("Only title".into()), None, None, vec!["music".into()])
    );
    assert!(body["category_id"].is_null(), "{body}");
    assert!(body["language"].is_null(), "{body}");
    let marker = server.markers(&current, &live.stream).pop().unwrap();
    assert!(marker.get("category_id").is_none(), "{marker}");
    assert!(marker.get("language").is_none(), "{marker}");
    assert_eq!(marker["tags"], json!(["music"]), "{marker}");

    // `[]` clears the tags.
    let (status, body) = patch(&server, &live.stream, &host, json!({ "tags": [] })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(stored_info(&server.pool, &live.stream).await.3.is_empty());
}

#[tokio::test]
async fn blank_or_long_title_is_400() {
    let Some(server) = start().await else { return };
    let host = user("host");
    let live = go_live(&server, &host, None).await;
    let (_, current) = server.names();

    for title in [
        String::new(),
        "   ".into(),
        "a".repeat(141),
        format!(" {} ", "b".repeat(141)),
    ] {
        let (status, body) = patch(
            &server,
            &live.stream,
            &host,
            json!({ "title": title, "language": "fr" }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{title:?}: {body}");
        assert_eq!(body["error"], "MM_INVALID_REQUEST", "{body}");
        assert_eq!(body["message"], TITLE_ERROR, "{body}");
    }
    assert_eq!(
        stored_info(&server.pool, &live.stream).await,
        (Some("Before".into()), None, None, vec![]),
        "a refused edit stores nothing, not even its other fields"
    );
    assert_eq!(
        server.markers(&current, &live.stream).len(),
        1,
        "and republishes nothing"
    );

    // The title is trimmed: 140 characters inside spaces are accepted and stored trimmed.
    let exact = "c".repeat(140);
    let (status, body) = patch(
        &server,
        &live.stream,
        &host,
        json!({ "title": format!("  {exact}\n") }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["title"], exact.as_str(), "{body}");
    assert_eq!(
        stored_info(&server.pool, &live.stream).await.0,
        Some(exact.clone())
    );
    assert_eq!(
        server.markers(&current, &live.stream).pop().unwrap()["title"],
        exact.as_str()
    );
}

/// Characters, not bytes: 140 four-byte emoji are a valid title, 141 are not.
#[tokio::test]
async fn title_of_140_emoji_is_accepted() {
    let Some(server) = start().await else { return };
    let host = user("host");
    let live = go_live(&server, &host, None).await;

    let emoji = "\u{1F600}".repeat(140);
    assert_eq!(emoji.len(), 560);
    let (status, body) = patch(&server, &live.stream, &host, json!({ "title": emoji })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["title"], emoji.as_str());
    assert_eq!(
        stored_info(&server.pool, &live.stream).await.0,
        Some(emoji.clone())
    );

    let (status, body) = patch(
        &server,
        &live.stream,
        &host,
        json!({ "title": "\u{1F600}".repeat(141) }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["message"], TITLE_ERROR, "{body}");
}

/// The limit is a burst of 10 edits per stream: governor refills one edit about every 6 s,
/// so the 11 calls below must land well inside that.
#[tokio::test]
async fn eleventh_edit_in_a_burst_is_429() {
    let Some(server) = start().await else { return };
    let host = user("host");
    let live = go_live(&server, &host, None).await;
    let other = go_live(&server, &host, None).await;

    // Refused callers do not spend the stream's edits.
    for _ in 0..11 {
        let (status, body) = patch(
            &server,
            &live.stream,
            &user("stranger"),
            json!({ "title": "No" }),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    }

    let started = std::time::Instant::now();
    for i in 0..10 {
        let (status, body) = patch(
            &server,
            &live.stream,
            &host,
            json!({ "title": format!("Edit {i}") }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "edit {i}: {body}");
    }
    let (status, body) = patch(&server, &live.stream, &host, json!({ "title": "Edit 10" })).await;
    let elapsed = started.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "the burst took {elapsed:?}: a refilled edit could make the 11th pass"
    );
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["error"], "MM_RATE_LIMITED", "{body}");
    assert_eq!(body["message"], LIMIT_ERROR, "{body}");
    assert!(
        body["retry_after_ms"].as_u64().is_some_and(|ms| ms > 0),
        "the 429 says when to retry: {body}"
    );
    assert_eq!(
        stored_info(&server.pool, &live.stream).await.0.as_deref(),
        Some("Edit 9"),
        "the refused edit stores nothing"
    );

    // Another stream has its own budget.
    let (status, body) = patch(&server, &other.stream, &host, json!({ "title": "Other" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// A room manager (power level 50) may edit; any other member is refused. The refusal is
/// `MM_FORBIDDEN`, which this API answers with 401 (error.rs), as the other stream routes do.
#[tokio::test]
async fn room_manager_may_edit_others_may_not() {
    let Some(server) = start_with_membership().await else { return };
    let host = user("host");
    let live = go_live(&server, &host, None).await;
    let manager = user("manager");
    let member = user("member");
    joins(&server, &manager, &[&live.matrix_room]);
    joins(&server, &member, &[&live.matrix_room]);
    // 50 is enough here, also where the room asks for more for its own settings.
    server.stub.answer_get(
        "/state/m.room.power_levels/",
        StatusCode::OK,
        json!({ "users": { host.clone(): 100, manager.clone(): 50, member.clone(): 0 },
                "state_default": 100 }),
    );

    let (status, body) = patch(
        &server,
        &live.stream,
        &manager,
        json!({ "title": "By manager" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["title"], "By manager", "{body}");

    let (status, body) = patch(
        &server,
        &live.stream,
        &member,
        json!({ "title": "By member" }),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["error"], "MM_FORBIDDEN", "{body}");
    assert_eq!(
        stored_info(&server.pool, &live.stream).await.0.as_deref(),
        Some("By manager")
    );
}

/// The room's power levels keep the entries of people who left. A manager edits only while
/// they are in the room; the host edits their own stream from anywhere.
#[tokio::test]
async fn a_manager_who_is_not_in_the_room_may_not_edit() {
    let Some(server) = start_with_membership().await else { return };
    let host = user("host");
    let live = go_live(&server, &host, None).await;
    let (left, unknown, failing) = (user("left"), user("unknown"), user("failing"));
    server.stub.answer_get(
        "/state/m.room.power_levels/",
        StatusCode::OK,
        json!({ "users": { left.clone(): 50, unknown.clone(): 100, failing.clone(): 100 } }),
    );
    joins(&server, &left, &["!another:s"]);
    // Synapse knows nothing about `unknown` and has an error for `failing`.
    server.stub.answer_get(
        &format!("/users/{failing}/joined_rooms"),
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({ "error": "synapse-detail-7f3a" }),
    );
    let before = stored_info(&server.pool, &live.stream).await;

    let unchecked = "room rights could not be checked right now; try again shortly";
    for (who, message) in [
        (&left, "join the room before changing its streaming settings"),
        (&unknown, unchecked),
        (&failing, unchecked),
    ] {
        // More refused edits than the stream has edits.
        for _ in 0..11 {
            let edit = json!({ "title": "Mine", "tags": ["x"], "discoverable": false });
            let (status, body) = patch(&server, &live.stream, who, edit).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{who}: {body}");
            assert_eq!(body["error"], "MM_FORBIDDEN", "{who}: {body}");
            assert_eq!(body["message"], message, "{who}: {body}");
        }
    }
    assert_eq!(stored_info(&server.pool, &live.stream).await, before);

    joins(&server, &host, &[]);
    let (status, body) = patch(&server, &live.stream, &host, json!({ "title": "Host" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let asked = |who: &str| {
        let calls = server.stub.recorded();
        calls.iter().filter(|r| r.path.contains(who)).count()
    };
    assert_eq!(asked(&host), 0, "nobody is asked about the host");
    assert_ne!(asked(&left), 0);

    // Back in the room, the same person edits again.
    joins(&server, &left, &[&live.matrix_room]);
    let (status, body) = patch(&server, &live.stream, &left, json!({ "title": "Back" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["title"], "Back", "{body}");
}

/// A PATCH that carries no editable field is no edit: it answers the stored stream and
/// writes nothing, republishes nothing and spends none of the stream's edits.
#[tokio::test]
async fn empty_edit_changes_nothing() {
    let Some(server) = start().await else { return };
    let host = user("host");
    let live = go_live(&server, &host, None).await;
    let (legacy, current) = server.names();
    let before = stored_info(&server.pool, &live.stream).await;

    // More empty PATCHes than the stream has edits.
    for body in [json!({}), json!({ "title": null })]
        .iter()
        .cycle()
        .take(12)
    {
        let (status, answer) = patch(&server, &live.stream, &host, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}: {answer}");
        assert_eq!(answer["id"], live.stream.as_str(), "{answer}");
        assert_eq!(answer["title"], "Before", "{answer}");
    }
    assert_eq!(stored_info(&server.pool, &live.stream).await, before);
    for name in [&legacy, &current] {
        assert_eq!(
            server.markers(name, &live.stream).len(),
            1,
            "only go-live wrote under {name}"
        );
    }

    // The stream's whole budget is still there.
    for i in 0..10 {
        let (status, body) = patch(
            &server,
            &live.stream,
            &host,
            json!({ "title": format!("Edit {i}") }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "edit {i}: {body}");
    }
}

/// `"title": null` is not a clear: the title cannot be cleared, so it stays, and the rest
/// of the edit is stored and republished with it.
#[tokio::test]
async fn title_null_keeps_the_title() {
    let Some(server) = start().await else { return };
    let host = user("host");
    let live = go_live(&server, &host, None).await;
    let (_, current) = server.names();

    let (status, body) = patch(
        &server,
        &live.stream,
        &host,
        json!({ "title": null, "language": "fr" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["title"], "Before", "{body}");
    assert_eq!(body["language"], "fr", "{body}");
    assert_eq!(
        stored_info(&server.pool, &live.stream).await,
        (Some("Before".into()), None, Some("fr".into()), vec![])
    );
    let marker = server.markers(&current, &live.stream).pop().unwrap();
    assert_eq!(marker["title"], "Before", "{marker}");
    assert_eq!(marker["language"], "fr", "{marker}");
}

/// The edit limit is spent only by an edit the caller may make: a manager's refused relist
/// and a refused change of a moderator-forced rating spend none of the stream's edits.
#[tokio::test]
async fn refused_relists_and_forced_ratings_spend_no_edits() {
    let Some(server) = start_with_membership().await else { return };
    let host = user("host");
    let manager = user("manager");
    let unlisted = go_live(&server, &host, None).await;
    let forced = go_live(&server, &host, None).await;
    joins(&server, &manager, &[&unlisted.matrix_room]);
    server.stub.answer_get(
        "/state/m.room.power_levels/",
        StatusCode::OK,
        json!({ "users": { host.clone(): 100, manager.clone(): 50 } }),
    );
    sqlx::query("UPDATE mm_streams SET discoverable = FALSE WHERE id = $1")
        .bind(&unlisted.stream)
        .execute(&server.pool)
        .await
        .expect("unlist");
    sqlx::query(
        "UPDATE mm_streams SET content_rating = 'mature', rating_forced = TRUE WHERE id = $1",
    )
    .bind(&forced.stream)
    .execute(&server.pool)
    .await
    .expect("force the rating");

    for _ in 0..11 {
        let (status, body) = patch(
            &server,
            &unlisted.stream,
            &manager,
            json!({ "discoverable": true }),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "MM_FORBIDDEN", "{body}");
        let message = body["message"].as_str().unwrap_or_default();
        assert!(message.contains("only the stream host can"), "{body}");
        let (status, body) = patch(
            &server,
            &forced.stream,
            &host,
            json!({ "content_rating": "general" }),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "MM_FORBIDDEN", "{body}");
    }

    for live in [&unlisted, &forced] {
        for i in 0..10 {
            let (status, body) = patch(
                &server,
                &live.stream,
                &host,
                json!({ "title": format!("Edit {i}") }),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "edit {i}: {body}");
        }
    }
}

/// A follower's feed row for `live`'s go-live, as the feed indexer writes it: the marker
/// content is the payload, the room is the stream's Matrix room.
async fn feed_row(
    pool: &PgPool,
    follower: &str,
    room: &str,
    stream: &str,
    host: &str,
    title: &str,
) {
    let event = format!("${stream}");
    feed_row_of(pool, follower, room, &event, stream, host, title).await;
}

/// [`feed_row`] for the go-live notice `event` in `room` (the stream's room, a follow
/// room or a directory room: each notice is its own event).
async fn feed_row_of(
    pool: &PgPool,
    follower: &str,
    room: &str,
    event: &str,
    stream: &str,
    host: &str,
    title: &str,
) {
    let payload = json!({
        "version": 1,
        "body": mm_matrix::events::feed_broadcast_started_body(host, Some(title)),
        "msgtype": "m.notice",
        "stream_id": stream,
        "title": title,
        "host": host,
        "started_at": 1_700_000_000_000i64,
    });
    mm_db::feed_db::insert_feed_item(
        pool,
        &mm_db::feed_db::make_item_id(follower, event),
        follower,
        room,
        event,
        "broadcast.started",
        1_700_000_000_000,
        "s",
        &payload,
    )
    .await
    .expect("feed row");
}

/// `GET /feed` as `who`: the items.
async fn read_feed(server: &Server, who: &str) -> Vec<Value> {
    let resp = reqwest::Client::new()
        .get(format!("{}/_mm/client/v1/feed", server.base))
        .bearer_auth(bearer(who))
        .send()
        .await
        .expect("feed request");
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = resp.json().await.expect("feed json");
    body["items"].as_array().cloned().unwrap_or_default()
}

/// The feed update runs on after the edit's answer: wait (up to 5 s) until `follower`'s
/// row for the notice `event` carries `title`. False when it never does.
async fn feed_title_becomes(pool: &PgPool, follower: &str, event: &str, title: &str) -> bool {
    for _ in 0..100 {
        let now: Option<String> = sqlx::query_scalar(
            "SELECT payload->>'title' FROM mm_feed_items WHERE user_id = $1 AND event_id = $2",
        )
        .bind(follower)
        .bind(event)
        .fetch_optional(pool)
        .await
        .expect("feed row read")
        .flatten();
        if now.as_deref() == Some(title) {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    false
}

#[tokio::test]
async fn edit_updates_the_feed_item() {
    let Some(server) = start().await else { return };
    let host = user("host");
    let follower = user("follower");
    let live = go_live(&server, &host, None).await;
    // Another stream with a feed row, whose card must stay as it is.
    let other = go_live(&server, &host, None).await;
    feed_row(&server.pool, &follower, &live.matrix_room, &live.stream, &host, "Before").await;
    feed_row(&server.pool, &follower, &other.matrix_room, &other.stream, &host, "Other").await;

    let (status, body) = patch(&server, &live.stream, &host, json!({ "title": "After" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let notice = format!("${}", live.stream);
    assert!(
        feed_title_becomes(&server.pool, &follower, &notice, "After").await,
        "the stream room's feed row never showed the new title"
    );

    let items = read_feed(&server, &follower).await;
    let find = |stream: &str| {
        items
            .iter()
            .find(|i| i["payload"]["stream_id"] == stream)
            .cloned()
            .unwrap_or_else(|| panic!("no feed item for {stream}: {items:?}"))
    };
    let edited = find(&live.stream);
    assert_eq!(edited["payload"]["title"], "After", "{edited}");
    // Everything else the go-live wrote is untouched.
    assert_eq!(edited["payload"]["host"], host.as_str(), "{edited}");
    // The line under the title is rebuilt from the new title, never the old one.
    assert_eq!(
        edited["payload"]["body"],
        mm_matrix::events::feed_broadcast_started_body(&host, Some("After")),
        "{edited}"
    );
    assert_eq!(edited["payload"]["started_at"], 1_700_000_000_000i64, "{edited}");
    assert_eq!(edited["kind"], "broadcast.started", "{edited}");
    let untouched = find(&other.stream);
    assert_eq!(untouched["payload"]["title"], "Other");
    assert_eq!(
        untouched["payload"]["body"],
        mm_matrix::events::feed_broadcast_started_body(&host, Some("Other"))
    );

    // A stream no one has a feed row for: the edit still succeeds.
    let bare = go_live(&server, &host, None).await;
    let (status, body) = patch(&server, &bare.stream, &host, json!({ "title": "Quiet" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["title"], "Quiet", "{body}");
}

/// Go-live also posts its notice into each follower's hidden follow room, and the feed
/// indexer writes those as feed items too: an edit carries the new title into them. A
/// directory room's notice and another stream's notice in the same follow room stay as
/// they are.
#[tokio::test]
async fn edit_updates_the_follow_room_feed_item() {
    let Some(server) = start().await else { return };
    let host = user("host");
    let follower = user("follower");
    let live = go_live(&server, &host, None).await;
    let other = go_live(&server, &host, None).await;
    let follow_room = format!("!follow-{}:s", Uuid::new_v4().simple());
    let directory_room = format!("!directory-{}:s", Uuid::new_v4().simple());
    sqlx::query(
        "INSERT INTO mm_follow_rooms (follower_user_id, creator_user_id, room_id) \
         VALUES ($1, $2, $3)",
    )
    .bind(&follower)
    .bind(&host)
    .bind(&follow_room)
    .execute(&server.pool)
    .await
    .expect("follow room");
    let followed = format!("$follow-{}", live.stream);
    let followed_other = format!("$follow-{}", other.stream);
    let listed = format!("$directory-{}", live.stream);
    for (room, event, stream, title) in [
        (&follow_room, &followed, &live.stream, "Before"),
        (&follow_room, &followed_other, &other.stream, "Other"),
        (&directory_room, &listed, &live.stream, "Before"),
    ] {
        feed_row_of(&server.pool, &follower, room, event, stream, &host, title).await;
    }

    let (status, body) = patch(&server, &live.stream, &host, json!({ "title": "After" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        feed_title_becomes(&server.pool, &follower, &followed, "After").await,
        "the follow room's feed row never showed the new title"
    );

    let items = read_feed(&server, &follower).await;
    let find = |event: &str| {
        items
            .iter()
            .find(|i| i["event_id"] == event)
            .cloned()
            .unwrap_or_else(|| panic!("no feed item for {event}: {items:?}"))
    };
    let edited = find(&followed);
    assert_eq!(edited["room_id"], follow_room.as_str(), "{edited}");
    assert_eq!(edited["payload"]["title"], "After", "{edited}");
    assert_eq!(
        edited["payload"]["body"],
        mm_matrix::events::feed_broadcast_started_body(&host, Some("After")),
        "{edited}"
    );
    assert_eq!(edited["payload"]["host"], host.as_str(), "{edited}");
    for (event, title) in [(&followed_other, "Other"), (&listed, "Before")] {
        let untouched = find(event);
        assert_eq!(untouched["payload"]["title"], title, "{untouched}");
        assert_eq!(
            untouched["payload"]["body"],
            mm_matrix::events::feed_broadcast_started_body(&host, Some(title)),
            "{untouched}"
        );
    }
}
