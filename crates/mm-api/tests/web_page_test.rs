//! The web page of a person (mm-api's `web_page`), through the real routes and a real Postgres
//! (`just test-db`). On a server without payments: the field does not need them.

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use api_server::{ApiServer, start_without_payments, user};
use axum::http::StatusCode;
use serde_json::{Value, json};

macro_rules! server_or_skip {
    () => {{
        let Some(server) = start_without_payments(|_| {}, |_| {}).await else {
            eprintln!("MM_DATABASE_URL not set, skipping");
            return;
        };
        server
    }};
}

/// What everybody sees, without a login.
async fn shown(s: &ApiServer, who: &str) -> Value {
    let path = format!("/creators/{}/web-page", urlencoding::encode(who));
    let (status, body) = s.call("GET", &path, None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["web_page"].clone()
}

async fn enter(s: &ApiServer, who: &str, url: &str) -> (StatusCode, Value) {
    s.call("PUT", "/me/web-page", Some(who), Some(json!({ "url": url }))).await
}

#[tokio::test]
async fn somebody_names_changes_and_removes_their_page() {
    let s = server_or_skip!();
    let (nova, other) = (user("nova"), user("other"));
    assert_eq!(shown(&s, &nova).await, Value::Null);
    let (status, body) = s.call("GET", "/me/web-page", Some(&nova), None).await;
    assert_eq!((status, body), (StatusCode::OK, json!({ "web_page": null })));

    let page = json!({ "url": "https://nova.example/", "site": "nova.example" });
    let (status, body) = enter(&s, &nova, "  https://Nova.example ").await;
    assert_eq!((status, &body["web_page"]), (StatusCode::OK, &page), "{body}");
    assert_eq!(shown(&s, &nova).await, page);
    let (_, own) = s.call("GET", "/me/web-page", Some(&nova), None).await;
    assert_eq!(own["web_page"], page);
    assert_eq!(shown(&s, &other).await, Value::Null, "somebody else's");

    enter(&s, &nova, "https://shows.example/nova").await;
    assert_eq!(shown(&s, &nova).await["site"], "shows.example");

    let (status, body) = enter(&s, &nova, "").await;
    assert_eq!((status, body), (StatusCode::OK, json!({ "web_page": null })));
    assert_eq!(shown(&s, &nova).await, Value::Null);
}

#[tokio::test]
async fn a_wrong_address_changes_nothing() {
    let s = server_or_skip!();
    let nova = user("nova");
    enter(&s, &nova, "https://nova.example/").await;
    for wrong in ["http://nova.example", "nova.example", "https://a@evil.example", "javascript:alert(1)"] {
        let (status, body) = enter(&s, &nova, wrong).await;
        assert_eq!((status, &body["error"]), (StatusCode::BAD_REQUEST, &json!("MM_INVALID_REQUEST")), "{wrong}");
    }
    let (status, _) = s.call("PUT", "/me/web-page", Some(&nova), Some(json!({}))).await;
    assert!(status.is_client_error(), "without an address nothing is removed: {status}");
    assert_eq!(shown(&s, &nova).await["url"], "https://nova.example/");
}

#[tokio::test]
async fn only_the_person_changes_it() {
    let s = server_or_skip!();
    let (status, _) = s.call("GET", "/me/web-page", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let new = Some(json!({ "url": "https://nova.example/" }));
    let (status, _) = s.call("PUT", "/me/web-page", None, new).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn nobody_sees_the_page_of_somebody_who_is_suspended() {
    let s = server_or_skip!();
    let nova = user("nova");
    enter(&s, &nova, "https://nova.example/").await;
    let suspend = async |on| {
        mm_db::moderation_db::set_user_suspended(&s.pool, &nova, on, "@mod:hs", "test").await.unwrap();
    };
    suspend(true).await;
    assert_eq!(shown(&s, &nova).await, Value::Null);
    suspend(false).await;
    assert_eq!(shown(&s, &nova).await["site"], "nova.example");
}
