//! The boundary between "we decided to spend money" and "money is being spent".
//!
//! Everything above this trait is testable without an account, which is the
//! point: the ordering invariants, the sweepers and the reconcile loop are where
//! the cost bugs live, and none of them should have to wait for a provider
//! decision (see dev plan §B.0 — which provider sells hourly instances is still
//! open).
//!
//! What must NOT be inferred from a green test against [`DryRunProvider`]: that
//! a real provider destroys what it is told to. That claim transfers only at a
//! real `impl`, and each one owes its own integration test.

use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use mm_core::fleet::{NodeFlavor, NodeId};

/// The tag on every machine the fleet runner creates through a provider API. Distinct from
/// the Terraform module's tag (`mm-fleet`, terraform/fleet `fleet_tag`), so the runner's
/// orphan sweep never sees a Terraform-made machine: Terraform state is that machine's record.
pub const API_FLEET_TAG: &str = "mm-fleet-api";

/// What a container-only provider (RunPod: no cloud-init) runs instead of boot
/// software: a probe script that reports the GPU and whether NVENC encodes to
/// `report_url`, proving itself with `token` in the `Authorization` header. The
/// token is single-use; only its hash is stored anywhere else.
#[derive(Clone, PartialEq, Eq)]
pub struct BootProbe {
    pub report_url: String,
    pub token: String,
}

impl std::fmt::Debug for BootProbe {
    /// The token only as its length, exactly like `InstanceSpec` treats
    /// `user_data`: a test boot's probe token must never reach a log line, a
    /// panic or a failing assertion. The URL carries no secret (the token
    /// rides in the header, never in the URL), so it prints as is.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BootProbe")
            .field("report_url", &self.report_url)
            .field(
                "token",
                &format_args!("<redacted {} bytes>", self.token.len()),
            )
            .finish()
    }
}

/// What to ask a provider for. Deliberately small: anything the provider does
/// not need in order to create the instance belongs in the desired row, not here.
#[derive(Clone, PartialEq, Eq)]
pub struct InstanceSpec {
    /// Our stable id, which is also the Terraform `for_each` key. Passed to the
    /// provider as a tag/label wherever it supports one, because it is the only
    /// thing that lets the orphan sweeper tell "a machine we forgot" from "a
    /// machine belonging to something else entirely".
    pub mm_node_id: NodeId,
    pub flavor: NodeFlavor,
    pub region: String,
    pub size: String,
    /// Cloud-init / user-data. Carries `MM_SWITCH_NODE_FLAVOR` and the node's
    /// auth secret, without which a fleet node refuses to boot (FR-348).
    pub user_data: String,
    /// A probe for a provider whose machines cannot run cloud-init (RunPod
    /// pods are containers). `None` everywhere else: only the test boot rents
    /// through a probe, and only RunPod reads this field.
    pub probe: Option<BootProbe>,
    /// SSH key installed at create time. `None` everywhere except API-rented
    /// fan-out nodes; only Hetzner reads this field today.
    pub ssh_key: Option<String>,
}

impl std::fmt::Debug for InstanceSpec {
    /// Every field but `user_data`, which is only its length: a test boot's cloud-init holds
    /// its single-use boot token, and a `{:?}`, a panic or a failing `assert_eq!` must not
    /// print it. `probe` redacts the same way through its own `Debug`: the token
    /// travels in the probe command too.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InstanceSpec")
            .field("mm_node_id", &self.mm_node_id)
            .field("flavor", &self.flavor)
            .field("region", &self.region)
            .field("size", &self.size)
            .field(
                "user_data",
                &format_args!("<redacted {} bytes>", self.user_data.len()),
            )
            .field("probe", &self.probe)
            .finish()
    }
}

/// What a provider gives back. `provider_id` is the handle every later call uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceHandle {
    pub provider_id: String,
    pub public_ip: Option<String>,
    /// When the provider created it. The orphan sweeper spares anything younger
    /// than its grace — and anything of unknown age — because a create in flight
    /// has a machine and no node row yet. A provider that never fills this in
    /// therefore never has an orphan reaped: report it.
    pub created_at: Option<DateTime<Utc>>,
}

