//! A `Land` in doubt: the lander was asked to move main and cannot say whether it did.
//!
//! `Unknown` to a `Land` (a lost reply, a timeout, a restart that found the marker) says nothing
//! about the code, and the work may already be on main, so rejecting it would report a false
//! outcome. The merge stays in flight as a `MergeStage::Reconcile` under the `Land`'s dispatch id,
//! and the core asks the lander whether the journaled head is an ancestor of main:
//! - yes: the work landed, from the base the `Land` leased;
//! - no, and main is still at that base: the same `Land` goes out again, same dispatch id, base
//!   and head, so the candidate ref it pushes is the one already journaled;
//! - no, and main is elsewhere (or the answer does not say): the head cannot land any more, since
//!   a `Land` is a compare-and-swap on its base, so the claim goes back to `Prepare` under a new
//!   dispatch id as contention (`moved`), and the doubt is over.
//!
//! The doubt outlives the `Land`. A copy of it that has not run yet may land the head any time
//! main is still at its base, and the core's own `Prepare` re-makes the candidate ref it needs. The
//! doubt carries that `Land`'s own `(base, head)` (`Submission::doubted_land`, written at every
//! doubt), and while it does nothing in the merge rejects the work: a refusal at `Test` or `Land`,
//! a missing candidate, a failed `Prepare`, a cut-off and a restart all send it back to `Prepare`
//! after the capped backoff (`wait_in_doubt`), counting nothing. A refusal at `Prepare` asks a
//! `Reconcile` first, after that backoff (`reconcile_refused_prepare`), since it says nothing of
//! where main is. A `Prepare` that answers the doubted pair goes straight to `Land`. The doubt
//! ends only when the work lands, when the operator says it did not, or when main is known to have
//! left the doubted base: a `Prepared` on another base, a `MainMoved` once a `Reconcile` has found
//! the head not on main, a `MainMoved` answered to a `Land`, or a reconcile that finds main
//! elsewhere.
//!
//! A doubt with no pair (a marker stored before the staged landing) has no late `Land` to fence:
//! a refusal rejects it as it did, an infrastructure failure counts and is rejected at
//! `MAX_INFRA_RETRIES` like any other, and a `Prepared` never ends it. It cannot be resolved by
//! the operator, who resolves a `Land`; the runbook's "Nothing in flight" check forbids upgrading
//! with one.
//!
//! None of it counts toward `MAX_INFRA_RETRIES`, and none of it rejects. What bounds it is the
//! rate: each `Unknown`, from the `Land` or from a `Reconcile`, waits the capped infrastructure
//! backoff before the next `Reconcile`. A restart that finds a `Land` marker reconciles at once.
//! The operator's way out is `Coordinator::resolve_doubt`, which feeds the core the answer a
//! `Reconcile` would have given.
//!
//! A later `Land` of the same doubt replaces `doubted_land`, but the copy of the earlier one may
//! still land its head, so its pair is kept in `earlier_lands` (at most `MAX_KEPT_LANDS` at a
//! `Prepared`; none is ever dropped unasked). Every place that ends the doubt first asks a
//! `Reconcile` about each pair in turn: `Landed` lands that head, and a pair not on main is
//! dropped, the doubt ending with the last.

use super::{MergeStage, Rejection};
use crate::coordinator::{ActiveClaim, Coordinator, Effect, InFlight, Submission};
use crate::merge::{infra_backoff_ms, Verdict, MAX_INFRA_RETRIES};
use crate::protocol::{AgentId, ClaimId, ClaimInDoubt, CommitId, ServerMsg};

/// What the lander's `Reconcile` found out about the `Land` in doubt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reconciliation {
    /// The journaled head is an ancestor of main: the work landed.
    Landed,
    /// The head is not on main. `main` is where main is, if the answer said.
    NotLanded { main: Option<CommitId> },
    /// The reconcile itself got no answer.
    Unknown,
}

/// `Coordinator::resolve_doubt` found nothing to resolve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoLandInDoubt {
    pub claim: ClaimId,
}

