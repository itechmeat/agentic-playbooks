//! The run guard: an older apb refuses to continue a run whose definition
//! uses a feature it would drop.

use apb_engine::event::{Event, read_journal};
use std::fs;

/// `run_guard` is a known, non-checkpoint record of this binary: it round
/// trips, and a journal whose last checkpoint it follows reads without an
/// unknown event. What an older apb does with it is the journal corpus's to
/// check against the real binaries.
#[test]
fn run_guard_round_trips_and_is_no_checkpoint() {
    let line =
        r#"{"seq":4,"ts":5,"type":"run_guard","requires":["approval_binding","person_only"]}"#;
    let e: Event = serde_json::from_str(line).unwrap();
    assert_eq!(serde_json::to_string(&e).unwrap(), line);
    assert!(!e.payload.is_checkpoint());

    let tmp = tempfile::tempdir().unwrap();
    let journal = [
        r#"{"seq":0,"ts":1,"type":"run_started","playbook":"p","version":"1.0.0"}"#,
        r#"{"seq":1,"ts":2,"type":"node_started","node":"a","attempt":1}"#,
        r#"{"seq":2,"ts":3,"type":"node_finished","node":"a","status":"succeeded","attempt":1,"output":"","artifacts":[]}"#,
        r#"{"seq":3,"ts":4,"type":"run_guard","requires":["person_only"]}"#,
        "",
    ]
    .join("\n");
    let dir = tmp.path().join(".apb/runs/r1");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("events.jsonl"), journal).unwrap();
    let journal = read_journal(&dir).unwrap();
    assert!(journal.unknown.is_empty());
    assert_eq!(journal.events.len(), 4);
}

use apb_engine::event::{EventLog, EventPayload, read_all};
use apb_engine::scheduler::{RunOptions, run};
use std::path::PathBuf;

use crate::common::{self, EnvVar};
use crate::deferred_retry_test::{agent, seed};

/// A run directory under a fresh project whose journal is `lines`.
fn journal_dir(lines: &[&str]) -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join(".apb/runs/r1");
    fs::create_dir_all(&dir).unwrap();
    let mut body = lines.join("\n");
    body.push('\n');
    fs::write(dir.join("events.jsonl"), body).unwrap();
    (tmp, dir)
}

const STARTED: &str = r#"{"seq":0,"ts":1,"type":"run_started","playbook":"p","version":"1.0.0"}"#;

fn guard(seq: u64, requires: &[&str]) -> String {
    serde_json::json!({"seq": seq, "ts": 2, "type": "run_guard", "requires": requires}).to_string()
}

/// The `requires` of the run guard right after each checkpoint (`None`
/// where a checkpoint has none), skipping a deferral guard between them.
fn guards_after_checkpoints(events: &[Event]) -> Vec<Option<Vec<String>>> {
    events
        .iter()
        .enumerate()
        .filter(|(_, e)| e.payload.is_checkpoint())
        .map(|(i, _)| {
            events[i + 1..]
                .iter()
                .find(|e| !matches!(e.payload, EventPayload::DeferredRetryGuard { .. }))
                .and_then(|e| match &e.payload {
                    EventPayload::RunGuard { requires } => Some(requires.clone()),
                    _ => None,
                })
        })
        .collect()
}

fn names(v: &[&str]) -> Option<Vec<String>> {
    Some(v.iter().map(|s| s.to_string()).collect())
}

