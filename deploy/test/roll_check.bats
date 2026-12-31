load helper

# deploy-stage.yml rolls the stage server on a merge to development only if something the
# server runs has changed (lib/roll-check.sh). A path missing from its list would mean code
# that never reaches the server, so the list is compared with the Dockerfiles here.

setup() {
  setup_tmp
  export NO_COLOR=1
  # shellcheck disable=SC1091
  source "$DEPLOY_ROOT/lib/common.sh"
  # shellcheck disable=SC1091
  source "$DEPLOY_ROOT/lib/build.sh"
  # shellcheck disable=SC1091
  source "$DEPLOY_ROOT/lib/roll-check.sh"
  REPO="$MM_ROOT/repo"
  WORKFLOW="$DEPLOY_ROOT/../.github/workflows/deploy-stage.yml"
}
teardown() { teardown_tmp; }

g() { git -C "$REPO" -c user.name=t -c user.email=t@example.org -c commit.gpgsign=false "$@"; }
# commit FILE... -- change these files and commit them.
commit() {
  local f
  for f in "$@"; do mkdir -p "$REPO/$(dirname "$f")"; echo "$RANDOM$RANDOM" >> "$REPO/$f"; done
  g add -A; g commit -qm "change $*"
}
# a repository whose first commit is what the server runs
running() { mkdir -p "$REPO"; g init -q; commit README.md crates/mm-core/src/lib.rs; BASE="$(g rev-parse --short HEAD)"; running_commit() { echo "$BASE"; }; }

