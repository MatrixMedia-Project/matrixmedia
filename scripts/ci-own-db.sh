#!/usr/bin/env bash
# Runs one test program with a database of its own: empty at the start, dropped at the end, and
# without the database roles of the program before. cargo calls this with every test program
# (CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER in .github/workflows/test.yml).
#
# With one database for all, a program finds what others left there and can depend on it without
# anybody noticing. It then fails when the order changes, and the order changes with every plan
# of ci_plan.py.
set -euo pipefail

server="${MM_DATABASE_URL:?}"
server="${server%/*}"
db="mm_test_$$"
admin() { psql "$server/postgres" -qXAt -v ON_ERROR_STOP=1 "$@"; }

admin -c "SELECT format('DROP ROLE %I;', rolname) FROM pg_roles WHERE rolname LIKE 'mm\_%'" | admin
admin -c "CREATE DATABASE $db"
rc=0
MM_DATABASE_URL="$server/$db" "$@" || rc=$?
admin -c "DROP DATABASE $db WITH (FORCE)"
exit "$rc"
