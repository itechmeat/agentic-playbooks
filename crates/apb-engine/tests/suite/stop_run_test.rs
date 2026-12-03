//! Task 8/9: a stop that interrupts in-flight work, including inside a
//! concurrent batch.
//!
//! Properties pinned here, all bounded in wall-clock so a regression fails
//! fast instead of hanging the suite:
//!   (a) a `stop_run` against a live drive interrupts the agent MID-NODE (the
//!       drive returns far sooner than the stub agent's own sleep) and the
//!       journal ends with `RunAborted`;
//!   (b) a run whose driver is gone is finalized by `stop_run` itself;
//!   (c) an already terminal run is left completely untouched;
//!   (d) a stop posted while a CONCURRENT batch is running stops the batch
//!       from admitting the groups still queued behind it, and (Task 9)
//!       - an abort also kills the members already in flight, not only
//!         admission;
//!       - a pause stops admission but writes NOTHING off, since `Cancelled`
//!         is terminal and the resume still has to run the deferred members;
//!       - a resume of a paused batch actually runs those deferred members;
//!       - every cancelled member, killed or queued, gets one journal shape:
//!         a paired `NodeStarted` and a `NodeFinished` with output
//!         `"cancelled"`.

use crate::common;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use apb_core::registry::init_project;
use apb_engine::control::{Control, read_control_after, read_control_cursor};
use apb_engine::error::EngineError;
use apb_engine::event::{EventLog, EventPayload, read_all};
use apb_engine::scheduler::{RunOptions, RunResult, post_supervisor_command, resume, run};
use apb_engine::state::{RunState, RunStatus};
use apb_engine::stop::{StopOutcome, StopRequest, stop_run, stop_run_with};

/// The stub agent sleeps this long. An abort that does not actually interrupt
/// the in-flight process would make the drive take at least this long, so the
/// assertion deadline below sits far under it.
const AGENT_SLEEP_SECS: u64 = 30;
/// How long the drive may take to come back after the abort. Killing a process
/// tree plus one drive-loop boundary is a fraction of a second; 10s is a
/// generous ceiling that is still nowhere near `AGENT_SLEEP_SECS`.
const ABORT_DEADLINE: Duration = Duration::from_secs(10);
const POLL_DEADLINE: Duration = Duration::from_secs(10);
const POLL_STEP: Duration = Duration::from_millis(20);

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

fn find_run_id(root: &Path, prefix: &str) -> String {
    poll_until(&format!("a run dir with prefix `{prefix}`"), || {
        let runs_dir = root.join(".apb/runs");
        if !runs_dir.is_dir() {
            return None;
        }
        fs::read_dir(&runs_dir)
            .ok()?
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .find(|n| n.starts_with(prefix))
    })
}

fn set_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut p = fs::metadata(path).unwrap().permissions();
    p.set_mode(0o755);
    fs::set_permissions(path, p).unwrap();
}

/// A stub agent that announces itself (so the test knows the node is really
/// in flight) and then sleeps far longer than the test is willing to wait.
fn sleepy_agent(dir: &Path) -> (String, PathBuf) {
    let marker = dir.join("agent_running.marker");
    let path = dir.join("sleepy.sh");
    let body = format!(
        "#!/bin/sh\ntouch '{m}'\nsleep {s}\necho done\n",
        m = marker.display(),
        s = AGENT_SLEEP_SECS
    );
    fs::write(&path, body).unwrap();
    set_executable(&path);
    (path.to_string_lossy().to_string(), marker)
}

/// Sets `APB_AGENT_CMD` for the lifetime of the guard and removes it on drop,
/// including when the test panics in between. A bare `set_var ... remove_var`
/// pair leaks the variable whenever an assertion or a `recv_timeout` between
/// them fails, and because this suite runs as modules of ONE process that leak
/// would point every later test at a stale stub agent. Holds the shared env
/// lock for the same span.
struct AgentEnv {
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl AgentEnv {
    fn set(prog: &str) -> Self {
        let lock = common::env_lock();
        unsafe {
            std::env::set_var("APB_AGENT_CMD", prog);
        }
        Self { _lock: lock }
    }
}

impl Drop for AgentEnv {
    fn drop(&mut self) {
        unsafe {
            std::env::remove_var("APB_AGENT_CMD");
        }
    }
}

const WF: &str = r#"
schema: 1
id: stopflow
name: Stop Flow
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

fn seed(root: &Path, id: &str) {
    init_project(root).unwrap();
    let vdir = root.join(".apb/playbooks").join(id).join("1.0.0");
    fs::create_dir_all(&vdir).unwrap();
    fs::write(vdir.join("playbook.yaml"), WF.replace("stopflow", id)).unwrap();
    fs::write(
        root.join(".apb/playbooks").join(id).join("current"),
        "1.0.0",
    )
    .unwrap();
    common::seed_main(root);
}

/// (a) The core of the task: an abort posted while an agent is mid-flight must
/// kill that agent's process tree, not wait for it.
#[cfg(unix)]
#[test]
fn stop_interrupts_an_in_flight_agent() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path(), "stopflow");
    let (prog, marker) = sleepy_agent(dir.path());

    let _env = AgentEnv::set(&prog);

    let root = dir.path().to_path_buf();
    let (tx, rx) = mpsc::channel::<Result<RunResult, EngineError>>();
    std::thread::spawn(move || {
        let _ = tx.send(run(&root, "stopflow", None, RunOptions::default()));
    });

    let run_id = find_run_id(dir.path(), "stopflow-");
    // Wait until the agent process is genuinely running, so the abort really
    // lands mid-node rather than before the node ever started.
    poll_until("the stub agent to start", || marker.is_file().then_some(()));

    let started = Instant::now();
    let outcome = stop_run(dir.path(), &run_id).unwrap();
    assert_eq!(
        outcome,
        StopOutcome::SignaledLiveDriver,
        "the drive is running in this very process, so its driver is live"
    );

    let res = rx.recv_timeout(ABORT_DEADLINE).unwrap_or_else(|_| {
        panic!(
            "the drive did not return within {ABORT_DEADLINE:?} of the stop: the in-flight agent was not interrupted"
        )
    });
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(AGENT_SLEEP_SECS),
        "the drive took {elapsed:?}, which means it waited out the agent's {AGENT_SLEEP_SECS}s sleep instead of killing it"
    );
    let res = res.unwrap();
    assert_eq!(res.outcome, RunStatus::Aborted, "the run must end aborted");

    let run_dir = dir.path().join(".apb/runs").join(&run_id);
    let events = read_all(&run_dir).unwrap();
    assert!(
        matches!(
            events.last().map(|e| &e.payload),
            Some(EventPayload::RunAborted { .. })
        ),
        "the journal must end with RunAborted, got {:?}",
        events.last().map(|e| &e.payload)
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e.payload, EventPayload::RunAborted { .. }))
            .count(),
        1,
        "the abort must be applied exactly once"
    );
    // The watcher only OBSERVES control.jsonl. Advancing the cursor is the
    // drive loop's job and happens once, when it applies the abort - so the
    // persisted cursor must name exactly the abort entry the drive consumed,
    // never a value the watcher raced ahead to.
    let posted = read_control_after(&run_dir, None).unwrap();
    let abort_seq = posted
        .iter()
        .find(|e| matches!(e.cmd, Control::Abort { .. }))
        .expect("the stop must have posted an Abort")
        .seq;
    assert_eq!(
        read_control_cursor(&run_dir).unwrap(),
        Some(abort_seq),
        "the drive loop, not the watcher, owns the control cursor"
    );
}

/// The same playbook, except the only way out of `work` is success. A node
/// killed by the stop therefore leaves the run with nowhere to go, which used
/// to be a hard drive error - no terminal event, a run still reading `running`
/// on disk. The stop has to finalize it as aborted regardless of what the
/// interrupted node's wreckage looks like.
const WF_SUCCESS_ONLY: &str = r#"
schema: 1
id: stopdead
name: Stop Dead End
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

#[cfg(unix)]
#[test]
fn stop_aborts_even_when_the_killed_node_has_no_way_forward() {
    let dir = tempfile::tempdir().unwrap();
    init_project(dir.path()).unwrap();
    let vdir = dir.path().join(".apb/playbooks/stopdead/1.0.0");
    fs::create_dir_all(&vdir).unwrap();
    fs::write(vdir.join("playbook.yaml"), WF_SUCCESS_ONLY).unwrap();
    fs::write(dir.path().join(".apb/playbooks/stopdead/current"), "1.0.0").unwrap();
    common::seed_main(dir.path());
    let (prog, marker) = sleepy_agent(dir.path());

    let _env = AgentEnv::set(&prog);

    let root = dir.path().to_path_buf();
    let (tx, rx) = mpsc::channel::<Result<RunResult, EngineError>>();
    std::thread::spawn(move || {
        let _ = tx.send(run(&root, "stopdead", None, RunOptions::default()));
    });

    let run_id = find_run_id(dir.path(), "stopdead-");
    poll_until("the stub agent to start", || marker.is_file().then_some(()));
    assert_eq!(
        stop_run(dir.path(), &run_id).unwrap(),
        StopOutcome::SignaledLiveDriver
    );

    let res = rx
        .recv_timeout(ABORT_DEADLINE)
        .unwrap_or_else(|_| panic!("the drive did not return within {ABORT_DEADLINE:?}"));

    let res = res.expect("a stopped run must abort cleanly, not fail the drive with an error");
    assert_eq!(res.outcome, RunStatus::Aborted);
    let run_dir = dir.path().join(".apb/runs").join(&run_id);
    let events = read_all(&run_dir).unwrap();
    assert!(
        matches!(
            events.last().map(|e| &e.payload),
            Some(EventPayload::RunAborted { .. })
        ),
        "the journal must end with RunAborted, got {:?}",
        events.last().map(|e| &e.payload)
    );
}

