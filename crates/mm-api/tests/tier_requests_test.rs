//! Free tiers whose creator lets people in (mm-api's `tier_requests`): somebody asks, the creator
//! says yes or no, and no other way leads in. Through the real routes and a real Postgres
//! (`just test-db`).

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use std::sync::Arc;

use api_server::{ApiServer, start, start_custom, user};
use axum::http::StatusCode;
use mm_api::account_notices::SubscriberNotifier;
use mm_fleet::credit_notices::RecordingNotifier;
use serde_json::{Value, json};
use uuid::Uuid;

macro_rules! server_or_skip {
    ($start:expr) => {{
        let Some(server) = $start.await else {
            eprintln!("MM_DATABASE_URL not set, skipping");
            return;
        };
        server
    }};
}

const FULL: &str = r#"{ "can_read": true, "can_join_live": true }"#;

async fn offer(s: &ApiServer, creator: &str, level: i32, needs_approval: bool) -> (StatusCode, Value) {
    let tier = json!({
        "name": format!("Level {level}"), "tier_level": level, "price_cents": 0,
        "needs_approval": needs_approval, "permissions": serde_json::from_str::<Value>(FULL).unwrap(),
    });
    s.call("POST", "/creator/tiers", Some(creator), Some(tier)).await
}

async fn tier(s: &ApiServer, creator: &str, level: i32, needs_approval: bool) -> Uuid {
    let (status, body) = offer(s, creator, level, needs_approval).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["needs_approval"], needs_approval, "{body}");
    serde_json::from_value(body["id"].clone()).unwrap()
}

/// A tier for money, and `who` paying for it.
async fn pays(s: &ApiServer, who: &str, creator: &str, level: i32) {
    sqlx::query(
        "WITH tier AS (
             INSERT INTO mm_subscription_tiers
                 (creator_user_id, tier_level, name, price_cents, currency, perks_json, is_active)
             VALUES ($1, $2, 'Paid', 500, 'usd', '[]'::jsonb, true) RETURNING id)
         INSERT INTO mm_subscriptions (subscriber_user_id, creator_user_id, tier_id, status, current_period_end)
         SELECT $3, $1, id, 'active', now() + interval '9 days' FROM tier",
    )
    .bind(creator)
    .bind(level)
    .bind(who)
    .execute(&s.pool)
    .await
    .expect("a paid subscription");
}

fn show((status, body): &(StatusCode, Value)) -> String {
    format!("{} {}", status.as_u16(), body["error"].as_str().unwrap_or_default()).trim_end().to_owned()
}

async fn take(s: &ApiServer, who: &str, tier: Uuid) -> (StatusCode, Value) {
    s.call("POST", "/subscriptions", Some(who), Some(json!({ "tier_id": tier }))).await
}

async fn ask(s: &ApiServer, who: &str, tier: Uuid, note: &str) -> (StatusCode, Value) {
    s.call("POST", &format!("/tiers/{tier}/request"), Some(who), Some(json!({ "note": note }))).await
}

