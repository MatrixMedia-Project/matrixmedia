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
