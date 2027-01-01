# MatrixMedia POC Deployment Guide

Deploy MatrixMedia alongside an existing Matrix homeserver. No homeserver code changes required.

## Prerequisites

- A running Matrix homeserver (Synapse, Dendrite, or Conduit)
- Docker & Docker Compose
- A server with a public IP (or LAN for local testing)
- Ports: 6167 (API), 7890 (mm-switch), 50100-50300/udp (WebRTC media)
- PostgreSQL 14+ (can run in Docker)

## Architecture

```
┌─────────────────────────────────────────────────────────┐
│                      Your Server                         │
│                                                          │
│  ┌──────────┐    ┌──────────┐    ┌──────────────────┐   │
│  │  Synapse  │    │ mm-core  │    │    mm-switch     │   │
│  │  (yours)  │◄──►│  :6167   │◄──►│     :7890        │   │
│  │  :8008    │    │  Rust    │    │  Go/Pion WebRTC  │   │
│  └──────────┘    └────┬─────┘    └────────┬─────────┘   │
│                       │                    │              │
│                  ┌────┴─────┐         UDP :50100-50300   │
│                  │ Postgres │              │              │
│                  │  :5432   │         ┌────┴─────┐       │
│                  └──────────┘         │ Viewers  │       │
│                                       │ (WebRTC) │       │
│                                       └──────────┘       │
└─────────────────────────────────────────────────────────┘
```

**Data flow**: Host publishes camera/mic via WebRTC to mm-switch. Viewers connect to mm-switch via WebRTC. mm-core handles auth, API, stream lifecycle. Synapse handles Matrix login and room membership.

## Step 1: Create the Appservice Registration

Create `mm_appservice.yaml`:

```yaml
id: matrixmedia
url: "http://mm-core:6167"
as_token: "<generate-random-64-char-hex>"
hs_token: "<generate-random-64-char-hex>"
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

Generate tokens:
```bash
openssl rand -hex 32  # use output for as_token
openssl rand -hex 32  # use output for hs_token
```

## Step 2: Register the Appservice with Your Homeserver

**Synapse** — add to `homeserver.yaml`:
```yaml
app_service_config_files:
  - /path/to/mm_appservice.yaml
```

**Dendrite** — add to `dendrite.yaml`:
```yaml
app_service_api:
  config_files:
    - /path/to/mm_appservice.yaml
```

Restart your homeserver after adding the config.

## Step 3: Docker Compose

Create `docker-compose.yml`:

```yaml
services:
  # ---------- mm-core (API server) ----------
  mm-core:
    image: ghcr.io/matrixmedia-project/matrixmedia-mm-core:0.13.0
    ports:
      - "6167:6167"
    environment:
      # --- Database ---
      MM_DATABASE_URL: "postgresql://matrixmedia:${POSTGRES_PASSWORD}@postgres:5432/matrixmedia"
      MM_POSTGRES_URL: "postgresql://matrixmedia:${POSTGRES_PASSWORD}@postgres:5432/matrixmedia"

      # --- Matrix homeserver ---
      MM_MATRIX_HOMESERVER_URL: "http://your-synapse:8008"  # internal Docker network or LAN IP
      MM_MATRIX_SERVER_NAME: "your-domain.com"              # your Matrix server_name
      MM_MATRIX_AS_TOKEN: "${MM_AS_TOKEN}"
      MM_MATRIX_HS_TOKEN: "${MM_HS_TOKEN}"

      # --- Auth ---
      MM_JWT_SIGNING_KEY: "${MM_JWT_KEY}"
      MM_ADMIN_TOKEN: "${MM_ADMIN_TOKEN}"

      # --- mm-switch ---
      MM_SWITCH_URL: "http://mm-switch:7890"
      MM_SWITCH_AUTH_SECRET: "${MM_SWITCH_SECRET:?set MM_SWITCH_SECRET in .env}"

      # --- Features (POC: enable what you need) ---
      # First-start seeds only: after mm-core's first start, turn features on in
      # Operator Console → System → Settings (see "Enabling Features" below).
      MM_MONETIZATION_ENABLED: "false"
      MM_ADVERTISING_ENABLED: "false"
      MM_E2EE_ENABLED: "false"
      MM_RECORDING_ENABLED: "false"
      MM_FEDERATION_ENABLED: "false"

      # --- Logging ---
      MM_LOG_LEVEL: "info"
    volumes:
      - mm-data:/data
    depends_on:
      postgres:
        condition: service_healthy
    restart: unless-stopped

  # ---------- mm-switch (WebRTC media router) ----------
  mm-switch:
    image: ghcr.io/matrixmedia-project/matrixmedia-mm-switch:0.13.0
    ports:
      - "7890:7890"
      - "50100-50300:50100-50300/udp"
    environment:
      MM_SWITCH_LISTEN: ":7890"
      MM_SWITCH_PUBLIC_IP: "${PUBLIC_IP}"        # your server's public IP
      MM_SWITCH_UDP_START: "50100"
      MM_SWITCH_UDP_END: "50300"
      MM_SWITCH_STUN: "stun:stun.l.google.com:19302"
      MM_SWITCH_AUTH_SECRET: "${MM_SWITCH_SECRET:?set MM_SWITCH_SECRET in .env}"  # must match mm-core
      MM_SWITCH_PRIVATE_VIEWER_LIST: "true"        # the list of viewers needs a login
      MM_CORE_INTERNAL_URL: "http://mm-core:6167"  # asks mm-core whose stream key OBS sent
    restart: unless-stopped

  # ---------- PostgreSQL ----------
  postgres:
    image: postgres:16-bookworm
    environment:
      POSTGRES_DB: matrixmedia
      POSTGRES_USER: matrixmedia
      POSTGRES_PASSWORD: "${POSTGRES_PASSWORD}"
    volumes:
      - pgdata:/var/lib/postgresql/data
    healthcheck:
      test: ["CMD-SHELL", "pg_isready -U matrixmedia"]
      interval: 10s
      timeout: 5s
      retries: 3
    restart: unless-stopped

