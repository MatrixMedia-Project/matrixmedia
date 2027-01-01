//! The bot's private room with each streamer, where credit notices are delivered
//! (media path module 2).
//!
//! One room per streamer, created by the bot the first time something has to be said
//! and remembered in `mm_account_rooms` (Postgres only). [`BotNotifier`] is the real
//! [`CreditNotifier`]: it finds or creates that room and posts the text into it as an
//! ordinary `m.text` message. Not `m.notice`: Matrix's default push rules suppress
//! notices, and these must reach a phone.
//!
//! The shape follows [`crate::follow_rooms::ensure_follow_room`]: a stored room is
//! re-invited to and returned; otherwise the room is created, stored and returned.
//!
//! [`newest_delivered_notice`] reads back the newest notice a streamer was sent and that
//! is still open, for the in-app banner (`GET /_mm/client/v1/credits`).
//!
//! The same room carries the bot's notices to subscribers: [`disconnect_notice`] is the
//! message sent when a creator disconnects their Stripe account from MatrixMedia, and
//! [`closed_account_notice`] the one sent after a creator closed their Matrix account.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use mm_core::error::MMError;
use mm_fleet::credit_notices::CreditNotifier;
use mm_matrix::client::HomeserverClient;
use sqlx::PgPool;

use crate::client::CreditNotice;

/// The createRoom body for a streamer's account room: a direct chat with the bot, the
/// streamer invited, and history visible from the invite on, so a streamer who accepts
/// later still reads what was sent before. No power-level override: the homeserver gives
/// its creator (the bot) 100 before room version 12, and creator power from 12.
pub fn account_room_body(user_id: &str) -> serde_json::Value {
    serde_json::json!({
        "preset": "private_chat",
        "is_direct": true,
        "invite": [user_id],
        "name": "MatrixMedia account",
        "topic": "Notices about your streaming credits",
        "initial_state": [
            {
                "type": "m.room.history_visibility",
                "state_key": "",
                "content": { "history_visibility": "invited" }
            }
        ]
    })
}

/// The body of the room where somebody is told about reports ([`crate::reports`]): like the
/// account room, under a name of its own.
fn report_room_body(user_id: &str) -> serde_json::Value {
    let mut body = account_room_body(user_id);
    body["name"] = "MatrixMedia reports".into();
    body["topic"] = "What people have reported on this server".into();
    body
}

/// Which of the bot's private rooms with somebody.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Private {
    Account,
    Reports,
}

impl Private {
    fn table(self) -> &'static str {
        match self {
            Self::Account => "mm_account_rooms",
            Self::Reports => "mm_report_rooms",
        }
    }
}

async fn stored_room(
    pool: &PgPool,
    kind: Private,
    user_id: &str,
) -> Result<Option<String>, MMError> {
    sqlx::query_scalar(&format!("SELECT room_id FROM {} WHERE user_id = $1", kind.table()))
        .bind(user_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| MMError::Database(format!("account room lookup failed: {e}")))
}

/// The streamer's account room, created on first use. Returns its room id.
///
/// A stored room is re-invited to and returned; a re-invite the homeserver refuses (the
/// streamer is already joined, or has left) is not an error. A room that cannot be
/// created is.
///
/// Two calls racing for the same user may both create a room. The insert keeps the
/// first and both calls return the STORED id, so every later message goes to one room;
/// the loser's room is left behind, unused.
pub async fn ensure_account_room(
    pool: &PgPool,
    hs: &HomeserverClient,
    user_id: &str,
) -> Result<String, MMError> {
    ensure_room(pool, hs, Private::Account, user_id).await
}

/// The room where `user_id` is told about reports, like [`ensure_account_room`].
pub(crate) async fn ensure_report_room(
    pool: &PgPool,
    hs: &HomeserverClient,
    user_id: &str,
) -> Result<String, MMError> {
    ensure_room(pool, hs, Private::Reports, user_id).await
}

async fn ensure_room(
    pool: &PgPool,
    hs: &HomeserverClient,
    kind: Private,
    user_id: &str,
) -> Result<String, MMError> {
    if let Some(room_id) = stored_room(pool, kind, user_id).await? {
        if let Err(e) = hs.invite_user(&room_id, user_id).await {
            tracing::debug!(
                user_id = %user_id,
                room_id = %room_id,
                error = %e,
                "account room re-invite refused (already joined or left); using the stored room"
            );
        }
        return Ok(room_id);
    }

    let body = match kind {
        Private::Account => account_room_body(user_id),
        Private::Reports => report_room_body(user_id),
    };
    let created = hs.create_room(&body).await?;
    sqlx::query(&format!(
        "INSERT INTO {} (user_id, room_id) VALUES ($1, $2) ON CONFLICT (user_id) DO NOTHING",
        kind.table()
    ))
    .bind(user_id)
    .bind(&created)
    .execute(pool)
    .await
    .map_err(|e| MMError::Database(format!("account room insert failed: {e}")))?;

    stored_room(pool, kind, user_id).await?.ok_or_else(|| {
        MMError::Database("account room missing right after it was stored".to_owned())
    })
}

