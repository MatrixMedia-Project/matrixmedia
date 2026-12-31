# shellcheck shell=bash
# Pure helpers (unit-tested) + preflight() orchestrator (runs on the target VPS).

# check_public_ip IP -- 0 if a routable public IPv4, 1 for RFC1918/CGNAT/loopback/garbage.
check_public_ip() {
  local ip="$1"
  case "$ip" in
    10.*|192.168.*|127.*|169.254.*) return 1 ;;
    172.1[6-9].*|172.2[0-9].*|172.3[0-1].*) return 1 ;;
    100.6[4-9].*|100.[7-9][0-9].*|100.1[01][0-9].*|100.12[0-7].*) return 1 ;;  # CGNAT 100.64/10
    *.*.*.*) return 0 ;;
    *) return 1 ;;
  esac
}

# detect_public_ip -- this host's public IPv4: MM_PUBLIC_IP when the operator sets it (a
# host whose outgoing traffic leaves through another address, or where ifconfig.me is
# blocked), else the address ifconfig.me or ipify sees.
detect_public_ip() {
  if [ -n "${MM_PUBLIC_IP:-}" ]; then echo "$MM_PUBLIC_IP"; return 0; fi
  curl -fsS4 --max-time 10 https://ifconfig.me || curl -fsS4 --max-time 10 https://api.ipify.org
}

# public_ip_usable IP -- check_public_ip, except that MM_ALLOW_PRIVATE_IP=1 with an explicit
# MM_PUBLIC_IP also accepts a private address: a lab or LAN install (a test VM, a laptop),
# whose calls and streams reach only devices on that network. Never the default.
public_ip_usable() {
  check_public_ip "$1" && return 0
  [ "${MM_ALLOW_PRIVATE_IP:-0}" = 1 ] && [ -n "${MM_PUBLIC_IP:-}" ] || return 1
  case "$1" in 10.*|192.168.*|172.1[6-9].*|172.2[0-9].*|172.3[0-1].*) return 0 ;; esac
  return 1
}

# check_min LABEL HAVE NEED -- 0 if HAVE>=NEED, else warn + 1.
check_min() { local label="$1" have="$2" need="$3"; [ "$have" -ge "$need" ] || { warn "$label too low: have $have, need $need"; return 1; }; }

# check_ram MEMTOTAL_KB NEED_GB -- 0 if this is at least a NEED_GB machine, else warn + 1.
#
# MemTotal is what is left after firmware and the kernel take their share (and a crash
# kernel, where kdump is on, up to 512 MiB), so a "4 GB" VPS reports 3.4-3.9 GiB. Flooring
# that to whole GiB and comparing against 4 rejected exactly the documented minimum.
# Allow a 20% shortfall: a 4 GB plan always passes, a 3 GB plan (~2.8 GiB) never does.
check_ram() {
  local kb="$1" need="$2"
  [ "$kb" -ge $(( need * 1048576 * 4 / 5 )) ] \
    || { warn "RAM too low: have $(( kb / 1024 )) MiB, need a ${need} GB machine"; return 1; }
}

# ── Pure helpers (unit-tested) ────────────────────────────────────────────────

# clock_skew_secs REMOTE_EPOCH LOCAL_EPOCH -- absolute difference in seconds.
#
# Synapse federation signs events with a timestamp and remote servers reject anything too
# far out. A VPS with a dead/absent NTP client silently federates with nobody, and the
# operator sees "my server works but nobody can talk to me" with no error pointing at the
# clock.
clock_skew_secs() {
  local a="$1"
  local b="$2"
  # Separate statements deliberately: under `set -u`, referencing `a` in an arithmetic
  # expansion within the SAME `local` declaration is an unbound-variable error.
  local d=$(( a - b ))
  [ "$d" -lt 0 ] && d=$(( -d ))
  echo "$d"
}

# check_clock_skew MAX_SECS -- 0 if the host clock is within MAX_SECS of a public source.
check_clock_skew() {
  local max="${1:-30}" remote local_e skew
  # HTTP Date from a stable host. Not NTP-accurate, but a minute-scale drift is the thing
  # that breaks federation, and this catches it with no extra dependency.
  remote="$(curl -fsSI https://matrix.org 2>/dev/null | awk -F': ' 'tolower($1)=="date"{print $2}' | tr -d '\r')"
  [ -n "$remote" ] || { warn "clock: could not reach a time source; skipping skew check"; return 0; }
  remote="$(date -u -d "$remote" +%s 2>/dev/null || date -u -jf '%a, %d %b %Y %T %Z' "$remote" +%s 2>/dev/null)"
  [ -n "$remote" ] || { warn "clock: could not parse a remote date; skipping skew check"; return 0; }
  local_e="$(date -u +%s)"
  skew="$(clock_skew_secs "$remote" "$local_e")"
  [ "$skew" -le "$max" ] || {
    warn "clock skew ${skew}s (max ${max}s) — Synapse federation will reject your events. Fix NTP: systemctl enable --now systemd-timesyncd"
    return 1
  }
}

