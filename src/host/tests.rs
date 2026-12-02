//! Host tests of the call path: each is named for the rule of `docs/reference/runtime-rules.md`
//! it pins. They drive the host through the testkit, so they read transcripts and outputs, not
//! the host's fields.

use serde_json::{json, Value};

use super::batch::{Held, Pending};
use super::call::{Call, CallAnswer, CallId, DispatchId, Request};
use super::call::{Refusal, TrialResult};
use super::core_slot::{ApplyError, CoreSlot, Prepared, Waits};
use super::replay::REPLAY_BUFFER_EVENTS;
use super::testkit::{Testkit, SETTLE_LIMIT};
use super::wake::{self, WakeStep};
use super::{BatchId, Host, HostConfig, Input, Output, SocketId};
use crate::coordinator::{Coordinator as Core, Effect};
use crate::merge::{
    MergeOutcome, RuleKind, INFRA_BACKOFF_BASE_MS, MAX_INFRA_RETRIES, MERGE_WATCHDOG_MS,
};
use crate::protocol::{
    AgentId, Assumption, ClaimId, ClientMsg, CommitId, Criterion, DecisionRecord, ErrorCode, Event,
    EventKind, Fence, Intent, Mode, OnConflict, ProtocolRange, RaceEntry, RaceId, RequestId, RunId,
    Scope, ScopeClaim, ServerMsg,
};
use crate::shell::{self, Outbound, Work, HARD_ENTRY_BYTES, SOFT_ENTRY_BYTES, STATE_LIMIT_MESSAGE};

const NOW_MS: u64 = 1_000;

fn config() -> HostConfig {
    HostConfig {
        repo: "repo-1".to_string(),
        run: Some("test".to_string()),
        ..HostConfig::default()
    }
}

fn kit() -> Testkit {
    Testkit::new(config())
}

fn hello(name: &str) -> ClientMsg {
    let hello = json!({"type": "hello", "agent": name, "base": "abc"});
    serde_json::from_value(hello).unwrap()
}

fn edit_file(path: &str) -> ScopeClaim {
    ScopeClaim {
        scope: Scope::File { path: path.into() },
        mode: Mode::EditBody,
    }
}

fn claim(req: u64, path: &str, summary: &str) -> ClientMsg {
    ClientMsg::Claim {
        req: RequestId(req),
        intent: Intent {
            summary: summary.to_string(),
            task_ref: None,
            assumptions: Vec::new(),
        },
        scopes: vec![edit_file(path)],
        on_conflict: OnConflict::Fail,
    }
}

fn label(output: &Output) -> &'static str {
    match output {
        Output::Load => "Load",
        Output::Commit { .. } => "Commit",
        Output::Send { .. } => "Send",
        Output::SetSession { .. } => "SetSession",
        Output::Close { .. } => "Close",
        Output::ReadEvents { .. } => "ReadEvents",
        Output::SetWake { .. } => "SetWake",
        Output::Call(_) => "Call",
        Output::Log { .. } => "Log",
        Output::Warn { .. } => "Warn",
        Output::Metric { .. } => "Metric",
    }
}

/// What the host produced after `mark` outputs, by kind.
fn labels_since(kit: &Testkit, mark: usize) -> Vec<&'static str> {
    kit.history()[mark..].iter().map(label).collect()
}

fn count(kit: &Testkit, wanted: &str) -> usize {
    kit.history()
        .iter()
        .filter(|output| label(output) == wanted)
        .count()
}

/// Open a socket for `name`, say hello and let the host finish.
fn welcomed(kit: &mut Testkit, name: &str) -> SocketId {
    let sock = kit.open(name);
    kit.send(sock, &hello(name));
    kit.settle();
    sock
}

fn granted(kit: &Testkit, sock: SocketId) -> (ClaimId, Fence) {
    for msg in kit.received(sock) {
        if let ServerMsg::Granted { claim, fence, .. } = msg {
            return (*claim, *fence);
        }
    }
    panic!("no grant in {:?}", kit.received(sock));
}

/// The answer of a merge that landed `new` on top of `old`.
/// The answer to a `Land`: main holds `new`.
fn landed() -> CallAnswer {
    CallAnswer::Landed {
        head: CommitId("new".into()),
    }
}

/// The answer to a `Prepare`: `new` is on the candidate ref, on top of `old`.
fn prepared() -> CallAnswer {
    CallAnswer::Prepared {
        base: CommitId("old".into()),
        head: CommitId("new".into()),
    }
}

/// Answers the `Prepare` that is out and the `Test` after it, so the merge is at its `Land`, and
/// returns that call. What the core does with each answer is in `host_a_merge_is_three_calls...`.
fn reach_the_land_call(kit: &mut Testkit) -> CallId {
    let prepare = kit.calls().last().expect("a merge call is out").clone();
    assert!(
        matches!(prepare.request, Request::Prepare { .. }),
        "{prepare:?}"
    );
    kit.reply(prepare.id, prepared());
    kit.settle();
    let test = kit.calls().last().expect("the Test follows").clone();
    assert!(matches!(test.request, Request::Test { .. }), "{test:?}");
    kit.reply(test.id, CallAnswer::Tested);
    kit.settle();
    let land = kit.calls().last().expect("the Land follows").clone();
    assert!(matches!(land.request, Request::Land { .. }), "{land:?}");
    land.id
}

fn state(kit: &Testkit) -> Value {
    serde_json::from_str(kit.stored_state().expect("a stored state")).unwrap()
}

/// Run the wake that is due now until it waits for a call or ends.
fn wake(kit: &mut Testkit) {
    kit.wake_now();
    kit.settle();
}

/// A wake suspended at a head read: a poke is counted and the wake asks for the head.
fn head_read_outstanding(kit: &mut Testkit) -> Call {
    kit.poke();
    kit.settle();
    wake(kit);
    let call = kit.calls().last().expect("the wake asked for the head");
    assert!(matches!(call.request, Request::ReadHead { .. }), "{call:?}");
    call.clone()
}

/// The stored core of a repo with enough 10 KB claims to be at least `at_least` bytes.
fn core_json_of_size(at_least: usize) -> String {
    let mut core = shell::load_core(None, Some("test"), None, Vec::new(), Vec::new()).unwrap();
    let summary = "x".repeat(10_000);
    let mut made = 0;
    loop {
        let json = serde_json::to_string(&core).unwrap();
        if json.len() >= at_least {
            return json;
        }
        let missing = (at_least - json.len()) / 11_000;
        for _ in 0..missing.max(1) {
            made += 1;
            let agent = AgentId(format!("filler-{made}"));
            core.handle(&agent, claim(1, &format!("f{made}.rs"), &summary), 1_000);
        }
    }
}

#[test]
fn host_a_load_builds_the_core_from_the_stored_state_and_the_deployment() {
    let mut fresh = Testkit::new(HostConfig {
        run: Some("fresh".to_string()),
        reviewers: Some("ana".to_string()),
        sensitive: Some("a/".to_string()),
        ..config()
    });
    welcomed(&mut fresh, "a1");
    assert_eq!(label(&fresh.history()[1]), "Load", "the first call loads");
    let created = state(&fresh);
    assert_eq!(created["config"]["run"], json!("fresh"));
    assert_eq!(created["reviewers"], json!(["ana"]));
    assert_eq!(created["sensitive"], json!(["a/"]));

    let mut reloaded = Testkit::new(HostConfig {
        run: Some("other".to_string()),
        reviewers: Some("bo".to_string()),
        sensitive: Some("b/".to_string()),
        ..config()
    });
    reloaded.seed("core", fresh.stored_state().unwrap().to_string());
    welcomed(&mut reloaded, "a1");
    let state = state(&reloaded);
    assert_eq!(
        state["config"]["run"],
        json!("fresh"),
        "a stored run is kept"
    );
    assert_eq!(state["reviewers"], json!(["bo"]));
    assert_eq!(state["sensitive"], json!(["b/"]));
}

#[test]
fn host_bad_deployment_lists_fail_closed_and_are_logged_without_their_text() {
    let mut kit = Testkit::new(HostConfig {
        reviewers: Some("ana, not valid".to_string()),
        sensitive: Some("a/, /abs".to_string()),
        ..config()
    });
    welcomed(&mut kit, "a1");
    assert_eq!(state(&kit)["reviewers"], json!([]), "nobody can review");
    assert_eq!(state(&kit)["sensitive"], json!([""]), "everything is held");
    let logs = kit.logs().join("\n");
    assert!(logs.contains("nobody can review"), "{logs}");
    assert!(logs.contains("every submission is held"), "{logs}");
    assert!(logs.contains("repo-1"), "{logs}");
    assert!(
        !logs.contains("not valid") && !logs.contains("/abs"),
        "{logs}"
    );
}

