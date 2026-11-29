//! The low-balance ladder acting on real broadcasts (media path module 2).
//!
//! The rules (an account's standing, the notice kinds, when relays may stop) are
//! unit-tested in `mm-core`; the notice bookkeeping in `credit_notices.rs`. What needs
//! a database is the loop that puts them together: which stream has its relay delivery
//! stopped and when, that nothing is stopped before the streamer was told, that no
//! stream is ever ended and no recording ever stopped for balance reasons, and that the
//! statement of reasons exists when a restriction takes effect.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use mm_core::fleet::credit::{Account, CreditSettings};
use mm_core::fleet::ladder::LadderPolicy;
use mm_db::ladder_db::PgLadderDb;
use mm_fleet::credit_notices::RecordingNotifier;
use mm_fleet::credit_source::{AccountQuote, CreditSource};
use mm_fleet::ladder_loop::{
    ladder_tick, LadderActuator, LadderContext, LadderMode, LadderReport, LadderRules,
    RecordingActuator,
};
use sqlx::PgPool;
use tokio::sync::Mutex as AsyncMutex;

use mm_db::test_support::require_or_try_pool as try_pool;

const ALICE: &str = "@alice:example.org";
const BOB: &str = "@bob:example.org";

async fn ensure_migrations(pool: &PgPool) {
    static MIGRATIONS: OnceLock<AsyncMutex<bool>> = OnceLock::new();
    let cell = MIGRATIONS.get_or_init(|| AsyncMutex::new(false));
    let mut applied = cell.lock().await;
    if !*applied {
        mm_db::run_pg_migrations(pool)
            .await
            .expect("migrations should apply cleanly");
        *applied = true;
    }
}

fn ladder_lock() -> &'static AsyncMutex<()> {
    static LOCK: OnceLock<AsyncMutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| AsyncMutex::new(()))
}

async fn wipe(pool: &PgPool) {
    for t in [
        "mm_demotion_events",
        "mm_broadcast_demotion",
        "mm_credit_notices",
        "mm_streams",
        "mm_rooms",
    ] {
        sqlx::query(&format!("DELETE FROM {t}"))
            .execute(pool)
            .await
            .unwrap_or_else(|e| panic!("wipe {t}: {e}"));
    }
}

async fn live_broadcast(pool: &PgPool, broadcast: &str, host: &str) {
    let matrix_room_id = format!("!room-{broadcast}:example.org");
    sqlx::query("INSERT INTO mm_rooms (matrix_room_id) VALUES ($1) ON CONFLICT DO NOTHING")
        .bind(&matrix_room_id)
        .execute(pool)
        .await
        .expect("room");
    let room_id: i64 = sqlx::query_scalar("SELECT id FROM mm_rooms WHERE matrix_room_id = $1")
        .bind(&matrix_room_id)
        .fetch_one(pool)
        .await
        .expect("room id");
    sqlx::query(
        "INSERT INTO mm_streams (id, room_id, host_user_id, status)
         VALUES ($1, $2, $3, 'active') ON CONFLICT (id) DO NOTHING",
    )
    .bind(broadcast)
    .bind(room_id)
    .bind(host)
    .execute(pool)
    .await
    .expect("stream");
}

/// A ladder row as an earlier tick (or an earlier version of the rules) left it.
async fn seed_rung(pool: &PgPool, broadcast: &str, target: &str, applied: &str) {
    sqlx::query(
        "INSERT INTO mm_broadcast_demotion
             (broadcast_id, target_step, applied_step, balance_minor, projected_cost_minor)
         VALUES ($1, $2, $3, -200, 0)",
    )
    .bind(broadcast)
    .bind(target)
    .bind(applied)
    .execute(pool)
    .await
    .expect("seed rung");
}

/// An open notice as an earlier pass left it, delivered at `delivered_at`.
async fn seed_notice(pool: &PgPool, user: &str, kind: &str, delivered_at: DateTime<Utc>) {
    sqlx::query(
        "INSERT INTO mm_credit_notices (user_id, kind, message, position_minor, created_at, delivered_at)
         VALUES ($1, $2, 'an earlier notice', 0, $3, $3)",
    )
    .bind(user)
    .bind(kind)
    .bind(delivered_at)
    .execute(pool)
    .await
    .expect("seed notice");
}

/// A credit source the test drives directly, keyed by user, counting its calls.
#[derive(Default)]
struct FakeCredits {
    quotes: Mutex<HashMap<String, Result<Option<AccountQuote>, String>>>,
    calls: Mutex<Vec<String>>,
}

fn quote(account: Account, burn_minor_per_hour: i64) -> AccountQuote {
    AccountQuote {
        account,
        currency: "eur".to_owned(),
        ledger_minor: account.position_minor,
        owed_minor: 0,
        accruing_minor: 0,
        burn_minor_per_hour,
        relay_hour_price_minor: Some(1200),
    }
}

impl FakeCredits {
    fn account(&self, user: &str, account: Account, burn: i64) {
        self.quotes
            .lock()
            .unwrap()
            .insert(user.into(), Ok(Some(quote(account, burn))));
    }
    /// An ordinary account at `position`, burning `burn` an hour.
    fn set(&self, user: &str, position: i64, burn: i64) {
        self.account(
            user,
            Account {
                position_minor: position,
                keep_active: false,
                allowance_minor: None,
            },
            burn,
        );
    }
    fn keep_active(&self, user: &str, position: i64) {
        self.account(
            user,
            Account {
                position_minor: position,
                keep_active: true,
                allowance_minor: None,
            },
            0,
        );
    }
    fn no_account(&self, user: &str) {
        self.quotes.lock().unwrap().insert(user.into(), Ok(None));
    }
    fn fail(&self, user: &str, why: &str) {
        self.quotes
            .lock()
            .unwrap()
            .insert(user.into(), Err(why.into()));
    }
    fn asked(&self, user: &str) -> usize {
        self.calls.lock().unwrap().iter().filter(|u| *u == user).count()
    }
}

#[async_trait]
impl CreditSource for FakeCredits {
    async fn quote(
        &self,
        user_id: &str,
        _now: DateTime<Utc>,
    ) -> Result<Option<AccountQuote>, String> {
        self.calls.lock().unwrap().push(user_id.to_owned());
        self.quotes
            .lock()
            .unwrap()
            .get(user_id)
            .cloned()
            .unwrap_or_else(|| Err("no quote configured".into()))
    }
}

