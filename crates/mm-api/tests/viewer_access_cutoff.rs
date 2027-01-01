//! Somebody who loses the right to watch a live broadcast stops receiving it: the pool sync
//! against a stand-in media server, the real routes, a stub homeserver and a real Postgres.

#[path = "support/api_server.rs"]
mod api_server;
#[path = "support/stub_homeserver.rs"]
mod stub_homeserver;
#[path = "support/watching.rs"]
mod watching;

use std::time::{Duration, Instant};

use axum::http::StatusCode;
use serde_json::json;

use mm_api::middleware::tier_gate;
use mm_api::pool_sync::sync_once;
use mm_api::seats::take_viewer_seat;
use mm_core::switch_client::{switch_source_id, switch_viewer_id};
use mm_core::types::{PauseReason, StreamId, UserId};
use mm_db::Database;
use mm_db::share_grants_db::ShareType;
use mm_db::test_support::require_or_try_pool;
use watching::{PATIENCE, SERIAL, world};

macro_rules! world_or_skip {
    ($tier:expr) => {
        match world($tier).await {
            Some(w) => w,
            None => {
                eprintln!("MM_DATABASE_URL not set — skipping");
                return;
            }
        }
    };
}

/// Banned, removed, or left by themselves.
#[tokio::test]
async fn somebody_who_is_no_longer_in_the_channel_is_cut_off() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let (_, _stays) = w.member("stays").await;
    let (banned, banned_viewer) = w.member("banned").await;
    w.is_out_of_the_channel(&banned);
    w.cut_off(&[&banned_viewer]).await;
    w.ends().await;
}

#[tokio::test]
async fn somebody_whose_subscription_ended_is_cut_off() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(Some(1));
    let (_, _stays) = w.subscriber("stays", 1).await;
    let (cancelled, cancelled_viewer) = w.subscriber("cancelled", 1).await;
    let (ran_out, ran_out_viewer) = w.subscriber("ran-out", 1).await;
    w.subscription("status = 'cancelled'", &cancelled).await;
    // Cancelled to the end of the paid time, and that is over.
    w.subscription(
        "cancel_at_period_end = true, current_period_end = now() - interval '1 second'",
        &ran_out,
    )
    .await;
    w.cut_off(&[&cancelled_viewer, &ran_out_viewer]).await;
    w.ends().await;
}

#[tokio::test]
async fn guests_of_a_revoked_link_are_cut_off() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let revoked = w.link(ShareType::ShareForAllFree).await;
    let other = w.link(ShareType::ShareForAllFree).await;
    let (one, two) = (w.guest(&revoked).await, w.guest(&revoked).await);
    let _stays = w.guest(&other).await;
    // A guest from before every visit had a name of its own.
    let bare = UserId(format!("guest:{revoked}"));
    assert!(take_viewer_seat(&w.s.db, &w.stream, &bare).await.is_ok());
    let bare = switch_viewer_id(&w.stream, &bare.0);
    w.switch.lock().await.viewers.push((bare.clone(), switch_source_id(&w.stream)));
    let path = format!("/streams/{}/share-grants/{revoked}", w.stream);
    let (status, body) = w.s.call("DELETE", &path, Some(&w.host), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    w.cut_off(&[&one, &two, &bare]).await;
    w.ends().await;
}

#[tokio::test]
async fn a_suspended_account_is_cut_off() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let (_, _stays) = w.member("stays").await;
    let viewer = w.suspended().await;
    w.cut_off(&[&viewer]).await;
    w.ends().await;
}

/// Otherwise a suspended viewer is back a second after they were cut off.
#[tokio::test]
async fn a_suspended_account_cannot_join() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let user = api_server::user("suspended");
    w.enters_the_channel(&user);
    w.suspend(&user).await;
    assert_eq!(w.join_refused(&user).await, "account suspended");
    w.ends().await;
}

