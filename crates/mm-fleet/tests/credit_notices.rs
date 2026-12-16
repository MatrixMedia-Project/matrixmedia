//! Credit notices against a real database (media path module 2).
//!
//! Which notice is in force, due or cleared is unit-tested in mm-core; the texts in
//! the module. This is for the bookkeeping: one open row per kind, delivery recorded
//! only when the notifier accepted, retries from the stored message, the restored
//! message once, and when the stop counts as announced.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use mm_core::fleet::credit::{Account, CreditSettings};
use mm_fleet::credit_notices::{CreditNotifier, RecordingNotifier, notice_pass};
use mm_fleet::credit_source::AccountQuote;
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
fn file_lock() -> &'static AsyncMutex<()> {
    static LOCK: OnceLock<AsyncMutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| AsyncMutex::new(()))
}
async fn wipe(pool: &PgPool) {
    sqlx::query("DELETE FROM mm_credit_notices")
        .execute(pool)
        .await
        .expect("wipe mm_credit_notices");
}

macro_rules! db_test {
    ($name:ident, $pool:ident, $body:block) => {
        #[tokio::test]
        async fn $name() {
            let Some($pool) = try_pool().await else {
                eprintln!("MM_DATABASE_URL not set — skipping {}", stringify!($name));
                return;
            };
            let _guard = file_lock().lock().await;
            ensure_migrations(&$pool).await;
            wipe(&$pool).await;
            $body
        }
    };
}

/// Whole seconds, so a timestamp written to Postgres (microseconds) reads back equal.
fn now_s() -> DateTime<Utc> {
    DateTime::<Utc>::from_timestamp(Utc::now().timestamp(), 0).unwrap()
}

fn settings(notify_at_minor: Vec<i64>, minus_allowance_minor: i64) -> CreditSettings {
    CreditSettings {
        notify_before_minutes: 15,
        notify_at_minor,
        minus_allowance_minor,
        keep_active_threshold_minor: None,
    }
}

fn quote(position_minor: i64, burn_minor_per_hour: i64) -> AccountQuote {
    AccountQuote {
        account: Account {
            position_minor,
            keep_active: false,
            allowance_minor: None,
        },
        currency: "eur".to_owned(),
        ledger_minor: position_minor,
        owed_minor: 0,
        accruing_minor: 0,
        burn_minor_per_hour,
        relay_hour_price_minor: Some(1200),
    }
}

