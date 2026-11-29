//! `tessel`: claim files on the Tessel coordinator from an AI agent's git worktree.

mod commands;
mod config;
mod daemon;
mod githook;
mod hook;
mod inbox_hook;
mod init;
mod mcp;
mod moves;
mod notes;
mod plan;
mod race;
mod reconcile;
mod render;
mod review;
mod rpc;
mod scope;
mod state;
mod submit;
mod symbols;
mod transcript;
mod worktree;

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{ArgGroup, Parser, Subcommand, ValueEnum};
use tessel_coordinator::protocol::Mode;

#[derive(Parser)]
#[command(
    name = "tessel",
    version,
    about = "Claim files before editing them, with other agents"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Set up this worktree for `tessel start`: config, ignore rule, Claude Code and git hooks.
    /// Safe to rerun; a value or token already in place is kept.
    Init(init::Flags),
    /// Start this worktree's daemon, connect, and record what you are about to do.
    Start {
        /// One line on what this work is for; other agents see it when they are denied.
        summary: String,
        /// Task reference, for example an issue id.
        #[arg(long)]
        task: Option<String>,
    },
    /// Give the running daemon a new intent, for the next task. Claims you hold stay held, with
    /// the intent they were made with; claims made later and the submit note carry the new one.
    Intent {
        /// One line on what this work is for; other agents see it when they are denied.
        summary: String,
        /// Task reference, for example an issue id. Left out, the reference is cleared.
        #[arg(long)]
        task: Option<String>,
    },
    /// Claim scopes: `dir/`, `path/file.rs` or `path/file.rs::qualified::name`.
    Claim {
        #[arg(required = true)]
        scopes: Vec<String>,
        #[arg(long, value_enum, default_value_t = ModeArg::EditBody)]
        mode: ModeArg,
        /// Queue behind the holder instead of failing (only when you hold no other claim).
        #[arg(long)]
        wait: bool,
        /// Behaviour you rely on in the first scope but do not own. Repeatable.
        #[arg(long = "assume")]
        assume: Vec<String>,
        /// Make a separate claim instead of adding the scopes to your one open claim.
        #[arg(long)]
        new: bool,
        /// Add the scopes to this open claim (the one `tessel status` names), whatever else you
        /// hold. It cannot be combined with --new, --wait or --assume: an amend carries none of
        /// them.
        #[arg(long, value_name = "CLAIM", conflicts_with_all = ["new", "wait", "assume"])]
        into: Option<u64>,
        /// Print one JSON envelope with the outcome and the moves open to you.
        #[arg(long)]
        json: bool,
    },
    /// Daemon state, connection, held claims and unread inbox items.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Notices from the coordinator. Marks them read.
    Inbox {
        /// Show already-read notices too.
        #[arg(long)]
        all: bool,
    },
    /// Release one claim, or all of them.
    Release { claim: Option<u64> },
    /// Hand finished work to the server's lander. Commit and push it to a new branch of your fork
    /// first.
    Submit {
        /// The claim to submit; required when you hold several.
        #[arg(long)]
        claim: Option<u64>,
        /// What shows the work is right, for example "cargo test passed (42 tests)". At least
        /// one is required. Repeatable.
        #[arg(long = "evidence")]
        evidence: Vec<String>,
        /// An approach you tried and dropped: "<approach>::<reason>". Repeatable.
        #[arg(long = "rejected")]
        rejected: Vec<String>,
        /// The commit to merge, already pushed to your fork; defaults to HEAD.
        #[arg(long)]
        commit: Option<String>,
        /// A session transcript to attach. It is redacted and stored on the local branch
        /// tessel/transcript-<claim>. Nothing copies it yet (P1-EVIDENCE).
        #[arg(long)]
        transcript: Option<PathBuf>,
    },
    /// Approve or reject a submission held for review. Only a reviewer's decision counts.
    #[command(group(ArgGroup::new("decision").required(true).args(["approve", "reject"])))]
    Review {
        /// The held claim to decide, as `tessel submit` reported it.
        claim: u64,
        #[arg(long)]
        approve: bool,
        #[arg(long)]
        reject: bool,
        /// Your reason, shown to the submitter; at most 1024 bytes.
        #[arg(long)]
        note: Option<String>,
    },
    /// Open a race, enter one, or pick its winner: several agents attempt one task and the
    /// coordinator merges one entry.
    Race {
        #[command(subcommand)]
        action: RaceAction,
    },
    /// Release everything, close the socket and stop the daemon.
    Stop,
    /// Serve the commands as tools of a local MCP server on stdin and stdout.
    Mcp {
        /// The worktree to serve; each tool call finds its daemon afresh.
        #[arg(long)]
        root: PathBuf,
    },
    /// Claude Code and git hook integration.
    Hook {
        #[command(subcommand)]
        action: HookAction,
    },
    #[command(hide = true)]
    Daemon {
        #[arg(long)]
        summary: String,
        #[arg(long)]
        task: Option<String>,
    },
}

