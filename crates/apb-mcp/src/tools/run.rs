//! Run lifecycle tools: starting a run (foreground, background, supervised),
//! reading its status, events and report, resuming, stopping, and answering
//! the two gates a run can open (an interactive question, a human review).

use std::collections::BTreeMap;
use std::path::Path;

use super::actions::ActionCaller;
use super::{ToolError, resolve_run_dir};
use apb_engine::control::Control;
use apb_engine::run_config::ChildExpectation;
use apb_engine::run_view::read_events;
use apb_engine::{
    RunMode, RunOptions, list_runs, plan_resume, post_supervisor_command, run, stop_run,
};
use serde_json::{Value, json};

/// What every MCP start hands the engine besides the playbook and its
/// version: the run's inputs and the permit the run gate returned.
#[derive(Debug, Default)]
pub struct StartArgs {
    pub params: BTreeMap<String, String>,
    pub instruction: Option<String>,
    pub expected_digest: Option<String>,
    pub expected_profile_bundles: Option<BTreeMap<String, String>>,
    pub expected_children: Option<BTreeMap<String, ChildExpectation>>,
    pub expected_connectors: BTreeMap<String, String>,
    pub expected_connector_accounts: BTreeMap<String, String>,
    pub continued_from: Option<String>,
    pub worktree: Option<String>,
    /// host execution mode (0.23.0).
    pub execution: apb_core::execution::ExecutionRequest,
    /// 0.24.0: the irreversible consent the caller obtained from the person.
    pub consent: Option<apb_engine::consent::RunConsent>,
    /// Issue #192: why the gate left a waiting candidate out (the permit's
    /// `candidate_skipped`), recorded in the manifest for `run_status`.
    pub candidate_skipped: Option<String>,
    /// The run's budget argument, over the playbook's `budget:` block.
    pub budget: Option<apb_core::budget::BudgetRequest>,
    /// The estimate the pre-start check showed, kept as the run's snapshot.
    pub estimate: Option<apb_engine::run_estimate::RunEstimate>,
    /// The run's notification request, checked by `notify::start_check`.
    pub notify: Option<apb_core::notify::NotifyRequest>,
    /// The launch check's grant from the permit, recorded by the engine.
    pub launch: Option<apb_engine::gate::launch::LaunchGrant>,
    /// The run is unattended (checked first by `apb_engine::gate::check_unattended`).
    pub unattended: bool,
    /// The run processes external data (the effective flag from
    /// `apb_engine::external_data::for_start`).
    pub external_data: bool,
    /// The run's deadline argument, milliseconds (`deadline`).
    pub deadline_ms: Option<u64>,
    /// The start key and the request captured from the tool arguments.
    pub start_key: Option<apb_core::start_key::StartKeyRequest>,
}

/// The engine options of an MCP start in `mode`. Fail-fast on a busy
/// workdir: this caller is a person waiting on the answer, who can retry,
/// not an event source whose event dies with the refusal (see
/// `RunOptions::workdir_queue_wait`).
pub fn start_options(a: StartArgs, mode: RunMode) -> RunOptions {
    RunOptions {
        instruction: a.instruction,
        params: a.params,
        mode,
        expected_digest: a.expected_digest,
        expected_profile_bundles: a.expected_profile_bundles,
        continued_from: a.continued_from,
        expected_children: a.expected_children,
        expected_connectors: a.expected_connectors,
        expected_connector_accounts: a.expected_connector_accounts,
        workdir_queue_wait: None,
        worktree: a.worktree,
        execution: a.execution,
        consent: a.consent,
        candidate_skipped: a.candidate_skipped,
        budget: a.budget,
        estimate: a.estimate,
        notify: a.notify,
        launch: a.launch,
        unattended: a.unattended,
        external_data: a.external_data,
        deadline_ms: a.deadline_ms,
        start_key: a.start_key,
        ..RunOptions::default()
    }
}

/// The answer of a keyed start whose run already started: the run and
/// its status; the caller follows it with `run_wait`.
pub fn already_started(root: &Path, run_id: &str) -> Value {
    let status = apb_engine::run_view::RunView::load(&root.join(".apb/runs").join(run_id), run_id)
        .map(|v| v.run_status.as_str())
        .unwrap_or("running");
    json!({ "run_id": run_id, "already_started": true, "status": status })
}

/// A start result with the engine's `AlreadyStarted` (a race lost after
/// the lookup) answered as a repeat.
pub fn or_already_started(
    root: &Path,
    r: Result<Value, apb_engine::error::EngineError>,
) -> Result<Value, ToolError> {
    match r {
        Err(apb_engine::error::EngineError::AlreadyStarted(id)) => Ok(already_started(root, &id)),
        other => other.map_err(ToolError::from),
    }
}

/// What a keyed start's lookup leaves a person's start surface.
pub enum Keyed {
    /// The start goes ahead with this request.
    Go(apb_core::start_key::StartKeyRequest),
    /// The run already started: this is the answer.
    Answer(Value),
}

/// What a rule's start reads from the key ([`keyed_lookup_holding`],
/// [`keyed_peek`]): the run the key names, with whether it is bound.
pub enum KeyAnswer {
    /// The start goes ahead with this request.
    Go(apb_core::start_key::StartKeyRequest),
    /// The key names a run: the same request, or (`conflict`) another one.
    /// `bound`: bound to a started run; `false` while another start is
    /// still preparing it (its entry pending under a live owner), so the
    /// run may yet never start and a rule holds the event instead of
    /// consuming it.
    Named {
        run_id: String,
        conflict: bool,
        bound: bool,
    },
}

/// The key checked, the request captured and looked up; the refusal JSON
/// (`policy`, `detail`, and `run_id` for a conflict) otherwise. A person's
/// surface answers a run still being prepared as already started.
pub fn keyed_lookup(
    root: &std::path::Path,
    scope_label: &str,
    id: &str,
    raw: &str,
    reuse: bool,
    fields: &apb_core::start_key::StartRequestFields,
) -> Result<Keyed, Value> {
    match keyed(root, scope_label, id, raw, reuse, fields, Probe::Lookup)? {
        KeyAnswer::Go(req) => Ok(Keyed::Go(req)),
        KeyAnswer::Named {
            run_id,
            conflict: false,
            ..
        } => Ok(Keyed::Answer(already_started(root, &run_id))),
        KeyAnswer::Named { run_id, .. } => Err(conflict_refusal(&run_id)),
    }
}

/// The `start_key_conflict` refusal of a key that names another request.
fn conflict_refusal(run_id: &str) -> Value {
    json!({
        "policy": apb_engine::start_key::CONFLICT,
        "detail": format!("the key names run `{run_id}`, started with other params or instruction; use another key"),
        "run_id": run_id,
    })
}

/// The lookup of a rule's start: [`keyed_lookup`]'s checks, the answer as
/// a [`KeyAnswer`] that keeps a run still being prepared apart.
pub fn keyed_lookup_holding(
    root: &std::path::Path,
    scope_label: &str,
    id: &str,
    raw: &str,
    fields: &apb_core::start_key::StartRequestFields,
) -> Result<KeyAnswer, Value> {
    keyed(root, scope_label, id, raw, false, fields, Probe::Lookup)
}

/// [`keyed_lookup_holding`]'s no-write twin, the dry start surface's
/// answer: the same result with
/// [`apb_core::start_key::StartRequest::capture_if_keyed`] and
/// [`apb_engine::start_key::peek`] in place of `capture` and `lookup`, so
/// nothing is created, judged or removed: no lock file, no directory, no
/// installation key. `None` (no key) is the `trigger_key_unavailable`
/// refusal: a caller that only reads never writes one.
pub fn keyed_peek(
    root: &std::path::Path,
    scope_label: &str,
    id: &str,
    raw: &str,
    fields: &apb_core::start_key::StartRequestFields,
) -> Result<KeyAnswer, Value> {
    keyed(root, scope_label, id, raw, false, fields, Probe::Peek)
}

/// Which read of the key store a [`keyed`] call makes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Probe {
    Lookup,
    Peek,
}

/// The one body of [`keyed_lookup`], [`keyed_lookup_holding`] and
/// [`keyed_peek`]. A conflict is an answer here (`Named`); only the
/// person's lookup turns it into the refusal.
fn keyed(
    root: &std::path::Path,
    scope_label: &str,
    id: &str,
    raw: &str,
    reuse: bool,
    fields: &apb_core::start_key::StartRequestFields,
    probe: Probe,
) -> Result<KeyAnswer, Value> {
    use apb_engine::start_key::Lookup;
    let refusal = |code: &str, detail: String| json!({ "policy": code, "detail": detail });
    let key = apb_core::start_key::StartKey::parse(raw)
        .map_err(|e| refusal(apb_core::start_key::INVALID, e))?;
    let request = match probe {
        Probe::Lookup => apb_core::start_key::StartRequest::capture(fields)
            .map_err(|e| refusal(apb_core::start_key::INVALID, e.to_string()))?,
        Probe::Peek => {
            apb_core::start_key::StartRequest::capture_if_keyed(fields).ok_or_else(|| {
                refusal(
                    "trigger_key_unavailable",
                    "this installation has no key; the start-key store cannot be read without one"
                        .to_string(),
                )
            })?
        }
    };
    let req = apb_core::start_key::StartKeyRequest {
        key,
        reuse,
        request,
    };
    let looked = match probe {
        Probe::Lookup => apb_engine::start_key::lookup(root, scope_label, id, &req),
        Probe::Peek => apb_engine::start_key::peek(root, scope_label, id, &req),
    };
    match looked {
        Ok(Lookup::Free) => Ok(KeyAnswer::Go(req)),
        Ok(Lookup::Started { run_id, bound, .. }) => Ok(KeyAnswer::Named {
            run_id,
            conflict: false,
            bound,
        }),
        Ok(Lookup::Conflict { run_id, bound }) => Ok(KeyAnswer::Named {
            run_id,
            conflict: true,
            bound,
        }),
        Err(e) => {
            let msg = match &e {
                apb_engine::error::EngineError::Conflict(m)
                | apb_engine::error::EngineError::Invalid(m) => m.clone(),
                other => other.to_string(),
            };
            let (code, detail) = msg
                .split_once(": ")
                .filter(|(c, _)| {
                    c.starts_with("start_key_")
                        || (probe == Probe::Peek && c.starts_with("trigger_key_"))
                })
                .map(|(c, d)| (c.to_string(), d.to_string()))
                .unwrap_or_else(|| ("start_key_state_unreadable".to_string(), msg.clone()));
            Err(refusal(&code, detail))
        }
    }
}

