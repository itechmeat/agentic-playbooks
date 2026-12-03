use std::fs;
use std::path::Path;

use apb_core::bundle::{BundleError, PlaybookBundle, export_bundle, import_bundle};
use apb_core::registry::{Registry, init_project};
use apb_core::versioning::VersioningError;

const PLAYBOOK: &str = r#"schema: 1
id: va
name: Valid Agent
version: 1.0.0
defaults:
  profile: main
nodes:
  - { id: start, type: start }
  - { id: w, type: agent_task, prompt: "do" }
  - { id: done, type: finish, outcome: success }
edges:
  - { from: start, to: w }
  - { from: w, to: done }
"#;

const LAYOUT: &str = "nodes:\n  start: { x: 0, y: 0 }\n  w: { x: 120, y: 0 }\n";

fn seed(root: &Path) {
    init_project(root).unwrap();
    let base = root.join(".apb/playbooks/va");
    fs::create_dir_all(base.join("1.0.0")).unwrap();
    fs::write(base.join("1.0.0/playbook.yaml"), PLAYBOOK).unwrap();
    fs::write(base.join("current"), "1.0.0").unwrap();
    fs::create_dir_all(base.join("layouts")).unwrap();
    fs::write(base.join("layouts/1.0.0.yaml"), LAYOUT).unwrap();
}

#[test]
fn export_import_round_trip_preserves_playbook_and_layout() {
    let _cfg = crate::common::config_sandbox();
    // Export from project A.
    let a = tempfile::tempdir().unwrap();
    seed(a.path());
    let bundle = export_bundle(a.path(), "va", None).unwrap();
    assert_eq!(bundle.apb_bundle, 2);
    assert_eq!(bundle.id, "va");
    assert_eq!(bundle.version, "1.0.0");
    assert!(bundle.playbook.contains("agent_task"));
    assert!(bundle.layout.is_some(), "layout must be captured");
    // The seeded version has no scripts dir: still format 2, empty list.
    assert!(
        bundle.scripts.is_empty(),
        "a version without scripts must export scripts: [], got {:?}",
        bundle.scripts
    );

    // JSON round-trip.
    let json = bundle.to_json().unwrap();
    assert!(
        json.contains("\"scripts\""),
        "format 2 always writes the scripts field"
    );
    let back = PlaybookBundle::from_json(&json).unwrap();
    assert_eq!(back.playbook, bundle.playbook);
    assert_eq!(back.layout, bundle.layout);

    // Import into a clean project B: new project -> version 1.0.0.
    let b = tempfile::tempdir().unwrap();
    init_project(b.path()).unwrap();
    let assigned = import_bundle(b.path(), &back, true, None).unwrap().version;
    assert_eq!(assigned, "1.0.0");

    // The playbook and layout are in place in B.
    let reg = Registry::open(b.path()).unwrap();
    let loaded = reg.load("va", None).unwrap();
    assert_eq!(loaded.version, "1.0.0");
    assert!(loaded.playbook.nodes.iter().any(|n| n.id == "w"));
    assert!(loaded.layout.is_some(), "imported layout must be restored");
}

#[test]
fn an_unchanged_import_keeps_the_current_layout() {
    let _cfg = crate::common::config_sandbox();
    let b = tempfile::tempdir().unwrap();
    seed(b.path());
    let mut bundle = export_bundle(b.path(), "va", None).unwrap();
    bundle.version = String::new();
    bundle.layout = Some(yaml_serde::from_str("nodes:\n  start: { x: 999, y: 999 }\n").unwrap());

    let saved = import_bundle(b.path(), &bundle, true, None).unwrap();
    assert!(saved.unchanged);
    assert_eq!(saved.version, "1.0.0");
    assert_eq!(
        fs::read_to_string(b.path().join(".apb/playbooks/va/layouts/1.0.0.yaml")).unwrap(),
        LAYOUT
    );
}

