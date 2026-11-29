//! The driver's merge path: how a call the host issues reaches the simulated lander, and how its
//! answer, or none, comes back. A call is planned by the lander (`Lander::plan`): it may run late,
//! never run, run and lose its reply, or have its reply delayed, repeated or answered by the
//! adapter's deadline instead. Everything that happens later waits on the timeline, in time order,
//! until `quiet` finds it due.
//!
//! An answer sent before a restart is never received, because the connection it was sent on is
//! gone. The lander does outlive the restart: a call it reaches late still runs, and what it did,
//! such as a push, stays done.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::host::call::{Call, CallAnswer, CallId, Request};
use crate::host::Input;
use crate::shell::{EVENT_PREFIX, STATE_KEY};
use crate::sim::check::Waits;
use crate::sim::driver::{Answer, Dispatch, Failpoint, Moment, Sim, Step};
use crate::sim::lander::{Fate, Plan};
use crate::sim::variant::Variant;

/// Something that happens to the merge path at a set time.
#[derive(Debug)]
pub(super) enum Due {
    /// The lander reaches a call.
    Run { call: Call, plan: Plan, epoch: u64 },
    /// An answer reaches the host.
    Reply {
        call: CallId,
        answer: CallAnswer,
        epoch: u64,
    },
    /// The adapter's deadline for a call passes: it answers `Unknown` if nothing has.
    Deadline { call: CallId, epoch: u64 },
}

/// What the host did with an answer for a dispatch that was not in flight (invariant I7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleAnswer {
    pub call: u64,
    pub dispatch: u64,
    /// What the host stored in answer, if it stored anything beyond the time it had seen.
    pub changed: Option<String>,
}

/// What the host did with an answer it took for the offered call of a claim in doubt: the call
/// was still open (the host drops a repeat of an answer it had), the answer matched the stored
/// merge in flight (its dispatch and its stage) and that flight was not waiting out a backoff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TakenAnswer {
    pub call: u64,
    pub dispatch: u64,
    /// The stage of the merge in flight the answer was for.
    pub stage: String,
    /// Whether what the host staged left the merge in flight and its claim's work as they were.
    pub unchanged: bool,
}

/// Which call a dispatch was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotCall {
    /// The first call of a merge.
    MergeStart,
    /// A trial of a verification.
    Trial,
    /// Any other call.
    Other,
}

/// What the stored state said when a call was dispatched, for invariant I12.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotNote {
    pub events_len: usize,
    pub call: SlotCall,
    /// The next verification was queued, out of backoff and not running.
    pub verification_ready: bool,
}

/// The stored state before a stale answer, to compare with what the host staged after it.
pub(super) struct Probe {
    call: u64,
    dispatch: u64,
    state: Value,
}

/// The stored state before a taken answer: the merge in flight and its claim's work.
pub(super) struct TakenProbe {
    call: u64,
    dispatch: u64,
    stage: String,
    claim: u64,
    flight: Value,
    /// The claim's whole entry, whose `work` is what the answer may move.
    claim_entry: Value,
}

/// The state without the time the host has seen, which any answer may move.
fn without_clock(state: &Value) -> Value {
    let mut state = state.clone();
    if let Some(object) = state.as_object_mut() {
        object.remove("clock_ms");
    }
    state
}

impl Sim {
    /// The host issued `call`: note it and send it down the merge path.
    pub(super) fn answer_call(&mut self, call: &Call) {
        let now_ms = self.now_ms();
        self.note_dispatch(call);
        self.open_calls.insert(call.id.0, call.clone());
        let epoch = self.crashes;
        let deadline = Due::Deadline {
            call: call.id,
            epoch,
        };
        self.schedule(call.deadline_ms, deadline);
        let plan = self.lander.plan(call, now_ms);
        let run = Due::Run {
            call: call.clone(),
            plan,
            epoch,
        };
        if plan.run_after_ms == 0 {
            self.process(run);
        } else {
            self.schedule(now_ms.saturating_add(plan.run_after_ms), run);
        }
    }

    /// What the host waits on: the calls it has out and no answer for.
    pub fn waits(&self) -> Waits {
        let mut waits = Waits::default();
        for call in self.open_calls.values() {
            match call.request {
                Request::Prepare { .. } | Request::Test { .. } | Request::Land { .. } => {
                    waits.merging = true;
                }
                Request::Trial { .. } => waits.verifying = true,
                Request::ReadHead { .. } | Request::Reconcile { .. } => waits.reading = true,
            }
        }
        waits
    }

    fn note_dispatch(&mut self, call: &Call) {
        let events_len = self.stored_events();
        self.dispatches.push(Dispatch {
            request: call.request.clone(),
            events_len,
        });
        let kind = match &call.request {
            Request::Prepare { .. } => SlotCall::MergeStart,
            Request::Trial { .. } => SlotCall::Trial,
            Request::Test { .. }
            | Request::Land { .. }
            | Request::ReadHead { .. }
            | Request::Reconcile { .. } => SlotCall::Other,
        };
        let verification_ready = self.verification_ready();
        self.slot_notes.push(SlotNote {
            events_len,
            call: kind,
            verification_ready,
        });
    }

    fn stored_state_value(&self) -> Option<Value> {
        serde_json::from_str(self.store.state()?).ok()
    }

    /// Whether the next verification is queued, out of backoff, and none is running.
    fn verification_ready(&self) -> bool {
        let Some(state) = self.stored_state_value() else {
            return false;
        };
        if !state
            .get("verification_in_flight")
            .is_none_or(Value::is_null)
        {
            return false;
        }
        let Some(next) = state
            .get("verifications")
            .and_then(Value::as_array)
            .and_then(|queue| queue.first())
        else {
            return false;
        };
        let retry = next.get("retry_at_ms").and_then(Value::as_u64);
        retry.is_none_or(|at_ms| at_ms <= self.now_ms())
    }

    fn schedule(&mut self, at_ms: u64, due: Due) {
        self.timeline_seq += 1;
        self.timeline.insert((at_ms, self.timeline_seq), due);
    }

    /// When the merge path next has something to do: the earliest item still live. A deadline of
    /// a call that was answered does nothing, so it is not a reason to move the clock.
    pub(super) fn next_due_ms(&self) -> Option<u64> {
        self.timeline
            .iter()
            .find(|(_, due)| self.is_live(due))
            .map(|((at_ms, _), _)| *at_ms)
    }

    fn is_live(&self, due: &Due) -> bool {
        match due {
            Due::Deadline { call, epoch } => {
                *epoch == self.crashes && self.open_calls.contains_key(&call.0)
            }
            Due::Run { .. } | Due::Reply { .. } => true,
        }
    }

