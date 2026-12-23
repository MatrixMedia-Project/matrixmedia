load helper

setup() {
  setup_tmp
  source "$DEPLOY_ROOT/lib/common.sh"
  source "$DEPLOY_ROOT/lib/secrets.sh"
  source "$DEPLOY_ROOT/lib/backup.sh"
  source "$DEPLOY_ROOT/lib/lifecycle.sh"
  source "$DEPLOY_ROOT/lib/render.sh"; source "$DEPLOY_ROOT/lib/up.sh"; source "$DEPLOY_ROOT/lib/refresh.sh"
  mkdir -p "$MM_ROOT/backups"
  DC=(true)   # stub: no docker in unit tests
  # The real ones (lib/up.sh) ask the host's docker, which must not decide a unit test.
  wait_healthy() { return 0; }
  fix_recordings_owner() { return 0; }
  ensure_caption_role() { return 0; }
}
teardown() { teardown_tmp; }

_mk_backup() {   # _mk_backup TS [AGE_SECS]
  local ts="$1" age="${2:-0}"
  tar czf "$MM_ROOT/backups/config-$ts.tar.gz" -T /dev/null
  echo 'SELECT 1;' | gzip > "$MM_ROOT/backups/pg-app-$ts.sql.gz"
  echo 'SELECT 1;' | gzip > "$MM_ROOT/backups/pg-synapse-$ts.sql.gz"
  if [ "$age" -gt 0 ]; then
    local when; when=$(( $(date -u +%s) - age ))
    touch -t "$(date -u -r "$when" +%Y%m%d%H%M.%S 2>/dev/null || date -u -d "@$when" +%Y%m%d%H%M.%S)" \
      "$MM_ROOT/backups/config-$ts.tar.gz"
  fi
}

# ── the rollback contract ────────────────────────────────────────────────────

@test "backup_is_fresh accepts a new backup and rejects a stale one" {
  # An upgrade that 'took a backup' by finding last month's is not a rollback plan.
  _mk_backup 20260714-000000 0
  run backup_is_fresh "$MM_ROOT/backups/config-20260714-000000.tar.gz" 3600
  [ "$status" -eq 0 ]

  _mk_backup 20260601-000000 999999
  run backup_is_fresh "$MM_ROOT/backups/config-20260601-000000.tar.gz" 3600
  [ "$status" -ne 0 ]
}

@test "backup_is_fresh rejects a backup that does not exist" {
  run backup_is_fresh "$MM_ROOT/backups/nope.tar.gz" 3600; [ "$status" -ne 0 ]
  run backup_is_fresh "" 3600;                            [ "$status" -ne 0 ]
}

@test "upgrade REFUSES when the backup fails" {
  # The whole contract. The DB rolls forward only, so restore-from-backup is the ONLY way
  # out of a bad upgrade. Upgrading without one silently removes the operator's only exit —
  # so a failed backup must abort, not warn.
  backup() { return 1; }          # simulate a failing backup
  run mm_upgrade
  [ "$status" -ne 0 ]
  [[ "$output" == *"BACKUP FAILED"* ]]
  [[ "$output" == *"refusing to upgrade"* ]]
}

@test "upgrade REFUSES when backup 'succeeds' but leaves nothing fresh on disk" {
  # A backup command that exits 0 without writing anything would otherwise sail through.
  backup() { return 0; }          # exits clean, writes nothing
  run mm_upgrade
  [ "$status" -ne 0 ]
  [[ "$output" == *"refusing to upgrade"* ]]
}

@test "upgrade names the rollback point it just created" {
  backup() { _mk_backup 20260714-120000 0; }
  self_smoke() { return 0; }
  printf 'MM_DOMAIN=example.com\n' > "$MM_ROOT/.env"
  printf 'MM_ADMIN_TOKEN=t\n'      > "$MM_ROOT/.env.secrets"

  run mm_upgrade
  [ "$status" -eq 0 ]
  # The operator must be told WHERE their exit is, by path, before anything changes.
  [[ "$output" == *"rollback point is"* ]]
  [[ "$output" == *"config-20260714-120000.tar.gz"* ]]
}

@test "upgrade fills in MM_SETTINGS_ENCRYPTION_KEY as 64 hex without disturbing existing secrets" {
  # generate_secrets is append-only: a release that introduces a new secret must fill it
  # in on upgrade, and must never touch a secret that already exists.
  backup() { _mk_backup 20260714-121000 0; }
  self_smoke() { return 0; }
  printf 'MM_DOMAIN=example.com\n' > "$MM_ROOT/.env"
  printf 'MM_ADMIN_TOKEN=existing-token-value\n' > "$MM_ROOT/.env.secrets"

  run mm_upgrade
  [ "$status" -eq 0 ]
  grep -q '^MM_SETTINGS_ENCRYPTION_KEY=[0-9a-f]\{64\}$' "$MM_ROOT/.env.secrets"
  grep -q '^MM_ADMIN_TOKEN=existing-token-value$' "$MM_ROOT/.env.secrets"
}

@test "upgrade generates the settings key BEFORE the stack is brought back up" {
  # If 'up' ran before generate_secrets, mm-core would start once without the key it needs.
  record_dc() {
    if [ "$1" = up ]; then
      if grep -q '^MM_SETTINGS_ENCRYPTION_KEY=' "$MM_ROOT/.env.secrets"; then
        echo present > "$MM_ROOT/dc-up-key-state"
      else
        echo absent > "$MM_ROOT/dc-up-key-state"
      fi
    fi
    return 0
  }
  DC=(record_dc)
  backup() { _mk_backup 20260714-122000 0; }
  self_smoke() { return 0; }
  printf 'MM_DOMAIN=example.com\n' > "$MM_ROOT/.env"
  printf 'MM_ADMIN_TOKEN=t\n' > "$MM_ROOT/.env.secrets"

  run mm_upgrade
  [ "$status" -eq 0 ]
  [ "$(cat "$MM_ROOT/dc-up-key-state")" = present ]
}

@test "upgrade stops before pull and up when generate_secrets fails" {
  record_dc() { echo "$*" >> "$MM_ROOT/dc-calls"; }
  DC=(record_dc)
  backup() { _mk_backup 20260714-122500 0; }
  self_smoke() { return 0; }
  generate_secrets() { return 1; }
  printf 'MM_DOMAIN=example.com\n' > "$MM_ROOT/.env"
  printf 'MM_ADMIN_TOKEN=t\n' > "$MM_ROOT/.env.secrets"

  run mm_upgrade
  [ "$status" -ne 0 ]
  [[ "$output" == *"refusing to upgrade"* ]] || false
  [[ "$output" == *"nothing was pulled or restarted"* ]] || false
  [ ! -e "$MM_ROOT/dc-calls" ]
}

