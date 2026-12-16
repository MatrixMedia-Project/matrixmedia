//! Stripe Checkout Sessions -- for donation payments and subscriptions.

use crate::provider::{ChargeMode, CheckoutMode, CheckoutRequest, CheckoutResponse, PaymentError};

/// Create a Stripe Checkout Session, given the platform client.
///
/// For donations: mode = "payment" with transfer_data to creator's connected account.
/// For subscriptions: mode = "subscription", also a destination charge: transfer_data
/// to the creator's connected account, minus application_fee_percent.
///
/// In `ChargeMode::Direct` the session is created ON the creator's account:
/// this function adds the `Stripe-Account` header itself ([`direct_client`]),
/// so a direct request is never sent without it, and the request has no
/// `transfer_data`.
pub(crate) async fn create_checkout_session(
    platform: &stripe::Client,
    req: CheckoutRequest,
) -> Result<CheckoutResponse, PaymentError> {
    let client = match req.charge_mode {
        ChargeMode::Destination => platform.clone(),
        ChargeMode::Direct => direct_client(platform, &req)?,
    };
    let params = build_params(&req)?;

    // Create the session
    let session = stripe::CheckoutSession::create(&client, params)
        .await
        .map_err(|e| {
            PaymentError::PaymentFailed(format!("Stripe checkout creation failed: {e}"))
        })?;

    let checkout_url = session
        .url
        .ok_or_else(|| PaymentError::Internal("Stripe returned no checkout URL".to_string()))?;

    Ok(CheckoutResponse {
        session_id: session.id.as_str().to_string(),
        checkout_url,
    })
}

/// The client for a direct charge: `platform` with the creator's account in
/// the `Stripe-Account` header, so the session lives on that account.
fn direct_client(
    platform: &stripe::Client,
    req: &CheckoutRequest,
) -> Result<stripe::Client, PaymentError> {
    let account: stripe::AccountId = req.creator_account_id.parse().map_err(|_| {
        PaymentError::InvalidRequest(format!(
            "Not a Stripe account id: {}",
            req.creator_account_id
        ))
    })?;
    Ok(platform.clone().with_stripe_account(account))
}

/// The Checkout Session request for `req`.
fn build_params(req: &CheckoutRequest) -> Result<stripe::CreateCheckoutSession<'_>, PaymentError> {
    let direct = req.charge_mode == ChargeMode::Direct;
    let currency: stripe::Currency = req.currency.parse().map_err(|_| {
        PaymentError::InvalidRequest(format!("Unsupported currency: {}", req.currency))
    })?;

    let mut params = stripe::CreateCheckoutSession::new();

    // Set common fields
    params.success_url = Some(&req.success_url);
    params.cancel_url = Some(&req.cancel_url);
    params.metadata = Some(req.metadata.clone());

    match req.mode {
        CheckoutMode::Payment => {
            params.mode = Some(stripe::CheckoutSessionMode::Payment);

            // Line item with inline price_data for one-time payment
            let amount_cents = req.amount_cents.ok_or_else(|| {
                PaymentError::InvalidRequest("amount_cents required for payment mode".to_string())
            })?;

            let line_item = stripe::CreateCheckoutSessionLineItems {
                adjustable_quantity: None,
                dynamic_tax_rates: None,
                price: None,
                price_data: Some(stripe::CreateCheckoutSessionLineItemsPriceData {
                    currency,
                    product: None,
                    product_data: Some(
                        stripe::CreateCheckoutSessionLineItemsPriceDataProductData {
                            name: "Donation".to_string(),
                            description: Some("MatrixMedia stream donation".to_string()),
                            images: None,
                            metadata: None,
                            tax_code: None,
                        },
                    ),
                    recurring: None,
                    tax_behavior: None,
                    unit_amount: Some(amount_cents),
                    unit_amount_decimal: None,
                }),
                quantity: Some(1),
                tax_rates: None,
            };
            params.line_items = Some(vec![line_item]);

            // Destination: transfer_data and application_fee for Connect payouts.
            // Direct: the session already lives on the creator's account, so
            // there is no transfer; only an optional fee. A zero fee is sent
            // as no fee at all.
            params.payment_intent_data = Some(stripe::CreateCheckoutSessionPaymentIntentData {
                application_fee_amount: req.platform_fee_cents.filter(|&cents| cents > 0),
                transfer_data: (!direct).then(|| {
                    stripe::CreateCheckoutSessionPaymentIntentDataTransferData {
                        destination: req.creator_account_id.clone(),
                        amount: None,
                    }
                }),
                capture_method: None,
                description: None,
                metadata: None,
                on_behalf_of: None,
                receipt_email: None,
                setup_future_usage: None,
                shipping: None,
                statement_descriptor: None,
                statement_descriptor_suffix: None,
                transfer_group: None,
            });
        }
        CheckoutMode::Subscription => {
            params.mode = Some(stripe::CheckoutSessionMode::Subscription);

            // For subscription mode, a price_id is required
            let price_id = req.price_id.as_deref().ok_or_else(|| {
                PaymentError::InvalidRequest("price_id required for subscription mode".to_string())
            })?;

            let line_item = stripe::CreateCheckoutSessionLineItems {
                adjustable_quantity: None,
                dynamic_tax_rates: None,
                price: Some(price_id.to_string()),
                price_data: None,
                quantity: Some(1),
                tax_rates: None,
            };
            params.line_items = Some(vec![line_item]);

            params.subscription_data = Some(subscription_data(req));
            // Tips never carry tax; subscriptions only when the caller found
            // the creator's tax settings active.
            if req.automatic_tax {
                params.automatic_tax = Some(stripe::CreateCheckoutSessionAutomaticTax {
                    enabled: true,
                    liability: None,
                });
            }
        }
    }

    Ok(params)
}