    /// Carry out the earliest item that is due. False when none is.
    pub(super) fn deliver_due(&mut self) -> bool {
        let now_ms = self.now_ms();
        let Some(&key) = self.timeline.keys().next() else {
            return false;
        };
        if key.0 > now_ms {
            return false;
        }
        let Some(due) = self.timeline.remove(&key) else {
            return false;
        };
        if self.is_live(&due) {
            self.log.push(format!("due {} {due:?}", key.0));
            self.process(due);
        }
        true
    }

    fn process(&mut self, due: Due) {
        match due {
            Due::Run { call, plan, epoch } => self.run_call(&call, plan, epoch),
            Due::Reply {
                call,
                answer,
                epoch,
            } => self.send_reply(call, answer, 0, epoch),
            Due::Deadline { call, .. } => self.expire_call(call),
        }
    }

    /// The lander runs `call`, as `plan` says, and sends the reply it says.
    fn run_call(&mut self, call: &Call, plan: Plan, epoch: u64) {
        let runs = match plan.fate {
            Fate::NeverRuns | Fate::RateLimited | Fate::CutOff => false,
            Fate::Reply | Fate::Unknown | Fate::Lost => true,
        };
        let truth = runs.then(|| self.lander.execute(call));
        let answer = match (plan.fate, truth) {
            (Fate::Reply, Some(answer)) => answer,
            (Fate::Unknown | Fate::RateLimited | Fate::CutOff, _) => CallAnswer::Unknown,
            (Fate::Lost | Fate::NeverRuns | Fate::Reply, _) => return,
        };
        self.send_reply(call.id, answer.clone(), plan.reply_after_ms, epoch);
        if let Some(again) = plan.repeat_after_ms {
            let after = plan.reply_after_ms.saturating_add(again);
            self.send_reply(call.id, answer, after, epoch);
        }
    }

    /// An answer leaves the lander and reaches the host `after_ms` later.
    fn send_reply(&mut self, call: CallId, answer: CallAnswer, after_ms: u64, epoch: u64) {
        if epoch != self.crashes {
            return;
        }
        if after_ms > 0 {
            let at_ms = self.now_ms().saturating_add(after_ms);
            let reply = Due::Reply {
                call,
                answer,
                epoch,
            };
            self.schedule(at_ms, reply);
            return;
        }
        let now_ms = self.now_ms();
        let replied = Input::Replied {
            now_ms,
            call,
            answer,
        };
        self.answers.push_back(Answer::Reply {
            call,
            input: replied,
        });
    }

    /// The adapter's deadline for `call` passed with no answer: it answers `Unknown`, or tells the
    /// host the call was lost, which the host reads the same. Only a live deadline gets here
    /// (`is_live`): the restart it was set in is the current one and the call is still open.
    fn expire_call(&mut self, call: CallId) {
        let now_ms = self.now_ms();
        let input = if call.0.is_multiple_of(2) {
            Input::Replied {
                now_ms,
                call,
                answer: CallAnswer::Unknown,
            }
        } else {
            Input::CallLost { now_ms, call }
        };
        self.answers.push_back(Answer::Reply { call, input });
    }

    /// The host receives an answer, or the news that the call was lost. If its dispatch is not the
    /// one in flight, the host must change nothing (invariant I7): what it staged is compared.
    pub(super) fn reply_to_host(&mut self, call: CallId, input: Input) {
        if self.store.staged().is_some() {
            let fault = format!("call {} was answered with a write outstanding", call.0);
            self.faults.push(fault);
        }
        let open = self.open_calls.remove(&call.0);
        let taken_call = open.clone();
        if let Some(open) = &open {
            if is_failure(&input) {
                self.lander.charge(open);
            }
            self.answered_calls.insert(call.0, open.clone());
        }
        let known = open.or_else(|| self.answered_calls.get(&call.0).cloned());
        let step = known.as_ref().map(|known| Step::of(&known.request));
        self.answer_state = None;
        let taken = taken_call
            .as_ref()
            .and_then(|open| self.taken_probe_for(open, answered_at(&input)));
        let probe = known.and_then(|known| self.probe_for(&known));
        let crashes = self.crashes;
        self.input(input);
        if let Some(probe) = probe {
            self.settle(probe);
        }
        // A crash while the host took the answer can cut it off before its write is asked for.
        if let Some(taken) = taken.filter(|_| self.crashes == crashes) {
            self.drop_if_planted(&taken);
            self.settle_taken(taken);
        }
        if let (Some(step), true) = (step, self.store.staged().is_some()) {
            self.answered = Some(step);
            if self.reaches(Failpoint::new(step, Moment::Answered)) {
                self.crash_now();
            }
        }
    }

    /// The state to compare with, if `call` is not the dispatch the stored state has in flight.
    fn probe_for(&self, call: &Call) -> Option<Probe> {
        let state = self.stored_state_value()?;
        let pointer = match call.request {
            Request::Prepare { .. }
            | Request::Test { .. }
            | Request::Land { .. }
            | Request::Reconcile { .. } => "/merge_in_flight/dispatch",
            Request::Trial { .. } => "/verification_in_flight/dispatch",
            Request::ReadHead { .. } => return None,
        };
        let in_flight = state.pointer(pointer).and_then(Value::as_u64);
        if in_flight == Some(call.dispatch_id.0) {
            return None;
        }
        Some(Probe {
            call: call.id.0,
            dispatch: call.dispatch_id.0,
            state: without_clock(&state),
        })
    }

    /// The state to compare with, if `call` is the offered call of the merge in flight of a claim
    /// in doubt (`taken_probe`).
    fn taken_probe_for(&self, call: &Call, now_ms: Option<u64>) -> Option<TakenProbe> {
        taken_probe(&self.stored_state_value()?, call, now_ms)
    }

    /// The planted cores that take the answer and drop it: the flight and work from before it go
    /// back over what the host staged.
    fn drop_if_planted(&mut self, taken: &TakenProbe) {
        let dropped = match self.variant {
            Variant::DoubtedPrepareAnswerDropped => "prepare",
            Variant::DoubtedReconcileAnswerDropped => "reconcile",
            Variant::Correct
            | Variant::WriteBehind
            | Variant::StaleLoad
            | Variant::DriftingCodec
            | Variant::LostWake
            | Variant::SkipsReplayEvent
            | Variant::LosesScopesOnLoad
            | Variant::PhantomHeartbeat
            | Variant::UntoldDoubt
            | Variant::DoubtClearedAtLand => return,
        };
        if taken.stage != dropped {
            return;
        }
        self.store.restage(|entries| {
            for (key, json) in entries {
                if key == STATE_KEY {
                    *json = with_flight_and_work(json, taken);
                }
            }
        });
        self.answer_state = self
            .answer_state
            .take()
            .map(|json| with_flight_and_work(&json, taken));
    }

