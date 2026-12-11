// Cross-workspace async tests hold a std MutexGuard (env serialization)
// across an await. This is safe: #[tokio::test] uses a current-thread
// runtime, so no other task on this same thread interleaves. We silence
// the lint precisely at the test-module level.
#![allow(clippy::await_holding_lock)]
use super::*;
use rmcp::handler::server::wrapper::Parameters;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

const VALID: &str = include_str!("../../../apb-core/tests/fixtures/valid.yaml");

fn seeded_root() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    seed(dir.path());
    dir
}

fn seed(root: &Path) {
    apb_core::registry::init_project(root).expect("init_project");
    let vdir = root.join(".apb/playbooks/implement-task/1.0.0");
    fs::create_dir_all(&vdir).expect("mkdir version dir");
    fs::write(vdir.join("playbook.yaml"), VALID).expect("write valid.yaml");
    fs::write(root.join(".apb/playbooks/implement-task/current"), "1.0.0")
        .expect("write current pointer");
    fs::create_dir_all(root.join(".apb/profiles/architect")).expect("mkdir profiles");
}

// A pipeline without agent_task - for supervise:"self" tests, where all
// that matters is the token being returned instantly, not the eventual
// outcome of the background run.
const NOAGENT: &str = r#"
schema: 1
id: noagent_sv
name: No Agent Supervised
version: 1.0.0
nodes:
  - { id: start, type: start }
  - { id: note, type: prompt, prompt: "hi" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: note }
  - { from: note, to: done }
"#;

fn seed_noagent(root: &Path) {
    apb_core::registry::init_project(root).expect("init_project");
    let vdir = root.join(".apb/playbooks/noagent_sv/1.0.0");
    fs::create_dir_all(&vdir).expect("mkdir version dir");
    fs::write(vdir.join("playbook.yaml"), NOAGENT).expect("write noagent playbook.yaml");
    fs::write(root.join(".apb/playbooks/noagent_sv/current"), "1.0.0")
        .expect("write current pointer");
}

// A pipeline with a script node sleeping for 1 second. This gives a
// window in which the background run is provably not yet terminal: this
// way the test actually proves the start is non-blocking (a synchronous
// run would take >= 1s), not just fast. The same technique as in
// apb-engine/tests/background_run_test.rs.
const SLOWSCRIPT: &str = r#"
schema: 1
id: slowscript
name: Slow Script
version: 1.0.0
nodes:
  - { id: start, type: start }
  - { id: work, type: script, script: "scripts/slow.sh", runner: sh }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: work }
  - { from: work, to: done }
"#;

/// Seeds `slowscript`, whose one script node finishes only once `release`
/// exists (or after about a minute, so a process nobody releases still
/// ends): the test decides when the work can end, not a clock.
fn seed_slowscript(root: &Path, release: &Path) {
    apb_core::registry::init_project(root).expect("init_project");
    let vdir = root.join(".apb/playbooks/slowscript/1.0.0");
    fs::create_dir_all(vdir.join("scripts")).expect("mkdir version+scripts dir");
    fs::write(vdir.join("playbook.yaml"), SLOWSCRIPT).expect("write slowscript playbook.yaml");
    let script = format!(
        "#!/bin/sh\nn=0\nwhile [ ! -e '{}' ] && [ $n -lt 1200 ]; do sleep 0.05; n=$((n+1)); done\n",
        release.display()
    );
    fs::write(vdir.join("scripts/slow.sh"), script).expect("write slow.sh");
    fs::write(root.join(".apb/playbooks/slowscript/current"), "1.0.0")
        .expect("write current pointer");
}

/// Extracts the text of the tool result's first text content block
/// (in this server, JSON responses are also encoded as a text block).
fn result_text(result: &CallToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| block.as_text())
        .map(|t| t.text.clone())
        .collect::<Vec<_>>()
        .join("")
}

#[test]
fn tool_router_registers_all_read_run_write_and_supervisor_tools() {
    let server = WfMcp::new(PathBuf::from("."));
    let names: Vec<String> = server
        .tool_router
        .list_all()
        .into_iter()
        .map(|t| t.name.to_string())
        .collect();
    let expected = [
        "playbook_list",
        "playbook_catalog",
        "projects_list",
        "playbook_howto",
        "playbook_interview",
        "setup_howto",
        "setup_plan",
        "run_progress_report",
        "profile_list",
        "connectors_list",
        "profile_get",
        "profile_write",
        "profile_move",
        "profile_delete",
        "agents_detect",
        "profile_howto",
        "subscriptions_set",
        "playbook_adopt_report",
        "playbook_capture",
        "suggestion_dismiss",
        "playbook_trial",
        "playbook_approve",
        "playbook_memory",
        "playbook_make_global",
        "playbook_prepare_run",
        "playbook_execute_plan",
        "playbook_get",
        "playbook_validate",
        "playbook_run",
        "playbook_create",
        "playbook_update",
        "playbook_delete",
        "playbook_trash_list",
        "playbook_trash_restore",
        "trust_list",
        "trust_revoke",
        "runs_list",
        "run_status",
        "run_wait",
        "run_events",
        "run_report",
        "run_report_html",
        "run_retro_context",
        "playbook_stats",
        "run_grade",
        "run_grade_start",
        "run_grade_read",
        "run_grade_submit",
        "run_grades",
        "run_results",
        "run_result_read",
        "run_evidence_read",
        "playbook_candidate",
        "playbook_known_problems",
        "known_problem_decide",
        "known_problem_recheck",
        "playbook_corrections",
        "correction_decide",
        "playbook_discover",
        "playbook_discover_results",
        "playbook_discover_save",
        "playbook_discover_dismiss",
        "run_resume",
        "run_stop",
        "run_pause",
        "run_notify",
        "run_intent_resolve",
        "review_decide",
        "run_answer",
        "run_task_submit",
        "decision_ask",
        "supervisor_wait_event",
        "supervisor_run_inspect",
        "supervisor_node_retry",
        "supervisor_run_continue_from",
        "supervisor_run_pause",
        "supervisor_run_abort",
        "supervisor_context_append",
        "supervisor_interrupt_attempt",
        "supervisor_report",
        "supervisor_rebind_profile",
        "supervisor_patch_playbook",
        "judge_evaluate",
        "judge_examples",
        "judge_example_save",
        "judge_run_values",
        "playbook_scenarios",
        "playbook_scenario_run",
        "run_scenario_capture",
        "trigger_list",
        "trigger_test",
        "skills_list",
    ];
    for name in expected {
        assert!(
            names.contains(&name.to_string()),
            "missing tool `{name}` in router"
        );
    }
    assert_eq!(
        names.len(),
        expected.len(),
        "unexpected extra tools registered: {names:?}"
    );
}

/// F18: docs/MCP.md is the tool reference agents and people read; every tool
/// the router actually registers must be in it.
#[test]
fn every_registered_tool_is_documented_in_mcp_md() {
    let doc = include_str!("../../../../docs/MCP.md");
    let missing: Vec<String> = WfMcp::new(PathBuf::from("."))
        .tool_router
        .list_all()
        .into_iter()
        .map(|t| t.name.to_string())
        .filter(|name| !doc.contains(&format!("`{name}`")))
        .collect();
    assert!(
        missing.is_empty(),
        "tools missing from docs/MCP.md: {missing:?}"
    );
}

/// F27: the blocking waits' bounds are stated in the tool descriptions, the
/// argument docs and docs/MCP.md; each statement must be the value the
/// server actually applies (`RUN_WAIT_DEFAULT_MS`, `RUN_WAIT_MAX_MS`).
#[test]
fn wait_bounds_are_stated_as_the_server_applies_them() {
    use apb_engine::run_wait::{RUN_WAIT_DEFAULT_MS, RUN_WAIT_MAX_MS};
    let stated = format!("default {RUN_WAIT_DEFAULT_MS}, max {RUN_WAIT_MAX_MS}");
    for tool in WfMcp::new(PathBuf::from("."))
        .tool_router
        .list_all()
        .into_iter()
        .filter(|t| t.name == "run_wait" || t.name == "supervisor_wait_event")
    {
        let description = tool.description.as_deref().unwrap_or_default();
        let schema = serde_json::to_string(&tool.input_schema).unwrap();
        assert!(
            description.contains(&stated),
            "{}: {description}",
            tool.name
        );
        assert!(schema.contains(&stated), "{}: {schema}", tool.name);
    }
    let doc = include_str!("../../../../docs/MCP.md");
    assert!(doc.contains(&stated), "docs/MCP.md must state `{stated}`");
}

