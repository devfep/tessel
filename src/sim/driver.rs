//! The driver: runs a real `Host` the way an adapter would, against the simulated clock and store,
//! and records what every client received (its transcript). Unlike `host::testkit`, a commit is
//! not stored when it is executed: it is staged until its answer is delivered, so a crash can
//! land between the two, and a commit can fail without one. The adapter's answers wait in a queue
//! until `quiet` delivers them, so a fault can strike between any two outputs.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::host::call::{Call, CallId, Request};
use crate::host::{BatchId, Host, HostConfig, Input, Output, SocketId};
use crate::protocol::{
    AgentId, ClaimId, ClientMsg, CommitId, ErrorCode, EventKind, Fence, ReleaseReason, RequestId,
    ScopeClaim, ServerMsg,
};
use crate::shell::{SummaryTally, STATE_KEY};
use crate::sim::clock::Clock;
use crate::sim::lander::Lander;
use crate::sim::store::Store;
use crate::sim::variant::Variant;

mod failpoint;
mod merge_path;

pub use failpoint::{Failpoint, Moment, Step};
use merge_path::Due;
pub use merge_path::{SlotCall, SlotNote, StaleAnswer, TakenAnswer};

/// The most answers and wakes one `quiet` delivers: far more than any workload needs.
const QUIET_LIMIT: usize = 10_000;

/// The head every `Hello` names. It is not main: the lander starts main elsewhere
/// (`lander::MAIN0`), so a dispatch that names this head took it from an agent.
pub const BASE: &str = "abc";

/// What the adapter owes the host.
#[derive(Debug)]
enum Answer {
    Input(Input),
    Commit(BatchId),
    /// The answer to a call, or the news that it was lost.
    Reply {
        call: CallId,
        input: Input,
    },
}

/// How many attempts at one batch the host makes before it drops the core: the first and two
/// retries. The host's own bound is private to it; the simulator test that fails every attempt
/// (tests/simulator.rs) counts the failures the host is told of and fails if the two differ.
const COMMIT_ATTEMPTS: u32 = 3;

/// How the store answers the attempts at a commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommitFault {
    None,
    NextAttempt,
    EveryAttempt,
}

/// A fault armed for the next outputs or answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Crash {
    Output(u64),
    Apply,
    /// At a moment of a call (`Failpoint`). With `every`, a crash does not disarm it.
    At {
        point: Failpoint,
        every: bool,
    },
    /// At the `left`th moment of any call from now: whichever the run reaches.
    Moment {
        left: u64,
    },
}

/// One message a client received, in the order the adapter sent it.
#[derive(Debug, Clone)]
pub struct Delivery {
    pub sock: SocketId,
    pub agent: AgentId,
    pub msg: ServerMsg,
}

/// What a request asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestKind {
    /// A message with no request id of its own: a hello or a heartbeat.
    Other,
    Claim,
    Amend,
    Release,
    Submit,
    /// A release that presents a fence the client knows is retired: it must be refused.
    StaleRelease,
}

/// A request a client sent.
#[derive(Debug, Clone, Copy)]
pub struct Sent {
    pub sock: SocketId,
    pub req: RequestId,
    pub kind: RequestKind,
    pub claim: Option<ClaimId>,
    /// For a stale release: how many releases by the agent the stored log held for the claim
    /// when it was sent. A successful release sends the requester nothing, so the log is where
    /// an accepted one shows; `quiet` settles it into `accepted` before anything else is sent.
    pub releases_before: usize,
    /// Set when the host has finished with a stale release and the log holds a release the
    /// probe did not have before it.
    pub accepted: bool,
}

/// What one agent knows from what it received.
#[derive(Debug, Default)]
pub struct AgentView {
    pub sock: Option<SocketId>,
    /// Claims granted and not known to have ended, with the fence each was last granted.
    pub held: BTreeMap<u64, Fence>,
    /// Fences the agent knows are retired: replaced by an amend's grant, or by a lapsed lease.
    pub retired: Vec<(ClaimId, Fence)>,
    /// The scopes the agent asked for under each claim it holds.
    pub scopes: BTreeMap<u64, Vec<ScopeClaim>>,
    /// Claims the agent submitted and the host has not sent back to it.
    pub submitted: BTreeSet<u64>,
}

/// A `Watch` a client sent.
#[derive(Debug, Clone, Copy)]
pub struct Watch {
    pub sock: SocketId,
    pub from_seq: u64,
    /// The client's sends were failed from some point on: it is not owed the rest of the log.
    pub dropped: bool,
}

/// A call the host handed the adapter, with the length of the stored log when it did.
#[derive(Debug, Clone)]
pub struct Dispatch {
    pub request: Request,
    pub events_len: usize,
}

