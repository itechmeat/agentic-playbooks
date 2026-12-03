//! The scope of a playbook id on the playbook tools (playbook-scope D1 to
//! D3): an id without a scope is the project copy; `scope: global` reads,
//! lists, validates and updates the global store; an unknown scope is
//! refused alike on every tool; an update can change scripts, which then
//! wait for a digest approval, a person's unless the machine lets agents
//! approve scripts.

use super::*;

/// A playbook without an agent whose prompt names `who`, at `version`.
fn dup_yaml(who: &str, version: &str) -> String {
    format!(
        "schema: 2\nid: dup\nname: Dup\nversion: {version}\nnodes:\n  - {{ id: start, type: start }}\n  - {{ id: note, type: prompt, prompt: \"{who}\" }}\n  - {{ id: done, type: finish, outcome: success }}\nedges:\n  - {{ from: start, to: note }}\n  - {{ from: note, to: done }}\n"
    )
}

/// A script gate: `check` runs `scripts/check.sh`.
fn gate_yaml(name: &str) -> String {
    format!(
        "schema: 2\nid: gate\nname: {name}\nversion: 1.0.0\nnodes:\n  - {{ id: start, type: start }}\n  - {{ id: check, type: script, script: scripts/check.sh, runner: sh }}\n  - {{ id: done, type: finish, outcome: success }}\nedges:\n  - {{ from: start, to: check }}\n  - {{ from: check, to: done }}\n"
    )
}

/// Writes `version` of `id` under the store `parent` with `yaml` and the
/// `scripts` (path, bytes), as `current`.
fn put(parent: &Path, id: &str, version: &str, yaml: &str, scripts: &[(&str, &[u8])]) {
    let vdir = parent.join("playbooks").join(id).join(version);
    fs::create_dir_all(vdir.join("scripts")).unwrap();
    fs::write(vdir.join("playbook.yaml"), yaml).unwrap();
    for (path, bytes) in scripts {
        fs::write(vdir.join("scripts").join(path), bytes).unwrap();
    }
    fs::write(parent.join("playbooks").join(id).join("current"), version).unwrap();
}

/// Approves the trust digest of `id` (its current version) in `parent`.
fn approve(parent: &Path, id: &str) {
    let digest = apb_core::registry::Registry::open_dir(parent)
        .unwrap()
        .load(id, None)
        .unwrap()
        .trust_digest()
        .unwrap();
    apb_core::trust::TrustStore::load()
        .approve(&digest, id, apb_core::trust::OriginKind::LocallyApproved)
        .unwrap();
}

fn global() -> std::path::PathBuf {
    apb_core::store::global_playbooks_parent().unwrap()
}

/// A project (initialised) and the global store of the guard's config dir.
fn project() -> tempfile::TempDir {
    let proj = tempfile::tempdir().unwrap();
    apb_core::registry::init_project(proj.path()).unwrap();
    fs::create_dir_all(global().join("playbooks")).unwrap();
    proj
}

/// The project holds `dup` 1.0.0 and the global store `dup` 1.1.0, each
/// approved and naming its scope in its prompt.
fn dup_in_both() -> tempfile::TempDir {
    let proj = project();
    let local = proj.path().join(".apb");
    put(
        &local,
        "dup",
        "1.0.0",
        &dup_yaml("the project copy", "1.0.0"),
        &[],
    );
    approve(&local, "dup");
    put(
        &global(),
        "dup",
        "1.1.0",
        &dup_yaml("the global copy", "1.1.0"),
        &[],
    );
    approve(&global(), "dup");
    proj
}

fn versions(parent: &Path, id: &str) -> Vec<String> {
    apb_core::registry::list_versions(&parent.join("playbooks").join(id)).unwrap_or_default()
}

fn current(parent: &Path, id: &str) -> String {
    fs::read_to_string(parent.join("playbooks").join(id).join("current"))
        .unwrap()
        .trim()
        .to_string()
}

fn answer(res: &CallToolResult) -> serde_json::Value {
    assert_ne!(res.is_error, Some(true), "{}", result_text(res));
    serde_json::from_str(&result_text(res)).unwrap()
}

fn get(id: &str, scope: Option<&str>, detail: Option<&str>) -> PlaybookGetArgs {
    PlaybookGetArgs {
        id: id.into(),
        version: None,
        workspace: None,
        detail: detail.map(str::to_string),
        estimate: None,
        scope: scope.map(str::to_string),
    }
}

