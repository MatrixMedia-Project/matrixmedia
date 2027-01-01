load helper
# The frame of a creator is the only address that other websites may show inside their own
# pages. The real proxy and the real nginx answer here, because the two read a path one after
# the other, each in its own way: a spelling that the proxy takes for the frame and nginx for
# the dashboard would put a sign-in into foreign pages. Text checks cannot show that.
#
# Another proxy works here too: MM_TEST_TRAEFIK_IMAGE=traefik:v3.5 bats creator_frame.bats

WEB_IMAGE="$(sed -n 's/^FROM \(nginx:[^ ]*\).*/\1/p' "$DEPLOY_ROOT/../infra/docker/Dockerfile.web")"
PROXY_IMAGE="${MM_TEST_TRAEFIK_IMAGE:-$(sed -n 's/^TRAEFIK_IMAGE=//p' "$DEPLOY_ROOT/versions.env")}"
PAGES=(viewer dashboard studio chat hub live tv)

setup_file() {
  if ! docker info >/dev/null 2>&1; then
    [ -z "${CI:-}" ] || { echo "docker is needed in CI" >&2; return 1; }
    return 0
  fi
  export T ID PORT
  T="$(mktemp -d)"; ID="mm-frame-$$"
  chmod 755 "$T"
  # As render_one does it: only the listed variables are replaced.
  # shellcheck disable=SC2016
  sed 's/\${MM_DOMAIN}/example.test/g' "$DEPLOY_ROOT/templates/nginx.tmpl.conf" > "$T/web.conf"
  # shellcheck disable=SC2016
  sed -e 's/\${MM_DOMAIN}/example.test/g' -e 's#\${MM_VPN_CIDR}#127.0.0.1/32#g' \
    "$DEPLOY_ROOT/templates/traefik-dynamic.tmpl.yaml" > "$T/dynamic.yaml"
  # Every page says only whose it is.
  for page in "${PAGES[@]}"; do
    mkdir -p "$T/html/$page"; printf '%s' "$page" > "$T/html/$page/index.html"
  done
  chmod -R a+rX "$T"

  docker network create "$ID" >/dev/null
  docker run -d --name "$ID-web" --network "$ID" --network-alias mm-web \
    -v "$T/web.conf:/etc/nginx/conf.d/default.conf:ro" -v "$T/html:/usr/share/nginx/html:ro" \
    "$WEB_IMAGE" >/dev/null
  docker run -d --name "$ID-proxy" --network "$ID" -p 127.0.0.1::443 \
    -v "$T/dynamic.yaml:/etc/traefik/dynamic.yaml:ro" "$PROXY_IMAGE" \
    --entrypoints.websecure.address=:443 --providers.file.filename=/etc/traefik/dynamic.yaml >/dev/null
  PORT="$(docker port "$ID-proxy" 443/tcp | head -1 | sed 's/.*://')"
  for _ in $(seq 60); do
    [ "$(get /_mm/viewer/ | tail -1)" = viewer ] && return 0
    sleep 0.5
  done
  docker logs "$ID-proxy" >&2; return 1
}

teardown_file() {
  [ -n "${ID:-}" ] || return 0
  docker rm -fv "$ID-web" "$ID-proxy" >/dev/null 2>&1 || true
  docker network rm "$ID" >/dev/null 2>&1 || true
  rm -rf "$T"
}

setup() { [ -n "${ID:-}" ] || skip "docker is not running"; }

# get PATH -- the headers and the body, for the path exactly as it is written
get() {
  curl -sk -i -m 10 --path-as-is --resolve "matrix.example.test:$PORT:127.0.0.1" \
    "https://matrix.example.test:$PORT$1" | tr -d '\r'
}

@test "the frame of a creator may be shown by other sites, and loads only from this server" {
  for name in nova No.va a=b a+b .nova x..y nova-2 _nova; do
    run get "/_mm/viewer/frame/$name?light"
    [[ "$output" == *$'\n\nviewer' ]] || { echo "$name: $output"; false; }
    ! grep -qi '^x-frame-options:' <<< "$output" || { echo "$name: $output"; false; }
    ! grep -qi 'frame-ancestors' <<< "$output" || false
    grep -qix "content-security-policy: default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; base-uri 'none'; form-action 'none'" <<< "$output"
    # The other safety headers stay.
    grep -qi '^strict-transport-security: max-age=31536000' <<< "$output"
    grep -qi '^x-content-type-options: nosniff' <<< "$output"
    grep -qi '^referrer-policy: strict-origin-when-cross-origin' <<< "$output"
  done
}

