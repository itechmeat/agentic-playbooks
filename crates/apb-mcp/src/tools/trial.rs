//! The adoption path: a trial run in a throwaway git worktree, the run
//! preparation report, and the approval that promotes a trialled draft.

use std::collections::BTreeMap;
use std::path::Path;

use super::ToolError;
use apb_core::registry::Registry;
use apb_engine::RunOptions;
use apb_engine::progress::build_duration_table_from;
use apb_engine::run_view::read_events;
use apb_engine::state::{RunState, RunStatus};
use serde_json::{Value, json};

/// The hardened, pinned git ([`apb_core::git::Repo`]); `None` outside a
/// working tree apb runs git in.
fn git(root: &Path, args: &[&str]) -> Option<std::process::Output> {
    apb_core::git::command(root)?.args(args).output().ok()
}

/// The hardened diff (no external diff, no textconv, no submodule) of `dir`.
fn git_diff(dir: &Path, args: &[&str]) -> Option<std::process::Output> {
    apb_core::git::Repo::locate(dir)
        .ok()?
        .diff(dir)
        .args(args)
        .output()
        .ok()
}

/// The hardened status (no submodule) of `dir`.
fn git_status(dir: &Path, args: &[&str]) -> Option<std::process::Output> {
    apb_core::git::Repo::locate(dir)
        .ok()?
        .status(dir)
        .args(args)
        .output()
        .ok()
}

