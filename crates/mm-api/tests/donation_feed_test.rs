//! `GET /streams/{id}/donations`: who gave what on a stream, with their message. It is for the
//! people who may see the stream. The host reads each donor's Matrix id, which the apps add
//! up a person's donations by; everybody else reads only the name in it.

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use api_server::{ApiServer, start_with, user};
use axum::http::StatusCode;
use mm_core::types::{ParticipantRole, StreamId, UserId};
use mm_db::Database;
use serde_json::Value;

/// A donation of `cents` that went through.
async fn donation(s: &ApiServer, stream_id: &str, donor: &str, host: &str, cents: i64) {
    sqlx::query(
        "INSERT INTO mm_donations (id, stream_id, donor_user_id, recipient_user_id, amount_cents,
                                   currency, message, tier, pin_duration_secs, status, idempotency_key)
         VALUES (gen_random_uuid(), $1, $2, $3, $4, 'usd', 'thanks', 'blue', 60, 'succeeded',
                 gen_random_uuid()::text)",
    )
    .bind(stream_id)
    .bind(donor)
    .bind(host)
    .bind(cents)
    .execute(&s.pool)
    .await
    .expect("store a donation");
}

/// The names and amounts in a feed, newest first.
fn donors(feed: &Value) -> Vec<(String, i64)> {
    feed["donations"]
        .as_array()
        .unwrap_or_else(|| panic!("no feed: {feed}"))
        .iter()
        .map(|d| {
            (d["donor_display_name"].as_str().unwrap().to_string(), d["amount_cents"].as_i64().unwrap())
        })
        .collect()
}

#[tokio::test]
async fn the_donations_of_a_stream_are_for_the_people_who_may_see_it() {
    let Some(s) = start_with(|c| c.monetization.donations_enabled = true).await else { return };
    let (room, room_row) = s.room().await;
    let (host, donor, member, outsider) =
        (user("host"), user("donor"), user("member"), user("outsider"));
    for who in [&donor, &member] {
        s.joins(who, &[room.as_str()]);
    }
    s.joins(&outsider, &["!elsewhere:hs"]);
    let stream = s.stream(room_row, &host, None).await;
    donation(&s, &stream.id, &donor, &host, 500).await;
    // Same name on another homeserver: two people, and only the host can tell them apart.
    let namesake = donor.replace(":hs", ":other.example:8448");
    donation(&s, &stream.id, &namesake, &host, 700).await;
    let path = format!("/streams/{}/donations", stream.id);

    let (status, body) = s.call("GET", &path, None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "without a login: {body}");

    for (who, path) in [(&outsider, path.as_str()), (&member, "/streams/no-such-stream/donations")] {
        let (status, body) = s.call("GET", path, Some(who), None).await;
        assert_eq!((status, body["error"].as_str()), (StatusCode::NOT_FOUND, Some("MM_NOT_FOUND")), "{body}");
        assert!(!body.to_string().contains("thanks"), "{body}");
    }

    let (status, body) = s.call("GET", &path, Some(&host), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(donors(&body), [(namesake.clone(), 700), (donor.clone(), 500)], "the host");

    let name = donor.trim_start_matches('@').trim_end_matches(":hs").to_string();
    for who in [&member, &donor] {
        let (status, body) = s.call("GET", &path, Some(who), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(donors(&body), [(name.clone(), 700), (name.clone(), 500)], "{who}");
        assert!(!body.to_string().contains(":other.example"), "{body}");
        assert_eq!(body["donations"][0]["message"], "thanks", "the rest is unchanged: {body}");
    }

    // The operator's list is a route of its own.
    let (status, body) = s.admin_get("/donations").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.to_string().contains(&namesake), "the operator reads whole ids");
}

/// Every viewer asks for the donations every few seconds, so the homeserver is asked about them
/// only once in a while. That they have a seat in the stream does not matter: they keep it when
/// they are no longer in the room.
#[tokio::test]
async fn somebody_who_polls_is_not_looked_up_every_time() {
    let Some(s) = start_with(|c| c.monetization.donations_enabled = true).await else { return };
    let (room, room_row) = s.room().await;
    let (viewer, neighbour) = (user("viewer"), user("neighbour"));
    let stream = s.stream(room_row, &user("host"), None).await;
    let (_, other_row) = s.room().await;
    let elsewhere = s.stream(other_row, &user("host"), None).await;
    let id = StreamId(stream.id.clone());
    let who = UserId(viewer.clone());
    s.db.add_participant(&id, &who, ParticipantRole::Viewer, None).await.expect("a seat");
    // The answer, and how often the homeserver was asked for it.
    let poll = async |who: &str, stream: &str| {
        let asked = |s: &ApiServer| {
            let path = format!("/users/{who}/joined_rooms");
            s.homeserver.recorded().iter().filter(|r| r.path.ends_with(&path)).count()
        };
        let before = asked(&s);
        let path = format!("/streams/{stream}/donations");
        let (status, _) = s.call("GET", &path, Some(who), None).await;
        (status, asked(&s) - before)
    };

    s.joins(&viewer, &[]);
    for _ in 0..2 {
        assert_eq!(poll(&viewer, &stream.id).await, (StatusCode::NOT_FOUND, 1), "not in the room");
    }
    s.joins(&viewer, &[room.as_str()]);
    assert_eq!(poll(&viewer, &stream.id).await, (StatusCode::OK, 1), "in the room again");
    for _ in 0..3 {
        assert_eq!(poll(&viewer, &stream.id).await, (StatusCode::OK, 0), "known by now");
    }
    assert_eq!(poll(&viewer, &elsewhere.id).await, (StatusCode::NOT_FOUND, 1), "for one stream");
    s.joins(&neighbour, &[]);
    assert_eq!(poll(&neighbour, &stream.id).await, (StatusCode::NOT_FOUND, 1), "for one person");

    s.db.end_stream_if_active(&id).await.unwrap();
    for _ in 0..2 {
        assert_eq!(poll(&viewer, &stream.id).await, (StatusCode::OK, 1), "after the stream");
    }
}
