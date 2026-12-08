use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use apb_core::config::{GlobalConfig, Interaction, SoulDelivery};
use apb_core::migration::validate_migration;
use apb_core::profile_store::{self, PlaybookOrigin};
use apb_core::registry::{Registry, is_safe_segment};
use apb_core::schema::{NodeKind, Outcome, Playbook, WaitFor};
use apb_core::store::ResolvedPlaybook;
use apb_core::validate::{Severity, ValidationContext, validate};
use apb_core::versioning::{current, promote_policy};
use serde::Serialize;

use crate::adapter::{AgentAdapter, AgentTask, ErrorClass, adapter_for};
use crate::context::{build_context, build_context_for_render, build_terminal_context, render};
use crate::control::{Control, read_control_after, read_control_cursor, write_control_cursor};
use crate::error::EngineError;
use crate::event::{Event, EventLog, EventPayload, ProfileProvenance, WakeTrigger, read_all};
use crate::inspect::{should_declare_lost, supervisor_silence_ms, write_supervisor_session};
use crate::manifest::{ManifestProfile, ManifestSkill, RunExecutionManifest};
use crate::parallel::{self, JoinReadiness};
use crate::question::{
    post_answer_if_unanswered, post_question, read_answers_after, read_questions_after,
};
use crate::review::read_reviews_after;
use crate::run_config::{
    CacheRunMode, RunConfig, copy_scripts, read_run_config, snapshot_playbook, write_run_config,
};
use crate::signals::read_signals_after;
use crate::state::{NodeStatus, RunState, RunStatus};
use crate::workdir::{acquire_handover_within, acquire_queued_tree, acquire_tree};

/// Run mode: autonomous (as in phases 1-3, behavior unchanged) or supervised
/// (the engine stops on a wake event and waits for a command). Defined in
/// `run_config` because it is persisted with the run, re-exported here where
/// every caller expects to find it.
pub use crate::run_config::RunMode;

pub(crate) mod approval;
mod attempt_memory;
mod attempt_notes;
mod baseline;
pub(crate) mod batch_class;
pub(crate) mod budget_gate;
mod cache;
mod continuation;
mod control_apply;
mod deadline;
pub mod deferred;
mod dispatch;
mod entry;
mod evidence;
mod finish_answer;
mod finish_hooks;
mod fork;
mod goal;
mod handoff;
use crate::inbox_wait;
pub(crate) mod wait_park;
// host execution mode (0.23.0)
mod host;
mod journal;
mod judge;
mod list;
mod listing;
mod live;
mod node;
mod node_workdir;
// The read-only check's tree comparison (a leaf the node execution, the
// write scope and the proof share); declared here so no module has to go
// through `node` to reach it.
mod outcome;
mod owed_failure;
mod patch;
mod pipeline;
pub(crate) mod prepare;
mod protect;
pub(crate) mod prove;
pub(crate) mod provenance;
mod publish;
mod quota_probe;
pub(crate) mod read_only;
mod rebind;
mod result;
mod resume;
mod review_gate;
mod revive;
mod run_ref;
mod skills_copy;
pub(crate) mod stall_exit;
mod status_file;
mod stop_context;
mod supervisor;
mod transcript;
mod unattended;
mod worktree;
pub(crate) mod write_scope;

pub(crate) use crate::run_origin::parent_run_origin;
pub(crate) use control_apply::{ControlScan, scan_control};
pub use deadline::DEADLINE_REASON;
use deadline::DeadlineWatch;
pub(crate) use entry::Prepared;
use entry::reap_dead_attempts;
pub use entry::{
    PreparedRun, RunOptions, drive_prepared, drive_run_from_dir, post_supervisor_command,
    prepare_supervised_background, run, run_background, run_background_resolved, run_cancel,
    run_resolved, start_detached, start_detached_resolved,
};
pub(crate) use journal::{
    Journal, attempt_started_count, current_visit_start_seq, last_attempt_session,
    node_finished_count, node_has_unanswered_channel_question, node_primary_invocation,
    node_started_count, question_active_ms, question_answered_count, question_asked_count,
    questions_answered_before_seq, questions_asked_before_seq, review_open_count, wait_active_ms,
    wait_ended_count, wait_signalled_count, wait_started_count,
};
pub use listing::{RunFilter, RunListing, RunSummary, list_runs, list_runs_filtered};
pub(crate) use live::{observe_live_channels, tick_live_observation};
use node::*;
pub use outcome::RunResult;
pub(crate) use outcome::{AttemptOutcome, ExecOptions, LiveContext, NodeCtx, ResumeContext};
use patch::*;
use pipeline::{BatchSlots, feeds_ready_any, pipeline_member, reoffer_joins};
use prepare::*;
pub use prepare::{run_scenario, run_scenario_of};
pub(crate) use quota_probe::{ProbeRun, run_quota_probe};
use rebind::*;
pub(crate) use resume::resume_detached_held;
pub use resume::{
    PAUSE_SUPERSEDED, RELEASE_SUPERSEDED, RESUME_SUPERSEDED, ResumeRequest, RetryNow,
    record_run_error, resume, resume_by, resume_detached, resume_detached_by, resume_detached_req,
    resume_detached_with, resume_held, resume_pause, resume_req, resume_secret_preflight,
    resume_with,
};
pub(crate) use resume::{
    ResumeChoice, build_reprompt_override, check_environment_drift, resume_decision, resume_inner,
};
pub use resume::{ResumeDecision, ResumeReason, StartMode, lifecycle_seq, plan_resume};
use revive::{reoffer_revived_joins, restore_revived_frontier};
pub use run_ref::{playbook_ref_of, run_dir_of, run_playbook_ref, run_profile_origin};
use supervisor::*;
pub use supervisor::{SUPERVISOR_BILLING_HOLD, SupervisorSpawn, spawn_supervisor_agent};

/// A one-line, machine-facing detail extracted from a failed node's last
/// output, for the `RunError` reason. Empty output (a bare spawn or timeout
/// failure with no body) collapses to `empty`, a fixed phrase, so the reason
/// never renders a dangling `()`.
fn failure_detail(out: &str, empty: &str) -> String {
    let trimmed = out.trim();
    if trimmed.is_empty() {
        return empty.to_string();
    }
    let first_line = trimmed.lines().next().unwrap_or(trimmed);
    let capped: String = first_line.chars().take(200).collect();
    capped
}

/// Whether the latest attempt of `node` ended with `read_only_violated`:
/// such a failure is final, and no recovery path may run the node again.
pub(crate) fn last_attempt_read_only_violated(events: &[Event], node: &str) -> bool {
    events
        .iter()
        .rev()
        .find_map(|e| match &e.payload {
            EventPayload::AttemptStarted { node: n, .. } if n == node => Some(false),
            EventPayload::ReadOnlyViolated { node: n, .. } if n == node => Some(true),
            _ => None,
        })
        .unwrap_or(false)
}

/// Journals the hop `defaults.on_failure: <node>` just took, as the traversal it
/// is (spec 2026-08-05, Task 4).
///
/// The policy pushes its handler onto the frontier without consulting any
/// declared edge, so before this the journal recorded nothing: a driver that died
/// right after taking the route rebuilt a frontier
/// ([`parallel::pending_heads`]) that had forgotten the handler entirely. The
/// alternative was to re-derive the failure-policy predicate inside that pure
/// reconstruction, which would duplicate a rule that must not drift. Journaling
/// the route makes it visible to the ONE definition of "which way did this node
/// go" (`parallel::routed_targets`) for free, and `via_policy` keeps the record
/// honest about there being no such edge.
fn journal_policy_route(log: &mut EventLog, from: &str, to: &str) -> Result<(), EngineError> {
    log.append(EventPayload::hop(from, to, true, false, Vec::new()))?;
    Ok(())
}

/// Ends the run on a failure nothing takes (spec 2026-07-26, and the failure
/// gate rule): the node reported a failure, no outgoing edge takes it and no
/// `defaults.on_failure` handler applies, whether the policy is `route` (the
/// default) or `stop`.
///
/// The reason is the node's own output rather than an engine phrase: what the
/// run report has to explain is what the node said, not that an edge is
/// missing.
///
/// Frontier heads that will now never run are journaled as cancelled, the way a
/// winning `any` join cancels its siblings; otherwise the run report leaves them
/// looking pending forever.
fn stop_on_unhandled_failure(
    log: &mut EventLog,
    node: &str,
    output: &str,
    frontier: &mut Vec<String>,
) -> Result<RunStatus, EngineError> {
    stop_with_reason(log, node, failure_detail(output, "no output"), frontier)
}

/// Writes the routing record of `node`, whose failure stops the run before
/// `advance_frontier` would write it, so "why it did not run" reads an
/// observed `failure_held` for an edge the failure held.
fn record_stopped_route(log: &EventLog, playbook: &Playbook, node: &str, state: &RunState) {
    let evaluation = parallel::evaluate_live_route(playbook, node, state);
    crate::diagnostics::route::record_decision(log, playbook, node, state, &evaluation);
}

/// Why a run stops at `node`, which ended `status` with `output` and from
/// which no edge can be taken: its decision (a review) or its status, and
/// the addresses of its bounded edges whose cap is spent and that could
/// have routed that decision or status (the edges a person most likely
/// expected to take); an edge for another decision or status is not
/// named.
fn dead_end_reason(
    playbook: &Playbook,
    node: &str,
    status: NodeStatus,
    output: &str,
    state: &RunState,
) -> String {
    let review = matches!(
        playbook.node(node).map(|n| &n.kind),
        Some(NodeKind::HumanReview { .. })
    );
    // A gate with fields outputs one JSON object; the dead-end message
    // names the decision word, not the JSON.
    let fielded = matches!(
        playbook.node(node).map(|n| &n.kind),
        Some(NodeKind::HumanReview { fields, .. }) if !fields.is_empty()
    );
    let word = if fielded {
        state
            .reviews
            .get(node)
            .map(|d| d.decision.as_str())
            .unwrap_or(output)
    } else {
        output
    };
    let ended = if review {
        format!("decision `{word}`")
    } else {
        format!("status `{}`", status.as_str())
    };
    // Whether `e` could have been taken for this outcome but for its cap.
    let could_route = |e: &apb_core::schema::Edge| match &e.condition {
        Some(apb_core::schema::EdgeCondition::ReviewStatus { equals }) => review && equals == word,
        Some(apb_core::schema::EdgeCondition::NodeStatus { node: n, equals }) if n == node => {
            match equals {
                apb_core::schema::StatusEq::Success => status == NodeStatus::Succeeded,
                apb_core::schema::StatusEq::Failure => {
                    matches!(status, NodeStatus::Failed | NodeStatus::TimedOut)
                }
                apb_core::schema::StatusEq::Stalled => {
                    status == NodeStatus::Failed && state.stalled.contains(node)
                }
            }
        }
        _ => true,
    };
    let exhausted: Vec<String> = playbook
        .edges
        .iter()
        .enumerate()
        .filter(|(_, e)| {
            e.from == node
                && could_route(e)
                && e.max_traversals.is_some_and(|cap| {
                    state
                        .edge_counts
                        .get(&(e.from.clone(), e.to.clone()))
                        .copied()
                        .unwrap_or(0)
                        >= cap
                })
        })
        .filter_map(|(i, _)| apb_core::edge_address::rendered_at(playbook, i))
        .collect();
    let mut reason = format!("no edge can be taken from `{node}`: {ended}");
    if !exhausted.is_empty() {
        reason.push_str(&format!("; exhausted: {}", exhausted.join(", ")));
    }
    reason
}

/// The approval check of `node` as the drive admits a new visit
/// ([`approval::check_before`]): `None` for a node without
/// `requires_approval`, for a visit already open (a resume, a gate spin)
/// and for a delayed retry that continues its execution: those passed the
/// check when they were admitted, and `node::execute_node_kind` checks
/// them again as their execution begins. A publish node is checked by
/// its own arm before every plan (`publish::step`): it journals
/// `node_started` only when it finishes, so a check here would run on
/// every look while its consent is awaited and could settle the node with
/// its request still open.
fn approval_gate(
    run_dir: &Path,
    playbook: &Playbook,
    node: &apb_core::schema::Node,
    state: &RunState,
) -> Result<Option<crate::approval::ApprovalFailure>, EngineError> {
    if node.requires_approval.is_none()
        || matches!(node.kind, NodeKind::Publish { .. })
        || state.deferred.contains_key(node.id.as_str())
    {
        return Ok(None);
    }
    let events = read_all(run_dir)?;
    if journal::node_started_count(&events, &node.id)
        > journal::node_finished_count(&events, &node.id)
    {
        return Ok(None);
    }
    Ok(approval::check_before(run_dir, playbook, node, &events).err())
}

/// Whether an unattended run fails at this pilot gate: `fail` declared, or
/// `continue` with a slice item that needs a look (an engine decision to
/// go on past a bad slice would undo what the pilot proves).
fn pilot_unattended_fails(gate: &list::pilot::PilotGate) -> bool {
    gate.spec.unattended == apb_core::list::PilotUnattended::Fail
        || gate.fold.pilot_needs_look() > 0
}

/// [`stop_on_unhandled_failure`] with its reason given verbatim.
fn stop_with_reason(
    log: &mut EventLog,
    node: &str,
    reason: String,
    frontier: &mut Vec<String>,
) -> Result<RunStatus, EngineError> {
    for pending in std::mem::take(frontier) {
        log.append(EventPayload::NodeStarted {
            node: pending.clone(),
            attempt: 1,
        })?;
        log.append(EventPayload::node_finished(
            pending,
            "cancelled",
            1,
            "cancelled",
        ))?;
    }
    deferred::cancel_open(log)?;
    log.append(EventPayload::RunError {
        node: Some(node.to_string()),
        reason,
    })?;
    if let Some(run_dir) = log.run_dir() {
        finish_hooks::finish_hooks(log, &run_dir, false);
    }
    log.append(EventPayload::RunFinished {
        outcome: "failed".into(),
    })?;
    Ok(RunStatus::Failed)
}

/// Ends an unattended run failed at `node`: a visit it left open is closed
/// first, then the unhandled-failure stop applies (no failure route).
fn unattended_stop(
    log: &mut EventLog,
    run_dir: &Path,
    node: &str,
    reason: String,
    frontier: &mut Vec<String>,
) -> Result<RunStatus, EngineError> {
    unattended::close_open(log, run_dir, node, &reason)?;
    stop_with_reason(log, node, reason, frontier)
}

/// The one write-off shape shared by both admission-time stop checks in the
/// batch loop below (`run_cancel` and `cancel_now`): every member of `chunk`
/// gets a `NodeStarted` immediately followed by a `NodeFinished` with
/// `status: "cancelled"` and `output: "cancelled"`, and the same pair is
/// recorded into `batch_results` so the batch tail's own bookkeeping sees it.
/// `"cancelled"` output text matches what a member killed mid-flight writes,
/// so both paths render the same `{{nodes.<id>.output}}`, and the paired
/// start is what `cache::verify_connector_calls`, `journal::current_visit_start_seq`,
/// `progress::node_durations_seconds` and the interactive re-entry guard all
/// assume a finish is preceded by.
fn write_off_cancelled(
    log: &mut EventLog,
    batch_results: &mut Vec<(String, NodeStatus, String)>,
    chunk: &[String],
) -> Result<(), EngineError> {
    for n in chunk {
        log.append(EventPayload::NodeStarted {
            node: n.clone(),
            attempt: 1,
        })?;
        log.append(EventPayload::node_finished(
            n.clone(),
            NodeStatus::Cancelled.as_str(),
            1,
            "cancelled",
        ))?;
        batch_results.push((n.clone(), NodeStatus::Cancelled, "cancelled".into()));
    }
    Ok(())
}

/// The minimal generated closing message a finish-with-prompt falls back to
/// when its answer-composition agent fails (issue #42 finding 5). The run's
/// substantive work is already done and its declared outcome stands; this is
/// only the cosmetic closing text, so a fixed, machine-facing note that points
/// at the journal is enough. English (machine-facing field), no em-dash or
/// exclamation per the repo convention.
fn fallback_finish_answer(node: &str) -> String {
    format!(
        "Run complete. The automated closing summary for finish node `{node}` \
         could not be composed; see the run events for the composition failure \
         and the full run context."
    )
}

/// See [`apb_core::schema::MAX_SUBPLAYBOOK_DEPTH`].
pub const MAX_SUBPLAYBOOK_DEPTH: usize = apb_core::schema::MAX_SUBPLAYBOOK_DEPTH;

/// See [`apb_core::schema::DEFAULT_MAX_PARALLEL`].
pub const DEFAULT_MAX_PARALLEL: usize = apb_core::schema::DEFAULT_MAX_PARALLEL;

/// The shared execution loop: advances the run from `start_node` to a finish node,
/// a pause, or exhausting the step limit. Used by both `run` and `resume`.
///
/// A thin wrapper over [`drive_inner`], which does the actual work and still
/// returns `Err` for every scheduler/prepare-refusal fault it hits (no
/// matching outgoing edge, an exceeded step budget, a stalled resume, a
/// sub-playbook that failed to resolve or prepare, an ordinary I/O fault
/// reading or writing the journal/control file). Before this wrapper, that
/// `Err` propagated straight to the caller: two callers (`run`, `run_resolved`)
/// have no fallback at all, so the run was simply left `running` forever with
/// no terminal event; the callers that DO have a fallback (`drive_prepared`,
/// `drive_run_from_dir`) appended a bare `run_finished(failed)` with no
/// explanation. Diagnosing either shape required reading engine source
/// (issue #42 finding 3). This wrapper appends the verbatim reason as a
/// `RunError` event and the terminal `run_finished(failed)` itself, then
/// returns `Ok` - so every caller, old and new alike, sees a normal terminal
/// result with the reason already in the journal and in `RunState::fold`'s
/// `failure_reason`.
#[allow(clippy::too_many_arguments)]
fn drive(
    playbook: Playbook,
    run_dir: &Path,
    root: &Path,
    log: &mut EventLog,
    cfg: &RunConfig,
    start_node: String,
    start_mode: StartMode,
    run_id: String,
    mode: RunMode,
    lock: &mut Option<crate::workdir::WorkdirGuard>,
) -> Result<RunResult, EngineError> {
    // Every drive (a start, a resume, a continued run) passes here: a run
    // directory an older apb left readable beyond its owner is narrowed
    // before the run goes on (`crate::run_perms`).
    crate::run_perms::narrow(run_dir);
    // Unattended mode comes from the write-once manifest, whatever the run
    // config this drive was handed says (see `unattended::mode`).
    let mut cfg = cfg.clone();
    cfg.unattended = unattended::mode(run_dir, &cfg);
    let cfg = &cfg;
    let run_id_for_failure = run_id.clone();
    let result = drive_inner(
        playbook, run_dir, root, log, cfg, start_node, start_mode, run_id, mode, lock,
    );
    // The drive's last word on the run: a pause, its end or its failure is
    // news to a person who subscribed (see `crate::notify`).
    // A send that sweep could not make waits for a sweep no driver runs
    // any more: the notify waker retries it.
    let notify_after = || {
        crate::notify::send::Notifier::new(root, run_dir, &run_id_for_failure).sweep_now();
        if crate::notify::retry::retry_ahead(root, run_dir, &run_id_for_failure) {
            crate::waker::spawn_notify_waker(root, &run_id_for_failure);
        }
    };
    match result {
        // A released run frees its lock and arms its waker first: a
        // retry-now or a resume that comes in meanwhile does not wait for
        // the sweep. Two sweeps of one journal never send twice (each send
        // is decided in the send ledger under the journal lock).
        Ok(r) if r.outcome == RunStatus::Running => {
            crate::pause::request::after_release(root, run_dir, &r.run_id, lock);
            notify_after();
            Ok(r)
        }
        Ok(r) => {
            // The last sweep runs while this is still the run's one driver:
            // once the lock is released and the waker armed, a resume may
            // start another that reads the same journal.
            notify_after();
            // A succeeded run with a pending follow-up leaves a detached
            // waker behind; a paused run holds no driver (issue #200): keep
            // its lock when the pause asked for it, and leave a waker for
            // `until`.
            if r.outcome == RunStatus::Succeeded
                && let Err(e) = crate::follow_up::arm(root, run_dir, &r.run_id)
            {
                eprintln!("apb: could not arm the run's follow-up: {e}");
            }
            if r.outcome == RunStatus::Paused {
                crate::pause::request::after_pause(root, run_dir, &r.run_id, lock);
            }
            Ok(r)
        }
        Err(e) => {
            // Best effort: the run directory may itself be in a bad state
            // (the same disk fault that failed the drive loop could also fail
            // this append) - never let a failure to explain shadow the fact
            // that the run failed. `node: None` here: `drive_inner`'s error
            // messages already name the node inline where one is known (`node
            // `x` has no outgoing edge...`), and there is no single local
            // variable that reliably holds "the node that was executing" at
            // every one of its `?` call sites.
            let _ = log.append(EventPayload::RunError {
                node: None,
                reason: e.to_string(),
            });
            let _ = deferred::cancel_open(log);
            finish_hooks::finish_hooks(log, run_dir, false);
            let _ = log.append(EventPayload::RunFinished {
                outcome: "failed".into(),
            });
            notify_after();
            Ok(RunResult {
                run_id: run_id_for_failure,
                outcome: RunStatus::Failed,
            })
        }
    }
}

