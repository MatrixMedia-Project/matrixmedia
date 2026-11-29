//! The demotion ladder (WS-D, design §17.4).
//!
//! A prepaid system's hardest moment is the balance reaching zero **mid-broadcast**.
//! Killing the stream is the worst available answer: viewers lose the broadcast
//! without warning and the broadcaster blames us. So the promotion ladder runs
//! backwards, and the balance drives movement down it.
//!
//! This became **load-bearing** rather than a nicety when the planner's gates were
//! corrected to stop growth instead of destroying (requirements §V): the planner no
//! longer resolves "the wallet ran dry and 400 people are watching" by destroying
//! their nodes, so something else has to, deliberately and gradually. This is it.
//!
//! ## The invariant that outranks the others
//!
//! **No step on this ladder ever destroys a node.** Design §17.4 invariant 1: never
//! destroy a node with viewers on it to save money — drain first, because the
//! ephemeral-node cost saved is trivial against the reputational cost. That is
//! asserted here as a property of *every* variant, so a future step cannot quietly
//! acquire the power.
//!
//! ## What picks the rung
//!
//! The credit rules ([`crate::fleet::credit`]): an account's [`Standing`] maps to one
//! rung through [`step_for`]. A live stream is never ended and a recording is never
//! stopped for balance reasons, so the rules only ever produce `Healthy`,
//! `StopProvisioning` and `DrainToOrigin`. The other rungs stay in the enum (and in the
//! database CHECK) so rows written under the earlier rule still parse.

use serde::{Deserialize, Serialize};

use crate::fleet::credit::Standing;

/// Where a broadcast sits on the ladder. Ordered: `Healthy` is best.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DemotionStep {
    /// Normal operation. No viewer impact.
    Healthy,
    /// The account is at or below zero, inside its allowance. **No effect on the
    /// stream**: it carries on unchanged, and pool relays are still added for it. No new
    /// wallet-paid transcoder is ordered on this rung ([`Self::allows_provisioning`]);
    /// whether a new stream may start is the go-live gate's decision, from the account.
    StopProvisioning,
    /// No longer entered, and has no effect: the earlier rule dropped quality and
    /// stopped recording here. Kept so rows written under that rule parse.
    ReduceQuality,
    /// Relay delivery stops for this stream and viewers move back to the core. A
    /// brief reconnect each. **Drain, never destroy.**
    DrainToOrigin,
    /// The programme ends with a slate. Nothing produces it any more: a live stream
    /// is never ended for balance reasons.
    EndWithSlate,
    /// The broadcast has already ended and the balance carries a debit. Nothing
    /// produces it any more either.
    Overrun,
}

impl DemotionStep {
    /// **Always false, for every variant.** Design §17.4 invariant 1.
    ///
    /// A method rather than a comment because the next person to add a step will
    /// see it, and because `no_step_on_the_ladder_destroys_a_node` can then assert
    /// it across the whole enum instead of trusting review.
    pub fn destroys_nodes(self) -> bool {
        false
    }

    /// May new capacity be provisioned?
    pub fn allows_provisioning(self) -> bool {
        matches!(self, DemotionStep::Healthy)
    }

    /// May the full transcode ladder run? Dropping to one rendition is the cheapest
    /// meaningful saving that a viewer only *notices* rather than suffers.
    pub fn allows_full_quality_ladder(self) -> bool {
        matches!(self, DemotionStep::Healthy | DemotionStep::StopProvisioning)
    }

    /// May a recording be written? Yes at every rung at which the programme
    /// continues: a recording is never stopped or refused for balance reasons.
    pub fn allows_recording(self) -> bool {
        self.programme_continues()
    }

    /// Must viewers on fan-out nodes be moved back to the origin?
    pub fn drains_fanout(self) -> bool {
        matches!(
            self,
            DemotionStep::DrainToOrigin | DemotionStep::EndWithSlate | DemotionStep::Overrun
        )
    }

    /// Is the programme still on air at this step?
    pub fn programme_continues(self) -> bool {
        !matches!(self, DemotionStep::EndWithSlate | DemotionStep::Overrun)
    }