/// Runs a playbook of the project at `root` to its end (autonomous); the
/// answer carries the run's estimate and budget.
pub fn playbook_run(
    root: &Path,
    id: &str,
    version: Option<&str>,
    args: StartArgs,
) -> Result<Value, ToolError> {
    let res = run(root, id, version, start_options(args, RunMode::Autonomous)).map(|res| {
        super::budget::with_start_blocks(
            root,
            json!({ "run_id": res.run_id, "outcome": res.outcome.as_str() }),
        )
    });
    or_already_started(root, res)
}

/// A non-blocking run start for a regular (non-supervised) MCP client:
/// starts the playbook (autonomous) and returns run_id immediately. The client
/// then polls `run_status`/`run_events` and resolves reviews via `review_decide`.
/// Needed because some hosts (e.g. ChatGPT Apps) have a tool-call timeout of
/// ~60s, while a run can take minutes (design doc, section 13.5).
///
/// The run is driven by a DETACHED process, not a thread of this one: the
/// policy gate, permit verification and manifest snapshot all complete here,
/// in-process, and only the drive loop is handed across - so an `apb mcp`
/// bound to a chat session that dies no longer takes the run with it.
pub fn playbook_run_background(
    root: &Path,
    id: &str,
    version: Option<&str>,
    args: StartArgs,
) -> Result<Value, ToolError> {
    let opts = start_options(args, RunMode::Autonomous);
    let res = apb_engine::start_detached(root, id, version, opts)
        .map(|run_id| super::budget::with_start_blocks(root, json!({ "run_id": run_id })));
    or_already_started(root, res)
}

/// The filter of a run listing from a surface's arguments: `scope` is
/// `project` or `global`, every `fields` entry `name=value` (or
/// `name:value`), at most [`apb_core::run_search::MAX_TERMS`]. `None` when
/// no filter is given and `with_fields` is false: the plain listing.
pub fn run_filter(
    playbook: Option<String>,
    scope: Option<String>,
    fields: &[String],
    with_fields: bool,
) -> Result<Option<apb_engine::RunFilter>, ToolError> {
    let playbook = playbook.filter(|p| !p.is_empty());
    let scope = scope.filter(|s| !s.is_empty());
    if let Some(s) = &scope
        && s != "project"
        && s != "global"
    {
        return Err(ToolError::Conflict(format!(
            "scope is `project` or `global`, not `{s}`"
        )));
    }
    let terms = apb_core::run_search::parse_terms(fields)
        .map_err(|e| ToolError::Conflict(e.to_string()))?;
    if playbook.is_none() && scope.is_none() && terms.is_empty() && !with_fields {
        return Ok(None);
    }
    Ok(Some(apb_engine::RunFilter {
        playbook,
        scope,
        fields: terms,
        with_fields,
    }))
}

/// [`runs_list`] narrowed by `filter`: `{ runs, not_indexed, withheld }`,
/// every row with its `scope` and `search` fields, each redacted with its
/// run's own values. `not_indexed` counts the runs a field term left out
/// because they have no search fields; zero without field terms.
pub fn runs_list_filtered(root: &Path, filter: &apb_engine::RunFilter) -> Result<Value, ToolError> {
    let listing = apb_engine::list_runs_filtered(root, filter)?;
    let redaction = apb_engine::run_redact::WorkspaceRedaction::new(root);
    let runs = listing
        .runs
        .into_iter()
        .map(|run| {
            let mut v = serde_json::to_value(&run).map_err(|e| ToolError::Engine(e.to_string()))?;
            redaction.run(&run.run_id).redact_json(&mut v);
            Ok(v)
        })
        .collect::<Result<Vec<Value>, ToolError>>()?;
    Ok(json!({
        "runs": runs,
        "not_indexed": listing.not_indexed,
        "withheld": listing.withheld,
    }))
}

pub fn runs_list(root: &Path) -> Result<Value, ToolError> {
    let runs = list_runs(root)?;
    let redaction = apb_engine::run_redact::WorkspaceRedaction::new(root);
    let runs = runs
        .into_iter()
        .map(|run| {
            let mut v = serde_json::to_value(&run).map_err(|e| ToolError::Engine(e.to_string()))?;
            redaction.run(&run.run_id).redact_json(&mut v);
            Ok(v)
        })
        .collect::<Result<Vec<Value>, ToolError>>()?;
    Ok(Value::Array(runs))
}

pub fn run_status(root: &Path, run_id: &str) -> Result<Value, ToolError> {
    run_status_as(root, run_id, ActionCaller::Host)
}

/// [`run_status`] with the next actions rendered for `caller`.
pub fn run_status_as(root: &Path, run_id: &str, caller: ActionCaller) -> Result<Value, ToolError> {
    let dir = resolve_run_dir(root, run_id)?;
    // The run view every status surface reports from (`apb runs`, `apb wait`,
    // the dashboard): the pure fold is replayable from the journal alone, and
    // the liveness overlay on top of it reads the process table (and
    // parent-drive markers) at request time. A live open attempt or a run
    // parked on a wait with a live driver reads `running`, a dead attempt
    // pid `lost`, a dead driver `interrupted`.
    let view = std::sync::Arc::new(
        apb_engine::run_view::RunView::load(&dir, run_id)
            .map_err(|e| ToolError::Engine(e.to_string()))?,
    );
    let node_times = apb_engine::liveness::node_times(&view.events);
    let progress = view.progress.as_ref();
    // The config error comes from the redactor, which parsed the run's
    // own config while it resolved its secrets: apb's own fixed sentence,
    // never the parser's quote of the value it choked on, and it is
    // added back after the redaction below (the answer withholds, the
    // sentence stays readable). One redaction for the whole answer: each
    // `new` resolves the workspace's connector secrets and walks the tree.
    let redaction = apb_engine::run_redact::WorkspaceRedaction::new(root);
    let config_error = redaction.run_dir(&dir).config_error().map(str::to_string);
    let cfg = apb_engine::run_config::read_run_config(&dir).unwrap_or_default();
    // Lifted out of `progress` to the top level (spec 2026-07-20-interactive-
    // nodes, Task 8; issue #42 finding 4; issue #45 finding 4): an
    // intermediary that calls `run_status` must see a pending question,
    // human_review gate or supervisor decision first-class, not buried under
    // a silent "running". `progress` still carries them too.
    let pending_question = progress.and_then(|p| p.pending_question.clone());
    let pending_review = progress.and_then(|p| p.pending_review.clone());
    let pending_supervisor = progress.and_then(|p| p.pending_supervisor.clone());
    let answer = apb_engine::progress::run_answer(&dir, &view.events);
    // The verbatim reason behind a `failed` run (issue #42 finding 3), read
    // straight from the journal's last `RunError`.
    let failure_reason = view.failure_reason();
    let mut out = json!({
        "run_id": run_id,
        "run_status": view.run_status.as_str(),
        "nodes": view.nodes(),
        "node_times": node_times,
        "driver_alive": view.driver_alive_json(),
        // The run's working tree (issue #67 item 8): where its agent and
        // script nodes run and what its busy lock covers; null means the
        // project root.
        "worktree": view.state.worktree,
        "outputs": view.state.outputs,
        "progress": view.progress,
        "pending_question": pending_question,
        "pending_review": pending_review,
        "pending_supervisor": pending_supervisor,
        "answer": answer,
        "children": view.children(&dir),
        "continued_from": cfg.continued_from,
        "superseded_by": cfg.superseded_by,
        "failure_reason": failure_reason,
    });
    // Host execution mode (0.23.0): the run's execution block (host mode, or
    // a `cli` run with the host fallback) and the tasks the host executes,
    // prompts inline. `pending_tasks` is there only while a task waits, as in
    // `run_wait` and `supervisor_wait_event`, so a `cli` run's status reads
    // as before whenever nothing fell back to the host.
    let mut execution = run_execution(&dir);
    if let Some(obj) = execution.as_object_mut() {
        // 0.24.0: the nodes that actually fell back, so the JSON carries what
        // the `apb runs <id>` text line names.
        let fell_back = apb_engine::run_view::fell_back_nodes(&view.events);
        if !fell_back.is_empty() {
            obj.insert("fell_back".to_string(), json!(fell_back));
        }
    }
    if !execution.is_null() {
        out["execution"] = execution;
    }
    // The run is unattended (its manifest's write-once record): absent for
    // an attended run.
    if apb_engine::run_view::run_unattended(&dir) {
        out["unattended"] = json!(true);
    }
    // The run processes external data (fixed at start): absent otherwise.
    if apb_engine::external_data::is_flagged(&dir) {
        out["external_data"] = json!(true);
    }
    // The limits the run recorded at start (`run_provenance.limits`):
    // absent for a run without any.
    let limits = apb_engine::run_view::run_limits(&view.events);
    if !limits.is_empty() {
        out["limits"] = json!(limits);
    }
    // What `run.previous_success.*` renders, as the start recorded it:
    // times and keys only, never the snapshotted output values. Absent
    // for a run whose definition does not read the namespace.
    if let Some(d) = apb_engine::run_view::deadline(&view.events, apb_core::clock::now_ms()) {
        out["deadline"] = json!(d);
    }
    // The run's concurrency key, when its start took a slot.
    let scope = apb_engine::run_origin::scope_of_events(&view.events);
    let playbook = view
        .events
        .iter()
        .find_map(|e| match &e.payload {
            apb_engine::event::EventPayload::RunStarted { playbook, .. } => Some(playbook.clone()),
            _ => None,
        })
        .unwrap_or_default();
    if let Some(v) = apb_engine::run_view::concurrency(root, run_id, scope, &playbook, &view.events)
    {
        out["concurrency"] = json!(v);
    }
    // Runs started from a run step: the starter this run records, and the
    // runs a step of this run started in this project.
    if let Some(tag) = apb_engine::run_view::start_key(&view.events) {
        out["start_key"] = json!(tag);
    }
    if let Some(by) = apb_engine::run_view::started_by(&dir) {
        out["started_by"] = json!(by);
    }
    // Start rules: the rule that started the run (its manifest's launch
    // record); absent for a run no rule started and for one whose record
    // lost the field.
    if let Some(by) = apb_engine::trigger::view::triggered_by(&dir) {
        out["triggered_by"] = json!(by);
    }
    let started = apb_engine::run_view::started_runs(root, run_id);
    if !started.runs.is_empty() {
        out["started_runs"] = json!(started.runs);
    }
    if started.truncated {
        out["started_runs_truncated"] = json!(true);
    }
    if let Some(ps) = apb_engine::run_view::previous_success(&view.events) {
        out["previous_success"] = json!(ps);
    }
    let untrusted = apb_engine::run_view::untrusted_nodes(&view.events);
    if !untrusted.is_empty() {
        out["untrusted"] = json!(untrusted);
    }
    if let Some(p) = progress.filter(|p| !p.pending_tasks.is_empty()) {
        out["pending_tasks"] = json!(p.pending_tasks);
    }
    // Issue #200: who paused the run, why, since and until when; `pausing`
    // while a live driver still drains toward a queued pause. Absent when the
    // run is neither paused nor pausing.
    if let Some(p) = view.pause() {
        out["pause"] = json!(p);
    }
    add_journal_extras(&mut out, &view);
    add_outcome_blocks(
        &mut out,
        &view,
        &dir,
        &view.readout(&dir),
        ListItems::NeedingALook,
        &redaction,
    );
    add_trial_and_grades(&mut out, &view, &dir);
    super::budget::add_run_blocks(&mut out, &dir, &view);
    super::notify::add_run_block(&mut out, &dir, &view.events);
    // Issue #195: what a fork's branch-failure policy cancelled and which
    // joins refused; absent when nothing did.
    let branch_failures = apb_engine::fork_view::entries(&view.events);
    if !branch_failures.is_empty() {
        out["branch_failures"] = json!(branch_failures);
    }
    let mut actions = super::actions::of_view(&redaction, &dir, run_id, view);
    if let Some(runs) = dir.parent() {
        super::actions::mark(&mut actions, runs, caller);
    }
    super::actions::add_to(&mut out, &actions, caller);
    let mut out = super::redacted_with(&redaction, &dir, out);
    // Added after the redaction: the sentence is apb's own fixed words,
    // and a withheld answer must still name why the run's text withholds.
    if let Some(e) = config_error {
        out["config_error"] = json!(e);
    }
    Ok(out)
}

