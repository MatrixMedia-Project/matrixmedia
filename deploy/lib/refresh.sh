# shellcheck shell=bash
# The configuration half of `mmctl upgrade`: bring nginx.conf, docker-compose.yml, pg_hba.conf and
# the other managed files up to what the templates make now.
# Requires: common.sh, render.sh, secrets.sh, up.sh, backup.sh, lifecycle.sh sourced; mmctl's DC.
#
# WHAT IT RENDERS FROM. install.sh copies templates/, docker-compose.tmpl.yml and versions.env
# into $MM_ROOT together; nothing else writes them. They are one set: the configuration and the
# images of the INSTALLED release. A plain upgrade renders that set and nothing newer. It does
# not take the templates of the folder mmctl itself runs from, which a `git pull` moves ahead of
# the images: a newer configuration with older images is no better than the other way round. It
# says so instead, and names `mmctl upgrade --to`, which moves both.
#
# WHO WROTE A FILE decides what happens to it (rendered_state, render.sh):
#   missing, or as the last render left it   -> made anew
#   edited since, or nobody knows            -> stays; the new version goes beside it as .mm-new
# "Nobody knows" is a server from before the record. A file there that differs from its template
# may be hand-made, and a compose file replaced under a running server can take its databases
# along, so not knowing counts as edited.
: "${MM_ROOT:=/opt/mm}"

MM_DEPLOY_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
MM_DB_CONFIGS="config/mm-postgres-pg_hba.conf config/mm-postgres-postgresql.conf"
: "${MM_DB_WAIT:=60}"      # seconds mm-postgres gets to take logins again after its restart

# _in WORD LIST -- 0 when WORD is one of the space-separated words of LIST.
_in() { case " $2 " in *" $1 "*) return 0 ;; esac; return 1; }

# _release_of FILE -- the MM_VERSION a versions.env pins, or empty.
_release_of() { sed -n 's/^MM_VERSION=//p' "$1" 2>/dev/null | head -1 || true; }

# _templates_as_installed -- 0 when mmctl's own folder has the templates this server has.
_templates_as_installed() {
  local t
  for t in "$MM_DEPLOY_DIR/templates/"*.tmpl.*; do
    cmp -s "$t" "$MM_ROOT/templates/$(basename "$t")" || return 1
  done
  cmp -s "$MM_DEPLOY_DIR/docker-compose.tmpl.yml" "$MM_ROOT/docker-compose.tmpl.yml"
}

# templates_usable -- 0 when the templates in $MM_ROOT belong to the images in versions.env.
# Where they are only OLDER than what runs, rendering them does no harm but brings nothing new
# either: then it says how to get the right ones.
templates_usable() {
  local pins own v img
  if [ ! -d "$MM_ROOT/templates" ] || [ ! -f "$MM_ROOT/docker-compose.tmpl.yml" ]; then
    warn "$MM_ROOT has no templates, so the configuration files stay as they are. A release brings its templates along: mmctl upgrade --to <tag>"
    return 1
  fi
  own="$(head -1 "$MM_ROOT/templates/.release" 2>/dev/null || true)"
  if [ "$own" = incomplete ]; then      # install.sh writes that before it copies the first one
    warn "an installer stopped while it copied its templates to $MM_ROOT/templates, so the configuration files stay as they are. Run it again, or: mmctl upgrade --to <tag>"
    return 1
  fi
  pins="$(_release_of "$MM_ROOT/versions.env")"
  [ -n "$pins" ] || return 0        # nothing to compare with
  # After `mmctl restore` with a backup from before it held the templates: old images, new
  # templates. Or somebody changed versions.env by hand.
  if [ -n "$own" ] && [ "$own" != "$pins" ]; then
    warn "the templates in $MM_ROOT/templates are of release $own, but the installed images are of $pins, so the configuration files stay as they are. To get those of $pins: mmctl upgrade --to v$pins"
    return 1
  fi

  for v in MM_VERSION MM_SWITCH_VERSION; do
    img="$(_env_value "$v")"
    case "$img" in
      '') ;;
      [0-9]*.[0-9]*|v[0-9]*.[0-9]*)
        if version_lt "$pins" "$img"; then
          warn "$v=$img in $MM_ROOT/.env is newer than the templates on this server (release $pins), so the configuration files stay those of $pins. To move the whole server: mmctl upgrade --to v${img#v}"
        fi ;;
      *) warn "$v=$img in $MM_ROOT/.env names no release, so nobody can say whether the templates on this server (release $pins) fit it. If the images are newer: mmctl upgrade --to <tag>" ;;
    esac
  done
  own="$(_release_of "$MM_DEPLOY_DIR/versions.env")"
  if version_lt "$pins" "$own"; then
    warn "this mmctl is of release $own, the server is on $pins and stays there, configuration included. To move it: mmctl upgrade --to v$own"
  elif [ "$own" = "$pins" ] && ! _templates_as_installed; then
    warn "the folder mmctl runs from ($MM_DEPLOY_DIR) has other templates than this server was installed with; both say release $pins. This upgrade uses the installed ones. If your images are built from that folder, run its installer again (install.sh --build and the options you installed with). Otherwise move to a release that has them: mmctl upgrade --to <tag>"
  fi
  return 0
}