/// The engine's own pause of an attempt (a quota). A scenario run cannot
/// wait for it: it is due at once, journaled paused and resumed by the
/// engine, and the drive goes on (the node runs again, so a run of quota
/// failures still ends at the engine's own limit of pauses). Returns
/// whether it was taken in-process; otherwise it is posted as an engine
/// pause, as in every real run.
fn engine_pause(
    run_dir: &Path,
    node: &str,
    pause: crate::pause::PauseRequest,
    append: &mut dyn FnMut(EventPayload) -> Result<(), EngineError>,
) -> Result<bool, EngineError> {
    if !crate::scenario::session::is_scenario(run_dir) {
        journal::post_engine_pause(run_dir, pause)?;
        return Ok(false);
    }
    append(EventPayload::RunPaused {
        reason: pause.reason.unwrap_or_default(),
        by: Some(crate::pause::kind::PauseBy::Engine),
        mode: Some(pause.mode),
        until: pause.until,
        keep_lock: pause.keep_lock,
    })?;
    append(EventPayload::RunResumed {
        from_node: node.to_string(),
        by: Some(crate::pause::kind::PauseBy::Engine),
        explicit: false,
        launch: None,
        definition: None,
        apb: None,
        deadline: None,
    })?;
    Ok(true)
}

/// A scenario run's review that waits for a person: its scripted decision
/// for this visit, posted like any decision (the next look consumes it).
/// `false` for a real run. A decision that never comes cannot fail like a
/// review fails: a missing one makes the scenario invalid whatever
/// `on_missing` says.
fn scripted_review(run_dir: &Path, node: &str) -> Result<bool, EngineError> {
    use crate::scenario::{Answer, BoundaryKind, Resolution};
    let key = crate::scenario::session::node_key(node);
    match crate::scenario::session::at_run(run_dir, BoundaryKind::Review, &key) {
        Resolution::Real | Resolution::Skip => Ok(false),
        Resolution::Answer(Answer::Review(a)) => {
            // The script answers the open request with its binding, as a
            // person shown those snapshots would: named with the request's
            // seq, like every other decision on a form gate.
            let events = read_all(run_dir)?;
            let open = crate::review::open_request(&events, node);
            crate::review::post_decision_via(
                run_dir,
                crate::review::ReviewCommand {
                    node: node.to_string(),
                    decision: a.decision,
                    note: a.note.unwrap_or_default(),
                },
                open.and_then(|(_, b)| b.map(|b| b.nonce.clone())),
                open.map(|(seq, _)| seq),
                crate::decision_channel::DecisionChannel::Scenario,
            )?;
            Ok(true)
        }
        _ => {
            crate::scenario::session::on_missing(run_dir, BoundaryKind::Review, &key)?;
            Err(EngineError::Invalid(format!(
                "{}: scenario has no answer for review `{node}`",
                crate::scenario::session::MISSING_ANSWER
            )))
        }
    }
}

/// A scenario run's answer to the question an attempt of `node` asked:
/// `None` for a real run, `Some(None)` when the question times out (the
/// scripted `timeout`, or a missing answer under `on_missing: fail`).
fn scripted_question(run_dir: &Path, node: &str) -> Result<Option<Option<String>>, EngineError> {
    use crate::scenario::{Answer, BoundaryKind, Resolution};
    let key = crate::scenario::session::node_key(node);
    Ok(
        match crate::scenario::session::at_run(run_dir, BoundaryKind::Question, &key) {
            Resolution::Real | Resolution::Skip => None,
            Resolution::Answer(Answer::Question(q)) if !q.timeout => Some(q.answer),
            Resolution::Answer(_) => Some(None),
            Resolution::Missing => {
                crate::scenario::session::on_missing(run_dir, BoundaryKind::Question, &key)?;
                Some(None)
            }
        },
    )
}

/// A scenario run's child playbook node.
enum ScriptedChild {
    /// The child's result as written: status and output (an output object
    /// as compact JSON).
    Result(NodeStatus, String),
    /// A nested scenario run of the child: the scenario's name.
    Scenario(String),
}

/// A scenario run's answer for child playbook node `node`: `None` for a
/// real run. A missing one fails the node under `on_missing: fail`.
fn scripted_child(run_dir: &Path, node: &str) -> Result<Option<ScriptedChild>, EngineError> {
    use crate::scenario::{Answer, BoundaryKind, Resolution};
    use apb_core::scenario::{ChildAnswer, ScriptedStatus};
    let key = crate::scenario::session::node_key(node);
    Ok(
        match crate::scenario::session::at_run(run_dir, BoundaryKind::ChildPlaybook, &key) {
            Resolution::Real | Resolution::Skip => None,
            Resolution::Answer(Answer::Child(ChildAnswer::Scenario { scenario })) => {
                Some(ScriptedChild::Scenario(scenario))
            }
            Resolution::Answer(Answer::Child(ChildAnswer::Result { status, output })) => {
                let output = match output {
                    None => String::new(),
                    Some(serde_json::Value::String(s)) => s,
                    Some(v) => serde_json::to_string(&v).unwrap_or_default(),
                };
                Some(ScriptedChild::Result(
                    match status {
                        ScriptedStatus::Succeeded => NodeStatus::Succeeded,
                        ScriptedStatus::Failed => NodeStatus::Failed,
                    },
                    output,
                ))
            }
            _ => {
                crate::scenario::session::on_missing(run_dir, BoundaryKind::ChildPlaybook, &key)?;
                Some(ScriptedChild::Result(
                    NodeStatus::Failed,
                    format!("scenario has no answer for child playbook `{node}`"),
                ))
            }
        },
    )
}

/// How a scenario run's wait ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScriptedWait {
    /// The timer elapsed or the signal came.
    Ended,
    TimedOut,
    /// The boundary has no answer: the caller runs the `on_missing` effect.
    Missing,
}

/// A scenario run's wait, due at once: `None` for a real run. The answer
/// is read without the `on_missing` effect: the caller runs that effect
/// where the visit is declared.
fn scripted_wait(run_dir: &Path, node: &str) -> Result<Option<ScriptedWait>, EngineError> {
    use crate::scenario::{Answer, BoundaryKind, Resolution};
    let key = crate::scenario::session::node_key(node);
    Ok(
        match crate::scenario::session::at_run(run_dir, BoundaryKind::Wait, &key) {
            Resolution::Real | Resolution::Skip => None,
            Resolution::Answer(Answer::Wait(w)) if w.timed_out => Some(ScriptedWait::TimedOut),
            Resolution::Answer(_) => Some(ScriptedWait::Ended),
            Resolution::Missing => Some(ScriptedWait::Missing),
        },
    )
}

/// The `on_missing` effect of a scenario run's wait with no answer: under
/// `on_missing: error` the run stops at once, under `on_missing: fail` the
/// wait times out.
fn scripted_wait_missing(run_dir: &Path, node: &str) -> Result<(), EngineError> {
    use crate::scenario::BoundaryKind;
    let key = crate::scenario::session::node_key(node);
    crate::scenario::session::on_missing(run_dir, BoundaryKind::Wait, &key)
}

