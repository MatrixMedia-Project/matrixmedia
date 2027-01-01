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

## Good to know

- These reports are kept in MatrixMedia only. They do not appear in tools that read Synapse's own lists.
- Somebody whose account is on another Matrix server reports messages, channels and people to *their* server. That is how
  Matrix works. Their reports of broadcasts and recordings do come to you.
- **Suspending** keeps an account out of MatrixMedia, wherever it comes from, and ends its running broadcast. For an account
  of your own server it is suspended in Matrix too. An account of another server can go on in Matrix; ban it from your
  channels there. Only its own server can close it.
