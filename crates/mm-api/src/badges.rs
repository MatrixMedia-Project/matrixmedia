//! Chat badges API (Twitch P0 #6, TWITCH-63/64).
//!
//! Badges are derived on the content server, never read from message
//! content: creator/moderator from the room's Matrix power levels,
//! subscriber from the active subscription to a room creator. Results are
//! cached for 60 s (the entitlement cache TTL), so a new subscription
//! appears within a minute and a cancelled one drops when its entitlement
//! ends. The tier-badge opt-out is applied fresh on every request, so
//! hiding takes effect immediately.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::{
    Json,
    extract::{Path, Query, State},
    routing::{get, put},
};
use serde::Deserialize;
use serde_json::{Value, json};

use mm_core::error::{ErrorCode, MMError};
use mm_db::badge_db;
use mm_matrix::client::RoomPower;

use crate::error::ApiError;
use crate::middleware::AuthUser;
use crate::state::SharedState;

const CACHE_TTL: Duration = Duration::from_secs(60);
const MAX_BATCH: usize = 100;

pub fn routes(state: SharedState) -> axum::Router {
    axum::Router::new()
        .route("/rooms/{room_id}/badges", get(room_badges))
        .route("/me/badge-prefs", get(get_badge_prefs))
        .route("/me/badge-prefs", put(put_badge_prefs))
        .with_state(state)
}

fn db_err(e: sqlx::Error) -> ApiError {
    MMError::Database(e.to_string()).into()
}

#[derive(Debug, Clone, PartialEq)]
struct UserBadges {
    roles: Vec<&'static str>,
    tier_name: Option<String>,
    tier_level: Option<i32>,
    badge_url: Option<String>,
}

fn cache() -> &'static Mutex<HashMap<String, (Instant, HashMap<String, UserBadges>)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (Instant, HashMap<String, UserBadges>)>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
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
                badge_url: tier.and_then(|t| t.badge_url.clone()).filter(|u| !u.is_empty()),
            },
        );
    }
    out
}

#[derive(Debug, Deserialize)]
pub struct BadgesQuery {
    pub user_ids: Option<String>,
}

async fn room_badges(
    _auth: AuthUser,
    State(state): State<SharedState>,
    Path(room_id): Path<String>,
    Query(q): Query<BadgesQuery>,
) -> Result<Json<Value>, ApiError> {
    let raw = q.user_ids.unwrap_or_default();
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
        )
        .into());
    }
    if user_ids.len() > MAX_BATCH {
        return Err(MMError::api(
            ErrorCode::InvalidRequest,
            "at most 100 user_ids per request",
        )
        .into());
    }

    let cache_key = format!("{room_id}|{}", user_ids.join(","));
    let derived = {
        let hit = cache()
            .lock()
            .ok()
            .and_then(|c| c.get(&cache_key).cloned())
            .filter(|(at, _)| at.elapsed() < CACHE_TTL);
        match hit {
            Some((_, v)) => v,
            None => {
                let power = state
                    .hs_client
                    .get_room_power(&room_id)
                    .await
                    .map_err(|e| -> ApiError { e.into() })?;
                // Room v12 creators are not in power_levels; creators()
                // includes them, so their subscribers get tier badges too.
                let creators = power.creators();
                let refs: Vec<&str> = user_ids.iter().map(String::as_str).collect();
                let mut tiers = Vec::new();
                for creator in &creators {
                    tiers.extend(
                        badge_db::active_tier_badges(&state.signup_pool, creator, &refs)
                            .await
                            .map_err(db_err)?,
                    );
                }
                let derived = derive_badges(&power, &tiers, &user_ids);
                if let Ok(mut c) = cache().lock() {
                    c.insert(cache_key.clone(), (Instant::now(), derived.clone()));
                }
                derived
            }
        }
    };

    // Opt-out applies fresh: hiding is effective at once, for everyone.
    let refs: Vec<&str> = user_ids.iter().map(String::as_str).collect();
    let hidden: std::collections::HashSet<String> = badge_db::hidden_users(
        &state.signup_pool,
        &refs,
    )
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
    Ok(Json(json!({ "room_id": room_id, "badges": badges })))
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
}