    fn settle_taken(&mut self, taken: TakenProbe) {
        let asked = self.answer_state.take();
        let after = asked.and_then(|json| serde_json::from_str::<Value>(&json).ok());
        let unchanged = after.is_none_or(|after| {
            let work = after.pointer(&format!("/claims/{}/work", taken.claim));
            let before = taken.claim_entry.get("work");
            after.get("merge_in_flight") == Some(&taken.flight) && work == before
        });
        self.taken_answers.push(TakenAnswer {
            call: taken.call,
            dispatch: taken.dispatch,
            stage: taken.stage,
            unchanged,
        });
    }

    fn settle(&mut self, probe: Probe) {
        let changed = self.store.staged().and_then(|entries| {
            entries
                .iter()
                .find_map(|(key, json)| stored_difference(key, json, &probe.state))
        });
        self.stale_answers.push(StaleAnswer {
            call: probe.call,
            dispatch: probe.dispatch,
            changed,
        });
    }

    /// A restart or a failed commit struck: the core may count it against the merge in flight, so
    /// it is charged to that merge's fork commit.
    pub(super) fn strike_merge_in_flight(&mut self) {
        let Some(state) = self.stored_state_value() else {
            return;
        };
        let Some(claim) = state
            .pointer("/merge_in_flight/claim")
            .and_then(Value::as_u64)
        else {
            return;
        };
        let pointer = format!("/claims/{claim}/work/fork_commit");
        if let Some(fork) = state.pointer(&pointer).and_then(Value::as_str) {
            *self.fork_strikes.entry(fork.to_string()).or_insert(0) += 1;
        }
    }

    /// Restarts and failed commits that struck during a merge of each fork commit.
    pub fn fork_strikes(&self) -> &BTreeMap<String, u64> {
        &self.fork_strikes
    }

    /// Feed the stored log to the counters the host keeps, from where they left off.
    pub(super) fn count_events(&mut self) {
        let from = self.tally.next_seq();
        let (events, _) = self.store.events();
        let page: Vec<_> = events
            .iter()
            .filter(|event| event.seq >= from)
            .cloned()
            .collect();
        self.tally.add_page(&page);
    }
}

/// The time an answer reached the host, if `input` is an answer.
fn answered_at(input: &Input) -> Option<u64> {
    match input {
        Input::Replied { now_ms, .. } | Input::CallLost { now_ms, .. } => Some(*now_ms),
        Input::Opened { .. }
        | Input::Frame { .. }
        | Input::Binary { .. }
        | Input::Closed { .. }
        | Input::SendFailed { .. }
        | Input::Wake { .. }
        | Input::TrunkPoked { .. }
        | Input::Loaded { .. }
        | Input::ReplayPage { .. }
        | Input::Committed { .. }
        | Input::CommitFailed { .. } => None,
    }
}

/// The probe for `call` if it is the offered call of the merge in flight of a claim in doubt in
/// `state`: its dispatch and stage are the stored flight's, and the flight is not waiting out a
/// backoff at `now_ms`, so the host takes the answer.
fn taken_probe(state: &Value, call: &Call, now_ms: Option<u64>) -> Option<TakenProbe> {
    let flight = state
        .get("merge_in_flight")
        .filter(|flight| !flight.is_null())?;
    let stage = flight.pointer("/stage/stage")?.as_str()?;
    let matches = match call.request {
        Request::Prepare { .. } => stage == "prepare",
        Request::Test { .. } => stage == "test",
        Request::Land { .. } => stage == "land",
        Request::Reconcile { .. } => stage == "reconcile",
        Request::Trial { .. } | Request::ReadHead { .. } => false,
    };
    if !matches || flight.get("dispatch")?.as_u64()? != call.dispatch_id.0 {
        return None;
    }
    let claim = flight.get("claim")?.as_u64()?;
    let claim_entry = state.pointer(&format!("/claims/{claim}"))?;
    let work = claim_entry.get("work")?;
    if work.get("in_doubt") != Some(&Value::Bool(true)) {
        return None;
    }
    let due = work.get("retry_at_ms").and_then(Value::as_u64);
    if due.is_some_and(|due| now_ms.is_none_or(|now| due > now)) {
        return None;
    }
    Some(TakenProbe {
        call: call.id.0,
        dispatch: call.dispatch_id.0,
        stage: stage.to_string(),
        claim,
        flight: flight.clone(),
        claim_entry: claim_entry.clone(),
    })
}

/// `json`, a state about to be stored, with the merge in flight and its claim's work as `taken`
/// found them, and the claim itself put back if the answer took it out (it landed the work).
fn with_flight_and_work(json: &str, taken: &TakenProbe) -> String {
    let Ok(mut state) = serde_json::from_str::<Value>(json) else {
        return json.to_string();
    };
    if let Some(object) = state.as_object_mut() {
        object.insert("merge_in_flight".to_string(), taken.flight.clone());
    }
    let id = taken.claim.to_string();
    let work = taken.claim_entry.get("work").cloned();
    match (state.pointer_mut(&format!("/claims/{id}/work")), work) {
        (Some(after), Some(before)) => *after = before,
        (None, _) | (_, None) => {
            let claims = state.get_mut("claims").and_then(Value::as_object_mut);
            if let Some(claims) = claims {
                claims.insert(id, taken.claim_entry.clone());
            }
        }
    }
    serde_json::to_string(&state).unwrap_or_else(|_| json.to_string())
}

/// How a staged entry differs from the state before it, if it does.
fn stored_difference(key: &str, json: &str, before: &Value) -> Option<String> {
    if key.starts_with(EVENT_PREFIX) {
        return Some(format!("wrote the event {key}"));
    }
    if key != STATE_KEY {
        return Some(format!("wrote {key}"));
    }
    let after: Value = serde_json::from_str(json).ok()?;
    (without_clock(&after) != *before).then(|| "changed the stored state".to_string())
}

/// Whether the host takes `input` as an attempt that did not finish: an answer of `Unknown`, a
/// candidate that is gone, or a call lost. The core counts each against the submission.
fn is_failure(input: &Input) -> bool {
    match input {
        Input::Replied { answer, .. } => match answer {
            CallAnswer::Unknown | CallAnswer::CandidateMissing => true,
            CallAnswer::Prepared { .. }
            | CallAnswer::Tested
            | CallAnswer::Landed { .. }
            | CallAnswer::Trialled { .. }
            | CallAnswer::Head { .. }
            | CallAnswer::Reconciled { .. }
            | CallAnswer::MainMoved
            | CallAnswer::Refused { .. } => false,
        },
        Input::CallLost { .. } => true,
        Input::Opened { .. }
        | Input::Frame { .. }
        | Input::Binary { .. }
        | Input::Closed { .. }
        | Input::SendFailed { .. }
        | Input::Wake { .. }
        | Input::TrunkPoked { .. }
        | Input::Loaded { .. }
        | Input::ReplayPage { .. }
        | Input::Committed { .. }
        | Input::CommitFailed { .. } => false,
    }
}

