use assert_cmd::Command;
use predicates::prelude::*;
use std::fs;

const VALID: &str = include_str!("../../../apb-core/tests/fixtures/valid.yaml");

fn playbook() -> Command {
    crate::common::apb()
}

fn seeded_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    playbook()
        .arg("init")
        .current_dir(dir.path())
        .assert()
        .success();
    let vdir = dir.path().join(".apb/playbooks/implement-task/1.0.0");
    fs::create_dir_all(&vdir).unwrap();
    fs::write(vdir.join("playbook.yaml"), VALID).unwrap();
    fs::write(
        dir.path().join(".apb/playbooks/implement-task/current"),
        "1.0.0",
    )
    .unwrap();
    // valid.yaml references the architect profile - it must exist in the project.
    seed_architect(dir.path());
    // ... and so must the `lint` node's script (V92).
    fs::create_dir_all(vdir.join("scripts")).unwrap();
    fs::write(vdir.join("scripts/node-lint.sh"), "true\n").unwrap();
    dir
}

/// Seeds a complete architect profile (profile.yaml + SOUL.md) so it
/// actually RESOLVES, rather than merely existing as a directory.
fn seed_architect(root: &std::path::Path) {
    let pdir = root.join(".apb/profiles/architect");
    fs::create_dir_all(&pdir).unwrap();
    fs::write(
        pdir.join("profile.yaml"),
        "name: architect\ndescription: test\nexecutor:\n  agent: claude\n  model: haiku\n",
    )
    .unwrap();
    fs::write(pdir.join("SOUL.md"), "").unwrap();
}

/// The bundle digest `apb import --preview` prints for `bundle` (what
/// `--accept` must name).
fn previewed_digest(
    bundle: &std::path::Path,
    dst: &std::path::Path,
    cfg: &std::path::Path,
) -> String {
    let out = playbook()
        .args(["import", "--preview"])
        .arg(bundle)
        .env("APB_CONFIG_DIR", cfg)
        .current_dir(dst)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("bundle digest: "))
        .expect("the preview prints the bundle digest")
        .trim()
        .to_string()
}

/// A project with the architect profile, ready to import the fixture.
fn import_target() -> (tempfile::TempDir, tempfile::TempDir) {
    let dst = tempfile::tempdir().unwrap();
    let cfg = tempfile::tempdir().unwrap();
    playbook()
        .arg("init")
        .env("APB_CONFIG_DIR", cfg.path())
        .current_dir(dst.path())
        .assert()
        .success();
    seed_architect(dst.path());
    (dst, cfg)
}

fn exported(src: &tempfile::TempDir) -> std::path::PathBuf {
    let bundle_path = src.path().join("bundle.json");
    playbook()
        .args(["export", "implement-task", "--out"])
        .arg(&bundle_path)
        .current_dir(src.path())
        .assert()
        .success();
    bundle_path
}

/// Without a terminal and without --accept, an import prints the preview
/// and exits 3 without writing; an --accept that names another digest is
/// refused (2) without writing; the previewed digest imports.
#[test]
fn import_without_a_terminal_needs_the_previewed_digest() {
    let src = seeded_dir();
    let bundle = exported(&src);
    let (dst, cfg) = import_target();
    let pdir = dst.path().join(".apb/playbooks/implement-task");

    playbook()
        .arg("import")
        .arg(&bundle)
        .env("APB_CONFIG_DIR", cfg.path())
        .current_dir(dst.path())
        .assert()
        .code(3)
        .stdout(predicate::str::contains("new playbook"))
        .stdout(predicate::str::contains("scripts added: node-lint.sh"))
        .stderr(predicate::str::contains("--accept sha256:"));
    assert!(!pdir.exists(), "nothing is written without an acceptance");

    playbook()
        .args(["import", "--accept", "sha256:0000"])
        .arg(&bundle)
        .env("APB_CONFIG_DIR", cfg.path())
        .current_dir(dst.path())
        .assert()
        .code(2);
    assert!(!pdir.exists(), "a wrong digest writes nothing");

    let digest = previewed_digest(&bundle, dst.path(), cfg.path());
    playbook()
        .args(["import", "--accept", &digest])
        .arg(&bundle)
        .env("APB_CONFIG_DIR", cfg.path())
        .current_dir(dst.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("imported implement-task"));
    assert!(pdir.join("current").is_file());
}

