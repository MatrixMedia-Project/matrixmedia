load helper

# Every render notes what it wrote, so that a later run can tell two files apart that both
# differ from the current template: one mmctl wrote itself from an older template, and one the
# operator edited. Before, install.sh, `mmctl init` and `mmctl rotate` overwrote both without a
# word.
#
# `[[ ]] || false` throughout: on bash < 4.1 (macOS /bin/bash) a failing [[ ]] that is not
# a test's last command does not fail the test.

setup() {
  setup_tmp
  source "$DEPLOY_ROOT/lib/common.sh"; source "$DEPLOY_ROOT/lib/render.sh"
  mkdir -p "$MM_ROOT/templates"
  printf 'MM_DOMAIN=example.com\n' > "$MM_ROOT/.env"
  printf 'LK_API_SECRET=abc123\n'  > "$MM_ROOT/.env.secrets"
  echo 'server ${MM_DOMAIN} v1' > "$MM_ROOT/templates/nginx.tmpl.conf"
  echo 'key ${LK_API_SECRET}'   > "$MM_ROOT/templates/livekit.tmpl.yaml"
  echo 'services: {}'           > "$MM_ROOT/docker-compose.tmpl.yml"
}
teardown() { teardown_tmp; }
_inode() { stat -c %i "$1" 2>/dev/null || stat -f %i "$1"; }

@test "a render notes what it wrote, for the config files and docker-compose.yml" {
  render_templates
  [ "$(cat "$MM_ROOT/config/nginx.conf")" = "server example.com v1" ]
  for f in config/nginx.conf config/livekit.yaml docker-compose.yml; do
    [ -n "$(_sum_of .rendered "$f")" ] || { echo "no record: $f"; return 1; }
    [ "$(_sum_of .rendered "$f")" = "$(_sha256 "$MM_ROOT/$f")" ] || { echo "wrong record: $f"; return 1; }
  done
  [ "$(file_mode "$MM_ROOT/config/.rendered")" = 600 ]
  ! grep -q abc123 "$MM_ROOT/config/.rendered" || false
}

@test "rendered_state tells an older render from a hand-edited file, and says when it cannot" {
  render_templates
  echo 'server example.com v2' > "$MM_ROOT/v2"
  [ "$(rendered_state config/nginx.conf "$MM_ROOT/config/nginx.conf")" = same ]
  [ "$(rendered_state config/nginx.conf "$MM_ROOT/v2")" = ours ]
  echo '# mine' >> "$MM_ROOT/config/nginx.conf"
  [ "$(rendered_state config/nginx.conf "$MM_ROOT/v2")" = changed ]
  rm "$MM_ROOT/config/.rendered"
  [ "$(rendered_state config/nginx.conf "$MM_ROOT/v2")" = unknown ]
  rm "$MM_ROOT/config/nginx.conf"
  [ "$(rendered_state config/nginx.conf "$MM_ROOT/v2")" = missing ]
}

@test "a render replaces its own older file without a word" {
  render_templates
  echo 'server ${MM_DOMAIN} v2' > "$MM_ROOT/templates/nginx.tmpl.conf"
  run render_templates
  [ "$status" -eq 0 ]
  [ "$(cat "$MM_ROOT/config/nginx.conf")" = "server example.com v2" ]
  [[ "$output" != *"nginx.conf"* ]] || false
  [ -z "$(find "$MM_ROOT" -name '*.mm-yours-*')" ]
}

@test "a render that replaces a hand-edited file keeps that file beside it and says so" {
  render_templates
  echo '# mine' >> "$MM_ROOT/config/nginx.conf"
  run render_templates
  [ "$status" -eq 0 ]
  [ "$(cat "$MM_ROOT/config/nginx.conf")" = "server example.com v1" ]
  mine="$(find "$MM_ROOT/config" -name 'nginx.conf.mm-yours-*')"
  grep -q '^# mine$' "$mine"
  [ "$(file_mode "$mine")" = 600 ]
  [[ "$output" == *"$mine"* ]] || false
}

@test "a render that has no record of a file says so, and does not claim that somebody edited it" {
  render_templates; rm "$MM_ROOT/config/.rendered"
  echo 'server ${MM_DOMAIN} v2' > "$MM_ROOT/templates/nginx.tmpl.conf"
  run render_templates
  [ "$status" -eq 0 ]
  [[ "$output" == *"no record of $MM_ROOT/config/nginx.conf"* && "$output" != *"not the file mmctl wrote"* ]] || { echo "$output"; false; }
  grep -q 'v1' "$MM_ROOT"/config/nginx.conf.mm-yours-*
}

# A container has the file itself mounted: a file that takes its place by a rename is one the
# running container never sees. And an untouched file must not look like a new one.
@test "a render writes into the existing file, and leaves a file alone that is right already" {
  render_templates
  nginx="$(_inode "$MM_ROOT/config/nginx.conf")"; chmod 640 "$MM_ROOT/config/nginx.conf"
  echo 'server ${MM_DOMAIN} v2' > "$MM_ROOT/templates/nginx.tmpl.conf"
  touch -t 202001010000 "$MM_ROOT/config/livekit.yaml"
  render_templates
  [ "$(_inode "$MM_ROOT/config/nginx.conf")" = "$nginx" ]
  [ "$(file_mode "$MM_ROOT/config/nginx.conf")" = 640 ]
  [ "$MM_ROOT/config/livekit.yaml" -ot "$MM_ROOT/templates/livekit.tmpl.yaml" ]
}

