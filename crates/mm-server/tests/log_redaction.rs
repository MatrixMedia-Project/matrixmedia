//! What the mm-server binary really writes to its log.

use std::process::Command;

// Made-up ids. A share-link viewer's switch id is
// "viewer-<stream>-guest-<share grant id>-<join id>", and the share grant id is the
// link's access key (see `mm_core::log_redact`).
const GRANT: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
const JOIN: &str = "99999999-8888-4777-8666-555555555555";
// First 8 hex digits of sha256(GRANT), worked out with shasum.
const TAG: &str = "feaccd25";

/// The binary's logger has to write through the share grant redactor. Loading the
/// configuration warns about a setting it cannot read and quotes the value, which
/// gives this test a way to put a guest's id into a real log line of the real binary.
/// It fails if `main` hands the formatter the bare stderr again.
#[test]
fn a_share_grant_never_reaches_the_servers_log() {
    let out = Command::new(env!("CARGO_BIN_EXE_mm-server"))
        .arg("generate-registration")
        .env("MM_TURN_TTL_SECS", format!("viewer-s-guest-{GRANT}-{JOIN}"))
        // A log filter from the developer's shell could drop the warning.
        .env_remove("RUST_LOG")
        .output()
        .unwrap();

    let log = String::from_utf8_lossy(&out.stderr);
    assert!(
        log.contains("MM_TURN_TTL_SECS ignored"),
        "the warning this test relies on is not in the log:\n{log}"
    );
    assert!(
        !log.contains(GRANT),
        "the log carries the share grant id:\n{log}"
    );
    assert!(
        log.contains(&format!("viewer-s-guest-~{TAG}-{JOIN}")),
        "the id is not in the log in its redacted form:\n{log}"
    );
}
