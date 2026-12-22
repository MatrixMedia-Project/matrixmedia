load helper
# The caption services' rights and limits: the worker opens video files from users, so an
# error in the video software must not give more than one recording folder and two tables.
setup() {
  setup_tmp
  source "$DEPLOY_ROOT/lib/common.sh"; source "$DEPLOY_ROOT/lib/secrets.sh"; source "$DEPLOY_ROOT/lib/up.sh"
  TMPL="$DEPLOY_ROOT/docker-compose.tmpl.yml"
  HBA="$DEPLOY_ROOT/templates/mm-postgres-pg_hba.tmpl.conf"
  SQL="$DEPLOY_ROOT/sql/mm_caption_worker_role.sql"
}
teardown() { teardown_tmp; }

# service NAME -- that service's block without comment lines.
service() { sed -n "/^  $1:/,/^  [a-z-]*:/p" "$TMPL" | sed '$d' | grep -vE '^[[:space:]]*#'; }
# list NAME KEY -- the items of a block's list, on one line.
list() { service "$1" | sed -n "/^    $2:/,/^    [a-z_]*:/p" | sed -n 's/^      - //p' | tr '\n' ' '; }

@test "the caption worker logs in with a role of its own, never as the database owner" {
  w="$(service mm-caption-worker)"
  grep -qF 'postgres://mm_caption_worker:${POSTGRES_CAPTION_WORKER_PASS}@mm-postgres:5432/matrixmedia' <<<"$w"
  ! grep -q 'mm_admin\|POSTGRES_APP_ADMIN_PASS' <<<"$w" || false
}

@test "the caption worker's only network has no internet, and only the database shares it" {
  [ "$(list mm-caption-worker networks)" = "mm-captions-net " ]
  [[ " $(list mm-postgres networks)" == *" mm-captions-net "* ]] || false
  [ "$(grep -c '^      - mm-captions-net$' "$TMPL")" -eq 2 ]
  sed -n '/^  mm-captions-net:/,/^  [a-z]/p' "$TMPL" | grep -q '^    internal: true'
}

@test "the caption worker can write to the recordings and its work folder only" {
  w="$(service mm-caption-worker)"
  grep -q '^    read_only: true' <<<"$w"
  [ "$(list mm-caption-worker volumes)" = "recordings-data:/data/recordings caption-work:/work " ]
  grep -q 'MM_CAPTION_WORK_DIR: /work' <<<"$w"
  grep -q '^  caption-work:' "$TMPL"
  # The image declares these as volumes: without a tmpfs Docker makes writable ones.
  grep -q '^      - /data:' <<<"$w"
  grep -q '^      - /etc/matrixmedia:' <<<"$w"
  # The image gives the folder to the worker's user; a new volume takes that over.
  sed -n '/^FROM runtime AS caption-worker/,/^FROM /p' "$DEPLOY_ROOT/../infra/docker/Dockerfile" \
    | grep -q 'install -d .*matrixmedia.* /work'
}

@test "the live caption engine has memory, processor and process limits" {
  e="$(service mm-live-engine)"
  grep -q '^    mem_limit: ' <<<"$e"
  grep -q '^    cpus: ' <<<"$e"
  grep -q '^    pids_limit: ' <<<"$e"
  grep -q '^    cap_drop: \[ALL\]' <<<"$e"
  grep -q 'no-new-privileges:true' <<<"$e"
}

@test "pg_hba lets mm_caption_worker in from its own network only, and nobody else from there" {
  net="$(sed -n '/^  mm-captions-net:/,/^  [a-z]/s/.*subnet: //p' "$TMPL")"
  [ -n "$net" ]
  rules="$(grep -vE '^[[:space:]]*#' "$HBA")"
  [ "$(grep -c 'mm_caption_worker' <<<"$rules")" -eq 1 ]
  [ "$(grep -cF "$net" <<<"$rules")" -eq 1 ]
  [ "$(grep mm_caption_worker <<<"$rules" | tr -s ' ')" = "host matrixmedia mm_caption_worker $net scram-sha-256" ]
  # before the rule that rejects everything: the first match counts
  [ "$(grep -n mm_caption_worker "$HBA" | cut -d: -f1)" -lt "$(grep -n '0.0.0.0/0' "$HBA" | cut -d: -f1)" ]
}

@test "the caption network stays out of the ranges Docker hands out by itself" {
  # 172.17-172.31 and 192.168: another project on the server may already have it there, and
  # then `up` fails with "Pool overlaps" and nothing starts.
  net="$(sed -n '/^  mm-captions-net:/,/^  [a-z]/s/.*subnet: //p' "$TMPL")"
  [[ "$net" == 10.* ]] || false
}

