use std::fs;
use std::path::Path;

use apb_core::content::TreeFile;
use apb_core::diagram::{DiagramState, state_of};
use apb_core::launch::floor::SaveChannel;
use apb_core::profile_store::PlaybookOrigin;
use apb_core::registry::{Registry, init_project};
use apb_core::versioning::{
    ImportProvenance, ImportedScripts, PlaybookStore, SaveRequest, SaveScripts, TrashEntry,
    VersioningError, create_patch_version, create_run_patch_version, create_version,
    create_version_with_override, create_with_scripts, delete_playbook, list_trash,
    next_minor_version, next_patch_version, read_provenance, restore_from_trash, save_definition,
    save_definition_by, save_definition_in, save_imported, save_layout, version_diff,
};

const VALID: &str = include_str!("../fixtures/valid.yaml");

fn seed(root: &Path) {
    init_project(root).unwrap();
    let vdir = root.join(".apb/playbooks/implement-task/1.0.0");
    fs::create_dir_all(vdir.join("scripts")).unwrap();
    fs::write(vdir.join("playbook.yaml"), VALID).unwrap();
    fs::write(root.join(".apb/playbooks/implement-task/current"), "1.0.0").unwrap();
    fs::create_dir_all(root.join(".apb/playbooks/implement-task/layouts")).unwrap();
    fs::write(
        root.join(".apb/playbooks/implement-task/layouts/1.0.0.yaml"),
        "nodes:\n  - { id: plan, x: 10, y: 20 }\n",
    )
    .unwrap();
    fs::create_dir_all(root.join(".apb/profiles/architect")).unwrap();
}

#[test]
fn next_minor_version_computes_and_skips_collisions() {
    assert_eq!(
        next_minor_version("1.3.42", &["1.3.42".into(), "1.2.0".into()]),
        "1.4.0"
    );
    assert_eq!(
        next_minor_version("1.0.0", &["1.0.0".into(), "1.1.0".into()]),
        "1.2.0"
    );
    assert_eq!(next_minor_version("not-semver", &[]), "1.0.0");
}

#[test]
fn next_patch_version_computes_and_skips_collisions() {
    assert_eq!(next_patch_version("1.2.0", &["1.2.0".into()]), "1.2.1");
    assert_eq!(
        next_patch_version("1.2.0", &["1.2.0".into(), "1.2.1".into(), "1.2.2".into()]),
        "1.2.3"
    );
}

#[test]
fn create_patch_version_keeps_current_and_records_supervisor_provenance() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());
    let base_scripts = dir
        .path()
        .join(".apb/playbooks/implement-task/1.0.0/scripts/retry.sh");
    fs::write(&base_scripts, "#!/bin/sh\necho retry\n").unwrap();

    let patched = VALID.replace("name: Implement Task", "name: Patched Task");
    let version = create_patch_version(
        dir.path(),
        "implement-task",
        "1.0.0",
        &patched,
        "run-42",
        "improvement",
    )
    .unwrap();

    assert_eq!(version, "1.0.1");
    assert_eq!(
        fs::read_to_string(dir.path().join(".apb/playbooks/implement-task/current"))
            .unwrap()
            .trim(),
        "1.0.0"
    );
    assert!(
        dir.path()
            .join(".apb/playbooks/implement-task/1.0.1/playbook.yaml")
            .is_file()
    );
    assert_eq!(
        fs::read_to_string(
            dir.path()
                .join(".apb/playbooks/implement-task/1.0.1/scripts/retry.sh"),
        )
        .unwrap(),
        "#!/bin/sh\necho retry\n"
    );
    assert!(
        dir.path()
            .join(".apb/playbooks/implement-task/layouts/1.0.1.yaml")
            .is_file()
    );

    let provenance = read_provenance(dir.path(), "implement-task", &version)
        .unwrap()
        .unwrap();
    assert_eq!(provenance.created_by, "supervisor");
    assert_eq!(provenance.run_id.as_deref(), Some("run-42"));
    assert_eq!(provenance.classification.as_deref(), Some("improvement"));
}

#[test]
fn create_patch_version_rejects_invalid_input() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());

    let err = create_patch_version(
        dir.path(),
        "implement-task",
        "1.0.0",
        VALID,
        "run-42",
        "other",
    )
    .unwrap_err();
    assert!(matches!(err, VersioningError::Validation(_)));

    let invalid = VALID.replace(
        "  - id: plan",
        "  - id: start2\n    type: start\n    title: Second start\n  - id: plan",
    );
    let err = create_patch_version(
        dir.path(),
        "implement-task",
        "1.0.0",
        &invalid,
        "run-42",
        "improvement",
    )
    .unwrap_err();
    assert!(matches!(err, VersioningError::Validation(_)));

    let err = create_patch_version(
        dir.path(),
        "implement-task",
        "../evil",
        VALID,
        "run-42",
        "improvement",
    )
    .unwrap_err();
    assert!(matches!(err, VersioningError::NotFound(_)));
}

#[test]
fn validation_error_display_omits_node_segment_when_issue_has_no_node() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());

    // The classification check has no node to attribute the issue to, so
    // this is a natural fixture for the node-`None` rendering branch.
    let err = create_patch_version(
        dir.path(),
        "implement-task",
        "1.0.0",
        VALID,
        "run-42",
        "other",
    )
    .unwrap_err();
    match &err {
        VersioningError::Validation(issues) => {
            let issue = issues
                .iter()
                .find(|i| i.code == "classification")
                .expect("expected a classification issue");
            assert!(issue.node.is_none(), "fixture must have no node");
        }
        other => panic!("expected Validation, got {other:?}"),
    }

    let msg = err.to_string();
    assert!(
        msg.lines()
            .any(|l| l.starts_with("- classification error: ") && !l.contains("(node ")),
        "expected a node-less `- classification error: <message>` line, got: {msg}"
    );
}

