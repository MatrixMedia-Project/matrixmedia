# Keys: the primary stream key and labelled scoped keys

Part of `plugin-contract v1.0` ([README](README.md)). Normative with this
page: the `/creator/me/ingest-key*`, `/creator/me/keys*` and
`/plugin-capabilities` paths in `contracts/api/mm_api_v1.yaml`. Written from:
`crates/mm-db/migrations/V061__ingest_keys.sql`,
`crates/mm-db/src/ingest_db.rs`, the key handlers in
`crates/mm-api/src/creator.rs`, migration V080 (`mm_creator_keys`) and
`crates/mm-db/src/creator_keys.rs`.

A plugin authenticates with a key the creator gives it, never with the
creator's Matrix login. A key is a bearer credential: whoever holds it can do
what its scope allows, for that creator, until it is rotated, revoked or
expires.

## Two kinds of key

| | Primary stream key | Labelled key |
| --- | --- | --- |
| Status | **Live** (V061) | **Available** from the server release that contains migration V080 (on `development` now, not yet in a tagged release) |
| Per creator | At most one | Up to 25 active |
| Shape | `mm_live_` + 64 lowercase hex | `mm_live_` + 64 lowercase hex when it carries `ingest.publish`, otherwise `mm_key_` + 64 lowercase hex |
| Grants | WHIP publish into its default room | Its scopes ([Scopes](#scopes)) |
| Name | None (the dashboard calls it the primary stream key) | A label the creator picks |
| Expiry | Never | Optional |
| Delete | No | No: revoked keys are retained and listed |

Revoking or rotating one key never touches any other key. That is the point
of labelled keys: revoke the bridge without rotating OBS.

## Rules for every key

- **Random and hash-only.** 32 random bytes as lowercase hex behind the
  prefix. The server stores only the SHA-256 hex of the full key plus its
  first 16 characters for masked display (`mm_live_0123abcd…`). There is no
  plaintext column.
- **Shown once.** The full key appears only in the response to the create or
  rotate call that minted it. Nobody can show it again: lost means rotate.
- **Next-connect semantics.** Rotation, revocation and expiry stop new
  connections at once. A broadcast that is already live keeps running until
  its encoder reconnects.
- **No oracle at the edge.** Every key failure (unknown, malformed, revoked,
  rotated away, expired, missing scope, no default room) is the same `401` at
  the WHIP edge ([ingest.md](ingest.md#errors)). A caller holding a dead key
  cannot learn why it is dead. Precise errors exist only on the owner routes
  below, which require the creator's own login.
- **Suspension.** A suspended creator cannot create or rotate keys (owner
  routes answer `401 MM_FORBIDDEN`; this server maps `MM_FORBIDDEN` to HTTP
  401) and cannot publish (`403` at the WHIP edge).
- **Never logged.** Not in logs, URLs or metric labels, by the server or by a
  plugin.
- **A leaked key.** Revoke it (or rotate it), then end the broadcast it may
  still be feeding, because revoking stops only new connections: as the host,
  `POST /_mm/client/v1/streams/{stream_id}/end` (the web SDK's `endStream`
  and the room widget's **End Stream** button make the same call). What a
  publisher sees when its broadcast is ended this way is not specified in
  v1.0 yet. A publisher must not publish again in a tight loop after its
  connection is closed.

Owner routes below are under `/_mm/client/v1`, require the creator's sign-in
(`Authorization: Bearer` with an MM session token or the creator's Matrix
access token; the server accepts both), and act on the caller's own keys
only. The `mm_jwt` security scheme in `contracts/api/mm_api_v1.yaml`
describes only the MM session token; that is narrower than the server and
will be corrected at its source. There is no user id in any path, so another
creator's keys are unreachable. Error bodies are `{error, message}` with
`MM_*` codes, plus `retry_after_ms` on a `429` (rate limited) only. A
missing `Authorization` header is `401 MM_FORBIDDEN`; a token that is not
valid is `401 MM_INVALID_TOKEN`.

## Primary stream key (live)

| Route | Answer |
| --- | --- |
| `GET /creator/me/ingest-key` | `200 IngestKeyView`: masked; `has_key: false` when none. Never the key or its hash |
| `POST /creator/me/ingest-key` `{default_room_id?}` | `201 IngestKeyReveal` with `key` once. `400` when an active key exists (rotate instead). Replaces a revoked key |
| `POST /creator/me/ingest-key/rotate` `{default_room_id?}` | `200 IngestKeyReveal` with the new `key` once. One atomic replace: the old key stops resolving at commit. Also re-activates a revoked key. `404` when the creator never had one |
| `POST /creator/me/ingest-key/revoke` | `200 {revoked: true}`, idempotent. `404` when the creator never had one |
| `PUT /creator/me/ingest-key/default-room` `{default_room_id \| null}` | `200 IngestKeyView`. `404` when there is no key |

A `default_room_id` must be a Matrix room id the creator has joined:
otherwise `400 MM_INVALID_REQUEST` (not a room id) or `401 MM_FORBIDDEN`
(not joined). A key with no default room cannot publish (`401` at the edge).

The primary key's routes, answers and resolve behaviour are the same on a
server with labelled keys. The server checks the primary key first.

## Labelled keys

Available from the server release that contains migration V080: on the
`development` branch now, not yet in a tagged release. A server without it
answers `404` on every route in this section, `plugin-capabilities`
included. When this section and `contracts/api/mm_api_v1.yaml` disagree, the
YAML wins.

### Scopes

| Scope | Grants |
| --- | --- |
| `ingest.publish` | WHIP publish ([ingest.md](ingest.md)), and ensuring a live broadcast in the key's own `default_room_id` |
| `analytics.read` | Nothing yet. It can be minted and listed, but **authenticates nothing** in v1.0. Delegated analytics access lands with the webhook and analytics phases |

A key holds one or more scopes. Any scope not in this table (for example
`webhooks.manage`, `overlay.read`, `jobs.submit`) is rejected as unknown
until a later v1.x adds it; adding a scope never changes existing keys.

### Routes

| Route | Answer |
| --- | --- |
| `GET /creator/me/keys` | `200 {keys: [CreatorKeyView]}`: every key, revoked and expired included, masked. An empty list, never `404`. Never a key or a hash |
| `POST /creator/me/keys` `{label, scopes, default_room_id?, expires_at?}` | `201 CreatorKeyReveal`: the view plus `key`, once |
| `POST /creator/me/keys/{id}/rotate` | `200 CreatorKeyReveal` with the new `key` once |
| `POST /creator/me/keys/{id}/revoke` | `200 {revoked: true}` |
| `GET /plugin-capabilities` | See [Capabilities](#capabilities) |

There is no `DELETE`. A revoked key stays in the list with state `revoked`.

`CreatorKeyView` fields: `id`, `label`, `masked_key`, `scopes`,
`default_room_id`, `plugin_id` (always `null` in v1.0; set only by a future
install flow), `created_at`, `last_used_at`, `expires_at`, `revoked`, and
`state`, one of `active`, `revoked` or `expired`. The server derives `state`;
it is never stored.

### Create

The server checks a create in this order and answers the first failure:

1. Creator suspended: `401 MM_FORBIDDEN`.
2. Shape, `400 MM_INVALID_REQUEST`:
   - `label` is empty or longer than 80 characters after trimming (labels need
     not be unique);
   - `scopes` is empty, or holds an unknown or repeated scope;
   - `expires_at` is not RFC 3339, or not later than now + 60 s (`null` or
     absent means no expiry);
   - the body has any other field, `plugin_id` included.
3. Room rule, `400 MM_INVALID_REQUEST`: a key with `ingest.publish` needs a
   `default_room_id`, and a key without it must not have one. The room must
   be one the creator has joined, checked exactly as for the primary key's
   default room (`400 MM_INVALID_REQUEST` or `401 MM_FORBIDDEN`).
4. Cap, `400 MM_INVALID_REQUEST`: the creator already has 25 active keys.
   Revoked and expired keys do not count.

### Rotate

Body: none, `{}`, or no `Content-Type` are all accepted; any field is `400`.

- Mints a new secret for the same key: same `id`, label, scopes and room.
  The old secret stops resolving at commit. `last_used_at` is cleared.
- Rotating a **revoked** key re-activates it, subject to the cap: `400` when
  the creator already has 25 active keys.
- Rotating an **expired** key is refused with `400 MM_INVALID_REQUEST`:
  create a new key instead.
- An id that is not one of the caller's keys: `404 MM_NOT_FOUND`, the same
  answer whether it never existed or belongs to someone else.
- Creator suspended: `401 MM_FORBIDDEN`.

### Revoke

Idempotent `200 {revoked: true}`; `404 MM_NOT_FOUND` for an id that is not
one of the caller's keys. Body rules as for rotate. Revoking a labelled key
never touches the primary key or the creator's other labelled keys, and
rotating or revoking the primary key never touches labelled keys.

### Expiry

When `expires_at` passes, the key stops resolving (the same `401` at the
edge), lists as `expired`, and stops counting against the cap. It is not
revoked, and it cannot be extended or rotated.

### At the WHIP edge

The server looks up the primary key first and a labelled key only when that
misses. A labelled key publishes only while it is active and holds
`ingest.publish`; its broadcast lands in its own `default_room_id`. A
labelled ingest key with the same default room as the primary key ensures the
same broadcast, so the two cannot publish at once (`409`,
[ingest.md](ingest.md#one-publisher-per-broadcast-409)). `last_used_at` is
stamped on the key that was used.

### Capabilities

`GET /_mm/client/v1/plugin-capabilities` requires a signed-in user's login,
any account (signed out: `401 MM_FORBIDDEN`). A plugin key does not authenticate there
in v1.0, and a plugin must not hold the creator's session, so the creator or
a setup step running with the creator's session reads it, once
([README](README.md#versioning)). For this pack version it answers:

```json
{
  "contract_version": "1.0",
  "classes": ["A", "C"],
  "scopes": ["ingest.publish", "analytics.read"],
  "event_kinds": ["dev.matrixmedia.stream", "dev.matrixmedia.donation",
                  "dev.matrixmedia.room_config"],
  "limits": { "max_keys": 25 }
}
```

`contract_version` always equals the version in [README.md](README.md).
`scopes` is the server's list of mintable scopes. A later v1.x may add
entries or fields; ignore what you don't know.

## Other credentials

The creator's OBS overlay token (`mm_overlay_…`,
`/creator/me/overlay-token`) and Matrix and MM session tokens are not plugin
keys and are outside this pack. A plugin never asks for them.

## Where this page follows later decisions over earlier design prose

- There is no delete route; revoked labelled keys are retained.
- `analytics.read` is mintable but inert in v1.0.
- Rotating a revoked labelled key re-activates it only within the cap, and
  rotating an expired key is refused.
- The plugin-visible answer to every key failure is the edge `401`. mm-core's
  internal `404 MM_NOT_FOUND` belongs to the switch-to-core seam, which
  plugins never call.