#[allow(clippy::too_many_arguments)]
fn drive_inner(
    mut playbook: Playbook,
    run_dir: &Path,
    root: &Path,
    log: &mut EventLog,
    cfg: &RunConfig,
    start_node: String,
    start_mode: StartMode,
    run_id: String,
    mode: RunMode,
    lock: &mut Option<crate::workdir::WorkdirGuard>,
) -> Result<RunResult, EngineError> {
    // Publish who is driving this run, for as long as the drive lasts
    // (Task 7 / issue #45 finding 10). Top-level runs own `driver.pid`;
    // sub-playbook children driven in-process by a parent write `driven_by`
    // instead so doctor/status never treat the parent process as a stale
    // dedicated driver of the child. The guard removes the claim on every
    // exit path.
    let mut driver_claim = crate::driver::DriveClaim::claim(run_dir, cfg.parent_run.as_deref());
    // The nodes of the executed definition whose failure may hold an edge:
    // the event log follows their failed finish with the guard naming
    // `failure_held` (a patch sets them again for its definition).
    log.set_failure_hold(parallel::may_hold_nodes(&playbook));
    // A run that declares a list skip and journaled no set when a drive
    // begins (a queued run paused before its turn, a crash before the set
    // write, a resume from a named node) records its sets now, before any
    // node runs; a partial record refuses to drive.
    crate::list::skip::ensure_recorded(root, run_dir, &playbook, cfg, log)?;
    // A drive of a run that may skip holds the read-only scripts copy for
    // as long as it drives: the guard gives the modes back on every exit of
    // this function, so the copy is read-only exactly while items can run.
    // A child, an eval or a scenario run skips nothing and never takes it.
    // A drive that releases the run gives it back before its lock opens.
    let mut scripts = if crate::list::skip::skipping_nodes(&playbook).is_empty()
        || !crate::list::skip::may_skip(cfg, run_dir)
    {
        None
    } else {
        Some(crate::run_scripts::Protected::take(run_dir).map_err(EngineError::Io)?)
    };
    // An eval run's wall clock (0.24.0): the driver aborts the run itself at
    // the deadline, so the limit holds even when the `apb eval` that
    // started it is gone.
    let _deadline = cfg.eval.as_ref().and_then(|e| e.deadline_ms).map(|at| {
        // A resumed eval run gets its paused time back (issue #200).
        let events = crate::event::read_all_lossy_tail(run_dir).unwrap_or_default();
        let at = crate::pause::shift_by_paused(at, &events, apb_core::clock::now_ms());
        DeadlineWatch::start(run_dir, at)
    });
    // Adapter env scrubbing (spec 4.3): the union of every env var name
    // referenced by ANY installed connector config (both scopes), computed once
    // per run and removed from every spawned agent's environment - even runs
    // that use no connector, so a token for connector X can never leak into an
    // unrelated run's agent. `apb connector call`, spawned as a child of the
    // agent, resolves secrets from the dotenv files itself.
    let env_scrub = apb_core::connector::resolve::all_referenced_env_names(root);
    // The run's deadline (routine operations): its expiry as a wall-clock
    // instant, registered for every place this drive starts work, and a
    // watch that ends the run at that instant. A drive that starts past it
    // stops at once.
    let (_deadline_latch, _deadline_watch) = {
        let events = crate::event::read_all_lossy_tail(run_dir).unwrap_or_default();
        match crate::run_deadline::DeadlineLatch::of(&events, apb_core::clock::now_ms()) {
            Some(latch) => (
                Some(crate::run_deadline::register(root, run_dir, &run_id, latch)),
                Some(DeadlineWatch::start_run(root, run_dir, &run_id, latch)),
            ),
            None => (None, None),
        }
    };
    // The other active branch heads (besides `current`). A linear run keeps the
    // frontier empty - behavior identical to the old single `current`. A fork
    // (several unconditional outgoing edges) puts the extra targets here; when the
    // `current` branch runs into a not-yet-ready join or a dead end, we take the next one.
    let mut frontier: Vec<String> = Vec::new();
    // Reap before folding (spec 2026-08-05 section 2.4): an attempt whose driver
    // died is still journaled open, and nothing else will ever close it. Closing
    // it as `interrupted` HERE - before this drive reads its own starting state -
    // is what turns "the node reads as lost forever" into ordinary unfinished
    // work that the resume plan and the frontier reconstruction below pick up.
    // The second read happens only when something was actually reaped, so the
    // common case (a fresh run, or a resume with nothing dead) pays one read as
    // before. See `entry::reap_dead_attempts` for the boundaries.
    let mut entry_events = read_all(run_dir)?;
    if !reap_dead_attempts(&entry_events, log)?.is_empty() {
        entry_events = read_all(run_dir)?;
    }
    // A fork policy a previous drive left half done (issue #195) is finished
    // before anything reads the starting state. A start node it cancelled is
    // advanced past instead of re-run.
    let recovered = fork::recover(&playbook, run_dir, log, mode)?;
    let start_mode = match start_mode {
        StartMode::Rerun if recovered.contains(&start_node) => StartMode::After,
        m => m,
    };
    if !recovered.is_empty() || entry_events.len() != read_all(run_dir)?.len() {
        entry_events = read_all(run_dir)?;
    }
    // The run's decision runner (issue #165), only when its manifest carries
    // a decisions block. Seeded from the journal: the budget spent so far and
    // the answers a resumed attempt replays instead of asking again.
    let decisions =
        crate::decision::DecisionRunner::for_run(root, run_dir, &entry_events, &env_scrub);
    // The journal as this drive starts. A fresh run has barely one event; a drive
    // over an existing run dir (a resume) needs it twice: the `After` seed
    // evaluates the finished node's edges against it, and both modes rebuild from
    // it the branch heads the dead driver's in-memory frontier took with it.
    let entry_state = RunState::fold(&entry_events);
    let mut current = match start_mode {
        // Restart interrupted work, or an explicit `--from-node` re-run: the
        // start node is executed by the loop below.
        StartMode::Rerun => start_node,
        // Advance past an already-finished node without re-executing it: seed
        // the frontier by evaluating its outgoing edges against the folded
        // status and outputs (exactly the normal post-node advancement), then
        // start from the first ready successor.
        StartMode::After => {
            // A node a re-run revived has no result of this pass to advance
            // from (issue #203): its old output would fire its edges again.
            if !entry_state.current_status(&start_node).is_finished() {
                return Err(EngineError::Invalid(format!(
                    "node `{start_node}` {} - resume re-runs it",
                    revive::why_not_finished(&entry_state, &start_node)
                )));
            }
            // The outstanding heads are handed in as extra active nodes so a
            // sibling branch that never started blocks a join here instead of
            // being written off as dead.
            let outstanding = parallel::pending_heads(&playbook, &entry_state);
            // A drive that died between the node's finish and its judge-edge
            // decision (issue #165 Part 7) asks now; an execution already
            // decided is not asked again.
            let edge_state = match entry_state.nodes.get(&start_node).copied() {
                Some(st)
                    if judge::decide_edges(
                        &playbook,
                        run_dir,
                        &start_node,
                        st,
                        decisions.as_ref(),
                        &Journal::new(&mut *log),
                    )? =>
                {
                    RunState::fold(&read_all(run_dir)?)
                }
                _ => entry_state.clone(),
            };
            advance_frontier(
                &playbook,
                &start_node,
                &edge_state,
                &mut frontier,
                &outstanding,
                log,
            )?;
            // `start_node` is just the LAST node the journal happened to
            // finish, and its own edges can be empty while the run still has
            // real work elsewhere: a batch a Pause deferred (Task 9) leaves
            // siblings that never started at all, reachable only from an
            // EARLIER fan-out point, not from `start_node`. Pull every other
            // outstanding head in now, before deciding this is a dead end -
            // exactly what `restore_frontier` would do a few lines down
            // anyway, just early enough to save the empty-frontier case.
            if frontier.is_empty() {
                restore_frontier(&playbook, &entry_state, &start_node, &mut frontier);
            }
            if frontier.is_empty() {
                // A pointless resume: the start node already finished and has no
                // pending successor to advance into. `resume_inner` already
                // refuses this before journaling `RunResumed`; this is the
                // defensive backstop for any direct `After` drive.
                return Err(EngineError::Invalid(format!(
                    "node `{start_node}` already finished with no pending successor to resume into - pass --from-node to re-run from a specific node"
                )));
            }
            frontier.remove(0)
        }
    };
    // Put the lost branch heads back into the LIVE frontier, so this drive
    // actually executes them. Informing the seed above is not enough: every later
    // advance derives liveness from the frontier, so a head that is not in it
    // flips to dead at the next step and its joins fire without it.
    //
    // An operator's re-run (`--from-node`) executes `current` again, so it
    // and everything only downstream of it read as not yet run (issue #203):
    // otherwise a join fed by its branch is weighed against the old pass,
    // written off as dead, and starts together with the re-run node. An
    // automatic restart of interrupted work revives nothing: the nodes after
    // it may already have run in this pass, and their routing is real. A
    // revival an earlier drive journaled stays in the fold either way.
    match start_mode {
        StartMode::Rerun if revive::operator_rerun(&entry_events, &current) => {
            restore_revived_frontier(
                log,
                &playbook,
                &entry_events,
                std::slice::from_ref(&current),
                &mut frontier,
                &[],
            )?
        }
        _ => restore_frontier(&playbook, &entry_state, &current, &mut frontier),
    }
    // A failure an earlier drive journaled and never took (a batch member
    // that failed beside a sibling the crash or a pause cut short) gets its
    // tail now, before anything runs, and the failed member does not run
    // again whichever node the plan put first. A supervised run parks on a
    // failure instead.
    let failed_before = entry_state
        .nodes
        .values()
        .any(|s| matches!(s, NodeStatus::Failed | NodeStatus::TimedOut));
    if failed_before
        && !mode.parks_on_failure()
        && let Some(outcome) = owed_failure::settle(
            &playbook,
            run_dir,
            log,
            start_mode == StartMode::Rerun,
            &mut current,
            &mut frontier,
        )?
    {
        return Ok(RunResult { run_id, outcome });
    }
    let max_steps = 10_000usize;
    // A counter of condition-node executions for the runtime max_loops check:
    // the validator (V11) only requires that a loop pass through such a node,
    // while enforcing the actual repeat-count limit is the engine's job.
    let mut cond_visits: BTreeMap<String, u32> = BTreeMap::new();
    // Heartbeat monitoring of the background agent (only for an agent-supervised run):
    // we log SupervisorLost and respawn ONCE for the whole
    // drive loop - see the check at the start of each iteration below.
    let mut supervisor_lost_logged = false;
    // Whether this drive already checked for a supervisor never tried
    // (`monitor_supervisor_heartbeat`).
    let mut supervisor_spawn_tried = false;
    // A single cursor over control.jsonl for the whole drive call: both the
    // top-of-loop scan at the start of each iteration and await_control (the
    // supervised wait) read from it, so the same entry can never be applied
    // twice. Details of the scheme (that top-of-loop advances the cursor only for
    // Pause/Abort/ContextAppend, while Retry/ContinueFrom is advanced only by
    // await_control) are in the comment before the scan below.
    //
    // Initialized from the persisted `runs/<id>/control.cursor` (Task 4
    // completion-plan defect 1), not hardcoded to `None`: without this, EVERY
    // drive invocation - including a resume, which is simply another `drive`
    // call - re-read control.jsonl from the very beginning and re-applied every
    // historical entry (duplicate `supervisor_action` events, a re-growing
    // context.md, and a stale Pause re-firing on the next drive). Every site
    // below that advances `control_cursor` also calls `write_control_cursor` in
    // the same step, so the persisted value never lags the in-memory one.
    let mut control_cursor: Option<u64> = read_control_cursor(run_dir)?;
    // The run-level cancel flag (Task 8). It is handed to every node this drive
    // executes, and a watcher thread sets it as soon as an Abort shows up in
    // control.jsonl - which is what lets a stop interrupt an agent that is
    // already running instead of waiting for it to finish. The watcher only
    // OBSERVES control.jsonl; the drive loop below still applies the Abort and
    // owns the cursor, so the abort takes effect exactly once. The guard is
    // dropped when this function returns, which stops and joins the thread.
    // `run_cancel` keeps its exact prior meaning: set on Abort only, read by
    // `control_apply` as "an Abort is pending".
    let run_cancel = Arc::new(AtomicBool::new(false));
    // `halt` is set on Abort OR Pause ("admit no new work"), unlike
    // `run_cancel`, which must stay Abort-only or a pause would be read as an
    // abort pending by `control_apply`. Read at the batch admission gate
    // below to stop chunk admission on a Pause without journaling anything
    // off (Task 9).
    let halt = Arc::new(AtomicBool::new(false));
    // Set when a `--now` pause (issue #200) fired: a node that then ends
    // `cancelled` was interrupted by the pause, journals an `interrupted`
    // attempt and no `node_finished`, and runs again on resume.
    let pause_now = Arc::new(AtomicBool::new(false));
    // The same flags, read by a list node between its items.
    let exec_stop = crate::stop::StopFlags {
        cancel: Arc::clone(&run_cancel),
        halt: Arc::clone(&halt),
        pause_now: Arc::clone(&pause_now),
    };
    let watcher = crate::stop::StopWatcher::spawn(
        run_dir,
        control_cursor,
        crate::stop::StopFlags {
            cancel: Arc::clone(&run_cancel),
            halt: Arc::clone(&halt),
            pause_now: Arc::clone(&pause_now),
        },
    );
    // `fanout.fire()` (triggered by the watcher on Abort) is what lets a
    // run-level Abort reach a flag a batch member polls directly instead of
    // `run_cancel`: the batch registers its batch-local `cancel` with this
    // fanout, so an Abort now also latches `cancel` and kills members already
    // in flight, through their existing pre-attempt and post-adapter-error
    // cancel reads.
    let fanout = watcher.fanout();
    let _stop_watcher = watcher;
    // True once the loop has already taken the cancel short-circuit below, so
    // a pathological case (an unconsumable Retry queued ahead of the Abort
    // stops the top-of-loop scan before it reaches it) degrades to the old
    // behavior instead of spinning.
    let mut cancel_short_circuited = false;
    // Same one-shot idea, for the batch tail: separate from
    // `cancel_short_circuited` because the sequential arm and the batch arm
    // each own their own latch.
    let mut batch_stop_short_circuited = false;
    // The same one-shot idea for a node a `--now` pause interrupted: the hop
    // back to the control scan happens once.
    let mut pause_short_circuited = false;
    // One-shot prompt overrides set by the Retry{prompt_override} command:
    // node_id -> text that will replace the rendered prompt for EXACTLY the next
    // execution of that node, after which the entry is removed.
    let mut prompt_overrides: BTreeMap<String, String> = BTreeMap::new();
    let mut last_applied_patch: Option<AppliedPatch> = None;
    // `steps` counts only PRODUCTIVE iterations (node execution/branching): the
    // increment sits on those paths below. Waiting for a human_review decision spins
    // the loop (so the top-of-loop control.jsonl scan keeps catching Pause/Abort),
    // but does NOT count as a step - otherwise a long human wait would exhaust the
    // budget. The limit is checked here, at the start of the iteration.
    let mut steps = 0usize;
    // Every check's before snapshot is journaled: set once `ensure_before`
    // returned true, so later acting nodes do not re-read the journal. A
    // patch cannot change `baseline_check` once an acting node started.
    let mut baseline_before_done = false;
    let gate = budget_gate::DriveGate::load(run_dir, cfg.unattended)?;
    // An unattended run's billing held agent work (the sequential arm, a
    // batch member or a list pool): it fails instead of pausing for the
    // person it does not have, once the members in flight reported back.
    let mut billing_stop: Option<(String, String)> = None;
    let notifier = crate::notify::send::Notifier::new(root, run_dir, &run_id);
    // The last park this drive posted, so a discarded one is not posted
    // again on every poll (`wait_park::ParkRetry`).
    let mut park_retry = wait_park::ParkRetry::default();
    // One open inbox visit's in-memory state per node (inbox-waits D4
    // "The visit"), created at the first poll of each drive and dropped
    // when its node's visit ends.
    let mut inbox_scans: std::collections::BTreeMap<String, inbox_wait::Scan> =
        std::collections::BTreeMap::new();
    // What a patch did to the definition the drive executes. Every path
    // that applies a patch reports it here, and the one place that
    // receives it drops the inbox scans.
    let mut definition = patch::Definition::Current;

    loop {
        // A patch replaced the definition the drive executes: every inbox
        // scan is dropped, so the next poll of an open inbox wait is a
        // first poll (authorize, render, the position from the journal,
        // the redactor, the read state).
        if definition == patch::Definition::Replaced {
            inbox_scans.clear();
            definition = patch::Definition::Current;
        }
        supervisor::ensure_run_dir(run_dir)?;
        // A run past its deadline starts nothing more: the stop is posted
        // here, and the control scan below applies it.
        crate::run_deadline::refuses_work(run_dir);
        // A scenario that missed an answer under `on_missing: error` stops
        // the run at once.
        if let Some(e) = crate::scenario::session::halt_error(run_dir) {
            return Err(e);
        }
        // An unattended run's budget refused a node or a batch (the
        // sequential arm, a batch member or a list pool): it fails instead
        // of pausing, once the members in flight reported back.
        if let Some((node, reason)) = gate.exhausted().or_else(|| billing_stop.take()) {
            return Ok(RunResult {
                run_id,
                outcome: unattended_stop(log, run_dir, &node, reason, &mut frontier)?,
            });
        }
        // A supervisor its billing held (a supervised run is refused
        // unattended at its start, so this only guards that refusal).
        if cfg.unattended
            && cfg.mode.expects_supervisor_agent()
            && let Some(reason) = unattended::supervisor_held(&read_all(run_dir)?)
        {
            return Ok(RunResult {
                run_id,
                outcome: unattended_stop(
                    log,
                    run_dir,
                    unattended::SUPERVISOR_NODE,
                    reason,
                    &mut frontier,
                )?,
            });
        }
        if steps >= max_steps {
            return Err(EngineError::Invalid(format!(
                "run exceeded {max_steps} steps without reaching a finish node"
            )));
        }
        match scan_control(
            root,
            run_dir,
            log,
            cfg,
            &mut playbook,
            &mut current,
            &mut control_cursor,
            &mut last_applied_patch,
            &run_cancel,
        )? {
            ControlScan::Terminal(outcome) => {
                if outcome == RunStatus::Aborted {
                    crate::run_end::record(run_dir);
                }
                return Ok(RunResult { run_id, outcome });
            }
            ControlScan::Migrated {
                definition: replaced,
            } => {
                // A patch replaced the definition the drive executes: the
                // inbox scans are dropped at the top of the loop, the one
                // place that receives the signal.
                definition = replaced;
                frontier.clear();
                continue;
            }
            ControlScan::Proceed => {}
        }

        if mode.expects_supervisor_agent() {
            monitor_supervisor_heartbeat(
                root,
                &run_id,
                &playbook,
                log,
                &mut supervisor_lost_logged,
                &mut supervisor_spawn_tried,
            )?;
        }

        let events = read_all(run_dir)?;
        // A transition journaled since the last turn (a review that opened,
        // a question asked) is news to a person who subscribed.
        notifier.sweep(&events);
        let mut state = RunState::fold(&events);
        // A `worktree` template over a node's output resolves as soon as that
        // node has succeeded: the busy lock moves onto the tree first, then
        // the tree is journaled, and every node from here on runs in it.
        if let Some((tree, node)) =
            worktree::resolve_from_node(&playbook, root, run_dir, &run_id, &state, cfg)?
        {
            worktree::move_lock(root, run_dir, &tree, cfg, lock)?;
            log.append(EventPayload::WorktreeResolved {
                path: tree.to_string_lossy().into_owned(),
                source: "node".into(),
                node: Some(node),
            })?;
            state = RunState::fold(&read_all(run_dir)?);
        }
        // Deferred retries (`deferred`): a node whose delayed retry is not due
        // yet is never admitted. With nothing else to run the drive waits
        // here, the control scan at the top running every tick.
        let now = apb_core::clock::now_ms();
        let held = deferred::held_in(run_dir, &state, &events, now);
        if let Some(due_at) = deferred::hold(&held, &mut current, &mut frontier) {
            // A long wait frees the run instead: `drive` releases its lock
            // and leaves a waker for `due_at`.
            // Journaled under the run's event lock, and only while no
            // control or expedite came in since this turn's look: what did
            // is applied at the next turn instead.
            if deferred::may_release(cfg, mode, due_at, now)
                && deferred::try_release(run_dir, log, control_cursor, now, || {
                    // The scripts copy first: a drive that takes the run
                    // once the lock opens must find its original modes.
                    // Then the busy lock, then `driver.pid`: the guard
                    // removes the lock only while it names this process.
                    drop(scripts.take());
                    drop(lock.take());
                    driver_claim.let_go();
                })?
                .is_some()
            {
                return Ok(RunResult {
                    run_id,
                    outcome: RunStatus::Running,
                });
            }
            std::thread::sleep(deferred::sleep_for(due_at, now));
            continue;
        }
        // A due retry never waits behind a node that parks the drive (a
        // review, a publish consent, a wait, a pending question): it takes
        // `current`, and the parked node comes back right after.
        if !state.deferred.is_empty() {
            let due: BTreeSet<String> = state
                .deferred
                .keys()
                .filter(|n| !held.contains_key(n.as_str()))
                .cloned()
                .collect();
            let parks = parks_the_drive(&playbook, &current, &events);
            deferred::give_way(&due, parks, &mut current, &mut frontier);
        }
        // Where agent_task and script nodes without their own `workdir` run:
        // the run's working tree once it is resolved (issue #67 item 8), else
        // the execution root. Taken from the fold on every iteration, because
        // a node can resolve the tree mid-run.
        let workdir = cache::tree_dir(&state, run_dir, root);
        let current_node = playbook
            .node(&current)
            .ok_or_else(|| EngineError::NotFound(current.clone()))?;
        let node_kind = current_node.kind.clone();
        // The baseline's before snapshot, ahead of the first node that can
        // act (a finish with a prompt acts too, and a batch always contains
        // `current`). An interrupted snapshot journals nothing: the control
        // scan at the top of the loop applies the pause or the stop first.
        if !baseline_before_done && apb_core::effects::node_acts(current_node) {
            // Every publish node's remote is pinned before anything acts
            // (see `crate::publish::pin`).
            // A scenario run pushes nothing: no remote to pin.
            if !crate::scenario::session::is_scenario(run_dir) {
                crate::publish::pin::ensure(&playbook, &events, log, cfg.parent_acted, |from| {
                    publish::resolved_tree(&playbook, from, &workdir, |t| {
                        render_node_prompt(
                            &playbook,
                            run_dir,
                            &run_id,
                            &state,
                            cfg,
                            t,
                            &playbook.context_budget(from),
                        )
                    })
                })?;
            }
            let (flag, _guard) = baseline::snapshot_flag(&fanout);
            let run = baseline::BaselineRun {
                playbook: &playbook,
                run_dir,
                root,
                workdir: &workdir,
                cfg,
                scrub: &env_scrub,
            };
            if !baseline::ensure_before(&run, &flag, log)? {
                steps += 1;
                continue;
            }
            baseline_before_done = true;
        }
        // The budget gate before a new visit; a batch reuses `reserved`.
        let mut reserved = budget_gate::Reservations::default();
        let admit = gate.admit_node(
            run_dir,
            &Journal::new(&mut *log),
            current_node,
            &mut reserved,
        );
        match admit? {
            budget_gate::Admission::Go => {}
            budget_gate::Admission::Pause(p) => {
                journal::post_engine_pause(run_dir, p)?;
                continue;
            }
            // The top of the loop ends the run.
            budget_gate::Admission::Exhausted => continue,
        }
        // The approval a node with `requires_approval` needs, checked as the
        // drive admits a new visit, before `node_started` and any attempt:
        // a refused node runs nothing and settles failed below.
        let mut approval_refused =
            approval_gate(run_dir, &playbook, current_node, &state)?.map(|f| f.to_string());

        if approval_refused.is_none()
            && let NodeKind::Finish {
                outcome: o, prompt, ..
            } = &node_kind
        {
            // A finish-with-prompt composes the run answer via an agent (spec
            // B); a finish without a prompt is instant with an empty output
            // (unchanged). NodeStarted + attempt events are written only for the
            // agent path. An answer already composed before an interrupted
            // after snapshot is reused: the resume continues at the snapshot.
            let kept_answer = match prompt {
                Some(_) => finish_answer::kept(run_dir, &current, &read_all(run_dir)?),
                None => None,
            };
            let answer_output = if let Some(kept) = kept_answer {
                kept
            } else if let Some(p) = prompt {
                log.append(EventPayload::NodeStarted {
                    node: current.clone(),
                    attempt: 1,
                })?;
                // The journal borrows `log` so finish-answer can append its
                // attempt_started at spawn time; the block scopes that borrow so
                // `log` is free again for the return-batch and NodeFinished writes.
                // The composer's own kill flag, like an agent node's: an
                // abort and a `--now` pause both latch it.
                let finish_kill = Arc::new(AtomicBool::new(false));
                let _finish_fan = fanout.register_pausable(&finish_kill);
                let (st, out, evs) = {
                    let journal = Journal::new(&mut *log);
                    execute_finish_answer(
                        &playbook,
                        run_dir,
                        &workdir,
                        &current,
                        &run_id,
                        &state,
                        cfg,
                        p,
                        &finish_kill,
                        &env_scrub,
                        &journal,
                    )?
                };
                for ev in evs {
                    log.append(ev)?;
                }
                // A pause or an abort stopped the composer: no answer, no
                // `node_finished`, no result snapshot. The control scan at
                // the top of the loop applies the stop; a resume composes
                // again from the first step.
                if st == NodeStatus::Cancelled {
                    steps += 1;
                    continue;
                }
                let answer = if st != NodeStatus::Succeeded {
                    // The CLOSING answer failed to compose. This must NOT flip
                    // the run's real outcome (issue #42 finding 5): reaching a
                    // terminal finish node means every substantive node already
                    // ran, so the run's result is the finish node's DECLARED
                    // `outcome`, not the success of a cosmetic answer step. The
                    // failed attempt(s) are already journaled by
                    // `execute_finish_answer`; add a RunError anomaly so the
                    // composition failure stays visible (harmless on a succeeded
                    // run - doctor/status read it only while `Failed`), then
                    // fall back to a minimal generated closing message and let
                    // the declared outcome stand.
                    log.append(EventPayload::RunError {
                        node: Some(current.clone()),
                        reason: format!(
                            "finish answer composition failed ({}); \
                             fell back to a generated closing message",
                            failure_detail(&out, "no agent output")
                        ),
                    })?;
                    fallback_finish_answer(&current)
                } else {
                    out
                };
                // Best-effort: without the kept answer a resume composes it
                // again, which costs an agent call but loses nothing.
                if let Err(e) = finish_answer::keep(run_dir, &current, log.peek_next_seq(), &answer)
                {
                    eprintln!(
                        "warning: run `{run_id}`: the finish answer could not be kept for a resume, so a resume composes it again: {e}"
                    );
                }
                answer
            } else {
                String::new()
            };
            // The baseline's after snapshot and its comparisons: after every
            // earlier node and the finish answer, before the finish node's
            // checkpoint. An abort or a `--now` pause interrupts it like any
            // node work: nothing of it is journaled, and the control scan at
            // the top of the loop applies the pause or the stop; a resume
            // takes it again with the answer kept above.
            let baseline_failure = {
                let (flag, _guard) = baseline::snapshot_flag(&fanout);
                let run = baseline::BaselineRun {
                    playbook: &playbook,
                    run_dir,
                    root,
                    workdir: &workdir,
                    cfg,
                    scrub: &env_scrub,
                };
                match baseline::after_and_compare(&run, &flag, log)? {
                    baseline::AfterOutcome::Compared(f) => f,
                    baseline::AfterOutcome::Interrupted => {
                        steps += 1;
                        continue;
                    }
                }
            };
            // The declared outcome is honest only if no failure was carried
            // here past every route (issue #106): an unconditional edge moves
            // on from a failed node without handling the failure, and a
            // success finish must not paper over it.
            let unhandled = match o {
                Outcome::Success => parallel::unhandled_failure(&playbook, &read_all(run_dir)?),
                Outcome::Failure => None,
            };
            if let Some(node) = &unhandled {
                log.append(EventPayload::RunError {
                    node: Some(node.clone()),
                    reason: format!(
                        "node `{node}` failed and no route handled the failure: it went on \
                         along an unconditional edge, so the run cannot finish as succeeded"
                    ),
                })?;
            }
            let outcome = match (o, &unhandled) {
                (Outcome::Success, None) => RunStatus::Succeeded,
                _ => RunStatus::Failed,
            };
            // What the run's passing checks were bound to, fingerprinted
            // again now that every node before the finish ran.
            evidence::observe(log, &read_all(run_dir)?)?;
            // The goal criteria (C1): after every earlier node and the
            // finish answer, before the finish node's checkpoint.
            let goal_failure = goal::check(
                &playbook,
                run_dir,
                &workdir,
                &answer_output,
                &run_cancel,
                &cfg.spawn_env(),
                log,
            )?;
            let outcome = match goal_failure.or(baseline_failure) {
                Some(reason) if outcome == RunStatus::Succeeded => {
                    log.append(EventPayload::RunError {
                        node: Some(current.clone()),
                        reason,
                    })?;
                    RunStatus::Failed
                }
                _ => outcome,
            };
            let s = match outcome {
                RunStatus::Succeeded => "succeeded",
                _ => "failed",
            };
            // The finish answer settles the finish node's work: a finish
            // with a prompt that declares `results:` keeps a snapshot.
            let taken = result::of_node(
                &playbook,
                run_dir,
                &workdir,
                &current,
                NodeStatus::Succeeded,
                &answer_output,
                false,
            );
            result::journal(taken, |stamp| {
                log.append(EventPayload::node_settled(
                    current.clone(),
                    "succeeded",
                    1,
                    answer_output,
                    Vec::new(),
                    stamp,
                ))
            })?;
            finish_answer::discard(run_dir);
            if outcome == RunStatus::Succeeded
                && let Some(applied) = last_applied_patch.as_ref()
            {
                promote_applied_patch(root, run_dir, log, &playbook, applied)?;
            }
            // The first finish reached ends the run: a retry still deferred
            // on another branch never runs.
            deferred::cancel_open(log)?;
            finish_hooks::finish_hooks(log, run_dir, outcome == RunStatus::Succeeded);
            log.append(EventPayload::RunFinished { outcome: s.into() })?;
            return Ok(RunResult { run_id, outcome });
        }

        // Context compaction before rendering the prompt: only if the upcoming
        // node (current or a frontier node) actually renders the run context
        // (`NodeKind::renders_context`: agent_task, prompt, finish-with-prompt,
        // or a playbook node with an instruction template - review R1-M3).
        // Triggered by drive (the sole writer) so that the ContextCompacted
        // event lands in the log before the context is read in execute_node.
        // Disabled if context_max_bytes is not set.
        let renders_context = node_kind.renders_context()
            || frontier
                .iter()
                .any(|n| playbook.node(n).is_some_and(|x| x.kind.renders_context()));
        if renders_context
            && let Some(ev) =
                maybe_compact_context(run_dir, &workdir, cfg, &read_all(run_dir)?, &env_scrub)?
        {
            log.append(ev)?;
        }

        // Concurrent fast path (every run mode, spec 2026-08-05 section 1.3): if,
        // together with current, the frontier has >= 2 ready batchable nodes
        // (`is_batchable`: agent_task/script, non-interactive, non-join, no
        // `protect`), execute them CONCURRENTLY on threads. drive remains the sole writer of events:
        // execute_node never touches the log, it returns events instead; drive
        // writes them as threads finish (order = finish order, spec 8.5).
        // human_review/wait/condition do not enter here (they are not slow and/or
        // they wait). An interactive node may park on a question and a join needs
        // its readiness verdict weighed, and the batch - running on worker threads
        // that cannot write events, park, or fail a barrier - can do neither; both
        // go through the sequential path below instead.
        //
        // `current` must be a batch member itself for the batch to form. A batch
        // of the FRONTIER heads alone would leave `current` neither executed nor
        // re-queued (the tail takes the next head), silently skipping it. So a
        // non-batchable `current` runs sequentially now and its siblings batch on
        // a later iteration.
        //
        // A supervised run batches exactly like an autonomous one; what stays
        // sequential is the SUPERVISION: every member runs to completion and the
        // failures then park one at a time, in batch order, at the batch tail
        // below (per-branch live parking is out of scope, spec 1.3).
        if approval_refused.is_none() && is_batchable(&playbook, &current) {
            // One member at a time, pushed as it is admitted, so each check
            // weighs every member admitted before it (spec loops-and-graphs
            // D1): a detected read-only member refuses a writer and is
            // refused by one, in either order; an enforced one mixes with
            // both. A refused node stays in the frontier for a later
            // iteration.
            let mut batch: Vec<String> = vec![current.clone()];
            for n in &frontier {
                if is_batchable(&playbook, n)
                    && !batch.contains(n)
                    && !held.contains_key(n)
                    && batch_class::batch_admits(&playbook, &batch, n)
                {
                    batch.push(n.clone());
                }
            }
            // Resolved per iteration, because a supervisor patch can replace the
            // playbook (and with it `defaults.max_parallel`) mid-run.
            let max_parallel = cache::resolved_max_parallel(&playbook, cfg);
            // A cap of 1 means "no concurrency at all", so the batch is not
            // formed: `current` runs through the sequential path below and the
            // frontier heads are picked up on the following iterations. That is
            // both the honest reading of the cap and the arm with full per-node
            // parity (cache, artifacts, progress attribution).
            if batch.len() >= 2 && max_parallel >= 2 {
                steps += batch.len();
                // One interval book per logical batch (spec loops-and-graphs
                // D1): every member's attempt records when it ran, and a
                // detected read-only check names the members whose attempts
                // overlapped its own.
                let batch_peers = Arc::new(read_only::BatchIntervals::new());
                // A shared cancel flag: once join:any is ready we set it, and
                // still-running branches kill their processes (7c-3).
                let cancel = Arc::new(AtomicBool::new(false));
                // Members poll ONE flag; the run-level stop reaches them through
                // it, so `execute_node`'s existing pre-attempt and
                // post-adapter-error cancel reads now cover the abort with
                // exactly the sequential semantics (Cancelled, output
                // "cancelled"). The guard unregisters at the end of the batch.
                let _fan = fanout.register(&cancel);
                // One flag per member as well (issue #195): a fork's
                // branch-failure policy interrupts the members of ITS branches
                // only, not an unrelated branch running in the same batch. A
                // member polls its own flag; the batch-wide `cancel` above and
                // the run-level stop reach it through `member_flags` too.
                let mut member_flags: BTreeMap<String, Arc<AtomicBool>> = batch
                    .iter()
                    .map(|n| (n.clone(), Arc::new(AtomicBool::new(false))))
                    .collect();
                let mut member_fans: Vec<crate::stop::FanoutGuard> = member_flags
                    .values()
                    .map(|f| fanout.register_pausable(f))
                    .collect();
                // Members a fork's policy interrupted or kept from starting.
                let mut fork_killed: BTreeSet<String> = BTreeSet::new();
                // Node, terminal status and output per branch. The output is
                // kept (not just the status) because `defaults.on_failure:
                // stop` reports the failing node's own words as the run's
                // failure reason.
                let mut batch_results: Vec<(String, NodeStatus, String)> = Vec::new();
                // Per-member cache contexts, kept for `settle` when it returns.
                let mut ctxs: BTreeMap<String, cache::NodeCacheCtx> = BTreeMap::new();
                // Every member's own pre-execution fingerprint, taken against
                // the tree as it stands before the FIRST chunk runs. Without
                // this a member's cache key silently depends on `max_parallel`,
                // because a later chunk fingerprints a tree earlier chunks have
                // already written into. The eligibility gate keeps this cheap:
                // a playbook without `cache: auto` computes nothing.
                let pre_fps: BTreeMap<String, String> = batch
                    .iter()
                    .filter_map(|n| {
                        cache::pre_fingerprint(&playbook, n, &workdir, cfg).map(|f| (n.clone(), f))
                    })
                    .collect();
                // Pipelined admission (issue #195): at most `max_parallel` members
                // in flight, and the moment one ends it is journaled and, when it
                // succeeded, routed at once; its newly ready batchable successors
                // join the batch and start while the other members still run. A
                // fork policy therefore reacts to the first failure while its
                // siblings run, instead of after the slowest member of a pass.
                //
                // `batch` only ever grows: every join-liveness question below
                // (`feeds_ready_any`, `advance_frontier`) is asked against the
                // WHOLE logical batch, admitted plus still queued plus finished,
                // because a member waiting for a slot is still going to run and a
                // join fed by it must not be judged dead and fired early.
                //
                // A member that ends failed, timed out, unknown or interrupted
                // stops the pipelining: nothing new joins the batch after it (the
                // queued members still run, as a pass always did), and its
                // failure is handled at the batch tail below, where a supervised
                // run parks and the failure policies apply.
                let mut queue: std::collections::VecDeque<String> = batch.iter().cloned().collect();
                // The members leave the frontier now; whatever the batch routes
                // into it (non-batchable successors, loop re-entries) stays for
                // after the batch.
                frontier.retain(|n| !batch.contains(n));
                // Members routed mid-batch; the tail does not advance them again.
                let mut advanced: BTreeSet<String> = BTreeSet::new();
                let mut pipelining = true;
                // The run's working tree is resolved from a node's output: when
                // that node succeeds inside the batch, nothing new is admitted,
                // so the next node starts only after the drive moved the run
                // into the tree (top of the loop).
                let worktree_source = match state.worktree {
                    Some(_) => None,
                    None => playbook.worktree_source_node(),
                };
                let journal = Journal::new(&mut *log);
                let (tx, rx) = mpsc::channel();
                let scoped = std::thread::scope(|scope| -> Result<(), EngineError> {
                    let mut running: usize = 0;
                    // The member running alone (nothing else running or queued
                    // when it started): it gets commit attribution, and nothing
                    // is admitted beside it.
                    let mut solo: Option<String> = None;
                    // Members whose retry waits, and when each is due.
                    let mut waiting_members: BTreeSet<String> = BTreeSet::new();
                    let mut member_due: BTreeMap<String, u64> = BTreeMap::new();
                    let body = (|| -> Result<(), EngineError> {
                        loop {
                            // Admission. `cancel` is snapshotted before
                            // `run_cancel` is tested: both flags are registered
                            // with the same fanout, and `fire()` stores
                            // `run_cancel` before this batch's flags, so this
                            // order narrows the window in which an abort could
                            // read as a join:any win. The batch tail reads both
                            // stop flags itself, so a write-off that took the
                            // wrong shape here still ends the run stopped.
                            let mut done: Vec<(String, NodeStatus)> = Vec::new();
                            while running < max_parallel {
                                let Some(n) = queue.pop_front() else { break };
                                let cancel_now = cancel.load(Ordering::Relaxed);
                                // A run-level Abort, a batch-local join:any
                                // already won, or a fork policy that cancelled
                                // this member: it never starts and is journaled
                                // cancelled, like its killed siblings.
                                if run_cancel.load(Ordering::SeqCst)
                                    || cancel_now
                                    || fork_killed.contains(&n)
                                {
                                    journal.with_log(|log| {
                                        write_off_cancelled(
                                            log,
                                            &mut batch_results,
                                            std::slice::from_ref(&n),
                                        )
                                    })?;
                                    // `current` was admitted (and reserved)
                                    // before the batch; it spends nothing now.
                                    reserved.release(&n);
                                    continue;
                                }
                                // A run past its deadline admits no queued
                                // member: the stop is posted, and the run
                                // ends aborted at the loop top.
                                if crate::run_deadline::refuses_work(run_dir) {
                                    halt.store(true, Ordering::SeqCst);
                                    queue.clear();
                                    break;
                                }
                                // A pause: no NEW work, and NOTHING is written
                                // off. A paused run is resumable and `Cancelled`
                                // is terminal for `NodeStatus::is_finished`, so
                                // journaling a queued member here would make
                                // `pending_heads` skip it forever and the resume
                                // would drop that branch.
                                if halt.load(Ordering::SeqCst) {
                                    queue.clear();
                                    break;
                                }
                                // `current` passed the gate above already.
                                if n != current
                                    && let Some(member) = playbook.node(&n)
                                {
                                    match gate.admit_node(
                                        run_dir,
                                        &journal,
                                        member,
                                        &mut reserved,
                                    )? {
                                        budget_gate::Admission::Go => {}
                                        budget_gate::Admission::Pause(p) => {
                                            journal::post_engine_pause(run_dir, p)?;
                                            halt.store(true, Ordering::SeqCst);
                                            queue.clear();
                                            break;
                                        }
                                        // An unattended run fails at the top of
                                        // the loop: the members that never
                                        // started go back to the frontier, so
                                        // the stop journals them cancelled.
                                        budget_gate::Admission::Exhausted => {
                                            halt.store(true, Ordering::SeqCst);
                                            frontier.push(n);
                                            frontier.extend(queue.drain(..));
                                            break;
                                        }
                                    }
                                }
                                // The state as it stands now: a member admitted
                                // mid-batch renders the outputs of the members
                                // that ended before it.
                                let mut state_now = RunState::fold(&read_all(run_dir)?);
                                // A member whose delayed retry is due continues
                                // its open execution: no new start, no cache.
                                let cont = state_now
                                    .deferred
                                    .get(n.as_str())
                                    .map(deferred::RetryContinuation::of);
                                // Started before the cache lookup, exactly as in
                                // the sequential arm: a hit is a node that ran,
                                // it just ran once before. The lookup, the
                                // artifact restore and the store stay on this
                                // (the drive) thread.
                                // A member that requires an approval it
                                // does not have runs nothing and settles
                                // failed, like a member that failed.
                                if cont.is_none()
                                    && n != current
                                    && let Some(member) = playbook.node(&n)
                                    && let Some(f) =
                                        approval_gate(run_dir, &playbook, member, &state_now)?
                                {
                                    journal.append(EventPayload::NodeStarted {
                                        node: n.clone(),
                                        attempt: 1,
                                    })?;
                                    journal.append(EventPayload::node_finished(
                                        n.clone(),
                                        NodeStatus::Failed.as_str(),
                                        1,
                                        f.to_string(),
                                    ))?;
                                    batch_results.push((
                                        n.clone(),
                                        NodeStatus::Failed,
                                        f.to_string(),
                                    ));
                                    reserved.release(&n);
                                    done.push((n, NodeStatus::Failed));
                                    continue;
                                }
                                if cont.is_none() {
                                    journal.append(EventPayload::NodeStarted {
                                        node: n.clone(),
                                        attempt: 1,
                                    })?;
                                    // The cache lookup and the member's run
                                    // see it started, as they did before.
                                    state_now = RunState::fold(&read_all(run_dir)?);
                                }
                                // A member admitted mid-batch takes its workspace
                                // fingerprint now, against the tree it starts on,
                                // as a sequential node does; admission still
                                // requires the tree unchanged when it ends, so a
                                // sibling's write rejects the store.
                                let late_fp = match pre_fps.get(n.as_str()) {
                                    Some(_) => None,
                                    None => cache::pre_fingerprint(&playbook, &n, &workdir, cfg),
                                };
                                let probe = match cont {
                                    Some(_) => cache::CacheProbe::Miss {
                                        ctx: None,
                                        events: Vec::new(),
                                    },
                                    None => cache::probe(
                                        &playbook,
                                        &n,
                                        run_dir,
                                        &workdir,
                                        &run_id,
                                        &state_now,
                                        cfg,
                                        cache::ProbeContext {
                                            pre_fingerprint: pre_fps
                                                .get(n.as_str())
                                                .or(late_fp.as_ref())
                                                .map(String::as_str),
                                            batch_member: true,
                                            store_root: Some(root),
                                            declared_key: None,
                                        },
                                    )?,
                                };
                                match probe {
                                    cache::CacheProbe::Hit {
                                        output,
                                        artifacts,
                                        events,
                                    } => {
                                        for ev in events {
                                            journal.append(ev)?;
                                        }
                                        // Captured after the restore, with
                                        // `cache_hit`.
                                        let taken = result::of_node(
                                            &playbook,
                                            run_dir,
                                            &workdir,
                                            &n,
                                            NodeStatus::Succeeded,
                                            &output,
                                            true,
                                        );
                                        result::journal(taken, |stamp| {
                                            journal.append(EventPayload::node_settled(
                                                n.clone(),
                                                NodeStatus::Succeeded.as_str(),
                                                1,
                                                output.clone(),
                                                artifacts,
                                                stamp,
                                            ))
                                        })?;
                                        batch_results.push((
                                            n.clone(),
                                            NodeStatus::Succeeded,
                                            output,
                                        ));
                                        // A hit spent nothing: its reservation
                                        // goes back before the next admission.
                                        reserved.release(&n);
                                        done.push((n, NodeStatus::Succeeded));
                                    }
                                    cache::CacheProbe::Miss { ctx, events } => {
                                        for ev in events {
                                            journal.append(ev)?;
                                        }
                                        if let Some(c) = ctx {
                                            ctxs.insert(n.clone(), c);
                                        }
                                        // Siblings running at the same time move
                                        // the same HEAD: a commit is attributed
                                        // only to a member that runs alone.
                                        let alone =
                                            running == 0 && queue.is_empty() && done.is_empty();
                                        if alone {
                                            solo = Some(n.clone());
                                        }
                                        let playbook_c = playbook.clone();
                                        let rd = run_dir.to_path_buf();
                                        let wd = workdir.clone();
                                        let rid = run_id.clone();
                                        let cfg_c = cfg.clone();
                                        let node = n.clone();
                                        let op = prompt_overrides.remove(n.as_str());
                                        let tx = tx.clone();
                                        let cancel_c = Arc::clone(&member_flags[n.as_str()]);
                                        let scrub_c = env_scrub.clone();
                                        let journal_ref = &journal;
                                        let decisions_ref = decisions.as_ref();
                                        let cont_c = cont.clone();
                                        let peers_c = Arc::clone(&batch_peers);
                                        running += 1;
                                        scope.spawn(move || {
                                            // A panic becomes an error the drive
                                            // reports, instead of a member that
                                            // never answers and a hung drive.
                                            let res = std::panic::catch_unwind(
                                                std::panic::AssertUnwindSafe(|| {
                                                    dispatch::execute(
                                                        &NodeCtx {
                                                            playbook: &playbook_c,
                                                            run_dir: &rd,
                                                            workdir: &wd,
                                                            run_id: &rid,
                                                            state: &state_now,
                                                            cfg: &cfg_c,
                                                            cancel: &cancel_c,
                                                            env_scrub: &scrub_c,
                                                            journal: journal_ref,
                                                            decisions: decisions_ref,
                                                        },
                                                        &node,
                                                        // Interactive nodes are
                                                        // excluded from the
                                                        // batch, so neither a
                                                        // resume nor the live
                                                        // sidecar originates
                                                        // here.
                                                        ExecOptions {
                                                            override_prompt: op,
                                                            track_provenance: alone,
                                                            continuation: cont_c,
                                                            batch_peers: Some(peers_c),
                                                            ..ExecOptions::default()
                                                        },
                                                    )
                                                }),
                                            )
                                            .unwrap_or_else(|_| {
                                                Err(EngineError::Invalid(format!(
                                                    "batch member `{node}` panicked"
                                                )))
                                            });
                                            let _ = tx.send((node, res));
                                        });
                                    }
                                }
                            }
                            if done.is_empty() {
                                if running == 0 {
                                    if queue.is_empty() || halt.load(Ordering::SeqCst) {
                                        break;
                                    }
                                    continue;
                                }
                                // A member whose retry waits is not in flight:
                                // the wait for the next result ends in time to
                                // admit it again once it is due.
                                // One already due (expedited since it was
                                // last looked at) is admitted at once.
                                let now = apb_core::clock::now_ms();
                                let wait = waiting_members
                                    .iter()
                                    .map(|m| {
                                        member_due.get(m).map_or(
                                            if halt.load(Ordering::SeqCst) {
                                                deferred::WAIT_TICK
                                            } else {
                                                Duration::ZERO
                                            },
                                            |at| deferred::sleep_for(*at, now),
                                        )
                                    })
                                    .min();
                                let received = match wait {
                                    None => {
                                        rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
                                    }
                                    Some(w) => rx.recv_timeout(w),
                                };
                                let (node, res) = match received {
                                    Ok(r) => r,
                                    Err(mpsc::RecvTimeoutError::Timeout) => {
                                        member_due = deferred::held_now(run_dir)?;
                                        if !halt.load(Ordering::SeqCst) {
                                            let ready: Vec<String> = waiting_members
                                                .iter()
                                                .filter(|m| !member_due.contains_key(*m))
                                                .cloned()
                                                .collect();
                                            for m in ready {
                                                waiting_members.remove(&m);
                                                queue.push_back(m);
                                            }
                                        }
                                        continue;
                                    }
                                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                                        return Err(EngineError::Invalid(
                                            "a batch member ended without reporting".into(),
                                        ));
                                    }
                                };
                                running -= 1;
                                reserved.release(&node);
                                if solo.as_deref() == Some(node.as_str()) {
                                    solo = None;
                                }
                                let (status, output, evs) = match res? {
                                    AttemptOutcome::Finished {
                                        status,
                                        output,
                                        events,
                                    } => (status, output, events),
                                    // Interactive nodes and list nodes are
                                    // excluded from the batch above, so a
                                    // suspension or a list halt here is
                                    // impossible; be explicit rather than
                                    // silently mishandle it.
                                    AttemptOutcome::Suspended { .. }
                                    | AttemptOutcome::Halted { .. } => {
                                        return Err(EngineError::Invalid(format!(
                                            "node `{node}` (interactive or list) must not run in a concurrent batch"
                                        )));
                                    }
                                    // A quota pause (issue #200): no
                                    // `node_finished`; the siblings in flight
                                    // finish, no chunk is admitted, and the
                                    // control scan applies the pause.
                                    AttemptOutcome::EnginePaused { pause, events } => {
                                        for ev in events {
                                            journal.append(ev)?;
                                        }
                                        match unattended::billing_hold(&pause, &node)
                                            .filter(|_| cfg.unattended)
                                        {
                                            Some(reason) => {
                                                billing_stop.get_or_insert((node, reason));
                                                halt.store(true, Ordering::SeqCst);
                                            }
                                            None => {
                                                if !engine_pause(run_dir, &node, pause, &mut |e| {
                                                    journal.append(e)
                                                })? {
                                                    halt.store(true, Ordering::SeqCst);
                                                }
                                            }
                                        }
                                        continue;
                                    }
                                    // Its retry waits: no `node_finished`, and
                                    // it rejoins the queue once it is due.
                                    AttemptOutcome::Deferred { events } => {
                                        for ev in events {
                                            journal.append(ev)?;
                                        }
                                        member_due = deferred::held_now(run_dir)?;
                                        waiting_members.insert(node);
                                        continue;
                                    }
                                };
                                for ev in evs {
                                    journal.append(ev)?;
                                }
                                // A `--now` pause cut this member short (issue
                                // #200): an interrupted attempt and no
                                // `node_finished`, so the resume runs it again.
                                // A member a fork policy or a won `join: any`
                                // cancelled stays cancelled.
                                if status == NodeStatus::Cancelled
                                    && journal::interrupted_by_pause(&pause_now, &run_cancel)
                                    && !fork_killed.contains(&node)
                                    && !cancel.load(Ordering::Relaxed)
                                {
                                    journal::journal_interrupted(
                                        &journal,
                                        run_dir,
                                        crate::exec_key::ExecKey::node(&node),
                                    )?;
                                    continue;
                                }
                                // Declared-artifact capture and cache admission,
                                // the same unit the sequential arm uses, on THIS
                                // (the drive) thread as each member returns.
                                let (artifacts, settle_events) = cache::settle(
                                    ctxs.get(node.as_str()),
                                    &playbook,
                                    run_dir,
                                    &workdir,
                                    &run_id,
                                    &node,
                                    status,
                                    &output,
                                );
                                for ev in settle_events {
                                    journal.append(ev)?;
                                }
                                batch_results.push((node.clone(), status, output.clone()));
                                let taken = result::of_node(
                                    &playbook, run_dir, &workdir, &node, status, &output, false,
                                );
                                result::journal(taken, |stamp| {
                                    journal.append(EventPayload::node_settled(
                                        node.clone(),
                                        status.as_str(),
                                        1,
                                        output,
                                        artifacts,
                                        stamp,
                                    ))
                                })?;
                                // Judge edges (issue #165 Part 7), before routing.
                                judge::decide_edges(
                                    &playbook,
                                    run_dir,
                                    &node,
                                    status,
                                    decisions.as_ref(),
                                    &journal,
                                )?;
                                // A failure a fork's policy takes over (issue
                                // #195) interrupts the other members of that
                                // fork's branches now.
                                if matches!(status, NodeStatus::Failed | NodeStatus::TimedOut)
                                    && let Some(f) = fork::detect(
                                        &playbook,
                                        &node,
                                        status,
                                        mode,
                                        &RunState::fold(&read_all(run_dir)?),
                                    )
                                {
                                    for m in batch.iter().filter(|m| f.in_scope(m)) {
                                        if batch_results.iter().all(|(n, _, _)| n != m) {
                                            fork::note_cancel(run_dir, &f, m);
                                            member_flags[m.as_str()].store(true, Ordering::Relaxed);
                                            fork_killed.insert(m.clone());
                                        }
                                    }
                                }
                                done.push((node, status));
                            }
                            // Every member that just ended, executed or a cache
                            // hit, goes through the same routing.
                            for (node, status) in done {
                                if !matches!(status, NodeStatus::Succeeded | NodeStatus::Cancelled)
                                {
                                    pipelining = false;
                                }
                                if status != NodeStatus::Succeeded {
                                    continue;
                                }
                                let state_peek = RunState::fold(&read_all(run_dir)?);
                                // If this branch fed a won join:any, cancel the
                                // others; the tail routes it.
                                if feeds_ready_any(&playbook, &node, &state_peek, &frontier, &batch)
                                {
                                    cancel.store(true, Ordering::Relaxed);
                                    for f in member_flags.values() {
                                        f.store(true, Ordering::Relaxed);
                                    }
                                    continue;
                                }
                                if worktree_source.as_deref() == Some(node.as_str()) {
                                    pipelining = false;
                                }
                                // Route a success at once, unless the batch is
                                // being torn down (a stop, a pause, a join:any
                                // won), which the tail handles as before.
                                if !pipelining
                                    || cancel.load(Ordering::Relaxed)
                                    || run_cancel.load(Ordering::SeqCst)
                                    || halt.load(Ordering::SeqCst)
                                {
                                    continue;
                                }
                                rebuild_context_md(run_dir)?;
                                // A successor joins the batch only while another
                                // member is still at work (and none runs alone);
                                // otherwise the batch ends and the sequential arm,
                                // with its control scan, heartbeat and compaction,
                                // takes it.
                                let admit = (running > 0 || !queue.is_empty()) && solo.is_none();
                                let routed = pipeline_member(
                                    &playbook,
                                    run_dir,
                                    &journal,
                                    &node,
                                    &mut frontier,
                                    BatchSlots {
                                        finished: &batch_results
                                            .iter()
                                            .map(|(n, _, _)| n.clone())
                                            .collect::<Vec<_>>(),
                                        batch: &mut batch,
                                        queue: &mut queue,
                                        member_flags: &mut member_flags,
                                        member_fans: &mut member_fans,
                                        fanout: &fanout,
                                        steps: &mut steps,
                                    },
                                    admit,
                                )?;
                                if routed {
                                    advanced.insert(node);
                                }
                            }
                        }
                        Ok(())
                    })();
                    // A failure inside the batch stops the members still
                    // running instead of leaving them to their timeouts.
                    if body.is_err() {
                        for f in member_flags.values() {
                            f.store(true, Ordering::Relaxed);
                        }
                    }
                    body
                });
                scoped?;
                // A member whose retry still waits goes back to the frontier,
                // held there until it is due.
                let after_batch = RunState::fold(&read_all(run_dir)?);
                for m in &batch {
                    if after_batch.deferred.contains_key(m) && !frontier.contains(m) {
                        frontier.push(m.clone());
                    }
                }
                rebuild_context_md(run_dir)?;
                // Attribute progress the members posted while the batch was in
                // flight, before the tail can return terminally. The batch can
                // exit without ever reaching another top-of-loop scan (the
                // unknown/interrupted pause, a supervised park verdict, or
                // `on_failure: stop`), so a named report would otherwise never
                // be journaled at all. `None` fallback: no single node is "the"
                // node here, so an unnamed report is left to the top-of-loop.
                control_cursor = drain_progress_after_execute(run_dir, log, control_cursor, None)?;
                // A stop landed while this batch was in flight. Go straight back
                // to the top-of-loop scan, which applies the Abort or Pause
                // exactly as it always has and returns terminal. Skipping the
                // tail also removes the supervised park and the on_failure
                // policy from a stopping run, and removes `advance_frontier`
                // over members that never ran. The one-shot latch is mandatory
                // for the same reason `cancel_short_circuited` exists: a
                // terminal command queued behind an unconsumable Retry leaves
                // `scan_control` returning Proceed, and an unlatched `continue`
                // would spin forever.
                //
                // The flags are read HERE, directly, exactly as the sequential
                // arm reads `run_cancel` at its own short-circuit - not through
                // the admission gate's locals. The gate runs only BEFORE each
                // chunk, so a stop landing while the FINAL (or only) chunk is in
                // flight is observed by no gate at all: every member is killed
                // and journaled cancelled, `advance_frontier` skips all of them,
                // the frontier goes empty, and the tail used to return
                // `EngineError::Invalid("parallel batch produced no runnable
                // successor...")` - journaling a deliberately stopped run as
                // FAILED with an engine message for a reason. Both flags are
                // write-once for the life of a drive and `halt` is stored before
                // `fanout.fire()` latches `run_cancel`, so this pair of loads is
                // monotone: whatever a gate saw, the tail still sees.
                let stop_now = run_cancel.load(Ordering::SeqCst) || halt.load(Ordering::SeqCst);
                if stop_now && !batch_stop_short_circuited {
                    batch_stop_short_circuited = true;
                    continue;
                }
                // Fork branch-failure policies (issue #195), in batch order:
                // journaled before the routing below reads the state.
                // Journaled before the pause check below, so a run that pauses
                // here still carries the policy's decision into its resume.
                let state_failed = RunState::fold(&read_all(run_dir)?);
                let fork_failures: Vec<fork::ForkFailure> = batch
                    .iter()
                    .filter_map(|n| {
                        let (_, st, _) = batch_results.iter().find(|(bn, _, _)| bn == n)?;
                        fork::detect(&playbook, n, *st, mode, &state_failed)
                    })
                    .collect();
                // The members the policies interrupted, each journaled with the
                // first failure whose fork covers it.
                let mut interrupted: Vec<String> = batch
                    .iter()
                    .filter(|n| {
                        fork_killed.contains(*n)
                            && batch_results
                                .iter()
                                .any(|(bn, s, _)| bn == *n && *s == NodeStatus::Cancelled)
                    })
                    .cloned()
                    .collect();
                for f in &fork_failures {
                    fork::begin(log, f)?;
                    let mine: Vec<String> = interrupted
                        .iter()
                        .filter(|n| f.in_scope(n))
                        .cloned()
                        .collect();
                    interrupted.retain(|n| !mine.contains(n));
                    fork::mark_interrupted(run_dir, log, f, &mine)?;
                }
                for n in &fork_killed {
                    fork::clear_cancel_note(run_dir, n);
                }
                // unknown/interrupted in any branch - pause the run (as in the
                // sequential path).
                if batch_results
                    .iter()
                    .any(|(_, s, _)| matches!(s, NodeStatus::Unknown | NodeStatus::Interrupted))
                {
                    log.append(crate::pause::engine_paused(
                        "parallel branch ended with unknown/interrupted status",
                    ))?;
                    return Ok(RunResult {
                        run_id,
                        outcome: RunStatus::Paused,
                    });
                }

                // A supervised run never takes a failure decision itself: each
                // failed member raises its wake and waits, in batch order, AFTER
                // the whole batch completed - exactly as a sequential node parks
                // right after its own NodeFinished, and before any of the
                // autonomous failure policy below (which the sequential path also
                // skips by continuing out of the park).
                if mode.parks_on_failure() {
                    let failed: Vec<(String, NodeStatus, String)> = batch
                        .iter()
                        .filter_map(|n| batch_results.iter().find(|(bn, _, _)| bn == n))
                        .filter(|(_, s, _)| matches!(s, NodeStatus::Failed | NodeStatus::TimedOut))
                        .cloned()
                        .collect();
                    match park_for_batch_failures(
                        root,
                        run_dir,
                        log,
                        cfg,
                        &mut playbook,
                        &mut control_cursor,
                        &mut prompt_overrides,
                        &mut frontier,
                        &mut last_applied_patch,
                        &failed,
                        decisions.as_ref(),
                    )? {
                        BatchWake::NoFailures => {}
                        BatchWake::Terminal(outcome) => return Ok(RunResult { run_id, outcome }),
                        BatchWake::Resumed {
                            next,
                            also,
                            definition: replaced,
                        } => {
                            // A patch replaced the definition the drive
                            // executes: the inbox scans are dropped at the
                            // top of the loop, the one place that receives
                            // the signal.
                            definition = replaced;
                            // The supervisor's directives lead. This iteration
                            // never advances the batch's own successors, so the
                            // heads the SUCCEEDED members would have produced are
                            // rebuilt from the journal - the same contract a
                            // resume uses, and the reason a park that clears the
                            // frontier does not lose the other branches.
                            // Every directive re-executes its node, so the
                            // rebuild weighs joins against the revived view
                            // (issue #203), as a re-run resume does.
                            // The failed members the directives moved
                            // away from: their own routing is overridden.
                            let parked: Vec<String> =
                                failed.iter().map(|(n, _, _)| n.clone()).collect();
                            let mut starts = vec![next.clone()];
                            current = next;
                            for t in also {
                                if !starts.contains(&t) {
                                    starts.push(t.clone());
                                }
                                if !frontier.contains(&t) {
                                    frontier.push(t);
                                }
                            }
                            restore_revived_frontier(
                                log,
                                &playbook,
                                &read_all(run_dir)?,
                                &starts,
                                &mut frontier,
                                &parked,
                            )?;
                            continue;
                        }
                    }
                }

                let state_now = RunState::fold(&read_all(run_dir)?);

                // The declared failure policy (spec 2026-07-26), the batch
                // counterpart of the sequential check below. Scanned in batch
                // order, not completion order, so two failing branches always
                // name the same one. A `fail_fast` fork already routed its
                // failures.
                let unhandled: Vec<&(String, NodeStatus, String)> = batch
                    .iter()
                    .filter_map(|n| {
                        batch_results.iter().find(|(bn, s, _)| {
                            bn == n
                                && matches!(s, NodeStatus::Failed | NodeStatus::TimedOut)
                                && parallel::successors(&playbook, bn, &state_now).is_empty()
                                && !fork_failures
                                    .iter()
                                    .any(|f| &f.node == bn && f.fails_fast())
                        })
                    })
                    .collect();
                // The first unhandled member without a handler stops the run
                // (`route`, the default, and `stop` alike), before any policy
                // hop: the queued branches are cancelled, never outliving it.
                if let Some((node, _, out)) = unhandled
                    .iter()
                    .find(|(n, _, _)| playbook.defaults.on_failure.target_for(n).is_none())
                {
                    record_stopped_route(log, &playbook, node, &state_now);
                    return Ok(RunResult {
                        run_id,
                        outcome: stop_on_unhandled_failure(log, node, out, &mut frontier)?,
                    });
                }
                for (node, _, _) in &unhandled {
                    if let Some(target) = playbook.defaults.on_failure.target_for(node)
                        && !frontier.iter().any(|n| n == target)
                    {
                        journal_policy_route(log, node, target)?;
                        frontier.push(target.to_string());
                    }
                }

                for node in &batch {
                    // A member that was killed or never admitted produced
                    // nothing, and `selected_edges` takes unconditional edges
                    // regardless of the source's status, so without this a
                    // cancelled member's `a -> a2` chain continues as if it had
                    // run. A member with no entry at all never reached the gate.
                    match batch_results.iter().find(|(n, _, _)| n == node) {
                        Some((_, NodeStatus::Cancelled, _)) | None => continue,
                        Some(_) => {}
                    }
                    // Already routed while the batch ran (pipelined admission).
                    if advanced.contains(node) {
                        continue;
                    }
                    advance_frontier(&playbook, node, &state_now, &mut frontier, &batch, log)?;
                }
                reoffer_joins(&playbook, run_dir, log, &advanced, &batch, &mut frontier)?;
                reoffer_revived_joins(&playbook, &state_now, log, &current, &batch, &mut frontier)?;
                for f in &fork_failures {
                    fork::settle(&playbook, run_dir, log, f, &mut frontier)?;
                }
                match frontier.is_empty() {
                    true => {
                        return Err(EngineError::Invalid(
                            "parallel batch produced no runnable successor and no finish".into(),
                        ));
                    }
                    false => current = frontier.remove(0),
                }
                continue;
            }
        }

        // A single chain: every branch feeds (status, output) into the shared tail
        // below (NodeFinished + failure handling + frontier advancement).
        // human_review/wait, when unresolved, spin the loop (no step is spent).
        //
        // human_review: pauses until a decision from the reviews.jsonl channel (written by
        // `apb review` / MCP / HTTP); only drive writes events. The Nth decision for
        // a node is consumed once there are already N ReviewDecided events for it.
        //
        // Declared artifacts to record on the shared `NodeFinished` below. Only
        // the node-cache branch sets it (captured on a store, replayed on a
        // hit); every other branch leaves it empty.
        let mut node_artifacts: Vec<apb_core::cache::ArtifactRef> = Vec::new();
        // A cache hit's snapshot holds the restored bytes, marked as such.
        let mut node_cache_hit = false;
        // A node refused before it ran settles without a snapshot.
        let mut node_unsnapshotted = false;
        // A refused finish ends the run with its reason once it settled:
        // it has no edge out, so nothing could route its failure.
        let mut finish_refused: Option<String> = None;
        let (status, output) = if let Some(reason) = approval_refused.take() {
            steps += 1;
            if matches!(node_kind, NodeKind::Finish { .. }) {
                finish_refused = Some(reason.clone());
            }
            log.append(EventPayload::NodeStarted {
                node: current.clone(),
                attempt: 1,
            })?;
            node_unsnapshotted = true;
            (NodeStatus::Failed, reason)
        } else if let NodeKind::HumanReview {
            options, prompt, ..
        } = &node_kind
        {
            let current_id = current.clone();
            let unattended_decision = match cfg.unattended {
                false => None,
                true => match unattended::review(root, run_dir, &playbook, &current) {
                    unattended::Review::Fail(reason) => {
                        return Ok(RunResult {
                            run_id,
                            outcome: unattended_stop(
                                log,
                                run_dir,
                                &current,
                                reason,
                                &mut frontier,
                            )?,
                        });
                    }
                    unattended::Review::Decide { option, note } => Some((option, note)),
                },
            };
            let form = review_gate::FormCtx {
                playbook: &playbook,
                run_dir,
                run_id: &run_id,
                state: &state,
                cfg,
                root,
            };
            // A request already open from before (a drive that stopped
            // between the request and its decision) is decided now, or the
            // run fails: an unattended gate never waits. A form gate's
            // missing detail is journaled first, so the channel's checks
            // read the measured scope, not the fail-closed refusal.
            if unattended_decision.is_some() {
                review_gate::journal_missing_detail(
                    run_dir,
                    &workdir,
                    &mut *log,
                    &playbook,
                    &current,
                    || review_gate::render_form(&form, &current_id),
                )?;
            }
            if let Some(decision) = &unattended_decision
                && let Err(reason) = review_gate::post_unattended(run_dir, &current, decision)?
            {
                return Ok(RunResult {
                    run_id,
                    outcome: unattended_stop(log, run_dir, &current, reason, &mut frontier)?,
                });
            }
            // A gate that binds snapshots, that only a person decides, or
            // whose decision must name the request it answers (a form gate)
            // consumes only entries stamped with its open request.
            let consume = match playbook.node(&current) {
                Some(g) if crate::review::consumes_stamped(g) => review_gate::Consume::Stamped {
                    person_only: g.person_only,
                    passkey: crate::review::is_stamped_gate(g),
                },
                _ => review_gate::Consume::Nth,
            };
            let step = review_gate::await_decision(
                &mut review_gate::GateDrive {
                    run_dir,
                    workdir: &workdir,
                    log: &mut *log,
                    playbook: &playbook,
                    current: &mut current,
                    control_cursor: &mut control_cursor,
                    prompt_overrides: &mut prompt_overrides,
                    frontier: &mut frontier,
                },
                consume,
                |log, events| {
                    if let Some(decision) = unattended_decision {
                        return review_gate::unattended_review_request(
                            run_dir,
                            events,
                            &playbook,
                            &current_id,
                            options,
                            prompt.as_deref(),
                            decision,
                            &form,
                        );
                    }
                    review_gate::human_review_request(
                        root,
                        run_dir,
                        log,
                        decisions.as_ref(),
                        &playbook,
                        &current_id,
                        options,
                        prompt.as_deref(),
                        events,
                        &form,
                    )
                },
                || review_gate::render_form(&form, &current_id),
            )?;
            match step {
                review_gate::GateStep::Decided(entry) => {
                    // Nothing is decided on content apb can no longer show:
                    // every bound snapshot is re-verified first.
                    let events = read_all(run_dir)?;
                    if let Some((_, Some(b))) = crate::review::open_request(&events, &current)
                        && let Err(f) = approval::verify_binding(run_dir, b)
                    {
                        return Ok(RunResult {
                            run_id,
                            outcome: stop_with_reason(log, &current, f.to_string(), &mut frontier)?,
                        });
                    }
                    // The values a fielded gate's decision carries are
                    // checked again when consumed and scrubbed of the
                    // run's secret values (people-in-the-loop D3). A
                    // failure - a hand-written channel line, a scrub
                    // refused - ends the run.
                    let values = if playbook
                        .node(&current)
                        .is_some_and(|n| n.kind.needs_review_detail())
                    {
                        match crate::review::form::settle(
                            root,
                            run_dir,
                            &playbook,
                            &current,
                            &entry.cmd.decision,
                            &entry.fields,
                            &events,
                        ) {
                            Ok(v) => v,
                            Err(reason) => {
                                return Ok(RunResult {
                                    run_id,
                                    outcome: stop_with_reason(
                                        log,
                                        &current,
                                        format!(
                                            "{}: {reason}",
                                            crate::review::form::FIELDS_REFUSED
                                        ),
                                        &mut frontier,
                                    )?,
                                });
                            }
                        }
                    } else {
                        None
                    };
                    steps += 1;
                    log.append(EventPayload::NodeStarted {
                        node: current.clone(),
                        attempt: 1,
                    })?;
                    // The values are journaled right before the decision,
                    // once per request: a drive that stopped between the
                    // two settles the same entry again on resume.
                    if let Some(fields) = &values {
                        let journal = read_all(run_dir).ok();
                        let open_seq = journal.as_deref().and_then(|events| {
                            crate::review::open_request(events, &current).map(|(seq, _)| seq)
                        });
                        let request = entry.request.unwrap_or_else(|| open_seq.unwrap_or(0));
                        let recorded = journal.as_deref().is_some_and(|events| {
                            events.iter().any(|e| {
                                matches!(&e.payload, EventPayload::ReviewFields { node, request: r, .. }
                                    if *node == current && *r == request)
                            })
                        });
                        if !recorded {
                            log.append(EventPayload::ReviewFields {
                                node: current.clone(),
                                request,
                                fields: fields.clone(),
                            })?;
                        }
                    }
                    log.append(review_gate::decided_event(&current, &entry))?;
                    // A gate with fields outputs one JSON object: the
                    // decision and every field.
                    let output = match &values {
                        Some(fields) => {
                            apb_core::review_form::gate_output(&entry.cmd.decision, fields)
                        }
                        None => entry.cmd.decision.clone(),
                    };
                    (NodeStatus::Succeeded, output)
                }
                review_gate::GateStep::Moved => continue,
                // A scenario run's person is its scripted decision, posted
                // through the channel every decision surface uses.
                review_gate::GateStep::Waiting if scripted_review(run_dir, &current)? => continue,
                review_gate::GateStep::Waiting => {
                    std::thread::sleep(AWAIT_CONTROL_POLL);
                    continue;
                }
            }
        } else if matches!(node_kind, NodeKind::Publish { .. }) {
            // A push leaves only after a person consented (decision record
            // 0010): an unattended run has nobody to consent.
            if cfg.unattended {
                let reason = unattended::hitl("publish", &current);
                return Ok(RunResult {
                    run_id,
                    outcome: unattended_stop(log, run_dir, &current, reason, &mut frontier)?,
                });
            }
            if let Some((status, output)) = publish::scripted(run_dir, log, &current)? {
                steps += 1;
                (status, output)
            } else {
                let run = publish::PublishRun {
                    root,
                    run_id: &run_id,
                    workdir: &workdir,
                    state: &state,
                    cfg,
                    scrub: &env_scrub,
                    abort: &run_cancel,
                };
                let step = publish::step(
                    &run,
                    &mut review_gate::GateDrive {
                        run_dir,
                        workdir: &workdir,
                        log: &mut *log,
                        playbook: &playbook,
                        current: &mut current,
                        control_cursor: &mut control_cursor,
                        prompt_overrides: &mut prompt_overrides,
                        frontier: &mut frontier,
                    },
                )?;
                match step {
                    publish::PublishStep::Finished(status, output) => {
                        steps += 1;
                        (status, output)
                    }
                    publish::PublishStep::Again | publish::PublishStep::Moved => continue,
                    publish::PublishStep::Waiting => {
                        std::thread::sleep(AWAIT_CONTROL_POLL);
                        continue;
                    }
                }
            }
        } else if let NodeKind::Wait {
            wait_for,
            timeout_seconds,
            ..
        } = &node_kind
        {
            let events = read_all(run_dir)?;
            // A scenario run's wait is due at once: its scripted end. A
            // scripted inbox wait reads nothing and authorizes nothing (D4
            // "The wait arm" item 3), so its answer is read before the
            // visit is declared. A timer or webhook wait reads its answer
            // where main has it: after the declaration, so the journal of
            // a scenario run names the visit it stops.
            let scripted = match wait_for {
                WaitFor::Inbox(_) => scripted_wait(run_dir, &current)?,
                WaitFor::Timer { .. } | WaitFor::Webhook { .. } => None,
            };
            // We declare the start of the wait once per visit (order/loop-resilient).
            // A timer or webhook wait keeps main's count comparison exactly,
            // crash behaviour included (D4 "An ended visit"): a run without
            // an inbox wait writes main's journal in every state. An inbox
            // wait reads its visit positionally, so a visit that ended
            // before the node's `node_finished` is finished from the journal
            // instead of waited again.
            let mut inbox_ended: Option<(NodeStatus, String)> = None;
            let declare_visit = match wait_for {
                WaitFor::Inbox(_) => match journal::wait_visit(&events, &current) {
                    // A journaled end (a whole end pair, crash table row 10)
                    // finishes the node from the journal alone: no
                    // authorize, no read (D4 "An ended visit", D4
                    // "Authorization").
                    journal::WaitVisit::Ended(end) => {
                        let (status, output) = match &end.payload {
                            EventPayload::WaitSignalled { .. } => (
                                NodeStatus::Succeeded,
                                inbox_wait::signalled_output(&events, &current),
                            ),
                            _ => (NodeStatus::TimedOut, "wait timeout".to_string()),
                        };
                        inbox_ended = Some((status, output));
                        false
                    }
                    journal::WaitVisit::New => true,
                    journal::WaitVisit::Open => false,
                },
                WaitFor::Timer { .. } | WaitFor::Webhook { .. } => {
                    wait_started_count(&events, &current) <= wait_ended_count(&events, &current)
                }
            };
            // A wait decision made in place of the resolution below: a
            // journaled end, or a refused start.
            let mut inbox_done: Option<(NodeStatus, String)> = inbox_ended;
            if declare_visit {
                log.append(EventPayload::NodeStarted {
                    node: current.clone(),
                    attempt: 1,
                })?;
                let kind = match wait_for {
                    WaitFor::Timer { .. } => "timer",
                    WaitFor::Webhook { .. } => "webhook",
                    WaitFor::Inbox(_) => "inbox",
                };
                // An inbox New declares its visit through `authorize` and
                // `inbox_wait::start`: with no counted line yet (a torn
                // start line included) `start` reads the head and writes the
                // start pair, `wait_started` included; with one,
                // `wait_started` is appended alone, after `authorize`
                // passed (D4 "The wait arm" item 1). A refusal fails the
                // node with nothing journaled for the wait.
                let mut inbox_fail: Option<String> = None;
                // `start` wrote the pair: `wait_started` is already in the
                // journal.
                let mut inbox_started = false;
                if let (WaitFor::Inbox(w), None) = (wait_for, scripted) {
                    if inbox_wait::position(&events, &current).is_none() {
                        let mut cx = inbox_wait::WaitCx {
                            root,
                            run_dir,
                            node: &current,
                            log: &mut *log,
                            state: &state,
                            cfg,
                            cancel: &run_cancel,
                            playbook: &playbook,
                            run_id: &run_id,
                        };
                        match inbox_wait::start(&mut cx, w)? {
                            Ok(()) => inbox_started = true,
                            Err(reason) => inbox_fail = Some(reason),
                        }
                    } else if let Err(reason) = inbox_wait::authorize(root, run_dir, &current, w) {
                        inbox_fail = Some(format!("inbox_wait_unauthorized: {reason}"));
                    }
                }
                match inbox_fail {
                    Some(reason) => {
                        inbox_done = Some((NodeStatus::Failed, reason));
                    }
                    None if inbox_started => {}
                    None => {
                        log.append(EventPayload::WaitStarted {
                            node: current.clone(),
                            kind: kind.into(),
                        })?;
                    }
                }
            }
            // The `on_missing` effect of a scripted wait with no answer
            // runs after the declaration, for every wait kind: the journal
            // names the visit the scenario stopped at. A timer or webhook
            // wait reads its answer here, where main reads it.
            let scripted = match scripted {
                Some(answer) => Some(answer),
                None => match wait_for {
                    WaitFor::Inbox(_) => None,
                    WaitFor::Timer { .. } | WaitFor::Webhook { .. } => {
                        scripted_wait(run_dir, &current)?
                    }
                },
            };
            let scripted = match scripted {
                Some(ScriptedWait::Missing) => {
                    scripted_wait_missing(run_dir, &current)?;
                    Some(ScriptedWait::TimedOut)
                }
                other => other,
            };
            if let Some((status, output)) = inbox_done {
                steps += 1;
                (status, output)
            } else {
                let events = read_all(run_dir)?;
                let elapsed =
                    wait_active_ms(&events, &current, apb_core::clock::now_ms()).unwrap_or(0);
                let elapsed = match scripted {
                    Some(ScriptedWait::TimedOut) => u128::MAX,
                    _ => elapsed,
                };
                // An open inbox visit that is not scripted decides through
                // `poll` (D4 "The wait arm" item 2). A scripted inbox wait
                // reads nothing and authorizes nothing (item 3): its scripted
                // end is the empty object.
                let mut inbox_poll: Option<inbox_wait::Poll> = None;
                if let (WaitFor::Inbox(w), None) = (wait_for, scripted) {
                    let mut cx = inbox_wait::WaitCx {
                        root,
                        run_dir,
                        node: &current,
                        log: &mut *log,
                        state: &state,
                        cfg,
                        cancel: &run_cancel,
                        playbook: &playbook,
                        run_id: &run_id,
                    };
                    let scan = inbox_scans.entry(current.clone()).or_default();
                    let poll = inbox_wait::poll(&mut cx, w, scan, elapsed, *timeout_seconds)?;
                    if !matches!(poll, inbox_wait::Poll::Open) {
                        // The visit is over or refused: its scan is dropped
                        // with the node's visit (D4 "The visit").
                        inbox_scans.remove(&current);
                    }
                    inbox_poll = Some(poll);
                }
                let signalled = scripted.map(|w| w == ScriptedWait::Ended).unwrap_or(false)
                    || match wait_for {
                        WaitFor::Timer { seconds } => elapsed >= u128::from(*seconds) * 1000,
                        // We only resolve the wait via an UNCONSUMED signal: how many
                        // signals total have arrived for the key versus how many this node
                        // has already consumed (its WaitSignalled entries in the log). This way a
                        // repeated entry into wait (a loop) is not resolved by a historical, already
                        // consumed signal - a new one is required.
                        WaitFor::Webhook { key } => {
                            let matching = read_signals_after(run_dir, None)?
                                .iter()
                                .filter(|e| &e.cmd.key == key)
                                .count();
                            let consumed = wait_signalled_count(&read_all(run_dir)?, &current);
                            matching > consumed
                        }
                        // An inbox wait is never resolved by a signal (D4 "The
                        // wait arm" item 2).
                        WaitFor::Inbox(_) => false,
                    } && scripted.is_none();
                if let Some(inbox_wait::Poll::Ended { output }) = &inbox_poll {
                    steps += 1;
                    (NodeStatus::Succeeded, output.clone())
                } else if matches!(inbox_poll, Some(inbox_wait::Poll::TimedOut)) {
                    // The end pair (its second line `wait_timeout`) is already
                    // journaled by `poll`; the node just settles.
                    steps += 1;
                    (NodeStatus::TimedOut, "wait timeout".into())
                } else if let Some(inbox_wait::Poll::Failed { reason }) = &inbox_poll {
                    steps += 1;
                    (NodeStatus::Failed, reason.clone())
                } else if signalled {
                    steps += 1;
                    log.append(EventPayload::WaitSignalled {
                        node: current.clone(),
                    })?;
                    // A scripted inbox wait ends with the empty object (D4
                    // "The wait arm" item 3).
                    let output = if matches!(wait_for, WaitFor::Inbox(_)) {
                        "{}".to_string()
                    } else {
                        String::new()
                    };
                    (NodeStatus::Succeeded, output)
                } else if elapsed >= u128::from(*timeout_seconds) * 1000 {
                    steps += 1;
                    log.append(EventPayload::WaitTimeout {
                        node: current.clone(),
                    })?;
                    (NodeStatus::TimedOut, "wait timeout".into())
                } else {
                    // The wait park (routine operations; inbox-waits D4
                    // "Parking"): a long timer or inbox wait in a run that may
                    // release, with nothing else to run and no control
                    // pending, posts the engine's own pause and goes to the
                    // loop top, where the control scan applies it. The drive
                    // itself locks or spawns nothing here; an inbox wait adds
                    // one progress line (below). A webhook wait never parks,
                    // nor an inbox one whose last read failed or whose gap
                    // line is not written: they sleep and decide again.
                    let now = apb_core::clock::now_ms();
                    let seconds = wait_park::park_seconds(wait_for, *timeout_seconds);
                    // Whether this wait's kind may park now (D4 "Parking"
                    // item 1). An inbox wait parks only when its scan is
                    // caught up and nothing was stored since its last read;
                    // an open failure reads as a failed read.
                    let parks = match wait_for {
                        WaitFor::Timer { .. } => true,
                        WaitFor::Webhook { .. } => false,
                        WaitFor::Inbox(w) => match inbox_scans.get(&current) {
                            Some(scan) => {
                                scan.caught_up
                                    && apb_core::connector::inbox::Inbox::open(
                                        &w.connector,
                                        &w.account,
                                    )
                                    .map(|inbox| !scan.read_state.read_due(inbox.log_stamp()))
                                    .unwrap_or(false)
                            }
                            None => false,
                        },
                    };
                    // No due time, no park: a park never carries an unbounded
                    // `until`. A park the scan discarded is not posted again
                    // before the journal or the control channel changed, or
                    // `wait_park::PARK_RETRY` passed (`ParkRetry`).
                    let due =
                        wait_park::due_at_ms(&events, &current, seconds, *timeout_seconds, now)
                            .filter(|_| !park_retry.holds(events.len(), control_cursor));
                    let pause = match due {
                        Some(wake_at_ms) => wait_park::park_request(wait_park::ParkCheck {
                            parks,
                            scripted: scripted.is_some(),
                            scenario: crate::scenario::session::is_scenario(run_dir),
                            alone: state.deferred.is_empty()
                                && frontier.iter().all(|n| n == &current),
                            controls_pending: !read_control_after(run_dir, control_cursor)?
                                .is_empty(),
                            may_release: deferred::may_release(cfg, mode, wake_at_ms, now),
                            guarded: crate::event::latest_run_guard(&events)
                                .is_some_and(|g| g.iter().any(|f| f == "wait_park")),
                            node: &current,
                            wake_at_ms,
                            keep_lock: lock.is_some(),
                        }),
                        None => None,
                    };
                    if let Some(pause) = pause {
                        // The progress line (inbox-waits D4 "Parking" item 3):
                        // right before an inbox wait posts a park, one
                        // `inbox_wait_read` with no `end` and no `output` over
                        // what the visit examined past the position, so the
                        // position equals what the scan examined and the
                        // waker and a resumed drive start after those events.
                        // Written only for an inbox wait (a timer park writes
                        // no progress line) and only once the read's gap line
                        // is in the journal (`parks` above). A timer park's
                        // journal keeps main's shape exactly.
                        let mut appended = 0usize;
                        if let (WaitFor::Inbox(_), Some(scan)) =
                            (wait_for, inbox_scans.get(&current))
                            && let Some(pos) = inbox_wait::position(&events, &current)
                            && scan.after > pos
                        {
                            log.append(EventPayload::InboxWaitRead {
                                node: current.clone(),
                                through_seq: scan.after,
                                examined: scan.examined,
                                end: None,
                                output: None,
                            })?;
                            appended = 1;
                        }
                        // The inbox-waits barrier (D4 "Parking" item 3):
                        // before the park is posted. Every inbox park passes
                        // here, with or without a progress line.
                        #[cfg(any(test, feature = "testing"))]
                        if matches!(wait_for, WaitFor::Inbox(_)) {
                            crate::deadline_hooks::at(
                                crate::deadline_hooks::Hook::InboxWaitBeforePark,
                                run_dir,
                            );
                        }
                        // A park is optional: while the numbering lock stays
                        // busy past its bound nothing is posted, and the wait
                        // sleeps and decides again at its next poll. The
                        // retry's journal length counts the progress line, so
                        // `ParkRetry` compares the journal it will read next.
                        if let Some(seq) = crate::control::post_control_unless_busy(
                            run_dir,
                            crate::control::Control::Pause(pause),
                        )? {
                            park_retry.posted(events.len() + appended, seq);
                            continue;
                        }
                    }
                    std::thread::sleep(AWAIT_CONTROL_POLL);
                    continue;
                }
            }
        } else if let Some(verdict) = fork::failing_barrier(
            &playbook,
            &current,
            &state,
            &active_set(&current, &frontier, &[]),
        ) {
            // A join node whose input branch has failed (spec 8.4), or that
            // requires every branch to succeed and one did not (issue #195): we
            // do not execute the node, we mark it a failure and route it into
            // the usual failure handling (autonomous branching / supervised
            // wake). A refusal is journaled with the inputs it refused on.
            steps += 1;
            log.append(EventPayload::NodeStarted {
                node: current.clone(),
                attempt: 1,
            })?;
            let output = match verdict {
                JoinReadiness::Refused => fork::refuse_join(
                    log,
                    &playbook,
                    &current,
                    &state,
                    &active_set(&current, &frontier, &[]),
                )?,
                _ => "join: upstream branch failed".to_string(),
            };
            (NodeStatus::Failed, output)
        } else if let NodeKind::Playbook {
            playbook: child_ref,
            instruction: node_instr,
            ..
        } = &node_kind
        {
            // A sub-playbook node runs a full child run in-process on this drive
            // thread (spec C). It is NOT is_agent_or_script, so it never enters the
            // parallel fast path; run_playbook_node takes &mut EventLog and appends
            // ChildRunStarted itself (single writer). Intercepted here before
            // execute_node (whose Playbook arm is only a defensive error).
            steps += 1;
            log.append(EventPayload::NodeStarted {
                node: current.clone(),
                attempt: 1,
            })?;
            // A scenario run's child: its scripted result, or a nested
            // scenario run of the child at the same level.
            let (status, output) = match scripted_child(run_dir, &current)? {
                Some(ScriptedChild::Result(status, output)) => (status, output),
                scripted => run_playbook_node(
                    root,
                    run_dir,
                    log,
                    &playbook,
                    cfg,
                    &run_id,
                    &current,
                    child_ref,
                    node_instr.as_deref(),
                    match &scripted {
                        Some(ScriptedChild::Scenario(name)) => Some(name.as_str()),
                        _ => None,
                    },
                )?,
            };
            // A child of an unattended run that failed for want of a person
            // or of budget stops this run too, without its failure route.
            if cfg.unattended
                && status == NodeStatus::Failed
                && let Some(reason) = unattended::child_stop(root, run_dir, &current)
            {
                return Ok(RunResult {
                    run_id,
                    outcome: unattended_stop(log, run_dir, &current, reason, &mut frontier)?,
                });
            }
            (status, output)
        } else if let Some(gate) = {
            // Only a list node with a pilot reads the journal here.
            let piloted = playbook
                .node(&current)
                .and_then(|n| n.list())
                .is_some_and(|l| l.pilot.is_some());
            if piloted {
                let events = read_all(run_dir)?;
                list::pilot::gate_due(&playbook, &events, &current)
            } else {
                None
            }
        } {
            // A list visit's pilot slice settled: the gate asks. No
            // `node_started` or `node_finished` here: the list node's own
            // dispatch writes them.
            // An unattended run never waits at a pilot gate: it fails, or
            // it decides `continue` over a clean slice.
            let auto = if cfg.unattended {
                if pilot_unattended_fails(&gate) {
                    let reason = unattended::hitl("list pilot", &current);
                    return Ok(RunResult {
                        run_id,
                        outcome: unattended_stop(log, run_dir, &current, reason, &mut frontier)?,
                    });
                }
                if let Err(reason) = review_gate::post_unattended(
                    run_dir,
                    &current,
                    &(apb_core::list::PILOT_CONTINUE.to_string(), String::new()),
                )? {
                    return Ok(RunResult {
                        run_id,
                        outcome: unattended_stop(log, run_dir, &current, reason, &mut frontier)?,
                    });
                }
                Some(review_gate::AutoDecision {
                    decision: apb_core::list::PILOT_CONTINUE.to_string(),
                    note: String::new(),
                    by: crate::event::DecidedBy::Unattended,
                })
            } else {
                None
            };
            let gate_node = current.clone();
            let step = review_gate::await_decision(
                &mut review_gate::GateDrive {
                    run_dir,
                    workdir: &workdir,
                    log: &mut *log,
                    playbook: &playbook,
                    current: &mut current,
                    control_cursor: &mut control_cursor,
                    prompt_overrides: &mut prompt_overrides,
                    frontier: &mut frontier,
                },
                // A pilot gate is a `consumes_stamped` gate through
                // `requires_request`, never person-only, never a passkey
                // gate: never `Consume::Nth`.
                review_gate::Consume::Stamped {
                    person_only: false,
                    passkey: false,
                },
                |_log, _events| Ok(list::pilot::request(&playbook, &gate_node, &gate, auto)),
                || Ok(crate::review::form::GateDetail::default()),
            )?;
            match step {
                review_gate::GateStep::Decided(entry) => {
                    // A decision outside the options ends the run.
                    if !apb_core::list::PILOT_OPTIONS.contains(&entry.cmd.decision.as_str()) {
                        let reason = format!(
                            "list `{current}`: `{}` is not a pilot option (continue, revise, stop)",
                            entry.cmd.decision
                        );
                        return Ok(RunResult {
                            run_id,
                            outcome: stop_with_reason(log, &current, reason, &mut frontier)?,
                        });
                    }
                    log.append(review_gate::decided_event(&current, &entry))?;
                    // The next turn dispatches the list node, whose visit
                    // is open: the runner reads the decision from the fold.
                    continue;
                }
                review_gate::GateStep::Moved => continue,
                // A scenario run's person is its scripted decision, posted
                // through the channel every decision surface uses.
                review_gate::GateStep::Waiting if scripted_review(run_dir, &current)? => continue,
                review_gate::GateStep::Waiting => {
                    std::thread::sleep(AWAIT_CONTROL_POLL);
                    continue;
                }
            }
        } else if is_interactive(&playbook, &current) {
            // Interactive agent_task (spec 2026-07-20): the agent may ask the
            // user a question mid-run and the node parks until it is answered.
            // Structured exactly like the human_review branch so it composes
            // with the whole control channel: every park spin does
            // `sleep(AWAIT_CONTROL_POLL); continue;` back to the top-of-loop
            // scan, which keeps applying Pause/Abort/ContextAppend/Patch/
            // Progress/Retry while the question is outstanding. The declare-once
            // and count-based-consumption guards are journal-count based, so
            // they hold across the bounce. Interactive nodes bypass the node
            // cache entirely (a hit would skip the question), so no
            // NodeCacheMiss is journaled for them.
            //
            // `timeout_failed`: set only by the `question_timeout_seconds`
            // expiry-without-`default_answer` case below (Task 5) - the one
            // path in this branch that must fail the node without ever
            // reaching `execute_node`. Every other path either falls through
            // to run an attempt or `continue`s the drive loop directly.
            let events = read_all(run_dir)?;
            let answered = question_answered_count(&events, &current);
            let mut timeout_failed: Option<String> = None;
            // Set by the answer-consumed arm below when the resolved transport
            // is `resume`: carries the captured session + the answer so the
            // fall-through `execute_node` re-enters the agent's own session
            // instead of re-invoking from scratch with a transcript.
            let mut resume_ctx: Option<ResumeContext> = None;

            // Live transport pre-flight (spec 2026-07-20, Task 11). The primary
            // executor's `(agent, interaction)` is snapshotted in the manifest;
            // a `Live` ceiling on claude/claude-code injects the `apb
            // __ask-server` sidecar into the single blocking attempt when the
            // current exe resolves. Otherwise a `Live` ceiling downgrades one
            // tier to `resume` (journaled once per visit at the NodeStarted
            // guard below), which `resume_decision` may further drop to
            // reprompt. Recomputed each drive iteration - cheap, and it never
            // moves mid-run because the manifest is immutable.
            let (prim_agent, prim_interaction) = node_primary_invocation(run_dir, &current)?
                .unwrap_or_else(|| (String::new(), Interaction::Reprompt));
            // Host execution mode (0.23.0): a host task has no CLI transport;
            // its questions come back as `blocked` submissions and an answer
            // round is a reprompt, never a live sidecar or a resumed session.
            let (prim_agent, prim_interaction) = if crate::manifest::run_execution_mode(run_dir)?
                == apb_core::execution::ExecutionMode::Host
            {
                (String::new(), Interaction::Reprompt)
            } else {
                (prim_agent, prim_interaction)
            };
            let live_exe: Option<std::path::PathBuf> = apb_core::fsutil::reexec_exe().ok();
            let live_claude = apb_core::agents::lookup(&prim_agent)
                .is_some_and(|a| a.descriptor().capabilities.live_ask_mcp);
            // An unattended run answers or fails a question at once on the
            // drive thread, so it never injects the live sidecar, which would
            // block the attempt on an answer nobody gives.
            let live_injectable = prim_interaction == Interaction::Live
                && live_claude
                && live_exe.is_some()
                && !cfg.unattended;
            // Downgrade reason when the ceiling is `Live` but injection is
            // unavailable (non-claude agent, or the current exe could not be
            // resolved). `None` when injectable, or the ceiling is not `Live`.
            let live_downgrade_detail: Option<String> = if prim_interaction == Interaction::Live
                && !live_injectable
            {
                Some(if cfg.unattended {
                    format!(
                        "live transport is off in an unattended run; node `{current}` falls back to resume/reprompt"
                    )
                } else if !live_claude {
                    format!(
                        "live transport requires claude/claude-code; agent `{prim_agent}` for node `{current}` falls back to resume/reprompt"
                    )
                } else {
                    format!(
                        "live transport unavailable for node `{current}`: the current exe could not be resolved; falling back to resume/reprompt"
                    )
                })
            } else {
                None
            };
            // The transport actually used for an answer round: a downgraded
            // `Live` becomes `resume` (then resume_decision may drop to
            // reprompt); every other ceiling is used verbatim.
            let effective_interaction = if live_downgrade_detail.is_some() {
                Interaction::Resume
            } else {
                prim_interaction
            };
            // Per-server tool timeout for the sidecar injection: a BACKSTOP
            // strictly larger than `question_timeout_seconds` (the engine
            // enforces that budget on the drive thread), else the large default.
            let live_timeout_ms = match &node_kind {
                NodeKind::AgentTask {
                    question_timeout_seconds,
                    ..
                } => crate::adapter::live_tool_timeout_ms(*question_timeout_seconds),
                _ => crate::adapter::live_tool_timeout_ms(None),
            };
            // A pending (asked-but-unanswered) question means we are parked.
            if question_asked_count(&events, &current) > answered {
                let for_node: Vec<_> = read_answers_after(run_dir, None)?
                    .into_iter()
                    .filter(|a| a.node == current)
                    .collect();
                match for_node.into_iter().nth(answered) {
                    Some(entry) => {
                        // The next answer arrived: consume it (count-based), then
                        // pick the re-invocation transport by the node's resolved
                        // `interaction` ceiling (spec 2026-07-20, Task 7).
                        log.append(EventPayload::QuestionAnswered {
                            node: current.clone(),
                            answer: entry.answer.clone(),
                            answered_by: entry.answered_by.clone(),
                        })?;

                        // The re-invocation transport comes from the pre-flight
                        // `effective_interaction` computed above (the manifest
                        // ceiling, with a `Live` downgrade already folded in and
                        // journaled once per visit at the NodeStarted guard). A
                        // live-injectable node only reaches this answer-round arm
                        // when its agent ignored the tool and printed the marker
                        // instead (the sidecar happy path answers in-attempt and
                        // never parks); `resume_decision(Live)` maps that to
                        // reprompt, which is the marker mechanism itself.
                        //
                        // A resume needs both a captured agent session and a
                        // declarative resume form; either missing downgrades to
                        // reprompt, journaled with the reason (transport is a
                        // ceiling, not a promise). Pre-flight decision.
                        let session = last_attempt_session(&events, &current);
                        let resume_form = crate::invocation::resume_argv(&prim_agent);
                        match resume_decision(
                            effective_interaction,
                            &prim_agent,
                            &current,
                            session.as_ref(),
                            resume_form.as_ref(),
                        ) {
                            ResumeChoice::Resume => {
                                // Resume: hand execute_node the captured session
                                // and the answer as the follow-up prompt; no
                                // transcript, since the agent re-enters its own
                                // session.
                                resume_ctx = Some(ResumeContext {
                                    session: session.expect("resume implies a captured session"),
                                    answer: entry.answer.clone(),
                                });
                            }
                            ResumeChoice::Reprompt { reason } => {
                                if let Some(detail) = reason {
                                    log.append(EventPayload::SupervisorAction {
                                        action: "interaction_downgraded".into(),
                                        node: Some(current.clone()),
                                        detail,
                                    })?;
                                }
                                let ov = build_reprompt_override(
                                    run_dir, &run_id, &state, cfg, &playbook, &events, &current,
                                )?;
                                prompt_overrides.insert(current.clone(), ov);
                            }
                        }
                        // Fall through to run the next attempt below.
                    }
                    None => {
                        // Still waiting: check whether `question_timeout_seconds`
                        // has elapsed for the pending question (spec
                        // 2026-07-20, Task 5). With a `default_answer`, post it
                        // through `post_answer_if_unanswered` (`answered_by:
                        // "timeout"` bypasses the `answer_by: human` policy,
                        // per spec Exact answer semantics), then bounce and
                        // let the next iteration's normal count-based
                        // consumption above pick it up. Without one, stop
                        // parking and fail the node outright: a node that
                        // declares a timeout with no default has nothing
                        // sensible to proceed with.
                        // An unattended run answers with the default at once,
                        // or fails without one.
                        if cfg.unattended {
                            match unattended::question(&playbook, &current) {
                                Ok(ans) => {
                                    post_answer_if_unanswered(
                                        run_dir,
                                        &current,
                                        &ans,
                                        unattended::ANSWERED_BY,
                                        answered,
                                    )?;
                                    continue;
                                }
                                Err(reason) => {
                                    return Ok(RunResult {
                                        run_id,
                                        outcome: unattended_stop(
                                            log,
                                            run_dir,
                                            &current,
                                            reason,
                                            &mut frontier,
                                        )?,
                                    });
                                }
                            }
                        }
                        // A scenario run's person answers the question as
                        // scripted, or lets it time out (due at once).
                        let scripted = scripted_question(run_dir, &current)?;
                        if let Some(Some(ans)) = &scripted {
                            post_answer_if_unanswered(
                                run_dir,
                                &current,
                                ans,
                                crate::scenario::session::SCENARIO_AGENT,
                                answered,
                            )?;
                            continue;
                        }
                        let (question_timeout_seconds, default_answer) = match &node_kind {
                            NodeKind::AgentTask {
                                question_timeout_seconds,
                                default_answer,
                                ..
                            } => (*question_timeout_seconds, default_answer.clone()),
                            _ => (None, None),
                        };
                        let expired = scripted.is_some()
                            || match (
                                question_timeout_seconds,
                                question_active_ms(&events, &current, apb_core::clock::now_ms()),
                            ) {
                                (Some(secs), Some(open_ms)) => open_ms >= u128::from(secs) * 1000,
                                _ => false,
                            };
                        if !expired {
                            std::thread::sleep(AWAIT_CONTROL_POLL);
                            continue;
                        }
                        match default_answer {
                            Some(ans) => {
                                // `answered` is the node's answer count as
                                // observed by the read at the top of this
                                // branch - exactly the count that made
                                // `for_node.into_iter().nth(answered)` return
                                // `None` above. `post_answer_if_unanswered`
                                // re-checks it under a lock right before
                                // appending, closing the TOCTOU: a
                                // human/supervisor answer that lands in the
                                // gap between that read and this post makes
                                // the recheck fail, so this posts nothing and
                                // the genuine answer is what gets consumed.
                                post_answer_if_unanswered(
                                    run_dir, &current, &ans, "timeout", answered,
                                )?;
                                std::thread::sleep(AWAIT_CONTROL_POLL);
                                continue;
                            }
                            None => {
                                steps += 1;
                                let secs = question_timeout_seconds.unwrap_or(0);
                                timeout_failed = Some(format!(
                                    "interactive node `{current}` timed out after {secs}s waiting for an answer and has no default_answer"
                                ));
                            }
                        }
                    }
                }
            }
            // Live crash-recovery guard (final-fix-wave Finding 1, spec
            // 2026-07-20-interactive-nodes). Covers exactly this window: on the
            // live transport the sidecar wrote its question to questions.jsonl
            // (post_question) but drive crashed before its on_tick observation
            // journaled the matching QuestionAsked. On resume the journal shows
            // question_asked_count == 0, so the park arm above did not fire and
            // we are one step from spawning a FRESH live attempt - whose new
            // sidecar would compute its answer tail from the current (zero)
            // count and could swallow the orphaned question's answer as its
            // own, then journal the orphan afterwards: a mis-delivery. Instead,
            // adopt the orphaned channel entry: journal QuestionAsked from it,
            // raise the wake, and bounce to the top-of-loop scan so the next
            // iteration parks and the answer is delivered by re-invocation (the
            // reprompt transcript path), never a fresh live attempt racing the
            // orphan. Gated on `live_injectable`: only the live path posts to
            // the channel from inside the agent process ahead of the journal;
            // the marker/reprompt path journals QuestionAsked itself before it
            // ever posts. The `question_asked_count <= answered` check means we
            // never reached the park arm (so this is a fresh attempt, not a
            // consumed-answer re-invocation), and `node_has_unanswered_channel_question`
            // is what tells the orphan apart from the normal live happy path
            // (where the channel is still empty at this point).
            if timeout_failed.is_none()
                && live_injectable
                && resume_ctx.is_none()
                && question_asked_count(&events, &current) <= answered
                && node_has_unanswered_channel_question(run_dir, &current)?
            {
                let answered_in_channel = read_answers_after(run_dir, None)?
                    .into_iter()
                    .filter(|a| a.node == current)
                    .count();
                if let Some(orphan) = read_questions_after(run_dir, None)?
                    .into_iter()
                    .filter(|q| q.node == current)
                    .nth(answered_in_channel)
                {
                    log.append(EventPayload::QuestionAsked {
                        node: current.clone(),
                        question: orphan.question,
                        options: orphan.options,
                    })?;
                    crate::event::raise_wake(
                        run_dir,
                        log,
                        WakeTrigger::Anomaly,
                        &current,
                        "interactive question",
                    )?;
                    continue;
                }
            }
            if let Some(msg) = timeout_failed {
                (NodeStatus::Failed, msg)
            } else {
                // Run one agent attempt. NodeStarted is journaled once per node
                // visit (guarded by started-vs-finished counts, like the wait
                // branch): the first attempt of a visit emits it; a
                // re-invocation after an answer does not (the visit is still
                // open).
                if node_started_count(&events, &current) <= node_finished_count(&events, &current) {
                    steps += 1;
                    log.append(EventPayload::NodeStarted {
                        node: current.clone(),
                        attempt: 1,
                    })?;
                    // Journal the live->resume downgrade once per visit (spec
                    // 2026-07-20, Task 11): the ceiling was `Live` but injection
                    // is unavailable (non-claude agent or the exe did not
                    // resolve), so this visit runs the marker/resume path
                    // instead. Placed under the first-attempt guard so it fires
                    // exactly once, before the marker attempt runs.
                    if let Some(detail) = &live_downgrade_detail {
                        log.append(EventPayload::SupervisorAction {
                            action: "interaction_downgraded".into(),
                            node: Some(current.clone()),
                            detail: detail.clone(),
                        })?;
                    }
                }
                let override_prompt = prompt_overrides.remove(&current);
                // Whether THIS attempt is a resume re-invocation: a runtime
                // failure of a resume attempt downgrades to reprompt for the
                // SAME answer round (below), at most once (the reprompt attempt
                // that follows is not a resume attempt, so it never re-downgrades
                // - no transport ping-pong).
                let resume_attempt = resume_ctx.is_some();
                let outcome = {
                    let journal = Journal::new(&mut *log);
                    dispatch::execute(
                        &NodeCtx {
                            playbook: &playbook,
                            run_dir,
                            workdir: &workdir,
                            run_id: &run_id,
                            state: &state,
                            cfg,
                            cancel: &run_cancel,
                            env_scrub: &env_scrub,
                            journal: &journal,
                            decisions: decisions.as_ref(),
                        },
                        &current,
                        ExecOptions {
                            override_prompt,
                            // Resume context set by the answer-consumed arm
                            // above; `None` on the first attempt of a visit
                            // and on the reprompt path.
                            resume: resume_ctx.take(),
                            // Live sidecar (spec 2026-07-20, Task 11):
                            // injected only when the ceiling is `Live` on
                            // claude and the exe resolved; a downgrade hands
                            // `None` and the marker path runs. Rebuilt per
                            // attempt so each re-invocation of an injectable
                            // node points the sidecar at the right exe.
                            live: live_injectable.then(|| LiveContext {
                                exe: live_exe
                                    .clone()
                                    .expect("live_injectable implies a resolved exe"),
                                timeout_ms: live_timeout_ms,
                            }),
                            track_provenance: true,
                            // A delayed retry that is due continues its
                            // execution (the hold above admits no other).
                            continuation: state
                                .deferred
                                .get(&current)
                                .map(deferred::RetryContinuation::of),
                            ..ExecOptions::default()
                        },
                    )?
                };
                match outcome {
                    AttemptOutcome::Finished {
                        status,
                        output,
                        events: evs,
                    } => {
                        for ev in evs {
                            log.append(ev)?;
                        }
                        // Live final sweep (spec 2026-07-20, Task 11): the answer
                        // that unblocked the agent may have landed in the last
                        // poll window before the process exited, so observe once
                        // more to journal its `QuestionAnswered`. Idempotent and
                        // count-based, so it never double-writes what `on_tick`
                        // already journaled during the attempt.
                        if live_injectable {
                            let journal = Journal::new(&mut *log);
                            observe_live_channels(run_dir, &current, &journal)?;
                        }
                        // Abandoned-question edge (spec 2026-07-20, Task 11 fix):
                        // a live agent that finished cleanly while a question was
                        // still open (it answered its own way and moved on, or
                        // never waited for the answer) would otherwise leave
                        // silence. Record it so the run report shows what
                        // happened. Gated on a SUCCEEDED finish: a FAILED finish
                        // with an open question is already told by the failure
                        // itself - most notably the question-timeout-without-
                        // default path, whose node-named failure covers it.
                        if live_injectable && status == NodeStatus::Succeeded {
                            let ev = read_all(run_dir)?;
                            if question_asked_count(&ev, &current)
                                > question_answered_count(&ev, &current)
                            {
                                log.append(EventPayload::SupervisorAction {
                                    action: "question_abandoned".into(),
                                    node: Some(current.clone()),
                                    detail: format!(
                                        "live node `{current}` finished with an unanswered question still open"
                                    ),
                                })?;
                            }
                        }
                        // Runtime resume failure (spec 2026-07-20, Task 7): the
                        // resume invocation ran but failed (spawn/transport-init
                        // error, an invalid/expired session, or an agent error on
                        // the resume form - drive cannot cheaply tell an agent-
                        // logic failure from a resume-form failure, so it
                        // downgrades on ANY failure class here, which is safe: a
                        // reprompt retry is merely more expensive). The answer is
                        // already consumed, so downgrade to reprompt and re-run
                        // the SAME answer round via the transcript instead of
                        // failing the node. The follow-up reprompt attempt is not
                        // a resume attempt, so its own failure follows normal
                        // retry/failure handling.
                        // A read-only node whose resumed attempt changed its
                        // tree is never run again: the reprompt would start
                        // from a tree it was not asked to read.
                        if resume_attempt
                            && matches!(status, NodeStatus::Failed | NodeStatus::TimedOut)
                            && !last_attempt_read_only_violated(&read_all(run_dir)?, &current)
                        {
                            log.append(EventPayload::SupervisorAction {
                                action: "interaction_downgraded".into(),
                                node: Some(current.clone()),
                                detail: format!(
                                    "resume re-invocation failed for node `{current}` ({}); retrying the same answer round via reprompt",
                                    output.trim()
                                ),
                            })?;
                            let ov = build_reprompt_override(
                                run_dir, &run_id, &state, cfg, &playbook, &events, &current,
                            )?;
                            prompt_overrides.insert(current.clone(), ov);
                            continue;
                        }
                        // Fall to the shared tail (NodeFinished + frontier advance).
                        (status, output)
                    }
                    AttemptOutcome::Suspended { question, options } => {
                        // Declare the question once per suspension
                        // (journal-count based, so it survives the loop
                        // bounce), raise a wake so a waiting supervisor
                        // returns (Task 8), then bounce to the top-of-loop
                        // scan; the next iteration parks.
                        let events = read_all(run_dir)?;
                        if question_asked_count(&events, &current)
                            <= question_answered_count(&events, &current)
                        {
                            let attempt = attempt_started_count(
                                &events,
                                crate::exec_key::ExecKey::node(&current),
                            ) as u32;
                            // Idempotent channel post: skip if a crash between
                            // a prior post_question and its QuestionAsked
                            // already left an unanswered question for this
                            // node in questions.jsonl.
                            if !node_has_unanswered_channel_question(run_dir, &current)? {
                                post_question(
                                    run_dir,
                                    &current,
                                    attempt,
                                    &question,
                                    options.clone(),
                                )?;
                            }
                            log.append(EventPayload::QuestionAsked {
                                node: current.clone(),
                                question,
                                options,
                            })?;
                            crate::event::raise_wake(
                                run_dir,
                                log,
                                WakeTrigger::Anomaly,
                                &current,
                                "interactive question",
                            )?;
                        }
                        continue;
                    }
                    // A quota pause (issue #200), as in the sequential arm.
                    AttemptOutcome::EnginePaused { pause, events } => {
                        for ev in events {
                            log.append(ev)?;
                        }
                        match unattended::billing_hold(&pause, &current).filter(|_| cfg.unattended)
                        {
                            Some(reason) => billing_stop = Some((current.clone(), reason)),
                            None => {
                                engine_pause(run_dir, &current, pause, &mut |e| {
                                    log.append(e).map(|_| ())
                                })?;
                            }
                        }
                        continue;
                    }
                    // Its retry waits: the hold at the top of the loop keeps
                    // it back until it is due.
                    AttemptOutcome::Deferred { events } => {
                        for ev in events {
                            log.append(ev)?;
                        }
                        continue;
                    }
                    // An interactive node is never a list node (V85).
                    AttemptOutcome::Halted { .. } => {
                        return Err(EngineError::Invalid(format!(
                            "interactive node `{current}` cannot run as a list"
                        )));
                    }
                }
            }
        } else {
            steps += 1;
            // A delayed retry that is due continues its open execution: no
            // new start and no cache lookup (the hold above admits no other).
            let continuation = state
                .deferred
                .get(&current)
                .map(deferred::RetryContinuation::of);
            if continuation.is_none() {
                log.append(EventPayload::NodeStarted {
                    node: current.clone(),
                    attempt: 1,
                })?;
            }
            // Node cache (spec 2026-07-19), through the per-node unit both drive
            // arms share (`cache::probe` / `cache::settle`, spec 2026-08-05
            // section 1.4). `probe` returns a plain `Miss { ctx: None }` for any
            // non-cacheable node, in which case this collapses to the plain
            // execute path. On a hit we skip execution entirely; on a miss we
            // execute and then let `settle` decide whether the result is stored.
            let probe = match continuation {
                Some(_) => cache::CacheProbe::Miss {
                    ctx: None,
                    events: Vec::new(),
                },
                None => cache::probe(
                    &playbook,
                    &current,
                    run_dir,
                    &workdir,
                    &run_id,
                    &state,
                    cfg,
                    cache::ProbeContext {
                        store_root: Some(root),
                        ..Default::default()
                    },
                )?,
            };
            let (cache_ctx, hit) = match probe {
                cache::CacheProbe::Hit {
                    output,
                    artifacts,
                    events,
                } => {
                    for ev in events {
                        log.append(ev)?;
                    }
                    node_artifacts = artifacts;
                    node_cache_hit = true;
                    (None, Some((NodeStatus::Succeeded, output)))
                }
                cache::CacheProbe::Miss { ctx, events } => {
                    for ev in events {
                        log.append(ev)?;
                    }
                    (ctx, None)
                }
            };
            if let Some(hit) = hit {
                hit
            } else {
                let override_prompt = prompt_overrides.remove(&current);
                // This execution's own kill flag: an Abort and a `--now` pause
                // (issue #200) both latch it, and `pause_now` tells them apart.
                let node_kill = Arc::new(AtomicBool::new(false));
                let _node_fan = fanout.register_pausable(&node_kill);
                // The journal borrows `log` for the duration of execute_node so the
                // node can append attempt_started at spawn time; the block scopes
                // that borrow so `log` is free again for the return-batch writes.
                let outcome = {
                    let journal = Journal::new(&mut *log);
                    dispatch::execute(
                        &NodeCtx {
                            playbook: &playbook,
                            run_dir,
                            workdir: &workdir,
                            run_id: &run_id,
                            state: &state,
                            cfg,
                            cancel: &node_kill,
                            env_scrub: &env_scrub,
                            journal: &journal,
                            decisions: decisions.as_ref(),
                        },
                        &current,
                        // Non-interactive nodes never resume and never run
                        // the live sidecar; a list node reads the stop flags
                        // between its items.
                        ExecOptions {
                            override_prompt,
                            track_provenance: true,
                            stop: Some(&exec_stop),
                            max_parallel: cache::resolved_max_parallel(&playbook, cfg),
                            control_after: control_cursor,
                            budget: Some(&gate),
                            continuation,
                            ..ExecOptions::default()
                        },
                    )?
                };
                let (st, out, evs) = match outcome {
                    AttemptOutcome::Finished {
                        status,
                        output,
                        events,
                    } => (status, output, events),
                    // Only interactive nodes suspend, and they are handled by the
                    // dedicated branch above, never here (this is defensive).
                    AttemptOutcome::Suspended { .. } => {
                        return Err(EngineError::Invalid(format!(
                            "non-interactive node `{current}` produced a question suspension"
                        )));
                    }
                    // A quota pause (issue #200): no `node_finished`; the
                    // control scan applies the pause and ends the drive.
                    AttemptOutcome::EnginePaused { pause, events } => {
                        for ev in events {
                            log.append(ev)?;
                        }
                        match unattended::billing_hold(&pause, &current).filter(|_| cfg.unattended)
                        {
                            Some(reason) => billing_stop = Some((current.clone(), reason)),
                            None => {
                                engine_pause(run_dir, &current, pause, &mut |e| {
                                    log.append(e).map(|_| ())
                                })?;
                            }
                        }
                        continue;
                    }
                    // A list node stopped between items for a pause: no
                    // `node_finished`; the control scan applies the pause.
                    // A retry that waits: the hold at the top of the loop
                    // keeps the node back until it is due.
                    AttemptOutcome::Halted { events } | AttemptOutcome::Deferred { events } => {
                        for ev in events {
                            log.append(ev)?;
                        }
                        continue;
                    }
                };
                for ev in evs {
                    log.append(ev)?;
                }
                // A `--now` pause cut the node short (issue #200): journal an
                // interrupted attempt and no `node_finished`, then go back to
                // the control scan, which applies the pause and ends the drive.
                if st == NodeStatus::Cancelled
                    && !pause_short_circuited
                    && journal::interrupted_by_pause(&pause_now, &run_cancel)
                {
                    pause_short_circuited = true;
                    journal::journal_interrupted(
                        &Journal::new(&mut *log),
                        run_dir,
                        crate::exec_key::ExecKey::node(&current),
                    )?;
                    continue;
                }
                // Declared-artifact capture and cache admission, the same unit
                // the batch path uses.
                let (captured, settle_events) = cache::settle(
                    cache_ctx.as_ref(),
                    &playbook,
                    run_dir,
                    &workdir,
                    &run_id,
                    &current,
                    st,
                    &out,
                );
                node_artifacts = captured;
                for ev in settle_events {
                    log.append(ev)?;
                }
                (st, out)
            }
        };
        // The inbox-waits barrier (D4): between a wait's end (`wait_signalled`
        // or `wait_timeout`, the only outcomes of the wait branch that reach
        // this tail) and the `node_finished` below, for every wait kind. A
        // wait that is still open (a park or a sleep) continues above and
        // never reaches this.
        #[cfg(any(test, feature = "testing"))]
        if matches!(node_kind, NodeKind::Wait { .. }) {
            crate::deadline_hooks::at(crate::deadline_hooks::Hook::WaitBeforeNodeFinished, run_dir);
        }
        let taken = match node_unsnapshotted {
            true => None,
            false => result::of_node(
                &playbook,
                run_dir,
                &workdir,
                &current,
                status,
                &output,
                node_cache_hit,
            ),
        };
        result::journal(taken, |stamp| {
            log.append(EventPayload::node_settled(
                current.clone(),
                status.as_str(),
                1,
                output.clone(),
                node_artifacts,
                stamp,
            ))
        })?;
        // Judge edges of this node (issue #165 Part 7), journaled before routing.
        judge::decide_edges(
            &playbook,
            run_dir,
            &current,
            status,
            decisions.as_ref(),
            &Journal::new(&mut *log),
        )?;

        rebuild_context_md(run_dir)?;

        // Attribute any progress the agent posted while `current` was executing
        // to `current`, before the frontier advances to the successor (B2).
        control_cursor =
            drain_progress_after_execute(run_dir, log, control_cursor, Some(current.as_str()))?;

        // A stop landed while this node was in flight (Task 8): the watcher
        // set the cancel flag and the agent's process tree was killed, so the
        // status just journaled is the wreckage of an interrupted node, not a
        // verdict on the work. Go straight back to the top-of-loop control
        // scan, which applies the pending Abort exactly as it always has and
        // returns Aborted. Without this hop that status would first be routed
        // through the pause/wake/failure handling below and the run would
        // finalize as Paused or Failed instead of Aborted.
        if !cancel_short_circuited && stop_landed(run_dir, control_cursor, &halt, &run_cancel)? {
            cancel_short_circuited = true;
            continue;
        }

        // unknown/interrupted halt progression (Phase 2 without supervisor - run pauses).
        if matches!(status, NodeStatus::Unknown | NodeStatus::Interrupted) {
            log.append(crate::pause::engine_paused(format!(
                "node `{current}` ended with status {}",
                status.as_str()
            )))?;
            return Ok(RunResult {
                run_id,
                outcome: RunStatus::Paused,
            });
        }

        // Supervisor mode: a failed/timed-out node raises a wake and waits for a
        // supervisor command instead of autonomously taking a fallback edge.
        if mode.parks_on_failure() && matches!(status, NodeStatus::Failed | NodeStatus::TimedOut) {
            match park_for_supervisor(
                root,
                run_dir,
                log,
                cfg,
                &mut playbook,
                &mut current,
                &mut control_cursor,
                &mut prompt_overrides,
                &mut frontier,
                &mut last_applied_patch,
                status,
                &output,
                decisions.as_ref(),
            )? {
                WakeOutcome::Terminal(outcome) => {
                    if outcome == RunStatus::Aborted {
                        crate::run_end::record(run_dir);
                    }
                    return Ok(RunResult { run_id, outcome });
                }
                // Every directive the park resumes on (a retry, a
                // continue-from, a patch) runs `current` again: the same
                // revival as a batch retry (issue #203).
                // No head rebuild: the frontier is still the drive's own,
                // and the parked node's own routing is what the directive
                // decided against.
                WakeOutcome::Resumed {
                    definition: replaced,
                } => {
                    // A patch replaced the definition the drive executes:
                    // the inbox scans are dropped at the top of the loop, the
                    // one place that receives the signal.
                    definition = replaced;
                    revive::revive(
                        log,
                        &playbook,
                        &read_all(run_dir)?,
                        std::slice::from_ref(&current),
                        &mut frontier,
                        &[],
                    )?;
                    continue;
                }
            }
        }

        // A refused finish of a supervised run parked above like every
        // other refused node; without a supervisor it ends the run here.
        if let Some(reason) = finish_refused {
            return Ok(RunResult {
                run_id,
                outcome: stop_with_reason(log, &current, reason, &mut frontier)?,
            });
        }

        // Check max_loops budget only for condition-nodes and only after
        // their NodeFinished has already been written to the log.
        if let NodeKind::Condition {
            max_loops: Some(limit),
        } = &node_kind
        {
            let visits = cond_visits.entry(current.clone()).or_insert(0);
            *visits += 1;
            if *visits > *limit {
                // Budget exhausted: if the playbook author has a fallback path
                // (fallback edge from this node) - go there, this is a deliberate loop exit.
                let fallback = playbook
                    .edges
                    .iter()
                    .position(|e| e.from == current && e.fallback);
                match fallback {
                    Some(index) => {
                        let e = &playbook.edges[index];
                        let address = apb_core::edge_address::rendered_at(&playbook, index)
                            .into_iter()
                            .collect();
                        // The budget-exhausted condition node jumps over its
                        // `fallback` edge without going through
                        // `advance_frontier`, so nothing in the journal
                        // recorded where the run went. `uncounted: true` keeps
                        // accounting exactly as it is: a bounded fallback edge
                        // is still not counted here, which is pre-existing and
                        // deliberately left alone rather than silently fixed in
                        // this change.
                        log.append(EventPayload::hop(&current, &e.to, false, true, address))?;
                        crate::diagnostics::route::record_loop_exit(
                            log, &playbook, &current, index,
                        );
                        current = e.to.clone();
                        continue;
                    }
                    None => {
                        // No fallback path - the run fails without waiting for
                        // the hard max_steps limit.
                        deferred::cancel_open(log)?;
                        finish_hooks::finish_hooks(log, run_dir, false);
                        log.append(EventPayload::RunFinished {
                            outcome: "failed".into(),
                        })?;
                        return Ok(RunResult {
                            run_id,
                            outcome: RunStatus::Failed,
                        });
                    }
                }
            }
        }

        // A fork's branch-failure policy (issue #195) takes this failure over:
        // journaled before the routing below reads the state.
        let fork_failure = match matches!(status, NodeStatus::Failed | NodeStatus::TimedOut) {
            true => fork::detect(
                &playbook,
                &current,
                status,
                mode,
                &RunState::fold(&read_all(run_dir)?),
            ),
            false => None,
        };
        if let Some(f) = &fork_failure {
            fork::begin(log, f)?;
        }
        let state_now = RunState::fold(&read_all(run_dir)?);
        let routes = !parallel::successors(&playbook, &current, &state_now).is_empty();

        // A join refused under `require: all_succeeded` (issue #195) with no
        // failure route to take: the run fails with the refusal as its reason,
        // whatever `defaults.on_failure` says short of naming a handler.
        if !routes
            && state_now.refused_joins.contains(&current)
            && !fork_failure
                .as_ref()
                .is_some_and(fork::ForkFailure::fails_fast)
            && playbook.defaults.on_failure.target_for(&current).is_none()
        {
            return Ok(RunResult {
                run_id,
                outcome: stop_on_unhandled_failure(log, &current, &output, &mut frontier)?,
            });
        }

        // The declared failure policy (spec 2026-07-26): the node failed and
        // nothing takes that failure. A `fail_fast` fork already routed it.
        if !routes
            && !fork_failure
                .as_ref()
                .is_some_and(fork::ForkFailure::fails_fast)
            && matches!(status, NodeStatus::Failed | NodeStatus::TimedOut)
        {
            // Without a handler (`route`, the default, or `stop`, or the
            // handler's own failure) the run stops at the node, even when
            // another branch is still in the frontier: a failure nothing
            // takes must not be outlived by a sibling and reported as
            // success, and an unconditional edge does not carry it.
            if playbook.defaults.on_failure.target_for(&current).is_none() {
                record_stopped_route(log, &playbook, &current, &state_now);
                return Ok(RunResult {
                    run_id,
                    outcome: stop_on_unhandled_failure(log, &current, &output, &mut frontier)?,
                });
            }
            if let Some(target) = playbook.defaults.on_failure.target_for(&current)
                && !frontier.iter().any(|n| n == target)
            {
                // A route the author declared once instead of drawing it from
                // every node: join the frontier exactly as an explicit failure
                // edge into the same node would have - and be journaled like one.
                journal_policy_route(log, &current, target)?;
                frontier.push(target.to_string());
            }
        }

        advance_frontier(&playbook, &current, &state_now, &mut frontier, &[], log)?;
        // Before the fork policy settles, as on the batch path: `state_now`
        // predates the settle, so a join it cancels must already be on the
        // frontier for the settle to see it, never pushed back after it.
        reoffer_revived_joins(&playbook, &state_now, log, &current, &[], &mut frontier)?;
        if let Some(f) = &fork_failure {
            fork::settle(&playbook, run_dir, log, f, &mut frontier)?;
        }
        if frontier.is_empty() && status != NodeStatus::Succeeded {
            // Branch completed with no ready successors and no other active
            // branches: dead-end (or unready join with no chance) - not finish.
            // A failure nothing routes stopped above; a failed node reaches
            // this only when a `fail_fast` fork's settle or a join that is not
            // ready leaves nothing to run.
            return Err(EngineError::Invalid(format!(
                "node `{current}` has no outgoing edge and is not finish"
            )));
        }
        if frontier.is_empty() {
            // A node that succeeded (a review that was decided) with no edge
            // left: the run fails like any unhandled failure, naming the
            // node, its decision or status and the bounded edges it spent.
            let reason = dead_end_reason(&playbook, &current, status, &output, &state_now);
            return Ok(RunResult {
                run_id,
                outcome: stop_with_reason(log, &current, reason, &mut frontier)?,
            });
        }
        // Take the next active head (FIFO - deterministic order
        // by edge declaration).
        current = frontier.remove(0);
    }
}