/// An open notice row, as an earlier pass would have left it.
async fn seed(
    pool: &PgPool,
    user: &str,
    kind: &str,
    message: &str,
    created_at: DateTime<Utc>,
    delivered_at: Option<DateTime<Utc>>,
) {
    sqlx::query(
        "INSERT INTO mm_credit_notices (user_id, kind, message, position_minor, created_at, delivered_at)
         VALUES ($1, $2, $3, 0, $4, $5)",
    )
    .bind(user)
    .bind(kind)
    .bind(message)
    .bind(created_at)
    .bind(delivered_at)
    .execute(pool)
    .await
    .expect("seed notice");
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Row {
    kind: String,
    message: String,
    position_minor: i64,
    created_at: DateTime<Utc>,
    delivered_at: Option<DateTime<Utc>>,
    cleared_at: Option<DateTime<Utc>>,
}

type RawRow = (
    String,
    String,
    i64,
    DateTime<Utc>,
    Option<DateTime<Utc>>,
    Option<DateTime<Utc>>,
);

/// Every row of `user`, oldest first.
async fn rows(pool: &PgPool, user: &str) -> Vec<Row> {
    let raw: Vec<RawRow> = sqlx::query_as(
        "SELECT kind, message, position_minor, created_at, delivered_at, cleared_at
             FROM mm_credit_notices WHERE user_id = $1 ORDER BY id",
    )
    .bind(user)
    .fetch_all(pool)
    .await
    .expect("rows");
    raw.into_iter()
        .map(
            |(kind, message, position_minor, created_at, delivered_at, cleared_at)| Row {
                kind,
                message,
                position_minor,
                created_at,
                delivered_at,
                cleared_at,
            },
        )
        .collect()
}

fn open(rows: &[Row]) -> Vec<&Row> {
    rows.iter().filter(|r| r.cleared_at.is_none()).collect()
}

fn texts(n: &RecordingNotifier) -> Vec<String> {
    n.sent
        .lock()
        .unwrap()
        .iter()
        .map(|(_, t)| t.clone())
        .collect()
}

fn keys(list: &[&str]) -> Vec<String> {
    list.iter().map(|k| (*k).to_owned()).collect()
}

db_test!(a_kind_is_sent_once_while_its_condition_holds, pool, {
    let n = RecordingNotifier::default();
    let s = settings(vec![], 200);
    let now = now_s();
    // 300 at 1200 an hour: 15 minutes.
    let first = notice_pass(&pool, &n, ALICE, &quote(300, 1200), &s, now)
        .await
        .expect("first pass");
    assert_eq!(first.sent, keys(&["low_time"]));
    assert_eq!(first.failed, None);
    assert!(first.delivered_open);
    // With an allowance of 200, running out of paid balance is not the stop.
    assert_eq!(first.stop_announced_at, None);
    let sent = texts(&n);
    assert_eq!(sent.len(), 1);
    assert!(sent[0].contains("about 15 more minutes"), "{}", sent[0]);
    assert_eq!(n.sent.lock().unwrap()[0].0, ALICE);

    let second = notice_pass(
        &pool,
        &n,
        ALICE,
        &quote(300, 1200),
        &s,
        now + Duration::minutes(1),
    )
    .await
    .expect("second pass");
    assert_eq!(second.sent, Vec::<String>::new());
    assert!(second.delivered_open);
    assert_eq!(texts(&n).len(), 1);

    let all = rows(&pool, ALICE).await;
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].kind, "low_time");
    assert_eq!(all[0].message, sent[0]);
    assert_eq!(all[0].position_minor, 300);
    assert_eq!(all[0].created_at, now);
    assert_eq!(all[0].delivered_at, Some(now));
    assert_eq!(all[0].cleared_at, None);
});

db_test!(a_sudden_fall_sends_only_the_most_severe_message, pool, {
    let n = RecordingNotifier::default();
    let s = settings(vec![500], 200);
    let now = now_s();
    let pass = notice_pass(&pool, &n, ALICE, &quote(-200, 1200), &s, now)
        .await
        .expect("pass");
    assert_eq!(pass.sent, keys(&["allowance_ended"]));
    let sent = texts(&n);
    assert_eq!(sent.len(), 1);
    assert!(sent[0].contains("in about 15 minutes"), "{}", sent[0]);
    assert!(sent[0].contains("(-2.00 EUR)"), "{}", sent[0]);
    let all = rows(&pool, ALICE).await;
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].kind, "allowance_ended");
    assert_eq!(pass.stop_announced_at, Some(now));
    assert!(pass.delivered_open);
});

db_test!(
    only_a_notice_that_announces_the_stop_starts_its_clock,
    pool,
    {
        let n = RecordingNotifier::default();
        let now = now_s();

        // Allowance 200: neither an at-balance notice nor below-zero announces the stop.
        seed(
            &pool,
            ALICE,
            "at_balance:500",
            "below 5",
            now - Duration::days(2),
            Some(now - Duration::days(2)),
        )
        .await;
        seed(
            &pool,
            ALICE,
            "below_zero",
            "below zero",
            now - Duration::hours(1),
            Some(now - Duration::hours(1)),
        )
        .await;
        // -50 with nothing burning: at_balance:500 and below_zero in force, both open.
        let pass = notice_pass(
            &pool,
            &n,
            ALICE,
            &quote(-50, 0),
            &settings(vec![500], 200),
            now,
        )
        .await
        .expect("pass with an allowance");
        assert_eq!(pass.sent, Vec::<String>::new());
        assert_eq!(pass.stop_announced_at, None);
        assert!(pass.delivered_open);
        assert_eq!(open(&rows(&pool, ALICE).await).len(), 2);

        // Allowance 0: the paid balance running out is the stop, so low_time announces it.
        let twenty_ago = now - Duration::minutes(20);
        seed(
            &pool,
            BOB,
            "low_time",
            "running low",
            twenty_ago,
            Some(twenty_ago),
        )
        .await;
        let pass = notice_pass(&pool, &n, BOB, &quote(300, 1200), &settings(vec![], 0), now)
            .await
            .expect("pass without an allowance");
        assert_eq!(pass.sent, Vec::<String>::new());
        assert_eq!(pass.stop_announced_at, Some(twenty_ago));
        assert!(pass.delivered_open);
        assert_eq!(texts(&n), Vec::<String>::new());
    }
);

