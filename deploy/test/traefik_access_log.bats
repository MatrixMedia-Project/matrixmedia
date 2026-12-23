load helper
# What the public proxy writes about a request, seen in the pinned Traefik itself with the flags
# of the compose template: the options and their defaults differ between Traefik versions.

COMPOSE="$DEPLOY_ROOT/docker-compose.tmpl.yml"
NAME="mm-traefik-log-$$"

setup() {
  # shellcheck disable=SC1091
  source "$DEPLOY_ROOT/versions.env"
}

teardown() { docker rm -f "$NAME" >/dev/null 2>&1 || true; }

# access_log_flags -- the --accesslog flags of the template's traefik service, one per line
access_log_flags() {
  awk '$0 == "  traefik:" { on = 1; next } on && /^  [a-z]/ { exit } on && $1 == "-" && $2 ~ /^--accesslog/ { print $2 }' "$COMPOSE"
}

# logged MODE [FLAG...] -- the log lines of a request whose query and Referer hold a recording link,
# with the template's flags. MODE is what its two "defaultmode" flags say: drop, as in the template,
# or keep.
logged() {
  local mode="$1" flags=() f base; shift
  while IFS= read -r f; do flags+=("${f/%defaultmode=drop/defaultmode=$mode}"); done < <(access_log_flags)
  docker run -d --name "$NAME" -p 127.0.0.1::80 "$TRAEFIK_IMAGE" \
    --entrypoints.web.address=:80 "${flags[@]}" "$@" >/dev/null || return 1
  base="http://$(docker port "$NAME" 80/tcp | head -1)/_mm/recordings"
  # In its first moments Traefik answers without logging, so ask until a line is there.
  for _ in $(seq 1 20); do
    curl -s -o /dev/null -H "Referer: $base/b.webm?exp=1&sig=REFERERSIG" "$base/a.webm?exp=1&sig=QUERYSIG" || true
    sleep 1
    docker logs "$NAME" 2>&1 | grep 'a\.webm' && return 0
  done
  docker logs "$NAME" 2>&1; return 1
}

@test "the access log has the path of a request, without its query string and Referer" {
  if ! docker info >/dev/null 2>&1; then
    [ -z "${CI:-}" ] || { echo "docker is needed in CI" >&2; return 1; }
    skip "docker is not running"
  fi
  run logged drop
  echo "$output"
  [ "$status" -eq 0 ]
  [[ "$output" == *'"GET /_mm/recordings/a.webm HTTP/1.1" 404 '* ]] || false
  [[ "$output" != *REFERERSIG* && "$output" != *QUERYSIG* ]] || false

  # The same flags must be enough for whoever switches the log to JSON.
  docker rm -f "$NAME" >/dev/null
  run logged drop --accesslog.format=json
  echo "$output"
  [ "$status" -eq 0 ]
  [[ "$output" == *'"RequestPath":"/_mm/recordings/a.webm"'* ]] || false
  [[ "$output" != *REFERERSIG* && "$output" != *QUERYSIG* ]] || false

  # It is these flags that keep both out: the same request leaves both in the log without them.
  docker rm -f "$NAME" >/dev/null
  run logged keep --accesslog.format=json
  echo "$output"
  [ "$status" -eq 0 ]
  [[ "$output" == *REFERERSIG* && "$output" == *QUERYSIG* ]] || false
}

@test "without versions.env compose starts a Traefik that knows the same flags" {
  grep -qxF "    image: \${TRAEFIK_IMAGE:-$TRAEFIK_IMAGE}" "$COMPOSE"
}
