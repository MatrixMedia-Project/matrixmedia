load helper

# mm-web bakes the dashboard, studio and viewer into its image (infra/docker/Dockerfile.web)
# and bind-mounts host folders for everything else. The compose template also mounted
# $MM_ROOT/web/studio, which Docker creates empty on a fresh install: it hid the baked
# Creator Studio, so /_mm/studio/ answered 403 (and deep links 500) on every self-host,
# and no smoke probe looked.

setup() {
  setup_tmp
  # shellcheck disable=SC1091
  source "$DEPLOY_ROOT/lib/common.sh"
  # shellcheck disable=SC1091
  source "$DEPLOY_ROOT/lib/smoke.sh"
}
teardown() { teardown_tmp; }

# mm_web_mount_targets -- the container paths of mm-web's volumes in the compose template.
mm_web_mount_targets() {
  awk '$0 == "  mm-web:" { on = 1; next }
    on && (/^  [a-z][a-z0-9-]*:$/ || /^[a-z]/) { exit }
    on && /^ +- / && match($0, /:\/usr\/share\/nginx\/html[^:]*/) { print substr($0, RSTART + 1, RLENGTH - 1) }' \
    "$DEPLOY_ROOT/docker-compose.tmpl.yml"
}

# baked_dirs -- the docroot folders Dockerfile.web copies into the image.
baked_dirs() {
  awk '/^COPY --from=build / { print $NF }' "$DEPLOY_ROOT/../infra/docker/Dockerfile.web"
}

@test "the helpers read both files (guards the guard)" {
  run baked_dirs
  [[ "$output" == *"/usr/share/nginx/html/studio"* ]] || false
  [[ "$output" == *"/usr/share/nginx/html/dashboard"* ]] || false
  run mm_web_mount_targets
  [[ "$output" == *"/usr/share/nginx/html/landing"* ]] || false
  [[ "$output" == *"/usr/share/nginx/html/ads"* ]] || false
}

@test "mm-web mounts nothing over a folder its image bakes" {
  while IFS= read -r t; do
    while IFS= read -r d; do
      case "$t" in "$d"|"$d"/*) echo "$t masks the baked $d"; return 1;; esac
      case "$d" in "$t"/*) echo "$t masks the baked $d"; return 1;; esac
    done < <(baked_dirs)
  done < <(mm_web_mount_targets)
}

@test "compose_masks_studio tells an old docker-compose.yml from the current template" {
  cp "$DEPLOY_ROOT/docker-compose.tmpl.yml" "$MM_ROOT/docker-compose.yml"
  run compose_masks_studio
  [ "$status" -ne 0 ]
  printf '      - ${MM_ROOT:-/opt/mm}/web/studio:/usr/share/nginx/html/studio:ro\n' >> "$MM_ROOT/docker-compose.yml"
  run compose_masks_studio
  [ "$status" -eq 0 ]
}

# self_smoke with every network probe stubbed: only the studio answers wrongly.
stub_probes_studio_broken() {
  probe_http() { return 0; }; probe_cert() { return 0; }; probe_gated() { return 0; }
  probe_federation() { return 0; }
  probe_spa() { case "$1" in */_mm/studio/) echo "probed $1"; return 1;; *) return 0;; esac; }
}

@test "self_smoke fails an install whose Creator Studio is not served" {
  cp "$DEPLOY_ROOT/docker-compose.tmpl.yml" "$MM_ROOT/docker-compose.yml"
  stub_probes_studio_broken
  run self_smoke example.test token
  [ "$status" -ne 0 ]
  [[ "$output" == *"probed https://matrix.example.test/_mm/studio/"* ]] || false
}

@test "self_smoke only warns about the studio while docker-compose.yml predates the fix" {
  # A plain `mmctl upgrade` keeps the old docker-compose.yml and smokes after the database
  # has migrated: it must not fail there over a problem the upgrade did not cause.
  cp "$DEPLOY_ROOT/docker-compose.tmpl.yml" "$MM_ROOT/docker-compose.yml"
  printf '      - ${MM_ROOT:-/opt/mm}/web/studio:/usr/share/nginx/html/studio:ro\n' >> "$MM_ROOT/docker-compose.yml"
  stub_probes_studio_broken
  run self_smoke example.test token
  [ "$status" -eq 0 ]
  [[ "$output" == *"Re-run install.sh"* ]] || false
  [[ "$output" != *"probed"* ]] || false
}
