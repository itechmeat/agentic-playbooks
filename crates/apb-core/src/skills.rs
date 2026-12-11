//! Profile skill resolution and the bridge into the claude convention (spec
//! 2026-07-12, section 6.4).
//!
//! The canon is `.agents/skills/<name>/` (project) and `~/.agents/skills/<name>/`
//! (global, the ecosystem's standard location). For claude, the same skill is
//! visible via the symlink `.claude/skills/<name>` -> canon.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::profile::ProfileError;
use crate::profile::{ProfileScope, SkillRef};

/// A resolved skill path with its actual scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSkillPath {
    pub name: String,
    pub scope: ProfileScope, // Project | Global
    pub canonical_path: PathBuf,
}

#[derive(Debug, Default, Deserialize)]
struct ProjectConfigSkills {
    #[serde(default)]
    skills_dir: Option<String>,
}

/// Project skills directory: `skills_dir` from `.apb/config.yaml`, otherwise
/// `<root>/.agents/skills`.
///
/// `skills_dir` is repository content, so it must stay inside the repository:
/// a path that leaves `root` lexically (`..`, an absolute path elsewhere) or
/// through a symlink is refused with `ScopeForbidden`.
pub fn project_skills_dir(root: &Path) -> Result<PathBuf, ProfileError> {
    let Ok(Some(raw)) = crate::config::read_project_config(root) else {
        return Ok(root.join(".agents/skills"));
    };
    let Some(dir) = yaml_serde::from_str::<ProjectConfigSkills>(&raw)
        .ok()
        .and_then(|c| c.skills_dir)
    else {
        return Ok(root.join(".agents/skills"));
    };
    let refused = || {
        ProfileError::ScopeForbidden(format!(
            "skills_dir `{dir}` in .apb/config.yaml points outside the repository"
        ))
    };
    let joined = root.join(&dir);
    let mut lexical = PathBuf::new();
    for c in joined.components() {
        match c {
            std::path::Component::ParentDir => {
                if !lexical.pop() {
                    return Err(refused());
                }
            }
            std::path::Component::CurDir => {}
            other => lexical.push(other),
        }
    }
    if !lexical.starts_with(root) {
        return Err(refused());
    }
    // A symlink inside the repository may still lead out of it.
    if let (Ok(real), Ok(real_root)) =
        (std::fs::canonicalize(&lexical), std::fs::canonicalize(root))
        && !real.starts_with(&real_root)
    {
        return Err(refused());
    }
    Ok(lexical)
}

/// Global skills directory: `~/.agents/skills`. None if HOME is not set.
pub fn global_skills_dir() -> Option<PathBuf> {
    std::env::var("HOME")
        .ok()
        .filter(|h| !h.is_empty())
        .map(|h| PathBuf::from(h).join(".agents/skills"))
}

fn scope_dir(root: &Path, scope: ProfileScope) -> Result<Option<PathBuf>, ProfileError> {
    match scope {
        ProfileScope::Project => project_skills_dir(root).map(Some),
        ProfileScope::Global => Ok(global_skills_dir()),
        ProfileScope::Auto => Ok(None),
    }
}

/// A skill available for selection, with the scope it resolves in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AvailableSkill {
    pub name: String,
    /// "project" | "global".
    pub scope: String,
    /// The `description:` of the skill's `SKILL.md` front matter, on one
    /// line and at most [`DESCRIPTION_MAX_CHARS`] characters. Absent when
    /// the file is missing, unreadable, a link, or has no description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

pub use crate::skill_description::DESCRIPTION_MAX_CHARS;

/// What a skills directory holds under one name, judged the way
/// [`resolve_skill`] judges it.
enum Located {
    /// No directory under the name (a file, a dangling link, nothing).
    Absent,
    /// A directory that resolves outside the skills root: refused, and it
    /// still shadows a same-named skill of a later scope.
    Outside,
    /// A directory inside the skills root, with its canonical path.
    Inside(PathBuf),
}

/// `dir` with every link resolved, or `dir` itself when that fails.
fn canonical_root(dir: &Path) -> PathBuf {
    std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())
}

