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
async fn wrong_method_on_a_known_path_is_a_stripe_error() {
    let fake = common::spawn_fake(&[]).await;
    // Decoding through async-stripe only yields `StripeError::Stripe` when the
    // body is a Stripe error object; an empty 405 would be a JSON decode error.
    let err = fake
        .client
        .get::<serde_json::Value>("/checkout/sessions")
        .await
        .unwrap_err();
    match err {
        stripe::StripeError::Stripe(e) => {
            assert_eq!(e.http_status, 404);
            assert_eq!(e.code, None);
        }
        other => panic!("expected a Stripe API error, got {other:?}"),
    }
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

async fn next_event(rx: &common::Receiver, n: usize) -> stripe::Event {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while rx.events.lock().unwrap().len() < n && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    rx.events
        .lock()
        .unwrap()
        .get(n - 1)
        .cloned()
        .expect("webhook event did not arrive")
}

fn updated_sub(ev: &stripe::Event) -> &stripe::Subscription {
    assert_eq!(ev.type_, stripe::EventType::CustomerSubscriptionUpdated);
    let stripe::EventObject::Subscription(s) = &ev.data.object else {
        panic!("not a subscription event")
    };
    s
}

#[allow(
    clippy::field_reassign_with_default,
    reason = "mirrors mm-core's construction of the request params on purpose"
)]
#[tokio::test]
async fn update_paths_mm_core_uses() {
    let rx = common::webhook_receiver().await;
    let fake = common::spawn_fake(&[("MM_FAKESTRIPE_WEBHOOK_URL", &rx.url)]).await;
    let r = common::seed(
        &fake,
        json!({"id":"sub_fakeU","customer":"cus_fakeU","price":"price_tierA",
            "status":"active","current_period_end":1_900_000_000}),
    )
    .await;
    assert_eq!(r.status(), 201);
    let url = format!("{}/v1/subscriptions/sub_fakeU", fake.base);

    // (a) raw form: pending cancel
    let r = reqwest::Client::new()
        .post(&url)
        .form(&[("cancel_at_period_end", "true")])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let ev = next_event(&rx, 1).await;
    assert!(updated_sub(&ev).cancel_at_period_end);

    // (b) resume, built like mm-core
    let mut p = stripe::UpdateSubscription::default();
    p.cancel_at_period_end = Some(false);
    let s = stripe::Subscription::update(&fake.client, &"sub_fakeU".parse().unwrap(), p)
        .await
        .unwrap();
    assert!(!s.cancel_at_period_end);
    let ev = next_event(&rx, 2).await;
    assert!(!updated_sub(&ev).cancel_at_period_end);

    // (c) tier swap, built like mm-core
    let item = common::retrieve(&fake, "sub_fakeU").await.items.data[0]
        .id
        .clone();
    let mut p = stripe::UpdateSubscription::default();
    p.items = Some(vec![stripe::UpdateSubscriptionItems {
        id: Some(item.to_string()),
        price: Some("price_tierB".into()),
        ..Default::default()
    }]);
    p.proration_behavior = Some(serde_json::from_value(json!("create_prorations")).unwrap());
    let s = stripe::Subscription::update(&fake.client, &"sub_fakeU".parse().unwrap(), p)
        .await
        .unwrap();
    assert_eq!(
        s.items.data[0].price.as_ref().unwrap().id.as_str(),
        "price_tierB"
    );
    assert_eq!(s.items.data[0].id, item);
    let ev = next_event(&rx, 3).await;
    let upd = updated_sub(&ev);
    assert_eq!(
        upd.items.data[0].price.as_ref().unwrap().id.as_str(),
        "price_tierB"
    );
    let got = common::retrieve(&fake, "sub_fakeU").await;
    assert_eq!(
        got.items.data[0].price.as_ref().unwrap().id.as_str(),
        "price_tierB"
    );
}