@test "an install and an upgrade make the caption worker's password" {
  generate_secrets
  grep -q '^POSTGRES_CAPTION_WORKER_PASS=[0-9a-f]\{32\}$' "$MM_ROOT/.env.secrets"
}

@test "ensure_caption_role applies the grants, then sets the password, which no command line shows" {
  echo 'POSTGRES_CAPTION_WORKER_PASS=0123456789abcdef' > "$MM_ROOT/.env.secrets"
  docker() { echo "ARGS $*" >> "$MM_ROOT/log"; cat >> "$MM_ROOT/log"; }
  ensure_caption_role
  grep -q 'CREATE ROLE mm_caption_worker LOGIN' "$MM_ROOT/log"
  grep -q "^ALTER ROLE mm_caption_worker PASSWORD '0123456789abcdef';" "$MM_ROOT/log"
  ! grep '^ARGS' "$MM_ROOT/log" | grep -q 0123456789abcdef || false
}

@test "a role that cannot be made warns and does not stop an install" {
  echo 'POSTGRES_CAPTION_WORKER_PASS=0123456789abcdef' > "$MM_ROOT/.env.secrets"
  docker() { cat >/dev/null; return 1; }
  run ensure_caption_role
  [ "$status" -eq 0 ]
  [[ "$output" == *"captions"* ]] || false
}

@test "without a password (a restored older config) the role step does nothing" {
  : > "$MM_ROOT/.env.secrets"
  docker() { echo called >> "$MM_ROOT/log"; }
  ensure_caption_role
  rm "$MM_ROOT/.env.secrets"
  ensure_caption_role
  [ ! -e "$MM_ROOT/log" ]
}

@test "install, upgrade and restore set the role up once mm-core has migrated" {
  up="$(sed -n '/^stack_up() {/,/^}/p' "$DEPLOY_ROOT/lib/up.sh")"
  [ "$(grep -n 'wait_healthy' <<<"$up" | cut -d: -f1)" -lt "$(grep -n 'ensure_caption_role' <<<"$up" | cut -d: -f1)" ]
  ws="$(sed -n '/^wait_and_smoke() {/,/^}/p' "$DEPLOY_ROOT/lib/lifecycle.sh")"
  [ "$(grep -n 'wait_healthy' <<<"$ws" | cut -d: -f1)" -lt "$(grep -n 'ensure_caption_role' <<<"$ws" | cut -d: -f1)" ]
  grep -q wait_and_smoke <(sed -n '/^mm_upgrade() {/,/^}/p' "$DEPLOY_ROOT/lib/lifecycle.sh")
  grep -q wait_and_smoke <(sed -n '/^mm_restore() {/,/^}/p' "$DEPLOY_ROOT/lib/lifecycle.sh")
}

@test "an upgrade says when the compose file still gives the worker the owner's login" {
  printf '      MM_CAPTION_DATABASE_URL: postgres://mm_admin:x@mm-postgres/matrixmedia\n' > "$MM_ROOT/docker-compose.yml"
  ! compose_gives_captions_own_role || false
  cp "$TMPL" "$MM_ROOT/docker-compose.yml"
  compose_gives_captions_own_role
  sed -n '/^mm_upgrade() {/,/^}/p' "$DEPLOY_ROOT/lib/lifecycle.sh" | grep -q 'compose_gives_captions_own_role'
}

@test "rotate POSTGRES_CAPTION_WORKER_PASS --dry-run alters its role and recreates only the worker" {
  printf 'MM_DOMAIN=x.test\n' > "$MM_ROOT/.env"; generate_secrets
  cp "$TMPL" "$MM_ROOT/docker-compose.yml"
  run bash "$DEPLOY_ROOT/mmctl" rotate POSTGRES_CAPTION_WORKER_PASS --dry-run
  [ "$status" -eq 0 ]
  [[ "$output" == *"ALTER ROLE mm_caption_worker"* ]] || false
  [[ "$output" == *"--force-recreate mm-caption-worker"* ]] || false
  [[ "$output" != *"mm-core"* ]] || false
}

@test "the role file grants only the columns the worker uses" {
  grep -qx 'GRANT SELECT (id, storage_key) ON mm_recordings TO mm_caption_worker;' "$SQL"
  grep -qx 'GRANT UPDATE (status, error, updated_at) ON mm_recording_captions TO mm_caption_worker;' "$SQL"
  ! grep -E '^GRANT' "$SQL" | grep -qE 'ALL|INSERT|DELETE' || false
}
