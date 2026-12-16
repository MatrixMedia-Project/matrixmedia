# shellcheck shell=bash
# Guided setup: the "one command" front end of install.sh.
#
# `curl …/install.sh | sudo bash` with no flags lands here when a person is at a terminal.
# It checks the server, asks the few things install.sh needs (the address, the owner's
# account, payments), shows a summary to confirm, then runs install.sh again with the
# answers as ordinary flags and draws its steps as a checklist (the progress protocol in
# lib/common.sh). So what the wizard runs is exactly what an operator could have typed;
# the flags path itself is unchanged.
#
# Terminal I/O goes through /dev/tty, never stdin: piped, stdin is the script's own text
# (the bootstrap at the top of install.sh re-runs with </dev/null). With no terminal at
# all (cloud-init, CI, `ssh host cmd` without -t) the wizard never starts.

WZ_IN="${WZ_IN:-/dev/tty}"
WZ_OUT="${WZ_OUT:-/dev/tty}"

# ── Pure helpers (unit-tested in test/wizard.bats) ───────────────────────────

# wizard_tty_ok -- 0 when the terminal opens for both questions and answers. Opening
# /dev/tty fails (ENXIO) in a process without a controlling terminal; `[ -r /dev/tty ]`
# would not notice, because the device node is always there.
wizard_tty_ok() { { : <"$WZ_IN" >"$WZ_OUT"; } 2>/dev/null; }

# wz_stat_foreground STAT -- 0 when the process whose /proc/<pid>/stat line is STAT is in
# its terminal's foreground process group (or has no terminal at all). Fields after the
# ")" that closes the command name: state ppid pgrp session tty_nr tpgid ...
wz_stat_foreground() {
  local rest="${1##*) }"
  # shellcheck disable=SC2086
  set -- $rest
  [ "${6:--1}" = -1 ] || [ "$6" = "$3" ]
}

# wizard_tty_foreground -- 0 unless this shell sits in a background process group of its
# terminal, where every read of /dev/tty fails with EIO. That is `curl … | sudo bash` on
# Ubuntu 22.04+/Debian 12: their sudoers set use_pty, and sudo then runs a command whose
# stdin is not a terminal in the background of its own pty. No /proc: assume foreground.
wizard_tty_foreground() {
  local st
  st="$(cat "/proc/$$/stat" 2>/dev/null)" || return 0
  wz_stat_foreground "$st"
}

# wizard_wanted NONINT_FLAG MODE_FLAGS NODOMAIN -- 0 when install.sh should start the
# guided setup: no --non-interactive, no --domain/--vendor-subdomain (MODE_FLAGS is their
# values run together), no --no-domain, and a terminal to ask in.
wizard_wanted() {
  [ "$1" -eq 0 ] && [ -z "$2" ] && [ "${3:-0}" -eq 0 ] && wizard_tty_ok
}

# wz_clean_domain TEXT -- what people paste as a domain, reduced to the name: lowercase,
# no scheme, path, port or trailing dot.
wz_clean_domain() {
  local d
  d="$(printf '%s' "$1" | tr '[:upper:]' '[:lower:]' | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//')"
  d="${d#http://}"; d="${d#https://}"; d="${d%%/*}"; d="${d%%:*}"; d="${d%.}"
  printf '%s\n' "$d"
}

# wz_valid_domain D -- 0 for a DNS name of two or more labels whose last starts with a letter.
wz_valid_domain() {
  [[ "$1" =~ ^([a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z]([a-z0-9-]{0,61}[a-z0-9])?$ ]]
}

# wz_valid_localpart U -- an owner name bootstrap_owner accepts (lowercase Matrix localpart,
# not mm-core's own service account).
wz_valid_localpart() {
  [[ "$1" =~ ^[a-z0-9._=/-]+$ ]] && [ "$1" != "${MM_SERVICE_USER:-mm-core}" ]
}

# wz_valid_email E -- the check install.sh applies to the front page's contact address
# (landing_valid_email, lib/landing.sh) when that lib is loaded, else a plain one.
wz_valid_email() {
  if declare -F landing_valid_email >/dev/null; then landing_valid_email "$1"; return; fi
  [[ "$1" =~ ^[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}$ ]]
}

# wz_resolve HOST -- the first IPv4 address HOST resolves to (empty when none). getent, not
# dig: dnsutils is installed by preflight, which has not run yet.
wz_resolve() { getent ahostsv4 "$1" 2>/dev/null | awk 'NR==1{print $1}' || true; }

# wz_dns_state HOST IP -- "ok" when HOST resolves to IP, "missing" when it does not
# resolve, else the other address it points at.
wz_dns_state() {
  local got
  got="$(wz_resolve "$1")"
  if [ -z "$got" ]; then echo missing; elif [ "$got" = "$2" ]; then echo ok; else echo "$got"; fi
}

# wz_install_args -- WZ_ARGS: the install.sh flags for the answers in WZ_MODE (temp|domain|
# rerun), WZ_DOMAIN, WZ_EMAIL, WZ_USER, WZ_DEMO and WZ_KEEP_OWNER (1: a finished install,
# whose owner account stays as it is), plus --build / --support-email when install.sh was
# given them. The password never goes on the command line (every local user can read it
# in `ps`): it travels in MM_ADMIN_PASS.
wz_install_args() {
  WZ_ARGS=()
  case "$WZ_MODE" in
    temp)   WZ_ARGS+=(--no-domain) ;;
    domain|rerun)
      if [ "$WZ_DOMAIN" = "" ]; then WZ_ARGS+=(--no-domain); else WZ_ARGS+=(--domain "$WZ_DOMAIN"); fi
      ;;
  esac
  if [ -n "$WZ_EMAIL" ]; then WZ_ARGS+=(--email "$WZ_EMAIL"); fi
  # A finished install keeps its owner account as it is (bootstrap_owner): no owner flags.
  # An unfinished one has none yet, so it gets the owner asked for again.
  if [ "${WZ_KEEP_OWNER:-0}" != 1 ] && [ -n "$WZ_USER" ]; then WZ_ARGS+=(--admin-user "$WZ_USER"); fi
  if [ "$WZ_DEMO" = true ]; then WZ_ARGS+=(--demo); fi
  if [ "${BUILD_NATIVE:-false}" = true ]; then WZ_ARGS+=(--build); fi
  if [ -n "${MM_SUPPORT_EMAIL:-}" ]; then WZ_ARGS+=(--support-email "$MM_SUPPORT_EMAIL"); fi
  WZ_ARGS+=(--non-interactive)
}

