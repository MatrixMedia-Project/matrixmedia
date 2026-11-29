//! The low-balance ladder (WS-D, design §17.4; media path module 2).
//!
//! Once a tick this evaluates every live stream against its host's prepaid account,
//! remembers the rung, writes the statement of reasons CR-604 requires, and —
//! depending on the mode — applies it.
//!
//! ## The policy
//!
//! - A live stream is **never ended** for balance reasons, and a recording is never
//!   stopped or refused for balance reasons.
//! - An account's standing comes from the credit rules ([`mm_core::fleet::credit`]),
//!   fed by one quote per account per tick ([`CreditSource`]); the standing picks the
//!   rung ([`step_for`]).
//! - Warnings go out once per threshold through [`notice_pass`], once per account per
//!   tick, before any of its streams is evaluated.
//! - Relay delivery for a stream is stopped only when its host's account is at the end
//!   of its allowance **and** a notice announcing the stop was delivered **and** the
//!   notice lead time has passed since. Until then the stream waits
//!   ([`LadderReport::waiting_for_notice`]).
//! - With billing off nobody is judged, and whatever was applied earlier is lifted.
//! - While the rules are not in force (billing off, or mode observe) every open credit
//!   notice is closed each tick, so an announcement made before can never count as the
//!   warning for a stop once the rules are back.
//! - A host with no account, or an account that cannot be priced, is never demoted and
//!   never warned: its streams with nothing in force are skipped, and anything in force
//!   is lifted after the usual dwell.
//! - The stop marker never outlives its reason: whenever relay delivery is stopped for
//!   a stream and nothing calls for the drain (waiting for the notice does not count
//!   as nothing), `resume_relays` runs, whatever the recorded rung (a drain can mark
//!   the stream and still fail).
//! - What to apply is decided in one pure function, [`decide`].
//!
//! ## What each rung does
//!
//! | Rung | Effect |
//! |---|---|
//! | `StopProvisioning` | The account is at or below zero; no effect on the stream. Pool relays are still added for it; whether a new stream may start is the go-live gate's decision, from the account |
//! | `ReduceQuality` | None. No longer entered; kept so rows written under the earlier rule parse |
//! | `DrainToOrigin` | Relay delivery stops for this stream (`drain_to_origin`) and it continues from the core; viewers on relays reconnect. Undone by `resume_relays` |
//! | `EndWithSlate`, `Overrun` | Nothing reaches them: no standing maps to them and every mode caps at `DrainToOrigin` |
//!
//! ## One instance
//!
//! The loop assumes one server instance runs it: with two, a notice can be sent twice
//! and the recovery dwell is counted twice as fast. Nothing worse: the relay-stop
//! marker, the write-off and the admin writes are safe with several instances.
//!
//! ## Observe
//!
//! The default [`LadderMode`] records what the rules decide and applies nothing: no
//! notice is sent, nothing is refused or moved, and anything applied earlier is
//! lifted.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use mm_core::fleet::credit::{relays_may_stop, standing, CreditSettings};
use mm_core::fleet::ladder::{next_step, step_for, DemotionStep, LadderPolicy};
/// Defined in `mm-core` beside [`DemotionStep`] so configuration and this loop share
/// one type. There used to be a mirror of it in `config.rs` with a comment claiming a
/// test kept the two in step; no such test existed. One type needs no such test.
pub use mm_core::fleet::ladder::LadderMode;
use mm_db::ladder_db::{DemotionEvent, Evaluation, EventKind, LiveBroadcast, PgLadderDb};
use sqlx::PgPool;

use crate::credit_notices::{close_all_open, notice_pass, CreditNotifier};
use crate::credit_source::{AccountQuote, CreditSource};
use crate::relay_stop::stopped_streams;

/// The side effects a rung can have. Behind a trait so this crate does not depend on
/// the API layer, and so a test can assert what was asked for without a switch, an
/// SFU or a Matrix homeserver.
#[async_trait::async_trait]
pub trait LadderActuator: Send + Sync {
    /// Stop an in-progress recording. **Not called by the loop**: a recording is never
    /// stopped for balance reasons.
    async fn stop_recording(&self, broadcast_id: &str) -> Result<(), String>;

    /// Stop relay delivery for this broadcast; it continues from the core.
    ///
    /// A reconnect for viewers on relays, not FR-502's make-before-break.
    async fn drain_to_origin(&self, broadcast_id: &str) -> Result<(), String>;

    /// Undo [`Self::drain_to_origin`]: the broadcast may use relays again, in the media
    /// path state it started in.
    async fn resume_relays(&self, broadcast_id: &str) -> Result<(), String>;

    /// End the broadcast, showing viewers the statement rather than a black screen.
    /// Nothing in the loop reaches it: a live stream is never ended for balance
    /// reasons.
    async fn end_with_slate(&self, broadcast_id: &str, statement: &str) -> Result<(), String>;
}

/// Records what it was asked to do and does none of it.
///
/// Used by tests. It is a real implementation rather than an
/// `Option<&dyn LadderActuator>` so that "the mode forbade it" and "there is no
/// actuator wired" cannot be confused at the call site.
#[derive(Debug, Default)]
pub struct RecordingActuator {
    pub calls: std::sync::Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl LadderActuator for RecordingActuator {
    async fn stop_recording(&self, broadcast_id: &str) -> Result<(), String> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("stop_recording:{broadcast_id}"));
        Ok(())
    }
    async fn drain_to_origin(&self, broadcast_id: &str) -> Result<(), String> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("drain_to_origin:{broadcast_id}"));
        Ok(())
    }
    async fn resume_relays(&self, broadcast_id: &str) -> Result<(), String> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("resume_relays:{broadcast_id}"));
        Ok(())
    }
    async fn end_with_slate(&self, broadcast_id: &str, _statement: &str) -> Result<(), String> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("end_with_slate:{broadcast_id}"));
        Ok(())
    }
}