# The same, with the real generate_secrets on an older install that has every secret
# but the one this release adds: openssl fails for that one, the steps after it succeed.
# No empty KEY= line may be written, and nothing may be pulled or brought up.
@test "upgrade stops before pull and up when a new secret cannot be generated" {
  record_dc() { echo "$*" >> "$MM_ROOT/dc-calls"; }
  DC=(record_dc)
  backup() { _mk_backup 20260714-122600 0; }
  self_smoke() { return 0; }
  printf 'MM_DOMAIN=example.com\n' > "$MM_ROOT/.env"
  generate_secrets
  _remove_secret MM_SETTINGS_ENCRYPTION_KEY
  mkdir -p "$MM_ROOT/bin"
  printf '#!/bin/sh\necho "openssl: simulated failure" >&2\nexit 1\n' > "$MM_ROOT/bin/openssl"
  chmod +x "$MM_ROOT/bin/openssl"
  PATH="$MM_ROOT/bin:$PATH"

  run mm_upgrade
  [ "$status" -ne 0 ]
  [[ "$output" == *"refusing to upgrade"* ]] || false
  [ ! -e "$MM_ROOT/dc-calls" ]
  run grep -E '^[A-Z0-9_]+=$' "$MM_ROOT/.env.secrets"
  [ "$status" -eq 1 ]                           # 1 = no empty KEY= line (2 would be a read error)
  run grep -q '^MM_SETTINGS_ENCRYPTION_KEY=' "$MM_ROOT/.env.secrets"
  [ "$status" -eq 1 ]
}

@test "upgrade warns when the on-disk compose file predates dashboard settings" {
  backup() { _mk_backup 20260714-123000 0; }
  self_smoke() { return 0; }
  printf 'MM_DOMAIN=example.com\n' > "$MM_ROOT/.env"
  printf 'MM_ADMIN_TOKEN=t\n' > "$MM_ROOT/.env.secrets"
  printf 'services:\n  mm-core:\n    environment:\n      MM_ADMIN_TOKEN: x\n' > "$MM_ROOT/docker-compose.yml"

  run mm_upgrade
  [ "$status" -eq 0 ]
  [[ "$output" == *"predates dashboard settings"* ]]
}

@test "upgrade does NOT warn when the on-disk compose file already passes the settings key" {
  backup() { _mk_backup 20260714-124000 0; }
  self_smoke() { return 0; }
  printf 'MM_DOMAIN=example.com\n' > "$MM_ROOT/.env"
  printf 'MM_ADMIN_TOKEN=t\n' > "$MM_ROOT/.env.secrets"
  printf 'services:\n  mm-core:\n    environment:\n      MM_SETTINGS_ENCRYPTION_KEY: ${MM_SETTINGS_ENCRYPTION_KEY:-}\n' \
    > "$MM_ROOT/docker-compose.yml"

  run mm_upgrade
  [ "$status" -eq 0 ]
  [[ "$output" != *"predates dashboard settings"* ]]
}

@test "upgrade warns when the on-disk compose file has no ad upload mount for mm-core" {
  backup() { _mk_backup 20260714-125000 0; }
  self_smoke() { return 0; }
  printf 'MM_DOMAIN=example.com\n' > "$MM_ROOT/.env"
  printf 'MM_ADMIN_TOKEN=t\n' > "$MM_ROOT/.env.secrets"
  printf 'services:\n  mm-core:\n    volumes:\n      - %s/web/ads:/opt/MatrixMedia/web/ads\n' "$MM_ROOT" > "$MM_ROOT/docker-compose.yml"

  run mm_upgrade
  [ "$status" -eq 0 ]      # a warning, not a refusal: everything but ad uploads keeps working
  [[ "$output" == *"predates ad conversion"* ]]
  [[ "$output" == *"every ad upload fails with a 500"* ]]
}

@test "upgrade does NOT warn about ad conversion when the compose file mounts ad-media/incoming" {
  backup() { _mk_backup 20260714-125500 0; }
  self_smoke() { return 0; }
  printf 'MM_DOMAIN=example.com\n' > "$MM_ROOT/.env"
  printf 'MM_ADMIN_TOKEN=t\n' > "$MM_ROOT/.env.secrets"
  printf 'services:\n  mm-core:\n    volumes:\n      - %s/ad-media/incoming:/mm-ad-media/incoming\n' "$MM_ROOT" > "$MM_ROOT/docker-compose.yml"

  run mm_upgrade
  [ "$status" -eq 0 ]
  [[ "$output" != *"predates ad conversion"* ]]
}

@test "a failed post-upgrade smoke tells the operator the DB cannot roll back" {
  backup() { _mk_backup 20260714-130000 0; }
  self_smoke() { return 1; }
  printf 'MM_DOMAIN=example.com\n' > "$MM_ROOT/.env"
  printf 'MM_ADMIN_TOKEN=t\n'      > "$MM_ROOT/.env.secrets"

  run mm_upgrade
  [ "$status" -ne 0 ]
  # Silence here would leave an operator re-running `docker compose up` with an old image
  # against a migrated schema, which is undefined behaviour, not a rollback.
  [[ "$output" == *"CANNOT be migrated back"* ]]
  [[ "$output" == *"mmctl restore"* ]]
}

# self_smoke ends the whole program when a test fails (lib/smoke.sh). The lines about the way
# back come after it, so an operator with a broken upgrade never saw them.
@test "the way back is printed when the real test ends with an error, after an upgrade and a restore" {
  self_smoke() { die "self-smoke failed (see warnings above); run: mmctl logs"; }
  printf 'MM_DOMAIN=example.com\n' > "$MM_ROOT/.env"
  printf 'MM_ADMIN_TOKEN=t\n'      > "$MM_ROOT/.env.secrets"
  backup() { _mk_backup 20260714-131000 0; }
  run mm_upgrade
  [ "$status" -ne 0 ]
  [[ "$output" == *"mmctl restore $MM_ROOT/backups/config-20260714-131000.tar.gz"* ]] || { echo "$output"; false; }

  _fake_project
  self_smoke() { die "self-smoke failed (see warnings above); run: mmctl logs"; }
  run mm_restore "$MM_ROOT/backups/config-20260714-131000.tar.gz"
  [ "$status" -ne 0 ]
  [[ "$output" == *"both databases and the config are restored"* ]] || { echo "$output"; false; }
}

# ── consent on destructive verbs ─────────────────────────────────────────────

@test "uninstall WITHOUT --purge keeps the data volumes" {
  run mm_uninstall
  [ "$status" -eq 0 ]
  [[ "$output" == *"DATA VOLUMES KEPT"* ]]
  [[ "$output" != *"volumes destroyed"* ]]
}

@test "uninstall --purge aborts unless the operator types yes" {
  # 'uninstall' does not tell anyone their messages are about to be deleted. --purge must
  # not act on a default.
  run bash -c "echo no | { $(declare -f mm_uninstall fleet_runner_guard confirm latest_backup log warn die); DC=(true); MM_ROOT='$MM_ROOT'; mm_uninstall --purge; }"
  [ "$status" -ne 0 ]
  [[ "$output" == *"aborted"* ]]
}

@test "restore aborts unless the operator types yes" {
  _mk_backup 20260714-140000 0
  run bash -c "echo no | { $(declare -f mm_restore _backup_set_readable fleet_runner_guard confirm latest_backup log warn die); DC=(true); MM_ROOT='$MM_ROOT'; mm_restore; }"
  [ "$status" -ne 0 ]
  [[ "$output" == *"aborted"* ]]
}

@test "restore refuses when there is no backup at all" {
  run mm_restore
  [ "$status" -ne 0 ]
  [[ "$output" == *"no backup to restore"* ]]
}

