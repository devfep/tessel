//! The `admin` subcommands: write a key pair, mint a token, resolve a `Land` in doubt. The first
//! two work on the key directory the `[identity]` table names; the third works on a repository's
//! store, which the running server holds locked, so it is run with the server stopped. None of
//! them starts or talks to a server.

use tessel_coordinator::coordinator::NoLandInDoubt;
use tessel_coordinator::protocol::{ClaimId, CommitId};
use tessel_coordinator::shell::{self, LoadError};

use crate::config::{Config, IdentityConfig, RepositoryConfig};
use crate::id::{IdError, RepoId};
use crate::identity::{self, MintError, Role, TokenRequest};
use crate::keys::{self, KeyError};
use crate::store::{StoreDir, StoreError};

const MINUTE_MS: u64 = 60_000;
const HOUR_MS: u64 = 60 * MINUTE_MS;
const DAY_MS: u64 = 24 * HOUR_MS;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("lifetime {text:?} must be a number and a unit, such as 30m, 12h or 7d")]
pub struct TtlError {
    text: String,
}

#[derive(Debug, thiserror::Error)]
pub enum AdminError {
    #[error("the configuration {path} has no [identity] table; add `keys` and `audience`")]
    NoIdentity { path: String },
    #[error(transparent)]
    Key(#[from] KeyError),
    #[error(transparent)]
    Mint(#[from] MintError),
    #[error(
        "the configuration lists no repository {tenant}/{repo}; its repositories are: {listed}"
    )]
    NoRepository {
        tenant: String,
        repo: String,
        listed: String,
    },
    #[error(
        "the configuration lists {count} repositories; name one with --tenant and --repo ({listed})"
    )]
    WhichRepository { count: usize, listed: String },
    #[error(transparent)]
    Id(#[from] IdError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("{path} holds no stored state for the repository; there is no Land to resolve")]
    NoState { path: String },
    #[error("the stored state of the repository cannot be loaded: {0}")]
    Load(LoadError),
    #[error("{0}; nothing was changed")]
    NothingInDoubt(#[from] NoLandInDoubt),
    #[error(
        "--landed names {given}, but the Land of claim {claim} journaled head {head} \
         (base {base}){kept}; give that head once you have checked it is on main, or use \
         --not-landed; nothing was changed"
    )]
    HeadMismatch {
        claim: u64,
        given: String,
        base: String,
        head: String,
        /// Text naming the kept earlier heads `--landed` also accepts; empty when there are none.
        kept: String,
    },
    #[error("cannot write the state the answer produced: {0}")]
    Serialize(#[from] serde_json::Error),
}

/// A lifetime such as `30m`, `12h` or `7d`, in milliseconds.
pub fn parse_ttl(text: &str) -> Result<u64, TtlError> {
    let bad = || TtlError {
        text: text.to_string(),
    };
    let (last, _) = text.char_indices().last().ok_or_else(bad)?;
    let (number, unit) = text.split_at(last);
    let unit_ms = match unit {
        "m" => MINUTE_MS,
        "h" => HOUR_MS,
        "d" => DAY_MS,
        _ => return Err(bad()),
    };
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    let count: u64 = number.parse().map_err(|_| bad())?;
    count.checked_mul(unit_ms).ok_or_else(bad)
}

/// The `[identity]` table of the configuration read from `path`.
pub fn identity_of<'a>(config: &'a Config, path: &str) -> Result<&'a IdentityConfig, AdminError> {
    config
        .identity
        .as_ref()
        .ok_or_else(|| AdminError::NoIdentity {
            path: path.to_string(),
        })
}

/// Write the key pair of `kid` into the key directory.
pub fn keygen(identity: &IdentityConfig, kid: &str) -> Result<(), AdminError> {
    Ok(keys::generate(&identity.keys, kid)?)
}