fn update(id: &str, yaml: &str, scope: Option<&str>) -> PlaybookUpdateArgs {
    PlaybookUpdateArgs {
        id: id.into(),
        yaml: yaml.into(),
        scope: scope.map(str::to_string),
        scripts: None,
        remove_scripts: None,
    }
}

fn script(path: &str, content: &str) -> ScriptArg {
    ScriptArg {
        path: path.into(),
        content: content.into(),
        executable: None,
    }
}

fn run(id: &str, scope: Option<&str>, acknowledge: bool) -> PlaybookRunArgs {
    PlaybookRunArgs {
        deadline: None,
        start_key: None,
        start_key_reuse: None,
        id: id.into(),
        version: None,
        params: BTreeMap::new(),
        instruction: None,
        supervise: None,
        background: None,
        acknowledge_untrusted: acknowledge.then_some(true),
        confirm_irreversible: None,
        scope: scope.map(str::to_string),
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

#[tokio::test]
async fn playbook_get_without_a_scope_reads_the_project_copy() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let proj = dup_in_both();
    let server = WfMcp::new(proj.path().to_path_buf());
    let v = answer(
        &server
            .playbook_get(Parameters(get("dup", None, Some("full"))))
            .await,
    );
    assert_eq!(v["version"], "1.0.0");
    assert_eq!(v["scope"], "project");
    assert!(v["yaml"].as_str().unwrap().contains("the project copy"));
}

#[tokio::test]
async fn playbook_get_with_scope_global_reads_the_global_copy() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let proj = dup_in_both();
    let server = WfMcp::new(proj.path().to_path_buf());
    let v = answer(
        &server
            .playbook_get(Parameters(get("dup", Some("global"), Some("full"))))
            .await,
    );
    assert_eq!(v["version"], "1.1.0");
    assert_eq!(v["scope"], "global");
    assert!(v["yaml"].as_str().unwrap().contains("the global copy"));
    assert!(v.get("candidate").is_none(), "{v}");
}

#[tokio::test]
async fn playbook_get_with_scope_global_and_estimate_reads_the_global_playbook() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let proj = dup_in_both();
    let server = WfMcp::new(proj.path().to_path_buf());
    let mut args = get("dup", Some("global"), None);
    args.estimate = Some(true);
    let v = answer(&server.playbook_get(Parameters(args)).await);
    assert_eq!(v["estimate"]["playbook"], "dup", "{v}");
    assert_eq!(v["estimate"]["version"], "1.1.0", "{v}");
}

#[tokio::test]
async fn playbook_get_full_carries_the_scripts() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let proj = project();
    put(
        &proj.path().join(".apb"),
        "gate",
        "1.0.0",
        &gate_yaml("Gate"),
        &[("check.sh", b"exit 0\n"), ("blob.bin", &[0xff, 0xfe, 0x00])],
    );
    let server = WfMcp::new(proj.path().to_path_buf());
    let v = answer(
        &server
            .playbook_get(Parameters(get("gate", None, Some("full"))))
            .await,
    );
    let scripts = v["scripts"].as_array().expect("scripts");
    let of = |path: &str| {
        scripts
            .iter()
            .find(|s| s["path"] == path)
            .unwrap_or_else(|| panic!("no {path} in {v}"))
            .clone()
    };
    let check = of("check.sh");
    assert_eq!(check["content"], "exit 0\n");
    assert_eq!(check["bytes"], 7);
    assert_eq!(check["executable"], false);
    assert!(check["sha256"].as_str().unwrap().starts_with("sha256:"));
    let blob = of("blob.bin");
    assert!(blob.get("content").is_none(), "{blob}");
    assert_eq!(blob["content_omitted"], "binary");
    assert_eq!(blob["bytes"], 3);
    let summary = answer(
        &server
            .playbook_get(Parameters(get("gate", None, None)))
            .await,
    );
    assert!(summary.get("scripts").is_none(), "{summary}");
}

#[tokio::test]
async fn playbook_list_entries_carry_their_scope() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let proj = dup_in_both();
    let server = WfMcp::new(proj.path().to_path_buf());
    let v = answer(
        &server
            .playbook_list(Parameters(PlaybookListArgs::default()))
            .await,
    );
    let list = v.as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["id"], "dup");
    assert_eq!(list[0]["current"], "1.0.0");
    assert_eq!(list[0]["scope"], "project");
}

