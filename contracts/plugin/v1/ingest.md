# Ingest (Class A): WHIP publish

Part of `plugin-contract v1.0` ([README](README.md)). The WHIP routes are
not in `contracts/api/mm_api_v1.yaml`: this page specifies them, and
[`conformance/run.sh`](conformance/README.md) checks them. Written from:
`services/mm-switch/whip.go`, `services/mm-switch/main.go` (routes, ICE
timeouts), `crates/mm-api/src/internal.rs` (`resolve_ingest_key`) and
`crates/mm-db/src/ingest_db.rs`.

An ingest plugin (OBS, an RTMP-to-WHIP bridge, a phone or hardware encoder)
publishes one live broadcast to mm-switch with WHIP (RFC 9725), using a stream
key as its bearer credential. The switch resolves the key to a creator and
that key's default room, makes sure a live broadcast exists there, and joins
the media to it exactly as if the creator's app were publishing.

## Endpoint

```text
POST {switch}/whip
```

`{switch}` is the switch's public base URL, including any proxy path prefix.
In the reference deployment (`deploy/docker-compose.tmpl.yml`) the switch is
published at `https://matrix.<domain>/_mm/switch`, with Traefik stripping the
prefix, so the WHIP endpoint is `https://matrix.<domain>/_mm/switch/whip`.

The operator kill switch `MM_WHIP_ENABLED=false` on mm-switch makes every
`POST /whip` answer `503`. It does not gate `DELETE` or `PATCH` on sessions
that already exist.

## Request

