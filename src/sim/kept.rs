//! How often a run reached the sites of a doubt that keeps the heads of its earlier `Land`s
//! (`coordinator::merging::doubt`): a pair kept, a pair dropped, a kept head sent to `Land`, a kept
//! head landed, and a `Prepare` made with the cap of kept heads reached. They are read from what
//! the core stored and what the host asked of the lander, not from the lander's faults, so a site
//! the traffic never reaches counts 0 whatever the lander did.

use std::collections::{BTreeMap, BTreeSet};

use crate::host::call::Request;
use crate::shell::STATE_KEY;
use crate::sim::driver::Sim;

/// The most earlier heads one doubt keeps (`doubt::MAX_KEPT_LANDS`, which is private to the core):
/// a `Prepared` of one more waits. `the_cap_of_kept_heads_is_the_cores` in `tests/simulator.rs`
/// would not see a change of it, so the sweep's cap count is what shows the cap is reached.
pub const KEPT_CAP: usize = 4;

/// How many times each site was reached.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct KeptSites {
    /// A pair the doubt keeps because a later `Land` replaced it.
    pub pair_kept: u64,
    /// A kept pair the core stopped keeping while the claim stayed in doubt: asked about, and not
    /// on main. The clear at the end of a doubt is not one.
    pub pair_dropped: u64,
    /// Distinct heads a doubt kept that a `Land` was then sent for (a resend is not another).
    pub kept_head_sent_to_land: u64,
    /// A head the doubt kept that is on main.
    pub kept_head_landed: u64,
    /// Times a claim's doubt held the most heads it keeps and a `Prepare` was then asked: once for
    /// each time at the cap, however many `Prepare`s it takes.
    pub prepare_at_cap: u64,
    /// The most earlier heads any one doubt kept at once (not a sum: the largest of the runs).
    pub most_kept_at_once: u64,
}

impl KeptSites {
    /// The counts of one more run added.
    pub fn add(&mut self, other: &KeptSites) {
        self.pair_kept += other.pair_kept;
        self.pair_dropped += other.pair_dropped;
        self.kept_head_sent_to_land += other.kept_head_sent_to_land;
        self.kept_head_landed += other.kept_head_landed;
        self.prepare_at_cap += other.prepare_at_cap;
        self.most_kept_at_once = self.most_kept_at_once.max(other.most_kept_at_once);
    }
}

/// What one claim's doubt holds in the stored state.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ClaimDoubt {
    /// The heads of the earlier `Land`s the doubt keeps.
    pub heads: Vec<String>,
    /// The claim's work is in doubt of a `Land` (the stored `in_doubt`): a pair that leaves a
    /// doubt that goes on was asked about, and one that leaves with the doubt's end was not.
    pub in_doubt: bool,
}

/// Watches a run, step after step.
#[derive(Debug, Default)]
pub struct KeptObserver {
    /// What each claim's doubt held at the last look.
    kept: BTreeMap<String, ClaimDoubt>,
    /// Every head any doubt has kept.
    ever_kept: BTreeSet<String>,
    landed: BTreeSet<String>,
    /// The kept heads already counted as sent to `Land`: a resend is the same event.
    sent: BTreeSet<String>,
    /// The claims at the cap that a `Prepare` already counted, until they leave the cap.
    capped: BTreeSet<String>,
    dispatches_seen: usize,
    crashes_seen: u64,
    sites: KeptSites,
}

impl KeptObserver {
    pub fn sites(&self) -> KeptSites {
        self.sites
    }

    /// Look at the core's stored state, the calls the host has made and what the lander landed.
    pub fn observe(&mut self, sim: &Sim) {
        let now = kept_heads(sim);
        // A crash reloads an older state: heads that come back or go are not the core's doing.
        if sim.crashes() == self.crashes_seen {
            self.compare(&now);
        } else {
            self.ever_kept
                .extend(now.values().flat_map(|doubt| doubt.heads.iter().cloned()));
            self.crashes_seen = sim.crashes();
        }
        let requests: Vec<&Request> = sim.dispatches()[self.dispatches_seen..]
            .iter()
            .map(|dispatch| &dispatch.request)
            .collect();
        self.count_calls(&requests, &now);
        self.dispatches_seen = sim.dispatches().len();
        for landing in sim.lander().history() {
            if self.ever_kept.contains(&landing.head) && self.landed.insert(landing.head.clone()) {
                self.sites.kept_head_landed += 1;
            }
        }
        self.kept = now;
    }