#[tokio::test]
async fn playbook_list_with_scope_global_lists_the_global_store() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let proj = project();
    put(
        &global(),
        "dup",
        "1.1.0",
        &dup_yaml("the global copy", "1.1.0"),
        &[],
    );
    let server = WfMcp::new(proj.path().to_path_buf());
    let v = answer(
        &server
            .playbook_list(Parameters(PlaybookListArgs {
                workspace: None,
                scope: Some("global".into()),
            }))
            .await,
    );
    let list = v.as_array().unwrap();
    assert_eq!(list.len(), 1, "{v}");
    assert_eq!(list[0]["id"], "dup");
    assert_eq!(list[0]["scope"], "global");
}

#[tokio::test]
async fn playbook_validate_with_scope_global_validates_with_the_global_origin() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let proj = project();
    let bound = dup_yaml("bound", "1.0.0").replace(
        "  - { id: done, type: finish, outcome: success }",
        "  - { id: work, type: agent_task, prompt: \"do\", profile: { name: x, scope: project } }\n  - { id: done, type: finish, outcome: success }",
    );
    // The project holds profile `x`, so the project validation finds it.
    fs::create_dir_all(proj.path().join(".apb/profiles/x")).unwrap();
    put(&proj.path().join(".apb"), "dup", "1.0.0", &bound, &[]);
    put(&global(), "dup", "1.0.0", &bound, &[]);
    let server = WfMcp::new(proj.path().to_path_buf());
    let validate = |scope: Option<&str>| PlaybookValidateArgs {
        id: "dup".into(),
        workspace: None,
        scope: scope.map(str::to_string),
    };
    let codes = |v: &serde_json::Value| -> Vec<String> {
        v["issues"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["code"].as_str().unwrap_or_default().to_string())
            .collect()
    };
    let global_v = answer(
        &server
            .playbook_validate(Parameters(validate(Some("global"))))
            .await,
    );
    assert_eq!(global_v["scope"], "global");
    assert!(codes(&global_v).contains(&"V14".to_string()), "{global_v}");
    let project_v = answer(&server.playbook_validate(Parameters(validate(None))).await);
    assert_eq!(project_v["scope"], "project");
    assert!(
        !codes(&project_v).contains(&"V14".to_string()),
        "{project_v}"
    );
}

#[tokio::test]
async fn an_unknown_scope_answers_unknown_scope_on_every_tool() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let proj = dup_in_both();
    let server = WfMcp::new(proj.path().to_path_buf());
    let team = Some("team");
    let answers = [
        server
            .playbook_get(Parameters(get("dup", team, None)))
            .await,
        server
            .playbook_list(Parameters(PlaybookListArgs {
                workspace: None,
                scope: Some("team".into()),
            }))
            .await,
        server
            .playbook_validate(Parameters(PlaybookValidateArgs {
                id: "dup".into(),
                workspace: None,
                scope: Some("team".into()),
            }))
            .await,
        server
            .playbook_update(Parameters(update(
                "dup",
                &dup_yaml("changed", "1.0.0"),
                team,
            )))
            .await,
        server
            .playbook_run(Parameters(run("dup", team, true)))
            .await,
        server
            .playbook_approve(Parameters(PlaybookApproveArgs {
                id: "dup".into(),
                version: None,
                scope: Some("team".into()),
                digest: None,
            }))
            .await,
    ];
    for res in &answers {
        let v = answer(res);
        assert_eq!(v["error"], "unknown_scope", "{v}");
        assert!(
            v["detail"]
                .as_str()
                .unwrap()
                .contains("scope must be \"project\" or \"global\", got `team`"),
            "{v}"
        );
    }
    assert_eq!(versions(&proj.path().join(".apb"), "dup"), ["1.0.0"]);
    assert_eq!(versions(&global(), "dup"), ["1.1.0"]);
}

#[tokio::test]
async fn playbook_update_with_scope_global_writes_the_global_store() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let proj = dup_in_both();
    let local = proj.path().join(".apb");
    let server = WfMcp::new(proj.path().to_path_buf());
    let got = answer(
        &server
            .playbook_get(Parameters(get("dup", Some("global"), Some("full"))))
            .await,
    );
    assert_eq!(got["version"], "1.1.0");
    let yaml = got["yaml"]
        .as_str()
        .unwrap()
        .replace("the global copy", "the global copy, repaired");
    let v = answer(
        &server
            .playbook_update(Parameters(update("dup", &yaml, Some("global"))))
            .await,
    );
    // The mapping of the scope to the global store; what a global save
    // does there is core's (versioning_test).
    assert_eq!(v["version"], "1.2.0", "{v}");
    assert_eq!(v["scope"], "global");
    assert!(v.get("approval").is_none(), "{v}");
    assert_eq!(current(&global(), "dup"), "1.2.0");
    assert_eq!(versions(&local, "dup"), ["1.0.0"]);
}