#[test]
fn create_version_for_existing_playbook() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());

    let base_yaml = fs::read_to_string(
        dir.path()
            .join(".apb/playbooks/implement-task/1.0.0/playbook.yaml"),
    )
    .unwrap();

    let modified = VALID
        .replace("name: Implement Task", "name: Implement Task v2")
        .replace(
            "Write a plan: {{params.task}}",
            "Write a detailed plan: {{params.task}}",
        );

    let version = create_version(dir.path(), "implement-task", &modified, None, true).unwrap();
    assert_eq!(version, "1.1.0");

    let new_yaml_path = dir
        .path()
        .join(".apb/playbooks/implement-task/1.1.0/playbook.yaml");
    assert!(new_yaml_path.is_file());
    let new_yaml = fs::read_to_string(&new_yaml_path).unwrap();
    assert!(new_yaml.contains("version: 1.1.0"));
    assert!(new_yaml.contains("name: Implement Task v2"));

    let current =
        fs::read_to_string(dir.path().join(".apb/playbooks/implement-task/current")).unwrap();
    assert_eq!(current.trim(), "1.1.0");

    let layout = fs::read_to_string(
        dir.path()
            .join(".apb/playbooks/implement-task/layouts/1.1.0.yaml"),
    )
    .unwrap();
    assert!(layout.contains("id: plan"));

    let base_after = fs::read_to_string(
        dir.path()
            .join(".apb/playbooks/implement-task/1.0.0/playbook.yaml"),
    )
    .unwrap();
    assert_eq!(
        base_after, base_yaml,
        "base version folder must stay immutable"
    );
}

#[test]
fn create_version_rejects_invalid_playbook() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());

    let invalid = VALID.replace(
        "  - id: plan",
        "  - id: start2\n    type: start\n    title: Second start\n  - id: plan",
    );

    let err = create_version(dir.path(), "implement-task", &invalid, None, true).unwrap_err();
    match &err {
        VersioningError::Validation(issues) => {
            assert!(issues.iter().any(|i| i.code == "V03"))
        }
        other => panic!("expected Validation, got {other:?}"),
    }

    assert!(
        !dir.path()
            .join(".apb/playbooks/implement-task/1.1.0")
            .exists()
    );

    let current =
        fs::read_to_string(dir.path().join(".apb/playbooks/implement-task/current")).unwrap();
    assert_eq!(current.trim(), "1.0.0");
}

#[test]
fn create_version_rejects_invalid_playbook_exposes_issue_message_and_node() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());

    let invalid = VALID.replace(
        "  - id: plan",
        "  - id: start2\n    type: start\n    title: Second start\n  - id: plan",
    );

    let err = create_version(dir.path(), "implement-task", &invalid, None, true).unwrap_err();
    match err {
        VersioningError::Validation(issues) => {
            let issue = issues
                .iter()
                .find(|i| i.code == "V03")
                .expect("expected a V03 issue");
            assert!(
                !issue.message.is_empty(),
                "issue must expose a human message"
            );
        }
        other => panic!("expected Validation, got {other:?}"),
    }
}

#[test]
fn create_version_for_new_playbook() {
    let dir = tempfile::tempdir().unwrap();
    init_project(dir.path()).unwrap();
    fs::create_dir_all(dir.path().join(".apb/profiles/architect")).unwrap();

    let new_yaml = VALID.replace("id: implement-task", "id: brand-new");
    let version = create_version(dir.path(), "brand-new", &new_yaml, None, true).unwrap();
    assert_eq!(version, "1.0.0");

    let current = fs::read_to_string(dir.path().join(".apb/playbooks/brand-new/current")).unwrap();
    assert_eq!(current.trim(), "1.0.0");

    let reg = Registry::open(dir.path()).unwrap();
    let loaded = reg.load("brand-new", None).unwrap();
    assert_eq!(loaded.version, "1.0.0");
    assert_eq!(loaded.playbook.id, "brand-new");
}

#[test]
fn create_version_rejects_unsafe_id() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());

    let err = create_version(dir.path(), "../evil", VALID, None, true).unwrap_err();
    assert!(matches!(err, VersioningError::NotFound(_)));
}

#[test]
fn next_minor_version_handles_minor_overflow() {
    let max = u32::MAX;
    let base = format!("1.{max}.0");
    let existing = vec![format!("1.{max}.0")];
    assert_eq!(next_minor_version(&base, &existing), "2.0.0");
}

#[test]
fn create_version_rejects_unsafe_base_version() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());

    let err =
        create_version(dir.path(), "implement-task", VALID, Some("../../etc"), true).unwrap_err();
    assert!(matches!(err, VersioningError::NotFound(_)));
}

#[test]
fn create_version_copies_scripts_from_base() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());

    let script_path = dir
        .path()
        .join(".apb/playbooks/implement-task/1.0.0/scripts/x.sh");
    fs::write(&script_path, "#!/bin/sh\necho ok\n").unwrap();

    let modified = VALID.replace("name: Implement Task", "name: With Scripts");
    let version = create_version(dir.path(), "implement-task", &modified, None, true).unwrap();
    assert_eq!(version, "1.1.0");

    let copied = dir.path().join(format!(
        ".apb/playbooks/implement-task/{version}/scripts/x.sh"
    ));
    assert!(copied.is_file());
    let content = fs::read_to_string(&copied).unwrap();
    assert_eq!(content, "#!/bin/sh\necho ok\n");
}

/// A symlink in the base version's `scripts/` stays a symlink in the new
/// version. Following it instead would write the content of whatever it
/// points at (any file outside the repository) into the new version's
/// directory, which is committed with the project.
#[cfg(unix)]
#[test]
fn create_version_keeps_a_scripts_symlink_a_symlink() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("private.txt");
    fs::write(&target, "outside-the-repo\n").unwrap();
    let link = dir
        .path()
        .join(".apb/playbooks/implement-task/1.0.0/scripts/notes.txt");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    let modified = VALID.replace("name: Implement Task", "name: Edited");
    let version = create_version(dir.path(), "implement-task", &modified, None, true).unwrap();

    let copied = dir.path().join(format!(
        ".apb/playbooks/implement-task/{version}/scripts/notes.txt"
    ));
    let meta = fs::symlink_metadata(&copied).unwrap();
    assert!(
        meta.file_type().is_symlink(),
        "the copy must be the link itself, not the file it points at"
    );
    assert_eq!(fs::read_link(&copied).unwrap(), target);
}