volumes:
  mm-data:
  pgdata:
```

## Step 4: Environment File

Create `.env` next to your `docker-compose.yml`:

```bash
# Generate all secrets
MM_AS_TOKEN=$(openssl rand -hex 32)        # must match mm_appservice.yaml
MM_HS_TOKEN=$(openssl rand -hex 32)        # must match mm_appservice.yaml
MM_JWT_KEY=$(openssl rand -hex 32)         # min 32 bytes
MM_ADMIN_TOKEN=$(openssl rand -hex 32)     # for admin API access
MM_SWITCH_SECRET=$(openssl rand -hex 32)   # shared between mm-core and mm-switch
POSTGRES_PASSWORD=$(openssl rand -hex 16)
PUBLIC_IP=203.0.113.1                      # your server's public IP
```

Save it:
```bash
cat > .env << 'EOF'
MM_AS_TOKEN=<paste>
MM_HS_TOKEN=<paste>
MM_JWT_KEY=<paste>
MM_ADMIN_TOKEN=<paste>
MM_SWITCH_SECRET=<paste>
POSTGRES_PASSWORD=<paste>
PUBLIC_IP=<your-public-ip>
EOF
```

## Step 5: Start

```bash
docker compose up -d
```

Verify:
```bash
# Check mm-core health (admin endpoint, requires token)
curl -H "Authorization: Bearer $MM_ADMIN_TOKEN" \
  http://localhost:6167/_mm/admin/v1/health

# Check mm-switch
curl http://localhost:7890/health

# Check system health (mm-core + mm-switch + DB)
curl -H "Authorization: Bearer $MM_ADMIN_TOKEN" \
  http://localhost:6167/_mm/admin/v1/system-health
```

## Step 6: Create a Test User and Stream

```bash
# 1. Register a user on your Matrix homeserver (if you don't have one)
#    Use Element, FluffyChat, or the Synapse admin API

# 2. Get an OpenID token (from any Matrix client SDK, or curl)
curl -X POST "http://your-synapse:8008/_matrix/client/v3/user/@alice:your-domain.com/openid/request_token" \
  -H "Authorization: Bearer <matrix-access-token>" \
  -H "Content-Type: application/json" -d '{}'
# Returns: { "access_token": "...", "token_type": "Bearer", "matrix_server_name": "...", "expires_in": 3600 }

# 3. Authenticate with mm-core
curl -X POST http://localhost:6167/_mm/client/v1/auth/token \
  -H "Content-Type: application/json" \
  -d '{"access_token": "<openid-token>", "token_type": "Bearer", "matrix_server_name": "your-domain.com", "expires_in": 3600}'
# Returns: { "mm_token": "...", "user_id": "@alice:your-domain.com" }

# 4. Create a stream
curl -X POST http://localhost:6167/_mm/client/v1/streams \
  -H "Authorization: Bearer <mm-token>" \
  -H "Content-Type: application/json" \
  -d '{"room_id": "!roomid:your-domain.com", "media_type": "video", "title": "My First Stream"}'
