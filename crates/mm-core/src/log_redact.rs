//! Keeps share grant ids out of the log.
//!
//! A share grant id is a share link's access key. It reaches log lines in two ways:
//!
//! - **In a guest's name.** A share-link viewer has no account. The public join names
//!   it `guest:<share grant id>:<join id>`, and every id built from that name carries
//!   the grant id: the switch viewer id `viewer-<stream>-guest-<grant>-<join>`
//!   ([`crate::switch_client::switch_viewer_id`]) and the ad source id
//!   `ad-guest-<grant>-<join>-<milliseconds>`. These are fields of many log calls.
//! - **In the address of a request.** A revoke is
//!   `DELETE …/share-grants/<share grant id>`, and the request span puts the address
//!   on every line logged while the request runs.
//!
//! The names themselves cannot change: a link's seats are found by the grant id in the
//! name, and the apps use the switch viewer id as it is handed out. So the grant id is
//! replaced where a line is written, not where the name is made. mm-switch does the
//! same in `log_redact.go` and prints the same tag for the same link.

use regex::bytes::{Captures, Regex};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::io::{self, Write};
use std::sync::OnceLock;

/// A UUID as a share grant id is written in a name: with hyphens. The public join
/// writes it in lower case whatever the request sent (`canonical_grant_id` in mm-api);
/// upper case is read too, for names made before it did.
const UUID: &str = "[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}";

/// The two places a share grant id stands in a line, each as (what comes before it,
/// the id):
///
/// 1. after `guest` and its separator: `:` in a user id, `-` in a switch id, `%3A` in a
///    user id inside a request address;
/// 2. the path segment after `share-grants/`. The client writes that one, so it is
///    taken whole, whatever it looks like.
fn share_grant() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(&format!(
            r#"(guest(?::|-|%3[Aa]))({UUID})|(share-grants/)([^/?#"\\\s]+)"#
        ))
        .expect("the share grant pattern is valid")
    })
}

/// `~` and the first 8 hex digits of the SHA-256 of the id in lower case: the same for
/// every line about one link, and not something the id can be worked back from.
fn tag(grant: &[u8]) -> String {
    format!(
        "~{}",
        hex::encode(&Sha256::digest(grant.to_ascii_lowercase())[..4])
    )
}

/// `line` with every share grant id replaced by its [`tag`]. Nothing else changes: the
/// join id stays, so one viewer's lines can still be followed and matched to its ad
/// sources, and a name that only looks like a guest's (`@guest:example.org`) is left
/// alone.
pub fn redact_share_grants(line: &[u8]) -> Cow<'_, [u8]> {
    share_grant().replace_all(line, |caps: &Captures<'_>| {
        let (before, grant) = match (caps.get(1), caps.get(2)) {
            (Some(before), Some(grant)) => (before.as_bytes(), grant.as_bytes()),
            _ => (&caps[3], &caps[4]),
        };
        let mut out = before.to_vec();
        out.extend_from_slice(tag(grant).as_bytes());
        out
    })
}

/// Passes what it is given on to `inner` with the share grant ids taken out.
///
/// It looks at one `write` at a time, so it must only be given whole lines. The
/// tracing formatter does that: it builds a line and writes it in one call. Do not put
/// it in front of anything that writes in arbitrary pieces (a child process's stderr,
/// `io::copy`): an id cut in two by a write boundary would pass.
pub struct RedactingWriter<W> {
    inner: W,
}

impl<W: Write> RedactingWriter<W> {
    pub fn new(inner: W) -> Self {
        Self { inner }
    }
}

