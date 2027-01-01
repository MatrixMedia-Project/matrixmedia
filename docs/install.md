# Install MatrixMedia on your own server

This guide sets up a complete MatrixMedia server on one Linux machine with one command. You get your own Matrix homeserver with chat, voice and video calls, live streaming, recordings and the creator tools.

You don't need any AI tools. Every step is a command you can read before you run it, and [one section](#prefer-to-read-the-installer-first) shows how to inspect the installer before it touches your server.

> **Tested** on 2026-11-08 on a fresh Hetzner Cloud `cx23` (2 vCPU, 4 GB RAM, 40 GB disk) running Ubuntu 24.04. All three ways were run end to end: *Try it*, *Your domain* (real Let's Encrypt certificates; matrix.org's federation tester passed) and `--demo`.

Using an AI agent instead? Point it at [install-agent.md](install-agent.md).

---

## Before you start

- **Nobody can go live on a server of their own in release 0.13.0.** The MatrixMedia apps in the stores stream only on the project's own server, whatever server you sign in to, and OBS is refused with error 502. Chat, calls and the consoles work. If you want the server for streaming, wait for a release whose changelog says that this is repaired.
- **This sets up a new Matrix server.** It can't be added to a Matrix server you already run, and it needs a machine of its own. If you have one, give MatrixMedia a name of its own, for example `live.example.org`: with *Your domain*, people can join its rooms with the accounts they have, through Matrix federation.
- **Anybody can create an account on it.** The server's sign-up is open to everybody who can reach it: 5 accounts per IP address and hour (Operator Console → System → Settings → Security), without an email check. This release has no switch to close it.
- **One stream has 50 seats, the host's included.** In this release somebody who closes the page keeps the seat until the stream ends. Every viewer needs up to 2.5 Mbit/s of your server's upload.
- **Everything the release can do** is in the table [What this release can do](install-agent.md#what-this-release-can-do), with what is on after an install and what isn't.

## What you get

| Address | What it is |
|---|---|
| `https://matrix.<domain>/_mm/dashboard/` | **Operator Console** and Creator Studio. You sign in here as the server owner. |
| `https://matrix.<domain>/_mm/viewer/` | Public stream viewer |
| `https://matrix.<domain>/_mm/tv/` | The page a TV opens through Google Cast. Nothing to see in a browser; [off at first](watch-on-tv.md) |
| `https://matrix.<domain>` | Your Matrix homeserver, for Element, FluffyChat or the MatrixMedia apps |
| `https://call.<domain>` | Element Call (voice and video calls in the browser) |
| `https://<domain>/.well-known/matrix/…` | Discovery files, so apps can find your server from `@you:<domain>` |

It all runs in Docker on the one server: Traefik (HTTPS), Synapse, two PostgreSQL databases, LiveKit, coturn, mm-core, mm-switch, the web apps and Element Call.

## What you need

- **A Linux server running Ubuntu or Debian on x86-64 (amd64).**
  - The images are built for amd64 only, so ARM servers can't run them. That includes Hetzner `cax`, AWS Graviton, Oracle Ampere and Raspberry Pi. The installer stops straight away on one.
  - The installer installs Docker itself if it's missing.
- **At least 4 GB of RAM** (2 vCPU recommended) and **20 GB free disk** under `/opt`. A finished install uses about 1.8 GB of RAM and 9 GB of disk, before any uploads or recordings.
- **A public IPv4 address.** Calls and streams need it.
- **Root access.** The commands below use `sudo`. If you're logged in as root on a system without `sudo` (minimal Debian), leave `sudo` out.
- **Nothing else using ports 80 and 443.**
- **For a real install:** a domain name whose DNS records you can edit. The try-out mode below doesn't need one.

### Firewall ports

If your provider or your server has a firewall, allow these inbound:

| Port | Protocol | Used for |
|---|---|---|
| 80, 443 | TCP | Web, Matrix, certificates (Traefik) |
| 3478 | TCP and UDP | STUN/TURN (coturn) |
| 5349 | TCP | TURN over TLS (coturn) |
| 7881 | TCP | LiveKit calls over TCP |
| 50000–50020 | UDP | LiveKit call media |
| 50021–50040 | UDP | TURN relay (coturn) |
| 50100–50300 | UDP | mm-switch stream media |

With `ufw`, for example. Keep SSH open (`ufw allow OpenSSH`) before you ever run `ufw enable`.

```bash
ufw allow 80,443,7881,5349/tcp
ufw allow 3478
ufw allow 50000:50020/udp && ufw allow 50021:50040/udp && ufw allow 50100:50300/udp
```

Add the three UDP ranges exactly as written. The installer looks for these ranges by name and warns if `ufw` is active without them. If the UDP ranges are blocked, calls and streams connect but carry no audio or video.

---

## Choose how to install

| | **Try it** | **Your domain** |
|---|---|---|
| Needs a domain | No | Yes, plus three DNS records |
| HTTPS certificate | Self-signed (browser warning) | Real, from Let's Encrypt |
| Phone apps can connect | No (they refuse self-signed certificates) | Yes |
| Talks to other Matrix servers | No | Yes |
| Keep it? | No: the identity is throwaway | Yes |

Moving from *Try it* to *Your domain* later means a fresh install. Your Matrix server name can't be changed once accounts exist.

## Step 1: Get a server

Create a server that meets the list above, with any provider. Log in to it over SSH:

```bash
ssh root@<server-ip>
```

The install runs for a few minutes. If your connection is unreliable, start `tmux` (or `screen`) first, so a dropped SSH session doesn't stop it halfway.

## Step 2: Point your domain at the server (Your domain only)

Pick the domain that becomes your **Matrix server name**: people will be `@name:<domain>`. Then create three DNS **A records**, all pointing at the server's IPv4 address:

| Name | Type | Value |
|---|---|---|
| `<domain>` | A | `<server-ip>` |
| `matrix.<domain>` | A | `<server-ip>` |
| `call.<domain>` | A | `<server-ip>` |

- **Already have a website on that domain?** Use a subdomain as the server name instead, for example `chat.example.org`. The records are then `chat.example.org`, `matrix.chat.example.org` and `call.chat.example.org`, and people are `@name:chat.example.org`. The installer serves Matrix's discovery files at the bare server name, so that name has to point at this server.
- **Using Cloudflare?** Set the three records to "DNS only". Behind its proxy they show another address, and the installer stops.
- **Don't add AAAA (IPv6) records** unless the server has a public IPv6 address. Phone apps and other Matrix servers that prefer IPv6 would reach nothing, while your own browser might still work. The installer warns if it finds one.

Check the records before you continue. Changes can take a few minutes to show up. If `dig` is missing, install it with `apt install dnsutils`.

```bash
dig +short A matrix.<domain>     # must print <server-ip>
```

## Step 3: Run the installer

**Guided (easiest):** run the installer with no options and answer its questions.

```bash
sudo bash -c "$(curl -fsSL https://raw.githubusercontent.com/MatrixMedia-Project/matrixmedia/main/deploy/install.sh)"
```

Use this form, not `curl … | sudo bash`: on Ubuntu 22.04 and later and Debian 12, sudo runs a piped command where it cannot read your answers (the installer then tells you this command).

It checks the server first (processor, memory, disk, free ports, public IP, Docker), then asks:

1. **Address:** *Try it now* (no domain needed) or *Use my own domain*. For your own domain it shows whether the three DNS records already point at this server, and lets you check again.
2. **Owner account:** your username and password. Leave the password empty and the installer makes one and shows it at the end.
3. **Payments:** off for now, or demo payments (pretend money, for trying tips and subscriptions).
4. **Review:** a summary of your answers. Nothing changes until you confirm.

It then installs, showing each step with a tick as it finishes, and ends with the addresses to open and the account to sign in with. The full log is in `/opt/mm/install.log`. If a step fails, it shows the step, the last lines of the log, and what to do next. Running the same command again is safe: it keeps your settings, secrets and data, and on a finished install it offers to update and repair it with the same settings.

The guided setup needs a terminal. Over SSH that is the normal case; if it says it needs a terminal, use `ssh -t`, or one of the commands below.

**Without questions:** pass the answers as options instead. The installer then asks nothing.

**Try it:**

```bash
curl -fsSL https://raw.githubusercontent.com/MatrixMedia-Project/matrixmedia/main/deploy/install.sh | sudo bash -s -- --no-domain --non-interactive
```

**Your domain:** the email address registers your Let's Encrypt account.

```bash
curl -fsSL https://raw.githubusercontent.com/MatrixMedia-Project/matrixmedia/main/deploy/install.sh | sudo bash -s -- --domain <domain> --email you@example.com
```

The installer:

1. Installs Docker if it's missing.
2. Checks the server: CPU type, RAM, disk, public IP, free ports, clock, firewall, IPv6 records.
3. Waits until your DNS records point at the server (up to about 10 minutes).
4. Generates every password and key.
5. Starts the stack.
6. Creates your owner account.
7. Tests itself.

On the test server this took 3 to 4 minutes. The guided setup ends with a summary of the addresses and your sign-in. Run with options, the last lines look like this:

```text
[mm] self-smoke passed
[mm] payments are off (no Stripe keys given). To take payments: Operator Console → System → Settings → Monetization, …
[mm] DONE. Operator Console: https://matrix.<domain>/_mm/dashboard/ (sign in as @admin:<domain>) | Matrix apps: homeserver https://matrix.<domain> | calls: https://call.<domain> | password: /opt/mm/admin.credentials | status: mmctl status
```

Some yellow `WARN` lines are normal. In *Try it* mode the installer reminds you that the identity is throwaway and the certificate self-signed. It may also report that matrix.org's federation tester couldn't confirm federation (that check is advisory). What matters is that the run ends with `self-smoke passed` and `DONE`.

The one-liner installs the latest release (`main`). To install a specific [release](https://github.com/MatrixMedia-Project/matrixmedia/tags), add `MM_DEPLOY_REF=<tag>` after `sudo`: `| sudo MM_DEPLOY_REF=<tag> bash -s -- …`.

### Prefer to read the installer first?

The one-liner downloads this repository into `/opt/mm/src` and runs `deploy/install.sh` from there. You can do the same by hand and review everything before it runs:

```bash
git clone --depth 1 https://github.com/MatrixMedia-Project/matrixmedia.git /opt/mm-src
#   (a specific release: add  --branch <tag>)
less /opt/mm-src/deploy/install.sh /opt/mm-src/deploy/lib/*.sh
sudo /opt/mm-src/deploy/install.sh --domain <domain> --email you@example.com
```

Keep `/opt/mm-src` afterwards: the `mmctl` command is a link into it.

### Choosing the owner account

By default the owner is `admin`, with a generated password saved in `/opt/mm/admin.credentials` (readable by root only). To choose your own:

- **Run the installer from a file in a terminal** (the clone above). It then asks for a username and a password (typed hidden).
- **Or pass `--admin-user alice --admin-pass '…'`.** The password then ends up in your shell history.

The username must be a lowercase Matrix name: `a-z`, `0-9` and `. _ = / -`.

### Your front page and contact address

`https://matrix.<domain>/` shows a small welcome page:
- your server's name;
- links to the Creator Studio and the Operator Console;
- how to sign in;
- a contact address.

The contact address is the one you pass with `--support-email you@example.com`, or your `--email` if you leave it out. Everyone who visits sees it, so choose an address you're happy to publish. A later run of the installer keeps the address you passed.

To show your own site instead, put its files in `/opt/mm/web/landing/`. The installer and upgrades then leave that folder alone. To get the welcome page back, empty the folder and run the installer again.

## Step 4: Sign in

1. Read the owner password:

   ```bash
   sudo cat /opt/mm/admin.credentials
   ```

2. Open the **Operator Console** at `https://matrix.<domain>/_mm/dashboard/`. Sign in with your Matrix ID, `@admin:<domain>` (or the name you chose), and that password.

3. To chat, use any Matrix app (Element, FluffyChat, or the MatrixMedia apps). Choose a custom homeserver, enter `<domain>`, and sign in with the same account.

4. You make the accounts of other people in Operator Console → People → Users. You reset a forgotten password there too, because the server sends no email.

5. Try a call before you invite anybody: open `https://call.<domain>` on two phones, one of them on mobile data. The installer's own test only loads web addresses; it doesn't notice closed UDP ports.

Some things that look wrong but aren't:

- **In *Try it* mode, the browser warns about the certificate.** It's self-signed. Continue past the warning.

If the password was generated for you, change it in a Matrix app's account settings. Nothing else needs it: running the installer again and upgrading leave the owner account alone.

You'll also find an account named `@mm-core:<domain>`. It's the server's own admin account, which mm-core uses to talk to Synapse. Don't delete it or change its password.

## Payments

Without Stripe keys, payments start **off**. Following creators, trending, recommendations and likes are off with them. Everything else works.

To take payments, go to Operator Console → System → Settings → Monetization. Enter your Stripe secret key and the two webhook signing secrets (one for your own account, one for the creators' connected accounts), turn payments on, then press **Apply & restart**. Details are in [deploy/docs/settings.md](../deploy/docs/settings.md).

People whose app was installed from Google Play are sold nothing until you switch that on: Google wants a share of such sales. What that means for you: [google-play-payments.md](google-play-payments.md).

To demonstrate payments without real money, install with `--demo`. It adds a fake Stripe and a Lightning test wallet. **Never use `--demo` with real money.**

---

## Everyday operations: `mmctl`

The installer adds the `mmctl` command. Run it as root.

| Command | What it does |
|---|---|
| `mmctl status` | Lists the containers and their health |
| `mmctl doctor` | Re-runs the installer's self-test |
| `mmctl check` | Health report: containers, disk, self-test, and how old your newest backup is. Changes nothing. It reports a failure until you've taken your first backup. |
| `mmctl logs <service>` | Recent logs, for example `mmctl logs synapse` or `mmctl logs mm-core` |
| `mmctl backup` | Saves the configuration, secrets and both databases to `/opt/mm/backups/`. `--media` adds uploads and recordings. See [Backups](#backups). |
| `mmctl upgrade` | Takes a backup, then re-pulls the images of the **installed** release, brings its configuration files up to date, restarts and self-tests. `--dry-run` only says which files would change. See [Configuration files you edited](#configuration-files-you-edited). |
| `mmctl upgrade --to <tag>` | Moves to another release. See [Upgrading to a new release](#upgrading-to-a-new-release). |
| `mmctl restore [archive]` | Rolls back to a backup (replaces current data; asks first) |
| `mmctl secrets` | Lists which secrets exist (never prints a value) |
| `grep '^MM_VERSION=' /opt/mm/versions.env` | Shows which release is installed (`mmctl version` only names what was downloaded: `main` on a normal install) |

Don't use `mmctl update`: it pulls and restarts without taking a backup first.

### Backups

- **What's in one:** `mmctl backup` saves the configuration, every secret, the server's signing key (its identity to other Matrix servers), and both databases (accounts, rooms, messages, MatrixMedia data).
- **What's not, unless you ask:** uploaded files, recordings, pictures of support tiers and advertising files. They can be large, so only `mmctl backup --media` adds them, as `media-<time>.tar`. `mmctl restore` doesn't put them back: see [Restore media files](disaster-recovery.md#restore-media-files).
- **A new installation takes a backup every night** at 03:17. To install without it, set `MM_BACKUP_NIGHTLY=false` in the installer's environment. A server from before this feature gets no job by itself. Look at your free disk space, then switch it on with `mmctl backup --nightly on` (`off` removes it).
- **Copy backups off the server.** They are on the same disk as the server itself. `MM_BACKUP_COPY_CMD` in `/opt/mm/.env` runs a program of yours after every backup: see [Keep a copy somewhere else](disaster-recovery.md#keep-a-copy-somewhere-else). The files contain every secret, so the second location must be encrypted.
- **Backups older than 14 days are deleted** each time a backup succeeds. To keep them longer, add `MM_BACKUP_KEEP_DAYS=<days>` to `/opt/mm/.env` (`0` keeps every backup). Of the media archives, the newest two are kept (`MM_BACKUP_KEEP_MEDIA`). A failed backup deletes nothing.

[Disaster recovery](disaster-recovery.md) shows how to restore, also on a new server.

### Upgrading to a new release

The database only moves forward: a newer version can change it in ways an older one can't read. So **the backup is your only way back.**

1. Pick the release's tag from the [tags page](https://github.com/MatrixMedia-Project/matrixmedia/tags) (`main` means the newest), read its "Upgrade notes" in the [changelog](../CHANGELOG.md), and run:

   ```bash
   mmctl upgrade --to <tag>
   ```

   It downloads that release first, so a wrong tag changes nothing. It refuses a release older than yours. Then it takes and checks a backup, and runs the new release's installer with your domain, email and mode. If that fails, it prints the `mmctl restore` command that takes you back.

2. Check it:

   ```bash
   mmctl doctor
   ```

   If it fails, roll back with the `mmctl restore` command the upgrade printed. That brings back the old release's settings and image versions with the databases.

`mmctl upgrade --to` pulls the release's published images. If you installed with `--build`, re-run the installer with `--build` instead (see [Running the installer again](#running-the-installer-again)).

### Configuration files you edited

`/opt/mm/docker-compose.yml` and the files in `/opt/mm/config/` are made from the release's templates and your `/opt/mm/.env`. Where you can, change `.env` instead of these files: `mmctl upgrade` then carries the change into all of them. Put a value with a space or a special character in quotes, like `NAME='My Server'`.

If you did edit one:

- **`mmctl upgrade` leaves it alone.** When there is a newer version of it, that goes beside it as `<file>.mm-new`, and the last lines of the upgrade name the file. Compare the two (they can contain passwords), copy over what is missing, or take the new one whole with `cp <file>.mm-new <file>`. Then delete the `.mm-new` file and run `mmctl upgrade` again. Until then your server works with an old file.
- **`mmctl upgrade --to <tag>` and the installer replace it**, because it has to fit the new release. Yours is kept as `<file>.mm-yours-<time>`, and the run names it at its end.

A server installed before mmctl kept a record of its own files can't tell an edited file from an old one. `mmctl upgrade` treats every file there that differs as edited.

### Running the installer again

Running the installer again (to repair or reconfigure) keeps your secrets and your data, and leaves the owner account and its password alone. Three things to know:

- **It replaces configuration files you edited** and keeps yours beside them: see [above](#configuration-files-you-edited).
- **Without `MM_DEPLOY_REF`, it also moves you to the newest release.** To stay on yours, pin `MM_DEPLOY_REF` to the release you have (`grep '^MM_VERSION=' /opt/mm/versions.env` shows it; the tag has a `v` in front).
- **If an install already finished here, it takes a backup first** and stops if that fails, before changing anything. The databases have to be running for that: start the stack with `mmctl start` and run it again. `MM_SKIP_BACKUP=1` skips the backup, which leaves you no way back if the release changed.

## Start over or remove it

- **`mmctl uninstall`** stops everything and **keeps your data**. `mmctl start` brings it back.
- **`mmctl uninstall --purge`** deletes all data: accounts, messages, streams, recordings. You have to type `yes` to confirm.
- **The configuration stays in `/opt/mm`.** That includes your backups in `/opt/mm/backups`, so copy them elsewhere first. To remove everything, delete it as well: `rm -rf /opt/mm`. Also delete `/opt/mm-src` if you cloned the repository by hand.

---

## Troubleshooting

Run `mmctl status` and `mmctl logs <service>` first. Common messages:

| Message | What to do |
|---|---|
| `unsupported CPU architecture` | Use an x86-64 (amd64) server. The images don't run on ARM. |
| `need a server with at least 4 GB of RAM` | Use a bigger server. |
| `need >=20GB free on /opt` | Free up disk space or use a bigger disk. |
| `host has no public IPv4` | Use a server with a public IPv4 address. Calls need one. |
| `port 80 already in use by something that is not MatrixMedia` (or 443) | Stop the other web server (`ss -ltnp 'sport = :80'` shows which one), then run the installer again. |
| `waiting for <host> -> <ip>`, then `DNS for <host> does not point to <ip> after ~10m` | Fix the A record from step 2, wait until `dig +short A <host>` shows the server's IP, then run the installer again. |
| `WARN: clock skew …` | Run `systemctl enable --now systemd-timesyncd`. Federation rejects events from a server whose clock is off. |
| `WARN: ufw is active but does not allow …/udp` | Run the `ufw allow` command it prints. Until you do, calls connect but carry no media. |
| `WARN: <domain> has an AAAA record but this host has no public IPv6` | Remove the AAAA record, or give the server working IPv6. |
| `BACKUP FAILED, so nothing was changed` | A re-run found a finished install and couldn't back it up. Start the stack (`mmctl start`), then run the installer again. |
| `stack did not become healthy` | `mmctl status` shows which container is unhealthy. `mmctl logs <that service>` shows why. |
| `could not capture admin token: signing in @mm-core:<domain> … answered: …` | The server's own admin account couldn't sign in through `https://matrix.<domain>`. Read the text after "answered", plus `mmctl logs traefik` and `mmctl logs synapse`. |
| `the owner account @<name>:<domain> cannot sign in` | The account already exists with another password. Run the installer again with `--admin-pass` and its current password. |
| `smoke: certificate for matrix.<domain> does not validate`, then `self-smoke failed` | Let's Encrypt didn't issue a certificate. Check that DNS points here and port 80 is open from the internet, read `mmctl logs traefik`, then `mmctl renew-certs` and `mmctl doctor`. |
| `self-smoke failed` (other warnings above it) | Each `smoke:` warning names an address and the code it returned. Run `mmctl doctor` again after a minute. |
| Calls or streams connect but there's no audio or video | Open the UDP ranges from [Firewall ports](#firewall-ports). If only some viewers of a stream see nothing, their network blocks UDP (some offices and hotels do); streams have no relay for that yet. |
| Browser works, phone apps or other servers can't connect | Check for an AAAA record pointing nowhere (`dig +short AAAA <domain>`). |

## What this doesn't set up (yet)

- Push notifications for the official MatrixMedia phone apps. Generic Matrix apps such as Element use their own push service and work normally.
- Monitoring dashboards (Prometheus/Grafana). mm-core and mm-switch expose metrics you can scrape.
- Email (password resets, notifications).

## More

- [deploy/README.md](../deploy/README.md): the installer reference (every flag, the files it writes, the rollback contract)
- [deploy/docs/settings.md](../deploy/docs/settings.md): which settings live in the Operator Console and which in `.env`
- [try-it-docker.md](try-it-docker.md): try MatrixMedia on your own computer, in one container
- [install-agent.md](install-agent.md): the same install, written for an AI agent
