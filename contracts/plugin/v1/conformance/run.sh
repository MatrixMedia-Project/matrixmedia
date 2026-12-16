#!/bin/sh
# MatrixMedia plugin-contract v1.0 -- WHIP ingest conformance (Class A).
#
# Asserts the WHIP error and session table of contracts/plugin/v1/ingest.md
# against a running mm-switch. POSIX sh + curl only.
#
#   MM_SWITCH_URL   required  switch base URL, including any proxy path
#                             prefix, e.g. https://matrix.example.com/_mm/switch
#                             (a trailing /whip is accepted and dropped)
#   MM_TEST_KEY     optional  a key with ingest rights and a default room;
#                             without it only the key-less cases run
#   MM_TEST_KEY_2   optional  a second credential that resolves to the SAME
#                             ensured stream as MM_TEST_KEY (needed for the
#                             409 case; see README.md)
#
# Output: one "PASS <name>", "FAIL <name>: <why>" or "SKIP <name>: <why>"
# line per case, then a summary line.
# Exit:   0 every case passed (the 409 case may be skipped)
#         1 at least one FAIL
#         2 usage or environment error, nothing was asserted
#         3 no FAIL, but MM_TEST_KEY was unset, so the run is partial
#
# Keys are never printed. They reach curl on stdin (curl -K -), never on
# the command line, and only as an Authorization: Bearer header; the
# /whip/{key} path form is never used. Response bodies are not printed.

set -u

me=run.sh
here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd) || exit 2
offer_fixture="$here/offer.sdp"

die() {
	printf '%s: %s\n' "$me" "$1" >&2
	exit 2
}

command -v curl >/dev/null 2>&1 || die "curl is required"
command -v od >/dev/null 2>&1 || die "od is required"
[ -r "$offer_fixture" ] || die "missing fixture $offer_fixture"

# --- inputs ------------------------------------------------------------------

base=${MM_SWITCH_URL:-}
[ -n "$base" ] || die "MM_SWITCH_URL is not set (e.g. https://matrix.example.com/_mm/switch)"
case $base in
http://* | https://*) ;;
*) die "MM_SWITCH_URL must start with http:// or https://" ;;
esac
case $base in
*mm_live_* | *mm_key_*) die "MM_SWITCH_URL must not contain a key (the path-key form is never used)" ;;
esac
while :; do
	case $base in
	*/) base=${base%/} ;;
	*) break ;;
	esac
done
case $base in
*/whip) base=${base%/whip} ;;
esac
whip_url="$base/whip"

key1=${MM_TEST_KEY:-}
key2=${MM_TEST_KEY_2:-}

check_key_chars() {
	# $1 = variable name, $2 = value. Keys are [A-Za-z0-9_-] only; anything
	# else would also break the curl config line the key travels in.
	case $2 in
	*[!A-Za-z0-9_-]*) die "$1 contains characters a key never has (value not shown)" ;;
	esac
}
[ -z "$key1" ] || check_key_chars MM_TEST_KEY "$key1"
[ -z "$key2" ] || check_key_chars MM_TEST_KEY_2 "$key2"

# --- scratch space and cleanup -------------------------------------------------

tmp=$(mktemp -d 2>/dev/null || mktemp -d -t mmconf) || die "mktemp failed"
open_sessions=""

