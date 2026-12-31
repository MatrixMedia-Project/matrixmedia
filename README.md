[![Rust](https://img.shields.io/badge/rust-1.94.1%2B-orange?logo=rust)](https://www.rust-lang.org/)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue)](LICENSE)
[![Tests](https://img.shields.io/badge/tests-137%20passing-brightgreen)]()
[![Docker Image](https://img.shields.io/badge/docker-130%20MB-2496ED?logo=docker)](infra/docker/Dockerfile)
[![Matrix](https://img.shields.io/badge/matrix-%23matrixmedia-000?logo=matrix)](https://matrix.to/#/#matrixmediaproject:matrix.org)

# MatrixMedia

**Independent media streaming service for the Matrix ecosystem.**

<!-- TODO: Replace with actual screenshot of the widget in an Element Web room -->

Live audio, video, and screen sharing in any Matrix room -- with VoD recordings, E2EE, federation, and creator monetization. One command sets up a complete Matrix server with it. No protocol changes required.

---

## Features

**Streaming**
- Live audio, video, and screen sharing via WebRTC (LiveKit SFU)
- In-room widget for Element Web/Desktop, standalone web viewer for all other clients
- No chat commands: run streams from the MatrixMedia app or Creator Studio
- MatrixRTC compatible -- Element Call users see streams as joinable calls
- Host reconnect -- resume an interrupted broadcast (app crash / network drop)
  instead of orphaning it; the room timeline shows one tile per broadcast by
  any host, sourced from mm-core's authoritative stream list (see [ADR-0009](docs/adr/0009-stream-timeline-source-of-truth.md))

**Recording and VoD**
- Recording, started by the host, with MP4 copies
- S3-compatible storage (AWS S3, Cloudflare R2, MinIO)
- CDN delivery for scaled audiences

**Security**
- End-to-end encryption via Insertable Streams / SFrame
- Matrix OpenID authentication -- no separate accounts
- JWT with algorithm pinning, short-lived SFU tokens (60s)
- Rate limiting, circuit breakers, CORS lockdown

**Federation**
- Cross-server streaming with federated OpenID verification
- `.well-known` discovery and configurable trust lists
- Works across Synapse, Dendrite, and compatible homeservers

**Monetization**
- Stripe Connect donations with live overlay (no platform fee by default; an operator may set one)
- Tiered subscriptions with content gating: full lifecycle (failed-renewal
  grace, proration, resume, refund/chargeback revocation), receipts and a
  daily Stripe reconcile report. Purchases are web-checkout only, on every
  platform. Terms: [creator](docs/legal/creator-terms.md) ·
  [subscriber](docs/legal/subscriber-terms.md) (drafts, pending legal review)
- Discovery feeds and trending

**Platform**
- iOS SDK (Swift), Android SDK (Kotlin), Flutter SDK (Dart)
- React admin dashboard (8 pages) and standalone web viewer
- Helm chart for Kubernetes, Grafana dashboards, Prometheus alerts
- 130 MB Docker image, single Rust binary

---

## Try it in one command

The whole stack (Synapse, Postgres, LiveKit, mm-core, mm-switch, dashboard, viewer, demo payments) in one container, built from the `development` branch:

```bash
docker run -d --name matrixmedia \
  -p 8008:8008 -p 7881:7881 -p 7882:7882/udp -p 50100:50100/udp \
  -e MM_PUBLIC_HOST=127.0.0.1 \
  -v matrixmedia-data:/data \
  ghcr.io/matrixmedia-project/matrixmedia-allinone:dev
```

When `docker ps` shows it `healthy`, run `docker exec matrixmedia mm-allinone credentials` for the admin login and open <http://127.0.0.1:8008/>. For trying only, not production. Phones on your network, settings and an AI-agent recipe: [Try MatrixMedia in one command](docs/try-it-docker.md).

---

## Install on your own server

One command installs everything on a fresh Ubuntu/Debian server (x86-64, 4 GB RAM, public IPv4): Synapse, LiveKit, mm-core, mm-switch, the dashboard and viewer, Element Call, HTTPS and the `mmctl` tool for backups and upgrades.

```bash
# Guided setup: checks the server, asks a few questions, then installs and shows progress:
sudo bash -c "$(curl -fsSL https://raw.githubusercontent.com/MatrixMedia-Project/matrixmedia/main/deploy/install.sh)"

# Or with no questions. Try it (no domain needed; self-signed certificate, throwaway identity):
curl -fsSL https://raw.githubusercontent.com/MatrixMedia-Project/matrixmedia/main/deploy/install.sh | sudo bash -s -- --no-domain --non-interactive

# Your domain (point <domain>, matrix.<domain> and call.<domain> at the server first):
curl -fsSL https://raw.githubusercontent.com/MatrixMedia-Project/matrixmedia/main/deploy/install.sh | sudo bash -s -- --domain <domain> --email you@example.com
```

> **Release 0.13.0:** on a server of your own, chat and calls work, but nobody can go live yet. The apps in the stores stream only on the project's own server, and OBS is refused.

- **Step by step, no AI needed:** [Install MatrixMedia on your own server](docs/install.md). It covers the requirements, firewall ports, DNS, how to read the installer before running it, signing in, backups, upgrades and troubleshooting.
- **For AI agents:** [docs/install-agent.md](docs/install-agent.md) has the same install as exact commands, with expected output and a failure table.

---

## Develop locally

For contributors working on the code, not for running a server. To run a server, use the installer above.

```bash
# 1. Clone the repository
git clone https://github.com/MatrixMedia-Project/matrixmedia.git && cd matrixmedia

# 2. Copy the example environment file
cp infra/docker/.env.example infra/docker/.env

# 3. Start all services (MatrixMedia + Synapse + LiveKit + coturn)
cd infra/docker && docker compose up -d

# 4. Verify everything is healthy
curl http://localhost:6167/_mm/admin/v1/health

# 5. Go live from the MatrixMedia app, or point an encoder (OBS, over WHIP) at the
#    server with the stream key from Creator Studio.
```

The health endpoint returns component status for the database, homeserver, and SFU. See the [Quickstart Guide](docs/quickstart.md) for detailed setup instructions including TURN configuration and widget registration.

---

## Architecture

MatrixMedia runs as a **single-process Rust monolith** beside a Matrix homeserver, which the installer sets up with it. (There is no installer for a homeserver you already run: see [Install on your own server](docs/install.md#before-you-start).) It communicates with the homeserver via the CS API and Appservice API, delegates real-time media transport to a pluggable SFU (LiveKit by default), and stores metadata in SQLite (default) or PostgreSQL.

```
Matrix Client  -->  MatrixMedia API (:6167)  -->  LiveKit SFU
     |                      |                         |
     v                      v                         v
  Homeserver            SQLite/PG               WebRTC Media
  (OpenID auth)         (state + metadata)      (audio/video)
```

### Crates

| Crate | Purpose |
|---|---|
| `mm-server` | Binary entrypoint, CLI (`serve`, `migrate`), graceful shutdown |
| `mm-core` | Domain types, config, auth, E2EE, media storage trait, federation |
| `mm-api` | HTTP handlers (axum), middleware (CORS, rate limiting) |
| `mm-matrix` | Appservice, bot commands, Matrix event types, homeserver client |
| `mm-sfu` | `SfuAdapter` trait + LiveKit implementation, circuit breaker |
| `mm-db` | Database trait, SQLite + PostgreSQL, embedded migrations |

### Web Packages

| Package | Technology | Purpose |
|---|---|---|
| `mm-widget` | SolidJS | In-room streaming widget for Element Web |
| `mm-dashboard` | React | Admin dashboard (health, streams, config, recordings) |
| `mm-viewer` | React | Standalone web viewer with shareable links |

### Mobile SDKs

| SDK | Language | Distribution |
|---|---|---|
| iOS | Swift | Swift Package Manager |
| Android | Kotlin | Maven Central |
| Flutter | Dart | pub.dev |

### API Surface

30 endpoints across three APIs:

- **Client API** (`:6167`): 13 endpoints -- auth, streams, participants, recordings
- **Widget API** (`:6167`): 4 endpoints -- in-room stream control
- **Admin API** (`:6168`, localhost-only): 9 endpoints -- health, stats, config, force-stop
- **Other**: `.well-known`, appservice, Prometheus metrics, widget static files

---

## Documentation

| Document | Description |
|---|---|
| [Install on Your Own Server](docs/install.md) | Step-by-step server install with the one-command installer |
| [Install: for AI Agents](docs/install-agent.md) | The same install as exact, checkable steps for an AI agent |
| [Try It in One Command](docs/try-it-docker.md) | The all-in-one trial container (development branch) |
| [Development Setup](docs/quickstart.md) | Building and running mm-core from source |
| [Operations Runbook](docs/operations-runbook.md) | Day-to-day operations, backup, restore |
| [Security Audit](docs/security-audit.md) | Threat model, JWT security, E2EE design |
| [Federation Architecture](docs/federation-architecture.md) | Cross-server streaming design |
| [E2EE Security](docs/e2ee-security.md) | End-to-end encryption implementation |
| [SDK Publishing](docs/sdk-publishing.md) | iOS, Android, Flutter SDK distribution |
| [Upgrade Guide](docs/upgrade-guide.md) | Version migration instructions |
| [Troubleshooting](docs/troubleshooting.md) | Common issues and solutions |
| [Known Limitations](docs/known-limitations.md) | Documented constraints and workarounds |

---

## Project Metrics

| Metric | Value |
|---|---|
| Rust source | ~11,800 lines across 36 files (6 crates) |
| TypeScript/TSX | ~7,000 lines (widget + dashboard + viewer) |
| Swift | ~2,400 lines (iOS SDK, 14 files) |
| Kotlin | ~2,800 lines (Android SDK, 17 files) |
| Dart | ~1,400 lines (Flutter SDK, 9 files) |
| **Total** | **~28,800 lines** hand-written source |
| Tests | 137 Rust + 13-step E2E + load test (50 concurrent viewers) |
| Docker image | 130 MB (multi-stage, non-root, debian:bookworm-slim) |
| API endpoints | 30 |

---

## Contributing

We welcome contributions. Please read [CONTRIBUTING.md](CONTRIBUTING.md) before submitting a pull request.

Key points:

- Run `cargo fmt` and `cargo clippy -D warnings` before committing
- All PRs require passing tests (`cargo test --all`)
- Contributions are accepted under the project's Apache-2.0 license

See [CONTRIBUTING.md](CONTRIBUTING.md) for build instructions, test procedures, code style, and the PR process.

---

## License

MatrixMedia is licensed under the **[Apache License 2.0](LICENSE)** -- free for open-source and commercial use, with a patent grant. See the [LICENSE](LICENSE) file for the full terms.