#[test]
fn import_invalid_playbook_surfaces_formatted_validation_lines_through_bundle_error() {
    let _cfg = crate::common::config_sandbox();
    let b = tempfile::tempdir().unwrap();
    init_project(b.path()).unwrap();
    let invalid = PLAYBOOK.replace(r#"prompt: "do""#, r#"prompt: "{{outputs.x}}""#);
    let bundle = PlaybookBundle {
        origin: None,
        apb_bundle: 1,
        id: "va".to_string(),
        version: "1.0.0".to_string(),
        playbook: invalid,
        layout: None,
        scripts: Vec::new(),
    };

    let err = import_bundle(b.path(), &bundle, true, None).unwrap_err();
    assert!(matches!(
        err,
        BundleError::Versioning(VersioningError::Validation(_))
    ));
    let msg = err.to_string();
    assert!(
        msg.contains("validation failed:"),
        "expected `validation failed:` to survive through BundleError's Display, got: {msg}"
    );
    assert!(
        msg.lines()
            .any(|l| l.starts_with("- V13 error (node `w`):")),
        "expected a `- V13 error (node `w`):` line, got: {msg}"
    );
}

#[test]
fn import_rejects_unknown_schema() {
    let _cfg = crate::common::config_sandbox();
    let b = tempfile::tempdir().unwrap();
    init_project(b.path()).unwrap();
    let bad = PlaybookBundle {
        origin: None,
        apb_bundle: 99,
        id: "va".to_string(),
        version: "1.0.0".to_string(),
        playbook: PLAYBOOK.to_string(),
        layout: None,
        scripts: Vec::new(),
    };
    let err = import_bundle(b.path(), &bad, true, None).unwrap_err();
    assert!(
        format!("{err}").contains("unsupported bundle schema"),
        "got: {err}"
    );
}

#[test]
fn import_honors_bundle_version_1_0_0_on_a_fresh_id() {
    let _cfg = crate::common::config_sandbox();
    let b = tempfile::tempdir().unwrap();
    init_project(b.path()).unwrap();
    let bundle = PlaybookBundle {
        origin: None,
        apb_bundle: 1,
        id: "va".to_string(),
        version: "1.0.0".to_string(),
        playbook: PLAYBOOK.to_string(),
        layout: None,
        scripts: Vec::new(),
    };

    let assigned = import_bundle(b.path(), &bundle, true, None)
        .unwrap()
        .version;
    assert_eq!(assigned, "1.0.0");
}

#[test]
fn import_honors_a_free_non_default_bundle_version() {
    let _cfg = crate::common::config_sandbox();
    // Seed an existing playbook whose auto-assign scheme would never land on
    // 9.9.9 next (it would compute 1.1.0). A free, non-sequential bundle
    // version must still be honored exactly.
    let b = tempfile::tempdir().unwrap();
    seed(b.path());
    let bundle = PlaybookBundle {
        origin: None,
        apb_bundle: 1,
        id: "va".to_string(),
        version: "9.9.9".to_string(),
        playbook: PLAYBOOK.to_string(),
        layout: None,
        scripts: Vec::new(),
    };

    let assigned = import_bundle(b.path(), &bundle, true, None)
        .unwrap()
        .version;
    assert_eq!(assigned, "9.9.9");
}

#[test]
fn second_import_of_the_same_version_errors_naming_the_conflict() {
    let _cfg = crate::common::config_sandbox();
    let b = tempfile::tempdir().unwrap();
    init_project(b.path()).unwrap();
    let bundle = PlaybookBundle {
        origin: None,
        apb_bundle: 1,
        id: "va".to_string(),
        version: "1.0.0".to_string(),
        playbook: PLAYBOOK.to_string(),
        layout: None,
        scripts: Vec::new(),
    };

    let first = import_bundle(b.path(), &bundle, true, None)
        .unwrap()
        .version;
    assert_eq!(first, "1.0.0");
    assert!(
        import_bundle(b.path(), &bundle, true, None)
            .unwrap()
            .unchanged,
        "the same bundle again writes nothing"
    );

    let other = PlaybookBundle {
        playbook: PLAYBOOK.replace("prompt: \"do\"", "prompt: \"do more\""),
        ..bundle
    };
    let err = import_bundle(b.path(), &other, true, None).unwrap_err();
    assert!(
        matches!(err, BundleError::Versioning(VersioningError::Conflict(_))),
        "got {err:?}"
    );
    let msg = err.to_string();
    assert!(msg.contains("va"), "expected id `va` named, got: {msg}");
    assert!(
        msg.contains("1.0.0"),
        "expected version `1.0.0` named, got: {msg}"
    );
}

#[test]
fn version_less_bundle_auto_assigns_exactly_as_today() {
    let _cfg = crate::common::config_sandbox();
    let b = tempfile::tempdir().unwrap();
    seed(b.path());
    let bundle = PlaybookBundle {
        origin: None,
        apb_bundle: 1,
        id: "va".to_string(),
        version: String::new(),
        playbook: PLAYBOOK.replace("name: Valid Agent", "name: Valid Agent Two"),
        layout: None,
        scripts: Vec::new(),
    };

    // Seeded project already has `va` @ 1.0.0 current; a version-less bundle
    // falls back to the ordinary next-minor auto-assign.
    let assigned = import_bundle(b.path(), &bundle, true, None)
        .unwrap()
        .version;
    assert_eq!(assigned, "1.1.0");

    // The same definition again is no change (issue #67 item 9): nothing is
    // written and the import lands on the current version.
    let again = import_bundle(b.path(), &bundle, true, None)
        .unwrap()
        .version;
    assert_eq!(again, "1.1.0");
    let versions = apb_core::registry::list_versions(&b.path().join(".apb/playbooks/va")).unwrap();
    assert_eq!(versions, vec!["1.0.0".to_string(), "1.1.0".to_string()]);
}

#[test]
fn import_rejects_a_non_semver_bundle_version_cleanly() {
    let _cfg = crate::common::config_sandbox();
    let b = tempfile::tempdir().unwrap();
    init_project(b.path()).unwrap();
    let bundle = PlaybookBundle {
        origin: None,
        apb_bundle: 1,
        id: "va".to_string(),
        version: "not-semver".to_string(),
        playbook: PLAYBOOK.to_string(),
        layout: None,
        scripts: Vec::new(),
    };

    let err = import_bundle(b.path(), &bundle, true, None).unwrap_err();
    assert!(
        matches!(err, BundleError::Versioning(VersioningError::Conflict(_))),
        "got {err:?}"
    );
    assert!(err.to_string().contains("not-semver"), "got: {err}");
}

// --- bundle format 2: the version's scripts --------------------------------

/// Project with playbook `va` saved through apb and the given files written
/// into its version's `scripts/` (`(path, content, executable)`).
fn seed_with_scripts(root: &Path, files: &[(&str, &str, bool)]) -> String {
    init_project(root).unwrap();
    let saved = apb_core::versioning::save_definition(root, "va", PLAYBOOK, None, true).unwrap();
    let scripts = root
        .join(".apb/playbooks/va")
        .join(&saved.version)
        .join("scripts");
    for (path, content, executable) in files {
        let dst = scripts.join(path);
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        fs::write(&dst, content).unwrap();
        set_mode(&dst, *executable);
    }
    saved.version
}

fn set_mode(path: &Path, executable: bool) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if executable { 0o755 } else { 0o644 };
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }
    #[cfg(not(unix))]
    let _ = (path, executable);
}

fn trust_digest(root: &Path, id: &str, version: &str) -> String {
    Registry::open(root)
        .unwrap()
        .load(id, Some(version))
        .unwrap()
        .trust_digest()
        .unwrap()
}

fn script(path: &str, content: &[u8]) -> apb_core::bundle::BundleScript {
    use base64::Engine as _;
    apb_core::bundle::BundleScript {
        path: path.to_string(),
        content_base64: base64::engine::general_purpose::STANDARD.encode(content),
        executable: false,
    }
}

fn bundle_with(scripts: Vec<apb_core::bundle::BundleScript>) -> PlaybookBundle {
    PlaybookBundle {
        origin: None,
        apb_bundle: 2,
        id: "va".to_string(),
        version: "1.0.0".to_string(),
        playbook: PLAYBOOK.to_string(),
        layout: None,
        scripts,
    }
}

#[test]
fn scripts_round_trip_with_content_mode_and_digest() {
    let _cfg = crate::common::config_sandbox();
    let a = tempfile::tempdir().unwrap();
    let version = seed_with_scripts(
        a.path(),
        &[
            ("check.sh", "#!/bin/sh\nexit 0\n", true),
            ("lib/data.json", "{\"n\": 1}\n", false),
        ],
    );
    let bundle = export_bundle(a.path(), "va", None).unwrap();
    let paths: Vec<&str> = bundle.scripts.iter().map(|s| s.path.as_str()).collect();
    assert_eq!(paths, ["check.sh", "lib/data.json"]);

    let back = PlaybookBundle::from_json(&bundle.to_json().unwrap()).unwrap();
    let b = tempfile::tempdir().unwrap();
    init_project(b.path()).unwrap();
    let assigned = import_bundle(b.path(), &back, true, None).unwrap().version;
    assert_eq!(assigned, version);

    let scripts = b
        .path()
        .join(".apb/playbooks/va")
        .join(&assigned)
        .join("scripts");
    assert_eq!(
        fs::read_to_string(scripts.join("check.sh")).unwrap(),
        "#!/bin/sh\nexit 0\n"
    );
    assert_eq!(
        fs::read_to_string(scripts.join("lib/data.json")).unwrap(),
        "{\"n\": 1}\n"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &str| fs::metadata(scripts.join(p)).unwrap().permissions().mode() & 0o111;
        assert_ne!(mode("check.sh"), 0, "the executable bit survives");
        assert_eq!(mode("lib/data.json"), 0, "a plain file stays plain");
    }
    assert_eq!(
        trust_digest(b.path(), "va", &assigned),
        trust_digest(a.path(), "va", &version),
        "the imported version is the same content the source version is"
    );
}