/// A host once ran every host task by launching `claude -p` with the
/// profile's model: the tools that hand a task over state the engine's
/// execution contract verbatim, and the run start points at it.
#[test]
fn host_task_tools_state_the_execution_contract() {
    let contract = apb_engine::host_task::EXECUTION_CONTRACT;
    let tools = WfMcp::new(PathBuf::from(".")).tool_router.list_all();
    for name in ["run_wait", "run_task_submit"] {
        let tool = tools.iter().find(|t| t.name == name).expect(name);
        let description = tool.description.as_deref().unwrap_or_default();
        assert!(description.contains(contract), "{name}: {description}");
    }
    let run = tools.iter().find(|t| t.name == "playbook_run").unwrap();
    assert!(
        run.description
            .as_deref()
            .unwrap_or_default()
            .contains("never by launching an agent CLI")
    );
    assert!(super::HOST_MODE_NEXT.contains("execution_note"));
    assert!(crate::tools::run::HOST_TASK_NEXT.contains(contract));
    // The docs quote it once, verbatim, and the authoring guide points to it.
    let doc = include_str!("../../../../docs/HOST-INTEGRATION.md");
    assert!(
        doc.contains(&format!("> {contract}")),
        "HOST-INTEGRATION.md"
    );
    let howto = crate::tools::playbook_howto().unwrap()["howto"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(howto.contains("`execution_note`"));
}

/// F18: `playbook_howto` hands agents docs/HOWTO-authoring.md; its node type
/// list must name every node type the schema accepts.
#[test]
fn playbook_howto_lists_every_node_type() {
    let howto = crate::tools::playbook_howto().unwrap()["howto"]
        .as_str()
        .unwrap()
        .to_string();
    let section = howto
        .split("## Node types")
        .nth(1)
        .and_then(|rest| rest.split("\n\n").nth(1))
        .expect("HOWTO has a `## Node types` section with a type list");
    let missing: Vec<&str> = apb_core::schema::NODE_TYPES
        .into_iter()
        .filter(|t| !section.contains(&format!("`{t}`")))
        .collect();
    assert!(
        missing.is_empty(),
        "node types missing from the HOWTO list: {missing:?}"
    );
}

#[test]
fn playbook_interview_returns_the_embedded_guide() {
    let value = crate::tools::playbook_interview().unwrap();
    let guide = value["guide"].as_str().unwrap();
    assert!(guide.contains("# Playbook interview"));
    assert!(guide.contains("### 4. Goal and criteria (mandatory)"));
}

/// Tools carry safety annotations: read-only on reads, destructive on
/// mutations. Improves approval UX in MCP clients (Claude Desktop, etc.).
#[test]
fn tools_carry_safety_annotations() {
    let server = WfMcp::new(PathBuf::from("."));
    let tools = server.tool_router.list_all();
    let find = |n: &str| {
        tools
            .iter()
            .find(|t| t.name.as_ref() == n)
            .unwrap_or_else(|| panic!("missing tool `{n}`"))
            .clone()
    };
    let read_only = |n: &str| find(n).annotations.as_ref().and_then(|a| a.read_only_hint);
    let destructive = |n: &str| {
        find(n)
            .annotations
            .as_ref()
            .and_then(|a| a.destructive_hint)
    };

    for n in [
        "playbook_list",
        "playbook_get",
        "playbook_validate",
        "playbook_trash_list",
        "trust_list",
        "runs_list",
        "run_status",
        "run_wait",
        "run_events",
        "run_report",
        "run_retro_context",
        "playbook_stats",
        "run_grades",
        "run_results",
        "run_result_read",
        "playbook_candidate",
        "supervisor_wait_event",
        "supervisor_run_inspect",
    ] {
        assert_eq!(read_only(n), Some(true), "tool `{n}` must be read-only");
        assert_ne!(
            destructive(n),
            Some(true),
            "read-only tool `{n}` must not be destructive"
        );
    }
    for n in [
        "playbook_run",
        "playbook_memory",
        "playbook_make_global",
        "playbook_create",
        "playbook_update",
        "playbook_delete",
        "playbook_trash_restore",
        "trust_revoke",
        "run_resume",
        "run_stop",
        "run_pause",
        "run_notify",
        "run_intent_resolve",
        "review_decide",
        "run_answer",
        "run_task_submit",
        "supervisor_node_retry",
        "supervisor_run_continue_from",
        "supervisor_run_pause",
        "supervisor_run_abort",
        "supervisor_context_append",
        "supervisor_interrupt_attempt",
        "supervisor_report",
        "supervisor_patch_playbook",
    ] {
        assert_eq!(destructive(n), Some(true), "tool `{n}` must be destructive");
        assert_ne!(
            read_only(n),
            Some(true),
            "destructive tool `{n}` must not be read-only"
        );
    }
    // Writes a file in the workspace, so a host that runs read-only tools
    // unasked must ask first; it replaces only its own derived page.
    assert_eq!(read_only("run_report_html"), Some(false));
    assert_eq!(destructive("run_report_html"), Some(false));
    // A grading session writes its reading state and the grade into the
    // run, never anything the run made: not read-only, not destructive.
    for n in ["run_grade_start", "run_grade_read", "run_grade_submit"] {
        assert_eq!(read_only(n), None, "tool `{n}`");
        assert_eq!(destructive(n), Some(false), "tool `{n}`");
    }
    // A judge ask may spend this machine's decision requests (the
    // examples check with `live: true` too): never hinted read-only, so a
    // host that runs read-only tools unasked asks first.
    for n in ["judge_evaluate", "judge_examples"] {
        assert_eq!(read_only(n), None, "tool `{n}`");
        assert_eq!(destructive(n), Some(false), "tool `{n}`");
    }
    // The supervisor's server offers read-only tools only.
    let supervisor = WfMcp::for_supervisor(PathBuf::from("."));
    let offered: Vec<String> = supervisor
        .tool_router
        .list_all()
        .iter()
        .map(|t| t.name.to_string())
        .collect();
    assert!(offered.contains(&"run_report".to_string()));
    assert!(!offered.contains(&"run_report_html".to_string()));
    // A supervisor reads grades but never grades.
    assert!(offered.contains(&"run_grades".to_string()));
    assert!(!offered.contains(&"run_grade_submit".to_string()));
}

#[tokio::test]
async fn playbook_list_returns_success_json_content() {
    let dir = seeded_root();
    let server = WfMcp::new(dir.path().to_path_buf());
    let result = server
        .playbook_list(Parameters(PlaybookListArgs::default()))
        .await;
    assert_eq!(result.is_error, Some(false));
    assert_eq!(result.content.len(), 1);
}

#[tokio::test]
async fn playbook_get_missing_id_surfaces_as_tool_error() {
    let dir = seeded_root();
    let server = WfMcp::new(dir.path().to_path_buf());
    let result = server
        .playbook_get(Parameters(PlaybookGetArgs {
            id: "does-not-exist".to_string(),
            version: None,
            workspace: None,
            detail: None,
            estimate: None,
            scope: None,
        }))
        .await;
    assert_eq!(result.is_error, Some(true));
    assert_eq!(result.content.len(), 1);
}

/// Default (no `detail`) returns the compact summary: top-level identity,
/// params interface, node entries (id/type/title/profile ref), edge
/// structure, and supervisor interface - but NEVER a node prompt body. The
/// summary must also be dramatically smaller than the full payload.
#[tokio::test]
async fn playbook_get_default_returns_summary_without_prompts() {
    let dir = seeded_root();
    let server = WfMcp::new(dir.path().to_path_buf());

    let summary = server
        .playbook_get(Parameters(PlaybookGetArgs {
            id: "implement-task".to_string(),
            version: None,
            workspace: None,
            detail: None,
            estimate: None,
            scope: None,
        }))
        .await;
    assert_eq!(
        summary.is_error,
        Some(false),
        "unexpected error: {}",
        result_text(&summary)
    );
    let body = result_text(&summary);
    let v: serde_json::Value = serde_json::from_str(&body).expect("json body");

    // Summary marker and top-level identity.
    assert_eq!(v["detail"].as_str(), Some("summary"));
    assert_eq!(v["id"].as_str(), Some("implement-task"));
    assert_eq!(v["name"].as_str(), Some("Implement Task"));
    assert_eq!(v["version"].as_str(), Some("1.0.0"));
    assert_eq!(v["schema"].as_u64(), Some(2));

    // Params interface: name + type present.
    let params = v["params"].as_array().expect("params array");
    let task = params
        .iter()
        .find(|p| p["name"].as_str() == Some("task"))
        .expect("task param");
    assert_eq!(task["type"].as_str(), Some("text"));

    // Nodes: id + type + profile ref when declared. The plan node is an
    // agent_task with a declared profile (architect).
    let nodes = v["nodes"].as_array().expect("nodes array");
    let plan = nodes
        .iter()
        .find(|n| n["id"].as_str() == Some("plan"))
        .expect("plan node");
    assert_eq!(plan["type"].as_str(), Some("agent_task"));
    assert_eq!(plan["title"].as_str(), Some("Plan"));
    assert_eq!(plan["profile"]["name"].as_str(), Some("architect"));

    // A node without a declared profile (fix) must not carry one.
    let fix = nodes
        .iter()
        .find(|n| n["id"].as_str() == Some("fix"))
        .expect("fix node");
    assert_eq!(fix["type"].as_str(), Some("agent_task"));
    assert!(fix.get("profile").is_none() || fix["profile"].is_null());

    // Edges: structural fields, including condition presence.
    let edges = v["edges"].as_array().expect("edges array");
    assert!(edges.iter().any(|e| {
        e["from"].as_str() == Some("check")
            && e["to"].as_str() == Some("fix")
            && e["has_condition"].as_bool() == Some(true)
    }));

    // The whole point: no prompt body leaks into the summary.
    assert!(
        !body.contains("Write a plan"),
        "summary leaked a prompt body: {body}"
    );
    assert!(
        !body.contains("Fix: {{nodes.lint.output}}"),
        "summary leaked a prompt body: {body}"
    );

    // And it is dramatically smaller than the full payload.
    let full = server
        .playbook_get(Parameters(PlaybookGetArgs {
            id: "implement-task".to_string(),
            version: None,
            workspace: None,
            detail: Some("full".to_string()),
            estimate: None,
            scope: None,
        }))
        .await;
    let full_body = result_text(&full);
    assert!(
        body.len() * 2 < full_body.len(),
        "summary ({}) not dramatically smaller than full ({}); summary body: {body}",
        body.len(),
        full_body.len()
    );
}

/// `detail: "full"` returns today's full authoring payload (yaml + full
/// playbook + layout), unchanged, including prompt bodies.
#[tokio::test]
async fn playbook_get_detail_full_returns_full_payload() {
    let dir = seeded_root();
    let server = WfMcp::new(dir.path().to_path_buf());

    let result = server
        .playbook_get(Parameters(PlaybookGetArgs {
            id: "implement-task".to_string(),
            version: None,
            workspace: None,
            detail: Some("full".to_string()),
            estimate: None,
            scope: None,
        }))
        .await;
    assert_eq!(result.is_error, Some(false));
    let body = result_text(&result);
    let v: serde_json::Value = serde_json::from_str(&body).expect("json body");

    // Full payload keeps the authoring keys (yaml + full playbook + layout).
    assert!(v.get("yaml").and_then(|y| y.as_str()).is_some());
    assert!(v.get("playbook").is_some());
    assert!(v.get("layout").is_some());
    // No summary marker on the full payload.
    assert!(v.get("detail").is_none());
    // And it carries the prompt bodies the summary omits.
    assert!(body.contains("Write a plan"));
}

/// An invalid `detail` value falls back to the compact summary rather than
/// erroring a read-only get. Policy: a typo must never break discovery.
#[tokio::test]
async fn playbook_get_invalid_detail_falls_back_to_summary() {
    let dir = seeded_root();
    let server = WfMcp::new(dir.path().to_path_buf());

    let result = server
        .playbook_get(Parameters(PlaybookGetArgs {
            id: "implement-task".to_string(),
            version: None,
            workspace: None,
            detail: Some("bogus".to_string()),
            estimate: None,
            scope: None,
        }))
        .await;
    assert_eq!(
        result.is_error,
        Some(false),
        "invalid detail must not error, got: {}",
        result_text(&result)
    );
    let body = result_text(&result);
    let v: serde_json::Value = serde_json::from_str(&body).expect("json body");
    assert_eq!(v["detail"].as_str(), Some("summary"));
    assert!(!body.contains("Write a plan"));
}

#[tokio::test]
async fn run_status_missing_run_surfaces_as_tool_error() {
    let dir = seeded_root();
    let server = WfMcp::new(dir.path().to_path_buf());
    let result = server
        .run_status(Parameters(RunRefArgs {
            run_id: "missing-run".to_string(),
            workspace: None,
        }))
        .await;
    assert_eq!(result.is_error, Some(true));
}

#[tokio::test]
async fn supervise_self_returns_token() {
    let dir = tempfile::tempdir().expect("tempdir");
    seed_noagent(dir.path());
    let server = WfMcp::new(dir.path().to_path_buf());

    let result = server
        .playbook_run(Parameters(PlaybookRunArgs {
            deadline: None,
            start_key: None,
            start_key_reuse: None,
            id: "noagent_sv".to_string(),
            version: None,
            params: BTreeMap::new(),
            instruction: None,
            supervise: Some("self".to_string()),
            background: None,
            // The pipeline is seeded directly (untrusted), and the gate now
            // also applies to supervise:self - confirm explicitly.
            acknowledge_untrusted: Some(true),
            confirm_irreversible: None,
            scope: None,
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

    assert_eq!(
        result.is_error,
        Some(false),
        "unexpected error: {}",
        result_text(&result)
    );
    let text = result_text(&result);
    assert!(
        text.contains("supervisor_token"),
        "expected supervisor_token in response, got: {text}"
    );
}

/// `remember: true` keeps the start's params and instruction for the next
/// start in this project, once the gate let it through; the answer names
/// what was remembered and refuses a credential-shaped value by name only.
#[tokio::test]
async fn playbook_run_remember_keeps_the_input_for_this_project() {
    let dir = tempfile::tempdir().expect("tempdir");
    seed_noagent(dir.path());
    let vdir = dir.path().join(".apb/playbooks/noagent_sv/1.0.0");
    fs::write(
        vdir.join("playbook.yaml"),
        NOAGENT.replace(
            "version: 1.0.0\n",
            // `key` has a default: a start that leaves a param without
            // a value is refused (`param_needs_value`), and the start
            // below passes only what memory holds.
            "version: 1.0.0\nparams:\n  - { name: who, type: text }\n  - { name: key, type: text, default: \"\" }\n",
        ),
    )
    .expect("write playbook");
    let server = WfMcp::new(dir.path().to_path_buf());
    let token = format!("ghp_{}", "b".repeat(36));
    let result = server
        .playbook_run(Parameters(PlaybookRunArgs {
            deadline: None,
            start_key: None,
            start_key_reuse: None,
            id: "noagent_sv".to_string(),
            version: None,
            params: BTreeMap::from([
                ("who".to_string(), "world".to_string()),
                ("key".to_string(), token.clone()),
            ]),
            instruction: Some("greet".to_string()),
            supervise: None,
            background: None,
            acknowledge_untrusted: Some(true),
            confirm_irreversible: None,
            scope: None,
            continued_from: None,
            worktree: None,
            execution: None,
            budget: None,
            remember: Some(true),
            notify: None,
            launch_version: None,
            launch_choice: None,
            unattended: None,
            confirm_launch: None,
            external_data: None,
        }))
        .await;
    let text = result_text(&result);
    assert_eq!(result.is_error, Some(false), "{text}");
    let v: serde_json::Value = serde_json::from_str(&text).expect("json body");
    assert_eq!(v["remembered"], serde_json::json!(["who", "instruction"]));
    assert_eq!(
        v["not_remembered"],
        serde_json::json!([{ "name": "key", "reason": "value_looks_secret" }])
    );
    assert!(!text.contains(&token), "a refused value is never echoed");

    let memory = tools::memory::playbook_memory(
        dir.path(),
        &tools::memory::MemoryTarget {
            id: "noagent_sv",
            scope: "project",
            version: None,
        },
        tools::memory::MemoryAction::Get,
    )
    .expect("memory");
    assert_eq!(memory["instruction"], "greet");
    assert_eq!(memory["values"][0]["value"], "world");

    let start = |version: Option<&str>, who: &str| PlaybookRunArgs {
        deadline: None,
        start_key: None,
        start_key_reuse: None,
        id: "noagent_sv".to_string(),
        version: version.map(str::to_string),
        params: if who.is_empty() {
            BTreeMap::new()
        } else {
            BTreeMap::from([("who".to_string(), who.to_string())])
        },
        instruction: None,
        supervise: None,
        background: None,
        acknowledge_untrusted: Some(true),
        confirm_irreversible: None,
        scope: None,
        continued_from: None,
        worktree: None,
        execution: None,
        budget: None,
        remember: Some(true),
        notify: None,
        launch_version: None,
        launch_choice: None,
        unattended: None,
        confirm_launch: None,
        external_data: None,
    };
    // A refused start remembers nothing.
    let refused = server
        .playbook_run(Parameters(start(Some("9.9.9"), "nobody")))
        .await;
    assert!(!result_text(&refused).contains("\"run_id\""));
    // A start without input says what it took from memory.
    let again = server.playbook_run(Parameters(start(None, ""))).await;
    let v: serde_json::Value = serde_json::from_str(&result_text(&again)).expect("json body");
    assert_eq!(v["recalled"], serde_json::json!(["who", "instruction"]));
    let memory = tools::memory::playbook_memory(
        dir.path(),
        &tools::memory::MemoryTarget {
            id: "noagent_sv",
            scope: "project",
            version: None,
        },
        tools::memory::MemoryAction::Get,
    )
    .expect("memory");
    assert_eq!(memory["values"][0]["value"], "world");
}

/// Non-blocking start (`background: true`): the run's script node cannot
/// finish until the test releases it, and the test releases it only after
/// the start returned. A start that drove the run itself could not return
/// before the release, so it returns only through the watchdog's late
/// release, which the test sees; the order of the return and the release
/// decides the verdict, not a time budget, so a slow host cannot fail it. The run is also not yet terminal right after
/// returning, and is fully prepared on disk.
#[tokio::test]
async fn background_run_returns_run_id_without_blocking() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    let dir = tempfile::tempdir().expect("tempdir");
    let release = dir.path().join("release");
    seed_slowscript(dir.path(), &release);
    let server = WfMcp::new(dir.path().to_path_buf());

    // A start that blocks on the run would wait for the script forever; the
    // watchdog releases it after a minute, a hang guard rather than a
    // budget, so the test ends with a clear failure instead of hanging.
    let returned = Arc::new(AtomicBool::new(false));
    let late_release = Arc::new(AtomicBool::new(false));
    let watchdog = {
        let (returned, late_release, release) =
            (returned.clone(), late_release.clone(), release.clone());
        std::thread::spawn(move || {
            for _ in 0..1200 {
                if returned.load(Ordering::SeqCst) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            late_release.store(true, Ordering::SeqCst);
            fs::write(&release, "").expect("write release");
        })
    };
    let result = server
        .playbook_run(Parameters(PlaybookRunArgs {
            deadline: None,
            start_key: None,
            start_key_reuse: None,
            id: "slowscript".to_string(),
            version: None,
            params: BTreeMap::new(),
            instruction: None,
            supervise: None,
            background: Some(true),
            // The pipeline is seeded directly (untrusted); the test confirms
            // explicitly so it verifies the non-blocking start specifically,
            // not the policy gate.
            acknowledge_untrusted: Some(true),
            confirm_irreversible: None,
            scope: None,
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
    returned.store(true, Ordering::SeqCst);
    watchdog.join().expect("watchdog");
    assert!(
        !late_release.load(Ordering::SeqCst),
        "background start did not return before the run's script was released: it blocked on the run"
    );
    assert_eq!(
        result.is_error,
        Some(false),
        "unexpected error: {}",
        result_text(&result)
    );

    let text = result_text(&result);
    let v: serde_json::Value = serde_json::from_str(&text).expect("json body");
    let run_id = v["run_id"].as_str().expect("run_id present").to_string();

    // The script is not released yet, so the run cannot have finished. A
    // status-read error at this point also means "not finished yet" - we
    // only fail if the status is already terminal.
    if let Ok(status) = tools::run_status(dir.path(), &run_id) {
        let st = status["run_status"].as_str().unwrap_or("").to_string();
        assert!(
            st != "succeeded" && st != "failed",
            "run must still be in flight right after a non-blocking start, got: {st}"
        );
    }

    // Completion is deliberately NOT asserted here. Since Task 7 a background
    // start hands the drive to a detached `apb __drive-run` process, re-exec'd
    // from `current_exe()` - which in this unit-test binary is the test
    // harness, not the `apb` binary, so no real driver can come up. What this
    // test owns is the non-blocking start; that the detached driver then
    // carries the run to completion (and keeps going after its launcher is
    // killed) is proven end-to-end against the real binary in
    // `apb-cli/tests/suite/detached_driver_test.rs`.
    let run_dir = dir.path().join(".apb/runs").join(&run_id);
    assert!(
        run_dir.is_dir(),
        "the run must be fully prepared on disk before the drive is handed off"
    );
    // Let any script process end now rather than outlive the temp dir.
    fs::write(&release, "").expect("write release");
}

/// A supervisor token is the only credential of the supervisor tools, and it
/// is handed to an agent process. It must carry 256 bits from the OS CSPRNG
/// (unpadded base64url), not a clock reading or a counter, and a near miss of a
/// live token must not resolve.
#[test]
fn minted_supervisor_tokens_are_random_256_bit_values() {
    let dir = tempfile::tempdir().unwrap();
    let server = WfMcp::new(dir.path().to_path_buf());
    let a = server
        .mint_token("run-x".to_string(), vec!["observe".to_string()])
        .unwrap()
        .expose_secret()
        .to_string();
    let b = server
        .mint_token("run-x".to_string(), vec!["observe".to_string()])
        .unwrap()
        .expose_secret()
        .to_string();
    for token in [&a, &b] {
        let body = token.strip_prefix("sv-").expect("sv- prefix");
        assert!(
            body.len() == 43
                && body
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'),
            "token body must be 32 random bytes in unpadded base64url"
        );
    }
    assert_ne!(a, b);
    assert!(server.resolve_session(&a, "supervisor_run_inspect").is_ok());
    let mut near = a.clone();
    let last = near.pop().expect("non-empty");
    near.push(if last == 'A' { 'B' } else { 'A' });
    assert!(
        server
            .resolve_session(&near, "supervisor_run_inspect")
            .is_err()
    );
}

#[test]
fn patch_playbook_rejected_without_capability() {
    let dir = tempfile::tempdir().unwrap();
    let server = WfMcp::new(dir.path().to_path_buf());
    // A session with only observe - patch_playbook is not granted.
    let token = server
        .mint_token("run-x".to_string(), vec!["observe".to_string()])
        .unwrap()
        .expose_secret()
        .to_string();
    let err = server
        .resolve_session(&token, "supervisor_patch_playbook")
        .unwrap_err();
    assert!(err.to_string().contains("patch_playbook"));
}

#[test]
fn patch_playbook_allowed_with_capability() {
    let dir = tempfile::tempdir().unwrap();
    let server = WfMcp::new(dir.path().to_path_buf());
    let token = server
        .mint_token("run-x".to_string(), vec!["patch_playbook".to_string()])
        .unwrap()
        .expose_secret()
        .to_string();
    assert_eq!(
        server
            .resolve_session(&token, "supervisor_patch_playbook")
            .unwrap(),
        "run-x"
    );
}

/// The interrupt tool (finding 7 of issue #42, third item of issue #40) is
/// gated exactly like its sibling `supervisor_node_retry`: it is a control-flow
/// intervention, so it needs the `retry` capability, not `observe`.
#[test]
fn interrupt_attempt_rejected_without_capability() {
    let dir = tempfile::tempdir().unwrap();
    let server = WfMcp::new(dir.path().to_path_buf());
    // A session with only observe - retry (and so interrupt) is not granted.
    let token = server
        .mint_token("run-x".to_string(), vec!["observe".to_string()])
        .unwrap()
        .expose_secret()
        .to_string();
    let err = server
        .resolve_session(&token, "supervisor_interrupt_attempt")
        .unwrap_err();
    assert!(err.to_string().contains("retry"));
}

/// Rebinding a node's executor profile mid-run (issue #45 finding 5) is its own
/// capability: strictly larger than a retry (it re-runs the trust gate for a new
/// bundle and changes the run's effective binding), so a policy can grant retry
/// without granting rebind.
#[test]
fn rebind_profile_rejected_without_the_rebind_capability() {
    let dir = tempfile::tempdir().unwrap();
    let server = WfMcp::new(dir.path().to_path_buf());
    // retry alone does NOT grant rebind.
    let token = server
        .mint_token(
            "run-x".to_string(),
            vec!["observe".to_string(), "retry".to_string()],
        )
        .unwrap()
        .expose_secret()
        .to_string();
    let err = server
        .resolve_session(&token, "supervisor_rebind_profile")
        .unwrap_err();
    assert!(err.to_string().contains("rebind"));
}

#[test]
fn rebind_profile_allowed_with_the_rebind_capability() {
    let dir = tempfile::tempdir().unwrap();
    let server = WfMcp::new(dir.path().to_path_buf());
    let token = server
        .mint_token("run-x".to_string(), vec!["rebind".to_string()])
        .unwrap()
        .expose_secret()
        .to_string();
    assert_eq!(
        server
            .resolve_session(&token, "supervisor_rebind_profile")
            .unwrap(),
        "run-x"
    );
}

#[test]
fn default_supervisor_capabilities_include_rebind() {
    let dir = seeded_root();
    let caps = crate::tools::supervisor_capabilities(dir.path(), "implement-task", None).unwrap();
    assert!(
        caps.iter().any(|c| c == "rebind"),
        "the default capability set must include rebind: {caps:?}"
    );
}

/// The rebind gate refuses an unapproved profile bundle with the SAME refusal
/// surface run start uses, and an acknowledge (after user confirmation) lets it
/// through (issue #45 finding 5).
#[test]
fn check_rebind_refuses_untrusted_bundle_then_acknowledges() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let cfg = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    unsafe {
        // Isolate the trust store so the seeded bundle is unapproved.
        std::env::set_var("APB_CONFIG_DIR", cfg.path());
    }
    apb_core::registry::init_project(root.path()).unwrap();
    let pdir = root.path().join(".apb/profiles/backup");
    fs::create_dir_all(&pdir).unwrap();
    fs::write(
        pdir.join("profile.yaml"),
        "name: backup\ndescription: d\nexecutor:\n  agent: claude\n  model: haiku\n",
    )
    .unwrap();
    fs::write(pdir.join("SOUL.md"), "role").unwrap();

    let origin = apb_core::profile_store::PlaybookOrigin::Project;
    let scope = apb_core::profile::ProfileScope::Auto;

    let refusal = crate::policy::check_rebind(root.path(), origin, "backup", scope, false)
        .expect_err("an unapproved bundle must be refused");
    assert_eq!(
        refusal["policy"], "untrusted_profile_requires_acknowledge",
        "refusal must match run start's surface: {refusal}"
    );

    // With acknowledge (user confirmed), the same call returns the verified bundle.
    let bundle = crate::policy::check_rebind(root.path(), origin, "backup", scope, true)
        .expect("acknowledge_untrusted lets the rebind through");
    assert!(
        bundle.starts_with("sha256:"),
        "a verified bundle digest is returned: {bundle}"
    );
    unsafe {
        std::env::remove_var("APB_CONFIG_DIR");
    }
}

#[test]
fn check_rebind_refuses_unresolved_profile() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let cfg = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var("APB_CONFIG_DIR", cfg.path());
    }
    apb_core::registry::init_project(root.path()).unwrap();
    let origin = apb_core::profile_store::PlaybookOrigin::Project;
    let scope = apb_core::profile::ProfileScope::Auto;
    let refusal = crate::policy::check_rebind(root.path(), origin, "ghost", scope, true)
        .expect_err("a missing profile must be refused even with acknowledge");
    assert_eq!(refusal["policy"], "profile_unresolved", "{refusal}");
    unsafe {
        std::env::remove_var("APB_CONFIG_DIR");
    }
}

#[test]
fn interrupt_attempt_allowed_with_retry_capability() {
    let dir = tempfile::tempdir().unwrap();
    let server = WfMcp::new(dir.path().to_path_buf());
    let token = server
        .mint_token(
            "run-x".to_string(),
            vec!["observe".to_string(), "retry".to_string()],
        )
        .unwrap()
        .expose_secret()
        .to_string();
    assert_eq!(
        server
            .resolve_session(&token, "supervisor_interrupt_attempt")
            .unwrap(),
        "run-x"
    );
}

#[tokio::test]
async fn supervisor_tool_rejects_unknown_token() {
    let dir = seeded_root();
    let server = WfMcp::new(dir.path().to_path_buf());

    let result = server
        .supervisor_run_inspect(Parameters(SupervisorInspectArgs {
            token: "bogus".to_string(),
            full_events: None,
        }))
        .await;

    assert_eq!(result.is_error, Some(true));
}

#[tokio::test]
async fn capability_gate_blocks_retry_when_observe_only() {
    let dir = tempfile::tempdir().expect("tempdir");
    seed_noagent(dir.path());
    let server = WfMcp::new(dir.path().to_path_buf());

    // A real run, so that supervisor_run_inspect passes the gate and
    // reaches the engine (rather than just not hitting a token/capability
    // error).
    let started = tools::playbook_run_supervised(
        dir.path(),
        "noagent_sv",
        None,
        tools::StartArgs {
            ..Default::default()
        },
    )
    .expect("playbook_run_supervised");
    let run_id = started["run_id"].as_str().expect("run_id").to_string();

    let token = server
        .mint_token(run_id, vec!["observe".to_string()])
        .unwrap()
        .expose_secret()
        .to_string();

    let retry_result = server
        .supervisor_node_retry(Parameters(SupervisorRetryArgs {
            token: token.clone(),
            node: "note".to_string(),
            prompt_override: None,
        }))
        .await;
    assert_eq!(
        retry_result.is_error,
        Some(true),
        "retry capability should be denied for observe-only session"
    );
    assert!(
        result_text(&retry_result).contains("capability"),
        "expected capability-denied message, got: {}",
        result_text(&retry_result)
    );

    let inspect_result = server
        .supervisor_run_inspect(Parameters(SupervisorInspectArgs {
            token,
            full_events: None,
        }))
        .await;
    assert_eq!(
        inspect_result.is_error,
        Some(false),
        "observe capability should allow run_inspect: {}",
        result_text(&inspect_result)
    );
}

// Disk fallback of token resolution (Task 3, Phase 4c): the token is
// persisted to disk with one call to write_supervisor_session (as
// mint_token does), and is resolved by a completely fresh WfMcp with an
// empty in-memory session table - this is exactly how a separate
// `apb mcp` process (for a background agent, Task 4) validates a token
// issued by the process that started the run.
#[tokio::test]
async fn resolve_session_falls_back_to_disk_when_in_memory_table_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    seed_noagent(dir.path());

    let started = tools::playbook_run_supervised(
        dir.path(),
        "noagent_sv",
        None,
        tools::StartArgs {
            ..Default::default()
        },
    )
    .expect("playbook_run_supervised");
    let run_id = started["run_id"].as_str().expect("run_id").to_string();

    apb_engine::write_supervisor_session(
        dir.path(),
        &run_id,
        &apb_core::secret::Secret::new("sv-disk-1"),
        &["observe".to_string(), "retry".to_string()],
    )
    .expect("write_supervisor_session");

    let server = WfMcp::new(dir.path().to_path_buf());

    let inspect_result = server
        .supervisor_run_inspect(Parameters(SupervisorInspectArgs {
            token: "sv-disk-1".to_string(),
            full_events: None,
        }))
        .await;
    assert_eq!(
        inspect_result.is_error,
        Some(false),
        "disk-persisted token should resolve past the gate: {}",
        result_text(&inspect_result)
    );

    // Capabilities from disk must also be enforced: an unknown token
    // without a disk persist remains refused.
    let unknown_result = server
        .supervisor_run_inspect(Parameters(SupervisorInspectArgs {
            token: "sv-nowhere".to_string(),
            full_events: None,
        }))
        .await;
    assert_eq!(unknown_result.is_error, Some(true));
}

// Disk fallback + capability gate: the token from disk has only observe,
// but a retry-class tool must be refused. Checks that the capability gate
// is enforced on the disk-fallback path of resolve_session too, not only
// on the in-memory path.
#[tokio::test]
async fn disk_resolved_observe_only_token_is_denied_retry_tool() {
    let dir = tempfile::tempdir().unwrap();
    seed_noagent(dir.path());

    let started = tools::playbook_run_supervised(
        dir.path(),
        "noagent_sv",
        None,
        tools::StartArgs {
            ..Default::default()
        },
    )
    .expect("playbook_run_supervised");
    let run_id = started["run_id"].as_str().expect("run_id").to_string();

    apb_engine::write_supervisor_session(
        dir.path(),
        &run_id,
        &apb_core::secret::Secret::new("sv-disk-observe-only"),
        &["observe".to_string()],
    )
    .expect("write_supervisor_session");

    let server = WfMcp::new(dir.path().to_path_buf());

    let retry_result = server
        .supervisor_node_retry(Parameters(SupervisorRetryArgs {
            token: "sv-disk-observe-only".to_string(),
            node: "note".to_string(),
            prompt_override: None,
        }))
        .await;
    assert_eq!(
        retry_result.is_error,
        Some(true),
        "disk-resolved observe-only token should be denied retry capability"
    );
    assert!(
        result_text(&retry_result).contains("capability"),
        "expected capability-denied message, got: {}",
        result_text(&retry_result)
    );

    let inspect_result = server
        .supervisor_run_inspect(Parameters(SupervisorInspectArgs {
            token: "sv-disk-observe-only".to_string(),
            full_events: None,
        }))
        .await;
    assert_eq!(
        inspect_result.is_error,
        Some(false),
        "disk-resolved observe-only token should pass observe capability gate: {}",
        result_text(&inspect_result)
    );
}

// `run_answer` (spec 2026-07-20-interactive-nodes, Task 8): the plain
// run_id path (`answered_by: "human"`) and the supervisor-token path
// (`answered_by: "supervisor"`, gated by `resolve_session` exactly like the
// other supervisor_* tools), including the `answer_by: human` relay
// rejection that `apb_engine::post_answer` enforces for every facade.

const SUPERVISOR_ASK_PB: &str = "schema: 2\nid: p\nname: p\nversion: 1.0.0\ndefaults: { profile: x }\nnodes:\n  - { id: s, type: start }\n  - { id: ask, type: agent_task, prompt: hi, interactive: true, answer_by: supervisor }\n  - { id: f, type: finish, outcome: success }\nedges:\n  - { from: s, to: ask }\n  - { from: ask, to: f }\n";

const HUMAN_ASK_PB: &str = "schema: 2\nid: p\nname: p\nversion: 1.0.0\ndefaults: { profile: x }\nnodes:\n  - { id: s, type: start }\n  - { id: ask, type: agent_task, prompt: hi, interactive: true }\n  - { id: f, type: finish, outcome: success }\nedges:\n  - { from: s, to: ask }\n  - { from: ask, to: f }\n";

/// A bare run dir carrying a playbook snapshot and one pending question on
/// node `ask` - enough for `resolve_run_dir` + `post_answer`'s `answer_by`
/// lookup, without a real drive.
fn interactive_run_dir(root: &Path, run_id: &str, playbook_yaml: &str) -> PathBuf {
    let run_dir = root.join(".apb/runs").join(run_id);
    fs::create_dir_all(&run_dir).expect("mkdir run dir");
    fs::write(run_dir.join("playbook.yaml"), playbook_yaml).expect("write playbook snapshot");
    apb_engine::question::post_question(&run_dir, "ask", 1, "which way", Vec::new())
        .expect("post_question");
    run_dir
}

#[tokio::test]
async fn run_answer_token_path_posts_supervisor_answer_on_supervisor_node() {
    let dir = tempfile::tempdir().unwrap();
    let run_dir = interactive_run_dir(dir.path(), "r-sv", SUPERVISOR_ASK_PB);
    let server = WfMcp::new(dir.path().to_path_buf());
    let token = server
        .mint_token("r-sv".to_string(), vec!["observe".to_string()])
        .unwrap()
        .expose_secret()
        .to_string();

    let result = server
        .run_answer(Parameters(RunAnswerArgs {
            run_id: None,
            token: Some(token),
            node: None,
            answer: "left".to_string(),
            request: None,
            workspace: None,
        }))
        .await;
    assert_eq!(
        result.is_error,
        Some(false),
        "unexpected error: {}",
        result_text(&result)
    );

    let answers = apb_engine::question::read_answers_after(&run_dir, None).unwrap();
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0].node, "ask");
    assert_eq!(answers[0].answered_by, "supervisor");
}

#[tokio::test]
async fn run_answer_token_path_relays_on_human_only_node() {
    let dir = tempfile::tempdir().unwrap();
    interactive_run_dir(dir.path(), "r-human", HUMAN_ASK_PB);
    let server = WfMcp::new(dir.path().to_path_buf());
    let token = server
        .mint_token("r-human".to_string(), vec!["observe".to_string()])
        .unwrap()
        .expose_secret()
        .to_string();

    let result = server
        .run_answer(Parameters(RunAnswerArgs {
            run_id: None,
            token: Some(token),
            node: None,
            answer: "left".to_string(),
            request: None,
            workspace: None,
        }))
        .await;
    assert_eq!(result.is_error, Some(true));
    assert!(
        result_text(&result).contains("relay"),
        "expected a relay instruction, got: {}",
        result_text(&result)
    );
}

#[tokio::test]
async fn run_answer_run_id_path_posts_human_answer() {
    let dir = tempfile::tempdir().unwrap();
    let run_dir = interactive_run_dir(dir.path(), "r-op", HUMAN_ASK_PB);
    let server = WfMcp::new(dir.path().to_path_buf());

    let result = server
        .run_answer(Parameters(RunAnswerArgs {
            run_id: Some("r-op".to_string()),
            token: None,
            node: None,
            answer: "left".to_string(),
            request: None,
            workspace: None,
        }))
        .await;
    assert_eq!(
        result.is_error,
        Some(false),
        "unexpected error: {}",
        result_text(&result)
    );

    let answers = apb_engine::question::read_answers_after(&run_dir, None).unwrap();
    assert_eq!(answers[0].answered_by, "human");
}

#[tokio::test]
async fn run_answer_requires_exactly_one_of_run_id_or_token() {
    let dir = tempfile::tempdir().unwrap();
    let server = WfMcp::new(dir.path().to_path_buf());

    let neither = server
        .run_answer(Parameters(RunAnswerArgs {
            run_id: None,
            token: None,
            node: None,
            answer: "left".to_string(),
            request: None,
            workspace: None,
        }))
        .await;
    assert!(
        result_text(&neither).contains("exactly_one_of_run_id_or_token_required"),
        "got: {}",
        result_text(&neither)
    );

    let both = server
        .run_answer(Parameters(RunAnswerArgs {
            run_id: Some("r1".to_string()),
            token: Some("tok".to_string()),
            node: None,
            answer: "left".to_string(),
            request: None,
            workspace: None,
        }))
        .await;
    assert!(
        result_text(&both).contains("exactly_one_of_run_id_or_token_required"),
        "got: {}",
        result_text(&both)
    );
}

// Cross-workspace reads (spec 7, Task 10). Env-dependent tests are
// serialized with a lock, so as not to race APB_CONFIG_DIR in parallel.
pub(crate) static CROSS_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn seed_noagent_run(root: &Path) {
    apb_core::registry::init_project(root).unwrap();
    let vdir = root.join(".apb/playbooks/noagent/1.0.0");
    fs::create_dir_all(&vdir).unwrap();
    let yaml = NOAGENT
        .replace("id: noagent_sv", "id: noagent")
        .replace("No Agent Supervised", "No Agent");
    fs::write(vdir.join("playbook.yaml"), yaml).unwrap();
    fs::write(root.join(".apb/playbooks/noagent/current"), "1.0.0").unwrap();
}

#[tokio::test]
async fn run_status_resolves_foreign_workspace() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let cfg = tempfile::tempdir().unwrap();
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var("APB_CONFIG_DIR", cfg.path());
        std::env::remove_var("APB_NO_REGISTRY");
        std::env::remove_var("CI");
    }

    seed_noagent_run(a.path());
    seed_noagent_run(b.path());
    apb_core::projects::touch(a.path());
    apb_core::projects::touch(b.path());
    let b_id = apb_core::workspace::ensure_id(b.path()).unwrap();

    let run_id =
        apb_engine::run_background(b.path(), "noagent", None, apb_engine::RunOptions::default())
            .unwrap();
    let run_dir = b.path().join(".apb/runs").join(&run_id);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if let Ok(events) = apb_engine::event::read_all(&run_dir)
            && events.iter().any(|e| {
                matches!(
                    e.payload,
                    apb_engine::event::EventPayload::RunFinished { .. }
                )
            })
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    let server = WfMcp::new(a.path().to_path_buf());
    let res = server
        .run_status(Parameters(RunRefArgs {
            run_id: run_id.clone(),
            workspace: Some(b_id),
        }))
        .await;
    assert_eq!(
        res.is_error,
        Some(false),
        "unexpected error: {}",
        result_text(&res)
    );
    assert!(result_text(&res).contains(&run_id));

    unsafe {
        std::env::remove_var("APB_CONFIG_DIR");
    }
}