    /// Can a broadcast ever climb back **out** of this step?
    ///
    /// No, once the programme has ended. A top-up restores quality; it does not
    /// un-end a broadcast that already stopped and told its viewers why. Treating
    /// `EndWithSlate` as recoverable would have the ladder claim a stream was live
    /// again when nothing had restarted it.
    pub fn is_terminal(self) -> bool {
        matches!(self, DemotionStep::EndWithSlate | DemotionStep::Overrun)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            DemotionStep::Healthy => "healthy",
            DemotionStep::StopProvisioning => "stop_provisioning",
            DemotionStep::ReduceQuality => "reduce_quality",
            DemotionStep::DrainToOrigin => "drain_to_origin",
            DemotionStep::EndWithSlate => "end_with_slate",
            DemotionStep::Overrun => "overrun",
        }
    }

    /// The inverse of [`as_str`](Self::as_str). `None` for anything unrecognised; each
    /// caller decides what an unknown rung means, and every current caller reads it as
    /// the MILD direction — acting on a broadcast because of a corrupt column is worse
    /// than re-deriving the rung on the next evaluation.
    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.as_str() == raw)
    }

    pub const ALL: [DemotionStep; 6] = [
        DemotionStep::Healthy,
        DemotionStep::StopProvisioning,
        DemotionStep::ReduceQuality,
        DemotionStep::DrainToOrigin,
        DemotionStep::EndWithSlate,
        DemotionStep::Overrun,
    ];
}

impl std::fmt::Display for DemotionStep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How much of the ladder is allowed to act.
///
/// `Observe` records and applies nothing; `Degrade` applies the credit rules. `Full`
/// once also ended broadcasts; it is now the same as `Degrade` and stays only so a
/// stored value still parses. No mode ends a stream for balance reasons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LadderMode {
    /// **Default.** Evaluate, record, and change nothing.
    ///
    /// Only *decision* rows are written for what the rules decide, and the applied
    /// rung is brought back to `healthy` (lifting anything applied earlier), so the
    /// history reads as "this is what would have happened". No notice is sent.
    #[default]
    Observe,
    /// Apply the credit rules: stop provisioning, and stop relay delivery for a
    /// stream at the end of its allowance once that was announced. Never ends a
    /// broadcast.
    Degrade,
    /// The same as `Degrade`: a stream is never ended for balance reasons. Kept as a
    /// position so existing configuration still parses.
    Full,
}

impl LadderMode {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "observe" => Some(Self::Observe),
            "degrade" => Some(Self::Degrade),
            "full" => Some(Self::Full),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Observe => "observe",
            Self::Degrade => "degrade",
            Self::Full => "full",
        }
    }

    /// The harshest rung this mode lets the ladder **apply** when it has decided on
    /// `target`.
    ///
    /// A cap, not a veto: a target beyond the mode's limit still has everything up to
    /// the limit applied, and only what is beyond it is withheld. (The first version
    /// was a yes/no "may this rung be applied", which applied nothing at all to a
    /// target beyond the limit.)
    ///
    /// The cap is a severity bound, so any rung later added harsher than
    /// `DrainToOrigin` is refused by construction rather than by someone remembering
    /// to add it to a list. `Full` has the same cap as `Degrade`: no mode ends a
    /// stream for balance reasons.
    pub fn cap(self, target: DemotionStep) -> DemotionStep {
        match self {
            Self::Observe => DemotionStep::Healthy,
            Self::Degrade | Self::Full => target.min(DemotionStep::DrainToOrigin),
        }
    }
}

impl std::fmt::Display for LadderMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How the ladder moves between rungs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LadderPolicy {
    /// How many consecutive evaluations wanting a **milder** rung are *waited out*
    /// before the broadcast climbs back. The climb happens on the evaluation after
    /// them: with 3, the fourth agreeing evaluation moves.
    ///
    /// Recovery is deliberately slower than demotion. Recovering early costs a viewer
    /// a rung that flips back and forth, and FR-311's whole point is that one
    /// degradation beats an oscillating one. `0` recovers immediately and is what a
    /// test uses to isolate the rest of the logic.
    pub recover_after_evaluations: u32,
}

impl Default for LadderPolicy {
    fn default() -> Self {
        Self {
            // Three agreeing evaluations are waited out, and the FOURTH moves — so at
            // the default one-minute cadence a streamer who tops up has the stop lifted
            // about four minutes later.
            recover_after_evaluations: 3,
        }
    }
}