/// Why a provider call failed, split by what the caller should do about it.
///
/// The split is load-bearing. Retrying a permanent failure forever is how a paid
/// machine outlives its deadline while the sweeper reports itself busy; giving up
/// on a transient one is how it outlives its deadline while the sweeper reports
/// itself finished.
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    /// Rate limit, 5xx, a connection that never opened. Retry with backoff. A call that was
    /// sent and then not answered is [`ProviderError::Timeout`], not this.
    #[error("transient provider failure: {0}")]
    Transient(String),

    /// Bad credentials, unknown region, malformed request. No amount of retrying
    /// fixes it, so it must reach a human.
    #[error("permanent provider failure: {0}")]
    Permanent(String),

    /// This zone cannot supply this size right now (a GPU stock-out). Not this
    /// call's fault and not a human's problem: the caller should try another zone
    /// or provider, or this one again later — but never the same zone in a tight
    /// loop, which is how a stock-out turns into a rate limit.
    #[error("provider has no capacity: {0}")]
    Capacity(String),

    /// The account may not have more of this resource. Raised by a support
    /// ticket, not by retrying — and on day one it is the common case: the
    /// default GPU quota is one (Scaleway) or zero (AWS, GCP, Exoscale).
    #[error("provider quota exhausted: {0}")]
    Quota(String),

    /// The call did not answer in time and may have taken effect. Everywhere but a create
    /// it behaves exactly like [`ProviderError::Transient`]: retry with backoff, and a list
    /// or lookup that timed out is an error, never an empty answer. For a create it means a
    /// machine may exist that nobody holds a handle for, so the caller must look it up
    /// before doing anything else and must not send the create again beside it.
    #[error("provider call timed out: {0}")]
    Timeout(String),

    /// A destroy the provider accepted and has not finished: the machine still exists, so it is
    /// not gone, but nothing went wrong either. The caller asks again later; it must not wait
    /// for it, since other machines bill meanwhile. Only a destroy answers this.
    #[error("the provider is still deleting it: {0}")]
    Deleting(String),
}

impl ProviderError {
    /// Retry the same call, with backoff. A [`ProviderError::Timeout`] counts: for a create
    /// the caller must look the machine up first (see `Timeout`).
    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            ProviderError::Transient(_) | ProviderError::Timeout(_) | ProviderError::Deleting(_)
        )
    }

    /// A destroy was accepted and is not finished.
    pub fn is_deleting(&self) -> bool {
        matches!(self, ProviderError::Deleting(_))
    }

    /// The call may have taken effect although no answer came.
    pub fn is_timeout(&self) -> bool {
        matches!(self, ProviderError::Timeout(_))
    }

    /// Try another zone or provider (or this one later).
    pub fn is_capacity(&self) -> bool {
        matches!(self, ProviderError::Capacity(_))
    }

    pub fn is_quota(&self) -> bool {
        matches!(self, ProviderError::Quota(_))
    }

    /// Page someone: nothing automatic will make this succeed.
    pub fn needs_human(&self) -> bool {
        matches!(self, ProviderError::Permanent(_) | ProviderError::Quota(_))
    }
}

/// A source of rented machines.
#[async_trait]
pub trait Provider: Send + Sync {
    /// Short, stable name used as a metric label and stored on the node row.
    /// Must come from a fixed set — it is a Prometheus label value.
    fn name(&self) -> &'static str;

    async fn create(&self, spec: &InstanceSpec) -> Result<InstanceHandle, ProviderError>;

    /// Destroy an instance.
    ///
    /// **MUST be idempotent**: destroying an instance that is already gone is
    /// `Ok(())`, not an error. The sweeper retries, and a provider that reports
    /// failure for an already-destroyed instance keeps its row alive forever —
    /// so the fleet looks like it is still costing money and the real leak hides
    /// behind the noise.
    async fn destroy(&self, provider_id: &str) -> Result<(), ProviderError>;

    /// Every instance this provider believes it is running for us.
    ///
    /// Where a provider's volumes can outlive their instance (Scaleway SBS is only
    /// detached by `terminate`), this also reports the id of each instance that is
    /// gone but left a billable volume of ours behind. `destroy` of that id deletes
    /// it, so `destroy` must treat "instance gone" as "now remove what it left",
    /// not as "nothing to do". Who calls that `destroy`: the orphan sweeper for an
    /// id with no node row; the deadline sweeper for a known node, which stays in
    /// `destroying` until `destroy` returns Ok. A node marked `gone` is never
    /// retried, which is why `destroy` returns Ok only once every volume is gone.
    ///
    /// Used only by the orphan sweeper, and its failure mode is the reason that
    /// sweeper is careful: an `Err` here must never be treated as an empty list,
    /// because an empty list is indistinguishable from "every instance we know
    /// about is an orphan".
    async fn list(&self) -> Result<Vec<InstanceHandle>, ProviderError>;

