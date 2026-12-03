//! Pure logic for parallel branches and joining. No side effects: only the
//! playbook graph + current node statuses. drive uses this to compute a
//! node's successors (a fork when there are several unconditional edges) and
//! join-node readiness. Kept separate so fork/join semantics can be tested
//! in isolation before being wired into the execution loop.

use std::collections::BTreeSet;

use apb_core::schema::{Edge, EdgeCondition, Playbook, StatusEq, output_field_matches};

use crate::state::{NodeStatus, RunState};

pub use apb_core::schema::JoinMode;

mod liveness;
mod revive;
#[cfg(test)]
mod round_tests;
pub use revive::{Revival, revived_nodes};

/// Readiness of a join node to execute, based on incoming branch statuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinReadiness {
    /// Not all required branches have finished yet.
    NotReady,
    /// Ready, incoming branches succeeded - the node can be executed.
    ReadySuccess,
    /// Ready, but one or more branches failed - the join is considered failed (spec 8.4).
    ReadyFailure,
    /// Ready, but the join requires every branch to succeed (`require:
    /// all_succeeded`, issue #195) and at least one arrived failed or can never
    /// arrive: the node does not run and fails with a `join_refused` record.
    Refused,
}

fn succeeded(s: NodeStatus) -> bool {
    s == NodeStatus::Succeeded
}

/// Whether a `node_status` condition matches. `stalled` matches a node
/// whose latest execution ended stalled: its status is `Failed` and the run
/// state holds it (spec node-contracts D5). `failure` still matches a
/// stalled node.
pub(crate) fn status_matches(state: &RunState, node: &str, equals: StatusEq) -> bool {
    let node_status = state.current_status(node);
    match equals {
        StatusEq::Success => node_status == NodeStatus::Succeeded,
        StatusEq::Failure => matches!(node_status, NodeStatus::Failed | NodeStatus::TimedOut),
        StatusEq::Stalled => node_status == NodeStatus::Failed && state.stalled.contains(node),
    }
}

/// Whether the edge's condition matches the current run state.
/// `from` is the edge's source node (for review_status). A judge edge needs
/// its position among `from`'s outgoing edges, see [`edge_matches_at`];
/// here it takes its `on_unavailable`.
pub fn edge_matches(edge: &Edge, from: &str, state: &RunState) -> bool {
    edge_matches_at(edge, None, from, state)
}

/// The "yes" probability the judge edge at `index` of `from` was given for
/// `from`'s latest execution, when that answer was applied (issue #165 Part
/// 7). `None`: no usable answer, so the edge's `on_unavailable` decides.
fn judge_edge_p(state: &RunState, from: &str, index: usize) -> Option<f64> {
    let answers = state.judge_edges.get(from)?;
    if !answers.applied || state.finished_counts.get(from) != Some(&answers.execution) {
        return None;
    }
    answers.p.get(&format!("edge_{index}")).copied()
}

/// [`edge_matches`] for the edge at `index` among `from`'s outgoing edges.
pub fn edge_matches_at(edge: &Edge, index: Option<usize>, from: &str, state: &RunState) -> bool {
    match &edge.condition {
        None => true,
        Some(EdgeCondition::NodeStatus { node, equals }) => status_matches(state, node, *equals),
        Some(EdgeCondition::ReviewStatus { equals }) => state
            .reviews
            .get(from)
            .map(|r| &r.decision == equals)
            .unwrap_or(false),
        Some(EdgeCondition::OutputMatch { node, pattern }) => state
            .outputs
            .get(node)
            .map(|o| o.contains(pattern))
            .unwrap_or(false),
        Some(cond @ EdgeCondition::OutputField { node, field, .. }) => state
            .outputs
            .get(node)
            .zip(cond.field_compare())
            .map(|(o, cmp)| output_field_matches(o, field, &cmp))
            .unwrap_or(false),
        Some(EdgeCondition::Judge {
            min_p,
            on_unavailable,
            ..
        }) => match index.and_then(|i| judge_edge_p(state, from, i)) {
            Some(p) => p >= min_p.0,
            None => on_unavailable.unwrap_or(false),
        },
        // The loop exit (spec loops-and-graphs D2): matched once the last
        // `rounds` successful visits of `node` each added no new key, over
        // the successful visits the fold kept.
        Some(EdgeCondition::NoNewItems {
            node,
            field,
            key,
            rounds,
        }) => {
            let items = apb_core::loop_items::evaluate(
                state
                    .success_outputs
                    .get(node)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
                field,
                key.as_deref(),
            );
            items.visits >= *rounds as usize && items.streak >= *rounds as usize
        }
    }
}

/// Whether a bounded loop edge is still available for traversal: its folded
/// traversal count has not yet reached its `max_traversals` cap. A plain edge
/// (no cap) is always available. A bounded edge at its cap is treated as
/// NON-MATCHING during edge selection (spec 2026-07-20-run-reliability), so an
/// alternative edge (or the existing no-edge behavior) applies.
fn edge_available(edge: &Edge, state: &RunState) -> bool {
    match edge.max_traversals {
        Some(cap) => {
            let count = state
                .edge_counts
                .get(&(edge.from.clone(), edge.to.clone()))
                .copied()
                .unwrap_or(0);
            count < cap
        }
        None => true,
    }
}

/// The first node whose failure no route handled (issue #106), in journal
/// order, or `None`.
///
/// An unconditional edge carries the run on whatever its source's status, so
/// it does not handle a failure: it only moves past it. A node's LATEST
/// finish counts (a retry or a loop that later succeeds leaves nothing
/// behind), and a failure (`failed` or `timed_out`) is handled when, after
/// it, the run took any hop that deliberately looked at it:
///
/// - a conditional or `fallback` edge out of the failed node, or the
///   `defaults.on_failure` policy route;
/// - an unconditional edge into an explicit `join`, whose verdict weighs the
///   delivered failure;
/// - any conditional edge whose condition reads the failed node (the
///   `build -> check`, `check -> fix on build == failure` shape).
///
/// A failure that left the node only along unconditional edges and was never
/// looked at again is unhandled, and a run must not report success over it.
/// A failed node the run never left (a stop, a dead end) is not this
/// function's business.
///
/// Since the failure gate rule ([`evaluate_route`]) an unconditional edge
/// carries a failure only into a target that weighs it, so this verdict
/// serves two cases: a journal an older apb wrote, which carried a failure
/// along any unconditional edge, and a carried failure a weighing target did
/// not route on after all.
pub fn unhandled_failure(playbook: &Playbook, events: &[crate::event::Event]) -> Option<String> {
    use crate::event::EventPayload;
    let mut last_failure: std::collections::BTreeMap<&str, usize> = Default::default();
    let mut order: Vec<&str> = Vec::new();
    for (i, e) in events.iter().enumerate() {
        if let EventPayload::NodeFinished { node, status, .. } = &e.payload {
            if matches!(
                NodeStatus::from_label(status),
                NodeStatus::Failed | NodeStatus::TimedOut
            ) {
                if !order.contains(&node.as_str()) {
                    order.push(node);
                }
                last_failure.insert(node, i);
            } else {
                last_failure.remove(node.as_str());
            }
        }
    }
    order
        .into_iter()
        .find(|node| {
            let Some(&at) = last_failure.get(node) else {
                return false;
            };
            let mut left = false;
            for e in &events[at + 1..] {
                let EventPayload::EdgeTraversed {
                    from,
                    to,
                    via_policy,
                    ..
                } = &e.payload
                else {
                    continue;
                };
                let edges: Vec<&Edge> = playbook
                    .edges
                    .iter()
                    .filter(|x| &x.from == from && &x.to == to)
                    .collect();
                if from == node {
                    left = true;
                    let into_join = matches!(join_kind(playbook, to), Some(JoinKind::Explicit(_)));
                    if *via_policy
                        || into_join
                        || edges.iter().any(|x| x.condition.is_some() || x.fallback)
                    {
                        return false;
                    }
                }
                if edges
                    .iter()
                    .any(|x| x.condition.as_ref().is_some_and(|c| c.reads(node)))
                {
                    return false;
                }
            }
            left
        })
        .map(str::to_string)
}

/// The outgoing edges of `from` actually SELECTED for traversal, mirroring
/// [`successors`] but returning the edges rather than the target node names so
/// a caller that takes these edges can see which carry `max_traversals` and
/// journal a traversal. A bounded edge that has reached its cap is excluded
/// (treated as non-matching), exactly as it is dropped from `successors`.
///
/// A node whose routing a fork's branch-failure policy decided against
/// (`state.route_suppressed`, issue #195) selects nothing, and a join that
/// refused under `require: all_succeeded` (`state.refused_joins`) selects only
/// a failure route, never an unconditional edge. A node whose latest
/// execution failed selects no unconditional edge into a target that does not
/// weigh the failure ([`evaluate_route`]).
pub fn selected_edges<'a>(playbook: &'a Playbook, from: &str, state: &RunState) -> Vec<&'a Edge> {
    select_edges(playbook, from, state, |e| edge_available(e, state))
}

/// The edges `from`'s latest execution selected, re-derived after it
/// finished: as [`selected_edges`], except that a bounded edge it traversed
/// itself is still available. Its own traversal may have spent the edge's
/// last allowance, and reading that as "spent" would invent a fallback the
/// node never took.
fn selected_edges_as_run<'a>(
    playbook: &'a Playbook,
    from: &str,
    state: &RunState,
) -> Vec<&'a Edge> {
    evaluate_route_as_run(playbook, from, state)
        .chosen
        .into_iter()
        .map(|i| &playbook.edges[i])
        .collect()
}

