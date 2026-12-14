# Creator Terms — DRAFT, pending legal review

> Status: engineering draft for owner and counsel review. Do not present
> it as final legal text until it has been reviewed for the operator's
> jurisdiction. "Operator" means whoever runs this MatrixMedia server.

## Who can earn

A creator account that has completed Stripe Connect onboarding can take
card payments for donations and tiered subscriptions. Identity verification, payouts and
tax-document collection for the creator's connected account are handled
by Stripe Connect under Stripe's own terms.

## Fees

- No platform fee by default: out of the box the operator keeps no share
  of donations or subscriptions.
- An operator may configure a platform fee of up to 50%. Creator Studio
  shows the fee on the tiers page before a tier is published.
- Stripe's processing fees are separate from any platform fee (see
  Money flow).

## Money flow

- Card payments (donations and subscriptions) are Stripe destination
  charges on the operator's Stripe account: the payer pays the operator's
  Stripe account, and Stripe transfers the amount, less any platform fee,
  to the creator's connected account. Stripe bills its processing fees
  for these charges to the operator's Stripe account.
- Subscriptions renew monthly until cancelled. Tier changes are prorated
  by Stripe. A failed renewal enters a short grace period; access ends
  when the grace period lapses.
- Refunds and disputes are handled on the operator's Stripe account. When
  a payment is fully refunded or a dispute is opened, access to the
  related subscription is revoked and the subscription stops renewing. A
  partial refund does not end the subscription. MatrixMedia does not reverse the transfer to
  the creator by itself; whether a refunded or disputed amount is
  recovered from the creator is set by the operator's agreement with the
  creator.

## Taxes

The intended default is Stripe Tax, which calculates and collects sales
tax or VAT at checkout. This release does not turn Stripe Tax on at
checkout yet, so no tax is added to the price shown. Because the charges
are made on the operator's Stripe account, who registers for, collects
and files these taxes is set by the operator's agreement with the
creator. Creators remain responsible for tax on their own income.

## Content and conduct

Creators are responsible for the content they broadcast and for holding
the rights to it. The server operator may suspend earning features for
abuse, fraud, or unlawful content.

## Purchases are web-checkout only

Card payments for subscriptions and donations go through the web
checkout. The iOS and Android apps open that checkout in a browser: there
is no in-app purchase, and no app-store account is charged.

Lightning tips do not use the web checkout. When the creator has set a
Lightning Address, a tip goes straight from the viewer's wallet to the
creator's wallet: the operator never holds it and takes no share.

When the creator has not set a Lightning Address, tips work only if the
operator has turned on its own LNbits wallet service. Those tips are paid
into a Lightning wallet the operator runs, so the operator holds them, and
how they reach the creator is set by the operator's agreement with the
creator.
