pub mod announcements;
pub mod blocked_channels;
pub mod captions_db;
pub mod catalog_db;
pub mod ends_db;
pub mod feed_db;
pub mod migrations;
pub mod models;
pub mod ladder_db;
pub mod metering_db;
pub mod moderation_db;
pub mod monetization_db;
pub mod paywall_db;
pub mod postgres;
pub mod seats_db;
pub mod settings_db;
pub mod share_grants_db;
pub mod signups;
pub mod ingest_db;
pub mod ingest_recording_db;
pub mod creator_keys;
pub mod overlay_db;
pub mod badge_db;
pub mod web_page_db;
pub mod creator_page_db;
pub mod transcode_db;
pub mod turn_db;
pub mod tvs_db;
pub mod wallet_db;
pub mod sqlite;
#[cfg(feature = "test-support")]
pub mod test_support;

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use mm_core::error::MMError;
use mm_core::types::{
    ParticipantId, ParticipantRole, PauseReason, RoomId, StreamId, StreamStatus, UserId,
};

use models::{
    CaptionTrack, ContentCategory, ContentGate, CreatorBlock, CreatorFollow, CreatorProfile,
    Donation, DonationStatus, FollowRoom, InteractionSummary, MockUser, Participant, Recording,
    Room, ServerConfigEntry, Stream, StreamSwitches, Subscription,
    SubscriptionStatus, SubscriptionTier, TrendingEntry, UserInteraction,
};

// Re-export PgDatabase as the primary implementation.
pub use postgres::PgDatabase;

// Keep legacy re-exports for backward compatibility during migration.
pub use monetization_db::{MonetizationDb, PgMonetizationDb};
pub use metering_db::{EgressBaseline, EgressInterval, PendingUsage, PgMeteringDb};
pub use wallet_db::{ChargeOutcome, PgWalletDb, Wallet, WalletError};

/// Run ALL PostgreSQL migrations (V001-V013).
///
/// Uses raw_sql to support multi-statement migration files.
pub async fn run_pg_migrations(pool: &sqlx::PgPool) -> Result<(), Box<dyn std::error::Error>> {
    // Cross-process serialization (K8s-fitness A1). Two replicas cold-starting
    // against the same fresh database race everything below — including the
    // `CREATE TABLE IF NOT EXISTS mm_schema_migrations` itself, which Postgres
    // answers with `duplicate key value violates unique constraint
    // "pg_type_typname_nsp_index"` (reproduced in
    // tests/migration_concurrency.rs). A SESSION advisory lock held on a
    // dedicated connection for the whole runner serializes replicas; a xact
    // lock would not work because the runner spans many independent
    // statements, not one transaction. The lock key shows up in pg_locks as
    // hashtext('mm_pg_migrations'). The lock dies with the session, so a
    // crashed replica cannot wedge the others.
    // The lock lives on a STANDALONE connection, never a pooled one, for two
    // reasons (both found in review): (1) dropping a sqlx PoolConnection
    // returns it to the pool with the session — and any session advisory
    // lock — still alive, so an unlock failure would leak the lock into the
    // pool and block every future boot; dropping a bare PgConnection closes
    // the socket and Postgres frees the lock. (2) A pooled lock connection
    // consumes a permit, which self-deadlocks the runner on
    // max_connections = 1 pools (lock holds the only permit, the runner
    // waits forever for a second).
    use sqlx::ConnectOptions;
    let mut lock_conn = pool
        .connect_options()
        .connect()
        .await
        .map_err(|e| format!("opening the migration lock connection failed: {e}"))?;
    sqlx::query("SELECT pg_advisory_lock(hashtext('mm_pg_migrations'))")
        .execute(&mut lock_conn)
        .await
        .map_err(|e| format!("taking the migration advisory lock failed: {e}"))?;
    // From here on, exactly one replica is inside the runner. Flatten the
    // error to String before the unlock await: Box<dyn Error> is not Send,
    // and holding it across an await would make this future non-Send for the
    // Send-boxed caller in postgres.rs.
    let result: Result<(), String> = run_pg_migrations_locked(pool)
        .await
        .map_err(|e| e.to_string());
    let release = sqlx::query("SELECT pg_advisory_unlock(hashtext('mm_pg_migrations'))")
        .execute(&mut lock_conn)
        .await;
    // Real backstop: this is a non-pooled connection, so drop closes the
    // session and Postgres releases the lock even if the unlock query failed.
    drop(lock_conn);
    if let Err(e) = release {
        tracing::warn!(error = %e, "migration advisory unlock failed; freed by closing the lock connection");
    }
    result.map_err(|e| e.into())
}