impl<W: Write> Write for RedactingWriter<W> {
    /// Writes all of `buf` or fails, and reports the length it was given, not the
    /// shorter length that went out: `write_all` sends again whatever a smaller count
    /// says is left.
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write_all(&redact_share_grants(buf))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// The process's stderr behind a [`RedactingWriter`]. Give it to the tracing formatter
/// as its writer: `.with_writer(mm_core::log_redact::stderr)`.
pub fn stderr() -> RedactingWriter<io::Stderr> {
    RedactingWriter::new(io::stderr())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    // Made-up ids. A share-link viewer is named "guest:<share grant id>:<join id>"; the
    // share grant id is the link's access key.
    const STREAM: &str = "11111111-2222-4333-8444-555555555555";
    const GRANT: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    const JOIN: &str = "99999999-8888-4777-8666-555555555555";
    // First 8 hex digits of sha256(GRANT), worked out with shasum and not with the code
    // under test. mm-switch prints the same tag for the same link (log_redact.go).
    const TAG: &str = "feaccd25";

    fn redacted(line: &str) -> String {
        String::from_utf8(redact_share_grants(line.as_bytes()).into_owned()).unwrap()
    }

    #[test]
    fn lines_keep_everything_but_the_share_grant() {
        let other_grant = "0f0f0f0f-1111-4222-8333-444444444444";
        let other_tag = "7763de04"; // sha256(other_grant), by shasum
        let other_join = "12121212-3434-4565-8787-909090909090";
        let cases: Vec<(&str, String, String)> = vec![
            (
                "a guest's switch viewer id keeps its stream and join ids",
                format!(
                    r#"{{"fields":{{"message":"Ad ended, viewer back to stream","viewer":"viewer-{STREAM}-guest-{GRANT}-{JOIN}","trigger":"timer"}}}}"#
                ),
                format!(
                    r#"{{"fields":{{"message":"Ad ended, viewer back to stream","viewer":"viewer-{STREAM}-guest-~{TAG}-{JOIN}","trigger":"timer"}}}}"#
                ),
            ),
            (
                "a guest's ad source id keeps its join id and its timestamp",
                format!(r#""ad":"ad-guest-{GRANT}-{JOIN}-1764545357123","#),
                format!(r#""ad":"ad-guest-~{TAG}-{JOIN}-1764545357123","#),
            ),
            (
                "a guest's user id keeps its join id",
                format!(r#""viewer":"guest:{GRANT}:{JOIN}"}}"#),
                format!(r#""viewer":"guest:~{TAG}:{JOIN}"}}"#),
            ),
            (
                "a user id with no join id",
                format!("seat guest:{GRANT} released\n"),
                format!("seat guest:~{TAG} released\n"),
            ),
            (
                "a switch id with no join id",
                format!("viewer-{STREAM}-guest-{GRANT}\n"),
                format!("viewer-{STREAM}-guest-~{TAG}\n"),
            ),
            (
                "two links in one line get their own tags",
                format!("guest:{GRANT}:{JOIN} and viewer-s-guest-{other_grant}-{other_join}\n"),
                format!("guest:~{TAG}:{JOIN} and viewer-s-guest-~{other_tag}-{other_join}\n"),
            ),
            (
                "text glued to the join id stays as it is",
                format!("viewer-s-guest-{GRANT}-{JOIN}_audio ready\n"),
                format!("viewer-s-guest-~{TAG}-{JOIN}_audio ready\n"),
            ),
            (
                "another letter case of the grant id gets the same tag",
                format!("guest:AAAAAAAA-BBBB-4CCC-8DDD-EEEEEEEEEEEE:{JOIN}\n"),
                format!("guest:~{TAG}:{JOIN}\n"),
            ),
            (
                "a guest's user id inside a request address",
                format!(r#""uri":"/moderation/users/guest%3A{GRANT}%3a{JOIN}""#),
                format!(r#""uri":"/moderation/users/guest%3A~{TAG}%3a{JOIN}""#),
            ),
            (
                "a guest's user id with the separator encoded in lower case",
                format!("GET /moderation/users/guest%3a{GRANT} 404\n"),
                format!("GET /moderation/users/guest%3a~{TAG} 404\n"),
            ),
            (
                "the grant id at the end of an address, with text after it",
                format!("revoke of /streams/s/share-grants/{GRANT} failed\n"),
                format!("revoke of /streams/s/share-grants/~{TAG} failed\n"),
            ),
            (
                "the grant id in the address of a revoke",
                format!(r#""uri":"/streams/{STREAM}/share-grants/{GRANT}","request_id":"r1""#),
                format!(r#""uri":"/streams/{STREAM}/share-grants/~{TAG}","request_id":"r1""#),
            ),
            (
                "the grant id in a revoke address with a query after it",
                format!("DELETE /recordings/r1/share-grants/{GRANT}?x=1 failed\n"),
                format!("DELETE /recordings/r1/share-grants/~{TAG}?x=1 failed\n"),
            ),
            (
                "another spelling in a revoke address is hidden whole",
                format!(r#""uri":"/streams/s/share-grants/%7B{GRANT}%7D""#),
                // sha256 of the segment in lower case, "%7b" GRANT "%7d"
                r#""uri":"/streams/s/share-grants/~3bc7266e""#.to_string(),
            ),
        ];
        let untouched = [
            // The address that lists a stream's links has no grant id in it.
            format!(
                r#""uri":"/streams/{STREAM}/share-grants","next":"/streams/s/share-grants?limit=5""#
            ),
            // A member's ids, also when they say guest.
            format!(
                r#""user_id":"@alice:example.org","viewer":"viewer-{STREAM}--alice-example.org""#
            ),
            r#""by":"@guest:example.org","host":"@my-guest-1:example.org""#.to_string(),
            // The word guest in a message, and a name that is not a grant id.
            r#"{"guest":true,"message":"guest: 5 seats, guest - none, guest-list, guest:true"}"#
                .to_string(),
            "viewer-s-guest-abc_DEF-123 connected\n".to_string(),
        ];

        let mut wrong = Vec::new();
        for (name, line, want) in cases {
            let got = redacted(&line);
            if got != want {
                wrong.push(format!("{name}:\n   got  {got:?}\n   want {want:?}"));
            }
        }
        for line in untouched {
            let got = redacted(&line);
            if got != line {
                wrong.push(format!(
                    "should be left alone:\n   got  {got:?}\n   line {line:?}"
                ));
            }
        }
        assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
    }

    /// A buffer the test can read after the writer under test is gone.
    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);

    impl Shared {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    impl Write for Shared {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    // The line that goes out is shorter than the line that came in. A writer that
    // reports the shorter length makes `write_all` (how the tracing formatter writes)
    // send the tail of the line a second time.
    #[test]
    fn the_writer_reports_the_callers_length() {
        let out = Shared::default();
        let line = format!("viewer added: viewer-{STREAM}-guest-{GRANT}-{JOIN}\n");

        let n = RedactingWriter::new(out.clone())
            .write(line.as_bytes())
            .unwrap();

        assert_eq!(n, line.len());
        assert_eq!(
            out.text(),
            format!("viewer added: viewer-{STREAM}-guest-~{TAG}-{JOIN}\n")
        );
    }

    // The real formatter, set up the way the binaries set it up, in front of the writer:
    // what a log call with a guest's ids in its fields puts on the wire.
    #[test]
    fn a_log_event_goes_out_without_the_share_grant() {
        let out = Shared::default();
        let sink = out.clone();
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_writer(move || RedactingWriter::new(sink.clone()))
            .finish();
        let viewer_id = format!("viewer-{STREAM}-guest-{GRANT}-{JOIN}");
        let ad_source_id = format!("ad-guest-{GRANT}-{JOIN}-1764545357123");
        let user_id = format!("guest:{GRANT}:{JOIN}");

        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(viewer = %viewer_id, ad = %ad_source_id, "Ad switch succeeded");
            tracing::info!(viewer = %user_id, "Ad complete acknowledged");
        });

        let text = out.text();
        assert!(
            !text.contains(GRANT),
            "the log carries the share grant id:\n{text}"
        );
        assert!(
            text.contains(&format!(
                r#""viewer":"viewer-{STREAM}-guest-~{TAG}-{JOIN}""#
            )),
            "no redacted viewer id in:\n{text}"
        );
        assert!(
            text.contains(&format!(r#""ad":"ad-guest-~{TAG}-{JOIN}-1764545357123""#)),
            "no redacted ad source id in:\n{text}"
        );
        assert!(
            text.contains(&format!(r#""viewer":"guest:~{TAG}:{JOIN}""#)),
            "no redacted user id in:\n{text}"
        );
        assert_eq!(text.lines().count(), 2, "one line per event:\n{text}");
    }
}