/// A run of a definition using approvals journals its guard right after
/// `run_provenance`, and every checkpoint after it carries the guard in
/// its own write, so the journal never ends on a checkpoint an older apb
/// would continue from.
#[test]
fn a_guarded_definition_journals_its_guard_after_provenance_and_every_checkpoint() {
    let yaml = "schema: 2\nid: gp\nname: gp\nversion: 1.0.0\ndefaults: { profile: main }\nnodes:\n  - { id: start, type: start }\n  - { id: w, type: agent_task, prompt: w }\n  - { id: gate, type: human_review, options: [approve, reject], approves: { results: [w] }, unattended: { decide: approve } }\n  - { id: ship, type: agent_task, prompt: ship, requires_approval: { gate: gate } }\n  - { id: done, type: finish, outcome: success }\n  - { id: no, type: finish, outcome: failure }\nedges:\n  - { from: start, to: w }\n  - { from: w, to: gate }\n  - { from: gate, to: ship, condition: { type: review_status, equals: approve } }\n  - { from: gate, to: no, condition: { type: review_status, equals: reject } }\n  - { from: ship, to: done }\n";
    let _lock = common::env_lock();
    let tmp = tempfile::tempdir().unwrap();
    let cfg = tempfile::tempdir().unwrap();
    let root = tmp.path();
    seed(root, "gp", yaml, &[]);
    let _env = [
        EnvVar::set("APB_AGENT_CMD", agent(root, "0")),
        EnvVar::set("APB_CONFIG_DIR", cfg.path()),
    ];
    let opts = RunOptions {
        unattended: true,
        ..RunOptions::default()
    };
    let res = run(root, "gp", None, opts).unwrap();
    let events = read_all(&root.join(".apb/runs").join(&res.run_id)).unwrap();

    let want = names(&["approval_binding", "required_approval"]);
    let provenance = events
        .iter()
        .position(|e| matches!(e.payload, EventPayload::RunProvenance { .. }))
        .unwrap();
    let EventPayload::RunGuard { requires } = &events[provenance + 1].payload else {
        panic!(
            "no run guard after provenance: {:?}",
            events[provenance + 1]
        );
    };
    assert_eq!(Some(requires.clone()), want);
    let after = guards_after_checkpoints(&events);
    assert!(after.len() >= 4, "{after:?}");
    assert!(after.iter().all(|g| *g == want), "{after:?}");
    assert!(matches!(
        events.last().unwrap().payload,
        EventPayload::RunGuard { .. }
    ));
}

/// Two handles append in turn: each folds what the other wrote, so a
/// checkpoint carries the latest guard, and none once a guard ended it.
#[test]
fn every_handle_follows_the_latest_guard_another_handle_wrote() {
    let (_tmp, dir) = journal_dir(&[STARTED, &guard(1, &["person_only"])]);
    let mut a = EventLog::open(&dir).unwrap();
    let mut b = EventLog::open(&dir).unwrap();
    a.append(EventPayload::node_finished("x", "succeeded", 1, ""))
        .unwrap();
    b.append(EventPayload::node_finished("y", "succeeded", 1, ""))
        .unwrap();
    a.append(EventPayload::RunGuard {
        requires: vec!["person_only".into(), "approval_binding".into()],
    })
    .unwrap();
    b.append(EventPayload::node_finished("z", "succeeded", 1, ""))
        .unwrap();
    b.append(EventPayload::RunGuard { requires: vec![] })
        .unwrap();
    a.append(EventPayload::node_finished("w", "succeeded", 1, ""))
        .unwrap();
    let events = read_all(&dir).unwrap();
    assert_eq!(
        guards_after_checkpoints(&events),
        [
            names(&["person_only"]),
            names(&["person_only"]),
            names(&["person_only", "approval_binding"]),
            None,
        ]
    );
    let seqs: Vec<u64> = events.iter().map(|e| e.seq).collect();
    assert_eq!(seqs, (0..seqs.len() as u64).collect::<Vec<_>>());
}

/// With a deferral open, the checkpoint, its deferral guard and the run
/// guard are three lines with consecutive seqs, in that order.
#[test]
fn the_run_guard_follows_the_deferral_guard_of_the_same_checkpoint() {
    let deferred = r#"{"seq":2,"ts":3,"type":"retry_deferred","node":"a","after_attempt":1,"retry":1,"binding":"main","delay_ms":1000}"#;
    let (_tmp, dir) = journal_dir(&[STARTED, &guard(1, &["person_only"]), deferred]);
    let mut log = EventLog::open(&dir).unwrap();
    log.append(EventPayload::node_finished("b", "succeeded", 1, ""))
        .unwrap();
    let raw = fs::read_to_string(dir.join("events.jsonl")).unwrap();
    let tail: Vec<serde_json::Value> = raw
        .lines()
        .skip(3)
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let shape: Vec<(u64, &str)> = tail
        .iter()
        .map(|v| (v["seq"].as_u64().unwrap(), v["type"].as_str().unwrap()))
        .collect();
    assert_eq!(
        shape,
        [
            (3, "node_finished"),
            (4, "deferred_retry_guard"),
            (5, "run_guard")
        ]
    );
    assert_eq!(tail[2]["requires"], serde_json::json!(["person_only"]));
}

