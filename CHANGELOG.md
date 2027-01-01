# Changelog

All notable changes to MatrixMedia will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Upgrade notes
- **mm-core and mm-switch belong together, as always.** With an older mm-switch, H.264 broadcasts are not
  recorded, as before. With an older mm-core, the link to a recording of one opens a file that hardly any player
  can play until its MP4 is ready.
- **New, and off at first: cleaning up after closed Matrix accounts.** Until you switch it on, somebody who closes
  their account goes on paying for their subscriptions, as before. Set `closed_accounts.mode` to `report` in the
  dashboard and read in the log what it would do, then to `on`. It also acts on accounts closed long ago: with more
  than 10 of them it does nothing by itself, the log names them, and raising `closed_accounts.max_new_per_run`
  confirms them; lower it again afterwards. It needs `MM_SYNAPSE_ADMIN_TOKEN`, and also with payments switched off
  the Stripe key, if anything was sold before.
- **With a Synapse of your own: take mm-core's account off its limits** (one call, no restart; the command is in
  `docs/troubleshooting.md`, "First broadcasts are announced late"). The installer does it, also with
  `mmctl upgrade --to`. Without it everything works, but after 5 new channels in a short time the first broadcasts
  of others are announced late.
- **With a proxy of your own in front of MatrixMedia:** the new frame for other websites (below) needs one address,
  `/_mm/viewer/frame/{name}`, without `X-Frame-Options`. Everything else should keep it. Until you change that, the
  frame stays empty on other sites and nothing else is different. The route and its headers are in
  `deploy/templates/traefik-dynamic.tmpl.yaml` (`mm-creator-frame`, `creator-frame`); take the rule as it is there,
  because the viewer reads the address by the same one. The installer's own proxy gets it with the upgrade.
- **The viewer's pages no longer open inside other sites, also when your proxy allows it.** Only the new frame and the
  player of the share button (`/_mm/viewer/embed/{id}`) still do. With the installer's proxy nothing changes, because
  it forbids frames for all of them, the player included. With a proxy of your own or the all-in-one image: if a site
  shows `/_mm/viewer/watch/…` or `/_mm/viewer/recording/…` in a frame, link to it instead.

- **With a proxy of your own, or with the Helm charts: one more rule, for reports.** Two addresses of Matrix,
  `/_matrix/client/v3/rooms/{id}/report` and `/_matrix/client/v3/users/{id}/report`, have to go to mm-core. Without it
  nobody ever sees a report of a channel, as before. The rule for Traefik, nginx and Kubernetes, and how to check it, is in
  `docs/moderation/reports.md`. The installer's own proxy gets it with the upgrade, and `mmctl smoke` checks it.
- **Say who is told about reports** (Operator Console → System → Settings, General: `reports.notify_accounts`,
  `reports.notify_emails`, and for mail `email.smtp_url` and `email.from`). The installer names the owner on a new server; on
  one that exists you do it. Until then new reports go into the room for alerts, if there is one. The first time it also tells
  of reports of people that Synapse has kept until now. How to try it: `docs/moderation/reports.md`.

- **With a proxy of your own: the page shown during a restart** (below) has to be added there, otherwise people see your
  proxy's bare error, as before. Serve `deploy/templates/restart-page.tmpl.html` for 502, 503 and 504 of mm-web's pages only,
  keep the error code, and serve it from something that does not restart together with mm-web. The installer's own proxy
  gets it with the upgrade, with one more small container (`restart-page`).

### Added
- **While the server restarts, its web pages say so** instead of "Bad Gateway". The page looks every few seconds whether the
  server is back and then opens the address that was asked for. After five minutes it says that it takes longer than usual.
  Apps and programs get the same answers as before, and the error code stays, so monitoring still sees that the server is
  away. Not covered: a restart of the proxy or of the whole machine, and the frame for other websites.
- **A reported channel can be blocked, and closed**, in Operator Console → Moderation. The report shows what channel it is and who is in it.
  *Block* keeps MatrixMedia out: no broadcasts, no recordings, out of the search and the Feed, no new subscriptions, and those
  to this channel do not renew (the bot tells the subscribers; what is paid stays paid). An operator can undo it, the channel's
  owner cannot. *Close* is for good: Synapse also takes everybody of this server out and lets nobody in again, and they find a
  chat that says so. People of other Matrix servers go on without us. Nothing that was written is deleted. A third button locks
  all files of the channel. Migration V099 only adds. `docs/moderation/reports.md`.
- **Watching on a TV with Google Cast**, off at first. A person who watches a broadcast from a phone approves a TV, and the
  TV plays by itself from then on: the phone can be locked. One TV for each person, on the seat they have; whoever loses the
  right to watch loses the TV too, and Stop works from each of their devices. New settings `tv.enabled` and `tv.cast_app_id`
  (Streaming, both count at once), routes under `/_mm/client/v1/tv`, and `tv_way` in the details of a broadcast, which says
  whether a TV can show it. Google ties each server to a number of its own, and the app is built with it, so the apps in the
  stores do this only on the project's own server. No released app has the button yet. `docs/watch-on-tv.md`.
- **A reported message can be deleted, and its pictures and files locked**, in Operator Console → Moderation. The page shows what was
  written and which files came with it, never a picture. Deleting takes the edits along and works for everybody in the channel,
  on other Matrix servers too. Nobody can load locked files from this server any more, nor the same file sent again; they are
  not deleted and can be unlocked. What Synapse only says it did is looked up, and where something is not possible the page says
  why. New beside it: **Lock all their files** on a person, the only way to a picture in an encrypted chat, and **Done** beside
  "Dismiss". For reports about the safety of a child a copy of the message is kept first. Everything is in the list of actions.
  Where the bot is not in the channel this needs Synapse 1.157 or newer. `docs/moderation/reports.md`.
- **The admin is told about a report**, in a private room with the bot and by email. Within about a minute one message about
  all new reports goes to everybody named in the settings. In the room it says what was reported and where to look, not who
  reported nor what they wrote; a mail only says how many of which kind. Reports about the safety of a child come first and are
  marked, there and in Operator Console → Moderation. What does not get through is sent again, and one way that fails holds up
  no other. `POST /moderation/reports/tell-test` sends a test message every way.
- **Reports of channels and people reach the moderation page.** The apps always sent them, the Matrix way, to the
  homeserver. Synapse lists those of its own people, which are fetched now; for channels and for people from other servers
  the proxy hands Matrix's own two calls to this server. The apps need no change, and other Matrix apps work, too. Our own
  route (`POST /moderation/report`) takes `room` as well.
- **Nothing is sold to people whose app was installed from Google Play, until you allow it**
  (`monetization.google_play_payments`, off at first, counts at once). Google wants a share of digital sales in
  apps from its store. An app that says in its `X-MM-Client` line that it comes from there (`source google-play`)
  gets the answers of a server without subscriptions: no price list, no new subscription, no other tier, no invoice
  for a paid share link, and a link to an invoice only while the subscription runs. Watching, the own subscriptions
  with cancelling, tips and the tools of creators go on. No released app sends that note yet, so nothing changes for
  them. The public file `/.well-known/matrixmedia/operator.json` says how a server stands
  (`mm_server.payment.google_play`). What switching it on means for you: `docs/google-play-payments.md`.
- **You decide whether the apps show "Tip" and "Subscribe" in the Feed**, on the card of a running broadcast
  (`monetization.feed_tips` and `monetization.feed_subscriptions`, both off at first, both count at once). The apps
  read it in the public file `/.well-known/matrixmedia/operator.json` (`mm_server.payment.feed_tips` and
  `feed_subscriptions`); an older server does not say it, which means no. It is only about these two buttons: the
  server refuses nothing because of them, and whether it takes tips and sells subscriptions at all is set as before.
  "Subscribe" is only for the iPhone app, the Android app has no such button. No released app reads the two yet, and
  the Android app as released shows its "Tip" there in any case.
- **Tiers that cost nothing.** A creator can offer a tier for the price 0 (Creator Studio → My Tiers, or
  `POST /creator/tiers` with `price_cents: 0`), without a Stripe account. Whoever takes it (`POST /subscriptions`)
  has it at once: the answer has no payment address (`checkout_url: null`), which released apps take for "nothing to
  pay". It goes on until it is cancelled, and then ends at once, as it does when the creator removes the tier or
  blocks the person. Nobody gets from a free tier into one for money without paying: the two are not changed into
  each other, whoever wants the other one cancels first. After an attempt to pay, a free tier is only given when
  nothing can be paid or charged for that any more. `GET /creator/me/earnings` says how many subscribers pay nothing
  (`subscribers_free`). People with the app from Google Play see and take free tiers also while nothing is sold to
  them.
- **Free tiers that a creator lets people into.** For each tier that costs nothing the creator chooses who can join:
  anybody, or only whom they let in (Creator Studio → My Tiers; `needs_approval` in `POST` and
  `PUT /creator/tiers`). For the second kind people ask, with a few words if they like
  (`POST /tiers/{tier_id}/request`), and the creator says yes or no under "People who ask"
  (`GET /creator/me/tier-requests`, then `…/{id}/accept` or `…/{id}/decline`). Nobody gets in another way:
  subscribing, changing and resuming are refused with 403, which released apps show as an error. The bot tells the
  creator that somebody asks, at most once an hour, and the person that they are in; a no is not told. Whoever has
  a level sees everything below it, so the server keeps such tiers above all others, for money too, and above
  everybody whom the creator has not let in, and says why when it refuses one. What is made for such a tier is
  not in search or trending and not announced to other servers, and its members have no badge in the chat and no
  alert in the broadcast. The people in the room still see that there is a broadcast or a recording, with its title,
  as for every tier. With subscriptions switched off for the server, what is for sale opens to everybody in the room,
  as before; what is for people let in stays closed for all but its creator. New as well: a creator can take somebody out of a free tier
  (`POST /creator/me/subscribers/{id}/remove`). Requests go with a closed Matrix account.
- **A page for each creator.** Off until its creator switches it on (Creator Studio → Profile → My page), then
  everybody can open `/_mm/viewer/creator/{name}`: name, picture, a few words, the web page, what is live, the last
  recording, the tiers, and "Support". Broadcasts and recordings stand there by the rule of the public search: from
  public channels, in search, not encrypted, never what is only for people let in, and nothing rated for adults.
  Watching without an account needs a second choice of the creator, and then a link for everybody that they have
  made and not taken back. For a tier people sign in there with the name and password of an account of this server
  (`POST /auth/password`: the key an app gets, never the one of the dashboard; at most 30 tries an hour for an
  address and 60 for a name). Support goes from wallet to wallet, at any time and without an account
  (`POST /creators/{name}/support`): the server asks the creator's Lightning address for an invoice, passes it on
  and keeps nothing of it, so it is not among the earnings. New routes: `GET/PUT /me/page`,
  `GET /creators/{name}/page` and `…/page/picture`. The page goes with a closed Matrix account.
- **A frame for a creator's own website.** With the page switched on, Creator Studio → Profile → My page gives one
  line of HTML, dark or light. It shows on any site what the page shows: what is live or else the last recording, the
  tiers, and "Support". Every button opens the page on this server in a new tab. Nobody signs in or pays inside the
  frame, and it runs no script on the other site. `/_mm/viewer/frame/{name}` is the only address the installer's proxy
  lets other sites show; everything else stays forbidden there.
- **A web page in the profile.** Everybody can name a page of their own, on whatever site it is (Creator Studio →
  Profile; `GET/PUT /me/web-page`). Apps read it without a sign-in (`GET /creators/{user_id}/web-page`: the
  address, and the name of the site to show for it). Only `https://` addresses, without a name or password in them,
  at most 200 characters, and no page of this server itself. It needs neither payments nor a creator profile, and is not shown for somebody who is
  suspended. When the Matrix account is closed it goes with the other personal data (`closed_accounts.mode`, below).
- **Closing the Matrix account ends what it has here** (`closed_accounts.mode`, off at first). Until now somebody
  who closed their account in the app, in another Matrix app or through an administrator went on paying for their
  subscriptions, and their subscribers went on paying them. Switched on, the server asks Synapse every 15 minutes
  about everybody who has something here. When an account is closed: its subscriptions and those to it renew no
  more (the paid month stays paid, nothing is held or given back), its running broadcast ends, its stream keys
  and links stop working, its recordings are hidden, and nobody can start paying it. When the account opens again
  its recordings are shown again and it can be paid again; keys and links have to be made anew. A day later the
  bot tells the subscribers and the personal data here is removed; the recordings are deleted after 30 days
  (`closed_accounts.keep_recordings_days`; 0 keeps them hidden). Records of payments stay.
- **Broadcasts from OBS and other encoders can be recorded.** They send H.264, which mm-switch refused to
  record. Now it does, and the MP4 gets the very pictures that were sent, without a second encoding: better to
  look at, and little work for the server. An encoder has no record button, so there is a switch for creators,
  "Record my OBS broadcasts", beside the stream keys (Profile → Defaults; `GET/PUT /creator/me/ingest-recording`;
  off at first). The recording gets the creator's default tier for recordings. Until its MP4 is ready it is
  `processing`, and then `playback_url` is the MP4. Encoders must not send B-frames; such a broadcast is refused,
  and the card in the dashboard says so.
- **A recording survives a change of the video codec.** When a creator goes on with the phone after OBS, or the
  other way round, the recording ends there, complete, and the next part begins within a minute. Before, it was
  marked as failed.
- **A Lightning tip is worth its dollars.** The server counted 1,500 sats for a dollar, always; with a
  dollar at about 2,000 sats, a $5 tip was worth less than $4 to the creator. `GET /_mm/client/v1/lightning/rate`
  now names the real rate, and `POST /donations` takes the sats the donor has seen (`amount_sats`): the
  invoice asks for exactly that number, or there is no tip (409 `MM_RATE_CHANGED` with the new rate, 503
  `MM_RATE_UNAVAILABLE`). With `amount_sats`, a repeated request with the same `Idempotency-Key` gives the
  same tip while its invoice can still be paid; after that it is 409 `MM_TIP_ALREADY_PAID` or
  `MM_TIP_NOT_PAYABLE`, and no invoice. The invoice in the answer has `amount_sats`. The web viewer shows
  the sats and sends them.
  - The rate comes from mempool.space, asked at most every 10 minutes and only when somebody needs it, or is
    a number you set: `monetization.lightning_sats_per_usd` (dashboard, live). See "Lightning tips" in
    `docs/deployment.md`.
  - Requests without `amount_sats` are charged as before, because released apps show 1,500 sats for a dollar.
  - **For every Lightning tip**, with or without `amount_sats`: the invoice of the creator's wallet has to ask
    for exactly the sats the server asked it for. Before, an invoice over any number was passed on, and paying it
    counted as the whole tip. Now the tip is refused (402 `MM_PAYMENT_FAILED`) and nothing is stored.
- **The server tells an app which terms a new person has to accept.** The
  public route `GET /mm/v1/register/terms` answers with the version sign-up
  accepts (`tos_version`) and the operator's documents, in the form of the
  Matrix protocol's `m.login.terms` (`policies`). Two new settings hold the
  links: `matrix.signup_terms_url` and `matrix.signup_privacy_url`
  (`MM_SIGNUP_TERMS_URL`, `MM_SIGNUP_PRIVACY_URL`; live; `http(s)` only).
  On a server set up by the installer, enter them in the dashboard: its compose
  file does not pass these variables on. Without a link the route still names
  the version. Apps that do not read the route yet always send `v1` and show a
  fixed link of their own, so a server with another version refuses their
  sign-ups, as before.

- **A share-link guest can give their seat back.** `POST /_mm/client/v1/streams/{id}/public-leave` takes the
  viewer token of their join, expired or not. The web viewer calls it when the page closes, and before it joins
  again; web apps have `MMClient.publicLeaveStream`.

### Changed
- **One share link lets in 60 new viewers a minute.** Beyond that a join is answered with 429 and the time to
  wait, which the web client does by itself.
- **The highest number of viewers has a field of its own** (`mm_streams.peak_participants`, migration V087). The
  creator's statistics read it. `participant_count` is the number of seats taken now, and goes down with the
  viewers.
- **mm-core asks mm-switch who is watching on a server without payments too** (the pool sync). Until now it did
  so only where payments are set up.
- **`mmbot` and `mm-bot` are reserved at sign-up.** `mmbot` was offered as free and then refused with a server error,
  because it belongs to the bot; `mm-bot` looks like it. An account that already has the name `mm-bot` stays.

### Fixed
- **After a host comes back, the picture runs evenly at once.** When a phone lost its network for some seconds, or a
  host went on after a pause, people in a browser saw the picture stutter and stand still for some seconds more,
  although everything arrived. The media server told them that hardly any time had passed.
- **Encrypted broadcasts stay out of search and the directory rooms**, as intended: until now a broadcast started with encryption could still be announced there with its title.
- **The Feed no longer offers the broadcasts of somebody who has blocked you.** The player refused them already, and
  the search left them out, but the card and the broadcast under "Live now" were there, with a button that led to a
  refusal. `GET /feed` and `GET /streams/active-mine` leave them out now, and they are back after the block. People
  you have blocked yourself are hidden by the apps, as before.
- **Emojis sent in the player count on the card in the Feed.** The card counted only what was sent from the Feed
  itself, so a broadcast with many reactions could stand there with none. Reactions from before the update are not
  added.
- **New reports of messages no longer stop arriving after the first hundred.** mm-core always fetched the 100 oldest that
  Synapse has. Now it fetches from the newest back to the first one it knows, so those that were missed come in, too.
- **People from other Matrix servers can be kept out.** "Suspend" and "Unsuspend" asked Synapse first, which refuses
  accounts of other servers, and then did nothing here either. Now they take effect in MatrixMedia first. When Synapse
  does not play along for an account of this server, the answer says so and the report stays open. Closing an account
  of another server is refused with the reason.
- **A suspension ends the running broadcast** and keeps its recording back; closing an account does, too. A suspended
  account can no longer take out, change or renew a subscription, nor be let into a free tier. What it pays for already
  goes on until it is cancelled.
- **Ending a broadcast, deleting a recording and closing an account are written into the list of moderation actions**
  also when it is done outside of the moderation page.
- **No alert is lost after a restart of mm-core.** Messages to the operators' room were numbered from 0 after each start,
  and Synapse takes a message with a number it has seen in the last half hour for the old one, without an error.
- The moderation page says how many reports "Sync now" brought ("undefined" before).
- **The search no longer locks creators out of their own broadcasts and recordings.** `GET /discover/search` marked
  what is for a subscriber tier as `locked`, without its room, for the creator who made it too, because nobody has a
  subscription to themselves. For everybody else nothing changes.
- **The first broadcast of a new channel is announced, also when many start at the same time.** The bot has to be in
  the channel to announce a broadcast there. Synapse takes 5 invitations of one account in a row and then one in 5.5
  minutes, counted for the whole server, and mm-core sent one at every start and every end, also where the bot was
  already. When they were used up, a broadcast in a new channel appeared neither in the channel nor in the Feed, and
  nobody was told; one from OBS there could not be ended by its encoder. Now:
  - only a channel without the bot needs an invitation, and a public one not even that;
  - when Synapse refuses, the broadcast starts at once, and mm-core announces it as soon as Synapse lets the bot in,
    with what is true by then. A restart of mm-core in that time leaves it unannounced;
  - the installer takes mm-core's own Synapse account off the limits, so that Synapse does not refuse. Everybody
    else stays limited. A new alert, `MMBotInvitesRefused`, says when it is missing;
  - "Enable MatrixMedia" in the dashboard answers 429 `MM_RATE_LIMITED` with the time to wait, not a server error.
- **A follower has one room for the notices of a creator, never two.** Each follower is told of broadcasts and
  recordings in a hidden room of their own, and the server makes it when it is needed first. When somebody followed
  at the moment in which the creator's followers were being told, it made two, and the second took the place of the
  first. Some notices went into the one, some into the other, and whoever unfollowed or was blocked stayed in one of
  them. Now the first one counts, and the follower is taken out of the other. Second rooms from before stay as they
  are.
- **A new tier at a level whose tier was removed** ended in an error of the server (500). Now the answer says why it
  is refused (409 `MM_TIER_LIMIT_REACHED`): a level keeps its tier, so that nobody who still has it finds
  themselves on another one with another price.
- **Recordings of phone broadcasts no longer stand still for a second.** While a sender finds out how much the line
  carries, it sends packets of nothing but padding. mm-switch took them for the beginning of the next picture and
  lost that one, and with it everything up to the next full picture. 0.13.0 has this fault too. Recordings made
  before are not repaired.
- **Recordings of slides and still screens keep their pictures.** A picture went into the recording only when the
  next one arrived. One that stayed for more than half a minute was lost, and so was nearly every picture that came
  more than half a second after a packet of padding. The last picture before a pause or a new connection was always
  lost. Now a picture is written as soon as it is complete. After a disturbance of the line, recordings with a
  camera find back to the picture sooner, too. Recordings made before are not repaired.
- **Recordings: after a mute the sound stays with the picture.** Our Android app sends no sound while its
  microphone is muted, and its clock stands still meanwhile. After a mute of 30 seconds, all the sound that
  followed was 30 seconds too early in the recording. Recordings that exist already are not repaired. Whoever
  watched live heard the sound at the right time.
- **A browser without H.264 can watch again.** The web viewer asks for two video formats since broadcasts from OBS
  have a picture there. mm-switch refused a browser that has only one of them with 500, also for broadcasts from
  phones. It now leaves the other one out. Firefox is in that state right after it is installed. A broadcast from
  OBS still has no picture there, only sound.
- **OBS and other encoders can stream to a server set up with the installer.** Every such stream was refused with
  502: mm-switch was not told where to ask whose stream key it is. The installer, the all-in-one image, the
  example and the manual guide now set `MM_CORE_INTERNAL_URL`, and `MM_CORE_INTERNAL_TOKEN` where mm-core wants a
  token (`MM_ALERT_WEBHOOK_TOKEN`). An installed server gets both with `mmctl upgrade --to`. With a setup of your
  own, add them to mm-switch.
- **The end of a broadcast is carried out to its end.** It stopped half-way when whoever had asked for it hung up:
  the host's app, an administrator's browser, or mm-switch for OBS, which waits five seconds and does not ask
  again. Then viewers saw the broadcast as live for about ten minutes more, or its end and its recording were
  never announced. An end that a restart of mm-core cuts off is finished after the start.
