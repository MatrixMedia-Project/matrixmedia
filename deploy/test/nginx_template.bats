load helper
# The mm-web nginx template: every directory-style /_mm/<name>/ location must also
# answer the bare /_mm/<name> (a 301 to the slash form) — otherwise typing the path
# without the slash is a 404 — and redirects must stay relative, because behind
# Traefik's TLS nginx sees plain http and would send clients to http://.

TEMPLATE="$DEPLOY_ROOT/templates/nginx.tmpl.conf"

@test "every /_mm/<name>/ location has a bare-path redirect" {
  missing=""
  for name in $(sed -En 's#^    location (\^~ )?/_mm/([a-z0-9_-]*)/ \{.*#\2#p' "$TEMPLATE"); do
    grep -qF "location = /_mm/${name} { return 301 /_mm/${name}/; }" "$TEMPLATE" \
      || missing="$missing $name"
  done
  [ -z "$missing" ] || { echo "no bare-path redirect for:$missing"; return 1; }
}

@test "the template finds the SPA locations it checks (guard is not vacuous)" {
  n="$(grep -cE '^    location (\^~ )?/_mm/[a-z0-9_-]*/ \{' "$TEMPLATE")"
  [ "$n" -ge 10 ]
  # the ad locations carry ^~, so they are only checked because the pattern allows it
  sed -En 's#^    location (\^~ )?/_mm/([a-z0-9_-]*)/ \{.*#\2#p' "$TEMPLATE" | grep -qx ads
}

@test "redirects are relative (absolute_redirect off)" {
  grep -q '^    absolute_redirect off;$' "$TEMPLATE"
}

# What nginx really answers is tested in recordings_nginx.bats, which needs docker. This is
# the part that can be seen in the text: both files have the check, and they agree.
@test "both nginx files ask mm-core before they send a recording, with the same rules" {
  _rec() { sed -nE '/^ *location \^~ \/_mm\/recordings\/ \{/,/^ *location (=|\^~) \/_mm_recording_check \{/p' "$1" \
    | sed -E 's/^ *//' | grep -E '^(return|location ~|auth_request|set |types|default_type|add_header|autoindex)'; }
  web="$(_rec "$TEMPLATE")"
  grep -qx 'auth_request /_mm_recording_check;' <<<"$web"
  grep -qx 'return 404;' <<<"$web"
  [ "$web" = "$(_rec "$DEPLOY_ROOT/../infra/docker/allinone/nginx.conf")" ]
}

@test "both nginx files ask mm-core in the same way, and keep only a yes, for a minute" {
  # up to the first closing brace: mm-web's file has a second way to find mm-core after it
  _check() {
    grep -A1 -E '^ *proxy_cache_path ' "$1" | sed -E 's/^ *//'
    sed -nE '/^ *location (=|\^~) \/_mm_recording_check \{/,/^ *\}/p' "$1" | sed -E 's/^ *//' | grep '^proxy_' | sort
  }
  web="$(_check "$TEMPLATE")"
  [ "$(grep '^proxy_cache_valid' <<<"$web")" = "proxy_cache_valid 204 60s;" ]
  grep -qx 'proxy_pass http://mm-core-links/_mm/internal/v1/recordings/authorize;' <<<"$web"
  [ "$web" = "$(_check "$DEPLOY_ROOT/../infra/docker/allinone/nginx.conf")" ]
}

@test "a change of any file outside deploy/ that the nginx tests read runs them" {
  for f in infra/docker/allinone/nginx.conf infra/docker/Dockerfile.web; do
    [ -f "$DEPLOY_ROOT/../$f" ]
    [ "$(grep -cE "^  (pull_request|push): .*'$f'" "$DEPLOY_ROOT/../.github/workflows/deploy-lint.yml")" -eq 2 ] \
      || { echo "$f is not in the paths of deploy-lint.yml"; return 1; }
  done
}