db_test!(a_time_warning_does_not_flap, pool, {
    let n = RecordingNotifier::default();
    let s = settings(vec![], 200);
    let t0 = now_s();
    let at = |m: i64| t0 + Duration::minutes(m);
    // At 1200 an hour, 20 minor units is a minute.
    let p15 = notice_pass(&pool, &n, ALICE, &quote(300, 1200), &s, at(0))
        .await
        .expect("15");
    assert_eq!(p15.sent, keys(&["low_time"]));

    let p16 = notice_pass(&pool, &n, ALICE, &quote(320, 1200), &s, at(1))
        .await
        .expect("16");
    assert_eq!(p16.sent, Vec::<String>::new());
    let after16 = rows(&pool, ALICE).await;
    assert_eq!(open(&after16).len(), 1);
    assert_eq!(open(&after16)[0].kind, "low_time");

    let p14 = notice_pass(&pool, &n, ALICE, &quote(280, 1200), &s, at(2))
        .await
        .expect("14");
    assert_eq!(p14.sent, Vec::<String>::new());

    let p31 = notice_pass(&pool, &n, ALICE, &quote(620, 1200), &s, at(3))
        .await
        .expect("31");
    assert_eq!(p31.sent, Vec::<String>::new());
    assert!(!p31.delivered_open);
    let after31 = rows(&pool, ALICE).await;
    assert_eq!(after31.len(), 1);
    assert_eq!(after31[0].cleared_at, Some(at(3)));

    let again = notice_pass(&pool, &n, ALICE, &quote(300, 1200), &s, at(4))
        .await
        .expect("15 again");
    assert_eq!(again.sent, keys(&["low_time"]));
    assert_eq!(texts(&n).len(), 2);
    let all = rows(&pool, ALICE).await;
    assert_eq!(all.len(), 2);
    assert_eq!(open(&all).len(), 1);
    assert_eq!(open(&all)[0].created_at, at(4));
});

db_test!(
    a_refused_message_is_retried_and_not_counted_as_delivered,
    pool,
    {
        let n = RecordingNotifier::default();
        n.failing.store(true, Ordering::SeqCst);
        // Allowance 0, so the low-time warning is the announcement of the stop.
        let s = settings(vec![], 0);
        let t0 = now_s();
        let refused = notice_pass(&pool, &n, ALICE, &quote(300, 1200), &s, t0)
            .await
            .expect("a refusal is not an error");
        assert!(refused.failed.is_some());
        assert_eq!(refused.sent, Vec::<String>::new());
        assert_eq!(refused.stop_announced_at, None);
        assert!(!refused.delivered_open);
        let after = rows(&pool, ALICE).await;
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].kind, "low_time");
        assert_eq!(after[0].delivered_at, None);
        assert_eq!(after[0].cleared_at, None);

        n.failing.store(false, Ordering::SeqCst);
        let t1 = t0 + Duration::minutes(1);
        let retried = notice_pass(&pool, &n, ALICE, &quote(300, 1200), &s, t1)
            .await
            .expect("retry");
        assert_eq!(retried.failed, None);
        assert_eq!(retried.sent, keys(&["low_time"]));
        assert!(retried.delivered_open);
        assert_eq!(retried.stop_announced_at, Some(t1));
        let all = rows(&pool, ALICE).await;
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].created_at, t0);
        assert_eq!(all[0].delivered_at, Some(t1));
        assert_eq!(texts(&n), vec![after[0].message.clone()]);
    }
);

