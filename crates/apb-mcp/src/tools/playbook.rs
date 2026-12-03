//! Playbook definition tools: create, update, delete, read, list, validate,
//! and the compact catalog the host agent matches a request against.

use std::path::Path;

use super::{ScopeArg, ToolError, scope_arg};
use apb_core::bundle::{BundleError, BundleScript};
use apb_core::launch::floor::SaveChannel;
use apb_core::profile::QualifiedProfileRef;
use apb_core::profile_store::PlaybookOrigin;
use apb_core::registry::{LoadedPlaybook, Registry, is_safe_segment};
use apb_core::schema::NodeKind;
use apb_core::scope::Scope;
use apb_core::validate::{ValidationContext, validate};
use apb_core::versioning::{
    PlaybookStore, SaveRequest, SaveScripts, Saved, ScriptEntry, UpdateVia, VersioningError,
    approval, delete_playbook, list_trash, read_current_pointer, restore_from_trash_by,
    save_definition_by, save_definition_in,
};
use serde_json::{Value, json};

/// The registry of the store `scope` names: the project's at `root` (not
/// found as `.apb` without a project), or the global one at `parent`.
fn store_registry(root: &Path, scope: Scope, parent: &Path) -> Result<Registry, ToolError> {
    match scope {
        Scope::Project => super::open(root),
        Scope::Global => Ok(Registry::open_dir(parent)?),
    }
}

/// The largest script `playbook_get` `detail: full` carries as text.
const SCRIPT_TEXT_MAX_BYTES: usize = 1024 * 1024;

/// Creates a new playbook or a new minor version of an existing one, through
/// the one save path (`save_definition`), which also approves the saved digest.
/// An agent's save: it may not loosen the launch policy (the launch floor).
pub fn playbook_create(root: &Path, id: &str, yaml: &str) -> Result<Value, ToolError> {
    let saved = save_definition_by(root, id, yaml, None, true, SaveChannel::Agent)?;
    Ok(saved.answer(id))
}

/// Updates an existing project playbook with `yaml`, carrying its scripts:
/// [`update`] through MCP without a scope or a script change.
pub fn playbook_update(root: &Path, id: &str, yaml: &str) -> Result<Value, ToolError> {
    update(
        root,
        &UpdateRequest {
            id,
            yaml,
            scope: None,
            scripts: UpdateScripts::Keep,
            via: UpdateVia::Mcp,
        },
    )
}

/// What an update does to the scripts of the version it writes on.
#[derive(Debug, Clone)]
pub enum UpdateScripts {
    /// Carry the base version's scripts (no `scripts`, no `remove_scripts`).
    Keep,
    /// Write `write` over the base version's scripts and delete `remove`,
    /// carrying every other one (MCP `scripts` and `remove_scripts`).
    Change {
        write: Vec<BundleScript>,
        remove: Vec<String>,
    },
    /// The whole new tree (`apb update --scripts-dir`); empty means none.
    Tree(Vec<BundleScript>),
}

/// One update of an existing playbook: `yaml` as the new version of `id` in
/// `scope` (the project's when `None`), with its scripts as `scripts` says,
/// through the channel `via`.
#[derive(Debug, Clone)]
pub struct UpdateRequest<'a> {
    pub id: &'a str,
    pub yaml: &'a str,
    pub scope: Option<&'a str>,
    pub scripts: UpdateScripts,
    /// The channel: its launch floor rule, and the name the record of a
    /// changed script tree keeps.
    pub via: UpdateVia,
}

