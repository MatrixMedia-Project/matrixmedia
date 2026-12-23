load helper
# Both nginx files in a real nginx, with a stand-in for mm-core: a recording is only sent
# after mm-core has said yes to its link. Text checks cannot show that, because the result
# depends on how nginx orders its phases and which location it picks.
#
# The stand-in knows one end and one signature: exp=99, sig=good. For abc_rec1.webm it also takes
# sig=good-<anything>: nginx keeps a yes for a while, so a test that looks at what mm-core was
# asked needs a link of its own.
#
# Each file runs in the nginx it is made for: mm-web's comes from its Dockerfile, and the
# all-in-one image has the older one of its Debian. The real image works here too:
#   MM_TEST_AIO_IMAGE=ghcr.io/matrixmedia-project/matrixmedia-allinone:dev bats recordings_nginx.bats

DOCKERFILE="$DEPLOY_ROOT/../infra/docker/Dockerfile.web"
IMAGE="$(sed -n 's/^FROM \(nginx:[^ ]*\).*/\1/p' "$DOCKERFILE")"
DEBIAN_NGINX=nginx:1.26.3-alpine
AIO_IMAGE="${MM_TEST_AIO_IMAGE:-$DEBIAN_NGINX}"
GOOD='exp=99&sig=good'

# All that nginx writes to on the disk is in these folders. With --read-only, and one megabyte
# for each, a test can fill the disk up.
DISK=(/run /var/cache/nginx /var/lib/nginx)
SMALL_DISK=(--read-only --tmpfs /run:size=1m --tmpfs /var/cache/nginx:size=1m --tmpfs /var/lib/nginx:size=1m)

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
  user="$(docker run --rm --name "$ID-user" --entrypoint id "$AIO_IMAGE" -un www-data 2>/dev/null)" || user=nginx
  sed "s/^user www-data;/user $user;/" "$DEPLOY_ROOT/../infra/docker/allinone/nginx.conf" > "$T/aio.conf"
  cat > "$T/core.conf" <<'CONF'
log_format seen 'SEEN $request_method $request_uri [$http_cookie$http_authorization$http_range]'
                ' $connection_requests $http_x_mm_recording_sig';
map "$http_x_mm_recording_file|$http_x_mm_recording_exp|$http_x_mm_recording_sig" $answer {
  default 403;
  "~^abc_rec1\.webm\|99\|good(-[a-z0-9-]+)?$" 204;
  "missing.webm|99|good" 204;
  "abc_rec1.en-US.vtt|99|good" 204;
}
server {
  listen 6167;
  access_log /dev/stdout seen;
  # mm-core sends this Vary and a refusal without a body. The Cache-Control is not mm-core's:
  # no header of an answer may decide how long nginx keeps it.
  add_header Vary "origin, access-control-request-method, access-control-request-headers" always;
  add_header Cache-Control "public, max-age=600" always;
  error_page 403 =403 /refused;
  location = /refused { internal; return 200 ""; }
  location = /_mm/internal/v1/recordings/authorize {
    # A test takes a yes back with this file.
    if (-f /tmp/ended-$http_x_mm_recording_sig) { return 403; }
    if ($answer = 204) { return 204; }
    return 403;
  }
}
CONF
  printf 'WEBVTT\n' > "$T/rec/abc_rec1.en-US.vtt"

  docker network create "$NET" >/dev/null
  docker run -d --name "$ID-web" --network "$NET" -p 127.0.0.1::80 "${SMALL_DISK[@]}" \
    -v "$T/web.conf:/etc/nginx/conf.d/default.conf:ro" -v "$T/rec:/recordings:ro" "$IMAGE" >/dev/null
  # mm-web comes up without mm-core: remember what it answers, then start mm-core.
  export WEB AIO DOWN_PICTURE DOWN_VIDEO KEPT KEPT_FROM KEPT_TO
  WEB="http://$(docker port "$ID-web" 80/tcp | head -1)/_mm/recordings"
  curl -s -o /dev/null --retry 20 --retry-delay 1 --retry-all-errors "$WEB/abc_rec1.jpg"
  DOWN_PICTURE="$(code "$WEB/abc_rec1.jpg")"
  DOWN_VIDEO="$(ask "$WEB" absent)"

  # In the all-in-one image everything shares 127.0.0.1.
  docker run -d --name "$ID-core" --network "$NET" --network-alias mm-core -p 127.0.0.1::8008 \
    -v "$T/core.conf:/etc/nginx/conf.d/default.conf:ro" "$IMAGE" >/dev/null
  aio aio --network "container:$ID-core"
  AIO="http://$(docker port "$ID-core" 8008/tcp | head -1)/_mm/recordings"
  curl -s -o /dev/null --retry 20 --retry-delay 1 --retry-all-errors "$AIO/abc_rec1.jpg"
  until_sent "$WEB" ready

  # "a yes ends after a minute" needs a minute, so it starts here: mm-core has said yes to this
  # link once, and says no from now on.
  KEPT_FROM="$(date +%s)"
  KEPT="$(ask "$WEB" kept) $(ask "$AIO" kept)"
  KEPT_TO="$(date +%s)"
  docker exec "$ID-core" touch /tmp/ended-good-kept
}