impl std::fmt::Display for NoLandInDoubt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "claim {} has no Land in doubt", self.claim.0)
    }
}

impl std::error::Error for NoLandInDoubt {}

/// Most earlier heads one doubt keeps: a new head needs a rebase at the same base that differs,
/// that is, a change of git, so the bound is generous. With four kept besides the doubted
/// head, a `Prepared` of a sixth head waits.
pub(super) const MAX_KEPT_LANDS: usize = 4;

/// Record that an attempt may have landed. The first baseline is kept through later doubts: a
/// landing found later spans from the first main the work may have been landed on. `land` is the
/// `(base, head)` of the `Land` in doubt, if there is one; a pair not seen in this doubt becomes
/// `doubted_land`, since it is the lease of the latest `Land` that a late copy can still use, and
/// the pair it replaces is kept in `earlier_lands`: its late copy can still land too. A pair
/// already held, current or kept, changes nothing.
pub(super) fn mark_doubt(
    work: &mut Submission,
    from: Option<CommitId>,
    land: Option<(CommitId, CommitId)>,
) {
    if !work.in_doubt {
        work.in_doubt = true;
        work.unanswered_from = from;
    }
    let Some(pair) = land else {
        return;
    };
    if work.doubted_land.as_ref() == Some(&pair) || work.earlier_lands.contains(&pair) {
        return;
    }
    if let Some(replaced) = work.doubted_land.replace(pair) {
        work.earlier_lands.push(replaced);
    }
}

/// The `Land` of `pair` is in doubt. If `pair` is a kept earlier pair, it becomes the doubted one
/// and the pair it replaces is kept: the doubted pair is the one whose `Land` is the latest, the
/// one `journaled_land` names, the one a `Land` goes out again for and the candidate the last
/// `Prepare` made.
fn promote_land_pair(held: ActiveClaim, pair: &(CommitId, CommitId)) -> ActiveClaim {
    let Some(mut work) = held.work.clone() else {
        return held;
    };
    let Some(at) = work.earlier_lands.iter().position(|kept| kept == pair) else {
        return held;
    };
    work.earlier_lands.remove(at);
    if let Some(replaced) = work.doubted_land.replace(pair.clone()) {
        work.earlier_lands.push(replaced);
    }
    ActiveClaim {
        work: Some(work),
        ..held
    }
}

/// The submission is in doubt of a `Land` whose lease a late copy can still use.
pub(super) fn is_fenced(work: &Submission) -> bool {
    work.in_doubt && work.doubted_land.is_some()
}

/// How the next `Reconcile` is paced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Pace {
    /// The lander said `Unknown`: wait the capped backoff of the doubts so far.
    Backoff,
    /// A restart found the marker: this process's, not the lander's failure, so no wait.
    AtOnce,
}

impl Coordinator {
    /// The `Land` of `flight` is in doubt: keep the merge in flight as a `Reconcile` under the
    /// same dispatch id. Counts nothing. Tells the submitter the first time.
    pub(super) fn enter_doubt(
        &mut self,
        flight: InFlight,
        held: ActiveClaim,
        (base, head): (CommitId, CommitId),
        (pace, now_ms): (Pace, u64),
    ) -> Vec<Effect> {
        let Some(mut work) = held.work.clone() else {
            return Vec::new();
        };
        let mut doubts = flight.doubts;
        if pace == Pace::Backoff {
            doubts += 1;
            let wait = infra_backoff_ms(doubts.min(MAX_INFRA_RETRIES));
            work.retry_at_ms = Some(now_ms.saturating_add(wait));
        }
        mark_doubt(
            &mut work,
            Some(base.clone()),
            Some((base.clone(), head.clone())),
        );
        let first = flight.doubt_since_ms.is_none();
        let since = flight.doubt_since_ms.unwrap_or(now_ms);
        let (claim, agent) = (flight.claim, held.agent.clone());
        self.keep_work(claim, held, work);
        self.state.merge_in_flight = Some(InFlight {
            stage: MergeStage::Reconcile { base, head },
            doubts,
            doubt_since_ms: Some(since),
            ..flight
        });
        Self::doubt_notice(first, claim, agent, since)
    }