# _pg_hba_keeps_logins FILE -- 0 when FILE still lets in the two logins nothing works without:
# postgres over the container's own socket (every psql mmctl runs) and mm-core's.
_pg_hba_keeps_logins() {
  awk '$1 == "local" && $2 == "all" && $3 == "postgres" && $NF == "trust"  { socket = 1 }
       $1 ~ /^host/ && $3 == "mm_admin" && $NF != "reject"                 { core = 1 }
       END { exit !(socket && core) }' "$1"
}

# refresh_plan [ENV_ROOT] -- make the new files in _stage_dir/new and decide what an upgrade does
# with each. Changes no live file. Non-zero, having said why, when they cannot be used. Sets
#   REFRESH_PUT   files to make anew      REFRESH_KEEP  files that stay as they are
#   REFRESH_SAME  files that are right    REFRESH_DC    DC, with the compose file that will run
#   REFRESH_WORK  files whose .mm-new somebody has changed: they are merging in it
# ENV_ROOT is where .env and the secrets are read from (a dry run has a copy of them).
refresh_plan() {
  local env_root="${1:-$MM_ROOT}" new f a sum
  REFRESH_WORK=""; REFRESH_PUT=""; REFRESH_KEEP=""; REFRESH_SAME=""; REFRESH_OFFER=""; REFRESH_DC=("${DC[@]}")
  templates_usable || return 0
  new="$(_stage_dir)/new"
  # In a subshell: rendering loads every secret into the environment, where compose would find
  # them before it reads its env files.
  ( MM_ROOT="$env_root" stage_templates "$new" ) || return 1
  for f in $(staged_files "$new"); do
    case "$(rendered_state "$f" "$new/$f")" in
      same)         REFRESH_SAME="$REFRESH_SAME $f" ;;
      ours|missing) REFRESH_PUT="$REFRESH_PUT $f" ;;
      *)            REFRESH_KEEP="$REFRESH_KEEP $f" ;;
    esac
    # Neither the version offered last nor the one of now.
    if [ -e "$MM_ROOT/$f.mm-new" ]; then
      sum="$(_sha256 "$MM_ROOT/$f.mm-new")"
      if [ "$sum" != "$(_sum_of .rendered "$f")" ] && [ "$sum" != "$(_sha256 "$new/$f")" ]; then REFRESH_WORK="$REFRESH_WORK $f"; fi
    fi
  done

  if _in config/mm-postgres-pg_hba.conf "$REFRESH_PUT" && ! _pg_hba_keeps_logins "$new/config/mm-postgres-pg_hba.conf"; then
    warn "the new mm-postgres-pg_hba.conf would lock mm-core or mmctl out of the database. Is $MM_ROOT/templates/mm-postgres-pg_hba.tmpl.conf complete?"
    return 1
  fi
  _in docker-compose.yml "$REFRESH_PUT" || return 0
  REFRESH_DC=()
  for a in "${DC[@]}"; do
    case "$a" in
      "$MM_ROOT/docker-compose.yml") a="$new/docker-compose.yml" ;;
      "$MM_ROOT/.env.secrets")       a="$env_root/.env.secrets" ;;
    esac
    REFRESH_DC+=("$a")
  done
  "${REFRESH_DC[@]}" config -q || { warn "docker compose does not accept the new docker-compose.yml (see above)"; return 1; }
}

