load helper

setup() { setup_tmp; }
teardown() { teardown_tmp; }

fakestripe_svc() { sed -n '/^  mm-fakestripe:/,/^  [a-z-]*:$/p' "$DEPLOY_ROOT/docker-compose.tmpl.yml"; }

@test "mm-fakestripe keeps its state on a named volume" {
  svc="$(fakestripe_svc)"
  grep -qE '^\s+MM_FAKESTRIPE_STATE_FILE: /var/lib/mm-fakestripe/state.json$' <<<"$svc"
  grep -qE '^\s+- fakestripe-data:/var/lib/mm-fakestripe$' <<<"$svc"
  sed -n '/^volumes:/,/^networks:/p' "$DEPLOY_ROOT/docker-compose.tmpl.yml" | grep -qE '^  fakestripe-data:'
}

@test "mm-fakestripe stays internal: no published ports, no public router" {
  svc="$(fakestripe_svc)"
  run grep -qE '^\s+ports:' <<<"$svc"
  [ "$status" -ne 0 ]
  run grep -q 'traefik.enable=true' <<<"$svc"
  [ "$status" -ne 0 ]
  grep -qF -- '--providers.docker.exposedbydefault=false' "$DEPLOY_ROOT/docker-compose.tmpl.yml"
}

@test "the fakestripe image creates its state dir before dropping root" {
  df="$DEPLOY_ROOT/../infra/docker/Dockerfile.fakestripe"
  grep -qF 'install -d -o fakestripe -g fakestripe -m 0750 /var/lib/mm-fakestripe' "$df"
  awk '/install -d -o fakestripe/{a=NR} /^USER fakestripe/{u=NR} END{exit !(a && u && a<u)}' "$df"
}

# ── Connect events ───────────────────────────────────────────────────────────
# Events about creators' own (connected) accounts must reach mm-core's Connect endpoint,
# signed with the secret mm-core checks there; sent anywhere else they are refused and a
# direct-mode tip or subscription never completes.

mm_core_svc() { sed -n '/^  mm-core:/,/^  [a-z-]*:$/p' "$DEPLOY_ROOT/docker-compose.tmpl.yml"; }

@test "compose: the demo fake sends Connect events to mm-core's Connect endpoint with mm-core's secret" {
  svc="$(fakestripe_svc)"
  # Demo profile only: a real-money install never runs the fake.
  grep -qE '^\s+profiles: \["demo"\]$' <<<"$svc"
  # The URL is set only with a secret, so a stack whose .env has none keeps the fake's
  # platform-URL fallback instead of posting unsigned Connect events.
  grep -qE '^\s+MM_FAKESTRIPE_CONNECT_WEBHOOK_URL: \$\{MM_STRIPE_CONNECT_WEBHOOK_SECRET:\+http://mm-core:6167/_mm/webhooks/stripe/connect\}$' <<<"$svc"
  fake_secret="$(sed -nE 's/^ +MM_FAKESTRIPE_CONNECT_WEBHOOK_SECRET: (.+)$/\1/p' <<<"$svc")"
  core_secret="$(mm_core_svc | sed -nE 's/^ +MM_STRIPE_CONNECT_WEBHOOK_SECRET: (.+)$/\1/p')"
  [ "$fake_secret" = '${MM_STRIPE_CONNECT_WEBHOOK_SECRET:-}' ]
  [ "$core_secret" = "$fake_secret" ]
}

ALLINONE="$DEPLOY_ROOT/../infra/docker/allinone/mm-allinone.sh"

# _allinone CODE -- run CODE in bash with mm-allinone.sh's functions (everything above its
# dispatch), its data dir in the test's temp dir, and a gosu stand-in that prints the
# environment a process wrapper would exec its program with.
_allinone() {
  mkdir -p "$MM_ROOT/bin" "$MM_ROOT/data/mm-core"
  printf '#!/bin/sh\nenv\n' >"$MM_ROOT/bin/gosu"
  chmod +x "$MM_ROOT/bin/gosu"
  PATH="$MM_ROOT/bin:$PATH" bash -c '
    eval "$(sed "/^case \${1:-start} in/,\$d" "$1")"
    DATA=$2/data SECRETS=$2/data/secrets.env
    eval "$3"' _ "$ALLINONE" "$MM_ROOT" "$1"
}