    /// The submission is in doubt and a step of the merge failed or was refused: nothing is
    /// counted and nothing is rejected. After the doubts' capped backoff the merge goes back to
    /// `Prepare` under a new dispatch id, which makes the candidate ref again for a copy of the
    /// `Land` that has not run yet. The submitter is told nothing here: the claim is fenced, so a
    /// `Land` left it in doubt (`enter_doubt`), told them, and set the flight's `doubt_since_ms`.
    pub(super) fn wait_in_doubt(
        &mut self,
        flight: InFlight,
        held: ActiveClaim,
        now_ms: u64,
    ) -> Vec<Effect> {
        debug_assert!(
            flight.doubt_since_ms.is_some(),
            "enter_doubt set it: a fenced claim's flight is always told"
        );
        let Some(mut work) = held.work.clone() else {
            return Vec::new();
        };
        let doubts = flight.doubts + 1;
        let wait = infra_backoff_ms(doubts.min(MAX_INFRA_RETRIES));
        work.retry_at_ms = Some(now_ms.saturating_add(wait));
        self.keep_work(flight.claim, held, work);
        let dispatch = self.state.last_dispatch + 1;
        self.state.last_dispatch = dispatch;
        self.state.merge_in_flight = Some(InFlight {
            dispatch,
            stage: MergeStage::Prepare,
            doubts,
            ..flight
        });
        Vec::new()
    }

    /// A `Prepare` or a `Test` of a submission in doubt of the `pair` cannot say where main is
    /// (`MainMoved` may be a late copy of that `Land`: the lander's pin and its clone are separate
    /// reads; a refusal says nothing of the base at all), so the doubt is neither ended nor waited
    /// out on its word. A `Reconcile` under a new dispatch id asks whether the head is on main;
    /// its answer lands the work, sends the `Land` again or ends the doubt as any `Reconcile`
    /// does. Nothing is counted. `pace` says whether it goes out at once or after the backoff.
    /// No answer is taken inside a backoff (see `release_wait`): the flight answered here (a
    /// `Prepare` or a `Test`) was offered or is past its due time, so the wait its claim held is
    /// already cleared or past, and `AtOnce` need not clear it. The `Reconcile` made here waits out
    /// its backoff when paced, and `reconcile_outcome` ignores an answer to it until it is offered.
    pub(super) fn reconcile_before_ending(
        &mut self,
        flight: InFlight,
        held: ActiveClaim,
        pair: (CommitId, CommitId),
        (pace, now_ms): (Pace, u64),
    ) -> Vec<Effect> {
        let dispatch = self.state.last_dispatch + 1;
        self.state.last_dispatch = dispatch;
        let flight = InFlight { dispatch, ..flight };
        self.enter_doubt(flight, held, pair, (pace, now_ms))
    }

    /// The `Prepare` of a submission in doubt was refused. A refusal carries no base, and the
    /// ones that persist (a fork branch gone, a conflict after main moved outside the queue) say
    /// nothing of whether main is still where the `Land` leased it, so a `Reconcile` asks, paced
    /// by the doubts' backoff: main at the base sends the `Land` again, main elsewhere ends the
    /// doubt so that the next `Prepare` rejects, and the head on main lands the work. The caller
    /// has checked that the claim is fenced and passes its doubted `pair`.
    pub(super) fn reconcile_refused_prepare(
        &mut self,
        flight: InFlight,
        held: ActiveClaim,
        pair: (CommitId, CommitId),
        now_ms: u64,
    ) -> Vec<Effect> {
        self.reconcile_before_ending(flight, held, pair, (Pace::Backoff, now_ms))
    }

    /// Tell the submitter their landing is in doubt, the first time only.
    fn doubt_notice(first: bool, claim: ClaimId, agent: AgentId, since: u64) -> Vec<Effect> {
        if !first {
            return Vec::new();
        }
        let msg = ServerMsg::MergeDoubt {
            claim,
            since_ms: Some(since),
        };
        vec![Effect::Notify { agent, msg }]
    }