/// Builds a run directory by hand whose journal stops mid-run, with no
/// `driver.pid`: exactly what a crashed driver leaves behind.
///
/// The journal ends with an OPEN attempt (`attempt_started` and no
/// `attempt_finished`, no `node_finished`), which is the crash shape this
/// branch actually produces now that attempts are journaled at SPAWN time. That
/// shape is the one the fold used to downgrade back to `Interrupted` after the
/// stop had already written `RunAborted`.
fn seed_abandoned_run(root: &Path, run_id: &str) -> PathBuf {
    let run_dir = root.join(".apb/runs").join(run_id);
    fs::create_dir_all(&run_dir).unwrap();
    let mut log = EventLog::create(&run_dir).unwrap();
    log.append(EventPayload::RunStarted {
        playbook: "stopflow".into(),
        version: "1.0.0".into(),
        definition: None,
        external_data: false,
    })
    .unwrap();
    log.append(EventPayload::NodeStarted {
        node: "work".into(),
        attempt: 1,
    })
    .unwrap();
    log.append(EventPayload::AttemptStarted {
        item: None,
        node: "work".into(),
        attempt: 1,
        agent: "claude".into(),
        soul_delivery: None,
        skills_mode: None,
        pid: Some(999_999),
        spawn_ms: None,
        model: None,
        workdir: None,
        transcript: None,
        token: None,
        isolation: None,
        exec: None,
        cloud: None,
    })
    .unwrap();
    run_dir
}

/// (b) A run whose driver is gone cannot observe anything, so `stop_run` has to
/// finalize it itself.
#[test]
fn stop_finalizes_a_run_whose_driver_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    init_project(dir.path()).unwrap();
    let run_dir = seed_abandoned_run(dir.path(), "stopflow-dead");

    let outcome = stop_run(dir.path(), "stopflow-dead").unwrap();
    assert_eq!(outcome, StopOutcome::FinalizedDeadRun);

    let events = read_all(&run_dir).unwrap();
    assert!(
        matches!(
            events.last().map(|e| &e.payload),
            Some(EventPayload::RunAborted { .. })
        ),
        "a dead run must gain a RunAborted event"
    );
    assert_eq!(
        RunState::fold(&events).run_status,
        RunStatus::Aborted,
        "the folded status must be aborted"
    );
}

/// A stop has to STICK. Twice over: the folded status of the run must actually
/// be `aborted` afterwards (before the fold's open-attempt override exempted
/// `Aborted`, the crash shape this branch produces - a journal ending in an
/// open `attempt_started` - was downgraded straight back to `interrupted`,
/// so the stop was invisible to `run_status`, `apb runs`, the dashboard and
/// `doctor --run`), and a second stop must therefore find a terminal run and do
/// nothing, instead of passing the terminal check again and appending a SECOND
/// `RunAborted`.
#[test]
fn a_second_stop_of_a_finalized_dead_run_is_a_no_op() {
    let dir = tempfile::tempdir().unwrap();
    init_project(dir.path()).unwrap();
    let run_dir = seed_abandoned_run(dir.path(), "stopflow-twice");

    assert_eq!(
        stop_run(dir.path(), "stopflow-twice").unwrap(),
        StopOutcome::FinalizedDeadRun
    );
    assert_eq!(
        RunState::fold(&read_all(&run_dir).unwrap()).run_status,
        RunStatus::Aborted,
        "an explicitly aborted run must not be downgraded by its leftover open attempt"
    );

    assert_eq!(
        stop_run(dir.path(), "stopflow-twice").unwrap(),
        StopOutcome::AlreadyTerminal,
        "the run is terminal now, so the second stop has nothing to finalize"
    );

    let events = read_all(&run_dir).unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e.payload, EventPayload::RunAborted { .. }))
            .count(),
        1,
        "two stops must leave exactly one RunAborted"
    );
    assert_eq!(
        RunState::fold(&events).run_status,
        RunStatus::Aborted,
        "and the run must still read aborted"
    );
}

/// (c) An already terminal run is not touched at all.
#[test]
fn stop_of_a_terminal_run_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    init_project(dir.path()).unwrap();
    let run_dir = seed_abandoned_run(dir.path(), "stopflow-done");
    let mut log = EventLog::open(&run_dir).unwrap();
    log.append(EventPayload::RunFinished {
        outcome: "success".into(),
    })
    .unwrap();
    drop(log);

    let before = fs::read_to_string(run_dir.join("events.jsonl")).unwrap();
    let outcome = stop_run(dir.path(), "stopflow-done").unwrap();
    assert_eq!(outcome, StopOutcome::AlreadyTerminal);
    let after = fs::read_to_string(run_dir.join("events.jsonl")).unwrap();
    assert_eq!(before, after, "a terminal run's journal must be untouched");
    assert!(
        !run_dir.join("control.jsonl").is_file(),
        "a terminal run must not even get an abort posted"
    );
}

/// A fan-out of four script branches with two slots: the batch is admitted in
/// two chunks of two. The first chunk holds until the test releases it, the
/// second chunk records the fact that it ran at all.
const BATCH_FANOUT: &str = r#"
schema: 1
id: stopbatch
name: Stop Batch
version: 1.0.0
defaults:
  max_parallel: 2
nodes:
  - { id: start, type: start }
  - { id: a, type: script, script: "scripts/hold.sh", runner: sh }
  - { id: b, type: script, script: "scripts/hold.sh", runner: sh }
  - { id: c, type: script, script: "scripts/mark.sh", runner: sh }
  - { id: d, type: script, script: "scripts/mark.sh", runner: sh }
  - { id: m, type: prompt, prompt: "merged" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: a }
  - { from: start, to: b }
  - { from: start, to: c }
  - { from: start, to: d }
  - { from: a, to: m }
  - { from: b, to: m }
  - { from: c, to: m }
  - { from: d, to: m }
  - { from: m, to: done }
"#;

/// The same fan-out narrowed to ONE chunk: two branches, two slots, so every
/// member is admitted in a single pass and the abort lands after the only
/// admission gate the batch ever reaches.
const BATCH_SINGLE_CHUNK: &str = r#"
schema: 1
id: stoplast
name: Stop Last Chunk
version: 1.0.0
defaults:
  max_parallel: 2
nodes:
  - { id: start, type: start }
  - { id: a, type: script, script: "scripts/hold.sh", runner: sh }
  - { id: b, type: script, script: "scripts/hold.sh", runner: sh }
  - { id: m, type: prompt, prompt: "merged" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: a }
  - { from: start, to: b }
  - { from: a, to: m }
  - { from: b, to: m }
  - { from: m, to: done }
"#;

/// The first chunk's script: announce that the chunk is genuinely in flight, wait
/// (bounded) for the test to release it, and then linger one second. The linger
/// is what makes the assertion about the SECOND chunk meaningful rather than a
/// race: the release happens only after the abort is posted, and one second is
/// several `stop::WATCH_INTERVAL`s, so the abort watcher has latched the run-level
/// cancel flag long before the admission gate for the next chunk is reached.
fn hold_script(root: &Path) -> String {
    format!(
        "touch '{root}/chunk1_started'\n\
         i=0\n\
         while [ ! -f '{root}/release' ]; do\n\
         \x20 i=$((i + 1))\n\
         \x20 if [ \"$i\" -gt 200 ]; then break; fi\n\
         \x20 sleep 0.05\n\
         done\n\
         sleep 1\n\
         touch '{root}/chunk1_finished_naturally'\n",
        root = root.display(),
    )
}

