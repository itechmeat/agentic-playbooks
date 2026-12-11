//! Choosing a profile's skills through MCP: the `skills_list` inventory,
//! the checks of the MCP `profile_write` entry (`profile_write_chosen`),
//! the `available_skills` block of `profile_list`, and the writes that
//! keep the shared path (setup's role profiles).

use std::fs;
use std::path::Path;

use apb_core::registry::init_project;
use apb_mcp::profile_tools::{self, ExecutorInput, ProfileWrite};
use serde_json::Value;

use crate::common::env_lock;

/// A project, a HOME and a config dir, each a named temporary directory
/// removed on drop, with `HOME` and `APB_CONFIG_DIR` pointed at them while
/// the env lock is held.
struct Sandbox {
    project: tempfile::TempDir,
    home: tempfile::TempDir,
    cfg: tempfile::TempDir,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        unsafe {
            std::env::remove_var("APB_CONFIG_DIR");
            std::env::remove_var("HOME");
        }
    }
}

fn named(prefix: &str) -> tempfile::TempDir {
    tempfile::Builder::new().prefix(prefix).tempdir().unwrap()
}

fn sandbox() -> Sandbox {
    let s = bare_sandbox();
    init_project(s.root()).unwrap();
    s
}

/// A [`sandbox`] whose project is not initialized: no `.apb` directory,
/// so no profiles directory in either scope until a write makes one.
fn bare_sandbox() -> Sandbox {
    let lock = env_lock();
    let project = named("apb-skill-choice-project-");
    let home = named("apb-skill-choice-home-");
    let cfg = named("apb-skill-choice-cfg-");
    unsafe {
        std::env::set_var("HOME", home.path());
        std::env::set_var("APB_CONFIG_DIR", cfg.path());
    }
    Sandbox {
        project,
        home,
        cfg,
        _lock: lock,
    }
}

impl Sandbox {
    fn root(&self) -> &Path {
        self.project.path()
    }

    fn project_skill(&self, name: &str, description: &str) {
        seed(&self.root().join(".agents/skills"), name, description);
    }

    fn global_skill(&self, name: &str, description: &str) {
        seed(&self.home.path().join(".agents/skills"), name, description);
    }
}

fn seed(dir: &Path, name: &str, description: &str) {
    let d = dir.join(name);
    fs::create_dir_all(&d).unwrap();
    fs::write(
        d.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: {description}\n---\n# {name}\n"),
    )
    .unwrap();
}

fn request(name: &str, soul: &str, skills: &[&str]) -> ProfileWrite {
    ProfileWrite {
        name: name.to_string(),
        scope: "project".into(),
        description: String::new(),
        soul_md: soul.to_string(),
        skills: profile_tools::skill_refs(
            &skills.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        ),
        executor: ExecutorInput {
            agent: "claude".into(),
            model: "haiku".into(),
            fallbacks: vec![],
        },
        ..Default::default()
    }
}

