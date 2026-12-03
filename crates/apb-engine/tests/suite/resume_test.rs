use apb_core::registry::init_project;
use apb_engine::error::EngineError;
use apb_engine::event::{Event, EventLog, EventPayload, read_all};
use apb_engine::scheduler::{
    ResumeReason, RunOptions, StartMode, list_runs, plan_resume, resume, run,
};
use apb_engine::state::{NodeStatus, RunState, RunStatus};
use std::fs;
use std::path::Path;

const PLAYBOOK: &str = r#"
schema: 1
id: lin
name: Lin
version: 1.0.0
nodes:
  - { id: start, type: start }
  - { id: a, type: prompt, prompt: "x" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: a }
  - { from: a, to: done }
"#;

fn seed(root: &std::path::Path) {
    init_project(root).unwrap();
    let vdir = root.join(".apb/playbooks/lin/1.0.0");
    fs::create_dir_all(&vdir).unwrap();
    fs::write(vdir.join("playbook.yaml"), PLAYBOOK).unwrap();
    fs::write(root.join(".apb/playbooks/lin/current"), "1.0.0").unwrap();
}

/// A playbook that ends in a failure `finish` node (`bad`) with no outgoing
/// edge: a real run terminates failed at a node that has no successor, which is
/// exactly the shape an `After`-mode resume must refuse.
const FAIL_PLAYBOOK: &str = r#"
schema: 1
id: fail
name: Fail
version: 1.0.0
nodes:
  - { id: start, type: start }
  - { id: a, type: prompt, prompt: "x" }
  - { id: bad, type: finish, outcome: failure }
edges:
  - { from: start, to: a }
  - { from: a, to: bad }
"#;

fn seed_named(root: &std::path::Path, id: &str, yaml: &str) {
    init_project(root).unwrap();
    let vdir = root.join(".apb/playbooks").join(id).join("1.0.0");
    fs::create_dir_all(&vdir).unwrap();
    fs::write(vdir.join("playbook.yaml"), yaml).unwrap();
    fs::write(
        root.join(".apb/playbooks").join(id).join("current"),
        "1.0.0",
    )
    .unwrap();
}

fn count_events<F: Fn(&EventPayload) -> bool>(root: &Path, run_id: &str, pred: F) -> usize {
    let events = read_all(&root.join(".apb/runs").join(run_id)).unwrap();
    events.iter().filter(|e| pred(&e.payload)).count()
}

#[test]
fn lists_runs_after_a_run() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());
    let res = run(dir.path(), "lin", None, RunOptions::default()).unwrap();
    let runs = list_runs(dir.path()).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].run_id, res.run_id);
    assert_eq!(runs[0].playbook, "lin");
    assert_eq!(runs[0].status, "succeeded");
}

#[test]
fn resume_from_node_reaches_finish() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());
    let res = run(dir.path(), "lin", None, RunOptions::default()).unwrap();
    // a repeat pass from node `a` finishes with success (the version snapshot lives inside the run)
    let again = resume(dir.path(), &res.run_id, Some("a")).unwrap();
    assert_eq!(again.run_id, res.run_id);
    assert_eq!(again.outcome, RunStatus::Succeeded);
}

// --- Task 3 resume-rework helpers ---

/// Writes a hand-built journal to `.apb/runs/<run_id>/events.jsonl` via the
/// real `EventLog`, so `plan_resume` can fold a specific crash shape.
fn write_journal(root: &Path, run_id: &str, payloads: Vec<EventPayload>) {
    let dir = root.join(".apb/runs").join(run_id);
    let mut log = EventLog::create(&dir).unwrap();
    for p in payloads {
        log.append(p).unwrap();
    }
}

/// Rewrites a real run's journal to keep only the events up to AND including the
/// first one whose payload matches `pred` - simulating a crash that cut the run
/// short at that point. Leaves the rest of the run dir (playbook.yaml, config,
/// manifest) intact so `resume` can drive again.
fn keep_journal_through<F: Fn(&EventPayload) -> bool>(root: &Path, run_id: &str, pred: F) {
    let dir = root.join(".apb/runs").join(run_id);
    let events = read_all(&dir).unwrap();
    let cut = events
        .iter()
        .position(|e| pred(&e.payload))
        .expect("no matching event to truncate at");
    let mut buf = String::new();
    for e in &events[..=cut] {
        buf.push_str(&serde_json::to_string(e).unwrap());
        buf.push('\n');
    }
    fs::write(dir.join("events.jsonl"), buf).unwrap();
}

fn attempt_started(node: &str) -> EventPayload {
    EventPayload::AttemptStarted {
        item: None,
        node: node.into(),
        attempt: 1,
        agent: "claude-code".into(),
        soul_delivery: None,
        skills_mode: None,
        pid: Some(4242),
        spawn_ms: None,
        model: None,
        workdir: None,
        transcript: None,
        token: None,
        isolation: None,
        exec: None,
        cloud: None,
    }
}

