# Write a chat bot for MatrixMedia rooms

A chat-bot plugin is an ordinary Matrix bot. MatrixMedia streams live in
Matrix rooms, and the server announces them there with state events, so a bot
that is a member of the room can react to go-live, post notices and answer
commands. There is no MatrixMedia API to call and no key to mint.

The normative rules are in
[`contracts/plugin/v1/events.md`](../../contracts/plugin/v1/events.md) and the
event schemas in [`contracts/events/`](../../contracts/events/README.md).

Onboarding is manual today: you create the bot account, the room owner
invites it and, if needed, raises its power level.

## 1. Create the bot account

The bot is a normal Matrix account on any homeserver that can reach the room,
for example `@livebot:example.org`.

- On a MatrixMedia server, create it like any other account (**Create
  account** in the MatrixMedia apps or the web client), or ask the operator.
- Get the bot's access token: sign in as the bot in Element, then **Settings →
  Help & About → Advanced → Access Token**. Treat it as the bot's password.
  Use a separate session for the bot and do not sign it out while the bot
  runs; signing out revokes the token.

## 2. Invite the bot

A room owner or moderator invites it, for example with
`/invite @livebot:example.org` in Element. The bot joins by itself when it
starts (the example below does).

## 3. Power level, only if needed

| The bot wants to | Power level it needs |
| --- | --- |
| Read state (`dev.matrixmedia.stream`, `dev.matrixmedia.room_config`) and messages | none: any member can |
| Post messages and notices | the room's `events_default`, usually 0 |
| Send state events, redact others' messages, kick | the room's `state_default` or the matching level, usually 50 (`/op @livebot:example.org 50` in Element) |

Ask for the lowest level that works. Never ask for 100. Where its bot has
the power to, MatrixMedia pins its own event types at level 100, so other
members cannot forge them; check the sender anyway (step 5).

## 4. Pick your own command prefix

`!mm` belongs to MatrixMedia's own bot (`@mmbot:<server>`). Your bot must use
its own prefix, for example `!live` or `!quiz`, must not answer `!mm`
commands, and should post `m.notice` messages (other bots ignore notices,
which prevents bot loops).

## 5. Read the stream marker

`dev.matrixmedia.stream` is a state event with state key `""`, sent by the
MatrixMedia server's bot.

- `"status": "active"`: a broadcast is live; `stream_id`, `title`,
  `host_user_id` and `updated_at_ms` describe it.
- `"status": "ended"` (or `{}` from older servers): nothing is live.
- Accept the marker only from MatrixMedia's bot. The room's
  `dev.matrixmedia.room_config` state event names it in
  `event_namespaces.bot_user_id`.
