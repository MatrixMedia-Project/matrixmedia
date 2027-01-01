# Reports: who is told, how they come in, and what your proxy has to do

For operators. What is allowed, and what people are told: [acceptable-use.md](acceptable-use.md).

All reports arrive in **Operator Console → Moderation**, and whoever is named in the settings is told about new ones within
about a minute. Reports about the safety of a child come first everywhere.

## Who is told

| Setting (Operator Console → System → Settings, General) | Environment | |
|---|---|---|
| `reports.notify_accounts` | `MM_REPORTS_NOTIFY_ACCOUNTS` | Matrix accounts. The bot opens a private room "MatrixMedia reports" with each and writes there; the phone rings as for any chat |
| `reports.notify_emails` | `MM_REPORTS_NOTIFY_EMAILS` | Email addresses. Needs the two lines below |
| `email.smtp_url` | `MM_EMAIL_SMTP_URL` | Your mail server: `smtps://user:password@mail.example.org`, or `smtp://user:password@mail.example.org:587?tls=required` |
| `email.from` | `MM_EMAIL_FROM` | The sender, e.g. `matrixmedia@example.org`. The mail server must allow it |

The environment only counts at the first start with this version. The installer names the owner it created and the email
address it was given; for mail you still have to enter a mail server. The room for alerts (`matrix.alert_matrix_room`) is used
only while nobody is named. Without any of these nobody is told, and the reports wait.

The private room says what was reported, not who reported and not their words. A mail passes through servers of others, so it
only says how many reports of which kind there are, and where to look. What does not get through is sent again: in Matrix after a
minute, by mail after ten.

**Try it.** This sends a test message every way and says which one works:

```bash
curl -X POST -H "Authorization: Bearer $MM_ADMIN_TOKEN" http://localhost:6168/_mm/admin/v1/moderation/reports/tell-test
```

`"sent": true` for a mail means that your mail server took it. Look whether it arrived, and not in the spam folder.

## How reports come in

| Report of | How it comes here |
|---|---|
| a broadcast, a recording | the apps send it to MatrixMedia |
| a message | Synapse keeps it, MatrixMedia fetches it every minute |
| a channel | **your proxy hands it to MatrixMedia** (below) |
| a person | the same; without the rule only people of your own server, from Synapse 1.152 on |

Fetching from Synapse needs `MM_SYNAPSE_ADMIN_TOKEN`.

## The rule for the proxy

Matrix apps send reports of channels and people to two addresses of the homeserver. Synapse stores a report of a channel but
has no way to list it, and it drops a report of a person from another server without an error. So these two addresses go to
mm-core (port 6167), and everything else under `/_matrix` stays with Synapse:

```
/_matrix/client/v3/rooms/{room}/report
/_matrix/client/v3/users/{user}/report
```

The installer's proxy and the all-in-one image have the rule. With a proxy of your own:

**Traefik** (the priority has to be higher than that of the rule for Synapse)

```yaml
mm-matrix-reports:
  rule: "Host(`matrix.example.org`) && PathRegexp(`^/_matrix/client/v3/(rooms/[^/]+|users/.+)/report$`)"
  priority: 300
  service: mm-client        # http://mm-core:6167
```

**nginx**

```nginx
location ~ ^/_matrix/client/v3/(rooms/[^/]+|users/.+)/report$ { proxy_pass http://mm-core:6167; }
```

**Kubernetes.** A plain Ingress cannot express it, so the Helm charts do not have it. Use what your controller offers for a
rule with a regular expression, for example an `IngressRoute` of Traefik with the rule above. We have not tried this
ourselves; the check below tells you whether it works.

**Check it.** This reports nothing, because nobody is signed in:

```bash
curl -X POST https://matrix.example.org/_matrix/client/v3/rooms/check/report
```

`Sign in to report to MatrixMedia` is right. Any other answer comes from the homeserver, and reports of channels are lost.

**Going back to an mm-core from before this** (0.13 or older): take the rule out first. That version does not know the two
addresses, and the apps would say that a report was not sent.

## Deleting a message and its files

A report of a message shows its words and the kind and size of its files, never a picture. It shows the edits too, and where
apps show different texts of one message, all of them. **Delete message and its files** does this, in this order:

1. Locks the files, the small previews and those of every edit, also of edits that the author has deleted. Synapse calls it
   quarantine: nobody can load them from your server any more, nor the same file sent again. They are still on your disk.
2. Deletes the message and its edits for everybody in the channel. Other Matrix servers follow, but keep a file that
   somebody there has loaded before.
3. Asks Synapse whether it is really gone. What is not is named, there and in the list of actions, and the report stays open.

**Look at who uploaded a file.** A message can show a file of somebody else, for example their own picture. Locking it locks
it for them, too. The page warns of that.

**Unlock its files** gives back what was locked because of this message. Synapse unlocks the same file everywhere. So a file
stays locked when it was locked before, when it is also part of another message that was reported for the safety of a child, or
when all files of its owner or of a channel were locked.

