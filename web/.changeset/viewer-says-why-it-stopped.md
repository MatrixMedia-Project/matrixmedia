---
"@matrixmedia/client": minor
"@matrixmedia/react": minor
---

Tell a hangup without a word from the end of a stream. mm-switch hangs up like that on whoever may not watch any more, and a lost network looks the same. `StreamViewer` now emits `dropped` after `disconnected`, and has `reconnect()`: one fresh join from the `rejoin` option and a connection to the node it names. It rejects with the join's own error, which says whether the viewer may go on (`MMError.serverCode`: `MM_NOT_FOUND`, `MM_FORBIDDEN`, `MM_CONTENT_GATED`, …). The viewer does not call it by itself. The `ended` event of `SwitchViewer` carries `{ announced }`: true when mm-switch said that the stream is over, false when it only hung up.
