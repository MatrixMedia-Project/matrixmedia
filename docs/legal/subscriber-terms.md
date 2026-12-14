# Subscriber Terms — DRAFT, pending legal review

> Status: engineering draft for owner and counsel review. Do not present
> it as final legal text until it has been reviewed for the operator's
> jurisdiction. "Operator" means whoever runs this MatrixMedia server.

## What a subscription is

A subscription is a monthly, auto-renewing payment to one creator for the
tier shown at checkout (price, currency and perks are displayed before
you pay). Access follows what you paid for: if a payment fails, access
continues briefly while the payment is retried, then ends.

## Who you pay

Payments are processed by Stripe on the operator's Stripe account. Stripe
passes the amount, less any platform fee the operator has set (none by
default), to the creator.

## Taxes

The intended default is Stripe Tax, which adds any sales tax or VAT due
where you live and shows it at checkout before you pay. This release does
not turn Stripe Tax on yet, so no tax is added to the price shown.

## Managing your subscription

From your account you can see each subscription's price, next renewal
date and receipts, and you can:

- **Cancel** — stops renewal; you keep access until the end of the
  period you paid for. No partial refund is issued. If your last renewal
  payment failed, cancelling ends the subscription at once.
- **Resume** — before the period ends, undoes a cancel; after it ends,
  starts a new subscription on the same tier through a new checkout.
- **Change tier** — the price difference is prorated by Stripe.

## Refunds and disputes

Refunds and disputes are handled by the operator through Stripe. When a
payment is fully refunded or disputed, access ends and the subscription
stops renewing.
Statutory refund and withdrawal rights in your country are not affected
by these terms.

## Buying on mobile: web checkout only

Subscriptions are bought through the web checkout. The iOS and Android
apps open that checkout in a browser: there is no in-app purchase, and no
app-store account is charged.
