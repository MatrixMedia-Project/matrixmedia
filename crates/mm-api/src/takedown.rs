//! Taking reported content of Matrix away: a message with its edits and files, or all files of a
//! person. The actions themselves, and who may use them, are in [`crate::moderation`].
//!
//! - **Files are locked, never deleted** (Synapse: "quarantine"). Nobody can load them from this
//!   server any more, nor the same file uploaded again; they are still there for the authorities,
//!   and they can be unlocked. Another server keeps what it has loaded before.
//! - **A message is deleted for everybody**, on other servers too. The bot does it where it has the
//!   right. Elsewhere Synapse does it in the author's name, which it can only for its own people.
//! - **Synapse's yes is not taken for the fact.** It says `200` to locking a file it does not have,
//!   and "complete" to deleting a poll, which it leaves. So everything is read back.
//! - **The author may be working against it**, with an edit that stays when the message is deleted,
//!   with words that only some apps show, or with the address of somebody else's file.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::time::Duration;

use futures::StreamExt as _;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

use mm_core::error::{ErrorCode, MMError};
use mm_core::http::SendTimed as _;
use mm_db::moderation_db::{self, ModerationReport};

use crate::state::SharedState;

/// Everybody in the channel can read why a message was deleted.
const REASON: &str = "Removed by the operators";
/// Where edits are looked for: so many pages of what the author has sent since, and so many
/// messages that they have deleted.
const PAGES: usize = 10;
const PAGE: usize = 1000;
const DELETED_LOOKED_UP: usize = 1000;
/// An author who goes on changing the message while it is deleted is followed so often.
const ROUNDS: usize = 3;
/// So many calls go to Synapse at the same time.
const AT_ONCE: usize = 8;
/// What the page looks up and shows of a message with very many files or edits.
const FILES_LOOKED_UP: usize = 2000;
const FILES_SHOWN: usize = 30;
const VERSIONS_SHOWN: usize = 50;
/// So long Synapse may take to delete a message in its author's name.
const DELETED_WITHIN: Duration = Duration::from_secs(10);
/// Before this version Synapse does not know the two times that limit a deletion in the author's
/// name to one message. It ignores them, and up to 1000 messages of the author go.
const DELETES_ONE_SINCE: (u32, u32) = (1, 157);

/// What an action did, for the list of actions and for the moderator.
#[derive(Default)]
pub(crate) struct Outcome {
    pub metadata: Value,
    /// What is left to do.
    pub unfinished: Vec<String>,
    /// What the moderator should know although nothing is left to do.
    pub note: Option<String>,
}

impl Outcome {
    pub(crate) fn tell(&mut self, what: impl Into<String>) {
        let what = what.into();
        self.note = Some(self.note.take().map_or(what.clone(), |before| format!("{before} {what}")));
    }

    pub(crate) fn left(&mut self, what: impl Into<String>) {
        self.unfinished.push(what.into());
    }
}

pub(crate) fn refused(why: impl Into<String>) -> MMError {
    MMError::api(ErrorCode::InvalidRequest, why.into())
}

// ---- Synapse's admin calls ---------------------------------------------------