pub struct Sim {
    config: HostConfig,
    host: Host,
    variant: Variant,
    clock: Clock,
    store: Store,
    answers: VecDeque<Answer>,
    wake: Option<u64>,
    sock_agent: BTreeMap<SocketId, String>,
    closed: Vec<SocketId>,
    agents: BTreeMap<String, AgentView>,
    next_sock: u64,
    transcript: Vec<Delivery>,
    sent: Vec<Sent>,
    log: Vec<String>,
    crash: Option<Crash>,
    /// The step whose answer the write now staged records.
    answered: Option<Step>,
    /// Failpoints armed one at a time, each after the restart the one before caused.
    then: VecDeque<Failpoint>,
    refs_lost_in_restarts: bool,
    /// The failpoints that struck, in order.
    struck: Vec<Failpoint>,
    commit_fault: CommitFault,
    /// The batch whose attempts failed in a row, and how many.
    failing_batch: Option<(BatchId, u32)>,
    failed_commits: u64,
    executed: u64,
    crashes: u64,
    crashes_after_apply: u64,
    faults: Vec<String>,
    /// Indexes into `sent` of stale releases not yet settled.
    unsettled: Vec<usize>,
    watches: Vec<Watch>,
    dispatches: Vec<Dispatch>,
    /// When each agent sent a heartbeat.
    heartbeats: Vec<(String, u64)>,
    /// Sockets whose sends are to fail, with how many more succeed first.
    send_budget: BTreeMap<SocketId, usize>,
    awaiting_review: BTreeSet<u64>,
    open_races: BTreeSet<u64>,
    race_entrants: BTreeMap<u64, Vec<u64>>,
    wakes_set: u64,
    /// The scopes each claim or amend request asked for, by request id; `true` for an amend.
    requested: BTreeMap<u64, (bool, Vec<ScopeClaim>)>,
    lander: Lander,
    timeline: BTreeMap<(u64, u64), Due>,
    timeline_seq: u64,
    /// Calls the host waits on, by id, as of the last restart.
    open_calls: BTreeMap<u64, Call>,
    /// Calls whose answer the host has had, kept to recognise a later answer to the same call.
    answered_calls: BTreeMap<u64, Call>,
    /// Restarts and failed commits that struck while a merge of the fork commit was in flight.
    fork_strikes: BTreeMap<String, u64>,
    stale_answers: Vec<StaleAnswer>,
    taken_answers: Vec<TakenAnswer>,
    /// The core state the host last asked to store while it took an answer, which a crash or a
    /// failed write may keep from the store.
    answer_state: Option<String>,
    slot_notes: Vec<SlotNote>,
    /// The host's counters as the summary route keeps them: fed the log a page at a time.
    tally: SummaryTally,
}

impl Sim {
    pub fn new(config: HostConfig, variant: Variant) -> Self {
        Self {
            host: Host::new(config.clone()),
            config,
            variant,
            clock: Clock::default(),
            store: Store::default(),
            answers: VecDeque::new(),
            wake: Some(crate::sim::clock::START_MS),
            sock_agent: BTreeMap::new(),
            closed: Vec::new(),
            agents: BTreeMap::new(),
            next_sock: 0,
            transcript: Vec::new(),
            sent: Vec::new(),
            log: Vec::new(),
            crash: None,
            answered: None,
            then: VecDeque::new(),
            refs_lost_in_restarts: false,
            struck: Vec::new(),
            commit_fault: CommitFault::None,
            failing_batch: None,
            failed_commits: 0,
            executed: 0,
            crashes: 0,
            crashes_after_apply: 0,
            faults: Vec::new(),
            unsettled: Vec::new(),
            watches: Vec::new(),
            dispatches: Vec::new(),
            heartbeats: Vec::new(),
            send_budget: BTreeMap::new(),
            awaiting_review: BTreeSet::new(),
            open_races: BTreeSet::new(),
            race_entrants: BTreeMap::new(),
            wakes_set: 0,
            requested: BTreeMap::new(),
            lander: Lander::new(),
            timeline: BTreeMap::new(),
            timeline_seq: 0,
            open_calls: BTreeMap::new(),
            answered_calls: BTreeMap::new(),
            fork_strikes: BTreeMap::new(),
            stale_answers: Vec::new(),
            taken_answers: Vec::new(),
            answer_state: None,
            slot_notes: Vec::new(),
            tally: SummaryTally::default(),
        }
    }

    /// Make the merge path asynchronous and faulty, as `seed` fixes it. Without this every call
    /// is answered at once and in order.
    pub fn inject_merge_faults(&mut self, seed: u64) {
        self.lander = Lander::new().with_faults(seed);
    }

    pub fn lander(&self) -> &Lander {
        &self.lander
    }

    /// Lose the candidate of every `Test` and have the lander report the head as tested.
    #[cfg(test)]
    pub(crate) fn report_lost_candidates_as_tested(&mut self) {
        self.lander.report_lost_candidates_as_tested();
    }

    /// Lose every candidate ref the lander holds, in every restart from now on, so a script can
    /// take the ref from a merge the restart finds in flight.
    pub fn lose_candidates_in_restarts(&mut self) {
        self.refs_lost_in_restarts = true;
    }

    /// Cut off the next `count` head reads.
    #[cfg(test)]
    pub(crate) fn refuse_head_reads(&mut self, count: u32) {
        self.lander.refuse_head_reads(count);
    }

    /// The deployment stops reading main's head and the process restarts under that setting, so
    /// a stored core meets a port that reads no heads (`HostConfig::trunk_head_unreadable`).
    #[cfg(test)]
    pub(crate) fn stop_reading_heads(&mut self) {
        self.config.trunk_head_unreadable = true;
        self.crash_now();
    }

    /// Cut off every call for the fork commit `fork` at its `Prepare`, or at its `Test`.
    #[cfg(test)]
    pub(crate) fn poison_fork(&mut self, fork: &str, at_test: bool) {
        self.lander.poison(fork, at_test);
    }

    /// Have every call reach the lander `ms` after the host issues it. A host that restarts in
    /// between does not stop the call.
    pub fn late_runs(&mut self, ms: u64) {
        self.lander.late_runs(ms);
    }

    /// Send every reply of the merge path `ms` after its call runs.
    pub fn slow_replies(&mut self, ms: u64) {
        self.lander.slow_replies(ms);
    }

    /// Send every reply of the merge path a second time `ms` after the first.
    pub fn repeat_replies(&mut self, ms: u64) {
        self.lander.repeat_replies(ms);
    }

    /// Answers the host was given for a dispatch that was not in flight.
    pub fn stale_answers(&self) -> &[StaleAnswer] {
        &self.stale_answers
    }