/// [`evaluate_route`] with the as-run availability of
/// [`selected_edges_as_run`]: the decision `from`'s latest execution made,
/// re-derived from the state at its routing boundary. Read surfaces only.
pub(crate) fn evaluate_route_as_run(
    playbook: &Playbook,
    from: &str,
    state: &RunState,
) -> RouteEvaluation {
    evaluate_route(playbook, from, state, |e| {
        edge_available(e, state)
            || state.hop_of_latest_run(&e.from, &e.to)
                && state
                    .journaled_hops
                    .contains(&(e.from.clone(), e.to.clone()))
    })
}

/// The routing rule behind [`selected_edges`], with `available` deciding
/// whether a bounded edge may still be taken.
fn select_edges<'a>(
    playbook: &'a Playbook,
    from: &str,
    state: &RunState,
    available: impl Fn(&Edge) -> bool,
) -> Vec<&'a Edge> {
    evaluate_route(playbook, from, state, available)
        .chosen
        .into_iter()
        .map(|i| &playbook.edges[i])
        .collect()
}

/// How a routing decision went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteMode {
    /// A fork's branch-failure policy decided against routing this node.
    Suppressed,
    /// The available unconditional edges were all taken.
    FanOut,
    /// One conditional or fallback edge was taken.
    OneOf,
    /// Nothing matched and no fallback was available.
    DeadEnd,
}

/// What one outgoing edge did in a routing decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckResult {
    /// The edge was taken.
    Matched,
    /// Its condition was checked and did not match.
    NotMatched,
    /// A bounded edge at its `max_traversals` cap.
    Exhausted,
    /// Never checked: an earlier edge decided, or the edge's kind was not
    /// consulted in this decision.
    NotReached,
    /// A judge edge without an answer for this execution, whose
    /// `on_unavailable` does not take it.
    JudgeUnavailable,
    /// A judge edge whose answer was recorded but not applied (shadow), and
    /// whose `on_unavailable` does not take it.
    Shadowed,
    /// An unconditional edge out of a node whose latest execution failed or
    /// timed out, into a target that does not weigh the failure: an
    /// unconditional edge does not carry a failure.
    FailureHeld,
}

/// One outgoing edge of a routing decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EdgeCheck {
    /// The position in the playbook's `edges`.
    pub index: usize,
    /// The position among the source's outgoing edges.
    pub rank: usize,
    pub result: CheckResult,
}

/// One routing decision out of a node: every outgoing edge with what it did,
/// and the edges taken (indices into the playbook's `edges`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteEvaluation {
    pub mode: RouteMode,
    pub checks: Vec<EdgeCheck>,
    pub chosen: Vec<usize>,
}

/// Why a judge edge did not match: no applied answer for the latest
/// execution means either nothing came back or only a shadow answer did.
fn judge_miss(state: &RunState, from: &str) -> CheckResult {
    let shadow = state
        .judge_edges
        .get(from)
        .is_some_and(|a| !a.applied && state.finished_counts.get(from) == Some(&a.execution));
    match shadow {
        true => CheckResult::Shadowed,
        false => CheckResult::JudgeUnavailable,
    }
}

/// The routing rule itself: all available unconditional edges; else the
/// first available conditional edge that matches, in declaration order; else
/// the first available fallback wherever it is declared; else nothing. A node
/// whose routing a fork's branch-failure policy decided against
/// (`state.route_suppressed`, issue #195) selects nothing, and a join that
/// refused under `require: all_succeeded` (`state.refused_joins`) selects only
/// a conditional or fallback route, never an unconditional edge.
///
/// An unconditional edge does not carry a failure: when `from`'s latest
/// execution ended `failed` or `timed_out`, an unconditional edge whose
/// target does not weigh the failure
/// ([`apb_core::graphutil::weighs_failure`]: an explicit join, or a target
/// whose own edges route on `from`) is held ([`CheckResult::FailureHeld`])
/// and the selection falls through to the conditional and fallback edges.
/// A decision an older apb made stays its decision: when the journal holds a
/// hop of `from`'s latest execution along an edge the rule would hold (not a
/// policy route), an older binary routed that execution and nothing is held,
/// so the re-derivation reproduces it.
///
/// `available` decides whether a bounded edge may still be taken (the live
/// decision and the re-derivation of a finished execution differ only there).
/// The checks are what the decision saw, edge by edge; they never change what
/// it chose.
pub fn evaluate_route(
    playbook: &Playbook,
    from: &str,
    state: &RunState,
    available: impl Fn(&Edge) -> bool,
) -> RouteEvaluation {
    let out: Vec<(usize, &Edge)> = playbook
        .edges
        .iter()
        .enumerate()
        .filter(|(_, e)| e.from == from)
        .collect();
    let mut checks: Vec<EdgeCheck> = out
        .iter()
        .enumerate()
        .map(|(rank, (index, _))| EdgeCheck {
            index: *index,
            rank,
            result: CheckResult::NotReached,
        })
        .collect();
    if state.route_suppressed.contains(from) {
        return RouteEvaluation {
            mode: RouteMode::Suppressed,
            checks,
            chosen: Vec::new(),
        };
    }
    let refused = state.refused_joins.contains(from);
    let holds = failure_holds(playbook, from, state, &out);
    let mut unconditional: Vec<usize> = Vec::new();
    for (rank, (index, e)) in out.iter().enumerate() {
        if e.condition.is_none() && !e.fallback {
            match available(e) {
                // A refused join never takes an unconditional edge: the
                // refusal, not the failure, is why it is not taken.
                true if holds(e) && !refused => checks[rank].result = CheckResult::FailureHeld,
                true => unconditional.push(*index),
                false => checks[rank].result = CheckResult::Exhausted,
            }
        }
    }
    if !unconditional.is_empty() && !refused {
        for c in checks.iter_mut() {
            if unconditional.contains(&c.index) {
                c.result = CheckResult::Matched;
            }
        }
        return RouteEvaluation {
            mode: RouteMode::FanOut,
            checks,
            chosen: unconditional,
        };
    }
    for (rank, (index, e)) in out.iter().enumerate() {
        if e.fallback || e.condition.is_none() {
            continue;
        }
        if !available(e) {
            checks[rank].result = CheckResult::Exhausted;
            continue;
        }
        if edge_matches_at(e, Some(rank), from, state) {
            checks[rank].result = CheckResult::Matched;
            return RouteEvaluation {
                mode: RouteMode::OneOf,
                checks,
                chosen: vec![*index],
            };
        }
        checks[rank].result = match &e.condition {
            Some(EdgeCondition::Judge { .. }) if judge_edge_p(state, from, rank).is_none() => {
                judge_miss(state, from)
            }
            _ => CheckResult::NotMatched,
        };
    }
    let mut chosen = Vec::new();
    for (rank, (index, e)) in out.iter().enumerate() {
        if !e.fallback {
            continue;
        }
        if !available(e) {
            checks[rank].result = CheckResult::Exhausted;
        } else if chosen.is_empty() {
            checks[rank].result = CheckResult::Matched;
            chosen.push(*index);
        }
    }
    RouteEvaluation {
        mode: match chosen.is_empty() {
            true => RouteMode::DeadEnd,
            false => RouteMode::OneOf,
        },
        checks,
        chosen,
    }
}

/// Whether the unconditional edge `e` out of `from` would be held for a
/// failure: `from`'s latest execution failed or timed out and `e`'s target
/// does not weigh the failure. The static half of the failure gate rule, the
/// one [`may_hold_nodes`] reads.
fn holds_failure(playbook: &Playbook, from: &str, e: &Edge) -> bool {
    e.condition.is_none()
        && !e.fallback
        && !apb_core::graphutil::weighs_failure(playbook, &e.to, from)
}

/// The predicate [`evaluate_route`] holds an unconditional edge with: always
/// false unless `from`'s latest execution failed or timed out, and false for
/// an execution an older apb routed (a hop of its latest run along an edge
/// the rule would hold, not a policy route).
fn failure_holds<'a>(
    playbook: &'a Playbook,
    from: &'a str,
    state: &RunState,
    out: &[(usize, &Edge)],
) -> impl Fn(&Edge) -> bool + 'a {
    let failed = matches!(
        status_of(state, from),
        NodeStatus::Failed | NodeStatus::TimedOut
    );
    let older_decision = failed
        && out.iter().any(|(_, e)| {
            holds_failure(playbook, from, e)
                && state.routes(from, &e.to)
                && state.hop_of_latest_run(from, &e.to)
                && !state.policy_hop(from, &e.to)
        });
    let hold = failed && !older_decision;
    move |e: &Edge| hold && holds_failure(playbook, from, e)
}

/// The nodes of `playbook` that may hold an edge for a failure: those with an
/// unconditional outgoing edge (not `fallback`) whose target does not weigh
/// their failure. The static half of [`evaluate_route`]'s failure gate rule;
/// the event log writes the run guard `failure_held` after a failed finish
/// of one of them.
pub(crate) fn may_hold_nodes(playbook: &Playbook) -> BTreeSet<String> {
    playbook
        .edges
        .iter()
        .filter(|e| holds_failure(playbook, &e.from, e))
        .map(|e| e.from.clone())
        .collect()
}

/// [`evaluate_route`] with the live decision's availability: the decision
/// [`selected_edges`] makes, with its checks.
pub fn evaluate_live_route(playbook: &Playbook, from: &str, state: &RunState) -> RouteEvaluation {
    evaluate_route(playbook, from, state, |e| edge_available(e, state))
}