/// The status on a node's `NodeFinished`, for "did it really finish this way"
/// checks. Mirrors `parallel_e2e_test::finish_status`; kept local because each
/// file in this suite is its own module.
fn finish_status(events: &[apb_engine::event::Event], node: &str) -> String {
    events
        .iter()
        .find_map(|e| match &e.payload {
            EventPayload::NodeFinished {
                node: n, status, ..
            } if n == node => Some(status.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("node `{node}` never finished"))
}

fn seed_batch(root: &Path) {
    init_project(root).unwrap();
    let vdir = root.join(".apb/playbooks/stopbatch/1.0.0");
    let scripts = vdir.join("scripts");
    fs::create_dir_all(&scripts).unwrap();
    fs::write(vdir.join("playbook.yaml"), BATCH_FANOUT).unwrap();
    fs::write(root.join(".apb/playbooks/stopbatch/current"), "1.0.0").unwrap();
    fs::write(scripts.join("hold.sh"), hold_script(root)).unwrap();
    fs::write(
        scripts.join("mark.sh"),
        format!("printf x >> '{}/chunk2_ran'\n", root.display()),
    )
    .unwrap();
}

fn seed_single_chunk(root: &Path) {
    init_project(root).unwrap();
    let vdir = root.join(".apb/playbooks/stoplast/1.0.0");
    let scripts = vdir.join("scripts");
    fs::create_dir_all(&scripts).unwrap();
    fs::write(vdir.join("playbook.yaml"), BATCH_SINGLE_CHUNK).unwrap();
    fs::write(root.join(".apb/playbooks/stoplast/current"), "1.0.0").unwrap();
    fs::write(scripts.join("hold.sh"), hold_script(root)).unwrap();
}

/// A fan-out into a `join: any` merge, capped so the losing branch is queued
/// behind an admission gate instead of started and then killed. This is the
/// OTHER cancelled write-off site (the batch admission loop's join:any
/// short-circuit, `scheduler.rs`'s `cancel_now` branch) - no `stop_run` is
/// ever posted here, the run completes on its own.
const CAPPED_ANY_BATCH: &str = r#"
schema: 1
id: stopany
name: Stop Any
version: 1.0.0
defaults:
  max_parallel: 2
nodes:
  - { id: start, type: start }
  - { id: a, type: script, script: "scripts/nap.sh", runner: sh }
  - { id: b, type: script, script: "scripts/nap.sh", runner: sh }
  - { id: c, type: script, script: "scripts/nap.sh", runner: sh }
  - { id: m, type: prompt, prompt: "merged" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: a }
  - { from: start, to: b }
  - { from: start, to: c }
  - { from: a, to: m, join: any }
  - { from: b, to: m, join: any }
  - { from: c, to: m, join: any }
  - { from: m, to: done }
"#;

fn seed_any_batch(root: &Path) {
    init_project(root).unwrap();
    let vdir = root.join(".apb/playbooks/stopany/1.0.0");
    let scripts = vdir.join("scripts");
    fs::create_dir_all(&scripts).unwrap();
    fs::write(vdir.join("playbook.yaml"), CAPPED_ANY_BATCH).unwrap();
    fs::write(root.join(".apb/playbooks/stopany/current"), "1.0.0").unwrap();
    fs::write(scripts.join("nap.sh"), "sleep 0.3\n").unwrap();
}

/// External review, finding 1: an abort landing while the FINAL (here: only)
/// chunk of a batch is in flight is observed by no admission gate, because
/// `stopped`/`halted` are set exclusively BEFORE a chunk runs. The batch tail
/// therefore used to fall through to `advance_frontier`, which skips every
/// cancelled member; the frontier went empty and the drive returned
/// `EngineError::Invalid("parallel batch produced no runnable successor and no
/// finish")`, so a run the operator deliberately stopped was journaled
/// `RunFinished { failed }` with that engine message as its reason.
///
/// Bounded by construction, not by a sleep: `hold.sh` blocks until the test
/// writes `release`, and the release happens only after `stop_run` has returned,
/// so the abort is provably in `control.jsonl` while the single chunk is still
/// mid-flight.
#[cfg(unix)]
#[test]
fn a_stop_during_the_last_chunk_of_a_batch_still_aborts_the_run() {
    let dir = tempfile::tempdir().unwrap();
    seed_single_chunk(dir.path());
    let root = dir.path().to_path_buf();
    let (tx, rx) = mpsc::channel::<Result<RunResult, EngineError>>();
    std::thread::spawn(move || {
        let _ = tx.send(run(&root, "stoplast", None, RunOptions::default()));
    });

    let run_id = find_run_id(dir.path(), "stoplast-");
    poll_until("the only chunk to start", || {
        dir.path().join("chunk1_started").is_file().then_some(())
    });
    assert_eq!(
        stop_run(dir.path(), &run_id).unwrap(),
        StopOutcome::SignaledLiveDriver
    );
    fs::write(dir.path().join("release"), "go").unwrap();

    let res = rx
        .recv_timeout(ABORT_DEADLINE)
        .unwrap_or_else(|_| panic!("the drive did not return within {ABORT_DEADLINE:?}"))
        .expect("a stopped batch must abort cleanly, not fail the drive");
    assert_eq!(
        res.outcome,
        RunStatus::Aborted,
        "an abort during the last chunk must abort the run, not fail it"
    );

    let events = read_all(&dir.path().join(".apb/runs").join(&run_id)).unwrap();
    assert!(
        !events
            .iter()
            .any(|e| matches!(&e.payload, EventPayload::RunError { .. })),
        "the abort must not be reported through a RunError"
    );
    assert!(
        matches!(
            events.last().map(|e| &e.payload),
            Some(EventPayload::RunAborted { .. })
        ),
        "the journal must end with RunAborted, got {:?}",
        events.last().map(|e| &e.payload)
    );
    assert_eq!(
        RunState::fold(&events).run_status,
        RunStatus::Aborted,
        "the folded run state must read aborted"
    );
}

/// (d) A stop must reach the CONCURRENT batch, not only the node in hand.
///
/// A fan-out wider than `max_parallel` is admitted in chunks, and the admission
/// gate used to consult only the batch-local `join: any` cancel flag. An abort
/// posted while the first chunk was running therefore still admitted and SPAWNED
/// every remaining chunk in full before the run aborted at the batch tail: a
/// 12-node fan-out at `max_parallel: 4` started eight fresh agent processes after
/// the operator said stop. Killing the members ALREADY in flight is covered
/// separately by `a_stop_during_a_batch_kills_the_members_in_flight`; this test
/// is only about the members still QUEUED behind the chunk in flight.
#[cfg(unix)]
#[test]
fn a_stop_during_a_batch_does_not_admit_the_queued_chunks() {
    let dir = tempfile::tempdir().unwrap();
    seed_batch(dir.path());

    let root = dir.path().to_path_buf();
    let (tx, rx) = mpsc::channel::<Result<RunResult, EngineError>>();
    std::thread::spawn(move || {
        let _ = tx.send(run(&root, "stopbatch", None, RunOptions::default()));
    });

    let run_id = find_run_id(dir.path(), "stopbatch-");
    poll_until("the first chunk to start", || {
        dir.path().join("chunk1_started").is_file().then_some(())
    });

    assert_eq!(
        stop_run(dir.path(), &run_id).unwrap(),
        StopOutcome::SignaledLiveDriver
    );
    // Only now may the first chunk finish, so the abort is provably in
    // control.jsonl while the batch is still mid-flight.
    fs::write(dir.path().join("release"), "go").unwrap();

    let res = rx
        .recv_timeout(ABORT_DEADLINE)
        .unwrap_or_else(|_| panic!("the drive did not return within {ABORT_DEADLINE:?}"));
    let res = res.expect("a stopped batch must abort cleanly, not fail the drive");
    assert_eq!(res.outcome, RunStatus::Aborted, "the run must end aborted");

    assert!(
        !dir.path().join("chunk2_ran").exists(),
        "the queued chunk was spawned after the operator said stop"
    );
    let events = read_all(&dir.path().join(".apb/runs").join(&run_id)).unwrap();
    for n in ["c", "d"] {
        // A queued member now gets a paired NodeStarted (the unified cancelled
        // journal shape), so `!NodeStarted` is no longer the honest property.
        // `c`/`d` are Script nodes, and `NodeKind::Script` never emits
        // `AttemptStarted` at all (only the agent_task paths do), so asserting
        // its absence would hold vacuously and prove nothing about whether the
        // member was actually admitted - `chunk2_ran`'s absence, already
        // pinned once for both members above, is what proves "never spawned".
        // What this loop pins instead is the pairing itself: the queued
        // member's `NodeStarted` is immediately followed - nothing
        // interleaved - by its own cancelled `NodeFinished`, the exact
        // adjacency the unified shape promises.
        let started_at = events
            .iter()
            .position(|e| matches!(&e.payload, EventPayload::NodeStarted { node, .. } if node == n))
            .unwrap_or_else(|| panic!("queued member {n} has no NodeStarted"));
        assert!(
            matches!(
                events.get(started_at + 1).map(|e| &e.payload),
                Some(EventPayload::NodeFinished { node, status, .. }) if node == n && status == "cancelled"
            ),
            "queued member {n}'s NodeStarted must be immediately followed by its own cancelled NodeFinished, got {:?}",
            events.get(started_at + 1).map(|e| &e.payload)
        );
    }
    assert!(
        matches!(
            events.last().map(|e| &e.payload),
            Some(EventPayload::RunAborted { .. })
        ),
        "the journal must end with RunAborted, got {:?}",
        events.last().map(|e| &e.payload)
    );
}

/// #77(A): an abort must kill the members already in flight, not only stop
/// admission. Negative evidence, not a wall clock: `hold.sh` touches
/// `chunk1_finished_naturally` only after its post-release linger, so the
/// marker's ABSENCE proves the members were killed rather than allowed to end.
#[cfg(unix)]
#[test]
fn a_stop_during_a_batch_kills_the_members_in_flight() {
    let dir = tempfile::tempdir().unwrap();
    seed_batch(dir.path());
    let root = dir.path().to_path_buf();
    let (tx, rx) = mpsc::channel::<Result<RunResult, EngineError>>();
    std::thread::spawn(move || {
        let _ = tx.send(run(&root, "stopbatch", None, RunOptions::default()));
    });

    let run_id = find_run_id(dir.path(), "stopbatch-");
    poll_until("the first chunk to start", || {
        dir.path().join("chunk1_started").is_file().then_some(())
    });
    assert_eq!(
        stop_run(dir.path(), &run_id).unwrap(),
        StopOutcome::SignaledLiveDriver
    );

    let res = rx
        .recv_timeout(ABORT_DEADLINE)
        .unwrap_or_else(|_| panic!("the drive did not return within {ABORT_DEADLINE:?}"));
    let res = res.expect("a stopped batch must abort cleanly, not fail the drive");
    assert_eq!(res.outcome, RunStatus::Aborted);
    assert!(
        !dir.path().join("chunk1_finished_naturally").exists(),
        "the in-flight members ran to their own end instead of being killed"
    );
    let events = read_all(&dir.path().join(".apb/runs").join(&run_id)).unwrap();
    for n in ["a", "b"] {
        assert_eq!(
            finish_status(&events, n),
            "cancelled",
            "an in-flight member killed by the abort is journaled cancelled"
        );
    }
}

/// #77(B), the sharpest trap: a PAUSE stops admission and writes NOTHING off.
/// `Cancelled` is terminal for `NodeStatus::is_finished`, so journaling a queued
/// member cancelled here would make the resume skip it forever and silently
/// drop that branch.
#[cfg(unix)]
#[test]
fn a_pause_during_a_batch_stops_admission_without_writing_members_off() {
    let dir = tempfile::tempdir().unwrap();
    seed_batch(dir.path());
    let root = dir.path().to_path_buf();
    let (tx, rx) = mpsc::channel::<Result<RunResult, EngineError>>();
    std::thread::spawn(move || {
        let _ = tx.send(run(&root, "stopbatch", None, RunOptions::default()));
    });

    let run_id = find_run_id(dir.path(), "stopbatch-");
    poll_until("the first chunk to start", || {
        dir.path().join("chunk1_started").is_file().then_some(())
    });
    post_supervisor_command(
        dir.path(),
        &run_id,
        Control::Pause(apb_engine::pause::PauseRequest::supervisor()),
    )
    .unwrap();
    std::fs::write(dir.path().join("release"), "go").unwrap();

    let res = rx
        .recv_timeout(ABORT_DEADLINE)
        .unwrap_or_else(|_| panic!("the drive did not return within {ABORT_DEADLINE:?}"))
        .expect("a paused batch must not fail the drive");
    assert_eq!(res.outcome, RunStatus::Paused);
    assert!(
        !dir.path().join("chunk2_ran").exists(),
        "the queued chunk was admitted after the pause"
    );
    let events = read_all(&dir.path().join(".apb/runs").join(&run_id)).unwrap();
    for n in ["c", "d"] {
        assert!(
            !events.iter().any(|e| matches!(
                &e.payload,
                EventPayload::NodeFinished { node, .. } if node == n
            )),
            "a paused run must not write member {n} off: the resume still has to run it"
        );
    }
}

/// The resume half of the pause test: the members the pause deferred really do
/// run afterwards. This is what the "no NodeFinished on pause" rule buys, and
/// without it the pause would silently drop those branches for good.
#[cfg(unix)]
#[test]
fn a_paused_batch_resumes_and_runs_the_deferred_members() {
    let dir = tempfile::tempdir().unwrap();
    seed_batch(dir.path());
    let root = dir.path().to_path_buf();
    let (tx, rx) = mpsc::channel::<Result<RunResult, EngineError>>();
    std::thread::spawn(move || {
        let _ = tx.send(run(&root, "stopbatch", None, RunOptions::default()));
    });

    let run_id = find_run_id(dir.path(), "stopbatch-");
    poll_until("the first chunk to start", || {
        dir.path().join("chunk1_started").is_file().then_some(())
    });
    post_supervisor_command(
        dir.path(),
        &run_id,
        Control::Pause(apb_engine::pause::PauseRequest::supervisor()),
    )
    .unwrap();
    std::fs::write(dir.path().join("release"), "go").unwrap();
    let paused = rx
        .recv_timeout(ABORT_DEADLINE)
        .unwrap_or_else(|_| panic!("the drive did not return within {ABORT_DEADLINE:?}"))
        .expect("a paused batch must not fail the drive");
    assert_eq!(paused.outcome, RunStatus::Paused);
    // Premise of the test, asserted so a collapsed race fails loudly instead of
    // passing vacuously: the deferred members really had not run yet.
    assert!(!dir.path().join("chunk2_ran").exists());

    let resumed = resume(dir.path(), &run_id, None).expect("a paused run must resume");
    assert_eq!(resumed.outcome, RunStatus::Succeeded);
    assert!(
        dir.path().join("chunk2_ran").exists(),
        "the members the pause deferred must actually run on resume"
    );
    let events = read_all(&dir.path().join(".apb/runs").join(&run_id)).unwrap();
    for n in ["c", "d"] {
        assert_eq!(
            finish_status(&events, n),
            "succeeded",
            "member {n} was deferred by the pause and must succeed on resume"
        );
    }
}

/// #90: the Pause counterpart of `a_stop_during_the_last_chunk_of_a_batch_still_aborts_the_run`.
/// A pause landing while the FINAL (here: only) chunk of a batch is in flight
/// is observed by no admission gate either - `halt`/`run_cancel` are read only
/// BEFORE a chunk is admitted - so this exercises the batch tail's own `halt`
/// read (`scheduler.rs`'s `stop_now` check) rather than the gate. Unlike the
/// abort twin, `post_supervisor_command` does not kill anything: the members
/// already in flight (`a`, `b`) run to their own completion once released, and
/// what the pause actually defers is the run's own continuation past the
/// batch - the merge node `m` and `done` - which a resume must then run to a
/// real finish.
///
/// Bounded by construction, not by a sleep: exactly as the abort twin,
/// `hold.sh` blocks until the test writes `release`, and the release happens
/// only after the pause is provably in `control.jsonl` while the only chunk is
/// still mid-flight.
#[cfg(unix)]
#[test]
fn a_pause_during_the_last_chunk_of_a_batch_still_pauses_and_resume_completes_it() {
    let dir = tempfile::tempdir().unwrap();
    seed_single_chunk(dir.path());
    let root = dir.path().to_path_buf();
    let (tx, rx) = mpsc::channel::<Result<RunResult, EngineError>>();
    std::thread::spawn(move || {
        let _ = tx.send(run(&root, "stoplast", None, RunOptions::default()));
    });

    let run_id = find_run_id(dir.path(), "stoplast-");
    poll_until("the only chunk to start", || {
        dir.path().join("chunk1_started").is_file().then_some(())
    });
    post_supervisor_command(
        dir.path(),
        &run_id,
        Control::Pause(apb_engine::pause::PauseRequest::supervisor()),
    )
    .unwrap();
    fs::write(dir.path().join("release"), "go").unwrap();

    let res = rx
        .recv_timeout(ABORT_DEADLINE)
        .unwrap_or_else(|_| panic!("the drive did not return within {ABORT_DEADLINE:?}"))
        .expect("a paused batch must not fail the drive");
    assert_eq!(
        res.outcome,
        RunStatus::Paused,
        "a pause during the last chunk must pause the run, not fail or abort it"
    );

    let run_dir = dir.path().join(".apb/runs").join(&run_id);
    let events = read_all(&run_dir).unwrap();
    assert!(
        !events
            .iter()
            .any(|e| matches!(&e.payload, EventPayload::RunError { .. })),
        "the pause must not be reported through a RunError"
    );
    assert!(
        matches!(
            events.last().map(|e| &e.payload),
            Some(EventPayload::RunPaused { .. })
        ),
        "the journal must end with RunPaused, got {:?}",
        events.last().map(|e| &e.payload)
    );
    assert_eq!(
        RunState::fold(&events).run_status,
        RunStatus::Paused,
        "the folded run state must read paused"
    );
    // Both members already ran to their own end - a pause only halts
    // admission, it does not kill anything already in flight.
    for n in ["a", "b"] {
        assert_eq!(
            finish_status(&events, n),
            "succeeded",
            "member {n} must not be killed by a pause, only the continuation past it is deferred"
        );
    }
    // Premise of the test, asserted so a collapsed race fails loudly instead of
    // passing vacuously: the merge really had not run yet, because the batch
    // tail short-circuited straight back to the top-of-loop pause before
    // advancing the frontier past the batch.
    assert!(
        !events
            .iter()
            .any(|e| matches!(&e.payload, EventPayload::NodeFinished { node, .. } if node == "m")),
        "a paused run must not have reached the merge node yet: the resume still has to run it"
    );

    let resumed = resume(dir.path(), &run_id, None).expect("a paused run must resume");
    assert_eq!(
        resumed.outcome,
        RunStatus::Succeeded,
        "the resume must run the deferred continuation to completion"
    );
    let events = read_all(&run_dir).unwrap();
    assert_eq!(
        finish_status(&events, "m"),
        "succeeded",
        "the merge node deferred by the pause must actually run on resume"
    );
}

/// #77(D)/#89: one journal shape. Every cancelled member has a paired
/// NodeStarted before its NodeFinished, and every such finish carries
/// `output: "cancelled"`. The pairing is what `cache::verify_connector_calls`,
/// `journal::current_visit_start_seq`, `progress::node_durations_seconds` and
/// the interactive re-entry guard all assume; the single output text is what a
/// `{{nodes.<id>.output}}` read renders on every path.
///
/// Checked against two fixtures that hit different write-off sites: the abort
/// path below (`run_cancel` in `scheduler.rs`'s admission loop, killing
/// members already in flight and writing off the ones still queued) and a
/// join:any batch that resolves on its own with no `stop_run` posted at all
/// (`cancel_now` in the same admission loop - a distinct site, since a batch
/// can be write-off-cancelled without ever being aborted).
#[cfg(unix)]
#[test]
fn a_cancelled_member_journals_a_paired_start_and_a_cancelled_output() {
    let dir = tempfile::tempdir().unwrap();
    seed_batch(dir.path());
    let root = dir.path().to_path_buf();
    let (tx, rx) = mpsc::channel::<Result<RunResult, EngineError>>();
    std::thread::spawn(move || {
        let _ = tx.send(run(&root, "stopbatch", None, RunOptions::default()));
    });

    let run_id = find_run_id(dir.path(), "stopbatch-");
    poll_until("the first chunk to start", || {
        dir.path().join("chunk1_started").is_file().then_some(())
    });
    stop_run(dir.path(), &run_id).unwrap();
    let _ = rx
        .recv_timeout(ABORT_DEADLINE)
        .unwrap_or_else(|_| panic!("the drive did not return within {ABORT_DEADLINE:?}"));

    let events = read_all(&dir.path().join(".apb/runs").join(&run_id)).unwrap();
    common::assert_paired_cancelled_shape(&events, "the abort fixture");

    let any_dir = tempfile::tempdir().unwrap();
    seed_any_batch(any_dir.path());
    let res = run(any_dir.path(), "stopany", None, RunOptions::default()).unwrap();
    assert_eq!(res.outcome, RunStatus::Succeeded);
    let any_events = read_all(&any_dir.path().join(".apb/runs").join(&res.run_id)).unwrap();
    common::assert_paired_cancelled_shape(&any_events, "the join:any fixture");
}

/// An unknown run id is a not-found error, not a silently created directory.
#[test]
fn stop_of_an_unknown_run_is_not_found() {
    let dir = tempfile::tempdir().unwrap();
    init_project(dir.path()).unwrap();
    assert!(matches!(
        stop_run(dir.path(), "nope-1"),
        Err(EngineError::NotFound(_))
    ));
    assert!(matches!(
        stop_run(dir.path(), "../escape"),
        Err(EngineError::NotFound(_))
    ));
}

/// A stop must not eat the operator's OTHER pending commands.
///
/// The control cursor is a single scalar, so setting it to the Abort's seq
/// marks every lower-numbered entry applied as well. On the dead-run path those
/// lower entries are exactly the ones the crashed driver never got to - so a
/// crashed driver plus `apb note` plus `apb stop` plus `apb resume` silently
/// lost the note. The stop therefore leaves the cursor alone and lets the
/// terminal `RunAborted` guard the replay: the resumed drive applies the note
/// first and only then re-reads the abort.
#[cfg(unix)]
#[test]
fn a_note_the_crashed_driver_never_applied_survives_a_stop() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path(), "stopflow");
    let stub = dir.path().join("quick.sh");
    fs::write(&stub, "#!/bin/sh\necho done\n").unwrap();
    set_executable(&stub);
    let _env = AgentEnv::set(&stub.to_string_lossy());

    // A real prepared run (snapshot, manifest, run config - everything a resume
    // needs), then the crash shape by hand: a node started, an attempt opened,
    // nothing closed, no driver.pid.
    let prepared = apb_engine::prepare_supervised_background(
        dir.path(),
        "stopflow",
        None,
        RunOptions::default(),
    )
    .unwrap();
    let run_id = prepared.run_id().to_string();
    drop(prepared);
    let run_dir = dir.path().join(".apb/runs").join(&run_id);
    {
        let mut log = EventLog::open(&run_dir).unwrap();
        log.append(EventPayload::NodeStarted {
            node: "work".into(),
            attempt: 1,
        })
        .unwrap();
        log.append(EventPayload::AttemptStarted {
            item: None,
            node: "work".into(),
            attempt: 1,
            agent: "claude".into(),
            soul_delivery: None,
            skills_mode: None,
            pid: Some(999_999),
            spawn_ms: None,
            model: None,
            workdir: None,
            transcript: None,
            token: None,
            isolation: None,
            exec: None,
            cloud: None,
        })
        .unwrap();
    }

    // The operator posts a note, then stops the run. The note is queued ahead
    // of the stop's own Abort and nothing has applied it.
    let note = "remember the failing fixture";
    apb_engine::scheduler::post_supervisor_command(
        dir.path(),
        &run_id,
        Control::ContextAppend { note: note.into() },
    )
    .unwrap();
    assert_eq!(
        stop_run(dir.path(), &run_id).unwrap(),
        StopOutcome::FinalizedDeadRun
    );
    assert_eq!(
        read_control_cursor(&run_dir).unwrap(),
        None,
        "the stop must not mark the unapplied note consumed"
    );

    // The later drive applies it - exactly once - and then honours the stop.
    let res = apb_engine::scheduler::resume(dir.path(), &run_id, None).expect("resume returns");
    assert_eq!(
        res.outcome,
        RunStatus::Aborted,
        "the resumed drive must re-read the stop and stay stopped"
    );
    let applied = read_all(&run_dir)
        .unwrap()
        .iter()
        .filter(|e| {
            matches!(&e.payload, EventPayload::SupervisorAction { action, detail, .. }
                if action == "context_append" && detail == note)
        })
        .count();
    assert_eq!(applied, 1, "the note must be applied exactly once");
    assert!(
        fs::read_to_string(run_dir.join("context.md"))
            .unwrap_or_default()
            .contains(note),
        "the note must reach the run context"
    );
}