fn refuses_as_newer(err: impl std::fmt::Display) {
    let msg = err.to_string();
    assert!(msg.contains("newer apb"), "{msg}");
}

/// A guard naming a feature this binary does not know (a newer apb's)
/// refuses every reader that continues the run and every writer, while
/// stopping the run goes through.
#[test]
fn a_guard_naming_an_unknown_feature_refuses_all_but_stop() {
    let finished = r#"{"seq":1,"ts":2,"type":"node_finished","node":"a","status":"succeeded","attempt":1,"output":"","artifacts":[]}"#;
    let (tmp, dir) = journal_dir(&[
        STARTED,
        finished,
        &guard(2, &["person_only", "evidence_v2"]),
    ]);
    refuses_as_newer(read_all(&dir).unwrap_err());
    refuses_as_newer(EventLog::open(&dir).err().expect("the open refuses"));
    let journal = read_journal(&dir).unwrap();
    assert_eq!(journal.unknown.len(), 1);
    assert_eq!(journal.unknown[0].seq, 2);

    apb_engine::stop::stop_run(tmp.path(), "r1").unwrap();
    let raw = fs::read_to_string(dir.join("events.jsonl")).unwrap();
    assert!(
        raw.lines().any(|l| l.contains(r#""type":"run_aborted""#)),
        "{raw}"
    );
}

/// A guard whose unknown feature a later checkpoint follows is settled,
/// like any unknown event: the run reads again.
#[test]
fn an_unknown_feature_settled_by_a_later_checkpoint_reads() {
    let finished = r#"{"seq":2,"ts":3,"type":"node_finished","node":"a","status":"succeeded","attempt":1,"output":"","artifacts":[]}"#;
    let (_tmp, dir) = journal_dir(&[STARTED, &guard(1, &["evidence_v2"]), finished]);
    let events = read_all(&dir).unwrap();
    assert_eq!(events.len(), 2);
}

/// A run whose start took a concurrency slot journals `concurrency` in
/// its guard, right after `run_provenance`.
#[test]
fn a_keyed_run_is_guarded_for_concurrency() {
    let yaml = "schema: 2\nid: kp\nname: kp\nversion: 1.0.0\nconcurrency: { on_busy: refuse }\nnodes:\n  - { id: start, type: start }\n  - { id: done, type: finish, outcome: success }\nedges:\n  - { from: start, to: done }\n";
    let _lock = common::env_lock();
    let tmp = tempfile::tempdir().unwrap();
    let cfg = tempfile::tempdir().unwrap();
    let root = tmp.path();
    seed(root, "kp", yaml, &[]);
    let _env = [
        EnvVar::set("APB_AGENT_CMD", agent(root, "0")),
        EnvVar::set("APB_CONFIG_DIR", cfg.path()),
    ];
    let res = run(root, "kp", None, RunOptions::default()).unwrap();
    let events = read_all(&root.join(".apb/runs").join(&res.run_id)).unwrap();
    let provenance = events
        .iter()
        .position(|e| matches!(e.payload, EventPayload::RunProvenance { .. }))
        .unwrap();
    let EventPayload::RunGuard { requires } = &events[provenance + 1].payload else {
        panic!(
            "no run guard after provenance: {:?}",
            events[provenance + 1]
        );
    };
    assert_eq!(names(&["concurrency"]), Some(requires.clone()));
}

/// A child of a keyed playbook takes no slot of its own, so its guard
/// never names `concurrency`, whatever its definition says.
#[test]
fn a_child_of_a_keyed_playbook_is_not_guarded_for_concurrency() {
    let yaml = "schema: 2\nid: kc\nname: kc\nversion: 1.0.0\nconcurrency: { on_busy: refuse }\nnodes:\n  - { id: start, type: start }\n  - { id: done, type: finish, outcome: success }\nedges:\n  - { from: start, to: done }\n";
    let _lock = common::env_lock();
    let tmp = tempfile::tempdir().unwrap();
    let cfg = tempfile::tempdir().unwrap();
    let root = tmp.path();
    seed(root, "kc", yaml, &[]);
    let _env = [
        EnvVar::set("APB_AGENT_CMD", agent(root, "0")),
        EnvVar::set("APB_CONFIG_DIR", cfg.path()),
    ];
    // The parent run the child names: an attended run, as its `run.yaml`
    // records (a child takes its parent's mode from a record that exists).
    let parent_dir = root.join(".apb/runs/kc-parent");
    std::fs::create_dir_all(&parent_dir).unwrap();
    std::fs::write(parent_dir.join("run.yaml"), "unattended: false\n").unwrap();
    let opts = RunOptions {
        parent_run: Some("kc-parent".into()),
        ..RunOptions::default()
    };
    let res = run(root, "kc", None, opts).unwrap();
    let events = read_all(&root.join(".apb/runs").join(&res.run_id)).unwrap();
    let provenance = events
        .iter()
        .position(|e| matches!(e.payload, EventPayload::RunProvenance { .. }))
        .unwrap();
    if let EventPayload::RunGuard { requires } = &events[provenance + 1].payload {
        assert!(
            !requires.contains(&"concurrency".to_string()),
            "a child is not guarded for concurrency: {requires:?}"
        );
    }
}

// --- The run guard `failure_held` (the failure gate rule) ---

const FAILURE_HELD: &str = "failure_held";

/// A gate script that fails, with one unconditional edge to a writer;
/// `{extra}` adds nodes, `{edges}` edges, `{head}` top-level keys.
fn held_gate(id: &str, head: &str, extra: &str, edges: &str) -> String {
    format!(
        "schema: 2\nid: {id}\nname: {id}\nversion: 1.0.0\n{head}nodes:\n  - {{ id: start, type: start }}\n  - {{ id: check, type: script, script: scripts/fail.sh, runner: sh }}\n  - {{ id: write, type: script, script: scripts/ok.sh, runner: sh }}\n{extra}  - {{ id: done, type: finish, outcome: success }}\nedges:\n  - {{ from: start, to: check }}\n  - {{ from: check, to: write }}\n  - {{ from: write, to: done }}\n{edges}"
    )
}

const SCRIPTS: [(&str, &str); 2] = [
    ("fail.sh", "echo 'gate refused'\nexit 1\n"),
    ("ok.sh", "echo ok\n"),
];

/// Runs `id` in a fresh project seeded with `yaml` and the scripts; returns
/// the project and its journal.
fn run_held(id: &str, yaml: &str, opts: RunOptions) -> (tempfile::TempDir, Vec<Event>) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    seed(root, id, yaml, &SCRIPTS);
    let res = run(root, id, None, opts).unwrap();
    let events = read_all(&root.join(".apb/runs").join(&res.run_id)).unwrap();
    (tmp, events)
}

/// The event right after the failed finish of `node`, skipping a deferral
/// guard.
fn after_failed_finish<'a>(events: &'a [Event], node: &str) -> &'a EventPayload {
    let at = events
        .iter()
        .position(|e| {
            matches!(&e.payload,
            EventPayload::NodeFinished { node: n, status, .. }
                if n == node && matches!(status.as_str(), "failed" | "timed_out"))
        })
        .unwrap_or_else(|| panic!("no failed finish of {node}: {events:?}"));
    &events[at + 1..]
        .iter()
        .find(|e| !matches!(e.payload, EventPayload::DeferredRetryGuard { .. }))
        .expect("an event after the finish")
        .payload
}

