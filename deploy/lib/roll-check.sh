# shellcheck shell=bash
# Does a merge need a roll of the stage server?
#
# Every roll recreates the first-party containers and cuts off whoever is watching or
# streaming. A merge that changes only documents, workflows or tests must not do that.
#
# The new commit is compared with the commit the server RUNS, not with the merge before it
# (which is what a `paths:` filter in the workflow would do). So code whose roll failed, or
# was replaced in the queue by a later merge, still gets there with the next merge.
# In doubt the answer is "roll".
#
# Sourced for log/warn (deploy/lib/common.sh); has no side effects on source.

: "${MM_ROOT:=/opt/mm}"
ROLL_FLAG="$MM_ROOT/.roll-unfinished"

# What goes into the first-party images (firstparty_build_list in build.sh): the COPY lines
# of their Dockerfiles, the Dockerfiles, and what decides how they are built.
# roll_check.bats compares this list with the Dockerfiles.
RUNTIME_PATHS=(
  Cargo.toml Cargo.lock crates mm-core/data .dockerignore
  infra/docker/Dockerfile infra/docker/Dockerfile.fakestripe
  infra/docker/Dockerfile.web infra/docker/Dockerfile.web.dockerignore
  web/package.json web/package-lock.json web/tsconfig.base.json web/packages
  services/mm-switch
  deploy/lib/build.sh
)
# Inside those folders, but not part of the programs.
NOT_RUNTIME=(
  ':(exclude)*.md'
  ':(exclude,glob)crates/*/tests/**'
  ':(exclude)services/mm-switch/*_test.go'
  ':(exclude)web/packages/*.test.ts' ':(exclude)web/packages/*.test.tsx'
)

# running_commit -- the commit mm-core was built from. Empty when it is not running or its
# image does not say. Read from the image: the container's environment holds secrets.
running_commit() {
  local image
  image="$(docker inspect -f '{{.Image}}' matrixmedia-mm-core-1 2>/dev/null)" || return 0
  docker image inspect -f '{{range .Config.Env}}{{println .}}{{end}}' "$image" 2>/dev/null \
    | sed -n 's/^MM_BUILD_COMMIT=//p' | head -1
}

# runtime_changes SRC BASE -- the files that differ between BASE and SRC's HEAD and go into
# an image, one per line. Fails when BASE is not a commit of SRC.
runtime_changes() {
  local src="$1" base
  base="$(git -C "$src" rev-parse --verify --quiet "$2^{commit}")" || return 1
  git -C "$src" diff --name-only --no-renames "$base" HEAD -- "${RUNTIME_PATHS[@]}" "${NOT_RUNTIME[@]}"
}

# roll_needed SRC -- 0: roll. 10: nothing the server runs has changed. No other code means
# "skip": a caller has to treat every failure as "roll".
roll_needed() {
  local src="$1" base changes
  if [ -e "$ROLL_FLAG" ]; then
    log "roll: the last one was not finished ($ROLL_FLAG)"; return 0
  fi
  base="$(running_commit)"
  if [ -z "$base" ]; then log "roll: cannot tell which commit the server runs"; return 0; fi
  if ! changes="$(runtime_changes "$src" "$base")"; then
    log "roll: the server runs '$base', which cannot be compared with this commit"; return 0
  fi
  if [ -n "$changes" ]; then
    log "roll: $(printf '%s\n' "$changes" | wc -l | tr -d ' ') file(s) of the images changed since $base, for example:"
    printf '%s\n' "$changes" | sed -n '1,10s/^/  /p'
    return 0
  fi
  log "no roll: nothing the server runs has changed since $base. Nothing is built or restarted."
  return 10
}

# roll_started / roll_finished -- a roll that breaks off leaves the flag, so the next merge
# rolls again, whatever it changes.
roll_started() { : > "$ROLL_FLAG"; }
roll_finished() { rm -f "$ROLL_FLAG"; }