#[tokio::test]
async fn unreachable_workspace_returns_structured_error() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let cfg = tempfile::tempdir().unwrap();
    let a = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var("APB_CONFIG_DIR", cfg.path());
        std::env::remove_var("APB_NO_REGISTRY");
        std::env::remove_var("CI");
    }

    seed_noagent_run(a.path());
    let gone = tempfile::tempdir().unwrap();
    seed_noagent_run(gone.path());
    apb_core::projects::touch(gone.path());
    let gone_id = apb_core::workspace::ensure_id(gone.path()).unwrap();
    drop(gone);

    let server = WfMcp::new(a.path().to_path_buf());
    let res = server
        .run_status(Parameters(RunRefArgs {
            run_id: "whatever".into(),
            workspace: Some(gone_id),
        }))
        .await;
    assert!(
        result_text(&res).contains("workspace_unreachable"),
        "got: {}",
        result_text(&res)
    );

    unsafe {
        std::env::remove_var("APB_CONFIG_DIR");
    }
}

// Two-phase cross-workspace launch (spec 7, Task 11).
async fn prepared_token(server: &WfMcp, b_id: &str) -> serde_json::Value {
    let res = server
        .playbook_prepare_run(Parameters(PlaybookPrepareRunArgs {
            id: "noagent".into(),
            version: None,
            workspace: b_id.to_string(),
            params: BTreeMap::new(),
        }))
        .await;
    serde_json::from_str(&result_text(&res)).unwrap()
}

