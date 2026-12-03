//! Node execution: rendering, adapter dispatch, skill materialization, and frontier advance.
//! Split out of `scheduler` for navigability; shares the parent module's imports via `use super::*`.

use super::*;

mod exposure;
use crate::scheduler::read_only;
mod sandbox;
mod step_env;

use super::continuation::{Continuation, continuation_prompt};
use crate::adapter::AgentFailure;
use crate::execution_identity::CloseReason;
use crate::failure_class::{FailureKind, INFRA_RETRY_ACTION};

/// Renders a node's prompt template with the full standard context (compaction
/// summary + uncompacted tail if drive recorded ContextCompacted, otherwise the
/// full context), run hooks, params, prior outputs, and reviews. This is the
/// single rendering sequence shared by `execute_node` (the prompt the agent
/// actually receives) and the drive-loop cache-key computation, so the two can
/// never drift: a prompt that changes changes the key. `run_id` comes from the
/// caller rather than being re-derived from the path, matching every other
/// render site. `playbook` feeds the seen text of its `no_new_items`
/// conditions (spec loops-and-graphs D2).
pub(crate) fn render_node_prompt(
    playbook: &Playbook,
    run_dir: &Path,
    run_id: &str,
    state: &RunState,
    cfg: &RunConfig,
    prompt: &str,
    budget: &apb_core::schema::ContextBudget,
) -> Result<String, EngineError> {
    let inputs =
        crate::judge_eval::JudgeInputs::from_state(playbook, run_dir, run_id, state, cfg, budget)?;
    Ok(inputs.render(prompt, run_dir, budget.output_max_bytes))
}

/// Renders a `writes` template (spec node-contracts D3): whole, with no
/// context budget, since the value is parsed as a list (a clipped JSON
/// array would refuse a valid scope). Prompts keep their budget.
fn render_scope_template(
    playbook: &Playbook,
    run_dir: &Path,
    run_id: &str,
    state: &RunState,
    cfg: &RunConfig,
    template: &str,
) -> Result<String, EngineError> {
    const UNBOUNDED: apb_core::schema::ContextBudget = apb_core::schema::ContextBudget {
        max_bytes: 0,
        section_max_bytes: 0,
        output_max_bytes: 0,
    };
    render_node_prompt(playbook, run_dir, run_id, state, cfg, template, &UNBOUNDED)
}

/// A single execution of a node. Returns an [`AttemptOutcome`]: `Finished`
/// (status, output, events) for a normal execution, or `Suspended` when an
/// interactive `agent_task` asked a question via the stdout marker instead of
/// finishing (spec 2026-07-20) - drive parks on it and re-invokes on the answer.
///
/// The two attempt-lifecycle events are journaled directly through `journal`:
/// `attempt_started` at spawn time (so a crash mid-attempt leaves an open
/// attempt on disk, later folded to interrupted) and `attempt_finished` at
/// return time (carrying `duration_ms`). Every OTHER event (RetryStarted,
/// FallbackTriggered) is still returned in the Vec for drive to write in its
/// return batch - drive remains the sole writer of those. `journal` wraps the
/// same single log in a Mutex, so this stays safe on the parallel batch's
/// worker threads (each append is one atomic line write).
/// The marker contract paragraph appended to an interactive node's prompt for
/// resume/reprompt agents (spec 2026-07-20, Transport: resume/reprompt block),
/// quoted verbatim. Interpolates [`crate::adapter::QUESTION_MARKER`] so the
/// wording and the constant can never drift.
fn marker_contract() -> String {
    format!(
        "If you need input from the user before you can proceed, print a line \
         containing exactly `{marker}` followed by a JSON object \
         `{{\"question\": \"...\", \"options\": [\"...\", ...]}}` on the next line, \
         then stop without doing further work.",
        marker = crate::adapter::QUESTION_MARKER,
    )
}

/// A session an earlier attempt of this execution ran in (issue #136 item 2).
enum KnownSession {
    /// The id is known. `workdir` is where it ran (`None` for the session an
    /// answer round inherits from the asking attempt). With `fork`, the id is
    /// a source session the next attempt forks instead of continuing.
    Id {
        id: String,
        workdir: Option<PathBuf>,
        fork: bool,
    },
    /// Only the title is known; the id is looked up on first use.
    Titled { title: String, workdir: PathBuf },
}

/// The id and directory of the session `binding` left behind, and whether
/// the next attempt forks it, resolving a titled one through the agent's own
/// listing (and caching the id). `None` when there is none or the lookup
/// finds none.
fn resolve_session(
    sessions: &mut BTreeMap<(String, String), KnownSession>,
    binding: &(String, String),
    program: &Path,
) -> Option<(String, Option<PathBuf>, bool)> {
    let found = match sessions.get(binding)? {
        KnownSession::Id { id, workdir, fork } => {
            return Some((id.clone(), workdir.clone(), *fork));
        }
        KnownSession::Titled { title, workdir } => {
            crate::invocation::lookup_titled_session(&binding.0, program, workdir, title)
                .map(|id| (id, workdir.clone()))
        }
    };
    match found {
        Some((id, workdir)) => {
            sessions.insert(
                binding.clone(),
                KnownSession::Id {
                    id: id.clone(),
                    workdir: Some(workdir.clone()),
                    fork: false,
                },
            );
            Some((id, Some(workdir), false))
        }
        None => {
            sessions.remove(binding);
            None
        }
    }
}

/// The prompt of an answer round that resumes the asking session: the user's
/// answer and one line pointing back at the contracts the session already
/// holds. Everything else the first turn carried (skills, connector grants,
/// the question protocol, the status-file and report contracts) is not sent
/// again (issue #136 item 5).
pub(crate) fn answer_followup(answer: &str) -> String {
    format!("{answer}\n\n{ANSWER_FOLLOWUP_NOTE}")
}

/// See [`answer_followup`].
const ANSWER_FOLLOWUP_NOTE: &str = "(The user's answer to your question. Continue the task; the \
     instructions from the start of this session still apply, including how to finish your reply.)";

/// The seq of the last control entry currently posted, or `None` when the
/// channel is empty. Used as the mid-attempt observation baseline
/// (`observe_control`) so only messages that arrive AFTER an attempt begins are
/// acknowledged as received live - a command already queued (an unconsumed
/// retry the drive's scan stopped short of) is not re-acked. A read failure is
/// a hard error at attempt start rather than degrading to `None`: a `None`
/// baseline re-reads the whole channel, and a stale already-consumed
/// `Control::Interrupt` must never replay into a fresh attempt.
fn latest_control_seq(run_dir: &Path) -> Result<Option<u64>, EngineError> {
    Ok(crate::control::read_control_after(run_dir, None)?
        .last()
        .map(|e| e.seq))
}

/// A short machine-facing description of a control command for a
/// `control_received` acknowledgment detail (finding 7 of issue #42).
fn control_summary(cmd: &crate::control::Control, seq: u64) -> String {
    format!("{} (control seq {seq})", cmd.kind())
}

/// Journals every control message newer than `seen` as a `control_received`
/// supervisor action (finding 7 of issue #42, third item of issue #40: a
/// message posted mid-attempt must be acknowledged live, not only discovered at
/// the next node boundary). On a [`crate::control::Control::Interrupt`] it
/// additionally journals an explanatory `attempt_interrupted` action and
/// reports the request back, so the caller's poll loop can tear the agent down.
/// Runs on the drive thread through the shared `Journal`, so the single-writer
/// invariant holds. Returns the highest seq acknowledged (the new baseline) and
/// whether an interrupt was requested.
///
/// An interrupt naming a DIFFERENT node is invisible here (spec 2026-08-05
/// section 1.6): the entry is not acknowledged, not journaled, and not consumed,
/// because this observer runs once per ATTEMPT and every concurrent branch reads
/// the same channel - acknowledging another branch's interrupt would put an
/// `attempt_interrupted` for this node in the journal and kill it. Leaving it
/// unconsumed is also what makes the entry still available to the attempt it
/// names, and (when that node is not running) to the drive loop's own scan, which
/// consumes a spent interrupt at the next node boundary. An interrupt with no
/// `node` keeps the documented BROADCAST semantics byte for byte: every running
/// attempt observes it and dies.
fn observe_control(
    run_dir: &Path,
    node_id: &str,
    attempt: u32,
    journal: &Journal,
    seen: Option<u64>,
) -> Result<(Option<u64>, bool), EngineError> {
    let mut cursor = seen;
    let mut interrupt = false;
    for entry in crate::control::read_control_after(run_dir, seen)? {
        if let crate::control::Control::Interrupt {
            node: Some(target), ..
        } = &entry.cmd
            && target != node_id
        {
            continue;
        }
        // The acknowledgment names a targeted interrupt's node and leaves a
        // broadcast one untargeted, so the statistics can tell the two
        // apart (`run_stats::interventions` counts a broadcast as the run's
        // correction whatever observed it). Broadcasts keep the historical
        // shape `interrupt (control seq N)`.
        let detail = match &entry.cmd {
            crate::control::Control::Interrupt {
                node: Some(target), ..
            } => format!("interrupt node `{target}` (control seq {})", entry.seq),
            other => control_summary(other, entry.seq),
        };
        journal.append(EventPayload::SupervisorAction {
            action: "control_received".into(),
            node: Some(node_id.to_string()),
            detail,
        })?;
        if let crate::control::Control::Interrupt { reason, .. } = &entry.cmd {
            journal.append(EventPayload::SupervisorAction {
                action: "attempt_interrupted".into(),
                node: Some(node_id.to_string()),
                detail: format!(
                    "supervisor requested interrupt of node `{node_id}` attempt {attempt} (control seq {}): {reason}",
                    entry.seq
                ),
            })?;
            interrupt = true;
        }
        cursor = Some(entry.seq);
    }
    Ok((cursor, interrupt))
}

/// Runs a node's `success_check` against an attempt's effective output and
/// returns the human-readable rejection reason, or `None` when the report is
/// accepted (including a node with no check at all).
///
/// Shared by the two paths that can produce a successful attempt: the ordinary
/// report path, and a success verdict recovered from the status file after the
/// agent process died (spec 2026-08-05 section 2.1). A recovered verdict
/// therefore does NOT bypass the gate.
/// Why a reported success is rejected; `fatal`: the engine could not put
/// the repository back, so the node fails at once instead of retrying.
struct Rejection {
    reason: String,
    fatal: bool,
    /// The attempt's journaled failure kind: `check_rejected` for claims
    /// the evidence check refused, else none.
    failure_kind: Option<String>,
    /// The reason is self-contained and the rejected output must not ride
    /// into the retry prompt: the output contract's reason (it names the
    /// field and the type, never the value, which is exactly what must not
    /// be re-sent).
    reason_only: bool,
}

impl Rejection {
    fn retry(reason: String) -> Self {
        Rejection {
            reason,
            fatal: false,
            failure_kind: None,
            reason_only: false,
        }
    }
}

/// The failure kind of an attempt whose claims the evidence check refused
/// under `on_invalid: fail`.
pub(crate) const CHECK_REJECTED: &str = "check_rejected";

/// The discarded output of a rejected report as
/// `attempt_finished.rejected_output` stores it: the secret values of the
/// workspace's connectors and of the run's tree, and token-shaped strings,
/// replaced (the run redactor's stored text). A typed field the contract
/// refused can hold anything the agent wrote, a secret included. When the
/// redactor cannot resolve every secret, nothing of the output is stored.
pub(crate) fn rejected_output_text(run_dir: &Path, output: &str) -> String {
    crate::run_redact::RunRedactor::for_run_dir(run_dir)
        .secret_text(output)
        .unwrap_or_else(|_| crate::run_redact::WITHHELD.to_string())
}

#[allow(clippy::too_many_arguments)]
fn success_check_rejection(
    protect_violation: Option<&str>,
    contract: &[apb_core::schema::FieldDecl],
    evidence: Option<(&str, &apb_core::schema::Evidence)>,
    check: Option<&apb_core::schema::SuccessCheck>,
    run_dir: &Path,
    attempt_workdir: &Path,
    sandbox: Option<&crate::sandbox::SandboxPlan>,
    output: &str,
    key: &crate::exec_key::ExecKey,
    bind: (&Journal, u32),
) -> Result<Option<Rejection>, EngineError> {
    // A protected file the attempt changed (C6) rejects the report before
    // any check runs: the check would judge a tree the engine just restored.
    if let Some(reason) = protect_violation {
        return Ok(Some(Rejection::retry(reason.to_string())));
    }
    // The declared typed-field contract (spec node-contracts D1), checked
    // before the evidence and the check: they would judge an output that is
    // already known bad. Non-fatal, so the retry briefing quotes the reason.
    let mismatches = apb_core::output_contract::check(contract, output);
    if let Some(reason) = apb_core::output_contract::reason(contract, &mismatches) {
        return Ok(Some(Rejection {
            reason,
            fatal: false,
            failure_kind: None,
            reason_only: true,
        }));
    }
    // The claims of an attempt with `evidence:`, checked against its
    // session before the success decision; the verdicts are stored either
    // way, and `on_invalid: fail` refuses an invalid outcome.
    if let Some((session, spec)) = evidence
        && let Some(reason) = crate::evidence::check::at_success(run_dir, session, spec)?
    {
        return Ok(Some(Rejection {
            reason,
            fatal: false,
            failure_kind: Some(CHECK_REJECTED.to_string()),
            reason_only: false,
        }));
    }
    match check {
        // Deterministic sh-script check (spec 6.2): a non-zero exit rejects the
        // report regardless of the agent's self-assessment. Run in the SAME
        // attempt workdir the agent worked in (for an isolated node its
        // per-attempt directory, otherwise the shared workdir), otherwise the
        // check would validate a directory the agent never wrote to. A
        // sandboxed attempt's check runs inside the same sandbox.
        Some(
            sc @ (apb_core::schema::SuccessCheck::Script(_)
            | apb_core::schema::SuccessCheck::Scoped { .. }),
        ) => {
            let check = sc.script_path().unwrap_or_default();
            // A scenario run's check is the attempt's scripted verdict.
            if let crate::scenario::Resolution::Answer(crate::scenario::Answer::Check(c)) =
                crate::scenario::session::at_run(
                    run_dir,
                    crate::scenario::BoundaryKind::SuccessCheck,
                    &crate::scenario::BoundaryKey {
                        item: key.item.map(str::to_string),
                        ..crate::scenario::session::node_key(key.node)
                    },
                )
            {
                return Ok((c == apb_core::scenario::CheckAnswer::Reject)
                    .then(|| Rejection::retry(format!("success_check `{check}` failed"))));
            }
            let r = crate::script::run_check(run_dir, attempt_workdir, check, sandbox)?;
            if let Some(v) = sandbox.and_then(crate::sandbox::SandboxPlan::check_git) {
                return Ok(Some(Rejection {
                    reason: v.reason,
                    fatal: v.fatal,
                    failure_kind: None,
                    reason_only: false,
                }));
            }
            if r.status != NodeStatus::Succeeded {
                return Ok(Some(Rejection::retry(format!(
                    "success_check `{check}` failed"
                ))));
            }
            // The pass is a fact about this tree: bind it to the scope's
            // fingerprint now, so the outcome can tell when a later node
            // changed what it checked. A list item is never bound: the
            // outcome reads a list by the nodes after it, and V85 refuses
            // a `success_check` on a list node anyway.
            if key.item.is_none() {
                let (journal, attempt) = bind;
                super::evidence::bind(journal, key.node, attempt, attempt_workdir, sc.scope())?;
            }
            Ok(None)
        }
        // Completion-marker check (issue 45 finding 1): the literal marker must
        // appear in the node output, else the reported success is rejected. This
        // defends against a long-running orchestrator that exits early at its
        // first wait phase and records interim text as success.
        Some(apb_core::schema::SuccessCheck::Marker { marker })
            if !output.contains(marker.as_str()) =>
        {
            Ok(Some(Rejection::retry(format!(
                "success report rejected: completion marker `{marker}` not found in output"
            ))))
        }
        Some(apb_core::schema::SuccessCheck::Marker { .. }) | None => Ok(None),
    }
}

/// The completion check (issue #165 Part 8, Part 14.1) on an attempt that
/// reported success and passed its `success_check`. Its time is counted into
/// the attempt's duration. In advise a flagged attempt gets one `Anomaly`
/// wake (raised here); in enforce a rejection fails the attempt (the caller
/// journals it). Skipped without a decision runner, on a node with a script
/// `success_check` (a checked fact outranks a judgment), on a node with
/// `completion_check: off`, and for an empty output (the empty-output
/// anomaly covers it).
#[allow(clippy::too_many_arguments)]
fn completion_check(
    decisions: Option<&crate::decision::DecisionRunner>,
    journal: &Journal,
    run_dir: &Path,
    node: &apb_core::schema::Node,
    attempt: u32,
    prompt: &str,
    output: &str,
    retry_left: bool,
    item: Option<&str>,
) -> Result<crate::decision::completion::Verdict, EngineError> {
    if node.completion_check == Some(apb_core::schema::CompletionCheckSetting::Off)
        || node
            .success_check
            .as_ref()
            .is_some_and(|c| c.script_path().is_some())
    {
        return Ok(Default::default());
    }
    // A scenario run's completion check is the attempt's scripted verdict.
    if let crate::scenario::Resolution::Answer(crate::scenario::Answer::Check(c)) =
        crate::scenario::session::at_run(
            run_dir,
            crate::scenario::BoundaryKind::CompletionCheck,
            &crate::scenario::BoundaryKey {
                item: item.map(str::to_string),
                ..crate::scenario::session::node_key(&node.id)
            },
        )
    {
        return Ok(crate::decision::completion::Verdict {
            reject: (c == apb_core::scenario::CheckAnswer::Reject)
                .then(|| "the scenario's completion check rejects the attempt".to_string()),
            ..Default::default()
        });
    }
    let Some(runner) = decisions else {
        return Ok(Default::default());
    };
    let verdict = crate::decision::completion::check(
        runner,
        journal,
        crate::decision::completion::Attempt {
            node: &node.id,
            attempt,
            prompt,
            output,
            prompt_class: crate::decision::FieldClass::of_node_prompt(node),
            missing_fields: super::cache::missing_output_fields(node, output),
            enforce: node.completion_check
                == Some(apb_core::schema::CompletionCheckSetting::Enforce),
            retry_left,
        },
    );
    if let Some(detail) = &verdict.anomaly {
        journal.raise_wake(
            run_dir,
            crate::event::WakeTrigger::Anomaly,
            &node.id,
            detail.clone(),
        )?;
    }
    Ok(verdict)
}

/// Tier routing before an execution's first attempt (issue #165 Part 12,
/// Part 14.5). Excluded nodes (a handoff, a supervisor rebind) are journaled
/// as excluded without a request. An enforced route writes the rebind
/// overlay and journals `profile_rebound` with a `routing:` reason; a later
/// execution routed back to the executor clears it the same way.
#[allow(clippy::too_many_arguments)]
fn route_execution(
    runner: &crate::decision::DecisionRunner,
    journal: &Journal,
    run_dir: &Path,
    playbook: &Playbook,
    node: &apb_core::schema::Node,
    manifest: &RunExecutionManifest,
    prompt: &str,
    events: &[Event],
) -> Result<(), EngineError> {
    use crate::decision::routing;
    let Some(base) = manifest.for_node(&node.id) else {
        return Ok(());
    };
    if base.tiers.is_empty() || base.ephemeral {
        return Ok(());
    }
    let overlay = super::rebind::read_overlay(run_dir)?;
    let current = overlay.nodes.get(&node.id);
    let excluded = if matches!(
        &node.kind,
        NodeKind::AgentTask {
            continue_session: Some(_),
            ..
        }
    ) {
        Some("continue_session")
    } else if super::handoff::is_source(playbook, &node.id) {
        Some("handoff_source")
    } else if current.is_some_and(|p| p.routed_tier.is_none()) {
        Some("rebound")
    } else {
        None
    };
    if let Some(reason) = excluded {
        runner.record_excluded(
            journal,
            apb_decide::UseSite::Routing,
            Some(&node.id),
            Some(1),
            reason,
        );
        return Ok(());
    }
    let outputs: Vec<String> = node
        .outputs
        .as_ref()
        .map(|o| apb_core::schema::field_names(&o.fields))
        .unwrap_or_default();
    let plan = routing::route(
        runner,
        journal,
        routing::Step {
            node: &node.id,
            title: node.title.as_deref(),
            prompt,
            prompt_class: crate::decision::FieldClass::of_node_prompt(node),
            outputs: &outputs,
            entry: base,
            previous_tier: routing::previous_tier(events, &base.key(), &node.id),
        },
    );
    let (entry, reason) = match plan {
        routing::Plan::Routed { entry, reason } => (Some(*entry), reason),
        routing::Plan::Executor => (
            None,
            "routing: back to the profile's own executor".to_string(),
        ),
    };
    let key = entry.as_ref().map_or_else(|| base.key(), |e| e.key());
    if super::rebind::set_routed(run_dir, &node.id, entry)? {
        journal.append(EventPayload::ProfileRebound {
            node: node.id.clone(),
            profile: key,
            bundle: base.bundle_digest.clone(),
            reason,
        })?;
    }
    Ok(())
}

/// Journals an attempt that ended without recording a REQUIRED verdict as
/// `interrupted`, preserving whatever it produced (spec 2026-08-05 section 2.2,
/// issue #71 item 1).
///
/// An interrupted attempt is a failure for scheduling: it consumes a retry
/// exactly like any other, and the node's status still comes from its eventual
/// `node_finished`. `RunState::fold` reads only the PRESENCE of an
/// `attempt_finished` (to close the open attempt), never its status label, so
/// the new label cannot confuse the run state machine.
///
/// `failure_kind` is the spec-2.3 classification of the failure detail, or
/// `None` when nothing was classified (an exit-0 attempt that simply recorded no
/// verdict has no failure detail to classify).
///
/// Shared with the drive-entry reaper (`entry::reap_dead_attempts`, spec
/// section 2.4): an attempt whose process died with its driver ended without
/// recording a verdict too, so it earns the same label through the same writer
/// rather than a second hand-built event.
pub(super) fn journal_interrupted_attempt(
    journal: &Journal,
    attempt: InterruptedAttempt<'_>,
) -> Result<(), EngineError> {
    journal.append(EventPayload::AttemptFinished {
        item: None,
        output_truncated: attempt.capture.truncated,
        transcript_incomplete: attempt.capture.transcript_incomplete,
        node: attempt.node_id.into(),
        attempt: attempt.attempt,
        status: NodeStatus::Interrupted.as_str().into(),
        duration_ms: attempt.duration_ms,
        session: attempt.session,
        summary: None,
        rejected_output: None,
        partial_output: (!attempt.partial.trim().is_empty()).then(|| attempt.partial.to_string()),
        failure_kind: attempt.failure_kind.map(|k| k.as_str().to_string()),
        usage: None,
        rejected_for: None,
        rejection_fingerprint: None,
        stalled: false,
    })
}

/// One attempt [`journal_interrupted_attempt`] records.
#[derive(Debug, Default)]
pub(super) struct InterruptedAttempt<'a> {
    pub(super) node_id: &'a str,
    pub(super) attempt: u32,
    pub(super) duration_ms: Option<u64>,
    pub(super) session: Option<String>,
    /// What the attempt produced before it ended.
    pub(super) partial: &'a str,
    pub(super) failure_kind: Option<FailureKind>,
    /// What the attempt lost of its output.
    pub(super) capture: crate::capture::OutputCapture,
}

/// What an attempt that failed on a provider quota does next (issue #200,
/// design 6.3 and 6.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuotaDecision {
    /// Take the next chain step.
    Fallback,
    /// Retry the same executor out of the infrastructure budget.
    InfraRetry,
    /// Pause the run until `until` (epoch ms).
    Pause { until: u64 },
    /// The node had its [`crate::pause::quota::QUOTA_PAUSE_CAP`] quota
    /// pauses already: it fails.
    Exhausted { pauses: u32 },
}

/// Decides [`QuotaDecision`] for a quota failure with detail `msg`. The pause
/// count reads the journal, so pauses of earlier drives count too.
fn decide_quota(
    run_dir: &Path,
    node_id: &str,
    msg: &str,
    fallback_left: bool,
    next_backoff: Option<Duration>,
) -> Result<QuotaDecision, EngineError> {
    use crate::pause::quota::{self, QuotaStep};
    let now = apb_core::clock::now_ms();
    let retry_after = crate::failure_class::retry_after(msg, now);
    Ok(
        match quota::next_step(fallback_left, retry_after, next_backoff) {
            QuotaStep::Fallback => QuotaDecision::Fallback,
            QuotaStep::InfraRetry(_) => QuotaDecision::InfraRetry,
            QuotaStep::Pause => {
                let prior = quota::quota_pauses(&read_all(run_dir)?, node_id);
                if prior >= quota::QUOTA_PAUSE_CAP {
                    QuotaDecision::Exhausted { pauses: prior }
                } else {
                    QuotaDecision::Pause {
                        until: quota::quota_until(retry_after, prior, now),
                    }
                }
            }
        },
    )
}

/// The failure kind an attempt's adapter error is treated as (spec 2026-08-05
/// section 2.3), i.e. the curated classification of the detail string plus one
/// structural override.
///
/// The override implements the boundary ruling recorded in the section 2.2
/// addendum: with `require_verdict` in force, an attempt killed on its deadline
/// or lost to a transport error recorded no verdict, so it is an INFRASTRUCTURE
/// interruption and earns the same bounded same-executor retry as any other
/// transient failure. Before this, that shape broke straight to the fallback
/// chain without ever retrying the executor the author had chosen (and, with no
/// fallback chain at all, failed the node after a single attempt).
///
/// Without `require_verdict` a deadline kill keeps its pre-existing meaning
/// (advance the chain), so no existing playbook's timeout behavior moves.
fn effective_failure_kind(detail: &str, class: ErrorClass, require_verdict: bool) -> FailureKind {
    let kind = crate::failure_class::classify(detail);
    if kind == FailureKind::Agent && require_verdict && class == ErrorClass::Transport {
        return FailureKind::Transient;
    }
    kind
}

/// The template text a node renders for its own execution, or `None` for a kind
/// that renders none. Scripts, conditions, waits and reviews have no template;
/// a finish-with-prompt composes through `execute_finish_answer` and a
/// sub-playbook instruction through `run_playbook_node`, neither of which passes
/// through [`execute_node`].
pub(super) fn prompt_template(kind: &NodeKind) -> Option<&str> {
    match kind {
        NodeKind::AgentTask { prompt, .. } | NodeKind::Prompt { prompt } => Some(prompt.as_str()),
        _ => None,
    }
}

/// Journals a missing-input anomaly for every `nodes.<id>.output|report` a node's
/// template reads whose SOURCE has no text to give it (spec 2026-08-05 section
/// 1.5): for a bare read that is exactly the set that renders empty.
///
/// The read still renders as an empty string, byte for byte: an agent-task cache
/// key is derived from the rendered prompt, so changing the rendering would move
/// every key, and failing the node would break the either-or merges that
/// legitimately reference both branches. What was missing was any trace at all -
/// an agent got a prompt with a hole in it and nothing said so.
///
/// The criterion is the source's RECORDED OUTPUT, not its status, which is what
/// makes the event's claim true by construction. `resolve` reads `state.outputs`
/// unconditionally and the fold records an output for every terminal status, so
/// a `defaults.on_failure` handler reading its failed source - the canonical
/// handler pattern - receives real text and is no anomaly, while a source that
/// finished with an empty output is one whatever its status was.
///
/// One rendering-empty case is deliberately NOT reported: a read carrying a
/// top-level field selector (`nodes.<id>.output.<field>`) whose source DID
/// record non-empty output that the projection cannot read - not JSON, not an
/// object, an absent field, a null/array/object value. There the source did its
/// job and the hole is in the agreement about the output's shape, which is the
/// author's contract with the agent rather than a gap in the graph; reporting it
/// would make the anomaly's "the source has nothing to give you" claim false.
/// The source-side half of such a read is reported exactly like a bare one.
///
/// One anomaly per node execution (not per attempt), listing every hole with the
/// reason it is one, journaled through the same `WakeRaised { Anomaly }`
/// mechanism as the empty-output anomaly.
pub(super) fn journal_missing_inputs(
    journal: &Journal,
    run_dir: &Path,
    node_id: &str,
    template: &str,
    state: &RunState,
) -> Result<(), EngineError> {
    let missing: Vec<String> = crate::context::node_output_refs(template)
        .into_iter()
        .filter_map(|(reference, id)| {
            let rendered = state.outputs.get(&id);
            if rendered.is_some_and(|text| !text.is_empty()) {
                return None;
            }
            let why = match (state.nodes.get(&id), rendered.is_some()) {
                (None, _) => "never ran".to_string(),
                (Some(st), false) => st.as_str().to_string(),
                (Some(st), true) => format!("{} with empty output", st.as_str()),
            };
            Some(format!("`{reference}` ({why})"))
        })
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    journal.raise_wake(
        run_dir,
        crate::event::WakeTrigger::Anomaly,
        node_id,
        format!(
            "node `{node_id}` reads {}, so the reference renders empty",
            missing.join(", ")
        ),
    )
}

