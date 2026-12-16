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

Ask for the lowest level that works. Never ask for 100. A MatrixMedia
server can pin its own event types at level 100 where its bot has the power
to (setting `matrix.pin_event_power_levels`), but that is off by default, so
in most rooms moderators can send them too: check the sender (step 5).

## 4. Pick your own command prefix

`!mm` belongs to MatrixMedia's own bot (by default `@mmbot` on the
MatrixMedia server's homeserver, which need not be your bot's). Your bot must
use its own prefix, for example `!live` or `!quiz`, must not answer `!mm`
commands, and should post `m.notice` messages (other bots ignore notices,
which prevents bot loops).

## 5. Read the stream marker

`dev.matrixmedia.stream` is a state event with state key `""`, sent by the
MatrixMedia server's bot.

- `"status": "active"`: a broadcast is live; `stream_id`, `title`,
  `host_user_id` and `updated_at_ms` describe it.
- `"status": "ended"` (or `{}` from older servers): nothing is live.
- Accept the marker only from MatrixMedia's bot. If you know its user id,
  configure it (`MM_BOT_USER_ID` in the example below). Otherwise read it
  from `event_namespaces.bot_user_id` in the room's
  `dev.matrixmedia.room_config` state event, but only when that event's
  sender is a room admin: power level at least what changing
  `m.room.power_levels` needs (usually 100). MatrixMedia's bot has that
  level in rooms where it was added normally. Until you know a trusted bot
  id, announce nothing.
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
under the legacy name `com.matrixmedia.donation` only, so a bot that reads
donations accepts both names; see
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
export MM_BOT_USER_ID='@mmbot:example.org'   # optional: MatrixMedia's bot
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
  MM_BOT_USER_ID     optional: MatrixMedia's bot, e.g. @mmbot:example.org. If
                     unset, the bot named in the room marker, when a room
                     admin sent that marker.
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
POWER_LEVELS = "m.room.power_levels"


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
    mm_bot = os.environ.get("MM_BOT_USER_ID", "").strip()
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
    if mm_bot and not (mm_bot.startswith("@") and ":" in mm_bot):
        problems.append("MM_BOT_USER_ID must be a user ID like @mmbot:example.org")
    if problems:
        raise Fatal("; ".join(problems))
    return hs, token, room, prefix, mm_bot or None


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


def level(value, default):
    """A power level from m.room.power_levels; anything but an integer is the default."""
    return value if isinstance(value, int) and not isinstance(value, bool) else default


class Bot:
    def __init__(self, hs, token, room, prefix, mm_bot):
        self.hs, self.token, self.room, self.prefix = hs, token, room, prefix
        self.me = call(hs, token, "GET", "/_matrix/client/v3/account/whoami")["user_id"]
        # MatrixMedia's own bot writes the stream marker. Its user id comes from
        # MM_BOT_USER_ID or from a room marker sent by a room admin, and it need
        # not be on this bot's homeserver. Until one is known, trust nobody.
        self.mm_bot = mm_bot
        self.power = None   # content of m.room.power_levels
        self.marker = None  # (sender, bot_user_id) of dev.matrixmedia.room_config
        self.live = None  # the current active marker's content, or None
        self.warned_e2ee = False
        self.warned_untrusted = False

    def power_of(self, user):
        users = (self.power or {}).get("users")
        default = level((self.power or {}).get("users_default"), 0)
        return level(users.get(user), default) if isinstance(users, dict) else default

    def trusted(self):
        """The only sender whose stream marker counts, or None."""
        if self.mm_bot:
            return self.mm_bot
        if self.marker is None or self.power is None:
            return None
        sender, bot_id = self.marker
        # Moderators can send a room marker too unless the server pins its event
        # types, so believe one only from a room admin: at least the level that
        # changing the power levels needs.
        events = self.power.get("events")
        admin = level(events.get(POWER_LEVELS) if isinstance(events, dict) else None,
                      level(self.power.get("state_default"), 50))
        return bot_id if self.power_of(sender) >= admin else None

    def say(self, text):
        path = "/_matrix/client/v3/rooms/%s/send/m.room.message/%s" % (q(self.room), uuid.uuid4().hex)
        call(self.hs, self.token, "PUT", path, {"msgtype": "m.notice", "body": text})

    def on_event(self, ev, announce):
        etype, content = ev.get("type"), ev.get("content") or {}
        if etype == POWER_LEVELS and ev.get("state_key") == "":
            self.power = content
        elif etype == ROOM_CONFIG and ev.get("state_key") == "":
            ns = content.get("event_namespaces")
            bot_id = ns.get("bot_user_id") if isinstance(ns, dict) else None
            ok = isinstance(bot_id, str) and bot_id.startswith("@")
            self.marker = (ev.get("sender"), bot_id) if ok else None
        elif etype == STREAM and ev.get("state_key") == "":
            if ev.get("sender") != self.trusted():
                if not self.warned_untrusted:
                    self.warned_untrusted = True
                    print("ignoring a stream marker from %s: not a trusted MatrixMedia bot "
                          "(set MM_BOT_USER_ID, or have a room admin's room marker name it)"
                          % ev.get("sender"), file=sys.stderr)
                return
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
            # Learn who to trust first: power levels, then the room marker.
            order = {POWER_LEVELS: 0, ROOM_CONFIG: 1}
            events.sort(key=lambda ev: order.get(ev.get("type"), 2))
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
- Trust `dev.matrixmedia.stream` only from MatrixMedia's bot: the one you
  configured, or the one named in a `dev.matrixmedia.room_config` that a
  room admin sent. Never assume it is on your bot's homeserver.
- Ignore unknown fields; treat `{}` as ended.
- Lowest power level that works.
- Say so in encrypted rooms; never fail silently.
- The bot's access token stays in its environment: never in a URL, a log line
  or the room.

Next: [contract reference](contract-reference.md) ·
[publish a stream](getting-started-ingest.md) ·
[all plugin docs for AI assistants](llms.txt)