@test "restore pairs the config tarball with the DB dumps of the SAME timestamp" {
  # Restoring config from one point and a database from another produces a server whose
  # config and data disagree — worse than either alone.
  _mk_backup 20260714-150000 0
  MM_ASSUME_YES=1
  # `docker() { cat >/dev/null; }` would BLOCK: restore_one issues `docker exec ... -c SQL`
  # with no stdin, so cat waits on the terminal forever.
  docker() { return 0; }
  run mm_restore "$MM_ROOT/backups/config-20260714-150000.tar.gz"
  [[ "$output" == *"20260714-150000"* ]]
}

# ── restore: what is stopped, and when ───────────────────────────────────────

# A project with both databases and four other services running; every docker and compose
# call is written to calls.log in the order it happens. MM_FAIL_ON makes a matching call fail.
_fake_project() {
  : > "$MM_ROOT/calls.log"
  printf 'MM_DOMAIN=example.com\n' > "$MM_ROOT/.env"
  printf 'MM_ADMIN_TOKEN=t\n' > "$MM_ROOT/.env.secrets"
  docker() {
    printf 'docker %s\n' "$*" | tr '\n' ' ' >> "$MM_ROOT/calls.log"; echo >> "$MM_ROOT/calls.log"
    if [ "$1" = exec ] && [ "$2" = -i ]; then cat > /dev/null; fi
    if [ -n "${MM_FAIL_ON:-}" ]; then case "$*" in *$MM_FAIL_ON*) return 1 ;; esac; fi
    if [ "$1" = ps ]; then
      printf 'matrixmedia-%s-1 %s\n' postgres postgres mm-postgres mm-postgres mm-core mm-core \
        synapse synapse mm-caption-worker mm-caption-worker mm-media-worker mm-media-worker
    fi
    return 0
  }
  record_dc() { echo "compose $*" >> "$MM_ROOT/calls.log"; }
  DC=(record_dc)
  wait_healthy() { echo "wait_healthy $*" >> "$MM_ROOT/calls.log"; }
  self_smoke() { echo "self_smoke $1" >> "$MM_ROOT/calls.log"; }
  MM_ASSUME_YES=1
}
_line() { grep -n -m 1 -e "$1" "$MM_ROOT/calls.log" | cut -d: -f1; }

@test "restore stops everything except the two databases, before it touches either" {
  _fake_project; _mk_backup 20260714-151000 0
  run mm_restore "$MM_ROOT/backups/config-20260714-151000.tar.gz"
  [ "$status" -eq 0 ] || { echo "$output"; false; }
  local stop; stop="$(grep '^docker stop' "$MM_ROOT/calls.log")"
  for svc in mm-core synapse mm-caption-worker mm-media-worker; do
    [[ "$stop" == *"matrixmedia-$svc-1"* ]] || { echo "not stopped: $svc"; false; }
  done
  [[ "$stop" != *"postgres"* ]] || false
  [ "$(_line '^docker stop')" -lt "$(_line 'DROP DATABASE')" ]
}

@test "restore changes nothing when a dump is missing or damaged" {
  local f
  for f in pg-app pg-synapse; do
    _fake_project; _mk_backup 20260714-152000 0
    rm "$MM_ROOT/backups/$f-20260714-152000.sql.gz"
    run mm_restore "$MM_ROOT/backups/config-20260714-152000.tar.gz"
    [ "$status" -ne 0 ]
    [[ "$output" == *"nothing was changed"* ]] || false
    [ ! -s "$MM_ROOT/calls.log" ] || { cat "$MM_ROOT/calls.log"; false; }

    _mk_backup 20260714-152000 0
    head -c 12 "$MM_ROOT/backups/$f-20260714-152000.sql.gz" > "$MM_ROOT/cut"
    mv "$MM_ROOT/cut" "$MM_ROOT/backups/$f-20260714-152000.sql.gz"
    run mm_restore "$MM_ROOT/backups/config-20260714-152000.tar.gz"
    [ "$status" -ne 0 ]
    [ ! -s "$MM_ROOT/calls.log" ] || { cat "$MM_ROOT/calls.log"; false; }
  done
}

@test "restore brings the templates back too, and none of the newer release stays among them" {
  _fake_project; _mk_backup 20260714-152500 0
  mkdir -p "$MM_ROOT/templates"
  echo old > "$MM_ROOT/templates/nginx.tmpl.conf"; echo 0.10.0 > "$MM_ROOT/templates/.release"
  tar czf "$MM_ROOT/backups/config-20260714-152500.tar.gz" -C "$MM_ROOT" .env .env.secrets templates
  echo new > "$MM_ROOT/templates/nginx.tmpl.conf"; echo 0.11.0 > "$MM_ROOT/templates/.release"
  echo new > "$MM_ROOT/templates/added.tmpl.conf"
  run mm_restore "$MM_ROOT/backups/config-20260714-152500.tar.gz"
  [ "$status" -eq 0 ] || { echo "$output"; false; }
  [ "$(cat "$MM_ROOT/templates/nginx.tmpl.conf" "$MM_ROOT/templates/.release")" = "$(printf 'old\n0.10.0')" ]
  [ ! -e "$MM_ROOT/templates/added.tmpl.conf" ]

  # A backup from before the templates were in it leaves them as they are.
  _mk_backup 20260714-152600 0
  run mm_restore "$MM_ROOT/backups/config-20260714-152600.tar.gz"
  [ "$status" -eq 0 ]
  [ -e "$MM_ROOT/templates/nginx.tmpl.conf" ]
}

@test "restore refuses, changing nothing, when a database container is not running" {
  _fake_project; _mk_backup 20260714-153000 0
  docker() { echo "docker $*" >> "$MM_ROOT/calls.log"; [ "$1" != ps ] || echo "matrixmedia-postgres-1 postgres"; }
  run mm_restore "$MM_ROOT/backups/config-20260714-153000.tar.gz"
  [ "$status" -ne 0 ]
  [[ "$output" == *"mm-postgres"* ]] || false
  ! grep -qE '^docker (stop|exec)|^compose' "$MM_ROOT/calls.log" || false
}

@test "restore waits for the stack and tests it after the start" {
  _fake_project; _mk_backup 20260714-154000 0
  run mm_restore "$MM_ROOT/backups/config-20260714-154000.tar.gz"
  [ "$status" -eq 0 ]
  [ "$(_line '^compose up')" -lt "$(_line '^wait_healthy matrixmedia')" ]
  [ "$(_line '^wait_healthy')" -lt "$(_line '^self_smoke example.com')" ]
}

