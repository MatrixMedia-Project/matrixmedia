#!/usr/bin/env bash
# Run apt-get in a CI job and wait, instead of failing, while another process holds an apt lock.
#
# Usage: bash scripts/ci-apt-get.sh update -qq
#        bash scripts/ci-apt-get.sh install -y -qq --no-install-recommends build-essential
#
# Why. The self-hosted runners (new-mm-1, new-mm-2) are on one host, so they share
# /var/lib/apt and /var/lib/dpkg, and the jobs of one workflow run start in the same second.
# apt has three kinds of lock and waits for only one of them:
#
#   /var/lib/dpkg/lock-frontend, /var/lib/dpkg/lock   waits `-o DPkg::Lock::Timeout=N` seconds
#                                                     (apt-get install)
#   /var/lib/apt/lists/lock                           never waits (apt-get update)
#   /var/cache/apt/archives/lock                      never waits (apt-get install, clean)
#
# That is apt 3.2, the version in Ubuntu 26.04, which the runners' host runs. apt uses
# DPkg::Lock::Timeout in debSystem::Lock, for the two dpkg locks. pkgAcquire::GetLock, which
# takes the other two, does not look at the option: it asks for the lock with a non-blocking
# fcntl and returns an error when it is refused. The option is not described in apt.conf(5);
# it is only listed in apt's configure-index example.
#
# So the option did not help `apt-get update`: on pull request #212 (2026-11-28) spec-gen and
# cargo-test reached their apt step 0.3 s apart, and cargo-test failed one second later with
# "E: Could not get lock /var/lib/apt/lists/lock. It is held by process 1524033 (apt-get)",
# exit code 100, before any test ran.
#
# What this does. It runs `sudo apt-get "$@"`. If apt fails and says that another process
# holds a lock, it pauses and runs the same command again, until APT_LOCK_WAIT seconds have
# passed since it started. Then it prints an ::error:: line and exits with apt's exit code.
# apt gets what is left of the same time for the dpkg locks, so a lock of any kind that stays
# held fails the step after about APT_LOCK_WAIT seconds.
#
# Any other apt failure (network, repository, a package that does not exist) is not retried:
# the script exits at once with apt's exit code, and apt's own message is in the log.
#
# apt exits with 100 for every error, so its message is the only way to tell a held lock from
# a real failure. The match is on apt's English text, which is what the runners print. If
# that text ever changes, a held lock is handled like any other failure: the step fails at
# once with apt's message, as it did before this script. An error is never hidden.
#
# It waits on apt's own locks and does not put a lock of its own (flock) around the apt
# steps: that would only queue the jobs that call this script, and a job would still fail
# when the host itself runs apt (apt-daily, unattended-upgrades, someone at a shell).

# No `set -e`: apt's exit code is read and handled below.
set -u

wait_s="${APT_LOCK_WAIT:-180}"   # how long to keep waiting for a held lock, in seconds
pause_s="${APT_LOCK_PAUSE:-5}"   # pause between two attempts, in seconds

if [ "$#" -lt 1 ]; then
  echo "::error::ci-apt-get.sh: no apt-get arguments given (usage: ci-apt-get.sh update -qq)"
  exit 2
fi
for n in "$wait_s" "$pause_s"; do
  case "$n" in
    '' | *[!0-9]*)
      echo "::error::ci-apt-get.sh: APT_LOCK_WAIT and APT_LOCK_PAUSE must be whole seconds, got '$n'"
      exit 2
      ;;
  esac
done

# What apt prints when another process holds a lock. Not matched, because they are permission
# problems and waiting does not help: "Could not open lock file ..." and the "are you root?"
# forms of the two dpkg messages. No `^`: without -qq, apt can print an error after a progress
# line that it has not ended.
held='E: (Could not get lock |Unable to (acquire the dpkg frontend lock|lock the administration directory) .*is another process using it\?)'

out="$(mktemp)" || { echo "::error::ci-apt-get.sh: mktemp failed"; exit 1; }
trap 'rm -f "$out"' EXIT

deadline=$((SECONDS + wait_s))
attempt=0
while :; do
  attempt=$((attempt + 1))
  left=$((deadline - SECONDS))
  [ "$left" -ge 1 ] || left=1

  sudo apt-get -o "DPkg::Lock::Timeout=$left" "$@" 2>&1 | tee "$out"
  rc="${PIPESTATUS[0]}"

  if [ "$rc" -eq 0 ]; then
    if [ "$attempt" -gt 1 ]; then
      echo "::notice::apt-get $1: another process held an apt lock; succeeded on attempt $attempt after ${SECONDS}s"
    fi
    exit 0
  fi

  # Not a held lock: a real apt failure. Its message is in the log above. Do not retry.
  grep -Eq "$held" "$out" || exit "$rc"

  if [ "$SECONDS" -ge "$deadline" ]; then
    echo "::error::apt-get $1: another process still held an apt lock after ${wait_s}s (attempts: $attempt); giving up. apt's own message is above."
    exit "$rc"
  fi

  echo "apt-get $1: another process holds an apt lock (attempt $attempt); trying again in ${pause_s}s, giving up in $((deadline - SECONDS))s"
  sleep "$pause_s"
done