db_test!(a_top_up_closes_the_warnings_and_says_so_once, pool, {
    let n = RecordingNotifier::default();
    let s = settings(vec![], 200);
    let t0 = now_s();
    let hour_ago = t0 - Duration::hours(1);
    seed(
        &pool,
        ALICE,
        "below_zero",
        "below zero",
        hour_ago,
        Some(hour_ago),
    )
    .await;
    seed(
        &pool,
        ALICE,
        "allowance_ended",
        "ended",
        hour_ago,
        Some(hour_ago),
    )
    .await;

    let pass = notice_pass(&pool, &n, ALICE, &quote(500, 0), &s, t0)
        .await
        .expect("top-up");
    assert_eq!(pass.sent, keys(&["restored"]));
    assert_eq!(pass.stop_announced_at, None);
    assert!(!pass.delivered_open);
    let sent = texts(&n);
    assert_eq!(sent.len(), 1);
    assert!(sent[0].contains("have been lifted"), "{}", sent[0]);
    assert!(sent[0].contains("5.00 EUR"), "{}", sent[0]);
    let all = rows(&pool, ALICE).await;
    assert_eq!(all.len(), 3);
    assert!(open(&all).is_empty());
    assert_eq!(all[0].cleared_at, Some(t0));
    assert_eq!(all[1].cleared_at, Some(t0));
    assert_eq!(all[2].kind, "restored");
    assert_eq!(all[2].message, sent[0]);
    assert_eq!(all[2].position_minor, 500);
    assert_eq!(
        (all[2].created_at, all[2].delivered_at, all[2].cleared_at),
        (t0, Some(t0), Some(t0))
    );

    let next = notice_pass(
        &pool,
        &n,
        ALICE,
        &quote(500, 0),
        &s,
        t0 + Duration::minutes(1),
    )
    .await
    .expect("next");
    assert_eq!(next.sent, Vec::<String>::new());
    assert_eq!(texts(&n).len(), 1);

    let later = notice_pass(
        &pool,
        &n,
        ALICE,
        &quote(300, 1200),
        &s,
        t0 + Duration::minutes(2),
    )
    .await
    .expect("later");
    assert_eq!(later.sent, keys(&["low_time"]));
    assert_eq!(texts(&n).len(), 2);
});

db_test!(a_restored_message_that_is_refused_is_not_retried, pool, {
    let n = RecordingNotifier::default();
    n.failing.store(true, Ordering::SeqCst);
    let s = settings(vec![], 200);
    let t0 = now_s();
    seed(
        &pool,
        ALICE,
        "below_zero",
        "below zero",
        t0 - Duration::hours(1),
        Some(t0 - Duration::hours(1)),
    )
    .await;

    let pass = notice_pass(&pool, &n, ALICE, &quote(500, 0), &s, t0)
        .await
        .expect("top-up");
    assert!(pass.failed.is_some());
    assert_eq!(pass.sent, Vec::<String>::new());
    let all = rows(&pool, ALICE).await;
    assert_eq!(all.len(), 1, "no restored row after a refusal");
    assert_eq!(all[0].cleared_at, Some(t0));

    n.failing.store(false, Ordering::SeqCst);
    let next = notice_pass(
        &pool,
        &n,
        ALICE,
        &quote(500, 0),
        &s,
        t0 + Duration::minutes(1),
    )
    .await
    .expect("next");
    assert_eq!(next.sent, Vec::<String>::new());
    assert_eq!(texts(&n), Vec::<String>::new());
    assert_eq!(rows(&pool, ALICE).await.len(), 1);
});

db_test!(
    no_restored_message_while_the_position_is_not_above_zero,
    pool,
    {
        let n = RecordingNotifier::default();
        let s = settings(vec![], 200);
        let t0 = now_s();
        seed(
            &pool,
            ALICE,
            "allowance_ended",
            "ended",
            t0 - Duration::hours(1),
            Some(t0 - Duration::hours(1)),
        )
        .await;
        // -100 is back inside the allowance: allowance_ended clears, below_zero is due.
        let pass = notice_pass(&pool, &n, ALICE, &quote(-100, 0), &s, t0)
            .await
            .expect("pass");
        assert_eq!(pass.sent, keys(&["below_zero"]));
        let all = rows(&pool, ALICE).await;
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].cleared_at, Some(t0));
        assert_eq!(all[1].kind, "below_zero");
        assert!(all.iter().all(|r| r.kind != "restored"));
    }
);