/// A save writes YAML, not scripts: the new version is approved only when the
/// scripts it carries over were approved with its base. Saving on top of
/// scripts nobody approved leaves the result untrusted.
#[test]
fn a_save_approves_carried_scripts_only_when_the_base_was_approved() {
    let _cfg = crate::common::config_sandbox();
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());
    let id = "implement-task";
    fs::write(
        dir.path()
            .join(".apb/playbooks/implement-task/1.0.0/scripts/x.sh"),
        "echo from-the-repo\n",
    )
    .unwrap();
    let trusted = |root: &Path| {
        let reg = Registry::open(root).unwrap();
        let loaded = reg.load(id, None).unwrap();
        apb_core::trust::TrustStore::load().is_approved(&loaded.trust_digest().unwrap())
    };

    let edited = VALID.replace("name: Implement Task", "name: Edited Once");
    apb_core::versioning::save_definition(dir.path(), id, &edited, None, true).unwrap();
    assert!(!trusted(dir.path()), "unapproved scripts stay unapproved");

    let reg = Registry::open(dir.path()).unwrap();
    let current = reg.load(id, None).unwrap();
    apb_core::trust::TrustStore::load()
        .approve(
            &current.trust_digest().unwrap(),
            id,
            apb_core::trust::OriginKind::LocallyApproved,
        )
        .unwrap();
    let edited = VALID.replace("name: Implement Task", "name: Edited Twice");
    apb_core::versioning::save_definition(dir.path(), id, &edited, None, true).unwrap();
    assert!(trusted(dir.path()), "approved scripts carried unchanged");
}

/// The trash round trip every surface relies on (dashboard, `apb trash`, MCP):
/// the listing tells what a deletion holds, and a restore brings the whole
/// playbook back - every version, the current pointer, layouts - and trusts
/// the restored definition like any other write through apb.
#[test]
fn trash_lists_a_deleted_playbook_and_restore_brings_it_all_back_trusted() {
    let _cfg = crate::common::config_sandbox();
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());
    let id = "implement-task";
    let v2 = create_version(
        dir.path(),
        id,
        &VALID.replace("name: Implement Task", "name: Second"),
        None,
        true,
    )
    .unwrap();

    let ts: u128 = 1_700_000_000_000;
    delete_playbook(dir.path(), id, ts).unwrap();
    assert!(!dir.path().join(".apb/playbooks").join(id).exists());

    let listed = list_trash(dir.path()).unwrap();
    assert_eq!(
        listed,
        vec![TrashEntry {
            name: format!("{id}-{ts}"),
            id: id.to_string(),
            deleted_at_ms: ts,
            versions: vec!["1.0.0".to_string(), v2.clone()],
            current: Some(v2.clone()),
            conflict: false,
        }]
    );

    // By id: the playbook's latest deletion.
    let restored = restore_from_trash(dir.path(), id).unwrap();
    assert_eq!(restored.id, id);
    assert_eq!(restored.current.as_deref(), Some(v2.as_str()));
    assert!(list_trash(dir.path()).unwrap().is_empty());
    let reg = Registry::open(dir.path()).unwrap();
    assert_eq!(reg.load(id, None).unwrap().playbook.name, "Second");
    assert!(reg.load(id, Some("1.0.0")).is_ok());
    assert!(
        dir.path()
            .join(".apb/playbooks")
            .join(id)
            .join("layouts/1.0.0.yaml")
            .is_file()
    );
    let current_yaml = fs::read_to_string(
        dir.path()
            .join(".apb/playbooks")
            .join(id)
            .join(&v2)
            .join("playbook.yaml"),
    )
    .unwrap();
    assert!(
        apb_core::trust::TrustStore::load()
            .is_approved(&apb_core::scope::digest_str(&current_yaml)),
        "a restore trusts the restored definition, like a save"
    );
}

/// A playbook with the same id created after the deletion wins: the restore
/// is refused, nothing moves, and the listing flags the conflict up front.
#[test]
fn restore_refuses_when_the_id_exists_again_and_moves_nothing() {
    let _cfg = crate::common::config_sandbox();
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());
    let id = "implement-task";
    delete_playbook(dir.path(), id, 1).unwrap();
    create_version(
        dir.path(),
        id,
        &VALID.replace("name: Implement Task", "name: Newcomer"),
        None,
        true,
    )
    .unwrap();

    let listed = list_trash(dir.path()).unwrap();
    assert!(listed[0].conflict);
    let err = restore_from_trash(dir.path(), id).unwrap_err();
    assert!(matches!(err, VersioningError::Conflict(_)), "{err}");
    assert!(err.to_string().contains("exists again"), "{err}");
    assert_eq!(list_trash(dir.path()).unwrap().len(), 1);
    let reg = Registry::open(dir.path()).unwrap();
    assert_eq!(reg.load(id, None).unwrap().playbook.name, "Newcomer");
}

/// An id deleted twice has two trash entries: the exact entry name restores
/// that one, the bare id the newest.
#[test]
fn restore_by_entry_name_picks_that_deletion() {
    let _cfg = crate::common::config_sandbox();
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());
    let id = "implement-task";
    delete_playbook(dir.path(), id, 100).unwrap();
    seed(dir.path());
    delete_playbook(dir.path(), id, 200).unwrap();
    let names: Vec<String> = list_trash(dir.path())
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(names, vec![format!("{id}-200"), format!("{id}-100")]);

    let restored = restore_from_trash(dir.path(), &format!("{id}-100")).unwrap();
    assert_eq!(restored.name, format!("{id}-100"));
    let left: Vec<String> = list_trash(dir.path())
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(left, vec![format!("{id}-200")]);
}

#[test]
fn delete_playbook_missing_and_unsafe_id() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());

    let err = delete_playbook(dir.path(), "no-such-apb", 1).unwrap_err();
    assert!(matches!(err, VersioningError::NotFound(_)));

    let err = delete_playbook(dir.path(), "../evil", 1).unwrap_err();
    assert!(matches!(err, VersioningError::NotFound(_)));
}

#[test]
fn restore_rejects_unknown_and_unsafe_names() {
    let dir = tempfile::tempdir().unwrap();
    init_project(dir.path()).unwrap();

    for name in ["../evil-1", "no-such-apb"] {
        let err = restore_from_trash(dir.path(), name).unwrap_err();
        assert!(matches!(err, VersioningError::NotFound(_)), "{name}");
    }
    assert!(list_trash(dir.path()).unwrap().is_empty());
}

