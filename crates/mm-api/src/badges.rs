//! Chat badges API (Twitch P0 #6, TWITCH-63/64).
//!
//! Badges are derived on the content server, never read from message
//! content: creator/moderator from the room's Matrix power levels,
//! subscriber from the active subscription to a room creator. Results are
//! cached for 30 s per (room, id list), so a new subscription
//! appears within 30 s and a cancelled one drops when its entitlement
//! ends. The tier-badge opt-out is applied fresh on every request, so
//! hiding takes effect immediately.
//!
//! Members only (TWITCH-76): a caller who has not joined the room learns
//! nothing, and nor does anyone about a user who has not joined it. Both get
//! the usual entry with empty roles and null tier fields.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::{
    Json,
    extract::{Path, Query, State},
    routing::{get, put},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

use mm_core::error::{ErrorCode, MMError};
use mm_core::types::UserId;
use mm_db::badge_db;
use mm_matrix::client::{HomeserverClient, RoomPower};

use crate::error::ApiError;
use crate::middleware::AuthUser;
use crate::state::SharedState;

const CACHE_TTL: Duration = Duration::from_secs(30);
/// Most (room, id list) entries held at once; at the cap the oldest one goes.
const CACHE_MAX_ENTRIES: usize = 2048;
const MAX_BATCH: usize = 100;

pub fn routes(state: SharedState) -> axum::Router {
    axum::Router::new()
        .route("/rooms/{room_id}/badges", get(room_badges))
        .route("/me/badge-prefs", get(get_badge_prefs))
        .route("/me/badge-prefs", put(put_badge_prefs))
        .with_state(state)
}

fn db_err(e: sqlx::Error) -> MMError {
    MMError::Database(e.to_string())
}

#[derive(Debug, Clone, PartialEq)]
struct UserBadges {
    roles: Vec<&'static str>,
    tier_name: Option<String>,
    tier_level: Option<i32>,
    badge_url: Option<String>,
}

type BadgeCache = HashMap<String, (Instant, HashMap<String, UserBadges>)>;

fn cache() -> &'static Mutex<BadgeCache> {
    static CACHE: OnceLock<Mutex<BadgeCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Insert with housekeeping: drop entries at or past `ttl`, and when a new
/// key would exceed `cap`, evict the oldest entry first.
fn cache_insert(
    map: &mut BadgeCache,
    key: String,
    value: HashMap<String, UserBadges>,
    now: Instant,
    ttl: Duration,
    cap: usize,
) {
    map.retain(|_, (at, _)| now.saturating_duration_since(*at) < ttl);
    if !map.contains_key(&key) && map.len() >= cap {
        if let Some(oldest) = map
            .iter()
            .min_by_key(|(_, (at, _))| *at)
            .map(|(k, _)| k.clone())
        {
            map.remove(&oldest);
        }
    }
    map.insert(key, (now, value));
}

/// Pure derivation, unit-tested: the room's power (levels plus room-v12
/// creators) + active tier badges → per-user badge sets. Opt-out filtering
/// happens afterwards, per request.
fn derive_badges(
    power: &RoomPower,
    tier_badges: &[badge_db::TierBadge],
    user_ids: &[String],
) -> HashMap<String, UserBadges> {
    let mut out = HashMap::new();
    for user in user_ids {
        let pl = power.level_of(user);
        let mut roles = Vec::new();
        if pl >= 100 {
            roles.push("creator");
        } else if pl >= 50 {
            roles.push("moderator");
        }
        let tier = tier_badges
            .iter()
            .filter(|b| &b.subscriber_user_id == user)
            .max_by_key(|b| b.tier_level);
        out.insert(
            user.clone(),
            UserBadges {
                roles,
                tier_name: tier.map(|t| t.tier_name.clone()),
                tier_level: tier.map(|t| t.tier_level),
                // An empty string is how the tier API clears the badge.
                badge_url: tier
                    .and_then(|t| t.badge_url.clone())
                    .filter(|u| !u.is_empty()),
            },
        );
    }
    out
}

#[derive(Debug, Deserialize)]
pub struct BadgesQuery {
    pub user_ids: Option<String>,
}

/// The `user_ids` query value as a sorted, de-duplicated id list: 400 when it
/// is empty or names more than [`MAX_BATCH`] ids.
fn parse_user_ids(raw: &str) -> Result<Vec<String>, MMError> {
    let mut user_ids: Vec<String> = raw
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    user_ids.sort();
    user_ids.dedup();
    if user_ids.is_empty() {
        return Err(MMError::api(
            ErrorCode::InvalidRequest,
            "user_ids query parameter is required",
        ));
    }
    if user_ids.len() > MAX_BATCH {
        return Err(MMError::api(
            ErrorCode::InvalidRequest,
            "at most 100 user_ids per request",
        ));
    }
    Ok(user_ids)
}

