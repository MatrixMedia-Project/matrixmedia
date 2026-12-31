//! HTTP client that resolves a Lightning Address into a fresh BOLT11 invoice.

use std::sync::Arc;
use std::time::Duration;

use mm_core::ssrf::{
    Lookup, PublicResolver, SystemLookup, error_chain, ip_is_forbidden, read_capped,
};
use reqwest::Client;
use reqwest::redirect::Policy;
use url::{Host, Url};

use super::types::{
    LightningAddress, LnurlError, LnurlErrorPayload, LnurlPayInvoice, LnurlPayMetadata,
    LnurlVerifyAnswer, is_local_host, parse_lightning_address,
};

/// Default timeout for both the metadata fetch and the invoice request.
///
/// LNURL endpoints are usually quick (well under 1s) but some self-hosted
/// nodes can be slow when the incoming-channel router needs to find a route.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the question whether an invoice is paid may take: somebody waits in front of the
/// page, and it is asked again in a moment.
const VERIFY_TIMEOUT: Duration = Duration::from_secs(4);

/// The largest metadata document we read. Most are under 1 KB, but LUD-06
/// allows a picture of up to 136,536 characters in it.
const MAX_METADATA_BYTES: usize = 256 * 1024;
/// The largest answer of a callback we read: an invoice and little else.
const MAX_INVOICE_BYTES: usize = 16 * 1024;

/// How many redirects one request follows. Some wallets answer from another
/// host than the one in the address, one or two steps away.
const MAX_REDIRECTS: usize = 3;

/// Resolves Lightning Addresses (LUD-16) into BOLT11 invoices via LNURL-pay
/// (LUD-06). Stateless and cheap to clone — wraps a shared `reqwest::Client`.
///
/// Both addresses come from outside this server, so both must be public
/// `https` addresses without credentials. A name is connected to at the public
/// addresses it resolved to (see [`PublicResolver`]). A redirect is followed a
/// few times, and each step must keep the same rules.
#[derive(Debug, Clone)]
pub struct LnurlPayClient {
    http: Client,
    allow_local: bool,
}

impl Default for LnurlPayClient {
    fn default() -> Self {
        Self::new()
    }
}

impl LnurlPayClient {
    pub fn new() -> Self {
        Self::build(false, Arc::new(SystemLookup))
    }

    /// Also calls wallets on this machine or its own network, over plain HTTP:
    /// `localhost`, `127.0.0.1`, `*.localhost`, `*.local` and `*.test`. For
    /// tests and for the demo wallet (mm-fakestripe), never where real money
    /// moves.
    pub fn new_allowing_local() -> Self {
        Self::build(true, Arc::new(SystemLookup))
    }

    fn build(allow_local: bool, lookup: Arc<dyn Lookup>) -> Self {
        let exempt = if allow_local {
            is_local_host
        } else {
            |_: &str| false
        };
        let http = Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .user_agent(concat!("mm-payment/", env!("CARGO_PKG_VERSION")))
            .redirect(Policy::custom(move |attempt| {
                match check_redirect(attempt.previous(), attempt.url(), allow_local) {
                    Ok(()) => attempt.follow(),
                    Err(why) => attempt.error(why),
                }
            }))
            // The next host is not told which address led to it: that of a
            // callback holds the amount and the comment.
            .referer(false)
            .dns_resolver(Arc::new(PublicResolver::new(lookup, exempt)))
            // A proxy from HTTP(S)_PROXY / ALL_PROXY would resolve the target
            // itself, past the resolver above.
            .no_proxy()
            // LUD-06 is HTTPS-only; rustls is wired through reqwest's default features.
            .build()
            .expect("reqwest client builds with default config");
        Self { http, allow_local }
    }

    /// One-shot helper: parse → fetch metadata → request invoice.
    ///
    /// `amount_msat` is the amount to charge in **millisatoshis**. The
    /// recipient's metadata `min_sendable` / `max_sendable` are enforced
    /// before we even hit the callback URL.
    pub async fn request_invoice(
        &self,
        address: &str,
        amount_msat: u64,
        comment: Option<&str>,
    ) -> Result<LnurlPayInvoice, LnurlError> {
        let parsed = parse_lightning_address(address)?;
        let metadata = self.fetch_metadata(&parsed).await?;
        self.request_invoice_with_metadata(&parsed, &metadata, amount_msat, comment)
            .await
    }

    /// Step 1 — `GET https://{domain}/.well-known/lnurlp/{name}`.
    pub async fn fetch_metadata(
        &self,
        address: &LightningAddress,
    ) -> Result<LnurlPayMetadata, LnurlError> {
        let url = Url::parse(&address.well_known_url())
            .map_err(|e| LnurlError::InvalidAddress(format!("{}: {e}", address.domain)))?;
        let local_ok = self.allow_local && address.is_local_domain();
        let bytes = self
            .get(local_ok, url, "metadata", MAX_METADATA_BYTES, REQUEST_TIMEOUT)
            .await?;

        let metadata: LnurlPayMetadata = serde_json::from_slice(&bytes)
            .map_err(|e| LnurlError::InvalidMetadata(e.to_string()))?;
        metadata.validate()?;
        Ok(metadata)
    }