/// The host asks for a tier while the broadcast runs: who has it stays, everybody else goes,
/// the guests of share links included.
#[tokio::test]
async fn raising_the_tier_of_a_running_broadcast_cuts_off_who_does_not_have_it() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let (_, _stays) = w.subscriber("tier-two", 2).await;
    let (_, below) = w.subscriber("tier-one", 1).await;
    let (_, without) = w.member("without").await;
    let guest = w.guest(&w.link(ShareType::ShareForAllFree).await).await;
    w.s.db.create_content_gate("stream", &w.stream, &w.host, 2, 0).await.expect("raise the tier");
    w.cut_off(&[&below, &without, &guest]).await;
    w.ends().await;
}

/// The host closes the broadcast to share links: its guests go, the members stay.
#[tokio::test]
async fn closing_a_running_broadcast_to_links_cuts_off_its_guests() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let (_, _stays) = w.member("stays").await;
    let guest = w.guest(&w.link(ShareType::ShareForAllFree).await).await;
    w.sql("UPDATE mm_streams SET link_access = 'members' WHERE id = $1", &w.stream).await;
    w.cut_off(&[&guest]).await;
    w.ends().await;
}

/// The host blocks a follower who is watching: they go, and cannot join again. Another host's
/// block means nothing here.
#[tokio::test]
async fn somebody_the_host_blocked_is_cut_off_and_cannot_join() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let (stays, _stays_viewer) = w.member("stays").await;
    let (blocked, viewer) = w.member("blocked").await;
    for (by, whom) in [(&w.host, &blocked), (&api_server::user("other-host"), &stays)] {
        let (status, body) =
            w.s.call("POST", &format!("/discover/block/{whom}"), Some(by), None).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }
    w.cut_off(&[&viewer]).await;
    assert_eq!(w.join_refused(&blocked).await, "blocked by creator");
    w.ends().await;
}

// ---------------------------------------------------------------------------
// Wherever they watch
// ---------------------------------------------------------------------------

/// An ad break changes what the viewer is sent, not who they are, and in a paused broadcast the
/// viewers stay connected.
#[tokio::test]
async fn an_ad_break_and_a_pause_protect_nobody() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let (in_ad, in_ad_viewer) = w.member("in-ad").await;
    w.switch.lock().await.viewers[0].1 = "ad-creative-1".into();
    w.is_out_of_the_channel(&in_ad);
    w.cut_off(&[&in_ad_viewer]).await;

    let (waiting, waiting_viewer) = w.member("waiting").await;
    let id = StreamId(w.stream.clone());
    w.s.db.mark_stream_paused(&id, PauseReason::Host, chrono::Utc::now()).await.unwrap();
    w.is_out_of_the_channel(&waiting);
    w.cut_off(&[&in_ad_viewer, &waiting_viewer]).await;
    w.ends().await;
}

/// On a relay, also on one that is being shut down: it takes no new viewers and is not in the
/// pool any more, but its last ones can stay for up to an hour.
#[tokio::test]
async fn a_viewer_on_a_relay_is_cut_off_there() {
    let _serial = SERIAL.lock().await;
    let mut w = world_or_skip!(None);
    let (node, relay) = w.relay().await;
    let (first, first_viewer) = w.member("first").await;
    let (second, second_viewer) = w.member("second").await;
    let (third, third_viewer) = w.member("third").await;
    let _stays = w.member("stays").await;
    let moved = std::mem::take(&mut w.switch.lock().await.viewers);
    relay.lock().await.viewers = moved;
    w.is_out_of_the_channel(&first);
    w.cut_off_from(&relay, &[&first_viewer]).await;

    w.sql("UPDATE mm_fleet_nodes SET state = 'draining' WHERE mm_node_id = $1", &node).await;
    w.is_out_of_the_channel(&second);
    w.cut_off_from(&relay, &[&first_viewer, &second_viewer]).await;

    w.sql("UPDATE mm_fleet_nodes SET state = 'destroying' WHERE mm_node_id = $1", &node).await;
    w.is_out_of_the_channel(&third);
    w.cut_off_from(&relay, &[&first_viewer, &second_viewer, &third_viewer]).await;
    w.sql("UPDATE mm_fleet_nodes SET state = 'gone' WHERE mm_node_id = $1", &node).await;
    w.ends().await;
}

