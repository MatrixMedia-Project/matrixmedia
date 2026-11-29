//! The bot's private room with each streamer, and the credit notices it posts there
//! (`mm_api::account_notices`), against a real Postgres and a recording stub homeserver.
//!
//! Every test holds one file-wide lock from before the migrations and the table wipe until
//! it ends: the tests share `mm_account_rooms` and cargo runs them on parallel threads.
//! Without `MM_DATABASE_URL` they skip (and fail under `MM_REQUIRE_DB`).

#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use std::sync::{Arc, OnceLock};

use mm_api::account_notices::{BotNotifier, ensure_account_room};
use mm_db::test_support::require_or_try_pool as try_pool;
use mm_fleet::credit_notices::CreditNotifier;
use mm_matrix::client::HomeserverClient;
use serde_json::json;
use sqlx::PgPool;
use stub_homeserver::{Recorded, StubHomeserver};
use tokio::sync::{Mutex, MutexGuard};

const BOT: &str = "@mmbot:example.org";
const ALICE: &str = "@alice:example.org";
const STORED_ROOM: &str = "!stored:example.org";

fn lock() -> &'static Mutex<()> {
    static L: OnceLock<Mutex<()>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(()))
}

struct Harness {
    pool: PgPool,
    stub: Arc<StubHomeserver>,
    hs: HomeserverClient,
    _guard: MutexGuard<'static, ()>,
}

async fn fresh() -> Option<Harness> {
    let guard = lock().lock().await;
    let pool = try_pool().await?;
    mm_db::run_pg_migrations(&pool).await.unwrap();
    sqlx::query("DELETE FROM mm_account_rooms")
        .execute(&pool)
        .await
        .unwrap();
    let (stub, url) = stub_homeserver::spawn().await;
    let hs = HomeserverClient::new(url, "test-as-token".into(), BOT.into());
    Some(Harness {
        pool,
        stub,
        hs,
        _guard: guard,
    })
}

impl Harness {
    fn notifier(&self) -> BotNotifier {
        BotNotifier::new(self.pool.clone(), self.hs.clone())
    }

    fn create_rooms(&self) -> Vec<Recorded> {
        self.stub
            .recorded()
            .into_iter()
            .filter(|r| r.method == "POST" && r.path.ends_with("/createRoom"))
            .collect()
    }

    fn invites(&self) -> Vec<Recorded> {
        self.stub
            .recorded()
            .into_iter()
            .filter(|r| r.method == "POST" && r.path.ends_with("/invite"))
            .collect()
    }

    async fn rows(&self) -> Vec<(String, String)> {
        sqlx::query_as("SELECT user_id, room_id FROM mm_account_rooms ORDER BY user_id")
            .fetch_all(&self.pool)
            .await
            .unwrap()
    }

    async fn store_room(&self, user_id: &str, room_id: &str) {
        sqlx::query("INSERT INTO mm_account_rooms (user_id, room_id) VALUES ($1, $2)")
            .bind(user_id)
            .bind(room_id)
            .execute(&self.pool)
            .await
            .unwrap();
    }
}

/// The room a timeline send went to: the segment between `/rooms/` and `/send/`.
fn room_of(r: &Recorded) -> String {
    r.path
        .split("/rooms/")
        .nth(1)
        .and_then(|rest| rest.split('/').next())
        .unwrap_or_default()
        .to_string()
}

#[tokio::test]
async fn the_first_notice_creates_one_room_and_later_ones_reuse_it() {
    let Some(h) = fresh().await else { return };
    let notifier = h.notifier();

    notifier.send(ALICE, "one").await.expect("first notice");
    notifier.send(ALICE, "two").await.expect("second notice");

    // One createRoom, as the bot, with the room shape the decision fixes.
    let creates = h.create_rooms();
    assert_eq!(creates.len(), 1, "one room for two notices: {creates:?}");
    let create = &creates[0];
    assert_eq!(create.as_user().as_deref(), Some(BOT));
    assert_eq!(create.body["is_direct"], json!(true));
    assert_eq!(create.body["invite"], json!([ALICE]));
    assert_eq!(create.body["preset"], json!("private_chat"));
    assert_eq!(create.body["name"], json!("MatrixMedia account"));
    assert_eq!(
        create.body["topic"],
        json!("Notices about your streaming credits")
    );
    assert_eq!(
        create.body["initial_state"],
        json!([{
            "type": "m.room.history_visibility",
            "state_key": "",
            "content": { "history_visibility": "invited" }
        }])
    );

    // The room the stub created is the one remembered, once.
    let rows = h.rows().await;
    assert_eq!(rows.len(), 1, "one row in mm_account_rooms: {rows:?}");
    assert_eq!(rows[0].0, ALICE);
    let room_id = rows[0].1.clone();
    assert!(
        room_id.starts_with('!') && room_id.ends_with(":stub.example.org"),
        "stored id is the stub's room id: {room_id}"
    );

    // Two ordinary text messages, as the bot, both into that room.
    let sends = h.stub.sends("m.room.message");
    assert_eq!(sends.len(), 2, "two messages: {sends:?}");
    for (send, body) in sends.iter().zip(["one", "two"]) {
        assert_eq!(send.body["msgtype"], json!("m.text"));
        assert_eq!(send.body["body"], json!(body));
        assert_eq!(send.as_user().as_deref(), Some(BOT));
        assert_eq!(room_of(send), room_id);
    }

    // The second notice found the stored room and re-invited into it.
    let invites = h.invites();
    assert_eq!(invites.len(), 1, "one re-invite: {invites:?}");
    assert!(
        invites[0]
            .path
            .contains(&format!("/rooms/{room_id}/invite"))
    );
    assert_eq!(invites[0].body["user_id"], json!(ALICE));
}