/// Where `name` (already checked as a safe segment) leads inside `dir`. A
/// link inside the root is followed; one that leads out of it, or to the
/// root itself, is [`Located::Outside`].
fn locate(dir: &Path, name: &str) -> std::io::Result<Located> {
    let cand = dir.join(name);
    if !cand.is_dir() {
        return Ok(Located::Absent);
    }
    let canonical_path = std::fs::canonicalize(&cand)?;
    // Defense-in-depth: even with a valid name, a symlink inside the skills
    // root could lead outside it, or to the root itself - check strict
    // containment.
    let canonical_root = canonical_root(dir);
    if canonical_path == canonical_root || !canonical_path.starts_with(&canonical_root) {
        return Ok(Located::Outside);
    }
    // The entry may have been swapped between the look and the resolution.
    if !canonical_path.is_dir() {
        return Ok(Located::Absent);
    }
    Ok(Located::Inside(canonical_path))
}

/// The skills directories a profile of `profile_scope` reads, in the order
/// [`resolve_skill`] tries them for a reference of scope `Auto`. A refused
/// project `skills_dir` is left out; [`skills_dir_refusal`] says why, and
/// resolving a skill of a project profile reports the same refusal.
pub fn search_dirs(root: &Path, profile_scope: ProfileScope) -> Vec<(ProfileScope, PathBuf)> {
    let scopes: &[ProfileScope] = match profile_scope {
        ProfileScope::Global => &[ProfileScope::Global],
        _ => &[ProfileScope::Project, ProfileScope::Global],
    };
    scopes
        .iter()
        .filter_map(|&scope| match scope_dir(root, scope) {
            Ok(Some(dir)) => Some((scope, dir)),
            _ => None,
        })
        .collect()
}

/// Lists the skills a profile of the given scope could reference: exactly
/// the names [`resolve_skill`] accepts for a reference of scope `Auto`. A
/// project profile sees project skills then global ones (a project skill
/// shadows a same-named global one); a global profile sees only global
/// skills. A linked skill directory is listed when it resolves inside its
/// skills root; one that leads out of it is not listed and still shadows
/// the global one, as resolution refuses it. Names that are not a single
/// safe segment are skipped. Each entry carries its `SKILL.md`
/// description when it has one.
///
/// While the project `skills_dir` is refused ([`skills_dir_refusal`]),
/// resolution refuses every skill of a project profile, so the listing is
/// empty.
pub fn list_available(root: &Path, profile_scope: ProfileScope) -> Vec<AvailableSkill> {
    listing(root, profile_scope, true)
}

/// [`list_available`] without the descriptions: the same names and
/// scopes, no `SKILL.md` opened.
pub fn list_available_names(root: &Path, profile_scope: ProfileScope) -> Vec<AvailableSkill> {
    listing(root, profile_scope, false)
}

/// The skills directories of a profile of `profile_scope` that exist but
/// cannot be listed (anything but a missing directory), each as `<path>
/// (<error>)`. The listing reads them as empty, while a skill under them
/// still resolves by name. Empty while the project `skills_dir` is
/// refused.
pub fn unlistable_dirs(root: &Path, profile_scope: ProfileScope) -> Vec<String> {
    if skills_dir_refusal(root, profile_scope).is_some() {
        return Vec::new();
    }
    search_dirs(root, profile_scope)
        .into_iter()
        .filter_map(|(_, dir)| match std::fs::read_dir(&dir) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Some(format!("{} ({e})", dir.display()))
            }
            _ => None,
        })
        .collect()
}

fn listing(root: &Path, profile_scope: ProfileScope, describe: bool) -> Vec<AvailableSkill> {
    if skills_dir_refusal(root, profile_scope).is_some() {
        return Vec::new();
    }
    list_in(&search_dirs(root, profile_scope), describe)
}

/// Why the project skills directory of a project profile is refused (a
/// `skills_dir` in `.apb/config.yaml` that leads out of the repository),
/// in the words resolution refuses it with. While it is refused, no skill
/// of a project profile resolves and the listing is empty.
pub fn skills_dir_refusal(root: &Path, profile_scope: ProfileScope) -> Option<String> {
    match profile_scope {
        ProfileScope::Global => None,
        _ => project_skills_dir(root).err().map(|e| e.to_string()),
    }
}

