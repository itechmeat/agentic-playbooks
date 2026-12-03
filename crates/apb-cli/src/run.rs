use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::time::{Duration, Instant};

use apb_core::fsutil::atomic_write;
use apb_core::registry::{Registry, is_safe_segment};
use apb_core::scope::{Origin, PlaybookRef};
use apb_core::validate::{Severity, ValidationContext, validate};
use apb_engine::control::Control;
use apb_engine::run_config::CacheRunMode;
use apb_engine::state::RunStatus;
use apb_engine::{
    RunMode, RunOptions, StopOutcome, drive_prepared, list_runs, post_supervisor_command,
    prepare_supervised_background, run, stop_run,
};

use crate::util::{QUESTION_TEXT_MAX, open_registry, sanitize_for_terminal};

/// A supervised run of a global playbook is refused: the supervised start
/// crosses a detached spawn with its launch decision bound to the
/// definition in a handoff file, and MCP does not offer the pair either.
const SUPERVISE_GLOBAL: &str = "supervise_global_unsupported";

/// The playbook `apb run` was asked for: `name` in `scope`.
fn playbook_ref(name: &str, version: Option<&str>, scope: &str) -> Result<PlaybookRef, String> {
    let origin = match apb_core::scope::Scope::parse(scope) {
        Some(apb_core::scope::Scope::Project) => Origin::Project { workspace_id: None },
        Some(apb_core::scope::Scope::Global) => Origin::Global,
        None => return Err("--scope must be project or global".into()),
    };
    Ok(PlaybookRef {
        origin,
        id: name.to_string(),
        version: version.map(str::to_string),
    })
}

/// What a start of `apb run` runs: a project playbook by its id, or a
/// global one resolved once at the version the gate selected.
enum StartTarget {
    Project,
    Global(Box<apb_core::store::ResolvedPlaybook>),
}

/// `wref` at `version`, the version the run gate selected: the one
/// reference every check after the gate reads.
fn at_version(wref: &PlaybookRef, version: Option<&str>) -> PlaybookRef {
    PlaybookRef {
        version: version.map(str::to_string),
        ..wref.clone()
    }
}

/// The target of `selected` (a reference at the version the run gate
/// selected). A global playbook is resolved here, once; a resolver error
/// is the start's error.
fn start_target(root: &Path, selected: &PlaybookRef) -> Result<StartTarget, String> {
    match selected.origin {
        Origin::Project { .. } => Ok(StartTarget::Project),
        Origin::Global => apb_core::store::resolve(root, selected)
            .map(|r| StartTarget::Global(Box::new(r)))
            .map_err(|e| e.to_string()),
    }
}

/// Runs the one run gate every launch surface uses
/// (`apb_engine::gate::check_run`) for a CLI start - foreground `apb run`,
/// `--detach`, and the `__drive-supervised` child alike - and hands the permit
/// to `opts` verbatim (anti-TOCTOU). A draft or retired playbook, unmet
/// `requires`, an untrusted connector or account, or a broken sub-playbook
/// tree is refused before anything is written. The person typing `apb run` is
/// the trust confirmation, so untrusted playbook and profile content is
/// acknowledged (MCP asks the user first); connector trust is never
/// bypassable. `supervised` is true only when an external supervisor agent
/// will be spawned, so its profile joins the verified bundle set. Consent-time
/// warnings go to stderr. On `Err` this returns a ready-to-print, actionable
/// message (see `gate_refusal_message`).
///
/// 0.24.0: a tree that declares `irreversible` also needs the consent `how`
/// obtains (see [`crate::consent`]); it is written into `opts.consent` and
/// returned, so `apb run --supervise` can forward it to its detached child.
///
/// Issue #192: also returns the version to start - the one asked for, or the
/// candidate the gate chose (and pinned) for a start without one.
///
/// The launch policy: `launch` says who launches (the CLI at a terminal or
/// not, a run step, or a forwarded grant); a launch a person at this
/// terminal may confirm is asked once (see [`crate::launch::with_prompt`]).
/// The grant goes to `opts.launch` with the rest of the permit.
fn gate_run(
    root: &Path,
    wref: &PlaybookRef,
    supervised: bool,
    opts: &mut RunOptions,
    how: &crate::consent::CliConsent,
    launch: &apb_engine::gate::launch::LaunchContext,
) -> Result<(Option<crate::consent::Granted>, Option<String>), String> {
    let version = wref.version.as_deref();
    let refused = |refusal: serde_json::Value| {
        let actions = apb_engine::next_action::start::from_refusal(
            apb_engine::next_action::start::StartOf::of(wref),
            &refusal,
        );
        let launch_refusal = refusal["policy"]
            .as_str()
            .is_some_and(apb_engine::gate::launch::is_launch_refusal);
        let mut message = if launch_refusal {
            format!("run {}", crate::launch::refusal_message(&refusal))
        } else {
            gate_refusal_message(&refusal)
        };
        for line in crate::actions::start_lines(&actions) {
            message.push_str("\n  ");
            message.push_str(&line);
        }
        message
    };
    let permit = crate::launch::with_prompt(launch, |ctx| {
        apb_engine::gate::check_run(root, wref, true, supervised, ctx)
    })
    .map_err(refused)?;
    for w in &permit.launch_warnings {
        eprintln!("warning: {w}");
    }
    let run_ref = apb_core::scope::PlaybookRef {
        version: permit.run_version(version),
        ..wref.clone()
    };
    apb_engine::gate::check_params_with(root, &run_ref, &opts.params, opts.external_data)
        .map_err(refused)?;
    if let Some(w) = apb_engine::gate::short_secret_warning(root, &run_ref, &opts.params) {
        eprintln!("warning: {w}");
    }
    let granted = match permit.consent_need() {
        Some(need) => {
            let granted = crate::consent::obtain(&need, how)?;
            opts.consent = Some(apb_engine::consent::RunConsent::irreversible(
                granted.by.clone(),
            ));
            Some(granted)
        }
        None => None,
    };
    for w in &permit.warnings {
        eprintln!("warning: {w}");
    }
    let start_version = permit.run_version(version);
    if version.is_none()
        && let Some(v) = &start_version
    {
        eprintln!(
            "note: running candidate version {v} as a trial (supervisor.policy.trial_candidates)"
        );
    }
    if let Some(why) = &permit.candidate_skipped {
        eprintln!(
            "note: the candidate version was skipped ({why}); running `current`. Run the candidate by its version to try it anyway"
        );
    }
    permit.apply(opts);
    Ok((granted, start_version))
}

/// Turns a run-gate refusal (see `apb_engine::gate::check_run`) into an
/// actionable CLI message: names the policy code and,
/// for a trust refusal, points at the exact `apb connector approve` invocation
/// that clears it; for a missing-env refusal, at `apb connector env --write`.
/// Falls back to printing the refusal verbatim for a policy code this
/// function does not special-case (e.g. `connector_unresolved`, `not_found`),
/// so a future refusal kind still surfaces something useful rather than
/// nothing.
fn gate_refusal_message(refusal: &serde_json::Value) -> String {
    let policy = refusal
        .get("policy")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let strings = |field: &str| -> Vec<String> {
        refusal
            .get(field)
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    match policy {
        "untrusted_connector_requires_approve" => {
            let names = strings("connectors");
            format!(
                "run refused ({policy}): connector(s) not approved: {}. Approve each with \
                 `apb connector approve <name>`, then re-run.",
                names.join(", ")
            )
        }
        "unapproved_connector_account" => {
            let ids = strings("accounts");
            let suggestions: Vec<String> = ids
                .iter()
                .map(|id| match id.split_once('/') {
                    Some((conn, account)) => {
                        format!("apb connector approve {conn} --account {account}")
                    }
                    None => format!("apb connector approve {id}"),
                })
                .collect();
            format!(
                "run refused ({policy}): connector account(s) not approved: {}. Approve with: \
                 {}, then re-run.",
                ids.join(", "),
                suggestions.join("; ")
            )
        }
        "connector_env_missing" => {
            let missing = strings("missing");
            format!(
                "run refused ({policy}): missing required env var(s): {}. Fill them via \
                 `apb connector env --write`, then re-run.",
                missing.join(", ")
            )
        }
        apb_engine::gate::PARAM_NEEDS_VALUE => format!(
            "run refused ({policy}): param(s) without a value: {}. Pass each with `--param \
             <name>=<value>`, then re-run.",
            strings("missing").join(", ")
        ),
        apb_engine::gate::PARAM_PATTERN_MISMATCH => {
            let names = strings("invalid");
            let patterns = |name: &str| {
                refusal["patterns"][name]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            };
            let list = names
                .iter()
                .map(|n| format!("{} ({})", n, patterns(n)))
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "run refused ({policy}): param(s) not matching their pattern: {}. Pass a value \
                 that matches with --param <name>=<value>, then re-run.",
                list
            )
        }
        p if p == apb_engine::consent::REFUSAL_POLICY => crate::consent::refusal_message(refusal),
        apb_engine::run_config::UNATTENDED_UNSUPPORTED => format!(
            "run refused ({policy}): {}",
            refusal["detail"].as_str().unwrap_or_default()
        ),
        other => format!("run refused ({other}): {refusal}"),
    }
}

/// `apb list [--scope]`: the project's playbooks, or with `--scope global`
/// the global store's (no project needed). A project listing nothing names
/// the global option when the global store holds playbooks.
pub(crate) fn run_list(root: &Path, scope: &str) -> ExitCode {
    let scope = match crate::util::parse_scope(scope) {
        Ok(s) => s,
        Err(code) => return code,
    };
    if scope == apb_core::scope::Scope::Global {
        return match global_summaries() {
            Ok(list) if list.is_empty() => {
                println!("no global playbooks");
                ExitCode::SUCCESS
            }
            Ok(list) => {
                print_summaries(&list);
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("list failed: {e}");
                ExitCode::from(2)
            }
        };
    }
    let reg = match open_registry(root) {
        Ok(r) => r,
        Err(c) => return c,
    };
    match reg.list() {
        Ok(list) if list.is_empty() => {
            println!("no playbooks in .apb/playbooks");
            let global = global_summaries().map(|l| l.len()).unwrap_or(0);
            if global > 0 {
                println!("the global store holds {global} playbook(s): apb list --scope global");
            }
            ExitCode::SUCCESS
        }
        Ok(list) => {
            print_summaries(&list);
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("list failed: {e}");
            ExitCode::from(2)
        }
    }
}

/// The playbooks of the global store; none when it does not exist.
fn global_summaries()
-> Result<Vec<apb_core::registry::PlaybookSummary>, apb_core::registry::RegistryError> {
    match apb_core::store::global_playbooks_parent().filter(|p| p.is_dir()) {
        Some(parent) => Registry::open_dir(&parent)?.list(),
        None => Ok(Vec::new()),
    }
}

fn print_summaries(list: &[apb_core::registry::PlaybookSummary]) {
    for wfs in list {
        println!(
            "{}\t{}\t(current: {}, versions: {})",
            wfs.id,
            wfs.name,
            wfs.current,
            wfs.versions.join(", ")
        );
    }
}

