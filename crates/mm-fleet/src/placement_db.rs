//! Placement facts from the database (spec §5.2) and the zone holds outcome handling writes
//! (§5.3). The pure rules live in `placement`.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::PgPool;

use crate::checks::Stock;
use crate::nodes_db::LIVE_GPU;
use crate::placement::{BroadcastTranscoding, ProviderFacts, ZoneFacts};
use crate::providers_db as pdb;
use crate::rent::QUOTA_HOLD_SECS;
use crate::roles::{Backend, Purpose, Role};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CooldownRow {
    pub provider_id: String,
    pub zone: String,
    pub until: DateTime<Utc>,
    pub reason: String,
}

/// Every zone on hold, one row per zone, by provider and zone: the stored capacity and quota
/// holds, and every zone of a provider whose last relays never answered
/// ([`crate::relay_starts`]). Where both apply, the one that ends later.
pub async fn cooldowns(pool: &PgPool) -> sqlx::Result<Vec<CooldownRow>> {
    let rows: Vec<(String, String, DateTime<Utc>, String)> =
        sqlx::query_as("SELECT provider_id, zone, until, reason FROM mm_fleet_zone_cooldown")
            .fetch_all(pool)
            .await?;
    let mut holds: BTreeMap<(String, String), (DateTime<Utc>, String)> = rows
        .into_iter()
        .map(|(provider_id, zone, until, reason)| ((provider_id, zone), (until, reason)))
        .collect();
    for paused in crate::relay_starts::failed_starts(pool).await? {
        let Some(until) = paused.paused_until() else {
            continue;
        };
        let zones: Vec<String> =
            sqlx::query_scalar("SELECT zone FROM mm_fleet_provider_zones WHERE provider_id = $1")
                .bind(&paused.provider_id)
                .fetch_all(pool)
                .await?;
        for zone in zones {
            let pause = (until, crate::relay_starts::HOLD_REASON.to_string());
            holds
                .entry((paused.provider_id.clone(), zone))
                .and_modify(|hold| {
                    if hold.0 < until {
                        *hold = pause.clone();
                    }
                })
                .or_insert(pause);
        }
    }
    Ok(holds
        .into_iter()
        .map(|((provider_id, zone), (until, reason))| CooldownRow {
            provider_id,
            zone,
            until,
            reason,
        })
        .collect())
}

/// Reads a status column the strategies use (prices, stock). The rules ignore both, so a
/// value that does not parse is dropped rather than failing the whole placement — but not
/// silently: the log names the provider and the column. Never the value, which came from a
/// provider API, and never the parse error, which quotes it.
fn read_or_ignore<T: serde::de::DeserializeOwned + Default>(
    provider_id: &str,
    column: &str,
    value: &serde_json::Value,
) -> T {
    serde_json::from_value(value.clone()).unwrap_or_else(|_| {
        tracing::warn!(
            provider_id = %provider_id,
            column,
            "provider status column could not be read; ignored"
        );
        T::default()
    })
}

