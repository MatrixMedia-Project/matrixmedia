load helper
setup() { setup_tmp; source "$DEPLOY_ROOT/lib/common.sh"; source "$DEPLOY_ROOT/lib/up.sh"; }
teardown() {
  docker compose -f "$DEPLOY_ROOT/test/fixtures/healthy-compose.yml" -p mmtest down -t1 >/dev/null 2>&1 || true
  if [ -n "${VOL:-}" ]; then docker volume rm -f "$VOL" >/dev/null 2>&1 || true; fi
  teardown_tmp
}

@test "wait_healthy returns 0 when the fixture service becomes healthy" {
  command -v docker >/dev/null || skip "docker not available"
  docker info >/dev/null 2>&1 || skip "docker daemon not running"
  docker compose -f "$DEPLOY_ROOT/test/fixtures/healthy-compose.yml" -p mmtest up -d
  run wait_healthy mmtest 60
  [ "$status" -eq 0 ]
}

# ── the recordings folder ────────────────────────────────────────────────────
# Docker creates the recordings volume with the owner root, because the mm-switch image has
# no such folder. mm-switch runs without special rights, so it could not write a recording.

@test "stack_up gives the recordings folder its owner after the pull and before the start" {
  docker() { echo "$*" >> "$MM_ROOT/docker.log"; }
  wait_healthy() { return 0; }
  mm_step() { :; }
  stack_up matrixmedia
  local pull fix up
  pull="$(grep -n ' pull$' "$MM_ROOT/docker.log" | head -1 | cut -d: -f1)"
  fix="$(grep -n ' run .*mm-switch' "$MM_ROOT/docker.log" | head -1 | cut -d: -f1)"
  up="$(grep -n ' up -d' "$MM_ROOT/docker.log" | head -1 | cut -d: -f1)"
  [ "$pull" -lt "$fix" ] && [ "$fix" -lt "$up" ]
  # Without --no-deps it would start mm-switch's dependencies on the way.
  grep ' run ' "$MM_ROOT/docker.log" | grep -q -- '--rm --no-deps'
}

@test "a recordings folder that cannot be changed warns, and the start goes on" {
  docker() { case "$*" in *" run "*) return 1 ;; esac; echo "$*" >> "$MM_ROOT/docker.log"; }
  wait_healthy() { return 0; }
  mm_step() { :; }
  run stack_up matrixmedia
  [ "$status" -eq 0 ]
  [[ "$output" == *"recordings"* ]] || false
  grep -q ' up -d' "$MM_ROOT/docker.log"
}

# ── a changed file in a container that compose does not touch ────────────────
# A re-run of the installer, and so `mmctl upgrade --to`, writes a new nginx.conf or pg_hba.conf
# and calls stack_up. `up -d` makes no new container for that.

@test "stack_up restarts what uses a changed config file, the database before the other services start" {
  source "$DEPLOY_ROOT/lib/render.sh"
  mkdir -p "$MM_ROOT/config"; echo 'MM_DOMAIN=x' > "$MM_ROOT/.env"
  local f
  for f in nginx.conf mm-postgres-pg_hba.conf livekit.yaml; do echo old > "$MM_ROOT/config/$f"; _note_sum .rendered "config/$f" x; done
  note_config_in_use
  echo new > "$MM_ROOT/new"
  put_rendered config/nginx.conf "$MM_ROOT/new"; put_rendered config/mm-postgres-pg_hba.conf "$MM_ROOT/new"
  docker() {
    echo "$*" >> "$MM_ROOT/docker.log"
    case "$1" in
      ps) printf 'matrixmedia-%s-1\n' mm-web mm-postgres livekit ;;
      inspect) case "$*" in
        *mm-web*) echo "2020-01-01T00:00:00Z $MM_ROOT/config/nginx.conf /x" ;;
        *mm-postgres*) echo "2020-01-01T00:00:00Z /x $MM_ROOT/config/mm-postgres-pg_hba.conf" ;;
        *livekit*) echo "2020-01-01T00:00:00Z $MM_ROOT/config/livekit.yaml" ;; esac ;;
    esac
  }
  wait_healthy() { return 0; }
  mm_step() { :; }
  stack_up matrixmedia
  # mm-postgres is in the second one too: this docker keeps its old start time.
  [ "$(grep '^restart' "$MM_ROOT/docker.log" | head -1)" = "restart matrixmedia-mm-postgres-1" ]
  grep -q '^restart matrixmedia-mm-web-1' "$MM_ROOT/docker.log"
  ! grep -q '^restart.*livekit' "$MM_ROOT/docker.log" || false
  [ "$(grep -n '^restart' "$MM_ROOT/docker.log" | head -1 | cut -d: -f1)" -lt "$(grep -n ' up -d' "$MM_ROOT/docker.log" | head -1 | cut -d: -f1)" ]
  : > "$MM_ROOT/docker.log"
  stack_up matrixmedia
  ! grep -q '^restart' "$MM_ROOT/docker.log" || false
}

@test "mmctl upgrade sets the owner too, before it starts the new images" {
  body="$(sed -n '/^mm_upgrade() {/,/^}/p' "$DEPLOY_ROOT/lib/lifecycle.sh")"
  pull="$(grep -n '" pull ' <<<"$body" | cut -d: -f1)"
  fix="$(grep -n 'fix_recordings_owner' <<<"$body" | cut -d: -f1)"
  up="$(grep -n '" up -d' <<<"$body" | cut -d: -f1)"
  [ "$pull" -lt "$fix" ] && [ "$fix" -lt "$up" ]
}

@test "after the owner step mm-switch and the recorder can write, and no file has changed" {
  command -v docker >/dev/null || skip "docker not available"
  docker info >/dev/null 2>&1 || skip "docker daemon not running"
  local v out; VOL="mmtest-recordings-$$"; v="$VOL"      # teardown removes it
  in_volume() { docker run --rm --user "$1" --entrypoint sh -v "$v:/data/recordings" busybox:1.36 -c "$2"; }
  docker volume create "$v" >/dev/null
  in_volume 0 'echo old > /data/recordings/old.webm; chmod 644 /data/recordings/old.webm'
  if in_volume 100:101 'touch /data/recordings/x' 2>/dev/null; then echo "already writable"; false; fi
  out="$(in_volume 0 "$MM_RECORDINGS_OWNER_SH" 2>&1
         in_volume 0 "$MM_RECORDINGS_OWNER_SH" 2>&1
         in_volume 100:101 'echo new > /data/recordings/new.webm && echo switch-writes' 2>&1
         in_volume 1001:1001 'echo e > /data/recordings/egress.mp4 && echo recorder-writes; rm -f /data/recordings/new.webm 2>/dev/null || echo recorder-cannot-delete' 2>&1
         in_volume 100:101 'rm /data/recordings/egress.mp4 && echo switch-deletes' 2>&1
         in_volume 0 'stat -c "%u:%g %a" /data/recordings/old.webm' 2>&1)"
  [ "$out" = "$(printf 'switch-writes\nrecorder-writes\nrecorder-cannot-delete\nswitch-deletes\n0:0 644')" ] || { echo "$out"; false; }
}