    /// Answers the host took for the offered call of a claim in doubt.
    pub fn taken_answers(&self) -> &[TakenAnswer] {
        &self.taken_answers
    }

    /// The state of the verification queue at each dispatch, in order.
    pub fn slot_notes(&self) -> &[SlotNote] {
        &self.slot_notes
    }

    /// The counters of `Summary::from_events` as the host keeps them, over the stored log.
    pub fn counters(&self) -> crate::protocol::Summary {
        self.tally.summary()
    }

    pub fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Everything clients received, in order, across crashes.
    pub fn transcript(&self) -> &[Delivery] {
        &self.transcript
    }

    pub fn sent(&self) -> &[Sent] {
        &self.sent
    }

    pub fn watches(&self) -> &[Watch] {
        &self.watches
    }

    pub fn dispatches(&self) -> &[Dispatch] {
        &self.dispatches
    }

    /// When agents sent heartbeats: the only inputs that renew a lease.
    pub fn heartbeats(&self) -> &[(String, u64)] {
        &self.heartbeats
    }

    /// Claims some client was told are held for review and has not seen decided.
    pub fn awaiting_review(&self) -> &BTreeSet<u64> {
        &self.awaiting_review
    }

    /// Races some client was told are open and has not seen decided.
    pub fn open_races(&self) -> &BTreeSet<u64> {
        &self.open_races
    }

    /// The claims that entered `race`.
    pub fn entrants(&self, race: u64) -> &[u64] {
        self.race_entrants.get(&race).map_or(&[], Vec::as_slice)
    }

    /// How many events the stored log holds.
    pub fn stored_events(&self) -> usize {
        self.store.events().0.len()
    }

    /// Whether `sock` is still open: neither side has closed it and no crash has.
    pub fn is_open(&self, sock: SocketId) -> bool {
        self.sock_agent.contains_key(&sock) && !self.closed.contains(&sock)
    }

    /// Mistakes of the harness itself, such as acknowledging a commit that is not staged.
    pub fn faults(&self) -> &[String] {
        &self.faults
    }

    pub fn crashes(&self) -> u64 {
        self.crashes
    }

    /// The failpoints that struck, in order.
    pub fn struck(&self) -> &[Failpoint] {
        &self.struck
    }

    /// How many attempts at a commit failed without a crash.
    pub fn failed_commits(&self) -> u64 {
        self.failed_commits
    }

    /// How many of the crashes struck right after a commit was made durable.
    pub fn crashes_after_apply(&self) -> u64 {
        self.crashes_after_apply
    }

    /// Every input and output in order: two runs of one seed must produce the same lines.
    pub fn log(&self) -> &[String] {
        &self.log
    }

    pub fn view(&self, agent: &str) -> Option<&AgentView> {
        self.agents.get(agent)
    }

