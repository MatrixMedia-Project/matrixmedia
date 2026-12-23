load helper

# `mmctl upgrade` pulled new images and started them on the configuration files the server was
# installed with. It only warned about some of what the old files missed, so a server could be
# "upgraded" for months with an old docker-compose.yml, nginx.conf and pg_hba.conf.
#
# `[[ ]] || false` throughout: on bash < 4.1 (macOS /bin/bash) a failing [[ ]] that is not
# a test's last command does not fail the test.

HBA=config/mm-postgres-pg_hba.conf

setup() {
  setup_tmp
  local l
  for l in common preflight secrets render up smoke backup lifecycle refresh; do
    [ ! -f "$DEPLOY_ROOT/lib/$l.sh" ] || source "$DEPLOY_ROOT/lib/$l.sh"
  done
  LOG="$MM_ROOT/calls.log"; RUN="$MM_ROOT/run"; mkdir -p "$RUN"; : > "$LOG"
  mkdir -p "$MM_ROOT/templates"
  printf 'MM_ROOT=%s\nMM_DOMAIN=example.com\n' "$MM_ROOT" > "$MM_ROOT/.env"
  echo 'MM_VERSION=0.12.1' > "$MM_ROOT/versions.env"; echo 0.12.1 > "$MM_ROOT/templates/.release"
  generate_secrets
  _template nginx.tmpl.conf 'server ${MM_DOMAIN}; # v1'
  _template livekit.tmpl.yaml 'key: ${LK_API_SECRET} # v1'
  cp "$DEPLOY_ROOT/templates/mm-postgres-pg_hba.tmpl.conf" "$MM_ROOT/templates/"
  echo 'services: {} # v1' > "$MM_ROOT/docker-compose.tmpl.yml"
  # mmctl's own folder: the same release, with the same templates.
  MM_DEPLOY_DIR="$MM_ROOT/src/deploy"; _own_folder_as_installed

  wait_healthy() { echo "wait_healthy" >> "$LOG"; }
  self_smoke() { echo "self_smoke" >> "$LOG"; [ -z "${SMOKE_FAILS:-}" ]; }
  sleep() { :; }
  DC=(compose --env-file "$MM_ROOT/.env" --env-file "$MM_ROOT/.env.secrets" -f "$MM_ROOT/docker-compose.yml")
  local c
  for c in mm-web:nginx.conf livekit:livekit.yaml mm-postgres:mm-postgres-pg_hba.conf mm-core:; do
    echo 2020-01-01T00:00:00Z > "$RUN/matrixmedia-${c%%:*}-1.started"
    echo "$MM_ROOT/config/${c#*:}" > "$RUN/matrixmedia-${c%%:*}-1.mount"
  done
}
teardown() { [ -z "${PG:-}" ] || _real_postgres_gone; teardown_tmp; }

