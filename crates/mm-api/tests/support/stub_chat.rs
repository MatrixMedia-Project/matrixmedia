//! Channels, messages and files of the stub homeserver, for what a moderator takes away.
//!
//! It answers as Synapse 1.163.0 was measured to answer, and that is often not what it says:
//! locking ("quarantine") a file is `200 {}` also when there is no such file; deleting in the
//! author's name is "complete" also when nothing was deleted; an older Synapse does not know the
//! two times that limit this to one message and deletes them all.

use std::collections::{HashMap, HashSet};

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::Recorded;

pub const SERVER: &str = "hs";

#[derive(Clone)]
pub struct Message {
    pub id: String,
    pub room: String,
    pub author: String,
    pub sent_at: i64,
    pub kind: String,
    pub content: Value,
    pub deleted: bool,
}

#[derive(Clone)]
pub struct File {
    pub uploaded_by: Option<String>,
    pub name: String,
    pub media_type: String,
    pub size: i64,
    pub locked: bool,
    /// An admin has said that it must not be locked.
    pub protected: bool,
    /// Synapse locks and unlocks by this: all files with the same content at once.
    pub hash: String,
}

#[derive(Default)]
pub struct Room {
    pub version: String,
    /// The level of the bot there. `None`: it is not in the room.
    pub bot_level: Option<i64>,
    pub name: Option<String>,
    /// Who is in it, from this server and from others.
    pub here: Vec<String>,
    pub elsewhere: Vec<String>,
    pub addresses: Vec<String>,
    pub public: bool,
    /// Nobody of this server gets in.
    pub blocked: bool,
    /// What was written in it when it was made as a notice.
    pub notice: Option<String>,
}

/// A channel on its way out (`DELETE v2/rooms/{id}`).
struct Closing {
    room: String,
    done: Value,
    /// So often it says that it is not ready.
    looks_left: usize,
    /// It waits for its turn. Asked by the channel, Synapse does not name it then.
    waits: bool,
}

pub struct Chat {
    pub bot: String,
    pub synapse: String,
    pub rooms: HashMap<String, Room>,
    pub messages: Vec<Message>,
    /// By address. A file of another server is here only when somebody has loaded it.
    pub files: HashMap<String, File>,
    pub suspended: HashSet<String>,
    /// Deletions of these are answered as if they had worked, and they stay.
    pub stays: HashSet<String>,
    /// The author goes on: with each deletion the next one of these is sent.
    pub sent_meanwhile: Vec<Message>,
    /// Admin calls with this in their path fail.
    pub broken: Option<String>,
    /// Synapse before 1.140 cannot show a message as it was sent.
    pub knows_fetch_event: bool,
    /// Closing a channel takes so many looks.
    pub closing_takes: usize,
    /// These stay in a channel that is closed.
    pub stuck: HashSet<String>,
    /// Synapse does not begin to close a channel.
    pub refuses_to_close: bool,
    /// It has other channels to close first.
    pub closing_waits: bool,
    closings: Vec<Closing>,
}

type Answer = (StatusCode, Value);

fn not_found(error: &str) -> Answer {
    (StatusCode::NOT_FOUND, json!({ "errcode": "M_NOT_FOUND", "error": error }))
}

fn forbidden(error: &str) -> Answer {
    (StatusCode::FORBIDDEN, json!({ "errcode": "M_FORBIDDEN", "error": error }))
}

impl Chat {
    pub fn new(bot: &str) -> Self {
        Self {
            bot: bot.into(),
            synapse: "1.163.0".into(),
            rooms: HashMap::new(),
            messages: Vec::new(),
            files: HashMap::new(),
            suspended: HashSet::new(),
            stays: HashSet::new(),
            sent_meanwhile: Vec::new(),
            broken: None,
            knows_fetch_event: true,
            closing_takes: 0,
            stuck: HashSet::new(),
            refuses_to_close: false,
            closing_waits: false,
            closings: Vec::new(),
        }
    }

    pub fn is_deleted(&self, id: &str) -> bool {
        self.messages.iter().find(|m| m.id == id).expect("a message of this chat").deleted
    }

