//! How often a run reached the contention path of the merge: a `Prepare` answered `MainMoved`, a
//! claim rejected for it, the backoff a move starts, and a claim held up behind one that waits. They
//! are read from the core's stored state and event log, not from the lander's faults, except the
//! `Prepare`s answered (the lander is the one that answers them).

use std::collections::{BTreeMap, BTreeSet};

use crate::protocol::EventKind;
use crate::shell::STATE_KEY;
use crate::sim::driver::Sim;

/// How many times each site was reached.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MovedSites {
    /// `Prepare`s the lander answered `MainMoved`.
    pub prepares_answered: u64,
    /// Claims rejected with the contention reason (never an infrastructure one).
    pub rejected_as_contention: u64,
    /// Claims rejected as infrastructure (a different reason, counted to show the two are not mixed
    /// up).
    pub rejected_as_infrastructure: u64,
    /// Backoffs a move started: a claim's stored `moved` rising.
    pub backoffs_started: u64,
    /// Pairs of claims that were both alive while one backed off and the other was a submitted claim
    /// no move had touched: each pair counts once. It does not show that the other claim waited
    /// undispatched (review holds and other backoffs are in it too).
    pub pairs_alive_in_a_backoff: u64,
}

impl MovedSites {
    /// The counts of one more run added.
    pub fn add(&mut self, other: &MovedSites) {
        self.prepares_answered += other.prepares_answered;
        self.rejected_as_contention += other.rejected_as_contention;
        self.rejected_as_infrastructure += other.rejected_as_infrastructure;
        self.backoffs_started += other.backoffs_started;
        self.pairs_alive_in_a_backoff += other.pairs_alive_in_a_backoff;
    }
}

/// One claim's merge state in the stored state.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ClaimMove {
    /// How many `MainMoved` answers the submission has had.
    pub moved: u64,
    /// When the claim may be dispatched again, if it waits.
    pub retry_at_ms: Option<u64>,
    /// The claim has a submission that has not merged or been rejected.
    pub submitted: bool,
}

impl ClaimMove {
    /// The claim was answered `MainMoved` and waits for its backoff to end.
    fn is_backing_off(&self, now_ms: u64) -> bool {
        self.moved > 0 && self.retry_at_ms.is_some_and(|at| at > now_ms)
    }

    /// A submitted claim that no move has touched.
    fn waits_unmoved(&self) -> bool {
        self.submitted && self.moved == 0
    }
}

/// Watches a run, step after step.
#[derive(Debug, Default)]
pub struct MovedObserver {
    moved: BTreeMap<String, u64>,
    held: BTreeSet<(String, String)>,
    crashes_seen: u64,
    sites: MovedSites,
}

impl MovedObserver {
    pub fn sites(&self) -> MovedSites {
        self.sites
    }

    /// Look at the stored state and the event log.
    pub fn observe(&mut self, sim: &Sim) {
        let claims = claims_of(sim);
        let now_ms = sim.now_ms();
        self.look_at_state(&claims, now_ms, sim.crashes());
        let (events, _) = sim.store().events();
        let mut contention = BTreeSet::new();
        let mut infrastructure = BTreeSet::new();
        for event in events.iter() {
            if let EventKind::SubmitRejected { claim, reason } = &event.kind {
                if reason.contains("contention, not a code failure") {
                    contention.insert(claim.0);
                }
                if crate::sim::merge_check::is_infra_rejection(reason) {
                    infrastructure.insert(claim.0);
                }
            }
        }
        self.sites.rejected_as_contention = contention.len() as u64;
        self.sites.rejected_as_infrastructure = infrastructure.len() as u64;
    }

    /// `claims` as of `crashes` crashes of the host. A crash reloads an older state: a `moved` that
    /// falls back and rises again is not a backoff, so a step that crashed only notes the counts.
    fn look_at_state(&mut self, claims: &BTreeMap<String, ClaimMove>, now_ms: u64, crashes: u64) {
        if crashes == self.crashes_seen {
            self.count_state(claims, now_ms);
        } else {
            self.moved = claims
                .iter()
                .map(|(claim, held)| (claim.clone(), held.moved))
                .collect();
            self.crashes_seen = crashes;
        }
    }

    fn count_state(&mut self, claims: &BTreeMap<String, ClaimMove>, now_ms: u64) {
        // A claim that is gone (rejected, merged) is forgotten: a resubmission counts its own moves.
        self.moved.retain(|claim, _| claims.contains_key(claim));
        for (claim, held) in claims {
            let before = self.moved.get(claim).copied().unwrap_or(0);
            self.sites.backoffs_started += held.moved.saturating_sub(before);
            self.moved.insert(claim.clone(), held.moved);
        }
        let backing_off = claims
            .iter()
            .filter(|(_, held)| held.is_backing_off(now_ms));
        for (waiting, _) in claims.iter().filter(|(_, held)| held.waits_unmoved()) {
            for (behind, _) in backing_off.clone() {
                if self.held.insert((behind.clone(), waiting.clone())) {
                    self.sites.pairs_alive_in_a_backoff += 1;
                }
            }
        }
    }
}

