#!/usr/bin/env bash
set -euo pipefail
: "${MM_ROOT:=/opt/mm}"
HERE="$(cd "$(dirname "${BASH_SOURCE[0]:-}")" && pwd)"

# `curl …/install.sh | sudo bash` runs this text with no file behind it, so there is
# no deploy/ beside it to source lib/*.sh from. Fetch the repo (main = the latest
# release, or MM_DEPLOY_REF=<tag|branch>) into $MM_ROOT/src and finish the run from
# that copy. It is kept, not a temp dir: mmctl is installed as a symlink into it, and
# --build compiles from it. One compound command, so a truncated download runs none
# of it.
if [ ! -f "$HERE/lib/common.sh" ]; then
  ref="${MM_DEPLOY_REF:-main}"
  url="https://github.com/MatrixMedia-Project/matrixmedia/archive/$ref.tar.gz"
  echo "[mm] piped run, no deploy/ beside install.sh: fetching $url" >&2
  { mkdir -p "$MM_ROOT" && chmod 700 "$MM_ROOT" && rm -rf "$MM_ROOT/src.new" && mkdir "$MM_ROOT/src.new"; } \
    || { echo "[mm] ERROR: cannot write $MM_ROOT (run as root: curl … | sudo bash)" >&2; exit 1; }
  curl -fsSL -o "$MM_ROOT/src.tar.gz" "$url" \
    || { echo "[mm] ERROR: could not download $url (check MM_DEPLOY_REF and network)" >&2; exit 1; }
  tar -xzf "$MM_ROOT/src.tar.gz" --strip-components=1 -C "$MM_ROOT/src.new" \
    || { echo "[mm] ERROR: could not unpack $url" >&2; exit 1; }
  printf '%s\n' "$ref" > "$MM_ROOT/src.new/.deploy-ref"   # no .git here: `mmctl version` reads this
  rm -rf "$MM_ROOT/src" "$MM_ROOT/src.tar.gz" && mv "$MM_ROOT/src.new" "$MM_ROOT/src"
  # Piped, stdin is the rest of this script's text: don't hand it to the re-run.
  if [ -t 0 ]; then exec bash "$MM_ROOT/src/deploy/install.sh" "$@"; fi
  exec bash "$MM_ROOT/src/deploy/install.sh" "$@" </dev/null
fi

for f in common preflight dns secrets render up smoke bootstrap backup refresh build wizard landing; do
  # shellcheck disable=SC1090
  source "$HERE/lib/$f.sh"
done

DRY=0; DOMAIN=""; EMAIL=""; SUBDOMAIN=""; DEMO=false; NONINT=0; NODOMAIN=0
ADMIN_USER=""; BUILD_NATIVE=false; WIZARD=0; NONINT_FLAG=0
# The owner password may come from the environment instead of --admin-pass, which every
# local user can read in `ps`; the guided setup hands it over this way. Read once and
# dropped, so no child (docker compose interpolates its environment) inherits it.
ADMIN_PASS="${MM_ADMIN_PASS:-}"; unset MM_ADMIN_PASS
while [ $# -gt 0 ]; do case "$1" in
  --dry-run) DRY=1;; --domain) DOMAIN="$2"; shift;; --email) EMAIL="$2"; shift;;
  --dns-token) die "--dns-token/DNS-01 is not implemented yet (tracked for P2 vendor-DNS). Omit the flag; HTTP-01 requires your A records to exist first.";; --vendor-subdomain) SUBDOMAIN="$2"; shift;;
  --admin-user) ADMIN_USER="$2"; shift;; --admin-pass) ADMIN_PASS="$2"; shift;;
  --support-email) MM_SUPPORT_EMAIL="$2"; shift;;
  --demo) DEMO=true;; --non-interactive) NONINT=1; NONINT_FLAG=1;; --no-domain) NODOMAIN=1;;
  --build) BUILD_NATIVE=true;; --wizard) WIZARD=1;;
  -h|--help) echo "usage: install.sh [--wizard] | --domain D --email E [--admin-user U --admin-pass P] [--support-email E] [--dns-token T (not yet implemented)] [--vendor-subdomain S] [--demo] [--no-domain] [--non-interactive] [--build] [--dry-run]"
             echo "With no --domain/--no-domain at a terminal, a guided setup asks for everything (--wizard forces it)."; exit 0;;
  *) die "unknown arg $1";; esac; shift; done