| Part | Rule |
| --- | --- |
| Credential | `Authorization: Bearer <key>`. See [Bearer over path](#bearer-over-path) |
| `Content-Type` | Must start with `application/sdp`, otherwise `415` |
| Body | The SDP offer. The switch reads only the first 64 KiB, so larger offers are not supported. An empty body, or one without `v=0`, is `400` |
| Media | One audio and one video m-line, sendonly. See [Encoder profile](#encoder-profile) |

### Bearer over path

The switch also accepts the key as a path segment, `POST {switch}/whip/{key}`,
for encoders that cannot set a header. When both are present the Bearer
header wins. A plugin MUST use the header: a key in a URL ends up in proxy
logs, browser history and shell history.

The implementation matches the scheme exactly as `Bearer ` (capital B, one
space). HTTP treats authentication schemes as case-insensitive (RFC 9110,
section 11.1); this switch does not, and a `bearer ...` header is read as
"no key".

## Success

```text
HTTP/1.1 201 Created
Content-Type: application/sdp
Location: /whip/{session}
ETag: "{session}"

<SDP answer>
```

- `{session}` is 32 lowercase hex characters (128 random bits). It is never
  derived from the key.
- The switch finishes ICE gathering before it answers, so the answer carries
  every candidate. A client need not trickle.
- `ETag` is the session id in double quotes.

### Session URL

`Location` is a path from the switch's own root (`/whip/{session}`). The
session URL is **`{switch}` + `Location`**, where `{switch}` is the base URL
the client posted to, prefix included. With the endpoint `{switch}/whip`,
that is the same URL as the WHIP endpoint + `/` + `{session}`, which is how
the example gateway builds it.

Known issue in v1.0: mm-switch does not know about the proxy prefix. A client
that resolves `Location` per RFC 3986 against the origin
(`https://matrix.<domain>/whip/{session}`) misses the switch on the reference
deployment, and its `DELETE` reaches a different backend. The broadcast still
ends, through the publisher-gone path below, a few seconds later.
`conformance/run.sh` joins the path to `MM_SWITCH_URL` and prints a `NOTE`
when this applies.

The session URL is a capability: knowing it is the permission. `DELETE` and
`PATCH` need no key, and a plugin should not send its key there.

## Ending and updating a session

| Request | Answer |
| --- | --- |
| `DELETE {session URL}` | `200`. The switch drops the source and tells mm-core the broadcast ended (best effort, asynchronous) |
| `DELETE` again, or an unknown session | `404` |
| `PATCH {session URL}` with `Content-Type: application/trickle-ice-sdpfrag` | `204`. The fragment is accepted and **not applied**; trickle is not needed (see above) |
| `PATCH` an unknown or ended session | `404` |

ICE restarts are not supported.

A publisher that disappears without a `DELETE` (crash, kill, network loss)
still ends the broadcast: when its PeerConnection reaches Failed or Closed,
the switch ends the session and notifies mm-core, exactly once.
`main.go` sets the ICE timeouts to 3 s (disconnected) and 5 s (failed). A
session whose ICE never connects, such as a `curl`-only offer, is reaped
about 8 s after the `201`.

## Errors

Error bodies look like JSON (`{"error":"..."}`) but are sent as
`text/plain; charset=utf-8`. Branch on the status code only.

The switch checks a `POST /whip` in this order and answers the first that
applies:

| # | Status | When | Body | Retry |
| --- | --- | --- | --- | --- |
| 1 | `503` | WHIP disabled (`MM_WHIP_ENABLED=false`) | `whip ingest disabled` | No: the operator turned WHIP ingest off |
| 2 | `401` | No key | `missing stream key` | No |
| 3 | `401` | Key not accepted: unknown, malformed, rotated away, revoked; for labelled keys also expired or without `ingest.publish`; and a key with no default room | `unknown stream key` | No |
| 3 | `403` | Creator suspended, or a new broadcast may not start in the key's default room (the creator has not joined it, membership could not be checked, or the room's stream-host allow-list does not include the creator) | `stream key not accepted` | No |
| 3 | `502` | The switch could not resolve the key: mm-core unreachable, internal auth failure, or an mm-core error while ensuring the broadcast. That includes **another user's broadcast already live in the key's default room** (mm-core allows one live broadcast per room) | `key resolution failed` | Yes, with a growing pause |
| 4 | `415` | `Content-Type` does not start with `application/sdp` | `Content-Type must be application/sdp` | No |
| 5 | `400` | Empty body, no `v=0`, or an offer the WebRTC stack rejects | `invalid SDP offer` | No |
| 6 | `500` | Internal error creating the PeerConnection or the answer | `internal error` | Yes, with a growing pause |
| 7 | `409` | A publisher is already live for this broadcast | `a publisher is already live for this stream key` | Yes, after the other publisher stops (a vanished one about 8 s after its connection goes quiet) |
| | `201` | Success | SDP answer | |

The retry rule, by status code only: retry `409`, `500`, `502`, any other
`5xx` except `503`, and network errors, with a growing pause. Never retry
`400`, `401`, `403`, `404`, `415` or `503`: each needs a person to change
something first.

Consequences of the order:

- The key is checked before anything in the body is read. Without a valid
  key, a wrong `Content-Type` is a `401`, never a `415`.
- Every key failure is the same `401` (no key oracle). A plugin cannot tell
  "revoked" from "never existed", by design.
- A key with no default room fails as `401`, not with its own error. Set the
  default room before you hand out the key.
- `409` and `502` are different conflicts. `409` (step 7) means this
  broadcast already has a publisher. Another user live in the same room is
  refused while the broadcast is being ensured (step 3), so it is a `502`.

### Side effect of a resolved key

Step 3, when it succeeds, **ensures a live broadcast**: it reuses the
creator's live broadcast in the key's default room, or creates one. A created
broadcast is published to the room as a `dev.matrixmedia.stream` state event
with `source: "whip"`, is never end-to-end encrypted, and takes its minimum
tier from the creator's defaults. This happens before steps 4 to 7, so a
request that then fails with `415`, `400`, `500` or `409` has still ensured
the broadcast. The next successful publish reuses it; otherwise the server's
liveness sweep ends it (every 60 s, after `streaming.auto_end_grace_secs`,
600 s by default).

### One publisher per broadcast (`409`)

The rule is per ensured broadcast, not per key. The switch's source id is
`stream-{stream_id}`; the first publisher holds it. These all conflict:

- the same key published twice;
- the creator's primary key and a labelled ingest key with the same default
  room;
- an encoder while the creator's app is already publishing that broadcast to
  the switch.

The second publisher's negotiation completes and is then refused with `409`;
its PeerConnection is closed. A failed offer never evicts the live publisher.

## Encoder profile

The switch forwards RTP untouched. It does not transcode, so viewers decode
exactly what the encoder sends.

| | Requirement | Why |
| --- | --- | --- |
| Video codec | H.264 (VP8 is also carried) | Viewers receive VP8 and H.264 only (`services/mm-switch/viewer.go`, `codec.go`). Other codecs may negotiate but no viewer can play them |
| B-frames | None. In SDP: H.264 Constrained Baseline, `profile-level-id=42e01f`, `packetization-mode=1` (what `conformance/offer.sdp` sends) | WebRTC playback does not reorder frames |
| Keyframe interval | 2 s | A new viewer starts at the next keyframe |
| Audio | Opus, 48 kHz | The only audio codec on the viewer path |

OBS (30.x or later): Settings → Stream → Service **WHIP**, Server = the
endpoint above, Bearer Token = the key. In Output, use an H.264 encoder with
the keyframe interval at 2 s and B-frames at 0.

A client must run full ICE: it tries every candidate in the answer, not
only the first. A switch behind NAT with more than one network interface
advertises several host candidates under one public address, and only one of
them may be reachable. ffmpeg's own WHIP muxer (tested with 8.1) tries only
the first candidate, so it can fail against such a switch even with a valid
key.

To publish from ffmpeg, let ffmpeg encode to RTP and let a full-ICE client
do WHIP. The forkable example `examples/plugin-whip-gateway/` does exactly
that (ffmpeg → RTP → a pion gateway → WHIP). Encoder settings for ffmpeg:
`-c:v libx264 -profile:v baseline -pix_fmt yuv420p -bf 0 -g 60 -keyint_min 60`
(`-g 60` is 2 s at 30 fps) and `-c:a libopus -ar 48000 -ac 2`.

### Recording

This section describes the server; it is not part of the contract.

A creator can have their encoder broadcasts recorded (`PUT
/_mm/client/v1/creator/me/ingest-recording`, off by default; not specific to a
key). The server then starts the recording itself, a few seconds after the
encoder has connected. The encoder has nothing to do for it, but its settings
decide how good it is:

- The recording begins with the first keyframe. After lost packets it goes on
  with the next one. Hence the interval of 2 s.
- A broadcast with B-frames is refused: its pictures would be at the wrong time.
- H.264 pictures go into the MP4 as they were sent, without a second encoding.
  When their size or the encoder's settings change during a recording, the MP4
  is encoded.
- When a broadcast goes on with another video codec, for example from the
  creator's phone, the recording ends there and the next part begins within
  about a minute.

## Key rules at the edge

- **Shown once.** The full key appears in exactly one HTTP response, the one
  that created or rotated it. Lost means rotate; nobody can show it again.
- **Hash-only.** The server stores only the SHA-256 hex of the key. There is
  no plaintext column anywhere.
- **Rotation and revocation take effect on the next connect.** A live
  broadcast keeps running; the old key fails with `401` on its next
  `POST /whip`. To stop a broadcast fed by a leaked key, end it as well
  ([keys.md](keys.md#rules-for-every-key)).
- **Never logged.** Not by the switch, not by mm-core, and not by your plugin:
  no logs, no URLs, no metric labels.
- **One key per program.** Give each program its own labelled key so you can
  revoke one without touching OBS ([keys.md](keys.md)).
- The key's default room decides where the broadcast lands. A key cannot
  start a broadcast in a room its creator has not joined.

## Never call `/_mm/internal/*`

The switch turns a key into a broadcast by calling mm-core's
`POST /_mm/internal/v1/ingest/resolve`, and reports the end with
`POST /_mm/internal/v1/ingest/end`. Both are server-to-server seams
authenticated with the switch's service token. They are documented in
`contracts/api/mm_api_v1.yaml` for operators, not for plugins: a plugin key
never authenticates there, and a plugin that calls them is broken.

## Operator metrics

`mm_switch_whip_requests_total{result}` and the `mm_switch_whip_sessions`
gauge. No key, hash, creator or stream appears in a label. Each `result`
counts these answers:

| `result` | Answers |
| --- | --- |
| `accepted` | `201` |
| `unknown_key` | Every `401`: no key, and every key mm-core does not accept, **revoked keys included** |
| `revoked_key` | Every `403`: a suspended creator or a room refusal. Despite its name, it never counts a revoked key |
| `resolver_error` | Every `502` |
| `bad_sdp` | `415` and `400` |
| `conflict` | `409` |
| `disabled` | `503` |

A `500` is not counted.

## Where this page follows the code over earlier design prose

- A revoked key gets `401`, not `403`: mm-core answers revoked, rotated and
  unknown keys identically, and the switch maps that to `401`. `403` means a
  suspended creator or a room-membership refusal.
- `415` and `400` are checked after the key, not before.
- Error bodies are `text/plain`, not `application/json`.
- `Location` is relative to the switch's root and, as a known issue in v1.0,
  leaves out proxy prefixes (see [Session URL](#session-url)).
