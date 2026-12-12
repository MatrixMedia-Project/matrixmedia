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

/// Spawn the binary on a free port and wait up to 5 s for `/healthz`.
/// `env` overrides the defaults (webhook sink, secret, short delay).
pub async fn spawn_fake(env: &[(&str, &str)]) -> Fake {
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
    let http = reqwest::Client::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("mm-fakestripe did not start within 5s");
        }
        if http
            .get(format!("{base}/healthz"))
            .send()
            .await
            .map(|r| r.status().is_success())
            .unwrap_or(false)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let client = stripe::Client::from_url(format!("{base}/").as_str(), "sk_test_fake");
    Fake { base, client, child }
}