fn node_finished(node: &str, status: &str) -> EventPayload {
    EventPayload::node_finished(node, status, 1, String::new())
}

fn run_started() -> EventPayload {
    EventPayload::RunStarted {
        playbook: "lin".into(),
        version: "1.0.0".into(),
        definition: None,
        external_data: false,
    }
}

/// (a) A single interrupted node (journal ends with its `node_started`, no
/// `node_finished`) resumes at that node, `InterruptedRestart` / `Rerun`.
#[test]
fn resume_plan_interrupted_node_restarts() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());
    write_journal(
        dir.path(),
        "r-a",
        vec![
            run_started(),
            node_finished("start", "succeeded"),
            EventPayload::NodeStarted {
                node: "a".into(),
                attempt: 1,
            },
        ],
    );
    let d = plan_resume(dir.path(), "r-a", None).unwrap();
    assert_eq!(d.start_node, "a");
    assert_eq!(d.mode, StartMode::Rerun);
    assert_eq!(d.reason, ResumeReason::InterruptedRestart);
}

/// (b) A journal ending in `node_finished` for X resumes at X's successor
/// without re-executing X (exactly one `node_finished` for X survives), reason
/// `AdvancePastFinished` / `After`.
#[test]
fn resume_advance_past_finished_does_not_rerun() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());
    let res = run(dir.path(), "lin", None, RunOptions::default()).unwrap();
    // Cut the journal right after node `a` finished - `done` never ran.
    keep_journal_through(
        dir.path(),
        &res.run_id,
        |p| matches!(p, EventPayload::NodeFinished { node, .. } if node == "a"),
    );

    let d = plan_resume(dir.path(), &res.run_id, None).unwrap();
    assert_eq!(d.start_node, "a");
    assert_eq!(d.mode, StartMode::After);
    assert_eq!(d.reason, ResumeReason::AdvancePastFinished);

    let again = resume(dir.path(), &res.run_id, None).unwrap();
    assert_eq!(again.outcome, RunStatus::Succeeded);

    // `a` was NOT re-executed: exactly one node_finished for it in the end.
    let events = read_all(&dir.path().join(".apb/runs").join(&res.run_id)).unwrap();
    let a_finishes = events
        .iter()
        .filter(|e| matches!(&e.payload, EventPayload::NodeFinished { node, .. } if node == "a"))
        .count();
    assert_eq!(a_finishes, 1, "node `a` must not be re-executed on resume");
}

/// (c) Two or more interrupted nodes resume from `last_node`, reason
/// `ParallelFallback` / `Rerun` (today's behavior).
#[test]
fn resume_plan_two_interrupted_parallel_fallback() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());
    write_journal(
        dir.path(),
        "r-c",
        vec![
            run_started(),
            node_finished("start", "succeeded"),
            attempt_started("b"),
            attempt_started("c"),
        ],
    );
    let d = plan_resume(dir.path(), "r-c", None).unwrap();
    assert_eq!(d.start_node, "start");
    assert_eq!(d.mode, StartMode::Rerun);
    assert_eq!(d.reason, ResumeReason::ParallelFallback);
}

/// (d) An argument-free resume of a succeeded run errors, mentioning
/// `--from-node`.
#[test]
fn resume_plan_succeeded_needs_from_node() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());
    let res = run(dir.path(), "lin", None, RunOptions::default()).unwrap();
    let err = plan_resume(dir.path(), &res.run_id, None).unwrap_err();
    assert!(
        err.to_string().contains("--from-node"),
        "expected an error mentioning --from-node, got: {err}"
    );
}

/// (e) An explicit `from_node` override works on a failed terminal run, reason
/// `ExplicitFromNode` / `Rerun`.
#[test]
fn resume_plan_failed_from_node_override() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());
    write_journal(
        dir.path(),
        "r-e",
        vec![
            run_started(),
            node_finished("a", "failed"),
            EventPayload::RunFinished {
                outcome: "failed".into(),
            },
        ],
    );
    let d = plan_resume(dir.path(), "r-e", Some("a")).unwrap();
    assert_eq!(d.start_node, "a");
    assert_eq!(d.mode, StartMode::Rerun);
    assert_eq!(d.reason, ResumeReason::ExplicitFromNode);
}