    pub fn is_locked(&self, uri: &str) -> bool {
        self.files.get(uri).is_some_and(|f| f.locked)
    }

    fn has_old_rules(&self, room: &str) -> bool {
        self.rooms[room].version.parse::<u32>().is_ok_and(|v| v <= 10)
    }

    /// The answer, when this is about a channel, a message or a file of this chat.
    pub fn answer(&mut self, rec: &Recorded) -> Option<Answer> {
        let (method, path) = (rec.method.as_str(), rec.path.as_str());
        if let Some(rest) = path.strip_prefix("/_synapse/admin/") {
            if self.broken.as_deref().is_some_and(|b| rest.contains(b)) {
                let error = json!({ "errcode": "M_UNKNOWN", "error": "Internal server error" });
                return Some((StatusCode::INTERNAL_SERVER_ERROR, error));
            }
            return self.admin(method, rest, rec);
        }
        if let Some(address) = path.strip_prefix("/_matrix/client/v3/directory/room/").filter(|_| method == "DELETE") {
            let room = self.rooms.values_mut().find(|r| r.addresses.iter().any(|a| a == address));
            return Some(match room {
                Some(room) => {
                    room.addresses.retain(|a| a != address);
                    (StatusCode::OK, json!({}))
                }
                None => not_found("Room alias not found"),
            });
        }
        let (room, rest) = path.strip_prefix("/_matrix/client/v3/rooms/")?.split_once('/')?;
        if (method, rest) == ("GET", "aliases") {
            return Some((StatusCode::OK, json!({ "aliases": self.rooms.get(room)?.addresses })));
        }
        let bot_level = self.rooms.get(room)?.bot_level;
        if rec.as_user().as_deref() != Some(self.bot.as_str()) {
            return None;
        }
        let Some(level) = bot_level else {
            return Some(forbidden(&format!("User {} not in room {room}", self.bot)));
        };
        if let Some(rest) = rest.strip_prefix("redact/") {
            let id = rest.split('/').next()?.to_owned();
            if level < 50 {
                return Some(forbidden("You don't have permission to redact events"));
            }
            self.delete(&id);
            return Some((StatusCode::OK, json!({ "event_id": "$redaction" })));
        }
        match rest.strip_prefix("state/")? {
            state if state == format!("m.room.member/{}", self.bot) => {
                Some((StatusCode::OK, json!({ "membership": "join" })))
            }
            "m.room.join_rules/" if method == "PUT" => {
                self.rooms.get_mut(room)?.public = rec.body["join_rule"] == "public";
                Some((StatusCode::OK, json!({ "event_id": "$rules" })))
            }
            "m.room.power_levels/" => {
                Some((StatusCode::OK, json!({ "users": { self.bot.as_str(): level } })))
            }
            _ => None,
        }
    }

    fn delete(&mut self, id: &str) {
        if !self.stays.contains(id)
            && let Some(message) = self.messages.iter_mut().find(|m| m.id == id)
        {
            message.deleted = true;
        }
        if !self.sent_meanwhile.is_empty() {
            self.messages.push(self.sent_meanwhile.remove(0));
        }
    }

