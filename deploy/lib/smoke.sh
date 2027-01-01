# shellcheck shell=bash
# Post-deploy self-smoke against the running stack.

# probe_http URL EXPECTED_CODE [HEADER] -- 0 if the response code matches.
probe_http() {
  local url="$1" want="$2" hdr="${3:-}" code
  if [ -n "$hdr" ]; then
    code="$(curl -ksS -o /dev/null -w '%{http_code}' -H "$hdr" "$url")"
  else
    code="$(curl -ksS -o /dev/null -w '%{http_code}' "$url")"
  fi
  [ "$code" = "$want" ] || { warn "smoke: $url returned $code, expected $want"; return 1; }
}

# wait_http URL EXPECTED_CODE [TIMEOUT_SECS] -- poll URL, 1 s apart, until it answers
# EXPECTED_CODE; 1 on timeout. Quiet: the probes that follow report what is wrong.
wait_http() {
  local url="$1" want="$2" timeout="${3:-30}" waited=0
  while [ "$(curl -ksS -o /dev/null -m 10 -w '%{http_code}' "$url" 2>/dev/null || true)" != "$want" ]; do
    waited=$((waited + 1))
    [ "$waited" -lt "$timeout" ] || return 1
    sleep 1
  done
}

# body_looks_like_spa BODY -- 0 if BODY is a real SPA shell, not an error page.
#
# THE reason smoke was useless: it only ever checked status codes, and it never probed the
# SPAs at all. An install where nginx served an EMPTY html root returned 200 on / and
# 404 on every SPA — and smoke passed, reported success, and handed the operator a
# deployment whose entire UI was broken. A status code is not evidence that a UI exists.
body_looks_like_spa() {
  local body="$1"
  # A built Vite/React SPA shell always has a mount point and a module script. An nginx
  # 404, a Traefik error page and an empty directory listing have neither.
  printf '%s' "$body" | grep -qiE '<div id="root"|<script[^>]+type="module"|<script[^>]+src="[^"]*assets/'
}

# compose_masks_studio -- 0 when this install's docker-compose.yml still mounts
# $MM_ROOT/web/studio over the Creator Studio baked into mm-web (templates before
# 2026-12-11 did). An upgrade keeps such a file when it was edited by hand.
compose_masks_studio() {
  grep -qs '^ *- .*/web/studio:/usr/share/nginx/html/studio' "${MM_ROOT:-/opt/mm}/docker-compose.yml"
}

# probe_spa URL -- 0 if URL serves a real SPA (200 AND a plausible shell body).
probe_spa() {
  local url="$1" code body tmp
  tmp="$(mktemp)"
  code="$(curl -ksS -o "$tmp" -w '%{http_code}' "$url" 2>/dev/null || echo 000)"
  body="$(cat "$tmp")"; rm -f "$tmp"
  [ "$code" = "200" ] || { warn "smoke: SPA $url returned $code — the web UI is not being served"; return 1; }
  body_looks_like_spa "$body" || { warn "smoke: SPA $url returned 200 but the body is not an app shell — nginx is serving something, but not the UI"; return 1; }
}

# code_is_gated CODE -- 0 if CODE means "correctly NOT public".
#
# mm-switch's /metrics and /health must not be reachable from the internet: they leak
# stream/viewer topology and give an attacker a free liveness oracle. Traefik is supposed
# to gate them. A 200 here means the gate is missing — and no existing probe would notice,
# because nothing ever looked.
code_is_gated() {
  case "$1" in 401|403|404) return 0 ;; *) return 1 ;; esac
}

# probe_gated URL -- 0 if URL is NOT publicly readable.
probe_gated() {
  local url="$1" code
  code="$(curl -ksS -o /dev/null -w '%{http_code}' "$url" 2>/dev/null || echo 000)"
  code_is_gated "$code" || { warn "smoke: $url is PUBLIC (returned $code) — it must be gated"; return 1; }
}

# federation_report_ok JSON -- 0 if the federation tester says we federate.
federation_report_ok() {
  printf '%s' "$1" | grep -q '"FederationOK"[[:space:]]*:[[:space:]]*true'
}

# probe_federation DOMAIN -- ask matrix.org's federation tester whether we actually federate.
#
# Advisory (never fatal): it depends on a third-party service and on DNS having propagated.
# But it is the only check that answers the question an operator actually cares about —
# "can the rest of Matrix talk to me?" — which every local probe can pass while the answer
# is no.
probe_federation() {
  local domain="$1" body
  body="$(curl -fsS --max-time 20 "https://federationtester.matrix.org/api/report?server_name=${domain}" 2>/dev/null)" || {
    warn "smoke: could not reach the federation tester (advisory) — verify manually at https://federationtester.matrix.org/#${domain}"
    return 0
  }
  federation_report_ok "$body" ||     warn "smoke: federation tester says this server does NOT federate — check DNS, .well-known and port 8448. https://federationtester.matrix.org/#${domain}"
  return 0
}

