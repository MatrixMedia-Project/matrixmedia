//! Links to recording files: signed for one file name, and good for 12 to 13 hours.
//!
//! The files under `/_mm/recordings/` are sent by the reverse proxy, which knows nothing about
//! viewers. mm-core checks the viewer first and then hands out a link that carries `exp` (when
//! it ends) and `sig` (an HMAC over file name and end). Before the proxy sends the file it asks
//! `GET /_mm/internal/v1/recordings/authorize` (`crate::internal`) whether they match.
//!
//! Preview pictures (`.jpg`) keep a plain link: room events refer to them for good.

use hmac::{Hmac, Mac};
use mm_core::config::Config;
use sha2::Sha256;

/// What the signing key is derived for. Changing it ends every link at once.
const KEY_LABEL: &str = "mm/v1/recording-link";
const HOUR_SECS: u64 = 3600;
/// The shortest time a new link works. Long enough to watch a long recording to its end.
const TTL_SECS: u64 = 12 * HOUR_SECS;

type LinkKey = [u8; 32];

fn mac(file: &str, exp: u64, key: &LinkKey) -> Hmac<Sha256> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(file.as_bytes());
    mac.update(b"\n");
    mac.update(exp.to_string().as_bytes());
    mac
}

/// The query part for `file` (a bare name such as `abc_rec1.mp4`). The end is rounded up to a
/// full hour, so links made within the same hour are equal and a browser can reuse its copy.
fn sign(file: &str, key: &LinkKey, now: u64) -> String {
    let exp = now.div_ceil(HOUR_SECS) * HOUR_SECS + TTL_SECS;
    format!("exp={exp}&sig={}", hex::encode(mac(file, exp, key).finalize().into_bytes()))
}

fn verify(file: &str, exp: u64, sig: &str, key: &LinkKey, now: u64) -> bool {
    // An end later than any link made now could have is refused even with a correct signature.
    if now > exp || exp > now.saturating_add(TTL_SECS + HOUR_SECS) {
        return false;
    }
    let Ok(sig) = hex::decode(sig) else {
        return false;
    };
    // Compares in constant time.
    mac(file, exp, key).verify_slice(&sig).is_ok()
}

fn link_key(config: &Config) -> Option<LinkKey> {
    mm_core::auth::derive_key(&config.jwt_signing_key, KEY_LABEL).ok()
}

fn now_secs() -> u64 {
    chrono::Utc::now().timestamp().max(0).unsigned_abs()
}

/// Whether the reverse proxy may send `file` to whoever presented `exp` and `sig`.
pub fn is_authorized(config: &Config, file: &str, exp: &str, sig: &str) -> bool {
    match (link_key(config), exp.parse()) {
        (Some(key), Ok(exp)) => verify(file, exp, sig, &key, now_secs()),
        _ => false,
    }
}

/// Builds the links of one answer. Call [`Self::signed`] only for a viewer who passed the
/// access check.
pub struct RecordingLinks {
    base: String,
    key: Option<LinkKey>,
    now: u64,
}

impl RecordingLinks {
    /// Without a usable signing key there are no signed links at all, never unsigned ones.
    pub fn from_config(config: &Config) -> Self {
        let key = link_key(config);
        if key.is_none() {
            tracing::error!(
                "recording links are left out: MM_JWT_SIGNING_KEY is missing or shorter than 32 bytes"
            );
        }
        let public_url = config.server.public_url.as_deref().unwrap_or("");
        Self { base: public_url.trim_end_matches('/').to_owned(), key, now: now_secs() }
    }

    /// The link to a video or caption file, by its storage key. `None` when the storage key
    /// names no file or nothing can be signed.
    pub fn signed(&self, storage_key: &str) -> Option<String> {
        let file = file_name(storage_key)?;
        let query = sign(file, self.key.as_ref()?, self.now);
        Some(format!("{}?{query}", self.url(file)))
    }

    /// The lasting link to a preview picture, by its storage key.
    pub fn picture(&self, storage_key: &str) -> Option<String> {
        file_name(storage_key).map(|file| self.url(file))
    }

    fn url(&self, file: &str) -> String {
        format!("{}/_mm/recordings/{file}", self.base)
    }
}

