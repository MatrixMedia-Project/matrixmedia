load helper
setup() {
  setup_tmp; source "$DEPLOY_ROOT/lib/common.sh"; source "$DEPLOY_ROOT/lib/smoke.sh"
  mkdir -p "$MM_ROOT/bin"; PATH="$MM_ROOT/bin:$PATH"
}
teardown() { teardown_tmp; }
# mock curl: prints 200 unless the URL contains FAILME -> 502
_mock_curl_ok() {
  cat > "$MM_ROOT/bin/curl" <<'EOF'
#!/usr/bin/env bash
url="${!#}"; case "$url" in *FAILME*) echo 502;; *) echo 200;; esac
EOF
  chmod +x "$MM_ROOT/bin/curl"
}

@test "probe_http passes on 200" {
  _mock_curl_ok; run probe_http "https://x/ok" 200; [ "$status" -eq 0 ]
}
@test "probe_http fails on mismatch" {
  _mock_curl_ok; run probe_http "https://x/FAILME" 200; [ "$status" -ne 0 ]
}
@test "probe_http supports a header arg" {
  _mock_curl_ok; run probe_http "https://x/ok" 200 "Authorization: Bearer t"; [ "$status" -eq 0 ]
}

_mock_curl_exit() {   # _mock_curl_exit CODE -- stub curl that always exits CODE
  cat > "$MM_ROOT/bin/curl" <<EOF
#!/usr/bin/env bash
exit $1
EOF
  chmod +x "$MM_ROOT/bin/curl"
}

@test "probe_cert fails on invalid cert, passes when curl trusts it" {
  _mock_curl_exit 60     # 60 = SSL cert problem
  run probe_cert "matrix.example.com"; [ "$status" -ne 0 ]
  _mock_curl_exit 0
  run probe_cert "matrix.example.com"; [ "$status" -eq 0 ]
}

# Traefik routes a container only once it reports healthy, a moment after `up -d`
# returns. The install's self-smoke ran in that gap and failed on every mm-core path.
@test "wait_http waits until the URL answers the expected code" {
  cat > "$MM_ROOT/bin/curl" <<EOF2
#!/usr/bin/env bash
n=\$(( \$(cat "$MM_ROOT/n" 2>/dev/null || echo 0) + 1 )); echo \$n > "$MM_ROOT/n"
[ \$n -ge 3 ] && echo 200 || echo 404
EOF2
  chmod +x "$MM_ROOT/bin/curl"
  run wait_http "https://x/route" 200 10
  [ "$status" -eq 0 ]
  [ "$(cat "$MM_ROOT/n")" -eq 3 ]
}
@test "wait_http gives up after the timeout" {
  _mock_curl_ok
  run wait_http "https://x/FAILME" 200 2
  [ "$status" -ne 0 ]
}

# With every other probe passing: 403 means the check is in place, 404 (the file does not
# exist) means recordings are sent to anyone who knows a name.
@test "self_smoke fails an install that serves recordings without a check" {
  probe_cert() { return 0; }; probe_spa() { return 0; }
  probe_gated() { return 0; }; probe_federation() { return 0; }
  curl() { case "${!#}" in */_mm/recordings/*) echo "$RECORDINGS";; *) echo 200;; esac; }
  RECORDINGS=403; run self_smoke example.test token; [ "$status" -eq 0 ]
  RECORDINGS=404; run self_smoke example.test token; [ "$status" -ne 0 ]
  [[ "$output" == *"recordings are not checked"* ]] || false
}

@test "self_smoke only warns when a TV finds no page" {
  probe_http() { return 0; }; probe_cert() { return 0; }; probe_gated() { return 0; }
  probe_federation() { return 0; }; probe_reports() { return 0; }
  probe_spa() { case "$1" in */_mm/tv/) echo "the web UI is not being served"; return 1;; *) return 0;; esac; }
  run self_smoke example.test token
  [ "$status" -eq 0 ]
  [[ "$output" == *"nobody can watch on a TV"* ]] || false
  [[ "$output" != *"the web UI is not being served"* ]] || false
}

@test "smoke warns when reports of channels and people do not arrive at mm-core" {
  curl() { case "${!#}" in */users/smoke/report) printf '%s' "$USERS";; *) printf '%s' "$ROOMS";; esac; }
  ours='{"errcode":"M_MISSING_TOKEN","error":"Sign in to report to MatrixMedia"}'
  synapse='{"errcode":"M_MISSING_TOKEN","error":"Missing access token"}'
  ROOMS=$ours USERS=$ours; run probe_reports example.test; [ "$status" -eq 0 ]; [ -z "$output" ]
  ROOMS=$synapse USERS=$ours; run probe_reports example.test; [ "$status" -ne 0 ]; [[ "$output" == *"nobody will see them"* ]]
  ROOMS=$ours USERS=; run probe_reports example.test; [ "$status" -ne 0 ]
  # The words are those of the server.
  grep -q "Sign in to report to MatrixMedia" "$DEPLOY_ROOT/../crates/mm-api/src/reports.rs"
}