_template() { echo "$2" > "$MM_ROOT/templates/$1"; }
_own_folder_as_installed() {
  rm -rf "$MM_DEPLOY_DIR"; mkdir -p "$MM_DEPLOY_DIR/templates"
  cp "$MM_ROOT/templates/"*.tmpl.* "$MM_DEPLOY_DIR/templates/"
  cp "$MM_ROOT/docker-compose.tmpl.yml" "$MM_ROOT/versions.env" "$MM_DEPLOY_DIR/"
}
# compose stand-in: refuses a file with BROKEN in it, as `docker compose config` would.
compose() {
  local file="" prev="" a
  for a in "$@"; do if [ "$prev" = -f ]; then file="$a"; fi; prev="$a"; done
  echo "compose $* [$(cat "$file" 2>/dev/null | head -1)]" >> "$LOG"
  case "$*" in
    *" config -q") ! grep -q BROKEN "$file" || { echo "yaml: line 1: did not find expected key" >&2; return 1; } ;;
    *" pull") [ -z "${PULL_FAILS:-}" ] ;;
  esac
}
# docker stand-in: a few running containers, each with the start time and the config file in
# $RUN, and a Postgres that reads its pg_hba.conf from the live file.
docker() {
  local n
  case "$1 $2" in
    "exec matrixmedia-synapse-1") echo "ed25519 a_TEST key"; return 0 ;;
    *) case "$*" in *pg_dump*) head -c 600 /dev/urandom; return 0 ;; esac ;;
  esac
  printf 'docker %s\n' "$*" | tr '\n' ' ' >> "$LOG"; echo >> "$LOG"
  case "$1" in
    ps) for n in "$RUN"/*.started; do basename "$n" .started; done ;;
    inspect)
      for n in "$@"; do :; done
      case "$*" in
        *IPAddress*) echo 172.28.0.5 ;;
        *) echo "$(cat "$RUN/$n.started") $(cat "$RUN/$n.mount")" ;;
      esac ;;
    restart) shift; for n in "$@"; do _starts "$n"; cp "$MM_ROOT/$HBA" "$RUN/hba-in-use"; done ;;
    exec)
      case "$*" in
        *pg_hba_file_rules*) if grep -q SYNTAX "$MM_ROOT/$HBA"; then echo 'line 9: invalid authentication method "SYNTAX"'; fi ;;
        *mm_db_admin_password*) ! grep -qs LOCKOUT "$RUN/hba-in-use" ;;
      esac ;;
    compose) case "$*" in *" exec -T "*) cat > /dev/null ;; esac ;;
  esac
}
_starts() { date -u +%Y-%m-%dT%H:%M:%S.999Z > "$RUN/$1.started"; }
_later() { command sleep 1.1; }      # start times and file times are compared by the second
_line() { grep -n -m 1 -e "$1" "$LOG" | cut -d: -f1; }
# In a subshell: a render loads .env and the secrets into the environment, where an upgrade that
# fails to read them itself would still find them.
_installed() { ( render_templates; note_config_in_use ); : > "$LOG"; }
_upgrade() { run mm_upgrade; [ "$status" -eq 0 ] || { echo "$output"; return 1; }; }
_newer_templates() {   # what a release with other configuration files leaves in $MM_ROOT
  _template nginx.tmpl.conf 'server ${MM_DOMAIN}; # v2'
  echo 'services: {} # v2' > "$MM_ROOT/docker-compose.tmpl.yml"
  _own_folder_as_installed
}

# ── the files mmctl wrote ────────────────────────────────────────────────────

@test "upgrade makes outdated files anew, starts the stack on them, and the backup has the old ones" {
  _installed; _newer_templates
  _upgrade
  [ "$(cat "$MM_ROOT/config/nginx.conf")" = 'server example.com; # v2' ]
  [ "$(cat "$MM_ROOT/docker-compose.yml")" = 'services: {} # v2' ]
  grep -q ' up -d .*v2' "$LOG"
  [[ "$output" == *"$MM_ROOT/config/nginx.conf"* ]] || false
  [[ "$output" == *"$MM_ROOT/docker-compose.yml"* ]] || false
  old="$(tar xzOf "$MM_ROOT"/backups/config-*.tar.gz config/nginx.conf docker-compose.yml)"
  [ "$old" = "$(printf 'server example.com; # v1\nservices: {} # v1')" ]
}

@test "a second upgrade right after changes and restarts nothing" {
  _installed; _newer_templates
  _upgrade
  # Not the times of .env.secrets: generate_secrets touches it at every run.
  _state() { ( cd "$MM_ROOT" && find config docker-compose.yml templates -type f -exec ls -lin {} + ; cat config/.rendered config/.in-use; cksum .env .env.secrets ); }
  before="$(_state)"; : > "$LOG"
  _later; _upgrade
  [ "$(_state)" = "$before" ]
  ! grep -q '^docker restart' "$LOG" || false
  [[ "$output" == *"nothing to renew"* ]] || false
  [ ! -e "$(_stage_dir)" ]
}

@test "a changed setting in .env reaches the files that use it" {
  _installed
  sed -i.bak 's/example.com/other.example/' "$MM_ROOT/.env"
  _upgrade
  [ "$(cat "$MM_ROOT/config/nginx.conf")" = 'server other.example; # v1' ]
}

# `up -d` looks at the compose file only: a container whose mounted file has new content goes
# on with the old one.
@test "upgrade restarts the containers that use a changed file, and no other" {
  _installed; _newer_templates
  _upgrade
  [ "$(grep '^docker restart' "$LOG")" = "docker restart matrixmedia-mm-web-1 " ]
  [ "$(_line ' up -d ')" -lt "$(_line '^docker restart')" ]
  [ "$(_line '^docker restart')" -lt "$(_line '^wait_healthy')" ]
}

@test "a container that compose started after the change is not restarted once more" {
  _installed; _newer_templates
  eval "$(declare -f compose | sed '1s/compose/fake_compose/')"
  compose() { fake_compose "$@" || return; case "$*" in *" up -d "*) _starts matrixmedia-mm-web-1 ;; esac; }
  _upgrade
  ! grep -q '^docker restart' "$LOG" || false
}

@test "an upgrade that stopped after it wrote the files leaves the restart to the next one" {
  _installed; _newer_templates
  eval "$(declare -f compose | sed '1s/compose/fake_compose/')"
  compose() { fake_compose "$@" || return; case "$*" in *" up -d "*) return 1 ;; esac; }
  run mm_upgrade
  [ "$status" -ne 0 ]
  [[ "$output" == *"mmctl restore"* ]] || false
  ! grep -q '^docker restart' "$LOG" || false
  eval "$(declare -f fake_compose | sed '1s/fake_compose/compose/')"
  _upgrade
  grep -q '^docker restart matrixmedia-mm-web-1 ' "$LOG"
}

# The files are kept under version control, say, and config/ has links to them. The link itself is
# older than every start of the container.
@test "a linked config file comes into use, and the backup has what it held" {
  _installed; mkdir "$MM_ROOT/vault"
  local f
  for f in nginx.conf mm-postgres-pg_hba.conf; do mv "$MM_ROOT/config/$f" "$MM_ROOT/vault/$f"; ln -s "../vault/$f" "$MM_ROOT/config/$f"; done
  _starts matrixmedia-mm-web-1; _starts matrixmedia-mm-postgres-1; _later
  _newer_templates; _new_hba '# v2'
  _upgrade
  [ -L "$MM_ROOT/config/nginx.conf" ]
  [ "$(cat "$MM_ROOT/vault/nginx.conf")" = 'server example.com; # v2' ]
  grep -q '^docker restart matrixmedia-mm-web-1 ' "$LOG" || { cat "$LOG"; false; }
  grep -q '# v2' "$RUN/hba-in-use"
  [ "$(tar xzOf "$MM_ROOT"/backups/config-*.tar.gz config/nginx.conf)" = 'server example.com; # v1' ]
  tar xzOf "$MM_ROOT"/backups/config-*.tar.gz "$HBA" | grep -q mm_admin
  : > "$LOG"; _later; _upgrade
  ! grep -q '^docker restart' "$LOG" || false
}

# The record says what the containers ran with at the end of the last upgrade. One that was
# started since may have read something else.
@test "a file that was changed for a while and is right again comes back into use" {
  _installed; cp "$MM_ROOT/config/nginx.conf" "$MM_ROOT/good"; _later
  echo '# all open, for debugging' >> "$MM_ROOT/config/nginx.conf"
  _starts matrixmedia-mm-web-1; _later                 # mmctl restart mm-web
  cp "$MM_ROOT/good" "$MM_ROOT/config/nginx.conf"
  _upgrade
  [ "$(grep '^docker restart' "$LOG")" = "docker restart matrixmedia-mm-web-1 " ] || { cat "$LOG"; false; }
  : > "$LOG"; _later; _upgrade
  ! grep -q '^docker restart' "$LOG" || false
}

# ── the files somebody edited ────────────────────────────────────────────────

@test "a .mm-new file somebody is working in stays, is named, and is in the backup" {
  _installed
  local f
  for f in config/nginx.conf docker-compose.yml; do echo '# mine' >> "$MM_ROOT/$f"; done
  _newer_templates; _upgrade
  for f in config/nginx.conf docker-compose.yml; do echo '# merged by hand' >> "$MM_ROOT/$f.mm-new"; done
  _template nginx.tmpl.conf 'server ${MM_DOMAIN}; # v3'; echo 'services: {} # v3' > "$MM_ROOT/docker-compose.tmpl.yml"; _own_folder_as_installed
  rm -rf "$MM_ROOT/backups"
  _upgrade
  for f in config/nginx.conf docker-compose.yml; do
    grep -q '# merged by hand' "$MM_ROOT/$f.mm-new" || { echo "lost: $f.mm-new"; false; }
    [[ "$output" == *"changed these"*"$MM_ROOT/$f.mm-new"* ]] || { echo "$output"; false; }
    tar xzOf "$MM_ROOT"/backups/config-*.tar.gz "$f.mm-new" | grep -q '# merged by hand'
  done
  # Put to use, they are out of the way for the version that came in between.
  for f in config/nginx.conf docker-compose.yml; do cp "$MM_ROOT/$f.mm-new" "$MM_ROOT/$f"; rm "$MM_ROOT/$f.mm-new"; done
  _upgrade
  [ "$(cat "$MM_ROOT/config/nginx.conf.mm-new" "$MM_ROOT/docker-compose.yml.mm-new")" = "$(printf 'server example.com; # v3\nservices: {} # v3')" ]
}

@test "a hand-edited file stays, the new version goes beside it, and the end of the run says so" {
  _installed
  echo '# mine' >> "$MM_ROOT/docker-compose.yml"
  _newer_templates
  _upgrade
  [ "$(cat "$MM_ROOT/docker-compose.yml")" = "$(printf 'services: {} # v1\n# mine')" ]
  [ "$(cat "$MM_ROOT/docker-compose.yml.mm-new")" = 'services: {} # v2' ]
  [ "$(file_mode "$MM_ROOT/docker-compose.yml.mm-new")" = 600 ]
  [ "$(cat "$MM_ROOT/config/nginx.conf")" = 'server example.com; # v2' ]     # the others go on
  tail="$(tail -4 <<<"$output")"
  [[ "$tail" == *"NOT up to date"*"$MM_ROOT/docker-compose.yml"*".mm-new"* ]] || { echo "$output"; false; }
}

@test "the same new version is offered until it is dealt with, then the upgrade is quiet about it" {
  _installed
  echo '# mine' >> "$MM_ROOT/config/nginx.conf"; _newer_templates
  _upgrade; _upgrade
  [[ "$output" == *"NOT up to date"* && "$output" != *"nothing to renew"* ]] || false
  _later
  printf 'server example.com; # v2\n# mine\n' > "$MM_ROOT/config/nginx.conf"; rm "$MM_ROOT/config/nginx.conf.mm-new"
  : > "$LOG"
  _upgrade
  [[ "$output" != *"NOT up to date"* ]] || false
  [ ! -e "$MM_ROOT/config/nginx.conf.mm-new" ]
  grep -q '^docker restart matrixmedia-mm-web-1 ' "$LOG"      # it runs with the edited file now
  : > "$LOG"; _later; _upgrade
  ! grep -q '^docker restart' "$LOG" || false
}

@test "an operator who takes the new version whole gets it into use with the next upgrade" {
  _installed
  echo '# mine' >> "$MM_ROOT/config/nginx.conf"; _newer_templates
  _upgrade; : > "$LOG"; _later
  cp "$MM_ROOT/config/nginx.conf.mm-new" "$MM_ROOT/config/nginx.conf"
  _upgrade
  [ ! -e "$MM_ROOT/config/nginx.conf.mm-new" ]
  [[ "$output" != *"NOT up to date"* ]] || false
  grep -q '^docker restart matrixmedia-mm-web-1 ' "$LOG"
}

@test "without a record a file that differs is kept, and one that is right gets a record" {
  _installed; rm "$MM_ROOT/config/.rendered" "$MM_ROOT/config/.in-use"
  _template nginx.tmpl.conf 'server ${MM_DOMAIN}; # v2'; _own_folder_as_installed
  _upgrade
  [ "$(cat "$MM_ROOT/config/nginx.conf")" = 'server example.com; # v1' ]
  [ "$(cat "$MM_ROOT/config/nginx.conf.mm-new")" = 'server example.com; # v2' ]
  [[ "$output" == *"NOT up to date"*"config/nginx.conf"* ]] || false
  ! grep -q '^docker restart' "$LOG" || false       # old files that did not change restart nothing
  # from now on this server can tell
  _template livekit.tmpl.yaml 'key: ${LK_API_SECRET} # v2'; _own_folder_as_installed
  _upgrade
  grep -q '# v2$' "$MM_ROOT/config/livekit.yaml"
}

# ── nothing changes when something is wrong ──────────────────────────────────

_untouched() {
  [ "$(cat "$MM_ROOT/config/nginx.conf")" = 'server example.com; # v1' ] || { echo "nginx.conf changed"; return 1; }
  [ "$(cat "$MM_ROOT/docker-compose.yml")" = 'services: {} # v1' ] || { echo "docker-compose.yml changed"; return 1; }
  ! grep -qE ' up -d|^docker restart' "$LOG" || { echo "something was started:"; cat "$LOG"; return 1; }
  [ ! -e "$(_stage_dir)" ] || { echo "files with secrets left in $(_stage_dir)"; return 1; }
}

@test "a compose file docker does not accept stops the upgrade before it pulls or writes" {
  _installed; _newer_templates
  echo 'BROKEN' > "$MM_ROOT/docker-compose.tmpl.yml"
  run mm_upgrade
  [ "$status" -ne 0 ]
  [[ "$output" == *"docker-compose.yml"* && "$output" == *"nothing was pulled or restarted"* ]] || { echo "$output"; false; }
  ! grep -q ' pull' "$LOG" || false
  _untouched
}

@test "a pull that fails has changed nothing, and it pulls what the new compose file names" {
  _installed; _newer_templates
  PULL_FAILS=1
  run mm_upgrade
  [ "$status" -ne 0 ]
  [[ "$output" == *"pull failed"* ]] || false
  grep -q ' pull \[services: {} # v2\]' "$LOG"
  _untouched
}

@test "a template with a setting this server does not have stops the upgrade and names it" {
  _installed
  _template nginx.tmpl.conf 'server ${MM_NOT_SET_HERE}'
  run mm_upgrade
  [ "$status" -ne 0 ]
  [[ "$output" == *"MM_NOT_SET_HERE"* ]] || false
  ! grep -q ' pull' "$LOG" || false
  _untouched
}

# The disk is full, and somebody else takes the space an emptied file sets free: neither the new
# file nor the old one can be written. Later runs took the empty file for an edited one.
@test "a file that could not be put back keeps its old copy, and the next upgrade repairs it" {
  _installed; _newer_templates
  cat() { case "$1" in *"/.new-config/"*/nginx.conf) echo "no space left on device" >&2; return 1 ;; esac; command cat "$@"; }
  run mm_upgrade
  [ "$status" -ne 0 ]
  [ ! -s "$MM_ROOT/config/nginx.conf" ]
  [[ "$output" == *"could not be put back"*"$(_stage_dir)/old/config/nginx.conf"* ]] || { echo "$output"; false; }
  [ "$(< "$(_stage_dir)/old/config/nginx.conf")" = 'server example.com; # v1' ]
  unset -f cat; rm -rf "$MM_ROOT/backups"
  run refresh_recover; [ "$status" -eq 0 ]       # as mmctl does first
  _upgrade
  [ "$(cat "$MM_ROOT/config/nginx.conf")" = 'server example.com; # v2' ]
  [ "$(tar xzOf "$MM_ROOT"/backups/config-*.tar.gz config/nginx.conf)" = 'server example.com; # v1' ]
  [[ "$output" != *"NOT up to date"* ]] || { echo "$output"; false; }
  [ ! -e "$(_stage_dir)" ]
}

