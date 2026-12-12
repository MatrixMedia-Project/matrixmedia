//! Seeding and retrieving subscriptions, checked through async-stripe and
//! mm-api's own reconcile comparison.

mod common;

use serde_json::json;
use std::{sync::atomic::Ordering, time::Duration};

#[tokio::test]
async fn seeded_subscription_round_trips_through_async_stripe() {
    let rx = common::webhook_receiver().await;
    let fake = common::spawn_fake(&[("MM_FAKESTRIPE_WEBHOOK_URL", &rx.url)]).await;
    let end = 1_900_000_000;
    let r = common::seed(
        &fake,
        json!({"id":"sub_fakeSeedA","customer":"cus_fakeA","price":"price_tierA",
            "status":"active","current_period_end":end,"metadata":{"subscription_id":"s-1"}}),
    )
    .await;
    assert_eq!(r.status(), 201);
    let sub = common::retrieve(&fake, "sub_fakeSeedA").await;
    assert_eq!(sub.status, stripe::SubscriptionStatus::Active);
    assert_eq!(
        (sub.current_period_start, sub.current_period_end),
        (end - 2_592_000, end)
    );
    assert_eq!(sub.customer.id().as_str(), "cus_fakeA");
    assert_eq!(sub.items.data.len(), 1);
    assert!(sub.items.data[0].id.as_str().starts_with("si_fake"));
    assert_eq!(
        sub.items.data[0].price.as_ref().unwrap().id.as_str(),
        "price_tierA"
    );
    assert_eq!(
        sub.metadata.get("subscription_id").map(String::as_str),
        Some("s-1")
    );
    let local_end = chrono::DateTime::from_timestamp(end, 0).unwrap();
    assert!(
        mm_api::subs_reconcile::compare(
            uuid::Uuid::nil(),
            "active",
            local_end,
            Some("price_tierA"),
            &sub
        )
        .is_empty()
    );
    // past_due maps through mm-core's own status mapping too
    assert_eq!(
        common::seed(
            &fake,
            json!({"id":"sub_fakeSeedB","customer":"cus_fakeB","price":"price_tierA",
                "status":"past_due","current_period_end":end})
        )
        .await
        .status(),
        201
    );
    let b = common::retrieve(&fake, "sub_fakeSeedB").await;
    assert!(
        mm_api::subs_reconcile::compare(
            uuid::Uuid::nil(),
            "past_due",
            local_end,
            Some("price_tierA"),
            &b
        )
        .is_empty()
    );
    // seeding adopts silently
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(rx.attempts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn seed_is_idempotent_and_validated() {
    let fake = common::spawn_fake(&[]).await;
    let end = 1_900_000_000;
    let ok = json!({"id":"sub_fakeSeedA","customer":"cus_fakeA","price":"price_tierA",
        "status":"active","current_period_end":end});
    assert_eq!(common::seed(&fake, ok.clone()).await.status(), 201);
    let r = common::seed(&fake, ok).await;
    assert_eq!(r.status(), 409);
    let body: serde_json::Value = r.json().await.unwrap();
    assert_eq!(body["error"]["code"], "resource_already_exists");

    let r = common::seed(
        &fake,
        json!({"id":"cs_fake1","customer":"cus_fakeA","price":"price_tierA",
            "status":"active","current_period_end":end}),
    )
    .await;
    assert_eq!(r.status(), 400);

    let r = common::seed(
        &fake,
        json!({"id":"sub_fakeSeedT","customer":"cus_fakeA","price":"price_tierA",
            "status":"trialing","current_period_end":end}),
    )
    .await;
    assert_eq!(r.status(), 400);
    let body: serde_json::Value = r.json().await.unwrap();
    assert_eq!(body["error"]["type"], "invalid_request_error");
}

#[tokio::test]
async fn seed_adopts_a_cancelled_row() {
    let fake = common::spawn_fake(&[]).await;
    let r = common::seed(
        &fake,
        json!({"id":"sub_fakeSeedC","customer":"cus_fakeC","price":"price_tierA",
            "status":"canceled","current_period_end":1_700_000_000,"canceled_at":1_690_000_000}),
    )
    .await;
    assert_eq!(r.status(), 201);
    let sub = common::retrieve(&fake, "sub_fakeSeedC").await;
    assert_eq!(sub.status, stripe::SubscriptionStatus::Canceled);
    assert_eq!(sub.canceled_at, Some(1_690_000_000));
    assert_eq!(sub.ended_at, Some(1_690_000_000));
}

#[tokio::test]
async fn unknown_subscription_is_resource_missing() {
    let fake = common::spawn_fake(&[]).await;
    let err = stripe::Subscription::retrieve(&fake.client, &"sub_nope".parse().unwrap(), &[])
        .await
        .unwrap_err();
    match err {
        stripe::StripeError::Stripe(e) => {
            assert_eq!(e.http_status, 404);
            assert_eq!(e.code, Some(stripe::ErrorCode::ResourceMissing));
            assert_eq!(
                e.message.as_deref(),
                Some("No such subscription: 'sub_nope'")
            );
        }
        other => panic!("expected a Stripe API error, got {other:?}"),
    }
}

#[tokio::test]
async fn subscription_checkout_stores_and_announces_in_mm_core_order() {
    let rx = common::webhook_receiver().await;
    let fake = common::spawn_fake(&[("MM_FAKESTRIPE_WEBHOOK_URL", &rx.url)]).await;
    let http = reqwest::Client::new();
    let url = format!("{}/v1/checkout/sessions", fake.base);
    let r = http
        .post(&url)
        .form(&[
            ("mode", "subscription"),
            ("success_url", "https://example.test/ok"),
            ("cancel_url", "https://example.test/no"),
            ("metadata[subscription_id]", "s-9"),
            ("line_items[0][price]", "price_tierA"),
            ("line_items[0][quantity]", "1"),
            ("subscription_data[metadata][tier_id]", "tierA"),
            (
                "subscription_data[transfer_data][destination]",
                "acct_fakeX",
            ),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while rx.events.lock().unwrap().len() < 3 && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let ev = rx.events.lock().unwrap().clone();
    let types: Vec<_> = ev.iter().map(|e| e.type_).collect();
    assert_eq!(
        types,
        vec![
            stripe::EventType::CheckoutSessionCompleted,
            stripe::EventType::InvoicePaid,
            stripe::EventType::CustomerSubscriptionUpdated
        ]
    );
    let stripe::EventObject::CheckoutSession(s) = &ev[0].data.object else {
        panic!()
    };
    let sub_id = s.subscription.as_ref().unwrap().id().as_str().to_owned();
    let stripe::EventObject::Invoice(inv) = &ev[1].data.object else {
        panic!()
    };
    assert_eq!(inv.subscription.as_ref().unwrap().id().as_str(), sub_id);
    assert!(
        inv.hosted_invoice_url
            .as_deref()
            .unwrap()
            .starts_with("https://fake-stripe.local/invoices/in_fake")
    );
    let stripe::EventObject::Subscription(upd) = &ev[2].data.object else {
        panic!()
    };
    assert_eq!(upd.current_period_end - upd.current_period_start, 2_592_000);
    let got = common::retrieve(&fake, &sub_id).await;
    assert_eq!(
        got.items.data[0].price.as_ref().unwrap().id.as_str(),
        "price_tierA"
    );
    assert_eq!(
        got.metadata.get("tier_id").map(String::as_str),
        Some("tierA")
    );
    assert_eq!(got.current_period_end, upd.current_period_end);

    // a subscription checkout without a price is rejected up front
    let r = http
        .post(&url)
        .form(&[
            ("mode", "subscription"),
            ("success_url", "https://example.test/ok"),
            ("cancel_url", "https://example.test/no"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let body: serde_json::Value = r.json().await.unwrap();
    assert_eq!(body["error"]["code"], "parameter_missing");
    assert_eq!(body["error"]["param"], "line_items[0][price]");
}
