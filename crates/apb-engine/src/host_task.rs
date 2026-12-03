//! Host tasks: the channel between a host-mode run and the host session that
//! executes its agent steps (host execution mode, 0.23.0).
//!
//! In host mode the drive spawns no agent CLI. Each agent attempt becomes a
//! host task under `runs/<id>/tasks/<task_id>/`:
//!
//! - `prompt.md`, `role.md`: the rendered prompt and the profile's role
//!   prompt, written by the drive;
//! - `task.json`: the rest of the task (node, attempt, workdir, skills, the
//!   outputs contract, the deadline, the model hint, the environment the step
//!   expects);
//! - `submission.json`: the host's reply, written once by a facade
//!   ([`submit`]: MCP `run_task_submit`, `apb tasks submit`);
//! - `output.md`: the reply text, written by the drive when it consumes the
//!   submission.
//!
//! Mirrors `question.rs`: only the drive writes `events.jsonl`
//! (`host_task_requested`, `host_task_submitted`); a facade only writes the
//! submission file, and the drive observes it from the attempt's poll loop.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::EngineError;
use crate::event::{Event, EventPayload};

pub mod hint;
pub(crate) use hint::describe as describe_hint;
pub use hint::{FallbackOf, HintSource};

/// The execution contract of every host task, as a string literal, so the
/// MCP tool descriptions can `concat!` it into their static text. Use
/// [`EXECUTION_CONTRACT`] everywhere else. This is the one place the
/// wording lives: the `needs_input` instruction, each pending task's
/// `execution_note`, `apb tasks` and the dashboard all render it from here.
#[macro_export]
macro_rules! host_task_contract {
    () => {
        "Execute this task in the current session with your own subagent tool, or do it yourself. \
Do not launch another agent CLI or process to run it (such as claude -p, codex exec, opencode run, gemini or a ZCode CLI), and never with permission-bypass flags. \
The profile's executor agent and model do not apply in host mode, and model_hint is advisory only: choose among the models your own subagent tool offers, use your session's model when none matches, and report the model actually used as run_task_submit model (apb tasks submit --model). \
Pass the prompt to your subagent by path (tell it to read prompt_path, and role_path as its role) instead of copying it. \
Bounded decisions inside the task (choose, rank, filter, map, yes/no) may be asked of the configured decision providers with `apb decide` or the MCP tool `decision_ask`; that is not running the task elsewhere. \
Problems the subagent saw and did not fix, and what a person should check, go in run_task_submit findings and warnings (apb tasks submit --notes); they are reported only and never change the result."
    };
}

/// How the host executes a host task: in its own session, never through an
/// external agent CLI, with `model_hint` as advice only. Every surface that
/// hands a task to the host carries this text verbatim.
pub const EXECUTION_CONTRACT: &str = crate::host_task_contract!();

/// The duty of the agent that drives a run when the run ends failed, as a
/// string literal, so the MCP tool descriptions can `concat!` it into their
/// static text. Use [`DRIVER_REPAIR_CONTRACT`] everywhere else: the
/// `run_wait` instruction of a failed run and `apb wait` print it.
#[macro_export]
macro_rules! driver_repair_contract {
    () => {
        "When a run you drive ends failed, repairing it is your job: read repair and failure_reason, find the cause from the node's output, then patch the playbook with playbook_update and run it again with continued_from, or re-run the node (or a step of repair.fed_by) with run_resume from_node when the definition need not change. When the cause is in apb itself, report it as docs/FEEDBACK-LOOP.md says. Ask the person only for decisions that are theirs: trust of a changed script, consent, a budget."
    };
}

/// The driver's duty when a run it drives ends failed (see
/// [`driver_repair_contract!`]).
pub const DRIVER_REPAIR_CONTRACT: &str = crate::driver_repair_contract!();

/// The directory under a run that holds its host tasks.
pub const TASKS_DIR: &str = "tasks";
const PROMPT_FILE: &str = "prompt.md";
const ROLE_FILE: &str = "role.md";
const TASK_FILE: &str = "task.json";
const SUBMISSION_FILE: &str = "submission.json";
const OUTPUT_FILE: &str = "output.md";

/// What the host reports for a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubmitStatus {
    /// The subagent finished the task; its reply is the attempt's output.
    Succeeded,
    /// The subagent could not do the task; the attempt fails and the normal
    /// retry and fallback policy applies.
    Failed,
    /// The subagent needs input from the person: `output` is the question.
    /// The run parks on it like on an interactive question.
    Blocked,
}

impl SubmitStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            SubmitStatus::Succeeded => "succeeded",
            SubmitStatus::Failed => "failed",
            SubmitStatus::Blocked => "blocked",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "succeeded" | "success" => Some(SubmitStatus::Succeeded),
            "failed" | "failure" => Some(SubmitStatus::Failed),
            "blocked" => Some(SubmitStatus::Blocked),
            _ => None,
        }
    }
}

/// Token usage as a host reports it. Recorded on `attempt_finished` with
/// `source: reported`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SubmittedUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}

impl SubmittedUsage {
    pub fn to_agent_usage(&self) -> apb_core::agent_output::AgentUsage {
        apb_core::agent_output::AgentUsage {
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cache_read_tokens: self.cache_read_tokens,
            cache_write_tokens: self.cache_write_tokens,
            cost_usd: self.cost_usd.filter(|c| *c > 0.0),
            source: apb_core::agent_output::UsageSource::Reported,
            cost_basis: Default::default(),
            priced_from: None,
        }
    }
}

