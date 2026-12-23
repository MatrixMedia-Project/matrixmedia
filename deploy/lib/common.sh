# shellcheck shell=bash
set -euo pipefail
MM_C_RED=$'\033[31m'; MM_C_GRN=$'\033[32m'; MM_C_YEL=$'\033[33m'; MM_C_RST=$'\033[0m'
log()  { printf '%s[mm] %s%s\n' "$MM_C_GRN" "$*" "$MM_C_RST" >&2; }
warn() { printf '%s[mm] WARN: %s%s\n' "$MM_C_YEL" "$*" "$MM_C_RST" >&2; }
die()  { printf '%s[mm] ERROR: %s%s\n' "$MM_C_RED" "$*" "$MM_C_RST" >&2; exit 1; }
require_cmd() { command -v "$1" >/dev/null 2>&1 || die "missing required command: $1"; }

# profiles_from_env ENV_FILE -- compose profiles implied by the install config, as a
# comma-separated COMPOSE_PROFILES value (empty when none).
# Demo installs enable the "demo" profile (mm-fakestripe + lnbits); real-money
# installs get NO fake payment containers.
# MM_FLEET_RUNNER=true enables the "fleet" profile (mm-fleet-runner), which is opt-in:
# the installer does not create its Postgres role, password or key directory. Setting
# the switch in .env, rather than passing --profile on one command line, is what makes
# every mmctl verb (start/stop/update/upgrade/rotate) see the service.
# MM_MEDIA_WORKER=true enables the "ads" profile (mm-media-worker, the sandboxed ad converter)
# the same way; its Postgres role and password are also operator steps (see the compose file).
profiles_from_env() {
  local f="${1:-/nonexistent}" p=""
  if grep -q '^MM_DEMO_MODE=true$' "$f" 2>/dev/null; then p="demo"; fi
  if grep -q '^MM_FLEET_RUNNER=true$' "$f" 2>/dev/null; then p="${p:+$p,}fleet"; fi
  if grep -q '^MM_MEDIA_WORKER=true$' "$f" 2>/dev/null; then p="${p:+$p,}ads"; fi
  if [ -n "$p" ]; then echo "$p"; fi
  return 0
}

# payments_seed STRIPE_KEY WEBHOOK_SECRET CONNECT_WEBHOOK_SECRET -- the first-boot seed for
# MM_MONETIZATION_ENABLED: "true" only when all three Stripe values are set. mm-core
# refuses to start with payments on and any one empty (the Connect secret too, outside
# demo mode), and the Operator Console where an operator enters the keys and
# turns payments on (deploy/docs/settings.md) is served by that same mm-core.
payments_seed() { if [ -n "$1" ] && [ -n "$2" ] && [ -n "${3:-}" ]; then echo true; else echo false; fi; }

# The env-file chain handed to `docker compose`, in precedence order (LAST WINS).
#
#   versions.env  — the pinned image set shipped with this release.
#   .env          — the operator's install-time config; overrides a pin if they set one.
#   .env.secrets  — generated secrets.
#
# versions.env used to be in NO chain at all: nothing sourced it, nothing passed it to
# compose. Every image pin Phase 0 added was therefore dead, and the stack fell back to the
# inline `${X_IMAGE:-default}` defaults in the compose template — which is exactly the
# "two installs a week apart run different builds" problem the pins exist to prevent.
# Sets the global array MM_ENV_FILES. Does NOT print — deliberately: returning the list
# via stdout would need `mapfile`, which is a bash-4 builtin and simply does not exist on
# the bash 3.2 that ships with macOS, where the bats suite runs.
compose_env_files() {
  MM_ENV_FILES=()
  [ -f "$MM_ROOT/versions.env" ] && MM_ENV_FILES+=(--env-file "$MM_ROOT/versions.env")
  MM_ENV_FILES+=(--env-file "$MM_ROOT/.env" --env-file "$MM_ROOT/.env.secrets")
  COMPOSE_PROFILES="$(profiles_from_env "$MM_ROOT/.env")"; export COMPOSE_PROFILES
}