/// The labels of the `## untrusted input` section for `node_id`, from
/// the untrusted analysis of the playbook; `None` when the node renders
/// no untrusted text. The section is appended per attempt, outside the
/// cache-keyed render.
fn untrusted_prompt_section(
    playbook: &apb_core::schema::Playbook,
    node_id: &str,
) -> Option<String> {
    let analysis = apb_core::untrusted::analyze(playbook);
    let f = analysis.followers.iter().find(|f| f.node == node_id)?;
    let labels: Vec<String> = f.sources.iter().map(|s| s.label()).collect();
    Some(crate::context::untrusted_section(&labels))
}

// --- 0.23.0 run provenance (C7) ----------------------------------------------

/// Executes one node: [`execute_node_kind`] plus the provenance record of a
/// git tree's `HEAD` around it (see [`super::provenance`]). A suspended node
/// (an interactive question) records nothing yet; it keeps the `HEAD` it
/// started from, and its answer round records the whole span. A node whose
/// retry is deferred records what it committed so far; the delayed attempt
/// starts from `HEAD` as it then is, so a sibling's commits in between are
/// never the node's.
/// `track_provenance` is false for a member of a concurrent batch that
/// shares the tree with a sibling: `HEAD` moves by both, so no commit could
/// be attributed to one node.
pub(crate) fn execute_node(
    ctx: &NodeCtx<'_, '_>,
    node_id: &str,
    opts: ExecOptions<'_>,
) -> Result<AttemptOutcome, EngineError> {
    let NodeCtx {
        playbook,
        run_dir,
        workdir,
        run_id,
        state,
        cfg,
        journal,
        ..
    } = *ctx;
    let tracker = opts
        .track_provenance
        .then(|| {
            super::provenance::Tracker::start(playbook, run_dir, node_id, workdir, |t| {
                render_node_prompt(
                    playbook,
                    run_dir,
                    run_id,
                    state,
                    cfg,
                    t,
                    &playbook.context_budget(node_id),
                )
            })
        })
        .flatten();
    let outcome = execute_node_kind(ctx, node_id, opts)?;
    match (tracker, &outcome) {
        // A deferred retry ends the node's interval too: while it waits,
        // other nodes run and may commit, so the delayed attempt tracks a
        // fresh interval of its own.
        (Some(t), AttemptOutcome::Finished { .. } | AttemptOutcome::Deferred { .. }) => {
            t.finish(run_dir, journal)?
        }
        (
            Some(t),
            AttemptOutcome::Suspended { .. }
            | AttemptOutcome::EnginePaused { .. }
            | AttemptOutcome::Halted { .. },
        ) => t.park(run_dir),
        (None, _) => {}
    }
    Ok(outcome)
}

// --- end of run provenance ----------------------------------------------------

