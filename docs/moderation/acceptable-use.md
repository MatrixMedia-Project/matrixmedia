# Acceptable Use & Reporting Policy

> **DRAFT — pending legal review.** This document describes how MatrixMedia
> handles abuse reports and enforcement today. It is an engineering draft and
> has not yet been reviewed by counsel; the final published policy may differ.

MatrixMedia is an open, federated media platform. To keep it usable and lawful,
everyone who streams, posts, donates, or chats agrees to the rules below.

## What's not allowed

- **Illegal content** — anything unlawful where the operator or the user is
  located, including content that sexually exploits or endangers minors (CSAM),
  which is reported to the appropriate authorities and never tolerated.
- **Harassment & threats** — targeted abuse, stalking, doxxing, or incitement
  of violence against a person or group.
- **Hateful conduct** — content that promotes violence or hatred against people
  based on protected characteristics.
- **Fraud & deception** — scams, payment fraud, impersonation, or misleading
  donation/subscription solicitations.
- **Malware & platform abuse** — distributing malicious software, spamming, or
  attempting to disrupt or overload the service.
- **Non-consensual intimate media** and other content that violates a person's
  privacy or dignity.

Creators are responsible for the content they broadcast and for content in the
channels they host.

## How to report

- **In the apps:** use the **Report** action on a message, user, room, live
  stream, or recording. Reports go to the operator's moderation queue. If your
  account is on another Matrix server, your reports of messages, users, and
  rooms go to the people who run that server.
- **By email:** contact <a href="mailto:support@steegler.com">support@steegler.com</a>
  with a link or identifier (channel, stream, recording, or user ID) and a short
  description.

Reports are reviewed by a human operator. Please report in good faith — repeated
bad-faith or automated reporting may itself be treated as abuse.

## What happens after a report

1. The report enters the operator moderation queue.
2. An operator reviews the reported content and context.
3. The operator takes an action proportionate to the violation (see below), or
   dismisses the report if no violation is found.
4. Every action is recorded in an append-only audit log with the operator,
   reason, and timestamp.

## Enforcement actions

Operators can take graduated action depending on severity:

- **Content removal** — force-stop a live stream, hide / delete a recording, or
  delete a message together with its edits. The pictures and files of the
  message are locked: nobody can load them from this server any more, also when
  the same file is sent again. Other Matrix servers delete the message too, but
  keep a file that somebody there has loaded before.
- **Blocking a channel** *(reversible)* — no broadcasts, recordings or
  subscriptions in it any more, and it leaves the search and the Feed. People can
  go on writing in it.
- **Closing a channel** — everybody of this server is taken out of it, and nobody
  of this server can enter it again. This cannot be undone. People of other
  Matrix servers can go on in it without us. Subscriptions to the channel are not
  renewed; what is paid stays with its creator.
- **Locking all files of an account** — everything it has uploaded to this
  server, also in encrypted chats.
- **Account suspension** *(reversible)* — a suspended account can still sign in
  and read, but cannot broadcast, watch live broadcasts, tip, or take out a
  subscription until the suspension is lifted. Its running broadcast ends. This
  also works for accounts of other Matrix servers.
- **Account deactivation** — for severe or repeated violations, the Matrix
  account is closed. This is possible only for accounts of this server.

Some things are not possible. In a channel without the MatrixMedia bot, a
message of somebody whose account is on another Matrix server can be deleted only
by the team of that channel or by that server. Encrypted messages can be deleted,
but not read: please describe in your report what they say.

Locked files are not deleted. For reports about the safety of a child the
operator also keeps a copy of the deleted message, because the authorities may
ask for it.

## Appeals

If you believe an action against your content or account was a mistake, you can
appeal by emailing <a href="mailto:support@steegler.com">support@steegler.com</a> with
your Matrix user ID and the action you're appealing. We aim to respond within a
reasonable time. Suspensions are reversible; if an appeal succeeds the
restriction is lifted.

## Source

MatrixMedia is open-source under Apache-2.0. The moderation pipeline that
enforces this policy is in
<a href="https://github.com/MatrixMedia-Project/matrixmedia">github.com/MatrixMedia-Project/matrixmedia</a>.
