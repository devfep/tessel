//! A push to main that the git host's receive side declines, against a real bare main whose
//! `pre-receive` hook refuses. Git marks such a ref `[remote rejected]` in `--porcelain` output.
//! `land` reports it as `PushRefused` only when main then reads back at the base; a lock race
//! prints the same marker, so a main that moved stays `MainMoved`, and a main that cannot be read
//! stays `PushFailed`.

#![expect(
    clippy::expect_used,
    reason = "a failed expect is a failed test; the helpers are not #[test] functions"
)]

mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use support::fixture_git;
use support::repos::{LocalPorts, Repos};
use tessel_lander::merge::{
    land, BoundaryError, CandidateWrite, MergeContext, MergePorts, PushUpdate,
};
use tessel_lander::outcome::{EvidenceResult, LandedMerge, MergeOutcome, PackageStep, StepOutcome};
use tessel_lander::run::SystemRunner;
use tessel_lander::types::Sha;
use tessel_lander::workspace::TestTree;

fn install_hook(repos: &Repos, body: &str) {
    let hooks = repos.main.join("hooks");
    fs::create_dir_all(&hooks).expect("hooks dir");
    let hook = hooks.join("pre-receive");
    fs::write(&hook, format!("#!/bin/sh\n{body}\n")).expect("write hook");
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).expect("chmod hook");
}

/// Ports over the local repositories, with main optionally unreadable after the push.
struct Ports<'a> {
    local: LocalPorts<'a>,
    main_unreadable: bool,
}

impl MergePorts for Ports<'_> {
    fn revoke_read_access(&self) -> bool {
        self.local.revoke_read_access()
    }

    fn run_package_step(
        &self,
        step: PackageStep,
        tree: &TestTree,
    ) -> Result<StepOutcome, BoundaryError> {
        self.local.run_package_step(step, tree)
    }

    fn with_push_access<T>(
        &self,
        update: &PushUpdate,
        use_access: impl FnOnce() -> T,
    ) -> Result<T, BoundaryError> {
        self.local.with_push_access(update, use_access)
    }

    fn with_candidate_access<T>(
        &self,
        write: &CandidateWrite<'_>,
        use_access: impl FnOnce() -> T,
    ) -> Result<T, BoundaryError> {
        self.local.with_candidate_access(write, use_access)
    }

    fn current_main(&self) -> Option<Sha> {
        if self.main_unreadable {
            return None;
        }
        self.local.current_main()
    }

    fn record_merge(&self, landed: &LandedMerge) -> EvidenceResult {
        self.local.record_merge(landed)
    }
}

/// Lands one commit on top of main from a workspace that has it, pushing to `main_remote`.
fn land_to(
    repos: &Repos,
    main_remote: &str,
    main_unreadable: bool,
    damage: fn(&Path, &Sha),
) -> MergeOutcome {
    let base = repos.main_head();
    let head = repos.commit("b.txt", "feature\n");
    let workspace = repos.clone_of_work();
    damage(workspace.path(), &head);
    let mut sources = repos.sources();
    main_remote.clone_into(&mut sources.main_remote);
    let scratch = repos.scratch.path();
    let (clone_dir, test_dir) = (scratch.join("unused-clone"), scratch.join("unused-test"));
    let ctx = MergeContext {
        git: repos.git(),
        runner: &SystemRunner,
        sources: &sources,
        clone_dir: &clone_dir,
        test_dir: &test_dir,
        pinned_main: &base,
    };
    let ports = Ports {
        local: LocalPorts::new(repos),
        main_unreadable,
    };
    let update = PushUpdate {
        base: base.clone(),
        head,
    };
    land(&ctx, &ports, &workspace, &update).expect("land runs")
}

fn intact(_workspace: &Path, _head: &Sha) {}

/// Deletes the one blob (`b.txt`) the head adds, leaving every commit and tree in place.
fn lose_the_head_blob(workspace: &Path, head: &Sha) {
    let blob = fixture_git(workspace, &["rev-parse", &format!("{head}:b.txt")]);
    let (dir, rest) = blob.split_at(2);
    let loose = workspace.join(".git/objects").join(dir).join(rest);
    fs::remove_file(&loose).expect("the blob is a loose object of the clone");
}

fn land_here(repos: &Repos, main_unreadable: bool) -> MergeOutcome {
    let remote = repos.main.display().to_string();
    land_to(repos, &remote, main_unreadable, intact)
}

#[test]
fn a_push_a_pre_receive_hook_declines_with_main_at_the_base_is_push_refused() {
    let repos = Repos::new();
    let base = repos.main_head();
    install_hook(&repos, "echo 'remote: no workflow changes' >&2\nexit 1");

    let outcome = land_here(&repos, false);

    let MergeOutcome::PushRefused { base: refused, .. } = outcome else {
        unreachable!("expected PushRefused: {outcome:?}");
    };
    assert_eq!(refused, base);
    assert_eq!(repos.main_head(), base, "main did not move");
}

#[test]
fn a_decline_that_moved_main_first_is_main_moved_not_a_refusal() {
    let repos = Repos::new();
    let base = repos.main_head();
    let tree = fixture_git(&repos.main, &["rev-parse", "main^{tree}"]);
    let rival = fixture_git(
        &repos.main,
        &["commit-tree", &tree, "-p", base.as_str(), "-m", "rival"],
    );
    install_hook(
        &repos,
        &format!(
            "unset GIT_QUARANTINE_PATH GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES\n\
             git update-ref refs/heads/main {rival}\nexit 1"
        ),
    );

    let outcome = land_here(&repos, false);

    let MergeOutcome::MainMoved { expected, actual } = outcome else {
        unreachable!("expected MainMoved: {outcome:?}");
    };
    assert_eq!((expected, actual.as_str()), (base, rival.as_str()));
}

#[test]
fn a_decline_with_main_unreadable_afterwards_is_push_failed() {
    let repos = Repos::new();
    install_hook(&repos, "exit 1");

    let outcome = land_here(&repos, true);

    assert!(
        matches!(outcome, MergeOutcome::PushFailed { .. }),
        "{outcome:?}"
    );
}

#[test]
fn a_remote_that_cannot_be_reached_is_push_failed() {
    let repos = Repos::new();
    let missing = repos.scratch.path().join("gone.git");

    let outcome = land_to(&repos, &missing.display().to_string(), false, intact);

    assert!(
        matches!(outcome, MergeOutcome::PushFailed { .. }),
        "{outcome:?}"
    );
}

#[test]
fn a_decline_is_push_failed_when_the_workspace_lost_one_blob_of_the_head() {
    let repos = Repos::new();
    install_hook(&repos, "exit 1");
    let remote = repos.main.display().to_string();

    let outcome = land_to(&repos, &remote, false, lose_the_head_blob);

    assert!(
        matches!(outcome, MergeOutcome::PushFailed { .. }),
        "{outcome:?}"
    );
}