fn execute_node_kind(
    ctx: &NodeCtx<'_, '_>,
    node_id: &str,
    opts: ExecOptions<'_>,
) -> Result<AttemptOutcome, EngineError> {
    let NodeCtx {
        playbook,
        run_dir,
        workdir,
        run_id,
        state,
        cfg,
        cancel,
        env_scrub,
        journal,
        decisions,
    } = *ctx;
    let ExecOptions {
        override_prompt,
        resume,
        live,
        item,
        continuation,
        batch_peers,
        ..
    } = opts;
    // The execution's key: the node, and for a list item the item.
    let key = crate::exec_key::ExecKey::new(node_id, item.map(|i| i.id.as_str()));
    let node = playbook
        .node(node_id)
        .ok_or_else(|| EngineError::NotFound(node_id.into()))?;
    // Missing-input observability (spec 2026-08-05 section 1.5). Here rather
    // than in the drive loop because this is the ONE site both arms and the
    // interactive path share, and it fires once per execution. Skipped when the
    // node's own template is not what runs: a prompt override replaces it
    // wholesale, and a resume re-invocation carries only the user's answer.
    // A list item's shared template was checked once for the whole list.
    if override_prompt.is_none()
        && resume.is_none()
        && item.is_none()
        && continuation.is_none()
        && let Some(template) = prompt_template(&node.kind)
    {
        journal_missing_inputs(journal, run_dir, node_id, template, state)?;
    }
    if node.kind.drive_handled() {
        return Err(drive_handled_refusal(node_id, &node.kind));
    }
    let mut events: Vec<EventPayload> = Vec::new();
    // A run past its deadline starts no execution: a sequential node, a
    // batch or pipeline member, a list item, a deferred retry and a resumed
    // visit all pass here. Written off like work an abort reached first.
    if crate::run_deadline::refuses_work(run_dir) {
        return Ok(AttemptOutcome::Finished {
            status: NodeStatus::Cancelled,
            output: "cancelled".into(),
            events,
        });
    }
    // The approval a node with `requires_approval` needs is checked again
    // as each execution begins, not only when its visit was admitted: a
    // resume of an open visit, a deferred retry and a list item all start
    // here, and the approved files may have changed while the run waited.
    // A refusal settles the visit failed with the admission's code and
    // starts no attempt. Immediate retries inside one execution are not
    // checked again: the tree then holds the node's own work.
    if node.requires_approval.is_some()
        && let Err(f) = super::approval::check_before(run_dir, playbook, node, &read_all(run_dir)?)
    {
        return Ok(AttemptOutcome::Finished {
            status: NodeStatus::Failed,
            output: f.to_string(),
            events,
        });
    }
    // A read-only node is never run unchecked: on a list (V138) its items
    // would share one tree concurrently, so the engine refuses them.
    if node.read_only && item.is_some() {
        return Ok(AttemptOutcome::Finished {
            status: NodeStatus::Failed,
            output: read_only::list_refusal(node_id),
            events,
        });
    }
    match &node.kind {
        NodeKind::Start => Ok(AttemptOutcome::Finished {
            status: NodeStatus::Succeeded,
            output: String::new(),
            events,
        }),
        NodeKind::Prompt { prompt } => {
            let text = match &override_prompt {
                Some(p) => p.clone(),
                None => render_node_prompt(
                    playbook,
                    run_dir,
                    run_id,
                    state,
                    cfg,
                    prompt,
                    &playbook.context_budget(node_id),
                )?,
            };
            Ok(AttemptOutcome::Finished {
                status: NodeStatus::Succeeded,
                output: text,
                events,
            })
        }
        NodeKind::Condition { .. } => Ok(AttemptOutcome::Finished {
            status: NodeStatus::Succeeded,
            output: String::new(),
            events,
        }),
        // issue #165 Part 5: the judge node.
        NodeKind::Judge { .. } => super::judge::execute(
            playbook, run_dir, workdir, node_id, run_id, state, cfg, cancel, env_scrub, journal,
            decisions,
        ),
        NodeKind::AgentTask {
            prompt,
            profile,
            max_retries,
            timeout_seconds,
            isolation,
            interactive,
            question_timeout_seconds,
            default_answer,
            require_verdict,
            continue_session,
            ..
        } => {
            // Live question-timeout enforcement inputs (spec 2026-07-20, Task 11
            // fix): a live attempt enforces `question_timeout_seconds` on the
            // drive thread from `on_tick`, posting `default_answer` (as
            // `"timeout"`) or failing the attempt when none is set. Owned so the
            // per-attempt `on_tick` closure can capture them freely; only ever
            // consulted on the live path.
            let live_q_timeout: Option<u64> = *question_timeout_seconds;
            // A list item's own section, after everything its items share.
            let item_section = item
                .map(|i| format!("\n\n{}", i.section))
                .unwrap_or_default();
            let live_default: Option<String> = default_answer.clone();
            // The node's own directory (issue #67 item 4). An unresolvable
            // `workdir` fails the node before anything is spawned. An item of
            // a skip visit runs in the directory its visit resolved once.
            let resolved = match item.and_then(|i| i.exec.as_ref()) {
                Some(visit) => Ok(visit.dir.clone()),
                None => super::node_workdir::resolve(playbook, node_id, workdir, |t| {
                    render_node_prompt(
                        playbook,
                        run_dir,
                        run_id,
                        state,
                        cfg,
                        t,
                        &playbook.context_budget(node_id),
                    )
                })?,
            };
            let node_dir = match resolved {
                Ok(dir) => dir,
                Err(msg) => {
                    return Ok(AttemptOutcome::Finished {
                        status: NodeStatus::Failed,
                        output: msg,
                        events,
                    });
                }
            };
            // The declared write scope, resolved once per execution (spec
            // node-contracts D3): the template renders here, before the
            // first attempt, and a refusal starts nothing. A scenario run
            // checks no scope, so it resolves none, on this arm as on the
            // script arm.
            let write_scope: Option<super::write_scope::ResolvedScope> =
                if crate::scenario::session::is_scenario(run_dir) {
                    None
                } else {
                    match super::write_scope::resolve(playbook, node_id, |t| {
                        render_scope_template(playbook, run_dir, run_id, state, cfg, t)
                    })? {
                        Ok(scope) => scope,
                        Err(msg) => {
                            return Ok(AttemptOutcome::Finished {
                                status: NodeStatus::Failed,
                                output: msg,
                                events,
                            });
                        }
                    }
                };
            // On a `resume` re-invocation the follow-up prompt IS the user's
            // answer (the prior context lives in the agent's own session); an
            // ordinary attempt renders the node prompt (or takes the reprompt
            // override the drive loop supplied).
            let mut text = match (&resume, &override_prompt, item) {
                (Some(rc), _, _) => answer_followup(&rc.answer),
                (None, Some(p), _) => p.clone(),
                // A list item: the template its list rendered once.
                (None, None, Some(i)) => i.template.clone(),
                (None, None, None) => {
                    let budget = playbook.context_budget(node_id);
                    let inputs = crate::judge_eval::JudgeInputs::from_state(
                        playbook, run_dir, run_id, state, cfg, &budget,
                    )?;
                    // A scenario run names every reference that rendered
                    // empty (diagnostics only).
                    crate::scenario::session::note_empty_references(
                        run_dir,
                        node_id,
                        "prompt",
                        || inputs.unfilled(prompt, run_dir),
                    );
                    inputs.render(prompt, run_dir, budget.output_max_bytes)
                }
            };
            // Issue #45 finding 2 + issue #56 finding 4: deliver the run
            // instruction, every applied supervisor note, and the precedence
            // frame into the agent attempt prompt as trailing sections, even
            // when the template references neither `{{run.context}}` nor
            // `{{run.instruction}}`. Resume re-invocations carry only the user's
            // answer (session holds prior context) and skip this. Script nodes
            // never reach this arm. Assembled outside the cache-key render in
            // `render_node_prompt`, so note/instruction/frame text (all fixed
            // per run) does not shift the cache key.
            // One journal read serves both the assembly here and the
            // interruption-note seed below.
            let journaled: Option<Vec<Event>> = if resume.is_none() {
                Some(read_all(run_dir)?)
            } else {
                None
            };
            if let Some(events) = &journaled {
                text = crate::context::assemble_agent_prompt(
                    &text,
                    cfg.instruction.as_deref(),
                    node_id,
                    events,
                );
            }
            // The completion check's `task`: the prompt as rendered for this
            // execution (with a list item's own section), before any retry
            // continuation replaces it.
            let task_prompt = match item {
                Some(i) if resume.is_none() => format!("{text}\n\n{}", i.section),
                _ => text.clone(),
            };
            let retries = max_retries.or(playbook.defaults.max_retries).unwrap_or(0);
            // How to report findings, tool problems too when the playbook
            // collects known problems.
            let notes_note = super::status_file::notes_note(playbook.known_problems.is_some());
            // Required verdict (spec 2026-08-05 section 2.2). The node field is a
            // plain bool, so it can only turn the requirement ON; a playbook-wide
            // `defaults.require_verdict` turns it on for every agent_task. Same
            // node-then-defaults direction as `max_retries` above.
            let require_verdict =
                *require_verdict || playbook.defaults.require_verdict.unwrap_or(false);
            let timeout = timeout_seconds.map(Duration::from_secs);
            // Stall detection (spec 2026-07-21 run-reliability) fires ONLY for a
            // node whose author set an explicit `expected_duration`, never off
            // the per-kind default, so a run with no estimates raises no false
            // anomalies. `None` here leaves the attempt's stall watch disabled.
            let expected_secs: Option<u64> =
                node.expected_duration.as_ref().and_then(|ed| ed.parsed());

            // Autonomy grant (spec 8.5): reaching node execution means the run
            // already cleared the policy/trust gate, where the user consented
            // to the run's effects. An agent-task node's effects always include
            // acting effects (fs_write/network/external), so we hand the agent
            // its non-interactive permission flags; otherwise a headless
            // one-shot agent blocks on approvals it can never receive.
            //
            // The grant is all-or-nothing: any effective effect beyond FsRead
            // yields the full non-interactive permission set (not a per-effect
            // subset). This matches the pessimistic effect model - inference
            // already unions fs_write/network/external onto every acting node,
            // so a narrower declared effect does not narrow the grant. If the
            // effect taxonomy ever gains finer acting effects, revisit this to
            // avoid silently granting full bypass for a narrow declaration.
            let grant_autonomy = apb_core::effects::effective(playbook)
                .iter()
                .any(|e| !matches!(e, apb_core::schema::Effect::FsRead));

            // A single step of the executor chain. For the profile path it carries
            // the invocation fixed in the manifest (call form + binary) rather than
            // re-deriving it from the live config at execution time (spec 3.6).
            struct Step {
                agent: String,
                model: String,
                soul_delivery: Option<String>,
                invocation: Option<crate::invocation::ResolvedInvocation>,
                // Host execution mode (0.23.0): the step is a host task, with
                // the model its chain entry asks for as a hint; `fallback_host`
                // marks the step appended to a `cli` chain for the host
                // fallback, taken only when no CLI of the chain could start.
                host: bool,
                model_hint: Option<String>,
                // The chain step's role (primary, fallback entry, routed
                // tier), the label a host task gives `model_hint`.
                hint_source: Option<crate::host_task::HintSource>,
                fallback_host: bool,
                // How the step is reached in its binding, for the
                // attempt's `exec` record.
                exec_source: crate::execution_identity::StepSource,
            }

            // A node's executor is always a profile (schema 2). We take the
            // chain/SOUL/skills from the run's immutable manifest (spec 3.6): editing
            // the live profile after the run has started has no effect on the run.
            let _ = profile;
            let manifest = crate::manifest::read(run_dir)?.ok_or_else(|| {
                EngineError::Invalid(format!(
                    "node `{node_id}` has no execution manifest: this run predates agent profiles and cannot be resumed after the schema 2 upgrade - start a fresh run"
                ))
            })?;
            // Tier routing (issue #165 Part 12): before the first attempt of
            // an execution, possibly through the rebind overlay read below.
            if let Some(runner) = decisions
                && resume.is_none()
                && item.is_none()
                && continuation.is_none()
                && node.route == Some(apb_core::schema::RouteSetting::Auto)
            {
                route_execution(
                    runner,
                    journal,
                    run_dir,
                    playbook,
                    node,
                    &manifest,
                    &text,
                    journaled.as_deref().unwrap_or(&[]),
                )?;
            }
            // The EFFECTIVE binding: a mid-run rebind (issue #45 finding 5)
            // overlays the manifest for future attempts of this node.
            // A delayed retry runs on the binding its failed attempt ran on
            // (`retry_deferred.binding`), whatever was rebound since.
            let entry = match &continuation {
                Some(c) => crate::execution_identity::read_binding(run_dir, &c.binding)
                    .ok_or_else(|| {
                        EngineError::Invalid(format!(
                            "node `{node_id}`: the binding snapshot `{}` its deferred retry runs on is missing or damaged",
                            c.binding
                        ))
                    })?,
                None => effective_for_node(run_dir, &manifest, node_id)?.ok_or_else(|| {
                    EngineError::Invalid(format!(
                        "no manifest entry for node `{node_id}` (no profile bound)"
                    ))
                })?,
            };
            // Host execution mode (0.23.0): every chain step is a host task,
            // or, for a `cli` run an MCP host session started, one host step
            // follows the chain for when none of its CLIs can start.
            let host_mode = manifest.is_host_mode()?;
            // The binding snapshot every attempt of this execution names
            // (`execution_identity`): written before the first attempt, once
            // per distinct binding.
            // A delayed retry runs on the snapshot its `retry_deferred`
            // named: the recorded digest, never one recomputed from the read.
            let binding_digest = match &continuation {
                Some(c) => c.binding.clone(),
                None => crate::execution_identity::store_binding(run_dir, &entry)?,
            };
            // A `full` node never falls back to the host agent: the host
            // step runs outside any sandbox apb starts. Nor does a list
            // item: host tasks are adopted by node, so items running side
            // by side would supersede each other's tasks (the same reason
            // host mode refuses list nodes at start). The item fails with
            // its CLI's error.
            let host_fallback = !host_mode
                && item.is_none()
                && manifest.falls_back_to_host()
                && !isolation
                    .as_ref()
                    .is_some_and(|s| s.level == apb_core::isolation::Level::Full);

            let sources = super::host::chain_sources(&entry);
            let primary_idx = sources
                .iter()
                .position(|s| matches!(s, crate::host_task::HintSource::Primary { .. }));
            let mut steps: Vec<Step> = entry
                .chain
                .iter()
                .zip(sources)
                .map(|(ri, source)| Step {
                    exec_source: crate::execution_identity::StepSource::of(
                        &source,
                        entry.ephemeral,
                    ),
                    agent: if host_mode {
                        super::host::HOST_AGENT.to_string()
                    } else {
                        ri.agent_id.clone()
                    },
                    model: ri.model.clone(),
                    soul_delivery: Some(soul_delivery_str(ri.soul_delivery)),
                    invocation: (!host_mode).then(|| ri.clone()),
                    host: host_mode,
                    // The profile's own executor gives no hint; routed tiers
                    // and fallback entries hint their declared model.
                    model_hint: (host_mode
                        && !matches!(source, crate::host_task::HintSource::Primary { .. }))
                    .then(|| ri.model.clone()),
                    hint_source: host_mode.then_some(source),
                    fallback_host: false,
                })
                .collect();
            // The host fallback stands in for the whole CLI chain; it runs
            // the profile's own executor's model, never a routed tier's.
            if host_fallback && let Some(primary) = primary_idx.and_then(|i| entry.chain.get(i)) {
                steps.push(Step {
                    agent: super::host::HOST_AGENT.to_string(),
                    model: primary.model.clone(),
                    soul_delivery: None,
                    invocation: None,
                    host: true,
                    model_hint: None,
                    hint_source: Some(crate::host_task::HintSource::HostFallback {
                        profile: entry.name.clone(),
                    }),
                    fallback_host: true,
                    exec_source: crate::execution_identity::StepSource::HostFallback,
                });
            }
            // Whether every CLI attempt of this execution so far failed
            // before any model turn (binary missing, not logged in): the
            // condition of the host fallback. `last_start_failure` is the
            // reason it records.
            // A delayed retry continues an execution whose earlier attempts
            // reached a model turn (only such a failure spends an ordinary
            // retry, and only that is delayed): it never falls back to the
            // host.
            let mut all_unstartable = continuation.is_none();
            let mut cli_attempted = false;
            let mut last_start_failure = String::new();
            let soul_text = Some(entry.soul.clone());
            let skill_names: Vec<String> = entry.skills.iter().map(|s| s.name.clone()).collect();
            let profile_key = Some(entry.key());
            // Leading chain steps that are routed tiers below the profile's
            // executor (issue #165 Part 14.5): an agent failure there goes
            // up a tier at once.
            let cascade = entry.cascade as usize;
            // The last agent failure of this execution, for retry advice's
            // `previous_failure` (issue #165 Part 9).
            let mut last_agent_failure: Option<String> = None;

            if steps.is_empty() {
                return Err(EngineError::Invalid(format!(
                    "node `{node_id}` has an empty executor chain"
                )));
            }

            // Skill delivery (spec 6.4, completion-plan Task 3). For an isolated
            // node (isolation full|best_effort) skills are materialized as REAL
            // copies from the run snapshot into the attempt's own place: the
            // attempt box, mounted read-only over the tree's `.agents/skills` and
            // `.claude/skills` inside a sandbox, or the scratch directory of a
            // `best_effort` attempt without one. Editing the live skill after the
            // run has started has no effect on the run. For `isolation: none` - an
            // advisory string of names in the shared workdir. Skill content is
            // never embedded into the prompt (only names).
            // The node's isolation on this machine, decided before anything
            // is spawned and again before every attempt (`node/sandbox.rs`).
            // A scenario run's scripted agent: nothing is spawned, so there
            // is nothing to isolate, no live channel and no tree to check.
            let scripted = crate::scenario::session::is_scenario(run_dir);
            // The proof of a `prove_fails_first` check (spec node-contracts
            // D4): due on the first attempt of an effect scope, never on a
            // retry, a fallback step, a deferred retry, a resume or a list
            // item, and never in a scenario run. An open proof from a crash
            // decides without running the script again.
            let mut proof = match (
                node.success_check.as_ref().and_then(|c| {
                    c.prove()
                        .zip(c.script_path())
                        .map(|(g, p)| (g, p.to_string()))
                }),
                item.is_none(),
                resume.is_none(),
                continuation.is_none(),
                override_prompt.is_none(),
                !scripted,
            ) {
                (Some((green, script)), true, true, true, true, true) => {
                    let events = crate::event::read_all(run_dir)?;
                    Some((green, script, crate::scheduler::prove::state(&events, key)))
                }
                _ => None,
            };
            let iso = sandbox::NodeIsolation::new(
                isolation.as_ref().filter(|_| !scripted),
                steps.iter().filter(|s| !s.host).map(|s| s.agent.as_str()),
                host_mode,
                // The run's own flag, or a parent's it is held to.
                cfg.publish_only || playbook.publish_only,
            );
            if let Some(output) = iso.refusal() {
                return Ok(AttemptOutcome::Finished {
                    status: NodeStatus::Failed,
                    output,
                    events,
                });
            }
            let isolated = iso.isolated();
            // A sandboxed agent gets no live ask sidecar: it could forge
            // answers through it. It asks through its reply instead (the
            // reprompt path).
            let live = if iso.sandboxed() || scripted {
                None
            } else {
                live
            };
            let skills_mode = if isolated { "materialized" } else { "advisory" };
            // The blocks below are the node's standing contracts (skills,
            // connector grants, the question protocol, the status file). A
            // resumed session already holds them from the attempt that asked,
            // so an answer round re-sends none of them (issue #136 item 5):
            // its prompt is the answer plus one line, see `answer_followup`.
            let first_turn = resume.is_none();
            if first_turn && !skill_names.is_empty() {
                text = format!(
                    "{text}\n\nRelevant skills: {} - use them via your skills mechanism",
                    skill_names.join(", ")
                );
            }

            // Connector instruction block (spec 6 step 3): when this node holds
            // grants, tell the agent which connectors/accounts/functions it may
            // call and how. Built only from the run snapshot (manifest non-secret
            // fields + snapshotted ConnectorDocs), so no secret reaches the prompt.
            let grants = manifest.grants_for(node_id);
            if first_turn {
                let docs = if grants.is_empty() {
                    BTreeMap::new()
                } else {
                    crate::connector::prompt::load_snapshot_docs(run_dir, &manifest.connectors)
                };
                let block = crate::connector::prompt::instruction_block(
                    grants,
                    &manifest.connectors,
                    &docs,
                );
                if !block.is_empty() {
                    text = format!("{text}\n\n{block}");
                }
                // The writing brief, once, for a node whose output people
                // read: marked `audience: people`, or granted a function
                // that writes to people.
                if crate::people::brief::applies(&node.kind, grants, &docs) {
                    crate::people::brief::append_to(&mut text);
                }
            }

            // Interactive contract paragraph. A LIVE attempt (spec 2026-07-20,
            // Task 11) gets the `ask_user` paragraph: the tool exists, when to
            // use it, and to route free-form questions through it rather than
            // assuming an answer. A resume/reprompt interactive node gets the
            // marker contract (print the marker plus a JSON question and stop).
            // Appended once here so it rides the first invocation and each
            // re-invocation. Non-interactive nodes receive neither. The marker
            // scan stays active on a live node too, so a live agent that ignores
            // the tool and prints the marker still parks (no regression).
            // The CLI paragraph appended, so the host fallback step can swap
            // it for the host one (a host step has neither channel).
            let mut cli_question_paragraph: Option<String> = None;
            if first_turn && host_mode && *interactive {
                // Host execution mode (0.23.0): a host subagent has neither
                // the `ask_user` tool nor the stdout marker; its host submits
                // the question as a `blocked` task.
                text = format!("{text}\n\n{}", super::host::HOST_QUESTION_PARAGRAPH);
            } else if first_turn && live.is_some() {
                cli_question_paragraph = Some(crate::adapter::LIVE_PROMPT_PARAGRAPH.to_string());
            } else if first_turn && *interactive {
                cli_question_paragraph = Some(marker_contract());
            }
            if let Some(p) = &cli_question_paragraph {
                text = format!("{text}\n\n{p}");
            }

            // Status-file contract (subtask S2): a node with a success_check may
            // hand its final verdict as JSON via $APB_STATUS_FILE, which the
            // engine reads before parsing the textual report. Mentioned when a
            // success_check exists, and - in its stronger form - whenever a
            // verdict is REQUIRED (spec 2026-08-05 section 2.2); a plain node
            // keeps the report-only contract.
            let status_note = super::status_file::status_file_note(
                node.success_check.is_some(),
                require_verdict,
                match item {
                    Some(i) => i.outputs.as_slice(),
                    None => node
                        .outputs
                        .as_ref()
                        .map_or(&[][..], |o| o.fields.as_slice()),
                },
            );
            if first_turn && !status_note.is_empty() {
                text = format!("{text}\n\n{status_note}");
            }
            // The write scope's note (spec node-contracts D3): first turn
            // only, outside the cache key.
            if let Some(scope) = &write_scope
                && first_turn
            {
                text = format!("{text}\n\n{}", super::write_scope::note(scope));
            }

            // Connector env isolation (spec 4.3) for every attempt's agent spawn:
            // scrub inherited connector tokens and hand the agent the run-context
            // env that `apb connector call` reads.
            // An item of a skip visit gets the `PATH` its visit captured.
            let mut overlay = cfg.spawn_env();
            if let Some(path) = item
                .and_then(|i| i.exec.as_ref())
                .and_then(|x| x.path_env.clone())
            {
                overlay.push(("PATH".to_string(), path));
            }
            let spawn_env =
                crate::adapter::SpawnEnv::for_node(env_scrub.to_vec(), run_dir, node_id, overlay)
                    .with_item(key.item);

            // Agent sessions this execution's attempts left behind, by binding
            // (issue #136 item 2). A later attempt on the same (agent, model) -
            // a retry, an infrastructure retry, a deadline continuation, or a
            // fallback chain that comes back to the binding - re-enters that
            // session with a short continuation prompt instead of re-sending
            // the whole node prompt into a fresh one. A different agent or
            // model never inherits a session: it starts fresh. An answer round
            // (spec 2026-07-20, Task 7) seeds the primary binding with the
            // session captured from the attempt that asked.
            let mut sessions: BTreeMap<(String, String), KnownSession> = BTreeMap::new();
            if let Some(rc) = &resume {
                sessions.insert(
                    (steps[0].agent.clone(), steps[0].model.clone()),
                    KnownSession::Id {
                        id: rc.session.clone(),
                        workdir: None,
                        fork: false,
                    },
                );
            }
            // Warm session handoff (issue #67 item 1): the first attempt of a
            // node with `continue_session` continues the session its source
            // node finished in, when the journal shows the same executor in
            // the same directory. An answer round already resumes its own
            // session, so it is never a handoff. A fork decides on every entry
            // of the node, a deferred retry included: nothing about a fork is
            // kept across entries, so each one forks the source again (which
            // a fork never writes into), for the step the entry runs on.
            let forks = continue_session.as_ref().is_some_and(|c| c.forks());
            let mut handoff_warm = false;
            if let (Some(source), None) = (continue_session, &resume)
                && (continuation.is_none() || forks)
            {
                let hstep = continuation
                    .as_ref()
                    .and_then(|c| steps.get(c.step as usize))
                    .unwrap_or(&steps[0]);
                // Host execution mode (0.23.0): a host subagent has no
                // session apb can see or continue, so the step starts cold.
                let decision = if host_mode || hstep.host {
                    super::handoff::Handoff::Cold(super::host::HOST_MODE_REASON.to_string())
                } else {
                    // A fork reads the source's whole conversation: the node
                    // must run under the source's resolved profile, and the
                    // installed CLI's help must list the fork form's flags
                    // (probed last; a scripted scenario agent spawns nothing).
                    let mut help = || match &hstep.invocation {
                        Some(ri) if !scripted => {
                            super::handoff::fork_help(&hstep.agent, &ri.canonical_executable)
                        }
                        _ => Ok(()),
                    };
                    let checks = forks.then(|| super::handoff::ForkChecks {
                        profile: super::handoff::same_profile(
                            run_dir,
                            journaled.as_deref().unwrap_or(&[]),
                            source.from(),
                            &entry,
                        ),
                        help: &mut help,
                    });
                    super::handoff::decide(
                        journaled.as_deref().unwrap_or(&[]),
                        source.from(),
                        &hstep.agent,
                        &hstep.model,
                        &node_dir,
                        isolated,
                        source.mode,
                        checks,
                    )
                };
                let (warm, reason) = match decision {
                    super::handoff::Handoff::Warm { id, workdir, fork } => {
                        sessions.insert(
                            (hstep.agent.clone(), hstep.model.clone()),
                            KnownSession::Id {
                                id,
                                workdir: Some(workdir),
                                fork,
                            },
                        );
                        (true, None)
                    }
                    super::handoff::Handoff::Cold(why) => (false, Some(why)),
                };
                handoff_warm = warm;
                journal.append(EventPayload::SessionHandoff {
                    node: node_id.to_string(),
                    from_node: source.from().to_string(),
                    warm,
                    reason,
                    mode: forks.then(|| "fork".to_string()),
                })?;
            }
            // A `--now` pause (issue #200) keeps the node's session in the
            // attempt it cut short (`journal_interrupted`): the first attempt
            // after the resume continues it on the binding it ran on, like a
            // retry would have. A host subagent has no session apb can see.
            // A fork skips it: the interrupted attempt's session is the
            // fork's, and the entry above forked the source again.
            let mut pause_session = false;
            if resume.is_none()
                && continuation.is_none()
                && !host_mode
                && !forks
                && let Some(paused) = journaled
                    .as_deref()
                    .and_then(|events| super::journal::paused_attempt_session(run_dir, events, key))
            {
                // The session is bound to the directory it ran in: an
                // isolated node resumes in the interrupted attempt's own
                // directory, not a fresh one.
                sessions.insert(
                    (paused.agent, paused.model),
                    KnownSession::Id {
                        id: paused.session,
                        workdir: paused.workdir,
                        fork: false,
                    },
                );
                pause_session = true;
            }
            // This node's own successful sessions must be findable when a
            // later node continues them.
            let handoff_source = super::handoff::is_source(playbook, node_id);
            // Set when the last attempt was killed at its deadline and the next
            // one continues its session (issue #136 item 3).
            let mut timeout_continuation = false;

            // A delayed retry continues the execution's attempt numbers.
            let mut attempt: u32 = continuation.as_ref().map_or(0, |c| c.attempt);
            let mut last_msg = String::new();
            // The problems of the last attempt's claims that the evidence
            // check refused (`on_invalid: fail`), told to the next attempt.
            let mut evidence_refused: Option<String> = None;
            // The ordinary retries of this node wait out its `retry_delay`
            // (`super::deferred`), never the first attempt of a step.
            let retry_delay = playbook.effective_retry_delay(node);
            // The chain step a delayed retry continues on.
            let entry_step = continuation.as_ref().map(|c| c.step as usize);
            // The attempt id (its `attempt_started` seq) of the last attempt.
            let started_seq: std::cell::Cell<u64> = std::cell::Cell::new(0);
            // Set once an attempt of this node ended without recording a required
            // verdict (spec 2026-08-05 section 2.2): every later attempt's prompt
            // then carries the interruption note, so the fresh agent looks for the
            // work already done instead of blindly redoing it (#71 items 3 and 5).
            //
            // SEEDED from the journal, because this flag would otherwise only ever
            // see interruptions of THIS execution. A node whose attempt was closed
            // `interrupted` by a different execution - the drive-entry reaper after
            // a driver death (spec 2.4), a supervisor retry, a `--from-node` re-run
            // - would start its fresh attempt with no note at all, and the reaped
            // case is the one where the note matters most: the process died with
            // its mid-work text, so the journal preserved no partial output either
            // and the prompt is the only channel left.
            //
            // Gated on `require_verdict`: the note closes by telling the agent to
            // record its final verdict in the status file, which is only truthful
            // when the status-file contract is in the prompt. A plain node keeps
            // the report-only contract, so extending the note there needs a text
            // split, not this flag.
            let mut was_interrupted = require_verdict
                && match &journaled {
                    Some(events) => super::journal::last_attempt_interrupted(events, key),
                    // A resume re-invocation skipped the read above; pay for one
                    // rather than silently drop the note.
                    None => super::journal::last_attempt_interrupted(&read_all(run_dir)?, key),
                };
            // The node's final status once all attempts are exhausted: TimedOut if
            // the last attempt was interrupted by a timeout, otherwise Failed.
            let mut last_timed_out = false;
            // Fallback sameness guard: the (agent, model) pair of the step that
            // was just actually attempted (not the positionally-previous step,
            // which may itself have been skipped). Compared against each
            // candidate step in turn, so a chain X -> Y -> X still attempts the
            // third step (it differs from Y, the step that just failed), while
            // X -> X collapses (identical to the step that just failed, most
            // likely doomed by the same external cause - e.g. a token lacking
            // permission - not by the agent or model).
            let mut last_tried: Option<(String, String)> = None;
            // Agents whose attempt failed non-transiently (spec 2026-08-05
            // section 2.3): an expired credential or an exhausted spend limit is
            // a property of the AGENT and its account, not of the model or the
            // prompt, so every later chain step on that agent is doomed the same
            // way and is skipped without a `fallback_triggered`. This sits
            // beside the `(agent, model)` sameness guard above rather than
            // inside it: that guard only collapses an identical binding, and the
            // gap issue #74 finding 2 describes is exactly a SAME-AGENT,
            // different-model step being walked into after a spend limit.
            // A different agent may well have its own working credential and
            // budget, so cross-agent fallback stays allowed. The set holds
            // billing accounts (`failure_class::billing_account`): the agent id
            // for every agent except zcode, whose plans are separate accounts,
            // so a paid-plan quota stop can still fall back to a free plan.
            let mut blocked_agents: BTreeSet<String> = BTreeSet::new();
            // A resume re-invocation runs the primary step only (see above);
            // an ordinary attempt walks the whole fallback chain.
            let step_count = if resume.is_some() { 1 } else { steps.len() };
            // Chain steps actually walked so far: the first attempt of every
            // later one names, on its host task, what closed the step before.
            let mut walked: u32 = 0;
            // How the last attempt closed, carried in memory to the first
            // attempt of the next chain step: its host task's `fallback_of`
            // and its `exec.entered`. Rewritten at the attempt's final
            // verdict, so a check or a protected path names the close.
            let mut last_close: Option<crate::host_task::FallbackOf> = None;
            // The attempt id and the chain step of that closing attempt.
            let mut last_close_seq: u64 = 0;
            let mut last_step: u32 = 0;
            // The hint of the step last attempted, a host transition's model.
            let mut last_hint: Option<String> = None;
            // What stops an attempt of this execution: `cancel` is the
            // node's own kill flag, which an abort and a `--now` pause both
            // latch; the pause's mark tells them apart.
            let stop_of = |interrupt: Option<&AtomicBool>| {
                super::stop_context::StopContext {
                    cancel,
                    kill: Some(cancel),
                    interrupt,
                }
                .close_reason()
            };
            let executed_by = |step: &Step| {
                if scripted {
                    crate::scenario::session::SCENARIO_AGENT
                } else if step.host {
                    crate::execution_identity::EXECUTED_BY_HOST
                } else {
                    crate::execution_identity::EXECUTED_BY_CLI
                }
                .to_string()
            };
            for (idx, step) in steps
                .iter()
                .enumerate()
                .take(step_count)
                .skip(entry_step.unwrap_or(0))
            {
                // A delayed retry re-enters its own step: no transition.
                let entering = entry_step == Some(idx) && walked == 0;
                // A pause or an abort that closed the last attempt ends the
                // walk: no transition, no next step (design 2.3 item 2).
                let stopped = super::stop_context::StopContext {
                    cancel,
                    kill: Some(cancel),
                    interrupt: None,
                };
                if walked > 0 && stopped.ends_chain() {
                    return Ok(AttemptOutcome::Finished {
                        status: NodeStatus::Cancelled,
                        output: "cancelled".to_string(),
                        events,
                    });
                }
                // Host fallback (0.23.0): taken only when every CLI attempt of
                // this execution failed before any model turn. It is not a
                // chain fallback, so it journals `execution_fallback` instead
                // of `fallback_triggered`.
                if entering {
                } else if step.fallback_host {
                    if !(cli_attempted && all_unstartable) {
                        continue;
                    }
                    journal.append(EventPayload::ExecutionFallback {
                        node: node_id.to_string(),
                        attempt: attempt + 1,
                        reason: last_start_failure.clone(),
                    })?;
                } else if idx > 0 {
                    let same_binding = last_tried
                        .as_ref()
                        .is_some_and(|(agent, model)| *agent == step.agent && *model == step.model);
                    if same_binding
                        || blocked_agents.contains(&crate::failure_class::billing_account(
                            &step.agent,
                            &step.model,
                        ))
                    {
                        continue;
                    }
                    // Both models, so a claude -> claude fallback that only
                    // changed the model is finally legible in the journal
                    // (issue #74 finding 2). A host step's models are the
                    // hints the profile declares, never a model that ran.
                    let models = if step.host {
                        (last_hint.clone(), step.model_hint.clone())
                    } else {
                        (
                            Some(
                                last_tried
                                    .as_ref()
                                    .map(|(_, model)| model.clone())
                                    .unwrap_or_else(|| steps[idx - 1].model.clone()),
                            ),
                            Some(step.model.clone()),
                        )
                    };
                    events.push(EventPayload::fallback_triggered(
                        node_id,
                        last_tried
                            .as_ref()
                            .map(|(agent, _)| agent.clone())
                            .unwrap_or_else(|| steps[idx - 1].agent.clone()),
                        step.agent.clone(),
                        profile_key.clone(),
                        models,
                        Some(transition_reason(
                            (last_step as usize) < cascade,
                            last_close.as_ref(),
                        )),
                        Some(executed_by(step)),
                    ));
                }
                last_tried = Some((step.agent.clone(), step.model.clone()));
                last_hint = step.model_hint.clone();
                walked += 1;
                let mut step_attempts: u32 = 0;
                // The profile path builds the adapter from the fixed invocation
                // (call form + canonical binary from the manifest), so that editing
                // agents.<id>.invocation in the config between start and resume does
                // not silently change the prompt contract. The adapter itself is
                // built per attempt below: a fresh attempt and a resumed one use
                // different forms of this invocation.
                let base_spec: Option<(apb_core::config::InvocationDef, PathBuf)> =
                    step.invocation.as_ref().map(|ri| {
                        let mut spec = ri.spec.clone();
                        // A profile's `zcode_mode` narrows (or restates) the
                        // autonomy grant of its zcode steps; the base form's
                        // `--mode build` is untouched, so a run without
                        // autonomy still cannot write.
                        if let Some(args) = entry.zcode_mode.and_then(|mode| {
                            crate::invocation::profile_mode_args(&step.agent, mode)
                        }) {
                            spec.autonomous_args = args;
                        }
                        (spec, ri.canonical_executable.clone())
                    });
                let binding = (step.agent.clone(), step.model.clone());
                // A deadline continuation is granted once per step.
                let mut timeout_continued = false;
                // A resume that found no session is retried fresh once per step.
                let mut lost_session_retried = false;
                // The minimal agent environment and the profile's
                // `process_env` plan for this step's own agent.
                let step_env = step_env::for_step(
                    run_dir,
                    node_id,
                    &entry,
                    &step_env::StepTarget {
                        agent: &step.agent,
                        model: &step.model,
                        host: step.host,
                    },
                    isolated,
                    env_scrub,
                )?;
                // The node's own retry budget is walked by `try_i`; an
                // INFRASTRUCTURE retry (spec 2026-08-05 section 2.3) does not
                // advance it, which is why this is a while loop and not
                // `for try_i in 0..=retries`. `infra_used` counts the separate
                // infrastructure budget, whose size IS the length of the backoff
                // schedule (default two: 5 s, then 30 s).
                let mut try_i: u32 = match (&continuation, entering) {
                    (Some(c), true) => c.retry,
                    _ => 0,
                };
                let mut infra_used: usize = 0;
                let backoff = crate::failure_class::backoff_schedule();
                // Set when `try_i` just advanced for an ordinary retry; the
                // classification of the failure it follows.
                let mut retry_next = false;
                let mut last_failure_kind: Option<String> = None;
                while try_i <= retries {
                    // Set by the failure handling below when it spent an
                    // infrastructure retry instead of a node retry: the same
                    // executor is attempted again after a backoff, and `try_i`
                    // stays where it is.
                    let mut infra_retry = false;
                    // Cancellation (this branch lost a join:any) - exit with status
                    // Cancelled, not counting this as a failure. A run past
                    // its deadline spawns no further attempt either.
                    if cancel.load(Ordering::Relaxed) || crate::run_deadline::refuses_work(run_dir)
                    {
                        return Ok(AttemptOutcome::Finished {
                            status: NodeStatus::Cancelled,
                            output: "cancelled".to_string(),
                            events,
                        });
                    }
                    // An ordinary retry of a node with a `retry_delay` waits:
                    // the drive holds the node and continues the execution
                    // here, on this step and binding, once the delay passed.
                    if std::mem::take(&mut retry_next)
                        && let Some(policy) = retry_delay
                    {
                        let wait =
                            crate::failure_class::retry_after(&last_msg, apb_core::clock::now_ms());
                        events.push(EventPayload::RetryDeferred {
                            node: node_id.to_string(),
                            after_attempt: started_seq.get(),
                            retry: try_i,
                            step: idx as u32,
                            binding: binding_digest.clone(),
                            delay_ms: super::deferred::delay_ms(policy, try_i, wait),
                            failure_kind: last_failure_kind.take(),
                        });
                        return Ok(AttemptOutcome::Deferred { events });
                    }
                    attempt += 1;
                    step_attempts += 1;
                    if try_i > 0 {
                        events.push(EventPayload::RetryStarted {
                            node: node_id.into(),
                            attempt,
                        });
                    }
                    // The session this attempt continues, if any (issue #136
                    // item 2): only after an earlier attempt of this execution (or
                    // for an answer round), only on the binding that left it, and
                    // only for an agent with a resume form.
                    let answer_round = resume.is_some() && attempt == 1;
                    let handoff_round = handoff_warm && attempt == 1;
                    let pause_round = pause_session && attempt == 1;
                    // The third element marks a source session this attempt
                    // forks instead of continuing.
                    let continued: Option<(String, Option<PathBuf>, bool)> = match &base_spec {
                        Some((_, program))
                            if !step.host
                                && (attempt > 1
                                    || answer_round
                                    || handoff_round
                                    || pause_round)
                                && crate::invocation::resume_argv(&step.agent).is_some() =>
                        {
                            resolve_session(&mut sessions, &binding, program)
                        }
                        _ => None,
                    };
                    // Where the attempt runs, and inside what (`node/sandbox.rs`):
                    // the node's own directory, a sandbox over the node's tree, or
                    // for `best_effort` without one a fresh scratch directory with
                    // the skill copies. A node this machine can no longer isolate
                    // fails here, before anything is spawned.
                    let place = match sandbox::place(
                        &iso,
                        &sandbox::AttemptInput {
                            run_dir,
                            node_dir: &node_dir,
                            node_id,
                            key: &key,
                            attempt,
                            entry: &entry,
                            continued: continued.as_ref().and_then(|(_, wd, _)| wd.as_deref()),
                            agent: &step.agent,
                            program: &base_spec.as_ref().map_or_else(
                                || step.agent.clone(),
                                |(_, p)| p.to_string_lossy().into_owned(),
                            ),
                            process: step_env.process.as_deref(),
                            settings: step_env.hermetic.as_ref().map(|h| h.settings.as_path()),
                            host: step.host,
                            read_only: node.read_only,
                        },
                    )? {
                        sandbox::Placed::Run(place) => place,
                        sandbox::Placed::Refused(output) => {
                            return Ok(AttemptOutcome::Finished {
                                status: NodeStatus::Failed,
                                output,
                                events,
                            });
                        }
                    };
                    let attempt_workdir: PathBuf = place.cwd.clone();
                    // The proof runs inside the first attempt's placement,
                    // before the read-only or scope state is taken and
                    // before anything is spawned (spec node-contracts D4).
                    if let Some((green, script, state)) = proof.clone() {
                        let outcome: Option<
                            Result<Result<crate::scheduler::prove::Proved, String>, EngineError>,
                        > = match state {
                            crate::scheduler::prove::ProofState::Due => {
                                Some(crate::scheduler::prove::run(
                                    journal,
                                    run_dir,
                                    &script,
                                    node_id,
                                    &node_dir,
                                    &attempt_workdir,
                                    place.sandbox.as_deref(),
                                    green,
                                ))
                            }
                            crate::scheduler::prove::ProofState::Open(proved) => {
                                Some(Ok(Ok(proved)))
                            }
                            crate::scheduler::prove::ProofState::NotDue => None,
                        };
                        if outcome.is_some() {
                            // The proof ran (or an open one was consumed):
                            // later attempts of this execution never prove.
                            proof = None;
                        }
                        if let Some(proved) = outcome {
                            match proved {
                                // Red: go on with the attempt.
                                Ok(Ok(crate::scheduler::prove::Proved::FailedFirst)) => {}
                                // Green: the proof decides, the agent never runs.
                                Ok(Ok(crate::scheduler::prove::Proved::GreenBefore(
                                    crate::scheduler::prove::Green::Fail,
                                ))) => {
                                    return Ok(AttemptOutcome::Finished {
                                        status: NodeStatus::Failed,
                                        output: format!(
                                            "check_green_before: success_check `{script}` passed before the agent ran, so a pass after it would prove nothing; the agent was not started"
                                        ),
                                        events,
                                    });
                                }
                                Ok(Ok(crate::scheduler::prove::Proved::GreenBefore(
                                    crate::scheduler::prove::Green::Skip,
                                ))) => {
                                    return Ok(AttemptOutcome::Finished {
                                        status: NodeStatus::Succeeded,
                                        output: format!(
                                            "already done: success_check `{script}` passed before the agent ran; the agent was not started"
                                        ),
                                        events,
                                    });
                                }
                                // An open proof that changed the tree (a
                                // crash before its `node_finished`): the
                                // same failure, without the paths it named.
                                Ok(Ok(crate::scheduler::prove::Proved::ChangedTree)) => {
                                    return Ok(AttemptOutcome::Finished {
                                        status: NodeStatus::Failed,
                                        output: format!(
                                            "{}: success_check `{script}` changed the tree while proving it fails first, or could not be shown to leave it alone",
                                            crate::scheduler::prove::CHECK_CHANGED_TREE
                                        ),
                                        events,
                                    });
                                }
                                // A changed tree, or a comparison cut short.
                                Ok(Err(reason)) => {
                                    return Ok(AttemptOutcome::Finished {
                                        status: NodeStatus::Failed,
                                        output: reason,
                                        events,
                                    });
                                }
                                Err(e) => return Err(e),
                            }
                        }
                    }
                    // A read-only node: the sandbox enforces it, or the
                    // tree's state is taken now and compared once the
                    // process ended (`node/read_only.rs`). Taken before
                    // `attempt_started`, which records the tier.
                    // A scenario run takes no tree state: its check is scripted.
                    let scripted_check = node.read_only
                        && crate::scenario::session::skips(
                            run_dir,
                            crate::scenario::BoundaryKind::ReadOnlyCheck,
                        );
                    // In a batch, the attempt's interval opens here, so a
                    // detected check can name the members that ran beside
                    // it; an enforced member keeps its interval too, so a
                    // detected peer can name it. A scripted attempt runs
                    // nothing and keeps none.
                    let mut read_only_interval = batch_peers
                        .as_ref()
                        .filter(|_| node.read_only && !scripted_check)
                        .map(|p| p.open(node_id));
                    let read_only_peers = read_only_interval
                        .as_ref()
                        .map(read_only::OpenInterval::peers);
                    // A scoped node takes the same before state whatever its
                    // isolation tier: the sandbox binds directories and
                    // cannot enforce globs (spec node-contracts D3).
                    // A scenario run resolved no scope above, so it takes
                    // no tree state and checks nothing.
                    let scope_before = write_scope
                        .as_ref()
                        .map(|_| read_only::Before::take(node_id, attempt, &node_dir, None));
                    let read_only_before =
                        (node.read_only && place.sandbox.is_none() && !scripted_check).then(|| {
                            read_only::Before::take(
                                node_id,
                                attempt,
                                &node_dir,
                                read_only_peers.clone(),
                            )
                        });
                    let attempt_read_only = match &read_only_before {
                        Some(before) => Some(before.record()),
                        None if node.read_only && !scripted_check => Some(read_only::enforced()),
                        None => None,
                    };
                    // The invocation form of this attempt: the resume form for a
                    // continued session, else the base form plus whatever makes
                    // the new session findable later (`FreshSession`).
                    let mut fresh: Option<crate::invocation::FreshSession> = None;
                    // Host execution mode (0.23.0): the skill paths a host
                    // task hands over, materialized from the run snapshot
                    // like a CLI step's (the attempt's own copy for an
                    // isolated node, the shared per-bundle copy otherwise).
                    let host_skills: Vec<String> = if !step.host || entry.skills.is_empty() {
                        Vec::new()
                    } else {
                        let base = if isolated {
                            attempt_workdir.clone()
                        } else {
                            super::skills_copy::shared_skills_dir(run_dir, &entry)?
                        };
                        entry
                            .skills
                            .iter()
                            .map(|sk| {
                                base.join(".agents/skills")
                                    .join(&sk.name)
                                    .to_string_lossy()
                                    .into_owned()
                            })
                            .collect()
                    };
                    // How a host attempt's task closed, set by the adapter.
                    let host_closed = std::cell::Cell::new(None);
                    let adapter: Box<dyn crate::adapter::AgentAdapter + '_> = if step.host {
                        Box::new(super::host::HostAdapter {
                            run_dir,
                            journal,
                            attempt,
                            skills: host_skills,
                            outputs: node
                                .outputs
                                .as_ref()
                                .and_then(|o| serde_json::to_value(o).ok()),
                            model_hint: step.model_hint.clone(),
                            hint_source: step.hint_source.clone(),
                            fallback_of: if walked > 1 && step_attempts == 1 {
                                last_close.clone()
                            } else {
                                None
                            },
                            closed: Some(&host_closed),
                            question_timeout: *question_timeout_seconds,
                            default_answer: default_answer.clone(),
                        })
                    } else if scripted {
                        Box::new(crate::scenario::adapter::ScenarioAdapter {
                            run_dir,
                            node: node_id,
                            item: key.item,
                        })
                    } else {
                        let adapter: Box<dyn crate::adapter::AgentAdapter> = match &base_spec {
                            Some((base, program)) => {
                                let spec = match &continued {
                                    Some((sid, _, true)) => {
                                        crate::invocation::fork_spec(base, &step.agent, sid)
                                            .expect("a forked session implies a fork form")
                                    }
                                    Some((sid, _, false)) => {
                                        crate::invocation::resume_spec(base, &step.agent, sid)
                                            .expect("a continued session implies a resume form")
                                    }
                                    None => {
                                        let f = crate::invocation::fresh_session(
                                            &step.agent,
                                            &key.session_title(run_id, attempt),
                                        );
                                        let mut spec = base.clone();
                                        match &f {
                                            crate::invocation::FreshSession::Assigned {
                                                args,
                                                ..
                                            }
                                            | crate::invocation::FreshSession::Titled {
                                                args,
                                                ..
                                            } => spec.argv.extend(args.iter().cloned()),
                                            crate::invocation::FreshSession::Printed => {}
                                        }
                                        fresh = Some(f);
                                        spec
                                    }
                                };
                                Box::new(crate::adapter::CliAdapter {
                                    program: program.to_string_lossy().into_owned(),
                                    spec,
                                })
                            }
                            None => adapter_for(&step.agent)?,
                        };
                        // Desktop-history sync (`agents.zcode.ui_sync`); a run
                        // that processes external data leaves no row there.
                        if crate::external_data::is_flagged(run_dir) {
                            adapter
                        } else {
                            crate::zcode_ui_sync::wrap_step(
                                adapter,
                                &step.agent,
                                base_spec.as_ref().map(|(spec, _)| spec),
                            )
                        }
                    };
                    // Where to stream the attempt's NDJSON events (acp transport); one
                    // file per attempt. The headless field ignores it.
                    let stream_log = run_dir
                        .join("agent-stream")
                        .join(format!("{}.jsonl", key.stem(attempt)));
                    // Per-attempt status file (subtask S2): the agent MAY write
                    // its final verdict here as JSON; the engine reads it before
                    // parsing the textual report. Set for EVERY attempt,
                    // independent of any success_check; `place` cleared any file
                    // a prior execution left at its path (issue #70 item 3).
                    let status_file = place.status_file.clone();
                    // This attempt's raw output (issue #67 item 10), cleared
                    // the same way when a re-run restarts the counter.
                    let transcript_dir =
                        super::transcript::attempt_dir(run_dir, &key.stem(attempt))?;
                    // This attempt's prompt. A continued session already holds the
                    // node prompt, so it gets only what happened since: the answer
                    // (answer round), the deadline note, or why the last attempt
                    // failed. A fresh attempt gets the assembled node prompt, plus
                    // the interruption note when a previous attempt of this node was
                    // cut off mid-work. Appended here rather than inside
                    // `render_node_prompt`, so the recovery note (fixed text) does
                    // not shift the node's cache key.
                    // The host fallback step of a `cli` run asks its
                    // question the host way (a `blocked` submission), never
                    // through the CLI's tool or stdout marker.
                    let step_text: std::borrow::Cow<'_, str> =
                        match (&cli_question_paragraph, step.fallback_host) {
                            (Some(p), true) => std::borrow::Cow::Owned(text.replacen(
                                &format!("\n\n{p}"),
                                &format!("\n\n{}", super::host::HOST_QUESTION_PARAGRAPH),
                                1,
                            )),
                            _ => std::borrow::Cow::Borrowed(text.as_str()),
                        };
                    // The attempt's evidence session (`crate::evidence`),
                    // opened before it starts and bound to its
                    // `attempt_started` in `on_spawn`.
                    let evidence_session = match &node.evidence {
                        Some(spec) => Some(crate::evidence::session::open(
                            run_dir,
                            &crate::evidence::session::Opening {
                                run_id,
                                node: node_id,
                                item: key.item,
                                attempt_number: attempt,
                                stem: key.stem(attempt),
                                spec,
                            },
                        )?),
                        None => None,
                    };
                    // Every path between this and the explicit close below
                    // leaves the session closed on the way out, so an early
                    // error never leaves it readable.
                    let mut evidence_guard = evidence_session
                        .as_ref()
                        .map(|s| crate::evidence::session::CloseGuard::new(run_dir, s));
                    let attempt_prompt: std::borrow::Cow<'_, str> = match &continued {
                        Some(_) if answer_round => std::borrow::Cow::Borrowed(text.as_str()),
                        // A fork starts from a copy of the source's session,
                        // which holds the earlier step: it gets this node's
                        // whole prompt, and on a re-entry what the earlier
                        // attempts did.
                        Some((_, _, true)) => std::borrow::Cow::Owned(format!(
                            "{}\n\n{text}{}",
                            super::handoff::HANDOFF_PREAMBLE,
                            super::attempt_memory::retry_briefing_now(run_dir, key)
                        )),
                        // A handed-off session holds the earlier step, not
                        // this one: it gets this node's whole prompt.
                        Some(_) if handoff_round => std::borrow::Cow::Owned(format!(
                            "{}\n\n{text}",
                            super::handoff::HANDOFF_PREAMBLE
                        )),
                        Some(_) => {
                            let why = if pause_round {
                                Continuation::Paused
                            } else if timeout_continuation {
                                Continuation::Deadline
                            } else if was_interrupted {
                                Continuation::Interrupted
                            } else {
                                Continuation::Failed(&last_msg)
                            };
                            // Supervisor notes applied since reach the continued
                            // session too: it never saw the assembled prompt that
                            // would carry them.
                            let journal_now = read_all(run_dir)?;
                            let notes = crate::context::supervisor_notes_section(&journal_now);
                            std::borrow::Cow::Owned(format!(
                                "{}{}{notes}",
                                continuation_prompt(why, !status_note.is_empty()),
                                super::attempt_memory::retry_briefing(run_dir, &journal_now, key)
                            ))
                        }
                        None if was_interrupted => std::borrow::Cow::Owned(format!(
                            "{step_text}\n\n{}\n\n{}{item_section}{}",
                            super::status_file::INTERRUPTION_NOTE,
                            notes_note,
                            super::attempt_memory::retry_briefing_now(run_dir, key)
                        )),
                        None => std::borrow::Cow::Owned(format!(
                            "{step_text}\n\n{}{item_section}{}",
                            notes_note,
                            super::attempt_memory::retry_briefing_now(run_dir, key)
                        )),
                    };
                    let attempt_prompt = match (&evidence_session, &node.evidence) {
                        (Some(session), Some(spec)) => std::borrow::Cow::Owned(format!(
                            "{attempt_prompt}{}",
                            crate::context::evidence_section(
                                session,
                                spec,
                                spec.budget_chars
                                    .unwrap_or(crate::grade::reader::DEFAULT_BUDGET_CHARS),
                                evidence_refused.as_deref(),
                            )
                        )),
                        _ => attempt_prompt,
                    };
                    // The fixed `## untrusted input` section rides on the
                    // task and is appended by the transport after every
                    // other block, so it stays the last text the agent
                    // reads, outside the cache-keyed render above.
                    let untrusted_section = untrusted_prompt_section(playbook, node_id);
                    // The note named the earlier attempt in this prompt;
                    // clear it so a later attempt that fails some other way
                    // does not inherit it.
                    evidence_refused = None;
                    timeout_continuation = false;
                    let attempt_policy = spawn_env
                        .with_attempt(attempt)
                        .with_process(step_env.process.clone())
                        .with_sandbox(place.sandbox.clone())
                        .with_evidence(evidence_session.clone())
                        .with_cloud(step.invocation.as_ref().and_then(|i| i.cloud.clone()));
                    let task = AgentTask {
                        prompt: attempt_prompt.as_ref(),
                        untrusted_section,
                        model: &step.model,
                        workdir: &attempt_workdir,
                        timeout,
                        stream_log: Some(&stream_log),
                        // A continued session delivers no SOUL: it already
                        // carries its role prompt.
                        soul: if continued.is_some() {
                            None
                        } else {
                            soul_text.as_deref()
                        },
                        grant_autonomy,
                        spawn_env: &attempt_policy,
                        interactive: *interactive,
                        // Ordinary agent_task attempts carry the spec 6.2 report
                        // contract so the agent's self-assessed status routes the node.
                        // An answer round resumes a session that already has it;
                        // `answer_followup` points back at it in one line.
                        report_contract: !answer_round,
                        node: node_id,
                        agent: &step.agent,
                        // Node-output contract (Finding 2 of issue #56): honor
                        // `outputs.extract` so the persisted output is the
                        // agent's marker-wrapped work product, robust to host
                        // Stop-hook / guardrail turns injected after the work.
                        extract: node.outputs.as_ref().and_then(|o| o.extract.as_deref()),
                        // Handed to the agent as APB_STATUS_FILE; read back below
                        // before the success_check gate.
                        status_file: Some(status_file.clone()),
                        // Hermetic isolation (subtask S1): Some only for a
                        // hermetic profile on an isolation-capable agent.
                        hermetic_settings: step_env.hermetic.clone(),
                        transcript_dir: Some(&transcript_dir),
                        output_limits: cfg.output_limits(),
                    };
                    // Billed use (`pause::billing`): the basis is read again
                    // from what this spawn sees, and work the run holds no
                    // confirmation for pauses the run before it starts. A
                    // host step runs in the host's own session.
                    if !step.host
                        && let Some(pause) = crate::pause::billing::spawn_hold(
                            run_dir,
                            &step.agent,
                            crate::adapter::read_cost_basis(&task).basis,
                        )
                    {
                        return Ok(AttemptOutcome::EnginePaused { pause, events });
                    }
                    // Spawn-time attempt journaling. The adapter invokes `on_spawn`
                    // right after the agent process starts, so `attempt_started`
                    // (carrying the child pid) is on disk BEFORE the agent does any
                    // work: a crash mid-attempt then leaves an open attempt the
                    // fold maps to interrupted. `spawn_at` records the spawn instant
                    // for `duration_ms`; `spawn_err` carries an append failure from
                    // inside the callback back out so it is not swallowed.
                    let cur_attempt = attempt;
                    let agent_name = step.agent.clone();
                    let soul_del = step.soul_delivery.clone();
                    let smode = Some(skills_mode.to_string());
                    let spawn_at: std::cell::Cell<Option<std::time::Instant>> =
                        std::cell::Cell::new(None);
                    let spawn_err: std::cell::RefCell<Option<EngineError>> =
                        std::cell::RefCell::new(None);
                    let attempt_model = (!scripted).then(|| step.model.clone());
                    let attempt_transcript = Some(super::transcript::relative(&key.stem(attempt)));
                    let attempt_dir = Some(attempt_workdir.display().to_string());
                    // The first attempt of a step other than the first one
                    // walked names the close that moved the walk here.
                    let attempt_exec = Some(crate::execution_identity::ExecStep {
                        binding: binding_digest.clone(),
                        step: idx as u32,
                        source: step.exec_source.clone(),
                        executed_by: executed_by(step),
                        entered: (walked > 1 && step_attempts == 1)
                            .then_some(last_close.as_ref())
                            .flatten()
                            .map(|close| crate::execution_identity::StepEntry {
                                from_step: last_step,
                                closed_attempt: last_close_seq,
                                reason: transition_reason(
                                    (last_step as usize) < cascade,
                                    Some(close),
                                ),
                            }),
                    });
                    let on_spawn = |pid: u32, spawn_ms: u64| {
                        spawn_at.set(Some(std::time::Instant::now()));
                        match journal.append_seq(EventPayload::AttemptStarted {
                            item: None,
                            node: node_id.to_string(),
                            attempt: cur_attempt,
                            agent: agent_name.clone(),
                            soul_delivery: soul_del.clone(),
                            skills_mode: smode.clone(),
                            pid: Some(pid),
                            spawn_ms: Some(spawn_ms),
                            model: attempt_model.clone(),
                            workdir: attempt_dir.clone(),
                            transcript: attempt_transcript.clone(),
                            token: attempt_policy.attempt_token.clone(),
                            isolation: place.record.clone(),
                            exec: attempt_exec.clone(),
                            cloud: attempt_policy
                                .cloud
                                .as_ref()
                                .map(crate::event::AttemptCloud::of),
                        }) {
                            Ok(seq) => {
                                started_seq.set(seq);
                                super::provenance::attempt_started(run_dir, node_id, seq);
                                if let Some(session) = &evidence_session
                                    && let Err(e) = crate::evidence::session::bind_attempt(
                                        run_dir, session, seq,
                                    )
                                {
                                    *spawn_err.borrow_mut() = Some(e);
                                }
                                if let Err(e) = read_only::journal_check(
                                    journal,
                                    node_id,
                                    cur_attempt,
                                    attempt_read_only.as_ref(),
                                ) {
                                    *spawn_err.borrow_mut() = Some(e);
                                }
                            }
                            Err(e) => *spawn_err.borrow_mut() = Some(e),
                        }
                    };
                    // Live channel observation (spec 2026-07-20, Task 11): for a
                    // live attempt the adapter's drive-owned poll loop calls
                    // `on_tick` on THIS (the drive) thread each wait iteration,
                    // where drive journals the question/answer round as it lands
                    // through `observe_live_channels`. The single-writer
                    // invariant holds: no second thread journals. A journal
                    // failure is carried out of the closure like `spawn_err`.
                    let tick_err: std::cell::RefCell<Option<EngineError>> =
                        std::cell::RefCell::new(None);
                    // Set by `on_tick` when the open question timed out with no
                    // default answer: the message fails the attempt (Task 5
                    // wording) and `abort` tells the adapter to tear the agent
                    // down. Attempt-local, so only this node fails.
                    let timeout_msg: std::cell::RefCell<Option<String>> =
                        std::cell::RefCell::new(None);
                    let abort = AtomicBool::new(false);
                    let notifier = crate::notify::send::Notifier::of_run_dir(run_dir);
                    let on_tick = || {
                        if tick_err.borrow().is_some() || abort.load(Ordering::Relaxed) {
                            return;
                        }
                        // Unqualified via `use super::*`: node.rs already reaches
                        // scheduler that way, so no new module edge is added.
                        match tick_live_observation(
                            run_dir,
                            node_id,
                            journal,
                            live_q_timeout,
                            live_default.as_deref(),
                            notifier.as_ref(),
                        ) {
                            Ok(Some(msg)) => {
                                *timeout_msg.borrow_mut() = Some(msg);
                                abort.store(true, Ordering::Relaxed);
                            }
                            Ok(None) => {}
                            Err(e) => *tick_err.borrow_mut() = Some(e),
                        }
                    };
                    let live_hooks = live.as_ref().map(|lc| crate::adapter::LiveHooks {
                        inject: crate::adapter::LiveInject {
                            exe: lc.exe.clone(),
                            run_id: run_id.to_string(),
                            attempt: cur_attempt,
                            timeout_ms: lc.timeout_ms,
                        },
                        on_tick: &on_tick,
                        abort: &abort,
                    });
                    // Stall anomaly (spec 2026-07-21): the adapter's poll loop
                    // calls this once if the attempt runs past its estimate. It
                    // journals a SupervisorAction marker (which run_status reads
                    // back as `past_estimate`) plus an Anomaly wake so a waiting
                    // supervisor returns. A journal failure is carried out like
                    // `spawn_err`/`tick_err`. Built only for a node that set
                    // `expected_duration`; otherwise the hook is `None`.
                    let stall_err: std::cell::RefCell<Option<EngineError>> =
                        std::cell::RefCell::new(None);
                    let on_stall = |elapsed: Duration| {
                        let detail = format!(
                            "agent_task node `{node_id}` attempt {cur_attempt} is running past its estimate: {}s elapsed vs {}s expected; the run may be stalled",
                            elapsed.as_secs(),
                            expected_secs.unwrap_or(0),
                        );
                        if let Err(e) = journal.append(EventPayload::SupervisorAction {
                            action: crate::stall::STALL_ACTION.to_string(),
                            node: Some(node_id.to_string()),
                            detail: detail.clone(),
                        }) {
                            *stall_err.borrow_mut() = Some(e);
                            return;
                        }
                        if let Err(e) = journal.raise_wake(
                            run_dir,
                            crate::event::WakeTrigger::Anomaly,
                            node_id,
                            detail,
                        ) {
                            *stall_err.borrow_mut() = Some(e);
                        }
                    };
                    let stall_hooks = expected_secs.map(|s| crate::adapter::StallHooks {
                        expected: Duration::from_secs(s),
                        on_stall: &on_stall,
                    });
                    // Live control observation (finding 7 of issue #42, third
                    // item of issue #40): the adapter's poll loop calls this on
                    // THIS (the drive) thread each iteration. It journals every
                    // control message that lands mid-attempt as `control_received`
                    // - so a supervisor sees its message was seen live, not only
                    // at the next node boundary - and, on a `Control::Interrupt`,
                    // journals `attempt_interrupted` and sets `interrupt` so the
                    // poll loop SIGKILLs the agent. A journal failure is carried
                    // out like `tick_err`/`stall_err`. The baseline is the last
                    // control seq already posted when this attempt began, so a
                    // command queued before the attempt is not re-acked.
                    let control_err: std::cell::RefCell<Option<EngineError>> =
                        std::cell::RefCell::new(None);
                    let interrupt = AtomicBool::new(false);
                    // Hard-fail if the baseline cannot be read: a None baseline
                    // would replay the channel and a stale interrupt must never
                    // replay into this fresh attempt.
                    let control_seen: std::cell::Cell<Option<u64>> =
                        std::cell::Cell::new(latest_control_seq(run_dir)?);
                    let on_control_poll = || {
                        if control_err.borrow().is_some() {
                            return;
                        }
                        match observe_control(
                            run_dir,
                            node_id,
                            cur_attempt,
                            journal,
                            control_seen.get(),
                        ) {
                            Ok((new_seen, interrupt_requested)) => {
                                control_seen.set(new_seen);
                                if interrupt_requested {
                                    interrupt.store(true, Ordering::Relaxed);
                                }
                            }
                            Err(e) => *control_err.borrow_mut() = Some(e),
                        }
                    };
                    let control_hooks = crate::adapter::ControlHooks {
                        on_poll: &on_control_poll,
                        interrupt: &interrupt,
                    };
                    // --- 0.23.0 protected paths (C6): the files as they were
                    // before this attempt. ---
                    let protect_snapshot = super::protect::Snapshot::take(
                        run_dir,
                        node_id,
                        attempt,
                        &node_dir,
                        node.kind.protect_globs(),
                    )?;
                    step_env.journal(journal, node_id, attempt, &step.agent)?;
                    let mut outcome = adapter.run_cancellable(
                        &task,
                        cancel,
                        Some(&on_spawn),
                        live_hooks.as_ref(),
                        stall_hooks.as_ref(),
                        Some(&control_hooks),
                    );
                    // The attempt ended: its evidence session serves no
                    // more reads. The spawn or bind error is reported
                    // first; a close error never hides it.
                    if let Some(session) = &evidence_session {
                        let closed = crate::evidence::session::close(run_dir, session);
                        if let Some(g) = &mut evidence_guard {
                            g.defuse();
                        }
                        if let Some(e) = spawn_err.borrow_mut().take() {
                            return Err(e);
                        }
                        closed?;
                    } else if let Some(e) = spawn_err.borrow_mut().take() {
                        return Err(e);
                    }
                    if let Some(e) = tick_err.borrow_mut().take() {
                        return Err(e);
                    }
                    if let Some(e) = stall_err.borrow_mut().take() {
                        return Err(e);
                    }
                    if let Some(e) = control_err.borrow_mut().take() {
                        return Err(e);
                    }
                    // A scenario that has no answer for this attempt stops
                    // the run under `on_missing: error`.
                    if let Some(e) = crate::scenario::session::halt_error(run_dir) {
                        return Err(e);
                    }
                    // Host fallback (0.23.0): whether this CLI attempt failed
                    // before any model turn - the process never started (a
                    // missing binary) or the agent is not logged in. An
                    // auth-looking message after a model turn (reported
                    // usage, a real reply) is the agent's own failure: the
                    // step never re-runs as a host task then.
                    let unstartable = !step.host
                        && match &outcome {
                            Err(f) => {
                                spawn_at.get().is_none()
                                    || (!f.model_turn
                                        && crate::failure_class::classify(&f.message)
                                            == FailureKind::Auth)
                            }
                            Ok(_) => false,
                        };
                    // How the attempt ended as the process exited; the
                    // verdict below adds what it establishes (a rejecting
                    // check, a protected path, the failure classification)
                    // and rewrites the close before the next step reads it.
                    let mut end = crate::host_task::hint::AttemptEnd {
                        host_closed: host_closed.get(),
                        replied: outcome.is_ok(),
                        timed_out: matches!(&outcome, Err(f) if f.class == ErrorClass::Timeout),
                        interrupted: interrupt.load(Ordering::Relaxed),
                        unstartable,
                        stop: stop_of(Some(&interrupt)),
                        ..Default::default()
                    };
                    let close_now = move |end: &crate::host_task::hint::AttemptEnd<'_>| {
                        Some(crate::host_task::FallbackOf {
                            attempt,
                            reason: crate::host_task::hint::close_reason(end),
                        })
                    };
                    last_close = close_now(&end);
                    last_step = idx as u32;
                    if !step.host {
                        cli_attempted = true;
                        if unstartable {
                            if let Err(f) = &outcome {
                                last_start_failure = f.message.clone();
                            }
                        } else {
                            all_unstartable = false;
                        }
                    }
                    // The agent process is gone; everything below until the
                    // `attempt_finished` (status file, session lookup,
                    // success_check) is the drive finishing the attempt. Say
                    // so, so a reader does not take the exited pid for a lost
                    // attempt meanwhile (issue #107).
                    if spawn_at.get().is_some() {
                        journal.append(EventPayload::AttemptExited {
                            item: None,
                            node: node_id.into(),
                            attempt,
                        })?;
                    }
                    // What the attempt lost of its output (bounded agent
                    // output), for every `attempt_finished` below.
                    let mut capture = match &outcome {
                        Ok(report) => report.capture.clone(),
                        Err(f) => f.capture.clone(),
                    };
                    // A read-only node's tree, compared before protect puts
                    // anything back, so a change to a protected path is seen
                    // as the read-only violation it is.
                    // An error of the check (its evidence or journal) is
                    // raised only after protect ran, so a protected path is
                    // put back whatever the check met.
                    // A scoped node is never also read-only (V170): its
                    // check runs at the same point, before protect puts
                    // anything back.
                    let write_violation = match (&scope_before, &write_scope) {
                        (Some(before), Some(scope)) => {
                            super::write_scope::finish(before, scope, attempt, run_dir, workdir)
                        }
                        _ => Ok(None),
                    };
                    let read_only_violation = match read_only_before {
                        Some(before) => before.finish(run_dir, workdir, journal),
                        None if scripted_check => {
                            let dirty = crate::scenario::session::of(run_dir)
                                .map(|s| {
                                    s.read_only_dirty(&crate::scenario::BoundaryKey {
                                        item: key.item.map(str::to_string),
                                        ..crate::scenario::session::node_key(node_id)
                                    })
                                })
                                .unwrap_or_default();
                            read_only::scripted(journal, node_id, attempt, &dirty)
                        }
                        None => Ok(None),
                    };
                    // The interval closes after the after state was taken;
                    // an enforced member (no `Before`) closes its own here.
                    if let Some(interval) = &mut read_only_interval {
                        interval.close();
                    }
                    // --- 0.23.0 protected paths (C6): undo and name any change
                    // to a protected file before anything else reads the tree. ---
                    let protect_violation = match protect_snapshot {
                        Some(snapshot) => snapshot.check_and_restore(journal)?,
                        None => None,
                    };
                    let read_only_violation = read_only_violation?;
                    let write_violation = write_violation?;
                    // A sandboxed attempt's changes to what redirects git
                    // are put back and fail it like a protected path.
                    let protect_violation = super::protect::Violation::join(
                        protect_violation,
                        place
                            .sandbox
                            .as_deref()
                            .and_then(crate::sandbox::SandboxPlan::check_git)
                            .map(|g| super::protect::Violation {
                                reason: g.reason,
                                fatal: g.fatal,
                            }),
                    );
                    // A tampered snapshot copy, or a repository the engine
                    // could not put back, fails the node at once: a retry
                    // would start from a tree the engine could not restore.
                    // So does a read-only node that changed its tree: the
                    // tree is no longer the one it was asked to read, and no
                    // retry, fallback, deferral or pause path may run it
                    // again.
                    // A write outside the scope is fatal like a read-only
                    // violation: no retry, no fallback, no deferral; the
                    // attempt journals `failed` with failure_kind
                    // `write_scope` (spec node-contracts D3).
                    let write_violated = write_violation.is_some();
                    let fatal = match (&read_only_violation, &write_violation, &protect_violation) {
                        (_, Some(ws), Some(p)) => Some(format!("{ws}; {}", p.reason)),
                        (_, Some(ws), None) => Some(ws.clone()),
                        (Some(ro), _, Some(p)) => Some(format!("{ro}; {}", p.reason)),
                        (Some(ro), _, None) => Some(ro.clone()),
                        (None, _, Some(p)) if p.fatal => Some(p.reason.clone()),
                        (None, _, _) => None,
                    };
                    if let Some(reason) = fatal {
                        let duration_ms = spawn_at.get().map(|t| t.elapsed().as_millis() as u64);
                        let kind = if write_violated {
                            Some(super::write_scope::WRITE_SCOPE.to_string())
                        } else {
                            None
                        };
                        journal.append(EventPayload::AttemptFinished {
                            item: None,
                            output_truncated: capture.truncated.clone(),
                            transcript_incomplete: capture.transcript_incomplete,
                            node: node_id.into(),
                            attempt,
                            status: "failed".into(),
                            duration_ms,
                            session: None,
                            summary: None,
                            rejected_output: outcome
                                .as_ref()
                                .ok()
                                .map(|r| rejected_output_text(run_dir, &r.output)),
                            partial_output: None,
                            failure_kind: kind,
                            usage: None,
                            rejected_for: None,
                            rejection_fingerprint: None,
                            stalled: false,
                        })?;
                        return Ok(AttemptOutcome::Finished {
                            status: NodeStatus::Failed,
                            output: reason,
                            events,
                        });
                    }
                    // A boxed status file goes where every reader looks.
                    if let Err(e) = place.publish_status() {
                        eprintln!(
                            "apb: warning: node `{node_id}` attempt {attempt}: the status file was not published: {e}"
                        );
                    }
                    let protect_violation = protect_violation.map(|v| v.reason);
                    // Question-timeout-without-default (spec 2026-07-20, Task 11
                    // fix): the adapter tore the agent down on the abort flag.
                    // Fail this attempt with the node-named message, journaling
                    // the paired `attempt_finished`; no retry/fallback, since a
                    // question timeout does not resolve by re-running the agent.
                    if let Some(msg) = timeout_msg.borrow_mut().take() {
                        let duration_ms = spawn_at.get().map(|t| t.elapsed().as_millis() as u64);
                        journal.append(EventPayload::AttemptFinished {
                            item: None,
                            output_truncated: capture.truncated.clone(),
                            transcript_incomplete: capture.transcript_incomplete,
                            node: node_id.into(),
                            attempt,
                            status: "failed".into(),
                            duration_ms,
                            session: None,
                            summary: None,
                            rejected_output: None,
                            partial_output: None,
                            failure_kind: None,
                            usage: None,
                            rejected_for: None,
                            rejection_fingerprint: None,
                            stalled: false,
                        })?;
                        return Ok(AttemptOutcome::Finished {
                            status: NodeStatus::Failed,
                            output: msg,
                            events,
                        });
                    }
                    let spawn_instant = spawn_at.get();
                    // Remember the session this attempt ran in (issue #136 item
                    // 2), so a later attempt on this binding can continue it.
                    // The id the agent printed wins; an assigned id stands in
                    // when it printed none (and is journaled on the attempt, so
                    // an answer round can resume it too).
                    // A titled session is looked up right away only when the
                    // attempt asked a question: its answer round resumes it
                    // through the journaled id. Otherwise the lookup waits
                    // until a retry actually needs it.
                    let session_now: Option<String> = match &outcome {
                        Ok(report) => report.session.clone(),
                        // A failed fork's own session is the one its output
                        // reports, never the source's it was handed: a retry
                        // continues it.
                        Err(_)
                            if spawn_instant.is_some()
                                && continued.as_ref().is_some_and(|(_, _, fork)| *fork) =>
                        {
                            fork_reported_session(
                                &step.agent,
                                &transcript_dir,
                                cfg.output_limits().log_file_bytes,
                            )
                        }
                        // An id apb handed the attempt (a continued or an
                        // assigned session) wins over one it printed.
                        Err(_)
                            if spawn_instant.is_some()
                                && continued.is_none()
                                && !matches!(
                                    fresh,
                                    Some(crate::invocation::FreshSession::Assigned { .. })
                                ) =>
                        {
                            printed_session(&step.agent, &transcript_dir)
                        }
                        Err(_) => None,
                    }
                    // A fork never falls back to the continued id, the
                    // source's: an attempt that reported none leaves the
                    // binding on the source, so a retry forks it again.
                    .or_else(|| {
                        continued
                            .as_ref()
                            .filter(|(_, _, fork)| !fork)
                            .map(|(sid, _, _)| sid.clone())
                    })
                    .or_else(|| match (&fresh, &outcome, &base_spec) {
                        (Some(crate::invocation::FreshSession::Assigned { id, .. }), _, _)
                            if spawn_instant.is_some() =>
                        {
                            Some(id.clone())
                        }
                        (
                            Some(crate::invocation::FreshSession::Titled { title, .. }),
                            Ok(report),
                            Some((_, program)),
                        ) if report.question.is_some()
                            || (handoff_source && report.status == NodeStatus::Succeeded) =>
                        {
                            crate::invocation::lookup_titled_session(
                                &binding.0,
                                program,
                                &attempt_workdir,
                                title,
                            )
                        }
                        _ => None,
                    });
                    // A fork that reports its source's own session id did not
                    // fork: it is never continued. The binding is dropped, so
                    // the next attempt starts a fresh agent, and the reason
                    // is journaled.
                    let forked_from = continued
                        .as_ref()
                        .filter(|(_, _, fork)| *fork)
                        .map(|(sid, _, _)| sid.clone());
                    let session_now = match (session_now, &forked_from) {
                        (Some(id), Some(source_id)) if &id == source_id => {
                            sessions.remove(&binding);
                            if let Ok(report) = &mut outcome {
                                report.session = None;
                            }
                            journal.append(EventPayload::SessionHandoff {
                                node: node_id.to_string(),
                                from_node: continue_session
                                    .as_ref()
                                    .map(|c| c.from().to_string())
                                    .unwrap_or_default(),
                                warm: false,
                                reason: Some(super::handoff::FORK_REPORTED_SOURCE.to_string()),
                                mode: Some("fork".to_string()),
                            })?;
                            None
                        }
                        (s, _) => s,
                    };
                    // The checked session of a fork, the one its success
                    // recovered from the status file journals for a later
                    // handoff: `None` when it reported none or the source's.
                    let fork_session = forked_from.as_ref().and(session_now.clone());
                    // An attempt killed by the node's kill flag (a `--now`
                    // pause, issue #200) journals no finish of its own: its
                    // session (checked above, never a fork's source) is
                    // recorded next to its output, where the interrupted
                    // attempt the pause journals finds it.
                    if cancel.load(Ordering::Relaxed)
                        && spawn_instant.is_some()
                        && let Some(id) = &session_now
                    {
                        super::transcript::record_session(run_dir, &transcript_dir, id);
                    }
                    // The agent's own session transcript, next to the raw
                    // output (claude keeps it outside the run). It runs after
                    // the fork check above, so a fork that reported its
                    // source's id (cleared there) never copies the source.
                    if spawn_instant.is_some() {
                        let sid = match &outcome {
                            Ok(report) => report.session.clone(),
                            Err(_) => None,
                        }
                        // A fork's own session is only the one it reports:
                        // the continued id is the source's.
                        .or_else(|| {
                            continued
                                .as_ref()
                                .filter(|(_, _, fork)| !fork)
                                .map(|(sid, _, _)| sid.clone())
                        })
                        .or_else(|| match &fresh {
                            Some(crate::invocation::FreshSession::Assigned { id, .. }) => {
                                Some(id.clone())
                            }
                            _ => None,
                        });
                        if let Some(sid) = sid {
                            capture.record(super::transcript::copy_agent_session(
                                &step.agent,
                                &sid,
                                &transcript_dir,
                                cfg.output_limits().session_copy_bytes,
                            ));
                        }
                    }
                    if let Some(id) = &session_now {
                        sessions.insert(
                            binding.clone(),
                            KnownSession::Id {
                                id: id.clone(),
                                workdir: Some(attempt_workdir.clone()),
                                fork: false,
                            },
                        );
                        if let Ok(report) = &mut outcome
                            && report.session.is_none()
                        {
                            report.session = Some(id.clone());
                        }
                    } else if let Some(crate::invocation::FreshSession::Titled { title, .. }) =
                        &fresh
                        && spawn_instant.is_some()
                    {
                        sessions.insert(
                            binding.clone(),
                            KnownSession::Titled {
                                title: title.clone(),
                                workdir: attempt_workdir.clone(),
                            },
                        );
                    }
                    // The spawn itself failed before the callback ran: still journal
                    // a started (pid unknown) so every attempt_finished is preceded
                    // by an attempt_started.
                    if spawn_instant.is_none() {
                        started_seq.set(
                            journal.append_seq(EventPayload::AttemptStarted {
                                item: None,
                                node: node_id.into(),
                                attempt,
                                agent: step.agent.clone(),
                                soul_delivery: step.soul_delivery.clone(),
                                skills_mode: Some(skills_mode.to_string()),
                                pid: None,
                                spawn_ms: None,
                                model: attempt_model.clone(),
                                workdir: attempt_dir.clone(),
                                transcript: attempt_transcript.clone(),
                                token: attempt_policy.attempt_token.clone(),
                                isolation: place.record.clone(),
                                exec: attempt_exec.clone(),
                                cloud: attempt_policy
                                    .cloud
                                    .as_ref()
                                    .map(crate::event::AttemptCloud::of),
                            })?,
                        );
                        super::provenance::attempt_started(run_dir, node_id, started_seq.get());
                        read_only::journal_check(
                            journal,
                            node_id,
                            attempt,
                            attempt_read_only.as_ref(),
                        )?;
                    }
                    // The attempt id the next step's `exec.entered` names.
                    last_close_seq = started_seq.get();
                    let duration_ms = spawn_instant.map(|t| t.elapsed().as_millis() as u64);
                    // The attempt's verdict, read ONCE for both branches (spec
                    // 2026-08-05 section 2.1). The status file is the agent's
                    // explicit completion signal, so it decides the attempt even
                    // when the process then exited non-zero, was signalled, or was
                    // killed on the timeout: that exit is transport-level noise
                    // once the verdict exists (issue #74 finding 1).
                    let status_doc = super::status_file::StatusFileDoc::read(&status_file);
                    super::attempt_notes::journal(
                        journal,
                        node_id,
                        attempt,
                        status_doc.as_ref(),
                        outcome.as_ref().ok().map(|r| &r.host_notes_dropped),
                    )?;
                    // What the agent reported it sees against what it was
                    // handed (stream transport only), before the finish.
                    exposure::journal(
                        journal,
                        node_id,
                        attempt,
                        &step.agent,
                        exposure::Handed {
                            connectors: !manifest.grants_for(node_id).is_empty(),
                            live: live.is_some(),
                            strict_mcp: step_env.hermetic.is_some(),
                        },
                        match &outcome {
                            Ok(report) => report.exposure.as_ref(),
                            Err(f) => f.exposure.as_deref(),
                        },
                    )?;
                    let verdict = status_doc
                        .as_ref()
                        .and_then(super::status_file::StatusFileDoc::verdict);
                    match outcome {
                        Ok(mut report) => {
                            // Interactive suspension (spec 2026-07-20): the agent
                            // asked a question via the stdout marker instead of
                            // finishing. The attempt genuinely ran, so journal its
                            // paired `attempt_finished`, then hand drive a
                            // suspension to park on rather than composing a
                            // NodeFinished. The marker is honored only on
                            // interactive nodes.
                            if *interactive && let Some(q) = report.question {
                                journal.append(EventPayload::AttemptFinished {
                                    item: None,
                                    output_truncated: capture.truncated.clone(),
                                    transcript_incomplete: capture.transcript_incomplete,
                                    node: node_id.into(),
                                    attempt,
                                    status: report.status.as_str().into(),
                                    duration_ms,
                                    session: report.session.clone(),
                                    summary: Some(report.summary.clone()),
                                    rejected_output: None,
                                    partial_output: None,
                                    failure_kind: None,
                                    usage: report.usage.clone(),
                                    rejected_for: None,
                                    rejection_fingerprint: None,
                                    stalled: false,
                                })?;
                                return Ok(AttemptOutcome::Suspended {
                                    question: q.question,
                                    options: q.options,
                                });
                            }
                            // Status-file precedence (subtask S2): before the
                            // success_check gate, prefer the agent's JSON verdict
                            // in APB_STATUS_FILE when present and valid. It
                            // overrides the parsed status and, when it carries a
                            // non-empty outputs object, the node output; an absent
                            // or invalid file leaves the textual report intact (the
                            // fallback). The success_check gate below then runs on
                            // the effective status/output, so a status-file success
                            // that success_check rejects still consumes a retry and
                            // records rejected_output (S3 behavior preserved).
                            if let Some(sfr) = &verdict {
                                report.status = sfr.status;
                                if let Some(out) = &sfr.outputs {
                                    report.output = out.clone();
                                }
                            }
                            if require_verdict && verdict.is_none() {
                                end.check_rejected = true;
                                last_close = close_now(&end);
                                // Required verdict (spec 2026-08-05 section 2.2,
                                // issue #71 item 1): the process ended normally but
                                // recorded NO verdict, so whatever it printed is a
                                // mid-work message rather than a result - which is
                                // exactly how a cut-off session used to be recorded
                                // as a success. Classify the attempt interrupted,
                                // preserve the partial text, consume a retry, and
                                // tell the next attempt to look for work already
                                // done.
                                journal_interrupted_attempt(
                                    journal,
                                    InterruptedAttempt {
                                        node_id,
                                        attempt,
                                        duration_ms,
                                        session: report.session.clone(),
                                        partial: &report.output,
                                        // The process exited NORMALLY, there is
                                        // no failure detail to classify: what
                                        // the agent printed is mid-work text,
                                        // not an error message from the
                                        // transport.
                                        failure_kind: None,
                                        capture: capture.clone(),
                                    },
                                )?;
                                last_msg = report.output;
                                last_timed_out = false;
                                was_interrupted = true;
                            } else if report.status == NodeStatus::Succeeded {
                                // Empty-output anomaly (issue #42, finding 6): an
                                // attempt that reports success but produced no
                                // output at all is almost always a lost/truncated
                                // reply (e.g. a signal that emptied stdout). It
                                // stays succeeded, but a WakeRaised anomaly is
                                // journaled so the emptiness is visible in the
                                // event log, exactly like the stall anomaly.
                                if report.output.trim().is_empty() {
                                    journal.raise_wake(
                                        run_dir,
                                        crate::event::WakeTrigger::Anomaly,
                                        node_id,
                                        format!(
                                            "agent_task node `{node_id}` attempt {cur_attempt} reported success with empty output"
                                        ),
                                    )?;
                                }
                                // A success_check gates the self-report. It runs only
                                // AFTER this branch's agent has succeeded (meaning this
                                // branch was not cancelled) - we do not propagate
                                // cancellation here.
                                let contract = output_contract_of(node, item);
                                let rejection = success_check_rejection(
                                    protect_violation.as_deref(),
                                    contract,
                                    evidence_session.as_deref().zip(node.evidence.as_ref()),
                                    node.success_check.as_ref(),
                                    run_dir,
                                    &attempt_workdir,
                                    place.sandbox.as_deref(),
                                    &report.output,
                                    &key,
                                    (journal, attempt),
                                )?;
                                match rejection {
                                    // Rejected: this is an attempt FAILURE, not a
                                    // terminal node failure. Journal it as `failed`
                                    // carrying the discarded report text
                                    // (`rejected_output`), then fall through so the
                                    // retry loop iterates and, once exhausted, the
                                    // fallback chain advances - honoring max_retries
                                    // and fallbacks exactly like an ordinary failure.
                                    // The raw agent text is preserved for the
                                    // downstream `nodes.<id>.rejected_output`.
                                    Some(Rejection {
                                        reason,
                                        fatal,
                                        failure_kind,
                                        reason_only,
                                    }) => {
                                        evidence_refused =
                                            failure_kind.is_some().then(|| reason.clone());
                                        end.protected = protect_violation.is_some();
                                        end.check_rejected = true;
                                        last_close = close_now(&end);
                                        // The stall fingerprint rides every
                                        // non-fatal rejection, whether or not
                                        // `stall_after` is set (D5). A fatal
                                        // rejection carries neither field and
                                        // never stalls.
                                        let stall = if fatal {
                                            None
                                        } else {
                                            Some(super::stall_exit::rejection(
                                                &reason,
                                                run_dir,
                                                ctx.workdir,
                                                run_id,
                                                key,
                                                playbook.effective_stall_after(node),
                                            )?)
                                        };
                                        journal.append(EventPayload::AttemptFinished {
                                            item: None,
                                            output_truncated: capture.truncated.clone(),
                                            transcript_incomplete: capture.transcript_incomplete,
                                            node: node_id.into(),
                                            attempt,
                                            status: "failed".into(),
                                            duration_ms,
                                            session: report.session.clone(),
                                            summary: Some(report.summary.clone()),
                                            rejected_output: Some(rejected_output_text(
                                                run_dir,
                                                &report.output,
                                            )),
                                            partial_output: None,
                                            failure_kind,
                                            usage: report.usage.clone(),
                                            rejected_for: stall
                                                .as_ref()
                                                .map(|f| f.rejected_for.clone()),
                                            rejection_fingerprint: stall
                                                .as_ref()
                                                .map(|f| f.fingerprint.clone()),
                                            stalled: stall.as_ref().is_some_and(|f| f.stalled),
                                        })?;
                                        if let Some(output) = stall.and_then(|f| f.output) {
                                            return Ok(AttemptOutcome::Finished {
                                                status: NodeStatus::Failed,
                                                output,
                                                events,
                                            });
                                        }
                                        if fatal {
                                            return Ok(AttemptOutcome::Finished {
                                                status: NodeStatus::Failed,
                                                output: reason,
                                                events,
                                            });
                                        }
                                        // Keep the human-readable reason on the
                                        // terminal failure message while the raw
                                        // agent text lives in `rejected_output`. A
                                        // self-contained reason (the output
                                        // contract) takes the raw text along to
                                        // nobody: it names the value only as the
                                        // kind it got.
                                        last_msg = if reason_only {
                                            reason.clone()
                                        } else {
                                            format!("{reason}: {}", report.output)
                                        };
                                        last_timed_out = false;
                                    }
                                    None => {
                                        // A list item's own check decides it.
                                        let check = if item.is_some_and(|i| i.checked) {
                                            Default::default()
                                        } else {
                                            completion_check(
                                                decisions,
                                                journal,
                                                run_dir,
                                                node,
                                                attempt,
                                                &task_prompt,
                                                &report.output,
                                                try_i < retries,
                                                key.item,
                                            )?
                                        };
                                        let duration_ms = duration_ms
                                            .map(|d| d + check.elapsed.as_millis() as u64);
                                        // Completion enforce (issue #165 Part
                                        // 14.1): a rejection is an attempt
                                        // failure, like a success_check one.
                                        if let Some(reason) = check.reject {
                                            end.check_rejected = true;
                                            last_close = close_now(&end);
                                            let stall_fields = super::stall_exit::rejection(
                                                &reason,
                                                run_dir,
                                                ctx.workdir,
                                                run_id,
                                                key,
                                                playbook.effective_stall_after(node),
                                            )?;
                                            journal.append(EventPayload::AttemptFinished {
                                                item: None,
                                                output_truncated: capture.truncated.clone(),
                                                transcript_incomplete: capture
                                                    .transcript_incomplete,
                                                node: node_id.into(),
                                                attempt,
                                                status: "failed".into(),
                                                duration_ms,
                                                session: report.session.clone(),
                                                summary: Some(report.summary.clone()),
                                                rejected_output: Some(rejected_output_text(
                                                    run_dir,
                                                    &report.output,
                                                )),
                                                partial_output: None,
                                                failure_kind: None,
                                                usage: report.usage.clone(),
                                                rejected_for: Some(stall_fields.rejected_for),
                                                rejection_fingerprint: Some(
                                                    stall_fields.fingerprint,
                                                ),
                                                stalled: stall_fields.stalled,
                                            })?;
                                            last_msg = format!("{reason}: {}", report.output);
                                            last_timed_out = false;
                                            if let Some(stall_output) = stall_fields.output {
                                                return Ok(AttemptOutcome::Finished {
                                                    status: NodeStatus::Failed,
                                                    output: stall_output,
                                                    events,
                                                });
                                            }
                                            if !infra_retry {
                                                try_i += 1;
                                                retry_next = true;
                                                last_failure_kind = None;
                                            }
                                            continue;
                                        }
                                        journal.append(EventPayload::AttemptFinished {
                                            item: None,
                                            output_truncated: capture.truncated.clone(),
                                            transcript_incomplete: capture.transcript_incomplete,
                                            node: node_id.into(),
                                            attempt,
                                            status: report.status.as_str().into(),
                                            // Session id captured from this attempt
                                            // (spec 2026-07-20, Task 7); the drive
                                            // loop reads it back to resume the agent
                                            // on the answer round.
                                            duration_ms,
                                            session: report.session.clone(),
                                            // Display-only summary (issue #42 finding
                                            // 1): kept for humans, never node output.
                                            summary: Some(report.summary.clone()),
                                            rejected_output: None,
                                            partial_output: None,
                                            failure_kind: None,
                                            usage: report.usage.clone(),
                                            rejected_for: None,
                                            rejection_fingerprint: None,
                                            stalled: false,
                                        })?;
                                        return Ok(AttemptOutcome::Finished {
                                            status: NodeStatus::Succeeded,
                                            // Node output is the agent's reply body
                                            // (report block stripped), NOT the
                                            // one-line summary (issue #42 finding 1):
                                            // templating, output_match, and
                                            // run_report all read this.
                                            output: report.output,
                                            events,
                                        });
                                    }
                                }
                            } else {
                                end.agent_reported_failure = true;
                                last_close = close_now(&end);
                                journal.append(EventPayload::AttemptFinished {
                                    item: None,
                                    output_truncated: capture.truncated.clone(),
                                    transcript_incomplete: capture.transcript_incomplete,
                                    node: node_id.into(),
                                    attempt,
                                    status: report.status.as_str().into(),
                                    duration_ms,
                                    session: report.session.clone(),
                                    summary: Some(report.summary.clone()),
                                    rejected_output: None,
                                    partial_output: None,
                                    failure_kind: None,
                                    usage: report.usage.clone(),
                                    rejected_for: None,
                                    rejection_fingerprint: None,
                                    stalled: false,
                                })?;
                                last_msg = report.output;
                                last_timed_out = false;
                            }
                        }
                        Err(AgentFailure {
                            class,
                            message: msg,
                            usage: failed_usage,
                            ..
                        }) => {
                            let failed_usage = failed_usage.map(|u| *u);
                            // Cancellation mid-adapter-work: kill returned Transport,
                            // but this is not a failure - mark the node Cancelled.
                            if cancel.load(Ordering::Relaxed) {
                                return Ok(AttemptOutcome::Finished {
                                    status: NodeStatus::Cancelled,
                                    output: "cancelled".to_string(),
                                    events,
                                });
                            }
                            last_timed_out = class == ErrorClass::Timeout;
                            let attempt_status = if last_timed_out {
                                "timed_out"
                            } else {
                                "failed"
                            };
                            // A supervisor-issued interrupt is a CONTROL decision,
                            // not transport noise (spec 2026-08-05 section 2.2
                            // addendum): a verdict written before the kill does not
                            // override it, so `supervisor_interrupt_attempt` keeps
                            // its documented contract (the attempt is journaled
                            // failed and ordinary retry/fallback/patch proceeds).
                            // Distinct from the run-level `cancel` above, which
                            // returns `Cancelled` instead of failing the attempt.
                            let interrupted_by_supervisor = interrupt.load(Ordering::Relaxed);
                            // The spec-2.3 classification of THIS failure, set
                            // only where it applies: no verdict was written and no
                            // supervisor interrupt overruled the attempt. A
                            // written verdict already decided the attempt (a
                            // failure the agent reported about its own work is not
                            // infrastructure), and a supervisor kill is a control
                            // decision, so neither is classified and neither earns
                            // an infrastructure retry.
                            let mut failure_kind: Option<FailureKind> = None;
                            // What a quota failure does next (issue #200).
                            let mut quota: Option<QuotaDecision> = None;
                            // A resume that found no session never reached the
                            // model (issue #136 item 2).
                            let session_lost =
                                continued.is_some() && crate::failure_class::session_missing(&msg);
                            // The verdict decides the attempt even here (spec
                            // 2026-08-05 section 2.1): the process exit, the signal,
                            // or the deadline kill is transport-level noise once the
                            // agent has written its explicit completion signal.
                            match &verdict {
                                // Overruled by the supervisor. The verdict is not
                                // thrown away silently: it rides the anomaly wake
                                // (and `partial_output`) so the supervisor can see
                                // the work existed and accept it explicitly, for
                                // instance by re-running from the next node.
                                Some(sfr) if interrupted_by_supervisor => {
                                    let recorded =
                                        sfr.outputs.clone().unwrap_or_else(|| msg.clone());
                                    journal.raise_wake(
                                        run_dir,
                                        crate::event::WakeTrigger::Anomaly,
                                        node_id,
                                        format!(
                                            "agent_task node `{node_id}` attempt {cur_attempt} recorded a `{}` verdict in its status file, but a supervisor interrupt overrules it and the attempt stays {attempt_status}: {recorded}",
                                            sfr.status.as_str()
                                        ),
                                    )?;
                                    journal.append(EventPayload::AttemptFinished {
                                        item: None,
                                        output_truncated: capture.truncated.clone(),
                                        transcript_incomplete: capture.transcript_incomplete,
                                        node: node_id.into(),
                                        attempt,
                                        status: attempt_status.into(),
                                        duration_ms,
                                        session: None,
                                        summary: None,
                                        rejected_output: None,
                                        partial_output: Some(recorded),
                                        // A supervisor interrupt is a control
                                        // decision, not an infrastructure
                                        // failure: nothing is classified.
                                        failure_kind: None,
                                        usage: failed_usage.clone(),
                                        rejected_for: None,
                                        rejection_fingerprint: None,
                                        stalled: false,
                                    })?;
                                    last_msg = msg;
                                }
                                // SUCCESS was recorded before the process died
                                // (issue #74 finding 1: a tail crash used to discard
                                // the finished deliverable). The attempt succeeds
                                // with the outputs the agent wrote, and the abnormal
                                // exit is journaled as an anomaly so it stays
                                // visible. Without a written outputs object the
                                // adapter's failure detail is kept as the output: it
                                // carries the agent's own stderr/stdout tail, which
                                // beats handing downstream nodes nothing.
                                Some(sfr) if sfr.status == NodeStatus::Succeeded => {
                                    journal.raise_wake(
                                        run_dir,
                                        crate::event::WakeTrigger::Anomaly,
                                        node_id,
                                        format!(
                                            "agent_task node `{node_id}` attempt {cur_attempt} recorded a success verdict in its status file, then its process ended abnormally: {msg}"
                                        ),
                                    )?;
                                    let output = sfr.outputs.clone().unwrap_or_else(|| msg.clone());
                                    // The recovered verdict does not bypass the
                                    // gate: a success_check still runs on it,
                                    // exactly as on the Ok branch, and a rejection
                                    // consumes a retry with the discarded text
                                    // preserved (S3 behavior).
                                    let contract = output_contract_of(node, item);
                                    match success_check_rejection(
                                        protect_violation.as_deref(),
                                        contract,
                                        evidence_session.as_deref().zip(node.evidence.as_ref()),
                                        node.success_check.as_ref(),
                                        run_dir,
                                        &attempt_workdir,
                                        place.sandbox.as_deref(),
                                        &output,
                                        &key,
                                        (journal, attempt),
                                    )? {
                                        None => {
                                            let check = if item.is_some_and(|i| i.checked) {
                                                Default::default()
                                            } else {
                                                completion_check(
                                                    decisions,
                                                    journal,
                                                    run_dir,
                                                    node,
                                                    attempt,
                                                    &task_prompt,
                                                    &output,
                                                    try_i < retries,
                                                    key.item,
                                                )?
                                            };
                                            let duration_ms = duration_ms
                                                .map(|d| d + check.elapsed.as_millis() as u64);
                                            if let Some(reason) = check.reject {
                                                end.check_rejected = true;
                                                last_close = close_now(&end);
                                                // Completion enforce (issue #165
                                                // Part 14.1), as on the Ok branch.
                                                let stall_fields = super::stall_exit::rejection(
                                                    &reason,
                                                    run_dir,
                                                    ctx.workdir,
                                                    run_id,
                                                    key,
                                                    playbook.effective_stall_after(node),
                                                )?;
                                                journal.append(EventPayload::AttemptFinished {
                                                    item: None,
                                                    output_truncated: capture.truncated.clone(),
                                                    transcript_incomplete: capture
                                                        .transcript_incomplete,
                                                    node: node_id.into(),
                                                    attempt,
                                                    status: "failed".into(),
                                                    duration_ms,
                                                    session: None,
                                                    summary: None,
                                                    rejected_output: Some(rejected_output_text(
                                                        run_dir, &output,
                                                    )),
                                                    partial_output: None,
                                                    failure_kind: None,
                                                    usage: failed_usage.clone(),
                                                    rejected_for: Some(stall_fields.rejected_for),
                                                    rejection_fingerprint: Some(
                                                        stall_fields.fingerprint,
                                                    ),
                                                    stalled: stall_fields.stalled,
                                                })?;
                                                last_msg = format!("{reason}: {output}");
                                                last_timed_out = false;
                                                if let Some(stall_output) = stall_fields.output {
                                                    return Ok(AttemptOutcome::Finished {
                                                        status: NodeStatus::Failed,
                                                        output: stall_output,
                                                        events,
                                                    });
                                                }
                                            } else {
                                                journal.append(EventPayload::AttemptFinished {
                                                    item: None,
                                                    output_truncated: capture.truncated.clone(),
                                                    transcript_incomplete: capture
                                                        .transcript_incomplete,
                                                    node: node_id.into(),
                                                    attempt,
                                                    status: NodeStatus::Succeeded.as_str().into(),
                                                    duration_ms,
                                                    // A fork's own checked session, so a later
                                                    // node can continue it (none otherwise, as
                                                    // before).
                                                    session: fork_session.clone(),
                                                    summary: None,
                                                    rejected_output: None,
                                                    partial_output: None,
                                                    failure_kind: None,
                                                    usage: failed_usage.clone(),
                                                    rejected_for: None,
                                                    rejection_fingerprint: None,
                                                    stalled: false,
                                                })?;
                                                return Ok(AttemptOutcome::Finished {
                                                    status: NodeStatus::Succeeded,
                                                    output,
                                                    events,
                                                });
                                            }
                                        }
                                        Some(Rejection {
                                            reason,
                                            fatal,
                                            failure_kind,
                                            reason_only,
                                        }) => {
                                            evidence_refused =
                                                failure_kind.is_some().then(|| reason.clone());
                                            end.protected = protect_violation.is_some();
                                            end.check_rejected = true;
                                            last_close = close_now(&end);
                                            let stall = if fatal {
                                                None
                                            } else {
                                                Some(super::stall_exit::rejection(
                                                    &reason,
                                                    run_dir,
                                                    ctx.workdir,
                                                    run_id,
                                                    key,
                                                    playbook.effective_stall_after(node),
                                                )?)
                                            };
                                            journal.append(EventPayload::AttemptFinished {
                                                item: None,
                                                output_truncated: capture.truncated.clone(),
                                                transcript_incomplete: capture
                                                    .transcript_incomplete,
                                                node: node_id.into(),
                                                attempt,
                                                status: "failed".into(),
                                                duration_ms,
                                                session: None,
                                                summary: None,
                                                rejected_output: Some(rejected_output_text(
                                                    run_dir, &output,
                                                )),
                                                partial_output: None,
                                                failure_kind,
                                                usage: failed_usage.clone(),
                                                rejected_for: stall
                                                    .as_ref()
                                                    .map(|f| f.rejected_for.clone()),
                                                rejection_fingerprint: stall
                                                    .as_ref()
                                                    .map(|f| f.fingerprint.clone()),
                                                stalled: stall.as_ref().is_some_and(|f| f.stalled),
                                            })?;
                                            if let Some(output) = stall.and_then(|f| f.output) {
                                                return Ok(AttemptOutcome::Finished {
                                                    status: NodeStatus::Failed,
                                                    output,
                                                    events,
                                                });
                                            }
                                            if fatal {
                                                return Ok(AttemptOutcome::Finished {
                                                    status: NodeStatus::Failed,
                                                    output: reason,
                                                    events,
                                                });
                                            }
                                            last_msg = if reason_only {
                                                reason.clone()
                                            } else {
                                                format!("{reason}: {output}")
                                            };
                                            last_timed_out = false;
                                        }
                                    }
                                }
                                // FAILURE was recorded: the attempt stays failed (a
                                // timeout stays timed out), but the agent's own
                                // outputs become the attempt output instead of the
                                // raw CLI error text.
                                Some(sfr) => {
                                    end.agent_reported_failure = true;
                                    last_close = close_now(&end);
                                    journal.append(EventPayload::AttemptFinished {
                                        item: None,
                                        output_truncated: capture.truncated.clone(),
                                        transcript_incomplete: capture.transcript_incomplete,
                                        node: node_id.into(),
                                        attempt,
                                        status: attempt_status.into(),
                                        duration_ms,
                                        session: None,
                                        summary: None,
                                        rejected_output: None,
                                        partial_output: None,
                                        failure_kind: None,
                                        usage: failed_usage.clone(),
                                        rejected_for: None,
                                        rejection_fingerprint: None,
                                        stalled: false,
                                    })?;
                                    last_msg = sfr.outputs.clone().unwrap_or_else(|| msg.clone());
                                }
                                // No verdict: today's failure semantics, except that
                                // a require_verdict node labels the exit an
                                // interruption (spec section 2.2) and preserves what
                                // the process produced. Either label consumes the
                                // same retry; the label plus `partial_output` say
                                // which of the two it was.
                                None => {
                                    // This is the one shape a curated classifier
                                    // can say something useful about: the process
                                    // died and left only the adapter's detail
                                    // string behind (spec section 2.3).
                                    if !interrupted_by_supervisor {
                                        failure_kind = Some(effective_failure_kind(
                                            &msg,
                                            class,
                                            require_verdict,
                                        ));
                                    }
                                    // A host task is no provider call (issue
                                    // #200): its rate-limit wording keeps the
                                    // transient handling it always had.
                                    if step.host && failure_kind == Some(FailureKind::Quota) {
                                        failure_kind = Some(FailureKind::Transient);
                                    }
                                    end.failure_kind = failure_kind;
                                    last_close = close_now(&end);
                                    if failure_kind == Some(FailureKind::Quota) && !session_lost {
                                        let fallback_left = (idx + 1..step_count).any(|j| {
                                            let s = &steps[j];
                                            !s.fallback_host
                                                && (s.agent != step.agent || s.model != step.model)
                                                && !blocked_agents.contains(
                                                    &crate::failure_class::billing_account(
                                                        &s.agent, &s.model,
                                                    ),
                                                )
                                        });
                                        quota = Some(decide_quota(
                                            run_dir,
                                            node_id,
                                            &msg,
                                            fallback_left,
                                            backoff.get(infra_used).copied(),
                                        )?);
                                    }
                                    if matches!(quota, Some(QuotaDecision::Pause { .. })) {
                                        // The attempt a quota pause ends is
                                        // interrupted, not failed: it spends
                                        // no retry, and the resume runs the
                                        // node again.
                                        journal_interrupted_attempt(
                                            journal,
                                            InterruptedAttempt {
                                                node_id,
                                                attempt,
                                                duration_ms,
                                                session: None,
                                                partial: &msg,
                                                failure_kind,
                                                capture: capture.clone(),
                                            },
                                        )?;
                                    } else if require_verdict {
                                        journal_interrupted_attempt(
                                            journal,
                                            InterruptedAttempt {
                                                node_id,
                                                attempt,
                                                duration_ms,
                                                session: None,
                                                partial: &msg,
                                                failure_kind,
                                                capture: capture.clone(),
                                            },
                                        )?;
                                        was_interrupted = true;
                                    } else {
                                        journal.append(EventPayload::AttemptFinished {
                                            item: None,
                                            output_truncated: capture.truncated.clone(),
                                            transcript_incomplete: capture.transcript_incomplete,
                                            node: node_id.into(),
                                            attempt,
                                            status: attempt_status.into(),
                                            duration_ms,
                                            session: None,
                                            summary: None,
                                            rejected_output: None,
                                            partial_output: None,
                                            failure_kind: failure_kind
                                                .map(|k| k.as_str().to_string()),
                                            usage: failed_usage.clone(),
                                            rejected_for: None,
                                            rejection_fingerprint: None,
                                            stalled: false,
                                        })?;
                                    }
                                    last_msg = msg;
                                }
                            }
                            // Bounded infrastructure retry (spec 2026-08-05
                            // section 2.3): a transient failure is the
                            // infrastructure's fault, so the SAME executor is
                            // attempted again out of its own budget - the node's
                            // `max_retries` belongs to the agent's own mistakes -
                            // after a backoff. This also resolves the section 2.2
                            // addendum ruling: a `require_verdict` attempt lost to
                            // a deadline kill or a transport error is classified
                            // transient by `effective_failure_kind`, so it now
                            // retries the chosen executor instead of breaking
                            // straight to fallback, while keeping its
                            // `interrupted` label and its partial output.
                            // A resume that found no session never reached the
                            // model: drop the session and start fresh, once per
                            // step, without spending a retry (issue #136 item 2).
                            if host_fallback && unstartable {
                                // A CLI that cannot start does not start on a
                                // retry either: go to the next chain step, and
                                // after the last one to the host fallback.
                                break;
                            } else if session_lost && !lost_session_retried {
                                sessions.remove(&binding);
                                lost_session_retried = true;
                                infra_retry = true;
                            } else if let Some(QuotaDecision::Pause { until }) = quota {
                                return Ok(AttemptOutcome::EnginePaused {
                                    pause: crate::pause::quota::quota_pause(
                                        &step.agent,
                                        &step.model,
                                        until,
                                    ),
                                    events,
                                });
                            } else if let Some(QuotaDecision::Exhausted { pauses }) = quota {
                                return Ok(AttemptOutcome::Finished {
                                    status: NodeStatus::Failed,
                                    output: crate::pause::quota::exhausted_output(
                                        &step.agent,
                                        &step.model,
                                        pauses,
                                        &last_msg,
                                    ),
                                    events,
                                });
                            } else if quota == Some(QuotaDecision::Fallback) {
                                break;
                            } else if (failure_kind == Some(FailureKind::Transient)
                                || quota == Some(QuotaDecision::InfraRetry))
                                && infra_used < backoff.len()
                            {
                                let wait = backoff[infra_used];
                                infra_used += 1;
                                let what = if quota.is_some() {
                                    "a provider quota error"
                                } else {
                                    "a transient infrastructure error"
                                };
                                // Cheapest observable form: a supervisor-action
                                // marker in the attempt timeline, right between
                                // the failed attempt and its infrastructure retry.
                                // No new event type, so old readers are unaffected.
                                journal.append(EventPayload::SupervisorAction {
                                    action: INFRA_RETRY_ACTION.to_string(),
                                    node: Some(node_id.to_string()),
                                    detail: format!(
                                        "agent_task node `{node_id}` attempt {cur_attempt} failed with {what}; waiting {} ms before infrastructure retry {infra_used} of {} on the same executor `{}`",
                                        wait.as_millis(),
                                        backoff.len(),
                                        step.agent,
                                    ),
                                })?;
                                // Tick-polled, so an abort posted during a 30 s
                                // backoff lands within a tick. A cancelled wait
                                // returns here and the loop's own cancellation
                                // check (top of the next iteration) owns the
                                // decision, exactly as it does for a cancel that
                                // arrives between attempts.
                                if !crate::scenario::session::skips(
                                    run_dir,
                                    crate::scenario::BoundaryKind::InfraBackoff,
                                ) {
                                    crate::failure_class::wait_backoff(wait, cancel);
                                }
                                infra_retry = true;
                            } else if failure_kind.is_some_and(FailureKind::is_non_transient) {
                                // Non-transient (auth, budget): no further attempt
                                // on this step can succeed, so the remaining node
                                // retries are skipped, and the chain loop above
                                // will skip every later step on this same agent.
                                blocked_agents.insert(crate::failure_class::billing_account(
                                    &step.agent,
                                    &step.model,
                                ));
                                break;
                            } else if class == ErrorClass::Timeout
                                && require_verdict
                                && !timeout_continued
                                && !interrupted_by_supervisor
                                && verdict.is_none()
                                && base_spec.as_ref().is_some_and(|(_, program)| {
                                    crate::invocation::resume_argv(&step.agent).is_some()
                                        && resolve_session(&mut sessions, &binding, program)
                                            .is_some()
                                })
                            {
                                // A deadline kill is not an infrastructure fault
                                // and is never re-run from scratch (issue #136
                                // item 3). When the killed session can be
                                // resumed, it gets ONE continuation with a short
                                // "continue where you stopped" prompt; otherwise
                                // the step is abandoned like any timeout.
                                timeout_continued = true;
                                timeout_continuation = true;
                                infra_retry = true;
                                journal.append(EventPayload::SupervisorAction {
                                    action: crate::failure_class::TIMEOUT_CONTINUATION_ACTION
                                        .to_string(),
                                    node: Some(node_id.to_string()),
                                    detail: format!(
                                        "agent_task node `{node_id}` attempt {cur_attempt} hit its deadline without a verdict; continuing the same `{}` session once instead of re-running it",
                                        step.agent,
                                    ),
                                })?;
                            } else if class == ErrorClass::Transport
                                || (class == ErrorClass::Timeout && !scripted)
                            {
                                // A transport error and a timeout break the retry loop for this
                                // executor and go to fallback. Unchanged by the verdict
                                // handling above: a step that cannot be re-run usefully is
                                // still abandoned in favor of the next executor. A scripted
                                // timeout is the exception: the scripted agent has no
                                // session to continue, so the node's own retry budget is
                                // what replays the captured run's later attempts of the
                                // visit; the answer book holds exactly what the run made.
                                break;
                            }
                            // Retry advice and the routing cascade (issue #165
                            // Parts 9, 14.2 and 14.5): only for an agent failure
                            // that is about to spend a same-executor retry.
                            last_failure_kind = failure_kind.map(|k| k.as_str().to_string());
                            if !infra_retry && failure_kind == Some(FailureKind::Agent) {
                                let previous = last_agent_failure.replace(last_msg.clone());
                                if idx < cascade {
                                    // A routed lower tier failed: go up a tier.
                                    break;
                                }
                                if try_i < retries
                                    && let Some(runner) = decisions
                                {
                                    use crate::decision::retry_advice::{self, Advice};
                                    let advice = retry_advice::advise(
                                        runner,
                                        journal,
                                        retry_advice::Failure {
                                            node: node_id,
                                            attempt,
                                            title: node.title.as_deref(),
                                            prompt: &task_prompt,
                                            prompt_class:
                                                crate::decision::FieldClass::of_node_prompt(node),
                                            failure: &last_msg,
                                            previous_failure: previous.as_deref(),
                                            retries_left: retries - try_i,
                                            fallbacks_left: step_count.saturating_sub(idx + 1)
                                                as u32,
                                            opted_in: playbook.defaults.retry_advice
                                                == Some(apb_core::schema::DecisionOptIn::Enforce),
                                        },
                                    );
                                    match advice {
                                        Advice::Retry => {}
                                        Advice::SwitchExecutor(detail) => {
                                            journal.append(EventPayload::SupervisorAction {
                                                action: retry_advice::RETRY_ADVICE_ACTION.into(),
                                                node: Some(node_id.to_string()),
                                                detail,
                                            })?;
                                            break;
                                        }
                                        Advice::Stop(detail) => {
                                            journal.append(EventPayload::SupervisorAction {
                                                action: retry_advice::RETRY_ADVICE_ACTION.into(),
                                                node: Some(node_id.to_string()),
                                                detail,
                                            })?;
                                            return Ok(AttemptOutcome::Finished {
                                                status: NodeStatus::Failed,
                                                output: last_msg,
                                                events,
                                            });
                                        }
                                    }
                                }
                            }
                        }
                    }
                    // An infrastructure retry re-attempts the same executor
                    // without spending a node retry, so the node's budget only
                    // advances here.
                    if !infra_retry {
                        try_i += 1;
                        retry_next = true;
                    }
                }
            }
            let final_status = if last_timed_out {
                NodeStatus::TimedOut
            } else {
                NodeStatus::Failed
            };
            Ok(AttemptOutcome::Finished {
                status: final_status,
                output: last_msg,
                events,
            })
        }
        NodeKind::Script {
            script,
            runner,
            timeout_seconds,
            ..
        } => {
            let timeout = timeout_seconds.map(Duration::from_secs);
            // An item of a skip visit runs in the directory and under the
            // runtime its visit resolved once, the values its stamp names.
            let visit = item.and_then(|i| i.exec.as_ref());
            let resolved = match visit {
                Some(visit) => Ok(visit.dir.clone()),
                None => super::node_workdir::resolve(playbook, node_id, workdir, |t| {
                    render_node_prompt(
                        playbook,
                        run_dir,
                        run_id,
                        state,
                        cfg,
                        t,
                        &playbook.context_budget(node_id),
                    )
                })?,
            };
            let workdir = match resolved {
                Ok(dir) => dir,
                Err(msg) => {
                    return Ok(AttemptOutcome::Finished {
                        status: NodeStatus::Failed,
                        output: msg,
                        events,
                    });
                }
            };
            let workdir = workdir.as_path();
            // Pass through cancel: in a parallel batch (join:any) the winning
            // branch sets the flag, and a running script is torn down together with
            // its process group - without leaking side effects after a sibling wins.
            let mut env = crate::script::run_env(run_dir, Some(node_id));
            if let Some(i) = item {
                match i.script_env() {
                    Ok(item_env) => env.extend(item_env),
                    Err(msg) => {
                        return Ok(AttemptOutcome::Finished {
                            status: NodeStatus::Failed,
                            output: msg,
                            events,
                        });
                    }
                }
            }
            let overlay = cfg.spawn_env();
            env.extend(overlay.iter().map(|(k, v)| (k.as_str(), v.clone())));
            // An item of a skip visit gets the `PATH` its visit captured.
            if let Some(path) = visit.and_then(|v| v.path_env.clone()) {
                env.push(("PATH", path));
            }
            // A script has no sandbox: a read-only script is always the
            // detected tier, checked around its one run.
            // A scenario run's script is its scripted result: nothing runs.
            let script_key = crate::scenario::BoundaryKey {
                item: key.item.map(str::to_string),
                ..crate::scenario::session::node_key(node_id)
            };
            match crate::scenario::session::at_run(
                run_dir,
                crate::scenario::BoundaryKind::Script,
                &script_key,
            ) {
                crate::scenario::Resolution::Answer(crate::scenario::Answer::Script(a)) => {
                    let status = match a.exit {
                        0 => NodeStatus::Succeeded,
                        _ => NodeStatus::Failed,
                    };
                    if let Some(reason) = script_contract(node, item, status, &a.stdout) {
                        return Ok(AttemptOutcome::Finished {
                            status: NodeStatus::Failed,
                            output: reason,
                            events,
                        });
                    }
                    return Ok(AttemptOutcome::Finished {
                        status,
                        output: a.stdout,
                        events,
                    });
                }
                crate::scenario::Resolution::Missing => {
                    crate::scenario::session::on_missing(
                        run_dir,
                        crate::scenario::BoundaryKind::Script,
                        &script_key,
                    )?;
                    return Ok(AttemptOutcome::Finished {
                        status: NodeStatus::Failed,
                        output: format!("scenario has no answer for script `{node_id}`"),
                        events,
                    });
                }
                _ => {}
            }
            // The script's interval opens here (a script is always the
            // detected tier), so its check can name the batch members whose
            // attempts overlapped its run.
            let mut read_only_interval = batch_peers
                .as_ref()
                .filter(|_| node.read_only)
                .map(|p| p.open(node_id));
            let read_only_peers = read_only_interval
                .as_ref()
                .map(read_only::OpenInterval::peers);
            // A scoped script takes its own before state (spec
            // node-contracts D3), never journaled as a read-only check. A
            // scenario run checks nothing (as for read-only).
            let script_scope = if crate::scenario::session::is_scenario(run_dir) {
                None
            } else {
                match super::write_scope::resolve(playbook, node_id, |t| {
                    render_scope_template(playbook, run_dir, run_id, state, cfg, t)
                })? {
                    Ok(scope) => scope,
                    Err(msg) => {
                        return Ok(AttemptOutcome::Finished {
                            status: NodeStatus::Failed,
                            output: msg,
                            events,
                        });
                    }
                }
            };
            let scope_before = script_scope
                .as_ref()
                .map(|_| read_only::Before::take(node_id, 1, workdir, None));
            let read_only_before = node
                .read_only
                .then(|| read_only::Before::take(node_id, 1, workdir, read_only_peers.clone()));
            if let Some(before) = &read_only_before {
                read_only::journal_check(journal, node_id, 1, Some(&before.record()))?;
            }
            let r = match visit.and_then(|v| v.runtimes.get(runner)) {
                Some(runtime) => crate::script::run_script_with_runtime(
                    runtime,
                    run_dir,
                    workdir,
                    script,
                    timeout,
                    Some(cancel),
                    &env,
                    &[],
                )?,
                None => crate::script::run_script_with_env(
                    run_dir,
                    workdir,
                    script,
                    runner,
                    timeout,
                    Some(cancel),
                    &env,
                )?,
            };
            let write_violation = match (&scope_before, &script_scope) {
                (Some(before), Some(scope)) => {
                    super::write_scope::finish(before, scope, 1, run_dir, ctx.workdir)?
                }
                _ => None,
            };
            let read_only_violation = match read_only_before {
                Some(before) => before.finish(run_dir, ctx.workdir, journal)?,
                None => None,
            };
            // The interval closes after the after state was taken.
            if let Some(interval) = &mut read_only_interval {
                interval.close();
            }
            if let Some(reason) = read_only_violation.or(write_violation) {
                return Ok(AttemptOutcome::Finished {
                    status: NodeStatus::Failed,
                    output: reason,
                    events,
                });
            }
            // A killed script's captured stdout is whatever it happened to
            // print before the signal landed (often nothing at all), not the
            // stable "cancelled" text the agent_task cancel paths already
            // return. Task 9's unified cancelled shape needs both paths to
            // render the same `{{nodes.<id>.output}}`.
            // A script that failed or timed out says why on stderr as often
            // as on stdout: its output keeps both, so the reason a run stops
            // with and the repair object name the script's own words.
            let output = match r.status {
                NodeStatus::Cancelled => "cancelled".to_string(),
                NodeStatus::Failed | NodeStatus::TimedOut => with_stderr(r.stdout, &r.stderr),
                _ => r.stdout,
            };
            if let Some(reason) = script_contract(node, item, r.status, &output) {
                return Ok(AttemptOutcome::Finished {
                    status: NodeStatus::Failed,
                    output: reason,
                    events,
                });
            }
            Ok(AttemptOutcome::Finished {
                status: r.status,
                output,
                events,
            })
        }
        NodeKind::Finish { .. } => Ok(AttemptOutcome::Finished {
            status: NodeStatus::Succeeded,
            output: String::new(),
            events,
        }),
        // Gates, waits and sub-playbooks are handled inside drive itself
        // (`NodeKind::drive_handled`); they never reach here.
        kind @ (NodeKind::HumanReview { .. }
        | NodeKind::Wait { .. }
        | NodeKind::Playbook { .. }
        | NodeKind::Publish { .. }) => Err(drive_handled_refusal(node_id, kind)),
    }
}

