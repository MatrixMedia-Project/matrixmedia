//! Who may control streaming in a Matrix room: `POST /rooms/{id}/stream-permissions/claim`,
//! `PUT /rooms/{id}/stream-permissions` and `PUT /rooms/{id}/mm-config`, over the real
//! client router, a real Postgres and a stub Synapse.
//!
//! All three need a caller who has joined the room and whose power level there reaches 50
//! and the room's `state_default`. The level is read as the bot where the bot is a member,
//! and through Synapse's admin API everywhere else. When it cannot be read, the answer is
//! the same refusal and nothing is written.

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;

use std::time::Duration;

use axum::http::StatusCode;
use mm_db::test_support::require_or_try_pool;
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use api_server::{ApiServer, start, start_custom, start_with, user};

/// The bot `ApiServer` talks to Synapse as.
const BOT: &str = "@bot:example.org";
const UNCHECKED: &str = "room rights could not be checked right now; try again shortly";

/// A fresh room id as rooms before version 12 have it.
fn room_id() -> String {
    format!("!control-{}:hs", Uuid::new_v4().simple())
}

/// The three calls that change who controls a room, as `(method, path, body)`. The id is
/// percent-encoded, as the apps send it.
fn control_calls(room: &str) -> [(&'static str, String, Option<Value>); 3] {
    let room = urlencoding::encode(room);
    [
        (
            "POST",
            format!("/rooms/{room}/stream-permissions/claim"),
            None,
        ),
        (
            "PUT",
            format!("/rooms/{room}/stream-permissions"),
            Some(json!({ "mode": "restricted", "owner_user_id": null, "allowed_user_ids": [] })),
        ),
        (
            "PUT",
            format!("/rooms/{room}/mm-config"),
            Some(json!({ "enabled": false })),
        ),
    ]
}

/// The room's `m.room.create` event, whole.
fn create_event(version: &str, sender: &str) -> Value {
    json!({
        "type": "m.room.create", "state_key": "", "sender": sender,
        "content": { "room_version": version },
    })
}

/// The bot is in `room` and reads these power levels and this create event.
fn bot_reads(s: &ApiServer, room: &str, power_levels: &Value, create: &Value) {
    let state = format!("/_matrix/client/v3/rooms/{room}/state");
    let answers = [
        (
            format!("{state}/m.room.member/{BOT}"),
            json!({ "membership": "join" }),
        ),
        (
            format!("{state}/m.room.power_levels/"),
            power_levels.clone(),
        ),
        (format!("{state}/m.room.create/"), create.clone()),
    ];
    for (path, body) in answers {
        s.homeserver.answer_get(&path, StatusCode::OK, body);
    }
}

/// Synapse's admin API answers this room state, among events that do not matter here.
fn admin_reads(s: &ApiServer, room: &str, power_levels: &Value, create: &Value) {
    let state = json!({ "state": [
        { "type": "m.room.member", "state_key": "@someone:hs", "sender": "@someone:hs",
          "content": { "membership": "join" } },
        // Same type, other state key: not the room's power levels.
        { "type": "m.room.power_levels", "state_key": "other", "sender": "@someone:hs",
          "content": { "users_default": 100 } },
        { "type": "m.room.power_levels", "state_key": "", "sender": "@someone:hs",
          "content": power_levels },
        create,
    ]});
    s.homeserver.answer_get(
        &format!("/_synapse/admin/v1/rooms/{room}/state"),
        StatusCode::OK,
        state,
    );
}

/// What is stored about `room`, whole: its claim and its MatrixMedia switch.
async fn rows(s: &ApiServer, room: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT h::text FROM mm_room_stream_hosts h WHERE matrix_room_id = $1
         UNION ALL SELECT c::text FROM mm_room_config c WHERE matrix_room_id = $1",
    )
    .bind(room)
    .fetch_all(&s.pool)
    .await
    .expect("read rows")
}

/// How many events mm-core wrote into `room`.
fn matrix_writes(s: &ApiServer, room: &str) -> usize {
    s.homeserver
        .writes()
        .iter()
        .filter(|w| w.path.contains(room))
        .count()
}