/// The one update entry MCP `playbook_update` and `apb update` share. It
/// reads the scope (an unknown one answers [`super::unknown_scope`] and
/// writes nothing), refuses a shipped id (`apb-`), answers not found when the
/// scope holds no such playbook or no `current`, reads that `current` once
/// as the base, and writes the new version on it: a save carrying the
/// base's scripts, a save without scripts, or, for a changed script tree,
/// the import of the bundle the update assembles
/// ([`apb_core::bundle::update_with_scripts`]). The answer is `{ id,
/// version, scope }`, `unchanged: true` when nothing was written, and the
/// approval members whenever the version it names waits for a digest
/// approval. A write that found `current` moved after it read it answers
/// `{ error: "conflict", id, scope, version, detail }`: `version` is the
/// version it kept, not current, with its approval members.
pub fn update(root: &Path, req: &UpdateRequest<'_>) -> Result<Value, ToolError> {
    let (scope, parent) = match scope_arg(root, req.scope)? {
        ScopeArg::Store(scope, parent) => (scope, parent),
        ScopeArg::Unknown(answer) => return Ok(answer),
    };
    let id = req.id;
    if apb_core::bundled::is_reserved_id(id) {
        return Err(ToolError::Conflict(apb_core::bundled::reserved_id_message(
            id,
        )));
    }
    let store = match scope {
        Scope::Project => PlaybookStore::project(root),
        Scope::Global => PlaybookStore::global(parent.clone()),
    };
    let playbook_dir = store.playbooks_dir().join(id);
    let base = is_safe_segment(id)
        .then(|| read_current_pointer(&playbook_dir))
        .flatten()
        .ok_or_else(|| ToolError::NotFound(id.to_string()))?;
    let save = |scripts| -> Result<Saved, BundleError> {
        Ok(save_definition_in(
            &store,
            id,
            &SaveRequest {
                yaml: req.yaml,
                base_version: Some(&base),
                version_override: None,
                make_current: true,
                channel: req.via.save_channel(),
                scripts,
            },
        )?)
    };
    let written = match update_route(&playbook_dir.join(&base), &req.scripts)? {
        Route::Carry => save(SaveScripts::Carry),
        Route::Empty => save(SaveScripts::None),
        Route::Import(tree) => {
            apb_core::bundle::update_with_scripts(&store, id, req.yaml, &base, tree, req.via)
        }
    };
    let (mut out, version) = written_answer(id, written)?;
    out["scope"] = json!(scope.as_str());
    // The version is written: a failure to read its approval state keeps
    // this answer and says so in it.
    add_approval(
        &mut out,
        &Approval {
            id,
            version: &version,
            scope,
            agents: apb_core::policy_file::agent_script_approval(Some(root)),
            step: apb_core::step_env::StepCaller::from_env().describe(),
        },
        pending_approval(&parent, id, &version),
    );
    Ok(out)
}

/// The answer of an update's write and the version it names: the saved
/// answer, or for a write that found `current` moved the `conflict` answer
/// naming the version it kept. Any other failure wrote nothing to name.
fn written_answer(
    id: &str,
    written: Result<Saved, BundleError>,
) -> Result<(Value, String), ToolError> {
    match written {
        Ok(saved) => Ok((saved.answer(id), saved.version)),
        Err(BundleError::Versioning(VersioningError::CurrentMoved { kept, detail })) => Ok((
            json!({ "error": "conflict", "id": id, "detail": detail, "version": kept }),
            kept,
        )),
        Err(e) => Err(e.into()),
    }
}

/// Where an update's scripts send its write.
enum Route {
    /// The base's scripts, unchanged: a save carrying them.
    Carry,
    /// No script left: a save without scripts.
    Empty,
    /// A changed tree: the import of the bundle the update assembles.
    Import(Vec<BundleScript>),
}