/// Successors of node `from`. Several UNCONDITIONAL outgoing edges = parallel
/// branches (all are returned). If there are no unconditional edges -
/// conditional routing: the first matching non-fallback edge, otherwise the
/// fallback edge (a single target is returned). An empty vector is a dead
/// end (no outgoing edges, or nothing matched and there is no fallback); the
/// caller decides what to do about that. A bounded loop edge whose traversal
/// count has reached its `max_traversals` cap is treated as non-matching, and
/// an unconditional edge out of a failed node into a target that does not
/// weigh the failure is held ([`evaluate_route`]).
pub fn successors(playbook: &Playbook, from: &str, state: &RunState) -> Vec<String> {
    selected_edges(playbook, from, state)
        .iter()
        .map(|e| e.to.clone())
        .collect()
}

fn incoming<'a>(playbook: &'a Playbook, node: &str) -> Vec<&'a Edge> {
    playbook.edges.iter().filter(|e| e.to == node).collect()
}

/// Why a node synchronizes at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    /// The author declared a `join` on an incoming edge (spec 8.4): the full
    /// contract, including failing the node when a delivered input failed.
    Explicit(JoinMode),
    /// Inferred from an acyclic fan-in. It ONLY synchronizes: it waits for its
    /// inputs and then executes. It never fails the node, because a fan-in the
    /// author drew without a `join` is very often a shared failure sink or error
    /// handler, and a failure edge into such a node exists precisely to deliver
    /// a failure into something that must run.
    Implicit,
}

/// Why `node` synchronizes, or `None` when it does not.
///
/// Several incoming edges are needed either way, plus either an explicit `join`
/// field, or a fan-in where no source lies inside the node's own strongly
/// connected component (the fan-in is acyclic).
///
/// A merge point INSIDE its own cycle (`... -> check -> tick -> check`, where
/// tick has two inputs and one of them is the back edge) keeps first-arrival
/// semantics: a wait-for-all barrier there would never fire, because the back
/// edge's source has not run in this pass.
///
/// The same-component test is one forward walk rather than a full SCC pass:
/// there is already an edge `source -> node`, so the two share a component
/// exactly when `source` is reachable from `node`.
pub fn join_kind(playbook: &Playbook, node: &str) -> Option<JoinKind> {
    let inc = incoming(playbook, node);
    if inc.len() < 2 {
        return None;
    }
    if inc.iter().any(|e| e.join.is_some()) {
        return Some(JoinKind::Explicit(join_mode(playbook, node)));
    }
    // The acyclic-fan-in test itself lives in `apb_core::graphutil` so the
    // validator's `waits_for_all_inputs` and this classification can never
    // disagree about what an implicit barrier is.
    let adj = apb_core::graphutil::adjacency(playbook);
    let sources: Vec<&str> = inc.iter().map(|e| e.from.as_str()).collect();
    match apb_core::graphutil::is_acyclic_fan_in(&adj, node, &sources) {
        true => Some(JoinKind::Implicit),
        false => None,
    }
}

/// Whether `node` synchronizes (see [`join_kind`]).
pub fn is_join(playbook: &Playbook, node: &str) -> bool {
    join_kind(playbook, node).is_some()
}

/// The node's join mode: the first `join` set among its incoming edges (default All).
pub fn join_mode(playbook: &Playbook, node: &str) -> JoinMode {
    incoming(playbook, node)
        .iter()
        .find_map(|e| e.join.as_deref())
        .map(|s| JoinMode::parse(s).unwrap_or(JoinMode::All))
        .unwrap_or(JoinMode::All)
}

/// What one incoming branch of a join contributes to its readiness.
enum Arrival {
    /// The branch can still arrive: the join has to wait for it.
    Pending,
    /// The branch arrived, with this terminal status.
    Delivered(NodeStatus),
    /// The branch can never arrive: its source is unreachable from the active
    /// nodes, or the source finished and routed somewhere else. Waiting for it
    /// would deadlock, so it is ignored entirely.
    Dead,
}

/// The status routing reads: a node a re-run revived reads `Pending` until
/// it starts again ([`RunState::current_status`]).
fn status_of(state: &RunState, node: &str) -> NodeStatus {
    state.current_status(node)
}

/// The nodes a run can still execute before `join` runs
/// ([`liveness::live_nodes`] over this module's routing).
fn live_nodes(
    playbook: &Playbook,
    state: &RunState,
    active: &[String],
    join: &str,
) -> BTreeSet<String> {
    let routed = |n: &str| routed_targets(playbook, n, state);
    liveness::live_nodes(playbook, state, active, join, &routed)
}

/// The targets a node that has already finished actually routed into: the edges
/// its routing selects against the current state, PLUS every hop out of it the
/// journal records (a counted edge traversal, or a `defaults.on_failure` policy
/// route).
///
/// The journal half is not redundant. A bounded edge that has reached its
/// `max_traversals` cap stops being selectable, so re-deriving the routing alone
/// forgets a branch it demonstrably took - the target would vanish from
/// liveness, from the rebuilt [`pending_heads`], and from an [`arrival`]'s
/// delivery proof, and a join would fire without it. The policy route is the
/// same problem for a hop that never had an edge at all. This is the single
/// definition of "which way did this node actually go", shared by all three.
///
/// The journal half is filtered against the nodes the CURRENT playbook declares:
/// a supervisor patch can delete a node the journal still carries a hop into,
/// and re-offering it would hand the drive loop a node it cannot resolve. The
/// filter is deliberately on the target NODE, not on a declared edge - a policy
/// route is a real hop with no declared edge, and a hop the run demonstrably
/// took is still outstanding work when a patch merely removes its edge.
///
/// Both halves read the node's LATEST execution only. A hop journaled in an
/// earlier loop round is history (`RunState::hop_of_latest_run`), so a fork
/// inside a loop that selected `a` on one pass and `b` on the next keeps only
/// `b` live. The re-derivation counts a bounded edge the latest execution
/// traversed as still available: that traversal may have spent the edge's
/// last allowance, and reading it as spent would invent the fallback the
/// node never took (a finish fed by that fallback would wait for it).
fn routed_targets(playbook: &Playbook, node: &str, state: &RunState) -> BTreeSet<String> {
    // Journaled evidence first: every hop the drive loop actually took out of
    // this node. Re-derivation is the fallback and is UNIONED rather than
    // consulted conditionally, and that is load-bearing: inside
    // `advance_frontier`, readiness and `journal_dead_inputs` both consult this
    // against a state snapshot that by construction does not yet contain the
    // hop being taken right now, so for the node being advanced past the
    // derivation is the ground truth. A later "optimization" that drops the
    // derivation term would make a barrier take the vacuous nothing-arrived
    // early return.
    let mut targets: BTreeSet<String> = state
        .journaled_hops
        .iter()
        .filter(|(from, to)| {
            from == node
                && playbook.node(to).is_some()
                && state.routes(from, to)
                && state.hop_of_latest_run(from, to)
        })
        .map(|(_, to)| to.clone())
        .collect();
    targets.extend(
        selected_edges_as_run(playbook, node, state)
            .iter()
            .map(|e| e.to.clone()),
    );
    targets
}

/// The branch heads a run still has outstanding, rebuilt from the journal fold
/// alone: every target a finished node routed into that has not finished itself.
///
/// The drive loop keeps this set in memory as the frontier, so it dies with its
/// driver. Any drive over an existing run dir rebuilds it from here, otherwise a
/// sibling branch that never started is not in the active set, gets written off
/// as dead, and a join fires without it - silently completing a run with a branch
/// missing.
///
/// A handler the `defaults.on_failure` policy routes to is included: the drive
/// journals that route as `EdgeTraversed { via_policy: true }` when it takes it,
/// so [`routed_targets`] sees it without this function re-deriving the
/// failure-policy predicate (which must not drift from the drive loop's copy).
///
/// A node a re-run revived after it finished in an earlier pass is no head
/// (issue #203): the hop that names it was recorded before the revival, from a
/// node outside it, and running it on that old input would run it twice. The
/// re-run reaches it again when a revived branch delivers into it.
pub fn pending_heads(playbook: &Playbook, state: &RunState) -> Vec<String> {
    pending_heads_besides(playbook, state, &[])
}

/// [`pending_heads`] without the routing of `overridden`: finished nodes a
/// supervisor directive moved the run away from (a parked failed node it did
/// not re-run). A target only they route into is no head; a target another
/// node routes into still is. Readiness is not touched: their deliveries
/// still count for the joins they feed (a failed delivery still fails a
/// `join: all`).
pub fn pending_heads_besides(
    playbook: &Playbook,
    state: &RunState,
    overridden: &[String],
) -> Vec<String> {
    let mut heads: BTreeSet<String> = BTreeSet::new();
    for node in state.nodes.keys() {
        if !status_of(state, node).is_finished() || overridden.contains(node) {
            continue;
        }
        for s in routed_targets(playbook, node, state) {
            if !status_of(state, &s).is_finished() && !state.revived_after_finish(&s) {
                heads.insert(s);
            }
        }
    }
    heads.into_iter().collect()
}

/// How one incoming edge's source stands. `live` is the residual-reachable
/// region of the active node set (see [`live_nodes`]).
fn arrival(
    playbook: &Playbook,
    node: &str,
    source: &str,
    state: &RunState,
    live: &BTreeSet<String>,
) -> Arrival {
    let status = status_of(state, source);
    if !status.is_finished() || delivered_into_an_earlier_round(playbook, node, source, state) {
        // Still to run, or dead: nothing that can still execute leads here.
        return match live.contains(source) {
            true => Arrival::Pending,
            false => Arrival::Dead,
        };
    }
    // The source is done, so it either delivered into this join or routed
    // elsewhere (an unmatched condition; an either-or merge has one such source
    // by construction).
    match routed_targets(playbook, source, state).contains(node) {
        true => Arrival::Delivered(status),
        false => Arrival::Dead,
    }
}