db_test!(
    a_resent_notice_is_written_afresh_from_the_current_quote,
    pool,
    {
        let n = RecordingNotifier::default();
        let s = settings(vec![], 200);
        let t0 = now_s();
        seed(
            &pool,
            ALICE,
            "below_zero",
            "stored below-zero text",
            t0 - Duration::minutes(5),
            None,
        )
        .await;

        // below_zero is still the most severe kind in force at -50 with nothing burning.
        let pass = notice_pass(&pool, &n, ALICE, &quote(-50, 0), &s, t0)
            .await
            .expect("pass");
        assert_eq!(pass.sent, keys(&["below_zero"]));
        let sent = texts(&n);
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains("below zero (-0.50 EUR)"), "{}", sent[0]);
        let all = rows(&pool, ALICE).await;
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].message, sent[0]);
        assert_eq!(all[0].position_minor, -50);
        assert_eq!(all[0].created_at, t0 - Duration::minutes(5));
        assert_eq!(all[0].delivered_at, Some(t0));
        assert_eq!(all[0].cleared_at, None);
    }
);

db_test!(
    after_an_outage_only_the_most_severe_notice_is_sent_with_current_numbers,
    pool,
    {
        let n = RecordingNotifier::default();
        n.failing.store(true, Ordering::SeqCst);
        let s = settings(vec![], 200);
        let t0 = now_s();
        let at = |m: i64| t0 + Duration::minutes(m);
        notice_pass(&pool, &n, ALICE, &quote(300, 1200), &s, at(0))
            .await
            .expect("refused low_time");
        let first = rows(&pool, ALICE).await;
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].kind, "low_time");
        assert_eq!(first[0].delivered_at, None);
        notice_pass(&pool, &n, ALICE, &quote(-200, 1200), &s, at(1))
            .await
            .expect("refused allowance_ended");
        let ended: Vec<Row> = rows(&pool, ALICE)
            .await
            .into_iter()
            .filter(|r| r.kind == "allowance_ended")
            .collect();
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].delivered_at, None);

        n.failing.store(false, Ordering::SeqCst);
        let now = at(2);
        let pass = notice_pass(&pool, &n, ALICE, &quote(-210, 1200), &s, now)
            .await
            .expect("recovery");
        assert_eq!(pass.sent, keys(&["allowance_ended"]));
        assert_eq!(pass.failed, None);
        let sent = texts(&n);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(
            sent[0].contains("has reached the end of its allowance"),
            "{}",
            sent[0]
        );
        assert!(sent[0].contains("-2.10"), "{}", sent[0]);
        assert!(sent[0].contains("in about 15 minutes"), "{}", sent[0]);
        assert_eq!(pass.stop_announced_at, Some(now));
        let all = rows(&pool, ALICE).await;
        let low = all
            .iter()
            .find(|r| r.kind == "low_time")
            .expect("low_time row");
        assert!(low.cleared_at.is_some());
        assert_eq!(low.delivered_at, None);
        let open_rows = open(&all);
        assert_eq!(open_rows.len(), 1);
        assert_eq!(open_rows[0].kind, "allowance_ended");
        assert_eq!(open_rows[0].message, sent[0]);
        assert_eq!(open_rows[0].position_minor, -210);
        assert_eq!(open_rows[0].delivered_at, Some(now));
    }
);