/// The resulting script tree of `scripts` over the base version at
/// `base_dir`, and the route it takes. A path named twice in `scripts` or
/// in `remove_scripts`, a `remove` path the tree does not hold, or a path
/// both written and removed, is refused and nothing is written.
fn update_route(base_dir: &Path, scripts: &UpdateScripts) -> Result<Route, ToolError> {
    let base_tree = || -> Result<Vec<BundleScript>, ToolError> {
        let dir = base_dir.join("scripts");
        if !dir.exists() {
            return Ok(Vec::new());
        }
        apb_core::bundle::read_scripts_dir(&dir).map_err(|e| ToolError::Engine(e.to_string()))
    };
    let tree = match scripts {
        UpdateScripts::Keep => return Ok(Route::Carry),
        UpdateScripts::Tree(tree) => tree.clone(),
        UpdateScripts::Change { write, remove } => {
            named_once("scripts", write.iter().map(|w| w.path.as_str()))?;
            named_once("remove_scripts", remove.iter().map(String::as_str))?;
            let mut tree = base_tree()?;
            for path in remove {
                if write.iter().any(|w| &w.path == path) {
                    return Err(ToolError::Conflict(format!(
                        "the script `{path}` is both written and removed"
                    )));
                }
                let before = tree.len();
                tree.retain(|s| &s.path != path);
                if tree.len() == before {
                    return Err(ToolError::Conflict(format!(
                        "remove_scripts names `{path}`, which the base version does not hold"
                    )));
                }
            }
            for script in write {
                tree.retain(|s| s.path != script.path);
                tree.push(script.clone());
            }
            tree
        }
    };
    let sorted = |mut t: Vec<BundleScript>| {
        t.sort_by(|a, b| a.path.cmp(&b.path));
        t
    };
    let tree = sorted(tree);
    if tree.is_empty() {
        Ok(Route::Empty)
    } else if tree == sorted(base_tree()?) {
        Ok(Route::Carry)
    } else {
        Ok(Route::Import(tree))
    }
}

/// Refuses a path `paths` (the entries of the argument `arg`) names twice:
/// two entries for one file would leave which one is written to their
/// order.
fn named_once<'a>(arg: &str, paths: impl Iterator<Item = &'a str>) -> Result<(), ToolError> {
    let mut seen = std::collections::BTreeSet::new();
    for path in paths {
        if !seen.insert(path) {
            return Err(ToolError::Conflict(format!(
                "{arg} names the script `{path}` more than once"
            )));
        }
    }
    Ok(())
}

/// The digest and the scripts of `version` of `id` in the store `parent`
/// when it waits for a digest approval ([`approval::pending_import`]),
/// `None` when it does not.
fn pending_approval(
    parent: &Path,
    id: &str,
    version: &str,
) -> Result<Option<(String, Vec<ScriptEntry>)>, ToolError> {
    let loaded = Registry::open_dir(parent)?.load(id, Some(version))?;
    let digest = loaded.trust_digest()?;
    let pending = approval::pending_import(
        &parent.join("playbooks").join(id),
        version,
        &digest,
        &apb_core::trust::TrustStore::load(),
    );
    Ok(pending.map(|scripts| (digest, scripts)))
}

/// The version an update's answer names, and whether an agent may approve
/// its scripts where the update was made: the setting in force there, and
/// the run step it was made from (`step`, [`StepCaller::describe`]), which
/// approves nothing whatever the setting.
///
/// [`StepCaller::describe`]: apb_core::step_env::StepCaller::describe
struct Approval<'a> {
    id: &'a str,
    version: &'a str,
    scope: Scope,
    agents: apb_core::policy_file::AgentScriptApproval,
    step: Option<String>,
}

/// Adds the approval members of the version `of` names to an update's
/// answer `out` from its approval state `state`: when it waits for a digest
/// approval, its scripts, `approval: digest_required`, its trust digest now,
/// the `command` a person runs and the instruction, which names
/// `playbook_approve` only where an agent may approve the scripts; when the
/// state could not be read, `approval: unknown` with the reason, and the
/// answer of the write stands.
fn add_approval(
    out: &mut Value,
    of: &Approval<'_>,
    state: Result<Option<(String, Vec<ScriptEntry>)>, ToolError>,
) {
    let (id, version) = (of.id, of.version);
    match state {
        Ok(None) => {}
        Ok(Some((digest, scripts))) => {
            let command = approval::person_command(id, of.scope, version, &digest);
            let instruction = match (&of.step, of.agents) {
                (Some(from), _) => format!(
                    "this version holds scripts nobody approved, and every start of it is refused imported_scripts_require_approval until a person approves its digest: show the scripts to the person and ask them to review them and run `{command}` at an interactive terminal. Nothing approves them {from}: a run step never approves a playbook version"
                ),
                (None, apb_core::policy_file::AgentScriptApproval::Deny) => format!(
                    "this version holds scripts nobody approved, and every start of it is refused imported_scripts_require_approval until a person approves its digest: show the scripts to the person and ask them to review them and run `{command}` at an interactive terminal. An agent cannot approve them on this machine (its policy.yaml does not set trust.agent_script_approval: allow)"
                ),
                (None, apb_core::policy_file::AgentScriptApproval::Allow) => format!(
                    "this version holds scripts nobody approved, and every start of it is refused imported_scripts_require_approval until an approval names its digest: show the scripts to the person, and only after the person agreed approve it with playbook_approve (id `{id}`, version {version}, scope {}, digest {digest}), which this machine lets an agent do (trust.agent_script_approval: allow) and records as yours; the person can also run `{command}` at an interactive terminal",
                    of.scope.as_str()
                ),
            };
            out["scripts"] = json!(scripts);
            out["approval"] = json!("digest_required");
            out["digest"] = json!(digest);
            out["command"] = json!(command);
            out["instruction"] = json!(instruction);
        }
        Err(e) => {
            out["approval"] = json!("unknown");
            out["approval_error"] = json!(e.to_string());
            out["instruction"] = json!(format!(
                "version {version} of `{id}` was written, but whether it waits for an approval could not be read: a start of it that waits is refused imported_scripts_require_approval with its digest and its scripts"
            ));
        }
    }
}