- **Firefox shows broadcasts behind a VPN too.** Firefox offers a second connection channel that it does not use.
  When a network gave mm-switch a direct way to that channel, such as a VPN, it could choose it, and the page
  stayed without picture and sound for ever. mm-switch now leaves that channel out, for viewers and for those who
  broadcast.
- **The web viewer starts sooner on computers with several networks.** With a VPN or a virtual machine, Firefox
  could wait 12 seconds for answers from networks that lead nowhere. The viewer now waits 3 seconds at most.
- **Whoever loses the right to watch is disconnected.** The right to watch was checked only when somebody joined,
  so they went on watching until the broadcast ended. Now mm-core asks again every 10 seconds, and the media
  server hangs up on:
  - anybody who is not in the channel any more (banned, removed, or left),
  - anybody whose subscription ended, or who does not have the tier the host asks for since then. A failed payment
    keeps access for three days, as before, and the news of a renewal has a day to arrive,
  - the guests of a share link the host revoked, or of a broadcast that is not open to links any more. A link
    whose time runs out lets nobody else in; its guests stay, and the host can still revoke it,
  - accounts suspended by a moderator, and people the host blocked.

  Most are gone within 10 to 20 seconds; when paid time runs out it can be a minute and a half. A question that
  Synapse, Redis or the database does not answer disconnects nobody. Needs the switch secret
  (`MM_SWITCH_AUTH_SECRET`) and the Synapse admin token. Broadcasts published through LiveKit are not checked. The
  token of a join opens mm-switch for five minutes; whoever comes back with it is disconnected again in the next
  round. mm-core opens up to four more database connections for this, beside `MM_PG_MAX_CONNS`.
- **A share link that costs sats opens after paying, with an ordinary wallet too.** The page waited for a
  confirmation that the server could not give any more since it stopped taking creators' payments through its own
  wallet. Only a wallet in the browser or a pasted preimage helped, and after 30 minutes the page said "expired
  without payment", also to people who had paid. Now:
  - mm-core asks the creator's wallet service whether the invoice is paid (LUD-21), and the video opens by itself.
    Alby, Blink, Coinos and Breez can be asked, for example; Wallet of Satoshi, ZBD and Fountain cannot. The money
    still goes from wallet to wallet, and only the right preimage counts as a yes.
  - For the others the page warns before it shows the invoice: the viewer needs the preimage from their own wallet.
    When no answer comes within a minute, the field for it opens in any case.
  - The browser keeps the invoice, and a secret it made before paying. A page that was closed or loaded anew, an
    answer that got lost, or a payment that comes late still opens the video, as long as the link works. A single-use
    link that was opened once stays closed.
  - The page shows a QR code, and says until when the link works and that a single-use link opens only once. It asks
    on for as long as it is open, also when the time to pay the invoice is over.
  - No new invoice for a live broadcast without a free place, for a single-use link that is already paid, or for a
    link that ends within ten minutes. Whoever has paid and finds the broadcast full gets in as soon as a place
    is free.
  - One link gives at most 120 invoices a minute, 10 of them to one address (429 `MM_RATE_LIMITED`).

  `POST …/paywall/invoice` takes an optional `access_token` and answers with `wallet_confirms`, `payable_for_secs`,
  `link_ends_at` and `single_use`; migration V090. For demos, mm-fakestripe has the addresses `autopay@…`, which pays
  its invoices itself, and `silent@…`. Update mm-core before the web pages, or together with them.
- **Suspended accounts and people the host blocked cannot join a broadcast** (401 `MM_FORBIDDEN`). Until now
  neither stopped anybody from watching.
- **A silent Synapse no longer ends broadcasts on the screen.** While Synapse did not answer, the list of a
  channel's broadcasts was empty, and the apps told people who were watching that the broadcast had ended. A join
  said 404, as to a stranger. Now both answer 503 `MM_HOMESERVER_UNREACHABLE`, and the apps keep what they have,
  also the versions that are out. So does everything else about a live stream that only its viewers may see:
  details, participants, tips, ad decision, the viewer proxy. Nobody sees more than before, and without
  `MM_SYNAPSE_ADMIN_TOKEN` nothing changes.
- **Seats are given back.** A broadcast has 50 seats, the host's included, and a closed tab kept its seat until
  the broadcast ended. About 50 reloads of a share link filled a broadcast. Now a viewer who is on no media
  server for five minutes loses the seat; coming back takes a new one. No seat is freed while a media server
  does not answer or the broadcast is paused, and never the host's.
- **Two people who join at the same moment cannot both take the last seat,** and a viewer who finds a full
  broadcast no longer spends their single-use link.
- **Ending a recording no longer keeps a processor busy.** Because of a fault in a library, the end of many
  recordings, phone broadcasts included, cost about a second of a whole processor. The files are the same.
- **The web viewer says why the picture stopped.** Whoever was disconnected saw a frozen picture under "LIVE". Now
  the page joins once more. Whoever may still join, after a lost connection for example, gets the picture back.
  Everybody else reads why it stopped: the link does not open the broadcast any more, or it is for subscribers
  now. "Try again" asks anew. A link for one visit does not open a second time after a lost connection either, as
  before. A page that was open before the update has to be loaded again.
- **The web viewer shows the picture of broadcasts from OBS and other encoders.** They send H.264, which
  mm-switch delivers on a video track of its own; the viewer and the web SDK asked for one track only, so there
  was sound and a black picture. They now ask for both and follow the live one, also from an ad to the broadcast
  and back.

## [0.13.0] - 2026-12-23

### Upgrade notes
- **Upgrade with `mmctl upgrade --to <tag>`, or run the new installer.** Both take the images,
  `docker-compose.yml` and the configuration files from the same release, and these belong together. Plain
  `mmctl upgrade` stays on the release you have.
  - **Copy your `.env` first.** The installer and `mmctl upgrade --to` write it anew and keep only the
    settings the installer knows. Other lines are gone afterwards, without a message, and the defaults apply.
    Examples are `MM_FLEET_MODE`, `MM_BILLING_ENABLED`, `MM_LADDER_MODE`, `MM_FLEET_FANOUT_IMAGE`,
    `MM_FLEET_FANOUT_SSH_KEY`, `MM_TURN_SHARED_SECRET`, `MM_SWITCH_PRIVATE_VIEWER_LIST` and `TRAEFIK_IMAGE`.
    Add your lines again right after the upgrade and run `mmctl start`. The backup taken before the upgrade
    (`config-<time>.tar.gz`) has the old file too. Settings saved in the Operator Console stay.
  - If `.env` sets `MM_VERSION` or `MM_SWITCH_VERSION`, remove these lines first: they win over the new
    release.
  - If you installed with `MM_PUBLIC_IP` (and `MM_ALLOW_PRIVATE_IP=1`) set, set them again, for example
    `MM_PUBLIC_IP=<address> mmctl upgrade --to <tag>`. The installer does not read them from `.env`. It looks
    the address up again, and a server installed with `--no-domain` gets its name from that address.
  - A configuration file that you edited is replaced, because it has to fit the new release. Yours is kept
    beside it as `<file>.mm-yours-<time>`: copy over what you still need.
  - In `.env` a value with a space or a special character needs quotes (`NAME='My Server'`). Plain
    `mmctl upgrade`, `mmctl init` and `mmctl rotate` stop at a line without them and name it.
- **The way back to v0.12.1 is the backup (`mmctl restore`).** The database only moves forward, so do not
  start an older mm-core on it. After going back, `mmctl restore` ends with the error that the server does not
  pass its test, and `mmctl check` fails: the new `mmctl` also tests the recording links of this release. If
  the warning about recordings is the only one, the restore is complete.
- **Saved links to recordings stop working.** A link to a video or a caption track under `/_mm/recordings/`
  now works only with the signature mm-core puts on it, and it ends after 12 to 13 hours. Links saved earlier
  answer 403, and so do the caption links in older `feed.recording.available` events. Apps must ask the API
  for a current link. Links to preview pictures keep working.
  - The installer and the all-in-one image set the check up by themselves. If another proxy serves
    `/_mm/recordings/`, update mm-core first, because the check needs its new route. Then take over the
    recordings part of `deploy/templates/nginx.tmpl.conf`, which needs nginx 1.27.3 or newer.
- **Deleting a recording now deletes its files for good.** This includes the retention cleanup
  (`POST /_mm/admin/v1/recordings/cleanup`, `recording.retention_days`, default 90). Files of recordings that
  were deleted before this upgrade are left alone and may still be in the recordings folder; their rows in
  `mm_recordings` have the status `deleted`. Migration V084 only adds the empty table
  `mm_recording_file_deletions`.
- **Servers without payments** (`MM_MONETIZATION_ENABLED=false`, the default) now keep and show their
  recordings: in the app, in the room, for followers, and in search for listed rooms. Captions run for
  creators who chose them. End running streams before the upgrade of such a server. Recordings made before it
  have no entry; their files stay on the volume.