/// The same bundle again writes nothing and exits 0; a bundle whose version
/// exists with other content stops after the preview with exit 2, before
/// anyone is asked to accept it.
#[test]
fn import_of_the_same_or_a_conflicting_bundle_asks_nothing() {
    let src = seeded_dir();
    let bundle = exported(&src);
    let (dst, cfg) = import_target();
    let digest = previewed_digest(&bundle, dst.path(), cfg.path());
    let import = |file: &std::path::Path| {
        let mut cmd = playbook();
        cmd.arg("import")
            .arg(file)
            .env("APB_CONFIG_DIR", cfg.path())
            .current_dir(dst.path());
        cmd
    };
    import(&bundle)
        .arg("--accept")
        .arg(&digest)
        .assert()
        .success();
    import(&bundle)
        .assert()
        .success()
        .stdout(predicate::str::contains("nothing to import"));

    let mut changed: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&bundle).unwrap()).unwrap();
    let yaml = changed["playbook"].as_str().unwrap().to_string();
    changed["playbook"] = serde_json::json!(yaml.replacen("name: ", "name: changed ", 1));
    let other = src.path().join("other.json");
    fs::write(&other, changed.to_string()).unwrap();
    import(&other)
        .assert()
        .code(2)
        .stderr(predicate::str::contains("import refused: see the preview"));
}