/// A stop must produce an ABORTED run even when the operator left an
/// unconsumable command queued ahead of it.
///
/// `supervisor_node_retry` posted outside a wake is such a command: the
/// top-of-loop scan stops at it without advancing the cursor, so it can never
/// reach an Abort queued behind it. The abort watcher reads the raw file and
/// does see the abort, so the run-level cancel flag latches and every later
/// node returns `Cancelled` instantly - which used to fall through edge
/// selection, match nothing, and fail the drive with "has no outgoing edge",
/// stamping the run FAILED. An operator who asked for a stop must get a stop.
#[cfg(unix)]
#[test]
fn a_stop_queued_behind_a_retry_still_aborts_the_run() {
    let dir = tempfile::tempdir().unwrap();
    // The success-only playbook: a node killed by the stop has nowhere to go,
    // which is what turned the latched cancel into a hard drive error and so
    // into a run_finished(failed).
    init_project(dir.path()).unwrap();
    let vdir = dir.path().join(".apb/playbooks/stopretry/1.0.0");
    fs::create_dir_all(&vdir).unwrap();
    fs::write(
        vdir.join("playbook.yaml"),
        WF_SUCCESS_ONLY.replace("stopdead", "stopretry"),
    )
    .unwrap();
    fs::write(dir.path().join(".apb/playbooks/stopretry/current"), "1.0.0").unwrap();
    common::seed_main(dir.path());
    let (prog, marker) = sleepy_agent(dir.path());
    let _env = AgentEnv::set(&prog);

    let root = dir.path().to_path_buf();
    let (tx, rx) = mpsc::channel::<Result<RunResult, EngineError>>();
    std::thread::spawn(move || {
        let _ = tx.send(run(&root, "stopretry", None, RunOptions::default()));
    });

    let run_id = find_run_id(dir.path(), "stopretry-");
    poll_until("the stub agent to start", || marker.is_file().then_some(()));

    // Ordering is the whole point: the Retry lands FIRST, so the scan breaks on
    // it and never reaches the Abort behind it.
    apb_engine::scheduler::post_supervisor_command(
        dir.path(),
        &run_id,
        Control::Retry {
            node: "work".into(),
            prompt_override: None,
        },
    )
    .unwrap();
    assert_eq!(
        stop_run(dir.path(), &run_id).unwrap(),
        StopOutcome::SignaledLiveDriver
    );

    let res = rx
        .recv_timeout(ABORT_DEADLINE)
        .unwrap_or_else(|_| panic!("the drive did not return within {ABORT_DEADLINE:?}"));
    let res = res.expect("a stop must abort cleanly, not fail the drive with an error");
    assert_eq!(
        res.outcome,
        RunStatus::Aborted,
        "a stop queued behind a retry must still abort, not fail"
    );

    let events = read_all(&dir.path().join(".apb/runs").join(&run_id)).unwrap();
    assert!(
        matches!(
            events.last().map(|e| &e.payload),
            Some(EventPayload::RunAborted { .. })
        ),
        "the journal must end with RunAborted, got {:?}",
        events.last().map(|e| &e.payload)
    );
    assert_eq!(
        RunState::fold(&events).run_status,
        RunStatus::Aborted,
        "and the folded run must read aborted"
    );
}

