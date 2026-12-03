use crate::common;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use apb_core::registry::init_project;
use apb_engine::control::{Control, post_control};
use apb_engine::error::EngineError;
use apb_engine::event::{Event, EventPayload, WakeTrigger, read_all};
use apb_engine::scheduler::{RunMode, RunOptions, RunResult, resume, run};
use apb_engine::state::RunStatus;

// Cargo runs #[test] fns in parallel threads within one process, so tests that
// mutate the shared global env var APB_AGENT_CMD race with each other unless
// serialized. Hold this lock across the entire set_var..run..remove_var span,
// including the whole background-thread + poll + post_control span for the
// threaded scenarios below (see retry_test.rs for the same idiom).

const POLL_DEADLINE: Duration = Duration::from_secs(5);
const POLL_STEP: Duration = Duration::from_millis(20);

/// Polls `f` until it returns Some(..) or the deadline elapses; otherwise panics
/// with a clear message instead of hanging.
fn poll_until<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(v) = f() {
            return v;
        }
        if start.elapsed() > POLL_DEADLINE {
            panic!("timed out after {POLL_DEADLINE:?} waiting for: {what}");
        }
        std::thread::sleep(POLL_STEP);
    }
}

/// Finds the run directory whose run_id starts with `prefix` (the playbook id),
/// appearing under `.apb/runs`. The run_id is generated inside `run()` and is not
/// known to the test in advance, so we detect it once the directory is created.
fn find_run_dir(root: &Path, prefix: &str) -> PathBuf {
    poll_until(
        &format!("run dir with prefix `{prefix}` under .apb/runs"),
        || {
            let runs_dir = root.join(".apb/runs");
            if !runs_dir.is_dir() {
                return None;
            }
            std::fs::read_dir(&runs_dir)
                .ok()?
                .filter_map(|e| e.ok())
                .find(|e| e.file_name().to_string_lossy().starts_with(prefix))
                .map(|e| e.path())
        },
    )
}

fn wait_for_wake(run_dir: &Path) -> Event {
    poll_until("a WakeRaised event in events.jsonl", || {
        read_all(run_dir)
            .ok()?
            .into_iter()
            .find(|e| matches!(e.payload, EventPayload::WakeRaised { .. }))
    })
}

/// Runs `run(...)` in a separate thread and returns a channel with the result,
/// so it can be retrieved via `recv_timeout` without risking the test hanging.
fn run_in_background(
    root: PathBuf,
    id: &'static str,
    opts: RunOptions,
) -> mpsc::Receiver<Result<RunResult, EngineError>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let res = run(&root, id, None, opts);
        let _ = tx.send(res);
    });
    rx
}

fn recv_result(
    rx: &mpsc::Receiver<Result<RunResult, EngineError>>,
) -> Result<RunResult, EngineError> {
    rx.recv_timeout(POLL_DEADLINE).unwrap_or_else(|_| {
        panic!("background drive thread did not finish within {POLL_DEADLINE:?}")
    })
}

// A stub that always fails - as in retry_test.rs::always_fail_agent.
fn always_fail_agent(dir: &Path) -> String {
    let path = dir.join("always_fail.sh");
    fs::write(&path, "#!/bin/sh\necho boom 1>&2\nexit 1\n").unwrap();
    set_executable(&path);
    path.to_string_lossy().to_string()
}

// Stub: fails on the first invocation, leaves a marker file, succeeds on all following ones.
// The same trick as in retry_test.rs::flaky_agent, just naming the marker differently
// so it's not confused with the internal retry/fallback engine's execution.
fn flaky_agent(dir: &Path) -> String {
    let marker = dir.join("sup_flaky.marker");
    let path = dir.join("sup_flaky.sh");
    let body = format!(
        "#!/bin/sh\nif [ -f '{m}' ]; then echo ok; exit 0; else touch '{m}'; echo firstfail 1>&2; exit 1; fi\n",
        m = marker.display()
    );
    fs::write(&path, body).unwrap();
    set_executable(&path);
    path.to_string_lossy().to_string()
}

fn set_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut p = fs::metadata(path).unwrap().permissions();
    p.set_mode(0o755);
    fs::set_permissions(path, p).unwrap();
}

fn seed(root: &Path, id: &str, yaml: &str) {
    init_project(root).unwrap();
    let vdir = root.join(".apb/playbooks").join(id).join("1.0.0");
    fs::create_dir_all(&vdir).unwrap();
    fs::write(vdir.join("playbook.yaml"), yaml).unwrap();
    fs::write(
        root.join(".apb/playbooks").join(id).join("current"),
        "1.0.0",
    )
    .unwrap();
    common::seed_main(root);
}

// The only unconditional edge `work -> done`: in supervised mode a node failure
// does not go into next_node, but raises wake and waits for a command, so a fallback edge
// is not needed here (unlike the autonomous tests in retry_test.rs).
const WF_SUPERVISED: &str = r#"
schema: 1
id: supflow
name: Supervised
version: 1.0.0
defaults:
  profile: main
nodes:
  - { id: start, type: start }
  - { id: work, type: agent_task, prompt: "do" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: work }
  - { from: work, to: done }
"#;