@test "mm-postgres is not restarted with a pg_hba.conf that could not be put back" {
  _installed; cp "$MM_ROOT/$HBA" "$MM_ROOT/hba.before"; _newer_templates; _new_hba '# v2'
  cat() { case "$1" in *"/.new-config/new/"*/nginx.conf|*"/.new-config/old/"*) return 1 ;; esac; command cat "$@"; }
  run mm_upgrade
  [ "$status" -ne 0 ]
  [ ! -s "$MM_ROOT/$HBA" ]                       # empty, it lets nobody in
  [ "$(grep -c '^docker restart matrixmedia-mm-postgres-1 ' "$LOG")" -eq 1 ] || { cat "$LOG"; false; }
  grep -q '# v2' "$RUN/hba-in-use"               # it goes on with the rules it was tried with
  unset -f cat
  run refresh_recover; [ "$status" -eq 0 ]
  cmp "$MM_ROOT/hba.before" "$MM_ROOT/$HBA"
  cmp "$MM_ROOT/hba.before" "$RUN/hba-in-use"
}

@test "taking a run back deletes only files that were not there before" {
  _installed; _newer_templates; _template added.tmpl.conf 'new here'; _own_folder_as_installed
  refresh_plan
  _refresh_note_old
  local f; for f in $REFRESH_PUT; do put_rendered "$f" "$(_stage_dir)/new/$f"; done
  rm "$(_stage_dir)/old/docker-compose.yml"
  run _refresh_undo
  [ "$status" -ne 0 ]                              # its copy is gone: that is no reason to delete it
  [ "$(cat "$MM_ROOT/docker-compose.yml")" = 'services: {} # v2' ]
  [ "$(cat "$MM_ROOT/config/nginx.conf")" = 'server example.com; # v1' ]
  [ ! -e "$MM_ROOT/config/added.conf" ]
}

