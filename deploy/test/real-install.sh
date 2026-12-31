#!/usr/bin/env bash
# Installs a real server on this machine, the way docs/install-agent.md tells it, and checks it.
# Only for a machine that is thrown away afterwards: .github/workflows/real-install.yml, or an
# empty VPS. Needs root and what install.sh needs, 20 GB free among it.
#
#   real-install.sh IP            with the images of the last release (deploy/versions.env)
#   real-install.sh IP --build    with images built from this checkout
#   real-install.sh --remove      takes everything away again
#
# IP is this machine's address, also a private one. The server gets a throwaway name from it.
set -euo pipefail
here="$(cd "$(dirname "$0")/.." && pwd)"
step() { printf '\n======== %s\n' "$*"; }

if [ "${1:-}" = --remove ]; then
  step "remove the server"
  ids="$(docker ps -aq --filter label=com.docker.compose.project=matrixmedia)"
  # shellcheck disable=SC2086
  [ -z "$ids" ] || docker rm -fv $ids >/dev/null
  volumes="$(docker volume ls -q --filter label=com.docker.compose.project=matrixmedia)"
  # shellcheck disable=SC2086
  [ -z "$volumes" ] || docker volume rm $volumes >/dev/null
  rm -rf /opt/mm
  exit 0
fi

export MM_PUBLIC_IP="${1:?the address of this machine}" MM_ALLOW_PRIVATE_IP=1
shift
install=(bash "$here/install.sh" --no-domain --non-interactive "$@")

step "install"
"${install[@]}"
step "mmctl doctor"
mmctl doctor
step "mmctl backup"
mmctl backup
step "mmctl check"
mmctl check
# A second run has to take the server as it is: that is how an install that broke off is
# repaired. It makes a backup first and signs nobody in.
step "install again"
"${install[@]}"
step "every container"
mmctl status
step "THE SERVER WORKS: https://matrix.${MM_PUBLIC_IP//./-}.sslip.io"