/// The run's launch authorization (who launched it, how an `ask` or `deny`
/// launch was confirmed, the policy and its sources); absent for a run an
/// older apb started. Added before the surface's final redaction.
fn add_launch(out: &mut Value, dir: &Path) {
    if let Some(record) = apb_engine::gate::launch::run_authorization(dir) {
        out["launch"] = json!(record);
    }
}

/// Issue #192: the candidate trial this run was, with its verdict, the
/// run's grades and its known problems; each absent when there is none.
fn add_trial_and_grades(out: &mut Value, view: &apb_engine::run_view::RunView, dir: &Path) {
    if let Some(t) = apb_engine::candidate::trial_of(dir, &view.events) {
        out["candidate_trial"] = json!(t);
    }
    if let Some(why) = apb_engine::candidate::skipped_of(dir) {
        out["candidate_skipped"] = json!(why);
    }
    add_launch(out, dir);
    // Run quality: the latest grade of each grader, criterion by level;
    // absent for a run nobody graded. `run_grades` returns the grades whole.
    let grades = super::grade::grade_lines(dir);
    if !grades.is_empty() {
        out["grades"] = json!(grades);
    }
    // Known problems: what the run showed its agents and what it hid;
    // absent for a run whose playbook shows nothing.
    if let Some(k) = super::problems::run_block(&view.events) {
        out["known_problems"] = json!(k);
    }
}

// --- 0.23.0: run outcome blocks (C1, C7) ---

/// Which items of each list a run surface carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListItems {
    /// `run_status`: the counts and at most [`STATUS_LOOK_ITEMS`] items
    /// a person looks at (`RunListItem::wants_a_look`).
    NeedingALook,
    /// `run_report`: every item up to [`REPORT_LIST_ITEMS`], and how many
    /// it left out.
    All,
}

/// The most items that need a look `run_status` names per list.
const STATUS_LOOK_ITEMS: usize = 50;

/// The most items `run_report` names per list; `items_truncated` counts
/// the rest, which `apb runs <id> --items` prints.
const REPORT_LIST_ITEMS: usize = 500;

/// The run's goal with the criteria results (C1), the commits its nodes made
/// (C7), its publish nodes, the inbox gaps its connector reads found, its baseline check, the
/// findings and warnings its attempts reported and its lists, each only when
/// there is one:
/// a run of a playbook without a goal on a tree without commits reads as
/// before. Shared by `run_status` and `run_report`.
fn add_outcome_blocks(
    out: &mut Value,
    view: &apb_engine::run_view::RunView,
    dir: &Path,
    readout: &apb_engine::run_outcome::RunReadout,
    list_items: ListItems,
    redaction: &apb_engine::run_redact::WorkspaceRedaction,
) {
    if let Some(goal) = &readout.goal {
        out["goal"] = json!(goal);
    }
    // What the driver repairs a failed run from (failure-gate D6); absent
    // for any other end.
    if let Some(repair) = view.repair(dir, &redaction.run_dir(dir)) {
        out["repair"] = json!(repair);
    }
    // The declared run outputs projected from the journal; absent for a
    // playbook that declares none.
    if let Some(outputs) = view.run_outputs(dir) {
        out["run_outputs"] = json!(outputs);
    }
    let commits = view.commits();
    if !commits.is_empty() {
        out["commits"] = json!(commits);
    }
    // Each publish node: the pinned target, the latest plan, whether a
    // consent is awaited, the push's ledger state and the result.
    let publish = view.publish();
    if !publish.is_empty() {
        out["publish"] = json!(publish);
    }
    // Each attempt's identity: the model apb requested apart from what a
    // host reported, the chain position and why a step was entered; and
    // how often the host followed the hints.
    let models = apb_engine::execution_identity::fold::views(dir, &view.events);
    if !models.is_empty() {
        let mismatches = models.iter().filter(|a| a.mismatch).count();
        if let Some(h) = apb_engine::run_stats::executors::HintFollow::of_views(&models) {
            out["hint_follow"] = json!(h);
        }
        out["attempt_models"] = json!(models);
        if mismatches > 0 {
            out["model_mismatch"] = json!(mismatches);
        }
    }
    // The inbox gaps the run's connector reads journaled: retention dropped
    // unread events, so the run's view of its inbox was incomplete. Absent
    // when the run journaled none, like every other outcome block.
    let gaps = view.inbox_gaps();
    if !gaps.is_empty() {
        out["inbox_gaps"] = json!(gaps);
    }
    // The baseline check: each observation before and after, and the
    // verdict the finish journaled. Absent for a playbook without one.
    if let Some(baseline) = &readout.baseline {
        out["baseline"] = json!(baseline);
    }
    // The follow-up check: pending with its due time, or observed with the
    // verdict and results. Absent for a playbook without one.
    if let Some(follow_up) = &readout.follow_up {
        out["follow_up"] = json!(follow_up);
    }
    // The findings and warnings the attempts reported; absent when none.
    if !readout.notes.is_empty() {
        out["notes"] = json!(readout.notes);
    }
    // Each list node's counts and items; absent for a run without a list.
    if !readout.lists.is_empty() {
        out["lists"] = match list_items {
            ListItems::All => json!(
                readout
                    .lists
                    .iter()
                    .map(|l| {
                        let (first, left_out) = l.first_items(REPORT_LIST_ITEMS);
                        with_truncated(json!(first), left_out)
                    })
                    .collect::<Vec<_>>()
            ),
            ListItems::NeedingALook => json!(
                readout
                    .lists
                    .iter()
                    .map(|l| {
                        let (named, left_out) = l.needing_a_look(STATUS_LOOK_ITEMS);
                        with_truncated(json!(named), left_out)
                    })
                    .collect::<Vec<_>>()
            ),
        };
    }
}

/// A list as a surface carries it, with `items_truncated` counting the
/// items its `items` leaves out (absent when none).
fn with_truncated(mut list: Value, left_out: usize) -> Value {
    if left_out > 0 {
        list["items_truncated"] = json!(left_out);
    }
    list
}

// --- end of the 0.23.0 blocks ---

/// The fields a run view carries only when they apply: the token usage its
/// attempts reported, what each isolated attempt's isolation held and did
/// not, each read-only check, the attempts that lost part of their output, the decision-model
/// totals, and the note about events a newer apb wrote that this binary
/// skipped. Shared by `run_status` and `run_report`.
fn add_journal_extras(out: &mut Value, view: &apb_engine::run_view::RunView) {
    // Nodes whose retry waits out its delay, each with when it is due, and
    // the release of a run nobody drives until its waker resumes it.
    let waits = apb_engine::retry_wait::of_view(view, apb_core::clock::now_ms_u64());
    if !waits.is_empty() {
        out["retry_waiting"] = json!(waits);
    }
    if let Some(r) = view.released() {
        out["released"] = json!(r);
        out["released_note"] = json!(apb_engine::retry_wait::released_line(r));
    }
    if let Some(usage) = view.usage() {
        out["usage"] = json!(usage);
        // The split in plain words, so a relayed cost always says whether
        // anybody is billed it.
        if !usage.cost_by_basis.is_empty() {
            out["usage"]["cost_text"] = json!(usage.cost_by_basis.describe(|c| format!("${c:.4}")));
        }
    }
    let isolation = view.isolation();
    if !isolation.is_empty() {
        out["isolation"] = json!(isolation);
    }
    // Each read-only check (tier, coverage) and the changes that failed it.
    let read_only = view.read_only();
    if !read_only.is_empty() {
        out["read_only"] = json!(read_only);
    }
    let losses = view.output_losses();
    if !losses.is_empty() {
        out["output_truncated"] = json!(losses);
    }
    // One compact object; each decision's detail stays in `run_events`.
    if let Some(decisions) = view.decisions() {
        out["decisions"] = json!(decisions);
    }
    if let Some(line) = view.driven_by() {
        out["driven_by"] = json!(line);
    }
    if !view.unknown.is_empty() {
        out["unknown_events"] = json!(view.unknown.len());
        let n = view.unknown.len();
        let events = if n == 1 { "event" } else { "events" };
        out["unknown_events_note"] = json!(format!(
            "{n} unknown {events} (newer apb?): skipped by this binary"
        ));
    }
}

pub use apb_engine::run_wait::{RUN_WAIT_DEFAULT_MS, RUN_WAIT_MAX_MS};

// --- host execution mode (0.23.0) ---
/// `run_wait`'s and `supervisor_wait_event`'s `next` when the run waits for
/// the host to execute tasks. It opens with the engine's execution contract
/// (`apb_engine::host_task_contract`), the one wording every surface shares.
pub const HOST_TASK_NEXT: &str = concat!(
    "execute pending_tasks. ",
    apb_engine::host_task_contract!(),
    " For each task tell your subagent to read prompt_path as its task and role_path as its system context (role_prompt and prompt carry the same text inline unless you passed inline_prompt: false), have it load skills and work in workdir with env set (hint_note labels model_hint; fallback_of says why the previous step closed). Submit the final reply verbatim with run_task_submit (status succeeded, failed, or blocked with the question for the user), then call run_wait again. Independent tasks may run concurrently"
);

/// Drops the inline `prompt` and `role_prompt` of every pending task in a
/// `run_wait` or `supervisor_wait_event` answer, for a host that passes
/// `inline_prompt: false` and reads `prompt_path` and `role_path` instead
/// (issue #193).
pub fn drop_inline_prompts(out: &mut Value) {
    if let Some(tasks) = out.get_mut("pending_tasks").and_then(Value::as_array_mut) {
        for t in tasks.iter_mut().filter_map(Value::as_object_mut) {
            t.remove("prompt");
            t.remove("role_prompt");
        }
    }
}