/// Approves the digest of a version already on disk (the trust state a save
/// through apb leaves behind), for tests that seed definitions by hand.
fn approve_version(root: &Path, id: &str, version: &str) {
    let yaml = std::fs::read_to_string(
        root.join(".apb/playbooks")
            .join(id)
            .join(version)
            .join("playbook.yaml"),
    )
    .unwrap();
    apb_core::trust::TrustStore::load()
        .approve(
            &apb_core::scope::digest_str(&yaml),
            id,
            apb_core::trust::OriginKind::LocallyApproved,
        )
        .unwrap();
}

fn setup_two(cfg: &Path) -> (tempfile::TempDir, tempfile::TempDir, String) {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var("APB_CONFIG_DIR", cfg);
        std::env::remove_var("APB_NO_REGISTRY");
        std::env::remove_var("CI");
    }
    seed_noagent_run(a.path());
    seed_noagent_run(b.path());
    // Pipeline B must be trusted+active, so that preflight lets it through.
    approve_version(b.path(), "noagent", "1.0.0");
    apb_core::projects::touch(b.path());
    let b_id = apb_core::workspace::ensure_id(b.path()).unwrap();
    (a, b, b_id)
}

fn run_finished(root: &Path, run_id: &str) -> bool {
    let run_dir = root.join(".apb/runs").join(run_id);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if let Ok(events) = apb_engine::event::read_all(&run_dir)
            && events.iter().any(|e| {
                matches!(
                    e.payload,
                    apb_engine::event::EventPayload::RunFinished { .. }
                )
            })
        {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    false
}

#[tokio::test]
async fn prepare_then_execute_runs_in_target_workspace() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let cfg = tempfile::tempdir().unwrap();
    let (a, b, b_id) = setup_two(cfg.path());

    let server = WfMcp::new(a.path().to_path_buf());
    let plan = prepared_token(&server, &b_id).await;
    let token = plan["plan_token"].as_str().unwrap().to_string();

    let res = server
        .playbook_execute_plan(Parameters(PlaybookExecutePlanArgs {
            plan_token: token,
            acknowledge_untrusted: None,
            confirm_irreversible: None,
            budget: None,
            launch_version: None,
            launch_choice: None,
            confirm_launch: None,
            external_data: None,
        }))
        .await;
    let out: serde_json::Value = serde_json::from_str(&result_text(&res)).unwrap();
    let run_id = out["run_ref"]["run_id"]
        .as_str()
        .expect("run_id present")
        .to_string();
    assert_eq!(out["run_ref"]["workspace_id"], b_id);
    // The run is prepared in B and handed to a detached `apb __drive-run`
    // process (driving it to completion is proven against the real binary in
    // the apb-cli detached-driver suite; this test binary is not `apb`).
    let events = apb_engine::event::read_all(&b.path().join(".apb/runs").join(&run_id)).unwrap();
    assert!(
        events.iter().any(|e| matches!(
            e.payload,
            apb_engine::event::EventPayload::RunStarted { .. }
        )),
        "the run must be prepared in target workspace B"
    );
    assert!(
        !a.path().join(".apb/runs").join(&run_id).exists(),
        "the run must not land in the calling workspace A"
    );

    unsafe {
        std::env::remove_var("APB_CONFIG_DIR");
    }
}

