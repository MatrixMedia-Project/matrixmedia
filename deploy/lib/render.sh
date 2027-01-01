# shellcheck shell=bash
: "${MM_ROOT:=/opt/mm}"

# assert_env_readable -- die, naming file and line but not what is in it, when an env file has a
# line that docker compose and bash may read differently.
#
# _render_load_env lets bash read these files. At `NAME=Bob <bob@example.com>`, which compose
# takes as it is, bash stops: every setting below would silently get its default. `NAME=My
# Server` or a `&` in a URL loses the one setting. So only what both read alike may pass: a
# plain value, a quoted one, and $NAME or ${NAME} in it.
assert_env_readable() {
  # shellcheck disable=SC2016  # the pattern of a reference, not one
  local f lines b=$' \t' ref='\$([A-Za-z_][A-Za-z0-9_]*|\{[A-Za-z_][A-Za-z0-9_]*\})' no plain single double
  no="$b"$'\r'"\"'\`\$\\;&|<>()"         # special to bash outside of quotes
  plain="([^#~:$no]|$ref|:+([^~:$no]|$ref))([^:$no]|$ref|:+([^~:$no]|$ref))*:*"      # bash replaces ~ and :~
  single="'[^']*'"
  double="\"([^\"\`\$\\]|$ref)*\""
  for f in "$MM_ROOT/versions.env" "$MM_ROOT/.env" "$MM_ROOT/.env.secrets"; do
    [ -f "$f" ] || continue
    lines="$(LC_ALL=C grep -nvE "^[$b]*(#.*)?\$|^[$b]*(export[$b]+)?[A-Za-z_][A-Za-z0-9_]*=($plain|$single|$double)?([$b]+#.*)?[$b]*\$" "$f" \
             | cut -d: -f1 | tr '\n' ' ' || true)"
    [ -z "$lines" ] \
      || die "$f, line ${lines% }: mmctl and docker compose may read this differently, so nothing was changed. Write NAME='value', or NAME=\"value\" when there is a ' in it."
  done
}

# Load env (.env then .env.secrets, secrets win) into the current shell, exported.
_render_load_env() {
  set -a
  # Same precedence as compose: pins first, operator config second, secrets last.
  # shellcheck disable=SC1091
  [ -f "$MM_ROOT/versions.env" ] && source "$MM_ROOT/versions.env"
  # shellcheck disable=SC1091
  [ -f "$MM_ROOT/.env" ] && source "$MM_ROOT/.env"
  # shellcheck disable=SC1091
  [ -f "$MM_ROOT/.env.secrets" ] && source "$MM_ROOT/.env.secrets"
  set +a

  _render_defaults
}

# Defaults for knobs introduced AFTER an operator's .env was written.
#
# `mmctl upgrade` renders the templates against the .env already on the host. That .env
# was written by whatever installer version they ran, so it has no lines for knobs added
# since. Without a default, envsubst leaves the literal ${MM_RETENTION_ENABLED} in
# homeserver.yaml, assert_rendered_clean dies, and the upgrade fails for reasons the
# operator cannot act on.
#
# Every default here MUST be the safe value, because this is what an existing install
# silently adopts on its next upgrade.
_render_defaults() {
  # Retention OFF: an install that has been purging history for three days at a time stops
  # doing so on upgrade. That is the intended direction — the old default was destroying
  # data nobody asked it to destroy. Already-purged events are NOT recoverable.
  : "${MM_RETENTION_ENABLED:=false}"
  : "${MM_RETENTION_MIN_LIFETIME:=1d}"
  : "${MM_RETENTION_MAX_LIFETIME:=90d}"
  export MM_RETENTION_ENABLED MM_RETENTION_MIN_LIFETIME MM_RETENTION_MAX_LIFETIME
  # lk-jwt /healthz allowlist: loopback-only until the operator sets their
  # VPN/monitoring CIDR in .env. The real range is infra material and must
  # never be committed (secret-scan rejects it); loopback fails closed.
  : "${MM_VPN_CIDR:=127.0.0.1/32}"
  export MM_VPN_CIDR
}

