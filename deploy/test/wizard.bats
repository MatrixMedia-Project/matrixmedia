load helper

# The guided setup (lib/wizard.sh): a bare `curl …/install.sh | sudo bash` at a terminal
# asks its questions there, then runs install.sh with the answers as flags.
#
# The flow tests drive run_wizard with an answers file standing in for the terminal
# (WZ_IN / WZ_OUT) and a fake install.sh (WZ_INSTALL_SCRIPT) that records what it was
# given and writes the progress protocol, so no docker, root or network is needed.

setup() {
  setup_tmp
  source "$DEPLOY_ROOT/lib/common.sh"
  source "$DEPLOY_ROOT/lib/preflight.sh"
  source "$DEPLOY_ROOT/lib/dns.sh"
  source "$DEPLOY_ROOT/lib/secrets.sh"
  source "$DEPLOY_ROOT/lib/landing.sh"
  source "$DEPLOY_ROOT/lib/wizard.sh"
  HERE="$DEPLOY_ROOT"
  T="$(mktemp -d)"
  cat > "$T/fake-install.sh" <<'FAKE'
#!/usr/bin/env bash
printf '%s\n' "$@" > "$MM_ROOT/args"
printf '%s' "${MM_ADMIN_PASS:-}" > "$MM_ROOT/pass_env"
user=alice; domain=203-0-113-5.sslip.io; temp=true
prev=""; for a in "$@"; do
  [ "$prev" = --admin-user ] && user="$a"
  [ "$prev" = --domain ] && { domain="$a"; temp=false; }
  prev="$a"; done
n=0
for id in check config download start owner verify; do
  n=$((n + 1))
  printf 'step\t%s\t6\t%s\tlabel\n' "$n" "$id" >> "$MM_PROGRESS_FILE"
  echo "[mm] working on $id"
  if [ -n "${FAKE_FAIL_AT:-}" ] && [ "$FAKE_FAIL_AT" = "$id" ]; then echo "[mm] ERROR: $id broke"; exit 3; fi
done
printf 'MM_DOMAIN=%s\nMM_TEMP_MODE=%s\n' "$domain" "$temp" > "$MM_ROOT/.env"
if [ -n "${MM_ADMIN_PASS:-}" ]; then
  printf 'owner_user=%s\nowner_pass=(the password you chose)\n' "$user" > "$MM_ROOT/admin.credentials"
else
  printf 'owner_user=%s\nowner_pass=generated-pw-123\n' "$user" > "$MM_ROOT/admin.credentials"
fi
printf 'done\t%s\n' "$domain" >> "$MM_PROGRESS_FILE"
FAKE
  chmod +x "$T/fake-install.sh"
  export WZ_INSTALL_SCRIPT="$T/fake-install.sh"
  export WZ_OUT="$T/screen"
  : > "$WZ_OUT"
  EMAIL=""; ADMIN_USER=""; ADMIN_PASS=""; DEMO=false
}
teardown() { teardown_tmp; rm -rf "$T"; }

# Root, the host checks and DNS are the real server's business; the flows stub them.
stub_host() {
  wz_need_root() { :; }
  wz_server_checks() { WZ_HARD_FAIL=0; WZ_IP=203.0.113.5; }
}

# answers LINE... -- the terminal input, one line per answer.
answers() { printf '%s\n' "$@" > "$T/in"; export WZ_IN="$T/in"; }

# ── when the wizard starts ───────────────────────────────────────────────────

@test "wizard_wanted: a bare run at a terminal starts the guided setup" {
  WZ_IN=/dev/null WZ_OUT=/dev/null run wizard_wanted 0 "" 0
  [ "$status" -eq 0 ]
}

