//! `prepare` re-checks `git --version` each time: the floor holds on every `Prepare`, and a change
//! of version is reported once. The fake git prints the version in a file and runs the real git
//! for everything else. This file changes `PATH` for the process, so it holds one test.

#![expect(
    clippy::expect_used,
    reason = "a failed expect is a failed test; the helpers are not #[test] functions"
)]

mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use support::repos::{whole_repo, LocalPorts, Repos};
use tessel_lander::git::{CommandError, VersionChange};
use tessel_lander::merge::{MergeError, MergePolicy};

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

fn change(was: &str, now: &str) -> VersionChange {
    VersionChange {
        was: was.to_owned(),
        now: now.to_owned(),
    }
}

#[test]
fn each_prepare_checks_the_floor_and_a_change_of_version_is_reported_once() {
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
    let base = repos.head();
    let commit = repos.commit("b.txt", "fork\n");
    repos.push(&repos.fork);
    repos.reset_to(base.as_str());
    let ports = LocalPorts::new(&repos);
    let prepare =
        |repos: &Repos| repos.prepare(&ports, &commit, &whole_repo(), MergePolicy::Submission);

    assert_eq!(repos.git().version().as_deref(), Some("git version 2.40.0"));
    prepare(&repos).expect("2.40 prepares");
    assert_eq!(
        repos.git().take_version_change(),
        None,
        "nothing changed yet"
    );

    say_version(&version, "git version 2.45.0");
    prepare(&repos).expect("2.45 prepares");
    assert_eq!(
        repos.git().take_version_change(),
        Some(change("git version 2.40.0", "git version 2.45.0"))
    );
    assert_eq!(repos.git().version().as_deref(), Some("git version 2.45.0"));
    prepare(&repos).expect("2.45 prepares again");
    assert_eq!(repos.git().take_version_change(), None, "reported once");

    for old in ["git version 2.30.2", "git version 2.33.8"] {
        say_version(&version, old);
        let error = prepare(&repos).expect_err(old);
        assert!(
            matches!(
                error,
                MergeError::Command(CommandError::UnsupportedGit { .. })
            ),
            "{old}: {error}"
        );
    }
    assert_eq!(
        repos.git().take_version_change(),
        None,
        "a refused git is not a reading"
    );

    say_version(&version, "git version 2.34.0");
    prepare(&repos).expect("2.34 is the floor");
    assert_eq!(
        repos.git().take_version_change(),
        Some(change("git version 2.45.0", "git version 2.34.0"))
    );
}