    /// The doubt about `claim`'s `Land` is over and the work did not land: forget the baseline, the
    /// doubted pair and the wait, and tell the submitter if it was told of the doubt. A doubt the
    /// submitter was not told of is left as it is: it began before the staged landing, and its
    /// baseline outlives a move of main (see `Submission::unanswered_from`).
    pub(super) fn end_doubt(
        &mut self,
        claim: ClaimId,
        held: ActiveClaim,
        told: bool,
    ) -> (ActiveClaim, Vec<Effect>) {
        if !told {
            return (held, Vec::new());
        }
        let agent = held.agent.clone();
        let work = held.work.clone().map(|work| Submission {
            in_doubt: false,
            unanswered_from: None,
            doubted_land: None,
            earlier_lands: Vec::new(),
            retry_at_ms: None,
            ..work
        });
        let held = ActiveClaim { work, ..held };
        let msg = ServerMsg::MergeDoubt {
            claim,
            since_ms: None,
        };
        (held, vec![Effect::Notify { agent, msg }])
    }

    /// The answer to the `Reconcile` of the merge in flight under `dispatch`. Only that dispatch
    /// can be answered; any other answer is stale and changes nothing. So is one to a `Reconcile`
    /// that still waits out its backoff: `begin_merge` has not offered it since its wait began,
    /// so no call is out.
    pub fn reconcile_outcome(
        &mut self,
        dispatch: u64,
        found: &Reconciliation,
        now_ms: u64,
    ) -> Vec<Effect> {
        let now_ms = self.advance_clock(now_ms);
        let waiting = self.waiting_stage(dispatch, now_ms);
        if matches!(waiting, Some(MergeStage::Reconcile { .. })) {
            return Vec::new();
        }
        self.apply_reconciliation(dispatch, found, now_ms)
    }

    /// What a `Reconcile` found, applied to the merge in flight under `dispatch`: the body of
    /// `reconcile_outcome`, and what `resolve_doubt` feeds the core, which is not an answer to a
    /// call and so applies at once.
    fn apply_reconciliation(
        &mut self,
        dispatch: u64,
        found: &Reconciliation,
        now_ms: u64,
    ) -> Vec<Effect> {
        let now_ms = self.advance_clock(now_ms);
        let at_reconcile = self.state.merge_in_flight.as_ref();
        let Some(MergeStage::Reconcile { base, head }) = at_reconcile
            .filter(|flight| flight.dispatch == dispatch)
            .map(|flight| flight.stage.clone())
        else {
            return Vec::new();
        };
        let Some(flight) = self.state.merge_in_flight.take() else {
            return Vec::new();
        };
        let claim = flight.claim;
        let held = self.state.claims.get(&claim.0).cloned();
        let Some(held) = held.filter(|held| held.submitted.is_some() && held.work.is_some()) else {
            return Vec::new();
        };
        let pair = (base.clone(), head.clone());
        let current = held
            .work
            .as_ref()
            .and_then(|work| work.doubted_land.clone());
        match found {
            Reconciliation::Landed => self.land(claim, &held, Some(base), head, now_ms),
            // Main is at the base: a kept head's `Reconcile` found nothing, and the `Land` that
            // goes out again is the doubt's current one, never an older one.
            Reconciliation::NotLanded { main: Some(main) } if *main == base => {
                let resend = current.filter(|current| *current != pair).unwrap_or(pair);
                self.resend_land(flight, held, resend)
            }
            Reconciliation::NotLanded { main: Some(_) } => {
                self.drop_asked_pair(flight, held, pair, (now_ms, true))
            }
            // Only the operator leaves main unsaid. Nobody said main moved, so this is no
            // contention: the claim goes back to `Prepare` and nothing is counted.
            Reconciliation::NotLanded { main: None } => {
                self.drop_asked_pair(flight, held, pair, (now_ms, false))
            }
            Reconciliation::Unknown => {
                self.enter_doubt(flight, held, (base, head), (Pace::Backoff, now_ms))
            }
        }
    }

