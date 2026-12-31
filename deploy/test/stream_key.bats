load helper

# OBS sends a stream key to mm-switch, which asks mm-core whose key it is. Without
# MM_CORE_INTERNAL_URL it refuses every such stream with 502. No setup in this repository
# set it, and nothing noticed: only the stage server had it, added by hand.

ROOT="$DEPLOY_ROOT/.."

# service FILE NAME -- the lines of that compose service, comments removed.
service() { awk -v n="$2" '$0 ~ "^  "n":[ ]*$" {on=1; next} on && /^ ? ?[^ #]/ {exit} on' "$1" | sed 's/ *#.*//'; }

@test "every setup tells mm-switch where to check a stream key" {
  local f
  for f in deploy/docker-compose.tmpl.yml examples/selfhost/docker-compose.example.yml; do
    service "$ROOT/$f" mm-switch | grep -qE '^ +MM_CORE_INTERNAL_URL: +"?http://mm-core:6167"?$' || { echo "not in $f"; false; }
  done
  # The guide's compose file is one block of a document.
  awk '/^```yaml/{b=""; on=1; next} /^```/{if (b ~ /\n  mm-switch:/) {printf "%s", b; exit} on=0} on{b=b"\n"$0}' "$ROOT/docs/deploy-poc.md" > "$BATS_TEST_TMPDIR/guide.yml"
  service "$BATS_TEST_TMPDIR/guide.yml" mm-switch | grep -qE '^ +MM_CORE_INTERNAL_URL: +"http://mm-core:6167"$'
  sed -n '/^run_mm_switch()/,/^}/p' "$ROOT/infra/docker/allinone/mm-allinone.sh" | grep -qF 'MM_CORE_INTERNAL_URL=http://127.0.0.1:6167'
}

@test "mm-switch sends the token that mm-core wants for it" {
  # Both read MM_ALERT_WEBHOOK_TOKEN. Set for mm-core only, every stream key would be refused.
  service "$ROOT/deploy/docker-compose.tmpl.yml" mm-core | grep -qF 'MM_ALERT_WEBHOOK_TOKEN: ${MM_ALERT_WEBHOOK_TOKEN:-}'
  service "$ROOT/deploy/docker-compose.tmpl.yml" mm-switch | grep -qF 'MM_CORE_INTERNAL_TOKEN: ${MM_ALERT_WEBHOOK_TOKEN:-}'
  sed -n '/^run_mm_switch()/,/^}/p' "$ROOT/infra/docker/allinone/mm-allinone.sh" | grep -qF 'MM_CORE_INTERNAL_TOKEN=${MM_ALERT_WEBHOOK_TOKEN:-}'
}
