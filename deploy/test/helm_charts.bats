load helper

# The project ships two Helm charts: infra/helm/matrixmedia (the documented one) and
# deploy/helm/mm-core (part of the stack chart). Both are rendered here, because the
# mistakes this file guards against were all valid YAML that `helm lint` accepts: an
# image name under an account the project does not control, health checks on a route
# that answers 401 to the kubelet, and a database password in a ConfigMap.
#
# helm-validate sets MM_REQUIRE_HELM=1, so there a missing helm is a failure, not a skip.

CHART="$DEPLOY_ROOT/../infra/helm/matrixmedia"
STACK_CHART="$DEPLOY_ROOT/helm/mm-core"

setup() {
  setup_tmp
  if ! command -v helm >/dev/null; then
    [ -z "${MM_REQUIRE_HELM:-}" ] || { echo "helm is required here"; return 1; }
    skip "helm is not installed"
  fi
}
teardown() { teardown_tmp; }

render() { helm template mm "$CHART" --set ingress.enabled=true "$@"; }
render_stack() { helm template mm "$STACK_CHART" --set ingress.host=mm.example.com "$@"; }

# The path of one probe of the server container: probe_path <rendered> <probe>
probe_path() {
  sed -n "/^ *$2:/,/^ *[a-z]*Probe:/p" <<<"$1" | sed -n 's/^ *path: *//p' | head -n 1
}

@test "charts: every image is the project's own or a known third-party one" {
  local out image images
  out="$(render)"$'\n'"$(render_stack)"
  images="$(sed -n 's/^ *image: *//p' <<<"$out" | tr -d '"' | sort -u)"
  [ -n "$images" ]
  while read -r image; do
    case "$image" in
      ghcr.io/matrixmedia-project/matrixmedia-*:*) ;;
      busybox:*) ;;
      *) echo "unexpected image: $image"; return 1 ;;
    esac
  done <<<"$images"
}

@test "charts: the default image is the version this release pins" {
  local version
  version="$(sed -n 's/^MM_VERSION=//p' "$DEPLOY_ROOT/versions.env")"
  [ -n "$version" ]
  render       | grep -q "matrixmedia-mm-core:$version\"\{0,1\}$"
  render_stack | grep -q "matrixmedia-mm-core:$version\"\{0,1\}$"
}

@test "charts: readiness asks the database route, liveness and startup do not" {
  local out
  for out in "$(render)" "$(render_stack)"; do
    [ "$(probe_path "$out" readinessProbe)" = /readyz ]
    # A database outage must take the pod out of the Service, not restart it.
    [ "$(probe_path "$out" livenessProbe)" = /.well-known/matrix/matrixmedia ]
    [ "$(probe_path "$out" startupProbe)" = /.well-known/matrix/matrixmedia ]
  done
}

@test "charts: no probe uses the admin API, which needs a login" {
  local out
  for out in "$(render)" "$(render_stack)"; do
    ! grep -A 3 'httpGet:' <<<"$out" | grep -qE '/_mm/admin|port: admin' || false
  done
}

@test "charts: the database address is in the Secret, not in a ConfigMap" {
  render --set config.database.url=postgres://u:p@db/x > "$MM_ROOT/out.yaml"
  ! grep -q 'postgres://' "$MM_ROOT/out.yaml" || false
  sed -n '/^kind: Secret/,/^---/p' "$MM_ROOT/out.yaml" \
    | grep -q "MM_DATABASE_URL: \"$(printf %s postgres://u:p@db/x | base64)\""
}

@test "charts: the pool size setting has the name the server reads" {
  render --set config.database.maxConnections=7 > "$MM_ROOT/out.yaml"
  grep -q 'MM_PG_MAX_CONNS: "7"' "$MM_ROOT/out.yaml"
  grep -rq 'MM_PG_MAX_CONNS' "$DEPLOY_ROOT/../crates/mm-db/src/postgres.rs"
}