fn names(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn skills_list_ranks_limits_and_scopes_the_inventory() {
    let s = sandbox();
    s.project_skill("deploy", "Ship the service to production");
    s.project_skill("api-review", "Review API changes");
    s.global_skill("code-review", "Review a diff for bugs");
    s.global_skill("release-notes", "Write release notes");
    // A project skill shadows the global one of the same name.
    s.global_skill("deploy", "Global deploy");

    let all = apb_mcp::skill_choice::skills_list(s.root(), "project", None, None).unwrap();
    assert_eq!(
        names(&all["skills"]),
        ["api-review", "deploy", "code-review", "release-notes"]
    );
    assert_eq!(all["total"], 4);
    assert_eq!(all["omitted"], 0);
    assert_eq!(
        all["skills"][1]["description"],
        "Ship the service to production"
    );
    assert_eq!(all["skills"][2]["scope"], "global");
    assert!(all["note"].as_str().unwrap().contains(".agents/skills"));

    let global = apb_mcp::skill_choice::skills_list(s.root(), "global", None, None).unwrap();
    assert_eq!(
        names(&global["skills"]),
        ["code-review", "deploy", "release-notes"]
    );

    // A query ranks the best fit first: a matching global skill before the
    // project skills that do not match, which keep project-then-name order.
    let ranked = apb_mcp::skill_choice::skills_list(
        s.root(),
        "project",
        Some("writes release notes"),
        Some(3),
    )
    .unwrap();
    assert_eq!(
        names(&ranked["skills"]),
        ["release-notes", "api-review", "deploy"]
    );
    assert!(ranked.get("warning").is_none(), "{ranked}");
    assert_eq!(ranked["total"], 4);
    assert_eq!(ranked["omitted"], 1);

    // The limit is held to 1..=50.
    let one = apb_mcp::skill_choice::skills_list(s.root(), "project", None, Some(0)).unwrap();
    assert_eq!(one["skills"].as_array().unwrap().len(), 1);
    assert_eq!(one["omitted"], 3);
    assert!(apb_mcp::skill_choice::skills_list(s.root(), "elsewhere", None, None).is_err());
}

#[test]
fn an_empty_skill_list_while_skills_exist_is_refused_with_candidates() {
    let s = sandbox();
    s.project_skill("code-review", "Review a diff for bugs");
    s.project_skill("deploy", "Ship the service");
    s.global_skill("release-notes", "Write release notes");

    let out = profile_tools::profile_write_chosen(
        s.root(),
        request("reviewer", "You review every diff for bugs.", &[]),
        None,
    )
    .unwrap();
    assert_eq!(out["policy"], "profile_skills_unchosen", "{out}");
    // Nothing was written, and the profile's lock went with the refusal.
    assert!(!s.root().join(".apb/profiles/reviewer").exists());
    assert!(!s.root().join(".apb/profiles/reviewer.lock").exists());
    let detail = out["detail"].as_str().unwrap();
    for part in [
        "NO skills",
        "`code-review` (project): Review a diff for bugs",
        "skills_list",
        "no_skills_reason",
    ] {
        assert!(detail.contains(part), "{part}: {detail}");
    }
    let candidates = &out["skill_candidates"];
    assert_eq!(
        names(&candidates["skills"]),
        ["code-review", "deploy", "release-notes"]
    );
    assert_eq!(
        candidates["skills"][0]["description"],
        "Review a diff for bugs"
    );
    assert_eq!(candidates["omitted"], 0);
    assert_eq!(candidates["more"], "skills_list");

    // A blank reason is no reason.
    let blank =
        profile_tools::profile_write_chosen(s.root(), request("writer", "w", &[]), Some("  "))
            .unwrap();
    assert_eq!(blank["policy"], "profile_skills_unchosen", "{blank}");

    // A reason lets it through; it is not stored.
    let reasoned = profile_tools::profile_write_chosen(
        s.root(),
        request("planner", "You plan.", &[]),
        Some("The planner only reads the task text."),
    )
    .unwrap();
    assert!(reasoned.get("policy").is_none(), "{reasoned}");
    assert_eq!(reasoned["trusted"], true);
    let yaml = fs::read_to_string(s.root().join(".apb/profiles/planner/profile.yaml")).unwrap();
    assert!(!yaml.contains("only reads"), "{yaml}");

    // A chosen skill goes through.
    let chosen = profile_tools::profile_write_chosen(
        s.root(),
        request("shipper", "You ship.", &["deploy"]),
        None,
    )
    .unwrap();
    assert!(chosen.get("policy").is_none(), "{chosen}");
    assert!(
        s.root()
            .join(".apb/profiles/shipper/profile.yaml")
            .is_file()
    );
}

/// The candidates are capped at twelve and the rest counted, and the best
/// fit leads them: a matching global skill is not pushed out by fourteen
/// project skills that do not match.
#[test]
fn the_refusal_shows_the_best_fits_first_and_at_most_twelve() {
    let s = sandbox();
    for i in 1..=14 {
        s.project_skill(&format!("skill-{i:02}"), "x");
    }
    s.global_skill("code-review", "Review a diff for bugs");
    let out = profile_tools::profile_write_chosen(
        s.root(),
        request("reviewer", "You review every diff for bugs.", &[]),
        None,
    )
    .unwrap();
    assert_eq!(out["policy"], "profile_skills_unchosen", "{out}");
    let shown = names(&out["skill_candidates"]["skills"]);
    assert_eq!(shown.len(), 12);
    assert_eq!(shown[0], "code-review");
    assert_eq!(shown[1], "skill-01");
    assert_eq!(out["skill_candidates"]["omitted"], 3);
    assert!(out["detail"].as_str().unwrap().contains("3 more not shown"));
}

/// A model-only update of a profile that grants skills: the empty list
/// would drop them, so the refusal leads with what the profile grants now,
/// lists those skills first and carries them in `current_skills`. A
/// reason still lets the update through, and it removes them.
#[test]
fn an_update_without_skills_names_the_skills_it_would_drop() {
    let s = sandbox();
    s.project_skill("code-review", "Review a diff for bugs");
    s.project_skill("deploy", "Ship the service");
    let written = profile_tools::profile_write_chosen(
        s.root(),
        request("reviewer", "You review.", &["deploy"]),
        None,
    )
    .unwrap();
    let digest = written["profile_digest"].as_str().unwrap().to_string();
    let yaml = s.root().join(".apb/profiles/reviewer/profile.yaml");

    let mut update = request("reviewer", "You review.", &[]);
    update.executor.model = "sonnet".into();
    update.expected_digest = Some(digest.clone());
    let out = profile_tools::profile_write_chosen(s.root(), update, None).unwrap();
    assert_eq!(out["policy"], "profile_skills_unchosen", "{out}");
    assert_eq!(out["current_skills"], serde_json::json!(["deploy"]));
    let detail = out["detail"].as_str().unwrap();
    assert!(
        detail.starts_with("this profile grants these skills now: `deploy`"),
        "{detail}"
    );
    assert!(detail.contains("replaces the whole list"), "{detail}");
    assert_eq!(names(&out["skill_candidates"]["skills"])[0], "deploy");
    // Nothing changed on disk.
    let stored = fs::read_to_string(&yaml).unwrap();
    assert!(
        stored.contains("deploy") && stored.contains("haiku"),
        "{stored}"
    );

    let mut update = request("reviewer", "You review.", &[]);
    update.executor.model = "sonnet".into();
    update.expected_digest = Some(digest);
    let out = profile_tools::profile_write_chosen(
        s.root(),
        update,
        Some("The reviewer reads the diff only."),
    )
    .unwrap();
    assert!(out.get("policy").is_none(), "{out}");
    let stored = fs::read_to_string(&yaml).unwrap();
    assert!(
        !stored.contains("deploy") && stored.contains("sonnet"),
        "{stored}"
    );
}

/// A global profile sees only global skills: with project skills alone
/// there is nothing it could bind, so an empty list is not refused.
#[test]
fn a_global_profile_with_only_project_skills_around_is_not_refused() {
    let s = sandbox();
    s.project_skill("code-review", "Review a diff for bugs");
    let mut req = request("roamer", "You roam.", &[]);
    req.scope = "global".into();
    let out = profile_tools::profile_write_chosen(s.root(), req, None).unwrap();
    assert!(out.get("policy").is_none(), "{out}");
    assert_eq!(out["scope"], "global");
}

/// A refused project `skills_dir` is said, not hidden: `skills_list`
/// warns, an unknown name's refusal names it, and since no skill of a
/// project profile resolves, an empty list is not refused.
#[test]
fn a_refused_skills_dir_is_reported_everywhere() {
    let s = sandbox();
    s.project_skill("code-review", "Review a diff for bugs");
    s.global_skill("release-notes", "Write release notes");
    fs::write(
        s.root().join(".apb/config.yaml"),
        "skills_dir: ../shared-skills\n",
    )
    .unwrap();

    // Nothing a project profile could bind: the list is empty, the
    // warning says why.
    let listed = apb_mcp::skill_choice::skills_list(s.root(), "project", None, None).unwrap();
    assert!(listed["skills"].as_array().unwrap().is_empty(), "{listed}");
    assert_eq!(listed["total"], 0);
    let warning = listed["warning"].as_str().unwrap();
    assert!(
        warning.contains("points outside the repository"),
        "{warning}"
    );
    assert!(
        warning.contains("no skill of a project profile resolves"),
        "{warning}"
    );

    let refused = profile_tools::profile_write_chosen(
        s.root(),
        request("p", "role", &["release-notes"]),
        None,
    )
    .unwrap_err()
    .to_string();
    assert!(
        refused.contains("project skills directory is refused"),
        "{refused}"
    );
    assert!(!refused.contains("Closest available"), "{refused}");
    assert_eq!(
        profile_tools::profile_list(s.root()).unwrap()["available_skills"]["total"],
        0
    );

    let empty =
        profile_tools::profile_write_chosen(s.root(), request("q", "role", &[]), None).unwrap();
    assert!(empty.get("policy").is_none(), "{empty}");

    // A global profile is not concerned: its skills still list, unwarned.
    let global = apb_mcp::skill_choice::skills_list(s.root(), "global", None, None).unwrap();
    assert_eq!(names(&global["skills"]), ["release-notes"]);
    assert!(global.get("warning").is_none(), "{global}");
}

/// A refusal leaves nothing on disk, in either scope: with no profiles
/// directory yet, the unknown-name refusal and the unchosen-skills refusal
/// create none; a successful write does.
#[test]
fn a_refusal_leaves_no_profiles_directory_behind() {
    let s = bare_sandbox();
    s.project_skill("code-review", "Review a diff for bugs");
    s.global_skill("release-notes", "Write release notes");
    for (scope, skill, profiles) in [
        ("project", "code-review", s.root().join(".apb/profiles")),
        ("global", "release-notes", s.cfg.path().join("profiles")),
    ] {
        let write = |skills: &[&str]| {
            let mut req = request("p", "role", skills);
            req.scope = scope.into();
            profile_tools::profile_write_chosen(s.root(), req, None)
        };
        assert!(!profiles.exists(), "{scope}: {}", profiles.display());
        write(&["missing"]).unwrap_err();
        assert!(
            !profiles.exists(),
            "{scope}: unknown name left {}",
            profiles.display()
        );
        let refused = write(&[]).unwrap();
        assert_eq!(
            refused["policy"], "profile_skills_unchosen",
            "{scope}: {refused}"
        );
        assert!(
            !profiles.exists(),
            "{scope}: refusal left {}",
            profiles.display()
        );
        let mut update = request("p", "role", &[]);
        update.scope = scope.into();
        update.expected_digest = Some("sha256:any".into());
        let err = profile_tools::profile_write_chosen(s.root(), update, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("profile does not exist"), "{scope}: {err}");
        assert!(
            !profiles.exists(),
            "{scope}: update left {}",
            profiles.display()
        );
        let written = write(&[skill]).unwrap();
        assert!(written["profile_digest"].is_string(), "{scope}: {written}");
        assert!(profiles.join("p/profile.yaml").is_file(), "{scope}");
    }
}

#[test]
fn a_profile_written_without_skills_when_none_exist_is_untouched() {
    let s = sandbox();
    let out =
        profile_tools::profile_write_chosen(s.root(), request("solo", "You work.", &[]), None)
            .unwrap();
    assert!(out.get("policy").is_none(), "{out}");
    assert!(out.get("skill_candidates").is_none(), "{out}");
    assert_eq!(out["trusted"], true);
}

#[test]
fn an_unknown_name_is_refused_with_where_apb_looked_and_what_is_near() {
    let s = sandbox();
    s.project_skill("code-review", "Review a diff for bugs");
    // A skill the authoring agent sees in its own session only.
    fs::create_dir_all(s.root().join(".claude/skills/local-only")).unwrap();
    fs::create_dir_all(s.home.path().join(".claude/skills/home-only")).unwrap();

    let refusal = |skill: &str| {
        profile_tools::profile_write_chosen(s.root(), request("p", "role", &[skill]), None)
            .unwrap_err()
            .to_string()
    };

    let local = refusal("local-only");
    assert!(local.contains("not found in scope"), "{local}");
    assert!(local.contains(".agents/skills"), "{local}");
    assert!(
        local.contains(".claude/skills, which APB does not read"),
        "{local}"
    );
    assert!(
        local.contains("loads the project's .claude/skills"),
        "{local}"
    );
    assert!(local.contains("skills_list"), "{local}");

    let home = refusal("home-only");
    assert!(
        home.contains(".claude/skills, which APB does not read"),
        "{home}"
    );
    assert!(
        !home.contains("loads the project's .claude/skills"),
        "{home}"
    );

    let plugin = refusal("superpowers:code-review");
    assert!(plugin.contains("plugin skill"), "{plugin}");
    assert!(plugin.contains("`code-review`"), "{plugin}");

    let typo = refusal("code-reviw");
    assert!(typo.contains("Closest available: `code-review`"), "{typo}");

    // A name that is not a skill name is echoed cut, with no closest names.
    let long = refusal(&"a".repeat(10_000));
    assert!(long.contains(&format!("`{}`", "a".repeat(64))), "{long}");
    assert!(!long.contains(&"a".repeat(65)), "{long}");
    assert!(long.contains("not a valid skill name"), "{long}");
    assert!(!long.contains("Closest available"), "{long}");

    // Nothing was written.
    assert!(!s.root().join(".apb/profiles/p").exists());
}

/// The most common Claude Code layout: `.claude/skills/<name>` and no
/// `.agents/skills` directory at all.
#[test]
fn a_claude_only_skill_without_any_agents_dir_is_named() {
    let s = sandbox();
    fs::create_dir_all(s.root().join(".claude/skills/local-only")).unwrap();
    assert!(!s.root().join(".agents").exists());
    let refused =
        profile_tools::profile_write_chosen(s.root(), request("p", "role", &["local-only"]), None)
            .unwrap_err()
            .to_string();
    assert!(refused.contains("not found in scope"), "{refused}");
    assert!(
        refused.contains(".claude/skills, which APB does not read"),
        "{refused}"
    );
    assert!(
        refused.contains("move or copy the skill directory into"),
        "{refused}"
    );
}

/// The remedy the refusal states works: a skill only under the project's
/// `.claude/skills` is refused; moved into `.agents/skills`, with a link
/// from `.claude/skills` back to it, the same write passes.
#[cfg(unix)]
#[test]
fn the_stated_remedy_for_a_claude_only_skill_works() {
    let s = sandbox();
    let claude = s.root().join(".claude/skills");
    fs::create_dir_all(claude.join("local-only")).unwrap();
    fs::write(
        claude.join("local-only/SKILL.md"),
        "---\ndescription: Local\n---\n",
    )
    .unwrap();
    let write = || {
        profile_tools::profile_write_chosen(s.root(), request("p", "role", &["local-only"]), None)
    };
    let refused = write().unwrap_err().to_string();
    assert!(
        refused.contains("move or copy the skill directory into"),
        "{refused}"
    );

    let agents = s.root().join(".agents/skills");
    fs::create_dir_all(&agents).unwrap();
    fs::rename(claude.join("local-only"), agents.join("local-only")).unwrap();
    std::os::unix::fs::symlink("../../.agents/skills/local-only", claude.join("local-only"))
        .unwrap();
    let out = write().unwrap();
    assert!(out.get("policy").is_none(), "{out}");
    assert_eq!(out["trusted"], true, "{out}");
}

/// A link the other way, from `.agents/skills` into `.claude/skills`,
/// leads out of the skills root: refused, with the move advice.
#[cfg(unix)]
#[test]
fn a_forward_link_into_agents_skills_is_refused_with_the_move_advice() {
    let s = sandbox();
    let claude = s.root().join(".claude/skills");
    fs::create_dir_all(claude.join("local-only")).unwrap();
    let agents = s.root().join(".agents/skills");
    fs::create_dir_all(&agents).unwrap();
    std::os::unix::fs::symlink("../../.claude/skills/local-only", agents.join("local-only"))
        .unwrap();
    let refused =
        profile_tools::profile_write_chosen(s.root(), request("p", "role", &["local-only"]), None)
            .unwrap_err()
            .to_string();
    assert!(
        refused.contains("resolves outside its skills root"),
        "{refused}"
    );
    assert!(
        refused.contains("move or copy the skill directory into"),
        "{refused}"
    );
}

/// The skill choice is decided after the write's own checks, so each of
/// them still answers as before: a stale digest, a stored profile that
/// does not parse, an invalid name, a create over an existing profile.
#[test]
fn the_write_checks_answer_before_the_skill_choice() {
    let s = sandbox();
    s.project_skill("deploy", "Ship the service");
    let written = profile_tools::profile_write_chosen(
        s.root(),
        request("reviewer", "You review.", &["deploy"]),
        None,
    )
    .unwrap();
    assert!(written["profile_digest"].is_string(), "{written}");

    let mut stale = request("reviewer", "You review.", &[]);
    stale.expected_digest = Some("sha256:stale".into());
    let err = profile_tools::profile_write_chosen(s.root(), stale, None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("expected_digest does not match"), "{err}");

    let err = profile_tools::profile_write_chosen(
        s.root(),
        request("reviewer", "You review.", &[]),
        None,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("profile exists"), "{err}");

    let err = profile_tools::profile_write_chosen(s.root(), request("Bad Name", "r", &[]), None)
        .unwrap_err()
        .to_string();
    assert!(!err.contains("profile_skills_unchosen"), "{err}");
    assert!(err.contains("Bad Name") || err.contains("name"), "{err}");

    let dir = s.root().join(".apb/profiles/broken");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("profile.yaml"), "name: broken\nexecutor: [\n").unwrap();
    fs::write(dir.join("SOUL.md"), "").unwrap();
    let digest = apb_core::profile::profile_digest("name: broken\nexecutor: [\n", "");
    let mut update = request("broken", "r", &[]);
    update.expected_digest = Some(digest);
    let err = profile_tools::profile_write_chosen(s.root(), update, None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("does not parse"), "{err}");
}

