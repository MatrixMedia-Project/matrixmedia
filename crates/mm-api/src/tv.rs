//! A live broadcast on a person's TV, with Google Cast (`docs/watch-on-tv.md`).
//!
//! The TV opens a page of this server (`web/packages/mm-tv`), and that page makes a secret. The
//! person's phone passes the secret's SHA-256 on to [`person`]: "this TV may show this
//! broadcast". From then on the TV needs no phone. It shows the secret to [`screen`] for every
//! connection and gets picture and sound straight from the media server, under a viewer id of its
//! own. It sits on its person's seat.
//!
//! * One TV for each person. Its row (`mm_tvs`) is the permission, the answer to "what plays
//!   where", and the off switch: without it the TV gets nothing.
//! * Whoever may not watch any more loses the TV like the phone ([`crate::viewer_access`]).
//! * A TV closes for good on three refusals, each a 403: `MM_TV_STOPPED`, `MM_TV_NO_ACCESS`,
//!   `MM_TV_ENDED`. Whatever could not be found out is a 503, "ask again".
//! * The secret comes in a header, never in an address, because addresses are logged. Here it is
//!   neither logged nor stored.

pub mod keep;
mod person;
mod screen;
pub(crate) mod way;

use std::sync::Arc;
use std::time::Duration;

use futures::future::join_all;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::routing::{get, post};
use mm_core::config::Config;
use mm_core::fleet::ViewerId;
use mm_db::tvs_db;

use crate::seats;
use crate::state::SharedState;
use crate::switch_pool::SwitchPool;

/// A TV asks about every ten seconds. One that nobody has heard of for so long does not play.
pub(crate) const SILENT_AFTER: Duration = Duration::from_secs(35);

/// The longest offer a TV may send. One for a sound and a picture has about 5 KB.
const BODY_MAX: usize = 64 * 1024;

pub fn routes(state: SharedState) -> Router {
    Router::new()
        .route("/tv/approve", post(person::approve))
        .route("/tv/stop", post(person::stop))
        .route("/tv/mine", get(person::mine))
        .route("/tv/now", post(screen::now))
        .route("/tv/offer", post(screen::offer))
        .layer(DefaultBodyLimit::max(BODY_MAX))
        .with_state(state)
}

/// Whether this server has TVs at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tvs {
    On,
    /// Switched off, or there is no media server that knows viewers by their id.
    Off,
    /// The stored settings do not count now, because one of them is not valid or the operator has
    /// set them aside. That says nothing about the switch, and must not stop every TV for good.
    NotKnown,
}

fn tvs(state: &SharedState, cfg: &Config) -> Tvs {
    let can = state.switch_pool.is_some() && cfg.advertising.switch_auth_secret_opt().is_some();
    if can && cfg.tv.enabled {
        Tvs::On
    } else if state.settings.status().safe_mode {
        Tvs::NotKnown
    } else {
        Tvs::Off
    }
}

/// Does this broadcast play on the person's TV? Not knowing counts as no, for those who ask only in
/// passing: somebody who leaves the player, or wants an advertisement.
pub(crate) async fn plays_for(state: &SharedState, person: &str, stream: &str) -> bool {
    tvs(state, &state.config()) != Tvs::Off
        && tvs_db::plays_for(&state.db_pool, person, stream, SILENT_AFTER)
            .await
            .inspect_err(|error| tracing::warn!(%error, "tv: not known whether it plays; counted as no"))
            .unwrap_or(false)
}

/// End the TV's connection. In a task of its own: whoever asked for it may be gone by then. Should
/// it fail, the next rounds of [`crate::viewer_access`] do it.
fn hang_up(pool: Option<&Arc<SwitchPool>>, viewer: String) {
    if let Some(pool) = pool.cloned() {
        tokio::spawn(async move { say_goodbye(&pool, &viewer).await });
    }
}

/// Which relay a viewer is on is only in memory. After a restart it is not known, and then every
/// media server is told: none minds a viewer it does not have.
async fn say_goodbye(pool: &SwitchPool, viewer: &str) {
    let id = ViewerId::new(viewer);
    let mut nodes = vec![pool.node_of_viewer(&id).await];
    if nodes[0].is_none() {
        nodes.extend(pool.nodes().await.into_iter().map(|node| Some(node.id)));
    }
    pool.unbind_viewer(&id).await;
    join_all(nodes.iter().map(async |node| {
        if let Some(client) = pool.client_for_node(node.as_ref()).await {
            seats::hang_up(&client, viewer).await;
        }
    }))
    .await;
}
