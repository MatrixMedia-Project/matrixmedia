# Creator Terms — DRAFT, pending legal review

> Status: engineering draft for owner and counsel review. Do not present
> it as final legal text until it has been reviewed for the operator's
> jurisdiction. "Operator" means whoever runs this MatrixMedia server.

## Who can earn

A creator who has connected their own Stripe account can take card
payments for donations and tiered subscriptions. By default the account
is a Stripe Standard account that belongs to the creator: the creator
signs Stripe's own terms, and Stripe handles identity verification,
payouts and tax-document collection on that account. The creator can
disconnect it at any time from their Stripe dashboard.

## Fees

- No platform fee by default: out of the box the operator keeps no share
  of donations or subscriptions.
- An operator may configure a platform fee of up to 50%. Creator Studio
  shows the fee on the tiers page before a tier is published. When a fee
  is set, Stripe takes it from each charge on the creator's account and
  pays it to the operator; when it is zero, nothing is taken.
- Stripe's processing fees are charged to the creator's own Stripe
  account (see Money flow).

## Money flow

- The creator is the seller. Card payments (donations and subscriptions)
  are charged on the creator's own Stripe account, and they appear under
  the creator's name on the payer's statement and receipt. The operator
  never holds the money: it does not pass through the operator's Stripe
  account, and Stripe pays it out to the creator under the creator's own
  payout settings.
- The creator pays Stripe's processing fees on those charges, and the
  platform fee above, if any.
- Subscriptions renew monthly until cancelled. Tier changes are prorated
  by Stripe. A failed renewal keeps access for 3 days while the card is
  retried; access ends after that unless the payment succeeds.
- The creator handles refunds and disputes for their own sales, in their
  Stripe dashboard. When a payment is fully refunded or a dispute is
  opened, MatrixMedia revokes access to the related subscription and the
  subscription stops renewing. A partial refund does not end the
  subscription. Any amount returned to a payer or lost to a dispute comes
  from the creator's own Stripe balance.
- If the creator disconnects their Stripe account, Stripe keeps billing
  existing subscribers on the creator's account until each subscriber
  cancels there. Access to the creator's content through MatrixMedia ends
  at the end of the period the subscriber has paid for, and MatrixMedia
  sends each subscriber a message saying so. Ending that billing is a
  matter between the creator and the subscriber on the creator's Stripe
  account.
- Lightning payments (see below) go only to the creator's own Lightning
  Address and are never held by the operator.

## Taxes

The creator is the seller and is responsible for the tax on their sales:
registering, collecting and filing sales tax or VAT where required, and
for tax on their own income. Subscriptions can use Stripe Tax: when the
creator has turned Stripe Tax on in their own Stripe settings (with an
active status and a tax behaviour chosen), MatrixMedia asks Stripe to
calculate and collect tax at checkout using those settings. Donations
(tips) carry no tax at checkout. Creator Studio shows whether tax
collection is active for the creator's account.

## Content and conduct

Creators are responsible for the content they broadcast and for holding
the rights to it. The server operator may suspend earning features for
abuse, fraud, or unlawful content.

## Purchases are web-checkout only

Card payments for subscriptions and donations go through the web
checkout. The iOS and Android apps open that checkout in a browser: there
is no in-app purchase, and no app-store account is charged.

Lightning tips do not use the web checkout. A tip goes straight from the
viewer's wallet to the creator's wallet through the creator's own
Lightning Address: the operator never holds it and takes no share. A
creator who has not set a Lightning Address cannot receive Lightning
tips, and a Lightning tip to them is refused. There is no operator wallet
to fall back to.

## Operators running destination mode

The terms above describe the default direct-charge mode. An operator that
sets `MM_STRIPE_CONNECT_MODE=destination` makes card payments on the
operator's own Stripe account and passes the money on to creators, which
changes who is the seller, who bears Stripe fees, refunds, disputes and
tax, and who holds the money. Such an operator must adapt these terms
before using them.