    fn admin(&mut self, method: &str, path: &str, rec: &Recorded) -> Option<Answer> {
        let asked = |name: &str| {
            let value = rec.query.split('&').find_map(|kv| kv.strip_prefix(&format!("{name}=")));
            value.map(|v| urlencoding::decode(v).unwrap().into_owned())
        };
        let parts: Vec<&str> = path.split_once('/')?.1.split('/').collect();
        let uri = |server: &str, id: &str| format!("mxc://{server}/{id}");
        Some(match (method, parts.as_slice()) {
            ("GET", ["server_version"]) => (StatusCode::OK, json!({ "server_version": self.synapse })),
            ("GET", ["rooms", room, "context", id]) => self.context(room, id),
            ("GET", ["rooms", room, "messages"]) => {
                // Without a place it begins with the newest.
                let from = asked("from").map_or(self.messages.len(), |f| f.parse().unwrap());
                let limit = asked("limit").unwrap().parse().unwrap();
                let wanted = asked("filter").map(|f| serde_json::from_str(&f).unwrap());
                self.page(room, asked("dir").unwrap() == "b", from, limit, wanted.as_ref())
            }
            ("GET", ["rooms", "delete_status", id]) => self.look_at_closing(id),
            ("GET", ["rooms", room, "delete_status"]) => {
                let of_it = self.closings.iter().enumerate().filter(|(_, c)| c.room == *room && !c.waits);
                let results: Vec<Value> = of_it.map(|(n, c)| status_of(n, c)).collect();
                if results.is_empty() {
                    return Some(not_found("No delete task for room_id found"));
                }
                (StatusCode::OK, json!({ "results": results }))
            }
            ("GET", ["rooms", room, "block"]) => {
                let blocked = self.rooms.get(*room).is_some_and(|r| r.blocked);
                (StatusCode::OK, json!({ "block": blocked }))
            }
            ("PUT", ["rooms", room, "block"]) => {
                if let Some(room) = self.rooms.get_mut(*room) {
                    room.blocked = rec.body["block"] == true;
                }
                (StatusCode::OK, rec.body.clone())
            }
            ("DELETE", ["rooms", _]) if self.refuses_to_close => {
                (StatusCode::BAD_REQUEST, json!({ "errcode": "M_UNKNOWN", "error": "Not now" }))
            }
            ("DELETE", ["rooms", room]) => self.close(room, &rec.body),
            ("GET", ["rooms", room, "members"]) => match self.rooms.get(*room) {
                Some(found) => {
                    let all = [found.here.as_slice(), found.elsewhere.as_slice()].concat();
                    (StatusCode::OK, json!({ "total": all.len(), "members": all }))
                }
                None => not_found("Room not found"),
            },
            ("GET", ["rooms", room]) => match self.rooms.get(*room) {
                Some(found) => (
                    StatusCode::OK,
                    json!({
                        "room_id": room, "version": found.version, "name": found.name, "topic": null,
                        "creator": found.here.first(), "encryption": null,
                        // Statistics. They come late, or never.
                        "joined_members": 0, "joined_local_members": 0,
                        "join_rules": if found.public { "public" } else { "invite" },
                    }),
                ),
                None => not_found("Room not found"),
            },
            // As it was sent, also after it was deleted, and without a word about that.
            ("GET", ["fetch_event", _]) if !self.knows_fetch_event => (
                StatusCode::NOT_FOUND,
                json!({ "errcode": "M_UNRECOGNIZED", "error": "Unrecognized request" }),
            ),
            ("GET", ["fetch_event", id]) => match self.messages.iter().find(|m| m.id == *id) {
                Some(m) => (StatusCode::OK, json!({ "event": whole(m) })),
                None => not_found("Event not found"),
            },
            ("GET", ["users", who]) => {
                (StatusCode::OK, json!({ "name": who, "suspended": self.suspended.contains(*who) }))
            }
            ("POST", ["media", "quarantine", server, id]) => {
                self.lock(&uri(server, id), true);
                (StatusCode::OK, json!({}))
            }
            ("POST", ["media", "unquarantine", server, id]) => {
                self.lock(&uri(server, id), false);
                (StatusCode::OK, json!({}))
            }
            ("GET", ["media", server, id]) => match self.files.get(&uri(server, id)) {
                Some(f) => (
                    StatusCode::OK,
                    json!({ "media_info": {
                        "media_origin": server, "media_id": id, "user_id": f.uploaded_by,
                        "media_type": f.media_type, "media_length": f.size, "upload_name": f.name,
                        "quarantined_by": f.locked.then_some("@mm-core:hs"),
                        "safe_from_quarantine": i32::from(f.protected), "sha256": f.hash,
                    }}),
                ),
                None => not_found("Unknown media"),
            },
            ("GET", ["users", who, "media"]) => {
                let theirs = self.files.values().filter(|f| f.uploaded_by.as_deref() == Some(*who));
                let media: Vec<Value> = theirs
                    .map(|f| {
                        json!({ "quarantined_by": f.locked.then_some("@mm-core:hs"),
                                "safe_from_quarantine": f.protected })
                    })
                    .collect();
                // Two at a time.
                let from: usize = asked("from").unwrap().parse().unwrap();
                let mut page = json!({ "total": media.len() });
                if from + 2 < media.len() {
                    page["next_token"] = json!(from + 2);
                }
                page["media"] = media.into_iter().skip(from).take(2).collect();
                (StatusCode::OK, page)
            }
            ("POST", ["user", who, "media", "quarantine"]) => {
                let theirs = self
                    .files
                    .values_mut()
                    .filter(|f| f.uploaded_by.as_deref() == Some(*who) && !f.protected && !f.locked);
                let locked = theirs.map(|f| f.locked = true).count();
                (StatusCode::OK, json!({ "num_quarantined": locked }))
            }
            ("POST", ["user", who, "redact"]) => self.delete_as_author(who, &rec.body),
            ("GET", ["user", "redact_status", id]) => {
                let failed = if id.starts_with("failed") { json!({ "$x": "'redacts'" }) } else { json!({}) };
                (StatusCode::OK, json!({ "status": "complete", "failed_redactions": failed }))
            }
            _ => return None,
        })
    }