# mm-postgres runs through a restore. Without a restart it goes on with the pg_hba.conf of the
# upgrade that is being taken back, and that may even keep the replay out. A restore that failed
# has the old file on the disk already when it runs again, so comparing the two says nothing.
@test "restore restarts mm-postgres on the restored files before the replay, also when it runs again" {
  _fake_project; _mk_backup 20260714-154500 0
  mkdir -p "$MM_ROOT/config"; echo old > "$MM_ROOT/config/mm-postgres-pg_hba.conf"
  tar czf "$MM_ROOT/backups/config-20260714-154500.tar.gz" -C "$MM_ROOT" .env .env.secrets config
  echo new > "$MM_ROOT/config/mm-postgres-pg_hba.conf"; echo new > "$MM_ROOT/in-use"
  eval "$(declare -f docker | sed '1s/docker/fake_docker/')"
  docker() { case "$*" in "restart "*mm-postgres*) cp "$MM_ROOT/config/mm-postgres-pg_hba.conf" "$MM_ROOT/in-use" ;; esac; fake_docker "$@"; }
  local fail
  for fail in '-d synapse -v' ''; do          # the first run stops in the replay
    : > "$MM_ROOT/calls.log"; echo new > "$MM_ROOT/in-use"
    MM_FAIL_ON="$fail"
    run mm_restore "$MM_ROOT/backups/config-20260714-154500.tar.gz"
    [ "$(cat "$MM_ROOT/in-use")" = old ] || { echo "$output"; cat "$MM_ROOT/calls.log"; false; }
    [ "$(_line '^docker restart matrixmedia-mm-postgres-1')" -lt "$(_line 'DROP DATABASE')" ]
  done
  [ "$status" -eq 0 ] || { echo "$output"; false; }
  [ "$(cat "$MM_ROOT/config/mm-postgres-pg_hba.conf")" = old ]
  [ "$(grep -c '^docker restart' "$MM_ROOT/calls.log")" -eq 1 ]
}

@test "restore stops before it touches a database when mm-postgres takes no logins with the restored files" {
  _fake_project; _mk_backup 20260714-154600 0
  MM_FAIL_ON='SELECT 1'; MM_DB_WAIT=0
  run mm_restore "$MM_ROOT/backups/config-20260714-154600.tar.gz"
  [ "$status" -ne 0 ]
  [[ "$output" == *"databases were not touched"* ]] || { echo "$output"; false; }
  ! grep -q 'DROP DATABASE' "$MM_ROOT/calls.log" || false
}

# What mmctl knows about its files is about those of the newer release then, and so is what a
# cut-off upgrade left to put back.
@test "restore of a backup from before the record leaves none of the newer release's notes" {
  _fake_project; _mk_backup 20260714-154700 0
  mkdir -p "$MM_ROOT/config" "$MM_ROOT/.new-config/old/config"
  echo old > "$MM_ROOT/config/nginx.conf"
  tar czf "$MM_ROOT/backups/config-20260714-154700.tar.gz" -C "$MM_ROOT" .env .env.secrets config
  echo new > "$MM_ROOT/config/nginx.conf"
  _note_sum .rendered config/nginx.conf "$(_sha256 "$MM_ROOT/config/nginx.conf")"; note_config_in_use
  cp "$MM_ROOT/config/nginx.conf" "$MM_ROOT/.new-config/old/config/"; echo "old config/nginx.conf" > "$MM_ROOT/.new-config/undo"
  run mm_restore "$MM_ROOT/backups/config-20260714-154700.tar.gz"
  [ "$status" -eq 0 ] || { echo "$output"; false; }
  [ "$(cat "$MM_ROOT/config/nginx.conf")" = old ]
  [ ! -e "$MM_ROOT/config/.rendered" ]
  [ ! -e "$MM_ROOT/config/.in-use" ]
  [ ! -e "$MM_ROOT/.new-config" ]
}

@test "a failed replay leaves the services stopped and does not touch the second database" {
  _fake_project; _mk_backup 20260714-155000 0
  MM_FAIL_ON='-d synapse -v'
  run mm_restore "$MM_ROOT/backups/config-20260714-155000.tar.gz"
  [ "$status" -ne 0 ]
  [[ "$output" == *"RESTORE FAILED"* ]] || false
  # Started on an empty or half-filled database, the services would write into it.
  ! grep -q '^compose up' "$MM_ROOT/calls.log" || false
  ! grep -q 'DROP DATABASE.*matrixmedia"' "$MM_ROOT/calls.log" || false
}

@test "a restore that did not finish blocks the next backup; one that finished does not" {
  _fake_project; _mk_backup 20260714-155500 0
  MM_FAIL_ON='-d synapse -v'
  run mm_restore "$MM_ROOT/backups/config-20260714-155500.tar.gz"
  [ -e "$MM_ROOT/backups/$MM_RESTORE_MARK" ]
  MM_FAIL_ON=''
  run mm_restore "$MM_ROOT/backups/config-20260714-155500.tar.gz"
  [ "$status" -eq 0 ]
  [ ! -e "$MM_ROOT/backups/$MM_RESTORE_MARK" ]
}

@test "upgrade goes on when only the copy to the second location failed" {
  _fake_project
  backup() { _mk_backup 20260714-159500 0; return "$MM_BACKUP_COPY_FAILED"; }
  run mm_upgrade
  [ "$status" -eq 0 ] || { echo "$output"; false; }
  [[ "$output" == *"second location"* ]] || false
}

@test "check warns about a backup older than two days and about a missing second location" {
  _fake_project; check_min() { return 0; }
  _mk_backup 20260714-159600 $(( 3 * 86400 ))
  run mm_check
  [[ "$output" == *"older than two days"* ]] || false
  [[ "$output" == *"MM_BACKUP_COPY_CMD"* ]] || false
  _mk_backup 20260714-159700 3600
  printf 'MM_BACKUP_COPY_CMD=/bin/true\n' >> "$MM_ROOT/.env"
  run mm_check
  [[ "$output" != *"older than two days"* ]] || false
  [[ "$output" != *"MM_BACKUP_COPY_CMD"* ]] || false
}

@test "restore closes open connections with the DROP itself" {
  _fake_project; _mk_backup 20260714-156000 0
  run mm_restore "$MM_ROOT/backups/config-20260714-156000.tar.gz"
  [ "$(grep -c 'DROP DATABASE IF EXISTS .* WITH (FORCE)' "$MM_ROOT/calls.log")" -eq 2 ]
}

@test "restore creates the roles an app dump names before it replays the dump" {
  # On a second server the optional roles do not exist yet, and one GRANT to a missing role
  # stops the replay.
  _fake_project; _mk_backup 20260714-157000 0
  printf 'GRANT SELECT ON TABLE public.t TO mm_media_worker;\nALTER TABLE public.t OWNER TO mm_admin;\nGRANT SELECT ON TABLE public.u TO mm_media_worker;\n' \
    | gzip > "$MM_ROOT/backups/pg-app-20260714-157000.sql.gz"
  [ "$(dump_roles "$MM_ROOT/backups/pg-app-20260714-157000.sql.gz" | tr '\n' ' ')" = "mm_admin mm_media_worker " ]
  run mm_restore "$MM_ROOT/backups/config-20260714-157000.tar.gz"
  [ "$status" -eq 0 ]
  [ "$(_line 'CREATE ROLE mm_media_worker LOGIN')" -lt "$(_line 'exec -i matrixmedia-mm-postgres-1 psql -U postgres -d matrixmedia')" ]
}