async fn run_pg_migrations_locked(
    pool: &sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use sqlx::Executor;

    let migrations: &[(&str, &str)] = &[
        (
            "V007_core_tables",
            include_str!("../migrations/V007__core_tables_pg.sql"),
        ),
        (
            "V004_donations",
            include_str!("../migrations/V004__monetization_donations.sql"),
        ),
        (
            "V005_subscriptions",
            include_str!("../migrations/V005__monetization_subscriptions.sql"),
        ),
        (
            "V006_discovery",
            include_str!("../migrations/V006__discovery.sql"),
        ),
        (
            "V008_indexes",
            include_str!("../migrations/V008__optimization_indexes.sql"),
        ),
        (
            "V009_security_constraints",
            include_str!("../migrations/V009__security_constraints.sql"),
        ),
        (
            "V010_advertising",
            include_str!("../migrations/V010__advertising.sql"),
        ),
        (
            "V011_payment_provider_id",
            include_str!("../migrations/V011__payment_provider_id.sql"),
        ),
        (
            "V012_platform_default_tiers",
            include_str!("../migrations/V012__platform_default_tiers.sql"),
        ),
        (
            "V013_creator_defaults",
            include_str!("../migrations/V013__creator_defaults.sql"),
        ),
        (
            "V014_creator_ads_toggle",
            include_str!("../migrations/V014__creator_ads_toggle.sql"),
        ),
        (
            "V015_room_stream_hosts",
            include_str!("../migrations/V015__room_stream_hosts.sql"),
        ),
        (
            "V016_recording_pause_resume_state",
            include_str!("../migrations/V016__recording_pause_resume_state.sql"),
        ),
        (
            "V017_creator_lightning_address",
            include_str!("../migrations/V017__creator_lightning_address.sql"),
        ),
        (
            "V018_lightning_proof_storage",
            include_str!("../migrations/V018__lightning_proof_storage.sql"),
        ),
        (
            "V019_room_mm_config",
            include_str!("../migrations/V019__room_mm_config.sql"),
        ),
        (
            "V020_stream_state_event_id",
            include_str!("../migrations/V020__stream_state_event_id.sql"),
        ),
        (
            "V021_signups",
            include_str!("../migrations/V021__signups.sql"),
        ),
        (
            "V022_announcements",
            include_str!("../migrations/V022__announcements.sql"),
        ),
        (
            "V023_feed_items",
            include_str!("../migrations/V023__feed_items.sql"),
        ),
        (
            "V024_feed_engagement",
            include_str!("../migrations/V024__feed_engagement.sql"),
        ),
        (
            "V025_per_room_tiers",
            include_str!("../migrations/V025__per_room_tiers.sql"),
        ),
        (
            "V026_content_tier_gates",
            include_str!("../migrations/V026__content_tier_gates.sql"),
        ),
        (
            "V027_tier_permissions",
            include_str!("../migrations/V027__tier_permissions.sql"),
        ),
        (
            "V028_server_requests",
            include_str!("../migrations/V028__server_requests.sql"),
        ),
        (
            "V029_moderation",
            include_str!("../migrations/V029__moderation.sql"),
        ),
        (
            "V030_recording_mp4",
            include_str!("../migrations/V030__recording_mp4.sql"),
        ),
        (
            "V031_stream_marker_lifecycle",
            include_str!("../migrations/V031__stream_marker_lifecycle.sql"),
        ),
        (
            "V032_spectator_tier_constraints",
            include_str!("../migrations/V032__spectator_tier_constraints.sql"),
        ),
        (
            "V033_announcement_auto_dismiss",
            include_str!("../migrations/V033__announcement_auto_dismiss.sql"),
        ),
        // V034..V038 (the fleet) were numbered before V039 but merged after it.
        // Migrations apply by name, so a database that already has V039 applies
        // them on its next boot.
        (
            "V034_fleet_nodes",
            include_str!("../migrations/V034__fleet_nodes.sql"),
        ),
        (
            "V035_broadcaster_wallet",
            include_str!("../migrations/V035__broadcaster_wallet.sql"),
        ),
        (
            "V036_egress_baseline",
            include_str!("../migrations/V036__egress_baseline.sql"),
        ),
        (
            "V037_demotion_ladder",
            include_str!("../migrations/V037__demotion_ladder.sql"),
        ),
        (
            "V038_rating_rotation",
            include_str!("../migrations/V038__rating_rotation.sql"),
        ),
        (
            "V039_settings",
            include_str!("../migrations/V039__settings.sql"),
        ),
        (
            "V040_transcode_opt_in",
            include_str!("../migrations/V040__transcode_opt_in.sql"),
        ),
        (
            "V041_fleet_providers",
            include_str!("../migrations/V041__fleet_providers.sql"),
        ),
        (
            "V042_fleet_rental",
            include_str!("../migrations/V042__fleet_rental.sql"),
        ),
        (
            "V043_gpu_funding_p0",
            include_str!("../migrations/V043__gpu_funding_p0.sql"),
        ),
        (
            "V044_ad_conversion",
            include_str!("../migrations/V044__ad_conversion.sql"),
        ),
        (
            "V045_ad_proof",
            include_str!("../migrations/V045__ad_proof.sql"),
        ),
        (
            "V046_interaction_dedupe",
            include_str!("../migrations/V046__interaction_dedupe.sql"),
        ),
        (
            "V047_payments_mock",
            include_str!("../migrations/V047__payments_mock.sql"),
        ),
        (
            "V048_fleet_vast_kind",
            include_str!("../migrations/V048__fleet_vast_kind.sql"),
        ),
        (
            "V049_ad_viewability",
            include_str!("../migrations/V049__ad_viewability.sql"),
        ),
        (
            "V050_fleet_catalog_requests",
            include_str!("../migrations/V050__fleet_catalog_requests.sql"),
        ),
        (
            "V051_fleet_hetzner_kind",
            include_str!("../migrations/V051__fleet_hetzner_kind.sql"),
        ),
        (
            // "_r2": the file was amended in place while unreleased (composite lease index +
            // lease_release column). The new key makes a dev database that applied the first
            // cut re-run the amended file — every statement is idempotent, and the DROP INDEX
            // inside removes the first cut's too-narrow unique index.
            "V052_fleet_relay_leases_r2",
            include_str!("../migrations/V052__fleet_relay_leases.sql"),
        ),
        (
            "V053_relay_hour_meter",
            include_str!("../migrations/V053__relay_hour_meter.sql"),
        ),
        (
            "V054_fleet_lease_duration_hint",
            include_str!("../migrations/V054__fleet_lease_duration_hint.sql"),
        ),
        (
            "V055_fleet_provider_purpose",
            include_str!("../migrations/V055__fleet_provider_purpose.sql"),
        ),
        (
            "V056_turn_users",
            include_str!("../migrations/V056__turn_users.sql"),
        ),
        (
            "V057_recording_captions",
            include_str!("../migrations/V057__recording_captions.sql"),
        ),
        (
            "V058_share_links",
            include_str!("../migrations/V058__share_links.sql"),
        ),
        (
            "V059_paywall",
            include_str!("../migrations/V059__paywall.sql"),
        ),
        (
            "V060_share_link_types",
            include_str!("../migrations/V060__share_link_types.sql"),
        ),
        (
            "V061_ingest_keys",
            include_str!("../migrations/V061__ingest_keys.sql"),
        ),
        (
            "V062_captions_target_langs",
            include_str!("../migrations/V062__captions_target_langs.sql"),
        ),
        (
            "V063_event_namespaces",
            include_str!("../migrations/V063__event_namespaces.sql"),
        ),
        (
            "V064_room_marker",
            include_str!("../migrations/V064__room_marker.sql"),
        ),
        (
            "V065_follow_rooms",
            include_str!("../migrations/V065__follow_rooms.sql"),
        ),
        (
            "V066_media_path",
            include_str!("../migrations/V066__media_path.sql"),
        ),
        (
            "V067_streamer_credits",
            include_str!("../migrations/V067__streamer_credits.sql"),
        ),
        (
            "V068_stream_pause",
            include_str!("../migrations/V068__stream_pause.sql"),
        ),
        (
            "V069_stream_metadata",
            include_str!("../migrations/V069__stream_metadata.sql"),
        ),
        (
            "V070_public_catalogue",
            include_str!("../migrations/V070__public_catalogue.sql"),
        ),
        (
            "V071_search_indexes",
            include_str!("../migrations/V071__search_indexes.sql"),
        ),
        (
            "V072_feed_impressions",
            include_str!("../migrations/V072__feed_impressions.sql"),
        ),
        (
            "V073_catalogue_sync",
            include_str!("../migrations/V073__catalogue_sync.sql"),
        ),
        (
            "V074_overlay",
            include_str!("../migrations/V074__overlay.sql"),
        ),
        (
            "V075_badge_prefs",
            include_str!("../migrations/V075__badge_prefs.sql"),
        ),
        (
            "V076_subscription_ga",
            include_str!("../migrations/V076__subscription_ga.sql"),
        ),
        (
            "V077_reconcile_runs",
            include_str!("../migrations/V077__reconcile_runs.sql"),
        ),
        (
            "V078_creator_fee_default_zero",
            include_str!("../migrations/V078__creator_fee_default_zero.sql"),
        ),
        (
            "V079_stream_allow_lightning_tips",
            include_str!("../migrations/V079__stream_allow_lightning_tips.sql"),
        ),
        (
            "V080_creator_keys",
            include_str!("../migrations/V080__creator_keys.sql"),
        ),
        (
            "V081_stripe_direct_charges",
            include_str!("../migrations/V081__stripe_direct_charges.sql"),
        ),
        (
            "V082_past_due_since",
            include_str!("../migrations/V082__past_due_since.sql"),
        ),
        (
            "V083_recording_tier_backfill",
            include_str!("../migrations/V083__recording_tier_backfill.sql"),
        ),
        (
            "V084_recording_file_deletions",
            include_str!("../migrations/V084__recording_file_deletions.sql"),
        ),
        (
            "V085_ad_link_cleanup",
            include_str!("../migrations/V085__ad_link_cleanup.sql"),
        ),
        (
            "V086_tier_limit_per_room",
            include_str!("../migrations/V086__tier_limit_per_room.sql"),
        ),
        (
            "V087_peak_participants",
            include_str!("../migrations/V087__peak_participants.sql"),
        ),
        (
            "V088_ingest_recording",
            include_str!("../migrations/V088__ingest_recording.sql"),
        ),
        (
            "V089_closed_accounts",
            include_str!("../migrations/V089__closed_accounts.sql"),
        ),
        (
            "V090_paywall_checks",
            include_str!("../migrations/V090__paywall_checks.sql"),
        ),
        (
            "V091_unfinished_ends",
            include_str!("../migrations/V091__unfinished_ends.sql"),
        ),
        (
            "V092_web_pages",
            include_str!("../migrations/V092__web_pages.sql"),
        ),
        (
            "V093_free_tiers",
            include_str!("../migrations/V093__free_tiers.sql"),
        ),
        (
            "V094_tier_requests",
            include_str!("../migrations/V094__tier_requests.sql"),
        ),
        (
            "V095_creator_pages",
            include_str!("../migrations/V095__creator_pages.sql"),
        ),
        (
            "V096_reports_reach_somebody",
            include_str!("../migrations/V096__reports_reach_somebody.sql"),
        ),
        (
            "V097_tell_the_admin",
            include_str!("../migrations/V097__tell_the_admin.sql"),
        ),
        (
            "V098_kept_messages",
            include_str!("../migrations/V098__kept_messages.sql"),
        ),
        (
            "V099_blocked_channels",
            include_str!("../migrations/V099__blocked_channels.sql"),
        ),
        (
            "V100_tvs",
            include_str!("../migrations/V100__tvs.sql"),
        ),
    ];

    // ── Apply-once bookkeeping ───────────────────────────────────────────────
    //
    // Historically this function re-executed EVERY migration on EVERY boot. The
    // schema survived that because each file uses IF NOT EXISTS — but the *data*
    // statements re-ran for real. The worst of these was V027's backfill:
    //
    //     UPDATE mm_subscription_tiers SET permissions = '{...7 trues...}'
    //      WHERE permissions = '{}'::jsonb
    //
    // A tier still at the literal '{}' default deserializes to deny-all at
    // runtime, so every restart silently flipped it to nearly-fully-permissive.
    // That is a reboot-triggered permission escalation. Rows reach '{}' via the
    // creator adopt path and via failed best-effort permission writes (both are
    // fixed alongside this change).
    //
    // The tracking table lives outside the migration list (chicken-and-egg), so
    // its DDL is inline and idempotent.
    pool.execute(sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS mm_schema_migrations (
             name       TEXT PRIMARY KEY,
             applied_at TIMESTAMPTZ NOT NULL DEFAULT now()
         )",
    ))
    .await
    .map_err(|e| format!("creating mm_schema_migrations failed: {e}"))?;

    let tracked: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_schema_migrations")
        .fetch_one(pool)
        .await
        .map_err(|e| format!("reading mm_schema_migrations failed: {e}"))?;

    if tracked == 0 {
        // Is this a pre-existing database (created by the old always-rerun runner), or a
        // fresh/half-built one?
        //
        // This probe MUST be an artifact of the NEWEST migration, not an early one.
        // Probing on an early table (mm_subscription_tiers, created by V005) would answer
        // "yes, fully migrated" for any database that merely got as far as V005 — a
        // 28-migration-wide false positive. A first boot that dies partway through
        // (OOM-kill, pod eviction, dropped connection, statement timeout on an ALTER) is
        // exactly that database, and container restarts produce it routinely. Seeding it
        // would mark ~28 unapplied migrations as applied, boot would go green against a
        // schema missing half its tables, and because `tracked != 0` forever after, it
        // would NEVER self-heal.
        //
        // Keying on the last migration's column means a partially-migrated DB is simply
        // not adopted: every migration re-runs (they are all IF NOT EXISTS / idempotent
        // DDL), each is recorded as it goes, and the database heals itself — which is what
        // the old always-rerun runner did well and this must not lose.
        //
        // UPDATE THIS PROBE when adding a migration past V100. (V100's last statement
        // creates the mm_tvs table; it did not exist before, so its presence alone
        // proves the migration ran to completion.)
        //
        let fully_migrated: Option<String> = sqlx::query_scalar(
            "SELECT tablename::text
               FROM pg_tables
              WHERE schemaname = 'public'
                AND tablename  = 'mm_tvs'",
        )
        .fetch_optional(pool)
        .await
        .map_err(|e| format!("probing for an existing schema failed: {e}"))?
        .flatten();

        if fully_migrated.is_some() {
            // SEED-AS-APPLIED. The old runner applied all of these on every boot,
            // so they ARE applied; recording them stops the data statements (and
            // V027's escalation) from ever firing again.
            //
            // Note this seeds only the migrations THIS binary knows about. A
            // migration added in a future release won't be in this list, the
            // table will be non-empty by then so no seeding happens, and it will
            // run normally. That is the intended behaviour.
            // ONE TRANSACTION for the seed AND the reconcile below.
            //
            // Separately-committed statements are how this turns a transient failure into
            // permanent corruption: if the seed commits and the reconcile then fails, the
            // next boot sees `tracked != 0`, skips both the seeding and the reconcile, and
            // skips every migration — succeeding against a database it never finished
            // migrating. Either both land or neither does.
            let mut tx = pool
                .begin()
                .await
                .map_err(|e| format!("opening the adoption transaction failed: {e}"))?;

            for (name, _) in migrations {
                sqlx::query(
                    "INSERT INTO mm_schema_migrations (name) VALUES ($1) ON CONFLICT DO NOTHING",
                )
                .bind(name)
                .execute(&mut *tx)
                .await
                .map_err(|e| format!("seeding migration {name} as applied failed: {e}"))?;
            }

            // One final, deliberate reconcile of the rows V027 used to re-flip.
            //
            // We must NOT simply stop backfilling: those rows have been effectively
            // permissive on every boot, and leaving them at '{}' would flip them to
            // deny-all and lock out real subscribers. So we grant the permissions
            // they have de-facto had — ONCE, explicitly, and never again.
            let reconciled = sqlx::query(
                "UPDATE mm_subscription_tiers
                    SET permissions = '{
                          \"can_read\": true,
                          \"can_send\": true,
                          \"can_react\": true,
                          \"can_comment\": true,
                          \"can_watch_recordings\": true,
                          \"can_join_live\": true,
                          \"can_tip\": true,
                          \"can_manage_room\": false
                        }'::jsonb
                  WHERE permissions = '{}'::jsonb",
            )
            .execute(&mut *tx)
            .await
            .map_err(|e| format!("one-time tier-permission reconcile failed: {e}"))?;

            tx.commit()
                .await
                .map_err(|e| format!("committing the adoption transaction failed: {e}"))?;

            tracing::warn!(
                migrations = migrations.len(),
                tiers_reconciled = reconciled.rows_affected(),
                "existing database adopted into mm_schema_migrations; migrations are now \
                 apply-once. Any tier still at the '{{}}' default was granted the permissions \
                 it was already being given on every reboot — this will not recur."
            );
        }
    }

    for (name, sql) in migrations {
        let already: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM mm_schema_migrations WHERE name = $1)")
                .bind(name)
                .fetch_one(pool)
                .await
                .map_err(|e| format!("checking migration {name} failed: {e}"))?;

        if already {
            tracing::debug!(migration = name, "skipping — already applied");
            continue;
        }

        tracing::info!(migration = name, "applying PG migration");
        pool.execute(sqlx::raw_sql(sql))
            .await
            .map_err(|e| format!("PG migration {name} failed: {e}"))?;

        sqlx::query("INSERT INTO mm_schema_migrations (name) VALUES ($1) ON CONFLICT DO NOTHING")
            .bind(name)
            .execute(pool)
            .await
            .map_err(|e| format!("recording migration {name} failed: {e}"))?;
    }

    Ok(())
}