    fn lock(&mut self, uri: &str, locked: bool) {
        let Some(hash) = self.files.get(uri).filter(|f| !(locked && f.protected)).map(|f| f.hash.clone())
        else {
            return;
        };
        for file in self.files.values_mut().filter(|f| f.hash == hash && !(locked && f.protected)) {
            file.locked = locked;
        }
    }

    fn context(&self, room: &str, id: &str) -> Answer {
        let Some(at) = self.messages.iter().position(|m| m.id == id && m.room == room) else {
            return not_found("No row found (events)");
        };
        let message = &self.messages[at];
        let mut event = now(message);
        // Only the newest edit is named, and none of a deleted message.
        if let Some(edit) = self.messages.iter().rev().find(|m| {
            !m.deleted
                && !message.deleted
                && m.author == message.author
                && m.content["m.relates_to"] == json!({ "rel_type": "m.replace", "event_id": id })
        }) {
            event["unsigned"] = json!({ "m.relations": { "m.replace": whole(edit) } });
        }
        // The places before and after it, from which the others are read.
        let (start, end) = (at.to_string(), (at + 1).to_string());
        let answer = json!({
            "event": event, "events_before": [], "events_after": [], "start": start, "end": end,
        });
        (StatusCode::OK, answer)
    }

    /// Two at a time, whatever was asked for, and after the last one an empty page.
    fn page(&self, room: &str, back: bool, from: usize, limit: usize, wanted: Option<&Value>) -> Answer {
        assert!(limit > 0);
        let is_in = |list: &str, what: &str| {
            wanted.is_none_or(|w| w[list].as_array().unwrap().iter().any(|v| v == what))
        };
        let all = self.messages.iter().enumerate();
        let others: Box<dyn Iterator<Item = (usize, &Message)>> =
            if back { Box::new(all.take(from).rev()) } else { Box::new(all.skip(from)) };
        let chunk: Vec<(usize, Value)> = others
            .filter(|(_, m)| m.room == room && is_in("senders", &m.author) && is_in("types", &m.kind))
            .take(2)
            .map(|(at, m)| (at, now(m)))
            .collect();
        let mut page = json!({ "start": from.to_string() });
        if let Some((last, _)) = chunk.last() {
            page["end"] = json!((if back { *last } else { last + 1 }).to_string());
        }
        page["chunk"] = chunk.into_iter().map(|(_, m)| m).collect();
        (StatusCode::OK, page)
    }