- **Some recordings that were free may need a subscription.** On its first start mm-core runs migration V083,
  which raises existing recordings to the strictest tier that applied to them (see "Recordings get the
  strictest tier that applies"). It never lowers a tier. The host's default counts only when it was last saved
  before the recording was made. A host opens a recording again with
  `DELETE /_mm/client/v1/gates/recording/{id}`.
- **`MM_SWITCH_AUTH_SECRET` is required.** Without it mm-switch does not start, and the compose template and
  the example stop with an error. A value of only spaces counts as empty. Installs made with `install.sh` and
  the all-in-one image already have one. With a setup of your own, set it before you upgrade
  (`openssl rand -hex 32`), to the same value for mm-core and mm-switch. `MM_ALLOW_UNSIGNED_SWITCH=true` lets
  mm-switch start without a secret and without authentication. Use it only for development, or where nothing
  but mm-core can reach the port. Fleet nodes always need the secret.
- **H.264 streams published to mm-switch, as OBS does over WHIP, can no longer be recorded.** Such recordings
  had no usable picture. Starting one is now refused with a clear error (see "Changed"). Watching these
  streams works as before.
- **New networks and limits in the compose file.**
  - Two Docker networks have fixed addresses, `10.213.47.0/24` and `10.213.48.0/24`. Check that nothing else
    on the server uses them.
  - `mm-live-engine` is limited to 1 GB of memory and 2 processors. If many streams have live captions, raise
    `MM_LIVE_ENGINE_CPUS` in `.env`, but not above the number of processors the server has.
- **Traefik no longer reads container labels.** Its routes come only from `config/traefik-dynamic.yaml`. If a
  container of your own was published by its labels, add a route for it to that file. A later
  `mmctl upgrade --to` or installer run replaces the file and keeps yours beside it: copy the route over
  again.
- **Traefik 3.7.3 or newer** is needed for the new access log option. The compose file uses `traefik:v3.7`; an
  image of your own (`TRAEFIK_IMAGE`, see the first note) has to be that new as well. The mm-web image needs
  nginx 1.27.3 or newer and stops its build otherwise.
- **Backups on an existing server.** The upgrade does not switch the new nightly backup on, because it could
  fill a small disk. Look at the free space, then run `mmctl backup --nightly on`. Media archives are now kept
  by number and no longer by age: the next successful `mmctl backup --media` deletes all but the newest two.
  To keep more, set `MM_BACKUP_KEEP_MEDIA` in `.env` first (`0` keeps all). With `MM_BACKUP_KEEP_DAYS=0` all
  are kept unless you set a number.
- **Rooms with a recorded streaming owner.** Owners recorded before the upgrade stay. One who does not manage
  the Matrix room can no longer change its streaming settings, and nobody else can until the record is
  removed. "Streaming Owner of a Room" in `docs/operations-runbook.md` has the query that lists the owners and
  the call that removes one.
- **`MM_SYNAPSE_ADMIN_TOKEN` is needed for more.** Without it nobody can change a room's streaming settings,
  and only the host can edit a stream. The installer sets it.
- **If you roll the images one by one,** start the new mm-core first, then mm-switch and the others. The new
  mm-core works with the old mm-switch. The old mm-core answers 500 `MM_INTERNAL` when the new mm-switch
  refuses a recording. The new `config/nginx.conf`, which is not part of the mm-web image, cannot send
  recordings without the new mm-core. mm-switch alone can go back to v0.12.1; mm-core cannot.
- **Building from source needs Rust 1.94.1 or newer.** An old local copy of the build image stops with a clear
  message; `docker pull rust:1-slim-bookworm` renews it. The image build fetches Go 1.26.12 by itself. The
  images of this project need nothing.
- **Setups made from the examples or the manual guide.**
  - This project publishes its images only under `ghcr.io/matrixmedia-project`. If `.env` has
    `MM_REGISTRY=ghcr.io/matrixmedia`, change it. The manual guide (`docs/deploy-poc.md`) named other images
    in the compose file and the manifests: change them to `ghcr.io/matrixmedia-project/matrixmedia-mm-core`
    and `ghcr.io/matrixmedia-project/matrixmedia-mm-switch` with the new version.
  - Set `MM_SWITCH_AUTH_SECRET` for mm-switch in the guide's Kubernetes example too, with the value mm-core
    has, and fill it in if you use `examples/selfhost/.env.example`.
  - If your proxy sends all of `/_mm/` to mm-core, use the public paths listed in the guide instead.
- **Helm: upgrade with `--reset-then-reuse-values`** (Helm 3.14 or later). `--reuse-values` keeps the old
  chart's image name and health checks. With an older Helm, pass your own values file with `-f`. Before you
  upgrade `infra/helm/matrixmedia`:
  - if your values set `path: /` for an Ingress host, remove that host's `paths`; it then gets the public
    paths from `ingress.paths`;
  - check `config.database.maxConnections`: it now takes effect as the size of the database pool.
- **Relays need `fleet.create_backend_fanout = api`.** With `fleet.media_path = relay_after_threshold` and the
  default backend (`terraform`), no relay is made and every viewer stays on the main server. The upgrade does
  not change saved settings: mm-core starts as before and logs a warning. Set the backend to `api` to get
  relays (mm-fleet-runner then rents machines, up to `fleet.max_relay_nodes`), or set `fleet.media_path` to
  `core`.
  - Rented relays boot the image in `fleet.fanout_image` (`MM_FLEET_FANOUT_IMAGE`). If you pinned it in the
    config file or in a setup of your own, set it to the new release, or relays do not get the relay fixes
    below. `mmctl upgrade --to` and the installer remove a pin in `.env`; relays then boot the `latest` image
    unless you add it again.
- **TURN and private addresses.** The TURN server relays to public addresses only. If your server was
  installed with a private address (`MM_ALLOW_PRIVATE_IP=1`) and your devices need TURN, add
  `--allowed-peer-ip=<MM_PUBLIC_IP>` to the command of `coturn` in `docker-compose.yml` and run `mmctl start`.
  Add it again after every `mmctl upgrade --to`. With the coturn chart, list media servers that have private
  addresses in `allowedPeerIps`.
- **Ad links must be `https://`.** Migration V085 removes other links from existing ads, `http://` included,
  and keeps them in `mm_ad_removed_links`. The ads keep playing, without a link. The query that lists them is
  in `docs/operations-runbook.md`; ask the ad's owner for an `https://` link.
- **Lightning wallets need a public `https://` address.** Demo mode also takes wallets on `localhost`,
  `*.local` and `*.test`.
- **Federation lists:** a deny entry now covers the whole host, on every port. Check that you do not block a
  host of which you want to allow one port. Capital letters make no difference in either list. An allow entry
  must still have exactly the port of the server name.
- **mm-switch in single-port mode** (`MM_SWITCH_UDP_MODE=mux`) needs `MM_SWITCH_PUBLIC_IP` on a host with
  several addresses; otherwise packets can arrive out of order. mm-switch says so when it starts. The default
  mode with a range of ports and the all-in-one image need no change.
- **An empty `MM_SWITCH_STUN` now switches STUN off.** Before, mm-switch used its default server
  (`stun:stun.l.google.com:19302`) for an empty value too. To keep it, do not pass the variable.
- **mm-dns: claiming a name needs a secret.** This matters only if you run the separate `mm-dns` service; the
  installer does not set it up. Put a secret of at least 32 characters into a file, name the file in
  `MM_DNS_CLAIM_SECRET_FILE`, and send the secret in the `X-MM-Claim-Secret` header of every `POST /v1/claim`.
  Without the setting the call answers 403 `claims_disabled`. If the setting names a file that is missing,
  unreadable or too short, mm-dns does not start.

### Added
- **A recording goes on by itself** after mm-switch was restarted or an encoder came back. mm-core looks once
  a minute and goes on in a new part: `{stream_id}_rec2`, `_rec3` and so on. What was recorded before is kept,
  so one stream can have several recordings. A recording that its host paused stays paused. After five parts
  in an hour, or five starts that fail, mm-core gives up and logs an error; the host then has to press record.
  - **For client developers:** use the `recording_id` and `segment` that
    `POST /_mm/client/v1/streams/{id}/record` returns.
- **Nightly backups, and a copy at a second location.** A first install now writes a job that runs
  `mmctl backup` every night at 03:17 (`/etc/cron.d/matrixmedia-backup`), unless a backup job already exists
  or `MM_BACKUP_NIGHTLY=false` is set. `mmctl backup --nightly on` and `off` switch it.
  - `MM_BACKUP_COPY_CMD` in `.env` is the full path of a program that gets the new files after every
    successful backup. If only that copy fails, `mmctl backup` ends with exit code 3, and an upgrade goes on.
    The files contain every secret of the server, so the second location must be encrypted.
  - `docs/disaster-recovery.md` now describes backup, restore and the move to a new server.
- **`mmctl upgrade --dry-run`** says which configuration files an upgrade would change, and changes nothing.
- **Admin API: captions of recordings.** `GET /_mm/admin/v1/recordings` now returns `caption_urls`, `summary`,
  `caption_status` (`none`, `processing`, `ready` or `failed`), `caption_error` and `encrypted` (the stream
  was end-to-end encrypted). `POST /_mm/admin/v1/recordings/{id}/captions/rerun` queues the captions again,
  like the same route of the client API.
- **Admin API: `DELETE /_mm/admin/v1/rooms/{room_id}/stream-permissions`** forgets who controls streaming in a
  room: the recorded owner, the mode and the list of allowed people. Everybody in the room may stream there
  until somebody who manages it claims it again and sets new rules. It answers 404 when nothing is recorded.
- **mm-switch: routes for the files of a recording.** They need the server role.
  - `DELETE /api/recordings/{id}` deletes the video, the MP4, the picture and the caption files, and answers
    with `id` and `deleted`, the number of files. It can be repeated. While the recording is being written,
    finalised or converted it answers 409 `recording_in_use`.
  - `POST /api/recordings/{id}/mp4` makes what a recording lacks: the MP4, the picture, its size and duration.
    It answers 202 when the conversion is queued or running, 200 when there is an MP4 already, 404
    `no_recording` when there is no `.webm`, and 409 `recording_in_use` while the recording is being made or
    deleted. mm-core calls it when a restart of mm-switch cut a conversion off.
  - `GET /api/sources` has the new field `recorder` for each source (`none`, `recording`, `paused`, `finished`
    or `failed`), and `recording_id` when there is a recorder.
- **`MM_TRANSCODE_THREADS`** (environment variable of mm-switch, default 2): the threads of the MP4 encoder.
- **Metrics.** New: `mm_fleet_relay_start_failures_total{provider}`, `mm_fleet_relays_silent` and
  `mm_fleet_relays_lost_total{provider}`. `mm_background_task_heartbeat_timestamp_seconds` covers four more
  background loops: `recording_file_deletions`, `federated_catalogue_pull`, `subscription_reconcile` and
  `lapsed_cancellations`.
- **Flutter SDK: `MMRecording.thumbnailUrl`,** the link to a recording's preview picture (`thumbnail_url`), or
  null when the server has none.

### Changed
- **Recordings**
  - mm-switch records only VP8 video and refuses anything else at the start.
    `POST /_mm/client/v1/streams/{id}/record` answers 400 `MM_INVALID_REQUEST` with the reason, and no
    recording is created. When the codec is known only later, or the host publishes again with another one,
    the recording stops and gets the status `failed`.
  - Deleting a recording that is still running answers 409 `MM_STREAM_ACTIVE`; end the stream first. The
    retention cleanup leaves such a recording for later. A moderator's takedown stops the recording and then
    deletes it. Without the media server's answer it is 503 `MM_SFU_UNAVAILABLE`, and nothing is deleted.
  - The MP4 encoder uses 2 threads, so that live streams keep the processor. A conversion takes two to three
    times as long, and may take three times the length of the recording (at least an hour).
    `MM_TRANSCODE_TIMEOUT_MIN` still sets one fixed limit instead.
  - Captions are run again only for a finished recording that is stored on this server and not encrypted. An
    unfinished one answers 409 `MM_STREAM_ACTIVE`, one that captions cannot be made of 400
    `MM_INVALID_REQUEST` with the reason, and an unknown or deleted one 404.
  - Followers hear about a new recording in the background, and only those who may watch it. Without
    subscriptions that is everybody.
- **mm-switch: starting and closing a recording checks its id.** `POST /api/sources/{id}/record` answers 409
  `recording_id_mismatch` while another recording is running or paused, `recording_exists` when the id has a
  file already, `recording_failed` when the recorder of this id gave up, and `recording_in_use` while its
  files are being deleted. Video that is not VP8 answers 422 `unsupported_codec`.
  `POST /api/sources/{id}/record/finalise` takes an optional `recording_id` and then closes only that one.
- **`mm_switch_recorder_write_errors_total` counts recordings, not writes.** A recording that a disk error
  ended or kept from starting counts once. If you have an alert on this metric, let it fire on any increase.
- **Rooms:** claiming a room, changing who may stream there and switching MatrixMedia on or off need a member
  of the room who may change its settings (power level 50 or more, and at least the room's `state_default`).
- **Room routes check the room id.** The routes under `/_mm/client/v1/rooms/{room_id}/` answer 400
  `MM_INVALID_REQUEST` when `room_id` is not a Matrix room id, such as an alias (`#room:example.org`). Ids of
  version 12 rooms, which have no server part, are accepted.
- **Editing a live stream** (`PATCH /streams/{id}`): a moderator has to be a member of the room, too.
- **Donations of a stream** (`GET /streams/{id}/donations`) are listed for signed-in people who may see the
  stream; others get 404, and a request without a login 401, so clients must send the user's token. Only the
  host sees full Matrix ids in `donor_display_name`, everybody else the part between `@` and `:`.
- **Ads:** an ad is given to someone who is watching, one at a time and at most six a minute. Otherwise
  `GET /streams/{id}/ad-decision` answers `no_ad` with the reason `not_watching`, `ad_break_active` or
  `rate_limited`, and 404 for a stream the caller may not see. `GET /recordings/{id}` keeps the same two
  limits: while an ad is running for this person on the same stream, or after six in a minute, the recording
  comes without `ad_policy`. Play it without an ad then.
- **Share-link guests** are shown to others as `guest-` and a short code. The operator's federation page no
  longer lists them as viewers from another server.
- **A failed Lightning payment** says whether the amount, the message or the wallet is the reason. A wallet
  may redirect a request at most three times, each time to a public `https://` address.
- **`mmctl upgrade` renews the configuration files** of the installed release, so a setting you changed in
  `.env` reaches the files that use it. A file that you edited stays, and the new version goes beside it as
  `<file>.mm-new`. The new files are checked first, and containers that use a changed file are restarted.
- **`mmctl backup --media` saves more, and `mmctl check` warns earlier.** The media archive now also holds the
  `mm-data` volume (such as the pictures of support tiers) and the two advertising folders. It is written only
  if 1 GB stays free. Otherwise the configuration and database backup of that run is kept, but the command
  ends with an error, and nothing is copied to the second location. `mmctl check` warns when the newest backup
  is older than two days (before: a week) and when `MM_BACKUP_COPY_CMD` is not set.
- **The proxy's access log** holds paths without query strings.
- **The server says so when relays are asked for but nothing makes them.** `PATCH /_mm/admin/v1/settings`
  answers 400 to `fleet.media_path = relay_after_threshold` until `fleet.create_backend_fanout` is `api`; both
  may come in the same request. The backend cannot go back to `terraform` while the media path counts on
  relays. The `fleet tick` log line of mm-fleet-runner gives the first reasons why something was not done.
- **No transcoder is rented for a broadcast yet,** because it had no work to do and was billed until the
  broadcast ended. This holds whether `fleet.create_backend_transcode` is `api` or `terraform`. A broadcast
  that opted in to GPU transcoding runs without it, and the opt-in stays saved. Test boots work as before.
- **mm-switch needs less processor time for each viewer:** it no longer keeps statistics for every packet.
- **Search results on Creator Studio's Discover page are no longer links:** viewer pages need a share link.

### Fixed
- **Recordings, captions and the stop button work on servers without payments** (see the upgrade notes).
- **Recordings get the strictest tier that applies.** A new recording has the tier its stream has at that
  moment: the strictest of the stream's tier, the gate its host put on the stream, and the host's default for
  recordings. When these cannot be read, `POST /streams/{id}/record` fails and nothing is recorded. A gate on
  a recording now sets that recording's `min_tier_level`, and removing the host's gate opens it again. A gate
  added to a stream also raises the recordings still being made. Migration V083 raises existing recordings in
  the same way (see the upgrade notes). Search shows the tier that a stream or recording needs now.
- **A restart of mm-switch no longer costs a recording** what was made so far, nor its MP4, picture, size and
  duration. mm-switch never writes over an existing recording. A half-finished MP4 is removed at the next
  start, and mm-core asks for the conversion again. A recording that mm-switch could not finish gets the
  status `failed`, not `ready`.
- **Recordings: the state is the real one.**
  - The record button follows what is really recorded.
  - A pause that the media server did not confirm answers 503 `MM_SFU_UNAVAILABLE` and no longer looks done.
  - A force-stop hides every part of the recording.
  - A full disk ends only the recordings that are written to it.
- **Recordings keep their pictures,** also when the first key picture comes late. Sound and picture now share
  one timeline, also after a pause or when the host publishes again. A recording begins with its first key
  picture, or with the sound when none comes within 3 seconds. Its duration counts the sound too. Recordings
  made before the upgrade are not repaired.
- **MP4 copies have the full picture size.** The MP4 takes the largest size in the recording, not that of the
  first picture. Smaller or turned pictures are fitted in with black bars and are not stretched. MP4 files
  made before the upgrade stay as they are.
- **Deleting a recording deletes all its files:** the video, the MP4, the picture and the captions, whether
  the host, an administrator, a moderator or the retention cleanup deletes it. This includes failed ones.
  - mm-core asks mm-switch to remove the files and repeats that until it succeeds: after 5 minutes, then later
    and later, up to every 6 hours. After two days it logs an error. Open requests and their last error are in
    `mm_recording_file_deletions`.
  - A recording deleted by a moderator leaves the search at once, and a transcription that is still running
    does not publish its captions. Objects in S3 are still not deleted; mm-core logs a warning for each.
- **The web viewer and the widget play recordings.** They play `mp4_url`, or `playback_url` while there is no
  MP4 copy, and use every link exactly as sent, so signed links work. On the recording page also:
  - when a file cannot be loaded, the page fetches the links again and goes on at the same place. After three
    tries it says what is wrong and shows "Retry";
  - a viewer who has paid is not shown the payment sheet again: when the server sends no playable file, the
    page says so and offers "Check again";
  - a recording for subscribers says so instead of showing an error, and a missing title or length is handled.
- **Dashboard: administrators can manage recordings again.**
  - The Captions column shows the real state, with the reason of a failure as a tooltip. "Re-run captions"
    works again, for finished recordings only.
  - Preview plays the MP4 first, then the original, also of recordings kept in the homeserver, and says so
    when neither can be played.
  - Encrypted recordings offer only Delete. Deleted recordings show "Files deleted", and those still running
    "Not finished"; neither can be selected.
  - The delete dialog names the recording. When something fails, the page names each recording and the reason.
- **Captions for long recordings.** The time limit for transcribing now grows with the recording: four times
  its length, and at least `MM_CAPTION_STT_TIMEOUT_SECS` (default 600). In the compose template the extracted
  sound goes to a volume of its own (`MM_CAPTION_WORK_DIR`) instead of 256 MB of memory.
- **Live captions need less memory and do not hold up a stream.** mm-switch keeps only the audio it still
  needs, and starting the caption decoder does not stop the packets to viewers. A decoder that fails is
  started again after 5 seconds, and the caption times go on. The last words of a recording are in its
  captions, and what is said after its end is not. A second recording of a stream gets its own caption file.
- **mm-switch can write recordings on a new install.** Install and upgrade now set the owner of the recordings
  folder before the services start; the files in it are not changed. The image contains `/data/recordings`
  with the right owner for a new, empty volume. The user stays uid 100, gid 101.
- **`mmctl restore` checks first, and stops safely when a step fails.** It reads the whole backup before it
  changes anything, then stops every service except the two databases. If restoring a database fails, the
  services stay stopped, so that nothing writes into it. Correct the cause and run the same command again.
  Until a restore has finished, `mmctl backup` refuses to run.
  - A restore now also works on a second server and after a password rotation: it creates the database roles
    the backup needs and sets the restored passwords.
  - Restore and `mmctl upgrade` wait up to 5 minutes for healthy containers before they test the server.
- **`mmctl`: one run at a time.** Upgrade, backup, restore, `init`, `rotate` and the installer no longer run
  beside each other: the second one stops at once and names the first. An `mmctl upgrade` that is cut off
  while it replaces configuration files is taken back.
- **Moderation:** an action is carried out and recorded also when the moderator's connection breaks.
- **Lightning wallets** that send a picture in their metadata can be paid: up to 256 KiB are read (before:
  16 KiB).
- **Matrix ids** with special characters work everywhere. Power levels with a fraction (such as 100.0) count.
- **Viewers on a relay can repair lost packets, and relays reconnect cleanly.** Viewers of a relay now get the
  publisher's packet numbers, as on the main server. A relay no longer reconnects over and over.
- **Viewers are no longer sent back to a relay that is going away.** mm-core now takes the relay out of the
  pool first and then tells its viewers to move, all at the same time and within 5 seconds.
  `POST /api/sources/{id}/move` works on a relay and waits at most 4 seconds; it answered 400 before. A relay
  on an older image still refuses the call, and its viewers rejoin when it goes away.
- **Renting pauses when relays do not start.** A rented relay that does not answer within 20 minutes is
  destroyed. From the second failed start in a row, mm-fleet-runner now leaves that provider alone for
  30 minutes, then for 1, 2, 4 and at most 8 hours, instead of renting the next one at once. A relay that
  answers ends the pause, and so does a passing Test connection. The pause is shown as the provider's last
  error. Also fixed:
  - a relay that never got an address is given up after the same wait, not only when its lease runs out;
  - relays that are being destroyed still bill, so they now count against `fleet.max_relay_nodes`. At the
    limit, a replacement waits until the old machine is gone.
- **A rented relay that stops answering is replaced.** mm-fleet-runner now asks every relay in use that it
  rented, on each tick. One that is silent for 5 minutes, in at least 10 checks in a row, is destroyed, and
  its place in the pool is free again. Silence counts only while the provider's own API answers, and any HTTP
  answer from the relay counts as alive.
- **A slow Hetzner teardown no longer holds up the fleet.** mm-fleet-runner looks again on the next tick
  instead of waiting, and the node stays `destroying` until Hetzner confirms that it is gone. Up to 4 machines
  are torn down at the same time, and no new rental starts once a tick has run for a minute. Scaleway and
  RunPod teardowns still wait.
- **A Hetzner create whose answer was lost is looked up, not sent again.** mm-fleet-runner looks for the
  machine when the connection breaks after the create, or when Hetzner says that the name is taken.
- **Viewers who join just before the picture starts now get it.** A stream from OBS is announced a moment
  before its video arrives. mm-switch attaches viewers who join in between as soon as the video is there. It
  also no longer takes a stream for VP8 before it knows the codec.
- **mm-switch: smaller faults.**
  - Publishers and viewers wait at most 5 seconds while mm-switch looks for its network addresses, also when
    the STUN server does not reply.
  - Key pictures of H.264 streams are counted, so mm-switch stops asking for more once a joining viewer has
    one.
  - A stream that is slow to stop no longer holds up the other streams on the server.
  - An ad file that cannot be read is skipped, and the stream goes on.
- **Flutter SDK: camera and microphone go off before the server is called, and requests have a time limit.**
  - `MMStream.leave()` and `end()` switch camera and microphone off and close the connection first. Then they
    tell the server and wait at most 5 seconds. A server error or a `TimeoutException` still reaches the
    caller, but the stream is already closed on the device. `MMClient.disconnect()` clears the active stream
    in that case too.
  - A failed publish switches camera and microphone off. The media server has 15 seconds to answer a host or a
    viewer who connects.
  - Every other request of `MMApiClient` fails after 15 seconds without an answer, with an `MMException` of
    code `MM_NETWORK` and no HTTP status. The SDK does not repeat it: the server may have carried it out.
  - A stream left while it connects can be joined again. Events of an earlier connection no longer change it.
  - The viewer count is asked for every 15 seconds instead of every 3.
- **The Helm charts install this project's images.** Both mm-core charts now use
  `ghcr.io/matrixmedia-project/matrixmedia-mm-core`, and an empty `image.tag` means the chart's `appVersion`.
  In `infra/helm/matrixmedia` (chart 0.2.0):
  - readiness asks `/readyz`, and liveness and startup ask `/.well-known/matrix/matrixmedia`;
  - `MM_DATABASE_URL` moves from the ConfigMap to the Secret;
  - `config.database.maxConnections` reaches mm-core as `MM_PG_MAX_CONNS`.
- **mm-dns removes its ACME TXT records after a restart too.** Their ids are now in its SQLite file, in a new
  table that is created at start. A record that could not be deleted is tried again later, and releasing a
  claim removes what is left. Records left in the zone by an older version are not known to mm-dns: delete
  them by hand. Calls to Cloudflare now end after 15 seconds.

### Security
- **Links to recordings are signed and end after 12 to 13 hours.** `playback_url` (when it points to the
  server's own file), `mp4_url` and `caption_urls` now carry an end time and a signature for that one file
  (`exp` and `sig`). mm-core makes them after the viewer's access check. Before nginx sends a video or a
  caption track, it asks mm-core (`GET /_mm/internal/v1/recordings/authorize`) and keeps a yes for a minute;
  for a link that is wrong or has ended it answers 403. Preview pictures stay public, other files in the
  folder answer 404, and the links are kept out of the logs of nginx and Traefik.
  - Playing a recording now needs mm-core. While it is down, nginx answers 500 to every link that it has not
    checked in the last minute.
  - **For client developers:** use a link exactly as the server sends it, query part included. Do not store
    it; ask the API for a new one. Do not build one link from another: `thumbnail_url` is plain and does not
    end.
  - New `feed.recording.available` events carry no `caption_url_hint`. Read `caption_urls` from the API.
  - `GET /rooms/{room_id}/recordings` withholds the links of a gated recording when the viewer's rights cannot
    be read. The admin list of recordings now returns full links.
  - Signing needs a `MM_JWT_SIGNING_KEY` of at least 32 bytes. Without one the links are left out and an error
    is logged. Changing the key ends all links within a minute.
  - `install.sh`, `mmctl check`, `mmctl doctor`, `mmctl upgrade` and `mmctl restore` now fail their smoke
    check when recordings are served without this check.
- **Only the host can change a gate.** `POST /gates` and `DELETE /gates/{content_type}/{content_id}` answer
  403 `MM_PERMISSION_DENIED` unless the caller hosts the stream or recording, and 404 `MM_NOT_FOUND` when
  there is no such content. Saving a gate also updates the creator stored with it.
- **mm-switch needs an auth secret and limits request bodies.** For the secret see the upgrade notes; with
  `MM_ALLOW_UNSIGNED_SWITCH=true` mm-switch logs a warning at each start. The `/api/` routes read at most
  256 KiB of a request body and answer 413 above that; WHIP keeps its own limit of 64 KiB.
- **The caption worker has its own rights and no internet.** `mm-caption-worker` logs in as the new database
  role `mm_caption_worker`, which has only the rights captions need. It runs on a network without internet and
  with a read-only file system, and it no longer runs migrations. The installer, `mmctl upgrade` and
  `mmctl restore` set the role up, and `mmctl rotate POSTGRES_CAPTION_WORKER_PASS` changes its password.
  `mm-live-engine` now runs without extra privileges and with limits.
- **The TURN server relays to public addresses only.** coturn refuses private, loopback and link-local
  addresses, except its own, in the compose file and in the Helm chart (see the upgrade notes), and has a
  Docker network of its own. The compose template no longer gives mm-switch a TURN login, so
  `mmctl rotate TURN_PASS` restarts only coturn.
- **Public routes are defined in one place.** Traefik takes its routes only from its file and no longer gets
  the Docker socket. Its `security-headers` middleware now also sends `X-Content-Type-Options: nosniff` and
  `Referrer-Policy: strict-origin-when-cross-origin`.
- **The charts, the manual guide and the example name each public path.** The Ingress of both mm-core Helm
  charts takes its paths from the new `ingress.paths`, and `docs/deploy-poc.md` lists them for other proxies.
  The guide and the self-host example now set `MM_SWITCH_PRIVATE_VIEWER_LIST=true`, like the installer.
- **Ads open only `https` links.** Creating or editing an ad with another link answers 400
  `MM_INVALID_REQUEST`; an empty text means no link. The Flutter ad player and `adDecision()` in
  `@matrixmedia/client` pass on only an absolute `https` link. Any other value counts as no link: the ad still
  plays, the Flutter player shows no "Learn More", and `clickThroughUrl` is `null` in the web client. Flutter
  web apps open the link with `noopener`.
- **mm-dns checks the claim secret.** `POST /v1/claim` answers 401 `unauthorized` when the `X-MM-Claim-Secret`
  header is missing or wrong (see the upgrade notes). `MM_DNS_OPEN_CLAIMS=true` opens the call without a
  secret, for local tests only. New setting `MM_DNS_CLAIMS_PER_DAY`: with a secret it limits the claims of the
  whole service (default 50), in open mode those of each address (default 3).
- **Dependencies are updated.** The web apps ship no package with a known weakness any more (react-router,
  solid-js, seroval, es-toolkit). mm-switch is built with Go 1.26.12, newer WebRTC packages and the LiveKit
  SDK 2.16.7. In mm-core, rustls, h2, tokio, the AWS crates and others are newer.
- **Images are built from fixed inputs.** The builds use the versions in `Cargo.lock` and
  `web/package-lock.json`, and the two speech models are checked against a checksum.

## [0.12.1] - 2026-12-16

### Security
- **Clients no longer carry a fixed TURN server.** The web SDK's
  `SwitchViewer`, the Flutter SDK and `tools/viewer-load` put one operator's
  TURN host, with a static credential, into every mm-switch connection, so the
  publishers and viewers of every self-hosted deployment relayed through that
  one server. They now get TURN from the deployment they talk to: the web
  `StreamViewer` / `SwitchViewer` take a `turnCredentials` provider
  (`() => client.getTurnCredentials(streamId)`), the Flutter SDK's `MMStream`
  fetches `GET /turn-credentials` before every peer connection, and
  `viewer-load` takes `-turn` / `-turn-user` with the credential from
  `MM_LOAD_TURN_CREDENTIAL`. With no TURN offered (signed out, or
  `MM_TURN_SHARED_SECRET` / `MM_TURN_DYNAMIC_USERDB` not set) connections use
  STUN only. The compose template's `MM_TURN_URLS` now lists the TCP TURN URL
  too, for networks that drop UDP.

## [0.12.0] - 2026-12-16

### Added
- **Direct Stripe charges: creators are the seller (default).** A creator who
  connects Stripe now gets a Standard account of their own, and their tips and
  subscriptions are charged on that account: Checkout Session, Customer,
  Subscription and refunds all live there, the charge carries the creator's
  name, the creator pays Stripe's fees and handles refunds, disputes and tax,
  and the operator never holds the money. Subscriptions collect tax through
  Stripe Tax when the creator has it active; tips never carry tax. The optional
  platform fee is sent only when it is above zero. Older creators (Express
  accounts) keep working in `destination` mode.
  - `POST /creator/onboard`: `display_name` is optional and `reconnect: true`
    connects a replacement account that takes over when Stripe enables its
    charges. An existing account gets a fresh link for itself; a disconnected
    one gets a new account.
  - `GET /creator/profile` adds `stripe` (`connected`, `mode`,
    `charges_enabled`, `tax_collection_active`, `reconnect_pending`,
    `disconnected`) and `server_mode`; the admin creators list adds
    `stripe_connect_mode`.
  - New webhook `POST /_mm/webhooks/stripe/connect` for creators' connected
    accounts (events: `checkout.session.completed`,
    `customer.subscription.updated`, `customer.subscription.deleted`,
    `invoice.paid`, `invoice.payment_failed`, `charge.refunded`,
    `charge.dispute.created`, `account.updated`,
    `account.application.deauthorized`). An event only changes data of its own
    account. When a creator disconnects, each subscriber gets a message and
    keeps access to the end of the paid period.
  - Settings `MM_STRIPE_CONNECT_MODE` (`direct` default, or `destination`; live;
    read only when a creator connects) and `MM_STRIPE_CONNECT_WEBHOOK_SECRET`
    (restart; required when monetization uses Stripe and demo mode is off:
    mm-core does not start without it).
  - **Upgrade note:** New creators get Standard accounts and direct charges by
    default. Add the Connect webhook endpoint
    (`/_mm/webhooks/stripe/connect`, API version 2023-10-16) and set
    `MM_STRIPE_CONNECT_WEBHOOK_SECRET`: it is required in both modes, and
    mm-core does not start without it when Stripe is on and demo mode is off.
    `MM_STRIPE_CONNECT_MODE` (default `direct`; `destination` keeps creators'
    money passing through the operator's account) only chooses which account
    type new creators get. Re-running the installer without the Connect secret
    turns payments off (it logs a warning), and upgrading the images without
    re-running makes mm-core refuse to start until the secret is set.
    Lightning tips and paywalls now require the creator's own Lightning
    Address.
  - Demo payments: the compose demo profile and the all-in-one image send the
    fake Stripe's events about creators' accounts to the Connect endpoint,
    signed with the Connect secret, so direct-mode tips and subscriptions
    complete. An all-in-one volume from before gets a Connect secret on its
    next start.
  - Creator and subscriber terms drafts, the API contract and the deployment
    guide describe direct mode.
- **Tier badge images, uploaded to and served by mm-core.** A creator uploads
  a tier's badge with `POST /_mm/client/v1/creator/tiers/{tier_id}/badge` (one
  multipart field `file`: PNG, JPEG, WebP or GIF, judged by its bytes and never
  SVG; at most 256 KiB and 512×512 pixels; 30 uploads per creator per hour), and
  the tier's `badge_url` becomes mm-core's own URL for it.
  `GET /_mm/client/v1/media/badges/{name}` serves the image without auth, as
  immutable. The upload needs subscriptions on and an https `server.public_url`
  (501 otherwise); the dashboard's My Tiers page offers it. Each upload logs
  `badge image stored` with the uploader's user id. The compose template pins
  `MM_STORAGE_LOCAL_PATH` to `/data/media` on the `mm-data` volume, where the
  images must persist.
- **Labelled scoped creator keys (V080) and plugin capabilities.** Besides the
  single primary stream key, a creator can mint up to 25 active labelled keys
  (`GET/POST /creator/me/keys`, `POST /creator/me/keys/{id}/rotate`,
  `POST /creator/me/keys/{id}/revoke`), each with a label and scopes
  (`ingest.publish`, `analytics.read`). An `ingest.publish` key publishes over
  WHIP into its own default room (one the creator has joined); revoking it
  never touches the primary key. `analytics.read` keys can be minted but
  authenticate nothing yet. Keys are stored hashed and shown once; revoked
  keys stay listed. Resolve checks the primary key first, unchanged, and a
  labelled key only on a miss; every failure is the same 404. New
  `GET /plugin-capabilities` (signed-in users) and counter
  `mm_keys_resolve_total{result}`.
- **"Allow Lightning tips" per stream (V079).** The go-live switch in the apps
  now does something: `POST /streams` takes `allow_lightning_tips`, stream reads
  return it, and `POST /donations` refuses a Lightning tip
  (`MM_INVALID_PAYMENT_PROVIDER`) when the host turned it off. Card tips and the
  share-link paywall are not affected, and the web viewer offers card only.
  Apps that don't send the field, and older streams, keep Lightning on.
- **Public discovery catalogue (V070).** One row per public, discoverable
  stream/VOD/creator in `mm_public_catalogue`, written on stream publish,
  recording-ready and creator onboarding, tombstoned on stream end; owners
  unlist with the new `discoverable` stream switch. Foundation for search
  and recommendation candidate generation.
- **Matrix event namespace `dev.matrixmedia.*` (ADR-0011, phase A).** The
  custom event types move from `com.matrixmedia.*` / `com.steegler.matrixmedia.*`
  to `dev.matrixmedia.*` without breaking an app already in the stores:
  - The stream state events (`stream`, `stream.e2ee_key`) are written under the
    legacy name first, then under the new one, at start, resume, end and key
    rotation. `state_event_id` / `ended_event_id` keep pointing at the legacy
    events (comment threads); the new ids are stored beside them (V063).
  - Timeline events (`donation`, the feed events) keep the legacy name while the
    legacy contract is active. The server reads feed events and `feed_muted`
    under every name.
  - Settings `matrix.event_namespace` (default `dev.matrixmedia`) and
    `matrix.event_legacy_contract` (`active`; `retired` is a deliberate,
    file-only switch).
  - `POST /auth/token`, `POST /auth/refresh` and the operator manifest return an
    `event_namespaces` block: which names to write (`"legacy"` for now) and every
    namespace the server reads or has written.
  - The room marker `dev.matrixmedia.room_config` (content version 2) is written
    when MatrixMedia is enabled in a room, when the owner switches it, and at
    stream start; `POST /_mm/admin/v1/room-markers/backfill` (dry run by default)
    writes it into existing rooms (V064). Power levels for the new state types
    are pinned at 100 where the bot can (`matrix.pin_event_power_levels`).
  - The feed indexer checks who sent a server-written feed event
    (`matrix.feed_sender_check`: `off`, `log` (default), `enforce`).
  - Metrics: `mm_matrix_events_written_total{event_type}`,
    `mm_client_requests_total{client,version}` (from the new `X-MM-Client`
    header; requests without it count as `unknown`),
    `mm_feed_sender_check_total{outcome}`.
  - Contracts: `contracts/events/dev.matrixmedia.*.json` for every type; the
    legacy schemas are kept, frozen and marked deprecated; new frozen legacy
    schemas for the feed types, `stream.e2ee_key` and `feed_muted`.
  - `@matrixmedia/client`: `event_namespaces` parsing and event-type matching
    (`parseEventNamespaces`, `matchEventType`), `AuthResult.eventNamespaces`, and
    the `X-MM-Client` header on every request (option `client`, `false` to omit
    it against an older mm-core whose CORS list lacks the header).
  - Flutter SDK (`matrixmedia_flutter`): reads the
    `event_namespaces` block from sign-in and refresh
    (`MMAuthResult.eventNamespaces`, an `onEventNamespaces` callback), matches
    event types under every announced name, and sends `X-MM-Client` on mm-core
    requests. It waits at most 2 s for the app's version, and on the web sends
    the header only to the page's own origin unless the app opts in. Against a
    server that announces nothing it reads and writes the old names as before.
- **Legacy wire-contract tests and REST compatibility check.** The legacy event
  names, payloads, stored ids and notice texts are pinned by tests, and the REST
  contracts are compared with a committed baseline
  (`contracts/api/baselines/`): a removed route or field, a changed type or a new
  required request field fails the build.
- **Captions for recordings and live broadcasts (V057, V062), opt-in.** A
  creator sets a default with `GET/PUT /_mm/client/v1/creator/me/captions`
  (`default_opt_in`, off by default; `default_target_langs`), and a broadcast
  overrides it with `GET/PUT /_mm/client/v1/streams/{id}/captions` (`opt_in`:
  `inherit`, `on` or `off`; host only; 410 once the stream has ended). Nothing
  is transcribed without opt-in, and a consent that cannot be read counts as
  no. Without Postgres these routes answer 501 `MM_FEATURE_DISABLED`. Captions
  are English source tracks only: `default_target_langs` is stored (V062) and
  recordings carry `summaries` / `summary`, but nothing produces translations
  or summaries yet.
  - Recordings: when an opted-in broadcast's local recording is finalised, the
    new `mm-caption-worker` transcribes it on CPU with whisper.cpp's small
    model and writes a `.vtt` beside the recording, served as `text/vtt` under
    `/_mm/recordings/`. Recording responses gain `caption_urls`, `summaries`
    and `summary`, and the `feed.recording.available` event gains optional
    `caption_url_hint` and `summary`. A video with no audio fails its caption
    job at once with a clear error.
    `POST /_mm/client/v1/recordings/{id}/captions/rerun` (admin only) queues a
    recording again.
  - Live: mm-switch taps an opted-in broadcast's audio from the moment it is
    published, sends it to the new `mm-live-engine` (whisper-server), and sends
    `{"type":"caption","segments":[…]}` to viewers on the `mm-control` data
    channel. mm-core pushes the consent to the switch at stream start and when
    it changes. While the engine is unreachable the broadcast runs without
    captions; media is not affected. At finalise the switch saves a VTT of the
    speech inside recorded spans only (record, pause, resume); when that is
    empty the worker transcribes the recording instead.
  - Apps and SDKs: the dashboard gets a Captions card under Profile →
    Defaults, a per-broadcast switch in Creator Studio, and caption status and
    a re-run on Recordings. The web viewer and widget show recording caption
    tracks and a live overlay, and the widget's host view gets the
    per-broadcast switch. The Android SDK gets caption tracks and a live
    overlay. The Flutter SDK gets `getCreatorCaptions`, `getStreamCaptions`,
    `setStreamCaptions`, `MMStreamConfig.captionsOptIn` (set before publish,
    so a refused consent stops the go-live), `MMStream.captionBatches`, and
    recording `caption_urls` / `summary`.
  - **Upgrade note:** the compose template adds two always-on services,
    `mm-caption-worker` (image `matrixmedia-mm-caption-worker`; Postgres, the
    `mm-data` and `recordings-data` volumes, at most 2 CPUs and 2 GB) and
    `mm-live-engine` (image `matrixmedia-mm-live-engine`), and sets
    `MM_LIVE_CAPTIONS=1` and `MM_CAPTION_ENGINE_URL` on mm-switch.
    `install.sh --build` and `mmctl build` build both images. The worker reads
    its own settings from the environment only (`MM_CAPTION_MODEL`,
    `MM_CAPTION_POLL_SECS`, `MM_CAPTION_STT_TIMEOUT_SECS`, …).
- **Public share links for streams and recordings, with an optional Lightning
  price (V058, V059, V060).** A host mints a link with
  `POST /_mm/client/v1/streams/{id}/share-grants` or
  `POST /_mm/client/v1/recordings/{recording_id}/share-grants` (`ttl_secs`,
  `link_access`, `paywall_price_sats`, `share_type`) and revokes it with
  `DELETE …/share-grants/{grant_id}`. Streams and recordings gain a
  `link_access` posture, `members` (default) or `public`; a link works only on
  a public one.
  - Four link types (V060): `SHARE_FOR_ALL_FREE` and `SHARE_FOR_ALL_PAID`
    admit any number of viewers; `SINGLE_SHARE_FREE` and `SINGLE_SHARE_PAID`
    admit one connection and expire when it connects. A `*_FREE` link never
    asks for payment, even on a priced target. Without `share_type` the type
    follows the target's price; links minted before V060 keep their behaviour.
  - Anonymous routes take the link's grant id as the only credential:
    `POST /streams/{id}/public-join`, `POST /streams/{id}/public-view` and
    `POST /recordings/{recording_id}/public-view`. An unknown, revoked, expired
    or foreign link gets the same 404. A subscription-gated stream stays closed
    to links (402 `MM_CONTENT_GATED`); a priced, unpaid one answers 402
    `MM_PAYMENT_REQUIRED`, and an unpaid recording view withholds the media and
    caption URLs. Each browser gets its own seat (`guest:{grant}:{join}`), so
    mm-switch and the fleet census count every viewer.
  - Lightning paywall: the host sets a price in sats with
    `PUT /streams/{id}/paywall` or `PUT /recordings/{recording_id}/paywall`
    (setting one needs monetization; clearing never does). A viewer gets an
    invoice from `…/paywall/invoice`, paid to the host's Lightning Address
    over LNURL-pay with its amount checked, and presents the preimage to
    `…/paywall/proof`. Only the proof settles a claim; it returns an access
    token for that link and target, stored only as a SHA-256 hash and dead
    with the link. `…/paywall/status` reads a claim. Expired links and pending
    claims are swept every 60 s.
  - The fleet viewer proxy (`POST /_mm/fleet/v1/streams/{id}/api/viewers/offer`)
    admits link viewers without a JWT: the offer carries `grant_id`, the
    `viewer_token` from `public-join` and, on a priced link, the access token,
    and the join gate runs again against them.
  - Clients: `@matrixmedia/client` has `publicJoinStream` and
    `publicViewStream`; the web viewer's Watch, Embed and Recording pages take
    `?grant=` and show a paywall sheet (WebLN payment or a pasted
    preimage). The Flutter SDK has `createStreamShareGrant`,
    `revokeStreamShareGrant` and `shareWatchUrl`
    (`/_mm/viewer/watch/<id>?grant=<g>`). In demo mode mm-fakestripe's fake
    Lightning issues signed BOLT11 invoices with a documented test preimage,
    and its LNURL callback uses plain HTTP for `.test`, `.local` and
    `.localhost` hosts.
- **Creator stream keys and WHIP ingest for OBS and other encoders (V061).** A
  creator manages one stream key with `GET` / `POST
  /_mm/client/v1/creator/me/ingest-key` (shown masked as `mm_live_…`; the full
  key only once, at create or rotate), `POST …/ingest-key/rotate`,
  `POST …/ingest-key/revoke` and `PUT …/ingest-key/default-room`, also from a
  Creator Studio card. Keys are stored hashed.
  - mm-switch accepts WHIP publishes (RFC 9725) at `POST /whip` with the key
    as bearer token (or `POST /whip/{key}`), with `DELETE` and `PATCH
    /whip/{session}`; behind the edge that is
    `https://matrix.<domain>/_mm/switch/whip`. WHIP is on unless
    `MM_WHIP_ENABLED=false`. The key is never logged or used as a metric
    label.
  - mm-switch resolves the key through mm-core's internal
    `POST /_mm/internal/v1/ingest/resolve`, which starts a broadcast in the
    key's default room or reuses the live one. When the encoder stops (WHIP
    `DELETE`, or the publisher goes away) `POST /_mm/internal/v1/ingest/end`
    ends it, once; that route refuses broadcasts started from the apps.
  - H.264 from OBS: SPS/PPS sent as single NAL units are accepted, so late
    joiners no longer get a black picture. Flutter SDK viewers offer two video
    transceivers so both the VP8 and the H.264 switch track arrive, follow
    `mm-control`'s codec choice, and never reuse a disposed stream on rejoin.
- **Go-live and new-video posts reach followers through a personal room
  (V065).** Following a creator now has mm-core's bot invite the follower into
  a room of their own with that creator (room type `dev.matrixmedia.follow`);
  only the bot posts there, and unfollowing removes the follower. When the
  creator goes live (from an app or over WHIP) and when a recording is ready,
  the bot posts the same `feed.*` events the feed already reads, so they show
  in `GET /feed`. A post goes only to followers whose active tier is at least
  the post's audience tier. Creators get `DELETE /discover/followers/{user_id}`
  (remove a follower), `POST|DELETE /discover/block/{user_id}` (a blocked user
  cannot follow and is banned from the room) and
  `GET|PUT /discover/notify-prefs` (whether a new follower sees earlier posts;
  on by default). Following is an MM API action, so only MatrixMedia apps get
  these invites; hiding the rooms and joining them without a prompt are left
  to the apps, which do not do it yet. Migration V065 adds `mm_follow_rooms`,
  `mm_creator_blocks` and `mm_creator_notify_prefs`.
- **Creator Studio on its own at `/_mm/studio/`.** The mm-web image now also
  carries a build of the dashboard that holds only Creator Studio: Operator
  Console pages are not in it, the role switcher is hidden, the root and
  unknown paths open the Studio home, and a signed-in user who is not a creator
  sees a notice instead of a page. The full dashboard at `/_mm/dashboard/` is
  unchanged.
- **Where live media flows is a server setting, with a shared relay pool
  (V066).** `fleet.media_path` (`MM_FLEET_MEDIA_PATH`, live):
  - `core` (default): the core's own switch serves every viewer and nothing is
    rented.
  - `relay_after_threshold`: once a stream has `fleet.relay_viewer_threshold`
    viewers (`MM_FLEET_RELAY_VIEWER_THRESHOLD`, default 50), its new viewers go
    to relays from one pool shared by all streams. A viewer stays on its relay
    while that relay carries the stream, and is served by the core instead,
    once, if the relay fails or does not answer within 8 s. A new relay pulls
    the stream from the nearest relay that carries it, in chains of at most 3.
    The pool follows demand up to `fleet.max_relay_nodes`
    (`MM_FLEET_MAX_RELAY_NODES`, default 0, which rents nothing) and releases
    idle relays.
  - `relay_entry` is reserved and refused when saved.

  A relay state can be saved only with `fleet.mode = on`, a switch auth secret,
  `fleet.max_relay_nodes` of at least 1 and an enabled provider whose relays
  can serve viewers, which today means Hetzner only; with another VPS provider
  enabled beside it, a pool relay can be ordered there and never get a viewer.
  Each stream keeps the
  state in effect when it started, and with `fleet.mode` `frozen` or `off`
  every state behaves as `core`. Per-stream viewer counts no longer count
  relay-to-relay links. Migration V066 adds `mm_streams.media_path` and
  `mm_fleet_relay_feeds`.
  - **Upgrade note:** relays now serve viewers only in a relay state, so an
    install that used `fleet.proxy_viewers` with manually leased relays must
    select `relay_after_threshold`. `fleet.max_fanout_nodes_per_broadcast` is
    no longer read. A relay in the shared pool cannot be released with drain
    (409 `MM_LEASE_IN_SHARED_POOL`): lower `fleet.max_relay_nodes` or force
    the release. A relay the core cannot reach for 5 minutes is treated as
    empty.
- **Streamer credits: relay delivery charged to the streamer's prepaid
  account, off by default (V067).** The rules apply only when
  `fleet.billing_enabled` is on and `fleet.ladder_mode` is not `observe`; with
  the defaults nothing changes for streamers or viewers, and in `observe` the
  account is charged and decisions are only logged. When they apply:
  - An account's position is its balance, less usage metered but not yet
    charged, less its share of relay billing periods still open.
  - mm-core's bot writes notices into a private "MatrixMedia account" room: at
    balances the operator lists (`fleet.credit_notify_at`), about
    `fleet.credit_notify_before_minutes` (default 15) before the credits run
    out, below zero, before and at the end of the minus allowance, and when a
    top-up lifts the limits.
  - Below zero a streamer cannot start a stream (402 `MM_BALANCE_TOO_LOW`; OBS
    over WHIP sees a generic failure), logged as one `info` line and counted
    in `mm_go_live_refusals_total{reason="balance"}`. A live stream carries
    on.
  - At the end of the minus allowance (`fleet.credit_minus_allowance_minor`,
    default 0) relay delivery stops for that stream and its viewers continue
    from the core; the stream and its recording are untouched, and relays come
    back after a top-up.
  - Keep-active accounts are only notified and can go live below zero, down to
    `fleet.credit_keep_active_threshold_minor` (default 0, no limit). A
    streamer with no account is never refused and gets no relays.

  `GET /_mm/client/v1/credits` gives the caller's balance, whether they can go
  live, minutes left and the current notice. Operators get
  `/_mm/admin/v1/streamer-accounts` (list, one account with its ledger, add
  credits or an adjustment, the keep-active flag and per-streamer allowance;
  every write audited) and a dashboard page, Streamer accounts, built on it.
  Migration V067.
  - **Upgrade note:** switching billing on no longer charges usage metered
    while it was off: that backlog is written off, and an install that already
    ran with billing on is treated as switching on for the first time. The
    low-balance ladder no longer lowers quality, stops a recording or ends a
    stream; `fleet.ladder_mode = full` behaves as `degrade`. One instance runs
    the loop: while the rules are in force, stop the old instance before
    starting the new one, or a notice can be sent twice. See also the Fixed
    entry "The credit rules can be switched on from `.env`".
- **Broadcasts can pause and resume (V068).** A paused stream stays `active`,
  so apps keep treating it as live; the stream object, room list,
  `active-mine` and widget answers gain `paused`, `paused_since` and
  `pause_reason` (`host` or `publisher_gone`). The host pauses with
  `POST /_mm/client/v1/streams/{id}/pause` (safe to repeat; 410 for an ended
  stream; the switch refuses it for a WHIP source). When the host's app
  connection drops, mm-switch holds the source instead of dropping it (WHIP
  sources, such as OBS, are never held): it forwards nothing, pauses the
  recording and sends
  `{"type":"paused","source":…,"reason":…}` on `mm-control` to the
  programme's viewers, late joiners included. A re-publish under the same id
  now replaces the programme: viewers, the recorder (one file, the gap
  collapsed) and the caption tap move to the new source, the old one is
  stopped and viewers get `{"type":"resumed","source":…}`. This also fixes
  resume for apps already in the stores, which were left on a dead source.
  Resume no longer rewrites the room marker, so `state_event_id` stays the
  same and comment threads no longer split. A 5 s watcher sets and clears the
  pause from the switch's source list, the 60 s sweep ends a paused stream
  once `auto_end_grace_secs` have passed since `paused_since` while its source
  is not live, and a paused stream gets no ad. Apps in the stores ignore
  `paused` and `resumed`. Metrics `mm_streams_paused`,
  `mm_stream_pauses_total{reason}`, `mm_stream_pause_seconds` and
  `mm_switch_programme_holds_total` (an upper bound: it also counts some
  normal ends). Migration V068.
- **Streams carry a category, tags, language and content rating, editable
  while live (V069).** `POST /streams` takes `category_id`, `tags` (at most
  5), `language` and `content_rating`, falling back to the creator's
  defaults; stream answers and the room marker carry them.
  `PATCH /streams/{id}` changes the title, category, tags, language or rating
  for the host or a room manager (power level 50 or more) and republishes the
  marker; a rating a moderator forced cannot be changed there.
  `GET /discover/categories/{slug}` lists a category's live streams first,
  then recordings, with `tag` and `lang` filters, and category answers include
  `slug`. Migration V069 adds the fields to `mm_streams` and `mm_recordings`,
  and `slug`, `external_id` and 9 seeded categories to
  `mm_content_categories`.
- **Search across the public catalogue (V071).** `GET /discover/search` finds
  catalogue entries by title, host, category and tags, tolerating small typos,
  and groups them by kind: an exact host match first, live before recordings.
  Filters: category, tag, language. Mature content is hidden by default,
  blocked creators are left out in both directions, and a tier-gated result
  comes back `locked: true` without a room URL. Creator Studio gets a Discover
  page (`/creator/discover`) on top of it, in the full and the studio-only
  build. Migration V071 runs `CREATE EXTENSION IF NOT EXISTS pg_trgm`, which
  the database owner can do on Postgres 13 and later; where it cannot, the
  migration stops and the extension has to be granted once. It also adds
  search indexes.
- **Recommendations from the public catalogue (V072).** Trending now takes its
  candidates from the catalogue, so a live public stream with no interactions
  yet appears; before, it did not. For You is ranked from the same pool by the
  user's own interactions with hosts and categories (never sent off the
  homeserver), trending, freshness and quality, with at most 2 items per
  creator, at most 40% from one category, a slot for a new creator and a
  `reason` on every card (new value `new_creator`). Items from other servers
  fill at most half a page and their reported viewer counts are capped at
  100. A user can turn personalisation off (`GET|PUT /discover/prefs`); For
  You then matches Trending. Related now tries the same creator, then the
  same category, then trending, for recordings too. New
  `GET /discover/continue-watching`, and `GET /discover/skeleton` (ordered ids
  and reasons only: the contract for an external ranker). Search also matches
  recordings' caption summaries, and `GET /_mm/federation/v1/search` answers
  allow-listed servers in the shape of client search. Migration V072 adds
  `mm_feed_impressions`, written for For You.
- **Discovery across servers (V073).** While `federation.allow_list` is
  empty, the catalogue endpoint and the puller below are closed, and while
  `federation.directory_rooms` is empty nothing is announced.
  - Feed events in rooms mm-core's bot has joined are mirrored into the
    catalogue (live, recording, end), after the same checks as the feed. The
    deny list (`federation.deny_list`) always wins; a non-empty allow list
    limits whose streams are mirrored, and with an empty one every server not
    denied is. An announcement is accepted only from the stream's own
    server.
  - `federation.directory_rooms` (`MM_FEDERATION_DIRECTORY_ROOMS`, restart,
    empty by default): at stream start and when the host ends it, the bot
    posts the same `feed.*` events into each listed room, for public,
    discoverable, unencrypted streams only. Streams ended by the sweep are not
    announced; other servers drop them when the entry expires.
  - `GET /_mm/federation/v1/catalog?since=&limit=` returns the catalogue's
    changes, deletions included (V073 adds `mm_catalogue_tombstones` and
    `mm_catalogue_peers`). The caller names itself in an `x-mm-origin-server`
    header, which is not authenticated; that name must be on the allow list,
    and with an empty allow list every caller is refused. Every 5 minutes
    mm-core pulls each allow-listed server, found through
    `https://matrix.<server>/.well-known/matrix/matrixmedia`, keeps only
    entries that server owns, and also mirrors its public room directory as
    room entries. mm-core's own well-known now advertises
    `catalog: {enabled, version: 1}`.
  - The Traefik template routes `/_mm/federation/v1` to mm-core; it reached
    mm-web and answered 404. An installed Traefik file gets the route at its
    next render.
  - The Helm chart's Synapse now sets `allow_public_rooms_over_federation:
    true`, as the compose template already did, so other servers can list its
    public rooms.
- **OBS alert overlay (V074).** A creator makes an overlay link in Creator
  Studio → Overlay (`/creator/overlay`, also in the studio-only build) and adds
  it to OBS as a browser source: `/_mm/viewer/overlay/{token}` shows tip and
  subscription alerts on a transparent page, with an optional chime, a
  latest-supporters list and a goal bar. The page needs no sign-in: the token
  is the only key, shown once and stored hashed. Routes under
  `/_mm/client/v1/creator/me/overlay-token`: `GET`/`POST`, `POST …/rotate`,
  `POST …/revoke`, `PUT …/config` (alert kinds, minimum tip, theme, sound,
  goal, room scope) and `POST …/test` (a test alert through the real path).
  The page reads `GET /_mm/client/v1/overlay/{token}/events` (server-sent
  events from the newest event on, no replay on reconnect); revoking or
  rotating the token ends it within about 5 s. Queuing an alert never fails a
  payment. Migration V074 adds `mm_overlay_tokens` and `mm_overlay_events`.
- **Chat badges for creators, moderators and subscribers (V075).**
  `GET /_mm/client/v1/rooms/{room_id}/badges?user_ids=` (up to 100 ids)
  returns each user's role in the room (creator at power level 100, moderator
  at 50) and their tier badge from an active subscription to the room's
  creator; the tier badge goes when the paid period ends. The route answers
  only callers who have joined the room (the same Synapse admin
  `joined_rooms` lookup, failing closed, that gates the room's stream and
  recording listings), and only about users who have joined it; everyone else
  gets the same response shape with empty `roles` and null tier fields, so
  badges need `MM_SYNAPSE_ADMIN_TOKEN`. Answers are cached for 30 s (at most
  2048 entries), so a new subscription or badge shows within 30 s.
  `GET|PUT /me/badge-prefs` lets a
  user hide their own tier badge, at once. Tier `badge_url` is now saved and
  returned by the tier create, update and list routes (the API dropped it
  before), an empty `badge_url` means no badge, and the dashboard's My Tiers
  page shows each tier's badge. Migration V075 adds the per-user opt-out.
- **A switch node leaving the pool tells its viewers to move before it hangs
  up.** When mm-core
  evicts a node from its switch pool, it first has that node move each
  programme's viewers: mm-switch sends
  `{"type":"move","source":…,"reason":"drain"}` on `mm-control` and hangs
  up, so an app that understands it can rejoin at once on a healthy node. New
  switch route `POST /api/sources/{id}/move` (server role; `reason` `drain`
  or `node_failed`; answers `{moved: n}`) and metric
  `mm_switch_viewer_programme_moved_total{control}`. A node mm-core cannot
  reach, the usual cause of an eviction, still just drops its viewers. Apps
  do not act on `move` yet; the web viewer rejoins through its existing poll.
- **Subscription lifecycle: failed payments, refunds, resume, tier changes,
  receipts and a daily Stripe check (V076, V077).**
  - Webhooks: `invoice.payment_failed` makes a subscription `past_due`, which
    keeps access for 3 days counted from the failure (V082, below);
    `invoice.paid` revives it and records the hosted invoice as its receipt,
    from the subscription's latest invoice only; `customer.subscription.updated`
    syncs status, period, a pending cancellation and a tier change (matched by
    `stripe_price_id`). A full refund (`charge.refunded`) or a dispute
    (`charge.dispute.created`) revokes access at once, drops the access caches
    in the same request and cancels the Stripe subscription so it stops
    renewing; a partial refund changes nothing. Entitlements and the tier gate
    now apply one rule.
  - `POST /subscriptions/{id}/resume` clears a pending cancellation, or, for
    an ended subscription, starts a new one on the same tier and returns a
    `checkout_url` (purchases are web checkout only).
    `POST /subscriptions/{id}/change-tier` moves to another active tier of the
    same creator, prorated by Stripe. Only the subscriber can call either.
  - `GET /_mm/client/v1/subscriptions` items add `price_cents`, `currency`,
    `cancel_at_period_end` and `receipt_url`.
  - A daily job compares each Stripe-backed subscription (active, past due or
    incomplete; up to 500) with Stripe: status, period end and price.
    Operators see the runs and start one with
    `GET|POST /_mm/admin/v1/subscription-reconcile` or on the dashboard's
    Subscriptions page; without Stripe a run records why it skipped. It also
    checks `cancelled` subscriptions from the last 35 days and reports those
    Stripe still bills; it stays report-only.
  - The README no longer labels monetization beta, and
    `docs/legal/creator-terms.md` and `docs/legal/subscriber-terms.md` are
    added as drafts pending legal review.
  - Migrations V076 (`cancel_at_period_end`, `last_invoice_id`,
    `last_invoice_url` on `mm_subscriptions`) and V077
    (`mm_subscription_reconcile_runs`).
- **Guided setup for the installer.** Run from a terminal with no options,
  `install.sh` now asks its questions instead of failing with "domain
  required": a server check (CPU, RAM, disk, ports 80/443, public IP, Docker),
  the address (*Try it now* on `<ip>.sslip.io` with a self-signed certificate,
  or your own domain, with a live DNS check for `D`, `matrix.D` and `call.D`
  and the Let's Encrypt email), the owner account (an empty password generates
  one, shown once at the end) and payments (off, or demo). After a review it
  installs with a live step checklist and ends with the console and studio
  URLs, the sign-in ID, the homeserver for apps and the call URL; a failed step
  shows its last log lines and what to do next. Re-running over an existing
  install offers update/repair with the same settings (backup first, owner
  kept).
  - The wizard re-runs `install.sh` with ordinary flags, so the flags path is
    unchanged. It never starts with `--non-interactive`, with `--domain`,
    `--no-domain` or `--vendor-subdomain`, or without a terminal (cloud-init,
    CI, `ssh host cmd`).
  - Start it with `sudo bash -c "$(curl -fsSL …/deploy/install.sh)"`. Piped
    into sudo (`curl … | sudo bash`) the terminal cannot be read on Ubuntu
    22.04+ and Debian 12 (sudo's `use_pty`); the wizard detects this and
    prints the working command. `curl … | bash` as root works.
  - `MM_ADMIN_PASS` passes the owner password from the environment instead of
    `--admin-pass`, which shows in `ps`. `MM_PUBLIC_IP` overrides the public IP
    lookup; with `MM_ALLOW_PRIVATE_IP=1` it may be an RFC1918 address for LAN
    or lab installs (off by default). With `MM_PROGRESS_FILE` the installer
    writes one line per step and `done <domain>` at the end. A finished
    install writes `$MM_ROOT/install-result.json` (0600: URLs, owner ID,
    credentials-file path, no secrets).
- **Search on every server, with browse, unlist and privacy gates.**
  `GET /_mm/client/v1/discover/search` works with payments off. It is for
  signed-in users, limited per user by `server.search_rate_limit_per_minute`
  (`MM_SEARCH_RATE_LIMIT_PER_MINUTE`, default 60, live; 429 over it). Results
  include streams, recordings and creators, listed public channels
  (`kind=room`, kept current by a 60 s job) and categories (`kind=category`,
  never federated); a creator is listed from their first stream. An empty `q`
  with `type` or `category` browses ("Live now" with `type=live`, category
  pages); with neither it answers 200 and `[]`. Results carry
  `min_tier_level`, so locked cards can show the tier needed.
  - Only listed public channels are catalogued: in the room directory, public
    join rule, not encrypted, MatrixMedia on. Search, trending, related and
    the catalogue export to peers hide suspended hosts, unlisted or E2EE
    streams, and hidden or not-ready recordings. The channel sync reads each
    room's encryption as the bot and, where the bot is not a member and
    `MM_SYNAPSE_ADMIN_TOKEN` is set, from the Synapse admin Room Details API;
    a room neither can read stays out. Feed events create no
    catalogue rows; remote content arrives only through catalogue sync.
  - Unlist switch: `POST /streams` and `PATCH /streams/{id}` take
    `discoverable` (default true), and stream responses return it. A room
    manager can unlist, but only the host can list a stream again (401
    `MM_FORBIDDEN`). A `PATCH` updates the stream's search entry with its new
    title, category, tags, language and rating.
  - The catalogue is reconciled at startup, and admins can run
    `POST /_mm/admin/v1/catalogue/backfill` (dry run by default). Hide,
    delete, suspend and deactivate remove rows; undo restores them.
    Deactivating an account (moderation or
    `POST /_mm/admin/v1/synapse/deactivate/{user_id}`) also suspends it, and
    a creator deactivated directly in Synapse is suspended at the next
    reconcile (needs `MM_SYNAPSE_ADMIN_TOKEN`; skipped with a warning
    without it).
  - A creator's result shows their Synapse display name when the profile name
    is only a placeholder (blank, their user id or its localpart).
  - `GET /discover/categories/{slug}` is built from search and needs sign-in.
    Trending counts only streams that can be catalogued, and related follows
    the same rules as search. When a stream's rating is forced, a `PATCH` that
    resends it is accepted and one that changes it is refused (401
    `MM_FORBIDDEN`) before anything is written.
- **Live stream edits reach viewers at once.** Edits through
  `PATCH /_mm/client/v1/streams/{id}` (V069, above): at most 10 per stream per
  minute (429 `MM_RATE_LIMITED`; refused callers and empty edits don't count), a
  trimmed title of 1–140 characters, `null` clears `category_id` or
  `language`, `[]` clears tags, and an absent field stays as it is. On go-live
  and edit, tags lose their leading `#`s (`##Music` → `music`, `#C#` → `c#`);
  a `#` inside a tag stays. An edit keeps the stream's comment anchor
  (`state_event_id`) and every field of the re-posted stream announcement,
  and the feed cards in the stream room and followers' follow rooms get the
  new title. Creator Studio's "Live now" card gets "Edit info". The web viewer
  re-reads a live stream every 4 s, and a share-link viewer whose single-use
  link was spent on joining keeps watching. Client libraries:
  `updateStreamInfo` in `@matrixmedia/client` and the Flutter SDK
  (`MMStreamInfoChanges`, `MMStream.applyInfo`). Apps already in the stores
  show one extra "stream started" card per edit until they are updated.
- **A failed renewal keeps access for 3 days, counted from the failure
  (V082).** Migration V082 adds `mm_subscriptions.past_due_since`, which a
  trigger sets when a row becomes `past_due`, keeps through later failed
  payments and clears when the row leaves `past_due`. Entitlement, the tier
  gate and badges grant access while `past_due_since` is less than 3 days
  old, rather than 3 days past `current_period_end`, which Stripe moves
  forward when it attempts a renewal. Rows already `past_due` are backfilled
  with the earlier of now and their period end.
- **Operators can link their creator and subscriber terms.** New settings
  `monetization.creator_terms_url` and `monetization.subscriber_terms_url`
  (`MM_CREATOR_TERMS_URL`, `MM_SUBSCRIBER_TERMS_URL`; live; `http(s)` only)
  and a public route `GET /_mm/client/v1/legal` that returns both, or `null`
  when unset. The subscription checkout return pages link the subscriber
  terms and the payout-setup return page the creator terms. Creator Studio's
  My Tiers shows "Platform fee: N%" (or "No platform fee") with the terms
  links, and My Earnings the creator terms link. A link that is not `http(s)`
  is not shown.
- **Creator Studio: labelled keys.** Profile → Defaults gets a card under the
  stream key card to list, create, rotate and revoke labelled keys: label,
  scopes (`ingest.publish`, `analytics.read`), a room for ingest keys and an
  optional expiry. A new key is shown once and never stored by the browser;
  revoked keys stay listed. On a server without the key routes the card says
  labelled keys are not available.
- **Plugin contract v1.0, developer guides and a WHIP gateway example.**
  `contracts/plugin/v1/` states what a third-party plugin may rely on: WHIP
  ingest (statuses, error bodies, one retry rule), primary and labelled keys,
  the `dev.matrixmedia.*` events, the `<mm-stream>` widget and the change
  policy (additive only; two minor versions or 90 days before a removal).
  Webhooks and the plugin manifest are stubs. `conformance/run.sh` checks a
  WHIP endpoint (`MM_SWITCH_URL`, `MM_TEST_KEY`). `docs/plugins/` adds an
  ingest quick start, a contract reference, a chat-bot guide, the viewer embed
  and an `llms.txt` for AI agents; `examples/plugin-whip-gateway/` is a Go
  gateway that publishes an ffmpeg feed over WHIP. Known v1.0 issue:
  mm-switch's WHIP `Location` header leaves out the `/_mm/switch` prefix, so
  clients build the session URL from the WHIP endpoint.
- **Flutter SDK: search, go-live discovery fields and MP4 playback.**
  `discoverSearch({q, type, category, limit, cursor})` calls
  `GET /_mm/client/v1/discover/search`. `MMStreamConfig` gains `categoryId`,
  `tags`, `language` and `discoverable` (default `true`), which `createStream`
  and `MMClient.startStream` send. `MMRecording` gains `mp4Url` and
  `preferredPlaybackUrl` (the MP4 when there is one, else the WebM). A
  non-JSON error body, such as a proxy's plain-text 429, now raises
  `MMException` with the HTTP status instead of a `FormatException`.

### Changed
- **Creator Lightning payments go only to the creator's own Lightning Address.**
  A Lightning tip or paywall payment for a creator with no address is refused
  with 412 `MM_CREATOR_NOT_ONBOARDED` ("This creator can't receive Lightning
  payments yet: they haven't added a Lightning Address."); there is no operator
  wallet fallback. Removed: `GET /_mm/client/v1/payments/lightning/{hash}`, the
  LNbits webhook, and the Flutter SDK's `checkLightningPayment`. mm-core no
  longer uses LNbits for creator payments; the demo compose profile still ships
  an LNbits container, which no tip or paywall reads.
- **Tier `badge_url` writes are checked.** `POST /creator/tiers` and
  `PUT /creator/tiers/{tier_id}` answer 400 `MM_INVALID_REQUEST` for a
  `badge_url` that is neither `""` (clears the badge) nor a URL starting with a
  lowercase `https://` of at most 2048 characters. On mm-core's own host (the
  host of `server.public_url`, any port) only an uploaded badge image's URL is
  accepted, with no query or fragment: the apps load a badge from any path on
  that host, Synapse's media included. Rows written before are not re-checked.
- **The platform fee now defaults to 0: creators keep everything.**
  `monetization.platform_fee_pct` (`MM_MONETIZATION_PLATFORM_FEE_PCT`, Helm
  `platformFeePct`) stays available for operators who want to charge a fee
  (up to 0.50), but its default moves from 0.10 to 0.0. A zero fee sends no
  `application_fee_amount` or `application_fee_percent` to Stripe. Migration
  V078 changes the `mm_creator_profiles.platform_fee_pct` column default to 0.
  **Upgrade note:** a server that relied on the implicit 10% must now set the
  fee itself. Creators who already have a profile keep the fee stored on it;
  lowering it is the operator's call.
- **A streamer can no longer join their own live stream as a viewer.**
  `POST /_mm/client/v1/streams/{id}/join` and the fleet viewer proxy's offer
  answer 403 `MM_FORBIDDEN` when the caller hosts the stream: a watcher seat
  would count the host for ads, watch time and capacity. In 0.11.0 the host
  could join their own gated stream. Host-side paths (resume, monitor) are not
  affected.
- **The smoke check also probes the front page.** `install.sh`, `mmctl check`,
  `mmctl doctor` and `mmctl upgrade` now fail their smoke check when
  `https://matrix.<domain>/` does not answer 200.
- **Cancelling a subscription keeps access to the end of the paid period.**
  `DELETE /_mm/client/v1/subscriptions/{id}` on an `active` subscription no
  longer ends it at once: it sets Stripe's `cancel_at_period_end`, the status
  stays `active`, access ends at `current_period_end`, and resume undoes the
  cancel. `past_due` and `incomplete` subscriptions end at once, and
  cancelling an `incomplete` one also expires its open Checkout Session. A
  Stripe failure answers 402 and changes nothing; cancelling an `expired`
  subscription answers 400. Lapsed pending cancels are ended by a sweep every
  5 minutes and before `GET /subscriptions` answers.
- **The chat bot no longer promises commands.** MatrixMedia has no chat
  commands. A recognised `!mm` command now gets "This command isn't available
  in chat. Use the MatrixMedia app or Creator Studio.", and `help` or an
  unknown command gets "MatrixMedia has no chat commands. Use the MatrixMedia
  app or Creator Studio." Before, some commands answered as if they had done
  something ("Content gate set to Tier 3"). The README and docs no longer
  tell people to use them.

### Breaking (library API)
- `mm_matrix::feed_indexer::MemberResolver::power_levels` is replaced by
  `room_power` (returns `RoomPower`), and `has_state_default_power` takes a
  `&RoomPower`. `mm_api::room_marker::pin_levels` takes the bot's level instead
  of its user id. `mm_matrix::client::PowerLevelsContent` gains `events`.

### Fixed
- The admin dashboard's Creators page showed a 10% fee as "0.1%"; it now
  shows the stored fraction as a percent.
- The legacy event schemas now describe what the server sends: `source` on an
  ingest-started stream, `reason` on a terminal stream event, and Lightning
  donations (`currency: "sats"`, no fixed amount range).
- Room version 12 creators (MSC4289) count as creators. Matrix leaves them out
  of `m.room.power_levels`, so the chat badges route gave them no `creator`
  badge and their subscribers no tier badge, and stream-info edits refused
  them as room managers. The server now reads the `m.room.create` event too.
- **The bot's power in room version 12 rooms.** Matrix leaves a v12 room's
  creators out of `m.room.power_levels`, and four functions read only that map.
  They now read `m.room.create` too:
  - the bot-join power warning, the room marker backfill and power-level
    pinning count a bot that created the room (or is an additional creator);
  - the feed sender check accepts a room creator;
  - the bot is never written into `users` where it is a creator, which the
    homeserver refuses.

  Follow rooms are created again on homeservers whose new rooms are v12
  (Synapse's default): the createRoom request no longer lists the bot in
  `users`, which Synapse rejected with 400. In a v12 room a person created,
  that creator can always kick or demote the bot. Also fixed:
  - the backfill checks the marker's own level;
  - `users_default` counts for the bot in the join warning and the backfill
    (pinning already counted it); the promotion deliberately ignores it, since
    anyone at 100 can lower it;
  - integer-string power levels (rooms before v10) are read for `users`,
    `events`, `state_default`, `events_default` and `users_default`.

  Reading the create event adds one Synapse GET in every room, not only
  pre-v12 ones: on the join warning, the backfill, pinning, promotion and feed
  events from non-bot senders. An unreadable create event fails the pin (it is
  retried later), skips the promotion with a warning, and leaves a feed event
  unchecked.
- **The credit rules can be switched on from `.env`.** mm-core reads
  `MM_BILLING_ENABLED` and `MM_LADDER_MODE` only from its environment, and the
  compose template never passed them, so billing stayed off whatever `.env`
  said. The template now passes both, defaulting to the core's own `false` and
  `observe`. An installed `docker-compose.yml` gets them when it is refreshed
  from the template (re-run `install.sh`); `mmctl upgrade` warns until then.
- **The web viewer plays live streams on switch-native deployments.** Hosts
  publish only to mm-switch, but the viewer subscribed only through LiveKit,
  so every watch and embed page showed "No active stream". The new
  `SwitchViewer` in `@matrixmedia/client` connects to mm-switch with the
  join's switch credentials (audio then video, receive-only, the `mm-control`
  channel opened before the offer) and falls back to LiveKit once; E2EE
  streams stay on LiveKit. Also fixed:
  - `@matrixmedia/client` called the default `fetch` unbound, so every join
    failed in strict browsers ("Illegal invocation");
  - the viewer read the stream's snake_case JSON as camelCase, so every live
    stream looked idle;
  - switch audio is played, and `@matrixmedia/react`'s `useViewer` handles
    switch tracks;
  - playback the browser blocked before any user gesture starts on the first
    tap, key press or volume change;
  - Watch and Embed show join errors instead of failing silently.
- **The fleet viewer proxy delivers media.** It returned the switch node's
  whole `{"id","answer"}` body as its `answer`, so no proxied viewer got an
  SDP answer (web viewers fell back to LiveKit); it now returns the inner
  answer, and 503 when the node's has none. A room member who presented the
  switch viewer token from `/join` in `Authorization`, as the shipped apps do,
  got 401 `MM_INVALID_TOKEN` because the proxy accepted only an MM JWT. It now
  verifies that token (signature, viewer role, stream), requires a live member
  seat for the same viewer, then applies the room's usual viewer gate.
- **Relay (fan-out) servers rented through a provider's API boot the switch
  and serve viewers.** A rented server booted stock Ubuntu with nothing
  listening, so it never became healthy. mm-fleet-runner now boots it with
  cloud-init that installs Docker and runs the mm-switch image as a fan-out
  node, with `MM_SWITCH_AUTH_SECRET` in the server's user data and an operator
  SSH key installed at create (Hetzner `ssh_keys`, key-only access). It marks
  a node healthy once its switch answers an authenticated `GET /api/sources`,
  and orders the teardown of one still silent after 20 minutes. Also fixed:
  - a node's address read back from Postgres with `/32`, which broke the URL
    the runner probed and the pool dialed;
  - relays were told to subscribe to the origin's docker-internal
    `http://mm-switch:7890`; they now get `{public_url}/_mm/switch` when the
    deployment has a public URL;
  - Hetzner nodes were stored with no viewer capacity, so no viewer was ever
    placed on them; they now get 80.
  - **Upgrade note:** new settings `fleet.fanout_image`
    (`MM_FLEET_FANOUT_IMAGE`) and `fleet.fanout_ssh_key`
    (`MM_FLEET_FANOUT_SSH_KEY`, the key's name at Hetzner), both read at
    start. The runner refuses to rent while the image, the key or
    `MM_SWITCH_AUTH_SECRET` is missing. The compose template passes all three
    to mm-fleet-runner and defaults the image to
    `ghcr.io/matrixmedia-project/matrixmedia-mm-switch:latest`
    (`deploy/versions.env`); set it in `.env` to pin a version.
- **Flutter SDK: a broadcast recovers from a dead uplink, and connects where
  UDP is blocked.** A publisher whose connection was up but sent nothing left
  a broadcast with no media and an empty recording. The SDK now samples the
  bytes sent every 2.5 s; after about 10 s without growth it closes the
  connection and publishes the same stream again with the tracks it already
  has (no new permission prompt), at most 3 times, then sets
  `MMStream.publisherFailed` for the host UI. The ICE list gains a TCP TURN
  entry after the UDP one, for networks that drop all UDP to the media host.
  Concurrent joins of one stream are merged, a repeated switch
  connect is a no-op, and each join makes one pre-roll decision.
- **mm-switch limits resends, so a lossy link no longer multiplies traffic.**
  mm-switch answered every resend request (NACK) in full, each time it was
  asked, so on a lossy or congested link the resends caused more loss. A
  packet is now sent again at most 3 times, at least 100 ms apart, and resends
  per stream stay within a share of the programme's packet rate
  (`MM_SWITCH_RESEND_BUDGET_PERCENT`, 0–100, default 25), with a floor and a
  burst so a lost keyframe can still be repaired. Requests for packets never
  sent or no longer buffered are dropped. New metric
  `mm_switch_resend_requests_total{result}`; resends are still not counted in
  `mm_switch_egress_bytes_total`. In a local test with pion viewers, a viewer
  losing 50% drew 9.6× the stream before and 1.2× after; browser and phone
  viewers were not tested.
- **Subscribing again, Stripe webhooks and donation events.**
  - A repeat `POST /_mm/client/v1/subscriptions` answered 500. A live
    (`active`, `past_due`) subscription now answers 409
    `MM_ALREADY_SUBSCRIBED` (new error code) before any checkout is created;
    an `incomplete`, `cancelled` or `expired` one reuses its row with a fresh
    checkout and keeps its `subscription_id`, resume included. Restarting a
    row closes its previous checkout; if that one was already paid, the answer
    is 409.
  - Stripe webhooks are retried instead of lost: a failure that can pass
    (database, Redis, homeserver, Stripe 5xx or network) answers 503 so
    Stripe redelivers, and the event is recorded only once processing
    finishes. `customer.subscription.updated`, `invoice.paid` and
    `invoice.payment_failed` re-read the subscription from Stripe, so a late
    event cannot roll a row back. At most a quarter of the database pool
    (1–4) processes webhooks at once.
  - A donation's side effects (metrics, overlay alert, Matrix event) run in a
    task of their own, outside the webhook's 30 s limit, so a slow homeserver
    no longer loses the donation event; a replayed checkout does not repeat
    them.
- **Viewers of a stopped relay move instead of hearing the stream ended
  (relays are experimental).** When relay delivery stops for a stream that is
  still live, mm-core removes the source from each relay with
  `?viewers=move`, and mm-switch tells those viewers `{"type":"move"}`
  instead of `ended`; a rejoin lands on the origin. mm-core and mm-switch can
  be updated in either order. The web viewer now follows a `move`:
  `StreamViewer` in `@matrixmedia/client` takes a `rejoin` callback, emits
  `moved`, `reconnecting` and `reconnected`, and tries at most four times
  (after 0, 1, 2 and 4 s) before `disconnected`; `@matrixmedia/react`'s
  `useViewer(joinable, { rejoin })` passes it through. Without `rejoin` a
  move ends in `moved` then `disconnected`. `ended` is unchanged.
- **Viewers on a relay see the join ad.** A relay could not fetch the ad file
  from the main server's internal address, so its viewers saw only the app's
  countdown while the ad was still counted. mm-core now gives a relay the
  file's public address with its SHA-256 and size, and mm-switch downloads the
  file before it answers `POST /api/sources/file` and caches it by hash (128
  MiB, least recently used first). When the node cannot get the ad, the app
  gets no ad (`ad_unavailable`) and no impression is counted. A failed
  download is remembered for 30 s, and the first viewers on a node without
  the file wait up to 5 s. An ad file over 128 MiB is now refused. New metrics
  `mm_switch_ad_file_total{result}`, `mm_switch_ad_file_errors_total{reason}`
  and `mm_switch_ad_file_cache_bytes`.
- **A self-host's front page and Creator Studio no longer answer 403.**
  `https://matrix.<domain>/` served an empty folder, and the compose template
  mounted an empty host folder over the Creator Studio built into mm-web, so
  `/_mm/studio/` answered 403 and its deep links 500. The installer now seeds
  `$MM_ROOT/web/landing` with a small welcome page (server name, links to
  Creator Studio and the Operator Console, how to sign in, a contact address;
  no scripts, nothing loaded from other servers). It writes only into an empty
  folder or its own unchanged copy, so an operator's own site is left alone.
  New `--support-email` (kept as `MM_SUPPORT_EMAIL`) sets the public contact
  address; without it the page shows `--email`. The studio mount is gone from
  the template, and `self_smoke` probes `/_mm/studio/`. An existing install
  keeps the old mount until `install.sh` is re-run (or `mmctl upgrade --to`);
  until then `self_smoke` warns.
- **Demo payments: subscriptions can be cancelled, resumed, changed and
  renewed.** The fake Stripe (`mm-fakestripe`, demo mode only) kept no
  subscription state. It now stores subscriptions (`MM_FAKESTRIPE_STATE_FILE`,
  on the new `fakestripe-data` volume in the compose template), answers the
  subscription and checkout-expiry routes mm-core calls, renews due periods,
  and re-sends undelivered renewal webhooks with backoff (from 60 s doubling
  to 1 h, for 3 days; with `MM_FAKESTRIPE_REDELIVERY_BACKOFF=off` it re-sends
  every 60 s with no limit). `mmctl fakestripe-seed` adopts existing demo
  subscriptions without sending webhooks. mm-core's subscription reconcile
  runs its first pass 60 s after boot and counts an unparsable id as one
  mismatch instead of aborting the run.
- `mmctl check`, `mmctl restore` and `mmctl uninstall --purge` no longer exit
  2 without a message when no backup exists yet; on a fresh install
  `mmctl check` printed nothing.

### Security
- **The edge re-attach helper keeps the ad media worker sandboxed.**
  `deploy/lib/edge-attach.sh` connected `mm-media-worker` to the external edge
  network after each deploy, giving a container that is meant to have no way out
  (it runs ffmpeg on uploads) an internet route. It now attaches only
  `mm-core`, `mm-switch` and `mm-web`. A container attached earlier stays
  attached until it is recreated or disconnected.
- **mm-core's healthcheck no longer carries the admin token.** It sent
  `MM_ADMIN_TOKEN` on curl's command line, so every probe showed it in the
  host's process list and `docker inspect` printed it. It now probes
  `http://127.0.0.1:6167/readyz`, which needs no token. This is also stricter:
  the admin `/health` answered 200 even with the database in error, and
  `/readyz` answers 503 then. `MM_ADMIN_TOKEN` is still in the container's
  environment. An installed `docker-compose.yml` keeps the old probe until it is
  refreshed from the template; `mmctl upgrade` warns until then.
- **Share-link access keys are kept out of mm-core's and mm-switch's logs.** A
  share-link viewer is named after the link's share grant id, which is the
  link's access key, and both services printed it in their logs: in viewer
  and ad ids, and in the path of a revoke request. They now replace the grant
  id in every line with `~` and the first 8 hex digits of its SHA-256, the
  same tag in both, so one link's lines can still be followed. mm-server and
  `mm-fleet-runner` log through the filter; the ids themselves, database rows,
  API answers and metrics are unchanged. A guest seat is now always named with
  the canonical spelling of the grant id: a seat named with another spelling
  before (only if a client sent one) must join again, and a spent single-use
  link then refuses it. Lines already written keep the ids until the grants
  expire or are revoked, and the reverse proxy's access log (share links
  carry `?grant=`), LiveKit and Synapse are not covered.
- **lk-jwt-service's health route is closed to the internet, and its token
  route is rate-limited.** The Traefik template answers `/lk-jwt/healthz`
  only for addresses in `MM_VPN_CIDR`, set in the host `.env`; unset, it
  defaults to loopback, so the route is closed from outside. Probe it on the
  internal network instead (port 8080 of the lk-jwt-service container). The
  token route stays public for Element Call and is limited to 20 requests a
  second on average, with bursts of 40. Takes effect at the next render of
  the Traefik template.
- **Only a joined member of a room can go live in it.** `POST /streams` never
  checked the caller's membership, so any signed-in user could start a stream
  in any room, even one with an empty id, and the bot announced it there if
  it was in the room. The caller must now have joined the room (Synapse admin
  `joined_rooms`, failing closed); otherwise the answer is 401 `MM_FORBIDDEN`
  with its own message for each case (not joined, no
  `MM_SYNAPSE_ADMIN_TOKEN`, lookup failed). A malformed `room_id` (empty, an
  alias, a user id, over 255 bytes) is 400 `MM_INVALID_REQUEST`. WHIP ingest
  starts take the same check (the encoder sees 403 "stream key not accepted";
  mm-core's log names the reason), and an ingest key's default room (create,
  rotate, `PUT /creator/me/ingest-key/default-room`) must be a joined room.
  **Upgrade note:** without `MM_SYNAPSE_ADMIN_TOKEN` no stream can start, from
  the apps or from an encoder. The installer provisions it, and the self-host
  example (`examples/selfhost/`) now sets it.

## [0.11.0] - 2026-11-08

### Added
- **`mmctl upgrade --to <tag>`** moves a self-hosted install to another release:
  downloads it first, refuses a downgrade, takes and verifies a backup, then runs that
  release's installer with the install's own settings. Plain `mmctl upgrade` still
  re-pulls the installed release.
- **`mmctl backup --media`** also archives the `synapse-data` and `recordings-data`
  volumes (uploads and recordings), which a plain backup leaves out.
- **Transcode opt-in (FR-314a/b/c).** Whether a broadcast gets a GPU transcoder is
  now the broadcaster's stored choice: a default (`GET/PUT
  /_mm/client/v1/creator/me/transcode`, `{"default_opt_in": bool}`) plus a
  per-broadcast override (`GET/PUT /_mm/client/v1/streams/{id}/transcode`,
  `{"opt_in": "inherit"|"on"|"off"}`, host only, live broadcasts only). Migration
  V040 adds `mm_creator_defaults.transcode_opt_in_default` and
  `mm_streams.transcode_opt_in` / `transcode_released`. An operator release
  (`transcode_released`) is sticky for the broadcast until the host sets `on`
  again; changing the default does not clear it.
- **Dashboard: GPU transcoding controls in Creator Studio.** Profile → Defaults
  gets a "GPU transcoding (multi-quality)" toggle that saves on its own endpoint
  (not part of "Save defaults"). Creator Studio Home gets a "Live now" section:
  each of the creator's live broadcasts with a follow-my-default / on / off
  choice, the operator-release banner ("Released by an operator — turn on to
  re-enable") and a status line that never claims transcoding is running. Both
  hide on a server without Postgres (501). `CreatorApiClient` errors are now
  `CreatorApiError` (`status`, `code`); `message` is unchanged.
- **GPU transcoder minutes are metered (FR-305m).** Each transcode node is metered
  per node as `gpu_minute` usage rows, from the moment the provider hands over the
  machine (`billing_started_at`) until teardown completes (`gone_at`), in
  thousandths of a minute; every row carries the node's payer.
- **Every usage row and every fleet node records who pays.** Fleet desired/node
  rows gain `funding` (`wallet`, `platform_ads`, `operator`); usage rows gain
  `payer`, which is one of those or `platform_free` (usage the platform absorbs,
  such as free-tier egress — a usage payer, never a node's funding). Usage nobody
  is charged for is written already rated and never enters the billing backlog; a
  V043 constraint (`usage_platform_rows_rated`) refuses an unrated non-wallet row.
- **GPU funding metrics.** `mm_gpu_funded_minutes_total{payer}`,
  `mm_gpu_transcoders_live{payer}` and `mm_gpu_funding_decisions_total{decision}`.
- **Migration V043 (`gpu_funding_p0`).** Adds `funding` on fleet desired/node rows,
  `payer` on usage events, and `last_metered_at` / `gone_at` on fleet nodes.
- **Install guides for people and for AI agents.** `docs/install.md` walks an admin
  through a server install by hand: requirements, firewall, DNS, sign-in, payments,
  `mmctl`, backups, upgrades and removal. `docs/install-agent.md` is the same install for
  an AI agent, with what to ask the human first and exact success checks, and `llms.txt`
  at the repo root points agents to it. The README gains "Install on your own server".
- **All-in-one try-it image.** `ghcr.io/matrixmedia-project/matrixmedia-allinone:dev`
  runs Synapse, Postgres, LiveKit, mm-core, mm-switch, the dashboard, the viewer and demo
  payments (mm-fakestripe) in one container: one `docker run` with four ports (8008,
  7881, 7882/udp, 50100/udp) and `MM_PUBLIC_HOST` set to an address phones can reach. It
  is for trying MatrixMedia, not for production, and is published only from
  `development` (`:dev`, `:sha-<short>`). See `docs/try-it-docker.md`.
- **Build first-party images on the host.** `install.sh --build` and `mmctl build [src]`
  build the first-party images (the same set CI builds) from a source tree, tagged to the
  `versions.env` pins and stamped with `MM_BUILD_COMMIT`; the stack then skips the
  registry pull for them. See `deploy/docs/native-build.md`.
- **The dashboard shows which commits it and mm-core were built from**, under Log out (a
  build from uncommitted changes shows `-dirty`). mm-core reports its commit as `commit`
  in `GET /_mm/admin/v1/health` (admin and demo roles). Both come from the
  `MM_BUILD_COMMIT` build arg: an image built without it shows `—` for mm-core, so pass
  `--build-arg MM_BUILD_COMMIT=$(git rev-parse HEAD)` when you build your own.
- **Viewers learn at once that a broadcast ended.** Viewer apps open an `mm-control`
  data channel before their offer; when the host's source goes, mm-switch sends
  `{"type":"ended","source":"stream-…"}` on it and hangs up 250 ms later, instead of
  leaving a black picture until the app's next poll (apps without the channel are just
  hung up). mm-core now marks the stream ended before removing the source, so the app's
  re-check agrees. New metric `mm_switch_viewer_programme_ended_total{control}`.
- **GPU providers in the dashboard, and the `mm-fleet-runner` (opt-in).** Broadcast
  servers → Providers sets each provider's zones (in failover order), sizes, images and
  priority, and runs Test connection. Tokens are sealed in the browser to the runner's
  public key (HPKE), so mm-core stores only ciphertext. The runner is a new binary in the
  mm-core image with its own least-privilege Postgres role; it starts only with
  `MM_FLEET_RUNNER=true`, after runbook C in `deploy/docs/rotation-runbooks.md` (role
  SQL, password, key directory). Migration V041. Deploy the dashboard before mm-core.
- **Read-only checks for every provider kind.** Test connection and the runner's
  5-minute check verify the key and report per-zone availability and hourly prices where
  the provider publishes them, for Google Cloud, RunPod, Akamai, OVH, Hetzner and Vast.ai
  as well as Scaleway; a check never creates or changes anything. New RunPod providers
  default to the v2 API (`https://api.runpod.io/v2`): REST v1 retires on 2026-11-15, and
  moving an existing provider's endpoint clears its token, so re-enter it.
- **Renting and destroying GPU servers.** With a verified provider an operator can
  **Test boot** a GPU (it reports whether NVENC works and is torn down within 25 minutes;
  5 a day by default), see **Running GPU servers** with deadline and estimated cost, and
  **Release** one. With `fleet.mode = on` the runner also rents broadcast transcoders
  through provider APIs: mm-core plans and only orders teardowns, the runner completes
  them, and its deadline and orphan sweepers keep running when other reads fail.
  Migration V042.
- **Fleet runner operations.** `mmctl stop`, `restart`, `update`, `upgrade`, `uninstall`
  and `restore` refuse while rented servers are running (`MM_FLEET_FORCE=1` overrides;
  release them first). The runner exposes metrics on `mm-fleet-runner:9465`: add that
  Prometheus job (runbook D8) or the new `matrixmedia_fleet_gpu` alerts cannot fire.
  `MM_FLEET_MODE` and `MM_FLEET_ORPHAN_MIN_AGE_SECS` in `.env` now reach the runner too.
- **RunPod rentals, and test boots that settle the bench gate.** RunPod pods are created
  and destroyed through its REST v2 API, with the NVENC probe run inside the pod. A test
  boot's NVENC verdict now passes or fails a bench-gated provider by itself (audited as
  `bench_auto`; the manual bench stays as an override), and changing a bench-gated
  provider's images puts it back to pending.
- **Zone and size pickers from the provider's live catalogue.** The Providers form's zone
  and transcode-size fields are dropdowns filled through the runner from the stored token
  (migration V050); before a token exists they offer the kind's documented examples, and
  saved custom values stay selectable.
- **Relay providers: Hetzner Cloud fan-out servers, and a provider purpose.** Each
  provider is now `transcode` (GPU work) or `relay` (hourly fan-out capacity); Hetzner
  defaults to relay and can rent fan-out servers through its API. Vast.ai can be added and
  checked, not rented. Providers shows running servers against the cap, per provider.
  Migrations V048, V051 and V055.
- **Relay (cascade) servers and manual relay leases (experimental).** mm-switch can
  run as a relay that subscribes to the origin with a short-lived token from mm-core
  and re-fans the broadcast; mm-core syncs rented relays into its switch pool every
  10 s, and its census records each node's viewers. The Broadcast servers page gets a
  lease manager to rent 1–5 relay servers for a rolling period and drain or release
  them; relay-hours are metered and shared out by viewer share. Migrations V052–V054.
- **Ad creatives are converted by a sandboxed worker (opt-in).** Uploads stream to
  disk and are queued (202; 413/415/507/429/408 on refusal). The new `mm-media-worker`
  image (compose profile `ads`, `MM_MEDIA_WORKER=true`) turns each into VP8/Opus WebM
  with a 0.5 s keyframe interval and normalised loudness, plus optional H.264, so MP4
  uploads work; without the worker nothing is converted, and the dashboard says so.
  URL-only creatives become drafts. Migration V044. Setup is in runbook C (worker
  role, the `mm-ads-net` network on 172.29.0.0/24, a host firewall rule for
  `mm-ads0`); mm-core's ad mount moves to `${MM_ROOT}/ad-media/incoming`, and
  Traefik's `readTimeout` to 1800 s. The `matrixmedia-mm-media-worker` image is not
  public on ghcr yet, so pulling it needs `docker login ghcr.io` for now.
- **Ad viewability (MRC).** Players can add `coverage_pct`, `audible` and
  `continuous_visible_secs` to `POST /ads/events`; the server marks an impression
  viewable once at least 50% of the player was on screen for 2 s in a row. The creator,
  admin and analytics stats gain `viewables` and `viewability_rate`. Migration V049.
- **Per-user payments sandbox.** Operators can name Matrix users whose tips and
  subscriptions go to the mock provider while everyone else pays for real (Operator
  Console → Payments Sandbox, `/_mm/admin/v1/payments-mock/users`, or `MM_MOCK_USERS` at
  boot). Such payments are marked `is_mock` when written and in the responses, so apps can
  badge them; `POST /_mm/client/v1/mock/settle`, or `auto_settle`, completes them. Mock
  Lightning tips get an unpayable `lnmock1…` invoice. Migration V047.
- **Per-call TURN credentials (opt-in).** With `MM_TURN_DYNAMIC_USERDB=true` and
  `MM_TURN_REALM` set to coturn's realm,
  `GET /_mm/client/v1/turn-credentials?stream_id=…` hands out a credential of its own
  (with `expires_at`) from the new `turn_users` table, which coturn reads through
  `--psql-userdb`; it is revoked when the stream ends. Off by default, and the
  shared-secret path is unchanged. Migration V056.
- **`GET /_mm/client/v1/streams/{id}/interactions`** returns a stream's `views`, `likes`
  and `shares` and whether the caller liked it (`liked_by_me`), so apps can show like
  counts; until now likes could only be written.

### Changed
- **mm-core has its own Synapse admin account, `@mm-core:<domain>`.** Its token
  (`MM_SYNAPSE_ADMIN_TOKEN`) used to be a session of the owner's account, so an owner
  who changed their password (which logs other devices out by default) revoked it:
  the Operator Console then signed them in as "demo" and membership gates failed
  closed. The installer now creates the account (password `MM_SYNAPSE_SERVICE_PASS`);
  an existing install switches over on its next `install.sh` re-run, which also signs
  the old owner session out. `mmctl rotate MM_SYNAPSE_ADMIN_TOKEN` no longer prompts.
- **Backups** are written 0600, carry Synapse's signing key, `versions.env` and
  `docker-compose.yml` (so `mmctl restore` after a release upgrade restores the old
  pins), and sets older than `MM_BACKUP_KEEP_DAYS` (default 14) are deleted after a
  successful backup. `install.sh` backs up a completed install before re-running over
  it (`MM_SKIP_BACKUP=1` skips).
- **The fleet planner no longer treats a funded wallet as transcode consent.**
  Whether a broadcast wants a transcoder is the stored opt-in, read through the new
  `TranscodeOptIns` (`FleetRunner::new` takes one); whether and by whom it is paid
  for is the funding decision (`funding::resolve`), which the runner computes per
  broadcast and the planner acts on. The interim `BroadcastBilling.transcode_enabled`
  / `broadcaster_is_paying` proxy (`spendable > 0`) is gone.
- **Free-tier (no-wallet) origin egress is recorded as the platform's cost**
  (`payer = platform_free`) instead of being discarded.
- **A wallet-funded transcoder is released when the demotion ladder's applied rung
  is `reduce_quality` or harsher, and is not re-ordered until the rung recovers to
  `healthy`.** The release goes through the planner's ordinary teardown and, once
  the teardown order is recorded, writes an audit row (`transcoder.release`); the
  ladder itself still destroys nothing (FR-310).
- **Billing quotes count only wallet-funded transcoders**, and the planner's quote
  now subtracts usage that is metered but not yet charged.
- **Ad-funded transcoders are wired but disabled** (`AdFundingQuote::disabled()`);
  apart from the changes above, behaviour is unchanged.
- **Self-host pins move to current releases.** `deploy/versions.env` now pins Synapse
  v1.163.0, Postgres 18, Redis 8, Traefik v3.7, coturn 4.18.0, LiveKit v1.13.10 (egress
  v1.15.0), Element Call v0.28.0, lk-jwt-service 0.9.0 (was the rolling `latest-ci`) and
  `lnbits/lnbits:v1.6.2` (the old `lnbitsdocker/lnbits` image is abandoned). **Postgres
  16 → 18 is a major upgrade:** an existing install needs `pg_upgrade` or a dump and
  restore before it re-runs the installer; with `PGDATA` now pinned it fails loudly
  instead of starting an empty cluster. Element Call and lk-jwt are now routed by
  Traefik's file provider, not container labels.
- **A new install without Stripe keys starts with payments off.** `install.sh` seeds
  `MM_MONETIZATION_ENABLED` from whether both Stripe keys are set, and says where to turn
  payments on; mm-core used to exit (`MM_STRIPE_SECRET_KEY required`), taking down the
  Console where the keys are entered. `--demo` generates throwaway `sk_test_demo_…` /
  `whsec_demo_…` keys for mm-fakestripe.
- **LNbits no longer pre-names an admin.** `LNBITS_ADMIN_USERS` and `SUPER_USER` are gone
  from the template (on a fresh volume they locked the operator out, and `--demo` never
  got healthy): the first account created in the LNbits web UI becomes the superuser.
  `deploy/docs/lnbits.md` covers first start, resetting the volume and upgrading from the
  2021 image; `mmctl backup` does not include the LNbits volume.
- **Compose secret files are `root:matrixmedia` `0640`.** Containers read them through
  the group; `.env.secrets`, `admin.credentials` and the rendered Postgres init SQL stay
  `0600`. `install.sh` repairs the modes after every render and stops if any secret file
  is world-readable.
- **`/_mm/fleet` is routed to mm-core at the edge.** The Traefik template publishes it so
  the Flutter SDK's viewer-count poll, which now goes through mm-core's authenticated
  fleet proxy instead of asking mm-switch directly, works in production. Every route
  there needs a MatrixMedia session, and offers pass `/join`'s viewer gate.
- **Ad stats count ads that were shown, and the server measures watch time.** An
  impression is now an ad the viewer was switched onto, not an ad decision, so
  `total_impressions` drops to what viewers saw; decisions are in `decisions` /
  `total_decisions`, and `avg_watch_secs` is new. Watch time is how long mm-switch carried
  the ad, and stays empty when the viewer had already left. A skipped ad is never also a
  completion, and the creator stats' 1000-row cap is gone. The timer's log line is now
  `Ad ended, viewer back to stream` with `trigger=timer`.
- **Operator Console redesign.** A collapsible left rail and top bar, a new Overview
  (KPIs, setup checklist, recent activity, health strip), and every page on shared
  tables, status pills and KPI cards; routes, permissions and API calls are unchanged.
  Browser prompts are replaced by in-page dialogs that name what they act on (force-stop
  names the broadcast and host; deleting a provider or revoking your own admin rights
  needs typed confirmation). Users → Delete is now Deactivate….
- **The dashboard signs you out when its admin session is no longer valid.** A 401 for an
  invalid or expired admin token clears the stored session and returns to the login
  screen instead of leaving a half-working console; a demo-role refusal does not.
- **Contributing: web SDK versions are cut on `development`, and a secret scan gates
  PRs.** Changesets diff against `development`, where the Version Packages PR now opens;
  `main` only publishes tagged releases and fails if changesets are still pending. The
  new `secret-scan` check fails a PR or push that adds infrastructure addresses, internal
  hostnames, tokens or private keys.

### Breaking (library API)
- `BroadcastBilling.broadcaster_is_paying` and `FleetObservation.transcoder_cost_minor`
  are removed. `FleetObservation.funding`, `FleetNode.funding`, `DesiredNode.funding`
  and `RentRequest.funding` are added.

### Fixed
- **Self-host installer re-runs.** A re-run no longer dies with "could not capture
  admin token" after the owner changed their password, and the preflight AAAA check
  (DNS advertising IPv6 the host cannot serve) now actually runs. ARM hosts are
  stopped at preflight with a clear message instead of failing at the image pull.
- **The installer no longer leaves an unused session on the accounts it creates.** It
  registered the owner and `@mm-core` with Synapse's `register_new_matrix_user`, which
  also signs the new account in and throws that session's token away, so the owner's
  Matrix app listed a session nobody had used. The installer now registers through the
  same shared-secret API with `inhibit_login`, so Synapse creates no session. Installs
  from before keep that one session on the owner account: it has no name and was never
  used ("last seen" is empty). Signing it out from the app's session list is safe.
- **Stripe Checkout sent the viewer to a 404 after paying or cancelling.** The
  session's `success_url` / `cancel_url` were `{public_url}/subscriptions/{id}/…`
  and `{public_url}/donations/{id}/…`: no route served them, and on the compose
  stack Traefik hands every path outside `/_mm`, `/mm/v1`, `/livekit` and `/lk-jwt`
  to Synapse, which answered 404. They are now
  `{public_url}/_mm/client/v1/checkout/{subscriptions|donations}/{id}/{success|cancel}`,
  which reaches mm-core on both the compose stack and the Helm ingress with no
  proxy change, and mm-core serves a static page there ("Payment received" /
  "Checkout cancelled" — return to the app). The pages read and write nothing:
  the `checkout.session.completed` webhook still settles the payment. Sessions
  created before the upgrade keep the old URLs until they expire.
- **Stripe Connect onboarding sent the creator to a 404 on the way back.** The
  account link's `return_url` / `refresh_url` were
  `{public_url}/creator/onboard/{return|refresh}` and met the same Synapse 404.
  They are now `{public_url}/_mm/client/v1/onboarding/{return|refresh}`: static
  pages saying "Payout setup saved" (Stripe returns here finished or not;
  `account.updated` still decides) or "Setup link expired" — restart setup from
  the app, where `POST /creator/onboard` hands out a fresh link for the
  existing account. The refresh page does not mint a new link itself: the
  browser carries no MatrixMedia session to mint it for.
- **Fleet desired set: a node torn down mid-tick was re-stated from the tick's stale
  snapshot.** The runner plans from the node list it read at the start of its tick, so
  a node the deadline sweeper (its own loop) tore down after that read still looked
  alive, the plan re-stated it, and `upsert_for_broadcast` put back the desired row
  teardown had deleted — a row for a machine just destroyed, which the next
  `terraform apply` creates. The upsert, the only writer of desired rows, now leaves
  out any node in `destroying` or `gone` whatever the plan says, and it and `teardown`
  both take a shared advisory lock (`DESIRED_WRITE_LOCK`) first, so a teardown can no
  longer land between the upsert's state check and its insert. The planner now runs
  (see the GPU rental entries under Added); under the default `fleet.mode = frozen` it
  rents nothing and only releases the machines of ended broadcasts.
- **Paying for (or cancelling) a subscription took up to a minute to change what
  the viewer can do.** The tier gate's 60 s permissions cache was never invalidated:
  the Stripe activation webhook, `customer.subscription.deleted` and the
  subscriber's own `DELETE /subscriptions/{id}` dropped only the entitlement cache,
  so `can_watch_recordings` / `can_join_live` kept their old answer — the recordings
  list withheld playback URLs and the gates returned 403 to a viewer who had just
  paid, and a cancelled one kept access. All three now drop both caches. A
  creator-wide subscription (`room_id` NULL) applies to every room of its creator
  and the cache key holds no creator, so its change drops every cached room of that
  subscriber. Tier permission edits still propagate within 60 s, as before. Clients
  can retire their unlock polling (Android's 75 s `RecordingUnlock` poll).
- **Fleet teardown: a teardown that died mid-destroy left its node looking alive.**
  `DesiredStore::teardown` deleted the desired row, called the provider, and only then
  recorded `gone`/`destroying`. A process that died inside the provider call (or a
  state write that failed after a destroy that worked) left the node with no desired
  row and its old state, so a still-live broadcast's next plan re-stated it — a
  desired row for a machine that may already be destroyed, which the next
  `terraform apply` creates — and the tfvars shrink guard had no evidence the removal
  was a teardown. The node is now marked `destroying` in the same transaction that
  deletes its desired row, before the provider call; `gone` on success, still
  `destroying` on failure. `destroying` therefore means "destroy ordered, not
  confirmed" (in flight, failed, or interrupted). The planner now runs (see the GPU
  rental entries under Added); under the default `fleet.mode = frozen` it rents
  nothing and only releases the machines of ended broadcasts.
- **Fleet runner: a census failure skipped the tfvars render.** The tick returned as
  soon as the broadcast census failed, before rendering
  `desired_nodes.auto.tfvars.json`, so a node the deadline sweeper tore down during a
  census outage stayed in the file for the whole outage — and the next
  `terraform apply` would have created it again. The tick still decides nothing
  without a census (no teardown, no planning), but it now renders: the render only
  re-reads the database, behind the same shrink guard. The planner now runs (see the
  GPU rental entries under Added); under the default `fleet.mode = frozen` it rents
  nothing and only releases the machines of ended broadcasts.
- **Fleet tfvars: the shrink guard refused explicit teardowns, so Terraform would have
  re-created the nodes.** Every render was judged against the file on disk and only
  `fleet=off` was let past, so tearing down 1 of 1 rendered nodes (or 2 of 3) — a
  broadcast ending, a released or opted-out transcoder, a deadline sweep — was refused
  on that tick and every later one. The file kept naming the destroyed node, so the
  next `terraform apply` would have created a new paid machine under its id (which the
  orphan sweeper destroys and the apply after re-creates), and kept any replacement
  out. `TfvarsWriter::write_after_teardown` now sets aside nodes
  `DesiredStore::teardown` has acted on (`gone`/`destroying` in `mm_fleet_nodes`, read
  by the new `DesiredStore::torn_down`): they are not counted as removed, nor in the
  baseline the shrink is measured against, so they cannot dilute the guard either.
  Every other removal is judged as before. The planner now runs (see the GPU rental
  entries under Added); under the default `fleet.mode = frozen` it rents nothing and
  only releases the machines of ended broadcasts.
- **Fleet planner: a running transcoder was dropped from the desired set** on the tick
  after it appeared, so Terraform would have destroyed and re-ordered it every few
  ticks. A wanted transcoder is now kept through the slate and balance gates like
  fan-out. One that is opted out or released is ordered torn down explicitly
  (`DesiredStore::order_teardown`; `mm-fleet-runner` destroys it), before billing is
  quoted, so a release neither waits on the tfvars shrink guard (which refuses to
  remove a lone GPU) nor on a quotable wallet. A `Destroying` transcoder is never
  re-stated as desired. Transcoder ids gain an ordinal (`bc-{id}-transcode-{n}`), so a
  re-opt-in never re-uses a gone node's id.
- **Fleet planner: a GPU was ordered without pricing it.** The balance gate's
  projection covers only nodes that exist, so a wallet covering one fan-out hour
  passed. The quote now carries `transcoder_cost_minor`, and a transcoder is
  ordered only when it is priced and the projection including it fits the balance.
- **Fleet planner: a fan-out node whose destroy failed was re-stated as desired.**
  `DesiredStore::teardown` deletes the desired row before calling the provider and
  leaves it deleted when the destroy fails, but the next tick put it back with a
  fresh deadline, so Terraform would have created a new paid machine. A
  `Destroying` fan-out node is now never re-stated, the same rule as for
  transcoders. It still counts toward `max_fanout_nodes_per_broadcast`, because it
  may still be billing, so no replacement beside it can take a broadcast past the
  ceiling. It is not counted as capacity, and its id is never handed to a new node.
- **Fleet tfvars: owned and leased entries diluted the shrink guard.** The guard
  counted every entry in `desired_nodes.auto.tfvars.json`, but Terraform acts on
  rented ones only (`local.rented_nodes`). Beside ten owned/leased entries, a partial
  read that lost both rented ones was "2 of 12" and passed — and Terraform would have
  destroyed both machines; and dropping owned entries, which Terraform never touches,
  could trip the guard and hold back a rented change. The guard now judges only
  Terraform-managed entries (`TfNode::is_terraform_managed`), both as removals and as
  the baseline. The planner now runs (see the GPU rental entries under Added); under
  the default `fleet.mode = frozen` it rents nothing and only releases the machines of
  ended broadcasts.
- **The self-host one-liner works when piped.** `curl …/install.sh | sudo bash` died at
  once because no `deploy/` sat beside a piped script; it now downloads the repo (`main`,
  or `MM_DEPLOY_REF=<tag|branch>`) into `$MM_ROOT/src`, which `mmctl` and `--build` also
  use, and re-runs from there. The first-party image pins named versions that were never
  published (404); they now follow the release, and a test keeps them in step.
- **The installer accepts 4 GB servers.** The RAM check floored MemTotal to whole GiB, and
  a "4 GB" VPS reports 3.4–3.9 GiB, so the documented minimum always failed. It now
  accepts 80% of 4 GiB (3.2 GiB) and otherwise says
  `need a server with at least 4 GB of RAM`.
- **A fresh self-host install starts.** On a clean server Postgres 18 refused the data
  volume (both services now set `PGDATA`); Postgres could not read the root-only init SQL,
  so mm-core's login failed (it is now copied in as `postgres`); lk-jwt-service's rolling
  image needed `LIVEKIT_FULL_ACCESS_HOMESERVERS` (now pinned and set); and Traefik watched
  a network that does not exist, so routes timed out (now `matrixmedia_mm_network`).
- **The installer's smoke test and closing message fit a healthy install.** The smoke now
  waits until mm-core is healthy and routed; the bare domain serves both
  `.well-known/matrix` files, which clients use to find the homeserver; and the closing
  line points at the Operator Console (`/_mm/dashboard/`, also `console=` in
  `admin.credentials`) instead of a `matrix.<domain>/` page that answers 403.
- **`mmctl doctor`, `check`, `upgrade` and `version` work on a fresh install.** They sent
  the wrong token to mm-core's health check (always 401, so every `upgrade` failed its
  smoke and printed the restore command), `check` could not find `check_min`, and
  `version` printed `dev` on a piped install (it now reads `src/.deploy-ref`). `mmctl` is
  linked before the stack starts, so the installer's "run: mmctl …" hints work.
