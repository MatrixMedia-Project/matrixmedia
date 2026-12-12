//! Browser landing pages for the end of a Stripe-hosted flow.
//!
//! When a hosted flow ends, Stripe sends the browser (an Android Custom Tab,
//! iOS Safari) to a URL we gave it: a Checkout session's `success_url` /
//! `cancel_url`, or a Connect account link's `return_url` / `refresh_url`. The
//! apps never read these pages: they open the flow, wait for the user to come
//! back, and re-read state. So a page only tells the user to return to the app,
//! and changes nothing — webhooks settle the outcome (`checkout.session.completed`
//! for a payment, `account.updated` for onboarding).
//!
//! The pages live under `/_mm/client/v1` because that is the one prefix that
//! reaches mm-core in every deployment: the compose stack's Traefik sends any
//! path outside `/_mm`, `/mm/v1`, `/livekit` and `/lk-jwt` to Synapse, and the
//! Helm ingress sends everything to mm-core. The old
//! `{public_url}/subscriptions/{id}/success` and
//! `{public_url}/creator/onboard/return` were answered by Synapse with a 404.

use axum::{
    Router,
    extract::State,
    http::header,
    response::{Html, IntoResponse},
    routing::get,
};
use mm_core::config_handle::ConfigHandle;
use uuid::Uuid;

/// Where the pages are served. The URLs handed to Stripe are built from these
/// too, so they and the routes below cannot drift apart.
const CHECKOUT_PATH: &str = "/_mm/client/v1/checkout";
const ONBOARDING_PATH: &str = "/_mm/client/v1/onboarding";

/// What a checkout session pays for.
#[derive(Debug, Clone, Copy)]
pub enum CheckoutKind {
    Donation,
    Subscription,
    /// Share-link Lightning paywall (V059). Lightning checkouts never
    /// redirect here — the URLs only satisfy the provider request
    /// shape — so no return page is registered for this segment.
    Paywall,
}

impl CheckoutKind {
    fn segment(self) -> &'static str {
        match self {
            Self::Donation => "donations",
            Self::Subscription => "subscriptions",
            Self::Paywall => "paywall",
        }
    }
}

/// The checkout session's `success_url`; `public_url` is `server.public_url`.
pub fn checkout_success_url(public_url: &str, kind: CheckoutKind, id: Uuid) -> String {
    checkout_url(public_url, kind, id, "success")
}

/// The checkout session's `cancel_url`; `public_url` is `server.public_url`.
pub fn checkout_cancel_url(public_url: &str, kind: CheckoutKind, id: Uuid) -> String {
    checkout_url(public_url, kind, id, "cancel")
}

fn checkout_url(public_url: &str, kind: CheckoutKind, id: Uuid, outcome: &str) -> String {
    format!(
        "{}{CHECKOUT_PATH}/{}/{id}/{outcome}",
        public_url.trim_end_matches('/'),
        kind.segment()
    )
}

/// The account link's `return_url`: where Stripe sends the creator on leaving
/// onboarding, finished or not.
pub fn onboarding_return_url(public_url: &str) -> String {
    format!(
        "{}{ONBOARDING_PATH}/return",
        public_url.trim_end_matches('/')
    )
}

/// The account link's `refresh_url`: where Stripe sends the creator when the
/// link has expired or was already used.
pub fn onboarding_refresh_url(public_url: &str) -> String {
    format!(
        "{}{ONBOARDING_PATH}/refresh",
        public_url.trim_end_matches('/')
    )
}

/// The landing pages, already mounted at their full paths.
///
/// Gets the read-only config handle, never `SharedState`: a page has no way to
/// read or write a payment or a creator profile, only to read the operator's
/// terms links. The id in a checkout path is there for
/// the access log only; the handlers never look at it, so the pages cannot be
/// used to probe which ids exist.
pub fn router(config: ConfigHandle) -> Router {
    Router::new()
        .nest(
            CHECKOUT_PATH,
            Router::new()
                .route("/donations/{id}/success", get(checkout_success))
                .route("/donations/{id}/cancel", get(checkout_cancel))
                .route("/subscriptions/{id}/success", get(subscription_success))
                .route("/subscriptions/{id}/cancel", get(subscription_cancel)),
        )
        .nest(
            ONBOARDING_PATH,
            Router::new()
                .route("/return", get(onboarding_return))
                .route("/refresh", get(onboarding_refresh)),
        )
        .with_state(config)
}

const SUCCESS_MESSAGE: &str =
    "You can close this page and return to the app. The app can take a few seconds to update.";
const CANCEL_MESSAGE: &str = "You can close this page and return to the app.";

async fn checkout_success() -> impl IntoResponse {
    page("Payment received", SUCCESS_MESSAGE, None)
}

async fn checkout_cancel() -> impl IntoResponse {
    page("Checkout cancelled", CANCEL_MESSAGE, None)
}

