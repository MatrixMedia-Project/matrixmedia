load helper
# Matrix's calls to report a channel or a person go to mm-core, everything beside them to Synapse.
# The real proxies answer here, because the rule has to beat the one for everything else of
# Matrix, and an id arrives in the address in an encoded form that each proxy reads in its own way.
#
# Another proxy works here too: MM_TEST_TRAEFIK_IMAGE=traefik:v3.5 bats matrix_reports.bats

WEB_IMAGE="$(sed -n 's/^FROM \(nginx:[^ ]*\).*/\1/p' "$DEPLOY_ROOT/../infra/docker/Dockerfile.web")"
PROXY_IMAGE="${MM_TEST_TRAEFIK_IMAGE:-$(sed -n 's/^TRAEFIK_IMAGE=//p' "$DEPLOY_ROOT/versions.env")}"

# Two servers that say who they are, Synapse on the port PORT.
names() {
  printf 'server { listen 6167; return 200 "mm-core\\n"; }\nserver { listen %s; return 200 "synapse\\n"; }\n' "$1"
}

setup_file() {
  if ! docker info >/dev/null 2>&1; then
    [ -z "${CI:-}" ] || { echo "docker is needed in CI" >&2; return 1; }
    return 0
  fi
  export T ID TRAEFIK ALLINONE
  T="$(mktemp -d)"; ID="mm-reports-$$"
  chmod 755 "$T"
  names 8008 > "$T/names.conf"
  # shellcheck disable=SC2016
  sed -e 's/\${MM_DOMAIN}/example.test/g' -e 's#\${MM_VPN_CIDR}#127.0.0.1/32#g' \
    "$DEPLOY_ROOT/templates/traefik-dynamic.tmpl.yaml" > "$T/dynamic.yaml"
  # The all-in-one image has everything on 127.0.0.1: the same two names, in the same nginx. Its
  # user is Debian's.
  { sed -e '$d' -e '/^user /d' "$DEPLOY_ROOT/../infra/docker/allinone/nginx.conf"; names 8009; echo '}'; } > "$T/allinone.conf"
  chmod -R a+rX "$T"

  docker network create "$ID" >/dev/null
  docker run -d --name "$ID-names" --network "$ID" --network-alias mm-core --network-alias synapse \
    -v "$T/names.conf:/etc/nginx/conf.d/default.conf:ro" "$WEB_IMAGE" >/dev/null
  docker run -d --name "$ID-traefik" --network "$ID" -p 127.0.0.1::443 \
    -v "$T/dynamic.yaml:/etc/traefik/dynamic.yaml:ro" "$PROXY_IMAGE" \
    --entrypoints.websecure.address=:443 --providers.file.filename=/etc/traefik/dynamic.yaml >/dev/null
  docker run -d --name "$ID-allinone" -p 127.0.0.1::8008 \
    -v "$T/allinone.conf:/etc/nginx/nginx.conf:ro" "$WEB_IMAGE" >/dev/null
  TRAEFIK="$(docker port "$ID-traefik" 443/tcp | head -1 | sed 's/.*://')"
  ALLINONE="$(docker port "$ID-allinone" | head -1 | sed 's/.*://')"
  for _ in $(seq 60); do
    [ "$(traefik /_matrix/client/versions)" = synapse ] && [ "$(allinone /_matrix/client/versions)" = synapse ] && return 0
    sleep 0.5
  done
  docker logs "$ID-traefik" >&2; docker logs "$ID-allinone" >&2; return 1
}

teardown_file() {
  [ -n "${ID:-}" ] || return 0
  docker rm -fv "$ID-names" "$ID-traefik" "$ID-allinone" >/dev/null 2>&1 || true
  docker network rm "$ID" >/dev/null 2>&1 || true
  rm -rf "$T"
}

setup() { [ -n "${ID:-}" ] || skip "docker is not running"; }

# Who answers a POST to PATH, exactly as it is written.
traefik() {
  curl -sk -m 10 -X POST --path-as-is --resolve "matrix.example.test:$TRAEFIK:127.0.0.1" \
    "https://matrix.example.test:$TRAEFIK$1"
}
allinone() { curl -s -m 10 -X POST --path-as-is "http://127.0.0.1:$ALLINONE$1"; }

@test "reports of channels and people arrive at mm-core" {
  v3=/_matrix/client/v3
  for path in "$v3/rooms/%21abc%3Aexample.test/report" "$v3/rooms/!abc:example.test/report" \
              "$v3/rooms/!31hneApxJ_1o-63DmFrpeqnkFfWppnzWso1JvH3ogLM/report" \
              "$v3/users/%40ana%3Aexample.test/report" "$v3/users/@ana:elsewhere.example/report" \
              "$v3/users/@ana=2eb_c-d.e+f:elsewhere.example:8448/report" \
              "$v3/users/%40ana%2Fb%3Aelsewhere.example/report"; do
    for proxy in traefik allinone; do
      run "$proxy" "$path"; [ "$output" = mm-core ] || { echo "$proxy $path: $output"; false; }
    done
  done
}

@test "everything beside them stays with Synapse" {
  v3=/_matrix/client/v3
  for path in "$v3/rooms/!abc:example.test/report/\$event" "$v3/rooms/!abc:example.test/state/a.type/report" \
              "$v3/rooms/!abc:example.test/send/m.room.message/report" "$v3/rooms/!abc:example.test/join" \
              "$v3/rooms/report" "$v3/user/@ana:example.test/report" "$v3/join/report" "$v3/report"; do
    for proxy in traefik allinone; do
      run "$proxy" "$path"; [ "$output" = synapse ] || { echo "$proxy $path: $output"; false; }
    done
  done
}