/// What a tick works with.
pub struct LadderContext<'a> {
    pub db: &'a PgLadderDb,
    /// Where the credit notices are kept (`mm_credit_notices`).
    pub notices: &'a PgPool,
    pub credits: &'a dyn CreditSource,
    pub actuator: &'a dyn LadderActuator,
    pub notifier: &'a dyn CreditNotifier,
}

/// The settings a tick runs under. Built every tick, so the credit settings are the
/// live ones.
#[derive(Debug, Clone)]
pub struct LadderRules {
    pub billing_enabled: bool,
    pub mode: LadderMode,
    pub settings: CreditSettings,
    pub policy: LadderPolicy,
    /// Live broadcasts read per page.
    pub page_size: i64,
}

/// What one pass of the ladder did.
#[derive(Debug, Default)]
pub struct LadderReport {
    /// Live broadcasts met in a tick with billing on (whatever became of them).
    pub evaluated: usize,
    /// Broadcasts whose TARGET rung changed, as `(broadcast, from, to)`.
    pub moved: Vec<(String, DemotionStep, DemotionStep)>,
    /// Broadcasts whose APPLIED rung changed — a restriction took effect or was
    /// lifted — as `(broadcast, from, to)`.
    pub applied: Vec<(String, DemotionStep, DemotionStep)>,
    /// Broadcasts targeted for a rung the mode will not apply, with the target.
    /// Reported every tick they remain so, not only when they arrive.
    pub withheld: Vec<(String, DemotionStep)>,
    /// Broadcasts whose host's account could not be priced, with why. Nothing new is
    /// imposed on them; anything in force is lifted after the dwell.
    pub unpriceable: Vec<(String, String)>,
    /// Live broadcasts whose host has no account. Nothing is imposed on them; anything
    /// in force is lifted after the dwell.
    pub not_on_credits: usize,
    /// Credit notices sent, as `(user, kind key)`.
    pub notices_sent: Vec<(String, String)>,
    /// Credit notices that could not be sent, or a notice pass that failed, as
    /// `(user, why)`. Nothing such a notice would announce is applied meanwhile.
    pub notice_failures: Vec<(String, String)>,
    /// Broadcasts whose relay delivery is due to stop but waits for the notice
    /// announcing it to be delivered and the lead to pass.
    pub waiting_for_notice: Vec<String>,
    /// Actuations that were attempted and failed. The applied rung does not move,
    /// so the next tick tries again.
    pub actuation_failures: Vec<(String, String)>,
}

/// The sentence every statement ends with: the figures it turns on.
fn balance_sentence(balance_minor: i64, burn_minor_per_hour: i64) -> String {
    format!(
        "Your balance is {balance_minor} and your streams currently cost about \
         {burn_minor_per_hour} an hour (in minor currency units)."
    )
}

/// The statement of reasons for a transition, addressed to the broadcaster.
///
/// Written here rather than at the point of each actuation so that every rung
/// produces one — CR-604 has no exceptions, and a `match` with a missing arm is how
/// an exception gets created by accident. A lift that is not the account's recovery
/// has its own text: see [`lift_statement_for`].
///
/// `balance_minor` is the account's position, `burn_minor_per_hour` what its streams
/// cost per hour at the current rate.
pub fn statement_for(step: DemotionStep, balance_minor: i64, burn_minor_per_hour: i64) -> String {
    let action = match step {
        DemotionStep::Healthy => {
            "Your balance covers your streams again, and the restrictions on this stream \
             have been lifted."
        }
        DemotionStep::StopProvisioning => {
            "Your balance is at or below zero. This stream carries on. You cannot start \
             a new stream until the balance is back to zero or above. Adding credits \
             restores normal service."
        }
        DemotionStep::ReduceQuality => {
            "This stream carries on unchanged, and no additional streaming capacity is \
             added for it. Adding credits restores normal service."
        }
        DemotionStep::DrainToOrigin => {
            "Your balance has reached the end of its allowance. Delivery through relay \
             servers has stopped for this stream and it continues from the main server; \
             viewers on relay servers reconnect, which may interrupt their playback for \
             a moment. The stream is not ended. Adding credits restores normal service."
        }
        DemotionStep::EndWithSlate => {
            "This broadcast has been ended because the balance available for it has \
             run out. Viewers were shown a notice rather than losing the stream \
             without explanation."
        }
        DemotionStep::Overrun => {
            "This broadcast has ended with an outstanding balance. No further \
             service is affected; the amount remains payable."
        }
    };
    format!("{action} {}", balance_sentence(balance_minor, burn_minor_per_hour))
}

/// Why a restriction is being lifted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiftCause {
    /// The account's own quote now calls for the milder rung, and its position is
    /// above zero.
    Recovery,
    /// Anything else: billing off, mode observe, no account, an account that cannot be
    /// priced, or a quote whose position is not above zero (a keep-active flag set on
    /// an account in debt, say). The balance has not been judged to cover anything.
    Release,
}

/// The statement for a lift to `to`. A recovery says what the rung it lands on means;
/// any other lift says only that the restrictions are lifted.
pub fn lift_statement_for(
    to: DemotionStep,
    cause: LiftCause,
    balance_minor: i64,
    burn_minor_per_hour: i64,
) -> String {
    match cause {
        LiftCause::Recovery => statement_for(to, balance_minor, burn_minor_per_hour),
        LiftCause::Release => format!(
            "The restrictions on this stream have been lifted. {}",
            balance_sentence(balance_minor, burn_minor_per_hour)
        ),
    }
}

/// What one evaluation decides for one stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decision {
    /// The rung the loop tries to have applied after this tick.
    pub want: DemotionStep,
    /// The notice gate held a drain back: the stream waits for its notice.
    pub waiting_for_notice: bool,
    /// Relay delivery must be resumed: it is (or may be) stopped and nothing calls for
    /// the drain. Waiting for the notice does not count as nothing.
    pub resume_relays: bool,
}