    /// Step 2 — `GET {callback}?amount={msat}[&comment={c}]`.
    ///
    /// Splits the call from `fetch_metadata` so callers can validate, log,
    /// or cache the metadata document independently of invoice generation.
    /// `address` is the one the metadata came from.
    pub async fn request_invoice_with_metadata(
        &self,
        address: &LightningAddress,
        metadata: &LnurlPayMetadata,
        amount_msat: u64,
        comment: Option<&str>,
    ) -> Result<LnurlPayInvoice, LnurlError> {
        if amount_msat < metadata.min_sendable || amount_msat > metadata.max_sendable {
            return Err(LnurlError::AmountOutOfRange {
                amount_msat,
                min_msat: metadata.min_sendable,
                max_msat: metadata.max_sendable,
            });
        }

        let comment = match comment {
            Some(c) if !c.is_empty() => {
                if metadata.comment_allowed == 0 {
                    // Recipient doesn't accept comments; drop silently rather
                    // than 4xx — LNURL clients commonly do this.
                    None
                } else if c.len() > metadata.comment_allowed as usize {
                    return Err(LnurlError::CommentTooLong {
                        len: c.len(),
                        max_allowed: metadata.comment_allowed as usize,
                    });
                } else {
                    Some(c.to_owned())
                }
            }
            _ => None,
        };

        let mut url = Url::parse(&metadata.callback)
            .map_err(|e| LnurlError::InvalidMetadata(format!("bad callback URL: {e}")))?;
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("amount", &amount_msat.to_string());
            if let Some(c) = comment.as_deref() {
                q.append_pair("comment", c);
            }
        }

        let local_ok = self.allow_local && address.is_local_domain();
        let bytes = self
            .get(local_ok, url, "callback", MAX_INVOICE_BYTES, REQUEST_TIMEOUT)
            .await?;

        if let Ok(err) = serde_json::from_slice::<LnurlErrorPayload>(&bytes) {
            if err.status.eq_ignore_ascii_case("ERROR") {
                return Err(LnurlError::Remote(err.reason));
            }
        }

        let mut invoice: LnurlPayInvoice = serde_json::from_slice(&bytes)
            .map_err(|e| LnurlError::Remote(format!("invoice payload malformed: {e}")))?;

        if !invoice.pr.starts_with("ln") {
            return Err(LnurlError::Remote(format!(
                "invoice payload missing BOLT11: {}",
                invoice.pr
            )));
        }

        invoice.verify = invoice.verify.and_then(|url| self.askable(address, &url));
        Ok(invoice)
    }

    /// The address the wallet of `address` named for asking whether an invoice is paid, when
    /// this server may call it. Only a wallet that is local itself may name a local one, and
    /// that can be judged only here, while the wallet is known.
    fn askable(&self, address: &LightningAddress, url: &str) -> Option<String> {
        let local_ok = self.allow_local && address.is_local_domain();
        let parsed = Url::parse(url).ok()?;
        check_url(&parsed, local_ok).ok()?;
        Some(url.to_owned())
    }

    /// Ask the wallet service whether an invoice is paid (LUD-21). `verify_url` is what
    /// [`Self::request_invoice`] handed out with it. Yes needs the preimage of `payment_hash`;
    /// a yes without it is an error, because nothing proves it.
    pub async fn is_paid(&self, verify_url: &str, payment_hash: &str) -> Result<bool, LnurlError> {
        let url = Url::parse(verify_url)
            .map_err(|e| LnurlError::ForbiddenUrl(format!("address to ask at: {e}")))?;
        let bytes = self
            .get(self.allow_local, url, "verify", MAX_INVOICE_BYTES, VERIFY_TIMEOUT)
            .await?;
        let answer: LnurlVerifyAnswer = serde_json::from_slice(&bytes)
            .map_err(|e| LnurlError::Remote(format!("verify answer malformed: {e}")))?;
        match (answer.settled, answer.preimage) {
            (Some(true), Some(preimage)) => crate::bolt11::verify_preimage(&preimage, payment_hash)
                .map(|()| true)
                .map_err(|e| LnurlError::Remote(format!("says paid, but its proof is wrong: {e}"))),
            (Some(true), None) => Err(LnurlError::Remote("says paid, but sends no proof".into())),
            (Some(false), _) => Ok(false),
            // Its words go to the log, so not all of them.
            (None, _) => Err(LnurlError::Remote(
                answer.reason.unwrap_or_default().chars().take(200).collect(),
            )),
        }
    }

    /// The one place that sends a request: to where a Lightning Address lives, or to what its
    /// wallet named. `local_ok` is whether that may be on this computer: only a wallet that is
    /// local itself may name a local address. An answer of more than `max_bytes` is an error.
    async fn get(
        &self,
        local_ok: bool,
        url: Url,
        what: &str,
        max_bytes: usize,
        within: Duration,
    ) -> Result<Vec<u8>, LnurlError> {
        check_url(&url, local_ok).map_err(|why| {
            LnurlError::ForbiddenUrl(format!(
                "{what} at {}: {why}",
                url.host_str().unwrap_or("no host")
            ))
        })?;

        let resp = self
            .http
            .get(url)
            .timeout(within)
            .send()
            .await
            .map_err(|e| {
                let why = error_chain(&e);
                if e.is_redirect() {
                    LnurlError::ForbiddenUrl(format!("{what} at another address: {why}"))
                } else {
                    LnurlError::Network(why)
                }
            })?;
        if !resp.status().is_success() {
            return Err(LnurlError::Remote(format!(
                "{what} GET {} returned HTTP {}",
                resp.url(),
                resp.status()
            )));
        }
        read_capped(resp, max_bytes)
            .await
            .map_err(|e| LnurlError::Remote(format!("{what} GET: {e}")))
    }
}

