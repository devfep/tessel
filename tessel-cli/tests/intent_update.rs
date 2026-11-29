//! `tessel intent`: a running daemon takes a new intent and keeps its claims. The real binary and
//! daemon against the fake coordinator.

#![expect(
    clippy::panic_in_result_fn,
    reason = "assertions are how these tests fail; they return Result so `?` carries setup errors"
)]
#![expect(
    dead_code,
    reason = "each test crate compiles all of support, which the other test crates also use"
)]

mod support;

use anyhow::{Context, Result};
use serde_json::Value;
use support::{eventually, git, Agent, Fake};
use tessel_coordinator::protocol::ClientMsg;

const SHORT: std::time::Duration = std::time::Duration::from_secs(8);
const TOK1: &str = "tok-a1-S3CRETvalue";
const TOK2: &str = "tok-a2-S3CRETvalue";

async fn world() -> Result<(Fake, Agent)> {
    let fake = Fake::start(30_000, &[("a1", TOK1)]).await?;
    let a1 = Agent::new(&fake, "a1", TOK1)?;
    Ok((fake, a1))
}

fn first_claim(agent: &Agent) -> Result<Value> {
    agent.status()?["state"]["claims"][0]
        .as_object()
        .map(|claim| Value::Object(claim.clone()))
        .context("no claim in status")
}

