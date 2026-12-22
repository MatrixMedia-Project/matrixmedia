load helper
# The setups for people who do not use the installer: examples/selfhost and the manual guide.
setup() { R="$DEPLOY_ROOT/.."; EX="$R/examples/selfhost"; G="$R/docs/deploy-poc.md"; }

@test "no compose file starts mm-switch or mm-core with an empty switch secret" {
  # An empty secret means that mm-switch lets every request through.
  [ "$(grep -c 'MM_SWITCH_AUTH_SECRET: \${MM_SWITCH_AUTH_SECRET:?' "$DEPLOY_ROOT/docker-compose.tmpl.yml")" -eq 2 ]
  [ "$(grep -c 'MM_SWITCH_AUTH_SECRET: \${MM_SWITCH_AUTH_SECRET:?' "$EX/docker-compose.example.yml")" -eq 2 ]
  [ "$(grep -c 'MM_SWITCH_AUTH_SECRET: "\${MM_SWITCH_SECRET:?' "$G")" -eq 2 ]
}

@test "docker compose refuses the self-host example until the switch secret is set" {
  docker compose version >/dev/null 2>&1 || skip "docker compose not installed"
  cp "$EX/docker-compose.example.yml" "$EX/.env.example" "$BATS_TEST_TMPDIR/"; cd "$BATS_TEST_TMPDIR"
  run docker compose -f docker-compose.example.yml --env-file .env.example config -q
  [ "$status" -ne 0 ]; [[ "$output" == *MM_SWITCH_AUTH_SECRET* ]] || false
  sed 's/^MM_SWITCH_AUTH_SECRET=$/MM_SWITCH_AUTH_SECRET=x/' .env.example > .env
  docker compose -f docker-compose.example.yml --env-file .env config -q
}

@test "the Kubernetes example gives mm-switch its secret from a Secret" {
  k8s="$(sed -n '/^### Kubernetes/,/^### AWS/p' "$G")"
  sw="$(sed -n '/name: mm-switch$/,$p' <<<"$k8s")"
  grep -A4 'name: MM_SWITCH_AUTH_SECRET' <<<"$sw" | grep -q 'secretKeyRef'
}

@test "the list of viewers needs a login in every example" {
  grep -q 'MM_SWITCH_PRIVATE_VIEWER_LIST: "true"' "$EX/docker-compose.example.yml"
  grep -q 'MM_SWITCH_PRIVATE_VIEWER_LIST: "true"' "$G"
  sed -n '/^### Kubernetes/,/^### AWS/p' "$G" | grep -A1 'name: MM_SWITCH_PRIVATE_VIEWER_LIST' | grep -q 'value: "true"'
}

@test "the manual guide uses the released images, Postgres, and a health check without login" {
  v="$(sed -n 's/^MM_VERSION=//p' "$DEPLOY_ROOT/versions.env")"; s="$(sed -n 's/^MM_SWITCH_VERSION=//p' "$DEPLOY_ROOT/versions.env")"
  [ "$(grep -c "image: ghcr.io/matrixmedia-project/matrixmedia-mm-core:$v$" "$G")" -eq 2 ]
  [ "$(grep -c "image: ghcr.io/matrixmedia-project/matrixmedia-mm-switch:$s$" "$G")" -eq 2 ]
  ! grep -qE 'image: argiad/|sqlite:' "$G" || false
  grep -q 'MM_DATABASE_URL: "postgresql://' "$G"
  ! sed -n '/readinessProbe/,/port:/p' "$G" | grep -q '/_mm/admin' || false
}