    /// Whether the stored merge in flight carries `doubt_since_ms`, at whatever stage it is (a
    /// `Reconcile`, a `Prepare` that waits in doubt, or a `Land` sent again).
    pub fn merge_in_doubt(&self) -> bool {
        let state = self
            .store
            .state()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok());
        state
            .and_then(|state| state.get("merge_in_flight").cloned())
            .and_then(|flight| flight.get("doubt_since_ms").cloned())
            .is_some_and(|since| since.is_u64())
    }

    /// The wake the platform holds.
    pub fn wake(&self) -> Option<u64> {
        self.wake
    }

    pub fn advance(&mut self, ms: u64) {
        self.clock.advance(ms);
    }

    /// Jump to the held wake or the next thing the merge path has to do, whichever is first.
    pub fn jump_to_wake(&mut self) {
        let next = [self.wake, self.next_due_ms()].into_iter().flatten().min();
        if let Some(at_ms) = next {
            self.clock.jump_to(at_ms);
        }
    }

    /// Crash after `outputs` more outputs have been carried out, wherever that falls.
    pub fn crash_after_outputs(&mut self, outputs: u64) {
        self.crash = Some(Crash::Output(self.executed + outputs.max(1)));
    }

    /// Crash once at `point`, wherever the merge path next reaches it.
    pub fn crash_at(&mut self, point: Failpoint) {
        self.crash = Some(Crash::At {
            point,
            every: false,
        });
    }

    /// Crash at the `nth` moment of any call from now (the first when 0), whichever it is: the
    /// run says where it struck (`struck`).
    pub fn crash_at_moment(&mut self, nth: u64) {
        self.crash = Some(Crash::Moment { left: nth.max(1) });
    }

    /// Crash at each of `points` in turn, the next one after the restart the last one caused: a
    /// process that dies again while it recovers.
    pub fn crash_at_each(&mut self, points: &[Failpoint]) {
        let mut points = points.iter().copied();
        if let Some(first) = points.next() {
            self.crash_at(first);
        }
        self.then = points.collect();
    }

    /// Crash at `point` every time the merge path reaches it, until `disarm`. It is `pub` like the
    /// other arms, so that a test outside the crate can arm it; the crate's own failpoint and
    /// merge-path tests use it today.
    pub fn crash_at_every(&mut self, point: Failpoint) {
        self.crash = Some(Crash::At { point, every: true });
    }

    /// Crash right after the next commit is made durable, before the host hears of it.
    pub fn crash_after_apply(&mut self) {
        self.crash = Some(Crash::Apply);
    }

    /// The next attempt at a commit fails and the process lives. The host retries a failed
    /// commit, so the retry stores it.
    pub fn fail_next_commit_attempt(&mut self) {
        self.commit_fault = CommitFault::NextAttempt;
    }

    /// Every attempt at a commit fails, until `disarm`: the host spends its retries and drops the
    /// core, as it does for a store that is down.
    pub fn fail_every_commit_attempt(&mut self) {
        self.commit_fault = CommitFault::EveryAttempt;
    }

    /// Clear faults that never struck, except a crash at a moment of any call: it waits for the
    /// next call, which may be steps away.
    pub fn disarm(&mut self) {
        if !matches!(self.crash, Some(Crash::Moment { .. })) {
            self.crash = None;
        }
        self.then.clear();
        self.commit_fault = CommitFault::None;
        self.failing_batch = None;
    }

    fn open_socket(&mut self, agent: &str) -> SocketId {
        let sock = SocketId(self.next_sock);
        self.next_sock += 1;
        self.sock_agent.insert(sock, agent.to_string());
        self.agents.entry(agent.to_string()).or_default().sock = Some(sock);
        let now_ms = self.now_ms();
        self.input(Input::Opened {
            now_ms,
            sock,
            verified: AgentId(agent.to_string()),
        });
        sock
    }

    fn hello(&mut self, sock: SocketId, agent: &str) {
        let hello = ClientMsg::Hello {
            agent: AgentId(agent.to_string()),
            base: CommitId(BASE.to_string()),
            protocol: crate::protocol::PROTOCOL_VERSION,
        };
        self.send(sock, &hello, RequestKind::Other, None);
    }

    /// Open a socket for `agent` and say hello. The agent is connected once `quiet` has run.
    pub fn connect(&mut self, agent: &str) -> SocketId {
        let sock = self.open_socket(agent);
        self.hello(sock, agent);
        sock
    }

    /// Open a socket for the watcher `name` and ask for the log from `from_seq`. With
    /// `hello_mid_replay` the hello follows at once, while the replay is still being read.
    pub fn watch(&mut self, name: &str, from_seq: u64, hello_mid_replay: bool) -> SocketId {
        let sock = self.open_socket(name);
        self.send(
            sock,
            &ClientMsg::Watch { from_seq },
            RequestKind::Other,
            None,
        );
        if hello_mid_replay {
            self.hello(sock, name);
        }
        sock
    }

    /// Every later send to `sock` fails, as to a slow or dropped socket.
    pub fn drop_sends(&mut self, sock: SocketId) {
        self.drop_sends_after(sock, 0);
    }

    /// The next `allowed` sends to `sock` succeed, every later one fails: a socket that dies in
    /// the middle of a replay.
    pub fn drop_sends_after(&mut self, sock: SocketId, allowed: usize) {
        self.send_budget.insert(sock, allowed);
        for watch in self.watches.iter_mut().filter(|w| w.sock == sock) {
            watch.dropped = true;
        }
    }

    /// The agent's socket closed.
    pub fn disconnect(&mut self, sock: SocketId) {
        let now_ms = self.now_ms();
        self.input(Input::Closed { now_ms, sock });
        self.close_socket(sock);
    }

    /// `sock` is closed, by the host or the client: nothing more reaches it, and its agent knows.
    fn close_socket(&mut self, sock: SocketId) {
        if !self.closed.contains(&sock) {
            self.closed.push(sock);
        }
        let Some(agent) = self.sock_agent.get(&sock) else {
            return;
        };
        if let Some(view) = self.agents.get_mut(agent) {
            if view.sock == Some(sock) {
                view.sock = None;
            }
        }
    }

    /// Send `msg` from `sock`. A message that carries a request id is recorded under `kind`.
    pub fn send(
        &mut self,
        sock: SocketId,
        msg: &ClientMsg,
        kind: RequestKind,
        claim: Option<ClaimId>,
    ) {
        if !self.is_open(sock) {
            return;
        }
        if let Some(req) = request_of(msg) {
            let releases_before = claim.map_or(0, |claim| self.agent_releases(claim));
            self.sent.push(Sent {
                sock,
                req,
                kind,
                claim,
                releases_before,
                accepted: false,
            });
            if kind == RequestKind::StaleRelease {
                self.unsettled.push(self.sent.len() - 1);
            }
        }
        let text = match serde_json::to_string(msg) {
            Ok(text) => text,
            Err(e) => {
                self.faults
                    .push(format!("a client message did not serialize: {e}"));
                return;
            }
        };
        let now_ms = self.now_ms();
        self.note_sent(sock, msg, now_ms);
        self.input(Input::Frame { now_ms, sock, text });
        if self.variant == Variant::PhantomHeartbeat {
            let phantom = Input::Frame {
                now_ms,
                sock,
                text: "{\"type\":\"heartbeat\"}".to_string(),
            };
            self.input(phantom);
        }
    }

    /// Remember what a client sent that the checkers and the clients' views need.
    fn note_sent(&mut self, sock: SocketId, msg: &ClientMsg, now_ms: u64) {
        let Some(agent) = self.sock_agent.get(&sock).cloned() else {
            return;
        };
        if let ClientMsg::Claim { req, scopes, .. } = msg {
            self.requested.insert(req.0, (false, scopes.clone()));
        } else if let ClientMsg::Amend { req, add, .. } = msg {
            self.requested.insert(req.0, (true, add.clone()));
        }
        if let ClientMsg::Heartbeat = msg {
            self.heartbeats.push((agent, now_ms));
        } else if let ClientMsg::Watch { from_seq } = msg {
            let from_seq = crate::shell::clamp_watch_from(*from_seq);
            self.watches.push(Watch {
                sock,
                from_seq,
                dropped: false,
            });
        } else if let ClientMsg::Submit { claim, .. } = msg {
            if let Some(view) = self.agents.get_mut(&agent) {
                view.submitted.insert(claim.0);
            }
        }
    }

    /// How many releases by an agent the stored log holds for `claim`.
    fn agent_releases(&self, claim: ClaimId) -> usize {
        let (events, _) = self.store.events();
        events
            .iter()
            .filter(|event| is_agent_release(&event.kind, claim))
            .count()
    }

    fn input(&mut self, input: Input) {
        self.log.push(format!("in {input:?}"));
        let outputs = self.host.step(input);
        self.execute(outputs);
    }

    /// Deliver the adapter's answers and fire due wakes until the host waits for nothing. False
    /// when the host kept asking past `QUIET_LIMIT` rounds.
    pub fn quiet(&mut self) -> bool {
        let finished = self.drain();
        self.count_events();
        for index in std::mem::take(&mut self.unsettled) {
            let probe = self.sent[index];
            let releases = probe.claim.map_or(0, |claim| self.agent_releases(claim));
            self.sent[index].accepted = releases > probe.releases_before;
        }
        finished
    }

    fn drain(&mut self) -> bool {
        for _ in 0..QUIET_LIMIT {
            if self.deliver_next() || self.deliver_due() {
                continue;
            }
            let now_ms = self.now_ms();
            let Some(at_ms) = self.wake.filter(|at_ms| *at_ms <= now_ms) else {
                return true;
            };
            self.log.push(format!("wake {at_ms}"));
            self.wake = None;
            self.input(Input::Wake { now_ms });
        }
        false
    }

    fn deliver_next(&mut self) -> bool {
        let Some(answer) = self.answers.pop_front() else {
            return false;
        };
        let now_ms = self.now_ms();
        match answer {
            Answer::Input(input) => self.input(input),
            Answer::Reply { call, input } => self.reply_to_host(call, input),
            Answer::Commit(batch) => {
                let stored = match self.variant {
                    Variant::WriteBehind => self.store.defer(batch),
                    Variant::Correct
                    | Variant::StaleLoad
                    | Variant::DriftingCodec
                    | Variant::LostWake
                    | Variant::SkipsReplayEvent
                    | Variant::LosesScopesOnLoad
                    | Variant::PhantomHeartbeat
                    | Variant::UntoldDoubt
                    | Variant::DoubtClearedAtLand
                    | Variant::DoubtedPrepareAnswerDropped
                    | Variant::DoubtedReconcileAnswerDropped => self.store.apply(batch),
                };
                if !stored {
                    let fault = format!("batch {} was acknowledged with nothing staged", batch.0);
                    self.faults.push(fault);
                    return true;
                }
                if self.crash == Some(Crash::Apply) {
                    self.crashes_after_apply += 1;
                    self.crash_now();
                    return true;
                }
                if let Some(step) = self.answered.take() {
                    let recorded = Failpoint::new(step, Moment::Recorded);
                    if self.reaches(recorded) {
                        self.crashes_after_apply += 1;
                        self.crash_now();
                        return true;
                    }
                }
                self.input(Input::Committed { now_ms, batch });
            }
        }
        true
    }

    /// The process dies and restarts: the host forgets everything, staged writes are lost and
    /// every socket closes. The wake lived in the process, so it is gone; a restarted adapter
    /// wakes once at once, as `tessel-server` does (`wake_on_start`): the host holds state, which
    /// is enough whatever the port can read.
    fn crash_now(&mut self) {
        self.log.push("crash".to_string());
        self.strike_merge_in_flight();
        self.crashes += 1;
        self.failing_batch = None;
        self.answered = None;
        if self.refs_lost_in_restarts {
            self.lander.lose_candidates();
        }
        if let Some(Crash::At { point, .. }) = self.crash {
            self.struck.push(point);
        }
        if !matches!(self.crash, Some(Crash::At { every: true, .. })) {
            self.crash = self.then.pop_front().map(|point| Crash::At {
                point,
                every: false,
            });
        }
        self.host = Host::new(self.config.clone());
        self.answers.clear();
        self.open_calls.clear();
        self.answered_calls.clear();
        self.store.crash();
        self.wake = Some(self.clock.now_ms());
        for sock in self.sock_agent.keys() {
            if !self.closed.contains(sock) {
                self.closed.push(*sock);
            }
        }
        for view in self.agents.values_mut() {
            view.sock = None;
        }
    }

    fn execute(&mut self, outputs: Vec<Output>) {
        for output in outputs {
            self.log.push(format!("out {output:?}"));
            let step = call_step(&output);
            if step.is_some_and(|step| self.reaches(Failpoint::new(step, Moment::Persisted))) {
                self.crash_now();
                return;
            }
            self.carry_out(output);
            self.executed += 1;
            let strikes = match self.crash {
                Some(Crash::Output(at)) => at == self.executed,
                Some(Crash::At { .. } | Crash::Moment { .. }) => {
                    step.is_some_and(|step| self.reaches(Failpoint::new(step, Moment::Running)))
                }
                Some(Crash::Apply) | None => false,
            };
            if strikes {
                self.crash_now();
                return;
            }
        }
    }

    /// Whether the armed fault strikes at `point`, which the run has just reached. A crash armed
    /// for any moment becomes one at `point` when it strikes.
    fn reaches(&mut self, point: Failpoint) -> bool {
        match self.crash {
            Some(Crash::At { point: armed, .. }) => armed == point,
            Some(Crash::Moment { left: 1 }) => {
                self.crash = Some(Crash::At {
                    point,
                    every: false,
                });
                true
            }
            Some(Crash::Moment { left }) => {
                self.crash = Some(Crash::Moment { left: left - 1 });
                false
            }
            Some(Crash::Output(_) | Crash::Apply) | None => false,
        }
    }

    fn carry_out(&mut self, output: Output) {
        let now_ms = self.now_ms();
        match output {
            Output::Load => {
                let stored = match self.variant {
                    Variant::StaleLoad => self.store.stale_state(),
                    Variant::Correct
                    | Variant::WriteBehind
                    | Variant::DriftingCodec
                    | Variant::LostWake
                    | Variant::SkipsReplayEvent
                    | Variant::LosesScopesOnLoad
                    | Variant::PhantomHeartbeat
                    | Variant::UntoldDoubt
                    | Variant::DoubtClearedAtLand
                    | Variant::DoubtedPrepareAnswerDropped
                    | Variant::DoubtedReconcileAnswerDropped => self.store.state(),
                };
                let mut stored = stored.map(str::to_string);
                if self.variant == Variant::LosesScopesOnLoad {
                    stored = stored.map(|json| without_scopes(&json));
                }
                self.answers
                    .push_back(Answer::Input(Input::Loaded { now_ms, stored }));
            }
            Output::Commit { batch, entries } => self.commit(batch, entries),
            Output::Send { sock, msg } => self.deliver_to_client(sock, msg),
            Output::Close { sock, .. } => self.close_socket(sock),
            Output::Call(call) => self.answer_call(&call),
            Output::SetWake { at_ms } => self.set_wake(at_ms),
            Output::ReadEvents {
                sock,
                from_seq,
                limit,
            } => {
                let mut events: Vec<_> = self
                    .store
                    .events()
                    .0
                    .iter()
                    .filter(|event| event.seq >= from_seq)
                    .take(limit)
                    .cloned()
                    .collect();
                if self.variant == Variant::SkipsReplayEvent && events.len() >= 3 {
                    events.remove(1);
                }
                let page = Input::ReplayPage {
                    now_ms,
                    sock,
                    events,
                    done: false,
                };
                self.answers.push_back(Answer::Input(page));
            }
            Output::SetSession { .. }
            | Output::Log { .. }
            | Output::Warn { .. }
            | Output::Metric { .. } => {}
        }
    }

    /// A failed attempt at `batch`. Only the one that spends the host's retries drops the core,
    /// so only that one is charged to the merge in flight; a retry that stores the batch costs
    /// the merge nothing.
    fn count_failed_attempt(&mut self, batch: BatchId) {
        let attempts = match self.failing_batch {
            Some((failing, attempts)) if failing == batch => attempts + 1,
            Some(_) | None => 1,
        };
        if attempts >= COMMIT_ATTEMPTS {
            self.failing_batch = None;
            self.strike_merge_in_flight();
        } else {
            self.failing_batch = Some((batch, attempts));
        }
    }

    fn commit(&mut self, batch: BatchId, mut entries: Vec<(String, String)>) {
        let now_ms = self.now_ms();
        if let Some((_, json)) = entries.iter().find(|(key, _)| key == STATE_KEY) {
            self.answer_state = Some(json.clone());
        }
        if self.commit_fault != CommitFault::None {
            if self.commit_fault == CommitFault::NextAttempt {
                self.commit_fault = CommitFault::None;
            }
            self.failed_commits += 1;
            self.count_failed_attempt(batch);
            let failed = Input::CommitFailed { now_ms, batch };
            self.answers.push_back(Answer::Input(failed));
            return;
        }
        if self.variant == Variant::DriftingCodec {
            for (key, json) in &mut entries {
                if key == STATE_KEY {
                    *json = with_drift(json);
                }
            }
        }
        if self.variant == Variant::DoubtClearedAtLand {
            let before = self.store.state().map(str::to_string);
            for (key, json) in &mut entries {
                if key == STATE_KEY {
                    *json = without_doubt_after_prepare(before.as_deref(), json);
                }
            }
        }
        if self.variant == Variant::UntoldDoubt {
            for (key, json) in &mut entries {
                if key == STATE_KEY {
                    *json = without_doubt_since(json);
                }
            }
        }
        self.store.stage(batch, entries);
        self.answers.push_back(Answer::Commit(batch));
    }

    fn set_wake(&mut self, at_ms: Option<u64>) {
        self.wakes_set += 1;
        if self.variant == Variant::LostWake && at_ms.is_some() && self.wakes_set.is_multiple_of(3)
        {
            return;
        }
        self.wake = at_ms;
    }

    fn deliver_to_client(&mut self, sock: SocketId, msg: ServerMsg) {
        if self.closed.contains(&sock) {
            return;
        }
        let Some(agent) = self.sock_agent.get(&sock).cloned() else {
            return;
        };
        let budget = self.send_budget.entry(sock).or_insert(usize::MAX);
        if *budget == 0 {
            let now_ms = self.now_ms();
            let failed = Input::SendFailed { now_ms, sock };
            self.answers.push_back(Answer::Input(failed));
            return;
        }
        *budget = budget.saturating_sub(1);
        self.learn(&agent, &msg);
        let agent = AgentId(agent);
        self.transcript.push(Delivery { sock, agent, msg });
    }

    /// Update what `agent` knows from a message it received.
    fn learn(&mut self, agent: &str, msg: &ServerMsg) {
        self.learn_shared(msg);
        let Some(view) = self.agents.get_mut(agent) else {
            return;
        };
        if let ServerMsg::Granted {
            req,
            claim,
            fence,
            race,
            ..
        } = msg
        {
            if let Some(old) = view.held.insert(claim.0, *fence) {
                view.retired.push((*claim, old));
            }
            if let Some((amend, scopes)) = self.requested.get(&req.0) {
                let known = view.scopes.entry(claim.0).or_default();
                if !*amend {
                    known.clear();
                }
                known.extend(scopes.iter().cloned());
            }
            if let Some(race) = race {
                self.race_entrants.entry(race.0).or_default().push(claim.0);
            }
        }
        if let ServerMsg::LeaseExpired { claim, fence } = msg {
            view.held.remove(&claim.0);
            view.retired.push((*claim, *fence));
        }
        if let ServerMsg::Merged { claim, .. } = msg {
            view.held.remove(&claim.0);
            view.submitted.remove(&claim.0);
        }
        if let ServerMsg::SubmitRejected { claim, .. } = msg {
            view.submitted.remove(&claim.0);
        }
        if let ServerMsg::Uncovered { claim, .. } = msg {
            view.submitted.remove(&claim.0);
        }
        if let ServerMsg::Error {
            req: Some(req),
            code,
            ..
        } = msg
        {
            let ended = *code == ErrorCode::UnknownClaim
                || *code == ErrorCode::StaleFence
                || *code == ErrorCode::NotOwner;
            let claim = self
                .sent
                .iter()
                .find(|sent| sent.req == *req)
                .filter(|sent| sent.kind != RequestKind::StaleRelease)
                .and_then(|sent| sent.claim);
            if let (true, Some(claim)) = (ended, claim) {
                view.held.remove(&claim.0);
                view.submitted.remove(&claim.0);
            }
        }
    }

    /// What every client learns from a message, whoever it went to: which claims await a
    /// reviewer and which races are open. The harness stands in for the dashboard they read.
    fn learn_shared(&mut self, msg: &ServerMsg) {
        if let ServerMsg::ReviewRequired { claim, .. } = msg {
            self.awaiting_review.insert(claim.0);
        }
        if let ServerMsg::Merged { claim, .. } = msg {
            self.awaiting_review.remove(&claim.0);
        }
        if let ServerMsg::SubmitRejected { claim, .. } = msg {
            self.awaiting_review.remove(&claim.0);
        }
        if let ServerMsg::RaceOpened { race, .. } = msg {
            self.open_races.insert(race.0);
        }
        if let ServerMsg::RaceResult { race, .. } = msg {
            self.open_races.remove(&race.0);
        }
    }
}

