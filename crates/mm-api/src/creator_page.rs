//! The page of a creator that anybody can open: `/_mm/viewer/creator/{name}`.
//!
//! There is none before its creator switches it on. It shows what the public search may show, and
//! nobody learns from a refusal whether there is such a person.

use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use axum::extract::{Path, State};
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use mm_core::error::{ErrorCode, MMError};
use mm_db::creator_page_db::{self, CreatorPage, OnPage};

use crate::badge_image::{BadgeImageKind, MAX_BADGE_IMAGE_BYTES, classify_badge_image};
use crate::catalogue::deactivated_in_synapse;
use crate::error::ApiError;
use crate::middleware::AuthUser;
use crate::recording_links::RecordingLinks;
use crate::state::SharedState;
use crate::support::{self, Offer};
use crate::web_page::WebPage;

/// So long the text about oneself may be, counted as people read it.
const MAX_ABOUT: usize = 300;
/// The name of a creator is shown up to here.
const MAX_NAME: usize = 100;
/// The picture is asked for in this size, in pixels.
const PICTURE_SIDE: u32 = 192;
/// So long what the Matrix server says of a creator is kept: the page is open to everybody, and
/// must not ask each time.
const FACE_LIFE: Duration = Duration::from_secs(300);
/// The same when something of it could not be learned. Then, too, not every visitor asks.
const HALF_FACE_LIFE: Duration = Duration::from_secs(60);
/// So long a visitor waits for one answer of the Matrix server. The page goes on without it.
const PATIENCE: Duration = Duration::from_millis(2500);
const FACES: u64 = 200;

pub fn routes(state: SharedState) -> Router {
    Router::new()
        .route("/me/page", get(own_page).put(set_own_page))
        .route("/creators/{name}/page", get(page_of))
        .route("/creators/{name}/page/picture", get(picture_of))
        .with_state(state)
}

fn db(e: sqlx::Error) -> MMError {
    MMError::Database(e.to_string())
}

/// The one answer for everything that is not there.
fn no_such_page() -> MMError {
    MMError::api(ErrorCode::NotFound, "There is no such page")
}

// ---------------------------------------------------------------------------
// What the creator chooses
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct OwnPage {
    shown: bool,
    watch_links: bool,
    about: String,
    /// Where the page is. `None` when the operator has not said under which name the server is
    /// reached.
    address: Option<String>,
}

impl OwnPage {
    fn new(state: &SharedState, user_id: &str, page: CreatorPage) -> Self {
        let cfg = state.config();
        let name = local_name(user_id, &cfg.matrix.server_name).unwrap_or(user_id);
        let address = cfg.server.public_url.as_deref().map(|base| {
            format!("{}/_mm/viewer/creator/{}", base.trim_end_matches('/'), urlencoding::encode(name))
        });
        Self { shown: page.shown, watch_links: page.watch_links, about: page.about, address }
    }
}

async fn own_page(auth: AuthUser, State(state): State<SharedState>) -> Result<Json<OwnPage>, ApiError> {
    let page = creator_page_db::own(&state.db_pool, &auth.user_id.0).await.map_err(db)?;
    Ok(Json(OwnPage::new(&state, &auth.user_id.0, page)))
}

/// What is left out stays as it is.
#[derive(Debug, Deserialize)]
struct Change {
    shown: Option<bool>,
    watch_links: Option<bool>,
    about: Option<String>,
}

async fn set_own_page(
    auth: AuthUser,
    State(state): State<SharedState>,
    Json(change): Json<Change>,
) -> Result<Json<OwnPage>, ApiError> {
    let who = auth.user_id.0.as_str();
    if local_name(who, &state.config().matrix.server_name).is_none() {
        let why = "only people with an account on this server can have a page here";
        return Err(MMError::api(ErrorCode::PermissionDenied, why).into());
    }
    let about = change.about.as_deref().map(readable);
    if about.as_ref().is_some_and(|about| about.chars().count() > MAX_ABOUT) {
        let why = format!("the text is too long (at most {MAX_ABOUT} characters)");
        return Err(MMError::api(ErrorCode::InvalidRequest, why).into());
    }
    let page =
        creator_page_db::change(&state.db_pool, who, change.shown, change.watch_links, about.as_deref())
            .await
            .map_err(db)?;
    Ok(Json(OwnPage::new(&state, who, page)))
}

/// Text of a person for others to read: without control characters but line breaks, and without
/// the marks that turn the direction of the text around them.
pub(crate) fn readable(text: &str) -> String {
    let turns = |c: char| matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}');
    let kept: String = text.chars().filter(|c| *c == '\n' || !(c.is_control() || turns(*c))).collect();
    kept.trim().to_owned()
}