- Ignore fields you do not know. A marker can be stale (the server does not
  refresh it while a stream runs): if `updated_at_ms` is old and it matters,
  ask the server with
  `GET /_mm/client/v1/rooms/{room_id}/streams` (the bot's Matrix access token
  works as the Bearer token; see [contract-reference.md](contract-reference.md#room-streams)).

Event names: plugins use the `dev.matrixmedia.*` names. While the server
migrates from older names, it may write some events under legacy names as
well, or for now only under them. The stream marker is written under both,
so a bot that reads `dev.matrixmedia.stream` works today. Donations, on a
server that still runs its legacy event contract (the default), are written
under the legacy name only; see
[`contracts/events/README.md`](../../contracts/events/README.md) before you
build on donation events.

## 6. Encrypted rooms

Most bots cannot decrypt messages: an end-to-end encrypted room hides the
commands from them. MatrixMedia's own bot has the same limit and says so when
it joins an encrypted room. State events are never encrypted in Matrix, so
the go-live marker stays readable.

Make your bot degrade visibly: when the room is encrypted
(`m.room.encryption` is in its state), post one notice that commands will not
work there. Never fail silently.

## 7. A complete example

`live_bot.py` posts a notice when a broadcast starts or ends, answers
`!live status`, and says once that it cannot read commands when the room is
encrypted. It uses only the Python 3.9+ standard library, never prints
the token, retries rate limits and network errors, and exits with code 2 for
problems retrying cannot fix (a bad token, not invited).

Save it as `live_bot.py` and run:

```sh
export MATRIX_HOMESERVER="https://matrix.example.org"
printf 'Bot access token: '; stty -echo; read -r MATRIX_TOKEN; stty echo; echo
export MATRIX_TOKEN
export ROOM_ID='!AbCdEf123:example.org'
python3 live_bot.py
```

Then go live in that room (for example with
[the ingest guide](getting-started-ingest.md)): the bot posts
`Live now: ...`, and `The stream has ended.` when you stop.

```python
#!/usr/bin/env python3
"""Go-live announcer: a minimal MatrixMedia chat-bot plugin (class C).

Posts a notice when a broadcast starts or ends in one room, and answers
"<prefix> status". Uses only the Python 3.9+ standard library.

Environment:
  MATRIX_HOMESERVER  homeserver base URL, e.g. https://matrix.example.org
  MATRIX_TOKEN       the bot account's access token (never printed)
  ROOM_ID            room to watch, e.g. !AbCdEf123:example.org
  BOT_PREFIX         command prefix (default !live). Never !mm: it is reserved.
"""
import json
import os
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid

STREAM = "dev.matrixmedia.stream"
ROOM_CONFIG = "dev.matrixmedia.room_config"


class Fatal(Exception):
    """A problem retrying cannot fix."""


class Transient(Exception):
    """A problem worth retrying; .wait is the suggested delay in seconds."""

    def __init__(self, message, wait=5.0):
        super().__init__(message)
        self.wait = wait


def config():
    hs = os.environ.get("MATRIX_HOMESERVER", "").strip().rstrip("/")
    token = os.environ.get("MATRIX_TOKEN", "").strip()
    room = os.environ.get("ROOM_ID", "").strip()
    prefix = os.environ.get("BOT_PREFIX", "!live").strip()
    problems = []
    parts = urllib.parse.urlsplit(hs)
    local = parts.hostname in ("localhost", "127.0.0.1", "::1")
    if not parts.hostname or not (parts.scheme == "https" or (parts.scheme == "http" and local)):
        problems.append("MATRIX_HOMESERVER must be an https:// URL")
    if not token:
        problems.append("MATRIX_TOKEN is not set")
    if not (room.startswith("!") and ":" in room):
        problems.append("ROOM_ID must be a room ID like !AbCdEf123:example.org")
    if not prefix.startswith("!") or prefix == "!mm" or " " in prefix:
        problems.append("BOT_PREFIX must be one word starting with ! and must not be !mm")
    if problems:
        raise Fatal("; ".join(problems))
    return hs, token, room, prefix


def call(hs, token, method, path, body=None, timeout=60):
    """One Client-Server API call. The token goes only in the header."""
    data = None if body is None else json.dumps(body).encode()
    req = urllib.request.Request(hs + path, data=data, method=method)
    req.add_header("Authorization", "Bearer " + token)
    if data is not None:
        req.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return json.load(resp)
    except urllib.error.HTTPError as e:
        try:
            err = json.load(e)
        except ValueError:
            err = {}
        code = err.get("errcode", "")
        if e.code == 401:
            raise Fatal("the homeserver rejected MATRIX_TOKEN (%s)" % code)
        if e.code == 429:
            raise Transient("rate limited", err.get("retry_after_ms", 5000) / 1000)
        if e.code >= 500:
            raise Transient("homeserver error %d" % e.code)
        raise Fatal("%s %s failed: HTTP %d %s %s"
                    % (method, path.split("?")[0], e.code, code, err.get("error", "")))
    except (urllib.error.URLError, TimeoutError, ConnectionError) as e:
        raise Transient("network error: %s" % getattr(e, "reason", e))
    except ValueError:
        raise Transient("the homeserver sent invalid JSON")


def q(s):
    return urllib.parse.quote(s, safe="")


class Bot:
    def __init__(self, hs, token, room, prefix):
        self.hs, self.token, self.room, self.prefix = hs, token, room, prefix
        self.me = call(hs, token, "GET", "/_matrix/client/v3/account/whoami")["user_id"]
        # MatrixMedia's own bot writes the stream marker. The room marker names
        # it; until we see that, assume the default @mmbot on our server.
        self.trusted = "@mmbot:" + self.me.split(":", 1)[1]
        self.live = None  # the current active marker's content, or None
        self.warned_e2ee = False

    def say(self, text):
        path = "/_matrix/client/v3/rooms/%s/send/m.room.message/%s" % (q(self.room), uuid.uuid4().hex)
        call(self.hs, self.token, "PUT", path, {"msgtype": "m.notice", "body": text})

    def on_event(self, ev, announce):
        etype, content = ev.get("type"), ev.get("content") or {}
        if etype == ROOM_CONFIG and ev.get("state_key") == "":
            bot_id = (content.get("event_namespaces") or {}).get("bot_user_id")
            if isinstance(bot_id, str) and bot_id.startswith("@"):
                self.trusted = bot_id
        elif etype == STREAM and ev.get("state_key") == "" and ev.get("sender") == self.trusted:
            if content.get("status") == "active":
                was_live = self.live is not None
                self.live = content
                if announce and not was_live:
                    self.say("Live now: %s (host %s)" % (content.get("title") or "untitled",
                                                        content.get("host_user_id", "unknown")))
            else:  # "ended", or {} from older servers
                was_live = self.live is not None
                self.live = None
                if announce and was_live:
                    self.say("The stream has ended.")
        elif etype == "m.room.encryption" and ev.get("state_key") == "" and not self.warned_e2ee:
            # Degrade visibly: this bot cannot decrypt, so commands will not reach it.
            self.warned_e2ee = True
            self.say("This room is end-to-end encrypted, so I cannot read commands here. "
                     "I will still announce streams.")
        elif etype == "m.room.message" and announce and ev.get("sender") != self.me:
            body = (content.get("body") or "").strip()
            if body == self.prefix + " status":
                self.say("Live now: %s" % (self.live.get("title") or "untitled") if self.live else "Not live.")

    def run(self):
        try:
            call(self.hs, self.token, "POST", "/_matrix/client/v3/join/%s" % q(self.room), {})
        except Fatal as e:
            raise Fatal("could not join %s: invite the bot first (%s)" % (self.room, e))
        sync_filter = json.dumps({
            "room": {"rooms": [self.room], "timeline": {"limit": 50}},
            "presence": {"not_types": ["*"]},
            "account_data": {"not_types": ["*"]},
        })
        since, backoff = None, 1.0
        print("watching %s as %s (prefix %s)" % (self.room, self.me, self.prefix), file=sys.stderr)
        while True:
            params = {"timeout": "30000", "filter": sync_filter}
            if since:
                params["since"] = since
            try:
                resp = call(self.hs, self.token, "GET",
                            "/_matrix/client/v3/sync?" + urllib.parse.urlencode(params))
            except Transient as e:
                wait = max(e.wait, backoff)
                print("sync: %s; retrying in %.0f s" % (e, wait), file=sys.stderr)
                time.sleep(wait)
                backoff = min(backoff * 2, 60.0)
                continue
            backoff = 1.0
            room = resp.get("rooms", {}).get("join", {}).get(self.room, {})
            events = room.get("state", {}).get("events", []) + room.get("timeline", {}).get("events", [])
            events.sort(key=lambda ev: ev.get("type") != ROOM_CONFIG)  # learn the trusted sender first
            for ev in events:
                try:
                    # The first sync replays history: learn the state, announce nothing.
                    self.on_event(ev, announce=since is not None)
                except Transient as e:
                    print("send: %s (notice dropped)" % e, file=sys.stderr)
            since = resp.get("next_batch", since)


def main():
    try:
        Bot(*config()).run()
    except Fatal as e:
        print("error: %s" % e, file=sys.stderr)
        return 2
    except Transient as e:
        print("error: %s" % e, file=sys.stderr)
        return 1
    except KeyboardInterrupt:
        return 0


if __name__ == "__main__":
    sys.exit(main())
```

The example watches one room. For many rooms, drop the room filter, keep one
`live` state per room, and handle invites (`rooms.invite` in the sync
response).

## Checklist

- Own prefix, never `!mm`; post `m.notice`.
- Trust `dev.matrixmedia.stream` only from the bot named in
  `dev.matrixmedia.room_config`.
- Ignore unknown fields; treat `{}` as ended.
- Lowest power level that works.
- Say so in encrypted rooms; never fail silently.
- The bot's access token stays in its environment: never in a URL, a log line
  or the room.

Next: [contract reference](contract-reference.md) ·
[publish a stream](getting-started-ingest.md) ·
[all plugin docs for AI assistants](llms.txt)
