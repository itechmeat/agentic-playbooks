//! A failed node whose only way on is an unconditional edge (issue #106, and
//! the failure gate rule).
//!
//! An unconditional edge does not carry a failure: a failed node stops the
//! run there, naming the node with its own output as the reason, and the
//! target never runs. A target that weighs the failure (an explicit join, or
//! a node whose own edges route on the failed node, as in the common `lint ->
//! check -> fix` loop) still receives it, and a `fallback` edge or a pair of
//! `node_status` edges routes it on purpose.

use apb_core::registry::init_project;
use apb_engine::event::{Event, EventPayload, read_all};
use apb_engine::scheduler::{RunOptions, run};
use apb_engine::state::RunStatus;
use std::fs;
use std::path::Path;

fn write_pb(root: &Path, id: &str, yaml: &str, scripts: &[(&str, &str)]) {
    let vdir = root.join(".apb/playbooks").join(id).join("1.0.0");
    fs::create_dir_all(vdir.join("scripts")).unwrap();
    fs::write(vdir.join("playbook.yaml"), yaml).unwrap();
    for (name, body) in scripts {
        fs::write(vdir.join("scripts").join(name), body).unwrap();
    }
    fs::write(
        root.join(".apb/playbooks").join(id).join("current"),
        "1.0.0",
    )
    .unwrap();
}

/// Runs `id` and returns its status and the run errors it journaled.
fn run_it(root: &Path, id: &str) -> (RunStatus, Vec<(Option<String>, String)>) {
    let (status, events) = run_events(root, id);
    (status, errors_of(&events))
}

/// Runs `id` and returns its status and its journal.
fn run_events(root: &Path, id: &str) -> (RunStatus, Vec<Event>) {
    let res = run(root, id, None, RunOptions::default()).expect("the run completes");
    let events = read_all(&root.join(".apb/runs").join(&res.run_id)).unwrap();
    (res.outcome, events)
}

fn errors_of(events: &[Event]) -> Vec<(Option<String>, String)> {
    events
        .iter()
        .filter_map(|e| match &e.payload {
            EventPayload::RunError { node, reason } => Some((node.clone(), reason.clone())),
            _ => None,
        })
        .collect()
}

fn started(events: &[Event], node: &str) -> bool {
    events
        .iter()
        .any(|e| matches!(&e.payload, EventPayload::NodeStarted { node: n, .. } if n == node))
}

fn traversed(events: &[Event], from: &str, to: &str) -> bool {
    events.iter().any(|e| {
        matches!(&e.payload, EventPayload::EdgeTraversed { from: f, to: t, .. } if f == from && t == to)
    })
}

const SCRIPT_FAILS: &str = r#"schema: 2
id: scriptfail
name: s
version: 1.0.0
nodes:
  - { id: start, type: start }
  - { id: build, type: script, script: "scripts/build.sh", runner: sh }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: build }
  - { from: build, to: done }
"#;

const PARENT: &str = r#"schema: 2
id: parent
name: p
version: 1.0.0
nodes:
  - { id: start, type: start }
  - { id: delegate, type: playbook, playbook: child }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: delegate }
  - { from: delegate, to: done }
"#;

const CHILD_FAILS: &str = r#"schema: 2
id: child
name: c
version: 1.0.0
nodes:
  - { id: start, type: start }
  - { id: end, type: finish, outcome: failure }
edges:
  - { from: start, to: end }
"#;

/// The failure goes on unconditionally, but the next node routes on it.
const CHECKED: &str = r#"schema: 2
id: checked
name: k
version: 1.0.0
nodes:
  - { id: start, type: start }
  - { id: build, type: script, script: "scripts/build.sh", runner: sh }
  - { id: check, type: condition }
  - { id: report, type: script, script: "scripts/report.sh", runner: sh }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: build }
  - { from: build, to: check }
  - { from: check, to: done, condition: { type: node_status, node: build, equals: success } }
  - { from: check, to: report, condition: { type: node_status, node: build, equals: failure } }
  - { from: report, to: done }
"#;

/// A script that says why it failed on stderr only: the run stops at it
/// with those words as the reason, and the repair object carries them.
#[test]
fn a_failed_script_s_stderr_is_its_reason() {
    let dir = tempfile::tempdir().unwrap();
    init_project(dir.path()).unwrap();
    write_pb(
        dir.path(),
        "scriptfail",
        SCRIPT_FAILS,
        &[(
            "build.sh",
            "echo 'gate check broke: missing config' >&2\nexit 1\n",
        )],
    );
    let res = run(dir.path(), "scriptfail", None, RunOptions::default()).unwrap();
    let run_dir = dir.path().join(".apb/runs").join(&res.run_id);
    let events = read_all(&run_dir).unwrap();
    assert_eq!(res.outcome, RunStatus::Failed);
    assert_eq!(
        errors_of(&events),
        vec![(
            Some("build".to_string()),
            "gate check broke: missing config".to_string()
        )]
    );
    assert!(!started(&events, "done"), "the target never started");
    let view = apb_engine::run_view::RunView::load(&run_dir, &res.run_id).unwrap();
    let redactor = apb_engine::run_redact::RunRedactor::for_run(dir.path(), &run_dir);
    let repair = view.repair(&run_dir, &redactor).unwrap();
    assert_eq!(repair.output, "gate check broke: missing config");
}