# wz_progress FILE -- "<n> <total> <id>" of the latest step in progress FILE, "0 0 -" before
# the first, "done" once the install finished.
wz_progress() {
  local last
  last="$(grep -a -E '^(step|done)	' "$1" 2>/dev/null | tail -n 1 || true)"
  case "$last" in
    done*) echo "done" ;;
    step*) printf '%s\n' "$last" | awk -F'\t' '{print $2, $3, $4}' ;;
    *)     echo "0 0 -" ;;
  esac
}

# wz_strip_ansi -- stdin without terminal colour codes.
wz_strip_ansi() { sed $'s/\033\\[[0-9;]*[A-Za-z]//g'; }

# wz_last_note LOG -- the newest installer message in LOG ("[mm] …" lines), plain text.
wz_last_note() {
  tail -n 400 "$1" 2>/dev/null | grep -a '\[mm\]' | tail -n 1 | wz_strip_ansi \
    | sed -e 's/^.*\[mm\] //' -e 's/^WARN: //' || true
}

# wz_fmt_secs N -- N seconds as m:ss.
wz_fmt_secs() { printf '%d:%02d' $(( $1 / 60 )) $(( $1 % 60 )); }

# ── Terminal ──────────────────────────────────────────────────────────────────

wz_ui_init() {
  exec 3<"$WZ_IN" 4>"$WZ_OUT"
  WZ_B=""; WZ_D=""; WZ_G=""; WZ_R=""; WZ_Y=""; WZ_C=""; WZ_N=""; WZ_FANCY=0
  if [ "${TERM:-dumb}" != dumb ] && [ -z "${NO_COLOR:-}" ] && [ -t 4 ]; then
    WZ_B=$'\033[1m'; WZ_D=$'\033[2m'; WZ_G=$'\033[32m'; WZ_R=$'\033[31m'
    WZ_Y=$'\033[33m'; WZ_C=$'\033[36m'; WZ_N=$'\033[0m'; WZ_FANCY=1
  fi
  case "${LC_ALL:-${LC_CTYPE:-${LANG:-}}}" in
    *UTF-8*|*utf-8*|*UTF8*|*utf8*)
      WZ_OK="✓"; WZ_BAD="✗"; WZ_TODO="·"; WZ_DOT="•"; WZ_RULE="────────────────────────────────────────────────────────────"
      WZ_SPIN=(⠋ ⠙ ⠹ ⠸ ⠼ ⠴ ⠦ ⠧ ⠇ ⠏) ;;
    *)
      WZ_OK="+"; WZ_BAD="x"; WZ_TODO="-"; WZ_DOT="*"; WZ_RULE="------------------------------------------------------------"
      WZ_SPIN=('|' '/' '-' "\\") ;;
  esac
  WZ_COLS=80
  local size
  size="$(stty size <&4 2>/dev/null || true)"
  if [ -n "$size" ]; then WZ_COLS="${size#* }"; fi
  [ "$WZ_COLS" -ge 40 ] 2>/dev/null || WZ_COLS=80
}

wz_say()  { printf '%s\n' "$*" >&4; }
wz_note() { printf '  %s%s%s\n' "$WZ_D" "$*" "$WZ_N" >&4; }
wz_err()  { printf '  %s%s %s%s\n' "$WZ_R" "$WZ_BAD" "$*" "$WZ_N" >&4; }
wz_good() { printf '  %s%s%s %s\n' "$WZ_G" "$WZ_OK" "$WZ_N" "$*" >&4; }

# wz_header SUBTITLE -- clear the screen and draw the title bar.
wz_header() {
  if [ "$WZ_FANCY" = 1 ]; then printf '\033[H\033[2J' >&4; else printf '\n' >&4; fi
  printf '\n  %sMatrixMedia server setup%s%s\n' "$WZ_B" "$WZ_N" "${1:+$WZ_D  ·  $1$WZ_N}" >&4
  printf '  %s%s%s\n\n' "$WZ_C" "$WZ_RULE" "$WZ_N" >&4
}