/// One call, `path` below `/_synapse/admin`. `None`: there is no such thing. A call that this
/// Synapse does not know is an error, and not a thing that is not there.
pub(crate) async fn ask(
    state: &SharedState,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> Result<Option<Value>, MMError> {
    let config = state.config();
    if config.matrix.synapse_admin_token.is_empty() {
        return Err(MMError::api(ErrorCode::Internal, "MM_SYNAPSE_ADMIN_TOKEN not configured"));
    }
    let base = config.matrix.homeserver_url.trim_end_matches('/');
    let mut request = mm_core::http::shared()
        .request(method, format!("{base}/_synapse/admin/{path}"))
        .bearer_auth(&config.matrix.synapse_admin_token);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let silent = |e: reqwest::Error| MMError::Homeserver(format!("the Matrix server does not answer: {e}"));
    let answer = request.send_timed(mm_core::http::DEP_SYNAPSE).await.map_err(silent)?;
    let status = answer.status();
    let body: Value = answer.json().await.unwrap_or_default();
    if status == StatusCode::NOT_FOUND {
        if body["errcode"] == "M_UNRECOGNIZED" {
            let why = "the Matrix server does not know this call: it is too old, or the call does not reach it";
            return Err(MMError::api(ErrorCode::FeatureDisabled, why));
        }
        return Ok(None);
    }
    if !status.is_success() {
        let why = body["error"].as_str().unwrap_or("no reason given");
        return Err(MMError::Homeserver(format!("the Matrix server refused ({status}): {why}")));
    }
    Ok(Some(body))
}

pub(crate) async fn get(state: &SharedState, path: &str) -> Result<Option<Value>, MMError> {
    ask(state, Method::GET, path, None).await
}

// ---- A message ----------------------------------------------------------------

/// A message as it was sent, or an edit of it.
struct Version {
    id: String,
    sent_at: i64,
    deleted: bool,
    /// As it was sent. Synapse keeps that for 7 days after the message was deleted, if it was not
    /// told otherwise (`redaction_retention_period`).
    whole: Value,
}

/// A message with everything that was made of it later.
struct Message {
    room: String,
    author: String,
    kind: String,
    /// The message itself, then its edits.
    versions: Vec<Version>,
    /// Edits may be missing: there was too much to look through, or Synapse did not answer.
    maybe_more: bool,
}

impl Message {
    fn is_deleted(&self) -> bool {
        self.versions[0].deleted
    }
}

fn is_deleted(event: &Value) -> bool {
    [&event["redacted_because"], &event["unsigned"]["redacted_because"]].iter().any(|b| !b.is_null())
}

fn is_edit_of(event: &Value, id: &str) -> bool {
    let relation = &event["content"]["m.relates_to"];
    relation["rel_type"] == "m.replace" && relation["event_id"] == id
}

/// `event` as it was sent, also when it is deleted. Of that Synapse may know nothing any more: then
/// it has no content.
async fn as_sent(state: &SharedState, id: &str, event: Value) -> Result<Value, MMError> {
    match get(state, &format!("v1/fetch_event/{}", urlencoding::encode(id))).await {
        Ok(Some(mut answer)) => Ok(answer["event"].take()),
        // What is not deleted is complete already, and a Synapse before 1.140 does not have the call.
        Err(e) if is_deleted(&event) && !matches!(e, MMError::Api { code: ErrorCode::FeatureDisabled, .. }) => {
            Err(e)
        }
        Ok(None) | Err(_) => Ok(event),
    }
}

/// The message `id` with its edits, without those that are `known` already.
async fn read(
    state: &SharedState,
    room: &str,
    id: &str,
    known: &HashSet<String>,
) -> Result<Option<Message>, MMError> {
    let (at, of) = (urlencoding::encode(room), urlencoding::encode(id));
    let Some(mut now) = get(state, &format!("v1/rooms/{at}/context/{of}?limit=0")).await? else {
        return Ok(None);
    };
    let event = now["event"].take();
    let deleted = is_deleted(&event);
    let newest_edit = event["unsigned"]["m.relations"]["m.replace"].clone();
    let whole = as_sent(state, id, event).await?;
    let mut message = Message {
        room: room.into(),
        author: whole["sender"].as_str().unwrap_or_default().into(),
        kind: whole["type"].as_str().unwrap_or_default().into(),
        versions: vec![version(id, deleted, whole)],
        maybe_more: false,
    };
    let (mut edits, all) = match edits(state, &message, id, &now, known).await {
        Ok(found) => found,
        Err(e) => {
            tracing::warn!(error = %e, "moderation: the edits of a message were not found");
            (Vec::new(), false)
        }
    };
    // The one that people see now is never missing, unless the message is deleted.
    if let Some(newest) = newest_edit["event_id"].as_str()
        && !known.contains(newest)
        && edits.iter().all(|v| v.id != newest)
    {
        edits.push(version(newest, false, newest_edit.clone()));
    }
    message.versions.extend(edits);
    message.maybe_more = !all;
    Ok(Some(message))
}

fn version(id: &str, deleted: bool, whole: Value) -> Version {
    Version { id: id.into(), sent_at: whole["origin_server_ts"].as_i64().unwrap_or_default(), deleted, whole }
}

/// The edits of the message `id`, and whether these are all. Synapse names only the newest one,
/// and none when the message itself is deleted. So they are looked for in what the author has sent
/// since, and a little before: another server can say that an edit is older than its message.
async fn edits(
    state: &SharedState,
    message: &Message,
    id: &str,
    context: &Value,
    known: &HashSet<String>,
) -> Result<(Vec<Version>, bool), MMError> {
    let wanted = json!({
        "senders": [message.author],
        "types": ["m.room.message", "m.room.encrypted", message.kind],
    })
    .to_string();
    let (room, wanted) = (urlencoding::encode(&message.room), urlencoding::encode(&wanted));
    let (mut found, mut deleted, mut all) = (Vec::new(), Vec::new(), true);
    for (direction, start, pages) in [("f", &context["end"], PAGES), ("b", &context["start"], 1)] {
        let mut from = start.as_str().map(str::to_owned);
        for _ in 0..pages {
            let Some(at) = from.take() else { break };
            let path = format!(
                "v1/rooms/{room}/messages?dir={direction}&limit={PAGE}&from={}&filter={wanted}",
                urlencoding::encode(&at)
            );
            let mut page = get(state, &path).await?.unwrap_or_default();
            for event in page["chunk"].as_array_mut().map(std::mem::take).unwrap_or_default() {
                let Some(edit) = event["event_id"].as_str().filter(|e| *e != id && !known.contains(*e))
                else {
                    continue;
                };
                let edit = edit.to_owned();
                if is_deleted(&event) {
                    deleted.push((edit, event));
                } else if is_edit_of(&event, id) {
                    found.push(version(&edit, false, event));
                }
            }
            from = page["end"].as_str().filter(|end| *end != at).map(str::to_owned);
        }
        all &= direction == "b" || from.is_none();
    }
    // What is deleted does not say any more what it was.
    all &= deleted.len() <= DELETED_LOOKED_UP;
    let mut looked_up = futures::stream::iter(deleted.into_iter().take(DELETED_LOOKED_UP))
        .map(|(edit, event)| async move { (as_sent(state, &edit, event).await, edit) })
        .buffered(AT_ONCE);
    while let Some((whole, edit)) = looked_up.next().await {
        match whole {
            Ok(whole) if is_edit_of(&whole, id) => found.push(version(&edit, true, whole)),
            Ok(_) => {}
            Err(_) => all = false,
        }
    }
    found.sort_by_key(|v| v.sent_at);
    Ok((found, all))
}

/// The message a report is about. `None`: Synapse does not know it.
async fn reported(state: &SharedState, report: &ModerationReport) -> Result<Option<Message>, MMError> {
    let room = report.room_id.as_deref().filter(|_| report.target_type == "event");
    let room = room.ok_or_else(|| refused("This report is not about a message."))?;
    read(state, room, &report.target_id, &HashSet::new()).await
}

fn unknown_message() -> MMError {
    MMError::api(ErrorCode::NotFound, "The Matrix server does not know this message.")
}

// ---- What apps show of it --------------------------------------------------------

/// HTML writes a character also as `&#x2f;`.
fn decoded(html: &str) -> String {
    let mut pieces = html.split('&');
    let mut text = pieces.next().unwrap_or_default().to_owned();
    for piece in pieces {
        let start = piece.len() - piece.trim_start_matches('#').len();
        let (digits, base) = match piece.get(start..start + 1) {
            Some("x" | "X") if start == 1 => (start + 1, 16),
            _ => (start, 10),
        };
        // A number ends with its last digit, also without a `;`. A name is all letters and digits.
        let belongs = |c: char| if start == 1 { c.is_digit(base) } else { c.is_ascii_alphanumeric() };
        let end = piece[digits..].find(|c| !belongs(c)).map_or(piece.len(), |at| digits + at);
        let (name, rest) = piece.split_at(end);
        let number = (start == 1).then(|| u32::from_str_radix(&piece[digits..end], base).ok()).flatten();
        // The signs that can stand in an address have names, too. Most count only with a `;`.
        let named = match name {
            "amp" | "AMP" => "&",
            "lt" | "LT" => "<",
            "gt" | "GT" => ">",
            "quot" | "QUOT" => "\"",
            "nbsp" => " ",
            _ if !rest.starts_with(';') => "",
            "apos" => "'",
            "sol" => "/",
            "colon" => ":",
            "period" => ".",
            "lowbar" | "UnderBar" => "_",
            "plus" => "+",
            "equals" => "=",
            "percnt" => "%",
            "quest" => "?",
            "num" => "#",
            "bsol" => "\\",
            "lsqb" | "lbrack" => "[",
            "rsqb" | "rbrack" => "]",
            "Tab" => "\t",
            "NewLine" => "\n",
            "fjlig" => "fj",
            _ => "",
        };
        let character = number.and_then(char::from_u32).map(String::from);
        match character.or_else(|| (!named.is_empty()).then(|| named.to_owned())) {
            Some(c) => {
                text.push_str(&c);
                text.push_str(rest.strip_prefix(';').unwrap_or(rest));
            }
            None => {
                text.push('&');
                text.push_str(piece);
            }
        }
    }
    text
}

/// What the HTML of a message shows: its words, and the addresses of its pictures.
#[derive(Default)]
struct Html {
    text: String,
    pictures: Vec<String>,
    /// How many `<img>` were read, also without an address.
    images: usize,
}

/// Reads HTML as browsers do, as far as it takes to see what they show: where a tag, a value and a
/// comment end. Whoever wants to hide something writes it so that a simpler reader loses its way.
fn read_html(html: &str) -> Html {
    let mut shown = Html::default();
    // Of the same length, to look for end tags however they are written.
    let small = html.to_ascii_lowercase();
    let mut rest = html;
    while let Some(at) = rest.find('<') {
        shown.text.push_str(&decoded(&rest[..at]));
        rest = &rest[at + 1..];
        let is_name = |s: &str| s.starts_with(|c: char| c.is_ascii_alphabetic());
        if let Some(comment) = rest.strip_prefix("!--") {
            // `<!-->` and `<!--->` are whole comments, and `--!>` ends one, too.
            rest = comment.strip_prefix('>').or_else(|| comment.strip_prefix("->")).unwrap_or_else(|| {
                let end = |mark: &str| comment.find(mark).map(|at| at + mark.len());
                let first = [end("-->"), end("--!>")].into_iter().flatten().min();
                first.map_or("", |at| &comment[at..])
            });
        } else if is_name(rest) || rest.strip_prefix('/').is_some_and(is_name) {
            shown.text.push(' ');
            let name;
            (name, rest) = read_tag(rest, &mut shown);
            // In these everything is text up to the end tag, also what looks like a comment.
            const TEXT_ONLY: [&str; 9] = [
                "style", "script", "textarea", "title", "xmp", "iframe", "noembed", "noframes", "noscript",
            ];
            if TEXT_ONLY.iter().any(|t| name.eq_ignore_ascii_case(t)) {
                let end = format!("</{}", name.to_ascii_lowercase());
                let at = small[html.len() - rest.len()..].find(&end).unwrap_or(rest.len());
                shown.text.push_str(&decoded(&rest[..at]));
                rest = &rest[at..];
            }
        } else if rest.starts_with(['!', '?', '/']) {
            rest = rest.find('>').map_or("", |at| &rest[at + 1..]);
        } else {
            shown.text.push('<');
        }
    }
    shown.text.push_str(&decoded(rest));
    shown.text = shown.text.split_whitespace().collect::<Vec<_>>().join(" ");
    shown
}

/// Reads a tag from its name on and returns the name and what follows the tag. A tag that does not
/// end is none.
fn read_tag<'a>(tag: &'a str, shown: &mut Html) -> (&'a str, &'a str) {
    let space = |c: char| c.is_ascii_whitespace();
    let until = |s: &'a str, end: &dyn Fn(char) -> bool| s.split_at(s.find(end).unwrap_or(s.len()));
    let (name, mut rest) = until(tag, &|c| space(c) || c == '/' && !tag.starts_with('/') || c == '>');
    let mut source = None;
    loop {
        rest = rest.trim_start_matches(|c| space(c) || c == '/');
        if let Some(after) = rest.strip_prefix('>') {
            if name.eq_ignore_ascii_case("img") {
                shown.images += 1;
                shown.pictures.extend(source);
            }
            return (name, after);
        }
        let Some(first) = rest.chars().next() else { return ("", "") };
        // The first character belongs to the name whatever it is, also `=` or a quote.
        let (_, after_first) = rest.split_at(first.len_utf8());
        let (tail, after) = until(after_first, &|c| space(c) || matches!(c, '/' | '>' | '='));
        let attribute = &rest[..first.len_utf8() + tail.len()];
        rest = after.trim_start_matches(space);
        let mut value = "";
        if let Some(after) = rest.strip_prefix('=') {
            let after = after.trim_start_matches(space);
            (value, rest) = match after.chars().next() {
                Some(quote @ ('"' | '\'')) => {
                    let (value, end) = until(&after[1..], &|c| c == quote);
                    (value, end.get(1..).unwrap_or_default())
                }
                _ => until(after, &|c| space(c) || c == '>'),
            };
        }
        // Of two the first one counts.
        if attribute.eq_ignore_ascii_case("src") && source.is_none() {
            source = Some(decoded(value).trim().to_owned());
        }
    }
}