fn is_git_repo(root: &Path) -> bool {
    git(root, &["rev-parse", "--is-inside-work-tree"])
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Truncates a string to <= `max` bytes, backing off to the nearest UTF-8 character
/// boundary (String::truncate panics on a non-boundary; a git diff can contain
/// multi-byte characters).
fn truncate_on_char_boundary(s: &mut String, max: usize) {
    if s.len() > max {
        let mut end = max;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
}

/// Waits for a terminal run event (succeeded/failed/aborted) up to the deadline.
fn poll_terminal(run_dir: &Path) -> String {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        if let Ok(events) = read_events(run_dir) {
            let state = RunState::fold(&events);
            if matches!(
                state.run_status,
                RunStatus::Succeeded | RunStatus::Failed | RunStatus::Aborted
            ) {
                return state.run_status.as_str().to_string();
            }
        }
        if std::time::Instant::now() >= deadline {
            return "timeout".to_string();
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// A trial run of a draft playbook driven by the effects matrix (spec 8.3): filesystem-writing
/// ones run in a git worktree with the diff shown; irreversible ones are forbidden; network-only
/// ones with no writes run unisolated, with a flag.
pub fn playbook_trial(
    root: &Path,
    id: &str,
    version: Option<&str>,
    params: BTreeMap<String, String>,
    instruction: Option<String>,
    scope: &str,
    launch: &apb_engine::gate::launch::LaunchContext,
) -> Result<Value, ToolError> {
    use apb_core::schema::Effect;

    // Take the definition from the chosen scope; a global draft must also be runnable
    // (spec 8.3). Execution happens in the current project regardless.
    let (scope, definition_parent) = super::scope_parent(root, scope)?;
    let origin_label = scope.as_str();
    let reg = Registry::open_dir(&definition_parent).map_err(ToolError::from)?;
    let loaded = reg.load(id, version)?;
    let effects = apb_core::effects::effective(&loaded.playbook);
    let digest = loaded.trust_digest()?;
    let playbook_dir = definition_parent.join("playbooks").join(id);
    if let Err(refusal) =
        apb_engine::gate::check_import_approval(&playbook_dir, id, &loaded.version, &digest)
    {
        return Ok(json!({ "policy_refusal": refusal }));
    }

    // 0.24.0: the whole tree counts, as for the consent gate: a playbook
    // whose sub-playbook (or a granted connector function) is irreversible is
    // refused here with the same answer, not later by the engine.
    let origin = if origin_label == "global" {
        apb_core::scope::Origin::Global
    } else {
        apb_core::scope::Origin::Project { workspace_id: None }
    };
    let sources = apb_engine::gate::consent_sources(root, &loaded.playbook, &origin, None);
    if effects.contains(&Effect::Irreversible) || !sources.is_empty() {
        return Ok(json!({
            "rejected": "trial_forbidden_irreversible",
            "id": id,
            "sources": sources,
        }));
    }

    // The launch policy, decided on the tree the trial resolves; the
    // verified child pins and root profile bundles go to the engine, so a
    // child whose `current` moves, or a profile edited, after this check is
    // not what runs.
    let checked = match apb_engine::gate::check_trial_launch(
        root,
        &loaded,
        &origin,
        version.is_some(),
        launch,
    ) {
        Ok(v) => v,
        Err(refusal) => {
            let of = apb_engine::next_action::start::StartOf {
                playbook: id,
                version,
            };
            return Ok(super::actions::policy_refusal(of, refusal));
        }
    };

    let opts = RunOptions {
        instruction,
        params,
        expected_children: Some(checked.children),
        expected_profile_bundles: Some(checked.profile_bundles),
        launch: Some(checked.grant),
        external_data: launch.external_data,
        ..Default::default()
    };
    let resolved_version = loaded.version.clone();

    // ResolvedPlaybook: the definition comes from the chosen scope, execution happens in
    // the given execution_root (worktree or the current project).
    let resolved = |exec_root: std::path::PathBuf| apb_core::store::ResolvedPlaybook {
        definition_parent: definition_parent.clone(),
        execution_root: exec_root,
        id: id.to_string(),
        version: resolved_version.clone(),
        digest: digest.clone(),
        origin_label,
    };

    if effects.contains(&Effect::FsWrite) {
        if !is_git_repo(root) {
            return Ok(json!({ "rejected": "trial_needs_git_worktree", "id": id }));
        }
        let scratch =
            std::env::temp_dir().join(format!("apb-trial-{}-{}", id, apb_core::clock::now_ms()));
        let scratch_str = scratch.to_string_lossy().into_owned();
        let add = git(root, &["worktree", "add", "--detach", &scratch_str, "HEAD"]);
        if add.as_ref().map(|o| !o.status.success()).unwrap_or(true) {
            return Err(ToolError::Engine("git worktree add failed".into()));
        }

        // Run in the worktree. We remove the worktree ONLY when the run is definitely
        // terminal (or the spawn failed outright): on timeout the run is still alive in the
        // background thread, and `worktree remove --force` would yank the directory
        // out from under it - so in that case we keep the worktree and report the path.
        match apb_engine::run_background_resolved(&resolved(scratch.clone()), opts) {
            Ok(run_id) => {
                let run_dir = scratch.join(".apb/runs").join(&run_id);
                let status = poll_terminal(&run_dir);
                if status == "timeout" {
                    return Ok(json!({
                        "run_id": run_id,
                        "status": "timeout",
                        "worktree": scratch_str,
                        "notes": ["trial did not finish within the poll window; the run continues and the worktree is preserved at `worktree` - remove it manually once the run ends"],
                    }));
                }
                let mut diff = String::new();
                if let Some(o) =
                    git_status(&scratch, &["--porcelain", "--", ".", ":(exclude).playbook"])
                {
                    diff.push_str(&String::from_utf8_lossy(&o.stdout));
                }
                if let Some(o) = git_diff(&scratch, &["--", ".", ":(exclude).playbook"]) {
                    diff.push_str(&String::from_utf8_lossy(&o.stdout));
                }
                truncate_on_char_boundary(&mut diff, 64 * 1024);
                let measured = apb_engine::progress::node_durations_seconds(
                    &read_events(&run_dir).unwrap_or_default(),
                );
                let durations = build_duration_table_from(&loaded.playbook, &measured);
                let _ = git(root, &["worktree", "remove", "--force", &scratch_str]);
                let _ = git(root, &["worktree", "prune"]);
                return Ok(json!({
                    "run_id": run_id,
                    "status": status,
                    "diff": diff,
                    "durations": durations,
                    "notes": ["ran in a throwaway git worktree; changes are not applied to your workspace"],
                }));
            }
            Err(e) => {
                // The spawn failed - there is no run, the worktree can be torn down.
                let _ = git(root, &["worktree", "remove", "--force", &scratch_str]);
                let _ = git(root, &["worktree", "prune"]);
                return Err(ToolError::from(e));
            }
        }
    }

    // No filesystem writes: network/external effects run unisolated (the agent
    // was required to confirm with the user before the call, tier 0), we flag this.
    let external = effects.contains(&Effect::Network) || effects.contains(&Effect::External);
    let run_id = apb_engine::run_background_resolved(&resolved(root.to_path_buf()), opts)
        .map_err(ToolError::from)?;
    let run_dir = root.join(".apb/runs").join(&run_id);
    let status = poll_terminal(&run_dir);
    let measured =
        apb_engine::progress::node_durations_seconds(&read_events(&run_dir).unwrap_or_default());
    let durations = build_duration_table_from(&loaded.playbook, &measured);
    Ok(json!({
        "run_id": run_id,
        "status": status,
        "external_effects_executed": external,
        "durations": durations,
        "notes": ["no filesystem writes to isolate"],
    }))
}

/// Phase 1 of the two-phase contract (spec 7): resolves the target in another workspace,
/// runs preflight, and issues a signed plan_token. Read-only: it executes
/// and mutates nothing. An unreachable workspace/refusal is returned
/// structurally.
pub fn playbook_prepare_run(
    id: &str,
    version: Option<&str>,
    workspace: &str,
    params: BTreeMap<String, String>,
) -> Result<Value, ToolError> {
    let root_b = match apb_core::projects::resolve_root(workspace) {
        Ok(p) => p,
        Err(apb_core::projects::ProjectAccessError::Unreachable { workspace_id, path }) => {
            return Ok(
                json!({ "error": "workspace_unreachable", "workspace": workspace_id, "path": path }),
            );
        }
        Err(apb_core::projects::ProjectAccessError::Unknown(w)) => {
            return Ok(json!({ "error": "workspace_unknown", "workspace": w }));
        }
    };
    let pf = match crate::policy::preflight(&root_b, id, version) {
        Ok(p) => p,
        Err(refusal) => return Ok(json!({ "policy_refusal": refusal })),
    };
    let now = apb_core::clock::now_ms() as u64;
    let payload = crate::plan::PlanPayload {
        workspace_id: workspace.to_string(),
        id: id.to_string(),
        version: pf.version.clone(),
        digest: pf.digest.clone(),
        params: params.clone(),
        effects: pf.effects.clone(),
        // Resolve the bundle against the version SELECTED by preflight (pf.version), not the
        // original request: otherwise the token would carry the digest of one version and the bundle
        // of another (for example, with version: None and current != active).
        // A cross-workspace prepare does not spawn an external supervisor agent -> supervised: false.
        profiles: crate::policy::playbook_profile_bundles(&root_b, id, Some(&pf.version), false)
            .into_iter()
            .map(|(key, bundle)| crate::plan::PlanProfile { key, bundle })
            .collect(),
        exp_ms: now + 10 * 60 * 1000,
        nonce: format!("n-{}", uuid::Uuid::new_v4().simple()),
    };
    let store = apb_core::trust::TrustStore::load();
    let trusted = store.is_approved(&pf.digest);
    // Profiles with their bundle and trust status - the user must see exactly what they
    // are confirming (spec 5.2). We show exactly the bundles baked into the plan.
    let profiles: Vec<Value> = payload
        .profiles
        .iter()
        .map(|p| json!({ "ref": p.key, "bundle": p.bundle, "trusted": store.is_approved(&p.bundle) }))
        .collect();
    // Every sub-playbook the plan runs, with its own trust, so the user sees
    // the whole tree they confirm (`node` is the path of playbook-node ids).
    let mut children: Vec<Value> = Vec::new();
    list_children(&pf.children, "", &store, &mut children);
    let token = crate::plan::encode(&payload);
    // What a run of the plan's version takes and spends in the target
    // workspace; the budget is execute_plan's argument, not the plan's.
    let estimate = super::budget::playbook_estimate(
        &root_b,
        id,
        Some(&pf.version),
        apb_core::scope::Scope::Project,
    )
    .ok();
    Ok(json!({
        "plan": {
            "workspace": workspace,
            "id": id,
            "version": pf.version,
            "digest": pf.digest,
            "effects": pf.effects,
            "trusted": trusted,
            "profiles": profiles,
            "children": children,
            "params": params,
            "estimate": estimate,
        },
        "plan_token": token,
    }))
}

/// Flattens a sub-playbook pin tree for a plan: one entry per child, depth
/// first, with the digest the plan pins and whether it is approved.
fn list_children(
    tree: &BTreeMap<String, apb_engine::run_config::ChildExpectation>,
    prefix: &str,
    store: &apb_core::trust::TrustStore,
    out: &mut Vec<Value>,
) {
    for (node, child) in tree {
        let path = if prefix.is_empty() {
            node.clone()
        } else {
            format!("{prefix}/{node}")
        };
        out.push(json!({
            "node": path,
            "id": child.id,
            "version": child.version,
            "digest": child.playbook_digest,
            "trusted": store.is_approved(&child.playbook_digest),
        }));
        list_children(&child.children, &path, store, out);
    }
}

/// The refusal code of an agent's approval of scripts this machine leaves
/// to a person (`trust.agent_script_approval` not `allow`).
pub const SCRIPT_APPROVAL_NEEDS_A_PERSON: &str = "script_approval_needs_a_person";

/// Activates a playbook after a successful trial or explicit confirmation (spec
/// 8.3): the digest is approved (agent-generated), then the lifecycle becomes
/// active. Also works with the global scope (otherwise a global draft could
/// never be activated).
///
/// A version an import or an update wrote with scripts is a person's to
/// approve: the answer is `script_approval_needs_a_person` with the digest,
/// the scripts and the command the person runs, unless this machine's
/// `policy.yaml` sets `trust.agent_script_approval: allow` (narrowed by the
/// project's at `root`, and held to the default config dir's file under a
/// redirected one). Then it is approved only by naming its exact trust
/// digest (`digest`): without one the answer is `digest_required` with the
/// digest and the scripts to review, and a digest that is not the version's
/// content now is `digest_mismatch`. A run step (`step`) approves nothing,
/// whatever the setting. No refusal changes anything.
pub fn playbook_approve(
    root: &Path,
    id: &str,
    version: Option<&str>,
    scope: &str,
    digest: Option<&str>,
    step: &apb_core::step_env::StepCaller,
) -> Result<Value, ToolError> {
    let setting = apb_core::policy_file::agent_script_approval(Some(root));
    approve_playbook(
        root,
        id,
        version,
        scope,
        digest,
        apb_core::versioning::approval::Approver::Agent(setting),
        step,
    )
}

/// What a person's approval of `version` of `id` in `scope` (the current
/// version when `None`) is shown before its typed confirmation: the
/// version, its digest and its scripts, when it holds scripts an import or
/// an update wrote; `None` otherwise, and for a scope or a version that does
/// not read (the approval then answers for it). Reads only.
pub fn scripts_to_approve(
    root: &Path,
    id: &str,
    version: Option<&str>,
    scope: &str,
) -> Option<apb_core::versioning::approval::ScriptsToApprove> {
    let super::ScopeArg::Store(_, parent) = super::scope_arg(root, Some(scope)).ok()? else {
        return None;
    };
    apb_core::versioning::approval::scripts_to_approve(&parent, id, version)
        .ok()
        .flatten()
}

/// [`playbook_approve`] by `approver`: an agent's (`playbook_approve`, `apb
/// trust approve` without a terminal) or a person's (`apb trust approve` at
/// an interactive terminal), recorded with its origin. The one approval
/// path of every surface: a run step (`step`) is refused here, whoever the
/// approver and whatever the setting, so no surface approves from a run.
pub fn approve_playbook(
    root: &Path,
    id: &str,
    version: Option<&str>,
    scope: &str,
    digest: Option<&str>,
    approver: apb_core::versioning::approval::Approver,
    step: &apb_core::step_env::StepCaller,
) -> Result<Value, ToolError> {
    use apb_core::versioning::approval::{ApproveError, approve_version, person_command};
    super::outside_run(step, "approving a playbook version")?;
    let (store_scope, definition_parent) = match super::scope_arg(root, Some(scope))? {
        super::ScopeArg::Store(store_scope, parent) => (store_scope, parent),
        super::ScopeArg::Unknown(answer) => return Ok(answer),
    };
    let approved = match approve_version(&definition_parent, id, version, digest, approver) {
        Ok(a) => a,
        Err(ApproveError::PersonRequired {
            version,
            digest,
            scripts,
        }) => {
            let command = person_command(id, store_scope, &version, &digest);
            return Ok(json!({
                "error": SCRIPT_APPROVAL_NEEDS_A_PERSON,
                "id": id,
                "version": version,
                "scope": scope,
                "digest": digest,
                "scripts": scripts,
                "command": command,
                "detail": format!("this version holds scripts an import or an update wrote, and on this machine only a person approves them: show the scripts to the person and ask them to review them and run `{command}` at an interactive terminal. An agent approves them only where the machine's policy.yaml sets trust.agent_script_approval: allow"),
            }));
        }
        Err(ApproveError::DigestRequired { digest, scripts }) => {
            return Ok(json!({
                "error": "digest_required",
                "id": id,
                "digest": digest,
                "scripts": scripts,
                "detail": "this version was imported with scripts: review them, then approve again with digest set to this digest",
            }));
        }
        Err(ApproveError::DigestMismatch { expected, actual }) => {
            return Ok(json!({
                "error": "digest_mismatch",
                "id": id,
                "expected": expected,
                "actual": actual,
                "detail": "the version's content is not the one named: review it again before approving",
            }));
        }
        Err(ApproveError::Registry(e)) => return Err(ToolError::from(e)),
        Err(e) => return Err(ToolError::Engine(e.to_string())),
    };
    let playbook_dir = definition_parent.join("playbooks").join(id);
    apb_core::trust::write_lifecycle(&playbook_dir, apb_core::trust::Lifecycle::Active)
        .map_err(|e| ToolError::Engine(e.to_string()))?;
    Ok(json!({
        "id": id,
        "version": approved.version,
        "digest": approved.digest,
        "scope": scope,
        "lifecycle": "active",
        "trusted": true,
        "origin": approver.origin().as_str(),
    }))
}