# wz_read VAR [-s] -- one line from the terminal into VAR (-s: not echoed). A closed
# terminal ends the setup: there is nobody left to answer.
wz_read() {
  local __wz_line=""
  if [ "${2:-}" = -s ]; then
    IFS= read -r -s __wz_line <&3 || { wz_say ""; wz_err "No answer (the terminal closed). Nothing was installed."; exit 1; }
    printf '\n' >&4
  else
    IFS= read -r __wz_line <&3 || { wz_say ""; wz_err "No answer (the terminal closed). Nothing was installed."; exit 1; }
  fi
  __wz_line="$(printf '%s' "$__wz_line" | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//')"
  printf -v "$1" '%s' "$__wz_line"
}

# wz_ask VAR PROMPT [DEFAULT] -- a line, or DEFAULT when the answer is empty.
wz_ask() {
  local __wz_a
  if [ -n "${3:-}" ]; then
    printf '  %s %s[%s]%s: ' "$2" "$WZ_D" "$3" "$WZ_N" >&4
  else
    printf '  %s: ' "$2" >&4
  fi
  wz_read __wz_a
  [ -n "$__wz_a" ] || __wz_a="${3:-}"
  printf -v "$1" '%s' "$__wz_a"
}

# wz_choose VAR MAX DEFAULT -- a number from 1 to MAX (DEFAULT on Enter).
wz_choose() {
  local __wz_c
  while :; do
    printf '\n  Choose 1-%s %s[%s]%s: ' "$2" "$WZ_D" "$3" "$WZ_N" >&4
    wz_read __wz_c
    [ -n "$__wz_c" ] || __wz_c="$3"
    case "$__wz_c" in
      *[!0-9]*|'') ;;
      *) if [ "$__wz_c" -ge 1 ] && [ "$__wz_c" -le "$2" ]; then printf -v "$1" '%s' "$__wz_c"; return 0; fi ;;
    esac
    wz_err "Type a number from 1 to $2."
  done
}

# wz_yes QUESTION DEFAULT(y|n) -- 0 for yes.
wz_yes() {
  local __wz_y hint="[Y/n]"
  [ "$2" = y ] || hint="[y/N]"
  while :; do
    printf '  %s %s%s%s ' "$1" "$WZ_D" "$hint" "$WZ_N" >&4
    wz_read __wz_y
    [ -n "$__wz_y" ] || __wz_y="$2"
    case "$__wz_y" in
      y|Y|yes|YES|Yes) return 0 ;;
      n|N|no|NO|No)    return 1 ;;
    esac
  done
}

wz_pause() { local __wz_p; printf '\n  %sPress Enter to continue, or Ctrl-C to quit.%s ' "$WZ_D" "$WZ_N" >&4; wz_read __wz_p; }

# ── Screens ───────────────────────────────────────────────────────────────────

wz_need_root() {
  [ "$(id -u)" -eq 0 ] && return 0
  wz_err "Setup must run as root. Run it again with sudo:"
  wz_say "      sudo bash -c \"\$(curl -fsSL https://raw.githubusercontent.com/MatrixMedia-Project/matrixmedia/main/deploy/install.sh)\""
  exit 1
}

# wz_check_line OK LABEL DETAIL
wz_check_line() {
  if [ "$1" = ok ]; then
    printf '  %s%s%s %-22s %s\n' "$WZ_G" "$WZ_OK" "$WZ_N" "$2" "$3" >&4
  elif [ "$1" = info ]; then
    printf '  %s%s%s %-22s %s\n' "$WZ_Y" "$WZ_DOT" "$WZ_N" "$2" "$3" >&4
  else
    printf '  %s%s %-22s %s%s\n' "$WZ_R" "$WZ_BAD" "$2" "$3" "$WZ_N" >&4
    WZ_HARD_FAIL=1
  fi
}

# wz_server_checks -- the parts of preflight that would stop the install, checked before any
# question is asked. preflight runs them all again inside install.sh. Sets WZ_IP.
wz_server_checks() {
  local mem_kb disk_gb p busy=""
  WZ_HARD_FAIL=0
  wz_say "  Checking this server…"; wz_say ""
  if check_arch "$(uname -m)" 2>/dev/null; then wz_check_line ok "Processor" "$(uname -m)"
  else wz_check_line bad "Processor" "$(uname -m): the MatrixMedia images need an x86-64 (amd64) server"; fi

  mem_kb="$(awk '/MemTotal/{print $2}' /proc/meminfo 2>/dev/null || echo 0)"
  if check_ram "${mem_kb:-0}" 4 2>/dev/null; then wz_check_line ok "Memory" "$(( mem_kb / 1024 )) MiB (4 GB needed)"
  else wz_check_line bad "Memory" "$(( ${mem_kb:-0} / 1024 )) MiB: needs a server with 4 GB or more"; fi

  disk_gb=$(( $(df -Pk /opt 2>/dev/null | awk 'NR==2{print $4}' || echo 0) / 1024 / 1024 ))
  if [ "$disk_gb" -ge 20 ]; then wz_check_line ok "Disk" "${disk_gb} GB free (20 GB needed)"
  else wz_check_line bad "Disk" "${disk_gb} GB free on /opt: needs 20 GB"; fi

  for p in 80 443; do
    if ss -ltn "( sport = :$p )" 2>/dev/null | grep -q LISTEN && ! port_is_ours "$p"; then busy="$busy $p"; fi
  done
  if [ -z "$busy" ]; then wz_check_line ok "Web ports" "80 and 443 are free"
  else wz_check_line bad "Web ports" "in use by another program:$busy (stop it, then run setup again)"; fi

  WZ_IP="$(detect_public_ip 2>/dev/null || true)"
  if public_ip_usable "$WZ_IP"; then
    if check_public_ip "$WZ_IP"; then wz_check_line ok "Public address" "$WZ_IP"
    else wz_check_line info "Address" "$WZ_IP (private: only devices on this network will reach it)"; fi
  else
    wz_check_line bad "Public address" "${WZ_IP:-none found}: calls and streams need a public IPv4 address"
  fi

  if docker_install_needed; then wz_check_line info "Docker" "not installed yet: setup installs it"
  else wz_check_line ok "Docker" "$(docker version --format '{{.Server.Version}}' 2>/dev/null || echo installed)"; fi
}

