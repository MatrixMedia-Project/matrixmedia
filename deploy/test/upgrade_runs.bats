load helper

# `mmctl` as a program of its own, as an operator starts it: two at once, one that is stopped
# half-way, and one that has to read .env itself. In the shell of a test none of that shows:
# it has no second process, and it still knows every setting an earlier render loaded.
#
# `[[ ]] || false` throughout: on bash < 4.1 (macOS /bin/bash) a failing [[ ]] that is not
# a test's last command does not fail the test.

HBA=config/mm-postgres-pg_hba.conf

setup() {
  setup_tmp
  LOG="$MM_ROOT/calls.log"; RUN="$MM_ROOT/run"; mkdir -p "$RUN" "$MM_ROOT/bin" "$MM_ROOT/templates"; : > "$LOG"
  printf 'MM_ROOT=%s\nMM_DOMAIN=example.com\n' "$MM_ROOT" > "$MM_ROOT/.env"
  echo 'MM_VERSION=0.12.1' > "$MM_ROOT/versions.env"; echo 0.12.1 > "$MM_ROOT/templates/.release"
  _template nginx.tmpl.conf 'server ${MM_DOMAIN}; # v1'
  _template livekit.tmpl.yaml 'key: ${LK_API_SECRET} # v1'
  _template traefik-dynamic.tmpl.yaml 'from: ${MM_VPN_CIDR} # v1'
  cp "$DEPLOY_ROOT/templates/mm-postgres-pg_hba.tmpl.conf" "$MM_ROOT/templates/"
  echo 'services: {} # v1' > "$MM_ROOT/docker-compose.tmpl.yml"
  _fake_programs
  local c
  for c in mm-web:nginx.conf livekit:livekit.yaml mm-postgres:mm-postgres-pg_hba.conf; do
    echo 2020-01-01T00:00:00Z > "$RUN/matrixmedia-${c%%:*}-1.started"
    echo "$MM_ROOT/config/${c#*:}" > "$RUN/matrixmedia-${c%%:*}-1.mount"
  done
  _lib 'generate_secrets; write_secret_files; render_templates; note_config_in_use'
  cp -R "$MM_ROOT/config" "$RUN/before"; cp "$MM_ROOT/docker-compose.yml" "$RUN/before/"
}
teardown() {
  rm -f "$RUN/hold" "$RUN/hold-check"
  if [ -s "$RUN/left-running" ]; then kill "$(cat "$RUN/left-running")" 2>/dev/null || true; fi
  if [ -n "${UPGRADE:-}" ]; then kill -9 -- "-$UPGRADE" 2>/dev/null || true; fi
  teardown_tmp
}

_template() { echo "$2" > "$MM_ROOT/templates/$1"; }
_new_release_files() {
  _template nginx.tmpl.conf 'server ${MM_DOMAIN}; # v2'
  echo 'services: {} # v2' > "$MM_ROOT/docker-compose.tmpl.yml"
  echo "# v2${1:+ $1}" >> "$MM_ROOT/templates/mm-postgres-pg_hba.tmpl.conf"
}
# _lib CODE -- run CODE with mmctl's libs in a shell of its own.
_lib() { bash -c 'for l in common preflight secrets render up smoke backup lifecycle refresh; do source "$1/lib/$l.sh"; done; eval "$2"' _ "$DEPLOY_ROOT" "$1" 3>&-; }