/// `who` gets `MM_FORBIDDEN` on all three calls, and nothing about the room is stored or
/// sent to Matrix. Returns the messages.
async fn assert_refused(s: &ApiServer, who: &str, room: &str) -> Vec<String> {
    let before = (rows(s, room).await, matrix_writes(s, room));
    let mut messages = vec![];
    for (method, path, body) in control_calls(room) {
        let (status, answer) = s.call(method, &path, Some(who), body).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "{method} {path}: {answer}"
        );
        assert_eq!(answer["error"], "MM_FORBIDDEN", "{method} {path}: {answer}");
        messages.push(answer["message"].as_str().unwrap_or_default().to_string());
    }
    assert_eq!(
        (rows(s, room).await, matrix_writes(s, room)),
        before,
        "a refused call wrote"
    );
    messages
}

/// `who` may make all three calls.
async fn assert_allowed(s: &ApiServer, who: &str, room: &str) {
    for (method, path, body) in control_calls(room) {
        let (status, answer) = s.call(method, &path, Some(who), body).await;
        assert_eq!(status, StatusCode::OK, "{method} {path}: {answer}");
    }
    let (owner, mode): (Option<String>, String) = sqlx::query_as(
        "SELECT owner_user_id, mode FROM mm_room_stream_hosts WHERE matrix_room_id = $1",
    )
    .bind(room)
    .fetch_one(&s.pool)
    .await
    .expect("the claim");
    assert_eq!((owner.as_deref(), mode.as_str()), (Some(who), "restricted"));
    let enabled: bool =
        sqlx::query_scalar("SELECT mm_enabled FROM mm_room_config WHERE matrix_room_id = $1")
            .bind(room)
            .fetch_one(&s.pool)
            .await
            .expect("the switch");
    assert!(!enabled);
}

#[tokio::test]
async fn someone_who_is_not_in_the_room_changes_nothing() {
    let Some(s) = start().await else { return };
    let (room, other) = (room_id(), room_id());
    let outsider = user("outsider");
    s.joins(&outsider, &[other.as_str()]);
    // Still listed at 100, as a moderator who left the room is.
    bot_reads(
        &s,
        &room,
        &json!({ "users": { &outsider: 100 } }),
        &create_event("10", "@c:hs"),
    );

    assert_refused(&s, &outsider, &room).await;
}

#[tokio::test]
async fn a_member_needs_level_50_and_the_rooms_own_level_for_settings() {
    let Some(s) = start().await else { return };
    let create = create_event("10", "@c:hs");
    // (the caller's level, the room's state_default, allowed)
    for (level, state_default, allowed) in [
        (0, None, false),
        (49, None, false),
        (49, Some(0), false),
        (50, None, true),
        (50, Some(75), false),
        (75, Some(75), true),
    ] {
        let room = room_id();
        let member = user("member");
        s.joins(&member, &[room.as_str()]);
        let mut levels = json!({ "users": { &member: level } });
        if let Some(d) = state_default {
            levels["state_default"] = json!(d);
        }
        bot_reads(&s, &room, &levels, &create);
        if allowed {
            assert_allowed(&s, &member, &room).await;
        } else {
            assert_refused(&s, &member, &room).await;
        }
    }
}

/// Room version 12: the creator outranks every level and is in no list, and the room id
/// has no server part.
#[tokio::test]
async fn the_creator_of_a_version_12_room_controls_it() {
    let Some(s) = start().await else { return };
    let room = format!("!{}{}", Uuid::new_v4().simple(), "AbC-_9");
    let (creator, member) = (user("creator"), user("member"));
    s.joins(&creator, &[room.as_str()]);
    s.joins(&member, &[room.as_str()]);
    let (levels, create) = (
        json!({ "state_default": 100 }),
        create_event("12", &creator),
    );
    bot_reads(&s, &room, &levels, &create);

    assert_refused(&s, &member, &room).await;
    assert_allowed(&s, &creator, &room).await;
}

/// The apps offer the MatrixMedia switch in every room, also where the bot never was.
#[tokio::test]
async fn a_moderator_controls_a_room_the_bot_is_not_in() {
    let Some(s) = start().await else { return };
    let room = room_id();
    let (moderator, member) = (user("moderator"), user("member"));
    s.joins(&moderator, &[room.as_str()]);
    s.joins(&member, &[room.as_str()]);
    admin_reads(
        &s,
        &room,
        &json!({ "users": { &moderator: 50 } }),
        &create_event("10", "@c:hs"),
    );

    assert_refused(&s, &member, &room).await;
    assert_allowed(&s, &moderator, &room).await;

    // Version 12, where only the create event says who the creator is.
    let room = room_id();
    let creator = user("creator");
    s.joins(&creator, &[room.as_str()]);
    admin_reads(&s, &room, &json!({}), &create_event("12", &creator));
    assert_allowed(&s, &creator, &room).await;
}