/// An actuator whose drain fails until told otherwise, recording every call.
#[derive(Default)]
struct FlakyDrain {
    calls: Mutex<Vec<String>>,
    drain_fails: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl LadderActuator for FlakyDrain {
    async fn stop_recording(&self, b: &str) -> Result<(), String> {
        self.calls.lock().unwrap().push(format!("stop_recording:{b}"));
        Ok(())
    }
    async fn drain_to_origin(&self, b: &str) -> Result<(), String> {
        self.calls.lock().unwrap().push(format!("drain_to_origin:{b}"));
        if self.drain_fails.load(Ordering::SeqCst) {
            Err("1 relay(s) still carry this stream".into())
        } else {
            Ok(())
        }
    }
    async fn resume_relays(&self, b: &str) -> Result<(), String> {
        self.calls.lock().unwrap().push(format!("resume_relays:{b}"));
        Ok(())
    }
    async fn end_with_slate(&self, b: &str, _: &str) -> Result<(), String> {
        self.calls.lock().unwrap().push(format!("end_with_slate:{b}"));
        Ok(())
    }
}

/// The lift statement for anything that is not the account's recovery, with the figures
/// `seed_rung` stores.
const RELEASED: &str = "The restrictions on this stream have been lifted. Your balance is \
                        -200 and your streams currently cost about 0 an hour (in minor \
                        currency units).";

/// Behaves like the real actuator: the drain marks the stream (the flag and the real
/// `mm_streams.relays_stopped_at` column) FIRST, then fails while a relay still feeds
/// it; resuming clears both.
struct RealisticActuator {
    pool: PgPool,
    calls: Mutex<Vec<String>>,
    marked: Mutex<std::collections::HashSet<String>>,
    still_feeding: std::sync::atomic::AtomicBool,
}

impl RealisticActuator {
    fn new(pool: &PgPool) -> Self {
        Self {
            pool: pool.clone(),
            calls: Mutex::default(),
            marked: Mutex::default(),
            still_feeding: std::sync::atomic::AtomicBool::new(true),
        }
    }
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl LadderActuator for RealisticActuator {
    async fn stop_recording(&self, b: &str) -> Result<(), String> {
        self.calls.lock().unwrap().push(format!("stop_recording:{b}"));
        Ok(())
    }
    async fn drain_to_origin(&self, b: &str) -> Result<(), String> {
        self.calls.lock().unwrap().push(format!("drain_to_origin:{b}"));
        self.marked.lock().unwrap().insert(b.to_owned());
        mm_fleet::relay_stop::stop_relays(&self.pool, b, Utc::now())
            .await
            .map_err(|e| e.to_string())?;
        if self.still_feeding.load(Ordering::SeqCst) {
            Err("1 relay(s) still carry this stream".into())
        } else {
            Ok(())
        }
    }
    async fn resume_relays(&self, b: &str) -> Result<(), String> {
        self.calls.lock().unwrap().push(format!("resume_relays:{b}"));
        self.marked.lock().unwrap().remove(b);
        mm_fleet::relay_stop::allow_relays(&self.pool, b)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    async fn end_with_slate(&self, b: &str, _: &str) -> Result<(), String> {
        self.calls.lock().unwrap().push(format!("end_with_slate:{b}"));
        Ok(())
    }
}

/// Is `mm_streams.relays_stopped_at` set for this stream?
async fn marker_set(pool: &PgPool, broadcast: &str) -> bool {
    let at: Option<DateTime<Utc>> =
        sqlx::query_scalar("SELECT relays_stopped_at FROM mm_streams WHERE id = $1")
            .bind(broadcast)
            .fetch_one(pool)
            .await
            .expect("marker");
    at.is_some()
}

/// The common start of the stuck-drain tests: Alice at the end of her allowance with
/// the stop long announced; the drain marks the stream and fails (a relay still feeds
/// it), so the stream is recorded at `stop_provisioning` with the marker set.
async fn a_drain_that_never_completed(pool: &PgPool, h: &Harness, a: &RealisticActuator, t0: DateTime<Utc>) {
    live_broadcast(pool, "b1", ALICE).await;
    seed_notice(pool, ALICE, "allowance_ended", t0 - minutes(60)).await;
    h.credits.set(ALICE, -200, 0);
    let r = h.tick_with(a, &degrade(), t0).await;
    assert_eq!(r.actuation_failures.len(), 1, "{:?}", r.actuation_failures);
    assert_eq!(a.calls(), vec!["drain_to_origin:b1".to_string()]);
    assert_eq!(applied_rung(pool, "b1").await, "stop_provisioning");
    assert!(marker_set(pool, "b1").await, "the drain marked the stream before failing");
}

struct Harness {
    pool: PgPool,
    db: PgLadderDb,
    credits: FakeCredits,
    actuator: RecordingActuator,
    notifier: RecordingNotifier,
}

impl Harness {
    fn new(pool: &PgPool) -> Self {
        Self {
            pool: pool.clone(),
            db: PgLadderDb::new(pool.clone()),
            credits: FakeCredits::default(),
            actuator: RecordingActuator::default(),
            notifier: RecordingNotifier::default(),
        }
    }

    async fn tick_with(
        &self,
        actuator: &dyn LadderActuator,
        rules: &LadderRules,
        now: DateTime<Utc>,
    ) -> LadderReport {
        let ctx = LadderContext {
            db: &self.db,
            notices: &self.pool,
            credits: &self.credits,
            actuator,
            notifier: &self.notifier,
        };
        ladder_tick(&ctx, rules, now).await.expect("tick")
    }

    async fn tick(&self, rules: &LadderRules, now: DateTime<Utc>) -> LadderReport {
        self.tick_with(&self.actuator, rules, now).await
    }

    fn calls(&self) -> Vec<String> {
        self.actuator.calls.lock().unwrap().clone()
    }

    fn messages(&self) -> Vec<String> {
        self.notifier
            .sent
            .lock()
            .unwrap()
            .iter()
            .map(|(_, text)| text.clone())
            .collect()
    }

    fn messages_containing(&self, needle: &str) -> usize {
        self.messages().iter().filter(|m| m.contains(needle)).count()
    }
}

/// Allowance 200, a 15-minute lead, no balance thresholds.
fn settings() -> CreditSettings {
    CreditSettings {
        notify_before_minutes: 15,
        notify_at_minor: vec![],
        minus_allowance_minor: 200,
        keep_active_threshold_minor: None,
    }
}

/// Billing on, the default policy, unless a test says otherwise.
fn rules(mode: LadderMode) -> LadderRules {
    LadderRules {
        billing_enabled: true,
        mode,
        settings: settings(),
        policy: LadderPolicy::default(),
        page_size: 100,
    }
}

fn degrade() -> LadderRules {
    rules(LadderMode::Degrade)
}

/// Whole seconds, so a timestamp written to Postgres (microseconds) reads back equal.
fn now_s() -> DateTime<Utc> {
    DateTime::<Utc>::from_timestamp(Utc::now().timestamp(), 0).unwrap()
}

fn minutes(n: i64) -> Duration {
    Duration::minutes(n)
}

/// `(target, applied, streak)`.
async fn rung(pool: &PgPool, broadcast: &str) -> Option<(String, String, i32)> {
    sqlx::query_as(
        "SELECT target_step, applied_step, milder_streak FROM mm_broadcast_demotion
          WHERE broadcast_id = $1",
    )
    .bind(broadcast)
    .fetch_optional(pool)
    .await
    .expect("rung")
}

async fn applied_rung(pool: &PgPool, broadcast: &str) -> String {
    rung(pool, broadcast).await.expect("a rung was recorded").1
}

/// `(kind, from, to, statement, delivered_at)`, oldest first.
type EventRow = (String, String, String, String, Option<DateTime<Utc>>);

async fn events(pool: &PgPool, broadcast: &str) -> Vec<EventRow> {
    sqlx::query_as(
        "SELECT kind, from_step, to_step, statement, delivered_at FROM mm_demotion_events
          WHERE broadcast_id = $1 ORDER BY id",
    )
    .bind(broadcast)
    .fetch_all(pool)
    .await
    .expect("events")
}

/// Only the statements of reasons (`applied` rows).
async fn statements(pool: &PgPool, broadcast: &str) -> Vec<EventRow> {
    events(pool, broadcast)
        .await
        .into_iter()
        .filter(|e| e.0 == "applied")
        .collect()
}

async fn notice_rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM mm_credit_notices")
        .fetch_one(pool)
        .await
        .expect("count notices")
}

async fn open_notice_rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM mm_credit_notices WHERE cleared_at IS NULL")
        .fetch_one(pool)
        .await
        .expect("count open notices")
}

macro_rules! pg_test {
    ($name:ident, $pool:ident, $body:block) => {
        #[tokio::test]
        async fn $name() {
            let Some($pool) = try_pool().await else {
                eprintln!(concat!("MM_DATABASE_URL not set — skipping ", stringify!($name)));
                return;
            };
            let _guard = ladder_lock().lock().await;
            ensure_migrations(&$pool).await;
            wipe(&$pool).await;
            $body
        }
    };
}

// ── Billing off ──────────────────────────────────────────────────────────────

pg_test!(with_billing_off_nothing_is_evaluated_and_an_applied_stop_is_lifted, pool, {
    live_broadcast(&pool, "b1", ALICE).await;
    seed_rung(&pool, "b1", "drain_to_origin", "drain_to_origin").await;
    let h = Harness::new(&pool);
    h.credits.set(ALICE, -200, 0);

    let r = h
        .tick(&LadderRules { billing_enabled: false, ..degrade() }, now_s())
        .await;

    assert_eq!(r.evaluated, 0);
    assert_eq!(h.calls(), vec!["resume_relays:b1".to_string()]);
    assert_eq!(applied_rung(&pool, "b1").await, "healthy");
    assert!(h.messages().is_empty(), "{:?}", h.messages());
    assert_eq!(h.credits.asked(ALICE), 0, "with billing off nobody is judged");
    let st = statements(&pool, "b1").await;
    assert_eq!(st.len(), 1);
    assert_eq!((st[0].1.as_str(), st[0].2.as_str()), ("drain_to_origin", "healthy"));
    assert_eq!(st[0].3, RELEASED, "billing off is not a recovery");
    assert_eq!(st[0].4, None, "the loop never stamps a lift delivered");
});

// ── Who is judged ────────────────────────────────────────────────────────────

pg_test!(a_host_without_an_account_is_left_alone_without_a_warning, pool, {
    live_broadcast(&pool, "b1", ALICE).await;
    let h = Harness::new(&pool);
    h.credits.no_account(ALICE);

    let r = h.tick(&degrade(), now_s()).await;

    assert_eq!(r.not_on_credits, 1);
    assert!(r.unpriceable.is_empty(), "{:?}", r.unpriceable);
    assert!(h.calls().is_empty(), "{:?}", h.calls());
    assert!(h.messages().is_empty(), "{:?}", h.messages());
    assert!(rung(&pool, "b1").await.is_none(), "nothing is recorded for her");
});

pg_test!(an_account_that_cannot_be_priced_is_skipped_never_demoted, pool, {
    live_broadcast(&pool, "b1", ALICE).await;
    let h = Harness::new(&pool);
    h.credits
        .fail(ALICE, "rate card 3 has no relay_hour price, and relays are serving her");

    let r = h.tick(&degrade(), now_s()).await;

    assert_eq!(r.unpriceable.len(), 1);
    assert_eq!(r.unpriceable[0].0, "b1");
    assert!(r.unpriceable[0].1.contains("relay_hour"), "{:?}", r.unpriceable);
    assert!(h.calls().is_empty(), "{:?}", h.calls());
    assert!(h.messages().is_empty(), "{:?}", h.messages());
    assert!(rung(&pool, "b1").await.is_none());
});

// ── Above zero ───────────────────────────────────────────────────────────────

pg_test!(fifteen_minutes_of_credits_left_is_one_warning_and_no_restriction, pool, {
    live_broadcast(&pool, "b1", ALICE).await;
    let h = Harness::new(&pool);
    h.credits.set(ALICE, 300, 1200);
    let t0 = now_s();

    h.tick(&degrade(), t0).await;
    assert_eq!(h.messages().len(), 1, "{:?}", h.messages());
    assert_eq!(h.messages_containing("about 15 more minutes"), 1, "{:?}", h.messages());

    h.tick(&degrade(), t0 + minutes(1)).await;
    assert_eq!(h.messages().len(), 1, "a warning is sent once: {:?}", h.messages());
    assert!(h.calls().is_empty(), "{:?}", h.calls());
    assert_eq!(applied_rung(&pool, "b1").await, "healthy");
});

// ── Inside the allowance ─────────────────────────────────────────────────────

pg_test!(below_zero_inside_the_allowance_the_stream_carries_on, pool, {
    live_broadcast(&pool, "b1", ALICE).await;
    let h = Harness::new(&pool);
    h.credits.set(ALICE, -50, 0);

    h.tick(&degrade(), now_s()).await;

    assert_eq!(applied_rung(&pool, "b1").await, "stop_provisioning");
    assert!(h.calls().is_empty(), "{:?}", h.calls());
    assert_eq!(h.messages().len(), 1, "{:?}", h.messages());
    assert_eq!(h.messages_containing("below zero"), 1, "{:?}", h.messages());
});

// ── The end of the allowance ─────────────────────────────────────────────────

pg_test!(relay_delivery_stops_fifteen_minutes_after_it_was_announced_not_before, pool, {
    live_broadcast(&pool, "b1", ALICE).await;
    let h = Harness::new(&pool);
    h.credits.set(ALICE, -200, 1200);
    let t0 = now_s();

    let r = h.tick(&degrade(), t0).await;
    assert_eq!(h.messages().len(), 1, "{:?}", h.messages());
    assert_eq!(h.messages_containing("in about 15 minutes"), 1, "{:?}", h.messages());
    assert!(h.calls().is_empty(), "{:?}", h.calls());
    assert_eq!(r.waiting_for_notice, vec!["b1".to_string()]);
    assert!(r.withheld.is_empty(), "waiting for the notice is not withholding");
    assert_ne!(applied_rung(&pool, "b1").await, "drain_to_origin");

    let r = h.tick(&degrade(), t0 + minutes(14)).await;
    assert!(h.calls().is_empty(), "stopped a minute early: {:?}", h.calls());
    assert_eq!(r.waiting_for_notice, vec!["b1".to_string()]);

    let r = h.tick(&degrade(), t0 + minutes(15)).await;
    assert_eq!(h.calls(), vec!["drain_to_origin:b1".to_string()]);
    assert!(r.waiting_for_notice.is_empty());
    assert_eq!(applied_rung(&pool, "b1").await, "drain_to_origin");
    let drained: Vec<EventRow> = statements(&pool, "b1")
        .await
        .into_iter()
        .filter(|e| e.2 == "drain_to_origin")
        .collect();
    assert_eq!(drained.len(), 1);
    assert_eq!(
        drained[0].4,
        Some(t0 + minutes(15)),
        "the notice delivered first is the statement of reasons"
    );
    assert!(drained[0].3.contains("The stream is not ended."), "{}", drained[0].3);
    assert_eq!(h.messages().len(), 1, "and no second message: {:?}", h.messages());
});

pg_test!(an_announcement_already_fifteen_minutes_old_lets_the_stop_apply_at_once, pool, {
    live_broadcast(&pool, "b1", ALICE).await;
    let t0 = now_s();
    seed_notice(&pool, ALICE, "allowance_time", t0 - minutes(16)).await;
    let h = Harness::new(&pool);
    h.credits.set(ALICE, -200, 1200);

    let r = h.tick(&degrade(), t0).await;

    assert_eq!(h.calls(), vec!["drain_to_origin:b1".to_string()]);
    assert!(r.waiting_for_notice.is_empty());
    assert_eq!(h.messages().len(), 1, "{:?}", h.messages());
    assert_eq!(h.messages_containing("within a minute"), 1, "{:?}", h.messages());
});

pg_test!(a_message_that_cannot_be_delivered_stops_nothing, pool, {
    live_broadcast(&pool, "b1", ALICE).await;
    let h = Harness::new(&pool);
    h.credits.set(ALICE, -200, 1200);
    h.notifier.failing.store(true, Ordering::SeqCst);
    let t0 = now_s();

    for t in [t0, t0 + minutes(20)] {
        let r = h.tick(&degrade(), t).await;
        assert!(h.calls().is_empty(), "stopped on an undelivered notice: {:?}", h.calls());
        assert!(!r.notice_failures.is_empty(), "the failure is reported");
        assert_eq!(r.notice_failures[0].0, ALICE);
        assert_eq!(r.waiting_for_notice, vec!["b1".to_string()]);
    }
    assert!(h.messages().is_empty());
    let imposed = statements(&pool, "b1").await;
    assert_eq!(imposed.len(), 1);
    assert_eq!(imposed[0].2, "stop_provisioning");
    assert_eq!(imposed[0].4, None, "imposed while its notice was undelivered: not delivered");

    h.notifier.failing.store(false, Ordering::SeqCst);
    let t1 = t0 + minutes(30);
    let r = h.tick(&degrade(), t1).await;
    assert_eq!(h.messages().len(), 1, "{:?}", h.messages());
    assert_eq!(h.messages_containing("in about 15 minutes"), 1, "{:?}", h.messages());
    assert_eq!(r.notices_sent, vec![(ALICE.to_string(), "allowance_ended".to_string())]);
    assert!(h.calls().is_empty(), "the lead runs from the delivery: {:?}", h.calls());

    h.tick(&degrade(), t1 + minutes(15)).await;
    assert_eq!(h.calls(), vec!["drain_to_origin:b1".to_string()]);
});

// ── Keep-active accounts ─────────────────────────────────────────────────────

pg_test!(a_keep_active_account_below_zero_is_served_and_only_notified, pool, {
    live_broadcast(&pool, "b1", ALICE).await;
    let h = Harness::new(&pool);
    h.credits.keep_active(ALICE, -5000);

    h.tick(&degrade(), now_s()).await;

    assert_eq!(applied_rung(&pool, "b1").await, "healthy");
    assert!(h.calls().is_empty(), "{:?}", h.calls());
    assert_eq!(h.messages().len(), 1, "{:?}", h.messages());
    assert_eq!(h.messages_containing("set to stay active"), 1, "{:?}", h.messages());
});

pg_test!(a_keep_active_account_past_its_threshold_is_treated_as_any_other, pool, {
    live_broadcast(&pool, "b1", ALICE).await;
    let t0 = now_s();
    seed_notice(&pool, ALICE, "allowance_time", t0 - minutes(16)).await;
    let h = Harness::new(&pool);
    h.credits.keep_active(ALICE, -1000);
    let mut r = degrade();
    r.settings.keep_active_threshold_minor = Some(1000);

    h.tick(&r, t0).await;

    assert_eq!(h.calls(), vec!["drain_to_origin:b1".to_string()]);
    assert_eq!(applied_rung(&pool, "b1").await, "drain_to_origin");
});

// ── The modes ────────────────────────────────────────────────────────────────

pg_test!(observe_records_the_decision_and_sends_nothing, pool, {
    live_broadcast(&pool, "b1", ALICE).await;
    let h = Harness::new(&pool);
    h.credits.set(ALICE, -200, 1200);

    let r = h.tick(&rules(LadderMode::Observe), now_s()).await;

    let (target, applied, _) = rung(&pool, "b1").await.expect("a rung was recorded");
    assert_eq!((target.as_str(), applied.as_str()), ("drain_to_origin", "healthy"));
    assert!(h.messages().is_empty(), "{:?}", h.messages());
    assert_eq!(notice_rows(&pool).await, 0, "observe writes no notice");
    assert!(h.calls().is_empty(), "{:?}", h.calls());
    assert!(r.waiting_for_notice.is_empty());
    let ev = events(&pool, "b1").await;
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].0, "decision", "a forecast is not a statement to the broadcaster");
});