#[cfg(test)]
mod migration_registry_tests {
    /// The adoption probe must key on the NEWEST migration.
    ///
    /// `run_pg_migrations` decides "is this an already-migrated database?" by probing for
    /// one schema artifact. If that artifact belongs to an early migration, every database
    /// that merely reached that migration is misread as fully migrated — and gets all of
    /// its remaining migrations marked applied without running them.
    ///
    /// So the probe is only sound while it names something the LAST migration creates.
    /// Adding V034 without moving the probe silently re-opens the hole; this test is what
    /// stops that.
    ///
    /// The probe is a `pg_tables` lookup: the newest migration's LAST statement creates a
    /// table, and that table's presence alone proves the migration ran to completion. What
    /// the test pins is the discipline, not the catalog: the probed table must be created
    /// by the newest file.
    #[test]
    fn the_adoption_probe_keys_on_the_newest_migration() {
        let src = include_str!("lib.rs");

        let mut files: Vec<String> = std::fs::read_dir(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/migrations"
        ))
        .expect("migrations dir")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".sql"))
        .collect();
        files.sort();
        let newest = files.last().expect("at least one migration").clone();

        let newest_sql = std::fs::read_to_string(format!(
            "{}/migrations/{}",
            env!("CARGO_MANIFEST_DIR"),
            newest
        ))
        .expect("read newest migration");

        // Pull the probe's table out of the source itself, so this cannot drift. The probe
        // is the `pg_tables` lookup in `run_pg_migrations`; this split keys on its WHERE
        // clause, which appears exactly once outside this test.
        let table = src
            .split("AND tablename  = '")
            .nth(1)
            .expect("adoption probe not found — did the probe query change shape?")
            .split('\'')
            .next()
            .expect("probe table");

        assert!(
            newest_sql.contains(&format!("CREATE TABLE IF NOT EXISTS {table}")),
            "the adoption probe keys on table `{table}`, but the newest migration \
             ({newest}) does not create it. A database that stopped before {newest} would \
             be misread as fully migrated and have {newest} marked applied without running \
             it. Move the probe to a table the LAST statement of {newest} creates."
        );
        assert!(
            newest_sql.trim_end().ends_with(");"),
            "the newest migration ({newest}) must END with the probe table's CREATE TABLE \
             (a probe on anything but the last statement adopts half-run migrations)"
        );
        let create_at = newest_sql
            .find(&format!("CREATE TABLE IF NOT EXISTS {table}"))
            .expect("checked above");
        assert!(
            !newest_sql[create_at..].contains("CREATE INDEX")
                && !newest_sql[create_at..].contains("ALTER TABLE"),
            "statements follow the probe table's CREATE in {newest}; a migration that died \
             after creating `{table}` but before them would still be adopted as complete"
        );
    }

    /// Registry-drift guard.
    ///
    /// `run_pg_migrations` embeds its migrations BY HAND with `include_str!`.
    /// Dropping a `.sql` file into `migrations/` without adding it there means it
    /// silently never runs — a documented past foot-gun in this codebase.
    ///
    /// The registry is read straight out of the source text rather than mirrored
    /// into a second Rust list, precisely so this guard has nothing of its own to
    /// keep in sync. (A hand-mirrored list would just be a third thing that can
    /// drift — the first draft of this test made exactly that mistake.)
    #[test]
    fn every_migration_file_is_registered() {
        let src = include_str!("lib.rs");

        let mut registered: Vec<String> = src
            .match_indices("include_str!(\"../migrations/")
            .filter_map(|(i, pat)| {
                let rest = &src[i + pat.len()..];
                rest.find(".sql\")").map(|end| format!("{}.sql", &rest[..end]))
            })
            .collect();
        registered.sort();
        registered.dedup();

        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/migrations");
        let mut on_disk: Vec<String> = std::fs::read_dir(dir)
            .expect("migrations/ should be readable")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(".sql"))
            .collect();
        on_disk.sort();

        assert!(
            !registered.is_empty(),
            "parsed zero include_str! migrations — the guard itself is broken"
        );

        let unregistered: Vec<_> = on_disk.iter().filter(|f| !registered.contains(f)).collect();
        assert!(
            unregistered.is_empty(),
            "migration file(s) exist in migrations/ but are NOT registered in \
             run_pg_migrations, so they will silently never run: {unregistered:?}"
        );

        let missing: Vec<_> = registered.iter().filter(|f| !on_disk.contains(f)).collect();
        assert!(
            missing.is_empty(),
            "migration(s) registered in run_pg_migrations but missing from migrations/: {missing:?}"
        );
    }
}