/// A bot that left a room still reads the state of the day it left. Those levels say
/// nothing about today.
#[tokio::test]
async fn the_levels_from_before_the_bot_left_do_not_count() {
    let Some(s) = start().await else { return };
    let room = room_id();
    let (former, current) = (user("former"), user("current"));
    s.joins(&former, &[room.as_str()]);
    s.joins(&current, &[room.as_str()]);
    let create = create_event("10", "@c:hs");
    bot_reads(&s, &room, &json!({ "users": { &former: 100 } }), &create);
    s.homeserver.answer_get(
        &format!("/_matrix/client/v3/rooms/{room}/state/m.room.member/{BOT}"),
        StatusCode::OK,
        json!({ "membership": "leave" }),
    );
    admin_reads(&s, &room, &json!({ "users": { &current: 100 } }), &create);

    assert_refused(&s, &former, &room).await;
    assert_allowed(&s, &current, &room).await;
}

#[tokio::test]
async fn nothing_changes_while_synapse_does_not_answer() {
    // Neither the rooms the caller joined nor anything else.
    let Some(s) = start_with(|c| c.matrix.homeserver_url = "http://127.0.0.1:9".into()).await
    else {
        return;
    };
    for message in assert_refused(&s, &user("moderator"), &room_id()).await {
        assert_eq!(message, UNCHECKED);
    }

    // No admin token: membership cannot be checked at all.
    let s = start_with(|c| c.matrix.synapse_admin_token = String::new())
        .await
        .unwrap();
    let (room, moderator) = (room_id(), user("moderator"));
    s.joins(&moderator, &[room.as_str()]);
    bot_reads(
        &s,
        &room,
        &json!({ "users": { &moderator: 100 } }),
        &create_event("10", "@c:hs"),
    );
    for message in assert_refused(&s, &moderator, &room).await {
        assert_eq!(message, UNCHECKED);
    }

    // The caller is in the room, but nobody can say with which level: no answer at all, an
    // error, and an answer without the power levels.
    let s = start().await.unwrap();
    let admin_state = |room: &str| format!("/_synapse/admin/v1/rooms/{room}/state");
    for answer in [
        None,
        Some((
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": "synapse-detail-7f3a" }),
        )),
        Some((
            StatusCode::OK,
            json!({ "state": [create_event("10", "@c:hs")] }),
        )),
        Some((
            StatusCode::OK,
            json!({ "state": [
                { "type": "m.room.power_levels", "state_key": "", "content": { "users_default": 100 } },
            ]}),
        )),
    ] {
        let (room, moderator) = (room_id(), user("moderator"));
        s.joins(&moderator, &[room.as_str()]);
        if let Some((status, body)) = answer {
            s.homeserver.answer_get(&admin_state(&room), status, body);
        }
        for message in assert_refused(&s, &moderator, &room).await {
            assert_eq!(message, UNCHECKED);
        }
    }
}

/// A level that is there but is no number is not replaced by a default: nobody knows what
/// the room meant. Only the levels that decide about the caller count.
#[tokio::test]
async fn a_level_that_cannot_be_read_is_not_guessed() {
    let Some(s) = start().await else { return };
    let create = create_event("5", "@c:hs");
    let member = user("member");
    let me = member.as_str();
    let unreadable = [
        json!({ "users": { me: 50 }, "state_default": "high" }),
        json!({ "users": { me: 50 }, "state_default": [100] }),
        json!({ "users": { me: "none" }, "users_default": 50 }),
        json!({ "users": { me: false }, "users_default": 50 }),
        json!({ "users": {}, "users_default": { "level": 50 } }),
        json!({ "users": [me], "users_default": 50 }),
    ];
    let readable = [
        json!({ "users": { me: "50", "@other:hs": "none" }, "state_default": 50.0 }),
        json!({ "users": { me: 50 }, "users_default": "none", "events_default": "none" }),
        // `null` is no level.
        json!({ "users": { me: null }, "users_default": 50, "state_default": null }),
        json!({ "users": null, "users_default": 50 }),
    ];
    for reads in [bot_reads, admin_reads] {
        for levels in &unreadable {
            let room = room_id();
            s.joins(me, &[room.as_str()]);
            reads(&s, &room, levels, &create);
            for message in assert_refused(&s, me, &room).await {
                assert_eq!(message, UNCHECKED, "{levels}");
            }
        }
        for levels in &readable {
            let room = room_id();
            s.joins(me, &[room.as_str()]);
            reads(&s, &room, levels, &create);
            assert_allowed(&s, me, &room).await;
        }
    }
}