@test "every other page stays forbidden in the pages of others" {
  for path in /_mm/viewer/ /_mm/viewer/creator/nova /_mm/viewer/watch/abc /_mm/viewer/embed/abc \
              /_mm/dashboard/ /_mm/dashboard/login /_mm/studio/ /_mm/chat/ /_mm/hub/ /_mm/live/ /_mm/tv/; do
    run get "$path"
    grep -qi '^x-frame-options: DENY$' <<< "$output" || { echo "$path: $output"; false; }
  done
}

@test "a TV gets its page, and nothing else is under that address" {
  [ "$(get /_mm/tv/ | tail -1)" = tv ]
  run get '/_mm/tv/?__castAppId__=0F1E2D3C'
  [[ "$output" == *$'\n\ntv' ]] || { echo "$output"; false; }
  run get /_mm/tv
  grep -qi '^location: /_mm/tv/' <<< "$output" || { echo "$output"; false; }
  run get /_mm/tv/nothing
  [[ "$output" == *" 404"* && "$output" != *$'\n\ntv' ]] || { echo "$output"; false; }
}

@test "no spelling of the frame's address leads to a page that is not the frame" {
  frame='/_mm/viewer/frame'
  for path in "$frame" "$frame/" "$frame//" "$frame//nova" "$frame/nova/" "$frame/nova//" "$frame/nova/x" \
              "$frame/." "$frame/.." "$frame/..." "$frame/%2e%2e" "$frame/%2e%2e/creator/nova" \
              "$frame/../creator/nova" "$frame/nova/../../creator/nova" "$frame/nova/../../../dashboard/" \
              "$frame/..%2fcreator%2fnova" "$frame/..%2f..%2fdashboard%2f" "$frame/nova%2f..%2f..%2f..%2fdashboard%2f" \
              "$frame/..%5c..%5cdashboard" "$frame/nova%00" "$frame/nova%0a" "$frame/nova%20" "$frame/nova;x" \
              "$frame/nova%3f" "$frame/nova%23" "$frame/%252e%252e%252fdashboard" "$frame/index.html/../../../dashboard/" \
              /_mm/viewer/%66rame/nova /_mm/viewer/%66rame/..%2f..%2fdashboard%2f /_mm//viewer/frame/nova \
              /_mm/viewer//frame/nova /_mm/dashboard/../viewer/frame/nova /_mm/viewer/Frame/nova \
              /_mm/viewer/creator/nova/../../frame/nova /_mm/viewer/frame%2fnova \
              '/_mm/viewer/;/frame/nova' '/_mm/viewer/frame/nova/.;' '/_mm/viewer/creator/..;/frame/nova' \
              '/_mm/dashboard/..;/viewer/frame/nova' '/_mm/studio/..;x/viewer/frame/nova' \
              /_mm/viewer/creator/..%2fframe%2fnova /_mm/dashboard/..%2fviewer%2fframe%2fnova; do
    answer="$(get "$path")"
    head="${answer%%$'\n\n'*}" body="${answer#*$'\n\n'}"
    # Forbidden in frames; or the viewer, which inside another site draws the frame or nothing
    # (mayShow in frameAddress.ts). Never another program.
    grep -qi '^x-frame-options: DENY$' <<< "$head" || [ "$body" = viewer ] ||
      { echo "$path: $answer"; false; }
  done
}

@test "the viewer and the proxy have one rule for the frame" {
  # Here too, because a change of deploy/ alone runs no test of the viewer.
  proxy="$(sed -n 's/.*PathRegexp(`\([^`]*frame[^`]*\)`).*/\1/p' "$DEPLOY_ROOT/templates/traefik-dynamic.tmpl.yaml")"
  viewer="$(sed -n 's/^export const FRAME = \/\(.*\)\/;$/\1/p' "$DEPLOY_ROOT/../web/packages/mm-viewer/src/frameAddress.ts" |
    sed -e 's#\\/#/#g' -e 's#/(\(.*\))\$$#/\1$#')"
  [ -n "$proxy" ] && [ "$proxy" = "$viewer" ] || { echo "proxy $proxy"; echo "viewer $viewer"; false; }
}
