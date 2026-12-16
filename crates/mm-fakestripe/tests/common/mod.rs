//! Shared helpers for the mm-fakestripe integration tests.
#![allow(dead_code)]

use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub const SECRET: &str = "whsec_testtesttesttesttesttesttest";

/// A running mm-fakestripe child process plus a Stripe client pointed at it.
pub struct Fake {
    pub base: String,
    pub client: stripe::Client,
    child: Child,
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// How many ports [`spawn_fake`] tries before it gives up.
const SPAWN_ATTEMPTS: usize = 5;

/// Spawn the binary on a free port and wait up to 15 s for `/healthz`.
/// `env` overrides the defaults (webhook sink, secret, short delay).
///
/// The port is found by binding port 0 and letting it go, so another
/// listener can take it before the child binds it; the child then exits
/// ("Address already in use"). A child that exits before it serves is
/// spawned again on a new port, up to [`SPAWN_ATTEMPTS`] times.
pub async fn spawn_fake(env: &[(&str, &str)]) -> Fake {
    let mut exits = Vec::new();
    for _ in 0..SPAWN_ATTEMPTS {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let listen_addr = format!("127.0.0.1:{port}");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mm-fakestripe"));
        cmd.env("MM_FAKESTRIPE_LISTEN", &listen_addr)
            .env("MM_FAKESTRIPE_WEBHOOK_URL", "http://127.0.0.1:9/nowhere")
            .env("MM_FAKESTRIPE_WEBHOOK_SECRET", SECRET)
            .env("MM_FAKESTRIPE_WEBHOOK_DELAY_MS", "50")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn mm-fakestripe");

        let base = format!("http://{listen_addr}");
        match wait_until_serving(&mut child, &base).await {
            Ok(()) => {
                let client = stripe::Client::from_url(format!("{base}/").as_str(), "sk_test_fake");
                return Fake {
                    base,
                    client,
                    child,
                };
            }
            Err(status) => exits.push(format!("{listen_addr}: {status}")),
        }
    }
    panic!("mm-fakestripe exited before serving, {SPAWN_ATTEMPTS} times: {exits:?}");
}

/// Waits up to 15 s for `child` to answer `/healthz` at `base`. `Err` with
/// its exit status when the child exits first. An answer only counts while
/// the child is still running: another process may hold the port.
async fn wait_until_serving(child: &mut Child, base: &str) -> Result<(), std::process::ExitStatus> {
    let http = reqwest::Client::new();
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return Err(status);
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("mm-fakestripe did not start within 15s");
        }
        if http
            .get(format!("{base}/healthz"))
            .send()
            .await
            .map(|r| r.status().is_success())
            .unwrap_or(false)
        {
            return match child.try_wait().unwrap() {
                Some(status) => Err(status),
                None => Ok(()),
            };
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// ---------------------------------------------------------------------------
// Webhook receiver + subscription helpers
// ---------------------------------------------------------------------------

use axum::{Router, body::Bytes, extract::State, http::HeaderMap, http::StatusCode, routing::post};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU16, AtomicUsize, Ordering},
};

/// A local webhook sink that verifies every delivery with async-stripe.
pub struct Receiver {
    pub url: String,
    /// Every POST seen, verified or not.
    pub attempts: Arc<AtomicUsize>,
    /// HTTP status the sink answers with (default 200).
    pub status: Arc<AtomicU16>,
    /// Verified events, recorded only when the answered status is 2xx.
    pub events: Arc<Mutex<Vec<stripe::Event>>>,
}

#[derive(Clone)]
struct RxState {
    attempts: Arc<AtomicUsize>,
    status: Arc<AtomicU16>,
    events: Arc<Mutex<Vec<stripe::Event>>>,
}

async fn receive(State(st): State<RxState>, headers: HeaderMap, body: Bytes) -> StatusCode {
    st.attempts.fetch_add(1, Ordering::SeqCst);
    let sig = headers
        .get("stripe-signature")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let body = String::from_utf8_lossy(&body);
    let event = match stripe::Webhook::construct_event(&body, sig, SECRET) {
        Ok(e) => e,
        Err(_) => return StatusCode::BAD_REQUEST,
    };
    let status = st.status.load(Ordering::SeqCst);
    if (200..300).contains(&status) {
        st.events.lock().unwrap().push(event);
    }
    StatusCode::from_u16(status).unwrap_or(StatusCode::OK)
}

pub async fn webhook_receiver() -> Receiver {
    let st = RxState {
        attempts: Arc::new(AtomicUsize::new(0)),
        status: Arc::new(AtomicU16::new(200)),
        events: Arc::new(Mutex::new(Vec::new())),
    };
    let app = Router::new()
        .route("/", post(receive))
        .with_state(st.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Receiver {
        url,
        attempts: st.attempts,
        status: st.status,
        events: st.events,
    }
}

/// POST `/_mm/seed_subscription` with a JSON body.
pub async fn seed(f: &Fake, body: serde_json::Value) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("{}/_mm/seed_subscription", f.base))
        .json(&body)
        .send()
        .await
        .unwrap()
}

/// Retrieve a subscription through async-stripe's own client.
pub async fn retrieve(f: &Fake, id: &str) -> stripe::Subscription {
    stripe::Subscription::retrieve(&f.client, &id.parse().unwrap(), &[])
        .await
        .unwrap()
}

/// Spawn the binary expecting it to refuse to start. Waits up to 5 s for the
/// child to exit; panics if `/healthz` answers first.
pub async fn spawn_expect_exit(env: &[(&str, &str)]) -> std::process::ExitStatus {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let listen_addr = format!("127.0.0.1:{port}");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mm-fakestripe"));
    cmd.env("MM_FAKESTRIPE_LISTEN", &listen_addr)
        .env("MM_FAKESTRIPE_WEBHOOK_URL", "http://127.0.0.1:9/nowhere")
        .env("MM_FAKESTRIPE_WEBHOOK_SECRET", SECRET)
        .env("MM_FAKESTRIPE_WEBHOOK_DELAY_MS", "50")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn mm-fakestripe");

    let http = reqwest::Client::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if http
            .get(format!("http://{listen_addr}/healthz"))
            .send()
            .await
            .map(|r| r.status().is_success())
            .unwrap_or(false)
        {
            let _ = child.kill();
            let _ = child.wait();
            panic!("mm-fakestripe started but was expected to exit");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _ = child.kill();
    let _ = child.wait();
    panic!("mm-fakestripe neither exited nor served within 5s");
}

pub fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}