/// The one place the loop decides what to apply. Pure, so every combination can be
/// enumerated without a database.
///
/// - `target`: the rung after hysteresis; `computed`: what this evaluation's standing
///   calls for; `applied`: what is recorded as in force.
/// - `may_stop`: a delivered notice announced the stop at least the lead ago.
/// - `marker_set`: relay delivery is stopped for the stream (its marker is set) or is
///   recorded as stopped.
///
/// In order:
/// 1. `want` starts at the mode's cap of `target`.
/// 2. When that imposes more than is applied, it is capped by the mode's cap of
///    `computed` (never below `applied`): the dwell holds a restriction already in
///    force while a recovery proves itself, it never puts a new one in place.
/// 3. The notice gate: a drain not yet applied is held back to `StopProvisioning`
///    unless `may_stop`; the stream is then waiting for its notice.
/// 4. Relay delivery is resumed whenever it is stopped and nothing calls for the drain
///    — judged on `want` BEFORE the notice gate, whatever the recorded rung. The marker
///    never outlives its reason, and a marked stream whose drain is still called for
///    keeps it on a tick where the gate holds (its notice pass failed, say): the marker
///    is only ever set by a drain that passed the gate.
pub fn decide(
    target: DemotionStep,
    computed: DemotionStep,
    applied: DemotionStep,
    mode: LadderMode,
    may_stop: bool,
    marker_set: bool,
) -> Decision {
    let mut before_gate = mode.cap(target);
    if before_gate > applied {
        before_gate = before_gate.min(mode.cap(computed)).max(applied);
    }
    let mut want = before_gate;
    let mut waiting_for_notice = false;
    if want.drains_fanout() && !applied.drains_fanout() && !may_stop {
        want = want.min(DemotionStep::StopProvisioning);
        waiting_for_notice = true;
    }
    Decision {
        want,
        waiting_for_notice,
        resume_relays: marker_set && !before_gate.drains_fanout(),
    }
}

/// What one tick knows about a host, settled the first time the host is met.
enum HostVerdict {
    /// No account: nothing new is imposed.
    NotOnCredits,
    /// The account could not be priced: nothing new is imposed.
    Unpriceable(String),
    Priced(PricedHost),
}

struct PricedHost {
    quote: AccountQuote,
    /// Seconds since the stop of relay delivery was announced in a delivered notice;
    /// `None` when it was not (in observe mode, or when the notice pass failed, too).
    secs_since_the_stop_was_announced: Option<u64>,
    /// The notice pass reports a delivered open notice and no failure, so a
    /// restriction applied now has had its statement of reasons delivered first.
    notice_delivered: bool,
}

/// What a stream is evaluated on.
enum Basis<'a> {
    /// The host's quote of this tick.
    Quoted(&'a PricedHost),
    /// The host has no account or cannot be priced. Its streams with nothing applied
    /// and relays not stopped are skipped; the rest are evaluated as if healthy,
    /// through the dwell, so what is in force is lifted and nothing new is imposed.
    Unjudged,
}

/// The live streams whose relay delivery is stopped, read once per tick. A failed
/// read is reported and treated as "none": the next tick reads again.
async fn read_stopped(ctx: &LadderContext<'_>, report: &mut LadderReport) -> HashSet<String> {
    match stopped_streams(ctx.notices).await {
        Ok(set) => set,
        Err(e) => {
            report.actuation_failures.push((
                "(relay markers)".to_owned(),
                format!("reading the streams whose relays are stopped failed: {e}"),
            ));
            HashSet::new()
        }
    }
}

/// The rules are not in force (billing off, or mode observe): every open notice is
/// closed, so an announcement from before can never count once they are back. A failure
/// is reported and the tick carries on; the next tick tries again.
async fn close_notices_while_off(
    ctx: &LadderContext<'_>,
    report: &mut LadderReport,
    now: DateTime<Utc>,
) {
    if let Err(e) = close_all_open(ctx.notices, now).await {
        report
            .actuation_failures
            .push(("(credit notices)".to_owned(), e));
    }
}

/// Evaluate every live broadcast and act according to `rules`.
///
/// Every live broadcast, every tick: the list is walked in pages of `page_size`
/// rather than truncated to one page. A host is quoted, and has its notice pass, once
/// per tick however many live streams it has and on however many pages they fall.
///
/// One broadcast's failure never stops the others: a quote that cannot be obtained,
/// a database error on one row, or an actuator that refuses are all per-broadcast
/// outcomes.
pub async fn ladder_tick(
    ctx: &LadderContext<'_>,
    rules: &LadderRules,
    now: DateTime<Utc>,
) -> Result<LadderReport, String> {
    let mut report = LadderReport::default();
    let stopped = read_stopped(ctx, &mut report).await;
    if !rules.billing_enabled || rules.mode == LadderMode::Observe {
        close_notices_while_off(ctx, &mut report, now).await;
    }
    if !rules.billing_enabled {
        lift_everything(ctx, rules.page_size, &stopped, &mut report, now).await?;
        return Ok(report);
    }

    let mut hosts: HashMap<String, HostVerdict> = HashMap::new();
    let mut after: Option<String> = None;
    loop {
        let page = ctx
            .db
            .live_broadcasts_after(after.as_deref(), rules.page_size.max(1))
            .await
            .map_err(|e| format!("listing live broadcasts failed: {e}"))?;
        let Some(last) = page.last() else { break };
        after = Some(last.broadcast_id.clone());

        for bc in page {
            report.evaluated += 1;
            if !hosts.contains_key(&bc.user_id) {
                let verdict = assess_host(ctx, rules, &bc.user_id, now, &mut report).await;
                hosts.insert(bc.user_id.clone(), verdict);
            }
            let marker = stopped.contains(&bc.broadcast_id);
            let basis = match &hosts[&bc.user_id] {
                HostVerdict::NotOnCredits => {
                    report.not_on_credits += 1;
                    Basis::Unjudged
                }
                HostVerdict::Unpriceable(why) => {
                    report.unpriceable.push((bc.broadcast_id.clone(), why.clone()));
                    Basis::Unjudged
                }
                HostVerdict::Priced(host) => Basis::Quoted(host),
            };
            evaluate_one(ctx, rules, basis, marker, &bc, now, &mut report).await;
        }
    }

    Ok(report)
}