/// The creator's list.
async fn asked(s: &ApiServer, creator: &str) -> Vec<Value> {
    let (status, body) = s.call("GET", "/creator/me/tier-requests", Some(creator), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["requests"].as_array().unwrap().clone()
}

/// What somebody waits for.
async fn waiting(s: &ApiServer, who: &str) -> Vec<Value> {
    let (status, body) = s.call("GET", "/me/tier-requests", Some(who), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["requests"].as_array().unwrap().iter().map(|r| r["tier_id"].clone()).collect()
}

async fn answer(s: &ApiServer, creator: &str, request: &Value, yes: bool) -> (StatusCode, Value) {
    let what = if yes { "accept" } else { "decline" };
    let path = format!("/creator/me/tier-requests/{}/{what}", request["id"].as_str().unwrap());
    s.call("POST", &path, Some(creator), None).await
}

async fn level(s: &ApiServer, who: &str, creator: &str) -> Option<i64> {
    let path = format!("/subscriptions/check?creator_user_id={}", urlencoding::encode(creator));
    let (status, body) = s.call("GET", &path, Some(who), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["tier_level"].as_i64().filter(|_| body["entitled"] == true)
}

async fn mine(s: &ApiServer, who: &str) -> Value {
    let (_, body) = s.call("GET", "/subscriptions", Some(who), None).await;
    body["subscriptions"][0].clone()
}

#[tokio::test]
async fn somebody_asks_and_is_let_in() {
    let s = server_or_skip!(start());
    let (nova, tom) = (user("nova"), user("tom"));
    let family = tier(&s, &nova, 1, true).await;
    let path = format!("/creators/{}/tiers", urlencoding::encode(&nova));
    let (_, seen) = s.call("GET", &path, Some(&tom), None).await;
    assert_eq!(seen["tiers"][0]["needs_approval"], true, "{seen}");
    let (_, own) = s.call("GET", "/creator/me/tiers", Some(&nova), None).await;
    assert_eq!(own["tiers"][0]["needs_approval"], true, "{own}");

    assert_eq!(show(&ask(&s, &tom, family, "  Your brother\u{7}  ").await), "200");
    assert_eq!(waiting(&s, &tom).await, [json!(family)]);
    assert_eq!(level(&s, &tom, &nova).await, None, "asking opens nothing");

    let list = asked(&s, &nova).await;
    assert_eq!(list.len(), 1);
    let one = &list[0];
    assert_eq!(
        (&one["user_id"], &one["tier_id"], &one["tier_name"], &one["note"]),
        (&json!(tom), &json!(family), &json!("Level 1"), &json!("Your brother"))
    );
    assert_eq!(show(&answer(&s, &nova, one, true).await), "204");
    assert_eq!(level(&s, &tom, &nova).await, Some(1));
    assert_eq!((asked(&s, &nova).await.len(), waiting(&s, &tom).await.len()), (0, 0));
    assert_eq!(show(&answer(&s, &nova, one, true).await), "404 MM_NOT_FOUND", "a second tap");
    assert_eq!(show(&ask(&s, &tom, family, "").await), "409 MM_ALREADY_SUBSCRIBED");
}

#[tokio::test]
async fn no_other_way_leads_in() {
    let s = server_or_skip!(start());
    let (nova, tom) = (user("nova"), user("tom"));
    let (open, family) = (tier(&s, &nova, 1, false).await, tier(&s, &nova, 2, true).await);

    let refused = take(&s, &tom, family).await;
    assert_eq!(show(&refused), "403 MM_PERMISSION_DENIED", "{refused:?}");

    let (_, body) = take(&s, &tom, open).await;
    let id = body["subscription_id"].as_str().unwrap().to_owned();
    let change = format!("/subscriptions/{id}/change-tier");
    let changed = s.call("POST", &change, Some(&tom), Some(json!({ "tier_id": family }))).await;
    assert_eq!(show(&changed), "403 MM_PERMISSION_DENIED");
    assert_eq!(level(&s, &tom, &nova).await, Some(1));

    // Let in, gone again, and back by the back door.
    ask(&s, &tom, family, "").await;
    answer(&s, &nova, &asked(&s, &nova).await[0], true).await;
    assert_eq!(level(&s, &tom, &nova).await, Some(2), "moved from the other free tier");
    assert_eq!(mine(&s, &tom).await["id"], json!(id), "still one subscription");
    s.call("DELETE", &format!("/subscriptions/{id}"), Some(&tom), None).await;
    let back = s.call("POST", &format!("/subscriptions/{id}/resume"), Some(&tom), None).await;
    assert_eq!(show(&back), "403 MM_PERMISSION_DENIED");
    assert_eq!(level(&s, &tom, &nova).await, None);
}

/// Two things at the same moment: whatever comes first, nobody is in twice, and nobody is in whom
/// the creator has blocked or who has taken the request back first.
#[tokio::test]
async fn two_things_at_once() {
    let s = server_or_skip!(start());
    let nova = user("nova");
    let family = tier(&s, &nova, 1, true).await;
    let back = format!("/tiers/{family}/request");
    for _ in 0..15 {
        let (twice, gone, blocked) = (user("twice"), user("gone"), user("blocked"));
        for who in [&twice, &gone, &blocked] {
            ask(&s, who, family, "").await;
        }
        let list = asked(&s, &nova).await;
        let of = |who: &str| list.iter().find(|r| r["user_id"] == json!(who)).unwrap();
        let (one, two) = tokio::join!(answer(&s, &nova, of(&twice), true), answer(&s, &nova, of(&twice), true));
        let mut both = [show(&one), show(&two)];
        both.sort();
        assert_eq!(both[0], "204");
        assert!(both[1].starts_with("40"), "{both:?}");
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM mm_subscriptions WHERE subscriber_user_id = $1")
            .bind(&twice)
            .fetch_one(&s.pool)
            .await
            .unwrap();
        assert_eq!(rows, 1);

        let (yes, _) = tokio::join!(
            answer(&s, &nova, of(&gone), true),
            s.call("DELETE", &back, Some(&gone), None),
        );
        assert_eq!(level(&s, &gone, &nova).await.is_some(), show(&yes) == "204", "{yes:?}");

        let block = format!("/discover/block/{}", urlencoding::encode(&blocked));
        tokio::join!(answer(&s, &nova, of(&blocked), true), s.call("POST", &block, Some(&nova), None));
        assert_eq!(level(&s, &blocked, &nova).await, None);
        assert!(asked(&s, &nova).await.is_empty());
    }
}

/// Only the creator answers, and only for their own tiers.
#[tokio::test]
async fn nobody_else_answers() {
    let s = server_or_skip!(start());
    let (nova, tom, eve) = (user("nova"), user("tom"), user("eve"));
    let family = tier(&s, &nova, 1, true).await;
    ask(&s, &tom, family, "").await;
    let request = &asked(&s, &nova).await[0];
    assert!(asked(&s, &eve).await.is_empty());
    for who in [&eve, &tom] {
        for yes in [true, false] {
            assert_eq!(show(&answer(&s, who, request, yes).await), "404 MM_NOT_FOUND");
        }
    }
    assert_eq!(level(&s, &tom, &nova).await, None);
    assert_eq!(asked(&s, &nova).await.len(), 1);
}

#[tokio::test]
async fn a_no_is_quiet_and_a_request_can_be_taken_back() {
    let s = server_or_skip!(start());
    let (nova, tom) = (user("nova"), user("tom"));
    let family = tier(&s, &nova, 1, true).await;
    ask(&s, &tom, family, "").await;
    ask(&s, &tom, family, "with other words").await;
    let list = asked(&s, &nova).await;
    assert_eq!((list.len(), &list[0]["note"]), (1, &json!("with other words")), "one request, not two");
    assert_eq!(show(&answer(&s, &nova, &list[0], false).await), "204");
    assert!(waiting(&s, &tom).await.is_empty());
    assert_eq!(level(&s, &tom, &nova).await, None);

    assert_eq!(show(&ask(&s, &tom, family, "").await), "200", "it can be asked again");
    let path = format!("/tiers/{family}/request");
    let (status, _) = s.call("DELETE", &path, Some(&tom), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(asked(&s, &nova).await.is_empty());
}

/// Whoever has a level sees everything below it. An open tier above one that people are let into
/// would let everybody into that one as well.
#[tokio::test]
async fn an_open_tier_never_stands_above_one_people_are_let_into() {
    let s = server_or_skip!(start());
    let (nova, room) = (user("nova"), s.room().await.0);
    let low = tier(&s, &nova, 1, false).await;
    let family = tier(&s, &nova, 3, true).await;
    let above = offer(&s, &nova, 4, false).await;
    assert_eq!(show(&above), "400 MM_INVALID_REQUEST");
    assert!(above.1["message"].as_str().unwrap().contains("Level 3"), "it names the tier: {above:?}");
    tier(&s, &nova, 2, false).await;
    tier(&s, &nova, 5, true).await;

    // Of one room, too: the level counts in all of them.
    let of_a_room = json!({ "name": "R", "tier_level": 3, "price_cents": 0, "room_id": room });
    let refused = s.call("POST", "/creator/tiers", Some(&nova), Some(of_a_room)).await;
    assert_eq!(show(&refused), "400 MM_INVALID_REQUEST");
    // And one for money: whoever pays would get in.
    sqlx::query(
        "INSERT INTO mm_creator_profiles (user_id, display_name, stripe_account_id, onboarding_complete)
         VALUES ($1, 'Nova', 'acct_x', true)",
    )
    .bind(&nova)
    .execute(&s.pool)
    .await
    .unwrap();
    let paid = json!({ "name": "P", "tier_level": 4, "price_cents": 500 });
    let refused = s.call("POST", "/creator/tiers", Some(&nova), Some(paid)).await;
    assert_eq!(show(&refused), "400 MM_INVALID_REQUEST");
    let example: Uuid = sqlx::query_scalar(
        "SELECT id FROM mm_subscription_tiers WHERE creator_user_id IS NULL AND room_id IS NULL AND tier_level = 4 AND is_active",
    )
    .fetch_one(&s.pool)
    .await
    .expect("an example tier");
    let adopted = s.call("POST", &format!("/creator/me/tiers/adopt/{example}"), Some(&nova), None).await;
    assert_eq!(show(&adopted), "400 MM_INVALID_REQUEST");

    // Switched over later.
    let switch = async |id: Uuid, on: bool| {
        let body = json!({ "needs_approval": on });
        s.call("PUT", &format!("/creator/tiers/{id}"), Some(&nova), Some(body)).await
    };
    assert_eq!(show(&switch(low, true).await), "400 MM_INVALID_REQUEST", "level 2 above it is open");
    let opened = switch(family, false).await;
    assert_eq!(show(&opened), "200", "nothing below it is closed: {opened:?}");
    assert_eq!(opened.1["needs_approval"], false);
    assert_eq!(show(&switch(family, true).await), "200");
}

/// Whoever took a tier while it was open keeps it, and must not get into one added below it later.
#[tokio::test]
async fn who_came_in_before_does_not_get_into_a_new_tier() {
    let s = server_or_skip!(start());
    let (nova, eve, tom) = (user("nova"), user("eve"), user("tom"));
    let friends = tier(&s, &nova, 3, false).await;
    take(&s, &eve, friends).await;
    let path = format!("/creator/tiers/{friends}");
    s.call("PUT", &path, Some(&nova), Some(json!({ "needs_approval": true }))).await;
    ask(&s, &tom, friends, "").await;
    answer(&s, &nova, &asked(&s, &nova).await[0], true).await;

    let below = offer(&s, &nova, 2, true).await;
    assert_eq!(show(&below), "400 MM_INVALID_REQUEST");
    assert!(below.1["message"].as_str().unwrap().contains("Level 3"), "{below:?}");
    tier(&s, &nova, 4, true).await;
    let of_eve = mine(&s, &eve).await["id"].as_str().unwrap().to_owned();
    s.call("POST", &format!("/creator/me/subscribers/{of_eve}/remove"), Some(&nova), None).await;
    tier(&s, &nova, 2, true).await;
    assert_eq!(level(&s, &tom, &nova).await, Some(3), "whom the creator let in is in nobody's way");
}

/// What can still be paid for a removed tier would open everything below it.
#[tokio::test]
async fn a_removed_tier_counts_while_somebody_can_come_to_it() {
    let s = server_or_skip!(start());
    for (state, counts) in [
        ("status = 'active'", true),
        ("status = 'past_due', past_due_since = now()", true),
        ("status = 'incomplete', stripe_subscription_id = 'cs_1'", true),
        ("status = 'incomplete', updated_at = now() - interval '26 hours'", false),
        ("status = 'incomplete', is_mock = true, updated_at = now() - interval '26 hours'", true),
        ("status = 'expired', stripe_subscription_id = 'sub_1'", true),
        ("status = 'expired'", false),
        ("status = 'cancelled', stripe_subscription_id = 'sub_1'", false),
        ("cancel_at_period_end = true", true),
        ("cancel_at_period_end = true, current_period_end = now() - interval '1 hour'", false),
    ] {
        let (nova, payer) = (user("nova"), user("payer"));
        pays(&s, &payer, &nova, 4).await;
        sqlx::query("UPDATE mm_subscription_tiers SET is_active = false WHERE creator_user_id = $1")
            .bind(&nova)
            .execute(&s.pool)
            .await
            .unwrap();
        // Stripe's ids are of one payer each.
        let state = state.replace("_1'", &format!("_{}'", Uuid::new_v4().simple()));
        sqlx::query(&format!("UPDATE mm_subscriptions SET {state} WHERE creator_user_id = $1"))
            .bind(&nova)
            .execute(&s.pool)
            .await
            .unwrap();
        let made = offer(&s, &nova, 2, true).await;
        assert_eq!(show(&made), if counts { "400 MM_INVALID_REQUEST" } else { "200" }, "{state}: {made:?}");
    }
}

/// A removed tier that people were let into still counts while there is something for it to see.
#[tokio::test]
async fn what_was_made_for_a_removed_tier_stays_closed() {
    let s = server_or_skip!(start());
    let (_, room) = s.room().await;
    for what in ["recording", "broadcast", "default", "nothing"] {
        let nova = user("nova");
        let family = tier(&s, &nova, 2, true).await;
        let undo = match what {
            "recording" => {
                s.recording(&s.stream(room, &nova, Some(2)).await, Some(2)).await;
                "WITH r AS (UPDATE mm_recordings SET status = 'deleted' WHERE host_user_id = $1)
                 UPDATE mm_streams SET status = 'ended' WHERE host_user_id = $1"
            }
            "broadcast" => {
                s.stream(room, &nova, Some(3)).await;
                "UPDATE mm_streams SET status = 'ended' WHERE host_user_id = $1"
            }
            "default" => {
                sqlx::query("INSERT INTO mm_creator_defaults (creator_user_id, default_recording_min_tier) VALUES ($1, 2)")
                    .bind(&nova)
                    .execute(&s.pool)
                    .await
                    .unwrap();
                "UPDATE mm_creator_defaults SET default_recording_min_tier = 0 WHERE creator_user_id = $1"
            }
            _ => "SELECT $1",
        };
        s.call("DELETE", &format!("/creator/tiers/{family}"), Some(&nova), None).await;
        let open = s.call("PUT", &format!("/creator/tiers/{family}"), Some(&nova), Some(json!({ "needs_approval": false }))).await;
        assert_eq!(show(&open), "404 MM_NOT_FOUND", "it is not opened by the back door");
        if what != "nothing" {
            let above = offer(&s, &nova, 3, false).await;
            assert_eq!(show(&above), "400 MM_INVALID_REQUEST", "everybody would see the {what}");
        }
        tier(&s, &nova, 1, false).await;
        let closed = async || {
            let mut levels = Vec::new();
            for level in 1..=5 {
                if mm_db::monetization_db::only_let_in(&s.pool, &nova, Some(level)).await.unwrap() {
                    levels.push(level);
                }
            }
            levels
        };
        assert_eq!(closed().await, [2, 3, 4, 5], "still");
        sqlx::query(undo).bind(&nova).execute(&s.pool).await.unwrap();
        tier(&s, &nova, 3, false).await;
        assert_eq!(closed().await, [4, 5], "what is made for the new tier is for everybody");
    }
}

/// Two tabs of the studio: one adds a tier for people let in, the other an open one above it.
#[tokio::test]
async fn two_tiers_at_once_do_not_get_past_the_rule() {
    let s = server_or_skip!(start());
    for _ in 0..15 {
        let nova = user("nova");
        let (closed, open) = tokio::join!(offer(&s, &nova, 2, true), offer(&s, &nova, 3, false));
        let mut both = [show(&closed), show(&open)];
        both.sort();
        assert_eq!(both, ["200", "400 MM_INVALID_REQUEST"]);
    }
}

/// Nobody loses a tier by being let into one below it.
#[tokio::test]
async fn nobody_is_let_in_downwards() {
    let s = server_or_skip!(start());
    let (nova, tom) = (user("nova"), user("tom"));
    let (friends, family) = (tier(&s, &nova, 2, true).await, tier(&s, &nova, 5, true).await);
    ask(&s, &tom, friends, "").await;
    ask(&s, &tom, family, "").await;
    let list = asked(&s, &nova).await;
    let of = |tier: Uuid| list.iter().find(|r| r["tier_id"] == json!(tier)).unwrap();
    assert_eq!(show(&answer(&s, &nova, of(family), true).await), "204");
    assert!(asked(&s, &nova).await.is_empty(), "the other request is settled with it");
    assert_eq!(show(&answer(&s, &nova, of(friends), true).await), "404 MM_NOT_FOUND");
    assert_eq!(show(&ask(&s, &tom, friends, "").await), "409 MM_ALREADY_SUBSCRIBED");
    // A request that was made at the very moment of the yes.
    sqlx::query("INSERT INTO mm_tier_requests (creator_user_id, subscriber_user_id, tier_id) VALUES ($1, $2, $3)")
        .bind(&nova)
        .bind(&tom)
        .bind(friends)
        .execute(&s.pool)
        .await
        .unwrap();
    let late = asked(&s, &nova).await[0].clone();
    assert_eq!(show(&answer(&s, &nova, &late, true).await), "409 MM_ALREADY_SUBSCRIBED");
    assert_eq!(level(&s, &tom, &nova).await, Some(5));
}

/// Who is in is nobody else's business: no badge in the chat, no alert in the broadcast.
#[tokio::test]
async fn others_do_not_learn_who_was_let_in() {
    let s = server_or_skip!(start());
    let (nova, tom, fan) = (user("nova"), user("tom"), user("fan"));
    let (open, family) = (tier(&s, &nova, 1, false).await, tier(&s, &nova, 2, true).await);
    take(&s, &fan, open).await;
    ask(&s, &tom, family, "").await;
    answer(&s, &nova, &asked(&s, &nova).await[0], true).await;
    let badges = mm_db::badge_db::active_tier_badges(&s.pool, &nova, &[&tom, &fan]).await.unwrap();
    assert_eq!(badges.iter().map(|b| b.subscriber_user_id.as_str()).collect::<Vec<_>>(), [fan.as_str()]);
    let alerts: Vec<Value> = sqlx::query_scalar(
        "SELECT payload->'donor_display_name' FROM mm_overlay_events WHERE creator_user_id = $1",
    )
    .bind(&nova)
    .fetch_all(&s.pool)
    .await
    .unwrap();
    assert_eq!(alerts, [json!(fan)]);
}

/// Without subscriptions what is for sale elsewhere is free. What was only for people the creator
/// let in is closed: nobody can show now that they were.
#[tokio::test]
async fn it_stays_closed_when_subscriptions_are_switched_off() {
    let s = server_or_skip!(start_custom(|_| {}, |state| state.entitlement_service = None));
    let (nova, eve) = (user("nova"), user("eve"));
    let (room, row) = s.room().await;
    s.joins(&eve, &[room.as_str()]);
    let family = tier(&s, &nova, 3, true).await;
    for removed in [false, true] {
        for (min, closed) in [(3, true), (4, true), (2, false)] {
            let stream = s.stream(row, &nova, Some(min)).await;
            let recording = s.recording(&stream, Some(min)).await;
            let join = format!("/streams/{}/join", stream.id);
            let joined = show(&s.call("POST", &join, Some(&eve), Some(json!({}))).await);
            let watched = show(&s.call("GET", &format!("/recordings/{}", recording.id), Some(&eve), None).await);
            let listed = s.call("GET", &format!("/rooms/{}/recordings", urlencoding::encode(&room)), Some(&eve), None).await;
            let entry = listed.1["recordings"].as_array().unwrap_or_else(|| panic!("{listed:?}")).iter().find(|r| r["id"] == json!(recording.id)).unwrap().clone();
            let has_link = ["playback_url", "mp4_url", "cdn_url"].iter().any(|k| entry[k].is_string());
            assert_eq!(joined == "402 MM_TIER_TOO_LOW", closed, "live for {min}: {joined}");
            assert_eq!(watched == "402 MM_TIER_TOO_LOW", closed, "recording for {min}: {watched}");
            assert_eq!(has_link, !closed, "list for {min}: {entry}");
        }
        if !removed {
            s.call("DELETE", &format!("/creator/tiers/{family}"), Some(&nova), None).await;
        }
    }
}

/// A tier for money stays one: who pays gets in by paying.
#[tokio::test]
async fn only_a_free_tier_can_ask_first() {
    let s = server_or_skip!(start());
    let (nova, payer) = (user("nova"), user("payer"));
    pays(&s, &payer, &nova, 1).await;
    let paid: Uuid = sqlx::query_scalar("SELECT id FROM mm_subscription_tiers WHERE creator_user_id = $1")
        .bind(&nova)
        .fetch_one(&s.pool)
        .await
        .unwrap();
    let on = Some(json!({ "needs_approval": true }));
    assert_eq!(show(&s.call("PUT", &format!("/creator/tiers/{paid}"), Some(&nova), on).await), "400 MM_INVALID_REQUEST");
    assert_eq!(show(&ask(&s, &user("tom"), paid, "").await), "400 MM_INVALID_REQUEST", "nobody has to ask");
    let open = tier(&s, &nova, 2, false).await;
    assert_eq!(show(&ask(&s, &user("tom"), open, "").await), "400 MM_INVALID_REQUEST");
    assert_eq!(show(&ask(&s, &nova, open, "").await), "400 MM_INVALID_REQUEST");
}

/// What somebody pays for is never replaced by something free.
#[tokio::test]
async fn whoever_pays_is_not_moved() {
    let s = server_or_skip!(start());
    let (nova, payer) = (user("nova"), user("payer"));
    let family = tier(&s, &nova, 3, true).await;
    ask(&s, &payer, family, "").await;
    pays(&s, &payer, &nova, 1).await;
    let list = asked(&s, &nova).await;
    let refused = answer(&s, &nova, &list[0], true).await;
    assert_eq!(show(&refused), "409 MM_ALREADY_SUBSCRIBED", "{refused:?}");
    assert_eq!(level(&s, &payer, &nova).await, Some(1));
    assert_eq!(asked(&s, &nova).await.len(), 1, "the request is still there");
}

#[tokio::test]
async fn the_creator_takes_somebody_out() {
    let s = server_or_skip!(start());
    let (nova, tom, eve, payer) = (user("nova"), user("tom"), user("eve"), user("payer"));
    pays(&s, &payer, &nova, 1).await;
    let family = tier(&s, &nova, 2, true).await;
    ask(&s, &tom, family, "").await;
    answer(&s, &nova, &asked(&s, &nova).await[0], true).await;
    let of = async |who: &str| mine(&s, who).await["id"].as_str().unwrap().to_owned();
    let (toms, payers) = (of(&tom).await, of(&payer).await);
    let remove = async |by: &str, id: &str| {
        s.call("POST", &format!("/creator/me/subscribers/{id}/remove"), Some(by), None).await
    };
    assert_eq!(show(&remove(&eve, &toms).await), "404 MM_NOT_FOUND");
    assert_eq!(level(&s, &tom, &nova).await, Some(2));
    assert_eq!(show(&remove(&nova, &toms).await), "204");
    assert_eq!(level(&s, &tom, &nova).await, None);
    assert_eq!(show(&take(&s, &tom, family).await), "403 MM_PERMISSION_DENIED");
    assert_eq!(show(&remove(&nova, &payers).await), "404 MM_NOT_FOUND", "who pays is not taken out");
    assert_eq!(level(&s, &payer, &nova).await, Some(1));
}

#[tokio::test]
async fn who_is_blocked_cannot_ask() {
    let s = server_or_skip!(start());
    let (nova, tom) = (user("nova"), user("tom"));
    let family = tier(&s, &nova, 1, true).await;
    ask(&s, &tom, family, "").await;
    let request = asked(&s, &nova).await[0].clone();
    let block = format!("/discover/block/{}", urlencoding::encode(&tom));
    assert_eq!(show(&s.call("POST", &block, Some(&nova), None).await), "204");
    assert!(asked(&s, &nova).await.is_empty(), "the open request goes, too");
    assert_eq!(show(&answer(&s, &nova, &request, true).await), "404 MM_NOT_FOUND");
    assert_eq!(show(&ask(&s, &tom, family, "").await), "403 MM_PERMISSION_DENIED");

    // Asked at the very moment of the block, the request can be left over.
    sqlx::query("INSERT INTO mm_tier_requests (creator_user_id, subscriber_user_id, tier_id) VALUES ($1, $2, $3)")
        .bind(&nova)
        .bind(&tom)
        .bind(family)
        .execute(&s.pool)
        .await
        .unwrap();
    let left = asked(&s, &nova).await[0].clone();
    assert_eq!(show(&answer(&s, &nova, &left, true).await), "403 MM_PERMISSION_DENIED");
    assert_eq!(level(&s, &tom, &nova).await, None);
    assert_eq!(show(&answer(&s, &nova, &left, false).await), "204");
}

/// Found out a day before the data goes: until then nothing new begins, on either side.
#[tokio::test]
async fn a_closed_account_neither_asks_nor_is_asked_nor_let_in() {
    let s = server_or_skip!(start());
    let close = async |who: &str| {
        sqlx::query("INSERT INTO mm_closed_accounts (user_id) VALUES ($1)")
            .bind(who)
            .execute(&s.pool)
            .await
            .expect("a closed account");
    };
    let (nova, tom, eve) = (user("nova"), user("tom"), user("eve"));
    let family = tier(&s, &nova, 1, true).await;
    ask(&s, &tom, family, "").await;
    close(&tom).await;
    assert_eq!(show(&answer(&s, &nova, &asked(&s, &nova).await[0], true).await), "404 MM_NOT_FOUND");
    assert_eq!(level(&s, &tom, &nova).await, None);
    close(&nova).await;
    assert_eq!(show(&ask(&s, &eve, family, "").await), "412 MM_CREATOR_NOT_ONBOARDED");
}

#[tokio::test]
async fn a_request_goes_with_its_tier() {
    let s = server_or_skip!(start());
    let (nova, tom) = (user("nova"), user("tom"));
    let family = tier(&s, &nova, 1, true).await;
    ask(&s, &tom, family, "").await;
    s.call("DELETE", &format!("/creator/tiers/{family}"), Some(&nova), None).await;
    assert!(asked(&s, &nova).await.is_empty());
    assert!(waiting(&s, &tom).await.is_empty());
    assert_eq!(show(&ask(&s, &tom, family, "").await), "404 MM_NOT_FOUND");
}

/// Switched over, a tier keeps who has it. Opened again, whoever waits can walk in.
#[tokio::test]
async fn switching_a_tier_over_keeps_who_has_it() {
    let s = server_or_skip!(start());
    let (nova, early, late) = (user("nova"), user("early"), user("late"));
    let friends = tier(&s, &nova, 1, false).await;
    take(&s, &early, friends).await;
    let path = format!("/creator/tiers/{friends}");
    s.call("PUT", &path, Some(&nova), Some(json!({ "needs_approval": true }))).await;
    assert_eq!(level(&s, &early, &nova).await, Some(1));
    assert_eq!(show(&take(&s, &late, friends).await), "403 MM_PERMISSION_DENIED");
    ask(&s, &late, friends, "").await;
    // Another change leaves the switch alone.
    let (_, renamed) = s.call("PUT", &path, Some(&nova), Some(json!({ "name": "Good friends" }))).await;
    assert_eq!((&renamed["name"], &renamed["needs_approval"]), (&json!("Good friends"), &json!(true)));
    s.call("PUT", &path, Some(&nova), Some(json!({ "needs_approval": false }))).await;
    assert!(asked(&s, &nova).await.is_empty(), "nothing is left to answer");
    assert_eq!(show(&take(&s, &late, friends).await), "200");
}

fn sent(bot: &RecordingNotifier) -> Vec<(String, String)> {
    bot.sent.lock().unwrap().clone()
}

/// The bot tells the person that they are in, and the creator that somebody asks: once an hour,
/// however many there are.
#[tokio::test]
async fn the_bot_says_what_has_to_be_known() {
    let bot = Arc::new(RecordingNotifier::default());
    let s = server_or_skip!(start_custom(
        |_| {},
        |state| state.subscriber_notifier = Some(SubscriberNotifier::new(bot.clone())),
    ));
    let (nova, tom, eve) = (user("nova"), user("tom"), user("eve"));
    let family = tier(&s, &nova, 1, true).await;
    for who in [&tom, &eve, &tom] {
        ask(&s, who, family, "").await;
    }
    let list = asked(&s, &nova).await;
    for request in &list {
        answer(&s, &nova, request, request["user_id"] == json!(tom)).await;
    }
    // Sent beside the answer.
    for _ in 0..50 {
        if sent(&bot).iter().any(|(who, _)| *who == tom) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let told = |who: &str| -> Vec<String> {
        sent(&bot).into_iter().filter(|(to, _)| to == who).map(|(_, text)| text).collect()
    };
    assert_eq!(told(&nova).len(), 1, "{:?}", told(&nova));
    assert!(told(&nova)[0].contains("Level 1"));
    assert_eq!(told(&tom).len(), 1);
    assert!(told(&tom)[0].contains("Level 1"), "{:?}", told(&tom));
    assert!(told(&eve).is_empty(), "nobody is told a no");
}

/// Ten times an hour is enough for anybody, and too little to bother all creators.
#[tokio::test]
async fn nobody_asks_without_end() {
    let s = server_or_skip!(start());
    let (nova, tom) = (user("nova"), user("tom"));
    let family = tier(&s, &nova, 1, true).await;
    let mut answers = Vec::new();
    for _ in 0..11 {
        answers.push(show(&ask(&s, &tom, family, "").await));
    }
    assert_eq!(answers[9], "200");
    assert_eq!(answers[10], "429 MM_RATE_LIMITED");
    assert_eq!(show(&ask(&s, &user("other"), family, "").await), "200");
}
