//! Links to the operator's creator and subscriber terms.
//!
//! Public; the URLs are operator-set settings, re-read per request.

use axum::{Json, Router, extract::State, routing::get};
use mm_core::config::MonetizationConfig;
use mm_core::config_handle::ConfigHandle;
use serde::Serialize;

/// The published terms links. `None` serializes as `null`, never skipped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TermsLinks {
    pub creator_terms_url: Option<String>,
    pub subscriber_terms_url: Option<String>,
}

/// Only a valid http(s) URL with a host and no credentials is published; the
/// env-set values are not validated at load time, so this is the gate.
pub(crate) fn published_url(raw: Option<&str>) -> Option<String> {
    let url = url::Url::parse(raw?.trim()).ok()?;
    let ok = matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some_and(|h| !h.is_empty())
        && url.username().is_empty()
        && url.password().is_none();
    ok.then(|| url.as_str().to_owned())
}

pub fn terms_links(m: &MonetizationConfig) -> TermsLinks {
    TermsLinks {
        creator_terms_url: published_url(m.creator_terms_url.as_deref()),
        subscriber_terms_url: published_url(m.subscriber_terms_url.as_deref()),
    }
}

async fn get_legal(State(config): State<ConfigHandle>) -> Json<TermsLinks> {
    Json(terms_links(&config.load().monetization))
}

/// `GET /legal`, unauthenticated; reads the handle on every request.
pub fn routes(config: ConfigHandle) -> Router {
    Router::new()
        .route("/legal", get(get_legal))
        .with_state(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Router,
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use mm_core::config::Config;
    use mm_core::config_handle::ConfigHandle;
    use tower::ServiceExt;

    const CREATOR: &str = "https://steegler.com/creator-terms.html";
    const SUBSCRIBER: &str = "https://steegler.com/subscriber-terms.html";

    fn handle(creator: Option<&str>, subscriber: Option<&str>) -> ConfigHandle {
        let mut c = Config::default();
        c.monetization.creator_terms_url = creator.map(str::to_owned);
        c.monetization.subscriber_terms_url = subscriber.map(str::to_owned);
        ConfigHandle::new(c)
    }

    async fn get_json(app: Router) -> (StatusCode, serde_json::Value) {
        let resp = app
            .oneshot(Request::get("/legal").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let body = to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    #[test]
    fn unset_and_blank_urls_are_null() {
        let h = handle(None, Some("   "));
        assert_eq!(
            terms_links(&h.load().monetization),
            TermsLinks {
                creator_terms_url: None,
                subscriber_terms_url: None
            }
        );
        assert_eq!(published_url(Some("")), None);
    }

    #[test]
    fn only_http_urls_are_published() {
        for bad in [
            "javascript:alert(1)",
            "data:text/html,<b>x</b>",
            "ftp://example.org/t",
            "not a url",
            "https://user:pw@example.org/t",
            "https://",
        ] {
            assert_eq!(published_url(Some(bad)), None, "{bad}");
        }
        assert_eq!(
            published_url(Some(" https://steegler.com/creator-terms.html ")).as_deref(),
            Some(CREATOR)
        );
        assert_eq!(
            published_url(Some("https://example.org/a\"b<c>")).as_deref(),
            Some("https://example.org/a%22b%3Cc%3E")
        );
    }

    #[tokio::test]
    async fn get_legal_answers_both_keys_without_auth() {
        let (status, body) = get_json(routes(handle(Some(CREATOR), None))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            serde_json::json!({ "creator_terms_url": CREATOR, "subscriber_terms_url": null })
        );
    }

    #[tokio::test]
    async fn a_saved_change_is_served_without_a_restart() {
        let h = handle(None, None);
        let app = routes(h.clone());
        let mut c = (*h.load()).clone();
        c.monetization.subscriber_terms_url = Some(SUBSCRIBER.to_owned());
        h.store(c);
        let (_, body) = get_json(app).await;
        assert_eq!(body["subscriber_terms_url"], SUBSCRIBER);
    }
}