/// The bot is in the room but its read fails: the admin API decides.
#[tokio::test]
async fn a_failed_read_as_the_bot_falls_back_to_the_admin_api() {
    let Some(s) = start().await else { return };
    let room = room_id();
    let moderator = user("moderator");
    s.joins(&moderator, &[room.as_str()]);
    let (levels, create) = (
        json!({ "users": { &moderator: 50 } }),
        create_event("10", "@c:hs"),
    );
    bot_reads(&s, &room, &levels, &create);
    s.homeserver.answer_get(
        &format!("/_matrix/client/v3/rooms/{room}/state/m.room.power_levels/"),
        StatusCode::BAD_GATEWAY,
        json!({}),
    );
    admin_reads(&s, &room, &levels, &create);

    assert_allowed(&s, &moderator, &room).await;
}

/// One owner per room, as before; and the owner stays the one who may change settings only
/// while they manage the room.
#[tokio::test]
async fn the_recorded_owner_must_still_manage_the_room() {
    let Some(s) = start().await else { return };
    let room = room_id();
    let (owner, second) = (user("owner"), user("second"));
    s.joins(&owner, &[room.as_str()]);
    s.joins(&second, &[room.as_str()]);
    let create = create_event("10", "@c:hs");
    bot_reads(
        &s,
        &room,
        &json!({ "users": { &owner: 100, &second: 100 } }),
        &create,
    );
    assert_allowed(&s, &owner, &room).await;

    let messages = assert_refused(&s, &second, &room).await;
    assert!(messages[0].contains("already owned"), "{messages:?}");

    bot_reads(
        &s,
        &room,
        &json!({ "users": { &owner: 0, &second: 100 } }),
        &create,
    );
    assert_refused(&s, &owner, &room).await;
}

/// Commits `tx` as soon as another connection waits for one of its locks.
async fn commit_when_waited_for(pool: &PgPool, mut tx: Transaction<'_, Postgres>) {
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await
        .expect("the connection's id");
    let waits = async {
        while !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM pg_locks
                            WHERE NOT granted AND $1 = ANY(pg_blocking_pids(pid)))",
        )
        .bind(pid)
        .fetch_one(pool)
        .await
        .expect("read the locks")
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(60), waits)
        .await
        .expect("somebody waits for the transaction");
    tx.commit().await.expect("commit");
}

/// Two claims of an unowned room at the same moment: the one that comes second is answered
/// like a claim of a room that already has this owner.
#[tokio::test]
async fn of_two_claims_at_the_same_moment_the_first_counts() {
    let Some(s) = start().await else { return };
    // Its own connections: the server needs the two of its pool.
    let pool = require_or_try_pool().await.expect("the database");
    let (first, second) = (user("first"), user("second"));
    // The same person twice, as after a double tap, is no conflict.
    for (who, want) in [(&second, StatusCode::UNAUTHORIZED), (&first, StatusCode::OK)] {
        let room = room_id();
        s.joins(who, &[room.as_str()]);
        bot_reads(
            &s,
            &room,
            &json!({ "users": { &first: 50, &second: 50 } }),
            &create_event("10", "@c:hs"),
        );
        let claim = format!(
            "/rooms/{}/stream-permissions/claim",
            urlencoding::encode(&room)
        );

        // The first claim is written but not committed: the other one still reads a room
        // without an owner, and its own write has to wait.
        let mut tx = pool.begin().await.expect("begin");
        sqlx::query(
            "INSERT INTO mm_room_stream_hosts (matrix_room_id, mode, owner_user_id, allowed_user_ids)
             VALUES ($1, 'open', $2, ARRAY[$2])",
        )
        .bind(&room)
        .bind(&first)
        .execute(&mut *tx)
        .await
        .expect("the first claim");
        let (answer, ()) =
            tokio::join!(s.call("POST", &claim, Some(who), None), commit_when_waited_for(&pool, tx));

        assert_eq!(answer.0, want, "{}", answer.1);
        assert_eq!(
            answer,
            s.call("POST", &claim, Some(who), None).await,
            "a claim made later is answered the same"
        );
        let owner: Option<String> = sqlx::query_scalar(
            "SELECT owner_user_id FROM mm_room_stream_hosts WHERE matrix_room_id = $1",
        )
        .bind(&room)
        .fetch_one(&pool)
        .await
        .expect("the claim");
        assert_eq!(owner.as_ref(), Some(&first));
    }
}