#[tokio::test]
async fn token_is_single_use() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let cfg = tempfile::tempdir().unwrap();
    let (a, _b, b_id) = setup_two(cfg.path());
    let server = WfMcp::new(a.path().to_path_buf());
    let plan = prepared_token(&server, &b_id).await;
    let token = plan["plan_token"].as_str().unwrap().to_string();

    let first = server
        .playbook_execute_plan(Parameters(PlaybookExecutePlanArgs {
            plan_token: token.clone(),
            acknowledge_untrusted: None,
            confirm_irreversible: None,
            budget: None,
            launch_version: None,
            launch_choice: None,
            confirm_launch: None,
            external_data: None,
        }))
        .await;
    assert!(result_text(&first).contains("run_ref"));
    let second = server
        .playbook_execute_plan(Parameters(PlaybookExecutePlanArgs {
            plan_token: token,
            acknowledge_untrusted: None,
            confirm_irreversible: None,
            budget: None,
            launch_version: None,
            launch_choice: None,
            confirm_launch: None,
            external_data: None,
        }))
        .await;
    assert!(
        result_text(&second).contains("plan_replayed"),
        "got: {}",
        result_text(&second)
    );

    unsafe {
        std::env::remove_var("APB_CONFIG_DIR");
    }
}

#[tokio::test]
async fn digest_drift_invalidates_plan() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let cfg = tempfile::tempdir().unwrap();
    let (a, b, b_id) = setup_two(cfg.path());
    let server = WfMcp::new(a.path().to_path_buf());
    let plan = prepared_token(&server, &b_id).await;
    let token = plan["plan_token"].as_str().unwrap().to_string();

    // Drift: edit the definition in B after prepare.
    let vpath = b.path().join(".apb/playbooks/noagent/1.0.0/playbook.yaml");
    let cur = std::fs::read_to_string(&vpath).unwrap();
    std::fs::write(&vpath, format!("{cur}# drift\n")).unwrap();
    // Re-approve the new digest, so preflight does not fail on trust and
    // we verify plan_stale specifically.
    approve_version(b.path(), "noagent", "1.0.0");

    let res = server
        .playbook_execute_plan(Parameters(PlaybookExecutePlanArgs {
            plan_token: token,
            acknowledge_untrusted: None,
            confirm_irreversible: None,
            budget: None,
            launch_version: None,
            launch_choice: None,
            confirm_launch: None,
            external_data: None,
        }))
        .await;
    assert!(
        result_text(&res).contains("plan_stale"),
        "got: {}",
        result_text(&res)
    );

    unsafe {
        std::env::remove_var("APB_CONFIG_DIR");
    }
}

#[tokio::test]
async fn tampered_token_is_rejected() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let cfg = tempfile::tempdir().unwrap();
    let (a, _b, b_id) = setup_two(cfg.path());
    let server = WfMcp::new(a.path().to_path_buf());
    let plan = prepared_token(&server, &b_id).await;
    let token = plan["plan_token"].as_str().unwrap().to_string();
    // Flip the last character of the signature.
    let mut chars: Vec<char> = token.chars().collect();
    let last = chars.len() - 1;
    chars[last] = if chars[last] == '0' { '1' } else { '0' };
    let forged: String = chars.into_iter().collect();

    let res = server
        .playbook_execute_plan(Parameters(PlaybookExecutePlanArgs {
            plan_token: forged,
            acknowledge_untrusted: None,
            confirm_irreversible: None,
            budget: None,
            launch_version: None,
            launch_choice: None,
            confirm_launch: None,
            external_data: None,
        }))
        .await;
    assert!(
        result_text(&res).contains("invalid_plan_token"),
        "got: {}",
        result_text(&res)
    );

    unsafe {
        std::env::remove_var("APB_CONFIG_DIR");
    }
}

// Review regression (Critical #1): a local playbook cannot be run past
// the gate by giving its own workspace_id in the two-phase contract.
#[tokio::test]
async fn self_workspace_prepare_is_rejected() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let cfg = tempfile::tempdir().unwrap();
    let (a, _b, _b_id) = setup_two(cfg.path());
    let server = WfMcp::new(a.path().to_path_buf());
    let a_id = apb_core::workspace::ensure_id(a.path()).unwrap();

    let res = server
        .playbook_prepare_run(Parameters(PlaybookPrepareRunArgs {
            id: "noagent".into(),
            version: None,
            workspace: a_id,
            params: BTreeMap::new(),
        }))
        .await;
    assert!(
        result_text(&res).contains("use_playbook_run_for_current_workspace"),
        "got: {}",
        result_text(&res)
    );

    unsafe {
        std::env::remove_var("APB_CONFIG_DIR");
    }
}

// Review regression (Critical #1): an untrusted playbook of another
// workspace does not run without acknowledge.
#[tokio::test]
async fn untrusted_foreign_plan_requires_acknowledge() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let cfg = tempfile::tempdir().unwrap();
    // Like setup_two, but we do NOT approve playbook B.
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var("APB_CONFIG_DIR", cfg.path());
        std::env::remove_var("APB_NO_REGISTRY");
        std::env::remove_var("CI");
    }
    seed_noagent_run(a.path());
    seed_noagent_run(b.path());
    apb_core::projects::touch(b.path());
    let b_id = apb_core::workspace::ensure_id(b.path()).unwrap();

    let server = WfMcp::new(a.path().to_path_buf());
    let plan = prepared_token(&server, &b_id).await;
    assert_eq!(plan["plan"]["trusted"], false, "B playbook is untrusted");
    let token = plan["plan_token"].as_str().unwrap().to_string();

    let refused = server
        .playbook_execute_plan(Parameters(PlaybookExecutePlanArgs {
            plan_token: token.clone(),
            acknowledge_untrusted: None,
            confirm_irreversible: None,
            budget: None,
            launch_version: None,
            launch_choice: None,
            confirm_launch: None,
            external_data: None,
        }))
        .await;
    assert!(
        result_text(&refused).contains("untrusted_requires_acknowledge"),
        "got: {}",
        result_text(&refused)
    );

    let ok = server
        .playbook_execute_plan(Parameters(PlaybookExecutePlanArgs {
            plan_token: token,
            acknowledge_untrusted: Some(true),
            confirm_irreversible: None,
            budget: None,
            launch_version: None,
            launch_choice: None,
            confirm_launch: None,
            external_data: None,
        }))
        .await;
    assert!(
        result_text(&ok).contains("run_ref"),
        "got: {}",
        result_text(&ok)
    );

    unsafe {
        std::env::remove_var("APB_CONFIG_DIR");
    }
}

/// A cross-workspace plan runs its whole sub-playbook tree through the same
/// gate as `playbook_run`: an approved parent does not carry an unapproved
/// child past it without an acknowledge.
#[tokio::test]
async fn execute_plan_refuses_an_unapproved_child_without_acknowledge() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let cfg = tempfile::tempdir().unwrap();
    let (a, b, b_id) = setup_two(cfg.path());
    let seed = |id: &str, yaml: &str| {
        let vdir = b.path().join(".apb/playbooks").join(id).join("1.0.0");
        fs::create_dir_all(&vdir).unwrap();
        fs::write(vdir.join("playbook.yaml"), yaml).unwrap();
        fs::write(
            b.path().join(".apb/playbooks").join(id).join("current"),
            "1.0.0",
        )
        .unwrap();
    };
    seed(
        "pp",
        "schema: 2\nid: pp\nname: pp\nversion: 1.0.0\nnodes:\n  - { id: s, type: start }\n  - { id: sub, type: playbook, playbook: child }\n  - { id: f, type: finish, outcome: success }\nedges:\n  - { from: s, to: sub }\n  - { from: sub, to: f }\n",
    );
    seed(
        "child",
        "schema: 2\nid: child\nname: child\nversion: 1.0.0\nnodes:\n  - { id: s, type: start }\n  - { id: f, type: finish, outcome: success }\nedges:\n  - { from: s, to: f }\n",
    );
    approve_version(b.path(), "pp", "1.0.0");

    let server = WfMcp::new(a.path().to_path_buf());
    let res = server
        .playbook_prepare_run(Parameters(PlaybookPrepareRunArgs {
            id: "pp".into(),
            version: None,
            workspace: b_id.clone(),
            params: BTreeMap::new(),
        }))
        .await;
    let plan: serde_json::Value = serde_json::from_str(&result_text(&res)).unwrap();
    assert_eq!(plan["plan"]["children"][0]["id"], "child", "got: {plan}");
    assert_eq!(plan["plan"]["children"][0]["trusted"], false, "got: {plan}");
    let token = plan["plan_token"].as_str().unwrap().to_string();

    let refused = server
        .playbook_execute_plan(Parameters(PlaybookExecutePlanArgs {
            plan_token: token,
            acknowledge_untrusted: None,
            confirm_irreversible: None,
            budget: None,
            launch_version: None,
            launch_choice: None,
            confirm_launch: None,
            external_data: None,
        }))
        .await;
    let out: serde_json::Value = serde_json::from_str(&result_text(&refused)).unwrap();
    assert_eq!(
        out["policy_refusal"]["policy"], "untrusted_requires_acknowledge",
        "got: {out}"
    );
    assert_eq!(out["policy_refusal"]["id"], "child", "got: {out}");

    unsafe {
        std::env::remove_var("APB_CONFIG_DIR");
    }
}

// Review regression (Important #2): a global playbook is started via
// playbook_run with scope=global and runs in the current project.
#[tokio::test]
async fn global_scope_playbook_runs_in_current_project() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let cfg = tempfile::tempdir().unwrap();
    let proj = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var("APB_CONFIG_DIR", cfg.path());
        std::env::remove_var("APB_NO_REGISTRY");
        std::env::remove_var("CI");
    }
    apb_core::registry::init_project(proj.path()).unwrap();
    // A global playbook lives at <config_dir>/playbooks/ (without .apb).
    let gdir = cfg.path().join("playbooks/noagent/1.0.0");
    std::fs::create_dir_all(&gdir).unwrap();
    let gyaml = NOAGENT
        .replace("id: noagent_sv", "id: noagent")
        .replace("No Agent Supervised", "No Agent");
    std::fs::write(gdir.join("playbook.yaml"), &gyaml).unwrap();
    std::fs::write(cfg.path().join("playbooks/noagent/current"), "1.0.0").unwrap();
    // Approve the digest, so the gate lets it through without acknowledge.
    let mut trust = apb_core::trust::TrustStore::load();
    trust
        .approve(
            &apb_core::scope::digest_str(&gyaml),
            "noagent",
            apb_core::trust::OriginKind::LocallyApproved,
        )
        .unwrap();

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
            supervise: None,
            background: None,
            acknowledge_untrusted: None,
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
    let run_id = out["run_id"].as_str().expect("run_id present").to_string();
    assert_eq!(out["scope"], "global");
    // The run landed in the project's .apb/runs, not in the global store.
    assert!(
        run_finished(proj.path(), &run_id),
        "global playbook should run in the current project"
    );

    unsafe {
        std::env::remove_var("APB_CONFIG_DIR");
    }
}

/// Tier-0 must reach an old-revision host through the `initialize` result
/// `instructions` field and a new-revision host through the stateless-core
/// `server/discover` channel. rmcp derives `DiscoverResult` from `get_info`,
/// so the single `get_info` override feeds both; this pins that neither
/// channel silently drops TIER0.
#[test]
fn tier0_reaches_both_the_initialize_and_discover_channels() {
    use rmcp::model::{DiscoverResult, ProtocolVersion};

    let dir = seeded_root();
    let server = WfMcp::new(dir.path().to_path_buf());

    // Old-revision channel: the `initialize` result carries the instructions.
    let info = server.get_info();
    assert_eq!(
        info.instructions.as_deref(),
        Some(crate::instructions::TIER0),
        "initialize result lost TIER0"
    );

    // New-revision channel: `server/discover` is derived from `get_info`, the
    // same derivation rmcp's default `discover` handler performs.
    let discover = DiscoverResult::from_server_info(
        ProtocolVersion::KNOWN_VERSIONS.to_vec(),
        server.get_info(),
    );
    assert_eq!(
        discover.instructions.as_deref(),
        Some(crate::instructions::TIER0),
        "server/discover lost TIER0"
    );
}

// --- issue #165 Part 16: catalog ranking off the async runtime --------------

