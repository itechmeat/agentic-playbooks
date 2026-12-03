//! Host execution mode (0.23.0) through the binary: `apb run --execution
//! host`, `apb tasks` list and submit, resume around a dead driver, and a
//! whole run driven by a stub MCP client over stdio that acts as the host.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use apb_engine::event::{EventPayload, read_all};
use serde_json::{Value, json};

const TWO_NODES: &str = r#"
schema: 1
id: hm
name: Host mode
version: 1.0.0
defaults:
  profile: main
nodes:
  - { id: start, type: start }
  - { id: plan, type: agent_task, prompt: "Plan it" }
  - { id: build, type: agent_task, prompt: "Build from {{nodes.plan.output}}" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: plan }
  - { from: plan, to: build }
  - { from: build, to: done }
"#;

fn seed(root: &Path) {
    seed_with(root, TWO_NODES);
}

fn seed_with(root: &Path, playbook: &str) {
    crate::common::apb_std()
        .arg("init")
        .current_dir(root)
        .output()
        .unwrap();
    let v = root.join(".apb/playbooks/hm/1.0.0");
    fs::create_dir_all(&v).unwrap();
    fs::write(v.join("playbook.yaml"), playbook).unwrap();
    fs::write(root.join(".apb/playbooks/hm/current"), "1.0.0").unwrap();
    let p = root.join(".apb/profiles/main");
    fs::create_dir_all(&p).unwrap();
    // An agent that does not exist: host mode must never try to spawn it.
    fs::write(
        p.join("profile.yaml"),
        "name: main\ndescription: d\nexecutor:\n  agent: claude-code\n  model: haiku\n",
    )
    .unwrap();
    fs::write(p.join("SOUL.md"), "You plan and build.").unwrap();
}

fn poll<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn run_dir(root: &Path, run_id: &str) -> PathBuf {
    root.join(".apb/runs").join(run_id)
}

fn tasks_json(root: &Path, run_id: &str) -> Vec<Value> {
    let out = crate::common::apb_std()
        .args(["tasks", run_id, "--json"])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice::<Vec<Value>>(&out.stdout).unwrap()
}

fn task_of(root: &Path, run_id: &str, node: &str) -> Value {
    poll(&format!("a host task of {node}"), || {
        tasks_json(root, run_id)
            .into_iter()
            .find(|t| t["node"] == node)
    })
}

fn submit(root: &Path, run_id: &str, task_id: &str, reply: &str) {
    let file = root.join(format!("reply-{task_id}.md"));
    fs::write(&file, reply).unwrap();
    let out = crate::common::apb_std()
        .args(["tasks", "submit", run_id, task_id, "--status", "succeeded"])
        .arg("--output-file")
        .arg(&file)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "submit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn start_detached(root: &Path) -> String {
    let out = crate::common::apb_std()
        .args(["run", "hm", "--execution", "host", "--detach"])
        .current_dir(root)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        out.status.success(),
        "{stdout} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("apb tasks"),
        "names where tasks wait: {stdout}"
    );
    stdout
        .lines()
        .find_map(|l| l.strip_prefix("run started: "))
        .expect("run id")
        .trim()
        .to_string()
}

fn wait_outcome(root: &Path, run_id: &str) -> String {
    let dir = run_dir(root, run_id);
    poll("the run to finish", || {
        read_all(&dir)
            .ok()?
            .iter()
            .rev()
            .find_map(|e| match &e.payload {
                EventPayload::RunFinished { outcome } => Some(outcome.clone()),
                _ => None,
            })
    })
}

fn requested_ids(root: &Path, run_id: &str) -> Vec<String> {
    read_all(&run_dir(root, run_id))
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.payload {
            EventPayload::HostTaskRequested { task_id, .. } => Some(task_id),
            _ => None,
        })
        .collect()
}