# ── mm-postgres-pg_hba.conf: a wrong one locks everybody out ─────────────────

_new_hba() { echo "$1" >> "$MM_ROOT/templates/mm-postgres-pg_hba.tmpl.conf"; _own_folder_as_installed; }

@test "a new pg_hba.conf is in use before the other services start, and mm-core can log in" {
  _installed; _new_hba '# v2'
  _upgrade
  grep -q '# v2' "$MM_ROOT/$HBA"
  [ "$(_line 'pg_hba_file_rules')" -lt "$(_line '^docker restart matrixmedia-mm-postgres-1 ')" ]
  [ "$(_line '^docker restart matrixmedia-mm-postgres-1 ')" -lt "$(_line ' up -d ')" ]
  [ "$(grep -c '^docker restart' "$LOG")" -eq 1 ]
}

@test "a pg_hba.conf Postgres cannot read is taken back before anything restarts" {
  _installed; cp "$MM_ROOT/$HBA" "$MM_ROOT/hba.before"
  _new_hba 'host all all 0.0.0.0/0 SYNTAX'
  run mm_upgrade
  [ "$status" -ne 0 ]
  [[ "$output" == *"line 9: invalid authentication method"* ]] || { echo "$output"; false; }
  cmp "$MM_ROOT/hba.before" "$MM_ROOT/$HBA"
  _untouched
  # and the old file still counts as mmctl's own
  [ "$(_sum_of .rendered "$HBA")" = "$(_sha256 "$MM_ROOT/$HBA")" ]
}