/// Soft-deletes a playbook into trash.
pub fn playbook_delete(root: &Path, id: &str) -> Result<Value, ToolError> {
    let trashed = delete_playbook(root, id, apb_core::clock::now_ms())?;
    Ok(json!({ "trashed": trashed.to_string_lossy() }))
}

/// The project's deleted playbooks, newest deletion first (the same listing
/// as the dashboard's Trash view and `apb trash list`).
pub fn playbook_trash_list(root: &Path) -> Result<Value, ToolError> {
    let entries = list_trash(root)?;
    serde_json::to_value(entries).map_err(|e| ToolError::Engine(e.to_string()))
}

/// Restores a trash entry (or a playbook id's latest deletion) through the one
/// core path; a playbook that exists again under the id is a `Conflict`.
pub fn playbook_trash_restore(root: &Path, name: &str) -> Result<Value, ToolError> {
    let restored = restore_from_trash_by(root, name, SaveChannel::Agent)?;
    serde_json::to_value(restored).map_err(|e| ToolError::Engine(e.to_string()))
}

/// The playbooks of the store `scope` names (the project's when `None`),
/// each summary with its `scope`; a global store that does not exist lists
/// nothing.
pub fn playbook_list(root: &Path, scope: Option<&str>) -> Result<Value, ToolError> {
    let (scope, parent) = match scope_arg(root, scope)? {
        ScopeArg::Store(scope, parent) => (scope, parent),
        ScopeArg::Unknown(answer) => return Ok(answer),
    };
    if scope == Scope::Global && !parent.is_dir() {
        return Ok(json!([]));
    }
    let list = store_registry(root, scope, &parent)?.list()?;
    let mut out = serde_json::to_value(list).map_err(|e| ToolError::Engine(e.to_string()))?;
    for entry in out.as_array_mut().into_iter().flatten() {
        entry["scope"] = json!(scope.as_str());
    }
    Ok(out)
}

/// The compact structural playbook catalog (tier 1, spec 4). Project scope
/// plus global, with trust-aware shadowing and effective effects. Does not break
/// `playbook_list` - this is a separate surface.
pub fn playbook_catalog(
    root: &Path,
    req: &crate::catalog::CatalogRequest<'_>,
) -> Result<Value, ToolError> {
    let view = apb_core::dismiss::active(root);
    Ok(crate::catalog::build(
        root,
        req,
        view.records,
        view.diagnostics,
    ))
}

/// Tier 2 (spec 4): playbook authoring details. Pulled only when
/// creating/reworking one; it does not enter a normal session.
pub fn playbook_howto() -> Result<Value, ToolError> {
    Ok(json!({ "howto": include_str!("../../embedded/HOWTO-authoring.md") }))
}

/// Tier 2: the installing agent's procedure, `docs/AGENT-SETUP.md`.
pub fn setup_howto() -> Result<Value, ToolError> {
    Ok(json!({ "howto": crate::setup::HOWTO }))
}