/// `apb validate [<id>] [--scope]`: the playbooks of the project, or with
/// `--scope global` of the global store, each validated with its store's
/// origin, its eval suite and scenarios, the profiles and scripts a run
/// would not find, and (validating all) its store's profile models. The
/// project's own findings (requires, connectors) run only in a project.
pub(crate) fn run_validate(root: &Path, name: Option<String>, scope: &str) -> ExitCode {
    use apb_core::profile_store::PlaybookOrigin;
    let scope = match crate::util::parse_scope(scope) {
        Ok(s) => s,
        Err(code) => return code,
    };
    let (reg, origin) = match scope {
        apb_core::scope::Scope::Project => match open_registry(root) {
            Ok(r) => (r, PlaybookOrigin::Project),
            Err(c) => return c,
        },
        apb_core::scope::Scope::Global => {
            let Some(parent) = apb_core::store::global_playbooks_parent() else {
                eprintln!(
                    "no global config dir: APB_CONFIG_DIR, XDG_CONFIG_HOME and HOME are all unset"
                );
                return ExitCode::from(2);
            };
            match Registry::open_dir(&parent) {
                Ok(r) if parent.join("playbooks").is_dir() => (r, PlaybookOrigin::Global),
                // No global store yet: nothing to validate, as `apb list
                // --scope global` lists nothing; a named playbook is not
                // there, as in an empty store.
                _ => {
                    return match name.as_deref() {
                        None => {
                            println!("no global playbooks");
                            ExitCode::SUCCESS
                        }
                        Some(id) => {
                            let id = crate::util::sanitize_for_terminal(id, 128);
                            println!("{id}: error playbook `{id}` not found");
                            ExitCode::from(1)
                        }
                    };
                }
            }
        }
    };
    let in_project = root.join(".apb").is_dir();
    let validate_all = name.is_none();
    // Whole-store validation enumerates by directory, not through the
    // listing: `Registry::list` drops a playbook that fails to load, which
    // would hide exactly the definitions a validator exists to report.
    let names: Vec<String> = match name {
        Some(n) => vec![n],
        None => reg.playbook_ids(),
    };
    let mut failed = false;
    for id in names {
        match reg.load(&id, None) {
            Ok(loaded) => {
                let ctx = ValidationContext::for_registry(&reg, origin)
                    .with_child_outputs(&loaded.playbook, &reg);
                let mut report = validate(&loaded.playbook, &ctx);
                // Profiles and scripts a run would not find here (V91, V92),
                // with their own severity: an error fails every run of this
                // checkout; V91 only warns when the global store, which is
                // machine-local, was the last place looked.
                report
                    .issues
                    .extend(apb_core::preflight::missing_references(
                        root,
                        origin,
                        &reg.version_dir(&id, &loaded.version),
                        &loaded.playbook,
                    ));
                for issue in &report.issues {
                    print_issue(&id, issue);
                }
                // The local preflight (requires, connectors): warnings, since
                // another machine may well meet them; the run gate refuses.
                if in_project {
                    for (code, message) in apb_core::preflight::findings(root, &loaded.playbook) {
                        println!("{id}: warning {code} {message}");
                    }
                }
                let playbook_dir = reg.base().join("playbooks").join(&id);
                // --- 0.24.0 eval suites ---
                let suite_issues =
                    apb_engine::eval::checks::validate_suite(&playbook_dir, &loaded.playbook);
                for issue in &suite_issues {
                    let sev = match issue.severity {
                        Severity::Error => "error",
                        Severity::Warning => "warning",
                    };
                    println!("{id}: {sev} {} {}", issue.code, issue.message);
                }
                let suite_ok = !suite_issues.iter().any(|i| i.severity == Severity::Error);
                // --- end 0.24.0 eval suites ---
                // Scenario files (`evals/scenarios/`, V146-V151): an error
                // fails the validation like an eval case's.
                let scenario_issues =
                    apb_core::scenario::validate_all(&playbook_dir, &loaded.playbook);
                for issue in &scenario_issues {
                    print_issue(&id, issue);
                }
                let scenarios_ok = !scenario_issues
                    .iter()
                    .any(|i| i.severity == Severity::Error);
                if report.is_valid() && suite_ok && scenarios_ok {
                    println!("{id}: OK");
                } else {
                    failed = true;
                }
            }
            Err(e) => {
                println!("{id}: error {e}");
                failed = true;
            }
        }
    }
    if validate_all && !validate_profile_models(&reg.base().join("profiles"), &reg.profiles()) {
        failed = true;
    }
    if failed {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

/// One validation issue as `apb validate` prints it: the playbook id, the
/// severity, the code, the message, then the node and the edge addresses.
fn print_issue(id: &str, issue: &apb_core::validate::Issue) {
    let sev = match issue.severity {
        Severity::Error => "error",
        Severity::Warning => "warning",
    };
    println!(
        "{id}: {sev} {} {}{}{}",
        issue.code,
        issue.message,
        issue
            .node
            .as_ref()
            .map(|n| format!(" (node `{n}`)"))
            .unwrap_or_default(),
        apb_core::validate::edges_segment(&issue.edges)
    );
}

/// Whole-store `apb validate` also checks every profile's models in the store
/// ([`apb_core::model_check`]): a model zcode's allowlist or the config's
/// `model_policy` refuses is an error (`zcode_model_not_allowed`,
/// `model_policy_violation`); one outside apb's list for its agent, or one the
/// installed agent does not list, is a warning; an unlisted id of a known
/// Claude family is an info note (`model_new_in_family`); a model on a cloud
/// route is judged by the catalog (`cloud_model_*`: an error when an agent
/// step cannot run on it, a warning when the catalog does not list it), and
/// a chain that spans privacy classes is a warning
/// (`profile_privacy_class_changes`); an agent with no invocation
/// form is an error (`agent_no_invocation`). Returns whether no profile had
/// an error. An unreadable profile is left to the run-time resolver, which
/// reports it with its own error.
fn validate_profile_models(profiles_dir: &Path, names: &[String]) -> bool {
    use apb_core::model_check::{self, ModelIssue};
    let docs: Vec<(&String, apb_core::profile::ProfileDoc)> = names
        .iter()
        .filter_map(|name| {
            let path = profiles_dir.join(name).join("profile.yaml");
            let doc = std::fs::read_to_string(&path)
                .ok()
                .and_then(|y| apb_core::profile::ProfileDoc::from_yaml(&y).ok())?;
            Some((name, doc))
        })
        .collect();
    if docs.is_empty() {
        return true;
    }
    let cx = model_check::ModelContext::load();
    // An agent with no invocation form (neither built in nor defined under
    // `agents:`) makes every run of the profile fail at start, in cli and in
    // host mode alike (the run snapshots the whole executor chain before it
    // knows which steps become host tasks), so it is an error here as it is
    // in `profile_write`. A broken global config is reported by the run
    // itself; it is not a finding about the profile.
    let global = apb_core::config::GlobalConfig::load().ok();
    let mut ok = true;
    for (name, doc) in &docs {
        // The document's structural problems (tiers, process_env), the
        // same check a run start and every profile write make.
        for problem in doc.problems() {
            println!("profile {name}: error {problem}");
            ok = false;
        }
        // The executor, its fallbacks and every tier (issue #165 Part 12).
        if let Some(global) = &global {
            let mut seen = std::collections::BTreeSet::new();
            for (agent, _) in doc.executor_pairs() {
                if seen.insert(agent) && apb_engine::invocation::spec_for(agent, global).is_err() {
                    println!(
                        "profile {name}: error agent_no_invocation agent `{agent}` has no invocation form (define `agents.{agent}.invocation` in the global config); every run of this profile fails at start"
                    );
                    ok = false;
                }
            }
        }
        for (agent, model) in doc.executor_pairs() {
            let Some(issue) = model_check::check(agent, model, &cx) else {
                continue;
            };
            match &issue {
                ModelIssue::NotAllowed(refusal) => {
                    println!("profile {name}: error zcode_model_not_allowed {refusal}");
                }
                ModelIssue::PolicyViolation(_) => println!(
                    "profile {name}: error {} {}",
                    issue.code(),
                    issue.describe(agent, model)
                ),
                ModelIssue::Unknown(_) | ModelIssue::NotAvailable => println!(
                    "profile {name}: warning {} {}",
                    issue.code(),
                    issue.describe(agent, model)
                ),
                ModelIssue::NewInFamily => println!(
                    "profile {name}: info {} {}",
                    issue.code(),
                    issue.describe(agent, model)
                ),
                ModelIssue::Cloud(c) => println!(
                    "profile {name}: {} {} {}",
                    if c.is_blocking() { "error" } else { "warning" },
                    issue.code(),
                    issue.describe(agent, model)
                ),
                ModelIssue::AgentNotInstalled | ModelIssue::Unverifiable => {}
            }
            if issue.is_blocking() {
                ok = false;
            }
        }
        let privacy = apb_core::agents::chain_privacy(doc.executor_pairs(), &cx.cloud);
        for w in &privacy.warnings {
            println!(
                "profile {name}: warning {w} the executor chain spans privacy classes ({})",
                apb_core::cloud_models::privacy::describe(&privacy.classes)
            );
        }
    }
    ok
}

/// The arguments of `apb run`.
#[derive(clap::Args, Debug)]
pub(crate) struct RunArgs {
    pub name: String,
    /// Definition scope: project (default) or global; a global playbook
    /// runs in this project
    #[arg(long, value_name = "SCOPE", default_value = "project")]
    pub scope: String,
    #[arg(long)]
    pub version: Option<String>,
    #[arg(long)]
    pub instruction: Option<String>,
    /// key=value, repeatable
    #[arg(long = "param", value_name = "K=V")]
    pub params: Vec<String>,
    /// Run beside a write-run that holds the workdir: this run takes no
    /// workdir lock (its detached driver none either), so both write the
    /// same tree at once
    #[arg(long)]
    pub allow_shared_workdir: bool,
    /// Run in the background under supervision: the engine spawns a
    /// background supervisor agent and watches its heartbeat
    #[arg(long)]
    pub supervise: bool,
    /// Start the run in a detached background process, print its id and
    /// return at once; follow it with `apb wait <run_id>`
    #[arg(long, conflicts_with = "supervise")]
    pub detach: bool,
    /// Run-level overrides YAML file (spec 11): swap models/executors
    /// without creating a new version
    #[arg(long)]
    pub overrides: Option<PathBuf>,
    /// Disable the node result cache for this run: no lookup and no
    /// admission anywhere in the run, regardless of what individual
    /// nodes declare
    #[arg(long, conflicts_with = "refresh_cache")]
    pub no_cache: bool,
    /// Skip cache lookup (never a hit) but still write fresh results, so
    /// a fresh execution overwrites any stale cached result
    #[arg(long)]
    pub refresh_cache: bool,
    /// Run id to continue as a fresh top-level retry (issue #42 finding 10).
    /// Links the new run to the predecessor in `apb runs`.
    #[arg(long = "continued-from", value_name = "RUN_ID")]
    pub continued_from: Option<String>,
    /// The run's working tree: agent and script nodes run in this
    /// directory (absolute, or relative to the project) and the run takes
    /// its busy lock instead of the project's, so runs over different git
    /// worktrees do not wait on each other. Overrides the playbook's
    /// `worktree`
    #[arg(long, value_name = "DIR")]
    pub worktree: Option<String>,
    /// Who executes the agent steps: cli (the default, the profiles'
    /// agent CLIs) or host (no CLI is spawned; every agent step becomes
    /// a host task that `apb tasks` lists and `apb tasks submit`
    /// answers, meant for an MCP host session)
    #[arg(long, value_name = "MODE")]
    pub execution: Option<String>,
    /// Consent to the playbook's irreversible effects (a push, a merge,
    /// a deploy) for a start without a person at a terminal, such as a
    /// CI step: pass the consent_nonce the refusal printed, which binds
    /// the consent to that version of the playbook. A bare flag is
    /// deprecated. At a terminal, apb asks instead
    #[arg(
        long,
        value_name = "CONSENT_NONCE",
        num_args = 0..=1,
        default_missing_value = "true",
        require_equals = true
    )]
    pub confirm_irreversible: Option<String>,
    /// Internal: the eval settings of a run `apb eval` starts (a JSON
    /// file with the spawn env overlay and the wall-clock deadline).
    #[arg(long, value_name = "FILE", hide = true)]
    pub eval_settings: Option<PathBuf>,
    /// Internal: the launch handoff `apb eval` wrote for this case
    /// (`apb_engine::launch_handoff`).
    #[arg(long, value_name = "FILE", hide = true)]
    pub launch_handoff: Option<PathBuf>,
    #[command(flatten)]
    pub launch: crate::launch::LaunchFlags,
    #[command(flatten)]
    pub budget: crate::budget::BudgetFlags,
    #[command(flatten)]
    pub notify: crate::notify::NotifyFlags,
    /// Print the estimate (time, tokens and cost from comparable runs) and
    /// exit without starting a run. With --overrides it is the estimate of
    /// the overridden executors; it does not combine with the start-only
    /// flags
    #[arg(
        long,
        conflicts_with_all = ["detach", "supervise", "continued_from", "worktree", "confirm_irreversible"]
    )]
    pub estimate: bool,
    /// Remember the given --param values and --instruction for this
    /// playbook in this project, for the next start that passes none.
    /// Secret params and credential-shaped values are never stored
    #[arg(long, conflicts_with = "estimate")]
    pub remember: bool,
    /// Run with no person watching (a CI job): every wait the playbook
    /// gives no unattended outcome (a review without `unattended: {
    /// decide }`, a publish, a question without a default) fails the run
    /// at once (hitl_required), and a budget pause fails it
    /// (budget_exhausted). It grants nothing: trust, the irreversible
    /// consent and the launch policy are asked as for any start. Refused
    /// with --supervise and --execution host
    #[arg(long, conflicts_with = "estimate")]
    pub unattended: bool,
    /// Refuse an unattended start whose loaded definition, or a
    /// sub-playbook it starts, the readiness report does not pass. The
    /// refusal comes from run preparation on the version the gate
    /// selected; without --unattended it exits 2.
    #[arg(long, conflicts_with = "estimate")]
    pub require_ready: bool,
    /// Waive the probation of this unattended start and of every
    /// sub-playbook it starts. Always asks the playbook id typed at an
    /// interactive terminal, whatever the probation stands at; refused in
    /// a run step and without one. Without --unattended it exits 2.
    #[arg(long, conflicts_with = "estimate")]
    pub waive_probation: bool,
    /// The run processes data from outside the operator (a third party's
    /// documents, messages or records): everything it produces stays in
    /// its run directory and nothing is kept for learning (no remembered
    /// input, node cache write, known problems, corrections, candidates or
    /// history). Fixed for the run's lifetime; refused with --remember
    #[arg(long, conflicts_with = "estimate")]
    pub external_data: bool,
    /// End the run aborted (deadline_exceeded) once it has run this long
    /// (a duration, `45m`, `2h`), the time a person paused it left out.
    /// Overrides the playbook's `deadline:`. `apb resume --deadline` grants
    /// more time
    #[arg(long, value_name = "DURATION")]
    pub deadline: Option<String>,
    /// Start this run at most once per KEY (a CI run id, an event id, a
    /// date): a repeat with the same key and the same params and
    /// instruction answers the run already started instead of starting
    /// another; another request under the key is refused. Kept 7 days
    /// (policy.yaml runs.start_key_days); never stored in clear
    #[arg(long, value_name = "KEY", conflicts_with = "estimate")]
    pub start_key: Option<String>,
    /// With --start-key: start a new run under a key whose run failed or
    /// was aborted
    #[arg(long, requires = "start_key")]
    pub start_key_reuse: bool,
}