/// A ticket opens a connection on every media server, so one viewer can be on several. One round
/// ends all of them: whoever keeps coming back on one would otherwise hide the other.
#[tokio::test]
async fn a_viewer_on_two_media_servers_is_cut_off_on_both_at_once() {
    let _serial = SERIAL.lock().await;
    let mut w = world_or_skip!(None);
    let (node, relay) = w.relay().await;
    let gone = w.suspended().await;
    let sessions = w.switch.lock().await.viewers.clone();
    relay.lock().await.viewers = sessions;
    w.round().await;
    let start = Instant::now();
    for switch in [&w.switch, &relay] {
        while switch.lock().await.hung_up.is_empty() && start.elapsed() < PATIENCE {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(switch.lock().await.hung_up, [gone.clone()]);
    }
    w.sql("UPDATE mm_fleet_nodes SET state = 'gone' WHERE mm_node_id = $1", &node).await;
    w.ends().await;
}

/// Two names can make one viewer id. Nobody can tell which of the two is watching, so the
/// connection ends only when neither may.
#[tokio::test]
async fn one_viewer_id_of_two_people_is_cut_off_when_neither_may_watch() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let tag = uuid::Uuid::new_v4().simple().to_string();
    let (one, other) = (format!("@{tag}-smith:hs.org"), format!("@{tag}:smith-hs.org"));
    let viewer = w.joins_as(&one).await;
    assert_eq!(w.joins_as(&other).await, viewer);
    w.suspend(&one).await;
    let first = w.suspended().await;
    w.cut_off(&[&first]).await;
    w.suspend(&other).await;
    w.cut_off(&[&first, &viewer]).await;
    w.ends().await;
}

/// The host is no viewer, so an id that could also be theirs is somebody else's.
#[tokio::test]
async fn a_name_that_looks_like_the_hosts_does_not_protect() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let twin = w.host.replace(':', "-").replacen("@host-", "@host:", 1);
    assert_eq!(switch_viewer_id(&w.stream, &twin), switch_viewer_id(&w.stream, &w.host));
    let viewer = w.joins_as(&twin).await;
    w.suspend(&twin).await;
    w.cut_off(&[&viewer]).await;
    w.ends().await;
}

#[tokio::test]
async fn many_who_leave_at_once_are_all_cut_off() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let _stays = w.member("stays").await;
    let mut gone = Vec::new();
    for n in 0..20 {
        let (user, viewer) = w.member(&format!("m{n}")).await;
        w.is_out_of_the_channel(&user);
        gone.push(viewer);
    }
    w.cut_off(&gone.iter().map(String::as_str).collect::<Vec<_>>()).await;
    w.ends().await;
}

/// Matrix names may contain characters that mean something in an address.
#[tokio::test]
async fn a_name_with_a_slash_is_cut_off_too() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let user = api_server::user("a/b=c+d");
    let viewer = w.joins_as(&user).await;
    w.suspend(&user).await;
    w.cut_off(&[&viewer]).await;
    w.ends().await;
}

/// Somebody who said goodbye and kept the connection is not on the list of viewers any more, but
/// still watches.
#[tokio::test]
async fn leaving_and_watching_on_does_not_protect() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let (user, viewer) = w.member("left").await;
    assert_eq!(w.post("leave", Some(&user), json!({})).await.0, StatusCode::OK);
    w.is_out_of_the_channel(&user);
    w.cut_off(&[&viewer]).await;
    w.ends().await;
}

// ---------------------------------------------------------------------------
// Who must not be cut off
// ---------------------------------------------------------------------------

/// No answer is not a "no": while Synapse answers nothing, or only the list of the channel,
/// everybody stays.
#[tokio::test]
async fn nobody_is_cut_off_while_synapse_does_not_answer() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let (ann, _) = w.member("ann").await;
    let asks_ann = format!("/users/{ann}/joined_rooms");
    let mut gone = Vec::new();

    w.synapse_fails(&w.members_path());
    w.synapse_fails(&asks_ann);
    gone.push(w.suspended().await);
    w.synapse_fails(&w.members_path());
    w.cut_off(&gone.iter().map(String::as_str).collect::<Vec<_>>()).await;

    // The list says that Ann is out, and the second question gets no answer.
    w.is_out_of_the_channel(&ann);
    w.synapse_fails(&asks_ann);
    gone.push(w.suspended().await);
    w.cut_off(&gone.iter().map(String::as_str).collect::<Vec<_>>()).await;
    assert!(w.synapse_asked(&asks_ann) > 1, "the second question was asked");
    w.ends().await;
}