- **mm-web no longer flaps unhealthy** where `localhost` resolves to `::1` first: its
  health check probes `http://127.0.0.1:80/health`.
- **LiveKit egress and ingress could not reach Redis.** Their templates had no password
  for the password-protected Redis; they now pass `REDIS_PASSWORD`, like LiveKit's own.
- **Viewers from homeservers that delegate federation could not sign in.** Federated
  OpenID checks went to `https://<server_name>:8448` and never followed delegation, which
  shut out `matrix.org` users among others. mm-core now resolves server names as the
  Matrix spec says (`.well-known/matrix/server`, then SRV, then port 8448), caches the
  delegation, and stays within `federation.validation_timeout_secs`. With the Helm
  chart's `networkPolicy` on, SRV targets on ports other than 443, 8448 and 8008 are
  still blocked.
- **Subscription checkout failed on real Stripe, and would not have paid the creator.**
  The session set an application fee with no destination, and a fee percent with too many
  decimals. It now pays the creator by destination transfer, as tips do, and rounds the
  fee to two decimals. mm-fakestripe ignores both fields, so the demo never showed it.
- **Retransmissions corrupted live video and recordings.** mm-switch fanned out every
  RTX re-send, mostly probes of packets it already had, as fresh packets: phones showed a
  few frames and recordings had undecodable VP8. It now drops duplicates
  (`mm_switch_source_duplicate_packets_total`), keeps sequence gaps, answers viewers'
  NACKs and forwards their keyframe requests; the recorder rebuilds frames in order and
  skips to the next keyframe after a loss it cannot repair.
