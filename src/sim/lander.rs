//! The simulated merge path: a git host with one `main`, and the lander in front of it that
//! answers the host's calls. The lander is honest (`docs/proposals/real-use.md`, C6 and C7): it
//! answers `Reconcile` and a repeated `Land` by whether the head is on main, and it never applies
//! a `Land` whose base is not main, which it refuses as a compare-and-swap (the answer is
//! `Unknown`, as GitHub's stale `beforeOid` is).
//!
//! With a seed (`with_faults`) the path is also asynchronous like CI: `plan` decides, for each
//! call, when the lander runs it, whether it runs at all, whether and when its reply arrives, and
//! whether the reply is sent twice. `execute` then does the call's work and gives the true answer.
//! Without a seed every call runs and is answered at once.

use std::collections::{BTreeMap, BTreeSet};

use crate::host::call::{Call, CallAnswer, Refusal, Request, TestFailure, TrialResult};
use crate::merge::LAND_CALL_TIMEOUT_MS;
use crate::protocol::CommitId;
use crate::sim::rng::Rng;

/// Main before anything lands. It is not the head the agents declare in their `Hello`
/// (`driver::BASE`), so a dispatch built on the declared head names a commit main never held.
pub const MAIN0: &str = "1111111111111111111111111111111111111111";

/// Out of every this-many seeds, all but those that leave remainder 0 (`doubt_mode`) run in doubt
/// mode. The first `Land` of the run is refused as rate limited, so it is left in doubt and read
/// as not landed; the `Land` sent again then loses its candidate, so the core waits in doubt and
/// prepares the doubted pair again, and `prepared()` sends it on to `Land` with its doubt still
/// held. Without this a run has two or three `Land`s and that path, which a core that forgot the
/// doubt on it would break, is almost never taken. The seeds that were pinned
/// (`tests/simulator-regressions.txt`, 5000397 and 2796343632) leave remainder 0, so their scripts
/// stay as they were.
const DOUBT_MODE_EVERY: u64 = 3;

/// Out of the doubt-mode seeds, those whose git changes under the run (`git_change_mode`): the lander
/// makes a different head of the same fork on the same main after a `Land` was left in doubt, as a
/// git upgrade does. Every other seed keeps the lander's draws as they were.
const GIT_CHANGE_EVERY: u64 = 2;

/// Whether `seed` runs with a git that changes: it is a doubt-mode seed, and every other third of
/// seeds (`seed / 3` even) among them. So the pinned regression seeds, which leave remainder 0 of
/// `DOUBT_MODE_EVERY`, are untouched.
pub fn git_change_mode(seed: u64) -> bool {
    doubt_mode(seed) && (seed / DOUBT_MODE_EVERY).is_multiple_of(GIT_CHANGE_EVERY)
}

/// Out of the seeds that are not in doubt mode, those whose lander answers a `Prepare` that main
/// moved under (`contention_mode`): one in four of the non-doubt thirds (`seed % 12` is 3), so the pinned regression seeds (5000397, 2796343632: `seed / 3` leaves 3 and 0), the doubt-mode
/// seeds and the git-change seeds keep their draws.
const CONTENTION_EVERY: u64 = 4;

/// Whether `seed` runs with a lander that says main moved under a `Prepare`.
pub fn contention_mode(seed: u64) -> bool {
    seed % (DOUBT_MODE_EVERY * CONTENTION_EVERY) == DOUBT_MODE_EVERY
}

/// The most consecutive `Prepare`s of one fork commit a contention run answers `MainMoved`. The
/// core rejects the claim at its fifth, `MAX_MAIN_MOVED`, so a streak of five or six reaches that.
const MOST_MOVES_UNDER_A_FORK: usize = 6;

/// The most times the git changes in one run: each change gives the next `Prepare` of a fork a new
/// head, so it bounds how many heads one doubt can collect (five need four changes).
const MAX_GIT_CHANGES: u32 = 9;

/// The chance that a `Prepare` of a doubted run finds the git changed, and, of those, that it is a
/// change back to an earlier version (so that the head made then is made again, and the core finds
/// it among the heads its doubt kept).
const GIT_CHANGE_CHANCE: f64 = 0.95;
const GIT_ROLLBACK_CHANCE: f64 = 0.25;

/// A change back happens only once the git has changed this many times, so that the heads of a
/// doubt can pile up to the cap before one of them is sent to `Land` again and ends it.
const GIT_ROLLBACK_FROM: u32 = 5;

/// Of the `Prepare`s of work another git's head landed, how many conflict with their own landing
/// (the lander refuses with the conflict) and how many leave nothing to add (the work is on main),
/// out of a hundred; the rest make a second copy.
const GIT_COPY_CONFLICT_PERCENT: usize = 20;
const GIT_COPY_EMPTY_PERCENT: usize = 20;

/// What a rebase of work that is already on main comes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rebase {
    Conflicts,
    Empty,
}

/// The refusal a conflicting rebase gets.
fn conflict_refused() -> CallAnswer {
    CallAnswer::Refused {
        refusal: Refusal::Conflict {
            files: vec!["src/a.rs".to_string()],
            total: None,
        },
    }
}

/// How long past the adapter's deadline for a `Land` a late copy of it runs, at least: the deadline
/// answers `Unknown` and leaves the claim in doubt, the resend is told the candidate is missing,
/// the core `Prepare`s the next head, and only then does the copy land its own.
const LATE_COPY_AFTER_DEADLINE_MS: u64 = 30_000;

/// How much longer, at most, past `LATE_COPY_AFTER_DEADLINE_MS` a late copy waits.
const LATE_COPY_SPREAD_MS: usize = 90_000;

/// How long at least a `Land` of the doubted head waits to run, so that it is still out when the
/// step ends and a checker reads the merge at `Land`.
const DOUBT_MODE_LAND_DELAY_MS: u64 = 1_000;

/// Whether `seed` runs in doubt mode: the lander walks the doubted `Land` through a re-sent `Land`
/// and a `Prepare` in doubt, and the traffic waits a doubt out (`Traffic::step`) instead of leaving
/// the run to end inside it.
pub fn doubt_mode(seed: u64) -> bool {
    !seed.is_multiple_of(DOUBT_MODE_EVERY)
}

/// How many merge calls in a row a rate limit refuses once it starts.
const RATE_LIMIT_MS: u64 = 15_000;

/// How a call for a poisoned commit is cut off, and for how many calls: all of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Poison {
    AtPrepare,
    AtTest,
}

/// A commit on main's first-parent history after `MAIN0`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Landing {
    pub head: String,
    /// The main the head was made on: its first parent.
    pub parent: String,
    /// The fork commit the head was made from. `None` for a commit someone else pushed to main.
    pub fork: Option<String>,
}

#[derive(Debug, Clone)]
struct Candidate {
    fork: String,
    /// The main the head was prepared on.
    base: String,
}

/// What the lander does with one call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fate {
    /// It runs and its answer is sent.
    Reply,
    /// It runs and the answer is `Unknown`.
    Unknown,
    /// It runs, and a push it made stands, but no answer is ever sent. The adapter's deadline
    /// answers instead. For a `Land` this is a push followed by a lost reply.
    Lost,
    /// It never runs and no answer is sent: a timeout.
    NeverRuns,
    /// The lander is rate limited: nothing runs and `Unknown` comes back at once.
    RateLimited,
    /// A commit that cuts the path off every time: nothing runs and `Unknown` comes back at once.
    CutOff,
}

/// When and how one call goes: all times are delays from now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    /// How long until the lander runs the call: a long delay is a call that arrives late.
    pub run_after_ms: u64,
    pub fate: Fate,
    /// How long after running the reply is sent.
    pub reply_after_ms: u64,
    /// When the reply is sent a second time, after the first.
    pub repeat_after_ms: Option<u64>,
}

impl Plan {
    /// Run at once, answer at once, once.
    pub const PROMPT: Plan = Plan {
        run_after_ms: 0,
        fate: Fate::Reply,
        reply_after_ms: 0,
        repeat_after_ms: None,
    };
}

/// The faults the lander has injected, by name, for the tests that the seeds reach every one.
pub type FaultCounts = BTreeMap<&'static str, u64>;

#[derive(Debug)]
struct Chaos {
    rng: Rng,
    /// The seed is in doubt mode (`DOUBT_MODE_EVERY`).
    doubt_mode: bool,
    /// The head whose `Land` was refused as rate limited: the first `Land` of the run, in doubt
    /// mode only. No other head is refused.
    refused_heads: BTreeSet<String>,
    /// The heads whose next `Land` loses its candidate, so that it is answered `CandidateMissing`.
    lose_candidate_of: BTreeSet<String>,
    /// The lander says main moved under a `Prepare` (`contention_mode`).
    contention: bool,
    /// Draws of the contention faults, apart from `rng` so that no other seed's draws move.
    contention_rng: Rng,
    /// How many more `Prepare`s of each fork commit are answered `MainMoved`; a fork is in the map
    /// once its streak was drawn.
    moves_left: BTreeMap<String, usize>,
    /// The git changes under the run (`git_change_mode`).
    git_changes: bool,
    /// Draws of the git-change faults, apart from `rng` so that no other seed's draws move.
    git_rng: Rng,
    /// How many times the git has changed: the next head of a fork is made with this many.
    generation: u32,
    /// How many more heads have their first `Land` left in doubt.
    refusals_left: u32,
    /// Heads whose first `Land` runs late (`LATE_COPY_MS`) and whose resend is told the candidate
    /// is missing, though the late copy still lands them.
    late_pending: BTreeSet<String>,
    report_missing: BTreeSet<String>,
    seen_forks: BTreeSet<String>,
    limited_until_ms: u64,
    /// Reconcile answers still owed as `Unknown`.
    reconcile_unknowns: u32,
    /// Heads whose tests flip between failing and passing, and whether their next run passes.
    flaky: BTreeMap<String, bool>,
    judged: BTreeSet<String>,
    faults: FaultCounts,
}

