# Webhooks (Class E): STUB

> **STUB. Not part of the normative contract in v1.0.** MatrixMedia has no
> outbound webhooks today: no endpoint registration, no dispatcher, no
> delivery log. This page exists so links to it keep working. Its normative
> content arrives with **Phase 6a** (outbound webhooks), in a v1.x release of
> this pack. Do not build against anything below.

Part of `plugin-contract v1.0` ([README](README.md)).

## What exists today

- Inbound webhooks only: payment providers call the server under
  `/_mm/webhooks/` (Stripe, Lightning). Those are not a plugin surface.
- A creator's own analytics over REST
  (`/_mm/client/v1/creator/me/analytics/rooms…`, `crates/mm-api/src/analytics.rs`;
  not yet in the OpenAPI YAML), which needs the creator's login. A plugin key
  cannot call it: `analytics.read` keys can be minted but authenticate nothing
  yet ([keys.md](keys.md#scopes)).
- Matrix events a bot can read ([events.md](events.md)). For "tell me when a
  stream starts or ends" today, a bot in the room watching
  `dev.matrixmedia.stream` is the supported way.

## The intended design (Phase 6a, DRAFT, not normative)

This summarises the design direction so plugin authors can plan. Names,
headers and kinds may change before Phase 6a ships; the shipped version of
this page is the contract.

- **Kinds** (planned): `stream.started`, `stream.ended`,
  `donation.completed`, `subscription.created`, `subscription.renewed`,
  `subscription.cancelled`, `subscription.gift`, `follow.created`,
  `raid.started`, `clip.created`, `job.completed`.
- **Signature** (planned): each delivery is an HTTPS `POST` signed with
  HMAC-SHA256 over the timestamp and the raw body, carried as
  `X-MM-Signature: t=<unix>,v1=<hex HMAC-SHA256(secret, t + "." + body)>`,
  with `X-MM-Event: <kind>` and `X-MM-Delivery: <uuid>`. Receivers verify
  the signature against the endpoint's signing secret (shown once, stored
  hash-only like every key) and reject old timestamps.
- **Delivery** (planned): 2xx within 10 s counts as delivered; retries back
  off for up to 24 h; an endpoint that keeps failing is disabled; consumers
  deduplicate on the delivery id. Endpoints must be HTTPS and must not
  resolve to private or loopback addresses.

No payload body is defined yet. Phase 6a publishes the envelope and every
kind's fields as JSON Schemas; until then there is nothing to parse.
