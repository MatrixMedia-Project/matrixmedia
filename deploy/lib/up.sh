# shellcheck shell=bash
: "${MM_ROOT:=/opt/mm}"

# wait_healthy PROJECT [TIMEOUT_SEC] -- 0 once no container is "health: starting"
# and none is unhealthy/Exited/Restarting; 1 on timeout. Containers without a
# healthcheck count as fine once "Up". `|| true` keeps grep-no-match from
# tripping set -e/pipefail.
wait_healthy() {
  local proj="$1" timeout="${2:-300}" waited=0 statuses starting bad
  while :; do
    statuses="$(docker ps -a --filter "label=com.docker.compose.project=$proj" --format '{{.Status}}')"
    starting="$(printf '%s\n' "$statuses" | grep -c 'health: starting' || true)"
    bad="$(printf '%s\n' "$statuses" | grep -cE 'unhealthy|Exited|Restarting' || true)"
    if [ "$starting" -eq 0 ] && [ "$bad" -eq 0 ]; then return 0; fi
    waited=$((waited + 5))
    if [ "$waited" -ge "$timeout" ]; then
      docker ps --filter "label=com.docker.compose.project=$proj"
      return 1
    fi
    sleep 5
  done
}

# MM_RECORDINGS_OWNER_SH -- run by `sh` as root in the mm-switch image. Changes the folder
# itself, never what is in it: a server with years of recordings must not wait for that, and
# nginx reads the files as they are.
#
# The numbers come from the image that is about to run, so an image that numbers its user
# differently still gets a folder it can write to. 1777, as /tmp: LiveKit's recorder writes
# here as a third user. Everyone can create files, but delete only their own; mm-switch owns
# the folder and can delete all.
# shellcheck disable=SC2016  # expanded by the container's sh, not here
MM_RECORDINGS_OWNER_SH='d=/data/recordings
chown "$(id -u mmswitch 2>/dev/null || echo 100):$(id -g mmswitch 2>/dev/null || echo 101)" "$d" && chmod 1777 "$d"'

# fix_recordings_owner [PROJECT] -- let mm-switch write recordings. Call it with the images
# pulled and before the services start.
#
# Docker creates the volume with the owner root. `compose run` and not `docker run`: it takes
# the pinned image, and a volume it has to create belongs to the project. A failure is not a
# reason to keep a whole server down, so it warns.
fix_recordings_owner() {
  local proj="${1:-matrixmedia}"
  compose_env_files
  docker compose "${MM_ENV_FILES[@]}" -f "$MM_ROOT/docker-compose.yml" -p "$proj" \
      run --rm --no-deps -T --user 0 --entrypoint sh mm-switch -c "$MM_RECORDINGS_OWNER_SH" </dev/null \
    || warn "could not set the owner of the recordings folder: recording may fail. Try again with: mmctl upgrade"
}

# ensure_caption_role [PROJECT] -- create mm_caption_worker, give it its rights and set its
# password. Call it once mm-core is healthy: the grants need the tables mm-core creates.
#
# Safe at every install, upgrade and restore. mm-caption-worker waits and tries its login
# again until this has run, so a failure costs captions, not the server.
MM_SQL_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../sql" && pwd)"
ensure_caption_role() {
  local proj="${1:-matrixmedia}" pass
  pass="$(sed -n 's/^POSTGRES_CAPTION_WORKER_PASS=//p' "$MM_ROOT/.env.secrets" 2>/dev/null | head -1 || true)"
  [ -n "$pass" ] || return 0     # a restored older config: its worker uses the old login
  compose_env_files
  # The password goes in on stdin: a command line shows in the process list.
  { cat "$MM_SQL_DIR/mm_caption_worker_role.sql"
    printf "ALTER ROLE mm_caption_worker PASSWORD '%s';\n" "$pass"
  } | docker compose "${MM_ENV_FILES[@]}" -f "$MM_ROOT/docker-compose.yml" -p "$proj" \
      exec -T mm-postgres psql -q -v ON_ERROR_STOP=1 -U postgres -d matrixmedia -f - >/dev/null \
    || warn "could not set up the database role mm_caption_worker: recordings get no captions until it exists. Try again with: mmctl upgrade"
}

# stack_up [PROJECT] -- pull, up -d, wait healthy. Uses both env files.
# MM_BUILD_NATIVE=true skips the pull: natively-built development tags
# (install.sh --build) exist only on this host, and pulling would overwrite them
# with the registry's release images.
stack_up() {
  local proj="${1:-matrixmedia}"
  compose_env_files
  if [ "${MM_BUILD_NATIVE:-false}" = "true" ]; then
    log "native build: skipping registry pull (using host-built images)"
  else
    docker compose "${MM_ENV_FILES[@]}" \
      -f "$MM_ROOT/docker-compose.yml" -p "$proj" pull
  fi
  fix_recordings_owner "$proj"
  mm_step start     # install.sh marked `download` before calling us (lib/common.sh)
  docker compose "${MM_ENV_FILES[@]}" \
    -f "$MM_ROOT/docker-compose.yml" -p "$proj" up -d --remove-orphans
  wait_healthy "$proj" 300 || die "stack did not become healthy"
  ensure_caption_role "$proj"
}