wz_software_line() {
  local ref ver syn
  ref="$(cat "$HERE/../.deploy-ref" 2>/dev/null || git -C "$HERE" describe --tags --always 2>/dev/null || echo "local copy")"
  ver="$(sed -n 's/^MM_VERSION=//p' "$HERE/versions.env" 2>/dev/null | head -n 1)"
  syn="$(sed -n 's/^SYNAPSE_IMAGE=.*://p' "$HERE/versions.env" 2>/dev/null | head -n 1)"
  printf 'MatrixMedia %s, Synapse %s (from GitHub: %s)\n' "${ver:-?}" "${syn:-?}" "$ref"
}

wz_screen_welcome() {
  wz_header "Welcome"
  wz_say "  This sets up a complete MatrixMedia server on this machine:"
  wz_say "    $WZ_DOT Matrix homeserver (Synapse): accounts, chat, federation"
  wz_say "    $WZ_DOT MatrixMedia: live streaming, recordings, creator tools, payments"
  wz_say "    $WZ_DOT Voice and video calls (LiveKit, Element Call) and the web consoles"
  wz_say ""
  wz_note "Software: $(wz_software_line)."
  wz_note "Everything is downloaded ready-made from GitHub and its container registry."
  wz_say ""
  wz_server_checks
  wz_say ""
  if [ "$WZ_HARD_FAIL" = 1 ]; then
    wz_err "Setup cannot continue on this server. Fix the items marked $WZ_BAD and run it again."
    exit 1
  fi
}

# wz_existing_install -- a re-run over an install that exists (finished or not) offers to
# repair or update it with its own settings. Changing the address of a server is not
# possible (Matrix user IDs end in it), so the only other way is a clean slate.
wz_existing_install() {
  [ -f "$MM_ROOT/.env" ] || return 1
  local d temp
  d="$(read_secret MM_DOMAIN "$MM_ROOT/.env")"
  temp="$(read_secret MM_TEMP_MODE "$MM_ROOT/.env")"
  if [ -f "$MM_ROOT/admin.credentials" ]; then
    wz_say "  MatrixMedia is already installed here as ${WZ_B}$d${WZ_N}."
    wz_say ""
    wz_say "  Setup can update and repair it with the same settings. Your accounts, data"
    wz_say "  and secrets are kept, and a backup is taken first."
  else
    wz_say "  An unfinished setup for ${WZ_B}$d${WZ_N} was found."
    wz_say ""
    wz_say "  Setup can finish it with the same settings, keeping what is already done."
  fi
  wz_note "A different address needs a fresh start: mmctl uninstall --purge (deletes all data)."
  wz_say ""
  # A try-it address is derived from the IP again on every run: a different IP now would
  # re-install under another name, which this server's accounts and data do not have.
  if [ "$temp" = true ] && [ "$(sslip_domain "$WZ_IP")" != "$d" ]; then
    wz_err "This server's address is now $WZ_IP, which would make it $(sslip_domain "$WZ_IP"), not $d."
    wz_note "Run setup again with MM_PUBLIC_IP set to the address it was installed with (and"
    wz_note "MM_ALLOW_PRIVATE_IP=1 if that is a private one), or start fresh: mmctl uninstall --purge."
    exit 1
  fi
  wz_yes "Continue with the same settings?" y || { wz_say ""; wz_note "Nothing was changed."; exit 0; }
  WZ_MODE=rerun
  if [ "$temp" = true ]; then WZ_DOMAIN=""; else WZ_DOMAIN="$d"; fi
  WZ_EMAIL="$(read_secret ACME_EMAIL "$MM_ROOT/.env")"
  if [ "$temp" = true ]; then WZ_EMAIL=""; fi
  WZ_DEMO="$(read_secret MM_DEMO_MODE "$MM_ROOT/.env")"; [ "$WZ_DEMO" = true ] || WZ_DEMO=false
  WZ_PASS=""
  if [ -f "$MM_ROOT/admin.credentials" ]; then
    WZ_KEEP_OWNER=1
    WZ_USER="$(sed -n 's/^owner_user=//p' "$MM_ROOT/admin.credentials" 2>/dev/null | head -n 1 || true)"
  else
    # Unfinished: no owner account was recorded, so the owner screen comes again, with
    # the name the earlier guided run used (its log header) filled in.
    WZ_KEEP_OWNER=0
    local u
    u="$(sed -n 's/^==== .* guided setup: install.sh .*--admin-user \([^ ]*\).*/\1/p' "$MM_ROOT/install.log" 2>/dev/null | tail -n 1 || true)"
    if [ -n "$u" ]; then WZ_USER="$u"; fi
  fi
  return 0
}