/// `tasks/<id>/task.json`: everything about a task except its prompt texts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskRecord {
    pub task_id: String,
    pub node: String,
    pub attempt: u32,
    pub workdir: String,
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outputs: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_hint: Option<String>,
    /// The chain step the task runs: the label of `model_hint`. Read
    /// leniently: a shape a newer apb wrote reads as absent instead of
    /// hiding the whole task.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::event::lenient_option"
    )]
    pub hint_source: Option<HintSource>,
    /// What closed the previous chain step, for a later step's first task.
    /// Read leniently like `hint_source`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::event::lenient_option"
    )]
    pub fallback_of: Option<FallbackOf>,
    /// Environment the step expects, as the engine would have set it for a
    /// CLI attempt (`APB_RUN_DIR`, `APB_NODE_ID`, `APB_STATUS_FILE`): the
    /// host sets them for its subagent so `apb connector call` and the status
    /// file work the same way.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub requested_ts: u64,
}

/// `tasks/<id>/submission.json`: the host's reply, written exactly once.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Submission {
    pub task_id: String,
    pub status: SubmitStatus,
    #[serde(default)]
    pub output: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<SubmittedUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// `host` for an MCP session, `cli` for `apb tasks submit`.
    pub submitted_by: String,
    /// The MCP client name of the submitting session, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
    /// The model the host reports it ran the task on, when it says so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The findings the host reported for the subagent, sanitized
    /// (`apb_core::run_notes`); merged into the attempt's status file.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<apb_core::run_notes::Finding>,
    /// The warnings the host reported, sanitized.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<apb_core::run_notes::NoteWarning>,
    /// Findings and warnings the sanitizer dropped, and why: the attempt's
    /// `attempt_notes` counts them with the status file's own.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub notes_dropped: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes_dropped_reasons: Vec<String>,
    #[serde(default)]
    pub submitted_ts: u64,
}

/// A task waiting for the host, with its prompt texts inline: what
/// `run_wait`, `run_status`, `apb tasks` and the dashboard show.
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PendingHostTask {
    /// The run the task belongs to: the run itself, or a sub-playbook child
    /// run it started (a child inherits its parent's host). Submit with this
    /// id or the parent's.
    pub run_id: String,
    pub task_id: String,
    pub node: String,
    pub attempt: u32,
    /// The task for the subagent: the rendered node prompt, the report
    /// contract included.
    pub prompt: String,
    /// The subagent's system context (the profile's role prompt), when the
    /// profile has one.
    pub role_prompt: Option<String>,
    /// The absolute path of `prompt`'s file (`tasks/<id>/prompt.md`): a host
    /// tells its subagent to read it instead of copying the text (issue
    /// #193).
    pub prompt_path: String,
    /// The absolute path of `role_prompt`'s file, when the profile has one.
    pub role_path: Option<String>,
    /// Paths of the skills the subagent should load.
    pub skills: Vec<String>,
    /// The directory the subagent works in.
    pub workdir: String,
    /// The node's declared `outputs` contract, if any.
    #[cfg_attr(feature = "ts", ts(type = "unknown"))]
    pub outputs: Option<serde_json::Value>,
    /// Wall-clock milliseconds by which the task must be submitted.
    pub deadline: Option<u64>,
    /// The model the profile declares for this chain step (a fallback
    /// entry or a routed tier): a hint, not a measured fact. The host picks
    /// its own model; the profile's own executor gives no hint.
    pub model_hint: Option<String>,
    /// Which chain step the task runs (`primary`, `fallback`, `tier`):
    /// the label of `model_hint`. `None` for an older run's task.
    pub hint_source: Option<HintSource>,
    /// For the first task of a later chain step: the attempt that closed
    /// the previous step and how (`failed`, `expired`, ...).
    pub fallback_of: Option<FallbackOf>,
    /// `model_hint`, `hint_source` and `fallback_of` as one English line,
    /// framed as advice, e.g. `advisory: model hint M (fallback 1 of 1
    /// declared by profile P after attempt 1 failed; the host picks its own
    /// model)`.
    pub hint_note: Option<String>,
    /// How the host executes the task: [`EXECUTION_CONTRACT`], the same on
    /// every task, so a host that reads only the task still sees it.
    pub execution_note: String,
    /// Environment variables to set for the subagent.
    pub env: BTreeMap<String, String>,
    /// Milliseconds since epoch when the task was requested.
    pub requested_at: u64,
    /// Why the prompt texts, their paths and `env` are empty: a read-only
    /// server never returns a host task's prompt (`read_only`). Absent on a
    /// task delivered whole.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub prompt_withheld: Option<String>,
    /// The other nodes whose latest execution before the task was requested
    /// ended `failed` or `timed_out`, node and status only: a task is
    /// handed over unredacted, so no output text. Absent when none failed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(as = "Option<Vec<FailedBefore>>", optional))]
    pub failed_before: Vec<FailedBefore>,
    /// [`FAILURE_NOTE`] whenever `failed_before` is not empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub failure_note: Option<String>,
}

/// A node that failed before a host task was requested
/// ([`PendingHostTask::failed_before`]).
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedBefore {
    pub node: String,
    /// `failed` or `timed_out`.
    pub status: String,
}

/// What a host task with earlier failures says about them.
pub const FAILURE_NOTE: &str = "Earlier nodes of this run failed (failed_before), and the run went on because the playbook routes those failures. Do the task as asked and do not report a failed node as passed.";

/// The nodes other than `node` whose latest `node_finished` before `seq`
/// (the task's `host_task_requested`) is `failed` or `timed_out`, in the
/// order they last finished.
fn failed_before(events: &[Event], node: &str, seq: u64) -> Vec<FailedBefore> {
    let mut latest: Vec<(String, String)> = Vec::new();
    for e in events.iter().take_while(|e| e.seq < seq) {
        if let EventPayload::NodeFinished {
            node: n, status, ..
        } = &e.payload
            && n != node
        {
            latest.retain(|(m, _)| m != n);
            latest.push((n.clone(), status.clone()));
        }
    }
    latest
        .into_iter()
        .filter(|(_, status)| matches!(status.as_str(), "failed" | "timed_out"))
        .map(|(node, status)| FailedBefore { node, status })
        .collect()
}