    fn compare(&mut self, now: &BTreeMap<String, ClaimDoubt>) {
        for (claim, doubt) in now {
            let before = self.kept.get(claim).map_or(0, |was| was.heads.len());
            self.sites.pair_kept += doubt.heads.len().saturating_sub(before) as u64;
            if doubt.in_doubt {
                self.sites.pair_dropped += before.saturating_sub(doubt.heads.len()) as u64;
            }
            self.ever_kept.extend(doubt.heads.iter().cloned());
            self.sites.most_kept_at_once =
                self.sites.most_kept_at_once.max(doubt.heads.len() as u64);
        }
    }

    fn count_calls(&mut self, requests: &[&Request], now: &BTreeMap<String, ClaimDoubt>) {
        self.capped.retain(|claim| {
            now.get(claim)
                .is_some_and(|doubt| doubt.heads.len() >= KEPT_CAP)
        });
        for request in requests {
            match request {
                Request::Land { head, .. } if self.ever_kept.contains(&head.0) => {
                    self.sites.kept_head_sent_to_land +=
                        u64::from(self.sent.insert(head.0.clone()));
                }
                Request::Prepare { claim, .. } => {
                    let key = claim.0.to_string();
                    let at_cap = now
                        .get(&key)
                        .is_some_and(|doubt| doubt.heads.len() >= KEPT_CAP);
                    if at_cap && self.capped.insert(key) {
                        self.sites.prepare_at_cap += 1;
                    }
                }
                Request::Test { .. }
                | Request::Land { .. }
                | Request::Trial { .. }
                | Request::ReadHead { .. }
                | Request::Reconcile { .. } => {}
            }
        }
    }
}

/// What each claim's doubt holds, from the stored state, by claim.
fn kept_heads(sim: &Sim) -> BTreeMap<String, ClaimDoubt> {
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
        if !held["work"].is_object() {
            continue;
        }
        let heads: Vec<String> = held["work"]["earlier_lands"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|pair| pair[1].as_str().map(str::to_owned))
            .collect();
        let in_doubt = held["work"]["in_doubt"].as_bool().unwrap_or(false);
        found.insert(claim.clone(), ClaimDoubt { heads, in_doubt });
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{AgentId, ClaimId, CommitId};

    fn doubt(heads: &[&str], in_doubt: bool) -> BTreeMap<String, ClaimDoubt> {
        let heads = heads.iter().map(|head| (*head).to_string()).collect();
        BTreeMap::from([("1".to_string(), ClaimDoubt { heads, in_doubt })])
    }

    fn land(head: &str) -> Request {
        Request::Land {
            base: CommitId("b".into()),
            head: CommitId(head.into()),
        }
    }

    fn prepare() -> Request {
        Request::Prepare {
            claim: ClaimId(1),
            agent: AgentId("a".into()),
            fork_commit: CommitId("f".into()),
            scopes: Vec::new(),
        }
    }

    #[test]
    fn a_pair_is_dropped_only_while_the_doubt_goes_on() {
        let mut seen = KeptObserver::default();
        seen.compare(&doubt(&["a", "b"], true));
        seen.kept = doubt(&["a", "b"], true);
        seen.compare(&doubt(&["a"], true));
        assert_eq!(seen.sites().pair_dropped, 1, "asked about, and not on main");
        seen.kept = doubt(&["a"], true);
        seen.compare(&doubt(&[], false));
        assert_eq!(
            seen.sites().pair_dropped,
            1,
            "the end of the doubt clears them unasked"
        );
    }

    #[test]
    fn a_kept_head_sent_to_land_again_is_the_same_event() {
        let mut seen = KeptObserver::default();
        seen.compare(&doubt(&["a"], true));
        let requests = [land("a"), land("a"), land("c")];
        let requests: Vec<&Request> = requests.iter().collect();
        seen.count_calls(&requests, &doubt(&["a"], true));
        assert_eq!(seen.sites().kept_head_sent_to_land, 1);
    }

    #[test]
    fn prepares_at_the_cap_are_one_event_until_the_claim_leaves_the_cap() {
        let mut seen = KeptObserver::default();
        let at_cap = doubt(&["a", "b", "c", "d"], true);
        let requests = [prepare(), prepare()];
        let requests: Vec<&Request> = requests.iter().collect();
        seen.count_calls(&requests, &at_cap);
        seen.count_calls(&requests, &at_cap);
        assert_eq!(seen.sites().prepare_at_cap, 1);
        seen.count_calls(&requests, &doubt(&["a"], true));
        seen.count_calls(&requests, &at_cap);
        assert_eq!(seen.sites().prepare_at_cap, 2, "a second time at the cap");
    }
}
