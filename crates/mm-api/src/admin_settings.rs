//! `/_mm/admin/v1/settings*` — dashboard-managed configuration (spec §7).
//!
//! Security rules enforced here: writes (PATCH, apply, test) need `AdminRole::Admin`;
//! Demo reads get every value hidden (audit rows lose their values and actor too);
//! secrets are never returned or logged; read-only keys are refused with where to change
//! them; a CORS change that would lock out the calling browser needs explicit
//! confirmation; moving a URL that secrets are sent to needs those secrets re-entered, and
//! a secret saved or tested while its URL is not settled (a move waiting for a restart)
//! needs that URL named in the same request.
//!
//! Every error body is `{error, message, problems?, current?}`. Malformed requests
//! (body, path or query) are `400 MM_INVALID_REQUEST` with a fixed message — the
//! deserializer's own message can quote the rejected input, which may be a secret.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header::ORIGIN};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use mm_core::config::{FleetMode, MediaPath};
use mm_core::settings::find;
use mm_core::settings::overlay::Problem;
use mm_db::settings_db::AuditRow;

use crate::middleware::{AdminAuth, AdminRole, origin_allowed};
use crate::settings_checks::{self, Check, CheckResult};
use crate::settings_service::{ApplyOutcome, BREAK_GLASS_APPLY_REFUSED, PatchError, SettingsService, SettingsView};

pub fn routes(svc: Arc<SettingsService>) -> Router {
    Router::new()
        .route("/settings", get(get_settings).patch(patch_settings))
        .route("/settings/apply", post(apply_settings))
        .route("/settings/audit", get(get_audit))
        .route("/settings/test/{check}", post(test_connection))
        .with_state(svc)
}

pub enum SettingsApiError {
    Forbidden,
    BadRequest(String),
    ReadOnly(String),
    NoKey(String),
    Invalid(Vec<Problem>),
    /// "Apply & restart" dry run failed (spec §6.3: 409 with the list).
    ApplyRefused(Vec<Problem>),
    /// "Apply & restart" cannot help (MM_SETTINGS_SAFE_MODE is set): 409 with the reason,
    /// also as the single problem so a client that lists problems shows it.
    ApplyBlocked(String),
    /// `expected_rev` is stale; carries the current state for the client to reload.
    Conflict(Option<Box<SettingsView>>),
    Lockout(String),
    ReenterSecrets(String),
    Internal,
}

impl IntoResponse for SettingsApiError {
    fn into_response(self) -> Response {
        use SettingsApiError::*;
        let (status, code, message, extra) = match self {
            Forbidden => (StatusCode::FORBIDDEN, "MM_FORBIDDEN", "admin access required".to_string(), json!({})),
            BadRequest(m) => (StatusCode::BAD_REQUEST, "MM_INVALID_REQUEST", m, json!({})),
            ReadOnly(m) => (StatusCode::BAD_REQUEST, "MM_SETTINGS_READ_ONLY", m, json!({})),
            NoKey(m) => (StatusCode::BAD_REQUEST, "MM_SETTINGS_NO_KEY", m, json!({})),
            Invalid(p) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "MM_SETTINGS_INVALID",
                "some values were rejected".to_string(),
                json!({ "problems": p }),
            ),
            ApplyRefused(p) => (
                StatusCode::CONFLICT,
                "MM_SETTINGS_INVALID",
                "not restarted: stored settings are invalid".to_string(),
                json!({ "problems": p }),
            ),
            ApplyBlocked(m) => (
                StatusCode::CONFLICT,
                "MM_SETTINGS_INVALID",
                format!("not restarted: {m}"),
                json!({ "problems": [Problem { key: "*".into(), reason: m }] }),
            ),
            Conflict(v) => (
                StatusCode::CONFLICT,
                "MM_SETTINGS_CONFLICT",
                "settings changed since you loaded them".to_string(),
                json!({ "current": v }),
            ),
            Lockout(m) => (StatusCode::CONFLICT, "MM_SETTINGS_LOCKOUT", m, json!({})),
            ReenterSecrets(m) => (StatusCode::CONFLICT, "MM_SETTINGS_REENTER_SECRETS", m, json!({})),
            Internal => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "MM_INTERNAL",
                "settings store unavailable".to_string(),
                json!({}),
            ),
        };
        let mut body = json!({ "error": code, "message": message });
        if let (Value::Object(b), Value::Object(e)) = (&mut body, extra) {
            b.extend(e);
        }
        (status, Json(body)).into_response()
    }
}

