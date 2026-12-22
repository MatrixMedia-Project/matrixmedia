//! Read-only provider checks the runner runs every 5 minutes and on Test connection
//! (spec §6.2). A check never creates anything. What a provider cannot report is `None`,
//! shown as "not available from this provider" — never a made-up value.

use std::collections::BTreeMap;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::provider::ProviderError;
use crate::providers_db::StatusRow;
use crate::scaleway::ScalewayProvider;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Stock {
    Available,
    Scarce,
    Shortage,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckState {
    Ok,
    NeedsYou,
    Unknown,
}

impl CheckState {
    pub fn as_str(self) -> &'static str {
        match self {
            CheckState::Ok => "ok",
            CheckState::NeedsYou => "needs_you",
            CheckState::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ZoneReport {
    pub zone: String,
    pub stock: BTreeMap<String, Stock>,
    pub instances_running: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CheckReport {
    pub state: CheckState,
    pub key_scope: Option<String>,
    pub zones: Vec<ZoneReport>,
    pub prices: BTreeMap<String, f64>,
    pub balance_minor: Option<i64>,
    /// (kind, message). The message is the provider's status line, never a credential.
    pub last_error: Option<(String, String)>,
}

pub fn error_kind(e: &ProviderError) -> &'static str {
    match e {
        // A read that timed out is "provider unreachable — retrying" to the dashboard, the
        // same as any transient failure; only a create tells the two apart.
        ProviderError::Transient(_) | ProviderError::Timeout(_) | ProviderError::Deleting(_) => {
            "transient"
        }
        ProviderError::Permanent(_) => "permanent",
        ProviderError::Capacity(_) => "capacity",
        ProviderError::Quota(_) => "quota",
    }
}

impl CheckReport {
    /// A report that starts green: each failed read escalates it through [`escalate`].
    pub fn new_ok() -> Self {
        CheckReport {
            state: CheckState::Ok,
            key_scope: None,
            zones: Vec::new(),
            prices: BTreeMap::new(),
            balance_minor: None,
            last_error: None,
        }
    }

    pub fn to_status_row(
        &self,
        provider_id: &str,
        max_gpu_nodes: i32,
        now: DateTime<Utc>,
    ) -> StatusRow {
        let mut quota = serde_json::Map::new();
        let mut stock = serde_json::Map::new();
        for z in &self.zones {
            quota.insert(
                z.zone.clone(),
                json!({"used": z.instances_running, "limit": max_gpu_nodes}),
            );
            stock.insert(
                z.zone.clone(),
                serde_json::to_value(&z.stock).unwrap_or(json!({})),
            );
        }
        StatusRow {
            provider_id: provider_id.to_string(),
            checked_at: now,
            state: self.state.as_str().to_string(),
            key_scope: self.key_scope.clone(),
            quota: quota.into(),
            stock: stock.into(),
            prices: serde_json::to_value(&self.prices).unwrap_or(json!({})),
            balance_minor: self.balance_minor,
            last_error: self.last_error.as_ref().map(|(_, m)| m.clone()),
            last_error_kind: self.last_error.as_ref().map(|(k, _)| k.clone()),
            last_error_at: self.last_error.as_ref().map(|_| now),
        }
    }
}

/// The provider's live zone and GPU size ids, as the dashboard's dropdowns offer them.
/// Both lists are sorted and de-duplicated. `zones` is empty for a kind with no zones of
/// its own (Vast.ai is a global marketplace: a zone is an operator label there).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Catalog {
    pub zones: Vec<String>,
    pub sizes: Vec<String>,
}

#[async_trait]
pub trait ProviderChecker: Send + Sync {
    async fn check(&self) -> CheckReport;
    /// The live catalog: every zone and GPU size id the operator may enter. The key is
    /// proved first, so a bad token is an error here and the dropdowns show it. The lists
    /// follow the checks' own spelling rules (lowercase zones; exact size ids).
    async fn catalog(&self) -> Result<Catalog, ProviderError>;
}

pub struct ScalewayChecker {
    pub secret_key: String,
    pub project_id: String,
    pub fleet_tag: String,
    pub base_url: String,
    /// (zone, sizes configured for it) in failover order.
    pub zones: Vec<(String, Vec<String>)>,
}

impl std::fmt::Debug for ScalewayChecker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScalewayChecker")
            .field("project_id", &self.project_id)
            .field("zones", &self.zones.len())
            .finish_non_exhaustive()
    }
}

/// Nothing to check is not "ok": a provider with no zones would otherwise show a green
/// status without a single call having been made. Every checker answers this the same way.
pub fn no_zones_report() -> CheckReport {
    let mut report = CheckReport::new_ok();
    report.state = CheckState::Unknown;
    report.last_error = Some(("config".into(), "no zones configured".into()));
    report
}

/// Every Instance availability zone a catalog read tries, in order. These are Scaleway's
/// published zones; a zone is offered only when it answers the products read.
const CATALOG_ZONES: &[&str] = &[
    "fr-par-1", "fr-par-2", "fr-par-3", "nl-ams-1", "nl-ams-2", "nl-ams-3", "pl-waw-1", "pl-waw-2",
    "pl-waw-3",
];

/// The operator's entry form for one catalog zone: products are read with a throwaway
/// image, which no read below ever boots.
fn catalog_provider(checker: &ScalewayChecker, zone: &str) -> ScalewayProvider {
    ScalewayProvider::new(
        &checker.secret_key,
        &checker.project_id,
        zone,
        "unused",
        &checker.fleet_tag,
    )
    .with_base_url(&checker.base_url)
}