/// `--remember`: stores what the start was given once the run gate and the
/// budget check passed, checked against the playbook's current version,
/// and prints what was kept and refused (names and reasons, never values).
fn remember_input(
    root: &Path,
    wref: &PlaybookRef,
    params: &BTreeMap<String, String>,
    instruction: Option<&str>,
) {
    let wref = PlaybookRef {
        version: None,
        ..wref.clone()
    };
    let result = apb_mcp::tools::memory::remember_for_ref(root, &wref, params, instruction);
    match result {
        Ok(v) => {
            let names = |key: &str| -> Vec<String> {
                v[key]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default()
            };
            let stored = names("remembered");
            let refused: Vec<String> = v["not_remembered"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .map(|r| {
                            format!(
                                "{} ({})",
                                sanitize_for_terminal(r["name"].as_str().unwrap_or(""), 64),
                                r["reason"].as_str().unwrap_or("")
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            let stored: Vec<String> = stored
                .iter()
                .map(|n| sanitize_for_terminal(n, 64))
                .collect();
            eprintln!(
                "remembered for this project: {}",
                if stored.is_empty() {
                    "nothing".to_string()
                } else {
                    stored.join(", ")
                }
            );
            if !refused.is_empty() {
                eprintln!("not remembered: {}", refused.join(", "));
            }
            for note in names("memory_diagnostics") {
                eprintln!("note: {note}");
            }
        }
        Err(e) => eprintln!("warning: the run input was not remembered: {e}"),
    }
}

/// Says which params (and whether the instruction) the start of `run_id`
/// took from the project's remembered input, so input nobody typed is
/// never silent.
fn print_recalled(root: &Path, run_id: &str) {
    let recalled = apb_engine::run_view::recalled_input(&root.join(".apb/runs").join(run_id));
    if !recalled.is_empty() {
        let names: Vec<String> = recalled
            .iter()
            .map(|n| sanitize_for_terminal(n, 64))
            .collect();
        eprintln!("used remembered input: {}", names.join(", "));
    }
}

/// What every CLI start sets on the engine options: the run's inputs and
/// its mode. The rest (the gate's pins, the consent, the cache, overrides,
/// execution and budget) is set by the caller.
struct CliStart {
    instruction: Option<String>,
    params: BTreeMap<String, String>,
    allow_shared_workdir: bool,
    continued_from: Option<String>,
    worktree: Option<String>,
    mode: RunMode,
    budget: Option<apb_core::budget::BudgetRequest>,
    notify: Option<apb_core::notify::NotifyRequest>,
    external_data: bool,
    deadline_ms: Option<u64>,
}

impl CliStart {
    /// Fail-fast on a busy workdir: this caller is a person waiting on the
    /// answer, who can retry, not an event source whose event dies with the
    /// refusal (see `RunOptions::workdir_queue_wait`).
    fn options(self) -> RunOptions {
        RunOptions {
            instruction: self.instruction,
            params: self.params,
            allow_shared_workdir: self.allow_shared_workdir,
            mode: self.mode,
            continued_from: self.continued_from,
            workdir_queue_wait: None,
            worktree: self.worktree,
            budget: self.budget,
            notify: self.notify,
            external_data: self.external_data,
            deadline_ms: self.deadline_ms,
            ..RunOptions::default()
        }
    }
}

/// The arguments of `apb run` a start key's request binds, as typed.
pub(crate) struct StartRequestArgs<'a> {
    pub version: Option<&'a str>,
    pub params: &'a BTreeMap<String, String>,
    pub instruction: Option<&'a str>,
    pub worktree: Option<&'a str>,
    pub overrides: Option<&'a apb_core::overrides::RunOverrides>,
    pub execution: Option<&'a str>,
    pub supervise: bool,
    pub cache: CacheRunMode,
    pub deadline_ms: Option<u64>,
    pub budget: Option<&'a apb_core::budget::BudgetRequest>,
    pub unattended: bool,
    pub allow_shared_workdir: bool,
    pub continued_from: Option<&'a str>,
    pub external_data: bool,
}

/// The request a start key of `apb run` binds: a plain mapping of the
/// arguments as typed (`--version` as given, the budget flags as typed,
/// never what a candidate or the budget question made of them).
pub(crate) fn start_request(a: &StartRequestArgs<'_>) -> apb_core::start_key::StartRequestFields {
    let overrides = a
        .overrides
        .and_then(|o| serde_json::to_vec(o).ok())
        .map(|b| apb_core::content::sha256_hex(&b));
    apb_core::start_key::StartRequestFields {
        v: apb_core::start_key::REQUEST_V,
        version: a.version.map(str::to_string),
        params: a.params.clone(),
        instruction: a.instruction.map(str::to_string),
        worktree: a.worktree.map(str::to_string),
        overrides,
        execution: a.execution.map(str::to_string),
        supervision: apb_core::start_key::label(&if a.supervise {
            RunMode::AgentSupervised
        } else {
            RunMode::Autonomous
        }),
        cache: apb_core::start_key::label(&a.cache),
        max_parallel: None,
        max_patches_per_run: None,
        context_max_bytes: None,
        context_compact_model: None,
        deadline_ms: a.deadline_ms,
        budget: a.budget.and_then(|b| serde_json::to_value(b).ok()),
        unattended: a.unattended,
        allow_shared_workdir: a.allow_shared_workdir,
        continued_from: a.continued_from.map(str::to_string),
        external_data: a.external_data,
    }
}

/// The lookup of a keyed `apb run` before its gate: `None` when the start
/// goes ahead, else the exit (a repeat prints the run and, in the
/// foreground, waits for it like `apb wait`; another request is refused).
fn key_lookup(
    root: &Path,
    wref: &PlaybookRef,
    req: &apb_core::start_key::StartKeyRequest,
    detached: bool,
) -> Option<ExitCode> {
    let scope = apb_core::scope::origin_scope_label(&wref.origin);
    match apb_engine::start_key::lookup(root, scope, &wref.id, req) {
        Ok(apb_engine::start_key::Lookup::Free) => None,
        Ok(apb_engine::start_key::Lookup::Started { run_id, .. }) => {
            Some(already_started(root, &run_id, detached))
        }
        Ok(apb_engine::start_key::Lookup::Conflict { run_id, .. }) => {
            eprintln!(
                "run refused ({}): the key names run {run_id}, started with other params or instruction; use another key",
                apb_engine::start_key::CONFLICT
            );
            Some(ExitCode::from(2))
        }
        Err(e) => Some(key_refused(&e)),
    }
}

/// A start key refusal: its code first, exit 2.
fn key_refused(e: &apb_engine::error::EngineError) -> ExitCode {
    let msg = match e {
        apb_engine::error::EngineError::Conflict(m)
        | apb_engine::error::EngineError::Invalid(m) => m.clone(),
        other => other.to_string(),
    };
    match msg.split_once(": ") {
        Some((code, rest)) if code.starts_with("start_key_") => {
            eprintln!("run refused ({code}): {rest}")
        }
        _ => eprintln!("run refused: {msg}"),
    }
    ExitCode::from(2)
}

/// The answer of a keyed start whose run already started: the run, then,
/// in the foreground, what `apb wait <run>` gives.
fn already_started(root: &Path, run_id: &str, detached: bool) -> ExitCode {
    println!("run already started: {run_id} (start key)");
    if detached {
        return ExitCode::SUCCESS;
    }
    wait_cmd(root, run_id, None, false)
}

/// Parses repeatable `--param key=value` flags.
fn parse_params(params: Vec<String>) -> Result<BTreeMap<String, String>, String> {
    let mut parsed = BTreeMap::new();
    for p in params {
        match p.split_once('=') {
            Some((k, v)) => {
                parsed.insert(k.to_string(), v.to_string());
            }
            None => return Err(format!("bad --param `{p}` (expected key=value)")),
        }
    }
    Ok(parsed)
}

pub(crate) fn run_cmd(root: &Path, args: RunArgs) -> ExitCode {
    let RunArgs {
        name,
        scope,
        version,
        instruction,
        params,
        allow_shared_workdir,
        supervise,
        detach,
        overrides: overrides_path,
        no_cache,
        refresh_cache,
        continued_from,
        worktree,
        execution,
        confirm_irreversible,
        eval_settings,
        launch_handoff,
        launch,
        budget,
        notify,
        estimate,
        remember,
        unattended,
        require_ready,
        waive_probation,
        external_data,
        deadline,
        start_key,
        start_key_reuse,
    } = args;
    // The flags that belong to an unattended start are refused without
    // one before anything else reads them.
    if require_ready && !unattended {
        eprintln!("--require-ready applies to an unattended start");
        return ExitCode::from(2);
    }
    if waive_probation && !unattended {
        eprintln!("--waive-probation applies to an unattended start");
        return ExitCode::from(2);
    }
    if waive_probation {
        // Inside a run step the waiver is refused: a step does not waive
        // probation.
        if let Some(from) = apb_core::step_env::StepCaller::from_env().describe() {
            eprintln!("--waive-probation is refused {from}: a run step does not waive probation");
            return ExitCode::from(2);
        }
        let id = sanitize_for_terminal(name.as_str(), 200);
        let line = format!(
            "--waive-probation lifts probation for `{id}` and for every sub-playbook this run starts, in this project"
        );
        let question = format!(
            "Waive probation and start `{id}` unattended? Type the playbook id to confirm:"
        );
        match crate::consent::ask_typed(&[line], &question) {
            None => {
                eprintln!(
                    "--waive-probation needs a person at an interactive terminal to type the playbook id; set unattended.waive_probation in the machine policy.yaml for a machine that runs alone"
                );
                return ExitCode::from(2);
            }
            Some(text) if text == name.as_str() => {}
            Some(_) => {
                eprintln!(
                    "not confirmed: the text typed is not `{}`; nothing was started",
                    sanitize_for_terminal(name.as_str(), 200)
                );
                return ExitCode::from(2);
            }
        }
    }
    // The playbook the command was asked for, and the two scope refusals,
    // both before any definition is read and before any run or remembered
    // input is written.
    let wref = match playbook_ref(&name, version.as_deref(), &scope) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    if supervise && wref.origin == Origin::Global {
        eprintln!(
            "run refused ({SUPERVISE_GLOBAL}): a supervised run of a global playbook is not supported; {}",
            apb_engine::run_origin::SUPERVISE_GLOBAL_OTHER_WAY
        );
        return ExitCode::from(2);
    }
    if eval_settings.is_some() && wref.origin == Origin::Global {
        eprintln!("--eval-settings is only for a project playbook");
        return ExitCode::from(2);
    }
    let (name, version) = (name.as_str(), version.as_deref());
    // A deadline argument that does not parse is refused before anything.
    let deadline_ms = match deadline.as_deref().map(apb_engine::run_deadline::parse_arg) {
        None => None,
        Some(Ok(ms)) => Some(ms),
        Some(Err(e)) => {
            eprintln!("run refused ({e})");
            return ExitCode::from(2);
        }
    };
    let execution = execution.as_deref();
    if Registry::open(root).is_err() {
        eprintln!("no project here (run `apb init`)");
        return ExitCode::from(2);
    }
    // Host execution mode (0.23.0): a CLI start never gets the host
    // fallback (nothing here serves tasks unless the caller asked for host).
    let execution_mode = match execution {
        None => None,
        Some(v) => match apb_core::execution::ExecutionMode::parse(v) {
            Some(m) => Some(m),
            None => {
                eprintln!("bad --execution `{v}` (expected cli or host)");
                return ExitCode::from(2);
            }
        },
    };
    let host = execution_mode == Some(apb_core::execution::ExecutionMode::Host);
    // External data (capability run-external-data): the effective flag
    // (inherited from a flagged predecessor) and the remember refusal,
    // before anything is written.
    let external_data = match apb_engine::external_data::for_surface_start(
        root,
        external_data.then_some(true),
        continued_from.as_deref(),
    )
    .and_then(|flag| apb_engine::external_data::check_remember(flag, remember).map(|()| flag))
    {
        Ok(flag) => flag,
        Err(refusal) => {
            eprintln!("run failed: {refusal}");
            return ExitCode::from(2);
        }
    };
    // clap's `conflicts_with` already refuses `--no-cache --refresh-cache`
    // together before we get here; this is just the flags-to-enum mapping.
    let cache = if no_cache {
        CacheRunMode::Off
    } else if refresh_cache {
        CacheRunMode::Refresh
    } else {
        CacheRunMode::Auto
    };
    let mut eval = match eval_settings.as_deref().map(crate::eval::read_run_settings) {
        None => None,
        Some(Ok(s)) => Some(s),
        Some(Err(e)) => {
            eprintln!("bad --eval-settings: {e}");
            return ExitCode::from(2);
        }
    };
    let mut parsed = match parse_params(params) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    // An eval case's params come in its private settings file, never on
    // argv; they are taken out of it so the run config holds them once.
    if let Some(e) = eval.as_mut() {
        parsed.extend(std::mem::take(&mut e.params));
    }
    let budget = match budget.request() {
        Ok(b) => b,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    let notify = match notify.request() {
        Ok(n) => n,
        Err(e) => {
            eprintln!("bad notify flags: {e}");
            return ExitCode::from(2);
        }
    };
    // Run-level overrides from a yaml file (spec 11).
    let overrides = match overrides_path.as_deref() {
        Some(path) => match std::fs::read_to_string(path)
            .map_err(|e| e.to_string())
            .and_then(|raw| apb_core::overrides::RunOverrides::from_yaml(&raw))
        {
            Ok(o) => Some(o),
            Err(e) => {
                eprintln!("bad --overrides `{}`: {e}", path.display());
                return ExitCode::from(2);
            }
        },
        None => None,
    };
    // The start key: the request captured from the arguments as typed,
    // before the gate, a candidate or the budget question change anything,
    // and the read-only lookup before them.
    let start_key = match start_key.as_deref() {
        None => None,
        Some(raw) => {
            let fields = start_request(&StartRequestArgs {
                version,
                params: &parsed,
                instruction: instruction.as_deref(),
                worktree: worktree.as_deref(),
                overrides: overrides.as_ref(),
                execution: execution_mode.map(|m| m.as_str()),
                supervise,
                cache,
                deadline_ms,
                budget: budget.as_ref(),
                unattended,
                allow_shared_workdir,
                continued_from: continued_from.as_deref(),
                external_data,
            });
            let req = match apb_core::start_key::StartKey::parse(raw).and_then(|key| {
                apb_core::start_key::StartRequest::capture(&fields)
                    .map_err(|e| e.to_string())
                    .map(|request| apb_core::start_key::StartKeyRequest {
                        key,
                        reuse: start_key_reuse,
                        request,
                    })
            }) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("run refused ({}): {e}", apb_core::start_key::INVALID);
                    return ExitCode::from(2);
                }
            };
            if let Some(exit) = key_lookup(root, &wref, &req, detach || supervise) {
                return exit;
            }
            Some(req)
        }
    };
    // The checks that read the environment or the settings (the unattended
    // mode's, the execution resolution) come after the lookup: a repeat of
    // a keyed start answers its run even when the environment changed.
    // An unattended start that also asks for what the mode cannot hold
    // (supervision, host execution, asked for or resolved) is refused
    // before anything is written, by the run gate's own check, with the
    // start action that answers it.
    let unattended_start = apb_engine::gate::UnattendedStart {
        unattended,
        mode: if supervise {
            RunMode::AgentSupervised
        } else {
            RunMode::Autonomous
        },
        execution: &apb_core::execution::ExecutionRequest {
            mode: execution_mode,
            ..Default::default()
        },
    };
    if let Err(refusal) = apb_engine::gate::check_unattended(root, &unattended_start) {
        let actions = apb_mcp::tools::actions::start_actions(
            apb_engine::next_action::start::StartOf::of(&wref),
            &refusal,
        );
        eprintln!("run failed: {}", gate_refusal_message(&refusal));
        for line in crate::actions::start_lines(&actions) {
            eprintln!("  {line}");
        }
        return ExitCode::from(2);
    }
    if supervise && host {
        eprintln!(
            "--execution host spawns no agent CLI, so it cannot start a background supervisor agent (--supervise)"
        );
        return ExitCode::from(2);
    }
    let request = apb_core::execution::ExecutionRequest {
        mode: execution_mode,
        ..Default::default()
    };
    let execution_name = match apb_core::execution::resolve_for(root, &request) {
        Ok(r) => r.mode.as_str(),
        Err(e) => {
            eprintln!("run failed: {e}");
            return ExitCode::from(2);
        }
    };
    if estimate {
        return crate::budget::estimate_cmd(
            root,
            &wref,
            execution_name,
            budget.as_ref(),
            overrides.as_ref(),
        );
    }
    if supervise && overrides.is_some() {
        eprintln!("--overrides is not yet supported together with --supervise");
        return ExitCode::from(2);
    }
    if supervise && cache != CacheRunMode::Auto {
        eprintln!("--no-cache/--refresh-cache is not yet supported together with --supervise");
        return ExitCode::from(2);
    }
    // 0.24.0 irreversible consent: the flag's nonce, or a person answering
    // the terminal question.
    let how = crate::consent::CliConsent::Ask {
        flag: confirm_irreversible,
    };
    if eval.is_some() && (supervise || host) {
        eprintln!("--eval-settings is only for a cli run");
        return ExitCode::from(2);
    }
    // Who launches: an eval case runs under the authorization its parent
    // `apb eval` checked (a handoff bound to the definition under test);
    // anything else is this CLI, at a terminal or not, or a run step.
    let launch_kind = match &continued_from {
        Some(pred) => apb_engine::gate::launch::LaunchKind::ContinueFrom {
            run_id: pred.clone(),
            node: String::new(),
        },
        None => apb_engine::gate::launch::LaunchKind::Start,
    };
    let launch = match launch_handoff.as_deref() {
        Some(path) => crate::eval::case_launch(root, path, launch_kind),
        None => launch.context(launch_kind),
    }
    .with_external_data(external_data);
    if supervise {
        // The detached child has no terminal, so the consent is obtained
        // here, against the same gate the child runs, and forwarded with the
        // nonce of the tree it was given for.
        let mut probe = RunOptions {
            params: parsed.clone(),
            external_data,
            ..Default::default()
        };
        // The supervised start crosses a detached spawn bound to the
        // project playbook: `wref` is a project reference here (a global
        // one is refused above).
        let (granted, start_version) = match gate_run(root, &wref, true, &mut probe, &how, &launch)
        {
            Ok(g) => g,
            Err(msg) => {
                eprintln!("run failed: {msg}");
                return ExitCode::from(2);
            }
        };
        // The child gets the launch decision and the consent in a handoff
        // file (never on argv), with the version and choice this gate made:
        // its own gate makes no draw and must reach the same permit.
        let Some(grant) = probe.launch.take() else {
            eprintln!("run failed: the run gate gave no launch grant");
            return ExitCode::from(2);
        };
        let requested = version;
        let version = start_version.as_deref();
        let selected = at_version(&wref, version);
        let budget = match crate::budget::prestart(root, &selected, execution_name, budget, None) {
            Ok(b) => b.budget,
            Err(e) => {
                eprintln!("run failed: {e}");
                return ExitCode::from(2);
            }
        };
        if let Err(e) = crate::notify::start_check(root, &selected, notify.as_ref()) {
            eprintln!("run failed: {e}");
            return ExitCode::from(2);
        }
        // The start commits here: its driver takes the grant from a handoff
        // that carries no challenge, so a billing confirmation is spent now.
        if let Err(e) = grant.consume_challenge() {
            eprintln!("run failed: {e}");
            return ExitCode::from(2);
        }
        if remember {
            remember_input(root, &wref, &parsed, instruction.as_deref());
        }
        // Background (non-blocking) supervised run: the engine itself spawns
        // a background agent and watches its heartbeat. The drive loop
        // itself cannot stay in the current process - std::thread does not
        // outlive its own process, and this CLI invocation must return right
        // after printing the run_id (see spawn_detached_supervised) - so the
        // drive loop moves into a separate OS process detached from the
        // parent (the hidden `__drive-supervised` subcommand).
        let handoff = apb_engine::launch_handoff::Handoff::Supervise {
            grant: apb_engine::gate::launch::HandoffGrant {
                record: grant.record.clone(),
                binding: apb_engine::gate::launch::HandoffBinding::Nonce {
                    nonce: grant.nonce.clone().unwrap_or_default(),
                },
                // The driver reads the config dir this check read.
                config_dir: apb_core::config::config_dir(),
            },
            version: grant.version.clone().unwrap_or_default(),
            choice: grant
                .choice
                .unwrap_or(apb_engine::gate::launch::Choice::Explicit),
            consent: granted.map(|g| apb_engine::launch_handoff::ForwardedConsent {
                by: g.by,
                nonce: g.nonce,
            }),
            deadline_ms,
            start_key: start_key
                .as_ref()
                .map(apb_engine::launch_handoff::HandoffStartKey::of),
            // The params cross in the handoff, never on the child's argv.
            params: parsed,
        };
        let handoff = match apb_engine::launch_handoff::write(root, &handoff) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("run failed: cannot hand the launch over: {e}");
                return ExitCode::from(2);
            }
        };
        return spawn_detached_supervised(
            root,
            name,
            requested,
            instruction.as_deref(),
            allow_shared_workdir,
            continued_from.as_deref(),
            worktree.as_deref(),
            &handoff,
            budget.as_ref(),
            notify.as_ref(),
            external_data,
        );
    }
    let mut opts = CliStart {
        instruction,
        params: parsed,
        allow_shared_workdir,
        continued_from,
        worktree,
        mode: RunMode::Autonomous,
        budget: None,
        notify: None,
        external_data,
        deadline_ms,
    }
    .options();
    opts.overrides = overrides;
    opts.cache = cache;
    opts.execution = request;
    opts.unattended = unattended;
    opts.waive_probation = waive_probation;
    opts.require_ready = require_ready;
    opts.eval = eval;
    opts.start_key = start_key;
    // The consent and the `expected_*` pins come from the run gate
    // (`gate_run`).
    let start_version = match gate_run(root, &wref, false, &mut opts, &how, &launch) {
        Ok((_, v)) => v,
        Err(msg) => {
            eprintln!("run failed: {msg}");
            return ExitCode::from(2);
        }
    };
    let version = start_version.as_deref();
    // The same reference the gate resolved (`gate_run`), at the version
    // it selected.
    let selected = at_version(&wref, version);
    // An unattended start warns when the version the gate selected is not
    // ready to run alone: it decides nothing, and the refusal of
    // --require-ready comes from preparation.
    if unattended {
        match apb_engine::fit::assess(root, &selected) {
            Ok(report) => {
                if let Some(d) = apb_engine::fit::not_ready_detail(&report.readiness) {
                    eprintln!(
                        "warning: not ready to run alone: {}",
                        sanitize_for_terminal(&d, 400)
                    );
                }
            }
            Err(e) => eprintln!(
                "warning: not ready to run alone: the fit report could not be made: {}",
                sanitize_for_terminal(&e.to_string(), 400)
            ),
        }
    }
    let resolved = apb_core::execution::resolve_for(root, &opts.execution);
    // What the resolution ignored (APB_EXECUTION=cli over --execution host,
    // a project that tried to set the mode) is said, never silent.
    if let Ok(r) = &resolved {
        for note in &r.notes {
            eprintln!("note: {note}");
        }
    }
    let host = host && resolved.is_ok_and(|r| r.mode == apb_core::execution::ExecutionMode::Host);
    match crate::budget::prestart(
        root,
        &selected,
        execution_name,
        budget,
        opts.overrides.as_ref(),
    ) {
        Ok(b) => {
            opts.budget = b.budget;
            opts.estimate = b.shown;
        }
        Err(e) => {
            eprintln!("run failed: {e}");
            return ExitCode::from(2);
        }
    }
    if let Err(e) = crate::notify::start_check(root, &selected, notify.as_ref()) {
        eprintln!("run failed: {e}");
        return ExitCode::from(2);
    }
    opts.notify = notify;
    if remember {
        remember_input(root, &selected, &opts.params, opts.instruction.as_deref());
    }
    // The target of the version the gate selected, resolved once for a
    // global playbook; a resolver error is the start's error.
    let target = match start_target(root, &selected) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("run failed: {e}");
            return ExitCode::from(2);
        }
    };
    if detach {
        let started = match target {
            StartTarget::Project => apb_engine::start_detached(root, name, version, opts),
            StartTarget::Global(resolved) => apb_engine::start_detached_resolved(&resolved, opts),
        };
        return detached_started(root, started, host);
    }
    if host {
        return run_host_foreground(root, name, version, &target, opts);
    }
    let finished = match target {
        StartTarget::Project => run(root, name, version, opts),
        StartTarget::Global(resolved) => apb_engine::run_resolved(&resolved, opts),
    };
    foreground_finished(root, finished)
}

