//! Notices about a streamer's balance, each sent once per episode (media path module 2).
//!
//! The owner's rule: a streamer is warned before credits run out, again at each level
//! on the way down, and is never restricted without having been told first. Which
//! notice is in force, due or cleared is decided by the pure rules in
//! [`mm_core::fleet::credit`]; this module is the bookkeeping that makes each one go
//! out exactly once while its condition holds.
//!
//! **The table.** `mm_credit_notices` holds one row per notice. A row is *open* while
//! `cleared_at` is NULL, and a unique index allows at most one open row per user and
//! kind: that open row is what stops the same notice being sent again. A notice counts
//! as sent only when the [`CreditNotifier`] accepted it (`delivered_at`); a row that
//! was refused stays open and undelivered, and the next pass either re-sends it,
//! reworded for the account as it is then, or closes it unsent when it is no longer
//! the most severe kind in force. When the condition goes away the row is closed, and
//! the next episode opens a new one.
//!
//! **One pass** ([`notice_pass`]), for one account, in order:
//! 1. of the open rows with no `delivered_at`, re-send at most one: the row of the most
//!    severe kind in force now, with its text written afresh from the current quote
//!    (stored back with the position it was written for). Every other undelivered row
//!    is closed unsent: after an outage the streamer hears where things stand now, not
//!    the backlog, and never a milder notice while a more severe one is in force;
//! 2. close every open row whose condition has gone away; if that closed a restriction
//!    (`below_zero`, `allowance_time` or `allowance_ended`) the streamer had been told
//!    about, and the position is above zero, say so once with [`restored_text`], stored
//!    as a row that is already closed and never retried;
//! 3. open and send the notice that is due, if any (a kind re-sent in step 1 is still
//!    open, so it is not due again).
//!
//! **When the stop counts as announced.** [`NoticePass::stop_announced_at`] is when the
//! streamer was first told, in the episode still open, that relay delivery will stop:
//! the oldest delivery among open rows whose kind announces the stop. The low-balance
//! ladder waits the lead after it before taking relays away, so an undelivered notice
//! never starts that clock.
//!
//! **Two passes at once** for the same user are not an error. The unique index refuses
//! the second insert of a kind and that pass leaves the sending to the one that owns
//! the row. The one gap: both passes can re-send the same undelivered row in step 1.
//!
//! **One instance.** The low-balance loop that runs these passes assumes one server
//! instance runs it: with two, a notice can be sent twice and the recovery dwell is
//! counted twice as fast. Nothing worse: the relay-stop marker, the write-off and the
//! admin writes are safe with several instances.
//!
//! Every timestamp written here is the `now` passed in, not the database clock.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use mm_core::fleet::credit::{
    Account, CreditSettings, NoticeKind, announces_the_stop, floor_minor, minutes_until,
    notice_clears, notice_due, notices_in_force,
};
use sqlx::PgPool;

use crate::credit_source::AccountQuote;

/// Delivers a notice to a streamer.
#[async_trait]
pub trait CreditNotifier: Send + Sync {
    /// `Ok` once the message was accepted for delivery; only then does it count as sent.
    async fn send(&self, user_id: &str, text: &str) -> Result<(), String>;
}

/// A test double: keeps every message it accepts, and refuses all of them while
/// `failing` is set. Not for a running server, where a notice it "accepts" would count
/// as delivered and start the lead before a stop without reaching anyone.
#[derive(Debug, Default)]
pub struct RecordingNotifier {
    pub sent: Mutex<Vec<(String, String)>>,
    pub failing: AtomicBool,
}

#[async_trait]
impl CreditNotifier for RecordingNotifier {
    async fn send(&self, user_id: &str, text: &str) -> Result<(), String> {
        if self.failing.load(Ordering::SeqCst) {
            return Err("the recording notifier is set to refuse".to_owned());
        }
        self.sent
            .lock()
            .map_err(|_| "the recording notifier's lock is poisoned".to_owned())?
            .push((user_id.to_owned(), text.to_owned()));
        Ok(())
    }
}

/// What one pass did, and where the account's notices stand after it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NoticePass {
    /// Kind keys handed to the notifier and accepted in this pass, in order: the
    /// re-sent kind, then `"restored"`, then the newly due kind.
    pub sent: Vec<String>,
    /// The first refusal from the notifier in this pass, if any.
    pub failed: Option<String>,
    /// The oldest delivery among open notices that announce the stop.
    pub stop_announced_at: Option<DateTime<Utc>>,
    /// Some open notice has been delivered.
    pub delivered_open: bool,
}

