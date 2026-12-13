load helper

@test "mm-core media storage (tier badge images) is pinned to the mm-data volume" {
  svc="$(awk '/^  mm-core:/,/^  mm-fleet-runner:/' "$DEPLOY_ROOT/docker-compose.tmpl.yml")"
  grep -qE '^ +MM_STORAGE_LOCAL_PATH: /data/media$' <<<"$svc"
  grep -qE '^ +- mm-data:/data$' <<<"$svc"
}
