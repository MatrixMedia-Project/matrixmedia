load helper
setup() {
  setup_tmp; source "$DEPLOY_ROOT/lib/common.sh"; source "$DEPLOY_ROOT/lib/backup.sh"
  mkdir -p "$MM_ROOT/config"; echo x > "$MM_ROOT/config/a.yaml"; echo y > "$MM_ROOT/.env"
}
teardown() { teardown_tmp; }

@test "backup_configs writes a tar.gz containing config + .env" {
  run backup_configs 20260714-000000; [ "$status" -eq 0 ]
  local f; f="$(ls "$MM_ROOT"/backups/*.tar.gz | head -1)"
  tar tzf "$f" | grep -q 'config/a.yaml'
}
@test "backup_configs tolerates a missing .env.secrets" {
  rm -f "$MM_ROOT/.env.secrets"
  run backup_configs 20260714-000000; [ "$status" -eq 0 ]
}

# `[[ ]] || false` throughout: on bash < 4.1 (macOS /bin/bash) a failing [[ ]] that is
# not a test's last command does not fail the test.

# docker stand-in: Synapse's container answers the signing-key read, any other exec is a
# pg_dump (a few hundred bytes, enough to pass dump_one's size floor), `run` is the media
# archive. Every call is logged.
_stub_docker() {
  docker() {
    echo "$*" >> "$MM_ROOT/docker.log"
    case "$1 $2" in
      "exec matrixmedia-synapse-1") echo "ed25519 a_TEST signingkeymaterial" ;;
      "exec "*) head -c 600 /dev/urandom ;;
      "run "*)  case "$*" in *"--entrypoint du "*) echo "${MEDIA_KB:-10} total" ;; *) printf 'media-archive' ;; esac ;;
    esac
  }
}
_age() {   # _age SECONDS FILE... -- set the files' mtime SECONDS in the past
  # Local time, not -u: `touch -t` reads its argument as local time.
  local when; when=$(( $(date +%s) - $1 )); shift
  touch -t "$(date -r "$when" +%Y%m%d%H%M.%S 2>/dev/null || date -d "@$when" +%Y%m%d%H%M.%S)" "$@"
}
_mk_set() {   # _mk_set TS AGE_SECS -- a complete backup set (config, both dumps, media)
  local f
  mkdir -p "$MM_ROOT/backups"
  for f in "config-$1.tar.gz" "pg-app-$1.sql.gz" "pg-synapse-$1.sql.gz" "media-$1.tar"; do
    : > "$MM_ROOT/backups/$f"; _age "$2" "$MM_ROOT/backups/$f"
  done
}
DAY=86400