/// The part of a storage key the proxy serves the file under; never the path on disk.
fn file_name(storage_key: &str) -> Option<&str> {
    storage_key.rsplit('/').next().filter(|name| !name.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "abc_rec1.mp4";
    const KEY: LinkKey = [7; 32];
    /// Ten minutes past a full hour.
    const NOW: u64 = 500_000 * HOUR_SECS + 600;

    fn signed(now: u64) -> (u64, String) {
        let query = sign(FILE, &KEY, now);
        let (exp, sig) = query.strip_prefix("exp=").unwrap().split_once("&sig=").unwrap();
        (exp.parse().unwrap(), sig.to_owned())
    }

    #[test]
    fn a_link_opens_its_own_file_until_it_ends() {
        let (exp, sig) = signed(NOW);
        assert!(verify(FILE, exp, &sig, &KEY, NOW));
        assert!(verify(FILE, exp, &sig, &KEY, exp));
        assert!(!verify(FILE, exp, &sig, &KEY, exp + 1));
    }

    #[test]
    fn a_link_works_for_12_to_13_hours() {
        for now in [NOW, NOW - 600, NOW - 599, NOW + 2999] {
            let (exp, sig) = signed(now);
            let lasts = exp - now;
            assert!((TTL_SECS..=TTL_SECS + HOUR_SECS).contains(&lasts), "{now}: {lasts}");
            assert!(verify(FILE, exp, &sig, &KEY, now), "{now}");
        }
    }

    #[test]
    fn anything_changed_is_refused() {
        let (exp, sig) = signed(NOW);
        assert!(!verify("other_rec1.mp4", exp, &sig, &KEY, NOW));
        assert!(!verify("abc_rec1.webm", exp, &sig, &KEY, NOW));
        assert!(!verify(FILE, exp - HOUR_SECS, &sig, &KEY, NOW));
        assert!(!verify(FILE, exp, &sig, &[8; 32], NOW));
        assert!(!verify(FILE, exp, &sig[..62], &KEY, NOW));
        assert!(!verify(FILE, exp, "", &KEY, NOW));
        assert!(!verify(FILE, exp, "not hex", &KEY, NOW));
    }

    /// The separator keeps a digit from moving between the name and the end.
    #[test]
    fn a_name_cannot_borrow_digits_from_the_end() {
        let key = &KEY;
        let a = mac("abc1", 23, key).finalize().into_bytes();
        let b = mac("abc", 123, key).finalize().into_bytes();
        assert_ne!(a, b);
    }

    #[test]
    fn an_end_too_far_ahead_is_refused_even_when_signed() {
        let exp = NOW + TTL_SECS + HOUR_SECS + 1;
        let sig = hex::encode(mac(FILE, exp, &KEY).finalize().into_bytes());
        assert!(!verify(FILE, exp, &sig, &KEY, NOW));
        let sig = hex::encode(mac(FILE, u64::MAX, &KEY).finalize().into_bytes());
        assert!(!verify(FILE, u64::MAX, &sig, &KEY, NOW));
    }

    #[test]
    fn links_made_in_the_same_hour_are_equal() {
        assert_eq!(sign(FILE, &KEY, NOW), sign(FILE, &KEY, NOW + 2999));
        assert_ne!(sign(FILE, &KEY, NOW), sign(FILE, &KEY, NOW + HOUR_SECS));
    }

    fn config(key: &str, public_url: Option<&str>) -> Config {
        let mut c = Config::default();
        c.jwt_signing_key = key.into();
        c.server.public_url = public_url.map(Into::into);
        c
    }

    #[test]
    fn the_answer_names_the_file_never_its_path_on_disk() {
        let c = config(&"k".repeat(32), Some("https://mm.example/"));
        let links = RecordingLinks::from_config(&c);
        let link = links.signed("/data/recordings/abc_rec1.mp4").unwrap();
        let query = link.strip_prefix("https://mm.example/_mm/recordings/abc_rec1.mp4?").unwrap();
        let (exp, sig) = query.strip_prefix("exp=").unwrap().split_once("&sig=").unwrap();
        assert!(is_authorized(&c, FILE, exp, sig));
        assert!(!is_authorized(&config(&"x".repeat(32), None), FILE, exp, sig));
        assert_eq!(
            links.picture("/data/recordings/abc_rec1.jpg").unwrap(),
            "https://mm.example/_mm/recordings/abc_rec1.jpg"
        );
        assert_eq!(links.signed("/data/recordings/"), None);
        assert_eq!(links.signed(""), None);
        assert_eq!(links.picture(""), None);
    }

    #[test]
    fn links_are_bare_paths_without_a_public_address() {
        let links = RecordingLinks::from_config(&config(&"k".repeat(32), None));
        assert!(links.signed(FILE).unwrap().starts_with("/_mm/recordings/abc_rec1.mp4?exp="));
    }

    #[test]
    fn without_a_usable_key_only_pictures_have_a_link() {
        for key in ["", "too-short"] {
            let links = RecordingLinks::from_config(&config(key, None));
            assert_eq!(links.signed(FILE), None);
            assert_eq!(links.picture("abc_rec1.jpg").unwrap(), "/_mm/recordings/abc_rec1.jpg");
        }
    }
}