/// `subscription_data` for a subscription Checkout Session.
///
/// In destination mode the tier's Price lives on the platform account, so this is a destination
/// charge: each invoice's funds transfer to the creator's connected account
/// and the platform keeps `application_fee_percent`. Stripe accepts that fee
/// only alongside `transfer_data[destination]` (or a `Stripe-Account`
/// header), and with at most two decimal places.
fn subscription_data(req: &CheckoutRequest) -> stripe::CreateCheckoutSessionSubscriptionData {
    // Convert the cents-based fee to a percentage of the amount (Stripe
    // wants e.g. 10.0 for 10%). A zero fee — the default — is sent as no
    // fee at all rather than as `application_fee_percent: 0`.
    let fee_pct = req
        .platform_fee_cents
        .map(|fee| {
            let pct = match req.amount_cents {
                Some(amount) if amount > 0 => (fee as f64 / amount as f64) * 100.0,
                _ => 0.0,
            };
            (pct * 100.0).round() / 100.0
        })
        .filter(|&pct| pct > 0.0);

    stripe::CreateCheckoutSessionSubscriptionData {
        application_fee_percent: fee_pct,
        billing_cycle_anchor: None,
        default_tax_rates: None,
        description: None,
        invoice_settings: None,
        metadata: Some(req.metadata.clone()),
        on_behalf_of: None,
        proration_behavior: None,
        transfer_data: (req.charge_mode != ChargeMode::Direct).then(|| {
            stripe::CreateCheckoutSessionSubscriptionDataTransferData {
                destination: req.creator_account_id.clone(),
                amount_percent: None,
            }
        }),
        trial_end: None,
        trial_period_days: None,
        trial_settings: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// A $4.99/month tier: `calculate_fees(499, 0.10)` leaves a 46-cent
    /// platform fee.
    fn subscription_request() -> CheckoutRequest {
        CheckoutRequest {
            mode: CheckoutMode::Subscription,
            amount_cents: Some(499),
            currency: "usd".to_string(),
            creator_account_id: "acct_1CreatorTest".to_string(),
            platform_fee_cents: Some(46),
            success_url: "https://mm.example/subscriptions/s/success".to_string(),
            cancel_url: "https://mm.example/subscriptions/s/cancel".to_string(),
            metadata: HashMap::new(),
            price_id: Some("price_1TierTest".to_string()),
            charge_mode: ChargeMode::Destination,
            automatic_tax: false,
        }
    }

    fn tip_request(mode: ChargeMode, fee: Option<i64>) -> CheckoutRequest {
        CheckoutRequest {
            mode: CheckoutMode::Payment,
            amount_cents: Some(500),
            platform_fee_cents: fee,
            price_id: None,
            charge_mode: mode,
            ..subscription_request()
        }
    }

    /// A one-request Stripe stand-in: answers the next request with a
    /// checkout session and hands back that request's header lines.
    async fn one_request_stripe() -> (String, tokio::sync::oneshot::Receiver<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut seen = Vec::new();
            let mut buf = [0u8; 4096];
            let head_end = loop {
                let n = conn.read(&mut buf).await.unwrap();
                seen.extend_from_slice(&buf[..n]);
                if let Some(i) = seen.windows(4).position(|w| w == b"\r\n\r\n") {
                    break i;
                }
            };
            let head = String::from_utf8_lossy(&seen[..head_end]).to_lowercase();
            let body = serde_json::json!({
                "id": "cs_test_1",
                "object": "checkout.session",
                "url": "https://checkout.stripe.test/cs_test_1",
                "automatic_tax": { "enabled": false, "liability": null, "status": null },
                "created": 1_700_000_000,
                "custom_fields": [],
                "custom_text": {
                    "after_submit": null, "shipping_address": null,
                    "submit": null, "terms_of_service_acceptance": null,
                },
                "expires_at": 1_700_086_400,
                "livemode": false,
                "metadata": {},
                "mode": "payment",
                "payment_method_types": ["card"],
                "payment_status": "unpaid",
                "shipping_options": [],
                "status": "open",
            })
            .to_string();
            let answer = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            conn.write_all(answer.as_bytes()).await.unwrap();
            let _ = tx.send(head);
        });
        (base, rx)
    }

    /// Given the platform client, a direct charge's session is still created
    /// on the creator's account, and a destination charge's on the platform.
    #[tokio::test]
    async fn the_session_goes_to_the_account_its_charge_mode_names() {
        for (mode, header) in [
            (
                ChargeMode::Direct,
                Some("stripe-account: acct_1creatortest"),
            ),
            (ChargeMode::Destination, None),
        ] {
            let (base, head) = one_request_stripe().await;
            let platform = stripe::Client::from_url(base.as_str(), "sk_test_platform");
            let session = create_checkout_session(&platform, tip_request(mode, None))
                .await
                .expect("session");
            assert_eq!(session.session_id, "cs_test_1");
            let head = head.await.expect("request seen");
            match header {
                Some(line) => assert!(head.lines().any(|l| l.trim() == line), "{mode:?}: {head}"),
                None => assert!(!head.contains("stripe-account"), "{mode:?}: {head}"),
            }
        }
    }

    fn form_json(req: &CheckoutRequest) -> serde_json::Value {
        serde_json::to_value(build_params(req).expect("params")).expect("json")
    }

    #[test]
    fn direct_tip_has_no_transfer_data_and_no_zero_fee() {
        let v = form_json(&tip_request(ChargeMode::Direct, Some(0)));
        let pid = v.get("payment_intent_data");
        assert!(
            pid.is_none_or(
                |d| d.get("transfer_data").is_none() && d.get("application_fee_amount").is_none()
            ),
            "{v}"
        );
        assert!(v.get("automatic_tax").is_none(), "{v}");
    }

    #[test]
    fn direct_tip_keeps_positive_fee() {
        let v = form_json(&tip_request(ChargeMode::Direct, Some(50)));
        assert_eq!(v["payment_intent_data"]["application_fee_amount"], 50);
        assert!(v["payment_intent_data"].get("transfer_data").is_none());
    }

    #[test]
    fn destination_form_unchanged() {
        let v = form_json(&tip_request(ChargeMode::Destination, Some(0)));
        assert_eq!(
            v["payment_intent_data"]["transfer_data"]["destination"],
            "acct_1CreatorTest"
        );
        assert!(
            v["payment_intent_data"]
                .get("application_fee_amount")
                .is_none()
        );
        let v = form_json(&subscription_request());
        assert_eq!(
            v["subscription_data"]["transfer_data"]["destination"],
            "acct_1CreatorTest"
        );
        assert!(v.get("automatic_tax").is_none());
    }

    #[test]
    fn direct_subscription_has_no_transfer_and_tax_only_when_asked() {
        let mut req = subscription_request();
        req.charge_mode = ChargeMode::Direct;
        let v = form_json(&req);
        assert!(v["subscription_data"].get("transfer_data").is_none(), "{v}");
        assert_eq!(v["subscription_data"]["application_fee_percent"], 9.22);
        assert!(v.get("automatic_tax").is_none());
        req.automatic_tax = true;
        let v = form_json(&req);
        assert_eq!(v["automatic_tax"]["enabled"], true);
        // Tips never carry tax even when asked.
        let mut tip = tip_request(ChargeMode::Direct, Some(0));
        tip.automatic_tax = true;
        assert!(form_json(&tip).get("automatic_tax").is_none());
    }

    /// The tier's Price lives on the platform account, so the subscription
    /// is a destination charge: Stripe only accepts application_fee_percent
    /// with transfer_data[destination] (or a Stripe-Account header), and
    /// the creator gets paid only through that transfer.
    #[test]
    fn subscription_pays_the_creator_through_a_destination_transfer() {
        let data = subscription_data(&subscription_request());
        let transfer = data.transfer_data.expect("transfer_data must be set");
        assert_eq!(transfer.destination, "acct_1CreatorTest");
        assert_eq!(transfer.amount_percent, None);
    }

    /// Stripe rejects an application_fee_percent with more than two
    /// decimal places; 46 / 499 is 9.2184…%.
    #[test]
    fn subscription_fee_percent_has_at_most_two_decimals() {
        let data = subscription_data(&subscription_request());
        assert_eq!(data.application_fee_percent, Some(9.22));
    }

    /// The default fee is 0: the subscription must carry no
    /// application_fee_percent at all, and the creator still gets the
    /// whole transfer.
    #[test]
    fn zero_fee_subscription_sends_no_application_fee() {
        let mut req = subscription_request();
        req.platform_fee_cents = Some(0);
        let data = subscription_data(&req);
        assert_eq!(data.application_fee_percent, None);
        assert_eq!(
            data.transfer_data
                .expect("transfer_data must be set")
                .destination,
            "acct_1CreatorTest"
        );

        req.platform_fee_cents = None;
        assert_eq!(subscription_data(&req).application_fee_percent, None);
    }
}