/// What a `--detach` start prints and exits with, for either scope.
fn detached_started(
    root: &Path,
    started: Result<String, apb_engine::error::EngineError>,
    host: bool,
) -> ExitCode {
    match started {
        Err(apb_engine::error::EngineError::AlreadyStarted(id)) => already_started(root, &id, true),
        Ok(run_id) => {
            println!("run started: {run_id}");
            print_recalled(root, &run_id);
            if host {
                println!(
                    "host execution mode: its agent steps wait as host tasks; `apb tasks {run_id}` lists them"
                );
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("run failed: {e}");
            ExitCode::from(2)
        }
    }
}

/// What a synchronous start prints and exits with, for either scope.
fn foreground_finished(
    root: &Path,
    finished: Result<apb_engine::scheduler::RunResult, apb_engine::error::EngineError>,
) -> ExitCode {
    match finished {
        Err(apb_engine::error::EngineError::AlreadyStarted(id)) => {
            already_started(root, &id, false)
        }
        Ok(res) => {
            if res.outcome == RunStatus::Running {
                let exit = released_exit(root, &res.run_id);
                print_recalled(root, &res.run_id);
                return exit;
            }
            println!("run {} finished: {}", res.run_id, res.outcome.as_str());
            print_recalled(root, &res.run_id);
            match res.outcome {
                RunStatus::Succeeded => ExitCode::SUCCESS,
                _ => ExitCode::from(1),
            }
        }
        Err(e) => {
            eprintln!("run failed: {e}");
            ExitCode::from(2)
        }
    }
}

/// A foreground host-mode run (0.23.0): drives the run on a thread of this
/// process, names every host task as it appears (it waits for `apb tasks
/// submit`), and returns with the run's outcome.
fn run_host_foreground(
    root: &Path,
    name: &str,
    version: Option<&str>,
    target: &StartTarget,
    opts: RunOptions,
) -> ExitCode {
    let started = match target {
        StartTarget::Project => apb_engine::run_background(root, name, version, opts),
        StartTarget::Global(resolved) => apb_engine::run_background_resolved(resolved, opts),
    };
    let run_id = match started {
        Ok(id) => id,
        Err(apb_engine::error::EngineError::AlreadyStarted(id)) => {
            return already_started(root, &id, false);
        }
        Err(e) => {
            eprintln!("run failed: {e}");
            return ExitCode::from(2);
        }
    };
    println!("run started: {run_id} (host execution mode)");
    print_recalled(root, &run_id);
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let announcer = {
        let (root, run_id, stop) = (root.to_path_buf(), run_id.clone(), stop.clone());
        std::thread::spawn(move || crate::tasks::announce_tasks(root, run_id, stop))
    };
    let outcome = loop {
        match apb_engine::run_wait::wait_run(root, &run_id, std::time::Duration::from_secs(3600)) {
            Ok(r) if r.reason == apb_engine::run_wait::WaitReason::Finished => break Ok(r.status),
            Ok(_) => continue,
            Err(e) => break Err(e),
        }
    };
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = announcer.join();
    match outcome {
        Ok(status) => {
            println!("run {run_id} finished: {}", status.as_str());
            match status {
                RunStatus::Succeeded => ExitCode::SUCCESS,
                _ => ExitCode::from(1),
            }
        }
        Err(e) => {
            eprintln!("run failed: {e}");
            ExitCode::from(2)
        }
    }
}

/// The handshake of a supervised child whose keyed start found its run.
const ALREADY: &str = "ALREADY: ";

/// Spawns `playbook __drive-supervised ...` as a separate OS process detached
/// from the current one (null stdio, we do not wait for it to finish) - it is
/// this child, not a thread of the current process, that actually drives the
/// run, and it will outlive this CLI invocation. Waits for a handshake file
/// (short polling, on the order of seconds, not the duration of the run
/// itself) with the run_id, which the child writes right after preparing the
/// run (before drive starts) - and only then prints
/// "supervised run started: <run_id>" and returns control without waiting
/// for the run itself to finish.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_detached_supervised(
    root: &Path,
    name: &str,
    version: Option<&str>,
    instruction: Option<&str>,
    allow_shared_workdir: bool,
    continued_from: Option<&str>,
    worktree: Option<&str>,
    handoff: &Path,
    budget: Option<&apb_core::budget::BudgetRequest>,
    notify: Option<&apb_core::notify::NotifyRequest>,
    external_data: bool,
) -> ExitCode {
    // Whatever happens below, the handoff never outlives this call: the
    // child deletes it when it takes it, this removes it otherwise.
    struct Discard<'a>(&'a Path);
    impl Drop for Discard<'_> {
        fn drop(&mut self) {
            apb_engine::launch_handoff::discard(self.0);
        }
    }
    let _discard = Discard(handoff);
    let exe = match apb_core::fsutil::reexec_exe() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("run failed: cannot resolve own executable: {e}");
            return ExitCode::from(2);
        }
    };
    let handshake = std::env::temp_dir().join(format!(
        "apb-supervise-handshake-{}-{}.txt",
        std::process::id(),
        apb_core::clock::now_ms(),
    ));

    let mut cmd = std::process::Command::new(&exe);
    cmd.arg("__drive-supervised").arg(name);
    if let Some(v) = version {
        cmd.arg("--version").arg(v);
    }
    if let Some(instr) = instruction {
        cmd.arg("--instruction").arg(instr);
    }
    if allow_shared_workdir {
        cmd.arg("--allow-shared-workdir");
    }
    if let Some(pred) = continued_from {
        cmd.arg("--continued-from").arg(pred);
    }
    if let Some(tree) = worktree {
        cmd.arg("--worktree").arg(tree);
    }
    // The params are in the handoff: the child refuses to start without it.
    cmd.arg("--launch-handoff")
        .arg(handoff)
        .arg("--params-in-handoff");
    if let Some(b) = budget {
        cmd.args(crate::budget::BudgetFlags::args_of(b));
    }
    if let Some(n) = notify {
        cmd.args(crate::notify::NotifyFlags::args_of(n));
    }
    // The child prepares the run itself, so the flag crosses on its argv.
    if external_data {
        cmd.arg("--external-data");
    }
    cmd.arg("--handshake").arg(&handshake);
    cmd.current_dir(root);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let child = match apb_core::fsutil::spawn_when_not_busy(&mut cmd) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("run failed: cannot spawn supervised drive process: {e}");
            return ExitCode::from(2);
        }
    };
    // We do not wait for the child (`wait`) - this is exactly what makes the
    // run non-blocking for the caller; dropping `Child` orphans the process,
    // which is intentional (the same trick as in
    // CliAdapter::spawn_supervisor).
    drop(child);

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(content) = std::fs::read_to_string(&handshake)
            && !content.is_empty()
        {
            let _ = std::fs::remove_file(&handshake);
            if let Some(msg) = content.strip_prefix("ERR: ") {
                eprintln!("run failed: {msg}");
                return ExitCode::from(2);
            }
            if let Some(id) = content.strip_prefix(ALREADY) {
                println!("run already started: {id} (start key)");
                return ExitCode::SUCCESS;
            }
            println!("supervised run started: {content}");
            return ExitCode::SUCCESS;
        }
        if Instant::now() > deadline {
            let _ = std::fs::remove_file(&handshake);
            eprintln!("run failed: supervised drive process did not report a run_id in time");
            return ExitCode::from(2);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Body of the hidden `__drive-supervised` subcommand - runs in a separate
/// process detached from the parent (see `spawn_detached_supervised`).
/// Synchronously prepares the run (the same path as `run_background`:
/// registration, validation, run_dir, workdir lock, initial spawn of the
/// background agent), reports the run_id through the handshake file, and
/// only then drives the run forward - the whole drive loop is synchronous in
/// THIS process, which is what lets the run outlive the original CLI
/// invocation.
#[allow(clippy::too_many_arguments)]
pub(crate) fn drive_supervised_child(
    root: &Path,
    name: &str,
    version: Option<&str>,
    instruction: Option<String>,
    params: Vec<String>,
    allow_shared_workdir: bool,
    continued_from: Option<String>,
    worktree: Option<String>,
    launch_handoff: Option<&Path>,
    params_in_handoff: bool,
    handshake: &Path,
    budget: &crate::budget::BudgetFlags,
    notify: &crate::notify::NotifyFlags,
    external_data: bool,
) -> ExitCode {
    let parsed = parse_params(params).and_then(|p| {
        let b = budget.request()?;
        notify.request().map(|n| (p, b, n))
    });
    let (parsed, budget, notify) = match parsed {
        Ok(v) => v,
        Err(e) => {
            let _ = atomic_write(handshake, format!("ERR: {e}").as_bytes());
            return ExitCode::from(2);
        }
    };
    // The consent and the `expected_*` pins come from the run gate
    // (`gate_run`).
    let mut opts = CliStart {
        instruction,
        params: parsed,
        allow_shared_workdir,
        continued_from,
        worktree,
        mode: RunMode::AgentSupervised,
        budget,
        notify,
        external_data,
        deadline_ms: None,
    }
    .options();
    // The launch decision and the consent the parent obtained, from the
    // handoff its parent wrote: each checked against this process's own
    // gate by its nonce, so a tree that changed in between is refused.
    // Without a valid handoff this process is the CLI without a terminal.
    let kind = match &opts.continued_from {
        Some(pred) => apb_engine::gate::launch::LaunchKind::ContinueFrom {
            run_id: pred.clone(),
            node: String::new(),
        },
        None => apb_engine::gate::launch::LaunchKind::Start,
    };
    let mut launch = apb_engine::gate::launch::LaunchContext::new(
        apb_engine::gate::launch::Initiator::cli(false),
        kind,
    )
    .with_external_data(external_data);
    let mut how = crate::consent::CliConsent::None;
    let parent = apb_engine::launch_handoff::parent_pid();
    let mut handed_params = false;
    match launch_handoff.map(|p| apb_engine::launch_handoff::take(root, p, parent)) {
        Some(Ok(apb_engine::launch_handoff::Handoff::Supervise {
            grant,
            version: v,
            choice,
            consent,
            deadline_ms,
            start_key,
            params,
        })) => {
            opts.params.extend(params);
            handed_params = true;
            opts.deadline_ms = deadline_ms;
            opts.start_key = start_key.and_then(|k| k.request());
            launch = launch
                .confirmed(Some(
                    apb_engine::gate::launch::LaunchConfirmation::Forwarded {
                        handoff: Box::new(grant),
                    },
                ))
                .fixed(Some(v), Some(choice.as_str()));
            if let Some(c) = consent {
                how = crate::consent::CliConsent::Forwarded {
                    by: c.by,
                    nonce: c.nonce,
                };
            }
        }
        Some(Ok(_)) => eprintln!("apb: the launch handoff is not a supervised start's"),
        Some(Err(e)) => eprintln!("apb: launch handoff refused: {e}"),
        None => {}
    }
    // The parent put the params in the handoff: without it this start
    // would run without them, so it does not start at all.
    if params_in_handoff && !handed_params {
        let _ = atomic_write(
            handshake,
            b"ERR: the run's params were in a launch handoff this process did not take",
        );
        return ExitCode::from(2);
    }
    let child_wref = playbook_ref(name, version, "project").expect("the project scope parses");
    let start_version = match gate_run(root, &child_wref, true, &mut opts, &how, &launch) {
        Ok((_, v)) => v,
        Err(msg) => {
            let _ = atomic_write(handshake, format!("ERR: {msg}").as_bytes());
            return ExitCode::from(2);
        }
    };
    let version = start_version.as_deref();
    let prepared = match prepare_supervised_background(root, name, version, opts) {
        Ok(p) => p,
        // A keyed start that lost the race to the same request: the parent
        // answers that run.
        Err(apb_engine::error::EngineError::AlreadyStarted(id)) => {
            let _ = atomic_write(handshake, format!("{ALREADY}{id}").as_bytes());
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            let _ = atomic_write(handshake, format!("ERR: {e}").as_bytes());
            return ExitCode::from(2);
        }
    };
    if atomic_write(handshake, prepared.run_id().as_bytes()).is_err() {
        // The parent can no longer learn the run_id - best effort: we keep
        // driving the run forward anyway, it just won't show up in the
        // parent's stdout (it's visible via `apb runs`/`.apb/runs`).
    }
    match drive_prepared(root, prepared) {
        Ok(res) => match res.outcome {
            RunStatus::Succeeded => ExitCode::SUCCESS,
            _ => ExitCode::from(1),
        },
        Err(_) => ExitCode::from(1),
    }
}

/// The arguments of the hidden `__drive-run` subcommand.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DriveRunArgs<'a> {
    pub(crate) from_node: Option<&'a str>,
    pub(crate) resume: bool,
    pub(crate) allow_environment_drift: bool,
    pub(crate) by: Option<&'a str>,
    /// The engine's resume of one pause or release.
    pub(crate) hold: Option<apb_engine::pause::WakeHold>,
    /// `--retry-now`: the waiting retries the resume starts now.
    pub(crate) retry_now: Option<apb_engine::scheduler::RetryNow<'a>>,
    pub(crate) budget_json: Option<&'a str>,
    pub(crate) launch_handoff: Option<&'a Path>,
    /// More time the resume grants the run's deadline, milliseconds.
    pub(crate) deadline_ms: Option<u64>,
}

/// Body of the hidden `__drive-run` subcommand: the detached driver process.
/// The run was already prepared (or already ran, for `--resume`) by whoever
/// spawned us - CLI, MCP server, anything that calls
/// `apb_engine::driver::spawn_detached_driver` - and everything this process
/// needs is on disk under `runs/<run_id>`. The whole drive loop is synchronous
/// HERE, which is what lets the run outlive the process that launched it.
///
/// Stdio is normally nulled by the spawner, so the exit code carries the
/// outcome; diagnostics still go to stderr for the case where the command is
/// invoked directly.
pub(crate) fn drive_run_child(root: &Path, run_id: &str, args: &DriveRunArgs<'_>) -> ExitCode {
    let DriveRunArgs {
        from_node,
        resume,
        allow_environment_drift,
        by,
        hold,
        retry_now,
        budget_json,
        launch_handoff,
        deadline_ms,
    } = *args;
    // The resume's launch grant, from the handoff its parent wrote; without
    // a valid one the engine continues only a run that needs none.
    let launch = launch_handoff.and_then(|path| {
        match apb_engine::launch_handoff::take(root, path, apb_engine::launch_handoff::parent_pid())
        {
            Ok(apb_engine::launch_handoff::Handoff::Resume(grant)) => Some(grant),
            Ok(_) => {
                eprintln!("apb: the launch handoff is not a resume's");
                None
            }
            Err(e) => {
                eprintln!("apb: launch handoff refused: {e}");
                None
            }
        }
    });
    let budget = match budget_json.map(serde_json::from_str::<apb_engine::budget::BudgetResume>) {
        Some(Err(e)) => Err(apb_engine::error::EngineError::Invalid(format!(
            "unreadable budget change: {e}"
        ))),
        Some(Ok(b)) => Ok(Some(b)),
        None => Ok(None),
    };
    let res = if resume && let Some(hold) = hold {
        apb_engine::scheduler::resume_held(root, run_id, hold, launch.as_ref())
    } else if resume {
        let by = by
            .and_then(apb_engine::pause::PauseBy::parse)
            .unwrap_or(apb_engine::pause::PauseBy::Operator);
        budget.and_then(|budget| {
            apb_engine::scheduler::resume_req(
                root,
                run_id,
                &apb_engine::scheduler::ResumeRequest {
                    from_node,
                    allow_environment_drift,
                    by,
                    budget: budget.as_ref(),
                    launch: launch.as_ref(),
                    retry_now,
                    deadline_ms,
                },
            )
        })
    } else {
        apb_engine::drive_run_from_dir(root, run_id)
    };
    match res {
        Ok(r) => match r.outcome {
            RunStatus::Succeeded => ExitCode::SUCCESS,
            _ => ExitCode::from(1),
        },
        // A resume that a newer pause, resume or stop replaced in the
        // meantime (the engine's resume of an old pause, or two resumes
        // racing): nothing to do and nothing to record. The caller of a
        // detached resume (MCP `run_resume`, the dashboard) was already told
        // the run resumed; the journal then shows what replaced it (the
        // winning `run_resumed`, the newer `run_paused`, or the stop), which
        // `run_status` reports. Journaling the lost race as well would add a
        // marker that supervisor wakes and reports read as an action.
        Err(apb_engine::error::EngineError::Conflict(why))
            if why == apb_engine::scheduler::PAUSE_SUPERSEDED
                || why == apb_engine::scheduler::RELEASE_SUPERSEDED
                || why == apb_engine::scheduler::RESUME_SUPERSEDED =>
        {
            ExitCode::SUCCESS
        }
        Err(e) => {
            // A detached driver's stdio is nulled by the spawner, so an error
            // here would vanish with the process. Record it as a RunError event
            // so `run_status` and `apb doctor --run` show why the resume never
            // moved the run (issue #45 finding 3). Best effort: a write failure
            // must not mask the original error we are about to report on stderr.
            let reason = e.to_string();
            if let Err(write_err) = apb_engine::record_run_error(root, run_id, None, &reason) {
                eprintln!(
                    "drive of run `{run_id}` failed: {e}; could not record startup error to run log: {write_err}"
                );
            } else {
                eprintln!("drive of run `{run_id}` failed: {e}");
            }
            ExitCode::from(2)
        }
    }
}