wz_dns_table() {
  local h s
  WZ_DNS_OK=1
  for h in "$WZ_DOMAIN" "matrix.$WZ_DOMAIN" "call.$WZ_DOMAIN"; do
    s="$(wz_dns_state "$h" "$WZ_IP")"
    case "$s" in
      ok)      printf '    %s%s%s %-34s → %s\n' "$WZ_G" "$WZ_OK" "$WZ_N" "$h" "$WZ_IP" >&4 ;;
      missing) printf '    %s%s %-34s   not found%s\n' "$WZ_R" "$WZ_BAD" "$h" "$WZ_N" >&4; WZ_DNS_OK=0 ;;
      *)       printf '    %s%s %-34s → %s (not this server)%s\n' "$WZ_R" "$WZ_BAD" "$h" "$s" "$WZ_N" >&4; WZ_DNS_OK=0 ;;
    esac
  done
}

wz_screen_address() {
  local c d
  while :; do
    wz_header "Step 1 of 4 · Address"
    wz_say "  Every account on your server ends in its address (@you:example.com),"
    wz_say "  so it cannot be changed later."
    wz_say ""
    wz_say "  ${WZ_B}1) Try it now, no domain needed${WZ_N}"
    wz_note "   Address $(sslip_domain "$WZ_IP"), with a self-signed certificate."
    wz_note "   Good for a test in a web browser. Matrix apps and other Matrix servers"
    wz_note "   refuse that certificate, and a real domain later means installing again."
    wz_say "  ${WZ_B}2) Use my own domain${WZ_N}"
    wz_note "   Free Let's Encrypt certificates; works with every Matrix server."
    wz_note "   Needs three DNS records pointing at $WZ_IP."
    wz_choose c 2 "$( [ "$WZ_MODE" = domain ] && echo 2 || echo 1 )"
    if [ "$c" = 1 ]; then WZ_MODE=temp; WZ_DOMAIN=""; WZ_EMAIL=""; return 0; fi

    WZ_MODE=domain
    wz_say ""
    while :; do
      wz_ask d "Your domain (e.g. example.com)" "$WZ_DOMAIN"
      d="$(wz_clean_domain "$d")"
      if ! wz_valid_domain "$d"; then wz_err "\"$d\" is not a domain name like example.com."; continue; fi
      case "$d" in
        matrix.*|call.*) wz_err "Use the main domain (${d#*.}): setup adds matrix. and call. itself."; continue ;;
      esac
      WZ_DOMAIN="$d"; break
    done
    while :; do
      wz_header "Step 1 of 4 · DNS records"
      wz_say "  At your DNS provider, create these A records pointing at ${WZ_B}$WZ_IP${WZ_N}:"
      wz_say ""
      wz_dns_table
      wz_say ""
      if [ "$WZ_DNS_OK" = 1 ]; then wz_good "All three point at this server."; break; fi
      wz_note "New records can take a few minutes to appear."
      wz_say ""
      wz_say "  1) Check again"
      wz_say "  2) Continue anyway (setup waits up to 10 minutes for the records)"
      wz_say "  3) Use a different address"
      wz_choose c 3 1
      case "$c" in 2) break ;; 3) continue 2 ;; esac
    done
    wz_say ""
    wz_say "  Let's Encrypt sends certificate notices to an email address. It is also"
    wz_say "  shown as the contact address on your server's front page."
    while :; do
      wz_ask d "Email" "$WZ_EMAIL"
      if wz_valid_email "$d"; then WZ_EMAIL="$d"; return 0; fi
      wz_err "\"$d\" is not an email address."
    done
  done
}

wz_screen_owner() {
  local u p1 p2
  wz_header "Step 2 of 4 · Owner account"
  wz_say "  You sign in with this account to the Operator Console, where you run the"
  wz_say "  server, and to any Matrix app."
  wz_say ""
  if [ "$WZ_MODE" = rerun ]; then
    wz_note "Finishing an earlier attempt: use the same username and password as then."
    wz_say ""
  fi
  while :; do
    wz_ask u "Username" "${WZ_USER:-admin}"
    u="$(printf '%s' "$u" | tr '[:upper:]' '[:lower:]')"; u="${u#@}"; u="${u%%:*}"
    if wz_valid_localpart "$u"; then WZ_USER="$u"; break; fi
    wz_err "Use lowercase letters, digits and . _ = - / only (and not \"mm-core\")."
  done
  wz_say ""
  wz_note "Leave the password empty and setup makes a strong one, shown at the end."
  while :; do
    printf '  Password (hidden): ' >&4; wz_read p1 -s
    if [ -z "$p1" ]; then WZ_PASS=""; return 0; fi
    if [ "${#p1}" -lt 8 ]; then wz_err "Use at least 8 characters, or leave it empty."; continue; fi
    printf '  Repeat password: ' >&4; wz_read p2 -s
    if [ "$p1" = "$p2" ]; then WZ_PASS="$p1"; return 0; fi
    wz_err "The passwords differ. Try again."
  done
}

wz_screen_payments() {
  local c
  wz_header "Step 3 of 4 · Payments"
  wz_say "  Viewers can tip creators, subscribe and buy access, through Stripe."
  wz_say ""
  wz_say "  ${WZ_B}1) Off for now${WZ_N}"
  wz_note "   Turn payments on later in the Operator Console (System → Settings →"
  wz_note "   Monetization) with your own Stripe account."
  wz_say "  ${WZ_B}2) Demo payments${WZ_N}"
  wz_note "   A built-in pretend Stripe, so tips and subscriptions can be tried end"
  wz_note "   to end. No real money moves. Never use it for a real audience."
  wz_choose c 2 "$( [ "$WZ_DEMO" = true ] && echo 2 || echo 1 )"
  if [ "$c" = 2 ]; then WZ_DEMO=true; else WZ_DEMO=false; fi
}