# curl|bash leaves stdin attached to the script text, not a keyboard: any read
# would silently eat our own source. No TTY on stdin => behave as --non-interactive.
[ -t 0 ] || NONINT=1

# --no-domain synthesizes its own DOMAIN; combining it with an explicit --domain
# or --vendor-subdomain is a contradictory request. This only needs the parsed
# args (no PUBLIC_IP yet), so check it before the dry-run early-exit — a dry run
# should catch a conflicting argv, not just silently parse past it.
if [ "$NODOMAIN" -eq 1 ]; then
  [ -z "$DOMAIN$SUBDOMAIN" ] || die "--no-domain conflicts with --domain/--vendor-subdomain"
fi
# The front page at https://matrix.<domain>/ shows this address as the server's contact
# (lib/landing.sh), so it goes into HTML as written: only a plain address is accepted.
if [ -n "${MM_SUPPORT_EMAIL:-}" ]; then
  landing_valid_email "$MM_SUPPORT_EMAIL" || die "--support-email '$MM_SUPPORT_EMAIL' is not an email address"
fi

if [ -n "${MM_BACKUP_COPY_CMD:-}" ]; then
  copy_cmd_valid "$MM_BACKUP_COPY_CMD" || die "MM_BACKUP_COPY_CMD='$MM_BACKUP_COPY_CMD' must be the full path of a program, without arguments (put a longer command into a script)"
fi

if [ "$DRY" -eq 1 ]; then log "dry-run OK (libs sourced, args parsed: domain=$DOMAIN demo=$DEMO)"; exit 0; fi

# Guided setup (lib/wizard.sh): a run with no --domain/--no-domain/--vendor-subdomain, by a
# person at a terminal, asks its questions there and then runs this script again with the
# answers as ordinary flags. --non-interactive, any of those flags, or no terminal at all
# (cloud-init, CI, ssh without a tty) keeps the flags-only path exactly as it was.
if [ "$WIZARD" -eq 1 ] || wizard_wanted "$NONINT_FLAG" "$DOMAIN$SUBDOMAIN" "$NODOMAIN"; then
  run_wizard; exit $?
fi
# Read before this run writes admin.credentials, its last file.
FIRST_INSTALL=1; if install_completed; then FIRST_INSTALL=0; fi
MM_INSTALL_STEPS=1   # announce steps (lib/common.sh: mm_step); MM_PROGRESS_FILE gets them too

[ "$(id -u)" -eq 0 ] || die "run as root"
mkdir -p "$MM_ROOT"; chmod 700 "$MM_ROOT"     # host-side guard: rendered configs hold secrets
start_run "install.sh"        # not beside an mmctl run that works on the same files (lib/refresh.sh)
# Ad media (internal spec 2026-10-11 §5.10): private uploads/originals/work (0750), and the
# public dir mm-web serves (0755: nginx reads it under its own uid). 100:101 is the image's
# `matrixmedia` system user, which both mm-core and mm-media-worker run as.
install -d -m 0750 -o 100 -g 101 "$MM_ROOT/ad-media" "$MM_ROOT/ad-media/incoming" \
    "$MM_ROOT/ad-media/sources" "$MM_ROOT/ad-media/work"
