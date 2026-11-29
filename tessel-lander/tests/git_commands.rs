//! Port of `tessel-steward/src/merge-commands.test.ts`, one Rust test per `it`, plus the
//! fixed-environment guarantees the steward left to its container.

#![expect(
    clippy::expect_used,
    reason = "a failed expect is a failed test; the helpers are not #[test] functions"
)]

use std::path::{Path, PathBuf};

mod support;

use tessel_lander::git::{
    ensure_supported_git, parse_nul_separated, CommandError, Git, GitCommand, MergeSources,
    COMMITTER_DATE, COMMITTER_EMAIL, COMMITTER_NAME, MAX_PUSH_BODY_BYTES,
};
use tessel_lander::types::Sha;
use tessel_lander::workspace::Workspace;

use support::workspace_at;

fn sha(character: char) -> Sha {
    Sha::parse(&character.to_string().repeat(40)).expect("test sha")
}

fn git() -> Git {
    Git::new(
        PathBuf::from("/lander/home"),
        PathBuf::from("/lander/hooks"),
    )
}

fn sources() -> MergeSources {
    MergeSources {
        main_remote: "https://git.example/tessel/demo.git".to_owned(),
        fork_remote: "https://git.example/tessel/demo--a1.git".to_owned(),
    }
}

fn workspace() -> Workspace {
    workspace_at("/workspace")
}

fn argv(command: &GitCommand) -> Vec<String> {
    command
        .argv
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
}

fn env_value(command: &GitCommand, key: &str) -> Option<String> {
    command
        .env
        .get(key)
        .map(|v| v.to_string_lossy().into_owned())
}

fn position(argv: &[String], needle: &str) -> usize {
    argv.iter()
        .position(|a| a == needle)
        .expect("argv element present")
}

fn config_of(command: &GitCommand) -> Vec<(String, String)> {
    let count: usize = env_value(command, "GIT_CONFIG_COUNT")
        .expect("count")
        .parse()
        .expect("number");
    (0..count)
        .map(|i| {
            (
                env_value(command, &format!("GIT_CONFIG_KEY_{i}")).expect("key"),
                env_value(command, &format!("GIT_CONFIG_VALUE_{i}")).expect("value"),
            )
        })
        .collect()
}

#[test]
fn clones_main_with_dashdash_before_the_remote_so_it_cannot_be_read_as_an_option() {
    let sources = sources();
    let argv = argv(&git().clone_command(&sources, Path::new("/workspace")));
    assert_eq!(argv.last().map(String::as_str), Some("/workspace"));
    assert!(position(&argv, "--") < position(&argv, &sources.main_remote));
    assert!(argv.contains(&"--branch=main".to_owned()));
}

#[test]
fn fetches_every_fork_branch_into_refs_remotes_fork_without_tags() {
    let sources = sources();
    let argv = argv(&git().fetch_fork_command(&workspace(), &sources));
    assert!(argv.contains(&"--no-tags".to_owned()));
    assert!(argv.contains(&"--quiet".to_owned()));
    assert_eq!(
        argv[argv.len() - 2..],
        [
            sources.fork_remote.clone(),
            "+refs/heads/*:refs/remotes/fork/*".to_owned()
        ]
    );
}

#[test]
fn passes_a_commit_as_one_argv_element_never_inside_shell_text() {
    let command = git().reachable_command(&workspace(), &sha('a'));
    assert_eq!(
        argv(&command),
        [
            "git",
            "-C",
            "/workspace",
            "for-each-ref",
            "--count=1",
            "--format=x",
            "--contains",
            &"a".repeat(40),
            "refs/remotes/fork/",
        ]
    );
}

#[test]
fn rebases_with_a_fixed_committer_identity_and_date_and_no_hooks_or_signing() {
    let command = git().rebase_command(&workspace(), &sha('b'), &sha('c'), &sha('d'));
    assert_eq!(
        env_value(&command, "GIT_COMMITTER_NAME").as_deref(),
        Some(COMMITTER_NAME)
    );
    assert_eq!(
        env_value(&command, "GIT_COMMITTER_EMAIL").as_deref(),
        Some(COMMITTER_EMAIL)
    );
    assert_eq!(
        env_value(&command, "GIT_COMMITTER_DATE").as_deref(),
        Some(COMMITTER_DATE)
    );
    assert_eq!(
        env_value(&command, "GIT_CONFIG_GLOBAL").as_deref(),
        Some("/dev/null")
    );
    let config = config_of(&command);
    assert!(config.contains(&("core.hooksPath".to_owned(), "/lander/hooks".to_owned())));
    let argv = argv(&command);
    assert!(argv.contains(&"commit.gpgsign=false".to_owned()));
    assert_eq!(
        argv[argv.len() - 4..],
        [
            "--onto".to_owned(),
            "b".repeat(40),
            "c".repeat(40),
            "d".repeat(40)
        ]
    );
}