/// Whether a stop landed while a node was in flight: the watcher's `cancel`
/// flag, or an `Abort` the watcher has not polled yet. The watcher reads the
/// queue once every `WATCH_INTERVAL`, and a sub-playbook node ends sooner
/// than that: the stop reaches its child through the child's own watcher,
/// and the child's drive returns aborted to this one while this run's
/// watcher still sleeps. The queue is read too then, past the drive's own
/// `cursor` (one source of truth: an `Abort` the drive already applied is
/// no stop), through [`control_after_whole_lines`], and both flags are
/// latched here as the watcher would have them: `halt` first, then
/// `run_cancel`, the order every reader relies on. Only an Abort is a stop
/// here: a pause mid-node leaves the node's status to the routing below. A
/// queue that does not read propagates its error, as any control read of
/// the drive does.
fn stop_landed(
    run_dir: &Path,
    cursor: Option<u64>,
    halt: &AtomicBool,
    run_cancel: &AtomicBool,
) -> Result<bool, EngineError> {
    if run_cancel.load(Ordering::SeqCst) {
        return Ok(true);
    }
    let abort_pending = control_after_whole_lines(run_dir, cursor)?
        .iter()
        .any(|e| matches!(e.cmd, Control::Abort { .. }));
    if abort_pending {
        halt.store(true, Ordering::SeqCst);
        run_cancel.store(true, Ordering::SeqCst);
    }
    Ok(abort_pending)
}