    /// Takes everybody of this server out. Synapse says "complete" also of a channel that it does not
    /// know, and it names a suspended member as one who could not be taken out, although they are.
    fn close(&mut self, room: &str, order: &Value) -> Answer {
        assert_eq!((&order["block"], &order["purge"]), (&json!(true), &json!(false)), "nothing is deleted");
        let id = self.closings.len();
        let mut done = json!({ "kicked_users": [], "failed_to_kick_users": [], "local_aliases": [], "new_room_id": null });
        if let Some(found) = self.rooms.get_mut(room) {
            found.blocked = true;
            found.name = None;
            let (stay, go): (Vec<String>, Vec<String>) =
                std::mem::take(&mut found.here).into_iter().partition(|who| self.stuck.contains(who));
            let (not_moved, moved): (Vec<String>, Vec<String>) =
                go.into_iter().partition(|who| self.suspended.contains(who));
            found.here = stay.clone();
            let addresses = std::mem::take(&mut found.addresses);
            let notice = format!("!notice-{id}-{}", room.trim_start_matches('!'));
            done = json!({
                "kicked_users": moved, "failed_to_kick_users": ([stay, not_moved].concat()),
                "local_aliases": addresses, "new_room_id": notice,
            });
            let new = Room {
                version: "12".into(),
                bot_level: Some(100),
                name: order["room_name"].as_str().map(str::to_owned),
                here: moved,
                addresses,
                public: true,
                notice: order["message"].as_str().map(str::to_owned),
                ..Room::default()
            };
            assert_eq!(order["new_room_user_id"], json!(self.bot));
            self.rooms.insert(notice, new);
        }
        self.closings.push(Closing { room: room.into(), done, looks_left: self.closing_takes, waits: self.closing_waits });
        (StatusCode::OK, json!({ "delete_id": id.to_string() }))
    }

    fn look_at_closing(&mut self, id: &str) -> Answer {
        let Some((n, closing)) = id.parse().ok().and_then(|n: usize| Some((n, self.closings.get_mut(n)?))) else {
            return not_found("delete id not found");
        };
        let status = status_of(n, closing);
        closing.looks_left = closing.looks_left.saturating_sub(1);
        closing.waits = false;
        (StatusCode::OK, status)
    }

    fn delete_as_author(&mut self, who: &str, body: &Value) -> Answer {
        let minor: u32 = self.synapse.split('.').nth(1).unwrap().parse().unwrap();
        // `if before_ts:` in Synapse: 0 is no limit.
        let time = |name: &str| body[name].as_i64().filter(|t| *t != 0 && minor >= 157);
        let (after, before) = (time("after_ts"), time("before_ts"));
        let rooms: Vec<&str> = body["rooms"].as_array().unwrap().iter().map(|r| r.as_str().unwrap()).collect();
        let far = !who.ends_with(&format!(":{SERVER}"));
        let mut failed = far;
        let theirs: Vec<(String, String)> = self
            .messages
            .iter()
            .filter(|m| m.author == who && rooms.contains(&m.room.as_str()) && !far)
            .filter(|m| matches!(m.kind.as_str(), "m.room.message" | "m.room.encrypted"))
            .filter(|m| after.is_none_or(|t| m.sent_at >= t) && before.is_none_or(|t| m.sent_at <= t))
            .map(|m| (m.id.clone(), m.room.clone()))
            .collect();
        for (id, room) in theirs {
            if self.suspended.contains(who) && self.has_old_rules(&room) {
                failed = true;
            } else {
                self.delete(&id);
            }
        }
        let id = if failed { "failed-1" } else { "fine-1" };
        (StatusCode::OK, json!({ "redact_id": id }))
    }
}

fn whole(m: &Message) -> Value {
    json!({
        "event_id": m.id, "room_id": m.room, "sender": m.author, "origin_server_ts": m.sent_at,
        "type": m.kind, "content": m.content,
    })
}

fn status_of(id: usize, closing: &Closing) -> Value {
    json!({
        "delete_id": id.to_string(), "room_id": closing.room, "shutdown_room": closing.done,
        "status": match closing {
            Closing { waits: true, .. } => "scheduled",
            Closing { looks_left: 0, .. } => "complete",
            _ => "active",
        },
    })
}

/// As it stands now: of a deleted message nothing is left.
fn now(m: &Message) -> Value {
    let mut event = whole(m);
    if m.deleted {
        event["content"] = json!({});
        event["redacted_because"] = json!({ "type": "m.room.redaction" });
    }
    event
}