- **mm-switch could freeze a source, or leak a subscription, when a viewer changed
  source.** A packet arriving during a switch (every ad pre-roll ends in one) could
  deadlock the source, freezing its viewers and the recorder; a subscription finishing
  after the viewer had moved on could leave it on two sources, or a closed viewer
  subscribed for good.
- **A publisher gets at most one keyframe request per 500 ms**, shared by its viewers and
  the recorder, so a few stuck phones can no longer hold the host at ~3 keyframes a
  second; a new subscriber stops asking once it has a keyframe. New metric
  `mm_switch_source_keyframe_requests_total{result}`.
- **H.264 broadcasts played as a black screen.** Viewer tracks were negotiated as VP8 and
  the VP8 keyframe test passed on H.264 bytes. Viewers now get a VP8 and an H.264 track,
  each source goes out on the matching one, H.264 starts at a real IDR (with SPS/PPS for
  late joiners), and `mm-control` sends `{"type":"codec","video":…}` when the codec
  changes. Apps must render the signalled track; older builds ignore the H.264 one.
- **Flutter SDK on the web (FluffyChat web) could not connect streams.** Publish and view
  sent the offer 500 ms after creating it, usually before any ICE candidates, and Safari
  sent an offer with no media; both are fixed. Viewer counts come from mm-core's
  authenticated fleet proxy instead of unauthenticated mm-switch polling, and a refused
  offer now reports the switch's reason.
