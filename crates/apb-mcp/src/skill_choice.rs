//! The skills a profile written through MCP grants: the `skills_list`
//! inventory, the `available_skills` block of `profile_list`, and the
//! checks the MCP `profile_write` entry
//! (`profile_tools::profile_write_chosen`) adds around the shared write: a
//! diagnostic refusal for a name APB cannot bind, the refusal
//! `profile_skills_unchosen` with ranked candidates for a profile with no
//! skills while some are available, a warning for a long list. Setup's
//! role profiles, the HTTP API and the dashboard write through
//! `profile_tools::profile_write` without these checks.

use std::path::{Path, PathBuf};

use apb_core::profile::{ProfileScope, SkillRef};
use apb_core::profile_store::ProfileError;
use apb_core::skill_rank;
use apb_core::skills::{self, AvailableSkill};
use serde_json::{Value, json};

use crate::tool_error::ToolError;

/// The refusal of an MCP `profile_write` with an empty skills list while
/// skills are available in the profile's scope and no `no_skills_reason`.
pub const PROFILE_SKILLS_UNCHOSEN: &str = "profile_skills_unchosen";

/// `skills_list` answers this many skills when no limit is given.
pub const DEFAULT_LIMIT: usize = 20;
/// The most skills one `skills_list` answer carries.
pub const MAX_LIMIT: usize = 50;
/// The most candidates a profile with no skills is shown.
const CANDIDATES: usize = 12;
/// The most closest names an unresolved skill name is shown.
const CLOSEST: usize = 5;
/// Above this many skills a write warns that each one costs.
const MANY_SKILLS: usize = 6;
/// The most project skill names `profile_list` carries.
const PROJECT_NAMES: usize = 15;

/// Where APB resolves skills from, said once on every surface that lists
/// them.
pub const WHERE_SKILLS_RESOLVE: &str = "APB resolves skills only from the project's .agents/skills (or the skills_dir of .apb/config.yaml) and the global ~/.agents/skills. A skill that lives only under .claude/skills, ~/.claude/skills or in a plugin is not bindable until its directory is moved or copied into the matching skills directory: the project skills directory (.agents/skills, or skills_dir of .apb/config.yaml when set) or the global ~/.agents/skills; a link from .claude/skills/<name> back to it keeps the agent's own view, while APB refuses a skill link whose target leaves the skills root, such as a link from the skills directory into .claude/skills.";

fn profile_scope(scope: &str) -> Result<ProfileScope, ToolError> {
    match scope {
        "project" => Ok(ProfileScope::Project),
        "global" => Ok(ProfileScope::Global),
        other => Err(ToolError::Engine(format!(
            "unknown scope `{other}` (use project or global)"
        ))),
    }
}

/// `skills_list`: the skills a profile of `scope` could bind, ranked
/// against `query` (best fit first, a project skill first among equal
/// fits), at most `limit` (default 20, at most 50). A refused project
/// `skills_dir` adds a `warning`.
pub fn skills_list(
    root: &Path,
    scope: &str,
    query: Option<&str>,
    limit: Option<u64>,
) -> Result<Value, ToolError> {
    let scope = profile_scope(scope)?;
    let inventory = skills::list_available(root, scope);
    let limit = limit.map_or(DEFAULT_LIMIT, |l| {
        usize::try_from(l).unwrap_or(MAX_LIMIT).clamp(1, MAX_LIMIT)
    });
    // Without a query every score is equal: project skills, then global
    // ones, each by name.
    let ranked = skill_rank::rank(query.unwrap_or_default(), &inventory, limit);
    let mut out = json!({
        "skills": ranked.skills,
        "total": inventory.len(),
        "omitted": ranked.omitted,
        "note": WHERE_SKILLS_RESOLVE,
    });
    // A refused project skills_dir supersedes a directory that cannot be
    // listed: no skill of a project profile resolves then, and
    // `unlistable_dirs` reports nothing.
    if let Some(refusal) = skills::skills_dir_refusal(root, scope) {
        out["warning"] = json!(refused_dir(&refusal));
    } else {
        let unlistable = skills::unlistable_dirs(root, scope);
        if !unlistable.is_empty() {
            out["warning"] = json!(unlistable_text(&unlistable));
        }
    }
    Ok(out)
}