#[test]
fn an_imported_version_is_never_trusted_with_or_without_scripts() {
    let _cfg = crate::common::config_sandbox();
    let b = tempfile::tempdir().unwrap();
    init_project(b.path()).unwrap();
    let store = || apb_core::trust::TrustStore::load();

    let with_scripts = import_bundle(
        b.path(),
        &bundle_with(vec![script("x.sh", b"echo\n")]),
        true,
        None,
    )
    .unwrap()
    .version;
    assert!(
        !store().is_approved(&trust_digest(b.path(), "va", &with_scripts)),
        "imported scripts wait for an explicit approval"
    );

    let mut yaml_only = bundle_with(Vec::new());
    yaml_only.id = "vb".into();
    yaml_only.playbook = PLAYBOOK.replace("id: va", "id: vb");
    let plain = import_bundle(b.path(), &yaml_only, true, None)
        .unwrap()
        .version;
    assert!(
        !store().is_approved(&trust_digest(b.path(), "vb", &plain)),
        "a bundle from elsewhere is not vouched for by importing it"
    );

    let mut format_1 = yaml_only.clone();
    format_1.apb_bundle = 1;
    format_1.id = "vc".into();
    format_1.playbook = PLAYBOOK.replace("id: va", "id: vc");
    let old = import_bundle(b.path(), &format_1, true, None)
        .unwrap()
        .version;
    assert!(!store().is_approved(&trust_digest(b.path(), "vc", &old)));
}