/// Which wait a `__pause-waker` belongs to.
#[derive(Debug, Clone, Copy)]
pub(crate) enum WakerFor {
    /// The `run_paused` at this journal sequence.
    Pause(u64),
    /// The `drive_released` at this journal sequence.
    Release(u64),
    /// The notifications the drive's last sweep could not send.
    Notify,
    /// The follow-up due after the run's `run_finished` at this seq.
    FollowUp(u64),
    /// The run's deadline while no driver holds it.
    Deadline,
}

/// Body of the hidden `__pause-waker` subcommand (issue #200): sleeps until
/// the pause at journal sequence `seq` reaches its `until`, or the release
/// reaches its wake time, then resumes the run if that pause or release
/// still holds it; or retries the run's unsent notifications. Stdio is
/// nulled by the spawner; the exit code says what happened (0 resumed,
/// swept or nothing to do, 1 refused, 2 error).
pub(crate) fn pause_waker_cmd(root: &Path, run_id: &str, waker: WakerFor) -> ExitCode {
    // Whoever started this waker learns on its stdout once it holds its
    // lease (`apb resume --all` reports it armed only then).
    apb_engine::waker::acknowledge_on_hold();
    let woke = match waker {
        WakerFor::Pause(seq) => apb_engine::pause::run_waker(root, run_id, seq),
        WakerFor::Release(seq) => apb_engine::pause::run_release_waker(root, run_id, seq),
        // Retrying notifications resumes nothing: it ends like a waker
        // with nothing to do. A follow-up read resumes nothing either: it
        // journals `follow_up_observed` and exits.
        WakerFor::Notify => apb_engine::notify::retry::run_retry_waker(root, run_id)
            .map(|_| apb_engine::pause::WakeOutcome::Superseded),
        WakerFor::FollowUp(seq) => {
            apb_engine::follow_up::waker::run_follow_up_waker(root, run_id, seq);
            Ok(apb_engine::pause::WakeOutcome::Superseded)
        }
        // The deadline waker resumes nothing: it ends the run at its
        // deadline or exits when it has nothing to watch.
        WakerFor::Deadline => {
            apb_engine::pause::waker::run_deadline_waker(root, run_id);
            Ok(apb_engine::pause::WakeOutcome::Superseded)
        }
    };
    match woke {
        Ok(apb_engine::pause::WakeOutcome::Refused(why)) => {
            eprintln!("waker of run `{run_id}`: resume refused: {why}");
            ExitCode::from(1)
        }
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("waker of run `{run_id}` failed: {e}");
            ExitCode::from(2)
        }
    }
}

/// The listing filters of `apb runs`.
#[derive(Debug, Default)]
pub(crate) struct RunsQuery {
    pub(crate) playbook: Option<String>,
    pub(crate) scope: Option<String>,
    pub(crate) fields: Vec<String>,
}

pub(crate) fn runs_cmd(
    root: &Path,
    run_id: Option<&str>,
    json: bool,
    query: RunsQuery,
) -> ExitCode {
    if let Some(run_id) = run_id {
        return run_detail_cmd(root, run_id, json);
    }
    let filter =
        match apb_mcp::tools::run::run_filter(query.playbook, query.scope, &query.fields, false) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("runs: {e}");
                return ExitCode::from(2);
            }
        };
    if json && filter.is_none() {
        // R3: a bare listing has no JSON form; a run or a filter does.
        eprintln!("error: --json needs <RUN_ID> or a filter (--playbook, --scope, --field)");
        return ExitCode::from(2);
    }
    if json {
        let answer = match &filter {
            None => apb_mcp::tools::runs_list(root),
            Some(f) => apb_mcp::tools::run::runs_list_filtered(root, f),
        };
        return match answer {
            Ok(v) => {
                crate::util::print_json(&v);
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("runs failed: {e}");
                ExitCode::from(2)
            }
        };
    }
    let listed = match &filter {
        None => list_runs(root).map(|runs| (runs, None)),
        Some(f) => apb_engine::list_runs_filtered(root, f).map(|l| {
            // `not_indexed` counts only what a field term left out; with no
            // terms the runs without search fields stay listed and are
            // counted here from their own row state.
            let not_indexed = l.not_indexed
                + l.runs
                    .iter()
                    .filter(|r| {
                        r.search.as_ref() == Some(&apb_core::run_search::SearchFields::NotIndexed)
                    })
                    .count();
            (l.runs, Some((not_indexed, l.withheld)))
        }),
    };
    match listed {
        Ok((runs, None)) if runs.is_empty() => {
            say!("no runs yet");
            ExitCode::SUCCESS
        }
        Ok((runs, counts)) => {
            print_run_rows(root, runs);
            if let Some((not_indexed, withheld)) = counts {
                if not_indexed > 0 {
                    let (n, have) = if not_indexed == 1 {
                        ("1 run", "has")
                    } else {
                        (&*format!("{not_indexed} runs"), "have")
                    };
                    say!("{n} {have} no search fields");
                }
                if withheld > 0 {
                    say!(
                        "{withheld} run{} left out: a searched value is withheld",
                        if withheld == 1 { "" } else { "s" }
                    );
                }
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("runs failed: {e}");
            ExitCode::from(2)
        }
    }
}

/// `customer=Acme, ticket=withheld`: a run's search fields, a value shown
/// only in state `value`.
fn search_text(search: &apb_core::run_search::SearchFields) -> Option<String> {
    use apb_core::run_search::{FieldState, SearchFields};
    let SearchFields::Indexed { fields } = search else {
        return None;
    };
    let parts: Vec<String> = fields
        .iter()
        .map(|f| {
            let v = match (f.state, &f.value) {
                (FieldState::Value, Some(v)) => v.clone(),
                (FieldState::TooLong, _) => "too_long".into(),
                (FieldState::Withheld, _) => "withheld".into(),
                (FieldState::Invalid, _) => "invalid".into(),
                _ => "absent".into(),
            };
            format!("{}={v}", f.name)
        })
        .collect();
    Some(parts.join(", "))
}

/// One line per run, as `apb runs` has always printed them, with the run's
/// scope and search fields appended in a filtered listing.
fn print_run_rows(root: &Path, runs: Vec<apb_engine::RunSummary>) {
    // The execution mode column (0.24.0) appears only when some run
    // has an execution block, so a table of plain `cli` runs reads
    // exactly as before.
    let modes: Vec<Option<String>> = runs
        .iter()
        .map(|r| crate::run_mode::list_mode(root, &r.run_id))
        .collect();
    let show_mode = modes.iter().any(Option::is_some);
    // Each row redacted with its own run's values (and its
    // ancestors'); the workspace's connector secrets resolved once.
    let redaction = apb_engine::run_redact::WorkspaceRedaction::new(root);
    for (r, mode) in runs.into_iter().zip(modes) {
        // A run whose redactor withholds (its config or a run of its
        // tree does not parse) still lists: the row keeps the facts apb
        // wrote itself (ids, state, markers) and names the config error;
        // only the run's own reported text stays withheld, so one
        // unreadable `run.yaml` hides no other row and no position in
        // the table. The journal-sourced detail markers (a pause, a
        // finding, search fields) are left out: their text may hold a
        // value no redactor could read.
        let redactor = redaction.run(&r.run_id);
        if redactor.withholds() {
            // The playbook, the mode column and the scope come from the
            // journal and the manifest, which a step can write: each is
            // kept only while it reads as one of apb's own tokens.
            let mut line = format!(
                "{}\t{}\t{}",
                redactor.redact_token(&r.run_id),
                redactor.redact_token(&r.playbook),
                r.status
            );
            if show_mode {
                line.push('\t');
                line.push_str(&redactor.redact_token(mode.as_deref().unwrap_or("cli")));
            }
            if r.driver_dead {
                line.push_str("\tdriver dead");
            }
            if r.external_data {
                line.push_str("\texternal data");
            }
            if r.unknown_events > 0 {
                line.push('\t');
                line.push_str(&unknown_events_note(r.unknown_events));
            }
            if let Some(scope) = &r.scope {
                line.push_str(&format!("\t{}", redactor.redact_token(scope)));
            }
            if let Some(e) = &r.config_error {
                line.push_str(&format!(
                    "\tconfig error: {}",
                    crate::util::sanitize_plain(e, QUESTION_TEXT_MAX * 2)
                ));
            }
            // Printed directly: every field is a token or withheld above,
            // the error a fixed sentence, and `say` would withhold the
            // whole line.
            println!("{line}");
            continue;
        }
        crate::util::with_run_redaction(redactor, || {
            // The status column stays exactly as it always has (a script
            // parsing it must keep working); a dead driver and events a
            // newer apb wrote are called out as appended markers rather
            // than a rewrite of that text (#85 finding 4).
            let mut line = format!("{}\t{}\t{}", r.run_id, r.playbook, r.status);
            if show_mode {
                line.push('\t');
                line.push_str(mode.as_deref().unwrap_or("cli"));
            }
            if let Some(p) = &r.pause {
                line.push('\t');
                line.push_str(&crate::pause::marker(p));
            }
            if r.driver_dead {
                line.push_str("\tdriver dead");
            }
            if let Some(rel) = &r.released {
                line.push('\t');
                line.push_str(&apb_engine::retry_wait::released_line(rel));
            }
            if let Some(n) = &r.needs_look {
                line.push_str(&format!("\tneeds a look: {}", n.line()));
            }
            if let Some(t) = &r.candidate_trial {
                line.push_str(&format!("\tcandidate {} {}", t.version, t.verdict));
            }
            if r.external_data {
                line.push_str("\texternal data");
            }
            if r.unknown_events > 0 {
                line.push('\t');
                line.push_str(&unknown_events_note(r.unknown_events));
            }
            if let Some(scope) = &r.scope {
                line.push_str(&format!("\t{scope}"));
            }
            if let Some(e) = &r.config_error {
                line.push_str(&format!(
                    "\tconfig error: {}",
                    crate::util::sanitize_plain(e, QUESTION_TEXT_MAX * 2)
                ));
            }
            if let Some(fields) = r.search.as_ref().and_then(search_text) {
                // Through the terminal sanitizer like every other reported
                // text: a value holding ESC or a newline must not reach the
                // terminal or forge extra rows.
                line.push_str(&format!(
                    "\t{}",
                    sanitize_for_terminal(&fields, QUESTION_TEXT_MAX * 2)
                ));
            }
            say!("{line}");
            print_waiting_on_question(r.progress.as_ref());
        });
    }
}

/// The note for events a newer apb wrote that this binary skipped.
fn unknown_events_note(n: usize) -> String {
    let events = if n == 1 { "event" } else { "events" };
    format!("{n} unknown {events} (newer apb?)")
}

/// `apb runs <run_id>`: one run through the same run view as `run_status`,
/// with the token usage its attempts reported when there is any. `--json`
/// prints the MCP `run_status` object itself.
fn run_detail_cmd(root: &Path, run_id: &str, json: bool) -> ExitCode {
    if !is_safe_segment(run_id) {
        eprintln!("runs: invalid run id `{run_id}`");
        return ExitCode::from(2);
    }
    let run_dir = root.join(".apb/runs").join(run_id);
    if !run_dir.is_dir() {
        eprintln!("runs: run `{run_id}` not found");
        return ExitCode::from(2);
    }
    if json {
        return match apb_mcp::tools::run::run_status_as(
            root,
            run_id,
            apb_mcp::tools::actions::ActionCaller::Person,
        ) {
            Ok(v) => {
                say!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("runs failed: {e}");
                ExitCode::from(2)
            }
        };
    }
    let redaction = apb_engine::run_redact::WorkspaceRedaction::new(root);
    crate::util::with_run_redaction(redaction.run_dir(&run_dir), || {
        run_detail_text(&redaction, root, run_id, &run_dir)
    })
}