// ---------------------------------------------------------------------------
// What everybody sees
// ---------------------------------------------------------------------------

/// `nova` of `@nova:example.org` on the server `example.org`. `None` for people of other servers.
fn local_name<'a>(user_id: &'a str, server: &str) -> Option<&'a str> {
    let (name, of) = user_id.strip_prefix('@')?.split_once(':')?;
    (of == server && !name.is_empty()).then_some(name)
}

/// Whose page `name` stands for: `nova`, or the whole Matrix name of somebody of this server.
pub(crate) fn whose(name: &str, server: &str) -> Option<String> {
    if name.starts_with('@') {
        return local_name(name, server).map(|_| name.to_owned());
    }
    (!name.is_empty() && !name.contains(':')).then(|| format!("@{name}:{server}"))
}

/// A page that others may see.
pub(crate) struct Found {
    pub who: String,
    page: CreatorPage,
    face: Arc<Face>,
}

/// The page behind `name`, or the one answer for everything that is not there.
pub(crate) async fn find(state: &SharedState, name: &str) -> Result<Found, MMError> {
    let who = whose(name, &state.config().matrix.server_name).ok_or_else(no_such_page)?;
    let page = creator_page_db::shown(&state.db_pool, &who).await.map_err(db)?;
    let page = page.ok_or_else(no_such_page)?;
    let face = face_of(state, &who).await;
    // Also where the operator lets nobody look for closed accounts.
    if face.is_closed {
        return Err(no_such_page());
    }
    Ok(Found { who, page, face })
}

#[derive(Debug, Serialize)]
struct Page {
    user_id: String,
    /// The Matrix server the creator belongs to.
    server: String,
    name: String,
    about: String,
    web_page: Option<WebPage>,
    /// The path of the picture on this server.
    picture: Option<String>,
    live: Option<Shown>,
    recording: Option<Shown>,
    /// How much somebody can give. Null: this creator cannot be supported here.
    support: Option<Offer>,
}

/// A broadcast or a recording. Its id is not named: the page has no use for it.
#[derive(Debug, Serialize)]
struct Shown {
    title: Option<String>,
    channel: Option<String>,
    #[serde(with = "chrono::serde::ts_seconds")]
    started_at: chrono::DateTime<chrono::Utc>,
    duration_secs: Option<i64>,
    /// The tier somebody needs for it. Null: everybody in the channel may see it.
    tier_level: Option<i32>,
    /// A picture from it. Not from what needs a tier.
    picture: Option<String>,
    /// The path to watch it without an account, where its host allows that.
    watch: Option<String>,
}

impl Shown {
    fn new(kind: &str, shown: OnPage, links: &RecordingLinks) -> Self {
        // Whatever the link: what needs a tier is not for somebody without an account.
        let watch = shown.link.filter(|_| shown.tier_level.is_none()).map(|link| format!("/_mm/viewer/{kind}/{}?grant={link}", urlencoding::encode(&shown.id)));
        let picture = shown.storage_key.filter(|_| shown.tier_level.is_none()).and_then(|key| {
            let stem = key.rsplit_once('.').map_or(key.as_str(), |(stem, _)| stem);
            links.picture(&format!("{stem}.jpg"))
        });
        Self {
            title: shown.title.as_deref().map(readable),
            channel: shown.channel.as_deref().map(readable),
            started_at: shown.started_at,
            duration_secs: shown.duration_ms.map(|ms| ms / 1000),
            tier_level: shown.tier_level,
            picture,
            watch,
        }
    }
}

/// Without a login. Everything on it is there for everybody; what a visitor has joined, the page
/// asks for with the visitor's own key.
async fn page_of(
    State(state): State<SharedState>,
    Path(name): Path<String>,
) -> Result<Response, ApiError> {
    let Found { who, page, face } = find(&state, &name).await?;
    let cfg = state.config();
    let (pool, server) = (&state.db_pool, cfg.matrix.server_name.as_str());
    let (web_page, live, recording, support) = tokio::join!(
        WebPage::shown(&state, &who),
        creator_page_db::live(pool, server, &who, page.watch_links),
        creator_page_db::last_recording(pool, server, &who, page.watch_links),
        support::offer(&state, &who),
    );
    let mut live = live.map_err(db)?;
    if let Some(live) = &mut live {
        // What is asked for at the door. The search list can be behind for a moment.
        live.tier_level = crate::client::tier_to_watch(&state, &live.id).await?.filter(|level| *level > 0);
    }
    let links = RecordingLinks::from_config(&cfg);
    let local = local_name(&who, server).unwrap_or(&who);
    let answer = Page {
        name: face.name.clone().unwrap_or_else(|| local.to_owned()),
        picture: face
            .picture
            .is_some()
            .then(|| format!("/_mm/client/v1/creators/{}/page/picture", urlencoding::encode(local))),
        server: server.to_owned(),
        about: page.about,
        web_page: web_page?,
        live: live.map(|live| Shown::new("watch", live, &links)),
        recording: recording.map_err(db)?.map(|rec| Shown::new("recording", rec, &links)),
        support: support?,
        user_id: who,
    };
    // A link in it can be taken back at any time.
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(answer)).into_response())
}