// Scenario 1: Supervised + a failing agent_task, no command pre-seeded.
// drive raises WakeRaised and waits; the test posts Abort from the main thread,
// the run must end Aborted, and events must contain WakeRaised{node_failed}.
#[test]
fn supervised_wake_without_command_then_abort() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path(), "supflow1", WF_SUPERVISED);

    let prog = always_fail_agent(dir.path());
    let _env = common::env_lock();
    unsafe {
        std::env::set_var("APB_AGENT_CMD", &prog);
    }

    let opts = RunOptions {
        mode: RunMode::Supervised,
        ..Default::default()
    };
    let rx = run_in_background(dir.path().to_path_buf(), "supflow1", opts);

    let run_dir = find_run_dir(dir.path(), "supflow1-");
    let wake = wait_for_wake(&run_dir);
    match &wake.payload {
        EventPayload::WakeRaised { trigger, .. } => {
            assert_eq!(
                *trigger,
                WakeTrigger::NodeFailed,
                "expected node_failed trigger, got {trigger:?}"
            );
        }
        other => panic!("expected WakeRaised, got {other:?}"),
    }

    post_control(
        &run_dir,
        Control::Abort {
            reason: "test abort".into(),
            by: None,
            graceful: false,
        },
    )
    .unwrap();

    let res = recv_result(&rx).unwrap();
    unsafe {
        std::env::remove_var("APB_AGENT_CMD");
    }
    drop(_env);

    assert_eq!(
        res.outcome,
        RunStatus::Aborted,
        "expected run aborted after supervisor Abort command"
    );
    let events = read_all(&run_dir).unwrap();
    assert!(
        events.iter().any(|e| matches!(
            &e.payload,
            EventPayload::WakeRaised {
                trigger: WakeTrigger::NodeFailed,
                ..
            }
        )),
        "expected a WakeRaised{{node_failed}} event in the log"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(&e.payload, EventPayload::RunAborted { .. })),
        "expected a RunAborted event in the log"
    );
}

// Scenario 2: Supervised + an agent that fails on the first invocation and succeeds on the second.
// After wake, the supervisor sends Retry{node: work}; drive must restart the node,
// this time the stub returns success, and the run reaches finish.
#[test]
fn supervised_retry_recovers_after_wake() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path(), "supflow2", WF_SUPERVISED);

    let prog = flaky_agent(dir.path());
    let _env = common::env_lock();
    unsafe {
        std::env::set_var("APB_AGENT_CMD", &prog);
    }

    let opts = RunOptions {
        mode: RunMode::Supervised,
        ..Default::default()
    };
    let rx = run_in_background(dir.path().to_path_buf(), "supflow2", opts);

    let run_dir = find_run_dir(dir.path(), "supflow2-");
    wait_for_wake(&run_dir);

    post_control(
        &run_dir,
        Control::Retry {
            node: "work".into(),
            prompt_override: None,
        },
    )
    .unwrap();

    let res = recv_result(&rx).unwrap();
    unsafe {
        std::env::remove_var("APB_AGENT_CMD");
    }
    drop(_env);

    assert_eq!(
        res.outcome,
        RunStatus::Succeeded,
        "retry after wake must let the run reach the finish node"
    );
    let events = read_all(&run_dir).unwrap();
    assert!(events.iter().any(|e| matches!(&e.payload, EventPayload::SupervisorAction { action, .. } if action == "node_retry")),
        "expected a SupervisorAction{{action: node_retry}} event in the log");
}

// Scenario 2b: a supervised FAN-OUT. Both branches are batched (spec 1.3), and
// the failing one raises its wake only after the whole batch has completed; a
// posted Retry then recovers exactly as it does after a sequential node.
const WF_SUPERVISED_DIAMOND: &str = r#"
schema: 1
id: supdia
name: Supervised diamond
version: 1.0.0
defaults:
  profile: main
nodes:
  - { id: start, type: start }
  - { id: a, type: agent_task, prompt: "branch a steady" }
  - { id: b, type: agent_task, prompt: "branch b flaky" }
  - { id: j, type: prompt, prompt: "joined" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: a }
  - { from: start, to: b }
  - { from: a, to: j, join: all }
  - { from: b, to: j, join: all }
  - { from: j, to: done }
"#;

/// One stub for both branches: the adapter passes `-p <prompt> --model <model>`,
/// so the last argument is the prompt and the branch is told apart by its text. The flaky
/// branch fails once (marker file) and succeeds afterwards.
fn branch_agent(dir: &Path) -> String {
    let marker = dir.join("branch_b.marker");
    let path = dir.join("branch_agent.sh");
    let body = format!(
        "#!/bin/sh\nfor last; do :; done\ncase \"$last\" in\n  *flaky*)\n    if [ -f '{m}' ]; then echo ok; exit 0; fi\n    touch '{m}'\n    echo 'branch b boom' 1>&2\n    exit 1\n    ;;\nesac\necho ok\n",
        m = marker.display()
    );
    fs::write(&path, body).unwrap();
    set_executable(&path);
    path.to_string_lossy().to_string()
}

fn index_of(events: &[Event], what: &str, pred: impl Fn(&EventPayload) -> bool) -> usize {
    events
        .iter()
        .position(|e| pred(&e.payload))
        .unwrap_or_else(|| panic!("expected a {what} event in the log"))
}

fn node_started_at(events: &[Event], node: &str) -> usize {
    index_of(
        events,
        &format!("node_started for {node}"),
        |p| matches!(p, EventPayload::NodeStarted { node: n, .. } if n == node),
    )
}

fn node_finished_at(events: &[Event], node: &str) -> usize {
    index_of(
        events,
        &format!("node_finished for {node}"),
        |p| matches!(p, EventPayload::NodeFinished { node: n, .. } if n == node),
    )
}