/// Kinds whose closing lifts a restriction, worth telling the streamer about.
fn lifts_a_restriction(kind: &NoticeKind) -> bool {
    matches!(
        kind,
        NoticeKind::BelowZero | NoticeKind::AllowanceTime | NoticeKind::AllowanceEnded
    )
}

/// An open row whose kind this version knows.
struct OpenRow {
    id: i64,
    kind: NoticeKind,
    delivered_at: Option<DateTime<Utc>>,
}

/// One account's notice pass: re-send, clear, then send what is due.
///
/// A notifier refusal never makes this an `Err`: it is recorded in
/// [`NoticePass::failed`] and the pass carries on. `Err` is a database error.
pub async fn notice_pass(
    pool: &PgPool,
    notifier: &dyn CreditNotifier,
    user_id: &str,
    quote: &AccountQuote,
    settings: &CreditSettings,
    now: DateTime<Utc>,
) -> Result<NoticePass, String> {
    let account = &quote.account;
    let burn = quote.burn_minor_per_hour;
    let mut pass = NoticePass::default();

    let mut open = Vec::new();
    for (id, key, delivered_at) in read_open(pool, user_id).await? {
        match NoticeKind::parse(&key) {
            Some(kind) => open.push(OpenRow {
                id,
                kind,
                delivered_at,
            }),
            None => {
                tracing::warn!(
                    user_id,
                    id,
                    kind = %key,
                    "closing an open credit notice of a kind this version does not know"
                );
                close(pool, id, now).await?;
            }
        }
    }

    let in_force = notices_in_force(account, settings, burn);
    let most_severe = in_force.last().copied();

    // 1. Of what was refused before, re-send only the most severe kind in force, worded
    //    for the account as it is now. The rest were never delivered and are stale or
    //    superseded: close them unsent.
    let mut kept = Vec::with_capacity(open.len());
    let mut resend = None;
    for row in open {
        if row.delivered_at.is_some() {
            kept.push(row);
        } else if Some(row.kind) == most_severe {
            resend = Some(row);
        } else {
            close(pool, row.id, now).await?;
        }
    }
    let mut open = kept;
    if let Some(mut row) = resend {
        let grace = grace_for_a_new_notice(&open, quote, settings, now);
        let key = row.kind.key();
        let text = notice_text(&row.kind, quote, settings, grace);
        reword(pool, row.id, &text, account.position_minor).await?;
        match notifier.send(user_id, &text).await {
            Ok(()) => {
                mark_delivered(pool, row.id, now).await?;
                row.delivered_at = Some(now);
                pass.sent.push(key);
            }
            Err(e) => refused(
                &mut pass,
                user_id,
                &key,
                e,
                "it is re-sent on the next pass",
            ),
        }
        open.push(row);
    }

    // 2. Close what no longer holds, and say once that restrictions are lifted: only a
    //    restriction the streamer was told about can be lifted.
    let mut lifted = false;
    let mut still_open = Vec::with_capacity(open.len());
    for row in open {
        if notice_clears(&row.kind, account, settings, burn) {
            // A racing pass may have closed it already; only the one that did counts.
            let closed_here = close(pool, row.id, now).await?;
            lifted |= closed_here && row.delivered_at.is_some() && lifts_a_restriction(&row.kind);
        } else {
            still_open.push(row);
        }
    }
    if lifted && account.position_minor > 0 {
        let text = restored_text(quote);
        match notifier.send(user_id, &text).await {
            Ok(()) => {
                insert_restored(pool, user_id, &text, account.position_minor, now).await?;
                pass.sent.push("restored".to_owned());
            }
            Err(e) => refused(&mut pass, user_id, "restored", e, "it is not retried"),
        }
    }

    // 3. Open and send the notice that is due. A row re-sent in step 1 is still open,
    //    so its kind is not due again here.
    let open_keys: Vec<String> = still_open.iter().map(|r| r.kind.key()).collect();
    if let Some(kind) = notice_due(&in_force, &open_keys) {
        let grace = grace_for_a_new_notice(&still_open, quote, settings, now);
        let key = kind.key();
        let text = notice_text(&kind, quote, settings, grace);
        // None: another pass holds the open row for this kind and does the sending.
        if let Some(id) =
            insert_open(pool, user_id, &key, &text, account.position_minor, now).await?
        {
            match notifier.send(user_id, &text).await {
                Ok(()) => {
                    mark_delivered(pool, id, now).await?;
                    pass.sent.push(key);
                }
                Err(e) => refused(
                    &mut pass,
                    user_id,
                    &key,
                    e,
                    "it is re-sent on the next pass",
                ),
            }
        }
    }

    // Where things stand, read back so a racing pass's rows count too.
    let after = read_open(pool, user_id).await?;
    pass.delivered_open = after.iter().any(|(_, _, delivered)| delivered.is_some());
    pass.stop_announced_at = oldest_announcement(
        after
            .iter()
            .filter_map(|(_, key, delivered)| NoticeKind::parse(key).map(|k| (k, *delivered))),
        account,
        settings,
    );
    Ok(pass)
}