/// (f) After a resume the folded run status is running (via `run_resumed`), not
/// paused: the `run_resumed` marker replaces the old `RunPaused` write.
#[test]
fn resume_folds_to_running_not_paused() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());
    let res = run(dir.path(), "lin", None, RunOptions::default()).unwrap();
    keep_journal_through(
        dir.path(),
        &res.run_id,
        |p| matches!(p, EventPayload::NodeFinished { node, .. } if node == "a"),
    );
    resume(dir.path(), &res.run_id, None).unwrap();

    let events = read_all(&dir.path().join(".apb/runs").join(&res.run_id)).unwrap();
    let resumed = events
        .iter()
        .filter(|e| matches!(e.payload, EventPayload::RunResumed { .. }))
        .count();
    let paused = events
        .iter()
        .filter(|e| matches!(e.payload, EventPayload::RunPaused { .. }))
        .count();
    assert_eq!(resumed, 1, "resume must journal exactly one run_resumed");
    assert_eq!(paused, 0, "resume must not journal a RunPaused marker");

    // Folding the journal through the run_resumed event yields running, not
    // paused - the exact regression the old RunPaused marker caused.
    let cut = events
        .iter()
        .position(|e| matches!(e.payload, EventPayload::RunResumed { .. }))
        .unwrap();
    let prefix: Vec<Event> = events[..=cut].to_vec();
    let state = RunState::fold(&prefix);
    assert_eq!(state.run_status, RunStatus::Running);
}

/// Regression: a no-arg `resume()` of a failed terminal run whose last node has
/// no matching successor edge must be refused (mentioning `--from-node`) AND
/// must NOT journal a `RunResumed` marker. Otherwise the marker lands after the
/// terminal `RunFinished(failed)` and folds the run to running forever, with a
/// fresh marker appended on every retry.
#[test]
fn resume_failed_terminal_no_successor_is_refused_without_journaling() {
    let dir = tempfile::tempdir().unwrap();
    seed_named(dir.path(), "fail", FAIL_PLAYBOOK);
    let res = run(dir.path(), "fail", None, RunOptions::default()).unwrap();
    assert_eq!(res.outcome, RunStatus::Failed);

    let is_resumed = |p: &EventPayload| matches!(p, EventPayload::RunResumed { .. });
    assert_eq!(count_events(dir.path(), &res.run_id, is_resumed), 0);

    let err = resume(dir.path(), &res.run_id, None).unwrap_err();
    assert!(
        err.to_string().contains("--from-node"),
        "refusal must mention --from-node, got: {err}"
    );
    // Retry to prove the refusal never accumulates a marker.
    let _ = resume(dir.path(), &res.run_id, None);

    assert_eq!(
        count_events(dir.path(), &res.run_id, is_resumed),
        0,
        "a refused After-mode resume must not journal RunResumed"
    );
    let state = RunState::fold(&read_all(&dir.path().join(".apb/runs").join(&res.run_id)).unwrap());
    assert_eq!(
        state.run_status,
        RunStatus::Failed,
        "folded status must stay failed, never Running"
    );
}

/// The `RunResumed` event serializes with the exact snake_case wire tag
/// `"type":"run_resumed"` - guards against a `rename_all` regression.
#[test]
fn run_resumed_serializes_with_snake_case_tag() {
    let payload = EventPayload::resumed("a", None, false);
    let json = serde_json::to_string(&payload).unwrap();
    assert!(
        json.contains(r#""type":"run_resumed""#),
        "expected snake_case tag, got: {json}"
    );
}

#[test]
fn resume_traversal_run_id_is_not_found() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());
    // The path-traversal check must fire before the check for the run
    // directory's existence, so a valid run is not required here.
    let err = resume(dir.path(), "../../etc", None).unwrap_err();
    assert!(
        matches!(err, EngineError::NotFound(_)),
        "expected NotFound, got {err:?}"
    );
}

// --- Task 10 (#82): legacy on-disk EdgeTraversed lines still count ---

const RLOOP_PLAYBOOK: &str = r#"
schema: 1
id: rloop
name: RLoop
version: 1.0.0
nodes:
  - { id: start, type: start }
  - { id: check, type: condition, max_loops: 5 }
  - { id: tick, type: prompt, prompt: "tick" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: check }
  - { from: check, to: tick, max_traversals: 1 }
  - { from: tick, to: check }
  - { from: check, to: done, fallback: true }
"#;