fn internal(e: sqlx::Error) -> SettingsApiError {
    tracing::error!(error = %e, "settings: store error");
    SettingsApiError::Internal
}

fn require_admin(auth: &AdminAuth) -> Result<(), SettingsApiError> {
    if matches!(auth.role, AdminRole::Admin) { Ok(()) } else { Err(SettingsApiError::Forbidden) }
}

impl From<PatchError> for SettingsApiError {
    fn from(e: PatchError) -> Self {
        match e {
            PatchError::Unknown(k) => Self::BadRequest(format!("unknown setting {k}")),
            PatchError::ReadOnly(m) => Self::ReadOnly(m),
            PatchError::NoKey(m) => Self::NoKey(m),
            PatchError::NeedsCredentials(m) => Self::ReenterSecrets(m),
            PatchError::Invalid(p) => Self::Invalid(p),
            // The PATCH handler attaches the current state; elsewhere the code alone is right.
            PatchError::Conflict { .. } => Self::Conflict(None),
            PatchError::BreakGlass => Self::ApplyBlocked(BREAK_GLASS_APPLY_REFUSED.into()),
            PatchError::Db(e) => internal(e),
        }
    }
}

async fn get_settings(
    auth: AdminAuth,
    State(svc): State<Arc<SettingsService>>,
) -> Result<Json<SettingsView>, SettingsApiError> {
    svc.view(auth.is_demo()).await.map(Json).map_err(internal)
}

#[derive(Deserialize)]
struct PatchBody {
    changes: BTreeMap<String, Value>,
    expected_rev: i64,
    #[serde(default)]
    confirm_lockout: bool,
}

/// Hand-written: `changes` can hold plaintext secret values, which must never reach a
/// `{:?}` log line. Only the key names are printed.
impl std::fmt::Debug for PatchBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PatchBody")
            .field("changes", &self.changes.keys().collect::<Vec<_>>())
            .field("expected_rev", &self.expected_rev)
            .field("confirm_lockout", &self.confirm_lockout)
            .finish()
    }
}

const PATCH_SHAPE: &str = "the body must be {\"changes\": {key: value}, \"expected_rev\": n, \"confirm_lockout\"?: bool}";