/// The repository `resolve` works on: the one named, or the only one the configuration lists.
fn repository_of<'a>(
    config: &'a Config,
    named: (Option<&str>, Option<&str>),
) -> Result<&'a RepositoryConfig, AdminError> {
    let listed = || {
        let names: Vec<String> = config
            .repositories
            .iter()
            .map(|repository| format!("{}/{}", repository.tenant, repository.name))
            .collect();
        names.join(", ")
    };
    match named {
        (Some(tenant), Some(repo)) => config
            .repositories
            .iter()
            .find(|repository| repository.tenant == tenant && repository.name == repo)
            .ok_or_else(|| AdminError::NoRepository {
                tenant: tenant.to_string(),
                repo: repo.to_string(),
                listed: listed(),
            }),
        (None, None) => match config.repositories.as_slice() {
            [only] => Ok(only),
            many => Err(AdminError::WhichRepository {
                count: many.len(),
                listed: listed(),
            }),
        },
        (Some(_), None) | (None, Some(_)) => Err(AdminError::WhichRepository {
            count: config.repositories.len(),
            listed: listed(),
        }),
    }
}

/// The operator's answer for a `Land` in doubt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// A head of the doubt is on main: the one the `Land` journaled or a kept earlier head. The
    /// head is the one the operator checked; the answer is refused unless it is one of those.
    Landed { head: String },
    /// The journaled head is not on main: it is dropped. The claim stays in doubt while kept
    /// earlier heads remain, and goes back to `Prepare` once none is. Answer it only when the
    /// check shows the head is not on main, or git has not changed since its `Land`.
    NotLanded,
}

/// What `resolve` did, for the log line.
#[derive(Debug, PartialEq, Eq)]
pub struct Resolved {
    pub repository: String,
    pub claim: u64,
    pub landed: bool,
    /// The main the settled `Land` leased.
    pub base: String,
    /// The head the answer settled: the journaled one, or the kept earlier head named.
    pub head: String,
    /// Events the answer appended to the repository's log.
    pub events: usize,
    /// How many heads of the doubt are still to be asked about: with a kept earlier head left,
    /// the claim stays in doubt and the server's start offers a `Reconcile` of the next one.
    pub heads_left: usize,
}

impl Resolved {
    /// The operator's log line for what the answer did.
    pub fn outcome_text(&self) -> &'static str {
        if self.heads_left > 0 {
            "answered one head of the doubt; the claim stays in doubt and the next kept head is \
             asked at the server's start"
        } else {
            "resolved the Land in doubt; start the server to go on"
        }
    }
}

/// Settle the `Land` of `claim` that is in doubt, offline: take the store directory's lock (so a
/// running server refuses it), load the stored core, feed it the answer a `Reconcile` would have
/// given (`Answer::Landed`: the head is on main, and the head given must be the journaled one or a
/// kept earlier one; otherwise the journaled head is dropped, and the claim goes back to `Prepare`
/// only when no kept head is left to ask about: `Resolved::heads_left`) and store the result with
/// its events in one transaction. The core's rules still apply: it refuses a claim with no
/// `Land` in flight, and nothing is written then.
pub fn resolve(
    config: &Config,
    (tenant, repo): (Option<&str>, Option<&str>),
    (claim, answer): (u64, &Answer),
    now_ms: u64,
) -> Result<Resolved, AdminError> {
    let repository = repository_of(config, (tenant, repo))?;
    let id = RepoId::new(&repository.tenant, &repository.name)?;
    let dir = StoreDir::open(&config.store_dir)?;
    let file = dir.repo_file(&id);
    if !file.is_file() {
        return Err(AdminError::NoState {
            path: file.display().to_string(),
        });
    }
    let mut store = dir.open_repo(&id)?;
    let stored = store.load()?.ok_or_else(|| AdminError::NoState {
        path: file.display().to_string(),
    })?;
    let reviewers = shell::reviewers_or_none(repository.reviewers_list().as_deref(), |_| {});
    let sensitive = shell::sensitive_or_all(repository.sensitive_list().as_deref(), |_| {});
    let mut core = shell::load_core(
        Some(&stored),
        Some(&repository.run),
        None,
        reviewers,
        sensitive,
    )
    .map_err(AdminError::Load)?;
    let (base, head) = core.journaled_land(ClaimId(claim)).ok_or(NoLandInDoubt {
        claim: ClaimId(claim),
    })?;
    let kept = core.kept_lands(ClaimId(claim));
    let kept_given = |given: &String| kept.iter().find(|(_, kept)| kept.0 == *given).cloned();
    let (landed, (base, head), effects) = match answer {
        Answer::Landed { head: given } if *given == head.0 => {
            let effects = core.resolve_doubt(ClaimId(claim), true, now_ms)?;
            (true, (base, head), effects)
        }
        Answer::Landed { head: given } => {
            let Some(pair) = kept_given(given) else {
                let heads: Vec<_> = kept.iter().map(|(_, kept)| kept.0.as_str()).collect();
                let named = if heads.is_empty() {
                    String::new()
                } else {
                    format!(" or one of the kept earlier heads {}", heads.join(", "))
                };
                return Err(AdminError::HeadMismatch {
                    claim,
                    given: given.clone(),
                    base: base.0,
                    head: head.0,
                    kept: named,
                });
            };
            let named = CommitId(given.clone());
            let effects = core.resolve_doubt_landed_head(ClaimId(claim), &named, now_ms)?;
            (true, pair, effects)
        }
        Answer::NotLanded => {
            let effects = core.resolve_doubt(ClaimId(claim), false, now_ms)?;
            (false, (base, head), effects)
        }
    };
    let (events, _unsent) = shell::split_effects(effects);
    let entries = shell::persist_entries(&core, &events)?;
    store.commit(&entries)?;
    Ok(Resolved {
        repository: id.to_string(),
        claim,
        landed,
        base: base.0,
        head: head.0,
        events: events.len(),
        heads_left: usize::from(core.journaled_land(ClaimId(claim)).is_some())
            + core.kept_lands(ClaimId(claim)).len(),
    })
}