/// The execution block of a run's manifest, for `run_status`: `null` for a
/// plain `cli` run. The mode reads as the base mode (`cli`, `host`): the
/// internal `+guard` suffix an old apb refuses on is reported as the
/// `guarded` attribute instead, so a host that matches `mode == "host"`
/// keeps matching.
fn run_execution(run_dir: &Path) -> Value {
    match apb_engine::manifest::read(run_dir) {
        Ok(Some(m)) => {
            let mut v = match m.execution.as_ref() {
                Some(e) => serde_json::to_value(e).unwrap_or(Value::Null),
                None => Value::Null,
            };
            if let (Some(obj), Some(_)) = (v.as_object_mut(), m.execution.as_ref()) {
                obj.insert("mode".to_string(), json!(m.base_mode()));
                if m.is_guarded() {
                    obj.insert("guarded".to_string(), json!(true));
                }
            }
            v
        }
        _ => Value::Null,
    }
}

/// A host's reply to a task as `run_task_submit` receives it: the
/// engine's `SubmitRequest` with the status still as written.
pub struct TaskReply {
    pub task_id: String,
    pub status: String,
    pub output: String,
    pub usage: Option<apb_engine::host_task::SubmittedUsage>,
    pub note: Option<String>,
    pub submitted_by: String,
    pub client: Option<String>,
    pub model: Option<String>,
    /// Problems the subagent saw and did not fix, as a JSON list.
    pub findings: Option<Value>,
    /// What a person should check, as a JSON list.
    pub warnings: Option<Value>,
}

/// Records a host's reply to a pending host task (`run_task_submit`). The
/// task may belong to the run or to one of its sub-playbook runs.
pub fn run_task_submit(root: &Path, run_id: &str, reply: TaskReply) -> Result<Value, ToolError> {
    let Some(status) = apb_engine::host_task::SubmitStatus::parse(&reply.status) else {
        return Ok(json!({
            "error": "unknown_status",
            "detail": format!("status must be succeeded, failed or blocked, got `{}`", reply.status),
        }));
    };
    let receipt = apb_engine::host_task::submit_to_run(
        root,
        run_id,
        apb_engine::host_task::SubmitRequest {
            task_id: reply.task_id,
            status,
            output: reply.output,
            usage: reply.usage,
            note: reply.note,
            submitted_by: reply.submitted_by,
            client: reply.client,
            model: reply.model,
            findings: reply.findings,
            warnings: reply.warnings,
        },
    )?;
    Ok(json!({
        "run_id": run_id,
        "task_id": receipt.task_id,
        "node": receipt.node,
        "status": receipt.status,
        "notes_dropped": receipt.notes_dropped,
        "notes_dropped_reasons": receipt.notes_dropped_reasons,
        "next": "call run_wait again: it returns the next pending task, a question, a gate, or the end of the run",
    }))
}
// --- end host execution mode ---

/// Clamps a caller's `timeout_ms` for `run_wait`/`supervisor_wait_event`.
pub fn wait_timeout(timeout_ms: Option<u64>) -> std::time::Duration {
    std::time::Duration::from_millis(
        timeout_ms
            .unwrap_or(RUN_WAIT_DEFAULT_MS)
            .min(RUN_WAIT_MAX_MS),
    )
}

/// The compact `run_wait` answer: why it returned and only what the caller
/// needs to act on (the gate to answer, the final answer, the failure), not
/// the full `run_status` with every node output. A caller that wants the
/// detail calls `run_status`/`run_report` once, not on every wake.
pub fn run_wait_result(
    root: &Path,
    run_id: &str,
    res: &apb_engine::run_wait::RunWaitResult,
) -> Result<Value, ToolError> {
    run_wait_result_as(root, run_id, res, ActionCaller::Host)
}

/// [`run_wait_result`] with the next actions rendered for `caller`. `next`
/// is the primary action's reason; without any action, the wait's own
/// line, which otherwise stays as `instruction` (how to act on it here:
/// relay a plan, ask the person about a budget, run a host task).
pub fn run_wait_result_as(
    root: &Path,
    run_id: &str,
    res: &apb_engine::run_wait::RunWaitResult,
    caller: ActionCaller,
) -> Result<Value, ToolError> {
    use apb_engine::run_wait::WaitReason;
    // Built from the observation the wait decided on, not a second read: a
    // gate decided in between must not leave `reason: needs_input` without
    // the `pending_*` it is about.
    let view = &res.view;
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    for s in view.nodes().into_values() {
        *counts.entry(s).or_default() += 1;
    }
    let next = match res.reason {
        // A failed run is the driver's to repair: the duty, beside the
        // repair actions that lead `next_actions`.
        WaitReason::Finished if res.status == apb_engine::state::RunStatus::Failed => {
            apb_engine::host_task::DRIVER_REPAIR_CONTRACT
        }
        WaitReason::Finished => {
            "done: the run is over; call run_report only if you need the details"
        }
        WaitReason::NeedsInput => match res.needs {
            Some(apb_engine::run_wait::NeedsInput::Question) => {
                "answer pending_question with run_answer, then call run_wait again"
            }
            Some(apb_engine::run_wait::NeedsInput::Review) => res.review_next(),
            Some(apb_engine::run_wait::NeedsInput::HostTask) => HOST_TASK_NEXT,
            _ => "the run is parked for a supervisor decision (pending_supervisor)",
        },
        WaitReason::Stopped if view.released().is_some() => {
            "the run is released while a deferred retry waits (see released); its waker resumes it at released.wake_at_ms, and run_resume with retry_now: true starts the retry now"
        }
        // A park: its cause is `wait` for a timer and an inbox park alike
        // (the reason no longer tells them apart) and its waker resumes the
        // run, so the caller waits instead of resuming.
        WaitReason::Stopped
            if res.pause().and_then(|p| p.cause) == Some(apb_engine::pause::PauseCause::Wait) =>
        {
            "the run is parked at a wait (see pause); no driver runs, its waker resumes it at pause.until at the latest, an inbox wait as soon as an event arrives. Call run_wait again; run_stop ends the run"
        }
        WaitReason::Stopped if res.driver_alive == Some(false) => {
            "the run's driver is dead, so the run is interrupted; run_resume continues it"
        }
        WaitReason::Stopped if super::budget::budget_paused(view) => {
            super::budget::BUDGET_PAUSE_NEXT
        }
        WaitReason::Stopped if res.pause().is_some() => {
            "the run is paused (see pause); run_resume continues it, also before pause.until. Gates stay open and are listed in pending_*"
        }
        WaitReason::Stopped => "the run is paused or has no live driver; run_resume continues it",
        WaitReason::Timeout => {
            "still running: call run_wait again with the same arguments; do not poll run_status"
        }
    };
    let dir = resolve_run_dir(root, run_id)?;
    let redaction = apb_engine::run_redact::WorkspaceRedaction::new(root);
    let mut actions = super::actions::of_view(&redaction, &dir, run_id, res.view.clone());
    if let Some(runs) = dir.parent() {
        super::actions::mark(&mut actions, runs, caller);
    }
    // `next` is the primary action's reason (the same line every surface
    // leads with); the wait's own instruction for this caller stays beside
    // it when it says more.
    let instruction = next;
    let next = actions.primary().map_or(instruction, |a| a.reason.as_str());
    let mut out = json!({
        "run_id": run_id,
        "reason": res.reason,
        // The status the wait decided on, not a second read's: a run that
        // stopped on a dead driver must never come back as `running`.
        "run_status": res.status.as_str(),
        "driver_alive": res.view.driver_alive_json(),
        "waited_ms": res.waited.as_millis() as u64,
        "nodes": counts,
        "next": next,
    });
    if instruction != next {
        out["instruction"] = json!(instruction);
    }
    // Which answer channel a `needs_input` is about (`question`, `review`,
    // `supervisor`, `host_task`), as the docs and the tool description name it.
    if res.reason == WaitReason::NeedsInput
        && let Some(needs) = res.needs
    {
        out["needs"] = json!(needs.as_str());
    }
    if let Some(p) = res.pause() {
        out["pause"] = json!(p);
    }
    if let Some(r) = view.released() {
        out["released"] = json!(r);
    }
    let progress = view.progress.as_ref();
    let fields = [
        (
            "pending_question",
            json!(progress.and_then(|p| p.pending_question.clone())),
        ),
        (
            "pending_review",
            json!(progress.and_then(|p| p.pending_review.clone())),
        ),
        (
            "pending_supervisor",
            json!(progress.and_then(|p| p.pending_supervisor.clone())),
        ),
        (
            "pending_tasks",
            progress
                .filter(|p| !p.pending_tasks.is_empty())
                .map(|p| json!(p.pending_tasks))
                .unwrap_or(Value::Null),
        ),
        ("failure_reason", json!(view.failure_reason())),
        // What the driver repairs a failed run from (failure-gate D6).
        ("repair", json!(view.repair(&dir, &redaction.run_dir(&dir)))),
        (
            "answer",
            json!(apb_engine::progress::run_answer(&dir, &view.events)),
        ),
        // The declared run outputs, once the run has finished.
        (
            "run_outputs",
            json!(
                (res.reason == WaitReason::Finished)
                    .then(|| view.run_outputs(&dir))
                    .flatten()
            ),
        ),
    ];
    for (key, value) in fields {
        if !value.is_null() {
            out[key] = value;
        }
    }
    super::budget::add_run_blocks(&mut out, &dir, view);
    super::actions::add_to(&mut out, &actions, caller);
    Ok(super::redacted_with(&redaction, &dir, out))
}

pub fn run_events(root: &Path, run_id: &str, from_seq: Option<u64>) -> Result<Value, ToolError> {
    let dir = resolve_run_dir(root, run_id)?;
    let events = read_events(&dir).map_err(|e| ToolError::Engine(e.to_string()))?;
    let from = from_seq.unwrap_or(0);
    let filtered: Vec<&_> = events.iter().filter(|e| e.seq >= from).collect();
    let answer = json!({ "events": serde_json::to_value(filtered).map_err(|e| ToolError::Engine(e.to_string()))? });
    Ok(super::redacted_answer(root, &dir, answer))
}

pub fn run_report(root: &Path, run_id: &str) -> Result<Value, ToolError> {
    run_report_as(root, run_id, ActionCaller::Host)
}