async fn patch_settings(
    auth: AdminAuth,
    State(svc): State<Arc<SettingsService>>,
    headers: HeaderMap,
    body: Result<Json<PatchBody>, JsonRejection>,
) -> Result<Json<SettingsView>, SettingsApiError> {
    require_admin(&auth)?;
    let Ok(Json(body)) = body else { return Err(SettingsApiError::BadRequest(PATCH_SHAPE.into())) };
    if body.changes.is_empty() {
        return Err(SettingsApiError::BadRequest("no changes".into()));
    }

    // Lock-out guard (spec §7): refuse a CORS list that would stop the browser making this
    // change from reaching the API. Only an origin the running list allows can lose access —
    // one it doesn't allow reached us same-origin (e.g. the dashboard behind a proxy), and
    // CORS never applies to that.
    if let (Some(new), Some(origin), false) =
        (body.changes.get("server.cors_origins"), headers.get(ORIGIN), body.confirm_lockout)
    {
        let valid = find("server.cors_origins").is_some_and(|d| d.validate(new).is_ok());
        let list: Vec<String> = serde_json::from_value(new.clone()).unwrap_or_default();
        let allowed_now = origin_allowed(&svc.handle().load().server.cors_origins, origin);
        if valid && allowed_now && !origin_allowed(&list, origin) {
            // Shown to the operator as is (the dashboard then asks whether to save anyway).
            return Err(SettingsApiError::Lockout(format!(
                "This list leaves out {}, the address this browser uses for the dashboard. Once saved, \
                 the dashboard can no longer reach the server from this browser.",
                origin.to_str().unwrap_or("this browser's address")
            )));
        }
    }

    // Spec §7 / R3: `terraform` for a role is refused unless some enabled provider with a
    // Terraform module has a size for it; otherwise that role could never get a machine.
    for (key, role) in [
        (
            "fleet.create_backend_transcode",
            mm_fleet::roles::Role::Transcode,
        ),
        ("fleet.create_backend_fanout", mm_fleet::roles::Role::Fanout),
    ] {
        if body.changes.get(key).and_then(|v| v.as_str()) == Some("terraform") {
            let capable = mm_fleet::placement_db::terraform_capable(svc.pool(), role)
                .await
                .map_err(internal)?;
            if !capable {
                return Err(SettingsApiError::BadRequest(format!(
                    "{key} = terraform needs an enabled provider with a Terraform module and a {} size \
                     (today only Scaleway has a module); add one first, or keep api",
                    role.as_str()
                )));
            }
        }
    }

    // A relay media path is refused while anything it needs is missing, or new streams would
    // count on relay nodes the fleet can never rent. Checked only when this request sets the
    // path (to a valid value; an invalid one is the save's 422), against the configuration the
    // request leaves behind. A request that leaves the path out is never refused here, so
    // lowering fleet.max_relay_nodes (or turning fleet.mode down, once it is editable here)
    // always goes through.
    if let Some(new) = body.changes.get("fleet.media_path")
        && find("fleet.media_path").is_some_and(|d| d.validate(new).is_ok())
        && let Some(path) = new.as_str().and_then(MediaPath::parse)
        && path != MediaPath::Core
    {
        let cfg = svc.handle().load();
        let mode = body
            .changes
            .get("fleet.mode")
            .and_then(|v| v.as_str())
            .and_then(FleetMode::parse)
            .unwrap_or(cfg.fleet.mode);
        let max_relay_nodes = body
            .changes
            .get("fleet.max_relay_nodes")
            .and_then(|v| v.as_u64())
            .map_or(cfg.fleet.max_relay_nodes, |n| {
                u32::try_from(n).unwrap_or(u32::MAX)
            });
        // The secret the switch client and the viewer proxy sign with (MM_SWITCH_AUTH_SECRET).
        let has_secret = !cfg.advertising.switch_auth_secret.trim().is_empty();
        let relay_capable = mm_fleet::placement_db::relay_capable(svc.pool())
            .await
            .map_err(internal)?;
        let backend = body
            .changes
            .get("fleet.create_backend_fanout")
            .and_then(|v| v.as_str())
            .unwrap_or(&cfg.fleet.create_backend_fanout);
        let blockers = media_path_blockers(
            path,
            mode,
            has_secret,
            max_relay_nodes,
            relay_capable,
            backend == "api",
        );
        if !blockers.is_empty() {
            return Err(SettingsApiError::BadRequest(format!(
                "fleet.media_path = {} needs: {}",
                path.as_str(),
                blockers.join("; ")
            )));
        }
    }

    // The other way round: nothing but the runner's provider API makes a relay that works, so
    // the backend stays `api` while the path the request leaves behind counts on relays. Only a
    // request that sets the backend is refused. A pair saved before this check existed blocks no
    // other change, and either half of it can be corrected alone.
    if body
        .changes
        .get("fleet.create_backend_fanout")
        .and_then(|v| v.as_str())
        == Some("terraform")
    {
        let path = match body.changes.get("fleet.media_path") {
            Some(new) => new.as_str().and_then(MediaPath::parse),
            None => Some(svc.handle().load().fleet.media_path),
        };
        if path.is_some_and(|p| p != MediaPath::Core) {
            return Err(SettingsApiError::BadRequest(
                "fleet.create_backend_fanout = terraform makes no relays, and fleet.media_path \
                 counts on them; set fleet.media_path to core first, or in the same change"
                    .into(),
            ));
        }
    }

    // Notice balances the credit rules would drop are refused instead, so a saved list is
    // the list in force. Checked only on a valid list (anything else is the save's 422).
    if let Some(new) = body.changes.get("fleet.credit_notify_at")
        && find("fleet.credit_notify_at").is_some_and(|d| d.validate(new).is_ok())
        && !notify_at_entries_are_whole_amounts(new)
    {
        return Err(SettingsApiError::BadRequest(
            "fleet.credit_notify_at entries are whole amounts in minor units, for example 500".into(),
        ));
    }

    match svc.save(&body.changes, body.expected_rev, &auth.actor()).await {
        // Committed: always answered as a success (never 500 if reading back fails).
        Ok(saved) => Ok(Json(svc.view_after_save(saved).await)),
        Err(PatchError::Conflict { .. }) => {
            Err(SettingsApiError::Conflict(Some(Box::new(svc.view(false).await.map_err(internal)?))))
        }
        Err(e) => Err(e.into()),
    }
}