/// The contents that apps show of a version: of an edit the new one, and the one for apps that do
/// not know edits. Outside of an edit no app shows `m.new_content`.
fn shown_contents<'a>(version: &'a Version, original: &str) -> Vec<&'a Value> {
    let content = &version.whole["content"];
    if is_edit_of(&version.whole, original) {
        vec![&content["m.new_content"], content]
    } else {
        vec![content]
    }
}

/// Everything that people may read in it. Apps differ: most show the formatted text and not the
/// plain one, so a harmless plain text does not hide the other.
fn words(version: &Version, original: &str) -> Vec<String> {
    let mut all: Vec<String> = Vec::new();
    for content in shown_contents(version, original) {
        let text = |v: &Value| {
            let extensible = [&v["org.matrix.msc1767.text"], &v["m.text"][0]["body"], &v["body"]];
            extensible.into_iter().find_map(Value::as_str).map(str::to_owned)
        };
        all.extend(content["body"].as_str().map(|b| b.strip_prefix("* ").unwrap_or(b).to_owned()));
        all.extend(content["formatted_body"].as_str().map(|html| read_html(html).text));
        // A post in the Feed.
        all.extend(content["text"].as_str().map(str::to_owned));
        for poll in ["m.poll", "m.poll.start", "org.matrix.msc3381.poll.start"] {
            let answers = content[poll]["answers"].as_array().into_iter().flatten();
            all.extend(std::iter::once(&content[poll]["question"]).chain(answers).filter_map(text));
        }
    }
    // The same words with other marks are the same.
    let mut seen = HashSet::new();
    all.retain(|t| {
        let letters: String = t.chars().filter(|c| c.is_alphanumeric()).collect();
        !t.trim().is_empty() && seen.insert(if letters.is_empty() { t.clone() } else { letters })
    });
    all
}

/// What stands before the address of a file in the link that apps make of it.
const DOWNLOAD: &str = "/_matrix/client/v1/media/download/";

/// The file that an address leads to, as `mxc://server/id`. Apps put it into a link as it is, so
/// `mxc://server/%69d?x=1` and `mxc://server/id/name.png` lead to the same one (measured). `None`:
/// it cannot be read.
fn file_at(address: &str) -> Option<String> {
    let rest = address.get("mxc://".len()..)?;
    let link = url::Url::parse(&format!("http://server{DOWNLOAD}{rest}")).ok()?;
    let mut steps = link.path().strip_prefix(DOWNLOAD)?.split('/').map(urlencoding::decode);
    let uri = format!("mxc://{}/{}", steps.next()?.ok()?, steps.next()?.ok()?);
    parts(&uri).is_some().then_some(uri)
}

/// Server and id of a Matrix file, `mxc://server/id`.
fn parts(uri: &str) -> Option<(&str, &str)> {
    let (server, id) = uri.strip_prefix("mxc://")?.split_once('/')?;
    let plain = |part: &str| {
        !part.is_empty()
            && part.chars().all(|c| c.is_ascii_alphanumeric() || "-_.:[]=~+".contains(c))
            // The URL parser takes these two out of an address.
            && part != "."
            && part != ".."
    };
    (plain(server) && plain(id)).then_some((server, id))
}

/// The files that apps show with a message.
#[derive(Default)]
struct Shown {
    files: BTreeSet<String>,
    /// Addresses that are meant for a Matrix file and cannot be read. Perhaps an app can.
    odd: BTreeSet<String>,
}

/// The files that apps show with a version. Not every address in it: whoever writes a message
/// could name somebody else's file where nobody sees it, and have it locked.
fn add_files_in(version: &Version, original: &str, shown: &mut Shown) {
    let kind = version.whole["type"].as_str().unwrap_or_default();
    let mut found: Vec<String> = Vec::new();
    let mut add = |uris: &[&Value]| found.extend(uris.iter().filter_map(|u| u.as_str()).map(str::to_owned));
    let of_file = |f: &Value, add: &mut dyn FnMut(&[&Value])| {
        let info = &f["info"];
        add(&[&f["url"], &f["file"]["url"], &info["thumbnail_url"], &info["thumbnail_file"]["url"]]);
    };
    let mut html = Vec::new();
    for content in shown_contents(version, original) {
        match (kind, content["msgtype"].as_str().unwrap_or_default()) {
            ("m.room.message", "m.image" | "m.video" | "m.audio" | "m.file") | ("m.sticker", _) => {
                of_file(content, &mut add);
            }
            ("m.room.message", "m.gallery" | "dm.filament.gallery") => {
                content["itemtypes"].as_array().into_iter().flatten().for_each(|f| of_file(f, &mut add));
            }
            ("m.room.avatar", _) => add(&[&content["url"]]),
            _ => {}
        }
        // A post or a card in the Feed.
        if kind.contains(".feed.") {
            add(&[&content["thumbnail"]["mxc"]]);
            content["media"].as_array().into_iter().flatten().for_each(|f| add(&[&f["mxc"]]));
        }
        if content["format"] == "org.matrix.custom.html"
            && let Some(mut text) = content["formatted_body"].as_str()
        {
            // An answer begins with what it answers. Apps do not show that part, and the pictures
            // in it are somebody else's.
            let is_answer = !version.whole["content"]["m.relates_to"]["m.in_reply_to"].is_null();
            if is_answer && let Some((quoted, answer)) = text.split_once("</mx-reply>")
                && quoted.starts_with("<mx-reply>")
            {
                text = answer;
            }
            let read = read_html(text);
            // What this reader makes nothing of, an app perhaps does: a picture that it has passed over,
            // and an address that is neither one of Matrix nor one of the web.
            let written = text.to_ascii_lowercase().matches("<img").count();
            let passed_over = (read.images..written).map(|n| format!("{} picture {n}", version.id));
            shown.odd.extend(passed_over);
            for address in read.pictures {
                let start = address.to_ascii_lowercase();
                if start.starts_with("mxc") {
                    html.push(address);
                } else if !["http:", "https:", "data:", "cid:"].iter().any(|web| start.starts_with(web)) {
                    shown.odd.insert(address);
                }
            }
        }
    }
    found.extend(html);
    for address in found {
        let address = address.trim();
        if address.get(..3).is_some_and(|start| start.eq_ignore_ascii_case("mxc")) {
            match file_at(address) {
                Some(uri) => shown.files.insert(uri),
                None => shown.odd.insert(address.to_owned()),
            };
        }
    }
}