pg_test!(switching_to_observe_lifts_an_applied_stop, pool, {
    live_broadcast(&pool, "b1", ALICE).await;
    seed_rung(&pool, "b1", "drain_to_origin", "drain_to_origin").await;
    let h = Harness::new(&pool);
    h.credits.set(ALICE, -200, 1200);

    h.tick(&rules(LadderMode::Observe), now_s()).await;

    assert_eq!(h.calls(), vec!["resume_relays:b1".to_string()]);
    assert_eq!(applied_rung(&pool, "b1").await, "healthy");
    assert!(h.messages().is_empty(), "{:?}", h.messages());
    let lift = statements(&pool, "b1").await.pop().expect("the lift's statement");
    assert_eq!(
        lift.3,
        "The restrictions on this stream have been lifted. Your balance is -200 and your \
         streams currently cost about 1200 an hour (in minor currency units).",
        "observe is not a recovery"
    );
    assert_eq!(lift.4, None, "the loop never stamps a lift delivered");
});

pg_test!(full_never_ends_a_stream, pool, {
    live_broadcast(&pool, "b1", ALICE).await;
    let t0 = now_s();
    seed_notice(&pool, ALICE, "allowance_ended", t0 - minutes(60)).await;
    let h = Harness::new(&pool);
    h.credits.set(ALICE, -1_000_000, 1200);

    for i in 0..3 {
        h.tick(&rules(LadderMode::Full), t0 + minutes(i)).await;
    }

    assert!(
        !h.calls().iter().any(|c| c.starts_with("end_with_slate")),
        "{:?}",
        h.calls()
    );
    assert_eq!(h.calls(), vec!["drain_to_origin:b1".to_string()]);
    let (target, applied, _) = rung(&pool, "b1").await.unwrap();
    assert_eq!((target.as_str(), applied.as_str()), ("drain_to_origin", "drain_to_origin"));
});