async fn room_badges(
    auth: AuthUser,
    State(state): State<SharedState>,
    Path(room_id): Path<String>,
    Query(q): Query<BadgesQuery>,
) -> Result<Json<Value>, ApiError> {
    crate::access::require_room_id(&room_id)?;
    let user_ids = parse_user_ids(&q.user_ids.unwrap_or_default())?;
    let cfg = state.config();
    let body = room_badges_for(
        &state.signup_pool,
        &state.hs_client,
        mm_core::http::shared(),
        &cfg.matrix.homeserver_url,
        &cfg.matrix.synapse_admin_token,
        &auth.user_id,
        &room_id,
        &user_ids,
    )
    .await?;
    Ok(Json(body))
}

/// The body of `GET /rooms/{room_id}/badges`: one entry per id in
/// `user_ids` (already parsed by [`parse_user_ids`]), as
/// `{ "room_id", "badges": [...] }`.
///
/// Only a caller who has joined the room gets badges, and only for ids that
/// have joined it; every other entry has empty `roles` and null tier fields.
/// The caller's membership comes from
/// [`crate::membership::joined_rooms_or_none`], as for the room's stream and
/// recording listings, and fails closed. It is checked on every request,
/// before the cache and before any room read, so neither a cached answer nor
/// a homeserver error tells an outsider anything.
///
/// Public, and taking its dependencies as arguments, so tests can drive it
/// against a real database and a stub Synapse (`AppState` is impractical to
/// build in tests).
#[allow(clippy::too_many_arguments)]
pub async fn room_badges_for(
    pool: &PgPool,
    hs_client: &HomeserverClient,
    http: &reqwest::Client,
    homeserver_url: &str,
    synapse_admin_token: &str,
    caller: &UserId,
    room_id: &str,
    user_ids: &[String],
) -> Result<Value, MMError> {
    let joined = crate::membership::joined_rooms_or_none(
        http,
        homeserver_url,
        synapse_admin_token,
        &caller.0,
    )
    .await;
    let derived = if joined.iter().any(|r| r == room_id) {
        member_badges(pool, hs_client, room_id, user_ids).await?
    } else {
        HashMap::new()
    };

    // Opt-out applies fresh: hiding is effective at once, for everyone.
    let refs: Vec<&str> = user_ids.iter().map(String::as_str).collect();
    let hidden: HashSet<String> = badge_db::hidden_users(pool, &refs)
        .await
        .map_err(db_err)?
        .into_iter()
        .collect();

    let badges: Vec<Value> = user_ids
        .iter()
        .map(|u| {
            let b = derived.get(u);
            let hide = hidden.contains(u);
            json!({
                "user_id": u,
                "roles": b.map(|b| b.roles.clone()).unwrap_or_default(),
                "tier_name": if hide { None } else { b.and_then(|b| b.tier_name.clone()) },
                "tier_level": if hide { None } else { b.and_then(|b| b.tier_level) },
                "badge_url": if hide { None } else { b.and_then(|b| b.badge_url.clone()) },
            })
        })
        .collect();
    Ok(json!({ "room_id": room_id, "badges": badges }))
}

/// Badges of the ids in `user_ids` that have joined `room_id`, cached for
/// [`CACHE_TTL`] per (room, id list). Ids that have not joined are left out,
/// so their entries come back empty. Call it only for a caller who has
/// joined the room.
async fn member_badges(
    pool: &PgPool,
    hs_client: &HomeserverClient,
    room_id: &str,
    user_ids: &[String],
) -> Result<HashMap<String, UserBadges>, MMError> {
    let cache_key = format!("{room_id}|{}", user_ids.join(","));
    let hit = cache()
        .lock()
        .ok()
        .and_then(|c| c.get(&cache_key).cloned())
        .filter(|(at, _)| at.elapsed() < CACHE_TTL);
    if let Some((_, v)) = hit {
        return Ok(v);
    }

    let power = hs_client.get_room_power(room_id).await?;
    let joined: HashSet<String> = hs_client
        .get_joined_members(room_id)
        .await?
        .into_iter()
        .collect();
    let members: Vec<String> = user_ids
        .iter()
        .filter(|u| joined.contains(*u))
        .cloned()
        .collect();
    // Room v12 creators are not in power_levels; creators() includes them, so
    // their subscribers get tier badges too.
    let refs: Vec<&str> = members.iter().map(String::as_str).collect();
    let mut tiers = Vec::new();
    for creator in &power.creators() {
        tiers.extend(
            badge_db::active_tier_badges(pool, creator, &refs)
                .await
                .map_err(db_err)?,
        );
    }
    let derived = derive_badges(&power, &tiers, &members);
    if let Ok(mut c) = cache().lock() {
        cache_insert(
            &mut c,
            cache_key,
            derived.clone(),
            Instant::now(),
            CACHE_TTL,
            CACHE_MAX_ENTRIES,
        );
    }
    Ok(derived)
}

