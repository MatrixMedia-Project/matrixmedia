# shellcheck shell=bash
# The page at https://matrix.<domain>/.
#
# Traefik rewrites that address to /_mm/landing/, which mm-web serves from the
# $MM_ROOT/web/landing bind mount. Nothing else fills that folder: Docker creates it
# empty, nginx then answers 403, and self_smoke (which wants 200 there) fails the install.
#
# deploy/landing holds a small welcome page for any self-host: the server's name, links
# to the apps every install serves (studio, dashboard), how to sign in, and the server's
# contact address (--support-email, else the install's --email). landing_fill puts this
# server's values in for the ${MM_DOMAIN} and ${MM_SUPPORT_EMAIL} placeholders.

LANDING_ADDR_RE='^[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}$'
LANDING_DOMAIN_RE='^[A-Za-z0-9.-]+\.[A-Za-z0-9-]+$'

_landing_sha256() { if command -v sha256sum >/dev/null 2>&1; then sha256sum "$@"; else shasum -a 256 "$@"; fi; }

# landing_valid_email ADDR -- 0 when ADDR can be put on the page as written.
landing_valid_email() { [[ "$1" =~ $LANDING_ADDR_RE ]]; }

# landing_fill DIR DOMAIN EMAIL -- put this server's values into every .html file under
# DIR, in place. Both go into sed replacements and HTML, so only plain addresses are
# accepted. A ${MM_...} placeholder left over (one added to the page but not here)
# fails the seed rather than showing up on the server's front page.
landing_fill() {
  local dir="$1" domain="$2" email="$3" f
  [[ "$domain" =~ $LANDING_DOMAIN_RE ]] || { warn "landing: '$domain' is not a domain name"; return 1; }
  landing_valid_email "$email" || { warn "landing: '$email' is not an email address"; return 1; }
  while IFS= read -r -d '' f; do
    # shellcheck disable=SC2016  # ${MM_...} is the literal placeholder text, not a variable
    sed -i.bak \
      -e 's#\${MM_DOMAIN}#'"$domain"'#g' \
      -e 's#\${MM_SUPPORT_EMAIL}#'"$email"'#g' \
      "$f" || return 1
    rm -f "$f.bak"
    if grep -qE '\$\{MM_[A-Z0-9_]+\}' "$f"; then
      warn "landing: $(basename "$f") has a placeholder lib/landing.sh does not fill: $(grep -oE '\$\{MM_[A-Z0-9_]+\}' "$f" | sort -u | tr '\n' ' ')"
      return 1
    fi
  done < <(find "$dir" -type f -name '*.html' -print0)
}

# _landing_manifest DIR -- "sha256  ./path" for every file under DIR, sorted.
_landing_manifest() {
  (cd "$1" && find . -type f | LC_ALL=C sort | while IFS= read -r f; do _landing_sha256 "$f"; done)
}

# _landing_is_ours DEST MANIFEST -- 0 when DEST holds exactly the files an earlier
# seed_landing wrote, unchanged. Anything else is the operator's own site.
_landing_is_ours() {
  [ -f "$2" ] || return 1
  [ "$(_landing_manifest "$1")" = "$(cat "$2")" ]
}

# seed_landing SRC DOMAIN EMAIL -- give this server its front page. Writes into
# $MM_ROOT/web/landing only when that folder is empty (as Docker creates it) or still
# holds exactly what an earlier run put there, so an upgrade refreshes our copy and an
# operator's own site is never touched. The folder itself is kept (never replaced): it is
# bind-mounted into mm-web, which would go on serving a replaced folder's old contents.
seed_landing() {
  local src="$1" domain="$2" email="$3"
  local dest="$MM_ROOT/web/landing" manifest="$MM_ROOT/.landing.sha256" stage
  if [ ! -f "$src/index.html" ]; then
    warn "no front page at $src: https://matrix.$domain/ will answer 403 and the self-smoke will fail."
    return 0
  fi
  mkdir -p "$dest" || return 1
  if [ -n "$(ls -A "$dest")" ] && ! _landing_is_ours "$dest" "$manifest"; then
    log "front page: $dest holds your own site, left as it is"
    return 0
  fi
  stage="$(mktemp -d "$MM_ROOT/.landing.XXXXXX")" || return 1
  (cd "$src" && find . -type f ! -name README.md | while IFS= read -r f; do
     mkdir -p "$stage/$(dirname "$f")" && cp "$f" "$stage/$f" || exit 1
   done) || { rm -rf "$stage"; return 1; }
  landing_fill "$stage" "$domain" "$email" || { rm -rf "$stage"; return 1; }
  # Callers run this as `seed_landing … || die`, which turns set -e off in here: every
  # step is checked by hand. A failed copy empties the folder again, so the next run
  # seeds it instead of taking a half-written copy for the operator's own site.
  rm -f "$manifest"
  find "$dest" -mindepth 1 -delete || { rm -rf "$stage"; return 1; }
  if ! cp -R "$stage/." "$dest/"; then
    find "$dest" -mindepth 1 -delete; rm -rf "$stage"; return 1
  fi
  rm -rf "$stage"
  # After the copy: cp applies the umask to what it creates, and nginx reads these as
  # its own unprivileged user (a root umask of 077 left them unreadable: 403).
  find "$dest" -type d -exec chmod 0755 {} + || return 1
  find "$dest" -type f -exec chmod 0644 {} + || return 1
  _landing_manifest "$dest" > "$manifest" || { rm -f "$manifest"; return 1; }
  log "front page: https://matrix.$domain/ welcomes visitors and shows $email as this server's contact address (public; change it with --support-email)"
}
