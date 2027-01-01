# Deploy your own MatrixMedia server

One command stands up a complete, self-hosted MatrixMedia stack — Matrix chat,
voice/video calls, live streaming + recordings, and the creator monetization
suite — behind its own Traefik with automatic Let's Encrypt TLS.

**New here?** Follow the step-by-step guide, [docs/install.md](../docs/install.md) (requirements, firewall ports, DNS, signing in, backups, troubleshooting), or hand an AI agent [docs/install-agent.md](../docs/install-agent.md). This page is the reference.

## Install — pick one

**Guided (asks a few questions):**

```bash
sudo bash -c "$(curl -fsSL https://raw.githubusercontent.com/MatrixMedia-Project/matrixmedia/main/deploy/install.sh)"
```

With no `--domain`/`--no-domain`/`--vendor-subdomain` and a terminal to ask in, the
installer runs a guided setup (`lib/wizard.sh`): it checks the server, asks for the address
(try-it or own domain, with a live DNS check), the owner account and payments, shows a
review, then runs itself with the answers as the flags below and draws the steps as a
checklist. `--wizard` forces it. `--non-interactive`, any mode flag, or no terminal at all
(cloud-init, CI, `ssh host cmd` without `-t`) keeps the flags-only path. The questions are
read from `/dev/tty`. Piped into sudo (`curl … | sudo bash`) they cannot be: sudo's
`use_pty` (the default on Ubuntu 22.04+ and Debian 12) runs a command whose stdin is not a
terminal in a background process group of its own pty, where reading the terminal fails
(EIO). The wizard detects that (`/proc/$$/stat`: pgrp ≠ tpgid) and prints the
`sudo bash -c "$(curl …)"` form above instead. `curl … | bash` as root works either way.

**Instant (nothing needed, throwaway):**

```bash
curl -fsSL https://raw.githubusercontent.com/MatrixMedia-Project/matrixmedia/main/deploy/install.sh | sudo bash -s -- --no-domain --non-interactive
```

Self-signed TLS, no federation, disposable identity — for kicking the tires.

**Your domain (the real thing):** point A records for `example.com`, `matrix.example.com`, `call.example.com` at the server, then:

```bash
curl -fsSL https://raw.githubusercontent.com/MatrixMedia-Project/matrixmedia/main/deploy/install.sh | sudo bash -s -- --domain example.com --email you@example.com
```

**Cloud-init (fully unattended):** paste `deploy/cloud-init/user-data.example` into your provider's user-data box at VM creation. The installer retries until your DNS resolves.

Docker is installed automatically if missing. Add `--demo` for the fake-payment demo stack (never in real-money production).

The piped one-liner downloads the repository (`main`, the latest release) into
`/opt/mm/src` and runs the installer from there; `mmctl` is linked from that copy, so
leave it in place. To install a specific release instead, set the tag:
`curl -fsSL …/install.sh | sudo MM_DEPLOY_REF=<tag> bash -s -- --domain …`.
Already cloned the repo? `sudo deploy/install.sh --domain …` runs from your checkout and
downloads nothing.

### Owner login

The person who deploys the server is its **owner/admin**. Pass the username and
password you want to sign in with (typically the same as your main-service
login) and the installer provisions you as a Synapse admin on the new server:

```bash
... install.sh --domain example.com --email you@example.com \
    --admin-user alice --admin-pass 'your-password'
```

You then sign in to the Operator Console at `https://matrix.example.com/_mm/dashboard/`
as `@alice:example.com` with full owner/admin rights, and to any Matrix app with the
homeserver `example.com`. If you omit the flags, the installer prompts for them
(interactive) or generates a random `admin` account saved to
`/opt/mm/admin.credentials` (non-interactive). Each deployment is an independent
Matrix homeserver, so this owner account is local to your server.

When piped through `curl | bash` the installer cannot prompt, so omitting
`--admin-user`/`--admin-pass` generates an admin account (credentials in
`/opt/mm/admin.credentials`); pass the flags explicitly to choose your own.

`https://matrix.<domain>/` serves a small welcome page, copied from `landing/` into
`/opt/mm/web/landing` (`lib/landing.sh`). It shows the server's name, links to the Creator
Studio and the Operator Console, and a public contact address: `--support-email`, or
`--email` without it. The installer never overwrites a site you put in that folder
yourself.