fn refused(pass: &mut NoticePass, user_id: &str, key: &str, error: String, then: &str) {
    tracing::warn!(user_id, kind = key, %error, "a credit notice was not accepted; {then}");
    pass.failed.get_or_insert(error);
}

/// The grace for a notice written now, counted from the stop's announcement among
/// `others`: the open rows besides it, less any that clear this pass, exactly as step 3
/// sees them.
fn grace_for_a_new_notice(
    others: &[OpenRow],
    quote: &AccountQuote,
    settings: &CreditSettings,
    now: DateTime<Utc>,
) -> u32 {
    let account = &quote.account;
    let burn = quote.burn_minor_per_hour;
    let announced = oldest_announcement(
        others
            .iter()
            .filter(|r| !notice_clears(&r.kind, account, settings, burn))
            .map(|r| (r.kind, r.delivered_at)),
        account,
        settings,
    );
    grace_minutes(announced, settings.notify_before_minutes, now)
}

/// The oldest delivery among `rows` whose kind announces the stop.
fn oldest_announcement(
    rows: impl IntoIterator<Item = (NoticeKind, Option<DateTime<Utc>>)>,
    account: &Account,
    settings: &CreditSettings,
) -> Option<DateTime<Utc>> {
    rows.into_iter()
        .filter(|(kind, _)| announces_the_stop(kind, account, settings))
        .filter_map(|(_, delivered)| delivered)
        .min()
}

/// Minutes left before relays may stop: the lead, less the whole minutes since the
/// stop was announced, floored at 0. With no announcement yet the message being
/// written is the announcement, so the whole lead is left.
fn grace_minutes(announced: Option<DateTime<Utc>>, lead: u32, now: DateTime<Utc>) -> u32 {
    match announced {
        None => lead,
        Some(at) => {
            let elapsed = (now - at).num_minutes().max(0);
            lead.saturating_sub(u32::try_from(elapsed).unwrap_or(u32::MAX))
        }
    }
}

type OpenRecord = (i64, String, Option<DateTime<Utc>>);