# ── One run at a time ────────────────────────────────────────────────────────
#
# A run that makes, replaces or saves files in $MM_ROOT holds this lock from its start to its end:
# two at once would take each other's half-made files away, or into a backup. The kernel keeps
# it, on file descriptor 9, so it is gone when the run is, however that ends; nothing can stay
# behind. The programs a run starts hold it too: MM_LOCK_HELD says so to the install.sh that
# `mmctl upgrade --to` runs.

# _lock_now -- take the lock on descriptor 9 without waiting; non-zero when another run has it.
# macOS, where the tests also run, has no flock program but a perl that can do the same.
_lock_now() {
  if command -v flock >/dev/null 2>&1; then flock -n 9; return; fi
  require_cmd perl
  perl -MFcntl=:flock -e 'open(my $f, ">>&=", 9) or exit 2; exit(flock($f, LOCK_EX | LOCK_NB) ? 0 : 1)'
}

# _die_locked -- another run has the lock: name it. It wrote itself into the file.
_die_locked() {
  die "another run is changing this server: $(head -1 "$MM_ROOT/.lock" 2>/dev/null). Nothing was changed. Wait until it has ended, then try again."
}

# lock_server WHAT -- for the rest of this program no other run may touch the files in $MM_ROOT.
lock_server() {
  if [ "${MM_LOCK_HELD:-}" = "$MM_ROOT" ]; then return 0; fi
  if ! { exec 9>>"$MM_ROOT/.lock"; } 2>/dev/null; then die "cannot write $MM_ROOT/.lock (is there an install in $MM_ROOT, and are you root?)"; fi
  _lock_now || _die_locked
  printf '%s (process %s, since %s)\n' "$1" "$$" "$(date '+%Y-%m-%d %H:%M:%S')" > "$MM_ROOT/.lock"
  export MM_LOCK_HELD="$MM_ROOT"
}

# assert_unlocked -- for a run that only looks: die when another one is changing the files.
assert_unlocked() {
  if [ -e "$MM_ROOT/.lock" ] && ! ( exec 9>>"$MM_ROOT/.lock" && _lock_now ); then _die_locked; fi
}

# ── Checksums of the files mmctl writes ──────────────────────────────────────
#
# Kept in $MM_ROOT/config, one "<sha256> <path below $MM_ROOT>" per line. They lie beside the
# files they are about, so a backup and a restore carry both together. No secret in them.
#
#   .rendered   what the last render made of each file. A file that still has this checksum is
#               mmctl's own and may be replaced; any other was edited by somebody.
#   .in-use     what each config file held when the containers that mount it were last known to
#               run with it (lib/up.sh: restart_config_users).

# _sha256 FILE -- print FILE's checksum; nothing when it cannot be read.
_sha256() { { sha256sum "$1" 2>/dev/null || shasum -a 256 "$1" 2>/dev/null; } | cut -d' ' -f1; }

# _sum_of LIST PATH -- print the checksum LIST has for PATH, or nothing.
_sum_of() { awk -v p="$2" '$2 == p { print $1; exit }' "$MM_ROOT/config/$1" 2>/dev/null || true; }

# _note_sum LIST PATH SUM -- set PATH's checksum in LIST (mode 0600; atomic rename).
_note_sum() {
  local list="$MM_ROOT/config/$1" tmp
  if [ "$(_sum_of "$1" "$2")" = "$3" ]; then return 0; fi
  tmp="$(mktemp "$list.XXXXXX")" || return 1
  if { awk -v p="$2" '$2 != p' "$list" 2>/dev/null || true; printf '%s %s\n' "$3" "$2"; } > "$tmp" \
     && mv "$tmp" "$list"; then return 0; fi
  rm -f "$tmp"
  return 1
}