@test "a pg_hba.conf that keeps mm-core out is taken back, and Postgres restarts on the old one" {
  _installed; cp "$MM_ROOT/$HBA" "$MM_ROOT/hba.before"; _newer_templates
  _new_hba '# LOCKOUT'
  run mm_upgrade
  [ "$status" -ne 0 ]
  cmp "$MM_ROOT/hba.before" "$MM_ROOT/$HBA"
  cmp "$MM_ROOT/hba.before" "$RUN/hba-in-use"
  [ "$(grep -c '^docker restart matrixmedia-mm-postgres-1 ' "$LOG")" -eq 2 ]
  ! grep -q ' up -d' "$LOG" || false
  [ "$(cat "$MM_ROOT/config/nginx.conf")" = 'server example.com; # v1' ]
}

# Start times and file times are compared by the second, and a clock can be wrong. A server that
# was not restarted passes every login check with its old rules.
@test "a new pg_hba.conf is tried by a restart of its own, whatever the start time says" {
  _installed; cp "$MM_ROOT/$HBA" "$MM_ROOT/hba.before"
  echo 2099-01-01T00:00:00Z > "$RUN/matrixmedia-mm-postgres-1.started"
  _new_hba '# LOCKOUT'
  run mm_upgrade
  [ "$status" -ne 0 ]
  cmp "$MM_ROOT/hba.before" "$MM_ROOT/$HBA"
  cmp "$MM_ROOT/hba.before" "$RUN/hba-in-use"
}

@test "a pg_hba.conf the operator broke stops the upgrade before the database restarts on it" {
  _installed
  echo 'host all all 0.0.0.0/0 SYNTAX' >> "$MM_ROOT/$HBA"
  run mm_upgrade
  [ "$status" -ne 0 ]
  [[ "$output" == *"line 9: invalid authentication method"* ]] || { echo "$output"; false; }
  [[ "$output" != *"is back"* && "$output" != *"are back"* ]] || { echo "$output"; false; }
  grep -q SYNTAX "$MM_ROOT/$HBA"        # it is theirs: named, not replaced
  _untouched
  # repaired, it comes into use with the next upgrade
  sed -i.bak 's/^host all all .*SYNTAX$/# mine/' "$MM_ROOT/$HBA"; : > "$LOG"
  _upgrade
  [ "$(_line '^docker restart matrixmedia-mm-postgres-1 ')" -lt "$(_line ' up -d ')" ]
}

@test "a pg_hba template without mm-core's or mmctl's line is refused before it is written" {
  _installed; cp "$MM_ROOT/$HBA" "$MM_ROOT/hba.before"
  local who
  for who in mm_admin '^local'; do
    grep -v "$who" "$DEPLOY_ROOT/templates/mm-postgres-pg_hba.tmpl.conf" > "$MM_ROOT/templates/mm-postgres-pg_hba.tmpl.conf"
    run mm_upgrade
    [ "$status" -ne 0 ]
    [[ "$output" == *"lock"* ]] || false
    cmp "$MM_ROOT/hba.before" "$MM_ROOT/$HBA"
  done
  _untouched
}