db_test!(
    a_lifted_message_follows_only_a_delivered_restriction,
    pool,
    {
        let n = RecordingNotifier::default();
        n.failing.store(true, Ordering::SeqCst);
        let s = settings(vec![], 200);
        let t0 = now_s();
        notice_pass(&pool, &n, ALICE, &quote(-50, 0), &s, t0)
            .await
            .expect("refused below_zero");
        let before = rows(&pool, ALICE).await;
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].kind, "below_zero");
        assert_eq!(before[0].delivered_at, None);

        n.failing.store(false, Ordering::SeqCst);
        let pass = notice_pass(
            &pool,
            &n,
            ALICE,
            &quote(500, 0),
            &s,
            t0 + Duration::minutes(1),
        )
        .await
        .expect("top-up");
        assert_eq!(pass.sent, Vec::<String>::new());
        assert!(
            texts(&n).iter().all(|t| !t.contains("have been lifted")),
            "{:?}",
            texts(&n)
        );
        let all = rows(&pool, ALICE).await;
        assert!(open(&all).is_empty());
        assert!(all.iter().all(|r| r.kind != "restored"));
        assert_eq!(all[0].delivered_at, None);
    }
);

db_test!(a_superseded_undelivered_warning_is_closed_unsent, pool, {
    let n = RecordingNotifier::default();
    n.failing.store(true, Ordering::SeqCst);
    let s = settings(vec![], 200);
    let t0 = now_s();
    notice_pass(&pool, &n, ALICE, &quote(-50, 0), &s, t0)
        .await
        .expect("refused below_zero");

    n.failing.store(false, Ordering::SeqCst);
    let t1 = t0 + Duration::minutes(1);
    // 150 above the floor at 1200 an hour: 7 minutes, so allowance_time is the most severe.
    let pass = notice_pass(&pool, &n, ALICE, &quote(-50, 1200), &s, t1)
        .await
        .expect("pass");
    assert_eq!(pass.sent, keys(&["allowance_time"]));
    let sent = texts(&n);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(
        sent[0].contains("in about 7 minutes delivery through relay servers stops"),
        "{}",
        sent[0]
    );
    let all = rows(&pool, ALICE).await;
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].kind, "below_zero");
    assert_eq!(all[0].cleared_at, Some(t1));
    assert_eq!(all[0].delivered_at, None);
    assert_eq!(all[1].kind, "allowance_time");
    assert_eq!(all[1].delivered_at, Some(t1));
});

db_test!(
    the_end_of_allowance_counts_the_grace_from_the_earlier_announcement,
    pool,
    {
        let n = RecordingNotifier::default();
        let s = settings(vec![], 200);
        let t0 = now_s();
        let announced = t0 - Duration::seconds(5 * 60 + 30);
        seed(
            &pool,
            ALICE,
            "below_zero",
            "below zero",
            t0 - Duration::hours(1),
            Some(t0 - Duration::hours(1)),
        )
        .await;
        seed(
            &pool,
            ALICE,
            "allowance_time",
            "seven minutes",
            announced,
            Some(announced),
        )
        .await;

        // 5 whole minutes since the announcement: 10 of the 15 left.
        let pass = notice_pass(&pool, &n, ALICE, &quote(-200, 1200), &s, t0)
            .await
            .expect("pass");
        assert_eq!(pass.sent, keys(&["allowance_ended"]));
        let sent = texts(&n);
        assert!(sent[0].contains("in about 10 minutes"), "{}", sent[0]);
        // allowance_time stays open (it clears only above zero or far from the floor),
        // so the stop still counts from the first announcement.
        assert_eq!(pass.stop_announced_at, Some(announced));

        // An announcement older than the lead leaves no grace.
        wipe(&pool).await;
        let long_ago = t0 - Duration::minutes(40);
        seed(
            &pool,
            BOB,
            "allowance_time",
            "seven minutes",
            long_ago,
            Some(long_ago),
        )
        .await;
        notice_pass(&pool, &n, BOB, &quote(-200, 1200), &s, t0)
            .await
            .expect("pass");
        let last = texts(&n).pop().unwrap();
        assert!(last.contains("within a minute"), "{last}");
    }
);

db_test!(nothing_in_force_and_nothing_open_writes_nothing, pool, {
    let n = RecordingNotifier::default();
    let pass = notice_pass(
        &pool,
        &n,
        ALICE,
        &quote(5000, 1200),
        &settings(vec![500], 200),
        now_s(),
    )
    .await
    .expect("pass");
    assert_eq!(pass.sent, Vec::<String>::new());
    assert_eq!(pass.failed, None);
    assert_eq!(pass.stop_announced_at, None);
    assert!(!pass.delivered_open);
    assert!(rows(&pool, ALICE).await.is_empty());
    assert_eq!(texts(&n), Vec::<String>::new());
});