# Returns stream info with switch_url and switch_source_id
```

## Step 7: Connect a Client

### FluffyChat-MM (recommended for POC)

Build from source:
```bash
cd demo/fluffychat-mm

# Web
flutter build web --release
# Serve build/web/ behind your reverse proxy

# Android
flutter build apk --debug
adb install build/app/outputs/flutter-apk/app-debug.apk
```

Configure the MM server URL in the app's settings or via environment:
- The app connects to your Matrix homeserver for chat
- Stream features use the MM API at your `mm-core` URL

### Any Matrix Client + SDK

Use the Flutter SDK directly in your own app:
```dart
import 'package:matrixmedia_flutter/matrixmedia_flutter.dart';

final client = MMClient(serverUrl: 'https://your-server:6167');
await client.authenticate(openIdToken);

// Start streaming
final stream = await client.startStream(
  roomId: '!abc:your-domain.com',
  config: MMStreamConfig(mediaType: MMMediaType.video, title: 'Hello'),
);

// Join as viewer
final stream = await client.joinStream(roomId: '!abc:your-domain.com');
```

## Reverse Proxy (Production)

For production, put mm-core and mm-switch behind a reverse proxy with TLS.

Publish the paths below and not the whole port. mm-core also serves internal routes on it
(`/_mm/internal`, `/_mm/appservice`, `/_matrix/app`), which only your own services may reach.

**Nginx** example:
```nginx
# mm-core API: the public paths, one by one
location ~ ^/(_mm/client|_mm/fleet|mm/v1|_mm/federation/v1|_mm/webhooks|_mm/widget|_mm/admin|\.well-known/matrixmedia|\.well-known/matrix/matrixmedia)(/|$) {
    proxy_pass http://127.0.0.1:6167;
    proxy_set_header Host $host;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_set_header X-Forwarded-Proto $scheme;
}

# mm-switch API (signaling only — media goes direct UDP)
location /switch/ {
    proxy_pass http://127.0.0.1:7890/;
    proxy_set_header Host $host;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
}
```

**Traefik** example:
```yaml
http:
  routers:
    mm-core:
      rule: "PathPrefix(`/_mm/client`) || PathPrefix(`/_mm/fleet`) || PathPrefix(`/mm/v1`) || PathPrefix(`/_mm/federation/v1`) || PathPrefix(`/_mm/webhooks`) || PathPrefix(`/_mm/widget`) || PathPrefix(`/_mm/admin`) || PathPrefix(`/.well-known/matrixmedia`) || PathPrefix(`/.well-known/matrix/matrixmedia`)"
      service: mm-core
      tls:
        certResolver: letsencrypt
    mm-switch:
      rule: "PathPrefix(`/switch`)"
      service: mm-switch
      tls:
        certResolver: letsencrypt
  services:
    mm-core:
      loadBalancer:
        servers:
          - url: "http://mm-core:6167"
    mm-switch:
      loadBalancer:
        servers:
          - url: "http://mm-switch:7890"
```

## Firewall Rules

```bash
# mm-core's port 6167 gets no rule: the reverse proxy reaches it on this machine. A port that
# Docker publishes is open whatever ufw says, so in production publish it to this machine
# only, in the compose file: "127.0.0.1:6167:6167"

# mm-switch signaling (behind reverse proxy in production)
ufw allow 7890/tcp

# mm-switch WebRTC media (must be open directly — UDP, not proxied)
ufw allow 50100:50300/udp