@test "wizard_wanted: --non-interactive, a mode flag or --no-domain keep the flags path" {
  WZ_IN=/dev/null WZ_OUT=/dev/null run wizard_wanted 1 "" 0;            [ "$status" -ne 0 ]
  WZ_IN=/dev/null WZ_OUT=/dev/null run wizard_wanted 0 "example.com" 0; [ "$status" -ne 0 ]
  WZ_IN=/dev/null WZ_OUT=/dev/null run wizard_wanted 0 "" 1;            [ "$status" -ne 0 ]
}

@test "wizard_wanted: no terminal to open (cloud-init, CI) keeps the flags path" {
  WZ_IN="$T/no-such-tty" WZ_OUT=/dev/null run wizard_wanted 0 "" 0
  [ "$status" -ne 0 ]
}

@test "install.sh --non-interactive with no domain never starts the wizard" {
  # As root it would get past the root check into preflight (apt, a Docker install).
  [ "$(id -u)" -ne 0 ] || skip "runs the real install.sh; not as root"
  WZ_IN=/dev/null WZ_OUT=/dev/null run bash "$DEPLOY_ROOT/install.sh" --non-interactive
  [ "$status" -ne 0 ]
  [[ "$output" == *"run as root"* ]] || false
  [[ "$output" != *"guided setup"* ]] || false
}

@test "install.sh --wizard without a terminal says how to pass flags instead" {
  WZ_IN="$T/no-such-tty" run bash "$DEPLOY_ROOT/install.sh" --wizard
  [ "$status" -ne 0 ]
  [[ "$output" == *"needs a terminal"* ]] || false
  [[ "$output" == *"--domain"* ]] || false
}

@test "install.sh --help mentions the guided setup" {
  run bash "$DEPLOY_ROOT/install.sh" --help
  [ "$status" -eq 0 ]
  [[ "$output" == *"--wizard"* ]] || false
}

# ── pure helpers ─────────────────────────────────────────────────────────────

@test "wz_clean_domain reduces a pasted address to the name" {
  [ "$(wz_clean_domain 'HTTPS://Example.COM/some/path')" = example.com ]
  [ "$(wz_clean_domain ' example.com. ')" = example.com ]
  [ "$(wz_clean_domain 'example.com:8448')" = example.com ]
}

@test "wz_valid_domain accepts DNS names and refuses the rest" {
  wz_valid_domain example.com
  wz_valid_domain media.example.co.uk
  wz_valid_domain my-server.example.org
  ! wz_valid_domain example
  ! wz_valid_domain 203.0.113.5
  ! wz_valid_domain -bad.example.com
  ! wz_valid_domain 'exa mple.com'
  ! wz_valid_domain ''
}

@test "wz_valid_localpart takes Matrix localparts but not mm-core's own account" {
  wz_valid_localpart alice
  wz_valid_localpart a.b_c-d=e
  ! wz_valid_localpart Alice
  ! wz_valid_localpart 'al ice'
  ! wz_valid_localpart ''
  ! wz_valid_localpart mm-core
}

@test "wz_dns_state says ok, missing, or where the name points instead" {
  wz_resolve() { case "$1" in a.example.com) echo 203.0.113.5;; b.example.com) echo 198.51.100.7;; *) :;; esac; }
  [ "$(wz_dns_state a.example.com 203.0.113.5)" = ok ]
  [ "$(wz_dns_state b.example.com 203.0.113.5)" = 198.51.100.7 ]
  [ "$(wz_dns_state c.example.com 203.0.113.5)" = missing ]
}

@test "wz_install_args: try-it mode is --no-domain, and the password is never a flag" {
  WZ_MODE=temp; WZ_DOMAIN=""; WZ_EMAIL=""; WZ_USER=alice; WZ_DEMO=false; WZ_PASS=s3cret-pass
  wz_install_args
  [ "${WZ_ARGS[*]}" = "--no-domain --admin-user alice --non-interactive" ]
  [[ "${WZ_ARGS[*]}" != *s3cret* ]] || false
}