/// Who a minted token is for and for how long.
pub struct TokenArgs<'a> {
    pub kid: &'a str,
    pub tenant: &'a str,
    pub repo: &'a str,
    pub agent: &'a str,
    pub ttl_ms: u64,
    pub service: bool,
}

/// Mint a token with the secret key of `args.kid`, valid from `now_ms`.
pub fn token(
    identity: &IdentityConfig,
    args: &TokenArgs<'_>,
    now_ms: u64,
) -> Result<String, AdminError> {
    let key = keys::load_signing_key(&identity.keys, args.kid)?;
    let request = TokenRequest {
        kid: args.kid,
        audience: &identity.audience,
        tenant: args.tenant,
        repo: args.repo,
        agent: args.agent,
        role: if args.service {
            Role::Service
        } else {
            Role::Agent
        },
        ttl_ms: args.ttl_ms,
    };
    Ok(identity::mint(&key, &request, now_ms)?)
}

#[cfg(test)]
mod resolve_tests {
    use std::path::Path;

    use tessel_coordinator::coordinator::Effect;
    use tessel_coordinator::merge::MergeOutcome;
    use tessel_coordinator::protocol::{
        AgentId, ClientMsg, CommitId, DecisionRecord, EventKind, Intent, Mode, OnConflict,
        RequestId, Scope, ScopeClaim, ServerMsg,
    };

    use super::*;

    const OLD: &str = "dddddddddddddddddddddddddddddddddddddddd";
    const HEAD: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

    fn landed() -> Answer {
        Answer::Landed {
            head: HEAD.to_string(),
        }
    }

    fn answer(landed_on_main: bool) -> Answer {
        if landed_on_main {
            landed()
        } else {
            Answer::NotLanded
        }
    }

    fn write_config(dir: &Path, repositories: &[(&str, &str)]) -> Config {
        let mut text = format!(
            "listen = \"127.0.0.1:0\"\nstore_dir = {:?}\n",
            dir.join("stores").display().to_string()
        );
        for (tenant, name) in repositories {
            let table =
                format!("\n[[repository]]\ntenant = {tenant:?}\nname = {name:?}\nrun = \"t\"\n");
            text.push_str(&table);
        }
        let path = dir.join("tessel-server.toml");
        std::fs::write(&path, text).unwrap();
        Config::load(&path).unwrap()
    }