# ── templates that are not the right ones ────────────────────────────────────

@test "images newer than the templates: the upgrade says how to get the configuration too" {
  _installed
  echo 'MM_VERSION=0.13.0' >> "$MM_ROOT/.env"
  _upgrade
  [[ "$output" == *"mmctl upgrade --to v0.13.0"* ]] || { echo "$output"; false; }
  sed -i.bak 's/^MM_VERSION=.*/MM_VERSION=dev/' "$MM_ROOT/.env"
  _upgrade
  [[ "$output" == *"MM_VERSION=dev"*"mmctl upgrade --to"* ]] || { echo "$output"; false; }
}

@test "an mmctl of a newer release does not bring its templates to the older images, and says so" {
  _installed
  echo 'MM_VERSION=0.13.0' > "$MM_DEPLOY_DIR/versions.env"
  echo 'server ${MM_DOMAIN}; # v3' > "$MM_DEPLOY_DIR/templates/nginx.tmpl.conf"
  _upgrade
  [ "$(cat "$MM_ROOT/config/nginx.conf")" = 'server example.com; # v1' ]
  [[ "$output" == *"mmctl upgrade --to v0.13.0"* ]] || { echo "$output"; false; }
}

@test "a checkout that moved on within a release is noticed" {
  _installed
  echo 'server ${MM_DOMAIN}; # v3' > "$MM_DEPLOY_DIR/templates/nginx.tmpl.conf"
  _upgrade
  [ "$(cat "$MM_ROOT/config/nginx.conf")" = 'server example.com; # v1' ]
  [[ "$output" == *"other templates than this server was installed with"*"install.sh --build"* ]] || { echo "$output"; false; }
}

@test "templates of another release than the images are not used" {
  # after a restore: the images of 0.12.1, the templates of the release that did not work out
  _installed; _newer_templates; echo 0.13.0 > "$MM_ROOT/templates/.release"
  _upgrade
  [ "$(cat "$MM_ROOT/config/nginx.conf")" = 'server example.com; # v1' ]
  [[ "$output" == *"mmctl upgrade --to v0.12.1"* ]] || { echo "$output"; false; }
}

@test "templates an installer did not finish copying are not used, and the way out is named" {
  _installed; _newer_templates; echo incomplete > "$MM_ROOT/templates/.release"
  _upgrade
  [ "$(cat "$MM_ROOT/config/nginx.conf")" = 'server example.com; # v1' ]
  [[ "$output" == *"installer stopped"*"mmctl upgrade --to <tag>"* ]] || { echo "$output"; false; }
  rm "$MM_ROOT/versions.env"                     # a release whose pins nobody knows changes nothing about it
  _upgrade
  [ "$(cat "$MM_ROOT/config/nginx.conf")" = 'server example.com; # v1' ]
}

@test "with templates and images of one release nothing points at another one" {
  _installed
  _upgrade
  [[ "$output" != *"--to"* ]] || { echo "$output"; false; }
}

# ── what belongs to the new files ────────────────────────────────────────────

@test "the steps of the new configuration run on the new files, in order" {
  _installed; _newer_templates
  _remove_secret POSTGRES_CAPTION_WORKER_PASS
  _template added.tmpl.conf 'pass ${POSTGRES_CAPTION_WORKER_PASS}'; _own_folder_as_installed
  eval "$(declare -f docker | sed '1s/docker/fake_docker/')"
  docker() { case "$*" in *compose*) echo "ran-on [$(cat "$MM_ROOT/docker-compose.yml")] $*" >> "$LOG" ;; esac; fake_docker "$@"; }
  MM_CRON_DIR="$MM_ROOT/cron"; MM_CRON_OTHER=""; mkdir "$MM_CRON_DIR"; crontab() { return 1; }
  _upgrade
  grep -qx 'pass [0-9a-f]\{32\}' "$MM_ROOT/config/added.conf"
  grep -q 'ran-on \[services: {} # v2\].* run .*mm-switch' "$LOG"                       # the recordings folder
  grep -q 'ran-on \[services: {} # v2\].* exec -T mm-postgres psql' "$LOG"              # the caption role
  [ "$(_line ' pull ')" -lt "$(_line ' run .*mm-switch')" ]
  [ "$(_line ' run .*mm-switch')" -lt "$(_line ' up -d ')" ]
  [ "$(_line '^wait_healthy')" -lt "$(_line ' exec -T mm-postgres psql')" ]
  [[ "$output" == *"mmctl backup --nightly on"* ]] || false
}

@test "a compose file that mounts the ad folders gets them, owned by the containers' user" {
  _installed
  printf 'services: {} # v2\n#\n  - x/ad-media/incoming:/mm-ad-media/incoming\n' > "$MM_ROOT/docker-compose.tmpl.yml"; _own_folder_as_installed
  install() { echo "install $*" >> "$LOG"; }
  _upgrade
  grep -q "^install -d -m 0750 -o 100 -g 101 $MM_ROOT/ad-media $MM_ROOT/ad-media/incoming" "$LOG"
  [ "$(_line '^install -d')" -lt "$(_line ' up -d ')" ]
  mkdir -p "$MM_ROOT/ad-media/incoming"; : > "$LOG"
  _upgrade
  ! grep -q '^install' "$LOG" || false
}

