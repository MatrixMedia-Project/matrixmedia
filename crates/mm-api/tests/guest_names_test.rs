//! A share-link viewer has no account. The server seats each one under an internal name;
//! other people see a label: in the participant list and as the viewer's name in the LiveKit
//! room. A guest has no server on the operator's federation page.

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use std::collections::HashSet;

use api_server::{ApiServer, start, user};
use axum::http::StatusCode;
use base64::Engine as _;
use mm_core::types::{ParticipantRole, StreamId, UserId};
use mm_db::Database;
use mm_db::share_grants_db::{ShareType, insert_share_grant, new_share_grant_id};
use serde_json::{Value, json};

/// A stream watched by a member of its room and by three guests on one share link: two who
/// joined now, and a seat from before each browser got its own.
struct Watched {
    stream_id: String,
    member: String,
    grant: String,
    /// What the claims of the two guests' LiveKit tokens say.
    livekit: Vec<Value>,
}

async fn watched(s: &ApiServer) -> Watched {
    let (room, room_row) = s.room().await;
    let (host, member) = (user("host"), user("member"));
    s.joins(&member, &[room.as_str()]);
    let stream = s.stream(room_row, &host, None).await;
    sqlx::query("UPDATE mm_streams SET link_access = 'public' WHERE id = $1")
        .bind(&stream.id)
        .execute(&s.pool)
        .await
        .expect("open the stream to share links");
    let grant = new_share_grant_id();
    let expires = chrono::Utc::now() + chrono::Duration::hours(1);
    insert_share_grant(
        &s.pool,
        &grant,
        "stream",
        &stream.id,
        &host,
        expires,
        ShareType::ShareForAllFree,
    )
    .await
    .expect("share link");

    let sid = StreamId(stream.id.clone());
    for seat in [member.clone(), format!("guest:{grant}")] {
        s.db.add_participant(&sid, &UserId(seat), ParticipantRole::Viewer, None)
            .await
            .expect("seat");
    }
    let mut livekit = vec![];
    for _ in 0..2 {
        let path = format!("/streams/{}/public-join", stream.id);
        let (status, joined) = s
            .call("POST", &path, None, Some(json!({ "grant_id": grant })))
            .await;
        assert_eq!(status, StatusCode::OK, "{joined}");
        livekit.push(claims(
            joined["sfu_token"].as_str().expect("a LiveKit token"),
        ));
    }
    Watched {
        stream_id: stream.id,
        member,
        grant,
        livekit,
    }
}

/// The claims of a JWT, read without checking it.
fn claims(jwt: &str) -> Value {
    let payload = jwt.split('.').nth(1).expect("a JWT");
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .expect("base64url");
    serde_json::from_slice(&bytes).expect("claims")
}

/// The names in the participant list, as the member of the room gets it.
async fn listed(s: &ApiServer, w: &Watched) -> Vec<String> {
    let path = format!("/streams/{}/participants", w.stream_id);
    let (status, list) = s.call("GET", &path, Some(&w.member), None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let rows = list["participants"].as_array().expect("participants");
    rows.iter()
        .map(|p| p["user_id"].as_str().expect("user_id").to_string())
        .collect()
}

/// `guest-` and eight hex digits.
fn is_label(name: &str) -> bool {
    name.strip_prefix("guest-")
        .is_some_and(|tag| tag.len() == 8 && tag.chars().all(|c| c.is_ascii_hexdigit()))
}

#[tokio::test]
async fn the_participant_list_shows_a_label_for_each_guest() {
    let Some(s) = start().await else { return };
    let w = watched(&s).await;
    let names = listed(&s, &w).await;
    assert!(
        names.iter().all(|n| !n.contains(&w.grant)),
        "guests are listed under a label: {names:?}"
    );
    assert_eq!(names.len(), 4, "{names:?}");
    assert!(
        names.contains(&w.member),
        "a member keeps their name: {names:?}"
    );
    let labels: HashSet<_> = names.iter().filter(|n| is_label(n)).collect();
    assert_eq!(labels.len(), 3, "one label per guest: {names:?}");
    // The same guest has the same label the next time.
    assert_eq!(listed(&s, &w).await, names);

    // What is stored stays as it is: a link's seats are found by the id in their names.
    let seats =
        s.db.list_participants(&StreamId(w.stream_id.clone()))
            .await
            .expect("seats");
    let of_the_link = seats
        .iter()
        .filter(|p| p.user_id.starts_with(&format!("guest:{}", w.grant)));
    assert_eq!(of_the_link.count(), 3);
}

/// LiveKit shows the identity and the name of every participant to all the others.
#[tokio::test]
async fn the_livekit_room_shows_a_label_for_each_guest() {
    let Some(s) = start().await else { return };
    let w = watched(&s).await;
    let names = listed(&s, &w).await;
    for token in &w.livekit {
        assert!(
            !token.to_string().contains(&w.grant),
            "a guest's token carries the label: {token}"
        );
        let identity = token["sub"].as_str().expect("an identity");
        let same = names
            .iter()
            .filter(|n| is_label(n) && identity.starts_with(n.as_str()));
        assert_eq!(
            same.count(),
            1,
            "{identity} is one of the listed guests: {names:?}"
        );
    }
    // LiveKit disconnects a participant when another one joins under the same identity.
    assert_ne!(w.livekit[0]["sub"], w.livekit[1]["sub"]);
}

#[tokio::test]
async fn a_guest_is_not_counted_as_a_viewer_from_another_server() {
    let Some(s) = start().await else { return };
    let w = watched(&s).await;
    let (status, page) = s.admin_get("/platform/federation").await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(
        !page.to_string().contains(&w.grant),
        "a guest has no server: {page}"
    );
    let servers = page["remote_servers"].as_array().expect("remote_servers");
    assert!(
        servers.iter().any(|r| r["server"] == "hs"),
        "members still are: {page}"
    );
}
