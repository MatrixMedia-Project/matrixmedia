---
"@matrixmedia/client": patch
---

`StreamSummary` now exposes `allowLightningTips` (from the server's `allow_lightning_tips`). It is `false` when the host turned "Allow Lightning tips" off at go-live, and the server then refuses a Lightning donation for that stream, so don't offer it. It is `undefined` against older servers, which means allowed.
