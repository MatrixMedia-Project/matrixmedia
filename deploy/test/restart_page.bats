load helper
# While mm-web restarts, people see a page that says so, not "Bad Gateway". The real proxy and
# the real nginx answer here: what an error page keeps of the first answer, and what it takes
# from the request, is decided in Traefik and stands in no file of ours.
#
# Another proxy works here too: MM_TEST_TRAEFIK_IMAGE=traefik:v3.5 bats restart_page.bats

PAGE_IMAGE="$(sed -n 's/^RESTART_PAGE_IMAGE=//p' "$DEPLOY_ROOT/versions.env")"
PROXY_IMAGE="${MM_TEST_TRAEFIK_IMAGE:-$(sed -n 's/^TRAEFIK_IMAGE=//p' "$DEPLOY_ROOT/versions.env")}"

setup_file() {
  if ! docker info >/dev/null 2>&1; then
    [ -z "${CI:-}" ] || { echo "docker is needed in CI" >&2; return 1; }
    return 0
  fi
  export T ID PORT
  T="$(mktemp -d)"; ID="mm-restart-$$"
  chmod 755 "$T"
  # As render_one does it: only the listed variables are replaced.
  # shellcheck disable=SC2016
  sed -e 's/\${MM_DOMAIN}/example.test/g' -e 's#\${MM_VPN_CIDR}#127.0.0.1/32#g' \
    "$DEPLOY_ROOT/templates/traefik-dynamic.tmpl.yaml" > "$T/dynamic.yaml"
  cp "$DEPLOY_ROOT/templates/restart-page-nginx.tmpl.conf" "$T/page.conf"
  cp "$DEPLOY_ROOT/templates/restart-page.tmpl.html" "$T/page.html"
  # A stand-in for mm-web.
  printf 'server { listen 80; location / { default_type text/html; return 200 "the app"; }\n  location /_mm/ads/gone { return 404 "not there"; } location /_mm/ads/broken { return 500 "its own error"; } }\n' \
    > "$T/web.conf"
  chmod -R a+rX "$T"

  docker network create "$ID" >/dev/null
  docker run -d --name "$ID-web" --network "$ID" --network-alias mm-web \
    -v "$T/web.conf:/etc/nginx/conf.d/default.conf:ro" "$PAGE_IMAGE" >/dev/null
  docker run -d --name "$ID-page" --network "$ID" --network-alias restart-page \
    -v "$T/page.conf:/etc/nginx/conf.d/default.conf:ro" \
    -v "$T/page.html:/usr/share/nginx/html/index.html:ro" "$PAGE_IMAGE" >/dev/null
  docker run -d --name "$ID-proxy" --network "$ID" -p 127.0.0.1::443 \
    -v "$T/dynamic.yaml:/etc/traefik/dynamic.yaml:ro" "$PROXY_IMAGE" \
    --entrypoints.websecure.address=:443 --providers.file.filename=/etc/traefik/dynamic.yaml >/dev/null
  PORT="$(docker port "$ID-proxy" 443/tcp | head -1 | sed 's/.*://')"
  for _ in $(seq 60); do
    [ "$(get /_mm/viewer/ | tail -1)" = "the app" ] && return 0
    sleep 0.5
  done
  docker logs "$ID-proxy" >&2; return 1
}

teardown_file() {
  [ -n "${ID:-}" ] || return 0
  docker rm -fv "$ID-web" "$ID-page" "$ID-proxy" >/dev/null 2>&1 || true
  docker network rm "$ID" >/dev/null 2>&1 || true
  rm -rf "$T"
}

setup() { [ -n "${ID:-}" ] || skip "docker is not running"; }

# The next test starts with everything running.
teardown() {
  [ -n "${ID:-}" ] || return 0
  docker start "$ID-web" "$ID-page" >/dev/null
  for _ in $(seq 40); do
    [ "$(get /_mm/viewer/ | tail -1)" = "the app" ] && return 0
    sleep 0.25
  done
}

# get PATH [CURL OPTION...] -- the headers and the body
get() {
  local path="$1"; shift
  curl -sk -i -m 10 --resolve "matrix.example.test:$PORT:127.0.0.1" "$@" \
    "https://matrix.example.test:$PORT$path" | tr -d '\r'
}

# is_the_page ANSWER -- the whole page, with an error code
is_the_page() {
  [[ "$(head -1 <<< "$1")" =~ ^HTTP/[0-9.]+\ 502 ]] && grep -q '<h1>The server is restarting</h1>' <<< "$1" &&
    [ "$(tail -1 <<< "$1")" = '</html>' ]
}

@test "while mm-web is there, its own answers go through, the errors too" {
  [ "$(get / | tail -1)" = "the app" ]
  [[ "$(get /_mm/ads/gone)" == *' 404'*'not there' ]] || false
  [[ "$(get /_mm/ads/broken)" == *' 500'*'its own error' ]] || false
}

@test "without mm-web every page says that the server is restarting, and stays an error" {
  docker stop -t 1 "$ID-web" >/dev/null           # its name is gone from the network
  for path in / /_mm/viewer/ /_mm/viewer/watch/abc?x=1 /_mm/dashboard/ /_mm/studio/ /_mm/chat/ /_mm/hub/; do
    run get "$path"
    is_the_page "$output" || { echo "$path: $output"; false; }
    grep -qi '^content-type: text/html' <<< "$output"
    grep -qi '^cache-control: no-store' <<< "$output"
    # The headers that every page of this server has.
    grep -qi '^x-frame-options: DENY' <<< "$output"
    grep -qi '^strict-transport-security: max-age=31536000' <<< "$output"
  done
}