fn list_in(dirs: &[(ProfileScope, PathBuf)], describe: bool) -> Vec<AvailableSkill> {
    let mut out = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for (scope, dir) in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut names: Vec<String> = entries
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| crate::profile::validate_profile_name(n).is_ok())
            .collect();
        names.sort();
        let scope_str = match scope {
            ProfileScope::Global => "global",
            _ => "project",
        };
        // Descriptions are read beneath the canonical root, no link
        // followed at any component, so a directory swapped after `locate`
        // cannot lead the read out of it.
        let root = canonical_root(dir);
        let beneath = if describe {
            crate::fsutil::beneath::Beneath::open(&root).ok()
        } else {
            None
        };
        for name in names {
            let path = match locate(dir, &name) {
                Ok(Located::Inside(path)) => path,
                Ok(Located::Outside) => {
                    seen.insert(name);
                    continue;
                }
                Ok(Located::Absent) | Err(_) => continue,
            };
            if seen.insert(name.clone()) {
                out.push(AvailableSkill {
                    name,
                    scope: scope_str.to_string(),
                    description: beneath
                        .as_ref()
                        .and_then(|b| crate::skill_description::read_description(b, &root, &path)),
                });
            }
        }
    }
    out
}

/// Resolves a skill per the rules in 6.4: a global profile sees only global
/// skills; a project profile sees project then global (project shadows
/// global); an explicit scope settles the question.
pub fn resolve_skill(
    root: &Path,
    profile_scope: ProfileScope,
    s: &SkillRef,
) -> Result<ResolvedSkillPath, ProfileError> {
    let candidates: Vec<ProfileScope> = match profile_scope {
        ProfileScope::Global => {
            if s.scope == ProfileScope::Project {
                return Err(ProfileError::ScopeForbidden(format!(
                    "global profile cannot use project skill `{}`",
                    s.name
                )));
            }
            vec![ProfileScope::Global]
        }
        ProfileScope::Project => match s.scope {
            ProfileScope::Project => vec![ProfileScope::Project],
            ProfileScope::Global => vec![ProfileScope::Global],
            ProfileScope::Auto => vec![ProfileScope::Project, ProfileScope::Global],
        },
        ProfileScope::Auto => vec![ProfileScope::Project, ProfileScope::Global],
    };

    // The skill name must be a single safe segment (no `/`, `..`, absolute
    // paths): otherwise `dir.join(name)` could escape the skills root and an
    // arbitrary directory could be read/removed/overwritten.
    crate::profile::validate_profile_name(&s.name)
        .map_err(|e| ProfileError::Invalid(format!("skill name `{}`: {e}", s.name)))?;

    for scope in candidates {
        if let Some(dir) = scope_dir(root, scope)? {
            match locate(&dir, &s.name)? {
                Located::Absent => {}
                Located::Outside => {
                    return Err(ProfileError::ScopeForbidden(format!(
                        "skill `{}` resolves outside its skills root",
                        s.name
                    )));
                }
                Located::Inside(canonical_path) => {
                    return Ok(ResolvedSkillPath {
                        name: s.name.clone(),
                        scope,
                        canonical_path,
                    });
                }
            }
        }
    }
    Err(ProfileError::SkillMissing(s.name.clone()))
}

/// Idempotently bridges `<claude_parent>/<name>` -> `<skills_parent>/<name>`
/// with symlinks for each skill. Real (non-symlink) directories with the same
/// name are left untouched - a diagnostic is returned instead.
pub fn ensure_claude_bridge(skills_parent: &Path, claude_parent: &Path) -> Vec<String> {
    let mut notes = Vec::new();
    let Ok(entries) = std::fs::read_dir(skills_parent) else {
        return notes;
    };
    for entry in entries.filter_map(Result::ok) {
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        if let Some(note) = bridge_one(&entry.path(), claude_parent) {
            notes.push(note);
        }
    }
    notes
}