#[cfg(test)]
pub(super) mod tests {
    use crate::host::call::Request;
    use crate::host::HostConfig;
    use crate::merge::MAX_INFRA_RETRIES;
    use crate::protocol::{
        ClaimId, ClientMsg, CommitId, Criterion, DecisionRecord, EventKind, Fence, Intent, Mode,
        OnConflict, RaceId, RequestId, Scope, ScopeClaim,
    };
    use crate::sim::check::{self, Checker};
    use crate::sim::driver::{Failpoint, Moment, RequestKind, Sim, Step};
    use crate::sim::merge_check;
    use crate::sim::variant::Variant;

    const SLOW_MS: u64 = 2_000;

    pub(in crate::sim::driver) fn file(path: &str) -> ScopeClaim {
        ScopeClaim {
            scope: Scope::File {
                path: path.to_string(),
            },
            mode: Mode::EditBody,
        }
    }

    pub(in crate::sim::driver) fn claim(req: u64, path: &str) -> ClientMsg {
        ClientMsg::Claim {
            req: RequestId(req),
            intent: Intent {
                summary: "work".to_string(),
                task_ref: None,
                assumptions: Vec::new(),
            },
            scopes: vec![file(path)],
            on_conflict: OnConflict::Fail,
        }
    }

    pub(in crate::sim::driver) fn submit(
        req: u64,
        claim: ClaimId,
        fence: Fence,
        path: &str,
    ) -> ClientMsg {
        ClientMsg::Submit {
            req: RequestId(req),
            claim,
            fence,
            fork_commit: CommitId(format!("{req:040x}")),
            touched: vec![file(path)],
            decisions: DecisionRecord {
                rejected: Vec::new(),
                evidence: vec!["tests passed".to_string()],
                transcript: None,
            },
        }
    }

    pub(in crate::sim::driver) fn merged(sim: &Sim) -> bool {
        sim.store()
            .events()
            .0
            .iter()
            .any(|event| merge_check::merged_claim(&event.kind).is_some())
    }

    /// One agent claims a file and has it merged, every reply late and then repeated.
    fn merged_with_repeated_replies() -> Sim {
        let config = HostConfig {
            repo: "sim".to_string(),
            run: Some("sim".to_string()),
            ..HostConfig::default()
        };
        let mut sim = Sim::new(config, Variant::Correct);
        let agent = sim.connect("a");
        assert!(sim.quiet());
        sim.slow_replies(SLOW_MS);
        sim.repeat_replies(SLOW_MS / 2);
        sim.send(agent, &claim(1, "src/a.rs"), RequestKind::Claim, None);
        assert!(sim.quiet());
        let (claim, fence) = {
            let view = sim.view("a").expect("the agent connected");
            let (claim, fence) = view.held.iter().next().expect("the agent holds a claim");
            (ClaimId(*claim), *fence)
        };
        let work = submit(2, claim, fence, "src/a.rs");
        sim.send(agent, &work, RequestKind::Submit, Some(claim));
        for _ in 0..60 {
            sim.advance(SLOW_MS / 2 + 1);
            assert!(sim.quiet());
        }
        sim
    }

    /// One agent claims a file and submits a commit, after `arm` set up the merge path. Nothing
    /// has run past the submission.
    pub(in crate::sim::driver) fn submitted_commit(arm: impl FnOnce(&mut Sim)) -> Sim {
        let config = HostConfig {
            repo: "sim".to_string(),
            run: Some("sim".to_string()),
            ..HostConfig::default()
        };
        let mut sim = Sim::new(config, Variant::Correct);
        let agent = sim.connect("a");
        assert!(sim.quiet());
        sim.send(agent, &claim(1, "src/a.rs"), RequestKind::Claim, None);
        assert!(sim.quiet());
        let (claim, fence) = {
            let view = sim.view("a").expect("the agent connected");
            let (claim, fence) = view.held.iter().next().expect("the agent holds a claim");
            (ClaimId(*claim), *fence)
        };
        arm(&mut sim);
        let work = submit(2, claim, fence, "src/a.rs");
        sim.send(agent, &work, RequestKind::Submit, Some(claim));
        sim
    }

    pub(in crate::sim::driver) fn fork() -> String {
        format!("{:040x}", 2)
    }

    /// One agent submits a commit that the merge path cuts off every time, at its `Prepare` or its
    /// `Test`, and the clock runs past every backoff.
    fn poisoned_commit_run(at_test: bool) -> Sim {
        let mut sim = submitted_commit(|sim| sim.poison_fork(&fork(), at_test));
        for _ in 0..12 {
            sim.advance(100_000);
            assert!(sim.quiet());
        }
        sim
    }

    pub(in crate::sim::driver) fn rejection_reasons(sim: &Sim) -> Vec<String> {
        sim.store()
            .events()
            .0
            .iter()
            .filter_map(|event| {
                if let EventKind::SubmitRejected { reason, .. } = &event.kind {
                    return Some(reason.clone());
                }
                None
            })
            .collect()
    }

    #[test]
    fn a_poisoned_commit_uses_up_its_tries_and_is_rejected_with_the_cores_reason() {
        for at_test in [false, true] {
            let sim = poisoned_commit_run(at_test);
            assert_eq!(
                sim.lander().cutoffs().get(&fork()),
                Some(&4),
                "at test: {at_test}"
            );
            let reasons = rejection_reasons(&sim);
            assert_eq!(reasons.len(), 1, "{reasons:?}");
            assert!(crate::sim::merge_check::is_infra_rejection(&reasons[0]));
            assert!(!merged(&sim));
            let found = check::run(&sim, &Checker::ALL);
            assert!(found.is_empty(), "{found:?}");
        }
    }