#[test]
fn apb_tasks_lists_and_submits_until_the_run_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed(root);
    let run_id = start_detached(root);
    // Stops the detached driver (and any a resume started) at the end, so
    // a run left waiting on a host task does not outlive the test.
    let _guard = crate::common::RunGuard::new(root, &run_id);
    let plan = task_of(root, &run_id, "plan");
    assert_eq!(plan["role_prompt"], "You plan and build.");
    // The human-readable listing names the task and how to answer it.
    let listing = crate::common::apb_std()
        .args(["tasks"])
        .current_dir(root)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&listing.stdout);
    assert!(text.contains(plan["task_id"].as_str().unwrap()), "{text}");
    assert!(text.contains("apb tasks submit"), "{text}");
    // `--full` (and `--json`) state how the host executes the task.
    let contract = apb_engine::host_task::EXECUTION_CONTRACT;
    let full = crate::common::apb_std()
        .args(["tasks", "--full"])
        .current_dir(root)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&full.stdout);
    assert!(text.contains(&format!("execution: {contract}")), "{text}");
    assert_eq!(plan["execution_note"], contract);
    submit(root, &run_id, plan["task_id"].as_str().unwrap(), "PLAN-7");
    let build = task_of(root, &run_id, "build");
    assert!(
        build["prompt"]
            .as_str()
            .unwrap()
            .contains("Build from PLAN-7")
    );
    submit(root, &run_id, build["task_id"].as_str().unwrap(), "built");
    assert_eq!(wait_outcome(root, &run_id), "succeeded");
    // A second submission of a closed task is refused.
    let again = crate::common::apb_std()
        .args([
            "tasks",
            "submit",
            &run_id,
            plan["task_id"].as_str().unwrap(),
        ])
        .args(["--status", "succeeded", "--output-file", "-"])
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .and_then(|mut c| {
            c.stdin.take().unwrap().write_all(b"replayed reply")?;
            c.wait_with_output()
        })
        .unwrap();
    assert!(!again.status.success());
    // Refused as a replay, not for an unrelated reason such as empty input.
    let err = String::from_utf8_lossy(&again.stderr);
    assert!(
        err.contains("already submitted") || err.contains("not pending"),
        "{err}"
    );
}

/// A failed script whose failure the playbook routes to a handler agent
/// step: the handler's host task names the earlier failure.
const ROUTED_FAILURE: &str = r#"
schema: 2
id: hm
name: Host mode
version: 1.0.0
defaults:
  profile: main
  on_failure: report
nodes:
  - { id: start, type: start }
  - { id: check, type: script, script: "scripts/check.sh", runner: sh }
  - { id: report, type: agent_task, prompt: "Report the failure" }
  - { id: done, type: finish, outcome: success }
  - { id: lost, type: finish, outcome: failure }
edges:
  - { from: start, to: check }
  - { from: check, to: done }
  - { from: report, to: lost }
"#;

#[test]
fn apb_tasks_names_an_earlier_failure() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed_with(root, ROUTED_FAILURE);
    let scripts = root.join(".apb/playbooks/hm/1.0.0/scripts");
    fs::create_dir_all(&scripts).unwrap();
    fs::write(scripts.join("check.sh"), "echo 'gate refused'\nexit 1\n").unwrap();
    let run_id = start_detached(root);
    let _guard = crate::common::RunGuard::new(root, &run_id);
    let report = task_of(root, &run_id, "report");
    assert_eq!(
        report["failed_before"],
        json!([{ "node": "check", "status": "failed" }])
    );
    assert_eq!(report["failure_note"], apb_engine::host_task::FAILURE_NOTE);
    for args in [
        vec!["tasks", run_id.as_str()],
        vec!["tasks", &run_id, "--full"],
    ] {
        let out = crate::common::apb_std()
            .args(&args)
            .current_dir(root)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            text.contains("  failed before: node check (failed)"),
            "{args:?}: {text}"
        );
        assert!(
            text.contains(&format!("  note: {}", apb_engine::host_task::FAILURE_NOTE)),
            "{args:?}: {text}"
        );
    }
    submit(
        root,
        &run_id,
        report["task_id"].as_str().unwrap(),
        "reported",
    );
    assert_eq!(wait_outcome(root, &run_id), "failed");
}

#[test]
fn apb_tasks_labels_a_fallback_hint_with_its_source_and_reason() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed(root);
    fs::write(
        root.join(".apb/profiles/main/profile.yaml"),
        "name: main\ndescription: d\nexecutor:\n  agent: claude-code\n  model: haiku\n  fallbacks:\n    - { agent: claude, model: sonnet }\n",
    )
    .unwrap();
    let run_id = start_detached(root);
    // Stops the detached driver (and any a resume started) at the end, so
    // a run left waiting on a host task does not outlive the test.
    let _guard = crate::common::RunGuard::new(root, &run_id);
    let plan = task_of(root, &run_id, "plan");
    let plan_id = plan["task_id"].as_str().unwrap().to_string();
    let out = crate::common::apb_std()
        .args(["tasks", "submit", &run_id, &plan_id, "--status", "failed"])
        .args(["--output-file", "-"])
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .and_then(|mut c| {
            c.stdin.take().unwrap().write_all(b"could not")?;
            c.wait_with_output()
        })
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let fallback = poll("the fallback task", || {
        tasks_json(root, &run_id)
            .into_iter()
            .find(|t| t["task_id"] != plan_id.as_str())
    });
    assert_eq!(fallback["model_hint"], "sonnet");
    assert_eq!(
        fallback["hint_source"],
        json!({ "kind": "fallback", "index": 1, "of": 1, "profile": "main" })
    );
    assert_eq!(
        fallback["fallback_of"],
        json!({ "attempt": 1, "reason": "agent_failed" })
    );
    let listing = crate::common::apb_std()
        .args(["tasks", &run_id])
        .current_dir(root)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&listing.stdout);
    let header = format!(
        "{run_id}  {}  node plan  attempt 2  advisory: model hint sonnet (fallback 1 of 1 declared by profile main after attempt 1 reported failure; the host picks its own model)",
        fallback["task_id"].as_str().unwrap()
    );
    assert!(
        text.lines().any(|l| l == header),
        "expected `{header}` in:\n{text}"
    );
    // `--model` journals the model the host reports it ran on.
    let fallback_id = fallback["task_id"].as_str().unwrap();
    let file = root.join("reply.md");
    fs::write(&file, "built").unwrap();
    let out = crate::common::apb_std()
        .args([
            "tasks",
            "submit",
            &run_id,
            fallback_id,
            "--status",
            "succeeded",
        ])
        .arg("--output-file")
        .arg(&file)
        .args(["--model", "  host-model-x  "])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let model = poll("the submission event", || {
        read_all(&run_dir(root, &run_id))
            .ok()?
            .into_iter()
            .find_map(|e| match e.payload {
                EventPayload::HostTaskSubmitted { task_id, model, .. }
                    if task_id == fallback_id =>
                {
                    Some(model)
                }
                _ => None,
            })
    });
    assert_eq!(model.as_deref(), Some("host-model-x"));
}