/// Live providers, in priority order, as placement sees them; and the GPU nodes live across
/// every provider — including nodes no provider row claims, because the global cap is about
/// machines that may be billing, not about bookkeeping.
///
/// The order is part of the contract: providers come back in configured priority order and each
/// provider's zones in its configured failover order, because the strategy this crate ships
/// ranks candidates by the order the facts list them.
pub async fn load_facts(pool: &PgPool) -> sqlx::Result<(Vec<ProviderFacts>, i64)> {
    let providers = pdb::list(pool).await?;
    let live: Vec<(Option<String>, i64)> = sqlx::query_as(&format!(
        "SELECT provider_ref, count(*)::BIGINT FROM mm_fleet_nodes
          WHERE {LIVE_GPU}
          GROUP BY provider_ref"
    ))
    .fetch_all(pool)
    .await?;
    let global: i64 = live.iter().map(|(_, n)| *n).sum();
    let holds = cooldowns(pool).await?;

    let facts = providers
        .into_iter()
        .map(|p| {
            let id = p.row.id.clone();
            let gpu_nodes_live = live
                .iter()
                .find(|(r, _)| r.as_deref() == Some(id.as_str()))
                .map_or(0, |(_, n)| *n);
            let prices: BTreeMap<String, f64> = p
                .status
                .as_ref()
                .map(|s| read_or_ignore(&id, "prices", &s.prices))
                .unwrap_or_default();
            let stock: BTreeMap<String, BTreeMap<String, Stock>> = p
                .status
                .as_ref()
                .map(|s| read_or_ignore(&id, "stock", &s.stock))
                .unwrap_or_default();
            let zones = p
                .zones
                .iter()
                .map(|z| {
                    let hold = holds
                        .iter()
                        .find(|h| h.provider_id == id && h.zone == z.zone);
                    ZoneFacts {
                        zone: z.zone.clone(),
                        region: z.region.clone(),
                        sizes: z.sizes.clone(),
                        cooldown_until: hold.map(|h| h.until),
                        cooldown_reason: hold.map(|h| h.reason.clone()),
                        stock: stock.get(&z.zone).cloned().unwrap_or_default(),
                    }
                })
                .collect();
            ProviderFacts {
                kind: p.row.kind.clone(),
                purpose: p.row.purpose.clone(),
                enabled: p.row.enabled,
                bench_state: p.row.bench_state.clone(),
                credential_entered_at: p.credential.as_ref().map(|c| c.entered_at),
                status_state: p.status.as_ref().map(|s| s.state.clone()),
                status_checked_at: p.status.as_ref().map(|s| s.checked_at),
                transcode_image: p.row.transcode_image.clone(),
                max_gpu_nodes: p.row.max_gpu_nodes,
                gpu_nodes_live,
                prices,
                zones,
                id,
            }
        })
        .collect();
    Ok((facts, global))
}

/// Holds a zone until `until`. A shorter hold never cuts a longer one: a stock-out cooldown
/// landing on a zone already held a day for quota keeps the day.
pub async fn set_cooldown(
    pool: &PgPool,
    provider_id: &str,
    zone: &str,
    until: DateTime<Utc>,
    reason: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO mm_fleet_zone_cooldown (provider_id, zone, until, reason) VALUES ($1, $2, $3, $4)
         ON CONFLICT (provider_id, zone) DO UPDATE SET
             reason = CASE WHEN excluded.until > mm_fleet_zone_cooldown.until
                           THEN excluded.reason ELSE mm_fleet_zone_cooldown.reason END,
             until  = GREATEST(mm_fleet_zone_cooldown.until, excluded.until)",
    )
    .bind(provider_id)
    .bind(zone)
    .bind(until)
    .bind(reason)
    .execute(pool)
    .await?;
    Ok(())
}

/// A successful Test connection lifts this provider's quota holds: the operator is saying
/// the account was fixed (a quota ticket granted). Providers that report no quota (Scaleway)
/// could never lift them any other way.
///
/// Only the holds set before `set_before` go: the check began at that instant, so it says
/// nothing about a quota refusal the rent loop recorded while it ran. A quota hold lasts
/// `QUOTA_HOLD_SECS` from when it was set, so one set before `set_before` ends no later than
/// `set_before + QUOTA_HOLD_SECS`; a hold set after (or a hold renewed after, which only ever
/// moves its end later) ends beyond that and stays. The test connection passes its verdict's
/// `checked_at` (the database's clock when the check began); a hold's end comes from the rent
/// loop's clock. The guard therefore needs the two to agree to within the length of a check: a
/// runner clock ahead of the database keeps a hold it could have lifted, one behind by more than
/// the check took lifts a hold set during it (the unguarded behaviour).
pub async fn clear_quota_holds(
    pool: &PgPool,
    provider_id: &str,
    set_before: DateTime<Utc>,
) -> sqlx::Result<u64> {
    Ok(sqlx::query(
        "DELETE FROM mm_fleet_zone_cooldown
          WHERE provider_id = $1 AND reason = 'quota' AND until <= $2 + make_interval(secs => $3)",
    )
    .bind(provider_id)
    .bind(set_before)
    .bind(QUOTA_HOLD_SECS as f64)
    .execute(pool)
    .await?
    .rows_affected())
}

