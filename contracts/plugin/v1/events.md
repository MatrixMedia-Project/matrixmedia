# Events (Class C): reading MatrixMedia state from Matrix

Part of `plugin-contract v1.0` ([README](README.md)). Normative with this
page: the JSON Schemas in `contracts/events/` (draft 2020-12) and
`contracts/events/README.md`. Written from:
`crates/mm-api/src/matrix_writes.rs` and
`crates/mm-api/src/event_namespaces.rs`.

A bot or other Matrix client plugin needs no MatrixMedia API. It joins the
room like any Matrix user and reads the events below. The contract is the
Matrix Client-Server API plus these schemas.

## Event kinds in v1.0

| Event type | Kind | Schema |
| --- | --- | --- |
| `dev.matrixmedia.stream` | State, state key `""` | `contracts/events/dev.matrixmedia.stream.json` |
| `dev.matrixmedia.room_config` | State, state key `""` | `contracts/events/dev.matrixmedia.room_config.json` |
| `dev.matrixmedia.donation` | Timeline | `contracts/events/dev.matrixmedia.donation.json`. Default servers write it as `com.matrixmedia.donation` today: [accept both](#names-during-the-namespace-rename) |

These are the `event_kinds` that `plugin-capabilities` reports
([keys.md](keys.md#capabilities)). The other schemas in `contracts/events/`
are not part of plugin-contract v1.0; a later v1.x may add them.

All three are written only by the MatrixMedia server's bot. Plugins never
send them.

## Names during the namespace rename

The contract names are the `dev.matrixmedia.*` names above. Match the event
type as a whole string. Legacy `com.matrixmedia.*` mirrors may still appear
during the namespace rename; plugins must not depend on them, with one
exception: donations (below).

What a server writes today depends on its legacy event contract setting
(`contracts/events/README.md`, "What the server writes"):

- `dev.matrixmedia.stream` is written by every server whose current
  namespace is the default, `dev.matrixmedia` (setting
  `matrix.event_namespace`). While the legacy contract is active, the server
  also writes the legacy name first.
- `dev.matrixmedia.room_config` has no other name; no setting changes it.
- **`dev.matrixmedia.donation` is written only once the operator has retired
  the legacy contract.** While it is active (today's default), the server
  sends each donation once, under its legacy name `com.matrixmedia.donation`
  only, so a plugin that reads only `dev.matrixmedia.donation` sees no
  donations on that server. A plugin that reads donations therefore accepts
  both names. The content is the same under either name; apply the same
  sender check to both and deduplicate on `donation_id`.

A plugin can tell which case applies from the `event_namespaces.write` field
in the room's `dev.matrixmedia.room_config` (or in the server's
`POST /_mm/client/v1/auth/token` answer): `"legacy"` means the legacy
contract is active; a namespace such as `dev.matrixmedia` means donations use
it.

## Rules for every consumer

- **Ignore unknown fields.** The schemas are strict for producers
  (`additionalProperties: false`), so a new field arrives as a new schema
  version. Consumers must still ignore what they don't know.
- **Branch the way the schema branches.** Decide on `status` (and `version`
  where present) exactly as the schema's `oneOf` does, never on whether an
  undocumented field is present.
- **Check the sender.** Any room member can send a timeline event of any
  type, so a `dev.matrixmedia.donation` from anyone but the MatrixMedia bot
  is not a donation. The bot's user id is in `event_namespaces.bot_user_id`
  (room marker or auth answer). Trust a room marker's `bot_user_id` only
  when the marker's sender is a room admin (power level at least what
  changing `m.room.power_levels` needs), or use a bot id you were configured
  with. A server can also require power level 100 for
  `dev.matrixmedia.stream` and `dev.matrixmedia.room_config` in rooms where
  its bot has the power to set that (setting
  `matrix.pin_event_power_levels`), but that setting is off by default, so in
  most rooms any member at the room's `state_default` level (usually
  moderators) can send these state events.
- **State is not truth for long.** Matrix state is the last thing written,
  not proof that it is still true. Reconcile through the REST API before you
  act on it ([Staleness](#staleness-and-reconciling)).

## `dev.matrixmedia.stream`

One per room (state key `""`). Its content is one of three branches:

| Branch | Shape | Meaning |
| --- | --- | --- |
| Active | `status: "active"`, `stream_id`, `host_user_id`, `media_type`, `participant_count`, `started_at_ms`, `updated_at_ms`, `marker_generation`, plus optional fields | A broadcast is live (as of `updated_at_ms`) |
| Ended (terminal) | `{stream_id, status: "ended", ended_at_ms, marker_generation, reason?}` | That broadcast is over. `reason` is present when a viewer should be told why |
| Cleared | `{}` | Written by pre-v2 servers; no broadcast is live |

- **Lifecycle.** Written at start (`marker_generation: 1`), again when the
  host resumes (generation incremented), and once more as the terminal
  payload at every end: host end, liveness sweep, admin or moderation stop.
  The terminal payload's `marker_generation` is greater than the active
  marker's. Ignore a marker whose generation is lower than one you have
  already seen for the same `stream_id`.
- **Terminal markers** are final for that `stream_id`. A new broadcast in the
  same room gets a new `stream_id`. Treat `{}` the same as a terminal marker.
- **Encoder broadcasts** carry `source: "whip"` ([ingest.md](ingest.md)) and
  are never end-to-end encrypted. App broadcasts omit `source`.
- `participant_count` is the count when the marker was written. There are no
  periodic updates; live counts come from the REST API.

### Staleness and reconciling

`updated_at_ms` is the wall-clock time of that particular write. An `active`
marker older than `auto_end_grace_secs` + the sweep interval + some slack
(about 12 minutes with the defaults, 600 s + 60 s) is suspect: the broadcast
may have died without a terminal write reaching you. Before rendering live
UI or announcing a stream, reconcile through REST:

- `GET /_mm/client/v1/streams/{stream_id}`: the stream's current state, or
  `404` for a live stream the caller may not see (live streams are visible to
  the host and to users who joined the room);
- `GET /_mm/client/v1/rooms/{room_id}/streams`: the room's broadcasts,
  newest first.

Both need an MM session (`contracts/api/mm_api_v1.yaml`).

### Trust check before using `mm_server_url`

The active marker names the MatrixMedia server that runs the broadcast:
`mm_server_url`, `mm_matrix_server` and `federation_enabled`. A plugin uses
`mm_server_url` only if:

1. it is the MatrixMedia server the plugin's own user is signed in to, or
2. the server at `mm_server_url` proves it serves `mm_matrix_server`
   (`docs/federation-client-guide.md`, "Verifying MM Server Identity"), and
   `federation_enabled` is `true`. Never attempt a cross-server join when it
   is `false` or absent.

Never send a token to an `mm_server_url` that failed this check. The same
rule applies to `mm_server_url` in `dev.matrixmedia.room_config`.

## `dev.matrixmedia.room_config`

The room marker (content `version: 2`, state key `""`): "this is a
MatrixMedia room, run by this server". Fields: `enabled` (the owner's
switch; when `false`, hide MatrixMedia features), `mm_server_url`,
`mm_matrix_server`, `updated_at_ms`, and the server's `event_namespaces`
block. The server writes it when its bot joins, on enable, when the owner
flips the switch, and at stream start. It grants nothing, and the server
never reads it back: it is a signpost, not a permission.

## `dev.matrixmedia.donation`

A timeline event sent by the server's bot after a donation succeeds:
`donation_id`, `stream_id`, `donor_display_name`, `amount_cents`,
`currency`, `tier`, `pin_duration_secs`, `color`, `version`, and an optional
`message`. For card donations `amount_cents` is in the smallest unit of
`currency`; for Lightning (`currency: "sats"`) it is an approximate USD-cent
value, as the schema says. The bot also sends
a human-readable `m.room.message` notice; read the event, not the notice.
Deduplicate on `donation_id`. Accept the legacy name
`com.matrixmedia.donation` too: see [Names during the namespace
rename](#names-during-the-namespace-rename) for when each name is on the
wire.

## End-to-end encrypted rooms

- State events, including `dev.matrixmedia.stream` and
  `dev.matrixmedia.room_config`, are not encrypted. A bot can read them in
  any room it has joined.
- Timeline events, including donations and chat, are encrypted. A bot
  without the room keys cannot read them. That is cryptography, not policy,
  and no MatrixMedia setting changes it.
- Treat "this room is encrypted" as a fact you learn when you are configured,
  not an error you discover mid-show. Degrade visibly: tell the room owner
  what will not work.
- An app broadcast can itself be end-to-end encrypted (`e2ee_enabled` on the
  active marker); its media key travels in separate room state. That key is
  not part of this pack: a plugin never copies, logs or forwards it.

## Bots

- Use your own command prefix. `!mm` belongs to the first-party MatrixMedia
  bot.
- You get exactly the power the room gives you: membership and power level.
  Nothing in MatrixMedia raises it.
- Follow the room owner. Being kicked or losing power is the owner's revoke;
  do not work around it.

## Validating payloads

```sh
npx ajv validate --spec=draft2020 \
  -s contracts/events/dev.matrixmedia.stream.json -d payload.json
```

## Where this page follows the code over earlier design prose

- "Legacy mirrors" holds for state events only. While a server's legacy
  contract is active, donations are a single event under the legacy name, not
  a mirror, so `dev.matrixmedia.donation` is absent there (see above).
- `dev.matrixmedia.room_config` is the version 2 room marker from its schema,
  not the earlier room-settings shape (`max_participants`,
  `allowed_media_types`) some design notes describe.
