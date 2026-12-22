load helper
# What goes into the images is fixed: the versions in the lock files, and downloads that match
# a checksum. A weekly job says when a fixed version has a known weakness.
setup() { R="$DEPLOY_ROOT/.."; D="$R/infra/docker"; }

@test "every Rust image build uses the versions in Cargo.lock" {
  lines="$(grep -h '^ *cargo build' "$D"/Dockerfile "$D"/Dockerfile.*)"
  [ "$(wc -l <<<"$lines" | tr -d ' ')" -ge 3 ]
  ! grep -v -- '--locked' <<<"$lines" || false
}

@test "the web image installs from its lock file or fails" {
  ! grep -qE '^[^#]*npm install' "$D/Dockerfile.web" || false
  grep -q 'npm ci' "$D/Dockerfile.web"
  # A `*` lets the copy succeed without the file.
  grep -q 'web/package-lock.json ' "$D/Dockerfile.web"
}

@test "every file an image downloads has a checksum and a fixed address" {
  adds="$(cat "$D"/Dockerfile "$D"/Dockerfile.* | grep '^ADD ')"
  [ -n "$adds" ]
  while read -r line; do
    [[ "$line" =~ --checksum=sha256:[0-9a-f]{64}\  ]] || { echo "no checksum: $line"; return 1; }
    [[ "$line" != *"/resolve/main/"* ]] || { echo "moves: $line"; return 1; }
  done <<<"$adds"
}

@test "actions that get a release key are named by commit" {
  wf="$R/.github/workflows/web-sdk-release.yml"
  for a in actions/create-github-app-token changesets/action; do
    grep -qE "uses: $a@[0-9a-f]{40} # v" "$wf" || { echo "$a"; return 1; }
  done
}

@test "the accepted Rust findings are the two documented ones, each with a reason" {
  python3 -c "import tomllib" 2>/dev/null || skip "python 3.11 not installed"
  python3 - "$R/deny.toml" <<'PY'
import sys, tomllib
a = tomllib.load(open(sys.argv[1], 'rb'))['advisories']
assert sorted(i['id'] for i in a['ignore']) == ['RUSTSEC-2023-0071', 'RUSTSEC-2026-0002'], a['ignore']
assert all(len(i['reason']) > 40 for i in a['ignore'])
# Without this, cargo-deny does not look at memory errors in indirect dependencies.
assert a['unsound'] == 'all'
PY
  for id in RUSTSEC-2023-0071 RUSTSEC-2026-0002; do grep -q "$id" "$R/docs/security-audit.md"; done
}

@test "a weekly job checks the Rust, web and Go dependencies" {
  wf="$R/.github/workflows/dependency-audit.yml"
  [ -f "$wf" ]
  grep -q '^  schedule:' "$wf"
  # The release image is built with the `s3` feature, which brings crates of its own.
  grep -q 'cargo deny --all-features check advisories' "$wf"
  grep -q 'npm audit --audit-level=high' "$wf"
  grep -q 'govulncheck@v[0-9]' "$wf"
  for f in Cargo.lock web/package-lock.json services/mm-switch/go.sum; do
    [ -f "$R/$f" ]; grep -qF "'$f'" "$wf" || { echo "does not run when $f changes"; return 1; }
  done
  grep -q 'dependency-audit.yml' "$R/docs/security-audit.md"
  ! grep -qF 'workflows/ci.yml' "$R/docs/security-audit.md" || false
}