**When the author has written very much** in the channel after the message (more than 10,000 messages, or 1,000 deleted ones),
older edits can be missed. The page and the answer say so, and the report stays open until you choose *Done*.

| In the channel | Who deletes | Not possible, and the page says so |
|---|---|---|
| the MatrixMedia bot, with the right to delete | the bot, whatever it is and whoever wrote it | |
| no bot, or without the right | Synapse, in the author's name (1.157 or newer) | messages of people from other Matrix servers · polls, stickers and the like · in a channel of version 10 or older: while the author is suspended |

Where the message has to stay, **Lock its files** still works for every file that is on your server.

**Encrypted chats.** The server cannot read the message and does not see which files belong to it. **Lock all their files** on
the person reaches them: everything that account has ever uploaded to your server, also its own picture. No button undoes
that, also not "Unlock its files" on one of their messages. Only an admin of the Matrix server can, file by file.

**What is kept.** The list of actions names the message, its author, the channel, the time and the addresses of the files, never
the words. Synapse forgets the words of a deleted message after seven days (`redaction_retention_period`). If a report of the
message is about the safety of a child, or the reason you type says so, a copy of the message is kept before it is deleted, in the
table `mm_moderation_kept_messages`. Nothing deletes it by itself. **How long you must or may keep it, and who may see it, is
for a lawyer.** For the same reason no button deletes a file for good.

## Blocking and closing a channel

A report of a channel shows its name and topic, who made it, how many people are in it, whether a broadcast is running, its
recordings and its subscribers.

| | **Block channel** | **Close channel** |
|---|---|---|
| Can it be undone? | yes, by an operator: **Unblock channel**. Not by the channel's owner | **no, never** |
| Writing in it | goes on | over for everybody of your server; they are taken out and cannot enter again |
| Broadcasts, recordings | the running one ends, nobody can start one; recordings are not shown | the same |
| Search, Feed | it leaves both | the same |
| Subscriptions to this channel | do not renew; what is paid stays paid, and the bot tells the subscribers. Subscriptions to its creator as a whole go on | the same |
| People of other Matrix servers | stay in it, without MatrixMedia | stay in it and can go on among themselves |

Closing is final because Matrix has no way back: a channel in which nobody is left can never be entered again. So block first
when you are not sure. The people who are taken out find a chat "Channel closed" with one message of the bot. It says which
channel it was, not why. They can leave it like any other.

**A big channel takes a while.** In a test 300 people were out after 26 seconds, and on a busy computer after two minutes. After
about two minutes the page stops waiting and says that the channel is still being closed. The server finishes it by itself when
everybody is out, and that is on the report, too. If people are still in it after an hour, choose **Close channel** again.

**What ends a little later.** Somebody can be paying in the very moment of the block, Stripe does not answer, or there are more
subscribers than can be dealt with in a minute. The server looks every few minutes for what still runs in a blocked channel and
ends it, and it tells whoever was not told yet. Until then the page says how much still runs. What was ended this way is on
the same report, done by `mm-core`.

**Recordings in a blocked channel** are shown to nobody, also not to their owner, who cannot delete them either. You can, on the
page Recordings. Unblocking shows them again, except those that are hidden for another reason. The recording of a broadcast that
the block has ended stays hidden, as after **Force-stop**.

Blocking and closing delete no recording. But when its owner closes their Matrix account, their recordings go after the usual time,
also those in a blocked channel (setting `closed_accounts.keep_recordings_days`). If you must keep one, save it before.

**Nothing is deleted.** What was written stays in your Synapse, and somebody who was in the channel can still read it with the
right tools. That is on purpose, see "What is kept" above.

**Lock all its files** is a button of its own, because it reaches further than the channel: a file is locked wherever it was
sent. Only files that apps show are locked, and only those that their sender has uploaded: anybody can send the address of
somebody else's picture. So forwarded files and stickers stay open; the answer says how many, and **Lock its files** on a
reported message reaches them. Of encrypted messages none are locked, because the server cannot read them. No button undoes it.

**Payments.** The channel's own tiers stay, but nobody can take one while it is blocked. After unblocking, subscribers have to
start again themselves. If a creator has disconnected Stripe, a subscription can only be ended here. The answer says so, and the
bot tells the subscriber to cancel it with Stripe.

**What cannot be blocked or closed:** the rooms that the server itself uses, such as the one for alerts and the private ones in
which the bot tells people something. Anybody could report one of them.

Needs Synapse 1.50 or newer.

## Done or Dismiss?

*Dismiss*: there was nothing wrong. *Done*: the report was right, and it is dealt with in another way, for
example by the team of the channel. Both are in the list of actions with your reason.

## Good to know

- These reports are kept in MatrixMedia only. They do not appear in tools that read Synapse's own lists.
- Somebody whose account is on another Matrix server reports messages, channels and people to *their* server. That is how
  Matrix works. Their reports of broadcasts and recordings do come to you.
- **Suspending** keeps an account out of MatrixMedia, wherever it comes from, and ends its running broadcast. For an account
  of your own server it is suspended in Matrix too. An account of another server can go on in Matrix; ban it from your
  channels there. Only its own server can close it.