/// The subscriber terms, as the operator currently publishes them.
fn subscriber_link(config: &ConfigHandle) -> Option<(&'static str, String)> {
    crate::legal::terms_links(&config.load().monetization)
        .subscriber_terms_url
        .map(|url| ("Subscriber terms", url))
}

/// The creator terms, as the operator currently publishes them.
fn creator_link(config: &ConfigHandle) -> Option<(&'static str, String)> {
    crate::legal::terms_links(&config.load().monetization)
        .creator_terms_url
        .map(|url| ("Creator terms", url))
}

async fn subscription_success(State(config): State<ConfigHandle>) -> impl IntoResponse {
    page(
        "Payment received",
        SUCCESS_MESSAGE,
        subscriber_link(&config),
    )
}

async fn subscription_cancel(State(config): State<ConfigHandle>) -> impl IntoResponse {
    page(
        "Checkout cancelled",
        CANCEL_MESSAGE,
        subscriber_link(&config),
    )
}

/// Stripe returns here whether or not onboarding is complete, so the page
/// claims neither; `account.updated` decides.
async fn onboarding_return(State(config): State<ConfigHandle>) -> impl IntoResponse {
    page(
        "Payout setup saved",
        "You can close this page and return to the app. If Stripe still needs details, you can finish setup from the app.",
        creator_link(&config),
    )
}

/// Account links are single-use. Stripe's suggestion is to mint a new one here
/// and redirect, but this browser carries no MatrixMedia session to mint it
/// for — so the creator restarts from the app, where `POST /creator/onboard`
/// hands out a fresh link for the existing account.
async fn onboarding_refresh(State(config): State<ConfigHandle>) -> impl IntoResponse {
    page(
        "Setup link expired",
        "This link has expired or was already used. Return to the app and open payout setup again to continue.",
        creator_link(&config),
    )
}