/// A project holding `implement-task` imported from a bundle with a script,
/// with its own config dir: the project, the config dir, and the version's
/// trust digest, read from the refusal of an approval that names none (a
/// non-terminal one: the scripts are listed, nothing is approved).
fn imported_with_scripts() -> (tempfile::TempDir, tempfile::TempDir, String) {
    let src = seeded_dir();
    let bundle = exported(&src);
    let (dst, cfg) = import_target();
    let digest = previewed_digest(&bundle, dst.path(), cfg.path());
    playbook()
        .args(["import", "--accept", &digest])
        .arg(&bundle)
        .env("APB_CONFIG_DIR", cfg.path())
        .current_dir(dst.path())
        .assert()
        .success();
    let out = playbook()
        .args(["trust", "approve", "implement-task", "--json"])
        .env("APB_CONFIG_DIR", cfg.path())
        .current_dir(dst.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let answer: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(answer["scripts"][0]["path"], "node-lint.sh", "{answer}");
    let trust_digest = answer["digest"].as_str().unwrap().to_string();
    assert!(!approved_in(&cfg, &trust_digest));
    (dst, cfg, trust_digest)
}

/// Whether the trust store of the config dir `cfg` approves `digest`.
fn approved_in(cfg: &tempfile::TempDir, digest: &str) -> bool {
    fs::read_to_string(cfg.path().join("trust.json"))
        .unwrap_or_default()
        .contains(digest)
}

/// `apb trust approve` of a version imported with scripts, without a
/// terminal: an agent's approval, refused by default with the command the
/// person runs at a terminal, named digest or not; a digest that is not the
/// content is refused as such. With the machine's
/// `trust.agent_script_approval: allow` it approves by the digest and
/// records the agent's approval, but a config dir redirected away from the
/// default one counts it only when the default one allows it too.
#[test]
fn trust_approve_of_imported_scripts_without_a_terminal_is_an_agents() {
    let (dst, cfg, trust_digest) = imported_with_scripts();
    let elsewhere = tempfile::tempdir().unwrap();
    let mut default = elsewhere.path().to_path_buf();
    let approve = |digest: &str, default: &std::path::Path| {
        let mut cmd = playbook();
        cmd.args(["trust", "approve", "implement-task", "--digest", digest])
            .env("APB_CONFIG_DIR", cfg.path())
            .env("APB_TEST_DEFAULT_CONFIG_DIR", default)
            .current_dir(dst.path());
        cmd
    };
    approve("sha256:0000", &default)
        .assert()
        .code(2)
        .stderr(predicate::str::contains(format!(
            "digests to {trust_digest}, not sha256:0000"
        )));
    approve(&trust_digest, &default)
        .assert()
        .code(2)
        .stdout(predicate::str::contains(
            "only a person approves the scripts",
        ))
        .stdout(predicate::str::contains(format!(
            "apb trust approve implement-task --version 1.0.0 --digest {trust_digest}"
        )))
        .stdout(predicate::str::contains("node-lint.sh"));
    assert!(!approved_in(&cfg, &trust_digest));

    fs::write(
        cfg.path().join("policy.yaml"),
        "trust:\n  agent_script_approval: allow\n",
    )
    .unwrap();
    // The config dir is redirected away from the default one, whose file
    // does not allow it: the redirected `allow` alone approves nothing.
    approve(&trust_digest, &default)
        .assert()
        .code(2)
        .stdout(predicate::str::contains(
            "only a person approves the scripts",
        ));
    assert!(!approved_in(&cfg, &trust_digest));
    default = cfg.path().to_path_buf();
    approve(&trust_digest, &default).assert().success();
    let store = fs::read_to_string(cfg.path().join("trust.json")).unwrap();
    let store: serde_json::Value = serde_json::from_str(&store).unwrap();
    assert_eq!(
        store["approved"][&trust_digest]["origin_kind"], "agent_generated",
        "{store}"
    );
}

/// At an interactive terminal, `apb trust approve --digest` shows the
/// scripts and asks for the playbook's id: typed, the approval is the
/// person's; anything else approves nothing.
#[cfg(unix)]
#[test]
fn trust_approve_of_imported_scripts_at_a_terminal_is_a_persons() {
    let (dst, cfg, trust_digest) = imported_with_scripts();
    let args = [
        "trust",
        "approve",
        "implement-task",
        "--digest",
        trust_digest.as_str(),
    ];
    let env = [("APB_CONFIG_DIR", cfg.path().to_str().unwrap())];
    let question = "Type the playbook's id to approve these scripts:";
    let (code, text) = crate::common::run_on_tty(dst.path(), &args, &env, question, "other\n");
    assert_eq!(code, Some(2), "{text}");
    assert!(text.contains("node-lint.sh"), "{text}");
    assert!(!approved_in(&cfg, &trust_digest));

    let (code, text) =
        crate::common::run_on_tty(dst.path(), &args, &env, question, "implement-task\n");
    assert_eq!(code, Some(0), "{text}");
    let store = fs::read_to_string(cfg.path().join("trust.json")).unwrap();
    assert!(store.contains(&trust_digest), "{store}");
    assert!(store.contains("locally_approved"), "{store}");
    assert!(!store.contains("agent_generated"), "{store}");
}

#[test]
fn doctor_runs_and_reports_playbook() {
    let dir = seeded_dir();
    playbook()
        .arg("doctor")
        .current_dir(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("playbook implement-task"));
}

#[test]
fn export_then_import_round_trip_via_cli() {
    let src = seeded_dir();
    let bundle_path = src.path().join("bundle.json");
    playbook()
        .args(["export", "implement-task", "--out"])
        .arg(&bundle_path)
        .current_dir(src.path())
        .assert()
        .success();
    assert!(bundle_path.is_file(), "bundle file must be written");

    // Import into a clean project (the architect profile must be set up -
    // it's a project-level dependency of the playbook, and import validates
    // references).
    let (dst, cfg) = import_target();
    let digest = previewed_digest(&bundle_path, dst.path(), cfg.path());
    playbook()
        .args(["import", "--accept", &digest])
        .arg(&bundle_path)
        .env("APB_CONFIG_DIR", cfg.path())
        .current_dir(dst.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("imported implement-task"));

    // The imported playbook shows up in the list.
    playbook()
        .arg("list")
        .env("APB_CONFIG_DIR", cfg.path())
        .current_dir(dst.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("implement-task"));
}

#[test]
fn export_to_stdout_emits_bundle_json() {
    let dir = seeded_dir();
    playbook()
        .args(["export", "implement-task"])
        .current_dir(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("\"apb_bundle\""))
        .stdout(predicate::str::contains("\"id\": \"implement-task\""));
}

#[test]
fn import_missing_file_fails() {
    let dir = seeded_dir();
    playbook()
        .args(["import", "nope.json"])
        .current_dir(dir.path())
        .assert()
        .failure();
}

#[test]
fn dev_without_frontend_fails_clearly() {
    // Empty directory without web/: dev must fail clearly, without hanging.
    let dir = tempfile::tempdir().unwrap();
    playbook()
        .arg("dev")
        .arg("--no-open")
        .current_dir(dir.path())
        .assert()
        .failure()
        .stderr(predicate::str::contains("frontend not found"));
}

/// `apb import` never approves what it imported, even a bundle without
/// scripts: the bundle came from elsewhere, so its digest stays out of the
/// trust store and the import says how to approve it.
#[test]
fn import_of_a_bundle_without_scripts_leaves_it_untrusted() {
    let src = seeded_dir();
    fs::remove_dir_all(
        src.path()
            .join(".apb/playbooks/implement-task/1.0.0/scripts"),
    )
    .unwrap();
    let bundle_path = src.path().join("bundle.json");
    playbook()
        .args(["export", "implement-task", "--out"])
        .arg(&bundle_path)
        .current_dir(src.path())
        .assert()
        .success();
    let (dst, cfg) = import_target();
    let digest = previewed_digest(&bundle_path, dst.path(), cfg.path());
    playbook()
        .args(["import", "--accept", &digest])
        .arg(&bundle_path)
        .env("APB_CONFIG_DIR", cfg.path())
        .current_dir(dst.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("is untrusted until approved"));
    let pdir = dst.path().join(".apb/playbooks/implement-task");
    let version = fs::read_to_string(pdir.join("current")).unwrap();
    let saved = fs::read_to_string(pdir.join(version.trim()).join("playbook.yaml")).unwrap();
    let trust = fs::read_to_string(cfg.path().join("trust.json")).unwrap_or_default();
    assert!(
        !trust.contains(&apb_core::scope::digest_str(&saved)),
        "an imported digest must not be approved, trust store: {trust}"
    );
}

/// A bundle that carries scripts imports as an untrusted version, and the
/// import says so with the way to approve it; the scripts arrive with it.
#[test]
fn import_of_a_bundle_with_scripts_reports_it_untrusted() {
    // The seeded version carries the `lint` node's script.
    let src = seeded_dir();
    let bundle_path = src.path().join("bundle.json");
    playbook()
        .args(["export", "implement-task", "--out"])
        .arg(&bundle_path)
        .current_dir(src.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("(1 script file(s))"));

    let (dst, cfg) = import_target();
    let digest = previewed_digest(&bundle_path, dst.path(), cfg.path());
    playbook()
        .args(["import", "--accept", &digest])
        .arg(&bundle_path)
        .env("APB_CONFIG_DIR", cfg.path())
        .current_dir(dst.path())
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "does not run until a person approves them by digest",
        ))
        .stdout(predicate::str::contains("apb trust approve implement-task"));
    let pdir = dst.path().join(".apb/playbooks/implement-task");
    let version = fs::read_to_string(pdir.join("current")).unwrap();
    assert_eq!(
        fs::read_to_string(pdir.join(version.trim()).join("scripts/node-lint.sh")).unwrap(),
        "true\n"
    );
}