/// A skill that leads out of its skills root is not told to be linked
/// there (a link is what was refused): it is told to move inside.
#[cfg(unix)]
#[test]
fn a_skill_outside_its_root_is_told_to_move_inside() {
    let s = sandbox();
    let skills = s.root().join(".agents/skills");
    fs::create_dir_all(&skills).unwrap();
    fs::create_dir_all(s.root().join("vendor/inner")).unwrap();
    std::os::unix::fs::symlink(s.root().join("vendor/inner"), skills.join("vendored")).unwrap();
    fs::create_dir_all(s.root().join(".claude/skills")).unwrap();
    std::os::unix::fs::symlink(
        skills.join("vendored"),
        s.root().join(".claude/skills/vendored"),
    )
    .unwrap();
    let refused =
        profile_tools::profile_write_chosen(s.root(), request("p", "role", &["vendored"]), None)
            .unwrap_err()
            .to_string();
    assert!(
        refused.contains("resolves outside its skills root"),
        "{refused}"
    );
    assert!(
        refused.contains("move or copy the skill directory into"),
        "{refused}"
    );
    assert!(!refused.contains("which APB does not read"), "{refused}");
}

#[test]
fn more_than_six_skills_add_a_warning() {
    let s = sandbox();
    let many: Vec<String> = (1..=7).map(|i| format!("skill-{i}")).collect();
    for name in &many {
        s.project_skill(name, "x");
    }
    let refs: Vec<&str> = many.iter().map(String::as_str).collect();
    let out =
        profile_tools::profile_write_chosen(s.root(), request("wide", "w", &refs), None).unwrap();
    let warnings = out["warnings"].as_array().unwrap();
    assert!(
        warnings.iter().any(|w| w
            .as_str()
            .unwrap()
            .contains("grant only what the role needs")),
        "{out}"
    );
    let six = profile_tools::profile_write_chosen(s.root(), request("six", "w", &refs[..6]), None)
        .unwrap();
    assert!(six["warnings"].as_array().unwrap().is_empty(), "{six}");
}

