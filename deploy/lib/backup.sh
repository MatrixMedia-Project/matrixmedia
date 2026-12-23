# shellcheck shell=bash
: "${MM_ROOT:=/opt/mm}"

# The two Postgres clusters do NOT share a superuser.
#
#   postgres      (Synapse)   POSTGRES_USER: synapse    <- NOT "postgres"
#   mm-postgres   (app)       POSTGRES_USER: postgres
#
# backup and restore used `-U postgres` for BOTH. Against the Synapse cluster that role
# does not exist, so pg_dumpall failed with `FATAL: role "postgres" does not exist` — which
# means the SYNAPSE DATABASE — every message, every account — HAS NEVER BEEN BACKED UP, and
# `mmctl restore` could never have restored it. These two facts are kept together, here, so
# that the next person cannot get them apart.
# Each cluster: container | superuser | the database that actually holds the data | its owner.
#
#   synapse cluster   postgres      superuser synapse    db synapse      owner synapse
#   app cluster       mm-postgres   superuser postgres   db matrixmedia  owner mm_admin
#
# (`matrixmedia` is created by mm-postgres-init.tmpl.sql; the app cluster's POSTGRES_DB is
# just the default `postgres` maintenance database and holds nothing.)
# shellcheck disable=SC2034  # consumed by lifecycle.sh (restore), which shellcheck lints separately
MM_PG_SYNAPSE_CONTAINER="matrixmedia-postgres-1"
MM_PG_SYNAPSE_SUPERUSER="synapse"
MM_PG_SYNAPSE_DB="synapse"
MM_PG_SYNAPSE_OWNER="synapse"

MM_PG_APP_CONTAINER="matrixmedia-mm-postgres-1"
MM_PG_APP_SUPERUSER="postgres"
MM_PG_APP_DB="matrixmedia"
MM_PG_APP_OWNER="mm_admin"

MM_SYNAPSE_CONTAINER="matrixmedia-synapse-1"
# The volumes `mmctl backup --media` archives (compose project "matrixmedia").
# mm-data holds what mm-core stores itself, such as the pictures of support tiers.
MM_MEDIA_VOLUMES="synapse-data recordings-data mm-data"
# The folders under $MM_ROOT it archives too, as name-in-the-archive:folder. An install from
# before ads does not have them.
MM_MEDIA_DIRS="ad-media:ad-media web-ads:web/ads"

# backup's exit code when the backup itself is good but the copy to the second location
# failed. Such a backup is still a way back, so an upgrade does not stop for it.
MM_BACKUP_COPY_FAILED=3

# Lies in backups/ from the moment a restore starts to replace the databases until both are
# in place. A backup taken in between would hold a half-filled database and be the newest one.
MM_RESTORE_MARK=".restore-unfinished"

# The file names backup() writes. Retention deletes only these; anything else an operator
# keeps in backups/ is left alone.
MM_BACKUP_PATTERNS="config-*.tar.gz pg-app-*.sql.gz pg-synapse-*.sql.gz media-*.tar"

# _backup_dir -- create backups/ as 0700, and tighten backups an older release wrote 0644.
#
# Every backup holds .env.secrets (and the config tarball the signing key): it is as
# sensitive as the secrets themselves. $MM_ROOT is 0700 too; this does not lean on that.
_backup_dir() {
  local d="$MM_ROOT/backups" p
  if ! { mkdir -p "$d" && chmod 700 "$d"; }; then warn "cannot create $d"; return 1; fi
  # Stage dirs (they hold a copy of the signing key) that a backup killed mid-tar left
  # behind. An hour old: a backup running right now keeps its own.
  find "$d" -maxdepth 1 -type d -name '.stage.*' -mmin +60 -exec rm -rf {} + 2>/dev/null || true
  for p in $MM_BACKUP_PATTERNS; do
    find "$d" -maxdepth 1 -type f -name "$p" ! -perm 600 -exec chmod 600 {} + 2>/dev/null || true
  done
}