/// Whether a submitted claim is waiting out the backoff of a move: the traffic then lets the clock
/// run to the next wake.
pub fn waiting_out_a_move(sim: &Sim) -> bool {
    let now_ms = sim.now_ms();
    claims_of(sim)
        .values()
        .any(|held| held.is_backing_off(now_ms))
}

fn claims_of(sim: &Sim) -> BTreeMap<String, ClaimMove> {
    let mut found = BTreeMap::new();
    let Some(text) = sim.store().entries().get(STATE_KEY) else {
        return found;
    };
    let Ok(state) = serde_json::from_str::<serde_json::Value>(text) else {
        return found;
    };
    let Some(claims) = state["claims"].as_object() else {
        return found;
    };
    for (claim, held) in claims {
        let work = &held["work"];
        if !work.is_object() {
            continue;
        }
        found.insert(
            claim.clone(),
            ClaimMove {
                moved: work["moved"].as_u64().unwrap_or(0),
                retry_at_ms: work["retry_at_ms"].as_u64(),
                submitted: held["submitted"].is_u64(),
            },
        );
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claim(moved: u64, retry_at_ms: Option<u64>, submitted: bool) -> ClaimMove {
        ClaimMove {
            moved,
            retry_at_ms,
            submitted,
        }
    }

    #[test]
    fn two_runs_add_field_by_field() {
        let one = MovedSites {
            prepares_answered: 1,
            rejected_as_contention: 2,
            rejected_as_infrastructure: 3,
            backoffs_started: 4,
            pairs_alive_in_a_backoff: 5,
        };
        let mut total = one;
        total.add(&one);
        assert_eq!(
            total,
            MovedSites {
                prepares_answered: 2,
                rejected_as_contention: 4,
                rejected_as_infrastructure: 6,
                backoffs_started: 8,
                pairs_alive_in_a_backoff: 10,
            }
        );
    }

    #[test]
    fn a_claim_backs_off_until_its_retry_time_and_only_after_a_move() {
        assert!(claim(1, Some(10), true).is_backing_off(9));
        assert!(
            !claim(1, Some(10), true).is_backing_off(10),
            "its time came"
        );
        assert!(
            !claim(0, Some(10), true).is_backing_off(0),
            "no move, no backoff"
        );
        assert!(!claim(1, None, true).is_backing_off(0));
    }

    #[test]
    fn only_a_submitted_claim_no_move_touched_waits_unmoved() {
        assert!(claim(0, None, true).waits_unmoved());
        assert!(!claim(1, None, true).waits_unmoved());
        assert!(!claim(0, None, false).waits_unmoved());
    }

    #[test]
    fn a_step_that_crashed_only_notes_the_counts_and_a_calm_one_counts_the_rises() {
        let mut seen = MovedObserver::default();
        let with = |moved: u64| BTreeMap::from([("1".to_string(), claim(moved, Some(100), true))]);
        seen.look_at_state(&with(2), 0, 0);
        assert_eq!(
            seen.sites().backoffs_started,
            2,
            "no crash: the rises count"
        );
        seen.look_at_state(&with(1), 1, 1);
        assert_eq!(
            seen.sites().backoffs_started,
            2,
            "a crash reloaded an older state"
        );
        seen.look_at_state(&with(2), 2, 1);
        assert_eq!(
            seen.sites().backoffs_started,
            3,
            "calm again: one rise from the reloaded 1"
        );
        seen.look_at_state(&with(5), 3, 2);
        assert_eq!(
            seen.sites().backoffs_started,
            3,
            "a crash can reload a higher count too: it is noted, not counted"
        );
        seen.look_at_state(&with(5), 4, 2);
        assert_eq!(
            seen.sites().backoffs_started,
            3,
            "and nothing rose after it"
        );
    }

    #[test]
    fn a_claim_that_is_gone_is_forgotten_so_a_resubmission_counts_its_own_moves() {
        let mut seen = MovedObserver::default();
        let with = |moved: u64| BTreeMap::from([("1".to_string(), claim(moved, Some(100), true))]);
        seen.count_state(&with(3), 0);
        assert_eq!(seen.sites().backoffs_started, 3);
        seen.count_state(&BTreeMap::new(), 1);
        seen.count_state(&with(1), 2);
        assert_eq!(
            seen.sites().backoffs_started,
            4,
            "the new submission's one move"
        );
    }

    #[test]
    fn a_backoff_counts_each_rise_of_moved_and_a_pair_held_counts_once() {
        let mut seen = MovedObserver::default();
        let step = |moved: u64| {
            BTreeMap::from([
                ("1".to_string(), claim(moved, Some(100), true)),
                ("2".to_string(), claim(0, None, true)),
            ])
        };
        seen.count_state(&step(1), 0);
        seen.count_state(&step(1), 5);
        assert_eq!(seen.sites().backoffs_started, 1, "one rise");
        assert_eq!(
            seen.sites().pairs_alive_in_a_backoff,
            1,
            "claim 2 behind claim 1, once"
        );
        seen.count_state(&step(3), 6);
        assert_eq!(seen.sites().backoffs_started, 3, "two more rises");
        seen.count_state(&step(3), 200);
        assert_eq!(
            seen.sites().pairs_alive_in_a_backoff,
            1,
            "nothing backs off after its time"
        );
    }
}