/// (b) A journal written before the `uncounted` field existed carries neither
/// it nor `via_policy` on the wire for the ordinary case (both were, and still
/// are, omitted when false). Hand-built via `write_journal` rather than a real
/// run, so the wire shape is exactly the legacy shape by construction, and
/// reading it back exercises serde defaulting, not a Rust literal read
/// straight out of memory. Ends right after the one bounded traversal
/// `check -> tick` is journaled, simulating a crash before `tick` started -
/// an `AdvancePastFinished` resume from `check`.
#[test]
fn a_legacy_journal_still_counts_and_resumes_to_the_same_outcome() {
    let dir = tempfile::tempdir().unwrap();
    let run_id = "r-legacy";
    write_journal(
        dir.path(),
        run_id,
        vec![
            EventPayload::RunStarted {
                playbook: "rloop".into(),
                version: "1.0.0".into(),
                definition: None,
                external_data: false,
            },
            EventPayload::NodeStarted {
                node: "start".into(),
                attempt: 1,
            },
            node_finished("start", "succeeded"),
            EventPayload::EdgeTraversed {
                from: "start".into(),
                to: "check".into(),
                via_policy: false,
                uncounted: true,
                edges: Vec::new(),
            },
            EventPayload::NodeStarted {
                node: "check".into(),
                attempt: 1,
            },
            node_finished("check", "succeeded"),
            EventPayload::EdgeTraversed {
                from: "check".into(),
                to: "tick".into(),
                via_policy: false,
                uncounted: true,
                edges: Vec::new(),
            },
            // The single counted record: `uncounted: false` and
            // `via_policy: false` are both the ordinary case, so
            // `skip_serializing_if` keeps both off the wire - this line reads
            // back byte-for-byte like a journal written before either flag
            // existed.
            EventPayload::EdgeTraversed {
                from: "check".into(),
                to: "tick".into(),
                via_policy: false,
                uncounted: false,
                edges: Vec::new(),
            },
        ],
    );
    let run_dir = dir.path().join(".apb/runs").join(run_id);
    fs::write(run_dir.join("playbook.yaml"), RLOOP_PLAYBOOK).unwrap();

    let raw = fs::read_to_string(run_dir.join("events.jsonl")).unwrap();
    let last_line = raw.lines().last().unwrap();
    assert!(
        !last_line.contains("uncounted") && !last_line.contains("via_policy"),
        "the counted traversal must serialize with neither flag on the wire: {last_line}"
    );

    let events = read_all(&run_dir).unwrap();
    let state = RunState::fold(&events);
    assert_eq!(
        state
            .edge_counts
            .get(&("check".to_string(), "tick".to_string())),
        Some(&1),
        "a legacy-shaped line still counts toward the bounded edge's budget"
    );
    assert!(
        state
            .journaled_hops
            .contains(&("check".to_string(), "tick".to_string())),
        "a legacy-shaped line is still a journaled hop"
    );

    let pb = apb_core::schema::Playbook::from_yaml(RLOOP_PLAYBOOK).unwrap();
    let heads = apb_engine::parallel::pending_heads(&pb, &state);
    // Only `tick`: `check` took its bounded edge, and that edge being spent
    // by the very traversal does not make `check` take its fallback into
    // `done` as well.
    assert_eq!(
        heads,
        vec!["tick".to_string()],
        "pending_heads must rebuild the branch head the traversal names, got: {heads:?}"
    );

    let res = resume(dir.path(), run_id, None).unwrap();
    assert_eq!(
        res.outcome,
        RunStatus::Succeeded,
        "the resume must reach the same concrete outcome as an uninterrupted run"
    );
}

// --- The failure gate rule over a journal an older apb wrote ---

/// A failed `check` with an unconditional edge to `a` and a `fallback` edge
/// to `b`: 1.0.0 carried the failure along the unconditional edge.
const CARRIED_FALLBACK: &str = r#"
schema: 2
id: carried
name: Carried
version: 1.0.0
nodes:
  - { id: start, type: start }
  - { id: check, type: condition }
  - { id: a, type: condition }
  - { id: b, type: condition }
  - { id: done, type: finish, outcome: success }
  - { id: bad, type: finish, outcome: failure }
edges:
  - { from: start, to: check }
  - { from: check, to: a }
  - { from: check, to: b, fallback: true }
  - { from: a, to: done }
  - { from: b, to: bad }
"#;

/// A failed `check` carried into a review gate that waits.
const CARRIED_REVIEW: &str = r#"
schema: 2
id: carried
name: Carried
version: 1.0.0
nodes:
  - { id: start, type: start }
  - { id: check, type: condition }
  - { id: wait_here, type: human_review, options: [approve, reject] }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: check }
  - { from: check, to: wait_here }
  - { from: wait_here, to: done }
"#;

fn hop(from: &str, to: &str) -> EventPayload {
    EventPayload::EdgeTraversed {
        from: from.into(),
        to: to.into(),
        via_policy: false,
        uncounted: true,
        edges: Vec::new(),
    }
}

/// The journal 1.0.0 wrote up to its hop out of the failed `check`.
fn carried_journal(root: &Path, run_id: &str, yaml: &str, to: &str, extra: Vec<EventPayload>) {
    let mut events = vec![
        EventPayload::RunStarted {
            playbook: "carried".into(),
            version: "1.0.0".into(),
            definition: None,
            external_data: false,
        },
        EventPayload::NodeStarted {
            node: "start".into(),
            attempt: 1,
        },
        node_finished("start", "succeeded"),
        hop("start", "check"),
        EventPayload::NodeStarted {
            node: "check".into(),
            attempt: 1,
        },
        EventPayload::node_finished("check", "failed", 1, "gate refused"),
        hop("check", to),
    ];
    events.extend(extra);
    write_journal(root, run_id, events);
    fs::write(
        root.join(".apb/runs").join(run_id).join("playbook.yaml"),
        yaml,
    )
    .unwrap();
}