teardown_file() {
  [ -n "${ID:-}" ] || return 0
  # -v: the real all-in-one image has a volume
  docker rm -fv "$ID-web" "$ID-aio" "$ID-alone" "$ID-core" "$ID-web2" "$ID-core2" "$ID-other" >/dev/null 2>&1 || true
  docker network rm "$NET" "$NET-2" >/dev/null 2>&1 || true
  rm -rf "$T"
}

setup() { [ -n "${ID:-}" ] || skip "docker is not running"; }

code() { curl -s -o /dev/null -w '%{http_code}' --path-as-is "$@"; }

# aio NAME [docker args] -- the all-in-one file in its nginx
aio() {
  local name="$1"; shift
  docker run -d --name "$ID-$name" "${SMALL_DISK[@]}" "$@" --entrypoint nginx \
    -v "$T/aio.conf:/etc/nginx/nginx.conf:ro" -v "$T/rec:/data/recordings:ro" \
    "$AIO_IMAGE" -g 'daemon off;' >/dev/null
}

# ask BASE NAME -- the status for a link of its own, sig=good-NAME; the log shows it as NAME
ask() { code -m 10 -A "$2" "$1/abc_rec1.webm?exp=99&sig=good-$2"; }

# in_log CONTAINER STATUS NAME -- the log has the request with that name, and its status
in_log() {
  local i
  for i in $(seq 1 40); do
    docker logs "$ID-$1" 2>&1 | grep "\"GET /_mm/recordings/abc_rec1\.webm HTTP/1\.1\" $2 .*\"$3\"" >/dev/null && return 0
    sleep .5
  done
  echo "$1: the request $3 with status $2 is not in the log:"; docker logs "$ID-$1" 2>&1 | tail -20; return 1
}

# asked SIG [CONTAINER] -- how many times mm-core was asked about links with this signature
asked() { docker logs "$ID-${2:-core}" 2>&1 | grep -c "^SEEN .* $1\$" || true; }

# until_sent BASE NAME -- wait until nginx has found mm-core, with a new link for each try
until_sent() {
  for i in $(seq 1 30); do
    [ "$(code "$1/abc_rec1.webm?exp=99&sig=good-$2-$i")" != 200 ] || return 0
    sleep 1
  done
  echo "$1: no recording after 30 tries"; return 1
}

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
  [ "$(code "${WEB%/_mm/recordings}/_mm_recording_check/by_name")" = 404 ]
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