#[tokio::test]
async fn a_homeserver_that_refuses_the_message_is_an_error() {
    let Some(h) = fresh().await else { return };
    h.stub.fail_always("/send/");

    let err = h
        .notifier()
        .send(ALICE, "one")
        .await
        .expect_err("a refused message is not delivered");
    assert!(
        err.contains("stub failure"),
        "the error carries the homeserver's message: {err}"
    );
    // The refused send was attempted (so the failure is the send's, not the room's).
    assert_eq!(h.stub.sends("m.room.message").len(), 1);
}

#[tokio::test]
async fn a_stored_room_is_reused_and_reinvited() {
    let Some(h) = fresh().await else { return };
    h.store_room(ALICE, STORED_ROOM).await;

    h.notifier()
        .send(ALICE, "hello")
        .await
        .expect("notice into the stored room");

    assert!(
        h.create_rooms().is_empty(),
        "no createRoom for a stored room"
    );

    let invites = h.invites();
    assert_eq!(invites.len(), 1, "one re-invite: {invites:?}");
    assert!(
        invites[0]
            .path
            .ends_with(&format!("/rooms/{STORED_ROOM}/invite"))
    );
    assert_eq!(invites[0].body["user_id"], json!(ALICE));
    assert_eq!(invites[0].as_user().as_deref(), Some(BOT));

    let sends = h.stub.sends("m.room.message");
    assert_eq!(sends.len(), 1);
    assert_eq!(room_of(&sends[0]), STORED_ROOM);
    assert_eq!(sends[0].body["msgtype"], json!("m.text"));
    assert_eq!(sends[0].body["body"], json!("hello"));

    assert_eq!(
        h.rows().await,
        vec![(ALICE.to_string(), STORED_ROOM.to_string())]
    );
}

#[tokio::test]
async fn a_refused_reinvite_still_delivers() {
    let Some(h) = fresh().await else { return };
    h.store_room(ALICE, STORED_ROOM).await;
    h.stub.fail_always("/invite");
    // Precondition: the homeserver really refuses the invite.
    assert!(
        h.hs.invite_user(STORED_ROOM, ALICE).await.is_err(),
        "the stub refuses invites"
    );

    assert_eq!(
        ensure_account_room(&h.pool, &h.hs, ALICE).await.unwrap(),
        STORED_ROOM,
        "a refused re-invite still returns the stored room"
    );
    h.notifier()
        .send(ALICE, "hello")
        .await
        .expect("a refused re-invite does not stop the notice");

    assert_eq!(
        h.invites().len(),
        3,
        "the precondition and both re-invites were attempted"
    );
    assert!(h.create_rooms().is_empty());
    let sends = h.stub.sends("m.room.message");
    assert_eq!(sends.len(), 1);
    assert_eq!(room_of(&sends[0]), STORED_ROOM);
    assert_eq!(sends[0].body["body"], json!("hello"));
}

#[tokio::test]
async fn a_homeserver_that_refuses_the_room_is_an_error_and_stores_nothing() {
    let Some(h) = fresh().await else { return };
    h.stub.fail_always("/createRoom");

    let err = h
        .notifier()
        .send(ALICE, "one")
        .await
        .expect_err("no room, no notice");
    assert!(err.contains("stub failure"), "homeserver's message: {err}");
    assert_eq!(h.create_rooms().len(), 1);
    assert!(h.rows().await.is_empty(), "nothing stored");
    assert!(h.stub.sends("m.room.message").is_empty(), "nothing sent");
}
