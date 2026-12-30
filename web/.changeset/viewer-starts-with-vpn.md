---
"@matrixmedia/client": patch
---

`SwitchViewer` gathers network addresses for 3 seconds at most (`SWITCH_GATHER_TIMEOUT_MS`) and then sends its offer with those it has. Firefox on a computer with a VPN or a virtual machine could wait 12 seconds for answers that never come, and nothing was shown in that time. A `disconnect()` during that wait now ends the `connect()` without sending an offer.