/// A failed script's output: its stdout, then what it printed to stderr.
fn with_stderr(stdout: String, stderr: &str) -> String {
    if stderr.trim().is_empty() {
        return stdout;
    }
    if stdout.trim().is_empty() {
        return stderr.to_string();
    }
    let sep = if stdout.ends_with('\n') { "" } else { "\n" };
    format!("{stdout}{sep}{stderr}")
}

/// The declared typed-field contract an output is checked against (spec
/// node-contracts D1): a list item's `item_outputs`, else the node's
/// `outputs.fields`.
fn output_contract_of<'a>(
    node: &'a apb_core::schema::Node,
    item: Option<&'a super::outcome::ItemExec>,
) -> &'a [apb_core::schema::FieldDecl] {
    match item {
        Some(i) => i.outputs.as_slice(),
        None => node
            .outputs
            .as_ref()
            .map_or(&[][..], |o| o.fields.as_slice()),
    }
}

/// The output contract of a `script` step (spec node-contracts D1): its
/// stdout against [`output_contract_of`] when the script succeeded.
/// `None` for every other status and when nothing is typed.
fn script_contract(
    node: &apb_core::schema::Node,
    item: Option<&super::outcome::ItemExec>,
    status: NodeStatus,
    stdout: &str,
) -> Option<String> {
    if status != NodeStatus::Succeeded {
        return None;
    }
    let fields = output_contract_of(node, item);
    let mismatches = apb_core::output_contract::check(fields, stdout);
    apb_core::output_contract::reason(fields, &mismatches)
}

