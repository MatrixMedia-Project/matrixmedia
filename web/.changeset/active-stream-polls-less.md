---
"@matrixmedia/react": patch
---

`useActiveStream` asks less often: once a minute in a hidden tab, at once when the tab is visible again, never while a request is still running, and with a random part in each wait.