    /// A stored core whose claim 1 has its `Land` out when the server stops (`answered`: the
    /// `Land` came back `Unknown`; otherwise it was cut off), and its events.
    fn store_with_a_land_in_doubt(config: &Config, id: &RepoId) -> u64 {
        let mut core = shell::load_core(None, Some("t"), None, Vec::new(), Vec::new()).unwrap();
        let who = AgentId("a1".to_string());
        let scope = ScopeClaim {
            scope: Scope::File {
                path: "x.rs".to_string(),
            },
            mode: Mode::EditBody,
        };
        let claim = ClientMsg::Claim {
            req: RequestId(1),
            intent: Intent {
                summary: "s".to_string(),
                task_ref: None,
                assumptions: Vec::new(),
            },
            scopes: vec![scope.clone()],
            on_conflict: OnConflict::Fail,
        };
        let mut effects = core.handle(&who, claim, 1_000);
        let granted = effects.iter().find_map(|effect| match effect {
            Effect::Reply(ServerMsg::Granted { claim, fence, .. }) => Some((*claim, *fence)),
            Effect::Reply(_) | Effect::Notify { .. } | Effect::Log(_) => None,
        });
        let (claim, fence) = granted.expect("granted");
        let submit = ClientMsg::Submit {
            req: RequestId(2),
            claim,
            fence,
            fork_commit: CommitId("ab".repeat(20)),
            touched: vec![scope],
            decisions: DecisionRecord {
                evidence: vec!["tests passed".to_string()],
                ..DecisionRecord::default()
            },
        };
        effects.extend(core.handle(&who, submit, 1_000));
        let prepare = core.begin_merge(1_000).expect("a Prepare");
        let prepared = MergeOutcome::Prepared {
            base: CommitId(OLD.to_string()),
            head: CommitId(HEAD.to_string()),
        };
        effects.extend(core.merge_outcome(prepare.id, &prepared, 1_001));
        let test = core.begin_merge(1_001).expect("a Test");
        effects.extend(core.merge_outcome(test.id, &MergeOutcome::Tested {}, 1_002));
        let land = core.begin_merge(1_002).expect("a Land");
        effects.extend(core.merge_outcome(land.id, &MergeOutcome::ServiceUnavailable, 1_003));
        let (events, _) = shell::split_effects(effects);
        let entries = shell::persist_entries(&core, &events).unwrap();
        let dir = StoreDir::open(&config.store_dir).unwrap();
        dir.open_repo(id).unwrap().commit(&entries).unwrap();
        claim.0
    }

    const SECOND: &str = "1111111111111111111111111111111111111111";
    const THIRD: &str = "2222222222222222222222222222222222222222";

    /// `store_with_a_land_in_doubt`, then the same doubt gets a later `Land` of each head in
    /// `later` that is in doubt too: `HEAD` and all but the last of `later` are kept heads, the
    /// last one is the doubted one.
    fn store_with_heads_in_doubt(config: &Config, id: &RepoId, later: &[&str]) -> u64 {
        use tessel_coordinator::coordinator::Reconciliation;
        let claim = store_with_a_land_in_doubt(config, id);
        let dir = StoreDir::open(&config.store_dir).unwrap();
        let mut store = dir.open_repo(id).unwrap();
        let stored = store.load().unwrap().unwrap();
        let mut core =
            shell::load_core(Some(&stored), Some("t"), None, Vec::new(), Vec::new()).unwrap();
        let mut effects = Vec::new();
        for (round, head) in later.iter().enumerate() {
            let at = 10_000_000 * (round as u64 + 1);
            let reconcile = core.begin_merge(at).expect("the Reconcile is due");
            let at_base = Reconciliation::NotLanded {
                main: Some(CommitId(OLD.to_string())),
            };
            core.reconcile_outcome(reconcile.id, &at_base, at);
            let land = core.begin_merge(at).expect("the Land goes out again");
            let missing = MergeOutcome::CandidateMissing {};
            core.merge_outcome(land.id, &missing, at + 1);
            let later_at = at + 1_000_000;
            let prepare = core.begin_merge(later_at).expect("a Prepare");
            let other = MergeOutcome::Prepared {
                base: CommitId(OLD.to_string()),
                head: CommitId((*head).to_string()),
            };
            core.merge_outcome(prepare.id, &other, later_at);
            let test = core.begin_merge(later_at).expect("a Test");
            core.merge_outcome(test.id, &MergeOutcome::Tested {}, later_at);
            let land = core.begin_merge(later_at).expect("a Land");
            let unknown = MergeOutcome::ServiceUnavailable;
            effects.extend(core.merge_outcome(land.id, &unknown, later_at));
        }
        let (events, _) = shell::split_effects(effects);
        let entries = shell::persist_entries(&core, &events).unwrap();
        store.commit(&entries).unwrap();
        claim
    }