/// The control entries past `cursor`, read for [`stop_landed`] alone. A
/// poster writes a whole line in one write, so a last line without its
/// newline is one being appended right now: the read stops there, and the
/// top-of-loop scan reads it whole. A line that ends with its newline and
/// does not parse fails as in [`read_control_after`], which every writer
/// and every other reader keeps using unchanged.
fn control_after_whole_lines(
    run_dir: &Path,
    cursor: Option<u64>,
) -> Result<Vec<crate::control::ControlEntry>, EngineError> {
    use std::io::BufRead;
    let path = run_dir.join("control.jsonl");
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let mut reader = std::io::BufReader::new(std::fs::File::open(&path)?);
    let mut out = Vec::new();
    let mut raw = String::new();
    loop {
        raw.clear();
        if reader.read_line(&mut raw)? == 0 || !raw.ends_with('\n') {
            return Ok(out);
        }
        if raw.trim().is_empty() {
            continue;
        }
        let entry: crate::control::ControlEntry =
            serde_json::from_str(&raw).map_err(|e| EngineError::Yaml(e.to_string()))?;
        if cursor.is_none_or(|c| entry.seq > c) {
            out.push(entry);
        }
    }
}

/// Whether `node`, as `current`, parks the sequential arm until a person or
/// a signal moves it: a review, a publish consent, a wait, or an
/// interactive node with a question out.
fn parks_the_drive(playbook: &Playbook, node: &str, events: &[Event]) -> bool {
    match playbook.node(node).map(|n| &n.kind) {
        Some(NodeKind::HumanReview { .. } | NodeKind::Publish { .. } | NodeKind::Wait { .. }) => {
            true
        }
        Some(_) => {
            is_interactive(playbook, node)
                && question_asked_count(events, node) > question_answered_count(events, node)
        }
        None => false,
    }
}

