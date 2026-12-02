# Configuration reference

This page covers the settings the Rust code reads: the host, `tessel-server`, the lander, the
runner and the CLI. The Cloudflare Worker and its `wrangler.toml` are deleted. The steward
(`tessel-steward/`) is the legacy TypeScript Worker that stays in the repository until M6 deletes
it; nothing on this page configures it.

Every setting Tessel reads, where it is set, its default, what it does, and the code that reads it.
The code references were checked against commit `36b17f2`; the `src/shell.rs` ones were also
re-checked after the Worker's deletion. A setting that is not on this page is not configurable:
the limits in [Fixed limits](#fixed-limits) are constants in the code.

Contents: [`tessel.toml`](#per-repository-tesseltoml-the-gate) ·
[Host settings](#host-settings) · [Server](#server-tessel-server) ·
[Runner](#runner-tessel-runner) · [Agent and worktree](#agent-and-worktree) ·
[CLI commands and flags](#cli-commands-and-flags) · [Fixed limits](#fixed-limits) ·
[What is pluggable](#what-is-pluggable)

## Per repository: `tessel.toml` (the gate)

The gate is the test commands run before a submission merges. A repository declares it in
`tessel.toml` at the root. The server reads the file from the clone of the rebased commit. A
submission that touches the file is refused before any test runs, so that copy is main's and an
agent's fork can neither supply nor change it (`tessel-server/src/landing/ports.rs:57-60`,
`tessel-lander/src/merge.rs:337-375`).

The file is strict. An unknown key, a file over 4096 bytes, invalid TOML, or a command outside the
allowed list makes the whole file invalid (`tessel-lander/src/gate.rs:232-269`).

### Keys

| Key | Type | Default | Effect |
|---|---|---|---|
| `instance` | string, optional | none | Optional; if given, one of `standard-1` to `standard-4`. Checked, never used. |
| `[install]` | table, optional | none | Only `cargo` and `pnpm`. Checked, never run. |
| `install.cargo` | boolean | `false` | Checked, never run. |
| `install.pnpm` | array of at most 4 directories | `[]` | Checked, never run. |
| `[[test]]` | 1 to 6 tables, required | none | The test commands, run in order. The first non-zero exit ends the run. |
| `test.argv` | array of 1 to 24 strings, required | none | The command, run without a shell. |
| `test.dir` | directory | `"."` | Working directory, relative to the repo root. |

Code: keys and limits `tessel-lander/src/gate.rs:13-35`, install parsing `:166-195`, test
parsing `:197-218`. The install step passes without running anything
(`tessel-server/src/landing/ports.rs:126-139`), so the keys under `[install]` have no effect.

### Instances

`instance` may be left out. When it is given it must be one of `standard-1` to `standard-4`, and
`lite` is not accepted
(`tessel-lander/src/gate.rs:37-53,244-260`). The Rust server has no container sizes. It checks the
name and reads it nowhere else, so the tests get the resources of the machine the server runs on.

### Allowed commands

A `test.argv` must be one of (`tessel-lander/src/gate.rs:91-101`):

- `["pnpm", "test"]` exactly;
- `["npm", "test"]` exactly;
- `["cargo", "fmt", "--all", "--check"]` exactly. It asks rustfmt to check and not write. A
  repo's `.cargo/config.toml` can alias `fmt` to a command that runs repo code, as `cargo test`
  runs repo code, so the check holds for cooperating agents;
- `["cargo", "test", ...flags]` where every flag is in this list (`:19-30`): `--workspace`,
  `--locked`, `--offline`, `--no-fail-fast`, `--all-targets`, `--all-features`, `--release`,
  `--lib`, `--bins`, `--tests`.

Not allowed: a `+toolchain` argument, `--config`, `-Z`, `--manifest-path`, `--target`, a `--`
passthrough, environment assignments, and a shell. Each argument must match
`^[A-Za-z0-9._/=:@+,%-]+$` and be at most 200 characters (`:35,116-124`). A directory must be `.` or
`/`-separated segments that start with a letter, digit or `_` and continue with `A-Z a-z 0-9 . _ -`,
so `..` is refused (`:103-114`).

### Without the file

The Rust server has no fallback gate. A trunk with no `tessel.toml` cannot be tested: the landing
is refused with "the trunk has no tessel.toml to say how to test it" in the server log
(`tessel-server/src/landing/ports.rs`). A trunk with an invalid `tessel.toml` is refused the same
way, with the parser's reason, quoted and cut, in the log. Neither is retried: the agent sees
`submit_rejected` with a fixed reason that says the trunk's gate is missing or invalid and an
operator must fix it on main ([Landing](#landing)). A file that exists but cannot be read is still
an infrastructure failure that the core retries. Nothing lands and nothing falls back to another
gate.
`GatePlan` and `read_gate_plan` (`tessel-lander/src/gate.rs:271-309`) model the missing-file case,
and the server does not call them.

### Toolchain and dependencies

The Rust server runs no container. The runner runs the tests with the toolchain and dependencies
already on the machine, as the runner's user ([Runner](#runner-tessel-runner)), and it does not
install or fetch anything. A repository that the server lands needs its dependencies present on
that machine. The runner opens no network connection itself and does not block one for the tests
it runs.

### Time budget

The server's landing path does not run the install step, so `[install]` costs no time
(`tessel-server/src/landing/ports.rs:126-139`). All `[[test]]` commands share one deadline. It is
the call's remaining time less 5 seconds and at least 1 second
(`tessel-server/src/landing/deadline.rs:43-48`), cut to `timeout_secs` of `tessel-runner.toml` if
that is smaller (`tessel-runner/src/request.rs:83`; the default, 1800 s, is at
`tessel-runner/src/config.rs:23`). There is no separate share per command. A run that reaches the
deadline is killed and reported with exit code 137 and `timed_out` set, not as a failing test
(`tessel-runner/src/supervise.rs:26,86-100`).

### Who may change the gate

No route changes `tessel.toml` through a submission. The lander looks at the files the rebased
commit changes before it runs any repo code and before it checks the claim's scopes
(`tessel-lander/src/merge.rs:337-353`, called at `:408`).

| Path | Result | Code |
|---|---|---|
| A submission touching `tessel.toml` | Refused as `GateChanged` | `mod.rs:341`, `answer.rs:87-89` |
| A change to `tessel.toml` | A pull request the owner merges | `BUILD-PROTOCOL.md` §2 |

In the table, `mod.rs` and `answer.rs` are in `tessel-server/src/landing/`, and
`BUILD-PROTOCOL.md` is in `docs/`. A refused submission runs no tests. The agent gets
`submit_rejected` with the reason "changes the gate (tessel.toml); the server's lander refuses it,
so change it in a pull request that the repository's owner merges" (`src/merge.rs:328-333`).

The lander also has an admin policy, `MergePolicy::Admin` (`tessel-lander/src/merge.rs:86-89`).
It would accept a valid new `tessel.toml`, refuse an invalid one as `GateInvalid`, and skip the
tests when the diff touches only that file (`:349-373`, `:602`). Nothing issues it: the only
callers outside `tessel-lander/tests/merge_steps.rs` build `MergePolicy::Submission`
(`tessel-server/src/landing/mod.rs:341`). The server maps `GateInvalid` to the same refusal as
`GateChanged` (`answer.rs:87`) but cannot reach it.

### Example

A `tessel.toml` for a Rust workspace with a web directory. The server checks the `[install]`
table and runs no install:

```toml
instance = "standard-4"

[install]
cargo = true
pnpm = ["web"]

[[test]]
argv = ["cargo", "test", "--workspace", "--locked", "--offline", "--no-fail-fast"]
```

## Host settings

The host reads four settings when it builds the core (`HostConfig`, `src/host/mod.rs`). They keep
the names of the Worker's old variables. `tessel-server` supplies `run`, `reviewers` and
`sensitive` from each [`[[repository]]`](#server-tessel-server); it has no key for
`shadow_enabled`, so it never enables shadow claims.

| Name | `HostConfig` field | If unset | Read | Effect |
|---|---|---|---|---|
| `RUN` | `run` | A repo with no stored state fails to load: "the RUN variable is missing or empty" | Only when a repo has no stored state | Run tag stamped on every event. A repo keeps the run it was created with (`src/shell.rs:235-238`). |
| `SHADOW_ENABLED` | `shadow_enabled` | `false` | Only when a repo has no stored state | Allows `on_conflict: shadow` claims. When `false`, such a claim is refused with `shadow_disabled` (`src/coordinator.rs:772`). Only exactly `"true"` or `"false"` is accepted (`src/shell.rs:227`). No `tessel` command sends shadow claims. |
| `REVIEWERS` | `reviewers` | Nobody may review | Every load | Comma-separated agent ids allowed to decide a held submission. An id needs the agent-id form (`A-Z a-z 0-9 . _ -`, first a letter or digit, at most 128 bytes) (`src/shell.rs:148`). |
| `SENSITIVE` | `sensitive` | No sensitive paths | Every load | Comma-separated path prefixes. A submission that touches a path starting with one is held for review (`src/protocol.rs:694-728`). |

`RUN` and `SHADOW_ENABLED` are fixed per repo when its state is first created. Changing them later
does not change an existing repo. `REVIEWERS` and `SENSITIVE` are applied each time the host loads
a repo (`src/shell.rs:235-257`, `src/host/core_slot.rs`), so a change takes effect for existing
repos at their next load.

### Failure behaviour

| Bad value | Result | Code |
|---|---|---|
| `REVIEWERS` is malformed (an empty entry, or an id that is not an agent id) | Nobody can review. Work that needs review stays held. The error is logged without the value. | `src/shell.rs:166` |
| `SENSITIVE` is malformed (an empty entry, a leading `/`, a `..` segment, a `*`) | Every submission is held for review: the empty prefix matches every path. Logged without the value. | `src/shell.rs:177-205` |
| `SHADOW_ENABLED` is neither `"true"` nor `"false"` | A new repo fails to load. | `src/shell.rs:227` |
| `RUN` missing or empty | A new repo fails to load. | `src/shell.rs:105` |

`SENSITIVE` entries are plain prefixes with no globs. End a directory with `/`: `src/auth` also
matches `src/authz.rs`.

### What holds a submission for review

A submission merges unattended unless one of these applies (`src/protocol.rs:694-728`):

| Reason | Condition |
|---|---|
| `signature_change` | A touched scope is in `edit_signature` mode. |
| `sensitive_path` | A touched path starts with a `SENSITIVE` entry (`sensitive` in the server's `[[repository]]`). |
| `threatens_assumptions` | The work threatens an assumption another agent declared. |
| `no_test_evidence` | The submission carries no `--evidence`. |

`--evidence` is self-reported. The coordinator accepts any non-empty evidence list
(`src/coordinator.rs:1271`); the CLI drops blank entries (`tessel-cli/src/submit.rs:63-75`).
Nothing checks that the tests ran.

## Server: `tessel-server`

`tessel-server serve --config <file>` reads one TOML file. An unknown key, in the file or in a
table, makes it invalid, and an error names the file and the key.

A relative path is relative to the directory `tessel-server serve` starts in. `store_dir`,
`work_dir`, `runner_config`, `token_file` and a `remote` or `fork` that is a path (not a URL or a
`host:path` address) are made absolute once at start, so removing that directory later does not
affect the server. `[identity]` `keys` is read only at start.

| Key | Type | Default | Effect |
|---|---|---|---|
| `listen` | socket address | required | Where the server listens, `127.0.0.1:7878` for example. |
| `store_dir` | path | required | The directory of stores, one SQLite file per repository, and the lock that keeps a second server out. |
| `[[repository]]` `tenant`, `name`, `run` | names | at least one | A repository this server serves, and the run its evidence log is named for. `tenant` and `name` are lowercase letters, digits and interior hyphens, at most 63 characters. |
| `[[repository]]` `lease_ms` | milliseconds, 1000 to 600000 | 30000 | How long a claim lives without a heartbeat. The daemon reads it from `Welcome` and heartbeats every third of it; a stall of the coordinator longer than the lease lapses open claims ([A stalled coordinator](#a-stalled-coordinator-lapses-open-claims)). `tessel-server/src/config.rs:153`, `src/host/mod.rs:208`. |
| `[[repository]]` `reviewers` | array of agent names | `[]` | The agents that may approve or reject a held submission, which is what `tessel review` does. Empty: nobody may, and a held submission stays held. Each entry is a lowercase agent name (`a-z 0-9 . _ -`, first a letter or digit); a bad entry, an uppercase one included, makes the file invalid and the error names the file, the repository and the key. Read as `REVIEWERS` above. |
| `[[repository]]` `sensitive` | array of path prefixes | `[]` | A submission that touches a path starting with an entry is held for review. No globs; end a directory with `/`. A bad entry (empty, a leading `/`, a `..` segment, a `*`, a comma, a space at either end) makes the file invalid, naming the file, the repository and the key. Read as `SENSITIVE` above. |
| `[[repository]]` `remote` | path or URL | none | The git remote main lives on. A repository with a `remote` is landed by the server ([Landing](#landing)); one without has no lander and every merge is refused. A path needs no credential. An `https://` URL on a host that needs one works with `[lander]` `token_file`; without it the server logs once at start that landings on the repository push without a credential, and git's push is refused by a host that requires one. Plain `http://` is accepted here and refused by git (the lander allows only `https`, `ssh` and `file`). |
| `[[repository]]` `fork` | path or URL with `{agent}` | required with `remote` | Where an agent's fork is, `{agent}` standing for the agent's name, as in the swarm's `<forks>/<agent>.git`: `/srv/forks/{agent}.git`. `{agent}` must appear exactly once, never in the host of a URL, and `fork` without `remote` is invalid; the error names the file and the key. The name is substituted only if it passes the server's agent-name rule (the one the verifier enforces: lowercase letters, digits, `.`, `_` and `-`, starting with a letter or digit, at most 128 bytes), checked again at every call; any other name is refused as a missing fork and no path is made. Agent names are lowercase at this server (the verifier, `admin token`, `reviewers` and the fork template all refuse any other), so two names can never share a fork on a case-insensitive filesystem or a git host that folds case. The agent pushes the commit to a branch of the fork before `tessel submit`. A URL is validated like a path, and the fetch of a private fork uses `token_file`. |
| `[lander]` `work_dir` | path | required with a `remote` | Where clones live while a call runs, under `<work_dir>/<tenant>/<repo>/`. The directory is the server's: it removes what a killed server left there when it starts. |
| `[lander]` `runner_config` | path | required with a `remote` | The `tessel-runner.toml` the tests run under ([Runner](#runner-tessel-runner)). It is checked when the server starts, so a file the runner would refuse stops the server, and again before every run. |
| `[lander.sudo_runner]` | table | none | Run the tests as another account through `sudo` ([Runner](#runner-tessel-runner)) instead of in this process. With it, `runner_config` is the path the sudoers rule allows the runner to be given, and the server stops at start if `sudo` refuses or a process of the account survives a `kill -KILL -- -1`. |
| `[lander.sudo_runner]` `user`, `sudo`, `runner`, `kill`, `ps` | account name, paths | `_tessel-runner`, `/usr/bin/sudo`, `/opt/tessel/bin/tessel-runner`, `/bin/kill`, `/bin/ps` | The account and the programs. Every path is absolute, because the sudoers rule pins them. |
| `[lander.sudo_runner]` `handoff_dir` | path | `/var/tessel/handoff` | Where each call makes the tree to test, in a directory named `<tenant>-<repo>-call-<n>`. The server removes it with the call and removes a killed server's at start. |
| `[lander.sudo_runner]` `settle_secs` | seconds | 10 | How long processes of the account may take to disappear after a kill, from 1 to 60. One `kill` or `ps` that takes longer is cut off and counts as a failure. |
| `[lander]` `token_file` | path | none | A file holding the git host's token, for a `remote` or `fork` that is a URL which needs one. At start, and again before every call, the file must exist, be a regular file with no group or other permission bits (mode 0600) and be non-empty after one trailing newline is dropped; otherwise the server does not start, or the call ends as `Unknown`, and the error names the file and the key, never any content. Git reads it through its askpass hook: the user name `x-access-token` and the file's content, read when git asks, so a replaced file takes effect on the next git command. The token is in no argument, URL, environment value, log line or error; the environment carries only the file's path. The hook answers only a prompt whose host (the URL's authority without user information, lowercased) equals the host of the `remote` or the `fork`, so a look-alike such as `github.com.evil.com` gets nothing, and a token with a line break inside is refused. The file's owner and its directory's mode are not checked: only the file's mode, re-checked on the open handle at each prompt (the target's mode for a symlink). On Linux the hook is named by the server's executable path, so a server left running across a binary upgrade cannot answer prompts until it is restarted. The tests the runner runs are the server's user and can read the file ([Landing](#landing)). |
| `[identity]` `keys` | path | none | The directory of Ed25519 keys. |
| `[identity]` `audience` | name | none | The `aud` a token must carry. |

Without an `[identity]` table the server logs one warning at start and answers 401 on every
authenticated route. A `[lander]` table without a repository that names a `remote` makes the file
invalid, and so does a `remote` without the table; the error names the file, the table and the key.

The server has no dashboard, review page, sign-in provider or HTTP admin route. Its routes are
`ws`, `summary` and `trunk-moved` (`tessel-server/src/ws.rs:1-13`), `tessel-server admin` runs on
the command line, and a reviewer decides with `tessel review`.

### Landing

A merge is three calls, each with a dispatch id of its own
(`docs/proposals/candidate-ref.md`), and for a repository with a `remote` the server answers them in
process with the lander and the runner. `Prepare`, in order:

1. Read main's head from the remote and pin it.
2. Clone main, fetch every branch of the agent's fork and check that some branch contains the
   commit.
3. Rebase the commit onto main with a fixed committer, so a retry gives the same commit.
4. Check the claim covers every changed file and that `tessel.toml` is untouched.
5. Push the rebased head to `refs/tessel/candidate/<head>` on the remote, then delete the other
   candidate refs there (at most 50 a time). Main does not move, and the answer is `Prepared`
   with the base and the head. The core stores the head before it makes the next call.

`Test` makes a repository of its own from that ref, with no clone that was ever pushed from, and
runs the trunk's `[[test]]` commands there with the runner. The install step is not run: the machine's
own toolchain and dependencies are used, and `[install]` in `tessel.toml` is ignored. A trunk with
no valid `tessel.toml` cannot be tested, so nothing lands; the server logs why.

`Land` reads the ref first, then clones main, fetches the ref, checks that its tip is the head and
that the base is in the head's history, pushes main with a compare-and-swap on the base, reads main
back by ancestry and deletes the ref. Only a head found on main is answered as landed, and a head
that is already on main is answered so without a push. With `token_file` set, every git command of
the landing (the clones, the fork fetch, the candidate and main pushes and the read-back) gets the
token from the file through git's askpass hook, `tessel-server` itself run by git; nothing is
minted and nothing is revoked.

| Outcome | The host is told | The agent sees |
|---|---|---|
| The head is on the candidate ref | `Prepared`, so the core tests it next | nothing yet |
| The tests passed on the candidate | `Tested`, so the core lands it next | nothing yet |
| Main holds the head after the push | `Landed`, so the claim merges | `merged` with the head |
| The candidate ref is gone, or is not the head, and main does not hold the head; or the head is not built on its base | `CandidateMissing`, so the core prepares again, counted as an infrastructure failure | nothing; after three retries, `submit_rejected` as infrastructure |
| The commit conflicts with main | refused | `submit_rejected`, the number of files that conflicted |
| The change is not covered by the claim, or touches `tessel.toml` | refused | `submit_rejected` with the fixed reason |
| The tests failed | refused | `submit_rejected` with the exit code and no test output |
| The trunk's `tessel.toml` is missing or not a valid gate | refused, the parser's error to the log | `submit_rejected` with the fixed reason, not retried |
| The commit is not on the agent's fork | refused | `submit_rejected` with the fixed reason |
| Main moved under a `Land`: after the push, main is at neither the base nor the head, and the head is not on it (ancestry exits 1) | `Unknown`, so the core reconciles | nothing yet |
| Main moved between the pin and the clone of a `Prepare` | `MainMoved`, counted as contention, not as an infrastructure failure, and retried after a backoff of 2, 6, 18, then 54 seconds; a claim already in doubt is reconciled first | nothing; the fifth move rejects it: `submit_rejected`, "main moved under the merge 5 times: contention, not a code failure; submit again" |
| A `Prepare` or a `Test` that did not finish: a clone, a push, a runner that refuses to start, a timeout | `Unknown`, which the core counts and retries | nothing; after three retries, `submit_rejected` as infrastructure |
| A `Land` that did not finish: a clone, a push, a lost reply, a timeout, or a read-back of main after the push that could not fetch or ask ancestry | `Unknown`, so the core reconciles | nothing, and `tessel status` shows the landing in doubt and for how long; never `submit_rejected` for it |

The first failing test, the conflicting file names (with their total) and every infrastructure
error go to the server log, cut to a length and quoted, and never to an agent. A submission whose
main already holds the same change is answered as merged at main's head.

Each call is bounded by its own deadline from when the host issued it: 5 minutes for `Prepare` and
for `Land`, 13 for `Test`. The tests get what is left of theirs less 5 seconds, and never more than
`timeout_secs` of the runner's configuration. A call still running at its deadline is answered
`Unknown`, its clones are removed, and what it left running cannot write to the remote.

A `Land` answered `Unknown` may have moved main, so it is not an attempt and never rejects the
work. The core keeps the merge in flight under the `Land`'s dispatch id and asks `Reconcile`: is
the journaled head an ancestor of main, and where is main. If it is, the work landed, from the
base the `Land` leased. If it is not and main is still at that base, the same `Land` goes out
again, with the same base and head, so it pushes the candidate ref already journaled. If main is
elsewhere the head cannot land any more, and the claim goes back to `Prepare` as contention (it
counts toward the limit on `main_moved`, not the infrastructure limit). An `Unknown` from the
`Land` or from the `Reconcile` waits the infrastructure backoff (10, 30, then 90 seconds) before
the next `Reconcile`, so the doubt is paced, not bounded. When the lander cannot answer, the
operator stops the server, reads main, and runs
`tessel-server admin resolve <claim> --landed` or `--not-landed` against the stopped server
(the store is locked while it runs), then starts it; the core applies the answer as it would a
`Reconcile`'s.

A server killed mid-merge is woken for each repository with stored state when it restarts and
finds the merge in flight. A `Prepare` is counted as one infrastructure failure and made again
after the first backoff, 10 seconds. A `Test` is counted and sent again at once, with the same
head, because the candidate ref survives the restart; if the ref is gone the answer is
`CandidateMissing` and the claim goes back to `Prepare`. A `Land` is reconciled at once and not
counted. A marker written before the staged landing carries no stage, so its one whole-merge call
may already have pushed: it is counted once and the claim is in doubt, so the new `Prepare`
reads main first and a work main already holds is landed from the main recorded at that dispatch.

Which build does this: main from `05b6ec1` (the staged landing) and, with P1-CORE-RECONCILE, the
reconcile above. The dogfood server runs `455c889`, which predates both, until it is upgraded by
the rules in [Upgrading the server](dogfood.md#upgrading-the-server); its core makes the whole
merge in one `Prepare` and has no `Land` to reconcile.

When the server starts, a repository with a `remote` and no head reads main's head once, so the
head is main's before the first agent says hello. If main cannot be read then, or a hello arrives
first, the head is the base that hello declared, as before; a later wake of the repository reads
again while it has no head. A head that is only the base a hello declared records no main for a
merge and queues no trial of a closed race: the race stays undecided until a read answers or four
reads have failed. While a read is owed it is read again, at 10 s, 30 s and then every 90 s for as
long as it fails. Each closed race counts the failed reads from when it closed, starting from the
failures the reads already had, so a race that closes after four have failed waits for the next
read, at most 90 s, and is judged on it if it fails; a trunk poke does not restart the count. The
race is then judged with the tests unknown: an entrant of a `tests_pass` race that no trial judged
is rejected with "the tests gave no result, so no trial judged this entry", not "lost the race".
The log says it once per race, when it is decided: `race <n> was judged with the tests unknown: no
trial result for claim <m>`. A failed read is logged with its cause (`head call failed: no usable
answer`, `... no head in the answer`, `... refused` for a refusal that is not a rule,
`... refused by a rule (<Rule>)` for a rule other than `NoLander`), and the first closed race that
waits is logged once. `... no lander` appears only from a port that says it reads heads and then
refuses with `NoLander`.

A repository without a `remote` has no lander and its port cannot read a head. The server tells
the core so: it owes no head read, makes no head call and logs no refused read, and a closed race
is judged at once with the tests unknown and the line above. A repository that has a head waits
for nothing.

The runner has no sandbox until M5. A trunk's test command runs as the runner's user, which is the
server's user, and can write to a path `remote` and read the `token_file`, which a landing does not
prevent: use this only for a repository whose tests you trust, and scope the token to the
repositories it lands on.

No evidence record is written until P1-EVIDENCE. After a landing the server tells the host main
moved, as the `trunk-moved` route does for a push it did not make; the route stays for those.

### Identity

A token is `<payload>.<signature>`, sent as `Authorization: Bearer <token>`. The payload is
base64url, without padding, of the JSON `{"v":1,"kid":..,"aud":..,"tenant":..,"repo":..,
"agent":..,"role":"agent"|"service","exp_ms":..}`. The signature is Ed25519 over the payload text
as sent, made with the secret key of `kid`. The server checks, in this order, the size (at most
1 KiB), the shape, the version, that `kid` is known, the signature, `aud`, `tenant`, `repo`, the
agent name, the role and `exp_ms`. Every refusal is a 401 with the same body; the reason is
logged and never carries the token.

The key directory holds `<kid>.key`, the secret seed, written with mode 0600, and `<kid>.pub`. A
`kid` is a lowercase name such as `2026-10`. The server loads every `.pub` file at start and
never reads a `.key` file. To rotate, run `admin keygen` for a new `kid`, switch minting to it,
restart, and remove the old `.pub` once its tokens have expired: until then both verify. A `kid`
whose file is removed is refused after the next start. There is no deny-list: a token is valid
until it expires or its `kid` is removed.

An agent name is lowercase: 1 to 128 characters from `a-z 0-9 . _ -`, the first a letter or
digit. The wire protocol also allows `A-Z`; this server does not, so that two names never differ
only by case. `admin token` refuses any other name, naming `--agent` and the rule, and the
verifier refuses a token whose `agent` is not lowercase, as a 401 with the same body. A token
minted before this rule for a name with an uppercase letter stops working: mint a new one for the
lowercase name.

`lander`, `runner` and `server` are reserved service names. A token for one has `role` `service`
and is minted only with `--service`; a token for any other name has `role` `agent`; one that
mixes the two is refused, when it is minted and when it is checked. `ws` and `summary` admit
agents only. `trunk-moved` admits the `lander` only.

| Command | Effect |
|---|---|
| `tessel-server admin keygen --config <file> --kid <kid>` | Writes `<kid>.key` and `<kid>.pub` into `[identity] keys`, creating the directory. Refuses to overwrite either file. |
| `tessel-server admin token --config <file> --kid <kid> --tenant <t> --repo <r> --agent <a> [--ttl <duration>] [--service]` | Prints a token on standard output and nothing else, and never logs it. `--ttl` is `30m`, `12h` or `7d` and defaults to `24h`. |

## Runner: `tessel-runner`

`tessel-runner [--config <file>]` runs a repository's test commands for one trusted user on their
own machine. It reads one request as JSON on standard input and writes one result as JSON on
standard output. `tessel-server` calls the same library in process for a landing
([Landing](#landing)). It runs no git and
opens no network connection. The configuration file is `tessel-runner.toml` in the working
directory unless `--config` names another. An unknown key makes it invalid.

| Key | Type | Default | Effect |
|---|---|---|---|
| `[runner]` `user` | login name | required | The one user the runner starts for. |
| `[runner]` `timeout_secs` | seconds | 1800 | The longest any run may take, from 1 to 86400; a request may ask for less. |
| `[runner]` `work_dir`, `handoff_dir` | absolute paths | none | Together, they make a sandbox: the runner copies the tree from `handoff_dir` into `work_dir` and runs the tests there. |
| `[runner]` `path` | `PATH` value | required in a sandbox | The `PATH` of a test command. |
| `[runner]` `cargo_home`, `tmpdir` | absolute paths | none | The `CARGO_HOME` and `TMPDIR` of a test command, in a sandbox. |
| `[runner]` `max_processes` | number | 1024 | In a sandbox, the ceiling on the account's processes, soft and hard. Core files are turned off. |
| `[runner]` `sweep_dirs` | absolute paths | `/tmp`, `/var/tmp`, `/Users/Shared`, the per-user temporary directories | In a sandbox, the directories the runner clears of its own account's files at the start of each run. |

The runner refuses to start unless the file exists, is a regular file (not a link) owned by root
or by the effective user that group and other cannot write (and with no setuid, setgid or sticky
bit), and `user` equals the login of the effective uid. A root-owned file is the one a service
account cannot rewrite. A sandbox does not start as root. The login comes
from the password database (`getpwuid_r`), never from `$USER`. A refusal exits 2 with one fixed
line on standard error that names the file and, where it applies, the key.

The request is `{ "tree": "<absolute path>", "tests": [{ "dir": "<relative or empty>", "argv":
[...] }], "timeout_secs": n }`. `tests` is the `[[test]]` list of the trunk's `tessel.toml`, parsed
by the sender. The runner checks every entry again with the lander's parser, so only the commands
the gate allows run. `tree` must be a directory the effective user owns, or, in a sandbox, a
directory inside `handoff_dir` or `work_dir`, and every `dir` must stay inside it: `..`, an absolute `dir` and a link out of the tree are refused. A refused request runs
nothing and exits 2.

The commands run in order, each in `tree/dir`, and the run stops at the first one that does not
exit 0. The whole run, reading the output included, is under one timeout; on timeout the process
group is killed and no child is left behind. A command gets standard input closed and exactly
this environment, taken from the runner's own: `PATH`, `HOME`, `CARGO_HOME`, `RUSTUP_HOME` and
`TMPDIR`. Nothing else reaches it, `TESSEL_TOKEN` included. In a sandbox the environment comes
from the configuration file alone: `PATH`, `CARGO_HOME` and `TMPDIR` as it names them, and
`HOME=/var/empty`.

In a sandbox, each run first empties `work_dir` and the temporary directory (clearing `uchg`
flags and ACLs), and removes its account's files from `sweep_dirs`. It copies the tree from
`handoff_dir` into `work_dir/tree` with plain file copies (links stay links and are not followed),
checks that the `rustc` on its `PATH` is the version named by the tree's `rust-toolchain.toml` (a
different version is refused, exit 2; a channel that is not a version is not compared), and runs
there. The binary lowers the account's process limit before it reads the request.

The result is `{ "step": "test", "exit_code", "passed", "timed_out", "stdout", "stderr",
"stdout_truncated", "stderr_truncated", "first_failure", "wall_ms" }`. `passed` is true only for
exit 0 without a timeout. A run killed at its timeout has `timed_out` true and exit code 137.
An exit code of 137 with `timed_out` false came from the command itself and is not a timeout.
`stdout` and `stderr` hold the last 256 KiB of each stream, with the matching `_truncated` flag
set when the start was cut. `first_failure` is the first failing test's block from cargo's
output, at most 1,500 bytes, or `null`. It is untrusted text for a person to read, never an input
to pass or fail.

| Exit code | Meaning |
|---|---|
| 0 | A run completed. Pass or fail is in the result. |
| 2 | Refused before anything ran: the configuration, the user or the request. |
| 3 | The run could not be supervised, for example the command could not start. |

Without a sandbox, the commands run with the privileges of the user who started the runner, and a
command that leaves its process group outlives the kill. With `[lander.sudo_runner]` the server
starts the runner as its own account through `sudo -n -u <user> <runner> --config <runner_config>`
(`docs/proposals/own-users.md`), one run at a time across every repository, and after each run it
runs `kill -KILL -- -1` as that account and polls `ps -U <user>` until nothing is left. If a process
survives, or `ps` or the kill fails or takes longer than `settle_secs`, the gate stays closed and no
later run starts. So does a call whose `sudo` cannot be waited for, a call past its deadline whose
`sudo` is still there 15 s after the kills, or a call directory that cannot be closed. A closed gate
stays shut until the server restarts; each cause logs a line ending `no more runs as <user> until a
restart`. The gate does
not see launchd, cron or at jobs that are not running; `scripts/dogfood/check-own-users.sh` denies
and probes those. The runner's reply must be exactly one line followed by the end of its output; a second line, from
a process of the same account writing into the stream, fails the reply (on Linux the runner also
makes itself undumpable at start). Removing the account's files from `sweep_dirs` is best effort: an
entry it cannot delete, in a directory of another user's that it cannot write, stays and does not
fail the run. A call's directory in `handoff_dir` is mode 0700, opened to the runner's group
(0750) only while its own run holds the gate, and closed again before the gate is let go; on
Linux give `handoff_dir` the setgid bit so that the group is inherited. A call past its deadline kills the
account itself. The layout and the sudoers rule are `scripts/dogfood/install.sh`'s.

## Agent and worktree

Four values identify an agent. They are read by the CLI and the daemon from `.tessel/config.toml`
in the worktree and from the environment (`tessel-cli/src/config.rs:77-123`).

| Key (`.tessel/config.toml`) | Environment | Rule |
|---|---|---|
| `coordinator` | `TESSEL_COORDINATOR` | A `ws://` or `wss://` base URL. A trailing `/` is removed. |
| `repo` | `TESSEL_REPO` | Letters, digits, `.`, `_`, `-`; first a letter or digit. At most 128 characters on the servers. |
| `agent` | `TESSEL_AGENT` | Same rule as `repo`. |
| `token` | `TESSEL_TOKEN` | The identity token for this repo and this agent. Secret. |

The file allows only these four keys (`config.rs:67`). An empty value counts as unset. The file is
mode `0600` (`init.rs:306`) and `tessel init` adds `.tessel/` to `.git/info/exclude`
(`init.rs:356`). Never print, log or commit it.

### Other environment variables

| Variable | Default | Effect | Code |
|---|---|---|---|
| `XDG_RUNTIME_DIR` | the system temp directory | Base directory of the daemon socket, `<base>/tessel-<uid>/<hash of worktree>.sock` (mode 0700). The socket path may be at most 100 bytes. | `tessel-cli/src/worktree.rs:152-156,198` |
| `CLAUDE_PROJECT_DIR` | unset | The worktree a hook guards when `--root` is not given. `tessel hook install` writes `--root`, so this is a fallback. | `tessel-cli/src/commands.rs:659-664` |

### Precedence

| Command | Order, highest first |
|---|---|
| `tessel init` | Flag (`--coordinator`, `--repo`, `--agent`), then `.tessel/config.toml`, then `TESSEL_*` (`init.rs:179-186`). |
| Every other command | `.tessel/config.toml`, then `TESSEL_*`, key by key (`config.rs:79-87`). They have no flags for these values. |

### `tessel init`

`tessel init --coordinator <ws://… or wss://…> --repo <name> --agent <name>` writes the config, the
ignore rule, the Claude Code hooks and the git hooks. It is safe to rerun
(`tessel-cli/src/init.rs:36-49,102-125`).

For a `tessel-server` on this machine, pass `--coordinator ws://127.0.0.1:7878/tenant/<tenant>`.
The CLI appends `/repo/<repo>/ws` to it (`tessel-server/src/ws.rs:1-15`).

Where the token comes from, first match wins (`init.rs:210-240`):

1. The `token` already in `.tessel/config.toml`, when its repo and agent are the ones being set up.
2. `TESSEL_TOKEN`.

With neither, `init` writes nothing and fails with the command that mints one:
`tessel-server admin token --config <file> --kid <kid> --tenant <t> --repo <r> --agent <a>`
(see [Identity](#identity)).

The operator mints the identity token and gives the agent only `TESSEL_TOKEN`. The key files stay
out of the agent's environment: with one an agent could sign a reviewer's token.

## CLI commands and flags

Flags are from `tessel-cli/src/main.rs`.

### `tessel start <summary> [--task <ref>]`

Starts the worktree's daemon and records the intent, one line other agents see when they are
denied (`main.rs:47-52`).

### `tessel claim <scope>... [flags]`

| Flag | Default | Effect |
|---|---|---|
| `<scope>...` | required | One or more scopes. Each is its own argument. |
| `--mode` | `edit-body` | `depend`, `edit-body`, `edit-signature` or `create` (`main.rs:58`). On the wire these are `depend`, `edit_body`, `edit_signature`, `create`. |
| `--wait` | off | Queue behind the holder instead of failing. Allowed only when the agent holds no other claim; otherwise the coordinator refuses with `wait_while_holding` (`src/coordinator.rs:799-806`). An agent with a queued request may not claim at all (`:768-771`). Exit 4 when queued. |
| `--assume "<text>"` | none | Behaviour relied on but not owned in the first scope. Repeatable. Attaches to a new claim. |
| `--new` | off | Make a separate claim instead of adding the scopes to the one open claim. |
| `--into <claim>` | none | Add the scopes to this open claim of the agent (an `Amend`), whatever else it holds. Refused, with nothing sent, when the claim is unknown, another agent's, submitted or a race entry. Cannot be combined with `--new`, `--wait` or `--assume`. |
| `--json` | off | Print one JSON envelope with the outcome and the moves open to the agent. |

`--assume` and `--wait` also start a separate claim, because an amend carries neither.

**Scope syntax** (`tessel-cli/src/scope.rs:35-60`):

| Form | Meaning |
|---|---|
| `dir/` | A directory and everything under it. |
| `path/file.rs` | A file. |
| `path/file.rs::qualified::name` | A symbol in a file. The name is the part after the first `::`. |

Paths are repo-relative with `/` separators: no leading `/`, no `.` or `..` segment, no empty
segment, no backslash (`scope.rs:11`). The file or directory must exist in the worktree or at
`HEAD`, except with `--mode create` (`scope.rs:67`).

**Modes and conflicts** (`src/protocol.rs:178-232`). Two claims on overlapping scopes conflict
where the table says so:

| | `depend` | `edit_body` | `edit_signature` | `create` |
|---|---|---|---|---|
| `depend` | no | no | yes | no |
| `edit_body` | no | yes | yes | yes |
| `edit_signature` | yes | yes | yes | yes |
| `create` | no | yes | yes | yes |

What a held mode covers when submitting (`protocol.rs:196-210`): every mode covers `depend`;
`edit_signature` covers `edit_body`; each mode covers itself; `create` is covered only by `create`.

### `tessel submit`

| Flag | Default | Effect |
|---|---|---|
| `--evidence "<text>"` | none, at least one | What shows the work is right. Repeatable. The CLI drops blank entries (`tessel-cli/src/submit.rs:63-75`). Self-reported: the coordinator accepts any non-empty evidence list, and nothing checks that the tests ran. |
| `--rejected "<approach>::<reason>"` | none | An approach tried and dropped. Repeatable. |
| `--claim <id>` | the only unsubmitted claim | Required when several are held. |
| `--commit <sha>` | `HEAD` | The commit to merge. It must already be pushed to a branch of the agent's fork. |
| `--transcript <file>` | none | A session transcript. Redacted, at most 4 MiB, stored on the local branch `tessel/transcript-<claim>` (`tessel-cli/src/transcript.rs`). Nothing copies it yet (P1-EVIDENCE). |

Push first: `git push <your fork> HEAD:refs/heads/<new branch>`, without force. The server's
lander fetches every branch of the fork and needs one of them to contain the commit
([Landing](#landing)); a commit that is in the fork's object store but on no branch is refused.
Never rewrite a branch you have pushed: after an amend or a rebase, push a new name, such as
`tessel/<claim>-<n>`. The fork is the one the server's `fork` template names for the agent,
locally `<forks>/<agent>.git`; the CLI does not choose it. The runner runs the trunk's test command
on the rebased commit before main moves. No evidence record and no transcript copy exist yet
(P1-EVIDENCE).

### `tessel review <claim> --approve | --reject [--note "<reason>"]`

Exactly one of `--approve` and `--reject`. `--note` is shown to the submitter and may be at most
1024 bytes (`main.rs:102-114`, `tessel-cli/src/review.rs:24`). The coordinator refuses the decision
unless the agent is in `REVIEWERS`, the claim is awaiting review, and the claim is not the
reviewer's own (`src/coordinator/merging.rs:201-222`).

### Other commands

`tessel status [--json]`, `tessel inbox [--all]`, `tessel release [<claim>]`, `tessel stop`,
`tessel mcp --root <worktree>`, `tessel hook install [--git]` (`main.rs:73-177`).

`tessel race open <intent> <scope>... --entrants <1-8> --deadline <minutes, at most 120> --by
<criteria>`, `tessel race join <race>`, `tessel race pick <race> <claim>` (`tessel-cli/src/race.rs`;
the coordinator enforces the limits, `src/coordinator/racing.rs`).

## Fixed limits

None of these is configurable, except the claim lease (`lease_ms` of a
[`[[repository]]`](#server-tessel-server)); the table shows the default.

| Limit | Value | Code |
|---|---|---|
| Claim lease | 30 s (`lease_ms`: 1000 to 600000), renewed by each heartbeat | `src/shell.rs:16`, `src/coordinator.rs:1025`, `tessel-server/src/config.rs:153` |
| Heartbeat interval | lease / 3 (10 s at the default lease), from the lease in `Welcome` | `tessel-cli/src/daemon.rs:1078` |
| Agent id and repo name | 1 to 128 bytes | `src/shell.rs:20` |
| WebSocket text frame | 64 KiB | `src/shell.rs:23` |
| Scopes in one Claim, Amend or Submit | 256 | `src/coordinator.rs:1808` |
| Stored state per repo | A client call that would grow the state past 1 MiB, or log one event over 1 MiB, is refused; nothing is stored above 2 MiB minus 64 KiB | `src/shell.rs:27,31`, `STATE_LIMIT_MESSAGE` |
| Commit attempts for one batch | 3 (`MAX_COMMIT_ATTEMPTS` in `src/host/batch.rs`), one after the other with no pause; the store waits up to 5 s for a lock inside each (`BUSY_TIMEOUT_MS` in `tessel-server/src/store.rs`). Then the core is dropped and the socket whose message the batch stored closes with 1011; other sockets stay open. A batch of a failed wake closes no socket of its own and the wake is set again after 2 s (`RETRY_MS` in `src/host/wake.rs`) | `src/host/mod.rs` (`commit_failed`), `src/host/sockets.rs` (`close_for_error`), `src/host/wake.rs` (`wake_failed`) |
| Review note | 1024 bytes | `src/coordinator.rs:1805` |
| Symbols of one file before the hook and `submit` claim the file instead | 4 | `tessel-cli/src/plan.rs:14` |
| Merge call (one landing) | 13 min | `src/merge.rs:37`, `src/host/calls.rs:50` |
| `tessel.toml` size, tests, pnpm directories, argv length, argument length | 4096 bytes, 6, 4, 24, 200 | `tessel-lander/src/gate.rs:15,32-35` |
| Merges in flight per repo | 1, in submission order | `src/coordinator/merging.rs:3` |
| Protocol version | 1 | `src/protocol.rs:72` |
| The conflict table | as above, not extensible | `src/protocol.rs:215-232` |

### A stalled coordinator lapses open claims

The lease measures the coordinator's time, not the agent's silence. Every client message runs
`expire` before it is routed (`handle`, `src/coordinator.rs:609-614`), and `expire`
(`src/coordinator.rs:627`) removes every unsubmitted claim whose lease has run out, so a heartbeat
cannot renew a claim that is already past its lease. `heartbeat` (`src/coordinator.rs:1025`)
renews all of an agent's unsubmitted claims that are still live; the test
`heartbeat_cannot_resurrect_an_expired_claim` pins that. Submitted claims never expire.

Three cases lapse open claims with every daemon online and heartbeating (the daemon sends one every
third of the lease, `tessel-cli/src/daemon.rs:1078`):

- A coordinator that does not read heartbeats for longer than the lease (30 s by default,
  `src/shell.rs:16`): a busy host. A stall longer than the lease always lapses open claims; one
  longer than the lease less one heartbeat interval (20 s at the default) can, depending on where it
  fell between beats. Several daemons logged heartbeats answered 10 to 20 s late at once
  (`slow pong` in `daemon.log`).
- A machine that sleeps while the server and the daemon run on it. The daemon's heartbeat timer
  stops during the sleep, but the coordinator's clock is the wall clock
  (`tessel-server/src/repo.rs:45`). So the next heartbeat reaches it one interval plus the whole
  sleep after the last one, and `expire` runs before it is routed. A sleep of the lease less one
  heartbeat interval or more (20 s at the default) lapses open claims, wherever it fell between
  beats.
- A store outage of any class (a full disk, an I/O error, a locked or unusable database):
  renewals made during it are never stored. One longer than the lease (30 s at the defaults)
  lapses every open claim; one longer than the lease less one heartbeat interval (20 s at the
  defaults) can, depending on where it fell between beats.

The agent sees `lease_expired` in `tessel inbox`, and the `pre-commit` and `pre-push` hooks refuse
a change the claim no longer covers, printing the `tessel claim` command to run. Run that command
(the scopes are free again unless another agent took them), then retry. A daemon that is offline
also drops an open claim locally once its lease is over.

## What is pluggable

| Part | What works | How |
|---|---|---|
| Agents | Any agent that can run a shell command | The `tessel` CLI. |
| | Agents that speak MCP | `tessel mcp --root <worktree>` serves `tessel_start`, `tessel_claim`, `tessel_status`, `tessel_inbox`, `tessel_submit`, `tessel_release`, `tessel_review`, `tessel_intent` over stdio (`tessel-cli/src/mcp.rs`). |
| | Claude Code | `tessel hook install` writes `PreToolUse` (claims and blocks `Edit`, `MultiEdit`, `Write`, `NotebookEdit`), `PostToolUse`, `UserPromptSubmit`, `SessionStart` (inbox notices) and `Stop` hooks to `.claude/settings.local.json` (`tessel-cli/src/hook.rs:23-65`). |
| | Any agent, through git | `tessel hook install --git` installs `pre-commit` and `pre-push` hooks that refuse changes outside unsubmitted claims (`tessel-cli/src/githook.rs`). |
| Clients | Anything that speaks JSON over WebSocket | A socket for one agent of one repo, first message `{"type":"hello","agent":"…","base":"…"}`. The `agent` must be the one the adapter verified. The summary route returns the evidence summary (`src/shell.rs:488-492`, `src/protocol.rs:459-466`). |
| Languages for symbol claims | Rust (`.rs`), TypeScript (`.ts`, `.mts`, `.cts`), TSX (`.tsx`) | tree-sitter in the CLI (`tessel-cli/src/symbols.rs:55-63`). Every other file is claimed at file level. |
| Test commands | `pnpm test`, `npm test`, `cargo fmt --all --check`, `cargo test` with the listed flags | `tessel.toml`. See [Allowed commands](#allowed-commands). |
| Git host | Any remote git reaches by a path or an `https`, `ssh` or `file` URL | `remote` and `fork` of a [`[[repository]]`](#server-tessel-server); transports in `tessel-lander/src/git.rs:28`. |
| Not pluggable | The host's shape | The host is sans-IO: it takes `Input`s and returns `Output`s, and an adapter does the I/O. The adapters in this tree are the CLI's and the swarm's test hosts. |
| | The CLI's platform | The CLI is Unix-only (`tessel-cli/src/init.rs:10` uses Unix file modes). |