@test "wz_install_args: own domain with demo payments" {
  WZ_MODE=domain; WZ_DOMAIN=example.com; WZ_EMAIL=ops@example.com; WZ_USER=bob; WZ_DEMO=true
  wz_install_args
  [ "${WZ_ARGS[*]}" = "--domain example.com --email ops@example.com --admin-user bob --demo --non-interactive" ]
}

@test "wz_install_args: a re-run keeps the owner account (no owner flags)" {
  WZ_MODE=rerun; WZ_DOMAIN=example.com; WZ_EMAIL=ops@example.com; WZ_USER=bob; WZ_DEMO=false; WZ_KEEP_OWNER=1
  wz_install_args
  [ "${WZ_ARGS[*]}" = "--domain example.com --email ops@example.com --non-interactive" ]
  WZ_MODE=rerun; WZ_DOMAIN=""; WZ_EMAIL=""
  wz_install_args
  [ "${WZ_ARGS[*]}" = "--no-domain --non-interactive" ]
}

@test "wz_install_args: finishing an unfinished install passes the owner again" {
  WZ_MODE=rerun; WZ_DOMAIN=""; WZ_EMAIL=""; WZ_USER=carol; WZ_DEMO=false; WZ_KEEP_OWNER=0
  wz_install_args
  [ "${WZ_ARGS[*]}" = "--no-domain --admin-user carol --non-interactive" ]
}

@test "wz_install_args: --build and --support-email given to install.sh are passed on" {
  WZ_MODE=temp; WZ_DOMAIN=""; WZ_EMAIL=""; WZ_USER=alice; WZ_DEMO=false
  BUILD_NATIVE=true MM_SUPPORT_EMAIL=help@example.com
  wz_install_args
  [ "${WZ_ARGS[*]}" = "--no-domain --admin-user alice --build --support-email help@example.com --non-interactive" ]
}

@test "wz_progress reads the newest step, and done" {
  f="$T/progress"
  [ "$(wz_progress "$f")" = "0 0 -" ]
  printf 'step\t1\t6\tcheck\tChecking\n' >> "$f"
  printf 'step\t3\t6\tdownload\tDownloading\n' >> "$f"
  [ "$(wz_progress "$f")" = "3 6 download" ]
  printf 'done\texample.com\n' >> "$f"
  [ "$(wz_progress "$f")" = "done" ]
}

@test "wz_last_note shows the newest installer message without colour" {
  printf '%s\n' $'\033[32m[mm] first\033[0m' 'docker noise' $'\033[33m[mm] WARN: waiting for matrix.example.com\033[0m' 'more noise' > "$T/log"
  [ "$(wz_last_note "$T/log")" = "waiting for matrix.example.com" ]
}

# ── the progress protocol (lib/common.sh) ─────────────────────────────────────

@test "mm_step is silent outside install.sh" {
  MM_PROGRESS_FILE="$T/p"
  unset MM_INSTALL_STEPS
  run mm_step download
  [ "$status" -eq 0 ] && [ -z "$output" ] && [ ! -s "$T/p" ]
}

@test "mm_step numbers the step and writes it to MM_PROGRESS_FILE" {
  MM_INSTALL_STEPS=1 MM_PROGRESS_FILE="$T/p"
  run mm_step download
  [ "$status" -eq 0 ]
  [[ "$output" == *"step 3/6: Downloading MatrixMedia and Matrix"* ]] || false
  [ "$(cat "$T/p")" = "$(printf 'step\t3\t6\tdownload\tDownloading MatrixMedia and Matrix')" ]
}

@test "install.sh marks every step, in order, and stack_up marks the start of the services" {
  ids=""
  for id in $MM_STEP_IDS; do
    [ "$id" = start ] && continue
    n="$(grep -n "^mm_step $id\b" "$DEPLOY_ROOT/install.sh" | cut -d: -f1)"
    [ -n "$n" ] || { echo "install.sh does not mark $id"; return 1; }
    ids="$ids $n"
  done
  [ "$ids" = "$(printf '%s\n' $ids | sort -n | tr '\n' ' ' | sed 's/^/ /; s/ $//')" ]
  grep -q '^  mm_step start' "$DEPLOY_ROOT/lib/up.sh"
}