#[test]
fn sizes_gits_post_buffer_to_the_gateways_body_limit_so_git_sends_no_probe_request() {
    let argv = argv(&git().push_command(&workspace(), &sources(), &sha('b'), &sha('e')));
    assert_eq!(MAX_PUSH_BODY_BYTES, 16_777_216);
    let flag = position(&argv, "http.postBuffer=16777216");
    assert_eq!(argv[flag - 1], "-c");
    assert!(flag < position(&argv, "push"));
}

#[test]
fn pushes_with_a_lease_on_the_sha_main_had_when_it_was_cloned_and_never_forces() {
    let sources = sources();
    let argv = argv(&git().push_command(&workspace(), &sources, &sha('b'), &sha('e')));
    assert!(argv.contains(&format!(
        "--force-with-lease=refs/heads/main:{}",
        "b".repeat(40)
    )));
    assert!(!argv.contains(&"--force".to_owned()));
    assert!(!argv.contains(&"-f".to_owned()));
    assert_eq!(
        argv[argv.len() - 3..],
        [
            "--".to_owned(),
            sources.main_remote.clone(),
            format!("{}:refs/heads/main", "e".repeat(40))
        ]
    );
}

#[test]
fn runs_every_local_command_against_the_workspace_not_the_current_directory() {
    let git = git();
    let w = workspace_at("/w");
    let base = argv(&git.base_command(&w));
    assert_eq!(base[..3], ["git", "-C", "/w"]);
    let conflicts = argv(&git.conflicts_command(&w));
    assert_eq!(conflicts[..3], ["git", "-C", "/w"]);
}

#[test]
fn parse_nul_separated_splits_paths_on_nul_and_keeps_names_with_spaces_and_newlines_whole() {
    assert_eq!(
        parse_nul_separated("a b.txt\0dir/x\ny\0"),
        ["a b.txt", "dir/x\ny"]
    );
}

#[test]
fn parse_nul_separated_returns_no_paths_for_empty_output() {
    assert_eq!(parse_nul_separated(""), Vec::<String>::new());
}

#[test]
fn diff_command_diffs_the_merge_base_against_the_commit_with_no_repo_named_program() {
    let command = git().diff_command(&workspace(), &sha('a'), &sha('b'));
    assert_eq!(
        argv(&command),
        [
            "git",
            "-C",
            "/workspace",
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "-M",
            &format!("{}..{}", "a".repeat(40), "b".repeat(40)),
            "--",
        ]
    );
}

#[test]
fn every_command_runs_with_no_user_config_empty_hooks_fsck_and_no_prompt() {
    let command = git().head_command(&workspace_at("/w"));
    assert_eq!(
        env_value(&command, "GIT_CONFIG_NOSYSTEM").as_deref(),
        Some("1")
    );
    assert_eq!(
        env_value(&command, "GIT_CONFIG_GLOBAL").as_deref(),
        Some("/dev/null")
    );
    assert_eq!(env_value(&command, "HOME").as_deref(), Some("/lander/home"));
    assert_eq!(
        env_value(&command, "GIT_TERMINAL_PROMPT").as_deref(),
        Some("0")
    );
    assert_eq!(env_value(&command, "GIT_EDITOR").as_deref(), Some("true"));
    assert_eq!(
        env_value(&command, "GIT_ATTR_NOSYSTEM").as_deref(),
        Some("1")
    );
    let config = config_of(&command);
    for expected in [
        ("core.hooksPath", "/lander/hooks"),
        ("transfer.fsckObjects", "true"),
        ("core.fsmonitor", "false"),
        ("core.attributesFile", "/dev/null"),
        ("core.sshCommand", "ssh"),
        ("credential.helper", ""),
        ("protocol.allow", "never"),
        ("protocol.https.allow", "always"),
        ("protocol.ssh.allow", "always"),
        ("protocol.file.allow", "user"),
    ] {
        assert!(
            config.contains(&(expected.0.to_owned(), expected.1.to_owned())),
            "{expected:?}"
        );
    }
}

#[test]
fn only_the_rebase_sets_a_committer() {
    let head = git().head_command(&workspace_at("/w"));
    assert!(head
        .env
        .keys()
        .all(|k| !k.starts_with("GIT_COMMITTER") && !k.starts_with("GIT_AUTHOR")));
}

