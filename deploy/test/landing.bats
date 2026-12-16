load helper

# https://matrix.<domain>/ is rewritten to /_mm/landing/, which mm-web serves from the
# $MM_ROOT/web/landing bind mount. Nothing filled that folder, so a fresh install answered
# 403 there, and self_smoke (which wants 200) failed every fresh install of development.
# lib/landing.sh seeds it with the welcome page in deploy/landing, filled in for the server.

# `[[ ]] || false` and `! … || false` throughout: a failing [[ ]] (on bash < 4.1, macOS
# /bin/bash) or a negated command that is not a test's last command does not fail the test.

setup() {
  setup_tmp
  # shellcheck disable=SC1091
  source "$DEPLOY_ROOT/lib/common.sh"
  # shellcheck disable=SC1091
  source "$DEPLOY_ROOT/lib/landing.sh"
  SITE="$DEPLOY_ROOT/landing"
  DEST="$MM_ROOT/web/landing"
  mkdir -p "$DEST"   # as Docker creates a missing bind source: empty
}
teardown() { teardown_tmp; }

inode() { stat -c '%i' "$1" 2>/dev/null || stat -f '%i' "$1"; }

@test "the repo carries the front page, served where Traefik sends the root" {
  [ -f "$SITE/index.html" ]
  grep -q 'path: /_mm/landing/' "$DEPLOY_ROOT/templates/traefik-dynamic.tmpl.yaml"
  grep -q 'location /_mm/landing/ {' "$DEPLOY_ROOT/templates/nginx.tmpl.conf"
}