    /// The `Reconcile` of `dropped` found it not on main. Every other pair of the doubt is asked
    /// about next, the newest kept first; when none is left the doubt ends, and counts a move of
    /// main if `counts_move` (the answer said where main is).
    fn drop_asked_pair(
        &mut self,
        flight: InFlight,
        held: ActiveClaim,
        dropped: (CommitId, CommitId),
        (now_ms, counts_move): (u64, bool),
    ) -> Vec<Effect> {
        let claim = flight.claim;
        let told = flight.doubt_since_ms.is_some();
        let Some(mut work) = held.work.clone() else {
            return Vec::new();
        };
        if work.doubted_land.as_ref() == Some(&dropped) {
            work.doubted_land = work.earlier_lands.pop();
        } else {
            work.earlier_lands.retain(|pair| *pair != dropped);
        }
        if let Some(next) = work.doubted_land.clone() {
            let held = ActiveClaim {
                work: Some(work),
                ..held
            };
            return self.reconcile_before_ending(flight, held, next, (Pace::AtOnce, now_ms));
        }
        let (held, mut effects) = self.end_doubt(claim, held, told);
        if counts_move {
            effects.extend(self.retry_after_move(claim, held, now_ms));
        } else {
            self.state.claims.insert(claim.0, held);
        }
        effects
    }

    /// The pairs of the earlier `Land`s of `claim`'s doubt that are still to be asked about, the
    /// newest last. The pair `journaled_land` gives is not among them.
    pub fn kept_lands(&self, claim: ClaimId) -> Vec<(CommitId, CommitId)> {
        let work = self
            .state
            .claims
            .get(&claim.0)
            .and_then(|held| held.work.as_ref());
        work.map_or_else(Vec::new, |work| work.earlier_lands.clone())
    }

    /// Whether `claim`'s doubted merge is back at `Prepare` with its list of kept heads full: the
    /// `Prepare` of a new head waits (`prepared`), and while main stays at the base it loops.
    pub fn waits_at_kept_cap(&self, claim: ClaimId) -> bool {
        let flight = self.state.merge_in_flight.as_ref();
        let waiting = flight.is_some_and(|flight| {
            flight.claim == claim && matches!(flight.stage, MergeStage::Prepare)
        });
        let work = self
            .state
            .claims
            .get(&claim.0)
            .and_then(|held| held.work.as_ref());
        let full =
            work.is_some_and(|work| is_fenced(work) && work.earlier_lands.len() >= MAX_KEPT_LANDS);
        waiting && full
    }

    /// The claims of `agent` whose landing is in doubt now, for the `Welcome` it gets.
    pub(in crate::coordinator) fn merge_doubts_of(&self, agent: &AgentId) -> Vec<ClaimInDoubt> {
        let Some(doubt) = self.merge_in_doubt() else {
            return Vec::new();
        };
        let owner = self
            .state
            .claims
            .get(&doubt.claim.0)
            .map(|held| &held.agent);
        if owner == Some(agent) {
            vec![doubt]
        } else {
            Vec::new()
        }
    }

    /// The claim whose landing is in doubt now, if one is, and when the doubt began.
    pub fn merge_in_doubt(&self) -> Option<ClaimInDoubt> {
        let flight = self.state.merge_in_flight.as_ref()?;
        Some(ClaimInDoubt {
            claim: flight.claim,
            since_ms: flight.doubt_since_ms?,
        })
    }

    /// The base and head that the `Land` of `claim` journaled, while that `Land` (or the
    /// `Reconcile` that follows it) is the merge in flight, or while the claim is still in doubt
    /// at another stage of the same merge. The lander rebases, so this head, not
    /// the submitter's fork commit, is what must be on main for the work to have landed.
    pub fn journaled_land(&self, claim: ClaimId) -> Option<(CommitId, CommitId)> {
        let flight = self.state.merge_in_flight.as_ref()?;
        if flight.claim != claim {
            return None;
        }
        match &flight.stage {
            MergeStage::Land { base, head } | MergeStage::Reconcile { base, head } => {
                Some((base.clone(), head.clone()))
            }
            MergeStage::Prepare | MergeStage::Test { .. } | MergeStage::Unstaged => {
                self.doubted_pair(claim)
            }
        }
    }

