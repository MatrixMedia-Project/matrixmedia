//! A server with one media server and one live broadcast on it, and people who watch: for the tests
//! of who may (`viewer_access_cutoff`) and of their TVs (`tv_test`).

#![allow(dead_code)]

use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use tokio::sync::{Mutex, watch};

use mm_api::middleware::tier_gate;
use mm_api::pool_sync::{PoolSyncContext, sync_once};
use mm_api::switch_pool::SwitchPool;
use mm_api::tv::keep::TvKeeper;
use mm_api::viewer_access::ViewerAccess;
use mm_core::config::Config;
use mm_core::config_handle::ConfigHandle;
use mm_core::switch_auth::verify_switch_token;
use mm_core::switch_client::{SwitchClient, switch_source_id};
use mm_core::types::{ParticipantRole, StreamId, UserId};
use mm_db::Database;
use mm_db::share_grants_db::{ShareType, insert_share_grant, new_share_grant_id};

use super::api_server::{self, ApiServer};

pub const SECRET: &str = "viewer-access-switch-secret";
pub const CAST_APP_ID: &str = "0F1E2D3C";
/// How long a test waits for a viewer to be cut off.
pub const PATIENCE: Duration = Duration::from_secs(3);

/// One pool sync looks at every live broadcast and relay in the shared database.
pub static SERIAL: Mutex<()> = Mutex::const_new(());

/// Whom a stand-in media server serves, and whom it was told to disconnect.
#[derive(Default)]
pub struct Switch {
    pub sources: Vec<Value>,
    pub viewers: Vec<(String, String)>,
    pub hung_up: Vec<String>,
    /// Every offer that came, also one that is not answered yet.
    pub offers: Vec<Value>,
    /// Answer offers with an error.
    pub broken: bool,
    /// Answer the question who is watching with an error.
    pub silent: bool,
    /// Answer offers only when this says `true`.
    pub held: Option<watch::Receiver<bool>>,
}

pub type Shared = Arc<Mutex<Switch>>;

pub async fn media_server() -> (String, Shared) {
    let switch = Shared::default();
    let app = Router::new()
        .route(
            "/api/sources",
            get(|State(s): State<Shared>| async move {
                Json(json!({ "sources": s.lock().await.sources }))
            }),
        )
        .route(
            "/api/viewers",
            get(|State(s): State<Shared>| async move {
                let s = s.lock().await;
                if s.silent {
                    return Err(StatusCode::BAD_GATEWAY);
                }
                let viewers: Vec<Value> = s
                    .viewers
                    .iter()
                    .map(|(id, source)| {
                        json!({ "id": id, "current_source": source, "connected": true })
                    })
                    .collect();
                Ok(Json(json!({ "viewers": viewers })))
            }),
        )
        .route("/api/viewers/offer", post(take_offer))
        .route(
            "/api/viewers/{id}",
            delete(|State(s): State<Shared>, Path(id): Path<String>| async move {
                let mut s = s.lock().await;
                s.viewers.retain(|(v, _)| *v != id);
                s.hung_up.push(id);
                Json(json!({ "ok": "true" }))
            }),
        )
        .with_state(switch.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), switch)
}

