# Publish into MatrixMedia in 15 minutes

This guide takes you from nothing to a live test stream published by your own
program. You mint a labelled key, then publish over WHIP: first with OBS, then
with the example bridge in
[`examples/plugin-whip-gateway/`](../../examples/plugin-whip-gateway/README.md).

Requires a MatrixMedia server with plugin contract v1.0: the server release
that contains migration V080 (v0.12.0 or later). The normative rules are in
[`contracts/plugin/v1/ingest.md`](../../contracts/plugin/v1/ingest.md)
and [`contracts/plugin/v1/keys.md`](../../contracts/plugin/v1/keys.md); this
guide only shows how to use them.

## What you need

- An account on a MatrixMedia server. In the commands below the server is
  `https://matrix.example.org`; use your own.
- A Matrix room you have joined, where the stream will appear. Nobody else may
  be live in that room while you test.
- For the bridge: Go 1.25 or newer, and ffmpeg with `libx264` and `libopus`.
  For the OBS path: OBS Studio 30 or newer.
- `curl` and `jq` for the optional command-line checks.

Set the server once:

```sh
MM_SERVER="https://matrix.example.org"
```

## 1. Find the two URLs

| What | URL |
| --- | --- |
| Dashboard | `$MM_SERVER/_mm/dashboard/` |
| WHIP endpoint | `$MM_SERVER/_mm/switch/whip` |

These are the paths of a standard install. If your operator uses a different
layout, ask them for the WHIP endpoint.

## 2. Get the room ID

You need the room's internal ID, which looks like `!AbCdEf123:example.org`
(not the `#alias`). In Element: open the room, then **Room settings →
Advanced → Internal room ID**.

You must have joined the room. The server checks this when you mint the key
and again each time a broadcast starts.

```sh
ROOM_ID='!AbCdEf123:example.org'
```

## 3. Mint a labelled key

A labelled key is a separate key for one tool. Give each tool its own key, so
you can revoke one without touching your OBS stream key or the other tools.

In the dashboard:

1. Sign in at `$MM_SERVER/_mm/dashboard/`.
2. Open **Profile** in the sidebar (the **My Profile** page,
   `$MM_SERVER/_mm/dashboard/creator/profile`) and choose the **Defaults**
   tab.
3. In the **Labelled keys** card, enter a label (for example `OBS bridge`),
   tick the scope `ingest.publish`, paste the room ID into **Room**, and
   leave **Expires** empty or pick a date.
4. Press **Create key** and copy the key. It starts with `mm_live_` and is
   shown once. If you lose it, rotate the key to get a new one.

Keep the key like a password: in a password manager or a file only you can
read. Never paste it into a URL, a chat or an issue.

<details>
<summary>The same with curl</summary>

The owner routes take your Matrix access token as a Bearer token. In Element:
**Settings → Help & About → Advanced → Access Token**. That token is your
whole Matrix login: use it only for this, and sign that session out
afterwards, which revokes it.

```sh
printf 'Matrix access token: '; stty -echo; read -r MATRIX_TOKEN; stty echo; echo

umask 077
http_code=$(curl -sS -o create-key.json -w '%{http_code}' \
  -X POST "$MM_SERVER/_mm/client/v1/creator/me/keys" \
  -H "Authorization: Bearer $MATRIX_TOKEN" \
  -H "Content-Type: application/json" \
  -d "$(jq -n --arg room "$ROOM_ID" \
        '{label: "OBS bridge", scopes: ["ingest.publish"], default_room_id: $room}')")
if [ "$http_code" = 201 ]; then
  jq -r .key create-key.json > mm_key.txt && rm create-key.json && echo "saved to mm_key.txt"
else
  echo "HTTP $http_code"; jq . create-key.json; rm create-key.json
fi
```