impl Chaos {
    fn bump(&mut self, fault: &'static str) {
        *self.faults.entry(fault).or_insert(0) += 1;
    }
}

#[derive(Debug)]
pub struct Lander {
    main: String,
    history: Vec<Landing>,
    candidates: BTreeMap<String, Candidate>,
    /// The fork commit each head was made from, kept when the candidate ref is lost.
    head_fork: BTreeMap<String, String>,
    landed_forks: BTreeSet<String>,
    /// How many times the git had changed when each head was made, and when each landed fork
    /// commit's head was.
    head_generation: BTreeMap<String, u32>,
    landed_at_generation: BTreeMap<String, u32>,
    /// What another git's rebase of landed work came to, by (fork commit, git generation, main):
    /// a rebase of the same commit with the same git onto the same main always gives the same
    /// answer, so it is drawn once per triple. `None` is a second copy.
    rebases_of_landed_work: BTreeMap<(String, u32, String), Option<Rebase>>,
    /// Calls cut off before they could finish, by fork commit: what an infrastructure failure
    /// the core counts against that submission is made of.
    cutoffs: BTreeMap<String, u32>,
    chaos: Option<Chaos>,
    /// How long main's history was when each call was issued, by call and dispatch.
    issued_at: BTreeMap<(u64, u64), usize>,
    /// Commits whose calls are cut off, and at which stage.
    poisoned: BTreeMap<String, Poison>,
    /// Every `Test` finds its candidate gone and is reported as passing all the same.
    stale_tests: bool,
    /// How many of the next `ReadHead` calls are cut off before they run.
    refused_head_reads: u32,
    /// Every call reaches the lander this long after it is issued, with or without faults.
    late_runs_ms: u64,
    /// How many calls the lander has run, not counting those still on their way.
    runs: usize,
    /// Every reply is sent this long after the call runs, with or without faults.
    slow_replies_ms: u64,
    /// Every reply is sent a second time this long after the first, with or without faults.
    repeat_replies_ms: Option<u64>,
}

impl Default for Lander {
    fn default() -> Self {
        Self::new()
    }
}

/// A head made from `fork` on `base`: the same for the same pair, as the deterministic rebase
/// makes it (requirement 7).
fn candidate_head(fork: &str, base: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in fork.bytes().chain([0]).chain(base.bytes()) {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}{:016x}{:08x}", hash.rotate_left(21), hash >> 32)
}

fn tests_failed() -> CallAnswer {
    CallAnswer::Refused {
        refusal: Refusal::TestsFailed {
            failure: TestFailure {
                exit_code: 1,
                stdout: String::new(),
                stderr: String::new(),
            },
        },
    }
}

impl Lander {
    /// An honest lander with no faults: every call runs and is answered at once.
    pub fn new() -> Self {
        Self {
            main: MAIN0.to_string(),
            history: Vec::new(),
            candidates: BTreeMap::new(),
            head_fork: BTreeMap::new(),
            landed_forks: BTreeSet::new(),
            head_generation: BTreeMap::new(),
            landed_at_generation: BTreeMap::new(),
            rebases_of_landed_work: BTreeMap::new(),
            cutoffs: BTreeMap::new(),
            chaos: None,
            issued_at: BTreeMap::new(),
            poisoned: BTreeMap::new(),
            stale_tests: false,
            refused_head_reads: 0,
            late_runs_ms: 0,
            runs: 0,
            slow_replies_ms: 0,
            repeat_replies_ms: None,
        }
    }

    /// Inject the faults of `seed`.
    pub fn with_faults(mut self, seed: u64) -> Self {
        self.chaos = Some(Chaos {
            rng: Rng::new(seed ^ 0x6c61_6e64_6572),
            doubt_mode: doubt_mode(seed),
            refused_heads: BTreeSet::new(),
            lose_candidate_of: BTreeSet::new(),
            contention: contention_mode(seed),
            contention_rng: Rng::new(seed ^ 0x6d6f_7665_6421),
            moves_left: BTreeMap::new(),
            git_changes: git_change_mode(seed),
            git_rng: Rng::new(seed ^ 0x6769_7463_6867),
            generation: 0,
            refusals_left: 0,
            late_pending: BTreeSet::new(),
            report_missing: BTreeSet::new(),
            seen_forks: BTreeSet::new(),
            limited_until_ms: 0,
            reconcile_unknowns: 0,
            flaky: BTreeMap::new(),
            judged: BTreeSet::new(),
            faults: FaultCounts::new(),
        });
        self
    }

    /// Send every reply `ms` after the call runs, for a script that needs a call to stay out.
    pub fn slow_replies(&mut self, ms: u64) {
        self.slow_replies_ms = ms;
    }

    /// Have every call reach the lander `ms` after the host issues it, for a script that kills the
    /// host while a call is on its way.
    pub fn late_runs(&mut self, ms: u64) {
        self.late_runs_ms = ms;
    }

    /// Send every reply a second time `ms` after the first.
    pub fn repeat_replies(&mut self, ms: u64) {
        self.repeat_replies_ms = Some(ms);
    }

    /// How many calls the lander has run so far: a call that arrives late has not run yet.
    pub fn runs(&self) -> usize {
        self.runs
    }

    /// How many candidate refs the lander holds.
    #[cfg(test)]
    pub(crate) fn candidate_count(&self) -> usize {
        self.candidates.len()
    }

    pub fn main(&self) -> &str {
        &self.main
    }

    /// Main's first-parent history after `MAIN0`, oldest first.
    pub fn history(&self) -> &[Landing] {
        &self.history
    }

    /// Whether `commit` is main or on its first-parent history.
    pub fn on_main(&self, commit: &str) -> bool {
        commit == MAIN0 || self.history.iter().any(|landing| landing.head == commit)
    }

    /// How many calls were cut off before they finished, by fork commit.
    pub fn cutoffs(&self) -> &BTreeMap<String, u32> {
        &self.cutoffs
    }

    /// The fork commits every call for which is cut off at one stage.
    pub fn poisoned(&self) -> Vec<String> {
        self.poisoned.keys().cloned().collect()
    }

    /// Lose the candidate of every `Test` and report the head as tested.
    #[cfg(test)]
    pub(crate) fn report_lost_candidates_as_tested(&mut self) {
        self.stale_tests = true;
    }

    /// Lose every candidate ref, as a sweep or an operator would.
    pub fn lose_candidates(&mut self) {
        self.candidates.clear();
    }

    /// Cut off the next `count` head reads: nothing runs and `Unknown` comes back at once.
    #[cfg(test)]
    pub(crate) fn refuse_head_reads(&mut self, count: u32) {
        self.refused_head_reads = count;
    }

    /// Cut off every call for `fork` at its `Prepare`, or at its `Test` when `at_test`.
    #[cfg(test)]
    pub(crate) fn poison(&mut self, fork: &str, at_test: bool) {
        let stage = if at_test {
            Poison::AtTest
        } else {
            Poison::AtPrepare
        };
        self.poisoned.insert(fork.to_string(), stage);
    }

    /// The faults injected so far, by name.
    pub fn faults(&self) -> FaultCounts {
        self.chaos
            .as_ref()
            .map(|chaos| chaos.faults.clone())
            .unwrap_or_default()
    }

    /// The fork commit a call is about, if it is about a submission.
    fn fork_of(&self, request: &Request) -> Option<String> {
        match request {
            Request::Prepare { fork_commit, .. } => Some(fork_commit.0.clone()),
            Request::Test { head, .. } | Request::Land { head, .. } => {
                self.head_fork.get(&head.0).cloned()
            }
            Request::Trial { .. } | Request::ReadHead { .. } | Request::Reconcile { .. } => None,
        }
    }