# wz_review -- 0 to install, 1 when the person changed something (show it again).
wz_review() {
  local d c owner pass pay
  d="$WZ_DOMAIN"; [ "$WZ_MODE" != temp ] && [ -n "$d" ] || d="$(sslip_domain "$WZ_IP")"
  wz_header "Step 4 of 4 · Review"
  owner="@$WZ_USER:$d"
  if [ "${WZ_KEEP_OWNER:-0}" = 1 ]; then pass="unchanged"; owner="${WZ_USER:+@$WZ_USER:$d} (kept as it is)"
  elif [ -n "$WZ_PASS" ]; then pass="the one you chose"
  else pass="made for you, shown at the end"; fi
  if [ "$WZ_DEMO" = true ]; then pay="demo (pretend, no real money)"; else pay="off (turn on later)"; fi
  printf '  %-14s %s%s%s%s\n' "Address" "$WZ_B" "$d" "$WZ_N" "$( [ -z "$WZ_DOMAIN" ] && echo "  (temporary)")" >&4
  printf '  %-14s %s\n' "Web" "https://matrix.$d" >&4
  printf '  %-14s %s\n' "Owner" "$owner" >&4
  printf '  %-14s %s\n' "Password" "$pass" >&4
  printf '  %-14s %s\n' "Payments" "$pay" >&4
  printf '  %-14s %s\n' "Software" "$(wz_software_line)" >&4
  printf '  %-14s %s\n' "Folder" "$MM_ROOT" >&4
  wz_say ""
  wz_note "Your firewall must let in TCP 80, 443, 3478, 5349, 7881 and"
  wz_note "UDP 3478, 50000-50040, 50100-50300 (calls and streams use them)."
  wz_note "Setup takes about 5 to 15 minutes, most of it downloading."
  wz_say ""
  if wz_yes "Install now?" y; then return 0; fi
  if [ "$WZ_MODE" = rerun ]; then wz_note "Nothing was changed."; exit 0; fi
  wz_say ""
  wz_say "  1) Change the address   2) Change the owner   3) Change payments   4) Quit"
  wz_choose c 4 4
  case "$c" in
    1) wz_screen_address ;;
    2) wz_screen_owner ;;
    3) wz_screen_payments ;;
    *) wz_say ""; wz_note "Nothing was installed."; exit 0 ;;
  esac
  return 1
}

# ── Running install.sh ────────────────────────────────────────────────────────

# wz_kill_tree PID -- PID and everything it started (docker compose pulls included).
wz_kill_tree() {
  local c
  for c in $(pgrep -P "$1" 2>/dev/null || true); do wz_kill_tree "$c"; done
  kill -TERM "$1" 2>/dev/null || true
}

# wz_count_images -- "<present>/<total>" for the images the rendered compose file names.
wz_count_images() {
  local img have=0 total=0
  if [ -z "${WZ_IMAGES:-}" ] && [ -f "$MM_ROOT/docker-compose.yml" ]; then
    compose_env_files
    WZ_IMAGES="$(docker compose "${MM_ENV_FILES[@]}" -f "$MM_ROOT/docker-compose.yml" -p matrixmedia \
      config --images 2>/dev/null | sort -u || true)"
  fi
  [ -n "${WZ_IMAGES:-}" ] || return 0
  for img in $WZ_IMAGES; do
    total=$((total + 1))
    if docker image inspect "$img" >/dev/null 2>&1; then have=$((have + 1)); fi
  done
  echo "$have/$total"
}

# wz_draw CUR_N STATE(run|ok|fail) -- the step checklist; redrawn in place on a terminal.
wz_draw() {
  local cur="$1" state="$2" i=0 id label mark extra t now lines=0 note
  now="$(date +%s)"
  if [ "$WZ_FANCY" = 1 ] && [ "${WZ_DRAWN:-0}" -gt 0 ]; then printf '\033[%sA' "$WZ_DRAWN" >&4; fi
  for id in $MM_STEP_IDS; do
    i=$((i + 1)); label="$(mm_step_label "$id")"; extra=""; t=""
    if [ "$i" -lt "$cur" ] || { [ "$i" -eq "$cur" ] && [ "$state" = ok ]; }; then
      mark="$WZ_G$WZ_OK$WZ_N"
      t="$(wz_fmt_secs $(( ${WZ_T_END[$i]:-$now} - ${WZ_T0[$i]:-$now} )))"
    elif [ "$i" -eq "$cur" ] && [ "$state" = fail ]; then
      mark="$WZ_R$WZ_BAD$WZ_N"; label="$WZ_R$label$WZ_N"
    elif [ "$i" -eq "$cur" ]; then
      mark="$WZ_C${WZ_SPIN[$(( WZ_TICK % ${#WZ_SPIN[@]} ))]}$WZ_N"; label="$WZ_B$label$WZ_N"
      t="$(wz_fmt_secs $(( now - ${WZ_T0[$i]:-$now} )))"
      if [ "$id" = download ] && [ -n "${WZ_IMG_COUNT:-}" ]; then extra="  ($WZ_IMG_COUNT images)"; fi
    else
      mark="$WZ_D$WZ_TODO$WZ_N"; label="$WZ_D$label$WZ_N"
    fi
    if [ "$WZ_FANCY" = 1 ]; then
      printf '\r\033[2K  %s %s%s  %s%s%s\n' "$mark" "$label" "$extra" "$WZ_D" "$t" "$WZ_N" >&4
      lines=$((lines + 1))
    fi
  done
  if [ "$WZ_FANCY" = 1 ]; then
    note=""
    if [ "$state" = run ]; then note="$(wz_last_note "$WZ_LOG" | cut -c1-$(( WZ_COLS - 6 )))"; fi
    printf '\r\033[2K    %s%s%s\n' "$WZ_D" "$note" "$WZ_N" >&4
    WZ_DRAWN=$((lines + 1))
  fi
}