# _backup_setting KEY DEFAULT -- KEY from the environment, else from $MM_ROOT/.env, else DEFAULT.
_backup_setting() {
  local v="${!1:-}"
  [ -n "$v" ] || v="$(_env_value "$1" | sed -E "s/^([\"'])(.*)\1\$/\2/")"
  printf '%s\n' "${v:-$2}"
}

# _env_value KEY -- KEY's value in $MM_ROOT/.env, or empty.
_env_value() { sed -n "s/^$1=//p" "$MM_ROOT/.env" 2>/dev/null | head -1; }

# _signing_key_to OUT -- copy Synapse's signing key out of its volume into OUT (0600).
#
# The key is the server's federation identity and lives in the synapse-data volume, which
# the config + database backup did not cover: a server rebuilt from its backups came back
# under a new key. It is read through the running container, not the volume's host path,
# which depends on Docker's data-root. Unreadable (Synapse down) warns and returns 1: the
# key never changes in an upgrade, so the backup is still a rollback, just not a complete
# disaster-recovery copy.
_signing_key_to() {
  local out="$1" domain
  domain="$(_env_value MM_DOMAIN)"
  if [ -n "$domain" ] \
     && ( umask 077; docker exec "$MM_SYNAPSE_CONTAINER" cat "/data/$domain.signing.key" > "$out" ) 2>/dev/null \
     && [ -s "$out" ]; then
    return 0
  fi
  warn "could not read Synapse's signing key (/data/${domain:-<domain>}.signing.key in $MM_SYNAPSE_CONTAINER): this backup does not hold the server's federation identity. Is synapse running? (mmctl status)"
  return 1
}

# backup_configs TS -- tar the config dir, env files, image pins, compose file and templates
# (those that exist), plus Synapse's signing key, into one 0600 tarball.
#
# versions.env and docker-compose.yml are in it because a release upgrade replaces them:
# restoring the old config and databases under the NEW pins would start the new images on
# the old database, and they would migrate it forward again. The templates are in it for the
# same reason: the next `mmctl upgrade` makes the configuration from them. The
# docker-compose.yml.mm-* files hold what an operator wrote; those of the other files are in
# config.
#
# -h: of a link the file it leads to, or a restore would bring nothing back. A link that leads
# nowhere is left out, GNU tar would fail over it.
backup_configs() {
  local ts="$1"
  _backup_dir || return 1
  local items=() key=() dead=() f out="$MM_ROOT/backups/config-$ts.tar.gz" stage
  for f in config .env .env.secrets versions.env docker-compose.yml templates docker-compose.tmpl.yml; do [ -e "$MM_ROOT/$f" ] && items+=("$f"); done
  for f in "$MM_ROOT"/docker-compose.yml.mm-*; do [ -f "$f" ] && items+=("${f##*/}"); done
  while IFS= read -r f; do dead+=(--exclude "$f"); done < <(cd "$MM_ROOT" && find -L "${items[@]}" -type l 2>/dev/null)
  stage="$(mktemp -d "$MM_ROOT/backups/.stage.XXXXXX")" || { warn "config backup FAILED (no temp dir)"; return 1; }
  if _signing_key_to "$stage/synapse.signing.key"; then key=(-C "$stage" synapse.signing.key); fi

  # Check tar. This used to be a bare `tar czf ...` followed by `log ...`, and because the
  # function is invoked as `backup_configs || rc=1` (which disables errexit inside it), a
  # failing tar fell through to `log`, whose exit 0 became the return value. On a full disk
  # that leaves a TRUNCATED tarball with a current mtime — which every freshness check then
  # trusts as a rollback point.
  # ${key[@]+...}: an empty array is "unbound" under set -u on bash < 4.4 (macOS bash 3.2).
  if ! ( umask 077; tar czhf "$out" ${dead[@]+"${dead[@]}"} -C "$MM_ROOT" "${items[@]}" ${key[@]+"${key[@]}"} ); then
    rm -rf "$stage"
    rm -f "$out"        # leave no partial file for a freshness check to believe in
    warn "config backup FAILED (tar)"
    return 1
  fi
  rm -rf "$stage"
  log "config backup: $out"
}

# dump_one CONTAINER SUPERUSER DB OUT -- pg_dump one DATABASE into OUT.gz. Non-zero on ANY failure.
#
# pg_dump of a single database, NOT pg_dumpall of the cluster. pg_dumpall dumps roles and
# every database, and a `pg_dumpall --clean` stream cannot restore itself: its DROP DATABASE
# cannot drop the database psql is connected to, and its DROP ROLE cannot drop the role psql
# is connected as. Restoring one database into a freshly-created empty one has neither
# problem. Roles are created by the installer, not by the backup.
#
# The old code also piped through `|| warn`, which never fired: a pipeline reports the LAST
# command's status — gzip's — and gzip succeeds compressing nothing. So a failed dump left a
# ~20-byte gz that EXISTS and is FRESH, and every "do we have a backup?" check believed it.
dump_one() {
  local container="$1" superuser="$2" db="$3" out="$4" sz
  # Subshell so pipefail does not leak into the caller's shell options.
  if ! ( set -o pipefail; umask 077
         docker exec "$container" pg_dump -U "$superuser" -d "$db" | gzip > "$out" ); then
    rm -f "$out"          # leave no phantom that a freshness check would trust
    warn "pg_dump FAILED for $db on $container (superuser: $superuser)"
    return 1
  fi
  sz="$(wc -c < "$out" | tr -d ' ')"
  # gzip of an empty stream is ~20 bytes. A real dump carries DDL even for an empty database.
  if [ "${sz:-0}" -lt 200 ]; then
    rm -f "$out"
    warn "pg_dump for $db produced only ${sz} bytes — that is not a backup"
    return 1
  fi
}

# backup_db TS -- dump both databases. Non-zero if EITHER fails.
backup_db() {
  # `local ts rc=0`, NOT `local ts; ts=... rc=0`. In the latter only `ts` is local, so
  # bash's dynamic scoping writes `rc` straight into the CALLER's `rc` — resetting to 0 a
  # failure the caller had already recorded. That is exactly how a failed config backup
  # turned into a successful `backup()`.
  local ts="$1" rc=0
  _backup_dir || return 1
  dump_one "$MM_PG_SYNAPSE_CONTAINER" "$MM_PG_SYNAPSE_SUPERUSER" "$MM_PG_SYNAPSE_DB" \
           "$MM_ROOT/backups/pg-synapse-$ts.sql.gz" || rc=1
  dump_one "$MM_PG_APP_CONTAINER" "$MM_PG_APP_SUPERUSER" "$MM_PG_APP_DB" \
           "$MM_ROOT/backups/pg-app-$ts.sql.gz" || rc=1
  return "$rc"
}

# backup_media TS -- archive the media volumes and the ad folders (opt-in: --media).
#
# Uploaded media and recordings can be far larger than everything else together, so a plain
# backup leaves them out. A throwaway container mounts everything read-only and streams a
# tar out; the image is the pinned Postgres one, which every install has already pulled.
# Plain tar, not gzip: the files are already compressed video and images.
backup_media() {
  local ts="$1" out img v d mounts=() names=() need free
  _backup_dir || return 1
  out="$MM_ROOT/backups/media-$ts.tar"
  img="$(sed -n 's/^POSTGRES_IMAGE=//p' "$MM_ROOT/versions.env" 2>/dev/null | head -1)"
  for v in $MM_MEDIA_VOLUMES; do
    mounts+=(-v "matrixmedia_$v:/backup/$v:ro"); names+=("$v")
  done
  # Only folders that exist: docker would create a missing one, owned by root.
  for d in $MM_MEDIA_DIRS; do
    [ -d "$MM_ROOT/${d#*:}" ] || continue
    mounts+=(-v "$MM_ROOT/${d#*:}:/backup/${d%%:*}:ro"); names+=("${d%%:*}")
  done
  # The databases share this disk, and a full disk stops them. 1 GB stays free. Only the
  # total counts, not du's exit code: a file deleted while it runs is not an error here.
  need="$(docker run --rm --entrypoint du "${mounts[@]}" "${img:-postgres:18-alpine}" \
            -skc /backup 2>/dev/null | awk 'END{print $1}' || true)"
  free="$(df -Pk "$MM_ROOT/backups" | awk 'NR==2{print $4}')"
  case "$need" in ''|*[!0-9]*) warn "media backup FAILED: could not measure the media files"; return 1 ;; esac
  if [ "$free" -lt $(( need + 1048576 )) ]; then
    warn "media backup FAILED: not enough free disk. The media files take $(( need / 1024 )) MB, $(( free / 1024 )) MB are free, and 1024 MB must stay free. Nothing was written."
    return 1
  fi
  if ! ( set -o pipefail; umask 077
         docker run --rm --entrypoint tar "${mounts[@]}" "${img:-postgres:18-alpine}" \
           cf - -C /backup "${names[@]}" > "$out" ); then
    rm -f "$out"
    warn "media backup FAILED (${names[*]})"
    return 1
  fi
  log "media backup: $out ($(du -h "$out" | cut -f1))"
}

