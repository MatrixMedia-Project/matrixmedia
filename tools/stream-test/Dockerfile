# The all-in-one image with what the stream test needs inside: ffmpeg, which mm-switch uses to
# make the MP4 of a recording and which is the encoder of the OBS-like stream, and the example
# WHIP gateway. Built from the repository's root: see stream-test.mjs.
ARG IMAGE=ghcr.io/matrixmedia-project/matrixmedia-allinone:dev
FROM golang:1.26-alpine AS gateway
WORKDIR /src
COPY examples/plugin-whip-gateway/ ./
RUN CGO_ENABLED=0 go build -o /plugin-whip-gateway .

FROM ${IMAGE}
RUN apt-get update -qq && apt-get install -y -qq --no-install-recommends ffmpeg >/dev/null && rm -rf /var/lib/apt/lists/*
COPY --from=gateway /plugin-whip-gateway /usr/local/bin/plugin-whip-gateway
COPY --chmod=0755 examples/plugin-whip-gateway/feed.sh /usr/local/bin/whip-feed