@test "all-in-one: the first start, and the next start of an older volume, generate a Connect secret" {
  run _allinone 'ensure_secrets 2>/dev/null; sed -n "s/^MM_STRIPE_CONNECT_WEBHOOK_SECRET=//p" "$SECRETS"'
  [ "$status" -eq 0 ]
  [ "${#output}" -ge 32 ]
  # A volume from before the secret existed gets one; a second start keeps it.
  printf 'MM_STRIPE_WEBHOOK_SECRET=whsec_old\n' >"$MM_ROOT/data/secrets.env"
  run _allinone 'ensure_secrets; first=$(grep "^MM_STRIPE_CONNECT_WEBHOOK_SECRET=" "$SECRETS")
    ensure_secrets; [ "$(grep "^MM_STRIPE_CONNECT_WEBHOOK_SECRET=" "$SECRETS")" = "$first" ]
    grep -c "^MM_STRIPE_CONNECT_WEBHOOK_SECRET=whsec_" "$SECRETS"'
  [ "$status" -eq 0 ]
  [ "$output" = 1 ]
  grep -qx 'MM_STRIPE_WEBHOOK_SECRET=whsec_old' "$MM_ROOT/data/secrets.env"
}

@test "all-in-one: the fake posts Connect events to mm-core with the Connect secret mm-core gets" {
  _allinone 'ensure_secrets 2>/dev/null'
  run _allinone 'run_fakestripe'
  [ "$status" -eq 0 ]
  grep -qx 'MM_FAKESTRIPE_CONNECT_WEBHOOK_URL=http://127.0.0.1:6167/_mm/webhooks/stripe/connect' <<<"$output"
  fake_secret="$(sed -n 's/^MM_FAKESTRIPE_CONNECT_WEBHOOK_SECRET=//p' <<<"$output")"
  run _allinone 'MM_SYNAPSE_ADMIN_TOKEN=t MM_PUBLIC_URL=http://h:8008 MM_SERVER_NAME=h
    MM_DEMO_MODE=true; http_ok() { :; }; run_mm_core'
  [ "$status" -eq 0 ]
  core_secret="$(sed -n 's/^MM_STRIPE_CONNECT_WEBHOOK_SECRET=//p' <<<"$output")"
  [ "${#core_secret}" -ge 32 ]
  [ "$fake_secret" = "$core_secret" ]
}

# ── fakestripe-seed ──────────────────────────────────────────────────────────
# docker stand-in, switching on the container name ($3 of `exec -i <name> ...`): mm-core's
# Postgres prints two seed lines, the fake answers 409 for sub_fakeB and STUB_CODE (201) else.
_stub_docker() {
  docker() {
    echo "$*" >> "$BATS_TEST_TMPDIR/docker.log"
    case "$3" in
      matrixmedia-mm-postgres-1)
        cat > /dev/null
        echo 'sub_fakeA {"id" : "sub_fakeA"}'
        echo 'sub_fakeB {"id" : "sub_fakeB"}' ;;
      matrixmedia-mm-fakestripe-1)
        if grep -q sub_fakeB; then printf 409; else printf '%s' "${STUB_CODE:-201}"; fi ;;
    esac
  }
}
_load_fakestripe() { source "$DEPLOY_ROOT/lib/common.sh"; source "$DEPLOY_ROOT/lib/fakestripe.sh"; }

@test "fakestripe_seed_sql reads only fake ids, cancelled rows included" {
  _load_fakestripe
  run fakestripe_seed_sql
  [ "$status" -eq 0 ]
  [[ "$output" == *"LIKE 'sub\\_fake%'"* ]] || false
  [[ "$output" == *"status IN ('active', 'past_due', 'incomplete', 'cancelled')"* ]] || false
  [[ "$output" == *"WHEN 'cancelled' THEN 'canceled'"* ]] || false
  [[ "$output" != *renew* ]] || false
}

@test "fakestripe_seed adopts new rows and counts existing ones" {
  _load_fakestripe; _stub_docker
  run fakestripe_seed
  [ "$status" -eq 0 ]
  [[ "$output" == *"sub_fakeA 201"* ]] || false
  [[ "$output" == *"sub_fakeB 409"* ]] || false
  [[ "$output" == *"seeded=1 existing=1 failed=0"* ]] || false
  grep -qE 'exec -i matrixmedia-mm-fakestripe-1 curl .*http://127.0.0.1:8787/_mm/seed_subscription' "$BATS_TEST_TMPDIR/docker.log"
}

@test "fakestripe_seed fails when the fake refuses a row" {
  _load_fakestripe; _stub_docker
  STUB_CODE=500 run fakestripe_seed
  [ "$status" -eq 1 ]
  [[ "$output" == *"seeded=0 existing=1 failed=1"* ]] || false
}

@test "mmctl usage lists fakestripe-seed" {
  run bash "$DEPLOY_ROOT/mmctl"
  [[ "$output" == *fakestripe-seed* ]] || false
}