# backup_keep_days -- how many days of backups to keep: MM_BACKUP_KEEP_DAYS from the
# environment, else from $MM_ROOT/.env, else 14. 0 keeps every backup.
backup_keep_days() { _backup_setting MM_BACKUP_KEEP_DAYS 14; }

# backup_keep_media -- how many media archives to keep: MM_BACKUP_KEEP_MEDIA, else 2.
# 0 keeps every one, and so does MM_BACKUP_KEEP_DAYS=0 ("keep every backup").
backup_keep_media() {
  if [ "$(backup_keep_days)" = 0 ]; then _backup_setting MM_BACKUP_KEEP_MEDIA 0
  else _backup_setting MM_BACKUP_KEEP_MEDIA 2; fi
}

# prune_media COUNT -- delete all but the newest COUNT media archives. The time stamp in the
# name sorts by age. Run only after a new archive is complete.
prune_media() {
  local keep="$1" f n=0
  case "$keep" in ''|*[!0-9]*)
    warn "MM_BACKUP_KEEP_MEDIA=$keep is not a whole number; no media backup was deleted"
    return 0 ;;
  esac
  [ "$keep" -gt 0 ] || return 0
  while IFS= read -r f; do
    rm -f "$f" && n=$(( n + 1 ))
  done < <(find "$MM_ROOT/backups" -maxdepth 1 -type f -name 'media-*.tar' | sort -r | tail -n +$(( keep + 1 )))
  if [ "$n" -gt 0 ]; then log "deleted $n older media backup(s), kept the newest $keep (MM_BACKUP_KEEP_MEDIA)"; fi
}

