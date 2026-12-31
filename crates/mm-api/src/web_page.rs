//! The web page somebody names for themselves, on whatever site it is.
//!
//! For everybody with an account here, also without payments and without a creator profile. The
//! page belongs to that person, not to this server: it is only ever shown as a link.

use axum::extract::{Path, State};
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use url::{Host, Url};

use mm_core::error::{ErrorCode, MMError};
use mm_db::web_page_db;

use crate::error::ApiError;
use crate::middleware::AuthUser;
use crate::state::SharedState;

/// So long an address may be, counted as people read it.
const MAX_LEN: usize = 200;

pub fn routes(state: SharedState) -> Router {
    Router::new()
        .route("/me/web-page", get(own_page).put(set_own_page))
        .route("/creators/{user_id}/web-page", get(page_of))
        .with_state(state)
}

/// `{ "web_page": { "url", "site" } }`, or `{ "web_page": null }` when there is none.
#[derive(Debug, Serialize)]
struct Answer {
    web_page: Option<WebPage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct WebPage {
    url: String,
    /// The name of the site, to be shown for the link. Letters that are not Latin stay in their
    /// `xn--` form, so that no name looks like that of another site.
    site: String,
}

impl WebPage {
    /// The one check of such an address. Kept in the form a browser reads it, so that what is
    /// shown is what is opened.
    fn parse(typed: &str) -> Result<Self, &'static str> {
        // `Url` drops line breaks and tabs without a word.
        if typed.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err("the address must not contain spaces");
        }
        let url = Url::parse(typed).ok().filter(|url| url.scheme() == "https");
        let url = url.ok_or("this is not a web address that starts with https://")?;
        if !url.username().is_empty() || url.password().is_some() {
            return Err("the address must not contain a name or a password");
        }
        // Neither a number nor a name without a dot: no page for others has such an address.
        let site = match url.host() {
            Some(Host::Domain(name)) if name.trim_end_matches('.').contains('.') => name.to_owned(),
            _ => return Err("the address needs the name of a site, such as example.org"),
        };
        // A letter that is not Latin is stored as up to twelve characters, but it is one.
        let read = urlencoding::decode(url.as_str()).map_or(url.as_str().len(), |u| u.chars().count());
        if read > MAX_LEN {
            return Err("the address is too long (at most 200 characters)");
        }
        Ok(Self { url: url.into(), site })
    }

    /// What is stored was checked when it came. Should that ever have been less strict, it is
    /// not shown.
    fn stored(url: Option<String>) -> Option<Self> {
        url.and_then(|url| Self::parse(&url).ok())
    }

    /// What others see of `user_id`'s page.
    pub(crate) async fn shown(state: &SharedState, user_id: &str) -> Result<Option<Self>, MMError> {
        let url = web_page_db::shown(&state.db_pool, user_id).await.map_err(db)?;
        Ok(Self::stored(url))
    }

    /// Is this one of the pages MatrixMedia itself serves at `public_url`? The apps open somebody's
    /// web page from their profile, and must not lead to a page of this server that sells.
    fn is_ours(&self, public_url: Option<&str>) -> bool {
        let Some(ours) = public_url.and_then(|url| Url::parse(url).ok()) else {
            return false;
        };
        Url::parse(&self.url).is_ok_and(|page| {
            page.host() == ours.host()
                && urlencoding::decode(page.path()).is_ok_and(|path| path.starts_with("/_mm"))
        })
    }
}

fn db(e: sqlx::Error) -> MMError {
    MMError::Database(e.to_string())
}

async fn own_page(auth: AuthUser, State(state): State<SharedState>) -> Result<Json<Answer>, ApiError> {
    let url = web_page_db::own(&state.db_pool, &auth.user_id.0).await.map_err(db)?;
    Ok(Json(Answer { web_page: WebPage::stored(url) }))
}

#[derive(Debug, Deserialize)]
struct NewPage {
    /// Empty: none any more.
    url: String,
}