@test "the page comes as well while mm-web is there but does not listen yet" {
  docker stop -t 1 "$ID-web" >/dev/null
  docker run -d --name "$ID-deaf" --network "$ID" --network-alias mm-web --entrypoint sleep "$PAGE_IMAGE" 60 >/dev/null
  run get /_mm/viewer/
  docker rm -f "$ID-deaf" >/dev/null
  is_the_page "$output" || { echo "$output"; false; }
}

@test "what the browser knows of the real page does not shorten this one" {
  docker stop -t 1 "$ID-web" >/dev/null
  local when; when="$(docker exec "$ID-page" date -u -r /usr/share/nginx/html/index.html '+%a, %d %b %Y %H:%M:%S GMT')"
  run get /_mm/viewer/ -H "If-Modified-Since: $when"
  is_the_page "$output" || { echo "If-Modified-Since: $output"; false; }
  run get /_mm/viewer/ -H 'If-None-Match: "65f0-1"'
  is_the_page "$output" || { echo "If-None-Match: $output"; false; }
  run get /_mm/viewer/ -H 'Range: bytes=0-99'
  is_the_page "$output" || { echo "Range: $output"; false; }
}

@test "the page's own question is answered: an error while mm-web is away, none when it is back" {
  docker stop -t 1 "$ID-web" >/dev/null
  [[ "$(get /_mm/viewer/ -I | head -1)" == *' 502'* ]] || false
  docker start "$ID-web" >/dev/null
  for _ in $(seq 40); do [[ "$(get /_mm/viewer/ -I | head -1)" == *' 200'* ]] && return 0; sleep 0.25; done
  false
}

@test "apps get the bare error, never a page" {
  # Nothing answers for these here. Phones and programs read them, not people.
  for path in /_mm/client/v1/register/terms /mm/v1/streams /_mm/fleet/v1/streams/x/api/viewers \
              /_mm/switch/api/whep/x /_matrix/client/versions /.well-known/matrixmedia/client; do
    run get "$path"
    [[ "$(head -1 <<< "$output")" == *' 502'* ]] || { echo "$path: $output"; false; }
    [ "$(tail -1 <<< "$output")" = 'Bad Gateway' ] || { echo "$path: $output"; false; }
  done
}

@test "if the page is away too, the error is the one there was before" {
  docker stop -t 1 "$ID-web" "$ID-page" >/dev/null
  run get /_mm/viewer/
  [[ "$(head -1 <<< "$output")" =~ \ 50[0-9] ]] || { echo "$output"; false; }
  docker start "$ID-web" >/dev/null                # and it does no harm to the real pages
  for _ in $(seq 40); do [ "$(get /_mm/viewer/ | tail -1)" = "the app" ] && return 0; sleep 0.25; done
  false
}

@test "the installer writes the page so that the small web server can read it, whatever the umask" {
  # nginx reads it as a user of its own. Unreadable, the container would never be healthy, and the
  # install or the upgrade would stop there. The mode is looked at, not the answer of a container:
  # Docker on a Mac lets every container read every file.
  local mask root
  for mask in 022 027 077; do
    root="$T/root-$mask"; mkdir -p "$root/templates"
    cp "$DEPLOY_ROOT"/templates/restart-page* "$root/templates/"
    printf 'MM_DOMAIN=example.test\n' > "$root/.env"
    ( umask "$mask"; export MM_ROOT="$root"
      # shellcheck disable=SC1091
      source "$DEPLOY_ROOT/lib/common.sh"; source "$DEPLOY_ROOT/lib/render.sh"; render_templates )
    cmp "$root/config/restart-page.html" "$DEPLOY_ROOT/templates/restart-page.tmpl.html"
    [ "$(file_mode "$root/config/restart-page.html")" = 644 ] || { echo "umask $mask"; ls -l "$root/config"; false; }
  done
}

@test "the page loads nothing, and has no name that the installer would fill in" {
  local page="$DEPLOY_ROOT/templates/restart-page.tmpl.html"
  # A picture, style or script at another address would be asked of the server that is away.
  ! grep -nE '(src|href|action)="[^#"d]|url\([^#]|@import|https?://' "$page" || false
  # shellcheck disable=SC2016
  ! grep -nE '\$\{[A-Z0-9_]+\}' "$page" "$DEPLOY_ROOT/templates/restart-page-nginx.tmpl.conf" || false
}

@test "the page is not served from an image that an update replaces" {
  local block
  block="$(awk '/^  restart-page:$/ { on = 1; next } on && /^  [a-z#]/ { exit } on' "$DEPLOY_ROOT/docker-compose.tmpl.yml")"
  grep -qF "image: \${RESTART_PAGE_IMAGE:-$PAGE_IMAGE}" <<< "$block"
  ! grep -q 'matrixmedia' <<< "$block" || false
  [[ "$PAGE_IMAGE" =~ ^nginx:[0-9]+\.[0-9]+\.[0-9]+-alpine$ ]] || { echo "$PAGE_IMAGE is a tag that moves"; false; }
  # And not in the list of what a merge restarts on the stage server.
  ! grep -A12 'up -d' "$DEPLOY_ROOT/../.github/workflows/deploy-stage.yml" | grep -q 'restart-page' || false
}