/// The reason a chain transition journals: `routing` when a tier-routing
/// cascade moved the walk up, else how the closing attempt ended; `failed`
/// when the drive established nothing more.
fn transition_reason(routing: bool, close: Option<&crate::host_task::FallbackOf>) -> CloseReason {
    if routing {
        CloseReason::Routing
    } else {
        close.map_or(CloseReason::Failed, |c| c.reason.clone())
    }
}

/// The defensive refusal of a kind the drive loop executes itself.
fn drive_handled_refusal(node_id: &str, kind: &NodeKind) -> EngineError {
    EngineError::Invalid(format!(
        "node `{node_id}` ({}) must be handled by drive",
        kind.type_str()
    ))
}

/// Composes the run answer for a finish-with-prompt (spec B). A reduced
/// `agent_task`: the profile chain + SOUL come from the run manifest (identical
/// resolution/trust to an agent_task), the prompt renders with the full
/// standard context, but no skills are delivered and there is no success_check
/// and no isolation. Timeout/retries fall back to `defaults`. Returns
/// (status, answer, events). Like `execute_node`, the two attempt-lifecycle
/// events are journaled directly (`attempt_started` with pid at spawn,
/// `attempt_finished` with `duration_ms` at return) so a crash during the
/// terminal answer composition leaves an open attempt on disk; every other
/// event is returned for drive to write in its return batch.
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_finish_answer(
    playbook: &Playbook,
    run_dir: &Path,
    workdir: &Path,
    node_id: &str,
    run_id: &str,
    state: &RunState,
    cfg: &RunConfig,
    prompt: &str,
    cancel: &AtomicBool,
    env_scrub: &[String],
    journal: &Journal,
) -> Result<(NodeStatus, String, Vec<EventPayload>), EngineError> {
    // The terminal answer is composed from the FULL log fold, never the lossy
    // compacted render view (issue #42 finding 5): the closing answer must see
    // every completed node's raw output, which always survives verbatim in the
    // append-only log even after the compaction that repeated resume +
    // patch-migration cycles trigger. See `build_terminal_context`.
    let events = read_all(run_dir)?;
    // Issue #70 item 1: the terminal composer must see the run instruction ONLY
    // as quoted reference context (attached below by `assemble_finish_answer_prompt`),
    // never as a `## run instruction` directive header. So the auto context here
    // carries the completed nodes' recorded output but NOT the instruction header.
    let budget = playbook.context_budget(node_id);
    let context = build_terminal_context(run_dir, &events, None, &budget);
    let hooks = crate::hooks::read_hooks(run_dir)?.paths(run_id);
    let text = render(
        prompt,
        &cfg.params,
        cfg.instruction.as_deref(),
        &state.outputs,
        &state.reviews,
        &state.rejected_outputs,
        &hooks,
        &context,
        &crate::loop_seen::seen_texts(playbook, state),
        &crate::previous_success::template_values(state),
        &crate::context::OutputClip {
            run_dir,
            max_bytes: budget.output_max_bytes,
            retro: Some(crate::run_retro::text::prompt_text),
        },
    );
    // Finish-with-prompt scopes its composer prompt (issue #70 item 1): the run
    // instruction rides along ONLY as quoted reference context and the composer is
    // told its sole deliverable is a human-readable closing message. Unlike an
    // ordinary agent_task it gets no precedence frame (which would make it read
    // the instruction as an overriding order) and, paired with `report_contract:
    // false` on its task below, no status-verdict protocol. Supervisor notes are
    // still delivered as steering.
    // Spec 2026-08-05 section 2.7 (issue #74 finding 6): the context above
    // reaches the composer ONLY through a `{{run.context}}` substitution, so a
    // finish prompt that places no context reference of its own used to be handed
    // zero upstream output while the deliverable statement still told it to
    // summarize "the recorded run context above". Such a template gets the
    // terminal context appended; one that reads the context itself (through
    // `{{run.context}}` or an explicit `{{nodes.*}}` field) keeps the byte-identical
    // assembly it has today, since its author already chose what the composer sees.
    let auto_context =
        (!crate::context::reads_recorded_context(prompt)).then_some(context.as_str());
    // A finish prompt reading `{{nodes.X.output}}` is subject to the same
    // missing-input hole as any node template, and it does not pass through
    // `execute_node` where that check lives (Task 4 handover note 5).
    journal_missing_inputs(journal, run_dir, node_id, prompt, state)?;
    let for_people = playbook
        .node(node_id)
        .is_some_and(|n| n.kind.writes_for_people());
    let text = crate::context::assemble_finish_answer_prompt(
        &text,
        cfg.instruction.as_deref(),
        &events,
        auto_context,
        for_people,
    );
    // The finish prompt ends with the section too, when the finish
    // renders untrusted text.
    let text = match untrusted_prompt_section(playbook, node_id) {
        Some(section) => format!("{text}{section}"),
        None => text,
    };
    let retries = playbook.defaults.max_retries.unwrap_or(0);
    let timeout = playbook.defaults.timeout_seconds.map(Duration::from_secs);
    let grant_autonomy = apb_core::effects::effective(playbook)
        .iter()
        .any(|e| !matches!(e, apb_core::schema::Effect::FsRead));

    let manifest = crate::manifest::read(run_dir)?.ok_or_else(|| {
        EngineError::Invalid(format!("finish node `{node_id}` has no execution manifest"))
    })?;
    // The EFFECTIVE binding: honor a mid-run rebind (issue #45 finding 5).
    let entry = effective_for_node(run_dir, &manifest, node_id)?.ok_or_else(|| {
        EngineError::Invalid(format!("no manifest entry for finish node `{node_id}`"))
    })?;
    if entry.chain.is_empty() {
        return Err(EngineError::Invalid(format!(
            "finish node `{node_id}` has an empty executor chain"
        )));
    }
    let host_mode = manifest.is_host_mode()?;

    // The drive's run-level cancel flag (Task 8), the same one the inline
    // agent_task path gets: a stop posted while this finish-answer agent is
    // composing the run answer kills its process tree instead of waiting it
    // out. Before Task 8 this was a fresh, permanently-false local token.
    // Connector env isolation (spec 4.3): the finish-answer agent is a spawned
    // agent too, so its inherited connector tokens are scrubbed and it gets the
    // run-context env.
    let spawn_env =
        crate::adapter::SpawnEnv::for_node(env_scrub.to_vec(), run_dir, node_id, cfg.spawn_env());
    let mut events: Vec<EventPayload> = Vec::new();
    let mut attempt: u32 = 0;
    let mut last_msg = String::new();
    let mut last_timed_out = false;
    // Fallback sameness guard (same semantics as `execute_node` above): compare
    // each candidate step against the (agent, model) pair actually attempted
    // last, not against the positionally-previous step.
    let mut last_tried: Option<(String, String)> = None;
    let sources = super::host::chain_sources(&entry);
    let mut walked: u32 = 0;
    let mut last_close: Option<crate::host_task::FallbackOf> = None;
    // The attempt id and the chain step of the attempt that closed a step,
    // for the next step's `exec.entered`.
    let mut last_close_seq: u64 = 0;
    let mut last_step: u32 = 0;
    let mut last_hint: Option<String> = None;
    // The binding snapshot every composer attempt names, as the agent path
    // writes it.
    let binding_digest = crate::execution_identity::store_binding(run_dir, &entry)?;
    // A scenario run's composer is the scripted agent: nothing is spawned
    // and the attempt takes the scenario's answer, as an agent node's does.
    let scripted = crate::scenario::session::is_scenario(run_dir);
    let executed_by = if scripted {
        crate::scenario::session::SCENARIO_AGENT
    } else if host_mode {
        crate::execution_identity::EXECUTED_BY_HOST
    } else {
        crate::execution_identity::EXECUTED_BY_CLI
    };
    // `cancel` is the composer's own kill flag: an abort and a `--now`
    // pause both latch it, the pause's mark tells them apart.
    let stop = super::stop_context::StopContext {
        cancel,
        kill: Some(cancel),
        interrupt: None,
    };
    for (idx, (ri, source)) in entry.chain.iter().zip(sources).enumerate() {
        // A pause or an abort that landed after the last attempt closed on
        // its own ends the walk too: no transition, no next step (the agent
        // path's check, design 2.3 item 2).
        if walked > 0 && stop.ends_chain() {
            return Ok((NodeStatus::Cancelled, "cancelled".to_string(), events));
        }
        // A host step's hint: the model a fallback or a tier declares; the
        // profile's own executor gives none.
        let hint = (!matches!(source, crate::host_task::HintSource::Primary { .. }))
            .then(|| ri.model.clone());
        // In host mode every step is the host; only its hint changes.
        let step_agent = if host_mode {
            super::host::HOST_AGENT.to_string()
        } else {
            ri.agent_id.clone()
        };
        if idx > 0 {
            let same_binding = last_tried
                .as_ref()
                .is_some_and(|(agent, model)| *agent == ri.agent_id && *model == ri.model);
            if same_binding {
                continue;
            }
            // Models, as in the agent_task chain above; a host step's are
            // the hints, never a model that ran.
            let models = if host_mode {
                (last_hint.clone(), hint.clone())
            } else {
                (
                    Some(
                        last_tried
                            .as_ref()
                            .map(|(_, model)| model.clone())
                            .unwrap_or_else(|| entry.chain[idx - 1].model.clone()),
                    ),
                    Some(ri.model.clone()),
                )
            };
            let from = if host_mode {
                super::host::HOST_AGENT.to_string()
            } else {
                last_tried
                    .as_ref()
                    .map(|(agent, _)| agent.clone())
                    .unwrap_or_else(|| entry.chain[idx - 1].agent_id.clone())
            };
            events.push(EventPayload::fallback_triggered(
                node_id,
                from,
                step_agent.clone(),
                Some(entry.key()),
                models,
                Some(transition_reason(false, last_close.as_ref())),
                Some(executed_by.to_string()),
            ));
        }
        last_tried = Some((ri.agent_id.clone(), ri.model.clone()));
        last_hint = hint.clone();
        walked += 1;
        let cli_adapter = crate::adapter::CliAdapter {
            program: ri.canonical_executable.to_string_lossy().into_owned(),
            spec: ri.spec.clone(),
        };
        let step_env = step_env::process_only(
            &entry,
            &step_env::StepTarget {
                agent: &ri.agent_id,
                model: &ri.model,
                host: host_mode,
            },
            env_scrub,
        );
        for try_i in 0..=retries {
            // A run past its deadline spawns no composer attempt, a retry or
            // a fallback step, even before its watch latched the cancel.
            if crate::run_deadline::refuses_work(run_dir) {
                return Ok((NodeStatus::Cancelled, "cancelled".to_string(), events));
            }
            attempt += 1;
            // Host execution mode (0.23.0): the closing answer is a host task
            // too; the report contract stays off (see `report_contract`).
            let fallback_of = if walked > 1 && try_i == 0 {
                last_close.clone()
            } else {
                None
            };
            let host_closed = std::cell::Cell::new(None);
            let host_adapter = host_mode.then(|| super::host::HostAdapter {
                run_dir,
                journal,
                attempt,
                skills: Vec::new(),
                outputs: None,
                model_hint: hint.clone(),
                hint_source: Some(source.clone()),
                fallback_of,
                closed: Some(&host_closed),
                question_timeout: None,
                default_answer: None,
            });
            let scenario_adapter = crate::scenario::adapter::ScenarioAdapter {
                run_dir,
                node: node_id,
                item: None,
            };
            let adapter: &dyn crate::adapter::AgentAdapter = match &host_adapter {
                _ if scripted => &scenario_adapter,
                Some(h) => h,
                None => &cli_adapter,
            };
            let agent_label = step_agent.clone();
            // What apb asked for: the CLI's model, or a host step's hint.
            let attempt_model = if host_mode {
                hint.clone()
            } else {
                Some(ri.model.clone())
            };
            let attempt_exec = Some(crate::execution_identity::ExecStep {
                binding: binding_digest.clone(),
                step: idx as u32,
                source: crate::execution_identity::StepSource::of(&source, entry.ephemeral),
                executed_by: executed_by.to_string(),
                entered: (walked > 1 && try_i == 0)
                    .then_some(last_close.as_ref())
                    .flatten()
                    .map(|close| crate::execution_identity::StepEntry {
                        from_step: last_step,
                        closed_attempt: last_close_seq,
                        reason: close.reason.clone(),
                    }),
            });
            let started_seq: std::cell::Cell<Option<u64>> = std::cell::Cell::new(None);
            if try_i > 0 {
                events.push(EventPayload::RetryStarted {
                    node: node_id.into(),
                    attempt,
                });
            }
            let stream_log = run_dir
                .join("agent-stream")
                .join(format!("{node_id}-{attempt}.jsonl"));
            let attempt_policy = spawn_env
                .with_attempt(attempt)
                .with_process(step_env.process.clone())
                .with_cloud(ri.cloud.clone());
            let task = AgentTask {
                prompt: &text,
                untrusted_section: None,
                model: &ri.model,
                workdir,
                timeout,
                stream_log: Some(&stream_log),
                soul: Some(entry.soul.as_str()),
                grant_autonomy,
                spawn_env: &attempt_policy,
                // A finish-answer node is never interactive: it composes the
                // run's terminal answer, it does not ask the user questions.
                interactive: false,
                // Issue #70 item 1: the composer's whole reply IS the closing
                // message, so it gets no status-verdict protocol. Its scoped prompt
                // (assemble_finish_answer_prompt) already states the deliverable.
                report_contract: false,
                node: node_id,
                agent: &ri.agent_id,
                // Finish-answer composition uses today's last-message output.
                extract: None,
                // Internal finish-answer composition: no status-file protocol.
                status_file: None,
                // Internal finish-answer composition: no hermetic isolation.
                hermetic_settings: None,
                transcript_dir: None,
                output_limits: cfg.output_limits(),
            };
            // Spawn-time attempt journaling (identical shape to execute_node):
            // `on_spawn` journals attempt_started with the child pid before the
            // agent runs, and records the spawn instant for duration_ms, so a
            // crash during the terminal answer composition leaves an open attempt
            // the fold maps to interrupted.
            let cur_attempt = attempt;
            let agent_name = agent_label.clone();
            let soul_del = Some(soul_delivery_str(ri.soul_delivery));
            let spawn_at: std::cell::Cell<Option<std::time::Instant>> = std::cell::Cell::new(None);
            let spawn_err: std::cell::RefCell<Option<EngineError>> = std::cell::RefCell::new(None);
            let on_spawn = |pid: u32, spawn_ms: u64| {
                spawn_at.set(Some(std::time::Instant::now()));
                match journal.append_seq(EventPayload::AttemptStarted {
                    item: None,
                    node: node_id.to_string(),
                    attempt: cur_attempt,
                    agent: agent_name.clone(),
                    soul_delivery: soul_del.clone(),
                    skills_mode: None,
                    pid: Some(pid),
                    spawn_ms: Some(spawn_ms),
                    model: attempt_model.clone(),
                    workdir: None,
                    transcript: None,
                    token: attempt_policy.attempt_token.clone(),
                    isolation: None,
                    exec: attempt_exec.clone(),
                    cloud: attempt_policy
                        .cloud
                        .as_ref()
                        .map(crate::event::AttemptCloud::of),
                }) {
                    Ok(seq) => started_seq.set(Some(seq)),
                    Err(e) => *spawn_err.borrow_mut() = Some(e),
                }
            };
            // A finish-answer node is never interactive, so it never runs the
            // live sidecar (`None`), it carries no `expected_duration`, so no
            // stall watch (`None`), and the terminal answer composition is not a
            // supervisor-interruptible node, so no control observation (`None`).
            // Billed use (`pause::billing`): work the run holds no
            // confirmation for is not started; the terminal answer fails
            // with the reason instead of spending.
            if !host_mode
                && let Some(pause) = crate::pause::billing::spawn_hold(
                    run_dir,
                    &ri.agent_id,
                    crate::adapter::read_cost_basis(&task).basis,
                )
            {
                return Ok((
                    NodeStatus::Failed,
                    format!(
                        "the terminal answer was not composed: {} needs a person's confirmation",
                        pause.journal_reason()
                    ),
                    events,
                ));
            }
            step_env.journal(journal, node_id, attempt, &ri.agent_id)?;
            let outcome = adapter.run_cancellable(&task, cancel, Some(&on_spawn), None, None, None);
            let stopped = stop.close_reason();
            last_close = Some(crate::host_task::FallbackOf {
                attempt,
                reason: crate::host_task::hint::close_reason(&crate::host_task::hint::AttemptEnd {
                    host_closed: host_closed.get(),
                    replied: outcome.is_ok(),
                    timed_out: matches!(&outcome, Err(f) if f.class == ErrorClass::Timeout),
                    stop: stopped.clone(),
                    agent_reported_failure: matches!(
                        &outcome,
                        Ok(r) if r.status != NodeStatus::Succeeded
                    ),
                    ..Default::default()
                }),
            });
            last_step = idx as u32;
            if let Some(e) = spawn_err.borrow_mut().take() {
                return Err(e);
            }
            let spawn_instant = spawn_at.get();
            // Spawn failed before the callback ran: still journal a started
            // (pid unknown) so every attempt_finished is preceded by a started.
            if spawn_instant.is_none() {
                started_seq.set(Some(
                    journal.append_seq(EventPayload::AttemptStarted {
                        item: None,
                        node: node_id.into(),
                        attempt,
                        agent: agent_label.clone(),
                        soul_delivery: Some(soul_delivery_str(ri.soul_delivery)),
                        skills_mode: None,
                        pid: None,
                        spawn_ms: None,
                        model: attempt_model.clone(),
                        workdir: None,
                        transcript: None,
                        token: attempt_policy.attempt_token.clone(),
                        isolation: None,
                        exec: attempt_exec.clone(),
                        cloud: attempt_policy
                            .cloud
                            .as_ref()
                            .map(crate::event::AttemptCloud::of),
                    })?,
                ));
            }
            last_close_seq = started_seq.get().unwrap_or(0);
            let duration_ms = spawn_instant.map(|t| t.elapsed().as_millis() as u64);
            // A pause or an abort ends the composer's walk at once (design
            // 2.5 item 1): the attempt closes `interrupted`, no step follows,
            // and the drive journals no `node_finished`, so a resume composes
            // again from the first step.
            let succeeded = matches!(&outcome, Ok(r) if r.status == NodeStatus::Succeeded);
            if let Some(reason) = stopped.filter(|_| !succeeded && stop.ends_chain()) {
                journal.append(EventPayload::AttemptFinished {
                    item: None,
                    output_truncated: Vec::new(),
                    transcript_incomplete: false,
                    node: node_id.into(),
                    attempt,
                    status: "interrupted".into(),
                    duration_ms,
                    session: None,
                    summary: None,
                    rejected_output: None,
                    partial_output: (reason == CloseReason::RunPaused)
                        .then(|| super::journal::PAUSE_INTERRUPT_NOTE.to_string()),
                    failure_kind: None,
                    usage: None,
                    rejected_for: None,
                    rejection_fingerprint: None,
                    stalled: false,
                })?;
                return Ok((NodeStatus::Cancelled, "cancelled".to_string(), events));
            }
            match outcome {
                Ok(report) => {
                    journal.append(EventPayload::AttemptFinished {
                        item: None,
                        output_truncated: report.capture.truncated.clone(),
                        transcript_incomplete: report.capture.transcript_incomplete,
                        node: node_id.into(),
                        attempt,
                        status: report.status.as_str().into(),
                        duration_ms,
                        session: report.session.clone(),
                        summary: Some(report.summary.clone()),
                        rejected_output: None,
                        partial_output: None,
                        failure_kind: None,
                        usage: report.usage.clone(),
                        rejected_for: None,
                        rejection_fingerprint: None,
                        stalled: false,
                    })?;
                    if report.status == NodeStatus::Succeeded {
                        // The composed finish answer is the agent's reply body,
                        // not the one-line summary (issue #42 finding 1).
                        return Ok((NodeStatus::Succeeded, report.output, events));
                    }
                    last_msg = report.output;
                    last_timed_out = false;
                }
                Err(AgentFailure {
                    class,
                    message: msg,
                    usage: failed_usage,
                    capture,
                    ..
                }) => {
                    let failed_usage = failed_usage.map(|u| *u);
                    last_timed_out = class == ErrorClass::Timeout;
                    journal.append(EventPayload::AttemptFinished {
                        item: None,
                        output_truncated: capture.truncated,
                        transcript_incomplete: capture.transcript_incomplete,
                        node: node_id.into(),
                        attempt,
                        status: if last_timed_out {
                            "timed_out"
                        } else {
                            "failed"
                        }
                        .into(),
                        duration_ms,
                        session: None,
                        summary: None,
                        rejected_output: None,
                        partial_output: None,
                        failure_kind: None,
                        usage: failed_usage,
                        rejected_for: None,
                        rejection_fingerprint: None,
                        stalled: false,
                    })?;
                    last_msg = msg;
                    if class == ErrorClass::Transport || class == ErrorClass::Timeout {
                        break;
                    }
                }
            }
        }
    }
    let final_status = if last_timed_out {
        NodeStatus::TimedOut
    } else {
        NodeStatus::Failed
    };
    Ok((final_status, last_msg, events))
}