`mm_key.txt` now holds the key, readable only by you (mode 600, from
`umask 077`). Run this outside any git repository, or move the file out of
it. On failure the error body is printed instead (it never contains a key):
a `400` means a field is wrong (`message` says which); a `401` with
`"error": "MM_FORBIDDEN"` means you have not joined the room, the account is
suspended, or the `Authorization` header is missing; `"MM_INVALID_TOKEN"`
means the access token is not valid. See
[contract-reference.md](contract-reference.md#labelled-keys) for every case.

</details>

## 4a. Publish with OBS (fastest)

OBS 30 and newer speak WHIP natively.

1. **Settings → Stream:** Service **WHIP**, Server
   `https://matrix.example.org/_mm/switch/whip`, Bearer Token = your key.
2. **Settings → Output**, Output Mode **Advanced**, **Streaming** tab: video
   encoder x264 (or a hardware H.264 encoder), Rate Control CBR, Bitrate
   2500 Kbps, **Keyframe Interval 2 s**, CPU Usage Preset veryfast, Profile
   baseline, Tune zerolatency, x264 Options `bframes=0`. On a hardware
   encoder set **Max B-frames** to 0. OBS sends Opus audio over WHIP by
   itself.
3. Press **Start Streaming**. The stream is live in the key's room within a
   few seconds. **Stop Streaming** ends it.

The encoder rules are part of the contract: H.264 without B-frames, a
keyframe every 2 seconds, Opus audio. Viewers' players depend on them, and so
do recordings: a broadcast with B-frames is not recorded.

**To record your broadcasts**, turn on **Record my OBS broadcasts** in the
dashboard, below the stream keys (**Profile → Defaults**). It is off at first.
From then on the server starts a recording a few seconds after an encoder
connects with any of your keys, and gives it your default recording tier.
After the broadcast it shows as processing until its MP4 is ready. If a
broadcast could not be recorded, the same card says why.

## 4b. Publish with the bridge example

The bridge is a small program you can fork. `feed.sh` runs ffmpeg as the
encoder and sends RTP to the gateway on your machine; the gateway (Go, using
pion) does WebRTC and WHIP. It is also how you connect an RTMP-only encoder.

```sh
git clone https://github.com/MatrixMedia-Project/matrixmedia.git
cd matrixmedia/examples/plugin-whip-gateway
go build -o plugin-whip-gateway .
```

Terminal 1, the gateway:

```sh
export MM_WHIP_URL="https://matrix.example.org/_mm/switch/whip"
MM_KEY="$(cat /path/to/mm_key.txt)"   # or: printf 'MM_KEY: '; stty -echo; read -r MM_KEY; stty echo; echo
export MM_KEY
./plugin-whip-gateway
```

It prints `waiting for the feed`.

Terminal 2, a test pattern with a tone:

```sh
./feed.sh test
```

Within a few seconds the gateway prints `feed detected`, then
`live: forwarding the feed`. Press Ctrl-C in terminal 1 to end the broadcast.

To bridge OBS over RTMP instead, run `./feed.sh rtmp` and point OBS at
**Service: Custom…**, Server `rtmp://127.0.0.1:1935/live`, Stream Key `x`.
The [example README](../../examples/plugin-whip-gateway/README.md) covers
every option, the exit codes and an unattended restart loop.

Do not use ffmpeg's own WHIP output (`-f whip`) against MatrixMedia: it tries
only the first ICE candidate, and the media server advertises several, so it
often fails with "port unreachable". Use OBS, the gateway, or another client
with full ICE.

## 5. Check that it is live

Open the room in a MatrixMedia app or the web client: the stream tile shows
as live. Or ask the server, with `MATRIX_TOKEN` set as in step 3:

```sh
ROOM_ENC=$(jq -rn --arg r "$ROOM_ID" '$r|@uri')
curl -sS -H "Authorization: Bearer $MATRIX_TOKEN" \
  "$MM_SERVER/_mm/client/v1/rooms/$ROOM_ENC/streams" \
  | jq '.streams[0] | {id, status, host_user_id, started_at}'
```

While you publish, the newest stream has `"status": "active"`. After you stop,
it changes to `"ended"`.

## 6. Rotate or revoke

In the **Labelled keys** card:

- **Rotate** gives the key a new secret. A broadcast that is already live
  keeps running; the old secret fails on the next connect.
- **Revoke** disables the key. Again, a live broadcast keeps running until it
  reconnects. A revoked key stays in the list, and rotating it makes it
  active again with a new secret. Revoking a labelled key never affects your
  primary stream key or your other keys.

If a key leaks, revoke it, then end the broadcast it may still be feeding:
as the host, `POST $MM_SERVER/_mm/client/v1/streams/{stream_id}/end` (the
`id` from step 5; the web SDK's `endStream` and the room widget's
**End Stream** button make the same call). What a bridge sees when its
broadcast is ended this way is not specified in v1.0 yet; a bridge must not
publish again in a tight loop after its connection is closed.

## When it does not work

The WHIP endpoint answers with a status code; the gateway prints it with a
hint.

| Status | Meaning | What to do | Retry? |
| --- | --- | --- | --- |
| `401` | The key was not accepted. Unknown, revoked, rotated, expired and wrong-scope keys all look the same, on purpose. A primary stream key without a default room also gets `401`. | Check the key in the dashboard; rotate it if unsure. Make sure it has `ingest.publish`. | No |
| `403` | The key is valid but may not go live: the account is suspended, it has not joined the key's room, or the room's stream-host allow-list leaves it out. | Join the room, ask the room owner to allow you, or ask the operator. | No |
| `404` | Wrong WHIP URL. | Use `$MM_SERVER/_mm/switch/whip`. | No |
| `409` | Something is already publishing to this broadcast: another encoder, the app, or a dropped connection the server has not timed out yet (it does so about 8 s after the connection goes quiet). | Stop the other publisher, or wait about 10 s. | Yes, after a pause |
| `415`, `400` | The request was not a valid SDP offer. | A client bug; use OBS or the gateway. | No |
| `500` | The media server could not set up the connection. | Retry later. | Yes, with a growing pause |
| `502` | The server could not check the key or start the broadcast, for example because someone else is live in that room. | Retry later; check the room. | Yes, with a growing pause |
| `503` | The operator turned WHIP ingest off on this server (`{"error":"whip ingest disabled"}`). | Stop, and tell the creator to ask the operator. | No |

If the POST succeeds but the media never connects, outbound UDP to the server
is blocked (a firewall or VPN). WebRTC media needs UDP.

## Rules your plugin must keep

- Send the key only as `Authorization: Bearer <key>`. Never in a URL (the
  `/whip/<key>` form exists for old encoders and leaks the key into proxy
  logs), never in a log line.
- The server stores only a hash of each key and shows it once. Your plugin
  keeps it in its environment, a secret store, or a file only its owner can
  read (mode 600) outside any repository, and never in a log.
- Never call `/_mm/internal/*`. Those routes are between MatrixMedia's own
  services and are not part of the plugin contract.
- End a broadcast with `DELETE` on the session URL:
  `$MM_SERVER/_mm/switch` + `Location`, which is the WHIP endpoint + `/` +
  the session id ([ingest.md](../../contracts/plugin/v1/ingest.md#session-url)).
  Treat `404` as already ended.

Next: [contract reference](contract-reference.md) ·
[versioning](versioning.md) · [all plugin docs for AI assistants](llms.txt)
