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
    /// on main.
    pub pair_dropped: u64,
    /// A `Land` of a head the doubt kept.
    pub kept_head_sent_to_land: u64,
    /// A head the doubt kept that is on main.
    pub kept_head_landed: u64,
    /// A `Prepare` asked while a doubt held the most heads it keeps.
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

/// Watches a run, step after step.
#[derive(Debug, Default)]
pub struct KeptObserver {
    /// The heads each claim's doubt kept at the last look.
    kept: BTreeMap<String, Vec<String>>,
    /// Every head any doubt has kept.
    ever_kept: BTreeSet<String>,
    landed: BTreeSet<String>,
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
            self.ever_kept.extend(now.values().flatten().cloned());
            self.crashes_seen = sim.crashes();
        }
        self.look_at_calls(sim, &now);
        for landing in sim.lander().history() {
            if self.ever_kept.contains(&landing.head) && self.landed.insert(landing.head.clone()) {
                self.sites.kept_head_landed += 1;
            }
        }
        self.kept = now;
    }

    fn compare(&mut self, now: &BTreeMap<String, Vec<String>>) {
        for (claim, heads) in now {
            let before = self.kept.get(claim).map_or(0, Vec::len);
            if heads.len() > before {
                self.sites.pair_kept += (heads.len() - before) as u64;
            }
            if heads.len() < before {
                self.sites.pair_dropped += (before - heads.len()) as u64;
            }
            self.ever_kept.extend(heads.iter().cloned());
            self.sites.most_kept_at_once = self.sites.most_kept_at_once.max(heads.len() as u64);
        }
    }

    fn look_at_calls(&mut self, sim: &Sim, now: &BTreeMap<String, Vec<String>>) {
        let at_cap = now.values().any(|heads| heads.len() >= KEPT_CAP);
        for dispatch in &sim.dispatches()[self.dispatches_seen..] {
            match &dispatch.request {
                Request::Land { head, .. } if self.ever_kept.contains(&head.0) => {
                    self.sites.kept_head_sent_to_land += 1;
                }
                Request::Prepare { .. } if at_cap => self.sites.prepare_at_cap += 1,
                Request::Prepare { .. }
                | Request::Test { .. }
                | Request::Land { .. }
                | Request::Trial { .. }
                | Request::ReadHead { .. }
                | Request::Reconcile { .. } => {}
            }
        }
        self.dispatches_seen = sim.dispatches().len();
    }
}

/// The heads of the earlier `Land`s each claim's doubt holds, from the stored state, by claim.
fn kept_heads(sim: &Sim) -> BTreeMap<String, Vec<String>> {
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
        found.insert(claim.clone(), heads);
    }
    found
}