async fn picture_of(
    State(state): State<SharedState>,
    Path(name): Path<String>,
) -> Result<Response, ApiError> {
    let Found { face, .. } = find(&state, &name).await?;
    let Some((kind, bytes)) = &face.picture else {
        return Err(no_such_page().into());
    };
    Ok((
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(kind.content_type())),
            (header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
            (header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=300")),
        ],
        bytes.clone(),
    )
        .into_response())
}

/// What the Matrix server says of a creator.
#[derive(Debug, Default)]
struct Face {
    name: Option<String>,
    picture: Option<(BadgeImageKind, axum::body::Bytes)>,
    /// The account is closed.
    is_closed: bool,
    /// Not everything could be learned.
    is_half: bool,
}

struct FaceLife;

impl moka::Expiry<String, Arc<Face>> for FaceLife {
    fn expire_after_create(&self, _: &String, face: &Arc<Face>, _: Instant) -> Option<Duration> {
        Some(if face.is_half { HALF_FACE_LIFE } else { FACE_LIFE })
    }
}

/// Many visitors at once ask the Matrix server one time.
async fn face_of(state: &SharedState, who: &str) -> Arc<Face> {
    static KEPT: OnceLock<moka::future::Cache<String, Arc<Face>>> = OnceLock::new();
    let kept = KEPT
        .get_or_init(|| moka::future::Cache::builder().max_capacity(FACES).expire_after(FaceLife).build());
    kept.get_with_by_ref(who, async { Arc::new(look(state, who).await) }).await
}

async fn look(state: &SharedState, who: &str) -> Face {
    let mut face = Face::default();
    let cfg = state.config();
    let (url, token) = (&cfg.matrix.homeserver_url, &cfg.matrix.synapse_admin_token);
    let is_closed = async {
        if token.is_empty() { Ok(false) } else { deactivated_in_synapse(url, token, who).await }
    };
    let (profile, is_closed) = tokio::join!(
        answer(who, "profile", state.hs_client.get_profile(who)),
        answer(who, "account", is_closed),
    );
    face.is_half = profile.is_none() || is_closed.is_none();
    face.is_closed = is_closed.unwrap_or(false);
    let profile = profile.flatten().unwrap_or_default();
    face.name = profile
        .displayname
        .map(|name| readable(&name.replace('\n', " ")).chars().take(MAX_NAME).collect::<String>())
        .filter(|name| !name.is_empty());
    if let Some(mxc) = &profile.avatar_url {
        let small = state.hs_client.small_picture(mxc, PICTURE_SIDE, MAX_BADGE_IMAGE_BYTES);
        let bytes = answer(who, "picture", small).await;
        face.is_half |= bytes.is_none();
        // By its bytes, whatever the Matrix server calls it: a drawing or a page would run here.
        face.picture =
            bytes.flatten().and_then(|bytes| Some((classify_badge_image(&bytes).ok()?, bytes.into())));
    }
    face
}

/// `None` when the Matrix server does not answer, or not in time.
async fn answer<T, E: std::fmt::Display>(
    who: &str,
    what: &str,
    asked: impl Future<Output = Result<T, E>>,
) -> Option<T> {
    let why = match tokio::time::timeout(PATIENCE, asked).await {
        Ok(Ok(answer)) => return Some(answer),
        Ok(Err(e)) => e.to_string(),
        Err(_) => "no answer in time".to_owned(),
    };
    tracing::warn!(user_id = who, what, why, "the page of a creator is missing something");
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_belongs_to_somebody_of_this_server() {
        for (name, who) in [
            ("nova", Some("@nova:mm.example")),
            ("@nova:mm.example", Some("@nova:mm.example")),
            ("@nova:other.example", None),
            ("@nova", None),
            ("nova:mm.example", None),
            ("@:mm.example", None),
            ("", None),
        ] {
            assert_eq!(whose(name, "mm.example").as_deref(), who, "{name}");
        }
        assert_eq!(whose("@nova:mm.example:8448", "mm.example:8448").as_deref(), Some("@nova:mm.example:8448"));
    }

    #[test]
    fn text_of_people_turns_nothing_around() {
        assert_eq!(readable(" Nova\u{202E}\u{0}\n north \u{2066}lights\t"), "Nova\n north lights");
        assert_eq!(readable("Нова 🌌 é"), "Нова 🌌 é");
    }
}