/// What skills directories that cannot be listed mean for the inventory.
fn unlistable_text(dirs: &[String]) -> String {
    format!(
        "the skills directory {} could not be listed: its skills are not shown here, though a name under it may still bind",
        dirs.join(" and ")
    )
}

/// What a refused project `skills_dir` means for a project profile.
fn refused_dir(refusal: &str) -> String {
    format!(
        "the project skills directory is refused ({refusal}): it is not listed, and no skill of a project profile resolves until skills_dir in .apb/config.yaml is fixed"
    )
}

/// The `available_skills` block of `profile_list`: how many skills a
/// project profile could bind and the project ones by name.
pub fn available_summary(root: &Path) -> Value {
    let inventory = skills::list_available_names(root, ProfileScope::Project);
    let project: Vec<&str> = inventory
        .iter()
        .filter(|s| s.scope == "project")
        .take(PROJECT_NAMES)
        .map(|s| s.name.as_str())
        .collect();
    json!({
        "total": inventory.len(),
        "project": project,
        "hint": "call skills_list for every skill with its description before choosing a new profile's skills",
    })
}

/// Refuses, before anything is written, a skill name a profile of `scope`
/// cannot bind, saying where APB looked and what is near. An unknown scope
/// is left to the shared write's refusal.
pub fn check_bindable(root: &Path, scope: &str, refs: &[SkillRef]) -> Result<(), ToolError> {
    let Ok(scope) = profile_scope(scope) else {
        return Ok(());
    };
    for s in refs {
        if let Err(e) = skills::resolve_skill(root, scope, s) {
            return Err(ToolError::Engine(unresolved(root, scope, &s.name, &e)));
        }
    }
    Ok(())
}

/// The refusal of a profile with an empty skills list, before anything is
/// written, unless `no_skills_reason` is given: when skills are available
/// in its scope, or when the profile to update grants skills now
/// (`current`, read from the stored profile). It carries `current_skills`,
/// the candidates (the current skills first, then the rest ranked against
/// `role`, the profile's name, description and role prompt) and the two
/// ways forward. None when skills were chosen, a reason was given, or the
/// scope is unknown (the shared write's refusal); a refused project
/// `skills_dir` makes nothing available, as nothing would resolve.
pub fn unchosen_refusal(
    root: &Path,
    scope: &str,
    role: &str,
    current: &[String],
    chosen: usize,
    no_skills_reason: Option<&str>,
) -> Option<Value> {
    let reasoned = no_skills_reason.is_some_and(|r| !r.trim().is_empty());
    if chosen > 0 || reasoned {
        return None;
    }
    let scope = profile_scope(scope).ok()?;
    // Empty while the project skills_dir is refused: nothing would resolve.
    let inventory = skills::list_available(root, scope);
    // A directory that cannot be listed may hold skills: refuse rather than
    // take it for empty.
    let unlistable = skills::unlistable_dirs(root, scope);
    if inventory.is_empty() && current.is_empty() && unlistable.is_empty() {
        return None;
    }
    let (candidates, omitted) = candidates(role, current, &inventory);
    let lines: Vec<String> = candidates
        .iter()
        .map(|s| match &s.description {
            Some(d) => format!("`{}` ({}): {d}", s.name, s.scope),
            None => format!("`{}` ({})", s.name, s.scope),
        })
        .collect();
    let more = if omitted > 0 {
        format!(" ({omitted} more not shown)")
    } else {
        String::new()
    };
    let mut detail = if current.is_empty() {
        let available = if inventory.is_empty() {
            String::new()
        } else {
            format!(
                ", and {} skills are available in its scope",
                inventory.len()
            )
        };
        format!(
            "an empty skills list binds NO skills to this profile: APB grants its role none of its own (on a node without isolation a claude executor still loads the project's own .claude/skills; an isolated node sees only the profile's skills){available}; nothing was written."
        )
    } else {
        let names: Vec<String> = current.iter().map(|n| format!("`{n}`")).collect();
        format!(
            "this profile grants these skills now: {}; an update replaces the whole list, and this one is empty: resend with skills to keep them, or with no_skills_reason to remove them. Nothing was written.",
            names.join(", ")
        )
    };
    if !unlistable.is_empty() {
        detail.push_str(&format!(
            " The skills directory {} could not be listed, so no candidates from it can be shown, though a name under it may still bind.",
            unlistable.join(" and ")
        ));
    }
    if !lines.is_empty() {
        detail.push_str(&format!(" Candidates{more}: {}.", lines.join("; ")));
    }
    detail.push_str(" Call skills_list for every skill.");
    if current.is_empty() {
        detail.push_str(" Resend with skills: [...] naming the few the role needs (typically 1 to 4), or with no_skills_reason (one sentence why the role needs none).");
    }
    Some(json!({
        "policy": PROFILE_SKILLS_UNCHOSEN,
        "detail": detail,
        "current_skills": current,
        "skill_candidates": {
            "skills": candidates,
            "omitted": omitted,
            "more": "skills_list",
        },
    }))
}

