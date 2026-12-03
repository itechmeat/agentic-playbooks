//! The repair of a failed run on the run tools (failure-gate D6): the
//! `repair` object, the repair actions and the duty, on `run_wait`,
//! `run_status` and `run_report`; the duty in six tool descriptions; and the
//! refusal of supervising a global run naming the other way.

use super::*;

/// A script gate that fails, with one unconditional edge to a writer: the
/// run stops at the gate.
const GATE: &str = r#"
schema: 2
id: gate
name: gate
version: 1.0.0
params:
  - { name: password, type: text, default: "hunter-sec-4242" }
nodes:
  - { id: start, type: start }
  - { id: check, type: script, script: "scripts/check.sh", runner: sh }
  - { id: write, type: script, script: "scripts/ok.sh", runner: sh }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: check }
  - { from: check, to: write }
  - { from: write, to: done }
"#;

fn install(root: &Path, id: &str, yaml: &str, check: &str) {
    let vdir = root.join(format!(".apb/playbooks/{id}/1.0.0"));
    fs::create_dir_all(vdir.join("scripts")).unwrap();
    fs::write(vdir.join("playbook.yaml"), yaml).unwrap();
    fs::write(vdir.join("scripts/check.sh"), check).unwrap();
    fs::write(vdir.join("scripts/ok.sh"), "echo ok\n").unwrap();
    fs::write(root.join(format!(".apb/playbooks/{id}/current")), "1.0.0").unwrap();
}

/// A project whose `gate` run ended failed at `check`, printing `check`
/// first; the project and the run id.
fn failed_run(check: &str) -> (tempfile::TempDir, String) {
    let proj = tempfile::tempdir().unwrap();
    apb_core::registry::init_project(proj.path()).unwrap();
    install(proj.path(), "gate", GATE, check);
    let res =
        apb_engine::run(proj.path(), "gate", None, apb_engine::RunOptions::default()).unwrap();
    assert_eq!(res.outcome, apb_engine::state::RunStatus::Failed);
    (proj, res.run_id)
}

const FAILS: &str = "echo 'gate refused: nothing to check'\nexit 1\n";

fn wait(root: &Path, run_id: &str) -> serde_json::Value {
    let res =
        apb_engine::run_wait::wait_run(root, run_id, std::time::Duration::from_secs(10)).unwrap();
    crate::tools::run_wait_result(root, run_id, &res).unwrap()
}

fn assert_repair_of_check(v: &serde_json::Value) {
    let repair = &v["repair"];
    assert_eq!(repair["node"], "check", "{v}");
    assert_eq!(repair["status"], "failed");
    assert!(
        repair["output"]
            .as_str()
            .unwrap()
            .contains("gate refused: nothing to check")
    );
    assert_eq!(repair["playbook_id"], "gate");
    assert_eq!(repair["playbook_version"], "1.0.0");
    assert_eq!(repair["scope"], "project");
    assert_eq!(repair["patchable"], true);
}

#[test]
fn run_wait_of_a_failed_run_carries_repair_and_the_repair_line() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let (proj, run_id) = failed_run(FAILS);
    let v = wait(proj.path(), &run_id);
    assert_eq!(v["reason"], "finished");
    assert_eq!(v["run_status"], "failed");
    assert_repair_of_check(&v);
    let codes: Vec<&str> = v["next_actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["code"].as_str().unwrap())
        .collect();
    assert_eq!(
        codes,
        [
            "patch_playbook",
            "rerun_from_run",
            "resume_run",
            "read_report"
        ]
    );
    assert_eq!(v["next"], v["next_actions"][0]["reason"]);
    assert!(v["next"].as_str().unwrap().contains("playbook_update"));
    assert_eq!(
        v["instruction"],
        apb_engine::host_task::DRIVER_REPAIR_CONTRACT
    );
    assert_eq!(v["next_actions"][0]["tool"], "playbook_update");
    assert!(v["next_actions"][0]["arguments"].get("run_id").is_none());
    assert_eq!(v["next_actions"][1]["arguments"]["continued_from"], run_id);
    assert_eq!(v["next_actions"][2]["arguments"]["from_node"], "check");
}

#[test]
fn run_wait_of_a_failed_run_with_an_open_send_leads_with_the_send() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let (proj, run_id) = failed_run(FAILS);
    // A send nobody knows went out, journaled before the run's end.
    let dir = proj.path().join(".apb/runs").join(&run_id);
    let raw = fs::read_to_string(dir.join("events.jsonl")).unwrap();
    let mut lines: Vec<serde_json::Value> = raw
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let at = lines.iter().position(|l| l["type"] == "run_error").unwrap();
    lines.insert(
        at,
        serde_json::json!({"type": "send_intent_recorded", "intent": "si-1", "nonce": "n",
            "node": "check", "connector": "chat", "function": "send", "account": "main",
            "mode": "key", "label": "hello", "deadline_ms": 1}),
    );
    lines.insert(
        at + 1,
        serde_json::json!({"type": "send_intent_settled", "intent": "si-1", "outcome": "unknown", "source": "timeout"}),
    );
    let body: String = lines
        .iter_mut()
        .enumerate()
        .map(|(i, l)| {
            l["seq"] = serde_json::json!(i as u64);
            l["ts"] = serde_json::json!(1_000 + i as u64);
            format!("{l}\n")
        })
        .collect();
    fs::write(dir.join("events.jsonl"), body).unwrap();
    let v = wait(proj.path(), &run_id);
    assert_eq!(v["next_actions"][0]["code"], "resolve_intent", "{v}");
    assert_eq!(v["next_actions"][1]["code"], "patch_playbook");
    assert_eq!(v["next"], v["next_actions"][0]["reason"]);
    assert_eq!(
        v["instruction"],
        apb_engine::host_task::DRIVER_REPAIR_CONTRACT
    );
}

