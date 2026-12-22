---
"@matrixmedia/client": patch
---

`adDecision()` gives an ad's `clickThroughUrl` only when it is an absolute `https` link, else null.
