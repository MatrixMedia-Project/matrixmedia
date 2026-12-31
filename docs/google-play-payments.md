# Selling to people who installed the app from Google Play

The MatrixMedia app plays broadcasts and takes tips. Tiers, free or paid, are sold on web pages, by the
people who run a server and the creators on it. Nobody from the project takes a share.

Google wants a share of digital sales in apps from its store
([payments policy](https://support.google.com/googleplay/android-developer/answer/9858738)). So **a server
sells nothing to people whose app was installed from Google Play, until its operator switches that on.**

| | |
|---|---|
| Setting | `monetization.google_play_payments` (Operator Console → System → Settings → Monetization) |
| At first | **off** |
| Counts | at once, without a restart |

## Where it is blocked

All of it is in one file: [`crates/mm-api/src/google_play.rs`](../crates/mm-api/src/google_play.rs).

An app says in every request where it was installed from:

```
X-MM-Client: matrixmedia-android/0.3.0 (android; build 18; source google-play)
```

With exactly the words `source google-play` between the brackets, and the setting off, the server refuses to
sell. Tiers that cost nothing are no sale: they are listed and can be taken.

| Request (under `/_mm/client/v1`) | Answer |
|---|---|
| `GET /creators/{id}/tiers`: the price list | only the free tiers; without any, 501 `MM_SUBSCRIPTIONS_DISABLED` |
| `POST /subscriptions`, for a tier that costs something | 501 `MM_SUBSCRIPTIONS_DISABLED` |
| `POST /subscriptions/{id}/resume`, when a subscription for money has ended | 501 `MM_SUBSCRIPTIONS_DISABLED` |
| `POST /subscriptions/{id}/change-tier`, from or to a tier for money | 501 `MM_SUBSCRIPTIONS_DISABLED` |
| `POST /streams/{id}/paywall/invoice`, `POST /recordings/{id}/paywall/invoice`: a paid share link | 501 `MM_MONETIZATION_DISABLED` |

`GET /subscriptions` goes on, but names a `receipt_url` only for an `active` subscription. After a payment has
failed, or when a subscription has ended, that page can be one that asks for the money.

**What goes on:** watching, also what was bought on the web; the own subscriptions, with cancelling and taking
a cancel back; tips; following and blocking; and everything a creator sets up for others, such as tiers and
the price of a share link. A broadcast with such a price still has it in its data (`paywall_price_sats`), and the
names and prices of the example tiers can be read by asking for the tiers of a room; nothing can be bought with
either. It is up to an app not to show them.

Other programs can read how a server stands in its public file `/.well-known/matrixmedia/operator.json`:
`mm_server.payment.google_play` is `true` or `false`. An older server does not say it; take that for `false`.

## When you switch it on

- **You are responsible for what is sold on your server**, and for everything Google asks for in return,
  including reports and fees.
- Google's agreement is with whoever publishes the app in its store. It can ask the publisher to change the app,
  or remove it, over what is sold on one server.
- Subscriptions and paid links are then sold to these people like to everybody else.

## What it does not do

- The note is what an app says about itself. Versions from before the note, and apps that leave it out, are
  served as before.
- Somebody who runs a server can change its code. This setting is what the server does by itself.
- **Tips are not blocked.** Google makes an exception for tips when all of the money goes to the creator and the
  giver gets nothing digital for it. Here all of it goes to the creator, and a tip opens nothing; its message is
  shown in a colour and stays on top for 30 seconds to 5 minutes, depending on the amount. If you take a fee of
  your own (`monetization.platform_fee_pct`, 0 at first), the money no longer goes to the creator alone: read
  Google's policy before you do. `monetization.donations_enabled` switches tips off, for everybody.
