# Example plugin: WHIP ingest gateway

A complete, forkable ingest plugin for MatrixMedia. It takes a live feed (from
OBS over RTMP, or a built-in test pattern) and publishes it to a MatrixMedia
server over WHIP (RFC 9725) with a creator's ingest key.

The normative rules are in the plugin contract:
[`contracts/plugin/v1/ingest.md`](../../contracts/plugin/v1/ingest.md) and
[`contracts/plugin/v1/keys.md`](../../contracts/plugin/v1/keys.md). Requires a
MatrixMedia server with plugin contract v1.0 (the server release that
contains migration V080: on `development` now, not yet in a tagged release)
for labelled keys; the creator's primary stream key works on any server with
WHIP ingest.

## How it works

```
OBS ──RTMP──▶ feed.sh (ffmpeg: H.264 without B-frames, keyframe every 2 s, Opus)
                 │  RTP to 127.0.0.1:5004 (video) and 127.0.0.1:5006 (audio)
                 ▼
              gateway (Go + pion: ICE, DTLS-SRTP, NACK, RTCP)
                 │  WHIP: POST SDP offer, Authorization: Bearer <key> → 201 + Location
                 ▼
              MatrixMedia media server → viewers
```

| File | What it does |
| --- | --- |
| `feed.sh` | POSIX sh. Runs ffmpeg as the encoder only: it never sees the key. |
| `main.go` | The gateway. Waits for the feed, publishes over WHIP, forwards RTP, ends the broadcast with `DELETE`. |
| `go.mod`, `go.sum` | Pins `github.com/pion/webrtc/v4` v4.2.11. |

Why not ffmpeg's own WHIP output (`-f whip`)? ffmpeg 8.1's WHIP muxer tries
only the first ICE candidate. A server that advertises several candidates,
as MatrixMedia's media server does, then often fails with "port unreachable".
pion runs full ICE, like OBS and the MatrixMedia apps.

The gateway does not publish until video arrives, because a successful publish
makes the creator go live in the key's room. When the feed stops for
`IDLE_TIMEOUT` seconds, or you press Ctrl-C, it sends `DELETE` and the
broadcast ends.

## Requirements

- An ingest key: `mm_live_` followed by 64 hex characters. To mint one, see
  [Publish into MatrixMedia in 15 minutes](../../docs/plugins/getting-started-ingest.md).
- Go 1.25 or newer.
- ffmpeg with `libx264` and `libopus` (any recent release; check with
  `ffmpeg -hide_banner -encoders | grep -E 'libx264|libopus'`).
- Outbound HTTPS and UDP to the server. WebRTC media goes over UDP.

## Run it

Build the gateway:

```sh
cd examples/plugin-whip-gateway
go build -o plugin-whip-gateway .
```

Terminal 1, the gateway. Read the key without echoing it, so it stays out of
your shell history and your screen:

```sh
export MM_WHIP_URL="https://matrix.example.org/_mm/switch/whip"
printf 'MM_KEY: '; stty -echo; read -r MM_KEY; stty echo; echo
export MM_KEY
./plugin-whip-gateway
```

Terminal 2, a test pattern with a 440 Hz tone:

```sh
./feed.sh test
```

The gateway prints `live: forwarding the feed` within a few seconds. The
broadcast now shows as live in the key's room. Press Ctrl-C in terminal 1 to
end it.

`MM_WHIP_URL` is the server's full WHIP endpoint, ending in `/whip`. On a
standard install it is the address you use for MatrixMedia plus
`/_mm/switch/whip`. For example, if your dashboard is at
`https://matrix.example.org/_mm/dashboard/`, use
`https://matrix.example.org/_mm/switch/whip`. (The conformance script's
`MM_SWITCH_URL` is different: the base without `/whip`.)

### With OBS over RTMP

Run `./feed.sh rtmp` instead of `./feed.sh test`, then in OBS go to
**Settings → Stream**, choose **Service: Custom…**, and enter:

- **Server:** `rtmp://127.0.0.1:1935/live`
- **Stream Key:** `x` (this local name is not a secret; the MatrixMedia key
  stays with the gateway)

Start streaming in OBS. The gateway goes live when the video arrives.

OBS 30 or newer can also publish to MatrixMedia directly with its own WHIP
output (Service: WHIP, the same `MM_WHIP_URL`, the key as the Bearer Token).
This gateway is for encoders that only speak RTMP, and as a template for your
own plugin.

## Configuration

Gateway (`plugin-whip-gateway`):

| Variable | Required | Default | Meaning |
| --- | --- | --- | --- |
| `MM_WHIP_URL` | yes | | The full WHIP endpoint, ending in `/whip` (for example `https://matrix.example.org/_mm/switch/whip`). Must be `https://` (plain `http://` only for localhost). Must not contain a key, a query string or a user name. |
| `MM_KEY` | yes | | Ingest key. Sent only as `Authorization: Bearer`, never printed. |
| `VIDEO_PORT` | no | `5004` | Local UDP port for H.264 RTP. |
| `AUDIO_PORT` | no | `5006` | Local UDP port for Opus RTP. At least 2 away from `VIDEO_PORT`, because ffmpeg sends RTCP to port+1. |
| `IDLE_TIMEOUT` | no | `15` | Seconds without video before the gateway ends the broadcast and exits. |

Encoder (`feed.sh rtmp|test`):

| Variable | Default | Meaning |
| --- | --- | --- |
| `VIDEO_PORT`, `AUDIO_PORT` | `5004`, `5006` | Must match the gateway. |
| `RTMP_HOST` | `127.0.0.1` | Address the RTMP listener binds. Set `0.0.0.0` for an encoder on another machine; anyone who can reach the port can then publish through your key. |
| `RTMP_PORT`, `RTMP_APP`, `RTMP_NAME` | `1935`, `live`, `x` | The RTMP address OBS connects to. |
| `LOOP` | `0` | `1` = in `rtmp` mode, listen again after the encoder disconnects. |
| `FPS` | `30` | Output frame rate. The keyframe interval is `2 × FPS` frames (2 s). |
| `HEIGHT` | `720` | Output height. The width follows the aspect ratio. |
| `VIDEO_BITRATE` | `2500k` | H.264 bitrate. |
| `FFMPEG` | `ffmpeg` | ffmpeg binary. |
| `LOGLEVEL` | `warning` | ffmpeg log level (`-loglevel`). |

The encoder settings follow the ingest contract: H.264 Constrained Baseline,
no B-frames (`-bf 0`), a keyframe every 2 s (`-g`, `-keyint_min`,
`-sc_threshold 0`), Opus at 48 kHz. RTP packets are capped at 1200 bytes so
they still fit the network MTU after encryption.

## Exit codes

| Code | Meaning | What to do |
| --- | --- | --- |
| 0 | Stopped by Ctrl-C/SIGTERM, or the feed stopped. The broadcast was ended. | Nothing. |
| 1 | Internal error. | Report it with the log. |
| 2 | Configuration or local setup error (a missing variable, a port in use). | Fix the message's cause and run again. |
| 3 | The server refused the publish: `401` key not accepted, `403` account suspended, not in the key's room, or not on the room's stream-host allow-list, `404` wrong URL, `400`/`415`, `503` WHIP switched off by the operator (every `503`), or a redirect. | Retrying will not help. Fix the key, the URL, or ask the operator. |
| 4 | Temporary failure: network error, `409` another publisher is live, `502`, other `5xx`, or the media connection failed. | Retry after a pause. |

The server answers every key problem with the same `401`, on purpose: unknown,
revoked, rotated, expired and wrong-scope keys look alike, so the gateway
cannot tell you which one it is. Check the key in the dashboard.

## Restart on disconnect (optional)