fn started_nodes(root: &Path, run_id: &str) -> Vec<String> {
    read_all(&root.join(".apb/runs").join(run_id))
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.payload {
            EventPayload::NodeStarted { node, .. } => Some(node),
            _ => None,
        })
        .collect()
}

fn run_errors(root: &Path, run_id: &str) -> Vec<Option<String>> {
    read_all(&root.join(".apb/runs").join(run_id))
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.payload {
            EventPayload::RunError { node, .. } => Some(node),
            _ => None,
        })
        .collect()
}

#[test]
fn an_older_carried_failure_with_a_fallback_resumes_as_journaled() {
    let dir = tempfile::tempdir().unwrap();
    init_project(dir.path()).unwrap();
    let run_id = "r-carried";
    carried_journal(dir.path(), run_id, CARRIED_FALLBACK, "a", Vec::new());
    let res = resume(dir.path(), run_id, None).unwrap();
    let started = started_nodes(dir.path(), run_id);
    assert!(started.contains(&"a".to_string()), "{started:?}");
    assert!(!started.contains(&"b".to_string()), "{started:?}");
    // The end-of-run check still fails a carried failure at a success finish.
    assert_eq!(res.outcome, RunStatus::Failed);
    assert!(run_errors(dir.path(), run_id).contains(&Some("check".to_string())));
}

/// May pass before the failure gate rule: it pins that an older journal's
/// carried failure resumes as journaled.
#[test]
fn an_older_carried_failure_resumes_as_journaled() {
    let dir = tempfile::tempdir().unwrap();
    init_project(dir.path()).unwrap();
    let run_id = "r-carried-review";
    let requested: EventPayload = serde_json::from_value(serde_json::json!({
        "type": "review_requested",
        "node": "wait_here",
        "options": ["approve", "reject"],
    }))
    .unwrap();
    carried_journal(
        dir.path(),
        run_id,
        CARRIED_REVIEW,
        "wait_here",
        vec![requested],
    );
    let run_dir = dir.path().join(".apb/runs").join(run_id);
    apb_engine::review::post_review(
        &run_dir,
        apb_engine::review::ReviewCommand {
            node: "wait_here".into(),
            decision: "approve".into(),
            note: String::new(),
        },
    )
    .unwrap();
    let res = resume(dir.path(), run_id, None).unwrap();
    let events = read_all(&run_dir).unwrap();
    assert!(
        events.iter().any(|e| matches!(&e.payload,
            EventPayload::ReviewDecided { node, .. } if node == "wait_here")),
        "{events:?}"
    );
    assert_eq!(res.outcome, RunStatus::Failed);
    assert!(run_errors(dir.path(), run_id).contains(&Some("check".to_string())));
}

// --- A batch member's failure nothing took, over every resume shape ---

/// Four members out of `start`. `a` fails, and its only edge, to `fix`, is
/// held; `b`, `c` and `d` lead to `done`, which waits for all of them.
const HELD_BATCH: &str = r#"
schema: 2
id: held
name: Held
version: 1.0.0
nodes:
  - { id: start, type: start }
  - { id: a, type: condition }
  - { id: b, type: condition }
  - { id: c, type: condition }
  - { id: d, type: condition }
  - { id: fix, type: condition }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: a }
  - { from: start, to: b }
  - { from: start, to: c }
  - { from: start, to: d }
  - { from: a, to: fix }
  - { from: b, to: done }
  - { from: c, to: done }
  - { from: d, to: done }
  - { from: fix, to: done }
"#;

const MEMBERS: [&str; 4] = ["a", "b", "c", "d"];

/// [`HELD_BATCH`] whose failure policy names `rescue`, which ends at a
/// failure finish.
fn held_batch_with_a_handler() -> String {
    HELD_BATCH
        .replace(
            "nodes:\n",
            "defaults: { on_failure: rescue }\nnodes:\n  \
             - { id: rescue, type: condition }\n  \
             - { id: bad, type: finish, outcome: failure }\n",
        )
        .replace("edges:\n", "edges:\n  - { from: rescue, to: bad }\n")
}

/// How the drive that ran the batch ended before its batch tail.
#[derive(Clone, Copy)]
enum Cut {
    /// The driver died.
    Crash,
    /// A pause that lets running members finish; members it did not let
    /// finish (a quota pause of its own) stay interrupted.
    Pause,
    /// A `--now` pause that interrupted the members still running.
    PauseNow,
}

/// What the resume must do.
enum Then {
    /// It is refused and journals nothing.
    Refused,
    /// Before anything runs, the run ends failed at `a`; `a` is neither run
    /// again nor journaled cancelled.
    StopsAtA,
    /// Before anything runs, `a`'s failure hops to `rescue` once; `rescue`
    /// and the interrupted work named here run, `a` and `fix` never. How
    /// the run ends is then the playbook's routing.
    HandsToRescue(&'static [&'static str]),
    /// A person's move: no failure is owed, `ran` run and `never` do not.
    PersonsMove {
        ran: &'static [&'static str],
        never: &'static [&'static str],
    },
}