fn guard_names(p: &EventPayload) -> Option<Vec<String>> {
    match p {
        EventPayload::RunGuard { requires } => Some(requires.clone()),
        _ => None,
    }
}

fn names_failure_held(p: &EventPayload) -> bool {
    matches!(p, EventPayload::RunGuard { requires } if requires.iter().any(|n| n == FAILURE_HELD))
}

#[test]
fn a_held_failure_writes_the_guard_with_its_finish() {
    let (_tmp, events) = run_held("hg", &held_gate("hg", "", "", ""), RunOptions::default());
    assert_eq!(
        guard_names(after_failed_finish(&events, "check")),
        names(&[FAILURE_HELD])
    );
}

#[test]
fn a_failed_batch_member_writes_the_guard_after_its_finish() {
    let yaml = "schema: 2\nid: hb\nname: hb\nversion: 1.0.0\nnodes:\n  - { id: start, type: start }\n  - { id: a, type: script, script: scripts/fail.sh, runner: sh }\n  - { id: b, type: script, script: scripts/ok.sh, runner: sh }\n  - { id: a2, type: script, script: scripts/ok.sh, runner: sh }\n  - { id: done, type: finish, outcome: success }\nedges:\n  - { from: start, to: a }\n  - { from: start, to: b }\n  - { from: a, to: a2 }\n  - { from: a2, to: done }\n  - { from: b, to: done }\n";
    let (_tmp, events) = run_held("hb", yaml, RunOptions::default());
    assert!(
        names_failure_held(after_failed_finish(&events, "a")),
        "{events:?}"
    );
}