/// Quote the host and, unless in observe mode, run its notice pass.
async fn assess_host(
    ctx: &LadderContext<'_>,
    rules: &LadderRules,
    user_id: &str,
    now: DateTime<Utc>,
    report: &mut LadderReport,
) -> HostVerdict {
    // 🔴 An account we cannot price is never demoted: nothing new is imposed on it.
    //
    // The planner's version of this decision goes the other way — a quote it cannot
    // get blocks provisioning (FR-308b) — and that asymmetry is deliberate. There,
    // the cautious answer is "do not spend". Here, it is "do not degrade someone's
    // live broadcast because our rate card is missing".
    let quote = match ctx.credits.quote(user_id, now).await {
        Ok(Some(q)) => q,
        Ok(None) => return HostVerdict::NotOnCredits,
        Err(e) => return HostVerdict::Unpriceable(e),
    };

    if rules.mode == LadderMode::Observe {
        return HostVerdict::Priced(PricedHost {
            quote,
            secs_since_the_stop_was_announced: None,
            notice_delivered: false,
        });
    }

    match notice_pass(ctx.notices, ctx.notifier, user_id, &quote, &rules.settings, now).await {
        Ok(pass) => {
            report
                .notices_sent
                .extend(pass.sent.iter().map(|kind| (user_id.to_owned(), kind.clone())));
            let notice_delivered = pass.delivered_open && pass.failed.is_none();
            if let Some(why) = pass.failed {
                report.notice_failures.push((user_id.to_owned(), why));
            }
            let secs = pass
                .stop_announced_at
                .map(|at| u64::try_from((now - at).num_seconds().max(0)).unwrap_or(0));
            HostVerdict::Priced(PricedHost {
                quote,
                secs_since_the_stop_was_announced: secs,
                notice_delivered,
            })
        }
        // A database error: treated like a delivery that failed. Nothing counts as
        // announced, so nothing is stopped this tick.
        Err(why) => {
            report.notice_failures.push((user_id.to_owned(), why));
            HostVerdict::Priced(PricedHost {
                quote,
                secs_since_the_stop_was_announced: None,
                notice_delivered: false,
            })
        }
    }
}

async fn evaluate_one(
    ctx: &LadderContext<'_>,
    rules: &LadderRules,
    basis: Basis<'_>,
    marker: bool,
    bc: &LiveBroadcast,
    now: DateTime<Utc>,
    report: &mut LadderReport,
) {
    let id = bc.broadcast_id.clone();

    // One read: the rungs and the streak are one row and must come from the same one.
    let persisted = match ctx.db.state(&id).await {
        Ok(s) => s,
        Err(e) => {
            report.unpriceable.push((id, format!("reading the rung failed: {e}")));
            return;
        }
    };
    // An unrecognised rung string reads as Healthy — the mild direction. The next
    // evaluation re-derives the true target and demotes at once if it should; reading
    // it as severe would act on a broadcast because of a corrupt column.
    let target_before = persisted
        .as_ref()
        .and_then(|s| DemotionStep::parse(&s.target_step))
        .unwrap_or(DemotionStep::Healthy);
    let applied_before = persisted
        .as_ref()
        .and_then(|s| DemotionStep::parse(&s.applied_step))
        .unwrap_or(DemotionStep::Healthy);
    let streak = persisted
        .as_ref()
        .map(|s| s.milder_streak.max(0) as u32)
        .unwrap_or(0);

    // What the stream is judged on. An unjudged host's stream with nothing in force is
    // left alone; otherwise it is evaluated as healthy on the figures last recorded
    // (0 with no row), with nothing announced.
    let (computed, position, burn, may_stop, notice_delivered, cause) = match basis {
        Basis::Quoted(host) => (
            step_for(standing(&host.quote.account, &rules.settings)),
            host.quote.account.position_minor,
            host.quote.burn_minor_per_hour,
            relays_may_stop(
                host.secs_since_the_stop_was_announced,
                rules.settings.notify_before_minutes,
            ),
            host.notice_delivered,
            // A recovery only when the balance is above zero: a lift for an account in
            // debt (a keep-active flag set on it, say) does not cover anything.
            if rules.mode != LadderMode::Observe && host.quote.account.position_minor > 0 {
                LiftCause::Recovery
            } else {
                LiftCause::Release
            },
        ),
        Basis::Unjudged => {
            if applied_before == DemotionStep::Healthy && !marker {
                return;
            }
            let (balance, burn) = persisted
                .as_ref()
                .map(|s| (s.balance_minor, s.projected_cost_minor))
                .unwrap_or((0, 0));
            (DemotionStep::Healthy, balance, burn, false, false, LiftCause::Release)
        }
    };

    // Every broadcast on this list is live by the query's own predicate, so no
    // programme here has ended, whatever a row from the earlier rule says.
    let transition = next_step(target_before, computed, streak, false, &rules.policy);
    let target = transition.step;

    // Worked out every tick, not only when the target moves: that is what makes a mode
    // switch take effect and what retries a failed actuation. Relay delivery counts as
    // stopped when the marker is set or the recorded rung drained.
    let d = decide(
        target,
        computed,
        applied_before,
        rules.mode,
        may_stop,
        marker || applied_before.drains_fanout(),
    );
    let want = d.want;
    if d.waiting_for_notice {
        report.waiting_for_notice.push(id.clone());
    }

    let mut applied = applied_before;
    let mut events = Vec::new();

    if transition.moved {
        events.push(DemotionEvent {
            kind: EventKind::Decision,
            from_step: target_before.as_str().to_string(),
            to_step: target.as_str().to_string(),
            statement: if target < target_before {
                lift_statement_for(target, cause, position, burn)
            } else {
                statement_for(target, position, burn)
            },
            delivered_at: None,
        });
        report.moved.push((id.clone(), target_before, target));
    }

    if want > applied_before {
        // ORDER: act, then record. Recording first would leave a row claiming a
        // restriction that then failed to apply. Acting first means a crash between
        // the two leaves the effect applied and unrecorded — and the next tick sees
        // the same gap (or the marker) and acts again, which is harmless because every
        // effect is idempotent.
        let statement = statement_for(want, position, burn);
        let (reached, failure) = actuate(ctx.actuator, applied_before, want, &id, &statement).await;
        if reached > applied_before {
            applied = reached;
            events.push(DemotionEvent {
                kind: EventKind::Applied,
                from_step: applied_before.as_str().to_string(),
                to_step: reached.as_str().to_string(),
                // The statement for what was actually DONE, which on a partial
                // application is less than what was wanted.
                statement: if reached == want {
                    statement
                } else {
                    statement_for(reached, position, burn)
                },
                // Imposing: the credit notice delivered first is its statement of
                // reasons, so it counts as delivered only when this tick's notice pass
                // reports a delivered notice and no failure.
                delivered_at: notice_delivered.then_some(now),
            });
        }
        if let Some(e) = failure {
            report.actuation_failures.push((id.clone(), e));
        }
    }

    // The marker never outlives its reason: resumed whenever relay delivery is stopped
    // and nothing calls for the drain, whatever the recorded rung. A failure is retried
    // next tick by the same rule, the marker still being set.
    let mut resumed = true;
    if d.resume_relays
        && let Err(e) = ctx.actuator.resume_relays(&id).await
    {
        resumed = false;
        report
            .actuation_failures
            .push((id.clone(), format!("resuming relay delivery failed: {e}")));
    }

    if want < applied_before && resumed {
        // Lifting: a top-up after the dwell, a mode that no longer applies it, or a
        // host no longer judged. The applied rung never stays above what is wanted.
        // Never stamped delivered: the loop sends nothing for a lift.
        applied = want;
        events.push(DemotionEvent {
            kind: EventKind::Applied,
            from_step: applied_before.as_str().to_string(),
            to_step: want.as_str().to_string(),
            statement: lift_statement_for(want, cause, position, burn),
            delivered_at: None,
        });
    }

    if applied != applied_before {
        report.applied.push((id.clone(), applied_before, applied));
    }
    if rules.mode != LadderMode::Observe && rules.mode.cap(target) < target {
        report.withheld.push((id.clone(), target));
    }

    let evaluation = Evaluation {
        broadcast_id: id.clone(),
        user_id: bc.user_id.clone(),
        target_step: target.as_str().to_string(),
        applied_step: applied.as_str().to_string(),
        target_changed: transition.moved,
        milder_streak: transition.milder_streak as i32,
        balance_minor: position,
        // The column keeps its V037 name; it now holds the account's burn per hour.
        projected_cost_minor: burn,
        events,
    };
    if let Err(e) = ctx.db.record(&evaluation, now).await {
        report
            .actuation_failures
            .push((id, format!("recording the evaluation failed: {e}")));
    }
}