/// #91's Pause twin: a Pause must also reach the run even when an operator
/// left an unconsumable command queued ahead of it.
///
/// `run_cancel` (the flag the Abort salvage arm gates on) is Abort-only by
/// contract (`stop.rs:28-38`), so a Pause queued behind a Retry hit neither
/// the loop (the Retry breaks the scan without advancing the cursor) nor the
/// salvage (never gated on Pause at all): `blocked_by` was set, `run_cancel`
/// stayed false, and the scan fell through to `Proceed` - the run kept
/// executing nodes despite the operator's pause request.
///
/// Unlike the Abort twin, this does not lean on killing a mid-flight process:
/// a Pause never touches `cancel` (stop.rs:31-33), so it cannot interrupt a
/// running node the way an Abort does - it only takes effect at the next
/// top-of-loop boundary. The fixture is therefore two agent nodes in a row:
/// `work` finishes on its own (a brief, deterministic sleep gives the test a
/// window to queue the Retry and the Pause while it is still running), and
/// the boundary scan before `next` would start is where the salvage must
/// fire. If it does not, `next` runs and the run reaches `done` instead of
/// pausing.
#[cfg(unix)]
#[test]
fn a_pause_queued_behind_a_retry_still_pauses_the_run() {
    const WF_TWO_STEPS: &str = r#"
schema: 1
id: pauseretry
name: Pause Retry
version: 1.0.0
defaults:
  profile: main
nodes:
  - { id: start, type: start }
  - { id: work, type: agent_task, prompt: "do" }
  - { id: next, type: agent_task, prompt: "do more" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: work }
  - { from: work, to: next, condition: { type: node_status, node: work, equals: success } }
  - { from: next, to: done, condition: { type: node_status, node: next, equals: success } }
"#;
    let dir = tempfile::tempdir().unwrap();
    init_project(dir.path()).unwrap();
    let vdir = dir.path().join(".apb/playbooks/pauseretry/1.0.0");
    fs::create_dir_all(&vdir).unwrap();
    fs::write(vdir.join("playbook.yaml"), WF_TWO_STEPS).unwrap();
    fs::write(
        dir.path().join(".apb/playbooks/pauseretry/current"),
        "1.0.0",
    )
    .unwrap();
    common::seed_main(dir.path());
    let marker = dir.path().join("agent_running.marker");
    let prog = dir.path().join("brief.sh");
    fs::write(
        &prog,
        format!(
            "#!/bin/sh\ntouch '{m}'\nsleep 1\necho done\n",
            m = marker.display()
        ),
    )
    .unwrap();
    set_executable(&prog);
    let _env = AgentEnv::set(&prog.to_string_lossy());

    let root = dir.path().to_path_buf();
    let (tx, rx) = mpsc::channel::<Result<RunResult, EngineError>>();
    std::thread::spawn(move || {
        let _ = tx.send(run(&root, "pauseretry", None, RunOptions::default()));
    });

    let run_id = find_run_id(dir.path(), "pauseretry-");
    poll_until("the stub agent to start", || marker.is_file().then_some(()));

    // Ordering is the whole point: the Retry lands FIRST, so the scan breaks
    // on it and never reaches the Pause behind it via the normal loop. Both
    // are posted while `work` is still in its one-second sleep, so they are
    // provably queued before the next top-of-loop boundary runs.
    post_supervisor_command(
        dir.path(),
        &run_id,
        Control::Retry {
            node: "work".into(),
            prompt_override: None,
        },
    )
    .unwrap();
    post_supervisor_command(
        dir.path(),
        &run_id,
        Control::Pause(apb_engine::pause::PauseRequest::supervisor()),
    )
    .unwrap();

    let res = rx
        .recv_timeout(ABORT_DEADLINE)
        .unwrap_or_else(|_| panic!("the drive did not return within {ABORT_DEADLINE:?}"));
    let res = res.expect("a pause must stop the drive cleanly, not fail it with an error");
    assert_eq!(
        res.outcome,
        RunStatus::Paused,
        "a pause queued behind a retry must still pause, not keep running"
    );

    let run_dir = dir.path().join(".apb/runs").join(&run_id);
    let events = read_all(&run_dir).unwrap();
    assert!(
        matches!(
            events.last().map(|e| &e.payload),
            Some(EventPayload::RunPaused { .. })
        ),
        "the journal must end with RunPaused, got {:?}",
        events.last().map(|e| &e.payload)
    );
    assert_eq!(
        RunState::fold(&events).run_status,
        RunStatus::Paused,
        "and the folded run must read paused"
    );
    assert!(
        !events.iter().any(
            |e| matches!(&e.payload, EventPayload::NodeStarted { node, .. } if node == "next")
        ),
        "the pause must land before `next` starts, not after"
    );
    assert_eq!(
        events
            .iter()
            .filter(
                |e| matches!(&e.payload, EventPayload::SupervisorAction { action, node, .. }
                if action == "retry_superseded_by_stop" && node.as_deref() == Some("work"))
            )
            .count(),
        1,
        "the discarded retry must be journaled, not dropped silently"
    );
}