@test "a recording is read in many parts, but mm-core is asked about its link once" {
  n=0
  for base in "$WEB" "$AIO"; do
    n=$((n + 1)); link="exp=99&sig=good-parts$n"
    for i in 0 1 2 3 4 5 6 7 8 9; do
      # Players on different sites share the answer too.
      [ "$(curl -s -r "$i-$i" -H "Origin: https://site$i.example" "$base/abc_rec1.webm?$link")" = "$i" ]
    done
    # The yes is for this file and this end only.
    [ "$(code "$base/other.webm?$link")" = 403 ]
    [ "$(code "$base/abc_rec1.webm?exp=98&sig=good-parts$n")" = 403 ]
    sleep 1
    got="$(asked "good-parts$n")"
    [ "$got" -eq 3 ] || { echo "$base: asked $got times, expected 1 and the two refusals"; return 1; }
  done
}

@test "a refusal is never kept" {
  n=0
  for base in "$WEB" "$AIO"; do
    n=$((n + 1))
    for i in 1 2 3; do
      [ "$(code -r 0-1 "$base/abc_rec1.webm?exp=99&sig=wrong$n")" = 403 ]
    done
    sleep 1
    [ "$(asked "wrong$n")" -eq 3 ]
  done
}

@test "nginx keeps its connection to mm-core, whatever the answer is" {
  n=0
  for base in "$WEB" "$AIO"; do
    for sig in good-conn wrong-conn; do
      # mm-web started without mm-core. Until it looks again, every question has its own connection.
      for try in $(seq 1 30); do
        n=$((n + 1)); urls=()
        for i in 1 2 3 4 5; do urls+=("$base/abc_rec1.webm?exp=99&sig=$sig$n-$i"); done
        # One curl is one connection, so all five are checked by the same nginx worker.
        curl -s "${urls[@]}" >/dev/null
        sleep 1
        # the fifth check was at least the fifth request on its connection
        nth="$(docker logs "$ID-core" 2>&1 | sed -n "s/^SEEN .* \([0-9]*\) $sig$n-5\$/\1/p")"
        [ "$nth" -lt 5 ] || break
      done
      [ "$nth" -ge 5 ] || { echo "$base $sig: request $nth on its connection"; return 1; }
    done
  done
}

@test "a viewer does not wait long for an mm-core that hangs" {
  expect 200 "abc_rec1.webm?exp=99&sig=good-before"
  docker pause "$ID-core" >/dev/null
  # Unpause before anything can fail.
  web="$(ask "$WEB" hangs)" || true
  aio="$(ask "$AIO" hangs)" || true
  kept="$(code -m 10 "$WEB/abc_rec1.webm?exp=99&sig=good-before")" || true
  docker unpause "$ID-core" >/dev/null
  [ "$web $aio" = "500 500" ] || { echo "mm-web $web, all-in-one $aio"; return 1; }
  # Who is watching already goes on watching.
  [ "$kept" = 200 ]
  # An error is not kept either.
  expect 200 "abc_rec1.webm?exp=99&sig=good-hangs"
  # Whoever runs the server can see that recordings failed.
  in_log web 500 hangs
  in_log aio 500 hangs
}

@test "a full disk does not stop playback" {
  for c in web aio; do
    for d in "${DISK[@]}"; do
      docker exec "$ID-$c" sh -c "cat /dev/zero > $d/full" 2>/dev/null || true
      run docker exec "$ID-$c" sh -c "echo more > $d/more"
      [ "$status" -ne 0 ]
    done
  done
  got="$(ask "$WEB" full-disk) $(ask "$AIO" full-disk)" || true
  for c in web aio; do docker exec "$ID-$c" rm -f "${DISK[@]/%//full}" "${DISK[@]/%//more}"; done
  [ "$got" = "200 200" ] || { echo "mm-web and all-in-one: $got"; return 1; }
}

@test "only nginx can read the links it keeps" {
  for c in web aio; do
    dir="$(sed -n 's/^ *proxy_cache_path \([^ ]*\) .*/\1/p' "$T/$c.conf")"
    run docker exec "$ID-$c" stat -c '%a %U' "$dir"
    [[ "$output" == "700 nginx" || "$output" == "700 www-data" ]] || { echo "$c: $output"; return 1; }
  done
}

@test "mm-web finds mm-core again after a restart, and at another address" {
  _core2() {
    docker run -d --name "$ID-core2" --network "$NET-2" --network-alias mm-core \
      -v "$T/core.conf:/etc/nginx/conf.d/default.conf:ro" "$IMAGE" >/dev/null
    docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$ID-core2"
  }
  docker network create "$NET-2" >/dev/null
  old="$(_core2)"
  docker run -d --name "$ID-web2" --network "$NET-2" -p 127.0.0.1::80 \
    -v "$T/web.conf:/etc/nginx/conf.d/default.conf:ro" -v "$T/rec:/recordings:ro" "$IMAGE" >/dev/null
  base="http://$(docker port "$ID-web2" 80/tcp | head -1)/_mm/recordings"
  until_sent "$base" first

  # The worst moment for a restart: nginx looks for mm-core while it is gone. From then on nginx
  # has no address for it, and looks again only ten seconds later.
  docker stop -t 0 "$ID-core2" >/dev/null
  for i in $(seq 1 60); do
    docker logs "$ID-web2" 2>&1 | grep -q 'mm-core could not be resolved' && break
    sleep .5
  done
  [ "$i" -lt 60 ]
  docker start "$ID-core2" >/dev/null
  for i in $(seq 1 60); do
    docker exec "$ID-web2" curl -s -o /dev/null http://mm-core:6167/ && break
    sleep .2
  done
  # mm-core answers, so recordings must be back at once, with the same rules as always.
  got="$(ask "$base" back)" || true
  [ "$got" = 200 ] || { echo "mm-core is back, but the recording's answer is $got"; return 1; }
  [ "$(ask "$base" back)" = 200 ]
  [ "$(code "$base/abc_rec1.webm?exp=99&sig=wrong")" = 403 ]
  [ "$(code "$base/other.webm?exp=99&sig=good-back")" = 403 ]
  sleep 1
  [ "$(asked good-back core2)" -eq 2 ]

  docker rm -f "$ID-core2" >/dev/null
  # takes the free address
  docker run -d --name "$ID-other" --network "$NET-2" "$IMAGE" >/dev/null
  new="$(_core2)"
  [ -n "$new" ]
  [ "$old" != "$new" ]
  until_sent "$base" second
}

@test "mm-web starts and shows pictures while mm-core is down, but no video" {
  [ "$DOWN_PICTURE" = 200 ]
  [ "$DOWN_VIDEO" = 500 ]
  in_log web 500 absent
}

@test "the all-in-one image logs a recording that fails while mm-core is down" {
  aio alone -p 127.0.0.1::8008
  base="http://$(docker port "$ID-alone" 8008/tcp | head -1)/_mm/recordings"
  curl -s -o /dev/null --retry 20 --retry-delay 1 --retry-all-errors "$base/abc_rec1.jpg"
  [ "$(ask "$base" absent)" = 500 ]
  in_log alone 500 absent
}

@test "mm-core gets nothing of the viewer's request but the link" {
  expect 206 "abc_rec1.webm?exp=99&sig=good-only" -r 0-1 -H "Cookie: a=b" -H "Authorization: Bearer t"
  sleep 1
  # both nginx files asked; nginx logs an absent header as "-"
  run docker logs "$ID-core"
  [ "$(grep -c '^SEEN GET /_mm/internal/v1/recordings/authorize \[---\] [0-9]* good-only$' <<<"$output")" -eq 2 ]
  run grep -E 'SEEN .*(HEAD|a=b|Bearer|bytes)' <<<"$output"
  [ "$status" -eq 1 ]
}

@test "a yes ends after a minute, also for a viewer who never stops asking" {
  [ "$KEPT" = "200 200" ]
  while :; do
    before="$(date +%s)"
    got="$(ask "$WEB" kept) $(ask "$AIO" kept)" || true
    # nginx counts in whole seconds
    [ "$before" -le "$((KEPT_TO + 62))" ] || break
    [ "$(date +%s)" -ge "$((KEPT_FROM + 59))" ] || [ "$got" = "200 200" ] || { echo "ended early: $got"; return 1; }
    sleep 1
  done
  [ "$got" = "403 403" ] || { echo "after a minute: $got"; return 1; }
}

# The last test, because it reads all that the others left in the logs: requests while mm-core
# was absent, hanging and restarting, and while the disk was full.
@test "links do not reach the logs" {
  # one that is served, one refused, one for a file that is gone, one for no recording at all
  for base in "$WEB" "$AIO"; do
    [ "$(code -A served "$base/abc_rec1.webm?$GOOD" -H "Referer: $base/abc_rec1.webm?$GOOD")" = 200 ]
    [ "$(code "$base/abc_rec1.webm?exp=99&sig=bad1")" = 403 ]
    [ "$(code "$base/missing.webm?$GOOD")" = 404 ]
    [ "$(code "$base/abc_rec1.html?$GOOD")" = 404 ]
  done
  in_log web 200 served
  sleep 1
  for c in web aio alone web2; do
    docker inspect "$ID-$c" >/dev/null 2>&1 || continue   # when this test runs alone
    run bash -c "docker logs '$ID-$c' 2>&1 | grep 'sig='"
    [ -z "$output" ] || { echo "$c:"; head -20 <<<"$output"; return 1; }
  done
}

@test "the mm-web image is not built with an nginx that is too old for its file" {
  check="$(sed -n 's/^RUN \(.*NGINX_VERSION.*\)$/\1/p' "$DOCKERFILE")"
  [ -n "$check" ]
  docker run --rm --name "$ID-check" --entrypoint sh "$IMAGE" -c "$check"
  run docker run --rm --name "$ID-check" --entrypoint sh "$DEBIAN_NGINX" -c "$check"
  echo "$output"
  [ "$status" -ne 0 ]
  [[ "$output" == *1.26.3*1.27.3* ]] || false
}