/// The list of the channel is not the last word: whoever is missing there is asked about the way
/// a join asks.
#[tokio::test]
async fn a_member_missing_on_the_list_of_the_channel_stays() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let _stays = w.member("stays").await;
    let gone = w.suspended().await;
    w.synapse(&w.members_path(), StatusCode::OK, json!({ "members": [], "total": 0 }));
    w.cut_off(&[&gone]).await;
    w.ends().await;
}

/// A slow Synapse holds up nothing else the pool sync does.
#[tokio::test]
async fn the_pool_sync_does_not_wait_for_synapse() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let _stays = w.member("stays").await;
    let release = w.s.homeserver.hold(&w.members_path());
    let start = Instant::now();
    for _ in 0..3 {
        sync_once(&w.pool, &w.s.pool, &w.ctx).await;
    }
    assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
    let asked = w.synapse_is_asked(&w.members_path(), 1).await;
    assert_eq!(asked, 1, "one check at a time");
    release.send(true).unwrap();
    w.ends().await;
}

/// Whoever is out for a reason Synapse has no part in goes at once, however long Synapse takes.
#[tokio::test]
async fn a_slow_synapse_does_not_protect_somebody_who_is_suspended() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let _stays = w.member("stays").await;
    let release = w.s.homeserver.hold(&w.members_path());
    let gone = w.suspended().await;
    w.cut_off(&[&gone]).await;
    release.send(true).unwrap();
    w.ends().await;
}

/// A Synapse in trouble gets a handful of questions a round, not one for everybody.
#[tokio::test]
async fn a_synapse_that_does_not_answer_is_left_alone_until_the_next_round() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    for n in 0..20 {
        let (user, _) = w.member(&format!("m{n}")).await;
        w.is_out_of_the_channel(&user);
        w.synapse_fails(&format!("/users/{user}/joined_rooms"));
    }
    let before = w.synapse_asked("/joined_rooms");
    w.round().await;
    let asked = w.synapse_is_asked("/joined_rooms", before + 8).await;
    assert_eq!(asked - before, 8, "eight at a time, once");
    w.ends().await;
}

/// Without the admin token nobody can be asked about, so nobody is out of the channel.
#[tokio::test]
async fn nobody_is_cut_off_without_the_synapse_admin_token() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let (ann, _stays) = w.member("ann").await;
    let gone = w.suspended().await;
    w.is_out_of_the_channel(&ann);
    let mut config = (*w.s.state.config()).clone();
    config.matrix.synapse_admin_token = String::new();
    w.s.state.config_handle.store(config);
    w.cut_off(&[&gone]).await;
    assert_eq!(w.synapse_asked(&w.members_path()), 0);
    w.ends().await;
}

