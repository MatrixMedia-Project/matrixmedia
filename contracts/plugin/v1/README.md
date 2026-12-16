---
contract: plugin-contract
version: "1.0"
---

# MatrixMedia plugin contract v1

Version: **`plugin-contract v1.0`**

A MatrixMedia plugin is a separate program that talks to a MatrixMedia
server over HTTP, WHIP or Matrix: an RTMP-to-WHIP bridge, a phone encoder, a
chat bot, a go-live poster. It never links into mm-core or mm-switch, so a
crash, a slow plugin or a hostile one cannot take down the server or anyone
else's broadcast. An ingest plugin is the publisher of its own broadcast, so
when it crashes that broadcast ends (the switch notices within seconds,
[ingest.md](ingest.md#ending-and-updating-a-session)). This directory is the
contract such a program builds against: what it may call, what it gets back,
and what it must never do.

## Files

| File | Status | Covers |
| --- | --- | --- |
| [ingest.md](ingest.md) | Normative | Class A: WHIP publish to mm-switch, error table, encoder profile, key rules at the edge |
| [keys.md](keys.md) | Normative | The primary stream key and labelled scoped keys |
| [events.md](events.md) | Normative | Class C: the `dev.matrixmedia.*` Matrix events a plugin reads, and how to read them safely |
| [widget.md](widget.md) | Normative | Class B (embed only): the `<mm-stream>` element and the dual-codec rule for switch viewers |
| [webhooks.md](webhooks.md) | STUB | Class E outbound webhooks: not built; lands with Phase 6a |
| [manifest.md](manifest.md) | STUB / DRAFT | Plugin manifest and registry: not built; lands with Phase 6c |
| [conformance/](conformance/README.md) | Normative | `run.sh`, the WHIP conformance script, and its fixture |

## Plugin classes

| Class | What it is | In v1.0 |
| --- | --- | --- |
| A | Ingest gateways and publishers (OBS, bridges, encoders) | Yes: [ingest.md](ingest.md), [keys.md](keys.md), conformance script |
| B | Viewer extensions and overlays | The `<mm-stream>` embed only ([widget.md](widget.md)), and not listed in `plugin-capabilities` `classes`, which is `["A", "C"]`: the embed is a web page calling the client API and needs no server-side plugin surface. `B` is listed once plugin overlays ship. The first-party OBS overlay token (`/_mm/client/v1/creator/me/overlay-token`) exists in `contracts/api/mm_api_v1.yaml` but is not part of this pack |
| C | Chat and bot integrations over Matrix | Yes: [events.md](events.md). No MatrixMedia API is involved; the contract is Matrix plus the event schemas |
| D | Server-side processors (job API) | No. Not designed into v1 |
| E | Analytics and webhook consumers | No. [webhooks.md](webhooks.md) is a stub; `analytics.read` keys can be minted but authenticate nothing yet ([keys.md](keys.md)) |

`GET /_mm/client/v1/plugin-capabilities` answers the same facts in
machine-readable form (`contract_version`, `classes`, `scopes`,
`event_kinds`, `limits`); see [keys.md](keys.md#capabilities).

Labelled keys and `plugin-capabilities` are available from the server release
that contains migration V080: on the `development` branch now, not yet in a
tagged release. The primary stream key and WHIP ingest predate them.

## Normative sources

For plugin authors, three things are normative: this pack,
`contracts/api/mm_api_v1.yaml`, and the Matrix event schemas in
`contracts/events/*.json` (JSON Schema 2020-12). Build against them; you do
not need the server's source code.

- The YAML covers the MatrixMedia HTTP routes under `/_mm/client/v1` that a
  plugin can reach, with their schemas and error codes. It does not cover
  the WHIP routes on mm-switch: [ingest.md](ingest.md) specifies those, and
  [`conformance/run.sh`](conformance/README.md) checks them.
- Where this prose and the YAML or a schema disagree, the YAML or schema
  wins and the prose is a bug.
- Where a running server disagrees with the pack or the YAML, that is a
  server bug. Report it at
  <https://github.com/MatrixMedia-Project/matrixmedia/issues>.

For maintainers: the pack is written from the server code, and each page
names the files it was written from and says where earlier design prose was
corrected to match the code. Keep these in step with the pack:

- `services/mm-switch/whip.go` and `services/mm-switch/main.go`: WHIP
  routes, status codes, the resolve-to-edge error mapping, ICE timeouts;
- `crates/mm-db/src/ingest_db.rs`: key format (`KEY_PREFIX`), hashing,
  resolve semantics of the primary key;
- `crates/mm-db/src/creator_keys.rs` (`KNOWN_SCOPES`,
  `MAX_ACTIVE_KEYS_PER_CREATOR`) and `PLUGIN_CONTRACT_VERSION` in
  `crates/mm-api/src/creator.rs`, which must equal the version at the top of
  this file.

## Versioning

The pack is versioned as a whole: `plugin-contract v<major>.<minor>`.

- **Additive only within v1.** A v1.x release may add optional fields, event
  kinds, scopes, endpoints and classes. It never removes, renames or retypes
  anything, and never makes an optional input required. A plugin built
  against v1.0 keeps working against every v1.x server.
- **Consumers ignore what they don't know.** Unknown JSON fields, unknown
  event kinds, unknown scopes and unknown `mm-control` message types are
  ignored, never treated as errors.
- **Deprecation floor.** A capability marked deprecated keeps working for at
  least two minor contract versions or 90 days, whichever is longer. It is
  removed only in a new major version.
- **Breaking changes need v2.** v2 would be published beside v1
  (`contracts/plugin/v2/`); v1 stays readable for the deprecation window.

There is no version negotiation on the wire. `plugin-capabilities` reports
`contract_version`, but it takes a signed-in user's login (any account),
never a plugin key, and a plugin must not hold the creator's session. So the
creator, or a setup step that runs with the creator's session (for example
the one that mints the plugin's key), checks `contract_version` once and
refuses to set up the plugin when it is too old, or when the route answers
`404` (the server predates labelled keys): fail at setup, never mid-show. An ingest bridge that
holds only its key cannot check the version; at runtime, a `404` from the
WHIP endpoint is its only signal that the server or the URL is wrong.

## Rules for every plugin

1. Hold your own key, never a creator's Matrix access token or session token,
   and never another program's key ([keys.md](keys.md)).
2. Never log a key, put it in a URL, or use it as a metric label.
3. Never call `/_mm/internal/*` or `/_mm/admin/*`. Those are server-to-server
   seams; no plugin key authenticates there.
4. Room-owner settings govern. No plugin capability overrides a room's
   membership, power levels, `dev.matrixmedia.room_config` or stream
   permissions, on this homeserver or a federated one.
5. Fail closed and degrade visibly: an auth failure admits nobody, and a
   plugin failure must never block playback.

## Conformance

`conformance/run.sh` checks a running mm-switch against the WHIP table in
[ingest.md](ingest.md). POSIX `sh` and `curl` only:

```sh
MM_SWITCH_URL=https://matrix.example.com/_mm/switch \
MM_TEST_KEY="$(cat ~/.config/mm/test-key)" \
  sh contracts/plugin/v1/conformance/run.sh
```

It prints `PASS`, `FAIL` or `SKIP` per case and exits non-zero on any
failure. [conformance/README.md](conformance/README.md) explains how to get a
test key, the optional `MM_TEST_KEY_2`, the side effects of a run, and every
exit code. OBS remains the primary Class A conformance test: the script
checks the contract, OBS checks that real media flows.