#[allow(
    clippy::field_reassign_with_default,
    reason = "mirrors mm-core's construction of the request params on purpose"
)]
#[tokio::test]
async fn update_rejects_what_the_fake_does_not_implement() {
    let rx = common::webhook_receiver().await;
    let fake = common::spawn_fake(&[("MM_FAKESTRIPE_WEBHOOK_URL", &rx.url)]).await;
    common::seed(
        &fake,
        json!({"id":"sub_fakeU","customer":"cus_fakeU","price":"price_tierA",
            "status":"active","current_period_end":1_900_000_000}),
    )
    .await;
    let url = format!("{}/v1/subscriptions/sub_fakeU", fake.base);
    let http = reqwest::Client::new();

    let r = http
        .post(&url)
        .form(&[("pause_collection[behavior]", "void")])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let body: serde_json::Value = r.json().await.unwrap();
    assert_eq!(body["error"]["code"], "parameter_unknown");
    assert_eq!(body["error"]["param"], "pause_collection[behavior]");
    assert_eq!(
        body["error"]["message"],
        "Received unknown parameter: pause_collection[behavior]"
    );
    let got = common::retrieve(&fake, "sub_fakeU").await;
    assert!(!got.cancel_at_period_end);

    // an unknown key next to a valid one changes nothing
    let r = http
        .post(&url)
        .form(&[("cancel_at_period_end", "true"), ("trial_end", "now")])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    assert!(
        !common::retrieve(&fake, "sub_fakeU")
            .await
            .cancel_at_period_end
    );

    // bad boolean
    let r = http
        .post(&url)
        .form(&[("cancel_at_period_end", "maybe")])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);

    // wrong item id, through async-stripe
    let mut p = stripe::UpdateSubscription::default();
    p.items = Some(vec![stripe::UpdateSubscriptionItems {
        id: Some("si_wrong".into()),
        price: Some("price_tierB".into()),
        ..Default::default()
    }]);
    match stripe::Subscription::update(&fake.client, &"sub_fakeU".parse().unwrap(), p).await {
        Err(stripe::StripeError::Stripe(e)) => {
            assert_eq!(e.http_status, 400);
            assert_eq!(e.code, Some(stripe::ErrorCode::ResourceMissing));
        }
        other => panic!("expected a Stripe API error, got {other:?}"),
    }
    assert_eq!(
        common::retrieve(&fake, "sub_fakeU").await.items.data[0]
            .price
            .as_ref()
            .unwrap()
            .id
            .as_str(),
        "price_tierA"
    );

    // unknown subscription
    let mut p = stripe::UpdateSubscription::default();
    p.cancel_at_period_end = Some(true);
    match stripe::Subscription::update(&fake.client, &"sub_nope".parse().unwrap(), p).await {
        Err(stripe::StripeError::Stripe(e)) => {
            assert_eq!(e.http_status, 404);
            assert_eq!(e.code, Some(stripe::ErrorCode::ResourceMissing));
        }
        other => panic!("expected a Stripe API error, got {other:?}"),
    }

    // a canceled subscription cannot be updated
    common::seed(
        &fake,
        json!({"id":"sub_fakeDead","customer":"cus_fakeU","price":"price_tierA",
            "status":"canceled","current_period_end":1_700_000_000,"canceled_at":1_690_000_000}),
    )
    .await;
    let r = http
        .post(format!("{}/v1/subscriptions/sub_fakeDead", fake.base))
        .form(&[("cancel_at_period_end", "true")])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let body: serde_json::Value = r.json().await.unwrap();
    assert_eq!(body["error"]["type"], "invalid_request_error");

    // a no-op sends no webhook
    let before = rx.attempts.load(Ordering::SeqCst);
    let r = http
        .post(&url)
        .form(&[("cancel_at_period_end", "false")])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(rx.attempts.load(Ordering::SeqCst), before);
    assert_eq!(before, 0);
}

fn deleted_sub(ev: &stripe::Event) -> &stripe::Subscription {
    assert_eq!(ev.type_, stripe::EventType::CustomerSubscriptionDeleted);
    let stripe::EventObject::Subscription(s) = &ev.data.object else {
        panic!("not a subscription event")
    };
    s
}