# ── taking it back ───────────────────────────────────────────────────────────
#
# Before the first live file changes, _stage_dir gets a copy of each under old/ and a list of
# them, `undo`: "old <path>", or "none <path>" for a file that did not exist. While the list is
# there, the live files may be partly new and partly old. It goes when all of them are new, or
# all are old again. A run that was killed leaves it to the next one (refresh_recover).

# refresh_clean -- remove the files refresh_plan made: they hold secrets. While a file from
# before still has to be put back, they stay.
refresh_clean() { local d; d="$(_stage_dir)"; [ -e "$d/undo" ] || rm -rf "${d:?}"; }

_refresh_note_old() {
  local dir f; dir="$(_stage_dir)"
  for f in $REFRESH_PUT; do
    if [ -e "$MM_ROOT/$f" ]; then
      mkdir -p "$dir/old/$(dirname "$f")" || return 1
      cp -p "$MM_ROOT/$f" "$dir/old/$f" || return 1
      echo "old $f" || return 1
    else echo "none $f" || return 1; fi
  done > "$dir/undo.part" || return 1
  sync       # on the disk before a live file is touched, should the power fail
  mv "$dir/undo.part" "$dir/undo"
}

# _begins FILE WHOLE -- 0 when FILE is missing, or is WHOLE or the first part of it: a write
# that broke off.
_begins() { [ ! -s "$1" ] || head -c "$(( $(wc -c < "$1") ))" "$2" 2>/dev/null | cmp -s - "$1"; }

# _refresh_undo [restart] -- put back what refresh_apply has replaced, with the record as it
# was. With `restart`, mm-postgres may run with its new files already: start it again, but not
# with a file of its own that is broken now. Non-zero when a file could not be put back; the
# list stays then.
_refresh_undo() {
  local dir how f live db="" db_bad="" rc=0
  dir="$(_stage_dir)"
  [ -e "$dir/undo" ] || return 0
  while read -r how f; do
    live="$MM_ROOT/$f"
    if _in "$f" "$MM_DB_CONFIGS"; then db="$f"; fi
    if [ "$how" = old ] && cmp -s "$dir/old/$f" "$live"; then
      _note_sum .rendered "$f" "$(_sha256 "$live")" || true
    elif ! _begins "$live" "$dir/new/$f" && ! _begins "$live" "$dir/old/$f"; then
      warn "$live was changed after that run, so it stays as it is"
    elif [ "$how" = none ]; then rm -f "$live"
    elif ! put_rendered "$f" "$dir/old/$f"; then
      warn "$live could not be put back. The one from before is $dir/old/$f; the next mmctl upgrade puts it back before it does anything else"
      rc=1; if [ "$db" = "$f" ]; then db_bad=1; fi
    fi
  done < "$dir/undo"
  if [ -n "$db" ] && [ -z "$db_bad" ] && [ "${1:-}" = restart ]; then docker restart "$MM_PG_APP_CONTAINER" >/dev/null || true; fi
  [ "$rc" -ne 0 ] || rm -f "$dir/undo"
  return "$rc"
}