fn kill_driver(root: &Path, run_id: &str) {
    let dir = run_dir(root, run_id);
    let pid = poll("driver.pid", || apb_engine::driver::read_driver_pid(&dir));
    crate::common::sig::kill_pid(pid);
    poll("the driver to die", || {
        (!apb_engine::liveness::pid_is_live(pid)).then_some(())
    });
}

fn resume(root: &Path, run_id: &str) {
    let out = crate::common::apb_std()
        .args(["resume", run_id])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "resume failed: {} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn a_resume_before_submission_re_exposes_the_same_task() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed(root);
    let run_id = start_detached(root);
    // Stops the detached driver (and any a resume started) at the end, so
    // a run left waiting on a host task does not outlive the test.
    let _guard = crate::common::RunGuard::new(root, &run_id);
    let plan = task_of(root, &run_id, "plan");
    let id = plan["task_id"].as_str().unwrap().to_string();
    kill_driver(root, &run_id);
    resume(root, &run_id);
    // The new driver adopted the open task: same id, no second one.
    poll("the adopted request", || {
        (requested_ids(root, &run_id).len() == 2).then_some(())
    });
    assert_eq!(requested_ids(root, &run_id), vec![id.clone(), id.clone()]);
    assert_eq!(task_of(root, &run_id, "plan")["task_id"], id.as_str());
    submit(root, &run_id, &id, "PLAN");
    let build = task_of(root, &run_id, "build");
    submit(root, &run_id, build["task_id"].as_str().unwrap(), "built");
    assert_eq!(wait_outcome(root, &run_id), "succeeded");
}

/// A detached resume carries a person's deadline grant to the driver it
/// spawns: a host-mode run resumes in a detached `__drive-run`, and that
/// child journals the grant on its `run_resumed`, guard first.
#[test]
fn a_detached_resume_carries_the_grant() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed(root);
    let run_id = start_detached(root);
    let _guard = crate::common::RunGuard::new(root, &run_id);
    task_of(root, &run_id, "plan");
    kill_driver(root, &run_id);
    let out = crate::common::apb_std()
        .args(["resume", &run_id, "--deadline", "5m"])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let granted = poll("the granted run_resumed", || {
        read_all(&run_dir(root, &run_id))
            .ok()?
            .into_iter()
            .find_map(|e| match e.payload {
                EventPayload::RunResumed { deadline, .. } => deadline,
                _ => None,
            })
    });
    assert_eq!(
        granted.source,
        apb_engine::run_deadline::DeadlineSource::Resume
    );
    assert!(granted.total_ms >= 300_000, "{granted:?}");
    let ev = read_all(&run_dir(root, &run_id)).unwrap();
    assert!(ev.iter().any(|e| matches!(&e.payload,
        EventPayload::RunGuard { requires } if requires.iter().any(|r| r == "deadline"))));
}

#[test]
fn a_resume_after_submission_consumes_it_without_a_new_task() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed(root);
    let run_id = start_detached(root);
    // Stops the detached driver (and any a resume started) at the end, so
    // a run left waiting on a host task does not outlive the test.
    let _guard = crate::common::RunGuard::new(root, &run_id);
    let plan = task_of(root, &run_id, "plan");
    let id = plan["task_id"].as_str().unwrap().to_string();
    kill_driver(root, &run_id);
    // The host submits while no driver runs.
    submit(root, &run_id, &id, "PLAN-OFFLINE");
    resume(root, &run_id);
    let build = task_of(root, &run_id, "build");
    assert!(
        build["prompt"]
            .as_str()
            .unwrap()
            .contains("Build from PLAN-OFFLINE")
    );
    let plan_tasks: Vec<String> = requested_ids(root, &run_id)
        .into_iter()
        .filter(|t| t.starts_with("plan-"))
        .collect();
    assert!(
        plan_tasks.iter().all(|t| *t == id),
        "no new plan task: {plan_tasks:?}"
    );
    submit(root, &run_id, build["task_id"].as_str().unwrap(), "built");
    assert_eq!(wait_outcome(root, &run_id), "succeeded");
}

