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
  rm -f "$RUN/hold"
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
# does not return. curl: every probe of the self-test gets the answer it wants.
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
  compose) case "$*" in *" exec -T "*) cat > /dev/null ;; esac ;;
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

# _start_upgrade -- `mmctl upgrade` in the background, in a process group of its own as in a
# terminal, so that a signal reaches the program it waits for too. UPGRADE is the group.
_start_upgrade() {
  perl -MPOSIX -e 'POSIX::setsid(); $SIG{INT} = "DEFAULT"; exec @ARGV' \
    bash "$DEPLOY_ROOT/mmctl" upgrade > "$RUN/upgrade.out" 2>&1 3>&- &
  UPGRADE=$!
}
# _until FILE -- wait until FILE exists; 20 s at most.
_until() { local n=0; until [ -e "$1" ]; do n=$((n + 1)); [ "$n" -lt 200 ] || { cat "$RUN/upgrade.out"; return 1; }; sleep 0.1; done; }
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
  before="$(cksum "$MM_ROOT/.env.secrets")"
  local out="" args
  for args in "mmctl upgrade --dry-run" "mmctl upgrade" "mmctl upgrade --to v9.9.9" "mmctl init" \
              "mmctl rotate REDIS_PASSWORD --yes" "mmctl restore" "install.sh --no-domain --non-interactive"; do
    # Into a file, and ended after 10 s: a run that goes ahead would wait for `hold` too.
    status=0; perl -e 'alarm 10; exec @ARGV' bash "$DEPLOY_ROOT/"$args > "$RUN/out" 2>&1 3>&- < /dev/null || status=$?
    if [ "$status" -eq 0 ] || ! grep -q "mmctl upgrade (process $UPGRADE," "$RUN/out"; then out="$out[$args: $status $(tail -3 "$RUN/out")]"; fi
  done
  rm "$RUN/hold"; rc=0; wait "$UPGRADE" || rc=$?
  _all_there
  [ -z "$out" ] || { echo "$out"; false; }
  [ "$(cksum "$MM_ROOT/.env.secrets")" = "$before" ]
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