# udp_range_valid START END -- 0 if a usable, correctly-ordered UDP port range.
#
# LiveKit and mm-switch carry ALL media over UDP in this range. If it is malformed, or the
# host firewall does not pass it, every call and every stream connects and then plays
# nothing — audio/video simply never arrives, while HTTP health checks stay green. It is
# the single most common self-host failure and the hardest to diagnose from the symptom.
udp_range_valid() {
  local start="$1" end="$2"
  case "$start$end" in *[!0-9]*|'') return 1 ;; esac
  [ "$start" -ge 1024 ] && [ "$end" -le 65535 ] && [ "$start" -lt "$end" ]
}

# check_udp_range START END -- validate the range and warn if a firewall obviously blocks it.
check_udp_range() {
  local start="$1" end="$2"
  udp_range_valid "$start" "$end" || die "invalid media UDP range ${start}-${end} (need 1024 <= start < end <= 65535)"
  # ufw is the default on Ubuntu, which is what most operators run.
  if command -v ufw >/dev/null 2>&1 && ufw status 2>/dev/null | grep -qi '^Status: active'; then
    ufw status 2>/dev/null | grep -q "${start}:${end}/udp" ||       warn "ufw is active but does not allow ${start}:${end}/udp — calls and streams will connect and then carry NO media. Fix: ufw allow ${start}:${end}/udp"
  fi
}

# check_all_udp_ranges -- every UDP range the compose file actually publishes.
# LiveKit 50000-50020, coturn relay 50021-50040, mm-switch 50100-50300.
check_all_udp_ranges() {
  check_udp_range "${LK_UDP_START:-50000}"  "${LK_UDP_END:-50020}"
  check_udp_range "${TURN_UDP_START:-50021}" "${TURN_UDP_END:-50040}"
  check_udp_range "${MM_UDP_START:-50100}"  "${MM_UDP_END:-50300}"
}

# aaaa_is_a_trap HAS_AAAA HAS_PUBLIC_V6 -- 0 (a problem) when the domain advertises AAAA
# but this host has no public IPv6.
#
# Clients and federating servers prefer AAAA. If DNS advertises one that does not lead
# here, they connect to nothing — and the operator, testing over IPv4, sees a working
# server. Silent, and invisible from the box.
aaaa_is_a_trap() {
  local has_aaaa="$1" has_v6="$2"
  [ "$has_aaaa" = "yes" ] && [ "$has_v6" != "yes" ]
}

# check_aaaa DOMAIN -- warn when DNS advertises IPv6 this host cannot serve.
check_aaaa() {
  local domain="$1" has_aaaa=no has_v6=no
  command -v getent >/dev/null 2>&1 || return 0
  # glibc answers an A-only name with IPv4-mapped addresses (::ffff:a.b.c.d): not an AAAA.
  getent ahostsv6 "$domain" 2>/dev/null | grep -v '^::ffff:' | grep -q . && has_aaaa=yes
  curl -fsS6 --max-time 5 https://api64.ipify.org >/dev/null 2>&1 && has_v6=yes
  if aaaa_is_a_trap "$has_aaaa" "$has_v6"; then
    warn "$domain has an AAAA record but this host has no public IPv6 — v6-preferring clients and federating servers will reach nothing. Remove the AAAA, or give the host working IPv6."
  fi
}

# port_is_ours PORT -- 0 if the listener on PORT belongs to OUR compose project.
#
# Re-running the installer on a host that already runs MatrixMedia must CONVERGE, not
# abort. The old check died on "port 80 already in use" — which is true, and it is our own
# Traefik. So the installer could be run exactly once, ever, and never again to repair a
# half-finished install.
port_is_ours() {
  local port="$1"
  docker ps --filter 'label=com.docker.compose.project=matrixmedia' --format '{{.Ports}}' 2>/dev/null     | grep -q ":${port}->"
}

# port_taken PORT -- 0 if something listens where our Traefik is going to: on any address, since
# Docker cannot publish a port on all of them then, or with MM_BIND_IP on that one or on all.
port_taken() {
  local at
  at="$(ss -ltn "( sport = :$1 )" 2>/dev/null | sed -nE 's/^LISTEN +[0-9]+ +[0-9]+ +([^ ]+).*/\1/p')"
  [ -n "$at" ] || return 1
  [ -n "${MM_BIND_IP:-}" ] || return 0
  printf '%s\n' "$at" | grep -qE "^(0\.0\.0\.0|\*|\[::\]|${MM_BIND_IP//./\\.}):$1\$"
}