#[test]
fn builds_the_remaining_local_commands_against_the_workspace_with_one_element_per_value() {
    let git = git();
    let w = &workspace_at("/w");
    let (a, b) = (sha('a'), sha('b'));
    let (a40, b40) = ("a".repeat(40), "b".repeat(40));
    assert_eq!(
        argv(&git.on_main_command(w, &a)),
        [
            "git",
            "-C",
            "/w",
            "merge-base",
            "--is-ancestor",
            &a40,
            "refs/remotes/origin/main"
        ]
    );
    assert_eq!(
        argv(&git.commit_exists_command(w, &a)),
        [
            "git",
            "-C",
            "/w",
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{a40}^{{commit}}")
        ]
    );
    assert_eq!(
        argv(&git.merge_base_command(w, &a, &b)),
        ["git", "-C", "/w", "merge-base", &a40, &b40]
    );
    assert_eq!(
        argv(&git.base_command(w)),
        [
            "git",
            "-C",
            "/w",
            "rev-parse",
            "--verify",
            "refs/remotes/origin/main^{commit}"
        ]
    );
    assert_eq!(
        argv(&git.head_command(w)),
        ["git", "-C", "/w", "rev-parse", "--verify", "HEAD^{commit}"]
    );
    assert_eq!(
        argv(&git.conflicts_command(w)),
        [
            "git",
            "-C",
            "/w",
            "diff",
            "--name-only",
            "--diff-filter=U",
            "-z"
        ]
    );
    assert_eq!(
        argv(&git.changed_files_command(w, &a, &b)),
        [
            "git",
            "-C",
            "/w",
            "diff",
            "--name-status",
            "-z",
            "-M",
            "--no-ext-diff",
            &format!("{a40}..{b40}"),
            "--",
        ]
    );
    assert_eq!(
        argv(&git.show_file_command(w, &a, "src/--odd name")),
        ["git", "-C", "/w", "show", &format!("{a40}:src/--odd name")]
    );
}

#[test]
fn a_path_with_shell_metacharacters_stays_one_argv_element() {
    let command = git().show_file_command(&workspace_at("/w"), &sha('a'), "x; touch y $(z)\n");
    let last = command.argv.last().expect("argv");
    assert_eq!(
        last.to_string_lossy(),
        format!("{}:x; touch y $(z)\n", "a".repeat(40))
    );
}