    fn store_with_two_heads_in_doubt(config: &Config, id: &RepoId) -> u64 {
        store_with_heads_in_doubt(config, id, &[SECOND])
    }

    #[test]
    fn not_landed_counts_the_doubted_head_and_every_kept_one_still_to_ask() {
        let dir = tempfile::tempdir().unwrap();
        let config = write_config(dir.path(), &[("acme", "demo")]);
        let id = RepoId::new("acme", "demo").unwrap();
        let claim = store_with_heads_in_doubt(&config, &id, &[SECOND, THIRD]);
        let done = resolve(&config, (None, None), (claim, &Answer::NotLanded), 5_000).unwrap();
        assert_eq!(done.heads_left, 2, "the promoted head and one kept head");
    }

    #[test]
    fn a_wrong_head_is_refused_with_the_kept_heads_it_could_have_named() {
        let dir = tempfile::tempdir().unwrap();
        let config = write_config(dir.path(), &[("acme", "demo")]);
        let id = RepoId::new("acme", "demo").unwrap();
        let claim = store_with_two_heads_in_doubt(&config, &id);
        let other = Answer::Landed {
            head: OLD.to_string(),
        };
        let refused = resolve(&config, (None, None), (claim, &other), 5_000).unwrap_err();
        let text = refused.to_string();
        assert!(text.contains(SECOND), "the journaled head: {text}");
        assert!(text.contains(HEAD), "the kept head: {text}");
    }

    #[test]
    fn a_doubt_with_heads_left_says_the_claim_stays_in_doubt() {
        let dir = tempfile::tempdir().unwrap();
        let config = write_config(dir.path(), &[("acme", "demo")]);
        let id = RepoId::new("acme", "demo").unwrap();
        let claim = store_with_two_heads_in_doubt(&config, &id);
        let answer = Answer::NotLanded;
        let left = resolve(&config, (None, None), (claim, &answer), 5_000).unwrap();
        assert_eq!(left.heads_left, 1);
        assert!(
            left.outcome_text().contains("stays in doubt"),
            "{}",
            left.outcome_text()
        );
        let done = resolve(&config, (None, None), (claim, &answer), 5_001).unwrap();
        assert_eq!(done.heads_left, 0);
        assert!(!done.outcome_text().contains("stays in doubt"));
    }

    #[test]
    fn landed_names_a_kept_head_and_merges_it() {
        let dir = tempfile::tempdir().unwrap();
        let config = write_config(dir.path(), &[("acme", "demo")]);
        let id = RepoId::new("acme", "demo").unwrap();
        let claim = store_with_two_heads_in_doubt(&config, &id);
        let done = resolve(&config, (None, None), (claim, &landed()), 5_000).unwrap();
        assert_eq!((done.landed, done.head.as_str()), (true, HEAD));
        let kinds = kinds_of(&config, &id);
        let merged = |head: &str| {
            let heads = kinds.iter();
            heads
                .filter(|kind| matches!(kind, EventKind::Merged { head: h, .. } if h.0 == head))
                .count()
        };
        assert_eq!((merged(HEAD), merged(SECOND)), (1, 0), "{kinds:?}");
        assert_eq!(done.heads_left, 0);
    }

    #[test]
    fn not_landed_asks_about_a_kept_head_before_the_doubt_ends() {
        let dir = tempfile::tempdir().unwrap();
        let config = write_config(dir.path(), &[("acme", "demo")]);
        let id = RepoId::new("acme", "demo").unwrap();
        let claim = store_with_two_heads_in_doubt(&config, &id);
        let done = resolve(&config, (None, None), (claim, &Answer::NotLanded), 5_000).unwrap();
        assert!(!done.landed);
        assert_eq!(
            done.heads_left, 1,
            "the kept head is still to be asked about"
        );
        let core = core_of(&config, &id);
        let flight = &core["merge_in_flight"]["stage"];
        assert_eq!(flight["stage"], "reconcile", "{core}");
        assert_eq!(flight["head"], HEAD, "{core}");
    }