# The project's own website (matrixmedia.dev) is internal and stays out of this repo:
# a self-host gets only the generic page.
@test "the front page is the generic page, not a copy of the project's website" {
  [ "$(find "$SITE" -type f | wc -l | tr -d ' ')" = 1 ]
  [ ! -e "$DEPLOY_ROOT/../web/landing" ]
  [ ! -e "$DEPLOY_ROOT/../web/landing-docs" ]
  ! grep -qiE 'steegler|googleapis|<script' "$SITE/index.html" || false
  # Nothing loaded from another server: the only absolute URL is the plain link out.
  [ "$(grep -oE '(src|href)="https?://[^"]*"' "$SITE/index.html")" = 'href="https://matrixmedia.dev/"' ]
}

@test "seed_landing fills the empty folder, readable by nginx whatever the umask" {
  umask 077
  run seed_landing "$SITE" example.test ops@example.org
  [ "$status" -eq 0 ]
  [ -f "$DEST/index.html" ]
  [ "$(file_mode "$DEST")" = 755 ]
  [ "$(file_mode "$DEST/index.html")" = 644 ]
  [ -f "$MM_ROOT/.landing.sha256" ]
  [[ "$output" == *"ops@example.org"* ]] || false     # says the address is public
  # No staging folder left behind.
  [ -z "$(find "$MM_ROOT" -maxdepth 1 -name '.landing.*' -type d)" ]
}

@test "the page shows this server's name, apps, sign-in and contact" {
  seed_landing "$SITE" example.test ops+mm@example.org
  grep -q '<title>matrix.example.test · MatrixMedia</title>' "$DEST/index.html"
  grep -q '<h1>matrix.example.test</h1>' "$DEST/index.html"
  grep -q 'href="/_mm/studio/"' "$DEST/index.html"
  grep -q 'href="/_mm/dashboard/"' "$DEST/index.html"
  grep -q '@yourname:example.test' "$DEST/index.html"
  grep -q 'https://matrix.example.test</code>' "$DEST/index.html"
  grep -q '<a href="mailto:ops+mm@example.org">ops+mm@example.org</a>' "$DEST/index.html"
  ! grep -qE '\$\{MM_[A-Z0-9_]+\}' "$DEST/index.html" || false
}

# Guards later edits of deploy/landing: a placeholder lib/landing.sh does not know would
# otherwise show up literally on every self-host's front page.
@test "a placeholder the seeder does not fill fails the seed and writes nothing" {
  mkdir -p "$MM_ROOT/src"
  printf '<p>${MM_DOMAIN} ${MM_NEW_THING}</p>\n' > "$MM_ROOT/src/index.html"
  run seed_landing "$MM_ROOT/src" example.test ops@example.org
  [ "$status" -ne 0 ]
  [[ "$output" == *'${MM_NEW_THING}'* ]] || false
  [ -z "$(ls -A "$DEST")" ]
  [ -z "$(find "$MM_ROOT" -maxdepth 1 -name '.landing.*' -type d)" ]
}

@test "seed_landing never touches an operator's own site" {
  echo '<p>my server</p>' > "$DEST/index.html"
  mkdir -p "$DEST/docs"; echo 'mine' > "$DEST/docs/about.html"
  run seed_landing "$SITE" example.test ops@example.org
  [ "$status" -eq 0 ]
  [ "$(cat "$DEST/index.html")" = '<p>my server</p>' ]
  [ "$(cat "$DEST/docs/about.html")" = mine ]
  [ "$(find "$DEST" -type f | wc -l | tr -d ' ')" = 2 ]
  [ ! -f "$MM_ROOT/.landing.sha256" ]
}

@test "seed_landing refreshes its own copy in place (the bind mount keeps working)" {
  seed_landing "$SITE" example.test first@example.org
  before="$(inode "$DEST")"
  run seed_landing "$SITE" example.test second@example.org
  [ "$status" -eq 0 ]
  grep -rq 'second@example.org' "$DEST"
  ! grep -rq 'first@example.org' "$DEST" || false
  [ "$(inode "$DEST")" = "$before" ]
}

@test "seed_landing leaves its copy alone once the operator has edited it" {
  seed_landing "$SITE" example.test first@example.org
  echo '<!-- edited -->' >> "$DEST/index.html"
  run seed_landing "$SITE" example.test second@example.org
  [ "$status" -eq 0 ]
  grep -q 'edited' "$DEST/index.html"
  ! grep -rq 'second@example.org' "$DEST" || false
}

@test "seed_landing leaves its copy alone once the operator has added a file" {
  seed_landing "$SITE" example.test first@example.org
  echo 'mine' > "$DEST/extra.html"
  run seed_landing "$SITE" example.test second@example.org
  [ "$status" -eq 0 ]
  [ -f "$DEST/extra.html" ]
  ! grep -rq 'second@example.org' "$DEST" || false
}

@test "a copy that fails part-way says so and leaves the folder for the next run" {
  seed_landing "$SITE" example.test first@example.org
  mkdir -p "$MM_ROOT/bin"
  printf '#!/usr/bin/env bash\n[ "$1" = -R ] && exit 1\nexec /bin/cp "$@"\n' > "$MM_ROOT/bin/cp"
  chmod +x "$MM_ROOT/bin/cp"
  PATH="$MM_ROOT/bin:$PATH" run seed_landing "$SITE" example.test second@example.org
  [ "$status" -ne 0 ]
  [[ "$output" != *"welcomes visitors"* ]] || false
  [ -z "$(ls -A "$DEST")" ]
  [ ! -f "$MM_ROOT/.landing.sha256" ]
  rm "$MM_ROOT/bin/cp"
  run seed_landing "$SITE" example.test second@example.org
  [ "$status" -eq 0 ]
  grep -rq 'second@example.org' "$DEST"
}

@test "an address that is not plain is refused and nothing is written" {
  for bad in 'not-an-address' 'a#b@example.org' 'a@example.org&x=1' 'a b@example.org'; do
    run seed_landing "$SITE" example.test "$bad"
    [ "$status" -ne 0 ] || { echo "accepted: $bad"; false; }
  done
  run seed_landing "$SITE" 'bad domain' ops@example.org
  [ "$status" -ne 0 ]
  [ -z "$(ls -A "$DEST")" ]
  [ -z "$(find "$MM_ROOT" -maxdepth 1 -name '.landing.*' -type d)" ]
}

@test "a missing front page source warns and writes nothing" {
  run seed_landing "$MM_ROOT/nowhere" example.test ops@example.org
  [ "$status" -eq 0 ]
  [[ "$output" == *"403"* ]] || false
  [ -z "$(ls -A "$DEST")" ]
}

@test "install.sh sources lib/landing.sh and seeds the front page before it starts the stack" {
  grep -qE '^for f in .* landing; do$' "$DEPLOY_ROOT/install.sh"
  seed_at="$(grep -n '^seed_landing "\$HERE/landing" "\$DOMAIN" "\$SUPPORT_EMAIL"' "$DEPLOY_ROOT/install.sh" | cut -d: -f1)"
  up_at="$(grep -n '^stack_up matrixmedia$' "$DEPLOY_ROOT/install.sh" | cut -d: -f1)"
  [ -n "$seed_at" ] && [ -n "$up_at" ]
  [ "$seed_at" -lt "$up_at" ]
}

@test "install.sh keeps --support-email across re-runs" {
  # Read back from .env when not given again, and written to .env when set.
  grep -qE '^ +MM_MEDIA_WORKER MM_MEDIA_WORKER_ORPHAN_DELETE MM_SUPPORT_EMAIL; do$' "$DEPLOY_ROOT/install.sh"
  grep -qE '^ +MM_MEDIA_WORKER MM_MEDIA_WORKER_ORPHAN_DELETE MM_SUPPORT_EMAIL MM_BACKUP_KEEP_DAYS; do$' "$DEPLOY_ROOT/install.sh"
}

@test "install.sh --dry-run takes --support-email and refuses one that is not plain" {
  run bash "$DEPLOY_ROOT/install.sh" --dry-run --domain ci.example.com --email a@b.co --support-email help@ci.example.com
  [ "$status" -eq 0 ]
  run bash "$DEPLOY_ROOT/install.sh" --dry-run --domain ci.example.com --email a@b.co --support-email 'x"<b>@ci.example.com'
  [ "$status" -ne 0 ]
  run bash "$DEPLOY_ROOT/install.sh" --help
  [[ "$output" == *"--support-email"* ]] || false
}

# The e2e harness copies only deploy/ to the test server, so the page must live there.
@test "the front page ships inside deploy/, which the e2e harness copies" {
  run bash "$DEPLOY_ROOT/test/e2e-vps.sh" --dry-run
  [ "$status" -eq 0 ]
  [[ "$output" == *"root@<vm-ip>:/root/deploy"* ]] || false
  [[ "$output" != *"web/landing"* ]] || false
  [ -f "$DEPLOY_ROOT/landing/index.html" ]
}