mm-core talks to Synapse's admin API with its own account, `@mm-core:<domain>`
(password `MM_SYNAPSE_SERVICE_PASS` in `.env.secrets`), never with the owner's
session. So the owner can change their password freely, and a re-run of the
installer leaves the owner account alone unless `--admin-user`/`--admin-pass`
is passed. The installer also takes this account off Synapse's rate limits: with its
tokens the bot is invited into every new channel, and Synapse would take only 5 such
invitations in a row, then one in 5.5 minutes. Everybody else stays limited.

### Driving the installer from a program

- `MM_PROGRESS_FILE=<file>`: one tab-separated line per step as it starts
  (`step <n> <total> <id> <label>`; ids `check config download start owner verify`) and
  `done <domain>` at the end. A failed run ends after the step that failed, with a
  non-zero exit code. The guided setup reads the same file.
- `$MM_ROOT/install-result.json` (0600): written by a finished install. Domain, console,
  studio, homeserver and call URLs, the owner's Matrix ID, the credentials file's path,
  and whether the install is temporary or in demo mode. No secrets.
- `MM_ADMIN_PASS=<password>`: the owner password, instead of `--admin-pass` (which
  every local user can read in `ps`).
- `MM_PUBLIC_IP=<ipv4>`: the server's public address, when the lookup through
  ifconfig.me/ipify gives the wrong one or is blocked. With `MM_ALLOW_PRIVATE_IP=1` as
  well, a private (RFC 1918) address is accepted: a lab or LAN install, whose calls and
  streams reach only devices on that network. `--no-domain` then names it
  `<ip-dashed>.sslip.io`. Neither is stored: set both again for every re-run and
  `mmctl upgrade`, or a `--no-domain` install re-derives its name from the address
  ifconfig.me sees and becomes a different server (the guided setup refuses that case).

- `MM_BIND_IP=<ipv4>`: the only address of the server that takes ports 80 and 443. Without it
  they are taken on all addresses, which fails when another program has one of them on
  another address. Kept in `.env`, so a re-run and `mmctl upgrade` need it no more.

### Re-running the installer

A re-run converges: it keeps secrets, data and the owner account. If an install
already completed (`/opt/mm/admin.credentials` exists), it first runs
`mmctl backup` and stops if that fails, because the one-liner fetches `main` and a
newer release migrates the database forward. `MM_SKIP_BACKUP=1` skips that backup.

It makes every configuration file anew. A file you edited is replaced too, because it has to
fit the new release, but it is kept beside the new one as `<file>.mm-yours-<time>`; the run
names it when it does so and once more at its end. Copy over what you still need.

## Day-2 operations

```
mmctl check                 health report; changes nothing
mmctl backup [--media]      config + signing key + both databases → $MM_ROOT/backups/
mmctl upgrade               backs up FIRST, then re-pulls the installed pins, renews the
                            configuration files, rolls + smokes
mmctl upgrade --dry-run     says which configuration files would change; changes nothing
mmctl upgrade --to <tag>    moves to another release (downloads it, backs up, runs its installer)
mmctl restore [archive]     roll back to a backup (destructive; asks first)
mmctl secrets               which secrets exist (never prints a value)
mmctl uninstall [--purge]   stop the stack; --purge destroys the data volumes
```

### The rollback contract — read this before you upgrade

**The database rolls forward only.** Migrations are apply-once and there are no
down-migrations. A newer mm-core may add a column, backfill it and drop the old one;
running the previous binary against that schema is *undefined*, not "the previous version".

So there is exactly one way back from a bad upgrade: **restore from backup**.

That is why `mmctl upgrade` takes a backup *first* and **aborts if the backup fails**. A
backup is not a courtesy taken alongside the upgrade — it IS the rollback, and an upgrade
that proceeded without one would have silently removed your only exit.

If an upgrade rolls but the smoke test fails, mmctl prints the exact restore command. Do
not "roll back" by starting an older image: the schema has already moved. For the same
reason `mmctl upgrade --to` refuses a release older than the installed one.

`mmctl upgrade --to <tag>` downloads the tag into `$MM_ROOT/src.new` first (a wrong tag
changes nothing), takes and verifies the backup, then replaces `$MM_ROOT/src` and runs
that release's `install.sh` with this install's domain, email and mode (read from
`.env`). The backup's config tarball carries `versions.env`, `docker-compose.yml` and the
templates, so `mmctl restore` brings back the old release's image pins and configuration
along with its databases. It re-runs without `--build`: a natively built install re-runs
`install.sh --build` instead.