#[test]
fn supervised_batch_failure_wakes_after_the_batch_and_retry_recovers() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path(), "supdia", WF_SUPERVISED_DIAMOND);

    let prog = branch_agent(dir.path());
    let _env = common::env_lock();
    unsafe {
        std::env::set_var("APB_AGENT_CMD", &prog);
    }

    let opts = RunOptions {
        mode: RunMode::Supervised,
        ..Default::default()
    };
    let rx = run_in_background(dir.path().to_path_buf(), "supdia", opts);

    let run_dir = find_run_dir(dir.path(), "supdia-");
    let wake = wait_for_wake(&run_dir);
    match &wake.payload {
        EventPayload::WakeRaised { trigger, node, .. } => {
            assert_eq!(*trigger, WakeTrigger::NodeFailed);
            assert_eq!(node, "b", "the wake must name the failed branch");
        }
        other => panic!("expected WakeRaised, got {other:?}"),
    }

    post_control(
        &run_dir,
        Control::Retry {
            node: "b".into(),
            prompt_override: None,
        },
    )
    .unwrap();

    let res = recv_result(&rx).unwrap();
    unsafe {
        std::env::remove_var("APB_AGENT_CMD");
    }
    drop(_env);

    assert_eq!(
        res.outcome,
        RunStatus::Succeeded,
        "a retry of the failed batch branch must let the run reach finish"
    );
    let events = read_all(&run_dir).unwrap();
    // Both branches were in flight together: `b` started before `a` finished.
    assert!(
        node_started_at(&events, "b") < node_finished_at(&events, "a"),
        "a supervised fan-out must batch its branches, not serialize them"
    );
    // The wake belongs to the batch TAIL: it comes after every member finished.
    let wake_at = index_of(&events, "wake_raised", |p| {
        matches!(p, EventPayload::WakeRaised { .. })
    });
    for n in ["a", "b"] {
        assert!(
            node_finished_at(&events, n) < wake_at,
            "the wake must be raised only after batch member {n} finished"
        );
    }
    // The retry re-ran only the failed branch, and the join then executed.
    let started_b = events
        .iter()
        .filter(|e| matches!(&e.payload, EventPayload::NodeStarted { node, .. } if node == "b"))
        .count();
    assert_eq!(started_b, 2, "branch b must run again after the retry");
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(&e.payload, EventPayload::NodeStarted { node, .. } if node == "a"))
            .count(),
        1,
        "branch a must not be re-executed by the retry of b"
    );
    node_finished_at(&events, "j");
}

// Scenario 2b': the retried branch reaches the implicit join `j` only through
// `b2`, and only on success. Weighed against the fold that still reads `b`
// failed, `b2` is dead and `j` would start together with the retry (issue
// #203); the revived view makes `j` wait for `b2`.
const WF_SUPERVISED_REVIVED_JOIN: &str = r#"
schema: 1
id: suprev
name: Supervised revived join
version: 1.0.0
defaults:
  profile: main
nodes:
  - { id: start, type: start }
  - { id: a, type: agent_task, prompt: "branch a steady" }
  - { id: b, type: agent_task, prompt: "branch b flaky" }
  - { id: b2, type: prompt, prompt: "after b" }
  - { id: j, type: prompt, prompt: "joined" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: a }
  - { from: start, to: b }
  - { from: a, to: j }
  - { from: b, to: b2, condition: { type: node_status, node: b, equals: success } }
  - { from: b2, to: j }
  - { from: j, to: done }
"#;

#[test]
fn a_supervisor_retry_of_a_batch_member_revives_the_join_it_feeds() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path(), "suprev", WF_SUPERVISED_REVIVED_JOIN);

    let prog = branch_agent(dir.path());
    let _env = common::env_lock();
    unsafe {
        std::env::set_var("APB_AGENT_CMD", &prog);
    }

    let opts = RunOptions {
        mode: RunMode::Supervised,
        ..Default::default()
    };
    let rx = run_in_background(dir.path().to_path_buf(), "suprev", opts);
    let run_dir = find_run_dir(dir.path(), "suprev-");
    wait_for_wake(&run_dir);
    post_control(
        &run_dir,
        Control::Retry {
            node: "b".into(),
            prompt_override: None,
        },
    )
    .unwrap();
    let res = recv_result(&rx).unwrap();
    unsafe {
        std::env::remove_var("APB_AGENT_CMD");
    }
    drop(_env);

    assert_eq!(res.outcome, RunStatus::Succeeded);
    let events = read_all(&run_dir).unwrap();
    let wake_at = index_of(&events, "wake_raised", |p| {
        matches!(p, EventPayload::WakeRaised { .. })
    });
    let after = &events[wake_at..];
    // `b2` ran after the retried `b`, and `j` only after `b2`.
    assert!(node_finished_at(after, "b") < node_started_at(after, "b2"));
    assert!(
        node_finished_at(after, "b2") < node_started_at(after, "j"),
        "the join started together with the retried branch"
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(&e.payload, EventPayload::NodeStarted { node, .. } if node == "j"))
            .count(),
        1,
        "the join runs once, on the retried branch's delivery"
    );
    // Deliberate: the batch parks before it routes, so the join was never
    // written off. There is no `join_input_dead` to revive, and asserting
    // that none is recorded pins that the revival record is not written for
    // a write-off that never happened. The fix shows as the join waiting,
    // and as the revival of `b`.
    assert_eq!(revivals(&events), ["b"]);
    assert!(!events.iter().any(|e| matches!(
        e.payload,
        EventPayload::JoinInputDead { .. } | EventPayload::JoinInputRevived { .. }
    )));
}

// Scenario 2c: TWO failures in one supervised batch. Each is presented on its
// own, in batch order, and the run only moves on once the supervisor has answered
// both - the contract that replaces per-branch live parking (spec 1.3).
const WF_SUPERVISED_TWO_FAILURES: &str = r#"
schema: 1
id: supdia2
name: Supervised two failures
version: 1.0.0
defaults:
  profile: main
nodes:
  - { id: start, type: start }
  - { id: a, type: agent_task, prompt: "branch a steady" }
  - { id: b1, type: agent_task, prompt: "branch flaky1" }
  - { id: b2, type: agent_task, prompt: "branch flaky2" }
  - { id: j, type: prompt, prompt: "joined" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: a }
  - { from: start, to: b1 }
  - { from: start, to: b2 }
  - { from: a, to: j, join: all }
  - { from: b1, to: j, join: all }
  - { from: b2, to: j, join: all }
  - { from: j, to: done }
"#;

/// Two independently flaky branches (one marker each) plus a steady one.
fn two_flaky_branches_agent(dir: &Path) -> String {
    let path = dir.join("two_flaky.sh");
    let body = format!(
        "#!/bin/sh\nfor last; do :; done\ncase \"$last\" in\n\
         \x20 *flaky1*) m='{m1}' ;;\n\
         \x20 *flaky2*) m='{m2}' ;;\n\
         \x20 *) echo ok; exit 0 ;;\n\
         esac\n\
         if [ -f \"$m\" ]; then echo ok; exit 0; fi\n\
         touch \"$m\"\n\
         echo 'first attempt boom' 1>&2\n\
         exit 1\n",
        m1 = dir.join("flaky1.marker").display(),
        m2 = dir.join("flaky2.marker").display(),
    );
    fs::write(&path, body).unwrap();
    set_executable(&path);
    path.to_string_lossy().to_string()
}

