//! A server that had payments on and has turned them off (`monetization.enabled = false`): the
//! rows of tiers, defaults, room permissions and balances are still in its database, and the
//! routes for them answer that the feature is off, or as if the rows were not there.
//! Through the real routes and a real Postgres (`just test-db`).

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use api_server::{ApiServer, start_without_payments, user};
use axum::http::StatusCode;
use mm_db::Database;
use mm_sfu::{
    CreateRoomRequest, ParticipantInfo, ParticipantPermissions, RoomStats, SfuAdapter, SfuError,
    SfuRoom, SfuToken,
};
use serde_json::{Value, json};

struct StubSfu;

#[async_trait::async_trait]
impl SfuAdapter for StubSfu {
    fn name(&self) -> &str {
        "stub"
    }
    async fn health_check(&self) -> Result<(), SfuError> {
        Ok(())
    }
    async fn create_room(&self, req: CreateRoomRequest) -> Result<SfuRoom, SfuError> {
        Ok(SfuRoom { sfu_room_id: req.name.clone(), name: req.name, num_participants: 0 })
    }
    async fn delete_room(&self, _: &str) -> Result<(), SfuError> {
        Ok(())
    }
    async fn generate_token(
        &self,
        _: &SfuRoom,
        _: &ParticipantInfo,
        _: ParticipantPermissions,
    ) -> Result<SfuToken, SfuError> {
        Ok(SfuToken { token: "t".into(), url: "ws://stub".into() })
    }
    async fn remove_participant(&self, _: &str, _: &str) -> Result<(), SfuError> {
        Ok(())
    }
    async fn list_participants(&self, _: &str) -> Result<Vec<ParticipantInfo>, SfuError> {
        Ok(vec![])
    }
    async fn room_stats(&self, id: &str) -> Result<RoomStats, SfuError> {
        Ok(RoomStats {
            sfu_room_id: id.to_string(),
            num_participants: 0,
            num_publishers: 0,
            num_subscribers: 0,
        })
    }
}

/// A creator who used every payment feature before they were turned off, their room, and a
/// stream they host in another one.
struct Rig {
    s: ApiServer,
    host: String,
    room: String,
    stream: String,
}

async fn rig() -> Option<Rig> {
    let s = start_without_payments(
        |config| {
            config.advertising.enabled = true;
            config.fleet.billing_enabled = true;
            config.fleet.ladder_mode = mm_core::fleet::ladder::LadderMode::Full;
        },
        |state| state.sfu = Box::new(StubSfu),
    )
    .await?;
    let host = user("host");
    let (room, _) = s.room().await;
    let (_, other_room) = s.room().await;
    s.joins(&host, &[room.as_str()]);
    let stream = s.stream(other_room, &host, None).await.id;
    let sql = "
        INSERT INTO mm_room_stream_hosts (matrix_room_id, mode, owner_user_id, allowed_user_ids)
        VALUES ('{room}', 'restricted', '@somebody:hs', ARRAY['@somebody:hs']);
        INSERT INTO mm_room_config (matrix_room_id, mm_enabled, updated_by)
        VALUES ('{room}', false, '@somebody:hs');
        INSERT INTO mm_creator_defaults
            (creator_user_id, default_stream_min_tier, ads_enabled, default_language)
        VALUES ('{host}', 3, false, 'fi');
        INSERT INTO mm_creator_profiles (user_id, display_name, lightning_address)
        VALUES ('{host}', 'Host', 'host@wallet.example');
        INSERT INTO mm_broadcaster_wallet (user_id, currency, balance_minor, credit_limit_minor)
        VALUES ('{host}', 'eur', -5000, 9000);
        INSERT INTO mm_participants (id, stream_id, user_id)
        VALUES ('p-{stream}', '{stream}', '@far:elsewhere.example');
        INSERT INTO mm_donations (stream_id, donor_user_id, recipient_user_id, amount_cents, tier,
                                  pin_duration_secs, status, idempotency_key)
        VALUES ('{stream}', '@fan:hs', '{host}', 700, 'gold', 0, 'succeeded', '{stream}');"
        .replace("{room}", &room)
        .replace("{host}", &host)
        .replace("{stream}", &stream);
    sqlx::raw_sql(&sql).execute(&s.pool).await.expect("what payments left");
    Some(Rig { s, host, room, stream })
}

macro_rules! rig_or_skip {
    () => {{
        let Some(rig) = rig().await else {
            eprintln!("MM_DATABASE_URL not set, skipping");
            return;
        };
        rig
    }};
}

