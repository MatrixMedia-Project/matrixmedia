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

// ---------------------------------------------------------------------------
// The credits route (`GET /_mm/client/v1/credits`), through `credits_for`.
// ---------------------------------------------------------------------------

const BOB: &str = "@bob:example.org";
const CAROL: &str = "@carol:example.org";

/// Charging recorded as on, the way the meter's `sync_charging` leaves the single
/// `mm_billing_state` row once billing is switched on, so usage not yet charged is owed.
async fn charging_recorded(pool: &PgPool) {
    sqlx::query(
        "INSERT INTO mm_billing_state (id, charging_since, stopped_at) VALUES (true, now(), NULL)
         ON CONFLICT (id) DO UPDATE SET charging_since = EXCLUDED.charging_since,
                                        stopped_at = EXCLUDED.stopped_at",
    )
    .execute(pool)
    .await
    .expect("charging recorded");
}

/// The lock, migrations, and the wallet, usage, rate card and notice tables wiped;
/// charging recorded as on, so usage not yet charged is owed.
async fn fresh_credits() -> Option<(PgPool, MutexGuard<'static, ()>)> {
    let guard = lock().lock().await;
    let pool = try_pool().await?;
    mm_db::run_pg_migrations(&pool).await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL mm.ledger_maintenance = 'on'")
        .execute(&mut *tx)
        .await
        .unwrap();
    for t in [
        "mm_credit_notices",
        "mm_usage_events",
        "mm_wallet_transactions",
        "mm_rate_card",
        "mm_broadcaster_wallet",
    ] {
        sqlx::query(&format!("DELETE FROM {t}"))
            .execute(&mut *tx)
            .await
            .unwrap_or_else(|e| panic!("wipe {t}: {e}"));
    }
    tx.commit().await.unwrap();
    charging_recorded(&pool).await;
    Some((pool, guard))
}

/// An account in eur holding `deposit`, owing `owed_milli` thousandths of a GB of
/// egress not yet charged.
async fn account(pool: &PgPool, user: &str, deposit: i64, owed_milli: i64) {
    let w = mm_db::wallet_db::PgWalletDb::new(pool.clone());
    w.create_wallet(user, "eur", 0).await.expect("wallet");
    if deposit > 0 {
        w.deposit(user, "eur", deposit, &format!("dep-{user}"))
            .await
            .expect("deposit");
    }
    if owed_milli > 0 {
        sqlx::query(
            "INSERT INTO mm_usage_events (user_id, broadcast_id, unit, quantity_milli, idempotency_key, occurred_at)
             VALUES ($1, 'b-credits', 'egress_gb', $2, $3, now() - interval '5 minutes')",
        )
        .bind(user)
        .bind(owed_milli)
        .bind(format!("credits-{user}"))
        .execute(pool)
        .await
        .expect("usage");
    }
}

async fn notice_row(
    pool: &PgPool,
    user: &str,
    kind: &str,
    message: &str,
    delivered_at: Option<&str>,
    cleared_at: Option<&str>,
) {
    sqlx::query(
        "INSERT INTO mm_credit_notices (user_id, kind, message, position_minor, delivered_at, cleared_at)
         VALUES ($1, $2, $3, -50, $4::timestamptz, $5::timestamptz)",
    )
    .bind(user)
    .bind(kind)
    .bind(message)
    .bind(delivered_at)
    .bind(cleared_at)
    .execute(pool)
    .await
    .expect("notice row");
}

fn credits_config(
    billing_enabled: bool,
    mode: mm_core::fleet::ladder::LadderMode,
) -> mm_core::config::Config {
    let mut cfg = mm_core::config::Config::default();
    cfg.fleet.billing_enabled = billing_enabled;
    cfg.fleet.ladder_mode = mode;
    cfg.fleet.wallet_currency = "eur".into();
    cfg.fleet.credit_minus_allowance_minor = 0;
    cfg
}