/// What a `fleet.media_path` value still needs before it can be saved, in a fixed order;
/// empty when nothing is missing. `relay_entry` is refused outright in this version, so it
/// reports only that, whatever else is missing.
fn media_path_blockers(
    value: MediaPath,
    mode: FleetMode,
    has_secret: bool,
    max_relay_nodes: u32,
    relay_capable: bool,
    api_makes_relays: bool,
) -> Vec<&'static str> {
    match value {
        MediaPath::Core => Vec::new(),
        MediaPath::RelayEntry => vec!["relay_entry is not available in this version"],
        MediaPath::RelayAfterThreshold => [
            (mode != FleetMode::On, "fleet.mode must be on"),
            (
                !has_secret,
                "a switch auth secret must be set (MM_SWITCH_AUTH_SECRET)",
            ),
            (
                max_relay_nodes == 0,
                "fleet.max_relay_nodes must be at least 1",
            ),
            (
                !relay_capable,
                "an enabled VPS provider whose relays can serve viewers is required (Hetzner today)",
            ),
            (
                !api_makes_relays,
                "fleet.create_backend_fanout must be api",
            ),
        ]
        .into_iter()
        .filter_map(|(missing, need)| missing.then_some(need))
        .collect(),
    }
}

/// Is every entry of a `fleet.credit_notify_at` list a positive whole number? The same
/// rule `FleetConfig::credit_settings` reads the list by.
fn notify_at_entries_are_whole_amounts(list: &Value) -> bool {
    list.as_array().into_iter().flatten().all(|item| {
        item.as_str()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .is_some_and(|n| n > 0)
    })
}

async fn apply_settings(
    auth: AdminAuth,
    State(svc): State<Arc<SettingsService>>,
) -> Result<Response, SettingsApiError> {
    require_admin(&auth)?;
    match svc.apply_restart(&auth.actor()).await {
        Ok(ApplyOutcome::Restarting { in_secs }) => {
            Ok((StatusCode::ACCEPTED, Json(json!({ "restarting_in_secs": in_secs }))).into_response())
        }
        Ok(ApplyOutcome::NothingToRestart) => {
            Ok((StatusCode::OK, Json(json!({ "restarting_in_secs": null }))).into_response())
        }
        Err(PatchError::Invalid(problems)) => Err(SettingsApiError::ApplyRefused(problems)),
        Err(e) => Err(e.into()),
    }
}