pub async fn purge_expired_cooldowns(pool: &PgPool) -> sqlx::Result<u64> {
    Ok(
        sqlx::query("DELETE FROM mm_fleet_zone_cooldown WHERE until < now() - interval '1 day'")
            .execute(pool)
            .await?
            .rows_affected(),
    )
}

/// Could a role whose backend is `terraform` get any machine at all: an enabled provider
/// whose kind has a Terraform module and one of whose zones has a size for the role.
pub async fn terraform_capable(pool: &PgPool, role: Role) -> sqlx::Result<bool> {
    Ok(pdb::list(pool).await?.iter().any(|p| {
        p.row.enabled
            && pdb::terraform_module(&p.row.kind).is_some()
            && p.zones.iter().any(|z| {
                z.sizes
                    .get(role.as_str())
                    .is_some_and(|s| !s.trim().is_empty())
            })
    }))
}

/// Could a relay media path get any relay node viewers can be placed on: an enabled provider
/// one of whose zones has a fan-out size and whose relays carry a viewer capacity
/// ([`crate::rent::relay_viewer_capacity`]; Hetzner today). The provider filter of
/// `terraform_capable` for the fan-out role, without its Terraform-module condition.
pub async fn relay_capable(pool: &PgPool) -> sqlx::Result<bool> {
    Ok(relay_capacity(pool).await?.is_some())
}

/// The viewer capacity the relay pool is sized with: the smallest a relay of any provider
/// [`relay_capable`] counts would be stamped with, so the pool never counts on more than the
/// relay it actually gets can serve. `None` when no such provider is enabled.
pub async fn relay_capacity(pool: &PgPool) -> sqlx::Result<Option<u32>> {
    Ok(pdb::list(pool)
        .await?
        .iter()
        .filter(|p| {
            p.row.enabled
                && p.zones.iter().any(|z| {
                    z.sizes
                        .get(Role::Fanout.as_str())
                        .is_some_and(|s| !s.trim().is_empty())
                })
        })
        .filter_map(|p| crate::rent::relay_viewer_capacity(&p.row.kind))
        .min())
}

/// Transcode supply from the providers' configuration (spec §6.4 gate b), for mm-core's planner.
pub struct PgTranscodeSupply {
    pool: PgPool,
    config: mm_core::config_handle::ConfigHandle,
    transcoding: BroadcastTranscoding,
}

impl PgTranscodeSupply {
    pub fn new(pool: PgPool, config: mm_core::config_handle::ConfigHandle) -> Self {
        Self {
            pool,
            config,
            transcoding: BroadcastTranscoding::default(),
        }
    }

    /// For tests of the supply rules, which are kept for the day it is built.
    pub fn with_broadcast_transcoding(mut self, transcoding: BroadcastTranscoding) -> Self {
        self.transcoding = transcoding;
        self
    }
}

/// Ready exactly when placement would offer a candidate for a NEW broadcast transcoder in the
/// region: the gate and the rental apply the same rules, so they cannot disagree about whether
/// a provider has transcode software, a zone and room under the caps.
#[async_trait::async_trait]
impl crate::runner::TranscodeSupply for PgTranscodeSupply {
    async fn ready(&self, region: &str) -> Result<bool, String> {
        let cfg = self.config.load();
        let backend =
            Backend::parse(&cfg.fleet.create_backend_transcode).unwrap_or(Backend::Terraform);
        let (facts, live) = load_facts(&self.pool).await.map_err(|e| e.to_string())?;
        let req = crate::placement::PlacementRequest {
            role: Role::Transcode,
            region: region.to_string(),
            purpose: Purpose::Broadcast,
            backend,
            now: Utc::now(),
            pinned_provider_id: None,
        };
        let limits = crate::placement::Limits {
            max_gpu_nodes: cfg.fleet.max_gpu_nodes,
            gpu_nodes_live: live,
        };
        Ok(
            !crate::placement::eligible_when(&facts, &req, &limits, self.transcoding)
                .candidates
                .is_empty(),
        )
    }
}