    /// The instance a create for `mm_node_id` left behind, if any: the lookup after a create
    /// whose outcome is unknown (a timeout, a lost answer). `Ok(None)` means the provider
    /// says no such machine exists — never "could not tell", which is an `Err`. More than one
    /// match returns the oldest (earliest `created_at`, unknown age last, ties by provider
    /// id): the caller records that handle, so the orphan sweep, which reaps every handle it
    /// has no record of, removes the rest once past its grace.
    async fn find(&self, mm_node_id: &NodeId) -> Result<Option<InstanceHandle>, ProviderError> {
        Err(ProviderError::Permanent(format!(
            "{} cannot look up {mm_node_id} by node id",
            self.name()
        )))
    }
}

/// What a [`DryRunProvider`] was asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Intent {
    Create(NodeId),
    Destroy(String),
    List,
    Find(NodeId),
}

/// Records intents instead of performing them.
///
/// This exists so the ordering invariants and both sweepers can be tested
/// exhaustively before anyone has a provider account — and so the tests that
/// matter most (the ones about not spending money) never depend on a network.
#[derive(Default)]
pub struct DryRunProvider {
    state: Mutex<DryRunState>,
}

#[derive(Default)]
struct DryRunState {
    intents: Vec<Intent>,
    live: Vec<InstanceHandle>,
    /// When set, the next call of the matching kind fails with this error.
    fail_create: Option<ProviderError>,
    fail_destroy: Option<ProviderError>,
    fail_list: Option<ProviderError>,
    fail_find: Option<ProviderError>,
    /// The next create makes the machine, then fails with this error.
    make_then_fail: Option<ProviderError>,
}

impl DryRunProvider {
    pub fn new() -> Self {
        Self::default()
    }

    /// Every call made, in order. The order is the assertion in the teardown
    /// tests — a test that only checks the end state passes for both orderings
    /// and is therefore worthless for an invariant about sequence.
    pub fn intents(&self) -> Vec<Intent> {
        self.state.lock().expect("dry-run lock").intents.clone()
    }

    /// Instances the dry run currently believes exist.
    pub fn live(&self) -> Vec<InstanceHandle> {
        self.state.lock().expect("dry-run lock").live.clone()
    }

    /// Pre-seed instances so `list` has something to report — used by the orphan
    /// sweeper's tests, where the interesting input is a machine we never created.
    pub fn seed(&self, provider_ids: &[&str]) {
        let mut st = self.state.lock().expect("dry-run lock");
        for id in provider_ids {
            st.live.push(InstanceHandle {
                provider_id: (*id).to_string(),
                public_ip: None,
                // Long dead: a seeded instance stands for "a machine we never
                // created", and the orphan grace must not be what a test measures
                // unless it asks to (`seed_created_at`).
                created_at: Some(DateTime::<Utc>::UNIX_EPOCH),
            });
        }
    }

    /// Pre-seed one instance with an explicit creation time (`None` = unknown).
    pub fn seed_created_at(&self, provider_id: &str, created_at: Option<DateTime<Utc>>) {
        self.state.lock().expect("dry-run lock").live.push(InstanceHandle {
            provider_id: provider_id.to_string(),
            public_ip: None,
            created_at,
        });
    }

    pub fn fail_next_create(&self, err: ProviderError) {
        self.state.lock().expect("dry-run lock").fail_create = Some(err);
    }

    pub fn fail_next_destroy(&self, err: ProviderError) {
        self.state.lock().expect("dry-run lock").fail_destroy = Some(err);
    }

    pub fn fail_next_list(&self, err: ProviderError) {
        self.state.lock().expect("dry-run lock").fail_list = Some(err);
    }

    pub fn fail_next_find(&self, err: ProviderError) {
        self.state.lock().expect("dry-run lock").fail_find = Some(err);
    }

    /// The next create makes the machine and then fails: a half-made machine, as a create
    /// that dies between "server exists" and "server answered" leaves.
    pub fn fail_next_create_after_making(&self, err: ProviderError) {
        self.state.lock().expect("dry-run lock").make_then_fail = Some(err);
    }
}