#[test]
fn save_layout_writes_and_overwrites() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());

    let layout1 = "nodes:\n  - { id: plan, x: 100, y: 200 }\n";
    save_layout(dir.path(), "implement-task", "1.0.0", layout1).unwrap();

    let path = dir
        .path()
        .join(".apb/playbooks/implement-task/layouts/1.0.0.yaml");
    assert_eq!(fs::read_to_string(&path).unwrap(), layout1);

    let layout2 = "nodes:\n  - { id: plan, x: 50, y: 75 }\n";
    save_layout(dir.path(), "implement-task", "1.0.0", layout2).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), layout2);

    let reg = Registry::open(dir.path()).unwrap();
    let loaded = reg.load("implement-task", Some("1.0.0")).unwrap();
    let layout = loaded.layout.expect("layout should be present");
    assert_eq!(layout["nodes"][0]["x"], 50);
    assert_eq!(layout["nodes"][0]["y"], 75);
}

#[test]
fn save_layout_rejects_invalid_yaml_and_unsafe_segments() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());

    let err = save_layout(dir.path(), "implement-task", "1.0.0", ":\n  - bad").unwrap_err();
    assert!(matches!(err, VersioningError::Schema(_)));

    let err = save_layout(dir.path(), "../evil", "1.0.0", "nodes: []\n").unwrap_err();
    assert!(matches!(err, VersioningError::NotFound(_)));

    let err = save_layout(dir.path(), "implement-task", "../evil", "nodes: []\n").unwrap_err();
    assert!(matches!(err, VersioningError::NotFound(_)));

    let err = save_layout(dir.path(), "no-such", "1.0.0", "nodes: []\n").unwrap_err();
    assert!(matches!(err, VersioningError::NotFound(_)));
}

#[test]
fn version_diff_detects_node_and_edge_changes() {
    // The save publishes under the launch floor: in a config dir of its own,
    // never one another test set and removes meanwhile.
    let _cfg = crate::common::config_sandbox();
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());

    // Second version: the plan prompt changed + edge fix->lint replaced with fix->check
    // (the graph stays valid: lint is still reachable via plan).
    let modified = VALID
        .replace(
            "Write a plan: {{params.task}}",
            "Write a detailed plan: {{params.task}}",
        )
        .replace(
            "  - { from: fix, to: lint }",
            "  - { from: fix, to: check }",
        );
    let v2 = create_version(dir.path(), "implement-task", &modified, None, true).unwrap();
    assert_eq!(v2, "1.1.0");

    let diff = version_diff(dir.path(), "implement-task", "1.0.0", &v2).unwrap();
    assert!(
        diff.nodes_changed.contains(&"plan".to_string()),
        "plan prompt changed: {diff:?}"
    );
    assert!(diff.nodes_added.is_empty(), "{diff:?}");
    assert!(diff.nodes_removed.is_empty(), "{diff:?}");
    assert!(
        diff.edges_removed.contains(&"fix->lint".to_string()),
        "{diff:?}"
    );
    assert!(
        diff.edges_added.contains(&"fix->check".to_string()),
        "{diff:?}"
    );
    assert!(!diff.yaml_diff.is_empty());
    assert!(
        diff.yaml_diff.contains("detailed") || diff.yaml_diff.contains("plan"),
        "yaml_diff should mention the changed content: {}",
        diff.yaml_diff
    );
}

#[test]
fn version_diff_rejects_missing_and_unsafe() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());

    let err = version_diff(dir.path(), "implement-task", "1.0.0", "9.9.9").unwrap_err();
    assert!(matches!(err, VersioningError::NotFound(_)));

    let err = version_diff(dir.path(), "../evil", "1.0.0", "1.0.0").unwrap_err();
    assert!(matches!(err, VersioningError::NotFound(_)));

    let err = version_diff(dir.path(), "implement-task", "../evil", "1.0.0").unwrap_err();
    assert!(matches!(err, VersioningError::NotFound(_)));
}

#[test]
fn create_version_with_override_honors_a_free_version() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());

    // implement-task is already at 1.0.0; the ordinary auto-assign scheme
    // would compute 1.1.0 next, but an explicit free override must win.
    let assigned = create_version_with_override(
        dir.path(),
        "implement-task",
        VALID,
        None,
        Some("9.9.9"),
        true,
    )
    .unwrap();
    assert_eq!(assigned, "9.9.9");
}

#[test]
fn create_version_with_override_errors_when_the_version_is_taken() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());

    let err = create_version_with_override(
        dir.path(),
        "implement-task",
        VALID,
        None,
        Some("1.0.0"),
        true,
    )
    .unwrap_err();
    let VersioningError::Conflict(msg) = err else {
        panic!("expected Conflict, got {err:?}");
    };
    assert!(msg.contains("implement-task"), "got: {msg}");
    assert!(msg.contains("1.0.0"), "got: {msg}");
}

#[test]
fn create_version_with_override_rejects_invalid_semver_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());

    let err = create_version_with_override(
        dir.path(),
        "implement-task",
        VALID,
        None,
        Some("not-semver"),
        true,
    )
    .unwrap_err();
    let VersioningError::Conflict(msg) = err else {
        panic!("expected Conflict, got {err:?}");
    };
    assert!(msg.contains("not-semver"), "got: {msg}");
}

#[test]
fn create_version_with_override_none_keeps_auto_assign() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());

    let assigned =
        create_version_with_override(dir.path(), "implement-task", VALID, None, None, true)
            .unwrap();
    assert_eq!(assigned, "1.1.0");
}

/// A playbook that binds `brokenhook`, an installed connector whose manifest
/// no longer loads (an inbox function without the webhook block it needs).
const BINDS_BROKEN_CONNECTOR: &str = "schema: 2\nid: hooked\nname: hooked\nversion: 1.0.0\nnodes:\n  - { id: s, type: start }\n  - id: a\n    type: agent_task\n    prompt: hi\n    profile: architect\n    connectors: [{ name: brokenhook, functions: [inbox_read] }]\n  - { id: f, type: finish, outcome: success }\nedges:\n  - { from: s, to: a }\n  - { from: a, to: f }\n";

/// Installs `brokenhook` into `cfg`'s connector store.
fn install_broken_connector(cfg: &Path) {
    let dir = cfg.join("connectors/brokenhook");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("connector.yaml"),
        "name: brokenhook\nversion: 0.1.0\nfunctions:\n  - name: inbox_read\n    description: read pending\n    read_only: true\n    response_pick: [events]\n    inbox:\n      op: read\n",
    )
    .unwrap();
}

