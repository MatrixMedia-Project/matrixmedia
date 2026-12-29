# Widget (Class B, embed): `<mm-stream>` and switch viewers

Part of `plugin-contract v1.0` ([README](README.md)). Normative with this
page: the `JoinStreamResponse` schema and the `/auth/token` route in
`contracts/api/mm_api_v1.yaml`. Written from:
`web/packages/mm-widget/src/mm-stream.element.ts`,
`web/packages/mm-widget/README.md`, `crates/mm-api/src/widget.rs`,
`services/mm-switch/viewer.go` and `services/mm-switch/live_captions.go`.

Class B in v1.0 is the embed: a web page shows a MatrixMedia stream with one
element. Standalone overlays are not part of this pack.

## `<mm-stream>`

The package `@matrixmedia/widget` (Apache-2.0, source in
`web/packages/mm-widget/`) registers the custom element `<mm-stream>` when it
is loaded, as a UMD script or an ES module import. The element renders the
MatrixMedia widget inside its shadow root. The package is not published to
npm yet: build it with `npm run build:lib` in that directory and serve
`dist-lib/mm-stream.umd.js` (UMD) or `dist-lib/index.js` (ES module)
yourself.

```html
<script src="/assets/mm-stream.umd.js"></script>

<mm-stream
  room="!abc:matrix.example.com"
  server="https://matrix.example.com"
  token="<MM session token>"
></mm-stream>
```

### Attributes (frozen for v1)

| Attribute | Meaning |
| --- | --- |
| `room` | Matrix room id of the stream |
| `server` | Base URL of the MatrixMedia server (mm-core) |
| `token` | An MM session token for the viewer. With it the element skips the Matrix widget OpenID handshake |

These three names and meanings are frozen for every v1.x. A later v1.x may
add optional attributes; it will not remove or rename these or change what
they mean.

### Events

In v1.0 the element dispatches no DOM events. Declared stream-state events
would be an additive v1.x change. Until then, read `dev.matrixmedia.stream`
or the REST API ([events.md](events.md)).

### The token

An MM session token is exchanged from a Matrix OpenID token, which the
viewer's own homeserver issues
(`POST /_matrix/client/v3/user/{userId}/openid/request_token` there):

```text
POST {server}/_mm/client/v1/auth/token   {"openid_token": <the whole OpenID token object>}
→ 200 {"mm_token": "...", "refresh_token": "...", "user_id": "@viewer:example.org", "expires_in": 900, ...}
```

This is the route in `contracts/api/mm_api_v1.yaml` and the one
`<mm-stream>` itself uses (`web/packages/mm-widget/src/auth/WidgetAuth.ts`).
It accepts accounts on the MatrixMedia server's own homeserver, and on other
homeservers when the server federates with them.

mm-core also serves `POST {server}/_mm/widget/v1/session` with
`{"openid_access_token": "<access_token>"}` (`crates/mm-api/src/widget.rs`;
not in the OpenAPI YAML). It checks the token against the server's own
homeserver only and returns no refresh token, and the reference deployment's
proxy does not route `/_mm/widget/*` to mm-core. Do not build on it.

The token is that viewer's identity and lasts 900 s. Mint it per viewer;
never put one user's token into a page other people load.

### Feature detection

Feature-detect, never sniff the user agent:

- `customElements.get('mm-stream')` tells you the element is registered;
- `RTCRtpReceiver.getCapabilities('video')` tells you whether the browser
  decodes H.264 and VP8;
- `plugin-capabilities` ([keys.md](keys.md#capabilities)) tells you what the
  server offers. It is available from the server release that contains
  migration V080 (on `development` now, not yet in a tagged release); an
  older server answers `404`.

`@matrixmedia/client` and `@matrixmedia/react` are libraries for consuming
MatrixMedia. They have no extension points and load no third-party code; they
are not a plugin host.

## Switch viewers: the dual-codec rule

A player that plays a broadcast straight from mm-switch, without
`<mm-stream>`, joins the stream through mm-core (`POST
/_mm/client/v1/streams/{stream_id}/join`), takes `switch_url`,
`switch_viewer_id`, `switch_viewer_token` and `switch_source_id` from the
answer, and posts a WebRTC offer to `POST {switch_url}/api/viewers/offer`.
The switch sends **two video tracks**: one VP8 (ads, app publishers) and one
H.264 (encoders publishing over WHIP). Its own code (`viewer.go`) makes these
rules:

1. **Create the `mm-control` data channel before `createOffer`.** The label
   must be exactly `mm-control`.
2. **Offer three recvonly transceivers: audio, then video, then video.** SDP
   can only announce a track bound to an offered transceiver. With one video
   transceiver the second track is never announced and its video is dropped
   without an error: an H.264 encoder broadcast then plays as audio only.
3. **Set no codec preferences.** The switch binds its two video tracks in
   order; `mm-control` tells you which one is live.
4. **Finish ICE gathering before the POST.** The switch does not trickle.

### `mm-control` messages

JSON text messages from the switch:

| Message | Meaning |
| --- | --- |
| `{"type":"codec","video":"VP8"}` or `"H264"` | The live video moved to that codec's track (for example a VP8 ad handing off to an H.264 programme). Render that track. Not sent on first start, nor while the codec stays the same |
| `{"type":"ended","source":"stream-<id>"}` | The broadcast is over |
| `{"type":"move","source":"stream-<id>","reason":"..."}` | This node is letting you go while the broadcast continues: join again |
| `{"type":"caption","segments":[...]}` | Live caption segments |

Ignore any other type. A control channel that opened and then closed means
the source is gone, unless a `move` came first.

The first codec is not announced. Only the live track gets packets, so show the
video track that fires `unmute` first, then follow `codec`.

### Reference

The web SDK's `SwitchViewer` (`web/packages/client/src/webrtc/SwitchViewer.ts`)
and the Flutter SDK's web path
(`sdks/flutter/matrixmedia_flutter/lib/src/webrtc_platform_web.dart`) follow
these rules. Older builds of the web SDK offer one video transceiver and play an
H.264 broadcast as audio only.