    /// Decide what happens to `call`, which the host issued at `now_ms`.
    pub fn plan(&mut self, call: &Call, now_ms: u64) -> Plan {
        self.maybe_poison(&call.request);
        if matches!(call.request, Request::ReadHead { .. }) && self.refused_head_reads > 0 {
            self.refused_head_reads -= 1;
            return Plan {
                fate: Fate::CutOff,
                ..Plan::PROMPT
            };
        }
        if let Some(fork) = self.fork_of(&call.request) {
            if self.is_poisoned_at(&fork, &call.request) {
                if let Some(chaos) = self.chaos.as_mut() {
                    chaos.bump("cut_off_always");
                }
                return Plan {
                    fate: Fate::CutOff,
                    ..Plan::PROMPT
                };
            }
        }
        if self.chaos.is_none() {
            return Plan {
                run_after_ms: self.late_runs_ms,
                reply_after_ms: self.slow_replies_ms,
                repeat_after_ms: self.repeat_replies_ms,
                ..Plan::PROMPT
            };
        }
        self.issued_at
            .insert((call.id.0, call.dispatch_id.0), self.history.len());
        self.maybe_push_to_main();
        self.maybe_lose_candidate(&call.request);
        let fate = self.fate_of(&call.request, now_ms);
        let Some(chaos) = self.chaos.as_mut() else {
            return Plan::PROMPT;
        };
        let (mut run_after_ms, reply_after_ms) = timings(&mut chaos.rng, fate);
        let doubted = match &call.request {
            Request::Land { head, .. } => chaos.refused_heads.contains(&head.0),
            Request::Prepare { .. }
            | Request::Test { .. }
            | Request::Trial { .. }
            | Request::ReadHead { .. }
            | Request::Reconcile { .. } => false,
        };
        if doubted && fate != Fate::RateLimited {
            // The `Land` is still out when the step ends, so a checker sees the merge at `Land`.
            run_after_ms = run_after_ms.max(DOUBT_MODE_LAND_DELAY_MS);
        }
        if let Request::Land { head, .. } = &call.request {
            if chaos.late_pending.remove(&head.0) {
                let spread = chaos.git_rng.below(LATE_COPY_SPREAD_MS) as u64;
                run_after_ms = LAND_CALL_TIMEOUT_MS + LATE_COPY_AFTER_DEADLINE_MS + spread;
            }
        }
        let repeat = chaos.rng.chance(0.08);
        let repeat_after_ms = repeat.then(|| 1 + chaos.rng.below(30_000) as u64);
        if run_after_ms > 0 {
            chaos.bump("delayed");
        }
        if reply_after_ms > 0 {
            chaos.bump("reply_delayed");
        }
        if repeat {
            chaos.bump("duplicated");
        }
        Plan {
            run_after_ms,
            fate,
            reply_after_ms,
            repeat_after_ms,
        }
    }

    /// The first time a fork commit is prepared, it may be one that cuts the path off every time.
    fn maybe_poison(&mut self, request: &Request) {
        let (Request::Prepare { fork_commit, .. }, Some(chaos)) = (request, self.chaos.as_mut())
        else {
            return;
        };
        if let Some(stage) = chaos.roll_poison(&fork_commit.0) {
            self.poisoned.insert(fork_commit.0.clone(), stage);
        }
    }

    /// Someone else pushes to main.
    fn maybe_push_to_main(&mut self) {
        let Some(chaos) = self.chaos.as_mut() else {
            return;
        };
        // While the git is still changing under a doubt, nobody else moves main: a move ends the
        // doubt, and the chain of heads the sweep wants to reach would end with it. The reconcile
        // answers `Unknown` no more either, which only slows the chain.
        if chaos.changing_git() || !chaos.rng.chance(0.1) {
            return;
        }
        chaos.bump("pushed_to_main");
        let head = candidate_head("someone else", &self.main);
        let parent = std::mem::replace(&mut self.main, head.clone());
        self.history.push(Landing {
            head,
            parent,
            fork: None,
        });
    }

    /// The candidate ref a head is kept on goes missing.
    fn maybe_lose_candidate(&mut self, request: &Request) {
        let (Request::Test { head, .. } | Request::Land { head, .. }) = request else {
            return;
        };
        let Some(chaos) = self.chaos.as_mut() else {
            return;
        };
        let forced =
            matches!(request, Request::Land { .. }) && chaos.lose_candidate_of.remove(&head.0);
        if (chaos.rng.chance(0.08) || forced) && self.candidates.remove(&head.0).is_some() {
            chaos.bump("candidate_lost");
        }
    }

    fn fate_of(&mut self, request: &Request, now_ms: u64) -> Fate {
        let Some(chaos) = self.chaos.as_mut() else {
            return Fate::Reply;
        };
        if now_ms < chaos.limited_until_ms {
            chaos.bump("rate_limited");
            return Fate::RateLimited;
        }
        let roll = chaos.rng.below(100);
        let land = is_land(request);
        if let (true, Request::Land { head, .. }) = (chaos.doubt_mode, request) {
            if chaos.git_changes {
                if let Some(fate) = chaos.git_change_fate(&head.0) {
                    return fate;
                }
            } else if chaos.refused_heads.is_empty() && chaos.refused_heads.insert(head.0.clone()) {
                chaos.lose_candidate_of.insert(head.0.clone());
                return chaos.counted("doubt_refusal", Fate::RateLimited);
            }
        }
        match roll {
            0..=5 => chaos.counted("unknown", Fate::Unknown),
            6..=9 => chaos.counted("never_runs", Fate::NeverRuns),
            10..=12 => {
                chaos.limited_until_ms = now_ms + RATE_LIMIT_MS;
                chaos.counted("rate_limited", Fate::RateLimited)
            }
            13..=27 if land => chaos.counted("pushed_then_lost_reply", Fate::Lost),
            17..=18 => chaos.counted("lost_reply", Fate::Lost),
            _ => Fate::Reply,
        }
    }

    /// Count `call` against its submission as a call cut off before it finished.
    pub fn charge(&mut self, call: &Call) {
        if let Some(fork) = self.fork_of(&call.request) {
            *self.cutoffs.entry(fork).or_insert(0) += 1;
        }
    }

    /// Run `call`: do its work on main and return the true answer.
    pub fn execute(&mut self, call: &Call) -> CallAnswer {
        self.runs += 1;
        match &call.request {
            Request::ReadHead { submitted } => self.read_head(submitted),
            Request::Prepare { fork_commit, .. } => self.prepare(&fork_commit.0),
            Request::Test { head, .. } => self.test(&head.0),
            Request::Land { base, head } => {
                self.note_late_land(call);
                self.land(&base.0, &head.0)
            }
            Request::Trial { .. } => self.trial(),
            Request::Reconcile { head } => self.reconcile(&head.0),
        }
    }

    fn read_head(&self, submitted: &[CommitId]) -> CallAnswer {
        CallAnswer::Head {
            main: Some(CommitId(self.main.clone())),
            landed: submitted
                .iter()
                .filter(|commit| self.landed_forks.contains(&commit.0))
                .cloned()
                .collect(),
        }
    }

    /// Rebase the fork commit onto main and keep the head. Nothing lands. A fork commit that is
    /// already on main has nothing left to add: the head is main.
    fn prepare(&mut self, fork: &str) -> CallAnswer {
        if self.main_moves_under_prepare(fork) {
            return CallAnswer::MainMoved;
        }
        if self.landed_forks.contains(fork) && !self.git_changed_since_landing(fork) {
            return self.already_landed();
        }
        if self.landed_forks.contains(fork) {
            // Another git replays the work onto the main that holds it: it may conflict with
            // itself, leave nothing to add, or make a second copy.
            match self.rebase_of_landed_work(fork) {
                Some(Rebase::Conflicts) => return conflict_refused(),
                Some(Rebase::Empty) => return self.already_landed(),
                None => {}
            }
        }
        let head = candidate_head(&self.git_key(fork), &self.main);
        let generation = self.chaos.as_ref().map_or(0, |chaos| chaos.generation);
        self.head_generation.insert(head.clone(), generation);
        self.head_fork.insert(head.clone(), fork.to_string());
        self.candidates.insert(
            head.clone(),
            Candidate {
                fork: fork.to_string(),
                base: self.main.clone(),
            },
        );
        CallAnswer::Prepared {
            base: CommitId(self.main.clone()),
            head: CommitId(head),
        }
    }

    /// In a contention run, someone else pushes to main between the lander's pin and its clone: the
    /// push is made, so main really moved, and the `Prepare` makes no candidate. A fork's first
    /// `Prepare` draws how many times in a row that happens to it (none, half the time).
    fn main_moves_under_prepare(&mut self, fork: &str) -> bool {
        let Some(chaos) = self.chaos.as_mut().filter(|chaos| chaos.contention) else {
            return false;
        };
        if !chaos.moves_left.contains_key(fork) {
            let streak = if chaos.contention_rng.chance(0.5) {
                1 + chaos.contention_rng.below(MOST_MOVES_UNDER_A_FORK)
            } else {
                0
            };
            chaos.moves_left.insert(fork.to_string(), streak);
        }
        let Some(left) = chaos.moves_left.get_mut(fork).filter(|left| **left > 0) else {
            return false;
        };
        *left -= 1;
        chaos.bump("prepare_main_moved");
        let head = candidate_head("someone else", &self.main);
        let parent = std::mem::replace(&mut self.main, head.clone());
        self.history.push(Landing {
            head,
            parent,
            fork: None,
        });
        true
    }

    /// The fork commit's work is on main and a `Prepare` finds nothing to add: the head is main.
    fn already_landed(&self) -> CallAnswer {
        let main = CommitId(self.main.clone());
        CallAnswer::Prepared {
            base: main.clone(),
            head: main,
        }
    }