# STUN/TURN (if running your own coturn)
ufw allow 3478/tcp
ufw allow 3478/udp
```

## Enabling Features

These features are settings in Operator Console → System → **Settings**. Turn one on
there and press **Save**; a feature marked *restart* also needs **Apply & restart**.
The env vars below only seed mm-core's first start: after that the dashboard value wins
and a changed env var is ignored, except in safe mode, where mm-core runs from file + env
(the break-glass `MM_SETTINGS_SAFE_MODE=1`, or automatic when a stored value is invalid).
See [deploy/docs/settings.md](../deploy/docs/settings.md).

| Feature | Setting (applies) | First-start seed | Dependencies |
|---|---|---|---|
| Monetization | `monetization.enabled` (restart) | `MM_MONETIZATION_ENABLED=true` | Stripe account (`monetization.stripe_secret_key`, etc.) |
| Donations | `monetization.donations_enabled` (Save) | `MM_MONETIZATION_DONATIONS_ENABLED=true` | Monetization enabled |
| Subscriptions | `monetization.subscriptions_enabled` (restart) | `MM_MONETIZATION_SUBSCRIPTIONS_ENABLED=true` | Monetization enabled |
| Selling to people with the app from Google Play | `monetization.google_play_payments` (Save); read [google-play-payments.md](google-play-payments.md) first | none | Subscriptions |
| "Tip" on the card of a running broadcast in the Feed of the apps | `monetization.feed_tips` (Save) | none | Donations |
| "Subscribe" on the card of a running broadcast in the Feed of the iPhone app | `monetization.feed_subscriptions` (Save) | none | Subscriptions |
| Lightning | none: a creator sets their own Lightning Address (tips and paywalls are paid wallet to wallet) | n/a | The creator's Lightning Address. The `monetization.lnbits_*` settings no longer drive creator payments |
| Advertising | `advertising.enabled` (restart) | `MM_ADVERTISING_ENABLED=true` | mm-switch running |
| Watching on a TV with Google Cast | `tv.enabled` and `tv.cast_app_id` (Save); read [watch-on-tv.md](watch-on-tv.md) first | none | A number of your own in Google's Cast console, and an app built with it |
| Recording | `recording.enabled` (Save) | `MM_RECORDING_ENABLED=true` | LiveKit with egress support |
| E2EE | `e2ee.enabled` (Save) | `MM_E2EE_ENABLED=true` | None |
| Federation | `federation.enabled` (Save) | `MM_FEDERATION_ENABLED=true` | Public domain, well-known config |

## Troubleshooting

**"Appservice not registered"**
- Check that `mm_appservice.yaml` path is correct in homeserver config
- Ensure `as_token` / `hs_token` match between the YAML and mm-core env vars
- Restart the homeserver after adding the appservice config

**No video on viewer**
- Check mm-switch is reachable from the viewer's browser/app
- Verify `PUBLIC_IP` is correct and UDP ports 50100-50300 are open
- Check browser console for ICE connection failures

**WebRTC fails behind NAT**
- Deploy a TURN server (coturn) and configure mm-switch STUN:
  ```
  MM_SWITCH_STUN=turn:your-server:3478
  ```
- Or use a public TURN service

**Health check fails**
```bash
# mm-core logs
docker compose logs mm-core

# mm-switch logs
docker compose logs mm-switch

# Database connection
docker compose exec postgres psql -U matrixmedia -c "SELECT 1"
```

## Cloud Deployment

MatrixMedia is cloud-native by design. Here's the component breakdown:

### Cloud Readiness

| Component | Stateless? | Scalable? | Cloud pattern |
|---|---|---|---|
| mm-core | Yes | Horizontal | Deployment / ECS Service / Cloud Run |
| PostgreSQL | N/A | Managed | RDS / Cloud SQL / Azure DB |
| mm-switch | No (in-memory) | Vertical (single node) | VM / EC2 / bare-metal with public IP |

**mm-core** is fully stateless — JWT auth, external PostgreSQL, no local state. Run as many replicas as you need behind a standard load balancer.

**mm-switch** is the constraint. WebRTC media servers are inherently stateful (viewer connections, RTP sessions, source switching state live in memory) and require direct UDP connectivity. This means:

- Cannot sit behind an L7 load balancer (ALB, Ingress) for media traffic
- Needs a public IP with open UDP ports
- Signaling API (HTTP on :7890) can be proxied; media (UDP :50100-50300) cannot

### Kubernetes

```yaml
# mm-core: standard Deployment, scale freely
apiVersion: apps/v1
kind: Deployment
metadata:
  name: mm-core
spec:
  replicas: 2
  template:
    spec:
      containers:
        - name: mm-core
          image: ghcr.io/matrixmedia-project/matrixmedia-mm-core:0.13.0
          ports:
            - containerPort: 6167
          envFrom:
            - secretRef:
                name: mm-core-secrets
          readinessProbe:
            httpGet:
              path: /readyz        # answers without a login, once the database does
              port: 6167
---
# mm-core Service: ClusterIP behind Ingress
apiVersion: v1
kind: Service
metadata:
  name: mm-core
spec:
  selector:
    app: mm-core
  ports:
    - port: 6167
---
# mm-switch: single pod, hostNetwork for UDP
apiVersion: apps/v1
kind: Deployment
metadata:
  name: mm-switch