    fn kinds_of(config: &Config, id: &RepoId) -> Vec<EventKind> {
        let dir = StoreDir::open(&config.store_dir).unwrap();
        let store = dir.open_repo(id).unwrap();
        let events = store.read_events(0, 1_000).unwrap();
        events.into_iter().map(|event| event.kind).collect()
    }

    fn core_of(config: &Config, id: &RepoId) -> serde_json::Value {
        let dir = StoreDir::open(&config.store_dir).unwrap();
        let stored = dir.open_repo(id).unwrap().load().unwrap().unwrap();
        serde_json::from_str(&stored).unwrap()
    }

    fn setup() -> (tempfile::TempDir, Config, RepoId, u64) {
        let dir = tempfile::tempdir().unwrap();
        let config = write_config(dir.path(), &[("acme", "demo")]);
        let id = RepoId::new("acme", "demo").unwrap();
        let claim = store_with_a_land_in_doubt(&config, &id);
        (dir, config, id, claim)
    }

    #[test]
    fn landed_merges_the_claim_and_stores_the_event() {
        let (_dir, config, id, claim) = setup();
        let done = resolve(&config, (None, None), (claim, &landed()), 5_000).unwrap();
        assert_eq!((done.landed, done.claim), (true, claim));
        assert!(done.events > 0);
        let kinds = kinds_of(&config, &id);
        let merged = kinds
            .iter()
            .filter(|kind| matches!(kind, EventKind::Merged { head, .. } if head.0 == HEAD))
            .count();
        assert_eq!(merged, 1, "{kinds:?}");
        let core = core_of(&config, &id);
        assert!(core["merge_in_flight"].is_null());
        assert!(core["claims"].as_object().unwrap().is_empty());
        assert_eq!(core["head"], HEAD);
    }

    #[test]
    fn not_landed_sends_the_claim_back_to_prepare_and_keeps_it() {
        let (_dir, config, id, claim) = setup();
        resolve(&config, (None, None), (claim, &Answer::NotLanded), 5_000).unwrap();
        let kinds = kinds_of(&config, &id);
        assert!(!kinds
            .iter()
            .any(|kind| matches!(kind, EventKind::Merged { .. })));
        let core = core_of(&config, &id);
        assert!(core["merge_in_flight"].is_null(), "the doubt is over");
        let work = &core["claims"][claim.to_string()]["work"];
        assert_eq!(work["in_doubt"], false);
        assert_eq!(work["infra_failures"], 0);
        assert_eq!(work["moved"], 0, "nobody said main moved, and no attempt");
    }

    /// The `Welcome` a core loaded from the store gives agent `a1`: its claims in doubt.
    fn welcome_doubts(config: &Config, id: &RepoId) -> usize {
        let dir = StoreDir::open(&config.store_dir).unwrap();
        let stored = dir.open_repo(id).unwrap().load().unwrap().unwrap();
        let mut core =
            shell::load_core(Some(&stored), Some("t"), None, Vec::new(), Vec::new()).unwrap();
        let who = AgentId("a1".to_string());
        let hello = ClientMsg::Hello {
            agent: who.clone(),
            base: CommitId(OLD.to_string()),
            protocol: tessel_coordinator::protocol::PROTOCOL_VERSION,
        };
        let effects = core.handle(&who, hello, 9_000);
        effects
            .into_iter()
            .find_map(|effect| match effect {
                Effect::Reply(ServerMsg::Welcome { merge_doubts, .. }) => Some(merge_doubts.len()),
                Effect::Reply(_) | Effect::Notify { .. } | Effect::Log(_) => None,
            })
            .expect("a Welcome")
    }

    #[test]
    fn after_a_restart_the_welcome_lists_the_doubt_until_resolve_ends_it() {
        for landed in [true, false] {
            let (_dir, config, id, claim) = setup();
            assert_eq!(
                welcome_doubts(&config, &id),
                1,
                "the restarted server knows"
            );
            resolve(&config, (None, None), (claim, &answer(landed)), 5_000).unwrap();
            assert_eq!(
                welcome_doubts(&config, &id),
                0,
                "landed {landed}: none after resolve"
            );
        }
    }