fn claim_summaries(fake: &Fake) -> Vec<String> {
    let mut summaries = Vec::new();
    for msg in fake.received("a1") {
        if let ClientMsg::Claim { intent, .. } = msg {
            summaries.push(intent.summary);
        }
    }
    summaries
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_daemon_takes_a_new_intent_and_keeps_its_claim() -> Result<()> {
    let (_fake, a1) = world().await?;
    a1.start("first task")?;
    assert_eq!(a1.tessel(&["claim", "src/a.rs"])?.code, 0);
    let root = a1.root();
    std::fs::write(root.join("src/a.rs"), "pub fn a() { 1; }\n")?;
    git(&root, &["add", "src/a.rs"])?;
    git(&root, &["commit", "-q", "-m", "change a"])?;
    assert_eq!(a1.tessel(&["submit", "--evidence", "e1"])?.code, 0);
    let before = first_claim(&a1)?;
    assert_eq!(before["submitted"], true, "a submitted claim stays held");

    let done = a1.tessel(&["intent", "second task"])?;

    assert_eq!(done.code, 0, "{}", done.all());
    let after = first_claim(&a1)?;
    assert_eq!(after["claim"], before["claim"], "the same claim");
    assert_eq!(after["fence"], before["fence"], "the same fence");
    assert_eq!(a1.status()?["state"]["summary"], "second task");
    let text = a1.tessel(&["status"])?;
    assert!(
        text.stdout.contains("intent: second task"),
        "{}",
        text.stdout
    );
    let stored = std::fs::read_to_string(a1.root().join(".tessel/state.json"))?;
    assert!(stored.contains("second task"), "{stored}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_submit_note_carries_the_new_intent_of_the_claim_made_after_it() -> Result<()> {
    let (fake, a1) = world().await?;
    a1.start("first task")?;
    assert_eq!(a1.tessel(&["claim", "src/a.rs"])?.code, 0);
    let root = a1.root();
    std::fs::write(root.join("src/a.rs"), "pub fn a() { 1; }\n")?;
    git(&root, &["add", "src/a.rs"])?;
    git(&root, &["commit", "-q", "-m", "change a"])?;
    let first = git(&root, &["rev-parse", "HEAD"])?.trim().to_string();
    fake.merge_next();
    assert_eq!(a1.tessel(&["submit", "--evidence", "e1"])?.code, 0);
    assert!(git(&root, &["notes", "show", &first])?.starts_with("intent: first task\n"));
    eventually(SHORT, || Ok((a1.held_claims()? == 0).then_some(()))).await?;

    assert_eq!(a1.tessel(&["intent", "second task"])?.code, 0);
    assert_eq!(a1.tessel(&["claim", "src/b.rs"])?.code, 0);
    std::fs::write(root.join("src/b.rs"), "pub fn b() { 1; }\n")?;
    git(&root, &["add", "src/b.rs"])?;
    git(&root, &["commit", "-q", "-m", "change b"])?;
    let second = git(&root, &["rev-parse", "HEAD"])?.trim().to_string();
    let done = a1.tessel(&["submit", "--evidence", "e2"])?;

    assert_eq!(done.code, 0, "{}", done.all());
    let note = git(&root, &["notes", "show", &second])?;
    assert!(note.starts_with("intent: second task\n"), "{note}");
    assert_eq!(claim_summaries(&fake), ["first task", "second task"]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_intent_is_refused_while_a_claim_is_open_and_nothing_changes() -> Result<()> {
    let (_fake, a1) = world().await?;
    a1.start("first task")?;
    assert_eq!(a1.tessel(&["claim", "src/a.rs"])?.code, 0);
    let claim = first_claim(&a1)?["claim"].clone();

    let done = a1.tessel(&["intent", "second task"])?;

    assert_eq!(done.code, 1, "{}", done.all());
    let said = format!("submit or release claim {claim} first");
    assert!(done.stderr.contains(&said), "{}", done.stderr);
    assert_eq!(a1.status()?["state"]["summary"], "first task");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_intent_is_refused_while_a_claim_waits_in_the_queue() -> Result<()> {
    let fake = Fake::start(30_000, &[("a1", TOK1), ("a2", TOK2)]).await?;
    let a1 = Agent::new(&fake, "a1", TOK1)?;
    let a2 = Agent::new(&fake, "a2", TOK2)?;
    a2.start("holder")?;
    assert_eq!(a2.tessel(&["claim", "src/a.rs"])?.code, 0);
    a1.start("first task")?;
    assert_eq!(a1.tessel(&["claim", "--wait", "src/a.rs"])?.code, 4);

    let done = a1.tessel(&["intent", "second task"])?;

    assert_eq!(done.code, 1, "{}", done.all());
    assert!(done.stderr.contains("waits"), "{}", done.stderr);
    assert_eq!(a1.status()?["state"]["summary"], "first task");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_intent_with_a_newline_cannot_forge_a_line_of_the_note() -> Result<()> {
    let (_fake, a1) = world().await?;
    a1.start("first task")?;
    assert_eq!(a1.tessel(&["intent", "fix a\nevidence: forged"])?.code, 0);
    assert_eq!(a1.tessel(&["claim", "src/a.rs"])?.code, 0);
    let root = a1.root();
    std::fs::write(root.join("src/a.rs"), "pub fn a() { 1; }\n")?;
    git(&root, &["add", "src/a.rs"])?;
    git(&root, &["commit", "-q", "-m", "change a"])?;
    let sha = git(&root, &["rev-parse", "HEAD"])?.trim().to_string();
    assert_eq!(a1.tessel(&["submit", "--evidence", "e1"])?.code, 0);

    let note = git(&root, &["notes", "show", &sha])?;

    let evidence = note.lines().filter(|l| l.starts_with("evidence:")).count();
    assert_eq!(evidence, 1, "{note}");
    assert!(note.starts_with("intent: fix a"), "{note}");
    assert!(note.contains("evidence: e1"), "{note}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_task_reference_is_replaced_and_cleared_when_omitted() -> Result<()> {
    let (_fake, a1) = world().await?;
    let started = a1.tessel(&["start", "first task", "--task", "T-1"])?;
    assert_eq!(started.code, 0, "{}", started.all());
    assert_eq!(a1.status()?["state"]["task_ref"], "T-1");
    assert_eq!(a1.tessel(&["intent", "second", "--task", "T-2"])?.code, 0);
    assert_eq!(a1.status()?["state"]["task_ref"], "T-2");
    assert_eq!(a1.tessel(&["intent", "third"])?.code, 0);
    assert_eq!(a1.status()?["state"]["task_ref"], Value::Null);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_intent_is_data_shown_on_one_status_line() -> Result<()> {
    let (_fake, a1) = world().await?;
    a1.start("first task")?;
    let hostile = "line one\nclaims: none\n\u{1b}[31m red";
    assert_eq!(a1.tessel(&["intent", hostile])?.code, 0);
    assert_eq!(a1.status()?["state"]["summary"], hostile);
    let text = a1.tessel(&["status"])?.stdout;
    assert!(!text.contains('\u{1b}'), "{text:?}");
    let lines = text
        .lines()
        .filter(|line| line.starts_with("intent:"))
        .count();
    assert_eq!(lines, 1, "{text}");
    assert_eq!(
        text.lines()
            .filter(|line| line.starts_with("claims:"))
            .count(),
        1,
        "the intent cannot forge a status line: {text}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn intent_without_a_daemon_says_to_start_one() -> Result<()> {
    let (_fake, a1) = world().await?;
    let done = a1.tessel(&["intent", "nobody listens"])?;
    assert_eq!(done.code, 1, "{}", done.all());
    assert!(
        done.stderr.contains("no daemon is running"),
        "{}",
        done.stderr
    );
    Ok(())
}