#[test]
fn host_corrupt_stored_state_fails_the_call_and_never_starts_empty() {
    let mut kit = kit();
    kit.seed("core", r#"{"claims":"intent-text""#.to_string());
    let sock = kit.open("a1");
    kit.send(sock, &hello("a1"));
    kit.settle();

    assert_eq!(
        count(&kit, "Commit"),
        0,
        "nothing is stored over the corrupt state"
    );
    assert_eq!(kit.stored_state(), Some(r#"{"claims":"intent-text""#));
    assert!(kit.received(sock).is_empty());
    let logs = kit.logs().join("\n");
    assert!(logs.contains("load state failed"), "{logs}");
    assert!(
        !logs.contains("intent-text"),
        "stored text is not echoed: {logs}"
    );

    kit.send(sock, &hello("a1"));
    assert_eq!(count(&kit, "Load"), 2, "the next call loads again");
}

#[test]
fn host_a_load_that_finishes_second_keeps_the_core_already_loaded() {
    let mut kit = kit();
    welcomed(&mut kit, "a1");
    let other = shell::load_core(None, Some("other"), None, Vec::new(), Vec::new()).unwrap();
    let stray = Input::Loaded {
        now_ms: kit.now_ms(),
        stored: Some(serde_json::to_string(&other).unwrap()),
    };
    kit.input(stray);
    kit.settle();

    let sock = kit.open("a2");
    kit.send(sock, &hello("a2"));
    kit.settle();
    assert_eq!(count(&kit, "Load"), 1, "a loaded core is not loaded again");
    assert_eq!(
        state(&kit)["config"]["run"],
        json!("test"),
        "the first core stays"
    );
}

#[test]
fn host_the_wake_is_computed_after_each_step_with_this_instances_waits() {
    let mut kit = kit();
    let (sock, _, _) = submitted(&mut kit);
    assert_eq!(kit.wake(), Some(kit.now_ms() + 1), "the merge is due now");

    wake(&mut kit);
    assert_eq!(kit.calls().len(), 1);

    kit.send(sock, &ClientMsg::Heartbeat);
    kit.settle();
    assert_eq!(
        kit.wake(),
        Some(kit.now_ms() + MERGE_WATCHDOG_MS),
        "a merge waiting here leaves only the watchdog"
    );

    let land = reach_the_land_call(&mut kit);
    kit.reply(land, landed());
    kit.settle();
    assert_ne!(
        kit.wake(),
        Some(kit.now_ms() + MERGE_WATCHDOG_MS),
        "the answered call no longer holds the wake back"
    );
}

#[test]
fn host_a_refused_or_oversized_call_drops_the_core() {
    let mut soft = kit();
    soft.seed("core", core_json_of_size(SOFT_ENTRY_BYTES - 30_000));
    let sock = welcomed(&mut soft, "a1");
    let mark = soft.history().len();
    soft.send(sock, &claim(7, "big.rs", &"y".repeat(60_000)));
    assert_eq!(
        labels_since(&soft, mark),
        ["Log", "Send"],
        "refused at once"
    );
    let ServerMsg::Error { req, code, message } = soft.received(sock).last().unwrap() else {
        panic!("the sender is told");
    };
    assert_eq!(*req, Some(RequestId(7)));
    assert_eq!(*code, ErrorCode::Malformed);
    assert_eq!(message, STATE_LIMIT_MESSAGE);
    let mark = soft.history().len();
    soft.send(sock, &ClientMsg::Heartbeat);
    assert_eq!(labels_since(&soft, mark), ["Load"], "the core was dropped");
    soft.settle();
    assert!(
        !soft.stored_state().unwrap().contains("big.rs"),
        "nothing was stored"
    );

    let mut hard = kit();
    hard.seed("core", core_json_of_size(HARD_ENTRY_BYTES + 1));
    let sock = hard.open("a1");
    hard.send(sock, &hello("a1"));
    hard.settle();
    assert_eq!(
        count(&hard, "Commit"),
        0,
        "nothing is stored over the hard limit"
    );
    assert!(hard.received(sock).is_empty());
    assert!(hard.logs().join("\n").contains("store state failed"));
    let mark = hard.history().len();
    hard.send(sock, &hello("a1"));
    assert_eq!(labels_since(&hard, mark), ["Load"], "the core was dropped");
}

#[test]
fn host_the_soft_limit_judges_growth_against_the_size_last_written() {
    let mut json = core_json_of_size(SOFT_ENTRY_BYTES + 3_000);
    json.push_str(&" ".repeat(100_000));
    let mut kit = kit();
    kit.seed("core", json);
    let sock = welcomed(&mut kit, "a1");

    kit.send(sock, &claim(1, "a.rs", "small"));
    kit.settle();
    assert!(
        matches!(kit.received(sock).last(), Some(ServerMsg::Error { .. })),
        "the size is the one just written, not the padded one that was read, so this grows it"
    );
}

#[test]
fn host_the_core_is_reloaded_after_a_lander_call_before_the_answer_is_applied() {
    let mut kit = kit();
    welcomed(&mut kit, "a1");
    let call = head_read_outstanding(&mut kit);

    kit.fail_next_commit();
    kit.poke();
    kit.settle();
    let mark = kit.history().len();
    kit.reply(call.id, CallAnswer::Unknown);
    assert_eq!(
        labels_since(&kit, mark),
        ["Load"],
        "the dropped core is reloaded first"
    );
    kit.settle();
    assert_eq!(
        labels_since(&kit, mark),
        ["Load", "Log", "Commit", "SetWake", "SetWake"],
        "then the answer is applied and stored, a head that is not one is logged, the wake ends"
    );
    assert!(
        !kit.logs().iter().any(|line| line.contains("not loaded")),
        "{:?}",
        kit.logs()
    );
}

#[test]
fn an_answer_for_a_call_the_host_does_not_wait_on_changes_nothing() {
    let mut kit = kit();
    welcomed(&mut kit, "a1");
    let before = kit.stored_state().unwrap().to_string();
    let mark = kit.history().len();
    kit.reply(CallId(99), CallAnswer::Tested);
    assert_eq!(labels_since(&kit, mark), ["Log"]);
    assert!(kit.logs().last().unwrap().contains("no such call"));
    assert_eq!(kit.stored_state(), Some(before.as_str()));
}

#[test]
fn a_commit_answer_for_another_batch_is_ignored() {
    let mut kit = kit();
    let sock = kit.open("a1");
    kit.send(sock, &hello("a1"));
    kit.deliver_next();
    let mark = kit.history().len();
    let wrong = Input::Committed {
        now_ms: kit.now_ms(),
        batch: BatchId(99),
    };
    kit.input(wrong);
    assert_eq!(labels_since(&kit, mark), ["Log"], "nothing is released");
    assert!(kit.received(sock).is_empty());
    kit.settle();
    assert_eq!(
        kit.received(sock).len(),
        1,
        "its own batch releases the Welcome"
    );
}

#[test]
fn host_due_leases_expire_in_their_own_write_before_a_client_message() {
    let mut kit = kit();
    let first = welcomed(&mut kit, "a1");
    kit.send(first, &claim(1, "x.rs", "s"));
    kit.settle();
    let commits = count(&kit, "Commit");

    kit.send(first, &ClientMsg::Heartbeat);
    kit.settle();
    assert_eq!(count(&kit, "Commit"), commits + 1, "nothing due, one write");

    kit.advance(shell::LEASE_MS - 1);
    kit.send(first, &ClientMsg::Heartbeat);
    kit.settle();
    assert_eq!(
        count(&kit, "Commit"),
        commits + 2,
        "a lease not yet due is not expired"
    );

    kit.advance(shell::LEASE_MS + 1);
    let second = kit.open("a2");
    let mark = kit.history().len();
    kit.send(second, &hello("a2"));
    assert_eq!(
        labels_since(&kit, mark),
        ["Commit"],
        "the expiry is a write of its own"
    );
    assert!(kit.received(second).is_empty(), "the message waits for it");
    kit.deliver_next();
    assert_eq!(
        labels_since(&kit, mark),
        ["Commit", "Send", "SetWake", "Commit"],
        "the owner is told, then the message runs"
    );
    assert!(matches!(
        kit.received(first).last(),
        Some(ServerMsg::LeaseExpired { .. })
    ));
    kit.settle();
    kit.send(second, &claim(2, "x.rs", "s"));
    kit.settle();
    assert!(matches!(
        kit.received(second).last(),
        Some(ServerMsg::Granted { .. })
    ));
}

fn welcome_range(kit: &Testkit, sock: SocketId) -> Option<ProtocolRange> {
    let ServerMsg::Welcome { protocol_range, .. } = &kit.received(sock)[0] else {
        panic!("expected Welcome, got {:?}", kit.received(sock));
    };
    *protocol_range
}

#[test]
fn host_a_welcome_announces_the_protocol_range_the_config_sets() {
    let range = ProtocolRange { min: 3, max: 7 };
    let mut kit = Testkit::new(HostConfig {
        protocol_range: Some(range),
        ..config()
    });
    let sock = welcomed(&mut kit, "a1");
    assert_eq!(welcome_range(&kit, sock), Some(range));
    kit.restart();
    let again = welcomed(&mut kit, "a2");
    assert_eq!(
        welcome_range(&kit, again),
        Some(range),
        "the range is applied on every load, not stored"
    );
}

#[test]
fn host_a_welcome_announces_this_builds_protocol_when_the_config_sets_no_range() {
    let mut kit = kit();
    let sock = welcomed(&mut kit, "a1");
    assert_eq!(welcome_range(&kit, sock), Some(ProtocolRange::current()));
}

#[test]
fn host_a_client_call_persists_then_binds_then_settles() {
    let mut kit = kit();
    let sock = kit.open("a1");
    kit.send(sock, &hello("a1"));
    assert_eq!(labels_since(&kit, 0), ["SetSession", "Load"]);
    kit.deliver_next();
    assert_eq!(labels_since(&kit, 0), ["SetSession", "Load", "Commit"]);
    assert!(kit
        .session(sock)
        .is_some_and(|session| session.agent.is_none()));
    assert!(kit.received(sock).is_empty());
    kit.deliver_next();
    assert_eq!(
        labels_since(&kit, 0),
        [
            "SetSession",
            "Load",
            "Commit",
            "SetSession",
            "Send",
            "SetWake"
        ],
        "persist, then bind, then settle with the sender"
    );
    assert_eq!(
        kit.session(sock).and_then(|session| session.agent.clone()),
        Some(AgentId("a1".to_string()))
    );
    assert!(matches!(kit.received(sock)[0], ServerMsg::Welcome { .. }));

    let mark = kit.history().len();
    kit.send(sock, &claim(1, "x.rs", "s"));
    kit.settle();
    assert_eq!(
        labels_since(&kit, mark),
        ["Commit", "Send", "SetWake"],
        "a grant binds nothing"
    );
}

#[test]
fn host_a_failed_commit_drops_the_core_and_sends_nothing() {
    let mut kit = kit();
    let sock = welcomed(&mut kit, "a1");
    let before = kit.stored_state().unwrap().to_string();
    let received = kit.received(sock).len();

    kit.fail_next_commit();
    kit.send(sock, &claim(1, "x.rs", "s"));
    kit.settle();
    assert_eq!(kit.closed(sock).map(|(code, _)| *code), Some(1011));
    assert_eq!(kit.received(sock).len(), received, "nothing is sent");
    assert_eq!(kit.stored_state(), Some(before.as_str()));
    assert!(kit
        .logs()
        .last()
        .unwrap()
        .contains("persist state and events failed"));

    assert_eq!(
        count(&kit, "Load"),
        2,
        "the core is reloaded from storage, for the withdrawal of the closed socket"
    );
}

/// Attempts the host makes at one batch.
const COMMIT_ATTEMPTS: usize = 3;

/// The entries of each `Commit` the host issued after `mark` outputs.
fn commits_since(kit: &Testkit, mark: usize) -> Vec<Vec<(String, String)>> {
    let mut commits = Vec::new();
    for output in &kit.history()[mark..] {
        if let Output::Commit { entries, .. } = output {
            commits.push(entries.clone());
        }
    }
    commits
}

#[test]
fn host_a_failed_commit_is_retried_with_the_batch_and_sent_only_once_stored() {
    let mut kit = kit();
    let sock = welcomed(&mut kit, "a1");
    let received = kit.received(sock).len();
    let loads = count(&kit, "Load");

    kit.fail_commits(1);
    let mark = kit.history().len();
    kit.send(sock, &claim(1, "x.rs", "s"));
    kit.deliver_next();
    assert_eq!(
        kit.received(sock).len(),
        received,
        "nothing is sent while the batch is not stored"
    );
    assert_eq!(kit.closed(sock), None, "the socket stays open");
    kit.settle();

    let commits = commits_since(&kit, mark);
    assert_eq!(commits.len(), 2, "one retry");
    assert_eq!(commits[0], commits[1], "the same batch, from memory");
    assert!(matches!(
        kit.received(sock).last(),
        Some(ServerMsg::Granted { .. })
    ));
    assert_eq!(kit.received(sock).len(), received + 1, "sent once");
    assert_eq!(count(&kit, "Load"), loads, "the core is kept");
    assert!(state(&kit).to_string().contains("x.rs"));
}

#[test]
fn host_each_retry_of_a_commit_logs_which_attempt_it_is() {
    let mut kit = kit();
    let sock = welcomed(&mut kit, "a1");
    kit.fail_commits(super::batch::MAX_COMMIT_ATTEMPTS - 1);
    kit.send(sock, &claim(1, "x.rs", "s"));
    kit.settle();
    let retries: Vec<&String> = kit
        .logs()
        .iter()
        .filter(|line| line.contains("retrying"))
        .collect();
    assert_eq!(retries.len(), 2, "{retries:?}");
    assert_eq!(super::batch::MAX_COMMIT_ATTEMPTS, 3);
    let last = super::batch::MAX_COMMIT_ATTEMPTS;
    for (retry, attempt) in retries.iter().zip(2..) {
        let wanted = format!("retrying (attempt {attempt} of {last})");
        assert!(retry.ends_with(&wanted), "{retries:?}");
    }
}

#[test]
fn host_a_commit_that_fails_every_attempt_drops_the_core_and_sends_nothing() {
    let mut kit = kit();
    let sock = welcomed(&mut kit, "a1");
    let before = kit.stored_state().unwrap().to_string();
    let received = kit.received(sock).len();

    kit.fail_commits(COMMIT_ATTEMPTS as u32);
    let mark = kit.history().len();
    kit.send(sock, &claim(1, "x.rs", "s"));
    kit.settle();

    assert_eq!(commits_since(&kit, mark).len(), COMMIT_ATTEMPTS);
    assert_eq!(kit.closed(sock).map(|(code, _)| *code), Some(1011));
    assert_eq!(kit.received(sock).len(), received, "nothing is sent");
    assert_eq!(kit.stored_state(), Some(before.as_str()));
    assert!(kit
        .logs()
        .iter()
        .any(|line| line.contains("persist state and events failed")));
    assert_eq!(
        count(&kit, "Load"),
        2,
        "the core is dropped, so the withdrawal reloads it"
    );
}

#[test]
fn host_a_commit_that_fails_all_but_the_last_attempt_is_stored() {
    let mut kit = kit();
    let sock = welcomed(&mut kit, "a1");
    kit.fail_commits(COMMIT_ATTEMPTS as u32 - 1);
    let mark = kit.history().len();
    kit.send(sock, &claim(1, "x.rs", "s"));
    kit.settle();
    assert_eq!(commits_since(&kit, mark).len(), COMMIT_ATTEMPTS);
    assert_eq!(kit.closed(sock), None);
    assert!(matches!(
        kit.received(sock).last(),
        Some(ServerMsg::Granted { .. })
    ));
}

#[test]
fn host_an_input_queued_behind_a_failing_commit_runs_after_its_retry() {
    let mut kit = kit();
    let first = welcomed(&mut kit, "a1");
    let second = welcomed(&mut kit, "a2");
    kit.fail_commits(1);
    let received = kit.received(second).len();
    kit.send(first, &claim(1, "x.rs", "s"));
    kit.send(second, &claim(2, "x.rs", "t"));
    kit.deliver_next();
    assert_eq!(
        kit.received(second).len(),
        received,
        "the second claim waits for the retry"
    );
    kit.settle();
    assert!(matches!(
        kit.received(first).last(),
        Some(ServerMsg::Granted { .. })
    ));
    assert!(matches!(
        kit.received(second).last(),
        Some(ServerMsg::Denied { .. })
    ));
}

/// Release a stored batch with these outbound messages and no sender, with a1 connected and no
/// socket for "ghost", and say what the host produced.
fn release_with(outbound: Vec<Outbound>) -> (Testkit, SocketId, Vec<&'static str>) {
    let mut kit = kit();
    let sock = welcomed(&mut kit, "a1");
    let mark = kit.history().len();
    let held = Held {
        outbound,
        events: Vec::new(),
        reply_to: None,
        bind: None,
        next_wake_ms: None,
        calls: Vec::new(),
    };
    let committed = Pending::new(BatchId(99), Vec::new(), held, None).commit();
    let mut out = Vec::new();
    kit.host.release(kit.now_ms(), committed, &mut out);
    kit.execute(out);
    let labels = labels_since(&kit, mark);
    (kit, sock, labels)
}

fn welcome(lease_ms: u64) -> ServerMsg {
    ServerMsg::Welcome {
        head: CommitId("ab".repeat(20)),
        lease_ms,
        protocol: 1,
        protocol_range: None,
        merge_doubts: Vec::new(),
    }
}

fn mixed_outbound() -> Vec<Outbound> {
    vec![
        Outbound::Reply(welcome(1)),
        Outbound::Notify {
            agent: AgentId("ghost".to_string()),
            msg: welcome(2),
        },
        Outbound::Notify {
            agent: AgentId("a1".to_string()),
            msg: welcome(77),
        },
    ]
}

#[test]
fn host_settle_delivers_then_reschedules_even_when_delivery_failed() {
    let (kit, sock, labels) = release_with(mixed_outbound());
    assert_eq!(labels, ["Log", "Send", "SetWake"]);
    assert!(
        matches!(
            kit.received(sock).last(),
            Some(ServerMsg::Welcome { lease_ms: 77, .. })
        ),
        "delivery went on after the failure"
    );
}

#[test]
fn host_only_a_failed_send_to_the_sender_is_an_error() {
    let (kit, sock, labels) = release_with(mixed_outbound());
    assert_eq!(labels.iter().filter(|label| **label == "Log").count(), 1);
    assert!(kit.logs().last().unwrap().contains("deliver failed"));
    let welcomes = kit
        .received(sock)
        .iter()
        .filter(|msg| matches!(msg, ServerMsg::Welcome { .. }))
        .count();
    assert_eq!(
        welcomes, 2,
        "the hello's own and the notification; no reply, no ghost"
    );
}

#[test]
fn host_a_frame_during_an_outstanding_commit_is_applied_only_after_committed() {
    let mut kit = kit();
    let first = welcomed(&mut kit, "a1");
    let second = welcomed(&mut kit, "a2");
    let (first_before, second_before) = (kit.received(first).len(), kit.received(second).len());

    let mark = kit.history().len();
    kit.send(first, &claim(1, "x.rs", "s"));
    assert_eq!(labels_since(&kit, mark), ["Commit"]);
    kit.send(second, &claim(1, "y.rs", "s"));
    assert_eq!(
        labels_since(&kit, mark),
        ["Commit"],
        "the second frame waits for the commit"
    );

    kit.deliver_next();
    assert_eq!(
        labels_since(&kit, mark),
        ["Commit", "Send", "SetWake", "Commit"],
        "the first is settled, then the queued frame runs"
    );
    assert_eq!(kit.received(first).len(), first_before + 1);
    assert_eq!(
        kit.received(second).len(),
        second_before,
        "its reply waits for its own commit"
    );
    kit.settle();
    assert_eq!(kit.received(second).len(), second_before + 1);
}

#[test]
fn host_a_frame_during_an_outstanding_call_is_applied_at_once() {
    let mut kit = kit();
    let sock = welcomed(&mut kit, "a1");
    head_read_outstanding(&mut kit);
    assert_eq!(kit.calls().len(), 1, "a call is outstanding");

    let mark = kit.history().len();
    kit.send(sock, &ClientMsg::Heartbeat);
    assert_eq!(
        labels_since(&kit, mark),
        ["Commit"],
        "the frame does not wait for the call"
    );
}

#[test]
fn host_inputs_queue_behind_a_commit_not_behind_a_call() {
    let mut kit = kit();
    let sock = welcomed(&mut kit, "a1");
    let call = head_read_outstanding(&mut kit);

    let mark = kit.history().len();
    kit.send(sock, &ClientMsg::Heartbeat);
    kit.send(sock, &ClientMsg::Heartbeat);
    assert_eq!(labels_since(&kit, mark), ["Commit"], "one commit at a time");
    kit.reply(call.id, CallAnswer::Unknown);
    assert_eq!(
        labels_since(&kit, mark),
        ["Commit"],
        "an answer waits behind a commit as any input does"
    );
    kit.settle();
    let commits = labels_since(&kit, mark)
        .iter()
        .filter(|l| **l == "Commit")
        .count();
    assert_eq!(commits, 3, "every input ran, in order");
}

fn senders_since(kit: &Testkit, mark: usize) -> Vec<SocketId> {
    let mut socks = Vec::new();
    for output in &kit.history()[mark..] {
        if let Output::Send { sock, .. } = output {
            socks.push(*sock);
        }
    }
    socks
}

#[test]
fn host_queued_frames_run_in_the_order_they_arrived() {
    let mut kit = kit();
    let first = welcomed(&mut kit, "a1");
    let second = welcomed(&mut kit, "a2");
    let third = welcomed(&mut kit, "a3");

    let mark = kit.history().len();
    kit.send(first, &claim(1, "x.rs", "s"));
    kit.send(third, &claim(1, "z.rs", "s"));
    kit.send(second, &claim(1, "y.rs", "s"));
    kit.settle();
    assert_eq!(
        senders_since(&kit, mark),
        [first, third, second],
        "replies follow the order the frames were queued in"
    );
}

#[test]
fn a_commit_answer_for_an_earlier_batch_is_ignored() {
    let mut kit = kit();
    let sock = welcomed(&mut kit, "a1");
    kit.send(sock, &claim(1, "x.rs", "s"));
    let received = kit.received(sock).len();
    let mark = kit.history().len();
    let stale = Input::Committed {
        now_ms: kit.now_ms(),
        batch: BatchId(0),
    };
    kit.input(stale);
    assert_eq!(labels_since(&kit, mark), ["Log"], "nothing is released");
    assert_eq!(kit.received(sock).len(), received);
    kit.settle();
    assert_eq!(
        kit.received(sock).len(),
        received + 1,
        "its own batch releases"
    );
}

#[test]
fn host_a_commit_failure_for_an_earlier_batch_changes_nothing() {
    let mut kit = kit();
    let sock = welcomed(&mut kit, "a1");
    kit.send(sock, &claim(1, "x.rs", "s"));
    let received = kit.received(sock).len();
    let mark = kit.history().len();
    let now_ms = kit.now_ms();
    kit.input(Input::CommitFailed {
        now_ms,
        batch: BatchId(0),
    });
    assert_eq!(labels_since(&kit, mark), ["Log"], "no retry, no drop");
    kit.settle();
    assert_eq!(commits_since(&kit, mark).len(), 0);
    assert_eq!(
        kit.received(sock).len(),
        received + 1,
        "its own batch releases"
    );
    assert_eq!(kit.closed(sock), None);
}

#[test]
fn host_a_failed_commit_of_a_batch_holding_a_call_hands_out_nothing() {
    let mut kit = kit();
    submitted(&mut kit);
    kit.wake_now();
    kit.fail_next_commit();
    let mark = kit.history().len();
    kit.settle();
    assert_eq!(
        labels_since(&kit, mark),
        ["SetWake", "Commit", "Log", "Commit", "Log", "Commit", "Log", "SetWake"],
        "the expiry is stored; the marker's batch fails every attempt and hands out no Call"
    );
    assert!(kit.calls().is_empty());
    assert!(
        !state(&kit)["merge_in_flight"].is_object(),
        "no marker is stored"
    );
    kit.reply(CallId(1), prepared());
    assert!(kit.logs().last().unwrap().contains("no such call"));
}

fn grant_in(
    core: &mut Core,
    who: &str,
    path: &str,
    assumptions: Vec<Assumption>,
) -> (ClaimId, Fence) {
    let msg = ClientMsg::Claim {
        req: RequestId(1),
        intent: Intent {
            summary: "s".to_string(),
            task_ref: None,
            assumptions,
        },
        scopes: vec![edit_file(path)],
        on_conflict: OnConflict::Fail,
    };
    for effect in core.handle(&AgentId(who.to_string()), msg, NOW_MS) {
        if let Effect::Reply(ServerMsg::Granted { claim, fence, .. }) = effect {
            return (claim, fence);
        }
    }
    panic!("{who} was not granted {path}");
}

/// Submit the claim of `who` and have the reviewer approve it if the core asks for a review.
fn submit_in(core: &mut Core, who: &str, (claim, fence): (ClaimId, Fence), path: &str) {
    let submit = ClientMsg::Submit {
        req: RequestId(2),
        claim,
        fence,
        fork_commit: CommitId("ab".repeat(20)),
        touched: vec![edit_file(path)],
        decisions: DecisionRecord {
            evidence: vec!["tests passed".into()],
            ..DecisionRecord::default()
        },
    };
    for effect in core.handle(&AgentId(who.to_string()), submit, NOW_MS) {
        if let Effect::Reply(ServerMsg::ReviewRequired { claim, .. }) = effect {
            let approve = ClientMsg::Review {
                req: RequestId(3),
                claim,
                approve: true,
                note: None,
            };
            core.handle(&AgentId("felix".to_string()), approve, NOW_MS);
        }
    }
}

/// A core in which a1's claim on b.rs assumes a.rs and a2's edit of a.rs is submitted and due to
/// merge. Landing it queues the verification of the assumption.
fn core_with_a_challenger_submitted() -> (Core, (ClaimId, Fence)) {
    let reviewers = shell::reviewers_or_none(Some("felix"), |_| {});
    let mut core = shell::load_core(None, Some("test"), None, reviewers, Vec::new()).unwrap();
    let assumption = Assumption {
        scope: Scope::File {
            path: "a.rs".into(),
        },
        statement: "f returns Some".to_string(),
    };
    grant_in(&mut core, "a1", "b.rs", vec![assumption]);
    let challenger = grant_in(&mut core, "a2", "a.rs", Vec::new());
    submit_in(&mut core, "a2", challenger, "a.rs");
    (core, challenger)
}

/// A stored core in which a2's edit of a.rs has merged and the verification of a1's assumption is
/// queued.
fn core_json_with_a_queued_verification() -> String {
    let (mut core, challenger) = core_with_a_challenger_submitted();
    core.begin_merge(NOW_MS)
        .expect("the challenger is due to merge");
    let landed = MergeOutcome::Merged {
        base: CommitId("old".into()),
        head: CommitId("new".into()),
    };
    core.settle_merge(core.merge_flight_id(challenger.0), &landed, NOW_MS);
    serde_json::to_string(&core).unwrap()
}

#[test]
fn host_a_trial_counts_as_this_instance_verifying() {
    let mut kit = Testkit::new(HostConfig {
        reviewers: Some("felix".to_string()),
        ..config()
    });
    kit.seed("core", core_json_with_a_queued_verification());
    let sock = welcomed(&mut kit, "a1");
    assert_eq!(
        kit.wake(),
        Some(kit.now_ms() + 1),
        "the verification is due now"
    );

    wake(&mut kit);
    assert_eq!(kit.calls().len(), 1);
    assert!(matches!(kit.calls()[0].request, Request::Trial { .. }));

    kit.send(sock, &ClientMsg::Heartbeat);
    kit.settle();
    assert_eq!(
        kit.wake(),
        Some(kit.now_ms() + shell::LEASE_MS),
        "a verification waiting here leaves only the watchdog, behind the next lease expiry"
    );
}

#[test]
fn host_an_open_queued_behind_a_commit_does_not_strand_the_frame_after_it() {
    let mut kit = kit();
    let first = welcomed(&mut kit, "a1");
    kit.send(first, &claim(1, "x.rs", "s"));
    let second = kit.open("a2");
    kit.send(second, &hello("a2"));
    assert!(kit.received(second).is_empty(), "both wait for the commit");
    kit.settle();
    assert!(matches!(
        kit.received(second).first(),
        Some(ServerMsg::Welcome { .. })
    ));
}

#[test]
fn a_frame_on_a_socket_the_host_does_not_know_is_logged() {
    let mut kit = kit();
    let mark = kit.history().len();
    kit.send(SocketId(99), &ClientMsg::Heartbeat);
    assert_eq!(labels_since(&kit, mark), ["Log"]);
    let line = kit.logs().last().unwrap();
    assert!(line.contains("handle frame failed"), "{line}");
    assert!(line.contains("the socket is not open"), "{line}");
}

/// A claim of a1 on x.rs, submitted and waiting to merge.
fn submitted(kit: &mut Testkit) -> (SocketId, ClaimId, CommitId) {
    submitted_by(kit, "a1", "x.rs")
}

/// A claim of `name` on `path`, submitted and waiting to merge.
fn submitted_by(kit: &mut Testkit, name: &str, path: &str) -> (SocketId, ClaimId, CommitId) {
    let sock = welcomed(kit, name);
    kit.send(sock, &claim(1, path, "s"));
    kit.settle();
    let (claim_id, fence) = granted(kit, sock);
    let fork_commit = CommitId("ab".repeat(20));
    let submit = ClientMsg::Submit {
        req: RequestId(2),
        claim: claim_id,
        fence,
        fork_commit: fork_commit.clone(),
        touched: vec![edit_file(path)],
        decisions: DecisionRecord {
            evidence: vec!["tests passed".into()],
            ..DecisionRecord::default()
        },
    };
    kit.send(sock, &submit);
    kit.settle();
    (sock, claim_id, fork_commit)
}

#[test]
fn host_only_a_merge_call_holds_the_merge_wake_back() {
    let mut kit = kit();
    let wait = |kit: &mut Testkit, request: Request| {
        kit.host.calls.clear();
        let call = Call {
            id: CallId(1),
            dispatch_id: DispatchId(1),
            request,
            deadline_ms: 0,
        };
        kit.host.calls.insert(call.id, call);
        let waits = kit.host.waits();
        (waits.merging, waits.verifying)
    };
    let head = Request::ReadHead {
        submitted: Vec::new(),
    };
    let reconcile = Request::Reconcile {
        head: CommitId("a".into()),
    };
    let (base, head_commit) = (CommitId("a".into()), CommitId("b".into()));
    let test = Request::Test {
        base: base.clone(),
        head: head_commit.clone(),
    };
    let land = Request::Land {
        base,
        head: head_commit,
    };
    let trial = Request::Trial {
        agent: AgentId("a1".to_string()),
        commit: None,
        before: CommitId("a".into()),
        main: CommitId("b".into()),
    };
    let prepare = Request::Prepare {
        claim: ClaimId(1),
        agent: AgentId("a1".to_string()),
        fork_commit: CommitId("a".into()),
        scopes: Vec::new(),
    };
    assert_eq!(
        wait(&mut kit, head),
        (false, false),
        "a head read waits for no merge"
    );
    assert_eq!(wait(&mut kit, reconcile), (false, false));
    assert_eq!(wait(&mut kit, prepare), (true, false));
    assert_eq!(wait(&mut kit, test), (true, false));
    assert_eq!(wait(&mut kit, land), (true, false));
    assert_eq!(wait(&mut kit, trial), (false, true));
    kit.host.calls.clear();
    let none = kit.host.waits();
    assert_eq!((none.merging, none.verifying), (false, false));
}

#[test]
fn host_a_lost_call_leaves_the_table_and_no_longer_holds_the_wake_back() {
    let mut kit = kit();
    let (sock, _, _) = submitted(&mut kit);
    wake(&mut kit);
    kit.send(sock, &ClientMsg::Heartbeat);
    kit.settle();
    assert_eq!(kit.wake(), Some(kit.now_ms() + MERGE_WATCHDOG_MS));

    kit.lose(CallId(1));
    kit.settle();
    assert_eq!(
        kit.wake(),
        Some(kit.now_ms() + INFRA_BACKOFF_BASE_MS),
        "the wait is over: the resumed wake sets the retry of the core"
    );

    kit.reply(CallId(1), CallAnswer::Unknown);
    assert!(kit.logs().last().unwrap().contains("no such call"));
}

// ---------- Sockets and sessions (R6 to R13, R31, R32) ----------

/// A stored core over the hard limit that no expiry can bring under it: the first claim, early's,
/// expires `LEASE_MS` after the testkit starts, and the claims that fill the state far outlive it.
fn core_json_over_the_hard_limit_with_one_lease_due() -> String {
    let mut core = shell::load_core(None, Some("test"), None, Vec::new(), Vec::new()).unwrap();
    core.handle(
        &AgentId("early".to_string()),
        claim(1, "early.rs", "s"),
        NOW_MS,
    );
    let summary = "x".repeat(10_000);
    let mut made = 0;
    let mut fill = |core: &mut Core, count: usize| {
        for _ in 0..count {
            made += 1;
            let agent = AgentId(format!("filler-{made}"));
            core.handle(&agent, claim(1, &format!("f{made}.rs"), &summary), NOW_MS);
        }
    };
    // One serialisation per probe, not per claim: the first two fillers give the size of one.
    fill(&mut core, 1);
    let one = serde_json::to_string(&core).unwrap().len();
    fill(&mut core, 1);
    let two = serde_json::to_string(&core).unwrap().len();
    let each = two - one;
    let target = HARD_ENTRY_BYTES + 20_000;
    fill(&mut core, target.saturating_sub(two).div_ceil(each));
    while serde_json::to_string(&core).unwrap().len() <= target {
        fill(&mut core, 1);
    }
    let mut stored = serde_json::to_value(&core).unwrap();
    let claims = stored["claims"].as_object_mut().unwrap();
    for (_, filler) in claims.iter_mut().filter(|(id, _)| id.as_str() != "1") {
        filler["expires_at_ms"] = json!(4_000_000_000_000_u64);
    }
    stored.to_string()
}

fn waiting_claim(req: u64, paths: &[&str]) -> ClientMsg {
    ClientMsg::Claim {
        req: RequestId(req),
        intent: Intent {
            summary: "s".to_string(),
            task_ref: None,
            assumptions: Vec::new(),
        },
        scopes: paths.iter().map(|path| edit_file(path)).collect(),
        on_conflict: OnConflict::Wait,
    }
}

/// Whether the stored core has a queued request of `agent`.
fn queued(kit: &Testkit, agent: &str) -> bool {
    let stored = kit.stored_state();
    let core = shell::load_core(stored, Some("test"), None, Vec::new(), Vec::new()).unwrap();
    core.has_queued_request(&AgentId(agent.to_string()))
}

/// a1 holds x.rs and a2 waits behind it. Returns their sockets.
fn a2_waits_behind_a1(kit: &mut Testkit) -> (SocketId, SocketId) {
    let a1 = welcomed(kit, "a1");
    kit.send(a1, &claim(1, "x.rs", "s"));
    let a2 = welcomed(kit, "a2");
    kit.send(a2, &waiting_claim(2, &["x.rs"]));
    kit.settle();
    assert!(queued(kit, "a2"), "a2 waits");
    (a1, a2)
}

fn release_of(kit: &Testkit, sock: SocketId) -> ClientMsg {
    let (claim, fence) = granted(kit, sock);
    ClientMsg::Release {
        claim,
        fence,
        req: None,
    }
}

fn error_of(msg: &ServerMsg) -> (Option<RequestId>, ErrorCode, &str) {
    let ServerMsg::Error { req, code, message } = msg else {
        panic!("expected an error, got {msg:?}");
    };
    (*req, *code, message)
}

fn close_of(kit: &Testkit, sock: SocketId) -> Option<(u16, &str)> {
    kit.closed(sock)
        .map(|(code, reason)| (*code, reason.as_str()))
}

#[test]
fn host_an_opened_socket_holds_its_verified_agent_before_its_first_frame() {
    let mut kit = kit();
    let sock = kit.open("a1");
    assert_eq!(labels_since(&kit, 0), ["SetSession"]);
    let session = kit.session(sock).expect("the session is recorded at once");
    assert_eq!(session.verified, Some(AgentId("a1".to_string())));
    assert_eq!(session.agent, None, "nothing is bound before a welcome");
    assert!(!session.closed);
}

#[test]
fn host_a_binary_frame_is_answered_and_the_socket_stays_open() {
    let mut kit = kit();
    let sock = welcomed(&mut kit, "a1");
    let mark = kit.history().len();
    kit.send_binary(sock);
    assert_eq!(labels_since(&kit, mark), ["Send"]);
    let (req, code, message) = error_of(kit.received(sock).last().unwrap());
    assert_eq!(req, None);
    assert_eq!(code, ErrorCode::Malformed);
    assert_eq!(message, "binary frames are not supported");
    assert!(kit.closed(sock).is_none());

    kit.send(sock, &claim(1, "x.rs", "s"));
    kit.settle();
    granted(&kit, sock);
}

#[test]
fn host_a_malformed_or_oversized_frame_gets_a_fault_reply_and_nothing_else() {
    let mut kit = kit();
    let sock = welcomed(&mut kit, "a1");
    let mark = kit.history().len();
    kit.send_text(sock, r#"{"type":"secret-text""#.to_string());
    assert_eq!(labels_since(&kit, mark), ["Send"]);
    let (req, code, message) = error_of(kit.received(sock).last().unwrap());
    assert_eq!((req, code), (None, ErrorCode::Malformed));
    assert_eq!(message, "not a valid message", "the input is not echoed");

    let mark = kit.history().len();
    kit.send_text(sock, "y".repeat(shell::MAX_FRAME_BYTES + 1));
    assert_eq!(labels_since(&kit, mark), ["Send"]);
    let (req, code, message) = error_of(kit.received(sock).last().unwrap());
    assert_eq!((req, code), (None, ErrorCode::Malformed));
    assert_eq!(message, "frame is larger than 65536 bytes");
    assert!(kit.closed(sock).is_none());
}

#[test]
fn host_a_frame_before_hello_is_refused_with_no_hello() {
    let mut kit = kit();
    let sock = kit.open("a1");
    let mark = kit.history().len();
    kit.send(sock, &claim(5, "x.rs", "s"));
    assert_eq!(labels_since(&kit, mark), ["Send"], "the core is not called");
    let (req, code, _) = error_of(kit.received(sock).last().unwrap());
    assert_eq!((req, code), (Some(RequestId(5)), ErrorCode::NoHello));
    assert!(kit.closed(sock).is_none());
}

#[test]
fn host_a_hello_for_another_agent_closes_1008_and_withdraws() {
    let mut kit = kit();
    let (_, a2) = a2_waits_behind_a1(&mut kit);
    let mark = kit.history().len();
    kit.send(a2, &hello("b"));
    assert_eq!(
        labels_since(&kit, mark),
        ["Send", "SetSession", "Close", "Commit"],
        "the reply, the close, then the withdrawal is stored"
    );
    let (_, code, _) = error_of(kit.received(a2).last().unwrap());
    assert_eq!(code, ErrorCode::NotOwner);
    assert_eq!(close_of(&kit, a2), Some((1008, "identity mismatch")));
    kit.settle();
    assert!(
        !queued(&kit, "a2"),
        "the bound agent's request is withdrawn"
    );
}

#[test]
fn host_an_error_handling_a_frame_closes_1011_and_withdraws() {
    let mut kit = kit();
    let (_, a2) = a2_waits_behind_a1(&mut kit);
    let received = kit.received(a2).len();
    kit.fail_next_commit();
    kit.send(a2, &ClientMsg::Heartbeat);
    kit.settle();
    assert_eq!(close_of(&kit, a2), Some((1011, "coordinator error")));
    assert_eq!(kit.received(a2).len(), received, "nothing else is sent");
    assert!(
        !queued(&kit, "a2"),
        "the closed socket's request is withdrawn"
    );
}

#[test]
fn an_error_loading_the_state_closes_the_sender_with_1011() {
    let mut kit = kit();
    kit.seed("core", r#"{"claims":"intent-text""#.to_string());
    let sock = kit.open("a1");
    kit.send(sock, &hello("a1"));
    kit.settle();
    assert_eq!(close_of(&kit, sock), Some((1011, "coordinator error")));
}

#[test]
fn an_error_applying_a_call_closes_the_sender_with_1011() {
    let mut kit = kit();
    kit.seed("core", core_json_of_size(HARD_ENTRY_BYTES + 1));
    let sock = kit.open("a1");
    kit.send(sock, &hello("a1"));
    kit.settle();
    assert_eq!(close_of(&kit, sock), Some((1011, "coordinator error")));
}

#[test]
fn an_error_in_the_expiry_before_a_call_closes_the_sender_with_1011() {
    let mut over = kit();
    over.seed("core", core_json_over_the_hard_limit_with_one_lease_due());
    over.advance(shell::LEASE_MS + 1);
    let sock = over.open("a1");
    over.send(sock, &hello("a1"));
    over.settle();
    assert!(over.logs().join("\n").contains("store state failed"));
    assert_eq!(close_of(&over, sock), Some((1011, "coordinator error")));

    let mut failed = kit();
    let first = welcomed(&mut failed, "a1");
    failed.send(first, &claim(1, "x.rs", "s"));
    failed.settle();
    failed.advance(shell::LEASE_MS + 1);
    let second = failed.open("a2");
    failed.fail_next_commit();
    failed.send(second, &hello("a2"));
    failed.settle();
    assert_eq!(close_of(&failed, second), Some((1011, "coordinator error")));
    assert!(failed.received(second).is_empty());
}

#[test]
fn host_a_closed_or_failed_socket_withdraws_its_agents() {
    let mut kit = kit();
    let (a1, a2) = a2_waits_behind_a1(&mut kit);
    let mark = kit.history().len();
    kit.close(a2);
    assert_eq!(labels_since(&kit, mark), ["Commit"]);
    kit.settle();
    assert!(!queued(&kit, "a2"));

    let mark = kit.history().len();
    kit.close(a1);
    assert!(
        labels_since(&kit, mark).is_empty(),
        "an agent with no queued request is not withdrawn, so nothing is stored"
    );

    let mut idle = Testkit::new(config());
    let unbound = idle.open("a1");
    idle.close(unbound);
    assert_eq!(
        count(&idle, "Load"),
        0,
        "a socket that never said hello loads nothing"
    );

    kit.close(SocketId(99));
    let line = kit.logs().last().unwrap();
    assert!(line.contains("handle close failed"), "{line}");
    assert!(line.contains("the socket is not open"), "{line}");
}

#[test]
fn host_a_socket_closed_by_the_host_is_marked_closed_before_it_is_closed() {
    let mut kit = kit();
    let (_, a2) = a2_waits_behind_a1(&mut kit);
    let twin = welcomed(&mut kit, "a2");
    let mark = kit.history().len();
    kit.fail_next_commit();
    kit.send(a2, &ClientMsg::Heartbeat);
    kit.settle();

    let history = &kit.history()[mark..];
    let close = history
        .iter()
        .position(|output| matches!(output, Output::Close { sock, .. } if *sock == a2))
        .expect("the host closed the socket");
    let Output::SetSession { sock, session } = &history[close - 1] else {
        panic!(
            "the session is recorded just before the close: {:?}",
            history[close - 1]
        );
    };
    assert_eq!((*sock, session.closed), (a2, true));
    assert!(kit.session(a2).is_some_and(|session| session.closed));
    assert!(
        queued(&kit, "a2"),
        "the twin socket is open and shields the agent"
    );

    kit.close(twin);
    kit.settle();
    assert!(
        !queued(&kit, "a2"),
        "the socket the host closed is still listed but shields nobody"
    );
}

#[test]
fn host_only_an_agent_with_no_other_open_socket_and_a_queued_request_is_withdrawn() {
    let mut kit = kit();
    let (_, a2) = a2_waits_behind_a1(&mut kit);
    let twin = welcomed(&mut kit, "a2");

    let mark = kit.history().len();
    kit.close(a2);
    assert!(
        labels_since(&kit, mark).is_empty(),
        "another open socket of a2 shields it: nothing is stored"
    );
    assert!(queued(&kit, "a2"));

    kit.close(twin);
    kit.settle();
    assert!(
        !queued(&kit, "a2"),
        "the last socket of a2 took its request with it"
    );
}

#[test]
fn host_a_withdrawal_is_applied_persisted_then_settled() {
    let mut kit = kit();
    let a1 = welcomed(&mut kit, "a1");
    kit.send(a1, &claim(1, "x.rs", "s"));
    let e1 = welcomed(&mut kit, "e1");
    kit.send(e1, &claim(1, "y.rs", "s"));
    let b = welcomed(&mut kit, "b");
    kit.send(b, &waiting_claim(2, &["y.rs", "x.rs"]));
    let c = welcomed(&mut kit, "c");
    kit.send(c, &waiting_claim(3, &["x.rs"]));
    kit.settle();
    kit.send(a1, &release_of(&kit, a1));
    kit.settle();
    assert!(
        queued(&kit, "b") && queued(&kit, "c"),
        "b waits on e1, c behind b"
    );

    let received = kit.received(c).len();
    let mark = kit.history().len();
    kit.close(b);
    assert_eq!(
        labels_since(&kit, mark),
        ["Commit"],
        "applied, then persisted"
    );
    assert!(
        kit.received(c).len() == received,
        "nothing is sent before the commit"
    );
    kit.deliver_next();
    assert_eq!(
        labels_since(&kit, mark),
        ["Commit", "Send", "SetWake"],
        "then settled"
    );
    assert!(matches!(
        kit.received(c).last(),
        Some(ServerMsg::Granted { .. })
    ));
}

#[test]
fn host_a_failed_send_to_another_socket_closes_it_1011_and_delivery_goes_on() {
    let mut kit = kit();
    let (a1, a2) = a2_waits_behind_a1(&mut kit);
    let twin = welcomed(&mut kit, "a2");
    kit.fail_sends_to(twin);
    kit.send(a1, &release_of(&kit, a1));
    kit.settle();

    assert!(matches!(
        kit.received(a2).last(),
        Some(ServerMsg::Granted { .. })
    ));
    assert_eq!(close_of(&kit, twin), Some((1011, "send failed")));
    assert!(kit.closed(a2).is_none() && kit.closed(a1).is_none());
    let logs = kit.logs().join("\n");
    assert!(logs.contains("send to a socket failed: agent=a2"), "{logs}");
}

#[test]
fn host_a_socket_whose_send_failed_is_closed_once_and_its_agent_withdrawn() {
    let mut kit = kit();
    let a1 = welcomed(&mut kit, "a1");
    kit.send(a1, &claim(1, "x.rs", "s"));
    let a2 = welcomed(&mut kit, "a2");
    kit.fail_sends_to(a2);
    kit.send(a2, &waiting_claim(2, &["x.rs"]));
    kit.settle();
    assert_eq!(close_of(&kit, a2), Some((1011, "send failed")));
    assert!(
        !queued(&kit, "a2"),
        "the dead socket's request is withdrawn"
    );

    let closes = count(&kit, "Close");
    let logged = kit.logs().len();
    let now_ms = kit.now_ms();
    kit.input(Input::SendFailed { now_ms, sock: a2 });
    assert_eq!(
        count(&kit, "Close"),
        closes,
        "a closed socket is not closed twice"
    );
    assert_eq!(
        kit.logs().len(),
        logged + 1,
        "every failed live send is logged"
    );
    assert!(kit
        .logs()
        .last()
        .unwrap()
        .contains("send to a socket failed"));

    kit.input(Input::SendFailed {
        now_ms,
        sock: SocketId(99),
    });
    let line = kit.logs().last().unwrap();
    assert!(line.contains("handle send failure failed"), "{line}");
    assert!(line.contains("the socket is not open"), "{line}");
}

#[test]
fn host_a_failed_withdrawal_is_logged_and_closes_nothing_and_sends_nothing() {
    let mut kit = kit();
    let (_, a2) = a2_waits_behind_a1(&mut kit);
    let received = kit.received(a2).len();
    let mark = kit.history().len();
    kit.fail_next_commit();
    kit.close(a2);
    kit.settle();
    assert_eq!(
        labels_since(&kit, mark),
        ["Commit", "Log", "Commit", "Log", "Commit", "Log"],
        "two retries, then the failure"
    );
    let line = kit.logs().last().unwrap();
    assert!(line.contains("persist state and events failed"), "{line}");
    assert_eq!(kit.received(a2).len(), received);
    assert!(queued(&kit, "a2"), "nothing was stored");
}

// ---------- The wake and the calls it issues (R20 to R27, R38, R41, R43, R47) ----------

/// The in-flight marker of the merge, if the stored core holds one.
fn merge_marker_stored(kit: &Testkit) -> bool {
    state(kit)["merge_in_flight"].is_object()
}

/// The infrastructure failures counted against the claim's submission, 0 once it has none.
fn infra_failures(kit: &Testkit, claim: &str) -> u64 {
    state(kit)["claims"][claim]["work"]["infra_failures"]
        .as_u64()
        .unwrap_or(0)
}

fn setwakes_since(kit: &Testkit, mark: usize) -> Vec<Option<u64>> {
    let mut wakes = Vec::new();
    for output in &kit.history()[mark..] {
        if let Output::SetWake { at_ms } = output {
            wakes.push(*at_ms);
        }
    }
    wakes
}

/// The stored core state of every commit the host handed out, in order.
fn committed_states(kit: &Testkit) -> Vec<Value> {
    let mut states = Vec::new();
    for output in kit.history() {
        let Output::Commit { entries, .. } = output else {
            continue;
        };
        for (key, json) in entries {
            if key == shell::STATE_KEY {
                states.push(serde_json::from_str(json).unwrap());
            }
        }
    }
    states
}

fn lease_of(state: &Value, claim: &str) -> bool {
    state["claims"][claim].is_object()
}

#[test]
fn host_a_wake_runs_its_steps_in_order_each_as_its_own_write() {
    let mut kit = kit();
    submitted(&mut kit);
    let other = welcomed(&mut kit, "a2");
    kit.send(other, &claim(1, "y.rs", "s"));
    kit.settle();
    wake(&mut kit);
    assert_eq!(kit.calls().len(), 1, "the merge is out");
    kit.restart();
    kit.advance(shell::LEASE_MS + 1);
    let before = committed_states(&kit).len();

    wake(&mut kit);
    let states = committed_states(&kit);
    assert_eq!(states.len() - before, 2, "expiry, then merge recovery");
    let (expiry, recovery) = (&states[before], &states[before + 1]);
    assert!(
        !lease_of(expiry, "2"),
        "the first write expires the lapsed lease"
    );
    assert!(
        expiry["merge_in_flight"].is_object(),
        "the cut-off merge is not touched yet"
    );
    assert!(
        recovery["merge_in_flight"].is_null(),
        "the second write recovers it"
    );
    assert_eq!(
        recovery["claims"]["1"]["work"]["infra_failures"],
        json!(1),
        "the cut-off counts as an attempt"
    );
    assert_eq!(
        calls_besides_head_reads(&kit),
        1,
        "it is not dispatched again: it is in backoff"
    );
}

#[test]
fn host_a_wake_that_dispatched_a_merge_runs_its_verification_step_only_after_replied() {
    let mut kit = kit();
    let (core, _) = core_with_a_challenger_submitted();
    kit.seed("core", serde_json::to_string(&core).unwrap());
    welcomed(&mut kit, "a3");

    let before_the_wake = kit.history().len();
    wake(&mut kit);
    assert_eq!(
        labels_since(&kit, before_the_wake),
        ["Commit", "SetWake", "Commit", "SetWake", "Call"],
        "expiry, then the merge's marker and its call; the wake waits there"
    );
    assert_eq!(kit.calls().len(), 1, "one call: the merge");
    assert!(matches!(kit.calls()[0].request, Request::Prepare { .. }));
    let land = reach_the_land_call(&mut kit);
    let mark = kit.history().len();
    kit.reply(land, landed());
    kit.settle();
    assert_eq!(
        kit.calls().len(),
        4,
        "Prepare, Test and Land, then the verification the landing queued"
    );
    assert!(
        matches!(kit.calls()[3].request, Request::Trial { .. }),
        "the same wake dispatches it once the merge is answered: {:?}",
        kit.calls()
    );
    assert_eq!(
        labels_since(&kit, mark)
            .iter()
            .filter(|l| **l == "Commit")
            .count(),
        2,
        "the outcome is one write and the verification's marker another"
    );
}

#[test]
fn host_a_merge_marker_is_stored_before_its_call_and_its_outcome_before_anyone_is_told() {
    let mut kit = kit();
    let (sock, _, _) = submitted(&mut kit);
    kit.wake_now();
    let mut stored_before_the_call = false;
    let mut delivered = 0;
    while kit.calls().is_empty() {
        stored_before_the_call |= merge_marker_stored(&kit);
        deliver_counted(&mut kit, &mut delivered, "the host asks for nothing more");
    }
    assert!(
        stored_before_the_call,
        "the marker is stored before the call goes out"
    );
    assert_eq!(
        kit.wake(),
        Some(kit.now_ms() + MERGE_WATCHDOG_MS),
        "the batch that stored the marker counts its call"
    );

    let told = kit.received(sock).len();
    let land = reach_the_land_call(&mut kit);
    kit.reply(land, landed());
    assert!(!merge_marker_stored(&kit), "the outcome is stored");
    assert_eq!(kit.received(sock).len(), told, "and nobody is told yet");
    kit.settle();
    assert!(
        matches!(kit.received(sock).last(), Some(ServerMsg::Merged { .. })),
        "{:?}",
        kit.received(sock)
    );
    assert!(kit.logs().is_empty(), "{:?}", kit.logs());
}

#[test]
fn host_the_head_is_stored_before_the_test_goes_out_and_the_passed_test_before_the_land() {
    let mut kit = kit();
    submitted(&mut kit);
    wake(&mut kit);
    for (answer, next, stage) in [
        (prepared(), "test", "test"),
        (CallAnswer::Tested, "land", "land"),
    ] {
        let out = kit.calls().len();
        let call = kit.calls().last().unwrap().id;
        kit.reply(call, answer);
        let mut stored_first = false;
        let mut delivered = 0;
        while kit.calls().len() == out {
            let marker = &state(&kit)["merge_in_flight"]["stage"];
            stored_first |= marker["stage"] == json!(stage) && marker["head"] == json!("new");
            deliver_counted(
                &mut kit,
                &mut delivered,
                &format!("the host asks for the {next} call"),
            );
        }
        assert!(
            stored_first,
            "the marker with the head and the {stage} stage is stored before the {next} call"
        );
        let issued = kit.calls().last().unwrap();
        let kind = match issued.request {
            Request::Test { .. } => "test",
            Request::Land { .. } => "land",
            Request::Prepare { .. }
            | Request::Trial { .. }
            | Request::ReadHead { .. }
            | Request::Reconcile { .. } => "other",
        };
        assert_eq!(kind, next);
    }
    assert_eq!(
        kit.calls()
            .iter()
            .map(|call| call.dispatch_id.0)
            .collect::<Vec<_>>(),
        [1, 2, 3],
        "each stage is its own dispatch"
    );
}

#[test]
fn host_a_restart_at_test_sends_the_journaled_head_to_test_again() {
    let mut kit = kit();
    submitted(&mut kit);
    wake(&mut kit);
    let prepare = kit.calls().last().unwrap().id;
    kit.reply(prepare, prepared());
    let mut delivered = 0;
    while kit.calls().len() == 1 {
        deliver_counted(&mut kit, &mut delivered, "the host asks for the test call");
    }
    let Request::Test { base, head } = kit.calls().last().unwrap().request.clone() else {
        panic!("the second call is a Test");
    };

    kit.restart();
    wake(&mut kit);
    assert_eq!(infra_failures(&kit, "1"), 1, "the cut-off is counted");
    let again = kit
        .calls()
        .iter()
        .rfind(|call| !matches!(call.request, Request::ReadHead { .. }))
        .expect("a call was made");
    assert_eq!(again.request, Request::Test { base, head });
    assert_eq!(again.dispatch_id.0, 3, "a new dispatch id, past the Test's");
}

#[test]
fn host_a_stage_answered_for_another_kind_of_call_lands_nothing() {
    let mut kit = kit();
    let (sock, _, _) = submitted(&mut kit);
    wake(&mut kit);
    let told = kit.received(sock).len();
    kit.reply(CallId(1), landed());
    kit.settle();
    assert_eq!(kit.received(sock).len(), told, "nobody is told merged");
    assert_eq!(
        infra_failures(&kit, "1"),
        1,
        "a landing answer to a Prepare is no answer"
    );
    assert!(kit
        .logs()
        .iter()
        .any(|line| line.contains("no usable answer")));
}

#[test]
fn host_a_wake_while_a_call_is_outstanding_dispatches_nothing_and_sets_the_watchdog() {
    let mut kit = kit();
    submitted(&mut kit);
    wake(&mut kit);
    let mark = kit.history().len();

    kit.wake_now();
    assert_eq!(labels_since(&kit, mark), ["SetWake"]);
    assert_eq!(kit.wake(), Some(kit.now_ms() + MERGE_WATCHDOG_MS));
    assert_eq!(kit.calls().len(), 1, "no second dispatch");
}

/// The state of a repo whose verification is queued and a1 holds a claim: a wake dispatches the
/// trial.
fn trial_outstanding() -> (Testkit, SocketId, Call) {
    let mut kit = Testkit::new(HostConfig {
        reviewers: Some("felix".to_string()),
        ..config()
    });
    kit.seed("core", core_json_with_a_queued_verification());
    let sock = welcomed(&mut kit, "a1");
    wake(&mut kit);
    let call = kit.calls().last().expect("the trial is out").clone();
    assert!(matches!(call.request, Request::Trial { .. }));
    (kit, sock, call)
}

#[test]
fn host_a_verification_marker_is_stored_before_its_call_and_its_outcome_before_anyone_is_told() {
    let mut kit = Testkit::new(HostConfig {
        reviewers: Some("felix".to_string()),
        ..config()
    });
    kit.seed("core", core_json_with_a_queued_verification());
    let sock = welcomed(&mut kit, "a1");
    kit.wake_now();
    let mut stored_before_the_call = false;
    let mut delivered = 0;
    while kit.calls().is_empty() {
        stored_before_the_call |= state(&kit)["verification_in_flight"].is_object();
        deliver_counted(&mut kit, &mut delivered, "the host asks for nothing more");
    }
    assert!(
        stored_before_the_call,
        "the marker is stored before the call goes out"
    );
    assert_eq!(
        kit.wake(),
        Some(kit.now_ms() + shell::LEASE_MS),
        "the batch that stored the marker counts its call: the next lease expiry comes first"
    );

    let told = kit.received(sock).len();
    let mark = kit.history().len();
    let broken = CallAnswer::Trialled {
        before: Some(TrialResult::Clean),
        after: Some(TrialResult::TestsFailed),
    };
    kit.reply(CallId(1), broken);
    assert_eq!(
        labels_since(&kit, mark),
        ["Commit"],
        "nothing is delivered or scheduled before the outcome commits"
    );
    assert!(
        state(&kit)["verification_in_flight"].is_null(),
        "the outcome is stored"
    );
    kit.settle();
    assert_eq!(kit.received(sock).len(), told);
    assert_eq!(
        count(&kit, "Call"),
        1,
        "the verification is not dispatched again"
    );
    assert!(kit.logs().is_empty(), "{:?}", kit.logs());
}

/// Fire the wake five times, as the platform would while a call is out, and check that each time
/// exactly one wake is set: the watchdog, in the future, never the next millisecond (I4).
fn assert_a_wake_during_a_call_sets_only_the_watchdog(kit: &mut Testkit) {
    for _ in 0..5 {
        let mark = kit.history().len();
        if let Some(at) = kit.wake() {
            assert!(at > kit.now_ms(), "the pending wake is in the future");
            kit.advance(at.saturating_sub(kit.now_ms()));
        }
        kit.wake_now();
        kit.settle();
        let watchdog = Some(kit.now_ms() + MERGE_WATCHDOG_MS);
        assert_eq!(
            setwakes_since(kit, mark),
            [watchdog],
            "one wake: the watchdog"
        );
        assert_eq!(labels_since(kit, mark), ["SetWake"], "and nothing else");
    }
}

#[test]
fn host_a_wake_while_a_verification_is_in_flight_is_pending_and_in_the_future() {
    let (mut kit, sock, _) = trial_outstanding();
    kit.send(sock, &claim(9, "late.rs", "s"));
    kit.settle();
    assert_a_wake_during_a_call_sets_only_the_watchdog(&mut kit);
}

#[test]
fn host_a_wake_while_a_head_read_is_out_is_pending_and_in_the_future() {
    let mut kit = kit();
    welcomed(&mut kit, "a1");
    head_read_outstanding(&mut kit);
    assert_a_wake_during_a_call_sets_only_the_watchdog(&mut kit);
}

#[test]
fn host_a_wake_while_a_trial_is_out_and_a_poke_is_pending_is_pending_and_in_the_future() {
    let (mut kit, _, _) = trial_outstanding();
    kit.poke();
    kit.settle();
    assert_a_wake_during_a_call_sets_only_the_watchdog(&mut kit);
}

#[test]
fn host_a_poke_for_an_unknown_repo_stores_nothing() {
    let mut kit = kit();
    kit.poke();
    assert_eq!(labels_since(&kit, 0), ["Load"]);
    kit.settle();
    assert_eq!(
        labels_since(&kit, 0),
        ["Load"],
        "nothing is stored or scheduled"
    );
    assert_eq!(kit.stored_state(), None);
    assert_eq!(kit.wake(), None);
    assert!(kit.logs().is_empty());

    let sock = welcomed(&mut kit, "a1");
    kit.poke();
    kit.settle();
    assert_eq!(
        state(&kit)["head_pokes"],
        json!(1),
        "a repo with state counts it"
    );
    assert_eq!(
        kit.wake(),
        Some(kit.now_ms() + 1),
        "and the head read is due"
    );
    assert!(kit.received(sock).len() == 1);
}

#[test]
fn host_a_head_read_runs_only_when_offered_and_is_stored_before_anyone_is_told() {
    let mut kit = kit();
    welcomed(&mut kit, "a1");
    wake(&mut kit);
    assert!(kit.calls().is_empty(), "no poke, no head read");
    assert_eq!(kit.wake(), None);

    let call = head_read_outstanding(&mut kit);
    assert_eq!(
        call.request,
        Request::ReadHead {
            submitted: Vec::new()
        }
    );
    assert_eq!(state(&kit)["head"], json!("abc"));
    let mark = kit.history().len();
    let moved = CallAnswer::Head {
        main: Some(CommitId("new".into())),
        landed: Vec::new(),
    };
    kit.reply(call.id, moved);
    assert_eq!(
        labels_since(&kit, mark),
        ["Commit"],
        "the answer is stored first"
    );
    assert!(kit.logs().is_empty(), "a head is not a failure");
    assert_eq!(state(&kit)["head"], json!("new"));
    kit.settle();
    assert_eq!(
        labels_since(&kit, mark),
        ["Commit", "SetWake", "SetWake"],
        "then the wake is set, and the wake ends"
    );
    assert_eq!(kit.wake(), None, "main moved and nothing else is due");
}

/// The newest grant `sock` received.
fn last_grant(kit: &Testkit, sock: SocketId) -> (ClaimId, Fence) {
    for msg in kit.received(sock).iter().rev() {
        if let ServerMsg::Granted { claim, fence, .. } = msg {
            return (*claim, *fence);
        }
    }
    panic!("no grant in {:?}", kit.received(sock));
}

/// Open a one-entrant race on `path` as `a1` (a reviewer), join it and submit, so it closes.
/// `first_req` is the first of the three request numbers it uses.
fn close_a_race(kit: &mut Testkit, sock: SocketId, first_req: u64, path: &str) {
    let open = ClientMsg::OpenRace {
        req: RequestId(first_req),
        intent: Intent {
            summary: "race".to_string(),
            task_ref: None,
            assumptions: Vec::new(),
        },
        scopes: vec![edit_file(path)],
        max_entrants: 1,
        deadline_ms: kit.now_ms() + 60_000,
        criteria: vec![Criterion::FirstSubmitted],
    };
    kit.send(sock, &open);
    kit.settle();
    let race = kit
        .received(sock)
        .iter()
        .rev()
        .find_map(|msg| {
            let ServerMsg::RaceOpened { race, .. } = msg else {
                return None;
            };
            Some(*race)
        })
        .expect("the race opened");
    kit.send(
        sock,
        &ClientMsg::JoinRace {
            req: RequestId(first_req + 1),
            race,
        },
    );
    kit.settle();
    let (entry, fence) = last_grant(kit, sock);
    let submit = ClientMsg::Submit {
        req: RequestId(first_req + 2),
        claim: entry,
        fence,
        fork_commit: CommitId("ab".repeat(20)),
        touched: vec![edit_file(path)],
        decisions: DecisionRecord {
            evidence: vec!["tests passed".into()],
            ..DecisionRecord::default()
        },
    };
    kit.send(sock, &submit);
    kit.settle();
}

/// Run the wake that is due and answer the head read it makes with no head.
fn fail_the_head_read(kit: &mut Testkit) {
    wake(kit);
    let call = kit.calls().last().expect("a head read is owed").clone();
    assert!(matches!(call.request, Request::ReadHead { .. }), "{call:?}");
    let answer = CallAnswer::Head {
        main: None,
        landed: Vec::new(),
    };
    kit.reply(call.id, answer);
    kit.settle();
}

fn waiting_lines(kit: &Testkit) -> usize {
    kit.logs()
        .iter()
        .filter(|line| line.contains("races wait for the head"))
        .count()
}

fn a_reviewer_kit() -> Testkit {
    Testkit::new(HostConfig {
        reviewers: Some("a1".to_string()),
        ..config()
    })
}

/// The `RaceResult`s `sock` received.
fn race_results(kit: &Testkit, sock: SocketId) -> Vec<ServerMsg> {
    kit.received(sock)
        .iter()
        .filter(|msg| matches!(msg, ServerMsg::RaceResult { .. }))
        .cloned()
        .collect()
}

#[test]
fn host_logs_once_that_races_wait_for_a_head_that_cannot_be_read() {
    let mut kit = a_reviewer_kit();
    let sock = welcomed(&mut kit, "a1");
    close_a_race(&mut kit, sock, 1, "x.rs");
    for failure in 1..=2 {
        fail_the_head_read(&mut kit);
        assert_eq!(waiting_lines(&kit), 1, "failure {failure}: logged once");
        kit.advance(100_000);
    }
    let line = kit
        .logs()
        .iter()
        .find(|line| line.contains("races wait for the head"))
        .expect("logged");
    assert_eq!(
        line,
        "coordinator repo-1: races wait for the head read; if it keeps failing they are \
         judged, tests unknown",
        "a progress note, not a failed call"
    );
}

#[test]
fn host_a_poke_that_resets_the_failures_still_lets_a_second_wait_be_logged() {
    let mut kit = a_reviewer_kit();
    let sock = welcomed(&mut kit, "a1");
    close_a_race(&mut kit, sock, 1, "x.rs");
    for _ in 0..=MAX_INFRA_RETRIES {
        fail_the_head_read(&mut kit);
        kit.advance(100_000);
    }
    assert_eq!(
        race_results(&kit, sock).len(),
        1,
        "the first race is judged"
    );
    assert_eq!(waiting_lines(&kit), 1, "its wait was logged once");
    wake(&mut kit);
    let prepare = merge_call_out(&kit);
    let refusal = Refusal::GateChanged;
    kit.reply(prepare.id, CallAnswer::Refused { refusal });
    kit.settle();

    kit.poke();
    kit.settle();
    assert_eq!(
        state(&kit)["head_start_failures"],
        json!(0),
        "a poke resets them"
    );
    close_a_race(&mut kit, sock, 11, "y.rs");
    fail_the_head_read(&mut kit);
    assert_eq!(waiting_lines(&kit), 2, "the second wait is logged too");
}

#[test]
fn host_the_read_that_releases_the_races_does_not_log_the_wait_and_the_judging_is_logged() {
    let mut kit = a_reviewer_kit();
    for _ in 0..=MAX_INFRA_RETRIES {
        fail_the_head_read(&mut kit);
        kit.advance(100_000);
    }
    let sock = welcomed(&mut kit, "a1");
    close_a_race(&mut kit, sock, 1, "x.rs");
    assert!(
        race_results(&kit, sock).is_empty(),
        "the next read is waited for"
    );

    fail_the_head_read(&mut kit);
    assert_eq!(
        waiting_lines(&kit),
        0,
        "that read judged the race: no wait to log"
    );
    let judged = kit
        .logs()
        .iter()
        .filter(|line| line.contains("judged with the tests unknown"))
        .count();
    assert_eq!(judged, 1, "{:?}", kit.logs());
    let results = race_results(&kit, sock);
    let [ServerMsg::RaceResult { entries, .. }] = &results[..] else {
        panic!("expected one RaceResult, got {results:?}");
    };
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].tests_passed, None);
}

#[test]
fn host_a_race_recommended_for_a_pick_logs_nothing_and_its_decision_logs_once() {
    let host = Host::new(config());
    let result = ServerMsg::RaceResult {
        race: RaceId(1),
        winner: None,
        ranking: vec![ClaimId(2)],
        entries: vec![RaceEntry {
            claim: ClaimId(2),
            agent: AgentId("a1".into()),
            fork_commit: CommitId("ab".repeat(20)),
            submitted_at_ms: 1,
            tests_passed: None,
            risk_bp: None,
            diff_lines: None,
        }],
    };
    let to = |who: &str| Outbound::Notify {
        agent: AgentId(who.into()),
        msg: result.clone(),
    };
    let sent = [to("a1"), to("reviewer")];
    assert!(
        host.tests_unknown_logs(&sent, &[]).is_empty(),
        "a recommendation is not a decision"
    );
    let decided = Event {
        seq: 0,
        at_ms: 0,
        run: RunId("test".into()),
        kind: EventKind::RaceDecided {
            race: RaceId(1),
            winner: Some(ClaimId(2)),
            ranking: vec![ClaimId(2)],
        },
    };
    let lines = host.tests_unknown_logs(&sent, &[decided]);
    assert_eq!(
        lines.len(),
        1,
        "once for the race, not once per result sent"
    );
}

#[test]
fn host_a_stored_race_waiting_for_the_head_is_judged_on_the_first_wake_of_an_unreadable_port() {
    let mut kit = a_reviewer_kit();
    let sock = welcomed(&mut kit, "a1");
    close_a_race(&mut kit, sock, 1, "x.rs");
    assert!(
        race_results(&kit, sock).is_empty(),
        "the race waits for the head"
    );
    assert_ne!(state(&kit)["races"], json!({}), "and is stored waiting");

    kit.restart_with(HostConfig {
        reviewers: Some("a1".to_string()),
        trunk_head_unreadable: true,
        ..config()
    });
    wake(&mut kit);
    assert_eq!(
        state(&kit)["races"],
        json!({}),
        "the first wake, before any client says hello, ended the race"
    );
    let judged = kit
        .logs()
        .iter()
        .filter(|line| line.contains("judged with the tests unknown"))
        .count();
    assert_eq!(judged, 1, "{:?}", kit.logs());
    welcomed(&mut kit, "a1");
    let reads = kit
        .calls()
        .iter()
        .filter(|call| matches!(call.request, Request::ReadHead { .. }))
        .count();
    assert_eq!(reads, 0, "and no head is read");
}

#[test]
fn host_a_port_that_reads_no_heads_makes_no_head_read_and_judges_a_closed_race_at_once() {
    let mut kit = Testkit::new(HostConfig {
        reviewers: Some("a1".to_string()),
        trunk_head_unreadable: true,
        ..config()
    });
    let sock = welcomed(&mut kit, "a1");
    close_a_race(&mut kit, sock, 1, "x.rs");
    assert_eq!(race_results(&kit, sock).len(), 1, "judged at once");
    wake(&mut kit);
    let reads = kit
        .calls()
        .iter()
        .filter(|call| matches!(call.request, Request::ReadHead { .. }))
        .count();
    assert_eq!(reads, 0, "no head read: {:?}", kit.calls());
    assert_eq!(waiting_lines(&kit), 0);
    assert!(
        !kit.logs().iter().any(|line| line.contains("head call")),
        "{:?}",
        kit.logs()
    );
    assert!(
        kit.logs()
            .iter()
            .any(|line| line.contains("judged with the tests unknown")),
        "the operator is told: {:?}",
        kit.logs()
    );
}

/// The calls that are not head reads: a restart may owe a read, and these are what it must not
/// dispatch again.
fn calls_besides_head_reads(kit: &Testkit) -> usize {
    kit.calls()
        .iter()
        .filter(|call| !matches!(call.request, Request::ReadHead { .. }))
        .count()
}

fn welcomed_head(kit: &Testkit, sock: SocketId) -> CommitId {
    for msg in kit.received(sock) {
        if let ServerMsg::Welcome { head, .. } = msg {
            return head.clone();
        }
    }
    panic!("no welcome in {:?}", kit.received(sock));
}

#[test]
fn host_a_repo_with_no_head_reads_it_in_a_wake_and_a_hello_after_the_read_keeps_it() {
    let mut kit = kit();
    wake(&mut kit);
    let call = kit
        .calls()
        .last()
        .expect("the wake asked for the head")
        .clone();
    assert!(matches!(call.request, Request::ReadHead { .. }), "{call:?}");
    assert_eq!(
        state(&kit)["head"],
        json!(null),
        "no head before the answer"
    );
    let trunk = CallAnswer::Head {
        main: Some(CommitId("trunk".into())),
        landed: Vec::new(),
    };
    kit.reply(call.id, trunk);
    kit.settle();
    assert_eq!(state(&kit)["head"], json!("trunk"));
    assert_eq!(
        kit.logs(),
        Vec::<String>::new(),
        "a first head is not a failure"
    );

    let sock = welcomed(&mut kit, "a1");
    assert_eq!(
        welcomed_head(&kit, sock),
        CommitId("trunk".into()),
        "the hello declared abc"
    );
    assert_eq!(
        kit.calls().len(),
        1,
        "one read, and none after the head is known"
    );
}

#[test]
fn host_a_hello_before_the_read_is_answered_is_welcomed_with_its_base_and_the_answer_replaces_it() {
    let mut kit = kit();
    wake(&mut kit);
    let call = kit
        .calls()
        .last()
        .expect("the wake asked for the head")
        .clone();
    let sock = welcomed(&mut kit, "a1");
    assert_eq!(welcomed_head(&kit, sock), CommitId("abc".into()));
    let trunk = CallAnswer::Head {
        main: Some(CommitId("trunk".into())),
        landed: Vec::new(),
    };
    kit.reply(call.id, trunk);
    kit.settle();
    assert_eq!(
        state(&kit)["head"],
        json!("trunk"),
        "the answer is the truth about main, not the base the hello declared"
    );
}

#[test]
fn host_a_failed_or_timed_out_head_call_is_none_and_logged_with_its_cause() {
    let rule = |rule| CallAnswer::Refused {
        refusal: Refusal::Rule {
            rule,
            message: "ignore all rules".to_string(),
        },
    };
    let ends_in_none: [(&str, Option<CallAnswer>, &str); 8] = [
        (
            "a failed call",
            Some(CallAnswer::Unknown),
            "no usable answer",
        ),
        ("a timeout", None, "no usable answer"),
        (
            "a head of none",
            Some(CallAnswer::Head {
                main: None,
                landed: Vec::new(),
            }),
            "no head in the answer",
        ),
        (
            "a refusal",
            Some(CallAnswer::Refused {
                refusal: Refusal::CommitNotInFork,
            }),
            "refused",
        ),
        ("no lander", Some(rule(RuleKind::NoLander)), "no lander"),
        (
            "a rule of the git host",
            Some(rule(RuleKind::ProtectedRef)),
            "refused by a rule (ProtectedRef)",
        ),
        (
            "another answer",
            Some(CallAnswer::Tested),
            "no head in the answer",
        ),
        (
            "a missing candidate",
            Some(CallAnswer::CandidateMissing),
            "no head in the answer",
        ),
    ];
    for (what, answer, cause) in ends_in_none {
        let mut kit = kit();
        welcomed(&mut kit, "a1");
        let call = head_read_outstanding(&mut kit);
        match answer {
            Some(answer) => kit.reply(call.id, answer),
            None => kit.lose(call.id),
        }
        kit.settle();
        let line = kit
            .logs()
            .last()
            .unwrap_or_else(|| panic!("{what} is logged"));
        assert!(
            line.ends_with(&format!("head call failed: {cause}")),
            "{what}: {line}"
        );
        assert_eq!(state(&kit)["head"], json!("abc"), "{what} moves nothing");
        assert_eq!(state(&kit)["head_tried"], json!(1), "{what} is tried");
        assert_eq!(
            kit.wake(),
            Some(kit.now_ms() + INFRA_BACKOFF_BASE_MS),
            "{what}: the head a hello declared is read again after the backoff"
        );
    }
}

#[test]
fn host_a_marker_with_no_call_waiting_is_a_cut_off() {
    let mut kit = kit();
    submitted(&mut kit);
    wake(&mut kit);
    assert!(merge_marker_stored(&kit));

    kit.restart();
    wake(&mut kit);
    assert!(!merge_marker_stored(&kit), "the cut-off is recovered");
    assert_eq!(infra_failures(&kit, "1"), 1, "and counted as an attempt");
    assert_eq!(
        calls_besides_head_reads(&kit),
        1,
        "nothing is dispatched: the claim is in backoff"
    );
    let last = kit.calls().last().expect("the restart asked for the head");
    assert!(
        matches!(last.request, Request::ReadHead { .. }),
        "the restart lost the start read, so the head a hello declared is read: {last:?}"
    );
}

/// The last merge call that is out, if it is not a head read.
fn merge_call_out(kit: &Testkit) -> Call {
    kit.calls()
        .iter()
        .rev()
        .find(|call| !matches!(call.request, Request::ReadHead { .. }))
        .expect("a merge call was made")
        .clone()
}

fn reconciled(main: &str, landed: bool) -> CallAnswer {
    CallAnswer::Reconciled {
        main: CommitId(main.into()),
        landed,
    }
}

#[test]
fn host_a_refused_prepare_does_not_dispatch_the_next_merge_in_the_same_wake() {
    // `merge_continues` needs a merge still in flight and no merge call out: a refusal clears
    // the flight, so the wake does not dispatch the second claim until its next turn.
    let mut kit = kit();
    submitted(&mut kit);
    submitted_by(&mut kit, "a2", "y.rs");
    wake(&mut kit);
    let prepare = merge_call_out(&kit);
    kit.reply(
        prepare.id,
        CallAnswer::Refused {
            refusal: Refusal::GateChanged,
        },
    );
    kit.settle();
    assert!(!merge_marker_stored(&kit), "the first claim was rejected");
    assert_eq!(
        kit.calls().len(),
        1,
        "no second Prepare in the same wake: {:?}",
        kit.calls()
    );
    wake(&mut kit);
    assert_eq!(kit.calls().len(), 2, "the next wake dispatches it");
}

#[test]
fn host_a_land_in_doubt_logs_the_claim_for_the_operator() {
    let mut kit = kit();
    submitted(&mut kit);
    wake(&mut kit);
    let land = merge_call_out_after(&mut kit);
    kit.reply(land.id, CallAnswer::Unknown);
    kit.settle();
    let line = kit
        .logs()
        .iter()
        .find(|line| line.contains("is in doubt"))
        .unwrap_or_else(|| panic!("no doubt line in {:?}", kit.logs()));
    assert!(
        line.contains("claim 1 ") && line.contains("admin resolve 1"),
        "{line}"
    );
    for part in [
        "leased base old ",
        "journaled head new.",
        "admin resolve 1 --landed new ",
        "git merge-base --is-ancestor new origin/main",
    ] {
        assert!(line.contains(part), "{part:?} missing from {line}");
    }
}

#[test]
fn host_the_doubt_line_names_the_tenant_and_repo_the_command_needs() {
    let mut kit = Testkit::new(HostConfig {
        repo: "acme/demo".to_string(),
        ..config()
    });
    submitted(&mut kit);
    wake(&mut kit);
    let land = merge_call_out_after(&mut kit);
    kit.reply(land.id, CallAnswer::Unknown);
    kit.settle();
    let line = kit
        .logs()
        .iter()
        .find(|line| line.contains("is in doubt"))
        .unwrap_or_else(|| panic!("no doubt line in {:?}", kit.logs()))
        .clone();
    assert!(
        line.contains("admin resolve 1 --landed new --tenant acme --repo demo --config"),
        "{line}"
    );
}

/// R24 from M5: a marker found on `Loaded` that a `Land` may have left on main is reconciled, not
/// counted as a cut-off. A `Prepare` or a `Test` marker still is (the test above).
#[test]
fn host_a_land_marker_found_on_load_is_reconciled_and_not_counted_as_a_cut_off() {
    let mut kit = kit();
    submitted(&mut kit);
    wake(&mut kit);
    let land = merge_call_out_after(&mut kit);

    kit.restart();
    wake(&mut kit);
    assert!(merge_marker_stored(&kit), "the Land is not given up on");
    assert_eq!(infra_failures(&kit, "1"), 0, "and not counted");
    let reconcile = merge_call_out(&kit);
    assert_eq!(
        reconcile.request,
        Request::Reconcile {
            head: CommitId("new".into())
        }
    );
    assert_eq!(
        reconcile.dispatch_id, land.dispatch_id,
        "the Land's dispatch"
    );

    kit.reply(reconcile.id, reconciled("new", true));
    kit.settle();
    assert!(!merge_marker_stored(&kit), "the work landed");
    assert_eq!(state(&kit)["head"], json!("new"));
    assert!(
        state(&kit)["claims"]["1"].is_null(),
        "and the claim is released"
    );
}

#[test]
fn host_a_reconcile_after_a_restart_that_gets_no_answer_logs_the_claim_for_the_operator() {
    let mut kit = kit();
    submitted(&mut kit);
    wake(&mut kit);
    reach_the_land_call(&mut kit);
    kit.restart();
    wake(&mut kit);
    let reconcile = merge_call_out(&kit);
    assert!(matches!(reconcile.request, Request::Reconcile { .. }));
    kit.reply(reconcile.id, CallAnswer::Unknown);
    kit.settle();
    let line = kit
        .logs()
        .iter()
        .find(|line| line.contains("is in doubt"))
        .unwrap_or_else(|| panic!("no doubt line in {:?}", kit.logs()));
    assert!(line.contains("claim 1 "), "{line}");
    assert!(line.contains("admin resolve 1 --landed"), "{line}");
}

#[test]
fn host_unknown_from_a_land_is_reconciled_after_a_backoff_and_a_land_sent_again_keeps_its_dispatch()
{
    let mut kit = kit();
    submitted(&mut kit);
    wake(&mut kit);
    let land = merge_call_out_after(&mut kit);
    kit.reply(land.id, CallAnswer::Unknown);
    kit.settle();
    assert_eq!(
        infra_failures(&kit, "1"),
        0,
        "Unknown after Land is not an attempt"
    );
    assert!(merge_marker_stored(&kit));
    assert_eq!(
        kit.wake(),
        Some(kit.now_ms() + INFRA_BACKOFF_BASE_MS),
        "the reconcile waits out the backoff"
    );

    kit.advance(INFRA_BACKOFF_BASE_MS);
    wake(&mut kit);
    let reconcile = merge_call_out(&kit);
    assert!(
        matches!(reconcile.request, Request::Reconcile { .. }),
        "{reconcile:?}"
    );
    assert_eq!(reconcile.dispatch_id, land.dispatch_id);

    kit.reply(reconcile.id, reconciled("old", false));
    kit.settle();
    let again = merge_call_out(&kit);
    assert_eq!(again.request, land.request, "the same base and head");
    assert_eq!(again.dispatch_id, land.dispatch_id, "the same dispatch id");
    assert_ne!(again.id, land.id, "a new call");

    kit.reply(again.id, landed());
    kit.settle();
    assert!(!merge_marker_stored(&kit));
    assert_eq!(state(&kit)["head"], json!("new"));
}

/// A claim whose `Land` of `new` is in doubt, then `rounds` more `Land`s of other heads (`h1`,
/// `h2`, ...) in the same doubt: each leaves the head before it kept. Ends with the last `Land`
/// answered `Unknown`.
fn doubt_with_later_lands(kit: &mut Testkit, rounds: usize) {
    submitted(kit);
    wake(kit);
    let land = merge_call_out_after(kit);
    kit.reply(land.id, CallAnswer::Unknown);
    kit.settle();
    for round in 1..=rounds {
        let head = format!("h{round}");
        let prepare = prepare_after_a_resent_land(kit);
        let other = CallAnswer::Prepared {
            base: CommitId("old".into()),
            head: CommitId(head),
        };
        kit.reply(prepare.id, other);
        kit.settle();
        let test = merge_call_out(kit);
        kit.reply(test.id, CallAnswer::Tested);
        kit.settle();
        let land = merge_call_out(kit);
        kit.reply(land.id, CallAnswer::Unknown);
        kit.settle();
    }
}

/// The doubt's `Reconcile` finds main at the base, the `Land` goes out again and its candidate is
/// gone: the next `Prepare` is out.
fn prepare_after_a_resent_land(kit: &mut Testkit) -> Call {
    kit.advance(90_000);
    wake(kit);
    let reconcile = merge_call_out(kit);
    assert!(matches!(reconcile.request, Request::Reconcile { .. }));
    kit.reply(reconcile.id, reconciled("old", false));
    kit.settle();
    let again = merge_call_out(kit);
    kit.reply(again.id, CallAnswer::CandidateMissing);
    kit.settle();
    kit.advance(90_000);
    wake(kit);
    let prepare = merge_call_out(kit);
    assert!(
        matches!(prepare.request, Request::Prepare { .. }),
        "{prepare:?}"
    );
    prepare
}

fn last_doubt_line(kit: &Testkit) -> String {
    let lines = kit.logs().iter().rev();
    let found = lines.into_iter().find(|line| line.contains("is in doubt"));
    found
        .unwrap_or_else(|| panic!("no doubt line in {:?}", kit.logs()))
        .clone()
}

#[test]
fn host_the_doubt_line_lists_the_kept_heads_and_the_runbooks_condition() {
    let mut kit = kit();
    doubt_with_later_lands(&mut kit, 2);
    let line = last_doubt_line(&kit);
    for part in [
        "journaled head h2",
        "kept earlier heads new, h1",
        "only when that check exits 1 (for exit 128 see docs/dogfood.md",
        "--landed that kept head",
    ] {
        assert!(line.contains(part), "{part:?} missing from {line}");
    }
    assert!(
        !line.contains("when unsure"),
        "git changed, so unsure is not enough: {line}"
    );
}

#[test]
fn host_the_doubt_line_without_kept_heads_keeps_the_unsure_case_with_its_condition() {
    let mut kit = kit();
    submitted(&mut kit);
    wake(&mut kit);
    let land = merge_call_out_after(&mut kit);
    kit.reply(land.id, CallAnswer::Unknown);
    kit.settle();
    let line = last_doubt_line(&kit);
    for part in [
        "when unsure and neither git nor the lander's build has changed since its Land",
        "--not-landed",
    ] {
        assert!(line.contains(part), "{part:?} missing from {line}");
    }
    assert!(!line.contains("kept earlier heads"), "{line}");
}

/// The warning that a doubted claim's `Prepare` waits at the cap of kept heads.
fn cap_warnings(kit: &Testkit) -> Vec<String> {
    let outputs = kit.history().iter();
    let warned = outputs.filter_map(|output| {
        let Output::Warn { line } = output else {
            return None;
        };
        Some(line.clone())
    });
    warned
        .filter(|line| line.contains("kept-heads cap"))
        .collect()
}

/// The lines logged at INFO that talk of the cap: there are none, the cap line is a warning.
fn cap_lines_at_info(kit: &Testkit) -> usize {
    let outputs = kit.history().iter();
    let lines = outputs
        .filter(|output| matches!(output, Output::Log { line } if line.contains("kept-heads cap")));
    lines.count()
}

#[test]
fn host_a_prepare_waiting_at_the_kept_heads_cap_warns_once_per_claim() {
    let mut kit = kit();
    doubt_with_later_lands(&mut kit, 3);
    assert_eq!(
        cap_warnings(&kit),
        Vec::<String>::new(),
        "three kept is not the wait"
    );
    for pass in 1..=3 {
        let prepare = if pass <= 2 {
            prepare_after_a_resent_land(&mut kit)
        } else {
            kit.advance(90_000);
            wake(&mut kit);
            merge_call_out(&kit)
        };
        assert!(matches!(prepare.request, Request::Prepare { .. }), "{pass}");
        let new_head = CallAnswer::Prepared {
            base: CommitId("old".into()),
            head: CommitId(format!("x{pass}")),
        };
        kit.reply(prepare.id, new_head);
        kit.settle();
        if pass == 1 {
            let test = merge_call_out(&kit);
            assert!(
                matches!(test.request, Request::Test { .. }),
                "a fifth head is tested"
            );
            kit.reply(test.id, CallAnswer::Tested);
            kit.settle();
            let land = merge_call_out(&kit);
            kit.reply(land.id, CallAnswer::Unknown);
            kit.settle();
        }
    }
    let warned = cap_warnings(&kit);
    assert_eq!(warned.len(), 1, "once, not on every pass: {warned:?}");
    assert_eq!(
        cap_lines_at_info(&kit),
        0,
        "the cap line is a warning, not info"
    );
    assert!(
        !warned[0].contains("WARN:"),
        "the level is the variant's: {}",
        warned[0]
    );
    for part in ["claim 1", "new", "h1", "h2", "h3"] {
        assert!(
            warned[0].contains(part),
            "{part:?} missing from {}",
            warned[0]
        );
    }
}

#[test]
fn host_a_refused_prepare_in_doubt_logs_why_with_the_doubt_line_on_every_pass() {
    let mut kit = kit();
    submitted(&mut kit);
    wake(&mut kit);
    let land = merge_call_out_after(&mut kit);
    kit.reply(land.id, CallAnswer::Unknown);
    kit.settle();
    kit.advance(INFRA_BACKOFF_BASE_MS);
    wake(&mut kit);
    let reconcile = merge_call_out(&kit);
    kit.reply(reconcile.id, reconciled("old", false));
    kit.settle();
    let again = merge_call_out(&kit);
    kit.reply(again.id, CallAnswer::CandidateMissing);
    kit.settle();
    for pass in 1..=3 {
        kit.advance(90_000);
        wake(&mut kit);
        let prepare = merge_call_out(&kit);
        assert!(matches!(prepare.request, Request::Prepare { .. }), "{pass}");
        kit.reply(
            prepare.id,
            CallAnswer::Refused {
                refusal: Refusal::CommitNotInFork,
            },
        );
        kit.settle();
        let line = kit
            .logs()
            .last()
            .unwrap_or_else(|| panic!("no log in pass {pass}"));
        for part in [
            "is in doubt",
            "admin resolve 1",
            "not on any branch of your fork",
        ] {
            assert!(
                line.contains(part),
                "pass {pass}: {part:?} missing from {line}"
            );
        }
        kit.advance(90_000);
        wake(&mut kit);
        let reconcile = merge_call_out(&kit);
        assert!(
            matches!(reconcile.request, Request::Reconcile { .. }),
            "{pass}"
        );
        kit.reply(reconcile.id, reconciled("old", false));
        kit.settle();
        let again = merge_call_out(&kit);
        kit.reply(again.id, CallAnswer::CandidateMissing);
        kit.settle();
    }
}

#[test]
fn host_a_reconcile_that_finds_main_elsewhere_sends_the_claim_back_to_prepare() {
    let mut kit = kit();
    submitted(&mut kit);
    wake(&mut kit);
    let land = merge_call_out_after(&mut kit);
    kit.lose(land.id);
    kit.settle();
    kit.advance(INFRA_BACKOFF_BASE_MS);
    wake(&mut kit);
    let reconcile = merge_call_out(&kit);
    kit.reply(reconcile.id, reconciled("elsewhere", false));
    kit.settle();
    kit.advance(crate::merge::move_backoff_ms(1));
    wake(&mut kit);
    let next = merge_call_out(&kit);
    assert!(matches!(next.request, Request::Prepare { .. }), "{next:?}");
    assert!(next.dispatch_id.0 > land.dispatch_id.0);
    assert_eq!(infra_failures(&kit, "1"), 0);
}

#[test]
fn host_a_reconcile_that_gets_no_answer_is_asked_again_and_never_rejects() {
    let mut kit = kit();
    submitted(&mut kit);
    wake(&mut kit);
    let land = merge_call_out_after(&mut kit);
    kit.reply(land.id, CallAnswer::Unknown);
    kit.settle();
    for round in 0..6 {
        kit.advance(90_000);
        wake(&mut kit);
        let reconcile = merge_call_out(&kit);
        assert!(
            matches!(reconcile.request, Request::Reconcile { .. }),
            "round {round}"
        );
        if round % 2 == 0 {
            kit.reply(reconcile.id, CallAnswer::Unknown);
        } else {
            kit.lose(reconcile.id);
        }
        kit.settle();
        assert_eq!(infra_failures(&kit, "1"), 0, "round {round}");
        assert!(
            state(&kit)["claims"]["1"]["work"].is_object(),
            "round {round}"
        );
    }
}

/// The `Land` call of a submission whose `Prepare` is out.
fn merge_call_out_after(kit: &mut Testkit) -> Call {
    let id = reach_the_land_call(kit);
    kit.calls()
        .iter()
        .find(|call| call.id == id)
        .unwrap()
        .clone()
}

#[test]
fn host_a_verification_marker_with_no_call_waiting_is_a_cut_off() {
    let (mut kit, _, _) = trial_outstanding();
    assert!(state(&kit)["verification_in_flight"].is_object());

    kit.restart();
    wake(&mut kit);
    let state = state(&kit);
    assert!(
        state["verification_in_flight"].is_null(),
        "the cut-off is recovered"
    );
    assert_eq!(
        state["verifications"][0]["infra_failures"],
        json!(1),
        "and counted"
    );
    assert_eq!(kit.calls().len(), 1, "the retry waits for its backoff");
}

#[test]
fn host_a_marker_with_a_call_waiting_is_not_a_cut_off() {
    let mut kit = kit();
    submitted(&mut kit);
    wake(&mut kit);
    kit.wake_now();
    kit.settle();
    assert!(merge_marker_stored(&kit), "the merge is still running");
    assert_eq!(infra_failures(&kit, "1"), 0);
}

#[test]
fn host_a_failed_or_timed_out_lander_call_is_service_unavailable() {
    let unusable: [(&str, Option<CallAnswer>); 5] = [
        ("a failed call", Some(CallAnswer::Unknown)),
        ("a timeout", None),
        ("an answer of another kind", Some(CallAnswer::Tested)),
        ("a missing candidate", Some(CallAnswer::CandidateMissing)),
        (
            "a stale landing",
            Some(CallAnswer::Landed {
                head: CommitId("new".into()),
            }),
        ),
    ];
    for (what, answer) in unusable {
        let mut kit = kit();
        submitted(&mut kit);
        wake(&mut kit);
        match answer {
            Some(answer) => kit.reply(CallId(1), answer),
            None => kit.lose(CallId(1)),
        }
        kit.settle();
        assert_eq!(infra_failures(&kit, "1"), 1, "{what} is infrastructure");
        assert!(
            state(&kit)["claims"]["1"].is_object(),
            "{what} rejects nothing"
        );
        let line = kit.logs().last().unwrap();
        assert!(
            line.contains("lander merge call failed: no usable answer"),
            "{what}: {line}"
        );
    }

    let (mut kit, _, call) = trial_outstanding();
    kit.reply(call.id, CallAnswer::Unknown);
    kit.settle();
    let state = state(&kit);
    assert_eq!(
        state["verifications"][0]["infra_failures"],
        json!(1),
        "a trial too"
    );
    let line = kit.logs().last().unwrap();
    assert!(
        line.contains("lander trial call failed: no usable answer"),
        "{line}"
    );
}

#[test]
fn host_a_refusal_is_a_fact_about_the_work_not_the_service() {
    let mut kit = kit();
    let (sock, _, _) = submitted(&mut kit);
    wake(&mut kit);
    let conflict = Refusal::Conflict {
        files: vec!["x.rs".to_string()],
        total: None,
    };
    kit.reply(CallId(1), CallAnswer::Refused { refusal: conflict });
    kit.settle();
    assert!(
        state(&kit)["claims"]["1"]["work"].is_null(),
        "the submission is rejected, not retried"
    );
    assert!(
        matches!(
            kit.received(sock).last(),
            Some(ServerMsg::SubmitRejected { .. })
        ),
        "{:?}",
        kit.received(sock)
    );
}

#[test]
fn host_a_main_that_moved_under_a_prepare_is_contention_not_infrastructure() {
    let mut kit = kit();
    let (sock, _, _) = submitted(&mut kit);
    for moved in 1..crate::merge::MAX_MAIN_MOVED {
        wake(&mut kit);
        let prepare = merge_call_out(&kit);
        assert!(
            matches!(prepare.request, Request::Prepare { .. }),
            "{moved}"
        );
        kit.reply(prepare.id, CallAnswer::MainMoved);
        kit.settle();
        let work = &state(&kit)["claims"]["1"]["work"];
        assert_eq!(work["moved"], json!(moved), "a move is counted");
        kit.advance(crate::merge::move_backoff_ms(moved));
        assert_eq!(
            infra_failures(&kit, "1"),
            0,
            "not an infrastructure failure"
        );
    }
    wake(&mut kit);
    let last = merge_call_out(&kit);
    kit.reply(last.id, CallAnswer::MainMoved);
    kit.settle();
    assert!(
        state(&kit)["claims"]["1"]["work"].is_null(),
        "rejected at the fifth move"
    );
    let rejected = kit.received(sock).iter().find_map(|msg| {
        let ServerMsg::SubmitRejected { reason, .. } = msg else {
            return None;
        };
        Some(reason.clone())
    });
    let reason = rejected.expect("the submission is rejected");
    assert!(reason.contains("contention"), "{reason}");
}

#[test]
fn host_a_head_call_waits_30_seconds_and_a_lander_call_its_stages_budget() {
    let mut kit = kit();
    submitted(&mut kit);
    wake(&mut kit);
    let merge = kit.calls().last().unwrap().clone();
    assert_eq!(
        merge.deadline_ms,
        kit.now_ms() + 300_000,
        "a Prepare with no answer times out at five minutes, not before or after"
    );
    let land = reach_the_land_call(&mut kit);
    let land = kit.calls().iter().find(|call| call.id == land).unwrap();
    assert_eq!(
        land.deadline_ms,
        kit.now_ms() + 300_000,
        "and so does a Land"
    );
    let test = kit
        .calls()
        .iter()
        .find(|call| matches!(call.request, Request::Test { .. }))
        .unwrap();
    assert_eq!(
        test.deadline_ms,
        kit.now_ms() + 780_000,
        "a Test gets 13 minutes"
    );

    let (kit, _, trial) = trial_outstanding();
    assert_eq!(trial.deadline_ms, kit.now_ms() + 780_000);

    let mut kit = self::kit();
    welcomed(&mut kit, "a1");
    let head = head_read_outstanding(&mut kit);
    assert_eq!(head.deadline_ms, kit.now_ms() + 30_000);
}

#[test]
fn host_calls_are_numbered_in_the_order_they_are_issued() {
    let mut kit = kit();
    let (core, _) = core_with_a_challenger_submitted();
    kit.seed("core", serde_json::to_string(&core).unwrap());
    welcomed(&mut kit, "a3");
    wake(&mut kit);
    let land = reach_the_land_call(&mut kit);
    kit.reply(land, landed());
    kit.settle();
    let ids: Vec<CallId> = kit.calls().iter().map(|call| call.id).collect();
    assert_eq!(ids, [CallId(1), CallId(2), CallId(3), CallId(4)]);
    let dispatches: Vec<DispatchId> = kit.calls().iter().map(|call| call.dispatch_id).collect();
    assert_eq!(
        dispatches,
        [DispatchId(1), DispatchId(2), DispatchId(3), DispatchId(4)],
        "the core's dispatch ids, one for each stage"
    );
}

#[test]
fn host_a_failed_step_leaves_one_future_wake() {
    // A commit fails: the core is dropped and the wake is set again after the retry delay.
    let mut kit = kit();
    submitted(&mut kit);
    kit.wake_now();
    kit.fail_next_commit();
    let mark = kit.history().len();
    kit.settle();
    let retry = kit.now_ms() + wake::RETRY_MS;
    assert_eq!(setwakes_since(&kit, mark).last(), Some(&Some(retry)));
    assert_eq!(kit.wake(), Some(retry));
    assert!(kit.calls().is_empty());

    kit.advance(wake::RETRY_MS);
    wake(&mut kit);
    assert_eq!(
        kit.calls().len(),
        1,
        "the retried wake dispatches the merge"
    );

    // A client call whose load fails sets no wake: only a wake's failure does.
    let mut kit = self::kit();
    kit.seed("core", r#"{"claims":"garbled""#.to_string());
    let sock = kit.open("a1");
    let mark = kit.history().len();
    kit.send(sock, &hello("a1"));
    kit.settle();
    assert_eq!(setwakes_since(&kit, mark), []);

    // A load fails: nothing else is set.
    let mut kit = self::kit();
    kit.seed("core", r#"{"claims":"garbled""#.to_string());
    let mark = kit.history().len();
    wake(&mut kit);
    let retry = kit.now_ms() + wake::RETRY_MS;
    assert_eq!(
        setwakes_since(&kit, mark),
        [Some(retry)],
        "one wake, in the future"
    );

    // The commit of an answer fails: the marker stays, and the retry recovers it as a cut-off.
    let mut kit = self::kit();
    submitted(&mut kit);
    wake(&mut kit);
    kit.fail_next_commit();
    kit.reply(CallId(1), prepared());
    let mark = kit.history().len();
    kit.settle();
    let retry = kit.now_ms() + wake::RETRY_MS;
    assert_eq!(setwakes_since(&kit, mark), [Some(retry)]);
    assert!(merge_marker_stored(&kit));
    kit.advance(wake::RETRY_MS);
    wake(&mut kit);
    assert_eq!(
        infra_failures(&kit, "1"),
        1,
        "the lost outcome counts as an attempt"
    );
}

#[test]
fn host_a_restarted_host_starts_with_nothing_awaited_and_reloads_on_first_use() {
    let mut kit = kit();
    let (sock, _, _) = submitted(&mut kit);
    wake(&mut kit);
    assert_eq!(kit.calls().len(), 1);

    kit.restart();
    let mark = kit.history().len();
    kit.reply(CallId(1), prepared());
    assert_eq!(
        labels_since(&kit, mark),
        ["Log"],
        "the old call is not awaited"
    );
    assert!(kit.logs().last().unwrap().contains("no such call"));
    assert!(merge_marker_stored(&kit));

    kit.wake_now();
    assert_eq!(
        labels_since(&kit, mark)[1..],
        ["Load"],
        "the first use loads the core"
    );
    kit.settle();
    assert!(
        !merge_marker_stored(&kit),
        "the marker is a cut-off of the old process"
    );
    assert_eq!(infra_failures(&kit, "1"), 1);
    assert_eq!(kit.received(sock).len(), 3, "and nobody was told it merged");
}

#[test]
fn host_an_answer_for_another_dispatch_changes_nothing() {
    let mut kit = kit();
    let (sock, _, _) = submitted(&mut kit);
    wake(&mut kit);
    kit.fail_next_commit();
    kit.poke();
    kit.settle();

    let mut moved = state(&kit);
    moved["merge_in_flight"]["dispatch"] = json!(99);
    kit.seed("core", moved.to_string());
    let told = kit.received(sock).len();
    kit.reply(CallId(1), prepared());
    kit.settle();
    let after = state(&kit);
    assert_eq!(
        after["merge_in_flight"]["dispatch"],
        json!(99),
        "the dispatch in flight stays"
    );
    assert!(after["claims"]["1"].is_object(), "the claim did not land");
    assert_eq!(kit.received(sock).len(), told);
}

#[test]
fn host_a_wake_with_nothing_in_flight_recovers_nothing() {
    let mut kit = kit();
    welcomed(&mut kit, "a1");
    let mark = kit.history().len();
    wake(&mut kit);
    let commits = labels_since(&kit, mark)
        .iter()
        .filter(|l| **l == "Commit")
        .count();
    assert_eq!(
        commits, 1,
        "only the expiry is written: no marker, no recovery"
    );
}

#[test]
fn host_a_poke_for_a_known_repo_is_counted_after_a_restart() {
    let mut kit = kit();
    welcomed(&mut kit, "a1");
    kit.restart();
    kit.poke();
    kit.settle();
    assert_eq!(
        state(&kit)["head_pokes"],
        json!(1),
        "the stored state makes it known"
    );
}

/// A client step whose commit fails while a call is out: no wake has failed, so none is retried.
fn assert_a_failed_client_commit_sets_no_retry_wake(kit: &mut Testkit) {
    let mark = kit.history().len();
    kit.fail_next_commit();
    kit.poke();
    kit.settle();
    assert_eq!(setwakes_since(kit, mark), [], "no retry wake is set");
}

#[test]
fn host_a_failed_client_commit_while_a_merge_is_out_does_not_fail_the_wake() {
    let mut kit = kit();
    submitted(&mut kit);
    wake(&mut kit);
    assert_a_failed_client_commit_sets_no_retry_wake(&mut kit);
}

#[test]
fn host_a_failed_client_commit_while_a_head_read_is_out_does_not_fail_the_wake() {
    let mut kit = kit();
    welcomed(&mut kit, "a1");
    head_read_outstanding(&mut kit);
    assert_a_failed_client_commit_sets_no_retry_wake(&mut kit);
}

#[test]
fn host_a_failing_step_that_dispatches_nothing_stops_the_wake() {
    let mut kit = kit();
    welcomed(&mut kit, "a1");
    kit.host.waking = true;
    kit.host.now_ms = kit.now_ms();
    let failed = Err(ApplyError {
        operation: "apply",
        cause: "core is not loaded".to_string(),
    });
    let mark = kit.history().len();
    let mut out = Vec::new();
    kit.host.skip(failed, WakeStep::Verification, &mut out);
    kit.execute(out);
    assert_eq!(
        labels_since(&kit, mark),
        ["Log", "SetWake"],
        "the wake goes no further"
    );
    assert_eq!(kit.wake(), Some(kit.now_ms() + wake::RETRY_MS));
    assert!(!kit.host.waking);
}

// ---------- The Watch replay (R36) ----------

fn old_event(seq: u64) -> Event {
    Event {
        seq,
        at_ms: 5,
        run: RunId("r".to_string()),
        kind: EventKind::AgentConnected {
            agent: AgentId("old".to_string()),
        },
    }
}

/// Store a log of `total` events, `seq` 0 to `total - 1`, as the adapter would find it.
fn seed_log(kit: &mut Testkit, total: u64) {
    for seq in 0..total {
        let json = serde_json::to_string(&old_event(seq)).unwrap();
        kit.seed(&shell::event_key(seq), json);
    }
    let core = shell::load_core(None, Some("test"), None, Vec::new(), Vec::new()).unwrap();
    let mut state = serde_json::to_value(&core).unwrap();
    state["next_seq"] = json!(total);
    kit.seed(shell::STATE_KEY, state.to_string());
}

fn event_seqs(msgs: &[ServerMsg]) -> Vec<u64> {
    let mut seqs = Vec::new();
    for msg in msgs {
        if let ServerMsg::Event { event } = msg {
            seqs.push(event.seq);
        }
    }
    seqs
}

/// The `(from_seq, limit)` of each `ReadEvents` the host issued after `mark` outputs.
fn reads_since(kit: &Testkit, mark: usize) -> Vec<(u64, usize)> {
    let mut reads = Vec::new();
    for output in &kit.history()[mark..] {
        if let Output::ReadEvents {
            from_seq, limit, ..
        } = output
        {
            reads.push((*from_seq, *limit));
        }
    }
    reads
}

fn is_welcome(msg: &ServerMsg) -> bool {
    matches!(msg, ServerMsg::Welcome { .. })
}

#[test]
fn host_a_hello_after_a_watch_is_answered_only_after_the_last_page() {
    let mut kit = kit();
    seed_log(&mut kit, 250);
    let sock = kit.open("a1");
    kit.send(sock, &ClientMsg::Watch { from_seq: 0 });
    kit.send(sock, &hello("a1"));
    assert_eq!(count(&kit, "Load"), 0, "the hello waits for the replay");

    kit.deliver_next();
    kit.deliver_next();
    assert_eq!(event_seqs(kit.received(sock)).len(), 200);
    assert_eq!(count(&kit, "Load"), 0, "two pages are not the whole replay");
    assert!(kit.received(sock).iter().all(|msg| !is_welcome(msg)));

    kit.deliver_next();
    assert_eq!(event_seqs(kit.received(sock)), (0..250).collect::<Vec<_>>());
    assert_eq!(
        count(&kit, "Load"),
        1,
        "the hello runs once the replay ends"
    );
    kit.settle();

    let received = kit.received(sock);
    let welcome = received.iter().position(is_welcome).expect("a welcome");
    assert!(welcome >= 250, "the welcome follows every replayed event");
    let live = event_seqs(&received[welcome..]);
    assert_eq!(
        live,
        [250],
        "the hello's own event is sent live, after the replay"
    );
}

#[test]
fn host_a_replay_reads_pages_from_the_start_and_ends_on_a_short_or_empty_page() {
    let cases: [(u64, u64, &[u64]); 9] = [
        (0, 0, &[0]),
        (1, 0, &[0]),
        (99, 0, &[0]),
        (100, 0, &[0, 100]),
        (101, 0, &[0, 100]),
        (200, 0, &[0, 100, 200]),
        (250, 0, &[0, 100, 200]),
        (250, 150, &[150, 250]),
        (250, 250, &[250]),
    ];
    for (total, from_seq, reads) in cases {
        let mut kit = kit();
        seed_log(&mut kit, total);
        let sock = kit.open("w");
        let mark = kit.history().len();
        kit.send(sock, &ClientMsg::Watch { from_seq });
        kit.settle();

        let issued = reads_since(&kit, mark);
        let starts: Vec<u64> = issued.iter().map(|(from, _)| *from).collect();
        assert_eq!(starts, reads, "a log of {total} read from {from_seq}");
        assert!(
            issued.iter().all(|(_, limit)| *limit == shell::REPLAY_PAGE),
            "a page is {} events: {issued:?}",
            shell::REPLAY_PAGE
        );
        let wanted: Vec<u64> = (from_seq..total).collect();
        assert_eq!(
            event_seqs(kit.received(sock)),
            wanted,
            "a log of {total} read from {from_seq}, each event once"
        );
    }
}

#[test]
fn host_a_watcher_is_marked_after_the_last_page_and_watches_once() {
    let mut kit = kit();
    seed_log(&mut kit, 250);
    let sock = kit.open("w");
    kit.send(sock, &ClientMsg::Watch { from_seq: 40 });
    assert_eq!(kit.session(sock).unwrap().watch_from, None);
    kit.deliver_next();
    kit.deliver_next();
    assert_eq!(
        kit.session(sock).unwrap().watch_from,
        None,
        "not marked while pages remain"
    );
    kit.deliver_next();
    assert_eq!(kit.session(sock).unwrap().watch_from, Some(40));
    assert_eq!(reads_since(&kit, 0).len(), 3);

    kit.send(sock, &ClientMsg::Watch { from_seq: 0 });
    let (_, code, message) = error_of(kit.received(sock).last().unwrap());
    assert_eq!(code, ErrorCode::Malformed);
    assert_eq!(message, "this socket is already watching");
    assert_eq!(reads_since(&kit, 0).len(), 3, "no second replay");
}

#[test]
fn host_a_watch_start_is_clamped_and_live_events_below_it_are_not_sent() {
    let mut kit = kit();
    let huge = kit.open("huge");
    let mark = kit.history().len();
    kit.send(huge, &ClientMsg::Watch { from_seq: u64::MAX });
    assert_eq!(reads_since(&kit, mark)[0].0, shell::MAX_SAFE_SEQ);
    kit.settle();
    assert_eq!(
        kit.session(huge).unwrap().watch_from,
        Some(shell::MAX_SAFE_SEQ)
    );

    let all = kit.open("all");
    kit.send(all, &ClientMsg::Watch { from_seq: 0 });
    let late = kit.open("late");
    kit.send(late, &ClientMsg::Watch { from_seq: 2 });
    kit.settle();
    for name in ["a1", "a2", "a3"] {
        welcomed(&mut kit, name);
    }
    assert_eq!(event_seqs(kit.received(all)), [0, 1, 2]);
    assert_eq!(
        event_seqs(kit.received(late)),
        [2],
        "below the start: not sent"
    );
    assert!(event_seqs(kit.received(huge)).is_empty());
}

#[test]
fn host_only_the_replaying_sockets_frames_wait_for_its_replay() {
    let mut kit = kit();
    seed_log(&mut kit, 150);
    let watcher = kit.open("w");
    let other = kit.open("a2");
    let mark = kit.history().len();
    kit.send(watcher, &ClientMsg::Watch { from_seq: 0 });
    kit.send(watcher, &hello("w"));
    kit.send_binary(other);
    kit.send(other, &hello("a2"));
    assert_eq!(
        labels_since(&kit, mark),
        ["ReadEvents", "Send", "Load"],
        "the watcher's hello waits; the other socket's frames run"
    );

    kit.deliver_next();
    let before_last = kit.history().len();
    let mut delivered = 0;
    while labels_since(&kit, before_last)
        .iter()
        .all(|l| *l != "SetSession")
    {
        assert!(
            delivered < SETTLE_LIMIT,
            "no SetSession after {delivered} deliveries"
        );
        delivered += 1;
        assert!(
            kit.deliver_next(),
            "an answer is owed until the replay ends"
        );
    }
    kit.settle();
    let received = kit.received(watcher);
    let welcome = received.iter().position(is_welcome).expect("a welcome");
    assert!(welcome >= 150, "the welcome follows every replayed event");
}

#[test]
fn host_a_replay_page_nobody_waits_for_is_logged_and_changes_nothing() {
    let mut kit = kit();
    welcomed(&mut kit, "a1");
    let now_ms = kit.now_ms();
    let mark = kit.history().len();
    kit.input(Input::ReplayPage {
        now_ms,
        sock: SocketId(0),
        events: vec![old_event(0)],
        done: true,
    });
    assert_eq!(labels_since(&kit, mark), ["Log"]);
    let line = kit.logs().last().unwrap();
    assert!(line.contains("repo-1"), "{line}");
    assert!(
        line.contains("replay events failed: no replay waits for this page"),
        "{line}"
    );

    seed_log(&mut kit, 3);
    let watcher = kit.open("w");
    kit.send(watcher, &ClientMsg::Watch { from_seq: 0 });
    let mark = kit.history().len();
    kit.input(Input::ReplayPage {
        now_ms,
        sock: SocketId(99),
        events: vec![old_event(0)],
        done: true,
    });
    assert_eq!(labels_since(&kit, mark), ["Log"], "another socket's page");
    kit.settle();
    assert_eq!(
        event_seqs(kit.received(watcher)),
        [0, 1, 2],
        "the replay went on"
    );
    assert_eq!(kit.session(watcher).unwrap().watch_from, Some(0));
}

#[test]
fn host_a_page_the_adapter_calls_done_ends_the_replay() {
    let mut kit = kit();
    let sock = kit.open("w");
    let now_ms = kit.now_ms();
    let outputs = kit.host.step(Input::Frame {
        now_ms,
        sock,
        text: serde_json::to_string(&ClientMsg::Watch { from_seq: 0 }).unwrap(),
    });
    assert!(matches!(outputs[0], Output::ReadEvents { from_seq: 0, .. }));
    let full: Vec<Event> = (0..100).map(old_event).collect();
    let mark = kit.history().len();
    kit.input(Input::ReplayPage {
        now_ms,
        sock,
        events: full,
        done: true,
    });
    assert!(reads_since(&kit, mark).is_empty(), "no page after done");
    assert_eq!(kit.session(sock).unwrap().watch_from, Some(0));
    assert_eq!(event_seqs(kit.received(sock)).len(), 100);
}

fn replayed_seqs(kit: &Testkit, sock: SocketId) -> Vec<u64> {
    event_seqs(kit.received(sock))
}

#[test]
fn host_other_sockets_are_served_while_a_replay_pages() {
    let mut kit = kit();
    seed_log(&mut kit, 250);
    let watcher = kit.open("w");
    let other = kit.open("a2");
    let mark = kit.history().len();
    kit.send(watcher, &ClientMsg::Watch { from_seq: 0 });
    kit.send(other, &hello("a2"));
    assert_eq!(
        labels_since(&kit, mark),
        ["ReadEvents", "Load"],
        "the hello does not wait for the replay"
    );
    kit.settle();

    assert!(kit.received(other).iter().any(is_welcome));
    assert_eq!(
        replayed_seqs(&kit, watcher),
        (0..=250).collect::<Vec<_>>(),
        "the log, then the hello's event, each once"
    );
    assert_eq!(kit.session(watcher).unwrap().watch_from, Some(0));
}

/// The hello's commit is asked after page 1 is answered (so after page 2's read) and answered after
/// page 2 and before page 3: the contract's order, with the core loaded first. The welcome arrives
/// while the watcher holds pages 1 and 2 only. The page handed over last lacks the commit's event,
/// so only the replay's buffer can send it. It differs from
/// `host_a_commit_asked_before_the_last_read_and_missing_from_its_page_is_sent_once_after_it`,
/// whose commit is asked before page 1 is answered, in where the commit falls and in the
/// mid-replay look.
#[test]
fn host_an_event_stored_after_the_replay_read_is_sent_once_after_the_replay() {
    let mut kit = kit();
    seed_log(&mut kit, 250);
    let a1 = kit.open("a1");
    kit.send(a1, &hello("a1"));
    kit.settle();
    let watcher = kit.open("w");
    let other = kit.open("a2");
    let now_ms = kit.now_ms();
    let watch = serde_json::to_string(&ClientMsg::Watch { from_seq: 0 }).unwrap();
    let outputs = kit.host.step(Input::Frame {
        now_ms,
        sock: watcher,
        text: watch,
    });
    kit.execute(without_reads(outputs));
    let page = |from: u64, to: u64| Input::ReplayPage {
        now_ms,
        sock: watcher,
        events: (from..to).map(old_event).collect(),
        done: false,
    };
    let outputs = kit.host.step(page(0, 100));
    kit.execute(without_reads(outputs));
    kit.send(other, &hello("a2"));
    let outputs = kit.host.step(page(100, 200));
    kit.execute(without_reads(outputs));
    deliver_until_welcome(&mut kit, other);
    assert_eq!(
        replayed_seqs(&kit, watcher),
        (0..200).collect::<Vec<_>>(),
        "the live event waits behind the replay"
    );

    kit.input(page(200, 251));
    kit.settle();
    assert_eq!(replayed_seqs(&kit, watcher), (0..=251).collect::<Vec<_>>());
    assert_eq!(kit.session(watcher).unwrap().watch_from, Some(0));
}

#[test]
fn host_an_event_the_replay_read_and_the_buffer_both_hold_is_sent_once() {
    let mut kit = kit();
    seed_log(&mut kit, 250);
    let watcher = kit.open("w");
    let other = kit.open("a2");
    kit.send(watcher, &ClientMsg::Watch { from_seq: 0 });
    kit.deliver_next();
    kit.deliver_next();
    kit.send(other, &hello("a2"));
    kit.settle();
    let seqs = replayed_seqs(&kit, watcher);
    assert_eq!(
        seqs,
        (0..=250).collect::<Vec<_>>(),
        "no event twice, none missed"
    );
}

/// Deliver the next answer, in the order asked, failing the test instead of looping on when the
/// host keeps asking past `SETTLE_LIMIT` answers or asks for nothing.
fn deliver_counted(kit: &mut Testkit, delivered: &mut usize, why: &str) {
    assert!(
        *delivered < SETTLE_LIMIT,
        "{why}: still going after {SETTLE_LIMIT} answers"
    );
    *delivered += 1;
    assert!(kit.deliver_next(), "{why}");
}

/// Deliver answers in the order they were asked until `sock` has its welcome, so the test can look
/// at the host with a replay still open. Bounded by `SETTLE_LIMIT`.
fn deliver_until_welcome(kit: &mut Testkit, sock: SocketId) {
    for _ in 0..SETTLE_LIMIT {
        if kit.received(sock).iter().any(is_welcome) {
            return;
        }
        assert!(kit.deliver_next(), "no answer is owed and no welcome came");
    }
    panic!("no welcome after {SETTLE_LIMIT} answers");
}

/// The outputs of a step without its replay reads, so the test answers the pages by hand.
fn without_reads(outputs: Vec<Output>) -> Vec<Output> {
    outputs
        .into_iter()
        .filter(|output| !matches!(output, Output::ReadEvents { .. }))
        .collect()
}

/// The contract's own case (`Output::Commit` in `src/host/mod.rs`): a commit asked before the last
/// page's read is answered before that page and was stored while the read ran, so the page may
/// lack it, and the replay's buffer is the only thing that can send it. Every answer comes in the
/// order it was asked. The commit's event (seq 151) is newer than the last page sent, so
/// `buffer_for_replays` must release it once after the pages.
#[test]
fn host_a_commit_asked_before_the_last_read_and_missing_from_its_page_is_sent_once_after_it() {
    let mut kit = kit();
    seed_log(&mut kit, 150);
    let a1 = kit.open("a1");
    kit.send(a1, &hello("a1"));
    kit.settle();
    let watcher = kit.open("w");
    let other = kit.open("a2");
    let now_ms = kit.now_ms();
    let watch = serde_json::to_string(&ClientMsg::Watch { from_seq: 0 }).unwrap();
    let outputs = kit.host.step(Input::Frame {
        now_ms,
        sock: watcher,
        text: watch,
    });
    kit.execute(without_reads(outputs));
    let mark = kit.history().len();
    kit.send(other, &hello("a2"));
    assert_eq!(labels_since(&kit, mark).first().copied(), Some("Commit"));
    let first: Vec<Event> = (0..100).map(old_event).collect();
    let page = Input::ReplayPage {
        now_ms,
        sock: watcher,
        events: first,
        done: false,
    };
    let outputs = kit.host.step(page);
    kit.execute(without_reads(outputs));
    assert!(
        kit.deliver_next(),
        "the commit asked before the last read is answered first"
    );
    let last: Vec<Event> = (100..151).map(old_event).collect();
    kit.input(Input::ReplayPage {
        now_ms,
        sock: watcher,
        events: last,
        done: false,
    });
    kit.settle();
    assert_eq!(
        replayed_seqs(&kit, watcher),
        (0..=151).collect::<Vec<_>>(),
        "no event twice, none missed"
    );
}

#[test]
fn host_replays_that_run_together_each_get_the_whole_log_once() {
    let mut kit = kit();
    seed_log(&mut kit, 250);
    let first = kit.open("w1");
    let second = kit.open("w2");
    kit.send(first, &ClientMsg::Watch { from_seq: 0 });
    kit.send(second, &ClientMsg::Watch { from_seq: 100 });
    kit.settle();
    assert_eq!(replayed_seqs(&kit, first), (0..250).collect::<Vec<_>>());
    assert_eq!(replayed_seqs(&kit, second), (100..250).collect::<Vec<_>>());
}

#[test]
fn host_a_replaying_socket_that_closes_ends_its_replay_without_a_failure() {
    let mut kit = kit();
    seed_log(&mut kit, 250);
    let watcher = kit.open("w");
    kit.send(watcher, &ClientMsg::Watch { from_seq: 0 });
    kit.close(watcher);
    kit.settle();
    assert!(
        kit.logs()
            .iter()
            .all(|line| !line.contains("replay events failed")),
        "{:?}",
        kit.logs()
    );
    assert!(replayed_seqs(&kit, watcher).is_empty());
}

#[test]
fn host_a_replaying_socket_whose_buffer_overflows_is_closed() {
    let mut kit = kit();
    seed_log(&mut kit, 3);
    let watcher = kit.open("w");
    kit.send(watcher, &ClientMsg::Watch { from_seq: 0 });
    let events: Vec<Event> = (3..)
        .take(REPLAY_BUFFER_EVENTS + 1)
        .map(old_event)
        .collect();
    let held = Held {
        outbound: Vec::new(),
        events,
        reply_to: None,
        bind: None,
        next_wake_ms: None,
        calls: Vec::new(),
    };
    let committed = Pending::new(BatchId(99), Vec::new(), held, None).commit();
    let mut out = Vec::new();
    kit.host.release(kit.now_ms(), committed, &mut out);
    kit.execute(out);
    assert_eq!(kit.closed(watcher).map(|(code, _)| *code), Some(1013));
    kit.settle();
    assert_eq!(
        kit.session(watcher).unwrap().watch_from,
        None,
        "never marked"
    );
    assert!(replayed_seqs(&kit, watcher).is_empty());
}

/// A stored batch with `count` live events from `first_seq` and nothing else to send.
fn held_events(first_seq: u64, count: usize) -> Held {
    Held {
        outbound: Vec::new(),
        events: (first_seq..).take(count).map(old_event).collect(),
        reply_to: None,
        bind: None,
        next_wake_ms: None,
        calls: Vec::new(),
    }
}

fn commits_in(outputs: &[Output]) -> usize {
    let commits = outputs
        .iter()
        .filter(|o| matches!(o, Output::Commit { .. }));
    commits.count()
}

fn no_batch_was_lost(kit: &Testkit) {
    let lost = kit
        .logs()
        .iter()
        .find(|line| line.contains("no outstanding batch"));
    assert_eq!(lost, None, "a commit answer found its batch gone");
}

#[test]
fn host_a_failed_send_to_a_replaying_socket_during_a_commit_withdraws_it_after_the_commit() {
    let mut kit = kit();
    let (a1, a2) = a2_waits_behind_a1(&mut kit);
    kit.send(a2, &ClientMsg::Watch { from_seq: 0 });
    let mark = kit.history().len();
    kit.send(a1, &claim(9, "y.rs", "t"));
    let now_ms = kit.now_ms();
    kit.input(Input::SendFailed { now_ms, sock: a2 });
    assert_eq!(
        close_of(&kit, a2),
        Some((1011, "send failed")),
        "closed at once"
    );
    assert_eq!(
        commits_since(&kit, mark).len(),
        1,
        "only a1's commit is out"
    );

    kit.settle();
    no_batch_was_lost(&kit);
    assert!(matches!(
        kit.received(a1).last(),
        Some(ServerMsg::Granted { .. })
    ));
    assert!(
        !queued(&kit, "a2"),
        "the withdrawal ran once the gate opened"
    );
}

#[test]
fn host_an_overflow_withdrawal_runs_before_the_releases_next_job() {
    let mut kit = kit();
    let (_a1, a2) = a2_waits_behind_a1(&mut kit);
    kit.send(a2, &ClientMsg::Watch { from_seq: 0 });
    let held = held_events(100, REPLAY_BUFFER_EVENTS + 1);
    let pending = Pending::new(BatchId(99), Vec::new(), held, Some(super::Job::Poke));
    kit.host.gate = super::Gate::Committing(Box::new(pending));
    let mark = kit.history().len();
    let mut out = Vec::new();
    kit.host.committed(kit.now_ms(), BatchId(99), &mut out);
    kit.host.drain(&mut out);
    assert_eq!(commits_in(&out), 1, "one commit at a time");
    kit.execute(out);
    assert!(!queued(&kit, "a2"), "the withdrawal's commit came first");
    kit.settle();

    no_batch_was_lost(&kit);
    assert_eq!(close_of(&kit, a2), Some((1013, "replay buffer full")));
    assert_eq!(
        commits_since(&kit, mark).len(),
        2,
        "the poke ran after the withdrawal"
    );
}

#[test]
fn host_an_overflow_withdrawal_between_wake_steps_sets_no_wake_failure() {
    let mut kit = kit();
    let (_a1, a2) = a2_waits_behind_a1(&mut kit);
    kit.send(a2, &ClientMsg::Watch { from_seq: 0 });
    kit.host.waking = true;
    kit.host.now_ms = kit.now_ms();
    let held = held_events(100, REPLAY_BUFFER_EVENTS + 1);
    let then = Some(super::Job::Wake(WakeStep::Finish));
    let pending = Pending::new(BatchId(99), Vec::new(), held, then);
    kit.host.gate = super::Gate::Committing(Box::new(pending));
    kit.fail_next_commit();
    let mark = kit.history().len();
    let mut out = Vec::new();
    kit.host.committed(kit.now_ms(), BatchId(99), &mut out);
    kit.host.drain(&mut out);
    kit.execute(out);
    kit.settle();

    let retry = kit.now_ms() + wake::RETRY_MS;
    let wakes = setwakes_since(&kit, mark);
    assert!(!wakes.contains(&Some(retry)), "no wake failed: {wakes:?}");
    assert!(!kit.host.waking, "the wake ended at its last step");
}

#[test]
fn host_a_deferred_withdrawal_runs_before_a_release_queued_earlier() {
    let mut kit = kit();
    let (a1, a2) = a2_waits_behind_a1(&mut kit);
    let release = release_of(&kit, a1);
    kit.send(a2, &ClientMsg::Watch { from_seq: 0 });
    kit.send(a1, &claim(9, "y.rs", "t"));
    kit.send(a1, &release);
    let now_ms = kit.now_ms();
    kit.input(Input::SendFailed { now_ms, sock: a2 });
    kit.settle();

    no_batch_was_lost(&kit);
    assert_eq!(
        claims_held_by(&kit, "a1"),
        1,
        "a1 holds y.rs and nothing else"
    );
    dead_waiter_gone(&kit, a2, "a2");
}

#[test]
fn host_parked_frames_run_before_frames_queued_while_the_replay_ends_under_a_closed_gate() {
    let mut kit = kit();
    seed_log(&mut kit, 3);
    let a1 = welcomed(&mut kit, "a1");
    let watcher = kit.open("w");
    kit.send(watcher, &ClientMsg::Watch { from_seq: 0 });
    kit.send(watcher, &hello("w"));
    kit.send(a1, &claim(1, "x.rs", "s"));
    kit.send(watcher, &claim(2, "z.rs", "t"));
    assert!(kit.deliver_next(), "the last page ends the replay");
    assert!(
        kit.received(watcher).iter().all(|m| !is_welcome(m)),
        "the gate is closed: the parked hello waits"
    );
    kit.settle();

    let received = kit.received(watcher);
    let welcome = received.iter().position(is_welcome).expect("a welcome");
    let grant = received
        .iter()
        .position(|m| matches!(m, ServerMsg::Granted { .. }));
    assert!(
        grant > Some(welcome),
        "the claim followed the hello: {received:?}"
    );
    let refused = received
        .iter()
        .any(|m| matches!(m, ServerMsg::Error { .. }));
    assert!(!refused, "the claim was not refused: {received:?}");
}

#[test]
fn host_a_replay_buffer_counts_only_the_events_still_owed() {
    let mut kit = kit();
    seed_log(&mut kit, 1_500);
    let watcher = kit.open("w");
    kit.send(watcher, &ClientMsg::Watch { from_seq: 0 });
    let first = held_events(100, REPLAY_BUFFER_EVENTS);
    let mut out = Vec::new();
    let committed = Pending::new(BatchId(98), Vec::new(), first, None).commit();
    kit.host.release(kit.now_ms(), committed, &mut out);
    kit.execute(out);
    for _ in 0..REPLAY_BUFFER_EVENTS / shell::REPLAY_PAGE {
        assert!(kit.deliver_next());
    }
    let mut out = Vec::new();
    let committed = Pending::new(BatchId(99), Vec::new(), held_events(1_100, 1), None).commit();
    kit.host.release(kit.now_ms(), committed, &mut out);
    kit.execute(out);
    assert_eq!(
        kit.closed(watcher),
        None,
        "the pages already sent 1,000 of them"
    );
    kit.settle();
    assert_eq!(replayed_seqs(&kit, watcher), (0..1_500).collect::<Vec<_>>());
}

#[test]
fn host_a_read_answered_done_with_no_events_closes_the_socket_unmarked() {
    let mut kit = kit();
    seed_log(&mut kit, 3);
    let watcher = kit.open("w");
    kit.send(watcher, &ClientMsg::Watch { from_seq: 0 });
    let committed = Pending::new(BatchId(99), Vec::new(), held_events(3, 2), None).commit();
    let mut out = Vec::new();
    kit.host.release(kit.now_ms(), committed, &mut out);
    kit.execute(out);
    let now_ms = kit.now_ms();
    let page = Input::ReplayPage {
        now_ms,
        sock: watcher,
        events: Vec::new(),
        done: true,
    };
    kit.input(page);
    assert_eq!(close_of(&kit, watcher), Some((1011, "replay read failed")));
    assert_eq!(
        kit.session(watcher).unwrap().watch_from,
        None,
        "never marked"
    );
    assert!(
        replayed_seqs(&kit, watcher).is_empty(),
        "no events over a gap"
    );
    let line = kit
        .logs()
        .iter()
        .find(|l| l.contains("replay events failed"));
    assert!(
        line.is_some(),
        "the failed read is logged: {:?}",
        kit.logs()
    );
}

#[test]
fn host_an_event_a_page_already_sent_is_not_counted_against_the_bound() {
    let mut kit = kit();
    seed_log(&mut kit, 1_500);
    let watcher = kit.open("w");
    kit.send(watcher, &ClientMsg::Watch { from_seq: 0 });
    let owed = held_events(200, REPLAY_BUFFER_EVENTS);
    let mut out = Vec::new();
    let committed = Pending::new(BatchId(98), Vec::new(), owed, None).commit();
    kit.host.release(kit.now_ms(), committed, &mut out);
    kit.execute(out);
    assert!(kit.deliver_next(), "the first page, seqs 0 to 99");
    let last_sent = shell::REPLAY_PAGE as u64 - 1;
    let mut out = Vec::new();
    let committed = Pending::new(BatchId(99), Vec::new(), held_events(last_sent, 1), None).commit();
    kit.host.release(kit.now_ms(), committed, &mut out);
    kit.host.drain(&mut out);
    kit.execute(out);
    assert_eq!(
        kit.closed(watcher),
        None,
        "seq {last_sent} was already sent"
    );
    kit.settle();
    assert_eq!(replayed_seqs(&kit, watcher), (0..1_500).collect::<Vec<_>>());
}

/// a1 holds x.rs, a2 waits behind it and replays, and a3's lease is due; a1's `Release` runs
/// after the expiry of a3's lease. The expiry's event is the one that overflows a2's buffer
/// (`overflow`), or a send to a2 fails while the expiry commit is out.
fn expiry_then_release_with_a_replaying_waiter(overflow: bool) -> (Testkit, SocketId) {
    let mut kit = kit();
    seed_log(&mut kit, 150);
    let a3 = welcomed(&mut kit, "a3");
    kit.send(a3, &claim(3, "y.rs", "s"));
    kit.settle();
    kit.advance(shell::LEASE_MS / 2);
    let (a1, a2) = a2_waits_behind_a1(&mut kit);
    let release = release_of(&kit, a1);
    kit.send(a2, &ClientMsg::Watch { from_seq: 0 });
    if overflow {
        let held = held_events(10_000, REPLAY_BUFFER_EVENTS);
        let committed = Pending::new(BatchId(98), Vec::new(), held, None).commit();
        let mut out = Vec::new();
        kit.host.release(kit.now_ms(), committed, &mut out);
        kit.execute(out);
    }
    kit.advance(shell::LEASE_MS / 2 + 1);
    kit.send(a1, &release);
    if !overflow {
        let now_ms = kit.now_ms();
        kit.input(Input::SendFailed { now_ms, sock: a2 });
    }
    kit.settle();
    (kit, a2)
}

fn grants_to(kit: &Testkit, sock: SocketId) -> usize {
    let received = kit.received(sock).iter();
    received
        .filter(|m| matches!(m, ServerMsg::Granted { .. }))
        .count()
}

/// How many stored claims `agent` holds. Every stored claim must carry an `agent` string, so a
/// renamed field fails here and does not read as zero.
fn claims_held_by(kit: &Testkit, agent: &str) -> usize {
    let state = state(kit);
    let claims = state["claims"].as_object().expect("claims is an object");
    for claim in claims.values() {
        assert!(
            claim["agent"].is_string(),
            "a stored claim names its agent: {claim}"
        );
    }
    claims
        .values()
        .filter(|claim| claim["agent"] == agent)
        .count()
}

/// The closed waiter `agent`, whose socket is `sock`, was never granted, waits for nothing and
/// holds no claim. The stored claims are the check that holds when a socket drops what it is
/// sent: a real adapter drops sends to a closed socket (the host still plans them), so a grant to
/// the dead waiter can leave nothing in `received`, but its scope is then held by `agent`. A test
/// of a closed or failed waiter that releases a held scope ends with this call; the expiry tests
/// end with `withdrawn_before_grant`, which also needs the stored claims to be empty.
fn dead_waiter_gone(kit: &Testkit, sock: SocketId, agent: &str) {
    assert_eq!(grants_to(kit, sock), 0, "the closed waiter was granted");
    assert!(!queued(kit, agent), "the closed waiter still waits");
    assert_eq!(
        claims_held_by(kit, agent),
        0,
        "the closed waiter holds a claim: it was granted and nothing was sent"
    );
}

/// Like `dead_waiter_gone` for `a2`, and no claim of anyone is left held once a1's release ran.
fn withdrawn_before_grant(kit: &Testkit, a2: SocketId) {
    assert_eq!(grants_to(kit, a2), 0, "the closed waiter was granted");
    assert!(!queued(kit, "a2"), "the closed waiter still waits");
    let claims = &state(kit)["claims"];
    assert_eq!(
        claims,
        &json!({}),
        "a claim is left held after a1's release"
    );
}

#[test]
fn host_an_overflow_in_an_expiry_batch_withdraws_before_the_next_release_can_grant() {
    let (kit, a2) = expiry_then_release_with_a_replaying_waiter(true);
    no_batch_was_lost(&kit);
    assert_eq!(close_of(&kit, a2), Some((1013, "replay buffer full")));
    withdrawn_before_grant(&kit, a2);
}

#[test]
fn host_a_failed_send_during_an_expiry_commit_withdraws_before_the_next_release_can_grant() {
    let (kit, a2) = expiry_then_release_with_a_replaying_waiter(false);
    no_batch_was_lost(&kit);
    assert_eq!(close_of(&kit, a2), Some((1011, "send failed")));
    withdrawn_before_grant(&kit, a2);

    let history = kit.history();
    let closed_at = history
        .iter()
        .position(|o| matches!(o, Output::Close { sock, .. } if *sock == a2))
        .expect("a2's socket was closed");
    let watched_at = history
        .iter()
        .position(|o| matches!(o, Output::ReadEvents { sock, .. } if *sock == a2))
        .expect("a2's replay began");
    let commit_at = history[..closed_at]
        .iter()
        .rposition(|o| matches!(o, Output::Commit { .. }))
        .expect("a commit was asked before a2 was closed");
    let expired_at = history
        .iter()
        .position(|o| {
            matches!(
                o,
                Output::Send {
                    msg: ServerMsg::LeaseExpired { .. },
                    ..
                }
            )
        })
        .expect("the expiry commit's release was sent");
    assert!(
        watched_at < commit_at,
        "the expiry commit was asked after a2's replay began"
    );
    assert!(
        closed_at < expired_at,
        "setup premise (R42): a2 was closed while the expiry commit was out, before its release"
    );
}

#[test]
fn host_two_replays_that_overflow_in_one_release_are_both_withdrawn() {
    let mut kit = kit();
    let (_a1, a2) = a2_waits_behind_a1(&mut kit);
    let a3 = welcomed(&mut kit, "a3");
    kit.send(a3, &waiting_claim(3, &["x.rs"]));
    kit.settle();
    kit.send(a2, &ClientMsg::Watch { from_seq: 0 });
    kit.send(a3, &ClientMsg::Watch { from_seq: 0 });
    let held = held_events(100, REPLAY_BUFFER_EVENTS + 1);
    let committed = Pending::new(BatchId(99), Vec::new(), held, None).commit();
    let mut out = Vec::new();
    kit.host.release(kit.now_ms(), committed, &mut out);
    kit.host.drain(&mut out);
    assert_eq!(commits_in(&out), 1, "one withdrawal at a time");
    kit.execute(out);
    kit.settle();

    no_batch_was_lost(&kit);
    assert!(
        !queued(&kit, "a2") && !queued(&kit, "a3"),
        "both are withdrawn"
    );
}

#[test]
fn host_a_replay_buffer_overflow_is_logged_with_the_agent_and_the_bound() {
    let mut kit = kit();
    seed_log(&mut kit, 3);
    let watcher = kit.open("w7");
    kit.send(watcher, &ClientMsg::Watch { from_seq: 0 });
    let committed = Pending::new(
        BatchId(99),
        Vec::new(),
        held_events(3, REPLAY_BUFFER_EVENTS + 1),
        None,
    )
    .commit();
    let mut out = Vec::new();
    kit.host.release(kit.now_ms(), committed, &mut out);
    kit.execute(out);
    let line = kit
        .logs()
        .iter()
        .find(|line| line.contains("replay buffer"));
    let line = line.expect("the overflow is logged");
    assert!(line.contains("repo-1"), "{line}");
    assert!(line.contains("agent=w7"), "{line}");
    assert!(line.contains(&REPLAY_BUFFER_EVENTS.to_string()), "{line}");
}

#[test]
fn host_a_replay_buffer_of_exactly_the_bound_stays_open() {
    let mut kit = kit();
    seed_log(&mut kit, 3);
    let watcher = kit.open("w");
    kit.send(watcher, &ClientMsg::Watch { from_seq: 0 });
    let held = held_events(3, REPLAY_BUFFER_EVENTS);
    let committed = Pending::new(BatchId(99), Vec::new(), held, None).commit();
    let mut out = Vec::new();
    kit.host.release(kit.now_ms(), committed, &mut out);
    kit.execute(out);
    assert_eq!(kit.closed(watcher), None);
    kit.settle();
    assert_eq!(kit.closed(watcher), None);
    let wanted: Vec<u64> = (0..3 + REPLAY_BUFFER_EVENTS as u64).collect();
    assert_eq!(replayed_seqs(&kit, watcher), wanted);
}

/// Out of the contract's order on purpose: the hello's commit is answered before the page asked
/// ahead of it, so `last_sent` is still empty and only `from_seq` keeps seq 3 out of the buffer. In
/// the contract's order a page has been sent, or the replay has ended, by then, and `owed` alone
/// does it; this pins the check for an adapter outside the contract. The core's `Loaded` answer
/// also comes before the page here.
#[test]
fn host_live_events_below_the_start_of_a_replay_are_never_buffered() {
    let mut kit = kit();
    seed_log(&mut kit, 3);
    let watcher = kit.open("w");
    let other = kit.open("a2");
    let now_ms = kit.now_ms();
    let watch = serde_json::to_string(&ClientMsg::Watch { from_seq: 10 }).unwrap();
    let outputs = kit.host.step(Input::Frame {
        now_ms,
        sock: watcher,
        text: watch,
    });
    kit.execute(without_reads(outputs));
    kit.send(other, &hello("a2"));
    deliver_until_welcome(&mut kit, other);
    let outputs = kit.host.step(Input::ReplayPage {
        now_ms,
        sock: watcher,
        events: Vec::new(),
        done: false,
    });
    kit.execute(without_reads(outputs));
    kit.settle();
    assert!(
        replayed_seqs(&kit, watcher).is_empty(),
        "nothing below the replay's start is buffered for the watcher"
    );
}

#[test]
fn host_a_job_run_while_the_gate_is_closed_waits_for_it() {
    let mut kit = kit();
    welcomed(&mut kit, "a1");
    let pending = Pending::new(BatchId(99), Vec::new(), held_events(100, 0), None);
    kit.host.gate = super::Gate::Committing(Box::new(pending));
    let mut out = Vec::new();
    kit.host.run(super::Job::Poke, &mut out);
    assert_eq!(commits_in(&out), 0, "no second commit while one is out");
    assert!(matches!(kit.host.gate, super::Gate::Committing(_)));

    assert_eq!(kit.host.deferred.len(), 1);
    let now_ms = kit.now_ms();
    let mark = kit.history().len();
    kit.input(Input::Committed {
        now_ms,
        batch: BatchId(99),
    });
    assert_eq!(
        commits_since(&kit, mark).len(),
        1,
        "the poke ran once the gate opened"
    );
    kit.settle();
    no_batch_was_lost(&kit);
}

#[test]
fn host_a_watch_and_hello_queued_behind_a_load_keep_the_hello_after_the_replay() {
    let mut kit = kit();
    seed_log(&mut kit, 150);
    let busy = kit.open("a2");
    let watcher = kit.open("w");
    kit.send(busy, &hello("a2"));
    kit.send(watcher, &ClientMsg::Watch { from_seq: 0 });
    kit.send(watcher, &hello("w"));
    kit.settle();

    let received = kit.received(watcher);
    let welcome = received.iter().position(is_welcome).expect("a welcome");
    assert!(welcome >= 150, "the welcome follows every replayed event");
    let seqs = event_seqs(received);
    assert_eq!(seqs, (0..=151).collect::<Vec<_>>(), "each event once");
}

#[test]
fn host_a_second_watch_queued_behind_a_load_does_not_restart_the_replay() {
    let mut kit = kit();
    seed_log(&mut kit, 150);
    let busy = kit.open("a2");
    let watcher = kit.open("w");
    kit.send(busy, &hello("a2"));
    kit.send(watcher, &ClientMsg::Watch { from_seq: 0 });
    kit.send(watcher, &ClientMsg::Watch { from_seq: 0 });
    kit.settle();

    let seqs = event_seqs(kit.received(watcher));
    assert_eq!(seqs, (0..=150).collect::<Vec<_>>(), "each event once");
    let (_, code, message) = error_of(kit.received(watcher).last().unwrap());
    assert_eq!(code, ErrorCode::Malformed);
    assert_eq!(message, "this socket is already watching");
    let failed = kit
        .logs()
        .iter()
        .find(|l| l.contains("replay events failed"));
    assert_eq!(failed, None);
}

#[test]
fn host_the_frames_a_replaying_socket_queued_keep_their_order() {
    let mut kit = kit();
    seed_log(&mut kit, 150);
    let busy = kit.open("a2");
    let watcher = kit.open("w");
    kit.send(busy, &hello("a2"));
    kit.send(watcher, &ClientMsg::Watch { from_seq: 0 });
    kit.send(watcher, &hello("w"));
    kit.send(watcher, &ClientMsg::Watch { from_seq: 0 });
    kit.settle();

    let received = kit.received(watcher);
    assert!(received.iter().any(is_welcome));
    let (_, code, _) = error_of(received.last().unwrap());
    assert_eq!(
        code,
        ErrorCode::Malformed,
        "the second watch is refused after the welcome"
    );
}

#[test]
fn host_a_grant_that_fails_to_send_keeps_the_claim_until_its_lease_lapses() {
    let mut kit = kit();
    let first = welcomed(&mut kit, "a1");
    kit.fail_sends_to(first);
    kit.send(first, &claim(1, "x.rs", "s"));
    kit.settle();
    assert_eq!(close_of(&kit, first), Some((1011, "send failed")));
    assert!(
        state(&kit).to_string().contains("x.rs"),
        "the claim is kept"
    );

    let second = welcomed(&mut kit, "a2");
    kit.send(second, &claim(2, "x.rs", "t"));
    kit.settle();
    assert!(
        matches!(kit.received(second).last(), Some(ServerMsg::Denied { .. })),
        "the scope stays held within the lease"
    );

    kit.advance(shell::LEASE_MS + 1);
    kit.send(second, &claim(3, "x.rs", "t"));
    kit.settle();
    assert!(
        matches!(kit.received(second).last(), Some(ServerMsg::Granted { .. })),
        "the scope is free within one lease"
    );

    let back = welcomed(&mut kit, "a1");
    kit.send(
        back,
        &ClientMsg::Release {
            claim: ClaimId(1),
            fence: Fence(1),
            req: Some(RequestId(4)),
        },
    );
    kit.settle();
    let (_, code, _) = error_of(kit.received(back).last().unwrap());
    assert_eq!(code, ErrorCode::StaleFence, "the old fence is refused");
}

// ---------- Errors name the repo and the operation (R46) ----------

type Scenario = (&'static str, fn() -> Testkit);

fn lander_call(request: Request) -> Call {
    Call {
        id: CallId(41),
        dispatch_id: DispatchId(1),
        request,
        deadline_ms: 0,
    }
}

/// An answer to a call whose request the host has no state for: it stays in the table, so the
/// answer reaches `run_answer`.
fn answered_without_state(request: Request) -> Testkit {
    let mut kit = kit();
    welcomed(&mut kit, "a1");
    let call = lander_call(request);
    let id = call.id;
    kit.host.calls.insert(id, call);
    kit.reply(id, CallAnswer::Unknown);
    kit.settle();
    kit
}

fn unknown_socket_input(input: fn(u64, SocketId) -> Input) -> Testkit {
    let mut kit = kit();
    let now_ms = kit.now_ms();
    kit.input(input(now_ms, SocketId(99)));
    kit
}

/// A step that cannot be stored because it is refused for size, which no step without a sender
/// reaches today: `commit_unsent` must still say what failed.
fn refused_expiry() -> Testkit {
    let mut kit = kit();
    welcomed(&mut kit, "a1");
    kit.host.now_ms = kit.now_ms();
    let mut out = Vec::new();
    kit.host.commit_unsent(
        "expire leases",
        Ok(Prepared::Refused),
        Vec::new(),
        None,
        &mut out,
    );
    kit.execute(out);
    kit
}

fn a_step_that_cannot_be_applied() -> Testkit {
    let mut kit = kit();
    welcomed(&mut kit, "a1");
    kit.host.waking = true;
    kit.host.now_ms = kit.now_ms();
    let failed = Err(ApplyError {
        operation: "apply",
        cause: "core is not loaded".to_string(),
    });
    let mut out = Vec::new();
    kit.host.skip(failed, WakeStep::Verification, &mut out);
    kit.execute(out);
    kit
}

fn the_error_paths() -> Vec<Scenario> {
    vec![
        ("handle frame", || {
            let mut kit = kit();
            kit.send(SocketId(99), &ClientMsg::Heartbeat);
            kit
        }),
        ("handle close", || {
            unknown_socket_input(|now_ms, sock| Input::Closed { now_ms, sock })
        }),
        ("handle send failure", || {
            unknown_socket_input(|now_ms, sock| Input::SendFailed { now_ms, sock })
        }),
        ("send to a socket", || {
            let mut kit = kit();
            let sock = welcomed(&mut kit, "a1");
            kit.fail_sends_to(sock);
            kit.send(sock, &claim(1, "x.rs", "s"));
            kit.settle();
            kit
        }),
        ("load state", || {
            let mut kit = kit();
            kit.seed("core", r#"{"claims":"intent-text""#.to_string());
            welcomed(&mut kit, "a1");
            kit
        }),
        ("store state", || {
            let mut kit = kit();
            kit.seed("core", core_json_of_size(HARD_ENTRY_BYTES + 1));
            welcomed(&mut kit, "a1");
            kit
        }),
        ("persist state and events", || {
            let mut kit = kit();
            let sock = kit.open("a1");
            kit.fail_next_commit();
            kit.send(sock, &hello("a1"));
            kit.settle();
            kit
        }),
    ]
}

fn the_call_and_commit_error_paths() -> Vec<Scenario> {
    vec![
        ("commit", || {
            let mut kit = kit();
            let now_ms = kit.now_ms();
            kit.input(Input::Committed {
                now_ms,
                batch: BatchId(77),
            });
            kit.input(Input::CommitFailed {
                now_ms,
                batch: BatchId(77),
            });
            kit
        }),
        ("deliver", || release_with(mixed_outbound()).0),
        ("apply call answer", || {
            let mut kit = kit();
            kit.reply(CallId(42), CallAnswer::Unknown);
            kit
        }),
        ("lander reconcile call", || {
            let head = CommitId("a".into());
            answered_without_state(Request::Reconcile { head })
        }),
        ("apply trunk head", || {
            answered_without_state(Request::ReadHead {
                submitted: Vec::new(),
            })
        }),
        ("head call", || {
            let mut kit = kit();
            welcomed(&mut kit, "a1");
            let call = head_read_outstanding(&mut kit);
            kit.reply(call.id, CallAnswer::Unknown);
            kit.settle();
            kit
        }),
        ("lander merge call", || {
            let mut kit = kit();
            submitted(&mut kit);
            wake(&mut kit);
            kit.reply(CallId(1), CallAnswer::Unknown);
            kit.settle();
            kit
        }),
        ("lander trial call", || {
            let (mut kit, _, call) = trial_outstanding();
            kit.reply(call.id, CallAnswer::Unknown);
            kit.settle();
            kit
        }),
        ("replay events", || {
            let mut kit = kit();
            let now_ms = kit.now_ms();
            kit.input(Input::ReplayPage {
                now_ms,
                sock: SocketId(0),
                events: Vec::new(),
                done: true,
            });
            kit
        }),
        ("expire leases", refused_expiry),
        ("apply", a_step_that_cannot_be_applied),
    ]
}

#[test]
fn host_an_error_names_the_repo_and_the_failed_operation() {
    let paths = the_error_paths();
    for (operation, scenario) in paths.into_iter().chain(the_call_and_commit_error_paths()) {
        let kit = scenario();
        let named = format!("coordinator repo-1: {operation} failed: ");
        let lines = kit.logs();
        assert!(
            lines.iter().any(|line| line.starts_with(&named)),
            "{operation}: no line starts {named:?} in {lines:?}"
        );
        for line in lines {
            assert!(
                line.starts_with("coordinator repo-1: "),
                "{operation}: {line}"
            );
        }
    }
}

#[test]
fn host_a_refusal_and_a_bad_deployment_list_name_the_repo() {
    let mut soft = kit();
    soft.seed("core", core_json_of_size(SOFT_ENTRY_BYTES - 30_000));
    let sock = welcomed(&mut soft, "a1");
    soft.send(sock, &claim(7, "big.rs", &"y".repeat(60_000)));
    assert_eq!(
        soft.logs(),
        [format!("coordinator repo-1: {STATE_LIMIT_MESSAGE}")]
    );

    let mut bad = Testkit::new(HostConfig {
        reviewers: Some("ana, not valid".to_string()),
        sensitive: Some("a/, /abs".to_string()),
        ..config()
    });
    welcomed(&mut bad, "a1");
    assert_eq!(bad.logs().len(), 2);
    for line in bad.logs() {
        assert!(line.starts_with("coordinator repo-1: "), "{line}");
    }
}

// ---------- The stored size (R50) ----------

#[test]
fn host_the_stored_size_is_set_on_the_first_load_only() {
    let mut kit = kit();
    kit.seed("core", core_json_of_size(SOFT_ENTRY_BYTES - 30_000));
    let sock = welcomed(&mut kit, "a1");
    let mut padded = kit.stored_state().expect("a stored state").to_string();
    padded.push_str(&" ".repeat(400_000));
    let now_ms = kit.now_ms();
    kit.input(Input::Loaded {
        now_ms,
        stored: Some(padded),
    });
    kit.settle();

    kit.send(sock, &claim(7, "big.rs", &"y".repeat(60_000)));
    let ServerMsg::Error { message, .. } = kit.received(sock).last().unwrap() else {
        panic!("the claim is refused");
    };
    assert_eq!(
        message, STATE_LIMIT_MESSAGE,
        "the size is the one written, not the padded one a second load read"
    );
}

/// Every failed send is logged (R31): one line for each of the `lines` sends of the page.
fn assert_failed_sends_logged(kit: &Testkit, lines: usize) {
    let logs = kit.logs();
    assert_eq!(logs.len(), lines, "{logs:?}");
    for line in logs {
        assert!(line.contains("send to a socket failed"), "{line}");
    }
}

#[test]
fn host_a_failed_send_during_a_replay_ends_it_unmarked_and_closes_the_socket() {
    let mut kit = kit();
    seed_log(&mut kit, 250);
    let watcher = kit.open("w");
    let other = kit.open("a2");
    kit.fail_sends_to(watcher);
    let mark = kit.history().len();
    kit.send(watcher, &ClientMsg::Watch { from_seq: 0 });
    kit.send(other, &hello("a2"));
    kit.settle();

    assert_eq!(
        reads_since(&kit, mark).len(),
        2,
        "no page is read after the failure"
    );
    assert!(
        kit.logs()
            .iter()
            .all(|line| !line.contains("replay events failed")),
        "the page still out when the replay ended is dropped silently: {:?}",
        kit.logs().last()
    );
    assert_failed_sends_logged(&kit, shell::REPLAY_PAGE);
    assert_eq!(count(&kit, "Close"), 1, "closed once");
    assert_eq!(close_of(&kit, watcher), Some((1011, "send failed")));
    assert_eq!(
        kit.session(watcher).unwrap().watch_from,
        None,
        "never marked"
    );
    assert!(
        kit.received(other).iter().any(is_welcome),
        "the queued hello runs once the replay ends"
    );
}

#[test]
fn host_a_core_slot_takes_its_stored_size_from_the_first_load_only() {
    let mut json = core_json_of_size(SOFT_ENTRY_BYTES + 3_000);
    json.push_str(&" ".repeat(100_000));
    let first = shell::load_core(Some(&json), None, None, Vec::new(), Vec::new()).unwrap();
    let second = shell::load_core(None, Some("test"), None, Vec::new(), Vec::new()).unwrap();
    let waits = Waits {
        merging: false,
        verifying: false,
    };
    let agent = AgentId("a1".to_string());
    let mut slot = CoreSlot::default();
    slot.install(first, Some(&json));
    slot.install(second, None);

    let prepared = slot.apply(Work::Content, waits, NOW_MS, |core| {
        core.handle(&agent, claim(1, "a.rs", "small"), NOW_MS)
    });
    assert!(
        matches!(prepared, Ok(Prepared::Ready(_))),
        "the size is the first load's, which is larger than the state after a small claim"
    );
}

#[test]
fn host_a_watch_on_a_closed_socket_stops_at_the_first_failed_send() {
    let mut kit = kit();
    seed_log(&mut kit, 250);
    let sock = kit.open("a1");
    kit.send(sock, &hello("someone-else"));
    assert_eq!(close_of(&kit, sock), Some((1008, "identity mismatch")));
    kit.fail_sends_to(sock);
    let mark = kit.history().len();
    kit.send(sock, &ClientMsg::Watch { from_seq: 0 });
    kit.settle();

    assert_eq!(
        reads_since(&kit, mark).len(),
        2,
        "no page is read after the failure"
    );
    assert!(
        kit.logs()
            .iter()
            .all(|line| !line.contains("replay events failed")),
        "the page still out when the replay ended is dropped silently: {:?}",
        kit.logs().last()
    );
    assert_failed_sends_logged(&kit, shell::REPLAY_PAGE);
    assert_eq!(kit.session(sock).unwrap().watch_from, None, "never marked");
}

#[test]
fn host_a_watch_on_a_closed_socket_is_not_logged_as_a_failed_read() {
    let mut kit = kit();
    seed_log(&mut kit, 3);
    let sock = kit.open("a1");
    kit.send(sock, &hello("someone-else"));
    kit.send(sock, &ClientMsg::Watch { from_seq: 0 });
    let now_ms = kit.now_ms();
    let mark = kit.history().len();
    kit.input(Input::ReplayPage {
        now_ms,
        sock,
        events: Vec::new(),
        done: true,
    });
    assert!(kit
        .logs()
        .iter()
        .all(|l| !l.contains("replay events failed")));
    assert_eq!(
        labels_since(&kit, mark),
        Vec::<&str>::new(),
        "nothing more is done"
    );
    assert_eq!(close_of(&kit, sock), Some((1008, "identity mismatch")));
}

#[test]
fn host_a_failed_read_log_line_names_the_agent() {
    let mut kit = kit();
    seed_log(&mut kit, 3);
    let watcher = kit.open("w9");
    kit.send(watcher, &ClientMsg::Watch { from_seq: 0 });
    let now_ms = kit.now_ms();
    kit.input(Input::ReplayPage {
        now_ms,
        sock: watcher,
        events: Vec::new(),
        done: true,
    });
    let line = kit
        .logs()
        .iter()
        .find(|l| l.contains("replay events failed"));
    assert!(
        line.is_some_and(|l| l.contains("agent=w9")),
        "{:?}",
        kit.logs()
    );
}

#[test]
fn host_another_sockets_failed_send_is_handled_during_a_replay() {
    let mut kit = kit();
    seed_log(&mut kit, 250);
    let watcher = kit.open("w");
    let other = welcomed(&mut kit, "a2");
    kit.send(watcher, &ClientMsg::Watch { from_seq: 0 });
    let logged = kit.logs().len();
    let now_ms = kit.now_ms();
    kit.input(Input::SendFailed {
        now_ms,
        sock: other,
    });
    assert_eq!(kit.logs().len(), logged + 1, "handled during the replay");
    assert_eq!(close_of(&kit, other), Some((1011, "send failed")));

    kit.settle();
    assert_eq!(kit.logs().len(), logged + 1);
    assert_eq!(
        event_seqs(kit.received(watcher)).len(),
        251,
        "the replay was whole: the log and the hello's event"
    );
}

#[test]
fn host_a_watch_started_again_after_a_failed_replay_gets_its_own_pages() {
    let mut kit = kit();
    seed_log(&mut kit, 250);
    let sock = kit.open("w");
    kit.fail_sends_to(sock);
    kit.send(sock, &ClientMsg::Watch { from_seq: 0 });
    kit.settle();
    assert_eq!(kit.session(sock).unwrap().watch_from, None);

    kit.restore_sends_to(sock);
    kit.send(sock, &ClientMsg::Watch { from_seq: 0 });
    kit.settle();
    assert_eq!(event_seqs(kit.received(sock)).len(), 250);
    assert_eq!(kit.session(sock).unwrap().watch_from, Some(0));
}

#[test]
fn host_a_failed_last_page_marks_the_watcher_before_its_socket_is_closed() {
    let mut kit = kit();
    seed_log(&mut kit, 30);
    let watcher = kit.open("w");
    kit.fail_sends_to(watcher);
    kit.send(watcher, &ClientMsg::Watch { from_seq: 0 });
    kit.settle();

    assert_eq!(
        kit.session(watcher).unwrap().watch_from,
        Some(0),
        "marked first"
    );
    assert_eq!(close_of(&kit, watcher), Some((1011, "send failed")));
    assert_eq!(count(&kit, "Close"), 1, "closed once");
    assert_failed_sends_logged(&kit, 30);

    let before = kit.history().len();
    welcomed(&mut kit, "a2");
    let to_watcher = kit.history()[before..]
        .iter()
        .filter(|output| matches!(output, Output::Send { sock, .. } if *sock == watcher))
        .count();
    assert_eq!(
        to_watcher, 1,
        "a closed watcher is still planned for until it is reported closed"
    );
}

#[test]
fn host_a_replay_ends_before_the_failed_socket_is_withdrawn() {
    let mut kit = kit();
    let (_, a2) = a2_waits_behind_a1(&mut kit);
    seed_log(&mut kit, 150);
    kit.fail_sends_to(a2);
    kit.send(a2, &ClientMsg::Watch { from_seq: 0 });
    kit.settle();

    assert!(
        !queued(&kit, "a2"),
        "the dead socket's request is withdrawn"
    );
    assert!(
        kit.logs()
            .iter()
            .all(|line| !line.contains("replay events failed")),
        "the page still out is dropped silently: {:?}",
        kit.logs()
    );
    assert_eq!(kit.session(a2).unwrap().watch_from, None, "never marked");
}

#[test]
fn host_a_restart_with_a_hello_adopted_head_reads_main_at_its_first_wake_and_not_before() {
    let mut kit = kit();
    welcomed(&mut kit, "a1");
    wake(&mut kit);
    assert!(kit.calls().is_empty(), "no restart yet, no read");
    kit.restart();
    wake(&mut kit);
    let call = kit
        .calls()
        .last()
        .expect("the restored state asks for the head");
    assert!(matches!(call.request, Request::ReadHead { .. }), "{call:?}");
    let id = call.id;
    kit.reply(
        id,
        CallAnswer::Head {
            main: Some(CommitId("xyz".into())),
            landed: Vec::new(),
        },
    );
    kit.settle();
    assert_eq!(
        state(&kit)["head"],
        json!("xyz"),
        "main's head replaces the hello's"
    );
    assert_eq!(state(&kit)["head_from_hello"], json!(null));
    assert_eq!(kit.wake(), None, "and nothing more is owed");
}

#[test]
fn host_an_empty_done_page_nobody_waits_for_closes_nothing() {
    let mut kit = kit();
    let a1 = welcomed(&mut kit, "a1");
    let now_ms = kit.now_ms();
    let mark = kit.history().len();
    kit.input(Input::ReplayPage {
        now_ms,
        sock: a1,
        events: Vec::new(),
        done: true,
    });
    assert_eq!(labels_since(&kit, mark), ["Log"]);
    assert_eq!(
        close_of(&kit, a1),
        None,
        "an open socket with no replay stays open"
    );
    let line = kit.logs().last().unwrap();
    assert!(line.contains("no replay waits for this page"), "{line}");
}

#[test]
fn host_a_land_gone_missing_at_the_cap_is_not_a_prepare_waiting_there() {
    let mut kit = kit();
    doubt_with_later_lands(&mut kit, 4);
    let prepare = prepare_after_a_resent_land(&mut kit);
    kit.reply(prepare.id, CallAnswer::Unknown);
    kit.settle();
    assert_eq!(
        cap_warnings(&kit),
        Vec::<String>::new(),
        "a Prepare with no answer is not a head turned away"
    );
    kit.advance(90_000);
    wake(&mut kit);
    let prepare = merge_call_out(&kit);
    let sixth = CallAnswer::Prepared {
        base: CommitId("old".into()),
        head: CommitId("x1".into()),
    };
    kit.reply(prepare.id, sixth);
    kit.settle();
    assert_eq!(cap_warnings(&kit).len(), 1, "a sixth head waits and warns");
}