/// The run id of the latest ChildRunStarted for `node_id`, if any.
pub(crate) fn latest_child_run(events: &[Event], node_id: &str) -> Option<String> {
    events.iter().rev().find_map(|e| match &e.payload {
        EventPayload::ChildRunStarted { node_id: n, run_id } if n == node_id => {
            Some(run_id.clone())
        }
        _ => None,
    })
}

/// Whether a run directory has reached a terminal run status.
///
/// Honest errors (review I7/R1-I9): the child's event log is the sole source of
/// truth for terminality, so an unreadable/corrupt child dir must NOT be guessed
/// at. The old `read_all(..).unwrap_or_default()` folded a read failure into an
/// empty log, which reads as "not terminal" and would make the reattach path in
/// `run_playbook_node` resume the same broken child forever. Returning the read
/// error instead propagates as a hard node/run failure: this cannot loop (no
/// silent reattach) and cannot fake success (no empty-log Running/Succeeded).
/// `read_all` already returns Ok(empty) for a genuinely absent log, so only a
/// real IO/parse fault surfaces here.
pub(crate) fn run_is_terminal(dir: &Path) -> Result<bool, EngineError> {
    let events = read_all(dir)?;
    Ok(matches!(
        RunState::fold(&events).run_status,
        RunStatus::Succeeded | RunStatus::Failed | RunStatus::Aborted
    ))
}