#[async_trait]
impl Provider for DryRunProvider {
    fn name(&self) -> &'static str {
        "dry-run"
    }

    async fn create(&self, spec: &InstanceSpec) -> Result<InstanceHandle, ProviderError> {
        let mut st = self.state.lock().expect("dry-run lock");
        st.intents.push(Intent::Create(spec.mm_node_id.clone()));
        if let Some(err) = st.make_then_fail.take() {
            st.live.push(InstanceHandle {
                provider_id: format!("dry-run-{}", spec.mm_node_id),
                public_ip: None,
                created_at: Some(Utc::now()),
            });
            return Err(err);
        }
        if let Some(err) = st.fail_create.take() {
            return Err(err);
        }
        let handle = InstanceHandle {
            provider_id: format!("dry-run-{}", spec.mm_node_id),
            public_ip: Some("203.0.113.1".to_string()),
            created_at: Some(Utc::now()),
        };
        st.live.push(handle.clone());
        Ok(handle)
    }

    async fn destroy(&self, provider_id: &str) -> Result<(), ProviderError> {
        let mut st = self.state.lock().expect("dry-run lock");
        st.intents.push(Intent::Destroy(provider_id.to_string()));
        if let Some(err) = st.fail_destroy.take() {
            return Err(err);
        }
        // Idempotent by construction: retaining everything that is not this id
        // succeeds whether or not the id was ever present.
        st.live.retain(|h| h.provider_id != provider_id);
        Ok(())
    }

    async fn list(&self) -> Result<Vec<InstanceHandle>, ProviderError> {
        let mut st = self.state.lock().expect("dry-run lock");
        st.intents.push(Intent::List);
        if let Some(err) = st.fail_list.take() {
            return Err(err);
        }
        Ok(st.live.clone())
    }

    async fn find(&self, mm_node_id: &NodeId) -> Result<Option<InstanceHandle>, ProviderError> {
        let mut st = self.state.lock().expect("dry-run lock");
        st.intents.push(Intent::Find(mm_node_id.clone()));
        if let Some(err) = st.fail_find.take() {
            return Err(err);
        }
        let id = format!("dry-run-{mm_node_id}");
        Ok(st.live.iter().find(|h| h.provider_id == id).cloned())
    }
}

/// A provider for a process that must never call one (mm-core): every call fails, loudly.
/// Paired with `FleetRunner::with_deferred_destroy`, which never calls it.
pub struct NoProvider;

