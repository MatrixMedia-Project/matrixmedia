# WHIP conformance script

Part of `plugin-contract v1.0` ([pack README](../README.md)).

`run.sh` checks a running mm-switch against the WHIP contract in
[ingest.md](../ingest.md). It needs only POSIX `sh`, `curl` and the standard
tools (`awk`, `sed`, `od`, `grep`). The exit code is the contract.

**OBS remains the primary Class A conformance test.** The script checks the
HTTP contract with a fixed offer and never sends media; its sessions never
connect. Publishing from OBS (or the pion gateway in `examples/plugin-whip-gateway/`) for a minute, watching
it, and stopping it proves what the script cannot: media flows, viewers see
it, and stop ends the broadcast.

## Run it

```sh
MM_SWITCH_URL=https://matrix.example.com/_mm/switch \
MM_TEST_KEY="$(cat ~/.config/mm/test-key)" \
  sh contracts/plugin/v1/conformance/run.sh
```

| Variable | Required | Meaning |
| --- | --- | --- |
| `MM_SWITCH_URL` | Yes | The switch's base URL, including any proxy path prefix. On the reference deployment that is `https://matrix.<domain>/_mm/switch`. A trailing `/whip` is accepted and dropped |
| `MM_TEST_KEY` | For a full run | A key that can publish and has a default room ([Get a test key](#get-a-test-key)). Without it only the key-less cases run |
| `MM_TEST_KEY_2` | For the `409` case | A second credential for the **same** broadcast ([The 409 case](#the-409-case)). Without it that case is skipped |

Keep keys in a file with mode 600 and read them as above, so they stay out of
your shell history. The script never prints a key, sends keys only as an
`Authorization: Bearer` header, passes them to curl on stdin rather than the
command line, and never uses the `/whip/{key}` path form. It does not print
response bodies or session URLs either.

## Get a test key

Use a throwaway test creator and a throwaway room the creator has joined: a
full run starts and ends a broadcast there ([Side effects](#side-effects)).

- **On any server with WHIP ingest: the primary stream key.** In the
  dashboard, open Profile (the My Profile page) → Defaults tab →
  "Stream key (encoder ingest)", create the key, set the test room as its
  default room, and copy the key (it is shown once). Or call `POST /_mm/client/v1/creator/me/ingest-key`
  with `{"default_room_id": "!test-room:example.com"}` as that creator
  ([keys.md](../keys.md#primary-stream-key-live)).
- **On a server release that contains migration V080 (on `development` now,
  not yet in a tagged release): a labelled key.** Create one with scope
  `ingest.publish` and the test room as its
  default room (dashboard labelled keys, or `POST
  /_mm/client/v1/creator/me/keys`). Prefer it: revoke it after the run without
  touching the creator's primary key.

A key without a default room fails `valid-offer` with `401`: to the edge it
is indistinguishable from an unknown key.

The creator must not be live in that room from the app at the same time: the
run would join that broadcast instead of starting its own (when the app
publishes through the switch, `valid-offer` gets `409`).

## The 409 case

`conflict-second-publisher` needs `MM_TEST_KEY_2` to resolve to the same
ensured broadcast as `MM_TEST_KEY`: **same creator, same default room**.
Either works:

- the same key again: `MM_TEST_KEY_2="$MM_TEST_KEY"`;
- the creator's primary key and a labelled `ingest.publish` key with the same
  default room.

A key of another creator, or with another default room, starts a separate
broadcast and gets `201`. The script then fails the case, deletes that
session, and says so.

## What it checks

Cases run in this order. Key-less cases first:

| Case | Request | Expected |
| --- | --- | --- |
| `missing-key` | `POST /whip`, no `Authorization` | `401`, the switch's `missing stream key` |
| `unknown-key` | `POST /whip` with a random well-formed key | `401` |
| `auth-before-content-type` | Random key, `Content-Type: application/json` | `401`: the key is checked before the body |
| `patch-unknown-session` | `PATCH /whip/<random id>` | `404`, the switch's `unknown whip session` |

Then, with `MM_TEST_KEY`:

| Case | Request | Expected |
| --- | --- | --- |
| `wrong-content-type` | Valid key, `Content-Type: application/json` | `415` |
| `garbage-sdp` | Valid key, a body that is not SDP | `400` |
| `valid-offer` | Valid key, [`offer.sdp`](offer.sdp) | `201` |
| `valid-offer-location` | | `Location` present |
| `valid-offer-etag` | | `ETag` present |
| `valid-offer-answer` | | `Content-Type: application/sdp`, an answer with audio and video |
| `patch-session` | `PATCH` the session URL with a trickle fragment | `204` |
| `conflict-second-publisher` | `MM_TEST_KEY_2`, same offer, while the session is live | `409` |
| `delete-session` | `DELETE` the session URL | `200` |
| `delete-session-repeat` | `DELETE` it again | `404`, `unknown whip session` |

The session URL is `MM_SWITCH_URL` + the `Location` path. If the switch sits
behind a path prefix and answers a root-relative `Location`, the script
prints a `NOTE` line: a client that resolves `Location` against the origin
would miss the switch ([ingest.md](../ingest.md#session-url)). The note is
informational and does not fail the run.

The 404 checks also look for the switch's own error text, so a wrong URL
that happens to answer 404 is not counted as a pass.

### Timing

After `valid-offer` the script runs `patch-session`,
`conflict-second-publisher` and `delete-session` back to back, with no
sleeps. A curl-only offer never completes ICE, and the switch reaps such a
session about 8 s after the `201` (ICE timeouts of 3 s + 5 s in
`services/mm-switch/main.go`). On a very slow link this shows as
`FAIL delete-session: got 404 after Ns`; run closer to the switch.

## Side effects

A full run publishes into the key's default room:

- `wrong-content-type` resolves the key, which ensures a live broadcast and
  posts its start into the room (the key is checked before the body, so this
  happens even though the request fails). `garbage-sdp` and `valid-offer`
  reuse that broadcast.
- `delete-session` ends it, which posts the end into the room.

If the run is interrupted, its exit trap deletes any session it opened. If
that fails too, the switch reaps the session within about 8 s and ends the
broadcast. A broadcast ensured without a session (for example a run that
stopped after `wrong-content-type`) is ended by the server's liveness sweep,
about 10 minutes later with default settings.

## Results and exit codes

Each case prints one line, `PASS <case>`, `FAIL <case>: <why>` or
`SKIP <case>: <why>`, followed by a summary.

| Exit | Meaning |
| --- | --- |
| `0` | Every case passed (`conflict-second-publisher` may be skipped) |
| `1` | At least one `FAIL` |
| `2` | Usage or environment error (no `MM_SWITCH_URL`, no `curl`, a key with impossible characters); nothing was checked |
| `3` | No failures, but `MM_TEST_KEY` was not set, so only the key-less cases ran. Not a conformance pass |

Common failures:

| Output | Likely cause |
| --- | --- |
| `FAIL missing-key: got 503` | WHIP is disabled on this switch (`MM_WHIP_ENABLED=false`) |
| `FAIL missing-key: got 404, want 401` | `MM_SWITCH_URL` does not reach mm-switch (check the proxy prefix) |
| `FAIL valid-offer: got 401` | Unknown, revoked or expired key, or a key without a default room |
| `FAIL valid-offer: got 403` | Suspended creator, or the creator has not joined the default room |
| `FAIL valid-offer: got 409` | Something already publishes into that broadcast |
| `FAIL valid-offer: got 502` | The switch cannot reach mm-core to resolve the key |

## The fixture

[`offer.sdp`](offer.sdp) is a minimal sendonly offer: Opus audio and H.264
Constrained Baseline video (`profile-level-id=42e01f`,
`packetization-mode=1`; Constrained Baseline has no B-frames), matching the
encoder profile in [ingest.md](../ingest.md#encoder-profile). Its ICE
credentials and DTLS fingerprint are fixed placeholders, so no session it
opens ever connects. The script sends it with CRLF line endings whatever the
file's line endings are.
