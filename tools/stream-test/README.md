# Stream test

Plays real streams through a real MatrixMedia server and watches them in real browsers. The other
tests look at one part each; this one finds what goes wrong between them.

| Step | Good only if |
| --- | --- |
| Start both browsers | both can receive H.264. Firefox on Linux fetches that part from the network about a minute after its first start, so the test waits for it |
| Start the all-in-one image | it is healthy within 90 s |
| Go live like a phone | Chrome's test camera (VP8, Opus) is connected to the media server, published the way the apps do |
| Go live like OBS | ffmpeg's H.264 is accepted with a new stream key over WHIP (`examples/plugin-whip-gateway`) |
| Watch both in Chrome and in Firefox, on the viewer page, with a share link | within 15 s pictures are decoded, the picture on the page changes, and there is sound |
| Record both for 10 s, then end them | all four pages say that the stream ended |
| Play both recordings | the MP4 plays with picture and sound, has at least half of its pictures and stands still for 2 s at most, and its file is refused (403) without the signed link |

## Run it

Needs Node 22, Docker, Chrome and Firefox. About a minute; the first run also prepares the image.

```sh
node tools/stream-test/stream-test.mjs
```

| Option | Meaning |
| --- | --- |
| `--image IMAGE` | the all-in-one image to test (default: `:dev`, the newest from `development`) |
| `--viewer DIR` | use this built viewer page (`web/packages/mm-viewer/dist`, built with `--base=/_mm/viewer/`) instead of the image's own |
| `--core FILE`, `--fakestripe FILE`, `--switch FILE` | the same for the programs `mm-server`, `mm-fakestripe` and `mm-switch`, built for Linux |
| `--server URL`, `--whip URL`, `--network NAME` | use the server at this address, set up by the installer on this machine, instead of starting the image. Its certificate may be self-signed, and sign-up has to be open. OBS streams from a container in the Docker network `NAME` to the `--whip` address, which has to be `https` or this very container (`container:…` and `127.0.0.1`) |
| `--live-only` | go live like a phone and like OBS and end it, without watching or recording |
| `--repeat N` | so many times, each on a new server; stops at the first failure |
| `--out DIR` | where pictures, recordings and logs go (default `stream-test-out`) |

It uses the ports 18008 (TCP) and 50100 (UDP), so only one can run on a machine at a time. The
server, its data and both browser profiles are removed at the end.

In CI it runs after each merge into `development`: `allinone-image.yml` publishes the `:dev` image
only after it has played these streams, and `real-install.yml` plays them through a server that the
installer has just set up. `stream-test.yml` runs the test 20 times for a pull request that changes
it. For a pull request that changes the server or the viewer page, `stream-changed.yml` puts the
changed parts into the newest image and plays a stream through that.

## What it does not cover

The iPhone and Android apps, the OBS program itself, Safari, browsers that cannot receive H.264,
viewers behind a VPN or a strict network, many viewers at once, and payments.

## When it is red

Every step prints a line, and a failed step does not stop the others. Look at the pictures of the
pages and at `server.log` first. Do not simply start it again: either the server is broken, or the
test is, and both have to be repaired.
