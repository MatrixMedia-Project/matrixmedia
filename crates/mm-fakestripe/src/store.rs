//! In-memory subscription store with atomic file persistence.
//!
//! Every mutation is applied to a cloned map, written to `<path>.tmp`,
//! fsynced and renamed over `<path>`; only then is the clone swapped in, so
//! a failed write leaves memory (and the file) unchanged.

use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fmt,
    fs::File,
    io::Write,
    path::{Path, PathBuf},
};

/// Length of one billing period (30 days).
pub const PERIOD_SECS: i64 = 2_592_000;

const FORMAT_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FakeStatus {
    Active,
    PastDue,
    Incomplete,
    Canceled,
}

fn default_true() -> bool {
    true
}

/// Where a subscription's undelivered renewal webhooks stand: when the first
/// send failed, how many sends failed, and the earliest next try.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RedeliveryState {
    #[serde(default)]
    pub first_failed_at: Option<i64>,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default)]
    pub next_try_at: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FakeSubscription {
    pub id: String,
    pub customer: String,
    pub status: FakeStatus,
    pub price_id: String,
    pub item_id: String,
    pub created: i64,
    pub current_period_start: i64,
    pub current_period_end: i64,
    pub cancel_at_period_end: bool,
    pub canceled_at: Option<i64>,
    pub ended_at: Option<i64>,
    pub metadata: BTreeMap<String, String>,
    /// Whether the renewal sweeper may touch this subscription. Fake-internal;
    /// never part of Stripe JSON. Absent in older state files means `true`.
    #[serde(default = "default_true")]
    pub renew: bool,
    /// A renewal was saved but its `customer.subscription.updated` and
    /// `invoice.paid` webhooks are not both delivered yet; the sweeper re-sends
    /// them from the current row. Fake-internal; never part of Stripe JSON.
    /// Absent in older state files means `false`.
    #[serde(default)]
    pub pending_renewal_events: bool,
    /// Redelivery backoff for the pending renewal webhooks. Fake-internal.
    /// Absent in older state files means no failed send yet.
    #[serde(default)]
    pub redelivery: RedeliveryState,
    /// The connected account the subscription lives on; `None` is the
    /// platform account. Absent in older state files means `None`.
    #[serde(default)]
    pub account: Option<String>,
}

/// A Price created through `POST /v1/prices`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FakePrice {
    pub id: String,
    /// `None` is the platform account.
    #[serde(default)]
    pub account: Option<String>,
    pub product: String,
    pub unit_amount: i64,
    pub currency: String,
    pub interval: String,
    pub created: i64,
    /// The `Idempotency-Key` the price was created with, if any.
    #[serde(default)]
    pub idempotency_key: Option<String>,
}

/// An account made through `POST /v1/accounts`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FakeAccount {
    pub id: String,
    pub account_type: String,
    pub controller: Option<serde_json::Value>,
    pub created: i64,
}

/// Tax settings of one namespace.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FakeTaxSettings {
    pub status: String,
    pub tax_behavior: Option<String>,
}

/// Everything the store keeps and persists.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Data {
    #[serde(default)]
    subscriptions: BTreeMap<String, FakeSubscription>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    prices: BTreeMap<String, FakePrice>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    accounts: BTreeMap<String, FakeAccount>,
    /// Keyed by account id; the platform namespace is the empty string.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    tax_settings: BTreeMap<String, FakeTaxSettings>,
}

#[derive(Debug)]
pub enum StoreError {
    Io(std::io::Error),
    Corrupt(serde_json::Error),
    AlreadyExists(String),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Io(e) => write!(f, "state file I/O error: {e}"),
            StoreError::Corrupt(e) => write!(f, "state file is corrupt: {e}"),
            StoreError::AlreadyExists(id) => write!(f, "subscription {id} already exists"),
        }
    }
}

impl std::error::Error for StoreError {}

#[derive(Serialize, Deserialize)]
struct StateFile {
    version: u32,
    #[serde(flatten)]
    data: Data,
}

pub struct Store {
    path: Option<PathBuf>,
    data: Data,
}

