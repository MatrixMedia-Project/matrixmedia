//! A half-migrated database must heal itself, not be adopted as complete.
//!
//! This is the failure that matters: a first boot dies partway through the migration set
//! (OOM-kill, pod eviction, dropped connection, statement timeout on an ALTER — routine
//! for containers). If the adoption probe keys on an EARLY artifact, that database is
//! misread as "already fully migrated", every remaining migration is marked applied
//! without being run, and the server then boots green forever against a schema missing
//! half its tables. `tracked != 0` means it can never self-heal.

use std::sync::OnceLock;

use sqlx::Executor;
use tokio::sync::Mutex;

use mm_db::test_support::require_or_try_pool as pool;

/// Both tests rewrite the schema's migration state; one at a time.
fn file_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

#[tokio::test]
async fn a_partially_migrated_database_is_not_adopted_and_heals() {
    let Some(pool) = pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    let _guard = file_lock().lock().await;

    // Wipe to a clean slate.
    pool.execute("DROP SCHEMA public CASCADE; CREATE SCHEMA public;")
        .await
        .expect("reset schema");

    // Simulate the interrupted first boot: apply an early PREFIX of the migrations by hand
    // and stop. The prefix reaches V005, which creates mm_subscription_tiers — the table
    // the ORIGINAL probe keyed on. This is precisely the database state that used to be
    // misread as "fully migrated".
    let mut all: Vec<_> = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/migrations"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("sql"))
        .collect();
    all.sort();
    assert!(all.len() > 5, "expected a real migration set");

    for path in all.iter().take(2) {
        let sql = std::fs::read_to_string(path).unwrap();
        pool.execute(sqlx::raw_sql(&sql))
            .await
            .unwrap_or_else(|e| panic!("seeding {} failed: {e}", path.display()));
    }

    // The pre-fix probe's artifact is present...
    let legacy: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('public.mm_subscription_tiers')::text")
            .fetch_one(&pool)
            .await
            .expect("probe");
    assert!(
        legacy.is_some(),
        "fixture is wrong: this test only means something if the OLD probe would have \
         fired on this database"
    );

    // ...but the database is NOT fully migrated. Run the real migrator.
    mm_db::run_pg_migrations(&pool)
        .await
        .expect("migrations must complete on a half-built database, not abort");

    // Every migration must now be recorded AND actually applied.
    let tracked: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_schema_migrations")
        .fetch_one(&pool)
        .await
        .expect("count tracked");

    let on_disk = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/migrations"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".sql"))
        .count() as i64;

    assert_eq!(
        tracked, on_disk,
        "every migration must be recorded after healing"
    );

    // The load-bearing assertion: a LATE table exists. If the database had been falsely
    // adopted, this table would be missing while the tracking table claimed otherwise —
    // boot green, schema broken, no self-heal ever.
    let late: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('public.mm_moderation_reports')::text")
            .fetch_one(&pool)
            .await
            .expect("probe late table");
    assert!(
        late.is_some(),
        "V029's mm_moderation_reports is missing: the half-migrated database was adopted \
         as complete and its remaining migrations were skipped"
    );

    // And the newest migration's column, too — derived from disk (mirroring how
    // `the_adoption_probe_keys_on_the_newest_migration` finds "newest") so this assertion
    // doesn't quietly mean something else once a later migration lands and this one wasn't
    // updated alongside it.
    let mut all_files: Vec<_> = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/migrations"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".sql"))
        .collect();
    all_files.sort();
    let newest_file = all_files.last().expect("at least one migration").clone();
    assert!(
        newest_file.starts_with("V098__"),
        "this test's probe below is hard-coded to V098's artifact \
         (mm_moderation_kept_messages); the newest migration on disk is now \
         {newest_file} — update the probe alongside it"
    );

    let newest: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('public.mm_moderation_kept_messages')::text")
            .fetch_one(&pool)
            .await
            .expect("probe newest");
    assert!(newest.is_some(), "V098 was skipped: {newest:?}");
}