# Allow-list: the ${VAR}s in the template that are SET in the env. envsubst then
# substitutes ONLY these, leaving any unrelated ${...} (unset vars, literals)
# untouched. `|| true` keeps set -e/pipefail happy when grep finds no match.
_render_varlist() {
  local tmpl="$1" v out=""
  for v in $(grep -oE '\$\{[A-Z0-9_]+\}' "$tmpl" | tr -d '{}$' | sort -u || true); do
    [ -n "${!v:-}" ] && out="$out \${$v}"
  done
  echo "$out"
}

render_one() {
  require_cmd envsubst
  local tmpl="$1" dest="$2"
  _render_load_env
  local list; list="$(_render_varlist "$tmpl")"
  envsubst "$list" < "$tmpl" > "$dest"
}

# Fail loudly if a rendered file still contains an unsubstituted ${VAR}.
assert_rendered_clean() {
  local f="$1" residue
  residue="$(grep -oE '\$\{[A-Z0-9_]+\}' "$f" | sort -u | tr '\n' ' ' || true)"
  [ -z "$residue" ] || die "render: $f has unsubstituted vars: $residue"
}

# _stage_dir -- where new files are made before they go live. Inside $MM_ROOT (0700), because
# they hold secrets. A dry run has one of its own (MM_STAGE_DIR): it takes no lock.
_stage_dir() { echo "${MM_STAGE_DIR:-$MM_ROOT/.new-config}"; }

# stage_templates DIR -- make every file mmctl manages in DIR, each under its path below
# $MM_ROOT: config/<name> for every templates/*.tmpl.*, asserting each is fully substituted,
# and docker-compose.yml. Dies when one cannot be made; no live file has changed then.
#
# The settings are checked here, for every render. `mmctl upgrade` and `mmctl rotate` also do it
# at their start: they have taken a backup, or made a new secret, by the time they come here.
#
# The compose template keeps its ${VAR} refs for `docker compose --env-file` to interpolate at
# up-time, so it is copied, not envsubst'd. It may be absent (a harness may supply
# docker-compose.yml directly).
stage_templates() {
  local dir="$1" t new
  assert_env_readable
  if ! { rm -rf "$dir" && ( umask 077; mkdir -p "$dir/config" ); }; then die "render: cannot create $dir"; fi
  for t in "$MM_ROOT/templates/"*.tmpl.*; do
    [ -e "$t" ] || continue
    new="$dir/config/$(basename "${t/.tmpl/}")"
    render_one "$t" "$new" || die "render: could not write $new"
    assert_rendered_clean "$new"
  done
  if [ -f "$MM_ROOT/docker-compose.tmpl.yml" ]; then
    cp "$MM_ROOT/docker-compose.tmpl.yml" "$dir/docker-compose.yml" || die "render: could not write $dir/docker-compose.yml"
  fi
}

# staged_files DIR -- the files in DIR, one path per line. No name has a space in it.
staged_files() { ( cd "$1" && find . -type f | sed 's|^\./||' | sort ); }

# rendered_state PATH NEW -- how the live $MM_ROOT/PATH relates to NEW, the version made now:
#   same      it is NEW already
#   missing   there is no such file yet
#   ours      it is what the last render wrote: only the template or a setting has changed
#   changed   somebody edited it since
#   unknown   nobody noted what was written (a server from before the record)
rendered_state() {
  local live="$MM_ROOT/$1" noted
  if [ ! -e "$live" ]; then echo missing; return 0; fi
  if cmp -s "$2" "$live"; then echo same; return 0; fi
  noted="$(_sum_of .rendered "$1")"
  if [ -z "$noted" ]; then echo unknown
  elif [ "$noted" = "$(_sha256 "$live")" ]; then echo ours
  else echo changed; fi
}

