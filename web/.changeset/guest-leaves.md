---
"@matrixmedia/client": minor
---

Add `MMClient.publicLeaveStream(streamId, viewerToken)`: a share-link viewer gives their seat back, so that somebody else can have it at once. The viewer token is the `switchViewerToken` of their `publicJoinStream`. With `{ closing: true }` the browser takes the request over at once (`navigator.sendBeacon`), so it can be sent from `pagehide`. Without it, the server frees the seat about five minutes after the viewer is gone; until now it was taken until the broadcast ended.
