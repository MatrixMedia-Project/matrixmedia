# Disaster recovery

This guide is for a server that was set up with the installer (`deploy/install.sh`). Run every
command as root. For Kubernetes, see [Backups in the deployment guide](deployment.md#7-backups).

## What is backed up

| | In every backup | Only with `--media` |
|---|---|---|
| Configuration, all secrets, image versions | yes | |
| The server's signing key (its identity for other Matrix servers) | yes | |
| Both databases: accounts, rooms, messages, MatrixMedia data | yes | |
| Uploaded files, recordings, pictures of support tiers | | yes |
| Advertising files | | yes |

**Not in any backup:** the TLS certificates (they are requested again), your own web pages in
`/opt/mm/web`, and, if you rent servers through the fleet runner, its key file
`/opt/mm/secrets/fleet-runner/key.json`. Keep your own copy of the last two.

## How backups run

A new installation takes a backup every night at 03:17 and keeps 14 days of them in
`/opt/mm/backups`. The job is `/etc/cron.d/matrixmedia-backup`, and its messages are in the
system log (`journalctl -t matrixmedia-backup`).

No backup is taken beside an upgrade, a restore or another run that changes the server's files,
because it could save a half-finished state. `mmctl backup` stops with an error then; the nightly
job writes "another run is changing this server" into the system log and tries again the next
night. It is the same the other way round: an upgrade does not start while a backup is running,
the copy to a second location included.

A server that was installed before this feature gets no job by itself, because daily backups
could fill a small disk. Switch it on after you have looked at the free space:

```bash
mmctl backup --nightly on
```

`mmctl backup --nightly off` removes it. For a new installation without the job, set
`MM_BACKUP_NIGHTLY=false` in the environment of the installer.

The nightly backup holds no media files, because they can be very large. Take them when you
need them, or from a job of your own:

```bash
mmctl backup --media
```

It measures the files first and stops if the disk has too little room.

| Setting in `/opt/mm/.env` | Default | Meaning |
|---|---|---|
| `MM_BACKUP_KEEP_DAYS` | `14` | Days to keep configuration and databases. `0` keeps everything. |
| `MM_BACKUP_KEEP_MEDIA` | `2` | How many media archives to keep. `0` keeps all. |
| `MM_BACKUP_COPY_CMD` | empty | Program that copies a backup to a second location. |

## Keep a copy somewhere else

A backup on the server's own disk is lost together with the server. `MM_BACKUP_COPY_CMD` is the
full path of a program. After every successful backup it runs with the new files as arguments.

**The files contain every secret of your server.** The second location must encrypt them, or
the program must encrypt them before it sends them. Example with [rclone](https://rclone.org),
where `mm-backup` is a remote of the type `crypt`:

```bash
cat > /root/mm-copy-backup.sh <<'EOF'
#!/bin/sh
set -eu
for f in "$@"; do rclone copyto "$f" "mm-backup:$(basename "$f")"; done
EOF
chmod 700 /root/mm-copy-backup.sh
echo 'MM_BACKUP_COPY_CMD=/root/mm-copy-backup.sh' >> /opt/mm/.env
mmctl backup
```

- Give only the path in `.env`, without arguments. Put anything longer into the script.
- Keep the password of the encryption outside this server. Without it the copies are useless.
- MatrixMedia does not delete old files at the second location. Set a limit there.
- If the copy fails, `mmctl backup` ends with an error (exit code 3) and the backup on the
  server stays. An upgrade goes on in that case.

`mmctl check` warns when the newest backup is older than two days and when no copy program is
set.

## Restore on the same server

```bash
ls /opt/mm/backups
mmctl restore /opt/mm/backups/config-<time>.tar.gz
```

**Everything newer than the backup is lost.** The command asks first. It then:

1. checks that the backup is complete; if not, nothing changes;
2. stops everything except the two databases;
3. puts back the configuration, the secrets, the signing key and both databases;
4. starts the server, waits until it is healthy, and tests it.

If a step fails, the services stay stopped, so that they do not write into an incomplete
database. Correct the cause and run the same command again. Until a restore has finished,
`mmctl backup` refuses to run.

## Restore media files

`mmctl restore` does not put media files back. With the server stopped, unpack the archive
into the same places:

```bash
mmctl stop
docker run --rm \
  -v /opt/mm/backups:/in:ro \
  -v matrixmedia_synapse-data:/backup/synapse-data \
  -v matrixmedia_recordings-data:/backup/recordings-data \
  -v matrixmedia_mm-data:/backup/mm-data \
  -v /opt/mm/ad-media:/backup/ad-media \
  -v /opt/mm/web/ads:/backup/web-ads \
  --entrypoint tar postgres:18-alpine xf /in/media-<time>.tar -C /backup
mmctl start
```

Files that are newer than the archive stay. An archive from an older release has only the first
two folders; the command is the same.

## Move to a new server

You need the three files of one backup (`config-…`, `pg-app-…`, `pg-synapse-…`), the media
archive if you have one, and access to your DNS.

1. On the new server, put the files into `/opt/mm/backups`:

   ```bash
   mkdir -p /opt/mm/backups && chmod 700 /opt/mm /opt/mm/backups
   ```

2. Point the DNS records of your domain to the new server.

3. Find the release the backup is from, and install that release with the **same domain**:

   ```bash
   tar xzOf /opt/mm/backups/config-<time>.tar.gz versions.env | grep '^MM_VERSION='
   curl -fsSL https://raw.githubusercontent.com/MatrixMedia-Project/matrixmedia/v<version>/deploy/install.sh \
     | sudo MM_DEPLOY_REF=v<version> bash -s -- --domain <domain> --email <email>
   ```

4. Restore, then the media files as described above:

   ```bash
   mmctl restore /opt/mm/backups/config-<time>.tar.gz
   ```

5. The restored configuration still has the **old server's IP address**. Run the installer again
   with the command from step 3. It keeps all data and writes the new address.

6. Check the result, and sign in with an account from the old server:

   ```bash
   mmctl check
   ```

Do not start the old server again. Two servers with one signing key damage federation.

## Practise it

Do a restore on a spare server every few months, with a domain of its own, and write down how
long it took. A backup that was never restored is a guess.