/// Builds the child run's [`RunOptions`] from the (optional) verified pin. A
/// gated run carries a pin (`Some`) and threads every anti-TOCTOU `expected_*`
/// map through verbatim, including the child's own verified connector permit
/// maps (finding 2 of issue #42) - without them a sub-playbook that binds
/// connectors would be refused at prepare ("connector bindings present but no
/// connector permit"). An ungated (CLI, `pin: None`) child resolves its
/// connectors live at prepare time, so the maps default to empty there.
fn child_run_options(
    pin: Option<&crate::run_config::ChildExpectation>,
    child_instruction: Option<String>,
    parent_run_id: &str,
    depth: usize,
    continued_from: Option<String>,
) -> RunOptions {
    RunOptions {
        instruction: child_instruction,
        allow_shared_workdir: true,
        parent_run: Some(parent_run_id.to_string()),
        continued_from,
        depth,
        expected_digest: pin.map(|p| p.playbook_digest.clone()),
        expected_profile_bundles: pin.map(|p| p.profile_bundles.clone()),
        expected_children: pin.map(|p| p.children.clone()),
        expected_connectors: pin.map(|p| p.connectors.clone()).unwrap_or_default(),
        expected_connector_accounts: pin
            .map(|p| p.connector_accounts.clone())
            .unwrap_or_default(),
        ..Default::default()
    }
}

/// Persists `pin`'s own child pins as the `expected_children` of the child
/// run `child_run` when it has none, so a reattached child (started by an
/// older apb) spawns exactly the descendants its parent's gate verified.
fn install_child_pins(
    child_dir: &Path,
    child_run: &str,
    pin: &crate::run_config::ChildExpectation,
) -> Result<(), String> {
    let mut cfg = crate::run_config::read_run_config(child_dir)
        .map_err(|e| format!("child run `{child_run}`: its configuration does not read: {e}"))?;
    if cfg.expected_children.is_some() {
        return Ok(());
    }
    cfg.expected_children = Some(pin.children.clone());
    crate::run_config::write_run_config(child_dir, &cfg)
        .map_err(|e| format!("child run `{child_run}`: cannot pin its children: {e}"))
}

// --- 0.24.0 irreversible consent ---
/// The consent the sub-playbook of node `node_id` of the run in
/// `parent_dir` inherits: the parent's recorded consent, marked with the
/// parent's run id, and only when that consent covered this node. `None`
/// when the parent recorded none (its tree needed none when it started) or
/// when this node was not among what the person consented to (its child
/// became irreversible since), so the child's own start refuses.
fn inherited_consent(
    parent_dir: &Path,
    parent_run_id: &str,
    node_id: &str,
) -> Option<crate::consent::RunConsent> {
    let parent = crate::manifest::read(parent_dir).ok().flatten()?.consent?;
    if !parent
        .sources
        .contains(&crate::consent::sub_playbook_source(node_id))
    {
        return None;
    }
    Some(crate::consent::RunConsent {
        inherited_from: Some(parent_run_id.to_string()),
        ..parent
    })
}
// --- end 0.24.0 irreversible consent ---

/// Executes a `playbook` node (spec C): starts (or, on resume, reattaches to) a
/// full child run and maps its terminal state to this node's status/output. The
/// child runs in-process, synchronously, with `allow_shared_workdir: true` (the
/// parent already holds the workdir lock; see the module notes). ChildRunStarted
/// is appended here (drive thread, single writer) BEFORE the child is driven.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_playbook_node(
    root: &Path,
    run_dir: &Path,
    log: &mut EventLog,
    playbook: &Playbook,
    cfg: &RunConfig,
    run_id: &str,
    node_id: &str,
    child_ref: &apb_core::schema::QualifiedPlaybookRef,
    node_instruction: Option<&str>,
    scenario_child: Option<&str>,
) -> Result<(NodeStatus, String), EngineError> {
    // Depth backstop.
    if cfg.depth + 1 > MAX_SUBPLAYBOOK_DEPTH {
        return Ok((
            NodeStatus::Failed,
            format!(
                "sub-playbook depth limit ({}) exceeded",
                MAX_SUBPLAYBOOK_DEPTH
            ),
        ));
    }

    // Resume reattach: a still-running child from a prior ChildRunStarted is
    // resumed, not restarted (the event log is the source of truth). The child
    // runs on this drive thread while the parent still holds the workdir lock,
    // so its resume must allow the shared workdir (no second acquire).
    //
    // Single read (review M1): this `events` snapshot is reused below for the
    // instruction render context. No log write happens between the reattach
    // check and that render (the reattach branch returns before any append, and
    // ChildRunStarted is written only much later), so reading once is sound.
    let events = read_all(run_dir)?;
    if let Some(existing) = latest_child_run(&events, node_id)
        && !run_is_terminal(&crate::run_config::sibling_run(run_dir, &existing))?
    {
        // A child without an authorization of its own continues only when it
        // is exactly the verified pin of this node (launch policy, design
        // 3.1 item 9): the parent's record never covers an unverified child.
        let pin = cfg.expected_children.as_ref().and_then(|m| m.get(node_id));
        if let Err(why) = crate::gate::launch::child_covered(root, run_dir, pin, &existing) {
            return Ok((NodeStatus::Failed, why));
        }
        // A child started without pins of its own (by an older apb) runs on
        // under this node's verified pin: its descendants are the pinned ones
        // from here on, never resolved live again.
        if let Some(p) = pin
            && let Err(why) = install_child_pins(
                &crate::run_config::sibling_run(run_dir, &existing),
                &existing,
                p,
            )
        {
            return Ok((NodeStatus::Failed, why));
        }
        let res = resume_inner(
            root,
            &existing,
            None,
            false,
            true,
            crate::pause::PauseBy::Engine,
        )?;
        // Nested resume can also mirror wakes onto the parent log.
        log.resync_seq()?;
        return Ok(map_child_outcome(
            &crate::run_config::sibling_run(run_dir, &existing),
            &existing,
            res.outcome,
            child_output_of(playbook, node_id),
        ));
    }

    // Render the node instruction with the parent context; the result is the
    // child's explicit instruction (Part A precedence). Absent -> None (child
    // falls back to its own draft). Reuses the `events` read above (review M1).
    let child_instruction = match node_instruction {
        Some(t) => {
            let budget = playbook.context_budget(node_id);
            let context =
                build_context_for_render(run_dir, &events, cfg.instruction.as_deref(), &budget)?;
            let hooks = crate::hooks::read_hooks(run_dir)?.paths(run_id);
            let state = RunState::fold(&events);
            Some(render(
                t,
                &cfg.params,
                cfg.instruction.as_deref(),
                &state.outputs,
                &state.reviews,
                &state.rejected_outputs,
                &hooks,
                &context,
                &crate::loop_seen::seen_texts(playbook, &state),
                &crate::previous_success::template_values(&state),
                &crate::context::OutputClip {
                    run_dir,
                    max_bytes: budget.output_max_bytes,
                    retro: Some(crate::run_retro::text::prompt_text),
                },
            ))
        }
        None => None,
    };

    // Resolve the child reference. A gate pin (cfg.expected_children) fixes the
    // scope + version verbatim (anti-TOCTOU); without a pin we live resolve
    // with the same candidate order the policy gate uses: an explicit scope
    // pins the origin, `auto` prefers the parent origin then global.
    use apb_core::profile::ProfileScope;
    use apb_core::scope::{Origin, PlaybookRef, scope_candidates};
    // Fail-closed pins (review I4): `expected_children == None` is an ungated
    // start (no start path computed pins for this run) and lives-resolves. But
    // a gated run (`Some(map)`) MUST carry a pin for every playbook node its
    // permit walked; a missing entry means this node was outside the verified
    // tree, so we FAIL the node rather than silently live-resolving unverified
    // content.
    let pin = match &cfg.expected_children {
        None => None,
        Some(map) => match map.get(node_id) {
            Some(p) => Some(p),
            None => {
                return Ok((
                    NodeStatus::Failed,
                    format!(
                        "sub-playbook node `{node_id}`: run permit carried no pin for it; refusing to live-resolve under a gated run"
                    ),
                ));
            }
        },
    };
    let resolved = if let Some(p) = pin {
        // The pin's scope is a resolved origin (never `Auto`), so map it back to
        // a concrete `Origin` (review I2 - no string comparison).
        let origin = match p.scope {
            ProfileScope::Global => Origin::Global,
            _ => Origin::Project { workspace_id: None },
        };
        let cref = PlaybookRef {
            origin,
            id: child_ref.id.clone(),
            version: Some(p.version.clone()),
        };
        // A resolve failure here (issue #42 finding 3b) is a refusal to run
        // THIS node, not an engine-fatal fault: return it as an ordinary node
        // failure (like the depth-limit and missing-pin cases above) so it
        // gets its `node_finished` and normal failure handling (fallback edge
        // or supervisor wake) instead of aborting the whole drive loop with no
        // record of why.
        match apb_core::store::resolve(root, &cref) {
            Ok(r) => r,
            Err(e) => {
                return Ok((
                    NodeStatus::Failed,
                    format!("sub-playbook `{}`: {e}", child_ref.id),
                ));
            }
        }
    } else {
        let candidates = scope_candidates(child_ref.scope, &parent_run_origin(run_dir));
        let mut resolved_opt = None;
        for cand in &candidates {
            let cref = PlaybookRef {
                origin: cand.clone(),
                id: child_ref.id.clone(),
                version: None,
            };
            if let Ok(r) = apb_core::store::resolve(root, &cref) {
                resolved_opt = Some(r);
                break;
            }
        }
        match resolved_opt {
            Some(r) => r,
            None => {
                return Ok((
                    NodeStatus::Failed,
                    format!(
                        "sub-playbook `{}` (node `{}`) did not resolve in any candidate scope",
                        child_ref.id, node_id
                    ),
                ));
            }
        }
    };

    let predecessor_child = latest_child_run(&events, node_id).filter(|id| {
        run_is_terminal(&crate::run_config::sibling_run(run_dir, id)).unwrap_or(false)
    });

    let mut opts = child_run_options(
        pin,
        child_instruction,
        run_id,
        cfg.depth + 1,
        predecessor_child,
    );
    // A child works in its parent's tree (issue #67 item 8): it runs under the
    // parent's lock, so it must not wander back into the execution root.
    opts.worktree = RunState::fold(&events).worktree;
    // Host execution mode (0.23.0): a sub-playbook inherits its parent's mode
    // and host, so its agent steps are host tasks of the same session.
    opts.execution = super::host::child_execution_request(run_dir)?;
    // 0.24.0: a sub-playbook inherits its parent's irreversible consent.
    opts.consent = inherited_consent(run_dir, run_id, node_id);
    // A child of an unattended run is unattended (from the parent's
    // manifest, here, so it never hangs on where the child's prepare looks).
    opts.unattended = super::unattended::mode(run_dir, cfg);
    // A child of a run that processes external data does too, whatever its
    // start asked (a scenario run's child included: read from the parent's
    // own directory).
    opts.external_data = crate::external_data::is_flagged(run_dir);
    // The launch authorization: a child spawned under its verified pin
    // records its parent's, so a later resume of the child alone needs no
    // check of its own. A child resolved live inherits nothing.
    opts.launch = pin.and_then(|_| {
        crate::gate::launch::run_authorization(run_dir)
            .map(|parent| crate::gate::launch::LaunchGrant::child(run_id, &parent))
    });
    // The publish step (decision record 0010): a child of a run held to
    // `publish_only` is held to it too, and a child started after its
    // parent ran an acting node pins nothing (its tree may have been
    // changed already).
    opts.publish_only = cfg.publish_only || playbook.publish_only;
    opts.parent_acted =
        cfg.parent_acted || crate::publish::pin::acted(playbook, &events, Some(node_id));

    // Prepare (get the run id) -> record ChildRunStarted -> drive to terminal.
    let t = PrepareTarget {
        definition_parent: resolved.definition_parent.clone(),
        execution_root: resolved.execution_root.clone(),
        origin_label: resolved.origin_label,
    };
    // A prepare refusal here - most notably "connector bindings present but no
    // connector permit" (issue #42 finding 3b) - is likewise a node failure,
    // not a fatal engine error: the child's own run directory already exists
    // at this point (`prepare_run_target` creates it before any of its own
    // fallible steps) and `prepare_run_target` has already closed it out with
    // its own `RunError` + `run_finished(failed)`, so returning `Ok` here just
    // lets the PARENT record the same reason against this node instead of
    // aborting the parent's own drive loop with nothing to explain why.
    // A child lives next to its parent; a nested scenario child runs its own
    // scenario at its parent's level.
    let child_scenario = match scenario_child {
        Some(name) => match crate::scenario::session::child_prep(
            run_dir,
            &resolved.definition_parent,
            &resolved.id,
            name,
        ) {
            Ok(p) => Some(p),
            Err(e) => {
                return Ok((
                    NodeStatus::Failed,
                    format!("sub-playbook `{}` (node `{node_id}`): {e}", child_ref.id),
                ));
            }
        },
        None => None,
    };
    let place = super::prepare::Placement {
        runs: run_dir
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| crate::scenario::RunsDir::Production.under(root)),
        scenario: child_scenario.as_ref(),
    };
    let mut cp = match super::prepare::prepare_placed(
        &t,
        &resolved.id,
        Some(&resolved.version),
        opts,
        &place,
    ) {
        Ok(p) => p,
        Err(e) => {
            return Ok((
                NodeStatus::Failed,
                format!("sub-playbook `{}` (node `{node_id}`): {e}", child_ref.id),
            ));
        }
    };
    let child_run_id = cp.run_id.clone();
    #[cfg(any(test, feature = "testing"))]
    crate::deadline_hooks::at(crate::deadline_hooks::Hook::ChildPrepared, &cp.run_dir);
    log.append(EventPayload::ChildRunStarted {
        node_id: node_id.to_string(),
        run_id: child_run_id.clone(),
    })?;
    // Publish first, then check: a stop of the parent that landed while the
    // child was prepared (before `abort_children` could find it) reaches it
    // here, so its first control scan ends it before any node starts. A
    // stop after the append finds it through `abort_children`.
    if crate::run_deadline::refuses_work(run_dir)
        || matches!(crate::control::pending_stop_seq(run_dir), Ok(Some(_)))
    {
        crate::control::post_control(
            &cp.run_dir,
            crate::control::Control::Abort {
                reason: crate::stop::PARENT_ABORTED_REASON.into(),
                by: Some(crate::pause::kind::PauseBy::Engine),
                graceful: true,
            },
        )?;
    }
    let res = drive(
        cp.playbook.clone(),
        &cp.run_dir,
        &resolved.execution_root,
        &mut cp.log,
        &cp.cfg,
        cp.start_node.clone(),
        StartMode::Rerun,
        cp.run_id.clone(),
        RunMode::Autonomous,
        &mut cp.guard,
    )?;
    // Child may have mirrored wakes onto this parent log while we held it open
    // (issue #45 finding 8). Re-sync next_seq before any further parent appends.
    log.resync_seq()?;
    // A nested scenario child's session ends with its drive; what it used
    // stays in its own diagnostics.
    if child_scenario.is_some() {
        crate::scenario::session::unregister(&cp.run_dir);
    }
    Ok(map_child_outcome(
        &cp.run_dir,
        &child_run_id,
        res.outcome,
        child_output_of(playbook, node_id),
    ))
}

/// What a `type: playbook` node hands on: its `output` (answer by default).
fn child_output_of(playbook: &Playbook, node_id: &str) -> apb_core::run_outputs::ChildOutput {
    match playbook.node(node_id).map(|n| &n.kind) {
        Some(NodeKind::Playbook { output, .. }) => *output,
        _ => apb_core::run_outputs::ChildOutput::Answer,
    }
}

/// Maps a child run's terminal status to the parent node's (status, output).
///
/// Honest errors (review I7/R1-I9): on a Succeeded child we must read its event
/// log to compose the answer. The old `read_all(..).unwrap_or_default()` turned
/// an unreadable/corrupt child dir into an empty log, which then yielded node
/// SUCCESS with an empty answer - a corrupted run masquerading as a legit
/// promptless finish. We now distinguish the two: a genuine read failure FAILS
/// the parent node with a diagnostic naming the child run id and the error,
/// while a successful read whose `run_answer` is None (a promptless finish, a
/// legitimately empty answer) stays Succeeded with "".
///
/// With `output: outputs` the node's output is the child's projected run
/// outputs as one compact JSON object ([`crate::run_outputs::child_object`])
/// instead of the answer text.
fn map_child_outcome(
    dir: &Path,
    child_run_id: &str,
    outcome: RunStatus,
    output: apb_core::run_outputs::ChildOutput,
) -> (NodeStatus, String) {
    match outcome {
        RunStatus::Succeeded => match read_all(dir) {
            Ok(events) => {
                let text = match output {
                    apb_core::run_outputs::ChildOutput::Answer => {
                        crate::progress::run_answer(dir, &events).unwrap_or_default()
                    }
                    apb_core::run_outputs::ChildOutput::Outputs => {
                        crate::run_outputs::child_object(&crate::run_outputs::of_run(dir, &events))
                    }
                };
                (NodeStatus::Succeeded, text)
            }
            Err(e) => (
                NodeStatus::Failed,
                format!(
                    "sub-playbook child run `{child_run_id}` succeeded but its events could not be read: {e}"
                ),
            ),
        },
        other => (
            NodeStatus::Failed,
            format!(
                "sub-playbook child run `{child_run_id}` ended {}",
                other.as_str()
            ),
        ),
    }
}

/// Whether a node is slow (external work - agent or script), such that it
/// makes sense to execute it in parallel with other branches.
pub(crate) fn is_agent_or_script(playbook: &Playbook, node: &str) -> bool {
    matches!(
        playbook.node(node).map(|n| &n.kind),
        Some(NodeKind::AgentTask { .. }) | Some(NodeKind::Script { .. })
    )
}

/// Whether a node is an interactive `agent_task` (spec 2026-07-20). Such a node
/// may park mid-run on a question, so drive keeps it out of the concurrent
/// batch (which cannot park) and runs it through the sequential park-and-poll
/// path instead.
pub(crate) fn is_interactive(playbook: &Playbook, node: &str) -> bool {
    matches!(
        playbook.node(node).map(|n| &n.kind),
        Some(NodeKind::AgentTask {
            interactive: true,
            ..
        })
    )
}

