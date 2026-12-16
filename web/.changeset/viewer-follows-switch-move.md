---
"@matrixmedia/client": patch
"@matrixmedia/react": patch
---

Follow mm-switch's "move". A media node may let its viewers go while the stream is still live (a relay is drained, or relay delivery stops): it sends `{"type":"move",…}` on the `mm-control` channel and hangs up. The SDK used to read that hangup as the stream ending and left the viewer disconnected. Now `SwitchViewer` and `StreamViewer` emit a `moved` event (payload `SwitchMoveEvent`: `source`, `reason`), and the hangup after a move is no longer reported as `ended`. Give `StreamViewer` (or `useViewer` / `<MMViewer viewerOptions>`) the new `rejoin: () => Promise<JoinStreamResponse>` option and it fetches a fresh join and reconnects by itself — `moved`, `reconnecting`, `reconnected` — at once, then with a short backoff, at most four tries; when they run out it emits `disconnected` and `error`. Without `rejoin` a move ends in `moved` then `disconnected`. A stream that really ended is never rejoined. `useViewer` hands over a new `mediaStream` after a move instead of appending to the old one.