fn files_of(message: &Message) -> Shown {
    let mut shown = Shown::default();
    message.versions.iter().for_each(|v| add_files_in(v, &message.versions[0].id, &mut shown));
    shown
}

// ---- Files ----------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileState {
    Open,
    Locked,
    /// An admin of the Matrix server has said that it must not be locked.
    Protected,
    /// Nobody here has loaded it yet (a file of another server), or it is gone (one of ours).
    NotHere,
    /// Synapse was not asked, or did not say.
    Unknown,
}

impl FileState {
    fn name(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Locked => "locked",
            Self::Protected => "protected",
            Self::NotHere => "not_here",
            Self::Unknown => "unknown",
        }
    }
}

/// SQLite gives 0 and 1 for no and yes.
fn yes(v: &Value) -> bool {
    v.as_bool().unwrap_or(v.as_i64().is_some_and(|n| n != 0))
}

fn state_of(info: &Value) -> FileState {
    if !info["quarantined_by"].is_null() {
        FileState::Locked
    } else if yes(&info["safe_from_quarantine"]) {
        FileState::Protected
    } else {
        FileState::Open
    }
}

/// What Synapse knows of a file.
async fn look_up(state: &SharedState, uri: &str) -> Result<(FileState, Value), MMError> {
    let Some((server, id)) = parts(uri) else { return Ok((FileState::NotHere, Value::Null)) };
    let path = format!("v1/media/{}/{}", urlencoding::encode(server), urlencoding::encode(id));
    let Some(mut answer) = get(state, &path).await? else {
        return Ok((FileState::NotHere, Value::Null));
    };
    let info = answer["media_info"].take();
    Ok((state_of(&info), info))
}

/// Locks or unlocks a file and looks what has become of it. Synapse does the same to every file
/// with the same content.
async fn set_locked(state: &SharedState, uri: &str, lock: bool) -> Result<FileState, MMError> {
    if let Some((server, id)) = parts(uri) {
        let (server, id) = (urlencoding::encode(server), urlencoding::encode(id));
        let how = if lock { "quarantine" } else { "unquarantine" };
        ask(state, Method::POST, &format!("v1/media/{how}/{server}/{id}"), Some(json!({}))).await?;
    }
    Ok(look_up(state, uri).await?.0)
}

/// What locking one file came to.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Locking {
    Done,
    /// It was locked before, by somebody or for something else.
    Before,
    Not(FileState),
    /// Synapse did not answer: it may be locked.
    Unclear(String),
}

async fn lock(state: &SharedState, uri: &str) -> (Locking, Option<String>) {
    let (before, info) = match look_up(state, uri).await {
        Ok(found) => found,
        Err(e) => return (Locking::Unclear(e.to_string()), None),
    };
    let hash = info["sha256"].as_str().map(str::to_owned);
    let became = match before {
        FileState::Locked => Locking::Before,
        FileState::NotHere => Locking::Not(FileState::NotHere),
        FileState::Open | FileState::Protected | FileState::Unknown => match set_locked(state, uri, true).await {
            Ok(FileState::Locked) => Locking::Done,
            Ok(other) => Locking::Not(other),
            Err(e) => Locking::Unclear(e.to_string()),
        },
    };
    (became, hash)
}

/// The files of a takedown, each with what became of it.
#[derive(Default)]
struct Files {
    all: BTreeMap<String, Locking>,
    /// The contents of the files, to know the same one elsewhere.
    hashes: BTreeSet<String>,
    odd: BTreeSet<String>,
}

impl Files {
    async fn lock(&mut self, state: &SharedState, shown: Shown) {
        self.odd.extend(shown.odd);
        let new = shown.files.into_iter().filter(|uri| !self.all.contains_key(uri)).collect::<Vec<_>>();
        let mut locking = futures::stream::iter(new)
            .map(|uri| async move {
                let (became, hash) = lock(state, &uri).await;
                (uri, became, hash)
            })
            .buffer_unordered(AT_ONCE);
        while let Some((uri, became, hash)) = locking.next().await {
            self.hashes.extend(hash);
            self.all.insert(uri, became);
        }
    }

    fn that(&self, is: impl Fn(&Locking) -> bool) -> Vec<&str> {
        self.all.iter().filter(|(_, l)| is(l)).map(|(uri, _)| uri.as_str()).collect()
    }

    fn not_here(&self) -> usize {
        self.that(|l| *l == Locking::Not(FileState::NotHere)).len()
    }

    /// Notes what became of each file and says what keeps some of them open.
    fn write_into(&self, outcome: &mut Outcome) {
        for (name, uris) in [
            ("files", self.that(|l| *l == Locking::Done)),
            ("files_locked_before", self.that(|l| *l == Locking::Before)),
            ("files_not_locked", self.that(|l| matches!(l, Locking::Not(_)))),
            ("files_unclear", self.that(|l| matches!(l, Locking::Unclear(_)))),
        ] {
            outcome.metadata[name] = json!(uris);
        }
        outcome.metadata["hashes"] = json!(self.hashes);
        if !self.odd.is_empty() {
            outcome.metadata["files_not_readable"] = json!(self.odd.len());
            outcome.left(format!(
                "{} of its files have an address that cannot be read, so they are not locked.",
                self.odd.len()
            ));
        }
        for (uri, became) in &self.all {
            match became {
                Locking::Done | Locking::Before | Locking::Not(FileState::NotHere) => {}
                Locking::Not(FileState::Protected) => outcome.left(format!(
                    "{uri} is not locked: an admin of the Matrix server has protected it from that."
                )),
                Locking::Not(_) => outcome.left(format!("{uri} is not locked.")),
                Locking::Unclear(why) => outcome.left(format!("{uri} may not be locked: {why}.")),
            }
        }
    }
}

// ---- Who can delete it --------------------------------------------------------------