pg_test!(a_stream_past_its_allowance_keeps_its_recording, pool, {
    live_broadcast(&pool, "b1", ALICE).await;
    let t0 = now_s();
    seed_notice(&pool, ALICE, "allowance_ended", t0 - minutes(60)).await;
    let h = Harness::new(&pool);
    h.credits.set(ALICE, -200, 1200);

    for i in 0..3 {
        h.tick(&degrade(), t0 + minutes(i)).await;
    }

    assert!(
        !h.calls().iter().any(|c| c.starts_with("stop_recording")),
        "{:?}",
        h.calls()
    );
    assert_eq!(h.calls(), vec!["drain_to_origin:b1".to_string()]);
});

// ── Recovery ─────────────────────────────────────────────────────────────────

pg_test!(a_top_up_lifts_the_stop_after_the_dwell_and_says_so_once, pool, {
    live_broadcast(&pool, "b1", ALICE).await;
    seed_rung(&pool, "b1", "drain_to_origin", "drain_to_origin").await;
    let t0 = now_s();
    seed_notice(&pool, ALICE, "allowance_ended", t0 - minutes(30)).await;
    let h = Harness::new(&pool);
    h.credits.set(ALICE, 500, 0);

    for i in 0..3 {
        h.tick(&degrade(), t0 + minutes(i)).await;
        assert!(
            !h.calls().contains(&"resume_relays:b1".to_string()),
            "resumed on tick {}, before the dwell",
            i + 1
        );
        assert_eq!(applied_rung(&pool, "b1").await, "drain_to_origin");
    }

    h.tick(&degrade(), t0 + minutes(3)).await;
    assert!(h.calls().contains(&"resume_relays:b1".to_string()), "{:?}", h.calls());
    assert_eq!(applied_rung(&pool, "b1").await, "healthy");
    let lift = statements(&pool, "b1").await.pop().expect("the lift's statement");
    assert_eq!((lift.1.as_str(), lift.2.as_str()), ("drain_to_origin", "healthy"));
    assert_eq!(
        lift.3,
        "Your balance covers your streams again, and the restrictions on this stream have \
         been lifted. Your balance is 500 and your streams currently cost about 0 an hour \
         (in minor currency units).",
        "a recovery keeps the recovery text"
    );
    assert_eq!(lift.4, None, "the loop never stamps a lift delivered");
    assert_eq!(h.messages_containing("have been lifted"), 1, "{:?}", h.messages());
    assert_eq!(h.messages().len(), 1, "{:?}", h.messages());
});