#[async_trait]
impl Provider for NoProvider {
    fn name(&self) -> &'static str {
        "none"
    }

    async fn create(&self, spec: &InstanceSpec) -> Result<InstanceHandle, ProviderError> {
        Err(ProviderError::Permanent(format!(
            "this process holds no provider credentials; not creating {}",
            spec.mm_node_id
        )))
    }

    async fn destroy(&self, provider_id: &str) -> Result<(), ProviderError> {
        Err(ProviderError::Permanent(format!(
            "this process holds no provider credentials; not destroying {provider_id}"
        )))
    }

    async fn list(&self) -> Result<Vec<InstanceHandle>, ProviderError> {
        Err(ProviderError::Permanent(
            "this process holds no provider credentials".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(id: &str) -> InstanceSpec {
        InstanceSpec {
            mm_node_id: NodeId::new(id),
            flavor: NodeFlavor::Fanout,
            region: "eu-ams".into(),
            size: "small".into(),
            user_data: "#cloud-config\n".into(),
            probe: None,
            ssh_key: None,
        }
    }

    #[tokio::test]
    async fn dry_run_records_intents_without_performing_them() {
        let p = DryRunProvider::default();

        let h = p.create(&spec("n1")).await.expect("create");
        assert_eq!(h.provider_id, "dry-run-n1");

        p.destroy("dry-run-n1").await.expect("destroy");

        assert_eq!(
            p.intents(),
            vec![
                Intent::Create(NodeId::new("n1")),
                Intent::Destroy("dry-run-n1".into()),
            ]
        );
        assert!(p.live().is_empty(), "the destroyed instance must be gone");
    }

    /// Idempotence is load-bearing, not politeness. The sweeper retries; a
    /// provider that errors on an already-destroyed instance keeps its row alive
    /// forever, so the fleet looks like it is still costing money and the real
    /// leak hides behind the noise.
    #[tokio::test]
    async fn destroying_an_unknown_instance_is_success_not_failure() {
        let p = DryRunProvider::default();
        p.destroy("never-existed")
            .await
            .expect("destroy must be idempotent");
    }

    #[tokio::test]
    async fn destroying_twice_is_success_both_times() {
        let p = DryRunProvider::default();
        p.create(&spec("n1")).await.expect("create");
        p.destroy("dry-run-n1").await.expect("first destroy");
        p.destroy("dry-run-n1").await.expect("second destroy");
        assert!(p.live().is_empty());
    }

    /// A create that fails must still be recorded as attempted. The provider may
    /// have created the instance and failed to tell us, which is exactly why
    /// destroy_deadline is written before this call and why the orphan sweeper
    /// exists.
    /// A test boot's cloud-init holds its single-use boot token. A spec in a `{:?}`, a panic
    /// message or a failed `assert_eq!` must not print it. The probe command holds the
    /// same token, so the probe redacts the same way.
    #[test]
    fn a_spec_never_prints_its_user_data() {
        let mut s = spec("n1");
        s.user_data = "#cloud-config\nMM_REPORT_TOKEN=SECRET-TOKEN\n".into();
        s.probe = Some(BootProbe {
            report_url: "https://matrix.example.org/_mm/webhooks/fleet/boot-report".into(),
            token: "SECRET-TOKEN".into(),
        });
        let shown = format!("{s:?}");
        assert!(!shown.contains("SECRET-TOKEN"), "{shown}");
        assert!(!shown.contains("cloud-config"), "{shown}");
        let redacted = format!("<redacted {} bytes>", s.user_data.len());
        assert!(shown.contains(&redacted), "{shown}");
        // The probe's token redacts to its length too; the URL is no secret.
        assert!(shown.contains("<redacted 12 bytes>"), "{shown}");
        assert!(
            shown.contains("https://matrix.example.org/_mm/webhooks/fleet/boot-report"),
            "{shown}"
        );
        // Everything else a failing assertion needs is still there.
        assert!(
            shown.contains("n1") && shown.contains("eu-ams") && shown.contains("small"),
            "{shown}"
        );
        let pretty = format!("{s:#?}");
        assert!(!pretty.contains("SECRET-TOKEN"), "{pretty}");
    }

    #[tokio::test]
    async fn a_failed_create_is_still_recorded_as_an_attempt() {
        let p = DryRunProvider::default();
        p.fail_next_create(ProviderError::Transient("timeout".into()));

        let err = p.create(&spec("n1")).await.expect_err("must fail");
        assert!(err.is_transient());
        assert_eq!(
            p.intents(),
            vec![Intent::Create(NodeId::new("n1"))],
            "a create we cannot confirm is the one case where a machine may exist \
             that we have no handle for"
        );
    }

    /// A timeout is retryable like a transient and never a page, but it is the only failure
    /// that says "the call may have taken effect": a create that timed out may have made a
    /// machine.
    #[test]
    fn a_timeout_retries_like_a_transient_but_says_the_call_may_have_landed() {
        let timeout = ProviderError::Timeout("60s".into());
        assert!(timeout.is_transient() && timeout.is_timeout());
        assert!(!timeout.needs_human() && !timeout.is_capacity() && !timeout.is_quota());
        assert!(!ProviderError::Transient("503".into()).is_timeout());
        assert!(timeout.to_string().contains("timed out"), "{timeout}");
    }

    #[test]
    fn transient_and_permanent_are_distinguishable() {
        assert!(ProviderError::Transient("429".into()).is_transient());
        assert!(!ProviderError::Permanent("bad credentials".into()).is_transient());
    }

    /// Three questions a caller asks of a failure, and each variant answers them
    /// differently: retry the same call? try somewhere else? page a human?
    #[test]
    fn capacity_and_quota_answer_the_three_questions_differently() {
        let transient = ProviderError::Transient("503".into());
        let capacity = ProviderError::Capacity("out_of_stock L4-1-24G".into());
        let quota = ProviderError::Quota("quotas_exceeded L4-1-24G 1/1".into());
        let permanent = ProviderError::Permanent("401".into());

        // Retry the same call?
        assert!(transient.is_transient());
        assert!(!capacity.is_transient(), "retrying the same zone blindly is the trap");
        assert!(!quota.is_transient());
        assert!(!permanent.is_transient());

        // Try another zone or provider?
        assert!(capacity.is_capacity());
        assert!(!quota.is_capacity() && !transient.is_capacity() && !permanent.is_capacity());

        // Page a human?
        assert!(quota.needs_human(), "a quota is raised by a support ticket");
        assert!(permanent.needs_human());
        assert!(!capacity.needs_human(), "a stock-out is weather, not an incident");
        assert!(!transient.needs_human());

        assert!(quota.is_quota() && !capacity.is_quota());
    }

    #[tokio::test]
    async fn list_reports_seeded_instances_so_orphans_can_be_simulated() {
        let p = DryRunProvider::default();
        p.seed(&["someone-elses-vm", "dry-run-n9"]);

        let listed = p.list().await.expect("list");
        let ids: Vec<&str> = listed.iter().map(|h| h.provider_id.as_str()).collect();
        assert_eq!(ids, vec!["someone-elses-vm", "dry-run-n9"]);
    }

    #[tokio::test]
    async fn a_list_failure_is_an_error_and_not_an_empty_list() {
        // The single most dangerous confusion in this crate: an empty list is
        // indistinguishable from "every instance we know about is an orphan", so
        // the orphan sweeper must see Err and stop, not Ok(vec![]).
        let p = DryRunProvider::default();
        p.seed(&["vm-1"]);
        p.fail_next_list(ProviderError::Transient("503".into()));

        let err = p.list().await.expect_err("must surface the failure");
        assert!(err.is_transient());

        // And it recovers, so a retry sees the truth rather than a cached lie.
        assert_eq!(p.list().await.expect("retry").len(), 1);
    }

    #[test]
    fn the_provider_name_is_a_bounded_metric_label() {
        // `provider` is a Prometheus label on mm_fleet_orphans_destroyed_total.
        // A &'static str from a fixed set is what keeps that bounded.
        let p = DryRunProvider::default();
        assert_eq!(p.name(), "dry-run");
    }

    #[tokio::test]
    async fn no_provider_fails_every_call_permanently() {
        let p = NoProvider;
        assert_eq!(p.name(), "none");
        assert!(matches!(
            p.create(&spec("n1")).await,
            Err(ProviderError::Permanent(_))
        ));
        assert!(matches!(
            p.destroy("x").await,
            Err(ProviderError::Permanent(_))
        ));
        assert!(matches!(p.list().await, Err(ProviderError::Permanent(_))));
        assert!(matches!(
            p.find(&NodeId::new("n1")).await,
            Err(ProviderError::Permanent(_))
        ));
    }

    #[tokio::test]
    async fn find_reports_the_machine_a_create_made_and_none_otherwise() {
        let p = DryRunProvider::default();
        assert_eq!(p.find(&NodeId::new("n1")).await.unwrap(), None);
        p.create(&spec("n1")).await.unwrap();
        let h = p.find(&NodeId::new("n1")).await.unwrap().expect("found");
        assert_eq!(h.provider_id, "dry-run-n1");
        assert_eq!(p.intents().last(), Some(&Intent::Find(NodeId::new("n1"))));
    }

    #[tokio::test]
    async fn a_failed_find_is_an_error_not_none() {
        let p = DryRunProvider::default();
        p.fail_next_find(ProviderError::Transient("503".into()));
        assert!(p.find(&NodeId::new("n1")).await.is_err());
        // Exactly one call fails; the retry sees the truth.
        assert_eq!(p.find(&NodeId::new("n1")).await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_create_can_fail_after_making_the_machine() {
        let p = DryRunProvider::default();
        p.fail_next_create_after_making(ProviderError::Transient("timeout".into()));
        assert!(p.create(&spec("n1")).await.is_err());
        assert_eq!(p.live().len(), 1, "the half-made machine exists");
        assert!(
            p.find(&NodeId::new("n1")).await.unwrap().is_some(),
            "and find reports it"
        );
    }

    #[tokio::test]
    async fn a_provider_without_a_lookup_says_so() {
        struct Bare;
        #[async_trait]
        impl Provider for Bare {
            fn name(&self) -> &'static str {
                "bare"
            }
            async fn create(&self, _s: &InstanceSpec) -> Result<InstanceHandle, ProviderError> {
                unreachable!()
            }
            async fn destroy(&self, _id: &str) -> Result<(), ProviderError> {
                unreachable!()
            }
            async fn list(&self) -> Result<Vec<InstanceHandle>, ProviderError> {
                unreachable!()
            }
        }
        let err = Bare.find(&NodeId::new("n1")).await.unwrap_err();
        assert!(err.needs_human(), "never read as 'not there'");
    }

    /// The runner's orphan sweep lists by this tag. If it ever equalled the Terraform
    /// module's tag, the sweep would see Terraform-made machines and destroy them.
    #[test]
    fn the_api_tag_is_not_the_terraform_tag() {
        assert_ne!(API_FLEET_TAG, "mm-fleet");
    }
}