#[test]
fn profile_list_carries_the_available_skills() {
    let s = sandbox();
    s.project_skill("deploy", "Ship");
    s.global_skill("code-review", "Review");
    let out = profile_tools::profile_list(s.root()).unwrap();
    let block = &out["available_skills"];
    assert_eq!(block["total"], 2);
    assert_eq!(block["project"], serde_json::json!(["deploy"]));
    assert!(block["hint"].as_str().unwrap().contains("skills_list"));
}

/// Setup's role profiles keep the shared write: `apb-researcher` carries
/// no skills and is written as before, never refused.
#[test]
fn setup_role_profiles_still_write_without_skills() {
    let s = sandbox();
    s.global_skill("code-review", "Review");
    let role = |name: &str| apb_core::bundled::RoleProfile {
        name: name.to_string(),
        description: "role".into(),
        agent: "claude".into(),
        model: "haiku".into(),
        fallbacks: vec![],
        soul_md: "You research.".into(),
        skills: vec![],
    };
    let plan = apb_core::bundled::RolePlan {
        profiles: vec![role("apb-researcher")],
        independence: apb_core::bundled::Independence::SeparateAgent,
        skipped: vec![],
    };
    let written = profile_tools::write_role_profiles(s.root(), &plan).unwrap();
    assert_eq!(written.len(), 1);
    assert!(written[0].get("policy").is_none(), "{:?}", written[0]);
    assert_eq!(written[0]["name"], "apb-researcher");
}