pg_test!(two_live_streams_of_one_account_are_one_account, pool, {
    live_broadcast(&pool, "b1", ALICE).await;
    live_broadcast(&pool, "b2", ALICE).await;
    let t0 = now_s();
    seed_notice(&pool, ALICE, "allowance_time", t0 - minutes(16)).await;
    let h = Harness::new(&pool);
    h.credits.set(ALICE, -200, 1200);

    // A page of one: her second stream is met on the next page, and is still the
    // same account in the same tick.
    let r = h.tick(&LadderRules { page_size: 1, ..degrade() }, t0).await;

    assert_eq!(r.evaluated, 2);
    assert_eq!(h.credits.asked(ALICE), 1, "one quote per account per tick");
    assert_eq!(h.messages().len(), 1, "{:?}", h.messages());
    assert_eq!(h.messages_containing("end of its allowance"), 1, "{:?}", h.messages());
    assert_eq!(
        h.calls(),
        vec!["drain_to_origin:b1".to_string(), "drain_to_origin:b2".to_string()]
    );
});

// ── Settling, retrying, paging, the gauge ────────────────────────────────────

// An account at the end of its allowance tops up to inside it: the stop is lifted
// after the dwell and the stream is left on stop_provisioning.
pg_test!(back_inside_the_allowance_the_stop_is_lifted_after_the_dwell, pool, {
    live_broadcast(&pool, "b1", ALICE).await;
    let t0 = now_s();
    seed_notice(&pool, ALICE, "allowance_ended", t0 - minutes(30)).await;
    let h = Harness::new(&pool);
    h.credits.set(ALICE, -200, 0);
    h.tick(&degrade(), t0).await;
    assert_eq!(applied_rung(&pool, "b1").await, "drain_to_origin");

    h.credits.set(ALICE, -50, 0);
    for i in 1..=3 {
        h.tick(&degrade(), t0 + minutes(i)).await;
        assert_eq!(applied_rung(&pool, "b1").await, "drain_to_origin", "tick {i}");
    }
    h.tick(&degrade(), t0 + minutes(4)).await;
    let (target, applied, _) = rung(&pool, "b1").await.unwrap();
    assert_eq!((target.as_str(), applied.as_str()), ("stop_provisioning", "stop_provisioning"));
    assert_eq!(
        h.calls(),
        vec!["drain_to_origin:b1".to_string(), "resume_relays:b1".to_string()]
    );
});