# probe_cert HOST -- verify the served certificate actually validates (NO -k).
# Every other probe deliberately tolerates self-signed certs so smoke can run in
# temp mode; this one exists so a FAILED ACME issuance cannot masquerade as a
# working install. Skipped when MM_TEMP_MODE=true (self-signed is the contract).
probe_cert() {
  local host="$1"
  curl -sS --max-time 15 -o /dev/null "https://$host/" \
    || { warn "smoke: certificate for $host does not validate — ACME issuance failed (check Traefik logs: mmctl logs traefik)"; return 1; }
}

# probe_reports DOMAIN -- do reports of channels and people arrive at mm-core? Without the rule in
# the proxy Synapse takes them and nobody ever sees them, without an error anywhere. Nobody is
# signed in here, so nothing is reported; mm-core refuses in words of its own. Only a warning,
# because everything else works and an upgrade should not fail over somebody's own proxy.
probe_reports() {
  local domain="$1" what answer
  for what in rooms users; do
    answer="$(curl -ksS -m 10 -X POST "https://matrix.$domain/_matrix/client/v3/$what/smoke/report" 2>/dev/null || true)"
    [[ "$answer" == *"Sign in to report to MatrixMedia"* ]] || {
      warn "smoke: reports of channels and people do not reach MatrixMedia, nobody will see them: the proxy sends /_matrix/client/v3/$what/{id}/report to the homeserver. The rule it needs is in docs/moderation/reports.md"
      return 1
    }
  done
}

# self_smoke DOMAIN ADMIN_TOKEN -- run all probes; die if any critical one fails.
self_smoke() {
  local domain="$1" admin_token="$2" fail=0
  probe_http "https://matrix.$domain/_matrix/client/versions" 200 || fail=1
  [ "${MM_TEMP_MODE:-false}" = "true" ] || probe_cert "matrix.$domain" || fail=1
  probe_http "https://matrix.$domain/mm/v1/announcements/active" 200 || fail=1
  probe_http "https://matrix.$domain/_mm/admin/v1/health" 200 "Authorization: Bearer $admin_token" || fail=1
  probe_http "https://$domain/.well-known/matrix/server" 200 || fail=1
  probe_http "https://$domain/.well-known/matrix/client" 200 || fail=1
  probe_http "https://call.$domain/" 200 || fail=1
  probe_http "https://matrix.$domain/_matrix/federation/v1/version" 200 || fail=1

  # The web UI. Nothing used to probe this at all, which is how an install whose entire
  # dashboard/viewer 404'd could pass smoke and be reported as a success.
  probe_spa "https://matrix.$domain/_mm/dashboard/" || fail=1
  probe_spa "https://matrix.$domain/_mm/viewer/"    || fail=1
  # Only a warning: watching on a TV is off at first, and an upgrade should not fail over images of
  # an older release or somebody's own web server file, which have no such page.
  probe_spa "https://matrix.$domain/_mm/tv/" >/dev/null 2>&1 ||
    warn "smoke: without that page nobody can watch on a TV. Everything else works. What it needs is in docs/watch-on-tv.md"
  # The Creator Studio was hidden behind an empty host mount on every self-host, and
  # nothing probed it. An older docker-compose.yml still has that mount: then this only
  # warns, so a plain `mmctl upgrade` does not fail after the database has migrated over
  # a problem the upgrade did not cause.
  if compose_masks_studio; then
    warn "smoke: docker-compose.yml mounts ${MM_ROOT:-/opt/mm}/web/studio over the Creator Studio built into mm-web, so /_mm/studio/ serves that folder instead (403 when it is empty). Re-run install.sh to refresh docker-compose.yml."
  else
    probe_spa "https://matrix.$domain/_mm/studio/" || fail=1
  fi

  # The public face. matrix / 500'd for weeks (missing landing/ mount in the
  # server compose) while every other probe passed — the SPAs are not evidence
  # the root serves.
  probe_http "https://matrix.$domain/" 200 || fail=1

  # mm-switch internals must NOT be on the public internet.
  probe_gated "https://matrix.$domain/_mm/switch/metrics" || fail=1
  probe_gated "https://matrix.$domain/_mm/switch/health"  || fail=1
  # Nor is Synapse's admin API (Traefik leaves it unrouted). server_version answers without
  # a token, so a 200 here means the route is open.
  probe_gated "https://matrix.$domain/_synapse/admin/v1/server_version" || fail=1

  # Recordings are sent only with a link from mm-core. This file does not exist, on purpose:
  # with the check in place the answer is 403, without it 404. So not probe_gated, which
  # accepts both.
  probe_http "https://matrix.$domain/_mm/recordings/mm-smoke-check.webm" 403 \
    || { warn "smoke: recordings are not checked before they are sent: ${MM_ROOT:-/opt/mm}/config/nginx.conf is an old one. If there is an nginx.conf.mm-new beside it, take that over and run mmctl upgrade again; otherwise re-run install.sh"; fail=1; }

  probe_reports "$domain" || true

  # Advisory: never fails the install, but it is the only probe that answers "can the rest
  # of Matrix actually reach me?"
  probe_federation "$domain"

  [ "$fail" -eq 0 ] || die "self-smoke failed (see warnings above); run: mmctl logs"
  log "self-smoke passed"
}