#[tokio::test]
async fn playbook_update_refuses_a_reserved_id() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let proj = project();
    let shipped = dup_yaml("shipped", "1.0.0").replace("id: dup", "id: apb-x");
    put(&global(), "apb-x", "1.0.0", &shipped, &[]);
    let server = WfMcp::new(proj.path().to_path_buf());
    let res = server
        .playbook_update(Parameters(update(
            "apb-x",
            &shipped.replace("shipped", "changed"),
            Some("global"),
        )))
        .await;
    assert_eq!(res.is_error, Some(true));
    assert!(
        result_text(&res).contains("reserved_id"),
        "{}",
        result_text(&res)
    );
    assert_eq!(versions(&global(), "apb-x"), ["1.0.0"]);
}

#[tokio::test]
async fn playbook_update_of_an_id_the_scope_does_not_hold_is_not_found() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let proj = project();
    let yaml = dup_yaml("here", "1.0.0").replace("id: dup", "id: only-here");
    put(&proj.path().join(".apb"), "only-here", "1.0.0", &yaml, &[]);
    let server = WfMcp::new(proj.path().to_path_buf());
    let res = server
        .playbook_update(Parameters(update("only-here", &yaml, Some("global"))))
        .await;
    assert_eq!(res.is_error, Some(true));
    assert!(
        result_text(&res).contains("not found"),
        "{}",
        result_text(&res)
    );
    assert!(!global().join("playbooks/only-here").exists());
}

/// An id only the global store holds is not found without a scope on
/// every tool that reads or writes one playbook: no fallback to the global
/// store.
#[tokio::test]
async fn an_id_only_the_global_store_holds_is_not_found_without_a_scope() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let proj = project();
    let yaml = dup_yaml("global only", "1.0.0").replace("id: dup", "id: only-global");
    put(&global(), "only-global", "1.0.0", &yaml, &[]);
    let server = WfMcp::new(proj.path().to_path_buf());
    let answers = [
        server
            .playbook_get(Parameters(get("only-global", None, None)))
            .await,
        server
            .playbook_validate(Parameters(PlaybookValidateArgs {
                id: "only-global".into(),
                workspace: None,
                scope: None,
            }))
            .await,
        server
            .playbook_update(Parameters(update("only-global", &yaml, None)))
            .await,
    ];
    for res in &answers {
        let text = result_text(res);
        let not_found = res.is_error == Some(true) || text.contains("not_found");
        assert!(not_found && text.contains("not found"), "{text}");
    }
    assert_eq!(versions(&global(), "only-global"), ["1.0.0"]);
    assert!(!proj.path().join(".apb/playbooks/only-global").exists());
}

/// A project gate 1.0.0 whose `check.sh` fails and whose `blob.bin` is
/// binary, approved.
fn gate_project() -> tempfile::TempDir {
    let proj = project();
    let local = proj.path().join(".apb");
    put(
        &local,
        "gate",
        "1.0.0",
        &gate_yaml("Gate"),
        &[("check.sh", b"exit 1\n"), ("blob.bin", &[0xff, 0xfe, 0x00])],
    );
    approve(&local, "gate");
    proj
}

fn gate_update(scripts: Option<Vec<ScriptArg>>, remove: Option<Vec<&str>>) -> PlaybookUpdateArgs {
    PlaybookUpdateArgs {
        scripts,
        remove_scripts: remove.map(|r| r.into_iter().map(str::to_string).collect()),
        ..update("gate", &gate_yaml("Gate"), None)
    }
}

fn trust_digest(parent: &Path, id: &str, version: &str) -> String {
    apb_core::registry::Registry::open_dir(parent)
        .unwrap()
        .load(id, Some(version))
        .unwrap()
        .trust_digest()
        .unwrap()
}