/// What [`Database::take_seat`] answered.
#[derive(Debug, Clone)]
pub enum SeatAnswer {
    /// The viewer has a seat: a new one, or the one they already held.
    Seated(Participant),
    /// Every seat is taken, and the viewer holds none.
    Full,
    /// The stream has ended.
    Ended,
}

/// Unified database abstraction for MatrixMedia.
///
/// Contains ALL methods for core tables (rooms, streams, participants,
/// recordings, config) AND monetization/discovery tables (creator profiles,
/// donations, subscriptions, content gates, interactions, trending).
///
/// `PgDatabase` implements all methods against a single PostgreSQL database.
#[async_trait]
pub trait Database: Send + Sync + 'static {
    // ===================================================================
    // Core: Rooms
    // ===================================================================

    /// Get or create a room by Matrix room ID. Returns the internal room.
    async fn get_or_create_room(&self, matrix_room_id: &RoomId) -> Result<Room, MMError>;

    /// Get a room by its internal ID.
    async fn get_room(&self, room_id: i64) -> Result<Option<Room>, MMError>;

    /// Get a room by Matrix room ID.
    async fn get_room_by_matrix_id(&self, matrix_room_id: &RoomId)
    -> Result<Option<Room>, MMError>;

    // ===================================================================
    // Core: Streams
    // ===================================================================

    /// Create a new stream.
    ///
    /// `min_tier_level` (V026): `None` = free / no gate; `Some(n)` =
    /// requires an active subscription at level >= n to view.
    ///
    /// `media_path` (V066): the media path state the stream is fixed in
    /// (`"core"`, `"relay_after_threshold"` or `"relay_entry"`), stored once here.
    ///
    /// The stream gets the default switches (listed, Lightning tips on); see
    /// [`Database::create_stream_with_switches`] to start it otherwise.
    #[allow(clippy::too_many_arguments)]
    async fn create_stream(
        &self,
        room_id: i64,
        host_user_id: &UserId,
        title: Option<&str>,
        media_type: &str,
        sfu_room_id: Option<&str>,
        min_tier_level: Option<i32>,
        media_path: &str,
    ) -> Result<Stream, MMError> {
        self.create_stream_with_switches(
            room_id,
            host_user_id,
            title,
            media_type,
            sfu_room_id,
            min_tier_level,
            media_path,
            StreamSwitches::default(),
        )
        .await
    }

    /// [`Database::create_stream`] with the host's go-live switches (V070, V079),
    /// stored in the same insert so the row never exists without them: an
    /// unlisted stream is not listed even for a moment.
    #[allow(clippy::too_many_arguments)]
    async fn create_stream_with_switches(
        &self,
        room_id: i64,
        host_user_id: &UserId,
        title: Option<&str>,
        media_type: &str,
        sfu_room_id: Option<&str>,
        min_tier_level: Option<i32>,
        media_path: &str,
        switches: StreamSwitches,
    ) -> Result<Stream, MMError>;

    /// Persist the STARTED `com.matrixmedia.stream` state-event id on a
    /// stream row (captured right after publishing the room state on
    /// create). Lets clients anchor the stream-comments thread reliably.
    async fn set_stream_state_event_id(
        &self,
        stream_id: &StreamId,
        state_event_id: &str,
    ) -> Result<(), MMError>;

    /// Persist the `feed.broadcast.started` timeline event id on the
    /// stream row. The `broadcast.ended` emitter reads this back so it
    /// can populate `m.relates_to: m.reference` and let feed consumers
    /// pair started/ended events.
    async fn set_stream_feed_started_event_id(
        &self,
        stream_id: &StreamId,
        feed_started_event_id: &str,
    ) -> Result<(), MMError>;

    /// Persist the terminal `com.matrixmedia.stream` state-event id on a
    /// stream row (V031), captured by the shared finalize path after the
    /// ended marker is written.
    async fn set_stream_ended_event_id(
        &self,
        stream_id: &StreamId,
        ended_event_id: &str,
    ) -> Result<(), MMError>;

    /// Atomically increment the stream's marker publish counter (V031) and
    /// return the new value. Called once per marker republish (host resume,
    /// terminal event) so generations are strictly monotonic per stream.
    async fn bump_stream_marker_generation(&self, stream_id: &StreamId)
    -> Result<i32, MMError>;

    /// Get a stream by ID.
    async fn get_stream(&self, stream_id: &StreamId) -> Result<Option<Stream>, MMError>;

    /// Get the active stream in a room, if any.
    async fn get_active_stream(&self, room_id: i64) -> Result<Option<Stream>, MMError>;

    /// Update a stream's status.
    async fn update_stream_status(
        &self,
        stream_id: &StreamId,
        status: StreamStatus,
    ) -> Result<(), MMError>;

    /// Set discovery metadata (V069): category, tags (normalised by the
    /// caller), language, and — unless a moderator forced the rating —
    /// content rating. A forced rating makes a rating change an error;
    /// other fields still update.
    ///
    /// `discoverable` (V070): `Some` sets the owner's unlist switch, `None`
    /// keeps it. It is written in the same statement as the other fields, so
    /// a refused rating change leaves it untouched too.
    ///
    /// Returns whether the stored switch changed: its value before this write,
    /// read under the row lock, differs from the value written. `false` when
    /// `discoverable` is `None` or equals the stored value.
    async fn update_stream_metadata(
        &self,
        stream_id: &StreamId,
        category_id: Option<uuid::Uuid>,
        tags: Vec<String>,
        language: Option<String>,
        content_rating: Option<String>,
        discoverable: Option<bool>,
    ) -> Result<bool, MMError>;

    /// Force a stream's content rating as a moderator (V069): sets
    /// `rating_forced`, after which the creator cannot change it.
    async fn force_stream_rating(
        &self,
        stream_id: &StreamId,
        content_rating: &str,
    ) -> Result<(), MMError>;

    /// Update a stream's title (stream-info editing, A3).
    async fn update_stream_title(
        &self,
        stream_id: &StreamId,
        title: Option<&str>,
    ) -> Result<(), MMError>;

    /// Mark a stream ended (status + `ended_at`) only if it is still active, in one
    /// statement. `false` when it was not active — another end (the host, the sweep) got
    /// there first — so the caller can skip the once-only side effects of an end.
    async fn end_stream_if_active(&self, stream_id: &StreamId) -> Result<bool, MMError>;

    /// Mark an active stream paused (V068), only where `status = 'active'` and no mark is
    /// set yet. `true` when the mark was set by this call, `false` when the stream is not
    /// active or is already paused (the first reason and time win).
    async fn mark_stream_paused(
        &self,
        stream_id: &StreamId,
        reason: PauseReason,
        since: DateTime<Utc>,
    ) -> Result<bool, MMError>;

    /// Clear a stream's pause mark. Returns the `paused_since` that was cleared, or `None`
    /// when the stream was not paused.
    async fn clear_stream_pause(
        &self,
        stream_id: &StreamId,
    ) -> Result<Option<DateTime<Utc>>, MMError>;

    /// Active streams that carry a pause mark, oldest pause first.
    async fn list_paused_streams(&self, limit: u32) -> Result<Vec<Stream>, MMError>;

    /// List streams in a room.
    async fn list_streams(&self, room_id: i64, limit: u32) -> Result<Vec<Stream>, MMError>;

    /// List all active streams across all rooms (admin view).
    async fn list_all_active_streams(&self, limit: u32) -> Result<Vec<Stream>, MMError>;

    /// Active streams `user_id` may see: the ones they host, plus the ones in a
    /// room whose Matrix id is in `joined_matrix_room_ids`, without those of a
    /// host who has blocked them. Each stream comes with its room's Matrix id.
    ///
    /// The filter runs before `limit`, and the caller's own streams sort first,
    /// so the cap can never push out a stream the caller hosts.
    async fn list_active_streams_visible_to(
        &self,
        user_id: &UserId,
        joined_matrix_room_ids: &[String],
        limit: u32,
    ) -> Result<Vec<(Stream, String)>, MMError>;

    // ===================================================================
    // Core: E2EE keys
    // ===================================================================

    /// Initial assignment of an E2EE key to a stream.
    async fn set_stream_e2ee_key(
        &self,
        stream_id: &str,
        key_id: &str,
        key_generation: u32,
        key_b64: &str,
        algorithm: &str,
    ) -> Result<(), MMError>;

    /// Fetch the current E2EE key for a stream, if any.
    async fn get_stream_e2ee_key(
        &self,
        stream_id: &str,
    ) -> Result<Option<(String, u32, String, String)>, MMError>;

    /// Rotate the E2EE key.
    async fn rotate_stream_e2ee_key(
        &self,
        stream_id: &str,
        new_key_id: &str,
        new_generation: u32,
        new_key_b64: &str,
        algorithm: &str,
    ) -> Result<(), MMError>;

    // ===================================================================
    // Core: Participants
    // ===================================================================

    /// Add a participant to a stream.
    async fn add_participant(
        &self,
        stream_id: &StreamId,
        user_id: &UserId,
        role: ParticipantRole,
        sfu_participant_id: Option<&str>,
    ) -> Result<Participant, MMError>;

    /// Seat `user_id` as a viewer of `stream_id`, if its room has a seat left
    /// (`max_participants`, the host's included). Counting and taking are one step, so joins at
    /// the same moment cannot share the last seat. A viewer who already holds a seat keeps it,
    /// also in a full room, and counts as joined now.
    async fn take_seat(&self, stream_id: &StreamId, user_id: &UserId) -> Result<SeatAnswer, MMError>;

    /// Remove a participant from a stream (set left_at).
    async fn remove_participant(
        &self,
        stream_id: &StreamId,
        participant_id: &ParticipantId,
    ) -> Result<(), MMError>;

    /// List active participants in a stream.
    async fn list_participants(&self, stream_id: &StreamId) -> Result<Vec<Participant>, MMError>;

    // ===================================================================
    // Core: Recordings
    // ===================================================================

    /// Create a new recording.
    async fn create_recording(&self, recording: &Recording) -> Result<(), MMError>;

    /// Get a recording by ID.
    async fn get_recording(&self, recording_id: &str) -> Result<Option<Recording>, MMError>;

    /// Get all recordings for a stream.
    async fn get_recordings_for_stream(&self, stream_id: &str) -> Result<Vec<Recording>, MMError>;

    /// Get all recordings for a room.
    async fn get_recordings_for_room(&self, room_id: i64) -> Result<Vec<Recording>, MMError>;

    /// Ready caption tracks (V057) for the given recordings: only
    /// `status = 'ready'` rows with a non-null storage key — the set the
    /// API may turn into URLs without risking a 404. Empty when there is
    /// nothing ready (or when captions were never enqueued).
    async fn get_ready_caption_tracks(
        &self,
        recording_ids: &[String],
    ) -> Result<Vec<CaptionTrack>, MMError>;

    /// Update a recording after processing completes.
    async fn update_recording_completed(
        &self,
        recording_id: &str,
        duration_ms: i64,
        size_bytes: i64,
        sha256: &str,
        mxc_url: Option<&str>,
        cdn_url: Option<&str>,
    ) -> Result<(), MMError>;

    /// Soft-delete a recording.
    async fn delete_recording(&self, recording_id: &str) -> Result<(), MMError>;

    /// List recordings with optional cursor-based pagination.
    async fn list_recordings(
        &self,
        limit: i64,
        before_id: Option<&str>,
    ) -> Result<Vec<Recording>, MMError>;

    /// Get a recording by its SFU egress ID.
    async fn get_recording_by_egress_id(
        &self,
        egress_id: &str,
    ) -> Result<Option<Recording>, MMError>;

    /// List ready recordings in a room, newest-first, with keyset pagination.
    /// `hosted_by` narrows the list to one host's recordings, before the limit,
    /// so paging through them stays exact.
    async fn list_room_recordings(
        &self,
        room_id: i64,
        limit: u32,
        before_id: Option<&str>,
        hosted_by: Option<&str>,
    ) -> Result<Vec<Recording>, MMError>;

    /// List all recordings (admin view), newest-first.
    async fn list_all_recordings(
        &self,
        limit: u32,
        status_filter: Option<&str>,
    ) -> Result<Vec<Recording>, MMError>;

    /// Set or clear the moderation `hidden` flag on a recording.
    /// Hidden recordings are withheld from viewer-facing listings but
    /// remain visible to operators. Returns true if a row was updated.
    async fn set_recording_hidden(&self, recording_id: &str, hidden: bool) -> Result<bool, MMError>;

    // ===================================================================
    // Core: Server Config
    // ===================================================================

    /// Get a server config value by key.
    async fn get_config(&self, key: &str) -> Result<Option<ServerConfigEntry>, MMError>;

    /// Set a server config value.
    async fn set_config(&self, key: &str, value: &str) -> Result<(), MMError>;

    // ===================================================================
    // Core: Lifecycle
    // ===================================================================

    // ===================================================================
    // Core: Matrix event names (ADR-0011)
    // ===================================================================

    /// Persist the id of the CURRENT-name stream state event written at start
    /// or resume (V063). `state_event_id` keeps the legacy event's id while the
    /// legacy contract is active.
    async fn set_stream_current_state_event_id(
        &self,
        stream_id: &StreamId,
        event_id: &str,
    ) -> Result<(), MMError>;

    /// Persist the id of the CURRENT-name terminal stream state event (V063).
    async fn set_stream_current_ended_event_id(
        &self,
        stream_id: &StreamId,
        event_id: &str,
    ) -> Result<(), MMError>;

    /// `(current_state_event_id, current_ended_event_id)` of a stream (V063).
    async fn get_stream_current_event_ids(
        &self,
        stream_id: &StreamId,
    ) -> Result<(Option<String>, Option<String>), MMError>;

    /// Record that the server wrote under `namespace` (idempotent).
    async fn record_event_namespace(&self, namespace: &str, profile: &str) -> Result<(), MMError>;

    /// Every namespace the server has written, oldest first, with its profile.
    async fn list_event_namespaces(&self) -> Result<Vec<(String, String)>, MMError>;

    /// `(event_id, content_hash)` of the room marker mm-core last wrote in a
    /// room (V064), if any.
    async fn get_room_marker(&self, matrix_room_id: &str)
    -> Result<Option<(String, String)>, MMError>;

    /// Record the room marker just written (V064).
    async fn set_room_marker(
        &self,
        matrix_room_id: &str,
        event_id: &str,
        content_hash: &str,
    ) -> Result<(), MMError>;

    /// Hash of the state types last pinned in the room (V064), if any.
    async fn get_room_marker_pin(&self, matrix_room_id: &str) -> Result<Option<String>, MMError>;

    /// Record a successful power-level pin on the room's marker row (V064).
    /// No-op when no marker is recorded for the room.
    async fn set_room_marker_pin(&self, matrix_room_id: &str, pin_hash: &str)
    -> Result<(), MMError>;

    /// Run pending migrations.
    async fn migrate(&self) -> Result<(), MMError>;

    /// Health check (e.g. `SELECT 1`).
    async fn health_check(&self) -> Result<(), MMError>;

    // ===================================================================
    // Monetization: Creator Profiles
    // ===================================================================

    /// Get a creator profile by Matrix user ID.
    async fn get_creator_profile(&self, user_id: &str) -> Result<Option<CreatorProfile>, MMError>;

    /// Create a new creator profile. Returns the new profile.
    async fn create_creator_profile(
        &self,
        user_id: &str,
        display_name: &str,
        platform_fee_pct: f64,
    ) -> Result<CreatorProfile, MMError>;

    /// Set the Stripe account ID for a creator.
    async fn set_creator_stripe_account(
        &self,
        user_id: &str,
        stripe_account_id: &str,
    ) -> Result<(), MMError>;

    /// Mark a creator's onboarding as complete.
    async fn set_creator_onboarding_complete(
        &self,
        stripe_account_id: &str,
        complete: bool,
    ) -> Result<(), MMError>;

    /// Set (or clear with `None`) a creator's Lightning Address (LUD-16).
    ///
    /// Returns the updated profile, or `None` if no row matched the user_id.
    async fn set_creator_lightning_address(
        &self,
        user_id: &str,
        lightning_address: Option<&str>,
    ) -> Result<Option<CreatorProfile>, MMError>;

    // ===================================================================
    // Monetization: Donations
    // ===================================================================

    /// Insert a new donation (status: pending).
    async fn create_donation(&self, donation: &Donation) -> Result<(), MMError>;

    /// Get a donation by ID.
    async fn get_donation(&self, donation_id: uuid::Uuid) -> Result<Option<Donation>, MMError>;

    /// Update donation status and optionally set payment_intent_id.
    async fn update_donation_status(
        &self,
        stripe_session_id: &str,
        status: DonationStatus,
        payment_intent_id: Option<&str>,
    ) -> Result<Option<Donation>, MMError>;

    /// Get recent succeeded donations for a stream (newest first).
    async fn get_donation_feed(
        &self,
        stream_id: &str,
        limit: i64,
        after: Option<DateTime<Utc>>,
    ) -> Result<Vec<Donation>, MMError>;

    // ===================================================================
    // Monetization: Subscription Tiers
    // ===================================================================

    /// Create a new subscription tier for a creator.
    #[allow(clippy::too_many_arguments)]
    async fn create_tier(
        &self,
        creator_user_id: &str,
        name: &str,
        price_cents: i64,
        tier_level: i32,
        description: Option<&str>,
        perks_json: Option<&serde_json::Value>,
        badge_url: Option<&str>,
    ) -> Result<SubscriptionTier, MMError>;

    /// Get a subscription tier by ID.
    async fn get_tier(&self, id: uuid::Uuid) -> Result<Option<SubscriptionTier>, MMError>;

    /// Get all tiers for a creator, ordered by tier_level ascending.
    async fn get_creator_tiers(
        &self,
        creator_user_id: &str,
    ) -> Result<Vec<SubscriptionTier>, MMError>;

    /// Create a room-scoped subscription tier.
    ///
    /// `room_id = None` creates a creator-wide default tier (applies to every
    /// room). `room_id = Some(..)` scopes it to that room.
    #[allow(clippy::too_many_arguments)]
    async fn create_subscription_tier(
        &self,
        creator_user_id: &str,
        room_id: Option<&str>,
        tier_level: i32,
        name: &str,
        price_cents: i64,
        perks_json: Option<&serde_json::Value>,
        description: Option<&str>,
        badge_url: Option<&str>,
    ) -> Result<SubscriptionTier, MMError>;

    /// List the active tiers that apply in a given room for a creator.
    ///
    /// If the creator has any room-specific tiers for `(creator, room)`, only
    /// those are returned. Otherwise it falls back to the creator-wide default
    /// ladder (`room_id IS NULL`). Passing `room_id = None` returns the
    /// creator-default ladder directly.
    async fn list_tiers_for_room(
        &self,
        creator_user_id: &str,
        room_id: Option<&str>,
    ) -> Result<Vec<SubscriptionTier>, MMError>;

    /// Hard-delete a subscription tier by id.
    async fn delete_subscription_tier(&self, tier_id: uuid::Uuid) -> Result<(), MMError>;

    /// Lazily ensure a virtual "Spectator" tier (tier_level 0, price 0,
    /// spectator permissions) exists for `(creator, room)`.
    ///
    /// This is the floor every non-subscriber falls back to inside a room:
    /// read + tip only. Idempotent — does nothing if the row already exists
    /// (uniqueness on `(creator_user_id, COALESCE(room_id,''), tier_level)`).
    /// Called lazily on first creator touch of a room (e.g. `GET /creator/me?room_id=`).
    async fn ensure_spectator_tier(
        &self,
        creator_user_id: &str,
        room_id: &str,
    ) -> Result<(), MMError>;

    /// Update a tier's mutable fields.
    async fn update_tier(
        &self,
        id: uuid::Uuid,
        name: Option<&str>,
        description: Option<&str>,
        perks_json: Option<&serde_json::Value>,
    ) -> Result<(), MMError>;

    /// Deactivate a tier (set is_active = false).
    async fn deactivate_tier(&self, id: uuid::Uuid) -> Result<(), MMError>;

    // ===================================================================
    // Monetization: Subscriptions
    // ===================================================================

    /// Create a new subscription.
    async fn create_subscription(
        &self,
        subscriber_user_id: &str,
        creator_user_id: &str,
        tier_id: uuid::Uuid,
        stripe_subscription_id: Option<&str>,
        current_period_end: DateTime<Utc>,
    ) -> Result<Subscription, MMError>;

    /// Get a subscription by subscriber + creator pair.
    async fn get_subscription(
        &self,
        subscriber_user_id: &str,
        creator_user_id: &str,
    ) -> Result<Option<Subscription>, MMError>;

    /// Update a subscription's status.
    async fn update_subscription_status(
        &self,
        id: uuid::Uuid,
        status: SubscriptionStatus,
    ) -> Result<(), MMError>;

    /// Cancel a subscription.
    async fn cancel_subscription(&self, id: uuid::Uuid) -> Result<(), MMError>;

    /// Get all subscriptions for a subscriber, newest first.
    async fn get_user_subscriptions(
        &self,
        subscriber_user_id: &str,
    ) -> Result<Vec<Subscription>, MMError>;

    // ===================================================================
    // Monetization: Content Gates
    // ===================================================================

    /// Create a content gate for a stream or recording.
    async fn create_content_gate(
        &self,
        content_type: &str,
        content_id: &str,
        creator_user_id: &str,
        min_tier_level: i32,
        preview_seconds: i32,
    ) -> Result<ContentGate, MMError>;

    /// Get a content gate by content type + content ID.
    async fn get_content_gate(
        &self,
        content_type: &str,
        content_id: &str,
    ) -> Result<Option<ContentGate>, MMError>;

    /// Delete a content gate by content type + content ID.
    async fn delete_content_gate(
        &self,
        content_type: &str,
        content_id: &str,
    ) -> Result<(), MMError>;

    // ===================================================================
    // Discovery & Recommendations
    // ===================================================================

    /// Record a user interaction (view, like, share) on a stream.
    async fn record_interaction(
        &self,
        user_id: &str,
        stream_id: &str,
        action_type: &str,
        view_duration: Option<i32>,
    ) -> Result<UserInteraction, MMError>;

    /// Per-action interaction counts for a stream, plus whether `user_id`
    /// recorded a "like" on it. Backs the client like-count display.
    async fn interaction_summary(
        &self,
        user_id: &str,
        stream_id: &str,
    ) -> Result<InteractionSummary, MMError>;

    /// Per-user payments sandbox (V047). Returns true only for an
    /// explicitly enabled row — absent/false means the REAL provider
    /// (fail closed toward real money, never toward mock).
    async fn mock_payments_enabled(&self, user_id: &str) -> Result<bool, MMError>;

    /// Auto-settle preference for an allowlisted user (V047). Absent row →
    /// false (fail closed: manual settle only).
    async fn mock_auto_settle(&self, user_id: &str) -> Result<bool, MMError>;

    /// Upsert a sandbox row (admin-only at the API layer). Idempotent.
    async fn set_mock_payments(
        &self,
        user_id: &str,
        enabled: bool,
        auto_settle: bool,
        updated_by: &str,
    ) -> Result<MockUser, MMError>;

    /// Sandbox allowlist for the admin list endpoint.
    async fn list_mock_users(&self) -> Result<Vec<MockUser>, MMError>;

    /// Startup seed: insert an allowlist row only when absent — never
    /// overwrites admin-managed state (a restart must not re-enable a
    /// user the admin disabled, nor clear auto_settle).
    async fn seed_mock_user(&self, user_id: &str) -> Result<(), MMError>;

    /// Append a security-audit row (admin toggles, mock settlements, ...).
    async fn record_audit_event(
        &self,
        event_type: &str,
        user_id: Option<&str>,
        details: serde_json::Value,
    ) -> Result<(), MMError>;

    /// Follow a creator.
    async fn follow_creator(
        &self,
        user_id: &str,
        creator_user_id: &str,
    ) -> Result<CreatorFollow, MMError>;

    /// Unfollow a creator.
    async fn unfollow_creator(&self, user_id: &str, creator_user_id: &str) -> Result<(), MMError>;

    /// Get all creators a user follows.
    async fn get_followed_creators(&self, user_id: &str) -> Result<Vec<CreatorFollow>, MMError>;

    /// Get all followers of a creator (reverse of [`Database::get_followed_creators`]).
    async fn get_creator_followers(
        &self,
        creator_user_id: &str,
    ) -> Result<Vec<CreatorFollow>, MMError>;

    /// Record the hidden personal follow room for a (follower, creator)
    /// pair, replacing any previous room id for the pair.
    async fn upsert_follow_room(
        &self,
        follower_user_id: &str,
        creator_user_id: &str,
        room_id: &str,
    ) -> Result<FollowRoom, MMError>;

    /// Record `room_id` as the follow room of a pair that has none. A room that is stored
    /// already stays. Returns the one that is stored now.
    async fn keep_follow_room(
        &self,
        follower_user_id: &str,
        creator_user_id: &str,
        room_id: &str,
    ) -> Result<FollowRoom, MMError>;

    /// Look up the hidden personal follow room for a pair, if one exists.
    async fn get_follow_room(
        &self,
        follower_user_id: &str,
        creator_user_id: &str,
    ) -> Result<Option<FollowRoom>, MMError>;

    /// Forget the room mapping for a pair (the Matrix-side membership is
    /// torn down separately by the caller).
    async fn delete_follow_room(
        &self,
        follower_user_id: &str,
        creator_user_id: &str,
    ) -> Result<(), MMError>;

    /// Block a user from following a creator (also checked at follow time).
    async fn block_user(
        &self,
        creator_user_id: &str,
        blocked_user_id: &str,
    ) -> Result<CreatorBlock, MMError>;

    /// Remove a creator-side block.
    async fn unblock_user(
        &self,
        creator_user_id: &str,
        blocked_user_id: &str,
    ) -> Result<(), MMError>;

    /// Whether a user is blocked by a creator.
    async fn is_blocked_by(&self, creator_user_id: &str, user_id: &str) -> Result<bool, MMError>;

    /// Streamer preference: may new followers read past notices in their
    /// follow room? Defaults to `true` when no row exists.
    async fn get_notify_history_visible(&self, creator_user_id: &str) -> Result<bool, MMError>;

    /// Set the streamer history preference (applies to rooms created
    /// after the change; existing rooms keep their creation-time setting).
    async fn set_notify_history_visible(
        &self,
        creator_user_id: &str,
        history_visible: bool,
    ) -> Result<(), MMError>;

    /// Replace the trending cache for a given period with new entries.
    async fn update_trending_cache(
        &self,
        period: &str,
        entries: &[TrendingEntry],
    ) -> Result<(), MMError>;

    /// Get trending entries for a period, ordered by score descending.
    async fn get_trending(&self, period: &str, limit: i64) -> Result<Vec<TrendingEntry>, MMError>;

    /// Get all content categories, ordered by display_order.
    async fn get_categories(&self) -> Result<Vec<ContentCategory>, MMError>;

    /// List creator profiles with optional search, ordered by display_name.
    async fn list_creators(&self, limit: i64, offset: i64) -> Result<Vec<CreatorProfile>, MMError>;
}