#[test]
fn a_failure_routed_by_a_fallback_is_still_guarded() {
    let yaml = held_gate(
        "hf",
        "",
        "  - { id: report, type: script, script: scripts/ok.sh, runner: sh }\n  - { id: lost, type: finish, outcome: failure }\n",
        "  - { from: check, to: report, fallback: true }\n  - { from: report, to: lost }\n",
    );
    let (_tmp, events) = run_held("hf", &yaml, RunOptions::default());
    assert!(names_failure_held(after_failed_finish(&events, "check")));
    assert!(events.iter().any(|e| matches!(&e.payload,
        EventPayload::NodeFinished { node, .. } if node == "report")));
}

#[test]
fn the_guard_keeps_the_names_the_run_already_carries() {
    let yaml = held_gate("hd", "deadline: 45m\n", "", "");
    let (_tmp, events) = run_held("hd", &yaml, RunOptions::default());
    assert_eq!(
        guard_names(after_failed_finish(&events, "check")),
        names(&["deadline", FAILURE_HELD])
    );
}

#[test]
fn a_node_without_an_unconditional_edge_writes_no_guard() {
    let yaml = held_gate("hn", "", "", "").replace(
        "  - { from: check, to: write }\n",
        "  - { from: check, to: write, condition: { type: node_status, node: check, equals: success } }\n",
    );
    let (_tmp, events) = run_held("hn", &yaml, RunOptions::default());
    assert!(
        !events.iter().any(|e| names_failure_held(&e.payload)),
        "{events:?}"
    );
}