/// The text of `apb runs <run_id>`, printed inside the run's redaction.
fn run_detail_text(
    redaction: &apb_engine::run_redact::WorkspaceRedaction,
    root: &Path,
    run_id: &str,
    run_dir: &Path,
) -> ExitCode {
    let run_dir = run_dir.to_path_buf();
    let view = match apb_engine::run_view::RunView::load(&run_dir, run_id) {
        Ok(v) => std::sync::Arc::new(v),
        Err(e) => {
            eprintln!("runs failed: {e}");
            return ExitCode::from(2);
        }
    };
    let playbook = view
        .events
        .iter()
        .find_map(|e| match &e.payload {
            apb_engine::event::EventPayload::RunStarted {
                playbook, version, ..
            } => Some(format!(
                "{} {}",
                crate::util::shown_token(playbook),
                crate::util::shown_token(version)
            )),
            _ => None,
        })
        .unwrap_or_default();
    // The header and the config error line print directly, so a run whose
    // `run.yaml` does not parse keeps its row identifiable while its
    // reported text withholds. The playbook and version come from the
    // journal, which a step can write: each goes through the run's
    // redaction field by field (`shown_token`), kept raw while withholding
    // only when it reads as one of apb's own tokens.
    println!(
        "{}\t{playbook}\t{}",
        crate::util::shown_token(run_id),
        view.run_status.as_str()
    );
    // The redactor already parsed the run's own config while it resolved
    // its secrets: its error is the one sentence, a fixed wording plus
    // the parser's line and column, never the parser's quote of the
    // value it choked on (that value may be a secret param a step wrote
    // into the file).
    if let Some(e) = redaction.run_dir(&run_dir).config_error() {
        println!(
            "  config error: {}",
            crate::util::sanitize_plain(e, QUESTION_TEXT_MAX * 2)
        );
    }
    say!(
        "  execution: {}",
        sanitize_for_terminal(
            &crate::run_mode::detail_line(&run_dir, &view.events),
            QUESTION_TEXT_MAX
        )
    );
    if apb_engine::run_view::run_unattended(&run_dir) {
        say!(
            "  unattended: every wait without an unattended outcome fails the run (hitl_required)"
        );
    }
    if apb_engine::external_data::is_flagged(&run_dir) {
        say!("  external data: the run keeps nothing for learning");
    }
    for limit in apb_engine::run_view::run_limits(&view.events) {
        say!(
            "  limit: {}",
            sanitize_for_terminal(&limit.detail, QUESTION_TEXT_MAX)
        );
    }
    if let Some(d) = apb_engine::run_view::deadline(&view.events, apb_core::clock::now_ms()) {
        say!("  deadline: {}", apb_engine::run_view::deadline_line(&d));
    }
    // The run's concurrency key, when its start took a slot.
    {
        let scope = apb_engine::run_origin::scope_of_events(&view.events);
        if let Some(v) =
            apb_engine::run_view::concurrency(root, run_id, scope, &playbook, &view.events)
        {
            say!(
                "  concurrency: {}",
                apb_engine::run_view::concurrency_line(&v)
            );
        }
    }
    if let Some(tag) = apb_engine::run_view::start_key(&view.events) {
        say!(
            "  start key: {}",
            sanitize_for_terminal(&tag, QUESTION_TEXT_MAX)
        );
    }
    // Runs started from a run step: this run's starter, and the runs its
    // steps started in this project.
    if let Some(by) = apb_engine::run_view::started_by(&run_dir) {
        let here = apb_core::projects::registered_id(root);
        say!(
            "  started by {}",
            sanitize_for_terminal(
                &apb_engine::run_view::started_by_line(&by, here.as_deref()),
                QUESTION_TEXT_MAX
            )
        );
    }
    // The start rule a run was started from (`docs/TRIGGERS.md`); absent
    // for every other start and for a run whose record lost the field.
    if let Some(by) = apb_engine::trigger::view::triggered_by(&run_dir) {
        say!(
            "  {}",
            sanitize_for_terminal(
                &apb_engine::trigger::view::triggered_by_line(&by),
                QUESTION_TEXT_MAX
            )
        );
    }
    let started = apb_engine::run_view::started_runs(root, run_id);
    if !started.runs.is_empty() || started.truncated {
        say!(
            "  started runs in this project: {}",
            sanitize_for_terminal(
                &apb_engine::run_view::started_runs_line(&started),
                QUESTION_TEXT_MAX
            )
        );
    }
    if let Some(ps) = apb_engine::run_view::previous_success(&view.events) {
        say!(
            "  previous success: {}",
            sanitize_for_terminal(
                &apb_engine::run_view::previous_success_line(&ps),
                QUESTION_TEXT_MAX
            )
        );
    }
    for u in apb_engine::run_view::untrusted_nodes(&view.events) {
        let sources = u.sources.join(", ");
        let why = match &u.accepted {
            Some(reason) => format!("accepted: {reason}"),
            None => "not accepted".to_string(),
        };
        say!(
            "  untrusted input: node `{}` renders {}; {}",
            sanitize_for_terminal(&u.node, QUESTION_TEXT_MAX),
            sanitize_for_terminal(&sources, QUESTION_TEXT_MAX),
            sanitize_for_terminal(&why, QUESTION_TEXT_MAX)
        );
    }
    if view.driver_dead() {
        say!("  driver dead");
    }
    if let Some(r) = view.released() {
        say!("  released: {}", apb_engine::retry_wait::released_line(r));
    }
    if let Some(l) = apb_engine::gate::launch::run_authorization(&run_dir) {
        let how = l
            .confirmation
            .as_deref()
            .map(|c| format!(", confirmed by {c}"))
            .unwrap_or_default();
        say!(
            "  launch: {} by {}{how}; policy {} ({})",
            l.kind,
            sanitize_for_terminal(&l.initiator, QUESTION_TEXT_MAX),
            l.policy,
            sanitize_for_terminal(&l.sources.join(", "), QUESTION_TEXT_MAX)
        );
    }
    if let Some(p) = view.pause() {
        crate::pause::print_block(p);
    }
    let waits = apb_engine::retry_wait::of_view(&view, apb_core::clock::now_ms_u64());
    for (node, status) in view.nodes() {
        match waits.iter().find(|w| w.node == node) {
            Some(w) => say!(
                "  {node}\t{status}\t{}",
                apb_engine::retry_wait::wait_line(w)
            ),
            None => say!("  {node}\t{status}"),
        }
    }
    say!("  route:");
    for line in view.graph(&run_dir).lines() {
        // Journal text in a route line (a judge's `decided_by`, an observed
        // value) is shown with its control characters and line breaks
        // made harmless; an entry line keeps its indent.
        let indent = if line.starts_with("  ") { "  " } else { "" };
        say!(
            "    {indent}{}",
            sanitize_for_terminal(&line, OUTCOME_LINE_MAX)
        );
    }
    // Each attempt's identity: the model apb requested, what a host
    // reported, the chain position and why a step was entered.
    let identities = apb_engine::execution_identity::fold::views(&run_dir, &view.events);
    for v in &identities {
        say!(
            "  model {}",
            sanitize_for_terminal(&identity_line(v), IDENTITY_LINE_MAX)
        );
    }
    if let Some(h) = apb_engine::run_stats::executors::HintFollow::of_views(&identities) {
        say!("  hints: {}", h.line());
    }
    // What each isolated attempt's isolation held and did not.
    for row in view.isolation() {
        say!(
            "  isolation {}",
            sanitize_for_terminal(&row.line(), OUTCOME_LINE_MAX)
        );
    }
    // Each read-only check and the changes that failed it.
    for row in view.read_only() {
        say!(
            "  read-only {}",
            sanitize_for_terminal(&row.line(), OUTCOME_LINE_MAX)
        );
    }
    // Issue #195: fork branch-failure policies and refused joins.
    for b in apb_engine::fork_view::entries(&view.events) {
        say!(
            "  {} {}: {}",
            b.kind,
            sanitize_for_terminal(&b.node, QUESTION_TEXT_MAX),
            sanitize_for_terminal(&b.detail, QUESTION_TEXT_MAX)
        );
    }
    if let Some(reason) = view.failure_reason() {
        say!(
            "  failure: {}",
            sanitize_for_terminal(&reason, QUESTION_TEXT_MAX)
        );
    }
    if let Some(u) = view.usage() {
        say!("  usage: {}", usage_line(&u));
    }
    if let Some(b) = view.budget(&run_dir) {
        for line in crate::budget::status_lines(&b) {
            say!("  {line}");
        }
    }
    if let Some(n) = apb_mcp::tools::notify::run_block(&run_dir, &view.events) {
        for line in crate::notify::block_lines(&n) {
            say!("  {line}");
        }
    }
    for loss in view.output_losses() {
        say!(
            "  output cut: {}",
            sanitize_for_terminal(&loss.line(), QUESTION_TEXT_MAX)
        );
    }
    if let Some(d) = view.decisions() {
        say!("  decisions: {}", d.line());
    }
    if let Some(t) = apb_engine::candidate::trial_of(&run_dir, &view.events) {
        let reason = t.reason.map(|r| format!(": {r}")).unwrap_or_default();
        say!(
            "  candidate trial: {} {}{}",
            t.version,
            t.verdict,
            sanitize_for_terminal(&reason, QUESTION_TEXT_MAX)
        );
    }
    if let Some(why) = apb_engine::candidate::skipped_of(&run_dir) {
        say!(
            "  candidate skipped: {}",
            sanitize_for_terminal(&why, QUESTION_TEXT_MAX)
        );
    }
    for line in crate::grade::run_lines(&run_dir) {
        say!("  grade {line}");
    }
    // --- 0.23.0: run outcome blocks (C1, C7) ---
    if let Some(goal) = view.goal(&run_dir) {
        say!(
            "  goal: {} ({})",
            sanitize_for_terminal(&goal.statement, QUESTION_TEXT_MAX),
            goal.line()
        );
        for c in &goal.criteria {
            let detail = c
                .detail
                .as_deref()
                .map(|d| format!(": {d}"))
                .unwrap_or_default();
            say!(
                "    [{}] {} ({}){}",
                c.status,
                sanitize_for_terminal(&c.description, QUESTION_TEXT_MAX),
                c.check,
                sanitize_for_terminal(&detail, QUESTION_TEXT_MAX)
            );
        }
    }
    for line in apb_engine::run_outcome::commit_lines(&view.commits(), run_id) {
        say!(
            "  commit {}",
            sanitize_for_terminal(&line, QUESTION_TEXT_MAX)
        );
    }
    for line in crate::results::run_lines(&run_dir, run_id) {
        say!("  {}", sanitize_for_terminal(&line, QUESTION_TEXT_MAX * 2));
    }
    // Each publish node: target, plan, consent, push and result
    // (`apb publish show` prints the full plan).
    for p in view.publish() {
        for line in apb_engine::run_outcome::publish::lines(&p) {
            say!(
                "  publish {}",
                sanitize_for_terminal(&line, QUESTION_TEXT_MAX * 2)
            );
        }
    }
    // --- end of the 0.23.0 blocks ---
    if let Some(outputs) = view.run_outputs(&run_dir) {
        for line in crate::run_outputs::lines(&outputs) {
            say!("  {line}");
        }
    }
    // The human outcome: done, verified, not verified (inbox gaps among
    // them), findings, warnings, the baseline and the agent's own summary.
    print_outcome(&view.outcome(&run_dir));
    if let Some(line) = view.driven_by() {
        say!("  {line}");
    }
    if !view.unknown.is_empty() {
        say!("  {}", unknown_events_note(view.unknown.len()));
    }
    print_waiting_on_question(view.progress.as_ref());
    if let Some(r) = view
        .progress
        .as_ref()
        .and_then(|p| p.pending_review.as_ref())
    {
        say!(
            "  waiting on human review (node `{}`)",
            sanitize_for_terminal(&r.node, QUESTION_TEXT_MAX)
        );
        print_gate_detail(r, run_id);
    }
    print_next_actions(
        &apb_engine::next_action::for_surface(
            redaction,
            &apb_engine::next_action::Observation::from_view(&run_dir, run_id, view),
        ),
        run_dir.parent().unwrap_or(&run_dir),
    );
    ExitCode::SUCCESS
}

/// The longest outcome or isolation line printed: a finding's evidence alone
/// may run to a thousand characters, and cutting it would hide what was
/// found; an isolation line must not lose a limit or a reason either.
const OUTCOME_LINE_MAX: usize = 2000;

/// The run's human outcome, its headline first, every line made safe for a
/// terminal.
fn print_outcome(outcome: &apb_engine::run_outcome::OutcomeSummary) {
    for line in outcome_text(outcome.lines()) {
        say!("{line}");
    }
}

/// The outcome's lines as printed. Only the ASCII spaces the outcome
/// indents its sections with stay outside the sanitizer: anything else at
/// the start of a line (an agent summary opening with a newline or a
/// carriage return) goes through it, so it cannot forge report lines.
fn outcome_text(lines: Vec<String>) -> Vec<String> {
    let mut lines = lines.into_iter();
    let mut out = Vec::new();
    if let Some(headline) = lines.next() {
        out.push(format!(
            "  outcome: {}",
            sanitize_for_terminal(&headline, OUTCOME_LINE_MAX)
        ));
    }
    for line in lines {
        let text = line.trim_start_matches(' ');
        let indent = &line[..line.len() - text.len()];
        out.push(format!(
            "    {indent}{}",
            sanitize_for_terminal(text, OUTCOME_LINE_MAX)
        ));
    }
    out
}

/// One line of token totals: `1200 input, 300 output, 5000 cache read, 0
/// cache write tokens over 2 attempts, cost $0.0123 billed`.
fn usage_line(u: &apb_engine::run_view::RunUsage) -> String {
    let attempts = if u.attempts == 1 {
        "attempt"
    } else {
        "attempts"
    };
    let mut line = format!(
        "{} input, {} output, {} cache read, {} cache write tokens over {} {attempts}",
        u.input_tokens, u.output_tokens, u.cache_read_tokens, u.cache_write_tokens, u.attempts
    );
    // The totals cover only the attempts that reported usage; say how many
    // of the run's attempts that is when some did not.
    if u.finished_attempts > u.attempts {
        line.push_str(&format!(" (of {} finished)", u.finished_attempts));
    }
    if u.estimated {
        line.push_str(" (partly estimated by apb)");
    }
    // The cost split by what each figure is, never one sum that mixes
    // money with a subscription equivalent nobody is billed.
    if !u.cost_by_basis.is_empty() {
        line.push_str(", cost ");
        line.push_str(&u.cost_by_basis.describe(|c| format!("${c:.4}")));
        if u.cost_attempts < u.attempts {
            line.push_str(&format!(" (reported by {} of them)", u.cost_attempts));
        }
    }
    for p in &u.priced_from {
        line.push_str(&format!(", {p}"));
    }
    line
}

/// Prints a waiting-on-question marker line (node id and question text,
/// plain text - no shell interpolation, just `println!`) when `progress`
/// carries a pending question (spec 2026-07-20-interactive-nodes, Task 9).
/// A no-op otherwise, so a run not parked on a question prints nothing extra.
fn print_waiting_on_question(progress: Option<&apb_engine::ProgressSummary>) {
    if let Some(pq) = progress.and_then(|p| p.pending_question.as_ref()) {
        say!(
            "  waiting on question (node `{}`): {}",
            pq.node,
            sanitize_for_terminal(&pq.question, QUESTION_TEXT_MAX)
        );
    }
}

/// `apb resume --retry-now [--node <id>]`: start a deferred retry now.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RetryNowArg<'a> {
    /// Only this node's waiting retry; every one when `None`.
    pub node: Option<&'a str>,
}

/// Who a retry-now of this process is journaled as (`retry_expedited.by`).
/// A person (`operator`) only at a terminal outside a run step, the way the
/// launch policy tells a person from the CLI: a run step is never a person,
/// and without a terminal a script cannot be told from one, so both are
/// recorded as `host`, the agent principal MCP records.
fn retry_now_by() -> apb_engine::scheduler::deferred::ExpediteBy {
    use apb_engine::scheduler::deferred::ExpediteBy;
    match apb_engine::gate::launch::Initiator::cli(crate::launch::at_terminal()) {
        apb_engine::gate::launch::Initiator::CliUnattested { terminal: true } => {
            ExpediteBy::Operator
        }
        _ => ExpediteBy::Host,
    }
}

/// What `apb run` and `apb resume` in the foreground print for a run whose
/// driver released it while a deferred retry waits, and the exit code they
/// return for it: 4, the code `apb wait` gives a released run. A drive that
/// returned with the run still going is always such a release; when the run
/// is no longer released by the time it is read, the line says where it
/// went instead.
fn released_exit(root: &Path, run_id: &str) -> ExitCode {
    let stopped = ExitCode::from(apb_engine::next_action::verdict::WaitExit::Stopped.code());
    let released =
        apb_engine::run_view::RunView::load(&root.join(".apb/runs").join(run_id), run_id)
            .ok()
            .and_then(|view| view.released().cloned());
    match released {
        Some(released) => println!(
            "run {run_id} released: {}; `apb resume {run_id} --retry-now` starts it now",
            apb_engine::retry_wait::released_line(&released)
        ),
        // A resume, a retry-now or a stop got to the run between its release
        // and this read: it is still going, just not here.
        None => println!(
            "run {run_id} continues outside this process; follow it with `apb wait {run_id}`"
        ),
    }
    stopped
}