/// Billing off: nobody is judged, and whatever was applied earlier is lifted.
///
/// For each live broadcast: relay delivery is resumed if its marker is set or its
/// applied rung drained; if its applied rung is above `Healthy`, target and applied are
/// recorded as `Healthy` with one applied event. Nothing is quoted, so the figures are
/// the ones last recorded. Broadcasts with nothing applied and relays not stopped are
/// not touched.
async fn lift_everything(
    ctx: &LadderContext<'_>,
    page_size: i64,
    stopped: &HashSet<String>,
    report: &mut LadderReport,
    now: DateTime<Utc>,
) -> Result<(), String> {
    let mut after: Option<String> = None;
    loop {
        let page = ctx
            .db
            .live_broadcasts_after(after.as_deref(), page_size.max(1))
            .await
            .map_err(|e| format!("listing live broadcasts failed: {e}"))?;
        let Some(last) = page.last() else { break };
        after = Some(last.broadcast_id.clone());

        for bc in page {
            let id = bc.broadcast_id;
            let marker = stopped.contains(&id);
            let state = match ctx.db.state(&id).await {
                Ok(s) => s,
                Err(e) => {
                    report
                        .actuation_failures
                        .push((id.clone(), format!("reading the rung failed: {e}")));
                    None
                }
            };
            let applied_before = state
                .as_ref()
                .and_then(|s| DemotionStep::parse(&s.applied_step))
                .unwrap_or(DemotionStep::Healthy);
            let healthy = DemotionStep::Healthy;
            if (marker || applied_before.drains_fanout())
                && let Err(e) = ctx.actuator.resume_relays(&id).await
            {
                report
                    .actuation_failures
                    .push((id, format!("resuming relay delivery failed: {e}")));
                continue;
            }
            let Some(state) = state else { continue };
            if applied_before == healthy {
                continue;
            }
            let target_before =
                DemotionStep::parse(&state.target_step).unwrap_or(DemotionStep::Healthy);
            let evaluation = Evaluation {
                broadcast_id: id.clone(),
                user_id: bc.user_id,
                target_step: healthy.as_str().to_string(),
                applied_step: healthy.as_str().to_string(),
                target_changed: target_before != healthy,
                milder_streak: 0,
                balance_minor: state.balance_minor,
                projected_cost_minor: state.projected_cost_minor,
                events: vec![DemotionEvent {
                    kind: EventKind::Applied,
                    from_step: applied_before.as_str().to_string(),
                    to_step: healthy.as_str().to_string(),
                    // `projected_cost_minor` holds the burn per hour last recorded.
                    statement: lift_statement_for(
                        healthy,
                        LiftCause::Release,
                        state.balance_minor,
                        state.projected_cost_minor,
                    ),
                    // A lift: never stamped delivered.
                    delivered_at: None,
                }],
            };
            match ctx.db.record(&evaluation, now).await {
                Ok(()) => report.applied.push((id, applied_before, healthy)),
                Err(e) => report
                    .actuation_failures
                    .push((id, format!("recording the evaluation failed: {e}"))),
            }
        }
    }
    Ok(())
}