- **`@matrixmedia/client` reported every server error as `"unknown"`.** It expected
  lowercase codes mm-core never sends; it now maps each `MM_*` / `M_*` code to its
  category, keeps the exact code in the new `MMError.serverCode`, and falls back on the
  HTTP status. The API contract's error enum now lists exactly the 40 codes the server
  sends, and a test keeps it that way.
- **The widget's SPA build loaded its assets from `/assets/`**, which 404s where it is
  served; it now builds for `/_mm/widget/`, so deploys no longer need
  `--base=/_mm/widget/`.
- **The dashboard's stream page answered 405.** It reads
  `GET /_mm/admin/v1/streams/{id}`, which mm-core never served; that route now returns the
  stream, live or ended, in the list's shape (admin role only, 404 for an unknown id).
- **Like counts grew with every tap.** Each heart tap or like toggle added a row; there is
  now one per user, stream and action, and migration V046 removes existing duplicates.
- **Dashboard → Users created accounts on `steegler.com`** whatever the homeserver; they
  now go on the operator's own server, and password fields are masked. Creation dates
  from current Synapse (milliseconds) no longer show the year 58275, and switching from
  Creator Studio back to Operator Console no longer sticks on `/creator`.
- **The egress meter repeated the same "counters reset" anomaly every minute**, and could
  stop billing a node after an mm-switch restart. Usage with no payer now advances the
  baseline, and the first reading after a restart moves all of the node's rows into the
  new epoch. The first tick after upgrading reports one last reset.