/// [`run_report`] with the next actions rendered for `caller`.
pub fn run_report_as(root: &Path, run_id: &str, caller: ActionCaller) -> Result<Value, ToolError> {
    // There is no supervisor agent in Phase 3: the report is a light state
    // summary. The full supervisor report is Phase 4. events.jsonl is read once
    // and the playbook snapshot parsed once here; a failing events read
    // propagates as a ToolError rather than masquerading as an empty duration
    // table (B7). The base object mirrors `run_status`'s JSON shape exactly.
    let dir = resolve_run_dir(root, run_id)?;
    // The same run view `run_status` reports from, so the two tools never
    // disagree about one run: status and nodes with the liveness overlay,
    // progress with the pending question and child credit.
    let view = std::sync::Arc::new(
        apb_engine::run_view::RunView::load(&dir, run_id)
            .map_err(|e| ToolError::Engine(e.to_string()))?,
    );
    let events = &view.events;
    let readout = view.readout(&dir);
    let pb = readout.playbook.as_ref();
    let answer = apb_engine::progress::run_answer(&dir, events);
    let mut base = json!({
        "run_id": run_id,
        "run_status": view.run_status.as_str(),
        "nodes": view.nodes(),
        "outputs": view.state.outputs,
        "progress": view.progress,
        "answer": answer,
    });
    add_journal_extras(&mut base, &view);
    let redaction = apb_engine::run_redact::WorkspaceRedaction::new(root);
    add_outcome_blocks(&mut base, &view, &dir, &readout, ListItems::All, &redaction);
    add_launch(&mut base, &dir);

    // duration_table is always present (empty when there is no snapshot), as
    // before; it is now built from the single events read above.
    let table = match pb {
        Some(playbook) => {
            let measured = apb_engine::progress::node_durations_seconds(events);
            apb_engine::progress::build_duration_table_from(playbook, &measured)
        }
        None => Vec::new(),
    };
    if let Some(obj) = base.as_object_mut() {
        obj.insert("duration_table".into(), json!(table));
    }

    // The goal with each criterion's result (C1) is in `add_outcome_blocks`,
    // shared with `run_status`. The human outcome (what was done, verified,
    // not verified, reported) is the report's own.
    if let Some(obj) = base.as_object_mut() {
        obj.insert(
            "outcome".into(),
            json!(apb_engine::run_outcome::OutcomeSummary::from_readout(
                &view, &dir, &readout, answer
            )),
        );
    }
    super::notify::add_run_block(&mut base, &dir, events);
    // The route: what the journal proves about every node and edge, judge
    // answers and why nodes did not run, through the run's redactor before
    // anything is clipped.
    if let Some(obj) = base.as_object_mut() {
        obj.insert(
            "route".into(),
            view.graph(&dir).present(&redaction.run_dir(&dir)),
        );
    }
    let mut actions = super::actions::of_view(&redaction, &dir, run_id, view.clone());
    if let Some(runs) = dir.parent() {
        super::actions::mark(&mut actions, runs, caller);
    }
    super::actions::add_to(&mut base, &actions, caller);

    Ok(super::redacted_with(&redaction, &dir, base))
}

/// The file `run_report` with format html writes, inside the run's
/// directory.
pub const REPORT_HTML_FILE: &str = "report.html";

/// `run_report_html`: renders the run's report as one self-contained page,
/// writes it to `runs/<id>/report.html` and answers with its path and
/// size. The page never travels in the answer: it is for a person to open,
/// not for the model to read.
pub fn run_report_html(root: &Path, run_id: &str) -> Result<Value, ToolError> {
    let dir = resolve_run_dir(root, run_id)?;
    let html = apb_engine::report_html::render(root, &dir)?;
    let path = dir.join(REPORT_HTML_FILE);
    apb_core::fsutil::atomic_write(&path, html.as_bytes())
        .map_err(|e| ToolError::Engine(format!("cannot write {}: {e}", path.display())))?;
    Ok(json!({
        "run_id": run_id,
        "path": path.to_string_lossy(),
        "bytes": html.len(),
    }))
}

/// The check of a retry-now request every surface makes first (MCP
/// `run_resume { retry_now }` and `supervisor_node_retry`, the dashboard): the refusal as the answer's
/// `error` and `detail` when the run takes none, else whether a live
/// driver holds the run.
pub fn retry_now_plan(
    root: &Path,
    run_id: &str,
    node: Option<&str>,
) -> Result<Result<apb_engine::retry_wait::RetryNowPlan, Value>, ToolError> {
    let dir = resolve_run_dir(root, run_id)?;
    Ok(apb_engine::retry_wait::plan_retry_now(&dir, run_id, node)
        .map_err(|r| json!({ "error": r.error, "detail": r.detail })))
}

/// The refusal of a resume's retry-now arguments that do not go together,
/// checked before anything else on MCP and HTTP alike: `retry_now` with
/// `from_node` (the retry continues where it waits), or `node` without
/// `retry_now` (a node-scoped request must never turn into a whole-run
/// resume).
pub fn retry_now_arg_refusal(retry_now: bool, from_node: bool, node: bool) -> Option<Value> {
    if retry_now && from_node {
        return Some(json!({
            "error": "retry_now_with_from_node",
            "detail": "retry_now continues the waiting retry; it takes no from_node",
        }));
    }
    if node && !retry_now {
        return Some(json!({
            "error": "node_without_retry_now",
            "detail": "node names the waiting retry to start now; it needs retry_now",
        }));
    }
    None
}

/// Adds `not_applied` to a live retry-now answer: the resume arguments the
/// caller sent that the expedite, being the whole action, did not use.
pub fn note_not_applied(answer: &mut Value, given: &[(&str, bool)]) {
    let names: Vec<&str> = given.iter().filter(|(_, g)| *g).map(|(n, _)| *n).collect();
    if !names.is_empty() {
        answer["not_applied"] = json!(names);
        answer["note"] = json!(
            "the run's live driver took the retry; the other resume arguments were not applied (resume the run once it pauses to apply them)"
        );
    }
}

/// Journals `retry_expedited` for the waiting retries of `node` (every one
/// when `None`): a live driver starts them at its next look, a released
/// run's waker wakes it at once, a resumed run finds them due. The nodes it
/// expedited. Only the run's supervisor session expedites this way; a
/// person's or a host's retry-now goes through [`retry_now_live`] or a
/// resume.
pub fn retry_now_expedite(
    root: &Path,
    run_id: &str,
    node: Option<&str>,
    by: apb_engine::scheduler::deferred::ExpediteBy,
) -> Result<Vec<String>, ToolError> {
    let dir = resolve_run_dir(root, run_id)?;
    Ok(apb_engine::scheduler::deferred::expedite_run(
        &dir,
        node,
        Some(by),
    )?)
}

/// The answer to a retry-now request on a run a live driver holds: the
/// expedite is the whole action. `None`, with nothing journaled, when the
/// driver let go of the run meanwhile (decided under the run's event lock):
/// the caller resumes it with the retry due instead.
pub fn retry_now_live(
    root: &Path,
    run_id: &str,
    node: Option<&str>,
    by: apb_engine::scheduler::deferred::ExpediteBy,
) -> Result<Option<Value>, ToolError> {
    let dir = resolve_run_dir(root, run_id)?;
    let Some(nodes) = apb_engine::scheduler::deferred::expedite_live(&dir, run_id, node, by)?
    else {
        return Ok(None);
    };
    Ok(Some(json!({
        "run_id": run_id,
        "retry_now": nodes,
        "live": true,
        "next": "the run's live driver starts the retry at once; follow it with run_wait",
    })))
}

pub fn run_resume(
    root: &Path,
    run_id: &str,
    from_node: Option<&str>,
    allow_environment_drift: bool,
    budget: Option<&apb_engine::budget::BudgetResume>,
    launch: Option<&apb_engine::gate::launch::LaunchGrant>,
) -> Result<Value, ToolError> {
    run_resume_with(
        root,
        run_id,
        &apb_engine::ResumeRequest {
            from_node,
            allow_environment_drift,
            budget,
            launch,
            ..apb_engine::ResumeRequest::operator()
        },
    )
}

/// [`run_resume`] that also starts waiting retries now: their
/// `retry_expedited` is journaled with `run_resumed`, so a refused resume
/// waives no delay.
/// `req` is the resume as the caller asks for it (an operator's resume:
/// its `by` is ignored).
pub fn run_resume_with(
    root: &Path,
    run_id: &str,
    req: &apb_engine::ResumeRequest<'_>,
) -> Result<Value, ToolError> {
    let from_node = req.from_node;
    // Compute the resume decision up front so the ack reports where and why the
    // run resumes. This must run BEFORE the drive: once the run reaches a
    // terminal state, an argument-free `plan_resume` would refuse it.
    // A resume from a node past a person-only or approving gate no decision
    // passed is a person's: an agent never goes past it.
    if let Some(n) = from_node
        && apb_core::registry::is_safe_segment(run_id)
    {
        apb_engine::approval::refuse_resume_skip(
            &root.join(".apb/runs").join(run_id),
            n,
            crate::tools::actions::mcp_channel(),
        )?;
    }
    let decision = plan_resume(root, run_id, from_node)?;
    // The drive itself happens in a separate OS process: this session may be a
    // chat host that dies at any moment, and a resumed run must not die with
    // it. The ack is what the caller gets back, immediately - the run's
    // progress is read afterwards through `run_status` / `run_events`.
    // A stop still sitting unapplied in the control queue is consumed by the
    // resumed drive BEFORE it executes anything, so the run stops again
    // immediately. Read it before spawning the driver (afterwards the driver
    // races us to consume it) and say so in the ack, or the caller sees a
    // successful resume followed by a run that never moved.
    let pending_stop =
        apb_engine::control::pending_stop_seq(&root.join(".apb/runs").join(run_id))?.is_some();
    // Issue #200: a paused run with an `until` still ahead resumes early.
    let early_until = early_resume_until(root, run_id);
    // The drift preflight runs inside resume_detached_with: a drift the caller
    // did not allow is returned as an Err HERE (issue #45 finding 3), instead
    // of the old detached spawn whose child failed its own check on null stdio
    // and left this ack reporting `detached: true` for a run that never moved.
    // A budget pause resumes only with a budget change (see
    // `apb_engine::budget::admit_resume`); its refusal is an answer the
    // caller acts on, with the budget it is about.
    let req = apb_engine::ResumeRequest {
        by: apb_engine::pause::PauseBy::Operator,
        ..*req
    };
    match apb_engine::resume_detached_req(root, run_id, &req) {
        Ok(_) => {}
        Err(apb_engine::EngineError::Conflict(detail)) => {
            let dir = root.join(".apb/runs").join(run_id);
            return super::budget::resume_refusal(&dir, run_id, &detail)
                .ok_or(ToolError::Conflict(detail));
        }
        Err(e) => return Err(e.into()),
    }
    let mut ack = json!({
        "run_id": run_id,
        "resumed_from": decision.start_node,
        "reason": decision.reason.as_str(),
        "detached": true,
    });
    if let Some(until) = early_until
        && let Some(obj) = ack.as_object_mut()
    {
        obj.insert("resumed_early".into(), json!(true));
        obj.insert("pause_until".into(), json!(until));
    }
    if req.allow_environment_drift
        && let Some(obj) = ack.as_object_mut()
    {
        obj.insert(
            "note".into(),
            json!(
                "environment drift override accepted: an agent binary changed since run start, and resume is proceeding anyway; the accepted drift is recorded in the run event log"
            ),
        );
    }
    if pending_stop && let Some(obj) = ack.as_object_mut() {
        obj.insert("stops_on_pending_abort".into(), json!(true));
        obj.insert(
            "note".into(),
            json!(
                "a stop was still pending on this run, so this resume applies it and the run stops again without executing anything; call run_resume once more to continue past it"
            ),
        );
    }
    Ok(ack)
}