### Configuration files

The installer copies `templates/`, `docker-compose.tmpl.yml` and `versions.env` into
`$MM_ROOT` and makes `docker-compose.yml` and everything in `config/` from them.
`mmctl upgrade` does that again, from the same templates and today's `.env`, so a setting you
changed in `.env` reaches the files that use it with the next upgrade. The templates change
only with a release: `mmctl upgrade --to <tag>`, or a run of the installer. When the images
are newer than the templates (a pin in `.env`, a checkout that moved on), the upgrade says so.

What happens to a file depends on who wrote it. mmctl keeps the checksum of everything it
writes in `config/.rendered`.

| The file | `mmctl upgrade` | `install.sh`, `mmctl upgrade --to`, `mmctl init`, `mmctl rotate` |
|---|---|---|
| is what mmctl wrote | makes it anew; the backup has the one before | make it anew |
| was edited since | leaves it, writes the new version beside it as `<file>.mm-new` | make it anew, keep yours as `<file>.mm-yours-<time>` |
| has no record (a server, or a restored backup, from before the record) and differs from its template | as edited | as edited |

After an upgrade that names a `.mm-new` file: compare the two (`diff` shows passwords), copy
over what is missing or take the new one whole with `cp <file>.mm-new <file>` (`cp`, not `mv`:
the file keeps its owner and mode), delete the `.mm-new` file and run `mmctl upgrade` again.
You can merge inside the `.mm-new` file: an upgrade leaves one that you changed alone.

A value in `.env` with a space or a special character needs quotes: `NAME='My Server'`. mmctl
stops before it changes anything when it finds a line that bash and docker compose would read
differently, and names the file and the line.

Safeguards:

- All files are made first. `docker compose config` checks a new `docker-compose.yml` before
  anything is pulled, and the files are put in place only after the pull. If something is
  wrong up to there, nothing has changed.
- A container does not notice new content in a mounted file, and neither does `up -d`, so
  the containers that use a changed file are restarted.
- `mm-postgres-pg_hba.conf` and `mm-postgres-postgresql.conf` go first, on their own: Postgres
  reads the new rules before they are in force, then mm-core's login is tried. If either
  fails, the old files are put back and the upgrade stops.
- Ctrl-C or a lost connection while the files are being replaced puts the old ones back. After
  a power failure or a `kill -9` the next `mmctl upgrade`, `mmctl backup` (the nightly one too) or
  run of the installer does that before it takes its backup.
- `mmctl upgrade`, `backup`, `init`, `rotate`, `restore` and the installer never run beside each
  other: the second one stops at once, with an error, and names the first.
- A file may be a link. It stays one through an upgrade. The backup has its content, so after a
  restore it is a file of its own.
- Templates of another release than the images are not used. That is the case after a restore
  of a backup from before backups held the templates.

### Backups