/// Whether `url` may be called. Names are judged again by the resolver; an address written as
/// a number is judged here only, in the form the URL parser gave it (`127.1` is `127.0.0.1`).
fn check_url(url: &Url, local_ok: bool) -> Result<(), &'static str> {
    if !url.username().is_empty() || url.password().is_some() {
        return Err("it carries credentials");
    }
    let local = url.host_str().is_some_and(is_local_host);
    if local && local_ok && url.scheme() == "http" {
        return Ok(());
    }
    if url.scheme() != "https" {
        return Err("it is not https");
    }
    let forbidden = match url.host() {
        None => return Err("it has no host"),
        Some(Host::Domain(_)) => local,
        Some(Host::Ipv4(ip)) => ip_is_forbidden(ip.into()),
        Some(Host::Ipv6(ip)) => ip_is_forbidden(ip.into()),
    };
    if forbidden {
        return Err("it is a private or local address");
    }
    Ok(())
}

/// Whether the redirect from the last of `previous` to `next` is followed: by the same rule as
/// for the first address, where only a local host may name a local one.
fn check_redirect(previous: &[Url], next: &Url, allow_local: bool) -> Result<(), &'static str> {
    if previous.len() > MAX_REDIRECTS {
        return Err("too many redirects");
    }
    if previous.contains(next) {
        return Err("the redirects lead back to the same address");
    }
    let from_local = previous
        .last()
        .and_then(Url::host_str)
        .is_some_and(is_local_host);
    check_url(next, allow_local && from_local)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lnurl::types::LnurlPayMetadata;

    fn meta(min: u64, max: u64, comment: u32) -> LnurlPayMetadata {
        LnurlPayMetadata {
            callback: "https://example.com/cb?creator=42".into(),
            max_sendable: max,
            min_sendable: min,
            metadata: "[]".into(),
            tag: "payRequest".into(),
            comment_allowed: comment,
        }
    }

    /// Every name resolves to this machine.
    struct ToLocalhost;

    #[async_trait::async_trait]
    impl Lookup for ToLocalhost {
        async fn lookup(&self, _: &str) -> std::io::Result<Vec<std::net::IpAddr>> {
            Ok(vec![std::net::Ipv4Addr::LOCALHOST.into()])
        }
    }

    fn public_wallet() -> LightningAddress {
        parse_lightning_address("alice@wallet.example").unwrap()
    }

    #[test]
    fn client_constructs() {
        let _ = LnurlPayClient::new();
        let _ = LnurlPayClient::default();
    }

    #[tokio::test]
    async fn rejects_amount_below_min() {
        let client = LnurlPayClient::new();
        let m = meta(1_000, 100_000_000, 0);
        let err = client
            .request_invoice_with_metadata(&public_wallet(), &m, 500, None)
            .await
            .unwrap_err();
        assert!(matches!(err, LnurlError::AmountOutOfRange { .. }));
    }

    #[tokio::test]
    async fn rejects_amount_above_max() {
        let client = LnurlPayClient::new();
        let m = meta(1_000, 100_000_000, 0);
        let err = client
            .request_invoice_with_metadata(&public_wallet(), &m, 100_000_001, None)
            .await
            .unwrap_err();
        assert!(matches!(err, LnurlError::AmountOutOfRange { .. }));
    }

    #[tokio::test]
    async fn rejects_comment_too_long() {
        let client = LnurlPayClient::new();
        let m = meta(1_000, 100_000_000, 8);
        let err = client
            .request_invoice_with_metadata(
                &public_wallet(),
                &m,
                5_000,
                Some("this is way too long"),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, LnurlError::CommentTooLong { .. }));
    }

    #[tokio::test]
    async fn rejects_bad_callback_url() {
        let client = LnurlPayClient::new();
        let mut m = meta(1_000, 100_000_000, 0);
        m.callback = "not a url".into();
        let err = client
            .request_invoice_with_metadata(&public_wallet(), &m, 5_000, None)
            .await
            .unwrap_err();
        assert!(matches!(err, LnurlError::InvalidMetadata(_)));
    }

    #[test]
    fn well_known_url_for_parsed_address() {
        let addr = parse_lightning_address("alice@phoenix.acinq.co").unwrap();
        assert_eq!(
            addr.well_known_url(),
            "https://phoenix.acinq.co/.well-known/lnurlp/alice"
        );
    }

    /// Serve one HTTP request per accepted connection (Connection: close)
    /// from a fixed (path-prefix → body) table. Enough of HTTP/1.1 for
    /// reqwest to complete both LNURL steps against 127.0.0.1.
    async fn serve_stub(
        listener: tokio::net::TcpListener,
        metadata_json: String,
        invoice_json: String,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let metadata_json = metadata_json.clone();
            let invoice_json = invoice_json.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let path = request
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_string();
                let body = if path.starts_with("/.well-known/lnurlp/") {
                    &metadata_json
                } else {
                    &invoice_json
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    }

    /// The share-link paywall's invoice seam, end to end: resolve a
    /// Lightning Address over real HTTP, fetch a real signed BOLT11,
    /// then run the exact checks the paywall handler runs before it
    /// stores a claim (amount assertion, payment-hash extraction,
    /// preimage verification).
    #[tokio::test]
    async fn request_invoice_round_trips_a_real_bolt11() {
        use sha2::{Digest, Sha256};

        // The wallet's secret: an invoice committed to its hash, for
        // exactly 250 sats.
        let preimage = [0xCDu8; 32];
        let mut hasher = Sha256::new();
        hasher.update(preimage);
        let hash_bytes: [u8; 32] = hasher.finalize().into();
        let bolt11 =
            crate::bolt11::build_test_invoice_with_amount(hash_bytes, Some(250_000));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub wallet server");
        let port = listener.local_addr().unwrap().port();

        let metadata_json = serde_json::json!({
            "callback": format!("http://127.0.0.1:{port}/cb"),
            "maxSendable": 10_000_000_000u64,
            "minSendable": 1_000u64,
            "metadata": "[[\"text/plain\",\"Sats for alice\"]]",
            "tag": "payRequest",
            "commentAllowed": 200,
        })
        .to_string();
        let invoice_json =
            serde_json::json!({ "pr": bolt11, "routes": [] }).to_string();

        let server = tokio::spawn(serve_stub(listener, metadata_json, invoice_json));

        let client = LnurlPayClient::new_allowing_local();
        let invoice = client
            .request_invoice(
                &format!("alice@127.0.0.1:{port}"),
                250_000,
                Some("MatrixMedia share-link access"),
            )
            .await
            .expect("invoice round trip");
        server.abort();

        assert_eq!(invoice.pr, bolt11);
        crate::bolt11::assert_invoice_amount_sats(&invoice.pr, 250)
            .expect("invoice amount matches the price");
        assert!(
            crate::bolt11::assert_invoice_amount_sats(&invoice.pr, 251).is_err(),
            "a different price must not accept this invoice"
        );
        let payment_hash = crate::bolt11::extract_payment_hash(&invoice.pr)
            .expect("payment hash parses");
        assert_eq!(payment_hash, hex::encode(hash_bytes));
        crate::bolt11::verify_preimage(&hex::encode(preimage), &payment_hash)
            .expect("the wallet preimage proves settlement");
    }

    // ── Which addresses a wallet can make this server call ──────────────

    /// A server on 127.0.0.1 that gives every request the same raw answer and remembers the
    /// requests. An empty one is a caller that connected and sent no HTTP.
    struct LocalServer {
        port: u16,
        seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl LocalServer {
        async fn answering(answer: impl Into<Vec<u8>>) -> Self {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let (answer, log) = (answer.into(), seen.clone());
            tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let mut buf = [0u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                    log.lock().unwrap().push(request);
                    let _ = socket.write_all(&answer).await;
                }
            });
            Self { port, seen }
        }

        /// The request lines.
        fn seen(&self) -> Vec<String> {
            let seen = self.seen.lock().unwrap();
            seen.iter()
                .map(|request| request.lines().next().unwrap_or("").to_string())
                .collect()
        }

        /// The headers of the only request, without the one that names the server.
        fn headers(&self) -> Vec<String> {
            let seen = self.seen.lock().unwrap();
            assert_eq!(seen.len(), 1);
            let lines = seen[0].lines().skip(1).map(str::to_lowercase);
            lines.filter(|l| !l.is_empty() && !l.starts_with("host:")).collect()
        }
    }

    fn json_answer(body: &serde_json::Value) -> String {
        let body = body.to_string();
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn redirect_to(location: &str) -> String {
        format!(
            "HTTP/1.1 307 Temporary Redirect\r\nlocation: {location}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
        )
    }

    fn local_wallet(server: &LocalServer) -> LightningAddress {
        parse_lightning_address(&format!("alice@127.0.0.1:{}", server.port)).unwrap()
    }

    // ── Whether an invoice is paid (LUD-21) ─────────────────────────────

    /// The wallet names where to ask. Only an address this server may call is handed on: the
    /// wallet is chosen by the creator, so it can name anything.
    #[tokio::test]
    async fn only_a_callable_address_to_ask_at_is_handed_on() {
        let local = |port: u16| format!("http://127.0.0.1:{port}/verify/1");
        for (named, usable) in [
            (serde_json::json!("https://wallet.example/verify/1"), true),
            (serde_json::json!("https://10.0.0.1/verify/1"), false),
            (serde_json::json!("http://wallet.example/verify/1"), false),
            (serde_json::json!("https://me:secret@wallet.example/1"), false),
            (serde_json::json!("ftp://wallet.example/1"), false),
            (serde_json::json!("not a url"), false),
            (serde_json::json!(""), false),
            (serde_json::json!(7), false),
            (serde_json::Value::Null, false),
        ] {
            let answer = serde_json::json!({ "pr": "lnbc1", "verify": named });
            let server = LocalServer::answering(json_answer(&answer)).await;
            let mut m = meta(1_000, 100_000_000, 0);
            m.callback = format!("http://127.0.0.1:{}/cb", server.port);
            let invoice = LnurlPayClient::new_allowing_local()
                .request_invoice_with_metadata(&local_wallet(&server), &m, 5_000, None)
                .await
                .expect("the invoice itself is good");
            assert_eq!(invoice.verify.is_some(), usable, "{named}");
        }
        // A wallet on this computer may name one there; a public one may not.
        let client = LnurlPayClient::new_allowing_local();
        let here = parse_lightning_address("alice@127.0.0.1:9").unwrap();
        assert!(client.askable(&here, &local(9)).is_some());
        assert!(client.askable(&public_wallet(), &local(9)).is_none());
        assert!(LnurlPayClient::new().askable(&here, &local(9)).is_none());
    }

    #[tokio::test]
    async fn an_invoice_is_paid_only_with_the_right_proof() {
        use sha2::{Digest, Sha256};
        let preimage = [0xCDu8; 32];
        let hash = hex::encode(Sha256::digest(preimage));
        let right = hex::encode(preimage);
        let wrong = "ab".repeat(32);
        for (answer, paid) in [
            (serde_json::json!({ "status": "OK", "settled": true, "preimage": right, "pr": "lnbc1" }), Some(true)),
            // Not every service sends the status.
            (serde_json::json!({ "settled": true, "preimage": right }), Some(true)),
            (serde_json::json!({ "status": "OK", "settled": false, "preimage": null, "pr": "lnbc1" }), Some(false)),
            (serde_json::json!({ "status": "OK", "settled": true, "preimage": wrong }), None),
            (serde_json::json!({ "status": "OK", "settled": true, "preimage": null }), None),
            (serde_json::json!({ "status": "OK", "settled": true }), None),
            (serde_json::json!({ "status": "ERROR", "reason": "Not found" }), None),
            (serde_json::json!("paid"), None),
        ] {
            let server = LocalServer::answering(json_answer(&answer)).await;
            let url = format!("http://127.0.0.1:{}/verify/1", server.port);
            let said = LnurlPayClient::new_allowing_local().is_paid(&url, &hash).await;
            assert_eq!(said.as_ref().ok().copied(), paid, "{answer}: {said:?}");
        }
    }

    #[tokio::test]
    async fn asking_whether_an_invoice_is_paid_keeps_the_rules_for_addresses() {
        let server = LocalServer::answering(json_answer(&serde_json::json!({}))).await;
        for url in [
            format!("http://127.0.0.1:{}/verify/1", server.port),
            format!("https://127.0.0.1:{}/verify/1", server.port),
            "https://169.254.169.254/latest".to_string(),
        ] {
            let err = LnurlPayClient::new().is_paid(&url, "00").await.expect_err(&url);
            assert!(matches!(err, LnurlError::ForbiddenUrl(_)), "{url}: {err}");
        }
        assert_eq!(server.seen(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn an_address_on_this_machine_or_network_is_refused_without_a_request() {
        let server = LocalServer::answering(json_answer(&serde_json::json!({}))).await;
        let port = server.port;
        for domain in [
            format!("127.0.0.1:{port}"),
            format!("localhost:{port}"),
            format!("wallet.test:{port}"),
            // The URL parser reads these two as 127.0.0.1 as well.
            format!("127.1:{port}"),
            format!("0x7f.0.0.1:{port}"),
            format!("[::1]:{port}"),
            format!("[::ffff:127.0.0.1]:{port}"),
            "10.0.0.1".to_string(),
            "[::ffff:10.0.0.1]".to_string(),
            "169.254.169.254".to_string(),
        ] {
            let err = LnurlPayClient::new()
                .request_invoice(&format!("alice@{domain}"), 5_000, None)
                .await
                .expect_err(&domain);
            assert!(
                matches!(
                    err,
                    LnurlError::ForbiddenUrl(_) | LnurlError::InvalidAddress(_)
                ),
                "{domain}: {err}"
            );
        }
        assert_eq!(server.seen(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_callback_must_be_public_https_without_credentials() {
        let server =
            LocalServer::answering(json_answer(&serde_json::json!({ "pr": "lnbc1" }))).await;
        let port = server.port;
        for callback in [
            format!("http://127.0.0.1:{port}/cb"),
            format!("https://127.0.0.1:{port}/cb"),
            format!("https://localhost:{port}/cb"),
            format!("https://2130706433:{port}/cb"),
            format!("https://[::1]:{port}/cb"),
            format!("https://[::ffff:127.0.0.1]:{port}/cb"),
            "https://10.0.0.1/cb".to_string(),
            "http://wallet.example/cb".to_string(),
            "https://alice@wallet.example/cb".to_string(),
            "https://:secret@wallet.example/cb".to_string(),
            "ftp://wallet.example/cb".to_string(),
            "data:text/plain,x".to_string(),
        ] {
            // A client for local wallets is no exception: only a wallet that is itself local
            // may name a local callback.
            for client in [LnurlPayClient::new(), LnurlPayClient::new_allowing_local()] {
                let mut m = meta(1_000, 100_000_000, 0);
                m.callback = callback.clone();
                let err = client
                    .request_invoice_with_metadata(&public_wallet(), &m, 5_000, None)
                    .await
                    .expect_err(&callback);
                assert!(
                    matches!(err, LnurlError::ForbiddenUrl(_)),
                    "{callback}: {err}"
                );
            }
        }
        assert_eq!(server.seen(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_name_that_resolves_to_a_private_address_is_refused() {
        let server = LocalServer::answering(json_answer(&serde_json::json!({}))).await;
        for allow_local in [false, true] {
            let err = LnurlPayClient::build(allow_local, Arc::new(ToLocalhost))
                .request_invoice(
                    &format!("alice@wallet.example:{}", server.port),
                    5_000,
                    None,
                )
                .await
                .unwrap_err();
            assert!(
                matches!(&err, LnurlError::Network(e) if e.contains("no public address")),
                "the reason is kept for the log: {err}"
            );
        }
        assert_eq!(server.seen(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_callback_name_that_resolves_to_a_private_address_is_refused() {
        let target =
            LocalServer::answering(json_answer(&serde_json::json!({ "pr": "lnbc1" }))).await;
        let mut m = meta(1_000, 100_000_000, 0);
        m.callback = format!("https://callback.example:{}/cb", target.port);
        // The whole way, with a wallet that may be local: its callback may not be.
        let wallet =
            LocalServer::answering(json_answer(&serde_json::to_value(&m).unwrap())).await;
        let local = LnurlPayClient::build(true, Arc::new(ToLocalhost))
            .request_invoice(&format!("alice@127.0.0.1:{}", wallet.port), 5_000, None)
            .await;
        let public = LnurlPayClient::build(false, Arc::new(ToLocalhost))
            .request_invoice_with_metadata(&public_wallet(), &m, 5_000, None)
            .await;

        for answer in [local, public] {
            let err = answer.unwrap_err();
            assert!(
                matches!(&err, LnurlError::Network(e) if e.contains("no public address")),
                "{err}"
            );
        }
        assert_eq!(wallet.seen(), ["GET /.well-known/lnurlp/alice HTTP/1.1"]);
        assert_eq!(target.seen(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_client_for_local_wallets_allows_only_the_local_forms() {
        for domain in ["10.0.0.1", "192.168.1.1:8787", "169.254.169.254"] {
            let err = LnurlPayClient::new_allowing_local()
                .request_invoice(&format!("alice@{domain}"), 5_000, None)
                .await
                .expect_err(domain);
            assert!(
                matches!(err, LnurlError::ForbiddenUrl(_)),
                "{domain}: {err}"
            );
        }
    }

    /// Some wallets answer from another host than the one in the address, and their callback
    /// does the same.
    #[tokio::test]
    async fn a_wallet_may_redirect_the_metadata_and_the_callback() {
        let invoices =
            LocalServer::answering(json_answer(&serde_json::json!({ "pr": "lnbc1" }))).await;
        let callback = LocalServer::answering(redirect_to(&format!(
            "http://localhost:{}/invoice?id=7",
            invoices.port
        )))
        .await;
        let mut m = meta(1_000, 100_000_000, 40);
        m.callback = format!("http://127.0.0.1:{}/cb?creator=42", callback.port);
        let metadata =
            LocalServer::answering(json_answer(&serde_json::to_value(&m).unwrap())).await;
        let wallet = LocalServer::answering(redirect_to(&format!(
            "http://pay.wallet.test:{}/lnurlp/alice",
            metadata.port
        )))
        .await;

        let invoice = LnurlPayClient::build(true, Arc::new(ToLocalhost))
            .request_invoice(
                &format!("alice@127.0.0.1:{}", wallet.port),
                5_000,
                Some("thank you"),
            )
            .await
            .expect("both redirects are followed");

        assert_eq!(invoice.pr, "lnbc1");
        assert_eq!(metadata.seen(), ["GET /lnurlp/alice HTTP/1.1"]);
        assert_eq!(
            callback.seen(),
            ["GET /cb?creator=42&amount=5000&comment=thank+you HTTP/1.1"]
        );
        assert_eq!(invoices.seen(), ["GET /invoice?id=7 HTTP/1.1"]);
        // The next host learns nothing the first one was not told: above all not the address
        // that led to it, with the amount and the comment.
        assert_eq!(metadata.headers(), wallet.headers());
        assert_eq!(invoices.headers(), callback.headers());
    }

    /// The servers of the other tests are all local, so what a public wallet may do is tested
    /// on the rule itself.
    #[test]
    fn a_public_wallet_redirects_to_public_https_addresses_only() {
        let urls = |list: &[&str]| -> Vec<Url> { list.iter().map(|u| u.parse().unwrap()).collect() };
        for allow_local in [false, true] {
            let allowed = |previous: &[&str], next: &str| {
                check_redirect(&urls(previous), &next.parse().unwrap(), allow_local).is_ok()
            };
            for next in ["https://pay.example/a", "https://203.0.113.7:8443/a"] {
                assert!(allowed(&["https://wallet.example/a"], next), "{next}");
            }
            for next in [
                "http://pay.example/a",
                "https://alice@pay.example/a",
                "https://10.0.0.1/a",
                "https://[::1]/a",
                "https://localhost/a",
                "http://localhost/a",
                "http://127.0.0.1:8787/a",
                "http://wallet.test/a",
            ] {
                assert!(!allowed(&["https://wallet.example/a"], next), "{next}");
                // Nor after a local wallet has sent the caller to a public one.
                let through = ["http://localhost/a", "https://wallet.example/a"];
                assert!(!allowed(&through, next), "{next}");
            }
            assert_eq!(
                allowed(&["http://localhost/a"], "http://wallet.test/a"),
                allow_local
            );
        }
    }

    /// The last step of a chain that leaves this machine: the name is looked up, which happens
    /// only for a request that is being sent.
    #[tokio::test]
    async fn a_redirect_to_a_public_name_is_followed() {
        struct Asked(std::sync::Mutex<Vec<String>>);
        #[async_trait::async_trait]
        impl Lookup for Asked {
            async fn lookup(&self, host: &str) -> std::io::Result<Vec<std::net::IpAddr>> {
                self.0.lock().unwrap().push(host.to_string());
                Err(std::io::Error::other("no such name"))
            }
        }
        let asked = Arc::new(Asked(Default::default()));
        let wallet = LocalServer::answering(redirect_to("https://pay.example/a")).await;
        let err = LnurlPayClient::build(true, asked.clone())
            .fetch_metadata(&local_wallet(&wallet))
            .await
            .unwrap_err();
        assert!(matches!(err, LnurlError::Network(_)), "{err}");
        assert_eq!(*asked.0.lock().unwrap(), ["pay.example"]);
    }

    #[tokio::test]
    async fn three_redirects_are_followed_and_no_more() {
        for (redirects, followed) in [(3, true), (4, false)] {
            let last = LocalServer::answering(json_answer(
                &serde_json::to_value(meta(1_000, 100_000_000, 0)).unwrap(),
            ))
            .await;
            let mut next = last.port;
            let mut first = None;
            for _ in 0..redirects {
                let server =
                    LocalServer::answering(redirect_to(&format!("http://127.0.0.1:{next}/moved")))
                        .await;
                next = server.port;
                first = Some(server);
            }
            let answer = LnurlPayClient::new_allowing_local()
                .fetch_metadata(&local_wallet(&first.unwrap()))
                .await;
            if followed {
                answer.expect("three redirects");
                assert_eq!(last.seen().len(), 1);
            } else {
                let err = answer.unwrap_err();
                assert!(err.to_string().contains("too many redirects"), "{err}");
                assert_eq!(last.seen(), Vec::<String>::new());
            }
        }
    }

    #[tokio::test]
    async fn a_redirect_back_to_where_it_came_from_is_refused_without_a_request() {
        let wallet = LocalServer::answering(redirect_to("/moved")).await;
        let err = LnurlPayClient::new_allowing_local()
            .fetch_metadata(&local_wallet(&wallet))
            .await
            .unwrap_err();
        assert!(matches!(err, LnurlError::ForbiddenUrl(_)), "{err}");
        assert_eq!(
            wallet.seen(),
            [
                "GET /.well-known/lnurlp/alice HTTP/1.1",
                "GET /moved HTTP/1.1"
            ]
        );
    }

    /// The metadata and the callback of a local wallet that redirects both to `location`.
    async fn both_redirected_to(location: &str) -> [LnurlError; 2] {
        let wallet = LocalServer::answering(redirect_to(location)).await;
        let client = LnurlPayClient::build(true, Arc::new(ToLocalhost));
        let address = local_wallet(&wallet);
        let mut m = meta(1_000, 100_000_000, 0);
        m.callback = format!("http://127.0.0.1:{}/cb", wallet.port);
        let errors = [
            client.fetch_metadata(&address).await.unwrap_err(),
            client
                .request_invoice_with_metadata(&address, &m, 5_000, None)
                .await
                .unwrap_err(),
        ];
        assert_eq!(wallet.seen().len(), 2, "{location}");
        errors
    }

    #[tokio::test]
    async fn a_redirect_to_a_forbidden_address_is_refused_without_a_request() {
        let target = LocalServer::answering(json_answer(&serde_json::json!({}))).await;
        let port = target.port;
        for location in [
            format!("https://127.0.0.1:{port}/x"),
            format!("https://127.1:{port}/x"),
            format!("https://2130706433:{port}/x"),
            format!("https://localhost:{port}/x"),
            format!("https://[::1]:{port}/x"),
            format!("https://[::ffff:127.0.0.1]:{port}/x"),
            "http://10.0.0.1/x".to_string(),
            "https://10.0.0.1/x".to_string(),
            "https://169.254.169.254/x".to_string(),
            format!("http://wallet.example:{port}/x"),
            format!("https://alice@wallet.example:{port}/x"),
            format!("https://:secret@wallet.example:{port}/x"),
            format!("ftp://wallet.example:{port}/x"),
        ] {
            for err in both_redirected_to(&location).await {
                assert!(
                    matches!(err, LnurlError::ForbiddenUrl(_)),
                    "{location}: {err}"
                );
            }
        }
        // A name is judged by what it resolves to.
        for err in both_redirected_to(&format!("https://wallet.example:{port}/x")).await {
            assert!(
                matches!(&err, LnurlError::Network(e) if e.contains("no public address")),
                "{err}"
            );
        }
        assert_eq!(target.seen(), Vec::<String>::new());
    }

    /// The answer has no length and does not end: reading must stop at the limit, not at the
    /// deadline.
    #[tokio::test]
    async fn reading_stops_at_the_size_limit() {
        let mut answer = b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n".to_vec();
        answer.resize(64 * 1024 * 1024, b' ');
        let wallet = LocalServer::answering(answer).await;
        let address = local_wallet(&wallet);
        let client = LnurlPayClient::new_allowing_local();
        let err = client.fetch_metadata(&address).await.unwrap_err();
        assert!(err.to_string().contains("exceeds 262144 bytes"), "{err}");

        let mut m = meta(1_000, 100_000_000, 0);
        m.callback = format!("http://127.0.0.1:{}/cb", wallet.port);
        let err = client
            .request_invoice_with_metadata(&address, &m, 5_000, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("exceeds 16384 bytes"), "{err}");
    }

    #[tokio::test]
    async fn metadata_may_hold_the_largest_picture_of_the_standard() {
        let picture = "A".repeat(136_536);
        let mut m = meta(1_000, 100_000_000, 0);
        m.metadata = serde_json::json!([
            ["text/plain", "Sats for alice"],
            ["image/png;base64", picture],
        ])
        .to_string();
        let wallet = LocalServer::answering(json_answer(&serde_json::to_value(&m).unwrap())).await;
        let got = LnurlPayClient::new_allowing_local()
            .fetch_metadata(&local_wallet(&wallet))
            .await
            .expect("the picture fits");
        assert_eq!(got.metadata, m.metadata);
    }
}
