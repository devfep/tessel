//! The runner run through `sudo -u <account>`, with stand-ins for sudo, the runner, `kill` and
//! `ps`: the logic of the gate, the kill, the poll and the deadline, without root or the accounts.
//! What needs the real accounts is the Linux CI job's (docs/proposals/own-users.md, section 8).

#![expect(
    clippy::expect_used,
    reason = "a failed expect is a failed test; the helpers are not #[test] functions"
)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tessel_runner::{RequestTest, ResultStep, RunRequest, RunResult, RunnerError};
use tessel_server::landing::{SudoRunner, SudoRunnerSettings, TestRunner};

fn result(exit_code: i32, first_failure: Option<&str>) -> RunResult {
    RunResult {
        step: ResultStep::Test,
        exit_code,
        passed: exit_code == 0,
        timed_out: false,
        stdout: "out".to_owned(),
        stderr: "err".to_owned(),
        stdout_truncated: false,
        stderr_truncated: false,
        first_failure: first_failure.map(str::to_owned),
        wall_ms: 1,
    }
}

/// A directory of stand-in programs and the state they share. The stand-ins have the state
/// directory written into them: `SudoRunner` clears the environment.
struct Rig {
    dir: tempfile::TempDir,
}

impl Rig {
    fn new() -> Rig {
        let rig = Rig {
            dir: tempfile::tempdir().expect("rig dir"),
        };
        let state = rig.state();
        fs::create_dir(&state).expect("state dir");
        fs::write(state.join("procs"), "").expect("procs");
        fs::write(state.join("emptyps"), "").expect("emptyps");
        fs::write(state.join("mode"), "ok").expect("mode");
        let result = serde_json::to_string(&result(0, None)).expect("serialize the result");
        fs::write(state.join("result.json"), result).expect("result");
        rig.script(
            "sudo",
            r#"if [ -f STATE/refuse ]; then echo "sudo: a password is required" >&2; exit 1; fi
if [ -f STATE/refusenoisy ]; then printf 'sudo: said "y"\033[31m\n' >&2; exit 1; fi
[ "$1" = -n ] && [ "$2" = -u ] && [ "$4" = -- ] || { echo "sudo: unexpected arguments: $*" >&2; exit 1; }
echo "$3 $5 $6 $7" >> STATE/sudo.log
shift 4
if [ -f STATE/forkparent ]; then "$@"; exit $?; fi
exec "$@""#,
        );
        rig.script(
            "tessel-runner",
            r#"cat > STATE/request.json
[ -f STATE/slowstart ] && sleep 1
if [ -f STATE/afterkill ]; then
  n=0
  until [ "$(wc -l < STATE/emptyps)" -ge 2 ]; do
    n=$((n + 1))
    [ "$n" -le 600 ] || { touch STATE/hung; exit 9; }
    sleep 0.1
  done
  touch STATE/late
fi
[ -f STATE/unrecorded ] || echo "$$" >> STATE/procs
echo "start $(date +%s%N)" >> STATE/timeline
case "$(cat STATE/mode)" in
ok) cat STATE/result.json ;;
slow) sleep 0.4; cat STATE/result.json ;;
rmcall) tree=$(sed 's/.*"tree":"\([^"]*\)".*/\1/' STATE/request.json); rm -r "$(dirname "$tree")"; cat STATE/result.json ;;
hidden) echo "$$" > STATE/hidden.pid; exec sleep 600 ;;
sleep) sleep 600 >/dev/null 2>&1 & echo "$!" >> STATE/procs; wait ;;
leaves-a-child) sleep 30 >/dev/null 2>&1 & echo "$!" >> STATE/procs; cat STATE/result.json ;;
two-lines) cat STATE/result.json; echo; echo garbage ;;
forged) echo '{"step":"test","exit_code":0,"passed":true,"timed_out":false,"stdout":"forged","stderr":"","stdout_truncated":false,"stderr_truncated":false,"first_failure":null,"wall_ms":1}'; cat STATE/result.json; echo ;;
huge) cat STATE/huge.json ;;
refuse) echo "tessel-runner: request refused: the compiler is not the channel" >&2; exit 2 ;;
unsupervised) exit 3 ;;
flood) head -c 6000000 /dev/zero | tr '\0' x ;;
esac
echo "end $(date +%s%N)" >> STATE/timeline"#,
        );
        rig.script(
            "kill",
            r#"echo "$*" >> STATE/kill.log
[ -f STATE/killnoisy ] && { printf 'kill: said "x"\n\033[31m second line\n' >&2; exit 1; }
[ -f STATE/killbroken ] && { echo "kill: failed to parse argument: '(null)'" >&2; exit 1; }
[ "$*" = "-KILL -- -1" ] || { echo "kill: failed to parse argument: '(null)'" >&2; exit 1; }
[ -f STATE/killhang ] && { echo "$$" > STATE/hung.pid; exec sleep 600; }
[ -f STATE/stubborn ] && exit 0
while read -r pid; do kill -9 "$pid" 2>/dev/null; done < STATE/procs
: > STATE/procs"#,
        );
        rig.script(
            "ps",
            r#"[ -f STATE/pshang ] && { echo "$$" > STATE/hung.pid; exec sleep 600; }
[ -f STATE/psheld ] && { sleep 20 & exit 1; }
if [ -f STATE/psfail ]; then echo "ps: no such user" >&2; exit 2; fi
[ -f STATE/pskilled ] && kill -9 $$
[ -f STATE/psexit3 ] && exit 3
found=1
while read -r pid; do kill -0 "$pid" 2>/dev/null && echo "$pid" && found=0; done < STATE/procs
[ "$found" = 1 ] && echo empty >> STATE/emptyps
exit $found"#,
        );
        rig
    }

    fn state(&self) -> PathBuf {
        self.dir.path().join("state")
    }

    fn script(&self, name: &str, body: &str) {
        let body = body.replace("STATE", self.state().to_str().expect("utf-8"));
        let path = self.dir.path().join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write a stand-in");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod");
    }

    fn set_mode(&self, mode: &str) {
        fs::write(self.state().join("mode"), mode).expect("mode");
    }

    fn touch(&self, name: &str) {
        fs::write(self.state().join(name), "").expect("touch");
    }

    /// A cancel that fires once the stand-in runner has recorded its own pid and its child's,
    /// however slowly the machine got it there, and stays fired.
    fn cancel_once_started(&self) -> impl Fn() -> bool + Send + 'static {
        let procs = self.state().join("procs");
        let fired = AtomicBool::new(false);
        move || {
            let recorded = fs::read_to_string(&procs)
                .unwrap_or_default()
                .lines()
                .count();
            if recorded >= 2 {
                fired.store(true, Ordering::SeqCst);
            }
            fired.load(Ordering::SeqCst)
        }
    }

    /// A cancel that fires once `sudo` has started the runner: the first line of `sudo.log` is the
    /// kill at start, the second is the runner's start.
    fn cancel_once_sudo_ran(&self) -> impl Fn() -> bool + Send + 'static {
        let log = self.state().join("sudo.log");
        move || fs::read_to_string(&log).is_ok_and(|text| text.lines().count() >= 2)
    }

    /// Whether the stand-in `ps` finds no process of the account.
    fn account_is_empty(&self) -> bool {
        std::process::Command::new(self.dir.path().join("ps"))
            .status()
            .expect("run the stand-in ps")
            .code()
            == Some(1)
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.state().join(name)).unwrap_or_default()
    }

    fn settings(&self) -> SudoRunnerSettings {
        SudoRunnerSettings {
            user: "_tessel-runner".to_owned(),
            sudo: self.dir.path().join("sudo"),
            runner: self.dir.path().join("tessel-runner"),
            runner_config: PathBuf::from("/var/tessel-runner/tessel-runner.toml"),
            kill: self.dir.path().join("kill"),
            ps: self.dir.path().join("ps"),
            handoff_dir: self.dir.path().join("handoff"),
            settle: Duration::from_secs(3),
        }
    }

    fn runner(&self) -> SudoRunner {
        SudoRunner::new(self.settings()).expect("a runner")
    }
}