# refresh_recover -- when the last run was killed while it replaced files: put the ones from
# before back. A new run comes here first, before its backup: that would otherwise hold the half-
# done state, and a pg_hba.conf nobody has checked would count as the right one.
refresh_recover() {
  if [ -e "$(_stage_dir)/undo" ]; then
    warn "the last run was cut off while it replaced configuration files. The ones from before it come back first."
    _refresh_undo restart || die "not every file could be put back (see above). Is the disk full? Nothing else was done."
    _database_answers 0 || warn "mm-postgres does not take logins: see mmctl logs mm-postgres"
  fi
  refresh_clean
}

# _clear_dry_runs -- remove the folders of dry runs that were killed: they hold copies of the
# secrets. A dry run has no lock, but its process number is in the name.
_clear_dry_runs() {
  local d pid
  for d in "$MM_ROOT"/.dry-run.*; do
    pid="${d##*/.dry-run.}"
    if [ -d "$d" ] && ! kill -0 "${pid%%.*}" 2>/dev/null; then rm -rf "$d" || true; fi
  done
}

# start_run WHAT -- how every run begins that makes files from the templates, or saves them.
start_run() { lock_server "$1"; _clear_dry_runs; refresh_recover; }

# refresh_apply -- carry out refresh_plan. mm-postgres's files come first, on their own. Non-zero
# when a file could not be put in place; the old ones are back then.
refresh_apply() {
  local dir f sum
  dir="$(_stage_dir)"
  if [ -n "$REFRESH_PUT" ]; then _refresh_note_old || return 1; fi
  _refresh_database || return 1
  for f in $REFRESH_PUT; do
    if _in "$f" "$MM_DB_CONFIGS"; then continue; fi
    if ! put_rendered "$f" "$dir/new/$f"; then _refresh_undo restart || true; return 1; fi
  done
  rm -f "$dir/undo"
  for f in $REFRESH_SAME; do _note_sum .rendered "$f" "$(_sha256 "$dir/new/$f")" || true; done
  for f in $REFRESH_SAME $REFRESH_PUT; do
    if ! _in "$f" "$REFRESH_WORK"; then rm -f "${MM_ROOT:?}/${f:?}.mm-new"; fi
  done

  # The record holds the version offered last. While that is the same and its .mm-new is gone,
  # the operator has dealt with it: no reason to come back to it at every upgrade.
  for f in $REFRESH_KEEP; do
    if _in "$f" "$REFRESH_WORK"; then REFRESH_OFFER="$REFRESH_OFFER $f"; continue; fi
    sum="$(_sha256 "$dir/new/$f")"
    if [ "$(_sum_of .rendered "$f")" = "$sum" ] && [ ! -e "$MM_ROOT/$f.mm-new" ]; then continue; fi
    if ( umask 077; cat "$dir/new/$f" > "$MM_ROOT/$f.mm-new" ); then _note_sum .rendered "$f" "$sum" || true
    else warn "could not write $MM_ROOT/$f.mm-new"; fi
    REFRESH_OFFER="$REFRESH_OFFER $f"
  done
}

# ── mm-postgres's own files ──────────────────────────────────────────────────
#
# A wrong pg_hba.conf locks every service out of the database, and one Postgres cannot read
# keeps it from starting. So: write, let the running server read it (that changes nothing yet),
# restart it, log in as mm-core does; on any failure the old files and a restart.
#
# All this comes before the other services are touched, and before a new mm-core migrates: a
# restart of the database in the middle of that is the last thing it needs.

_app_psql() { docker exec "$MM_PG_APP_CONTAINER" psql -U "$MM_PG_APP_SUPERUSER" -d postgres -tAc "$1"; }