spec:
  replicas: 1  # single instance (stateful)
  template:
    spec:
      hostNetwork: true  # required for UDP media
      containers:
        - name: mm-switch
          image: ghcr.io/matrixmedia-project/matrixmedia-mm-switch:0.13.0
          env:
            - name: MM_SWITCH_PUBLIC_IP
              valueFrom:
                fieldRef:
                  fieldPath: status.hostIP
            - name: MM_SWITCH_AUTH_SECRET     # the same key that mm-core reads from this Secret
              valueFrom:
                secretKeyRef:
                  name: mm-core-secrets
                  key: MM_SWITCH_AUTH_SECRET
            - name: MM_SWITCH_PRIVATE_VIEWER_LIST   # the list of viewers needs a login
              value: "true"
            - name: MM_SWITCH_UDP_START
              value: "50100"
            - name: MM_SWITCH_UDP_END
              value: "50300"
          ports:
            - containerPort: 7890
              protocol: TCP
            # UDP ports handled by hostNetwork
```

Key points for Kubernetes:
- Put `MM_SWITCH_AUTH_SECRET` (`openssl rand -hex 32`) into the Secret `mm-core-secrets`. Both services need the same value: mm-switch is reachable on the node's network and must know which requests come from mm-core
- mm-switch uses `hostNetwork: true` — the pod binds directly to the node's network
- OBS and other encoders need mm-switch to ask mm-core whose stream key they send. Set `MM_CORE_INTERNAL_URL` on mm-switch to an address of mm-core that the node can reach, and the same secret value as `MM_ALERT_WEBHOOK_TOKEN` on mm-core and `MM_CORE_INTERNAL_TOKEN` on mm-switch: with `hostNetwork` the question may come from a public address, which mm-core refuses without a token
- Schedule mm-switch on a node with a known public IP (use `nodeSelector` or `nodeAffinity`)
- mm-core goes behind a standard Ingress / Gateway
- Use managed PostgreSQL (not in-cluster) for production

### AWS

```
                    ┌─────────────┐
                    │     ALB     │ ← TLS termination
                    │ (HTTP only) │
                    └──────┬──────┘
                           │
              ┌────────────┼────────────┐
              │            │            │
         ┌────┴────┐  ┌───┴────┐  ┌───┴────┐
         │mm-core  │  │mm-core │  │mm-core │  ← ECS / Fargate
         │ :6167   │  │ :6167  │  │ :6167  │
         └─────────┘  └────────┘  └────────┘
                           │
                      ┌────┴────┐
                      │  RDS    │  ← PostgreSQL
                      │(Aurora) │
                      └─────────┘

         ┌─────────────────────────┐
         │      EC2 Instance       │  ← Dedicated, public IP
         │   mm-switch :7890       │
         │   UDP :50100-50300      │  ← Security Group allows UDP
         │   Elastic IP attached   │
         └─────────────────────────┘
```

- **mm-core**: ECS Fargate or EC2 Auto Scaling Group behind ALB
- **mm-switch**: Dedicated EC2 instance with Elastic IP. Security group opens TCP 7890 + UDP 50100-50300
- **PostgreSQL**: RDS (or Aurora PostgreSQL)
- **Secrets**: AWS Secrets Manager → `MM_JWT_SIGNING_KEY_FROM_FILE` pattern

### GCP

- **mm-core**: Cloud Run (fully managed, auto-scaling)
- **mm-switch**: Compute Engine VM with static external IP, firewall rule for UDP range
- **PostgreSQL**: Cloud SQL

### Scaling mm-switch (Future)

Currently mm-switch is single-instance. For 100+ concurrent viewers, the roadmap includes:

1. **Vertical**: Larger VM, wider UDP port range (50100-51000 = 900 ports ≈ 450 viewers)
2. **Horizontal (Phase 15)**: Multiple mm-switch instances with:
   - Consistent hashing: route viewers to the instance that holds their source
   - Source replication: replicate RTP streams between instances
   - Redis coordination: shared viewer/source registry
   - DNS-based or NLB UDP routing

Each mm-switch instance can handle ~200-500 concurrent viewers on a 4-core VM (RTP forwarding is cheap — no transcoding).

## POC Limitations

This POC setup is suitable for demos and small-scale testing (< 50 viewers). For production:

- Add TLS termination (reverse proxy with Let's Encrypt)
- Add TURN server for reliable NAT traversal
- Add mm-switch authentication (HMAC tokens — Phase 12)
- Add Prometheus monitoring (`MM_METRICS_PORT=9090`)
- Consider LiveKit for recording (egress support)
- Review firewall and network security