impl Rig {
    /// `status code message` of a refusal, `status body` of anything else. The request is
    /// `METHOD path [body]`; paths of the administrator's API start with `admin`, and the ones
    /// of the webhooks, which need no login, with `/_mm/`.
    async fn ask(&self, request: &str) -> String {
        let ids = [
            ("{room}", urlencoding::encode(&self.room).into_owned()),
            ("{host}", urlencoding::encode(&self.host).into_owned()),
            ("{stream}", self.stream.clone()),
            ("{uuid}", "00000000-0000-4000-8000-000000000001".to_owned()),
        ];
        let request = ids.iter().fold(request.to_owned(), |r, (name, id)| r.replace(name, id));
        let mut parts = request.splitn(3, ' ');
        let (method, path) = (parts.next().unwrap(), parts.next().unwrap());
        let body: Option<Value> = parts.next().map(|b| serde_json::from_str(b).expect("a JSON body"));
        let (status, answer) = match path.strip_prefix("admin") {
            None if path.starts_with("/_mm/") => {
                let url = format!("{}{path}", self.s.root);
                let answer = reqwest::Client::new().post(url).send().await.expect("request");
                (answer.status(), answer.json().await.unwrap_or(Value::Null))
            }
            None => self.s.call(method, path, Some(&self.host), body).await,
            Some(path) => match method {
                "GET" => self.s.admin_get(path).await,
                "POST" => self.s.admin_post(path, body.unwrap_or(json!({}))).await,
                "PUT" => self.s.admin_put(path, body.unwrap_or(json!({}))).await,
                "DELETE" => self.s.admin_delete(path).await,
                _ => panic!("{method}"),
            },
        };
        self.show(status, answer)
    }

    fn show(&self, status: StatusCode, mut answer: Value) -> String {
        let status = status.as_u16();
        if let Some(code) = answer["error"].as_str() {
            return format!("{status} {code} {}", answer["message"].as_str().unwrap_or_default());
        }
        if let Some(map) = answer.as_object_mut() {
            map.remove("uptime_seconds");
        }
        let answer = answer.to_string().replace(&self.room, "{room}").replace(&self.host, "{host}");
        format!("{status} {}", answer.replace(&self.stream, "{stream}"))
    }
}

/// Every route that works on payments, or that reads what they left: the request, and below it
/// the answer. They were written down when payments still had a database pool of their own.
const ANSWERS: &str = include_str!("golden/payments_off.txt");

#[tokio::test]
async fn every_payment_route_says_that_payments_are_off() {
    let rig = rig_or_skip!();
    let mut wrong = String::new();
    let mut lines = ANSWERS.lines();
    while let (Some(request), Some(want)) = (lines.next(), lines.next()) {
        let got = rig.ask(request.strip_prefix("> ").expect("a request")).await;
        if got != want {
            wrong += &format!("{request}\n  answers {got}\n  not     {want}\n");
        }
    }
    assert!(wrong.is_empty(), "\n{wrong}");
}

/// The pool is only named in the health of a server that takes payments.
#[tokio::test]
async fn the_system_health_has_no_payment_pool() {
    let rig = rig_or_skip!();
    let (status, body) = rig.s.admin_get("/system-health").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["components"].get("pg_pool"), Some(&Value::Null), "{body}");
}

/// Neither who may stream in the room nor the balance counts. The creator's default tier is
/// noted for the recording, and the stream itself is open.
#[tokio::test]
async fn a_stream_starts_as_if_nothing_was_left_of_the_payments() {
    let rig = rig_or_skip!();
    let request = json!({ "room_id": rig.room, "media_type": "video", "title": "x" });
    let (status, body) = rig.s.call("POST", "/streams", Some(&rig.host), Some(request)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["stream_id"].as_str().unwrap();
    let gate = rig.s.db.get_content_gate("stream", id).await.unwrap().expect("the default tier");
    assert_eq!(gate.min_tier_level, 3);
    let viewer = user("viewer");
    rig.s.joins(&viewer, &[rig.room.as_str()]);
    let (status, body) =
        rig.s.call("POST", &format!("/streams/{id}/join"), Some(&viewer), Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stream = rig.s.db.get_stream(&mm_core::types::StreamId(id.into())).await.unwrap().unwrap();
    assert_eq!((stream.min_tier_level, stream.language), (None, None));
}
