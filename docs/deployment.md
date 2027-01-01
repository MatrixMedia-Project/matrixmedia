# MatrixMedia Deployment Guide

Production deployment guide for MatrixMedia, covering Docker Compose, monetization setup, Stripe integration, and Kubernetes/Helm.

> **Installing on a server?** Use the one-command installer and follow [install.md](install.md). It sets up everything below, including TLS, the appservice registration, secrets and backups. This document describes assembling the stack by hand from `infra/docker`, and Kubernetes/Helm.

---

## Table of Contents

1. [Prerequisites](#1-prerequisites)
2. [Quick Start (5 minutes)](#2-quick-start-5-minutes)
3. [Configuration Reference](#3-configuration-reference)
4. [Enabling Monetization](#4-enabling-monetization)
5. [Stripe Setup](#5-stripe-setup)
6. [Helm / Kubernetes Deployment](#6-helm--kubernetes-deployment)
7. [Backups](#7-backups)
8. [Troubleshooting](#8-troubleshooting)

---

## 1. Prerequisites

**Required:**

| Dependency | Minimum Version | Notes |
|---|---|---|
| Docker | 24+ | With Docker Compose v2 (`docker compose`) |
| Matrix homeserver | Synapse 1.90+ recommended | Any spec-compliant homeserver works |
| Reverse proxy | nginx / Caddy / Traefik | TLS termination for production |

**Optional (for monetization):**

| Dependency | Notes |
|---|---|
| Stripe account | Free to create; test mode keys for development |
| PostgreSQL | 16+ recommended; included in Docker Compose stack |

**Ports used by the stack:**

| Port | Service | Protocol |
|---|---|---|
| 6167 | mm-core Client/Widget API | TCP |
| 6168 | mm-core Admin API | TCP (bind to 127.0.0.1 in production) |
| 9090 | mm-core Prometheus metrics | TCP |
| 7880 | LiveKit signaling | TCP |
| 7881 | LiveKit TCP media | TCP |
| 7882 | LiveKit UDP media | UDP |
| 3478 | coturn STUN/TURN | TCP + UDP |
| 5349 | coturn TURN over TLS | TCP |
| 8008 | Synapse homeserver | TCP |
| 5432 | PostgreSQL | TCP |

---

## 2. Quick Start (5 minutes)

### Step 1: Clone the repository

```bash
git clone https://github.com/MatrixMedia-Project/matrixmedia.git
cd matrixmedia
```

### Step 2: Copy environment file

```bash
cp infra/docker/.env.example infra/docker/.env
```

### Step 3: Configure required values

Edit `infra/docker/.env` and set at minimum:

```bash
# Point to your Matrix homeserver (use container name if in same Compose network)
MM_MATRIX_HOMESERVER_URL=http://synapse:8008
MM_MATRIX_SERVER_NAME=your-domain.com

# Generate production secrets (never use the dev defaults in production)
MM_JWT_SIGNING_KEY=$(openssl rand -base64 32)
MM_ADMIN_TOKEN=$(openssl rand -base64 32)
MM_MATRIX_AS_TOKEN=$(openssl rand -base64 32)
MM_MATRIX_HS_TOKEN=$(openssl rand -base64 32)
```

### Step 4: Uncomment mm-core in docker-compose.yml

Edit `infra/docker/docker-compose.yml` and uncomment the `mm-core` service block (lines 12-37). Alternatively, build the image first:

```bash
docker build -f infra/docker/Dockerfile -t matrixmedia-mm-core:local .
```

### Step 5: Start the stack

```bash
cd infra/docker
docker compose up -d
```

Wait for all services to become healthy:

```bash
docker compose ps
```

All services should report `healthy` or `running`.

### Step 6: Register the appservice with Synapse

The `mm_appservice.yaml` file is already bind-mounted into the Synapse container at `/synapse_conf/mm_appservice.yaml`. Add it to your Synapse configuration:

Add to your Synapse `homeserver.yaml`:

```yaml
app_service_config_files:
  - /synapse_conf/mm_appservice.yaml
```

For the Docker Compose Synapse, the appservice file is already mounted. Restart Synapse to pick it up:

```bash
docker compose restart synapse
```

**Important:** The tokens in `mm_appservice.yaml` must match `MM_MATRIX_AS_TOKEN` and `MM_MATRIX_HS_TOKEN` in your `.env`. If you changed them in Step 3, update `mm_appservice.yaml` accordingly:

```yaml
# infra/docker/mm_appservice.yaml
id: matrixmedia
url: "http://mm-core:6167"
as_token: "<same value as MM_MATRIX_AS_TOKEN>"
hs_token: "<same value as MM_MATRIX_HS_TOKEN>"
sender_localpart: mmbot
namespaces:
  users:
    - exclusive: false
      regex: "@mmbot:.*"
  rooms: []
  aliases: []
rate_limited: false
protocols: []
```

### Step 7: Verify health

```bash
curl -s http://localhost:6168/_mm/admin/v1/health | python3 -m json.tool
```

Expected response:

```json
{
  "status": "ok",
  "components": {
    "database": "ok",
    "sfu": "ok",
    "homeserver": "ok"
  }
}
```

---

## 3. Configuration Reference

All configuration uses environment variables with the `MM_` prefix. Secrets support the `_FROM_FILE` suffix (e.g., `MM_JWT_SIGNING_KEY_FROM_FILE=/run/secrets/jwt_key`) for Docker secrets and Kubernetes secret volume mounts.

> **After the first start, the database owns the dashboard settings.** Many of the
> variables below (monetization, the platform fee, video limits, federation lists, CORS
> origins and more) are also settings in Operator Console → System → **Settings**. At its
> first start mm-core copies their current values into its database, and from then on the
> database value wins: a later change in `.env` is ignored (mm-core logs a warning naming
> the ignored variables, and the Settings page marks them). Change those settings in the
> dashboard: **Save**, then **Apply & restart** for the ones marked "restart". `.env` stays
> two things for them: the **first-boot seed**, and the **fallback** mm-core runs from
> when it cannot use the stored values: in safe mode (the break-glass
> `MM_SETTINGS_SAFE_MODE=1`, or automatic when a stored value is invalid) it ignores the
> stored settings and runs from file + `.env` alone, and a stored secret it cannot
> decrypt keeps its `.env` value. Bootstrap values (database URL, JWT signing key, admin
> token, public URL) and values shared with another service (Synapse, LiveKit) are
> read-only in the dashboard and stay in `.env`. Secret settings (such as the Stripe,
> LNbits and S3 keys) are stored only when `MM_SETTINGS_ENCRYPTION_KEY` is set; without
> it they stay in `.env`. Details: [deploy/docs/settings.md](../deploy/docs/settings.md).

### Server

| Variable | Default | Required | Description |
|---|---|---|---|
| `MM_SERVER_LISTEN_PORT` | `6167` | No | Client/Widget API port |
| `MM_ADMIN_LISTEN_PORT` | `6168` | No | Admin API port (bind to 127.0.0.1 in production) |
| `MM_METRICS_PORT` | `9090` | No | Prometheus metrics port |
| `MM_SERVER_PUBLIC_URL` | (none) | No | Public-facing base URL (for webhook callbacks) |
| `MM_CORS_ORIGINS` | (none) | No | Comma-separated allowed CORS origins |
| `MM_WIDGET_DIR` | (none) | No | Path to built widget static files; served at `/_mm/widget/` |
| `MM_LOG_LEVEL` | `info` | No | Log level: `trace`, `debug`, `info`, `warn`, `error` |

### Auth and Security

| Variable | Default | Required | Description |
|---|---|---|---|
| `MM_JWT_SIGNING_KEY` | (none) | **Yes** | JWT signing key (>= 32 bytes). Supports `_FROM_FILE`. |
| `MM_ADMIN_TOKEN` | (none) | **Yes** | Bearer token for Admin API. Supports `_FROM_FILE`. |
| `MM_SETTINGS_ENCRYPTION_KEY` | (none) | No | 32-byte key (64 hex characters, e.g. `openssl rand -hex 32`) that encrypts secret settings saved from the dashboard. Without it, secret settings stay in `.env`. |
| `MM_SETTINGS_SAFE_MODE` | (none) | No | Break-glass: `1` makes mm-core ignore every stored dashboard setting and run from file + `.env` alone. |

### Matrix Integration

| Variable | Default | Required | Description |
|---|---|---|---|
| `MM_MATRIX_HOMESERVER_URL` | `http://localhost:8008` | **Yes** | Homeserver URL (use container name in Docker Compose) |
| `MM_MATRIX_SERVER_NAME` | (none) | **Yes** | Matrix server name (e.g., `example.com`) |
| `MM_MATRIX_AS_TOKEN` | (none) | **Yes** | Appservice token (must match `mm_appservice.yaml`). Supports `_FROM_FILE`. |
| `MM_MATRIX_HS_TOKEN` | (none) | **Yes** | Homeserver token (must match `mm_appservice.yaml`). Supports `_FROM_FILE`. |
| `MM_MATRIX_BOT_LOCALPART` | `mmbot` | No | Bot user localpart |

### Reports and mail

| Variable | Default | Required | Description |
|---|---|---|---|
| `MM_REPORTS_NOTIFY_ACCOUNTS` | (none) | No | Matrix accounts told about new reports, comma-separated. Dashboard setting `reports.notify_accounts`. |
| `MM_REPORTS_NOTIFY_EMAILS` | (none) | No | Email addresses told about new reports, comma-separated. Dashboard setting `reports.notify_emails`. |
| `MM_EMAIL_SMTP_URL` | (none) | No | Mail server, e.g. `smtps://user:password@mail.example.org`. Dashboard setting `email.smtp_url`. Supports `_FROM_FILE`. |
| `MM_EMAIL_FROM` | (none) | No | Sender of these mails. Dashboard setting `email.from`. |

These only seed the dashboard's settings at the first start. What is sent, and how to try it: `docs/moderation/reports.md`.

### Sign-up

| Variable | Default | Required | Description |
|---|---|---|---|
| `MM_SIGNUP_RATE_LIMIT_PER_IP_PER_HOUR` | `5` | No | New accounts per IP address and hour. Dashboard setting `matrix.signup_rate_limit_per_ip_per_hour`. |
| `MM_SIGNUP_TOS_CURRENT_VERSION` | `v1` | No | Version of your terms that a new person accepts. Use letters, digits and `.` `_` `~` `-` only. Dashboard setting `matrix.signup_tos_current_version`. |
| `MM_SIGNUP_TERMS_URL` | (none) | No | Public `http(s)` URL of your terms of service. Dashboard setting `matrix.signup_terms_url`. |
| `MM_SIGNUP_PRIVACY_URL` | (none) | No | Public `http(s)` URL of your privacy policy. Dashboard setting `matrix.signup_privacy_url`. |

These only seed Operator Console → Settings → Security at the first start. After that, change
them there; a change applies at once.

Apps read the version and the links from `GET /mm/v1/register/terms`, without a login:

```json
{
  "tos_version": "v1",
  "policies": {
    "terms_of_service": {
      "version": "v1",
      "en": { "name": "Terms of Service", "url": "https://example.org/terms.html" }
    }
  }
}
```

`policies` has the form of `m.login.terms` in the Matrix specification. It holds only the
documents you gave a link for, and is empty (`{}`) without any. `POST /mm/v1/register` accepts
only the current `tos_version`, and stores it with the new account. With a new version, an app
that still shows the old terms is refused and has to read them again.

> **Older apps know only `v1` and their own link.** Apps that do not read this route yet always
> send `v1`, so any other version refuses every sign-up from them. Keep `v1` while your users have
> such apps. They also ignore both links and show a fixed one of their own, so a new account with
> `v1` does not prove that the person saw your documents.

### SFU (LiveKit)

| Variable | Default | Required | Description |
|---|---|---|---|
| `MM_SFU_ADAPTER` | `livekit` | No | SFU backend (`livekit`) |
| `MM_SFU_LIVEKIT_URL` | (none) | **Yes** | LiveKit server WebSocket URL (e.g., `ws://livekit:7880`) |
| `MM_SFU_LIVEKIT_API_KEY` | (none) | **Yes** | LiveKit API key. Supports `_FROM_FILE`. |
| `MM_SFU_LIVEKIT_API_SECRET` | (none) | **Yes** | LiveKit API secret. Supports `_FROM_FILE`. |

### Database

| Variable | Default | Required | Description |
|---|---|---|---|
| `MM_DATABASE_URL` | `sqlite://data/matrixmedia.db?mode=rwc` | No | SQLite or PostgreSQL connection string |

### Storage

| Variable | Default | Required | Description |
|---|---|---|---|
| `MM_STORAGE_BACKEND` | `local` | No | Storage backend: `local` or `s3` |
| `MM_STORAGE_LOCAL_PATH` | `./data/media` | No | Local filesystem path (when backend=local). Tier badge images live here, so it must persist; the compose template pins it to `/data/media` on the `mm-data` volume |
| `MM_STORAGE_S3_ENDPOINT` | (none) | If s3 | S3-compatible endpoint URL (e.g., `https://<account>.r2.cloudflarestorage.com`, or `http://localhost:9000` for the dev store) |
| `MM_STORAGE_S3_BUCKET` | (none) | If s3 | S3 bucket name |
| `MM_STORAGE_S3_REGION` | `us-east-1` | No | AWS region |
| `MM_STORAGE_S3_ACCESS_KEY` | (none) | If s3 | S3 access key. Supports `_FROM_FILE`. |
| `MM_STORAGE_S3_SECRET_KEY` | (none) | If s3 | S3 secret key. Supports `_FROM_FILE`. |
| `MM_STORAGE_S3_PATH_STYLE` | `false` | No | Use path-style addressing (required for most self-hosted stores — SeaweedFS, MinIO, Garage) |

Tier badge images are stored under `badges/` in this storage and served by mm-core at
`{server.public_url}/_mm/client/v1/media/badges/<name>`. A tier stores that absolute URL, so
after a `server.public_url` change creators must re-upload their badges.

With the `s3` backend, the access key also needs `s3:ListBucket` on the bucket. Without it, S3
answers 403 instead of 404 for a missing key, and every badge upload fails with 500.

**Taking a badge image down.** Delete `badges/<name>` from `MM_STORAGE_LOCAL_PATH` (or from the
S3 bucket); mm-core then answers 404 for it. mm-core logs every upload at `info` as
`badge image stored`, with the uploader's user id, the tier id, the object name and its size,
so the log names who uploaded an image. Clients may keep a cached copy: the image is served
as immutable.

### CDN

| Variable | Default | Required | Description |
|---|---|---|---|
| `MM_CDN_ENABLED` | `false` | No | Enable CDN signed-URL delivery |
| `MM_CDN_BASE_URL` | (none) | If enabled | CDN base URL (e.g., `https://cdn.example.com`) |
| `MM_CDN_SIGNING_KEY` | (none) | If enabled | HMAC key for URL signatures. Supports `_FROM_FILE`. |
| `MM_CDN_DEFAULT_TTL_SECS` | `3600` | No | Signed URL TTL in seconds |

### Video

| Variable | Default | Required | Description |
|---|---|---|---|
| `MM_VIDEO_MAX_BITRATE` | `2500000` | No | Max video bitrate in bps (2.5 Mbps = 720p) |
| `MM_VIDEO_MAX_WIDTH` | `1280` | No | Max video width in pixels |
| `MM_VIDEO_MAX_HEIGHT` | `720` | No | Max video height in pixels |
| `MM_VIDEO_MAX_FRAME_RATE` | `30` | No | Max frame rate |
| `MM_VIDEO_SIMULCAST_ENABLED` | `true` | No | Enable simulcast (multiple quality layers) |

### Recording

| Variable | Default | Required | Description |
|---|---|---|---|
| `MM_RECORDING_ENABLED` | `false` | No | Enable recording pipeline |
| `MM_RECORDING_AUTO_RECORD` | `false` | No | Auto-record all streams |
| `MM_RECORDING_FORMAT` | `mp4` | No | Output format: `mp4` or `ogg` |
| `MM_RECORDING_RETENTION_DAYS` | `90` | No | Retention period (0 = forever) |
| `MM_RECORDING_UPLOAD_TO_MATRIX` | `false` | No | Upload recordings as MXC URIs |
| `MM_RECORDING_MAX_DURATION_SECS` | `7200` | No | Not enforced (nothing reads it). The broadcast cap below bounds recordings |
| `MM_STREAMING_MAX_BROADCAST_SECS` | `43200` | No | End a broadcast this many seconds after it started, live or not, and finalise its recording (default 12 hours; 0 = no limit) |

### E2EE

| Variable | Default | Required | Description |
|---|---|---|---|
| `MM_E2EE_ENABLED` | `false` | No | Enable E2EE support |
| `MM_E2EE_REQUIRED` | `false` | No | Require E2EE for all streams |
| `MM_E2EE_KEY_ROTATION_INTERVAL_SECS` | `3600` | No | Key rotation interval |
| `MM_E2EE_ALGORITHM` | `aes-gcm-256` | No | Encryption algorithm |

### Federation

| Variable | Default | Required | Description |
|---|---|---|---|
| `MM_FEDERATION_ENABLED` | `false` | No | Enable cross-server federation |
| `MM_FEDERATION_ALLOW_LIST` | (none) | No | Comma-separated allowlist of server names |
| `MM_FEDERATION_DENY_LIST` | (none) | No | Comma-separated denylist of server names |
| `MM_FEDERATION_VALIDATION_TIMEOUT_SECS` | `10` | No | OpenID validation timeout |
| `MM_FEDERATION_VALIDATION_CACHE_TTL_SECS` | `300` | No | Validation result cache TTL |

### Monetization

| Variable | Default | Required | Description |
|---|---|---|---|
| `MM_MONETIZATION_ENABLED` | `false` | No | Master toggle for all monetization features |
| `MM_MONETIZATION_DONATIONS_ENABLED` | `false` | No | Enable donation/tip flow |
| `MM_MONETIZATION_PLATFORM_FEE_PCT` | `0.0` | No | Optional platform fee on tips and subscriptions (0.0 = none, creators keep everything; 0.10 = 10%) |
| `MM_CREATOR_TERMS_URL` | (none) | No | Public URL of your creator terms; linked from Creator Studio and the payout-setup return page, hidden when unset. Dashboard setting `monetization.creator_terms_url` (applies at once). |
| `MM_SUBSCRIBER_TERMS_URL` | (none) | No | Public URL of your subscriber terms; linked from Creator Studio and the subscription checkout return pages, hidden when unset. Dashboard setting `monetization.subscriber_terms_url` (applies at once). |
| `MM_POSTGRES_URL` | (none) | If monetization | PostgreSQL connection URL. Supports `_FROM_FILE`. |
| `MM_POSTGRES_PASSWORD` | (none) | If monetization | PostgreSQL password (used by docker-compose) |
| `MM_STRIPE_SECRET_KEY` | (none) | If monetization | Stripe secret API key. Supports `_FROM_FILE`. |
| `MM_STRIPE_PUBLISHABLE_KEY` | (none) | If monetization | Stripe publishable key. Supports `_FROM_FILE`. |
| `MM_STRIPE_WEBHOOK_SECRET` | (none) | If monetization | Signing secret of the webhook endpoint for your own Stripe account (`/_mm/webhooks/stripe`). Supports `_FROM_FILE`. |
| `MM_STRIPE_CONNECT_WEBHOOK_SECRET` | (none) | If monetization uses Stripe and demo mode is off | Signing secret (at least 32 characters) of the Connect webhook endpoint (`/_mm/webhooks/stripe/connect`), which receives events from creators' connected accounts. mm-core refuses to start without it. Supports `_FROM_FILE`. |
| `MM_STRIPE_CONNECT_MODE` | `direct` | No | How a creator who connects Stripe is set up: `direct` (a Standard account of the creator's own; every payment is made on that account and the operator never holds the money) or `destination` (older: an Express account, payments pass through your Stripe account first). Dashboard setting `monetization.stripe_connect_mode`; it applies at once, and is read only when a creator connects, so creators already connected keep their mode. |

Except for `MM_POSTGRES_URL`, `MM_POSTGRES_PASSWORD` and `MM_STRIPE_PUBLISHABLE_KEY`, these
only seed Operator Console → Settings → Monetization at the first start (the two Stripe
secrets only when `MM_SETTINGS_ENCRYPTION_KEY` is set; the same goes for the Connect secret). After that, change them there.

---

## 4. Enabling Monetization

Monetization adds donations, subscriptions, content gating, and creator payouts to MatrixMedia. It requires PostgreSQL (for monetization tables) and Stripe Connect (for payments).

### Step 1: Verify PostgreSQL is running

PostgreSQL is included in the Docker Compose stack. Confirm it is healthy:

```bash
docker compose -f infra/docker/docker-compose.yml ps postgres
```

You should see `healthy` status. The container creates a `matrixmedia` database automatically.

### Step 2: Get Stripe API keys

See [Section 5: Stripe Setup](#5-stripe-setup) for detailed instructions. You need four values:

- `sk_test_...` -- Secret key
- `pk_test_...` -- Publishable key
- `whsec_...` -- Signing secret of the webhook endpoint for your own account
- `whsec_...` -- Signing secret of the Connect webhook endpoint (required unless demo mode is on)

### Step 3: Set the monetization values

Where they go depends on whether mm-core has started before.

**mm-core has already started once** (the usual case, since `.env.example` ships with
monetization off): the database owns these settings, and editing `.env` changes nothing.
Open Operator Console → System → **Settings** → **Monetization** and:

1. turn on `monetization.enabled` and `monetization.donations_enabled`;
2. optionally set `monetization.platform_fee_pct` (default 0.0 = no fee; 0.10 = 10%);
3. for `monetization.stripe_secret_key`, `monetization.webhook_signing_secret` and
   `monetization.connect_webhook_signing_secret`, press **Replace** and enter the
   `sk_test_...` key and the two `whsec_...` secrets;
4. press **Save**.

The Stripe secrets are dashboard settings only when `MM_SETTINGS_ENCRYPTION_KEY` is
set (see [Section 3](#3-configuration-reference)). Without it they are read-only in the
dashboard: set `MM_STRIPE_SECRET_KEY`, `MM_STRIPE_WEBHOOK_SECRET` and
`MM_STRIPE_CONNECT_WEBHOOK_SECRET` in `infra/docker/.env`
instead. `MM_POSTGRES_URL` and `MM_STRIPE_PUBLISHABLE_KEY` always stay in `.env`.

**Before mm-core's first start** (a new install): set them in `infra/docker/.env`. At the
first start mm-core copies them into its database; later changes go through the
dashboard as above.

```bash
# --- Monetization (enable) ---
MM_MONETIZATION_ENABLED=true
MM_MONETIZATION_DONATIONS_ENABLED=true

# PostgreSQL (required when monetization enabled)
MM_POSTGRES_URL=postgres://matrixmedia:mm_dev_password@postgres:5432/matrixmedia
MM_POSTGRES_PASSWORD=mm_dev_password  # Change in production

# Stripe Connect
MM_STRIPE_SECRET_KEY=sk_test_YOUR_KEY_HERE
MM_STRIPE_PUBLISHABLE_KEY=pk_test_YOUR_KEY_HERE
MM_STRIPE_WEBHOOK_SECRET=whsec_YOUR_SECRET_HERE
# Secret of the Connect endpoint (creators' own accounts), at least 32 characters
MM_STRIPE_CONNECT_WEBHOOK_SECRET=whsec_YOUR_CONNECT_SECRET_HERE
# direct (default): creators connect their own Standard accounts; destination: older mode
MM_STRIPE_CONNECT_MODE=direct

# Optional platform fee (default 0.0 = no fee; 0.10 = 10%)
MM_MONETIZATION_PLATFORM_FEE_PCT=0.0
```

### Step 4: Restart mm-core

After a dashboard change, press **Apply & restart** on the Settings page.
`monetization.enabled` and the Stripe keys take effect only after that restart; the fee
and donations apply on **Save**.

After a `.env` change (first start, or Stripe keys without `MM_SETTINGS_ENCRYPTION_KEY`),
recreate mm-core so it reads the new file (`restart` does not re-read `.env`):

```bash
docker compose -f infra/docker/docker-compose.yml up -d mm-core
```

### Step 5: Verify monetization is active

Check the health endpoint:

```bash
curl -s http://localhost:6168/_mm/admin/v1/health | python3 -m json.tool
```

When monetization is enabled, the health response should include a `postgres` component:

```json
{
  "status": "ok",
  "components": {
    "database": "ok",
    "sfu": "ok",
    "homeserver": "ok",
    "postgres": "ok"
  }
}
```

### Monetization validation rules

The dashboard refuses to save a combination that breaks these rules. mm-core also
checks them at startup and refuses to start when the `.env` values it runs from (at the
first start, or in safe mode) break them:

- `MM_MONETIZATION_ENABLED=true` but `MM_POSTGRES_URL` is empty
- `MM_MONETIZATION_ENABLED=true` but `MM_STRIPE_SECRET_KEY` is empty
- `MM_MONETIZATION_ENABLED=true` but `MM_STRIPE_WEBHOOK_SECRET` is empty
- `MM_MONETIZATION_ENABLED=true` with a Stripe key, demo mode off, but
  `MM_STRIPE_CONNECT_WEBHOOK_SECRET` is empty or shorter than 32 characters
- `MM_STRIPE_CONNECT_MODE` is neither `direct` nor `destination`
- `MM_MONETIZATION_PLATFORM_FEE_PCT` is outside range 0.0-0.50
- `min_donation_cents` < 100 (minimum $1.00)
- `max_donation_cents` < `min_donation_cents`

---

## 5. Stripe Setup

### Step 1: Create a Stripe account

1. Go to [https://dashboard.stripe.com/register](https://dashboard.stripe.com/register)
2. Create an account (no business verification needed for test mode)
3. Enable **Stripe Connect** in Settings > Connect settings

### Step 2: Get API keys (test mode first)

1. Go to [https://dashboard.stripe.com/test/apikeys](https://dashboard.stripe.com/test/apikeys)
2. Copy the **Publishable key** (`pk_test_...`) into `MM_STRIPE_PUBLISHABLE_KEY` in `.env`
3. Copy the **Secret key** (`sk_test_...`) into `monetization.stripe_secret_key` in the
   dashboard (Settings → Monetization → **Replace**), or into `MM_STRIPE_SECRET_KEY` before
   mm-core's first start or when `MM_SETTINGS_ENCRYPTION_KEY` is not set
   (see [Section 4, Step 3](#step-3-set-the-monetization-values))

### Step 3: Set up the webhook endpoints

MatrixMedia needs two Stripe webhook endpoints, one for your own account and one for
the creators' connected accounts. Each has its own signing secret. Create both through
the Stripe API with `api_version=2023-10-16`: that is the event version the server's
Stripe library parses, and an endpoint on a newer default version delivers events it
cannot read.

```bash
# Your own account: subscriptions and payments on the operator's account
curl https://api.stripe.com/v1/webhook_endpoints -u "$STRIPE_SECRET_KEY:" \
  -d url=https://your-domain.com/_mm/webhooks/stripe \
  -d api_version=2023-10-16 \
  -d "enabled_events[]"=checkout.session.completed \
  -d "enabled_events[]"=customer.subscription.updated \
  -d "enabled_events[]"=customer.subscription.deleted \
  -d "enabled_events[]"=invoice.paid \
  -d "enabled_events[]"=invoice.payment_failed \
  -d "enabled_events[]"=charge.refunded \
  -d "enabled_events[]"=charge.dispute.created \
  -d "enabled_events[]"=account.updated

# Creators' connected accounts: the same events, plus the deauthorization
curl https://api.stripe.com/v1/webhook_endpoints -u "$STRIPE_SECRET_KEY:" \
  -d url=https://your-domain.com/_mm/webhooks/stripe/connect \
  -d connect=true \
  -d api_version=2023-10-16 \
  -d "enabled_events[]"=checkout.session.completed \
  -d "enabled_events[]"=customer.subscription.updated \
  -d "enabled_events[]"=customer.subscription.deleted \
  -d "enabled_events[]"=invoice.paid \
  -d "enabled_events[]"=invoice.payment_failed \
  -d "enabled_events[]"=charge.refunded \
  -d "enabled_events[]"=charge.dispute.created \
  -d "enabled_events[]"=account.updated \
  -d "enabled_events[]"=account.application.deauthorized
```

Replace `your-domain.com` with your public URL. Each response carries the endpoint's
`secret` (`whsec_...`). Put the first into `monetization.webhook_signing_secret`
(or `MM_STRIPE_WEBHOOK_SECRET`) and the second into
`monetization.connect_webhook_signing_secret` (or `MM_STRIPE_CONNECT_WEBHOOK_SECRET`),
as in Step 2. mm-core does not start with Stripe on and the Connect secret missing
(demo mode excepted). The endpoint for your own account is used by creators in
`destination` mode and for any object on your account; with the default `direct` mode,
creators' payments arrive on the Connect endpoint.

### Step 4: Test with the Stripe CLI (optional but recommended)

For local development without a public URL, use the Stripe CLI to forward events
(run it twice, once per endpoint, to test the Connect one with `--forward-connect-to`):

```bash
# Install Stripe CLI
brew install stripe/stripe-cli/stripe   # macOS
# or: https://stripe.com/docs/stripe-cli#install

# Login
stripe login

# Forward events to local mm-core
stripe listen --forward-to http://localhost:6167/_mm/webhooks/stripe \
  --forward-connect-to http://localhost:6167/_mm/webhooks/stripe/connect
```

The CLI prints one webhook signing secret (`whsec_...`) for the session. Use it for both
`monetization.webhook_signing_secret` and `monetization.connect_webhook_signing_secret`
during local testing (the Connect one must be at least 32 characters).

### Step 5: Going to production

When ready for real payments:

1. Complete Stripe account verification (business details, bank account)
2. Create **new** live-mode webhook endpoints (both, as in Step 3, with
   `api_version=2023-10-16`) and copy their signing secrets (`whsec_...`)
3. In Operator Console → System → **Settings** → **Monetization**:
   - **Replace** `monetization.stripe_secret_key` with the `sk_live_...` key;
   - **Replace** `monetization.webhook_signing_secret` and
     `monetization.connect_webhook_signing_secret` with the live endpoints' `whsec_...` secrets;
   - optionally set `monetization.platform_fee_pct` (default 0.0 = no fee, up to 0.50);
   - press **Save**, then **Apply & restart**.

   Do not do this in `.env`: once mm-core has stored the keys, new values there are
   ignored, and mm-core would keep sending customers to test-mode Checkout. Only when
   `MM_SETTINGS_ENCRYPTION_KEY` is not set do the two keys stay in `.env`: change
   `MM_STRIPE_SECRET_KEY`, `MM_STRIPE_WEBHOOK_SECRET` and `MM_STRIPE_CONNECT_WEBHOOK_SECRET` there and recreate mm-core
   (`docker compose -f infra/docker/docker-compose.yml up -d mm-core`).
4. Set `MM_STRIPE_PUBLISHABLE_KEY=pk_live_...` in `.env` (it is not a dashboard setting)

### Stripe Connect flow overview

1. Creator presses **Connect Stripe** in Creator Studio
2. mm-core creates a Stripe account for the creator in the mode set by
   `MM_STRIPE_CONNECT_MODE` (`direct`: a Standard account the creator owns; `destination`:
   an Express account) and returns an onboarding link. A creator who already has an account
   gets a fresh link for it; a creator can also connect a replacement account, which takes
   over when Stripe enables its charges.
3. Creator completes Stripe onboarding (identity verification, bank account)
4. Stripe sends `account.updated` to mm-core (the Connect endpoint in `direct` mode)
5. Viewers can now donate/subscribe to the creator
6. In `direct` mode, tips and subscriptions are Checkout Sessions on the creator's own
   Stripe account: the creator is the seller, pays Stripe's fees, and handles refunds,
   disputes and tax; the operator never holds the money. An optional platform fee
   (`MM_MONETIZATION_PLATFORM_FEE_PCT`, default 0) is added only when it is above zero.
   In `destination` mode, charges are made on your Stripe account and passed on to the
   creator; you then take the seller's role, and the terms in `docs/legal` must be adapted.
7. Stripe pays creators out directly
8. A creator who revokes access at Stripe is marked disconnected; their subscribers get a
   message and keep access to the end of the period they paid for.

A creator's mode is fixed when they connect. Changing `MM_STRIPE_CONNECT_MODE` affects only
creators who connect afterwards; every payment keeps using the account stored with it.

**Lightning tips** go straight from the viewer's wallet to the creator's own Lightning
Address (LNURL-pay). There is no operator wallet: a creator without a Lightning Address
cannot receive Lightning tips or paywall payments, and the server answers 412
`MM_CREATOR_NOT_ONBOARDED`.

Tips are chosen in dollars and paid in sats. How many sats a dollar is comes from the
dashboard setting `monetization.lightning_sats_per_usd` (applies at once):

- **Empty** (the default): mm-core finds it out. It asks the public price page of
  [mempool.space](https://mempool.space), whose price is the middle of several exchanges, at most
  every 10 minutes and only while somebody opens a tip. The page sees your server's address and
  nothing about users, creators or tips. If it does not answer, the last price is used until it is
  two hours old; after that apps offer the card only (`MM_RATE_UNAVAILABLE`). The server needs
  outgoing HTTPS to `mempool.space`, without a proxy.
- **A number** (10 to 100,000, for example `2000`): always this one, and nobody is asked. Keep it
  up to date yourself.

Apps that do not send the sats they have shown (`amount_sats`) are still charged 1,500 sats for a
dollar, whatever the rate is, because that is the number those apps show.

The invoice comes from the creator's own wallet. If it does not ask for exactly the sats that
mm-core asked the wallet for, there is no tip, and the server answers 402 `MM_PAYMENT_FAILED`.

---

## 6. Helm / Kubernetes Deployment

For production Kubernetes deployments, MatrixMedia ships a Helm chart at `infra/helm/matrixmedia/`.

### Prerequisites

- Kubernetes 1.26+
- Helm 3.14+
- External PostgreSQL (for monetization, or use a PostgreSQL operator)
- External LiveKit deployment
- Ingress controller (nginx-ingress, Traefik, etc.)

### Install

```bash
helm install matrixmedia ./infra/helm/matrixmedia \
  --set config.database.url="$MM_DATABASE_URL" \
  --set config.matrix.homeserverUrl=http://synapse:8008 \
  --set config.matrix.serverName=example.org \
  --set config.sfu.livekit.url=wss://livekit.example.com \
  --set secrets.jwtSigningKey="$(openssl rand -base64 32)" \
  --set secrets.adminToken="$(openssl rand -base64 32)" \
  --set secrets.matrixAsToken=your-as-token \
  --set secrets.matrixHsToken=your-hs-token \
  --set secrets.sfuApiKey=your-livekit-key \
  --set secrets.sfuApiSecret=your-livekit-secret \
  --set ingress.enabled=true \
  --set ingress.hosts[0].host=mm.example.com
```

`MM_DATABASE_URL` holds your own PostgreSQL address, for example
`postgres://mm:<password>@postgresql:5432/matrixmedia`. The default in the chart is only
an example. The chart stores this value in a Kubernetes Secret.

Use only images from `ghcr.io/matrixmedia-project`. An account named `matrixmedia` also
exists; it is not run by this project and its owner is not known.

### Enable monetization in Helm

The `config.monetization.*` values are install-time seeds, like `.env` on Docker Compose:
mm-core copies them into its database at its first start and ignores them after that. So
set them on `helm install`, before mm-core has ever started, by adding these flags to the
command in [Install](#install):

```bash
  --set config.monetization.enabled=true \
  --set config.monetization.donationsEnabled=true \
  --set config.monetization.platformFeePct=0.0 \
  --set secrets.postgresUrl="$MM_POSTGRES_URL" \
  --set secrets.stripeSecretKey="$STRIPE_SECRET_KEY" \
  --set secrets.stripePublishableKey="$STRIPE_PUBLISHABLE_KEY" \
  --set secrets.stripeWebhookSecret="$STRIPE_WEBHOOK_SECRET" \
  --set secrets.stripeConnectWebhookSecret="$STRIPE_CONNECT_WEBHOOK_SECRET" \
  --set config.monetization.stripeConnectMode=direct
```

(The variables hold your values; keep them out of shell history and version control.)

**On a release that is already running**, a `helm upgrade --set config.monetization.*`
only rolls the Deployment: monetization stays as it was. Turn it on in Operator Console →
System → **Settings** → **Monetization** instead: turn on `monetization.enabled` and
`monetization.donations_enabled`, set `monetization.platform_fee_pct`, press **Save**, then
**Apply & restart** (see [deploy/docs/settings.md](../deploy/docs/settings.md)).

`secrets.postgresUrl` and `secrets.stripePublishableKey` stay chart-managed. The Stripe
secret key and the two webhook signing secrets stay chart-managed too unless mm-core is given
`MM_SETTINGS_ENCRYPTION_KEY`; with it, they are seeds as well, and are replaced in
Settings → Monetization after the first start (**Replace**, **Save**, **Apply & restart**).

### Verify the deployment

```bash
kubectl get pods -l app.kubernetes.io/name=matrixmedia
kubectl logs -l app.kubernetes.io/name=matrixmedia --tail=50
helm test matrixmedia
```

### Key Helm values

See `infra/helm/matrixmedia/values.yaml` for the full reference. Notable settings:

| Value | Default | Description |
|---|---|---|
| `config.server.listenPort` | `6167` | Client API port |
| `config.server.adminPort` | `6168` | Admin API port |
| `config.server.metricsPort` | `9090` | Prometheus metrics port |
| `config.database.type` | `postgres` | `postgres` recommended for Kubernetes |
| `config.monetization.enabled` | `false` | Seed for `monetization.enabled` (first start only; then Settings → Monetization) |
| `ingress.enabled` | `false` | Create Ingress resource |
| `ingress.paths` | the public routes | Paths for each host without `paths` of its own |
| `autoscaling.enabled` | `false` | HPA autoscaling |
| `resources.requests.cpu` | `100m` | CPU request |
| `resources.requests.memory` | `128Mi` | Memory request |
| `resources.limits.cpu` | `1` | CPU limit |
| `resources.limits.memory` | `512Mi` | Memory limit |
| `podDisruptionBudget.enabled` | `true` | PDB with minAvailable=1 |

### TLS with cert-manager

```yaml
# In your values override:
ingress:
  enabled: true
  className: nginx
  annotations:
    cert-manager.io/cluster-issuer: letsencrypt-prod
    nginx.ingress.kubernetes.io/proxy-body-size: "100m"
  hosts:
    - host: mm.example.com
  tls:
    - secretName: mm-tls
      hosts:
        - mm.example.com
```

The Ingress publishes the paths in `ingress.paths` and no others, because mm-core also serves
internal routes on the same port. If your own values file still sets `path: /` for a host,
remove its `paths`, and the host gets the list.

### Upgrade

```bash
helm upgrade matrixmedia ./infra/helm/matrixmedia --reset-then-reuse-values
```

`--reset-then-reuse-values` (Helm 3.14 or later) takes the new chart's defaults and keeps
the values you set yourself. Do not use `--reuse-values`: it also keeps the old chart's
defaults, so an install from chart 0.1.0 would keep its wrong image name and health
checks. With an older Helm, pass your own values file with `-f` instead.

---

## 7. Backups

MatrixMedia ships backup and restore scripts for PostgreSQL at `scripts/pg-backup.sh` and `scripts/pg-restore.sh`.

### Manual backup

```bash
# Direct connection (pg_dump must be installed locally)
PGPASSWORD=your_password bash scripts/pg-backup.sh

# Via Docker container (no local pg_dump needed)
DOCKER_CONTAINER=matrixmedia-postgres-1 PGPASSWORD=your_password bash scripts/pg-backup.sh

# Custom settings
PG_HOST=db.prod.internal PG_PORT=5432 PG_USER=matrixmedia PG_DB=matrixmedia \
  BACKUP_DIR=/mnt/backups RETENTION_DAYS=60 PGPASSWORD=your_password \
  bash scripts/pg-backup.sh
```

Backups are written as compressed SQL dumps: `backups/matrixmedia_2026-04-09_120000.sql.gz`

### Environment variables

| Variable | Default | Description |
|---|---|---|
| `PG_HOST` | `localhost` | PostgreSQL host |
| `PG_PORT` | `5432` | PostgreSQL port |
| `PG_USER` | `matrixmedia` | PostgreSQL user |
| `PG_DB` | `matrixmedia` | PostgreSQL database |
| `BACKUP_DIR` | `./backups` | Directory to store backups |
| `RETENTION_DAYS` | `30` | Auto-delete backups older than N days (0 = keep forever) |
| `DOCKER_CONTAINER` | (none) | If set, exec `pg_dump` inside this Docker container |
| `PGPASSWORD` | (none) | PostgreSQL password (standard libpq variable) |

### Automated backups (cron)

Add to crontab for nightly backups at 02:00 UTC:

```bash
# crontab -e
0 2 * * * PGPASSWORD=your_password BACKUP_DIR=/mnt/backups /path/to/matrixmedia/scripts/pg-backup.sh >> /var/log/mm-backup.log 2>&1
```

For Docker-based deployments:

```bash
0 2 * * * DOCKER_CONTAINER=matrixmedia-postgres-1 BACKUP_DIR=/mnt/backups /path/to/matrixmedia/scripts/pg-backup.sh >> /var/log/mm-backup.log 2>&1
```

### Restore

```bash
# Stop mm-core first to avoid conflicts
docker compose -f infra/docker/docker-compose.yml stop mm-core

# Restore (interactive confirmation prompt)
PGPASSWORD=your_password bash scripts/pg-restore.sh backups/matrixmedia_2026-04-09_120000.sql.gz

# Via Docker container
DOCKER_CONTAINER=matrixmedia-postgres-1 bash scripts/pg-restore.sh backups/matrixmedia_2026-04-09_120000.sql.gz

# Restart mm-core
docker compose -f infra/docker/docker-compose.yml start mm-core
```

### What the scripts verify

- Backup file exists and is non-empty (size > 0 bytes)
- gzip integrity check (`gzip -t`)
- Clean exit codes: 0 on success, 1 on any failure
- All output to stdout/stderr (Docker-friendly logging)

For full disaster recovery procedures, see [disaster-recovery.md](disaster-recovery.md).

---

## 8. Troubleshooting

### mm-core won't start

**Symptom:** Container exits immediately or logs show config errors.

**Check the logs:**

```bash
docker compose -f infra/docker/docker-compose.yml logs mm-core --tail=50
```

**Common causes:**

| Error message | Cause | Fix |
|---|---|---|
| `MM_POSTGRES_URL required when monetization enabled` | Monetization enabled but no PG URL | Set `MM_POSTGRES_URL` or disable monetization |
| `MM_STRIPE_SECRET_KEY required when monetization enabled` | Missing Stripe key | Set `MM_STRIPE_SECRET_KEY` |
| `MM_STRIPE_WEBHOOK_SECRET required when monetization enabled` | Missing webhook secret | Set `MM_STRIPE_WEBHOOK_SECRET` |
| `MM_STRIPE_CONNECT_WEBHOOK_SECRET required when monetization uses Stripe` | Missing Connect webhook secret | Create the Connect endpoint (Section 5, Step 3) and set `MM_STRIPE_CONNECT_WEBHOOK_SECRET`; it is required in both connect modes |
| `platform_fee_pct must be 0.0-0.50` | Fee out of range | Set `MM_MONETIZATION_PLATFORM_FEE_PCT` between 0.0 and 0.50 |
| `min_donation_cents must be >= 100` | Donation minimum below $1.00 | Use default (100) or set >= 100 |

mm-core checks these on the values it starts from: `.env` at its first start, or in safe
mode (`MM_SETTINGS_SAFE_MODE=1`, or automatic when a stored value is invalid). Otherwise
these settings live in Operator Console → System → **Settings**, which refuses to save a
combination that breaks them; see [deploy/docs/settings.md](../deploy/docs/settings.md).

### Health endpoint reports unhealthy components

```bash
curl -s http://localhost:6168/_mm/admin/v1/health | python3 -m json.tool
```

| Component | Status | Fix |
|---|---|---|
| `database: error` | SQLite file missing or PG unreachable | Check `MM_DATABASE_URL` and file permissions |
| `sfu: error` | LiveKit unreachable | Check `MM_SFU_LIVEKIT_URL`, verify LiveKit is running |
| `homeserver: error` | Synapse unreachable | Check `MM_MATRIX_HOMESERVER_URL`, verify Synapse is healthy |
| `postgres: error` | PostgreSQL unreachable | Check `MM_POSTGRES_URL`, verify PG container is healthy |

### PostgreSQL connection fails

```bash
# Check PG container is running and healthy
docker compose -f infra/docker/docker-compose.yml ps postgres

# Test connectivity from the mm-core container network
docker compose -f infra/docker/docker-compose.yml exec postgres pg_isready -U matrixmedia
```

**Common causes:**
- Wrong hostname: use `postgres` (container name) when both services are in the same Compose network
- Wrong password: `MM_POSTGRES_PASSWORD` in `.env` must match the PG container's `POSTGRES_PASSWORD`
- PG not ready yet: mm-core started before PG finished initialization. Restart mm-core.

### Stripe webhooks not received

**Symptoms:** Donations complete in Stripe but mm-core does not record them.

**Diagnosis:**

```bash
# Check mm-core logs for webhook events
docker compose -f infra/docker/docker-compose.yml logs mm-core | grep -i webhook
```

**Common causes:**

| Problem | Fix |
|---|---|
| Webhook URL unreachable from internet | Use Stripe CLI for local dev, or ensure public URL is correct |
| Signing secret mismatch | Copy the endpoint's signing secret from the Stripe Dashboard into Operator Console → System → **Settings** → Monetization → `monetization.webhook_signing_secret` → **Replace**, then **Save** and **Apply & restart**. Editing `MM_STRIPE_WEBHOOK_SECRET` in `.env` does not change it: `.env` only seeds the first start and is the fallback for safe mode (`MM_SETTINGS_SAFE_MODE=1`, or automatic when a stored value is invalid) and for a stored secret that cannot be decrypted. Only without `MM_SETTINGS_ENCRYPTION_KEY` is the secret set in `.env` (recreate mm-core after the change) |
| Wrong events selected | Ensure `checkout.session.completed` and `account.updated` are selected |
| HTTPS required | Stripe requires HTTPS for live mode webhooks; use a reverse proxy with TLS |

### Appservice not registered with Synapse

**Symptoms:** Bot does not respond, streams cannot be created from Matrix rooms.

**Diagnosis:**

```bash
# Check Synapse logs for appservice errors
docker compose -f infra/docker/docker-compose.yml logs synapse | grep -i appservice
```

**Fix:** Verify `app_service_config_files` is set in Synapse `homeserver.yaml` and that the tokens match between `mm_appservice.yaml` and `MM_MATRIX_AS_TOKEN` / `MM_MATRIX_HS_TOKEN`.

### Port conflicts

Check if any required ports are already in use:

```bash
lsof -i :6167 -i :6168 -i :7880 -i :8008 -i :9090 -i :5432
```

Stop the conflicting service or remap ports in `docker-compose.yml`.

### LiveKit connection failures

```bash
# Verify LiveKit is healthy
curl -sf http://localhost:7880 && echo "OK" || echo "UNREACHABLE"

# Check LiveKit logs
docker compose -f infra/docker/docker-compose.yml logs livekit --tail=30

# Verify API key/secret match between LiveKit config and mm-core
# LiveKit config: infra/docker/livekit.yaml (keys section)
# mm-core config: MM_SFU_LIVEKIT_API_KEY and MM_SFU_LIVEKIT_API_SECRET in .env
```

### Verbose logging

Enable debug logging for detailed diagnostics:

```bash
# In .env
MM_LOG_LEVEL=debug
```

Then restart:

```bash
docker compose -f infra/docker/docker-compose.yml restart mm-core
```

---

## Appendix: Production Checklist

Before going live, verify:

- [ ] All `MM_*` secrets are unique, randomly generated, and not the dev defaults
- [ ] `MM_MATRIX_AS_TOKEN` / `MM_MATRIX_HS_TOKEN` match between `.env` and `mm_appservice.yaml`
- [ ] Admin API port (6168) is **not** exposed to the public internet
- [ ] TLS is terminated at the reverse proxy for all public endpoints
- [ ] Stripe is in **live mode** (not test mode) with completed account verification
- [ ] `monetization.webhook_signing_secret` and `monetization.connect_webhook_signing_secret` (Settings → Monetization) are from the **live mode** webhook endpoints, both created with `api_version=2023-10-16`
- [ ] PostgreSQL password is strong and not the default `mm_dev_password`
- [ ] Backups are configured for PostgreSQL and SQLite data
- [ ] Prometheus metrics endpoint (9090) is scraped by your monitoring stack
- [ ] coturn `--external-ip` is set to your public IP for non-LAN deployments
- [ ] LiveKit API key/secret are production values (not `devkey`/`devsecret`)
- [ ] `monetization.platform_fee_pct` (Settings → Monetization) is 0.0 (the default) unless you chose a fee
