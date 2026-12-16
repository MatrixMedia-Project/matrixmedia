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

You buy from the creator. Card payments are processed by Stripe on the
creator's own Stripe account: the charge, receipt and statement line
carry the creator's name, and the money goes to the creator, not to the
operator. The operator sets no platform fee by default; if it sets one,
Stripe takes it from the creator's payment. Tips (donations) are paid the
same way. A Lightning tip goes from your wallet to the creator's own
Lightning Address.

## Taxes

Because you buy from the creator, tax on a subscription is the
creator's to collect. When the creator has turned on Stripe Tax in their
own Stripe settings, it adds any sales tax or VAT due where you live and
shows it at checkout before you pay. Otherwise no tax is added to the
price shown. Tips carry no tax at checkout.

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

Refunds and disputes are handled by the creator on their Stripe account;
the operator does not hold your payment. When a payment is fully
refunded or disputed, access ends and the subscription stops renewing.

If the creator disconnects their payments from MatrixMedia, you get a
message saying so. Your access through MatrixMedia ends on the last day
of the period you paid for. Stripe keeps billing you on the creator's
account until you cancel there: use the link in your Stripe receipt, or
ask the creator.
Statutory refund and withdrawal rights in your country are not affected
by these terms.

## Buying on mobile: web checkout only

Subscriptions are bought through the web checkout. The iOS and Android
apps open that checkout in a browser: there is no in-app purchase, and no
app-store account is charged.