/// The question about the subscriptions hangs. That is no "not subscribed", and it holds up
/// neither whoever is out for another reason nor the rounds after it nor other requests.
#[tokio::test]
async fn a_question_about_subscriptions_that_hangs_holds_up_nothing_else() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(Some(1));
    let (subscriber, _stays) = w.subscriber("stays", 1).await;
    let (banned, banned_viewer) = w.subscriber("banned", 1).await;
    let suspended = w.suspended().await;
    w.is_out_of_the_channel(&banned);
    let locks = require_or_try_pool().await.expect("a connection for the lock");
    let mut lock = locks.begin().await.unwrap();
    sqlx::query("LOCK TABLE mm_subscriptions IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    for user in [&subscriber, &banned] {
        w.forget_subscriptions_of(user).await;
    }
    let start = Instant::now();
    // Who is gone, in order. Somebody can be hung up on twice: a round that begins right after
    // another can still have the list from before its end.
    let gone = async |n: usize, patience: Duration| loop {
        let mut people: Vec<String> = Vec::new();
        for viewer in &w.switch.lock().await.hung_up {
            if !people.contains(viewer) {
                people.push(viewer.clone());
            }
        }
        if people.len() >= n || start.elapsed() > patience {
            return people;
        }
        w.round().await;
    };
    assert_eq!(gone(1, PATIENCE).await, [suspended.clone()]);
    // The two connections of the requests are free: the check waits on its own.
    let requests = async { tokio::try_join!(w.s.pool.acquire(), w.s.pool.acquire()).map(|_| ()) };
    let free = tokio::time::timeout(Duration::from_secs(2), requests).await;
    assert!(free.is_ok_and(|both| both.is_ok()), "the check took a connection of the requests");
    assert_eq!(gone(2, Duration::from_secs(12)).await, [suspended.clone(), banned_viewer.clone()]);
    // Seated directly: a join would wait for the lock.
    let later = api_server::user("later");
    assert!(take_viewer_seat(&w.s.db, &w.stream, &UserId(later.clone())).await.is_ok());
    let later_viewer = switch_viewer_id(&w.stream, &later);
    w.switch.lock().await.viewers.push((later_viewer.clone(), switch_source_id(&w.stream)));
    w.suspend(&later).await;
    assert_eq!(
        gone(3, Duration::from_secs(45)).await,
        [suspended, banned_viewer, later_viewer],
        "the round after it"
    );
    lock.rollback().await.unwrap();
    w.ends().await;
}

/// A failed payment keeps access for three days, and not longer.
#[tokio::test]
async fn a_failed_payment_cuts_off_after_three_days() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(Some(1));
    let (two_days, _stays) = w.subscriber("two-days", 1).await;
    let (four_days, gone) = w.subscriber("four-days", 1).await;
    for (who, days) in [(&two_days, 2), (&four_days, 4)] {
        w.subscription("status = 'past_due'", who).await;
        w.subscription(&format!("past_due_since = now() - interval '{days} days'"), who).await;
    }
    w.cut_off(&[&gone]).await;
    w.ends().await;
}

/// A subscription renews while its owner watches: until the news of the payment is here the paid
/// time lies in the past. A good day later it is no renewal any more.
#[tokio::test]
async fn a_renewal_on_its_way_does_not_cut_off() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(Some(1));
    let (renewing, _stays) = w.subscriber("renewing", 1).await;
    let (never_came, gone) = w.subscriber("never-came", 1).await;
    w.subscription("current_period_end = now() - interval '24 hours'", &renewing).await;
    w.subscription("current_period_end = now() - interval '26 hours'", &never_came).await;
    w.cut_off(&[&gone]).await;
    w.ends().await;
}

/// The answer in memory is older than the subscription: another mm-core stored the renewal, and
/// this one still remembers that there was none.
#[tokio::test]
async fn a_no_that_is_out_of_date_does_not_cut_off() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(Some(1));
    let (renewed, _stays) = w.subscriber("renewed", 1).await;
    let gone = w.suspended().await;
    w.subscription("status = 'expired'", &renewed).await;
    let state = &w.s.state;
    let known = state.entitlement_service.as_ref().unwrap().check(&renewed, &w.host).await;
    assert!(known.is_none());
    let rights = tier_gate::effective_permissions(state, &renewed, &w.host, &w.room).await;
    assert!(!rights.is_ok_and(|r| r.can_join_live));
    w.sql("UPDATE mm_subscriptions SET status = 'active' WHERE subscriber_user_id = $1", &renewed)
        .await;
    w.cut_off(&[&gone]).await;
    w.ends().await;
}

/// The rights in memory are kept per channel, whichever creator they were looked up for. Somebody
/// who pays this host and not another creator of the channel stays.
#[tokio::test]
async fn rights_looked_up_for_another_creator_do_not_cut_off() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(Some(1));
    let (subscriber, _stays) = w.subscriber("stays", 1).await;
    let gone = w.suspended().await;
    w.forget_subscriptions_of(&subscriber).await;
    let other = api_server::user("other-creator");
    let rights = tier_gate::effective_permissions(&w.s.state, &subscriber, &other, &w.room).await;
    assert!(!rights.is_ok_and(|r| r.can_join_live));
    w.cut_off(&[&gone]).await;
    w.ends().await;
}

