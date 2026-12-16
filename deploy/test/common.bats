load helper
setup() { source "$DEPLOY_ROOT/lib/common.sh"; }

@test "log prints to stderr with prefix" {
  run bash -c "source '$DEPLOY_ROOT/lib/common.sh'; log hello 2>&1"
  [ "$status" -eq 0 ]; [[ "$output" == *"[mm] hello"* ]]
}
@test "die exits 1 and prints message" {
  run bash -c "source '$DEPLOY_ROOT/lib/common.sh'; die boom 2>&1"
  [ "$status" -eq 1 ]; [[ "$output" == *"boom"* ]]
}
@test "require_cmd succeeds for bash, fails for nonsuchcmd" {
  run bash -c "source '$DEPLOY_ROOT/lib/common.sh'; require_cmd bash"
  [ "$status" -eq 0 ]
  run bash -c "source '$DEPLOY_ROOT/lib/common.sh'; require_cmd nonsuchcmd_zzz"
  [ "$status" -eq 1 ]
}

# install.sh and mmctl source every lib into one shell, so a function defined in two libs
# silently becomes whichever was sourced last. common.sh's quoting _json_str lost to
# bootstrap.sh's escape-only one that way, and install-result.json came out as invalid JSON.
@test "no function is defined in two libs" {
  dup="$(for f in "$DEPLOY_ROOT"/lib/*.sh; do
           grep -oE '^[a-zA-Z_][a-zA-Z0-9_]*\(\)' "$f" | sed "s|\$| $(basename "$f")|"
         done | sort | awk '{n[$1]++; w[$1]=w[$1]" "$2} END {for (k in n) if (n[k] > 1) print k w[k]}')"
  [ -z "$dup" ] || { echo "defined twice: $dup"; return 1; }
}