@test "restore sets the database passwords to the ones in the restored secrets" {
  # The roles live outside the dump. After a rotation, or on a second server, they have
  # another password than the restored .env.secrets, and nothing could log in.
  _fake_project; _mk_backup 20260714-158000 0
  printf 'POSTGRES_SYNAPSE_PASS=synpw\nPOSTGRES_APP_PASS=apppw\nPOSTGRES_APP_ADMIN_PASS=admpw\n' > "$MM_ROOT/.env.secrets"
  local rec; rec="$(declare -f docker)"
  eval "${rec/#docker/fake_docker}"
  docker() {
    if [ "$1 $2" = "exec -i" ]; then tee -a "$MM_ROOT/stdin.log" | fake_docker "$@"; else fake_docker "$@"; fi
  }
  run mm_restore "$MM_ROOT/backups/config-20260714-158000.tar.gz"
  [ "$status" -eq 0 ]
  grep -q "ALTER ROLE synapse PASSWORD 'synpw';"  "$MM_ROOT/stdin.log"
  grep -q "ALTER ROLE mm_app PASSWORD 'apppw';"   "$MM_ROOT/stdin.log"
  grep -q "ALTER ROLE mm_admin PASSWORD 'admpw';" "$MM_ROOT/stdin.log"
  ! grep -qE 'synpw|apppw|admpw' "$MM_ROOT/calls.log" || false     # never on a command line
  [[ "$output" != *synpw* && "$output" != *apppw* ]] || false
}

@test "upgrade waits until the stack is healthy before it tests it" {
  _fake_project
  backup() { _mk_backup 20260714-159000 0; }
  run mm_upgrade
  [ "$status" -eq 0 ] || { echo "$output"; false; }
  [ "$(_line '^compose up')" -lt "$(_line '^wait_healthy matrixmedia')" ]
  [ "$(_line '^wait_healthy')" -lt "$(_line '^self_smoke example.com')" ]
}

@test "secrets NEVER prints a secret value" {
  # This runs on a terminal an operator may be screen-sharing.
  printf 'MM_ADMIN_TOKEN=super-secret-value\nLK_API_SECRET=another-one\n' > "$MM_ROOT/.env.secrets"
  run mm_secrets
  [ "$status" -eq 0 ]
  [[ "$output" == *"MM_ADMIN_TOKEN"* ]]
  [[ "$output" != *"super-secret-value"* ]]
  [[ "$output" != *"another-one"* ]]
}

@test "mmctl advertises every lifecycle verb" {
  run bash "$DEPLOY_ROOT/mmctl"
  [ "$status" -ne 0 ]
  for verb in check upgrade restore uninstall secrets init; do
    [[ "$output" == *"$verb"* ]] || { echo "usage does not mention: $verb"; false; }
  done
}

@test "upgrade REFUSES a config-only backup with no database dump" {
  # The hole this closes: backup_configs can succeed while both pg dumps fail. A config
  # tarball is not a rollback — the thing you cannot rebuild is the DATABASE. Upgrading on
  # a config-only backup destroys the operator's rollback while reporting one.
  backup() { : > "$MM_ROOT/backups/config-20260714-160000.tar.gz"; return 0; }
  run mm_upgrade
  [ "$status" -ne 0 ]
  [[ "$output" == *"database dump"* ]]
  [[ "$output" == *"a config backup is not a rollback"* ]]
}

@test "backup() returns NON-ZERO when a database dump fails, and leaves no phantom file" {
  # It used to return 0 and write a ~20-byte gz: `docker exec | gzip > f` reports GZIP's
  # status, which succeeds compressing nothing. So `|| warn` never fired, the file existed,
  # was fresh, and every "do we have a backup?" check passed — on a file containing no
  # database. The failure would surface at restore, i.e. at the worst possible moment.
  mkdir -p "$MM_ROOT/config"; echo x > "$MM_ROOT/config/a"
  docker() { return 1; }
  run backup
  [ "$status" -ne 0 ]
  [ "$(ls "$MM_ROOT/backups/" 2>/dev/null | grep -c 'sql.gz' || true)" -eq 0 ]
}

@test "the two Postgres clusters use their OWN superuser (synapse is NOT 'postgres')" {
  # The Synapse cluster's POSTGRES_USER is `synapse`. backup/restore used `-U postgres` for
  # BOTH, so pg_dump against Synapse failed with `role "postgres" does not exist` — meaning
  # the Synapse database (every message, every account) had NEVER been backed up and could
  # never be restored.
  grep -q 'MM_PG_SYNAPSE_SUPERUSER="synapse"' "$DEPLOY_ROOT/lib/backup.sh"
  grep -q 'MM_PG_APP_SUPERUSER="postgres"'    "$DEPLOY_ROOT/lib/backup.sh"

  # And the compose file must still agree — if someone changes POSTGRES_USER, this breaks.
  grep -qE '^\s+POSTGRES_USER: synapse$'  "$DEPLOY_ROOT/docker-compose.tmpl.yml"
  grep -qE '^\s+POSTGRES_USER: postgres$' "$DEPLOY_ROOT/docker-compose.tmpl.yml"
}

@test "restore uses ON_ERROR_STOP (without it psql exits 0 having applied nothing)" {
  # THE false success. psql without ON_ERROR_STOP continues past every error and exits 0, so
  # a restore that changed nothing reported success — at exactly the moment an operator was
  # relying on it to roll back a bad upgrade.
  grep -q 'ON_ERROR_STOP=1' "$DEPLOY_ROOT/lib/lifecycle.sh"
  # And it must DROP + CREATE, not replay into the existing database.
  grep -q 'DROP DATABASE IF EXISTS' "$DEPLOY_ROOT/lib/lifecycle.sh"
  grep -q 'CREATE DATABASE'         "$DEPLOY_ROOT/lib/lifecycle.sh"
}

@test "mm_check treats an EXITED container as NOT running" {
  # `exited` is a crashed container. The filter excluded both `running` AND `exited`, so a
  # dead service never showed up in "services not running" — the one question check answers.
  ! grep -q "grep -vE ' (running|exited)\$'" "$DEPLOY_ROOT/lib/lifecycle.sh"
}

@test "MM_TEMP_MODE load survives a legacy .env without the key under pipefail" {
  # check/upgrade/doctor all run `grep ... | cut ... ` into a plain assignment. Under
  # pipefail, cut succeeding on empty stdin does NOT save the pipeline: bash reports the
  # pipeline as failed because grep (an earlier stage) exited non-zero, and a bare failing
  # assignment kills the script via set -e. A legacy .env written before MM_TEMP_MODE
  # existed has no such line, so grep finds no match (exit 1) — this must NOT abort
  # mid-upgrade. Run as a real subprocess (not `run`, which itself disables errexit and
  # would mask exactly this bug).
  f="$BATS_TEST_TMPDIR/env"; echo "MM_DOMAIN=x" > "$f"
  run bash -c 'set -euo pipefail; MM_TEMP_MODE="$(grep -s "^MM_TEMP_MODE=" "'"$f"'" | cut -d= -f2 || true)"; echo "ok:[$MM_TEMP_MODE]"'
  [ "$status" -eq 0 ]
  [ "$output" = "ok:[]" ]
}

@test "the MM_TEMP_MODE load line covers grep|cut failure at all three call sites" {
  # Belt-and-suspenders on top of the subprocess repro above: pin the exact fixed form so a
  # future edit can't silently drop the `|| true` and reintroduce the abort.
  grep -qF 'MM_TEMP_MODE="$(grep -s '"'"'^MM_TEMP_MODE='"'"' "$MM_ROOT/.env" | cut -d= -f2 || true)"' "$DEPLOY_ROOT/mmctl"
  [ "$(grep -cF 'MM_TEMP_MODE="$(grep -s '"'"'^MM_TEMP_MODE='"'"' "$MM_ROOT/.env" | cut -d= -f2 || true)"' "$DEPLOY_ROOT/lib/lifecycle.sh")" -eq 2 ]
}

