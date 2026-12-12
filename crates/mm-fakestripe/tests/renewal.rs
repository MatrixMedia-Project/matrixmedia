//! The renewal sweeper: a period moves only after mm-core answers 2xx.

mod common;

use serde_json::json;
use std::{sync::atomic::Ordering, time::Duration};

const PERIOD: i64 = 2_592_000;

async fn spawn(rx: &common::Receiver) -> common::Fake {
    common::spawn_fake(&[
        ("MM_FAKESTRIPE_WEBHOOK_URL", &rx.url),
        ("MM_FAKESTRIPE_RENEW_INTERVAL_MS", "100"),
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
async fn renewal_waits_for_mm_core_then_rolls_the_period() {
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

    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(rx.attempts.load(Ordering::SeqCst) >= 2);
    assert_eq!(
        common::retrieve(&fake, "sub_fakeRenew")
            .await
            .current_period_end,
        end
    );

    rx.status.store(200, Ordering::SeqCst);
    wait_for(|| async {
        common::retrieve(&fake, "sub_fakeRenew")
            .await
            .current_period_end
            == end + PERIOD
    })
    .await;
    let got = common::retrieve(&fake, "sub_fakeRenew").await;
    assert_eq!(got.current_period_start, end);
    assert_eq!(got.status, stripe::SubscriptionStatus::Active);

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