- **Fleet planner: viewers on fan-out nodes were counted twice**, as demand and as used
  capacity, so a broadcast settled on about twice the fan-out it needed, up to the
  per-broadcast ceiling. A healthy node now counts its full capacity, and one that has not
  reported its capacity gets the policy's figure instead of 0, which re-ordered machines
  on every tick.
- **The E2EE key-rotation runbook described features that do not exist** (an admin
  rotate-all endpoint, a grace period, metrics never added). It now documents
  `POST /_mm/client/v1/streams/{id}/rotate-key` (host only), the metrics that exist, and
  the known gap: no client re-keys a connected session yet.

### Security
- **Synapse's admin API is no longer reachable from the internet.** Traefik sent every
  path on `matrix.<domain>` that MatrixMedia does not serve to Synapse, so
  `/_synapse/admin/*` was public. Its endpoints still required an admin token or the
  registration shared secret, except `/_synapse/admin/v1/server_version`, which answered
  without one. The Synapse catch-all now leaves `/_synapse/admin` out, in both of its
  routers (the file router and the docker label on the `synapse` service, which Traefik
  runs side by side), and Traefik answers 404. `/_matrix/*` and `/_synapse/client/*`
  (SSO, password reset, consent pages) are routed as before. The Helm chart's Synapse
  ingress routed `/`; it now routes only `/_matrix`, `/_synapse/client` and
  `/.well-known/matrix`. mm-core and the installer call the admin API on the internal
  network, so they are unaffected, and the post-install self-check now fails if the
  admin API answers publicly. An existing install is fixed by its next `install.sh`
  re-run (or `mmctl upgrade --to`); Synapse restarts once because its labels change. To
  call the admin API by hand, do it on the server, inside the container:
  `docker exec -it matrixmedia-synapse-1 sh`, then `curl http://localhost:8008/_synapse/admin/…`.
- **`GET /_mm/client/v1/streams/active-mine` listed every live stream on the
  server** to any signed-in user: the room id, title, host MXID and viewer count of
  private and invite-only rooms included. It now returns only the active streams in
  rooms the caller has joined, plus the streams the caller hosts. Membership comes
  from Synapse's admin API (`/_synapse/admin/v1/users/{user_id}/joined_rooms`, with
  `MM_SYNAPSE_ADMIN_TOKEN`); without that token, or while Synapse is failing, the
  list holds only the caller's own streams. The cap (now 500) applies after the
  filter and the caller's own streams sort first, so it can no longer cut them. The
  response shape is unchanged.
- **Live streams are members-only.** Anyone signed in who held a stream id could
  watch a private room's broadcast (`POST /_mm/client/v1/streams/{id}/join` only
  checked tier gates and capacity), read its details (`GET /streams/{id}`) and
  list who was watching (`GET /streams/{id}/participants`). Until the
  `active-mine` fix above, every live stream id was handed to every user. All
  three now require the caller to host the stream or to have joined its room
  (same Synapse lookup as `active-mine`). Anyone else gets the same 404 as for a
  stream that does not exist; a 403 would read as a tier gate in the apps. A
  failed lookup counts as not joined. The fleet viewer proxy
  (`/_mm/fleet/v1/streams/{id}/api/viewers/offer`) gets the same membership gate,
  so it is not a way around `/join`. Its viewer count answers a non-member with
  0, as for an unknown stream.
- **The fleet viewer proxy bypassed the paywall.**
  `POST /_mm/fleet/v1/streams/{id}/api/viewers/offer` minted a viewer token and
  forwarded the offer without any of `/join`'s viewer checks. A room member could
  watch a tier-gated or content-gated stream they had not paid for. The route was also
  served while `fleet.proxy_viewers` was off, because the flag only changed the
  `switch_url` that `/join` hands out. In production the route had no public router
  then (it is now routed publicly; see Changed), but any MM user JWT could reach it
  from mm-core's internal networks. Both paths now run one shared viewer gate:
  membership (404), ended (410), the content gate (402 `MM_CONTENT_GATED`, 403
  `MM_INSUFFICIENT_TIER`), the tier gate (403 `MM_PERMISSION_DENIED`, 402
  `MM_TIER_TOO_LOW`) and capacity (409). The proxy refuses every offer with 501 while
  it is off, and 400 for a `source_id` other than the stream's own. Two side effects
  for `/join`, now that it shares the gate:
  - The host can join their own gated stream (as for recordings).
  - A viewer who already holds a seat is no longer refused as "room full" when
    they re-join.