@test "no message of an upgrade or a dry run holds a secret" {
  _installed; _template livekit.tmpl.yaml 'key: ${LK_API_SECRET} # v2'
  echo "pass: $(read_secret REDIS_PASSWORD)" >> "$MM_ROOT/config/livekit.yaml"
  run mm_upgrade_dry_run;  all="$output"
  _upgrade;                all="$all$output"
  while IFS='=' read -r k v; do
    case "$k" in LK_API_KEY|TURN_USER) continue ;; esac     # fixed names, no secrets
    [[ "$all" != *"$v"* ]] || { echo "$k is in the output"; return 1; }
  done < "$MM_ROOT/.env.secrets"
}

@test "a server without templates is upgraded as before, and told where they come from" {
  _installed; rm -r "$MM_ROOT/templates"
  _upgrade
  [[ "$output" == *"no templates"*"mmctl upgrade --to"* ]] || { echo "$output"; false; }
  grep -q ' up -d ' "$LOG"
}

# ── --dry-run ────────────────────────────────────────────────────────────────

@test "upgrade --dry-run says what would happen to each file and changes nothing" {
  _installed; _newer_templates
  echo '# mine' >> "$MM_ROOT/config/livekit.yaml"; _template livekit.tmpl.yaml 'key: ${LK_API_SECRET} # v2'
  _own_folder_as_installed; _remove_secret MM_SETTINGS_ENCRYPTION_KEY
  _all() { ( cd "$MM_ROOT" && find . -type f ! -name calls.log -exec ls -lin {} + | sort -k 11; ls -a ); }
  before="$(_all)"
  run mm_upgrade_dry_run
  [ "$status" -eq 0 ] || { echo "$output"; false; }
  [ "$(_all)" = "$before" ]
  [[ "$output" == *"would be made anew"*"$MM_ROOT/config/nginx.conf"*"$MM_ROOT/docker-compose.yml"*"would stay"*"$MM_ROOT/config/livekit.yaml"* ]] || { echo "$output"; false; }
  [[ "$output" == *".env.secrets: MM_SETTINGS_ENCRYPTION_KEY"* ]] || { echo "$output"; false; }
  ! grep -qE 'pull|up -d|^docker' "$LOG" || { cat "$LOG"; false; }
}

@test "upgrade --dry-run fails when an upgrade would stop, and is quiet when all is right" {
  _installed
  run mm_upgrade_dry_run
  [ "$status" -eq 0 ]
  [[ "$output" == *"no configuration file would change"* ]] || false
  echo BROKEN > "$MM_ROOT/docker-compose.tmpl.yml"
  run mm_upgrade_dry_run
  [ "$status" -ne 0 ]
  [[ "$output" == *"would stop here"* ]] || false
  [ -z "$(find "$MM_ROOT" -maxdepth 1 \( -name '.dry-run*' -o -name .new-config \))" ]
}

@test "upgrade --dry-run leaves a linked .env.secrets alone, and finds it by a relative link too" {
  _installed; _remove_secret MM_SETTINGS_ENCRYPTION_KEY
  mkdir "$MM_ROOT/vault"; mv "$MM_ROOT/.env.secrets" "$MM_ROOT/vault/s"
  local to before; before="$(cksum "$MM_ROOT/vault/s")"
  for to in "$MM_ROOT/vault/s" vault/s; do
    ln -sf "$to" "$MM_ROOT/.env.secrets"
    run mm_upgrade_dry_run
    [ "$status" -eq 0 ] || { echo "$to: $output"; false; }
    [[ "$output" == *".env.secrets: MM_SETTINGS_ENCRYPTION_KEY"* ]] || { echo "$to: $output"; false; }
    [ "$(cksum "$MM_ROOT/vault/s")" = "$before" ] || { echo "$to: the real file changed"; false; }
  done
}

@test "mmctl upgrade --dry-run reaches the dry run, not an upgrade" {
  _installed
  mkdir "$MM_ROOT/bin"; printf '#!/bin/sh\necho "RAN $*"\n' > "$MM_ROOT/bin/docker"; chmod +x "$MM_ROOT/bin/docker"
  PATH="$MM_ROOT/bin:$PATH" run bash "$DEPLOY_ROOT/mmctl" upgrade --dry-run
  [ "$status" -eq 0 ] || { echo "$output"; false; }
  [[ "$output" == *"nothing was changed"* ]] || false
  [[ "$output" != *"RAN"* ]] || false
  [ ! -e "$MM_ROOT/backups" ]
  run bash "$DEPLOY_ROOT/mmctl"
  [[ "$output" == *"--dry-run"*"configuration"* ]] || false
}