async fn read_open(pool: &PgPool, user_id: &str) -> Result<Vec<OpenRecord>, String> {
    sqlx::query_as(
        "SELECT id, kind, delivered_at FROM mm_credit_notices
         WHERE user_id = $1 AND cleared_at IS NULL ORDER BY id",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("credit notices: read open notices: {e}"))
}

async fn mark_delivered(pool: &PgPool, id: i64, now: DateTime<Utc>) -> Result<(), String> {
    sqlx::query(
        "UPDATE mm_credit_notices SET delivered_at = $2 WHERE id = $1 AND delivered_at IS NULL",
    )
    .bind(id)
    .bind(now)
    .execute(pool)
    .await
    .map(|_| ())
    .map_err(|e| format!("credit notices: record a delivery: {e}"))
}

/// Store the text an undelivered row is about to be re-sent with, and the position it
/// was written for.
async fn reword(pool: &PgPool, id: i64, message: &str, position_minor: i64) -> Result<(), String> {
    sqlx::query(
        "UPDATE mm_credit_notices SET message = $2, position_minor = $3
         WHERE id = $1 AND delivered_at IS NULL",
    )
    .bind(id)
    .bind(message)
    .bind(position_minor)
    .execute(pool)
    .await
    .map(|_| ())
    .map_err(|e| format!("credit notices: reword a notice: {e}"))
}

/// Close an open row; `false` when it was closed already.
async fn close(pool: &PgPool, id: i64, now: DateTime<Utc>) -> Result<bool, String> {
    sqlx::query("UPDATE mm_credit_notices SET cleared_at = $2 WHERE id = $1 AND cleared_at IS NULL")
        .bind(id)
        .bind(now)
        .execute(pool)
        .await
        .map(|done| done.rows_affected() > 0)
        .map_err(|e| format!("credit notices: close a notice: {e}"))
}

/// Close every open notice of every user; returns how many were closed.
///
/// The low-balance loop calls this on each tick while the rules are not in force
/// (billing off, or mode observe): whatever those notices announced was lifted
/// without a word, so none of them may stand as "the announcement" when the rules
/// come back. The next notice pass then warns afresh and the lead runs from that new
/// warning. While the rules are in force [`notice_pass`] owns the rows, and this
/// must not run.
pub async fn close_all_open(pool: &PgPool, now: DateTime<Utc>) -> Result<u64, String> {
    sqlx::query("UPDATE mm_credit_notices SET cleared_at = $1 WHERE cleared_at IS NULL")
        .bind(now)
        .execute(pool)
        .await
        .map(|done| done.rows_affected())
        .map_err(|e| format!("credit notices: close every open notice: {e}"))
}

/// Open a row for `key`; `None` when the user already has an open one.
async fn insert_open(
    pool: &PgPool,
    user_id: &str,
    key: &str,
    message: &str,
    position_minor: i64,
    now: DateTime<Utc>,
) -> Result<Option<i64>, String> {
    sqlx::query_scalar(
        "INSERT INTO mm_credit_notices (user_id, kind, message, position_minor, created_at)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (user_id, kind) WHERE cleared_at IS NULL DO NOTHING
         RETURNING id",
    )
    .bind(user_id)
    .bind(key)
    .bind(message)
    .bind(position_minor)
    .bind(now)
    .fetch_optional(pool)
    .await
    .map_err(|e| format!("credit notices: open a notice: {e}"))
}

/// Record a restored message that was accepted: already delivered and closed.
async fn insert_restored(
    pool: &PgPool,
    user_id: &str,
    message: &str,
    position_minor: i64,
    now: DateTime<Utc>,
) -> Result<(), String> {
    sqlx::query(
        "INSERT INTO mm_credit_notices
             (user_id, kind, message, position_minor, created_at, delivered_at, cleared_at)
         VALUES ($1, 'restored', $2, $3, $4, $4, $4)",
    )
    .bind(user_id)
    .bind(message)
    .bind(position_minor)
    .bind(now)
    .execute(pool)
    .await
    .map(|_| ())
    .map_err(|e| format!("credit notices: record the restored message: {e}"))
}

/// An amount for a message: whole units, two decimals and the currency code in upper
/// case, `-` in front when below zero. `money(-320, "eur") == "-3.20 EUR"`.
pub fn money(minor: i64, currency: &str) -> String {
    let sign = if minor < 0 { "-" } else { "" };
    let abs = minor.unsigned_abs();
    format!(
        "{sign}{}.{:02} {}",
        abs / 100,
        abs % 100,
        currency.to_uppercase()
    )
}

/// The text of a notice of `kind` for this account.
///
/// `grace_minutes` is used only by `allowance_ended`: how long until relay delivery
/// stops. The minutes in the two time warnings are always known while those kinds are
/// in force; should one be written without a known time, it says the lead.
pub fn notice_text(
    kind: &NoticeKind,
    quote: &AccountQuote,
    settings: &CreditSettings,
    grace_minutes: u32,
) -> String {
    let account = &quote.account;
    let position = account.position_minor;
    let burn = quote.burn_minor_per_hour;
    let bal = money(position, &quote.currency);
    let lead = settings.notify_before_minutes;
    match *kind {
        NoticeKind::AtBalance(x) => format!(
            "Your MatrixMedia balance has fallen below {}: it is now {bal}.",
            money(x, &quote.currency)
        ),
        NoticeKind::LowTime => {
            let lasts = about_minutes(minutes_until(position, burn).unwrap_or(lead), " more");
            format!(
                "Your MatrixMedia credits are running low: at the current rate your balance \
                 of {bal} lasts {lasts}. When credits run out a live stream is \
                 not ended, but it may lose its relay servers and you may be unable to start \
                 a new one. Add credits to avoid this."
            )
        }
        NoticeKind::BelowZero if account.keep_active => format!(
            "Your MatrixMedia balance is below zero ({bal}). Your account is set to stay \
             active, so your streams carry on and you can still start new ones."
        ),
        NoticeKind::BelowZero => format!(
            "Your MatrixMedia balance is below zero ({bal}). Your live stream carries on. \
             You cannot start a new stream until the balance is back to zero or above."
        ),
        NoticeKind::AllowanceTime => {
            let n = floor_minor(account, settings)
                .and_then(|floor| minutes_until(position.saturating_add(floor), burn))
                .unwrap_or(lead);
            let within = about_minutes(n, "");
            format!(
                "Your MatrixMedia balance is {bal}. At the current rate, in {within} \
                 delivery through relay servers stops and your stream continues from the \
                 main server. It is not ended. Add credits to avoid this."
            )
        }
        NoticeKind::AllowanceEnded => {
            let when = if grace_minutes == 0 {
                "within a minute".to_owned()
            } else {
                format!("in {}", about_minutes(grace_minutes, ""))
            };
            format!(
                "Your MatrixMedia balance ({bal}) has reached the end of its allowance. \
                 Delivery through relay servers stops {when}; your stream continues from the \
                 main server and is not ended. While the balance is below zero you cannot \
                 start a new stream."
            )
        }
    }
}

/// A minute count as the texts say it: "about 15{more} minutes", "about 1{more}
/// minute", and "less than a minute" for 0. The one place the wording lives, so the
/// three texts that count minutes cannot drift apart.
fn about_minutes(n: u32, more: &str) -> String {
    match n {
        0 => "less than a minute".to_owned(),
        1 => format!("about 1{more} minute"),
        n => format!("about {n}{more} minutes"),
    }
}

/// The message sent once when a top-up lifts the restrictions.
///
/// Sent on the first pass the balance is positive, a few minutes before the
/// low-balance loop's dwell gives relays back, so it says relays return shortly.
pub fn restored_text(quote: &AccountQuote) -> String {
    format!(
        "Your MatrixMedia balance is {}. The restrictions on your account have been lifted. \
         If your stream was moved off relay servers, they are used again within a few minutes.",
        money(quote.account.position_minor, &quote.currency)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> CreditSettings {
        CreditSettings {
            notify_before_minutes: 15,
            notify_at_minor: vec![500],
            minus_allowance_minor: 200,
            keep_active_threshold_minor: None,
        }
    }

    fn quote(position_minor: i64, burn_minor_per_hour: i64) -> AccountQuote {
        AccountQuote {
            account: Account {
                position_minor,
                keep_active: false,
                allowance_minor: None,
            },
            currency: "eur".to_owned(),
            ledger_minor: position_minor,
            owed_minor: 0,
            accruing_minor: 0,
            burn_minor_per_hour,
            relay_hour_price_minor: Some(1200),
        }
    }

    #[test]
    fn money_has_two_decimals_and_an_upper_case_code() {
        for (minor, currency, want) in [
            (-320, "eur", "-3.20 EUR"),
            (5, "usd", "0.05 USD"),
            (-5, "eur", "-0.05 EUR"),
            (120000, "eur", "1200.00 EUR"),
            (0, "eur", "0.00 EUR"),
            (100, "EUR", "1.00 EUR"),
            (i64::MIN, "eur", "-92233720368547758.08 EUR"),
        ] {
            assert_eq!(money(minor, currency), want, "money({minor}, {currency})");
        }
    }

    #[test]
    fn the_end_of_allowance_text_says_when() {
        let q = quote(-200, 1200);
        let later = notice_text(&NoticeKind::AllowanceEnded, &q, &settings(), 15);
        let now = notice_text(&NoticeKind::AllowanceEnded, &q, &settings(), 0);
        assert!(later.contains("in about 15 minutes"), "{later}");
        assert!(now.contains("within a minute"), "{now}");
        for text in [&later, &now] {
            assert!(text.contains("is not ended"), "{text}");
            assert!(text.contains("(-2.00 EUR)"), "{text}");
        }
        assert_eq!(
            now,
            "Your MatrixMedia balance (-2.00 EUR) has reached the end of its allowance. \
             Delivery through relay servers stops within a minute; your stream continues \
             from the main server and is not ended. While the balance is below zero you \
             cannot start a new stream."
        );
    }

    #[test]
    fn each_text_is_the_agreed_copy() {
        let s = settings();
        assert_eq!(
            notice_text(&NoticeKind::AtBalance(500), &quote(320, 0), &s, 15),
            "Your MatrixMedia balance has fallen below 5.00 EUR: it is now 3.20 EUR."
        );
        // 300 at 1200 an hour: 15 minutes.
        assert_eq!(
            notice_text(&NoticeKind::LowTime, &quote(300, 1200), &s, 15),
            "Your MatrixMedia credits are running low: at the current rate your balance of \
             3.00 EUR lasts about 15 more minutes. When credits run out a live stream is not \
             ended, but it may lose its relay servers and you may be unable to start a new \
             one. Add credits to avoid this."
        );
        assert_eq!(
            notice_text(&NoticeKind::BelowZero, &quote(-50, 0), &s, 15),
            "Your MatrixMedia balance is below zero (-0.50 EUR). Your live stream carries on. \
             You cannot start a new stream until the balance is back to zero or above."
        );
        let mut keep = quote(-50, 0);
        keep.account.keep_active = true;
        assert_eq!(
            notice_text(&NoticeKind::BelowZero, &keep, &s, 15),
            "Your MatrixMedia balance is below zero (-0.50 EUR). Your account is set to stay \
             active, so your streams carry on and you can still start new ones."
        );
        // 150 above the floor of 200 at 1200 an hour: 7 minutes.
        assert_eq!(
            notice_text(&NoticeKind::AllowanceTime, &quote(-50, 1200), &s, 15),
            "Your MatrixMedia balance is -0.50 EUR. At the current rate, in about 7 minutes \
             delivery through relay servers stops and your stream continues from the main \
             server. It is not ended. Add credits to avoid this."
        );
        // The streamer's own allowance sets the floor the minutes count to: 50 left is 2.
        let mut own = quote(-50, 1200);
        own.account.allowance_minor = Some(100);
        assert!(
            notice_text(&NoticeKind::AllowanceTime, &own, &s, 15).contains("in about 2 minutes"),
        );
        assert_eq!(
            restored_text(&quote(500, 0)),
            "Your MatrixMedia balance is 5.00 EUR. The restrictions on your account have been \
             lifted. If your stream was moved off relay servers, they are used again within a \
             few minutes."
        );
    }

    #[test]
    fn minute_counts_of_one_and_zero_read_naturally() {
        let s = settings();
        let low = |position: i64| notice_text(&NoticeKind::LowTime, &quote(position, 1200), &s, 15);
        let allowance = |position: i64, burn: i64| {
            notice_text(&NoticeKind::AllowanceTime, &quote(position, burn), &s, 15)
        };
        let ended =
            |grace: u32| notice_text(&NoticeKind::AllowanceEnded, &quote(-200, 1200), &s, grace);
        // At 1200 an hour, 20 minor units is a minute; the floor is 200 below zero.
        let cases = [
            (low(300), "lasts about 15 more minutes."),
            (low(20), "lasts about 1 more minute."),
            (low(10), "lasts less than a minute."),
            (
                allowance(-50, 600),
                "in about 15 minutes delivery through relay servers stops",
            ),
            (
                allowance(-180, 1200),
                "in about 1 minute delivery through relay servers stops",
            ),
            (
                allowance(-190, 1200),
                "in less than a minute delivery through relay servers stops",
            ),
            (
                ended(15),
                "Delivery through relay servers stops in about 15 minutes;",
            ),
            (
                ended(1),
                "Delivery through relay servers stops in about 1 minute;",
            ),
            (
                ended(0),
                "Delivery through relay servers stops within a minute;",
            ),
        ];
        for (text, phrase) in &cases {
            assert!(text.contains(phrase), "{phrase:?} not in {text:?}");
            assert!(!text.contains("1 minutes"), "{text}");
            assert!(!text.contains(" 0 minute"), "{text}");
        }
    }

    #[test]
    fn the_grace_counts_down_from_the_announcement() {
        let now = DateTime::<Utc>::from_timestamp(1_800_000_000, 0).unwrap();
        let ago = |secs: i64| Some(now - chrono::Duration::seconds(secs));
        for (announced, want) in [
            (None, 15),
            (ago(0), 15),
            (ago(59), 15),
            (ago(60), 14),
            (ago(5 * 60 + 30), 10),
            (ago(15 * 60), 0),
            (ago(40 * 60), 0),
            (ago(-120), 15), // an announcement stamped in the future leaves the whole lead
        ] {
            assert_eq!(grace_minutes(announced, 15, now), want, "{announced:?}");
        }
    }

    #[tokio::test]
    async fn the_recording_notifier_keeps_what_it_accepted() {
        let n = RecordingNotifier::default();
        n.send("@alice:example.org", "one").await.expect("accepted");
        n.failing.store(true, Ordering::SeqCst);
        assert!(n.send("@alice:example.org", "two").await.is_err());
        assert_eq!(
            *n.sent.lock().unwrap(),
            vec![("@alice:example.org".to_owned(), "one".to_owned())]
        );
    }
}