/// Waits for a wake that names `node`, so a test can follow the batch-order
/// sequence of wakes instead of only seeing the first one.
fn wait_for_wake_on(run_dir: &Path, node: &'static str) -> Event {
    poll_until(&format!("a WakeRaised event for node {node}"), || {
        read_all(run_dir)
            .ok()?
            .into_iter()
            .find(|e| matches!(&e.payload, EventPayload::WakeRaised { node: n, .. } if n == node))
    })
}

#[test]
fn two_failures_in_one_batch_park_one_at_a_time_in_batch_order() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path(), "supdia2", WF_SUPERVISED_TWO_FAILURES);

    let prog = two_flaky_branches_agent(dir.path());
    let _env = common::env_lock();
    unsafe {
        std::env::set_var("APB_AGENT_CMD", &prog);
    }

    let opts = RunOptions {
        mode: RunMode::Supervised,
        ..Default::default()
    };
    let rx = run_in_background(dir.path().to_path_buf(), "supdia2", opts);
    let run_dir = find_run_dir(dir.path(), "supdia2-");

    // Batch order is `current` then the frontier in edge-declaration order, so
    // b1's wake comes first and b2 is not presented until b1 is answered.
    wait_for_wake_on(&run_dir, "b1");
    assert!(
        !read_all(&run_dir)
            .unwrap()
            .iter()
            .any(|e| matches!(&e.payload, EventPayload::WakeRaised { node, .. } if node == "b2")),
        "only one wake may be outstanding at a time"
    );
    post_control(
        &run_dir,
        Control::Retry {
            node: "b1".into(),
            prompt_override: None,
        },
    )
    .unwrap();

    wait_for_wake_on(&run_dir, "b2");
    post_control(
        &run_dir,
        Control::Retry {
            node: "b2".into(),
            prompt_override: None,
        },
    )
    .unwrap();

    let res = recv_result(&rx).unwrap();
    unsafe {
        std::env::remove_var("APB_AGENT_CMD");
    }
    drop(_env);

    assert_eq!(
        res.outcome,
        RunStatus::Succeeded,
        "both retried branches must reach the barrier and the run must finish"
    );
    let events = read_all(&run_dir).unwrap();
    for n in ["b1", "b2"] {
        assert_eq!(
            events
                .iter()
                .filter(
                    |e| matches!(&e.payload, EventPayload::NodeStarted { node, .. } if node == n)
                )
                .count(),
            2,
            "branch {n} must run once in the batch and once for its retry"
        );
    }
    node_finished_at(&events, "j");
}

// Scenario 2c': two batch members fail; the supervisor continues `b1` at
// `b1x` (a `prompt` node, so it runs on its own, before the retried `b2`) and
// retries `b2`. Both reach the implicit join `j` only on success. Before the
// fold carried the revival, advancing out of `b1x` read `b2` as failed and
// routed away, wrote `b2x` off and started `j` before `b2` re-ran (issue
// #203, review round 2).
const WF_SUPERVISED_CONTINUE_AND_RETRY: &str = r#"
schema: 1
id: supcr
name: Supervised continue and retry
version: 1.0.0
defaults:
  profile: main
nodes:
  - { id: start, type: start }
  - { id: b1, type: agent_task, prompt: "branch flaky1" }
  - { id: b2, type: agent_task, prompt: "branch flaky2" }
  - { id: b1x, type: prompt, prompt: "after b1" }
  - { id: b2x, type: agent_task, prompt: "after b2" }
  - { id: j, type: prompt, prompt: "joined" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: b1 }
  - { from: start, to: b2 }
  - { from: b1, to: b1x, condition: { type: node_status, node: b1, equals: success } }
  - { from: b2, to: b2x, condition: { type: node_status, node: b2, equals: success } }
  - { from: b1x, to: j }
  - { from: b2x, to: j }
  - { from: j, to: done }
"#;

/// Both failed members retried: `b1` becomes `current`, `b2` comes in through
/// the `also` directives, and they run again as one batch whose tail routes
/// both into the join. Not decisive for the batch tail's revived-join
/// re-offer (both branches deliver, so the normal advance offers the join);
/// that re-offer is covered by `scheduler::revive` unit tests.
const WF_SUPERVISED_TWO_RETRIES: &str = r#"
schema: 1
id: suptr
name: Supervised two retries
version: 1.0.0
defaults:
  profile: main
nodes:
  - { id: start, type: start }
  - { id: a, type: agent_task, prompt: "branch a steady" }
  - { id: b1, type: agent_task, prompt: "branch flaky1" }
  - { id: b2, type: agent_task, prompt: "branch flaky2" }
  - { id: b1x, type: agent_task, prompt: "after b1" }
  - { id: b2x, type: agent_task, prompt: "after b2" }
  - { id: j, type: prompt, prompt: "joined" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: a }
  - { from: start, to: b1 }
  - { from: start, to: b2 }
  - { from: a, to: j }
  - { from: b1, to: b1x, condition: { type: node_status, node: b1, equals: success } }
  - { from: b2, to: b2x, condition: { type: node_status, node: b2, equals: success } }
  - { from: b1x, to: j }
  - { from: b2x, to: j }
  - { from: j, to: done }
"#;

/// Drives `id` supervised, answers the wake on `b1` with `first` and the wake
/// on `b2` with a retry, and returns the outcome and the journal.
fn two_failures_answered(id: &'static str, yaml: &str, first: Control) -> (RunStatus, Vec<Event>) {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path(), id, yaml);
    let prog = two_flaky_branches_agent(dir.path());
    let _env = common::env_lock();
    unsafe {
        std::env::set_var("APB_AGENT_CMD", &prog);
    }
    let opts = RunOptions {
        mode: RunMode::Supervised,
        ..Default::default()
    };
    let rx = run_in_background(dir.path().to_path_buf(), id, opts);
    let run_dir = find_run_dir(dir.path(), &format!("{id}-"));
    wait_for_wake_on(&run_dir, "b1");
    post_control(&run_dir, first).unwrap();
    wait_for_wake_on(&run_dir, "b2");
    post_control(
        &run_dir,
        Control::Retry {
            node: "b2".into(),
            prompt_override: None,
        },
    )
    .unwrap();
    let res = recv_result(&rx).unwrap();
    unsafe {
        std::env::remove_var("APB_AGENT_CMD");
    }
    drop(_env);
    (res.outcome, read_all(&run_dir).unwrap())
}