/// A read-only server serves the inventory and still removes the write.
#[test]
fn read_only_serves_skills_list_and_removes_profile_write() {
    use apb_mcp::server::read_only::{READ_ONLY, REMOVED_IN_READ_ONLY, ReadOnlyUse};
    assert!(READ_ONLY.contains(&("skills_list", ReadOnlyUse::Full)));
    assert!(REMOVED_IN_READ_ONLY.contains(&"profile_write"));
}

/// A skills directory that exists but cannot be listed is reported, not
/// taken for an empty one: `skills_list` warns, and an empty list is
/// refused, while a name under it still binds.
#[cfg(unix)]
#[test]
fn an_unlistable_skills_directory_is_reported() {
    use std::os::unix::fs::PermissionsExt;
    let s = sandbox();
    s.project_skill("deploy", "Ship the service");
    let dir = s.root().join(".agents/skills");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o111)).unwrap();
    let restore = || fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    if fs::read_dir(&dir).is_ok() {
        // Running as root: every directory lists.
        restore();
        return;
    }
    let listed = apb_mcp::skill_choice::skills_list(s.root(), "project", None, None);
    let refused = profile_tools::profile_write_chosen(s.root(), request("p", "role", &[]), None);
    let bound =
        profile_tools::profile_write_chosen(s.root(), request("q", "role", &["deploy"]), None);
    restore();

    let listed = listed.unwrap();
    assert_eq!(listed["total"], 0, "{listed}");
    let warning = listed["warning"].as_str().unwrap_or_default();
    assert!(warning.contains("could not be listed"), "{listed}");
    assert!(warning.contains(".agents/skills"), "{listed}");

    let refused = refused.unwrap();
    assert_eq!(refused["policy"], "profile_skills_unchosen", "{refused}");
    let detail = refused["detail"].as_str().unwrap();
    assert!(detail.contains("could not be listed"), "{detail}");
    assert!(detail.contains("no_skills_reason"), "{detail}");

    assert!(bound.unwrap()["profile_digest"].is_string());
}

/// Stored duplicates fill one candidate slot each name, and count nothing
/// as omitted; `current_skills` keeps what is stored.
#[test]
fn duplicate_stored_skills_are_one_candidate() {
    let s = sandbox();
    s.project_skill("review", "Review a diff");
    s.project_skill("deploy", "Ship the service");
    let current = vec!["review".to_string(); 13];
    let out =
        apb_mcp::skill_choice::unchosen_refusal(s.root(), "project", "role", &current, 0, None)
            .unwrap();
    assert_eq!(
        names(&out["skill_candidates"]["skills"]),
        ["review", "deploy"]
    );
    assert_eq!(out["skill_candidates"]["omitted"], 0);
    assert_eq!(out["current_skills"].as_array().unwrap().len(), 13);
}