# docker: a few running containers with a start time and a config file each, and a Postgres that
# works with the pg_hba.conf it was last started with. While $RUN/hold exists, `docker restart`
# does not return, and `docker compose config` not while $RUN/hold-check does. curl: every probe of the self-test gets the answer it wants.
_fake_programs() {
  cat > "$MM_ROOT/bin/docker" <<'STUB'
#!/bin/bash
RUN="$MM_ROOT/run"; echo "docker $*" | tr '\n' ' ' >> "$MM_ROOT/calls.log"; echo >> "$MM_ROOT/calls.log"
for last in "$@"; do :; done
case "$1" in
  ps) case "$*" in
        *.Status*) echo 'Up 3 hours (healthy)' ;;
        *.Label*)  printf 'matrixmedia-%s-1 %s\n' postgres postgres mm-postgres mm-postgres mm-web mm-web ;;
        *) for f in "$RUN"/*.started; do basename "$f" .started; done ;;
      esac ;;
  inspect) case "$*" in *IPAddress*) echo 172.28.0.5 ;; *) echo "$(cat "$RUN/$last.started") $(cat "$RUN/$last.mount")" ;; esac ;;
  restart) shift
    for n in "$@"; do date -u +%Y-%m-%dT%H:%M:%S.999Z > "$RUN/$n.started"; done
    case "$*" in *mm-postgres*) cp "$MM_ROOT/config/mm-postgres-pg_hba.conf" "$RUN/hba-in-use" ;; esac
    : > "$RUN/restarted"; while [ -e "$RUN/hold" ]; do sleep 0.1; done ;;
  exec) case "$*" in
      *pg_dump*) head -c 600 /dev/urandom ;;
      *"cat /data/"*) echo 'ed25519 a_TEST key' ;;
      *"exec -i"*) cat > /dev/null ;;
      *mm_db_admin_password*) ! grep -qs LOCKOUT "$RUN/hba-in-use" ;;
    esac ;;
  compose) case "$*" in
      *" exec -T "*) cat > /dev/null ;;
      *" config -q"*) : > "$RUN/checking"; while [ -e "$RUN/hold-check" ]; do sleep 0.1; done ;;
    esac ;;
esac
STUB
  cat > "$MM_ROOT/bin/curl" <<'STUB'
#!/bin/bash
out=/dev/null; prev=""
for a in "$@"; do if [ "$prev" = -o ]; then out="$a"; fi; prev="$a"; done
echo '<div id="root"></div>' > "$out"
case "$*" in *recordings*|*/_mm/switch/*|*_synapse/admin*) printf 403 ;; *) printf 200 ;; esac
STUB
  chmod +x "$MM_ROOT"/bin/*
  PATH="$MM_ROOT/bin:$PATH"; export PATH
}

# _start_upgrade [OUT [OPTION]] -- `mmctl upgrade` in the background, in a process group of its own as in
# a terminal, so that a signal reaches the program it waits for too. UPGRADE is the group.
_start_upgrade() {
  local out="${1:-$RUN/upgrade.out}"
  perl -MPOSIX -e 'POSIX::setsid(); $SIG{INT} = "DEFAULT"; exec @ARGV' \
    bash "$DEPLOY_ROOT/mmctl" upgrade ${2:+"$2"} > "$out" 2>&1 3>&- &
  UPGRADE=$!
}
# _until FILE -- wait until FILE exists; a minute at most, for a busy computer.
_until() { local n=0; until [ -e "$1" ]; do n=$((n + 1)); [ "$n" -lt 600 ] || { cat "$RUN/upgrade.out"; return 1; }; sleep 0.1; done; }
_all_there() {
  local f
  for f in config/nginx.conf config/livekit.yaml config/traefik-dynamic.yaml "$HBA" docker-compose.yml; do
    [ -s "$MM_ROOT/$f" ] || { echo "gone or empty: $f"; return 1; }
  done
}

# ── two runs at once ─────────────────────────────────────────────────────────

@test "while an upgrade is at work every other run that would touch its files is refused, and it ends well" {
  _new_release_files; : > "$RUN/hold"
  _start_upgrade; _until "$RUN/restarted"
  # install.sh wants to be root; it must not come as far as needing it.
  printf '#!/bin/bash\n[ "$*" = -u ] && echo 0 || exec /usr/bin/id "$@"\n' > "$MM_ROOT/bin/id"; chmod +x "$MM_ROOT/bin/id"
  before="$(cksum "$MM_ROOT/.env.secrets"; ls -A "$MM_ROOT/backups")"
  local out="" args
  for args in "mmctl upgrade --dry-run" "mmctl upgrade" "mmctl upgrade --to v9.9.9" "mmctl init" \
              "mmctl rotate REDIS_PASSWORD --yes" "mmctl restore" "mmctl backup" "install.sh --no-domain --non-interactive"; do
    # Into a file, and ended after 30 s: a run that goes ahead would wait for `hold` too.
    status=0; perl -e 'alarm 30; exec @ARGV' bash "$DEPLOY_ROOT/"$args > "$RUN/out" 2>&1 3>&- < /dev/null || status=$?
    if [ "$status" -eq 0 ] || ! grep -q "mmctl upgrade (process $UPGRADE," "$RUN/out"; then out="$out[$args: $status $(tail -3 "$RUN/out")]"; fi
  done
  rm "$RUN/hold"; rc=0; wait "$UPGRADE" || rc=$?
  _all_there
  [ -z "$out" ] || { echo "$out"; false; }
  [ "$(cksum "$MM_ROOT/.env.secrets"; ls -A "$MM_ROOT/backups")" = "$before" ]
  [ "$rc" -eq 0 ] || { cat "$RUN/upgrade.out"; false; }
  grep -q '# v2' "$MM_ROOT/config/nginx.conf"
  # and with that run gone the next one goes ahead
  run bash "$DEPLOY_ROOT/mmctl" upgrade --dry-run
  [ "$status" -eq 0 ] || { echo "$output"; false; }
}

@test "a program that the run with the lock starts goes ahead, one that somebody else starts does not" {
  child='source "$0/lib/common.sh"; lock_server install.sh; echo went-ahead'
  run _lib "lock_server 'mmctl upgrade --to'; bash -c '$child' '$DEPLOY_ROOT'; env -u MM_LOCK_HELD bash -c '$child' '$DEPLOY_ROOT' 9>&-"
  [ "$(grep -c '^went-ahead$' <<<"$output")" -eq 1 ] || { echo "$output"; false; }
  [[ "$output" == *"another run"*"mmctl upgrade --to (process "* ]] || { echo "$output"; false; }
}

@test "the nightly job beside another run leaves one line in the system log and no part of a backup" {
  printf '#!/bin/bash\nexit 1\n' > "$MM_ROOT/bin/crontab"; printf '#!/bin/bash\ncat >> "$MM_ROOT/run/syslog"\n' > "$MM_ROOT/bin/logger"
  chmod +x "$MM_ROOT"/bin/*; mkdir "$RUN/cron.d"; export MM_CRON_DIR="$RUN/cron.d" MM_CRON_OTHER="$RUN/crontab"
  _beside() { _lib "lock_server 'mmctl upgrade'; env -u MM_LOCK_HELD sh -c '$1' 9>&-"; }
  # Switching the job on touches no configuration file: that one need not wait.
  run _beside "bash $DEPLOY_ROOT/mmctl backup --nightly on"
  [ "$status" -eq 0 ] || { echo "$output"; false; }
  local job; job="$(sed -n "s|^17 3 .* root /usr/local/bin/mmctl |bash $DEPLOY_ROOT/mmctl |p" "$MM_CRON_DIR/matrixmedia-backup")"
  _beside "$job"
  [ "$(grep -c . "$RUN/syslog")" -eq 1 ] || { cat "$RUN/syslog"; false; }
  grep -q 'another run.*mmctl upgrade (process ' "$RUN/syslog"
  [ ! -e "$MM_ROOT/backups" ]
  sh -c "$job"
  [ "$(ls -A "$MM_ROOT/backups" | grep -c .)" -eq 3 ] || { cat "$RUN/syslog"; false; }
}

@test "what the copy command of a backup leaves running does not keep the next run out" {
  cat > "$MM_ROOT/bin/copy" <<'STUB'
#!/bin/sh
echo "${MM_LOCK_HELD:-none}" > "$MM_ROOT/run/copy-has"
sleep 300 > /dev/null 2>&1 3>&- &
echo $! > "$MM_ROOT/run/left-running"
STUB
  chmod +x "$MM_ROOT/bin/copy"
  MM_BACKUP_COPY_CMD="$MM_ROOT/bin/copy" run bash "$DEPLOY_ROOT/mmctl" backup
  [ "$status" -eq 0 ] || { echo "$output"; false; }
  kill -0 "$(cat "$RUN/left-running")"
  [ "$(cat "$RUN/copy-has")" = none ]        # or an mmctl it starts later would go beside any other run
  run bash "$DEPLOY_ROOT/mmctl" backup
  [ "$status" -eq 0 ] || { echo "$output"; false; }
}

@test "a run removes what a killed dry run left, and not the folder of one that is at work" {
  _new_release_files; : > "$RUN/hold-check"
  _start_upgrade "" --dry-run; _until "$RUN/checking"
  local at_work="$UPGRADE" its killed rc=0
  its="$(echo "$MM_ROOT"/.dry-run.*)"; [ -s "$its/env/.env.secrets" ]
  rm "$RUN/checking"; _start_upgrade "$RUN/second.out" --dry-run; _until "$RUN/checking"
  kill -9 -- "-$UPGRADE"; wait "$UPGRADE" || true; UPGRADE="$at_work"
  killed="$(ls -d "$MM_ROOT"/.dry-run.* | grep -vxF "$its")"; [ -s "$killed/env/.env.secrets" ]
  run bash "$DEPLOY_ROOT/mmctl" backup
  [ "$status" -eq 0 ] || { echo "$output"; false; }
  [ ! -e "$killed" ]
  [ -s "$its/env/.env.secrets" ]
  rm "$RUN/hold-check"; wait "$at_work" || rc=$?
  [ "$rc" -eq 0 ] || { cat "$RUN/upgrade.out"; false; }
  grep -q 'dry run: nothing was changed' "$RUN/upgrade.out"
  [ -z "$(find "$MM_ROOT" -maxdepth 1 -name '.dry-run*')" ]
}

# ── a run that is stopped half-way ───────────────────────────────────────────
# The new pg_hba.conf keeps mm-core out. The upgrade has written it, has restarted mm-postgres
# with it, and waits up to a minute for a login that never comes: the time when somebody presses
# Ctrl-C or the connection drops.

_upgrade_waits_for_logins() {
  rm -f "$RUN/restarted"; _start_upgrade; _until "$RUN/restarted"; sleep 0.5
  grep -q LOCKOUT "$RUN/hba-in-use" && grep -q LOCKOUT "$MM_ROOT/$HBA"      # else this tests nothing
}
_as_before() {
  local f
  for f in config/nginx.conf config/livekit.yaml "$HBA" docker-compose.yml; do
    cmp "$RUN/before/${f#config/}" "$MM_ROOT/$f" || return 1
  done
}

@test "an upgrade that is interrupted puts the old files back, and mm-postgres runs with them" {
  _new_release_files LOCKOUT
  local sig rc
  for sig in INT HUP TERM; do
    _upgrade_waits_for_logins
    kill "-$sig" -- "-$UPGRADE"; rc=0; wait "$UPGRADE" || rc=$?
    [ "$rc" -ne 0 ]
    _as_before || { echo "after $sig"; cat "$RUN/upgrade.out"; false; }
    cmp "$RUN/before/${HBA#config/}" "$RUN/hba-in-use" || { echo "after $sig mm-postgres runs with the new file"; false; }
    [ ! -e "$MM_ROOT/.new-config" ] || { echo "after $sig files with secrets are left"; false; }
    grep -q 'interrupted' "$RUN/upgrade.out" || { cat "$RUN/upgrade.out"; false; }
  done
  ! grep -q ' up -d' "$LOG" || false
}

@test "an upgrade whose output nobody reads any more still puts the old files back" {
  _new_release_files LOCKOUT
  mkfifo "$RUN/pipe"; cat "$RUN/pipe" > "$RUN/upgrade.out" 3>&- & local reader=$!
  _start_upgrade "$RUN/pipe"; _until "$RUN/restarted"; sleep 0.5
  kill "$reader"; wait "$reader" || true
  kill -HUP -- "-$UPGRADE"; wait "$UPGRADE" || true
  _as_before
  cmp "$RUN/before/${HBA#config/}" "$RUN/hba-in-use"
}

@test "after an upgrade that was killed the next one puts the old files back before its backup" {
  _new_release_files LOCKOUT
  _upgrade_waits_for_logins
  kill -9 -- "-$UPGRADE"; wait "$UPGRADE" || true
  rm -rf "$MM_ROOT/backups"; : > "$LOG"
  # A dry run says so, and leaves the repair to the upgrade.
  run bash "$DEPLOY_ROOT/mmctl" upgrade --dry-run
  [[ "$output" == *"cut off"* ]] || { echo "$output"; false; }
  grep -q LOCKOUT "$MM_ROOT/$HBA"

  MM_DB_WAIT=2 run bash "$DEPLOY_ROOT/mmctl" upgrade          # the template still keeps mm-core out
  [ "$status" -ne 0 ]
  [[ "$output" == *"cut off"*"rollback point"*"did not take logins"* ]] || { echo "$output"; false; }
  _as_before
  cmp "$RUN/before/${HBA#config/}" "$RUN/hba-in-use"
  tar xzOf "$MM_ROOT"/backups/config-*.tar.gz "$HBA" | cmp - "$RUN/before/${HBA#config/}"
  [ "$(grep -n '^docker restart' "$LOG" | head -1 | cut -d: -f1)" -lt "$(grep -n 'pg_dump' "$LOG" | head -1 | cut -d: -f1)" ]
  [ ! -e "$MM_ROOT/.new-config" ]
}

@test "after an upgrade that was killed a backup holds the old files, and puts them back first" {
  _new_release_files LOCKOUT
  _upgrade_waits_for_logins
  kill -9 -- "-$UPGRADE"; wait "$UPGRADE" || true
  rm -rf "$MM_ROOT/backups"; : > "$LOG"
  run bash "$DEPLOY_ROOT/mmctl" backup
  [ "$status" -eq 0 ] || { echo "$output"; false; }
  tar xzOf "$MM_ROOT"/backups/config-*.tar.gz "$HBA" | cmp - "$RUN/before/${HBA#config/}"
  [[ "$output" == *"cut off"*"config backup"* ]] || { echo "$output"; false; }
  _as_before
  cmp "$RUN/before/${HBA#config/}" "$RUN/hba-in-use"
  [ "$(grep -n '^docker restart' "$LOG" | head -1 | cut -d: -f1)" -lt "$(grep -n 'pg_dump' "$LOG" | head -1 | cut -d: -f1)" ]
  [ ! -e "$MM_ROOT/.new-config" ]
}

@test "after an upgrade that was killed install.sh puts the old files back too, before it does anything else" {
  _new_release_files LOCKOUT
  _upgrade_waits_for_logins
  kill -9 -- "-$UPGRADE"; wait "$UPGRADE" || true
  # It stops soon after, for want of real root rights.
  printf '#!/bin/bash\n[ "$*" = -u ] && echo 0 || exec /usr/bin/id "$@"\n' > "$MM_ROOT/bin/id"
  printf '#!/bin/bash\nexit 1\n' > "$MM_ROOT/bin/install"; chmod +x "$MM_ROOT/bin/id" "$MM_ROOT/bin/install"
  run bash "$DEPLOY_ROOT/install.sh" --no-domain --non-interactive < /dev/null
  [ "$status" -ne 0 ]
  _as_before || { echo "$output"; false; }
  cmp "$RUN/before/${HBA#config/}" "$RUN/hba-in-use"
}

@test "a file somebody repaired by hand after the killed upgrade is not taken back" {
  _new_release_files LOCKOUT
  _upgrade_waits_for_logins
  kill -9 -- "-$UPGRADE"; wait "$UPGRADE" || true
  sed -i.bak 's/^# v2 LOCKOUT$/# repaired by hand/' "$MM_ROOT/$HBA"
  run bash "$DEPLOY_ROOT/mmctl" upgrade
  [ "$status" -eq 0 ] || { echo "$output"; false; }
  grep -q '^# repaired by hand$' "$MM_ROOT/$HBA"
  [[ "$output" == *"$MM_ROOT/$HBA was changed"* ]] || { echo "$output"; false; }
}

# ── what a run reads from .env ───────────────────────────────────────────────
# docker compose reads .env itself, mmctl lets bash read it. bash stops at a line it cannot
# parse, or gives a setting another value, and every setting it has not seen gets a default.

@test "a setting in .env reaches the file that uses it" {
  echo 'MM_VPN_CIDR=10.8.0.0/24' >> "$MM_ROOT/.env"
  run bash "$DEPLOY_ROOT/mmctl" upgrade
  [ "$status" -eq 0 ] || { echo "$output"; false; }
  [ "$(cat "$MM_ROOT/config/traefik-dynamic.yaml")" = 'from: 10.8.0.0/24 # v1' ]
}

@test "a line in .env that bash and docker compose read differently stops every run that needs the settings, by its number" {
  echo 'MM_VPN_CIDR=10.8.0.0/24' >> "$MM_ROOT/.env"
  run bash "$DEPLOY_ROOT/mmctl" upgrade
  [ "$status" -eq 0 ]
  cp "$MM_ROOT/.env" "$RUN/env"; rm -rf "$MM_ROOT/backups"
  local line cmd secrets; secrets="$(cksum "$MM_ROOT/.env.secrets")"
  for line in 'MM_FROM=Zyx <noreply@example.com>' "MM_NAME=Zyx's server" 'MM_NAME=Zyx server' 'MM_URL=https://zyx.example/?a=1&b=2'; do
    awk -v l="$line" 'NR == 3 { print l } { print }' "$RUN/env" > "$MM_ROOT/.env"
    for cmd in "upgrade" "upgrade --dry-run" "init" "rotate REDIS_PASSWORD --yes"; do
      run bash "$DEPLOY_ROOT/mmctl" $cmd
      [ "$status" -ne 0 ] || { echo "$cmd went ahead with: $line"; false; }
      [[ "$output" == *"$MM_ROOT/.env, line 3"* ]] || { echo "$cmd: $output"; false; }
      [[ "$output" != *[Zz]yx* ]] || { echo "$cmd shows the line: $output"; false; }
    done
  done
  [ "$(cat "$MM_ROOT/config/traefik-dynamic.yaml")" = 'from: 10.8.0.0/24 # v1' ]
  [ "$(cksum "$MM_ROOT/.env.secrets")" = "$secrets" ]
  [ ! -e "$MM_ROOT/backups" ]
  # in quotes both read it alike
  awk 'NR == 3 { print "MM_FROM='"'Zyx <noreply@example.com>'"'" } { print }' "$RUN/env" > "$MM_ROOT/.env"
  run bash "$DEPLOY_ROOT/mmctl" upgrade
  [ "$status" -eq 0 ] || { echo "$output"; false; }
  [ "$(cat "$MM_ROOT/config/traefik-dynamic.yaml")" = 'from: 10.8.0.0/24 # v1' ]
}

@test "every line that is accepted has the value it shows, and the files mmctl itself writes are accepted" {
  source "$DEPLOY_ROOT/lib/common.sh"; source "$DEPLOY_ROOT/lib/render.sh"
  assert_env_readable            # what generate_secrets wrote
  cp "$DEPLOY_ROOT/.env.example" "$MM_ROOT/.env"; cp "$DEPLOY_ROOT/versions.env" "$MM_ROOT/versions.env"
  assert_env_readable
  # LINE|VALUE
  local pair n=0
  while IFS='|' read -r line value; do
    printf '%s\n' "$line" > "$MM_ROOT/.env"
    ( assert_env_readable ) || { echo "refused: $line"; false; }
    [ "$(unset A; . "$MM_ROOT/.env"; printf %s "$A")" = "$value" ] || { echo "another value: $line"; false; }
    n=$((n + 1))
  done <<'LINES'
A=|
A=a@b.example,c:d/e+f=g%h#i~j*k?l[m]{n}!|a@b.example,c:d/e+f=g%h#i~j*k?l[m]{n}!
A=x # note|x
A=x  |x
  export A=x|x
A=https://x.example:8443/~b/c:d~|https://x.example:8443/~b/c:d~
A='a <b> "c" $d `e` \f & #g'|a <b> "c" $d `e` \f & #g
A="it's <b> & c" # note|it's <b> & c
LINES
  [ "$n" -eq 8 ]
  while IFS= read -r line; do
    printf '# one\n\n%s\n' "$line" > "$MM_ROOT/.env"
    run assert_env_readable
    [ "$status" -ne 0 ] || { echo "accepted: $line"; false; }
    [[ "$output" == *"line 3"* ]] || { echo "$line: $output"; false; }
  done <<'LINES'
A=~/x
A=/a:~/x
A= x
A =x
A
A=#x
A=a;b
A=a|b
A=$(b)
A=`b`
A=a\b
A="a\b"
A='a'b
A="a
A='a
LINES
  printf 'B=1\nA=x\r\n' > "$MM_ROOT/.env"
  run assert_env_readable
  [ "$status" -ne 0 ]
}