- **`GET /_mm/client/v1/rooms/{room_id}/streams` listed any room's broadcasts** to
  any signed-in user who had the room id: hosts, titles, viewer counts,
  timestamps, state-event ids and tier gates. It now returns them only when the
  caller has joined the room (same Synapse lookup as `active-mine`). Anyone else
  gets only the streams they host there, usually none, and a failed lookup counts
  as not joined. An unknown room still answers with an empty list, and Synapse is
  not asked when the answer cannot depend on membership.
- **Room recordings were readable from outside the room.** `GET
  /_mm/client/v1/rooms/{room_id}/recordings` listed any room's ready recordings
  to any signed-in user who had the room id. For free recordings that included
  the playable URL. `GET /_mm/client/v1/recordings/{id}` returned the same to
  anyone holding a recording id. Both now require the caller to have joined the
  recording's room (same Synapse lookup as `active-mine`), or to be its host.
  Anyone else lists only their own recordings, usually none, and gets a 404 for
  a single recording, as if it did not exist. A failed lookup counts as not
  joined. `Database::list_room_recordings` gains a `hosted_by` filter so that
  list pages exactly.
- **The all-in-one try-it image served Synapse's admin API on its published port.**
  The image's nginx sent every path it does not route elsewhere to Synapse, so
  `/_synapse/admin/*` was reachable on port 8008 of `matrixmedia-allinone:dev`. Its
  endpoints still required an admin token or the registration shared secret, except
  `/_synapse/admin/v1/server_version`, which answered without one. nginx now answers
  404 for `/_synapse/admin`; `/_matrix/*` and `/_synapse/client/*` reach Synapse as
  before. mm-core and the image's init call Synapse directly on `127.0.0.1:8009`, so
  nothing inside the image changes. Pull `:dev` again to get the fix.
- **Federated sign-in checks are stricter and leak less.** The OpenID `sub` must be
  exactly `@localpart:<server_name>` (the old suffix match accepted
  `@admin:victim.org:evil.org` from `evil.org`). Every address discovery would contact is
  checked against the private-address policy and pinned for the request, numeric
  pseudo-hostnames such as `127.1` are refused, proxies are bypassed, and the OpenID token
  no longer appears in error text sent back to the client.
- **Session and admin tokens refuse a signing key under 32 bytes.** Issuing, validating
  and refreshing now fail closed when `MM_JWT_SIGNING_KEY` is empty or short, even on a
  path that skipped config validation, so an empty key can no longer mint or accept
  tokens.
- **`POST /_mm/client/v1/streams/{id}/ad-complete` checks the completion proof.** Anyone
  holding an impression token could end an ad at once, or replay it. The decision's HMAC
  challenge is now stored (migration V045) and `challenge_response` must match: 403 for a
  missing or wrong proof, 404 for another stream's token, 200 with no effect on a repeat.
  Players that send an empty proof are refused; the server's ad timer still returns their
  viewers to the stream.
- **Ad routes no longer expose other people's creatives or impressions.** A creator's
  `GET /ads/{id}` returned any creative, platform ones included, `GET /ads/{id}/stats` any
  creative's stats, and `POST /ads/events` let anyone signed in skip someone else's ad,
  switching that viewer back to the programme. These, `DELETE /ads/{id}` and
  `/ad-complete` now answer anyone else with the same 404 as a missing id. `skip` and
  `complete` are accepted as event names, as documented.
- **Printing the config with `{:?}` no longer shows secrets.** Every config section that
  holds one (JWT key, admin token, database password, Matrix, LiveKit, S3, Stripe and
  LNbits keys, the alert webhook token) prints it as `"<redacted>"`, or `""` while unset,
  and a new field does not compile until it is classified.

## [0.10.0] - 2026-10-06

### Added
- **Stream marker hardening (Phase S of push-driven stream state).** The
  `com.matrixmedia.stream` room markers are now trustworthy as push *triggers*:
  - Guaranteed terminal write on every end path (host end, moderation
    force-end, admin force-end, sweep) via a shared
    `mm_api::stream_lifecycle::finalize_stream_marker` — bot membership is
    ensured first, the write retries 3× with backoff, and permanent failures
    are observable via the new `mm_stream_terminal_events_total` /
    `mm_stream_terminal_event_failures_total` metrics instead of the previous
    fire-and-forget `let _ =`.
  - **Liveness sweep** (60 s tick) auto-ends streams that are not live (no
    active mm-switch WebRTC publisher and no LiveKit participants) for longer
    than `streaming.auto_end_grace_secs` (default 600 s; `0` disables; env
    `MM_STREAMING_AUTO_END_GRACE_SECS`) and writes the terminal marker +
    `feed.broadcast.ended`. The generous grace window deliberately
    protects the host resume flow.
  - **Explicit terminal payload** (`status: "ended"`, `ended_at_ms`,
    `marker_generation`) replaces the bare `{}` clear; active markers gain
    `started_at_ms` / `updated_at_ms` / `marker_generation` staleness fields.
  - **Resume republish**: `POST /streams/{id}/resume` now republishes the
    active marker with a bumped `marker_generation`, giving viewers a push
    edge for "host is back".
  - Migration V031 (`mm_streams.ended_event_id`, `mm_streams.marker_generation`);
    contract `contracts/events/com.matrixmedia.stream.json` rewritten to
    schema v2 (legacy `{}` clear still accepted).
- **Maximum broadcast duration** `streaming.max_broadcast_secs` (Live setting, Operator
  Console → Settings → Streaming; env `MM_STREAMING_MAX_BROADCAST_SECS`; default 43200 =
  12 h; `0` = no limit). The sweep ends a broadcast that started longer ago, live or not,
  through the host-end path, so its recording is finalised too — this also bounds how
  much a recording of an active broadcast writes to disk. Independent of
  `auto_end_grace_secs`: pausing the
  liveness rule does not lift the cap. A 24/7 channel needs `0`. Host apps do not yet
  react to a server-side end: iOS reports a failed reconnect, Android keeps showing
  "LIVE" (same as an admin or moderation force-stop today).
- **Host stream resume** (`POST /streams/{id}/resume`, mm-core 0.8.6): re-mints
  the host's SFU + mm-switch publish credentials for an existing **active**
  stream so a host whose app crashed or lost the network can reconnect to the
  same broadcast instead of orphaning it. Host-only (caller must equal
  `host_user_id`), active-only, suspended users rejected. Reuses the existing
  SFU room, mm-switch source, and Matrix state event so viewers stay connected.
  Native clients surface it by tapping the host's own live banner. See
  [ADR-0009](docs/adr/0009-stream-timeline-source-of-truth.md).
- **Broadcast servers page (Operator Console → Live).** Lists the servers that carry
  broadcasts — mm-switch (origin), LiveKit, LiveKit egress, coturn. mm-switch and
  LiveKit are health-checked (each probe limited to 5 s; a failure must repeat three
  times before "unreachable"); LiveKit egress and coturn are listed, not monitored
  (egress shows the open fallback recordings in mm-core's records, coturn the
  configured TURN URLs). Also shows switch load against an operator estimate
  (`streaming.switch_viewer_capacity`, Live; 0 = not measured), and one row per live
  broadcast with warnings (no source on the switch; recording on the LiveKit egress
  fallback). Backed by a 10 s server-side collector;
  `GET /_mm/admin/v1/broadcast-servers` serves its cache and never probes on request.
  Viewer ids are never returned; the demo role sees structure only.
- **Broadcast servers → Configuration, and Settings → Fleet.** A new Fleet settings group
  holds the ten `fleet.*` settings and `streaming.switch_viewer_capacity` (which moves
  there from Streaming). Both places show the same entries and save the same way;
  editing stays admin-only. `fleet.meter_interval_secs` and `fleet.rating_batch` become
  Restart settings, editable in the dashboard and applied by "Apply & restart". On the
  first boot after upgrading, their current config/env values are imported into the
  database, so nothing changes; after that the database owns them and
  `MM_EGRESS_METER_INTERVAL_SECS` in `.env` is ignored (mm-core warns). The other eight
  `fleet.*` settings stay read-only in the dashboard; they are still set in the config
  file or `.env`. Deploy the dashboard with or before mm-core: an older dashboard does
  not know the Fleet group and would hide these settings.
- `SwitchClient::list_sources` / `list_viewers` now fail on HTTP errors instead of
  returning an empty list, and `remove_source` fails on any non-2xx answer except 404
  (it returned `Ok` for a 401, so a lingering source left no trace).
- **Broadcast fleet P0** (#30): the foundation for renting fan-out, edge and
  GPU-transcode nodes per broadcast — server inventory, placement planner, sweepers, a
  Scaleway provider with a Terraform module, per-stream egress metering (mm-switch
  `GET /api/egress`), broadcaster wallets and a demotion ladder. Every money-spending
  path is off by default and nothing provisions a machine at runtime yet: fleet mode
  `frozen`, billing off, ladder `observe`, viewer proxy off. Migrations V034–V038.
- **Dashboard-driven configuration** (#22): Operator Console → System → Settings edits
  mm-core's settings, classified Live / Restart / Bootstrap / Host-coupled and stored in
  Postgres (V039) with revisions and an audit history. The first start imports the
  file/`.env` values once; after that the database wins and `.env` edits to those
  settings are ignored. `MM_SETTINGS_SAFE_MODE=1` runs on file/env values only.

### Changed
- **Stream timeline tiles are now derived from the authoritative mm-core stream
  list** instead of raw `com.matrixmedia.stream` Matrix state events (which the
  SDK FFI can only read by *type*, not content — so a broadcast's set + clear
  writes both decoded as "started" and rendered as duplicate tiles). Clients
  build dedup coverage windows from `GET /rooms/{id}/streams` (one row per
  broadcast, all hosts) and render exactly one tile per broadcast. See
  [ADR-0009](docs/adr/0009-stream-timeline-source-of-truth.md).
- **One end path for host end and sweep.** `POST /streams/{id}/end` and the liveness
  sweep now run the same `stream_lifecycle::end_and_finalise_stream`. Its DB transition
  only acts on an active stream: ending an already-ended one (the host tapping Stop
  after the sweep ended it) repeats the media cleanup and writes no second marker,
  feed event or metric. Each mm-switch call in it is limited to 15 s. Both now also
  remove the broadcast's `stream-{id}` source from mm-switch (the switch never removes a
  source itself), and both call mm-switch `record/finalise` whenever a switch is
  configured — with monetization off mm-core keeps no recording row, but the switch
  still records.
- **Admin and moderation force-stop run the same end path, and withhold the recordings.**
  `DELETE /_mm/admin/v1/streams/{id}` and the moderation `force_stop_stream` action used
  to delete the SFU room and flip the row only: the mm-switch recorder kept writing (host
  apps keep publishing after a server-side end, and the sweep never looks at an ended
  stream), the recording row stayed `recording`, the source stayed on the switch, and the
  stream metrics drifted. Now the recordings are closed and finalised but **hidden and
  never announced** — publishing a force-stopped broadcast is an operator's call: the
  moderation `unhide_recording` action. Recordings already public before the force-stop
  are left alone. The admin response and the moderation audit log's `metadata` carry
  `withheld_recordings`. The legacy "Stream ended (…)" `m.notice` the force-stops posted
  is gone, as on the host end (`feed.broadcast.ended` covers it).
- `advertising.switch_legacy_lk_source` (`MM_SWITCH_LEGACY_LK_SOURCE`) now defaults to
  **off**. Every shipped host app publishes to mm-switch directly; on the legacy path the
  switch's bot is a LiveKit participant and its subscriber source is never marked
  inactive, so the sweep could never auto-end such a broadcast. Production and the
  one-click template already set it off; a database-stored value is unaffected. An empty
  `MM_SWITCH_LEGACY_LK_SOURCE=` now counts as unset (it used to turn the path on).
- **SFU circuit breaker:** a LiveKit `not_found` answer — e.g. deleting a room
  LiveKit already removed at the end of a switch-only broadcast, or removing a
  participant who already left — no longer counts as an outage (the SFU answered).
  Previously three such answers within 30 s opened the breaker and rejected
  `create_room` (new broadcasts) for 30 s.
- **MinIO removed** (#19): its images are no longer publicly pullable. The one-click stack
  drops it (nothing used it); the dev S3 store is opt-in SeaweedFS (`just dev-s3`).
- **CI and image builds** (#35, #37): PRs into `development` run the same gates as `main`.
  The mm-core and mm-fakestripe images copy only the Rust build inputs and keep cargo's
  registry and `target/` in BuildKit cache mounts, so a non-Rust change is a cache hit.

### Fixed
- LiveKit webhooks were silently dropped: the deploy templates and production's LiveKit
  config post them to `POST /_mm/internal/v1/sfu/webhook`, but mm-core mounted no such
  route, so each one got `404`. mm-core now receives them, verifies LiveKit's signature
  (the JWT in `Authorization`, issued under `MM_SFU_LIVEKIT_API_KEY` and signed with its
  secret, whose `sha256` claim must match the body), logs egress and ingress events and
  unrecognised types at `info` (room / participant / track events at `debug`, since
  LiveKit also carries calls) and counts every event in
  `mm_sfu_webhook_events_total{event}`. Nothing acts on them yet. An unsigned or invalid
  request gets `401`, a correctly signed body that does not decode `400`, and with no
  LiveKit key or secret configured the route answers `503` without verifying anything;
  refusals are counted in `mm_sfu_webhook_rejected_total{reason}`, and a failed signature
  is logged with why (`bad_signature`, `wrong_issuer`, `expired`, `not_yet_valid`,
  `malformed`, `body_hash_mismatch`). LiveKit signs with the key its `livekit.yaml` names
  as `webhook.api_key`, which must be mm-core's `MM_SFU_LIVEKIT_API_KEY`.
- Duplicate "Live / Stream ended" tiles for a single broadcast (every set+clear
  state-event pair rendered twice).
- Past-broadcast tiles by **other hosts** vanishing in multi-host rooms: tiles
  had been injected only for streams with a *playable* recording, but the
  recordings list withholds `playback_url` for non-owners / gated content, so
  every host saw only their own broadcast. Now one tile is injected per ended
  stream regardless of recording (recording attached when available).
- Broadcasts published only to mm-switch are no longer auto-ended by the liveness
  sweep after the grace period: a broadcast whose mm-switch WebRTC publisher source
  is active now counts as live (requires the mm-switch fix that marks a publisher
  source inactive when its connection fails or closes). Broadcasts, and their
  mm-switch recordings, are also no longer cut at about 11 minutes, so they now run
  until the host ends them, the publisher disconnects, or `streaming.max_broadcast_secs`
  is reached. The sweep examines up to 1000 active streams per tick (was 100, newest
  first, so the oldest — the ones the cap targets — fell off silently) and warns at
  the limit.
- The end of a broadcast no longer announces (`feed.recording.available`) a recording of
  that stream a moderator had hidden: the announcement selected every `ready` row.
- A broadcast the sweep auto-ends (a crashed host) is now finalised like a host end: its
  LiveKit fallback egresses are stopped, its mm-switch recording is finalised (the WebM
  gets its trailer) and flipped to `ready` with MP4 tracking and a
  `feed.recording.available` event, and its source is removed from mm-switch. Before, the
  recording row stayed `recording` and the dead source stayed on the switch.
- A wedged LiveKit can no longer hang SFU calls forever: every call behind the SFU circuit
  breaker (`create_room`, `delete_room`, `list_participants`, ...) is now limited to 10 s
  (30 s for starting a local recording, which makes several LiveKit requests in one call)
  and fails with a timeout, which counts as an outage toward opening the breaker.
  (`livekit-api`'s HTTP client has no timeout of its own.)
- Ending a broadcast no longer calls `ListEgress` unless the broadcast has a LiveKit
  fallback recording: on a LiveKit without Redis `ListEgress` answers 500, which the SFU
  circuit breaker counts as an outage, so three ended broadcasts within 30 s opened it and
  blocked new broadcasts for 30 s. A normal switch-only broadcast (no open LiveKit egress
  recording row) now makes no LiveKit egress call; a broadcast with one still lists the egresses
  on its room and stops the ones still running (including the row-less screen-share egress;
  finished or ending ones are skipped), falling back to the recorded egress ids if listing
  fails. With no open LiveKit recording row, an HLS room-composite egress (S3 configured, video
  stream) and a screen-share egress left after the host stopped a LiveKit recording are ended
  by deleting the room rather than by an explicit stop. mm-switch recordings are finalised on
  the switch as before.
- `POST /_mm/admin/v1/login` (public) no longer returns the internal homeserver URL when the
  homeserver cannot be reached or answers with something unreadable: the caller gets a generic
  message (same error code and status) and the detail is logged.
- `GET /_mm/admin/v1/system-health` no longer returns the mm-switch probe's error text
  (which names the internal switch URL) to the read-only demo role; it still gets the
  switch `status`. Other roles are unchanged.
- Web client ↔ server drift (#18): `listActiveMine` silently returned `[]`, five endpoints
  were missing from the contract, and `FeatureDisabled` is now documented as 501.
- SPA roots without the trailing slash (#21) answered 404; they now redirect (relative
  `Location`) to the slash form.

### Security
- `POST /_mm/internal/alert-webhook` (the Alertmanager receiver) took **no
  authentication**, and the deploy templates routed `/_mm/internal` through Traefik:
  anyone could post fake alerts, which mm-core logged as errors and the appservice bot
  posted into the alert room. It now requires `Authorization: Bearer
  <MM_ALERT_WEBHOOK_TOKEN>` (new host-coupled secret setting, also `_FROM_FILE`;
  compared in constant time; `401` otherwise). With no token configured it accepts only
  requests that reach mm-core straight from a private address with no proxy headers.
  The templates no longer route `/_mm/internal` publicly. Existing installs: `mmctl
  upgrade` does not refresh `docker-compose.yml` or `config/traefik-dynamic.yaml` (it warns
  when the compose file predates the token); re-run `install.sh`, or remove the four
  `mm-internal` labels and the `mm-internal` router by hand and pass
  `MM_ALERT_WEBHOOK_TOKEN` to mm-core. Then give Alertmanager's receiver
  `http_config.authorization` with the token (deploy/README.md → Observability). mm-core
  logs which mode it runs in at startup.
- `GET /_mm/admin/v1/ads`, `/ads/{id}/stats` and `/ads/analytics` answered with **no
  token at all** (they took no `AdminAuth`, and the admin routes are also mounted on the
  public client router): the full ad catalogue, owner ids and impression / click totals
  were readable by anyone. They now require an admin session and refuse the demo role.
- The read-only demo role is now an allowlist: it may call only `/health`, `/stats`,
  `/system-health`, `/auth-info`, `POST /login`, `/platform/config-full` (a stub),
  `/settings` and `/settings/audit` (redacted), `/broadcast-servers` (structure only) and
  `POST /server-requests`. Every other admin read — `/streams`, `/recordings`,
  `/donations`, `/lightning-stats`, `/subscriptions`, `/content-gates`, `/creators`
  (which returned each creator's `stripe_account_id`), `/platform/metrics-summary`,
  `/platform/revenue`, `/platform/federation`, `/platform/deployment`, the three ad reads
  and `GET /announcements` — answers it `MM_FORBIDDEN` ("admin access required") before
  any feature or database check, like the routes that already refused it. One helper,
  `AdminAuth::require_admin`, now does that refusal everywhere.
- **FR-347f** (#33): an mm-switch viewer token opens only its own stream's source.

## [0.1.0] - 2026-04-04

### Added

#### Phase 0 -- Foundation
- OpenAPI spec with 17 endpoints
- 3 Matrix event schemas
- Cargo workspace with 6 crates
- Docker Compose with LiveKit, coturn, MinIO, Synapse

#### Phase 1a -- Core Backend + Widget
- Rust backend with SQLite, JWT auth, LiveKit SFU integration
- SolidJS widget with LiveKit audio support
- 78 tests

#### Phase 1b -- Platform
- React admin dashboard (6 pages)
- React standalone web viewer
- iOS SDK (Swift Package)
- Android SDK (Kotlin)
- Helm chart
- 3 MSC drafts

#### Phase 2 -- Video + CDN + MSCs
- Video and screen share streaming
- S3 storage adapter (AWS S3, R2, MinIO)
- CDN signed URLs
- LiveKit Egress for HLS
- 113 tests

#### Phase 3 -- VoD + Recording
- Recording pipeline (Egress -> S3 -> MXC)
- HLS playback in widget, viewer, SDKs
- Admin recording management UI
- 116 tests

#### Phase 4 -- E2EE
- End-to-end encryption via LiveKit Insertable Streams
- Matrix state event key distribution
- AES-GCM-256 shared room keys
- Key rotation API
- 126 tests

#### Phase 5 -- Federation (v1)
- Federated OpenID validation
- Federation allow/deny lists
- .well-known/matrix/matrixmedia service discovery
- 137 tests

### Security
- AGPL-3.0 + Commercial dual license
- Security audit passed (see docs/security-audit.md)

[Unreleased]: https://github.com/MatrixMedia-Project/matrixmedia/compare/v0.13.0...HEAD
[0.13.0]: https://github.com/MatrixMedia-Project/matrixmedia/compare/v0.12.1...v0.13.0
[0.12.1]: https://github.com/MatrixMedia-Project/matrixmedia/compare/v0.12.0...v0.12.1
[0.12.0]: https://github.com/MatrixMedia-Project/matrixmedia/compare/v0.11.0...v0.12.0
[0.11.0]: https://github.com/MatrixMedia-Project/matrixmedia/compare/v0.10.0...v0.11.0
[0.10.0]: https://github.com/MatrixMedia-Project/matrixmedia/releases/tag/v0.10.0
[0.1.0]: https://github.com/MatrixMedia-Project/matrixmedia/releases/tag/v0.1.0
