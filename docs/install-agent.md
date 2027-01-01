# Install MatrixMedia: instructions for AI agents

You are an AI agent installing MatrixMedia on a Linux server for a human operator. Follow these steps in order. Every command has an **expect** line. If you get anything else, stop at that step and report it; don't improvise around it.

The same install for people is in [install.md](install.md). The installer's reference is [deploy/README.md](../deploy/README.md).

> **Release: 0.13.0.** This guide is brought up to date with every release. It installs the newest one; if `grep '^MM_VERSION=' /opt/mm/versions.env` after the install or the [tags page](https://github.com/MatrixMedia-Project/matrixmedia/tags) shows a newer release than this line, tell the human that the guide may be behind.
>
> **Tested:** the `try` install of 0.13.0, the upgrade from 0.12.1 and a restore, on 2026-12-23 on a clean Ubuntu 24.04 machine. A `domain` install with real Let's Encrypt certificates and matrix.org's federation tester was last run on 2026-11-08, with an earlier release (Hetzner Cloud `cx23`, 2 vCPU, 4 GB).

> **Known fault of 0.13.0: nobody can go live on a server of their own yet.** The MatrixMedia apps in the stores stream only on the project's own server, whatever server you sign in to. OBS and other encoders are refused with error 502, because the installer doesn't tell the media server where to check a stream key. There is no page for going live in the browser. Chat, calls and the consoles work. **Tell the human this before anything else.** If they want the server for streaming, advise them to wait for a release whose changelog says that it is repaired.

**In short:** say what doesn't work yet, ask the questions, check the server, install, prove that calls carry picture and sound, hand over.

## Rules

1. **Ask the human first** before you:
   - create or pay for a server
   - change DNS records
   - change a firewall
   - stop a service you didn't start
   - use `--demo`
   - upgrade to a new release
   - run `mmctl uninstall --purge`, `mmctl restore`, or `rm -rf /opt/mm`. These delete data.
2. **Never put secrets in the conversation.** Don't print any of these:
   - `/opt/mm/.env` (holds the Stripe keys)
   - `/opt/mm/.env.secrets`
   - `/opt/mm/secrets/*`
   - `/opt/mm/config/*` (rendered configs contain passwords)
   - anything in `/opt/mm/backups/`
   - the `owner_pass` line of `/opt/mm/admin.credentials`

   Give the human the file path; they read it.
3. **Don't sign in with the owner password yourself.** The human does the first sign-in.
4. **Don't hand-edit** `/opt/mm/docker-compose.yml`, `/opt/mm/config/*` or `/opt/mm/versions.env`. To change the install, re-run the installer. Runtime settings live in the Operator Console.
5. **Never use `mmctl update`.** It restarts without a backup, and the database cannot roll back.
6. **Never combine `--demo` with real Stripe keys.**
7. **Never purge to "fix" a failed install.** Re-running the install command keeps secrets and data. If an install already completed here, the re-run backs up first, because a re-run without a pinned release also upgrades.

## Step 0: Ask the human

First find out **what they want to deploy**:

| They want to | Do this |
|---|---|
| Look at it on their own computer | Not this guide. One container: [try-it-docker.md](try-it-docker.md). |
| Run a new server | This guide. |
| Add it to a Matrix server they already run | **The installer can't do that.** It always builds a new Matrix server of its own, on a machine of its own. Say so before anything else. Offer a second server under its own name, for example `live.example.org`. In `domain` mode people can join its rooms with the accounts they have, through Matrix federation. Streams don't work there yet: see the known fault above. [deploy-poc.md](deploy-poc.md) shows a hand-made demo beside an existing server. It is for tests: don't build that on a server people use. |
| Run it on Kubernetes | Not this guide. See [deployment.md](deployment.md#6-helm--kubernetes-deployment). |
| Update a server that has MatrixMedia | [Later tasks](#later-tasks), "Move to a new release". |

Then ask these questions in **one message**. Take the default where the human has no opinion, and say which defaults you took.

| # | Question | Default | Why it matters |
|---|---|---|---|
| 1 | Only a trial, or a server to keep? (`try` or `domain`) | `domain` | `try` needs no domain, but its certificate is self-signed: phone apps can't connect. It has no federation, and moving to a real domain later means a fresh install. |
| 2 | Which domain? (`DOMAIN`, `domain` mode) | none, ask | It becomes part of every account (`@user:DOMAIN`) and **can't be changed later**. The bare name has to point at this server. If a website lives there, suggest a subdomain such as `chat.example.org`. |
| 3 | Which server, and do you have root access by SSH? | none, ask | A fresh Ubuntu or Debian machine, x86-64, 4 GB RAM or more, 20 GB free, public IPv4, ports 80 and 443 unused. The human creates and pays for it. |
| 4 | Who changes the DNS records and the firewall? | the human | Three A records and the ports of Step 1. With Cloudflare, the records must be "DNS only": behind its proxy they show another address, and the install stops. |
| 5 | Which email address for the certificates (`EMAIL`), and which one may **everybody see** (`SUPPORT_EMAIL`)? | none, ask both | The server's front page shows a contact address. Without `--support-email` it shows the certificate address. |
| 6 | Is it all right that **anybody can create an account**? | tell them, get a yes | The server's sign-up (`/mm/v1/register`) is open to everybody who can reach it: 5 accounts per IP address and hour, no email check. This release has no switch to close it, only the limit (Operator Console → System → Settings → Security). Synapse's own registration is off, but that does not close this one. If the server has to be closed, stop here. |
| 7 | What should the owner's account be called? (`OWNER`) | `admin` | The owner signs in with it as `@OWNER:DOMAIN`. The installer makes the password. |
| 8 | Is it for streaming? How many people would watch at once? | tell them the known fault | Going live doesn't work on an own server in this release. For later: one stream has **50 seats, the host's included**, and there is no setting for it. In this release somebody who closes the page keeps the seat until the stream ends, so plan for fewer. Every viewer needs up to 2.5 Mbit/s of the server's upload (50 viewers: about 130 Mbit/s). Recordings stay on the server's disk for 90 days. |
| 9 | Payments: off, or a demo with play money? | off | Real payments are switched on later, by the human (Step 5). **Off also means:** no tips, subscriptions or priced links, and no following, trending, recommendations or likes. |
| 10 | Where should copies of the backups go? | the human decides later | A backup runs every night, but onto the same disk. A copy elsewhere has to be encrypted: it holds every secret. |
| 11 | Which release? | the newest | Or a tag (Step 2). |

Don't start before you have 1, 2, 3, 5 and 6 (in `try` mode: 1, 3 and 6).

Work in a root shell on the server (`sudo -i` if you log in as another user). Set the values once, so nothing is pasted literally:

```bash
DOMAIN=chat.example.org             # domain mode only
EMAIL=admin@example.org             # domain mode only: for the certificates
SUPPORT_EMAIL=help@example.org      # domain mode only: everybody can see it on the front page
OWNER=admin                         # lowercase: a-z 0-9 . _ = / -
```

In `try` mode the installer picks the domain itself: the server's IPv4 with dots replaced by dashes, plus `.sslip.io` (for example, `203.0.113.7` becomes `203-0-113-7.sslip.io`). Set it after Step 1 with `DOMAIN="$(curl -fsS4 https://api.ipify.org | tr . -).sslip.io"`.

## Step 1: Check the server (read-only)

```bash
id -u                                                    # expect: 0
uname -m                                                 # expect: x86_64   (on ARM the installer stops: images are amd64-only)
. /etc/os-release && echo "$ID"                          # expect: ubuntu or debian
awk '/MemTotal/{print int($2/1024)}' /proc/meminfo       # expect: >= 3277  (a "4 GB" server reports ~3800)
df -Pk /opt | awk 'NR==2{print int($4/1048576)}'         # expect: >= 20
curl -fsS4 https://api.ipify.org; echo                   # expect: a public IPv4 (not 10.x, 172.16-31.x, 192.168.x, 100.64-127.x)
ss -ltnH '( sport = :80 or sport = :443 )'               # expect: no output
ls -d /opt/mm 2>/dev/null                                # expect: no output
ip -4 route | grep -E '^(10\.213\.4[78]|172\.28\.0)\.'    # expect: no output (Docker networks of MatrixMedia use these addresses)
```

`/opt/mm` exists: MatrixMedia was installed here before, maybe not to the end. **Stop and ask the human.** Running the installer over a finished install moves it to the newest release.

If any other line fails, stop. Tell the human which requirement isn't met (minimums: x86-64 Ubuntu/Debian, 4 GB RAM, 20 GB free under `/opt`, public IPv4, ports 80/443 free).

**Firewall.** Run `ufw status 2>/dev/null | head -1` and check the provider's firewall if there is one. These must be open inbound:

- TCP: 80, 443, 3478, 5349, 7881
- UDP: 3478, 50000–50020, 50021–50040, 50100–50300

The installer's `ufw` check looks for those three UDP ranges by name. If anything is closed, ask the human before opening it. Never switch a firewall on without allowing SSH first (`ufw allow OpenSSH`).

**`domain` mode only: DNS.** All three names must resolve to the IPv4 address from above:

```bash
for h in "$DOMAIN" "matrix.$DOMAIN" "call.$DOMAIN"; do echo "$h $(getent ahostsv4 "$h" | awk '{print $1; exit}')"; done
# expect: each name followed by the server's public IPv4
getent ahostsv6 "$DOMAIN" | grep -v '::ffff:' | head -1
# expect: no output (an AAAA record), unless the server has a public IPv6
```

If a name shows an address of a proxy such as Cloudflare, ask the human to switch that record to "DNS only". If DNS is wrong, ask the human to create A records for `DOMAIN`, `matrix.DOMAIN` and `call.DOMAIN` pointing at the server's IPv4. Re-check until all three resolve. If an AAAA record exists and the server has no IPv6, ask the human to remove it. The installer only warns about it.

## Step 2: Install

Always pass `--non-interactive` and a mode flag (`--no-domain` or `--domain`). Without them, at a terminal, the installer starts a guided setup that waits for keyboard answers.

The install takes several minutes (3 to 8 in our tests, including installing Docker and pulling images). Run it in the background so neither a command timeout nor a dropped SSH session kills it. The `set -o pipefail` makes a failed download count as a failure.

`try` mode:

```bash
nohup bash -c 'set -o pipefail; curl -fsSL https://raw.githubusercontent.com/MatrixMedia-Project/matrixmedia/main/deploy/install.sh | bash -s -- --no-domain --admin-user "$1" --non-interactive; echo "exit=$?"' _ "$OWNER" > /root/mm-install.log 2>&1 &
```

`domain` mode:

```bash
nohup bash -c 'set -o pipefail; curl -fsSL https://raw.githubusercontent.com/MatrixMedia-Project/matrixmedia/main/deploy/install.sh | bash -s -- --domain "$1" --email "$2" --support-email "$3" --admin-user "$4" --non-interactive; echo "exit=$?"' _ "$DOMAIN" "$EMAIL" "$SUPPORT_EMAIL" "$OWNER" > /root/mm-install.log 2>&1 &
```

**Once an install has finished, leave `--admin-user` out** if you ever run this command again: with it, the installer signs in with the password it made, and stops if the owner has changed it.

To follow the steps, add `MM_PROGRESS_FILE=/root/mm-progress` before `bash -s` in either command. The installer appends one tab-separated line per step to that file (`step`, number, total, id, label) and a final `done <domain>` line when it finished; a run that fails stops after the step that failed. A finished install also writes `/opt/mm/install-result.json`: the domain, the console, studio, homeserver and call addresses, the owner's Matrix ID and where the generated password is kept (never the password itself).

For demo payments (question 9), add `--demo` before `--non-interactive`.

That installs the latest release. For a specific release, add `MM_DEPLOY_REF=<tag>` right before the second `bash`: `| MM_DEPLOY_REF=<tag> bash -s -- …`.

Then poll every 30 seconds, for up to 20 minutes, until an `exit=` line appears:

```bash
grep -m1 '^exit=' /root/mm-install.log || tail -n 3 /root/mm-install.log
```

**Success requires all three:**

```bash
grep -c '^exit=0$' /root/mm-install.log                  # expect: 1
grep -c '\[mm\] self-smoke passed' /root/mm-install.log  # expect: 1
grep -o '\[mm\] DONE\..*' /root/mm-install.log           # expect: one line starting "[mm] DONE. Operator Console: https://matrix.DOMAIN/_mm/dashboard/"
```

**`WARN` lines alone are not failures.** Judge only by the three checks above. These warnings are normal:

- `TEMP MODE …` and `TEMP install …` in `try` mode
- `smoke: federation tester says this server does NOT federate` or `could not reach the federation tester` (advisory; most likely in `try` mode)
- `clock: could not …`

On any failure, go to [If something fails](#if-something-fails).

## Step 3: Check the services

On the server:

```bash
mmctl doctor; echo "doctor=$?"      # expect: "[mm] self-smoke passed" and doctor=0
mmctl status                        # expect: every container "Up"; those with a health check "(healthy)"
                                    #         (17 containers; 19 with --demo)
ls /etc/cron.d/matrixmedia-backup   # expect: the file (the nightly backup, 03:17)
mmctl backup && mmctl check; echo "check=$?"   # expect: check=0 (it fails until a first backup exists)
```

`mmctl check` warns that backups are only on this server's own disk until question 10 is settled. That is no failure.

From outside the server (your own machine, if that's a different one; set `DOMAIN` there too). A bad certificate shows up as `000`. Only in `try` mode, write `-ks` instead of `-s`, because the certificate is self-signed:

```bash
for u in "https://$DOMAIN/.well-known/matrix/client" \
         "https://matrix.$DOMAIN/_matrix/client/versions" \
         "https://matrix.$DOMAIN/_mm/dashboard/" \
         "https://matrix.$DOMAIN/_mm/viewer/" \
         "https://call.$DOMAIN/"; do
  echo "$(curl -s -m 20 -o /dev/null -w '%{http_code}' "$u") $u"
done
# expect: 200 on every line
```

`https://matrix.DOMAIN/` answers `200` too: it's the server's welcome page, with the contact address of question 5.

## Step 4: Prove that picture and sound work

**Everything up to here only tested web addresses.** With the UDP ports closed, all of it passes, and calls still have no picture and no sound. Don't report the install as working before this step.

**1. Do the media packets arrive?** This finds a provider firewall, which the installer can't see. You need a second machine outside the server's network, with `bash` (your own, or the human's computer).

```bash
# On the second machine: its public address
curl -fsS4 https://api.ipify.org; echo

# On the server: put that address into FROM, start this, then run the next block within 30 seconds
command -v tcpdump >/dev/null || apt-get install -y tcpdump
FROM=198.51.100.20
timeout 30 tcpdump -lnqi any "udp and src host $FROM and (dst port 3478 or dst portrange 50000-50040 or dst portrange 50100-50300)" 2>/dev/null \
  | grep -oE '\.(3478|50[0-9]{3}):' | tr -d '.:' | sort -un
# expect: 3478, 50000, 50021 and 50100, one per line

# On the second machine, in bash (zsh can't do this): the server's address
SERVER=203.0.113.7
bash -c 'for n in 1 2 3; do for p in 3478 50000 50021 50100; do echo x > /dev/udp/$0/$p; done; sleep 1; done' "$SERVER"
```

A port that is missing is blocked before it reaches the server. Ask the human to open its range (Step 1) in the provider's firewall, then repeat.

**2. A real call, by the human (`domain` mode).** You can't do this one alone. Ask the human to:

1. Make a second account in Operator Console → People → Users → Create User.
2. Open `https://call.DOMAIN` in the browser of two phones, one of them **on mobile data**, not in the same Wi-Fi, and join the same call. If it asks for a sign-in, they use the two accounts.

**Done means: the human says that each phone shows the picture and plays the sound of the other.** If not, see "no picture or no sound" in [If something fails](#if-something-fails).

**3. Streams.** With 0.13.0 this can't be proven, because nobody can go live (see the known fault at the top). Say so plainly in your report. Don't suggest that the human is doing something wrong, and don't edit the compose file to get around it.

## Step 5: Hand over to the human

Report this (fill in DOMAIN; never the password):

- **Operator Console:** `https://matrix.DOMAIN/_mm/dashboard/`. Sign in as `@OWNER:DOMAIN`.
- **Owner password:** on the server, run `sudo cat /opt/mm/admin.credentials`. Change it after the first sign-in (any Matrix app's account settings). Re-runs and upgrades don't need it.
- **`@mm-core:DOMAIN`** is the server's own admin account (mm-core uses it to talk to Synapse). Don't delete it or change its password.
- **Other people:** you make their accounts in Operator Console → People → Users. A forgotten password is reset there too: the server sends no email. Reports, suspensions and takedowns are under People → Moderation.
- **Matrix apps** (Element, FluffyChat, MatrixMedia): custom homeserver `DOMAIN`.
- **Streaming doesn't work yet** on a server of their own: repeat the known fault. Creators have their pages at `https://matrix.DOMAIN/_mm/studio/`, and can make a stream key there (Profile → Defaults), but an encoder that uses it gets error 502.
- **Calls:** `https://call.DOMAIN`. **Viewer:** `https://matrix.DOMAIN/_mm/viewer/`.
- **Payments are off**, and with them following, trending, recommendations and likes. To switch them on, the human enters three Stripe values in Operator Console → System → Settings → Monetization: the secret key, the signing secret of a webhook to `https://matrix.DOMAIN/_mm/webhooks/stripe`, and the signing secret of a Connect webhook to `https://matrix.DOMAIN/_mm/webhooks/stripe/connect`. Then they turn payments on and press **Apply & restart**. Steps: [deployment.md](deployment.md#5-stripe-setup).
- **Backups:**
  - `mmctl backup` saves the config, every secret, the signing key and both databases to `/opt/mm/backups/` (root-only files). `mmctl backup --media` adds uploaded media and recordings, which can be large.
  - It runs every night at 03:17 (`mmctl backup --nightly off` stops that). Without cron on the server it does not run: the installer warns then.
  - Copies must leave the server and be kept like passwords. `MM_BACKUP_COPY_CMD` in `/opt/mm/.env` names a program that gets the new files after every backup: [disaster-recovery.md](disaster-recovery.md#keep-a-copy-somewhere-else).
  - Backups older than 14 days are deleted when a backup succeeds (`MM_BACKUP_KEEP_DAYS` in `/opt/mm/.env`; `0` keeps all).
- **What was proven and what was not:** the packets and the call of Step 4, and everything you had to leave out.
- **Not part of an install:** email, push messages for the official MatrixMedia apps, and monitoring dashboards.
- In `try` mode, add: the browser shows a certificate warning, phone apps won't connect, and moving to a real domain means a fresh install.

## What this release can do

Every feature of release 0.13.0, and what an install makes of it. Use it to answer the human's questions, and don't promise anything that isn't here. **Everything about streams, recordings and creators needs somebody who can go live, and on a server of your own nobody can in this release.** Those rows say what is set up and waits for that repair. The details are in the [changelog](../CHANGELOG.md).

| Feature | After an install | To use it |
|---|---|---|
| **Matrix server** (Synapse): accounts, rooms, chat, federation | On. No federation in `try` mode | |
| **Voice and video calls** (Element Call) | On | `https://call.DOMAIN`; needs the UDP ports |
| **Going live from the MatrixMedia app** | **Doesn't work on your own server:** the app streams only on the project's own | Wait for a release of the apps. Limits: one stream per room, 50 seats with the host's, 12 hours (Settings → Streaming & Media) |
| **Going live with OBS or another encoder** (WHIP) | **Refused with error 502** | Wait for a release of the server. Stream keys can be made in Creator Studio, also several with a label of their own. In this release the browser viewer would show such a stream without a picture |
| **Pause and resume**; the host comes back after a crash or a lost connection | On | |
| **Watching in the browser**, share links for people without an account | On | The host makes the link. A link with a price in sats needs payments |
| **Relay for viewers on strict networks** (TURN), such as some offices and hotels | Off for streams: there they may see nothing. Calls can fall back to TCP port 7881 | It needs changes to the media services by hand; don't promise it |
| **Recordings** with MP4 copies | On, the host starts them | Kept 90 days (Settings → Recording & Storage). H.264 streams, which is what OBS sends, can't be recorded in this release |
| **Captions**, live and for recordings | Off until a creator switches them on (Creator Studio → Profile → Defaults) | English only. The work needs processor time and memory: plan more than 4 GB of RAM |
| **Title, category, tags, language and age rating** of a stream, changeable while live | On | |
| **Search** over streams, recordings, creators and public channels | On, for signed-in people | A creator can take a stream out of it |
| **Following creators, go-live notices, trending, "For you", likes** | Off while payments are off | Switch payments on |
| **Finding streams of other servers** | Off | List the servers in Settings → Federation (`federation.allow_list`). From then on only people of the listed servers can join your streams; with an empty list everybody can who is not on the deny list |
| **Card tips and subscriptions** (Stripe): tiers with badges, changing tiers, receipts, 3 days' grace after a failed payment. The money goes to the creator's own Stripe account | Off | Step 5, "Payments" |
| **Lightning tips**, paid straight to the creator's wallet | Off | Payments on, and the creator enters a Lightning Address. A host can refuse them for a stream |
| **Chat badges** for creators, moderators and subscribers | On; the subscriber badge needs payments | |
| **Alerts in OBS** for tips and subscriptions | Needs payments | Creator Studio → Overlay |
| **Payments sandbox**: play money for named accounts on a real server | Off | Operator Console → Monetization → Payments Sandbox |
| **Creator Studio and Operator Console**, with settings that are changed in the browser | On | |
| **Moderation**: reports, suspending, hiding, taking down | On | Operator Console → People → Moderation |
| **Links to your own terms** for creators and subscribers | Empty | Settings → Monetization |
| **Ads** | No ads run until somebody uploads one. Uploaded videos are not converted | The converter is a separate worker: `deploy/docs/rotation-runbooks.md`, runbook C |
| **Rented relay servers** for larger audiences | Off, nothing is rented | **Costs money at a provider; ask the human first.** It doesn't lift the limit of 50 seats |
| **Rented GPU servers** (several qualities) | Off | Only test boots work; no stream uses them yet |
| **Streamer credits** (relay costs charged to streamers) | Off | |
| **Encryption of streams between participants** | Off (Settings → Streaming & Media) | The media server of an unencrypted stream sees picture and sound |
| **Plugins and own tools** | On | Stable contract: [docs/plugins](plugins/llms.txt) |
| **Backups, upgrades, restore, a health report** | Nightly backup on | [Later tasks](#later-tasks) |

## If something fails

Find the line in `/root/mm-install.log` and act on it:

| Log line contains | Do this |
|---|---|
| `unsupported CPU architecture` | Stop. The images are amd64-only; ask the human for an x86-64 server. |
| `need a server with at least 4 GB of RAM` | Stop. Ask the human for a server with 4 GB or more. |
| `need >=20GB free on /opt` | Stop. Report `df -h /opt`; ask the human to free space or resize. |
| `host has no public IPv4` | Stop. The server needs a public IPv4; ask the human. |
| `port 80 already in use by something that is not MatrixMedia` (or 443) | Run `ss -ltnp '( sport = :80 or sport = :443 )'` and report the process. Ask before stopping it, then re-run Step 2. |
| `DNS for … does not point to … after ~10m` | Report which host. Ask the human to fix that A record, re-check with `getent` (Step 1), then re-run Step 2. |
| `DNS for … does not point to …`, and the name shows an address you don't know | A proxy such as Cloudflare answers for it. Ask the human to switch the record to "DNS only". |
| No log line: a call connects, but there is **no picture or no sound** | UDP is blocked. Repeat Step 4, part 1, and have the missing range opened. If all four ports arrive and only some people see nothing, their network blocks UDP: have them try mobile data (this release has no relay for streams). Otherwise report `mmctl logs mm-switch 2>&1 \| tail -40` and `mmctl logs coturn 2>&1 \| tail -20`. |
| An encoder such as OBS gets `502` and `key resolution failed` | The known fault of this release (see the top). Nothing on the server is broken; don't try to repair it. |
| `docker install failed` | Stop. Report the lines above it; the human installs Docker, then re-run Step 2. |
| `could not download https://github.com/…/archive/….tar.gz` | The `MM_DEPLOY_REF` tag doesn't exist, or GitHub is unreachable. Fix the tag or drop it. |
| `exit=` is not 0 and the log is nearly empty | The script download failed (network or URL). Check `curl -fsSI https://raw.githubusercontent.com/MatrixMedia-Project/matrixmedia/main/deploy/install.sh`. |
| `stack did not become healthy` | Run `mmctl status`. For each container that isn't Up or healthy, run `mmctl logs <service> 2>&1 \| tail -40`. Report them; don't edit files. |
| `BACKUP FAILED, so nothing was changed` | A re-run found a completed install and could not back it up. Run `mmctl status`. If the stack is stopped, ask the human, run `mmctl start`, then re-run Step 2. Never set `MM_SKIP_BACKUP=1` without the human's explicit OK. |
| `could not capture admin token: … answered: …` | The server's own admin account (`@mm-core`) could not sign in. Report the text after `answered:`, plus `mmctl logs traefik 2>&1 \| tail -20` and `mmctl logs synapse 2>&1 \| tail -20`. |
| `the owner account @… cannot sign in` | That account already exists with another password. Ask the human to re-run with `--admin-pass '<current>'` themselves, since you must not handle the password. |
| `smoke: certificate for matrix.… does not validate` | Let's Encrypt didn't issue. Re-check DNS (Step 1) and that port 80 is reachable from the internet, then report `mmctl logs traefik 2>&1 \| grep -i acme \| tail -20`. Retry with `mmctl renew-certs` and `mmctl doctor`. Once that passes, **run Step 2 again**: see the next row. |
| `self-smoke failed` (other `smoke:` lines above it) | Wait 60 s, then run `mmctl doctor`. If it still fails, report the `WARN: smoke:` lines (each names a URL and a status code). If it passes, **run Step 2 again**: the installer stopped at its self-test, before it wrote the owner's password file and the nightly backup job. |
| `mm-core did not become healthy after its restart` | Report `mmctl logs mm-core 2>&1 \| tail -40`. |
| `WARN: ufw is active but does not allow …/udp` | A warning: the install can still succeed, but calls will have no media. Ask the human, then run the `ufw allow …` command it prints. No re-run is needed. |
| `WARN: clock skew` | A warning. Run `systemctl enable --now systemd-timesyncd`. No re-run is needed. |
| `WARN: … has an AAAA record but this host has no public IPv6` | A warning. Ask the human to remove the AAAA record (or give the server IPv6). No re-run is needed. |

After the human fixes something, run the **same** Step 2 command again (after a finished install: without `--admin-user`). Never use `mmctl uninstall --purge` to recover unless the human explicitly says to delete all data.

## Later tasks

| Task | Command | Notes |
|---|---|---|
| Health check | `mmctl check` | Containers, disk, self-test and backup age. Changes nothing. Fails until a first backup exists, and warns when the newest is older than two days. |
| Back up | `mmctl backup` | Config, secrets, signing key and both databases → `/opt/mm/backups/`. `--media` adds uploads and recordings. Keeps 14 days. Runs every night by itself. |
| Re-pull the installed release | `mmctl upgrade` | Backs up first, then pulls the **same** pinned images, brings the configuration files up to date, restarts and self-tests. `mmctl upgrade --dry-run` only says which files would change. If its last lines say files are NOT up to date, somebody edited them: show the human the names and ask, don't overwrite them. On a smoke failure it prints the restore command; ask the human before restoring. |
| Move to a new release | `mmctl upgrade --to <tag>`, then `mmctl doctor` | Ask the human first, and read the "Upgrade notes" of every release in between ([changelog](../CHANGELOG.md)). Save a copy of `/opt/mm/.env`: lines the installer doesn't know are gone afterwards. `main` means the newest release. It downloads the tag (a wrong tag changes nothing), refuses an older release, backs up, then runs that release's installer with this install's settings. Configuration files the human edited are replaced; the installer names the copies it keeps (`<file>.mm-yours-<time>`), so pass those names on. On failure it prints the restore command; ask the human before restoring. |
| Logs | `mmctl logs <service>` | Services: `traefik synapse postgres mm-postgres mm-core mm-switch mm-web restart-page mm-caption-worker mm-live-engine livekit livekit-egress livekit-ingress lk-jwt-service lk-redis coturn element-call`, with `--demo` also `mm-fakestripe lnbits` |
| Version | `grep '^MM_VERSION=' /opt/mm/versions.env` | `mmctl version` only names what was downloaded, which is `main` on a normal install. |
| Stop / start | `mmctl stop`, `mmctl start` | Data is kept. |
| Remove | `mmctl uninstall` keeps data; `--purge` deletes it | `--purge` asks for a typed `yes`. Needs the human's explicit consent. `/opt/mm` (including backups) stays until deleted. |

## Facts for planning

- **Files:**
  - `/opt/mm/`: config, secrets (`.env.secrets` 0600, `secrets/*` 0640), backups (0600)
  - `/opt/mm/src/`: the downloaded installer; `mmctl` links into it, so keep it
  - `/usr/local/bin/mmctl`
- **After install:** about 1.8 GB RAM and 9 GB disk used on the test server of 2026-11-08, when there were no captions yet. Their two containers may use 3 GB more while they work.
- **With `--non-interactive` the installer writes no log file of its own.** `/root/mm-install.log` from Step 2 is the record.
- **Tags, not releases:** GitHub's "Releases" page is empty. The releases are on the [tags page](https://github.com/MatrixMedia-Project/matrixmedia/tags).