/// The retry-now half of `apb resume --retry-now`: refused when nothing
/// waits to retry; on a run a live driver holds, the expedite is the whole
/// action (`Ok(Some(exit))`); otherwise the resume goes on (`Ok(None)`) and
/// expedites the retry with its `run_resumed`, once every check passed.
fn retry_now_live(
    root: &Path,
    run_id: &str,
    arg: RetryNowArg<'_>,
) -> Result<Option<ExitCode>, ExitCode> {
    let run_dir = root.join(".apb/runs").join(run_id);
    let plan = apb_engine::retry_wait::plan_retry_now(&run_dir, run_id, arg.node).map_err(|r| {
        eprintln!("resume refused ({}): {}", r.error, r.detail);
        ExitCode::from(2)
    })?;
    if !plan.live {
        return Ok(None);
    }
    // Decided under the run's event lock: a driver that let go of the run
    // meanwhile leaves the retry to the resume below.
    match apb_engine::scheduler::deferred::expedite_live(&run_dir, run_id, arg.node, retry_now_by())
    {
        Ok(Some(nodes)) => {
            println!(
                "retry of {} starts now: the run's live driver picks it up",
                nodes
                    .iter()
                    .map(|n| format!("`{n}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            Ok(Some(ExitCode::SUCCESS))
        }
        Ok(None) => Ok(None),
        Err(e) => {
            eprintln!("resume failed: cannot start the retry now: {e}");
            Err(ExitCode::from(2))
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn resume_cmd(
    root: &Path,
    run_id: &str,
    from_node: Option<&str>,
    retry_now: Option<RetryNowArg<'_>>,
    allow_environment_drift: bool,
    confirm_irreversible: Option<String>,
    budget: &crate::budget::ResumeBudgetFlags,
    launch: &crate::launch::LaunchFlags,
    external_data: Option<bool>,
    deadline: Option<&str>,
) -> ExitCode {
    let deadline_ms = match deadline.map(apb_engine::run_deadline::parse_arg) {
        None => None,
        Some(Ok(ms)) => Some(ms),
        Some(Err(e)) => {
            eprintln!("resume refused ({e})");
            return ExitCode::from(2);
        }
    };
    let budget = match budget.request() {
        Ok(b) => b,
        Err(e) => {
            eprintln!("resume failed: {e}");
            return ExitCode::from(2);
        }
    };
    // The external data flag is fixed at start: a resume may repeat it,
    // never change it.
    if let Err(refusal) =
        apb_engine::external_data::check_resume(&root.join(".apb/runs").join(run_id), external_data)
    {
        eprintln!("resume refused: {refusal}");
        return ExitCode::from(2);
    }
    if let Some(n) = from_node
        && let Err(msg) = refuse_gate_skip(root, run_id, n)
    {
        eprintln!("resume refused: {msg}");
        return ExitCode::from(3);
    }
    if let Some(arg) = retry_now {
        match retry_now_live(root, run_id, arg) {
            Ok(Some(exit)) => {
                if budget.is_some() || allow_environment_drift || confirm_irreversible.is_some() {
                    eprintln!(
                        "note: the run's live driver took the retry; the other resume flags were not applied (`apb resume {run_id}` with them once the run pauses)"
                    );
                }
                return exit;
            }
            Err(exit) => return exit,
            Ok(None) => {}
        }
    }
    // The launch policy of a run never authorized (one an older apb
    // started): the CLI's own decision table, separate from the origin and
    // trust checks `apb resume` keeps not making.
    let ctx = launch.context(apb_engine::gate::launch::LaunchKind::Resume {
        run_id: run_id.to_string(),
    });
    let grant = match crate::launch::with_prompt(&ctx, |c| {
        apb_engine::resume_launch::check_resume_launch(root, run_id, c)
    }) {
        Ok(g) => g,
        // A run that does not exist fails below with the engine's own error.
        Err(v) if v["policy"] == "not_found" => None,
        Err(refusal) => {
            eprintln!("resume {}", crate::launch::refusal_message(&refusal));
            return ExitCode::from(2);
        }
    };
    let req = apb_engine::ResumeRequest {
        from_node,
        allow_environment_drift,
        budget: budget.as_ref(),
        launch: grant.as_ref(),
        // The waiting retry is due with `run_resumed`, once every check of
        // the resume passed.
        retry_now: retry_now.map(|a| apb_engine::scheduler::RetryNow {
            node: a.node,
            by: retry_now_by(),
        }),
        deadline_ms,
        ..apb_engine::ResumeRequest::operator()
    };
    // A run whose definition renders a secret param is refused before any
    // consent is recorded or cleared (the engine's resume checks again).
    if let Err(e) = apb_engine::scheduler::resume_secret_preflight(root, run_id) {
        return resume_failed(&e);
    }
    // 0.24.0 irreversible consent: a run of an irreversible tree with no
    // valid consent recorded (one an older apb started, or a directory apb
    // did not create here) asks once; the consent goes into its manifest.
    match apb_engine::gate::resume_consent_need(root, run_id) {
        Ok(None) => {}
        Ok(Some(need)) => {
            let how = crate::consent::CliConsent::Ask {
                flag: confirm_irreversible,
            };
            let recorded = crate::consent::obtain(&need, &how).and_then(|granted| {
                apb_engine::gate::record_resume_consent(root, run_id, &need, &granted.by)
                    .map_err(|r| format!("cannot record the consent: {r}"))
            });
            if let Err(msg) = recorded {
                eprintln!("resume failed: {msg}");
                return ExitCode::from(2);
            }
        }
        // A run that does not exist fails below with the engine's own
        // error, as before; anything else (an unreadable snapshot) refuses
        // rather than resuming unchecked.
        Err(v) if v.get("policy").and_then(|p| p.as_str()) == Some("not_found") => {}
        Err(v) => {
            eprintln!("resume failed: cannot check the irreversible consent: {v}");
            return ExitCode::from(2);
        }
    }
    if let Some(note) = crate::pause::early_resume_note(root, run_id) {
        println!("{note}");
    }
    // Read BEFORE the drive: a resume of a run with a pending stop applies that
    // stop before it executes anything and returns immediately, which otherwise
    // looks like a resume that silently did nothing. Best effort - an
    // unreadable control queue must not fail the resume itself.
    let pending_stop = apb_engine::control::pending_stop_seq(&root.join(".apb/runs").join(run_id))
        .ok()
        .flatten()
        .is_some();
    // Host execution mode (0.23.0): this process cannot serve the run's host
    // tasks, so a host-mode run resumes in a detached driver and the command
    // says where its tasks wait instead of blocking on the first of them.
    let host_run = is_safe_segment(run_id)
        && apb_engine::manifest::run_execution_mode(&root.join(".apb/runs").join(run_id))
            .is_ok_and(|m| m == apb_core::execution::ExecutionMode::Host);
    if host_run {
        return match apb_engine::resume_detached_req(root, run_id, &req) {
            Ok(_) => {
                println!(
                    "resumed {run_id} in the background (host execution mode): `apb tasks {run_id}` lists what waits for a host"
                );
                ExitCode::SUCCESS
            }
            Err(e) => resume_failed(&e),
        };
    }
    match apb_engine::resume_req(root, run_id, &req) {
        Ok(res) => {
            if res.outcome == RunStatus::Running {
                return released_exit(root, &res.run_id);
            }
            println!("resume {} finished: {}", res.run_id, res.outcome.as_str());
            if pending_stop && res.outcome == RunStatus::Aborted {
                println!(
                    "this resume only applied a stop that was still pending, so nothing else ran; resume again to continue past it"
                );
            }
            match res.outcome {
                RunStatus::Succeeded => ExitCode::SUCCESS,
                _ => ExitCode::from(1),
            }
        }
        Err(e) => resume_failed(&e),
    }
}

/// Prints why a resume failed (with the budget flags for a budget pause);
/// exit 2.
fn resume_failed(e: &apb_engine::EngineError) -> ExitCode {
    match e {
        apb_engine::EngineError::Conflict(detail)
            if let Some(msg) = crate::budget::resume_refusal(detail) =>
        {
            eprintln!("{msg}");
        }
        e => eprintln!("resume failed: {e}"),
    }
    ExitCode::from(2)
}

/// `apb resume --all` (issue #200): resumes what a lost driver or a passed
/// pause `until` left waiting, one line per run it considered.
pub(crate) fn resume_all_cmd(root: &Path, launch: &crate::launch::LaunchFlags) -> ExitCode {
    use apb_engine::pause::ResumeAllAction;
    // Each run never authorized meets this CLI's decision table: a person
    // at the terminal is asked per run, a nonce flag matches at most one.
    let ask = |run_id: &str, refusal: Option<&serde_json::Value>| {
        let ctx = launch.context(apb_engine::gate::launch::LaunchKind::ResumeAll {
            run_id: run_id.to_string(),
        });
        match refusal {
            None => Some(ctx),
            Some(r) => crate::launch::prompt_retry(&ctx, r),
        }
    };
    match apb_engine::pause::resume_all_as(root, &ask) {
        Ok(entries) => {
            if entries.is_empty() {
                println!("nothing to resume");
            }
            for e in &entries {
                let what = match &e.action {
                    ResumeAllAction::Resumed { cause, pid } => {
                        format!("resumed ({}), driver pid {pid}", cause.as_str())
                    }
                    ResumeAllAction::MarkedDriverless { detail } => {
                        format!("paused (driverless): cannot resume: {detail}")
                    }
                    ResumeAllAction::Refused { detail } => {
                        format!("still paused: cannot resume: {detail}")
                    }
                    ResumeAllAction::Busy { detail } => {
                        format!("left as is, the workdir is busy: {detail}")
                    }
                    ResumeAllAction::LeftPaused => "left paused".to_string(),
                    ResumeAllAction::DeadlineStopped => {
                        "deadline_stopped: ended at its deadline".to_string()
                    }
                    ResumeAllAction::Rearmed { wake_at_ms } => format!(
                        "waits until {}, a waker is armed",
                        apb_core::clock::iso_utc(*wake_at_ms)
                    ),
                    ResumeAllAction::NotRearmed { wake_at_ms, detail } => format!(
                        "waits until {}, but nothing wakes it then: {detail}; `apb resume {}` continues it",
                        apb_core::clock::iso_utc(*wake_at_ms),
                        e.run_id
                    ),
                    ResumeAllAction::LaunchRefused { detail } => {
                        format!("left: launch policy: {detail}")
                    }
                };
                println!("{}  {what}", e.run_id);
            }
            // Routine health: a machine that was off evaluates every
            // watched playbook once it is back.
            for (r, res) in apb_engine::health::sweep(root, &apb_core::clock::now_ms_u64) {
                match res {
                    Ok(v) => {
                        for t in apb_engine::health::tripped_rules(&v) {
                            println!(
                                "health: {r}: {}",
                                crate::util::sanitize_for_terminal(&t, 300)
                            );
                        }
                    }
                    Err(e) => eprintln!("health: {r}: {e}"),
                }
            }
            // Start rules (docs/TRIGGERS.md): one pass over the project's
            // rules after the health sweep, what a machine that was off
            // owes its deliveries. A run step sweeps nothing and reads
            // nothing: no journal line, no position moves, no start.
            if apb_core::step_env::StepCaller::from_env()
                .describe()
                .is_some()
            {
                println!("rule sweep skipped: apb resume --all runs inside a run step");
            } else if apb_core::projects::registered_id(root).is_some() {
                for (rule, res) in apb_mcp::tools::trigger::sweep_root(root) {
                    match res {
                        Ok(sweep) => {
                            for run_id in &sweep.started {
                                println!("trigger: {rule}: started run {run_id}");
                            }
                        }
                        Err(e) => eprintln!("trigger: {rule}: {e}"),
                    }
                }
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("resume --all failed: {e}");
            ExitCode::from(2)
        }
    }
}

/// `apb wait`: blocks on the run with no model in the loop and reports why it
/// returned. The exit code carries the verdict so a shell caller needs no
/// parsing: 0 succeeded, 1 failed/aborted, 3 needs input, 4 stopped, 5 timeout.
pub(crate) fn wait_cmd(
    root: &Path,
    run_id: &str,
    timeout_secs: Option<u64>,
    follow_auto: bool,
) -> ExitCode {
    use apb_engine::run_wait::wait_run;
    // No limit by default: an agent runs this as one background command and is
    // notified when it exits. A century is "no limit" without overflow.
    let timeout = Duration::from_secs(timeout_secs.unwrap_or(100 * 365 * 24 * 3600));
    if follow_auto {
        return follow_auto_cmd(root, run_id, timeout);
    }
    let res = match wait_run(root, run_id, timeout) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("wait failed: {e}");
            return ExitCode::from(apb_engine::next_action::verdict::WaitExit::Error.code());
        }
    };
    let run_dir = root.join(".apb/runs").join(run_id);
    let redaction = apb_engine::run_redact::WorkspaceRedaction::new(root);
    let actions = apb_engine::next_action::for_surface(
        &redaction,
        &apb_engine::next_action::Observation::from_view(&run_dir, run_id, res.view.clone()),
    );
    crate::util::with_run_redaction(redaction.run_dir(&run_dir), || {
        let exit = wait_report(root, run_id, &res, &actions);
        print_next_actions(&actions, &root.join(".apb/runs"));
        if res.reason == apb_engine::run_wait::WaitReason::Finished {
            print_repair_duty(res.status);
        }
        exit
    })
}

/// The driver's duty to repair a run that ended failed, after its next
/// actions; nothing for any other end.
fn print_repair_duty(status: apb_engine::state::RunStatus) {
    if status == apb_engine::state::RunStatus::Failed {
        say!("  {}", apb_engine::host_task::DRIVER_REPAIR_CONTRACT);
    }
}

/// `apb wait --follow-auto`: waits through what the run and its live
/// children do by themselves and returns on the aggregated verdict (see
/// [`apb_engine::run_wait::FollowAutoWaiter`]).
fn follow_auto_cmd(root: &Path, run_id: &str, timeout: Duration) -> ExitCode {
    use apb_engine::next_action::verdict::WaitExit;
    let res = match apb_engine::run_wait::FollowAutoWaiter::new(root, run_id)
        .and_then(|mut w| w.wait(timeout))
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("wait failed: {e}");
            return ExitCode::from(WaitExit::Error.code());
        }
    };
    let run_dir = root.join(".apb/runs").join(run_id);
    let redaction = apb_engine::run_redact::WorkspaceRedaction::new(root);
    let actions = apb_engine::next_action::for_surface(&redaction, &res.observation);
    crate::util::with_run_redaction(redaction.run_dir(&run_dir), || {
        let status = actions.status.as_str();
        match res.exit {
            WaitExit::Succeeded | WaitExit::Failed => say!("run {run_id} finished: {status}"),
            WaitExit::NeedsInput => say!(
                "run {run_id} needs input ({status}): {}",
                crate::actions::primary_hint(&actions)
                    .unwrap_or_else(|| "see the next actions".into())
            ),
            WaitExit::Stopped => say!("run {run_id} stopped ({status})"),
            WaitExit::Timeout => say!("run {run_id} still {status} after the timeout"),
            WaitExit::Error => {}
        }
        print_next_actions(&actions, &root.join(".apb/runs"));
        if res.exit == WaitExit::Failed {
            print_repair_duty(actions.status);
        }
        ExitCode::from(res.exit.code())
    })
}

/// The next actions of a run, one block, inside its redaction, each
/// marked with what this CLI may not take (a person-only gate without a
/// terminal, a gate of the run step's own run); `runs` holds the runs.
fn print_next_actions(actions: &apb_engine::next_action::RunActions, runs: &Path) {
    let mut actions = actions.clone();
    apb_engine::next_action::mark_for_caller(
        &mut actions,
        runs,
        apb_mcp::tools::actions::ActionCaller::Person.channel(),
        &crate::util::StepCaller::from_env(),
    );
    for line in crate::actions::lines(&actions) {
        say!("  {line}");
    }
}

/// What `apb wait` prints for the wait's result, and its exit code.
fn wait_report(
    root: &Path,
    run_id: &str,
    res: &apb_engine::run_wait::RunWaitResult,
    actions: &apb_engine::next_action::RunActions,
) -> ExitCode {
    use apb_engine::run_wait::{NeedsInput, WaitReason};
    let status = res.status.as_str();
    let exit = ExitCode::from(res.reason.exit(res.status).code());
    let decisions = res.view.decisions();
    let print_decisions = || {
        if let Some(d) = &decisions {
            say!("  decisions: {}", d.line());
        }
    };
    match res.reason {
        WaitReason::Finished => {
            say!("run {run_id} finished: {status}");
            print_decisions();
            exit
        }
        WaitReason::NeedsInput => {
            // The gate's own command line from its next action (its node,
            // its request), else the generic form.
            use apb_engine::next_action::ActionCode;
            let line = |codes: &[ActionCode], generic: String| {
                crate::actions::command_of(actions, run_id, codes).unwrap_or(generic)
            };
            let how = match res.needs {
                Some(NeedsInput::Question) => format!(
                    "a question is pending: `{}`",
                    line(
                        &[ActionCode::AnswerQuestion],
                        format!("apb answer {run_id} <text>")
                    )
                ),
                Some(NeedsInput::Review) => format!(
                    "a human review is pending: `{}`",
                    line(
                        &[ActionCode::DecideReview, ActionCode::DecidePublish],
                        format!("apb review {run_id} <node> --decision <option>")
                    )
                ),
                Some(NeedsInput::HostTask) => format!(
                    "host tasks wait for a host to execute them: `apb tasks {run_id}` lists them, `{}` answers one",
                    line(
                        &[ActionCode::SubmitHostTask],
                        format!(
                            "apb tasks submit {run_id} <task> --status succeeded --output-file <reply>"
                        )
                    )
                ),
                Some(NeedsInput::Supervisor) | None => {
                    "a supervisor decision is pending".to_string()
                }
            };
            say!("run {run_id} needs input ({status}): {how}; then `apb wait {run_id}` again");
            // A gate's scope, withheld options, shown outputs and fields.
            if matches!(res.needs, Some(NeedsInput::Review))
                && let Some(r) = res
                    .view
                    .progress
                    .as_ref()
                    .and_then(|p| p.pending_review.as_ref())
            {
                print_gate_detail(r, run_id);
            }
            print_decisions();
            exit
        }
        WaitReason::Stopped if res.pause().is_some() => {
            let p = res.pause().expect("guarded");
            let how = match res.view.budget(&root.join(".apb/runs").join(run_id)) {
                Some(b) if b.paused.is_some() => {
                    for line in crate::budget::status_lines(&b) {
                        say!("{line}");
                    }
                    crate::budget::resume_hint(run_id, &b)
                }
                _ => format!("`apb resume {run_id}` continues it"),
            };
            say!(
                "run {run_id} stopped ({status}): {}; {how}",
                crate::pause::marker(p)
            );
            print_open_gates(&res.view, run_id);
            print_decisions();
            exit
        }
        WaitReason::Stopped if res.view.released().is_some() => {
            let r = res.view.released().expect("guarded");
            say!(
                "run {run_id} stopped ({status}): released, {}; `apb resume {run_id} --retry-now` starts it now",
                apb_engine::retry_wait::released_line(r)
            );
            print_decisions();
            exit
        }
        WaitReason::Stopped => {
            if res.driver_alive == Some(false) {
                say!(
                    "run {run_id} stopped ({status}): its driver is dead; `apb resume {run_id}` continues it"
                );
            } else {
                say!("run {run_id} stopped ({status}): `apb resume {run_id}` continues it");
            }
            print_decisions();
            exit
        }
        WaitReason::Timeout => {
            say!("run {run_id} still {status} after the timeout");
            print_decisions();
            exit
        }
    }
}

/// What a pending gate shows beside its options (people-in-the-loop D2/D3),
/// one line each under its gate line: the scope, the withheld options
/// with the reason, the rendered `show` entries and the typed fields with
/// their defaults. Every value comes from the run's journal (rendered run
/// output, the definition), so each goes through the terminal sanitizer
/// with a cap.
pub(crate) fn gate_detail_lines(
    r: &apb_engine::progress::PendingReview,
    run_id: &str,
) -> Vec<String> {
    let clean = |s: &str| sanitize_for_terminal(s, QUESTION_TEXT_MAX);
    let mut out = Vec::new();
    if let Some(line) = &r.scope_line {
        out.push(format!("    scope: {}", clean(line)));
    }
    if !r.withheld.is_empty() {
        out.push(format!(
            "    withheld: {} ({})",
            clean(&r.withheld.join(", ")),
            clean(r.withheld_reason.as_deref().unwrap_or_default())
        ));
    }
    for s in &r.show {
        let untrusted = if s.untrusted { " (untrusted)" } else { "" };
        out.push(format!(
            "    {}: {}{untrusted}",
            clean(&s.label),
            clean(&s.text)
        ));
    }
    for f in &r.fields {
        let required = if f.required.is_empty() {
            String::new()
        } else {
            format!(", required for {}", clean(&f.required.join(", ")))
        };
        let default = match &f.default {
            Some(v) if !v.is_null() => clean(&v.to_string()),
            _ => "none".to_string(),
        };
        let untrusted = if f.untrusted { " (untrusted)" } else { "" };
        out.push(format!(
            "    field {} ({}{required}): default {default}{untrusted}",
            clean(&f.name),
            kind_word(f.kind)
        ));
    }
    if !r.fields.is_empty() {
        // The one rendering of the decide command: a form gate's names
        // its open request, so the line a person copies is accepted.
        out.push(format!(
            "    decide with: {} --field <name>=<value>",
            apb_engine::people::instruction::review_command(
                Some(run_id),
                &clean(&r.node),
                r.binding.as_ref().map(|b| b.nonce.as_str()),
                r.request,
            )
        ));
    }
    out
}

fn print_gate_detail(r: &apb_engine::progress::PendingReview, run_id: &str) {
    for line in gate_detail_lines(r, run_id) {
        say!("{line}");
    }
}

/// The word a field's type prints as in the pending gate lines.
fn kind_word(kind: apb_core::review_form::FieldKind) -> &'static str {
    match kind {
        apb_core::review_form::FieldKind::Text => "text",
        apb_core::review_form::FieldKind::Number => "number",
        apb_core::review_form::FieldKind::Bool => "bool",
        apb_core::review_form::FieldKind::Enum => "enum",
    }
}

/// The gates a paused run still has open, one line each: they stay open
/// across the pause and are answered the usual way (issue #200).
fn print_open_gates(view: &apb_engine::run_view::RunView, run_id: &str) {
    let Some(p) = view.progress.as_ref() else {
        return;
    };
    if let Some(q) = &p.pending_question {
        say!(
            "  open: question (node `{}`): {}",
            q.node,
            sanitize_for_terminal(&q.question, QUESTION_TEXT_MAX)
        );
    }
    if let Some(r) = &p.pending_review {
        say!(
            "  open: human review (node `{}`): {}",
            r.node,
            r.how_to_decide
        );
        print_gate_detail(r, run_id);
    }
    for t in &p.pending_tasks {
        say!(
            "  open: host task `{}` (node `{}`): `apb tasks {}` lists it",
            t.task_id,
            t.node,
            t.run_id
        );
    }
}

/// Stops a run: `apb stop <run_id>`.
///
/// Posts the abort, which the driving process picks up within a fraction of a
/// second and uses to kill whatever agent the run has in flight. When no
/// process is driving the run any more - a driver that crashed, taking the run
/// down with it and leaving it reading `running` forever - the stop finalizes
/// the run itself. `stop_run` validates `run_id` and existence.
pub(crate) fn stop_cmd(root: &Path, run_id: &str) -> ExitCode {
    match stop_run(root, run_id) {
        Ok(StopOutcome::SignaledLiveDriver) => {
            println!("stopping {run_id}: abort sent to the running driver");
            ExitCode::SUCCESS
        }
        Ok(StopOutcome::FinalizedDeadRun) => {
            println!("stopped {run_id}: no driver was running, the run is now aborted");
            ExitCode::SUCCESS
        }
        Ok(StopOutcome::AlreadyTerminal) => {
            // Deliberately not "nothing to stop": this outcome also covers a
            // run that finished while the stop was in flight, in which case an
            // abort has already been posted. What is true in both cases is
            // that the run had reached a terminal state on its own.
            println!("{run_id} had already finished, so no run was stopped");
            ExitCode::SUCCESS
        }
        // A person's stop has no condition: never not due.
        Ok(StopOutcome::NotDue) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("stop failed: {e}");
            ExitCode::from(2)
        }
    }
}

/// Posts a supervisor note (`Control::ContextAppend`) to a run's control
/// channel: `runs/<id>/control.jsonl`. Applied at the nearest drive-loop
/// iteration boundary (top-of-loop scan, or immediately if the run is
/// currently waiting in `await_control`) - the note lands in context.md and
/// every subsequent `{{run.context}}` render, same as the MCP
/// `supervisor_context_append` tool. `post_supervisor_command` validates
/// `run_id` and existence itself; no separate check needed here.
pub(crate) fn note_cmd(root: &Path, run_id: &str, text: &str) -> ExitCode {
    match post_supervisor_command(
        root,
        run_id,
        Control::ContextAppend {
            note: text.to_string(),
        },
    ) {
        Ok(seq) => {
            println!("note posted for {run_id} (seq {seq})");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("note failed: {e}");
            ExitCode::from(2)
        }
    }
}

/// Posts a gate decision through the one review channel (the engine's
/// `review::post`): the node check, the publish nonce check, the
/// one-decision rule and the refusal of a `publish` inside a run step all
/// live in `apb_engine::review`. `nonce` answers a publish gate only.
/// `field` carries the values the decision is posted with, one `NAME=VALUE`
/// per flag.
#[allow(clippy::too_many_arguments)]
pub(crate) fn review_cmd(
    root: &Path,
    run_id: &str,
    node_id: &str,
    decision: &str,
    note: &str,
    nonce: Option<&str>,
    request: Option<crate::actions::RequestArg>,
    field: Vec<String>,
) -> ExitCode {
    use apb_engine::next_action::RequestKind;
    // The values a decision carries (people-in-the-loop D3): each flag is
    // `NAME=VALUE`, split at the first `=`; the value is read as the
    // field's type when the decision is posted.
    let mut fields = std::collections::BTreeMap::new();
    for f in &field {
        let Some((name, value)) = f.split_once('=') else {
            eprintln!("review failed: --field needs NAME=VALUE; one --field has no `=`");
            return ExitCode::from(2);
        };
        fields.insert(
            name.to_string(),
            serde_json::Value::String(value.to_string()),
        );
    }
    let request = match request
        .map(|r| r.seq_for(&[RequestKind::Review, RequestKind::Publish]))
        .transpose()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("review failed: {e}");
            return ExitCode::from(2);
        }
    };
    // The run id is one path segment of an existing run, as before
    // decisions carried values: never a path into another tree.
    let run_dir = root.join(".apb/runs").join(run_id);
    if !is_safe_segment(run_id) || !run_dir.is_dir() {
        eprintln!(
            "review failed: run `{}` not found",
            sanitize_for_terminal(run_id, QUESTION_TEXT_MAX)
        );
        return ExitCode::from(2);
    }
    if let Some(refusal) = [decision, note]
        .into_iter()
        .find_map(|v| unfilled_refusal(&run_dir, run_id, v))
    {
        eprintln!("review failed: {refusal}");
        return ExitCode::from(2);
    }
    let channel = match decision_channel(&run_dir, run_id, node_id, decision) {
        Ok(c) => c,
        Err(why) => {
            eprintln!("review failed: {why}");
            return ExitCode::from(2);
        }
    };
    match apb_engine::review::post(
        &run_dir,
        apb_engine::review::DecisionPost {
            cmd: apb_engine::ReviewCommand {
                node: node_id.to_string(),
                decision: decision.to_string(),
                note: note.to_string(),
            },
            nonce: nonce.map(str::to_string),
            request,
            channel,
            fields,
            passkey: None,
        },
    ) {
        Ok(seq) => {
            println!("review posted for {run_id}/{node_id}: {decision} (seq {seq})");
            ExitCode::SUCCESS
        }
        // A refused decision names its refusal code, like every facade
        // renders `ChannelRefused` (`run_step_own_run`, `no_terminal`,
        // `passkey_required`): the word is what a reader matches on.
        Err(apb_engine::error::EngineError::ChannelRefused { refusal, message }) => {
            eprintln!(
                "review failed: refused ({}): {}",
                refusal.as_str(),
                sanitize_for_terminal(&message, QUESTION_TEXT_MAX * 3)
            );
            ExitCode::from(2)
        }
        Err(e) => {
            eprintln!(
                "review failed: {}",
                sanitize_for_terminal(&e.to_string(), QUESTION_TEXT_MAX * 3)
            );
            ExitCode::from(2)
        }
    }
}

