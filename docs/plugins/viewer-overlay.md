# Embed a live stream on a web page

> This page covers the `<mm-stream>` embed only. Plugin overlays do not exist
> yet; the file keeps its name so existing links still work.

Viewer plugins put MatrixMedia streams in front of people outside the
MatrixMedia apps. Today that means the `<mm-stream>` custom element: one tag
that plays a room's live stream on any web page.

The normative rules are in
[`contracts/plugin/v1/widget.md`](../../contracts/plugin/v1/widget.md).

## What is available

| Surface | Status |
| --- | --- |
| `<mm-stream>` embed (package `@matrixmedia/widget`, source in [`web/packages/mm-widget/`](../../web/packages/mm-widget/README.md)) | Available. Build it from the repository; it is not published to npm yet. |
| The in-room Matrix widget that the MatrixMedia server serves for Element | Available, run by the server; nothing to build. |
| Overlays for plugins (an OBS browser source or a custom alert page fed by a plugin token) | **Not yet available.** Not part of plugin contract v1.0. |

MatrixMedia has its own OBS alert overlay for creators (dashboard →
**Overlay**). Its token and event stream are internal to that feature, not a
plugin API, and may change without notice. Do not build on them.

## 1. Build the element

You need Node.js 20 or newer.

```sh
git clone -b development https://github.com/MatrixMedia-Project/matrixmedia.git
cd matrixmedia/web
npm ci
npm run build --workspace=packages/client
npm run build:lib --workspace=packages/mm-widget
```

This page describes the `development` branch, which you get with
`-b development` until the next release; after that, the default branch
(`main`) matches it and `-b development` can go.

This writes two bundles to `web/packages/mm-widget/dist-lib/`:

| File | Use |
| --- | --- |
| `mm-stream.umd.js` | Self-contained. Load it with a `<script>` tag. |
| `index.js` | ES module for bundlers. Your app provides its dependencies (Solid, LiveKit, hls.js, `@matrixmedia/client`). |

Loading either one registers the `<mm-stream>` element.

## 2. Allow your page's origin

The element calls the MatrixMedia server from your page, so the server must
allow your page's origin (for example `https://example.com`). The operator
adds it to the server's CORS allow-list: the `server.cors_origins` setting in
the Operator Console, or `MM_CORS_ORIGINS`. Without it, the browser blocks the
calls and the player stays empty.

## 3. Get a session token

The `token` attribute is a MatrixMedia session token for the account that
watches. You get one by exchanging a Matrix OpenID token for it. The OpenID
token proves who the user is without handing over their Matrix login. It
always comes from the viewer's own homeserver, which need not be the
MatrixMedia server's.

mm-core has two routes that exchange it, each returning a session token that
lasts 900 seconds ([widget.md](../../contracts/plugin/v1/widget.md#the-token)):

| Route | Body | When to use it |
| --- | --- | --- |
| `POST /_mm/client/v1/auth/token` (in the [OpenAPI description](../../contracts/api/mm_api_v1.yaml); what `<mm-stream>` and the web SDK use) | `{"openid_token": <the whole OpenID token object>}` | Always. Accepts accounts on the MatrixMedia server's own homeserver, and on other homeservers when the server federates with them. Also returns `refresh_token`. |
| `POST /_mm/widget/v1/session` | `{"openid_access_token": "<access_token>"}` | Not on a standard install: its proxy does not route `/_mm/widget/` to mm-core. Accepts only accounts on the MatrixMedia server's own homeserver, and returns no refresh token. |

From a shell, for testing:

```sh
MM_SERVER="https://matrix.example.org"          # the MatrixMedia server
MATRIX_HOMESERVER="https://matrix.example.org"  # the viewer's own homeserver
MATRIX_USER='@viewer:example.org'
printf 'Matrix access token: '; stty -echo; read -r MATRIX_TOKEN; stty echo; echo

# 1. Ask the viewer's homeserver for a short-lived OpenID token (it proves identity, nothing more).
umask 077
curl -sS --fail -X POST \
  -H "Authorization: Bearer $MATRIX_TOKEN" -H "Content-Type: application/json" -d '{}' \
  "$MATRIX_HOMESERVER/_matrix/client/v3/user/$(jq -rn --arg u "$MATRIX_USER" '$u|@uri')/openid/request_token" \
  > openid.json

# 2. Exchange it for a MatrixMedia session token.
curl -sS --fail -X POST -H "Content-Type: application/json" \
  -d "$(jq '{openid_token: .}' openid.json)" \
  "$MM_SERVER/_mm/client/v1/auth/token" > session.json
rm openid.json
jq '{user_id, expires_in}' session.json   # the token itself is .mm_token
```

The response holds `mm_token` (the value for `token`), `refresh_token`,
`user_id` and `expires_in` (seconds). In a web app, do the same with the
SDK's `exchangeOpenIdToken` (see
[the web SDK auth model](../web-sdk/getting-started.md#auth-model)), and get a
new token, or refresh it with `POST /_mm/client/v1/auth/refresh`
`{"refresh_token": "..."}`, before it expires.

The session token is a credential for that account: anyone who can read your
page can use it until it expires. Mint a fresh one per visitor or session on
your own server. Never hard-code one in a public page, and never put a Matrix
access token in `token`.

## 4. Embed it

```html
<script src="/assets/mm-stream.umd.js"></script>

<mm-stream
  room="!AbCdEf123:example.org"
  server="https://matrix.example.org"
  token="SESSION_TOKEN_FROM_STEP_3"
></mm-stream>
```

| Attribute | Meaning |
| --- | --- |
| `room` | Matrix room ID of the stream, e.g. `!AbCdEf123:example.org`. |
| `server` | The MatrixMedia server's base URL, e.g. `https://matrix.example.org`. |
| `token` | The MatrixMedia session token from step 3. |

These three attributes are the frozen attribute set of contract v1. New
attributes may be added in a later minor version; none of these will change
meaning within v1.

Check that the element exists before you use it, never the browser's user
agent:

```js
if (customElements.get('mm-stream')) {
  // the bundle loaded and registered the element
} else {
  // show a link to the stream instead
}
```

## Writing your own player

If you play MatrixMedia streams without `<mm-stream>`, read the dual-codec
requirement in
[`contracts/plugin/v1/widget.md`](../../contracts/plugin/v1/widget.md) first:
a viewer negotiates two video transceivers and follows the server's
`mm-control` codec messages.

Next: [contract reference](contract-reference.md) ·
[chat bots](chat-bot.md) · [all plugin docs for AI assistants](llms.txt)