/// The request id a client message carries, if it carries one.
fn request_of(msg: &ClientMsg) -> Option<RequestId> {
    match msg {
        ClientMsg::Claim { req, .. }
        | ClientMsg::Amend { req, .. }
        | ClientMsg::Submit { req, .. }
        | ClientMsg::OpenRace { req, .. }
        | ClientMsg::JoinRace { req, .. }
        | ClientMsg::PickWinner { req, .. }
        | ClientMsg::Review { req, .. } => Some(*req),
        ClientMsg::Release { req, .. } => *req,
        ClientMsg::Hello { .. } | ClientMsg::Heartbeat | ClientMsg::Watch { .. } => None,
    }
}

/// `json` with a field the core's codec does not know, as a writer from another build leaves.
fn with_drift(json: &str) -> String {
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(json) else {
        return json.to_string();
    };
    if let Some(object) = value.as_object_mut() {
        object.insert("writer_note".to_string(), serde_json::Value::from(1));
    }
    serde_json::to_string(&value).unwrap_or_else(|_| json.to_string())
}

/// `json` with the merge in flight's `doubt_since_ms` lost, written as null, as an adapter that
/// loses the value on write leaves it. The key stays, so the state still round-trips (I5).
fn without_doubt_since(json: &str) -> String {
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(json) else {
        return json.to_string();
    };
    let flight = value
        .get_mut("merge_in_flight")
        .and_then(|flight| flight.as_object_mut());
    if let Some(flight) = flight {
        flight.insert("doubt_since_ms".to_string(), serde_json::Value::Null);
    }
    serde_json::to_string(&value).unwrap_or_else(|_| json.to_string())
}

