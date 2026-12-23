//! Asking a rented relay whether its switch answers.

use std::time::Duration;

use async_trait::async_trait;

/// The port a rented relay's switch listens on.
const RELAY_PORT: u16 = 7890;
/// How long one relay may take to answer. Short, because a machine that drops packets costs
/// the whole of it every tick; one slow answer decides nothing.
const TIMEOUT: Duration = Duration::from_secs(5);

/// What a relay said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayAnswer {
    /// It runs our switch with our secret.
    Ready,
    /// Something answered, but not with success: the machine is up, and this HTTP status says
    /// what it thinks of the request (401: a switch with another secret).
    Refused(u16),
    /// No answer at all.
    Silent(String),
}

#[async_trait]
pub trait RelayProbe: Send + Sync {
    /// Whether this runner can ask at all. `false` means nothing can be said about any relay,
    /// which is not the same as a relay that does not answer.
    fn can_ask(&self) -> bool;
    async fn ask(&self, public_ip: &str) -> RelayAnswer;
}

/// Probes `GET /api/sources` with a server token minted from the runner's
/// `MM_SWITCH_AUTH_SECRET`: a success proves the box runs our switch with our secret, not
/// merely something on that port.
///
/// The provider client is wrong here: it vets https provider endpoints, while a relay is a bare
/// literal IP over http. The URL carries no credentials and the host is our own recorded
/// address, never operator input, so no DNS guard is needed; proxies are still disabled so one
/// cannot resolve it elsewhere.
pub struct HttpRelayProbe {
    http: reqwest::Client,
}

impl HttpRelayProbe {
    pub fn new() -> Self {
        Self {
            http: reqwest::Client::builder()
                .timeout(TIMEOUT)
                .no_proxy()
                .build()
                .expect("the relay probe client must build"),
        }
    }
}

impl Default for HttpRelayProbe {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl RelayProbe for HttpRelayProbe {
    fn can_ask(&self) -> bool {
        switch_auth_secret().is_some()
    }

    async fn ask(&self, public_ip: &str) -> RelayAnswer {
        let Some(secret) = switch_auth_secret() else {
            return RelayAnswer::Silent("MM_SWITCH_AUTH_SECRET is not set for the runner".into());
        };
        let token = mm_core::switch_auth::generate_switch_token(&secret, "server", "mm-core", 300);
        let url = format!("http://{public_ip}:{RELAY_PORT}/api/sources");
        match self.http.get(url).bearer_auth(token).send().await {
            Ok(r) if r.status().is_success() => RelayAnswer::Ready,
            Ok(r) => RelayAnswer::Refused(r.status().as_u16()),
            Err(e) => RelayAnswer::Silent(e.to_string()),
        }
    }
}

/// The switch auth secret the runner boots API-rented fan-out nodes with.
/// Read from the environment on every use (not the settings store: secrets
/// are unreadable there by design). `None` when absent or blank, and the
/// fan-out rent path refuses to rent without it.
pub(crate) fn switch_auth_secret() -> Option<String> {
    std::env::var("MM_SWITCH_AUTH_SECRET")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}