// A drain not yet applied is never applied once the account has left the end of its
// allowance, even while the dwell still holds the target there.
pg_test!(a_drain_still_waiting_is_dropped_when_the_account_recovers, pool, {
    live_broadcast(&pool, "b1", ALICE).await;
    let t0 = now_s();
    // Announced five minutes before t0, and still open after the top-up (seven minutes
    // to the floor is inside the lead), so the lead has passed by t0 + 10.
    seed_notice(&pool, ALICE, "allowance_time", t0 - minutes(5)).await;
    let h = Harness::new(&pool);
    h.credits.set(ALICE, -200, 1200);
    let r = h.tick(&degrade(), t0).await;
    assert_eq!(r.waiting_for_notice, vec!["b1".to_string()]);
    assert!(h.calls().is_empty());

    h.credits.set(ALICE, -50, 1200);
    for i in 0..4 {
        let r = h.tick(&degrade(), t0 + minutes(10 + i)).await;
        assert!(r.waiting_for_notice.is_empty(), "tick {i}");
        let (target, _, _) = rung(&pool, "b1").await.unwrap();
        let held = if i < 3 { "drain_to_origin" } else { "stop_provisioning" };
        assert_eq!(target, held, "the dwell holds the target for three ticks (tick {i})");
    }
    assert!(h.calls().is_empty(), "{:?}", h.calls());
    let (target, applied, _) = rung(&pool, "b1").await.unwrap();
    assert_eq!((target.as_str(), applied.as_str()), ("stop_provisioning", "stop_provisioning"));
});

// Rows written under the old rule (quality reduced, recording stopped, a stream
// targeted for ending) settle to what the credit rules compute, with no call the
// policy forbids.
pg_test!(rows_from_the_old_rule_settle_without_a_forbidden_call, pool, {
    live_broadcast(&pool, "b1", ALICE).await;
    live_broadcast(&pool, "b2", ALICE).await;
    live_broadcast(&pool, "b3", BOB).await;
    live_broadcast(&pool, "b4", BOB).await;
    seed_rung(&pool, "b1", "reduce_quality", "reduce_quality").await;
    seed_rung(&pool, "b2", "end_with_slate", "drain_to_origin").await;
    seed_rung(&pool, "b3", "end_with_slate", "healthy").await;
    seed_rung(&pool, "b4", "end_with_slate", "end_with_slate").await;
    let h = Harness::new(&pool);
    h.credits.set(ALICE, -50, 0);
    h.credits.set(BOB, 500, 0);
    let t0 = now_s();

    for i in 0..5 {
        h.tick(&rules(LadderMode::Full), t0 + minutes(i)).await;
    }

    let calls = h.calls();
    assert!(
        !calls.iter().any(|c| c.starts_with("end_with_slate")
            || c.starts_with("stop_recording")
            || c.starts_with("drain_to_origin")),
        "{calls:?}"
    );
    assert_eq!(calls, vec!["resume_relays:b2".to_string(), "resume_relays:b4".to_string()]);
    for (b, want) in [
        ("b1", "stop_provisioning"),
        ("b2", "stop_provisioning"),
        ("b3", "healthy"),
        ("b4", "healthy"),
    ] {
        let (target, applied, _) = rung(&pool, b).await.unwrap();
        assert_eq!((target.as_str(), applied.as_str()), (want, want), "{b}");
    }
});

// A failed drain is retried, and the stream is recorded as only as far down as it is.
pg_test!(a_failed_drain_is_retried_on_the_next_tick, pool, {
    live_broadcast(&pool, "b1", ALICE).await;
    let t0 = now_s();
    seed_notice(&pool, ALICE, "allowance_ended", t0 - minutes(60)).await;
    let h = Harness::new(&pool);
    h.credits.set(ALICE, -200, 0);
    let flaky = FlakyDrain::default();
    flaky.drain_fails.store(true, Ordering::SeqCst);

    let r = h.tick_with(&flaky, &degrade(), t0).await;
    assert_eq!(r.actuation_failures.len(), 1, "{:?}", r.actuation_failures);
    let (target, applied, _) = rung(&pool, "b1").await.unwrap();
    assert_eq!((target.as_str(), applied.as_str()), ("drain_to_origin", "stop_provisioning"));

    flaky.drain_fails.store(false, Ordering::SeqCst);
    h.tick_with(&flaky, &degrade(), t0 + minutes(1)).await;
    assert_eq!(
        *flaky.calls.lock().unwrap(),
        vec!["drain_to_origin:b1".to_string(), "drain_to_origin:b1".to_string()]
    );
    assert_eq!(applied_rung(&pool, "b1").await, "drain_to_origin");
    let st: Vec<String> = statements(&pool, "b1").await.into_iter().map(|e| e.2).collect();
    assert_eq!(st, vec!["stop_provisioning".to_string(), "drain_to_origin".to_string()]);
});

pg_test!(an_unchanged_rung_issues_no_further_statement, pool, {
    live_broadcast(&pool, "b1", ALICE).await;
    let t0 = now_s();
    seed_notice(&pool, ALICE, "allowance_ended", t0 - minutes(60)).await;
    let h = Harness::new(&pool);
    h.credits.set(ALICE, -200, 0);

    for i in 0..4 {
        h.tick(&degrade(), t0 + minutes(i)).await;
    }

    assert_eq!(statements(&pool, "b1").await.len(), 1, "one applied change, one statement");
    assert_eq!(events(&pool, "b1").await.len(), 2, "plus its one decision");
    assert_eq!(h.calls(), vec!["drain_to_origin:b1".to_string()], "applied once");
});