fn write_atomic(path: &Path, data: &Data) -> Result<(), StoreError> {
    let body = serde_json::to_vec(&StateFile {
        version: FORMAT_VERSION,
        data: data.clone(),
    })
    .map_err(StoreError::Corrupt)?;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let res = (|| {
        let mut f = File::create(&tmp)?;
        f.write_all(&body)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res.map_err(StoreError::Io)
}

impl Store {
    /// With no path the store is memory-only. With a path, an existing file is
    /// loaded (a corrupt one is an error and is left untouched) and the file is
    /// written once before returning, proving the location is writable.
    pub fn open(path: Option<PathBuf>) -> Result<Store, StoreError> {
        let mut data = Data::default();
        if let Some(p) = &path {
            match std::fs::read(p) {
                Ok(bytes) => {
                    let st: StateFile =
                        serde_json::from_slice(&bytes).map_err(StoreError::Corrupt)?;
                    data = st.data;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(StoreError::Io(e)),
            }
            write_atomic(p, &data)?;
        }
        Ok(Store { path, data })
    }

    pub fn get(&self, id: &str) -> Option<&FakeSubscription> {
        self.data.subscriptions.get(id)
    }

    /// The subscription, only if it lives in namespace `account` (`None` is
    /// the platform account).
    pub fn get_in(&self, id: &str, account: Option<&str>) -> Option<&FakeSubscription> {
        self.get(id).filter(|s| s.account.as_deref() == account)
    }

    pub fn all(&self) -> impl Iterator<Item = &FakeSubscription> {
        self.data.subscriptions.values()
    }

    fn commit(&mut self, next: Data) -> Result<(), StoreError> {
        if let Some(p) = &self.path {
            write_atomic(p, &next)?;
        }
        self.data = next;
        Ok(())
    }

    pub fn insert_new(&mut self, sub: FakeSubscription) -> Result<(), StoreError> {
        if self.data.subscriptions.contains_key(&sub.id) {
            return Err(StoreError::AlreadyExists(sub.id));
        }
        let mut next = self.data.clone();
        next.subscriptions.insert(sub.id.clone(), sub);
        self.commit(next)
    }

    /// Apply `f` to the subscription and persist. Returns `Ok(None)` for an
    /// unknown id, otherwise the closure's value. On a failed write nothing
    /// changes in memory.
    pub fn update<R>(
        &mut self,
        id: &str,
        f: impl FnOnce(&mut FakeSubscription) -> R,
    ) -> Result<Option<R>, StoreError> {
        let mut next = self.data.clone();
        let Some(sub) = next.subscriptions.get_mut(id) else {
            return Ok(None);
        };
        let r = f(sub);
        self.commit(next)?;
        Ok(Some(r))
    }

    /// Like `update`, but an id that lives in another namespace is unknown.
    pub fn update_in<R>(
        &mut self,
        id: &str,
        account: Option<&str>,
        f: impl FnOnce(&mut FakeSubscription) -> R,
    ) -> Result<Option<R>, StoreError> {
        if self.get_in(id, account).is_none() {
            return Ok(None);
        }
        self.update(id, f)
    }

    pub fn price_in(&self, id: &str, account: Option<&str>) -> Option<&FakePrice> {
        self.data
            .prices
            .get(id)
            .filter(|p| p.account.as_deref() == account)
    }

    /// Store `price`, unless its namespace already holds a price made with the
    /// same idempotency key: then that price is returned and nothing is
    /// stored. Returns the price now on record.
    pub fn insert_price(&mut self, price: FakePrice) -> Result<FakePrice, StoreError> {
        if let Some(key) = &price.idempotency_key
            && let Some(existing) = self
                .data
                .prices
                .values()
                .find(|p| p.account == price.account && p.idempotency_key.as_ref() == Some(key))
        {
            return Ok(existing.clone());
        }
        let mut next = self.data.clone();
        next.prices.insert(price.id.clone(), price.clone());
        self.commit(next)?;
        Ok(price)
    }

    pub fn account(&self, id: &str) -> Option<&FakeAccount> {
        self.data.accounts.get(id)
    }

    pub fn insert_account(&mut self, account: FakeAccount) -> Result<(), StoreError> {
        let mut next = self.data.clone();
        next.accounts.insert(account.id.clone(), account);
        self.commit(next)
    }

    /// Tax settings of a namespace; the default is `pending` with no
    /// `tax_behavior`.
    pub fn tax_settings(&self, account: Option<&str>) -> FakeTaxSettings {
        self.data
            .tax_settings
            .get(account.unwrap_or(""))
            .cloned()
            .unwrap_or(FakeTaxSettings {
                status: "pending".into(),
                tax_behavior: None,
            })
    }

    pub fn set_tax_settings(
        &mut self,
        account: Option<&str>,
        settings: FakeTaxSettings,
    ) -> Result<(), StoreError> {
        let mut next = self.data.clone();
        next.tax_settings
            .insert(account.unwrap_or("").to_string(), settings);
        self.commit(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sub(id: &str) -> FakeSubscription {
        FakeSubscription {
            id: id.into(),
            customer: "cus_x".into(),
            status: FakeStatus::Active,
            price_id: "price_x".into(),
            item_id: "si_x".into(),
            created: 1_000_000,
            current_period_start: 1_000_000,
            current_period_end: 3_592_000,
            cancel_at_period_end: false,
            canceled_at: None,
            ended_at: None,
            metadata: Default::default(),
            renew: true,
            pending_renewal_events: false,
            redelivery: Default::default(),
            account: None,
        }
    }

    #[test]
    fn open_without_file_starts_empty_and_creates_it() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("state.json");
        let s = Store::open(Some(p.clone())).unwrap();
        assert_eq!(s.all().count(), 0);
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
        assert_eq!(v, serde_json::json!({"version":1,"subscriptions":{}}));
    }

    #[test]
    fn insert_persists_and_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("state.json");
        let mut s = Store::open(Some(p.clone())).unwrap();
        s.insert_new(sub("sub_a")).unwrap();
        let s2 = Store::open(Some(p)).unwrap();
        assert_eq!(s2.get("sub_a"), Some(&sub("sub_a")));
    }

    #[test]
    fn insert_duplicate_is_already_exists() {
        let mut s = Store::open(None).unwrap();
        s.insert_new(sub("sub_a")).unwrap();
        assert!(
            matches!(s.insert_new(sub("sub_a")), Err(StoreError::AlreadyExists(id)) if id == "sub_a")
        );
    }

    #[test]
    fn corrupt_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("state.json");
        std::fs::write(&p, "{not json").unwrap();
        assert!(matches!(
            Store::open(Some(p.clone())),
            Err(StoreError::Corrupt(_))
        ));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "{not json");
    }

    #[test]
    fn failed_write_leaves_memory_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().join("sub");
        std::fs::create_dir(&d).unwrap();
        let mut s = Store::open(Some(d.join("state.json"))).unwrap();
        s.insert_new(sub("sub_a")).unwrap();
        std::fs::remove_dir_all(&d).unwrap();
        let r = s.update("sub_a", |s| s.cancel_at_period_end = true);
        assert!(matches!(r, Err(StoreError::Io(_))));
        assert!(!s.get("sub_a").unwrap().cancel_at_period_end);
    }

    #[test]
    fn no_temp_file_left_after_persist() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Store::open(Some(dir.path().join("state.json"))).unwrap();
        s.insert_new(sub("sub_a")).unwrap();
        assert!(!dir.path().join("state.json.tmp").exists());
    }

    #[test]
    fn update_returns_closure_value_and_none_for_unknown() {
        let mut s = Store::open(None).unwrap();
        s.insert_new(sub("sub_a")).unwrap();
        let r = s
            .update("sub_a", |s| {
                s.renew = false;
                7
            })
            .unwrap();
        assert_eq!(r, Some(7));
        assert!(!s.get("sub_a").unwrap().renew);
        assert_eq!(s.update("nope", |_| 1).unwrap(), None);
    }

    #[test]
    fn renew_defaults_true_when_absent_in_old_state() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("state.json");
        let mut v = serde_json::to_value(sub("sub_a")).unwrap();
        v.as_object_mut().unwrap().remove("renew");
        std::fs::write(
            &p,
            serde_json::json!({"version":1,"subscriptions":{"sub_a":v}}).to_string(),
        )
        .unwrap();
        assert!(Store::open(Some(p)).unwrap().get("sub_a").unwrap().renew);
    }

    #[test]
    fn an_old_state_file_loads() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("state.json");
        let mut v = serde_json::to_value(sub("sub_a")).unwrap();
        v.as_object_mut().unwrap().remove("redelivery");
        std::fs::write(
            &p,
            serde_json::json!({"version":1,"subscriptions":{"sub_a":v}}).to_string(),
        )
        .unwrap();
        let s = Store::open(Some(p)).unwrap();
        assert_eq!(
            s.get("sub_a").unwrap().redelivery,
            RedeliveryState::default()
        );
    }

    #[test]
    fn pending_renewal_events_defaults_false_when_absent_in_old_state() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("state.json");
        let mut v = serde_json::to_value(sub("sub_a")).unwrap();
        v.as_object_mut().unwrap().remove("pending_renewal_events");
        std::fs::write(
            &p,
            serde_json::json!({"version":1,"subscriptions":{"sub_a":v}}).to_string(),
        )
        .unwrap();
        let s = Store::open(Some(p)).unwrap();
        assert!(!s.get("sub_a").unwrap().pending_renewal_events);
    }
}