#[test]
fn a_session_supervised_run_writes_the_guard_too() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    seed(&root, "hs", &held_gate("hs", "", "", ""), &SCRIPTS);
    let opts = RunOptions {
        mode: apb_engine::run_config::RunMode::Supervised,
        ..RunOptions::default()
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let driver = root.clone();
    std::thread::spawn(move || {
        let _ = tx.send(run(&driver, "hs", None, opts));
    });
    // The failed gate parks the run on its wake; the guard already follows
    // its finish. Then the test ends the run.
    let started = std::time::Instant::now();
    let run_dir = loop {
        let found = fs::read_dir(root.join(".apb/runs")).ok().and_then(|d| {
            d.filter_map(Result::ok)
                .map(|e| e.path())
                .find(|p| p.join("events.jsonl").exists())
        });
        if let Some(dir) = found
            && read_all(&dir)
                .unwrap_or_default()
                .iter()
                .any(|e| matches!(e.payload, EventPayload::WakeRaised { .. }))
        {
            break dir;
        }
        assert!(started.elapsed().as_secs() < 30, "no wake");
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let events = read_all(&run_dir).unwrap();
    assert!(names_failure_held(after_failed_finish(&events, "check")));
    apb_engine::control::post_control(
        &run_dir,
        apb_engine::control::Control::Abort {
            reason: "test".into(),
            by: None,
            graceful: false,
        },
    )
    .unwrap();
    rx.recv_timeout(std::time::Duration::from_secs(30))
        .unwrap()
        .unwrap();
}

#[test]
fn an_unattended_stop_of_a_held_node_writes_the_guard() {
    // An interactive step whose question has no unattended answer: the stop
    // closes its open visit failed (`close_open`).
    let yaml = "schema: 2\nid: hu\nname: hu\nversion: 1.0.0\ndefaults: { profile: main }\nnodes:\n  - { id: start, type: start }\n  - { id: ask, type: agent_task, prompt: QUESTION_OUT, interactive: true }\n  - { id: write, type: agent_task, prompt: write }\n  - { id: done, type: finish, outcome: success }\nedges:\n  - { from: start, to: ask }\n  - { from: ask, to: write }\n  - { from: write, to: done }\n";
    let _lock = common::env_lock();
    let tmp = tempfile::tempdir().unwrap();
    let cfg = tempfile::tempdir().unwrap();
    let root = tmp.path();
    seed(root, "hu", yaml, &[]);
    let _env = [
        EnvVar::set("APB_AGENT_CMD", agent(root, "0")),
        EnvVar::set("APB_CONFIG_DIR", cfg.path()),
    ];
    let opts = RunOptions {
        unattended: true,
        ..RunOptions::default()
    };
    let res = run(root, "hu", None, opts).unwrap();
    let events = read_all(&root.join(".apb/runs").join(&res.run_id)).unwrap();
    assert!(
        names_failure_held(after_failed_finish(&events, "ask")),
        "{events:?}"
    );
}

/// The failed run of [`held_gate`] cut right after `cut` (inclusive).
fn cut_held_run(cut_after: impl Fn(&[Event], usize) -> bool) -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    seed(root, "hc", &held_gate("hc", "", "", ""), &SCRIPTS);
    let res = run(root, "hc", None, RunOptions::default()).unwrap();
    let dir = root.join(".apb/runs").join(&res.run_id);
    let events = read_all(&dir).unwrap();
    let raw = fs::read_to_string(dir.join("events.jsonl")).unwrap();
    let keep = (0..events.len())
        .find(|i| cut_after(&events, *i))
        .expect("a cut point");
    let body: String = raw
        .lines()
        .take(keep + 1)
        .map(|l| format!("{l}\n"))
        .collect();
    fs::write(dir.join("events.jsonl"), body).unwrap();
    (tmp, dir)
}

fn is_failed_check(e: &Event) -> bool {
    matches!(&e.payload, EventPayload::NodeFinished { node, status, .. }
        if node == "check" && status == "failed")
}

#[test]
fn a_cut_right_after_the_failed_finish_still_holds_the_failure() {
    let (tmp, dir) = cut_held_run(|ev, i| is_failed_check(&ev[i]));
    let events = read_all(&dir).unwrap();
    assert!(!events.iter().any(|e| names_failure_held(&e.payload)));
    let run_id = dir.file_name().unwrap().to_string_lossy().into_owned();
    // This build holds the failure by its routing rule, guard line or not:
    // a plain resume finds no successor and runs nothing after the gate.
    let resumed = apb_engine::scheduler::resume(tmp.path(), &run_id, None);
    assert!(resumed.is_err(), "{resumed:?}");
    let after = read_all(&dir).unwrap();
    assert!(
        !after.iter().any(|e| matches!(&e.payload,
            EventPayload::NodeStarted { node, .. } if node == "write")),
        "{after:?}"
    );
}

#[test]
fn a_cut_after_the_guard_line_names_failure_held() {
    let (_tmp, dir) = cut_held_run(|ev, i| {
        i > 0 && is_failed_check(&ev[i - 1]) && names_failure_held(&ev[i].payload)
    });
    let events = read_all(&dir).unwrap();
    let latest = events.iter().rev().find_map(|e| match &e.payload {
        EventPayload::RunGuard { requires } => Some(requires.clone()),
        _ => None,
    });
    assert_eq!(latest, names(&[FAILURE_HELD]));
    // The reader an older apb uses refuses a guard naming a feature it does
    // not know: the same journal with the name replaced by one this binary
    // does not know either.
    let raw = fs::read_to_string(dir.join("events.jsonl"))
        .unwrap()
        .replace(FAILURE_HELD, "failure_held_v2");
    fs::write(dir.join("events.jsonl"), raw).unwrap();
    refuses_as_newer(read_all(&dir).unwrap_err());
}