# docker_install_needed -- 0 when docker or the compose v2 plugin is absent.
docker_install_needed() {
  command -v docker >/dev/null 2>&1 || return 0
  docker compose version >/dev/null 2>&1 || return 0
  return 1
}

# install_docker -- install docker engine + compose v2 via the official
# convenience script. Idempotent (the script itself no-ops on reinstall);
# Debian/Ubuntu is already this installer's supported base.
install_docker() {
  log "docker not found — installing via get.docker.com"
  curl -fsSL https://get.docker.com | sh || die "docker install failed; install docker manually and re-run"
  systemctl enable --now docker 2>/dev/null || true
}

# check_arch MACHINE -- 0 for x86-64 (`uname -m`: x86_64, or amd64), else say why + 1.
#
# CI publishes the first-party images for linux/amd64 only (.github/workflows/
# build-images.yml). On an ARM host the install got as far as the pull, minutes in, and
# then failed on "no matching manifest", which says nothing about the architecture.
check_arch() {
  case "$1" in
    x86_64|amd64) return 0 ;;
    *) warn "this server's CPU is $1, but the MatrixMedia images are built for x86-64 (amd64) only, so they cannot run here. Use an x86-64 server (for example Hetzner cx/cpx/ccx, not cax; AWS non-Graviton)."
       return 1 ;;
  esac
}

# preflight [DOMAIN] -- full host validation; sets/export PUBLIC_IP; die on hard failures.
#
# DOMAIN is handed in, not read from MM_DOMAIN: install.sh writes MM_DOMAIN only after
# preflight has run, so the AAAA check never ran. Empty (a --no-domain install, whose
# sslip.io name is derived from the PUBLIC_IP found here) skips the DNS checks.
preflight() {
  local domain="${1:-}"
  # First: nothing else is worth installing or probing on a host that cannot run the images.
  check_arch "$(uname -m)" || die "unsupported CPU architecture: $(uname -m) (need x86-64/amd64)"
  require_cmd openssl; require_cmd curl
  if docker_install_needed; then install_docker; fi
  require_cmd docker
  { command -v envsubst >/dev/null && command -v dig >/dev/null; } || { log "installing gettext-base/jq/dnsutils"; apt-get update -qq && apt-get install -y -qq gettext-base jq dnsutils; }
  docker compose version >/dev/null 2>&1 || die "docker compose v2 plugin required"
  local mem_kb disk_gb
  mem_kb=$(awk '/MemTotal/{print $2}' /proc/meminfo)
  disk_gb=$(( $(df -Pk /opt 2>/dev/null | awk 'NR==2{print $4}') / 1024 / 1024 ))
  check_ram "$mem_kb" 4 || die "need a server with at least 4 GB of RAM"
  check_min "Disk(GB)" "$disk_gb" 20 || die "need >=20GB free on /opt"
  PUBLIC_IP="$(detect_public_ip)" || true
  public_ip_usable "$PUBLIC_IP" || die "host has no public IPv4 ($PUBLIC_IP); calls need a public IP"
  check_public_ip "$PUBLIC_IP" || warn "LAN install on private address $PUBLIC_IP (MM_ALLOW_PRIVATE_IP=1): calls and streams work only for devices on this network"
  export PUBLIC_IP
  [ -z "${MM_BIND_IP:-}" ] || [[ "$MM_BIND_IP" =~ ^[0-9]{1,3}(\.[0-9]{1,3}){3}$ ]] \
    || die "MM_BIND_IP='$MM_BIND_IP' is not an IPv4 address"
  local p
  for p in 80 443; do
    if port_taken "$p"; then
      # Converge, don't abort: our own Traefik holding :80 is the expected state on a
      # re-run (repairing a half-finished install), not a conflict.
      if port_is_ours "$p"; then
        log "port $p is held by our own stack — converging"
      else
        die "port $p already in use by something that is not MatrixMedia. If that only listens on another address of this server, set MM_BIND_IP to the address MatrixMedia is to use (deploy/README.md)"
      fi
    fi
  done

  check_clock_skew 30 || true          # warns; a skewed clock breaks federation silently
  check_all_udp_ranges
  if [ -n "$domain" ]; then check_aaaa "$domain"; fi

  log "preflight OK: $(( mem_kb / 1024 ))MiB RAM, ${disk_gb}GB disk, public IP $PUBLIC_IP"
}
