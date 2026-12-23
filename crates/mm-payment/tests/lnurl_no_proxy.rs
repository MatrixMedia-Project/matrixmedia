//! Calls to Lightning wallets must ignore the proxy environment variables (HTTP_PROXY,
//! HTTPS_PROXY, ALL_PROXY): a proxy resolves the wallet's name itself, so the check of the
//! addresses would not apply to the address that is really called.
//!
//! The test must not change this process's environment (other tests share it), so it runs
//! itself again as a child process that has the variables set, pointing at a listener the
//! parent owns; the parent then checks that nothing connected to it.

use std::net::TcpListener;
use std::process::Command;

const CHILD_MARKER: &str = "MM_TEST_LNURL_PROXY_CHILD";
const TEST_NAME: &str = "proxy_environment_variables_are_ignored";

#[test]
fn proxy_environment_variables_are_ignored() {
    if std::env::var_os(CHILD_MARKER).is_some() {
        child();
        return;
    }
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a stand-in proxy");
    listener.set_nonblocking(true).unwrap();
    let proxy = format!("http://{}", listener.local_addr().unwrap());

    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", TEST_NAME, "--nocapture", "--test-threads=1"])
        .env(CHILD_MARKER, "1")
        .env_remove("NO_PROXY")
        .env_remove("no_proxy");
    for var in [
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        cmd.env(var, &proxy);
    }
    let out = cmd.output().expect("run the child");
    assert!(
        out.status.success(),
        "child failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    // A connection completes at the TCP level even if nobody accepts it, so a client that
    // used the proxy leaves one pending here.
    match listener.accept() {
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
        Ok(_) => panic!("the client connected to the proxy named in the environment"),
        Err(e) => panic!("accept: {e}"),
    }
}

/// `example.invalid` cannot resolve, so the request fails at once; through a proxy it would
/// be sent to the proxy instead.
fn child() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        for client in [
            mm_payment::lnurl::LnurlPayClient::new(),
            mm_payment::lnurl::LnurlPayClient::new_allowing_local(),
        ] {
            let answer = client
                .request_invoice("alice@example.invalid", 5_000, None)
                .await;
            assert!(answer.is_err());
        }
    });
}
