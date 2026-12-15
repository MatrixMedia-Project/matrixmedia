//! The renewal sweeper: a renewal is saved before its webhooks are sent, and
//! they are re-sent until mm-core answers 2xx.

mod common;

use serde_json::json;
use std::{sync::atomic::Ordering, time::Duration};

const PERIOD: i64 = 2_592_000;

async fn spawn(rx: &common::Receiver) -> common::Fake {
    common::spawn_fake(&[
        ("MM_FAKESTRIPE_WEBHOOK_URL", &rx.url),
        ("MM_FAKESTRIPE_RENEW_INTERVAL_MS", "100"),
        ("MM_FAKESTRIPE_REDELIVERY_BACKOFF", "off"),
    ])
    .await
}

async fn wait_for<F, Fut>(mut cond: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while !cond().await {
        assert!(
            std::time::Instant::now() < deadline,
            "condition not met in 3s"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn renewal_is_saved_at_once_and_its_events_are_re_sent_until_mm_core_accepts() {
    let rx = common::webhook_receiver().await;
    rx.status.store(503, Ordering::SeqCst);
    let fake = spawn(&rx).await;
    let end = common::unix_now() - 10;
    let r = common::seed(
        &fake,
        json!({"id":"sub_fakeRenew","customer":"cus_fakeR","price":"price_tierA",
            "status":"active","current_period_end":end,"renew":true}),
    )
    .await;
    assert_eq!(r.status(), 201);

    // mm-core refuses every delivery: the sweeper keeps trying, the period
    // stays rolled
    wait_for(|| async { rx.attempts.load(Ordering::SeqCst) >= 2 }).await;
    let got = common::retrieve(&fake, "sub_fakeRenew").await;
    assert_eq!(got.current_period_end, end + PERIOD);
    assert_eq!(got.current_period_start, end);
    assert_eq!(got.status, stripe::SubscriptionStatus::Active);
    assert!(rx.events.lock().unwrap().is_empty());

    rx.status.store(200, Ordering::SeqCst);
    wait_for(|| async { rx.events.lock().unwrap().len() >= 2 }).await;
    let ev = rx.events.lock().unwrap().clone();
    let types: Vec<_> = ev.iter().map(|e| e.type_).collect();
    assert_eq!(
        types,
        vec![
            stripe::EventType::CustomerSubscriptionUpdated,
            stripe::EventType::InvoicePaid
        ]
    );
    let stripe::EventObject::Subscription(upd) = &ev[0].data.object else {
        panic!()
    };
    assert_eq!(upd.current_period_end, end + PERIOD);

    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(rx.events.lock().unwrap().len(), 2);
}

fn pending_flag(state_file: &std::path::Path, id: &str) -> bool {
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(state_file).unwrap()).unwrap();
    v["subscriptions"][id]["pending_renewal_events"]
        .as_bool()
        .unwrap_or(false)
}

#[tokio::test]
async fn renewal_is_saved_before_its_webhook_is_sent() {
    let rx = common::webhook_receiver().await;
    rx.status.store(500, Ordering::SeqCst);
    let dir = tempfile::tempdir().unwrap();
    let state_file = dir.path().join("state.json");
    let fake = common::spawn_fake(&[
        ("MM_FAKESTRIPE_WEBHOOK_URL", &rx.url),
        ("MM_FAKESTRIPE_RENEW_INTERVAL_MS", "100"),
        ("MM_FAKESTRIPE_REDELIVERY_BACKOFF", "off"),
        ("MM_FAKESTRIPE_STATE_FILE", state_file.to_str().unwrap()),
    ])
    .await;
    let end = common::unix_now() - 10;
    let r = common::seed(
        &fake,
        json!({"id":"sub_fakeSaved","customer":"cus_fakeS","price":"price_tierA",
            "status":"active","current_period_end":end,"renew":true}),
    )
    .await;
    assert_eq!(r.status(), 201);

    // mm-core answers 500, yet the rolled period is stored and flagged: what
    // mm-core reads back when it re-fetches the subscription is the new one
    // the save comes before the first send, so wait for the attempt too
    wait_for(|| async {
        common::retrieve(&fake, "sub_fakeSaved")
            .await
            .current_period_end
            == end + PERIOD
            && rx.attempts.load(Ordering::SeqCst) >= 1
            && pending_flag(&state_file, "sub_fakeSaved")
    })
    .await;
    assert!(rx.events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn flagged_renewal_events_are_resent_and_the_flag_cleared() {
    let rx = common::webhook_receiver().await;
    rx.status.store(500, Ordering::SeqCst);
    let dir = tempfile::tempdir().unwrap();
    let state_file = dir.path().join("state.json");
    let fake = common::spawn_fake(&[
        ("MM_FAKESTRIPE_WEBHOOK_URL", &rx.url),
        ("MM_FAKESTRIPE_RENEW_INTERVAL_MS", "100"),
        ("MM_FAKESTRIPE_REDELIVERY_BACKOFF", "off"),
        ("MM_FAKESTRIPE_STATE_FILE", state_file.to_str().unwrap()),
    ])
    .await;
    let end = common::unix_now() - 10;
    let r = common::seed(
        &fake,
        json!({"id":"sub_fakeResend","customer":"cus_fakeR","price":"price_tierA",
            "status":"active","current_period_end":end,"renew":true}),
    )
    .await;
    assert_eq!(r.status(), 201);
    wait_for(|| async { pending_flag(&state_file, "sub_fakeResend") }).await;

    rx.status.store(200, Ordering::SeqCst);
    wait_for(|| async { rx.events.lock().unwrap().len() >= 2 }).await;
    wait_for(|| async { !pending_flag(&state_file, "sub_fakeResend") }).await;
    let ev = rx.events.lock().unwrap().clone();
    assert_eq!(ev[0].type_, stripe::EventType::CustomerSubscriptionUpdated);
    assert_eq!(ev[1].type_, stripe::EventType::InvoicePaid);
    let stripe::EventObject::Subscription(upd) = &ev[0].data.object else {
        panic!()
    };
    assert_eq!(upd.current_period_end, end + PERIOD);
    let stripe::EventObject::Invoice(inv) = &ev[1].data.object else {
        panic!()
    };
    assert!(inv.id.as_str().starts_with("in_fake"));
    assert_eq!(inv.period_end, Some(end + PERIOD));

    // delivered once, not again
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(rx.events.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn pending_cancel_ends_at_period_end() {
    let rx = common::webhook_receiver().await;
    let fake = spawn(&rx).await;
    let end = common::unix_now() - 10;
    let r = common::seed(
        &fake,
        json!({"id":"sub_fakeEnd","customer":"cus_fakeE","price":"price_tierA",
            "status":"active","current_period_end":end,"cancel_at_period_end":true,
            "renew":true}),
    )
    .await;
    assert_eq!(r.status(), 201);

    wait_for(|| async {
        common::retrieve(&fake, "sub_fakeEnd").await.status == stripe::SubscriptionStatus::Canceled
    })
    .await;
    let got = common::retrieve(&fake, "sub_fakeEnd").await;
    assert_eq!(got.ended_at, Some(end));
    wait_for(|| async { !rx.events.lock().unwrap().is_empty() }).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let types: Vec<_> = rx.events.lock().unwrap().iter().map(|e| e.type_).collect();
    assert_eq!(types, vec![stripe::EventType::CustomerSubscriptionDeleted]);
}

#[tokio::test]
async fn adopted_lapsed_subscription_is_never_renewed_but_a_live_one_is() {
    let rx = common::webhook_receiver().await;
    let fake = spawn(&rx).await;
    let end = common::unix_now() - 10;
    for (id, extra) in [
        ("sub_fakeAdopted", json!({})),
        ("sub_fakeLive", json!({"renew": true})),
    ] {
        let mut body = json!({"id":id,"customer":"cus_fakeA","price":"price_tierA",
            "status":"active","current_period_end":end});
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        assert_eq!(common::seed(&fake, body).await.status(), 201);
    }

    wait_for(|| async {
        common::retrieve(&fake, "sub_fakeLive")
            .await
            .current_period_end
            == end + PERIOD
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let adopted = common::retrieve(&fake, "sub_fakeAdopted").await;
    assert_eq!(adopted.current_period_end, end);
    assert_eq!(adopted.status, stripe::SubscriptionStatus::Active);
    for e in rx.events.lock().unwrap().iter() {
        let id = match &e.data.object {
            stripe::EventObject::Subscription(s) => s.id.as_str().to_owned(),
            stripe::EventObject::Invoice(i) => {
                i.subscription.as_ref().unwrap().id().as_str().to_owned()
            }
            _ => panic!("unexpected object"),
        };
        assert_eq!(id, "sub_fakeLive");
    }
}

// ---------------------------------------------------------------------------
// A receiver that can hold its answer, to change the row mid-send.
// ---------------------------------------------------------------------------

use axum::{Router, body::Bytes, extract::State, routing::post};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize},
};

#[derive(Clone)]
struct Held {
    hold: Arc<AtomicBool>,
    attempts: Arc<AtomicUsize>,
    bodies: Arc<Mutex<Vec<serde_json::Value>>>,
}

async fn held_receive(State(h): State<Held>, body: Bytes) {
    h.attempts.fetch_add(1, Ordering::SeqCst);
    while h.hold.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    h.bodies
        .lock()
        .unwrap()
        .push(serde_json::from_slice(&body).unwrap());
}

async fn held_receiver() -> (String, Held) {
    let h = Held {
        hold: Arc::new(AtomicBool::new(true)),
        attempts: Arc::new(AtomicUsize::new(0)),
        bodies: Arc::new(Mutex::new(Vec::new())),
    };
    let app = Router::new()
        .route("/", post(held_receive))
        .with_state(h.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", l.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(l, app).await.unwrap();
    });
    (url, h)
}

fn types_of(h: &Held, t: &str) -> Vec<serde_json::Value> {
    h.bodies
        .lock()
        .unwrap()
        .iter()
        .filter(|b| b["type"] == t)
        .cloned()
        .collect()
}

#[tokio::test]
async fn a_change_during_the_send_is_kept_and_announced_after_the_renewal() {
    let (url, h) = held_receiver().await;
    let fake = common::spawn_fake(&[
        ("MM_FAKESTRIPE_WEBHOOK_URL", &url),
        ("MM_FAKESTRIPE_RENEW_INTERVAL_MS", "100"),
        ("MM_FAKESTRIPE_REDELIVERY_BACKOFF", "off"),
    ])
    .await;
    let end = common::unix_now() - 10;
    let r = common::seed(
        &fake,
        json!({"id":"sub_fakeRace","customer":"cus_fakeR","price":"price_tierA",
            "status":"active","current_period_end":end,"renew":true}),
    )
    .await;
    assert_eq!(r.status(), 201);
    wait_for(|| async { h.attempts.load(Ordering::SeqCst) >= 1 }).await;

    // the renewal is saved while its send is in flight; change the row now
    assert_eq!(
        common::retrieve(&fake, "sub_fakeRace")
            .await
            .current_period_end,
        end + PERIOD
    );
    let r = reqwest::Client::new()
        .post(format!("{}/v1/subscriptions/sub_fakeRace", fake.base))
        .form(&[("metadata[note]", "changed")])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    h.hold.store(false, Ordering::SeqCst);

    wait_for(|| async { types_of(&h, "customer.subscription.updated").len() >= 2 }).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    // exactly one renewal: one invoice, and the last updated event carries
    // the change
    assert_eq!(types_of(&h, "invoice.paid").len(), 1);
    let updated = types_of(&h, "customer.subscription.updated");
    assert_eq!(updated.len(), 2);
    let last = updated.last().unwrap();
    assert_eq!(last["data"]["object"]["current_period_end"], end + PERIOD);
    assert_eq!(last["data"]["object"]["metadata"]["note"], "changed");
}

#[tokio::test]
async fn a_subscription_cancelled_during_the_send_is_not_resurrected() {
    let (url, h) = held_receiver().await;
    let fake = common::spawn_fake(&[
        ("MM_FAKESTRIPE_WEBHOOK_URL", &url),
        ("MM_FAKESTRIPE_RENEW_INTERVAL_MS", "100"),
        ("MM_FAKESTRIPE_REDELIVERY_BACKOFF", "off"),
    ])
    .await;
    let end = common::unix_now() - 10;
    let r = common::seed(
        &fake,
        json!({"id":"sub_fakeGone","customer":"cus_fakeG","price":"price_tierA",
            "status":"active","current_period_end":end,"renew":true}),
    )
    .await;
    assert_eq!(r.status(), 201);
    wait_for(|| async { h.attempts.load(Ordering::SeqCst) >= 1 }).await;
    let r = reqwest::Client::new()
        .delete(format!("{}/v1/subscriptions/sub_fakeGone", fake.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    h.hold.store(false, Ordering::SeqCst);

    tokio::time::sleep(Duration::from_millis(700)).await;
    let got = common::retrieve(&fake, "sub_fakeGone").await;
    assert_eq!(got.status, stripe::SubscriptionStatus::Canceled);
    // one renewal only; the in-flight one finishes, nothing renews again
    assert_eq!(types_of(&h, "invoice.paid").len(), 1);
    assert_eq!(types_of(&h, "customer.subscription.updated").len(), 1);
}

#[tokio::test]
async fn a_delayed_update_event_carries_the_renewed_period() {
    let rx = common::webhook_receiver().await;
    let fake = common::spawn_fake(&[
        ("MM_FAKESTRIPE_WEBHOOK_URL", &rx.url),
        ("MM_FAKESTRIPE_WEBHOOK_DELAY_MS", "2500"),
        ("MM_FAKESTRIPE_RENEW_INTERVAL_MS", "100"),
        ("MM_FAKESTRIPE_REDELIVERY_BACKOFF", "off"),
    ])
    .await;
    let end = common::unix_now() + 1;
    let r = common::seed(
        &fake,
        json!({"id":"sub_fakeLate","customer":"cus_fakeL","price":"price_tierA",
            "status":"active","current_period_end":end,"renew":true}),
    )
    .await;
    assert_eq!(r.status(), 201);
    let r = reqwest::Client::new()
        .post(format!("{}/v1/subscriptions/sub_fakeLate", fake.base))
        .form(&[("metadata[note]", "x")])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    // renewal event (~1s) and the delayed update event (2.5s)
    let deadline = std::time::Instant::now() + Duration::from_secs(6);
    loop {
        let n = rx
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.type_ == stripe::EventType::CustomerSubscriptionUpdated)
            .count();
        if n >= 2 {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "events not seen");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for e in rx.events.lock().unwrap().iter() {
        if let stripe::EventObject::Subscription(s) = &e.data.object {
            assert_eq!(s.current_period_end, end + PERIOD);
        }
    }
}

#[tokio::test]
async fn a_delayed_update_event_waits_for_a_renewal_in_flight() {
    let (url, h) = held_receiver().await;
    let fake = common::spawn_fake(&[
        ("MM_FAKESTRIPE_WEBHOOK_URL", &url),
        ("MM_FAKESTRIPE_WEBHOOK_DELAY_MS", "1500"),
        ("MM_FAKESTRIPE_RENEW_INTERVAL_MS", "100"),
        ("MM_FAKESTRIPE_REDELIVERY_BACKOFF", "off"),
    ])
    .await;
    let end = common::unix_now() + 1;
    let r = common::seed(
        &fake,
        json!({"id":"sub_fakeOrder","customer":"cus_fakeO","price":"price_tierA",
            "status":"active","current_period_end":end,"renew":true}),
    )
    .await;
    assert_eq!(r.status(), 201);
    let r = reqwest::Client::new()
        .post(format!("{}/v1/subscriptions/sub_fakeOrder", fake.base))
        .form(&[("metadata[note]", "x")])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    // the renewal send is held; the update task wakes at 1.5s and must wait
    // for it rather than read the uncommitted row
    tokio::time::sleep(Duration::from_millis(2000)).await;
    assert_eq!(h.attempts.load(Ordering::SeqCst), 1);
    h.hold.store(false, Ordering::SeqCst);

    wait_for(|| async { types_of(&h, "customer.subscription.updated").len() >= 2 }).await;
    for e in types_of(&h, "customer.subscription.updated") {
        assert_eq!(e["data"]["object"]["current_period_end"], end + PERIOD);
    }
}