#[cfg(test)]
mod max_parallel_tests {
    use super::*;

    fn playbook(defaults: &str) -> Playbook {
        Playbook::from_yaml(&format!(
            "schema: 1\nid: mp\nname: MP\nversion: 1.0.0\n{defaults}\
             nodes:\n  - {{ id: start, type: start }}\n  \
             - {{ id: done, type: finish, outcome: success }}\nedges:\n  \
             - {{ from: start, to: done }}\n"
        ))
        .expect("fixture playbook parses")
    }

    fn cfg(max_parallel: Option<usize>) -> RunConfig {
        RunConfig {
            max_parallel,
            ..Default::default()
        }
    }

    #[test]
    fn neither_playbook_nor_run_declares_a_cap() {
        assert_eq!(
            cache::resolved_max_parallel(&playbook(""), &cfg(None)),
            DEFAULT_MAX_PARALLEL
        );
    }

    #[test]
    fn the_run_cap_applies_when_the_playbook_is_silent() {
        // The RunOptions value arrives here through the persisted RunConfig,
        // which is what a detached driver reads back.
        assert_eq!(
            cache::resolved_max_parallel(&playbook(""), &cfg(Some(2))),
            2
        );
    }

    #[test]
    fn the_authored_cap_wins_over_the_run_cap() {
        let pb = playbook("defaults:\n  max_parallel: 3\n");
        assert_eq!(cache::resolved_max_parallel(&pb, &cfg(Some(8))), 3);
        assert_eq!(cache::resolved_max_parallel(&pb, &cfg(None)), 3);
    }

