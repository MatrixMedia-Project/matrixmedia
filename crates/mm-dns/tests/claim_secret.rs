//! Who may call `POST /v1/claim`, checked against the compiled binary: the secret file is read
//! at startup, so only a real process shows both halves (what it refuses, and when it refuses
//! to start). No Cloudflare is configured, so a call that gets past the access check ends in
//! `502 dns_backend`: that answer is the proof it was let through.

use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use reqwest::StatusCode;
use serde_json::{Value, json};

const SECRET: &str = "0123456789abcdef0123456789abcdef";

/// A running mm-dns that is killed when the test ends, also when an assertion fails.
struct Server {
    child: Child,
    base: String,
    _dir: tempfile::TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn command(dir: &tempfile::TempDir, bind: &str, env: &[(&str, &str)]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_mm-dns"));
    c.env_clear()
        .env("MM_DNS_BIND", bind)
        .env("MM_DNS_DB_PATH", dir.path().join("claims.sqlite"))
        .envs(env.iter().copied())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    c
}

fn free_addr() -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    l.local_addr().expect("local_addr").to_string()
}

async fn start(env: &[(&str, &str)]) -> Server {
    let dir = tempfile::tempdir().expect("temp dir");
    let bind = free_addr();
    let child = command(&dir, &bind, env).spawn().expect("spawn mm-dns");
    let server = Server {
        child,
        base: format!("http://{bind}"),
        _dir: dir,
    };
    let http = reqwest::Client::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(Instant::now() < deadline, "mm-dns did not start within 10s");
        match http.get(format!("{}/healthz", server.base)).send().await {
            Ok(r) if r.status().is_success() => return server,
            _ => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
}

/// Runs mm-dns until it exits by itself; `None` when it is still running after a while.
async fn exit_status(env: &[(&str, &str)]) -> Option<ExitStatus> {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut child = command(&dir, &free_addr(), env).spawn().expect("spawn");
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().expect("try_wait") {
            return Some(status);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _ = child.kill();
    let _ = child.wait();
    None
}

async fn claim(server: &Server, name: &str, secret: Option<&str>) -> (StatusCode, Value) {
    let mut req = reqwest::Client::new()
        .post(format!("{}/v1/claim", server.base))
        .json(&json!({"name": name, "ip": "203.0.113.10"}));
    if let Some(s) = secret {
        req = req.header("X-MM-Claim-Secret", s);
    }
    let resp = req.send().await.expect("send claim");
    let status = resp.status();
    (status, resp.json().await.unwrap_or(Value::Null))
}

/// A secret file in its own directory, which must outlive the process that reads it.
fn secret_file(content: &str) -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().expect("temp dir");
    let path: PathBuf = dir.path().join("claim-secret");
    std::fs::write(&path, content).expect("write secret file");
    let path = path.to_str().expect("utf8 path").to_string();
    (dir, path)
}

#[tokio::test(flavor = "multi_thread")]
async fn with_a_secret_only_the_right_header_gets_in() {
    let (_keep, path) = secret_file(&format!("  {SECRET}\n"));
    let server = start(&[("MM_DNS_CLAIM_SECRET_FILE", &path)]).await;

    let denied = (StatusCode::UNAUTHORIZED, json!({"error": "unauthorized"}));
    assert_eq!(claim(&server, "alice", None).await, denied);
    assert_eq!(claim(&server, "alice", Some("")).await, denied);
    let mut wrong = SECRET.to_string();
    wrong.replace_range(31..32, "0");
    assert_eq!(claim(&server, "alice", Some(&wrong)).await, denied);
    let longer = format!("{SECRET}{SECRET}");
    assert_eq!(claim(&server, "alice", Some(&longer)).await, denied);
    // An invalid name gets the same answer: nothing about names is told to a stranger.
    assert_eq!(claim(&server, "api", None).await, denied);

    assert_eq!(
        claim(&server, "alice", Some(SECRET)).await,
        (StatusCode::BAD_GATEWAY, json!({"error": "dns_backend"}))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_secret_the_call_is_closed() {
    let server = start(&[]).await;
    assert_eq!(
        claim(&server, "alice", None).await,
        (StatusCode::FORBIDDEN, json!({"error": "claims_disabled"}))
    );
    assert_eq!(
        claim(&server, "alice", Some(SECRET)).await.0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn open_claims_must_be_asked_for_and_never_override_a_secret() {
    let server = start(&[("MM_DNS_OPEN_CLAIMS", "true")]).await;
    assert_eq!(
        claim(&server, "alice", None).await.0,
        StatusCode::BAD_GATEWAY
    );

    let (_keep, path) = secret_file(SECRET);
    let server = start(&[
        ("MM_DNS_OPEN_CLAIMS", "true"),
        ("MM_DNS_CLAIM_SECRET_FILE", &path),
    ])
    .await;
    assert_eq!(
        claim(&server, "alice", None).await.0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_secret_file_that_cannot_be_used_stops_the_start() {
    let (_a, empty) = secret_file("");
    let (_b, blank) = secret_file(" \n\n");
    let (_c, short) = secret_file("0123456789abcdef0123456789abcde\n");
    for (what, path) in [
        ("missing", "/nonexistent/mm-dns/claim-secret"),
        ("no path", ""),
        ("empty", empty.as_str()),
        ("blank", blank.as_str()),
        ("31 characters", short.as_str()),
    ] {
        let status = exit_status(&[("MM_DNS_CLAIM_SECRET_FILE", path)]).await;
        assert!(
            status.is_some_and(|s| !s.success()),
            "{what}: the process must exit with an error, got {status:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_claim_limit_that_is_not_a_number_stops_the_start() {
    for bad in ["many", "0", "-1", ""] {
        let status = exit_status(&[("MM_DNS_CLAIMS_PER_DAY", bad)]).await;
        assert!(status.is_some_and(|s| !s.success()), "{bad:?}: {status:?}");
    }
}