/// Saving validates against the same connector facts run start does: a
/// definition that binds an installed-but-broken connector is refused with
/// V42 at save time, instead of saving fine and failing at run start with a
/// code-less "playbook is invalid".
#[test]
fn save_refuses_a_binding_to_an_installed_broken_connector_with_v42() {
    let _lock = crate::common::env_lock();
    let cfg = tempfile::tempdir().unwrap();
    install_broken_connector(cfg.path());
    unsafe { std::env::set_var("APB_CONFIG_DIR", cfg.path()) };
    let root = tempfile::tempdir().unwrap();
    seed(root.path());
    let res = create_version(root.path(), "hooked", BINDS_BROKEN_CONNECTOR, None, true);
    unsafe { std::env::remove_var("APB_CONFIG_DIR") };
    match res {
        Err(VersioningError::Validation(issues)) => assert!(
            issues.iter().any(|i| i.code == "V42"),
            "expected V42, got {issues:?}"
        ),
        other => panic!("expected a V42 validation refusal, got {other:?}"),
    }
}

/// Issue #67 item 9: a save whose normalized definition equals the current
/// version (only the `version:` field differs, or nothing at all) creates no
/// version, so a no-op save can never produce a version nobody meant to write.
#[test]
fn a_save_without_a_definition_change_creates_no_version() {
    let _cfg = crate::common::config_sandbox();
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());
    let id = "implement-task";
    let pb_dir = dir.path().join(".apb/playbooks").join(id);
    let before = apb_core::registry::list_versions(&pb_dir).unwrap();

    // The same definition, re-serialized with another version number.
    let stored = fs::read_to_string(pb_dir.join("1.0.0/playbook.yaml")).unwrap();
    let bumped = stored.replace("version: 1.0.0", "version: 1.7.0");
    assert_ne!(stored, bumped, "fixture must carry the version field");
    for yaml in [stored.as_str(), bumped.as_str(), VALID] {
        let saved =
            apb_core::versioning::save_definition(dir.path(), id, yaml, None, true).unwrap();
        assert_eq!(saved.version, "1.0.0");
        assert!(saved.unchanged, "no definition change: {yaml}");
    }
    assert_eq!(apb_core::registry::list_versions(&pb_dir).unwrap(), before);

    // A real change still creates a version.
    let edited = VALID.replace("name: Implement Task", "name: Edited");
    let saved = apb_core::versioning::save_definition(dir.path(), id, &edited, None, true).unwrap();
    assert!(!saved.unchanged);
    assert_ne!(saved.version, "1.0.0");

    // An explicit version override is honored even without a change.
    let saved = apb_core::versioning::save_definition(dir.path(), id, &edited, Some("3.0.0"), true)
        .unwrap();
    assert_eq!(saved.version, "3.0.0");
    assert!(!saved.unchanged);
}

/// Every write of a version leaves the derived diagram beside its
/// `playbook.yaml`, and the diagram is `Current` from the first visible
/// moment (people-in-the-loop D6): every path lands in
/// `commit_version_dir` (or the draft's direct write) and writes
/// `playbook.mmd` inside the same publication.
#[test]
fn every_version_write_leaves_a_diagram() {
    let _cfg = crate::common::config_sandbox();
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path());
    let id = "implement-task";
    let pb_dir = dir.path().join(".apb/playbooks").join(id);
    let assert_current = |version: &str, what: &str| {
        assert_eq!(
            state_of(&pb_dir.join(version)),
            DiagramState::Current,
            "{what} must leave a current diagram for {version}"
        );
    };
    // Each write changes the name, so no save short-circuits as unchanged.
    let named = |n: &str| VALID.replace("name: Implement Task", &format!("name: {n}"));

    let v = create_version(dir.path(), id, &named("V create"), None, true).unwrap();
    assert_current(&v, "create_version");

    let v = create_version_with_override(
        dir.path(),
        id,
        &named("V override"),
        None,
        Some("9.9.9"),
        true,
    )
    .unwrap();
    assert_current(&v, "create_version_with_override");

    let saved = save_definition(dir.path(), id, &named("V save"), None, true).unwrap();
    assert_current(&saved.version, "save_definition");

    let saved = save_definition_by(
        dir.path(),
        id,
        &named("V save by"),
        None,
        true,
        SaveChannel::Person,
    )
    .unwrap();
    assert_current(&saved.version, "save_definition_by");

    let v = create_with_scripts(
        dir.path(),
        id,
        &named("V scripts"),
        "5.0.0",
        &[TreeFile {
            rel: "x.sh".to_string(),
            bytes: b"echo hi\n".to_vec(),
            executable: false,
        }],
    )
    .unwrap();
    assert_current(&v, "create_with_scripts");

    let provenance = ImportProvenance {
        bundle_digest: format!("sha256:{}", "0".repeat(64)),
        file_name: None,
        source_id: id.to_string(),
        source_version: "1.0.0".to_string(),
        source: None,
        imported_at_ms: 1,
        scripts: Vec::new(),
        digest: String::new(),
        update: None,
    };
    let saved = save_imported(
        dir.path(),
        id,
        &named("V import"),
        None,
        true,
        ImportedScripts::Bundle(&[]),
        &provenance,
    )
    .unwrap();
    assert_current(&saved.version, "save_imported");

    // The two patch paths fork from the seeded base version.
    let v = create_patch_version(
        dir.path(),
        id,
        "1.0.0",
        &named("V patch"),
        "run-42",
        "improvement",
    )
    .unwrap();
    assert_current(&v, "create_patch_version");

    let v = create_run_patch_version(
        dir.path(),
        id,
        "1.0.0",
        &named("V run patch"),
        "run-7",
        "workaround",
        false,
    )
    .unwrap();
    assert_current(&v, "create_run_patch_version");

    // A draft creates a playbook of its own in the project's store; its
    // `parent` is the project's `.apb`.
    let draft = |new_id: &str, n: &str| {
        VALID
            .replace("name: Implement Task", &format!("name: {n}"))
            .replace("id: implement-task", &format!("id: {new_id}"))
    };
    let apb_dir = dir.path().join(".apb");
    let v = apb_core::versioning::create_draft_in(
        &apb_dir,
        "fresh-draft",
        &draft("fresh-draft", "V draft"),
        PlaybookOrigin::Project,
    )
    .unwrap();
    assert_eq!(v, "1.0.0");
    assert_eq!(
        state_of(&apb_dir.join("playbooks/fresh-draft/1.0.0")),
        DiagramState::Current,
        "create_draft_in must leave a current diagram"
    );

    let v = apb_core::versioning::create_draft_in_by(
        &apb_dir,
        "fresh-draft-2",
        &draft("fresh-draft-2", "V draft 2"),
        PlaybookOrigin::Project,
        SaveChannel::Person,
    )
    .unwrap();
    assert_eq!(v, "1.0.0");
    assert_eq!(
        state_of(&apb_dir.join("playbooks/fresh-draft-2/1.0.0")),
        DiagramState::Current,
        "create_draft_in_by must leave a current diagram"
    );
}