/// A slow decision provider must not stall the server: the ranking request
/// runs on the blocking pool, so another tool call on the same
/// current-thread runtime completes while it is in flight. The server's
/// instructions stay TIER0 with the use enabled.
#[tokio::test]
async fn catalog_ranking_runs_off_the_runtime_and_keeps_tier0() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let cfg = tempfile::tempdir().unwrap();
    let reply = r#"{"model":"jev-test","answers":{"best":{"type":"choice","choice":"p1","probabilities":{"p1":0.9,"none_of_these":0.1},"confidence":0.8},"needs_playbook":{"type":"noul","noul":0.7}},"usage":{"input_tokens":10,"output_tokens":1}}"#;
    let stub = apb_decide::testing::StubServer::start(vec![
        apb_decide::testing::StubResponse::json(200, reply)
            .delayed(std::time::Duration::from_millis(1200)),
    ]);
    fs::write(
        cfg.path().join("decisions.yaml"),
        format!(
            "mode: advise\ntimeout_ms: 5000\nproviders: [{{ id: slow, kind: systemone, base_url: '{}', model: jev-test }}]\nuses: {{ catalog_rank: {{ mode: advise }} }}\n",
            stub.base_url
        ),
    )
    .unwrap();
    unsafe {
        std::env::set_var("APB_CONFIG_DIR", cfg.path());
        std::env::remove_var("APB_DECISIONS");
    }
    let dir = seeded_root();
    let server = WfMcp::new(dir.path().to_path_buf());
    let started = std::time::Instant::now();
    let ranking = {
        let server = server.clone();
        tokio::spawn(async move {
            server
                .playbook_catalog(Parameters(PlaybookCatalogArgs {
                    revision: None,
                    limit: None,
                    workspace: None,
                    query: Some("implement the task".into()),
                    fit: None,
                }))
                .await
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let list = server
        .playbook_list(Parameters(PlaybookListArgs::default()))
        .await;
    assert_eq!(list.is_error, Some(false));
    assert!(
        started.elapsed() < std::time::Duration::from_millis(1000),
        "the concurrent call waited for the ranking: {:?}",
        started.elapsed()
    );
    assert!(!ranking.is_finished(), "the ranking is still in flight");
    let result = ranking.await.unwrap();
    let v: serde_json::Value = serde_json::from_str(&result_text(&result)).unwrap();
    assert_eq!(v["ranked"][0]["p"], serde_json::json!(0.9), "{v}");
    assert_eq!(v["ranking"]["provider"], "slow");
    assert_eq!(
        server.get_info().instructions.as_deref(),
        Some(crate::instructions::TIER0)
    );
    unsafe {
        std::env::remove_var("APB_CONFIG_DIR");
    }
}

/// `APB_EXECUTION=cli` wins over `execution: host`, and says so: the start
/// stays non-blocking and the response carries the execution block and the
/// note.
#[tokio::test]
async fn a_host_request_under_the_kill_switch_returns_the_execution_note() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let cfg = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().expect("tempdir");
    unsafe {
        std::env::set_var("APB_CONFIG_DIR", cfg.path());
        std::env::set_var("APB_EXECUTION", "cli");
    }
    seed_noagent(dir.path());
    let server = WfMcp::new(dir.path().to_path_buf());
    let result = server
        .playbook_run(Parameters(PlaybookRunArgs {
            deadline: None,
            start_key: None,
            start_key_reuse: None,
            id: "noagent_sv".to_string(),
            version: None,
            params: BTreeMap::new(),
            instruction: None,
            supervise: None,
            background: None,
            acknowledge_untrusted: Some(true),
            confirm_irreversible: None,
            scope: None,
            continued_from: None,
            worktree: None,
            execution: Some("host".to_string()),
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
    unsafe {
        std::env::remove_var("APB_EXECUTION");
        std::env::remove_var("APB_CONFIG_DIR");
    }
    assert_eq!(result.is_error, Some(false), "{}", result_text(&result));
    let v: serde_json::Value = serde_json::from_str(&result_text(&result)).expect("json body");
    assert_eq!(v["execution"]["mode"], "cli", "{v}");
    let notes = v["execution_notes"].to_string();
    assert!(
        notes.contains("execution: host was requested") && notes.contains("APB_EXECUTION=cli"),
        "{v}"
    );
    assert!(
        v.get("outcome").is_none(),
        "a host request never becomes a blocking run: {v}"
    );
}

/// H10: the host-mode section of `playbook_howto` lets only the person pick
/// host mode; the agent never selects it on its own.
#[test]
fn playbook_howto_never_lets_the_agent_pick_host_mode_itself() {
    let howto = crate::tools::playbook_howto().unwrap()["howto"]
        .as_str()
        .unwrap()
        .to_string();
    let section = howto
        .split("## Host execution mode")
        .nth(1)
        .and_then(|rest| rest.split("\n## ").next())
        .expect("HOWTO has a host execution mode section");
    let flat = section.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        !flat.contains("cannot or must not have apb spawn"),
        "no self-selection clause: {flat}"
    );
    assert!(flat.contains("explicitly asks"), "{flat}");
    assert!(flat.contains("Do not choose it yourself"), "{flat}");
}

// --- 0.24.0 irreversible consent ---

/// Points `APB_CONFIG_DIR` at a temp dir and restores the prior value on
/// drop, so a failed assertion cannot leak it into later tests. Held under
/// `CROSS_ENV_LOCK`.
struct ConfigDirGuard {
    prior: Option<std::ffi::OsString>,
    _dir: tempfile::TempDir,
}

impl ConfigDirGuard {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let prior = std::env::var_os("APB_CONFIG_DIR");
        // SAFETY: under CROSS_ENV_LOCK, like every env mutation in this file.
        unsafe { std::env::set_var("APB_CONFIG_DIR", dir.path()) };
        Self { prior, _dir: dir }
    }
}

impl Drop for ConfigDirGuard {
    fn drop(&mut self) {
        // SAFETY: under CROSS_ENV_LOCK.
        unsafe {
            match &self.prior {
                Some(v) => std::env::set_var("APB_CONFIG_DIR", v),
                None => std::env::remove_var("APB_CONFIG_DIR"),
            }
        }
    }
}

/// Seeds playbook `rel` (NOAGENT with `effects: [irreversible]`), approved
/// when `trusted`.
fn seed_rel(root: &Path, trusted: bool) {
    apb_core::registry::init_project(root).unwrap();
    let yaml = NOAGENT
        .replace("id: noagent_sv", "id: rel")
        .replace("nodes:", "effects: [irreversible]\nnodes:");
    let vdir = root.join(".apb/playbooks/rel/1.0.0");
    fs::create_dir_all(&vdir).unwrap();
    fs::write(vdir.join("playbook.yaml"), &yaml).unwrap();
    fs::write(root.join(".apb/playbooks/rel/current"), "1.0.0").unwrap();
    if trusted {
        approve_version(root, "rel", "1.0.0");
    }
}

fn rel_args(
    ack: Option<bool>,
    confirm: Option<ConfirmIrreversibleArg>,
    background: Option<bool>,
    supervise: Option<&str>,
) -> PlaybookRunArgs {
    PlaybookRunArgs {
        deadline: None,
        start_key: None,
        start_key_reuse: None,
        id: "rel".into(),
        version: None,
        params: BTreeMap::new(),
        instruction: None,
        supervise: supervise.map(str::to_string),
        background,
        acknowledge_untrusted: ack,
        confirm_irreversible: confirm,
        scope: None,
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
    }
}

fn no_runs(root: &Path) -> bool {
    fs::read_dir(root.join(".apb/runs"))
        .map(|mut d| d.next().is_none())
        .unwrap_or(true)
}

fn manifest_consent_of(root: &Path, run_id: &str) -> apb_engine::consent::RunConsent {
    apb_engine::manifest::read(&root.join(".apb/runs").join(run_id))
        .unwrap()
        .and_then(|m| m.consent)
        .expect("the manifest records the consent")
}

async fn call_run(
    server: &WfMcp,
    args: PlaybookRunArgs,
    client: Option<&str>,
) -> serde_json::Value {
    let res = server
        .playbook_run_for(Parameters(args), client.map(str::to_string))
        .await;
    serde_json::from_str(&result_text(&res)).unwrap()
}

/// Every MCP start path (blocking, `background`, `supervise: "self"`), with
/// and without a client name: a TRUSTED irreversible playbook is refused
/// without `confirm_irreversible` (with its sources and nonce, no run
/// written), refused again for a stale nonce, and started with the nonce,
/// the manifest recording `mcp` or `mcp:<client>`.
#[tokio::test]
async fn every_mcp_start_path_needs_the_consent_nonce_for_an_irreversible_playbook() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    /// (name, background, supervise, client, expected `by`).
    type Mode<'a> = (
        &'a str,
        Option<bool>,
        Option<&'a str>,
        Option<&'a str>,
        &'a str,
    );
    let modes: [Mode; 4] = [
        ("blocking", None, None, None, "mcp"),
        ("background", Some(true), None, None, "mcp"),
        ("supervised", None, Some("self"), None, "mcp"),
        (
            "background with a client",
            Some(true),
            None,
            Some("claude-code"),
            "mcp:claude-code",
        ),
    ];
    for (mode, background, supervise, client, by) in modes {
        let proj = tempfile::tempdir().unwrap();
        seed_rel(proj.path(), true);
        let server = WfMcp::new(proj.path().to_path_buf());

        let out = call_run(&server, rel_args(None, None, background, supervise), client).await;
        let refusal = &out["policy_refusal"];
        assert_eq!(
            refusal["policy"], "irreversible_requires_confirmation",
            "{mode}: {out}"
        );
        assert_eq!(
            refusal["sources"],
            serde_json::json!(["playbook"]),
            "{mode}"
        );
        assert!(
            refusal["detail"]
                .as_str()
                .unwrap()
                .contains("confirm_irreversible"),
            "{mode}: the refusal says what to pass: {out}"
        );
        let nonce = refusal["consent_nonce"]
            .as_str()
            .expect("a nonce")
            .to_string();
        // Beside the refusal, the start action that answers it, carrying
        // the same nonce and taken by a person only.
        let action = &out["start_actions"][0];
        assert_eq!(
            action["code"], "confirm_irreversible_start",
            "{mode}: {out}"
        );
        assert_eq!(
            action["args"][0]["value"]["value"],
            nonce.as_str(),
            "{mode}"
        );
        assert_eq!(
            action["principals"],
            serde_json::json!(["person"]),
            "{mode}"
        );
        assert!(
            no_runs(proj.path()),
            "{mode}: a refused start writes no run"
        );

        let stale = Some(ConfirmIrreversibleArg::Nonce("consent-stale".into()));
        let out = call_run(
            &server,
            rel_args(None, stale, background, supervise),
            client,
        )
        .await;
        assert!(
            out["policy_refusal"]["reason"]
                .as_str()
                .is_some_and(|r| r.starts_with("consent_nonce_mismatch")),
            "{mode}: {out}"
        );
        assert!(no_runs(proj.path()), "{mode}");

        let confirm = Some(ConfirmIrreversibleArg::Nonce(nonce));
        let out = call_run(
            &server,
            rel_args(None, confirm, background, supervise),
            client,
        )
        .await;
        let run_id = out["run_id"]
            .as_str()
            .unwrap_or_else(|| panic!("{mode}: {out}"));
        assert!(out.get("deprecation").is_none(), "{mode}: {out}");
        let consent = manifest_consent_of(proj.path(), run_id);
        assert!(consent.irreversible, "{mode}");
        assert_eq!(consent.by, by, "{mode}");
        assert_eq!(consent.sources, vec!["playbook".to_string()], "{mode}");
        if background.is_none() && supervise.is_none() {
            assert!(run_finished(proj.path(), run_id), "{mode}");
        } else {
            let _ = tools::run_stop(proj.path(), run_id);
        }
    }
}

/// The two questions stay apart: consent to irreversible effects does not
/// acknowledge untrusted content, and the trust refusal of an irreversible
/// playbook names its irreversible sources and nonce so one question covers
/// both. For one release `acknowledge_untrusted: true` alone still counts as
/// the consent, with a deprecation note.
#[tokio::test]
async fn trust_and_irreversible_consent_are_separate_questions() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let proj = tempfile::tempdir().unwrap();
    seed_rel(proj.path(), false);
    let server = WfMcp::new(proj.path().to_path_buf());

    let out = call_run(&server, rel_args(None, None, None, None), None).await;
    let refusal = &out["policy_refusal"];
    assert_eq!(refusal["policy"], "untrusted_requires_acknowledge", "{out}");
    assert_eq!(
        refusal["irreversible"],
        serde_json::json!(["playbook"]),
        "{out}"
    );
    let nonce = refusal["consent_nonce"]
        .as_str()
        .expect("a nonce")
        .to_string();

    // The irreversible consent alone does not get past trust.
    let confirm = || Some(ConfirmIrreversibleArg::Nonce(nonce.clone()));
    let out = call_run(&server, rel_args(None, confirm(), None, None), None).await;
    assert_eq!(
        out["policy_refusal"]["policy"], "untrusted_requires_acknowledge",
        "{out}"
    );
    assert!(no_runs(proj.path()));

    // Both answers in one retry: runs, no deprecation.
    let out = call_run(&server, rel_args(Some(true), confirm(), None, None), None).await;
    let run_id = out["run_id"].as_str().unwrap_or_else(|| panic!("{out}"));
    assert!(out.get("deprecation").is_none(), "{out}");
    assert!(run_finished(proj.path(), run_id));

    // The old way: trust acknowledgement alone, accepted with a note.
    let out = call_run(&server, rel_args(Some(true), None, None, None), None).await;
    let run_id = out["run_id"].as_str().unwrap_or_else(|| panic!("{out}"));
    assert!(
        out["deprecation"]
            .as_str()
            .is_some_and(|d| d.contains("confirm_irreversible")),
        "{out}"
    );
    assert!(run_finished(proj.path(), run_id));
    assert_eq!(manifest_consent_of(proj.path(), run_id).by, "mcp");
}

