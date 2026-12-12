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