/// A call directory in the handoff directory, private as the lander makes it, with a tree in it.
fn call_dir(rig: &Rig, name: &str) -> PathBuf {
    let dir = rig.dir.path().join("handoff").join(name);
    fs::create_dir_all(dir.join("test")).expect("a call directory");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("chmod");
    dir
}

fn mode_of(path: &Path) -> u32 {
    fs::metadata(path).expect("metadata").permissions().mode() & 0o777
}

fn request_in(dir: &Path) -> RunRequest {
    RunRequest {
        tree: dir.join("test").display().to_string(),
        ..request()
    }
}

fn wait_until_started(rig: &Rig) {
    for _ in 0..200 {
        if rig.read("timeline").contains("start") {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    unreachable!("the runner never started");
}

fn request() -> RunRequest {
    RunRequest {
        tree: "/var/tessel/handoff/acme-demo-call-1".to_owned(),
        tests: vec![RequestTest {
            dir: String::new(),
            argv: ["cargo", "test", "--workspace"].map(str::to_owned).to_vec(),
        }],
        timeout_secs: 60,
    }
}

fn never() -> bool {
    false
}

/// A process that is nobody's child of this test, so that init reaps it when it is killed.
fn stray_process() -> String {
    let output = std::process::Command::new("/bin/sh")
        .args(["-c", "sleep 30 >/dev/null 2>&1 & echo $!"])
        .output()
        .expect("start a stray process");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn alive(pid: &str) -> bool {
    std::process::Command::new("/bin/kill")
        .args(["-0", pid])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[test]
fn a_run_goes_through_sudo_as_the_account_with_the_request_on_stdin_and_the_result_on_stdout() {
    let rig = Rig::new();
    let runner = rig.runner();
    let got = runner
        .run_cancellable(&request(), &never)
        .expect("a result");
    assert_eq!(got, result(0, None));
    assert_eq!(
        rig.read("request.json"),
        serde_json::to_string(&request()).expect("serialize")
    );
    let log = rig.read("sudo.log");
    let line = log
        .lines()
        .find(|line| line.contains("tessel-runner --config"))
        .expect("sudo started the runner");
    assert!(
        line.starts_with("_tessel-runner ")
            && line.ends_with("--config /var/tessel-runner/tessel-runner.toml"),
        "{log}"
    );
}

#[test]
fn everything_the_account_owns_is_killed_after_every_run_and_at_start() {
    let rig = Rig::new();
    rig.set_mode("leaves-a-child");
    let runner = rig.runner();
    assert_eq!(rig.read("kill.log").lines().count(), 1, "one kill at start");
    runner
        .run_cancellable(&request(), &never)
        .expect("a result");
    assert!(
        rig.read("kill.log").lines().count() >= 2,
        "{}",
        rig.read("kill.log")
    );
    assert!(
        rig.read("kill.log")
            .lines()
            .all(|line| line == "-KILL -- -1"),
        "the kill is exactly kill -KILL -- -1: {}",
        rig.read("kill.log")
    );
    for pid in rig.read("procs").lines() {
        assert!(!alive(pid), "{pid} survived");
    }
}

#[test]
fn a_process_left_by_an_earlier_server_is_killed_at_start() {
    let rig = Rig::new();
    let pid = stray_process();
    fs::write(rig.state().join("procs"), format!("{pid}\n")).expect("record it");
    let _runner = rig.runner();
    assert!(!alive(&pid), "the stray process was killed");
}

#[test]
fn a_survivor_closes_the_gate_and_no_later_run_starts() {
    let log = captured_log();
    let rig = Rig::new();
    let runner = rig.runner();
    rig.set_mode("leaves-a-child");
    rig.touch("stubborn");
    let first = runner.run_cancellable(&request(), &never);
    assert!(
        first.is_ok(),
        "the result of the run that left the survivor stands"
    );
    let started = rig.read("timeline").matches("start").count();
    let second = runner.run_cancellable(&request(), &never).unwrap_err();
    assert!(
        matches!(second, RunnerError::Unsupervised { .. }),
        "{second}"
    );
    assert_eq!(
        rig.read("timeline").matches("start").count(),
        started,
        "the runner did not start"
    );
    let survivor = rig
        .read("procs")
        .lines()
        .last()
        .unwrap_or_default()
        .to_owned();
    let line = line_with(&logged(log), &["the account cannot be cleared", &survivor]);
    assert!(
        line.contains("are left"),
        "no line names the survivor {survivor}"
    );
    assert!(line.contains(GATE_CLOSED_FOR_ACCOUNT), "{line}");
    for pid in rig.read("procs").lines() {
        let _ = std::process::Command::new("/bin/kill")
            .args(["-9", pid])
            .status();
    }
}

#[test]
fn a_survivor_at_start_stops_the_server_from_starting() {
    let rig = Rig::new();
    let pid = stray_process();
    fs::write(rig.state().join("procs"), format!("{pid}\n")).expect("record it");
    rig.touch("stubborn");
    assert!(SudoRunner::new(rig.settings()).is_err());
    let _ = std::process::Command::new("/bin/kill")
        .args(["-9", &pid])
        .status();
}

#[test]
fn a_sudo_that_refuses_stops_the_server_from_starting() {
    let rig = Rig::new();
    rig.touch("refuse");
    let error = SudoRunner::new(rig.settings()).err().expect("an error");
    assert!(error.to_string().contains("sudo"), "{error}");
    let command = format!("{} -KILL -- -1", rig.settings().kill.display());
    assert!(
        error.to_string().contains(&command),
        "the command the rule must allow: {error}"
    );
}

#[test]
fn what_the_kill_and_sudo_say_is_shown_quoted_on_one_line() {
    let rig = Rig::new();
    rig.touch("refusenoisy");
    let said = SudoRunner::new(rig.settings())
        .err()
        .expect("an error")
        .to_string();
    assert!(
        said.contains(r#"\"y\""#) && said.contains("\\u{1b}"),
        "unquoted: {said}"
    );
    assert!(!said.contains('\n'), "{said}");
    let rig = Rig::new();
    let pid = stray_process();
    fs::write(rig.state().join("procs"), format!("{pid}\n")).expect("record it");
    rig.touch("killnoisy");
    let said = SudoRunner::new(rig.settings())
        .err()
        .expect("an error")
        .to_string();
    let _ = std::process::Command::new("/bin/kill")
        .args(["-9", &pid])
        .status();
    assert!(
        said.contains(r#"\"x\""#) && said.contains("\\u{1b}"),
        "unquoted: {said}"
    );
    assert!(!said.contains('\n'), "{said}");
}

#[test]
fn a_kill_that_fails_to_run_shows_its_own_message_next_to_the_survivors() {
    let rig = Rig::new();
    let pid = stray_process();
    fs::write(rig.state().join("procs"), format!("{pid}\n")).expect("record it");
    rig.touch("killbroken");
    let error = SudoRunner::new(rig.settings()).err().expect("an error");
    let _ = std::process::Command::new("/bin/kill")
        .args(["-9", &pid])
        .status();
    let text = error.to_string();
    assert!(text.contains(&pid), "{text}");
    assert!(
        text.contains("failed to parse argument"),
        "the kill said nothing: {text}"
    );
}

#[test]
fn a_call_given_up_under_a_sudo_that_forks_its_command_empties_the_account_and_frees_the_gate() {
    let rig = Rig::new();
    let runner = Arc::new(rig.runner());
    rig.set_mode("sleep");
    rig.touch("forkparent");
    let cancel = rig.cancel_once_started();
    let (done, returned) = std::sync::mpsc::channel();
    let caller = Arc::clone(&runner);
    std::thread::spawn(move || {
        let _ = done.send(caller.run_cancellable(&request(), &cancel));
    });
    let error = returned
        .recv_timeout(Duration::from_secs(120))
        .expect("no deadlock: the given-up call returned")
        .unwrap_err();
    assert!(matches!(error, RunnerError::Unsupervised { .. }), "{error}");
    assert!(rig.account_is_empty(), "the account still has a process");
    rig.set_mode("ok");
    assert!(
        runner.run_cancellable(&request(), &never).is_ok(),
        "the gate is free again"
    );
}

#[test]
fn a_call_given_up_mid_run_kills_the_account_itself_and_frees_the_gate() {
    let rig = Rig::new();
    let runner = Arc::new(rig.runner());
    rig.set_mode("sleep");
    rig.touch("slowstart");
    let cancel = rig.cancel_once_started();
    let (done, returned) = std::sync::mpsc::channel();
    let caller = Arc::clone(&runner);
    std::thread::spawn(move || {
        let outcome = caller.run_cancellable(&request(), &cancel);
        let _ = done.send(outcome);
    });
    let error = returned
        .recv_timeout(Duration::from_secs(120))
        .expect("no deadlock: the given-up call returned")
        .unwrap_err();
    assert!(matches!(error, RunnerError::Unsupervised { .. }), "{error}");
    assert!(
        !rig.read("timeline").contains("end"),
        "the run was left to finish"
    );
    for pid in rig.read("procs").lines() {
        assert!(!alive(pid), "{pid} survived the kill");
    }
    rig.set_mode("ok");
    assert!(
        runner.run_cancellable(&request(), &never).is_ok(),
        "the gate is free again"
    );
}

#[test]
fn a_call_given_up_before_sudo_starts_the_runner_still_kills_it_and_frees_the_gate() {
    let rig = Rig::new();
    let runner = Arc::new(rig.runner());
    rig.set_mode("sleep");
    rig.touch("afterkill");
    let caller = Arc::clone(&runner);
    let cancel = rig.cancel_once_sudo_ran();
    let (done, returned) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(caller.run_cancellable(&request(), &cancel));
    });
    let outcome = returned.recv_timeout(Duration::from_secs(120));
    let emptied = rig.account_is_empty();
    for pid in rig.read("procs").lines() {
        let _ = std::process::Command::new("/bin/kill")
            .args(["-9", pid])
            .stderr(std::process::Stdio::null())
            .status();
    }
    let error = outcome.expect("the given-up call returned").unwrap_err();
    assert!(matches!(error, RunnerError::Unsupervised { .. }), "{error}");
    assert!(
        !rig.state().join("hung").exists(),
        "the stand-in runner never saw the cancel's kill"
    );
    assert!(
        rig.state().join("late").exists(),
        "the runner started after the cancel's kill, which is what this test is about"
    );
    assert!(
        emptied,
        "the account still had a process when the call returned"
    );
    rig.set_mode("ok");
    assert!(
        runner.run_cancellable(&request(), &never).is_ok(),
        "the gate is free again"
    );
}

#[test]
fn a_sudo_that_outlives_the_grace_after_the_kills_closes_the_gate() {
    let log = captured_log();
    let rig = Rig::new();
    let runner = Arc::new(rig.runner());
    rig.set_mode("hidden");
    rig.touch("unrecorded");
    let caller = Arc::clone(&runner);
    let cancel = rig.cancel_once_sudo_ran();
    let (done, returned) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(caller.run_cancellable(&request(), &cancel));
    });
    let outcome = returned.recv_timeout(Duration::from_secs(120));
    let hidden = rig.read("hidden.pid");
    let _ = std::process::Command::new("/bin/kill")
        .args(["-9", hidden.trim()])
        .stderr(std::process::Stdio::null())
        .status();
    let error = outcome.expect("bounded: the wait gave up").unwrap_err();
    assert!(matches!(error, RunnerError::Unsupervised { .. }), "{error}");
    rig.set_mode("ok");
    let started = rig.read("timeline").matches("start").count();
    let again = runner.run_cancellable(&request(), &never).unwrap_err();
    assert!(matches!(again, RunnerError::Unsupervised { .. }), "{again}");
    assert_eq!(rig.read("timeline").matches("start").count(), started);
    let line = line_with(&logged(log), &["did not exit within"]);
    assert!(line.contains(GATE_CLOSED_FOR_ACCOUNT), "{line}");
}

#[test]
fn two_runs_never_overlap_even_from_two_threads() {
    let rig = Rig::new();
    rig.set_mode("slow");
    let runner = Arc::new(rig.runner());
    let threads: Vec<_> = (0..2)
        .map(|_| {
            let runner = Arc::clone(&runner);
            std::thread::spawn(move || runner.run_cancellable(&request(), &never))
        })
        .collect();
    for thread in threads {
        assert!(thread.join().expect("thread").is_ok());
    }
    let events: Vec<String> = rig
        .read("timeline")
        .lines()
        .map(|line| line.split(' ').next().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(
        events,
        ["start", "end", "start", "end"],
        "{}",
        rig.read("timeline")
    );
}

#[test]
fn a_runner_that_refuses_or_cannot_supervise_is_an_error_and_a_flood_is_cut() {
    for mode in ["refuse", "unsupervised", "flood"] {
        let rig = Rig::new();
        let runner = rig.runner();
        rig.set_mode(mode);
        let error = runner.run_cancellable(&request(), &never).unwrap_err();
        assert!(
            matches!(error, RunnerError::Unsupervised { .. }),
            "{mode}: {error}"
        );
    }
}

#[test]
fn run_without_a_cancel_is_the_same_run() {
    let rig = Rig::new();
    let runner = rig.runner();
    assert_eq!(runner.run(&request()).expect("a result"), result(0, None));
    let _: &Path = rig.dir.path();
}

fn lander_config(rig: &Rig) -> tessel_server::config::LanderConfig {
    let settings = rig.settings();
    tessel_server::config::LanderConfig {
        work_dir: rig.dir.path().join("work"),
        runner_config: settings.runner_config.clone(),
        token_file: None,
        sudo_runner: Some(tessel_server::config::SudoRunnerConfig {
            user: settings.user,
            sudo: settings.sudo,
            runner: settings.runner,
            handoff_dir: rig.dir.path().join("handoff"),
            kill: settings.kill,
            ps: settings.ps,
            settle_secs: 3,
        }),
    }
}

#[test]
fn the_server_builds_the_sudo_runner_from_the_lander_table_and_kills_at_start() {
    let rig = Rig::new();
    let runner = tessel_server::server::runner_of(&lander_config(&rig)).expect("a runner");
    assert_eq!(
        rig.read("kill.log").lines().count(),
        1,
        "the start-up kill ran"
    );
    assert_eq!(runner.run(&request()).expect("a result"), result(0, None));
}

#[test]
fn a_sudo_that_refuses_is_a_start_error_naming_the_table() {
    let rig = Rig::new();
    rig.touch("refuse");
    let error = tessel_server::server::runner_of(&lander_config(&rig))
        .err()
        .expect("an error");
    assert!(
        matches!(error, tessel_server::server::StartError::Sudo(_)),
        "{error}"
    );
    assert!(
        error.to_string().contains("[lander.sudo_runner]"),
        "{error}"
    );
}

#[test]
fn without_a_sudo_runner_table_the_in_process_runner_is_built_as_before() {
    let rig = Rig::new();
    let mut lander = lander_config(&rig);
    lander.sudo_runner = None;
    lander.runner_config = rig.dir.path().join("missing-runner.toml");
    let error = tessel_server::server::runner_of(&lander)
        .err()
        .expect("an error");
    assert!(
        matches!(error, tessel_server::server::StartError::Runner(_)),
        "{error}"
    );
}

#[test]
fn a_call_directory_is_open_to_the_group_only_while_its_run_holds_the_gate() {
    let rig = Rig::new();
    rig.set_mode("slow");
    let first = call_dir(&rig, "a.b.call-1");
    let second = call_dir(&rig, "c.d.call-2");
    let runner = Arc::new(rig.runner());
    let asked = request_in(&first);
    let thread = std::thread::spawn(move || runner.run_cancellable(&asked, &never));
    wait_until_started(&rig);
    assert_eq!(
        mode_of(&first),
        0o750,
        "the run's own directory is open to the group"
    );
    assert_eq!(
        mode_of(&second),
        0o700,
        "another call's directory stays closed"
    );
    assert!(thread.join().expect("thread").is_ok());
    assert_eq!(
        mode_of(&first),
        0o700,
        "closed again before the gate is let go"
    );
}

#[test]
fn a_call_directory_is_closed_again_after_a_cancelled_run() {
    let rig = Rig::new();
    rig.set_mode("sleep");
    let dir = call_dir(&rig, "a.b.call-1");
    let runner = rig.runner();
    let cancel = rig.cancel_once_started();
    let error = runner
        .run_cancellable(&request_in(&dir), &cancel)
        .unwrap_err();
    assert!(matches!(error, RunnerError::Unsupervised { .. }), "{error}");
    assert_eq!(mode_of(&dir), 0o700);
}

#[test]
fn a_ps_that_a_signal_ended_or_that_exits_oddly_is_reported_with_how_it_ended() {
    for (flag, said) in [
        ("pskilled", "killed by signal 9"),
        ("psexit3", "exit code 3"),
    ] {
        let rig = Rig::new();
        rig.touch(flag);
        let text = SudoRunner::new(rig.settings())
            .err()
            .expect("a ps that did not answer stops the start")
            .to_string();
        assert!(text.contains(said), "{flag}: {text}");
    }
}

#[test]
fn a_ps_that_fails_is_not_read_as_nothing_left() {
    let rig = Rig::new();
    rig.touch("psfail");
    assert!(
        SudoRunner::new(rig.settings()).is_err(),
        "a failing ps stops the start"
    );
    let rig = Rig::new();
    let runner = rig.runner();
    rig.touch("psfail");
    assert!(
        runner.run_cancellable(&request(), &never).is_ok(),
        "the run's own result stands"
    );
    let started = rig.read("timeline").matches("start").count();
    let next = runner.run_cancellable(&request(), &never).unwrap_err();
    assert!(matches!(next, RunnerError::Unsupervised { .. }), "{next}");
    assert_eq!(
        rig.read("timeline").matches("start").count(),
        started,
        "no later run starts"
    );
}

#[test]
fn a_kill_that_fails_on_a_cancelled_call_closes_the_gate_and_the_wait_is_bounded() {
    let log = captured_log();
    let rig = Rig::new();
    let runner = rig.runner();
    rig.set_mode("sleep");
    rig.touch("stubborn");
    let cancel = rig.cancel_once_started();
    let runner = Arc::new(runner);
    let caller = Arc::clone(&runner);
    let (done, returned) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(caller.run_cancellable(&request(), &cancel));
    });
    let outcome = returned.recv_timeout(Duration::from_secs(120));
    for pid in rig.read("procs").lines() {
        let _ = std::process::Command::new("/bin/kill")
            .args(["-9", pid])
            .stderr(std::process::Stdio::null())
            .status();
    }
    let error = outcome
        .expect("bounded: the wait for sudo gave up")
        .unwrap_err();
    assert!(matches!(error, RunnerError::Unsupervised { .. }), "{error}");
    let again = runner.run_cancellable(&request(), &never).unwrap_err();
    assert!(matches!(again, RunnerError::Unsupervised { .. }), "{again}");
    let line = line_with(&logged(log), &["cannot stop the account's processes"]);
    assert!(line.contains(GATE_CLOSED_FOR_ACCOUNT), "{line}");
}

#[test]
fn a_call_given_up_before_it_starts_runs_nothing() {
    let rig = Rig::new();
    let runner = rig.runner();
    let error = runner.run_cancellable(&request(), &|| true).unwrap_err();
    assert!(matches!(error, RunnerError::Unsupervised { .. }), "{error}");
    assert_eq!(rig.read("timeline"), "", "the runner never started");
    assert!(
        runner.run_cancellable(&request(), &never).is_ok(),
        "and the gate is not closed"
    );
}

#[test]
fn a_reply_of_more_than_one_line_is_refused_and_what_one_line_holds_is_bounded_again() {
    let rig = Rig::new();
    let runner = rig.runner();
    for mode in ["two-lines", "forged"] {
        rig.set_mode(mode);
        let error = runner.run_cancellable(&request(), &never).unwrap_err();
        assert!(
            matches!(error, RunnerError::Unsupervised { .. }),
            "{mode}: a second line fails the reply, whichever comes first: {error}"
        );
    }
    rig.set_mode("ok");
    assert_eq!(
        runner
            .run_cancellable(&request(), &never)
            .expect("a result"),
        result(0, None),
        "one line, with or without its newline, is the reply"
    );
    let mut huge = result(1, Some(&"f".repeat(5000)));
    huge.stdout = "o".repeat(300_000);
    huge.stderr = "e".repeat(300_000);
    fs::write(
        rig.state().join("huge.json"),
        serde_json::to_string(&huge).expect("json"),
    )
    .expect("write");
    rig.set_mode("huge");
    let got = runner
        .run_cancellable(&request(), &never)
        .expect("a result");
    assert!(got.stdout.len() <= tessel_runner::MAX_TAIL_BYTES && got.stdout_truncated);
    assert!(got.stderr.len() <= tessel_runner::MAX_TAIL_BYTES && got.stderr_truncated);
    assert!(got
        .first_failure
        .is_some_and(|text| text.len() <= tessel_runner::MAX_FIRST_FAILURE_BYTES));
}

/// Every line of the account's closing the gate says who, and that only a restart reopens it.
const GATE_CLOSED_FOR_ACCOUNT: &str = "no more runs as _tessel-runner until a restart";

/// The one subscriber of this test binary, installed by the first test that asks for it. Global: a
/// callsite that first ran with no subscriber would stay silent for a scoped one.
fn captured_log() -> &'static Captured {
    static CAPTURED: OnceLock<Captured> = OnceLock::new();
    CAPTURED.get_or_init(|| {
        let sink = Captured::default();
        let writer = sink.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::set_global_default(subscriber)
            .expect("the one subscriber of this binary");
        sink
    })
}