#[test]
fn a_failed_child_playbook_carried_on_by_an_unconditional_edge_stops_the_parent() {
    let dir = tempfile::tempdir().unwrap();
    init_project(dir.path()).unwrap();
    write_pb(dir.path(), "parent", PARENT, &[]);
    write_pb(dir.path(), "child", CHILD_FAILS, &[]);
    let (status, events) = run_events(dir.path(), "parent");
    let errors = errors_of(&events);
    assert_eq!(status, RunStatus::Failed, "errors: {errors:?}");
    assert!(
        errors.iter().any(|(n, _)| n.as_deref() == Some("delegate")),
        "the run error names the failed node: {errors:?}"
    );
    assert!(!started(&events, "done"), "the target never started");
}

#[test]
fn a_failure_a_later_condition_routes_on_is_handled() {
    let dir = tempfile::tempdir().unwrap();
    init_project(dir.path()).unwrap();
    write_pb(
        dir.path(),
        "checked",
        CHECKED,
        &[("build.sh", "exit 1\n"), ("report.sh", "echo reported\n")],
    );
    let (status, errors) = run_it(dir.path(), "checked");
    assert_eq!(status, RunStatus::Succeeded, "errors: {errors:?}");
    assert!(errors.is_empty(), "{errors:?}");
}

/// A script gate with one unconditional edge to a step that writes.
const GATE: &str = r#"schema: 2
id: gate
name: g
version: 1.0.0
nodes:
  - { id: start, type: start }
  - { id: check, type: script, script: "scripts/check.sh", runner: sh }
  - { id: write, type: script, script: "scripts/write.sh", runner: sh }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: check }
  - { from: check, to: write }
  - { from: write, to: done }
"#;

const CHECK_FAILS: &str = "echo 'gate refused: the input is empty'\necho 'second line'\nexit 1\n";
const WRITES: &str = "touch written.txt\necho wrote\n";

fn gate_scripts() -> Vec<(&'static str, &'static str)> {
    vec![
        ("check.sh", CHECK_FAILS),
        ("write.sh", WRITES),
        ("report.sh", "echo reported\n"),
        ("other.sh", "echo other\n"),
    ]
}

#[test]
fn a_failed_script_is_not_carried_on_by_an_unconditional_edge() {
    let dir = tempfile::tempdir().unwrap();
    init_project(dir.path()).unwrap();
    write_pb(dir.path(), "gate", GATE, &gate_scripts());
    let (status, events) = run_events(dir.path(), "gate");
    assert_eq!(status, RunStatus::Failed);
    assert!(
        !events.iter().any(|e| matches!(&e.payload,
            EventPayload::EdgeTraversed { from, .. } if from == "check")),
        "no edge out of the gate: {events:?}"
    );
    assert!(!started(&events, "write"), "the writer never started");
    assert!(!dir.path().join("written.txt").exists());
    assert_eq!(
        errors_of(&events),
        vec![(
            Some("check".to_string()),
            "gate refused: the input is empty".to_string()
        )]
    );
    // The run guard `failure_held` follows the run's end.
    let tail: Vec<&EventPayload> = events.iter().rev().take(2).map(|e| &e.payload).collect();
    assert!(
        matches!(tail[1], EventPayload::RunFinished { outcome } if outcome == "failed"),
        "{tail:?}"
    );
    assert!(
        matches!(tail[0], EventPayload::RunGuard { requires } if requires == &["failure_held"]),
        "{tail:?}"
    );
}

#[test]
fn a_fallback_edge_catches_the_failure() {
    let yaml = GATE.replace("id: gate\n", "id: fb\n").replace(
        "  - { id: done, type: finish, outcome: success }\n",
        "  - { id: done, type: finish, outcome: success }\n  - { id: report_failure, type: script, script: \"scripts/report.sh\", runner: sh }\n  - { id: bad, type: finish, outcome: failure }\n",
    ) + "  - { from: check, to: report_failure, fallback: true }\n  - { from: report_failure, to: bad }\n";
    let dir = tempfile::tempdir().unwrap();
    init_project(dir.path()).unwrap();
    write_pb(dir.path(), "fb", &yaml, &gate_scripts());
    let (status, events) = run_events(dir.path(), "fb");
    assert_eq!(status, RunStatus::Failed);
    assert!(traversed(&events, "check", "report_failure"));
    assert!(started(&events, "report_failure"));
    assert!(!started(&events, "write"));
    assert!(!dir.path().join("written.txt").exists());
    assert!(
        errors_of(&events).is_empty(),
        "a routed failure is no anomaly"
    );
}