/// A retry of a draft's creation after a crash completes it: whatever a
/// crash at any point of the creation leaves (an empty playbook folder, a
/// staging leftover, the version published without `current`, or, from an
/// older apb, the yaml without its diagram), the retry ends with `current`
/// at 1.0.0 and the diagram derived from exactly its yaml. Anything else
/// in the folder is another playbook and stays a conflict.
#[test]
fn a_retried_draft_after_a_crash_is_completed_with_its_diagram() {
    let _cfg = crate::common::config_sandbox();
    let dir = tempfile::tempdir().unwrap();
    init_project(dir.path()).unwrap();
    let apb_dir = dir.path().join(".apb");
    let yaml = |id: &str| {
        VALID
            .replace("id: implement-task", &format!("id: {id}"))
            .replace("name: Implement Task", "name: Draft")
    };
    let create = |id: &str| {
        apb_core::versioning::create_draft_in(&apb_dir, id, &yaml(id), PlaybookOrigin::Project)
    };
    // The bytes a creation stores, read from one that went through.
    create("model").unwrap();
    let canonical = |id: &str| {
        fs::read_to_string(apb_dir.join("playbooks/model/1.0.0/playbook.yaml"))
            .unwrap()
            .replace("id: model", &format!("id: {id}"))
    };
    let mmd_of = |id: &str| apb_core::diagram::text_of(&canonical(id)).unwrap();
    type Left = fn(&Path, &str, &str);
    let crashes: Vec<(&str, Left)> = vec![
        ("an empty playbook folder", |_, _, _| {}),
        ("a staging leftover", |pb, yaml, _| {
            let tmp = pb.join(".tmp-1.0.0-1");
            fs::create_dir_all(&tmp).unwrap();
            fs::write(tmp.join("playbook.yaml"), yaml).unwrap();
        }),
        ("the yaml without its diagram", |pb, yaml, _| {
            fs::create_dir_all(pb.join("1.0.0")).unwrap();
            fs::write(pb.join("1.0.0/playbook.yaml"), yaml).unwrap();
        }),
        ("the version published without current", |pb, yaml, mmd| {
            fs::create_dir_all(pb.join("1.0.0")).unwrap();
            fs::write(pb.join("1.0.0/playbook.yaml"), yaml).unwrap();
            fs::write(pb.join("1.0.0/playbook.mmd"), mmd).unwrap();
        }),
    ];
    for (i, (what, leave)) in crashes.into_iter().enumerate() {
        let id = format!("crashed-{i}");
        let pb = apb_dir.join("playbooks").join(&id);
        fs::create_dir_all(&pb).unwrap();
        leave(&pb, &canonical(&id), &mmd_of(&id));
        assert_eq!(create(&id).unwrap(), "1.0.0", "{what}");
        assert_eq!(state_of(&pb.join("1.0.0")), DiagramState::Current, "{what}");
        assert_eq!(
            fs::read_to_string(pb.join("current")).unwrap().trim(),
            "1.0.0",
            "{what}"
        );
        assert_eq!(
            apb_core::registry::list_versions(&pb).unwrap(),
            vec!["1.0.0".to_string()],
            "{what}"
        );
    }
    // The creation's move requires `current` still unset, under the
    // pointer lock: a writer that moved `current` after the check is
    // never moved back (`Stale`, its pointer kept).
    let moved = apb_dir.join("playbooks/crashed-0");
    fs::write(moved.join("current"), "1.1.0").unwrap();
    let mut created = apb_core::versioning::current::MoveCurrent::created("1.0.0");
    created.expected_from = Some(None);
    assert!(matches!(
        apb_core::versioning::current::move_current(&moved, &created),
        Err(apb_core::versioning::current::MoveError::Stale { .. })
    ));
    assert_eq!(fs::read_to_string(moved.join("current")).unwrap(), "1.1.0");
    // Another playbook's folder is never taken over.
    let other = apb_dir.join("playbooks/other");
    fs::create_dir_all(other.join("1.0.0")).unwrap();
    fs::write(other.join("1.0.0/playbook.yaml"), "something else").unwrap();
    assert!(matches!(create("other"), Err(VersioningError::Conflict(_))));
    assert!(matches!(create("model"), Err(VersioningError::Conflict(_))));
}

// --- playbook-scope D2: the save path over a store -------------------------

/// A playbook without an agent whose prompt names `who`, at `version`.
fn dup_yaml(who: &str, version: &str) -> String {
    format!(
        "schema: 2\nid: dup\nname: Dup\nversion: {version}\nnodes:\n  - {{ id: start, type: start }}\n  - {{ id: note, type: prompt, prompt: \"{who}\" }}\n  - {{ id: done, type: finish, outcome: success }}\nedges:\n  - {{ from: start, to: note }}\n  - {{ from: note, to: done }}\n"
    )
}

/// Writes `version` of playbook `id` under the store `parent` with `yaml`
/// and the `scripts` (path, content), without moving `current`.
fn put_version(parent: &Path, id: &str, version: &str, yaml: &str, scripts: &[(&str, &str)]) {
    let vdir = parent.join("playbooks").join(id).join(version);
    fs::create_dir_all(vdir.join("scripts")).unwrap();
    fs::write(vdir.join("playbook.yaml"), yaml).unwrap();
    for (path, content) in scripts {
        fs::write(vdir.join("scripts").join(path), content).unwrap();
    }
}

fn set_current(parent: &Path, id: &str, version: &str) {
    fs::write(parent.join("playbooks").join(id).join("current"), version).unwrap();
}

fn current_of(parent: &Path, id: &str) -> String {
    fs::read_to_string(parent.join("playbooks").join(id).join("current"))
        .unwrap()
        .trim()
        .to_string()
}

fn versions_of(parent: &Path, id: &str) -> Vec<String> {
    apb_core::registry::list_versions(&parent.join("playbooks").join(id)).unwrap()
}

