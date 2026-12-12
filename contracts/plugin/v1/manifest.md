# Plugin manifest and registry: STUB / DRAFT

> **STUB. The example below is a DRAFT until Phase 6c.** MatrixMedia has no
> plugin registry, no install-by-URL flow and no manifest parser today. This
> page exists so links to it keep working. Its normative content arrives with
> **Phase 6c** (registry and install), in a v1.x release of this pack. Do not
> publish manifests yet.

Part of `plugin-contract v1.0` ([README](README.md)).

## Plugins today

A v1.0 plugin needs no manifest. The creator mints a labelled key for it
([keys.md](keys.md)) or invites its bot into a room ([events.md](events.md)),
and revokes the key or removes the bot to stop it. Every labelled key's
`plugin_id` is `null` in v1.0: nothing sets it yet.

## Draft manifest (DRAFT until Phase 6c)

The design direction: an author hosts a JSON manifest at a URL of their own;
the creator installs the plugin by pasting that URL; the server pins the
SHA-256 of the manifest it showed the creator. This example is the current
draft, copied verbatim from the design. It is **not** a contract.

```json
{
  "id": "dev.example.discord-bridge",
  "name": "Discord go-live",
  "version": "1.4.0",
  "publisher": "Example Dev",
  "classes": ["E"],
  "requires": {"contract": ">=1.0", "scopes": ["webhooks.manage"]},
  "config_schema": {"type": "object", "properties": {"webhook_url": {"type": "string", "format": "uri"}}},
  "events": ["stream.started"],
  "homepage": "https://example.dev/mm-discord-bridge"
}
```

Notes on the draft, against v1.0 as shipped:

- `webhooks.manage` is not a v1.0 scope; a key with it cannot be minted
  today ([keys.md](keys.md#scopes)).
- `events` names planned webhook kinds ([webhooks.md](webhooks.md)), not
  Matrix event types.
- `classes: ["E"]` needs outbound webhooks, which do not exist yet.
- `requires.contract` would be compared with `contract_version` from
  `plugin-capabilities` ([keys.md](keys.md#capabilities)).