/// Resumed with `require_verdict`, the attempt's prompt changes (the
/// interruption note, the status-file path of a restarted attempt counter):
/// the open task is still the one re-exposed, alone.
#[test]
fn a_require_verdict_resume_re_exposes_only_the_open_task() {
    for submit_offline in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        seed_with(
            root,
            &TWO_NODES.replace(
                "prompt: \"Plan it\" }",
                "prompt: \"Plan it\", require_verdict: true }",
            ),
        );
        let run_id = start_detached(root);
        // Stops the detached driver (and any a resume started) at the end, so
        // a run left waiting on a host task does not outlive the test.
        let _guard = crate::common::RunGuard::new(root, &run_id);
        let plan = task_of(root, &run_id, "plan");
        let id = plan["task_id"].as_str().unwrap().to_string();
        kill_driver(root, &run_id);
        if submit_offline {
            submit(root, &run_id, &id, "PLAN-OFFLINE");
        }
        resume(root, &run_id);
        let build = if submit_offline {
            task_of(root, &run_id, "build")
        } else {
            poll("the adopted request", || {
                (requested_ids(root, &run_id).len() == 2).then_some(())
            });
            let pending: Vec<String> = tasks_json(root, &run_id)
                .iter()
                .map(|t| t["task_id"].as_str().unwrap().to_string())
                .collect();
            assert_eq!(pending, vec![id.clone()], "only the open task");
            submit(root, &run_id, &id, "PLAN-LATER");
            task_of(root, &run_id, "build")
        };
        let expected = if submit_offline {
            "Build from PLAN-OFFLINE"
        } else {
            "Build from PLAN-LATER"
        };
        assert!(
            build["prompt"].as_str().unwrap().contains(expected),
            "{}",
            build["prompt"]
        );
        let plan_tasks: Vec<String> = requested_ids(root, &run_id)
            .into_iter()
            .filter(|t| t.starts_with("plan-"))
            .collect();
        assert!(
            plan_tasks.iter().all(|t| *t == id),
            "no new plan task: {plan_tasks:?}"
        );
        submit(root, &run_id, build["task_id"].as_str().unwrap(), "built");
        assert_eq!(wait_outcome(root, &run_id), "succeeded");
    }
}

#[test]
fn the_kill_switch_over_execution_host_is_said_on_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed(root);
    // The forced cli run spawns the profile's CLI: a stub that answers.
    let agent = root.join("agent.sh");
    fs::write(&agent, "#!/bin/sh\necho ok\n").unwrap();
    let mut perm = fs::metadata(&agent).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perm, 0o755);
    fs::set_permissions(&agent, perm).unwrap();
    let out = crate::common::apb_std()
        .args(["run", "hm", "--execution", "host"])
        .env("APB_EXECUTION", "cli")
        .env("APB_AGENT_CMD", &agent)
        .current_dir(root)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("execution: host was requested")
            && stderr.contains("APB_EXECUTION=cli forces cli"),
        "{stderr}"
    );
}

#[test]
fn apb_tasks_never_prints_terminal_escapes_from_a_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed(root);
    let run_id = start_detached(root);
    // Stops the detached driver (and any a resume started) at the end, so
    // a run left waiting on a host task does not outlive the test.
    let _guard = crate::common::RunGuard::new(root, &run_id);
    let plan = task_of(root, &run_id, "plan");
    let id = plan["task_id"].as_str().unwrap();
    // A prompt embeds upstream agent output: plant an escape sequence.
    let prompt = run_dir(root, &run_id)
        .join("tasks")
        .join(id)
        .join("prompt.md");
    fs::write(&prompt, "Plan it \x1b]0;pwn\x07 now\nsecond line").unwrap();
    fs::write(
        run_dir(root, &run_id)
            .join("tasks")
            .join(id)
            .join("role.md"),
        "role \x1b[2J",
    )
    .unwrap();
    for args in [
        vec!["tasks", run_id.as_str()],
        vec!["tasks", run_id.as_str(), "--full"],
    ] {
        let out = crate::common::apb_std()
            .args(&args)
            .current_dir(root)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{args:?}");
        assert!(!stdout.contains('\x1b'), "{args:?}: {stdout:?}");
        assert!(!stdout.contains('\x07'), "{args:?}: {stdout:?}");
        assert!(stdout.contains("Plan it"), "{args:?}: {stdout}");
    }
    // `--full` keeps the prompt's lines; `--json` stays raw.
    let full = crate::common::apb_std()
        .args(["tasks", run_id.as_str(), "--full"])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&full.stdout).contains(" now\nsecond line"));
    let raw = tasks_json(root, &run_id);
    assert!(raw[0]["prompt"].as_str().unwrap().contains('\x1b'));
    submit(root, &run_id, id, "PLAN");
    let build = task_of(root, &run_id, "build");
    submit(root, &run_id, build["task_id"].as_str().unwrap(), "built");
    assert_eq!(wait_outcome(root, &run_id), "succeeded");
}

