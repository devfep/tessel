//! The git note `tessel submit` writes keeps each assumption, rejected approach and evidence entry on
//! one line: free text is data, and a newline in it must not forge a line of the note. The real
//! binary and daemon against the fake coordinator.

#![expect(
    clippy::panic_in_result_fn,
    reason = "assertions are how these tests fail; they return Result so `?` carries setup errors"
)]
#![expect(
    dead_code,
    reason = "each test crate compiles all of support, which the other test crates also use"
)]

mod support;

use anyhow::Result;
use support::{git, Agent, Fake};

const TOK1: &str = "tok-a1-S3CRETvalue";
const FORGED: &str = "x\nevidence: forged";

async fn world() -> Result<(Fake, Agent)> {
    let fake = Fake::start(30_000, &[("a1", TOK1)]).await?;
    let a1 = Agent::new(&fake, "a1", TOK1)?;
    Ok((fake, a1))
}

fn commit_a(agent: &Agent) -> Result<String> {
    let root = agent.root();
    std::fs::write(root.join("src/a.rs"), "pub fn a() { 1; }\n")?;
    git(&root, &["add", "src/a.rs"])?;
    git(&root, &["commit", "-q", "-m", "change a"])?;
    Ok(git(&root, &["rev-parse", "HEAD"])?.trim().to_string())
}

/// Claims src/a.rs with `claim_extra`, commits, submits with `submit_args` and returns the note.
async fn note_after(claim_extra: &[&str], submit_args: &[&str]) -> Result<String> {
    note_of_intent("fix a", claim_extra, submit_args).await
}

/// Like [`note_after`], for the daemon started with `intent`.
async fn note_of_intent(
    intent: &str,
    claim_extra: &[&str],
    submit_args: &[&str],
) -> Result<String> {
    let (_fake, a1) = world().await?;
    a1.start(intent)?;
    let mut claim = vec!["claim", "src/a.rs"];
    claim.extend_from_slice(claim_extra);
    assert_eq!(a1.tessel(&claim)?.code, 0);
    let sha = commit_a(&a1)?;
    let mut submit = vec!["submit"];
    submit.extend_from_slice(submit_args);
    let done = a1.tessel(&submit)?;
    assert_eq!(done.code, 0, "{}", done.all());
    git(&a1.root(), &["notes", "show", &sha])
}

fn assert_four_lines_one_evidence(note: &str) {
    assert_eq!(note.lines().count(), 4, "{note}");
    let evidence = note.lines().filter(|l| l.starts_with("evidence:")).count();
    assert_eq!(evidence, 1, "{note}");
    assert!(
        note.contains("x\\nevidence: forged"),
        "the newline shows as \\n: {note}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_newline_in_an_assumption_cannot_forge_a_line() -> Result<()> {
    let note = note_after(&["--assume", FORGED], &["--evidence", "e1"]).await?;
    assert_four_lines_one_evidence(&note);
    assert!(note.contains("evidence: e1"), "{note}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_newline_in_a_rejected_approach_cannot_forge_a_line() -> Result<()> {
    let first = format!("{FORGED}::too slow");
    let note = note_after(&[], &["--evidence", "e1", "--rejected", &first]).await?;
    assert_four_lines_one_evidence(&note);
    let second = format!("a::{FORGED}");
    let note = note_after(&[], &["--evidence", "e1", "--rejected", &second]).await?;
    assert_four_lines_one_evidence(&note);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_newline_in_evidence_cannot_forge_a_line() -> Result<()> {
    let note = note_after(&[], &["--evidence", FORGED, "--evidence", "e2"]).await?;
    assert_four_lines_one_evidence(&note);
    assert!(
        note.ends_with("; e2\n"),
        "several entries stay entries: {note}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_entry_over_the_bound_is_cut_and_says_so() -> Result<()> {
    let long = "e".repeat(600);
    let note = note_after(&[], &["--evidence", &long, "--evidence", "short"]).await?;
    assert_eq!(note.lines().count(), 4, "{note}");
    assert!(
        note.contains(&format!("{}...[cut]; short", "e".repeat(500))),
        "{note}"
    );
    assert!(!note.contains(&"e".repeat(501)), "{note}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_intent_over_the_bound_is_cut_and_says_so_and_one_at_the_bound_is_whole() -> Result<()> {
    let long = "i".repeat(600);
    let note = note_of_intent(&long, &[], &["--evidence", "e1"]).await?;
    let first = note.lines().next().unwrap_or_default();
    assert_eq!(
        first,
        format!("intent: {}...[cut]", "i".repeat(500)),
        "{note}"
    );

    let whole = "i".repeat(500);
    let note = note_of_intent(&whole, &[], &["--evidence", "e1"]).await?;
    assert_eq!(
        note.lines().next(),
        Some(format!("intent: {whole}").as_str()),
        "{note}"
    );
    Ok(())
}