/// Whether a node may run as a MEMBER of the concurrent batch: slow external
/// work, not interactive, and not an EXPLICIT join.
///
/// Only an explicit join is excluded. `ReadyFailure` is the verdict only the
/// sequential arm can journal (the barrier's own reason) and wake a supervisor
/// on, and it is reachable exclusively from `JoinKind::Explicit`: an implicit
/// fan-in's readiness is `NotReady` or `ReadySuccess` and nothing else
/// (`parallel::join_readiness`). So the hazard the exclusion was written for
/// cannot arise for an implicit fan-in, which only synchronizes.
///
/// A not-ready join never reaches the batch in the first place: a join enters
/// the frontier only through `seed_successors` or `restore_frontier`, both of
/// which drop a `NotReady` join. The one residual is pre-existing and unchanged
/// by this narrowing: `defaults.on_failure: <node>` pushes its handler with no
/// readiness check at all, and the sequential arm would execute a not-ready
/// implicit join there too.
///
/// A node with `protect` (C6) is never batchable: its check compares the
/// whole tree before and after the attempt, so a concurrent sibling's write
/// under its globs would be undone and blamed on it.
///
/// A detected-tier `read_only` node (no sandbox, or a sandbox that is not
/// full) is batchable since spec loops-and-graphs D1, but only beside
/// members that cannot write: [`batch_class::batch_admits`] refuses a
/// detected member a batch that holds a writer and a writer a batch that
/// holds a detected member, so a change a detected check sees was made by
/// a co-member that ran at the same time. An enforced one (`isolation:
/// full`, the sandbox binds the tree read-only) batches with anything.
pub(crate) fn is_batchable(playbook: &Playbook, node: &str) -> bool {
    is_agent_or_script(playbook, node)
        && !is_interactive(playbook, node)
        && playbook
            .node(node)
            // A list node runs its items on its own pool, on the sequential arm.
            .is_none_or(|n| n.kind.protect_globs().is_empty() && n.list().is_none())
        && !matches!(
            parallel::join_kind(playbook, node),
            Some(parallel::JoinKind::Explicit(_))
        )
        // A `require: all_succeeded` join (issue #195) may refuse, and only the
        // sequential path journals a refusal.
        && !(parallel::is_join(playbook, node) && parallel::requires_all_succeeded(playbook, node))
}

/// Context compaction (spec 8.5): if enabled (cfg.context_max_bytes) and the
/// full context exceeds the threshold, old sections are compacted by a cheap model
/// into context_compact.md, and a ContextCompacted event is returned, which drive
/// writes (the sole writer of the log). The context_compact.md file is a
/// materialized artifact outside the primary log, so writing it directly here does
/// not violate the single-writer-of-events invariant. The summary does NOT go into
/// the log (a non-deterministic LLM output), which preserves replay determinism.
/// Returns None when compaction is disabled, the threshold is not exceeded, or
/// everything old is already compacted (idempotent on resume). A model failure is
/// not critical: it also returns None then, and the run works on the full context.
pub(crate) fn maybe_compact_context(
    run_dir: &Path,
    workdir: &Path,
    cfg: &RunConfig,
    events: &[Event],
    env_scrub: &[String],
) -> Result<Option<EventPayload>, EngineError> {
    let Some(max_bytes) = cfg.context_max_bytes else {
        return Ok(None);
    };
    if max_bytes == 0 || build_context(events).len() <= max_bytes {
        return Ok(None);
    }
    // Host execution mode (0.23.0): compaction would spawn a CLI, which a
    // host-mode run never does. It is an optimization, so the run keeps the
    // full context instead.
    if crate::manifest::run_execution_mode(run_dir)? == apb_core::execution::ExecutionMode::Host {
        return Ok(None);
    }
    // We keep the tail at roughly half the limit and compact the rest.
    let Some(boundary) = crate::context::compaction_boundary(events, max_bytes / 2) else {
        return Ok(None);
    };
    let prev = crate::context::latest_compaction(events);
    let prev_up_to = prev.as_ref().map(|(_, s)| *s).unwrap_or(0);
    if boundary <= prev_up_to {
        // Everything old is already compacted - nothing left to compact.
        return Ok(None);
    }
    let prev_summary = prev
        .as_ref()
        .map(|(f, _)| std::fs::read_to_string(run_dir.join(f)).unwrap_or_default())
        .unwrap_or_default();
    let newly_old = crate::context::sections_between(events, prev_up_to, boundary);
    let model = cfg
        .context_compact_model
        .clone()
        .unwrap_or_else(|| crate::run_config::DEFAULT_COMPACT_MODEL.to_string());
    let claude = apb_core::agents::claude::ID;
    let adapter = adapter_for(claude)?;
    let prompt = format!(
        "Summarize the following playbook run context concisely, preserving key facts, \
         decisions, and outputs that later steps may need. Keep it to a few short \
         paragraphs. Do not add commentary or preamble.\n\n{prev_summary}\n\n{newly_old}"
    );
    // Compaction is synchronous inside drive: without a timeout, a hung model would
    // stall the entire run. We bound it with a finite deadline; on overrun (as with
    // any model error) compaction is not critical - we work on the full context.
    const COMPACTION_TIMEOUT: Duration = Duration::from_secs(120);
    // Connector env isolation (spec 4.3): scrub inherited connector tokens even
    // from this internal summarizer. It performs no connector calls, so it gets
    // no run-context env. A run that restricts any agent's environment
    // restricts the summarizer's too: an empty allowlist for claude.
    let spawn_env = crate::adapter::SpawnEnv {
        scrub: env_scrub.to_vec(),
        overlay: cfg.spawn_env(),
        process: super::rebind::run_uses_allowlist(run_dir).then(|| {
            std::sync::Arc::new(crate::agent_env::plan_for(
                claude,
                &model,
                &apb_core::process_env::ProcessEnvPolicy {
                    policy: apb_core::process_env::ProcessEnvMode::Allowlist,
                    allow: Vec::new(),
                },
                env_scrub,
            ))
        }),
        ..Default::default()
    };
    let task = AgentTask {
        prompt: &prompt,
        untrusted_section: None,
        model: &model,
        workdir,
        timeout: Some(COMPACTION_TIMEOUT),
        stream_log: None,
        soul: None,
        // Context compaction only summarizes text; it needs no file or network
        // access, so it stays in the default permission posture.
        grant_autonomy: false,
        spawn_env: &spawn_env,
        // Internal summarizer: not a playbook node, never interactive.
        interactive: false,
        // Preserve the historical report-contract posture for the summarizer; the
        // report block is harmless (interpret_report strips it) and this keeps its
        // behavior byte-identical.
        report_contract: true,
        node: "__context_compact",
        agent: claude,
        // Internal summarizer keeps today's last-message output.
        extract: None,
        // Internal summarizer: no status-file protocol.
        status_file: None,
        // Internal summarizer: no hermetic isolation.
        hermetic_settings: None,
        transcript_dir: None,
        output_limits: cfg.output_limits(),
    };
    // Billed use (`pause::billing`): compaction is not critical, so work
    // the run holds no confirmation for is skipped.
    if crate::pause::billing::spawn_hold(
        run_dir,
        claude,
        crate::adapter::read_cost_basis(&task).basis,
    )
    .is_some()
    {
        return Ok(None);
    }
    // The compacted context is the summarizer's full reply body (issue #42
    // finding 1), not its one-line report summary.
    let summary = match adapter.run(&task) {
        Ok(report) => report.output,
        Err(_) => return Ok(None),
    };
    let compact_file = "context_compact.md";
    apb_core::fsutil::atomic_write_private_under(
        run_dir,
        &run_dir.join(compact_file),
        summary.as_bytes(),
    )?;
    Ok(Some(EventPayload::ContextCompacted {
        compact_file: compact_file.to_string(),
        model,
        up_to_seq: boundary,
    }))
}

/// Adds the ready successors of a finished node `node` to the frontier. A
/// join target is added only if it is ready (otherwise the branch waits at the
/// join). On a ready join:any it cancels the other unfinished frontier branches
/// (marking them cancelled). The sole writer of events (cancelled) is the
/// calling drive, so the single-writer invariant is preserved.
/// The ready successors a node hands the frontier: its outgoing edges evaluated
/// against the folded status and outputs, dropping any join that is not yet
/// ready. A selected self-edge (`review -> review`) hands back the node itself:
/// it is a loop like any other (issue #171), bounded by the edge's
/// `max_traversals` through the same availability check, and the caller's
/// frontier de-duplication applies to it unchanged. Pure - it reads state and writes nothing, so a resume
/// can ask "would advancing past this node have anything to run" WITHOUT any
/// journal side effect. `advance_frontier` layers the join:any cancellation and
/// the frontier writes on top of this.
pub(crate) fn seed_successors(
    playbook: &Playbook,
    node: &str,
    state: &RunState,
    active: &[String],
) -> Vec<String> {
    let mut runnable: Vec<String> = Vec::new();
    for s in parallel::successors(playbook, node, state) {
        let ready = if parallel::is_join(playbook, &s) {
            !matches!(
                parallel::join_readiness(playbook, &s, state, active),
                JoinReadiness::NotReady
            )
        } else {
            true
        };
        if ready && !runnable.contains(&s) {
            runnable.push(s);
        }
    }
    runnable
}

/// The nodes the run can still execute at the moment a frontier is advanced or
/// a join is weighed: the node in hand, the other branch heads, and whatever
/// `also_active` adds - the members of a concurrent batch that may still be
/// running, or on a resume the [`parallel::pending_heads`] rebuilt from the
/// journal because the in-memory frontier was lost.
///
/// Join readiness treats an input source outside the region reachable from this
/// set as dead, so the set must never under-count: an over-wide set only falls
/// back to the plain wait-until-terminal behavior, while a too-narrow one lets a
/// join fire without a branch that was still going to arrive.
pub(crate) fn active_set(node: &str, frontier: &[String], also_active: &[String]) -> Vec<String> {
    let mut active = vec![node.to_string()];
    for n in frontier.iter().chain(also_active) {
        if !active.contains(n) {
            active.push(n.clone());
        }
    }
    active
}

/// Re-installs the branch heads a previous driver lost. The frontier lives only
/// in the driver's memory, so a drive over an existing run dir has to rebuild it
/// from the journal ([`parallel::pending_heads`]); a fresh run has no finished
/// node yet and so gets nothing. Without this the heads inform a single liveness
/// query and are then forgotten, and the next advance - which computes liveness
/// from the frontier alone - writes the unstarted branches off as dead.
///
/// A head that is a JOIN is restored only when its barrier has already DECIDED.
/// Nothing re-gates readiness once a join becomes `current`, so a `NotReady` join
/// sitting in the frontier would execute early; a join that is already
/// `ReadySuccess` or `ReadyFailure`, on the other hand, has to be restored here,
/// because nothing else will ever offer it again. A `NotReady` one is the case
/// [`advance_frontier`] covers: it re-enters as soon as a further input lands,
/// and that path checks readiness. A join every input of which landed BEFORE the
/// crash gets no further input and no further advance, so leaving it out
/// unconditionally silently dropped it - the run either completed with the
/// barrier never executed or died on the unrelated "has no outgoing edge" error.
///
/// Readiness is weighed with every rebuilt head counted as active, so a join fed
/// by a branch that has not run yet stays `NotReady` and is left to
/// `advance_frontier` exactly as before. A restored `ReadyFailure` join is what
/// the drive loop's own readiness arm expects: it journals the node failed with
/// the barrier's reason instead of executing it.
pub(crate) fn restore_frontier(
    playbook: &Playbook,
    state: &RunState,
    current: &str,
    frontier: &mut Vec<String>,
) {
    restore_frontier_besides(playbook, state, current, frontier, &[]);
}

/// [`restore_frontier`] without the heads only `overridden` route into (see
/// [`parallel::pending_heads_besides`]).
pub(crate) fn restore_frontier_besides(
    playbook: &Playbook,
    state: &RunState,
    current: &str,
    frontier: &mut Vec<String>,
    overridden: &[String],
) {
    let heads = parallel::pending_heads_besides(playbook, state, overridden);
    // Every owed re-run (issue #203) is about to run too: it counts as active
    // before any join is weighed, so a join it feeds is not ready without it.
    let mut also = heads.clone();
    also.extend(state.revival_starts.iter().cloned());
    let active = active_set(current, frontier, &also);
    for head in &heads {
        if head == current || frontier.contains(head) {
            continue;
        }
        if parallel::is_join(playbook, head)
            && matches!(
                parallel::join_readiness(playbook, head, state, &active),
                JoinReadiness::NotReady
            )
        {
            continue;
        }
        frontier.push(head.clone());
    }
    // A re-run the run was asked for and never began (issue #203): a pause
    // before it started, or a kill while a revived gate waited. It is no head
    // (its old result predates the revival), so it is put back explicitly.
    for start in &state.revival_starts {
        if start != current && !frontier.contains(start) {
            frontier.push(start.clone());
        }
    }
}

/// Journals the branch inputs a join is about to proceed WITHOUT, at the moment
/// the engine acts on the readiness verdict (Task 4; Task 1 handover note 1).
///
/// A dead input is a legitimate and common outcome (an either-or merge has one by
/// construction, and the implicit barrier widened how many nodes can have one),
/// but writing it off inside a pure function left no trace at all: a run report
/// showed the skipped branch pending forever while the join reported success.
/// Contrast the `join: any` sibling cancel, which journals `cancelled`.
///
/// One event per decision, listing every source written off for it, on the
/// dedicated [`EventPayload::JoinInputDead`] variant: the same decision is
/// legitimately journaled twice (a resume re-advancing through this function, a
/// loop re-entering an either-or fork), which is honest on its own variant and
/// would be a false "looping supervisor" on `SupervisorAction`. A wake is
/// deliberately NOT raised either: this is routine graph bookkeeping, not an
/// anomaly that needs a supervisor's attention.
pub(crate) fn journal_dead_inputs(
    log: &mut EventLog,
    playbook: &Playbook,
    node: &str,
    state: &RunState,
    active: &[String],
) -> Result<(), EngineError> {
    let sources = parallel::dead_inputs(playbook, node, state, active);
    if sources.is_empty() {
        return Ok(());
    }
    log.append(EventPayload::JoinInputDead {
        node: node.to_string(),
        sources,
    })?;
    Ok(())
}

pub(crate) fn advance_frontier(
    playbook: &Playbook,
    node: &str,
    state: &RunState,
    frontier: &mut Vec<String>,
    also_active: &[String],
    log: &mut EventLog,
) -> Result<(), EngineError> {
    let active = active_set(node, frontier, also_active);
    let mut runnable: Vec<String> = seed_successors(playbook, node, state, &active)
        .into_iter()
        .filter(|s| !frontier.contains(s))
        .collect();
    // Targets this advance decided AGAINST: the frontier heads a won `join:
    // any` race cancels, plus the runnable successors the same race narrows
    // away. Phase 1 below must not record a hop into any of them (external
    // review, finding 2): the race is precisely the drive deciding not to take
    // those hops, and an `EdgeTraversed` for one is durable evidence of a
    // traversal that never happened.
    let mut raced_out: Vec<String> = Vec::new();
    if let Some(join) = runnable
        .iter()
        .find(|s| {
            matches!(
                parallel::join_kind(playbook, s),
                Some(parallel::JoinKind::Explicit(parallel::JoinMode::Any))
            )
        })
        .cloned()
    {
        for other in std::mem::take(frontier) {
            match parallel::is_join(playbook, &other) {
                // A pending join elsewhere in the graph is not part of this
                // race: it keeps waiting for its own inputs instead of being
                // cancelled. It has to be put back explicitly - the frontier was
                // taken whole, so anything not re-pushed here is simply lost.
                true => frontier.push(other),
                false => {
                    log.append(EventPayload::NodeStarted {
                        node: other.clone(),
                        attempt: 1,
                    })?;
                    log.append(EventPayload::node_finished(
                        other.clone(),
                        "cancelled",
                        1,
                        "cancelled",
                    ))?;
                    raced_out.push(other);
                }
            }
        }
        raced_out.extend(runnable.iter().filter(|s| *s != &join).cloned());
        runnable.retain(|s| s == &join);
    }
    // The edges actually selected out of `node` for this advance. Used to
    // decide which pushes cross a bounded edge and must be journaled, and
    // (phase 1 below) as the ground truth for every hop actually taken.
    // Computed from the same `state`, so it agrees with the `runnable` set
    // above EXCEPT where the `join: any` race just narrowed it - hence the
    // `raced_out` filter in phase 1.
    let evaluation = parallel::evaluate_live_route(playbook, node, state);
    let selected: Vec<&apb_core::schema::Edge> = evaluation
        .chosen
        .iter()
        .map(|i| &playbook.edges[*i])
        .collect();
    // The addresses of the selected edges, by target: one decision record
    // per target names every selected edge that delivers into it.
    let addresses = apb_core::edge_address::edge_addresses(playbook);
    let into = |target: &str| -> Vec<String> {
        evaluation
            .chosen
            .iter()
            .filter(|i| playbook.edges[**i].to == target)
            .map(|i| addresses[*i].rendered.clone())
            .collect()
    };
    // Phase 1, the ROUTING DECISION: journaled for every target the routing
    // selected, including a target already on the frontier and a barrier that
    // is not ready yet. Those two are dropped from `runnable`, but the hop into
    // them really was taken, and this record is the only evidence of it: "A
    // delivered into barrier J, which is not ready yet" is exactly the delivery
    // proof `arrival` needs, and journaling from `runnable` would miss it.
    // A target the `join: any` race wrote off is the one case that is NOT a
    // taken hop, so it is filtered out: `journaled_hops` is what
    // `routed_targets`/`pending_heads` trust as "every hop the drive loop
    // actually took", and the record outlives even a patch that removes the
    // edge. Deduplicated per execution of `node`: a hop already journaled
    // after `node` last started (a resume advancing past it again) is not
    // written twice, while every loop round writes its own, because routing
    // reads only the hops of a node's latest execution
    // (`RunState::hop_of_latest_run`). The counted record below is
    // deliberately NOT deduped. One record per target: two selected edges
    // with the same ends are one hop, and its record names both
    // (`journaled_hops` is a set, so the fold reads exactly what it read
    // when each edge wrote its own identical record).
    let mut recorded: Vec<&str> = Vec::new();
    for e in &selected {
        if raced_out.contains(&e.to) || recorded.contains(&e.to.as_str()) {
            continue;
        }
        recorded.push(&e.to);
        if state
            .journaled_hops
            .contains(&(node.to_string(), e.to.clone()))
            && state.hop_of_latest_run(node, &e.to)
        {
            continue;
        }
        log.append(EventPayload::hop(node, &e.to, false, true, into(&e.to)))?;
    }
    // Phase 2, the frontier pushes and the bounded COUNT: same condition, same
    // site, same one-per-actual-push semantics as before. Two records can
    // describe one bounded traversal, a decision record plus the counted one.
    // That is deliberate: `journaled_hops` is a set and `edge_counts` only ever
    // sees the counted record, which is what makes "accounting unchanged"
    // mechanically checkable instead of argued.
    for s in runnable {
        if !frontier.contains(&s) {
            journal_dead_inputs(log, playbook, &s, state, &active)?;
            // Journal a traversal ONLY when the edge taken carries
            // max_traversals (keeps the journal lean). The cap check itself
            // already happened in the pure `selected_edges`/`seed_successors`
            // evaluation; this is where the edge is actually taken, so this is
            // the single counting site (never in the pure seed evaluation), and
            // the resume StartMode::After path counts through here exactly once
            // because it advances via this same function.
            if selected
                .iter()
                .any(|e| e.to == s && e.max_traversals.is_some())
            {
                log.append(EventPayload::hop(node, &s, false, false, into(&s)))?;
            }
            frontier.push(s);
        }
    }
    crate::diagnostics::route::record_decision(log, playbook, node, state, &evaluation);
    Ok(())
}

/// The session id a failed fork's stdout reports, through the agent's
/// own reader. The record that names it can be the last one and as large as
/// the reply (claude's one result object), so the whole log is read, which
/// `stdout.log`'s own cap (`cap`, the run's `log_file_bytes`) bounds.
fn fork_reported_session(agent: &str, transcript_dir: &Path, cap: u64) -> Option<String> {
    use std::io::Read as _;
    let mut buf = Vec::new();
    std::fs::File::open(transcript_dir.join("stdout.log"))
        .ok()?
        .take(cap)
        .read_to_end(&mut buf)
        .ok()?;
    crate::adapter::reported_session(agent, &String::from_utf8_lossy(&buf))
}

/// The session id a failed attempt printed before any work, read from the
/// head of the attempt's own stdout log through the agent's verified session
/// record ([`crate::adapter::capture_failed_session`]): a retry after a
/// dropped connection or a deadline continues that session instead of
/// starting over.
fn printed_session(agent: &str, transcript_dir: &Path) -> Option<String> {
    use std::io::Read as _;
    let mut buf = Vec::new();
    std::fs::File::open(transcript_dir.join("stdout.log"))
        .ok()?
        .take(64 * 1024)
        .read_to_end(&mut buf)
        .ok()?;
    crate::adapter::capture_failed_session(agent, &String::from_utf8_lossy(&buf))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::{Control, post_control};
    use apb_core::profile::ProfileScope;
    use std::collections::BTreeMap;

    /// A corrupt control channel at attempt start must surface as an error, not
    /// degrade to a `None` baseline that would replay a stale interrupt.
    #[test]
    fn latest_control_seq_surfaces_read_error_instead_of_none_baseline() {
        let dir = tempfile::tempdir().unwrap();
        // Valid interrupt that would be fatal if re-observed with baseline None.
        let seq = post_control(
            dir.path(),
            Control::Interrupt {
                reason: "already spent".into(),
                node: None,
            },
        )
        .unwrap();
        // Append a corrupt line so the next full-channel read fails.
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.path().join("control.jsonl"))
            .unwrap();
        writeln!(f, "{{not-valid-json").unwrap();
        f.flush().unwrap();

        let err = latest_control_seq(dir.path()).expect_err(
            "corrupt control.jsonl must fail attempt-start baseline, not degrade to None",
        );
        let msg = err.to_string();
        assert!(
            msg.contains("yaml") || msg.contains("invalid") || msg.contains("expected"),
            "expected a parse/IO style error, got: {msg}"
        );
        // Sanity: the stale interrupt is still on disk (the hazard we refuse to
        // replay by refusing the None baseline).
        let raw = std::fs::read_to_string(dir.path().join("control.jsonl")).unwrap();
        assert!(raw.contains("\"cmd\":\"interrupt\""));
        assert!(raw.contains(&format!("\"seq\":{seq}")) || raw.contains(r#""seq":0"#));
    }

    /// With a correct baseline past a already-posted interrupt, observe_control
    /// must not treat that interrupt as a live request for a fresh attempt.
    #[test]
    fn observe_control_skips_interrupt_at_or_before_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = EventLog::create(dir.path()).unwrap();
        let journal = Journal::new(&mut log);
        let seq = post_control(
            dir.path(),
            Control::Interrupt {
                reason: "stale".into(),
                node: None,
            },
        )
        .unwrap();

        let (seen, interrupt) = observe_control(dir.path(), "n1", 1, &journal, Some(seq)).unwrap();
        assert_eq!(
            seen,
            Some(seq),
            "baseline must not move without new entries"
        );
        assert!(
            !interrupt,
            "a stale interrupt at-or-before the baseline must not kill a fresh attempt"
        );
    }

    /// Documents the hazard option (a) prevents: baseline None re-reads the
    /// whole channel and would set interrupt on a stale entry.
    #[test]
    fn observe_control_none_baseline_would_see_stale_interrupt() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = EventLog::create(dir.path()).unwrap();
        let journal = Journal::new(&mut log);
        post_control(
            dir.path(),
            Control::Interrupt {
                reason: "stale".into(),
                node: None,
            },
        )
        .unwrap();

        let (_seen, interrupt) = observe_control(dir.path(), "n1", 1, &journal, None).unwrap();
        assert!(
            interrupt,
            "None baseline replays the channel; latest_control_seq must not degrade to None on error"
        );
    }

    /// A targeted interrupt (spec 2026-08-05 section 1.6) is invisible to every
    /// other node: not acknowledged, not journaled, and not consumed - the entry
    /// stays in the channel for the attempt it names.
    #[test]
    fn observe_control_ignores_an_interrupt_targeting_another_node() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = EventLog::create(dir.path()).unwrap();
        let journal = Journal::new(&mut log);
        post_control(
            dir.path(),
            Control::Interrupt {
                reason: "the other branch is wedged".into(),
                node: Some("n2".into()),
            },
        )
        .unwrap();

        let (seen, interrupt) = observe_control(dir.path(), "n1", 1, &journal, None).unwrap();
        assert!(
            !interrupt,
            "an interrupt naming another node must not kill this attempt"
        );
        assert_eq!(
            seen, None,
            "the entry must not be consumed on another node's behalf"
        );
        let actions: Vec<String> = crate::event::read_all(dir.path())
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.payload {
                EventPayload::SupervisorAction { action, .. } => Some(action),
                _ => None,
            })
            .collect();
        assert!(
            actions.is_empty(),
            "another node's interrupt must not be journaled here, got {actions:?}"
        );
    }

    /// The same entry addressed to THIS node is honored exactly like a broadcast.
    #[test]
    fn observe_control_honors_an_interrupt_targeting_this_node() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = EventLog::create(dir.path()).unwrap();
        let journal = Journal::new(&mut log);
        let seq = post_control(
            dir.path(),
            Control::Interrupt {
                reason: "this branch is wedged".into(),
                node: Some("n1".into()),
            },
        )
        .unwrap();

        let (seen, interrupt) = observe_control(dir.path(), "n1", 1, &journal, None).unwrap();
        assert!(interrupt, "the named node's attempt must be interrupted");
        assert_eq!(seen, Some(seq));
    }

    /// A gated child spawn threads the pin's verified connector permit maps into
    /// the child's `expected_connectors`/`expected_connector_accounts` verbatim
    /// (finding 2 of issue #42), so the child prepare no longer refuses a
    /// connector-binding sub-playbook for want of a permit.
    #[test]
    fn child_run_options_threads_pin_connectors() {
        let mut connectors = BTreeMap::new();
        connectors.insert("mock-tracker".to_string(), "sha256:conn".to_string());
        let mut accounts = BTreeMap::new();
        accounts.insert("mock-tracker/acct1".to_string(), "sha256:acct".to_string());
        let pin = crate::run_config::ChildExpectation {
            id: "child".into(),
            scope: ProfileScope::Project,
            version: "1.0.0".into(),
            playbook_digest: "sha256:pb".into(),
            profile_bundles: BTreeMap::new(),
            connectors: connectors.clone(),
            connector_accounts: accounts.clone(),
            children: BTreeMap::new(),
        };

        let opts = child_run_options(Some(&pin), None, "parent-run", 2, None);
        assert_eq!(opts.expected_connectors, connectors);
        assert_eq!(opts.expected_connector_accounts, accounts);
        assert_eq!(opts.expected_digest.as_deref(), Some("sha256:pb"));
        assert_eq!(opts.depth, 2);
        assert!(opts.allow_shared_workdir);
    }

    /// An ungated (no pin) child resolves connectors live at prepare, so
    /// the spawn passes empty expected maps rather than an unverified pin.
    #[test]
    fn child_run_options_ungated_has_empty_connector_maps() {
        let opts = child_run_options(None, None, "parent-run", 1, None);
        assert!(opts.expected_connectors.is_empty());
        assert!(opts.expected_connector_accounts.is_empty());
        assert!(opts.expected_digest.is_none());
    }

    /// Lineage threading (issue #40) and connector-permit threading (issue
    /// #42) must both survive the same helper call: a re-created child after a
    /// prior terminal attempt carries `continued_from` alongside the pin's
    /// connector maps.
    #[test]
    fn child_run_options_threads_both_lineage_and_connectors() {
        let mut connectors = BTreeMap::new();
        connectors.insert("mock-tracker".to_string(), "sha256:conn".to_string());
        let pin = crate::run_config::ChildExpectation {
            id: "child".into(),
            scope: ProfileScope::Project,
            version: "1.0.0".into(),
            playbook_digest: "sha256:pb".into(),
            profile_bundles: BTreeMap::new(),
            connectors: connectors.clone(),
            connector_accounts: BTreeMap::new(),
            children: BTreeMap::new(),
        };

        let opts = child_run_options(
            Some(&pin),
            None,
            "parent-run",
            2,
            Some("predecessor-run".to_string()),
        );
        assert_eq!(opts.continued_from.as_deref(), Some("predecessor-run"));
        assert_eq!(opts.expected_connectors, connectors);
    }

    /// A sub-playbook inherits the parent's consent only for a node the
    /// parent's consent covered.
    #[test]
    fn a_child_inherits_only_a_consent_that_covered_its_node() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(inherited_consent(dir.path(), "p", "sub"), None);
        let manifest = crate::manifest::RunExecutionManifest {
            consent: Some(crate::consent::RunConsent {
                sources: vec!["playbook".into(), "sub-playbook node sub".into()],
                ..crate::consent::RunConsent::irreversible("cli")
            }),
            ..Default::default()
        };
        crate::manifest::write(dir.path(), &manifest).unwrap();
        let got = inherited_consent(dir.path(), "p", "sub").expect("covered");
        assert_eq!(got.inherited_from.as_deref(), Some("p"));
        assert_eq!(inherited_consent(dir.path(), "p", "other"), None);
    }
}