    #[test]
    fn a_declared_zero_serializes_instead_of_admitting_nothing() {
        // 0 must never mean "no slots at all", which would wedge every batch.
        assert_eq!(
            cache::resolved_max_parallel(&playbook("defaults:\n  max_parallel: 0\n"), &cfg(None)),
            1
        );
        assert_eq!(
            cache::resolved_max_parallel(&playbook(""), &cfg(Some(0))),
            1
        );
    }
}

#[cfg(test)]
mod interaction_tests {
    use super::*;

    fn form() -> Vec<String> {
        vec!["--resume".to_string(), "{session}".to_string()]
    }

    #[test]
    fn resume_when_session_and_form_present() {
        let s = "sess-1".to_string();
        let f = form();
        assert!(matches!(
            resume_decision(Interaction::Resume, "claude", "ask", Some(&s), Some(&f)),
            ResumeChoice::Resume
        ));
    }

    #[test]
    fn downgrade_when_no_session() {
        let f = form();
        match resume_decision(Interaction::Resume, "claude", "ask", None, Some(&f)) {
            ResumeChoice::Reprompt { reason: Some(r) } => {
                assert!(
                    r.contains("session"),
                    "reason names the missing session: {r}"
                );
            }
            other => panic!("expected a downgrade reason, got {other:?}"),
        }
    }

