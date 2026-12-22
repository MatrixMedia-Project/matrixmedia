load helper
# Both nginx files in a real nginx, with a stand-in for mm-core: a recording is only sent
# after mm-core has said yes to its link. Text checks cannot show that, because the result
# depends on how nginx orders its phases and which location it picks.
#
# The stand-in knows one link: file abc_rec1.webm, exp=99, sig=good.

IMAGE=nginx:alpine
GOOD='exp=99&sig=good'

setup_file() {
  if ! docker info >/dev/null 2>&1; then
    [ -z "${CI:-}" ] || { echo "docker is needed in CI" >&2; return 1; }
    return 0
  fi
  export T ID NET
  T="$(mktemp -d)"; ID="mm-rec-nginx-$$"; NET="$ID"
  mkdir "$T/rec" "$T/rec/dir"; chmod -R 755 "$T"
  printf '0123456789' > "$T/rec/abc_rec1.webm"
  for f in other.webm abc_rec1.jpg abc_rec1.mp4.part abc_rec1.live.json abc_rec1.html x.webm.bak; do
    printf 'secret' > "$T/rec/$f"
  done

  # As render_one does it: only the listed variables are replaced.
  # shellcheck disable=SC2016
  sed 's/\${MM_DOMAIN}/example.test/g' "$DEPLOY_ROOT/templates/nginx.tmpl.conf" > "$T/web.conf"
  # The all-in-one image is Debian: its nginx user has another name there.
  sed 's/^user www-data;/user nginx;/' "$DEPLOY_ROOT/../infra/docker/allinone/nginx.conf" > "$T/aio.conf"
  cat > "$T/core.conf" <<'CONF'
log_format seen 'SEEN $request_method $uri [$http_cookie$http_authorization$http_range]';
map "$http_x_mm_recording_file|$http_x_mm_recording_exp|$http_x_mm_recording_sig" $answer {
  default 403;
  "abc_rec1.webm|99|good" 204;
  "missing.webm|99|good" 204;
  "abc_rec1.en-US.vtt|99|good" 204;
}
server {
  listen 6167;
  access_log /dev/stdout seen;
  location = /_mm/internal/v1/recordings/authorize {
    if ($answer = 204) { return 204; }
    return 403;
  }
}
CONF
  printf 'WEBVTT\n' > "$T/rec/abc_rec1.en-US.vtt"

  docker network create "$NET" >/dev/null
  docker run -d --name "$ID-web" --network "$NET" -p 127.0.0.1::80 \
    -v "$T/web.conf:/etc/nginx/conf.d/default.conf:ro" -v "$T/rec:/recordings:ro" "$IMAGE" >/dev/null
  # mm-web comes up without mm-core: remember what it answers, then start mm-core.
  export WEB AIO DOWN_PICTURE DOWN_VIDEO
  WEB="http://$(docker port "$ID-web" 80/tcp | head -1)/_mm/recordings"
  curl -s -o /dev/null --retry 20 --retry-delay 1 --retry-all-errors "$WEB/abc_rec1.jpg"
  DOWN_PICTURE="$(code "$WEB/abc_rec1.jpg")"
  DOWN_VIDEO="$(code "$WEB/abc_rec1.webm?$GOOD")"

  # In the all-in-one image everything shares 127.0.0.1.
  docker run -d --name "$ID-core" --network "$NET" --network-alias mm-core -p 127.0.0.1::8008 \
    -v "$T/core.conf:/etc/nginx/conf.d/default.conf:ro" "$IMAGE" >/dev/null
  docker run -d --name "$ID-aio" --network "container:$ID-core" \
    -v "$T/aio.conf:/etc/nginx/nginx.conf:ro" -v "$T/rec:/data/recordings:ro" "$IMAGE" >/dev/null
  AIO="http://$(docker port "$ID-core" 8008/tcp | head -1)/_mm/recordings"
  curl -s -o /dev/null --retry 20 --retry-delay 1 --retry-all-errors "$AIO/abc_rec1.jpg"
}

teardown_file() {
  [ -n "${ID:-}" ] || return 0
  docker rm -f "$ID-web" "$ID-aio" "$ID-core" >/dev/null 2>&1 || true
  docker network rm "$NET" >/dev/null 2>&1 || true
  rm -rf "$T"
}

setup() { [ -n "${ID:-}" ] || skip "docker is not running"; }

code() { curl -s -o /dev/null -w '%{http_code}' --path-as-is "$@"; }

# expect CODE PATH [curl args] -- the same answer from both nginx files
expect() {
  local want="$1" path="$2" base got; shift 2
  for base in "$WEB" "$AIO"; do
    got="$(code "$@" "$base/$path")"
    [ "$got" = "$want" ] || { echo "$base/$path: $got, expected $want"; return 1; }
  done
}

@test "a recording is sent with the link mm-core made for it" {
  expect 200 "abc_rec1.webm?$GOOD"
  expect 200 "abc_rec1.webm?$GOOD" -I
  expect 200 "abc_rec1.en-US.vtt?$GOOD"
  for base in "$WEB" "$AIO"; do
    [ "$(curl -s "$base/abc_rec1.webm?$GOOD")" = 0123456789 ]
  done
}