# ── Install steps (the machine-readable progress protocol) ───────────────────
#
# install.sh announces each step as it starts. The guided setup (lib/wizard.sh) draws them
# as a checklist; anything else that drives the installer (a control plane, a provider's
# first-boot script) can follow the same file: set MM_PROGRESS_FILE and read one line per
# step, tab-separated:
#
#   step <n> <total> <id> <label>      a step has started (the previous one is done)
#   done <domain>                      the install finished; details in install-result.json
#
# A run that stops early simply ends without a `done` line, after the step that failed;
# install.sh's exit code says it failed. Steps print nothing outside install.sh
# (MM_INSTALL_STEPS unset), so stack_up can mark one for mmctl too.
MM_STEP_IDS="check config download start owner verify"

# mm_step_label ID -- the words shown for a step.
mm_step_label() {
  case "$1" in
    check)    echo "Checking this server" ;;
    config)   echo "Preparing configuration" ;;
    download) echo "Downloading MatrixMedia and Matrix" ;;
    start)    echo "Starting services" ;;
    owner)    echo "Creating your owner account" ;;
    verify)   echo "Checking that everything works" ;;
    *)        echo "$1" ;;
  esac
}

# mm_step ID -- mark step ID as started: a log line, and a line in MM_PROGRESS_FILE if set.
mm_step() {
  [ "${MM_INSTALL_STEPS:-0}" = 1 ] || return 0
  local id="$1" n=0 total=0 s label
  for s in $MM_STEP_IDS; do
    total=$((total + 1))
    [ "$s" = "$id" ] && n=$total
  done
  label="$(mm_step_label "$id")"
  log "step $n/$total: $label"
  if [ -n "${MM_PROGRESS_FILE:-}" ]; then
    printf 'step\t%s\t%s\t%s\t%s\n' "$n" "$total" "$id" "$label" >> "$MM_PROGRESS_FILE"
  fi
  return 0
}

# _json_quote S -- S as a JSON string literal, quotes included (bootstrap.sh's _json_str
# escapes without them; the two once shared a name, and the later-sourced one won) (quotes, backslashes and control bytes escaped).
_json_quote() {
  local s="$1"
  s="${s//\\/\\\\}"; s="${s//\"/\\\"}"
  s="$(printf '%s' "$s" | tr -d '\000-\037')"
  printf '"%s"' "$s"
}

# write_install_result FILE DOMAIN OWNER TEMP_MODE DEMO PAYMENTS -- the summary a finished
# install leaves for whatever drove it (mode 0600). Addresses and the owner's Matrix ID;
# never a secret, only the file that holds a generated password.
write_install_result() {
  local f="$1" d="$2" u="$3" temp="$4" demo="$5" pay="$6"
  ( umask 077
    printf '{\n'
    printf '  "status": "ok",\n'
    printf '  "domain": %s,\n' "$(_json_quote "$d")"
    printf '  "console_url": %s,\n' "$(_json_quote "https://matrix.$d/_mm/dashboard/")"
    printf '  "studio_url": %s,\n' "$(_json_quote "https://matrix.$d/_mm/studio/")"
    printf '  "homeserver_url": %s,\n' "$(_json_quote "https://matrix.$d")"
    printf '  "call_url": %s,\n' "$(_json_quote "https://call.$d")"
    printf '  "owner": %s,\n' "$(_json_quote "@$u:$d")"
    printf '  "credentials_file": %s,\n' "$(_json_quote "$MM_ROOT/admin.credentials")"
    printf '  "temporary": %s,\n' "$([ "$temp" = true ] && echo true || echo false)"
    printf '  "demo_payments": %s,\n' "$([ "$demo" = true ] && echo true || echo false)"
    printf '  "payments_on": %s\n' "$([ "$pay" = true ] && echo true || echo false)"
    printf '}\n'
  ) > "$f"
  chmod 600 "$f"
}