# shellcheck disable=SC2317 # reached through the EXIT trap below
cleanup() {
	# Best-effort DELETE of any session this run opened and did not end,
	# so an aborted run does not leave a broadcast live for long.
	for u in $open_sessions; do
		curl -q -sS -o /dev/null --max-time 10 -X DELETE "$u" 2>/dev/null || :
	done
	open_sessions=""
	rm -rf "$tmp"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

cr=$(printf '\r')
# SDP is CRLF on the wire, whatever line endings the fixture has.
sed "s/$cr\$//" "$offer_fixture" | sed "s/\$/$cr/" >"$tmp/offer.sdp"
printf 'this is not an SDP offer%s\n' "$cr" >"$tmp/garbage.sdp"
{
	printf 'a=ice-ufrag:mmcf%s\n' "$cr"
	printf 'a=ice-pwd:mmconformanceicepwd0000%s\n' "$cr"
	printf 'm=audio 9 UDP/TLS/RTP/SAVPF 111%s\n' "$cr"
	printf 'a=mid:0%s\n' "$cr"
	printf 'a=end-of-candidates%s\n' "$cr"
} >"$tmp/trickle.sdpfrag"

randhex() {
	# $1 = byte count; prints 2*$1 lowercase hex characters.
	od -An -N"$1" -tx1 /dev/urandom | tr -d ' \n'
}

unknown_key="mm_live_$(randhex 32)"
unknown_session="$(randhex 16)"
[ ${#unknown_key} -eq 72 ] || die "could not read /dev/urandom"

# --- HTTP helper ---------------------------------------------------------------

status=000
# http METHOD URL KEY CONTENT_TYPE BODY_FILE [EXTRA_HEADER]
# Sets $status; response headers in $tmp/h, body in $tmp/b.
http() {
	_m=$1 _u=$2 _k=$3 _ct=$4 _bf=$5 _xh=${6:-}
	: >"$tmp/h"
	: >"$tmp/b"
	set -- -sS -o "$tmp/b" -D "$tmp/h" -w '%{http_code}' \
		--connect-timeout 10 --max-time 30 -X "$_m"
	[ -z "$_ct" ] || set -- "$@" -H "Content-Type: $_ct"
	[ -z "$_xh" ] || set -- "$@" -H "$_xh"
	[ -z "$_bf" ] || set -- "$@" --data-binary "@$_bf"
	if [ -n "$_k" ]; then
		# The key goes to curl on stdin as a config line, never in argv.
		status=$(printf 'header = "Authorization: Bearer %s"\n' "$_k" |
			curl -q -K - "$@" "$_u" 2>"$tmp/err") || status=000
	else
		status=$(curl -q "$@" "$_u" 2>"$tmp/err") || status=000
	fi
	[ -n "$status" ] || status=000
}

# hdr NAME: first value of response header NAME (case-insensitive), CR stripped.
hdr() {
	awk -v n="$1" 'BEGIN { n = tolower(n) }
		{ sub(/\r$/, "") }
		{ i = index($0, ":") }
		i > 0 && tolower(substr($0, 1, i - 1)) == n {
			v = substr($0, i + 1); sub(/^[ \t]+/, "", v); print v; exit
		}' "$tmp/h"
}

# body_has TEXT: the switch's own error text, so a wrong URL that also
# answers 401/404 is not mistaken for the switch.
body_has() {
	grep -F -q -- "$1" "$tmp/b"
}

transport_note() {
	[ "$status" = 000 ] || return 0
	printf ' (no HTTP answer: %s)' "$(tr '\n' ' ' <"$tmp/err" | cut -c1-200)"
}

# --- result bookkeeping --------------------------------------------------------

n_pass=0 n_fail=0 n_skip=0
pass() {
	n_pass=$((n_pass + 1))
	printf 'PASS %s\n' "$1"
}
fail() {
	n_fail=$((n_fail + 1))
	printf 'FAIL %s: %s\n' "$1" "$2"
}
skip() {
	n_skip=$((n_skip + 1))
	printf 'SKIP %s: %s\n' "$1" "$2"
}

# expect NAME WANT_STATUS [SWITCH_BODY_TEXT]
expect() {
	if [ "$status" = "$2" ] && { [ -z "${3:-}" ] || body_has "$3"; }; then
		pass "$1"
	elif [ "$status" = "$2" ]; then
		fail "$1" "got $status but not the switch's \"$3\" answer; does MM_SWITCH_URL reach mm-switch?"
	else
		fail "$1" "got $status, want $2$(transport_note)"
	fi
}

# session_url LOCATION: the session URL the switch means. mm-switch answers
# a root-relative Location (/whip/<id>); it is joined to MM_SWITCH_URL so a
# proxy path prefix is kept (see ingest.md, "Session URL").
session_url() {
	case $1 in
	http://* | https://*) printf '%s' "$1" ;;
	/*) printf '%s%s' "$base" "$1" ;;
	*) printf '%s/%s' "$base" "$1" ;;
	esac
}

forget_session() {
	_keep=""
	for u in $open_sessions; do
		[ "$u" = "$1" ] || _keep="$_keep $u"
	done
	open_sessions=$_keep
}

printf '# MatrixMedia plugin-contract v1.0 WHIP conformance\n'
printf '# endpoint: %s\n' "$whip_url"

# --- key-less cases --------------------------------------------------------------

http POST "$whip_url" "" application/sdp "$tmp/offer.sdp"
case $status in
503) fail missing-key "got 503: WHIP ingest is disabled on this switch (MM_WHIP_ENABLED=false)" ;;
*) expect missing-key 401 "missing stream key" ;;
esac

http POST "$whip_url" "$unknown_key" application/sdp "$tmp/offer.sdp"
expect unknown-key 401 "unknown stream key"

# The key is resolved before the body is looked at: an unauthenticated
# request with a wrong Content-Type is a 401, never a 415.
http POST "$whip_url" "$unknown_key" application/json "$tmp/offer.sdp"
expect auth-before-content-type 401 "unknown stream key"

http PATCH "$base/whip/$unknown_session" "" application/trickle-ice-sdpfrag "$tmp/trickle.sdpfrag"
expect patch-unknown-session 404 "unknown whip session"

# --- cases that need a key -----------------------------------------------------

keyed="wrong-content-type garbage-sdp valid-offer valid-offer-location valid-offer-etag valid-offer-answer patch-session conflict-second-publisher delete-session delete-session-repeat"

if [ -z "$key1" ]; then
	for c in $keyed; do
		skip "$c" "MM_TEST_KEY not set"
	done
else
	# 415 and 400 resolve the key first, which ensures the creator's live
	# broadcast in the key's default room. They run BEFORE the valid offer
	# so that offer joins the same broadcast and the final DELETE ends it.
	http POST "$whip_url" "$key1" application/json "$tmp/offer.sdp"
	expect wrong-content-type 415

	http POST "$whip_url" "$key1" application/sdp "$tmp/garbage.sdp"
	expect garbage-sdp 400

	http POST "$whip_url" "$key1" application/sdp "$tmp/offer.sdp"
	t_created=$(date +%s)
	res=""
	etag=""
	if [ "$status" = 201 ]; then
		pass valid-offer
		loc=$(hdr location)
		etag=$(hdr etag)
		if [ -n "$loc" ]; then
			res=$(session_url "$loc")
			open_sessions="$open_sessions $res"
			pass valid-offer-location
			case $loc in
			/*)
				case ${base#*://} in
				*/*) printf 'NOTE valid-offer-location: root-relative Location joined to MM_SWITCH_URL; an RFC 3986 client resolving it against the origin would miss the proxy prefix (ingest.md, "Session URL")\n' ;;
				esac
				;;
			esac
		else
			fail valid-offer-location "201 without a Location header"
		fi
		if [ -n "$etag" ]; then
			pass valid-offer-etag
		else
			fail valid-offer-etag "201 without an ETag header"
		fi
		ctype=$(hdr content-type)
		case $ctype in
		application/sdp*)
			if grep -q '^v=0' "$tmp/b" && grep -q '^m=video' "$tmp/b" && grep -q '^m=audio' "$tmp/b"; then
				pass valid-offer-answer
			else
				fail valid-offer-answer "body is not an SDP answer with audio and video"
			fi
			;;
		*) fail valid-offer-answer "Content-Type is \"$ctype\", want application/sdp" ;;
		esac
	else
		case $status in
		401) why="got 401: unknown, revoked or expired key, or the key has no default room" ;;
		403) why="got 403: creator suspended, or the key's default room refuses a new broadcast" ;;
		409) why="got 409: something already publishes into this key's broadcast" ;;
		502) why="got 502: the switch could not resolve the key (mm-core unreachable or failing)" ;;
		*) why="got $status, want 201$(transport_note)" ;;
		esac
		fail valid-offer "$why"
		for c in valid-offer-location valid-offer-etag valid-offer-answer; do
			fail "$c" "blocked: valid-offer did not answer 201"
		done
	fi

	# No sleeps from here on: curl never completes ICE, and the switch
	# reaps a session whose ICE does not connect within a few seconds.
	if [ -n "$res" ]; then
		http PATCH "$res" "" application/trickle-ice-sdpfrag "$tmp/trickle.sdpfrag" "If-Match: $etag"
		expect patch-session 204
	else
		fail patch-session "blocked: no session URL from valid-offer"
	fi

	if [ -z "$key2" ]; then
		skip conflict-second-publisher "MM_TEST_KEY_2 not set"
	elif [ -z "$res" ]; then
		fail conflict-second-publisher "blocked: no live session from valid-offer"
	else
		http POST "$whip_url" "$key2" application/sdp "$tmp/offer.sdp"
		if [ "$status" = 201 ]; then
			loc2=$(hdr location)
			cleaned="no Location to delete it by"
			if [ -n "$loc2" ]; then
				res2=$(session_url "$loc2")
				open_sessions="$open_sessions $res2"
				http DELETE "$res2" "" "" ""
				if [ "$status" = 200 ]; then
					forget_session "$res2"
					cleaned="its session was deleted"
				else
					cleaned="deleting its session answered $status"
				fi
			fi
			fail conflict-second-publisher "got 201: MM_TEST_KEY_2 does not resolve to the same broadcast as MM_TEST_KEY (same creator, same default room); $cleaned"
		else
			expect conflict-second-publisher 409
		fi
	fi

	if [ -n "$res" ]; then
		http DELETE "$res" "" "" ""
		t_deleted=$(date +%s)
		if [ "$status" = 200 ]; then
			forget_session "$res"
			pass delete-session
		elif [ "$status" = 404 ] && body_has "unknown whip session"; then
			forget_session "$res"
			fail delete-session "got 404 after $((t_deleted - t_created))s: the switch had already reaped the session (its ICE never connects; run closer to the switch)"
		else
			fail delete-session "got $status, want 200$(transport_note)"
		fi
		http DELETE "$res" "" "" ""
		expect delete-session-repeat 404 "unknown whip session"
	else
		fail delete-session "blocked: no session URL from valid-offer"
		fail delete-session-repeat "blocked: no session URL from valid-offer"
	fi
fi

printf '# summary: %d passed, %d failed, %d skipped\n' "$n_pass" "$n_fail" "$n_skip"
if [ "$n_fail" -gt 0 ]; then
	exit 1
fi
if [ -z "$key1" ]; then
	printf '# partial run: set MM_TEST_KEY to run the publish cases\n'
	exit 3
fi
exit 0
