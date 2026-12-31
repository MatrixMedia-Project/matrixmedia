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

@test "the accepted Rust finding is the documented one, with a reason" {
  python3 -c "import tomllib" 2>/dev/null || skip "python 3.11 not installed"
  python3 - "$R/deny.toml" <<'PY'
import sys, tomllib
a = tomllib.load(open(sys.argv[1], 'rb'))['advisories']
assert sorted(i['id'] for i in a['ignore']) == ['RUSTSEC-2023-0071'], a['ignore']
assert all(len(i['reason']) > 40 for i in a['ignore'])
# Without this, cargo-deny does not look at memory errors in indirect dependencies.
assert a['unsound'] == 'all'
PY
  grep -q RUSTSEC-2023-0071 "$R/docs/security-audit.md"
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

@test "a pull request checks only the dependencies whose lock file it changes" {
  wf="$R/.github/workflows/dependency-audit.yml"
  # The script of the job `changed`, as the runner gets it.
  awk '/^  changed:/{j=1;next} j&&/^  [a-z]/{exit} j&&/^        run: \|/{r=1;next} r&&!/^          /{exit} r{print substr($0,11)}' \
    "$wf" > "$BATS_TEST_TMPDIR/changed.sh"
  [ -s "$BATS_TEST_TMPDIR/changed.sh" ]
  for part in rust web go; do
    grep -A2 "^  $part:" "$wf" | grep -q 'needs: changed' || { echo "$part does not ask"; return 1; }
    grep -A3 "^  $part:" "$wf" | grep -qF "needs.changed.outputs.$part == 'true'" || { echo "$part always runs"; return 1; }
    grep -qF "$part: \${{ steps.files.outputs.$part }}" "$wf" || { echo "$part is never told"; return 1; }
  done

  g="$BATS_TEST_TMPDIR/repo"
  # What the job answers when a pull request changes the files $2.. and the event is $1.
  answer() {
    local event="$1"; shift
    rm -rf "$g"; mkdir -p "$g/web" "$g/services/mm-switch"
    git init -q -b base "$g"
    git -C "$g" config user.email t@t; git -C "$g" config user.name t
    (cd "$g" && touch Cargo.lock deny.toml web/package-lock.json services/mm-switch/go.mod services/mm-switch/go.sum README.md)
    git -C "$g" add -A; git -C "$g" commit -qm base; git -C "$g" switch -qc pr
    for f in "$@"; do echo x >> "$g/$f"; done
    git -C "$g" commit -qam pr --allow-empty; git -C "$g" switch -q base
    # The base moved on: its own changes are not the pull request's.
    echo y >> "$g/deny.toml"; git -C "$g" commit -qam later
    git -C "$g" merge -q --no-ff -X theirs -m merge pr >/dev/null
    : > "$BATS_TEST_TMPDIR/out"
    (cd "$g" && EVENT="$event" GITHUB_OUTPUT="$BATS_TEST_TMPDIR/out" bash -e "$BATS_TEST_TMPDIR/changed.sh") >/dev/null
    paste -sd' ' "$BATS_TEST_TMPDIR/out"
  }
  is() { local want="$1"; shift; got="$(answer "$@")"; [ "$got" = "$want" ] || { echo "$*: $got, not $want"; return 1; }; }
  is "rust=false web=true go=false"  pull_request web/package-lock.json
  is "rust=true web=false go=false"  pull_request Cargo.lock
  is "rust=true web=false go=false"  pull_request deny.toml
  is "rust=false web=false go=true"  pull_request services/mm-switch/go.sum
  is "rust=true web=true go=false"   pull_request Cargo.lock web/package-lock.json
  is "rust=false web=false go=false" pull_request README.md
  # Every week, and by hand, everything.
  is "rust=true web=true go=true"    schedule README.md
  is "rust=true web=true go=true"    workflow_dispatch README.md
  # Without the base to compare with, too much is checked and not too little.
  answer pull_request README.md; git -C "$g" checkout -q --orphan alone; git -C "$g" commit -qm alone
  : > "$BATS_TEST_TMPDIR/out"
  (cd "$g" && EVENT=pull_request GITHUB_OUTPUT="$BATS_TEST_TMPDIR/out" bash -e "$BATS_TEST_TMPDIR/changed.sh") >/dev/null
  [ "$(paste -sd' ' "$BATS_TEST_TMPDIR/out")" = "rust=true web=true go=true" ]
}