#[tokio::test]
async fn playbook_update_with_scripts_answers_the_digest_and_the_scripts() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let proj = gate_project();
    let local = proj.path().join(".apb");
    let server = WfMcp::new(proj.path().to_path_buf());
    let v = answer(
        &server
            .playbook_update(Parameters(gate_update(
                Some(vec![script("check.sh", "exit 0\n")]),
                None,
            )))
            .await,
    );
    assert_eq!(v["version"], "1.1.0", "{v}");
    assert_eq!(v["scope"], "project");
    assert_eq!(v["approval"], "digest_required");
    assert_eq!(v["digest"], trust_digest(&local, "gate", "1.1.0"));
    // By default the instruction names the person's command, not the
    // agent's tool (the setting's tests are below).
    assert_eq!(
        v["command"],
        format!(
            "apb trust approve gate --version 1.1.0 --digest {}",
            v["digest"].as_str().unwrap()
        )
        .as_str()
    );
    assert!(
        !v["instruction"]
            .as_str()
            .unwrap()
            .contains("playbook_approve"),
        "{v}"
    );
    let scripts = v["scripts"].as_array().unwrap();
    let check = scripts.iter().find(|s| s["path"] == "check.sh").unwrap();
    assert_eq!(check["bytes"], 7);
    assert_eq!(check["executable"], false);
    assert!(check["sha256"].as_str().unwrap().starts_with("sha256:"));
}

#[tokio::test]
async fn playbook_update_with_one_script_keeps_the_others() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let proj = gate_project();
    let local = proj.path().join(".apb");
    let server = WfMcp::new(proj.path().to_path_buf());
    answer(
        &server
            .playbook_update(Parameters(gate_update(
                Some(vec![script("check.sh", "exit 0\n")]),
                None,
            )))
            .await,
    );
    let vdir = local.join("playbooks/gate/1.1.0/scripts");
    assert_eq!(fs::read(vdir.join("blob.bin")).unwrap(), [0xff, 0xfe, 0x00]);
    assert_eq!(
        fs::read_to_string(vdir.join("check.sh")).unwrap(),
        "exit 0\n"
    );
}

/// Removing every script takes the save without scripts (core proves what
/// that save writes and approves): no approval to name, no script left.
#[tokio::test]
async fn playbook_update_removing_every_script_writes_none() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let proj = gate_project();
    let local = proj.path().join(".apb");
    let server = WfMcp::new(proj.path().to_path_buf());
    let v = answer(
        &server
            .playbook_update(Parameters(gate_update(
                None,
                Some(vec!["check.sh", "blob.bin"]),
            )))
            .await,
    );
    assert_eq!(v["version"], "1.1.0", "{v}");
    assert!(v.get("approval").is_none(), "{v}");
    let scripts = local.join("playbooks/gate/1.1.0/scripts");
    assert!(!scripts.exists() || fs::read_dir(&scripts).unwrap().next().is_none());
}

/// A `remove_scripts` entry the base does not hold (a missing name, a path
/// out of `scripts/`, an absolute path) and a path both written and removed
/// are refused, and nothing is written.
#[tokio::test]
async fn playbook_update_refuses_removing_a_script_the_base_lacks() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let proj = gate_project();
    let local = proj.path().join(".apb");
    let server = WfMcp::new(proj.path().to_path_buf());
    for path in ["ghost.sh", "../check.sh", "/etc/passwd", "scripts/check.sh"] {
        let lacking = server
            .playbook_update(Parameters(gate_update(None, Some(vec![path]))))
            .await;
        assert_eq!(lacking.is_error, Some(true), "{path}");
        assert!(
            result_text(&lacking).contains("which the base version does not hold"),
            "{path}: {}",
            result_text(&lacking)
        );
    }
    let both = server
        .playbook_update(Parameters(gate_update(
            Some(vec![script("check.sh", "exit 0\n")]),
            Some(vec!["check.sh"]),
        )))
        .await;
    assert_eq!(both.is_error, Some(true));
    assert!(
        result_text(&both).contains("both written and removed"),
        "{}",
        result_text(&both)
    );
    assert_eq!(versions(&local, "gate"), ["1.0.0"]);
}

#[tokio::test]
async fn playbook_update_with_the_base_scripts_resent_is_a_save() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let proj = gate_project();
    let server = WfMcp::new(proj.path().to_path_buf());
    let v = answer(
        &server
            .playbook_update(Parameters(PlaybookUpdateArgs {
                yaml: gate_yaml("Renamed"),
                ..gate_update(Some(vec![script("check.sh", "exit 1\n")]), None)
            }))
            .await,
    );
    // Resent unchanged, the scripts take the save that carries them: no
    // approval to name.
    assert_eq!(v["version"], "1.1.0", "{v}");
    assert!(v.get("approval").is_none(), "{v}");
}