/// Bridges the one skill folder `target` into `claude_parent` with a symlink
/// of the same name, by the rules of [`ensure_claude_bridge`]: a correct
/// link is kept, our own dangling link is repaired, anything else is left
/// alone and reported. Returns the diagnostic, if any.
pub fn bridge_one(target: &Path, claude_parent: &Path) -> Option<String> {
    let name = target.file_name()?.to_string_lossy().to_string();
    let link = claude_parent.join(&name);
    match std::fs::symlink_metadata(&link) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let points_here = std::fs::read_link(&link)
                .map(|t| t == target)
                .unwrap_or(false);
            if points_here {
                // Correct bridge - idempotent, nothing to do.
                None
            } else if std::fs::metadata(&link).is_err() {
                // A dangling link - this is our own orphaned bridge: fix it by
                // pointing it back at the canon.
                let _ = std::fs::remove_file(&link);
                crate::fsutil::symlink(target, &link)
                    .err()
                    .map(|e| format!("could not repair dangling bridge for skill `{name}`: {e}"))
            } else {
                // A valid link, but pointing elsewhere - not ours, leave it alone.
                Some(format!(
                    "skill `{name}` is bridged elsewhere in {}; left as is",
                    claude_parent.display()
                ))
            }
        }
        Ok(_) => Some(format!(
            "skill `{name}` already exists as a real entry in {}; not bridged",
            claude_parent.display()
        )),
        Err(_) => std::fs::create_dir_all(claude_parent)
            .and_then(|_| crate::fsutil::symlink(target, &link))
            .err()
            .map(|e| format!("could not bridge skill `{name}`: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn list_available_returns_project_skills_and_skips_invalid_names() {
        let root = tempdir().unwrap();
        let skills = root.path().join(".agents/skills");
        for name in ["alpha", "beta"] {
            std::fs::create_dir_all(skills.join(name)).unwrap();
        }
        // An invalid segment (space, uppercase) must not appear.
        std::fs::create_dir_all(skills.join("Bad Name")).unwrap();
        // A stray file (not a directory) is not a skill.
        std::fs::write(skills.join("notaskill.txt"), "x").unwrap();

        let out = list_available(root.path(), ProfileScope::Project);
        let names: Vec<&str> = out.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"alpha"));
        assert!(names.contains(&"beta"));
        assert!(!names.contains(&"Bad Name"));
        assert!(!names.contains(&"notaskill.txt"));
        // Project skills are tagged as such.
        for s in &out {
            if s.name == "alpha" || s.name == "beta" {
                assert_eq!(s.scope, "project");
            }
        }
    }

    fn list_in_described(dirs: &[(ProfileScope, PathBuf)]) -> Vec<AvailableSkill> {
        list_in(dirs, true)
    }

    fn named_tempdir() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("apb-skills-test-")
            .tempdir()
            .unwrap()
    }

    fn project_ref(name: &str) -> SkillRef {
        SkillRef {
            name: name.to_string(),
            scope: ProfileScope::Project,
        }
    }

    /// The listing names exactly what resolution accepts: a linked skill
    /// directory inside the root is both listed and resolved, one leading
    /// out of it is neither, and it still shadows the global one.
    #[cfg(unix)]
    #[test]
    fn the_listing_matches_resolution_for_linked_skill_dirs() {
        let root = named_tempdir();
        let outside = named_tempdir();
        let global = named_tempdir();
        let skills = root.path().join(".agents/skills");
        std::fs::create_dir_all(skills.join("real")).unwrap();
        std::fs::create_dir_all(root.path().join("vendored/inner")).unwrap();
        std::fs::create_dir_all(outside.path().join("away")).unwrap();
        std::fs::create_dir_all(global.path().join("away")).unwrap();
        std::fs::create_dir_all(global.path().join("shared")).unwrap();
        // Inside the root: a link to a sibling inside the skills root, and a
        // link to a directory of the repository outside the skills root.
        std::os::unix::fs::symlink(skills.join("real"), skills.join("linked")).unwrap();
        std::os::unix::fs::symlink(root.path().join("vendored/inner"), skills.join("vendored"))
            .unwrap();
        std::os::unix::fs::symlink(outside.path().join("away"), skills.join("away")).unwrap();
        std::os::unix::fs::symlink(root.path().join("nowhere"), skills.join("dangling")).unwrap();

        let out = list_in_described(&[
            (ProfileScope::Project, skills.clone()),
            (ProfileScope::Global, global.path().to_path_buf()),
        ]);
        let listed: Vec<(&str, &str)> = out
            .iter()
            .map(|s| (s.name.as_str(), s.scope.as_str()))
            .collect();
        assert_eq!(
            listed,
            [
                ("linked", "project"),
                ("real", "project"),
                ("shared", "global")
            ]
        );
        for name in ["linked", "real"] {
            assert!(resolve_skill(root.path(), ProfileScope::Project, &project_ref(name)).is_ok());
        }
        for name in ["vendored", "away"] {
            assert!(
                matches!(
                    resolve_skill(root.path(), ProfileScope::Project, &project_ref(name)),
                    Err(ProfileError::ScopeForbidden(_))
                ),
                "{name} resolves"
            );
        }
        assert!(matches!(
            resolve_skill(root.path(), ProfileScope::Project, &project_ref("dangling")),
            Err(ProfileError::SkillMissing(_))
        ));
    }

    #[test]
    fn a_listed_skill_carries_its_front_matter_description() {
        let root = named_tempdir();
        let skills = root.path().join("skills");
        let write = |name: &str, body: &str| {
            std::fs::create_dir_all(skills.join(name)).unwrap();
            std::fs::write(skills.join(name).join("SKILL.md"), body).unwrap();
        };
        write(
            "plain",
            "---\nname: plain\ndescription: Reviews   a diff\n  for bugs.\n---\n# Body\n",
        );
        write(
            "folded",
            "---\nname: folded\ndescription: >\n  Ships the service\n  to production.\n---\n",
        );
        write("none", "---\nname: none\n---\nno description here\n");
        write("open", "---\ndescription: never closed\n");
        write(
            "body-only",
            "# Just a body\ndescription: not front matter\n",
        );
        let long = "word ".repeat(100);
        write("long", &format!("---\ndescription: {long}\n---\n"));
        // A huge file still gives the description from its head.
        write(
            "huge",
            &format!(
                "---\ndescription: Big skill\n---\n{}",
                "x".repeat(4 * 1024 * 1024)
            ),
        );
        std::fs::create_dir_all(skills.join("missing")).unwrap();

        let out = list_in_described(&[(ProfileScope::Project, skills)]);
        let description = |name: &str| {
            out.iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("{name} not listed"))
                .description
                .clone()
        };
        assert_eq!(
            description("plain").as_deref(),
            Some("Reviews a diff for bugs.")
        );
        assert_eq!(
            description("folded").as_deref(),
            Some("Ships the service to production.")
        );
        assert_eq!(description("huge").as_deref(), Some("Big skill"));
        for name in ["none", "open", "body-only", "missing"] {
            assert_eq!(description(name), None, "{name}");
        }
        let long = description("long").unwrap();
        assert!(long.chars().count() <= DESCRIPTION_MAX_CHARS, "{long}");
        assert!(long.ends_with("..."), "{long}");
        assert!(!long.contains("  "));
        // The field is left out when absent.
        let none = serde_json::to_value(out.iter().find(|s| s.name == "none").unwrap()).unwrap();
        assert!(none.get("description").is_none(), "{none}");
    }

    /// A `SKILL.md` that is a link is not followed: no description.
    #[cfg(unix)]
    #[test]
    fn a_linked_skill_file_gives_no_description() {
        let root = named_tempdir();
        let skills = root.path().join("skills");
        std::fs::create_dir_all(skills.join("linked-file")).unwrap();
        std::fs::write(
            root.path().join("elsewhere.md"),
            "---\ndescription: x\n---\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(
            root.path().join("elsewhere.md"),
            skills.join("linked-file/SKILL.md"),
        )
        .unwrap();
        let out = list_in_described(&[(ProfileScope::Project, skills)]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].description, None);
    }

    /// A `SKILL.md` that is a directory or a FIFO is not read (and a FIFO
    /// never blocks the listing): the skill is listed without description.
    #[cfg(unix)]
    #[test]
    fn a_skill_file_that_is_not_a_regular_file_gives_no_description() {
        let root = named_tempdir();
        let skills = root.path().join("skills");
        std::fs::create_dir_all(skills.join("dir-file/SKILL.md")).unwrap();
        std::fs::create_dir_all(skills.join("fifo-file")).unwrap();
        let fifo = std::ffi::CString::new(
            skills
                .join("fifo-file/SKILL.md")
                .to_string_lossy()
                .as_bytes(),
        )
        .unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let out = list_in_described(&[(ProfileScope::Project, skills)]);
        let listed: Vec<(&str, Option<&str>)> = out
            .iter()
            .map(|s| (s.name.as_str(), s.description.as_deref()))
            .collect();
        assert_eq!(listed, [("dir-file", None), ("fifo-file", None)]);
    }

    /// The names-only listing opens no `SKILL.md`: same names, no
    /// descriptions.
    #[test]
    fn the_names_only_listing_matches_without_descriptions() {
        let root = named_tempdir();
        let skill = root.path().join(".agents/skills/alpha");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "---\ndescription: A\n---\n").unwrap();
        let dirs = [(ProfileScope::Project, root.path().join(".agents/skills"))];
        let described = list_in(&dirs, true);
        let named = list_in(&dirs, false);
        assert_eq!(described[0].description.as_deref(), Some("A"));
        assert_eq!(named.len(), 1);
        assert_eq!(named[0].name, "alpha");
        assert_eq!(named[0].description, None);
    }

    /// A refused project `skills_dir` is reported in the words resolution
    /// refuses a project skill with; a global profile is not concerned.
    #[test]
    fn a_refused_skills_dir_is_reported_like_resolution_refuses_it() {
        let root = named_tempdir();
        std::fs::create_dir_all(root.path().join(".apb")).unwrap();
        std::fs::write(
            root.path().join(".apb/config.yaml"),
            "skills_dir: ../elsewhere\n",
        )
        .unwrap();
        let refusal = skills_dir_refusal(root.path(), ProfileScope::Project).unwrap();
        assert!(
            refusal.contains("points outside the repository"),
            "{refusal}"
        );
        assert_eq!(skills_dir_refusal(root.path(), ProfileScope::Global), None);
        let resolved = resolve_skill(root.path(), ProfileScope::Project, &project_ref("any"));
        assert_eq!(resolved.unwrap_err().to_string(), refusal);
        assert!(
            !search_dirs(root.path(), ProfileScope::Project)
                .iter()
                .any(|(s, _)| *s == ProfileScope::Project)
        );
    }

    /// A link to the skills root itself is no skill: neither listed nor
    /// resolved.
    #[cfg(unix)]
    #[test]
    fn a_link_to_the_skills_root_itself_is_outside() {
        let root = named_tempdir();
        let skills = root.path().join(".agents/skills");
        std::fs::create_dir_all(skills.join("real")).unwrap();
        std::os::unix::fs::symlink(".", skills.join("self")).unwrap();
        let out = list_in_described(&[(ProfileScope::Project, skills)]);
        let names: Vec<&str> = out.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["real"]);
        assert!(matches!(
            resolve_skill(root.path(), ProfileScope::Project, &project_ref("self")),
            Err(ProfileError::ScopeForbidden(_))
        ));
    }

    /// The description is read beneath the skills root as a regular file
    /// with one link: a hard-linked `SKILL.md` gives none.
    #[cfg(unix)]
    #[test]
    fn a_hard_linked_skill_file_gives_no_description() {
        let root = named_tempdir();
        let skills = root.path().join("skills");
        std::fs::create_dir_all(skills.join("linked")).unwrap();
        std::fs::write(root.path().join("other.md"), "---\ndescription: x\n---\n").unwrap();
        std::fs::hard_link(root.path().join("other.md"), skills.join("linked/SKILL.md")).unwrap();
        let out = list_in_described(&[(ProfileScope::Project, skills)]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].description, None);
    }
}