/// `check` and `other` both feed the explicit join `write`.
const JOINED: &str = r#"schema: 2
id: joined
name: j
version: 1.0.0
nodes:
  - { id: start, type: start }
  - { id: check, type: script, script: "scripts/check.sh", runner: sh }
  - { id: other, type: script, script: "scripts/other.sh", runner: sh }
  - { id: write, type: script, script: "scripts/write.sh", runner: sh }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: check }
  - { from: start, to: other }
  - { from: check, to: write, join: all }
  - { from: other, to: write, join: all }
  - { from: write, to: done }
"#;

#[test]
fn an_explicit_join_still_receives_the_failure() {
    let dir = tempfile::tempdir().unwrap();
    init_project(dir.path()).unwrap();
    write_pb(dir.path(), "joined", JOINED, &gate_scripts());
    let (status, events) = run_events(dir.path(), "joined");
    assert_eq!(status, RunStatus::Failed);
    assert!(
        traversed(&events, "check", "write"),
        "the join edge carries the failure: {events:?}"
    );
    assert!(
        !dir.path().join("written.txt").exists(),
        "the join weighed it"
    );
}

#[test]
fn only_the_weighing_edges_of_a_fan_out_are_taken() {
    let yaml = JOINED.replace("id: joined\n", "id: fan\n").replace(
        "  - { id: done, type: finish, outcome: success }\n",
        "  - { id: done, type: finish, outcome: success }\n  - { id: plain, type: script, script: \"scripts/report.sh\", runner: sh }\n",
    ) + "  - { from: check, to: plain }\n  - { from: plain, to: done }\n";
    let dir = tempfile::tempdir().unwrap();
    init_project(dir.path()).unwrap();
    write_pb(dir.path(), "fan", &yaml, &gate_scripts());
    let (status, events) = run_events(dir.path(), "fan");
    assert_eq!(status, RunStatus::Failed);
    assert!(traversed(&events, "check", "write"));
    assert!(!traversed(&events, "check", "plain"));
    assert!(!started(&events, "plain"));
}

#[test]
fn a_target_that_routes_on_the_failure_still_receives_it() {
    // `look` is no condition node: a script whose own edges read `check`.
    let yaml = r#"schema: 2
id: routes
name: r
version: 1.0.0
nodes:
  - { id: start, type: start }
  - { id: check, type: script, script: "scripts/check.sh", runner: sh }
  - { id: look, type: script, script: "scripts/other.sh", runner: sh }
  - { id: report, type: script, script: "scripts/report.sh", runner: sh }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: check }
  - { from: check, to: look }
  - { from: look, to: done, condition: { type: node_status, node: check, equals: success } }
  - { from: look, to: report, condition: { type: node_status, node: check, equals: failure } }
  - { from: report, to: done }
"#;
    let dir = tempfile::tempdir().unwrap();
    init_project(dir.path()).unwrap();
    write_pb(dir.path(), "routes", yaml, &gate_scripts());
    let (status, events) = run_events(dir.path(), "routes");
    assert!(traversed(&events, "check", "look"));
    assert!(traversed(&events, "look", "report"));
    assert_eq!(status, RunStatus::Succeeded, "{:?}", errors_of(&events));
}

#[test]
fn a_timed_out_node_is_held_the_same_way() {
    let yaml = GATE.replace("id: gate\n", "id: slow\n").replace(
        "runner: sh }\n  - { id: write",
        "runner: sh, timeout_seconds: 1 }\n  - { id: write",
    );
    let dir = tempfile::tempdir().unwrap();
    init_project(dir.path()).unwrap();
    let mut scripts = gate_scripts();
    scripts[0] = ("check.sh", "sleep 5\n");
    write_pb(dir.path(), "slow", &yaml, &scripts);
    let (status, events) = run_events(dir.path(), "slow");
    assert_eq!(status, RunStatus::Failed);
    assert!(events.iter().any(|e| matches!(&e.payload,
        EventPayload::NodeFinished { node, status, .. } if node == "check" && status == "timed_out")));
    assert!(!traversed(&events, "check", "write"));
    assert!(!started(&events, "write"));
}

#[test]
fn the_pair_of_status_edges_carries_the_run_on_purpose() {
    let yaml = GATE.replace("id: gate\n", "id: pair\n").replace(
        "  - { from: check, to: write }\n",
        "  - { from: check, to: write, condition: { type: node_status, node: check, equals: success } }\n  - { from: check, to: write, condition: { type: node_status, node: check, equals: failure } }\n",
    );
    let dir = tempfile::tempdir().unwrap();
    init_project(dir.path()).unwrap();
    write_pb(dir.path(), "pair", &yaml, &gate_scripts());
    let (status, events) = run_events(dir.path(), "pair");
    assert!(traversed(&events, "check", "write"));
    assert!(dir.path().join("written.txt").exists(), "the writer ran");
    // The failure was routed on purpose: the run goes on to its finish.
    assert_eq!(status, RunStatus::Succeeded, "{:?}", errors_of(&events));
}