#[derive(Subcommand)]
enum RaceAction {
    /// Reviewer: open a race for one task. It holds its scopes until the coordinator picks the
    /// entry to merge.
    Open {
        /// What the entrants are to do; every entry's claim carries it.
        intent: String,
        /// The scopes the race holds (edit-body): `dir/`, `path/file.rs` or
        /// `path/file.rs::qualified::name`.
        #[arg(required = true)]
        scopes: Vec<String>,
        /// How many agents may enter, 1 to 8.
        #[arg(long)]
        entrants: u32,
        /// Minutes from now until the race is judged, at most 120.
        #[arg(long)]
        deadline: u64,
        /// How the winner is chosen, applied in order: a comma list of `tests_pass`,
        /// `first_submitted` and `human_pick`.
        #[arg(long)]
        by: String,
    },
    /// Enter an open race: a claim on exactly the race's scopes. Submit with `tessel submit`.
    Join { race: u64 },
    /// Reviewer: choose the winner of a `human_pick` race, from the ranked entries.
    Pick { race: u64, claim: u64 },
}

#[derive(Subcommand)]
enum HookAction {
    /// The `PreToolUse` hook: reads the hook JSON on stdin.
    PreEdit {
        /// The worktree this hook guards; `hook install` writes it. Falls back to
        /// `$CLAUDE_PROJECT_DIR`.
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// The `PostToolUse`, `UserPromptSubmit` and `SessionStart` hook: puts unread inbox notices
    /// into the agent's context.
    Inbox {
        /// The worktree whose inbox to read; `hook install` writes it. Falls back to
        /// `$CLAUDE_PROJECT_DIR`.
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// The `Stop` hook: keeps the agent from ending its turn while its submission is pending.
    Stop {
        #[arg(long)]
        root: Option<PathBuf>,
        /// How long to wait for the landing before blocking once, in milliseconds. The
        /// installed hook timeout (150 s) must stay above it.
        #[arg(long, default_value_t = 120_000, hide = true)]
        wait_ms: u64,
    },
    /// Add the Claude Code hooks to `.claude/settings.local.json` in this worktree, or with
    /// `--git` install the git `pre-commit` and `pre-push` hooks that refuse unclaimed changes.
    Install {
        /// Install the git hooks into this repository's hooks directory instead.
        #[arg(long)]
        git: bool,
    },
    /// The git hook `install --git` writes. Git runs it, with its own arguments and stdin.
    Git {
        #[arg(value_enum)]
        name: GitHook,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

/// The git hooks Tessel installs.
#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum GitHook {
    PreCommit,
    PrePush,
}

#[derive(Clone, Copy, ValueEnum)]
enum ModeArg {
    Depend,
    EditBody,
    EditSignature,
    Create,
}

impl From<ModeArg> for Mode {
    fn from(arg: ModeArg) -> Self {
        match arg {
            ModeArg::Depend => Mode::Depend,
            ModeArg::EditBody => Mode::EditBody,
            ModeArg::EditSignature => Mode::EditSignature,
            ModeArg::Create => Mode::Create,
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    // Claude Code lets a tool run when its hook exits with anything but 2, so the pre-edit hook
    // reports every failure as 2.
    let failure = match cli.command {
        Command::Hook {
            action: HookAction::PreEdit { .. },
        } => {
            block_on_panic();
            hook::EXIT_BLOCK
        }
        // These hooks fail open: a failure must never block the agent.
        Command::Hook {
            action: HookAction::Inbox { .. } | HookAction::Stop { .. },
        } => 0,
        Command::Init(_)
        | Command::Start { .. }
        | Command::Claim { .. }
        | Command::Intent { .. }
        | Command::Status { .. }
        | Command::Inbox { .. }
        | Command::Release { .. }
        | Command::Submit { .. }
        | Command::Review { .. }
        | Command::Race { .. }
        | Command::Stop
        | Command::Mcp { .. }
        | Command::Hook {
            action: HookAction::Install { .. } | HookAction::Git { .. },
        }
        | Command::Daemon { .. } => 1,
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            return fail(
                &anyhow::Error::new(e).context("cannot start the async runtime"),
                failure,
            )
        }
    };
    match runtime.block_on(commands::run(cli.command)) {
        Ok(code) => code,
        Err(e) => fail(&e, failure),
    }
}

/// A panic would otherwise end the process with 101, which lets the edit through.
fn block_on_panic() {
    std::panic::set_hook(Box::new(|info| {
        let _ = writeln!(
            std::io::stderr(),
            "tessel hook: internal error ({info}); blocking the edit"
        );
        #[expect(clippy::exit, reason = "the hook must exit 2 even when it panics")]
        std::process::exit(i32::from(hook::EXIT_BLOCK));
    }));
}

fn fail(error: &anyhow::Error, code: u8) -> ExitCode {
    let _ = writeln!(std::io::stderr(), "tessel: error: {error:#}");
    ExitCode::from(code)
}
