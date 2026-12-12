# Plugin contract v1.0: reference

Every route and event a plugin uses, with examples and error tables. This
page is a hand-written companion to the contract pack in
[`contracts/plugin/v1/`](../../contracts/plugin/v1/README.md), which is
normative: if the two disagree, the pack wins (and please open an issue).
The machine-readable API description is
[`contracts/api/mm_api_v1.yaml`](../../contracts/api/mm_api_v1.yaml).

Requires a MatrixMedia server with plugin contract v1.0: the server release
that contains migration V080 (on `development` now, not yet in a tagged
release).

## Conventions

- Examples use the server `https://matrix.example.org`. Client routes live
  under `/_mm/client/v1`.
- Client routes take `Authorization: Bearer <token>`, where the token is a
  MatrixMedia session token (see
  [viewer-overlay.md](viewer-overlay.md#3-get-a-session-token)) or the
  account's Matrix access token. In v1.0, labelled keys do not authenticate
  client routes; only the WHIP endpoint accepts them.
- Errors share one envelope. The `error` code is the contract; the `message`
  is for people and may change. `retry_after_ms` appears only on rate-limit
  answers.

  ```json
  {"error": "MM_INVALID_REQUEST", "message": "a short explanation for people"}
  ```

- `MM_FORBIDDEN` is answered with HTTP **401**, not 403 (a long-standing
  quirk kept for compatibility). Branch on the `error` code.
- Never call `/_mm/internal/*`. Those routes connect MatrixMedia's own
  services and are not part of the plugin contract.

## Capabilities

`GET /_mm/client/v1/plugin-capabilities`. A signed-in user's login is
required (any account); a plugin key does not work here, and a plugin must not hold the creator's
session. So the creator, or a setup step running with the creator's session
(for example the one that mints the plugin's key), checks it once, before
the plugin is set up. An ingest bridge that holds only its key cannot check
it; at runtime, a `404` from the WHIP endpoint is its only signal that the
server or the URL is wrong.

```sh
curl -sS -H "Authorization: Bearer $MATRIX_TOKEN" \
  https://matrix.example.org/_mm/client/v1/plugin-capabilities
```

```json
{
  "contract_version": "1.0",
  "classes": ["A", "C"],
  "scopes": ["ingest.publish", "analytics.read"],
  "event_kinds": ["dev.matrixmedia.stream", "dev.matrixmedia.donation", "dev.matrixmedia.room_config"],
  "limits": {"max_keys": 25}
}
```

| Field | Meaning |
| --- | --- |
| `contract_version` | Plugin contract version. Refuse to set the plugin up if the major part is not the one it was built for. |
| `classes` | Plugin classes with a server-side contract: `A` ingest, `C` Matrix bots. The `<mm-stream>` embed (class B) needs no entry; `B` is listed once plugin overlays ship. |
| `scopes` | Scopes a labelled key can be minted with. |
| `event_kinds` | Matrix event types the contract documents. |
| `limits.max_keys` | Most active labelled keys per account. |

| Status | `error` | When |
| --- | --- | --- |
| 401 | `MM_FORBIDDEN` or `MM_INVALID_TOKEN` | No token, or the token is not valid. |
| 404 | | The server predates plugin contract v1.0. |

## Labelled keys

A labelled key is a separate, revocable key for one tool. Normative:
[`contracts/plugin/v1/keys.md`](../../contracts/plugin/v1/keys.md). The
creator manages keys in the dashboard (**My Profile → Defaults → Labelled
keys**) or with these routes:

| Route | Does |
| --- | --- |
| `GET /_mm/client/v1/creator/me/keys` | List your keys (masked). |
| `POST /_mm/client/v1/creator/me/keys` | Create a key. The response holds the full key, once. |
| `POST /_mm/client/v1/creator/me/keys/{id}/rotate` | Replace a key's secret. The response holds the new key, once. |
| `POST /_mm/client/v1/creator/me/keys/{id}/revoke` | Disable a key. It stays listed; rotating it makes it active again. |

There is no delete: a revoked key stays in the list with state `revoked`.
Every route acts only on the caller's own keys.

### Scopes and key shapes

| Scope | Lets the key | Key looks like |
| --- | --- | --- |
| `ingest.publish` | Publish over WHIP into the key's room (`default_room_id`, required). | `mm_live_` + 64 lowercase hex |
| `analytics.read` | Nothing yet. Mintable now; it starts authenticating when the analytics and webhook features ship. | `mm_key_` + 64 lowercase hex |

The server stores only a SHA-256 hash of each key. The full key appears in
exactly one response (create or rotate) and never again; the list shows a
masked prefix such as `mm_live_1a2b3c4d…`.

### The key object

```json
{
  "id": "0b6f6f0e-6a53-4f1c-9a43-2d7c1f0e8b11",
  "label": "OBS bridge",
  "masked_key": "mm_live_1a2b3c4d…",
  "scopes": ["ingest.publish"],
  "default_room_id": "!AbCdEf123:example.org",
  "plugin_id": null,
  "created_at": "2026-12-11T20:15:02.123456+00:00",
  "last_used_at": null,
  "expires_at": null,
  "revoked": false,
  "state": "active"
}
```

| Field | Meaning |
| --- | --- |
| `id` | Key id (UUID), used in rotate and revoke paths. |
| `label` | Your name for the key. Not unique. |
| `masked_key` | First 16 characters and `…`. |
| `scopes` | Granted scopes. |
| `default_room_id` | Room an ingest key publishes into; `null` for other keys. |
| `plugin_id` | Always `null` in v1.0 (reserved for installed plugins). |
| `last_used_at` | Last successful publish with this key, or `null`. |
| `expires_at` | Expiry, or `null` for none. |
| `state` | `active`, `revoked` or `expired`. |

### List

```sh
curl -sS -H "Authorization: Bearer $MATRIX_TOKEN" \
  https://matrix.example.org/_mm/client/v1/creator/me/keys
```

`200 {"keys": [ <key object>, ... ]}`. An empty list when you have none.

### Create

```sh
curl -sS -X POST https://matrix.example.org/_mm/client/v1/creator/me/keys \
  -H "Authorization: Bearer $MATRIX_TOKEN" -H "Content-Type: application/json" \
  -d '{"label": "OBS bridge", "scopes": ["ingest.publish"], "default_room_id": "!AbCdEf123:example.org"}'
```

| Field | Rule |
| --- | --- |
| `label` | Required. 1 to 80 characters after trimming. |
| `scopes` | Required. One or more known scopes, no duplicates. |
| `default_room_id` | Required with `ingest.publish`: a room ID you have joined. Must be absent or `null` otherwise. |
| `expires_at` | Optional. RFC 3339 time at least 60 seconds in the future. |

Any other field (for example `plugin_id`) is rejected. Success is `201` with
the key object plus `"key"`, the full key:

```json
{"id": "0b6f6f0e-…", "label": "OBS bridge", "masked_key": "mm_live_1a2b3c4d…", "…": "…",
 "state": "active", "key": "mm_live_<64 hex characters>"}
```

The checks run in this order, so the first failing one decides the answer:
suspended account, field rules, the ingest room, the 25-key limit.

### Rotate

```sh
curl -sS -X POST -H "Authorization: Bearer $MATRIX_TOKEN" \
  https://matrix.example.org/_mm/client/v1/creator/me/keys/0b6f6f0e-6a53-4f1c-9a43-2d7c1f0e8b11/rotate
```

No body, or `{}`. `200` with the key object plus the new `"key"`, once. The
old secret stops working for new connections at once; a broadcast that is
already live keeps running until it reconnects. `last_used_at` is cleared.
Rotating a revoked key makes it active again, subject to the 25-key limit.
An expired key cannot be rotated: create a new one.

### Revoke

```sh
curl -sS -X POST -H "Authorization: Bearer $MATRIX_TOKEN" \
  https://matrix.example.org/_mm/client/v1/creator/me/keys/0b6f6f0e-6a53-4f1c-9a43-2d7c1f0e8b11/revoke
```

No body, or `{}`. `200 {"revoked": true}`, also when the key was already
revoked. A live broadcast keeps running until it reconnects. Revoking a
labelled key never affects the primary stream key or your other keys. If the
key leaked, also end its broadcast as the host with
`POST /_mm/client/v1/streams/{stream_id}/end`
([keys.md](../../contracts/plugin/v1/keys.md#rules-for-every-key)).

### Errors

| Status | `error` | When |
| --- | --- | --- |
| 400 | `MM_INVALID_REQUEST` | A field breaks a rule above; an unknown field; a room on a non-ingest key; 25 active keys already (create, or rotate of a revoked key); rotate of an expired key; a body on rotate or revoke with any field. |
| 401 | `MM_FORBIDDEN` | The account is suspended (create, rotate); or, for `ingest.publish`, you have not joined `default_room_id`, or the server cannot check room membership. |
| 401 | `MM_FORBIDDEN` or `MM_INVALID_TOKEN` | No token, or the token is not valid. |
| 404 | `MM_NOT_FOUND` | No key with that `id` among yours. A key that does not exist and someone else's key get the same answer. |
| 500 | `MM_INTERNAL` | Server error; retry later. |

## Primary stream key

Each creator also has one primary stream key, the one the dashboard's
**Stream key (encoder ingest)** card shows and most OBS setups use. It
predates labelled keys and works the same at the WHIP endpoint. Labelled keys
never change it.

| Route | Does |
| --- | --- |
| `GET /_mm/client/v1/creator/me/ingest-key` | Masked view: `has_key`, `masked_key`, `default_room_id`, `created_at`, `last_used_at`, `revoked`. |
| `POST /_mm/client/v1/creator/me/ingest-key` | Create (body `{"default_room_id": "!…"}` optional). `201` with `"key"` once. `400` if an active key exists. |
| `POST /_mm/client/v1/creator/me/ingest-key/rotate` | New secret, `"key"` once. `404` if none exists. |
| `POST /_mm/client/v1/creator/me/ingest-key/revoke` | `200 {"revoked": true}`. `404` if none exists. |
| `PUT /_mm/client/v1/creator/me/ingest-key/default-room` | Body `{"default_room_id": "!…"}` (or `null` to clear). |

A primary key without a default room cannot publish: the WHIP endpoint
answers `401`, like any other unusable key.

## WHIP ingest

Normative: [`contracts/plugin/v1/ingest.md`](../../contracts/plugin/v1/ingest.md).
WHIP is RFC 9725. On a standard install the endpoint is
`https://matrix.example.org/_mm/switch/whip`.

### Publish

```http
POST /_mm/switch/whip HTTP/1.1
Host: matrix.example.org
Authorization: Bearer mm_live_<64 hex characters>
Content-Type: application/sdp

v=0
o=- 4215775240449105457 2 IN IP4 127.0.0.1
...
```

The body is a complete SDP offer (ICE gathering finished, at most 64 KiB)
with one H.264 video and one Opus audio track. The server gathers its own
candidates before it answers, so allow up to 30 seconds.

```http
HTTP/1.1 201 Created
Content-Type: application/sdp
Location: /whip/9f2c4e1ab0d34c5e8f7a6b5c4d3e2f10
ETag: "9f2c4e1ab0d34c5e8f7a6b5c4d3e2f10"

v=0
...
```

A successful publish makes the creator live in the key's room: the server
starts the broadcast (or joins the one the creator already has live there).

Send the key only in the `Authorization` header, with the scheme written
exactly `Bearer ` (capital B, one space): the media server does not match it
case-insensitively. The server still accepts `POST /whip/{key}` for encoders
that cannot set a header, but that form puts the key into URLs and proxy
logs: plugins must not use it.

| Status | Body | Meaning | Retry? |
| --- | --- | --- | --- |
| 201 | SDP answer | Publishing. | |
| 400 | `{"error":"invalid SDP offer"}` | Empty or unusable SDP. | No: fix the client. |
| 401 | `{"error":"missing stream key"}` | No key sent. | No. |
| 401 | `{"error":"unknown stream key"}` | The key cannot publish: unknown, rotated, revoked, expired, without `ingest.publish`, malformed, or a primary key without a default room. Deliberately indistinguishable. | No: check the key. |
| 403 | `{"error":"stream key not accepted"}` | The key is valid but may not go live: the account is suspended, it has not joined the key's room, or the room's stream-host allow-list leaves it out. | No. |
| 409 | `{"error":"a publisher is already live for this stream key"}` | The broadcast already has a publisher (another encoder, the app, or a dropped connection not yet timed out). | After the other publisher stops (a dropped one is timed out about 8 s after its connection goes quiet; wait about 10 s). |
| 415 | `{"error":"Content-Type must be application/sdp"}` | Wrong content type. Checked after the key. | No: fix the client. |
| 500 | `{"error":"internal error"}` | The media server could not set up the connection. | Yes, later. |
| 502 | `{"error":"key resolution failed"}` | The server could not check the key or start the broadcast, for example because another user is live in that room. | Yes, later. |
| 503 | `{"error":"whip ingest disabled"}` | The operator switched WHIP ingest off. | No: ask the operator. |

The error bodies are JSON but sent as `text/plain`; read the status first.
In short: retry `409`, `500`, `502` (and any other `5xx` but `503`) with a
growing pause; never retry `400`, `401`, `403`, `404`, `415` or `503`.

The key is checked first. Once it is accepted, the server has already made
sure the broadcast exists, so a request that then fails with `415`, `400`,
`500` or `409` still leaves that broadcast in place; the next successful
publish reuses it, otherwise the server ends it after its idle grace period.

### End

`DELETE` the session URL. `200` ends the broadcast; `404`
(`{"error":"unknown whip session"}`) means it is already over: treat both as
ended. If a publisher disappears without `DELETE`, the server ends the
broadcast itself a few seconds after the media connection drops.

The session URL is `{switch}` + `Location`, where `{switch}` is the media
server's base URL, prefix included: on a standard install
`https://matrix.example.org/_mm/switch`, giving
`https://matrix.example.org/_mm/switch/whip/9f2c4e1a…`. That is the same as
the WHIP endpoint plus `/` plus the session id. Do not resolve `Location`
against the host root: in v1.0 the media server leaves its `/_mm/switch`
prefix out of `Location` (a known issue, see
[ingest.md](../../contracts/plugin/v1/ingest.md#session-url)), so plain
RFC 3986 resolution gives `https://matrix.example.org/whip/9f2c4e1a…`, which
does not reach the media server.

The session URL is a capability: anyone who has it can end the broadcast.
`DELETE` and `PATCH` need no key, so do not send the key there, and do not log
the session URL.

### Trickle ICE

`PATCH` on the session URL with `application/trickle-ice-sdpfrag` answers
`204`, or `404` for an unknown session. The server does not use trickled
candidates (it answers with all of its own), so clients need not send them.

### Encoder profile

| | Rule |
| --- | --- |
| Video | H.264, no B-frames, a keyframe every 2 seconds. Constrained Baseline is the safe profile. |
| Audio | Opus, 48 kHz. |
| Transport | Full ICE. Clients that try only the first candidate (ffmpeg's `-f whip`) often fail. |

## Room streams

`GET /_mm/client/v1/rooms/{room_id}/streams` (room ID URL-encoded). Login
required. Lists the room's streams, newest first (at most 50) when the caller
has joined the room, otherwise only the caller's own. Use it to confirm a
publish, or to reconcile a stale stream marker.

```sh
curl -sS -H "Authorization: Bearer $MATRIX_TOKEN" \
  "https://matrix.example.org/_mm/client/v1/rooms/%21AbCdEf123%3Aexample.org/streams"
```

```json
{"streams": [{"id": "a1b2c3d4-e5f6-7890-abcd-ef1234567890", "host_user_id": "@alice:example.org",
  "media_type": "video", "title": null, "status": "active", "participant_count": 0,
  "started_at": "2026-12-11T20:20:00+00:00", "ended_at": null, "…": "…"}]}
```

## Events

Normative: [`contracts/plugin/v1/events.md`](../../contracts/plugin/v1/events.md);
schemas: [`contracts/events/`](../../contracts/events/README.md). Plugins read
these as ordinary Matrix events in the room ([chat-bot.md](chat-bot.md)).

### `dev.matrixmedia.stream`

State event, state key `""`, sent by MatrixMedia's bot. Live:

```json
{
  "stream_id": "a1b2c3d4-e5f6-7890-abcd-ef1234567890",
  "status": "active",
  "media_type": "video",
  "title": "Morning Show",
  "host_user_id": "@alice:example.org",
  "mm_server_url": "https://matrix.example.org",
  "mm_matrix_server": "example.org",
  "federation_enabled": true,
  "participant_count": 0,
  "started_at_ms": 1765000000000,
  "updated_at_ms": 1765000000000,
  "marker_generation": 1
}
```

Ended:

```json
{"stream_id": "a1b2c3d4-e5f6-7890-abcd-ef1234567890", "status": "ended",
 "ended_at_ms": 1765000360000, "marker_generation": 2}
```

Older servers clear the marker with `{}`: treat it as ended. Broadcasts
started over WHIP carry `"source": "whip"`. `participant_count` is the value
when the marker was written, not a live count; use the REST API for live
numbers.

### `dev.matrixmedia.room_config`

State event, state key `""`: this room is a MatrixMedia room run by
`mm_server_url`. `event_namespaces.bot_user_id` names the server's bot, the
only sender to trust for `dev.matrixmedia.stream`. Believe it only when the
room marker's sender is a room admin (power level at least what changing
`m.room.power_levels` needs): in most rooms moderators can send this event
too.

```json
{"version": 2, "enabled": true, "mm_server_url": "https://matrix.example.org",
 "mm_matrix_server": "example.org", "updated_at_ms": 1764000000000,
 "event_namespaces": {"version": 1, "write": "legacy",
   "read": [{"namespace": "dev.matrixmedia", "profile": "v1"}],
   "bot_user_id": "@mmbot:example.org"}}
```

Use `mm_server_url` only if it is the server your plugin signed in to, or it
passes the federation trust check described in the events contract.

### `dev.matrixmedia.donation`

Timeline event after a completed donation:

```json
{"donation_id": "b2c3d4e5-f6a7-8901-bcde-f12345678901", "stream_id": "a1b2c3d4-e5f6-7890-abcd-ef1234567890",
 "donor_display_name": "Bob", "amount_cents": 500, "currency": "usd", "message": "Great stream!",
 "tier": "yellow", "pin_duration_secs": 90, "color": "#FFEB3B", "version": 1}
```

While a server runs its legacy event contract (the default during the
namespace migration), donations are written under the legacy event name
`com.matrixmedia.donation` only, with the same content. Accept both names,
check the sender of both, and deduplicate on `donation_id`. See
[`contracts/events/README.md`](../../contracts/events/README.md) before you
depend on this event.

### Rules for every event

- Ignore fields you do not know. Branch on `status`, not on which fields are
  present.
- Check the sender before you act on a MatrixMedia event.
- Encrypted rooms hide messages from bots that cannot decrypt; state events
  stay readable.

## Not in v1.0

| Feature | Where it stands |
| --- | --- |
| Outbound webhooks | Stub: [`contracts/plugin/v1/webhooks.md`](../../contracts/plugin/v1/webhooks.md). |
| Plugin manifest and registry | Draft: [`contracts/plugin/v1/manifest.md`](../../contracts/plugin/v1/manifest.md). |
| Plugin overlays (class B beyond the embed) | Not yet available. |
| Server-side processors (class D) | Not yet available. |
| Keys that authenticate client routes | Not yet: `analytics.read` is mintable but authenticates nothing. |

See [versioning.md](versioning.md) for how the contract changes.