/// What a stored state says of its merge in flight: the stage, the dispatch id and whether the
/// merge carries no `doubt_since_ms`.
fn flight_facts(state: &serde_json::Value) -> Option<(String, u64, bool)> {
    let flight = state.get("merge_in_flight")?;
    let stage = flight.get("stage")?.get("stage")?.as_str()?.to_string();
    let untold = flight
        .get("doubt_since_ms")
        .is_none_or(serde_json::Value::is_null);
    Some((stage, flight.get("dispatch")?.as_u64()?, untold))
}

/// `json`, a stored state about to be written, with the `doubt_since_ms` of its merge in flight
/// left null from the moment that merge moves from a `Prepare` to a `Land` under a new dispatch
/// id, for as long as it stays at that `Land`: what a core does that cleared the doubt when the
/// answer to a `Prepare` in doubt sent the doubted pair on to `Land` (the doubt is lost in its
/// memory, so every state it writes lacks it). A `Land` sent again after a `Reconcile` keeps its
/// dispatch id and is left alone, and so is a merge that leaves `Land`: the next doubt sets a new
/// `doubt_since_ms`.
fn without_doubt_after_prepare(before: Option<&str>, json: &str) -> String {
    let parse = |text: &str| serde_json::from_str::<serde_json::Value>(text).ok();
    let (Some(mut value), Some(old)) = (parse(json), before.and_then(parse)) else {
        return json.to_string();
    };
    let lost = match (flight_facts(&old), flight_facts(&value)) {
        (Some((from, was, _)), Some((to, now, _))) if from == "prepare" => {
            to == "land" && now != was
        }
        (Some((from, was, true)), Some((to, now, _))) => {
            from == "land" && to == "land" && now == was
        }
        _ => false,
    };
    let flight = value
        .get_mut("merge_in_flight")
        .and_then(|flight| flight.as_object_mut());
    if let (true, Some(flight)) = (lost, flight) {
        flight.insert("doubt_since_ms".to_string(), serde_json::Value::Null);
    }
    serde_json::to_string(&value).unwrap_or_else(|_| json.to_string())
}