#[tokio::test]
async fn cancel_paths() {
    let rx = common::webhook_receiver().await;
    let fake = common::spawn_fake(&[("MM_FAKESTRIPE_WEBHOOK_URL", &rx.url)]).await;
    let http = reqwest::Client::new();
    let end = 1_900_000_000;
    for id in ["sub_fakeD", "sub_fakeL"] {
        let r = common::seed(
            &fake,
            json!({"id":id,"customer":"cus_fakeD","price":"price_tierA",
                "status":"active","current_period_end":end,"cancel_at_period_end":true}),
        )
        .await;
        assert_eq!(r.status(), 201);
    }

    // DELETE through async-stripe, built like mm-core
    let id: stripe::SubscriptionId = "sub_fakeD".parse().unwrap();
    let s = stripe::Subscription::cancel(&fake.client, &id, stripe::CancelSubscription::default())
        .await
        .unwrap();
    assert_eq!(s.status, stripe::SubscriptionStatus::Canceled);
    assert!(s.canceled_at.is_some() && s.ended_at.is_some());
    assert!(!s.cancel_at_period_end);
    let ev = next_event(&rx, 1).await;
    let d = deleted_sub(&ev);
    assert_eq!(d.id.as_str(), "sub_fakeD");
    assert_eq!(d.status, stripe::SubscriptionStatus::Canceled);

    // a second cancel is a quiet 200
    let s = stripe::Subscription::cancel(&fake.client, &id, stripe::CancelSubscription::default())
        .await
        .unwrap();
    assert_eq!(s.status, stripe::SubscriptionStatus::Canceled);
    let before = rx.attempts.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(rx.attempts.load(Ordering::SeqCst), before);
    assert_eq!(before, 1);

    // a canceled subscription cannot be updated
    let r = http
        .post(format!("{}/v1/subscriptions/sub_fakeD", fake.base))
        .form(&[("cancel_at_period_end", "true")])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);

    // unknown id
    match stripe::Subscription::cancel(
        &fake.client,
        &"sub_nope".parse().unwrap(),
        stripe::CancelSubscription::default(),
    )
    .await
    {
        Err(stripe::StripeError::Stripe(e)) => {
            assert_eq!(e.http_status, 404);
            assert_eq!(e.code, Some(stripe::ErrorCode::ResourceMissing));
        }
        other => panic!("expected a Stripe API error, got {other:?}"),
    }

    // legacy hook on a stored id changes state and emits deleted
    let r = http
        .post(format!("{}/_mm/cancel_subscription/sub_fakeL", fake.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 202);
    let got = common::retrieve(&fake, "sub_fakeL").await;
    assert_eq!(got.status, stripe::SubscriptionStatus::Canceled);
    let ev = next_event(&rx, 2).await;
    assert_eq!(deleted_sub(&ev).id.as_str(), "sub_fakeL");

    // legacy hook on an already-canceled stored id: event, no state change
    let canceled_at = got.canceled_at;
    let r = http
        .post(format!("{}/_mm/cancel_subscription/sub_fakeL", fake.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 202);
    let ev = next_event(&rx, 3).await;
    assert_eq!(deleted_sub(&ev).id.as_str(), "sub_fakeL");
    assert_eq!(
        common::retrieve(&fake, "sub_fakeL").await.canceled_at,
        canceled_at
    );

    // legacy hook on an unknown id: fabricated event, nothing stored
    let r = http
        .post(format!("{}/_mm/cancel_subscription/sub_legacyX", fake.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 202);
    let ev = next_event(&rx, 4).await;
    assert_eq!(deleted_sub(&ev).id.as_str(), "sub_legacyX");
    let r = http
        .get(format!("{}/v1/subscriptions/sub_legacyX", fake.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
}

#[tokio::test]
async fn charge_refunded_hook_sends_a_signed_charge_and_reports_failures() {
    let rx = common::webhook_receiver().await;
    let fake = common::spawn_fake(&[("MM_FAKESTRIPE_WEBHOOK_URL", &rx.url)]).await;
    let http = reqwest::Client::new();
    let post = |form: Vec<(&'static str, &'static str)>| {
        http.post(format!("{}/_mm/charge_refunded", fake.base))
            .form(&form)
            .send()
    };

    assert_eq!(post(vec![]).await.unwrap().status(), 400);
    assert_eq!(
        post(vec![("invoice", "sub_x")]).await.unwrap().status(),
        400
    );

    let r = post(vec![("invoice", "in_fakeR")]).await.unwrap();
    assert_eq!(r.status(), 200);
    let body: serde_json::Value = r.json().await.unwrap();
    assert_eq!(body["sent"], true);
    let ev = next_event(&rx, 1).await;
    assert_eq!(ev.type_, stripe::EventType::ChargeRefunded);
    let stripe::EventObject::Charge(c) = &ev.data.object else {
        panic!("expected a charge");
    };
    assert_eq!(c.id.as_str(), body["charge"].as_str().unwrap());
    assert!(c.refunded);
    assert_eq!((c.amount, c.amount_refunded), (500, 500));
    assert_eq!(c.invoice.as_ref().unwrap().id().as_str(), "in_fakeR");

    let r = post(vec![
        ("invoice", "in_fakeR"),
        ("amount", "900"),
        ("amount_refunded", "300"),
    ])
    .await
    .unwrap();
    assert_eq!(r.status(), 200);
    let ev = next_event(&rx, 2).await;
    let stripe::EventObject::Charge(c) = &ev.data.object else {
        panic!("expected a charge");
    };
    assert!(!c.refunded);
    assert_eq!((c.amount, c.amount_refunded), (900, 300));

    rx.status.store(500, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        post(vec![("invoice", "in_fakeR")]).await.unwrap().status(),
        502
    );
}
