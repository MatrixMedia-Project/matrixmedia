# MatrixMedia Operations Runbook

## Incident Response

### Service Down

**Symptom**: `mm_up` = 0, health endpoint returns 5xx or unreachable

**Diagnosis**:
1. Check process: `systemctl status matrixmedia` or `docker ps | grep mm-core`
2. Check logs: `journalctl -u matrixmedia -n 100` or `docker logs mm-core --tail=100`
3. Check resources: disk (DB), memory, CPU

**Resolution**:
- **Process crashed**: Check logs for panic/OOM. Restart service.
- **Database locked**: Check for long-running queries. Restart may help for SQLite.
- **Port conflict**: `lsof -i :6167` to find conflicting process.

### SFU Unreachable

**Symptom**: `mm_sfu_health_status` = 0, circuit state = open, streams fail to start

**Diagnosis**:
1. Test LiveKit: `curl http://livekit:7880` (should return HTML)
2. Check LiveKit logs: `docker logs livekit --tail=100`
3. Verify TURN is working: coturn logs

**Resolution**:
- **LiveKit down**: Restart LiveKit container.
- **Network partition**: Check container network connectivity.
- **Credentials wrong**: Verify `MM_SFU_LIVEKIT_API_KEY/SECRET` match LiveKit config.

### High Error Rate

**Symptom**: `mm_http_requests_total{status=~"5.."}` rate > 5%

**Diagnosis**:
1. Check which endpoint: query metrics by path label
2. Check logs for stack traces
3. Check dependencies: DB, homeserver, SFU

**Resolution**:
- **DB errors**: Check disk space, connection pool, locks
- **Homeserver unreachable**: Check network, verify as_token valid
- **SFU errors**: See above

### Stream Join Failures

**Symptom**: `mm_http_requests_total{path=~".*join.*",status="409"}` elevated

**Diagnosis**:
- 409 MM_ROOM_FULL: room at participant cap
- 409 MM_STREAM_ACTIVE: duplicate create attempt
- 404 MM_STREAM_NOT_FOUND: stale state event

**Resolution**:
- Verify capacity limits in config
- Check for stuck active streams: `GET /admin/streams`
- Force-stop stuck streams via admin API

## Routine Operations

### Graceful Restart

```bash
# Systemd
systemctl restart matrixmedia  # Full restart with graceful drain

# Docker
docker-compose restart mm-core
```

