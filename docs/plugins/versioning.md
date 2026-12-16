# Plugin contract: versioning and changelog

The plugin contract has a version of the form `MAJOR.MINOR`, currently
`plugin-contract v1.0`. The normative policy is in
[`contracts/plugin/v1/README.md`](../../contracts/plugin/v1/README.md); this
page summarises it and keeps the changelog, so you can see what changed
without reading git history.

## How it changes

- **Minor versions only add.** A new route, a new optional field, a new
  scope, a new event kind. Nothing a v1.0 plugin relies on changes meaning.
  Write plugins that ignore unknown fields, and they keep working across
  minor versions.
- **Deprecation has a floor.** A feature marked deprecated keeps working for
  at least two minor versions or 90 days, whichever is longer.
- **Removal or a change of meaning needs a new major version.**

## Which version a server speaks

Ask the server, signed in (as the creator, or any account).
`plugin-capabilities` takes a user's login, never a plugin key, and a plugin
must not hold the creator's session, so the creator (or a setup step running with the creator's session,
for example the one that mints the plugin's key) checks this once, before the
plugin is set up. An ingest bridge that holds only its key cannot check it;
at runtime, a `404` from the WHIP endpoint is its only signal that the server
or the URL is wrong.

```sh
curl -sS -H "Authorization: Bearer $MATRIX_TOKEN" \
  https://matrix.example.org/_mm/client/v1/plugin-capabilities | jq -r .contract_version
```

A plugin built for v1 runs when the major part is `1`. If a feature you need
arrived in a later minor version, compare the minor part too. A `404` means
the server predates plugin contract v1.0. For the `<mm-stream>` element,
check that it is registered (`customElements.get('mm-stream')`); never sniff
the browser's user agent.

## Changelog

### v1.0 (December 2026)

First published version.

- **Ingest (class A):** WHIP publishing with a Bearer key; status codes,
  session `DELETE` and the encoder profile (H.264 without B-frames, a
  keyframe every 2 seconds, Opus) are now contract.
  [ingest.md](../../contracts/plugin/v1/ingest.md)
- **Labelled keys:** separate revocable keys per tool, with scopes
  `ingest.publish` and `analytics.read` (mintable, authenticates nothing
  yet), at most 25 active per account, optional expiry, shown once and
  stored as a hash. Routes under `/_mm/client/v1/creator/me/keys`; no
  delete. [keys.md](../../contracts/plugin/v1/keys.md)
- **Capabilities:** `GET /_mm/client/v1/plugin-capabilities`.
- **Events (class C):** `dev.matrixmedia.stream`,
  `dev.matrixmedia.room_config` and `dev.matrixmedia.donation` for Matrix bots.
  [events.md](../../contracts/plugin/v1/events.md)
- **Widget (class B):** the `<mm-stream>` attribute set (`room`, `server`,
  `token`) is frozen. [widget.md](../../contracts/plugin/v1/widget.md)
- **Not yet contract:** outbound webhooks (stub), the plugin manifest
  (draft), plugin overlays, server-side processors.
- **Conformance:** a `curl`-only script that checks a server's WHIP endpoint
  against this version.
  [conformance/README.md](../../contracts/plugin/v1/conformance/README.md)

Guides for this version: [publish a stream](getting-started-ingest.md) ·
[embed a stream](viewer-overlay.md) · [chat bots](chat-bot.md) ·
[contract reference](contract-reference.md)
