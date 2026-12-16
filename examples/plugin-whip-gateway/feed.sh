#!/bin/sh
# feed.sh: the encoder half of the example gateway. ffmpeg encodes a feed to
# H.264 (no B-frames, a keyframe every 2 s) and Opus, and sends each as RTP
# to the gateway on 127.0.0.1. ffmpeg never sees the MatrixMedia key; the
# gateway (main.go) does all of the WebRTC and WHIP work.
#
# Usage:
#   ./feed.sh rtmp    listen for OBS (or any RTMP encoder), then encode what it sends
#   ./feed.sh test    encode a test pattern and a 440 Hz tone (no encoder needed)
#
# Environment (all optional):
#   VIDEO_PORT     gateway's H.264 RTP port (default 5004; must match the gateway)
#   AUDIO_PORT     gateway's Opus RTP port (default 5006; must match the gateway)
#   RTMP_HOST      address the RTMP listener binds (default 127.0.0.1). 0.0.0.0
#                  accepts encoders on other machines, and so anyone who can
#                  reach the port can publish through your key.
#   RTMP_PORT      RTMP listen port (default 1935)
#   RTMP_APP       RTMP application name (default live)
#   RTMP_NAME      RTMP stream name, OBS's "Stream Key" field (default x; not a secret)
#   LOOP           1 = in rtmp mode, listen again after the encoder disconnects
#   FPS            output frame rate (default 30); keyframe interval = 2 * FPS
#   HEIGHT         output height in pixels, width follows the aspect ratio (default 720)
#   VIDEO_BITRATE  H.264 bitrate, e.g. 2500k or 4M (default 2500k)
#   FFMPEG         ffmpeg binary (default ffmpeg)
#   LOGLEVEL       ffmpeg log level (default warning)
#
# Exit codes: 0 when ffmpeg ends normally, 2 for a usage or configuration
# error, otherwise ffmpeg's own exit code.
set -eu

die() {
	printf 'feed.sh: %s\n' "$*" >&2
	exit 2
}

usage() {
	printf 'usage: %s rtmp|test\n' "$0" >&2
	exit 2
}

# is_uint VALUE MIN MAX: VALUE is a whole number from MIN to MAX.
is_uint() {
	case $1 in
	'' | *[!0-9]*) return 1 ;;
	esac
	[ "${#1}" -le 6 ] || return 1
	[ "$1" -ge "$2" ] && [ "$1" -le "$3" ]
}

[ "$#" -eq 1 ] || usage
mode=$1
case $mode in
rtmp | test) ;;
*) usage ;;
esac

VIDEO_PORT=${VIDEO_PORT:-5004}
AUDIO_PORT=${AUDIO_PORT:-5006}
RTMP_HOST=${RTMP_HOST:-127.0.0.1}
RTMP_PORT=${RTMP_PORT:-1935}
RTMP_APP=${RTMP_APP:-live}
RTMP_NAME=${RTMP_NAME:-x}
LOOP=${LOOP:-0}
FPS=${FPS:-30}
HEIGHT=${HEIGHT:-720}
VIDEO_BITRATE=${VIDEO_BITRATE:-2500k}
FFMPEG=${FFMPEG:-ffmpeg}
LOGLEVEL=${LOGLEVEL:-warning}

is_uint "$VIDEO_PORT" 1 65534 || die "VIDEO_PORT must be a port number from 1 to 65534"
is_uint "$AUDIO_PORT" 1 65534 || die "AUDIO_PORT must be a port number from 1 to 65534"
gap=$((VIDEO_PORT - AUDIO_PORT))
[ "$gap" -ge 2 ] || [ "$gap" -le -2 ] ||
	die "VIDEO_PORT and AUDIO_PORT must be at least 2 apart: ffmpeg sends RTCP to port+1"