    /// What another git's rebase of landed work does: `None` is a second copy. It is drawn the
    /// first time a fork commit is rebased by this git onto this main, and the same after: the
    /// triple's answer does not change from one `Prepare` to the next.
    fn rebase_of_landed_work(&mut self, fork: &str) -> Option<Rebase> {
        let chaos = self.chaos.as_mut()?;
        let key = (fork.to_string(), chaos.generation, self.main.clone());
        if let Some(known) = self.rebases_of_landed_work.get(&key) {
            return *known;
        }
        let roll = chaos.git_rng.below(100);
        let drawn = if roll < GIT_COPY_CONFLICT_PERCENT {
            chaos.bump("git_copy_conflicts");
            Some(Rebase::Conflicts)
        } else if roll < GIT_COPY_CONFLICT_PERCENT + GIT_COPY_EMPTY_PERCENT {
            chaos.bump("git_copy_empty");
            Some(Rebase::Empty)
        } else {
            None
        };
        self.rebases_of_landed_work.insert(key, drawn);
        drawn
    }

    /// The git is not the one that made the head that landed `fork`. The lander's rebase skips a commit only when
    /// its patch is on main, and compares nothing with a head another git made, so a `Prepare` of
    /// the fork onto the main that landing made is not empty: it makes a second copy of the work,
    /// and landing that copy is a double landing (LAND-DOUBTED-HEADS-KEPT's design review).
    fn git_changed_since_landing(&self, fork: &str) -> bool {
        let Some(chaos) = self.chaos.as_ref() else {
            return false;
        };
        chaos.git_changes && self.landed_at_generation.get(fork) != Some(&chaos.generation)
    }

    /// What the head of `fork` is made from: the fork commit, and how many times the git has
    /// changed since a `Land` was left in doubt. A change is drawn here, at a `Prepare`: after the
    /// first doubted `Land`, a `Prepare` may find the git changed, and then makes a new head of the
    /// same fork on the same main.
    fn git_key(&mut self, fork: &str) -> String {
        let Some(chaos) = self.chaos.as_mut() else {
            return fork.to_string();
        };
        let may_change = chaos.git_changes
            && !chaos.refused_heads.is_empty()
            && chaos.generation < MAX_GIT_CHANGES;
        if may_change && chaos.git_rng.chance(GIT_CHANGE_CHANCE) {
            if chaos.generation >= GIT_ROLLBACK_FROM && chaos.git_rng.chance(GIT_ROLLBACK_CHANCE) {
                // The git goes back to an earlier version: the head it made then is made again.
                chaos.generation = chaos.git_rng.below(chaos.generation as usize) as u32;
                chaos.bump("git_rolled_back");
            } else {
                chaos.generation += 1;
                chaos.bump("git_changed");
            }
        }
        match chaos.generation {
            0 => fork.to_string(),
            generation => format!("{fork}#{generation}"),
        }
    }

    fn test(&mut self, head: &str) -> CallAnswer {
        if self.stale_tests {
            self.candidates.remove(head);
            return CallAnswer::Tested;
        }
        let known = self.candidates.contains_key(head);
        let Some(chaos) = self.chaos.as_mut() else {
            return if known {
                CallAnswer::Tested
            } else {
                CallAnswer::CandidateMissing
            };
        };
        if !known {
            if chaos.rng.chance(0.8) {
                chaos.bump("stale_report");
                return CallAnswer::Tested;
            }
            return CallAnswer::CandidateMissing;
        }
        if chaos.judged.insert(head.to_string()) && chaos.rng.chance(0.12) {
            chaos.flaky.insert(head.to_string(), chaos.rng.chance(0.5));
        }
        let Some(next_passes) = chaos.flaky.get_mut(head) else {
            return CallAnswer::Tested;
        };
        let passes = *next_passes;
        *next_passes = !passes;
        chaos.bump("flipped_on_rerun");
        if passes {
            CallAnswer::Tested
        } else {
            tests_failed()
        }
    }

    /// A `Land` that reaches the lander after another landing happened since it was issued.
    fn note_late_land(&mut self, call: &Call) {
        let issued = self.issued_at.get(&(call.id.0, call.dispatch_id.0));
        let late = issued.is_some_and(|issued| *issued < self.history.len());
        if let (true, Some(chaos)) = (late, self.chaos.as_mut()) {
            chaos.bump("late_land_after_landing");
        }
    }

    /// Compare-and-swap main from `base` to `head`. A head already on main is landed already; a
    /// base that is not main is refused and nothing moves.
    fn land(&mut self, base: &str, head: &str) -> CallAnswer {
        if self.on_main(head) {
            return CallAnswer::Landed {
                head: CommitId(head.to_string()),
            };
        }
        if let Some(chaos) = self.chaos.as_mut() {
            if chaos.report_missing.remove(head) {
                chaos.bump("git_resend_missing");
                return CallAnswer::CandidateMissing;
            }
        }
        let Some(candidate) = self.candidates.get(head) else {
            return CallAnswer::CandidateMissing;
        };
        if base != self.main || candidate.base != base {
            if let Some(chaos) = self.chaos.as_mut() {
                chaos.bump("compare_and_swap_refused");
            }
            return CallAnswer::Unknown;
        }
        let fork = candidate.fork.clone();
        let parent = candidate.base.clone();
        self.main = head.to_string();
        self.landed_forks.insert(fork.clone());
        let generation = self.head_generation.get(head).copied().unwrap_or(0);
        self.landed_at_generation.insert(fork.clone(), generation);
        self.history.push(Landing {
            head: head.to_string(),
            parent,
            fork: Some(fork),
        });
        CallAnswer::Landed {
            head: CommitId(head.to_string()),
        }
    }

    fn trial(&mut self) -> CallAnswer {
        let Some(chaos) = self.chaos.as_mut() else {
            return clean_trial();
        };
        if chaos.rng.chance(0.2) {
            chaos.bump("trial_flipped");
            return CallAnswer::Trialled {
                before: Some(TrialResult::Clean),
                after: Some(TrialResult::Conflict),
            };
        }
        clean_trial()
    }

    /// Whether `head` is on main, and where main is.
    fn reconcile(&mut self, head: &str) -> CallAnswer {
        if let Some(chaos) = self.chaos.as_mut() {
            let changing = chaos.changing_git();
            if chaos.reconcile_unknowns == 0 && !changing && chaos.rng.chance(0.3) {
                chaos.reconcile_unknowns = 2 + chaos.rng.below(5) as u32;
            }
            if chaos.reconcile_unknowns > 0 {
                chaos.reconcile_unknowns -= 1;
                chaos.bump("reconcile_unknown");
                return CallAnswer::Unknown;
            }
        }
        CallAnswer::Reconciled {
            main: CommitId(self.main.clone()),
            landed: self.on_main(head),
        }
    }
}

/// Whether `request` is a `Land`.
fn is_land(request: &Request) -> bool {
    match request {
        Request::Land { .. } => true,
        Request::Prepare { .. }
        | Request::Test { .. }
        | Request::Trial { .. }
        | Request::ReadHead { .. }
        | Request::Reconcile { .. } => false,
    }
}

fn clean_trial() -> CallAnswer {
    CallAnswer::Trialled {
        before: Some(TrialResult::Clean),
        after: Some(TrialResult::Clean),
    }
}

impl Chaos {
    /// The first time a fork commit is seen, it may be one that cuts the path off every time.
    fn roll_poison(&mut self, fork: &str) -> Option<Poison> {
        if !self.seen_forks.insert(fork.to_string()) || !self.rng.chance(0.06) {
            return None;
        }
        self.bump("poisoned_commit");
        Some(if self.rng.chance(0.5) {
            Poison::AtPrepare
        } else {
            Poison::AtTest
        })
    }

    /// In a run whose git changes, the first `Land` of each of the first few heads is left in
    /// doubt, so that the core makes the next head and keeps the pair of this one: refused
    /// outright, or run after the adapter's deadline (a late copy, which may still land its head).
    /// The number of heads treated so is drawn when the first is seen.
    fn git_change_fate(&mut self, head: &str) -> Option<Fate> {
        if self.refused_heads.is_empty() {
            self.refusals_left = 5 + self.git_rng.below(5) as u32;
        }
        if self.refusals_left == 0 || !self.refused_heads.insert(head.to_string()) {
            return None;
        }
        self.refusals_left -= 1;
        if self.git_rng.chance(0.15) {
            self.late_pending.insert(head.to_string());
            self.report_missing.insert(head.to_string());
            return Some(self.counted("git_late_copy", Fate::Reply));
        }
        self.lose_candidate_of.insert(head.to_string());
        Some(self.counted("doubt_refusal", Fate::RateLimited))
    }

    /// The git is still changing under a doubt: some head has had its first `Land` refused and
    /// more are to be.
    fn changing_git(&self) -> bool {
        self.git_changes && !self.refused_heads.is_empty() && self.refusals_left > 0
    }

    fn counted(&mut self, fault: &'static str, fate: Fate) -> Fate {
        self.bump(fault);
        fate
    }
}