/// The `until` (epoch ms) of the pause a resume called now cuts short, when
/// the run is paused and that time has not come yet.
fn early_resume_until(root: &Path, run_id: &str) -> Option<u64> {
    let dir = resolve_run_dir(root, run_id).ok()?;
    let view = apb_engine::run_view::RunView::load(&dir, run_id).ok()?;
    let p = view.pause().filter(|p| !p.pausing)?;
    p.until.filter(|u| *u > apb_core::clock::now_ms_u64())
}

/// Starts a playbook in supervised mode without waiting for it to finish, on a
/// detached driver process (see `playbook_run_background`). The supervisor
/// access token is minted by the server layer (Phase 4b, Task 3), not this
/// function.
pub fn playbook_run_supervised(
    root: &Path,
    id: &str,
    version: Option<&str>,
    args: StartArgs,
) -> Result<Value, ToolError> {
    // supervise:"self" does not spawn a separate supervisor agent process - the supervisor here is the same
    // MCP session that called playbook_run, hence RunMode::Supervised, not AgentSupervised
    // (heartbeat oversight in drive does not touch this path).
    let opts = start_options(args, RunMode::Supervised);
    let res = apb_engine::start_detached(root, id, version, opts)
        .map(|run_id| super::budget::with_start_blocks(root, json!({ "run_id": run_id })));
    or_already_started(root, res)
}

/// Stops a run and reports what that took: signaling a live driver (whose
/// watcher interrupts the in-flight node), finalizing a run whose driver is
/// gone, or nothing at all for an already terminal run. Unlike
/// `supervisor_run_abort` this needs no supervisor session - it is the
/// operator-facing stop, the same one `apb stop` calls.
pub fn run_stop(root: &Path, run_id: &str) -> Result<Value, ToolError> {
    let outcome = stop_run(root, run_id)?;
    Ok(json!({ "run_id": run_id, "outcome": outcome.as_str() }))
}

/// Pauses a run as the operator (issue #200): the operator-facing pause,
/// the same one `apb pause` and the dashboard call. Unlike
/// `supervisor_run_pause` it needs no supervisor session and works on any
/// live or paused run. `mode` is `drain` (default) or `now`; `until` is an
/// RFC 3339 timestamp or a duration (`90m`, `2h`).
pub fn pause_run(
    root: &Path,
    run_id: &str,
    mode: Option<&str>,
    reason: Option<String>,
    until: Option<&str>,
    keep_lock: bool,
) -> Result<Value, ToolError> {
    use apb_engine::pause::{PauseOutcome, PauseRequest};
    let req = PauseRequest::operator(
        mode,
        reason,
        until,
        keep_lock,
        apb_core::clock::now_ms_u64(),
    )
    .map_err(ToolError::Engine)?;
    let outcome = apb_engine::pause::request_pause(root, run_id, &req)?;
    let (seq, next) = match outcome {
        PauseOutcome::Posted { seq } => (
            seq,
            "pause posted: the run reads `pausing` until its driver applies it; run_wait returns when it is paused. run_resume continues it",
        ),
        PauseOutcome::Journaled { seq } => (
            seq,
            "the run is paused; run_resume continues it, also before `until`",
        ),
    };
    Ok(json!({
        "run_id": run_id,
        "outcome": outcome.as_str(),
        "mode": req.mode.as_str(),
        "seq": seq,
        "until": req.until,
        "next": next,
    }))
}

/// Answers a pending interactive question on a run (spec
/// 2026-07-20-interactive-nodes): writes a command into the run's
/// answers.jsonl channel via `apb_engine::post_answer`. `node` omitted
/// resolves to the single pending question. The `answer_by` policy (a node
/// declaring `answer_by: human` rejects `answered_by: "supervisor"`, with an
/// error instructing the supervisor to relay the question to the user) is
/// enforced inside `post_answer`, not here - every facade (this MCP tool,
/// `apb answer`, the web API) shares that one enforcement point, so it
/// cannot be bypassed by a facade that forgets to check it.
pub fn run_answer(
    root: &Path,
    run_id: &str,
    node: Option<&str>,
    answer: &str,
    answered_by: &str,
    request: Option<u64>,
) -> Result<Value, ToolError> {
    let run_dir = resolve_run_dir(root, run_id)?;
    let seq = apb_engine::question::post_answer_to(&run_dir, node, answer, answered_by, request)?;
    Ok(json!({ "posted_seq": seq }))
}

/// A gate decision: writes a command into the run's reviews.jsonl channel.
/// `request` is the journal seq of the review request the decision answers
/// (a next action's `request`): a request a later round replaced is refused
/// as a conflict, one already decided too.
/// For a `publish` node, `nonce` is the nonce of the plan the person saw
/// (`pending_review.publish.nonce`); the engine refuses a stale or missing
/// one for `publish`, and stamps a `skip` without one with the open plan's.
/// A regular run tool (not supervised): takes run_id directly. Posted
/// through the MCP channel ([`super::actions::mcp_channel`]): a person-only gate refuses
/// it, and a run step never decides for its own run tree.
#[allow(clippy::too_many_arguments)]
pub fn review_decide(
    root: &Path,
    run_id: &str,
    node: &str,
    decision: &str,
    note: &str,
    nonce: Option<&str>,
    request: Option<u64>,
    fields: &BTreeMap<String, Value>,
) -> Result<Value, ToolError> {
    review_decide_via(
        root,
        run_id,
        node,
        decision,
        note,
        nonce,
        request,
        super::actions::mcp_channel(),
        fields,
    )
}

/// [`review_decide`] through the channel the surface states (`apb review`
/// passes the terminal after its typed confirmation, else the CLI without
/// a terminal or a run step). `fields` are the values the person gave on a
/// gate with `fields` (people-in-the-loop D3): checked against the gate's
/// `fields` when posted, journaled `ReviewFields` when consumed.
#[allow(clippy::too_many_arguments)]
pub fn review_decide_via(
    root: &Path,
    run_id: &str,
    node: &str,
    decision: &str,
    note: &str,
    nonce: Option<&str>,
    request: Option<u64>,
    channel: apb_engine::decision_channel::DecisionChannel,
    fields: &BTreeMap<String, Value>,
) -> Result<Value, ToolError> {
    let run_dir = resolve_run_dir(root, run_id)?;
    let seq = apb_engine::review::post(
        &run_dir,
        apb_engine::review::DecisionPost {
            cmd: apb_engine::ReviewCommand {
                node: node.to_string(),
                decision: decision.to_string(),
                note: note.to_string(),
            },
            nonce: nonce.map(str::to_string),
            request,
            channel,
            fields: fields.clone(),
            // The MCP tool layer never carries an assertion; the dashboard
            // route posts through `DecisionPost.passkey` itself.
            passkey: None,
        },
    )?;
    Ok(json!({ "posted_seq": seq }))
}

/// Reports cycle progress for the run's currently executing node group. Posts
/// a `Control::Progress` command; drive stamps the node and appends the
/// `RunProgress` event (single-writer). Callable by the executing agent or the
/// supervisor.
pub fn run_progress_report(
    root: &Path,
    run_id: &str,
    done: u64,
    total: u64,
    label: Option<String>,
    node: Option<String>,
) -> Result<Value, ToolError> {
    let seq = post_supervisor_command(
        root,
        run_id,
        Control::Progress {
            done,
            total,
            label,
            node,
        },
    )?;
    Ok(json!({ "posted_seq": seq }))
}

#[cfg(test)]
mod progress_tests {
    use super::*;

    /// The `run_wait` instruction for a parked run: its waker resumes it at
    /// `pause.until` at the latest, an inbox wait as soon as an event
    /// arrives.
    #[test]
    fn run_wait_explains_a_park() {
        let tmp = tempfile::tempdir().unwrap();
        let run_dir = tmp.path().join(".apb/runs/r1");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(
            run_dir.join("playbook.yaml"),
            "schema: 2\nid: p\nname: p\nversion: 1.0.0\nnodes:\n  - { id: s, type: start }\n  - { id: pause, type: wait, wait_for: { type: timer, seconds: 60 }, timeout_seconds: 120 }\n  - { id: f, type: finish, outcome: success }\nedges:\n  - { from: s, to: pause }\n  - { from: pause, to: f }\n",
        )
        .unwrap();
        let until = apb_core::clock::now_ms() + 60_000;
        std::fs::write(
            run_dir.join("events.jsonl"),
            format!(
                "{{\"seq\":0,\"ts\":0,\"type\":\"run_started\",\"playbook\":\"p\",\"version\":\"1.0.0\"}}\n{{\"seq\":1,\"ts\":1,\"type\":\"run_paused\",\"reason\":\"wait (pause)\",\"by\":\"engine\",\"mode\":\"drain\",\"until\":{until},\"keep_lock\":true}}\n"
            ),
        )
        .unwrap();
        let view =
            std::sync::Arc::new(apb_engine::run_view::RunView::load(&run_dir, "r1").unwrap());
        let res = apb_engine::run_wait::RunWaitResult {
            reason: apb_engine::run_wait::WaitReason::Stopped,
            status: apb_engine::state::RunStatus::Paused,
            needs: None,
            driver_alive: Some(false),
            waited: std::time::Duration::ZERO,
            view,
        };
        let out = run_wait_result_as(tmp.path(), "r1", &res, ActionCaller::Host).unwrap();
        let instruction = out["instruction"].as_str().unwrap();
        assert!(
            instruction.contains("parked at a wait")
                && instruction.contains("pause.until at the latest")
                && instruction.contains("an inbox wait as soon as an event arrives")
                && instruction.contains("Call run_wait again"),
            "{instruction}"
        );
    }

    #[test]
    fn run_progress_report_posts_a_command() {
        let tmp = tempfile::tempdir().unwrap();
        let run_dir = tmp.path().join(".apb/runs/r1");
        std::fs::create_dir_all(&run_dir).unwrap();
        // minimal events + playbook so resolve_run_dir + run_status succeed
        std::fs::write(
            run_dir.join("events.jsonl"),
            "{\"seq\":0,\"ts\":0,\"type\":\"run_started\",\"playbook\":\"p\",\"version\":\"1.0.0\"}\n",
        )
        .unwrap();
        let out = run_progress_report(tmp.path(), "r1", 2, 5, Some("x".into()), None).unwrap();
        assert!(out.get("posted_seq").is_some());
        let control = std::fs::read_to_string(run_dir.join("control.jsonl")).unwrap();
        assert!(control.contains("\"cmd\":\"progress\""));
    }