# in_list PATH -- PATH, or a folder above it, is in RUNTIME_PATHS.
in_list() {
  local p
  for p in "${RUNTIME_PATHS[@]}"; do case "$1" in "$p"|"$p"/*) return 0 ;; esac; done
  echo "not in RUNTIME_PATHS: $1"; return 1
}

@test "everything the Dockerfiles copy is in the list, and so are the Dockerfiles" {
  local root tag df ctx target src seen=0
  root="$(cd "$DEPLOY_ROOT/.." && pwd)"
  while IFS='|' read -r tag df ctx target; do
    in_list "${df#"$root"/}"
    for src in $(sed -nE '/--from=|https?:/d; s/^(COPY|ADD) (.*) [^ ]+$/\2/p' "$df"); do
      seen=$((seen + 1))
      src="${src#./}"; src="${src%/}"
      if [ "$ctx" = "$root" ]; then in_list "$src"
      elif [ "$src" = . ]; then in_list "${ctx#"$root"/}"
      else in_list "${ctx#"$root"/}/$src"; fi
    done
  done < <(firstparty_build_list "$root")
  [ "$seen" -gt 8 ]
}

@test "a pull request that changes one of these Dockerfiles runs this test" {
  local root tag df ctx target paths
  root="$(cd "$DEPLOY_ROOT/.." && pwd)"
  paths="$(grep '^  pull_request:' "$root/.github/workflows/deploy-lint.yml")"
  while IFS='|' read -r tag df ctx target; do
    [[ "$paths" == *"'${df#"$root"/}'"* ]] || { echo "not in the paths of deploy-lint.yml: ${df#"$root"/}"; false; }
  done < <(firstparty_build_list "$root")
}

@test "every path of the list exists" {
  local p
  for p in "${RUNTIME_PATHS[@]}"; do [ -e "$DEPLOY_ROOT/../$p" ] || { echo "gone: $p"; false; }; done
}

@test "documents, workflows, tests and the installer do not restart the server" {
  running
  commit README.md docs/install-agent.md CHANGELOG.md .github/workflows/deploy-stage.yml \
    deploy/test/agent_guide.bats deploy/install.sh deploy/lib/roll-check.sh examples/selfhost/README.md \
    crates/mm-api/tests/seat_release.rs services/mm-switch/README.md services/mm-switch/switch_test.go \
    web/packages/mm-viewer/README.md web/packages/mm-viewer/src/pages/WatchPage.test.tsx sdks/ios/Package.swift
  run roll_needed "$REPO"
  [ "$status" -eq 10 ]
  [[ "$output" == *"no roll"* ]] || false
}

@test "each kind of code does" {
  running
  local f
  for f in crates/mm-api/src/client.rs crates/mm-db/migrations/V099__x.sql Cargo.lock services/mm-switch/switch.go \
           web/packages/mm-viewer/src/pages/WatchPage.tsx web/package-lock.json infra/docker/Dockerfile.web \
           mm-core/data/reserved_usernames.json; do
    commit "$f"
    run roll_needed "$REPO"
    [ "$status" -eq 0 ] || { echo "no roll for $f"; false; }
    [[ "$output" == *"$f"* ]] || false
    BASE="$(g rev-parse --short HEAD)"
  done
}

@test "code that is removed or moved away counts as a change" {
  running
  mkdir -p "$REPO/docs"; g mv crates/mm-core/src/lib.rs docs/lib.rs; g commit -qm move
  run roll_needed "$REPO"
  [ "$status" -eq 0 ]
}

@test "code that never reached the server goes out with a later merge of documents" {
  running
  commit crates/mm-api/src/client.rs     # its roll failed, or was replaced in the queue
  commit docs/install.md
  run roll_needed "$REPO"
  [ "$status" -eq 0 ]
  [[ "$output" == *"crates/mm-api/src/client.rs"* ]] || false
}

@test "in doubt it rolls: unfinished roll, unknown commit, no commit at all" {
  running
  commit docs/install.md
  roll_started
  run roll_needed "$REPO"; [ "$status" -eq 0 ]
  roll_finished
  run roll_needed "$REPO"; [ "$status" -eq 10 ]
  BASE=0123456; run roll_needed "$REPO"; [ "$status" -eq 0 ]
  BASE=unknown; run roll_needed "$REPO"; [ "$status" -eq 0 ]
  BASE="";      run roll_needed "$REPO"; [ "$status" -eq 0 ]
}

@test "the running commit comes from the image, not from the container's environment" {
  docker() {
    case "$*" in
      "inspect -f {{.Image}} matrixmedia-mm-core-1") echo sha256:abc ;;
      "image inspect "*sha256:abc) printf 'PATH=/bin\nMM_BUILD_COMMIT=49a4b54\n' ;;
      *) return 1 ;;
    esac
  }
  [ "$(running_commit)" = 49a4b54 ]
  docker() { return 1; }
  [ -z "$(running_commit)" ]
}

@test "in the workflow every step after the check depends on it, and only code 10 skips" {
  local steps conds
  steps="$(sed -n '/id: need/,$p' "$WORKFLOW" | grep -c '^      - name: ')"
  conds="$(grep -c "^        if: steps.need.outputs.roll == 'true'$" "$WORKFLOW")"
  [ "$steps" -gt 5 ]
  [ "$steps" = "$conds" ]
  grep -qF 'if [ "$rc" -eq 10 ]; then' "$WORKFLOW"
  grep -qF 'fetch-depth: 0' "$WORKFLOW"
  # The flag is set before the containers are touched and removed by the last step.
  [ "$(grep -n 'roll_started' "$WORKFLOW" | cut -d: -f1)" -lt "$(grep -n 'docker compose .* up -d' "$WORKFLOW" | head -1 | cut -d: -f1)" ]
  sed -n '/- name: the roll is finished/,$p' "$WORKFLOW" | grep -q roll_finished
  [ "$(grep '^      - name: ' "$WORKFLOW" | tail -1)" = '      - name: the roll is finished' ]
}

@test "no program has a document built in" {
  # If one ever does, "*.md does not count" in NOT_RUNTIME has to go.
  ! grep -rnE 'include_(str|bytes)!\([^)]*\.md"' "$DEPLOY_ROOT/../crates" --include='*.rs' || false
  ! grep -rnE "(from|import) *\(?['\"][^'\"]*\.md(\?[a-z]+)?['\"]" "$DEPLOY_ROOT/../web/packages" --include='*.ts' --include='*.tsx' --exclude-dir=node_modules --exclude-dir=dist || false
  ! grep -rnE '^//go:embed .*\.md' "$DEPLOY_ROOT/../services" --include='*.go' || false
}