/// The one guest of a single-use link is rightfully in, although the link is used up.
#[tokio::test]
async fn the_guest_of_a_single_use_link_stays_until_it_is_revoked() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let link = w.link(ShareType::SingleShareFree).await;
    let guest = w.guest(&link).await;
    let gone = w.suspended().await;
    w.cut_off(&[&gone]).await;
    mm_db::share_grants_db::revoke_share_grant(&w.s.pool, &link).await.expect("revoke");
    w.cut_off(&[&gone, &guest]).await;
    w.ends().await;
}

/// The time of a link says how long it lets people in. Who is in stays, until the host revokes the
/// link: so the server does not tidy it away while its broadcast runs.
#[tokio::test]
async fn guests_stay_when_the_time_of_their_link_is_over() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let link = w.link(ShareType::ShareForAllFree).await;
    let guest = w.guest(&link).await;
    w.sql(
        "UPDATE mm_share_grants SET expires_at = now() - interval '1 minute' WHERE id::text = $1",
        &link,
    )
    .await;
    let gone = w.suspended().await;
    w.cut_off(&[&gone]).await;
    let tidy_up = async || mm_db::share_grants_db::reap_expired_grants(&w.s.pool).await.unwrap();
    tidy_up().await;
    let path = format!("/streams/{}/share-grants/{link}", w.stream);
    let (status, body) = w.s.call("DELETE", &path, Some(&w.host), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    tidy_up().await;
    w.cut_off(&[&gone, &guest]).await;

    let pool = w.s.pool.clone();
    w.ends().await;
    mm_db::share_grants_db::reap_expired_grants(&pool).await.unwrap();
    let left = mm_db::share_grants_db::grant_by_id(&pool, &link).await.unwrap();
    assert!(left.is_none(), "after the broadcast the link goes");
}

/// Who has paid is not stored with the seat, so a price set later asks nobody who is in.
#[tokio::test]
async fn a_price_set_while_guests_watch_cuts_off_nobody() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let _stays = w.guest(&w.link(ShareType::ShareForAllPaid).await).await;
    w.sql("UPDATE mm_streams SET paywall_price_sats = 100 WHERE id = $1", &w.stream).await;
    let gone = w.suspended().await;
    w.cut_off(&[&gone]).await;
    w.ends().await;
}

/// The number of seats is a question for who comes in. The host is no viewer. And an id nobody
/// ever had a seat for belongs to nobody this server knows.
#[tokio::test]
async fn a_full_room_the_host_and_an_unknown_viewer_are_left_alone() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(Some(1));
    let _stays = w.subscriber("stays", 1).await;
    let gone = w.suspended().await;
    sqlx::query("UPDATE mm_rooms SET max_participants = 1 WHERE id = $1")
        .bind(w.room_row)
        .execute(&w.s.pool)
        .await
        .unwrap();
    for user in [&w.host, "@nobody:hs"] {
        let viewer = switch_viewer_id(&w.stream, user);
        w.switch.lock().await.viewers.push((viewer, switch_source_id(&w.stream)));
    }
    w.cut_off(&[&gone]).await;
    w.ends().await;
}

/// One question per channel and round, however many watch, and none for a broadcast that only
/// guests watch.
#[tokio::test]
async fn synapse_is_asked_once_per_channel_and_round() {
    let _serial = SERIAL.lock().await;
    let w = world_or_skip!(None);
    let _guest = w.guest(&w.link(ShareType::ShareForAllFree).await).await;
    w.cut_off(&[]).await;
    assert_eq!(w.synapse_asked(&w.members_path()), 0, "nobody from the channel is watching");

    for n in 0..5 {
        w.member(&format!("m{n}")).await;
    }
    let joining = w.synapse_asked("/joined_rooms");
    for round in 1..=3 {
        w.round().await;
        assert_eq!(w.synapse_is_asked(&w.members_path(), round).await, round);
    }
    assert_eq!(w.synapse_asked("/joined_rooms"), joining, "nobody is missing on the list");
    w.ends().await;
}