/// Whether `kind` is an agent's release of `claim`.
pub fn is_agent_release(kind: &EventKind, claim: ClaimId) -> bool {
    if let EventKind::ClaimReleased {
        claim: released,
        reason,
    } = kind
    {
        return *released == claim && *reason == ReleaseReason::Agent;
    }
    false
}

/// `json`, a stored state, with every claim's scopes forgotten.
fn without_scopes(json: &str) -> String {
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(json) else {
        return json.to_string();
    };
    if let Some(claims) = value.get_mut("claims").and_then(|c| c.as_object_mut()) {
        for claim in claims.values_mut() {
            if let Some(object) = claim.as_object_mut() {
                object.insert("scopes".to_string(), serde_json::Value::Array(Vec::new()));
            }
        }
    }
    serde_json::to_string(&value).unwrap_or_else(|_| json.to_string())
}

/// The step of the call `output` hands the lander, if it is one.
fn call_step(output: &Output) -> Option<Step> {
    match output {
        Output::Call(call) => Some(Step::of(&call.request)),
        Output::Load
        | Output::Commit { .. }
        | Output::Send { .. }
        | Output::SetSession { .. }
        | Output::Close { .. }
        | Output::ReadEvents { .. }
        | Output::SetWake { .. }
        | Output::Log { .. }
        | Output::Warn { .. }
        | Output::Metric { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::call::{CallAnswer, DispatchId};
    use crate::protocol::{AgentId, ClaimId};

    fn sim() -> Sim {
        Sim::new(HostConfig::default(), Variant::Correct)
    }

    /// Hand `request` to the lander and return what it answered.
    fn ask(sim: &mut Sim, id: u64, request: Request) -> CallAnswer {
        let call = Call {
            id: crate::host::call::CallId(id),
            dispatch_id: DispatchId(id),
            request,
            deadline_ms: u64::MAX,
        };
        sim.answer_call(&call);
        let Some(Answer::Reply {
            input: Input::Replied { answer, .. },
            ..
        }) = sim.answers.pop_back()
        else {
            panic!("the lander did not answer call {id} at once");
        };
        answer
    }

    fn prepare(sim: &mut Sim, id: u64, fork: &str) -> (CommitId, CommitId) {
        let request = Request::Prepare {
            claim: ClaimId(1),
            agent: AgentId("a".to_string()),
            fork_commit: CommitId(fork.to_string()),
            scopes: Vec::new(),
        };
        let CallAnswer::Prepared { base, head } = ask(sim, id, request) else {
            panic!("a prepare was not prepared");
        };
        (base, head)
    }

    #[test]
    fn reconcile_says_landed_only_for_a_head_that_is_on_main() {
        let mut sim = sim();
        let (base, head) = prepare(&mut sim, 1, "f1");
        let reconcile = Request::Reconcile { head: head.clone() };
        let CallAnswer::Reconciled { landed, .. } = ask(&mut sim, 2, reconcile.clone()) else {
            panic!("a reconcile was not reconciled");
        };
        assert!(!landed, "a prepared head is not a landed one");
        ask(&mut sim, 3, Request::Land { base, head });
        let CallAnswer::Reconciled { landed, .. } = ask(&mut sim, 4, reconcile) else {
            panic!("a reconcile was not reconciled");
        };
        assert!(landed);
    }

    #[test]
    fn a_land_whose_base_is_not_main_is_refused_and_main_stays() {
        let mut sim = sim();
        let (base, first) = prepare(&mut sim, 1, "f1");
        let (_, second) = prepare(&mut sim, 2, "f2");
        ask(
            &mut sim,
            3,
            Request::Land {
                base: base.clone(),
                head: first.clone(),
            },
        );
        let answer = ask(&mut sim, 4, Request::Land { base, head: second });
        assert_eq!(answer, CallAnswer::Unknown);
        assert_eq!(sim.lander.main(), first.0, "a stale base moved main");
    }

    #[test]
    fn a_fork_commit_prepares_to_the_same_head_every_time() {
        let mut sim = sim();
        let first = prepare(&mut sim, 1, "f1");
        let again = prepare(&mut sim, 2, "f1");
        assert_eq!(first, again);
    }

    #[test]
    fn failed_commit_attempts_are_counted_per_batch_and_the_third_strikes() {
        let mut sim = sim();
        sim.count_failed_attempt(BatchId(1));
        sim.count_failed_attempt(BatchId(2));
        assert_eq!(
            sim.failing_batch,
            Some((BatchId(2), 1)),
            "another batch starts again"
        );
        sim.count_failed_attempt(BatchId(2));
        assert_eq!(sim.failing_batch, Some((BatchId(2), 2)));
        sim.count_failed_attempt(BatchId(2));
        assert_eq!(sim.failing_batch, None, "the last attempt is spent");
    }

    fn flight_state(stage: &str, dispatch: u64) -> String {
        serde_json::json!({
            "merge_in_flight": {
                "dispatch": dispatch,
                "stage": {"stage": stage},
                "doubt_since_ms": 5,
            },
        })
        .to_string()
    }

    fn doubt_after(before: &str, after: &str) -> serde_json::Value {
        let written = without_doubt_after_prepare(Some(before), after);
        let value: serde_json::Value = serde_json::from_str(&written).expect("json");
        value["merge_in_flight"]["doubt_since_ms"].clone()
    }

    #[test]
    fn the_doubt_is_lost_only_when_a_prepare_moves_to_a_land_under_a_new_dispatch() {
        let prepare = flight_state("prepare", 1);
        assert!(doubt_after(&prepare, &flight_state("land", 2)).is_null());
        assert_eq!(
            doubt_after(&prepare, &flight_state("land", 1)),
            5,
            "same dispatch"
        );
        assert_eq!(
            doubt_after(&prepare, &flight_state("test", 2)),
            5,
            "not a land"
        );
        let untouched = without_doubt_after_prepare(None, &flight_state("land", 2));
        assert_eq!(untouched, flight_state("land", 2), "no state before");
    }
}
