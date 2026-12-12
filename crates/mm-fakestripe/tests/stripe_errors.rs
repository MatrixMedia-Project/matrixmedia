//! Unknown routes must answer with a Stripe-shaped error body so
//! async-stripe reports an API error instead of a decode failure.

mod common;

#[tokio::test(flavor = "multi_thread")]
async fn unknown_route_is_a_stripe_api_error_not_a_decode_error() {
    let fake = common::spawn_fake(&[]).await;
    let err = stripe::Invoice::retrieve(&fake.client, &"in_missing".parse().unwrap(), &[])
        .await
        .unwrap_err();
    match err {
        stripe::StripeError::Stripe(e) => {
            assert_eq!(e.http_status, 404);
            assert_eq!(e.error_type, stripe::ErrorType::InvalidRequest);
            assert_eq!(
                e.message.as_deref(),
                Some("Unrecognized request URL (GET: /v1/invoices/in_missing)")
            );
        }
        other => panic!("expected a Stripe API error, got {other:?}"),
    }
}