#[test]
fn apb_wait_on_a_host_task_names_apb_tasks() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed(root);
    let run_id = start_detached(root);
    // Stops the detached driver (and any a resume started) at the end, so
    // a run left waiting on a host task does not outlive the test.
    let _guard = crate::common::RunGuard::new(root, &run_id);
    let plan = task_of(root, &run_id, "plan");
    let out = crate::common::apb_std()
        .args(["wait", run_id.as_str(), "--timeout", "30"])
        .current_dir(root)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(3), "{stdout}");
    assert!(
        stdout.contains(&format!("apb tasks {run_id}")),
        "names where the tasks wait: {stdout}"
    );
    assert!(!stdout.contains("supervisor decision"), "{stdout}");
    submit(root, &run_id, plan["task_id"].as_str().unwrap(), "PLAN");
    let build = task_of(root, &run_id, "build");
    submit(root, &run_id, build["task_id"].as_str().unwrap(), "built");
    assert_eq!(wait_outcome(root, &run_id), "succeeded");
}

#[test]
fn doctor_states_the_execution_mode() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());
    let out = crate::common::apb_std()
        .arg("doctor")
        .current_dir(dir.path())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("execution") && text.contains("cli by default"),
        "{text}"
    );
}

// --- A stub MCP client as the host ------------------------------------------

struct Mcp {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    rx: mpsc::Receiver<String>,
    next_id: u64,
}