struct Shape {
    name: &'static str,
    /// The members' finishes after all four started, in journal order; a
    /// member not named is interrupted.
    finished: &'static [(&'static str, &'static str)],
    cut: Cut,
    handler: bool,
    from_node: Option<&'static str>,
    then: Then,
}

const OK: &str = "succeeded";
const FAILED: &str = "failed";

/// `a` ended last beside two interrupted members: the plan restarts from
/// the last finished node, `a` itself.
const A_LAST_TWO_OPEN: &[(&str, &str)] = &[("d", OK), ("a", FAILED)];
/// `a` beside one interrupted member, `b`: the plan restarts `b`.
const A_BESIDE_ONE_OPEN: &[(&str, &str)] = &[("a", FAILED), ("c", OK), ("d", OK)];
/// `a` beside two interrupted members, `d` ended last: the plan restarts
/// from `d`.
const A_BESIDE_TWO_OPEN: &[(&str, &str)] = &[("a", FAILED), ("d", OK)];
/// Every member ended, `a` last: the plan advances past `a`.
const A_LAST_NONE_OPEN: &[(&str, &str)] = &[("b", OK), ("c", OK), ("d", OK), ("a", FAILED)];
/// Every member ended, `d` last: the plan advances past `d`.
const A_BESIDE_NONE_OPEN: &[(&str, &str)] = &[("a", FAILED), ("b", OK), ("c", OK), ("d", OK)];

const fn shape(
    name: &'static str,
    finished: &'static [(&'static str, &'static str)],
    cut: Cut,
    handler: bool,
    then: Then,
) -> Shape {
    Shape {
        name,
        finished,
        cut,
        handler,
        from_node: None,
        then,
    }
}

const SHAPES: &[Shape] = &[
    // A crash.
    shape(
        "crash: a is current, two open",
        A_LAST_TWO_OPEN,
        Cut::Crash,
        false,
        Then::StopsAtA,
    ),
    shape(
        "crash: a is current, two open, handler",
        A_LAST_TWO_OPEN,
        Cut::Crash,
        true,
        Then::HandsToRescue(&[]),
    ),
    shape(
        "crash: a beside one open",
        A_BESIDE_ONE_OPEN,
        Cut::Crash,
        false,
        Then::StopsAtA,
    ),
    shape(
        "crash: a beside one open, handler",
        A_BESIDE_ONE_OPEN,
        Cut::Crash,
        true,
        Then::HandsToRescue(&["b"]),
    ),
    shape(
        "crash: a beside two open",
        A_BESIDE_TWO_OPEN,
        Cut::Crash,
        false,
        Then::StopsAtA,
    ),
    shape(
        "crash: a beside two open, handler",
        A_BESIDE_TWO_OPEN,
        Cut::Crash,
        true,
        Then::HandsToRescue(&["d"]),
    ),
    shape(
        "crash: a last, none open",
        A_LAST_NONE_OPEN,
        Cut::Crash,
        false,
        Then::Refused,
    ),
    shape(
        "crash: a last, none open, handler",
        A_LAST_NONE_OPEN,
        Cut::Crash,
        true,
        Then::Refused,
    ),
    shape(
        "crash: a beside none open",
        A_BESIDE_NONE_OPEN,
        Cut::Crash,
        false,
        Then::StopsAtA,
    ),
    shape(
        "crash: a beside none open, handler",
        A_BESIDE_NONE_OPEN,
        Cut::Crash,
        true,
        Then::HandsToRescue(&[]),
    ),
    // A pause.
    shape(
        "pause: a is current, two open",
        A_LAST_TWO_OPEN,
        Cut::Pause,
        false,
        Then::StopsAtA,
    ),
    shape(
        "pause: a is current, two open, handler",
        A_LAST_TWO_OPEN,
        Cut::Pause,
        true,
        Then::HandsToRescue(&[]),
    ),
    shape(
        "pause: a beside one open",
        A_BESIDE_ONE_OPEN,
        Cut::Pause,
        false,
        Then::StopsAtA,
    ),
    shape(
        "pause: a beside one open, handler",
        A_BESIDE_ONE_OPEN,
        Cut::Pause,
        true,
        Then::HandsToRescue(&["b"]),
    ),
    shape(
        "pause now: a last, two open",
        A_LAST_TWO_OPEN,
        Cut::PauseNow,
        false,
        Then::StopsAtA,
    ),
    shape(
        "pause now: a last, two open, handler",
        A_LAST_TWO_OPEN,
        Cut::PauseNow,
        true,
        Then::HandsToRescue(&["b"]),
    ),
    shape(
        "pause: a last, none open",
        A_LAST_NONE_OPEN,
        Cut::Pause,
        false,
        Then::StopsAtA,
    ),
    shape(
        "pause: a last, none open, handler",
        A_LAST_NONE_OPEN,
        Cut::Pause,
        true,
        Then::HandsToRescue(&[]),
    ),
    shape(
        "pause: a beside none open",
        A_BESIDE_NONE_OPEN,
        Cut::Pause,
        false,
        Then::StopsAtA,
    ),
    shape(
        "pause: a beside none open, handler",
        A_BESIDE_NONE_OPEN,
        Cut::Pause,
        true,
        Then::HandsToRescue(&[]),
    ),
    // A person's resume naming its start node owes nothing.
    Shape {
        from_node: Some("a"),
        ..shape(
            "crash: from a, two open",
            A_LAST_TWO_OPEN,
            Cut::Crash,
            false,
            Then::PersonsMove {
                ran: &["a", "fix", "b", "c", "done"],
                never: &[],
            },
        )
    },
    Shape {
        from_node: Some("a"),
        ..shape(
            "crash: from a, two open, handler",
            A_LAST_TWO_OPEN,
            Cut::Crash,
            true,
            Then::PersonsMove {
                ran: &["a", "fix"],
                never: &["rescue"],
            },
        )
    },
    Shape {
        from_node: Some("a"),
        ..shape(
            "pause: from a, none open",
            A_LAST_NONE_OPEN,
            Cut::Pause,
            false,
            Then::PersonsMove {
                ran: &["a", "fix", "done"],
                never: &[],
            },
        )
    },
    Shape {
        from_node: Some("b"),
        ..shape(
            "crash: from b, two open",
            A_BESIDE_TWO_OPEN,
            Cut::Crash,
            false,
            Then::PersonsMove {
                ran: &["b"],
                never: &["a", "fix"],
            },
        )
    },
];

