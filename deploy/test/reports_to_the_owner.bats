load helper
# The owner of a new server is told about reports without having to set anything.

setup() { export MM_ROOT; MM_ROOT="$(mktemp -d)"; }
teardown() { rm -rf "$MM_ROOT"; }

# seeds -- the two values, as install.sh works them out under its own shell options.
seeds() {
  sed -n '/^REPORTS_TO="\${ADMIN_USER/,/^\[ "\$REPORTS_MAIL" != /p' "$DEPLOY_ROOT/install.sh" > "$MM_ROOT/seeds.sh"
  bash -c "$(grep -m1 '^set -' "$DEPLOY_ROOT/install.sh")
    source '$MM_ROOT/seeds.sh'; echo \"to=\$REPORTS_TO mail=\$REPORTS_MAIL\""
}

@test "the owner that install.sh creates is told about reports" {
  export DOMAIN=example.org EMAIL=ana@example.com ADMIN_USER=ana
  run seeds; [ "$output" = "to=@ana:example.org mail=ana@example.com" ] || { echo "$output"; false; }
}

@test "a re-run takes the owner on file, and no owner at all stops nothing" {
  export DOMAIN=example.org EMAIL=ana@example.com ADMIN_USER=""
  run seeds; [ "$status" -eq 0 ]; [ "$output" = "to= mail=ana@example.com" ] || { echo "$output"; false; }
  printf 'owner_user=olga\nowner_pass=x\n' > "$MM_ROOT/admin.credentials"
  run seeds; [ "$output" = "to=@olga:example.org mail=ana@example.com" ] || { echo "$output"; false; }
}

@test "what the operator says wins, and the made-up address of a trial server gets no mail" {
  export DOMAIN=example.org EMAIL=temp@example.org ADMIN_USER=ana
  run seeds; [ "$output" = "to=@ana:example.org mail=" ] || { echo "$output"; false; }
  export MM_REPORTS_NOTIFY_ACCOUNTS=@team:example.org MM_REPORTS_NOTIFY_EMAILS=team@example.com
  run seeds; [ "$output" = "to=@team:example.org mail=team@example.com" ] || { echo "$output"; false; }
}

@test "both values reach .env and mm-core" {
  grep -qx 'MM_REPORTS_NOTIFY_ACCOUNTS=$REPORTS_TO' "$DEPLOY_ROOT/install.sh"
  grep -qx 'MM_REPORTS_NOTIFY_EMAILS=$REPORTS_MAIL' "$DEPLOY_ROOT/install.sh"
  grep -qF 'MM_REPORTS_NOTIFY_ACCOUNTS: ${MM_REPORTS_NOTIFY_ACCOUNTS:-}' "$DEPLOY_ROOT/docker-compose.tmpl.yml"
  grep -qF 'MM_REPORTS_NOTIFY_EMAILS: ${MM_REPORTS_NOTIFY_EMAILS:-}' "$DEPLOY_ROOT/docker-compose.tmpl.yml"
}