fn last_index_of(events: &[Event], pred: impl Fn(&EventPayload) -> bool) -> usize {
    events
        .iter()
        .rposition(|e| pred(&e.payload))
        .expect("event in the log")
}

fn revivals(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match &e.payload {
            EventPayload::NodesRevived { from_node, .. } => Some(from_node.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_continue_from_does_not_start_the_join_before_the_retried_branch() {
    let (outcome, events) = two_failures_answered(
        "supcr",
        WF_SUPERVISED_CONTINUE_AND_RETRY,
        Control::ContinueFrom { node: "b1x".into() },
    );
    assert_eq!(outcome, RunStatus::Succeeded);
    // `b1x` and what it leads to never ran, so only `b2`'s re-run revives
    // anything.
    assert_eq!(revivals(&events), ["b2"]);
    let b2x_done = last_index_of(
        &events,
        |p| matches!(p, EventPayload::NodeFinished { node, .. } if node == "b2x"),
    );
    assert!(
        b2x_done < node_started_at(&events, "j"),
        "the join started before the retried branch delivered"
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(&e.payload, EventPayload::NodeStarted { node, .. } if node == "j"))
            .count(),
        1
    );
}

#[test]
fn two_retried_batch_members_both_deliver_before_the_join() {
    let (outcome, events) = two_failures_answered(
        "suptr",
        WF_SUPERVISED_TWO_RETRIES,
        Control::Retry {
            node: "b1".into(),
            prompt_override: None,
        },
    );
    assert_eq!(outcome, RunStatus::Succeeded);
    assert_eq!(revivals(&events), ["b1", "b2"]);
    let j_start = node_started_at(&events, "j");
    for n in ["b1x", "b2x"] {
        assert!(
            node_finished_at(&events, n) < j_start,
            "the join started before {n}"
        );
    }
    for n in ["j", "b1x", "b2x"] {
        assert_eq!(
            events
                .iter()
                .filter(
                    |e| matches!(&e.payload, EventPayload::NodeStarted { node, .. } if node == n)
                )
                .count(),
            1,
            "{n} ran more than once"
        );
    }
}

// Scenario 2c'': a SEQUENTIAL park (the failing node runs on its own, the
// sibling `b` waits behind it on the frontier). The supervisor continues at
// `c2`; the join `j2` waits for the pending sibling and runs once. The
// revival the park applies (round 3) must not add a second `j2` run.
const WF_SUPERVISED_SEQUENTIAL_CONTINUE: &str = r#"
schema: 1
id: supseq
name: Supervised sequential continue
version: 1.0.0
defaults:
  profile: main
nodes:
  - { id: start, type: start }
  - { id: s, type: prompt, prompt: "split" }
  - { id: c, type: agent_task, prompt: "branch flaky1" }
  - { id: b, type: prompt, prompt: "sibling" }
  - { id: c2, type: prompt, prompt: "after c" }
  - { id: j2, type: prompt, prompt: "joined" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: s }
  - { from: s, to: c }
  - { from: s, to: b }
  - { from: c, to: c2, condition: { type: node_status, node: c, equals: success } }
  - { from: b, to: j2 }
  - { from: c2, to: j2 }
  - { from: j2, to: done }
"#;

/// Drives `id` supervised and answers the first wake, on `node`, with
/// `directive`; returns the outcome and the journal.
fn one_failure_answered(
    id: &'static str,
    yaml: &str,
    node: &'static str,
    directive: Control,
) -> (RunStatus, Vec<Event>) {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path(), id, yaml);
    let prog = two_flaky_branches_agent(dir.path());
    let _env = common::env_lock();
    unsafe {
        std::env::set_var("APB_AGENT_CMD", &prog);
    }
    let opts = RunOptions {
        mode: RunMode::Supervised,
        ..Default::default()
    };
    let rx = run_in_background(dir.path().to_path_buf(), id, opts);
    let run_dir = find_run_dir(dir.path(), &format!("{id}-"));
    wait_for_wake_on(&run_dir, node);
    post_control(&run_dir, directive).unwrap();
    let res = recv_result(&rx).unwrap();
    unsafe {
        std::env::remove_var("APB_AGENT_CMD");
    }
    drop(_env);
    (res.outcome, read_all(&run_dir).unwrap())
}

fn started_count(events: &[Event], n: &str) -> usize {
    events
        .iter()
        .filter(|e| matches!(&e.payload, EventPayload::NodeStarted { node, .. } if node == n))
        .count()
}

/// The sequential park, answered with a continue-from (nothing it leads to
/// has run, so nothing is revived) and with a retry of `c` (`c` has a
/// result, so its re-run is journaled as a revival). Either way `j2` waits
/// for the pending sibling and runs once. A routing change cannot be
/// observed here: the directed node is the next one the drive runs, so no
/// decision weighs the earlier state in between; the batch and resume tests
/// cover that.
#[test]
fn a_sequential_continue_from_runs_the_join_once_after_the_pending_sibling() {
    for (directive, revived) in [
        (Control::ContinueFrom { node: "c2".into() }, vec![]),
        (
            Control::Retry {
                node: "c".into(),
                prompt_override: None,
            },
            vec!["c"],
        ),
    ] {
        let label = format!("{directive:?}");
        let (outcome, events) =
            one_failure_answered("supseq", WF_SUPERVISED_SEQUENTIAL_CONTINUE, "c", directive);
        assert_eq!(outcome, RunStatus::Succeeded, "{label}");
        assert_eq!(revivals(&events), revived, "{label}");
        let j2 = node_started_at(&events, "j2");
        assert!(node_finished_at(&events, "c2") < j2, "{label}");
        assert!(node_finished_at(&events, "b") < j2, "{label}");
        assert_eq!(started_count(&events, "j2"), 1, "{label}");
    }
}

// Round 4: a supervised failure with its own failure edge (`f -> h`, a
// rollback, say). The supervisor moves the run to `s` instead; `h` is the
// route it decided against and must not run, sequentially or in a batch.
const WF_SUPERVISED_FAILURE_EDGE: &str = r#"
schema: 1
id: supfe
name: Supervised failure edge
version: 1.0.0
defaults:
  profile: main
nodes:
  - { id: start, type: start }
  - { id: f, type: agent_task, prompt: "branch flaky1" }
  - { id: s, type: prompt, prompt: "instead" }
  - { id: h, type: prompt, prompt: "rollback" }
  - { id: done, type: finish, outcome: success }
  - { id: rolled, type: finish, outcome: failure }
edges:
  - { from: start, to: f }
  - { from: f, to: s, condition: { type: node_status, node: f, equals: success } }
  - { from: f, to: h, condition: { type: node_status, node: f, equals: failure } }
  - { from: s, to: done }
  - { from: h, to: rolled }
"#;

const WF_SUPERVISED_FAILURE_EDGE_BATCH: &str = r#"
schema: 1
id: supfb
name: Supervised failure edge in a batch
version: 1.0.0
defaults:
  profile: main
nodes:
  - { id: start, type: start }
  - { id: f, type: agent_task, prompt: "branch flaky1" }
  - { id: g, type: agent_task, prompt: "branch steady" }
  - { id: s, type: prompt, prompt: "instead" }
  - { id: h, type: prompt, prompt: "rollback" }
  - { id: k, type: prompt, prompt: "after g" }
  - { id: done, type: finish, outcome: success }
  - { id: rolled, type: finish, outcome: failure }
edges:
  - { from: start, to: f }
  - { from: start, to: g }
  - { from: f, to: s, condition: { type: node_status, node: f, equals: success } }
  - { from: f, to: h, condition: { type: node_status, node: f, equals: failure } }
  - { from: g, to: k }
  - { from: s, to: done }
  - { from: k, to: done }
  - { from: h, to: rolled }
"#;

#[test]
fn a_continue_from_does_not_take_the_parked_nodes_failure_edge() {
    for (id, yaml) in [
        ("supfe", WF_SUPERVISED_FAILURE_EDGE),
        ("supfb", WF_SUPERVISED_FAILURE_EDGE_BATCH),
    ] {
        let (outcome, events) =
            one_failure_answered(id, yaml, "f", Control::ContinueFrom { node: "s".into() });
        assert_eq!(outcome, RunStatus::Succeeded, "{id}");
        assert_eq!(started_count(&events, "h"), 0, "{id}: the rollback ran");
        assert_eq!(started_count(&events, "s"), 1, "{id}");
    }
}

// Scenario 2d: a join whose input already failed must be FAILED and woken on,
// never executed - even when it is an agent_task sitting next to another ready
// branch, which is the shape the concurrent batch would otherwise swallow
// (review finding I1).
//
// `src` fails, so its success route to `p` is not taken; the supervisor answers
// the wake with the routine "the source is hopeless, keep going" directive
// (Retry on the surviving input). `p` then succeeds, which makes the explicit
// `all` join `j` ReadyFailure and pushes it into the frontier next to `k` - two
// batchable-looking heads, one of them doomed.
const WF_SUPERVISED_DOOMED_JOIN: &str = r#"
schema: 1
id: supjoin
name: Supervised doomed join
version: 1.0.0
defaults:
  profile: main
nodes:
  - { id: start, type: start }
  - { id: src, type: agent_task, prompt: "fail-me source" }
  - { id: p, type: agent_task, prompt: "surviving input" }
  - { id: j, type: agent_task, prompt: "the doomed join" }
  - { id: k, type: agent_task, prompt: "sibling head" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: src }
  - { from: src, to: p, condition: { type: node_status, node: src, equals: success } }
  - { from: src, to: j, condition: { type: node_status, node: src, equals: failure }, join: all }
  - { from: p, to: j, join: all }
  - { from: p, to: k }
  - { from: j, to: done }
  - { from: k, to: done }
"#;

/// A stub that fails whenever the prompt asks it to and succeeds otherwise.
fn fail_on_demand_agent(dir: &Path) -> String {
    let path = dir.join("fail_on_demand.sh");
    fs::write(
        &path,
        "#!/bin/sh\nfor last; do :; done\ncase \"$last\" in *fail-me*) echo 'boom' 1>&2; exit 1 ;; esac\necho ok\n",
    )
    .unwrap();
    set_executable(&path);
    path.to_string_lossy().to_string()
}

/// Sets `APB_AGENT_CMD` and restores the previous value on EVERY exit path,
/// including a panicking assertion - the bare `remove_var` at the end of the
/// older tests in this file does not run on unwind and would leak the stub into
/// the next test. Declare it after the `env_lock` guard so the restore happens
/// while the lock is still held.
struct AgentCmdGuard(Option<std::ffi::OsString>);

impl AgentCmdGuard {
    fn set(prog: &str) -> Self {
        let prev = std::env::var_os("APB_AGENT_CMD");
        unsafe {
            std::env::set_var("APB_AGENT_CMD", prog);
        }
        AgentCmdGuard(prev)
    }
}

impl Drop for AgentCmdGuard {
    fn drop(&mut self) {
        match self.0.take() {
            Some(v) => unsafe { std::env::set_var("APB_AGENT_CMD", v) },
            None => unsafe { std::env::remove_var("APB_AGENT_CMD") },
        }
    }
}

#[test]
fn a_doomed_join_is_failed_and_woken_on_instead_of_being_batch_executed() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path(), "supjoin", WF_SUPERVISED_DOOMED_JOIN);

    let prog = fail_on_demand_agent(dir.path());
    let _env = common::env_lock();
    let _agent = AgentCmdGuard::set(&prog);

    let opts = RunOptions {
        mode: RunMode::Supervised,
        ..Default::default()
    };
    let rx = run_in_background(dir.path().to_path_buf(), "supjoin", opts);
    let run_dir = find_run_dir(dir.path(), "supjoin-");

    // The source failed; keep going with the surviving input instead of retrying it.
    wait_for_wake_on(&run_dir, "src");
    post_control(
        &run_dir,
        Control::Retry {
            node: "p".into(),
            prompt_override: None,
        },
    )
    .unwrap();

    // The join is now doomed. It must raise its OWN wake rather than run.
    let wake = wait_for_wake_on(&run_dir, "j");
    match &wake.payload {
        EventPayload::WakeRaised {
            trigger, detail, ..
        } => {
            assert_eq!(*trigger, WakeTrigger::NodeFailed);
            assert!(
                detail.contains("join"),
                "the wake must carry the join verdict, got {detail:?}"
            );
        }
        other => panic!("expected WakeRaised, got {other:?}"),
    }

    post_control(
        &run_dir,
        Control::Abort {
            reason: "join is unrecoverable".into(),
            by: None,
            graceful: false,
        },
    )
    .unwrap();
    let res = recv_result(&rx).unwrap();
    assert_eq!(res.outcome, RunStatus::Aborted);

    let events = read_all(&run_dir).unwrap();
    let verdict = events
        .iter()
        .find_map(|e| match &e.payload {
            EventPayload::NodeFinished {
                node,
                status,
                output,
                ..
            } if node == "j" => Some((status.clone(), output.clone())),
            _ => None,
        })
        .unwrap_or_else(|| panic!("expected a node_finished for the join, got {events:?}"));
    assert_eq!(
        verdict.0, "failed",
        "the join must be failed by the barrier, not executed"
    );
    assert!(
        verdict.1.contains("join: upstream branch failed"),
        "unexpected join output: {:?}",
        verdict.1
    );
}