The gateway handles one broadcast and exits. If the encoder reconnects within
`IDLE_TIMEOUT` seconds, the broadcast simply continues: the gateway keeps the
RTP sequence numbers and timestamps continuous across encoder restarts. To
keep a bridge running unattended, let `feed.sh` listen again after OBS
disconnects, and restart the gateway only when that can help:

```sh
# terminal 2
LOOP=1 ./feed.sh rtmp
```

```sh
# terminal 1: MM_WHIP_URL and MM_KEY exported as above. The parentheses run
# the loop in a subshell, so Ctrl-C and errors end the loop, not your shell.
(
  trap 'exit 130' INT TERM
  pause=5
  while :; do
    rc=0
    ./plugin-whip-gateway || rc=$?
    case $rc in
      0) pause=5 ;;       # the feed stopped: wait for the next feed
      4) ;;               # a temporary failure: wait, longer each time
      *) exit "$rc" ;;    # configuration error or refused publish: fix it first
    esac
    sleep "$pause"
    if [ "$rc" -eq 4 ] && [ "$pause" -lt 300 ]; then pause=$((pause * 2)); fi
  done
)
```

After each temporary failure the pause doubles (5 s, 10 s, … up to 320 s),
so a broadcast that keeps failing (for example against a server that keeps
answering `502`) is not retried in a tight loop.

## Security notes

- The key travels only in the `Authorization: Bearer` header of the WHIP
  `POST`. The `DELETE` needs no key: the session URL itself is the
  permission, so the gateway never logs it. The key is never printed, never
  put in a URL, and never passed to ffmpeg.
- The gateway refuses plain `http://` except for localhost, refuses an
  `MM_WHIP_URL` that contains a key, and never follows redirects, so the key
  is sent only to the URL you set.
- The RTMP listener has no password. Keep `RTMP_HOST=127.0.0.1` unless the
  encoder is on another machine on a network you trust.
- Give the gateway its own labelled key (scope `ingest.publish`). Revoking it
  then affects only the gateway, and your OBS stream key keeps working. It
  stops the gateway's next publish, not a broadcast that is already live: if
  the key leaked, also end that broadcast as the host
  ([keys.md](../../contracts/plugin/v1/keys.md#rules-for-every-key)).

## Session URL detail

The contract's rule is: session URL = `{switch}` + `Location`, where
`{switch}` is the media server's base URL with its path prefix
([ingest.md](../../contracts/plugin/v1/ingest.md#session-url)). The server
answers `Location: /whip/<session-id>`, so with
`MM_WHIP_URL=https://matrix.example.org/_mm/switch/whip` that is
`https://matrix.example.org/_mm/switch/whip/<session-id>`. The gateway builds
the same URL as `MM_WHIP_URL` + `/<session-id>` (`sessionURL` in `main.go`);
the two rules are equivalent. Do not resolve `Location` per RFC 3986 against
the host (`https://matrix.example.org/whip/<id>`): in v1.0 the media server
leaves its `/_mm/switch` prefix out of `Location`, a known issue, and that
URL misses it. If the `DELETE` fails anyway, the server still ends the
broadcast a few seconds after the gateway closes the connection.

## Check your setup without media

The plugin contract's conformance script tests the WHIP endpoint and a key
with `curl` only. From the repository root:

```sh
MM_SWITCH_URL="https://matrix.example.org/_mm/switch" \
MM_TEST_KEY="$(cat /path/to/mm_key.txt)" \
  sh contracts/plugin/v1/conformance/run.sh
```

`MM_SWITCH_URL` is the switch's base URL, without the `/whip` that ends
`MM_WHIP_URL`.

A full run briefly starts and ends a broadcast in the key's room. Run it
first if the gateway reports a `401`, `403` or `404` you cannot explain. See
[`contracts/plugin/v1/conformance/README.md`](../../contracts/plugin/v1/conformance/README.md)
for every check and exit code.