@test "write_install_result is valid JSON, private, and holds no password" {
  # Every lib, in install.sh's order: a same-named helper in a later lib once won.
  for f in common preflight dns secrets render up smoke bootstrap backup build wizard landing; do
    source "$DEPLOY_ROOT/lib/$f.sh"
  done
  MM_ROOT="$T"
  write_install_result "$T/r.json" example.com alice false true false
  [ "$(file_mode "$T/r.json")" = 600 ]
  python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); assert d["owner"]=="@alice:example.com"; assert d["demo_payments"] is True; assert d["temporary"] is False' "$T/r.json"
  ! grep -qiE 'password|owner_pass' "$T/r.json"
}

# ── the public address ───────────────────────────────────────────────────────

@test "detect_public_ip uses MM_PUBLIC_IP when it is set" {
  MM_PUBLIC_IP=198.51.100.9 run detect_public_ip
  [ "$output" = 198.51.100.9 ]
}

@test "a private address is refused unless MM_ALLOW_PRIVATE_IP=1 names it explicitly" {
  run public_ip_usable 10.0.0.40;                                             [ "$status" -ne 0 ]
  MM_ALLOW_PRIVATE_IP=1 run public_ip_usable 10.0.0.40;                        [ "$status" -ne 0 ]
  MM_ALLOW_PRIVATE_IP=1 MM_PUBLIC_IP=10.0.0.40 run public_ip_usable 10.0.0.40;  [ "$status" -eq 0 ]
  MM_ALLOW_PRIVATE_IP=1 MM_PUBLIC_IP=127.0.0.1 run public_ip_usable 127.0.0.1;  [ "$status" -ne 0 ]
  MM_ALLOW_PRIVATE_IP=1 MM_PUBLIC_IP=100.64.0.1 run public_ip_usable 100.64.0.1; [ "$status" -ne 0 ]
  run public_ip_usable 203.0.113.5;                                           [ "$status" -eq 0 ]
}

# ── whole runs ───────────────────────────────────────────────────────────────

@test "try-it flow: Enter through the defaults, choose an owner, demo payments" {
  stub_host
  #       welcome  address  user   password    repeat      payments  install
  answers ""       ""       alice  pass-word-1 pass-word-1 2         y
  run run_wizard
  [ "$status" -eq 0 ]
  [ "$(cat "$MM_ROOT/args" | tr '\n' ' ')" = "--no-domain --admin-user alice --demo --non-interactive " ]
  [ "$(cat "$MM_ROOT/pass_env")" = pass-word-1 ]
  screen="$(cat "$WZ_OUT")"
  [[ "$screen" == *"Your MatrixMedia server is ready."* ]] || false
  [[ "$screen" == *"@alice:203-0-113-5.sslip.io"* ]] || false
  [[ "$screen" == *"https://matrix.203-0-113-5.sslip.io/_mm/dashboard/"* ]] || false
  [[ "$screen" == *"the one you chose"* ]] || false
  [[ "$screen" == *"Demo payments"* ]] || false
  [[ "$screen" != *pass-word-1* ]] || false
}

@test "an empty password is generated by install.sh and shown once at the end" {
  stub_host
  answers "" "" alice "" 1 y
  run run_wizard
  [ "$status" -eq 0 ]
  [ ! -s "$MM_ROOT/pass_env" ]
  [[ "$(cat "$WZ_OUT")" == *"generated-pw-123"* ]] || false
}