is_uint "$RTMP_PORT" 1 65535 || die "RTMP_PORT must be a port number from 1 to 65535"
is_uint "$FPS" 1 120 || die "FPS must be a whole number from 1 to 120"
is_uint "$HEIGHT" 144 2160 || die "HEIGHT must be a whole number from 144 to 2160"
[ $((HEIGHT % 2)) -eq 0 ] || die "HEIGHT must be even (H.264 4:2:0 needs even dimensions)"
case $VIDEO_BITRATE in
'' | *[!0-9kKmM]* | [!0-9]*) die "VIDEO_BITRATE must look like 2500k or 4M" ;;
esac
case $RTMP_HOST in
'' | *[!0-9A-Za-z.:-]*) die "RTMP_HOST must be an IP address or host name" ;;
esac
case $RTMP_APP$RTMP_NAME in
*[!0-9A-Za-z_-]*) die "RTMP_APP and RTMP_NAME may only use letters, digits, _ and -" ;;
esac
if [ -z "$RTMP_APP" ] || [ -z "$RTMP_NAME" ]; then
	die "RTMP_APP and RTMP_NAME must not be empty"
fi
case $LOOP in
0 | 1) ;;
*) die "LOOP must be 0 or 1" ;;
esac

command -v "$FFMPEG" >/dev/null 2>&1 || die "ffmpeg not found (install it, or set FFMPEG=/path/to/ffmpeg)"
encoders=$("$FFMPEG" -hide_banner -encoders 2>/dev/null) || die "could not run $FFMPEG"
case $encoders in
*libx264*) ;;
*) die "this ffmpeg has no libx264 encoder; install a build with libx264" ;;
esac
case $encoders in
*libopus*) ;;
*) die "this ffmpeg has no libopus encoder; install a build with libopus" ;;
esac

gop=$((FPS * 2))

# Inputs.
if [ "$mode" = rtmp ]; then
	set -- -hide_banner -loglevel "$LOGLEVEL" -sdp_file /dev/null \
		-listen 1 -i "rtmp://$RTMP_HOST:$RTMP_PORT/$RTMP_APP/$RTMP_NAME"
	vmap=0:v:0
	amap=0:a:0
else
	set -- -hide_banner -loglevel "$LOGLEVEL" -sdp_file /dev/null -re \
		-f lavfi -i "testsrc2=size=1280x720:rate=$FPS" \
		-f lavfi -i "sine=frequency=440:sample_rate=48000"
	vmap=0:v:0
	amap=1:a:0
fi

# Outputs: one RTP stream per track. pkt_size=1200 leaves room for the SRTP
# and tunnel overhead the gateway adds on the way to the server.
set -- "$@" \
	-map "$vmap" -c:v libx264 -preset veryfast -tune zerolatency \
	-profile:v baseline -pix_fmt yuv420p -vf "scale=-2:$HEIGHT" -r "$FPS" \
	-g "$gop" -keyint_min "$gop" -sc_threshold 0 -bf 0 \
	-b:v "$VIDEO_BITRATE" -maxrate "$VIDEO_BITRATE" -bufsize "$VIDEO_BITRATE" \
	-f rtp "rtp://127.0.0.1:$VIDEO_PORT?pkt_size=1200" \
	-map "$amap" -c:a libopus -b:a 128k -ar 48000 -ac 2 \
	-f rtp "rtp://127.0.0.1:$AUDIO_PORT?pkt_size=1200"

if [ "$mode" = rtmp ]; then
	printf 'feed.sh: waiting for an RTMP encoder: server rtmp://%s:%s/%s, stream key %s\n' \
		"$RTMP_HOST" "$RTMP_PORT" "$RTMP_APP" "$RTMP_NAME" >&2
else
	printf 'feed.sh: sending a test pattern\n' >&2
fi
printf 'feed.sh: RTP to 127.0.0.1:%s (H.264) and 127.0.0.1:%s (Opus)\n' "$VIDEO_PORT" "$AUDIO_PORT" >&2

if [ "$mode" = rtmp ] && [ "$LOOP" = 1 ]; then
	# ffmpeg exits normally on Ctrl-C, so the shell must stop the loop itself.
	trap 'exit 130' INT
	trap 'exit 143' TERM
	while :; do
		status=0
		"$FFMPEG" "$@" || status=$?
		printf 'feed.sh: encoder disconnected (ffmpeg exit %s); listening again\n' "$status" >&2
		sleep 1
	done
fi
exec "$FFMPEG" "$@"