/// Whether `source`'s latest finish is a delivery of an earlier loop round:
/// the join already consumed it ([`RunState::join_consumed`]) and the source
/// lies in the join's own cycle, so the next round runs it again before the
/// join. A source outside the cycle delivers once for every round, and a
/// join that has not consumed the finish (it is still running, or a re-run
/// revived it) counts it as it stands.
fn delivered_into_an_earlier_round(
    playbook: &Playbook,
    join: &str,
    source: &str,
    state: &RunState,
) -> bool {
    state.join_consumed(source, join)
        && apb_core::graphutil::reachable_from(&apb_core::graphutil::adjacency(playbook), join)
            .contains(source)
}

/// Readiness of a join node, from what each of its incoming branches delivered.
///
/// Explicit `all`: wait until every input has arrived or died, then succeed if
/// every arrival succeeded and fail otherwise. Explicit `any`: succeed on the
/// first succeeded arrival, fail once nothing can still arrive and none did.
/// Implicit: wait until nothing can still arrive, then ALWAYS execute - the node
/// is only being synchronized, and failure propagation stays with the node's own
/// failure handling and the author's failure edges.
///
/// `active` is the set of nodes the run can still execute (the node being
/// advanced past, the other frontier heads, the members of a running batch, and
/// on a resume the rebuilt [`pending_heads`]). A source outside the residual
/// region reachable from it can never arrive and is treated as satisfied, which
/// is what keeps a conditional merge from waiting forever under wait-for-all.
pub fn join_readiness(
    playbook: &Playbook,
    node: &str,
    state: &RunState,
    active: &[String],
) -> JoinReadiness {
    let Some(kind) = join_kind(playbook, node) else {
        // Not a synchronizing node: first arrival runs it.
        return JoinReadiness::ReadySuccess;
    };
    let live = live_nodes(playbook, state, active, node);
    let arrivals: Vec<Arrival> = incoming(playbook, node)
        .iter()
        .map(|e| arrival(playbook, node, &e.from, state, &live))
        .collect();
    let waiting = arrivals.iter().any(|a| matches!(a, Arrival::Pending));
    // `require: all_succeeded` (issue #195): once nothing can still arrive,
    // every input must have arrived succeeded. A dead arrival is exactly what
    // this option exists to refuse, so it is weighed before the vacuous
    // nothing-arrived rule below.
    if requires_all_succeeded(playbook, node) && !waiting && !all_arrived_succeeded(&arrivals) {
        return JoinReadiness::Refused;
    }
    let delivered = || {
        arrivals.iter().filter_map(|a| match a {
            Arrival::Delivered(s) => Some(*s),
            _ => None,
        })
    };
    // Nothing arrived at all, so there is nothing to judge the node by. This is
    // reachable through `defaults.on_failure: <node>`, which pushes a handler
    // onto the frontier without consulting any edge. The node executes rather
    // than being failed by a barrier with no input to fail on - stated here for
    // both modes so the arms below cannot drift apart on it.
    if delivered().next().is_none() && !waiting {
        return JoinReadiness::ReadySuccess;
    }
    match kind {
        JoinKind::Implicit => match waiting {
            true => JoinReadiness::NotReady,
            false => JoinReadiness::ReadySuccess,
        },
        JoinKind::Explicit(JoinMode::All) => {
            if waiting {
                JoinReadiness::NotReady
            } else if delivered().all(succeeded) {
                JoinReadiness::ReadySuccess
            } else {
                JoinReadiness::ReadyFailure
            }
        }
        JoinKind::Explicit(JoinMode::Any) => {
            if delivered().any(succeeded) {
                JoinReadiness::ReadySuccess
            } else if waiting {
                JoinReadiness::NotReady
            } else {
                JoinReadiness::ReadyFailure
            }
        }
    }
}

/// Whether a join carries `require: all_succeeded` on any incoming edge (issue
/// #195).
pub fn requires_all_succeeded(playbook: &Playbook, node: &str) -> bool {
    incoming(playbook, node).iter().any(|e| e.require.is_some())
}

fn all_arrived_succeeded(arrivals: &[Arrival]) -> bool {
    arrivals
        .iter()
        .all(|a| matches!(a, Arrival::Delivered(s) if succeeded(*s)))
}

/// The incoming sources of a `require: all_succeeded` join that did not arrive
/// succeeded (dead, or delivered failed), in incoming-edge order: what a
/// `join_refused` record names. Same arrivals as [`join_readiness`].
pub fn refused_inputs(
    playbook: &Playbook,
    node: &str,
    state: &RunState,
    active: &[String],
) -> Vec<String> {
    let live = live_nodes(playbook, state, active, node);
    let mut out: Vec<String> = Vec::new();
    for e in incoming(playbook, node) {
        let ok = matches!(
            arrival(playbook, node, &e.from, state, &live),
            Arrival::Delivered(s) if succeeded(s)
        );
        if !ok && !out.contains(&e.from) {
            out.push(e.from.clone());
        }
    }
    out
}

/// The incoming sources of `node` that can never arrive, in incoming-edge order:
/// the inputs a join readiness verdict wrote off (see [`arrival`]'s `Dead`).
///
/// Empty for a node that does not synchronize, and empty for a join every input
/// of which either arrived or can still arrive. [`join_readiness`] computes the
/// same arrivals; this function exists so the scheduler can JOURNAL the write-off
/// at the point it acts on the verdict, without a journal handle reaching into
/// this pure module. Both answers come from one implementation, so the event and
/// the verdict can never disagree.
pub fn dead_inputs(
    playbook: &Playbook,
    node: &str,
    state: &RunState,
    active: &[String],
) -> Vec<String> {
    if join_kind(playbook, node).is_none() {
        return Vec::new();
    }
    let live = live_nodes(playbook, state, active, node);
    incoming(playbook, node)
        .iter()
        .filter(|e| {
            matches!(
                arrival(playbook, node, &e.from, state, &live),
                Arrival::Dead
            )
        })
        .map(|e| e.from.clone())
        .collect()
}