/// The file names under `<id>/<version>/scripts` of project `root`.
fn script_names(root: &Path, version: &str) -> Vec<String> {
    let dir = root.join(".apb/playbooks/va").join(version).join("scripts");
    let mut names: Vec<String> = fs::read_dir(&dir)
        .map(|it| {
            it.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

#[test]
fn a_format_2_bundle_without_scripts_gives_a_version_without_scripts() {
    let _cfg = crate::common::config_sandbox();
    let b = tempfile::tempdir().unwrap();
    seed_with_scripts(b.path(), &[("local.sh", "echo local\n", true)]);
    let mut bundle = bundle_with(Vec::new());
    bundle.version = String::new();
    bundle.playbook = PLAYBOOK.replace("name: Valid Agent", "name: Imported");

    let saved = import_bundle(b.path(), &bundle, true, None).unwrap();
    assert!(!saved.unchanged);
    assert_eq!(
        script_names(b.path(), &saved.version),
        Vec::<String>::new(),
        "the current version's scripts must not ride along"
    );

    // The same YAML as the current version, but the bundle lists no
    // scripts while the current version has one: that is a change, not the
    // current version again.
    let c = tempfile::tempdir().unwrap();
    seed_with_scripts(c.path(), &[("local.sh", "echo local\n", true)]);
    let mut same_yaml = bundle_with(Vec::new());
    same_yaml.version = String::new();
    let again = import_bundle(c.path(), &same_yaml, true, None).unwrap();
    assert!(
        !again.unchanged,
        "differing scripts are not the same version"
    );
    assert_eq!(script_names(c.path(), &again.version), Vec::<String>::new());
}

#[test]
fn a_format_1_bundle_keeps_the_current_scripts_and_may_not_carry_any() {
    let _cfg = crate::common::config_sandbox();
    let b = tempfile::tempdir().unwrap();
    seed_with_scripts(b.path(), &[("local.sh", "echo local\n", true)]);
    let mut bundle = bundle_with(Vec::new());
    bundle.apb_bundle = 1;
    bundle.version = String::new();
    bundle.playbook = PLAYBOOK.replace("name: Valid Agent", "name: Imported");

    let saved = import_bundle(b.path(), &bundle, true, None).unwrap();
    assert!(!saved.unchanged);
    assert_eq!(script_names(b.path(), &saved.version), ["local.sh"]);

    let mut smuggled = bundle_with(vec![script("x.sh", b"echo\n")]);
    smuggled.apb_bundle = 1;
    smuggled.version = String::new();
    let err = import_bundle(b.path(), &smuggled, true, None).unwrap_err();
    assert!(matches!(err, BundleError::Format(_)), "got {err}");
}

#[test]
fn a_format_1_bundle_still_imports() {
    let _cfg = crate::common::config_sandbox();
    let b = tempfile::tempdir().unwrap();
    init_project(b.path()).unwrap();
    // A file written by an older apb: no `scripts` key at all.
    let json = serde_json::json!({
        "apb_bundle": 1,
        "id": "va",
        "version": "1.0.0",
        "playbook": PLAYBOOK,
    })
    .to_string();
    let bundle = PlaybookBundle::from_json(&json).unwrap();
    assert_eq!(
        import_bundle(b.path(), &bundle, true, None)
            .unwrap()
            .version,
        "1.0.0"
    );
    assert!(Registry::open(b.path()).unwrap().load("va", None).is_ok());
}

#[test]
fn import_rejects_every_unsafe_script_path_and_writes_nothing() {
    let _cfg = crate::common::config_sandbox();
    let b = tempfile::tempdir().unwrap();
    init_project(b.path()).unwrap();
    let cases: Vec<Vec<apb_core::bundle::BundleScript>> = vec![
        vec![script("/etc/passwd", b"x")],
        vec![script("../escape.sh", b"x")],
        vec![script("a/../../escape.sh", b"x")],
        vec![script("a//b.sh", b"x")],
        vec![script("", b"x")],
        vec![script("./a.sh", b"x")],
        vec![script("a\\b.sh", b"x")],
        vec![script("a.sh", b"x"), script("a.sh", b"y")],
        vec![script("a", b"x"), script("a/b.sh", b"y")],
        vec![script("run.sh", b"x"), script("RUN.sh", b"y")],
        vec![script("A", b"x"), script("a/b.sh", b"y")],
        vec![script("a\0b.sh", b"x")],
        vec![script(&"n".repeat(256), b"x")],
        vec![apb_core::bundle::BundleScript {
            path: "a.sh".into(),
            content_base64: "not base64 at all".into(),
            executable: false,
        }],
    ];
    for scripts in cases {
        let label = format!("{:?}", scripts.iter().map(|s| &s.path).collect::<Vec<_>>());
        let err = import_bundle(b.path(), &bundle_with(scripts), true, None).unwrap_err();
        assert!(
            matches!(err, BundleError::Scripts(_)),
            "{label}: expected a scripts error, got {err}"
        );
    }
    assert!(
        !b.path().join(".apb/playbooks/va").exists(),
        "a rejected bundle writes nothing"
    );
}

#[test]
fn import_rejects_scripts_over_the_tree_limits() {
    let _cfg = crate::common::config_sandbox();
    let b = tempfile::tempdir().unwrap();
    init_project(b.path()).unwrap();
    let limits = apb_core::content::TreeLimits::default();

    let too_many: Vec<_> = (0..=limits.max_files)
        .map(|i| script(&format!("f{i}.sh"), b"x"))
        .collect();
    // The oversized payloads are built as base64 text directly (`AAAA` is
    // three zero bytes): the import refuses them from their declared size,
    // before decoding anything.
    let named = |path: String, bytes: u64| apb_core::bundle::BundleScript {
        path,
        content_base64: "AAAA".repeat(bytes.div_ceil(3) as usize),
        executable: false,
    };
    let big = vec![named("big.bin".into(), limits.max_file_bytes + 1)];
    // Every file is within the per-file limit, together they are not.
    let per_file = limits.max_file_bytes / 3 * 3;
    let over_total: Vec<_> = (0..=limits.max_total_bytes / per_file)
        .map(|i| named(format!("part{i}.bin"), per_file))
        .collect();
    for (scripts, expected) in [
        (too_many, "entries"),
        (big, "per-file limit"),
        (over_total, "total limit"),
    ] {
        let err = import_bundle(b.path(), &bundle_with(scripts), true, None).unwrap_err();
        assert!(
            matches!(err, BundleError::Scripts(_)) && err.to_string().contains(expected),
            "expected `{expected}`, got {err}"
        );
    }
    assert!(!b.path().join(".apb/playbooks/va").exists());
}

#[test]
fn export_refuses_what_a_file_list_cannot_carry() {
    let _cfg = crate::common::config_sandbox();
    let limits = apb_core::content::TreeLimits::default();
    let big = "x".repeat(limits.max_file_bytes as usize + 1);
    let over_limit = tempfile::tempdir().unwrap();
    seed_with_scripts(over_limit.path(), &[("big.txt", &big, false)]);
    let empty_dir = tempfile::tempdir().unwrap();
    let v = seed_with_scripts(empty_dir.path(), &[("a.sh", "x", false)]);
    fs::create_dir_all(
        empty_dir
            .path()
            .join(".apb/playbooks/va")
            .join(&v)
            .join("scripts/empty"),
    )
    .unwrap();
    let mut roots = vec![over_limit, empty_dir];
    #[cfg(unix)]
    {
        let link = tempfile::tempdir().unwrap();
        let v = seed_with_scripts(link.path(), &[("a.sh", "x", false)]);
        std::os::unix::fs::symlink(
            "a.sh",
            link.path()
                .join(".apb/playbooks/va")
                .join(&v)
                .join("scripts/b.sh"),
        )
        .unwrap();
        roots.push(link);
    }
    for root in &roots {
        let err = export_bundle(root.path(), "va", None).unwrap_err();
        assert!(matches!(err, BundleError::Scripts(_)), "got {err}");
    }
}

#[test]
fn an_export_carries_the_exporters_origin() {
    let _cfg = crate::common::config_sandbox();
    let a = tempfile::tempdir().unwrap();
    seed(a.path());
    let bundle = export_bundle(a.path(), "va", None).unwrap();
    let origin = bundle.clone().origin.expect("an export records its origin");
    assert_eq!(origin.scope, "project");
    // The recorded digest is the one the importer computes for the version
    // it writes, even when the source YAML was written by hand.
    let b = tempfile::tempdir().unwrap();
    init_project(b.path()).unwrap();
    let version = import_bundle(b.path(), &bundle, true, None)
        .unwrap()
        .version;
    assert_eq!(origin.digest, trust_digest(b.path(), "va", &version));
    let back = PlaybookBundle::from_json(
        &export_bundle(a.path(), "va", None)
            .unwrap()
            .to_json()
            .unwrap(),
    )
    .unwrap();
    assert!(back.origin.is_some(), "the origin survives the file");
}

#[test]
fn an_import_records_where_it_came_from() {
    let _cfg = crate::common::config_sandbox();
    let b = tempfile::tempdir().unwrap();
    init_project(b.path()).unwrap();
    let bundle = bundle_with(vec![script("x.sh", b"echo hi\n")]);
    let raw = bundle.to_json().unwrap();
    let source = apb_core::bundle::ImportSource {
        raw: raw.as_bytes(),
        file_name: Some("/home/someone/Downloads/va.apb.json"),
    };
    let version = import_bundle(b.path(), &bundle, true, Some(source))
        .unwrap()
        .version;

    let provenance =
        apb_core::versioning::read_provenance_in(&b.path().join(".apb/playbooks/va"), &version)
            .unwrap();
    assert_eq!(provenance.created_by, "import");
    let imported = provenance.imported.expect("import provenance");
    assert_eq!(imported.file_name.as_deref(), Some("va.apb.json"));
    assert_eq!(
        imported.bundle_digest,
        apb_core::content::sha256_hex(raw.as_bytes())
    );
    assert_eq!(
        (
            imported.source_id.as_str(),
            imported.source_version.as_str()
        ),
        ("va", "1.0.0")
    );
    assert_eq!(imported.scripts.len(), 1);
    assert_eq!(imported.scripts[0].path, "x.sh");
    assert_eq!(
        imported.scripts[0].sha256,
        apb_core::content::sha256_hex(b"echo hi\n")
    );
    assert_eq!(imported.digest, trust_digest(b.path(), "va", &version));
}

#[test]
fn a_preview_reports_the_definition_and_script_changes_without_writing() {
    let _cfg = crate::common::config_sandbox();
    let b = tempfile::tempdir().unwrap();
    init_project(b.path()).unwrap();
    let first = bundle_with(vec![script("a.sh", b"one\n"), script("b.sh", b"two\n")]);
    let raw = first.to_json().unwrap();

    let fresh = apb_core::bundle::preview(b.path(), &first, raw.as_bytes()).unwrap();
    assert!(fresh.new_playbook && !fresh.unchanged && fresh.needs_script_approval);
    assert!(fresh.definition.is_none());
    assert_eq!(fresh.scripts.added, vec!["a.sh", "b.sh"]);
    assert_eq!(
        fresh.bundle_digest,
        apb_core::content::sha256_hex(raw.as_bytes())
    );
    assert!(
        !b.path().join(".apb/playbooks/va").exists(),
        "a preview writes nothing"
    );

    import_bundle(b.path(), &first, true, None).unwrap();
    let same = apb_core::bundle::preview(b.path(), &first, raw.as_bytes()).unwrap();
    assert!(same.unchanged && !same.needs_script_approval);

    let mut next = bundle_with(vec![script("a.sh", b"changed\n"), script("c.sh", b"new\n")]);
    next.version = "1.1.0".to_string();
    next.playbook = PLAYBOOK.replace("prompt: \"do\"", "prompt: \"do more\"");
    let changed = apb_core::bundle::preview(b.path(), &next, b"raw").unwrap();
    assert!(!changed.new_playbook && !changed.unchanged && !changed.version_taken);
    assert_eq!(changed.definition.unwrap().nodes_changed, vec!["w"]);
    assert_eq!(changed.scripts.added, vec!["c.sh"]);
    assert_eq!(changed.scripts.changed, vec!["a.sh"]);
    assert_eq!(changed.scripts.removed, vec!["b.sh"]);
    assert!(changed.errors.is_empty());

    next.version = "1.0.0".to_string();
    assert!(
        apb_core::bundle::preview(b.path(), &next, b"raw")
            .unwrap()
            .version_taken
    );

    // The same content under a new version is a new version, as the import
    // writes it.
    let mut renumbered = first.clone();
    renumbered.version = "2.0.0".to_string();
    let preview = apb_core::bundle::preview(b.path(), &renumbered, b"raw").unwrap();
    assert!(!preview.unchanged && !preview.version_taken);
    assert!(
        !import_bundle(b.path(), &renumbered, false, None)
            .unwrap()
            .unchanged
    );

    // A bundle whose YAML does not parse is listed, not refused.
    let mut broken = first.clone();
    broken.version = "3.0.0".to_string();
    broken.playbook = "nodes: [".to_string();
    let preview = apb_core::bundle::preview(b.path(), &broken, b"raw").unwrap();
    assert!(preview.definition.is_none());
    assert_eq!(preview.errors[0].code, "schema");
}

#[test]
fn a_save_on_top_of_an_unapproved_import_still_needs_the_approval() {
    use apb_core::versioning::approval::{ApproveError, approve_version, import_pending};
    let _cfg = crate::common::config_sandbox();
    let b = tempfile::tempdir().unwrap();
    init_project(b.path()).unwrap();
    import_bundle(
        b.path(),
        &bundle_with(vec![script("x.sh", b"echo\n")]),
        true,
        None,
    )
    .unwrap();
    let edited = PLAYBOOK.replace("prompt: \"do\"", "prompt: \"do more\"");
    let saved = apb_core::versioning::save_definition(b.path(), "va", &edited, None, true).unwrap();
    assert!(!saved.unchanged);

    let def_parent = b.path().join(".apb");
    let dir = def_parent.join("playbooks/va");
    let digest = trust_digest(b.path(), "va", &saved.version);
    let trust = apb_core::trust::TrustStore::load();
    assert!(
        !trust.is_approved(&digest),
        "the save does not vouch for the scripts"
    );
    assert!(import_pending(&dir, &saved.version, &digest, &trust));
    let kind = apb_core::versioning::approval::Approver::Person;
    assert!(matches!(
        approve_version(&def_parent, "va", None, None, kind),
        Err(ApproveError::DigestRequired { .. })
    ));

    // Once approved by digest, a further save carries the approval along.
    approve_version(&def_parent, "va", None, Some(&digest), kind).unwrap();
    let again = PLAYBOOK.replace("prompt: \"do\"", "prompt: \"do it all\"");
    let next = apb_core::versioning::save_definition(b.path(), "va", &again, None, true).unwrap();
    let next_digest = trust_digest(b.path(), "va", &next.version);
    let trust = apb_core::trust::TrustStore::load();
    assert!(trust.is_approved(&next_digest));
    assert!(!import_pending(&dir, &next.version, &next_digest, &trust));
}

#[test]
fn an_approval_lists_the_scripts_as_they_are_now() {
    use apb_core::versioning::approval::{ApproveError, approve_version};
    let _cfg = crate::common::config_sandbox();
    let b = tempfile::tempdir().unwrap();
    init_project(b.path()).unwrap();
    let version = import_bundle(
        b.path(),
        &bundle_with(vec![script("x.sh", b"echo\n")]),
        true,
        None,
    )
    .unwrap()
    .version;
    let scripts_dir = b
        .path()
        .join(".apb/playbooks/va")
        .join(&version)
        .join("scripts");
    fs::write(scripts_dir.join("x.sh"), "echo changed\n").unwrap();
    fs::write(scripts_dir.join("y.sh"), "echo added\n").unwrap();

    let kind = apb_core::versioning::approval::Approver::Person;
    match approve_version(&b.path().join(".apb"), "va", None, None, kind).unwrap_err() {
        ApproveError::DigestRequired { scripts, .. } => {
            let paths: Vec<&str> = scripts.iter().map(|s| s.path.as_str()).collect();
            assert_eq!(paths, vec!["x.sh", "y.sh"]);
            assert_eq!(
                scripts[0].sha256,
                apb_core::content::sha256_hex(b"echo changed\n")
            );
        }
        other => panic!("expected DigestRequired, got {other}"),
    }
}

#[test]
fn an_imported_version_with_scripts_is_approved_only_by_its_exact_digest() {
    use apb_core::versioning::approval::{ApproveError, approve_version, import_pending};
    let _cfg = crate::common::config_sandbox();
    let b = tempfile::tempdir().unwrap();
    init_project(b.path()).unwrap();
    let version = import_bundle(
        b.path(),
        &bundle_with(vec![script("x.sh", b"echo\n")]),
        true,
        None,
    )
    .unwrap()
    .version;
    let def_parent = b.path().join(".apb");
    let dir = def_parent.join("playbooks/va");
    let digest = trust_digest(b.path(), "va", &version);
    let pending = || {
        import_pending(
            &dir,
            &version,
            &trust_digest(b.path(), "va", &version),
            &apb_core::trust::TrustStore::load(),
        )
    };
    assert!(pending());

    let kind = apb_core::versioning::approval::Approver::Person;
    match approve_version(&def_parent, "va", None, None, kind).unwrap_err() {
        ApproveError::DigestRequired {
            digest: named,
            scripts,
        } => {
            assert_eq!(named, digest);
            assert_eq!(scripts.len(), 1);
        }
        other => panic!("expected DigestRequired, got {other}"),
    }
    assert!(matches!(
        approve_version(&def_parent, "va", None, Some("sha256:00"), kind),
        Err(ApproveError::DigestMismatch { .. })
    ));
    assert!(pending(), "a refused approval records nothing");

    let approved = approve_version(&def_parent, "va", None, Some(&digest), kind).unwrap();
    assert_eq!(approved.digest, digest);
    assert!(!pending());

    fs::write(dir.join(&version).join("scripts/x.sh"), "echo changed\n").unwrap();
    assert!(
        pending(),
        "a script changed after the approval needs a new one"
    );
}

/// A format-1 bundle keeps the current scripts: over an imported version
/// nobody approved, the preview says the new version needs the approval
/// by digest too.
#[test]
fn a_format_1_preview_over_an_unapproved_import_needs_the_approval() {
    let _cfg = crate::common::config_sandbox();
    let b = tempfile::tempdir().unwrap();
    init_project(b.path()).unwrap();
    import_bundle(
        b.path(),
        &bundle_with(vec![script("x.sh", b"echo\n")]),
        true,
        None,
    )
    .unwrap();
    let old_format = PlaybookBundle {
        apb_bundle: 1,
        version: String::new(),
        playbook: PLAYBOOK.replace("prompt: \"do\"", "prompt: \"do more\""),
        ..bundle_with(Vec::new())
    };
    let preview = apb_core::bundle::preview(b.path(), &old_format, b"raw").unwrap();
    assert!(preview.needs_script_approval);
}

/// The derived diagram (`playbook.mmd`, people-in-the-loop D6) never leaves
/// with an export: a bundle carries the YAML, the layout and the scripts,
/// and the diagram is derived again on the far side by the import.
#[test]
fn an_export_carries_no_diagram() {
    let _cfg = crate::common::config_sandbox();
    let a = tempfile::tempdir().unwrap();
    seed(a.path());
    // The exported-from version carries a diagram, current or not.
    let version_dir = a.path().join(".apb/playbooks/va/1.0.0");
    let yaml = fs::read_to_string(version_dir.join("playbook.yaml")).unwrap();
    apb_core::diagram::write_beside(&version_dir, &yaml).unwrap();
    assert_eq!(
        apb_core::diagram::state_of(&version_dir),
        apb_core::diagram::DiagramState::Current
    );

    let bundle = export_bundle(a.path(), "va", None).unwrap();
    let json = bundle.to_json().unwrap();
    assert!(
        !json.contains("playbook.mmd"),
        "an export must not carry the diagram: {json}"
    );
    assert!(
        !json.contains("apb-diagram"),
        "an export must not carry diagram text: {json}"
    );

    // And the import of the bundle writes a diagram of its own.
    let b = tempfile::tempdir().unwrap();
    init_project(b.path()).unwrap();
    let assigned = import_bundle(b.path(), &bundle, true, None)
        .unwrap()
        .version;
    let imported = b
        .path()
        .join(".apb/playbooks/va")
        .join(&assigned)
        .join("playbook.mmd");
    assert!(
        imported.is_file(),
        "the imported version must carry a derived diagram"
    );
}

// --- playbook-scope D3: scripts in an update --------------------------------

const GATE: &str = "schema: 2\nid: gate\nname: Gate\nversion: 1.0.0\nnodes:\n  - { id: start, type: start }\n  - { id: check, type: script, script: scripts/check.sh, runner: sh }\n  - { id: done, type: finish, outcome: success }\nedges:\n  - { from: start, to: check }\n  - { from: check, to: done }\n";

/// A project holding `gate` 1.0.0, saved through apb, with `files`
/// (path, content) written into its `scripts/`.
fn seed_gate(root: &Path, files: &[(&str, &str)]) {
    init_project(root).unwrap();
    apb_core::versioning::save_definition(root, "gate", GATE, None, true).unwrap();
    let scripts = root.join(".apb/playbooks/gate/1.0.0/scripts");
    for (path, content) in files {
        let dst = scripts.join(path);
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        fs::write(&dst, content).unwrap();
    }
}

fn update(
    root: &Path,
    yaml: &str,
    base: &str,
    scripts: Vec<apb_core::bundle::BundleScript>,
    via: apb_core::versioning::UpdateVia,
) -> Result<apb_core::versioning::Saved, BundleError> {
    apb_core::bundle::update_with_scripts(
        &apb_core::versioning::PlaybookStore::project(root),
        "gate",
        yaml,
        base,
        scripts,
        via,
    )
}

fn mcp() -> apb_core::versioning::UpdateVia {
    apb_core::versioning::UpdateVia::Mcp
}

fn agent() -> apb_core::launch::floor::SaveChannel {
    apb_core::launch::floor::SaveChannel::Agent
}

fn gate_sidecar(root: &Path, version: &str) -> apb_core::versioning::VersionProvenance {
    apb_core::versioning::read_provenance_in(&root.join(".apb/playbooks/gate"), version).unwrap()
}

fn gate_files(root: &Path, version: &str) -> Vec<String> {
    let dir = root
        .join(".apb/playbooks/gate")
        .join(version)
        .join("scripts");
    let (files, _) =
        apb_core::content::read_tree_files(&dir, &apb_core::content::TreeLimits::default())
            .unwrap();
    files.into_iter().map(|f| f.rel).collect()
}

#[test]
fn an_update_with_scripts_holds_exactly_the_given_tree() {
    let _cfg = crate::common::config_sandbox();
    let dir = tempfile::tempdir().unwrap();
    seed_gate(dir.path(), &[("a.sh", "echo a\n"), ("b.sh", "echo b\n")]);
    let saved = update(
        dir.path(),
        GATE,
        "1.0.0",
        vec![script("check.sh", b"exit 0\n")],
        mcp(),
    )
    .unwrap();
    assert_eq!(saved.version, "1.1.0");
    assert_eq!(gate_files(dir.path(), "1.1.0"), ["check.sh"]);
}

#[test]
fn an_update_entry_path_is_relative_to_scripts() {
    let _cfg = crate::common::config_sandbox();
    let dir = tempfile::tempdir().unwrap();
    seed_gate(dir.path(), &[]);
    let saved = update(
        dir.path(),
        GATE,
        "1.0.0",
        vec![script("check.sh", b"exit 0\n")],
        mcp(),
    )
    .unwrap();
    let vdir = dir.path().join(".apb/playbooks/gate").join(&saved.version);
    assert!(vdir.join("scripts/check.sh").is_file());
    let loaded = Registry::open(dir.path())
        .unwrap()
        .load("gate", Some(&saved.version))
        .unwrap();
    let issues = apb_core::preflight::missing_references(
        dir.path(),
        apb_core::profile_store::PlaybookOrigin::Project,
        &vdir,
        &loaded.playbook,
    );
    assert!(!issues.iter().any(|i| i.code == "V92"), "{issues:?}");
}

#[test]
fn an_update_with_scripts_is_recorded_as_an_assembled_import() {
    let _cfg = crate::common::config_sandbox();
    let dir = tempfile::tempdir().unwrap();
    seed_gate(dir.path(), &[]);
    let scripts = vec![script("check.sh", b"exit 0\n")];
    let saved = update(dir.path(), GATE, "1.0.0", scripts.clone(), mcp()).unwrap();
    let sidecar = gate_sidecar(dir.path(), &saved.version);
    assert_eq!(sidecar.created_by, "import");
    let imported = sidecar.imported.unwrap();
    assert_eq!(imported.file_name, None);
    assert_eq!(imported.source, None);
    assert_eq!(imported.source_id, "gate");
    assert_eq!(imported.source_version, "");
    let assembled = PlaybookBundle {
        apb_bundle: 2,
        id: "gate".to_string(),
        version: String::new(),
        playbook: GATE.to_string(),
        layout: None,
        scripts,
        origin: None,
    };
    assert_eq!(imported.bundle_digest, assembled.digest(None).unwrap());
    assert_eq!(imported.scripts.len(), 1);
    assert_eq!(imported.scripts[0].path, "check.sh");
    assert_eq!(
        imported.digest,
        trust_digest(dir.path(), "gate", &saved.version)
    );
    let update = imported.update.unwrap();
    assert_eq!(update.by, "mcp");
    assert_eq!(update.base_version, "1.0.0");
}

#[test]
fn an_update_with_scripts_is_written_on_its_base() {
    let _cfg = crate::common::config_sandbox();
    let dir = tempfile::tempdir().unwrap();
    seed_gate(dir.path(), &[]);
    let pb = dir.path().join(".apb/playbooks/gate");
    fs::create_dir_all(pb.join("layouts")).unwrap();
    fs::write(pb.join("layouts/1.0.0.yaml"), "nodes: {}\n").unwrap();
    // `current` moves to 1.1.0 after the update read 1.0.0.
    apb_core::versioning::save_definition(
        dir.path(),
        "gate",
        &GATE.replace("name: Gate", "name: Moved"),
        None,
        true,
    )
    .unwrap();
    fs::write(pb.join("layouts/1.1.0.yaml"), "nodes: { moved: {} }\n").unwrap();
    let err = update(
        dir.path(),
        &GATE.replace("name: Gate", "name: Repaired"),
        "1.0.0",
        vec![script("check.sh", b"exit 0\n")],
        mcp(),
    )
    .unwrap_err();
    assert!(
        matches!(
            &err,
            BundleError::Versioning(VersioningError::CurrentMoved { kept, .. }) if kept == "1.2.0"
        ),
        "{err}"
    );
    assert_eq!(
        fs::read_to_string(pb.join("current")).unwrap().trim(),
        "1.1.0"
    );
    assert_eq!(
        fs::read_to_string(pb.join("layouts/1.2.0.yaml")).unwrap(),
        "nodes: {}\n"
    );
    let update = gate_sidecar(dir.path(), "1.2.0")
        .imported
        .unwrap()
        .update
        .unwrap();
    assert_eq!(update.base_version, "1.0.0");
}

/// The version of `gate` an update with a changed script wrote, its trust
/// digest now and the definition parent of the project at `root`.
fn scripted_update(root: &Path) -> (String, String, std::path::PathBuf) {
    seed_gate(root, &[]);
    let saved = update(
        root,
        GATE,
        "1.0.0",
        vec![script("check.sh", b"exit 0\n")],
        mcp(),
    )
    .unwrap();
    let digest = trust_digest(root, "gate", &saved.version);
    (saved.version, digest, root.join(".apb"))
}

/// Whether the run gate's rule holds `version` of `gate` under `parent`.
fn gate_waits(parent: &Path, version: &str, digest: &str) -> bool {
    apb_core::versioning::approval::pending_import(
        &parent.join("playbooks/gate"),
        version,
        digest,
        &apb_core::trust::TrustStore::load(),
    )
    .is_some()
}

/// By default only a person approves scripts an update wrote: an agent is
/// refused with the version, the digest and the scripts, named digest or
/// not, and nothing is recorded; a person names the digest and is recorded
/// as the person.
#[test]
fn an_update_with_scripts_waits_for_a_persons_approval_of_its_digest() {
    use apb_core::policy_file::AgentScriptApproval;
    use apb_core::versioning::approval::{ApproveError, Approver, approve_version};
    let _cfg = crate::common::config_sandbox();
    let dir = tempfile::tempdir().unwrap();
    let (version, digest, parent) = scripted_update(dir.path());
    assert!(gate_waits(&parent, &version, &digest));
    // What a person's typed confirmation shows: the scripts of this version
    // only, never of a version without scripts an update wrote.
    let shown = apb_core::versioning::approval::scripts_to_approve(&parent, "gate", None)
        .unwrap()
        .expect("the current version holds such scripts");
    assert_eq!(
        (shown.version.as_str(), shown.digest.as_str()),
        (version.as_str(), digest.as_str())
    );
    assert_eq!(shown.scripts[0].path, "check.sh");
    assert!(
        apb_core::versioning::approval::scripts_to_approve(&parent, "gate", Some("1.0.0"))
            .unwrap()
            .is_none()
    );

    let agent = Approver::Agent(AgentScriptApproval::Deny);
    for named in [None, Some(digest.as_str())] {
        match approve_version(&parent, "gate", Some(&version), named, agent).unwrap_err() {
            ApproveError::PersonRequired {
                version: v,
                digest: d,
                scripts,
            } => {
                assert_eq!(
                    (v.as_str(), d.as_str()),
                    (version.as_str(), digest.as_str())
                );
                assert_eq!(scripts[0].path, "check.sh");
            }
            other => panic!("not person_required: {other}"),
        }
    }
    assert!(
        gate_waits(&parent, &version, &digest),
        "a refusal records nothing"
    );

    let person = Approver::Person;
    match approve_version(&parent, "gate", Some(&version), None, person).unwrap_err() {
        ApproveError::DigestRequired { digest: named, .. } => assert_eq!(named, digest),
        other => panic!("not digest_required: {other}"),
    }
    approve_version(&parent, "gate", Some(&version), Some(&digest), person).unwrap();
    assert!(!gate_waits(&parent, &version, &digest));
    assert_eq!(
        apb_core::trust::TrustStore::load().origin(&digest),
        Some(apb_core::trust::OriginKind::LocallyApproved)
    );
}

/// Where the machine allows it, an agent approves such scripts by naming
/// their digest, and the approval is recorded as the agent's.
#[test]
fn an_agent_approves_scripts_only_where_allowed_and_as_itself() {
    use apb_core::policy_file::AgentScriptApproval;
    use apb_core::versioning::approval::{ApproveError, Approver, approve_version};
    let _cfg = crate::common::config_sandbox();
    let dir = tempfile::tempdir().unwrap();
    let (version, digest, parent) = scripted_update(dir.path());
    let agent = Approver::Agent(AgentScriptApproval::Allow);
    assert!(matches!(
        approve_version(&parent, "gate", Some(&version), None, agent),
        Err(ApproveError::DigestRequired { .. })
    ));
    approve_version(&parent, "gate", Some(&version), Some(&digest), agent).unwrap();
    assert!(!gate_waits(&parent, &version, &digest));
    assert_eq!(
        apb_core::trust::TrustStore::load().origin(&digest),
        Some(apb_core::trust::OriginKind::AgentGenerated)
    );
}

/// The rule decides who may record an approval, never whether a recorded
/// one counts: an agent's approval recorded before it (as apb 1.1.0 before
/// this rule recorded one) still lets the version run.
#[test]
fn an_approval_recorded_before_the_rule_keeps_its_effect() {
    let _cfg = crate::common::config_sandbox();
    let dir = tempfile::tempdir().unwrap();
    let (version, digest, parent) = scripted_update(dir.path());
    apb_core::trust::TrustStore::load()
        .approve(&digest, "gate", apb_core::trust::OriginKind::AgentGenerated)
        .unwrap();
    assert!(!gate_waits(&parent, &version, &digest));
}

/// An import's scripts follow the same rule as an update's: an agent is
/// refused, and a person approves them by their digest.
#[test]
fn an_imported_version_with_scripts_is_a_persons_to_approve() {
    use apb_core::policy_file::AgentScriptApproval;
    use apb_core::versioning::approval::{ApproveError, Approver, approve_version};
    let _cfg = crate::common::config_sandbox();
    let b = tempfile::tempdir().unwrap();
    init_project(b.path()).unwrap();
    let version = import_bundle(
        b.path(),
        &bundle_with(vec![script("x.sh", b"echo\n")]),
        true,
        None,
    )
    .unwrap()
    .version;
    let parent = b.path().join(".apb");
    let digest = trust_digest(b.path(), "va", &version);
    let agent = Approver::Agent(AgentScriptApproval::Deny);
    assert!(matches!(
        approve_version(&parent, "va", None, Some(&digest), agent),
        Err(ApproveError::PersonRequired { .. })
    ));
    assert!(!apb_core::trust::TrustStore::load().is_approved(&digest));
    approve_version(&parent, "va", None, Some(&digest), Approver::Person).unwrap();
    assert!(apb_core::trust::TrustStore::load().is_approved(&digest));
}

/// A record that cannot be told holds the version as if it listed scripts
/// (fail closed): a sidecar that does not parse, or one that reads
/// `created_by: import` without its import record, keeps the run gate
/// refusing the version, an agent is refused as for any such version with
/// the scripts as they are now, and a save on top of it is refused, since
/// the new version could carry no record. A sidecar that never named an
/// import keeps today's behaviour, and a person still approves the version
/// by its digest, after which a save on top of it goes through.
#[test]
fn an_import_record_that_cannot_be_told_holds_the_version() {
    use apb_core::policy_file::AgentScriptApproval;
    use apb_core::versioning::approval::{ApproveError, Approver, approve_version};
    let _cfg = crate::common::config_sandbox();
    let dir = tempfile::tempdir().unwrap();
    let (version, digest, parent) = scripted_update(dir.path());
    let pb = parent.join("playbooks/gate");
    let sidecar = pb.join("meta").join(format!("{version}.yaml"));
    let renamed = GATE.replace("name: Gate", "name: Renamed");
    let save = || {
        apb_core::versioning::save_definition_by(dir.path(), "gate", &renamed, None, true, agent())
    };
    let agent_deny = Approver::Agent(AgentScriptApproval::Deny);
    for (what, text) in [
        ("a sidecar that does not parse", "created_by: [\n"),
        ("an import without its record", "created_by: import\n"),
    ] {
        fs::write(&sidecar, text).unwrap();
        assert!(gate_waits(&parent, &version, &digest), "{what}");
        match approve_version(&parent, "gate", Some(&version), Some(&digest), agent_deny)
            .unwrap_err()
        {
            ApproveError::PersonRequired { scripts, .. } => {
                assert_eq!(scripts[0].path, "check.sh", "{what}")
            }
            other => panic!("{what}: not person_required: {other}"),
        }
        let err = save().unwrap_err();
        assert!(
            matches!(&err, VersioningError::Conflict(m) if m.contains("does not read")),
            "{what}: {err}"
        );
        assert!(!pb.join("1.2.0").exists(), "{what}: nothing was written");
    }

    fs::write(&sidecar, "created_by: user\n").unwrap();
    assert!(
        !gate_waits(&parent, &version, &digest),
        "a sidecar that never named an import"
    );

    fs::write(&sidecar, "created_by: [\n").unwrap();
    approve_version(
        &parent,
        "gate",
        Some(&version),
        Some(&digest),
        Approver::Person,
    )
    .unwrap();
    assert!(!gate_waits(&parent, &version, &digest));
    let saved = save().unwrap();
    assert_eq!(saved.version, "1.2.0");
    assert!(gate_sidecar(dir.path(), "1.2.0").imported.is_none());
}

#[test]
fn an_update_with_unsafe_scripts_writes_nothing() {
    let _cfg = crate::common::config_sandbox();
    let dir = tempfile::tempdir().unwrap();
    seed_gate(dir.path(), &[]);
    let cases: [(&str, Vec<apb_core::bundle::BundleScript>); 3] = [
        ("a path outside scripts", vec![script("../escape.sh", b"x")]),
        (
            "a case-folded collision",
            vec![script("A.sh", b"x"), script("a.sh", b"y")],
        ),
        (
            "a file used as a directory",
            vec![script("a", b"x"), script("a/b", b"y")],
        ),
    ];
    for (what, scripts) in cases {
        let err = update(dir.path(), GATE, "1.0.0", scripts, mcp()).unwrap_err();
        assert!(matches!(err, BundleError::Scripts(_)), "{what}: {err}");
        let pb = dir.path().join(".apb/playbooks/gate");
        assert!(!pb.join("1.1.0").exists(), "{what}");
        assert!(!pb.join("meta/1.1.0.yaml").exists(), "{what}");
    }
}

#[test]
fn an_update_with_the_current_scripts_is_unchanged() {
    let _cfg = crate::common::config_sandbox();
    let dir = tempfile::tempdir().unwrap();
    seed_gate(dir.path(), &[("check.sh", "exit 0\n")]);
    let saved = update(
        dir.path(),
        GATE,
        "1.0.0",
        vec![script("check.sh", b"exit 0\n")],
        mcp(),
    )
    .unwrap();
    assert!(saved.unchanged);
    assert_eq!(saved.version, "1.0.0");
    assert!(!dir.path().join(".apb/playbooks/gate/1.1.0").exists());
}

#[test]
fn a_yaml_save_on_an_unapproved_script_update_keeps_its_record() {
    let _cfg = crate::common::config_sandbox();
    let dir = tempfile::tempdir().unwrap();
    seed_gate(dir.path(), &[]);
    update(
        dir.path(),
        GATE,
        "1.0.0",
        vec![script("check.sh", b"exit 0\n")],
        mcp(),
    )
    .unwrap();
    let saved = apb_core::versioning::save_definition_by(
        dir.path(),
        "gate",
        &GATE.replace("name: Gate", "name: Renamed"),
        None,
        true,
        agent(),
    )
    .unwrap();
    assert_eq!(saved.version, "1.2.0");
    let imported = gate_sidecar(dir.path(), "1.2.0").imported.unwrap();
    assert_eq!(imported.scripts.len(), 1);
    let digest = trust_digest(dir.path(), "gate", "1.2.0");
    assert!(
        apb_core::versioning::approval::pending_import(
            &dir.path().join(".apb/playbooks/gate"),
            "1.2.0",
            &digest,
            &apb_core::trust::TrustStore::load(),
        )
        .is_some()
    );
}

#[test]
fn an_update_records_its_channel_never_a_person() {
    let _cfg = crate::common::config_sandbox();
    let dir = tempfile::tempdir().unwrap();
    seed_gate(dir.path(), &[]);
    let saved = update(
        dir.path(),
        GATE,
        "1.0.0",
        vec![script("check.sh", b"exit 0\n")],
        apb_core::versioning::UpdateVia::Terminal,
    )
    .unwrap();
    let update = gate_sidecar(dir.path(), &saved.version)
        .imported
        .unwrap()
        .update
        .unwrap();
    assert_eq!(update.by, "terminal");
}