#[test]
fn sha_parse_accepts_only_forty_lowercase_hex_characters() {
    assert!(Sha::parse("0123456789abcdef0123456789abcdef01234567").is_ok());
    for bad in [
        "",
        &"a".repeat(39),
        &"a".repeat(41),
        &"A".repeat(40),
        &"g".repeat(40),
        &format!("{} ", "a".repeat(39)),
        &format!("-{}", "a".repeat(39)),
    ] {
        assert!(Sha::parse(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn git_2_34_or_newer_is_accepted() {
    for version in [
        "git version 2.34.0",
        "git version 2.56.0\n",
        "git version 2.39.5 (Apple Git-154)",
        "git version 2.100.0",
        "git version 3.0.1",
        "git version 10.2",
    ] {
        assert!(ensure_supported_git(version).is_ok(), "{version:?}");
    }
}

#[test]
fn older_or_unreadable_git_is_refused_naming_what_was_found() {
    for version in [
        "git version 2.33.8",
        "git version 2.31.0",
        "git version 2.30.9",
        "git version 2.9.0",
        "git version 1.99.0",
        "git version 2",
        "git version x.y",
        "version 2.40.0",
        "",
    ] {
        let error = ensure_supported_git(version).expect_err(version);
        assert!(
            matches!(error, CommandError::UnsupportedGit { .. }),
            "{version:?}"
        );
        let message = error.to_string();
        assert!(
            message.contains(&format!("{:?}", version.trim())),
            "{message}"
        );
        assert!(message.contains("2.34"), "{message}");
        assert!(message.contains("`ort`"), "says why: {message}");
        assert!(
            message.contains("put git 2.34 or newer first on the server's PATH"),
            "says how to fix it: {message}"
        );
        assert!(!message.contains("GIT_CONFIG_COUNT"), "{message}");
    }
}

#[test]
fn create_in_makes_empty_directories_and_checks_the_installed_git() {
    let root = tempfile::TempDir::new().expect("tempdir");
    let git = Git::create_in(root.path()).expect("fresh root");
    assert!(root.path().join("home").is_dir());
    assert!(root.path().join("hooks").is_dir());
    git.check_version().expect("installed git is supported");
    Git::create_in(root.path()).expect("existing empty directories are fine");
}

#[test]
fn create_in_refuses_a_hooks_or_home_directory_that_holds_anything() {
    for dir in ["hooks", "home"] {
        let root = tempfile::TempDir::new().expect("tempdir");
        std::fs::create_dir_all(root.path().join(dir)).expect("dir");
        std::fs::write(root.path().join(dir).join("pre-rebase"), "#!/bin/sh\n").expect("file");
        let error = Git::create_in(root.path()).expect_err("not empty");
        assert!(matches!(error, CommandError::NotEmpty { .. }), "{error}");
        assert!(error.to_string().contains("pre-rebase"), "{error}");
    }
}

#[test]
fn an_added_variable_reaches_every_command_and_cannot_replace_a_fixed_one() {
    let git = git()
        .with_env("GIT_ASKPASS", "/bin/hook".into())
        .with_env("GIT_TERMINAL_PROMPT", "1".into());
    let workspace = workspace();
    let commands = [
        git.clone_command(&sources(), Path::new("/clone")),
        git.clone_test_tree_command(&workspace, Path::new("/tree")),
        git.fetch_fork_command(&workspace, &sources()),
        git.push_command(&workspace, &sources(), &sha('a'), &sha('b')),
        git.head_command(&workspace),
    ];
    for command in commands {
        assert_eq!(
            env_value(&command, "GIT_ASKPASS").as_deref(),
            Some("/bin/hook"),
            "{:?}",
            command.argv
        );
        assert_eq!(
            env_value(&command, "GIT_TERMINAL_PROMPT").as_deref(),
            Some("0"),
            "a fixed variable is not replaced"
        );
    }
}

#[test]
fn without_an_added_variable_the_environment_is_the_fixed_one() {
    let command = git().head_command(&workspace());
    assert_eq!(env_value(&command, "GIT_ASKPASS"), None);
    assert_eq!(
        git().env().len(),
        command.env.len() - 2,
        "GIT_DIR and GIT_WORK_TREE only"
    );
}

#[test]
fn the_candidate_push_replaces_only_its_own_ref_and_never_touches_main() {
    let reference = format!("refs/tessel/candidate/{}", "b".repeat(40));
    let command = git().push_ref_command(
        &workspace(),
        "https://git.example/r.git",
        &sha('b'),
        &reference,
    );
    let words = argv(&command);
    assert!(
        words.contains(&format!("+{}:{reference}", "b".repeat(40))),
        "{words:?}"
    );
    assert!(
        !words.iter().any(|word| word.contains("refs/heads/main")),
        "{words:?}"
    );
}

#[test]
fn each_candidate_delete_carries_its_own_lease_on_the_listed_tip() {
    let (first, second) = (
        format!("refs/tessel/candidate/{}", "1".repeat(40)),
        format!("refs/tessel/candidate/{}", "2".repeat(40)),
    );
    let command = git().delete_refs_command(
        &workspace(),
        "https://git.example/r.git",
        &[(first.clone(), sha('a')), (second.clone(), sha('b'))],
    );
    let words = argv(&command);
    for (reference, tip) in [(&first, 'a'), (&second, 'b')] {
        let lease = format!(
            "--force-with-lease={reference}:{}",
            tip.to_string().repeat(40)
        );
        assert!(words.contains(&lease), "{words:?}");
        assert!(words.contains(&format!(":{reference}")), "{words:?}");
    }
    assert!(!words.contains(&"--force".to_owned()), "{words:?}");
}

#[test]
fn a_listing_of_the_candidate_refs_runs_outside_any_repository() {
    let command = git().ls_remote_command("https://git.example/r.git", "refs/tessel/candidate/*");
    assert_eq!(
        env_value(&command, "GIT_DIR").as_deref(),
        Some("/lander/home")
    );
}

#[test]
fn the_ancestor_question_names_the_base_first_and_the_head_second() {
    let command = git().ancestor_command(&workspace(), &sha('a'), &sha('b'));
    let words = argv(&command);
    let (ancestor, descendant) = ("a".repeat(40), "b".repeat(40));
    assert!(
        words.ends_with(&["--is-ancestor".to_owned(), ancestor, descendant]),
        "{words:?}"
    );
}

#[test]
fn the_object_check_lists_the_head_not_the_base_and_fails_on_a_missing_object() {
    let command = git().objects_present_command(&workspace(), &sha('a'), &sha('b'));
    let words = argv(&command);
    let (base, head) = ("a".repeat(40), "b".repeat(40));
    let tail = ["rev-list", "--objects", "--quiet", "--missing=error"].map(str::to_owned);
    let at = words.iter().position(|w| *w == tail[0]).expect("rev-list");
    assert_eq!(words[at..at + 4], tail, "{words:?}");
    assert_eq!(
        words[at + 4..],
        [head, "--not".to_owned(), base],
        "{words:?}"
    );
}