/// The newest notice delivered to `user_id` that is still open (`cleared_at IS NULL`,
/// `delivered_at IS NOT NULL`, newest by `delivered_at`), for the credits route. Only
/// that user's rows are read. `Ok(None)` when there is none.
pub async fn newest_delivered_notice(
    pool: &PgPool,
    user_id: &str,
) -> Result<Option<CreditNotice>, MMError> {
    let row: Option<(String, String, DateTime<Utc>)> = sqlx::query_as(
        "SELECT kind, message, delivered_at FROM mm_credit_notices
          WHERE user_id = $1 AND cleared_at IS NULL AND delivered_at IS NOT NULL
          ORDER BY delivered_at DESC, id DESC
          LIMIT 1",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| MMError::Database(format!("credit notice lookup failed: {e}")))?;
    Ok(row.map(|(kind, message, delivered_at)| CreditNotice {
        kind,
        message,
        sent_at: delivered_at.to_rfc3339(),
    }))
}

/// The bot's message to a subscriber whose creator disconnected their Stripe account
/// from MatrixMedia. Access ends on `access_ends` (as a UTC date: the subscription's
/// `current_period_end`, or for a `past_due` one the end of its grace if that comes
/// first); Stripe keeps billing on the creator's account until the subscriber cancels
/// there. The creator is named by `display_name`, or by `creator_mxid` when the name
/// is missing or blank.
pub fn disconnect_notice(
    display_name: Option<&str>,
    creator_mxid: &str,
    access_ends: DateTime<Utc>,
) -> String {
    let creator = display_name
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(creator_mxid);
    let ends_on = access_ends.format("%Y-%m-%d");
    format!(
        "{creator} disconnected their payments from MatrixMedia. Your subscription access ends \
         on {ends_on}. Stripe keeps billing you on {creator}'s account until you cancel it \
         there: use the link in your Stripe receipt, or ask {creator}."
    )
}

/// The bot's message to a subscriber whose creator closed their Matrix account. `ends`: when
/// the subscription ends; `None` when it has ended already. The creator is named as in
/// [`disconnect_notice`].
pub fn closed_account_notice(
    display_name: Option<&str>,
    creator_mxid: &str,
    ends: Option<DateTime<Utc>>,
    has_paid: bool,
) -> String {
    let creator = display_name
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(creator_mxid);
    let subscription = match ends {
        Some(ends) => format!(
            "Your subscription will not renew; it ends on {}.",
            ends.format("%Y-%m-%d")
        ),
        None => "Your subscription has ended.".to_owned(),
    };
    format!(
        "{creator}'s account is closed, and their broadcasts and recordings are no longer \
         available. {subscription}{}",
        if has_paid { " For payments already made, use the link in your Stripe receipt." } else { "" }
    )
}

/// The bot's message to a subscriber of a channel that the operators have blocked or closed, or had
/// `blocked` and have opened again before the subscriber was told. `channel`: its name, ready to be written.
/// `ends`: the end of what is paid, which stays theirs; `None` when the subscription has ended already.
/// `may_go_on`: it could be ended here only.
pub fn blocked_channel_notice(
    channel: &str,
    blocked: bool,
    ends: Option<DateTime<Utc>>,
    has_paid: bool,
    may_go_on: bool,
) -> String {
    let subscription = match ends {
        Some(ends) => format!("Your subscription to it will not renew; it ends on {}.", ends.format("%Y-%m-%d")),
        None => "Your subscription to it has ended.".to_owned(),
    };
    let receipt = if may_go_on {
        " Its creator's payment account is not connected to this server any more, so Stripe may go on charging \
         you: cancel it there, with the link in your Stripe receipt."
    } else if has_paid {
        " For payments already made, use the link in your Stripe receipt."
    } else {
        ""
    };
    if blocked {
        format!(
            "The operators of this server have taken {channel} out of MatrixMedia. There are no broadcasts and no \
             recordings in it any more. {subscription}{receipt}"
        )
    } else {
        format!(
            "The operators of this server had blocked {channel} for a while, and it is open again. {subscription} \
             If you want to go on, start it again.{receipt}"
        )
    }
}

/// The bot's message to a creator when people ask to be let into a free tier (`tier_requests`).
/// It names nobody: there may be more of them by the time it is read.
pub fn asked_notice(tier: &str) -> String {
    format!("Somebody asks to join “{tier}”. You find everybody who asks in the creator studio, under My Tiers.")
}

/// The bot's message to somebody whom the creator has let in. The creator is named as in
/// [`disconnect_notice`].
pub fn let_in_notice(display_name: Option<&str>, creator_mxid: &str, tier: &str) -> String {
    let creator = display_name
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(creator_mxid);
    format!("{creator} has let you into “{tier}”. It costs nothing, and you can leave whenever you like.")
}

/// How the server tells subscribers things (a creator's Stripe disconnect, a closed account).
#[derive(Clone)]
pub struct SubscriberNotifier {
    /// Delivers one message to one user; startup uses the bot's [`BotNotifier`].
    pub sender: std::sync::Arc<dyn CreditNotifier>,
    /// How long one webhook delivery spends on messages: none is started after it, and
    /// one still unanswered at its end is cut off and left for the retry. It stays well
    /// under the webhook's processing timeout, so that timeout never cancels the
    /// delivery's work; what is left is sent by Stripe's redelivery. A message cut off
    /// after the homeserver took it is sent again by the retry: the bot's send has no
    /// transaction id of the caller's to make that idempotent.
    pub send_budget: std::time::Duration,
}

impl SubscriberNotifier {
    /// `sender` with the standard budget
    /// ([`crate::monetization::DISCONNECT_NOTICE_BUDGET`]).
    pub fn new(sender: std::sync::Arc<dyn CreditNotifier>) -> Self {
        Self {
            sender,
            send_budget: crate::monetization::DISCONNECT_NOTICE_BUDGET,
        }
    }
}

/// Delivers credit notices into each streamer's account room, as the bot.
#[derive(Clone)]
pub struct BotNotifier {
    pool: PgPool,
    hs: HomeserverClient,
}

impl BotNotifier {
    pub fn new(pool: PgPool, hs: HomeserverClient) -> Self {
        Self { pool, hs }
    }
}

#[async_trait]
impl CreditNotifier for BotNotifier {
    /// `Ok` only once the homeserver accepted the message; any failure to find or create
    /// the room, or to send, is `Err` with the homeserver's (or database's) message.
    async fn send(&self, user_id: &str, text: &str) -> Result<(), String> {
        let room_id = ensure_account_room(&self.pool, &self.hs, user_id)
            .await
            .map_err(|e| e.to_string())?;
        self.hs
            .send_message(&room_id, "m.text", text)
            .await
            .map(|_event_id| ())
            .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    /// Whoever never paid has no receipt to look for.
    #[test]
    fn a_closed_account_notice_speaks_of_payments_only_to_who_paid() {
        let notice = |has_paid| super::closed_account_notice(Some("Ada"), "@ada:hs", None, has_paid);
        assert!(notice(true).contains("Stripe receipt"));
        assert!(!notice(false).contains("Stripe"));
        assert!(notice(false).ends_with("Your subscription has ended."));
    }

    #[test]
    fn the_account_room_body_leaves_power_levels_to_the_homeserver() {
        let body = super::account_room_body("@s:x");
        assert!(body.get("power_level_content_override").is_none());
        assert_eq!(body["preset"], "private_chat");
    }

    fn at(rfc3339: &str) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .with_timezone(&chrono::Utc)
    }

    #[test]
    fn the_disconnect_notice_names_the_creator_and_the_utc_end_date() {
        assert_eq!(
            super::disconnect_notice(Some("Ada"), "@ada:x", at("2027-01-15T23:30:00Z")),
            "Ada disconnected their payments from MatrixMedia. Your subscription access ends on \
             2027-01-15. Stripe keeps billing you on Ada's account until you cancel it there: use \
             the link in your Stripe receipt, or ask Ada."
        );
        // The date is the UTC date, whatever the offset it was written with.
        assert!(
            super::disconnect_notice(Some("Ada"), "@ada:x", at("2027-01-16T01:00:00+03:00"))
                .contains("ends on 2027-01-15.")
        );
    }

    #[test]
    fn the_disconnect_notice_falls_back_to_the_mxid() {
        for name in [None, Some(""), Some("  ")] {
            let text = super::disconnect_notice(name, "@ada:x", at("2027-01-15T00:00:00Z"));
            assert!(text.starts_with("@ada:x disconnected"), "{text}");
            assert!(text.contains("on @ada:x's account"), "{text}");
            assert!(text.ends_with("or ask @ada:x."), "{text}");
        }
    }
}