/// Apply the effects of every rung above `from` up to `to`, in severity order.
///
/// Returns the harshest rung whose effects are **all** in place, and what stopped it
/// short. Progressive rather than all-or-nothing: the first version used `?` across
/// the whole chain, so a failure part-way recorded NOTHING as applied.
///
/// `ReduceQuality` has no effect any more, and a partial application never stops on
/// it: a drain that fails leaves the broadcast on `StopProvisioning`, not on a rung
/// the rules no longer produce.
///
/// When the target is the ending, a lesser effect that fails does not block it. (The
/// loop never asks for the ending any more; the arm stays until the rung is removed.)
async fn actuate(
    actuator: &dyn LadderActuator,
    from: DemotionStep,
    to: DemotionStep,
    broadcast_id: &str,
    statement: &str,
) -> (DemotionStep, Option<String>) {
    let ending = to == DemotionStep::EndWithSlate;
    let mut reached = from;
    let mut blocked = false;
    let mut errors: Vec<String> = Vec::new();

    let rungs = DemotionStep::ALL.into_iter().filter(|r| {
        *r > from && *r <= to && (*r != DemotionStep::ReduceQuality || *r == to)
    });
    for rung in rungs {
        let result = match rung {
            // No side effect of its own: StopProvisioning only records that the account
            // is at or below zero; the stream carries on unchanged.
            DemotionStep::Healthy
            | DemotionStep::StopProvisioning
            | DemotionStep::ReduceQuality
            | DemotionStep::Overrun => Ok(()),
            DemotionStep::DrainToOrigin => actuator.drain_to_origin(broadcast_id).await,
            DemotionStep::EndWithSlate => actuator.end_with_slate(broadcast_id, statement).await,
        };
        match result {
            Ok(()) if !blocked || rung == DemotionStep::EndWithSlate => reached = rung,
            Ok(()) => {}
            Err(e) => {
                errors.push(format!("{rung}: {e}"));
                blocked = true;
                if !ending {
                    break;
                }
            }
        }
    }

    if reached == DemotionStep::EndWithSlate {
        // The programme is over; whatever lesser effect failed on the way is moot.
        return (reached, None);
    }
    (reached, (!errors.is_empty()).then(|| errors.join("; ")))
}

/// Log a pass at the right volume.
///
/// A tick where nothing changed says nothing: on a one-minute timer that would be
/// 1,440 lines a day describing an unchanged fleet. Every rung change is logged,
/// because a broadcast being restricted is exactly what an operator is later asked
/// about.
pub fn log_tick(report: &LadderReport, mode: LadderMode) {
    for (broadcast, from, to) in &report.moved {
        // A decision. In observe mode this is the forecast an operator is meant to be
        // reading, so a demotion is a warning whether or not anything was applied.
        if to > from {
            tracing::warn!(broadcast = %broadcast, from = %from, to = %to, mode = %mode,
                "demotion ladder: broadcast targeted for a harsher rung");
        } else {
            tracing::info!(broadcast = %broadcast, from = %from, to = %to, mode = %mode,
                "demotion ladder: broadcast targeted for a milder rung");
        }
    }
    for (broadcast, from, to) in &report.applied {
        tracing::warn!(broadcast = %broadcast, from = %from, to = %to, mode = %mode,
            "demotion ladder: applied rung changed");
    }
    if !report.withheld.is_empty() {
        tracing::warn!(
            broadcasts = ?report.withheld,
            "demotion ladder: these broadcasts are targeted for a rung no mode applies \
             (written under the earlier rule); they settle as the dwell runs out"
        );
    }
    for (user, kind) in &report.notices_sent {
        tracing::info!(user = %user, kind = %kind, "demotion ladder: credit notice sent");
    }
    for (user, why) in &report.notice_failures {
        tracing::error!(user = %user, error = %why,
            "demotion ladder: a credit notice could not be sent — nothing it would \
             announce is applied until it is delivered");
    }
    if !report.waiting_for_notice.is_empty() {
        tracing::info!(
            broadcasts = ?report.waiting_for_notice,
            "demotion ladder: relay delivery stops for these broadcasts once the notice \
             announcing it has been delivered and the notice lead time has passed"
        );
    }
    for (broadcast, why) in &report.actuation_failures {
        tracing::error!(broadcast = %broadcast, error = %why,
            "demotion ladder: actuation failed — will retry next tick");
    }
    if !report.unpriceable.is_empty() {
        // Not an error per broadcast — it is the correct, cautious outcome — but if it
        // is EVERY broadcast the ladder is doing nothing, which looks identical to a
        // healthy platform. Hosts with no account are not here (`not_on_credits`).
        tracing::warn!(
            count = report.unpriceable.len(),
            evaluated = report.evaluated,
            first = ?report.unpriceable.first(),
            "demotion ladder: broadcasts skipped because they could not be priced"
        );
    }
}