enum Way {
    Bot,
    Author,
    Impossible(&'static str),
}

/// Versions of a channel's rules before 11: Synapse 1.163 fails there when it deletes in the name
/// of a suspended account.
fn has_old_rules(version: &str) -> bool {
    version.parse::<u32>().is_ok_and(|v| v < 11)
}

/// "1.163.0", "1.157.0rc1 (b=release)" → (1, 163), (1, 157).
fn version_of(text: &str) -> Option<(u32, u32)> {
    let mut numbers = text.split('.');
    Some((numbers.next()?.parse().ok()?, numbers.next()?.parse().ok()?))
}

async fn bot_may_delete(state: &SharedState, room: &str) -> bool {
    let bot = state.hs_client.bot_user_id();
    // Outside of the room Synapse refuses to tell.
    let member = state.hs_client.get_state_raw(room, "m.room.member", bot).await;
    if !member.is_ok_and(|m| m.is_some_and(|m| m["membership"] == "join")) {
        return false;
    }
    state.hs_client.get_room_power(room).await.is_ok_and(|power| power.can_redact(bot))
}

async fn way_to_delete(state: &SharedState, message: &Message) -> Result<Way, MMError> {
    if message.versions.iter().all(|v| v.deleted) {
        return Ok(Way::Impossible("The message is deleted already."));
    }
    if bot_may_delete(state, &message.room).await {
        return Ok(Way::Bot);
    }
    if crate::moderation::is_from_elsewhere(state, &message.author) {
        return Ok(Way::Impossible(
            "The author's account is on another Matrix server, and MatrixMedia has no rights in this \
             channel. Only the team of the channel or the author's server can delete the message.",
        ));
    }
    if !matches!(message.kind.as_str(), "m.room.message" | "m.room.encrypted") {
        return Ok(Way::Impossible(
            "MatrixMedia has no rights in this channel, and there Synapse can delete only messages, no \
             polls, stickers and the like. The team of the channel can.",
        ));
    }
    if message.versions.iter().filter(|v| !v.deleted).all(|v| v.sent_at <= 0) {
        return Ok(Way::Impossible(
            "MatrixMedia has no rights in this channel, and the message has no time by which Synapse \
             could find it. The team of the channel can delete it.",
        ));
    }
    let about = get(state, "v1/server_version").await?.unwrap_or_default();
    let version = about["server_version"].as_str().and_then(version_of);
    if version.is_none_or(|v| v < DELETES_ONE_SINCE) {
        return Ok(Way::Impossible(
            "MatrixMedia has no rights in this channel, and there only Synapse 1.157 or newer can delete a \
             single message.",
        ));
    }
    let author = get(state, &format!("v2/users/{}", urlencoding::encode(&message.author))).await?;
    if author.is_some_and(|a| a["suspended"] == true) {
        let room = get(state, &format!("v1/rooms/{}", urlencoding::encode(&message.room))).await?;
        if room.is_some_and(|r| r["version"].as_str().is_some_and(has_old_rules)) {
            return Ok(Way::Impossible(
                "The author is suspended, and in an older channel without the MatrixMedia bot Synapse \
                 cannot delete the message then. Unsuspend the account, delete the message, and suspend it \
                 again.",
            ));
        }
    }
    Ok(Way::Author)
}

/// Deletes one version and looks whether it is gone.
async fn delete(state: &SharedState, way: &Way, message: &Message, version: &Version) -> Result<bool, MMError> {
    match way {
        Way::Bot => state.hs_client.redact_event(&message.room, &version.id, REASON).await?,
        Way::Author => delete_as_author(state, message, version).await?,
        Way::Impossible(why) => return Err(refused(*why)),
    }
    let (at, of) = (urlencoding::encode(&message.room), urlencoding::encode(&version.id));
    let now = get(state, &format!("v1/rooms/{at}/context/{of}?limit=0")).await?;
    Ok(now.is_none_or(|now| is_deleted(&now["event"])))
}

/// Synapse deletes what the author has sent in this channel in the millisecond of this message. It
/// also works when they are no longer in the channel, or their account is closed.
async fn delete_as_author(state: &SharedState, message: &Message, version: &Version) -> Result<(), MMError> {
    // For Synapse 0 is no time, and then everything they have written here would go.
    if version.sent_at <= 0 {
        return Err(refused("it has no time by which Synapse could find it"));
    }
    let path = format!("v1/user/{}/redact", urlencoding::encode(&message.author));
    let order = json!({
        "rooms": [message.room], "reason": REASON,
        "after_ts": version.sent_at, "before_ts": version.sent_at,
    });
    let order = ask(state, Method::POST, &path, Some(order)).await?.unwrap_or_default();
    let Some(id) = order["redact_id"].as_str() else {
        return Err(MMError::Homeserver("the Matrix server did not begin to delete".into()));
    };
    let path = format!("v1/user/redact_status/{}", urlencoding::encode(id));
    let until = tokio::time::Instant::now() + DELETED_WITHIN;
    loop {
        let status = get(state, &path).await?.unwrap_or_default();
        let is_over = matches!(status["status"].as_str(), Some("complete" | "failed") | None);
        if is_over || tokio::time::Instant::now() > until {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

// ---- The actions ----------------------------------------------------------------------

/// Locks the files of a reported message and deletes it with all its edits. With `keep` copies are
/// kept first. An `Err` means that nothing was done; what fails later is in the outcome.
pub(crate) async fn delete_message(
    state: &SharedState,
    report: &ModerationReport,
    keep: bool,
) -> Result<Outcome, MMError> {
    let room = report.room_id.as_deref().unwrap_or_default();
    let mut message = reported(state, report).await?.ok_or_else(unknown_message)?;
    let way = way_to_delete(state, &message).await?;
    if let Way::Impossible(why) = way {
        return Err(refused(why));
    }
    let mut copies = if keep { keep_copies(state, &message).await? } else { 0 };
    let mut outcome = about(&message, keep);
    outcome.metadata["by"] = json!(if matches!(way, Way::Bot) { "bot" } else { "author" });
    let (mut files, mut seen, mut deleted) = (Files::default(), HashSet::new(), 0);
    for round in 0..=ROUNDS {
        let new: Vec<&Version> =
            message.versions.iter().filter(|v| seen.insert(v.id.clone()) && !v.deleted).collect();
        if new.is_empty() && round > 0 {
            break;
        }
        if round == ROUNDS {
            outcome.left("It is still being changed while it is deleted.");
            break;
        }
        // First the files: when the message is forgotten, nothing names them any more.
        files.lock(state, files_of(&message)).await;
        // The message itself before its edits: without it no app shows them.
        for version in new {
            let what = if version.id == report.target_id { "The message" } else { "An edit of it" };
            match delete(state, &way, &message, version).await {
                Ok(true) => deleted += 1,
                Ok(false) => outcome.left(format!("{what} is still there.")),
                Err(e) => outcome.left(format!("{what} is still there: {e}.")),
            }
        }
        match read(state, room, &report.target_id, &seen).await {
            Ok(Some(now)) => message = now,
            Ok(None) => break,
            Err(e) => {
                outcome.left(format!("Whether it was changed meanwhile is not known: {e}."));
                break;
            }
        }
        if keep {
            match keep_copies(state, &message).await {
                Ok(more) => copies += more,
                Err(e) => {
                    outcome.left(format!("{e}."));
                    break;
                }
            }
        }
    }
    if message.maybe_more {
        outcome.left(MAYBE_MORE);
    }
    outcome.metadata["versions"] = json!(deleted);
    say_what_is_kept(&mut outcome, keep, copies);
    files.write_into(&mut outcome);
    if files.not_here() > 0 {
        outcome.tell(format!(
            "Not locked: {} of its files. Nobody here has loaded them from another server, or they are gone. \
             Without the message nobody finds them here.",
            files.not_here()
        ));
    }
    Ok(outcome)
}

const MAYBE_MORE: &str =
    "Not all messages of the author could be looked through: edits of it may still be there.";

/// Keeps what is not forgotten of a message, and returns how many versions that are.
async fn keep_copies(state: &SharedState, message: &Message) -> Result<usize, MMError> {
    let known = |v: &&Version| v.whole["content"].as_object().is_some_and(|content| !content.is_empty());
    let mut copies = 0;
    for v in message.versions.iter().filter(known) {
        moderation_db::keep_message(&state.db_pool, &v.id, &message.room, &message.author, &v.whole.to_string())
            .await
            .map_err(|e| MMError::Database(format!("no copy of the message could be kept: {e}")))?;
        copies += 1;
    }
    Ok(copies)
}

fn say_what_is_kept(outcome: &mut Outcome, keep: bool, copies: usize) {
    outcome.metadata["kept_copy"] = json!(copies > 0);
    if keep && copies == 0 {
        outcome.tell("No copy is kept: the Matrix server has forgotten what was in the message.");
    }
}

/// What the list of actions says of a message. Never its words.
fn about(message: &Message, child_safety: bool) -> Outcome {
    Outcome {
        metadata: json!({
            "room_id": message.room, "author": message.author, "sent_at": message.versions[0].sent_at,
            "child_safety": child_safety,
        }),
        ..Outcome::default()
    }
}

/// Locks the files of a message that stays or is deleted already, with those of its edits. With
/// `keep` copies are kept: also what its author has deleted is soon forgotten.
pub(crate) async fn lock_files(
    state: &SharedState,
    report: &ModerationReport,
    keep: bool,
) -> Result<Outcome, MMError> {
    let message = reported(state, report).await?.ok_or_else(unknown_message)?;
    let shown = files_of(&message);
    if shown.files.is_empty() && shown.odd.is_empty() {
        return Err(refused("The Matrix server knows no files of this message."));
    }
    let copies = if keep { keep_copies(state, &message).await? } else { 0 };
    let (mut outcome, mut files) = (about(&message, keep), Files::default());
    say_what_is_kept(&mut outcome, keep, copies);
    files.lock(state, shown).await;
    files.write_into(&mut outcome);
    if message.maybe_more {
        outcome.left(MAYBE_MORE);
    }
    if files.not_here() > 0 && !message.is_deleted() {
        outcome.left(format!(
            "{} of its files cannot be locked: nobody here has loaded them from another server yet.",
            files.not_here()
        ));
    }
    Ok(outcome)
}

/// The files that the list of actions names for this message: what it has locked, or may have. Synapse
/// forgets them together with the message.
async fn locked_here(state: &SharedState, message: &str) -> Result<BTreeSet<String>, MMError> {
    let actions = moderation_db::list_actions_for_target(&state.db_pool, "event", message, 500)
        .await
        .map_err(|e| MMError::Database(e.to_string()))?;
    let named = actions.iter().flat_map(|a| {
        let of = |name: &str| a.metadata[name].as_array().into_iter().flatten();
        of("files").chain(of("files_unclear"))
    });
    Ok(named.filter_map(Value::as_str).map(str::to_owned).collect())
}

/// Takes the lock off the files that were locked because of this message. What is deleted stays
/// deleted. Synapse unlocks the same file everywhere, so one stays locked when it is also part of
/// another message about the safety of a child, or when all files of its owner or of a channel were locked.
pub(crate) async fn unlock_files(state: &SharedState, report: &ModerationReport) -> Result<Outcome, MMError> {
    let files = locked_here(state, &report.target_id).await?;
    if files.is_empty() {
        return Err(refused("No files were locked because of this message."));
    }
    let (mut outcome, mut unlocked, mut stay) = (Outcome::default(), Vec::new(), 0);
    for uri in files {
        let became = async {
            let (_, info) = look_up(state, &uri).await?;
            let (hash, owner) = (info["sha256"].as_str(), info["user_id"].as_str());
            let elsewhere =
                moderation_db::must_stay_locked(&state.db_pool, &uri, hash, owner, &report.target_id).await;
            if elsewhere.map_err(|e| MMError::Database(e.to_string()))? {
                return Ok(None);
            }
            set_locked(state, &uri, false).await.map(Some)
        };
        match became.await {
            Ok(None) => stay += 1,
            Ok(Some(FileState::Locked)) => outcome.left(format!("{uri} is still locked.")),
            Ok(Some(_)) => unlocked.push(uri),
            Err(e) => outcome.left(format!("{uri} may still be locked: {e}.")),
        }
    }
    let why = "the same file is part of another message that was reported for the safety of a child, or all \
               files of its owner or of a channel were locked";
    if stay > 0 && unlocked.is_empty() && outcome.unfinished.is_empty() {
        return Err(refused(format!("They stay locked: {why}.")));
    }
    outcome.note = (stay > 0).then(|| format!("{stay} of its files stay locked: {why}."));
    outcome.metadata = json!({ "room_id": report.room_id, "files_unlocked": unlocked });
    Ok(outcome)
}

/// Locks everything an account of this server has ever uploaded, its own picture too. The only way
/// to a file in an encrypted chat: the server does not see which message it belongs to.
pub(crate) async fn lock_user_files(state: &SharedState, who: &str) -> Result<Outcome, MMError> {
    if crate::moderation::is_from_elsewhere(state, who) {
        return Err(refused(
            "This account belongs to another Matrix server, and its files are there. Lock the files of \
             each message instead.",
        ));
    }
    let mut outcome = Outcome { metadata: json!({}), ..Outcome::default() };
    let path = format!("v1/user/{}/media/quarantine", urlencoding::encode(who));
    if let Err(e) = ask(state, Method::POST, &path, Some(json!({}))).await {
        // It may have begun, so it is written down.
        outcome.left(format!("Not all files may be locked: {e}."));
    }
    match count_files(state, who).await {
        Ok((locked, open)) => {
            outcome.metadata = json!({ "files": locked, "files_not_locked": open });
            outcome.note = Some(format!("Files of this account that are locked: {locked}."));
            if open > 0 {
                outcome.left(format!(
                    "{open} of their files are not locked. An admin of the Matrix server may have protected them."
                ));
            }
        }
        Err(e) => outcome.left(format!("How many files are locked is not known: {e}.")),
    }
    Ok(outcome)
}

/// Where the messages of a channel are read: so many pages of them, the newest first.
const CHANNEL_PAGES: usize = 200;

/// Locks the files of all messages in a reported channel, and its own picture. Like those of one
/// message, only what apps show. And only what its sender has uploaded: no button undoes this, and
/// anybody can send the address of somebody else's picture. The server cannot read encrypted messages.
pub(crate) async fn lock_channel_files(state: &SharedState, room: &str) -> Result<Outcome, MMError> {
    let at = urlencoding::encode(room);
    if get(state, &format!("v1/rooms/{at}")).await?.is_none() {
        return Err(MMError::api(ErrorCode::NotFound, "The Matrix server does not know this channel."));
    }
    let mut outcome = Outcome { metadata: json!({}), ..Outcome::default() };
    let (mut files, mut read, mut encrypted, mut forgotten) = (Files::default(), 0, 0, 0);
    let mut of_others = BTreeSet::new();
    let mut from = Some(String::new());
    for _ in 0..CHANNEL_PAGES {
        let Some(place) = from.take() else { break };
        let start = if place.is_empty() { String::new() } else { format!("&from={}", urlencoding::encode(&place)) };
        let page = get(state, &format!("v1/rooms/{at}/messages?dir=b&limit={PAGE}{start}")).await;
        let mut page = match page {
            Ok(page) => page.unwrap_or_default(),
            // What was found before is locked already.
            Err(e) => {
                outcome.left(format!("Not all messages could be read: {e}."));
                break;
            }
        };
        from = page["end"].as_str().filter(|end| *end != place).map(str::to_owned);
        let events = page["chunk"].as_array_mut().map(std::mem::take).unwrap_or_default();
        let as_they_were = futures::stream::iter(events)
            .map(|event| async move {
                let id = event["event_id"].as_str().unwrap_or_default().to_owned();
                if !is_deleted(&event) {
                    return Some(version(&id, false, event));
                }
                as_sent(state, &id, event).await.ok().map(|whole| version(&id, true, whole))
            })
            .buffer_unordered(AT_ONCE)
            .collect::<Vec<_>>()
            .await;
        let mut sent: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for message in as_they_were {
            let Some(message) = message else {
                forgotten += 1;
                continue;
            };
            read += 1;
            encrypted += usize::from(message.whole["type"] == "m.room.encrypted");
            // An edit of whatever it says it is one of.
            let of = message.whole["content"]["m.relates_to"]["event_id"].as_str().unwrap_or_default().to_owned();
            let mut shown = Shown::default();
            add_files_in(&message, &of, &mut shown);
            files.odd.extend(shown.odd);
            let sender = message.whole["sender"].as_str().unwrap_or_default();
            for uri in shown.files {
                sent.entry(uri).or_default().insert(sender.to_owned());
            }
        }
        let mut theirs = Shown::default();
        for (uri, senders) in sent {
            match sent_by_its_owner(state, &uri, &senders).await {
                Ok(true) => _ = theirs.files.insert(uri),
                Ok(false) => _ = of_others.insert(uri),
                Err(e) => _ = files.all.entry(uri).or_insert(Locking::Unclear(e.to_string())),
            }
        }
        files.lock(state, theirs).await;
        // At once, so that an interrupted try is remembered, too.
        let hashes: Vec<String> = files.hashes.iter().cloned().collect();
        if let Err(e) = mm_db::blocked_channels::remember_locked_files(&state.db_pool, room, &hashes).await {
            outcome.left(format!("Which files were locked could not be written down: {e}."));
            break;
        }
    }
    if from.is_some() {
        outcome.left("The channel has more messages than could be read: the oldest files may not be locked.");
    }
    if forgotten > 0 {
        outcome.left(format!("{forgotten} deleted messages could not be looked up."));
    }
    // Another message of the channel may be by the one who uploaded it.
    of_others.retain(|uri| !files.all.contains_key(uri));
    let count = |is: fn(&Locking) -> bool| files.that(is).len();
    let (locked, not_here) = (count(|l| matches!(l, Locking::Done | Locking::Before)), files.not_here());
    let (protected, unclear) = (
        count(|l| matches!(l, Locking::Not(s) if *s != FileState::NotHere)),
        count(|l| matches!(l, Locking::Unclear(_))),
    );
    outcome.metadata = json!({
        "messages": read, "encrypted": encrypted, "files": locked, "files_not_here": not_here,
        "files_not_locked": protected, "files_unclear": unclear, "files_not_readable": files.odd.len(),
        "files_of_others": of_others.len(),
    });
    outcome.tell(format!("Files of this channel that are locked: {locked}."));
    for (n, what) in [
        (protected, "files are not locked. An admin of the Matrix server may have protected them."),
        (unclear, "files may not be locked: the Matrix server did not answer."),
        (files.odd.len(), "files have an address that cannot be read, so they are not locked."),
    ] {
        if n > 0 {
            outcome.left(format!("{n} {what}"));
        }
    }
    if !of_others.is_empty() {
        outcome.tell(format!(
            "Not locked, because somebody else than the sender has uploaded them: {}. These are forwarded files, \
             stickers, or the picture of somebody who has nothing to do with it. Report such a message to lock its files.",
            of_others.len()
        ));
    }
    if not_here > 0 {
        outcome.tell(format!("Not on this server: {not_here}. Nobody here has loaded them, or they are gone."));
    }
    if encrypted > 0 {
        outcome.tell(format!(
            "{encrypted} messages are encrypted. Which files belong to them is not known here; \"Lock all their files\" \
             on a person reaches them."
        ));
    }
    Ok(outcome)
}

/// Has one of those who sent this file also uploaded it? Of a file of another server only the server is
/// known, and only the copy that is here gets locked.
async fn sent_by_its_owner(state: &SharedState, uri: &str, senders: &BTreeSet<String>) -> Result<bool, MMError> {
    let config = state.config();
    let here = config.matrix.server_name.as_str();
    if let Some((server, _)) = parts(uri)
        && !here.is_empty()
        && server != here
    {
        return Ok(senders.iter().any(|who| crate::catalogue::server_part(who) == Some(server)));
    }
    let (found, info) = look_up(state, uri).await?;
    Ok(found == FileState::NotHere || info["user_id"].as_str().is_some_and(|owner| senders.contains(owner)))
}

/// How many files of an account are locked, and how many are not.
async fn count_files(state: &SharedState, who: &str) -> Result<(usize, usize), MMError> {
    let (mut locked, mut open, mut from) = (0, 0, 0);
    loop {
        let path = format!("v1/users/{}/media?limit={PAGE}&from={from}", urlencoding::encode(who));
        let page = get(state, &path).await?.unwrap_or_default();
        for file in page["media"].as_array().into_iter().flatten() {
            *(if state_of(file) == FileState::Locked { &mut locked } else { &mut open }) += 1;
        }
        match page["next_token"].as_i64() {
            Some(next) if next > from => from = next,
            _ => return Ok((locked, open)),
        }
    }
}

/// What the page shows of a reported message, and what can be done about it. Never a picture.
pub(crate) async fn describe(state: &SharedState, report: &ModerationReport) -> Result<Value, MMError> {
    let message = reported(state, report).await?;
    let mut uris = locked_here(state, &report.target_id).await?;
    let (mut versions, mut odd_files): (Vec<Vec<String>>, usize) = (Vec::new(), 0);
    if let Some(message) = &message {
        let shown = files_of(message);
        odd_files = shown.odd.len();
        uris.extend(shown.files);
        let (first, edits) = message.versions.split_first().expect("the message itself");
        versions.push(words(first, &report.target_id));
        versions.extend(edits.iter().map(|v| words(v, &report.target_id)).filter(|w| !w.is_empty()));
    }
    // The first and the newest ones.
    let more_versions = versions.len().saturating_sub(VERSIONS_SHOWN);
    if more_versions > 0 {
        versions.drain(1..=more_versions);
    }
    if versions.iter().all(Vec::is_empty) {
        versions.clear();
    }
    // First looked at, then sorted: what can be done must not hide behind many useless addresses.
    let author = message.as_ref().map(|m| m.author.clone());
    let mut files: Vec<(u8, Value)> = futures::stream::iter(uris.into_iter().enumerate())
        .map(|(n, uri)| async move {
            let nothing = (FileState::Unknown, Value::Null);
            let (file, info) =
                if n < FILES_LOOKED_UP { look_up(state, &uri).await.unwrap_or(nothing) } else { nothing };
            (file, info, uri)
        })
        .buffered(AT_ONCE)
        .map(|(file, info, uri)| {
            let rank = match file {
                FileState::Open if info["user_id"].as_str().is_some_and(|o| Some(o) != author.as_deref()) => 0,
                FileState::Open => 1,
                FileState::Locked => 2,
                FileState::Protected | FileState::Unknown => 3,
                FileState::NotHere => 4,
            };
            let shown = json!({
                "uri": uri, "name": info["upload_name"], "media_type": info["media_type"],
                "size": info["media_length"], "uploaded_by": info["user_id"], "state": file.name(),
            });
            (rank, shown)
        })
        .collect()
        .await;
    files.sort_by_key(|(rank, _)| *rank);
    // One of each kind is always among those shown.
    let more_files = files.len().saturating_sub(FILES_SHOWN);
    let mut kinds = HashSet::new();
    let (first, others): (Vec<_>, Vec<_>) = files.into_iter().partition(|(rank, _)| kinds.insert(*rank));
    let mut files: Vec<(u8, Value)> = first.into_iter().chain(others).take(FILES_SHOWN).collect();
    files.sort_by_key(|(rank, _)| *rank);
    let files: Vec<Value> = files.into_iter().map(|(_, file)| file).collect();
    let (kind, now, maybe_more, why_not) = match &message {
        None => (Value::Null, "unknown", false, Some("The Matrix server does not know this message (any more).")),
        Some(m) => {
            let now = match m.kind.as_str() {
                _ if m.is_deleted() => "deleted",
                "m.room.encrypted" => "encrypted",
                _ => "shown",
            };
            let why_not = match way_to_delete(state, m).await? {
                Way::Impossible(why) => Some(why),
                Way::Bot | Way::Author => None,
            };
            (json!(m.kind), now, m.maybe_more, why_not)
        }
    };
    Ok(json!({
        "state": now, "kind": kind, "versions": versions, "more_versions": more_versions,
        "maybe_more": maybe_more, "files": files, "more_files": more_files, "odd_files": odd_files,
        "can_delete": why_not.is_none(), "why_not": why_not,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_address_has_a_server_and_an_id() {
        assert_eq!(parts("mxc://example.org/AbC_d-9"), Some(("example.org", "AbC_d-9")));
        assert_eq!(parts("mxc://[::1]:8448/x"), Some(("[::1]:8448", "x")));
        for odd in [
            "https://a/b", "mxc://a", "mxc:///b", "mxc://a/", "mxc://a/..", "mxc://a/b/c", "mxc://a/b?c",
            "mxc://a/\0",
        ] {
            assert_eq!(parts(odd), None, "{odd:?}");
        }
    }

    #[test]
    fn versions_are_numbers_not_text() {
        assert_eq!(version_of("1.163.0"), Some((1, 163)));
        assert!(version_of("1.99.0").unwrap() < DELETES_ONE_SINCE);
        assert_eq!(version_of("1.157.0rc1 (b=release)"), Some(DELETES_ONE_SINCE));
        assert_eq!(version_of("develop"), None);
        assert!(has_old_rules("10") && has_old_rules("1") && !has_old_rules("11") && !has_old_rules("org.x.12"));
    }

    #[test]
    fn an_inline_picture_is_found_however_it_is_written_and_nothing_else_is() {
        for html in [
            r#"<img src="mxc://a/b">"#,
            r#"<IMG alt='x > y' SRC = 'mxc://a/b' />"#,
            "text <img\nsrc=mxc://a/b> more",
            r#"<img src="mxc:&#x2F;&#47;a/b">"#,
            r#"<p><img data-mx-emoticon src="mxc://a/b" src="mxc://a/second"></p>"#,
            r#"<img alt=a'b src="mxc://a/b">"#,
            r#"<img " src="mxc://a/b">"#,
            r#"<!--><img src="mxc://a/b">"#,
            r#"<!-- x --!><img src="mxc://a/b">"#,
            r#"<br/><img/src="mxc://a/b"/>"#,
            r#"1 < 2 <img src="mxc://a/b">"#,
            r#"<style><!--</style><img src="mxc://a/b">"#,
            r#"<TEXTAREA><!-- <img src="mxc://a/c"> </textarea ><img src="mxc://a/b">"#,
            r#"<img src="&#109xc://a/b">"#,
            r#"<img src="&#x6Dxc://a/b">"#,
            r#"<img src="&#0000109;xc&#58//a/b">"#,
        ] {
            assert_eq!(read_html(html).pictures, ["mxc://a/b"], "{html}");
        }
        for html in [
            r#"<code>&lt;img src="mxc://a/b"&gt;</code>"#,
            r#"<!-- <img src="mxc://a/b"> -->"#,
            r#"<!-- <img src="mxc://a/b">"#,
            r#"<img alt=' src="mxc://a/b" '>"#,
            r#"<a href="mxc://a/b">mxc://a/b</a>"#,
            r#"<img src="mxc://a/b"#,
            r#"</img src="mxc://a/b">"#,
        ] {
            assert!(read_html(html).pictures.is_empty(), "{html}");
        }
    }

    /// Synapse gives out the same file for each of these, when an app puts it into its link.
    #[test]
    fn other_spellings_of_an_address_lead_to_the_same_file() {
        for address in [
            "mxc://one.test/abc", "mxc://one.test/%61bc", "mxc://one%2Etest/abc", "mxc://one.test/abc?x=1",
            "mxc://one.test/abc#x", "mxc://one.test/abc/name.png", "mxc://one.test/abc/", "MXC://one.test/abc",
            "mxc://elsewhere/../one.test/abc", "mxc://../download/one.test/abc", "mxc://one.test\\abc",
            "mxc://one.test/a\tbc",
        ] {
            assert_eq!(file_at(address).as_deref(), Some("mxc://one.test/abc"), "{address:?}");
        }
        for odd in ["mxc", "mxc:", "mxc://", "mxc://one.test", "mxc://one.test//abc", "mxc://../thumbnail/a/b", "mxc://a%2Fb/c", "mxc://a/b%00", "mxc://ä/b"] {
            assert_eq!(file_at(odd), None, "{odd:?}");
        }
        for html in ["mxc&colon;//one&period;test/abc", "mxc://one.test/&#97;bc", "mxc://one.test/abc&quest;x"] {
            assert_eq!(file_at(&decoded(html)).as_deref(), Some("mxc://one.test/abc"), "{html}");
        }
        assert_eq!(decoded("a&period b&fjlig;"), "a&period bfj");
    }

    /// Whatever somebody writes, it is read to its end.
    #[test]
    fn no_html_is_too_odd_to_be_read() {
        let pieces = ["<style>", "</style", "&#", "9", "<", ">", "!--", "--", "!>", "/", "img", " src", "=", "\"", "'", "&#x", "&", ";", "ä", "\u{0}", "a"];
        let mut n: u64 = 7;
        for _ in 0..20_000 {
            let html: String = (0..12)
                .map(|_| {
                    n = n.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                    pieces[(n >> 33) as usize % pieces.len()]
                })
                .collect();
            read_html(&html);
        }
        assert_eq!(read_html("a &amp; b &unknown; &#228; &#x110000; 1<2").text, "a & b &unknown; ä &#x110000; 1<2");
    }

    /// What is not understood is counted, so that nobody takes it for done.
    #[test]
    fn a_picture_that_is_not_understood_is_not_passed_over() {
        let odd = |html: &str| {
            let content = json!({
                "msgtype": "m.text", "body": "x", "format": "org.matrix.custom.html", "formatted_body": html,
            });
            let mut shown = Shown::default();
            add_files_in(&version("$1", false, json!({ "type": "m.room.message", "content": content })), "$0", &mut shown);
            (shown.files.len(), shown.odd.len())
        };
        assert_eq!(odd(r#"<img src="mxc://a/b"><img src="https://a/b"><img alt="x">"#), (1, 0));
        assert_eq!(odd(r#"<img src="m&unknown;xc://a/b">"#), (0, 1));
        assert_eq!(odd(r#"<!-- <img src="mxc://a/b"> --><img src="mxc://a/c">"#), (1, 1));
        assert_eq!(odd(r#"<title><IMG src="mxc://a/b">"#), (0, 1));
        assert_eq!(odd("<code>&lt;img src=x&gt;</code>"), (0, 0));
    }

    fn said(content: Value) -> Vec<String> {
        words(&version("$1", false, json!({ "type": "m.room.message", "content": content })), "$0")
    }

    #[test]
    fn harmless_words_do_not_hide_the_others() {
        assert_eq!(said(json!({ "body": "**so** much", "formatted_body": "<b>so</b> much" })), ["**so** much"]);
        assert_eq!(said(json!({ "body": "hi", "formatted_body": "<b>bad</b> &amp; worse" })), ["hi", "bad & worse"]);
        assert_eq!(said(json!({ "body": "hi", "formatted_body": "<!--><b>bad</b>" })), ["hi", "bad"]);
        assert_eq!(said(json!({ "body": "bad", "text": "lovely day" })), ["bad", "lovely day"]);
        // No app shows this one, because it is no edit.
        assert_eq!(said(json!({ "body": "bad", "m.new_content": { "body": "lovely day" } })), ["bad"]);
        let edit = json!({
            "body": "* fallback", "m.new_content": { "body": "new" },
            "m.relates_to": { "rel_type": "m.replace", "event_id": "$0" },
        });
        assert_eq!(said(edit), ["new", "fallback"]);
        let poll = json!({ "org.matrix.msc3381.poll.start": {
            "question": { "org.matrix.msc1767.text": "which?" },
            "answers": [{ "id": "1", "org.matrix.msc1767.text": "bad" }, { "id": "2", "m.text": [{ "body": "worse" }] }],
        }});
        assert_eq!(said(poll), ["which?", "bad", "worse"]);
    }
}