@test "a template that cannot be filled in changes no live file" {
  render_templates
  echo 'server ${MM_DOMAIN} v2'   > "$MM_ROOT/templates/nginx.tmpl.conf"
  echo 'needs ${MM_NOT_SET_HERE}' > "$MM_ROOT/templates/zz-last.tmpl.conf"
  run render_templates
  [ "$status" -ne 0 ]
  [[ "$output" == *"MM_NOT_SET_HERE"* ]] || false
  [ "$(cat "$MM_ROOT/config/nginx.conf")" = "server example.com v1" ]
  [ ! -e "$MM_ROOT/config/zz-last.conf" ]
}

@test "the database init script, which holds two passwords, is never readable by others" {
  echo "x '\${LK_API_SECRET}'" > "$MM_ROOT/templates/mm-postgres-init.tmpl.sql"
  render_templates
  [ "$(file_mode "$MM_ROOT/config/mm-postgres-init.sql")" = 600 ]
}

# ── a server from before the record ──────────────────────────────────────────
# Its next release upgrade replaces the templates. Just before, the old ones can still show
# which files are exactly what they make.

@test "remember_rendered notes the files that are what their templates make, and no other" {
  render_templates; rm "$MM_ROOT"/config/.rendered*
  echo '# mine' >> "$MM_ROOT/config/livekit.yaml"
  ( remember_rendered )
  [ "$(_sum_of .rendered config/nginx.conf)" = "$(_sha256 "$MM_ROOT/config/nginx.conf")" ]
  [ -n "$(_sum_of .rendered docker-compose.yml)" ]
  [ -z "$(_sum_of .rendered config/livekit.yaml)" ]
}

@test "remember_rendered does nothing on a first install, and keeps a record that exists" {
  rm -rf "$MM_ROOT/templates"
  remember_rendered
  [ ! -e "$MM_ROOT/config/.rendered" ]
  mkdir -p "$MM_ROOT/templates" "$MM_ROOT/config"
  echo "abc config/nginx.conf" > "$MM_ROOT/config/.rendered"
  remember_rendered
  [ "$(cat "$MM_ROOT/config/.rendered")" = "abc config/nginx.conf" ]
}

# install.sh reads its settings from the environment before .env; a secret or an old setting
# that rendering left there would win over what the operator passed.
@test "remember_rendered leaves nothing in the environment" {
  ( render_templates ); rm "$MM_ROOT/config/.rendered"     # it does fill the environment
  run bash -c 'source "$1/lib/common.sh"; source "$1/lib/render.sh"; remember_rendered; echo "[${LK_API_SECRET:-}${MM_DOMAIN:-}]"' _ "$DEPLOY_ROOT"
  [ "$status" -eq 0 ]
  [ "$output" = "[]" ]
}

# _install_step DIR [CODE] -- run install.sh's own lines, from its step `config` to the first
# setting it makes, for the release in DIR; CODE comes first.
_install_step() {
  local lines; lines="$(sed -n '/^mm_step config$/,/^MM_TEMP_MODE=/p' "$DEPLOY_ROOT/install.sh")"
  [ "$(wc -l <<<"$lines")" -gt 2 ] || return 99
  bash -c 'set -euo pipefail; source "$1/lib/common.sh"; source "$1/lib/render.sh"; HERE="$2"; eval "$3"; eval "$4"' \
    _ "$DEPLOY_ROOT" "$1" "${2:-}" "$lines"
}
_next_release() {
  mkdir -p "$MM_ROOT/src/deploy/templates"
  echo 'server ${MM_DOMAIN} v2'  > "$MM_ROOT/src/deploy/templates/nginx.tmpl.conf"
  echo 'key ${LK_API_SECRET} v2' > "$MM_ROOT/src/deploy/templates/livekit.tmpl.yaml"
  echo 'services: {} # v2'       > "$MM_ROOT/src/deploy/docker-compose.tmpl.yml"
  echo 'MM_VERSION=0.13.0'       > "$MM_ROOT/src/deploy/versions.env"
}

@test "install.sh notes the old files before it copies the new templates, and which release these are" {
  ( render_templates ); rm "$MM_ROOT/config/.rendered"; echo '# mine' >> "$MM_ROOT/config/livekit.yaml"
  _next_release; echo 'MM_VERSION=0.12.1' > "$MM_ROOT/versions.env"
  _install_step "$MM_ROOT/src/deploy"
  [ "$(_sum_of .rendered config/nginx.conf)" = "$(_sha256 "$MM_ROOT/config/nginx.conf")" ]
  [ -z "$(_sum_of .rendered config/livekit.yaml)" ]
  cmp "$MM_ROOT/src/deploy/templates/nginx.tmpl.conf" "$MM_ROOT/templates/nginx.tmpl.conf"
  cmp "$MM_ROOT/src/deploy/docker-compose.tmpl.yml" "$MM_ROOT/docker-compose.tmpl.yml"
  cmp "$MM_ROOT/src/deploy/versions.env" "$MM_ROOT/versions.env"
  [ "$(cat "$MM_ROOT/templates/.release")" = 0.13.0 ]
}

@test "a copy of the templates that breaks off is marked as such, whatever was there before" {
  _next_release; echo 'MM_VERSION=0.12.1' > "$MM_ROOT/versions.env"
  local before
  for before in 0.12.1 ''; do
    echo "$before" > "$MM_ROOT/templates/.release"; [ -n "$before" ] || rm "$MM_ROOT/templates/.release"
    run _install_step "$MM_ROOT/src/deploy" \
      'cp() { command cp "$HERE/templates/livekit.tmpl.yaml" "$MM_ROOT/templates/"; echo "no space left on device" >&2; return 1; }'
    [ "$status" -eq 1 ] || { echo "$output"; false; }
    [ "$(cat "$MM_ROOT/templates/.release")" = incomplete ] || { echo "$output"; false; }
    [ "$(cat "$MM_ROOT/versions.env")" = 'MM_VERSION=0.12.1' ]
  done
}