/// Two changes are made at the same time and the one with the higher number is merged first. The
/// lower one still runs on a server that has the higher one: they go by name, not by number.
#[tokio::test]
async fn a_migration_that_is_merged_late_still_runs() {
    let Some(pool) = pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    let _guard = file_lock().lock().await;
    mm_db::run_pg_migrations(&pool).await.expect("migrate");

    pool.execute(
        "DROP TABLE mm_paywall_checks;
         DELETE FROM mm_schema_migrations WHERE name = 'V090_paywall_checks'",
    )
    .await
    .expect("a server from before V090 with V091");
    mm_db::run_pg_migrations(&pool).await.expect("migrate again");

    let table: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('public.mm_paywall_checks')::text")
            .fetch_one(&pool)
            .await
            .expect("probe");
    assert!(table.is_some(), "V090 was skipped because V091 is there");
}

/// V087 fills the peak of the streams there are from their last number of seats, which is what
/// the statistics showed until then, and never lowers a peak.
#[tokio::test]
async fn the_migration_keeps_the_viewer_numbers_statistics_showed() {
    let Some(pool) = pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    let _guard = file_lock().lock().await;
    mm_db::run_pg_migrations(&pool).await.expect("migrations");

    let tag = uuid::Uuid::new_v4().simple().to_string();
    let room: i64 = sqlx::query_scalar("INSERT INTO mm_rooms (matrix_room_id) VALUES ($1) RETURNING id")
        .bind(format!("!peak-{tag}:test"))
        .fetch_one(&pool)
        .await
        .expect("room");
    for (id, seats, peak) in [("old", 17, 0), ("new", 2, 9)] {
        sqlx::query(
            "INSERT INTO mm_streams (id, room_id, host_user_id, status, participant_count, peak_participants)
             VALUES ($1, $2, '@host:test', 'ended', $3, $4)",
        )
        .bind(format!("{id}-{tag}"))
        .bind(room)
        .bind(seats)
        .bind(peak)
        .execute(&pool)
        .await
        .expect("stream");
    }
    sqlx::query("DELETE FROM mm_schema_migrations WHERE name = 'V087_peak_participants'")
        .execute(&pool)
        .await
        .expect("forget V087");
    mm_db::run_pg_migrations(&pool).await.expect("apply V087 again");
    for (id, peak) in [("old", 17), ("new", 9)] {
        let stored: i32 = sqlx::query_scalar("SELECT peak_participants FROM mm_streams WHERE id = $1")
            .bind(format!("{id}-{tag}"))
            .fetch_one(&pool)
            .await
            .expect("read the peak");
        assert_eq!(stored, peak, "{id}");
    }
    for (table, column) in [("mm_streams", "room_id"), ("mm_rooms", "id")] {
        sqlx::query(&format!("DELETE FROM {table} WHERE {column} = $1"))
            .bind(room)
            .execute(&pool)
            .await
            .expect("tidy up");
    }
}