# put_rendered PATH NEW -- make NEW the live $MM_ROOT/PATH and note its checksum.
#
# Into the existing file, never a rename over it: a container has the file itself mounted, so a
# running one would keep the old file, and the owner and mode stay as they are.
put_rendered() {
  local live="$MM_ROOT/$1" sum
  # Before the live file is opened: that empties it.
  if [ ! -r "$2" ]; then warn "$2 is gone, so $live stays as it is"; return 1; fi
  # Until its containers are restarted, they run with what it holds now.
  case "$1" in config/*)
    if [ -z "$(_sum_of .in-use "$1")" ]; then sum="$(_sha256 "$live" || true)"; _note_sum .in-use "$1" "${sum:-none}" || true; fi ;;
  esac
  # This one holds two passwords (lib/secrets.sh): never readable by others, not even briefly.
  case "$1" in */mm-postgres-init.sql) [ -e "$live" ] || ( umask 077; : > "$live" ) ;; esac
  # And this one is read by nginx under a user of its own, also where root's umask is 077.
  case "$1" in */restart-page.html) [ -e "$live" ] || ( umask 022; : > "$live" ) ;; esac
  if ! { cat "$2" > "$live" && cmp -s "$2" "$live"; }; then warn "could not write $live"; return 1; fi
  _note_sum .rendered "$1" "$(_sha256 "$2")"
}

# render_templates -- make every managed file from its template and put it in place, whatever
# is there now. For install.sh, `mmctl init` and `mmctl rotate`: they must end with files that
# fit the new release or the new secret. A file that somebody edited is copied beside itself
# first and named (MM_REPLACED_EDITS lists the copies). `mmctl upgrade` does not come here, it
# leaves such a file alone (lib/refresh.sh).
render_templates() {
  local stage f state mine why
  stage="$(_stage_dir)"
  mkdir -p "$MM_ROOT/config"
  stage_templates "$stage"
  for f in $(staged_files "$stage"); do
    state="$(rendered_state "$f" "$stage/$f")"
    case "$state" in
      same) _note_sum .rendered "$f" "$(_sha256 "$stage/$f")" || true; continue ;;
      changed|unknown)
        mine="$f.mm-yours-$(date -u +%Y%m%d-%H%M%S)"
        ( umask 077; cp "$MM_ROOT/$f" "$MM_ROOT/$mine" ) || die "could not keep a copy of $MM_ROOT/$f, so it was not replaced"
        MM_REPLACED_EDITS="${MM_REPLACED_EDITS:-} $MM_ROOT/$mine"
        why="$MM_ROOT/$f is not the file mmctl wrote."
        if [ "$state" = unknown ]; then why="mmctl has no record of $MM_ROOT/$f, so it may have been edited."; fi
        warn "$why It is replaced now; the one you had is $MM_ROOT/$mine" ;;
    esac
    put_rendered "$f" "$stage/$f" || die "render: could not write $MM_ROOT/$f"
  done
  rm -rf "$stage"
}

# remember_rendered -- on a server from before the record: note the files that still are exactly
# what their templates make. install.sh calls it while the templates they were made from are
# still there; afterwards nobody can tell an old file from an edited one.
#
# In a subshell: rendering loads .env and every secret into the environment, where install.sh
# would take them for settings the operator passed.
remember_rendered() {
  if [ ! -d "$MM_ROOT/templates" ] || [ ! -d "$MM_ROOT/config" ] || [ -e "$MM_ROOT/config/.rendered" ]; then return 0; fi
  local stage f
  stage="$(_stage_dir)"
  if ( stage_templates "$stage" ) 2>/dev/null; then
    for f in $(staged_files "$stage"); do
      if cmp -s "$stage/$f" "$MM_ROOT/$f"; then _note_sum .rendered "$f" "$(_sha256 "$stage/$f")" || true; fi
    done
  fi
  rm -rf "$stage"
}