/// `playbook_execute_plan` of an irreversible plan needs the consent nonce
/// too, and records `mcp:<client>`.
#[tokio::test]
async fn execute_plan_needs_the_consent_nonce_and_records_the_client() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let cfg_dir = std::path::PathBuf::from(std::env::var_os("APB_CONFIG_DIR").unwrap());
    let (a, b, b_id) = setup_two(&cfg_dir);
    // Make B's playbook irreversible and trusted.
    let vfile = b.path().join(".apb/playbooks/noagent/1.0.0/playbook.yaml");
    let yaml = fs::read_to_string(&vfile).unwrap();
    fs::write(
        &vfile,
        yaml.replace("nodes:", "effects: [irreversible]\nnodes:"),
    )
    .unwrap();
    approve_version(b.path(), "noagent", "1.0.0");
    let server = WfMcp::new(a.path().to_path_buf());

    let execute = |confirm: Option<ConfirmIrreversibleArg>, token: String| {
        server.playbook_execute_plan_for(
            Parameters(PlaybookExecutePlanArgs {
                plan_token: token,
                acknowledge_untrusted: None,
                confirm_irreversible: confirm,
                budget: None,
                launch_version: None,
                launch_choice: None,
                confirm_launch: None,
                external_data: None,
            }),
            Some("claude-code".to_string()),
        )
    };
    let token = prepared_token(&server, &b_id).await["plan_token"]
        .as_str()
        .unwrap()
        .to_string();
    let out: serde_json::Value =
        serde_json::from_str(&result_text(&execute(None, token.clone()).await)).unwrap();
    let refusal = &out["policy_refusal"];
    assert_eq!(
        refusal["policy"], "irreversible_requires_confirmation",
        "{out}"
    );
    let nonce = refusal["consent_nonce"].as_str().unwrap().to_string();
    assert!(no_runs(b.path()), "a refused plan writes no run");

    // The refusal did not burn the token: the retry with the nonce runs.
    let out: serde_json::Value = serde_json::from_str(&result_text(
        &execute(Some(ConfirmIrreversibleArg::Nonce(nonce)), token).await,
    ))
    .unwrap();
    let run_id = out["run_ref"]["run_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{out}"));
    assert_eq!(manifest_consent_of(b.path(), run_id).by, "mcp:claude-code");
}

/// MCP `run_resume` of a run with no consent recorded (as one an older apb
/// started) asks once, bound to the nonce, and records the consent.
#[tokio::test]
async fn run_resume_asks_once_for_a_run_without_consent() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    apb_core::run_origin::ensure_key().unwrap();
    let proj = tempfile::tempdir().unwrap();
    seed_noagent_run(proj.path());
    approve_version(proj.path(), "noagent", "1.0.0");
    let server = WfMcp::new(proj.path().to_path_buf());
    let res = server
        .playbook_run(Parameters(PlaybookRunArgs {
            id: "noagent".into(),
            ..rel_args(None, None, None, None)
        }))
        .await;
    let out: serde_json::Value = serde_json::from_str(&result_text(&res)).unwrap();
    let run_id = out["run_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{out}"))
        .to_string();
    assert!(run_finished(proj.path(), &run_id));
    // The snapshot is the irreversible version an older apb ignored.
    let snap = proj
        .path()
        .join(".apb/runs")
        .join(&run_id)
        .join("playbook.yaml");
    let yaml = fs::read_to_string(&snap).unwrap();
    fs::write(
        &snap,
        yaml.replace("nodes:", "effects: [irreversible]\nnodes:"),
    )
    .unwrap();

    let resume = |confirm: Option<ConfirmIrreversibleArg>| {
        server.run_resume_for(
            RunResumeArgs {
                deadline: None,
                run_id: run_id.clone(),
                from_node: Some("note".into()),
                retry_now: false,
                node: None,
                allow_environment_drift: false,
                acknowledge_untrusted: Some(true),
                confirm_irreversible: confirm,
                workspace: None,
                budget: None,
                confirm_budget: None,
                launch_version: None,
                launch_choice: None,
                confirm_launch: None,
                external_data: None,
            },
            Some("claude-code".into()),
        )
    };
    let out: serde_json::Value = serde_json::from_str(&result_text(&resume(Some(
        ConfirmIrreversibleArg::Nonce("consent-stale".into()),
    ))))
    .unwrap();
    let refusal = &out["policy_refusal"];
    assert_eq!(
        refusal["policy"], "irreversible_requires_confirmation",
        "{out}"
    );
    assert_eq!(refusal["resume"], true);
    let nonce = refusal["consent_nonce"].as_str().unwrap().to_string();

    let out = result_text(&resume(Some(ConfirmIrreversibleArg::Nonce(nonce))));
    assert!(!out.contains("policy_refusal"), "{out}");
    assert_eq!(
        manifest_consent_of(proj.path(), &run_id).by,
        "mcp:claude-code"
    );
}

/// Every `run_task_submit` argument but the workspace is in the tool
/// reference: the schema the server publishes and the documentation
/// cannot drift apart.
#[test]
fn every_run_task_submit_argument_is_documented() {
    let doc = include_str!("../../../../docs/MCP.md");
    let tools = WfMcp::new(PathBuf::from(".")).tool_router.list_all();
    let submit = tools.iter().find(|t| t.name == "run_task_submit").unwrap();
    let row = doc
        .lines()
        .find(|l| l.starts_with("| `run_task_submit` |"))
        .expect("run_task_submit row");
    let props = submit.input_schema["properties"].as_object().unwrap();
    for arg in props.keys().filter(|k| *k != "workspace") {
        assert!(row.contains(&format!("`{arg}`")), "run_task_submit `{arg}`");
    }
}

/// The run outcome is documented where an agent reads it: each tool row
/// names the fields its answer carries, and the Run outcome section names
/// every part of `outcome`.
#[test]
fn the_run_outcome_fields_are_documented_where_they_are_returned() {
    let doc = include_str!("../../../../docs/MCP.md");
    let row = |tool: &str| {
        doc.lines()
            .find(|l| l.starts_with(&format!("| `{tool}` |")))
            .unwrap_or_else(|| panic!("docs/MCP.md has no `{tool}` row"))
    };
    for (tool, fields) in [
        ("runs_list", &["needs_look"][..]),
        ("run_report", &["outcome", "baseline", "notes"][..]),
        (
            "run_task_submit",
            &["notes_dropped", "notes_dropped_reasons"][..],
        ),
    ] {
        let row = row(tool);
        for field in fields {
            assert!(
                row.contains(&format!("`{field}`")),
                "the `{tool}` row must name `{field}`"
            );
        }
    }
    let section = doc
        .split("\n## Run outcome\n")
        .nth(1)
        .and_then(|rest| rest.split("\n## ").next())
        .expect("a Run outcome section");
    for field in [
        "headline",
        "needs_look",
        "done",
        "verified",
        "unverified",
        "findings",
        "warnings",
        "baseline",
        "goal_reached",
        "agent_summary",
    ] {
        assert!(
            section.contains(&format!("`{field}`")),
            "the Run outcome section must name `{field}`"
        );
    }
}

// Billed use on the start tools.
mod billing;
// The run budget on the playbook tools (the pre-start decision, the start
// answer, the plan and playbook_get estimates).
mod budget;
// The corrections ledger: the list, a person's decision, and no run step.
mod corrections;
// The run deadline on `run_resume`: a grant, a refusal, a bad duration.
mod deadline;
// The start key on `playbook_run`: a repeat, a conflict, a candidate and a
// global start that do not change the request.
#[path = "../../../apb-engine/tests/support/driver_reaper.rs"]
mod driver_reaper;
mod start_key;
// External data runs on the start and run tools.
mod external_data;
// The launch policy of agents on the start and authoring tools.
mod launch;
mod notify;
// Known problems: the read, a person's decision and a recheck.
mod problems;
// Run quality: grading sessions, grades and the candidate.
mod quality;
mod readiness;
// A run's secret values on the run surfaces, in every spelling apb writes.
mod redaction;
// The repair of a failed run on the run tools, and the duty text.
mod repair;
// The scenario capture preview on the run tools.
mod scenario;
// The scope of a playbook id on the playbook tools.
mod scope;

/// Every next-action code maps to a tool this server really serves.
#[test]
fn every_next_action_code_maps_to_a_served_tool() {
    let served: Vec<String> = WfMcp::new(PathBuf::from("."))
        .tool_router
        .list_all()
        .into_iter()
        .map(|t| t.name.to_string())
        .collect();
    for code in apb_engine::next_action::ActionCode::ALL {
        let tool = crate::tools::actions::tool_of(code);
        assert!(served.iter().any(|t| t == tool), "{code:?} -> {tool}");
    }
}

/// The runs written under `root`.
fn runs_in(root: &Path) -> Vec<std::path::PathBuf> {
    fs::read_dir(root.join(".apb/runs"))
        .map(|d| d.flatten().map(|e| e.path()).collect())
        .unwrap_or_default()
}

/// A refusal of a start that leaves `who` without a value: the policy, a
/// `provide_param` start action for `who`, and no run.
fn assert_needs_who(answer: &str, root: &Path) {
    let v: serde_json::Value = serde_json::from_str(answer).unwrap();
    assert!(
        answer.contains(apb_engine::gate::PARAM_NEEDS_VALUE),
        "{answer}"
    );
    let actions = v["start_actions"].as_array().expect("start_actions");
    assert!(
        actions
            .iter()
            .any(|a| a["remedy"]["remedy"] == "provide_param" && a["remedy"]["name"] == "who"),
        "{answer}"
    );
    assert!(runs_in(root).is_empty(), "a refused start wrote a run");
}

const WHO: &str = "version: 1.0.0\nparams:\n  - { name: who, type: text }\n";