mm-core waits for active WebSocket connections to drain (configurable, default 30s).
There is no config reload signal (no SIGHUP handling): settings changes go through the
dashboard (see [Config Reload](#config-reload)).

### Rolling Upgrade (Kubernetes)

```bash
# 1. Update image tag
helm upgrade matrixmedia ./infra/helm/matrixmedia \
  --set image.tag=0.2.0 \
  --reuse-values

# 2. Watch rollout
kubectl rollout status deployment/matrixmedia

# 3. Rollback if needed
helm rollback matrixmedia
```

### Config Reload

After mm-core's first start, its editable settings (video limits, E2EE, federation lists,
CORS origins, monetization and more) live in its database and are changed in Operator
Console → System → **Settings**. A setting marked *live* takes effect when you press
**Save**, with no restart; one marked *restart* is saved as pending and takes effect with
**Apply & restart** on the same page.

For those settings, env vars and the TOML file only seed the first start: a later change
there is ignored (mm-core logs a warning naming the env vars it ignores, and the Settings
page marks them), whether or not you restart. They are used again in safe mode (the
break-glass `MM_SETTINGS_SAFE_MODE=1`, or automatic safe mode when a stored value is
invalid) and for a stored secret mm-core cannot decrypt. Read-only settings (database URL,
signing keys, admin token, listen addresses) and values shared with another service
(Synapse, LiveKit, coturn, mm-switch) stay in env/TOML: change them there and recreate
mm-core (a plain container restart does not re-read env files). See
[deploy/docs/settings.md](../deploy/docs/settings.md).

### Scaling

**Vertical**: increase CPU/memory limits in deployment.
**Horizontal**: increase replicas in Helm values. Requires PostgreSQL (SQLite does not support multiple writers).

## Maintenance

### Database Backup (PostgreSQL)

```bash
# Backup
pg_dump matrixmedia > backup-$(date +%Y%m%d).sql

# Restore
psql matrixmedia < backup-20260404.sql
```

### Database Backup (SQLite)

```bash
# Online backup (safe while running)
sqlite3 /var/lib/matrixmedia/mm.db ".backup /backup/mm-$(date +%Y%m%d).db"

# Restore (service must be stopped)
systemctl stop matrixmedia
cp /backup/mm-20260404.db /var/lib/matrixmedia/mm.db
systemctl start matrixmedia
```

### Migration: SQLite -> PostgreSQL

1. Export SQLite: `sqlite3 mm.db ".dump" > mm-dump.sql`
2. Clean up syntax differences (sed script required)
3. Import to Postgres
4. Update `MM_DATABASE_URL` to Postgres connection string
5. Restart

### Log Rotation

With systemd: use `systemd-journald` (built-in rotation).
With docker: use `json-file` driver with size limits:
```yaml
logging:
  driver: json-file
  options:
    max-size: "100m"
    max-file: "10"
```

### Secret Rotation

Every generated secret in a compose deployment has a documented, ordered
rotation procedure executed by `mmctl rotate <SECRET_NAME>` (preview with
`--dry-run`, list the dependency map with `--list`). See
`deploy/docs/rotation-runbooks.md` for the per-secret runbooks (including the
three tricky ones: `MM_SWITCH_AUTH_SECRET` dual recreate, `MM_JWT_SIGNING_KEY`
forced re-auth, and Postgres `ALTER ROLE` choreography) and
`deploy/docs/secrets-inventory.md` for what each secret protects.

Key rule: rotation restarts use `docker compose up -d --force-recreate` —
plain `restart` does **not** re-read env files.

### Recordings

mm-switch writes a recording to one WebM file on the `recordings-data` volume and makes the MP4 after the
stream. mm-core keeps the rows and asks mm-switch for the rest.

- **A restart of mm-switch during a recording** ends that part. Within about a minute the recording goes on in
  a new part (`..._rec2`, `..._rec3`). After five parts in an hour, or five starts that fail, mm-core gives up,
  logs the error `a recording has stopped while its stream goes on` with the reason, and the host has to press
  record again. `a recording and its recorder disagree; pausing both` means that an answer to a press or a pause
  was lost.
- **A full disk** ends the recordings that are written to it, and nothing else. Watch
  `mm_switch_recorder_write_errors_total`.
- **MP4 files** are made one after another with 2 encoder threads, about 2.7 cores in all.
  `MM_TRANSCODE_THREADS` changes the number of threads. A conversion may take three times the length of the
  recording, at least 60 minutes; `MM_TRANSCODE_TIMEOUT_MIN` sets one fixed limit in minutes instead. Both are
  environment variables of mm-switch.
- **Files of a deleted recording** are removed by a loop with the heartbeat `recording_file_deletions`. A request
  that fails is repeated after 5 minutes, then later and later, up to every 6 hours. After two days mm-core logs
  the error `the files of a deleted recording are still there`. The open requests:

```sql
SELECT recording_id, attempts, last_error, requested_at, last_attempt_at
FROM mm_recording_file_deletions ORDER BY requested_at LIMIT 50;
```

### Retention Cleanup

```bash
# Trigger recording cleanup
curl -X POST http://admin:6168/_mm/admin/v1/recordings/cleanup \
  -H "Authorization: Bearer $ADMIN_TOKEN"
```

### Streaming Owner of a Room

The first person who claims a room decides who may stream there and whether MatrixMedia is
on. Claiming, and every later change, needs a member of the Matrix room with a power level
of at least 50 and at least the room's `state_default`. A server without
`MM_SYNAPSE_ADMIN_TOKEN` cannot check this and refuses these changes. A recorded owner who
no longer manages the room can change nothing, and nobody else can until the claim is
removed.

List the recorded owners, and compare them with the people who manage each room in Matrix:

```sql
SELECT h.matrix_room_id, h.owner_user_id, h.mode,
       cardinality(h.allowed_user_ids) AS allowed, h.updated_at,
       c.mm_enabled, c.updated_by
FROM mm_room_stream_hosts h
LEFT JOIN mm_room_config c ON c.matrix_room_id = h.matrix_room_id
WHERE h.owner_user_id IS NOT NULL
ORDER BY h.updated_at DESC;
```

Remove a claim (the room id URL-encoded). The room is then open to every member again, and
a person who manages it can claim it:

```bash
curl -X DELETE \
  "http://admin:6168/_mm/admin/v1/rooms/%21abc123%3Aexample.com/stream-permissions" \
  -H "Authorization: Bearer $ADMIN_TOKEN"
```

The answer names the previous owner; `mm_security_audit` keeps who removed the claim, with
the old mode and allowlist. The MatrixMedia switch (`mm_room_config`) stays as it is.

### Links Removed from Ads

An ad's link has to be an `https://` link. The upgrade that brought this rule (migration V085)
removed every other link from existing ads, `http://` ones included. The ads keep playing,
without a link. The removed links are kept:

```sql
SELECT r.creative_id, c.owner_type, c.owner_id, c.title, c.status,
       r.click_through_url AS removed_link, r.removed_at
FROM mm_ad_removed_links r
JOIN mm_ad_creatives c ON c.id = r.creative_id
WHERE c.status <> 'deleted' AND c.click_through_url IS NULL
ORDER BY r.removed_at DESC;
```

Ask the owner for an `https://` link and set it on the dashboard's Ads page, or upgrade an
`http://` one yourself when the same page answers over `https://`. Do not open a removed link
that does not start with `http`.

## Monitoring

### Key Metrics to Watch

- `mm_streams_active` -- should be > 0 during business hours
- `mm_sfu_health_status` -- must be 1
- `mm_http_requests_total` rate -- baseline traffic
- `mm_join_latency_seconds` p95 -- alert if > 2s

See `docs/slo-sli.md` for full SLO definitions.

### Dashboard Access

Grafana: import `infra/grafana/matrixmedia-overview.json`
Prometheus alerts: `infra/prometheus/matrixmedia-alerts.yml`