/// The setup plan of this machine (and of the project at `root` when
/// `project`), read only: the same JSON as `apb setup plan --json`. Allowed
/// in a run step, which may read the plan but never apply it.
pub fn setup_plan(root: &Path, project: bool) -> Result<Value, ToolError> {
    let plan = crate::setup::plan(
        root,
        project.then_some(root),
        &crate::setup::ReplaceModified::None,
    )
    .map_err(ToolError::Engine)?;
    serde_json::to_value(plan).map_err(|e| ToolError::Engine(e.to_string()))
}

/// Tier 2 (spec 2026-08-15): the guided-interview guide. Pulled only when
/// the user wants a playbook built from a process they describe.
pub fn playbook_interview() -> Result<Value, ToolError> {
    Ok(json!({ "guide": include_str!("../../embedded/HOWTO-interview.md") }))
}

/// Detail level for [`playbook_get`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetailMode {
    /// Compact interface view: top-level identity, params (name/type/label),
    /// the default profile, node entries (id/type/title/declared profile
    /// ref), edge structure, and the supervisor interface. Excludes every
    /// node prompt body. The MCP default.
    Summary,
    /// Full authoring payload: yaml + full playbook + the diagram + layout,
    /// byte-identical to the pre-summary behavior plus the diagram.
    Full,
}

impl DetailMode {
    /// Parse the MCP `detail` argument. `None` or `"summary"` -> [`Self::Summary`],
    /// `"full"` -> [`Self::Full`]. Any other value falls back to [`Self::Summary`]:
    /// a read-only get must not break discovery on a typo.
    pub fn from_arg(s: Option<&str>) -> Self {
        match s {
            Some("full") => DetailMode::Full,
            _ => DetailMode::Summary,
        }
    }
}

/// Playbook `id` (`version`, else current) of the store `scope` names (the
/// project's when `None`), in the `detail` shape, with its `scope`. Full
/// detail also carries the version's scripts; the candidate block is a
/// project playbook's only.
pub fn playbook_get(
    root: &Path,
    id: &str,
    version: Option<&str>,
    detail: DetailMode,
    scope: Option<&str>,
) -> Result<Value, ToolError> {
    let (scope, parent) = match scope_arg(root, scope)? {
        ScopeArg::Store(scope, parent) => (scope, parent),
        ScopeArg::Unknown(answer) => return Ok(answer),
    };
    let reg = store_registry(root, scope, &parent)?;
    let loaded = reg.load(id, version)?;
    // Rendered from the YAML just loaded; the `playbook.mmd` beside the
    // version (D6) is display only and never read back.
    let diagram =
        apb_core::diagram::mermaid(&loaded.playbook, &apb_core::scope::digest_str(&loaded.yaml));
    let mut out = match detail {
        DetailMode::Full => json!({
            "id": id,
            "version": loaded.version,
            "yaml": loaded.yaml,
            "playbook": loaded.playbook,
            "diagram": diagram,
            "layout": loaded.layout,
            "scripts": version_scripts(&reg.version_dir(id, &loaded.version))?,
        }),
        DetailMode::Summary => playbook_summary(id, &loaded),
    };
    out["diagram"] = json!(diagram);
    out["scope"] = json!(scope.as_str());
    if scope == Scope::Project {
        add_candidate(root, id, &mut out);
    }
    Ok(out)
}

/// The scripts under `version_dir/scripts`, each `{ path, sha256, bytes,
/// executable }` with `content`, its text, when it is UTF-8 of at most
/// [`SCRIPT_TEXT_MAX_BYTES`], else `content_omitted` (`binary` or
/// `too_large`): what a driver reads before it changes a script.
fn version_scripts(version_dir: &Path) -> Result<Value, ToolError> {
    let dir = version_dir.join("scripts");
    if !dir.is_dir() {
        return Ok(json!([]));
    }
    let (files, _) =
        apb_core::content::read_tree_files(&dir, &apb_core::content::TreeLimits::default())
            .map_err(|e| ToolError::Engine(format!("the version's scripts: {e}")))?;
    Ok(files
        .iter()
        .map(|f| {
            let mut entry = json!(apb_core::versioning::ScriptEntry::of(f));
            match std::str::from_utf8(&f.bytes) {
                _ if f.bytes.len() > SCRIPT_TEXT_MAX_BYTES => {
                    entry["content_omitted"] = json!("too_large");
                }
                Ok(text) => entry["content"] = json!(text),
                Err(_) => entry["content_omitted"] = json!("binary"),
            }
            entry
        })
        .collect())
}