# copy_cmd_valid PATH -- 0 when PATH is the full path of a program. Nothing else is allowed:
# .env is also read by the shell, where a value with spaces would run its second word.
copy_cmd_valid() {
  case "$1" in ''|[!/]*|*[!A-Za-z0-9._/+-]*) return 1 ;; esac
  [ -f "$1" ] && [ -x "$1" ]
}

# backup_copy TS -- hand the files of backup TS to MM_BACKUP_COPY_CMD, if it is set.
backup_copy() {
  local cmd f files=()
  cmd="$(_backup_setting MM_BACKUP_COPY_CMD '')"
  [ -n "$cmd" ] || return 0
  if ! copy_cmd_valid "$cmd"; then
    warn "MM_BACKUP_COPY_CMD=$cmd is not the full path of a program: the backup was NOT copied to the second location"
    return 1
  fi
  for f in "$MM_ROOT/backups"/*-"$1".*; do [ -f "$f" ] && files+=("$f"); done
  # 9>&-: what it leaves running (an ssh master, say) must not hold the lock (lib/common.sh), nor
  # say that it does to an mmctl it starts later.
  if ! env -u MM_LOCK_HELD "$cmd" "${files[@]}" </dev/null 9>&-; then
    warn "MM_BACKUP_COPY_CMD ($cmd) failed: the backup is in $MM_ROOT/backups, but NOT at the second location"
    return 1
  fi
  log "backup copied by $cmd (${#files[@]} files)"
}

# prune_backups DAYS [KEEP_TS] -- delete backup files older than DAYS days (by mtime).
# Only names backup() writes are considered, and never the files of KEEP_TS. Media archives
# are not deleted by age: the nightly job takes none, so age would remove the only copy.
# Anything but a whole number deletes nothing: retention must never guess.
prune_backups() {
  local days="$1" keep="${2:-}" f p n=0 named=()
  case "$days" in ''|*[!0-9]*)
    warn "MM_BACKUP_KEEP_DAYS=$days is not a whole number of days; no backup was deleted"
    return 0 ;;
  esac
  [ "$days" -gt 0 ] || return 0
  for p in $MM_BACKUP_PATTERNS; do
    case "$p" in media-*) ;; *) named+=(-o -name "$p") ;; esac
  done
  while IFS= read -r f; do
    if [ -n "$keep" ]; then case "$f" in *"-$keep."*) continue ;; esac; fi
    rm -f "$f" && n=$(( n + 1 ))
  done < <(find "$MM_ROOT/backups" -maxdepth 1 -type f \( "${named[@]:1}" \) -mmin +$(( days * 1440 )) 2>/dev/null)
  if [ "$n" -gt 0 ]; then log "deleted $n backup file(s) older than $days days (MM_BACKUP_KEEP_DAYS)"; fi
}

# backup [--media] -- config + both databases (+ the media files with --media), under ONE
# timestamp. Non-zero if ANY part failed. Only a fully successful backup prunes old ones:
# a failing backup must not also delete the last good ones. Then MM_BACKUP_COPY_CMD gets the
# new files; when only that fails, the exit code is $MM_BACKUP_COPY_FAILED.
#
# The timestamp is taken once and passed down. It used to be generated independently inside
# backup_configs and backup_db, so a tar that happened to cross a second boundary — routine
# — left the DB dumps under a different suffix than the config tarball. Everything
# downstream (upgrade's rollback check, restore's pairing) finds the dumps BY the config
# tarball's timestamp, and would simply not find them.
#
# The return value is load-bearing: `mmctl upgrade` refuses to proceed when it is non-zero,
# because the backup IS the rollback (the DB rolls forward only).
# shellcheck disable=SC2120  # mmctl passes --media; shellcheck cannot see through its `source`
backup() {
  local rc=0 ts media=0 a
  for a in "$@"; do
    case "$a" in
      --media) media=1 ;;
      --nightly) shift; nightly_job "${1:-}"; return ;;
      *) die "unknown option $a (usage: mmctl backup [--media] | --nightly on|off)" ;;
    esac
  done
  if [ -e "$MM_ROOT/backups/$MM_RESTORE_MARK" ]; then
    warn "a restore has not finished, so a database may be incomplete: no backup was taken. Run the restore again (mmctl restore). If the databases are good, delete $MM_ROOT/backups/$MM_RESTORE_MARK."
    return 1
  fi
  ts="$(date -u +%Y%m%d-%H%M%S)"
  backup_configs "$ts" || rc=1
  backup_db "$ts"      || rc=1
  if [ "$media" -eq 1 ]; then backup_media "$ts" || rc=1; fi
  [ "$rc" -eq 0 ] || return "$rc"
  prune_backups "$(backup_keep_days)" "$ts"
  if [ "$media" -eq 1 ]; then prune_media "$(backup_keep_media)"; fi
  backup_copy "$ts" || return "$MM_BACKUP_COPY_FAILED"
}

# backup_or_copy_failed -- backup, for a caller that needs a way back on THIS disk: a failed
# copy to the second location is reported, but counts as success.
backup_or_copy_failed() {
  local rc=0
  backup || rc=$?
  if [ "$rc" -eq "$MM_BACKUP_COPY_FAILED" ]; then
    warn "going on without the copy at the second location: the backup on this server is complete"
    return 0
  fi
  return "$rc"
}

# ── the nightly job ──────────────────────────────────────────────────────────

: "${MM_CRON_DIR:=/etc/cron.d}"
: "${MM_CRON_OTHER:=/etc/crontab /etc/cron.daily}"   # other places an operator may have put one
MM_CRON_MARK="# Written by MatrixMedia. Switch it off with: mmctl backup --nightly off"

# backup_job_present -- print where a job that runs `mmctl backup` is; non-zero when none is.
backup_job_present() {
  local f
  # shellcheck disable=SC2086  # MM_CRON_OTHER is a list
  f="$(grep -rlsE '^[^#]*mmctl["'\'']? backup' "$MM_CRON_DIR" $MM_CRON_OTHER | head -1 || true)"
  if [ -z "$f" ] && grep -qE '^[^#]*mmctl["'\'']? backup' <<<"$(crontab -l 2>/dev/null)"; then f="root's crontab"; fi
  [ -n "$f" ] && printf '%s\n' "$f"
}

# nightly_job on|off -- write or remove the job. `on` never adds a second one.
nightly_job() {
  local f="$MM_CRON_DIR/matrixmedia-backup" have
  case "${1:-}" in
    on)
      if have="$(backup_job_present)"; then log "nightly backup: already set up in $have"; return 0; fi
      [ -d "$MM_CRON_DIR" ] || { warn "nightly backup: $MM_CRON_DIR does not exist. Install cron, then run: mmctl backup --nightly on"; return 1; }
      # cron gives a job almost no PATH; logger puts the output into the system log.
      ( umask 022; cat > "$f" <<EOF
$MM_CRON_MARK
PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/snap/bin
MM_ROOT=$MM_ROOT
17 3 * * * root /usr/local/bin/mmctl backup 2>&1 | logger -t matrixmedia-backup
EOF
      ) || { warn "nightly backup: could not write $f"; return 1; }
      command -v cron >/dev/null || command -v crond >/dev/null \
        || warn "nightly backup: $f is written, but cron is not installed, so it does not run yet (Debian and Ubuntu: apt-get install cron)"
      log "nightly backup: every night at 03:17 into $MM_ROOT/backups ($f). Media files are not in it: mmctl backup --media" ;;
    off)
      if [ ! -e "$f" ]; then log "nightly backup: MatrixMedia has no job to remove"; return 0; fi
      grep -qxF "$MM_CRON_MARK" "$f" || { warn "$f was not written by MatrixMedia; remove it yourself"; return 1; }
      rm -f "$f" && log "nightly backup: switched off" ;;
    *) die "usage: mmctl backup --nightly on|off" ;;
  esac
}

# nightly_job_hint -- for a server that already ran before this release: say how to switch
# the job on. It is never switched on here: a sudden daily backup could fill a small disk.
nightly_job_hint() {
  [ "$(_backup_setting MM_BACKUP_NIGHTLY true)" != false ] || return 0
  backup_job_present >/dev/null && return 0
  log "no nightly backup is set up on this server. Switch it on with: mmctl backup --nightly on. The backups on this server take $(du -sh "$MM_ROOT/backups" 2>/dev/null | cut -f1 || true) now; it keeps one per night for MM_BACKUP_KEEP_DAYS days (14 unless set)."
}

# install_nightly_job -- install.sh's last step for backups: on for a first install unless
# MM_BACKUP_NIGHTLY=false, a hint for a re-run. Needs FIRST_INSTALL.
install_nightly_job() {
  if [ "${FIRST_INSTALL:-0}" -ne 1 ]; then nightly_job_hint; return 0; fi
  [ "$(_backup_setting MM_BACKUP_NIGHTLY true)" != false ] || return 0
  nightly_job on || true      # a server without cron is still a finished install
}

# install_completed -- 0 when an earlier install.sh run on this host reached its end
# (admin.credentials is its last write). A half-finished first install has no data to lose.
install_completed() { [ -f "$MM_ROOT/admin.credentials" ]; }

# preinstall_backup -- back up a completed install before install.sh changes it.
#
# A re-run of the one-liner fetches main, the newest release, and its mm-core migrates the
# database forward on start: that is an upgrade, and the backup is its only way back (the
# rollback contract in lifecycle.sh). So it refuses to go on without one, unless
# MM_SKIP_BACKUP=1. MM_BACKUP_TAKEN names a backup `mmctl upgrade --to` took just before
# running this installer, so it is not taken twice.
preinstall_backup() {
  install_completed || return 0
  if [ -n "${MM_BACKUP_TAKEN:-}" ] && [ -f "$MM_BACKUP_TAKEN" ]; then
    log "re-run: using the backup mmctl upgrade just took: $MM_BACKUP_TAKEN"
    return 0
  fi
  if [ "${MM_SKIP_BACKUP:-0}" = 1 ]; then
    warn "MM_SKIP_BACKUP=1: re-running over an existing install WITHOUT a backup. If this moves to a newer release, the database migrates forward and there is no way back."
    return 0
  fi
  log "re-run over an existing install: backing up first. A newer release migrates the database forward only, so this backup is the way back (mmctl restore)."
  backup_or_copy_failed || die "BACKUP FAILED, so nothing was changed. The databases must be running to back up: start the stack (mmctl start) and re-run, or set MM_SKIP_BACKUP=1 to re-run without a backup."
}