# _core_can_log_in -- 0 when mm_admin can log in to mm-postgres from mm-core's network. The
# password does not leave the container, which has it as a file.
_core_can_log_in() {
  local ip
  ip="$(docker inspect -f '{{with index .NetworkSettings.Networks "matrixmedia_mm-db-net"}}{{.IPAddress}}{{end}}' \
          "$MM_PG_APP_CONTAINER" 2>/dev/null)" || return 1
  [ -n "$ip" ] || return 1
  # shellcheck disable=SC2016  # expanded by the container's sh, not here
  docker exec "$MM_PG_APP_CONTAINER" sh -c \
    'PGCONNECT_TIMEOUT=5 PGPASSWORD="$(cat /run/secrets/mm_db_admin_password)" psql -h "$1" -U mm_admin -d matrixmedia -tAc "SELECT 1"' \
    sh "$ip" >/dev/null 2>&1
}

# _database_answers CORE -- wait until mm-postgres takes logins; with CORE=1, mm-core's too.
_database_answers() {
  local waited=0
  while :; do
    if _app_psql 'SELECT 1' >/dev/null 2>&1 && { [ "$1" = 0 ] || _core_can_log_in; }; then return 0; fi
    if [ "$waited" -ge "$MM_DB_WAIT" ]; then return 1; fi
    waited=$((waited + 2)); sleep 2
  done
}

# _db_files_edited -- 0 when one of mm-postgres's files is not what it runs with now.
_db_files_edited() {
  local f noted
  for f in $MM_DB_CONFIGS; do
    noted="$(_sum_of .in-use "$f")"
    if [ -n "$noted" ] && [ "$noted" != "$(_sha256 "$MM_ROOT/$f")" ]; then return 0; fi
  done
  return 1
}

_refresh_database() {
  local f put="" bad core=0 back=""
  for f in $REFRESH_PUT; do if _in "$f" "$MM_DB_CONFIGS"; then put="$put $f"; fi; done
  # Without a new file there is work only when the operator changed one since the last start:
  # that one gets the same checks, but it is theirs, so it is not replaced.
  if [ -z "$put" ] && ! _db_files_edited; then return 0; fi
  # A server where this login never worked (another network name, another password file) must
  # not fail here for it.
  if _core_can_log_in; then core=1; fi
  for f in $put; do
    if ! put_rendered "$f" "$(_stage_dir)/new/$f"; then _refresh_undo || true; return 1; fi
  done
  if [ -n "$put" ]; then back=" The files from before are back."; fi

  if ! bad="$(_app_psql "SELECT 'line ' || line_number || ': ' || error FROM pg_hba_file_rules WHERE error IS NOT NULL")" || [ -n "$bad" ]; then
    _refresh_undo || back=""
    warn "Postgres cannot use $MM_ROOT/config/mm-postgres-pg_hba.conf: ${bad:-it could not be asked}.$back"
    return 1
  fi
  log "mm-postgres starts with its changed files now. Checking that it takes logins: up to $MM_DB_WAIT seconds."
  # Always, not only when the times say so (restart_config_users): a server that still runs with
  # the old rules would pass this check, whatever is in the new ones.
  if docker restart "$MM_PG_APP_CONTAINER" >/dev/null && _database_answers "$core"; then return 0; fi
  if [ -z "$put" ]; then
    _refresh_undo || true
    warn "mm-postgres does not take logins with its files in $MM_ROOT/config, which mmctl did not write: see mmctl logs mm-postgres"
    return 1
  fi
  _refresh_undo restart || back=""
  if _database_answers "$core"; then warn "mm-postgres did not take logins with its new files (${put# }).$back It runs again."
  else warn "mm-postgres did not take logins with its new files (${put# }).$back It still does not answer: see mmctl logs mm-postgres"; fi
  return 1
}

# ── what to tell the operator ────────────────────────────────────────────────

# _list FILES -- one indented line per file, on stderr. Names only: these files hold passwords,
# so nothing here shows what is in them.
_list() { local f; for f in $1; do printf '       %s\n' "$MM_ROOT/$f" >&2; done; }