    #[test]
    fn a_test_reported_for_a_lost_candidate_never_merges_and_every_checker_stays_clean() {
        let mut sim = submitted_commit(Sim::report_lost_candidates_as_tested);
        for _ in 0..12 {
            sim.advance(100_000);
            assert!(sim.quiet());
        }
        let mut tests = 0;
        for dispatch in sim.dispatches() {
            if let Request::Test { .. } = dispatch.request {
                tests += 1;
            }
        }
        assert!(tests > 0, "no Test reached the lander");
        let reasons = rejection_reasons(&sim);
        assert_eq!(reasons.len(), 1, "{reasons:?}");
        assert!(merge_check::is_infra_rejection(&reasons[0]));
        assert!(!merged(&sim), "a lost candidate was merged");
        let found = check::run(&sim, &Checker::ALL);
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_restart_during_every_test_is_rejected_at_exactly_the_bound() {
        let bound = u64::from(MAX_INFRA_RETRIES) + 1;
        let mut sim = submitted_commit(|sim| {
            sim.crash_at_every(Failpoint::new(Step::Test, Moment::Running));
        });
        for _ in 0..12 {
            sim.advance(100_000);
            assert!(sim.quiet());
        }
        let charged = sim.fork_strikes().get(&fork()).copied().unwrap_or(0)
            + u64::from(sim.lander().cutoffs().get(&fork()).copied().unwrap_or(0));
        assert_eq!(charged, bound, "{:?}", sim.fork_strikes());
        assert_eq!(sim.crashes(), bound, "every charged failure was a restart");
        let reasons = rejection_reasons(&sim);
        assert_eq!(reasons.len(), 1, "{reasons:?}");
        assert!(merge_check::is_infra_rejection(&reasons[0]));
        assert!(!merged(&sim));
        let found = check::run(&sim, &Checker::ALL);
        assert!(found.is_empty(), "{found:?}");
    }

    /// A commit is submitted and the clock runs until the core holds a merge in flight.
    fn with_a_merge_in_flight() -> Sim {
        let mut sim = submitted_commit(|sim| sim.slow_replies(10_000));
        for _ in 0..60 {
            let in_flight = sim
                .stored_state_value()
                .is_some_and(|state| state.pointer("/merge_in_flight/claim").is_some());
            if in_flight {
                return sim;
            }
            sim.advance(1_000);
            assert!(sim.quiet());
        }
        unreachable!("no merge came in flight");
    }

    fn strikes_on_the_fork(sim: &Sim) -> u64 {
        sim.fork_strikes().get(&fork()).copied().unwrap_or(0)
    }

    #[test]
    fn a_failed_commit_the_retry_rescues_is_not_charged_to_the_merge_in_flight() {
        let mut sim = with_a_merge_in_flight();
        let before = strikes_on_the_fork(&sim);
        sim.fail_next_commit_attempt();
        sim.advance(100_000);
        assert!(sim.quiet());
        assert_eq!(sim.failed_commits(), 1, "the fault struck");
        assert_eq!(sim.crashes(), 0);
        assert_eq!(strikes_on_the_fork(&sim), before);
    }

    #[test]
    fn a_commit_that_fails_every_attempt_is_charged_once_to_the_merge_in_flight() {
        let mut sim = with_a_merge_in_flight();
        let before = strikes_on_the_fork(&sim);
        sim.fail_every_commit_attempt();
        sim.advance(100_000);
        assert!(sim.quiet());
        sim.disarm();
        assert_eq!(sim.failed_commits(), 3, "the first attempt and two retries");
        assert_eq!(strikes_on_the_fork(&sim), before + 1);
        for _ in 0..12 {
            sim.advance(100_000);
            assert!(sim.quiet());
        }
        let found = check::run(&sim, &Checker::ALL);
        assert!(found.is_empty(), "{found:?}");
    }

    /// A reviewer opens a `TestsPass` race on the head a `Hello` adopted, one agent enters and
    /// submits, and the lander refuses the head read `refused` times.
    fn race_on_an_adopted_head(refused: u32) -> Sim {
        race_run(refused, |_| {})
    }

    /// `race_on_an_adopted_head`, with `arm` run just before the entrant submits.
    pub(in crate::sim::driver) fn race_run(refused: u32, arm: impl FnOnce(&mut Sim)) -> Sim {
        let mut sim = race_submitted(race_config(), refused, arm);
        for _ in 0..12 {
            sim.advance(100_000);
            assert!(sim.quiet());
        }
        sim
    }

    fn race_config() -> HostConfig {
        HostConfig {
            repo: "sim".to_string(),
            run: Some("sim".to_string()),
            reviewers: Some("reviewer".to_string()),
            ..HostConfig::default()
        }
    }

    /// A reviewer opens a `TestsPass` race on the head a `Hello` adopted, and one agent enters
    /// and submits; nothing has run past the submission.
    fn race_submitted(config: HostConfig, refused: u32, arm: impl FnOnce(&mut Sim)) -> Sim {
        let mut sim = Sim::new(config, Variant::Correct);
        sim.refuse_head_reads(refused);
        let reviewer = sim.connect("reviewer");
        let agent = sim.connect("a");
        assert!(sim.quiet());
        let open = ClientMsg::OpenRace {
            req: RequestId(1),
            intent: Intent {
                summary: "race".to_string(),
                task_ref: None,
                assumptions: Vec::new(),
            },
            scopes: vec![file("src/a.rs")],
            max_entrants: 1,
            deadline_ms: sim.now_ms() + 60_000,
            criteria: vec![Criterion::TestsPass],
        };
        sim.send(reviewer, &open, RequestKind::Other, None);
        let join = ClientMsg::JoinRace {
            req: RequestId(2),
            race: RaceId(1),
        };
        sim.send(agent, &join, RequestKind::Other, None);
        assert!(sim.quiet());
        let (claim, fence) = {
            let view = sim.view("a").expect("the agent connected");
            let (claim, fence) = view.held.iter().next().expect("the agent entered the race");
            (ClaimId(*claim), *fence)
        };
        let work = submit(3, claim, fence, "src/a.rs");
        arm(&mut sim);
        sim.send(agent, &work, RequestKind::Submit, Some(claim));
        sim
    }

    fn race_decided(sim: &Sim) -> bool {
        let (events, _) = sim.store().events();
        let decided = events
            .iter()
            .any(|event| matches!(event.kind, EventKind::RaceDecided { winner: None, .. }));
        decided
    }

    fn no_head_read_or_trial(sim: &Sim) {
        for dispatch in sim.dispatches() {
            assert!(
                !matches!(
                    dispatch.request,
                    Request::ReadHead { .. } | Request::Trial { .. }
                ),
                "a head read or trial was dispatched: {:?}",
                dispatch.request
            );
        }
    }

    #[test]
    fn a_race_on_a_port_that_reads_no_heads_is_decided_with_no_head_read_or_trial() {
        let config = HostConfig {
            trunk_head_unreadable: true,
            ..race_config()
        };
        let mut sim = race_submitted(config, 0, |_| {});
        assert!(sim.quiet());
        assert!(race_decided(&sim), "the race waits for a head nobody reads");
        no_head_read_or_trial(&sim);
        let found = check::run(&sim, &Checker::ALL);
        assert!(found.is_empty(), "{found:?}");
    }

    /// The restart sets the wake itself (`crash_now`), so this cannot see the core schedule its
    /// own release wake; the core test
    /// `a_race_stored_waiting_for_the_head_is_released_when_the_port_can_no_longer_read_it`
    /// covers that.
    #[test]
    fn a_race_waiting_for_a_head_is_released_when_the_port_stops_reading_heads() {
        let mut sim = race_submitted(race_config(), 1, |_| {});
        assert!(sim.quiet());
        assert!(!race_decided(&sim), "the race waits for the head read");
        let before = sim.dispatches().len();
        sim.stop_reading_heads();
        for _ in 0..3 {
            sim.advance(1_000);
            assert!(sim.quiet());
        }
        assert!(race_decided(&sim), "the stored race is never released");
        let dispatched = sim.dispatches().len();
        assert_eq!(
            dispatched, before,
            "no call goes out once the port reads no heads"
        );
        let found = check::run(&sim, &Checker::ALL);
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_race_closing_while_every_head_read_is_refused_is_decided_with_no_trial() {
        let refused = MAX_INFRA_RETRIES + 1;
        let sim = race_on_an_adopted_head(refused);
        let decided = sim
            .store()
            .events()
            .0
            .iter()
            .any(|event| matches!(event.kind, EventKind::RaceDecided { winner: None, .. }));
        assert!(decided, "the race was not decided without a winner");
        for dispatch in sim.dispatches() {
            assert!(
                !matches!(dispatch.request, Request::Trial { .. }),
                "a trial was dispatched: {:?}",
                dispatch.request
            );
        }
        let reasons = rejection_reasons(&sim);
        assert_eq!(reasons, [crate::protocol::TESTS_GAVE_NO_RESULT]);
        let found = check::run(&sim, &Checker::ALL);
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_repeated_reply_is_recorded_as_an_answer_for_a_dispatch_not_in_flight() {
        let sim = merged_with_repeated_replies();
        assert!(merged(&sim), "the script merged nothing");
        let stale = sim.stale_answers();
        assert!(stale.len() >= 3, "{stale:?}");
        assert!(
            stale.iter().all(|answer| answer.changed.is_none()),
            "{stale:?}"
        );
    }

    fn only(sim: &Sim, checker: Checker) -> Vec<String> {
        check::run(sim, &[checker])
            .into_iter()
            .map(|violation| violation.detail)
            .collect()
    }

    #[test]
    fn the_stale_answer_agent_base_and_counter_checkers_read_what_the_driver_records() {
        use crate::host::call::Request;
        use crate::protocol::Event;
        use crate::sim::driver::{Dispatch, StaleAnswer, BASE};

        let mut sim = merged_with_repeated_replies();
        sim.stale_answers.push(StaleAnswer {
            call: 1,
            dispatch: 1,
            changed: Some("changed the stored state".to_string()),
        });
        assert_eq!(only(&sim, Checker::I7).len(), 1);
        sim.dispatches.push(Dispatch {
            request: Request::Land {
                base: CommitId(BASE.to_string()),
                head: CommitId("h".to_string()),
            },
            events_len: 0,
        });
        assert_eq!(only(&sim, Checker::AgentBase).len(), 1);
        assert!(only(&sim, Checker::I11).is_empty());
        let merged = Event {
            seq: 1_000,
            at_ms: 0,
            run: crate::protocol::RunId("r".to_string()),
            kind: EventKind::Merged {
                claim: ClaimId(99),
                head: CommitId("h".to_string()),
                base: None,
                unverified: Vec::new(),
                untried_shadows: Vec::new(),
            },
        };
        sim.tally.add_page(&[merged]);
        assert_eq!(only(&sim, Checker::I11).len(), 1);
    }

    #[test]
    fn a_merge_with_late_and_repeated_replies_keeps_every_checker_silent() {
        let sim = merged_with_repeated_replies();
        let found = check::run(&sim, &Checker::ALL);
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn without_clock_drops_only_the_time_the_host_has_seen() {
        let state = serde_json::json!({"a": 1, "clock_ms": 5});
        assert_eq!(super::without_clock(&state), serde_json::json!({"a": 1}));
        let bare = serde_json::json!(7);
        assert_eq!(super::without_clock(&bare), bare);
    }

    #[test]
    fn a_staged_entry_differs_from_the_state_before_it_by_more_than_the_clock() {
        use crate::shell::{EVENT_PREFIX, STATE_KEY};
        let before = super::without_clock(&serde_json::json!({"a": 1, "clock_ms": 5}));
        let after = |state: serde_json::Value| state.to_string();
        let moved = super::stored_difference(
            STATE_KEY,
            &after(serde_json::json!({"a": 1, "clock_ms": 9})),
            &before,
        );
        assert_eq!(moved, None, "only the clock moved");
        let changed = super::stored_difference(
            STATE_KEY,
            &after(serde_json::json!({"a": 2, "clock_ms": 5})),
            &before,
        );
        assert_eq!(changed.as_deref(), Some("changed the stored state"));
        assert_eq!(
            super::stored_difference(STATE_KEY, "not json", &before),
            None
        );
        let event_key = format!("{EVENT_PREFIX}7");
        let wrote = super::stored_difference(&event_key, "{}", &before);
        assert_eq!(wrote, Some(format!("wrote the event {event_key}")));
        let other = super::stored_difference("other", "{}", &before);
        assert_eq!(other.as_deref(), Some("wrote other"));
    }

    /// A sim whose stored core state is `state`, at the time `now_ms` it starts at.
    fn sim_storing(state: Option<serde_json::Value>) -> Sim {
        let mut sim = Sim::new(HostConfig::default(), Variant::Correct);
        if let Some(state) = state {
            let batch = crate::host::BatchId(1);
            let entries = vec![(crate::shell::STATE_KEY.to_string(), state.to_string())];
            sim.store.stage(batch, entries);
            assert!(sim.store.apply(batch));
        }
        sim
    }

    #[test]
    fn a_verification_is_ready_when_one_is_queued_out_of_backoff_and_none_is_running() {
        use serde_json::json;
        let now = Sim::new(HostConfig::default(), Variant::Correct).now_ms();
        let queued = |retry: serde_json::Value| json!({"verifications": [{"retry_at_ms": retry}]});
        assert!(!sim_storing(None).verification_ready(), "nothing is stored");
        assert!(
            sim_storing(Some(queued(json!(null)))).verification_ready(),
            "no backoff"
        );
        assert!(
            sim_storing(Some(queued(json!(now)))).verification_ready(),
            "due now"
        );
        assert!(sim_storing(Some(queued(json!(now - 1)))).verification_ready());
        assert!(
            !sim_storing(Some(queued(json!(now + 1)))).verification_ready(),
            "in backoff"
        );
        let running = json!({
            "verification_in_flight": {"dispatch": 3},
            "verifications": [{"retry_at_ms": null}],
        });
        assert!(
            !sim_storing(Some(running)).verification_ready(),
            "one is running"
        );
        let idle = json!({"verification_in_flight": null, "verifications": [{}]});
        assert!(sim_storing(Some(idle)).verification_ready());
        assert!(!sim_storing(Some(json!({"verifications": []}))).verification_ready());
        assert!(
            !sim_storing(Some(json!({}))).verification_ready(),
            "no queue"
        );
    }

    #[test]
    fn the_deadline_of_a_call_the_lander_has_not_reached_answers_unknown_for_it() {
        let mut sim = submitted_commit(|sim| sim.late_runs(10_000_000));
        assert!(sim.quiet());
        for _ in 0..12 {
            sim.advance(100_000);
            assert!(sim.quiet());
        }
        let cut_off = sim.lander().cutoffs().get(&fork()).copied().unwrap_or(0);
        assert!(
            cut_off >= 1,
            "the adapter's deadline never answered: {cut_off}"
        );
    }

    #[test]
    fn the_deadline_of_an_answered_call_is_not_a_reason_to_move_the_clock() {
        let mut sim = submitted_commit(|_| {});
        for _ in 0..3 {
            sim.advance(10);
            assert!(sim.quiet());
        }
        assert!(merged(&sim), "the script merged nothing");
        assert!(sim.open_calls.is_empty(), "every call was answered");
        assert!(
            !sim.timeline.is_empty(),
            "the answered calls left their deadlines"
        );
        assert_eq!(sim.next_due_ms(), None);
    }

    fn reply_due(at_ms: u64, sim: &mut Sim) {
        use crate::host::call::{CallAnswer, CallId};
        let reply = super::Due::Reply {
            call: CallId(1),
            answer: CallAnswer::Unknown,
            epoch: 0,
        };
        sim.schedule(at_ms, reply);
    }

    #[test]
    fn the_next_due_time_is_the_earliest_live_item_and_skips_a_dead_deadline() {
        use crate::host::call::CallId;
        let mut sim = Sim::new(HostConfig::default(), Variant::Correct);
        assert_eq!(sim.next_due_ms(), None, "nothing is scheduled");
        reply_due(30, &mut sim);
        reply_due(20, &mut sim);
        let dead = super::Due::Deadline {
            call: CallId(7),
            epoch: 1,
        };
        sim.schedule(5, dead);
        assert_eq!(sim.next_due_ms(), Some(20));
    }

    #[test]
    fn an_item_due_exactly_now_is_delivered_and_one_due_later_waits() {
        let mut sim = Sim::new(HostConfig::default(), Variant::Correct);
        let now = sim.now_ms();
        reply_due(now + 1, &mut sim);
        assert!(!sim.deliver_due(), "not yet due");
        assert_eq!(sim.timeline.len(), 1);
        reply_due(now, &mut sim);
        assert!(sim.deliver_due(), "due exactly now");
        assert_eq!(sim.timeline.len(), 1, "only the item due now was taken");
        assert_eq!(sim.answers.len(), 1, "its answer reached the host");
    }

    #[test]
    fn the_clock_jumps_onto_the_next_due_item_and_that_item_is_delivered_there() {
        let mut sim = Sim::new(HostConfig::default(), Variant::Correct);
        let start = sim.now_ms();
        sim.wake = None;
        reply_due(start + 20, &mut sim);
        sim.jump_to_wake();
        assert_eq!(sim.now_ms(), start + 20);
        assert!(sim.deliver_due(), "the item the clock jumped to is due");
    }

    #[test]
    fn a_run_counts_its_trials_and_its_merged_claims() {
        use crate::host::call::Request;
        use crate::protocol::{AgentId, CommitId};
        let trial = Request::Trial {
            agent: AgentId("a".to_string()),
            commit: None,
            before: CommitId("b".to_string()),
            main: CommitId("m".to_string()),
        };
        assert!(crate::sim::is_trial(&trial));
        let read = Request::ReadHead {
            submitted: Vec::new(),
        };
        assert!(!crate::sim::is_trial(&read));
        let fresh = Sim::new(HostConfig::default(), Variant::Correct);
        assert_eq!(crate::sim::merged_events(&fresh), 0);
        let sim = merged_with_repeated_replies();
        assert_eq!(crate::sim::merged_events(&sim), 1);
    }

    #[test]
    fn the_merge_path_notes_each_dispatch_it_makes() {
        let mut sim = submitted_commit(|_| {});
        for _ in 0..3 {
            sim.advance(10);
            assert!(sim.quiet());
        }
        let notes = sim.slot_notes();
        assert_eq!(notes.len(), sim.dispatches().len());
        assert!(!notes.is_empty());
        assert_eq!(notes[0].call, super::SlotCall::MergeStart);
        assert!(notes.iter().all(|note| !note.verification_ready));
    }
}

/// What the checker for a claim in doubt takes as an answer, decided on states built by hand.
#[cfg(test)]
mod taken {
    use serde_json::{json, Value};

    use super::{answered_at, taken_probe, with_flight_and_work, TakenProbe, STATE_KEY};
    use crate::host::call::{Call, CallAnswer, CallId, DispatchId, Request};
    use crate::host::{BatchId, HostConfig, Input};
    use crate::protocol::{AgentId, ClaimId, CommitId};
    use crate::sim::driver::Sim;
    use crate::sim::variant::Variant;

    const NOW: u64 = 1_000;
    const STAGES: [&str; 4] = ["prepare", "test", "land", "reconcile"];

    fn commit() -> CommitId {
        CommitId("c".to_string())
    }

    fn request(stage: &str) -> Request {
        match stage {
            "prepare" => Request::Prepare {
                claim: ClaimId(4),
                agent: AgentId("a".to_string()),
                fork_commit: commit(),
                scopes: Vec::new(),
            },
            "test" => Request::Test {
                base: commit(),
                head: commit(),
            },
            "land" => Request::Land {
                base: commit(),
                head: commit(),
            },
            "reconcile" => Request::Reconcile { head: commit() },
            "trial" => Request::Trial {
                agent: AgentId("a".to_string()),
                commit: None,
                before: commit(),
                main: commit(),
            },
            _ => Request::ReadHead {
                submitted: Vec::new(),
            },
        }
    }

    fn call(stage: &str, dispatch: u64) -> Call {
        Call {
            id: CallId(9),
            dispatch_id: DispatchId(dispatch),
            request: request(stage),
            deadline_ms: u64::MAX,
        }
    }

    fn state(stage: &str, dispatch: u64, in_doubt: bool, retry_at_ms: Value) -> Value {
        json!({
            "clock_ms": 5,
            "merge_in_flight": {"claim": 4, "dispatch": dispatch, "stage": {"stage": stage}},
            "claims": {"4": {"work": {"in_doubt": in_doubt, "retry_at_ms": retry_at_ms}}},
        })
    }

    fn probe_of(stage: &str, retry_at_ms: Value, now: Option<u64>) -> Option<TakenProbe> {
        taken_probe(&state(stage, 3, true, retry_at_ms), &call(stage, 3), now)
    }

    #[test]
    fn a_call_is_taken_only_at_the_stage_of_its_own_kind() {
        for asked in STAGES {
            for held in STAGES {
                let probe = taken_probe(&state(held, 3, true, Value::Null), &call(asked, 3), None);
                assert_eq!(
                    probe.is_some(),
                    asked == held,
                    "{asked} call, {held} flight"
                );
            }
        }
        for asked in ["trial", "read_head"] {
            let probe = taken_probe(
                &state("prepare", 3, true, Value::Null),
                &call(asked, 3),
                None,
            );
            assert!(probe.is_none(), "{asked} is never taken");
        }
    }

    #[test]
    fn a_call_needs_the_flights_dispatch_a_claim_in_doubt_and_its_entry() {
        let held = state("land", 3, true, Value::Null);
        assert!(taken_probe(&held, &call("land", 3), None).is_some());
        assert!(
            taken_probe(&held, &call("land", 4), None).is_none(),
            "other dispatch"
        );
        let quiet = state("land", 3, false, Value::Null);
        assert!(
            taken_probe(&quiet, &call("land", 3), None).is_none(),
            "not in doubt"
        );
        let mut no_flight = state("land", 3, true, Value::Null);
        no_flight["merge_in_flight"] = Value::Null;
        assert!(taken_probe(&no_flight, &call("land", 3), None).is_none());
        let mut no_claim = state("land", 3, true, Value::Null);
        no_claim["claims"] = json!({});
        assert!(taken_probe(&no_claim, &call("land", 3), None).is_none());
    }

    #[test]
    fn a_flight_inside_its_backoff_is_not_taken_and_one_due_is() {
        assert!(
            probe_of("reconcile", json!(NOW + 1), Some(NOW)).is_none(),
            "due later"
        );
        assert!(
            probe_of("reconcile", json!(NOW), Some(NOW)).is_some(),
            "due now"
        );
        assert!(
            probe_of("reconcile", json!(NOW - 1), Some(NOW)).is_some(),
            "due before"
        );
        assert!(
            probe_of("reconcile", json!(NOW), None).is_none(),
            "due, time unknown"
        );
        assert!(
            probe_of("reconcile", Value::Null, None).is_some(),
            "no backoff"
        );
    }

    #[test]
    fn a_taken_call_keeps_what_the_answer_may_move() {
        let held = state("test", 3, true, Value::Null);
        let probe = taken_probe(&held, &call("test", 3), None).expect("taken");
        assert_eq!((probe.call, probe.dispatch, probe.claim), (9, 3, 4));
        assert_eq!(probe.stage, "test");
        assert_eq!(probe.flight, held["merge_in_flight"]);
        assert_eq!(probe.claim_entry, held["claims"]["4"]);
    }

    #[test]
    fn answered_at_is_the_time_of_an_answer_and_nothing_for_any_other_input() {
        let replied = Input::Replied {
            now_ms: 7,
            call: CallId(1),
            answer: CallAnswer::Unknown,
        };
        assert_eq!(answered_at(&replied), Some(7));
        let lost = Input::CallLost {
            now_ms: 7,
            call: CallId(1),
        };
        assert_eq!(answered_at(&lost), Some(7));
        assert_eq!(answered_at(&Input::Wake { now_ms: 7 }), None);
    }

    fn probe_for_restore() -> TakenProbe {
        let held = json!({"work": {"in_doubt": true, "moved": 1}, "fence": 2});
        TakenProbe {
            call: 9,
            dispatch: 3,
            stage: "reconcile".to_string(),
            claim: 4,
            flight: json!({"claim": 4, "dispatch": 3}),
            claim_entry: held,
        }
    }

    #[test]
    fn the_flight_and_work_go_back_and_a_claim_the_answer_removed_comes_back() {
        let taken = probe_for_restore();
        let after = json!({
            "clock_ms": 8,
            "merge_in_flight": {"claim": 4, "dispatch": 5},
            "claims": {"4": {"work": {"in_doubt": false}, "fence": 2}},
        });
        let restored: Value =
            serde_json::from_str(&with_flight_and_work(&after.to_string(), &taken)).expect("json");
        assert_eq!(restored["merge_in_flight"], taken.flight);
        assert_eq!(restored["claims"]["4"]["work"], taken.claim_entry["work"]);
        assert_eq!(restored["clock_ms"], 8, "the rest is left as it was");
        let gone = json!({"merge_in_flight": null, "claims": {}});
        let back: Value =
            serde_json::from_str(&with_flight_and_work(&gone.to_string(), &taken)).expect("json");
        assert_eq!(back["claims"]["4"], taken.claim_entry);
        assert_eq!(back["merge_in_flight"], taken.flight);
        assert_eq!(with_flight_and_work("not json", &taken), "not json");
    }

    fn staged_with(variant: Variant, stage: &str) -> (Vec<(String, String)>, Option<String>) {
        let mut sim = Sim::new(HostConfig::default(), variant);
        let after = json!({"merge_in_flight": null, "claims": {}}).to_string();
        let entries = vec![
            (STATE_KEY.to_string(), after.clone()),
            ("event:1".to_string(), "{}".to_string()),
        ];
        sim.store.stage(BatchId(1), entries);
        sim.answer_state = Some(after);
        let mut taken = probe_for_restore();
        taken.stage = stage.to_string();
        sim.drop_if_planted(&taken);
        let staged = sim.store.staged().expect("staged").to_vec();
        (staged, sim.answer_state.clone())
    }

    fn rewritten(variant: Variant, stage: &str) -> bool {
        let (staged, asked) = staged_with(variant, stage);
        let event = staged.iter().find(|(key, _)| key == "event:1");
        assert_eq!(
            event.map(|(_, json)| json.as_str()),
            Some("{}"),
            "events are left alone"
        );
        let state = staged
            .iter()
            .find(|(key, _)| key == STATE_KEY)
            .expect("state");
        let state_changed = state.1.contains("dispatch");
        assert_eq!(
            asked.is_some_and(|json| json.contains("dispatch")),
            state_changed
        );
        state_changed
    }

    #[test]
    fn a_planted_core_drops_only_the_answers_of_its_own_stage() {
        assert!(rewritten(
            Variant::DoubtedReconcileAnswerDropped,
            "reconcile"
        ));
        assert!(!rewritten(
            Variant::DoubtedReconcileAnswerDropped,
            "prepare"
        ));
        assert!(rewritten(Variant::DoubtedPrepareAnswerDropped, "prepare"));
        assert!(!rewritten(
            Variant::DoubtedPrepareAnswerDropped,
            "reconcile"
        ));
        assert!(!rewritten(Variant::Correct, "reconcile"));
        assert!(!rewritten(Variant::UntoldDoubt, "prepare"));
    }
}