pg_test!(every_live_broadcast_is_evaluated_however_small_the_page, pool, {
    for (b, host) in [("b1", ALICE), ("b2", BOB), ("b3", ALICE), ("b4", BOB), ("b5", ALICE)] {
        live_broadcast(&pool, b, host).await;
    }
    let h = Harness::new(&pool);
    h.credits.set(ALICE, -50, 0);
    h.credits.set(BOB, -50, 0);

    let r = h.tick(&LadderRules { page_size: 2, ..degrade() }, now_s()).await;

    assert_eq!(r.evaluated, 5, "a page size of 2 must still reach all five");
    for b in ["b1", "b2", "b3", "b4", "b5"] {
        assert_eq!(applied_rung(&pool, b).await, "stop_provisioning", "{b}");
    }
    assert_eq!((h.credits.asked(ALICE), h.credits.asked(BOB)), (1, 1));
});

pg_test!(an_ended_broadcast_is_not_evaluated, pool, {
    live_broadcast(&pool, "b1", ALICE).await;
    sqlx::query("UPDATE mm_streams SET status = 'ended' WHERE id = 'b1'")
        .execute(&pool)
        .await
        .expect("end it");
    let h = Harness::new(&pool);
    h.credits.set(ALICE, -200, 0);

    let r = h.tick(&degrade(), now_s()).await;
    assert_eq!(r.evaluated, 0);
    assert_eq!(h.credits.asked(ALICE), 0);
    assert!(h.calls().is_empty());
});

pg_test!(the_rung_gauge_counts_only_live_broadcasts, pool, {
    live_broadcast(&pool, "b1", ALICE).await;
    live_broadcast(&pool, "b2", BOB).await;
    let h = Harness::new(&pool);
    h.credits.set(ALICE, 5_000, 0);
    h.credits.set(BOB, -50, 0);
    h.tick(&rules(LadderMode::Observe), now_s()).await;
    sqlx::query("UPDATE mm_streams SET status = 'ended' WHERE id = 'b1'")
        .execute(&pool)
        .await
        .expect("end b1");

    let mut counts = h.db.live_step_counts().await.expect("counts");
    counts.sort();
    assert_eq!(
        counts,
        vec![
            ("applied".to_string(), "healthy".to_string(), 1),
            ("target".to_string(), "stop_provisioning".to_string(), 1),
        ],
        "only b2 is live: observe leaves it applied-healthy with a stop_provisioning forecast"
    );
});

// ── Fix round 1: the marker never outlives its reason ─────────────────────────

pg_test!(a_top_up_after_a_drain_that_never_completed_still_resumes_relays, pool, {
    let h = Harness::new(&pool);
    let a = RealisticActuator::new(&pool);
    let t0 = now_s();
    a_drain_that_never_completed(&pool, &h, &a, t0).await;

    h.credits.set(ALICE, 500, 0);
    for i in 1..=4 {
        h.tick_with(&a, &degrade(), t0 + minutes(i)).await;
    }

    assert!(a.calls().contains(&"resume_relays:b1".to_string()), "{:?}", a.calls());
    assert!(!marker_set(&pool, "b1").await, "the marker outlived the stop");
    assert_eq!(applied_rung(&pool, "b1").await, "healthy");
});

pg_test!(switching_billing_off_resumes_relays_even_when_the_drain_never_completed, pool, {
    let h = Harness::new(&pool);
    let a = RealisticActuator::new(&pool);
    let t0 = now_s();
    a_drain_that_never_completed(&pool, &h, &a, t0).await;

    h.tick_with(&a, &LadderRules { billing_enabled: false, ..degrade() }, t0 + minutes(1))
        .await;

    assert!(a.calls().contains(&"resume_relays:b1".to_string()), "{:?}", a.calls());
    assert!(!marker_set(&pool, "b1").await, "the marker outlived billing");
    assert_eq!(applied_rung(&pool, "b1").await, "healthy");
});

pg_test!(switching_to_observe_resumes_relays_even_when_the_drain_never_completed, pool, {
    let h = Harness::new(&pool);
    let a = RealisticActuator::new(&pool);
    let t0 = now_s();
    a_drain_that_never_completed(&pool, &h, &a, t0).await;

    h.tick_with(&a, &rules(LadderMode::Observe), t0 + minutes(1)).await;

    assert!(a.calls().contains(&"resume_relays:b1".to_string()), "{:?}", a.calls());
    assert!(!marker_set(&pool, "b1").await, "the marker outlived the mode");
    assert_eq!(applied_rung(&pool, "b1").await, "healthy");
});

pg_test!(a_marker_left_by_a_crash_is_cleared_when_nothing_calls_for_it, pool, {
    live_broadcast(&pool, "b1", ALICE).await;
    mm_fleet::relay_stop::stop_relays(&pool, "b1", now_s()).await.expect("mark by hand");
    assert!(rung(&pool, "b1").await.is_none(), "no demotion row at all");
    let h = Harness::new(&pool);
    let a = RealisticActuator::new(&pool);
    h.credits.set(ALICE, 500, 0);

    h.tick_with(&a, &degrade(), now_s()).await;

    assert_eq!(a.calls(), vec!["resume_relays:b1".to_string()]);
    assert!(!marker_set(&pool, "b1").await);
});

/// Shared by the two "the host is no longer judged" tests.
async fn an_applied_stop_is_lifted_once_the_host_is_not_judged(
    pool: &PgPool,
    h: &Harness,
    check: impl Fn(&LadderReport),
) {
    live_broadcast(pool, "b1", ALICE).await;
    seed_rung(pool, "b1", "drain_to_origin", "drain_to_origin").await;
    mm_fleet::relay_stop::stop_relays(pool, "b1", now_s()).await.expect("mark");
    let a = RealisticActuator::new(pool);
    let t0 = now_s();

    for i in 0..3 {
        let r = h.tick_with(&a, &degrade(), t0 + minutes(i)).await;
        check(&r);
        assert!(a.calls().is_empty(), "lifted before the dwell, tick {}: {:?}", i + 1, a.calls());
        assert_eq!(applied_rung(pool, "b1").await, "drain_to_origin");
    }
    let r = h.tick_with(&a, &degrade(), t0 + minutes(3)).await;
    check(&r);
    assert_eq!(a.calls(), vec!["resume_relays:b1".to_string()]);
    assert!(!marker_set(pool, "b1").await);
    assert_eq!(applied_rung(pool, "b1").await, "healthy");
    let lift = statements(pool, "b1").await.pop().expect("the lift's statement");
    assert_eq!((lift.1.as_str(), lift.2.as_str()), ("drain_to_origin", "healthy"));
    assert_eq!(lift.3, RELEASED);
    assert_eq!(lift.4, None);
    assert!(h.messages().is_empty(), "{:?}", h.messages());
}