/// V082 backfills rows that are already `past_due` when it ships: the column does not
/// exist on them yet, and a NULL `past_due_since` would end their access at once. It
/// never grants more than the rule before it (grace counted from the period end): a row
/// still in its period gets a fresh grace from now, and one whose period ended long ago
/// counts from that period end, so the grace it had used up stays used up. Re-applying
/// V082 over `past_due` rows whose column is still NULL is exactly the state a pre-V082
/// database is in.
#[tokio::test]
async fn the_migration_backfills_existing_past_due_rows() {
    let Some(pool) = pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    let _guard = file_lock().lock().await;

    mm_db::run_pg_migrations(&pool).await.expect("migrations");

    let tag = uuid::Uuid::new_v4().simple().to_string();
    let creator = format!("@backfill-creator-{tag}:test");
    let tier_id: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO mm_subscription_tiers (creator_user_id, name, price_cents, tier_level)
         VALUES ($1, 'Gold', 999, 3) RETURNING id",
    )
    .bind(&creator)
    .fetch_one(&pool)
    .await
    .expect("seed tier");
    let past_due = |subscriber: &str, period_end: &'static str| {
        let pool = pool.clone();
        let subscriber = format!("@backfill-{subscriber}-{tag}:test");
        let creator = creator.clone();
        async move {
            sqlx::query_scalar::<_, uuid::Uuid>(&format!(
                "INSERT INTO mm_subscriptions
                    (subscriber_user_id, creator_user_id, tier_id, status, current_period_end)
                 VALUES ($1, $2, $3, 'past_due', {period_end}) RETURNING id"
            ))
            .bind(subscriber)
            .bind(creator)
            .bind(tier_id)
            .fetch_one(&pool)
            .await
            .expect("seed past_due subscription")
        }
    };
    // Still in its period: the old rule had the whole period plus the grace left.
    let in_period = past_due("in-period", "now() + interval '25 days'").await;
    // Its period ended 10 days ago: the old rule's grace (3 days) ran out a week ago.
    let lapsed = past_due("lapsed", "now() - interval '10 days'").await;

    // Back to the pre-V082 state: past_due, no recorded failure time, V082 not applied.
    // (The trigger fires on `status` only, so this UPDATE leaves the NULL alone.)
    sqlx::query("UPDATE mm_subscriptions SET past_due_since = NULL WHERE id = ANY($1)")
        .bind(vec![in_period, lapsed])
        .execute(&pool)
        .await
        .expect("clear past_due_since");
    sqlx::query("DELETE FROM mm_schema_migrations WHERE name = 'V082_past_due_since'")
        .execute(&pool)
        .await
        .expect("forget V082");

    mm_db::run_pg_migrations(&pool).await.expect("re-apply V082");

    // (past_due_since within a minute of now, past_due_since = current_period_end)
    let read = |id: uuid::Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_as::<_, (Option<bool>, Option<bool>)>(
                "SELECT abs(extract(epoch FROM now() - past_due_since)) < 60,
                        past_due_since = current_period_end
                   FROM mm_subscriptions WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .expect("read past_due_since")
        }
    };
    assert_eq!(
        read(in_period).await,
        (Some(true), Some(false)),
        "a row still in its period gets a fresh grace from now"
    );
    assert_eq!(
        read(lapsed).await,
        (Some(false), Some(true)),
        "a row whose period ended long ago counts from that period end, so its access \
         stays ended"
    );

    sqlx::query("DELETE FROM mm_subscriptions WHERE id = ANY($1)")
        .bind(vec![in_period, lapsed])
        .execute(&pool)
        .await
        .expect("cleanup subscription");
    sqlx::query("DELETE FROM mm_subscription_tiers WHERE creator_user_id = $1")
        .bind(&creator)
        .execute(&pool)
        .await
        .expect("cleanup tier");
}

/// Open reports about the safety of a child from before V096 stand on top, too.
#[tokio::test]
async fn open_reports_about_children_are_marked_by_the_migration() {
    let Some(pool) = pool().await else {
        eprintln!("MM_DATABASE_URL not set — skipping");
        return;
    };
    let _guard = file_lock().lock().await;
    mm_db::run_pg_migrations(&pool).await.expect("migrate");
    pool.execute(
        "DELETE FROM mm_moderation_reports;
         INSERT INTO mm_moderation_reports (source, target_type, target_id, reason, details, status) VALUES
            ('mm', 'stream', 'child', 'Child safety / CSAE', NULL, 'open'),
            ('mm', 'stream', 'details', 'Other', 'looks underage', 'open'),
            ('mm', 'stream', 'spam', 'Spam', 'childish', 'open'),
            ('mm', 'stream', 'done', 'Child safety / CSAE', NULL, 'dismissed');
         DROP TABLE mm_moderation_untold;
         DELETE FROM mm_schema_migrations WHERE name = 'V096_reports_reach_somebody'",
    )
    .await
    .expect("a server from before V096");
    mm_db::run_pg_migrations(&pool).await.expect("migrate again");

    let marked: Vec<String> = sqlx::query_scalar(
        "SELECT target_id FROM mm_moderation_reports WHERE child_safety ORDER BY target_id",
    )
    .fetch_all(&pool)
    .await
    .expect("marked");
    assert_eq!(marked, ["child", "details"]);
    let untold: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_moderation_untold")
        .fetch_one(&pool)
        .await
        .expect("untold");
    assert_eq!(untold, 0, "they are not news");
    pool.execute("DELETE FROM mm_moderation_reports").await.expect("clean up");
}