@test "own-domain flow: DNS not ready yet, continue anyway, then the email" {
  stub_host
  wz_resolve() { [ "$1" = example.com ] && echo 203.0.113.5; return 0; }
  #       welcome address domain                       dns:continue  email             user pw   payments install
  answers ""      2       "https://Example.com/"       2             ops@example.com   bob  ""   1        y
  run run_wizard
  [ "$status" -eq 0 ]
  [ "$(cat "$MM_ROOT/args" | tr '\n' ' ')" = "--domain example.com --email ops@example.com --admin-user bob --non-interactive " ]
  screen="$(cat "$WZ_OUT")"
  [[ "$screen" == *"matrix.example.com"*"not found"* ]] || false
  [[ "$screen" == *"https://matrix.example.com/_mm/dashboard/"* ]] || false
}

@test "bad answers are asked again, not passed on" {
  stub_host
  #       welcome address  domain           domain         dns  email     email        user       user  pw  pay  install
  answers ""      2        matrix.ex.com    example.com    2    not-mail  a@example.com "Bad User" carol ""  1    y
  wz_resolve() { echo 203.0.113.5; }
  run run_wizard
  [ "$status" -eq 0 ]
  screen="$(cat "$WZ_OUT")"
  [[ "$screen" == *"Use the main domain"* ]] || false
  [[ "$screen" == *"is not an email address"* ]] || false
  [[ "$screen" == *"Use lowercase letters"* ]] || false
  grep -qx carol "$MM_ROOT/args"
}

@test "a failed install names the step it stopped at and the log" {
  stub_host
  export FAKE_FAIL_AT=start
  answers "" "" alice "" 1 y
  run run_wizard
  [ "$status" -eq 3 ]
  screen="$(cat "$WZ_OUT")"
  [[ "$screen" == *"Setup stopped at: Starting services"* ]] || false
  [[ "$screen" == *"start broke"* ]] || false
  [[ "$screen" == *"$MM_ROOT/install.log"* ]] || false
  [[ "$screen" == *"safe to repeat"* ]] || false
}

@test "declining at the review installs nothing" {
  stub_host
  answers "" "" alice "" 1 n 4
  run run_wizard
  [ "$status" -eq 0 ]
  [ ! -e "$MM_ROOT/args" ]
  [[ "$(cat "$WZ_OUT")" == *"Nothing was installed."* ]] || false
}

@test "a closed terminal ends the setup without installing" {
  stub_host
  answers "" ""
  run run_wizard
  [ "$status" -eq 1 ]
  [ ! -e "$MM_ROOT/args" ]
}

@test "a re-run over a finished install repairs it with its own settings and keeps the owner" {
  stub_host
  printf 'MM_DOMAIN=example.com\nACME_EMAIL=ops@example.com\nMM_TEMP_MODE=false\nMM_DEMO_MODE=true\n' > "$MM_ROOT/.env"
  printf 'owner_user=bob\nowner_pass=(the password you chose)\n' > "$MM_ROOT/admin.credentials"
  #       same settings?  install
  answers y               y
  run run_wizard
  [ "$status" -eq 0 ]
  [ "$(cat "$MM_ROOT/args" | tr '\n' ' ')" = "--domain example.com --email ops@example.com --demo --non-interactive " ]
  [[ "$(cat "$WZ_OUT")" == *"already installed here as"* ]] || false
}

@test "a server that fails the checks stops before any question" {
  wz_need_root() { :; }
  wz_server_checks() { WZ_HARD_FAIL=1; WZ_IP=203.0.113.5; }
  answers "" "" alice "" 1 y
  run run_wizard
  [ "$status" -eq 1 ]
  [ ! -e "$MM_ROOT/args" ]
  [[ "$(cat "$WZ_OUT")" == *"cannot continue on this server"* ]] || false
}