pg_test!(an_applied_stop_is_lifted_when_the_account_can_no_longer_be_priced, pool, {
    let h = Harness::new(&pool);
    h.credits.fail(ALICE, "rate card 3 has no relay_hour price, and relays are serving her");
    an_applied_stop_is_lifted_once_the_host_is_not_judged(&pool, &h, |r| {
        assert_eq!(r.unpriceable.len(), 1, "{:?}", r.unpriceable);
        assert_eq!(r.unpriceable[0].0, "b1");
    })
    .await;
});

pg_test!(an_applied_stop_is_lifted_when_the_host_has_no_account, pool, {
    let h = Harness::new(&pool);
    h.credits.no_account(ALICE);
    an_applied_stop_is_lifted_once_the_host_is_not_judged(&pool, &h, |r| {
        assert_eq!(r.not_on_credits, 1);
        assert!(r.unpriceable.is_empty(), "{:?}", r.unpriceable);
    })
    .await;
});

pg_test!(one_failed_quote_does_not_lift_a_stop, pool, {
    live_broadcast(&pool, "b1", ALICE).await;
    seed_rung(&pool, "b1", "drain_to_origin", "drain_to_origin").await;
    mm_fleet::relay_stop::stop_relays(&pool, "b1", now_s()).await.expect("mark");
    let t0 = now_s();
    seed_notice(&pool, ALICE, "allowance_ended", t0 - minutes(60)).await;
    let h = Harness::new(&pool);
    let a = RealisticActuator::new(&pool);
    a.still_feeding.store(false, Ordering::SeqCst);

    h.credits.fail(ALICE, "reading the wallet failed: connection reset");
    h.tick_with(&a, &degrade(), t0).await;
    h.credits.set(ALICE, -200, 0);
    for i in 1..=3 {
        h.tick_with(&a, &degrade(), t0 + minutes(i)).await;
    }

    assert!(!a.calls().iter().any(|c| c.starts_with("resume_relays")), "{:?}", a.calls());
    assert!(marker_set(&pool, "b1").await);
    assert_eq!(applied_rung(&pool, "b1").await, "drain_to_origin");
});

// The gauge counts restrictions imposed without a delivered notice, never lifts.
pg_test!(the_undelivered_gauge_counts_only_imposed_restrictions, pool, {
    use mm_db::ladder_db::{DemotionEvent, Evaluation, EventKind};
    live_broadcast(&pool, "b1", ALICE).await;
    let db = PgLadderDb::new(pool.clone());
    let event = |from: &str, to: &str| DemotionEvent {
        kind: EventKind::Applied,
        from_step: from.into(),
        to_step: to.into(),
        statement: "a statement about the balance".into(),
        delivered_at: None,
    };
    db.record(
        &Evaluation {
            broadcast_id: "b1".into(),
            user_id: ALICE.into(),
            target_step: "healthy".into(),
            applied_step: "healthy".into(),
            target_changed: false,
            milder_streak: 0,
            balance_minor: 0,
            projected_cost_minor: 0,
            events: vec![
                event("healthy", "drain_to_origin"),
                event("drain_to_origin", "healthy"),
            ],
        },
        now_s(),
    )
    .await
    .expect("record");

    assert_eq!(db.undelivered_statements().await.expect("count"), 1);
});

// ── Final fix wave F2: open notices do not survive a time the rules were off ──

/// A delivered `allowance_ended` notice two days old is still open; `off` is a tick
/// with the rules not in force. It closes the row, so when the rules are back the
/// streamer is warned afresh and the lead runs from that new warning.
async fn an_old_announcement_is_closed_by(pool: &PgPool, off: LadderRules) {
    live_broadcast(pool, "b1", ALICE).await;
    let t0 = now_s();
    seed_notice(pool, ALICE, "allowance_ended", t0 - Duration::days(2)).await;
    let h = Harness::new(pool);
    h.credits.set(ALICE, -200, 1200);

    let r = h.tick(&off, t0).await;
    assert!(r.actuation_failures.is_empty(), "{:?}", r.actuation_failures);
    assert_eq!(open_notice_rows(pool).await, 0, "the old announcement is closed");
    assert!(h.messages().is_empty(), "{:?}", h.messages());

    let r = h.tick(&degrade(), t0 + minutes(1)).await;
    assert_eq!(h.messages().len(), 1, "a new notice: {:?}", h.messages());
    assert_eq!(h.messages_containing("in about 15 minutes"), 1, "{:?}", h.messages());
    assert_eq!(r.notices_sent, vec![(ALICE.to_string(), "allowance_ended".to_string())]);
    assert!(
        !h.calls().iter().any(|c| c.starts_with("drain_to_origin")),
        "relays stopped on the old announcement: {:?}",
        h.calls()
    );
    assert_eq!(r.waiting_for_notice, vec!["b1".to_string()]);
}

pg_test!(an_old_announcement_does_not_count_after_the_rules_were_off, pool, {
    an_old_announcement_is_closed_by(&pool, rules(LadderMode::Observe)).await;
});

pg_test!(an_old_announcement_does_not_count_after_billing_was_off, pool, {
    an_old_announcement_is_closed_by(&pool, LadderRules { billing_enabled: false, ..degrade() })
        .await;
});

// Final fix wave S8. A lift whose account is not above zero is not a recovery: a
// keep-active flag set on an account in debt lifts the stop, but the balance does not
// "cover your streams again".
pg_test!(a_lift_for_an_account_in_debt_says_only_that_it_lifts, pool, {
    live_broadcast(&pool, "b1", ALICE).await;
    seed_rung(&pool, "b1", "drain_to_origin", "drain_to_origin").await;
    let h = Harness::new(&pool);
    h.credits.keep_active(ALICE, -200);
    let t0 = now_s();

    for i in 0..3 {
        h.tick(&degrade(), t0 + minutes(i)).await;
        assert_eq!(applied_rung(&pool, "b1").await, "drain_to_origin", "tick {}", i + 1);
    }
    h.tick(&degrade(), t0 + minutes(3)).await;

    assert_eq!(applied_rung(&pool, "b1").await, "healthy");
    let lift = statements(&pool, "b1").await.pop().expect("the lift's statement");
    assert_eq!((lift.1.as_str(), lift.2.as_str()), ("drain_to_origin", "healthy"));
    assert_eq!(lift.3, RELEASED, "a position of -200 is not a recovery");
});