async fn set_own_page(
    auth: AuthUser,
    State(state): State<SharedState>,
    Json(new): Json<NewPage>,
) -> Result<Json<Answer>, ApiError> {
    let typed = new.url.trim();
    let web_page = if typed.is_empty() {
        None
    } else {
        let refuse = |why| MMError::api(ErrorCode::InvalidRequest, why);
        let page = WebPage::parse(typed).map_err(refuse)?;
        if page.is_ours(state.config().server.public_url.as_deref()) {
            return Err(refuse("this is a page of this server; name one of your own").into());
        }
        Some(page)
    };
    web_page_db::set(&state.db_pool, &auth.user_id.0, web_page.as_ref().map(|page| page.url.as_str()))
        .await
        .map_err(db)?;
    Ok(Json(Answer { web_page }))
}

/// Without a login, like the rest of a creator's public profile. Nobody learns from it whether
/// there is such a person.
async fn page_of(
    State(state): State<SharedState>,
    Path(user_id): Path<String>,
) -> Result<Json<Answer>, ApiError> {
    Ok(Json(Answer { web_page: WebPage::shown(&state, &user_id).await? }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_is_stored_as_a_browser_reads_it() {
        for (typed, url, site) in [
            ("https://nova.example", "https://nova.example/", "nova.example"),
            ("HTTPS://Nova.Example/Shows?next=1#top", "https://nova.example/Shows?next=1#top", "nova.example"),
            ("https://nova.example:8443/a/../b", "https://nova.example:8443/b", "nova.example"),
            ("https://нова.example/эфир", "https://xn--80ad6ae.example/%D1%8D%D1%84%D0%B8%D1%80", "xn--80ad6ae.example"),
            // A browser takes the backslash for a slash: the site is the first one.
            ("https://nova.example\\@evil.example", "https://nova.example/@evil.example", "nova.example"),
        ] {
            let page = WebPage::parse(typed).unwrap_or_else(|why| panic!("{typed}: {why}"));
            assert_eq!(page, WebPage { url: url.into(), site: site.into() }, "{typed}");
            assert_eq!(WebPage::parse(&page.url).as_ref(), Ok(&page), "the stored form is taken again");
        }
    }

    #[test]
    fn everything_else_is_refused() {
        for typed in [
            "nova.example",
            "http://nova.example",
            "javascript:alert(1)",
            "data:text/html,hello",
            "matrix:u/nova:example.org",
            "//nova.example",
            "https://",
            "https://nova.example@evil.example",
            "https://nova:secret@evil.example",
            "https://localhost/admin",
            "https://localhost./admin",
            "https://router",
            "https://192.168.1.1/",
            "https://3232235777/",
            "https://[::1]/",
            "https://nova .example",
            "https://nova.example/a b",
            "https://nova.\nexample",
            "java\tscript:alert(1)",
        ] {
            assert!(WebPage::parse(typed).is_err(), "{typed:?}");
        }
    }

    #[test]
    fn a_page_of_this_server_is_known() {
        let ours = |page: &str| WebPage::parse(page).unwrap().is_ours(Some("https://mm.example:8443/x"));
        for page in [
            "https://mm.example/_mm/viewer/creator/nova",
            "https://MM.example:444/_mm",
            "https://mm.example/a/../_mm/viewer/",
            "https://mm.example/%5Fmm/viewer/creator/nova",
        ] {
            assert!(ours(page), "{page}");
        }
        for page in ["https://mm.example/", "https://mm.example/shows/_mm", "https://nova.example/_mm/viewer/"] {
            assert!(!ours(page), "{page}");
        }
        assert!(!WebPage::parse("https://mm.example/_mm/").unwrap().is_ours(None));
    }

    #[test]
    fn an_address_has_at_most_200_characters() {
        let of = |len: usize| format!("https://nova.example/{}", "a".repeat(len - 21));
        assert!(WebPage::parse(&of(200)).is_ok());
        assert!(WebPage::parse(&of(201)).is_err());
        // Also when it is stored in a longer form, which is taken again.
        let of = |len: usize| format!("https://nova.example/{}", "ш".repeat(len - 21));
        let page = WebPage::parse(&of(200)).expect("200 letters");
        assert!(page.url.len() > 1000);
        assert_eq!(WebPage::parse(&page.url).as_ref(), Ok(&page));
        assert!(WebPage::parse(&of(201)).is_err());
        // What is no text counts as it stands there.
        assert!(WebPage::parse(&format!("https://nova.example/{}", "%ff".repeat(100))).is_err());
    }
}
