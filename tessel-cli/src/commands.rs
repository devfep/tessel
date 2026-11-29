//! The CLI commands. Each talks to the daemon over the Unix socket, except `start` (which
//! spawns it), `daemon` (which is it) and `inbox` (which reads files).

use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, ExitCode, ExitStatus, Stdio};
use std::time::Duration;

use anyhow::{bail, Context};
use serde_json::json;
use tessel_coordinator::protocol::{uncovered, ClaimId, Mode, ScopeClaim};

use crate::config::Config;
use crate::daemon;
use crate::githook;
use crate::hook::{self, Installed};
use crate::inbox_hook;
use crate::init;
use crate::moves::{holding_now, Holding, Situation};
use crate::plan;
use crate::render::{
    needs_attention, notice_text, outcome_text, quote_untrusted, status_text, submit_text,
    uncovered_text,
};
use crate::review::{self, Decision};
use crate::rpc::{self, ClaimOutcome, ClientError, Reply, Request, SubmitOutcome};
use crate::scope;
use crate::state::{self, Connection, State};
use crate::submit;
use crate::transcript;
use crate::worktree::{Worktree, WorktreeError};
use crate::{Command, HookAction};

/// Exit code of `claim` when the coordinator denied it.
const EXIT_DENIED: u8 = 3;
/// Exit code of `claim --wait` when the request is queued.
const EXIT_QUEUED: u8 = 4;
/// Exit code of `submit` when the claim does not cover what the commit changed. Nothing is sent
/// when the CLI finds this itself; the coordinator also checks.
const EXIT_UNCOVERED: u8 = 5;
/// Exit code of `submit` when the coordinator refused it (stale fence, already submitted, ...).
const EXIT_SUBMIT_REFUSED: u8 = 6;
/// Exit code of `submit` when the coordinator holds it for human review.
const EXIT_REVIEW_REQUIRED: u8 = 7;

/// Exit code of `review` when the coordinator refused the decision (not a reviewer, the claim is
/// not awaiting review, ...).
const EXIT_REVIEW_REFUSED: u8 = 8;
/// Exit code of `review` when no refusal came but the decision is not in the event log.
const EXIT_REVIEW_UNCONFIRMED: u8 = 9;

const CALL_TIMEOUT: Duration = Duration::from_secs(30);
const START_TIMEOUT: Duration = Duration::from_secs(10);

/// What a command produced: text for stdout and stderr and the exit code. Commands return this
/// instead of printing, so `tessel mcp` can answer with it while stdout stays the transport.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub stdout: String,
    pub stderr: String,
    pub code: u8,
}

impl Report {
    fn ok(stdout: String) -> Self {
        Self {
            stdout,
            ..Self::default()
        }
    }

    fn with_code(stdout: String, code: u8) -> Self {
        Self {
            stdout,
            code,
            ..Self::default()
        }
    }

    /// Prints both streams and returns the exit code.
    fn emit(self) -> ExitCode {
        say(&self.stdout);
        complain(&self.stderr);
        ExitCode::from(self.code)
    }
}