/// The owner saves while an administrator removes their claim: the save is refused and
/// changes nothing, whether or not somebody else has claimed the room by then.
#[tokio::test]
async fn a_save_does_not_outlive_the_claim_it_was_made_under() {
    let Some(s) = start().await else { return };
    let pool = require_or_try_pool().await.expect("the database");
    let (owner, next) = (user("owner"), user("next"));
    for (claimed_again, message) in [
        (false, "room has no owner yet"),
        (true, "only the room owner can change permissions"),
    ] {
        let room = room_id();
        for who in [&owner, &next] {
            s.joins(who, &[room.as_str()]);
        }
        bot_reads(
            &s,
            &room,
            &json!({ "users": { &owner: 50, &next: 50 } }),
            &create_event("10", "@c:hs"),
        );
        let path = format!("/rooms/{}/stream-permissions", urlencoding::encode(&room));
        let (status, body) = s.call("POST", &format!("{path}/claim"), Some(&owner), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        // The first save after a claim is stored.
        let save = |mode: &str| json!({ "mode": mode, "allowed_user_ids": ["@friend:hs"] });
        let (status, body) = s.call("PUT", &path, Some(&owner), Some(save("open"))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["allowed_user_ids"], json!(["@friend:hs", owner]), "{body}");
        assert!(rows(&s, &room).await[0].contains("@friend:hs"));

        // Removed but not committed: the save still reads its own claim, then has to wait.
        let mut tx = pool.begin().await.expect("begin");
        sqlx::query("DELETE FROM mm_room_stream_hosts WHERE matrix_room_id = $1")
            .bind(&room)
            .execute(&mut *tx)
            .await
            .expect("remove the claim");
        if claimed_again {
            sqlx::query(
                "INSERT INTO mm_room_stream_hosts (matrix_room_id, mode, owner_user_id, allowed_user_ids)
                 VALUES ($1, 'open', $2, ARRAY[$2])",
            )
            .bind(&room)
            .bind(&next)
            .execute(&mut *tx)
            .await
            .expect("the next claim");
        }
        let ((status, body), ()) = tokio::join!(
            s.call("PUT", &path, Some(&owner), Some(save("restricted"))),
            commit_when_waited_for(&pool, tx)
        );

        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "MM_FORBIDDEN", "{body}");
        assert!(body["message"].as_str().unwrap_or_default().contains(message), "{body}");
        let stored: Option<(Option<String>, String, Vec<String>)> = sqlx::query_as(
            "SELECT owner_user_id, mode, allowed_user_ids FROM mm_room_stream_hosts
             WHERE matrix_room_id = $1",
        )
        .bind(&room)
        .fetch_optional(&pool)
        .await
        .expect("the claim");
        let want = claimed_again.then(|| (Some(next.clone()), "open".into(), vec![next.clone()]));
        assert_eq!(stored, want);
    }
}