/// At most [`CANDIDATES`] skills to offer: the profile's current skills
/// that are available, each once in stored order, then the rest ranked
/// against `role`; and how many were left out.
fn candidates(
    role: &str,
    current: &[String],
    inventory: &[AvailableSkill],
) -> (Vec<AvailableSkill>, usize) {
    let mut out: Vec<AvailableSkill> = Vec::new();
    for name in current {
        if !out.iter().any(|s| &s.name == name)
            && let Some(s) = inventory.iter().find(|s| &s.name == name)
        {
            out.push(s.clone());
        }
    }
    let rest: Vec<AvailableSkill> = inventory
        .iter()
        .filter(|s| !current.contains(&s.name))
        .cloned()
        .collect();
    let ranked = skill_rank::rank(role, &rest, CANDIDATES.saturating_sub(out.len()));
    let mut omitted = ranked.omitted;
    out.extend(ranked.skills);
    if out.len() > CANDIDATES {
        omitted += out.len() - CANDIDATES;
        out.truncate(CANDIDATES);
    }
    (out, omitted)
}

/// Adds a warning to a write's answer that granted more than six skills.
pub fn warn_many(chosen: usize, out: &mut Value) {
    if chosen > MANY_SKILLS
        && let Some(warnings) = out["warnings"].as_array_mut()
    {
        warnings.push(json!(format!(
            "{chosen} skills: each one is copied into every run's snapshot and hashes into the bundle digest (a change to any of them asks for approval again); grant only what the role needs"
        )));
    }
}

/// Whether `name` is an entry of `dir`, looked at without following a
/// link at the entry and without reading it.
fn has_entry(dir: &Path, name: &str) -> bool {
    std::fs::symlink_metadata(dir.join(name)).is_ok()
}

fn home_claude_skills() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(|h| PathBuf::from(h).join(".claude/skills"))
}

/// The most characters of a refused name echoed back.
const ECHO_CHARS: usize = 64;