#[test]
fn run_wait_of_a_succeeded_run_keeps_done() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let proj = tempfile::tempdir().unwrap();
    apb_core::registry::init_project(proj.path()).unwrap();
    install(proj.path(), "gate", GATE, "echo fine\n");
    let run_id = apb_engine::run(proj.path(), "gate", None, apb_engine::RunOptions::default())
        .unwrap()
        .run_id;
    let v = wait(proj.path(), &run_id);
    assert_eq!(v["run_status"], "succeeded");
    assert!(v.get("repair").is_none(), "{v}");
    assert_eq!(
        v["instruction"],
        "done: the run is over; call run_report only if you need the details"
    );
    let codes: Vec<&str> = v["next_actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["code"].as_str().unwrap())
        .collect();
    assert_eq!(codes, ["read_report"]);
}

#[test]
fn run_status_and_run_report_of_a_failed_run_carry_repair() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let (proj, run_id) = failed_run(FAILS);
    for v in [
        crate::tools::run_status(proj.path(), &run_id).unwrap(),
        crate::tools::run_report(proj.path(), &run_id).unwrap(),
    ] {
        assert_repair_of_check(&v);
        assert_eq!(v["next_actions"][0]["code"], "patch_playbook");
    }
}

#[test]
fn a_repair_output_is_redacted() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let (proj, run_id) = failed_run("echo 'refused with hunter-sec-4242'\nexit 1\n");
    for v in [
        wait(proj.path(), &run_id),
        crate::tools::run_status(proj.path(), &run_id).unwrap(),
        crate::tools::run_report(proj.path(), &run_id).unwrap(),
    ] {
        let output = v["repair"]["output"].as_str().unwrap();
        assert!(output.starts_with("refused with "), "{output}");
        assert!(!v.to_string().contains("hunter-sec-4242"), "{v}");
        assert_eq!(
            v["repair"]["params"]["password"],
            apb_core::run_params::REDACTED
        );
    }
}

#[test]
fn the_repair_duty_is_in_six_tool_descriptions() {
    let duty = apb_engine::host_task::DRIVER_REPAIR_CONTRACT;
    let tools = WfMcp::new(PathBuf::from(".")).tool_router.list_all();
    for name in [
        "run_wait",
        "run_status",
        "run_report",
        "run_resume",
        "playbook_run",
        "playbook_update",
    ] {
        let tool = tools.iter().find(|t| t.name == name).expect(name);
        let description = tool.description.as_deref().unwrap_or_default();
        assert!(description.contains(duty), "{name}: {description}");
    }
}

#[tokio::test]
async fn supervise_self_global_unsupported_names_the_other_way() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let proj = tempfile::tempdir().unwrap();
    apb_core::registry::init_project(proj.path()).unwrap();
    let config = apb_core::config::config_dir().unwrap();
    let gdir = config.join("playbooks/noagent/1.0.0");
    fs::create_dir_all(&gdir).unwrap();
    let gyaml = NOAGENT
        .replace("id: noagent_sv", "id: noagent")
        .replace("No Agent Supervised", "No Agent");
    fs::write(gdir.join("playbook.yaml"), &gyaml).unwrap();
    fs::write(config.join("playbooks/noagent/current"), "1.0.0").unwrap();
    let server = WfMcp::new(proj.path().to_path_buf());
    let res = server
        .playbook_run(Parameters(PlaybookRunArgs {
            deadline: None,
            start_key: None,
            start_key_reuse: None,
            id: "noagent".into(),
            version: None,
            params: BTreeMap::new(),
            instruction: None,
            supervise: Some("self".into()),
            background: None,
            acknowledge_untrusted: Some(true),
            confirm_irreversible: None,
            scope: Some("global".into()),
            continued_from: None,
            worktree: None,
            execution: None,
            budget: None,
            remember: None,
            notify: None,
            launch_version: None,
            launch_choice: None,
            unattended: None,
            confirm_launch: None,
            external_data: None,
        }))
        .await;
    let out: serde_json::Value = serde_json::from_str(&result_text(&res)).unwrap();
    assert_eq!(out["error"], "supervise_self_global_unsupported", "{out}");
    assert_eq!(
        out["detail"],
        "start it without supervision; when a run fails, run_wait returns repair with the next actions"
    );
    assert!(no_runs(proj.path()));
}