/// `playbook_run` without a value for a param that has no default and
/// nothing remembered is refused before anything starts.
#[tokio::test]
async fn playbook_run_refuses_a_param_without_a_value() {
    let dir = tempfile::tempdir().unwrap();
    seed_noagent(dir.path());
    let vdir = dir.path().join(".apb/playbooks/noagent_sv/1.0.0");
    fs::write(
        vdir.join("playbook.yaml"),
        NOAGENT.replace("version: 1.0.0\n", WHO),
    )
    .unwrap();
    let server = WfMcp::new(dir.path().to_path_buf());
    let result = server
        .playbook_run(Parameters(PlaybookRunArgs {
            deadline: None,
            start_key: None,
            start_key_reuse: None,
            id: "noagent_sv".to_string(),
            version: None,
            params: BTreeMap::new(),
            instruction: None,
            supervise: None,
            background: None,
            acknowledge_untrusted: Some(true),
            confirm_irreversible: None,
            scope: None,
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
    assert_needs_who(&result_text(&result), dir.path());
}

/// A signed plan prepared without the value is refused at execution the
/// same way, in the target workspace, before anything starts there.
#[tokio::test]
async fn playbook_execute_plan_refuses_a_param_without_a_value() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let cfg = tempfile::tempdir().unwrap();
    let (a, b, b_id) = setup_two(cfg.path());
    let yaml = NOAGENT
        .replace("id: noagent_sv", "id: noagent")
        .replace("No Agent Supervised", "No Agent")
        .replace("version: 1.0.0\n", WHO);
    fs::write(
        b.path().join(".apb/playbooks/noagent/1.0.0/playbook.yaml"),
        yaml,
    )
    .unwrap();
    approve_version(b.path(), "noagent", "1.0.0");
    let server = WfMcp::new(a.path().to_path_buf());
    let plan = prepared_token(&server, &b_id).await;
    let token = plan["plan_token"]
        .as_str()
        .unwrap_or_else(|| panic!("a plan: {plan}"))
        .to_string();
    let res = server
        .playbook_execute_plan(Parameters(PlaybookExecutePlanArgs {
            plan_token: token,
            acknowledge_untrusted: None,
            confirm_irreversible: None,
            budget: None,
            launch_version: None,
            launch_choice: None,
            confirm_launch: None,
            external_data: None,
        }))
        .await;
    assert_needs_who(&result_text(&res), b.path());
    assert!(runs_in(a.path()).is_empty());
    unsafe {
        std::env::remove_var("APB_CONFIG_DIR");
    }
}

/// `run_resume { retry_now }` on a run a live driver holds (this process):
/// the expedite is journaled as the host's (`host`), never the operator's,
/// and no driver starts. Refusals come in the dashboard's order (see
/// `next_actions_api_test::retry_now_expedites_a_live_run_...`) with its
/// codes: the arguments, then the run gate, then a node with nothing
/// waiting. The supervisor starts a waiting retry through
/// `supervisor_node_retry`, journaled as its own.
#[test]
fn run_resume_retry_now_expedites_a_live_run() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let proj = tempfile::tempdir().unwrap();
    apb_core::registry::init_project(proj.path()).unwrap();
    let dir = proj.path().join(".apb/runs/r-defer");
    fs::create_dir_all(&dir).unwrap();
    let now = apb_core::clock::now_ms_u64();
    let lines = [
        json!({"seq":0,"ts":now,"type":"run_started","playbook":"p","version":"1.0.0"}),
        json!({"seq":1,"ts":now,"type":"node_started","node":"work","attempt":1}),
        json!({"seq":2,"ts":now,"type":"retry_deferred","node":"work","after_attempt":1,"retry":1,"step":0,"binding":"b","delay_ms":3_600_000}),
        json!({"seq":3,"ts":now,"type":"node_started","node":"side","attempt":1}),
        json!({"seq":4,"ts":now,"type":"retry_deferred","node":"side","after_attempt":3,"retry":1,"step":0,"binding":"b","delay_ms":3_600_000}),
    ];
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    fs::write(dir.join("events.jsonl"), text).unwrap();
    fs::write(
        apb_engine::driver::driver_pid_path(&dir),
        std::process::id().to_string(),
    )
    .unwrap();
    let args = |node: &str| RunResumeArgs {
        deadline: None,
        run_id: "r-defer".into(),
        from_node: None,
        retry_now: true,
        node: Some(node.into()),
        allow_environment_drift: false,
        acknowledge_untrusted: None,
        confirm_irreversible: None,
        workspace: None,
        budget: None,
        confirm_budget: None,
        confirm_launch: None,
        launch_version: None,
        launch_choice: None,
        external_data: None,
    };
    let server = WfMcp::new(proj.path().to_path_buf());
    let refused = |args: RunResumeArgs| -> String {
        let out: serde_json::Value =
            serde_json::from_str(&result_text(&server.run_resume_for(args, None))).unwrap();
        out["error"]
            .as_str()
            .or(out["policy_refusal"]["policy"].as_str())
            .unwrap_or_else(|| panic!("not a refusal: {out}"))
            .to_string()
    };
    let last = |dir: &Path| {
        let events = apb_engine::event::read_all(dir).unwrap();
        serde_json::to_value(&events.last().unwrap().payload).unwrap()
    };

    // On a run directory this machine did not create: the arguments are
    // refused first, then the run gate refuses before anything about the
    // run's retries is told, and nothing is journaled.
    let with_from = RunResumeArgs {
        from_node: Some("work".into()),
        ..args("work")
    };
    let node_alone = RunResumeArgs {
        retry_now: false,
        ..args("work")
    };
    assert_eq!(refused(with_from), "retry_now_with_from_node");
    assert_eq!(refused(node_alone), "node_without_retry_now");
    assert_eq!(refused(args("nope")), "run_not_created_locally");
    assert_eq!(refused(args("work")), "run_not_created_locally");
    assert_eq!(last(&dir)["type"], "retry_deferred");

    apb_core::run_origin::ensure_key().unwrap();
    apb_core::run_origin::stamp(&dir, "r-defer").unwrap();
    fs::write(
        dir.join("playbook.yaml"),
        "schema: 2\nid: p\nname: P\nversion: 1.0.0\nnodes:\n  - { id: start, type: start }\n  - { id: done, type: finish, outcome: success }\nedges:\n  - { from: start, to: done }\n",
    )
    .unwrap();
    let acknowledged = |node: &str| RunResumeArgs {
        acknowledge_untrusted: Some(true),
        ..args(node)
    };
    assert_eq!(refused(acknowledged("nope")), "no_deferred_retry");
    // The expedite is the whole action: a resume argument it cannot apply
    // is named, never dropped in silence.
    let out: serde_json::Value = serde_json::from_str(&result_text(&server.run_resume_for(
        RunResumeArgs {
            allow_environment_drift: true,
            ..acknowledged("work")
        },
        None,
    )))
    .unwrap();
    assert_eq!(out["retry_now"], json!(["work"]), "{out}");
    assert_eq!(out["live"], true);
    assert_eq!(
        out["not_applied"],
        json!(["allow_environment_drift"]),
        "{out}"
    );
    // A host over MCP is recorded as the host, not as the operator.
    assert_eq!(
        last(&dir),
        json!({"type": "retry_expedited", "node": "work", "by": "host"})
    );
    let out = crate::tools::supervisor::node_retry(proj.path(), "r-defer", "side", None).unwrap();
    assert_eq!(out["retry_now"], json!(["side"]), "{out}");
    assert_eq!(
        last(&dir),
        json!({"type": "retry_expedited", "node": "side", "by": "supervisor"})
    );
}

// --- unattended mode: the MCP start surface ---

/// A `playbook_run` of the seeded no-agent playbook, acknowledged.
fn unattended_args(
    id: &str,
    unattended: Option<bool>,
    supervise: Option<&str>,
    execution: Option<&str>,
    background: Option<bool>,
) -> PlaybookRunArgs {
    PlaybookRunArgs {
        deadline: None,
        start_key: None,
        start_key_reuse: None,
        id: id.to_string(),
        version: None,
        params: BTreeMap::new(),
        instruction: None,
        supervise: supervise.map(str::to_string),
        background,
        acknowledge_untrusted: Some(true),
        confirm_irreversible: None,
        scope: None,
        continued_from: None,
        worktree: None,
        execution: execution.map(str::to_string),
        budget: None,
        remember: None,
        notify: None,
        launch_version: None,
        launch_choice: None,
        unattended,
        confirm_launch: None,
        external_data: None,
    }
}

/// `playbook_run { unattended: true }` with `supervise: "self"` or
/// `execution: "host"` is refused before any run file: the policy
/// `unattended_unsupported` with a `fix_requirement` start action and a
/// manual remedy, no supervisor token, and no run directory.
#[tokio::test]
async fn an_unattended_start_that_needs_a_watcher_is_refused_before_any_run_file() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().expect("tempdir");
    seed_noagent(dir.path());
    let server = WfMcp::new(dir.path().to_path_buf());
    for (supervise, execution, conflict) in [
        (Some("self"), None, "autonomous_mode"),
        (None, Some("host"), "cli_execution"),
    ] {
        let result = server
            .playbook_run(Parameters(unattended_args(
                "noagent_sv",
                Some(true),
                supervise,
                execution,
                None,
            )))
            .await;
        let text = result_text(&result);
        let v: serde_json::Value = serde_json::from_str(&text).expect("json body");
        assert_eq!(
            v["policy_refusal"]["policy"], "unattended_unsupported",
            "{text}"
        );
        assert_eq!(v["policy_refusal"]["requirement"], conflict, "{text}");
        assert!(v.get("supervisor_token").is_none(), "{text}");
        let actions = v["start_actions"].as_array().expect("start actions");
        assert_eq!(actions.len(), 1, "{text}");
        assert_eq!(actions[0]["code"], "fix_requirement");
        assert_eq!(actions[0]["remedy"]["remedy"], "manual");
        let runs = dir.path().join(".apb/runs");
        assert!(
            fs::read_dir(&runs).map_or(true, |mut d| d.next().is_none()),
            "a refused start wrote a run"
        );
    }
}

/// An unattended MCP start records the mode in the manifest and gets no
/// host fallback even as a background start, which an attended background
/// start does get; `run_status` says `unattended: true` only for it.
#[tokio::test]
async fn an_unattended_start_records_the_mode_and_gets_no_host_fallback() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().expect("tempdir");
    seed_noagent(dir.path());
    let server = WfMcp::new(dir.path().to_path_buf());
    let mut seen = Vec::new();
    for unattended in [Some(true), None] {
        let result = server
            .playbook_run(Parameters(unattended_args(
                "noagent_sv",
                unattended,
                None,
                None,
                Some(true),
            )))
            .await;
        let text = result_text(&result);
        assert_eq!(result.is_error, Some(false), "{text}");
        let v: serde_json::Value = serde_json::from_str(&text).expect("json body");
        let run_id = v["run_id"].as_str().expect("run_id").to_string();
        let run_dir = dir.path().join(".apb/runs").join(&run_id);
        let manifest = apb_engine::manifest::read(&run_dir)
            .expect("manifest reads")
            .unwrap_or_default();
        let status = tools::run_status(dir.path(), &run_id).expect("run_status");
        seen.push((
            manifest.unattended,
            manifest.falls_back_to_host(),
            status.get("unattended").cloned(),
        ));
    }
    assert_eq!(
        seen,
        [
            (true, false, Some(serde_json::json!(true))),
            (false, true, None)
        ]
    );
}

/// `playbook_run` with a value that does not match its param's pattern is
/// refused with `param_pattern_mismatch` before anything starts, naming
/// the param and the pattern and never the value.
#[tokio::test]
async fn playbook_run_refuses_a_param_that_does_not_match_its_pattern() {
    let dir = tempfile::tempdir().unwrap();
    seed_noagent(dir.path());
    let vdir = dir.path().join(".apb/playbooks/noagent_sv/1.0.0");
    fs::write(
        vdir.join("playbook.yaml"),
        NOAGENT.replace(
            "version: 1.0.0\n",
            "version: 1.0.0\nparams:\n  - { name: who, type: text, pattern: '[a-z]+' }\n",
        ),
    )
    .unwrap();
    let server = WfMcp::new(dir.path().to_path_buf());
    let mut params_map = BTreeMap::new();
    params_map.insert("who".to_string(), "a b".to_string());
    let result = server
        .playbook_run(Parameters(PlaybookRunArgs {
            deadline: None,
            start_key: None,
            start_key_reuse: None,
            id: "noagent_sv".to_string(),
            version: None,
            params: params_map,
            instruction: None,
            supervise: None,
            background: None,
            acknowledge_untrusted: Some(true),
            confirm_irreversible: None,
            scope: None,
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
    let answer = result_text(&result);
    assert!(
        answer.contains(apb_engine::gate::PARAM_PATTERN_MISMATCH),
        "{answer}"
    );
    assert!(answer.contains("[a-z]+"), "{answer}");
    assert!(!answer.contains("a b"), "{answer}");
    assert!(
        runs_in(dir.path()).is_empty(),
        "a refused start wrote a run"
    );
}

/// Through the real MCP dispatch: an empty skills list while skills exist
/// is refused as a non-error payload with `policy` and no write answer
/// (`profile_digest`, `trusted`), and `no_skills_reason` reaches the
/// write, which then goes through.
#[tokio::test]
async fn profile_write_refuses_an_unchosen_skill_list_through_the_router() {
    use tokio::io::AsyncBufReadExt;
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let named = |prefix: &str| tempfile::Builder::new().prefix(prefix).tempdir().unwrap();
    let (project, home, cfg) = (
        named("apb-router-skills-project-"),
        named("apb-router-skills-home-"),
        named("apb-router-skills-cfg-"),
    );
    let previous = (std::env::var_os("HOME"), std::env::var_os("APB_CONFIG_DIR"));
    unsafe {
        std::env::set_var("HOME", home.path());
        std::env::set_var("APB_CONFIG_DIR", cfg.path());
    }
    apb_core::registry::init_project(project.path()).unwrap();
    let skill = project.path().join(".agents/skills/code-review");
    fs::create_dir_all(&skill).unwrap();
    fs::write(
        skill.join("SKILL.md"),
        "---\ndescription: Review a diff\n---\n",
    )
    .unwrap();

    let (server_io, client_io) = tokio::io::duplex(1 << 16);
    let service = WfMcp::new(project.path().to_path_buf());
    let served = tokio::spawn(async move {
        let running = service.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });
    let (client_r, mut client_w) = tokio::io::split(client_io);
    let mut lines = tokio::io::BufReader::new(client_r).lines();
    let exchange = super::read_only_tests::exchange;
    let init = serde_json::json!({
        "jsonrpc": "2.0", "id": 0, "method": "initialize",
        "params": { "protocolVersion": "2024-11-05", "capabilities": {},
                    "clientInfo": { "name": "t", "version": "0" } }
    });
    assert!(exchange(&mut client_w, &mut lines, init).await.is_some());
    let initialized =
        serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
    exchange(&mut client_w, &mut lines, initialized).await;

    let mut payloads = Vec::new();
    for (id, reason) in [(1, None), (2, Some("The role only reads the task."))] {
        let mut arguments = serde_json::json!({
            "name": "reader", "agent": "claude", "model": "haiku", "soul_md": "You read."
        });
        if let Some(reason) = reason {
            arguments["no_skills_reason"] = serde_json::json!(reason);
        }
        let call = serde_json::json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": "profile_write", "arguments": arguments }
        });
        let answer = exchange(&mut client_w, &mut lines, call).await.unwrap();
        assert_eq!(
            answer["result"]["isError"],
            serde_json::json!(false),
            "{answer}"
        );
        let text = answer["result"]["content"][0]["text"].as_str().unwrap();
        payloads.push(serde_json::from_str::<serde_json::Value>(text).unwrap());
    }
    served.abort();
    unsafe {
        match previous.0 {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        match previous.1 {
            Some(v) => std::env::set_var("APB_CONFIG_DIR", v),
            None => std::env::remove_var("APB_CONFIG_DIR"),
        }
    }

    let refused = &payloads[0];
    assert_eq!(refused["policy"], "profile_skills_unchosen", "{refused}");
    assert!(refused.get("profile_digest").is_none(), "{refused}");
    assert!(refused.get("trusted").is_none(), "{refused}");
    assert_eq!(
        refused["skill_candidates"]["skills"][0]["name"],
        "code-review"
    );
    let written = &payloads[1];
    assert!(written.get("policy").is_none(), "{written}");
    assert!(written["profile_digest"].as_str().is_some(), "{written}");
    assert!(
        project
            .path()
            .join(".apb/profiles/reader/profile.yaml")
            .is_file()
    );
}
