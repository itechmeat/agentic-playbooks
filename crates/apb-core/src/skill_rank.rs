//! Picking skills for a role: a deterministic lexical ranking of the skills
//! a profile could bind ([`crate::skills::list_available`]) against the
//! role's text, and the closest names to one that does not resolve. No
//! model and no network: the same inputs always give the same order.

use std::collections::BTreeSet;

use crate::skills::AvailableSkill;

/// The candidates of a ranking, best first, and how many were left out by
/// the limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RankedSkills {
    pub skills: Vec<AvailableSkill>,
    pub omitted: usize,
}

/// Words too common to tell one skill from another.
const STOP_WORDS: &[&str] = &[
    "all", "and", "any", "are", "can", "does", "for", "from", "has", "have", "into", "its", "not",
    "one", "our", "that", "the", "their", "them", "then", "this", "use", "used", "uses", "using",
    "when", "with", "you", "your",
];

/// The distinct lower-case words of `text` worth matching: alphanumeric
/// runs of at least three characters that are not stop words.
fn tokens(text: &str) -> BTreeSet<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.chars().count() >= 3 && !STOP_WORDS.contains(t))
        .map(str::to_string)
        .collect()
}

/// Two words match when equal, or when the shorter one (at least four
/// characters) starts the longer one ("review" and "reviewer").
fn words_match(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    short.chars().count() >= 4 && long.starts_with(short)
}

/// How well a skill fits the role words: two points for each role word its
/// name matches, one for each its description matches.
fn score(role: &BTreeSet<String>, skill: &AvailableSkill) -> usize {
    let name = tokens(&skill.name);
    let description = tokens(skill.description.as_deref().unwrap_or_default());
    role.iter()
        .map(|w| {
            if name.iter().any(|n| words_match(w, n)) {
                2
            } else if description.iter().any(|d| words_match(w, d)) {
                1
            } else {
                0
            }
        })
        .sum()
}

/// Ranks `inventory` for a role described by `role_text` (a profile's name
/// and role prompt, or a search phrase): best fit first, by the word
/// overlap of the role text with each skill's name and description; among
/// equal fits project skills before global ones, then by name (so without
/// role words: project skills, then global ones, each by name). At most
/// `limit` are kept; `omitted` counts the rest.
pub fn rank(role_text: &str, inventory: &[AvailableSkill], limit: usize) -> RankedSkills {
    let role = tokens(role_text);
    let mut scored: Vec<(bool, usize, &AvailableSkill)> = inventory
        .iter()
        .map(|s| (s.scope != "project", score(&role, s), s))
        .collect();
    scored.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then(a.0.cmp(&b.0))
            .then(a.2.name.cmp(&b.2.name))
            .then(a.2.scope.cmp(&b.2.scope))
    });
    let omitted = scored.len().saturating_sub(limit);
    RankedSkills {
        skills: scored
            .into_iter()
            .take(limit)
            .map(|(_, _, s)| s.clone())
            .collect(),
        omitted,
    }
}

/// The edit distance between two names, in characters.
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cur = row[j + 1];
            row[j + 1] = (prev + usize::from(ca != *cb)).min(row[j] + 1).min(cur + 1);
            prev = cur;
        }
    }
    row[b.len()]
}

/// Up to `n` names of `inventory` closest to `name`: a name sharing a word
/// with it first, then by edit distance, then alphabetically. Names farther
/// than half their own length that share no word are left out.
pub fn closest(name: &str, inventory: &[AvailableSkill], n: usize) -> Vec<String> {
    let wanted = tokens(&name.replace(':', " "));
    let mut near: Vec<(bool, usize, &str)> = inventory
        .iter()
        .map(|s| {
            let shares = tokens(&s.name)
                .iter()
                .any(|t| wanted.iter().any(|w| words_match(w, t)));
            (!shares, distance(name, &s.name), s.name.as_str())
        })
        .filter(|(no_share, d, candidate)| !*no_share || *d <= candidate.chars().count() / 2)
        .collect();
    near.sort();
    near.dedup_by(|a, b| a.2 == b.2);
    near.into_iter()
        .take(n)
        .map(|(_, _, s)| s.to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skill(name: &str, scope: &str, description: Option<&str>) -> AvailableSkill {
        AvailableSkill {
            name: name.to_string(),
            scope: scope.to_string(),
            description: description.map(str::to_string),
        }
    }

    fn inventory() -> Vec<AvailableSkill> {
        vec![
            skill("zeta-notes", "global", Some("Write release notes")),
            skill("code-review", "global", Some("Review a diff for bugs")),
            skill("deploy", "project", Some("Ship the service to production")),
            skill("api-review", "project", None),
            skill("alpha", "project", None),
        ]
    }

    /// The best fit comes first whatever its scope: a matching global skill
    /// outranks project skills that do not match; among equal fits a
    /// project skill comes before a global one, then by name.
    #[test]
    fn the_best_fit_comes_first_and_the_project_breaks_ties() {
        let ranked = rank("reviewer: reviews every diff for bugs", &inventory(), 10);
        let names: Vec<&str> = ranked.skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            ["code-review", "api-review", "alpha", "deploy", "zeta-notes"]
        );
        assert_eq!(ranked.omitted, 0);
        // A limit below the non-matching project skills keeps the fit.
        let top = rank("release notes", &inventory(), 1);
        assert_eq!(top.skills[0].name, "zeta-notes");
        assert_eq!(top.omitted, 4);
    }

    #[test]
    fn the_ranking_is_stable_and_counts_what_the_limit_leaves_out() {
        let mut shuffled = inventory();
        shuffled.reverse();
        let a = rank("release notes writer", &inventory(), 3);
        let b = rank("release notes writer", &shuffled, 3);
        assert_eq!(a, b);
        assert_eq!(a.skills.len(), 3);
        assert_eq!(a.omitted, 2);
        // No role words: project first, then by name.
        let plain = rank("", &inventory(), 10);
        let names: Vec<&str> = plain.skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            ["alpha", "api-review", "deploy", "code-review", "zeta-notes"]
        );
    }

    #[test]
    fn closest_names_prefer_a_shared_word_then_the_edit_distance() {
        let inv = inventory();
        assert_eq!(closest("code-reviw", &inv, 5)[0], "code-review");
        let near = closest("superpowers:review", &inv, 5);
        assert!(near.contains(&"code-review".to_string()), "{near:?}");
        assert!(near.contains(&"api-review".to_string()), "{near:?}");
        assert!(!near.contains(&"zeta-notes".to_string()), "{near:?}");
        assert!(closest("qqqqqqqq", &inv, 5).is_empty());
    }
}