// Scenario 3: autonomous mode is unchanged. The same failing playbook, but now
// node `work` has only an edge conditioned on success (no fallback and no failure
// branch) - as before Phase 4a, next_node finds no matching edge. Before issue
// #42 finding 3 was fixed, that bubbled as a raw `EngineError::Invalid` out of
// `run()`, which has no fallback of its own - the run was left `running`
// forever with no explanatory event. `run()` now returns `Ok` with the run
// recorded `Failed`, and the event log carries a `RunError` naming why.
const WF_AUTONOMOUS_NO_FALLBACK: &str = r#"
schema: 1
id: autoflow
name: Autonomous no fallback
version: 1.0.0
defaults:
  profile: main
nodes:
  - { id: start, type: start }
  - { id: work, type: agent_task, prompt: "do" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: work }
  - { from: work, to: done, condition: { type: node_status, node: work, equals: success } }
"#;

#[test]
fn autonomous_mode_unchanged_errors_without_fallback_edge() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path(), "autoflow", WF_AUTONOMOUS_NO_FALLBACK);

    let prog = always_fail_agent(dir.path());
    let _env = common::env_lock();
    unsafe {
        std::env::set_var("APB_AGENT_CMD", &prog);
    }

    // RunOptions::default() -> RunMode::Autonomous: behavior must match
    // what it was before Phase 4a - we don't pass any mode by name.
    let res = run(dir.path(), "autoflow", None, RunOptions::default()).unwrap();
    unsafe {
        std::env::remove_var("APB_AGENT_CMD");
    }
    drop(_env);

    // Issue #42 finding 3: `run()` no longer surfaces this as a raw `Err`
    // (which left the run `running` forever with no terminal event, since
    // `run()` has no fallback of its own) - it comes back `Ok` with the run
    // recorded `Failed`.
    assert_eq!(res.outcome, RunStatus::Failed);
    let run_dir = find_run_dir(dir.path(), "autoflow-");
    let events = read_all(&run_dir).unwrap();
    let error = events.iter().find_map(|e| match &e.payload {
        EventPayload::RunError { node, reason } => Some((node.clone(), reason.clone())),
        _ => None,
    });
    let (node, reason) = error.unwrap_or_else(|| {
        panic!("expected a RunError event explaining the failure, got {events:?}")
    });
    // The run stops at the failed node, with its own output as the reason.
    assert_eq!(node.as_deref(), Some("work"));
    assert_eq!(reason, "agent exited with Some(1): boom");
    // The RunError comes before the terminal run_finished(failed), not after.
    let run_error_seq = events
        .iter()
        .find(|e| matches!(e.payload, EventPayload::RunError { .. }))
        .unwrap()
        .seq;
    let run_finished_seq = events
        .iter()
        .find(|e| matches!(e.payload, EventPayload::RunFinished { .. }))
        .unwrap()
        .seq;
    assert!(
        run_error_seq < run_finished_seq,
        "RunError must be journaled before run_finished"
    );
}