@test "jumping to another position works" {
  expect 206 "abc_rec1.webm?$GOOD" -r 4-5
  for base in "$WEB" "$AIO"; do
    [ "$(curl -s -r 4-5 "$base/abc_rec1.webm?$GOOD")" = 45 ]
  done
}

@test "a recording is refused without its own, unchanged link" {
  expect 403 "abc_rec1.webm"
  expect 403 "abc_rec1.webm" -I
  expect 403 "abc_rec1.webm" -r 0-1
  expect 403 "abc_rec1.webm?exp=99&sig=gooe"
  expect 403 "abc_rec1.webm?exp=98&sig=good"
  expect 403 "abc_rec1.webm?sig=good"
  expect 403 "abc_rec1.en-US.vtt"
  # the link of another recording
  expect 403 "other.webm?$GOOD"
  # the inner request's headers cannot be set from outside
  expect 403 "other.webm" -H "X-MM-Recording-File: abc_rec1.webm" \
    -H "X-MM-Recording-Exp: 99" -H "X-MM-Recording-Sig: good"
}

@test "whether a file exists shows only with its link" {
  expect 403 "missing.webm"
  expect 404 "missing.webm?$GOOD"
}

@test "another spelling of the path does not reach another file" {
  expect 403 "abc_rec1.webm/../other.webm?$GOOD"
  expect 403 "abc_rec1.webm/%2e%2e/other.webm?$GOOD"
  expect 403 "abc_rec1.webm%2f..%2fother.webm?$GOOD"
  expect 403 "./other.webm?$GOOD"
  expect 403 "/other.webm?$GOOD"
  expect 403 "%6fther.webm?$GOOD"
  expect 404 "dir/../dir/abc_rec1.webm?$GOOD"
  expect 404 "OTHER.WEBM?$GOOD"
  expect 400 "other.webm%00.jpg"
}

@test "preview pictures stay public" {
  expect 200 "abc_rec1.jpg"
}

@test "nothing else in the folder is sent" {
  for f in abc_rec1.mp4.part abc_rec1.live.json abc_rec1.html x.webm.bak dir dir/ ""; do
    expect 404 "$f"
    expect 404 "$f?$GOOD"
  done
}

@test "the check cannot be called from outside" {
  [ "$(code "${WEB%/_mm/recordings}/_mm_recording_check")" = 404 ]
  [ "$(code "${AIO%/_mm/recordings}/_mm_recording_check")" = 404 ]
}

@test "files keep their type and can be loaded from other origins" {
  for base in "$WEB" "$AIO"; do
    h="$(curl -sI "$base/abc_rec1.webm?$GOOD" | tr -d '\r')"
    grep -qix 'content-type: video/webm' <<<"$h"
    grep -qix 'access-control-allow-origin: \*' <<<"$h"
    grep -qix 'x-content-type-options: nosniff' <<<"$h"
    grep -qix 'cache-control: private' <<<"$h"
    h="$(curl -sI "$base/abc_rec1.en-US.vtt?$GOOD" | tr -d '\r')"
    grep -qix 'content-type: text/vtt' <<<"$h"
    # a refusal must be readable for a player on another origin, and is never cached
    h="$(curl -sI "$base/abc_rec1.webm" | tr -d '\r')"
    grep -qix 'access-control-allow-origin: \*' <<<"$h"
    run grep -i '^cache-control' <<<"$h"
    [ "$status" -eq 1 ]
  done
}

@test "mm-web starts and shows pictures while mm-core is down, but no video" {
  [ "$DOWN_PICTURE" = 200 ]
  [ "$DOWN_VIDEO" = 500 ]
}

@test "mm-core gets nothing of the viewer's request but the link" {
  expect 200 "abc_rec1.webm?$GOOD" -H "Cookie: a=b" -H "Authorization: Bearer t"
  sleep 1
  # nginx logs an absent header as "-"
  run docker logs "$ID-core"
  grep -qF 'SEEN GET /_mm/internal/v1/recordings/authorize [---]' <<<"$output"
  run grep -E 'SEEN .*(HEAD|a=b|Bearer|bytes)' <<<"$output"
  [ "$status" -eq 1 ]
}

@test "links do not reach the logs" {
  # one that is served, one refused, one for a file that is gone
  code "$WEB/abc_rec1.webm?exp=99&sig=good" -H "Referer: $WEB/abc_rec1.webm?exp=99&sig=good"
  code "$WEB/abc_rec1.webm?exp=99&sig=bad1"; code "$WEB/missing.webm?exp=99&sig=good"
  code "$WEB/abc_rec1.html?exp=99&sig=bad1"
  sleep 1
  # the start, while mm-core was down, is left out: nginx writes the whole request with an error
  run docker logs --since 3s "$ID-web"
  grep -qF '"GET /_mm/recordings/abc_rec1.webm HTTP/1.1" 200' <<<"$output"
  run grep 'sig=' <<<"$output"
  [ "$status" -eq 1 ]
}