    #[test]
    fn run_report_includes_duration_table() {
        let tmp = tempfile::tempdir().unwrap();
        let run_dir = tmp.path().join(".apb/runs/r1");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(run_dir.join("playbook.yaml"),
            "schema: 2\nid: p\nname: p\nversion: 1.0.0\ndefaults: { profile: x }\nnodes:\n  - { id: s, type: start }\n  - { id: a, type: agent_task, prompt: hi, expected_duration: 100 }\n  - { id: f, type: finish, outcome: success }\nedges:\n  - { from: s, to: a }\n  - { from: a, to: f }\n").unwrap();
        std::fs::write(run_dir.join("events.jsonl"),
            "{\"seq\":0,\"ts\":0,\"type\":\"run_started\",\"playbook\":\"p\",\"version\":\"1.0.0\"}\n{\"seq\":1,\"ts\":1000,\"type\":\"node_started\",\"node\":\"a\",\"attempt\":1}\n{\"seq\":2,\"ts\":6000,\"type\":\"node_finished\",\"node\":\"a\",\"status\":\"succeeded\",\"attempt\":1,\"output\":\"\"}\n").unwrap();
        let out = run_report(tmp.path(), "r1").unwrap();
        let table = out
            .get("duration_table")
            .and_then(|v| v.as_array())
            .unwrap();
        let a = table.iter().find(|e| e["node"] == "a").unwrap();
        assert_eq!(a["expected_seconds"], 100);
        assert_eq!(a["measured_seconds"], 5);
    }

    /// Issue #165 Part 4: `run_status` and `run_report` carry the decision
    /// totals as one compact object, and only when the run journaled one.
    #[test]
    fn run_status_and_report_carry_decisions_only_when_journaled() {
        let tmp = tempfile::tempdir().unwrap();
        let run_dir = tmp.path().join(".apb/runs/r1");
        std::fs::create_dir_all(&run_dir).unwrap();
        let start = "{\"seq\":0,\"ts\":0,\"type\":\"run_started\",\"playbook\":\"p\",\"version\":\"1.0.0\"}\n";
        std::fs::write(run_dir.join("events.jsonl"), start).unwrap();
        assert!(
            run_status(tmp.path(), "r1")
                .unwrap()
                .get("decisions")
                .is_none()
        );
        assert!(
            run_report(tmp.path(), "r1")
                .unwrap()
                .get("decisions")
                .is_none()
        );
        let decision = "{\"seq\":1,\"ts\":1,\"type\":\"decision_made\",\"use_site\":\"completion_check\",\"node\":\"a\",\"attempt\":1,\"provider\":\"main\",\"model\":\"m\",\"calibrated\":true,\"mode\":\"shadow\",\"answers\":{},\"would_change\":true,\"latency_ms\":200,\"cost_usd\":0.0001,\"cached\":false,\"error\":null}\n";
        std::fs::write(run_dir.join("events.jsonl"), format!("{start}{decision}")).unwrap();
        for out in [
            run_status(tmp.path(), "r1").unwrap(),
            run_report(tmp.path(), "r1").unwrap(),
        ] {
            let d = &out["decisions"];
            assert_eq!(d["decisions"], 1);
            assert_eq!(d["requests"], 1);
            assert_eq!(d["p50_latency_ms"], 200);
            assert_eq!(d["by_use"]["completion_check"]["shadow_would_change"], 1);
        }
    }

    /// The report shows the goal with each criterion's result (C1): before
    /// the run reached a finish node a checked criterion reads `pending`.
    #[test]
    fn run_report_includes_the_goal_with_pending_criteria() {
        let tmp = tempfile::tempdir().unwrap();
        let run_dir = tmp.path().join(".apb/runs/r1");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(
            run_dir.join("playbook.yaml"),
            "schema: 2\nid: p\nname: p\nversion: 1.0.0\ndefaults: { profile: x }\n\
             goal:\n  statement: \"the invoice is filed and sent for approval\"\n  \
             criteria:\n    - description: \"invoice appears in the tracking sheet\"\n      \
             check: { type: marker, marker: FILED }\n\
             nodes:\n  - { id: s, type: start }\n  - { id: a, type: agent_task, prompt: hi }\n  \
             - { id: f, type: finish, outcome: success }\n\
             edges:\n  - { from: s, to: a }\n  - { from: a, to: f }\n",
        )
        .unwrap();
        std::fs::write(
            run_dir.join("events.jsonl"),
            "{\"seq\":0,\"ts\":0,\"type\":\"run_started\",\"playbook\":\"p\",\"version\":\"1.0.0\"}\n",
        )
        .unwrap();
        let out = run_report(tmp.path(), "r1").unwrap();
        let goal = out.get("goal").expect("goal block must be present");
        assert_eq!(
            goal["statement"],
            "the invoice is filed and sent for approval"
        );
        assert_eq!(goal["checked"], false);
        let criteria = goal["criteria"].as_array().unwrap();
        assert_eq!(
            criteria[0]["description"],
            "invoice appears in the tracking sheet"
        );
        assert_eq!(criteria[0]["check"], "marker");
        assert_eq!(criteria[0]["status"], "pending");
    }

    /// The report carries the human outcome, run_status the notes block, and
    /// the listing the needs-a-look marker, all from one journaled finding.
    #[test]
    fn a_reported_finding_reaches_the_report_the_status_and_the_listing() {
        let tmp = tempfile::tempdir().unwrap();
        let run_dir = tmp.path().join(".apb/runs/r1");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(run_dir.join("playbook.yaml"),
            "schema: 2\nid: p\nname: p\nversion: 1.0.0\ndefaults: { profile: x }\nnodes:\n  - { id: s, type: start }\n  - { id: a, type: agent_task, prompt: hi }\n  - { id: f, type: finish, outcome: success }\nedges:\n  - { from: s, to: a }\n  - { from: a, to: f }\n").unwrap();
        std::fs::write(
            run_dir.join("events.jsonl"),
            concat!(
                r#"{"seq":0,"ts":0,"type":"run_started","playbook":"p","version":"1.0.0"}"#,
                "\n",
                r#"{"seq":1,"ts":1,"type":"node_started","node":"a","attempt":1}"#,
                "\n",
                r#"{"seq":2,"ts":2,"type":"attempt_notes","node":"a","attempt":1,"findings":[{"kind":"bug","location":"src/x.rs:3","evidence":"panics on empty input","why_not_fixed":"out of scope"}]}"#,
                "\n",
                r#"{"seq":3,"ts":3,"type":"node_finished","node":"a","status":"succeeded","attempt":1,"output":""}"#,
                "\n",
                r#"{"seq":4,"ts":4,"type":"run_finished","outcome":"succeeded"}"#,
                "\n",
            ),
        )
        .unwrap();
        let report = run_report(tmp.path(), "r1").unwrap();
        let outcome = &report["outcome"];
        assert_eq!(outcome["findings"][0]["location"], "src/x.rs:3");
        assert_eq!(outcome["unverified"][0]["kind"], "self_reported_node");
        assert_eq!(outcome["needs_look"]["reasons"], json!(["findings"]));
        let status = run_status(tmp.path(), "r1").unwrap();
        assert_eq!(status["notes"]["findings"][0]["kind"], "bug");
        assert!(status.get("baseline").is_none());
        let runs = runs_list(tmp.path()).unwrap();
        assert_eq!(runs[0]["needs_look"]["findings"], 1);
    }

    /// A playbook snapshot with no `goal` block emits no `goal` key at all,
    /// rather than a null or empty placeholder.
    #[test]
    fn run_report_omits_goal_when_playbook_has_none() {
        let tmp = tempfile::tempdir().unwrap();
        let run_dir = tmp.path().join(".apb/runs/r1");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(run_dir.join("playbook.yaml"),
            "schema: 2\nid: p\nname: p\nversion: 1.0.0\ndefaults: { profile: x }\nnodes:\n  - { id: s, type: start }\n  - { id: a, type: agent_task, prompt: hi }\n  - { id: f, type: finish, outcome: success }\nedges:\n  - { from: s, to: a }\n  - { from: a, to: f }\n").unwrap();
        std::fs::write(
            run_dir.join("events.jsonl"),
            "{\"seq\":0,\"ts\":0,\"type\":\"run_started\",\"playbook\":\"p\",\"version\":\"1.0.0\"}\n",
        )
        .unwrap();
        let out = run_report(tmp.path(), "r1").unwrap();
        assert!(out.get("goal").is_none());
    }

    /// Issue #42 finding 3: `run_status` must expose the terminal error for a
    /// failed run directly, rather than making an operator open events.jsonl
    /// by hand to find the `run_error` event.
    #[test]
    fn run_status_exposes_failure_reason_for_a_failed_run() {
        let tmp = tempfile::tempdir().unwrap();
        let run_dir = tmp.path().join(".apb/runs/r1");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(
            run_dir.join("events.jsonl"),
            concat!(
                r#"{"seq":0,"ts":0,"type":"run_started","playbook":"p","version":"1.0.0"}"#,
                "\n",
                r#"{"seq":1,"ts":1000,"type":"node_started","node":"a","attempt":1}"#,
                "\n",
                r#"{"seq":2,"ts":2000,"type":"node_finished","node":"a","status":"failed","attempt":1,"output":"boom"}"#,
                "\n",
                r#"{"seq":3,"ts":2500,"type":"run_error","node":"a","reason":"node `a` has no outgoing edge and is not finish"}"#,
                "\n",
                r#"{"seq":4,"ts":3000,"type":"run_finished","outcome":"failed"}"#,
                "\n",
            ),
        )
        .unwrap();
        let out = run_status(tmp.path(), "r1").unwrap();
        assert_eq!(out["run_status"], "failed");
        let reason = out["failure_reason"]
            .as_str()
            .expect("failure_reason must be a string for a failed run with a recorded RunError");
        assert!(reason.contains("no outgoing edge"));
        assert!(reason.contains("node `a`"));
    }