/// Like mm-switch: the token must be a viewer's and name the id in the body, and whoever has the
/// id already is replaced.
async fn take_offer(
    State(s): State<Shared>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, StatusCode> {
    let id = body["id"].as_str().unwrap_or_default().to_string();
    let source = body["source_id"].as_str().unwrap_or_default().to_string();
    let token = headers["authorization"].to_str().unwrap().replacen("Bearer ", "", 1);
    let named = verify_switch_token(SECRET, &token, "viewer").map_err(|_| StatusCode::UNAUTHORIZED)?;
    if named.sub != id {
        return Err(StatusCode::FORBIDDEN);
    }
    let (broken, held) = {
        let mut s = s.lock().await;
        s.offers.push(body);
        (s.broken, s.held.clone())
    };
    if broken {
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    }
    if let Some(mut held) = held {
        let _ = held.wait_for(|go| *go).await;
    }
    let mut s = s.lock().await;
    s.viewers.retain(|(v, _)| *v != id);
    s.viewers.push((id.clone(), source));
    Ok(Json(json!({ "id": id, "answer": { "type": "answer", "sdp": "v=0\r\n" } })))
}

/// A server with one media server and one live broadcast on it, open to `tier` and above.
pub struct World {
    pub s: ApiServer,
    pub pool: Arc<SwitchPool>,
    pub ctx: PoolSyncContext,
    pub switch: Shared,
    pub stream: String,
    pub room: String,
    pub room_row: i64,
    pub host: String,
    /// Who is in the channel, as Synapse has it.
    pub in_channel: StdMutex<Vec<String>>,
}

pub async fn world(tier: Option<i32>) -> Option<World> {
    let (url, switch) = media_server().await;
    let pool = Arc::new(SwitchPool::new(Arc::new(SwitchClient::with_auth(&url, SECRET.into()))));
    let state_pool = pool.clone();
    let s = api_server::start_custom(
        |c| {
            c.advertising.switch_auth_secret = SECRET.into();
            c.tv.enabled = true;
            c.tv.cast_app_id = CAST_APP_ID.into();
        },
        |state| state.switch_pool = Some(state_pool),
    )
    .await?;
    // Relays another test program left behind would be asked, and never answer.
    sqlx::query("UPDATE mm_fleet_nodes SET state = 'gone' WHERE flavor = 'fanout'")
        .execute(&s.pool)
        .await
        .expect("clear the relays");
    let (room, room_row) = s.room().await;
    let host = api_server::user("host");
    let stream = s.stream(room_row, &host, tier).await.id;
    s.db.add_participant(
        &StreamId(stream.clone()),
        &UserId(host.clone()),
        ParticipantRole::Host,
        None,
    )
    .await
    .expect("seat the host");
    switch.lock().await.sources =
        vec![json!({ "id": switch_source_id(&stream), "type": "webrtc", "active": true })];
    let ctx = PoolSyncContext::new(ConfigHandle::new(Config::default()), Some(SECRET.into()), None)
        .with_viewer_access(ViewerAccess::new(s.state.clone()))
        .with_tvs(TvKeeper::new(s.state.clone()).with_settle(Duration::ZERO));
    let in_channel = StdMutex::default();
    let w = World { s, pool, ctx, switch, stream, room, room_row, host, in_channel };
    w.enters_the_channel(&w.host);
    Some(w)
}


impl World {
    pub async fn post(&self, what: &str, who: Option<&str>, body: Value) -> (StatusCode, Value) {
        self.s.call("POST", &format!("/streams/{}/{what}", self.stream), who, Some(body)).await
    }

    /// The media server serves whoever holds these join credentials. Returns their viewer id.
    pub async fn watches(&self, (status, joined): (StatusCode, Value)) -> String {
        assert_eq!(status, StatusCode::OK, "{joined}");
        let viewer = joined["switch_viewer_id"].as_str().expect("switch_viewer_id").to_string();
        self.switch.lock().await.viewers.push((viewer.clone(), switch_source_id(&self.stream)));
        viewer
    }

    /// A member of the channel joins and watches: their Matrix id and viewer id.
    pub async fn member(&self, name: &str) -> (String, String) {
        let user = api_server::user(name);
        let viewer = self.joins_as(&user).await;
        (user, viewer)
    }

    /// `user` enters the channel, joins the broadcast and watches.
    pub async fn joins_as(&self, user: &str) -> String {
        self.enters_the_channel(user);
        self.watches(self.post("join", Some(user), json!({})).await).await
    }

    /// As [`Self::member`], with a subscription of `level`.
    pub async fn subscriber(&self, name: &str, level: i32) -> (String, String) {
        let user = api_server::user(name);
        self.s.subscribe(&user, &self.host, &self.room, level).await;
        let viewer = self.joins_as(&user).await;
        (user, viewer)
    }

    /// Somebody who watches and is suspended: the check must cut them off, which proves that it
    /// ran. Needs neither Synapse nor the subscriptions.
    pub async fn suspended(&self) -> String {
        let (user, viewer) = match self.tier().await {
            Some(tier) => self.subscriber("suspended", tier).await,
            None => self.member("suspended").await,
        };
        self.suspend(&user).await;
        viewer
    }

    pub async fn suspend(&self, user: &str) {
        mm_db::moderation_db::set_user_suspended(&self.s.pool, user, true, "@mod:hs", "test")
            .await
            .expect("suspend");
    }

    pub async fn tier(&self) -> Option<i32> {
        self.s.db.get_stream(&StreamId(self.stream.clone())).await.unwrap().unwrap().min_tier_level
    }

    /// A relay beside the main media server: its node id, and whom it serves.
    pub async fn relay(&mut self) -> (String, Shared) {
        let (url, relay) = media_server().await;
        self.ctx = self.ctx.clone().with_relay_base_url(move |_| url.clone());
        let node = format!("0-access-{}", uuid::Uuid::new_v4().simple());
        sqlx::query(
            "INSERT INTO mm_fleet_nodes (mm_node_id, flavor, ownership, provider, state,
                                         public_ip, funding, viewer_capacity)
             VALUES ($1, 'fanout', 'owned', 'scaleway', 'healthy', '192.0.2.78'::inet,
                     'operator', 250)",
        )
        .bind(&node)
        .execute(&self.s.pool)
        .await
        .expect("insert relay");
        (node, relay)
    }

    /// A public share link for the broadcast.
    pub async fn link(&self, share_type: ShareType) -> String {
        sqlx::query("UPDATE mm_streams SET link_access = 'public' WHERE id = $1")
            .bind(&self.stream)
            .execute(&self.s.pool)
            .await
            .expect("open the broadcast to links");
        let grant = new_share_grant_id();
        let ends = chrono::Utc::now() + chrono::Duration::hours(1);
        insert_share_grant(&self.s.pool, &grant, "stream", &self.stream, &self.host, ends, share_type)
            .await
            .expect("mint a link");
        grant
    }

    /// Somebody opens the link and watches: their viewer id.
    pub async fn guest(&self, link: &str) -> String {
        self.watches(self.post("public-join", None, json!({ "grant_id": link })).await).await
    }

    pub fn enters_the_channel(&self, who: &str) {
        self.s.joins(who, &[&self.room]);
        self.in_channel.lock().unwrap().push(who.to_string());
        self.synapse_lists_the_channel();
    }

    /// `who` is not in the channel any more. To the server a ban, a removal and leaving look
    /// the same.
    pub fn is_out_of_the_channel(&self, who: &str) {
        self.s.joins(who, &[]);
        self.in_channel.lock().unwrap().retain(|user| user != who);
        self.synapse_lists_the_channel();
    }

    pub fn synapse_lists_the_channel(&self) {
        let members = self.in_channel.lock().unwrap().clone();
        let answer = json!({ "total": members.len(), "members": members });
        self.synapse(&self.members_path(), StatusCode::OK, answer);
    }

    pub fn members_path(&self) -> String {
        format!("/rooms/{}/members", self.room)
    }

    pub fn synapse(&self, path_end: &str, status: StatusCode, answer: Value) {
        self.s.homeserver.answer_get(path_end, status, answer);
    }

    /// Synapse answers `path_end` with an error.
    pub fn synapse_fails(&self, path_end: &str) {
        self.synapse(path_end, StatusCode::BAD_GATEWAY, json!({ "error": "no" }));
    }

    /// How often Synapse was asked for something whose path ends with `path_end`.
    pub fn synapse_asked(&self, path_end: &str) -> usize {
        self.s.homeserver.recorded().iter().filter(|r| r.path.ends_with(path_end)).count()
    }

    /// Wait until Synapse was asked `n` times for `path_end`, and a moment more; how often it was.
    pub async fn synapse_is_asked(&self, path_end: &str, n: usize) -> usize {
        let start = Instant::now();
        while self.synapse_asked(path_end) < n && start.elapsed() < PATIENCE {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        self.synapse_asked(path_end)
    }

    /// Change the subscription of `who`, the way a payment message does.
    pub async fn subscription(&self, change: &str, who: &str) {
        let update = format!("UPDATE mm_subscriptions SET {change} WHERE subscriber_user_id = $1");
        self.sql(&update, who).await;
        self.forget_subscriptions_of(who).await;
    }

    /// The next look at them reads the database.
    pub async fn forget_subscriptions_of(&self, who: &str) {
        let state = &self.s.state;
        state.entitlement_service.as_ref().unwrap().invalidate(who, &self.host).await;
        tier_gate::invalidate_subscription(&state.permissions_cache, who, None).await;
    }

    pub async fn sql(&self, statement: &str, who: &str) {
        let changed = sqlx::query(statement)
            .bind(who)
            .execute(&self.s.pool)
            .await
            .expect(statement)
            .rows_affected();
        assert_eq!(changed, 1, "{statement}");
    }

    pub async fn round(&self) {
        sync_once(&self.pool, &self.s.pool, &self.ctx).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    /// The pool sync ticks until the media server was told to hang up on everybody in
    /// `expected`, or [`PATIENCE`] is over, and five times more. Then exactly they are gone and
    /// the others watch on.
    pub async fn cut_off(&self, expected: &[&str]) {
        self.cut_off_from(&self.switch, expected).await;
    }

    pub async fn cut_off_from(&self, switch: &Shared, expected: &[&str]) {
        let start = Instant::now();
        while start.elapsed() < PATIENCE {
            self.round().await;
            let hung_up = &switch.lock().await.hung_up;
            if expected.iter().all(|v| hung_up.iter().any(|h| h == v)) {
                break;
            }
        }
        for _ in 0..5 {
            self.round().await;
        }
        let mut hung_up = switch.lock().await.hung_up.clone();
        hung_up.sort();
        hung_up.dedup();
        let mut expected = expected.to_vec();
        expected.sort();
        assert_eq!(hung_up, expected, "who was disconnected (left) and who should be (right)");
    }

    /// Joining is refused with `MM_FORBIDDEN`: why.
    pub async fn join_refused(&self, who: &str) -> String {
        let (status, body) = self.post("join", Some(who), json!({})).await;
        let refusal = (status, body["error"].as_str());
        assert_eq!(refusal, (StatusCode::UNAUTHORIZED, Some("MM_FORBIDDEN")), "{body}");
        body["message"].as_str().expect("message").to_string()
    }

    pub async fn ends(self) {
        self.s.db.end_stream_if_active(&StreamId(self.stream.clone())).await.unwrap();
    }
}
