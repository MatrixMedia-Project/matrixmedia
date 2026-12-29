---
"@matrixmedia/client": patch
"@matrixmedia/react": patch
---

Show H.264 broadcasts. mm-switch sends VP8 (apps, ads) and H.264 (encoders such as OBS) as two video tracks; `SwitchViewer` offered a single video transceiver, so an H.264 broadcast played as sound with a black picture. It now offers two, announces the track that carries pictures, and follows the `{"type":"codec",…}` message on `mm-control`. The `track` / `switchTrack` event for `video` can therefore come more than once per connection: a later one replaces the stream before it. `useViewer` hands over a new `mediaStream` then.