    #[test]
    fn downgrade_when_session_but_no_resume_form() {
        // The defensive branch the reviewer flagged: a captured session but no
        // resume form. No built-in agent reaches it (every agent that captures a
        // session also has a resume form), so it is covered here at unit level.
        let s = "sess-1".to_string();
        match resume_decision(Interaction::Resume, "customx", "ask", Some(&s), None) {
            ResumeChoice::Reprompt { reason: Some(r) } => {
                assert!(
                    r.contains("resume form") && r.contains("customx"),
                    "reason names the missing resume form and the agent: {r}"
                );
            }
            other => panic!("expected a no-resume-form downgrade, got {other:?}"),
        }
    }

    #[test]
    fn reprompt_ceiling_never_downgrades() {
        // A `reprompt` ceiling reprompts with no journaled reason even when a
        // session and form are present.
        let s = "sess-1".to_string();
        let f = form();
        assert!(matches!(
            resume_decision(Interaction::Reprompt, "agy", "ask", Some(&s), Some(&f)),
            ResumeChoice::Reprompt { reason: None }
        ));
    }
}

#[cfg(test)]
mod stop_landed_tests {
    use super::*;

    fn abort(reason: &str) -> Control {
        Control::Abort {
            reason: reason.into(),
            by: None,
            graceful: true,
        }
    }

    fn landed(run_dir: &Path, cursor: Option<u64>) -> (bool, bool, bool) {
        let halt = AtomicBool::new(false);
        let run_cancel = AtomicBool::new(false);
        (
            stop_landed(run_dir, cursor, &halt, &run_cancel).unwrap(),
            halt.load(Ordering::SeqCst),
            run_cancel.load(Ordering::SeqCst),
        )
    }

    fn run_dir(dir: &tempfile::TempDir, name: &str) -> PathBuf {
        let run_dir = dir.path().join(name);
        std::fs::create_dir_all(&run_dir).unwrap();
        run_dir
    }

    /// A stop that reached a child first, before this run's watcher polled
    /// the queue: the flags are unset, the queue holds an unapplied `Abort`,
    /// and the short-circuit must see the stop and latch both flags for the
    /// sites that read them, `halt` as the watcher sets it before `run_cancel`.
    #[test]
    fn an_unapplied_abort_is_a_landed_stop_before_the_watcher_polls() {
        let dir = tempfile::tempdir().unwrap();
        let run_dir = run_dir(&dir, "r");
        assert_eq!(
            landed(&run_dir, None),
            (false, false, false),
            "no queue, no stop"
        );

        crate::control::post_control(&run_dir, abort("deadline")).unwrap();
        assert_eq!(
            landed(&run_dir, None),
            (true, true, true),
            "the queue's Abort is a landed stop, both flags latched"
        );
    }

    /// Only an `Abort` past the drive's cursor is a stop: other entries and
    /// an `Abort` the drive already applied are not, and the flags stay as
    /// they were. The cursor is the one in memory: a cursor file that says
    /// something else is not consulted. A flag the watcher set is a landed
    /// stop whatever the queue holds.
    #[test]
    fn nothing_but_a_pending_abort_lands_a_stop() {
        let dir = tempfile::tempdir().unwrap();
        let run_dir = run_dir(&dir, "r");
        let progress = || Control::Progress {
            done: 1,
            total: 1,
            label: None,
            node: None,
        };
        crate::control::post_control(&run_dir, progress()).unwrap();
        let pause = Control::Pause(crate::pause::PauseRequest {
            reason: Some("looking".into()),
            by: Some(crate::pause::kind::PauseBy::Operator),
            ..crate::pause::PauseRequest::default()
        });
        crate::control::post_control(&run_dir, pause).unwrap();
        assert_eq!(
            landed(&run_dir, None),
            (false, false, false),
            "a pause is no stop"
        );

        let seq = crate::control::post_control(&run_dir, abort("stop")).unwrap();
        assert_eq!(
            landed(&run_dir, Some(seq)),
            (false, false, false),
            "an applied Abort"
        );
        assert_eq!(
            landed(&run_dir, Some(seq - 1)),
            (true, true, true),
            "the drive's cursor alone decides what is applied"
        );

        let halt = AtomicBool::new(false);
        let run_cancel = AtomicBool::new(true);
        let empty = run_dir.join("none");
        assert!(
            stop_landed(&empty, None, &halt, &run_cancel).unwrap(),
            "the watcher's own flag"
        );
    }

    /// The read of `stop_landed` alone stops at a last line that has no
    /// newline yet: a complete `Abort` before it is a landed stop, and a
    /// tail alone is no stop. A line that ends with its newline and does not
    /// parse is an error, flags untouched. The shared `read_control_after`
    /// is untouched: it still fails on the same unterminated tail.
    #[test]
    fn a_tail_being_appended_hides_no_complete_abort() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let run_dir = run_dir(&dir, "r");
        let path = run_dir.join("control.jsonl");
        let tail = "{\"seq\":1,\"cmd\":\"abort\",\"reason\":\"stop\"";

        std::fs::write(&path, tail).unwrap();
        assert_eq!(
            landed(&run_dir, None),
            (false, false, false),
            "a tail alone"
        );

        std::fs::remove_file(&path).unwrap();
        crate::control::post_control(&run_dir, abort("stop")).unwrap();
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        write!(f, "{tail}").unwrap();
        drop(f);
        assert_eq!(
            landed(&run_dir, None),
            (true, true, true),
            "the complete Abort before the tail"
        );
        assert!(
            read_control_after(&run_dir, None).is_err(),
            "the shared reader still fails on the tail"
        );

        std::fs::write(
            &path,
            "{torn\n{\"seq\":0,\"cmd\":\"abort\",\"reason\":\"stop\"}\n",
        )
        .unwrap();
        let halt = AtomicBool::new(false);
        let run_cancel = AtomicBool::new(false);
        assert!(
            stop_landed(&run_dir, None, &halt, &run_cancel).is_err(),
            "a malformed line that ends with its newline"
        );
        assert!(!halt.load(Ordering::SeqCst) && !run_cancel.load(Ordering::SeqCst));
    }
}