/// The incoming sources of `node` that can still arrive, in incoming-edge
/// order: the twin of [`dead_inputs`] over the same arrivals. A resume or a
/// supervisor retry reads it against the revived state to journal which
/// earlier write-offs it made obsolete (issue #203), so the record and the
/// readiness verdict come from one implementation.
pub fn pending_inputs(
    playbook: &Playbook,
    node: &str,
    state: &RunState,
    active: &[String],
) -> Vec<String> {
    if join_kind(playbook, node).is_none() {
        return Vec::new();
    }
    let live = live_nodes(playbook, state, active, node);
    let mut out: Vec<String> = Vec::new();
    for e in incoming(playbook, node) {
        let pending = matches!(
            arrival(playbook, node, &e.from, state, &live),
            Arrival::Pending
        );
        if pending && !out.contains(&e.from) {
            out.push(e.from.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use apb_core::schema::Playbook;

    const DIAMOND: &str = r#"
schema: 1
id: d
name: D
version: 1.0.0
nodes:
  - { id: start, type: start }
  - { id: a, type: prompt, prompt: "a" }
  - { id: b, type: prompt, prompt: "b" }
  - { id: j, type: prompt, prompt: "j" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: a }
  - { from: start, to: b }
  - { from: a, to: j, join: all }
  - { from: b, to: j, join: all }
  - { from: j, to: done }
"#;

    /// The same diamond WITHOUT any `join` field: the fan-in of `j` is acyclic,
    /// so it is an implicit all-join.
    const IMPLICIT_DIAMOND: &str = r#"
schema: 1
id: d
name: D
version: 1.0.0
nodes:
  - { id: start, type: start }
  - { id: a, type: prompt, prompt: "a" }
  - { id: b, type: prompt, prompt: "b" }
  - { id: j, type: prompt, prompt: "j" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: a }
  - { from: start, to: b }
  - { from: a, to: j }
  - { from: b, to: j }
  - { from: j, to: done }
"#;

    /// A bounded loop: `check` has two incoming edges, but one of them comes
    /// from inside its own cycle (`check -> tick -> check`), so it stays a
    /// first-arrival merge point.
    const LOOP_MERGE: &str = r#"
schema: 1
id: d
name: D
version: 1.0.0
nodes:
  - { id: start, type: start }
  - { id: check, type: condition, max_loops: 2 }
  - { id: tick, type: prompt, prompt: "tick" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: check }
  - { from: check, to: tick, condition: { type: node_status, node: check, equals: failure } }
  - { from: tick, to: check }
  - { from: check, to: done, condition: { type: node_status, node: check, equals: success } }
"#;

    /// `j` waits for both `a` and `b`. The edge `a -> j` is gated on a THIRD
    /// node's status, so re-running `c` changes what re-derivation says `a`
    /// routed into, even though `a` demonstrably delivered.
    const THIRD_NODE_CONDITIONED_JOIN: &str = r#"
schema: 1
id: tn
name: TN
version: 1.0.0
nodes:
  - { id: start, type: start }
  - { id: c, type: prompt, prompt: "c" }
  - { id: a, type: prompt, prompt: "a" }
  - { id: b, type: prompt, prompt: "b" }
  - { id: j, type: prompt, prompt: "j" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: c }
  - { from: c, to: a }
  - { from: c, to: b }
  - { from: a, to: j, join: all, condition: { type: node_status, node: c, equals: success } }
  - { from: b, to: j, join: all }
  - { from: j, to: done }
"#;

    /// An either-or fork: exactly one of `a`/`b` is selected, and both feed the
    /// same merge node `m`.
    const EITHER_OR: &str = r#"
schema: 1
id: d
name: D
version: 1.0.0
nodes:
  - { id: start, type: condition }
  - { id: a, type: prompt, prompt: "a" }
  - { id: b, type: prompt, prompt: "b" }
  - { id: m, type: prompt, prompt: "m" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: a, condition: { type: node_status, node: start, equals: success } }
  - { from: start, to: b, condition: { type: node_status, node: start, equals: failure } }
  - { from: a, to: m }
  - { from: b, to: m }
  - { from: m, to: done }
"#;

    /// A linear chain whose every step routes its own failure into one shared
    /// failure finish node - the most common failure topology in real playbooks.
    const SHARED_FAILURE_SINK: &str = r#"
schema: 1
id: d
name: D
version: 1.0.0
nodes:
  - { id: start, type: start }
  - { id: w1, type: prompt, prompt: "w1" }
  - { id: w2, type: prompt, prompt: "w2" }
  - { id: done, type: finish, outcome: success }
  - { id: aborted, type: finish, outcome: failure }
edges:
  - { from: start, to: w1 }
  - { from: w1, to: w2, condition: { type: node_status, node: w1, equals: success } }
  - { from: w1, to: aborted, condition: { type: node_status, node: w1, equals: failure } }
  - { from: w2, to: done, condition: { type: node_status, node: w2, equals: success } }
  - { from: w2, to: aborted, condition: { type: node_status, node: w2, equals: failure } }
"#;

    /// An explicit `join: all` whose `a` input arrives over a bounded edge: once
    /// that edge reaches its cap it stops showing up in `successors`, but it did
    /// deliver.
    const BOUNDED_INPUT_JOIN: &str = r#"
schema: 1
id: d
name: D
version: 1.0.0
nodes:
  - { id: start, type: start }
  - { id: a, type: prompt, prompt: "a" }
  - { id: b, type: prompt, prompt: "b" }
  - { id: j, type: prompt, prompt: "j" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: a }
  - { from: start, to: b }
  - { from: a, to: j, join: all, max_traversals: 1 }
  - { from: b, to: j, join: all }
  - { from: j, to: done }
"#;

    fn playbook() -> Playbook {
        Playbook::from_yaml(DIAMOND).unwrap()
    }

    fn state_with(nodes: &[(&str, NodeStatus)]) -> RunState {
        let mut s = RunState::default();
        for (n, st) in nodes {
            s.nodes.insert((*n).to_string(), *st);
        }
        s
    }

    fn active(nodes: &[&str]) -> Vec<String> {
        nodes.iter().map(|n| (*n).to_string()).collect()
    }

    #[test]
    fn fork_returns_all_unconditional_targets() {
        let succ = successors(&playbook(), "start", &RunState::default());
        assert_eq!(succ.len(), 2);
        assert!(succ.contains(&"a".to_string()));
        assert!(succ.contains(&"b".to_string()));
    }

    #[test]
    fn linear_edge_returns_single_target() {
        assert_eq!(
            successors(&playbook(), "j", &RunState::default()),
            vec!["done".to_string()]
        );
    }

    #[test]
    fn join_detected_and_default_all() {
        assert!(is_join(&playbook(), "j"));
        assert!(!is_join(&playbook(), "a"));
        assert_eq!(join_mode(&playbook(), "j"), JoinMode::All);
    }

    #[test]
    fn join_all_not_ready_until_all_sources_terminal() {
        let s = state_with(&[("a", NodeStatus::Succeeded)]);
        assert_eq!(
            join_readiness(&playbook(), "j", &s, &active(&["a", "b"])),
            JoinReadiness::NotReady
        );
        let s = state_with(&[("a", NodeStatus::Succeeded), ("b", NodeStatus::Succeeded)]);
        assert_eq!(
            join_readiness(&playbook(), "j", &s, &active(&["a", "b"])),
            JoinReadiness::ReadySuccess
        );
    }

    #[test]
    fn join_all_fails_when_a_source_failed() {
        let s = state_with(&[("a", NodeStatus::Succeeded), ("b", NodeStatus::Failed)]);
        assert_eq!(
            join_readiness(&playbook(), "j", &s, &active(&["a", "b"])),
            JoinReadiness::ReadyFailure
        );
    }

    #[test]
    fn acyclic_fan_in_without_join_field_is_an_implicit_join() {
        let pb = Playbook::from_yaml(IMPLICIT_DIAMOND).unwrap();
        assert!(is_join(&pb, "j"), "a barrier-less diamond merge waits");
        assert_eq!(join_mode(&pb, "j"), JoinMode::All);
        assert!(!is_join(&pb, "a"), "a single-input node is never a join");
    }

    #[test]
    fn cycle_merge_point_stays_first_arrival() {
        let pb = Playbook::from_yaml(LOOP_MERGE).unwrap();
        assert!(
            !is_join(&pb, "check"),
            "a merge point inside its own cycle must not wait for the back edge"
        );
    }

    #[test]
    fn join_all_ready_when_the_other_source_is_dead() {
        // `a` ran and routed into `m`; `b` was never selected and is no longer
        // reachable from the active set, so waiting for it would deadlock.
        let pb = Playbook::from_yaml(EITHER_OR).unwrap();
        let s = state_with(&[
            ("start", NodeStatus::Succeeded),
            ("a", NodeStatus::Succeeded),
        ]);
        assert_eq!(
            join_readiness(&pb, "m", &s, &active(&["a"])),
            JoinReadiness::ReadySuccess
        );
    }

    #[test]
    fn join_all_waits_while_the_other_source_is_still_reachable() {
        let pb = Playbook::from_yaml(EITHER_OR).unwrap();
        let s = state_with(&[
            ("start", NodeStatus::Succeeded),
            ("a", NodeStatus::Succeeded),
        ]);
        assert_eq!(
            join_readiness(&pb, "m", &s, &active(&["a", "b"])),
            JoinReadiness::NotReady
        );
    }

    #[test]
    fn liveness_follows_only_the_edges_a_finished_node_selected() {
        // `w1` failed and routed into the shared failure sink. `w2` sits on the
        // success path `w1` did NOT take, so it can never arrive - even though
        // the structural graph still has an edge from `w1` towards it.
        let pb = Playbook::from_yaml(SHARED_FAILURE_SINK).unwrap();
        let s = state_with(&[("start", NodeStatus::Succeeded), ("w1", NodeStatus::Failed)]);
        let live = live_nodes(&pb, &s, &active(&["w1"]), "aborted");
        assert!(live.contains("aborted"), "the selected route stays live");
        assert!(
            !live.contains("w2"),
            "a route a finished node did not select is not live"
        );
    }

    #[test]
    fn an_implicit_join_never_fails_the_node_on_a_failed_input() {
        // A failure edge into a shared sink or handler exists precisely to
        // deliver a failure into a node that must run. An implicit barrier only
        // synchronizes; it must not fail the node it is guarding.
        let pb = Playbook::from_yaml(SHARED_FAILURE_SINK).unwrap();
        let s = state_with(&[("start", NodeStatus::Succeeded), ("w1", NodeStatus::Failed)]);
        assert_eq!(
            join_readiness(&pb, "aborted", &s, &active(&["w1"])),
            JoinReadiness::ReadySuccess
        );
    }

    #[test]
    fn an_explicit_join_still_fails_the_node_on_a_failed_input() {
        // The `join:` contract is unchanged: a delivered failure fails the join.
        let pb = Playbook::from_yaml(DIAMOND).unwrap();
        let s = state_with(&[("a", NodeStatus::Succeeded), ("b", NodeStatus::Failed)]);
        assert_eq!(
            join_readiness(&pb, "j", &s, &active(&["a", "b"])),
            JoinReadiness::ReadyFailure
        );
    }

    #[test]
    fn a_delivered_input_survives_its_bounded_edge_reaching_the_cap() {
        // `a -> j` delivered once and thereby hit its cap, so `successors(a)`
        // no longer offers it. The journaled hop is proof it did arrive, so the
        // join must still see the failure rather than treat the input as dead
        // and pass vacuously. `edge_counts` is what a real fold would ALSO
        // carry for this record (it is a counted bounded traversal), kept here
        // for realism even though `routed_targets` itself now reads
        // `journaled_hops` alone.
        let pb = Playbook::from_yaml(BOUNDED_INPUT_JOIN).unwrap();
        let mut s = state_with(&[("a", NodeStatus::Failed), ("b", NodeStatus::Succeeded)]);
        s.edge_counts.insert(("a".into(), "j".into()), 1);
        s.journaled_hops.insert(("a".to_string(), "j".to_string()));
        assert_eq!(
            join_readiness(&pb, "j", &s, &active(&["a", "b"])),
            JoinReadiness::ReadyFailure
        );
    }

    #[test]
    fn a_join_with_no_arrivals_at_all_executes() {
        // Reachable through `defaults.on_failure`, which pushes a handler onto
        // the frontier without consulting any edge. Nothing arrived, so there is
        // nothing to fail on: the node runs. Stated for EVERY kind so the arms
        // cannot drift apart.
        let s = state_with(&[("start", NodeStatus::Succeeded)]);
        let with_join = |value: &str| {
            let yaml = SHARED_FAILURE_SINK.replace(
                "{ from: w1, to: aborted, condition:",
                &format!("{{ from: w1, to: aborted, join: {value}, condition:"),
            );
            Playbook::from_yaml(&yaml).unwrap()
        };

        let implicit = Playbook::from_yaml(SHARED_FAILURE_SINK).unwrap();
        assert_eq!(join_kind(&implicit, "aborted"), Some(JoinKind::Implicit));
        assert_eq!(
            join_readiness(&implicit, "aborted", &s, &active(&["aborted"])),
            JoinReadiness::ReadySuccess
        );

        let all = with_join("all");
        assert_eq!(
            join_kind(&all, "aborted"),
            Some(JoinKind::Explicit(JoinMode::All))
        );
        assert_eq!(
            join_readiness(&all, "aborted", &s, &active(&["aborted"])),
            JoinReadiness::ReadySuccess
        );

        let any = with_join("any");
        assert_eq!(
            join_kind(&any, "aborted"),
            Some(JoinKind::Explicit(JoinMode::Any))
        );
        assert_eq!(
            join_readiness(&any, "aborted", &s, &active(&["aborted"])),
            JoinReadiness::ReadySuccess
        );
    }

    #[test]
    fn pending_heads_rebuilds_the_branch_heads_a_resume_lost() {
        // A resume starts with an empty frontier. Without rebuilding the heads
        // the run has outstanding, an unstarted sibling branch would be judged
        // dead and the join would fire without it.
        let pb = playbook();
        let s = state_with(&[
            ("start", NodeStatus::Succeeded),
            ("a", NodeStatus::Succeeded),
        ]);
        assert_eq!(
            pending_heads(&pb, &s),
            vec!["b".to_string(), "j".to_string()]
        );
        assert_eq!(
            join_readiness(&pb, "j", &s, &active(&["a", "b", "j"])),
            JoinReadiness::NotReady
        );
    }

    /// A handler reached through `defaults.on_failure` traverses no declared
    /// edge, so before the drive journaled the route this reconstruction could
    /// not see it and a driver death lost the handler entirely (Task 1 handover
    /// note 3).
    #[test]
    fn a_policy_routed_handler_shows_up_as_a_pending_head() {
        const POLICY_HANDLER: &str = r#"
schema: 1
id: d
name: D
version: 1.0.0
nodes:
  - { id: start, type: start }
  - { id: work, type: prompt, prompt: "work" }
  - { id: handler, type: prompt, prompt: "recover" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: work }
  - { from: work, to: done, condition: { type: node_status, node: work, equals: success } }
  - { from: handler, to: done }
"#;
        let pb = Playbook::from_yaml(POLICY_HANDLER).unwrap();
        let mut s = state_with(&[
            ("start", NodeStatus::Succeeded),
            ("work", NodeStatus::Failed),
        ]);
        // What the drive journals when it takes the policy route.
        s.journaled_hops
            .insert(("work".to_string(), "handler".to_string()));
        assert_eq!(pending_heads(&pb, &s), vec!["handler".to_string()]);
    }

    /// Patch resurrection: a supervisor patch can delete a node the journal
    /// still carries a traversal into. Re-offering it would hand the drive loop
    /// a node the current playbook does not declare.
    #[test]
    fn a_traversal_into_a_node_the_playbook_dropped_is_not_resurrected() {
        let pb = playbook();
        let mut s = state_with(&[
            ("start", NodeStatus::Succeeded),
            ("a", NodeStatus::Succeeded),
        ]);
        s.edge_counts.insert(("a".into(), "ghost".into()), 1);
        s.journaled_hops
            .insert(("a".to_string(), "ghost".to_string()));
        s.journaled_hops
            .insert(("a".to_string(), "phantom".to_string()));
        let heads = pending_heads(&pb, &s);
        assert!(
            !heads.contains(&"ghost".to_string()) && !heads.contains(&"phantom".to_string()),
            "a head the playbook no longer declares must be dropped, got: {heads:?}"
        );
        assert!(
            heads.contains(&"b".to_string()),
            "the real outstanding head survives the filter, got: {heads:?}"
        );
    }

    /// The write-off the scheduler journals is computed here, so the pure
    /// readiness verdict and the observable event can never disagree.
    #[test]
    fn dead_inputs_names_the_source_that_can_never_arrive() {
        let pb = Playbook::from_yaml(EITHER_OR).unwrap();
        let s = state_with(&[
            ("start", NodeStatus::Succeeded),
            ("a", NodeStatus::Succeeded),
        ]);
        assert_eq!(dead_inputs(&pb, "m", &s, &active(&["a"])), vec!["b"]);
        assert!(
            dead_inputs(&pb, "m", &s, &active(&["a", "b"])).is_empty(),
            "a source that can still arrive is not written off"
        );
        assert!(
            dead_inputs(&pb, "a", &s, &active(&["a"])).is_empty(),
            "a node that is not a join writes nothing off"
        );
    }

    #[test]
    fn join_any_ready_on_first_success() {
        const ANY: &str = r#"
schema: 1
id: d
name: D
version: 1.0.0
nodes:
  - { id: start, type: start }
  - { id: a, type: prompt, prompt: "a" }
  - { id: b, type: prompt, prompt: "b" }
  - { id: j, type: prompt, prompt: "j" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: a }
  - { from: start, to: b }
  - { from: a, to: j, join: any }
  - { from: b, to: j, join: any }
  - { from: j, to: done }
"#;
        let playbook = Playbook::from_yaml(ANY).unwrap();
        assert_eq!(join_mode(&playbook, "j"), JoinMode::Any);
        let s = state_with(&[("a", NodeStatus::Succeeded)]);
        assert_eq!(
            join_readiness(&playbook, "j", &s, &active(&["a", "b"])),
            JoinReadiness::ReadySuccess
        );
    }

    // --- output_field (spec 2026-08-05 section 2.5) ---
    //
    // The condition reads ONE top-level field of a source output that parses as
    // a JSON object. Every shape it cannot read is a NON-match, never a panic:
    // routing must degrade to "this edge does not apply" so the graph's fallback
    // (or the no-edge behavior) decides, exactly as an unset output does.

    /// An `output_field` edge from `w` reading `verdict`, against an output.
    fn output_field_matches(output: Option<&str>, equals: &str) -> bool {
        let edge = Edge {
            id: None,
            from: "w".into(),
            to: "next".into(),
            condition: Some(EdgeCondition::OutputField {
                node: "w".into(),
                field: "verdict".into(),
                equals: Some(equals.into()),
                lt: None,
                lte: None,
                gt: None,
                gte: None,
            }),
            fallback: false,
            join: None,
            max_traversals: None,
            require: None,
        };
        let mut state = RunState::default();
        if let Some(text) = output {
            state.outputs.insert("w".into(), text.to_string());
        }
        edge_matches(&edge, "w", &state)
    }

    #[test]
    fn output_field_matches_a_top_level_string_field() {
        assert!(output_field_matches(
            Some(r#"{"verdict":"failed","note":"x"}"#),
            "failed"
        ));
        assert!(!output_field_matches(Some(r#"{"verdict":"ok"}"#), "failed"));
    }

    #[test]
    fn output_field_stringifies_a_bool_or_number_field() {
        assert!(output_field_matches(Some(r#"{"verdict":true}"#), "true"));
        assert!(output_field_matches(Some(r#"{"verdict":3}"#), "3"));
        assert!(!output_field_matches(Some(r#"{"verdict":3}"#), "3.0"));
    }

    #[test]
    fn output_field_never_matches_what_it_cannot_read() {
        // No output recorded at all.
        assert!(!output_field_matches(None, "failed"));
        // Output that is not JSON.
        assert!(!output_field_matches(Some("all checks failed"), "failed"));
        // Valid JSON that is not an object.
        assert!(!output_field_matches(Some(r#"["failed"]"#), "failed"));
        assert!(!output_field_matches(Some(r#""failed""#), "failed"));
        // An object without the field.
        assert!(!output_field_matches(
            Some(r#"{"other":"failed"}"#),
            "failed"
        ));
        // A field whose value has no unambiguous string form.
        assert!(!output_field_matches(Some(r#"{"verdict":null}"#), "null"));
        assert!(!output_field_matches(
            Some(r#"{"verdict":["failed"]}"#),
            "failed"
        ));
        assert!(!output_field_matches(
            Some(r#"{"verdict":{"v":"failed"}}"#),
            "failed"
        ));
        // Empty output.
        assert!(!output_field_matches(Some(""), "failed"));
    }

    /// After templates learned to render an array field as compact JSON
    /// (`output_field_text`), routing keeps its documented non-match: an
    /// `output_field` edge on an array field still does not match, because
    /// the condition keeps reading through `output_field_value`.
    #[test]
    fn output_field_edge_on_an_array_field_still_does_not_match() {
        assert!(!output_field_matches(
            Some(r#"{"findings":[{"id":"a"},{"id":"b"}]}"#),
            r#"[{"id":"a"},{"id":"b"}]"#
        ));
        assert!(!output_field_matches(Some(r#"{"findings":[]}"#), "[]"));
    }

    #[test]
    fn output_field_comparison_is_exact() {
        // Not a substring test (that is what output_match is for), and not
        // case-insensitive.
        assert!(!output_field_matches(
            Some(r#"{"verdict":"failed"}"#),
            "fail"
        ));
        assert!(!output_field_matches(
            Some(r#"{"verdict":"FAILED"}"#),
            "failed"
        ));
        // Surrounding whitespace in the OUTPUT is JSON insignificance, so it is
        // tolerated; whitespace inside the compared value is not.
        assert!(output_field_matches(
            Some("  {\"verdict\":\"failed\"}\n"),
            "failed"
        ));
        assert!(!output_field_matches(
            Some(r#"{"verdict":" failed"}"#),
            "failed"
        ));
    }

    /// (a) The issue's headline case: a hop taken under a third node's earlier
    /// status survives that node re-running. Pre-fix, flipping `c` to Failed
    /// re-derives `a -> j` away, `a` is written off as Dead, and the barrier
    /// takes the vacuous "nothing arrived at all" early return.
    #[test]
    fn a_journaled_hop_survives_the_re_run_of_the_node_its_condition_read() {
        let pb = Playbook::from_yaml(THIRD_NODE_CONDITIONED_JOIN).unwrap();
        let mut s = state_with(&[
            ("c", NodeStatus::Failed),
            ("a", NodeStatus::Succeeded),
            ("b", NodeStatus::Succeeded),
        ]);
        // `a` really did deliver into `j`, back when `c` still read success.
        s.journaled_hops.insert(("a".to_string(), "j".to_string()));
        s.journaled_hops.insert(("b".to_string(), "j".to_string()));
        assert_eq!(
            join_readiness(&pb, "j", &s, &active(&["j"])),
            JoinReadiness::ReadySuccess,
            "a delivered input must not be un-delivered by its condition's source re-running"
        );
    }
}

#[cfg(test)]
mod route_eval_tests {
    //! `evaluate_route` holds the routing rule: on generated graphs and
    //! states it chooses exactly what the rule chose before it existed, with
    //! both availability predicates, and the check order agrees with it.
    use super::*;
    use apb_core::edge_address::{CheckOrder, edge_addresses};
    use apb_core::schema::Playbook;

    /// The routing rule as 1.0.0-beta.1 wrote it, kept verbatim as the
    /// reference, with the failure gate rule of 1.1 added: an unconditional
    /// edge out of a failed node into a target that does not weigh the
    /// failure is not taken, unless the latest execution's journal holds a
    /// hop (not a policy route) along such an edge.
    fn reference<'a>(
        playbook: &'a Playbook,
        from: &str,
        state: &RunState,
        available: impl Fn(&Edge) -> bool,
    ) -> Vec<&'a Edge> {
        if state.route_suppressed.contains(from) {
            return Vec::new();
        }
        let out: Vec<&Edge> = playbook.edges.iter().filter(|e| e.from == from).collect();
        let refused = state.refused_joins.contains(from);
        let failed = matches!(
            state.current_status(from),
            NodeStatus::Failed | NodeStatus::TimedOut
        );
        let would_hold = |e: &Edge| {
            e.condition.is_none()
                && !e.fallback
                && !apb_core::graphutil::weighs_failure(playbook, &e.to, from)
        };
        let older = out.iter().any(|e| {
            would_hold(e)
                && state.routes(from, &e.to)
                && state.hop_of_latest_run(from, &e.to)
                && !state.policy_hop(from, &e.to)
        });
        let hold = failed && !older;
        let unconditional: Vec<&Edge> = out
            .iter()
            .copied()
            .filter(|e| {
                e.condition.is_none() && !e.fallback && available(e) && !(hold && would_hold(e))
            })
            .collect();
        if !unconditional.is_empty() && !refused {
            return unconditional;
        }
        if let Some((_, e)) = out.iter().copied().enumerate().find(|(i, e)| {
            !e.fallback
                && e.condition.is_some()
                && available(e)
                && edge_matches_at(e, Some(*i), from, state)
        }) {
            return vec![e];
        }
        if let Some(e) = out.iter().copied().find(|e| e.fallback && available(e)) {
            return vec![e];
        }
        Vec::new()
    }

    /// A small deterministic generator.
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self, n: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 33) % n
        }
    }

    fn generated(rng: &mut Lcg) -> (Playbook, RunState) {
        let targets = ["a", "b", "c"];
        let mut edges = String::new();
        let count = 1 + rng.next(6);
        for _ in 0..count {
            let to = targets[rng.next(3) as usize];
            let cond = match rng.next(6) {
                0 | 1 => String::new(),
                2 => ", condition: { type: node_status, node: s, equals: success }".into(),
                3 => ", condition: { type: node_status, node: s, equals: failure }".into(),
                4 => format!(
                    ", condition: {{ type: output_field, node: s, field: v, equals: x{} }}",
                    rng.next(2)
                ),
                _ => format!(
                    ", condition: {{ type: judge, question: q, min_p: 0.5, on_unavailable: {} }}",
                    rng.next(2) == 1
                ),
            };
            let fallback = if rng.next(4) == 0 {
                ", fallback: true"
            } else {
                ""
            };
            let cap = if rng.next(3) == 0 {
                format!(", max_traversals: {}", 1 + rng.next(2))
            } else {
                String::new()
            };
            edges.push_str(&format!(
                "  - {{ from: s, to: {to}{cond}{fallback}{cap} }}\n"
            ));
        }
        let yaml = format!(
            "schema: 2\nid: g\nname: g\nversion: 1.0.0\nnodes:\n  - {{ id: start, type: start }}\n  - {{ id: s, type: prompt, prompt: s }}\n  - {{ id: a, type: finish, outcome: success }}\n  - {{ id: b, type: finish, outcome: success }}\n  - {{ id: c, type: finish, outcome: success }}\nedges:\n  - {{ from: start, to: s }}\n{edges}"
        );
        let pb = Playbook::from_yaml(&yaml).unwrap();
        let mut s = RunState::default();
        s.nodes.insert(
            "s".into(),
            [NodeStatus::Succeeded, NodeStatus::Failed][rng.next(2) as usize],
        );
        s.outputs
            .insert("s".into(), format!("{{\"v\":\"x{}\"}}", rng.next(2)));
        // `s` started at seq 10; a journaled hop is of its latest run
        // (after it) or of an earlier one, so both branches of the as-run
        // predicate are exercised.
        s.seqs.started.insert("s".into(), 10);
        for to in targets {
            let n = rng.next(3) as u32;
            if n > 0 {
                s.edge_counts.insert(("s".into(), to.into()), n);
            }
            if rng.next(2) == 0 {
                s.journaled_hops.insert(("s".into(), to.into()));
                let seq = if rng.next(2) == 0 { 5 } else { 15 };
                s.seqs.hops.insert(("s".into(), to.into()), seq);
            }
        }
        if rng.next(8) == 0 {
            s.route_suppressed.insert("s".into());
        }
        if rng.next(6) == 0 {
            s.refused_joins.insert("s".into());
        }
        s.finished_counts.insert("s".into(), 1);
        if rng.next(2) == 0 {
            let mut p = std::collections::BTreeMap::new();
            for i in 0..pb.edges.len() {
                p.insert(format!("edge_{i}"), rng.next(100) as f64 / 100.0);
            }
            s.judge_edges.insert(
                "s".into(),
                crate::state::JudgeEdgeAnswers {
                    execution: 1,
                    applied: rng.next(2) == 0,
                    p,
                },
            );
        }
        (pb, s)
    }

    fn indices(pb: &Playbook, edges: &[&Edge]) -> Vec<usize> {
        edges
            .iter()
            .map(|e| pb.edges.iter().position(|x| std::ptr::eq(x, *e)).unwrap())
            .collect()
    }

    #[test]
    fn both_predicates_choose_what_the_rule_chose_before() {
        let mut rng = Lcg(7);
        let (mut earlier, mut latest) = (0, 0);
        for _ in 0..3000 {
            let (pb, s) = generated(&mut rng);
            for pair in s.seqs.hops.keys() {
                match s.hop_of_latest_run(&pair.0, &pair.1) {
                    true => latest += 1,
                    false => earlier += 1,
                }
            }
            let live = |e: &Edge| edge_available(e, &s);
            let as_run = |e: &Edge| {
                edge_available(e, &s)
                    || s.hop_of_latest_run(&e.from, &e.to)
                        && s.journaled_hops.contains(&(e.from.clone(), e.to.clone()))
            };
            assert_eq!(
                evaluate_route(&pb, "s", &s, live).chosen,
                indices(&pb, &reference(&pb, "s", &s, live))
            );
            assert_eq!(
                evaluate_route(&pb, "s", &s, as_run).chosen,
                indices(&pb, &reference(&pb, "s", &s, as_run))
            );
            assert_eq!(
                indices(&pb, &selected_edges(&pb, "s", &s)),
                indices(&pb, &reference(&pb, "s", &s, live))
            );
            assert_eq!(
                indices(&pb, &selected_edges_as_run(&pb, "s", &s)),
                indices(&pb, &reference(&pb, "s", &s, as_run))
            );
        }
        assert!(earlier > 0 && latest > 0, "{earlier} {latest}");
    }

    #[test]
    fn the_check_order_agrees_with_the_choice() {
        let mut rng = Lcg(11);
        for _ in 0..2000 {
            let (pb, s) = generated(&mut rng);
            let eval = evaluate_live_route(&pb, "s", &s);
            let addresses = edge_addresses(&pb);
            match eval.mode {
                RouteMode::FanOut => assert!(
                    eval.chosen
                        .iter()
                        .all(|i| addresses[*i].check == CheckOrder::Parallel)
                ),
                RouteMode::OneOf => {
                    let i = eval.chosen[0];
                    assert!(matches!(
                        addresses[i].check,
                        CheckOrder::Ordered(_) | CheckOrder::Fallback
                    ));
                    // No earlier-checked conditional edge was taken instead.
                    if let CheckOrder::Ordered(n) = addresses[i].check {
                        for c in &eval.checks {
                            if let CheckOrder::Ordered(m) = addresses[c.index].check
                                && m < n
                            {
                                assert_ne!(c.result, CheckResult::Matched);
                            }
                        }
                    }
                }
                RouteMode::DeadEnd | RouteMode::Suppressed => assert!(eval.chosen.is_empty()),
            }
        }
    }

    /// The rank a judge answer is kept under (`EdgeCheck::rank`) and the
    /// edge index are the ones `apb_core::edge_address` gives the edge, so
    /// `decision_made.edge_addresses` and route records name the edge
    /// routing read.
    #[test]
    fn check_ranks_and_indexes_are_the_edge_addresses_ones() {
        let mut rng = Lcg(23);
        for _ in 0..500 {
            let (pb, s) = generated(&mut rng);
            let eval = evaluate_live_route(&pb, "s", &s);
            let mine: Vec<(usize, usize)> = edge_addresses(&pb)
                .into_iter()
                .filter(|a| pb.edges[a.index].from == "s")
                .map(|a| (a.index, a.rank))
                .collect();
            let checked: Vec<(usize, usize)> =
                eval.checks.iter().map(|c| (c.index, c.rank)).collect();
            assert_eq!(checked, mine);
        }
    }

    #[test]
    fn may_hold_nodes_match_the_held_edges_of_evaluate_route() {
        let mut rng = Lcg(31);
        let (mut holding, mut not) = (0, 0);
        for _ in 0..1000 {
            let (pb, _) = generated(&mut rng);
            let mut s = RunState::default();
            s.nodes.insert("s".into(), NodeStatus::Failed);
            let held = evaluate_live_route(&pb, "s", &s)
                .checks
                .iter()
                .any(|c| c.result == CheckResult::FailureHeld);
            assert_eq!(may_hold_nodes(&pb).contains("s"), held, "{:?}", pb.edges);
            match held {
                true => holding += 1,
                false => not += 1,
            }
        }
        assert!(holding > 0 && not > 0, "{holding} {not}");
    }

    const CARRIED: &str = "schema: 2\nid: g\nname: g\nversion: 1.0.0\nnodes:\n  - { id: start, type: start }\n  - { id: s, type: prompt, prompt: s }\n  - { id: a, type: finish, outcome: success }\n  - { id: b, type: finish, outcome: failure }\nedges:\n  - { from: start, to: s }\n  - { from: s, to: a }\n  - { from: s, to: b, fallback: true }\n";

    fn failed_s() -> RunState {
        let mut s = RunState::default();
        s.nodes.insert("s".into(), NodeStatus::Failed);
        s.seqs.started.insert("s".into(), 10);
        s
    }

    #[test]
    fn a_journaled_carried_hop_is_not_re_routed() {
        let pb = Playbook::from_yaml(CARRIED).unwrap();
        // This build holds the edge and takes the fallback.
        let s = failed_s();
        let eval = evaluate_route_as_run(&pb, "s", &s);
        assert_eq!(eval.checks[0].result, CheckResult::FailureHeld);
        assert_eq!(eval.chosen, [2]);
        // An older apb carried the failure along `s -> a`: that decision
        // stands, and the fallback it never chose is not added.
        let mut s = failed_s();
        s.journaled_hops.insert(("s".into(), "a".into()));
        s.seqs.hops.insert(("s".into(), "a".into()), 15);
        assert_eq!(evaluate_route_as_run(&pb, "s", &s).chosen, [1]);
        assert_eq!(
            routed_targets(&pb, "s", &s),
            BTreeSet::from(["a".to_string()])
        );
        // A hop of an earlier round is history: the rule holds again.
        s.seqs.hops.insert(("s".into(), "a".into()), 5);
        assert_eq!(evaluate_route_as_run(&pb, "s", &s).chosen, [2]);
    }

    #[test]
    fn a_policy_hop_is_not_an_older_decision() {
        // `r` is both an unconditional target and the failure handler: the
        // policy hop this build journals into it is no carried hop, so the
        // held `s -> w` stays held on every re-derivation.
        let yaml = "schema: 2\nid: g\nname: g\nversion: 1.0.0\ndefaults: { on_failure: r }\nnodes:\n  - { id: start, type: start }\n  - { id: s, type: prompt, prompt: s }\n  - { id: w, type: finish, outcome: success }\n  - { id: r, type: finish, outcome: failure }\nedges:\n  - { from: start, to: s }\n  - { from: s, to: w }\n  - { from: s, to: r }\n";
        let pb = Playbook::from_yaml(yaml).unwrap();
        let mut s = failed_s();
        s.journaled_hops.insert(("s".into(), "r".into()));
        s.seqs.hops.insert(("s".into(), "r".into()), 15);
        s.seqs.policy_hops.insert(("s".into(), "r".into()));
        assert!(evaluate_route_as_run(&pb, "s", &s).chosen.is_empty());
        assert_eq!(
            routed_targets(&pb, "s", &s),
            BTreeSet::from(["r".to_string()])
        );
    }

    /// A join refused under `require: all_succeeded` finishes failed, but
    /// its unconditional edge is left by the refusal, not held by the
    /// failure: "why it did not run" must not read `failure_held` for it.
    #[test]
    fn a_refused_join_reports_no_held_edge() {
        let yaml = "schema: 2\nid: g\nname: g\nversion: 1.0.0\nnodes:\n  - { id: start, type: start }\n  - { id: a, type: prompt, prompt: a }\n  - { id: b, type: prompt, prompt: b }\n  - { id: s, type: prompt, prompt: s }\n  - { id: report, type: finish, outcome: success }\n  - { id: fix, type: finish, outcome: failure }\nedges:\n  - { from: start, to: a }\n  - { from: start, to: b }\n  - { from: a, to: s, join: all, require: all_succeeded }\n  - { from: b, to: s, join: all, require: all_succeeded }\n  - { from: s, to: report }\n  - { from: s, to: fix, fallback: true }\n";
        let pb = Playbook::from_yaml(yaml).unwrap();
        let mut s = failed_s();
        s.refused_joins.insert("s".into());
        let eval = evaluate_live_route(&pb, "s", &s);
        assert_eq!(eval.checks[0].result, CheckResult::NotReached);
        assert_eq!(eval.chosen, [5]);
        // The same node failing on its own holds the edge.
        let eval = evaluate_live_route(&pb, "s", &failed_s());
        assert_eq!(eval.checks[0].result, CheckResult::FailureHeld);
    }

    /// The negatives of the failure gate rule, one row each: only a failed
    /// or timed-out source holds an unconditional edge, a bounded edge is
    /// held while it is available and exhausted once spent, and a list node
    /// or an implicit fan-in does not weigh a failure while an explicit join
    /// does.
    #[test]
    fn the_rule_holds_only_a_failure_into_a_target_that_does_not_weigh_it() {
        let head = "schema: 2\nid: g\nname: g\nversion: 1.0.0\nnodes:\n  - { id: start, type: start }\n  - { id: s, type: prompt, prompt: s }\n  - { id: o, type: prompt, prompt: o }\n  - { id: t, type: script, script: t.sh, runner: sh, list: { items: { inline: [{ id: one }] } } }\n  - { id: f, type: finish, outcome: failure }\nedges:\n  - { from: start, to: s }\n";
        let pb = |edges: &str| Playbook::from_yaml(&format!("{head}{edges}")).unwrap();
        let with = |status: NodeStatus| {
            let mut s = failed_s();
            s.nodes.insert("s".into(), status);
            s
        };
        let first = |pb: &Playbook, s: &RunState| {
            let eval = evaluate_live_route(pb, "s", s);
            (eval.checks[0].result, eval.chosen)
        };
        // Only a failure is held; every other status goes on.
        let carried = pb("  - { from: s, to: t }\n  - { from: s, to: f, fallback: true }\n");
        for status in [
            NodeStatus::Succeeded,
            NodeStatus::Skipped,
            NodeStatus::Cancelled,
            NodeStatus::Interrupted,
            NodeStatus::Unknown,
        ] {
            assert_eq!(
                first(&carried, &with(status)),
                (CheckResult::Matched, vec![1]),
                "{status:?}"
            );
        }
        for status in [NodeStatus::Failed, NodeStatus::TimedOut] {
            assert_eq!(
                first(&carried, &with(status)),
                (CheckResult::FailureHeld, vec![2]),
                "{status:?}"
            );
        }
        // A bounded edge: held while available, exhausted once spent.
        let bounded = pb("  - { from: s, to: o, max_traversals: 1 }\n  - { from: o, to: s }\n");
        assert_eq!(
            first(&bounded, &failed_s()),
            (CheckResult::FailureHeld, vec![])
        );
        let mut spent = failed_s();
        spent.edge_counts.insert(("s".into(), "o".into()), 1);
        assert_eq!(first(&bounded, &spent), (CheckResult::Exhausted, vec![]));
        // An implicit fan-in does not weigh the failure; an explicit join does.
        let implicit = pb("  - { from: s, to: t }\n  - { from: o, to: t }\n");
        assert_eq!(
            first(&implicit, &failed_s()),
            (CheckResult::FailureHeld, vec![])
        );
        let explicit = pb("  - { from: s, to: t, join: all }\n  - { from: o, to: t, join: all }\n");
        assert_eq!(
            first(&explicit, &failed_s()),
            (CheckResult::Matched, vec![1])
        );
    }

    #[test]
    fn re_deriving_after_the_last_allowed_traversal_keeps_the_edge_taken() {
        let yaml = "schema: 2\nid: g\nname: g\nversion: 1.0.0\nnodes:\n  - { id: start, type: start }\n  - { id: s, type: prompt, prompt: s }\n  - { id: a, type: finish, outcome: success }\n  - { id: z, type: finish, outcome: success }\nedges:\n  - { from: start, to: s }\n  - { from: s, to: a, condition: { type: node_status, node: s, equals: success }, max_traversals: 1 }\n  - { from: s, to: z, fallback: true }\n";
        let pb = Playbook::from_yaml(yaml).unwrap();
        let mut s = RunState::default();
        s.nodes.insert("s".into(), NodeStatus::Succeeded);
        // The latest execution of `s` took `s -> a`, spending its only
        // allowance.
        s.edge_counts.insert(("s".into(), "a".into()), 1);
        s.journaled_hops.insert(("s".into(), "a".into()));
        let live = selected_edges(&pb, "s", &s);
        assert_eq!(
            live.iter().map(|e| e.to.as_str()).collect::<Vec<_>>(),
            ["z"]
        );
        let as_run = selected_edges_as_run(&pb, "s", &s);
        assert_eq!(
            as_run.iter().map(|e| e.to.as_str()).collect::<Vec<_>>(),
            ["a"]
        );
        let live_eval = evaluate_live_route(&pb, "s", &s);
        assert_eq!(live_eval.checks[0].result, CheckResult::Exhausted);
        assert_eq!(live_eval.checks[1].result, CheckResult::Matched);
    }
}
