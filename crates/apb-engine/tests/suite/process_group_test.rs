use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use apb_engine::adapter::{AgentAdapter, AgentTask, CliAdapter, ErrorClass};
use apb_engine::invocation::builtin;

// An agent that spawns a background descendant (grandchild), records its pid in
// the working directory, and sleeps. We check that the timeout tears down the WHOLE
// process group, not just the direct child: the grandchild must be dead after kill.
fn write_spawning_agent(dir: &Path) -> String {
    let path = dir.join("spawner.sh");
    // sleep 300 & - a background grandchild that outlives the 30 s poll of
    // `assert_grandchild_dead` by far, so one the kill missed is still alive
    // when the poll ends; its pid goes to grandchild.pid; then the agent
    // itself sleeps.
    fs::write(
        &path,
        "#!/bin/sh\nsleep 300 &\necho $! > grandchild.pid\nsleep 30\n",
    )
    .unwrap();
    let mut p = fs::metadata(&path).unwrap().permissions();
    p.set_mode(0o755);
    fs::set_permissions(&path, p).unwrap();
    path.to_string_lossy().to_string()
}

fn pid_alive(pid: &str) -> bool {
    // kill -0 <pid>: code 0 if the process is alive, nonzero otherwise.
    Command::new("kill")
        .arg("-0")
        .arg(pid)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Kills the grandchild on drop unless [`assert_grandchild_dead`] saw it
/// gone, so a failing test never leaves a `sleep 300` behind. It kills only
/// a pid that is still a `sleep`, never a process that reused the pid.
struct GrandchildGuard {
    pid_file: std::path::PathBuf,
    gone: std::cell::Cell<bool>,
}

impl GrandchildGuard {
    fn new(work: &Path) -> Self {
        GrandchildGuard {
            pid_file: work.join("grandchild.pid"),
            gone: std::cell::Cell::new(false),
        }
    }
}

impl Drop for GrandchildGuard {
    fn drop(&mut self) {
        if self.gone.get() {
            return;
        }
        let Ok(pid) = fs::read_to_string(&self.pid_file) else {
            return;
        };
        let pid = pid.trim();
        let comm = Command::new("ps")
            .args(["-o", "comm=", "-p", pid])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        if comm.ends_with("sleep") {
            let _ = Command::new("kill").args(["-9", pid]).status();
        }
    }
}

fn assert_grandchild_dead(work: &Path, guard: &GrandchildGuard) {
    let Ok(pid) = fs::read_to_string(work.join("grandchild.pid")) else {
        panic!(
            "the agent was stopped before it started its grandchild (no grandchild.pid): \
             the machine was too slow for the node timeout, nothing was proven"
        );
    };
    let pid = pid.trim();
    assert!(!pid.is_empty(), "empty grandchild pid");

    // Give SIGKILL time to propagate through the group and get reaped (the grandchild
    // becomes an orphan adopted by init/launchd). `kill -0` counts a zombie
    // as alive until init reaps it, so the poll allows up to 30 s and ends as
    // soon as the pid is gone.
    let started = Instant::now();
    let mut alive = true;
    while started.elapsed() < Duration::from_secs(30) {
        if !pid_alive(pid) {
            alive = false;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    guard.gone.set(!alive);
    assert!(
        !alive,
        "grandchild pid {pid} survived tear-down: process tree not killed"
    );
}

fn agent_task<'a>(
    work: &'a Path,
    timeout: Option<Duration>,
    policy: &'a apb_engine::adapter::SpawnEnv,
) -> AgentTask<'a> {
    AgentTask {
        prompt: "go",
        untrusted_section: None,
        model: "haiku",
        workdir: work,
        timeout,
        stream_log: None,
        soul: None,
        grant_autonomy: false,
        spawn_env: policy,
        interactive: false,
        report_contract: true,
        node: "test",
        agent: "claude",
        extract: None,
        status_file: None,
        hermetic_settings: None,
        transcript_dir: None,
        output_limits: Default::default(),
    }
}

#[test]
fn timeout_kills_whole_process_tree() {
    let bindir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let guard = GrandchildGuard::new(work.path());
    let prog = write_spawning_agent(bindir.path());
    let ad = CliAdapter {
        program: prog,
        spec: builtin("claude").unwrap(),
    };
    let policy = Default::default();

    // The script starts its grandchild and writes its pid as its first two
    // commands; a 5 s node timeout leaves a slow machine room for that and
    // still ends the agent's own 30 s sleep.
    let err = ad
        .run(&agent_task(
            work.path(),
            Some(Duration::from_secs(5)),
            &policy,
        ))
        .unwrap_err();
    assert!(matches!(err.class, ErrorClass::Timeout), "got: {err:?}");
    assert_grandchild_dead(work.path(), &guard);
}

/// Issue 45 finding 11: cancel and timeout share `proc::stop_process_tree`. A
/// mid-run cancel flag must tear down the whole attempt process group the same
/// way a node timeout does, so no grandchild of the cancelled attempt survives.
#[test]
fn cancel_kills_whole_process_tree() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    let bindir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let guard = GrandchildGuard::new(work.path());
    let prog = write_spawning_agent(bindir.path());
    let ad = CliAdapter {
        program: prog,
        spec: builtin("claude").unwrap(),
    };
    let policy = Default::default();
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_flag = Arc::clone(&cancel);
    let pid_file = work.path().join("grandchild.pid");

    // Wait until the agent has written grandchild.pid, then cancel. Without
    // that barrier a fast cancel could race the spawn and the assertion would
    // have no pid to check.
    thread::spawn(move || {
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(5) {
            if pid_file.is_file() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        cancel_flag.store(true, Ordering::Relaxed);
    });

    let err = ad
        .run_cancellable(
            &agent_task(work.path(), None, &policy),
            &cancel,
            None,
            None,
            None,
            None,
        )
        .unwrap_err();
    assert!(
        matches!(err.class, ErrorClass::Transport) && err.message.contains("cancelled"),
        "got: {err:?}"
    );
    assert_grandchild_dead(work.path(), &guard);
}