`mmctl backup` writes one timestamped set to `$MM_ROOT/backups/`, every file 0600:
`config-<ts>.tar.gz` (config, `.env`, `.env.secrets`, `versions.env`,
`docker-compose.yml`, the templates and Synapse's signing key) and a `pg_dump` of each database.
`--media` adds `media-<ts>.tar` with the `synapse-data`, `recordings-data` and `mm-data`
volumes and the ad folders; `mmctl restore` does not restore it (see
[docs/disaster-recovery.md](../docs/disaster-recovery.md#restore-media-files) for the
command). After a fully successful backup, sets older than `MM_BACKUP_KEEP_DAYS` days
(default 14, `0` keeps all; set it in `.env`) are deleted; of the media archives the newest
`MM_BACKUP_KEEP_MEDIA` (2) stay. Then `MM_BACKUP_COPY_CMD`, if set, gets the new files.

A first install writes `/etc/cron.d/matrixmedia-backup`, which runs `mmctl backup` every
night (`MM_BACKUP_NIGHTLY=false` in the environment: no job). An existing server only gets a
hint; `mmctl backup --nightly on` switches it on.

## Topology

```
                          ┌──────────────────────────────┐
   :80  :443  ───────────▶│  Traefik (own, ACME)         │
                          │  mm_network (project bridge) │
                          └───┬───────────────┬──────────┘
        apex example.com  ◀───┤ well-known    │
   matrix.example.com ◀───────┤ Synapse · mm-core · mm-switch · web SPAs · LiveKit
     call.example.com  ◀──────┤ Element Call
                              ▼
        Postgres ×2 · Redis · coturn · lk-jwt · restart-page · (fakestripe in demo)
```

Everything runs on a private `mm_network`. Traefik publishes the web ports (80/443);
LiveKit, coturn and mm-switch publish their media ports (see the port table below).

## Hostnames & ports

| Host | Serves |
|---|---|
| `example.com` (apex) | `.well-known/matrix/{server,client}` |
| `matrix.example.com` | Synapse, mm-core API, mm-switch, web SPAs, LiveKit, lk-jwt |
| `call.example.com` | Element Call (file-based router in `config/traefik-dynamic.yaml`) |
| `:80` / `:443` | Traefik (HTTP→HTTPS redirect; ACME) |
| `3478` TCP and UDP, `5349` TCP, `50021`–`50040` UDP | coturn (TURN/STUN) |
| `7881` TCP, `50000`–`50020` UDP | LiveKit (calls) |
| `50100`–`50300` UDP | mm-switch (streams) |

## BYO-domain vs vendor subdomain

- **Bring your own domain** (`--domain example.com`): you point `example.com`,
  `matrix.`, and `call.` at this host's IP. The installer gates on DNS resolving
  before requesting certs.
- **Vendor subdomain** (`--vendor-subdomain myorg`): **not available yet.** It is meant to
  yield `myorg.matrixmedia.app` with no DNS step, but the vendor DNS behind it is not live,
  so an install with this flag cannot get certificates. Use `--domain`.

## TLS: HTTP-01

DNS-01/wildcard certificates arrive with the vendor-subdomain feature (P2) — today only HTTP-01 is supported.

## All `mmctl` commands

Installed to `/usr/local/bin/mmctl` (a link into the installer's copy of `deploy/`). Run as root.

| Command | Does |
|---|---|
| `mmctl status` | container/health table |
| `mmctl start` / `stop` | bring the stack up / down (data kept) |
| `mmctl restart [svc]` | restart all or one service |
| `mmctl logs [svc]` | tail logs |
| `mmctl doctor` | re-run the self-smoke probes |
| `mmctl check` | health report: containers, disk, backup age; changes nothing |
| `mmctl backup [--media]` | tar config, env files, pins and the signing key, and `pg_dump` each database; `--media` adds the media files. Prunes sets older than `MM_BACKUP_KEEP_DAYS` (14) |
| `mmctl backup --nightly on` / `off` | write / remove the nightly backup job |
| `mmctl upgrade` | backup FIRST, then re-pull the **installed** release's pins, renew its [configuration files](#configuration-files), roll + smoke |
| `mmctl upgrade --dry-run` | which configuration files an upgrade would change, and which it would leave because you edited them; changes nothing |
| `mmctl upgrade --to <tag>` | move to another release: download it, refuse a downgrade, backup FIRST, run its installer ([docs/install.md](../docs/install.md#upgrading-to-a-new-release)) |
| `mmctl update` | pull + re-up **without** a backup; prefer `mmctl upgrade` |
| `mmctl restore [archive]` | roll back to a backup (destructive; asks first) |
| `mmctl secrets` | which secrets exist (never prints a value) |
| `mmctl uninstall [--purge]` | stop the stack; `--purge` destroys the data volumes |
| `mmctl rotate <secret> [--dry-run]` | rotate a generated secret in dependency order ([runbooks](docs/rotation-runbooks.md)) |
| `mmctl rotate --list` | show the rotation dependency map |
| `mmctl renew-certs` | restart Traefik to refresh ACME |
| `mmctl version` | print build ref |

## Push notifications

Mobile push **for the official MatrixMedia app** is **not** configured by a
self-host deploy (it needs Apple/Google credentials and a shared gateway — a
separate epic). What works out of the box:

- **Web push** (browser notifications) — no vendor credentials needed.
- **Generic Matrix mobile clients** (Element, etc.) — they use their own app and
  push gateway against your homeserver normally.

A customer who ships *their own* mobile client can later add an own-credentials
push gateway; that's deferred and off by default.

## Observability

The operator monitoring stack (Prometheus / Grafana / Alertmanager) is **not**
included in this Phase-1 installer to keep the footprint lean; it's a planned
follow-up. mm-core/mm-switch still expose Prometheus metrics endpoints you can
scrape from your own monitoring.

### Sending alerts to mm-core

mm-core receives Alertmanager webhooks at `POST /_mm/internal/alert-webhook`: it logs
every alert and, when `MM_ALERT_MATRIX_ROOM` is set, posts a summary to that room as the
appservice bot. The path is not routed through Traefik; Alertmanager reaches mm-core
over the docker network.

Give the receiver a token. Generate one (`openssl rand -hex 32`), set it as
`MM_ALERT_WEBHOOK_TOKEN` in `.env.secrets`, recreate mm-core and mm-switch, which uses it for stream keys too (`mmctl start` does both), and give
Alertmanager the same value. mm-core logs `alert webhook: bearer token required` at
startup once the token is in effect.

```yaml
receivers:
  - name: mm-core
    webhook_configs:
      - url: http://mm-core:6167/_mm/internal/alert-webhook
        send_resolved: true
        http_config:
          authorization:
            type: Bearer
            credentials_file: /etc/alertmanager/mm_alert_webhook_token
```

With a token set, a request without it, or with any other value, gets `401`. Without one,
mm-core accepts only requests that reach it straight from a private address (no
`X-Forwarded-For`, `X-Real-Ip` or `Forwarded` header), so the endpoint is never usable
through the reverse proxy, but anything on the docker network can post alerts. That
check trusts the peer address, so **set the token wherever something NATs traffic to
mm-core's port**: a published `-p 6167` over IPv6 (Docker's userland proxy makes the
client appear as the bridge gateway), rootless Docker, or a Kubernetes NodePort /
LoadBalancer Service with `externalTrafficPolicy: Cluster`. On Kubernetes, set it in any
case: an Ingress with a path of its own, such as `/`, publishes this route too.

mm-core also reads `MM_ALERT_WEBHOOK_TOKEN_FROM_FILE` (a file under `/run/secrets/`) if you
mount the token as a Docker secret yourself; the compose template does not.

**Installs from before this change:** until `docker-compose.yml` and
`config/traefik-dynamic.yaml` are those of a release that has it (`mmctl upgrade --to <tag>`,
or re-run `install.sh`), mm-core does not receive `MM_ALERT_WEBHOOK_TOKEN`,
and the old `mm-internal` router (the four `traefik.*.mm-internal.*` labels on mm-core, and
the `mm-internal` router in `config/traefik-dynamic.yaml`) still publishes the path.
mm-core refuses every alert post that comes through Traefik anyway; refresh the files
before relying on the token.

### LiveKit webhooks

LiveKit posts its webhooks to `POST /_mm/internal/v1/sfu/webhook` over the docker network.
mm-core verifies each one against LiveKit's signature and only logs and counts it
(`mm_sfu_webhook_events_total{event}`); nothing acts on these events yet. LiveKit signs
with the key named by `webhook.api_key` in `livekit.yaml`, so that key must be the one
mm-core has as `MM_SFU_LIVEKIT_API_KEY` (with the matching secret). Otherwise every
webhook is refused with `401`, counted in
`mm_sfu_webhook_rejected_total{reason="invalid_signature"}`, and logged as
`LiveKit webhook: request rejected` with `why=bad_signature`. (`why=expired` or
`not_yet_valid` instead points at clock skew between the two hosts.) If mm-core has no
LiveKit key or secret at all, the route answers `503` and verifies nothing.

## Troubleshooting

- `mmctl doctor` — re-runs the health probes and points at the failing service.
- `mmctl logs <svc>` — e.g. `mmctl logs synapse`, `mmctl logs traefik`.
- "The server is restarting" on every web page, and it does not go away? That is the page Traefik
  shows while `mm-web` does not answer: `mmctl logs mm-web`.
- Certs not issuing? Check DNS resolves to this host and `:80`/`:443` are open,
  then `mmctl renew-certs`.
- Admin credentials are written to `/opt/mm/admin.credentials` (mode 600).

## Files

```
deploy/
  install.sh                one-shot installer (preflight→dns→gen→render→up→bootstrap→smoke)
  mmctl                     day-2 operations
  docker-compose.tmpl.yml   full stack, ${VAR}-templated
  templates/*.tmpl.*        rendered to /opt/mm/config/ at install time and by every upgrade
  lib/*.sh                  installer library (sourced by install.sh + mmctl)
  docs/                     secrets inventory + rotation runbooks
  .env.example              documented non-secret configuration
```