@test "charts: links and image names never point at the other account" {
  # github.com/matrixmedia and ghcr.io/matrixmedia belong to an account whose owner the
  # project does not know. An image published there would be run by whoever installs.
  local hits
  hits="$(grep -rnE '(github\.com|ghcr\.io)/matrixmedia/' \
    "$CHART" "$DEPLOY_ROOT/helm" "$DEPLOY_ROOT/argocd" || true)"
  [ -z "$hits" ] || { echo "$hits"; return 1; }
  ! grep -rn -e 'MM_REGISTRY=ghcr\.io/matrixmedia$' -e 'MM_REGISTRY:-ghcr\.io/matrixmedia}' \
    "$DEPLOY_ROOT/test/local-up.sh" "$DEPLOY_ROOT/../.github/workflows" "$DEPLOY_ROOT/../examples" || false
}

@test "docs: image names and links are the project's own" {
  cd "$DEPLOY_ROOT/.."
  # "matrixmedia/mm-core" without a registry means Docker Hub, where the project has no account.
  hits="$(grep -rnE '(^|[^-/a-z])matrixmedia/mm-(core|switch|web)|ghcr\.io/matrixmedia/' docs dist || true)"
  [ -z "$hits" ] || { echo "$hits"; return 1; }
  hits="$(grep -nE 'github\.com/matrixmedia/' docs/deployment.md docs/upgrade-guide.md docs/known-limitations.md dist/README.md || true)"
  [ -z "$hits" ] || { echo "$hits"; return 1; }
}

# ── public paths ─────────────────────────────────────────────────────────────
# mm-core serves internal routes on the port the Ingress points to, so each public path is
# named. The installer's own proxy and the all-in-one image do the same.
PUBLIC_PATHS="/.well-known/matrix/matrixmedia
/.well-known/matrixmedia
/_mm/admin
/_mm/client
/_mm/federation/v1
/_mm/fleet
/_mm/webhooks
/_mm/widget
/mm/v1"

# The paths of the Ingress in a rendered chart, sorted.
ingress_paths() { sed -n '/^kind: Ingress/,/^---/p' <<<"$1" | sed -n 's/^ *- path: *//p' | tr -d '"' | sort; }

@test "charts: the Ingress names every public path and no other" {
  [ "$(ingress_paths "$(render)")" = "$PUBLIC_PATHS" ]
  [ "$(ingress_paths "$(render_stack)")" = "$PUBLIC_PATHS" ]
}

@test "charts: the documented install command, which sets only the host, gets the same paths" {
  out="$(render --set 'ingress.hosts[0].host=mm.example.org')"
  [ "$(ingress_paths "$out")" = "$PUBLIC_PATHS" ]
  grep -q 'host: "mm.example.org"' <<<"$out"
}

@test "charts: a values file with paths of its own keeps them" {
  out="$(render --set 'ingress.hosts[0].host=a.example' --set 'ingress.hosts[0].paths[0].path=/own' \
                --set 'ingress.hosts[0].paths[0].pathType=Exact')"
  [ "$(ingress_paths "$out")" = "/own" ]
  grep -q 'pathType: Exact' <<<"$out"
}

@test "every public path is one mm-core or a page really serves" {
  api="$DEPLOY_ROOT/../crates/mm-api/src"
  for p in /_mm/client /_mm/fleet /_mm/federation /_mm/webhooks /_mm/widget /_mm/admin /mm/v1; do
    grep -q "nest(\"$p" "$api/lib.rs" || { echo "no route $p"; return 1; }
  done
  grep -q '"/.well-known/matrix/matrixmedia"' "$api/wellknown.rs"
}

@test "the proxy examples in the manual guide publish the same paths, and nothing internal" {
  doc="$DEPLOY_ROOT/../docs/deploy-poc.md"
  nginx="$(sed -n '/^\*\*Nginx\*\*/,/^\*\*Traefik\*\*/p' "$doc")"
  traefik="$(sed -n '/^\*\*Traefik\*\*/,/^## Firewall/p' "$doc")"
  while read -r p; do
    grep -qF "${p#/}" <<<"$(tr -d '\\' <<<"$nginx")" || { echo "nginx: $p"; return 1; }
    grep -qF "PathPrefix(\`$p\`)" <<<"$traefik" || { echo "traefik: $p"; return 1; }
  done <<<"$PUBLIC_PATHS"
  ! grep -q 'location /_mm/ \|location / ' <<<"$nginx" || false
  ! grep -qF 'PathPrefix(`/_mm`)' <<<"$traefik" || false
  # The port behind the proxy stays closed.
  ! grep -q 'ufw allow 6167' "$doc" || false
}