# wz_run_install -- run install.sh with WZ_ARGS, drawing its steps; returns its exit code.
wz_run_install() {
  local d pid rc=0 p n=0 cur=0 last_img=0 now t alive
  d="$WZ_DOMAIN"; [ -n "$d" ] || d="$(sslip_domain "$WZ_IP")"
  mkdir -p "$MM_ROOT"; chmod 700 "$MM_ROOT"
  WZ_LOG="$MM_ROOT/install.log"; WZ_PROGRESS="$MM_ROOT/install-progress"
  ( umask 077; : > "$WZ_PROGRESS"; printf '\n==== %s guided setup: install.sh %s\n' "$(date -u +%FT%TZ)" "${WZ_ARGS[*]}" >> "$WZ_LOG" )
  chmod 600 "$WZ_LOG"
  wz_header "Installing"
  wz_say "  Setting up ${WZ_B}$d${WZ_N}. Full log: $WZ_LOG"
  wz_say ""
  WZ_T0=(); WZ_T_END=(); WZ_TICK=0; WZ_DRAWN=0; WZ_IMAGES=""; WZ_IMG_COUNT=""
  # MM_ROOT explicitly: install.sh defaults it without exporting, and the wizard reads the
  # result (.env, admin.credentials) from the same folder the child wrote it to.
  MM_ROOT="$MM_ROOT" MM_PROGRESS_FILE="$WZ_PROGRESS" MM_ADMIN_PASS="$WZ_PASS" \
    bash "${WZ_INSTALL_SCRIPT:-$HERE/install.sh}" "${WZ_ARGS[@]}" </dev/null >>"$WZ_LOG" 2>&1 &
  pid=$!
  # shellcheck disable=SC2064
  trap "wz_kill_tree $pid; printf '\n' >&4; wz_err 'Setup stopped. Run the same command again to continue; it keeps what is done.'; exit 130" INT TERM
  # Liveness first, then progress: the read after install.sh has exited still sees every
  # step it wrote, so a step that fails between two polls is the one named.
  while :; do
    alive=0; if kill -0 "$pid" 2>/dev/null; then alive=1; fi
    p="$(wz_progress "$WZ_PROGRESS")"
    if [ "$p" != "done" ] && [ "$p" != "0 0 -" ]; then
      n="${p%% *}"
      if [ "$n" -ne "$cur" ]; then
        now="$(date +%s)"
        [ "$cur" -gt 0 ] && WZ_T_END[cur]="$now"
        WZ_T0[n]="$now"; cur="$n"
        if [ "$WZ_FANCY" != 1 ]; then t="${p#* }"; wz_say "  [$n/${t%% *}] $(mm_step_label "${p##* }")…"; fi
      fi
    fi
    [ "$alive" = 1 ] || break
    if [ "${p##* }" = download ] && [ $(( SECONDS - last_img )) -ge 2 ]; then
      WZ_IMG_COUNT="$(wz_count_images)"; last_img=$SECONDS
    fi
    wz_draw "$cur" run
    WZ_TICK=$((WZ_TICK + 1))
    sleep 0.25
  done
  wait "$pid" || rc=$?
  trap - INT TERM
  now="$(date +%s)"
  [ "$cur" -gt 0 ] && WZ_T_END[cur]="$now"
  if [ "$rc" -eq 0 ]; then
    n=0; for p in $MM_STEP_IDS; do n=$((n + 1)); [ -n "${WZ_T0[$n]:-}" ] || { WZ_T0[n]="$now"; WZ_T_END[n]="$now"; }; done
    wz_draw "$n" ok
  else
    [ "$cur" -gt 0 ] || cur=1
    wz_draw "$cur" fail
  fi
  WZ_FAILED_STEP="$cur"
  return "$rc"
}

wz_screen_done() {
  local d temp user pass
  d="$(read_secret MM_DOMAIN "$MM_ROOT/.env")"
  temp="$(read_secret MM_TEMP_MODE "$MM_ROOT/.env")"
  user="$(sed -n 's/^owner_user=//p' "$MM_ROOT/admin.credentials" 2>/dev/null | head -n 1 || true)"
  pass="$(sed -n 's/^owner_pass=//p' "$MM_ROOT/admin.credentials" 2>/dev/null | head -n 1 || true)"
  wz_say ""
  printf '  %s%s Your MatrixMedia server is ready.%s\n\n' "$WZ_G$WZ_B" "$WZ_OK" "$WZ_N" >&4
  printf '    %-18s %s\n' "Operator Console" "https://matrix.$d/_mm/dashboard/" >&4
  printf '    %-18s %s\n' "Creator Studio" "https://matrix.$d/_mm/studio/" >&4
  printf '    %-18s %s%s%s\n' "Sign in as" "$WZ_B" "@${user:-admin}:$d" "$WZ_N" >&4
  if [ "${WZ_KEEP_OWNER:-0}" = 1 ]; then
    printf '    %-18s %s\n' "Password" "unchanged" >&4
  elif [ -n "$WZ_PASS" ]; then
    printf '    %-18s %s\n' "Password" "the one you chose" >&4
  elif [ -n "$pass" ] && [ "$pass" != "(the password you chose)" ]; then
    printf '    %-18s %s%s%s  %s(also in %s)%s\n' "Password" "$WZ_B" "$pass" "$WZ_N" "$WZ_D" "$MM_ROOT/admin.credentials" "$WZ_N" >&4
  fi
  if [ "$temp" = true ]; then
    printf '    %-18s %s\n' "Matrix apps" "need your own domain (they refuse a self-signed certificate)" >&4
  else
    printf '    %-18s %s\n' "In Matrix apps" "homeserver https://matrix.$d" >&4
  fi
  printf '    %-18s %s\n' "Calls" "https://call.$d" >&4
  wz_say ""
  if [ "$temp" = true ]; then
    wz_note "Temporary address: browsers warn about its self-signed certificate (accept it"
    wz_note "to go on). Matrix apps and other Matrix servers will not connect to it."
  fi
  if [ "$WZ_DEMO" = true ]; then wz_note "Demo payments: pretend money only. Never use it for a real audience."; fi
  wz_say ""
  if ! ls "$MM_ROOT"/backups/config-*.gz >/dev/null 2>&1; then
    wz_say "  Next: take a first backup with  mmctl backup"
  fi
  wz_say "  Day to day:  mmctl status · mmctl check · mmctl logs <service>"
  wz_say "  Install log: $WZ_LOG"
  wz_say ""
}

wz_screen_failed() {
  local rc="$1" id i=0 label="setup"
  for id in $MM_STEP_IDS; do i=$((i + 1)); [ "$i" -eq "${WZ_FAILED_STEP:-1}" ] && label="$(mm_step_label "$id")"; done
  wz_say ""
  printf '  %s%s Setup stopped at: %s%s (exit %s)\n\n' "$WZ_R$WZ_B" "$WZ_BAD" "$label" "$WZ_N" "$rc" >&4
  wz_note "Last lines of the log:"
  tail -n 400 "$WZ_LOG" 2>/dev/null | wz_strip_ansi | grep -a -v -E '^ *[0-9a-f]{12} (Downloading|Extracting|Verifying|Download complete|Waiting|Pull complete|Already exists)' \
    | tail -n 12 | sed 's/^/    /' >&4 || true
  wz_say ""
  wz_say "  What next:"
  wz_say "    $WZ_DOT Fix what the lines above point at, then run the same command again."
  wz_say "      Setup is safe to repeat: it keeps your settings, secrets and data."
  wz_say "    $WZ_DOT Full log: $WZ_LOG"
  if command -v mmctl >/dev/null 2>&1; then wz_say "    $WZ_DOT Health report: mmctl check"; fi
  wz_say ""
}

# run_wizard -- the guided setup, start to end. Returns install.sh's exit code.
run_wizard() {
  wizard_tty_ok || die "the guided setup needs a terminal. Without one, pass the flags instead: install.sh --domain example.com --email you@example.com (or --no-domain), see --help"
  if ! wizard_tty_foreground; then
    printf '%s\n' "" \
      "[mm] The guided setup cannot read your answers here: piped into sudo, the installer" \
      "     runs in the background of sudo's own terminal (sudo's use_pty), which cannot" \
      "     be read. Run it like this instead (nothing was installed):" "" \
      "     sudo ${MM_DEPLOY_REF:+MM_DEPLOY_REF=$MM_DEPLOY_REF }bash -c \"\$(curl -fsSL https://raw.githubusercontent.com/MatrixMedia-Project/matrixmedia/main/deploy/install.sh)\"" "" \
      "     or give the answers as flags: … | sudo bash -s -- --no-domain --non-interactive" \
      "     (or --domain example.com --email you@example.com); see --help." "" >&2
    exit 1
  fi
  wz_ui_init
  trap 'stty echo <&3 2>/dev/null || true; printf "\n" >&4; wz_note "Setup cancelled. Nothing was installed."; exit 130' INT TERM
  wz_need_root
  WZ_MODE=""; WZ_DOMAIN=""; WZ_EMAIL="$EMAIL"; WZ_USER="$ADMIN_USER"; WZ_PASS="$ADMIN_PASS"; WZ_DEMO="$DEMO"
  WZ_KEEP_OWNER=0
  wz_screen_welcome
  if wz_existing_install; then
    if [ "$WZ_KEEP_OWNER" != 1 ]; then wz_pause; wz_screen_owner; fi
  else
    wz_pause
    wz_screen_address
    wz_screen_owner
    wz_screen_payments
  fi
  until wz_review; do :; done
  trap - INT TERM
  wz_install_args
  local rc=0
  wz_run_install || rc=$?
  if [ "$rc" -eq 0 ]; then wz_screen_done; else wz_screen_failed "$rc"; fi
  return "$rc"
}