#[tokio::test]
async fn the_credits_route_answers_only_when_the_rules_are_in_force() {
    use mm_api::credit_gate::credits_for;
    use mm_core::fleet::ladder::LadderMode;

    let Some((pool, _guard)) = fresh_credits().await else {
        return;
    };
    for (unit, p) in [("egress_gb", 150), ("relay_hour", 1200)] {
        sqlx::query(
            "INSERT INTO mm_rate_card (version, currency, unit, price_minor) VALUES (1, 'eur', $1, $2)",
        )
        .bind(unit)
        .bind(p)
        .execute(&pool)
        .await
        .expect("price");
    }
    // Alice deposited 100 and owes 150 for one metered GB: position -50, with her own
    // allowance of 200.
    account(&pool, ALICE, 100, 1000).await;
    assert!(
        mm_db::wallet_db::PgWalletDb::new(pool.clone())
            .set_minus_allowance(ALICE, Some(200))
            .await
            .unwrap()
    );
    // Her open, delivered below-zero notice is the one reported; an open notice not yet
    // delivered and a cleared one delivered later are not.
    notice_row(
        &pool,
        ALICE,
        "below_zero",
        "Your balance is below zero.",
        Some("2026-11-28T10:00:00Z"),
        None,
    )
    .await;
    notice_row(&pool, ALICE, "allowance_time", "Not delivered yet.", None, None).await;
    notice_row(
        &pool,
        ALICE,
        "at_balance:500",
        "Already cleared.",
        Some("2026-11-28T11:00:00Z"),
        Some("2026-11-28T11:30:00Z"),
    )
    .await;
    // Carol owes 300 with nothing deposited: position -300, past the allowance of 0.
    account(&pool, CAROL, 0, 2000).await;

    let now = chrono::Utc::now();

    // Billing off: `{"enforced": false}` and no other key.
    let off = credits_for(
        Some(&pool),
        &credits_config(false, LadderMode::Degrade),
        ALICE,
        now,
    )
    .await;
    assert_eq!(serde_json::to_value(&off).unwrap(), json!({ "enforced": false }));
    assert_eq!(serde_json::to_string(&off).unwrap(), r#"{"enforced":false}"#);

    // Only observing: the same.
    let observe = credits_for(
        Some(&pool),
        &credits_config(true, LadderMode::Observe),
        ALICE,
        now,
    )
    .await;
    assert_eq!(serde_json::to_value(&observe).unwrap(), json!({ "enforced": false }));

    // No database: the same.
    let degrade = credits_config(true, LadderMode::Degrade);
    let no_db = credits_for(None, &degrade, ALICE, now).await;
    assert_eq!(serde_json::to_value(&no_db).unwrap(), json!({ "enforced": false }));

    // Billing on, Degrade: Alice's own account, below zero and in her allowance. Nothing
    // is burning, so no minutes are known.
    let alice = credits_for(Some(&pool), &degrade, ALICE, now).await;
    assert_eq!(
        serde_json::to_value(&alice).unwrap(),
        json!({
            "enforced": true,
            "balance_minor": -50,
            "currency": "eur",
            "can_go_live": false,
            "standing": "in_allowance",
            "notice": {
                "kind": "below_zero",
                "message": "Your balance is below zero.",
                "sent_at": "2026-11-28T10:00:00+00:00"
            }
        })
    );
    assert!(alice.enforced);
    assert_eq!(alice.balance_minor, Some(-50));
    assert_eq!(alice.can_go_live, Some(false));
    assert_eq!(alice.standing.as_deref(), Some("in_allowance"));
    assert_eq!(alice.notice.as_ref().map(|n| n.kind.as_str()), Some("below_zero"));

    // Another user (no account) gets `{"enforced": false}`, never Alice's numbers.
    let bob = credits_for(Some(&pool), &degrade, BOB, now).await;
    assert_eq!(serde_json::to_value(&bob).unwrap(), json!({ "enforced": false }));

    // An account at the end of its allowance: may not go live, no minutes left.
    let carol = credits_for(Some(&pool), &degrade, CAROL, now).await;
    assert_eq!(
        serde_json::to_value(&carol).unwrap(),
        json!({
            "enforced": true,
            "balance_minor": -300,
            "currency": "eur",
            "can_go_live": false,
            "standing": "allowance_ended"
        })
    );
    assert_eq!(carol.minutes_left, None);
    assert!(carol.notice.is_none(), "Carol has no notice, and never Alice's");
}

// Final fix wave F3. Notice passes run only for hosts with a live stream, so after a
// top-up while not live the stored notice stays open; the route must not repeat it.
#[tokio::test]
async fn the_credits_route_leaves_out_a_notice_that_no_longer_applies() {
    use mm_api::credit_gate::credits_for;
    use mm_core::fleet::ladder::LadderMode;

    let Some((pool, _guard)) = fresh_credits().await else {
        return;
    };
    sqlx::query(
        "INSERT INTO mm_rate_card (version, currency, unit, price_minor) VALUES (1, 'eur', 'egress_gb', 150)",
    )
    .execute(&pool)
    .await
    .expect("price");
    // Alice owes 300 with nothing deposited: position -300, past the allowance of 0.
    account(&pool, ALICE, 0, 2000).await;
    notice_row(
        &pool,
        ALICE,
        "allowance_ended",
        "Your balance has reached the end of its allowance.",
        Some("2026-11-28T10:00:00Z"),
        None,
    )
    .await;
    let degrade = credits_config(true, LadderMode::Degrade);
    let now = chrono::Utc::now();

    // Still at the end of the allowance: the notice is reported.
    let before = credits_for(Some(&pool), &degrade, ALICE, now).await;
    assert_eq!(before.standing.as_deref(), Some("allowance_ended"));
    assert_eq!(
        before.notice.as_ref().map(|n| n.kind.as_str()),
        Some("allowance_ended"),
        "{before:?}"
    );

    // A top-up of 1000 while she is not live: position 700, the row still open.
    mm_db::wallet_db::PgWalletDb::new(pool.clone())
        .deposit(ALICE, "eur", 1000, "top-up-alice")
        .await
        .expect("top-up");
    let after = credits_for(Some(&pool), &degrade, ALICE, now).await;
    assert_eq!(after.balance_minor, Some(700));
    assert_eq!(after.can_go_live, Some(true));
    assert!(after.notice.is_none(), "a notice that no longer applies: {after:?}");
    assert!(serde_json::to_value(&after).unwrap().get("notice").is_none());
}

// A stored kind this version cannot parse is never reported.
#[tokio::test]
async fn the_credits_route_leaves_out_a_notice_of_an_unknown_kind() {
    use mm_api::credit_gate::credits_for;
    use mm_core::fleet::ladder::LadderMode;

    let Some((pool, _guard)) = fresh_credits().await else {
        return;
    };
    sqlx::query(
        "INSERT INTO mm_rate_card (version, currency, unit, price_minor) VALUES (1, 'eur', 'egress_gb', 150)",
    )
    .execute(&pool)
    .await
    .expect("price");
    account(&pool, ALICE, 0, 2000).await;
    notice_row(
        &pool,
        ALICE,
        "a_kind_from_the_future",
        "Something this version does not know.",
        Some("2026-11-28T10:00:00Z"),
        None,
    )
    .await;

    let a = credits_for(
        Some(&pool),
        &credits_config(true, LadderMode::Degrade),
        ALICE,
        chrono::Utc::now(),
    )
    .await;
    assert!(a.enforced);
    assert!(a.notice.is_none(), "{a:?}");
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