/// A project holding `dup` 1.0.0 and the global store `dup` 1.1.0: the
/// project, its store parent and the global store parent.
fn dup_in_both() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    init_project(dir.path()).unwrap();
    let project = dir.path().join(".apb");
    put_version(&project, "dup", "1.0.0", &dup_yaml("project", "1.0.0"), &[]);
    set_current(&project, "dup", "1.0.0");
    let global = apb_core::store::global_playbooks_parent().unwrap();
    put_version(&global, "dup", "1.1.0", &dup_yaml("global", "1.1.0"), &[]);
    set_current(&global, "dup", "1.1.0");
    (dir, project, global)
}

fn save_req(yaml: &str) -> SaveRequest<'_> {
    SaveRequest {
        yaml,
        base_version: None,
        version_override: None,
        make_current: true,
        channel: SaveChannel::Person,
        scripts: SaveScripts::Carry,
    }
}

#[test]
fn a_global_save_moves_the_global_current_and_leaves_the_project_copy() {
    let _cfg = crate::common::config_sandbox();
    let (_dir, project, global) = dup_in_both();
    let yaml = dup_yaml("global, repaired", "1.1.0");
    let saved = save_definition_in(
        &PlaybookStore::global(global.clone()),
        "dup",
        &save_req(&yaml),
    )
    .unwrap();
    assert_eq!(saved.version, "1.2.0");
    assert!(!saved.unchanged);
    assert_eq!(current_of(&global, "dup"), "1.2.0");
    let history = fs::read_to_string(
        global
            .join("playbooks/dup")
            .join(apb_core::versioning::current::HISTORY_FILE),
    )
    .unwrap();
    assert!(history.contains("1.2.0"), "{history}");
    assert_eq!(current_of(&project, "dup"), "1.0.0");
    assert_eq!(versions_of(&project, "dup"), ["1.0.0"]);
    assert!(
        !project
            .join("playbooks/dup")
            .join(apb_core::versioning::current::HISTORY_FILE)
            .exists()
    );
}

#[test]
fn a_save_pinned_to_a_base_writes_on_that_base() {
    let _cfg = crate::common::config_sandbox();
    let dir = tempfile::tempdir().unwrap();
    init_project(dir.path()).unwrap();
    let project = dir.path().join(".apb");
    put_version(
        &project,
        "dup",
        "1.0.0",
        &dup_yaml("one", "1.0.0"),
        &[("a.sh", "echo a\n")],
    );
    put_version(&project, "dup", "1.1.0", &dup_yaml("two", "1.1.0"), &[]);
    fs::create_dir_all(project.join("playbooks/dup/layouts")).unwrap();
    fs::write(
        project.join("playbooks/dup/layouts/1.0.0.yaml"),
        "nodes: {}\n",
    )
    .unwrap();
    set_current(&project, "dup", "1.1.0");
    let yaml = dup_yaml("three", "1.0.0");
    let saved = save_definition_in(
        &PlaybookStore::project(dir.path()),
        "dup",
        &SaveRequest {
            base_version: Some("1.0.0"),
            make_current: false,
            ..save_req(&yaml)
        },
    )
    .unwrap();
    assert_eq!(saved.version, "1.2.0");
    let vdir = project.join("playbooks/dup/1.2.0");
    assert_eq!(
        fs::read_to_string(vdir.join("scripts/a.sh")).unwrap(),
        "echo a\n"
    );
    assert_eq!(
        fs::read_to_string(project.join("playbooks/dup/layouts/1.2.0.yaml")).unwrap(),
        "nodes: {}\n"
    );
    assert_eq!(current_of(&project, "dup"), "1.1.0");
}

/// A pinned save whose base stopped being `current` keeps its version,
/// names it in the conflict, and approves nothing: not even scripts it
/// carried unchanged from an approved base.
#[test]
fn a_pinned_save_does_not_move_a_current_that_moved() {
    let _cfg = crate::common::config_sandbox();
    let dir = tempfile::tempdir().unwrap();
    init_project(dir.path()).unwrap();
    let project = dir.path().join(".apb");
    let script = [("check.sh", "exit 0\n")];
    put_version(&project, "dup", "1.0.0", &dup_yaml("one", "1.0.0"), &script);
    let trust_digest = |version: &str| {
        apb_core::registry::Registry::open_dir(&project)
            .unwrap()
            .load("dup", Some(version))
            .unwrap()
            .trust_digest()
            .unwrap()
    };
    apb_core::trust::TrustStore::load()
        .approve(
            &trust_digest("1.0.0"),
            "dup",
            apb_core::trust::OriginKind::LocallyApproved,
        )
        .unwrap();
    put_version(&project, "dup", "1.1.0", &dup_yaml("two", "1.1.0"), &[]);
    set_current(&project, "dup", "1.1.0");
    let yaml = dup_yaml("three", "1.0.0");
    let err = save_definition_in(
        &PlaybookStore::project(dir.path()),
        "dup",
        &SaveRequest {
            base_version: Some("1.0.0"),
            ..save_req(&yaml)
        },
    )
    .unwrap_err();
    match &err {
        VersioningError::CurrentMoved { kept, detail } => {
            assert_eq!(kept, "1.2.0");
            assert!(detail.contains("moved from 1.0.0 to 1.1.0"), "{detail}");
        }
        other => panic!("not current_moved: {other}"),
    }
    assert_eq!(current_of(&project, "dup"), "1.1.0");
    assert!(
        project
            .join("playbooks/dup/1.2.0/scripts/check.sh")
            .is_file()
    );
    assert!(!apb_core::trust::TrustStore::load().is_approved(&trust_digest("1.2.0")));
}

#[test]
fn a_pinned_save_equal_to_its_base_is_unchanged_only_while_it_is_current() {
    let _cfg = crate::common::config_sandbox();
    let dir = tempfile::tempdir().unwrap();
    init_project(dir.path()).unwrap();
    let project = dir.path().join(".apb");
    let one = dup_yaml("one", "1.0.0");
    put_version(&project, "dup", "1.0.0", &one, &[]);
    set_current(&project, "dup", "1.0.0");
    let store = PlaybookStore::project(dir.path());
    let pinned = SaveRequest {
        base_version: Some("1.0.0"),
        ..save_req(&one)
    };
    let saved = save_definition_in(&store, "dup", &pinned).unwrap();
    assert_eq!(saved.version, "1.0.0");
    assert!(saved.unchanged);

    put_version(&project, "dup", "1.1.0", &dup_yaml("two", "1.1.0"), &[]);
    set_current(&project, "dup", "1.1.0");
    let err = save_definition_in(&store, "dup", &pinned).unwrap_err();
    assert!(matches!(err, VersioningError::Conflict(_)), "{err}");
    assert_eq!(versions_of(&project, "dup"), ["1.0.0", "1.1.0"]);
    assert_eq!(current_of(&project, "dup"), "1.1.0");
}