impl Mcp {
    fn start(root: &Path) -> Self {
        let mut child = crate::common::apb_std()
            .arg("mcp")
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel::<String>();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            while reader.read_line(&mut line).map(|n| n > 0).unwrap_or(false) {
                if tx.send(line.clone()).is_err() {
                    break;
                }
                line.clear();
            }
        });
        let mut m = Mcp {
            child,
            stdin,
            rx,
            next_id: 1,
        };
        m.request(
            "initialize",
            json!({"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"stub-host","version":"0"}}),
        );
        writeln!(
            m.stdin,
            "{}",
            json!({"jsonrpc":"2.0","method":"notifications/initialized"})
        )
        .unwrap();
        m
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        writeln!(
            self.stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
        )
        .unwrap();
        self.stdin.flush().unwrap();
        loop {
            let line = self
                .rx
                .recv_timeout(Duration::from_secs(60))
                .expect("an MCP response");
            let v: Value = serde_json::from_str(&line).unwrap();
            if v["id"] == id {
                return v;
            }
        }
    }

    /// Calls a tool and returns its JSON payload.
    fn call(&mut self, name: &str, args: Value) -> Value {
        let v = self.request("tools/call", json!({"name": name, "arguments": args}));
        let result = &v["result"];
        assert_ne!(result["isError"], true, "{name} failed: {v}");
        if !result["structuredContent"].is_null() {
            return result["structuredContent"].clone();
        }
        let text = result["content"][0]["text"].as_str().expect("text content");
        serde_json::from_str(text).unwrap()
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn a_stub_mcp_host_drives_a_host_mode_run_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed(root);
    let mut mcp = Mcp::start(root);
    let tools = mcp.request("tools/list", json!({}));
    let list = tools["result"]["tools"].as_array().unwrap();
    let submit_tool = list
        .iter()
        .find(|t| t["name"] == "run_task_submit")
        .expect("run_task_submit is served");
    assert!(
        submit_tool["description"]
            .as_str()
            .unwrap()
            .contains("pending_tasks")
    );
    let run_tool = list.iter().find(|t| t["name"] == "playbook_run").unwrap();
    assert!(
        run_tool["description"]
            .as_str()
            .unwrap()
            .contains("execution: \"host\"")
    );
    let started = mcp.call(
        "playbook_run",
        json!({"id": "hm", "execution": "host", "acknowledge_untrusted": true}),
    );
    assert_eq!(started["execution"]["mode"], "host", "{started}");
    assert!(
        started["next"]
            .as_str()
            .unwrap()
            .contains("run_task_submit")
    );
    let run_id = started["run_id"].as_str().unwrap().to_string();
    let mut submitted = Vec::new();
    loop {
        let waited = mcp.call("run_wait", json!({"run_id": run_id, "timeout_ms": 30000}));
        if waited["reason"] == "finished" {
            assert_eq!(waited["run_status"], "succeeded", "{waited}");
            break;
        }
        assert_eq!(waited["reason"], "needs_input", "{waited}");
        assert_eq!(waited["needs"], "host_task", "{waited}");
        let tasks = waited["pending_tasks"].as_array().expect("pending_tasks");
        assert!(
            waited["instruction"]
                .as_str()
                .unwrap()
                .contains("run_task_submit"),
            "{waited}"
        );
        for t in tasks {
            let node = t["node"].as_str().unwrap();
            let reply = format!("{node} done\n\n```yaml\nstatus: success\nsummary: ok\n```");
            let r = mcp.call(
                "run_task_submit",
                json!({
                    "run_id": run_id,
                    "task_id": t["task_id"],
                    "status": "succeeded",
                    "output": reply,
                    "usage": {"input_tokens": 3, "output_tokens": 2},
                }),
            );
            assert_eq!(r["status"], "succeeded");
            submitted.push(node.to_string());
        }
        assert!(submitted.len() <= 2, "{submitted:?}");
    }
    assert_eq!(submitted, vec!["plan", "build"]);
    let status = mcp.call("run_status", json!({"run_id": run_id}));
    assert_eq!(status["execution"]["mode"], "host");
    assert!(status.get("pending_tasks").is_none(), "{status}");
    let events = read_all(&run_dir(root, &run_id)).unwrap();
    let clients: Vec<Option<String>> = events
        .iter()
        .filter_map(|e| match &e.payload {
            EventPayload::HostTaskSubmitted {
                client,
                submitted_by,
                ..
            } if submitted_by == "host" => Some(client.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        clients,
        vec![Some("stub-host".to_string()), Some("stub-host".to_string())]
    );
}

// --- issue #193: `apb decide` from a host task, and the actual model ---

/// `apb tasks submit` with the model the host ran the task on.
fn submit_on(root: &Path, run_id: &str, task_id: &str, reply: &str, model: &str) {
    let file = root.join(format!("reply-{task_id}.md"));
    fs::write(&file, reply).unwrap();
    let out = crate::common::apb_std()
        .args(["tasks", "submit", run_id, task_id, "--status", "succeeded"])
        .arg("--output-file")
        .arg(&file)
        .args(["--model", model])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A subagent of a host task runs `apb decide` with the task's env from
/// another directory: the decision is journaled in the run. The host reports
/// another model than the profile's; `apb runs`, `apb doctor --run` and
/// `apb stats` show it.
#[test]
fn apb_decide_from_a_host_task_is_journaled_and_the_actual_model_shows() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed(root);
    let run_id = start_detached(root);
    // Stops the detached driver (and any a resume started) at the end, so
    // a run left waiting on a host task does not outlive the test.
    let _guard = crate::common::RunGuard::new(root, &run_id);
    let plan = task_of(root, &run_id, "plan");
    let prompt_path = plan["prompt_path"].as_str().expect("prompt_path");
    assert_eq!(
        fs::read_to_string(prompt_path).unwrap(),
        plan["prompt"].as_str().unwrap()
    );

    let cfg = tempfile::tempdir().unwrap();
    fs::write(
        cfg.path().join("decisions.yaml"),
        "mode: advise\nproviders:\n  - id: fake\n    kind: fake\n    answers:\n      answer: { type: choice, choice: serif, probabilities: { serif: 0.9, sans: 0.1 } }\n",
    )
    .unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let mut decide = crate::common::apb_std();
    decide
        .args(["decide", "choose", "Which font family fits a law firm?"])
        .args(["--option", "serif", "--option", "sans"])
        .current_dir(elsewhere.path())
        .env("APB_CONFIG_DIR", cfg.path())
        .env("APB_DECISIONS_ALLOW_FAKE", "1");
    for (k, v) in plan["env"].as_object().unwrap() {
        decide.env(k, v.as_str().unwrap());
    }
    let out = decide.output().unwrap();
    let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(out.status.success(), "{answer}");
    assert_eq!(answer["answer"], "serif", "{answer}");
    assert_eq!(answer["run_id"], run_id.as_str());

    // The kill switch refuses with exit 1 and a reason.
    let mut off = crate::common::apb_std();
    off.args(["decide", "is", "Is it ready?", "--no-run"])
        .current_dir(root)
        .env("APB_CONFIG_DIR", cfg.path())
        .env("APB_DECISIONS_ALLOW_FAKE", "1")
        .env("APB_DECISIONS", "off");
    let out = off.output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let refused: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(refused["refused"], "off", "{refused}");

    submit_on(
        root,
        &run_id,
        plan["task_id"].as_str().unwrap(),
        "PLAN",
        "GLM-5.3-Flash",
    );
    let build = task_of(root, &run_id, "build");
    submit_on(
        root,
        &run_id,
        build["task_id"].as_str().unwrap(),
        "built",
        "haiku-4",
    );
    assert_eq!(wait_outcome(root, &run_id), "succeeded");
    let events = read_all(&run_dir(root, &run_id)).unwrap();
    assert!(events.iter().any(|e| matches!(
        &e.payload,
        EventPayload::DecisionMade { use_site, node: Some(n), provider: Some(p), .. }
            if use_site == "host_task" && n == "plan" && p == "fake"
    )));

    let text = |args: &[&str]| {
        let out = crate::common::apb_std()
            .args(args)
            .current_dir(root)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).to_string()
    };
    let runs = text(&["runs", &run_id]);
    assert!(
        runs.contains(
            "model plan attempt 1 (host): GLM-5.3-Flash reported by the host, profile names haiku: mismatch"
        ),
        "{runs}"
    );
    assert!(
        runs.contains("model build attempt 1 (host): haiku-4 reported by the host"),
        "{runs}"
    );
    assert!(
        !runs.contains("haiku-4 reported by the host, profile"),
        "{runs}"
    );
    let doctor = text(&["doctor", "--run", &run_id]);
    assert!(doctor.contains("GLM-5.3-Flash"), "{doctor}");
    let stats: Value = serde_json::from_str(&text(&["stats", "--json"])).unwrap();
    let v = &stats["versions"][0];
    assert_eq!(v["models"]["GLM-5.3-Flash"], 1, "{v}");
    assert_eq!(v["model_mismatch"], 1, "{v}");
    let plan_node = v["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["node"] == "plan")
        .unwrap();
    assert_eq!(plan_node["model_mismatch"], 1, "{plan_node}");
}

/// `run_wait { inline_prompt: false }` hands each task over by path only.
#[test]
fn run_wait_without_inline_prompts_hands_tasks_over_by_path() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed(root);
    let mut mcp = Mcp::start(root);
    let started = mcp.call(
        "playbook_run",
        json!({"id": "hm", "execution": "host", "acknowledge_untrusted": true}),
    );
    let run_id = started["run_id"].as_str().unwrap().to_string();
    let waited = mcp.call(
        "run_wait",
        json!({"run_id": run_id, "timeout_ms": 30000, "inline_prompt": false}),
    );
    assert_eq!(waited["needs"], "host_task", "{waited}");
    let task = &waited["pending_tasks"][0];
    assert!(task.get("prompt").is_none(), "{task}");
    assert!(task.get("role_prompt").is_none(), "{task}");
    let prompt = fs::read_to_string(task["prompt_path"].as_str().unwrap()).unwrap();
    assert!(prompt.starts_with("Plan it"), "{prompt}");
    assert_eq!(
        fs::read_to_string(task["role_path"].as_str().unwrap()).unwrap(),
        "You plan and build."
    );
    assert!(
        waited["instruction"]
            .as_str()
            .unwrap()
            .contains("prompt_path")
    );
    // The default keeps the inline texts.
    let again = mcp.call("run_wait", json!({"run_id": run_id, "timeout_ms": 30000}));
    assert!(again["pending_tasks"][0]["prompt"].is_string(), "{again}");
    mcp.call("run_stop", json!({"run_id": run_id}));
}

/// Two host tasks, the first with a 4 s deadline.
const SHORT_DEADLINE: &str = r#"
schema: 1
id: hm
name: Host mode
version: 1.0.0
defaults:
  profile: main
nodes:
  - { id: start, type: start }
  - { id: plan, type: agent_task, prompt: "Plan it", timeout_seconds: 4 }
  - { id: build, type: agent_task, prompt: "Build from {{nodes.plan.output}}" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: plan }
  - { from: plan, to: build }
  - { from: build, to: done }
"#;

/// Issue #200, AC3: a `--now` pause leaves an open host task open, and its
/// deadline does not run while the run is paused. A pause longer than the
/// whole 4 s deadline, a resume without a reply, and a wait that takes the
/// wall time since the task opened well past the deadline: the driver keeps
/// the task open (its clock left the pause out) and the run alive. The reply
/// submitted then is applied and the run succeeds.
#[test]
fn a_host_task_outlives_a_pause_longer_than_its_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed_with(root, SHORT_DEADLINE);
    let run_id = start_detached(root);
    let _guard = crate::common::RunGuard::new(root, &run_id);
    let plan = task_of(root, &run_id, "plan");
    let id = plan["task_id"].as_str().unwrap().to_string();

    let out = crate::common::apb_std()
        .args(["pause", &run_id, "--now", "--reason", "lunch"])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "pause failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    poll("the run to pause", || {
        read_all(&run_dir(root, &run_id))
            .ok()?
            .iter()
            .any(|e| matches!(e.payload, EventPayload::RunPaused { .. }))
            .then_some(())
    });
    // Paused for longer than the task's whole deadline.
    std::thread::sleep(Duration::from_secs(5));
    let open = tasks_json(root, &run_id);
    assert!(
        open.iter().any(|t| t["task_id"] == id.as_str()),
        "the task is still open after the pause outlasted its deadline: {open:?}"
    );

    // Resumed without a reply: the driver watches the task again, with the
    // wall time since it opened past its deadline but the active time not.
    resume(root, &run_id);
    std::thread::sleep(Duration::from_millis(1_500));
    let events = read_all(&run_dir(root, &run_id)).unwrap();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.payload, EventPayload::RunFinished { .. })),
        "the run is still going: {events:?}"
    );
    assert_eq!(
        apb_engine::liveness::driver_alive(&run_dir(root, &run_id), &run_id),
        Some(true),
        "the resumed driver is alive"
    );
    assert!(
        !events.iter().any(|e| matches!(
            &e.payload,
            EventPayload::AttemptFinished { node, status, .. }
                if node == "plan" && status != "interrupted"
        )),
        "the plan task was not closed: {events:?}"
    );
    let open = tasks_json(root, &run_id);
    assert!(
        open.iter().any(|t| t["task_id"] == id.as_str()),
        "the resumed driver kept the task open: {open:?}"
    );

    submit(root, &run_id, &id, "PLAN-AFTER-PAUSE");
    let build = task_of(root, &run_id, "build");
    assert!(
        build["prompt"]
            .as_str()
            .unwrap()
            .contains("Build from PLAN-AFTER-PAUSE"),
        "{build}"
    );
    submit(root, &run_id, build["task_id"].as_str().unwrap(), "built");
    assert_eq!(wait_outcome(root, &run_id), "succeeded");
}