# A first run that failed part-way (say, at the download) leaves .env but no
# admin.credentials. The retry used to drop the owner flags as for a finished install, so
# it created "admin" with a generated password while the end card said "unchanged".
@test "finishing an unfinished install asks for the owner again, name filled in from the log" {
  stub_host
  printf 'MM_DOMAIN=203-0-113-5.sslip.io\nMM_TEMP_MODE=true\nMM_DEMO_MODE=false\n' > "$MM_ROOT/.env"
  printf '\n==== 2026-12-16T09:00:00Z guided setup: install.sh --no-domain --admin-user carol --non-interactive\n[mm] ERROR: pull failed\n' > "$MM_ROOT/install.log"
  #       same settings  continue  user(=carol)  password     repeat       install
  answers y              ""        ""            pass-word-9  pass-word-9  y
  run run_wizard
  [ "$status" -eq 0 ]
  [ "$(cat "$MM_ROOT/args" | tr '\n' ' ')" = "--no-domain --admin-user carol --non-interactive " ]
  [ "$(cat "$MM_ROOT/pass_env")" = pass-word-9 ]
  screen="$(cat "$WZ_OUT")"
  [[ "$screen" == *"An unfinished setup for"* ]] || false
  [[ "$screen" == *"use the same username and password"* ]] || false
  [[ "$screen" == *"@carol:203-0-113-5.sslip.io"* ]] || false
  [[ "$screen" != *"unchanged"* ]] || false
}

@test "a try-it install does not send people to Matrix apps it cannot serve" {
  stub_host
  answers "" "" alice "" 1 y
  run run_wizard
  [ "$status" -eq 0 ]
  screen="$(cat "$WZ_OUT")"
  [[ "$screen" == *"refuse a self-signed certificate"* ]] || false
  [[ "$screen" != *"In Matrix apps"* ]] || false
}

@test "a try-it install whose IP has changed is not re-installed under another name" {
  stub_host   # WZ_IP=203.0.113.5
  printf 'MM_DOMAIN=10-0-0-40.sslip.io\nMM_TEMP_MODE=true\n' > "$MM_ROOT/.env"
  printf 'owner_user=bob\nowner_pass=x\n' > "$MM_ROOT/admin.credentials"
  answers y y
  run run_wizard
  [ "$status" -eq 1 ]
  [ ! -e "$MM_ROOT/args" ]
  [[ "$(cat "$WZ_OUT")" == *"MM_PUBLIC_IP"* ]] || false
}

# `curl … | sudo bash` on Ubuntu 22.04+/Debian 12 (sudo use_pty): the installer runs in a
# background process group of sudo's pty, and reading /dev/tty fails with EIO. Seen on a
# real Ubuntu 24.04 box; the wizard must say what to run instead, not die on a read error.
@test "wz_stat_foreground tells a background process group from the foreground one" {
  # pid (comm) state ppid pgrp session tty_nr tpgid ...
  wz_stat_foreground "2732 (bash) S 2731 2732 2731 34817 2732 4194304 0"       # foreground
  ! wz_stat_foreground "2732 (bash) S 2731 2732 2731 34817 2731 4194304 0"     # background (sudo use_pty)
  wz_stat_foreground "2732 (bash) S 1 2732 2732 0 -1 4194304 0"                # no terminal
  wz_stat_foreground "2732 (my (odd) name) S 2731 2732 2731 34817 2732 0 0"    # ")" in the name
}

@test "a background process group gets the sudo bash -c command, not a read error" {
  stub_host
  wizard_tty_foreground() { return 1; }
  answers ""
  MM_DEPLOY_REF=v0.12.0 run run_wizard
  [ "$status" -eq 1 ]
  [[ "$output" == *'sudo MM_DEPLOY_REF=v0.12.0 bash -c "$(curl -fsSL '* ]] || false
  [[ "$output" == *"nothing was installed"* ]] || false
  [ ! -e "$MM_ROOT/args" ]
}

@test "wz_valid_email works with and without lib/landing.sh" {
  wz_valid_email ops@example.com
  ! wz_valid_email not-mail
  unset -f landing_valid_email
  wz_valid_email ops@example.com
  ! wz_valid_email 'a b@example.com'
  ! wz_valid_email ops@example
}