# `--to` with a `--dry-run` nobody looked at would be a real move to another release.
@test "mmctl upgrade refuses --dry-run together with --to, and anything it does not know" {
  _installed
  mkdir "$MM_ROOT/bin"; printf '#!/bin/sh\necho "RAN $*" >> "%s/ran"\nexit 1\n' "$MM_ROOT" | tee "$MM_ROOT/bin/docker" > "$MM_ROOT/bin/curl"; chmod +x "$MM_ROOT"/bin/*
  local args
  for args in "--to v9.9.9 --dry-run" "--to=v9.9.9 --dry-run" "--dry-run --to v9.9.9" "--dry-run now"; do
    PATH="$MM_ROOT/bin:$PATH" run bash "$DEPLOY_ROOT/mmctl" upgrade $args
    [ "$status" -ne 0 ] || { echo "accepted: $args"; false; }
    [[ "$output" == *"usage: mmctl upgrade"* ]] || { echo "$args: $output"; false; }
    [ ! -e "$MM_ROOT/ran" ] || { echo "$args: $(cat "$MM_ROOT/ran")"; false; }
  done
}

# ── the same with a real Postgres ────────────────────────────────────────────

# Called by teardown, so also when the test fails half-way.
_real_postgres_gone() { command docker rm -f "$PG" >/dev/null 2>&1 || true; command docker network rm "$PG" >/dev/null 2>&1 || true; }

@test "with a real Postgres: a good pg_hba.conf comes into use, a broken one and one that locks mm-core out do not" {
  command -v docker >/dev/null || skip "docker not available"
  command docker info >/dev/null 2>&1 || skip "docker daemon not running"
  PG="mmtest-hba-$$"; local net=10.219.78.0/24
  # The real docker, with names of its own instead of those of a server on this host.
  docker() { command docker "${@//matrixmedia_mm-db-net/$PG}"; }
  sleep() { command sleep "$1"; }
  MM_PG_APP_CONTAINER="$PG"; MM_DB_WAIT=8

  sed "s#172.28.0.0/24#$net#" "$DEPLOY_ROOT/templates/mm-postgres-pg_hba.tmpl.conf" > "$MM_ROOT/templates/mm-postgres-pg_hba.tmpl.conf"
  cp "$DEPLOY_ROOT"/templates/mm-postgres-{init.tmpl.sql,postgresql.tmpl.conf} "$MM_ROOT/templates/"
  mkdir -p "$MM_ROOT/secrets"; read_secret POSTGRES_APP_ADMIN_PASS | tr -d '\n' > "$MM_ROOT/secrets/admin"
  render_templates; chmod 644 "$MM_ROOT/config/mm-postgres-init.sql"
  command docker network create --subnet "$net" "$PG" >/dev/null
  command docker run -d --name "$PG" --network "$PG" --label "com.docker.compose.project=$PG" \
    -e POSTGRES_PASSWORD_FILE=/run/secrets/mm_db_admin_password \
    -v "$MM_ROOT/secrets/admin:/run/secrets/mm_db_admin_password:ro" \
    -v "$MM_ROOT/config/mm-postgres-init.sql:/docker-entrypoint-initdb.d/init.sql:ro" \
    -v "$MM_ROOT/config/mm-postgres-postgresql.conf:/etc/postgresql/postgresql.conf:ro" \
    -v "$MM_ROOT/$HBA:/etc/postgresql/pg_hba.conf:ro" \
    postgres:16-alpine -c config_file=/etc/postgresql/postgresql.conf -c hba_file=/etc/postgresql/pg_hba.conf >/dev/null
  local out="" good
  MM_DB_WAIT=60; _database_answers 1 && out="$out ready"; MM_DB_WAIT=8
  note_config_in_use; _later

  _try() { refresh_plan >/dev/null 2>&1 && refresh_apply 2>"$MM_ROOT/err"; }
  sed -i.bak "s#^\\(host *matrixmedia *mm_app .*\\)#\\1\nhost matrixmedia mm_added $net scram-sha-256#" "$MM_ROOT/templates/mm-postgres-pg_hba.tmpl.conf"
  _try && [ "$(_app_psql "SELECT count(*) FROM pg_hba_file_rules WHERE 'mm_added' = ANY(user_name)")" = 1 ] \
    && _core_can_log_in && out="$out good-in-use"
  cp "$MM_ROOT/$HBA" "$MM_ROOT/good"; cp "$MM_ROOT/templates/mm-postgres-pg_hba.tmpl.conf" "$MM_ROOT/good.tmpl"
  local up; up="$(command docker inspect -f '{{.State.StartedAt}}' "$PG")"

  echo "host all all $net no-such-method" >> "$MM_ROOT/templates/mm-postgres-pg_hba.tmpl.conf"
  _try || { cmp "$MM_ROOT/good" "$MM_ROOT/$HBA" && grep -q 'no-such-method' "$MM_ROOT/err" \
    && [ "$(command docker inspect -f '{{.State.StartedAt}}' "$PG")" = "$up" ] && _core_can_log_in && out="$out broken-refused"; }

  _later; sed "s#^\\(host *matrixmedia *mm_admin *\\)[^ ]*#\\110.99.99.0/24#" "$MM_ROOT/good.tmpl" > "$MM_ROOT/templates/mm-postgres-pg_hba.tmpl.conf"
  _try || { cmp "$MM_ROOT/good" "$MM_ROOT/$HBA" && grep -q 'It runs again' "$MM_ROOT/err" && _core_can_log_in && out="$out lockout-undone"; }

  [ "$out" = " ready good-in-use broken-refused lockout-undone" ] \
    || { echo "got:$out"; cat "$MM_ROOT/err"; command docker logs --tail 15 "$PG"; false; }
}