#[derive(Debug, Deserialize)]
struct AuditQuery {
    key: Option<String>,
    limit: Option<i64>,
}

async fn get_audit(
    auth: AdminAuth,
    State(svc): State<Arc<SettingsService>>,
    query: Result<Query<AuditQuery>, QueryRejection>,
) -> Result<Json<Vec<AuditRow>>, SettingsApiError> {
    let Ok(Query(q)) = query else {
        return Err(SettingsApiError::BadRequest("query must be ?key=<setting>&limit=<1-500>".into()));
    };
    let limit = q.limit.unwrap_or(50).clamp(1, 500);
    // `?key=` (empty) means every setting, like leaving it out.
    let key = q.key.as_deref().filter(|k| !k.is_empty());
    let mut rows = svc.audit(key, limit).await.map_err(internal)?;
    if auth.is_demo() {
        for r in &mut rows {
            r.old_value = None;
            r.new_value = None;
            r.actor = "hidden".into();
        }
    }
    Ok(Json(rows))
}

#[derive(Default, Deserialize)]
struct TestBody {
    #[serde(default)]
    values: Map<String, Value>,
}

/// Hand-written: `values` can hold plaintext secret values, which must never reach a
/// `{:?}` log line. Only the key names are printed.
impl std::fmt::Debug for TestBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestBody").field("values", &self.values.keys().collect::<Vec<_>>()).finish()
    }
}

async fn test_connection(
    auth: AdminAuth,
    State(svc): State<Arc<SettingsService>>,
    check: Result<Path<Check>, PathRejection>,
    body: Result<Option<Json<TestBody>>, JsonRejection>,
) -> Result<Json<CheckResult>, SettingsApiError> {
    require_admin(&auth)?;
    let Ok(Path(check)) = check else {
        return Err(SettingsApiError::BadRequest(
            "unknown check; expected one of s3, stripe, lnbits, livekit, homeserver".into(),
        ));
    };
    let Ok(body) = body else {
        return Err(SettingsApiError::BadRequest("the body must be {\"values\": {key: value}}".into()));
    };
    let values = body.map(|Json(b)| b.values).unwrap_or_default();
    let next = svc.next_run().await.map_err(internal)?;
    Ok(Json(settings_checks::run(check, &values, &next.config, &next.unsettled).await))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn core_is_never_blocked() {
        assert!(
            media_path_blockers(MediaPath::Core, FleetMode::Off, false, 0, false, false).is_empty()
        );
    }

    #[test]
    fn every_missing_prerequisite_is_named() {
        assert_eq!(
            media_path_blockers(
                MediaPath::RelayAfterThreshold,
                FleetMode::Frozen,
                false,
                0,
                false,
                false
            ),
            vec![
                "fleet.mode must be on",
                "a switch auth secret must be set (MM_SWITCH_AUTH_SECRET)",
                "fleet.max_relay_nodes must be at least 1",
                "an enabled VPS provider whose relays can serve viewers is required (Hetzner today)",
                "fleet.create_backend_fanout must be api"
            ]
        );
    }

    #[test]
    fn relay_entry_is_refused_in_this_version() {
        assert_eq!(
            media_path_blockers(MediaPath::RelayEntry, FleetMode::On, true, 2, true, true),
            vec!["relay_entry is not available in this version"]
        );
    }

    #[test]
    fn notice_balances_are_positive_whole_amounts() {
        assert!(notify_at_entries_are_whole_amounts(&json!(["500", "2000"])));
        assert!(notify_at_entries_are_whole_amounts(&json!([])));
        for bad in ["5.00", "0", "-500", "x", "500 EUR"] {
            assert!(!notify_at_entries_are_whole_amounts(&json!([bad])), "{bad}");
        }
        assert!(!notify_at_entries_are_whole_amounts(&json!(["500", "5.00"])));
    }
}