impl PendingHostTask {
    /// The task without its prompt: the prompt and role texts, their paths
    /// and the environment emptied, `prompt_withheld` set to `why`. The
    /// id, node, attempt, deadline and contract stay.
    pub fn withhold_prompt(&mut self, why: &str) {
        self.prompt.clear();
        self.role_prompt = None;
        self.prompt_path.clear();
        self.role_path = None;
        self.env.clear();
        self.prompt_withheld = Some(why.to_string());
    }
}

fn tasks_root(run_dir: &Path) -> PathBuf {
    run_dir.join(TASKS_DIR)
}

/// The directory of one task.
pub fn task_dir(run_dir: &Path, task_id: &str) -> PathBuf {
    tasks_root(run_dir).join(task_id)
}

/// A task id is a single safe path segment of `[A-Za-z0-9_.-]`.
pub fn is_valid_task_id(task_id: &str) -> bool {
    !task_id.is_empty()
        && task_id.len() <= 200
        && apb_core::registry::is_safe_segment(task_id)
        && task_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// The path of a task file relative to the run directory (the `*_ref`
/// fields of the journal).
pub fn relative_ref(task_id: &str, file: &str) -> String {
    format!("{TASKS_DIR}/{task_id}/{file}")
}

pub fn prompt_ref(task_id: &str) -> String {
    relative_ref(task_id, PROMPT_FILE)
}

pub fn role_ref(task_id: &str) -> String {
    relative_ref(task_id, ROLE_FILE)
}

pub fn output_ref(task_id: &str) -> String {
    relative_ref(task_id, OUTPUT_FILE)
}

/// Allocates a fresh task id `<node>-<n>` for `node`, claiming its directory
/// atomically (`create_dir` fails on an existing one), so concurrent branches
/// never share an id.
pub(crate) fn allocate(run_dir: &Path, node: &str) -> Result<String, EngineError> {
    let root = tasks_root(run_dir);
    apb_core::fsutil::create_dir_under(run_dir, &root)?;
    let stem: String = node
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let stem = if stem.is_empty() { "task".into() } else { stem };
    for n in 1..100_000u32 {
        let id = format!("{stem}-{n}");
        match std::fs::create_dir(root.join(&id)) {
            Ok(()) => return Ok(id),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(EngineError::Invalid(format!(
        "no free host task id for node `{node}`"
    )))
}

/// Writes a task's files. The directory already exists (see [`allocate`]).
pub(crate) fn write_task(
    run_dir: &Path,
    record: &TaskRecord,
    prompt: &str,
    role: Option<&str>,
) -> Result<(), EngineError> {
    let dir = task_dir(run_dir, &record.task_id);
    apb_core::fsutil::create_dir_under(run_dir, &dir)?;
    apb_core::fsutil::atomic_write_private(&dir.join(PROMPT_FILE), prompt.as_bytes())?;
    if let Some(role) = role.filter(|r| !r.trim().is_empty()) {
        apb_core::fsutil::atomic_write_private(&dir.join(ROLE_FILE), role.as_bytes())?;
    }
    let json = serde_json::to_vec_pretty(record).map_err(|e| EngineError::Yaml(e.to_string()))?;
    apb_core::fsutil::atomic_write_private(&dir.join(TASK_FILE), &json)?;
    Ok(())
}

/// Writes the reply text the drive consumed (`output_ref`).
pub(crate) fn write_output(run_dir: &Path, task_id: &str, text: &str) -> Result<(), EngineError> {
    apb_core::fsutil::atomic_write_private(
        &task_dir(run_dir, task_id).join(OUTPUT_FILE),
        text.as_bytes(),
    )?;
    Ok(())
}

pub fn read_record(run_dir: &Path, task_id: &str) -> Option<TaskRecord> {
    let raw = std::fs::read(task_dir(run_dir, task_id).join(TASK_FILE)).ok()?;
    serde_json::from_slice(&raw).ok()
}

pub fn read_prompt(run_dir: &Path, task_id: &str) -> Option<String> {
    std::fs::read_to_string(task_dir(run_dir, task_id).join(PROMPT_FILE)).ok()
}

pub fn read_role(run_dir: &Path, task_id: &str) -> Option<String> {
    std::fs::read_to_string(task_dir(run_dir, task_id).join(ROLE_FILE)).ok()
}

/// The host's submission for a task, if one was written.
pub fn read_submission(run_dir: &Path, task_id: &str) -> Option<Submission> {
    let raw = std::fs::read(task_dir(run_dir, task_id).join(SUBMISSION_FILE)).ok()?;
    serde_json::from_slice(&raw).ok()
}

/// Task ids the journal requested and has not closed, latest request per id,
/// in request order. A task is closed by its `host_task_submitted`.
fn open_requests(events: &[Event]) -> Vec<(String, String)> {
    let mut order: Vec<(String, String)> = Vec::new();
    for e in events {
        match &e.payload {
            EventPayload::HostTaskRequested { task_id, node, .. } => {
                order.retain(|(t, _)| t != task_id);
                order.push((task_id.clone(), node.clone()));
            }
            EventPayload::HostTaskSubmitted { task_id, .. } => {
                order.retain(|(t, _)| t != task_id);
            }
            // A run that ended leaves nothing for the host to do.
            EventPayload::RunFinished { .. } | EventPayload::RunAborted { .. } => order.clear(),
            _ => {}
        }
    }
    order
}

/// Every task the host still has to execute: requested, not closed in the
/// journal, and not yet submitted (a submission the drive has not consumed
/// yet is no longer the host's work), in request order, followed by those of
/// the sub-playbook child runs the run started (depth first).
pub fn pending_tasks(run_dir: &Path, events: &[Event]) -> Vec<PendingHostTask> {
    let mut visited = std::collections::BTreeSet::new();
    if let Some(name) = run_dir.file_name() {
        visited.insert(name.to_string_lossy().into_owned());
    }
    let mut out = Vec::new();
    collect_pending(run_dir, events, 0, &mut visited, &mut out);
    out
}

/// How deep sub-playbook nesting is followed. The engine's own nesting cap
/// is far below this; it only bounds a corrupted journal.
const MAX_CHILD_DEPTH: usize = 32;

/// [`pending_tasks`] of one run and its children, each run once: a journal
/// whose `child_run_started` names an ancestor (or itself) is not followed
/// again.
fn collect_pending(
    run_dir: &Path,
    events: &[Event],
    depth: usize,
    visited: &mut std::collections::BTreeSet<String>,
    out: &mut Vec<PendingHostTask>,
) {
    out.extend(own_pending(run_dir, events));
    if depth >= MAX_CHILD_DEPTH {
        return;
    }
    let Some(runs) = run_dir.parent() else {
        return;
    };
    for child in child_runs(events) {
        if !apb_core::registry::is_safe_segment(&child) || !visited.insert(child.clone()) {
            continue;
        }
        let child_dir = runs.join(&child);
        if let Ok(child_events) = crate::event::read_all_lossy_tail(&child_dir) {
            collect_pending(&child_dir, &child_events, depth + 1, visited, out);
        }
    }
}

fn own_pending(run_dir: &Path, events: &[Event]) -> Vec<PendingHostTask> {
    open_requests(events)
        .into_iter()
        .filter(|(task_id, _)| is_valid_task_id(task_id))
        .filter(|(task_id, _)| !task_dir(run_dir, task_id).join(SUBMISSION_FILE).exists())
        .filter_map(|(task_id, _)| pending_task(run_dir, events, &task_id))
        .collect()
}

/// A task's deadline as a reader sees it at `now_ms` (issue #200): the
/// recorded deadline moved later by the time the run spent paused since the
/// task opened. A pause freezes the task's clock; it never expires the task.
pub fn shifted_deadline_ms(record: &TaskRecord, events: &[Event], now_ms: u128) -> Option<u64> {
    let paused =
        crate::pause::paused_ms_between(events, u128::from(record.requested_ts), now_ms, now_ms);
    record
        .deadline_ms
        .map(|d| d.saturating_add(u64::try_from(paused).unwrap_or(u64::MAX)))
}

/// What is left at `now_ms` of a `timeout` for a task opened at
/// `requested_ts`: the timeout minus the time the run was active since then,
/// so paused time does not count (issue #200).
pub(crate) fn remaining_timeout(
    timeout: std::time::Duration,
    requested_ts: u64,
    events: &[Event],
    now_ms: u128,
) -> std::time::Duration {
    let active = crate::pause::active_elapsed_ms(events, u128::from(requested_ts), now_ms, now_ms);
    timeout.saturating_sub(std::time::Duration::from_millis(
        u64::try_from(active).unwrap_or(u64::MAX),
    ))
}

/// The sub-playbook runs `events` started, oldest first, each once.
fn child_runs(events: &[Event]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for e in events {
        if let EventPayload::ChildRunStarted { run_id, .. } = &e.payload
            && !out.contains(run_id)
        {
            out.push(run_id.clone());
        }
    }
    out
}

fn pending_task(run_dir: &Path, events: &[Event], task_id: &str) -> Option<PendingHostTask> {
    let record = read_record(run_dir, task_id)?;
    let deadline = shifted_deadline_ms(&record, events, apb_core::clock::now_ms());
    let prompt = read_prompt(run_dir, task_id)?;
    let role_prompt = read_role(run_dir, task_id);
    let dir = task_dir(run_dir, task_id);
    let dir = std::path::absolute(&dir).unwrap_or(dir);
    let path_of = |file: &str| dir.join(file).to_string_lossy().into_owned();
    let requested_seq = events
        .iter()
        .rev()
        .find(|e| {
            matches!(&e.payload, EventPayload::HostTaskRequested { task_id: t, .. } if t == task_id)
        })
        .map_or(u64::MAX, |e| e.seq);
    let failed_before = failed_before(events, &record.node, requested_seq);
    Some(PendingHostTask {
        failure_note: (!failed_before.is_empty()).then(|| FAILURE_NOTE.to_string()),
        failed_before,
        run_id: run_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        task_id: record.task_id,
        node: record.node,
        attempt: record.attempt,
        prompt,
        prompt_path: path_of(PROMPT_FILE),
        role_path: role_prompt.as_ref().map(|_| path_of(ROLE_FILE)),
        role_prompt,
        skills: record.skills,
        workdir: record.workdir,
        outputs: record.outputs,
        deadline,
        hint_note: describe_hint(
            record.model_hint.as_deref(),
            record.hint_source.as_ref(),
            record.fallback_of.as_ref(),
        ),
        execution_note: EXECUTION_CONTRACT.to_string(),
        model_hint: record.model_hint,
        hint_source: record.hint_source,
        fallback_of: record.fallback_of,
        env: record.env,
        requested_at: record.requested_ts,
        prompt_withheld: None,
    })
}

/// What a successful [`submit`] returns.
#[derive(Debug, Clone, Serialize)]
pub struct SubmitReceipt {
    pub task_id: String,
    pub node: String,
    pub status: SubmitStatus,
    /// Findings and warnings of this submission dropped as malformed
    /// (`apb_core::run_notes`). It counts this submission alone: entries
    /// past the per-attempt cap once they join the subagent's own are
    /// dropped when the attempt is journaled, and counted there.
    pub notes_dropped: u32,
    /// Why they were dropped, at most `apb_core::run_notes::MAX_REASONS`.
    pub notes_dropped_reasons: Vec<String>,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// A host's reply to a task, as a facade receives it.
#[derive(Debug, Clone)]
pub struct SubmitRequest {
    pub task_id: String,
    pub status: SubmitStatus,
    pub output: String,
    pub usage: Option<SubmittedUsage>,
    pub note: Option<String>,
    pub submitted_by: String,
    pub client: Option<String>,
    /// The model the host ran the task on, when it reports it.
    pub model: Option<String>,
    /// Problems the subagent saw and did not fix (a JSON list of findings).
    pub findings: Option<serde_json::Value>,
    /// What a person should check (a JSON list of warnings).
    pub warnings: Option<serde_json::Value>,
}

/// The longest model name a submission may report, in characters.
const MODEL_MAX_CHARS: usize = 128;

/// A host-reported model name as journaled: trimmed, blank as none, cut to
/// [`MODEL_MAX_CHARS`]; a control character is refused (it would reach a
/// terminal through `apb tasks` and the journal views).
fn reported_model(model: Option<String>) -> Result<Option<String>, EngineError> {
    let Some(m) = model else { return Ok(None) };
    let m = m.trim();
    if m.chars().any(char::is_control) {
        return Err(EngineError::Invalid(
            "`model` must not contain control characters".into(),
        ));
    }
    Ok((!m.is_empty()).then(|| m.chars().take(MODEL_MAX_CHARS).collect()))
}

/// Records a host's reply to a pending task of the run in `run_dir`. Every
/// facade (MCP `run_task_submit`, `apb tasks submit`, the web API) goes
/// through here. Refuses a task that is not pending (unknown, already
/// submitted, closed by the engine, or of a finished run) and a `blocked`
/// reply without a question. The file is published with a no-clobber link,
/// so two racing submissions cannot both land.
pub fn submit(run_dir: &Path, req: SubmitRequest) -> Result<SubmitReceipt, EngineError> {
    if !is_valid_task_id(&req.task_id) {
        return Err(EngineError::NotFound(format!(
            "host task `{}`",
            req.task_id
        )));
    }
    let events = crate::event::read_all(run_dir)?;
    let open = open_requests(&events);
    let Some((_, node)) = open.iter().find(|(t, _)| *t == req.task_id) else {
        return Err(EngineError::NotFound(format!(
            "host task `{}` is not pending on this run (unknown, already submitted, or closed)",
            req.task_id
        )));
    };
    if req.status == SubmitStatus::Blocked && req.output.trim().is_empty() {
        return Err(EngineError::Invalid(
            "a blocked submission needs the question for the person in `output`".into(),
        ));
    }
    let notes = apb_core::run_notes::sanitize(
        &req.findings.unwrap_or_default(),
        &req.warnings.unwrap_or_default(),
    );
    let submission = Submission {
        findings: notes.notes.findings,
        warnings: notes.notes.warnings,
        notes_dropped: notes.dropped,
        notes_dropped_reasons: notes.reasons.clone(),
        task_id: req.task_id.clone(),
        status: req.status,
        output: req.output,
        usage: req.usage,
        note: req.note.filter(|n| !n.trim().is_empty()),
        submitted_by: req.submitted_by,
        client: req.client.filter(|c| !c.trim().is_empty()),
        model: reported_model(req.model)?,
        submitted_ts: apb_core::clock::now_ms() as u64,
    };
    let dir = task_dir(run_dir, &req.task_id);
    let bytes =
        serde_json::to_vec_pretty(&submission).map_err(|e| EngineError::Yaml(e.to_string()))?;
    let tmp = dir.join(format!(".submission.tmp-{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    apb_core::fsutil::atomic_write_private(&tmp, &bytes)?;
    let published = std::fs::hard_link(&tmp, dir.join(SUBMISSION_FILE));
    let _ = std::fs::remove_file(&tmp);
    match published {
        Ok(()) => Ok(SubmitReceipt {
            task_id: req.task_id,
            node: node.clone(),
            status: req.status,
            notes_dropped: notes.dropped,
            notes_dropped_reasons: notes.reasons,
        }),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(EngineError::Conflict(
            format!("host task `{}` was already submitted", req.task_id),
        )),
        Err(e) => Err(e.into()),
    }
}

/// [`submit`] for a run addressed by id under a project root. The task may
/// belong to the run or to one of its sub-playbook child runs, which is what
/// `pending_tasks` of the parent lists.
pub fn submit_to_run(
    root: &Path,
    run_id: &str,
    req: SubmitRequest,
) -> Result<SubmitReceipt, EngineError> {
    let run_dir = run_dir_of(root, run_id)?;
    let events = crate::event::read_all_lossy_tail(&run_dir)?;
    // Task ids are unique only within one run: a parent and a child run may
    // both have a pending `build-1`. Through the parent's id that is
    // ambiguous, so the caller has to name the run.
    let owners: Vec<String> = pending_tasks(&run_dir, &events)
        .into_iter()
        .filter(|t| t.task_id == req.task_id)
        .map(|t| t.run_id)
        .collect();
    if owners.len() > 1 {
        return Err(EngineError::Conflict(format!(
            "host task `{}` is pending on more than one run ({}); submit with the run id of the one you mean",
            req.task_id,
            owners.join(", ")
        )));
    }
    match owners.into_iter().next() {
        Some(owner) if owner != run_id => submit(&run_dir_of(root, &owner)?, req),
        _ => submit(&run_dir, req),
    }
}

/// The pending tasks of a run addressed by id under a project root.
pub fn pending_for_run(root: &Path, run_id: &str) -> Result<Vec<PendingHostTask>, EngineError> {
    let run_dir = run_dir_of(root, run_id)?;
    let events = crate::event::read_all_lossy_tail(&run_dir)?;
    Ok(pending_tasks(&run_dir, &events))
}

fn run_dir_of(root: &Path, run_id: &str) -> Result<PathBuf, EngineError> {
    if !apb_core::registry::is_safe_segment(run_id) {
        return Err(EngineError::NotFound(format!("run `{run_id}`")));
    }
    let run_dir = root.join(".apb/runs").join(run_id);
    if !run_dir.is_dir() {
        return Err(EngineError::NotFound(format!("run `{run_id}`")));
    }
    Ok(run_dir)
}

/// What a resume finds open for a node: the task it adopts and the others it
/// closes as `superseded`.
#[derive(Debug, Default)]
pub(crate) struct Adoption {
    pub adopted: Option<TaskRecord>,
    pub superseded: Vec<String>,
}

/// The open tasks of `node` a previous drive requested and never closed (the
/// driver died while it waited). A resume adopts one instead of requesting a
/// new one, whatever its prompt (a resumed attempt's prompt may differ: an
/// interruption note, a new status-file path), so the host keeps seeing the
/// same task. It adopts the latest one the host already submitted, so that
/// reply is consumed rather than lost, else the latest one; every other open
/// task of the node is superseded.
pub(crate) fn adoptable(run_dir: &Path, events: &[Event], node: &str) -> Adoption {
    let open: Vec<String> = open_requests(events)
        .into_iter()
        .filter(|(t, n)| n == node && is_valid_task_id(t))
        .map(|(t, _)| t)
        .collect();
    let submitted = open
        .iter()
        .rev()
        .find(|t| task_dir(run_dir, t).join(SUBMISSION_FILE).exists());
    let chosen = submitted
        .or_else(|| {
            open.iter()
                .rev()
                .find(|t| read_record(run_dir, t).is_some())
        })
        .cloned();
    let adopted = chosen.as_deref().and_then(|t| read_record(run_dir, t));
    let superseded = open
        .into_iter()
        .filter(|t| Some(t) != chosen.as_ref())
        .collect();
    Adoption {
        adopted,
        superseded,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: &str, node: &str) -> TaskRecord {
        TaskRecord {
            task_id: id.into(),
            node: node.into(),
            attempt: 1,
            workdir: "/w".into(),
            skills: vec![],
            outputs: None,
            deadline_ms: None,
            model_hint: None,
            hint_source: None,
            fallback_of: None,
            env: BTreeMap::new(),
            requested_ts: 1,
        }
    }

    fn requested(seq: u64, id: &str, node: &str) -> Event {
        Event {
            seq,
            ts: 1,
            payload: EventPayload::HostTaskRequested {
                task_id: id.into(),
                node: node.into(),
                attempt: 1,
                prompt_ref: prompt_ref(id),
                role_prompt_ref: None,
                skills: vec![],
                workdir: "/w".into(),
                outputs: None,
                deadline_ms: None,
                model_hint: None,
                hint_source: None,
                fallback_of: None,
                hint_note: None,
            },
        }
    }

    /// The contract keeps its load-bearing rules and stays short enough to
    /// be read (two to five sentences, house prose rules).
    #[test]
    fn the_execution_contract_forbids_external_agent_clis() {
        for phrase in [
            "in the current session with your own subagent tool",
            "Do not launch another agent CLI or process",
            "claude -p",
            "permission-bypass flags",
            "executor agent and model do not apply in host mode",
            "model_hint is advisory only",
            "your session's model",
            "run_task_submit model",
            "apb tasks submit --model",
            // Issue #193: prompt by reference and sanctioned decision calls.
            "by path",
            "prompt_path",
            "`apb decide`",
            "`decision_ask`",
            "that is not running the task elsewhere",
            "run_task_submit findings and warnings",
        ] {
            assert!(
                EXECUTION_CONTRACT.contains(phrase),
                "the contract lost `{phrase}`"
            );
        }
        let sentences = EXECUTION_CONTRACT.matches(". ").count() + 1;
        assert!((2..=6).contains(&sentences), "{sentences} sentences");
        assert!(!EXECUTION_CONTRACT.contains(['\u{2014}', '!', '\n']));
    }

    /// The pending task `id` of node `node`, requested after `before`.
    fn pending_after(before: Vec<EventPayload>, after: Vec<EventPayload>) -> PendingHostTask {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path();
        let id = allocate(run, "report").unwrap();
        write_task(run, &record(&id, "report"), "do it", None).unwrap();
        let mut events: Vec<Event> = before
            .into_iter()
            .enumerate()
            .map(|(i, payload)| Event {
                seq: i as u64,
                ts: 1,
                payload,
            })
            .collect();
        events.push(requested(events.len() as u64, &id, "report"));
        for payload in after {
            events.push(Event {
                seq: events.len() as u64,
                ts: 1,
                payload,
            });
        }
        pending_tasks(run, &events).remove(0)
    }

    fn finished(node: &str, status: &str) -> EventPayload {
        EventPayload::node_finished(node, status, 1, "token sk-very-secret-output")
    }

    #[test]
    fn a_pending_task_names_the_failures_before_it() {
        let task = pending_after(
            vec![
                finished("lint", "failed"),
                finished("build", "timed_out"),
                finished("lint", "failed"),
                finished("ok", "succeeded"),
            ],
            vec![],
        );
        assert_eq!(
            task.failed_before,
            vec![
                FailedBefore {
                    node: "build".into(),
                    status: "timed_out".into()
                },
                FailedBefore {
                    node: "lint".into(),
                    status: "failed".into()
                },
            ]
        );
        assert_eq!(task.failure_note.as_deref(), Some(FAILURE_NOTE));
        // A failure a later success replaced is not named.
        let task = pending_after(
            vec![finished("lint", "failed"), finished("lint", "succeeded")],
            vec![],
        );
        assert!(task.failed_before.is_empty());
    }

    #[test]
    fn a_pending_task_without_earlier_failures_has_no_failed_before() {
        let task = pending_after(vec![finished("plan", "succeeded")], vec![]);
        assert!(task.failed_before.is_empty());
        assert_eq!(task.failure_note, None);
        let json = serde_json::to_value(&task).unwrap();
        assert!(json.get("failed_before").is_none(), "{json}");
        assert!(json.get("failure_note").is_none(), "{json}");
    }

    #[test]
    fn a_failure_after_the_request_is_not_named() {
        let task = pending_after(vec![], vec![finished("sibling", "failed")]);
        assert!(task.failed_before.is_empty());
        // Nor the task's own node.
        let task = pending_after(vec![finished("report", "failed")], vec![]);
        assert!(task.failed_before.is_empty());
    }

    #[test]
    fn failed_before_carries_no_output_text() {
        let task = pending_after(vec![finished("lint", "failed")], vec![]);
        let json = serde_json::to_string(&task.failed_before).unwrap();
        assert_eq!(json, r#"[{"node":"lint","status":"failed"}]"#);
        assert!(
            !serde_json::to_string(&task)
                .unwrap()
                .contains("sk-very-secret")
        );
    }

    #[test]
    fn allocate_hands_out_distinct_ids_per_node() {
        let dir = tempfile::tempdir().unwrap();
        let a = allocate(dir.path(), "build").unwrap();
        let b = allocate(dir.path(), "build").unwrap();
        assert_eq!((a.as_str(), b.as_str()), ("build-1", "build-2"));
        assert!(is_valid_task_id(&a));
        assert!(!is_valid_task_id("../x"));
    }

    #[test]
    fn a_pending_task_disappears_once_submitted_and_a_second_submit_conflicts() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path();
        let id = allocate(run, "plan").unwrap();
        write_task(
            run,
            &record(&id, "plan"),
            "do it",
            Some("you are a planner"),
        )
        .unwrap();
        let events = vec![requested(1, &id, "plan")];
        let pending = pending_tasks(run, &events);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].prompt, "do it");
        assert_eq!(pending[0].role_prompt.as_deref(), Some("you are a planner"));
        // `submit` reads the journal from disk.
        let mut log = crate::event::EventLog::open(run).unwrap();
        log.append(events[0].payload.clone()).unwrap();
        let req = SubmitRequest {
            task_id: id.clone(),
            status: SubmitStatus::Succeeded,
            output: "done".into(),
            usage: None,
            note: None,
            submitted_by: "host".into(),
            client: Some("test-host".into()),
            model: None,
            findings: None,
            warnings: None,
        };
        submit(run, req.clone()).unwrap();
        assert!(pending_tasks(run, &events).is_empty());
        let again = submit(run, req).unwrap_err();
        assert!(matches!(again, EngineError::Conflict(_)), "{again}");
        assert_eq!(read_submission(run, &id).unwrap().output, "done");
    }

    #[test]
    fn submit_refuses_unknown_tasks_and_blocked_without_a_question() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path();
        let id = allocate(run, "plan").unwrap();
        write_task(run, &record(&id, "plan"), "p", None).unwrap();
        let mut log = crate::event::EventLog::open(run).unwrap();
        log.append(requested(1, &id, "plan").payload).unwrap();
        let mut req = SubmitRequest {
            task_id: "plan-9".into(),
            status: SubmitStatus::Succeeded,
            output: "x".into(),
            usage: None,
            note: None,
            submitted_by: "host".into(),
            client: None,
            model: None,
            findings: None,
            warnings: None,
        };
        assert!(matches!(
            submit(run, req.clone()),
            Err(EngineError::NotFound(_))
        ));
        req.task_id = id;
        req.status = SubmitStatus::Blocked;
        req.output = "  ".into();
        assert!(matches!(submit(run, req), Err(EngineError::Invalid(_))));
    }

    #[test]
    fn a_closed_or_finished_task_is_not_pending() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path();
        let id = allocate(run, "plan").unwrap();
        write_task(run, &record(&id, "plan"), "p", None).unwrap();
        let closed = vec![
            requested(1, &id, "plan"),
            Event {
                seq: 2,
                ts: 2,
                payload: EventPayload::HostTaskSubmitted {
                    task_id: id.clone(),
                    status: "expired".into(),
                    output_ref: None,
                    usage: None,
                    submitted_by: "engine".into(),
                    client: None,
                    note: None,
                    model: None,
                },
            },
        ];
        assert!(pending_tasks(run, &closed).is_empty());
        let finished = vec![
            requested(1, &id, "plan"),
            Event {
                seq: 2,
                ts: 2,
                payload: EventPayload::RunFinished {
                    outcome: "failed".into(),
                },
            },
        ];
        assert!(pending_tasks(run, &finished).is_empty());
    }

    #[test]
    fn adoptable_takes_the_node_s_latest_open_task_whatever_its_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path();
        let a = allocate(run, "plan").unwrap();
        write_task(run, &record(&a, "plan"), "first prompt", None).unwrap();
        let b = allocate(run, "plan").unwrap();
        write_task(run, &record(&b, "plan"), "second prompt", None).unwrap();
        let events = vec![requested(1, &a, "plan"), requested(2, &b, "plan")];
        let found = adoptable(run, &events, "plan");
        assert_eq!(found.adopted.map(|r| r.task_id), Some(b.clone()));
        assert_eq!(found.superseded, vec![a.clone()]);
        assert!(adoptable(run, &events, "build").adopted.is_none());
        // A task the host already submitted wins, so its reply is used.
        std::fs::write(task_dir(run, &a).join(SUBMISSION_FILE), "{}").unwrap();
        let found = adoptable(run, &events, "plan");
        assert_eq!(found.adopted.map(|r| r.task_id), Some(a));
        assert_eq!(found.superseded, vec![b]);
    }

    /// A run directory `.apb/runs/<id>` under `root` with one requested task
    /// per `(task_id, node)` and, optionally, a started child run.
    fn seed_run(root: &Path, id: &str, tasks: &[(&str, &str)], child: Option<&str>) -> PathBuf {
        let run = root.join(".apb/runs").join(id);
        std::fs::create_dir_all(&run).unwrap();
        let mut log = crate::event::EventLog::open(&run).unwrap();
        if let Some(child) = child {
            log.append(EventPayload::ChildRunStarted {
                node_id: "sub".into(),
                run_id: child.into(),
            })
            .unwrap();
        }
        for (task_id, node) in tasks {
            std::fs::create_dir_all(task_dir(&run, task_id)).unwrap();
            write_task(&run, &record(task_id, node), "p", None).unwrap();
            log.append(requested(1, task_id, node).payload).unwrap();
        }
        run
    }

    #[test]
    fn a_task_id_pending_on_the_parent_and_a_child_is_refused_through_the_parent() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        seed_run(root, "parent", &[("build-1", "build")], Some("child"));
        let child = seed_run(root, "child", &[("build-1", "build")], None);
        let req = SubmitRequest {
            task_id: "build-1".into(),
            status: SubmitStatus::Succeeded,
            output: "done".into(),
            usage: None,
            note: None,
            submitted_by: "host".into(),
            client: None,
            model: None,
            findings: None,
            warnings: None,
        };
        let err = submit_to_run(root, "parent", req.clone()).unwrap_err();
        match err {
            EngineError::Conflict(msg) => {
                assert!(msg.contains("parent") && msg.contains("child"), "{msg}")
            }
            other => panic!("expected a conflict, got {other}"),
        }
        assert!(read_submission(&child, "build-1").is_none());
        // Naming the child run is unambiguous.
        submit_to_run(root, "child", req.clone()).unwrap();
        assert_eq!(read_submission(&child, "build-1").unwrap().output, "done");
        // With the child's task submitted, the parent id is unambiguous again.
        submit_to_run(root, "parent", req).unwrap();
    }

    #[test]
    fn pending_tasks_survives_a_child_run_cycle() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // a -> b -> a, and b names itself too.
        let a = seed_run(root, "a", &[("x-1", "x")], Some("b"));
        let b = seed_run(root, "b", &[("y-1", "y")], Some("a"));
        crate::event::EventLog::open(&b)
            .unwrap()
            .append(EventPayload::ChildRunStarted {
                node_id: "sub".into(),
                run_id: "b".into(),
            })
            .unwrap();
        let events = crate::event::read_all(&a).unwrap();
        let ids: Vec<(String, String)> = pending_tasks(&a, &events)
            .into_iter()
            .map(|t| (t.run_id, t.task_id))
            .collect();
        assert_eq!(
            ids,
            vec![
                ("a".to_string(), "x-1".to_string()),
                ("b".to_string(), "y-1".to_string())
            ]
        );
    }

    #[test]
    fn a_reported_model_is_trimmed_capped_and_refused_with_control_characters() {
        assert_eq!(reported_model(None).unwrap(), None);
        assert_eq!(reported_model(Some("   ".into())).unwrap(), None);
        assert_eq!(
            reported_model(Some("  opus  ".into())).unwrap().as_deref(),
            Some("opus")
        );
        let long = reported_model(Some("x".repeat(300))).unwrap().unwrap();
        assert_eq!(long.chars().count(), MODEL_MAX_CHARS);
        assert!(matches!(
            reported_model(Some("op\u{1b}[31mus".into())),
            Err(EngineError::Invalid(_))
        ));
    }

    #[test]
    fn a_task_with_a_hint_label_from_a_newer_apb_stays_pending() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path();
        let id = allocate(run, "plan").unwrap();
        write_task(run, &record(&id, "plan"), "do it", None).unwrap();
        // Rewrite task.json the way a newer apb might: an unknown kind and a
        // reshaped fallback_of.
        let path = task_dir(run, &id).join(TASK_FILE);
        let mut v: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        v["hint_source"] = serde_json::json!({ "kind": "x" });
        v["fallback_of"] = serde_json::json!({ "attempt": "one" });
        std::fs::write(&path, serde_json::to_vec(&v).unwrap()).unwrap();
        let pending = pending_tasks(run, &[requested(1, &id, "plan")]);
        assert_eq!(pending.len(), 1, "the task must not vanish");
        assert_eq!(pending[0].hint_source, None);
        assert_eq!(pending[0].fallback_of, None);
    }

    fn at(ts: u128, payload: EventPayload) -> Event {
        Event {
            seq: ts as u64,
            ts,
            payload,
        }
    }

    /// Issue #200 (AC3): a task opened at 1 000 with a 60 s timeout, then a
    /// two-hour pause. The listed deadline moves by the pause, and what is
    /// left of the timeout ignores it, so the task does not expire.
    #[test]
    fn a_pause_freezes_a_host_task_deadline() {
        let hour: u128 = 3_600_000;
        let mut r = record("t-1", "a");
        r.requested_ts = 1_000;
        r.deadline_ms = Some(61_000);
        let events = vec![
            at(11_000, crate::pause::engine_paused("x")),
            at(11_000 + 2 * hour, EventPayload::resumed("a", None, false)),
        ];
        let now = 21_000 + 2 * hour;
        assert_eq!(
            shifted_deadline_ms(&r, &events, now),
            Some(61_000 + 2 * hour as u64)
        );
        // 20 s of active time since the opening: 40 s are left.
        assert_eq!(
            remaining_timeout(std::time::Duration::from_secs(60), 1_000, &events, now),
            std::time::Duration::from_secs(40)
        );
        // While still paused, the deadline keeps moving with the clock.
        let open = vec![at(11_000, crate::pause::engine_paused("x"))];
        assert_eq!(
            shifted_deadline_ms(&r, &open, 11_000 + hour),
            Some(61_000 + hour as u64)
        );
        // Without a pause nothing moves.
        assert_eq!(shifted_deadline_ms(&r, &[], now), Some(61_000));
    }
}