# refresh_summary BACKUP -- what refresh_apply did.
refresh_summary() {
  local f
  if [ -n "$REFRESH_PUT" ]; then
    log "configuration files made anew (what they were before is in $1):"; _list "$REFRESH_PUT"
  elif [ -n "$REFRESH_SAME" ] && [ -z "$REFRESH_OFFER" ]; then log "configuration files: nothing to renew"; fi
  if [ -n "$REFRESH_OFFER" ]; then
    warn "these files are NOT up to date. mmctl leaves them alone, because they are not what it wrote: they were edited, or this server is from before mmctl kept a record."
    _list "$REFRESH_OFFER"
    warn "The new version of each lies beside it as <file>.mm-new. Compare them (diff shows passwords) and copy over what is missing, or take the new one whole: cp <file>.mm-new <file> (cp, not mv). Then delete the .mm-new file and run mmctl upgrade again: it restarts what uses the file."
  fi
  if [ -n "$REFRESH_WORK" ]; then
    warn "somebody has changed these, so they stay as they are. If the release has changed since, they do not have its version: for that one, move them away and run mmctl upgrade again."
    for f in $REFRESH_WORK; do _list "$f.mm-new"; done
  fi
}

# mm_upgrade_dry_run -- say what `mmctl upgrade` would do with the configuration files. Works in
# a folder of its own and removes it; nothing else is written, pulled or restarted. It does not
# keep an upgrade from starting, and does not wait for one: beside it the answer would be wrong.
mm_upgrade_dry_run() {
  [ -f "$MM_ROOT/.env" ] || die "no install in $MM_ROOT (no .env)"
  assert_unlocked
  assert_env_readable
  if [ -e "$(_stage_dir)/undo" ]; then
    warn "the last run was cut off while it replaced configuration files. The next upgrade first puts the ones from before it back, so it may do more than this says."
  fi
  local copy f rc=0 added
  _clear_dry_runs
  MM_STAGE_DIR="$(mktemp -d "$MM_ROOT/.dry-run.$$.XXXXXX")" || die "could not create a folder in $MM_ROOT"
  trap refresh_clean EXIT
  copy="$(_stage_dir)/env"
  # The secrets this release adds do not exist yet, and a dry run must not add them: it does so
  # in a copy. .env names MM_ROOT itself, which would lead back from the copy.
  if ! ( umask 077
         { mkdir -p "$copy" && sed '/^MM_ROOT=/d' "$MM_ROOT/.env" > "$copy/.env"; } || exit 1
         for f in .env.secrets versions.env docker-compose.tmpl.yml templates; do
           # -L: the copy of a link would lead back to the real file, or nowhere.
           if [ -e "$MM_ROOT/$f" ]; then cp -RL "$MM_ROOT/$f" "$copy/$f" || exit 1; fi
         done
         MM_ROOT="$copy" generate_secrets ); then
    die "could not prepare the dry run in $(_stage_dir)"
  fi
  added="$(sed -n 's/^\([A-Z0-9_]*\)=.*/\1/p' "$copy/.env.secrets" | while read -r f; do
             grep -qs "^$f=" "$MM_ROOT/.env.secrets" || printf ' %s' "$f"; done)"
  refresh_plan "$copy" || rc=1
  [ -z "$added" ] || log "would be added to $MM_ROOT/.env.secrets:$added"
  if [ -n "$REFRESH_PUT" ]; then log "would be made anew:"; _list "$REFRESH_PUT"; fi
  if [ -n "$REFRESH_KEEP" ]; then
    log "would stay, because they are not what mmctl wrote (a new version goes beside each as .mm-new):"; _list "$REFRESH_KEEP"
  fi
  [ "$rc" -eq 0 ] || die "an upgrade would stop here (see above), before it pulls or restarts anything"
  [ -n "$REFRESH_PUT$REFRESH_KEEP" ] || log "no configuration file would change"
  log "dry run: nothing was changed. An upgrade also takes a backup, pulls the images and restarts what changed."
}