# ── the fleet runner guard (spec D-C8) ───────────────────────────────────────

# A failing `[[ ]]` that is not the last command does not fail a test on bash 3.2 (the macOS
# default), so the guard tests assert through these.
_out_has()   { [[ "$output" == *"$1"* ]] || { echo "output lacks: $1"; echo "$output"; return 1; }; }
_out_lacks() { [[ "$output" != *"$1"* ]] || { echo "output has: $1"; echo "$output"; return 1; }; }

@test "the fleet guard refuses while rented servers exist" {
  echo 'MM_FLEET_RUNNER=true' > "$MM_ROOT/.env"
  docker() { echo 2; }; export -f docker
  run fleet_runner_guard stop
  [ "$status" -ne 0 ]
  _out_has "2 rented server(s) are running"
}

@test "the fleet guard lets a verb through with none, with the runner off, or when forced" {
  echo 'MM_FLEET_RUNNER=true' > "$MM_ROOT/.env"
  docker() { echo 0; }; export -f docker
  run fleet_runner_guard update; [ "$status" -eq 0 ]

  docker() { echo 3; }; export -f docker
  MM_FLEET_FORCE=1 run fleet_runner_guard update; [ "$status" -eq 0 ]
  _out_has "MM_FLEET_FORCE=1"

  echo 'MM_FLEET_RUNNER=false' > "$MM_ROOT/.env"
  run fleet_runner_guard update; [ "$status" -eq 0 ]
}

@test "an unreachable database never blocks an emergency stop, and the warning says why" {
  echo 'MM_FLEET_RUNNER=true' > "$MM_ROOT/.env"
  docker() { return 1; }; export -f docker
  run fleet_runner_guard stop
  [ "$status" -eq 0 ]
  _out_has "could not count rented servers"
  # the first line of psql's stderr is the reason, and only the first line
  docker() { echo "psql: error: connection refused" >&2; echo "second line" >&2; return 2; }; export -f docker
  run fleet_runner_guard stop
  [ "$status" -eq 0 ]
  _out_has "psql: error: connection refused"
  _out_lacks "second line"
}

# The guard fails CLOSED (ruling P25): blind, it refuses, because a guard that waves a verb
# through whenever it cannot see protects nothing. MM_FLEET_FORCE=1 is the way past.
@test "an unreachable database refuses restart, update, upgrade, uninstall and restore" {
  echo 'MM_FLEET_RUNNER=true' > "$MM_ROOT/.env"
  docker() { echo "psql: error: connection refused" >&2; return 2; }; export -f docker
  for verb in restart update upgrade uninstall restore; do
    run fleet_runner_guard "$verb"
    [ "$status" -ne 0 ] || { echo "$verb went ahead blind: $output"; return 1; }
    _out_has "could not count rented servers" || { echo "($verb)"; return 1; }
    _out_has "psql: error: connection refused" || { echo "($verb)"; return 1; }
    _out_has "'$verb' is refused" || { echo "($verb)"; return 1; }
    _out_has "set MM_FLEET_FORCE=1 to proceed" || { echo "($verb)"; return 1; }
  done
  # and with no message at all from docker, the exit status is the reason
  docker() { return 1; }; export -f docker
  run fleet_runner_guard restart
  [ "$status" -ne 0 ]
  _out_has "docker exec exited with status 1"
}

@test "MM_FLEET_FORCE=1 overrides an unreachable database" {
  echo 'MM_FLEET_RUNNER=true' > "$MM_ROOT/.env"
  docker() { echo "psql: error: connection refused" >&2; return 2; }; export -f docker
  for verb in restart update upgrade uninstall restore stop; do
    MM_FLEET_FORCE=1 run fleet_runner_guard "$verb"
    [ "$status" -eq 0 ] || { echo "$verb refused despite MM_FLEET_FORCE=1: $output"; return 1; }
    _out_has "MM_FLEET_FORCE=1" || { echo "($verb)"; return 1; }
  done
}

@test "an answer that is not a count refuses: empty, non-numeric, or a count with a failing exit" {
  echo 'MM_FLEET_RUNNER=true' > "$MM_ROOT/.env"
  docker() { :; }; export -f docker                       # exit 0, prints nothing
  run fleet_runner_guard restart
  [ "$status" -ne 0 ]
  _out_has "the query returned nothing"
  docker() { echo; }; export -f docker                    # a bare newline is nothing too
  run fleet_runner_guard restart
  [ "$status" -ne 0 ]
  _out_has "the query returned nothing"
  docker() { echo "ERROR: relation does not exist"; }; export -f docker   # an error on stdout
  run fleet_runner_guard restart
  [ "$status" -ne 0 ]
  _out_has "something other than a count"
  docker() { echo 0; return 1; }; export -f docker        # "0" is not to be trusted from a failed exec
  run fleet_runner_guard restart
  [ "$status" -ne 0 ]
  _out_has "could not count rented servers"
  # stop still goes ahead, with the reason
  docker() { :; }; export -f docker
  run fleet_runner_guard stop
  [ "$status" -eq 0 ]
  _out_has "the query returned nothing"
}

# `mmctl restart` takes a list of services, and no list means every service. The guard has
# to look at every name, not only the first: `restart mm-core mm-fleet-runner` stops the runner.
@test "the fleet guard looks at every named service, and treats none as all" {
  echo 'MM_FLEET_RUNNER=true' > "$MM_ROOT/.env"
  docker() { echo 2; }; export -f docker
  run fleet_runner_guard restart mm-core;                         [ "$status" -eq 0 ]
  run fleet_runner_guard restart mm-core synapse;                 [ "$status" -eq 0 ]
  run fleet_runner_guard restart mm-fleet-runner;                 [ "$status" -ne 0 ]
  run fleet_runner_guard restart mm-core mm-fleet-runner;         [ "$status" -ne 0 ]
  run fleet_runner_guard restart mm-fleet-runner mm-core;         [ "$status" -ne 0 ]
  run fleet_runner_guard restart mm-core synapse mm-fleet-runner; [ "$status" -ne 0 ]
  run fleet_runner_guard restart;                                 [ "$status" -ne 0 ]
  # a name that merely contains the runner's is not the runner
  run fleet_runner_guard restart mm-fleet-runner-extra;           [ "$status" -eq 0 ]
}

# Flags are not service names: `restart -t 5` names nothing, so it is still every service, and
# the 5 after -t is not a service either.
@test "the fleet guard does not mistake restart's flags for services" {
  echo 'MM_FLEET_RUNNER=true' > "$MM_ROOT/.env"
  docker() { echo 2; }; export -f docker
  run fleet_runner_guard restart -t 5;                    [ "$status" -ne 0 ]
  run fleet_runner_guard restart --timeout 5;             [ "$status" -ne 0 ]
  run fleet_runner_guard restart --timeout=5 --no-deps;   [ "$status" -ne 0 ]
  run fleet_runner_guard restart -t 5 mm-fleet-runner;    [ "$status" -ne 0 ]
  run fleet_runner_guard restart -t 5 mm-core;            [ "$status" -eq 0 ]
  run fleet_runner_guard restart --timeout 5 mm-core;     [ "$status" -eq 0 ]
  run fleet_runner_guard restart --no-deps mm-core;       [ "$status" -eq 0 ]
}