/// The stop that supersedes a queued Retry must be CONSUMED, not merely
/// applied. The arm that finalizes a run whose pending Abort the scan cannot
/// reach writes the control cursor like every other applied command, so the
/// stopped run can be resumed normally afterwards. Without that write the
/// stale Retry stayed pending with the cursor below it forever: every later
/// resume re-entered the same arm and appended another RunAborted, with no way
/// out short of hand-editing control.jsonl - exactly the class of workaround
/// this release exists to remove. The discarded Retry is journaled as a
/// `retry_superseded_by_stop` supervisor action so the loss is visible.
#[cfg(unix)]
#[test]
fn a_stop_that_supersedes_a_retry_leaves_the_run_resumable() {
    let dir = tempfile::tempdir().unwrap();
    init_project(dir.path()).unwrap();
    let vdir = dir.path().join(".apb/playbooks/stopresume/1.0.0");
    fs::create_dir_all(&vdir).unwrap();
    fs::write(
        vdir.join("playbook.yaml"),
        WF_SUCCESS_ONLY.replace("stopdead", "stopresume"),
    )
    .unwrap();
    fs::write(
        dir.path().join(".apb/playbooks/stopresume/current"),
        "1.0.0",
    )
    .unwrap();
    common::seed_main(dir.path());
    let (prog, marker) = sleepy_agent(dir.path());
    let _env = AgentEnv::set(&prog);

    let root = dir.path().to_path_buf();
    let (tx, rx) = mpsc::channel::<Result<RunResult, EngineError>>();
    std::thread::spawn(move || {
        let _ = tx.send(run(&root, "stopresume", None, RunOptions::default()));
    });
    let run_id = find_run_id(dir.path(), "stopresume-");
    poll_until("the stub agent to start", || marker.is_file().then_some(()));

    apb_engine::scheduler::post_supervisor_command(
        dir.path(),
        &run_id,
        Control::Retry {
            node: "work".into(),
            prompt_override: None,
        },
    )
    .unwrap();
    stop_run(dir.path(), &run_id).unwrap();
    let res = rx
        .recv_timeout(ABORT_DEADLINE)
        .unwrap_or_else(|_| panic!("the drive did not return within {ABORT_DEADLINE:?}"));
    assert_eq!(res.unwrap().outcome, RunStatus::Aborted);

    let run_dir = dir.path().join(".apb/runs").join(&run_id);
    let events = read_all(&run_dir).unwrap();
    assert_eq!(
        events
            .iter()
            .filter(
                |e| matches!(&e.payload, EventPayload::SupervisorAction { action, node, .. }
                if action == "retry_superseded_by_stop" && node.as_deref() == Some("work"))
            )
            .count(),
        1,
        "the discarded retry must be journaled, not dropped silently"
    );
    // The stop consumed everything up to and including its own Abort, so
    // nothing is left pending for the next drive to trip over.
    assert_eq!(
        apb_engine::control::pending_stop_seq(&run_dir).unwrap(),
        None,
        "the applied stop must not still read as pending"
    );

    // The run is resumable: swap the agent for one that returns at once (the
    // binary changed, hence the drift allowance) and let it finish. The killed
    // node is journaled `cancelled` rather than interrupted and its only edge
    // needs success, so this is the `--from-node` recovery the docs prescribe -
    // what matters here is that the resumed drive PROGRESSES instead of
    // re-entering the abort arm.
    fs::write(&prog, "#!/bin/sh\necho done\n").unwrap();
    set_executable(Path::new(&prog));
    let resumed = apb_engine::scheduler::resume_with(dir.path(), &run_id, Some("work"), true)
        .expect("a stopped run must stay resumable");
    assert_eq!(
        resumed.outcome,
        RunStatus::Succeeded,
        "the resumed run must actually progress instead of re-aborting"
    );
    assert_eq!(
        read_all(&run_dir)
            .unwrap()
            .iter()
            .filter(|e| matches!(e.payload, EventPayload::RunAborted { .. }))
            .count(),
        1,
        "resuming a stopped run must not append another RunAborted"
    );
}

/// The stop, note, resume pattern the release notes teach, in the order they
/// teach it: the note is posted AFTER the stop and so carries a HIGHER seq than
/// the Abort. The first resume therefore hits the Abort first, applies it and
/// returns without ever reaching the note - so the operator has to resume a
/// second time. The note must survive that first resume intact and be applied
/// exactly once by the second, and `pending_stop_seq` (what `apb resume` and
/// the `run_resume` ack report) must be what tells the operator which of the
/// two resumes they are looking at.
#[cfg(unix)]
#[test]
fn a_note_posted_after_a_stop_survives_the_resume_that_applies_the_stop() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path(), "stopflow");
    let stub = dir.path().join("quick.sh");
    fs::write(&stub, "#!/bin/sh\necho done\n").unwrap();
    set_executable(&stub);
    let _env = AgentEnv::set(&stub.to_string_lossy());

    let prepared = apb_engine::prepare_supervised_background(
        dir.path(),
        "stopflow",
        None,
        RunOptions::default(),
    )
    .unwrap();
    let run_id = prepared.run_id().to_string();
    drop(prepared);
    let run_dir = dir.path().join(".apb/runs").join(&run_id);
    {
        let mut log = EventLog::open(&run_dir).unwrap();
        log.append(EventPayload::NodeStarted {
            node: "work".into(),
            attempt: 1,
        })
        .unwrap();
        log.append(EventPayload::AttemptStarted {
            item: None,
            node: "work".into(),
            attempt: 1,
            agent: "claude".into(),
            soul_delivery: None,
            skills_mode: None,
            pid: Some(999_999),
            spawn_ms: None,
            model: None,
            workdir: None,
            transcript: None,
            token: None,
            isolation: None,
            exec: None,
            cloud: None,
        })
        .unwrap();
    }

    // The documented ordering: stop first, then leave the note.
    assert_eq!(
        stop_run(dir.path(), &run_id).unwrap(),
        StopOutcome::FinalizedDeadRun
    );
    let note = "the fixture path moved";
    apb_engine::scheduler::post_supervisor_command(
        dir.path(),
        &run_id,
        Control::ContextAppend { note: note.into() },
    )
    .unwrap();

    // Resume 1 consumes the pending stop and nothing else. This is what the
    // CLI and the run_resume ack now announce, so the operator knows to go
    // again rather than concluding the resume did nothing.
    assert!(
        apb_engine::control::pending_stop_seq(&run_dir)
            .unwrap()
            .is_some(),
        "the stop is still pending before the first resume"
    );
    let first = apb_engine::scheduler::resume(dir.path(), &run_id, None).expect("resume returns");
    assert_eq!(
        first.outcome,
        RunStatus::Aborted,
        "the first resume applies the pending stop and stops again"
    );
    let after_first = read_all(&run_dir).unwrap();
    assert_eq!(
        after_first
            .iter()
            .filter(|e| matches!(&e.payload, EventPayload::SupervisorAction { detail, .. } if detail == note))
            .count(),
        0,
        "the note sits behind the abort, so the first resume must not have reached it"
    );

    // Resume 2 gets past it: the stop is consumed, the note is applied once.
    assert_eq!(
        apb_engine::control::pending_stop_seq(&run_dir).unwrap(),
        None,
        "the stop is consumed now, so the second resume proceeds"
    );
    let second = apb_engine::scheduler::resume(dir.path(), &run_id, None).expect("resume returns");
    assert_eq!(
        second.outcome,
        RunStatus::Succeeded,
        "the second resume runs the playbook out"
    );
    let events = read_all(&run_dir).unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(&e.payload, EventPayload::SupervisorAction { detail, .. } if detail == note))
            .count(),
        1,
        "the note must survive the stop-applying resume and be applied exactly once"
    );
    assert!(
        fs::read_to_string(run_dir.join("context.md"))
            .unwrap_or_default()
            .contains(note),
        "the note must reach the run context"
    );
}

/// A sub-playbook child never owns a `driver.pid`: its parent's drive runs it
/// in-process and the child records only `driven_by`. `stop` used to ask the
/// bare pid question, read that healthy child as driverless and append its own
/// `RunAborted` while the parent's drive was still writing the same journal,
/// even though `run_status` reported `driver_alive: true` for it. The stop must
/// take the same liveness answer every status surface takes: hand the abort to
/// the live driver and write nothing itself.
#[test]
fn stop_of_a_parent_driven_child_leaves_the_journal_to_the_live_parent_drive() {
    let dir = tempfile::tempdir().unwrap();
    init_project(dir.path()).unwrap();
    let runs = dir.path().join(".apb/runs");
    let parent = runs.join("parent-1");
    let child = runs.join("child-1");
    for (run_dir, playbook) in [(&parent, "p"), (&child, "c")] {
        let mut log = EventLog::create(run_dir).unwrap();
        log.append(EventPayload::RunStarted {
            playbook: playbook.into(),
            version: "1.0.0".into(),
            definition: None,
            external_data: false,
        })
        .unwrap();
    }
    // The parent is driven by a live process (ours), the child by the parent.
    fs::write(parent.join("driver.pid"), std::process::id().to_string()).unwrap();
    fs::write(child.join("driven_by"), "parent-1").unwrap();

    let outcome = stop_run(dir.path(), "child-1").unwrap();

    assert_eq!(outcome, StopOutcome::SignaledLiveDriver);
    let events = read_all(&child).unwrap();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.payload, EventPayload::RunAborted { .. })),
        "the live parent drive owns the child's terminal event, got {events:?}"
    );
}