mkdir -p "$MM_ROOT/web"
install -d -m 0755 -o 100 -g 101 "$MM_ROOT/web/ads" "$MM_ROOT/web/ads/r"
# The domain is known before preflight, except --no-domain's, which is derived from the
# PUBLIC_IP preflight finds. preflight needs it for the AAAA check.
if [ -n "$SUBDOMAIN" ]; then DOMAIN="$SUBDOMAIN.matrixmedia.app"; fi
mm_step check
preflight "$DOMAIN"
# Before anything below changes the install: a re-run over a completed install is an
# upgrade (main is the newest release), and the backup is its only way back.
preinstall_backup
mm_step config
remember_rendered     # before the templates it needs are replaced
# A copy that breaks off leaves a mix of two releases, which `mmctl upgrade` must not use.
mkdir -p "$MM_ROOT/templates"; echo incomplete > "$MM_ROOT/templates/.release"
cp -r "$HERE/templates" "$MM_ROOT/"; cp "$HERE/docker-compose.tmpl.yml" "$MM_ROOT/"
cp "$HERE/versions.env" "$MM_ROOT/"   # the pinned image set; passed to compose ahead of .env
# The release these templates are of: `mmctl upgrade` renders them only for its own images.
sed -n 's/^MM_VERSION=//p' "$HERE/versions.env" | head -1 > "$MM_ROOT/templates/.release"
MM_TEMP_MODE=false
if [ "$NODOMAIN" -eq 1 ]; then
  DOMAIN="$(sslip_domain "$PUBLIC_IP")"; MM_TEMP_MODE=true
  [ -n "$EMAIL" ] || EMAIL="temp@$DOMAIN"
  warn "TEMP MODE: $DOMAIN is a THROWAWAY identity (self-signed TLS, no federation). Claiming a real domain later means a fresh install."
fi
[ -n "$DOMAIN" ] || die "domain required (--domain or --vendor-subdomain)"
[ -n "$EMAIL" ]  || die "email required (--email)"

# Converging re-run: carry forward operator-edited keys the heredoc below would
# otherwise clobber. An already-exported process env value always wins over what's
# on disk — check that FIRST so an explicit re-run override isn't silently
# overwritten by stale state from a previous install.
#
# The Stripe keys and MM_DEMO_MODE written below are first-start seeds for mm-core's
# dashboard settings (deploy/docs/settings.md): mm-core copies them into its database
# the first time it starts with them (the two keys once MM_SETTINGS_ENCRYPTION_KEY,
# generated below, is set and they are non-empty) and from then on ignores their .env
# values. So for mm-core, rewriting them here changes nothing once it has stored them;
# they are still written as the values mm-core falls back to when it cannot use the
# stored ones: in safe mode (the break-glass MM_SETTINGS_SAFE_MODE=1, or automatic when a
# stored value is invalid) and for a stored secret it cannot decrypt. MM_DEMO_MODE
# keeps one .env-only job: it selects the compose demo profile (mm-fakestripe; LNbits too, which no longer backs tips),
# and --demo also sets MM_ALLOW_MOCK and MM_STRIPE_API_BASE, which the dashboard cannot
# edit and which stay .env-managed.
if [ -f "$MM_ROOT/.env" ]; then
  log "re-run: MM_STRIPE_SECRET_KEY, MM_STRIPE_WEBHOOK_SECRET, MM_STRIPE_CONNECT_WEBHOOK_SECRET and MM_DEMO_MODE are rewritten into .env as first-start seeds only; once mm-core has stored them, change them in Operator Console → System → Settings (see deploy/docs/settings.md)"
  for k in MM_STRIPE_SECRET_KEY MM_STRIPE_WEBHOOK_SECRET MM_STRIPE_CONNECT_WEBHOOK_SECRET MM_STRIPE_CONNECT_MODE MM_RETENTION_ENABLED MM_BACKUP_KEEP_DAYS \
           MM_BACKUP_KEEP_MEDIA MM_BACKUP_COPY_CMD MM_BACKUP_NIGHTLY MM_LIVE_ENGINE_CPUS \
           MM_RETENTION_MIN_LIFETIME MM_RETENTION_MAX_LIFETIME \
           MM_REGISTRY MM_VERSION MM_SWITCH_VERSION MM_FLEET_RUNNER MM_BIND_IP \
           MM_MEDIA_WORKER MM_MEDIA_WORKER_ORPHAN_DELETE MM_SUPPORT_EMAIL; do
    [ -z "${!k:-}" ] || continue
    v="$(read_secret "$k" "$MM_ROOT/.env")"; [ -n "$v" ] && export "$k=$v"
  done