pub async fn run(command: Command) -> anyhow::Result<ExitCode> {
    let cwd = std::env::current_dir().context("cannot read the current directory")?;
    match command {
        Command::Init(flags) => init_command(&cwd, &flags),
        Command::Start { summary, task } => Ok(start(&cwd, summary, task).await?.emit()),
        Command::Claim {
            scopes,
            mode,
            wait,
            assume,
            new,
            into,
            json,
        } => {
            let options = ClaimOptions {
                mode: mode.into(),
                wait,
                assume,
                new,
                into,
            };
            let report = if json {
                claim_json(&cwd, &scopes, options).await?
            } else {
                claim(&cwd, &scopes, options).await?
            };
            Ok(report.emit())
        }
        Command::Intent { summary, task } => Ok(intent(&cwd, summary, task).await?.emit()),
        Command::Status { json } => Ok(status(&cwd, json).await?.emit()),
        Command::Inbox { all } => Ok(inbox(&cwd, all)?.emit()),
        Command::Release { claim } => Ok(release(&cwd, claim).await?.emit()),
        Command::Submit {
            claim,
            evidence,
            rejected,
            commit,
            transcript,
        } => {
            let work = SubmitWork { commit, transcript };
            Ok(submit(&cwd, claim, &evidence, &rejected, work)
                .await?
                .emit())
        }
        Command::Review {
            claim,
            approve,
            reject: _,
            note,
        } => Ok(review(&cwd, claim, approve, note).await?.emit()),
        Command::Race { action } => Ok(crate::race::command(&cwd, action).await?.emit()),
        Command::Stop => stop(&cwd).await,
        Command::Mcp { root } => {
            crate::mcp::serve(root).await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Hook {
            action: HookAction::PreEdit { root },
        } => pre_edit(root).await,
        Command::Hook {
            action: HookAction::Inbox { root },
        } => Ok(print_hook(&inbox_hook::inbox(
            read_stdin(),
            hook_root(root).as_deref(),
        ))),
        Command::Hook {
            action: HookAction::Stop { root, wait_ms },
        } => {
            let wait = Duration::from_millis(wait_ms);
            let output = inbox_hook::stop(read_stdin(), hook_root(root).as_deref(), wait).await;
            Ok(print_hook(&output))
        }
        Command::Hook {
            action: HookAction::Install { git: false },
        } => install(&cwd),
        Command::Hook {
            action: HookAction::Install { git: true },
        } => {
            say(&githook::install(&cwd)?);
            Ok(ExitCode::SUCCESS)
        }
        Command::Hook {
            action: HookAction::Git { name, args },
        } => githook::run(&cwd, name, &args).await,
        Command::Daemon { summary, task } => {
            let worktree = Worktree::discover(&cwd)?;
            let config = load_config(&worktree)?;
            daemon::run(
                worktree,
                config,
                daemon::Args {
                    summary,
                    task_ref: task,
                },
            )
            .await?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn say(text: &str) {
    // A closed stdout (for example `| head`) is not an error worth reporting.
    let _ = std::io::stdout().write_all(text.as_bytes());
}

fn complain(text: &str) {
    let _ = std::io::stderr().write_all(text.as_bytes());
}

fn load_config(worktree: &Worktree) -> anyhow::Result<Config> {
    Ok(Config::load(&worktree.root, |name| {
        std::env::var(name).ok()
    })?)
}

/// Calls the daemon, turning "not running" into advice.
async fn call_daemon(worktree: &Worktree, request: &Request) -> anyhow::Result<Reply> {
    match rpc::call(&worktree.sock(), request, CALL_TIMEOUT).await {
        Ok(reply) => Ok(reply),
        Err(ClientError::NotRunning) => {
            bail!("no daemon is running for this worktree; run `tessel start \"<intent>\"` first")
        }
        Err(e) => Err(e.into()),
    }
}

// ---------- start ----------

/// Gives the running daemon a new intent and task reference. Its claims stay held with the
/// intent they were made with; later claims and the submit note carry the new one.
pub async fn intent(
    cwd: &Path,
    summary: String,
    task_ref: Option<String>,
) -> anyhow::Result<Report> {
    let worktree = Worktree::discover(cwd)?;
    let request = Request::Intent { summary, task_ref };
    match call_daemon(&worktree, &request).await? {
        Reply::Status { state } => Ok(Report::ok(format!(
            "intent updated; {} claim(s) stay held with the intent they were made with\n",
            state.claims.len()
        ))),
        Reply::Failed { message } => bail!(message),
        reply @ (Reply::Claim { .. }
        | Reply::Released { .. }
        | Reply::Submit { .. }
        | Reply::Stopping { .. }) => bail!("unexpected reply from the daemon: {reply:?}"),
    }
}

pub async fn start(cwd: &Path, summary: String, task: Option<String>) -> anyhow::Result<Report> {
    let worktree = Worktree::discover(cwd)?;
    load_config(&worktree)?;
    worktree.prepare_dir()?;
    if let Ok(Reply::Status { state }) =
        rpc::call(&worktree.sock(), &Request::Status, Duration::from_secs(2)).await
    {
        return Ok(Report::ok(format!(
            "daemon already running for this worktree (pid {}, agent {}, {})\n",
            state.pid,
            state.agent,
            connection_word(state.connection)
        )));
    }
    // An unreadable state file would reset the submit base to HEAD and hide earlier commits.
    if let Err(e) = State::read(&worktree) {
        bail!(
            "{e}. Not starting: a damaged state file would reset the submit base to HEAD and hide \
             commits you made earlier. Repair it, or delete .tessel/state.json yourself, which \
             resets the base to HEAD"
        );
    }
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(worktree.log_path())
        .context("cannot open daemon.log")?;
    let exe = std::env::current_exe().context("cannot locate the tessel binary")?;
    let mut daemon = Process::new(exe);
    daemon.arg("daemon").arg("--summary").arg(&summary);
    if let Some(task) = &task {
        daemon.arg("--task").arg(task);
    }
    // Its own process group, with stdio redirected to daemon.log and no controlling terminal
    // needed: a Ctrl-C at the terminal, or a tool runner killing the process group of the command
    // that ran `tessel start`, then cannot reach the daemon. The daemon never reads a terminal or
    // writes to one, so it needs no `setsid` and no extra dependency.
    let mut child = daemon
        .current_dir(&worktree.root)
        .stdin(Stdio::null())
        .stdout(log.try_clone().context("cannot share daemon.log")?)
        .stderr(log)
        .process_group(0)
        .spawn()
        .context("cannot start the daemon")?;
    await_online(&worktree, &mut child, START_TIMEOUT).await
}

/// Waits up to `timeout` for the daemon `child` to come online, and says why if it does not.
async fn await_online(
    worktree: &Worktree,
    child: &mut std::process::Child,
    timeout: Duration,
) -> anyhow::Result<Report> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut answered = None;
    loop {
        // A daemon that exits cleanly lost the lock to another one, which will come online.
        let exited = child.try_wait()?;
        if let Some(status) = exited.filter(|status| !status.success()) {
            bail!(exited_message(worktree, status));
        }
        if let Ok(Reply::Status { state }) =
            rpc::call(&worktree.sock(), &Request::Status, Duration::from_secs(1)).await
        {
            if state.connection == Connection::Online {
                return Ok(Report::ok(format!(
                    "started: agent {} is online on repo {} (pid {})\n",
                    state.agent, state.repo, state.pid
                )));
            }
            answered = Some(state);
        }
        if tokio::time::Instant::now() >= deadline {
            if let Some(status) = child.try_wait()? {
                bail!(deadline_message(worktree, status, answered.as_deref()));
            }
            let reason = match State::read(worktree) {
                Ok(Some(state)) => state.last_error.unwrap_or_else(|| "no answer yet".into()),
                Ok(None) | Err(_) => "no state written".to_string(),
            };
            bail!(
                "the daemon is running (pid {}) but not connected: {reason}",
                child.id()
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// What `start` says when its daemon has exited by the deadline.
fn deadline_message(worktree: &Worktree, status: ExitStatus, answered: Option<&State>) -> String {
    if status.success() {
        gave_way_message(worktree, answered)
    } else {
        exited_message(worktree, status)
    }
}

/// What `start` says when its daemon failed before it came online.
fn exited_message(worktree: &Worktree, status: ExitStatus) -> String {
    format!(
        "the daemon exited ({status}) before connecting; last log lines:\n{}",
        log_tail(worktree)
    )
}

/// What `start` says when its daemon exited cleanly and none came online: it gave way to a holder
/// of the worktree lock. A holder that answered `Status` is named; with no answer, only the lock.
fn gave_way_message(worktree: &Worktree, answered: Option<&State>) -> String {
    let Some(state) = answered else {
        return format!(
            "the daemon did not start: the lock {} is held by another process, and no daemon \
             answers for this worktree. Stop that process (`tessel stop` reaches only a daemon \
             that answers), then run `tessel start` again",
            worktree.lock_path().display()
        );
    };
    let error = state.last_error.as_deref().unwrap_or("no error recorded");
    format!(
        "the daemon did not start: another daemon already holds the lock for this worktree \
         (pid {}, {}): {error}. Run `tessel status` to see it, or `tessel stop` to stop it, \
         then run `tessel start` again",
        state.pid,
        connection_word(state.connection)
    )
}

fn connection_word(connection: Connection) -> &'static str {
    match connection {
        Connection::Connecting => "connecting",
        Connection::Online => "online",
        Connection::Reconnecting => "reconnecting",
        Connection::Stopped => "stopped",
    }
}

fn log_tail(worktree: &Worktree) -> String {
    let mut text = String::new();
    if let Ok(mut file) = std::fs::File::open(worktree.log_path()) {
        let _ = file.read_to_string(&mut text);
    }
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(5)..].join("\n")
}

// ---------- claim / release / stop ----------

/// What `tessel claim` was asked besides the scopes.
pub struct ClaimOptions {
    pub mode: Mode,
    pub wait: bool,
    pub assume: Vec<String>,
    pub new: bool,
    /// Add the scopes to this open claim instead of choosing one.
    pub into: Option<u64>,
}

/// What a claim command learned: the daemon's answer, what the agent asked and held, and the
/// exit code.
struct Answer {
    outcome: ClaimOutcome,
    situation: Situation,
    code: u8,
    warnings: String,
}

async fn ask_for_claim(
    cwd: &Path,
    args: &[String],
    options: ClaimOptions,
) -> anyhow::Result<Answer> {
    let ClaimOptions {
        mode,
        wait,
        assume,
        new,
        into,
    } = options;
    let worktree = Worktree::discover(cwd)?;
    let mut scopes = Vec::new();
    let mut warnings = Vec::new();
    for arg in args {
        let scope = scope::parse(arg)?;
        scope::check_exists(&worktree.root, arg, &scope, mode)?;
        if scope::has_whitespace(arg) {
            warnings.push(format!(
                "tessel: warning: scope {arg:?} contains whitespace; if it is several paths, \
                 pass each as a separate argument\n"
            ));
        }
        scopes.push(ScopeClaim { scope, mode });
    }
    let request = Request::Claim {
        scopes: scopes.clone(),
        wait,
        assumptions: assume,
        new,
        into: into.map(ClaimId),
    };
    let Reply::Claim { outcome } = call_daemon(&worktree, &request).await? else {
        bail!("the daemon answered with something unexpected");
    };
    if let Some(claim) = into {
        check_amended(&outcome, ClaimId(claim))?;
    }
    let code = match outcome {
        ClaimOutcome::Granted { .. } | ClaimOutcome::Covered => 0,
        ClaimOutcome::Denied { .. } => EXIT_DENIED,
        ClaimOutcome::Queued { .. } => EXIT_QUEUED,
        ClaimOutcome::Refused { .. } => 1,
    };
    let holding = match outcome {
        ClaimOutcome::Denied { .. } | ClaimOutcome::Refused { .. } => {
            holding_now(&worktree.sock(), CALL_TIMEOUT)
                .await
                .unwrap_or(Holding::Unknown)
        }
        ClaimOutcome::Granted { .. } | ClaimOutcome::Covered | ClaimOutcome::Queued { .. } => {
            Holding::Unknown
        }
    };
    Ok(Answer {
        outcome,
        situation: Situation {
            asked: scopes,
            holding,
        },
        code,
        warnings: warnings.concat(),
    })
}

/// A daemon started before `--into` existed ignores it and makes a plain claim. Say so instead of
/// reporting a grant the agent did not ask for.
fn check_amended(outcome: &ClaimOutcome, into: ClaimId) -> anyhow::Result<()> {
    match outcome {
        ClaimOutcome::Granted { claim, amended, .. } if claim.claim == into && *amended => Ok(()),
        ClaimOutcome::Granted { .. } => bail!(
            "the daemon made a new claim, not an amend of claim {}: it was started by an older \
             tessel and ignores --into. Release or submit your open claims, run `tessel stop` \
             (it releases open claims) and `tessel start` again, then repeat the command",
            into.0
        ),
        ClaimOutcome::Covered
        | ClaimOutcome::Denied { .. }
        | ClaimOutcome::Queued { .. }
        | ClaimOutcome::Refused { .. } => Ok(()),
    }
}

pub async fn claim(cwd: &Path, args: &[String], options: ClaimOptions) -> anyhow::Result<Report> {
    let answer = ask_for_claim(cwd, args, options).await?;
    let mut report = Report::with_code(
        outcome_text(&answer.outcome, &answer.situation),
        answer.code,
    );
    report.stderr = answer.warnings;
    Ok(report)
}

/// `claim --json`: one envelope on stdout; the exit code is the text form's.
pub async fn claim_json(
    cwd: &Path,
    args: &[String],
    options: ClaimOptions,
) -> anyhow::Result<Report> {
    let answer = ask_for_claim(cwd, args, options).await?;
    let mut report = Report::with_code(
        crate::render::claim_json(&answer.outcome, &answer.situation, answer.code),
        answer.code,
    );
    report.stderr = answer.warnings;
    Ok(report)
}

pub async fn release(cwd: &Path, claim: Option<u64>) -> anyhow::Result<Report> {
    let worktree = Worktree::discover(cwd)?;
    let request = Request::Release {
        claim: claim.map(ClaimId),
    };
    match call_daemon(&worktree, &request).await? {
        Reply::Released {
            claims,
            kept_submitted,
        } => {
            let mut text = if claims.is_empty() {
                "nothing to release\n".to_string()
            } else {
                format!("released claim(s) {}\n", id_list(&claims))
            };
            if !kept_submitted.is_empty() {
                let kept = format!(
                    "kept claim(s) {}: submitted claims stay with the coordinator until they merge \
                     or are rejected\n",
                    id_list(&kept_submitted)
                );
                text.push_str(&kept);
            }
            Ok(Report::ok(text))
        }
        Reply::Failed { message } => bail!("{message}"),
        Reply::Status { .. }
        | Reply::Claim { .. }
        | Reply::Submit { .. }
        | Reply::Stopping { .. } => {
            bail!("the daemon answered with something unexpected")
        }
    }
}

/// The work `tessel submit` hands in: the commit to merge (default `HEAD`) and a transcript file
/// to attach, relative to the working directory.
pub struct SubmitWork {
    pub commit: Option<String>,
    pub transcript: Option<PathBuf>,
}

/// Hands one claim's finished work to the coordinator for the lander. Everything that
/// can be checked here is checked before anything is sent: the evidence, the transcript, the
/// claim, the commit and that the claim covers every file the commit changed.
pub async fn submit(
    cwd: &Path,
    claim: Option<u64>,
    evidence: &[String],
    rejected: &[String],
    work: SubmitWork,
) -> anyhow::Result<Report> {
    let worktree = Worktree::discover(cwd)?;
    let mut decisions = submit::decisions(evidence, rejected)?;
    let attached = work
        .transcript
        .map(|path| transcript::prepare(&cwd.join(path)))
        .transpose()?;
    let Reply::Status { state } = call_daemon(&worktree, &Request::Status).await? else {
        bail!("the daemon answered with something unexpected");
    };
    let held = submit::pick_claim(&state, claim)?;
    let fork_commit = submit::resolve_commit(&worktree.root, work.commit.as_deref())?;
    let base = submit::diff_base(&worktree.root, &state, &fork_commit)?;
    let touched = submit::touched(&worktree.root, &base, &fork_commit)?;
    let touched = plan::collapse(touched, &held.scopes, plan::MAX_SCOPES_PER_MESSAGE);
    if touched.len() > plan::MAX_SCOPES_PER_MESSAGE {
        bail!(
            "commit {fork_commit} changes {} files or symbols; the coordinator accepts at most {} \
             scopes in one submission. Split the work into smaller commits",
            touched.len(),
            plan::MAX_SCOPES_PER_MESSAGE
        );
    }
    if touched.is_empty() {
        bail!(
            "commit {fork_commit} changes nothing relative to {base}; commit your work first, or \
             pass --commit"
        );
    }
    let missing = uncovered(&held.scopes, &touched);
    if !missing.is_empty() {
        let text = uncovered_text(held.claim, &missing, true);
        return Ok(Report::with_code(text, EXIT_UNCOVERED));
    }
    let mut text = String::new();
    if touched.iter().any(|t| t.mode == Mode::EditSignature) {
        text.push_str(
            "note: the commit changes signatures or deletes or renames files (edit-signature); the \
             coordinator holds such a change for human review before it merges\n",
        );
    }
    let fork = format!("{}--{}", state.repo, state.agent);
    if let Some(prepared) = &attached {
        let (reference, line) =
            transcript::store(&worktree.root, prepared, held.claim.0, &state.agent, &fork)?;
        decisions.transcript = Some(reference);
        text.push_str(&line);
    }
    let note = submit::note_text(&state.summary, &held.assumptions, &decisions);
    text.push_str(&submit::write_note(&worktree.root, &fork_commit, &note));
    let request = Request::Submit {
        claim: held.claim,
        fork_commit: fork_commit.clone(),
        touched,
        decisions,
    };
    let claim = held.claim;
    let Reply::Submit { outcome } = call_daemon(&worktree, &request).await? else {
        bail!("the daemon answered with something unexpected");
    };
    text.push_str(&submit_text(&outcome, claim, &fork_commit));
    let code = match outcome {
        SubmitOutcome::Accepted { .. } => 0,
        SubmitOutcome::Uncovered { .. } => EXIT_UNCOVERED,
        SubmitOutcome::ReviewRequired { .. } => EXIT_REVIEW_REQUIRED,
        SubmitOutcome::Refused { .. } => EXIT_SUBMIT_REFUSED,
    };
    Ok(Report::with_code(text, code))
}

/// A reviewer's decision on a held submission. Exit 0 only when the event log holds it.
pub async fn review(
    cwd: &Path,
    claim: u64,
    approve: bool,
    note: Option<String>,
) -> anyhow::Result<Report> {
    review::check_note(note.as_deref())?;
    // A reviewer needs no checkout: the decision is about a claim the coordinator holds.
    let worktree = match Worktree::discover(cwd) {
        Ok(worktree) => Some(worktree),
        Err(WorktreeError::NotARepo(_)) => None,
        Err(e) => return Err(e.into()),
    };
    let config_dir = worktree
        .as_ref()
        .map_or(cwd, |worktree| worktree.root.as_path());
    let config = Config::load(config_dir, |name| std::env::var(name).ok())?;
    let base = worktree
        .and_then(|worktree| submit::resolve_commit(&worktree.root, None).ok())
        .unwrap_or_else(|| review::NO_BASE.to_string());
    let verdict = if approve { "approved" } else { "rejected" };
    let decision = review::decide(&config, &base, ClaimId(claim), approve, note).await?;
    match decision {
        Decision::Confirmed => Ok(Report::ok(format!(
            "claim {claim} {verdict}: the decision is in the event log\n"
        ))),
        Decision::Refused { message, .. } => Ok(Report {
            stderr: format!(
                "tessel: claim {claim} was not {verdict}; the coordinator refused.\n{}",
                quote_untrusted("the coordinator", &message)
            ),
            code: EXIT_REVIEW_REFUSED,
            ..Report::default()
        }),
        Decision::Unconfirmed => Ok(Report {
            stderr: format!(
                "tessel: claim {claim}: the coordinator sent no refusal, but the {verdict} \
                 decision is not in the event log. It may still land, so do not assume it failed. \
                 Run the review again: if the decision landed, the coordinator refuses the \
                 second try with not_awaiting_review.\n"
            ),
            code: EXIT_REVIEW_UNCONFIRMED,
            ..Report::default()
        }),
    }
}

async fn stop(cwd: &Path) -> anyhow::Result<ExitCode> {
    let worktree = Worktree::discover(cwd)?;
    let (unreleased, submitted) =
        match rpc::call(&worktree.sock(), &Request::Stop, CALL_TIMEOUT).await {
            Ok(Reply::Stopping {
                unreleased,
                submitted,
            }) => (unreleased, submitted),
            Ok(Reply::Failed { message }) => bail!("{message}"),
            Ok(
                Reply::Status { .. }
                | Reply::Claim { .. }
                | Reply::Released { .. }
                | Reply::Submit { .. },
            ) => {
                bail!("the daemon answered with something unexpected")
            }
            Err(ClientError::NotRunning) => {
                say("no daemon was running\n");
                return Ok(ExitCode::SUCCESS);
            }
            Err(e) => return Err(e.into()),
        };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while worktree.sock().exists() {
        if tokio::time::Instant::now() >= deadline {
            bail!("the daemon acknowledged the stop but is still shutting down");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    if unreleased.is_empty() {
        say("stopped: claims released, socket closed\n");
    } else {
        say(&format!(
            "stopped, but claim(s) {} were NOT released: the coordinator was unreachable or did not \
             confirm the release, so they stay held until their lease ends\n",
            id_list(&unreleased)
        ));
    }
    if !submitted.is_empty() {
        say(&format!(
            "claim(s) {} were submitted and stay with the coordinator until they merge or are \
             rejected; this daemon will not hear which\n",
            id_list(&submitted)
        ));
    }
    Ok(ExitCode::SUCCESS)
}

fn id_list(claims: &[ClaimId]) -> String {
    let ids: Vec<String> = claims.iter().map(|c| c.0.to_string()).collect();
    ids.join(", ")
}

// ---------- status / inbox ----------

pub async fn status(cwd: &Path, json: bool) -> anyhow::Result<Report> {
    let worktree = Worktree::discover(cwd)?;
    let live = rpc::call(&worktree.sock(), &Request::Status, Duration::from_secs(5)).await;
    let (running, state) = match live {
        Ok(Reply::Status { state }) => (true, Some(*state)),
        Ok(_) | Err(_) => (false, State::read(&worktree)?),
    };
    let unread = state::unread_count(&worktree)?;
    if json {
        let doc = json!({ "daemon_running": running, "state": state, "unread_inbox": unread });
        return Ok(Report::ok(format!(
            "{}\n",
            crate::render::json_safe(&serde_json::to_string_pretty(&doc)?)
        )));
    }
    Ok(Report::ok(match state {
        Some(state) => status_text(&state, running, unread, crate::daemon::now_ms()),
        None => "daemon: not running; run `tessel start \"<intent>\"`\n".to_string(),
    }))
}

pub fn inbox(cwd: &Path, all: bool) -> anyhow::Result<Report> {
    let worktree = Worktree::discover(cwd)?;
    let notices = state::take_inbox(&worktree, all)?;
    let mut text = String::new();
    if notices.is_empty() {
        text.push_str("inbox empty\n");
    }
    for notice in &notices {
        let marker = if needs_attention(notice.kind) {
            "!"
        } else {
            " "
        };
        let line = format!("{marker} {}", notice_text(notice));
        text.push_str(&line);
    }
    Ok(Report::ok(text))
}

// ---------- hook ----------

/// The worktree a hook guards: `--root`, else the directory Claude Code names.
fn hook_root(root: Option<PathBuf>) -> Option<PathBuf> {
    root.or_else(|| {
        std::env::var_os("CLAUDE_PROJECT_DIR")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
    })
}

fn read_stdin() -> std::io::Result<Vec<u8>> {
    let mut stdin = Vec::new();
    std::io::stdin().read_to_end(&mut stdin).map(|_| stdin)
}

/// Prints what an always-allowing hook produced; the exit code is 0.
fn print_hook(output: &inbox_hook::HookOutput) -> ExitCode {
    if !output.stdout.is_empty() {
        say(&output.stdout);
    }
    if !output.stderr.is_empty() {
        complain(&output.stderr);
    }
    ExitCode::SUCCESS
}

async fn pre_edit(root: Option<PathBuf>) -> anyhow::Result<ExitCode> {
    let verdict = hook::pre_edit(read_stdin(), hook_root(root).as_deref()).await;
    if verdict.exit != 0 {
        complain(&verdict.message);
    }
    Ok(ExitCode::from(verdict.exit))
}

fn init_command(cwd: &Path, flags: &init::Flags) -> anyhow::Result<ExitCode> {
    let card = init::run(cwd, flags, &|name| std::env::var(name).ok())?;
    say(&card);
    Ok(ExitCode::SUCCESS)
}

fn install(cwd: &Path) -> anyhow::Result<ExitCode> {
    let worktree = Worktree::discover(cwd)?;
    let exe = std::env::current_exe().context("cannot locate the tessel binary")?;
    let word = match hook::install(&worktree, &exe)? {
        Installed::Added => {
            "installed the hooks (PreToolUse, PostToolUse, UserPromptSubmit, \
                             SessionStart, Stop)"
        }
        Installed::Updated => "updated the hooks",
        Installed::AlreadyPresent => "the hooks were already installed",
    };
    say(&format!("{word} in .claude/settings.local.json\n"));
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt;

    use super::*;

    fn granted(claim: u64, amended: bool) -> ClaimOutcome {
        let held: crate::state::HeldClaim = serde_json::from_value(serde_json::json!({
            "claim": claim, "fence": 1, "expires_at_ms": 0, "race": null, "scopes": []
        }))
        .unwrap();
        ClaimOutcome::Granted {
            claim: held,
            at_risk: Vec::new(),
            amended,
        }
    }

    #[test]
    fn into_is_checked_against_the_amend_the_daemon_answered_with() {
        assert!(check_amended(&granted(4, true), ClaimId(4)).is_ok());
        assert!(check_amended(&ClaimOutcome::Covered, ClaimId(4)).is_ok());
        let refused = ClaimOutcome::Refused {
            code: None,
            message: "no".to_string(),
        };
        assert!(check_amended(&refused, ClaimId(4)).is_ok());
        // A daemon from before --into makes a new claim, and says nothing about it.
        for outcome in [granted(9, false), granted(4, false), granted(9, true)] {
            let error = check_amended(&outcome, ClaimId(4)).unwrap_err().to_string();
            assert!(
                error.contains("older tessel") && error.contains("claim 4"),
                "{error}"
            );
        }
    }

    fn worktree_with_log(log: &str) -> (tempfile::TempDir, Worktree) {
        let dir = tempfile::tempdir().unwrap();
        let init = Process::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["init", "-q"])
            .status();
        assert!(init.unwrap().success());
        let worktree = Worktree::discover(dir.path()).unwrap();
        worktree.prepare_dir().unwrap();
        std::fs::write(worktree.log_path(), log).unwrap();
        (dir, worktree)
    }

    #[test]
    fn a_daemon_that_failed_by_the_deadline_is_reported_as_failed_with_its_log() {
        let (_dir, worktree) = worktree_with_log("connecting\nrefused: bad token\n");
        let status = ExitStatus::from_raw(3 << 8);

        let message = deadline_message(&worktree, status, None);

        assert!(
            message.contains("exited (exit status: 3) before connecting"),
            "{message}"
        );
        assert!(message.contains("refused: bad token"), "{message}");
        assert!(!message.contains("lock"), "{message}");
    }

    #[test]
    fn a_daemon_that_exited_cleanly_by_the_deadline_gave_way_to_the_lock_holder() {
        let (_dir, worktree) = worktree_with_log("another daemon holds the lock; exiting\n");

        let message = deadline_message(&worktree, ExitStatus::from_raw(0), None);

        assert!(message.contains("held by another process"), "{message}");
        assert!(!message.contains("before connecting"), "{message}");
    }

    #[tokio::test]
    async fn a_daemon_that_fails_during_the_last_probe_is_reported_with_its_exit_status() {
        let (_dir, worktree) = worktree_with_log("connecting\nrefused: bad token\n");
        // A socket that accepts and never answers holds the probe for its full second, so the
        // daemon's exit lands after the loop's first check and after the deadline.
        let _silent = tokio::net::UnixListener::bind(worktree.sock()).unwrap();
        let mut child = Process::new("sh")
            .args(["-c", "sleep 0.3; exit 3"])
            .spawn()
            .unwrap();

        let error = await_online(&worktree, &mut child, Duration::from_millis(100))
            .await
            .unwrap_err()
            .to_string();

        assert!(
            error.contains("exited (exit status: 3) before connecting"),
            "{error}"
        );
        assert!(error.contains("refused: bad token"), "{error}");
    }
}
