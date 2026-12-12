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
