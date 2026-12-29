//! The public price page of mempool.space. It needs no key and no account.
//!
//! An answer in another form is read as "no answer", never as another price.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::DateTime;
use mm_core::ssrf::{Lookup, PublicResolver, SystemLookup, error_chain, read_capped};
use reqwest::redirect::Policy;
use reqwest::{Client, StatusCode};
use serde_json::{Number, Value};

use super::{Price, PricePage};

const URL: &str = "https://mempool.space/api/v1/prices";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(4);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// The answer is well under 1 KB.
const MAX_ANSWER_BYTES: usize = 16 * 1024;
/// Says what is asking, not who runs it nor which release it is.
const CLIENT_NAME: &str = "matrixmedia-server";

pub(super) fn page() -> Arc<dyn PricePage> {
    Arc::new(Page {
        url: URL,
        http: client(Arc::new(SystemLookup), true),
    })
}

struct Page {
    url: &'static str,
    http: Client,
}

#[async_trait]
impl PricePage for Page {
    async fn price(&self) -> Result<Price, String> {
        let answer = self
            .http
            .get(self.url)
            .send()
            .await
            .map_err(|e| error_chain(&e))?;
        if answer.status() != StatusCode::OK {
            return Err(format!("HTTP {}", answer.status()));
        }
        let body = read_capped(answer, MAX_ANSWER_BYTES).await?;
        let body = serde_json::from_slice(&body).map_err(|_| "the answer is not JSON")?;
        read(&body).ok_or_else(|| "the answer has no dollar price with its time".to_owned())
    }
}

/// `{"time": <seconds since 1970>, "USD": <dollars for one bitcoin>, "EUR": …}`
fn read(answer: &Value) -> Option<Price> {
    Some(Price {
        usd_cents: cents(answer.get("USD")?.as_number()?)?,
        at: DateTime::from_timestamp(answer.get("time")?.as_i64()?, 0)?,
    })
}

/// `public` is off only in tests, whose page is on this computer.
fn client(lookup: Arc<dyn Lookup>, public: bool) -> Client {
    Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .connect_timeout(CONNECT_TIMEOUT)
        .user_agent(CLIENT_NAME)
        .https_only(public)
        // The page answers in one step. If it sends us elsewhere it has moved or is blocked.
        .redirect(Policy::none())
        .dns_resolver(Arc::new(PublicResolver::new(lookup, |_| false)))
        // A proxy from HTTP(S)_PROXY / ALL_PROXY would resolve the name itself.
        .no_proxy()
        .build()
        .expect("reqwest client builds with default config")
}