/// Issue #192: the playbook's candidate version (a forward patch on trial)
/// with its provenance, when there is one; absent otherwise.
fn add_candidate(root: &Path, id: &str, out: &mut Value) {
    let dir = root.join(".apb/playbooks").join(id);
    let Some(version) = apb_core::candidate::read_candidate(&dir) else {
        return;
    };
    let provenance = apb_core::versioning::read_provenance(root, id, &version)
        .ok()
        .flatten();
    out["candidate"] = json!({ "version": version, "provenance": provenance });
}

/// Builds the compact summary of a playbook: its interface without any node
/// prompt body. The summary carries enough to match, route, and reason about
/// a playbook (identity, params, node graph, declared profile bindings,
/// supervisor interface) while staying small enough for an MCP host to inject.
fn playbook_summary(id: &str, loaded: &LoadedPlaybook) -> Value {
    let pb = &loaded.playbook;

    let params: Vec<Value> = pb
        .params
        .iter()
        .map(|p| {
            let mut o = json!({ "name": p.name, "type": p.kind });
            if let Some(label) = &p.label {
                o["label"] = json!(label);
            }
            o
        })
        .collect();

    let mut defaults = json!({});
    if let Some(profile) = &pb.defaults.profile {
        defaults["profile"] = ref_value(profile);
    }
    if let Some(retries) = pb.defaults.max_retries {
        defaults["max_retries"] = json!(retries);
    }
    if let Some(timeout) = pb.defaults.timeout_seconds {
        defaults["timeout_seconds"] = json!(timeout);
    }

    let nodes: Vec<Value> = pb
        .nodes
        .iter()
        .map(|n| {
            let mut o = json!({
                "id": n.id,
                "type": n.kind.type_str(),
            });
            if let Some(title) = &n.title {
                o["title"] = json!(title);
            }
            if let Some(profile) = declared_profile(&n.kind) {
                o["profile"] = ref_value(profile);
            }
            if let Some(fork) = &n.fork {
                o["fork"] = json!(fork);
            }
            o
        })
        .collect();

    let edges: Vec<Value> = pb
        .edges
        .iter()
        .map(|e| {
            let mut o = json!({
                "from": e.from,
                "to": e.to,
                "has_condition": e.condition.is_some(),
                "fallback": e.fallback,
            });
            if let Some(id) = &e.id {
                o["id"] = json!(id);
            }
            if let Some(join) = &e.join {
                o["join"] = json!(join);
            }
            if let Some(max) = e.max_traversals {
                o["max_traversals"] = json!(max);
            }
            if let Some(require) = &e.require {
                o["require"] = json!(require);
            }
            o
        })
        .collect();

    let supervisor = match &pb.supervisor {
        Some(s) => {
            let mut o = json!({ "has_policy": s.policy.is_some() });
            if let Some(profile) = &s.profile {
                o["profile"] = ref_value(profile);
            }
            o
        }
        None => json!(null),
    };

    let mut summary = json!({
        "detail": "summary",
        "id": id,
        "name": pb.name,
        "description": pb.description,
        "version": loaded.version,
        "schema": pb.schema,
        "params": params,
        "defaults": defaults,
        "nodes": nodes,
        "edges": edges,
        "supervisor": supervisor,
    });
    // The goal is the contract of the run (spec 2026-08-15): an adopting
    // agent must see it here, not only in `detail: "full"` or the run
    // manifest. Additive, present only when the playbook declares one.
    if let Some(goal) = &pb.goal {
        summary["goal"] = serde_json::to_value(goal).unwrap_or(Value::Null);
    }
    summary
}

