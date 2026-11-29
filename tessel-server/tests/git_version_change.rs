//! The lander's git changing version between two `Prepare`s is logged once, at WARN, with both
//! versions. The fake git prints its version from a file and runs the real git for everything
//! else. This file changes `PATH` for the process, so it holds one test.

#![expect(
    clippy::expect_used,
    reason = "a failed expect is a failed test; the helpers are not #[test] functions"
)]
#![expect(
    dead_code,
    reason = "each test crate compiles all of support and uses only some of it"
)]

mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use tessel_coordinator::host::call::{Call, CallAnswer, CallId, DispatchId, Request};
use tessel_coordinator::protocol::{AgentId, ClaimId, CommitId, Mode, Scope, ScopeClaim};
use tessel_server::id::RepoId;
use tessel_server::landing::Landing;
use tessel_server::repo::{now_ms, CallPort};

use support::{capture_logs, log_lines_with, passing, Repos};

static CALLS: AtomicU64 = AtomicU64::new(1);

fn real_git() -> String {
    let found = Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .expect("sh runs");
    String::from_utf8(found.stdout)
        .expect("utf-8")
        .trim()
        .to_owned()
}

fn say_version(file: &Path, line: &str) {
    fs::write(file, format!("{line}\n")).expect("write the version");
}

async fn prepare(landing: &Landing, commit: &str) -> CallAnswer {
    let id = CALLS.fetch_add(1, Ordering::SeqCst);
    let whole_repo = [Mode::EditSignature, Mode::Create]
        .into_iter()
        .map(|mode| ScopeClaim {
            scope: Scope::Dir {
                path: String::new(),
            },
            mode,
        })
        .collect();
    let call = Call {
        id: CallId(id),
        dispatch_id: DispatchId(id),
        request: Request::Prepare {
            claim: ClaimId(1),
            agent: AgentId("a1".to_string()),
            fork_commit: CommitId(commit.to_string()),
            scopes: whole_repo,
        },
        deadline_ms: now_ms() + 120_000,
    };
    landing.answer(call).await
}

fn changes() -> Vec<String> {
    log_lines_with("landing-version-warn")
        .into_iter()
        .filter(|line| line.contains("git version changed"))
        .collect()
}

#[tokio::test]
async fn a_change_of_the_lander_s_git_version_is_logged_once_at_the_next_prepare() {
    let scratch = tempfile::TempDir::new().expect("tempdir");
    let bin = scratch.path().join("bin");
    fs::create_dir(&bin).expect("bin dir");
    let version = scratch.path().join("version");
    let script = format!(
        "#!/bin/sh\nfor arg in \"$@\"; do\n  [ \"$arg\" = --version ] && exec cat '{}'\ndone\nexec '{}' \"$@\"\n",
        version.display(),
        real_git()
    );
    let fake = bin.join("git");
    fs::write(&fake, script).expect("write fake git");
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).expect("chmod");
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").expect("PATH"));
    std::env::set_var("PATH", path);
    say_version(&version, "git version 2.40.0");

    let repos = Repos::new();
    let commit = repos.fork_commit(&[("src/a.rs", "two\n")]);
    capture_logs();
    let id = RepoId::new("acme", "landing-version-warn").expect("a repository name");
    let landing = Landing::new(
        id,
        &repos.repository("landing-version-warn"),
        &repos.lander(),
        passing(),
    )
    .expect("a lander");

    let first = prepare(&landing, &commit).await;
    assert!(matches!(first, CallAnswer::Prepared { .. }), "{first:?}");
    assert!(changes().is_empty(), "{:?}", changes());

    say_version(&version, "git version 2.45.0");
    let second = prepare(&landing, &commit).await;
    assert!(matches!(second, CallAnswer::Prepared { .. }), "{second:?}");
    let lines = changes();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("WARN"), "{}", lines[0]);
    assert!(
        lines[0].contains("2.40.0") && lines[0].contains("2.45.0"),
        "{}",
        lines[0]
    );

    let third = prepare(&landing, &commit).await;
    assert!(matches!(third, CallAnswer::Prepared { .. }), "{third:?}");
    assert_eq!(
        changes().len(),
        1,
        "a version that did not change is not logged again"
    );
}