@test "the fleet guard only acts on a host that has the runner switched on" {
  docker() { echo 2; }; export -f docker
  run fleet_runner_guard stop; [ "$status" -eq 0 ]          # no .env at all
  printf '# MM_FLEET_RUNNER=true\nMM_DOMAIN=example.com\n' > "$MM_ROOT/.env"
  run fleet_runner_guard stop; [ "$status" -eq 0 ]          # commented out
  printf 'MM_DOMAIN=example.com\nMM_FLEET_RUNNER=true\n' > "$MM_ROOT/.env"
  run fleet_runner_guard stop; [ "$status" -ne 0 ]
}

@test "the fleet guard asks the app database for rented servers that are not gone" {
  echo 'MM_FLEET_RUNNER=true' > "$MM_ROOT/.env"
  docker() { printf '%s\n' "$@" > "$MM_ROOT/docker-args"; echo 0; }; export -f docker
  # the container, role and database come from backup.sh's settings, not literals
  MM_PG_APP_CONTAINER=app-pg-container; MM_PG_APP_SUPERUSER=app-su; MM_PG_APP_DB=app-db
  run fleet_runner_guard stop
  [ "$status" -eq 0 ]
  output="$(cat "$MM_ROOT/docker-args")"
  _out_has "$MM_PG_APP_CONTAINER"
  [ "$(grep -A1 -x -e '-U' "$MM_ROOT/docker-args" | tail -1)" = "app-su" ]
  [ "$(grep -A1 -x -e '-d' "$MM_ROOT/docker-args" | tail -1)" = "app-db" ]
  _out_has "ownership = 'rented'"
  _out_has "state <> 'gone'"
}

@test "upgrade REFUSES while rented servers exist, before it backs up or pulls anything" {
  echo 'MM_FLEET_RUNNER=true' > "$MM_ROOT/.env"
  docker() { echo 2; }; export -f docker
  backup() { echo BACKUP-RAN; return 0; }
  DC=(echo COMPOSE-RAN)
  run mm_upgrade
  [ "$status" -ne 0 ]
  _out_has "2 rented server(s) are running"
  _out_lacks "BACKUP-RAN"
  _out_lacks "COMPOSE-RAN"
}

@test "uninstall, with or without --purge, REFUSES while rented servers exist" {
  echo 'MM_FLEET_RUNNER=true' > "$MM_ROOT/.env"
  docker() { echo 2; }; export -f docker
  DC=(echo COMPOSE-RAN)
  MM_ASSUME_YES=1     # consent is no excuse: the guard runs before the confirmation
  run mm_uninstall
  [ "$status" -ne 0 ]
  _out_has "2 rented server(s) are running"
  _out_lacks "COMPOSE-RAN"
  run mm_uninstall --purge
  [ "$status" -ne 0 ]
  _out_has "2 rented server(s) are running"
  _out_lacks "COMPOSE-RAN"
}

# restore_one drops and recreates the app database, which also drops the runner's leader lock
# and every record of a rental made after the backup. The machines keep billing.
@test "restore REFUSES while rented servers exist, before it confirms, stops or restores anything" {
  echo 'MM_FLEET_RUNNER=true' > "$MM_ROOT/.env"
  _mk_backup 20260714-170000 0
  docker() { echo 2; }; export -f docker
  DC=(echo COMPOSE-RAN)
  MM_ASSUME_YES=1     # consent is no excuse: the guard runs first
  run mm_restore "$MM_ROOT/backups/config-20260714-170000.tar.gz"
  [ "$status" -ne 0 ]
  _out_has "2 rented server(s) are running"
  _out_lacks "COMPOSE-RAN"
  _out_lacks "RESTORE will overwrite"
}

# The first guard runs before the backup, which can take minutes; a server rented in that
# time is only visible to a second look, taken just before anything is pulled or restarted.
@test "upgrade looks again after the backup, before it pulls" {
  printf 'MM_DOMAIN=example.com\nMM_FLEET_RUNNER=true\n' > "$MM_ROOT/.env"
  printf 'MM_ADMIN_TOKEN=t\n' > "$MM_ROOT/.env.secrets"
  # none at the first look; the backup is when a server gets rented
  docker() { cat "$MM_ROOT/rented" 2>/dev/null || echo 0; }; export -f docker
  backup() { _mk_backup 20260714-180000 0; echo 2 > "$MM_ROOT/rented"; }
  DC=(echo COMPOSE-RAN)
  run mm_upgrade
  [ "$status" -ne 0 ]
  [ -f "$MM_ROOT/rented" ]                       # the backup did run
  _out_has "2 rented server(s) are running"
  _out_lacks "COMPOSE-RAN"                       # nothing was pulled or rolled
}

# The mmctl cases run the real script with a stub docker on PATH: `exec` is the guard's
# count query and prints $FAKE_RENTED (or fails, with FAKE_EXEC_FAIL set), anything else is the
# compose call and prints COMPOSE-RAN. What is under test is the wiring: which verb calls the
# guard, with which services.
_fleet_host() {   # _fleet_host RENTED_COUNT
  printf 'MM_DOMAIN=example.com\nMM_FLEET_RUNNER=true\n' > "$MM_ROOT/.env"
  : > "$MM_ROOT/.env.secrets"
  mkdir -p "$MM_ROOT/bin"
  cat > "$MM_ROOT/bin/docker" <<'STUB'
#!/bin/sh
if [ "$1" = "exec" ]; then
  if [ -n "$FAKE_EXEC_FAIL" ]; then echo "psql: error: connection refused" >&2; exit 2; fi
  echo "$FAKE_RENTED"; exit 0
fi
echo "COMPOSE-RAN $*"
STUB
  chmod +x "$MM_ROOT/bin/docker"
  PATH="$MM_ROOT/bin:$PATH"; export PATH
  FAKE_RENTED="$1"; export FAKE_RENTED
}

# `stop` and `update` act on the whole stack whatever they are given (`down`, `pull`, `up -d`),
# so a service name after them never excuses them.
@test "mmctl stop, update, restart, upgrade, restore and uninstall REFUSE while rented servers exist" {
  _fleet_host 2
  for args in "stop" "stop mm-core" "update" "update mm-core" "restart" "restart mm-fleet-runner" \
              "restart mm-core mm-fleet-runner" "restart mm-fleet-runner mm-core" \
              "upgrade" "restore" "uninstall" "uninstall --purge"; do
    run bash "$DEPLOY_ROOT/mmctl" $args
    [ "$status" -ne 0 ] || { echo "mmctl $args went ahead: $output"; return 1; }
    _out_has "2 rented server(s) are running" || { echo "(mmctl $args)"; return 1; }
    _out_lacks "COMPOSE-RAN" || { echo "(mmctl $args)"; return 1; }
  done
}

@test "mmctl restart of services other than the runner is not held up by rented servers" {
  _fleet_host 2
  run bash "$DEPLOY_ROOT/mmctl" restart mm-core
  [ "$status" -eq 0 ]
  _out_has "COMPOSE-RAN"
  _out_has "restart mm-core"
  run bash "$DEPLOY_ROOT/mmctl" restart mm-core synapse
  [ "$status" -eq 0 ]
  _out_has "COMPOSE-RAN"
  _out_has "restart mm-core synapse"
}