impl Lander {
    /// Whether `request` is the stage at which `fork` is cut off.
    fn is_poisoned_at(&self, fork: &str, request: &Request) -> bool {
        match (self.poisoned.get(fork), request) {
            (Some(Poison::AtPrepare), Request::Prepare { .. })
            | (Some(Poison::AtTest), Request::Test { .. }) => true,
            (
                Some(Poison::AtPrepare | Poison::AtTest) | None,
                Request::Prepare { .. }
                | Request::Test { .. }
                | Request::Land { .. }
                | Request::Trial { .. }
                | Request::ReadHead { .. }
                | Request::Reconcile { .. },
            ) => false,
        }
    }
}

/// How long until the lander runs a call, and until it replies after that.
fn timings(rng: &mut Rng, fate: Fate) -> (u64, u64) {
    let prompt = match fate {
        Fate::RateLimited | Fate::CutOff => true,
        Fate::Reply | Fate::Unknown | Fate::Lost | Fate::NeverRuns => false,
    };
    let run_after_ms = if prompt {
        0
    } else {
        match rng.below(100) {
            0..=69 => 0,
            70..=89 => 1_000 + rng.below(4_000) as u64,
            90..=96 => 5_000 + rng.below(35_000) as u64,
            _ => 60_000 + rng.below(340_000) as u64,
        }
    };
    let reply_after_ms = match rng.below(100) {
        0..=74 => 0,
        75..=94 => 500 + rng.below(7_500) as u64,
        _ => 20_000 + rng.below(100_000) as u64,
    };
    (run_after_ms, reply_after_ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::call::{CallId, DispatchId};
    use crate::protocol::{AgentId, ClaimId};

    fn call(id: u64, request: Request) -> Call {
        Call {
            id: CallId(id),
            dispatch_id: DispatchId(id),
            request,
            deadline_ms: u64::MAX,
        }
    }

    fn prepare(fork: &str) -> Request {
        Request::Prepare {
            claim: ClaimId(1),
            agent: AgentId("a".to_string()),
            fork_commit: CommitId(fork.to_string()),
            scopes: Vec::new(),
        }
    }

    fn land(base: &str, head: &str) -> Request {
        Request::Land {
            base: CommitId(base.to_string()),
            head: CommitId(head.to_string()),
        }
    }

    fn prepared_head(lander: &mut Lander, fork: &str) -> (String, String) {
        let CallAnswer::Prepared { base, head } = lander.execute(&call(1, prepare(fork))) else {
            panic!("a prepare was not prepared");
        };
        (base.0, head.0)
    }

    #[test]
    fn a_repeated_prepare_of_one_commit_on_one_main_makes_the_same_head() {
        let mut lander = Lander::new();
        assert_eq!(
            prepared_head(&mut lander, "f1"),
            prepared_head(&mut lander, "f1")
        );
    }

    #[test]
    fn a_land_moves_main_once_and_a_repeat_finds_the_head_landed() {
        let mut lander = Lander::new();
        let (base, head) = prepared_head(&mut lander, "f1");
        for _ in 0..2 {
            let answer = lander.execute(&call(2, land(&base, &head)));
            assert_eq!(
                answer,
                CallAnswer::Landed {
                    head: CommitId(head.clone())
                }
            );
        }
        assert_eq!(lander.main(), head);
        assert_eq!(lander.history().len(), 1);
    }

    #[test]
    fn a_head_prepared_on_an_older_main_is_refused_on_a_fresh_base() {
        let mut lander = Lander::new();
        let (base, stale) = prepared_head(&mut lander, "f1");
        let (_, newer) = prepared_head(&mut lander, "f2");
        lander.execute(&call(2, land(&base, &newer)));
        let answer = lander.execute(&call(3, land(&newer, &stale)));
        assert_eq!(answer, CallAnswer::Unknown);
        assert_eq!(lander.main(), newer, "a non-fast-forward moved main");
        assert!(!lander.on_main(&stale));
    }

    #[test]
    fn a_land_whose_base_is_not_main_is_refused_and_moves_nothing() {
        let mut lander = Lander::new();
        let (base, first) = prepared_head(&mut lander, "f1");
        let (_, second) = prepared_head(&mut lander, "f2");
        lander.execute(&call(2, land(&base, &first)));
        let answer = lander.execute(&call(3, land(&base, &second)));
        assert_eq!(answer, CallAnswer::Unknown);
        assert_eq!(lander.main(), first);
        assert!(!lander.on_main(&second));
    }

    #[test]
    fn reconcile_says_landed_only_for_a_head_on_main() {
        let mut lander = Lander::new();
        let (base, head) = prepared_head(&mut lander, "f1");
        let reconcile = |lander: &mut Lander| {
            lander.execute(&call(
                9,
                Request::Reconcile {
                    head: CommitId(head.clone()),
                },
            ))
        };
        assert_eq!(
            reconcile(&mut lander),
            CallAnswer::Reconciled {
                main: CommitId(base.clone()),
                landed: false
            },
            "a prepared head is not a landed one"
        );
        lander.execute(&call(2, land(&base, &head)));
        assert_eq!(
            reconcile(&mut lander),
            CallAnswer::Reconciled {
                main: CommitId(head.clone()),
                landed: true
            }
        );
    }

    #[test]
    fn a_fork_commit_already_on_main_prepares_to_main_itself() {
        let mut lander = Lander::new();
        let (base, head) = prepared_head(&mut lander, "f1");
        lander.execute(&call(2, land(&base, &head)));
        let (new_base, new_head) = prepared_head(&mut lander, "f1");
        assert_eq!((new_base, new_head), (head.clone(), head));
    }

    #[test]
    fn a_land_that_arrives_after_a_later_landing_is_refused_and_counted_as_late() {
        let mut counted = false;
        for seed in (0..200).filter(|seed| !contention_mode(*seed)) {
            let mut lander = Lander::new().with_faults(seed);
            let (base, first) = prepared_head(&mut lander, "f1");
            let (_, second) = prepared_head(&mut lander, "f2");
            let late = call(5, land(&base, &first));
            lander.plan(&late, 0);
            let main = lander.main().to_string();
            if main != base {
                continue;
            }
            lander.execute(&call(6, land(&base, &second)));
            let answer = lander.execute(&late);
            if answer == CallAnswer::CandidateMissing {
                continue;
            }
            assert_eq!(answer, CallAnswer::Unknown);
            assert_eq!(lander.main(), second, "the late land moved main");
            assert!(!lander.on_main(&first));
            counted |= lander.faults().contains_key("late_land_after_landing");
        }
        assert!(counted, "no late land was counted");
    }

    #[test]
    fn reconcile_answers_unknown_several_times_in_a_row_for_some_seed() {
        let mut longest = 0;
        for seed in 0..20 {
            let mut lander = Lander::new().with_faults(seed);
            let mut run = 0;
            for n in 0..60 {
                let reconcile = Request::Reconcile {
                    head: CommitId("h".to_string()),
                };
                if lander.execute(&call(n, reconcile)) == CallAnswer::Unknown {
                    run += 1;
                } else {
                    run = 0;
                }
                longest = longest.max(run);
            }
        }
        assert!(longest >= 2, "the longest run of Unknown was {longest}");
    }

    #[test]
    fn a_test_of_a_head_whose_candidate_is_gone_may_be_reported_as_passing() {
        let mut stale = false;
        for seed in (0..50).filter(|seed| !contention_mode(*seed)) {
            let mut lander = Lander::new().with_faults(seed);
            let (_, head) = prepared_head(&mut lander, "f1");
            lander.candidates.remove(&head);
            let test = Request::Test {
                base: CommitId(MAIN0.to_string()),
                head: CommitId(head),
            };
            let answer = lander.execute(&call(2, test));
            assert!(
                answer == CallAnswer::Tested || answer == CallAnswer::CandidateMissing,
                "a gone candidate answered {answer:?}"
            );
            stale |= answer == CallAnswer::Tested;
        }
        assert!(stale, "no seed reported a stale commit as tested");
    }

    #[test]
    fn a_lander_without_a_seed_runs_every_call_at_once() {
        let mut lander = Lander::new();
        assert_eq!(lander.plan(&call(1, prepare("f")), 0), Plan::PROMPT);
    }

    #[test]
    fn plans_with_a_seed_repeat_for_the_same_seed_and_cover_every_fate() {
        let run = |seed: u64| {
            let mut lander = Lander::new().with_faults(seed);
            (0..400)
                .map(|n| lander.plan(&call(n, prepare(&format!("f{n}"))), n * 20_000))
                .collect::<Vec<_>>()
        };
        assert_eq!(run(5), run(5));
        assert_ne!(run(5), run(6));
        let plans = run(5);
        for fate in [
            Fate::Reply,
            Fate::Unknown,
            Fate::Lost,
            Fate::NeverRuns,
            Fate::RateLimited,
            Fate::CutOff,
        ] {
            assert!(
                plans.iter().any(|plan| plan.fate == fate),
                "no plan has fate {fate:?}"
            );
        }
        assert!(plans.iter().any(|plan| plan.run_after_ms > 60_000));
        assert!(plans.iter().any(|plan| plan.repeat_after_ms.is_some()));
    }

    fn read_head(n: u64) -> Call {
        call(
            n,
            Request::ReadHead {
                submitted: Vec::new(),
            },
        )
    }

    fn band(ms: u64, bands: &[(u64, u64)]) -> usize {
        let found = bands
            .iter()
            .position(|(low, high)| (*low..*high).contains(&ms));
        found.unwrap_or_else(|| panic!("{ms} ms is in no band of {bands:?}"))
    }

    fn within(seen: &[usize], shares: &[usize], total: usize) {
        for (seen, share) in seen.iter().zip(shares) {
            let percent = seen * 100 / total;
            assert!(
                percent.abs_diff(*share) <= 3,
                "{percent}% of the calls, not about {share}%: {seen:?}"
            );
        }
    }

    #[test]
    fn a_call_runs_and_replies_after_a_delay_from_one_of_its_bands() {
        let run_bands = [(0, 1), (1_000, 5_000), (5_000, 40_000), (60_000, 400_000)];
        let reply_bands = [(0, 1), (500, 8_000), (20_000, 120_000)];
        let (mut run_seen, mut reply_seen) = ([0; 4], [0; 3]);
        let mut rng = Rng::new(3);
        for _ in 0..20_000 {
            let (run, reply) = timings(&mut rng, Fate::Reply);
            run_seen[band(run, &run_bands)] += 1;
            reply_seen[band(reply, &reply_bands)] += 1;
        }
        within(&run_seen, &[70, 20, 7, 3], 20_000);
        within(&reply_seen, &[75, 20, 5], 20_000);
        for fate in [Fate::RateLimited, Fate::CutOff] {
            for _ in 0..200 {
                assert_eq!(timings(&mut rng, fate).0, 0, "{fate:?} answers at once");
            }
        }
    }

    #[test]
    fn a_refused_head_read_count_runs_down_one_head_read_at_a_time() {
        let mut lander = Lander::new();
        lander.refuse_head_reads(2);
        assert_eq!(lander.plan(&call(1, prepare("f")), 0), Plan::PROMPT);
        assert_eq!(lander.refused_head_reads, 2, "only head reads count");
        let cut_off = Plan {
            fate: Fate::CutOff,
            ..Plan::PROMPT
        };
        assert_eq!(lander.plan(&read_head(2), 0), cut_off);
        assert_eq!(lander.refused_head_reads, 1);
        assert_eq!(lander.plan(&read_head(3), 0), cut_off);
        assert_eq!(
            lander.plan(&read_head(4), 0),
            Plan::PROMPT,
            "the third is read"
        );
        assert_eq!(lander.refused_head_reads, 0);
    }

    #[test]
    fn a_run_of_unknown_reconciles_is_two_to_six_long_and_starts_three_times_in_ten() {
        let reconcile = |n| {
            let head = CommitId("h".to_string());
            call(n, Request::Reconcile { head })
        };
        let owed = |lander: &Lander| lander.chaos.as_ref().map_or(0, |c| c.reconcile_unknowns);
        let (mut lengths, mut starts, mut rolls) = (BTreeSet::new(), 0, 0);
        for seed in 0..40 {
            let mut lander = Lander::new().with_faults(seed);
            for n in 0..200 {
                let before = owed(&lander);
                let answer = lander.execute(&reconcile(n));
                if before > 0 {
                    assert_eq!(answer, CallAnswer::Unknown, "inside a run");
                    assert_eq!(owed(&lander), before - 1, "one fewer is owed");
                    continue;
                }
                rolls += 1;
                if answer == CallAnswer::Unknown {
                    starts += 1;
                    lengths.insert(owed(&lander) + 1);
                }
            }
        }
        assert_eq!(lengths, BTreeSet::from([2, 3, 4, 5, 6]));
        let percent = starts * 100 / rolls;
        assert!(
            (20..=40).contains(&percent),
            "{percent}% of the rolls start a run"
        );
    }

    /// A lander of `seed` taken through a `Prepare`, the first `Land` of its head (planned, then
    /// run if it runs), and then one more `Prepare` of the same fork on the same main.
    fn second_prepare_after_a_doubted_land(seed: u64) -> (Lander, String, String, Plan) {
        let mut lander = Lander::new().with_faults(seed);
        let (base, first) = prepared_head(&mut lander, "fork");
        let plan = lander.plan(&call(2, land(&base, &first)), 0);
        if plan.fate == Fate::Reply {
            lander.execute(&call(2, land(&base, &first)));
        }
        let CallAnswer::Prepared { head, .. } = lander.execute(&call(3, prepare("fork"))) else {
            unreachable!("a prepare is answered Prepared")
        };
        (lander, first, head.0, plan)
    }

    #[test]
    fn the_git_change_die_picks_every_other_third_of_the_doubt_seeds() {
        let picked: Vec<u64> = (0..14).filter(|seed| git_change_mode(*seed)).collect();
        assert_eq!(picked, [1, 2, 7, 8, 13]);
        assert!((0..14).all(|seed| !git_change_mode(seed) || doubt_mode(seed)));
    }

    #[test]
    fn after_a_doubted_land_the_git_of_a_git_change_seed_makes_a_new_head_of_the_same_fork() {
        let changed = (0..60)
            .filter(|seed| git_change_mode(*seed))
            .filter(|seed| {
                let (lander, first, second, _) = second_prepare_after_a_doubted_land(*seed);
                let counted = lander.faults().get("git_changed").copied().unwrap_or(0);
                assert_eq!(counted > 0, first != second, "seed {seed}");
                counted > 0
            })
            .count();
        assert!(
            changed > 15,
            "{changed} of the git-change seeds changed their git"
        );
        for seed in (0..60).filter(|seed| !git_change_mode(*seed) && !contention_mode(*seed)) {
            let (lander, first, second, _) = second_prepare_after_a_doubted_land(seed);
            assert!(!lander.faults().contains_key("git_changed"), "seed {seed}");
            if !lander.faults().contains_key("pushed_to_main") {
                assert_eq!(first, second, "seed {seed} changed its git");
            }
        }
    }

    #[test]
    fn a_late_copy_of_the_first_land_runs_after_the_deadline_and_its_resend_finds_no_candidate() {
        let late = (0..400)
            .filter(|seed| git_change_mode(*seed))
            .find_map(|seed| {
                let mut lander = Lander::new().with_faults(seed);
                let (base, head) = prepared_head(&mut lander, "fork");
                let plan = lander.plan(&call(2, land(&base, &head)), 0);
                let late_copy =
                    plan.fate == Fate::Reply && plan.run_after_ms > LAND_CALL_TIMEOUT_MS;
                late_copy.then_some((lander, base, head, plan))
            });
        let Some((mut lander, base, head, plan)) = late else {
            unreachable!("no seed of 400 made a late copy");
        };
        let range = LAND_CALL_TIMEOUT_MS + LATE_COPY_AFTER_DEADLINE_MS;
        let longest = range + LATE_COPY_SPREAD_MS as u64;
        assert!((range..longest).contains(&plan.run_after_ms), "{plan:?}");
        assert_eq!(lander.faults().get("git_late_copy"), Some(&1));
        let resend = lander.execute(&call(3, land(&base, &head)));
        assert_eq!(
            resend,
            CallAnswer::CandidateMissing,
            "the resend is told it is gone"
        );
        assert_eq!(lander.faults().get("git_resend_missing"), Some(&1));
        let copy = lander.execute(&call(2, land(&base, &head)));
        assert_eq!(
            copy,
            CallAnswer::Landed {
                head: CommitId(head.clone())
            }
        );
        assert!(lander.on_main(&head), "the late copy lands its head");
    }

    #[test]
    fn work_another_git_landed_is_copied_by_the_next_prepare_and_the_same_git_finds_it_landed() {
        let seed = (0..30)
            .find(|seed| git_change_mode(*seed))
            .expect("a git-change seed");
        let mut lander = Lander::new().with_faults(seed);
        let (base, head) = prepared_head(&mut lander, "fork");
        assert_eq!(
            lander.execute(&call(2, land(&base, &head))),
            CallAnswer::Landed {
                head: CommitId(head.clone())
            }
        );
        let CallAnswer::Prepared {
            base: main,
            head: same,
        } = lander.execute(&call(3, prepare("fork")))
        else {
            unreachable!("a prepare is answered Prepared")
        };
        assert_eq!(
            main, same,
            "the git that made the head finds the work on main"
        );

        lander.chaos.as_mut().expect("chaos").generation += 1;
        let (main, copy) = (3..60)
            .find_map(|id| {
                // Each main is another triple, which draws its own outcome.
                lander.main = format!("{id:040x}");
                let answer = lander.execute(&call(id, prepare("fork")));
                let CallAnswer::Prepared { base, head } = answer else {
                    return None;
                };
                (base != head).then_some((base, head))
            })
            .expect("some Prepare of another git copies the work");
        assert_ne!(main, copy, "another git copies the work again");
        assert_eq!(lander.head_generation.get(&copy.0), Some(&1));
    }

    fn git_change_lander(seed: u64) -> (Lander, String, String) {
        let mut lander = Lander::new().with_faults(seed);
        let (base, head) = prepared_head(&mut lander, "fork");
        (lander, base, head)
    }

    #[test]
    fn the_git_changes_at_most_the_most_times_in_one_run() {
        let seed = (0..30)
            .find(|seed| git_change_mode(*seed))
            .expect("a git-change seed");
        let (mut lander, base, head) = git_change_lander(seed);
        lander.plan(&call(2, land(&base, &head)), 0);
        let mut most = 0;
        for id in 3..400 {
            lander.execute(&call(id, prepare("fork")));
            most = most.max(lander.chaos.as_ref().map_or(0, |chaos| chaos.generation));
        }
        assert_eq!(most, MAX_GIT_CHANGES);
    }

    #[test]
    fn five_to_nine_heads_are_left_in_doubt_and_one_is_counted_off_at_a_time() {
        let mut left = BTreeSet::new();
        for seed in (0..300).filter(|seed| git_change_mode(*seed)) {
            let (mut lander, base, head) = git_change_lander(seed);
            lander.plan(&call(2, land(&base, &head)), 0);
            let chaos = lander.chaos.as_ref().expect("chaos");
            if chaos.refused_heads.contains(&head) {
                left.insert(chaos.refusals_left);
            }
        }
        assert_eq!(left, BTreeSet::from([4, 5, 6, 7, 8]));
    }

    #[test]
    fn the_git_is_changing_only_in_a_git_change_run_that_has_left_a_land_in_doubt() {
        let git = (0..30)
            .find(|seed| git_change_mode(*seed))
            .expect("git seed");
        let (mut lander, base, head) = git_change_lander(git);
        let changing = |lander: &Lander| lander.chaos.as_ref().is_some_and(Chaos::changing_git);
        assert!(!changing(&lander), "no Land has been left in doubt yet");
        lander.plan(&call(2, land(&base, &head)), 0);
        assert!(
            changing(&lander),
            "a head was left in doubt and more are to be"
        );
        lander.chaos.as_mut().expect("chaos").refusals_left = 0;
        assert!(!changing(&lander), "none is left to refuse");

        let plain = (0..30)
            .find(|seed| doubt_mode(*seed) && !git_change_mode(*seed))
            .expect("a doubt-mode seed whose git does not change");
        let (mut lander, base, head) = git_change_lander(plain);
        lander.plan(&call(2, land(&base, &head)), 0);
        assert!(!lander.chaos.as_ref().is_some_and(Chaos::changing_git));
    }

    /// What a `Prepare` of `fork` comes to once another git's head landed it.
    fn outcome_of_prepare(lander: &mut Lander, id: u64) -> &'static str {
        match lander.execute(&call(id, prepare("fork"))) {
            CallAnswer::Refused {
                refusal: Refusal::Conflict { .. },
            } => "conflict",
            CallAnswer::Prepared { base, head } if base == head => "empty",
            CallAnswer::Prepared { .. } => "copy",
            CallAnswer::Refused { .. }
            | CallAnswer::Tested
            | CallAnswer::Landed { .. }
            | CallAnswer::Trialled { .. }
            | CallAnswer::Head { .. }
            | CallAnswer::Reconciled { .. }
            | CallAnswer::CandidateMissing
            | CallAnswer::MainMoved
            | CallAnswer::Unknown => unreachable!("a prepare of landed work is not so answered"),
        }
    }

    /// A git-change lander that has landed `fork` and whose git has changed once since.
    fn lander_with_landed_work_under_a_new_git() -> Lander {
        let seed = (0..30)
            .find(|seed| git_change_mode(*seed))
            .expect("a git-change seed");
        let mut lander = Lander::new().with_faults(seed);
        let (base, head) = prepared_head(&mut lander, "fork");
        lander.execute(&call(2, land(&base, &head)));
        lander.chaos.as_mut().expect("chaos").generation += 1;
        lander
    }

    #[test]
    fn work_another_git_landed_may_conflict_leave_nothing_or_be_copied() {
        let mut lander = lander_with_landed_work_under_a_new_git();
        let (mut conflicts, mut empty, mut copies) = (0, 0, 0);
        for id in 10..210 {
            // Each main is another triple, so each draws again.
            lander.main = format!("{id:040x}");
            match outcome_of_prepare(&mut lander, id) {
                "conflict" => conflicts += 1,
                "empty" => empty += 1,
                _ => copies += 1,
            }
        }
        assert_eq!(conflicts + empty + copies, 200);
        assert_eq!(
            (conflicts, empty, copies),
            (29, 40, 131),
            "the draws of this seed"
        );
        assert!(
            (25..=60).contains(&conflicts),
            "{conflicts} conflicts of 200"
        );
        assert!((25..=60).contains(&empty), "{empty} empty of 200");
        assert!(copies > 80, "{copies} copies of 200");
        let faults = lander.faults();
        assert_eq!(faults.get("git_copy_conflicts").copied(), Some(conflicts));
        assert_eq!(faults.get("git_copy_empty").copied(), Some(empty));
    }

    #[test]
    fn a_fork_git_and_main_get_one_outcome_however_often_they_are_prepared() {
        let mut lander = lander_with_landed_work_under_a_new_git();
        for round in 0..40 {
            lander.main = format!("{round:040x}");
            let first = outcome_of_prepare(&mut lander, 10);
            for id in 11..30 {
                assert_eq!(outcome_of_prepare(&mut lander, id), first, "main {round}");
            }
        }
        let drawn = |faults: &FaultCounts| {
            ["git_copy_conflicts", "git_copy_empty"]
                .iter()
                .map(|name| faults.get(name).copied().unwrap_or(0))
                .sum::<u64>()
        };
        assert!(drawn(&lander.faults()) <= 40, "one draw per main at most");
    }

    #[test]
    fn another_main_or_another_git_may_get_another_outcome() {
        let mut lander = lander_with_landed_work_under_a_new_git();
        let mut by_main = BTreeSet::new();
        for round in 0..60 {
            lander.main = format!("{round:040x}");
            by_main.insert(outcome_of_prepare(&mut lander, 10));
        }
        assert_eq!(by_main.len(), 3, "mains give {by_main:?}");
        lander.main = format!("{:040x}", 7);
        let mut by_git = BTreeSet::new();
        for generation in 2..40 {
            lander.chaos.as_mut().expect("chaos").generation = generation;
            by_git.insert(outcome_of_prepare(&mut lander, 10));
        }
        assert!(by_git.len() >= 2, "gits give {by_git:?}");
    }

    #[test]
    fn only_a_git_change_run_copies_landed_work_again() {
        let plain = (0..30)
            .find(|seed| doubt_mode(*seed) && !git_change_mode(*seed))
            .expect("a doubt-mode seed whose git does not change");
        let (mut lander, base, head) = git_change_lander(plain);
        lander.execute(&call(2, land(&base, &head)));
        lander.chaos.as_mut().expect("chaos").generation += 1;
        assert!(!lander.git_changed_since_landing("fork"));
        let CallAnswer::Prepared {
            base: main,
            head: found,
        } = lander.execute(&call(3, prepare("fork")))
        else {
            unreachable!("a prepare is answered Prepared")
        };
        assert_eq!(
            main, found,
            "a git that does not change finds the work on main"
        );
    }

    #[test]
    fn the_contention_die_picks_one_in_four_of_the_non_doubt_thirds() {
        let picked: Vec<u64> = (0..50).filter(|seed| contention_mode(*seed)).collect();
        assert_eq!(picked, [3, 15, 27, 39]);
        assert!(picked
            .iter()
            .all(|seed| !doubt_mode(*seed) && !git_change_mode(*seed)));
        for pinned in [5_000_397, 2_796_343_632] {
            assert!(
                !contention_mode(pinned),
                "the pinned seed {pinned} keeps its draws"
            );
        }
    }

    #[test]
    fn a_contention_run_answers_a_streak_of_prepares_main_moved_and_main_really_moves() {
        let mut streaks = BTreeSet::new();
        for seed in (0..300).filter(|seed| contention_mode(*seed)) {
            let mut lander = Lander::new().with_faults(seed);
            let before = lander.main().to_string();
            let mut streak = 0;
            while lander.execute(&call(1 + streak, prepare("fork"))) == CallAnswer::MainMoved {
                streak += 1;
                assert_ne!(lander.main(), before, "an outside push moved main");
                assert!(streak <= MOST_MOVES_UNDER_A_FORK as u64, "seed {seed}");
            }
            assert_eq!(
                lander
                    .faults()
                    .get("prepare_main_moved")
                    .copied()
                    .unwrap_or(0),
                streak
            );
            streaks.insert(streak);
        }
        let all: BTreeSet<u64> = (0..=MOST_MOVES_UNDER_A_FORK as u64).collect();
        assert_eq!(streaks, all, "every streak, none included, is drawn");
    }

    #[test]
    fn the_first_fork_of_each_contention_seed_draws_its_pinned_streak() {
        let streak_of = |seed: u64| {
            let mut lander = Lander::new().with_faults(seed);
            let mut streak = 0;
            while lander.execute(&call(1 + streak, prepare("fork"))) == CallAnswer::MainMoved {
                streak += 1;
            }
            streak
        };
        let streaks: Vec<u64> = [3, 15, 27, 39, 51, 63, 75, 87].map(streak_of).to_vec();
        assert_eq!(streaks, [4, 3, 0, 1, 3, 4, 0, 3]);
    }

    #[test]
    fn a_lander_outside_contention_mode_never_answers_main_moved() {
        for seed in (0..60).filter(|seed| !contention_mode(*seed)) {
            let mut lander = Lander::new().with_faults(seed);
            for id in 0..20 {
                assert_ne!(
                    lander.execute(&call(id, prepare("fork"))),
                    CallAnswer::MainMoved
                );
            }
        }
    }

    #[test]
    fn nobody_else_moves_main_while_the_git_is_still_changing() {
        let (mut lander, base, head) = (0..400)
            .filter(|seed| git_change_mode(*seed))
            .find_map(|seed| {
                let mut lander = Lander::new().with_faults(seed);
                let (base, head) = prepared_head(&mut lander, "fork");
                lander.plan(&call(2, land(&base, &head)), 0);
                lander
                    .chaos
                    .as_ref()
                    .is_some_and(Chaos::changing_git)
                    .then_some((lander, base, head))
            })
            .unwrap_or_else(|| unreachable!("no seed is changing its git after one Land"));
        for id in 10..300 {
            lander.plan(&call(id, land(&base, &head)), 0);
            if !lander.chaos.as_ref().is_some_and(Chaos::changing_git) {
                break;
            }
            assert_eq!(lander.faults().get("pushed_to_main"), None, "call {id}");
        }
    }

    #[test]
    fn the_seed_of_the_lander_is_mixed_in_not_merged_with_its_salt() {
        let plans = |seed: u64| {
            let mut lander = Lander::new().with_faults(seed);
            (0..40)
                .map(|n| lander.plan(&call(n, prepare("f")), n * 20_000))
                .collect::<Vec<_>>()
        };
        let salt = 0x6c61_6e64_6572;
        assert_ne!(plans(0), plans(salt), "two seeds, two sets of faults");
    }

    #[test]
    fn a_candidate_head_is_the_same_for_the_same_pair_and_differs_for_any_other() {
        assert_eq!(
            candidate_head("f1", MAIN0),
            "a61246a563590220d4ac6b204414c248a61246a5"
        );
        let heads: BTreeSet<String> = (0..200)
            .map(|n| candidate_head(&format!("fork{n}"), MAIN0))
            .collect();
        assert_eq!(heads.len(), 200);
        assert_ne!(candidate_head("a", "b"), candidate_head("b", "a"));
    }

    #[test]
    fn a_rate_limit_lasts_one_window_from_the_call_that_started_it() {
        let request = prepare("f");
        let (mut limited, mut released) = (0, 0);
        for seed in 0..200 {
            let mut lander = Lander::new().with_faults(seed);
            if lander.fate_of(&request, 1_000) != Fate::RateLimited {
                continue;
            }
            limited += 1;
            let until = lander
                .chaos
                .as_ref()
                .map_or(0, |chaos| chaos.limited_until_ms);
            assert_eq!(until, 1_000 + RATE_LIMIT_MS);
            let inside = lander.fate_of(&request, until - 1);
            assert_eq!(inside, Fate::RateLimited, "seed {seed}: inside the window");
            if lander.fate_of(&request, until) != Fate::RateLimited {
                released += 1;
            }
        }
        assert!(limited > 0, "no seed started a rate limit");
        assert!(
            released > 0,
            "the window never ended at its last millisecond"
        );
    }

    #[test]
    fn a_doubt_mode_runs_first_land_is_refused_alone_and_opens_no_window() {
        let seed = (0..30)
            .find(|seed| doubt_mode(*seed) && !git_change_mode(*seed))
            .expect("a doubt-mode seed whose git does not change");
        let mut lander = Lander::new().with_faults(seed);
        let request = land(MAIN0, "h1");
        assert_eq!(lander.fate_of(&request, 1_000), Fate::RateLimited);
        let chaos = lander.chaos.as_ref().expect("chaos");
        assert_eq!(chaos.limited_until_ms, 0, "the refusal opens no window");
        assert_eq!(chaos.faults.get("doubt_refusal"), Some(&1));
        assert_eq!(
            chaos.faults.get("rate_limited"),
            None,
            "counted under its own name"
        );
    }

    #[test]
    fn a_land_is_late_only_if_main_moved_since_it_was_issued() {
        let mut lander = Lander::new().with_faults(1);
        let (base, head) = prepared_head(&mut lander, "f1");
        lander.execute(&call(2, land(&base, &head)));
        assert_eq!(lander.history().len(), 1);
        lander.issued_at.insert((7, 7), 1);
        lander.execute(&call(7, land(&base, &head)));
        assert!(!lander.faults().contains_key("late_land_after_landing"));
        lander.issued_at.insert((8, 8), 0);
        lander.execute(&call(8, land(&base, &head)));
        assert_eq!(lander.faults().get("late_land_after_landing"), Some(&1));
    }

    #[test]
    fn the_delay_counters_and_the_repeat_delay_match_the_plans() {
        let mut lander = Lander::new().with_faults(9);
        let plans: Vec<Plan> = (0..600)
            .map(|n| lander.plan(&call(n, prepare(&format!("f{n}"))), n * 20_000))
            .collect();
        let faults = lander.faults();
        let counted = |name: &str| faults.get(name).copied().unwrap_or(0) as usize;
        let delayed = plans.iter().filter(|plan| plan.run_after_ms > 0).count();
        let reply_delayed = plans.iter().filter(|plan| plan.reply_after_ms > 0).count();
        let repeated = plans
            .iter()
            .filter(|plan| plan.repeat_after_ms.is_some())
            .count();
        assert!(delayed > 0 && reply_delayed > 0 && repeated > 0);
        assert_eq!(counted("delayed"), delayed);
        assert_eq!(counted("reply_delayed"), reply_delayed);
        assert_eq!(counted("duplicated"), repeated);
        for again in plans.iter().filter_map(|plan| plan.repeat_after_ms) {
            assert!((1..=30_000).contains(&again), "{again}");
        }
    }

    #[test]
    fn a_poisoned_commit_is_listed_by_name() {
        let mut lander = Lander::new();
        assert!(lander.poisoned().is_empty());
        lander.poison("f2", true);
        lander.poison("f1", false);
        assert_eq!(lander.poisoned(), ["f1", "f2"]);
    }

    #[test]
    fn the_tests_of_a_flaky_head_alternate_between_passing_and_failing() {
        let mut flaky = 0;
        for seed in (0..400).filter(|seed| !contention_mode(*seed)) {
            let mut lander = Lander::new().with_faults(seed);
            let (base, head) = prepared_head(&mut lander, "f1");
            let test = |lander: &mut Lander, n| {
                let request = Request::Test {
                    base: CommitId(base.clone()),
                    head: CommitId(head.clone()),
                };
                lander.execute(&call(n, request)) == CallAnswer::Tested
            };
            let outcomes: Vec<bool> = (0..6).map(|n| test(&mut lander, n)).collect();
            let is_flaky = lander
                .chaos
                .as_ref()
                .is_some_and(|chaos| chaos.flaky.contains_key(&head));
            if !is_flaky {
                assert!(
                    outcomes.iter().all(|passed| *passed),
                    "seed {seed}: {outcomes:?}"
                );
                continue;
            }
            flaky += 1;
            assert!(
                outcomes.windows(2).all(|pair| pair[0] != pair[1]),
                "seed {seed}: {outcomes:?}"
            );
            assert_eq!(lander.faults().get("flipped_on_rerun"), Some(&6));
        }
        assert!(flaky > 0, "no seed made a head flaky");
    }

    #[test]
    fn the_lander_counts_the_candidate_refs_it_holds() {
        let mut lander = Lander::new();
        assert_eq!(lander.candidate_count(), 0);
        prepared_head(&mut lander, "f1");
        prepared_head(&mut lander, "f2");
        assert_eq!(lander.candidate_count(), 2);
        lander.lose_candidates();
        assert_eq!(lander.candidate_count(), 0);
    }

    #[test]
    fn the_doubt_mode_die_puts_every_seed_but_each_third_in_doubt_mode() {
        assert!(!doubt_mode(0));
        assert!(doubt_mode(1));
        assert!(doubt_mode(2));
        assert!(!doubt_mode(3));
    }

    #[test]
    fn only_the_doubted_lands_that_are_sent_again_wait_a_second() {
        let (mut resent, mut prompt_others) = (0, 0);
        for seed in (0..60).filter(|seed| doubt_mode(*seed) && !git_change_mode(*seed)) {
            let mut lander = Lander::new().with_faults(seed);
            let refused = lander.plan(&call(1, land(MAIN0, "h1")), 1_000);
            assert_eq!(refused.fate, Fate::RateLimited, "seed {seed}");
            assert_eq!(
                refused.run_after_ms, 0,
                "seed {seed}: the refusal is at once"
            );
            let again = lander.plan(&call(2, land(MAIN0, "h1")), 1_000);
            if again.fate != Fate::RateLimited {
                resent += 1;
                assert!(
                    again.run_after_ms >= DOUBT_MODE_LAND_DELAY_MS,
                    "seed {seed}"
                );
            }
            let other = lander.plan(&call(3, prepare("f")), 1_000);
            if other.fate != Fate::RateLimited && other.run_after_ms == 0 {
                prompt_others += 1;
            }
        }
        assert!(resent > 0, "no seed sent the doubted Land again");
        assert!(prompt_others > 0, "every other call was delayed");
    }
}