/// A project with a `parent` playbook whose one node runs the `child`
/// playbook: the child's node `w` runs `scripts/w.sh` (written by the
/// caller), and the parent has no way past a failed child.
fn seed_parent_of_child(root: &Path, child_script: &str) {
    init_project(root).unwrap();
    let version = |id: &str, yaml: &str| {
        let vdir = root.join(".apb/playbooks").join(id).join("1.0.0");
        fs::create_dir_all(vdir.join("scripts")).unwrap();
        fs::write(vdir.join("playbook.yaml"), yaml).unwrap();
        fs::write(
            root.join(".apb/playbooks").join(id).join("current"),
            "1.0.0",
        )
        .unwrap();
    };
    version(
        "child",
        "schema: 2\nid: child\nname: child\nversion: 1.0.0\nnodes:\n  \
         - { id: s, type: start }\n  - { id: w, type: script, script: \"scripts/w.sh\", runner: sh }\n  \
         - { id: f, type: finish, outcome: success }\nedges:\n  - { from: s, to: w }\n  \
         - { from: w, to: f }\n",
    );
    fs::write(
        root.join(".apb/playbooks/child/1.0.0/scripts/w.sh"),
        child_script,
    )
    .unwrap();
    version(
        "parent",
        "schema: 2\nid: parent\nname: parent\nversion: 1.0.0\nnodes:\n  \
         - { id: s, type: start }\n  - { id: c, type: playbook, playbook: child }\n  \
         - { id: f, type: finish, outcome: success }\nedges:\n  - { from: s, to: c }\n  \
         - { from: c, to: f }\n",
    );
}

/// What ended a run: its `run_aborted` or `run_finished` event.
fn run_end(events: &[apb_engine::event::Event]) -> Option<&'static str> {
    events.iter().find_map(|e| match &e.payload {
        EventPayload::RunAborted { .. } => Some("aborted"),
        EventPayload::RunFinished { .. } => Some("finished"),
        _ => None,
    })
}

/// `apb stop` of a parent whose child is in flight, end to end: the stop is
/// posted to the parent and to the child, the child's own watcher kills it,
/// and the parent ends `Aborted`, never `failed` on the child's wreckage.
/// Which watcher polls first is up to the clock (`WATCH_INTERVAL` is 200 ms),
/// so this is path coverage of the real `apb stop` flow; the window itself is
/// pinned by the test below.
#[cfg(unix)]
#[test]
fn a_stop_of_a_parent_whose_child_runs_ends_the_parent_aborted() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let d = root.display();
    seed_parent_of_child(
        root,
        &format!("touch '{d}/child_running'\nwhile true; do sleep 0.05; done\n"),
    );

    let run_root = root.to_path_buf();
    let (tx, rx) = mpsc::channel::<Result<RunResult, EngineError>>();
    std::thread::spawn(move || {
        let _ = tx.send(run(&run_root, "parent", None, RunOptions::default()));
    });
    let run_id = find_run_id(root, "parent-");
    poll_until("the child's node to be in flight", || {
        root.join("child_running").is_file().then_some(())
    });

    stop_run(root, &run_id).unwrap();
    let res = rx
        .recv_timeout(ABORT_DEADLINE)
        .expect("the drive returns after the stop")
        .unwrap();
    assert_eq!(res.outcome, RunStatus::Aborted);

    let events = read_all(&root.join(".apb/runs").join(&run_id)).unwrap();
    let child = events.iter().find_map(|e| match &e.payload {
        EventPayload::ChildRunStarted { run_id, .. } => Some(run_id.clone()),
        _ => None,
    });
    let child = child.expect("the child run was started");
    assert_eq!(
        run_end(&read_all(&root.join(".apb/runs").join(&child)).unwrap()),
        Some("aborted"),
        "the child ended aborted"
    );
    assert_eq!(
        run_end(&events),
        Some("aborted"),
        "the parent ended aborted, its journal: {events:?}"
    );
}

/// The line `post_control` writes for an `apb stop` as the first entry of
/// an empty queue.
const STOP_LINE: &str = r#"{"seq":0,"cmd":"abort","reason":"stop requested","by":"operator"}"#;

/// The race itself, pinned: the child's script appends the `Abort` an `apb
/// stop` posts to the PARENT's queue (`STOP_LINE`) and exits 1 at once.
/// `APB_TEST_STOP_WATCH_DELAY_MS` holds every watcher's first poll back far
/// past the child's run, so the parent's drive reaches its short-circuit
/// with its `run_cancel` flag unset and the `Abort` unapplied in the queue:
/// only the queue read of `scheduler::stop_landed` sees the stop. Without
/// it the child's failure is routed first and the parent ends `failed`.
#[cfg(unix)]
#[test]
fn an_abort_the_child_left_in_the_parents_queue_ends_the_parent_aborted() {
    use apb_engine::control::ControlEntry;
    use apb_engine::pause::kind::PauseBy;
    let posted = ControlEntry {
        seq: 0,
        cmd: Control::Abort {
            reason: "stop requested".into(),
            by: Some(PauseBy::Operator),
            graceful: false,
        },
    };
    assert_eq!(serde_json::to_string(&posted).unwrap(), STOP_LINE);

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let d = root.display();
    seed_parent_of_child(
        root,
        &format!(
            "p=$(ls -d '{d}/.apb/runs'/parent-* | head -n 1)\n\
             printf '%s\\n' '{STOP_LINE}' >> \"$p/control.jsonl\"\n\
             exit 1\n"
        ),
    );

    let _lock = common::env_lock();
    let _held = common::EnvVar::set("APB_TEST_STOP_WATCH_DELAY_MS", "3000");
    let res = run(root, "parent", None, RunOptions::default()).unwrap();
    assert_eq!(res.outcome, RunStatus::Aborted, "the drive's own result");
    let run_dir = root.join(".apb/runs").join(&res.run_id);
    let events = read_all(&run_dir).unwrap();
    let by = events.iter().find_map(|e| match &e.payload {
        EventPayload::RunAborted { by, .. } => Some(*by),
        EventPayload::RunFinished { .. } => Some(None),
        _ => None,
    });
    assert_eq!(
        by,
        Some(Some(PauseBy::Operator)),
        "the parent ended aborted by the operator, its journal: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(&e.payload, EventPayload::ChildRunStarted { run_id, .. } if read_all(&root.join(".apb/runs").join(run_id)).unwrap().iter().any(|e| matches!(&e.payload, EventPayload::NodeFinished { status, .. } if status == "failed")))),
        "the child's node failed on the script's exit, so the wreckage was there to route: {events:?}"
    );
    // The cursor the drive left is at the line the script wrote: the
    // top-of-loop scan applied it, and nothing else is pending.
    assert_eq!(read_control_cursor(&run_dir).unwrap(), Some(0));
    assert!(read_control_after(&run_dir, Some(0)).unwrap().is_empty());
}

// --- PR 21a: what a stop does to the walk of a profile's chain ---

/// A stub agent that succeeds at once when its argv names the fallback
/// model `opus`, and otherwise counts its call, announces itself and sleeps.
fn chain_agent(dir: &Path) -> String {
    let path = dir.join("chain.sh");
    let d = dir.display();
    let body = format!(
        "#!/bin/sh\nfor a in \"$@\"; do\n  if [ \"$a\" = opus ]; then echo done; exit 0; fi\ndone\necho x >> '{d}/primary_calls'\ntouch '{d}/primary_running'\nsleep {s}\necho done\n",
        s = AGENT_SLEEP_SECS
    );
    fs::write(&path, body).unwrap();
    set_executable(&path);
    path.to_string_lossy().to_string()
}

fn primary_calls(dir: &Path) -> usize {
    fs::read_to_string(dir.join("primary_calls"))
        .map(|s| s.lines().count())
        .unwrap_or(0)
}

fn seed_chain(root: &Path, id: &str, node_extra: &str) {
    seed(root, id);
    let vdir = root.join(".apb/playbooks").join(id).join("1.0.0");
    let yaml = fs::read_to_string(vdir.join("playbook.yaml"))
        .unwrap()
        .replace(
            "prompt: \"do\" }",
            &format!("prompt: \"do\"{node_extra} }}"),
        );
    fs::write(vdir.join("playbook.yaml"), yaml).unwrap();
    common::seed_profile(root, "main", "claude-code", "haiku", &[("claude", "opus")]);
}

fn spawn(root: &Path, id: &str) -> mpsc::Receiver<Result<RunResult, EngineError>> {
    let (tx, rx) = mpsc::channel();
    let (root, id) = (root.to_path_buf(), id.to_string());
    std::thread::spawn(move || {
        let _ = tx.send(run(&root, &id, None, RunOptions::default()));
    });
    rx
}

fn walk_events(root: &Path, run_id: &str) -> (usize, Vec<EventPayload>) {
    let events = read_all(&root.join(".apb/runs").join(run_id)).unwrap();
    let attempts = events
        .iter()
        .filter(
            |e| matches!(&e.payload, EventPayload::AttemptStarted { node, .. } if node == "work"),
        )
        .count();
    let fallbacks = events
        .into_iter()
        .filter(|e| matches!(e.payload, EventPayload::FallbackTriggered { .. }))
        .map(|e| e.payload)
        .collect();
    (attempts, fallbacks)
}

/// Card A3: an abort during the primary ends the walk. No transition, no
/// fallback attempt.
#[cfg(unix)]
#[test]
fn an_abort_during_the_primary_ends_the_chain_walk() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed_chain(root, "abortchain", "");
    let _env = AgentEnv::set(&chain_agent(root));
    let rx = spawn(root, "abortchain");
    let run_id = find_run_id(root, "abortchain-");
    poll_until("the primary to start", || {
        root.join("primary_running").is_file().then_some(())
    });
    stop_run(root, &run_id).unwrap();
    let res = rx.recv_timeout(ABORT_DEADLINE).unwrap().unwrap();
    assert_eq!(res.outcome, RunStatus::Aborted);
    let (attempts, fallbacks) = walk_events(root, &run_id);
    assert_eq!(attempts, 1, "no fallback attempt after an abort");
    assert!(fallbacks.is_empty(), "no transition after an abort");
}