/// One host task with a 12 s deadline and no retry.
const TWELVE_SECOND_DEADLINE: &str = r#"
schema: 1
id: hm
name: Host mode
version: 1.0.0
defaults:
  profile: main
nodes:
  - { id: start, type: start }
  - { id: plan, type: agent_task, prompt: "Plan it", timeout_seconds: 12, max_retries: 0 }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: plan }
  - { from: plan, to: done }
"#;

/// Issue #200, AC3, the clock itself: a host task's deadline stands still
/// while the run is paused and, after the resume, runs on with what was left
/// of it. The task is open about 6 s before a `--now` pause, the pause lasts
/// 7 s (together past the 12 s deadline), and the resumed driver expires the
/// task about 6 s after the resume: not right away (paused time counted) and
/// not after a fresh 12 s (the clock restarted). The bounds sit halfway
/// between the right answer and each wrong one, so a slow machine has
/// seconds of slack on either side.
#[test]
fn a_resumed_host_task_expires_at_what_was_left_of_its_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    seed_with(root, TWELVE_SECOND_DEADLINE);
    let run_id = start_detached(root);
    let _guard = crate::common::RunGuard::new(root, &run_id);
    let plan = task_of(root, &run_id, "plan");
    let id = plan["task_id"].as_str().unwrap().to_string();

    std::thread::sleep(Duration::from_secs(6));
    let out = crate::common::apb_std()
        .args(["pause", &run_id, "--now", "--reason", "lunch"])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "pause failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    poll("the run to pause", || {
        read_all(&run_dir(root, &run_id))
            .ok()?
            .iter()
            .any(|e| matches!(e.payload, EventPayload::RunPaused { .. }))
            .then_some(())
    });
    std::thread::sleep(Duration::from_secs(7));
    resume(root, &run_id);

    let events = poll("the task to expire", || {
        let events = read_all(&run_dir(root, &run_id)).ok()?;
        events
            .iter()
            .any(|e| {
                matches!(&e.payload, EventPayload::HostTaskSubmitted { task_id, status, .. }
                    if *task_id == id && status == "expired")
            })
            .then_some(events)
    });
    let ts = |what: &str, f: &dyn Fn(&EventPayload) -> bool| {
        events
            .iter()
            .find(|e| f(&e.payload))
            .unwrap_or_else(|| panic!("no {what}: {events:?}"))
            .ts
    };
    let requested = ts(
        "request",
        &|p| matches!(p, EventPayload::HostTaskRequested { task_id, .. } if *task_id == id),
    );
    let paused = ts("pause", &|p| matches!(p, EventPayload::RunPaused { .. }));
    let resumed = ts("resume", &|p| matches!(p, EventPayload::RunResumed { .. }));
    let expired = ts("expiry", &|p| {
        matches!(p, EventPayload::HostTaskSubmitted { task_id, status, .. }
            if *task_id == id && status == "expired")
    });
    let deadline = 12_000;
    let left = deadline - (paused - requested);
    let took = expired - resumed;
    // Paused time counted: expired about `left - 7 s` after the resume, at
    // most 0 here. A restarted clock: about the full deadline.
    assert!(
        took * 2 >= left && took * 2 <= left + deadline,
        "the task expired {took} ms after the resume; {left} ms of its deadline were left"
    );
}