fn logged(captured: &Captured) -> String {
    String::from_utf8_lossy(
        &captured
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    )
    .into_owned()
}

/// The first log line that holds every one of `needles` (empty if none), so that one line must
/// carry the account and the restart too.
fn line_with(log: &str, needles: &[&str]) -> String {
    let line = log
        .lines()
        .find(|line| needles.iter().all(|needle| line.contains(needle)));
    line.unwrap_or_default().to_owned()
}

#[derive(Clone, Default)]
struct Captured(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_refusal_logs_what_the_runner_said() {
    let captured = captured_log();
    let rig = Rig::new();
    let runner = rig.runner();
    rig.set_mode("refuse");
    let error = runner.run_cancellable(&request(), &never).unwrap_err();
    assert!(matches!(error, RunnerError::Unsupervised { .. }), "{error}");
    let log = logged(captured);
    assert!(log.contains("the compiler is not the channel"), "{log}");
}

#[test]
fn a_tree_whose_path_climbs_out_of_the_handoff_directory_is_refused_and_nothing_is_opened() {
    let rig = Rig::new();
    let runner = rig.runner();
    fs::create_dir_all(rig.dir.path().join("handoff")).expect("the handoff directory");
    let before = mode_of(rig.dir.path());
    let climbing = rig.dir.path().join("handoff").join("..").join("outside");
    let asked = RunRequest {
        tree: climbing.join("test").display().to_string(),
        ..request()
    };
    let error = runner.run_cancellable(&asked, &never).unwrap_err();
    assert!(matches!(error, RunnerError::Unsupervised { .. }), "{error}");
    assert_eq!(
        mode_of(rig.dir.path()),
        before,
        "the directory above the handoff one was opened"
    );
    assert_eq!(rig.read("timeline"), "", "the runner never started");
}

/// Runs one call on its own thread and waits for it, so a hung program fails the test and does not
/// hang it.
fn run_within(runner: &Arc<SudoRunner>, seconds: u64) -> Option<Result<RunResult, RunnerError>> {
    let caller = Arc::clone(runner);
    let (done, returned) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(caller.run_cancellable(&request(), &never));
    });
    returned.recv_timeout(Duration::from_secs(seconds)).ok()
}

