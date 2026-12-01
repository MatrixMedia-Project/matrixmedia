# Creator Terms — DRAFT, pending legal review

> Status: engineering draft for owner/counsel review (TWITCH-74). Do not
> present as final legal text until reviewed for the operator's jurisdiction.

## Who can earn

A creator account that has completed Stripe Connect onboarding can offer
donations and tiered subscriptions. Payouts, identity verification and
tax-document collection are handled by Stripe Connect under Stripe's own
terms.

## Money flow

- Payments are processed by Stripe. The platform fee shown in Creator
  Studio at the time of the transaction is deducted before payout;
  creators keep the remainder (historically 90–100% depending on the fee
  configured by the server operator).
- Subscriptions renew monthly until cancelled. Tier changes are prorated
  by Stripe. A failed renewal enters a short grace period; access ends
  when the grace lapses.
- Refunds and chargebacks: when a payment is refunded or disputed, the
  associated subscription access is revoked and the amount is recovered
  through Stripe's standard flows. Creators are responsible for amounts
  Stripe cannot recover.

## Taxes

Where Stripe Tax is enabled for the connected account, sales tax/VAT is
calculated and collected by Stripe. Enabling it, registering where
required, and filing remain the creator's responsibilities — the platform
does not file taxes on a creator's behalf.

## Content and conduct

Creators are responsible for the content they broadcast and for holding
the rights to it. The server operator may suspend earning features for
abuse, fraud, or unlawful content.

## Purchases are web-checkout only

Subscriptions and donations are bought through the web checkout. Mobile
apps link out to that checkout; no purchase is made inside an app store.
