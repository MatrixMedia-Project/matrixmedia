---
"@matrixmedia/client": patch
"@matrixmedia/react": patch
---

The mm-switch viewer comes back after a lost connection. A short network drop, or a restart of mm-switch, used to end in `disconnected`. Now `StreamViewer` (and `useViewer` / `<MMViewer viewerOptions>`) reconnects by itself when it has the `rejoin` option: `reconnecting`, `lost`, `reconnected`. It first offers the join it already has, which keeps the viewer's seat, and calls `rejoin` only when that join's token has ended. The waits grow and have a random part, the tries last about two minutes, and the next try starts at once when the browser is online again.

In a full stream it asks again every 30 seconds for two minutes (new event `full`). Any other refusal is never retried, after a loss or after a move: the viewer emits `disconnected` and `error` with the new `StreamReconnectError` (`reason`: `refused`, `payment`, `full` or `gave-up`). `autoReconnect: false` switches this off.

`StreamViewer` and `SwitchViewer` also have the new events `paused` and `resumed`, and `StreamViewer` has `ended` when the server says that the stream is over. `SwitchViewer` has `interrupted`, `restored` and `lost`, and a failed offer rejects with `SwitchOfferError` (`status`, `serverCode`).

`publicJoinStream()` takes the `switchViewerToken` of the last join as a fourth argument and sends it as `viewer_token`, so that a server that knows the field can free the old seat.

Changed: `SwitchViewer` emits `ended` only when mm-switch says so. When mm-switch hangs up without a message, it now emits `lost` and `disconnected`.

The offer to mm-switch no longer waits until the browser has finished gathering ICE candidates, which can take 40 seconds when one network interface cannot reach the STUN server. It goes out after 3 seconds at most, or 8 seconds when a TURN server is configured and its relay candidate is not there yet.