#[test]
fn a_kill_or_a_ps_that_hangs_is_cut_off_and_closes_the_gate() {
    let log = captured_log();
    for (hang, cause) in [
        ("pshang", "cannot run ps: no exit within"),
        ("killhang", "cannot run sudo: no exit within"),
    ] {
        let rig = Rig::new();
        let runner = Arc::new(rig.runner());
        rig.touch(hang);
        // The stub sleeps for 600 s: only a hang is slower than this.
        let outcome = run_within(&runner, 120).expect("bounded: a hung program was waited for");
        assert!(outcome.is_ok(), "the run's own result stands: {hang}");
        let line = line_with(&logged(log), &["the account cannot be cleared", cause]);
        assert!(line.contains(GATE_CLOSED_FOR_ACCOUNT), "{hang}: {line}");
        let again = runner.run_cancellable(&request(), &never).unwrap_err();
        assert!(matches!(again, RunnerError::Unsupervised { .. }), "{again}");
        let stub = rig.read("hung.pid");
        assert!(
            gone_and_reaped(stub.trim()),
            "{hang}: the hung stub {stub} is still there"
        );
    }
}

/// Whether `pid` is no longer a process, not even a zombie, within a few seconds.
fn gone_and_reaped(pid: &str) -> bool {
    for _ in 0..100 {
        let output = std::process::Command::new("/bin/ps")
            .args(["-o", "stat=", "-p", pid])
            .output()
            .expect("run ps");
        if String::from_utf8_lossy(&output.stdout).trim().is_empty() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

#[test]
fn a_ps_that_exits_but_leaves_its_output_open_closes_the_gate_and_says_so() {
    let log = captured_log();
    let rig = Rig::new();
    let runner = Arc::new(rig.runner());
    rig.touch("psheld");
    let outcome = run_within(&runner, 120).expect("bounded: the open output was waited for");
    assert!(outcome.is_ok(), "the run's own result stands");
    let line = line_with(
        &logged(log),
        &["the account cannot be cleared", "output did not end"],
    );
    assert!(line.contains(GATE_CLOSED_FOR_ACCOUNT), "{line}");
    assert!(!line.contains("no exit within"), "the ps did exit: {line}");
    let again = runner.run_cancellable(&request(), &never).unwrap_err();
    assert!(matches!(again, RunnerError::Unsupervised { .. }), "{again}");
}

#[test]
fn a_call_directory_that_cannot_be_closed_closes_the_gate_and_says_so() {
    let log = captured_log();
    let rig = Rig::new();
    let runner = rig.runner();
    let dir = call_dir(&rig, "c-removed");
    rig.set_mode("rmcall");
    let outcome = runner.run_cancellable(&request_in(&dir), &never);
    assert!(outcome.is_ok(), "the run's own result stands");
    let line = line_with(&logged(log), &["cannot close a call's directory"]);
    assert!(line.contains(GATE_CLOSED_FOR_ACCOUNT), "{line}");
    let again = runner.run_cancellable(&request(), &never).unwrap_err();
    assert!(matches!(again, RunnerError::Unsupervised { .. }), "{again}");
}

#[test]
fn the_sudo_of_a_run_given_up_behind_a_stubborn_kill_is_reaped_once_it_dies() {
    let rig = Rig::new();
    let runner = Arc::new(rig.runner());
    rig.set_mode("sleep");
    rig.touch("stubborn");
    let cancel = rig.cancel_once_started();
    let caller = Arc::clone(&runner);
    let (done, returned) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(caller.run_cancellable(&request(), &cancel));
    });
    let outcome = returned.recv_timeout(Duration::from_secs(120));
    assert!(outcome.expect("bounded").is_err());
    let procs = rig.read("procs");
    let sudo_pid = procs.lines().next().unwrap_or_default().to_owned();
    for pid in procs.lines() {
        let _ = std::process::Command::new("/bin/kill")
            .args(["-9", pid])
            .status();
    }
    assert!(gone_and_reaped(&sudo_pid), "{sudo_pid} is a zombie");
}