#[tokio::test]
async fn an_unchanged_update_of_a_waiting_version_names_its_approval() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let proj = gate_project();
    let server = WfMcp::new(proj.path().to_path_buf());
    let args = || gate_update(Some(vec![script("check.sh", "exit 0\n")]), None);
    let first = answer(&server.playbook_update(Parameters(args())).await);
    assert_eq!(first["approval"], "digest_required", "{first}");
    let again = answer(&server.playbook_update(Parameters(args())).await);
    assert_eq!(again["unchanged"], true, "{again}");
    assert_eq!(again["version"], first["version"]);
    assert_eq!(again["approval"], "digest_required");
    assert_eq!(again["digest"], first["digest"]);
}

/// Writes this machine's `policy.yaml` (in the guard's config dir).
fn machine_policy(text: &str) {
    fs::write(apb_core::policy_file::machine_path().unwrap(), text).unwrap();
}

/// The setting that lets an agent approve scripts.
const AGENTS_APPROVE: &str = "trust:\n  agent_script_approval: allow\n";

/// The environment variable `name` set to `value` (removed for `None`)
/// until drop, under the caller's `CROSS_ENV_LOCK`.
struct EnvSet {
    name: &'static str,
    prior: Option<std::ffi::OsString>,
}

impl EnvSet {
    fn new(name: &'static str, value: Option<&std::ffi::OsStr>) -> Self {
        let prior = std::env::var_os(name);
        // SAFETY: under CROSS_ENV_LOCK, like every env mutation here.
        unsafe {
            match value {
                Some(v) => std::env::set_var(name, v),
                None => std::env::remove_var(name),
            }
        }
        EnvSet { name, prior }
    }
}

impl Drop for EnvSet {
    fn drop(&mut self) {
        // SAFETY: under CROSS_ENV_LOCK.
        unsafe {
            match &self.prior {
                Some(v) => std::env::set_var(self.name, v),
                None => std::env::remove_var(self.name),
            }
        }
    }
}

/// Makes the guard's config dir the default one (a test build's
/// `APB_TEST_DEFAULT_CONFIG_DIR`), so it is not a redirected config dir and
/// its `policy.yaml` decides alone.
fn config_dir_is_default() -> EnvSet {
    let here = apb_core::config::config_dir().unwrap();
    EnvSet::new("APB_TEST_DEFAULT_CONFIG_DIR", Some(here.as_os_str()))
}

/// A global `gate` whose approved 1.0.0 runs `scripts/check.sh`, updated
/// through MCP from the project `proj` with a changed script: the server
/// and the update's answer.
async fn global_script_update(proj: &Path) -> (WfMcp, serde_json::Value) {
    put(
        &global(),
        "gate",
        "1.0.0",
        &gate_yaml("Gate"),
        &[("check.sh", b"exit 1\n")],
    );
    approve(&global(), "gate");
    let server = WfMcp::new(proj.to_path_buf());
    let updated = answer(
        &server
            .playbook_update(Parameters(PlaybookUpdateArgs {
                scope: Some("global".into()),
                ..gate_update(Some(vec![script("check.sh", "exit 0\n")]), None)
            }))
            .await,
    );
    assert_eq!(updated["approval"], "digest_required", "{updated}");
    (server, updated)
}

/// An agent's `playbook_approve` of global `gate` 1.1.0 at `digest`.
async fn agent_approves(server: &WfMcp, digest: &str) -> serde_json::Value {
    answer(
        &server
            .playbook_approve(Parameters(PlaybookApproveArgs {
                id: "gate".into(),
                version: Some("1.1.0".into()),
                scope: Some("global".into()),
                digest: Some(digest.into()),
            }))
            .await,
    )
}

/// Whether a start of global `gate`, acknowledged, is refused for its
/// scripts.
async fn start_refused_for_scripts(server: &WfMcp) -> bool {
    let refused = answer(
        &server
            .playbook_run(Parameters(run("gate", Some("global"), true)))
            .await,
    );
    refused["policy_refusal"]["policy"] == "imported_scripts_require_approval"
}