/// An administrator opens a room again whose recorded owner is the wrong person.
#[tokio::test]
async fn an_administrator_removes_a_claim() {
    let Some(s) = start().await else { return };
    let room = room_id();
    let (wrong, moderator) = (user("wrong"), user("moderator"));
    s.joins(&moderator, &[room.as_str()]);
    bot_reads(
        &s,
        &room,
        &json!({ "users": { &moderator: 50 } }),
        &create_event("10", "@c:hs"),
    );
    let claim =
        "INSERT INTO mm_room_stream_hosts (matrix_room_id, mode, owner_user_id, allowed_user_ids)
                 VALUES ($1, 'restricted', $2, ARRAY[$2])";
    sqlx::query(claim)
        .bind(&room)
        .bind(&wrong)
        .execute(&s.pool)
        .await
        .unwrap();
    assert_refused(&s, &moderator, &room).await;

    let path = format!("/rooms/{}/stream-permissions", urlencoding::encode(&room));
    let (status, body) = s.admin_delete(&path).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], true, "{body}");
    assert_eq!(body["previous_owner_user_id"], json!(wrong), "{body}");
    assert!(rows(&s, &room).await.is_empty());

    // Who removed what is on record.
    let (event, details): (String, Value) =
        sqlx::query_as("SELECT event_type, details FROM mm_security_audit WHERE user_id = $1")
            .bind(&wrong)
            .fetch_one(&s.pool)
            .await
            .expect("one record");
    assert_eq!(event, "room_stream_permissions.reset");
    assert_eq!(
        details,
        json!({ "room_id": room, "mode": "restricted", "allowed_user_ids": [wrong], "actor": "admin" })
    );

    // Removed once; and the room's real moderator can take over.
    let (status, body) = s.admin_delete(&path).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_allowed(&s, &moderator, &room).await;

    // A row whose key is no room id can be removed too: the route takes any text.
    let odd = format!("!odd-{}/x?y", Uuid::new_v4().simple());
    sqlx::query(claim)
        .bind(&odd)
        .bind(&wrong)
        .execute(&s.pool)
        .await
        .unwrap();
    let (status, body) = s
        .admin_delete(&format!(
            "/rooms/{}/stream-permissions",
            urlencoding::encode(&odd)
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(rows(&s, &odd).await.is_empty());
}

/// Text that is no room id is a 400 on every room route, and never reaches Synapse or the
/// database; a real room id nobody knows yet still gets the defaults.
#[tokio::test]
async fn only_room_ids_are_taken_as_rooms() {
    let Some(s) = start().await else { return };
    let caller = user("caller");
    s.joins(&caller, &[]);
    let reads = |room: &str| {
        let room = urlencoding::encode(room).into_owned();
        [
            format!("/rooms/{room}/stream-permissions"),
            format!("/rooms/{room}/mm-config"),
            format!("/rooms/{room}/badges?user_ids=%40a%3Ahs"),
            format!("/rooms/{room}/streams"),
            format!("/rooms/{room}/recordings"),
        ]
    };
    let too_long = format!("!{}", "a".repeat(255));
    for bad in [
        "#alias:hs",
        "@user:hs",
        "room",
        "!a:hs/state/x",
        "!a:hs?x=y",
        "!a:hs#x",
        "!a b:hs",
        &too_long,
    ] {
        let seen = s.homeserver.recorded().len();
        let mut calls: Vec<_> = reads(bad).into_iter().map(|p| ("GET", p, None)).collect();
        calls.extend(control_calls(bad));
        calls.push((
            "POST",
            format!("/rooms/{}/enable-mm", urlencoding::encode(bad)),
            None,
        ));
        for (method, path, body) in calls {
            let (status, answer) = s.call(method, &path, Some(&caller), body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{method} {path}: {answer}");
            assert_eq!(
                answer["error"], "MM_INVALID_REQUEST",
                "{method} {path}: {answer}"
            );
        }
        assert!(rows(&s, bad).await.is_empty());
        assert_eq!(
            s.homeserver.recorded().len(),
            seen,
            "{bad:?} reached Synapse"
        );
    }

    for room in [room_id(), format!("!{}AbC-_9", Uuid::new_v4().simple())] {
        for path in reads(&room) {
            let (status, answer) = s.call("GET", &path, Some(&caller), None).await;
            // The recordings list says 404 for a room it has never seen, as before.
            let want = if path.ends_with("/recordings") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::OK
            };
            assert_eq!(status, want, "{path}: {answer}");
        }
    }
    // The switch is read without a login too.
    let path = format!("/rooms/{}/mm-config", urlencoding::encode(&room_id()));
    let (status, answer) = s.call("GET", &path, None, None).await;
    assert_eq!(
        (status, &answer["mm_enabled"]),
        (StatusCode::OK, &json!(true)),
        "{answer}"
    );
}

/// With payments off the three calls are off too, whoever asks and whatever Synapse says.
#[tokio::test]
async fn with_payments_off_the_answer_stays_501() {
    let Some(s) = start_custom(|_| {}, |state| state.payments_on = false).await else {
        return;
    };
    for (method, path, body) in control_calls(&room_id()) {
        let (status, answer) = s.call(method, &path, Some(&user("anyone")), body).await;
        assert_eq!(
            status,
            StatusCode::NOT_IMPLEMENTED,
            "{method} {path}: {answer}"
        );
        assert_eq!(
            answer["error"], "MM_FEATURE_DISABLED",
            "{method} {path}: {answer}"
        );
    }
}
