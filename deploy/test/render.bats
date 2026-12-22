load helper
setup() {
  setup_tmp; source "$DEPLOY_ROOT/lib/common.sh"; source "$DEPLOY_ROOT/lib/render.sh"
  printf 'MM_DOMAIN=example.com\n' > "$MM_ROOT/.env"
  printf 'LK_API_SECRET=abc123\n'  > "$MM_ROOT/.env.secrets"
  mkdir -p "$MM_ROOT/templates" "$MM_ROOT/config"
  cp "$DEPLOY_ROOT/test/fixtures/sample.tmpl.yaml" "$MM_ROOT/templates/"
}
teardown() { teardown_tmp; }

@test "render substitutes set vars" {
  render_one "$MM_ROOT/templates/sample.tmpl.yaml" "$MM_ROOT/config/sample.yaml"
  grep -q 'server_name: example.com' "$MM_ROOT/config/sample.yaml"
  grep -q 'secret: abc123' "$MM_ROOT/config/sample.yaml"
}
@test "render leaves unrelated \${NOT_A_VAR} untouched" {
  render_one "$MM_ROOT/templates/sample.tmpl.yaml" "$MM_ROOT/config/sample.yaml"
  grep -q 'literal ${NOT_A_VAR} stays' "$MM_ROOT/config/sample.yaml"
}
@test "assert_rendered_clean dies on residual \${VAR}" {
  printf 'x: ${STILL_HERE}\n' > "$MM_ROOT/config/bad.yaml"
  run assert_rendered_clean "$MM_ROOT/config/bad.yaml"
  [ "$status" -ne 0 ]
}
@test "assert_rendered_clean passes on a fully-substituted file" {
  printf 'x: example.com\n' > "$MM_ROOT/config/good.yaml"
  run assert_rendered_clean "$MM_ROOT/config/good.yaml"
  [ "$status" -eq 0 ]
}
@test "rendered traefik-dynamic gates mm-switch metrics/health off the internet" {
  render_one "$DEPLOY_ROOT/templates/traefik-dynamic.tmpl.yaml" "$MM_ROOT/config/traefik-dynamic.yaml"
  grep -qF '!Path(`/_mm/switch/metrics`)' "$MM_ROOT/config/traefik-dynamic.yaml"
  grep -qF '!Path(`/_mm/switch/health`)'  "$MM_ROOT/config/traefik-dynamic.yaml"
  # compose label must stay in lockstep with the file-provider rule
  grep -qF '!Path(`/_mm/switch/metrics`)' "$DEPLOY_ROOT/docker-compose.tmpl.yml"
  grep -qF '!Path(`/_mm/switch/health`)'  "$DEPLOY_ROOT/docker-compose.tmpl.yml"
}

# FR-349b. GET /api/viewers returns every viewer id on the node, and viewer ids
# are derived from Matrix user ids, so an open endpoint on an internet-facing
# router discloses which Matrix users are watching which stream. The gate is at
# the application layer rather than on the router, because mm-core calls the same
# path WITH a server token and excluding it here would break the operator console.
@test "mm-switch viewer list is gated, and defaults closed when .env says nothing" {
  grep -qF 'MM_SWITCH_PRIVATE_VIEWER_LIST: ${MM_SWITCH_PRIVATE_VIEWER_LIST:-true}' \
    "$DEPLOY_ROOT/docker-compose.tmpl.yml"
  # An operator may flip it, so it must be documented — but the documented value
  # is the closed one.
  grep -qE '^MM_SWITCH_PRIVATE_VIEWER_LIST=true$' "$DEPLOY_ROOT/.env.example"
}

# FR-348. Fleet nodes refuse to boot without an auth secret; the origin may still
# run unsecured for single-host OSS installs. The origin must therefore SAY it is
# the origin, or a future default flip silently changes which one it is.
@test "the compose origin declares its node flavor" {
  grep -qE '^\s+MM_SWITCH_NODE_FLAVOR: origin$' "$DEPLOY_ROOT/docker-compose.tmpl.yml"
}

# ── the TURN server ──────────────────────────────────────────────────────────
# coturn sends data to any address a person with a TURN login names. It must not become a way
# into the networks behind it.
_coturn() { sed -n '/^  coturn:/,/^  [a-z-]*:$/p' "$DEPLOY_ROOT/docker-compose.tmpl.yml" | grep -vE '^[[:space:]]*#'; }
TURN_DENIED="0.0.0.0-0.255.255.255 10.0.0.0-10.255.255.255 100.64.0.0-100.127.255.255
127.0.0.0-127.255.255.255 169.254.0.0-169.254.255.255 172.16.0.0-172.31.255.255
192.0.0.0-192.0.0.255 192.168.0.0-192.168.255.255 198.18.0.0-198.19.255.255
240.0.0.0-255.255.255.255 ::1 64:ff9b::-64:ff9b::ffff:ffff
fc00::-fdff:ffff:ffff:ffff:ffff:ffff:ffff:ffff fe80::-febf:ffff:ffff:ffff:ffff:ffff:ffff:ffff"

@test "coturn refuses private, loopback, link-local and shared addresses, in compose and chart" {
  chart="$(cat "$DEPLOY_ROOT/helm/coturn/templates/configmap.yaml")"
  for range in $TURN_DENIED; do
    grep -qF -- "--denied-peer-ip=$range" <<<"$(_coturn)" || { echo "compose: $range"; return 1; }
    grep -qF -- "denied-peer-ip=$range" <<<"$chart" || { echo "chart: $range"; return 1; }
  done
  grep -q -- '--no-multicast-peers' <<<"$(_coturn)"
  # The one exception is coturn itself. It turns the public address into its own, so without
  # this two people who both use the relay could not reach each other.
  own="$(_coturn | sed -n 's/^ *ipv4_address: //p')"
  [ -n "$own" ]
  [ "$(_coturn | sed -n 's/^ *--allowed-peer-ip=//p')" = "$own" ]
  grep -qF -- '--allowed-peer-ip="$POD_IP"' "$DEPLOY_ROOT"/helm/coturn/templates/deployment.yaml
}

@test "coturn is alone on its network" {
  [ "$(_coturn | sed -n '/^    networks:/,$p' | sed -nE 's/^      (- )?([a-z][a-z-]*):?$/\2/p')" = "turn-net" ]
  [ "$(grep -cE '^      (- )?turn-net:?$' "$DEPLOY_ROOT/docker-compose.tmpl.yml")" -eq 1 ]
  sed -n '/^networks:/,$p' "$DEPLOY_ROOT/docker-compose.tmpl.yml" | grep -q '^  turn-net:'
}

@test "mm-switch gets no TURN login, which it never used" {
  ! grep -q 'MM_SWITCH_TURN' "$DEPLOY_ROOT/docker-compose.tmpl.yml" || false
  ! grep -rq 'MM_SWITCH_TURN' "$DEPLOY_ROOT/../services/mm-switch" --include='*.go' || false
  source "$DEPLOY_ROOT/lib/rotate.sh"
  [ "$(_rotate_plan TURN_PASS | cut -d'|' -f5)" = "coturn" ]
}

@test "no comment suggests the database owner's login for coturn" {
  ! grep -q 'psql-userdb=.*mm_admin' "$DEPLOY_ROOT/docker-compose.tmpl.yml" || false
}