/// By default only a person approves scripts an update wrote: the update
/// names the person's command instead of `playbook_approve`, an agent's
/// approval naming the digest is refused with that command and records
/// nothing, and the run gate keeps refusing the version, acknowledged or
/// not.
#[tokio::test]
async fn an_agents_approval_of_updated_scripts_is_refused_by_default() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let proj = project();
    let (server, updated) = global_script_update(proj.path()).await;
    let digest = updated["digest"].as_str().unwrap().to_string();
    let command =
        format!("apb trust approve gate --scope global --version 1.1.0 --digest {digest}");
    assert_eq!(updated["command"], command.as_str(), "{updated}");
    let instruction = updated["instruction"].as_str().unwrap();
    assert!(instruction.contains(&command), "{instruction}");
    assert!(!instruction.contains("playbook_approve"), "{instruction}");
    assert!(start_refused_for_scripts(&server).await);

    let refused = agent_approves(&server, &digest).await;
    assert_eq!(
        refused["error"], "script_approval_needs_a_person",
        "{refused}"
    );
    assert_eq!(refused["command"], command.as_str());
    assert_eq!(refused["digest"], digest.as_str());
    assert_eq!(refused["scripts"][0]["path"], "check.sh");
    assert!(!apb_core::trust::TrustStore::load().is_approved(&digest));
    assert!(start_refused_for_scripts(&server).await);
}

/// With the machine's `trust.agent_script_approval: allow`, the update tells
/// the agent it may approve, and its approval of the digest is recorded as
/// the agent's; the version then starts.
#[tokio::test]
async fn an_agent_approves_updated_scripts_where_the_machine_allows_it() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let _default = config_dir_is_default();
    machine_policy(AGENTS_APPROVE);
    let proj = project();
    let (server, updated) = global_script_update(proj.path()).await;
    let digest = updated["digest"].as_str().unwrap().to_string();
    assert!(
        updated["instruction"]
            .as_str()
            .unwrap()
            .contains("playbook_approve"),
        "{updated}"
    );
    assert!(start_refused_for_scripts(&server).await);
    let approved = agent_approves(&server, &digest).await;
    assert_eq!(approved["trusted"], true, "{approved}");
    assert_eq!(approved["origin"], "agent_generated");
    assert_eq!(
        apb_core::trust::TrustStore::load().origin(&digest),
        Some(apb_core::trust::OriginKind::AgentGenerated)
    );
    let started = answer(
        &server
            .playbook_run(Parameters(run("gate", Some("global"), false)))
            .await,
    );
    assert!(started["run_id"].is_string(), "{started}");
}

/// A project's `policy.yaml` only narrows the setting: its `allow` does not
/// let an agent approve, and its `deny` takes back the machine's `allow`.
#[tokio::test]
async fn a_projects_policy_cannot_let_an_agent_approve_scripts() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let proj = project();
    let project_policy = proj.path().join(".apb/policy.yaml");
    fs::write(&project_policy, AGENTS_APPROVE).unwrap();
    let (server, updated) = global_script_update(proj.path()).await;
    let digest = updated["digest"].as_str().unwrap().to_string();
    let refused = agent_approves(&server, &digest).await;
    assert_eq!(
        refused["error"], "script_approval_needs_a_person",
        "{refused}"
    );

    let _default = config_dir_is_default();
    machine_policy(AGENTS_APPROVE);
    fs::write(&project_policy, "trust:\n  agent_script_approval: deny\n").unwrap();
    let refused = agent_approves(&server, &digest).await;
    assert_eq!(
        refused["error"], "script_approval_needs_a_person",
        "{refused}"
    );
    assert!(!apb_core::trust::TrustStore::load().is_approved(&digest));
}

/// A run step approves nothing, whatever the setting: under the machine's
/// `allow`, an update made from a run step does not tell it to approve,
/// `playbook_approve` from the step is refused as a run step and records
/// nothing, and the same approval outside the run is recorded.
#[tokio::test]
async fn a_run_step_never_approves_scripts_whatever_the_setting() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let _default = config_dir_is_default();
    machine_policy(AGENTS_APPROVE);
    let proj = project();
    let step = EnvSet::new("APB_RUN_ID", Some(std::ffi::OsStr::new("r-step")));
    let (server, updated) = global_script_update(proj.path()).await;
    let digest = updated["digest"].as_str().unwrap().to_string();
    let instruction = updated["instruction"].as_str().unwrap();
    assert!(!instruction.contains("playbook_approve"), "{instruction}");
    assert!(
        instruction.contains("a run step never approves"),
        "{instruction}"
    );

    let refused = server
        .playbook_approve(Parameters(PlaybookApproveArgs {
            id: "gate".into(),
            version: Some("1.1.0".into()),
            scope: Some("global".into()),
            digest: Some(digest.clone()),
        }))
        .await;
    assert_eq!(refused.is_error, Some(true));
    let why = result_text(&refused);
    assert!(why.contains("inside run `r-step`"), "{why}");
    assert!(why.contains("APB_RUN_ID is set"), "{why}");
    assert!(!apb_core::trust::TrustStore::load().is_approved(&digest));

    drop(step);
    assert!(start_refused_for_scripts(&server).await);
    let approved = agent_approves(&server, &digest).await;
    assert_eq!(approved["origin"], "agent_generated", "{approved}");
}