/// The profile a node declares on itself (not resolved against `defaults`):
/// `agent_task.profile`, or `finish.profile` when a prompt makes it effective.
/// `None` for every other kind, so the summary never leaks a dead binding.
fn declared_profile(kind: &NodeKind) -> Option<&QualifiedProfileRef> {
    match kind {
        NodeKind::AgentTask { profile, .. } => profile.as_ref(),
        NodeKind::Finish {
            profile,
            prompt: Some(_),
            ..
        } => profile.as_ref(),
        _ => None,
    }
}

/// Serializes a [`QualifiedProfileRef`] as `{ name, scope }`, falling back to
/// null only if serialization itself fails (it cannot for this type).
fn ref_value(r: &QualifiedProfileRef) -> Value {
    serde_json::to_value(r).unwrap_or(Value::Null)
}

/// Validates playbook `id` of the store `scope` names (the project's when
/// `None`) with that store's origin, so a global playbook is held to the
/// global rules (V14); the answer carries the `scope`.
pub fn playbook_validate(root: &Path, id: &str, scope: Option<&str>) -> Result<Value, ToolError> {
    let (scope, parent) = match scope_arg(root, scope)? {
        ScopeArg::Store(scope, parent) => (scope, parent),
        ScopeArg::Unknown(answer) => return Ok(answer),
    };
    let origin = match scope {
        Scope::Project => PlaybookOrigin::Project,
        Scope::Global => PlaybookOrigin::Global,
    };
    let reg = store_registry(root, scope, &parent)?;
    let loaded = reg.load(id, None)?;
    let ctx =
        ValidationContext::for_registry(&reg, origin).with_child_outputs(&loaded.playbook, &reg);
    let mut report = validate(&loaded.playbook, &ctx);
    // V91, V92: a profile or a script a run would not find (the same
    // findings as `apb validate`; a save does not report them).
    report
        .issues
        .extend(apb_core::preflight::missing_references(
            root,
            origin,
            &reg.version_dir(id, &loaded.version),
            &loaded.playbook,
        ));
    let issues: Vec<apb_core::validate::IssueView> = report.issues.iter().map(Into::into).collect();
    Ok(json!({ "valid": report.is_valid(), "issues": issues, "scope": scope.as_str() }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A version whose approval state could not be read keeps the answer of
    /// its write: the version stands, and the approval part says it failed
    /// and why.
    #[test]
    fn an_unread_approval_state_keeps_the_written_answer() {
        let mut out = json!({ "id": "gate", "version": "1.1.0", "scope": "project" });
        add_approval(
            &mut out,
            &Approval {
                id: "gate",
                version: "1.1.0",
                scope: Scope::Project,
                agents: apb_core::policy_file::AgentScriptApproval::Deny,
                step: None,
            },
            Err(ToolError::Engine("the trust digest does not read".into())),
        );
        assert_eq!(out["version"], "1.1.0");
        assert!(out.get("error").is_none(), "{out}");
        assert_eq!(out["approval"], "unknown");
        assert!(
            out["approval_error"]
                .as_str()
                .unwrap()
                .contains("the trust digest does not read"),
            "{out}"
        );
        assert!(out.get("digest").is_none(), "{out}");
    }

    /// A write that found `current` moved answers the conflict as a payload
    /// naming the version it kept, so `--json` and an agent see it; any
    /// other failure stays an error.
    #[test]
    fn a_kept_version_is_named_in_the_conflict_answer() {
        let moved = BundleError::Versioning(VersioningError::CurrentMoved {
            kept: "1.3.0".into(),
            detail: "the current version of `gate` moved".into(),
        });
        let (out, version) = written_answer("gate", Err(moved)).unwrap();
        assert_eq!(version, "1.3.0");
        assert_eq!(out["error"], "conflict");
        assert_eq!(out["version"], "1.3.0");
        assert_eq!(out["id"], "gate");
        assert!(out["detail"].as_str().unwrap().contains("moved"), "{out}");
        let refused = BundleError::Versioning(VersioningError::Conflict("nothing written".into()));
        assert!(written_answer("gate", Err(refused)).is_err());
    }
}