// Scenario 4: Abort also works in autonomous mode. We place an Abort into
// control.jsonl in advance in an already existing run directory (getting the run_id from a first
// successful run), then resume() with an autonomous drive must, at the very first loop boundary
// (before executing any node), see Abort and return RunStatus::Aborted - without threads
// or polling, fully deterministically.
const WF_LINEAR: &str = r#"
schema: 1
id: lin4
name: Linear
version: 1.0.0
nodes:
  - { id: start, type: start }
  - { id: a, type: prompt, prompt: "x" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: a }
  - { from: a, to: done }
"#;

#[test]
fn abort_control_ends_autonomous_drive_as_aborted() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path(), "lin4", WF_LINEAR);

    // A normal autonomous run to completion - only needed to get a real run_id/run_dir.
    let first = run(dir.path(), "lin4", None, RunOptions::default()).unwrap();
    assert_eq!(first.outcome, RunStatus::Succeeded);
    let run_dir = dir.path().join(".apb/runs").join(&first.run_id);

    post_control(
        &run_dir,
        Control::Abort {
            reason: "pre-seeded abort".into(),
            by: None,
            graceful: false,
        },
    )
    .unwrap();

    // resume() is always autonomous (Phase 4a); drive checks Abort at the entry of EVERY
    // iteration, including the very first one, before executing node `a`.
    let res = resume(dir.path(), &first.run_id, Some("a")).unwrap();
    assert_eq!(
        res.outcome,
        RunStatus::Aborted,
        "pre-seeded Abort must end autonomous drive as Aborted"
    );

    let events = read_all(&run_dir).unwrap();
    assert!(events.iter().any(|e| matches!(&e.payload, EventPayload::RunAborted { reason, .. } if reason == "pre-seeded abort")),
        "expected a RunAborted event carrying the posted reason");
}