/// Escapes text for an HTML body or a quoted attribute.
fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// `link` is (label, published URL); the URL is escaped here.
fn page(title: &str, message: &str, link: Option<(&str, String)>) -> impl IntoResponse {
    let link = link
        .map(|(label, url)| format!("\n<p><a href=\"{}\">{label}</a></p>", escape_html(&url)))
        .unwrap_or_default();
    (
        [
            (header::CACHE_CONTROL, "no-store"),
            // Served from the API origin: allow nothing but the inline style.
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; style-src 'unsafe-inline'",
            ),
        ],
        Html(format!(
            r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="robots" content="noindex">
<title>{title} · MatrixMedia</title>
<style>
:root {{ color-scheme: light dark; }}
body {{ margin: 0; min-height: 100vh; box-sizing: border-box; padding: 24px; display: grid; place-items: center; text-align: center; font: 17px/1.5 system-ui, -apple-system, sans-serif; }}
h1 {{ margin: 0 0 8px; font-size: 1.5rem; }}
p {{ margin: 0; opacity: 0.75; }}
</style>
</head>
<body>
<main>
<h1>{title}</h1>
<p>{message}</p>{link}
</main>
</body>
</html>
"#
        )),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use mm_core::config::Config;
    use tower::ServiceExt;

    const PUBLIC_URL: &str = "https://matrix.example.org";

    const CREATOR_TERMS: &str = "https://steegler.com/creator-terms.html";
    const SUBSCRIBER_TERMS: &str = "https://steegler.com/subscriber-terms.html";

    fn handle(creator: Option<&str>, subscriber: Option<&str>) -> ConfigHandle {
        let mut c = Config::default();
        c.monetization.creator_terms_url = creator.map(str::to_owned);
        c.monetization.subscriber_terms_url = subscriber.map(str::to_owned);
        ConfigHandle::new(c)
    }

    async fn page_body(h: ConfigHandle, path: &str) -> String {
        let resp = router(h)
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{path}");
        let body = to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        String::from_utf8(body.to_vec()).unwrap()
    }

    async fn get_page(path: &str) -> (StatusCode, axum::http::HeaderMap, String) {
        let resp = router(handle(None, None))
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        (status, headers, String::from_utf8(body.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn every_url_handed_to_stripe_is_served() {
        let id = Uuid::new_v4();
        let mut pages = vec![
            (onboarding_return_url(PUBLIC_URL), "Payout setup saved"),
            (onboarding_refresh_url(PUBLIC_URL), "Setup link expired"),
        ];
        for kind in [CheckoutKind::Donation, CheckoutKind::Subscription] {
            pages.push((
                checkout_success_url(PUBLIC_URL, kind, id),
                "Payment received",
            ));
            pages.push((
                checkout_cancel_url(PUBLIC_URL, kind, id),
                "Checkout cancelled",
            ));
        }

        for (url, heading) in pages {
            let path = url.strip_prefix(PUBLIC_URL).unwrap();
            // The edge proxy only sends /_mm/client/** (and a few others) to
            // mm-core; everything else on this host goes to Synapse.
            assert!(
                path.starts_with("/_mm/client/"),
                "{url} would not reach mm-core"
            );

            let (status, headers, body) = get_page(path).await;
            assert_eq!(status, StatusCode::OK, "{url}");
            assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
            assert_eq!(headers[header::CACHE_CONTROL], "no-store");
            assert!(
                body.contains(&format!("<h1>{heading}</h1>")),
                "{url}: {body}"
            );
            assert!(
                body.to_lowercase().contains("return to the app"),
                "{url}: {body}"
            );
        }
    }

    #[test]
    fn a_trailing_slash_on_public_url_is_not_doubled() {
        let id = Uuid::nil();
        assert_eq!(
            checkout_success_url(
                "https://matrix.example.org/",
                CheckoutKind::Subscription,
                id
            ),
            format!("https://matrix.example.org/_mm/client/v1/checkout/subscriptions/{id}/success"),
        );
        assert_eq!(
            onboarding_return_url("https://matrix.example.org/"),
            "https://matrix.example.org/_mm/client/v1/onboarding/return",
        );
    }

    #[tokio::test]
    async fn only_the_known_outcomes_are_pages() {
        let id = Uuid::new_v4();
        for path in [
            format!("{CHECKOUT_PATH}/subscriptions/{id}/refund"),
            format!("{CHECKOUT_PATH}/tiers/{id}/success"),
            format!("{ONBOARDING_PATH}/complete"),
        ] {
            let (status, _, _) = get_page(&path).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        }
    }

    #[tokio::test]
    async fn the_pages_are_read_only() {
        for path in [
            checkout_success_url("", CheckoutKind::Subscription, Uuid::new_v4()),
            onboarding_return_url(""),
        ] {
            let resp = router(handle(None, None))
                .oneshot(Request::post(&path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED, "{path}");
        }
    }

    #[tokio::test]
    async fn subscription_pages_link_the_subscriber_terms() {
        let id = Uuid::new_v4();
        for url in [
            checkout_success_url("", CheckoutKind::Subscription, id),
            checkout_cancel_url("", CheckoutKind::Subscription, id),
        ] {
            let body = page_body(handle(Some(CREATOR_TERMS), Some(SUBSCRIBER_TERMS)), &url).await;
            assert!(
                body.contains(
                    r#"<a href="https://steegler.com/subscriber-terms.html">Subscriber terms</a>"#
                ),
                "{url}: {body}"
            );
            assert!(!body.contains("Creator terms"), "{url}");
        }
    }

    #[tokio::test]
    async fn onboarding_pages_link_the_creator_terms() {
        for url in [onboarding_return_url(""), onboarding_refresh_url("")] {
            let body = page_body(handle(Some(CREATOR_TERMS), Some(SUBSCRIBER_TERMS)), &url).await;
            assert!(
                body.contains(
                    r#"<a href="https://steegler.com/creator-terms.html">Creator terms</a>"#
                ),
                "{url}: {body}"
            );
            assert!(!body.contains("Subscriber terms"), "{url}");
        }
    }

    #[tokio::test]
    async fn donation_pages_carry_no_terms_link() {
        let id = Uuid::new_v4();
        for url in [
            checkout_success_url("", CheckoutKind::Donation, id),
            checkout_cancel_url("", CheckoutKind::Donation, id),
        ] {
            let body = page_body(handle(Some(CREATOR_TERMS), Some(SUBSCRIBER_TERMS)), &url).await;
            assert!(!body.contains("<a "), "{url}");
        }
    }

    #[tokio::test]
    async fn no_link_when_unset() {
        let body = page_body(
            handle(None, Some("  ")),
            &checkout_success_url("", CheckoutKind::Subscription, Uuid::nil()),
        )
        .await;
        assert!(!body.contains("<a "));
        assert!(!body.contains("Subscriber terms"));
    }

    #[tokio::test]
    async fn a_hostile_url_is_dropped_or_escaped() {
        let h = handle(
            Some("javascript:alert(1)"),
            Some("https://example.org/t?a=1&b=\"><script>x</script>"),
        );
        let onboarding = page_body(h.clone(), &onboarding_return_url("")).await;
        assert!(!onboarding.contains("<a "));
        assert!(!onboarding.contains("javascript:"));
        let sub = page_body(
            h,
            &checkout_success_url("", CheckoutKind::Subscription, Uuid::nil()),
        )
        .await;
        assert!(
            sub.contains(
                r#"href="https://example.org/t?a=1&amp;b=%22%3E%3Cscript%3Ex%3C/script%3E""#
            ),
            "{sub}"
        );
        assert!(!sub.contains("<script>"));
    }

    #[tokio::test]
    async fn the_link_follows_a_live_change() {
        let h = handle(None, None);
        let app = router(h.clone());
        let mut c = (*h.load()).clone();
        c.monetization.creator_terms_url = Some(CREATOR_TERMS.to_owned());
        h.store(c);
        let resp = app
            .oneshot(
                Request::get(onboarding_return_url(""))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = String::from_utf8(
            to_bytes(resp.into_body(), 64 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(body.contains("Creator terms"), "{body}");
    }
}