/// The rung an account's standing calls for.
///
/// `InAllowance` stops provisioning and nothing else; `AllowanceEnded` stops relay
/// delivery (once announced, which the loop checks). No standing ends a stream or
/// stops a recording.
pub fn step_for(standing: Standing) -> DemotionStep {
    match standing {
        Standing::Served => DemotionStep::Healthy,
        Standing::InAllowance => DemotionStep::StopProvisioning,
        Standing::AllowanceEnded => DemotionStep::DrainToOrigin,
    }
}

/// The outcome of one evaluation: where the broadcast should be now, and the
/// hysteresis state to carry to the next one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LadderTransition {
    pub step: DemotionStep,
    /// Consecutive evaluations that have wanted a milder rung, to persist.
    pub milder_streak: u32,
    /// Did the rung actually change? Only a change is worth a statement of reasons.
    pub moved: bool,
}

/// Apply hysteresis: where does a broadcast currently on `current` go, when this
/// evaluation computes `computed`?
///
/// **Asymmetric on purpose.**
///
/// | | |
/// |---|---|
/// | Harsher | Immediately. The money is being spent *now*, and a rung of delay is a rung's worth of it. |
/// | Same | Immediately (nothing moves); the streak resets. |
/// | Milder | Only after `recover_after_evaluations` consecutive evaluations agree. |
///
/// The asymmetry is the point. A balance resting on a watermark computes a different
/// rung every tick, and without the dwell a viewer would watch the quality flip
/// repeatedly — which FR-311 identifies as worse than degrading once and staying
/// degraded. Demotion has no such hazard: it only happens when money is running out,
/// and it stops at the bottom.
///
/// A terminal step never gets milder once the programme has actually ended (see
/// [`DemotionStep::is_terminal`]). A terminal step that was only *decided* — the mode
/// withheld it — recovers like any other.
pub fn next_step(
    current: DemotionStep,
    computed: DemotionStep,
    milder_streak: u32,
    programme_ended: bool,
    policy: &LadderPolicy,
) -> LadderTransition {
    use std::cmp::Ordering;

    match computed.cmp(&current) {
        // Harsher. No dwell, no debate.
        Ordering::Greater => LadderTransition {
            step: computed,
            milder_streak: 0,
            moved: true,
        },
        Ordering::Equal => LadderTransition {
            step: current,
            milder_streak: 0,
            moved: false,
        },
        Ordering::Less => {
            if current.is_terminal() && programme_ended {
                // The programme ended. Money arriving afterwards is a matter for the
                // ledger, not for pretending the broadcast is back.
                //
                // `programme_ended` and not merely `is_terminal()`: in observe or
                // degrade mode a broadcast can be TARGETED for `end_with_slate`
                // without ever being ended. Treating that as final left a live
                // broadcast whose owner then topped up recorded as ended forever —
                // and corrupted the very forecast observe mode exists to produce.
                return LadderTransition {
                    step: current,
                    milder_streak: 0,
                    moved: false,
                };
            }
            let streak = milder_streak.saturating_add(1);
            if streak > policy.recover_after_evaluations {
                // Straight to the computed rung, not one rung at a time: the computed
                // rung is the truth, and climbing one per dwell would leave a
                // broadcaster who topped up fully degraded for several more minutes.
                LadderTransition {
                    step: computed,
                    milder_streak: 0,
                    moved: true,
                }
            } else {
                LadderTransition {
                    step: current,
                    milder_streak: streak,
                    moved: false,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── The invariant that outranks the others ───────────────────────────────

    /// Design §17.4 invariant 1: never destroy a node with viewers on it to save
    /// money — drain first, because the ephemeral-node cost saved is trivial against
    /// the reputational cost. Asserted across the WHOLE enum so a future step cannot
    /// quietly acquire the power.
    #[test]
    fn no_step_on_the_ladder_destroys_a_node() {
        for step in DemotionStep::ALL {
            assert!(
                !step.destroys_nodes(),
                "{step} claims to destroy nodes. Draining is the only permitted way \
                 down this ladder: a viewer dropped to save a few cents of node time \
                 costs more in trust than the node ever cost in money"
            );
        }
    }

    // ── Hysteresis ───────────────────────────────────────────────────────────

    /// Demotion is immediate. A rung of delay is a rung's worth of money, and unlike
    /// recovery there is no flapping hazard: demotion only happens when the balance
    /// is falling, and it stops at the bottom.
    #[test]
    fn a_harsher_rung_is_entered_without_waiting() {
        let p = LadderPolicy::default();
        let t = next_step(
            DemotionStep::Healthy,
            DemotionStep::DrainToOrigin,
            0,
            false,
            &p,
        );
        assert!(t.moved);
        assert_eq!(t.step, DemotionStep::DrainToOrigin, "no dwell on the way down");
        assert_eq!(t.milder_streak, 0);
    }

    /// THE FLAPPING GUARD. A balance resting on a watermark computes a different rung
    /// every tick. Without the dwell a viewer watches the quality flip repeatedly,
    /// which FR-311 identifies as worse than degrading once and staying degraded.
    #[test]
    fn a_milder_rung_waits_for_the_dwell_before_it_is_entered() {
        let p = LadderPolicy::default(); // recover_after_evaluations = 3
        let mut step = DemotionStep::ReduceQuality;
        let mut streak = 0;

        for evaluation in 1..=3 {
            let t = next_step(step, DemotionStep::Healthy, streak, false, &p);
            assert!(
                !t.moved,
                "evaluation {evaluation} recovered early — a balance sitting on the \
                 watermark would flip the rung every tick"
            );
            assert_eq!(t.step, DemotionStep::ReduceQuality);
            assert_eq!(t.milder_streak, evaluation);
            step = t.step;
            streak = t.milder_streak;
        }

        let t = next_step(step, DemotionStep::Healthy, streak, false, &p);
        assert!(t.moved, "and the fourth agreeing evaluation does recover it");
        assert_eq!(t.step, DemotionStep::Healthy);
        assert_eq!(t.milder_streak, 0);
    }

    /// One harsher evaluation in the middle of a recovery resets the count. Otherwise
    /// a balance oscillating across the watermark accumulates a streak from the
    /// milder half alone and recovers on a balance that never actually held.
    #[test]
    fn a_harsher_evaluation_resets_a_part_built_recovery() {
        let p = LadderPolicy::default();
        let t = next_step(DemotionStep::ReduceQuality, DemotionStep::Healthy, 2, false, &p);
        assert_eq!(t.milder_streak, 3, "two agreeing evaluations, plus this one");

        let interrupted = next_step(
            DemotionStep::ReduceQuality,
            DemotionStep::DrainToOrigin,
            t.milder_streak,
            false,
            &p,
        );
        assert_eq!(interrupted.milder_streak, 0, "the count starts again");
    }

    /// An evaluation that agrees with the current rung is not progress towards
    /// recovery — it is the status quo — so it clears the count too.
    #[test]
    fn an_unchanged_rung_clears_the_recovery_count() {
        let p = LadderPolicy::default();
        let t = next_step(DemotionStep::ReduceQuality, DemotionStep::ReduceQuality, 2, false, &p);
        assert!(!t.moved);
        assert_eq!(t.milder_streak, 0);
    }

    /// Recovery goes STRAIGHT to the computed rung. Climbing one rung per dwell would
    /// leave a broadcaster who topped up fully degraded for several more minutes,
    /// which is a bad answer to someone who just paid.
    #[test]
    fn recovery_jumps_to_the_computed_rung_rather_than_climbing() {
        let p = LadderPolicy {
            recover_after_evaluations: 0,
        };
        let t = next_step(DemotionStep::DrainToOrigin, DemotionStep::Healthy, 0, false, &p);
        assert!(t.moved);
        assert_eq!(
            t.step,
            DemotionStep::Healthy,
            "not ReduceQuality — the computed rung is the truth"
        );
    }

    /// A programme that ended and told its viewers why does not come back because
    /// money arrived. That is a matter for the ledger.
    #[test]
    fn a_terminal_rung_never_gets_milder_however_much_is_paid() {
        let p = LadderPolicy {
            recover_after_evaluations: 0,
        };
        for terminal in [DemotionStep::EndWithSlate, DemotionStep::Overrun] {
            for computed in [DemotionStep::Healthy, DemotionStep::ReduceQuality] {
                let t = next_step(terminal, computed, 99, true, &p);
                assert!(!t.moved, "{terminal} recovered to {computed}");
                assert_eq!(t.step, terminal);
            }
        }
    }

    /// A terminal rung that was only DECIDED — the mode withheld the ending — must
    /// recover like any other. The broadcast is still on air; treating the decision
    /// as final recorded a live broadcast as ended forever after its owner topped up.
    #[test]
    fn a_withheld_terminal_rung_recovers_when_the_programme_never_ended() {
        let p = LadderPolicy {
            recover_after_evaluations: 0,
        };
        let t = next_step(DemotionStep::EndWithSlate, DemotionStep::Healthy, 0, false, &p);
        assert!(t.moved);
        assert_eq!(t.step, DemotionStep::Healthy);
    }

    #[test]
    fn observe_caps_every_rung_at_healthy() {
        for step in DemotionStep::ALL {
            assert_eq!(
                LadderMode::Observe.cap(step),
                DemotionStep::Healthy,
                "the DEFAULT mode would apply {step}; observe records decisions and \
                 changes nothing"
            );
        }
    }

    /// Degrade applies everything up to draining, INCLUDING when the target is
    /// harsher. The first version withheld everything in that case, so a broadcast at
    /// zero balance kept recording and kept its fan-out nodes.
    #[test]
    fn degrade_applies_up_to_draining_even_when_the_target_is_harsher() {
        assert_eq!(LadderMode::Degrade.cap(DemotionStep::ReduceQuality), DemotionStep::ReduceQuality);
        assert_eq!(LadderMode::Degrade.cap(DemotionStep::DrainToOrigin), DemotionStep::DrainToOrigin);
        assert_eq!(LadderMode::Degrade.cap(DemotionStep::EndWithSlate), DemotionStep::DrainToOrigin);
        assert_eq!(LadderMode::Degrade.cap(DemotionStep::Overrun), DemotionStep::DrainToOrigin);
        for step in DemotionStep::ALL {
            assert!(
                LadderMode::Degrade.cap(step).programme_continues(),
                "degrade mode must never apply a rung that ends the programme ({step})"
            );
        }
    }

    #[test]
    fn the_mode_parses_and_rejects_a_typo() {
        assert_eq!(LadderMode::parse("OBSERVE"), Some(LadderMode::Observe));
        assert_eq!(LadderMode::parse(" degrade "), Some(LadderMode::Degrade));
        assert_eq!(LadderMode::parse("full"), Some(LadderMode::Full));
        assert_eq!(LadderMode::parse("on"), None, "a typo must not enable anything");
        assert_eq!(LadderMode::default(), LadderMode::Observe);
    }

    /// Terminal means "never milder", NOT "never moves". A programme that ends with a
    /// slate and then actually stops computes `Overrun` on the next evaluation, and
    /// that transition must be allowed or the collections state is never reached.
    #[test]
    fn end_with_slate_still_progresses_to_overrun() {
        let p = LadderPolicy::default();
        let t = next_step(DemotionStep::EndWithSlate, DemotionStep::Overrun, 0, true, &p);
        assert!(t.moved);
        assert_eq!(t.step, DemotionStep::Overrun);
    }

    #[test]
    fn full_is_degrade_a_stream_is_never_ended() {
        assert_eq!(LadderMode::Full.cap(DemotionStep::EndWithSlate), DemotionStep::DrainToOrigin);
        for step in DemotionStep::ALL {
            assert_eq!(LadderMode::Full.cap(step), LadderMode::Degrade.cap(step), "{step}");
            assert!(LadderMode::Full.cap(step).programme_continues(), "{step}");
        }
    }

    #[test]
    fn every_live_rung_allows_recording() {
        for step in DemotionStep::ALL {
            if step.programme_continues() {
                assert!(step.allows_recording(), "{step} stops or refuses a recording");
            }
        }
        assert!(DemotionStep::ReduceQuality.allows_recording());
        assert!(DemotionStep::DrainToOrigin.allows_recording());
    }

    #[test]
    fn the_standing_picks_the_rung() {
        assert_eq!(step_for(Standing::Served), DemotionStep::Healthy);
        assert_eq!(step_for(Standing::InAllowance), DemotionStep::StopProvisioning);
        assert_eq!(step_for(Standing::AllowanceEnded), DemotionStep::DrainToOrigin);
    }

    /// Ordering is load-bearing — `next_step`, `LadderMode::cap` and the loop compare
    /// variants directly — so the declaration order is the severity order.
    #[test]
    fn the_variants_are_declared_in_severity_order() {
        let mut sorted = DemotionStep::ALL;
        sorted.sort();
        assert_eq!(
            sorted,
            DemotionStep::ALL,
            "the enum's declaration order IS its severity order, and the hysteresis and \
             the mode cap depend on it"
        );
    }
}