/// Dollars in cents. Fractions of a cent are cut. The page writes -1 for "not known".
fn cents(dollars: &Number) -> Option<i64> {
    let text = dollars.to_string();
    let (whole, fraction) = text.split_once('.').unwrap_or((&text, "0"));
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(whole) || !digits(fraction) {
        return None;
    }
    let fraction: i64 = format!("{fraction}0")[..2].parse().ok()?;
    whole
        .parse::<i64>()
        .ok()?
        .checked_mul(100)?
        .checked_add(fraction)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::net::{IpAddr, Ipv4Addr};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn price(usd_cents: i64) -> Price {
        Price {
            usd_cents,
            at: "2026-12-29T22:20:00Z".parse().unwrap(),
        }
    }

    #[test]
    fn the_answer_is_read_at_its_dollar_price_and_its_time() {
        for (dollars, usd_cents) in [
            (json!(48_181), 4_818_100),
            (json!(49_080.1), 4_908_010),
            (json!(49_080.129), 4_908_012),
            (json!(49_080.07), 4_908_007),
            (json!(0.29), 29),
        ] {
            let answer = json!({ "time": 1_798_582_800, "USD": dollars, "EUR": 45_000 });
            assert_eq!(read(&answer), Some(price(usd_cents)), "{answer}");
        }
    }

    #[test]
    fn an_answer_in_another_form_is_no_price() {
        for answer in [
            json!({}),
            json!([]),
            json!(null),
            json!({ "time": 1_798_582_800, "EUR": 45_000 }),
            json!({ "time": 1_798_582_800, "USD": null }),
            json!({ "time": 1_798_582_800, "USD": -1 }),
            json!({ "time": 1_798_582_800, "USD": 1e300 }),
            json!({ "time": 1_798_582_800, "USD": "48181" }),
            json!({ "time": 1_798_582_800, "USD": [48_181] }),
            json!({ "time": 1_798_582_800, "USD": u64::MAX }),
            json!({ "USD": 48_181 }),
            json!({ "time": "now", "USD": 48_181 }),
            json!({ "time": i64::MAX, "USD": 48_181 }),
        ] {
            assert_eq!(read(&answer), None, "{answer}");
        }
    }

    struct ToLocalhost;

    #[async_trait]
    impl Lookup for ToLocalhost {
        async fn lookup(&self, _: &str) -> std::io::Result<Vec<IpAddr>> {
            Ok(vec![Ipv4Addr::LOCALHOST.into()])
        }
    }

    /// A page on this computer that gives `answer` once. Returns what it was asked.
    async fn ask(answer: String) -> (Result<Price, String>, String) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/price", listener.local_addr().unwrap());
        let asked = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = socket.read(&mut buf).await.unwrap();
            let _ = socket.write_all(answer.as_bytes()).await;
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
        let page = Page {
            url: url.leak(),
            http: client(Arc::new(SystemLookup), false),
        };
        let price = page.price().await;
        (price, asked.await.unwrap())
    }

    fn http(status: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    const GOOD: &str = r#"{"time":1798582800,"USD":49080}"#;

    #[tokio::test]
    async fn the_page_hears_nothing_but_the_question() {
        let (answer, asked) = ask(http("200 OK", GOOD)).await;
        assert_eq!(answer, Ok(price(4_908_000)));
        let mut lines = asked.trim_end().lines();
        assert_eq!(lines.next(), Some("GET /price HTTP/1.1"));
        let mut headers: Vec<String> = lines.map(str::to_ascii_lowercase).collect();
        headers.retain(|h| !h.starts_with("host: 127.0.0.1:"));
        headers.sort();
        assert_eq!(headers, ["accept: */*", "user-agent: matrixmedia-server"]);
    }

    #[tokio::test]
    async fn anything_but_a_plain_answer_is_an_error() {
        let long = format!(
            r#"{{"time":1798582800,"USD":49080,"more":"{}"}}"#,
            "x".repeat(MAX_ANSWER_BYTES)
        );
        let elsewhere =
            "HTTP/1.1 302 Found\r\nlocation: http://127.0.0.1:9/\r\ncontent-length: 0\r\n\r\n";
        for (answer, why) in [
            (http("502 Bad Gateway", GOOD), "HTTP 502"),
            (http("429 Too Many Requests", GOOD), "HTTP 429"),
            (elsewhere.to_owned(), "HTTP 302"),
            (http("200 OK", &long), "exceeds"),
            (http("200 OK", "<html>"), "not JSON"),
            (http("200 OK", r#"{"EUR":45000}"#), "no dollar price"),
        ] {
            let error = ask(answer).await.0.unwrap_err();
            assert!(error.contains(why), "{why}: {error}");
        }
    }

    #[tokio::test]
    async fn only_public_https_addresses_are_called() {
        assert!(URL.starts_with("https://"));
        for (url, why) in [
            ("https://page.example/price", "no public address"),
            ("http://page.example/price", "scheme"),
        ] {
            let page = Page {
                url,
                http: client(Arc::new(ToLocalhost), true),
            };
            let error = page.price().await.unwrap_err();
            assert!(error.to_lowercase().contains(why), "{url}: {error}");
        }
    }
}