fn held_batch_journal(shape: &Shape) -> Vec<EventPayload> {
    let mut events = vec![
        EventPayload::RunStarted {
            playbook: "held".into(),
            version: "1.0.0".into(),
            definition: None,
            external_data: false,
        },
        EventPayload::NodeStarted {
            node: "start".into(),
            attempt: 1,
        },
        node_finished("start", OK),
    ];
    events.extend(MEMBERS.iter().map(|m| hop("start", m)));
    events.extend(MEMBERS.iter().map(|m| EventPayload::NodeStarted {
        node: (*m).into(),
        attempt: 1,
    }));
    events.extend(
        shape
            .finished
            .iter()
            .map(|(node, status)| EventPayload::node_finished(*node, *status, 1, "gate refused")),
    );
    match shape.cut {
        Cut::Crash => {}
        Cut::Pause => events.push(apb_engine::pause::engine_paused("quota")),
        Cut::PauseNow => events.push(EventPayload::RunPaused {
            reason: "operator".into(),
            by: Some(apb_engine::pause::PauseBy::Operator),
            mode: Some(apb_engine::pause::PauseMode::Now),
            until: None,
            keep_lock: false,
        }),
    }
    events
}

/// The nodes that ended other than cancelled in `events`.
fn ran(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match &e.payload {
            EventPayload::NodeFinished { node, status, .. } if status != "cancelled" => {
                Some(node.clone())
            }
            _ => None,
        })
        .collect()
}

/// The invariant: a failure a batch member's finish journaled and nothing
/// took is owed by every drive that starts over the journal without a
/// person naming its start node. Before anything runs, the drive ends the
/// run failed at that node or hands the failure to its handler, and the
/// failed node does not run again, whichever node the resume plan put
/// first. A resume naming its start node is a person's move and owes
/// nothing, so `--from-node a` re-runs `a`.
#[test]
fn a_batch_members_failure_nothing_took_is_settled_in_every_resume_shape() {
    let failed: Vec<&str> = SHAPES
        .iter()
        .filter(|s| std::panic::catch_unwind(|| settle_shape(s)).is_err())
        .map(|s| s.name)
        .collect();
    assert!(failed.is_empty(), "shapes that failed: {failed:?}");
}