    /// The base and head of the `Land` that left `claim` in doubt, kept while the merge goes
    /// round `Prepare` and `Test` again.
    fn doubted_pair(&self, claim: ClaimId) -> Option<(CommitId, CommitId)> {
        let work = self.state.claims.get(&claim.0)?.work.as_ref()?;
        work.in_doubt.then(|| work.doubted_land.clone())?
    }

    /// What the lander's answer means to a merge at its `Land` (or at the `Reconcile` that follows
    /// one). Only a landing of the journaled head acts at a `Reconcile`; a late answer to the
    /// `Land` otherwise says nothing the `Reconcile` will not. At a `Land`, a move of main ends a
    /// doubt a resent `Land` was in, and says so. A refusal or a missing candidate does not end
    /// it: a copy of the `Land` that has not run yet may still land the head, so a submission in
    /// doubt goes back to `Prepare` and is not rejected (`wait_in_doubt`). An answer the `Land`
    /// did not ask for leaves it in doubt, reconciled and not counted.
    pub(super) fn land_stage_outcome(
        &mut self,
        flight: InFlight,
        held: ActiveClaim,
        verdict: Verdict,
        now_ms: u64,
    ) -> Vec<Effect> {
        let claim = flight.claim;
        let (reconciling, base, head) = match flight.stage.clone() {
            MergeStage::Land { base, head } => (false, base, head),
            MergeStage::Reconcile { base, head } => (true, base, head),
            MergeStage::Prepare | MergeStage::Test { .. } | MergeStage::Unstaged => {
                self.state.merge_in_flight = Some(flight);
                return Vec::new();
            }
        };
        if let Verdict::Landed { base, head: landed } = &verdict {
            if *landed == head {
                return self.land(claim, &held, Some(base.clone()), landed.clone(), now_ms);
            }
        }
        if reconciling {
            self.state.merge_in_flight = Some(flight);
            return Vec::new();
        }
        let told = flight.doubt_since_ms.is_some();
        let fenced = held.work.as_ref().is_some_and(is_fenced);
        match verdict {
            Verdict::Rejected { .. } if fenced => self.wait_in_doubt(flight, held, now_ms),
            Verdict::Rejected { reason } => {
                self.reject_work(claim, held, Rejection::plain(reason), now_ms)
            }
            Verdict::MainMoved => {
                let work = held.work.as_ref();
                let doubted = work.and_then(|work| work.doubted_land.clone());
                let kept = work.is_some_and(|work| !work.earlier_lands.is_empty());
                let unasked = |doubted: &CommitId| fenced && (*doubted != head || kept);
                if let Some(pair) = doubted.filter(|(_, doubted)| unasked(doubted)) {
                    return self.reconcile_before_ending(
                        flight,
                        held,
                        pair,
                        (Pace::AtOnce, now_ms),
                    );
                }
                let (held, mut effects) = self.end_doubt(claim, held, told);
                effects.extend(self.retry_after_move(claim, held, now_ms));
                effects
            }
            Verdict::CandidateMissing => self.retry_after_missing_candidate(flight, held, now_ms),
            Verdict::Prepared { .. }
            | Verdict::Tested
            | Verdict::Landed { .. }
            | Verdict::AlreadyLanded { .. }
            | Verdict::Infrastructure => {
                let held = promote_land_pair(held, &(base.clone(), head.clone()));
                self.enter_doubt(flight, held, (base, head), (Pace::Backoff, now_ms))
            }
        }
    }

