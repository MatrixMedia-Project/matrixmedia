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

# _changed_at FILE -- when FILE was last written, copied over or moved here, as
# 2026-01-31T23:59:59 (UTC). Its ctime: `cp -p` and `mv` bring an old mtime along. Of a link, the
# later of two: when it was made, and when the file it leads to was written.
_changed_at() {
  local n
  n="$( { stat -c %Z "$1" && stat -L -c %Z "$1"; } 2>/dev/null || { stat -f %c "$1" && stat -L -f %c "$1"; } )" || return 1
  n="$(sort -n <<<"$n" | tail -1)"
  date -u -d "@$n" +%Y-%m-%dT%H:%M:%S 2>/dev/null || date -u -r "$n" +%Y-%m-%dT%H:%M:%S
}

# restart_config_users PROJECT [CONTAINER] -- restart the running containers (or only CONTAINER)
# that still work with what a config file held before.
#
# `up -d` compares the compose file only: when nothing but the content of a mounted nginx.conf
# has changed, mm-web goes on with the old one. A container that was started after the change
# needs nothing, so one that `up -d` or `mmctl rotate` has just made is left alone. `docker
# restart` also mounts the file again, should a new one have taken its place under that name.
#
# Where .in-use has the content a file has now, there is nothing to do, unless the container was
# started after that note: it may have read something else in between.
restart_config_users() {
  local proj="$1" only="${2:-}" f files="" changed="" noted names name info started at hit=()
  for f in $(awk '{ print $2 }' "$MM_ROOT/config/.in-use" 2>/dev/null || true); do
    # Only an empty database reads this one.
    if [ "$f" = config/mm-postgres-init.sql ] || [ ! -f "$MM_ROOT/$f" ]; then continue; fi
    files="$files $f"
    if [ "$(_sum_of .in-use "$f")" != "$(_sha256 "$MM_ROOT/$f")" ]; then changed="$changed $f "; fi
  done
  [ -n "$files" ] || return 0
  noted="$(_changed_at "$MM_ROOT/config/.in-use")" || return 1
  names="$(docker ps --filter "label=com.docker.compose.project=$proj" --format '{{.Names}}')" || return 1
  for name in $names; do
    if [ -n "$only" ] && [ "$name" != "$only" ]; then continue; fi
    info="$(docker inspect -f '{{.State.StartedAt}}{{range .Mounts}} {{.Source}}{{end}}' "$name")" || return 1
    started="${info%% *}"
    for f in $files; do
      case "$info " in *" $MM_ROOT/$f "*) ;; *) continue ;; esac
      if [[ "$changed" != *" $f "* && "$started" < "$noted" ]]; then continue; fi
      at="$(_changed_at "$MM_ROOT/$f")" || return 1
      if [[ "$started" < "$at" ]]; then hit+=("$name"); break; fi
    done
  done
  [ "${#hit[@]}" -gt 0 ] || return 0
  log "restarting what uses a changed configuration file: ${hit[*]}"
  docker restart "${hit[@]}" >/dev/null
}

# note_config_in_use -- every container runs with the config files as they are now.
note_config_in_use() {
  local f
  for f in $(awk '$2 ~ /^config\// { print $2 }' "$MM_ROOT/config/.rendered" 2>/dev/null || true); do
    if [ -f "$MM_ROOT/$f" ]; then _note_sum .in-use "$f" "$(_sha256 "$MM_ROOT/$f")" || true; fi
  done
}

# use_new_configs PROJECT -- after `up -d`: get every changed config file into use.
use_new_configs() {
  if restart_config_users "$1"; then note_config_in_use
  else warn "could not restart every container whose configuration file changed, so some may work with the old one. Restart them: mmctl restart"; fi
}

# ensure_ad_folders -- the folders a compose file with ad conversion mounts, made as install.sh
# makes them. Docker would create a missing one as root's, and every ad upload would fail.
ensure_ad_folders() {
  if ! compose_mounts_ad_incoming || [ -d "$MM_ROOT/ad-media/incoming" ]; then return 0; fi
  if ! { mkdir -p "$MM_ROOT/web" \
         && install -d -m 0750 -o 100 -g 101 "$MM_ROOT/ad-media" "$MM_ROOT/ad-media/incoming" \
              "$MM_ROOT/ad-media/sources" "$MM_ROOT/ad-media/work" \
         && install -d -m 0755 -o 100 -g 101 "$MM_ROOT/web/ads" "$MM_ROOT/web/ads/r"; }; then
    warn "could not create the ad folders in $MM_ROOT/ad-media: ad uploads will fail until they exist"
  fi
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
  # The database before the rest: a restart must not hit it while a new mm-core migrates.
  restart_config_users "$proj" "$proj-mm-postgres-1" || warn "could not restart mm-postgres with its new configuration"
  docker compose "${MM_ENV_FILES[@]}" \
    -f "$MM_ROOT/docker-compose.yml" -p "$proj" up -d --remove-orphans
  use_new_configs "$proj"
  wait_healthy "$proj" 300 || die "stack did not become healthy"
  ensure_caption_role "$proj"
}