    #[test]
    fn a_claim_with_no_land_in_doubt_is_refused_and_nothing_is_written() {
        let (_dir, config, id, claim) = setup();
        let before = core_of(&config, &id);
        let events = kinds_of(&config, &id).len();
        let wrong = resolve(&config, (None, None), (claim + 1, &landed()), 5_000).unwrap_err();
        assert_eq!(
            wrong.to_string(),
            format!(
                "claim {} has no Land in doubt; nothing was changed",
                claim + 1
            )
        );
        assert_eq!(core_of(&config, &id), before);
        assert_eq!(kinds_of(&config, &id).len(), events);
        resolve(&config, (None, None), (claim, &landed()), 5_000).unwrap();
        let again = resolve(&config, (None, None), (claim, &landed()), 5_001).unwrap_err();
        assert!(matches!(again, AdminError::NothingInDoubt(_)), "{again}");
    }

    #[test]
    fn landed_names_the_journaled_head_or_nothing_is_written() {
        let (_dir, config, id, claim) = setup();
        let before = core_of(&config, &id);
        let events = kinds_of(&config, &id).len();
        let other = Answer::Landed {
            head: OLD.to_string(),
        };
        let refused = resolve(&config, (None, None), (claim, &other), 5_000).unwrap_err();
        assert!(
            matches!(
                &refused,
                AdminError::HeadMismatch { given, base, head, .. }
                    if (given.as_str(), base.as_str(), head.as_str()) == (OLD, OLD, HEAD)
            ),
            "{refused}"
        );
        assert_eq!(core_of(&config, &id), before);
        assert_eq!(kinds_of(&config, &id).len(), events);
        let done = resolve(&config, (None, None), (claim, &landed()), 5_000).unwrap();
        assert_eq!((done.base.as_str(), done.head.as_str()), (OLD, HEAD));
    }

    #[test]
    fn a_store_held_by_a_running_server_is_refused_and_untouched() {
        let (_dir, config, id, claim) = setup();
        let before = core_of(&config, &id);
        let held = StoreDir::open(&config.store_dir).unwrap();
        let refused = resolve(&config, (None, None), (claim, &landed()), 5_000).unwrap_err();
        assert!(
            refused
                .to_string()
                .contains("is in use by tessel-server pid"),
            "{refused}"
        );
        drop(held);
        assert_eq!(core_of(&config, &id), before);
    }

    #[test]
    fn a_repository_is_named_when_there_are_several_and_must_exist() {
        let dir = tempfile::tempdir().unwrap();
        let config = write_config(dir.path(), &[("acme", "one"), ("acme", "two")]);
        let which = resolve(&config, (None, None), (1, &landed()), 1).unwrap_err();
        assert!(
            matches!(which, AdminError::WhichRepository { count: 2, .. }),
            "{which}"
        );
        let missing =
            resolve(&config, (Some("acme"), Some("three")), (1, &landed()), 1).unwrap_err();
        assert!(
            missing.to_string().contains("acme/one, acme/two"),
            "{missing}"
        );
        let empty = resolve(&config, (Some("acme"), Some("one")), (1, &landed()), 1).unwrap_err();
        assert!(matches!(empty, AdminError::NoState { .. }), "{empty}");
        assert!(
            !dir.path().join("stores/acme/one.sqlite").exists(),
            "resolve never creates a store"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lifetime_is_a_number_of_minutes_hours_or_days() {
        assert_eq!(parse_ttl("30m"), Ok(30 * 60_000));
        assert_eq!(parse_ttl("12h"), Ok(12 * 3_600_000));
        assert_eq!(parse_ttl("7d"), Ok(7 * 86_400_000));
    }

    #[test]
    fn anything_else_is_not_a_lifetime() {
        let overflow = format!("{}d", u64::MAX);
        for text in [
            "", "m", "30", "30s", "30M", "-5m", "+5m", "5 m", " 5m", "1.5h", "5mm", "h5", "٣m",
            "5٣", &overflow,
        ] {
            assert!(parse_ttl(text).is_err(), "{text:?}");
        }
        assert!(parse_ttl("0m").is_ok(), "zero parses; minting refuses it");
    }
}