/// Refuses `apb resume --from-node` past a person-only or approving gate
/// no decision passed ([`apb_engine::approval::resume_skips_gate`]) unless
/// a person at a terminal, outside a run step, typed the node to confirm.
/// `Ok` when nothing is skipped or the person confirmed.
fn refuse_gate_skip(root: &Path, run_id: &str, from_node: &str) -> Result<(), String> {
    use apb_engine::decision_channel::DecisionChannel;
    let run_dir = root.join(".apb/runs").join(run_id);
    // A run that does not exist fails later with the engine's own error.
    if !is_safe_segment(run_id) || !run_dir.is_dir() {
        return Ok(());
    }
    let Some(line) =
        apb_engine::approval::resume_skips_gate(&run_dir, from_node).map_err(|e| e.to_string())?
    else {
        return Ok(());
    };
    let channel = if crate::util::StepCaller::from_env().describe().is_some() {
        DecisionChannel::RunStep
    } else {
        let question = format!(
            "Resume run `{}` from `{}` past that gate? Type the node to confirm:",
            sanitize_for_terminal(run_id, QUESTION_TEXT_MAX),
            sanitize_for_terminal(from_node, QUESTION_TEXT_MAX)
        );
        match crate::consent::ask_typed(
            &[sanitize_for_terminal(&line, 4 * QUESTION_TEXT_MAX)],
            &question,
        ) {
            None => DecisionChannel::CliUnattended,
            Some(typed) if typed == from_node => DecisionChannel::Terminal,
            Some(_) => {
                return Err(format!(
                    "not confirmed: the node typed is not `{}`; nothing was resumed",
                    sanitize_for_terminal(from_node, QUESTION_TEXT_MAX)
                ));
            }
        }
    };
    apb_engine::approval::refuse_resume_skip(&run_dir, from_node, channel)
        .map_err(|e| e.to_string())
}

/// The channel `apb review` decides through: a run step's inside one (a
/// terminal never helps there); for a gate only a person decides, the
/// terminal once the person typed the option to the question asked on it;
/// otherwise the CLI without a terminal, which the engine refuses for such
/// a gate with the way a person decides. `Err` when the person at the
/// terminal typed something else: nothing is decided.
fn decision_channel(
    run_dir: &Path,
    run_id: &str,
    node: &str,
    decision: &str,
) -> Result<apb_engine::decision_channel::DecisionChannel, String> {
    use apb_engine::decision_channel::DecisionChannel;
    if crate::util::StepCaller::from_env().describe().is_some() {
        return Ok(DecisionChannel::RunStep);
    }
    let person_only = is_safe_segment(run_id)
        && apb_engine::progress::load_run_playbook(run_dir)
            .and_then(|p| p.node(node).map(|n| n.person_only))
            .unwrap_or(false);
    if !person_only {
        return Ok(DecisionChannel::CliUnattended);
    }
    let question = format!(
        "Decide `{}` for gate `{}` of run `{}`? Type the option to confirm:",
        sanitize_for_terminal(decision, QUESTION_TEXT_MAX),
        sanitize_for_terminal(node, QUESTION_TEXT_MAX),
        sanitize_for_terminal(run_id, QUESTION_TEXT_MAX)
    );
    let lines = [format!(
        "gate `{}` is person_only: only a person decides it.",
        sanitize_for_terminal(node, QUESTION_TEXT_MAX)
    )];
    match crate::consent::ask_typed(&lines, &question) {
        None => Ok(DecisionChannel::CliUnattended),
        Some(typed) if typed == decision => Ok(DecisionChannel::Terminal),
        Some(_) => Err(format!(
            "not confirmed: the option typed is not `{}`; nothing was decided",
            sanitize_for_terminal(decision, QUESTION_TEXT_MAX)
        )),
    }
}

/// Answers an interactive `agent_task` node's pending question (spec
/// 2026-07-20-interactive-nodes, Task 9): appends to the run's
/// `answers.jsonl` channel via `apb_engine::post_answer`, always as
/// `answered_by: "human"` - this is the plain/operator path, the same one
/// the MCP `run_answer` tool's `run_id` branch takes (`token` is the
/// separate supervisor-session path, not exposed here). `node` omitted
/// resolves to the single pending question; an ambiguous or absent pending
/// question is `post_answer`'s own error, which already names what is wrong
/// (which nodes are pending, or that none are) - this only adds the run id,
/// so the error is actionable without an operator having to guess which run
/// it came from.
///
/// The existence check (mirroring `review_cmd`, not `note_cmd`) is needed
/// here because `post_answer` itself does not validate `run_id` or the run
/// directory's existence - unlike `post_supervisor_command`, which `note_cmd`
/// leans on for that. Without it an unknown or path-traversing run id would
/// fall through to `post_answer`'s "no pending question" error instead of a
/// clear "not found".
/// Why `value` is refused: it is exactly a placeholder of a command line
/// printed for the run's next actions (pasted before it was filled in).
/// `None` for any other value, or when the run cannot be read.
fn unfilled_refusal(run_dir: &Path, run_id: &str, value: &str) -> Option<String> {
    let obs = apb_engine::next_action::Observation::load(run_dir, run_id).ok()?;
    let actions = apb_engine::next_action::next_actions(&obs).actions;
    apb_engine::next_action::command::is_unfilled(&actions, value).then(|| {
        format!(
            "`{}` is a placeholder of the printed command; replace it with your value",
            sanitize_for_terminal(value, QUESTION_TEXT_MAX)
        )
    })
}

pub(crate) fn answer_cmd(
    root: &Path,
    run_id: &str,
    node: Option<&str>,
    text: &str,
    request: Option<crate::actions::RequestArg>,
) -> ExitCode {
    use apb_engine::next_action::RequestKind;
    let request = match request
        .map(|r| r.seq_for(&[RequestKind::Question]))
        .transpose()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("answer failed: {e}");
            return ExitCode::from(2);
        }
    };
    if !is_safe_segment(run_id) {
        eprintln!("answer failed: run `{run_id}` not found");
        return ExitCode::from(2);
    }
    let run_dir = root.join(".apb/runs").join(run_id);
    if !run_dir.is_dir() {
        eprintln!("answer failed: run `{run_id}` not found");
        return ExitCode::from(2);
    }
    if let Some(refusal) = unfilled_refusal(&run_dir, run_id, text) {
        eprintln!("answer failed: {refusal}");
        return ExitCode::from(2);
    }
    match apb_engine::question::post_answer_to(&run_dir, node, text, "human", request) {
        Ok(seq) => {
            println!("answer posted for {run_id} (seq {seq})");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("answer failed for {run_id}: {e}");
            ExitCode::from(2)
        }
    }
}

/// The longest attempt identity line `apb runs <id>` prints: room for a
/// node id, a host's model names, the hint and the step with its reason,
/// so the reason at the end is never cut at the width of a question.
const IDENTITY_LINE_MAX: usize = 480;

/// One attempt of `apb runs <id>`: `node attempt N (cli): M requested by
/// apb, step 1 fallback 1 of 1, entered from step 0: check_rejected`, or
/// for a host attempt what the host reported and what it did with the hint.
/// A hint is never shown as the model that ran.
fn identity_line(v: &apb_engine::execution_identity::fold::ExecutionIdentityView) -> String {
    use apb_engine::execution_identity::fold::ReportedModel;
    use apb_engine::run_stats::executors::HintFollow;
    let mut line = match &v.item {
        Some(item) => format!("{} item {item} attempt {}", v.node, v.attempt),
        None => format!("{} attempt {}", v.node, v.attempt),
    };
    line.push_str(&format!(" ({}): ", v.executed_by));
    if v.executed_by == apb_engine::execution_identity::EXECUTED_BY_HOST {
        line.push_str(&match &v.reported {
            ReportedModel::One { model } => format!("{model} reported by the host"),
            ReportedModel::Mixed { models } => {
                format!("mixed, {} reported by the host", models.join(", "))
            }
            ReportedModel::Partial {
                known,
                unknown_tasks,
            } => format!(
                "partial, {} reported by the host, {unknown_tasks} task{} not reported",
                known.join(", "),
                if *unknown_tasks == 1 { "" } else { "s" }
            ),
            ReportedModel::None => "model not reported".to_string(),
        });
        if let (Some(hint), Some(o)) = (&v.requested_model, HintFollow::of_view(v)) {
            line.push_str(&format!(", hint {hint} {}", o.as_str()));
        }
    } else {
        match &v.requested_model {
            Some(m) => line.push_str(&format!("{m} requested by apb")),
            None => line.push_str("no model requested"),
        }
    }
    if v.mismatch {
        line.push_str(&format!(
            ", profile names {}: mismatch",
            v.expected.as_deref().unwrap_or("?")
        ));
    }
    match &v.step {
        Some(s) => {
            line.push_str(&format!(", step {} {}", s.step, s.source.words()));
            if let Some(e) = &s.entered {
                line.push_str(&format!(
                    ", entered from step {}: {}",
                    e.from_step, e.reason
                ));
            }
        }
        None => line.push_str(", position not recorded"),
    }
    if let Some(c) = &v.cloud {
        line.push_str(&format!(", {} on {}", c.privacy_class.as_str(), c.provider));
    }
    if v.privacy_class_left {
        line.push_str(", privacy_class_left: another class than the profile's executor");
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_outcome_line_cannot_forge_report_lines() {
        let printed = outcome_text(vec![
            "Run succeeded".into(),
            "Agent's own summary, not checked:".into(),
            "  \n\r  outcome: Run succeeded\u{202E}".into(),
        ]);
        assert_eq!(printed.len(), 3);
        assert!(
            printed
                .iter()
                .all(|l| !l.contains(['\n', '\r', '\u{202E}']))
        );
        assert_eq!(printed[2], "      outcome: Run succeeded");
    }

    /// A field whose default renders untrusted text says so, as a shown
    /// entry does; a trusted one carries no marker.
    #[test]
    fn an_untrusted_field_default_is_marked() {
        let field = |name: &str, untrusted: bool| apb_engine::review::form::FieldView {
            name: name.into(),
            kind: apb_core::review_form::FieldKind::Text,
            required: Vec::new(),
            default: Some(serde_json::json!("fetched")),
            default_problem: None,
            options: Vec::new(),
            max_len: None,
            untrusted,
        };
        let r = apb_engine::progress::PendingReview {
            node: "gate".into(),
            title: None,
            instruction: String::new(),
            options: vec!["approve".into()],
            how_to_decide: String::new(),
            prompt: None,
            recommendation: None,
            publish: None,
            binding: None,
            person_only: false,
            scope: None,
            scope_line: None,
            withheld: Vec::new(),
            withheld_reason: None,
            requested_at: None,
            request: None,
            pilot: None,
            show: Vec::new(),
            fields: vec![field("note", true), field("plain", false)],
        };
        let lines = gate_detail_lines(&r, "run-1");
        assert!(
            lines.contains(&"    field note (text): default \"fetched\" (untrusted)".to_string()),
            "{lines:?}"
        );
        assert!(
            lines.contains(&"    field plain (text): default \"fetched\"".to_string()),
            "{lines:?}"
        );
    }
}
