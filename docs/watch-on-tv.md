# Watching on a TV with Google Cast

Somebody who watches a live broadcast in the app sends it to a TV in the same Wi-Fi, and the TV plays it by
itself: it gets picture and sound straight from this server. The phone can be locked, or used for the comments.

**It is off at first.** And it needs an app that was built for your server: see [below](#what-you-need).

| Setting (Operator Console → System → Settings → Streaming) | |
|---|---|
| `tv.enabled` | On or off, counts at once. Switching it off stops every TV that plays |
| `tv.cast_app_id` | The number of your TV page at Google |

## What works

| | |
|---|---|
| Broadcasts from a phone | yes, about 0.3 seconds behind |
| Broadcasts from OBS | not yet. The apps show no TV button there |
| Encrypted broadcasts | no |
| TVs | those with Google Cast. A TV without it needs an app of its own, and there is none yet |
| Ads, live captions, comments on the TV | no |
| People with a share link | not yet |

Each person has one TV at a time. It sits on the seat the person has in the broadcast, so it takes no second one.

## Who can watch

A TV gets nothing by being a TV. The page on it makes a secret, and the phone of a signed-in person approves that
secret's fingerprint, for one broadcast. The server asks the same as when that person joins. Whoever loses the right to
watch, because they were banned, left the channel, or their subscription ended, loses the TV like the phone: the server
looks every ten seconds.

The person can stop the TV from each of their devices. Nobody can keep them from approving the TV of a friend.

## What you need

Google ties a number to one web address, and the number is built into the app. The number of another server does not
work for yours, and the apps from the stores only open the TV page of the project's own server.

1. In [Google's Cast console](https://cast.google.com/publish) (a one-time fee of 5 US dollars), add a *Custom Receiver*
   with the address `https://matrix.<your domain>/_mm/tv/`. Until you publish it, only TVs work that you register there.
2. Build the Android app with your number.
3. Put the number into `tv.cast_app_id` and switch `tv.enabled` on.

The TV has to reach your server like every viewer: the web address over https, and the media server's UDP port.

**With a proxy of your own in front of MatrixMedia:** `/_mm/tv/` goes to the same place as `/_mm/viewer/`. The
installer's own proxy gets the rule with the upgrade. If you have edited the `nginx.conf` of mm-web yourself, take the two
`/_mm/tv` rules over from `deploy/templates/nginx.tmpl.conf`; `mmctl smoke` warns when the page is missing.

## When something does not work

| You see | It is |
|---|---|
| No TV button | `tv.enabled` is off, the number differs from the app's, the broadcast comes from OBS, or it has just begun |
| The TV shows a logo and goes back after two minutes | The phone could not have it approved. Is the phone's network there? |
| "Connecting again…" that stays | The TV cannot reach the media server over UDP. Another device in the same Wi-Fi shows whether that is the network |

For Prometheus: `mm_tvs_playing`, `mm_tv_approvals_total`, `mm_tv_refusals_total` by reason, and `mm_tv_cutoffs_total`.
The routes are in `contracts/api/mm_api_v1.yaml`, tag `tv`.