#[test]
fn a_pinned_save_of_a_deleted_playbook_writes_nothing() {
    let _cfg = crate::common::config_sandbox();
    let dir = tempfile::tempdir().unwrap();
    init_project(dir.path()).unwrap();
    let project = dir.path().join(".apb");
    put_version(&project, "dup", "1.0.0", &dup_yaml("one", "1.0.0"), &[]);
    set_current(&project, "dup", "1.0.0");
    delete_playbook(dir.path(), "dup", 1_700_000_000_000).unwrap();
    let yaml = dup_yaml("two", "1.0.0");
    let err = save_definition_in(
        &PlaybookStore::project(dir.path()),
        "dup",
        &SaveRequest {
            base_version: Some("1.0.0"),
            ..save_req(&yaml)
        },
    )
    .unwrap_err();
    assert!(matches!(err, VersioningError::NotFound(_)), "{err}");
    assert!(!project.join("playbooks/dup").exists());
}

#[test]
fn an_agent_global_save_is_held_by_the_global_floor() {
    let _cfg = crate::common::config_sandbox();
    let (_dir, _project, global) = dup_in_both();
    let store = PlaybookStore::global(global.clone());
    let deny = dup_yaml("deny", "1.1.0").replace("nodes:", "agent_launch: deny\nnodes:");
    save_definition_in(&store, "dup", &save_req(&deny)).unwrap();
    let before = versions_of(&global, "dup");
    let allow = dup_yaml("allow", "1.1.0").replace("nodes:", "agent_launch: allow\nnodes:");
    let err = save_definition_in(
        &store,
        "dup",
        &SaveRequest {
            channel: SaveChannel::Agent,
            ..save_req(&allow)
        },
    )
    .unwrap_err();
    assert!(
        matches!(
            err,
            VersioningError::Launch(apb_core::launch::floor::FloorError::Loosened {
                global: true,
                ..
            })
        ),
        "{err}"
    );
    assert_eq!(versions_of(&global, "dup"), before);
}

#[test]
fn a_global_save_validates_with_the_global_origin() {
    let _cfg = crate::common::config_sandbox();
    let (dir, _project, global) = dup_in_both();
    // The project holds profile `x`, so the project validation finds it.
    fs::create_dir_all(dir.path().join(".apb/profiles/x")).unwrap();
    let yaml = dup_yaml("bound", "1.1.0").replace(
        "  - { id: done, type: finish, outcome: success }",
        "  - { id: work, type: agent_task, prompt: \"do\", profile: { name: x, scope: project } }\n  - { id: done, type: finish, outcome: success }",
    );
    let err =
        save_definition_in(&PlaybookStore::global(global), "dup", &save_req(&yaml)).unwrap_err();
    match err {
        VersioningError::Validation(issues) => {
            assert!(issues.iter().any(|i| i.code == "V14"), "{issues:?}")
        }
        other => panic!("not a validation error: {other}"),
    }
}

#[test]
fn a_global_save_writes_the_diagram_and_the_sidecar() {
    let _cfg = crate::common::config_sandbox();
    let (_dir, _project, global) = dup_in_both();
    let yaml = dup_yaml("drawn", "1.1.0");
    let saved = save_definition_in(
        &PlaybookStore::global(global.clone()),
        "dup",
        &save_req(&yaml),
    )
    .unwrap();
    assert_eq!(saved.version, "1.2.0");
    let pb = global.join("playbooks/dup");
    assert_eq!(state_of(&pb.join("1.2.0")), DiagramState::Current);
    let sidecar = apb_core::versioning::read_provenance_in(&pb, "1.2.0").unwrap();
    assert_eq!(sidecar.created_by, "user");
}

#[test]
fn a_save_without_scripts_removes_them_and_is_approved() {
    let _cfg = crate::common::config_sandbox();
    let dir = tempfile::tempdir().unwrap();
    init_project(dir.path()).unwrap();
    let project = dir.path().join(".apb");
    let one = dup_yaml("one", "1.0.0");
    put_version(&project, "dup", "1.0.0", &one, &[("check.sh", "exit 0\n")]);
    set_current(&project, "dup", "1.0.0");
    let saved = save_definition_in(
        &PlaybookStore::project(dir.path()),
        "dup",
        &SaveRequest {
            scripts: SaveScripts::None,
            ..save_req(&dup_yaml("two", "1.0.0"))
        },
    )
    .unwrap();
    assert_eq!(saved.version, "1.1.0");
    let scripts = project.join("playbooks/dup/1.1.0/scripts");
    assert!(!scripts.exists() || fs::read_dir(&scripts).unwrap().next().is_none());
    let digest = Registry::open(dir.path())
        .unwrap()
        .load("dup", Some("1.1.0"))
        .unwrap()
        .trust_digest()
        .unwrap();
    assert!(apb_core::trust::TrustStore::load().is_approved(&digest));
    let sidecar =
        apb_core::versioning::read_provenance_in(&project.join("playbooks/dup"), "1.1.0").unwrap();
    assert!(sidecar.imported.is_none());
}

#[test]
fn a_save_without_scripts_is_unchanged_only_when_the_current_has_none() {
    let _cfg = crate::common::config_sandbox();
    let dir = tempfile::tempdir().unwrap();
    init_project(dir.path()).unwrap();
    let project = dir.path().join(".apb");
    let one = dup_yaml("one", "1.0.0");
    put_version(&project, "dup", "1.0.0", &one, &[("check.sh", "exit 0\n")]);
    set_current(&project, "dup", "1.0.0");
    let store = PlaybookStore::project(dir.path());
    let without = SaveRequest {
        scripts: SaveScripts::None,
        ..save_req(&one)
    };
    let saved = save_definition_in(&store, "dup", &without).unwrap();
    assert!(!saved.unchanged);
    assert_eq!(saved.version, "1.1.0");
    let again = save_definition_in(&store, "dup", &without).unwrap();
    assert!(again.unchanged);
    assert_eq!(again.version, "1.1.0");
}