fi
# The contact address the front page shows: --support-email (kept in .env across re-runs),
# else the Let's Encrypt address. Checked before anything below changes the install.
SUPPORT_EMAIL="${MM_SUPPORT_EMAIL:-$EMAIL}"
landing_valid_email "$SUPPORT_EMAIL" \
  || die "the front page would show '$SUPPORT_EMAIL' as this server's contact address, which is not a plain email address: pass --support-email you@example.com"
# --demo: mm-fakestripe accepts any sk_test_ key and signs its webhooks with the same whsec_
# mm-core verifies, so throwaway values make demo payments work end to end. A re-run keeps
# them (read back above). A real install without keys starts with payments off.
if [ "$DEMO" = true ]; then
  : "${MM_STRIPE_SECRET_KEY:=sk_test_demo_$(openssl rand -hex 12)}"
  : "${MM_STRIPE_WEBHOOK_SECRET:=whsec_demo_$(openssl rand -hex 24)}"
  : "${MM_STRIPE_CONNECT_WEBHOOK_SECRET:=whsec_demo_$(openssl rand -hex 24)}"
fi
PAYMENTS="${MM_MONETIZATION_ENABLED:-$(payments_seed "${MM_STRIPE_SECRET_KEY:-}" "${MM_STRIPE_WEBHOOK_SECRET:-}" "${MM_STRIPE_CONNECT_WEBHOOK_SECRET:-}")}"
# Who is told when somebody reports something: the owner of this server, by the bot in a private
# room, and by email once a mail server is entered (Operator Console → System → Settings). Seeds for
# the first start, like the Stripe lines. On a re-run the owner is the one on file.
REPORTS_TO="${ADMIN_USER:-$(sed -n 's/^owner_user=//p' "$MM_ROOT/admin.credentials" 2>/dev/null | head -1 || true)}"
REPORTS_TO="${MM_REPORTS_NOTIFY_ACCOUNTS:-${REPORTS_TO:+@$REPORTS_TO:$DOMAIN}}"
REPORTS_MAIL="${MM_REPORTS_NOTIFY_EMAILS:-$EMAIL}"
[ "$REPORTS_MAIL" != "temp@$DOMAIN" ] || REPORTS_MAIL=""   # no real address in temp mode
cat > "$MM_ROOT/.env" <<EOF
MM_ROOT=$MM_ROOT
MM_DOMAIN=$DOMAIN
MM_PUBLIC_IP=$PUBLIC_IP
ACME_EMAIL=$EMAIL
MM_REPORTS_NOTIFY_ACCOUNTS=$REPORTS_TO
MM_REPORTS_NOTIFY_EMAILS=$REPORTS_MAIL
MM_DEMO_MODE=$DEMO
MM_TEMP_MODE=$MM_TEMP_MODE
MM_ALLOW_MOCK=$DEMO
MM_STRIPE_API_BASE=$([ "$DEMO" = true ] && echo http://mm-fakestripe:8787/ || echo https://api.stripe.com/)
MM_STRIPE_SECRET_KEY=${MM_STRIPE_SECRET_KEY:-}
MM_STRIPE_WEBHOOK_SECRET=${MM_STRIPE_WEBHOOK_SECRET:-}
MM_STRIPE_CONNECT_WEBHOOK_SECRET=${MM_STRIPE_CONNECT_WEBHOOK_SECRET:-}
MM_STRIPE_CONNECT_MODE=${MM_STRIPE_CONNECT_MODE:-direct}
MM_MONETIZATION_ENABLED=$PAYMENTS
MM_RETENTION_ENABLED=${MM_RETENTION_ENABLED:-false}
MM_RETENTION_MIN_LIFETIME=${MM_RETENTION_MIN_LIFETIME:-1d}
MM_RETENTION_MAX_LIFETIME=${MM_RETENTION_MAX_LIFETIME:-90d}
EOF
# Image pins live in versions.env, which compose reads BEFORE .env. Do not restate them
# here: .env wins, so writing a stale MM_VERSION into it silently overrides the pinned set
# (which is exactly what happened — .env carried MM_REGISTRY=ghcr.io/matrixmedia,
# which is not the project's account, and MM_VERSION=0.8.1). Only an operator's EXPLICIT override is
# persisted.
for v in MM_REGISTRY MM_VERSION MM_SWITCH_VERSION MM_FLEET_RUNNER MM_BIND_IP \
         MM_BACKUP_KEEP_MEDIA MM_BACKUP_COPY_CMD MM_BACKUP_NIGHTLY MM_LIVE_ENGINE_CPUS \
         MM_MEDIA_WORKER MM_MEDIA_WORKER_ORPHAN_DELETE MM_SUPPORT_EMAIL MM_BACKUP_KEEP_DAYS; do
  [ -n "${!v:-}" ] && echo "$v=${!v}" >> "$MM_ROOT/.env"
done

# vendor subdomains are pre-pointed at us; BYO-domain must resolve + picks TLS mode
[ -z "$SUBDOMAIN" ] && dns_gate "$DOMAIN" "$PUBLIC_IP" ""
echo "MM_TLS_MODE=${MM_TLS_MODE:-http01}" >> "$MM_ROOT/.env"

# --build (cutover NEW box): build all first-party images natively from this
# development checkout, then run the stack from the host-built tags (stack_up
# skips the registry pull via MM_BUILD_NATIVE). Third-party images still pull
# at the versions.env pins. No save/load tarballs cross hosts — see
# deploy/docs/native-build.md.
if [ "$BUILD_NATIVE" = true ]; then
  export MM_BUILD_NATIVE=true
  build_firstparty "$HERE/.."
fi
generate_secrets
write_secret_files
render_templates
# Idempotent ownership+mode enforcement AFTER rendering (render_templates writes
# the password-bearing mm-postgres-init.sql with the default umask), then fail
# closed: a secret file left world-readable aborts here, before any container
# starts.
enforce_secret_perms
assert_secret_perms
# Linked before anything can fail: the failure messages from here on say "run: mmctl …".
ln -sf "$HERE/mmctl" /usr/local/bin/mmctl
# The front page at https://matrix.$DOMAIN/ (self_smoke wants 200 there). Never overwrites
# an operator's own site; refreshes the copy an earlier run wrote.
seed_landing "$HERE/landing" "$DOMAIN" "$SUPPORT_EMAIL" \
  || die "could not put the front page into $MM_ROOT/web/landing (see above)"
mm_step download   # stack_up marks `start` once the images are in
stack_up matrixmedia

# bootstrap: provision the OWNER's admin account (so the server owner logs into
# their deployment with the username/password they choose — typically the same
# as their main-service login), capture a token, re-render mm-core env, restart.
# A re-run whose stored token still works keeps it and signs nobody in (lib/bootstrap.sh).
mm_step owner
bootstrap_owner "$DOMAIN"
unlimit_service_account "$DOMAIN"
render_templates
# Via compose_env_files, NOT a hand-rolled --env-file pair: this is the installer's LAST
# act, and re-creating mm-core without versions.env would recreate it from the compose
# template's inline default tag — un-pinning, at the finish line, the one service we most
# care about pinning.
compose_env_files
docker compose "${MM_ENV_FILES[@]}" \
   -f "$MM_ROOT/docker-compose.yml" -p matrixmedia up -d mm-core
# Traefik answers 502 for mm-core until it listens again, so probing straight after the
# recreate failed on every mm-core path of a stack that was fine seconds later.
wait_healthy matrixmedia 120 || die "mm-core did not become healthy after its restart; run: mmctl logs mm-core"
# mm-core runs on its own token now: an owner session it replaced can be signed out.
retire_old_admin_token "$DOMAIN"
wait_http "https://matrix.$DOMAIN/mm/v1/announcements/active" 200 30 || true

mm_step verify
# shellcheck disable=SC1091
source "$MM_ROOT/.env.secrets"
self_smoke "$DOMAIN" "${MM_ADMIN_TOKEN:-}"
# Record the owner login. Only persist the password if WE generated it; when the
# owner supplied their own we just note the username (their password is theirs).
# A re-run that kept the token changed nothing about the owner: keep the file as it is.
if [ "$OWNER_REUSED" -eq 1 ] && [ -f "$MM_ROOT/admin.credentials" ]; then
  log "kept $MM_ROOT/admin.credentials (the owner account is unchanged)"
elif [ "$GENERATED_PASS" -eq 1 ]; then
  printf 'owner_user=%s\nowner_pass=%s\nlogin=https://matrix.%s\nconsole=https://matrix.%s/_mm/dashboard/\n' "$ADMIN_USER" "$ADMIN_PASS" "$DOMAIN" "$DOMAIN" > "$MM_ROOT/admin.credentials"
else
  printf 'owner_user=%s\nowner_pass=(the password you chose)\nlogin=https://matrix.%s\nconsole=https://matrix.%s/_mm/dashboard/\n' "$ADMIN_USER" "$DOMAIN" "$DOMAIN" > "$MM_ROOT/admin.credentials"
fi
chmod 600 "$MM_ROOT/admin.credentials"
# The second render_templates above rewrote the password-bearing init.sql with
# the default umask: re-enforce (idempotent), then fail closed over everything
# the run wrote, bootstrap included.
enforce_secret_perms
assert_secret_perms
if [ "$PAYMENTS" = false ] && [ -n "${MM_STRIPE_SECRET_KEY:-}" ] && [ -n "${MM_STRIPE_WEBHOOK_SECRET:-}" ] && [ -z "${MM_STRIPE_CONNECT_WEBHOOK_SECRET:-}" ]; then
  warn "payments stay off: the Stripe keys are set but MM_STRIPE_CONNECT_WEBHOOK_SECRET is not. mm-core will not start with Stripe on and that secret missing. Create the Connect webhook endpoint (/_mm/webhooks/stripe/connect, api_version 2023-10-16), set MM_STRIPE_CONNECT_WEBHOOK_SECRET (at least 32 characters) in the environment and re-run the installer, or enter it in Operator Console → System → Settings → Monetization."
elif [ "$PAYMENTS" = false ]; then log "payments are off (no Stripe keys given). To take payments: Operator Console → System → Settings → Monetization, enter the Stripe secret key and the two webhook secrets (own account and Connect), turn payments on, then Apply & restart."; fi
[ "$MM_TEMP_MODE" = "true" ] && warn "TEMP install: expect a browser certificate warning; this server cannot federate and its identity is disposable."
install_nightly_job
[ -z "${MM_REPLACED_EDITS:-}" ] || warn "configuration files that were edited, or that mmctl has no record of, were replaced. Copy what you still need out of these, then delete them:$MM_REPLACED_EDITS"
# The machine-readable summary (lib/common.sh: the progress protocol). No secret in it:
# where the owner's password is kept, never the password.
write_install_result "$MM_ROOT/install-result.json" "$DOMAIN" "$ADMIN_USER" "$MM_TEMP_MODE" "$DEMO" "$PAYMENTS"
if [ -n "${MM_PROGRESS_FILE:-}" ]; then printf 'done\t%s\n' "$DOMAIN" >> "$MM_PROGRESS_FILE"; fi
# Not the bare https://matrix.$DOMAIN: that is the public front page (seed_landing above);
# owners sign in at the Operator Console.
log "DONE. Operator Console: https://matrix.$DOMAIN/_mm/dashboard/ (sign in as @$ADMIN_USER:$DOMAIN) | Matrix apps: homeserver https://matrix.$DOMAIN | calls: https://call.$DOMAIN | password: $MM_ROOT/admin.credentials | status: mmctl status"