async fn get_badge_prefs(
    auth: AuthUser,
    State(state): State<SharedState>,
) -> Result<Json<Value>, ApiError> {
    let hide = badge_db::hides_tier_badge(&state.signup_pool, auth.user_id.0.as_str())
        .await
        .map_err(db_err)?;
    Ok(Json(json!({ "hide_tier_badge": hide })))
}

#[derive(Debug, Deserialize)]
pub struct BadgePrefsRequest {
    pub hide_tier_badge: bool,
}

async fn put_badge_prefs(
    auth: AuthUser,
    State(state): State<SharedState>,
    Json(req): Json<BadgePrefsRequest>,
) -> Result<Json<Value>, ApiError> {
    badge_db::set_hide_tier_badge(
        &state.signup_pool,
        auth.user_id.0.as_str(),
        req.hide_tier_badge,
    )
    .await
    .map_err(db_err)?;
    Ok(Json(json!({ "hide_tier_badge": req.hide_tier_badge })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tiers() -> Vec<badge_db::TierBadge> {
        vec![badge_db::TierBadge {
            subscriber_user_id: "@fan:test".into(),
            tier_name: "Gold".into(),
            tier_level: 3,
            badge_url: Some("https://example.com/g.png".into()),
        }]
    }

    fn power(users: Value, privileged_creators: &[&str]) -> RoomPower {
        RoomPower {
            levels: serde_json::from_value(json!({ "users": users })).unwrap(),
            privileged_creators: privileged_creators.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn derivation_roles_and_tier() {
        let pl = power(
            json!({"@owner:test": 100, "@mod:test": 50, "@fan:test": 0}),
            &[],
        );
        let users: Vec<String> = ["@owner:test", "@mod:test", "@fan:test", "@nobody:test"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let out = derive_badges(&pl, &tiers(), &users);
        assert_eq!(out["@owner:test"].roles, vec!["creator"]);
        assert_eq!(out["@mod:test"].roles, vec!["moderator"]);
        assert!(out["@fan:test"].roles.is_empty());
        assert_eq!(out["@fan:test"].tier_name.as_deref(), Some("Gold"));
        assert_eq!(out["@nobody:test"].tier_name, None);
    }

    #[test]
    fn a_v12_creator_missing_from_power_levels_is_a_creator() {
        // Room v12 (MSC4289): the creator is never listed in power_levels.
        let pl = power(json!({"@mmbot:test": 100}), &["@owner:test"]);
        let users = vec!["@owner:test".to_string(), "@mmbot:test".to_string()];
        let out = derive_badges(&pl, &tiers(), &users);
        assert_eq!(out["@owner:test"].roles, vec!["creator"]);
        assert_eq!(out["@mmbot:test"].roles, vec!["creator"]);
    }

    fn ago(now: Instant, s: u64) -> Instant {
        now.checked_sub(Duration::from_secs(s)).unwrap()
    }

    fn keys(m: &BadgeCache) -> Vec<String> {
        let mut k: Vec<_> = m.keys().cloned().collect();
        k.sort();
        k
    }

    #[test]
    fn cache_ttl_is_30_s_and_cap_is_2048() {
        assert_eq!(CACHE_TTL, Duration::from_secs(30));
        assert_eq!(CACHE_MAX_ENTRIES, 2048);
    }

    #[test]
    fn insert_prunes_entries_at_or_past_the_ttl() {
        let now = Instant::now();
        let mut m = BadgeCache::new();
        m.insert("expired".into(), (ago(now, 31), HashMap::new()));
        m.insert("at-ttl".into(), (ago(now, 30), HashMap::new()));
        m.insert("fresh".into(), (ago(now, 29), HashMap::new()));
        cache_insert(
            &mut m,
            "new".into(),
            HashMap::new(),
            now,
            CACHE_TTL,
            CACHE_MAX_ENTRIES,
        );
        assert_eq!(keys(&m), vec!["fresh", "new"]);
    }

    #[test]
    fn insert_at_the_cap_evicts_the_oldest_entry() {
        let now = Instant::now();
        let mut m = BadgeCache::new();
        for (k, s) in [("a", 3), ("b", 2), ("c", 1)] {
            m.insert(k.into(), (ago(now, s), HashMap::new()));
        }
        cache_insert(&mut m, "d".into(), HashMap::new(), now, CACHE_TTL, 3);
        assert_eq!(keys(&m), vec!["b", "c", "d"]);
    }

    #[test]
    fn reinserting_a_key_at_the_cap_evicts_nothing_else() {
        let now = Instant::now();
        let mut m = BadgeCache::new();
        for (k, s) in [("a", 3), ("b", 2), ("c", 1)] {
            m.insert(k.into(), (ago(now, s), HashMap::new()));
        }
        cache_insert(&mut m, "a".into(), HashMap::new(), now, CACHE_TTL, 3);
        assert_eq!(keys(&m), vec!["a", "b", "c"]);
        assert_eq!(m["a"].0, now);
    }
}
