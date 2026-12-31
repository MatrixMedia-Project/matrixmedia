load helper

# docs/install-agent.md tells an AI agent what to expect, and to stop at anything else. It
# had drifted: 14 containers where the compose file starts 16, and services it never named.
# Every release updates the guide by hand, with all features of the release; its release line
# is changed last. So a release that forgets the guide fails here.

setup() {
  GUIDE="$DEPLOY_ROOT/../docs/install-agent.md"
  COMPOSE="$DEPLOY_ROOT/docker-compose.tmpl.yml"
}

# services PROFILE -- the compose services of that profile ("" = those that always run).
services() {
  awk -v want="$1" '
    function out() { if (name != "" && prof == want) print name }
    /^services:/ { on = 1; next }
    on && /^[a-z]/ { out(); name = ""; on = 0 }
    on && /^  [a-z][a-z0-9_-]*:[ ]*$/ { out(); name = $1; sub(/:$/, "", name); prof = "" }
    on && /^    profiles:/ { prof = $0; gsub(/.*\["?|"?\].*/, "", prof) }
    END { out() }' "$COMPOSE"
}

@test "the agent guide is for the release this tree installs" {
  want="$(sed -n 's/^MM_VERSION=//p' "$DEPLOY_ROOT/versions.env")"
  [ -n "$want" ]
  run sed -n 's/^> \*\*Release: \([0-9.]*[0-9]\)\.\*\*.*/\1/p' "$GUIDE"
  [ "$output" = "$want" ]
  grep -qF "Every feature of release $want," "$GUIDE"
}

@test "the agent guide expects as many containers as an install starts" {
  always="$(services "" | wc -l | tr -d ' ')"
  demo="$(services demo | wc -l | tr -d ' ')"
  [ "$always" -gt 10 ]
  [ "$demo" -gt 0 ]
  grep -qF "($always containers; $((always + demo)) with --demo)" "$GUIDE"
}

@test "the agent guide names every service in its logs row" {
  row="$(grep -F 'mmctl logs <service>' "$GUIDE" | grep -F 'Services:')"
  [ -n "$row" ]
  for s in $(services "") $(services demo); do
    printf '%s' "$row" | grep -qE "[\` ]$s[\` ]" || { echo "missing: $s"; false; }
  done
}

@test "the agent guide opens every port range the compose file publishes" {
  ranges="$(grep -oE '"[0-9]+-[0-9]+:[0-9]+-[0-9]+/udp"' "$COMPOSE" | sed 's/^"//; s/:.*//' | sort -u)"
  [ -n "$ranges" ]
  for r in $ranges; do
    grep -qF "${r%-*}–${r#*-}" "$GUIDE" || { echo "missing: $r"; false; }
  done
}