fn settle_shape(shape: &Shape) {
    let name = shape.name;
    let dir = tempfile::tempdir().unwrap();
    init_project(dir.path()).unwrap();
    let run_id = "r-held";
    write_journal(dir.path(), run_id, held_batch_journal(shape));
    let run_dir = dir.path().join(".apb/runs").join(run_id);
    let yaml = match shape.handler {
        true => held_batch_with_a_handler(),
        false => HELD_BATCH.to_string(),
    };
    fs::write(run_dir.join("playbook.yaml"), yaml).unwrap();
    let before = read_all(&run_dir).unwrap().len();
    let res = resume(dir.path(), run_id, shape.from_node);
    let events = read_all(&run_dir).unwrap();
    if let Then::Refused = shape.then {
        if let Ok(r) = res {
            panic!("{name}: resumed to {:?}", r.outcome);
        }
        assert_eq!(events.len(), before, "{name}: {events:?}");
        return;
    }
    let outcome = res.unwrap_or_else(|e| panic!("{name}: {e}")).outcome;
    let resumed = events
        .iter()
        .rposition(|e| matches!(e.payload, EventPayload::RunResumed { .. }))
        .unwrap_or_else(|| panic!("{name}: no run_resumed"));
    let tail = &events[resumed..];
    let ran = ran(tail);
    let hop_to_rescue = |e: &Event| {
        matches!(&e.payload, EventPayload::EdgeTraversed { from, to, via_policy: true, .. }
            if from == "a" && to == "rescue")
    };
    let hops = tail.iter().filter(|e| hop_to_rescue(e)).count();
    let errors = run_errors(dir.path(), run_id);
    let a_now = RunState::fold(&events).nodes.get("a").copied();
    match &shape.then {
        Then::Refused => unreachable!(),
        Then::StopsAtA => {
            assert_eq!(outcome, RunStatus::Failed, "{name}");
            assert_eq!(errors, vec![Some("a".to_string())], "{name}");
            assert!(ran.is_empty(), "{name}: {ran:?}");
            assert_eq!(a_now, Some(NodeStatus::Failed), "{name}: {tail:?}");
        }
        Then::HandsToRescue(also) => {
            assert_eq!(hops, 1, "{name}: {tail:?}");
            let hop_at = tail.iter().position(hop_to_rescue).unwrap();
            let first_start = tail
                .iter()
                .position(|e| matches!(e.payload, EventPayload::NodeStarted { .. }));
            assert!(first_start.is_some_and(|s| hop_at < s), "{name}: {tail:?}");
            for n in ["rescue"].iter().chain(also.iter()) {
                assert!(ran.iter().any(|r| r == n), "{name}: {n} in {ran:?}");
            }
            for n in ["a", "fix"] {
                assert!(!ran.iter().any(|r| r == n), "{name}: {n} in {ran:?}");
            }
            assert_eq!(a_now, Some(NodeStatus::Failed), "{name}");
        }
        Then::PersonsMove { ran: must, never } => {
            assert_eq!(hops, 0, "{name}: {tail:?}");
            assert!(!errors.contains(&Some("a".to_string())), "{name}");
            for n in *must {
                assert!(ran.iter().any(|r| r == n), "{name}: {n} in {ran:?}");
            }
            for n in *never {
                assert!(!ran.iter().any(|r| r == n), "{name}: {n} in {ran:?}");
            }
        }
    }
}

/// `x` and `s` run as one batch and loop into each other; `x`'s edge to `s`
/// is held when `x` fails, and `s` goes on to `done` and back to `x`.
const HELD_LOOP: &str = r#"
schema: 2
id: held
name: Held
version: 1.0.0
nodes:
  - { id: start, type: start }
  - { id: x, type: condition }
  - { id: s, type: condition }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: x }
  - { from: start, to: s }
  - { from: x, to: s }
  - { from: s, to: done }
  - { from: s, to: x, max_traversals: 1 }
"#;

/// The batch tail would have stopped the run at `x` before routing `s`; a
/// resume that advances past `s` queues `x` again behind `done`, and the
/// owed failure still stops the run at `x` before anything runs.
#[test]
fn a_failed_member_a_sibling_queues_again_still_stops_the_run() {
    let dir = tempfile::tempdir().unwrap();
    init_project(dir.path()).unwrap();
    let run_id = "r-held-loop";
    let mut events = vec![
        EventPayload::RunStarted {
            playbook: "held".into(),
            version: "1.0.0".into(),
            definition: None,
            external_data: false,
        },
        EventPayload::NodeStarted {
            node: "start".into(),
            attempt: 1,
        },
        node_finished("start", "succeeded"),
        hop("start", "x"),
        hop("start", "s"),
    ];
    for n in ["x", "s"] {
        events.push(EventPayload::NodeStarted {
            node: n.into(),
            attempt: 1,
        });
    }
    events.push(EventPayload::node_finished(
        "x",
        "failed",
        1,
        "gate refused",
    ));
    events.push(node_finished("s", "succeeded"));
    write_journal(dir.path(), run_id, events);
    let run_dir = dir.path().join(".apb/runs").join(run_id);
    fs::write(run_dir.join("playbook.yaml"), HELD_LOOP).unwrap();
    let res = resume(dir.path(), run_id, None).unwrap();
    let events = read_all(&run_dir).unwrap();
    let resumed = events
        .iter()
        .rposition(|e| matches!(e.payload, EventPayload::RunResumed { .. }))
        .unwrap();
    assert!(ran(&events[resumed..]).is_empty(), "{events:?}");
    assert_eq!(res.outcome, RunStatus::Failed);
    assert_eq!(run_errors(dir.path(), run_id), vec![Some("x".to_string())]);
    assert_eq!(
        RunState::fold(&events).nodes.get("x").copied(),
        Some(NodeStatus::Failed)
    );
}