// F25: a run started with an external supervisor agent is still supervised
// after a resume. It used to resume autonomous while its supervisor agent kept
// being heartbeat-monitored and respawned: the one combination (autonomous,
// supervisor expected) that no start path produces and nothing parks for.
#[test]
fn resumed_agent_supervised_run_still_parks_for_its_supervisor() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path(), "supres", WF_SUPERVISED);
    let prog = always_fail_agent(dir.path());
    let _env = common::env_lock();
    unsafe {
        std::env::set_var("APB_AGENT_CMD", &prog);
    }
    let opts = RunOptions {
        mode: RunMode::AgentSupervised,
        ..Default::default()
    };
    let rx = run_in_background(dir.path().to_path_buf(), "supres", opts);
    let run_dir = find_run_dir(dir.path(), "supres-");
    wait_for_wake(&run_dir);
    post_control(
        &run_dir,
        Control::Pause(apb_engine::pause::PauseRequest::supervisor()),
    )
    .unwrap();
    let first = recv_result(&rx).unwrap();
    assert_eq!(first.outcome, RunStatus::Paused);

    let (tx, resumed) = mpsc::channel();
    {
        let root = dir.path().to_path_buf();
        let run_id = first.run_id.clone();
        std::thread::spawn(move || {
            let _ = tx.send(resume(&root, &run_id, Some("work")));
        });
    }
    let wakes = poll_until("a second wake after the resume", || {
        let events = read_all(&run_dir).ok()?;
        let wakes = events
            .iter()
            .filter(|e| matches!(e.payload, EventPayload::WakeRaised { .. }))
            .count();
        let ended = events
            .iter()
            .any(|e| matches!(e.payload, EventPayload::RunFinished { .. }));
        (wakes >= 2 || ended).then_some(wakes)
    });
    post_control(
        &run_dir,
        Control::Abort {
            reason: "test done".into(),
            by: None,
            graceful: false,
        },
    )
    .unwrap();
    let _ = recv_result(&resumed);
    unsafe {
        std::env::remove_var("APB_AGENT_CMD");
    }
    drop(_env);
    assert_eq!(
        wakes, 2,
        "the resumed run must park for its supervisor, not fail autonomously"
    );
}

// Round 7 item 1: a supersede at a review gate puts back the heads the
// superseded revival had dropped. `g` approved, `deploy` (an agent, beside
// the `prompt` sibling `docs`, so it runs alone) fails and parks with `docs`
// waiting. The supervisor continues at `g` (revives `g`, drops `docs`); at
// the gate it retries `deploy`, which supersedes `g`'s owed re-run: `g`
// reads approved again and `docs` must run before the join.
const WF_SUPERSEDE_AT_GATE: &str = r#"
schema: 1
id: supgate
name: Supersede at a gate
version: 1.0.0
defaults:
  profile: main
nodes:
  - { id: start, type: start }
  - { id: g, type: human_review, options: [approve, reject] }
  - { id: deploy, type: agent_task, prompt: "branch flaky1" }
  - { id: docs, type: prompt, prompt: "docs" }
  - { id: j, type: prompt, prompt: "joined" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: g }
  - { from: g, to: deploy }
  - { from: g, to: docs }
  - { from: deploy, to: j }
  - { from: docs, to: j }
  - { from: j, to: done }
"#;

#[test]
fn a_supersede_at_a_gate_puts_back_the_sibling_the_earlier_revival_dropped() {
    use apb_engine::review::{ReviewCommand, post_review};
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path(), "supgate", WF_SUPERSEDE_AT_GATE);
    let prog = two_flaky_branches_agent(dir.path());
    let _env = common::env_lock();
    unsafe {
        std::env::set_var("APB_AGENT_CMD", &prog);
    }
    let opts = RunOptions {
        mode: RunMode::Supervised,
        ..Default::default()
    };
    let rx = run_in_background(dir.path().to_path_buf(), "supgate", opts);
    let run_dir = find_run_dir(dir.path(), "supgate-");
    let requests = |run_dir: &Path| {
        read_all(run_dir)
            .map(|evs| {
                evs.iter()
                    .filter(|e| matches!(&e.payload, EventPayload::ReviewRequested { .. }))
                    .count()
            })
            .unwrap_or(0)
    };
    let approve = |run_dir: &Path| {
        post_review(
            run_dir,
            ReviewCommand {
                node: "g".into(),
                decision: "approve".into(),
                note: String::new(),
            },
        )
        .unwrap();
    };
    poll_until("the first review request", || {
        (requests(&run_dir) == 1).then_some(())
    });
    approve(&run_dir);
    wait_for_wake_on(&run_dir, "deploy");
    post_control(&run_dir, Control::ContinueFrom { node: "g".into() }).unwrap();
    poll_until("the gate asks again", || {
        (requests(&run_dir) == 2).then_some(())
    });
    post_control(
        &run_dir,
        Control::Retry {
            node: "deploy".into(),
            prompt_override: None,
        },
    )
    .unwrap();
    let res = recv_result(&rx).unwrap();
    unsafe {
        std::env::remove_var("APB_AGENT_CMD");
    }
    drop(_env);

    assert_eq!(res.outcome, RunStatus::Succeeded);
    let events = read_all(&run_dir).unwrap();
    assert_eq!(started_count(&events, "docs"), 1, "docs never ran");
    assert_eq!(started_count(&events, "j"), 1);
    assert!(node_finished_at(&events, "docs") < node_started_at(&events, "j"));
}