db_test!(an_unknown_stored_kind_is_closed_and_ignored, pool, {
    let n = RecordingNotifier::default();
    let t0 = now_s();
    seed(
        &pool,
        ALICE,
        "something_else",
        "never sent",
        t0 - Duration::minutes(5),
        None,
    )
    .await;
    let pass = notice_pass(
        &pool,
        &n,
        ALICE,
        &quote(5000, 0),
        &settings(vec![], 200),
        t0,
    )
    .await
    .expect("pass");
    assert_eq!(pass.sent, Vec::<String>::new());
    assert!(!pass.delivered_open);
    assert_eq!(texts(&n), Vec::<String>::new());
    let all = rows(&pool, ALICE).await;
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].cleared_at, Some(t0));
    assert_eq!(all[0].delivered_at, None);
});

/// Accepts every message and, on the first, plays a second pass for the same user
/// that has just inserted an open row of `kind`.
struct RacingNotifier {
    pool: PgPool,
    inner: RecordingNotifier,
    raced: AtomicBool,
    kind: &'static str,
    at: DateTime<Utc>,
}

#[async_trait]
impl CreditNotifier for RacingNotifier {
    async fn send(&self, user_id: &str, text: &str) -> Result<(), String> {
        if !self.raced.swap(true, Ordering::SeqCst) {
            seed(
                &self.pool,
                user_id,
                self.kind,
                "the other pass",
                self.at,
                None,
            )
            .await;
        }
        self.inner.send(user_id, text).await
    }
}

db_test!(a_pass_that_loses_the_race_for_a_kind_carries_on, pool, {
    let t0 = now_s();
    let n = RacingNotifier {
        pool: pool.clone(),
        inner: RecordingNotifier::default(),
        raced: AtomicBool::new(false),
        kind: "low_time",
        at: t0,
    };
    let s = settings(vec![], 200);
    // A delivered below_zero clears at 300, so "restored" is sent first; while it is,
    // the other pass inserts low_time, so this pass's own insert is refused by the
    // unique index.
    let hour_ago = t0 - Duration::hours(1);
    seed(
        &pool,
        ALICE,
        "below_zero",
        "below zero",
        hour_ago,
        Some(hour_ago),
    )
    .await;
    let pass = notice_pass(&pool, &n, ALICE, &quote(300, 1200), &s, t0)
        .await
        .expect("losing the race is not an error");
    assert_eq!(pass.sent, keys(&["restored"]));
    assert_eq!(pass.failed, None);
    let sent = texts(&n.inner);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].contains("have been lifted"), "{}", sent[0]);
    let all = rows(&pool, ALICE).await;
    assert_eq!(all.len(), 3);
    assert_eq!(all[0].cleared_at, Some(t0));
    assert_eq!(all[1].kind, "low_time");
    assert_eq!(all[1].message, "the other pass");
    assert_eq!(all[1].cleared_at, None);
    assert_eq!(all[2].kind, "restored");
    // The other pass has not delivered its row yet.
    assert!(!pass.delivered_open);
    assert_eq!(pass.stop_announced_at, None);
});

db_test!(two_passes_at_once_leave_one_open_row, pool, {
    let s = settings(vec![], 200);
    for i in 0..10 {
        wipe(&pool).await;
        let n = RecordingNotifier::default();
        let now = now_s() + Duration::minutes(i);
        let q = quote(-200, 1200);
        let (a, b) = tokio::join!(
            notice_pass(&pool, &n, ALICE, &q, &s, now),
            notice_pass(&pool, &n, ALICE, &q, &s, now),
        );
        a.expect("first pass");
        b.expect("second pass");
        let all = rows(&pool, ALICE).await;
        assert_eq!(all.len(), 1, "round {i}");
        assert_eq!(all[0].kind, "allowance_ended");
        assert!(!texts(&n).is_empty(), "round {i}");
    }
});