/// The refusal of a skill name the profile's scope cannot bind: what was
/// wrong, where APB looked, whether a missing name lives where the
/// authoring agent may have seen it (`.claude/skills`, a plugin), and the
/// closest available names. A name that is not a valid skill name is
/// echoed cut to 64 characters and gets no closest names (a plugin name
/// is matched by the part after its last `:`).
fn unresolved(root: &Path, scope: ProfileScope, name: &str, error: &ProfileError) -> String {
    let dirs = skills::search_dirs(root, scope);
    let looked = if dirs.is_empty() {
        "no skills directory".to_string()
    } else {
        dirs.iter()
            .map(|(_, d)| d.display().to_string())
            .collect::<Vec<_>>()
            .join(" and ")
    };
    let valid = apb_core::profile::validate_profile_name(name).is_ok();
    let shown: String = name.chars().take(ECHO_CHARS).collect();
    let refused = skills::skills_dir_refusal(root, scope);
    let mut text = if name.contains(':') {
        format!(
            "skill `{shown}` names a plugin skill (plugin:skill); APB cannot bind plugin skills, only a skill directory under {looked}."
        )
    } else if !valid {
        format!(
            "skill `{shown}` is not a valid skill name (lowercase letters, digits and hyphens, at most 64 characters)."
        )
    } else if let Some(refusal) = &refused {
        format!("skill `{name}` cannot be bound: {}.", refused_dir(refusal))
    } else {
        match error {
            ProfileError::SkillMissing(_) => {
                let mut t = format!("skill `{name}` not found in scope: APB looked in {looked}.");
                t.push_str(&claude_hints(root, &dirs, name));
                t
            }
            ProfileError::ScopeForbidden(why) => format!(
                "skill `{name}` cannot be bound: {why}. APB refuses a skill link whose target leaves the skills root: move or copy the skill directory into one of the skills directories APB reads ({looked}) instead; a link from .claude/skills back to it keeps the agent's own view."
            ),
            other => format!("skill `{name}` cannot be bound: {other}."),
        }
    };
    let key = if valid {
        Some(name)
    } else {
        name.rsplit(':').next().filter(|tail| {
            name.contains(':') && apb_core::profile::validate_profile_name(tail).is_ok()
        })
    };
    // Nothing of a project profile resolves while its skills_dir is refused.
    if refused.is_none()
        && let Some(key) = key
    {
        let inventory = skills::list_available_names(root, scope);
        let near = skill_rank::closest(key, &inventory, CLOSEST);
        if near.is_empty() {
            text.push_str(" No available skill has a close name.");
        } else {
            let names: Vec<String> = near.iter().map(|n| format!("`{n}`")).collect();
            text.push_str(&format!(" Closest available: {}.", names.join(", ")));
        }
    }
    text.push_str(" Call skills_list for every skill APB can bind; never guess a name from your own session's skill list.");
    text
}

/// Where a missing (valid) name exists outside APB's skill directories:
/// the project's `.claude/skills` (for a project profile) and the home
/// `.claude/skills`, probed by existence only.
fn claude_hints(root: &Path, dirs: &[(ProfileScope, PathBuf)], name: &str) -> String {
    let mut text = String::new();
    let project_dir = dirs
        .iter()
        .find(|(s, _)| *s == ProfileScope::Project)
        .map(|(_, d)| d.display().to_string());
    let claude_project = root.join(".claude/skills");
    if let Some(project_dir) = project_dir
        && has_entry(&claude_project, name)
    {
        text.push_str(&format!(
            " It exists under {}, which APB does not read: to bind it, move or copy the skill directory into {project_dir}; a link from {} back to it keeps the agent's own view (APB refuses a skill link whose target leaves the skills root, so a link the other way is refused). On a node without isolation a claude executor loads the project's .claude/skills on its own anyway; an isolated node sees only the profile's skills.",
            claude_project.display(),
            claude_project.join(name).display()
        ));
    }
    if let Some(home_claude) = home_claude_skills()
        && has_entry(&home_claude, name)
    {
        let global = skills::global_skills_dir()
            .map_or("~/.agents/skills".to_string(), |d| d.display().to_string());
        text.push_str(&format!(
            " It exists under {}, which APB does not read: to bind it, move or copy the skill directory into {global}; a link from {} back to it keeps the agent's own view (APB refuses a skill link whose target leaves the skills root, so a link the other way is refused).",
            home_claude.display(),
            home_claude.join(name).display()
        ));
    }
    text
}
