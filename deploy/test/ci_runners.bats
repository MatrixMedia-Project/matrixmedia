load helper

# The project's own runners (label mm-runners) are on the stage server. A pull request can
# come from anyone, so no job that a pull request starts may run there. This checks the
# workflow files only: a pull request can also change its own copy of a workflow file, so
# the repository setting that asks for approval of outside contributors is still needed.

WORKFLOWS="$DEPLOY_ROOT/../.github/workflows"

@test "no job started by a pull request runs on the project's own runners" {
  local f line bad=0 seen=0
  for f in "$WORKFLOWS"/*.yml; do
    grep -qE '^ *pull_request:' "$f" || continue
    seen=$((seen + 1))
    while read -r line; do
      case "$line" in
        *mm-runners*|*self-hosted*)
          [ "$line" = "runs-on: \${{ github.event_name == 'pull_request' && 'ubuntu-latest' || 'mm-runners' }}" ] \
            || { echo "${f##*/}: $line"; bad=1; } ;;
      esac
    done < <(grep -E 'runs-on:|runner:|labels:|group: *mm' "$f" | sed 's/^[ -]*//')
  done
  [ "$seen" -gt 0 ]
  [ "$bad" -eq 0 ]
}

@test "no workflow uses pull_request_target" {
  # It runs with the base repository's secrets while the code comes from the pull request.
  ! grep -lE '^ *pull_request_target' "$WORKFLOWS"/*.yml || false
}

@test "stage deploys and published images stay on the project's runners" {
  grep -qE '^    runs-on: mm-runners$' "$WORKFLOWS/deploy-stage.yml"
  ! grep -q 'pull_request:' "$WORKFLOWS/deploy-stage.yml" || false
  grep -qE "^    runs-on: .*\|\| 'mm-runners' \}\}$" "$WORKFLOWS/build-images.yml"
}

@test "the job names that branch rules may require are unchanged" {
  local j
  for j in cargo-test spec-gen go-test web-test; do grep -qE "^  $j:$" "$WORKFLOWS/test.yml"; done
  grep -qE '^  lint-and-render:$' "$WORKFLOWS/helm-validate.yml"
  grep -qF 'name: ${{ matrix.image }}' "$WORKFLOWS/build-images.yml"
}