/// Under a config dir redirected away from the default one, the machine's
/// `allow` there lets no agent approve scripts unless the default config
/// dir's `policy.yaml` allows it too: the update keeps naming the person's
/// command and `playbook_approve` is refused `script_approval_needs_a_person`.
#[tokio::test]
async fn a_redirected_config_dir_alone_does_not_let_an_agent_approve_scripts() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let default = tempfile::tempdir().unwrap();
    let _default = EnvSet::new(
        "APB_TEST_DEFAULT_CONFIG_DIR",
        Some(default.path().as_os_str()),
    );
    machine_policy(AGENTS_APPROVE);
    let proj = project();
    let (server, updated) = global_script_update(proj.path()).await;
    let digest = updated["digest"].as_str().unwrap().to_string();
    let instruction = updated["instruction"].as_str().unwrap();
    assert!(!instruction.contains("playbook_approve"), "{instruction}");
    let refused = agent_approves(&server, &digest).await;
    assert_eq!(
        refused["error"], "script_approval_needs_a_person",
        "{refused}"
    );
    assert!(!apb_core::trust::TrustStore::load().is_approved(&digest));

    fs::write(default.path().join("policy.yaml"), "trust: [").unwrap();
    let refused = agent_approves(&server, &digest).await;
    assert_eq!(
        refused["error"], "script_approval_needs_a_person",
        "a default policy.yaml that does not read denies: {refused}"
    );

    fs::write(default.path().join("policy.yaml"), AGENTS_APPROVE).unwrap();
    let approved = agent_approves(&server, &digest).await;
    assert_eq!(approved["origin"], "agent_generated", "{approved}");
}

/// The scripts of a version `apb import` wrote follow the same rule: an
/// agent's approval of a self-made bundle's scripts is refused.
#[tokio::test]
async fn an_imported_versions_scripts_follow_the_same_rule() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let made = project();
    put(
        &made.path().join(".apb"),
        "gate",
        "1.0.0",
        &gate_yaml("Gate"),
        &[("check.sh", b"exit 0\n")],
    );
    let bundle = apb_core::bundle::export_bundle(made.path(), "gate", None).unwrap();
    let proj = project();
    apb_core::bundle::import_bundle(proj.path(), &bundle, true, None).unwrap();
    let digest = trust_digest(&proj.path().join(".apb"), "gate", "1.0.0");
    let server = WfMcp::new(proj.path().to_path_buf());
    let refused = answer(
        &server
            .playbook_approve(Parameters(PlaybookApproveArgs {
                id: "gate".into(),
                version: None,
                scope: None,
                digest: Some(digest.clone()),
            }))
            .await,
    );
    assert_eq!(
        refused["error"], "script_approval_needs_a_person",
        "{refused}"
    );
    assert_eq!(
        refused["command"],
        format!("apb trust approve gate --version 1.0.0 --digest {digest}").as_str()
    );
    assert!(!apb_core::trust::TrustStore::load().is_approved(&digest));
}

/// Two `scripts` entries for one path are refused before anything is
/// written, as is a path `remove_scripts` names twice: which entry wins
/// would otherwise be left to their order.
#[tokio::test]
async fn playbook_update_refuses_a_script_path_named_twice() {
    let _l = CROSS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _cfg = ConfigDirGuard::new();
    let proj = gate_project();
    let local = proj.path().join(".apb");
    let server = WfMcp::new(proj.path().to_path_buf());
    let twice = server
        .playbook_update(Parameters(gate_update(
            Some(vec![
                script("check.sh", "exit 0\n"),
                script("check.sh", "exit 1\n"),
            ]),
            None,
        )))
        .await;
    assert_eq!(twice.is_error, Some(true), "{}", result_text(&twice));
    assert!(
        result_text(&twice).contains("scripts names the script `check.sh` more than once"),
        "{}",
        result_text(&twice)
    );
    let removed_twice = server
        .playbook_update(Parameters(gate_update(
            None,
            Some(vec!["blob.bin", "blob.bin"]),
        )))
        .await;
    assert_eq!(removed_twice.is_error, Some(true));
    assert!(
        result_text(&removed_twice)
            .contains("remove_scripts names the script `blob.bin` more than once"),
        "{}",
        result_text(&removed_twice)
    );
    assert_eq!(versions(&local, "gate"), ["1.0.0"]);
}