/// How loudly a state should reach the operator: a key a human must fix outranks "could
/// not tell", which outranks "all good".
fn severity(s: CheckState) -> u8 {
    match s {
        CheckState::Ok => 0,
        CheckState::Unknown => 1,
        CheckState::NeedsYou => 2,
    }
}

/// Fold one failed read into the report. The state only ever rises, so the order zones
/// and reads happen to run in cannot hide a worse failure behind a milder one; the error
/// kept is the first one at the highest severity reached.
pub fn escalate(report: &mut CheckReport, e: &ProviderError) {
    let candidate = if e.needs_human() {
        CheckState::NeedsYou
    } else {
        CheckState::Unknown
    };
    if severity(candidate) > severity(report.state) {
        report.state = candidate;
        report.last_error = Some((error_kind(e).into(), e.to_string()));
    }
}

#[async_trait]
impl ProviderChecker for ScalewayChecker {
    async fn check(&self) -> CheckReport {
        if self.zones.is_empty() {
            return no_zones_report();
        }
        let mut report = CheckReport::new_ok();
        for (zone, sizes) in &self.zones {
            // Image "unused": every call below is a read, so nothing here ever creates.
            let p = ScalewayProvider::new(
                &self.secret_key,
                &self.project_id,
                zone,
                "unused",
                &self.fleet_tag,
            )
            .with_base_url(&self.base_url);
            let mut zr = ZoneReport {
                zone: zone.clone(),
                stock: BTreeMap::new(),
                instances_running: None,
            };
            if let Err(e) = p.verify_key().await {
                escalate(&mut report, &e);
                report.zones.push(zr);
                continue;
            }
            let availability = p.availability().await;
            match &availability {
                Ok(all) => {
                    for s in sizes {
                        zr.stock
                            .insert(s.clone(), *all.get(s).unwrap_or(&Stock::Unknown));
                    }
                }
                Err(e) => {
                    // Stock is per configured size, so a failed read says "unknown" for
                    // each one rather than leaving the zone with no sizes at all.
                    for s in sizes {
                        zr.stock.insert(s.clone(), Stock::Unknown);
                    }
                    escalate(&mut report, e);
                }
            }
            let products = p.products().await;
            match &products {
                Ok(all) => {
                    for s in sizes {
                        if let Some(Some(v)) = all.get(s) {
                            report.prices.insert(s.clone(), *v);
                        }
                    }
                }
                Err(e) => escalate(&mut report, e),
            }
            // Scaleway lists only the types a zone has, so a size that no list read in full
            // names is one this zone does not offer: a typo, or a GPU it has none of. That
            // is a configuration error, and its stock stays `unknown`. A list that could
            // not be read says nothing either way.
            if availability.is_ok() || products.is_ok() {
                for s in sizes {
                    let listed = availability.as_ref().is_ok_and(|all| all.contains_key(s))
                        || products.as_ref().is_ok_and(|all| all.contains_key(s));
                    if !listed {
                        // The size is sent to create as typed, so case matters; say so when
                        // that is the only difference.
                        let same_but_case = availability
                            .iter()
                            .flat_map(|all| all.keys())
                            .chain(products.iter().flat_map(|all| all.keys()))
                            .find(|k| k.eq_ignore_ascii_case(s));
                        let msg = match same_but_case {
                            Some(id) => format!(
                                "size {s} is not offered in zone {zone} — Scaleway's id is {id} (case matters)"
                            ),
                            None => format!("size {s} is not offered in zone {zone}"),
                        };
                        escalate(&mut report, &ProviderError::Permanent(msg));
                    }
                }
            }
            match crate::provider::Provider::list(&p).await {
                Ok(handles) => zr.instances_running = Some(handles.len() as u32),
                Err(e) => escalate(&mut report, &e),
            }
            report.zones.push(zr);
        }
        report
    }

    async fn catalog(&self) -> Result<Catalog, ProviderError> {
        // The key first: a bad token is a catalog error, not an empty catalog.
        catalog_provider(self, CATALOG_ZONES[0])
            .verify_key()
            .await?;
        let mut zones = Vec::new();
        let mut sizes = std::collections::BTreeSet::new();
        for zone in CATALOG_ZONES {
            let p = catalog_provider(self, zone);
            // Availability and products each name every commercial type the zone lists;
            // a zone that answers neither is not offered.
            let mut answered = false;
            if let Ok(all) = p.availability().await {
                answered = true;
                sizes.extend(all.keys().cloned());
            }
            if let Ok(all) = p.products().await {
                answered = true;
                sizes.extend(all.keys().cloned());
            }
            if answered {
                zones.push(zone.to_string());
            }
        }
        Ok(Catalog {
            zones,
            sizes: sizes.into_iter().collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The dashboard words `transient` as "provider unreachable — retrying"; a read that
    /// timed out is exactly that, and is not a page.
    #[test]
    fn a_read_that_timed_out_is_a_transient_unknown_not_a_page() {
        let timeout = ProviderError::Timeout("list request failed".into());
        assert_eq!(error_kind(&timeout), "transient");
        let mut report = CheckReport {
            state: CheckState::Ok,
            key_scope: None,
            zones: Vec::new(),
            prices: BTreeMap::new(),
            balance_minor: None,
            last_error: None,
        };
        escalate(&mut report, &timeout);
        assert_eq!(report.state, CheckState::Unknown);
        assert_eq!(
            report.last_error.as_ref().map(|(k, _)| k.as_str()),
            Some("transient")
        );
    }
}