/// Publish the rung distribution (live broadcasts only) and the CR-604 debt.
pub async fn publish(db: &PgLadderDb) {
    if let Ok(counts) = db.live_step_counts().await {
        let g = &mm_core::metrics_global::BROADCAST_DEMOTION;
        g.reset();
        for (which, step, n) in counts {
            g.with_label_values(&[which.as_str(), step.as_str()]).set(n);
        }
    }
    if let Ok(n) = db.undelivered_statements().await {
        mm_core::metrics_global::DEMOTION_STATEMENTS_UNDELIVERED.set(n);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// CR-604 has no exceptions, so every rung must produce a statement — and one
    /// that names a consequence, not just a number.
    #[test]
    fn every_rung_has_a_statement_of_reasons() {
        for step in DemotionStep::ALL {
            let s = statement_for(step, 10, 100);
            assert!(s.len() > 40, "{step} has a statement too short to explain anything");
            assert!(
                s.contains("balance"),
                "{step}'s statement does not mention the balance it turns on"
            );
        }
    }

    /// A statement is read by a broadcaster, not by us. It must say what to do —
    /// except at the rungs where there is nothing to do.
    #[test]
    fn a_recoverable_rung_tells_the_broadcaster_how_to_recover() {
        for step in [
            DemotionStep::StopProvisioning,
            DemotionStep::ReduceQuality,
            DemotionStep::DrainToOrigin,
        ] {
            let s = statement_for(step, 10, 100);
            assert!(
                s.contains("Adding credits"),
                "{step} restricts service without saying how to lift the restriction"
            );
        }
    }

    /// The three rungs the credit rules produce, word for word, each followed by the
    /// balance sentence.
    #[test]
    fn the_live_rungs_say_the_agreed_texts() {
        let money = "Your balance is -200 and your streams currently cost about 1200 an \
                     hour (in minor currency units).";
        assert_eq!(
            statement_for(DemotionStep::Healthy, -200, 1200),
            format!(
                "Your balance covers your streams again, and the restrictions on this \
                 stream have been lifted. {money}"
            )
        );
        assert_eq!(
            statement_for(DemotionStep::StopProvisioning, -200, 1200),
            format!(
                "Your balance is at or below zero. This stream carries on. You cannot \
                 start a new stream until the balance is back to zero or above. Adding \
                 credits restores normal service. {money}"
            )
        );
        assert_eq!(
            statement_for(DemotionStep::DrainToOrigin, -200, 1200),
            format!(
                "Your balance has reached the end of its allowance. Delivery through \
                 relay servers has stopped for this stream and it continues from the \
                 main server; viewers on relay servers reconnect, which may interrupt \
                 their playback for a moment. The stream is not ended. Adding credits \
                 restores normal service. {money}"
            )
        );
    }

    /// Every combination the loop can meet, and the properties each decision must have.
    #[test]
    fn every_decision_keeps_the_rules() {
        use DemotionStep::{DrainToOrigin, EndWithSlate, Healthy, StopProvisioning};
        let mut rows = 0;
        for target in [Healthy, StopProvisioning, DrainToOrigin, EndWithSlate] {
            for computed in [Healthy, StopProvisioning, DrainToOrigin] {
                for applied in [Healthy, StopProvisioning, DrainToOrigin] {
                    for may_stop in [false, true] {
                        for marker_set in [false, true] {
                            let degrade = decide(
                                target, computed, applied, LadderMode::Degrade, may_stop,
                                marker_set,
                            );
                            for mode in [LadderMode::Observe, LadderMode::Degrade, LadderMode::Full] {
                                rows += 1;
                                let d = decide(target, computed, applied, mode, may_stop, marker_set);
                                let row = format!(
                                    "target {target}, computed {computed}, applied {applied}, \
                                     {mode}, may_stop {may_stop}, marker {marker_set}: {d:?}"
                                );
                                // (1) Never beyond the drain: no stream is ended.
                                assert!(d.want <= DrainToOrigin, "{row}");
                                // (2) Observe applies nothing.
                                if mode == LadderMode::Observe {
                                    assert_eq!(d.want, Healthy, "{row}");
                                }
                                // (3) A drain is newly applied only at the end of the
                                // allowance, announced long enough ago, in a mode that acts.
                                if d.want.drains_fanout() && !applied.drains_fanout() {
                                    assert!(
                                        may_stop
                                            && computed.drains_fanout()
                                            && mode != LadderMode::Observe,
                                        "{row}"
                                    );
                                }
                                // Nothing is imposed beyond what this evaluation computes.
                                if d.want > applied {
                                    assert!(d.want <= mode.cap(computed), "{row}");
                                }
                                // (4) The notice gate holds a drain back to exactly
                                // StopProvisioning, and fires exactly when a drain not yet
                                // applied is called for by the target AND this evaluation,
                                // in a mode that acts, without a notice old enough.
                                if d.waiting_for_notice {
                                    assert_eq!(d.want, StopProvisioning, "{row}");
                                }
                                assert_eq!(
                                    d.waiting_for_notice,
                                    !may_stop
                                        && !applied.drains_fanout()
                                        && computed == DrainToOrigin
                                        && target >= DrainToOrigin
                                        && mode != LadderMode::Observe,
                                    "{row}"
                                );
                                // (5) The marker never outlives its reason, and waiting for
                                // the notice is not a reason to drop it. Whether the drain
                                // is called for before the notice gate, worked out here on
                                // its own: the mode acts, the target is the drain, and
                                // either it is applied already or this evaluation computes
                                // it too.
                                let called_for = mode != LadderMode::Observe
                                    && target >= DrainToOrigin
                                    && (applied.drains_fanout() || computed == DrainToOrigin);
                                assert_eq!(d.resume_relays, marker_set && !called_for, "{row}");
                                // (6) Full is Degrade.
                                if mode == LadderMode::Full {
                                    assert_eq!(d, degrade, "{row}");
                                }
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(rows, 4 * 3 * 3 * 3 * 2 * 2);
    }

    /// The scenarios of the review, by name.
    #[test]
    fn the_reviewed_scenarios_decide_as_intended() {
        use DemotionStep::{DrainToOrigin, Healthy, StopProvisioning};
        let degrade = LadderMode::Degrade;

        // A drain that marked the stream and failed (applied stop_provisioning), then a
        // top-up: the dwell holds the target, nothing is imposed, the relays come back.
        let d = decide(DrainToOrigin, Healthy, StopProvisioning, degrade, true, true);
        assert_eq!((d.want, d.waiting_for_notice, d.resume_relays), (StopProvisioning, false, true));

        // The same stream, the mode switched to observe.
        let d = decide(DrainToOrigin, DrainToOrigin, StopProvisioning, LadderMode::Observe, false, true);
        assert_eq!((d.want, d.resume_relays), (Healthy, true));

        // The same stream, still at the end of its allowance: the drain is retried and
        // the relays stay stopped.
        let d = decide(DrainToOrigin, DrainToOrigin, StopProvisioning, degrade, true, true);
        assert_eq!((d.want, d.resume_relays), (DrainToOrigin, false));

        // An applied drain during the dwell (a top-up, or a host no longer judged and so
        // evaluated as healthy): held, relays still stopped.
        let d = decide(DrainToOrigin, Healthy, DrainToOrigin, degrade, false, true);
        assert_eq!((d.want, d.resume_relays), (DrainToOrigin, false));

        // After the dwell: lifted, relays back.
        let d = decide(Healthy, Healthy, DrainToOrigin, degrade, false, true);
        assert_eq!((d.want, d.resume_relays), (Healthy, true));

        // A marker left by a crash on a healthy stream with no rung recorded.
        let d = decide(Healthy, Healthy, Healthy, degrade, false, true);
        assert_eq!((d.want, d.resume_relays), (Healthy, true));

        // A marked stream whose drain is still called for, on a tick whose notice pass
        // failed: it waits, keeps its marker, and is neither resumed nor re-drained.
        let d = decide(DrainToOrigin, DrainToOrigin, StopProvisioning, degrade, false, true);
        assert_eq!((d.want, d.waiting_for_notice, d.resume_relays), (StopProvisioning, true, false));

        // The first tick at the end of the allowance: waits for the notice.
        let d = decide(DrainToOrigin, DrainToOrigin, Healthy, degrade, false, false);
        assert_eq!((d.want, d.waiting_for_notice, d.resume_relays), (StopProvisioning, true, false));
    }

    #[test]
    fn a_lift_that_is_not_a_recovery_says_only_that_it_lifts() {
        assert_eq!(
            lift_statement_for(DemotionStep::Healthy, LiftCause::Release, -200, 0),
            "The restrictions on this stream have been lifted. Your balance is -200 and your \
             streams currently cost about 0 an hour (in minor currency units)."
        );
        // A recovery is a lift at a position above zero, so it lands on `Healthy` and
        // keeps that rung's own statement.
        assert_eq!(
            lift_statement_for(DemotionStep::Healthy, LiftCause::Recovery, 300, 0),
            statement_for(DemotionStep::Healthy, 300, 0)
        );
    }

    /// Falling straight from `Healthy` to `DrainToOrigin` drains, and stops no
    /// recording on the way: no rung does.
    #[tokio::test]
    async fn jumping_to_the_drain_drains_and_stops_no_recording() {
        let a = RecordingActuator::default();
        let (reached, err) =
            actuate(&a, DemotionStep::Healthy, DemotionStep::DrainToOrigin, "b1", "why").await;
        assert_eq!((reached, err), (DemotionStep::DrainToOrigin, None));
        assert_eq!(*a.calls.lock().unwrap(), vec!["drain_to_origin:b1".to_string()]);
    }

    /// The ending arm is kept (nothing in the loop reaches it); it drains first and
    /// stops no recording either.
    #[tokio::test]
    async fn ending_drains_and_stops_no_recording() {
        let a = RecordingActuator::default();
        let (reached, _) =
            actuate(&a, DemotionStep::Healthy, DemotionStep::EndWithSlate, "b1", "why").await;
        assert_eq!(reached, DemotionStep::EndWithSlate);
        assert_eq!(
            *a.calls.lock().unwrap(),
            vec!["drain_to_origin:b1".to_string(), "end_with_slate:b1".to_string()]
        );
    }

    /// An actuator whose drain always fails, as the real one does while a relay still
    /// carries the stream.
    #[derive(Default)]
    struct DrainFails(std::sync::Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl LadderActuator for DrainFails {
        async fn stop_recording(&self, b: &str) -> Result<(), String> {
            self.0.lock().unwrap().push(format!("stop_recording:{b}"));
            Ok(())
        }
        async fn drain_to_origin(&self, _: &str) -> Result<(), String> {
            Err("1 relay(s) still carry this stream".into())
        }
        async fn resume_relays(&self, b: &str) -> Result<(), String> {
            self.0.lock().unwrap().push(format!("resume_relays:{b}"));
            Ok(())
        }
        async fn end_with_slate(&self, b: &str, _: &str) -> Result<(), String> {
            self.0.lock().unwrap().push(format!("end_with_slate:{b}"));
            Ok(())
        }
    }

    /// A failed drain leaves the broadcast on `StopProvisioning`, which is in force,
    /// and never on `ReduceQuality`, which the rules no longer produce.
    #[tokio::test]
    async fn a_failed_drain_leaves_stop_provisioning_applied() {
        let a = DrainFails::default();
        let (reached, err) =
            actuate(&a, DemotionStep::Healthy, DemotionStep::DrainToOrigin, "b1", "why").await;
        assert_eq!(reached, DemotionStep::StopProvisioning);
        assert!(err.unwrap().contains("drain_to_origin"));
        assert!(a.0.lock().unwrap().is_empty(), "{:?}", a.0.lock().unwrap());
    }

    /// REGRESSION. With `?` across the chain, a failing drain meant the ending was
    /// never attempted.
    #[tokio::test]
    async fn a_failed_drain_does_not_block_the_ending() {
        let a = DrainFails::default();
        let (reached, err) =
            actuate(&a, DemotionStep::Healthy, DemotionStep::EndWithSlate, "b1", "why").await;
        assert_eq!(reached, DemotionStep::EndWithSlate);
        assert_eq!(err, None, "once the programme has ended, the failed drain is moot");
        assert_eq!(*a.0.lock().unwrap(), vec!["end_with_slate:b1".to_string()]);
    }

    /// Only the rungs ABOVE what is already applied are acted on.
    #[tokio::test]
    async fn effects_already_in_place_are_not_reapplied() {
        let a = RecordingActuator::default();
        let (reached, _) =
            actuate(&a, DemotionStep::ReduceQuality, DemotionStep::DrainToOrigin, "b1", "why").await;
        assert_eq!(reached, DemotionStep::DrainToOrigin);
        assert_eq!(*a.calls.lock().unwrap(), vec!["drain_to_origin:b1".to_string()]);
    }

    #[tokio::test]
    async fn the_rungs_below_the_drain_touch_nothing() {
        for step in [
            DemotionStep::Healthy,
            DemotionStep::StopProvisioning,
            DemotionStep::ReduceQuality,
        ] {
            let a = RecordingActuator::default();
            let (reached, err) = actuate(&a, DemotionStep::Healthy, step, "b1", "why").await;
            assert_eq!((reached, err), (step, None));
            assert!(
                a.calls.lock().unwrap().is_empty(),
                "{step} is supposed to be invisible to a viewer, but it called {:?}",
                a.calls.lock().unwrap()
            );
        }
    }
}