@test "mmctl stop, update and restart go ahead with no rented servers, or when forced" {
  _fleet_host 0
  for args in "stop" "update" "restart" "restart mm-fleet-runner"; do
    run bash "$DEPLOY_ROOT/mmctl" $args
    [ "$status" -eq 0 ] || { echo "mmctl $args refused: $output"; return 1; }
    _out_has "COMPOSE-RAN" || { echo "(mmctl $args did not reach compose)"; return 1; }
  done
  _fleet_host 2
  MM_FLEET_FORCE=1 run bash "$DEPLOY_ROOT/mmctl" restart mm-fleet-runner
  [ "$status" -eq 0 ]
  _out_has "COMPOSE-RAN"
  _out_has "restart mm-fleet-runner"
}

@test "mmctl with an unreachable database: stop goes ahead, every other guarded verb is refused, FORCE overrides" {
  _fleet_host 0
  export FAKE_EXEC_FAIL=1
  run bash "$DEPLOY_ROOT/mmctl" stop
  [ "$status" -eq 0 ]
  _out_has "psql: error: connection refused"
  _out_has "COMPOSE-RAN"
  for args in "update" "restart" "restart mm-fleet-runner" "upgrade" "restore" "uninstall" "uninstall --purge"; do
    run bash "$DEPLOY_ROOT/mmctl" $args
    [ "$status" -ne 0 ] || { echo "mmctl $args went ahead blind: $output"; return 1; }
    _out_has "could not count rented servers" || { echo "(mmctl $args)"; return 1; }
    _out_has "set MM_FLEET_FORCE=1 to proceed" || { echo "(mmctl $args)"; return 1; }
    _out_lacks "COMPOSE-RAN" || { echo "(mmctl $args)"; return 1; }
  done
  # a restart that leaves the runner alone does not need the database at all
  run bash "$DEPLOY_ROOT/mmctl" restart mm-core
  [ "$status" -eq 0 ]
  _out_has "restart mm-core"
  MM_FLEET_FORCE=1 run bash "$DEPLOY_ROOT/mmctl" restart mm-fleet-runner
  [ "$status" -eq 0 ]
  _out_has "restart mm-fleet-runner"
}

@test "mmctl stop and restart are unchanged on a host without the runner" {
  printf 'MM_DOMAIN=example.com\n' > "$MM_ROOT/.env"; : > "$MM_ROOT/.env.secrets"
  mkdir -p "$MM_ROOT/bin"
  printf '#!/bin/sh\necho "COMPOSE-RAN $*"\n' > "$MM_ROOT/bin/docker"; chmod +x "$MM_ROOT/bin/docker"
  PATH="$MM_ROOT/bin:$PATH"; export PATH
  run bash "$DEPLOY_ROOT/mmctl" stop
  [ "$status" -eq 0 ]
  _out_has "COMPOSE-RAN"
  _out_has " down"
  run bash "$DEPLOY_ROOT/mmctl" restart mm-core
  [ "$status" -eq 0 ]
  _out_has "restart mm-core"
}

# The config tarball carries Synapse's signing key (backup.sh); a restore that left the
# new install's key in place would bring the server back under a different identity.
_mk_keyed_backup() {   # _mk_keyed_backup TS -- config tarball with .env + signing key, real dumps
  local s; s="$(mktemp -d)"
  printf 'MM_DOMAIN=example.com\n' > "$s/.env"; echo 'ed25519 a_OLD keymaterial' > "$s/synapse.signing.key"
  tar czf "$MM_ROOT/backups/config-$1.tar.gz" -C "$s" .env synapse.signing.key
  rm -rf "$s"
  echo 'SELECT 1;' | gzip > "$MM_ROOT/backups/pg-app-$1.sql.gz"
  echo 'SELECT 1;' | gzip > "$MM_ROOT/backups/pg-synapse-$1.sql.gz"
}
@test "restore puts the backed-up signing key back into Synapse's volume" {
  printf 'MM_DOMAIN=example.com\n' > "$MM_ROOT/.env"
  _mk_keyed_backup 20260714-170000
  docker() {
    echo "$*" >> "$MM_ROOT/docker.log"
    if [ "$1" = ps ]; then printf 'matrixmedia-%s-1 %s\n' postgres postgres mm-postgres mm-postgres synapse synapse; fi
    if [ "$1" = exec ] && [ "$2" = -i ]; then
      case "$*" in *signing.key*) cat > "$MM_ROOT/key-written" ;; *) cat > /dev/null ;; esac
    fi
    return 0
  }
  self_smoke() { return 0; }
  MM_ASSUME_YES=1
  run mm_restore "$MM_ROOT/backups/config-20260714-170000.tar.gz"
  [ "$status" -eq 0 ]
  [ "$(cat "$MM_ROOT/key-written")" = "ed25519 a_OLD keymaterial" ]
  grep -q 'exec -i matrixmedia-synapse-1 .*/data/example.com.signing.key' "$MM_ROOT/docker.log"
  [ ! -e "$MM_ROOT/synapse.signing.key" ]    # not left lying around as a loose copy
}

# The key is written inside Synapse's container with MM_KEY_WRITE_SH. A plain `cat > key`
# truncated the live key before the new one had arrived: a short or broken stream left
# Synapse with an empty key, and it would not start.
@test "the in-container key write keeps the old key when the stream is empty" {
  k="$MM_ROOT/test.signing.key"; echo 'ed25519 a_LIVE key' > "$k"
  run sh -c "$MM_KEY_WRITE_SH" sh "$k" </dev/null
  [ "$status" -ne 0 ]
  [ "$(cat "$k")" = 'ed25519 a_LIVE key' ]
  [ ! -e "$k.new" ]
}
@test "the in-container key write replaces the key in place (owner and mode kept)" {
  k="$MM_ROOT/test.signing.key"; echo 'ed25519 a_LIVE key' > "$k"; chmod 640 "$k"
  echo 'ed25519 a_OLD key' | sh -c "$MM_KEY_WRITE_SH" sh "$k"
  [ "$(cat "$k")" = 'ed25519 a_OLD key' ]
  [ "$(file_mode "$k")" = 640 ]
  [ ! -e "$k.new" ]
}

# A fresh install has no backup yet. Under the libs' `set -euo pipefail` the failing ls
# made every caller's `cfg="$(latest_backup config)"` exit 2 with no message, so
# `mmctl check` printed nothing at all right after install.
@test "latest_backup with no backup yet is an empty answer, not a failure (pipefail)" {
  run bash -c "set -euo pipefail; $(declare -f latest_backup); MM_ROOT='$MM_ROOT'; cfg=\"\$(latest_backup config)\"; echo \"got[\$cfg]\""
  [ "$status" -eq 0 ]
  [ "$output" = "got[]" ]
}
@test "latest_backup picks the newest backup" {
  : > "$MM_ROOT/backups/config-20260101T000000Z.tar.gz"; sleep 1
  : > "$MM_ROOT/backups/config-20260102T000000Z.tar.gz"
  [ "$(latest_backup config)" = "$MM_ROOT/backups/config-20260102T000000Z.tar.gz" ]
}