/// Card A3: a `--now` pause during the primary ends the walk the same way;
/// the attempt status reads `interrupted` like an abort's.
#[cfg(unix)]
#[test]
fn a_now_pause_during_the_primary_ends_the_chain_walk() {
    use apb_engine::pause::{PauseBy, PauseMode, PauseRequest, request_pause};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed_chain(root, "pausechain", "");
    let _env = AgentEnv::set(&chain_agent(root));
    unsafe { std::env::set_var("APB_PAUSE_GRACE_MS", "200") };
    let rx = spawn(root, "pausechain");
    let run_id = find_run_id(root, "pausechain-");
    poll_until("the primary to start", || {
        root.join("primary_running").is_file().then_some(())
    });
    request_pause(
        root,
        &run_id,
        &PauseRequest {
            by: Some(PauseBy::Operator),
            mode: PauseMode::Now,
            ..PauseRequest::default()
        },
    )
    .unwrap();
    let res = rx.recv_timeout(ABORT_DEADLINE).unwrap().unwrap();
    unsafe { std::env::remove_var("APB_PAUSE_GRACE_MS") };
    assert_eq!(res.outcome, RunStatus::Paused);
    let (attempts, fallbacks) = walk_events(root, &run_id);
    assert_eq!(attempts, 1, "no fallback attempt after a pause");
    assert!(fallbacks.is_empty(), "no transition after a pause");
}

/// Card A3: a supervisor interrupt is no stop of the run. The walk goes on
/// to the fallback, and the transition names the interrupt.
#[cfg(unix)]
#[test]
fn a_supervisor_interrupt_falls_back_as_supervisor_interrupted() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed_chain(root, "interruptchain", ", max_retries: 1");
    let _env = AgentEnv::set(&chain_agent(root));
    let rx = spawn(root, "interruptchain");
    let run_id = find_run_id(root, "interruptchain-");
    let run_dir = root.join(".apb/runs").join(&run_id);
    // Interrupt every primary attempt once it runs, until the drive ends.
    let mut interrupted = 0;
    let deadline = Instant::now() + POLL_DEADLINE * 3;
    let res = loop {
        if let Ok(res) = rx.try_recv() {
            break res.unwrap();
        }
        assert!(Instant::now() < deadline, "the drive did not end");
        if primary_calls(root) > interrupted && root.join("primary_running").is_file() {
            fs::remove_file(root.join("primary_running")).unwrap();
            apb_engine::control::post_control(
                &run_dir,
                Control::Interrupt {
                    reason: "wedged".into(),
                    node: None,
                },
            )
            .unwrap();
            interrupted += 1;
        }
        std::thread::sleep(POLL_STEP);
    };
    assert_eq!(res.outcome, RunStatus::Succeeded);
    let events = read_all(&run_dir).unwrap();
    let (fallback_seq_entry, last_primary_seq) = {
        let starts: Vec<_> = events
            .iter()
            .filter_map(|e| match &e.payload {
                EventPayload::AttemptStarted { node, exec, .. } if node == "work" => {
                    Some((e.seq, exec.clone().and_then(|x| x.entered)))
                }
                _ => None,
            })
            .collect();
        (starts.last().unwrap().1.clone(), starts[starts.len() - 2].0)
    };
    let entry = fallback_seq_entry.expect("the fallback's first attempt names its entry");
    assert_eq!(entry.from_step, 0);
    assert_eq!(entry.closed_attempt, last_primary_seq);
    assert_eq!(entry.reason.as_str(), "supervisor_interrupted");
    let (_, fallbacks) = walk_events(root, &run_id);
    assert!(
        matches!(
            fallbacks.as_slice(),
            [EventPayload::FallbackTriggered { reason: Some(r), .. }]
                if r.as_str() == "supervisor_interrupted"
        ),
        "{fallbacks:?}"
    );
}

// ---- Graceful engine aborts (routine operations, D0) ----

const SCRIPT_WF: &str = r#"
schema: 1
id: gracefulstop
name: Graceful Stop
version: 1.0.0
nodes:
  - { id: start, type: start }
  - { id: s, type: script, script: "scripts/s.sh", runner: sh }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: s }
  - { from: s, to: done }
"#;

/// A script that announces itself, records a SIGTERM as `term_seen` and
/// sleeps far longer than the test waits.
fn seed_trapping_script(root: &Path) {
    init_project(root).unwrap();
    let vdir = root.join(".apb/playbooks/gracefulstop/1.0.0");
    fs::create_dir_all(vdir.join("scripts")).unwrap();
    fs::write(vdir.join("playbook.yaml"), SCRIPT_WF).unwrap();
    fs::write(root.join(".apb/playbooks/gracefulstop/current"), "1.0.0").unwrap();
    let d = root.display();
    fs::write(
        vdir.join("scripts/s.sh"),
        format!(
            "trap 'touch \"{d}/term_seen\"; exit 1' TERM\ntouch \"{d}/s_running\"\nsleep 30 & wait $!\necho ok\n"
        ),
    )
    .unwrap();
    common::seed_main(root);
}

/// Sets the given variables for the guard's life, under the env lock.
struct VarsEnv {
    _lock: std::sync::MutexGuard<'static, ()>,
    keys: Vec<&'static str>,
}

impl VarsEnv {
    fn set(vars: &[(&'static str, &str)]) -> Self {
        let lock = common::env_lock();
        for (k, v) in vars {
            unsafe { std::env::set_var(k, v) };
        }
        Self {
            _lock: lock,
            keys: vars.iter().map(|(k, _)| *k).collect(),
        }
    }
}

impl Drop for VarsEnv {
    fn drop(&mut self) {
        for k in &self.keys {
            unsafe { std::env::remove_var(k) };
        }
    }
}

const ENGINE_REASON: &str = "deadline_exceeded: the run passed its deadline of 1m";

fn graceful(due: Option<apb_engine::stop::StopDue<'_>>) -> StopRequest<'_> {
    StopRequest {
        by: apb_engine::pause::kind::PauseBy::Engine,
        reason: ENGINE_REASON,
        graceful: true,
        due,
    }
}

/// Starts the trapping script run and waits until the script runs.
fn graceful_run(root: &Path) -> (String, mpsc::Receiver<Result<RunResult, EngineError>>) {
    seed_trapping_script(root);
    let (tx, rx) = mpsc::channel();
    let r = root.to_path_buf();
    std::thread::spawn(move || {
        let _ = tx.send(run(&r, "gracefulstop", None, RunOptions::default()));
    });
    let run_id = find_run_id(root, "gracefulstop-");
    poll_until("the script to start", || {
        root.join("s_running").is_file().then_some(())
    });
    (run_id, rx)
}

/// A graceful engine abort sends SIGTERM first and ends the run aborted
/// with its own reason, by the engine.
#[cfg(unix)]
#[test]
fn graceful_abort_sends_sigterm_first() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let _env = VarsEnv::set(&[("APB_PAUSE_GRACE_MS", "3000")]);
    let (run_id, rx) = graceful_run(root);
    let outcome = stop_run_with(root, &run_id, &graceful(None)).unwrap();
    assert_eq!(outcome, StopOutcome::SignaledLiveDriver);
    let res = rx.recv_timeout(ABORT_DEADLINE).unwrap().unwrap();
    assert_eq!(res.outcome, RunStatus::Aborted);
    assert!(
        root.join("term_seen").is_file(),
        "the script must get SIGTERM before any SIGKILL"
    );
    let events = read_all(&root.join(".apb/runs").join(&run_id)).unwrap();
    let aborted = events.iter().find_map(|e| match &e.payload {
        EventPayload::RunAborted { reason, by } => Some((reason.clone(), *by)),
        _ => None,
    });
    assert_eq!(
        aborted,
        Some((
            ENGINE_REASON.to_string(),
            Some(apb_engine::pause::kind::PauseBy::Engine)
        ))
    );
}

/// The attempt a graceful abort kills closes as an abort, never as a pause:
/// no `run_paused`, the node is finished, and the interrupted attempt is
/// followed by the run's abort.
#[cfg(unix)]
#[test]
fn a_graceful_abort_closes_the_attempt_as_aborted() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let _env = VarsEnv::set(&[("APB_PAUSE_GRACE_MS", "300")]);
    let (run_id, rx) = graceful_run(root);
    stop_run_with(root, &run_id, &graceful(None)).unwrap();
    let res = rx.recv_timeout(ABORT_DEADLINE).unwrap().unwrap();
    assert_eq!(res.outcome, RunStatus::Aborted);
    let events = read_all(&root.join(".apb/runs").join(&run_id)).unwrap();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.payload, EventPayload::RunPaused { .. })),
        "a graceful abort read as a pause"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(&e.payload, EventPayload::NodeFinished { node, .. } if node == "s")),
        "the node is left open, as a pause leaves it for a resume"
    );
    let interrupted = events.iter().position(|e| {
        matches!(&e.payload, EventPayload::AttemptFinished { status, .. } if status == "interrupted")
    });
    let aborted = events
        .iter()
        .position(|e| matches!(e.payload, EventPayload::RunAborted { .. }));
    if let Some(i) = interrupted {
        assert!(aborted.is_some_and(|a| a > i));
    }
}

/// `apb stop` stays immediate: its control line carries no `graceful`.
#[test]
fn apb_stop_stays_immediate() {
    let dir = tempfile::tempdir().unwrap();
    let run_dir = seed_abandoned_run(dir.path(), "stopflow-imm");
    stop_run(dir.path(), "stopflow-imm").unwrap();
    let text = fs::read_to_string(run_dir.join("control.jsonl")).unwrap();
    assert!(text.contains("\"abort\""), "{text}");
    assert!(!text.contains("graceful"), "{text}");
}

/// A stop whose condition does not hold under the event lock writes
/// nothing: no control line, no event.
#[test]
fn a_stop_that_is_not_due_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let run_dir = seed_abandoned_run(dir.path(), "stopflow-nd");
    let before = fs::read(run_dir.join("events.jsonl")).unwrap();
    let never = |_: &[apb_engine::event::Event]| false;
    let outcome = stop_run_with(dir.path(), "stopflow-nd", &graceful(Some(&never))).unwrap();
    assert_eq!(outcome, StopOutcome::NotDue);
    assert!(!run_dir.join("control.jsonl").exists());
    assert_eq!(fs::read(run_dir.join("events.jsonl")).unwrap(), before);
    // With the condition holding, the dead run is finalized with the reason.
    let always = |_: &[apb_engine::event::Event]| true;
    let outcome = stop_run_with(dir.path(), "stopflow-nd", &graceful(Some(&always))).unwrap();
    assert_eq!(outcome, StopOutcome::FinalizedDeadRun);
    let text = fs::read_to_string(run_dir.join("control.jsonl")).unwrap();
    assert!(text.contains("\"graceful\":true"), "{text}");
}
