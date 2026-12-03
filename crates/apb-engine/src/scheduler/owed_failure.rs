//! The failure tail a drive still owes when it starts over a journal.
//!
//! A batch member's failed finish is journaled when the member ends, while
//! the batch tail that stops the run, or hops the failure to its handler,
//! runs only once every member has ended. A driver that died in between, a
//! pause that landed while a sibling ran, or a sibling a `--now` pause
//! interrupted leaves the failure journaled with nothing after it, and the
//! resume re-runs or advances the sibling. The end-of-run verdict
//! ([`parallel::unhandled_failure`]) looks only at failures carried along an
//! edge, so without this tail the sibling's branch could reach a success
//! finish over a failure nothing took.

use super::*;

/// The nodes, in the order they failed, whose latest finish is `failed` or
/// `timed_out` and whose failure nothing took: no hop out of it (an edge or
/// a policy hop), no `run_error` naming it, no `fail_fast` fork, no start of
/// its handler, no end of the run and no explicit resume (a person's or a
/// supervisor's move elsewhere) after it, and no edge it would select now.
/// A node revived or holding a deferred retry runs again and owes nothing.
pub(super) fn owed_failures(
    playbook: &Playbook,
    events: &[Event],
    state: &RunState,
) -> Vec<String> {
    let handler_of = |n: &str| {
        playbook
            .defaults
            .on_failure
            .target_for(n)
            .map(str::to_string)
    };
    let mut owed: Vec<String> = Vec::new();
    for e in events {
        match &e.payload {
            EventPayload::NodeFinished { node, status, .. } => {
                owed.retain(|n| n != node);
                if matches!(
                    NodeStatus::from_label(status),
                    NodeStatus::Failed | NodeStatus::TimedOut
                ) {
                    owed.push(node.clone());
                }
            }
            EventPayload::EdgeTraversed { from, .. } => owed.retain(|n| n != from),
            EventPayload::RunError {
                node: Some(node), ..
            } => owed.retain(|n| n != node),
            EventPayload::BranchFailed { node, policy, .. } if policy == "fail_fast" => {
                owed.retain(|n| n != node)
            }
            // A handler already queued gets no second hop and runs from the
            // queue: its start took the failure.
            EventPayload::NodeStarted { node, .. } => {
                owed.retain(|n| handler_of(n).as_deref() != Some(node.as_str()))
            }
            EventPayload::RunFinished { .. } | EventPayload::RunResumed { explicit: true, .. } => {
                owed.clear()
            }
            _ => {}
        }
    }
    owed.retain(|n| {
        parallel::successors(playbook, n, state).is_empty()
            && !state.revived.contains(n)
            && !state.deferred.contains_key(n)
    });
    owed
}

/// Gives every failure [`owed_failures`] names the tail the batch would have
/// given it, before the drive runs anything. `Some` is the run's end.
///
/// The invariant it keeps: every failure a drive over the journal owes is
/// taken before the drive executes any work, as the batch tail would have
/// taken it, and an owed node does not run again, wherever the resume plan
/// put it. A plan that restarts from the last finished node (two or more
/// members left interrupted) can make the failed member `current`, and a
/// loop edge of a sibling can queue it; neither re-runs it. A failure
/// nothing took is owed whatever the plan chose: only a person's resume
/// that names its start node (`run_resumed.explicit`) discharges it, and
/// that is how `--from-node <failed node>` still re-runs the node.
///
/// The first owed failure without a handler ends the run failed at its
/// node: the node about to run, unless it is itself owed, and the queued
/// heads are journaled cancelled. Otherwise each handler not yet queued
/// receives its failure as a policy hop and runs before the queued heads,
/// as the batch tail queues it, and before `current` too unless `current`
/// is work the resume re-runs (`rerun`); an owed `current` is no work, and
/// the first handler runs in its place.
///
/// Called only for an autonomous drive over a journal with a failed node: a
/// supervised run parks on a failure and leaves it to its supervisor.
pub(super) fn settle(
    playbook: &Playbook,
    run_dir: &Path,
    log: &mut EventLog,
    rerun: bool,
    current: &mut String,
    frontier: &mut Vec<String>,
) -> Result<Option<RunStatus>, EngineError> {
    let events = read_all(run_dir)?;
    let state = RunState::fold(&events);
    let owed = owed_failures(playbook, &events, &state);
    if owed.is_empty() {
        return Ok(None);
    }
    let current_owed = owed.contains(current);
    frontier.retain(|n| !owed.contains(n));
    let handler_of = |n: &str| playbook.defaults.on_failure.target_for(n);
    if let Some(node) = owed.iter().find(|n| handler_of(n).is_none()) {
        record_stopped_route(log, playbook, node, &state);
        let mut cancelled: Vec<String> = Vec::new();
        if !current_owed {
            cancelled.push(current.clone());
        }
        cancelled.append(frontier);
        let output = state.outputs.get(node).cloned().unwrap_or_default();
        return stop_on_unhandled_failure(log, node, &output, &mut cancelled).map(Some);
    }
    let mut handlers: Vec<String> = Vec::new();
    for node in &owed {
        if let Some(target) = handler_of(node)
            && target != current.as_str()
            && !frontier.iter().any(|n| n == target)
            && !handlers.iter().any(|n| n == target)
        {
            journal_policy_route(log, node, target)?;
            handlers.push(target.to_string());
        }
    }
    if current_owed {
        // Every owed node has a handler here, so `current`'s is in the
        // queue or among the hops just journaled.
        handlers.append(frontier);
        if handlers.is_empty() {
            return Err(EngineError::Invalid(format!(
                "node `{current}` failed and its handler is not queued"
            )));
        }
        *current = handlers.remove(0);
        *frontier = handlers;
        return Ok(None);
    }
    if handlers.is_empty() {
        return Ok(None);
    }
    if !rerun {
        let first = handlers.remove(0);
        handlers.push(std::mem::replace(current, first));
    }
    handlers.append(frontier);
    *frontier = handlers;
    Ok(None)
}