# ── permissions: a backup holds every secret ─────────────────────────────────
@test "the config backup is written 0600 inside a 0700 backups directory" {
  backup_configs 20260714-000000 2>/dev/null
  [ "$(file_mode "$MM_ROOT/backups/config-20260714-000000.tar.gz")" = 600 ]
  [ "$(file_mode "$MM_ROOT/backups")" = 700 ]
}
@test "database dumps are written 0600" {
  _stub_docker
  backup_db 20260714-000000 2>/dev/null
  [ "$(file_mode "$MM_ROOT/backups/pg-app-20260714-000000.sql.gz")" = 600 ]
  [ "$(file_mode "$MM_ROOT/backups/pg-synapse-20260714-000000.sql.gz")" = 600 ]
}
@test "a backup run tightens the 0644 backups an older release left behind" {
  _stub_docker
  _mk_set 20260701-000000 $(( 2 * DAY ))
  chmod 644 "$MM_ROOT"/backups/*
  backup 2>/dev/null
  for f in "$MM_ROOT"/backups/*; do
    [ "$(file_mode "$f")" = 600 ] || { echo "$f is $(file_mode "$f")"; return 1; }
  done
}

# ── what a config backup holds ───────────────────────────────────────────────
# The files of a release belong together. With the templates of a newer release still on disk, the
# next upgrade would make that release's configuration for the restored images.
@test "the config backup carries the templates the configuration was made from" {
  mkdir -p "$MM_ROOT/templates"; echo t > "$MM_ROOT/templates/nginx.tmpl.conf"; echo 0.10.0 > "$MM_ROOT/templates/.release"
  echo 'services: {}' > "$MM_ROOT/docker-compose.tmpl.yml"
  backup_configs 20260714-000000 2>/dev/null
  run tar tzf "$MM_ROOT/backups/config-20260714-000000.tar.gz"
  for f in templates/nginx.tmpl.conf templates/.release docker-compose.tmpl.yml; do
    grep -qx "$f" <<<"$output" || { echo "not in the backup: $f"; return 1; }
  done
}

# A release upgrade replaces versions.env and docker-compose.yml. Restoring the config
# and databases without the old pins would start the NEW images on the OLD database.
# A restore that brings back only the link brings back nothing.
@test "the config backup has what a linked file holds, and a link that leads nowhere does not stop it" {
  mkdir "$MM_ROOT/vault"; echo 'S=1' > "$MM_ROOT/vault/s"; echo linked > "$MM_ROOT/vault/n"
  ln -s vault/s "$MM_ROOT/.env.secrets"; ln -s ../vault/n "$MM_ROOT/config/nginx.conf"; ln -s gone "$MM_ROOT/config/dead.conf"
  run backup_configs 20260714-000000
  [ "$status" -eq 0 ] || { echo "$output"; false; }
  mkdir "$MM_ROOT/out"; tar xzf "$MM_ROOT/backups/config-20260714-000000.tar.gz" -C "$MM_ROOT/out"
  rm -r "$MM_ROOT/vault"
  [ "$(cat "$MM_ROOT/out/.env.secrets" "$MM_ROOT/out/config/nginx.conf" "$MM_ROOT/out/config/a.yaml")" = "$(printf 'S=1\nlinked\nx')" ]
}
@test "the config backup carries versions.env and docker-compose.yml" {
  echo 'MM_VERSION=0.10.0' > "$MM_ROOT/versions.env"; echo 'services: {}' > "$MM_ROOT/docker-compose.yml"
  backup_configs 20260714-000000 2>/dev/null
  run tar tzf "$MM_ROOT/backups/config-20260714-000000.tar.gz"
  [[ "$output" == *"versions.env"* ]] || false
  [[ "$output" == *"docker-compose.yml"* ]] || false
}
# The signing key lives in the synapse-data volume, which no backup covered: a server
# rebuilt from backups came back with a new federation identity.
@test "the config backup carries Synapse's signing key, and leaves no copy behind" {
  printf 'MM_DOMAIN=example.com\n' > "$MM_ROOT/.env"
  _stub_docker
  backup_configs 20260714-000000 2>/dev/null
  [ "$(tar xzOf "$MM_ROOT/backups/config-20260714-000000.tar.gz" synapse.signing.key)" = "ed25519 a_TEST signingkeymaterial" ]
  grep -q 'exec matrixmedia-synapse-1 cat /data/example.com.signing.key' "$MM_ROOT/docker.log"
  [ "$(ls -A "$MM_ROOT/backups")" = "config-20260714-000000.tar.gz" ]
}
@test "an unreadable signing key warns, but the config backup still succeeds" {
  printf 'MM_DOMAIN=example.com\n' > "$MM_ROOT/.env"
  docker() { return 1; }
  run backup_configs 20260714-000000
  [ "$status" -eq 0 ]
  [[ "$output" == *"signing key"* ]] || false
  [ -f "$MM_ROOT/backups/config-20260714-000000.tar.gz" ]
}

# ── retention ────────────────────────────────────────────────────────────────
@test "prune_backups deletes backup files older than the retention and keeps the rest" {
  _mk_set 20260601-000000 $(( 20 * DAY ))
  _mk_set 20260705-000000 $(( 2 * DAY ))
  : > "$MM_ROOT/backups/my-notes.txt"; _age $(( 20 * DAY )) "$MM_ROOT/backups/my-notes.txt"
  prune_backups 14 2>/dev/null
  [ -z "$(ls "$MM_ROOT/backups" | grep 20260601 | grep -v '^media-' || true)" ]
  [ "$(ls "$MM_ROOT/backups" | grep -c 20260705)" -eq 4 ]
  [ -f "$MM_ROOT/backups/my-notes.txt" ]      # not ours: never touched
}
@test "prune_backups 0 keeps every backup" {
  _mk_set 20250101-000000 $(( 300 * DAY ))
  prune_backups 0 2>/dev/null
  [ "$(ls "$MM_ROOT/backups" | grep -c 20250101)" -eq 4 ]
}
@test "a retention that is not a whole number of days deletes nothing, and says so" {
  _mk_set 20250101-000000 $(( 300 * DAY ))
  run prune_backups two
  [ "$status" -eq 0 ]
  [[ "$output" == *"MM_BACKUP_KEEP_DAYS"* ]] || false
  [ "$(ls "$MM_ROOT/backups" | grep -c 20250101)" -eq 4 ]
}
@test "the retention comes from the environment, else .env, else 14 days" {
  [ "$(backup_keep_days)" = 14 ]
  printf 'MM_BACKUP_KEEP_DAYS=30\n' >> "$MM_ROOT/.env"
  [ "$(backup_keep_days)" = 30 ]
  [ "$(MM_BACKUP_KEEP_DAYS=7 backup_keep_days)" = 7 ]
}
@test "a successful backup prunes old backups" {
  _stub_docker
  _mk_set 20260601-000000 $(( 20 * DAY ))
  run backup
  [ "$status" -eq 0 ]
  [ -z "$(ls "$MM_ROOT/backups" | grep 20260601 | grep -v '^media-' || true)" ]
  [ "$(ls "$MM_ROOT/backups" | grep -c '^config-')" -eq 1 ]   # the one just taken
}
# A failing backup must not also delete the last good ones.
@test "a failed backup deletes nothing" {
  _mk_set 20260601-000000 $(( 20 * DAY ))
  docker() { return 1; }
  run backup
  [ "$status" -ne 0 ]
  [ "$(ls "$MM_ROOT/backups" | grep -c 20260601)" -eq 4 ]
}

# ── media (opt-in) ───────────────────────────────────────────────────────────
@test "backup --media also archives both media volumes, read-only, into a 0600 file" {
  _stub_docker
  run backup --media
  [ "$status" -eq 0 ]
  m="$(ls "$MM_ROOT"/backups/media-*.tar)"
  [ "$(cat "$m")" = media-archive ]
  [ "$(file_mode "$m")" = 600 ]
  run grep '^run ' "$MM_ROOT/docker.log"
  [[ "$output" == *"matrixmedia_synapse-data:/backup/synapse-data:ro"* ]] || false
  [[ "$output" == *"matrixmedia_recordings-data:/backup/recordings-data:ro"* ]] || false
}
@test "a plain backup does not touch the media volumes" {
  _stub_docker
  run backup
  [ "$status" -eq 0 ]
  [ -z "$(ls "$MM_ROOT"/backups/media-* 2>/dev/null || true)" ]
  ! grep -q '^run ' "$MM_ROOT/docker.log"
}
@test "a failed media archive fails the backup and leaves no partial file" {
  docker() {   # as _stub_docker, but the media archive fails part-way
    case "$1 $2" in
      "exec "*) head -c 600 /dev/urandom ;;
      "run "*)  case "$*" in *"--entrypoint du "*) echo "10 total" ;; *) printf 'partial'; return 1 ;; esac ;;
    esac
  }
  run backup --media
  [ "$status" -ne 0 ]
  [ -z "$(ls "$MM_ROOT"/backups/media-* 2>/dev/null || true)" ]
}
@test "backup rejects an option it does not know" {
  run backup --bogus
  [ "$status" -ne 0 ]
  [[ "$output" == *"--media"* ]] || false
}
@test "mmctl backup hands --media through" {
  mkdir -p "$MM_ROOT/bin"
  cat > "$MM_ROOT/bin/docker" <<'STUB'
#!/bin/sh
echo "$*" >> "$MM_ROOT/docker.log"
case "$*" in *"--entrypoint du "*) echo "10 total"; exit ;; esac
case "$1" in exec) head -c 600 /dev/urandom ;; run) printf media ;; esac
STUB
  chmod +x "$MM_ROOT/bin/docker"; : > "$MM_ROOT/.env.secrets"
  run env PATH="$MM_ROOT/bin:$PATH" MM_ROOT="$MM_ROOT" bash "$DEPLOY_ROOT/mmctl" backup --media
  [ "$status" -eq 0 ]
  ls "$MM_ROOT"/backups/media-*.tar
}

# install.sh rewrites .env on every run; a key it does not carry forward is lost.
@test "install.sh keeps MM_BACKUP_KEEP_DAYS when it rewrites .env" {
  carry="$(sed -n '/^if \[ -f "\$MM_ROOT\/.env" \]; then$/,/^fi$/p' "$DEPLOY_ROOT/install.sh")"
  [[ "$carry" == *"MM_BACKUP_KEEP_DAYS"* ]] || false
  persist="$(sed -n '/^for v in .*MM_REGISTRY/,/^done$/p' "$DEPLOY_ROOT/install.sh")"
  [[ "$persist" == *"MM_BACKUP_KEEP_DAYS"* ]] || false
  [[ "$persist" == *'echo "$v=${!v}" >> "$MM_ROOT/.env"'* ]] || false
}

# A backup killed mid-tar left backups/.stage.* (with the signing key in it) behind for good.
@test "a backup clears stage directories an interrupted backup left, but not a running one's" {
  mkdir -p "$MM_ROOT/backups/.stage.OLD" "$MM_ROOT/backups/.stage.NEW"
  : > "$MM_ROOT/backups/.stage.OLD/synapse.signing.key"
  _age 7200 "$MM_ROOT/backups/.stage.OLD"
  backup_configs 20260714-000000 2>/dev/null
  [ ! -e "$MM_ROOT/backups/.stage.OLD" ]
  [ -d "$MM_ROOT/backups/.stage.NEW" ]
}

# ── media: what is in it, how many are kept, room on the disk ────────────────
@test "the media archive holds mm-data and both ad folders" {
  _stub_docker
  mkdir -p "$MM_ROOT/ad-media" "$MM_ROOT/web/ads"
  run backup --media
  [ "$status" -eq 0 ]
  run grep -- '--entrypoint tar' "$MM_ROOT/docker.log"
  [[ "$output" == *"matrixmedia_mm-data:/backup/mm-data:ro"* ]] || false
  [[ "$output" == *"$MM_ROOT/ad-media:/backup/ad-media:ro"* ]] || false
  [[ "$output" == *"$MM_ROOT/web/ads:/backup/web-ads:ro"* ]] || false
  [[ "$output" == *"-C /backup synapse-data recordings-data mm-data ad-media web-ads"* ]] || false
}
@test "an install without ad folders still gets a media archive" {
  _stub_docker
  run backup --media
  [ "$status" -eq 0 ]
  ! grep -q 'ad-media\|web-ads' "$MM_ROOT/docker.log" || false   # docker would create them, owned by root
}
@test "backup --media stops before it writes when the disk has too little room" {
  _stub_docker
  MEDIA_KB=999999999999
  run backup --media
  [ "$status" -ne 0 ]
  [[ "$output" == *"not enough free disk"* ]] || false
  ! grep -q -- '--entrypoint tar' "$MM_ROOT/docker.log" || false
}
@test "only the newest media archives are kept, two unless set otherwise" {
  _stub_docker
  _mk_set 20260701-000000 $(( 3 * DAY )); _mk_set 20260702-000000 $(( 2 * DAY )); _mk_set 20260703-000000 $DAY
  run backup --media
  [ "$status" -eq 0 ]
  [ "$(ls "$MM_ROOT/backups" | grep -c '^media-')" -eq 2 ]
  [ -f "$MM_ROOT/backups/media-20260703-000000.tar" ]
  printf 'MM_BACKUP_KEEP_MEDIA=1\n' >> "$MM_ROOT/.env"
  [ "$(backup_keep_media)" = 1 ]
  [ "$(ls "$MM_ROOT/backups" | grep -c '^pg-app-')" -eq 4 ]      # only media is counted
}
@test "a plain backup never deletes a media archive, however old" {
  # The nightly job takes no media. Deleting media by age there would remove the only copy.
  _stub_docker
  _mk_set 20260601-000000 $(( 40 * DAY ))
  run backup
  [ "$status" -eq 0 ]
  [ -f "$MM_ROOT/backups/media-20260601-000000.tar" ]
}

# ── the second location ──────────────────────────────────────────────────────
_copy_script() {   # _copy_script EXIT_CODE
  printf '#!/bin/sh\nprintf "%%s\\n" "$@" >> "%s/copied"\nexit %s\n' "$MM_ROOT" "$1" > "$MM_ROOT/copy.sh"
  chmod 700 "$MM_ROOT/copy.sh"
  printf 'MM_BACKUP_COPY_CMD=%s/copy.sh\n' "$MM_ROOT" >> "$MM_ROOT/.env"
}
@test "the copy command gets the files of this backup, and only those" {
  _stub_docker; _mk_set 20260713-000000 $DAY; _copy_script 0
  run backup --media
  [ "$status" -eq 0 ]
  [ "$(wc -l < "$MM_ROOT/copied" | tr -d ' ')" -eq 4 ]
  ! grep -q 20260713 "$MM_ROOT/copied" || false
  while read -r f; do [ -f "$f" ] || { echo "no such file: $f"; false; }; done < "$MM_ROOT/copied"
}
@test "a failing copy command fails the backup with its own code, and the local files stay" {
  _stub_docker; _copy_script 4
  run backup
  [ "$status" -eq "$MM_BACKUP_COPY_FAILED" ]
  [[ "$output" == *"MM_BACKUP_COPY_CMD"* ]] || false
  [ "$(ls "$MM_ROOT/backups" | grep -c '^config-')" -eq 1 ]
}
@test "the copy command is not run after a failed backup" {
  docker() { return 1; }; _copy_script 0
  run backup
  [ "$status" -eq 1 ]
  [ ! -e "$MM_ROOT/copied" ]
}
@test "a copy command that is not the path of a program is refused" {
  # .env is also read by the shell: a value with spaces would run its second word.
  _stub_docker
  local v
  for v in 'rclone copy x' 'relative.sh' "$MM_ROOT/missing.sh" '/bin/sh;id'; do
    run env MM_ROOT="$MM_ROOT" bash -c 'source "$1/lib/common.sh"; source "$1/lib/backup.sh"; MM_BACKUP_COPY_CMD="$2"; copy_cmd_valid "$2"' _ "$DEPLOY_ROOT" "$v"
    [ "$status" -ne 0 ] || { echo "accepted: $v"; false; }
  done
  printf '#!/bin/sh\n' > "$MM_ROOT/ok.sh"; chmod +x "$MM_ROOT/ok.sh"
  copy_cmd_valid "$MM_ROOT/ok.sh"
}
@test "a re-run and an upgrade go on when only the copy failed" {
  : > "$MM_ROOT/admin.credentials"
  backup() { return "$MM_BACKUP_COPY_FAILED"; }
  run preinstall_backup
  [ "$status" -eq 0 ]
  [[ "$output" == *"second location"* ]] || false
  backup() { return 1; }
  run preinstall_backup
  [ "$status" -ne 0 ]
}
@test "no backup is taken while a restore has not finished" {
  _stub_docker; mkdir -p "$MM_ROOT/backups"; : > "$MM_ROOT/backups/$MM_RESTORE_MARK"
  run backup
  [ "$status" -ne 0 ]
  [[ "$output" == *"restore"* ]] || false
  [ -z "$(ls "$MM_ROOT/backups")" ]
}

# ── the nightly job ──────────────────────────────────────────────────────────
_cron_env() {
  export MM_CRON_DIR="$MM_ROOT/cron.d" MM_CRON_OTHER="$MM_ROOT/crontab"
  mkdir -p "$MM_CRON_DIR"; : > "$MM_CRON_OTHER"
  crontab() { return 1; }; cron() { :; }
}
@test "the nightly job runs mmctl backup without media, once" {
  _cron_env
  nightly_job on 2>/dev/null; nightly_job on 2>/dev/null
  f="$MM_CRON_DIR/matrixmedia-backup"
  [ "$(ls "$MM_CRON_DIR")" = matrixmedia-backup ]
  [ "$(file_mode "$f")" = 644 ]
  [ "$(grep -c '^[^#]*mmctl backup' "$f")" -eq 1 ]
  ! grep -q -- '--media' "$f" || false
  grep -q '^PATH=' "$f"
  grep -q "^MM_ROOT=$MM_ROOT\$" "$f"
  grep -qE '^[0-9]+ [0-9]+ \* \* \* root ' "$f"
  nightly_job off 2>/dev/null
  [ ! -e "$f" ]
}
@test "no second job when the operator already has one, wherever it is" {
  _cron_env
  echo '0 1 * * * root /usr/local/bin/mmctl backup --media' > "$MM_CRON_DIR/my-own"
  run nightly_job on
  [ "$status" -eq 0 ]
  [[ "$output" == *"my-own"* ]] || false
  [ ! -e "$MM_CRON_DIR/matrixmedia-backup" ]
  rm "$MM_CRON_DIR/my-own"
  crontab() { echo '0 1 * * * mmctl backup'; }
  run nightly_job on
  [ ! -e "$MM_CRON_DIR/matrixmedia-backup" ]
}
@test "off removes only the installer's own job" {
  _cron_env
  echo '0 3 * * * root /usr/local/bin/mmctl backup' > "$MM_CRON_DIR/matrixmedia-backup"   # by hand, from the guide
  run nightly_job off
  [ "$status" -ne 0 ]
  [ -f "$MM_CRON_DIR/matrixmedia-backup" ]
}
@test "install.sh switches the job on for a first install only, and not when told not to" {
  # An existing server may have a small disk: it gets a hint, never a sudden daily backup.
  _cron_env
  FIRST_INSTALL=0 run install_nightly_job
  [ ! -e "$MM_CRON_DIR/matrixmedia-backup" ]
  [[ "$output" == *"mmctl backup --nightly on"* ]] || false
  FIRST_INSTALL=1 MM_BACKUP_NIGHTLY=false run install_nightly_job
  [ ! -e "$MM_CRON_DIR/matrixmedia-backup" ]
  FIRST_INSTALL=1 run install_nightly_job
  [ -f "$MM_CRON_DIR/matrixmedia-backup" ]
  # Decided before the run writes admin.credentials, which makes every install look finished.
  first="$(grep -n 'FIRST_INSTALL=0' "$DEPLOY_ROOT/install.sh" | head -1 | cut -d: -f1)"
  creds="$(grep -n '> "$MM_ROOT/admin.credentials"' "$DEPLOY_ROOT/install.sh" | head -1 | cut -d: -f1)"
  job="$(grep -n '^install_nightly_job' "$DEPLOY_ROOT/install.sh" | cut -d: -f1)"
  [ "$first" -lt "$creds" ]; [ "$creds" -lt "$job" ]
}
@test "the backup settings survive a re-run of the installer" {
  carry="$(sed -n '/^if \[ -f "\$MM_ROOT\/.env" \]; then$/,/^fi$/p' "$DEPLOY_ROOT/install.sh")"
  persist="$(sed -n '/^for v in .*MM_REGISTRY/,/^done$/p' "$DEPLOY_ROOT/install.sh")"
  for k in MM_BACKUP_COPY_CMD MM_BACKUP_KEEP_MEDIA MM_BACKUP_NIGHTLY; do
    [[ "$carry" == *"$k"* && "$persist" == *"$k"* ]] || { echo "lost on a re-run: $k"; false; }
    grep -q "$k" "$DEPLOY_ROOT/.env.example" || { echo "not in .env.example: $k"; false; }
  done
}