    /// Each isolated attempt reaches `run_status` with its level, backend,
    /// network and limits; a run without one carries no `isolation` key.
    #[test]
    fn run_status_lists_each_isolated_attempt() {
        let tmp = tempfile::tempdir().unwrap();
        let run_dir = tmp.path().join(".apb/runs/r1");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(
            run_dir.join("events.jsonl"),
            concat!(
                r#"{"seq":0,"ts":0,"type":"run_started","playbook":"p","version":"1.0.0"}"#,
                "\n",
                r#"{"seq":1,"ts":1,"type":"attempt_started","node":"a","attempt":1,"agent":"claude","isolation":{"level":"full","backend":"bwrap","bwrap_version":"0.11.0","network":"none","holds":["network.none"],"limits":["user.host_uid"],"view":[{"path":"~/.claude.json","access":"read_write"}]}}"#,
                "\n",
                r#"{"seq":2,"ts":2,"type":"attempt_started","node":"b","attempt":1,"agent":"claude"}"#,
                "\n",
            ),
        )
        .unwrap();
        let out = run_status(tmp.path(), "r1").unwrap();
        let rows = out["isolation"].as_array().expect("isolation rows");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["node"], "a");
        assert_eq!(rows[0]["isolation"]["backend"], "bwrap");
        assert_eq!(rows[0]["isolation"]["limits"][0], "user.host_uid");
        assert_eq!(rows[0]["isolation"]["view"][0]["access"], "read_write");

        std::fs::write(
            run_dir.join("events.jsonl"),
            concat!(
                r#"{"seq":0,"ts":0,"type":"run_started","playbook":"p","version":"1.0.0"}"#,
                "\n"
            ),
        )
        .unwrap();
        assert!(
            run_status(tmp.path(), "r1")
                .unwrap()
                .get("isolation")
                .is_none()
        );
    }

    /// The `run.previous_success` record reaches `run_status` with times
    /// and keys, never the snapshotted output values; a run whose
    /// definition does not read the namespace carries no key.
    #[test]
    fn run_status_lists_the_previous_success_without_values() {
        let tmp = tempfile::tempdir().unwrap();
        let run_dir = tmp.path().join(".apb/runs/r1");
        std::fs::create_dir_all(&run_dir).unwrap();
        let journal = |provenance: &str| {
            format!(
                "{}\n{provenance}\n",
                r#"{"seq":0,"ts":0,"type":"run_started","playbook":"p","version":"1.0.0"}"#
            )
        };
        std::fs::write(
            run_dir.join("events.jsonl"),
            journal(
                r#"{"seq":1,"ts":1,"type":"run_provenance","previous_success":{"run_id":"r0","started_at":"2026-11-06T07:00:00Z","outputs":{"nodes.a.output":"secret value"},"withheld":["nodes.b.output.y"]}}"#,
            ),
        )
        .unwrap();
        let out = run_status(tmp.path(), "r1").unwrap();
        assert_eq!(out["previous_success"]["run_id"], "r0");
        assert_eq!(
            out["previous_success"]["started_at"],
            "2026-11-06T07:00:00Z"
        );
        assert_eq!(
            out["previous_success"]["keys"],
            serde_json::json!(["nodes.a.output"])
        );
        assert_eq!(
            out["previous_success"]["withheld"],
            serde_json::json!(["nodes.b.output.y"])
        );
        let text = serde_json::to_string(&out["previous_success"]).unwrap();
        assert!(!text.contains("secret value"), "{text}");
        assert!(!text.contains("outputs"), "{text}");

        std::fs::write(
            run_dir.join("events.jsonl"),
            journal(r#"{"seq":1,"ts":1,"type":"run_provenance"}"#),
        )
        .unwrap();
        assert!(
            run_status(tmp.path(), "r1")
                .unwrap()
                .get("previous_success")
                .is_none()
        );
    }

    /// The limits a run journaled on `run_provenance` reach `run_status`; a
    /// run without any carries no `limits` key.
    #[test]
    fn run_status_lists_the_run_limits() {
        let tmp = tempfile::tempdir().unwrap();
        let run_dir = tmp.path().join(".apb/runs/r1");
        std::fs::create_dir_all(&run_dir).unwrap();
        let journal = |provenance: &str| {
            format!(
                "{}\n{provenance}\n",
                r#"{"seq":0,"ts":0,"type":"run_started","playbook":"p","version":"1.0.0"}"#
            )
        };
        std::fs::write(
            run_dir.join("events.jsonl"),
            journal(
                r#"{"seq":1,"ts":1,"type":"run_provenance","limits":[{"code":"same_agent_reviewer","detail":"the reviewer runs on the same agent"}]}"#,
            ),
        )
        .unwrap();
        let out = run_status(tmp.path(), "r1").unwrap();
        assert_eq!(out["limits"][0]["code"], "same_agent_reviewer");
        assert_eq!(
            out["limits"][0]["detail"],
            "the reviewer runs on the same agent"
        );

        std::fs::write(
            run_dir.join("events.jsonl"),
            journal(r#"{"seq":1,"ts":1,"type":"run_provenance"}"#),
        )
        .unwrap();
        assert!(
            run_status(tmp.path(), "r1")
                .unwrap()
                .get("limits")
                .is_none()
        );
    }

    /// `run_status` for a run whose `run.yaml` does not parse carries
    /// `config_error` as apb's fixed sentence (never the parser's quote
    /// of the value it choked on), next to the withheld text; a run with
    /// a readable config carries no `config_error`.
    #[test]
    fn run_status_names_a_config_error_and_keeps_the_text_withheld() {
        let tmp = tempfile::tempdir().unwrap();
        let run_dir = tmp.path().join(".apb/runs/r1");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(
            run_dir.join("events.jsonl"),
            concat!(
                r#"{"seq":0,"ts":0,"type":"run_started","playbook":"p","version":"1.0.0"}"#,
                "\n",
                r#"{"seq":1,"ts":1000,"type":"node_finished","node":"w","status":"succeeded","attempt":1,"output":"ok"}"#,
                "\n",
                r#"{"seq":2,"ts":2000,"type":"run_finished","outcome":"succeeded"}"#,
                "\n",
            ),
        )
        .unwrap();
        std::fs::write(run_dir.join("run.yaml"), "mode: guarded\n").unwrap();
        let out = run_status(tmp.path(), "r1").unwrap();
        let sentence = out["config_error"].as_str().unwrap();
        assert!(
            sentence.starts_with("run.yaml does not parse for this apb")
                && !sentence.contains("guarded"),
            "{sentence}"
        );
        assert_eq!(out["secrets_unresolved"], true);
        // The control: a readable config carries no error.
        std::fs::write(run_dir.join("run.yaml"), "params: {}\n").unwrap();
        let out = run_status(tmp.path(), "r1").unwrap();
        assert!(out.get("config_error").is_none());
        assert!(out.get("secrets_unresolved").is_none());
    }

    /// `failure_reason` stays absent (JSON `null`) for a run that is not
    /// failed - it must not appear on a succeeded/running/paused run.
    #[test]
    fn run_status_omits_failure_reason_for_a_succeeded_run() {
        let tmp = tempfile::tempdir().unwrap();
        let run_dir = tmp.path().join(".apb/runs/r1");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(
            run_dir.join("events.jsonl"),
            concat!(
                r#"{"seq":0,"ts":0,"type":"run_started","playbook":"p","version":"1.0.0"}"#,
                "\n",
                r#"{"seq":1,"ts":1000,"type":"run_finished","outcome":"succeeded"}"#,
                "\n",
            ),
        )
        .unwrap();
        let out = run_status(tmp.path(), "r1").unwrap();
        assert_eq!(out["run_status"], "succeeded");
        assert!(out["failure_reason"].is_null());
    }

    /// #85 finding 4: `runs_list` just wraps `list_runs`, so `driver_dead`
    /// arrives for free through `RunSummary`'s serde shape; this pins that it
    /// actually does - present and `true` for a dead-driver run, absent for a
    /// run with no drive claim at all.
    #[test]
    fn runs_list_serializes_driver_dead_and_omits_it_otherwise() {
        let tmp = tempfile::tempdir().unwrap();
        let runs_dir = tmp.path().join(".apb/runs");

        let healthy_dir = runs_dir.join("good-1");
        std::fs::create_dir_all(&healthy_dir).unwrap();
        std::fs::write(
            healthy_dir.join("events.jsonl"),
            concat!(
                r#"{"seq":0,"ts":1,"type":"run_started","playbook":"good","version":"1.0.0"}"#,
                "\n",
                r#"{"seq":1,"ts":2,"type":"run_finished","outcome":"succeeded"}"#,
                "\n",
            ),
        )
        .unwrap();

        // A pid that existed and is provably gone: spawn, wait, reap, reuse.
        let mut child = std::process::Command::new("sh")
            .arg("-c")
            .arg("exit 0")
            .spawn()
            .expect("spawn a throwaway child to borrow a pid from");
        let dead_pid = child.id();
        child.wait().expect("reap the throwaway child");

        let dead_dir = runs_dir.join("dead-1");
        std::fs::create_dir_all(&dead_dir).unwrap();
        std::fs::write(
            dead_dir.join("events.jsonl"),
            concat!(
                r#"{"seq":0,"ts":1,"type":"run_started","playbook":"dead","version":"1.0.0"}"#,
                "\n",
                r#"{"seq":1,"ts":2,"type":"node_started","node":"start","attempt":1}"#,
                "\n",
            ),
        )
        .unwrap();
        std::fs::write(dead_dir.join("driver.pid"), format!("{dead_pid}\n")).unwrap();

        let out = runs_list(tmp.path()).unwrap();
        let runs = out.as_array().expect("runs_list returns an array");
        let dead = runs
            .iter()
            .find(|r| r["run_id"] == "dead-1")
            .expect("dead-1 listed");
        assert_eq!(dead["driver_dead"], serde_json::json!(true));
        let good = runs
            .iter()
            .find(|r| r["run_id"] == "good-1")
            .expect("good-1 listed");
        assert!(
            good.get("driver_dead").is_none(),
            "a run with no drive claim at all must omit driver_dead, got: {good:?}"
        );
    }

    #[test]
    fn run_report_propagates_unreadable_events() {
        // B7: an unreadable/corrupt event log surfaces as an error, not an
        // empty duration table masquerading as "no measurements". The broken
        // line has a line after it: a broken LAST line is a line the driver is
        // still appending, which every read-only surface reads through.
        let tmp = tempfile::tempdir().unwrap();
        let run_dir = tmp.path().join(".apb/runs/r1");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(run_dir.join("playbook.yaml"),
            "schema: 2\nid: p\nname: p\nversion: 1.0.0\ndefaults: { profile: x }\nnodes:\n  - { id: s, type: start }\n  - { id: a, type: agent_task, prompt: hi, expected_duration: 100 }\n  - { id: f, type: finish, outcome: success }\nedges:\n  - { from: s, to: a }\n  - { from: a, to: f }\n").unwrap();
        std::fs::write(
            run_dir.join("events.jsonl"),
            concat!(
                "this is not json\n",
                r#"{"seq":1,"ts":2,"type":"run_finished","outcome":"succeeded"}"#,
                "\n",
            ),
        )
        .unwrap();
        let err = run_report(tmp.path(), "r1").unwrap_err();
        assert!(matches!(err, ToolError::Engine(_)), "got {err:?}");
    }
}