    /// Main is still at the base the `Land` leased and does not hold the head: the same `Land`
    /// goes out again under its dispatch id, which `begin_merge` offers. Its pair is kept as the
    /// doubted one, which gives a doubt stored before the pair existed the pair it lacks.
    fn resend_land(
        &mut self,
        flight: InFlight,
        held: ActiveClaim,
        (base, head): (CommitId, CommitId),
    ) -> Vec<Effect> {
        let Some(work) = held.work.clone() else {
            return Vec::new();
        };
        let work = Submission {
            retry_at_ms: None,
            doubted_land: Some((base.clone(), head.clone())),
            ..work
        };
        self.keep_work(flight.claim, held, work);
        self.state.merge_in_flight = Some(InFlight {
            stage: MergeStage::Land { base, head },
            ..flight
        });
        Vec::new()
    }

    /// The operator's answer for the `Land` of `claim` that is in doubt, given after reading main:
    /// the core is fed what a `Reconcile` would have answered, so its rules still apply. `landed`
    /// lands the work from the base the `Land` leased; otherwise the head is dropped and any kept
    /// earlier head is asked about next, and with none left the claim goes back to `Prepare`.
    /// That is safe when the head is not on main, or git is unchanged since its `Land` (a head
    /// already on main is then answered `already_merged`); with kept heads (git changed) answer
    /// `false` only when the check shows the head is not on main.
    /// Refused when `claim` has no `Land` in flight, in doubt at any stage of its merge or not yet
    /// recovered after a restart.
    pub fn resolve_doubt(
        &mut self,
        claim: ClaimId,
        landed: bool,
        now_ms: u64,
    ) -> Result<Vec<Effect>, NoLandInDoubt> {
        let found = if landed {
            Reconciliation::Landed
        } else {
            Reconciliation::NotLanded { main: None }
        };
        self.resolve_pair(claim, None, &found, now_ms)
    }

    /// The operator found `head`, one of the kept earlier heads of `claim`'s doubt, on main.
    pub fn resolve_doubt_landed_head(
        &mut self,
        claim: ClaimId,
        head: &CommitId,
        now_ms: u64,
    ) -> Result<Vec<Effect>, NoLandInDoubt> {
        let pair = self
            .kept_lands(claim)
            .into_iter()
            .find(|(_, kept)| kept == head);
        let pair = pair.ok_or(NoLandInDoubt { claim })?;
        self.resolve_pair(claim, Some(pair), &Reconciliation::Landed, now_ms)
    }

    /// `found`, applied as the answer of the `Reconcile` of `pick` (the pair the merge is at when
    /// none).
    fn resolve_pair(
        &mut self,
        claim: ClaimId,
        pick: Option<(CommitId, CommitId)>,
        found: &Reconciliation,
        now_ms: u64,
    ) -> Result<Vec<Effect>, NoLandInDoubt> {
        let now_ms = now_ms.max(self.state.clock_ms);
        let flight = self.state.merge_in_flight.clone();
        let Some(flight) = flight.filter(|flight| flight.claim == claim) else {
            return Err(NoLandInDoubt { claim });
        };
        let held = self.state.claims.get(&claim.0).cloned();
        let Some(held) = held.filter(|held| held.submitted.is_some() && held.work.is_some()) else {
            return Err(NoLandInDoubt { claim });
        };
        let dispatch = flight.dispatch;
        let mut effects = Vec::new();
        let pace = (Pace::AtOnce, now_ms);
        match flight.stage.clone() {
            MergeStage::Land { base, head } => {
                self.state.merge_in_flight = None;
                let pair = pick.unwrap_or((base, head));
                effects.extend(self.enter_doubt(flight, held, pair, pace));
            }
            MergeStage::Reconcile { base, head } => {
                if let Some(pair) = pick.filter(|pair| *pair != (base.clone(), head.clone())) {
                    self.state.merge_in_flight = None;
                    effects.extend(self.enter_doubt(flight, held, pair, pace));
                }
            }
            MergeStage::Prepare | MergeStage::Test { .. } | MergeStage::Unstaged => {
                let Some(pair) = pick.or_else(|| self.doubted_pair(claim)) else {
                    return Err(NoLandInDoubt { claim });
                };
                self.state.merge_in_flight = None;
                effects.extend(self.enter_doubt(flight, held, pair, pace));
            }
        }
        effects.extend(self.apply_reconciliation(dispatch, found, now_ms));
        Ok(effects)
    }
}
