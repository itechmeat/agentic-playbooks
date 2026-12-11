//! The classification that decides which CI jobs a change needs
//! (`.github/ci-paths.txt`, read by `scripts/ci-changes.sh` in the `changes`
//! job of `ci.yml`).
//!
//! A path classified too low skips a job its change needed, and nothing
//! else would notice: every tracked path must reach an explicit rule, and
//! everything compiled in, embedded, packed into a crate or opened from the
//! repository by a Rust source must be in a class that runs the Linux tests
//! and the crate check. Those checks read the rules through a copy of the
//! script's matcher in this file, so they run on every platform. The script
//! needs bash 4 and GNU timeout, so the tests that run it (the matcher
//! against this copy, the fail-closed inputs, the draft rule and the
//! workflow glue) run on Linux only, where the `changes` job runs it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root")
}

/// The tracked files; `None` (with a note) only outside CI without a checkout.
fn tracked() -> Option<Vec<String>> {
    let mut cmd = Command::new("git");
    for (k, _) in std::env::vars_os() {
        if k.as_encoded_bytes().starts_with(b"GIT_") {
            cmd.env_remove(k);
        }
    }
    let out = cmd
        .args(["-c", "safe.directory=*", "-C"])
        .arg(repo_root())
        .args(["ls-files", "-z"])
        .output();
    match out {
        Ok(o) if o.status.success() && !o.stdout.is_empty() => Some(
            String::from_utf8(o.stdout)
                .expect("utf-8 paths")
                .split('\0')
                .filter(|p| !p.is_empty())
                .map(str::to_string)
                .collect(),
        ),
        other if std::env::var_os("CI").is_some() => {
            panic!("the CI path classification cannot be checked: {other:?}")
        }
        other => {
            eprintln!("the CI path classification was not checked: {other:?}");
            None
        }
    }
}

const JOBS: [&str; 8] = [
    "web",
    "lint",
    "test_linux",
    "journal_corpus",
    "crates",
    "msrv",
    "test_macos",
    "prose",
];

fn set(jobs: &[&str]) -> BTreeSet<String> {
    jobs.iter().map(|s| s.to_string()).collect()
}

/// Every job but `prose`: what `full` runs and what the script runs when it
/// cannot classify (test-linux runs the prose lint).
fn full() -> BTreeSet<String> {
    let mut all = set(&JOBS);
    all.remove("prose");
    all
}

// A copy of the script's rules reader and matcher.

struct Rules {
    /// `(pattern, class)` in file order; the first match wins.
    patterns: Vec<(String, String)>,
    jobs: BTreeMap<String, BTreeSet<String>>,
}

fn rules() -> Rules {
    let text = std::fs::read_to_string(repo_root().join(".github/ci-paths.txt")).expect("rules");
    parse_rules(&text)
}

/// The script's `load_rules`: it refuses what the script refuses (a
/// whitespace-only line, a pattern with `[` or a backslash), so the two
/// matchers never read a rule differently.
fn parse_rules(text: &str) -> Rules {
    let mut patterns = Vec::new();
    let mut jobs = BTreeMap::new();
    for line in text.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let words: Vec<&str> = line.split_whitespace().collect();
        assert!(words.len() > 1, "rule without a class: {line:?}");
        if words[0] == "jobs" {
            assert!(words.len() > 2, "{line}");
            let named: BTreeSet<String> = words[2..].iter().map(|s| s.to_string()).collect();
            assert!(named.iter().all(|j| JOBS.contains(&j.as_str())), "{line}");
            jobs.insert(words[1].to_string(), named);
        } else {
            assert_eq!(words.len(), 2, "a pattern takes one class: {line}");
            assert!(
                !words[0].contains(['[', '\\']),
                "a pattern may not hold [ or \\: {line}"
            );
            patterns.push((words[0].to_string(), words[1].to_string()));
        }
    }
    for (p, class) in &patterns {
        assert!(
            jobs.contains_key(class),
            "class {class} of {p} has no jobs line"
        );
    }
    Rules { patterns, jobs }
}

/// Bash `[[ s == p ]]` for the glob subset a rule may hold: `*` and `?`
/// (`[` and a backslash are refused by both readers).
fn glob(p: &[char], s: &[char]) -> bool {
    match p.first() {
        None => s.is_empty(),
        Some('*') => (0..=s.len()).any(|i| glob(&p[1..], &s[i..])),
        Some('?') => !s.is_empty() && glob(&p[1..], &s[1..]),
        Some(x) => s.first() == Some(x) && glob(&p[1..], &s[1..]),
    }
}

impl Rules {
    /// The rule that takes a path, as the script's `match_rule`.
    fn rule_of(&self, path: &str) -> Option<&(String, String)> {
        let slashes = path.matches('/').count();
        self.patterns.iter().find(|(p, _)| {
            if p.ends_with('/') {
                path.starts_with(p.as_str())
            } else {
                p.matches('/').count() == slashes
                    && glob(
                        &p.chars().collect::<Vec<_>>(),
                        &path.chars().collect::<Vec<_>>(),
                    )
            }
        })
    }

    fn class_of(&self, path: &str) -> &str {
        self.rule_of(path).map_or("full", |(_, c)| c.as_str())
    }
}

#[test]
fn the_copy_of_the_matcher_reads_globs_as_bash_does() {
    let m = |p: &str, s: &str| {
        glob(
            &p.chars().collect::<Vec<_>>(),
            &s.chars().collect::<Vec<_>>(),
        )
    };
    assert!(m("docs/*.md", "docs/a.md"));
    assert!(m("docs/?.md", "docs/a.md"));
    assert!(!m("docs/?.md", "docs/ab.md"));
    assert!(!m("docs/*.md", "docs/a.txt"));
}

#[test]
#[should_panic(expected = "a pattern may not hold [")]
fn the_copy_of_the_reader_refuses_a_bracket() {
    parse_rules("jobs full web\njobs prose prose\ndocs/[a-c].md prose\n");
}

#[test]
#[should_panic(expected = "a pattern may not hold [")]
fn the_copy_of_the_reader_refuses_a_backslash() {
    parse_rules("jobs full web\njobs prose prose\ndocs/a\\*.md prose\n");
}

#[test]
#[should_panic(expected = "rule without a class")]
fn the_copy_of_the_reader_refuses_a_whitespace_only_line() {
    parse_rules("jobs full web\n   \ndocs/ full\n");
}

#[test]
fn every_tracked_path_reaches_an_explicit_rule() {
    let Some(files) = tracked() else { return };
    let rules = rules();
    let unruled: Vec<&String> = files
        .iter()
        .filter(|p| rules.rule_of(p).is_none())
        .collect();
    assert!(
        unruled.is_empty(),
        "classify these paths in .github/ci-paths.txt (an unknown path runs everything, \
         but a new top-level path is classified on purpose):\n{unruled:?}"
    );
}

/// The prose lint runs on every change: a class names test-linux (which runs
/// it with the suite) or the prose job, never both, and `full` is every job
/// but prose, which is also what the script runs when it cannot classify.
#[test]
fn every_class_runs_the_prose_lint_once_and_full_is_the_fail_closed_set() {
    let rules = rules();
    for (class, jobs) in &rules.jobs {
        assert!(
            jobs.contains("test_linux") != jobs.contains("prose"),
            "class {class} runs the prose lint exactly once: {jobs:?}"
        );
    }
    assert_eq!(
        rules.jobs["full"],
        full(),
        "`full` runs every job but prose"
    );
    let script =
        std::fs::read_to_string(repo_root().join("scripts/ci-changes.sh")).expect("script");
    let array = |name: &str| -> BTreeSet<String> {
        let line = script
            .lines()
            .find(|l| l.starts_with(&format!("{name}=(")))
            .unwrap_or_else(|| panic!("{name} in the script"));
        line[name.len() + 2..line.len() - 1]
            .split_whitespace()
            .map(str::to_string)
            .collect()
    };
    assert_eq!(array("JOBS"), set(&JOBS), "the script knows every job");
    assert_eq!(array("FULL_JOBS"), full(), "the fail-closed set is `full`");
}

#[test]
fn the_rules_name_every_job_the_script_and_the_workflow_know() {
    let ci: yaml_serde::Value = yaml_serde::from_str(
        &std::fs::read_to_string(repo_root().join(".github/workflows/ci.yml")).expect("ci.yml"),
    )
    .expect("parse ci.yml");
    let outputs: BTreeSet<String> = ci
        .get("jobs")
        .and_then(|j| j.get("changes"))
        .and_then(|j| j.get("outputs"))
        .and_then(yaml_serde::Value::as_mapping)
        .expect("changes outputs")
        .iter()
        .map(|(k, v)| {
            let k = k.as_str().expect("key").to_string();
            assert_eq!(
                v.as_str(),
                Some(format!("${{{{ steps.classify.outputs.{k} }}}}").as_str()),
                "the output {k} is the script's own"
            );
            k
        })
        .collect();
    let mut expected = set(&JOBS);
    expected.insert("draft_skipped_macos".into());
    assert_eq!(outputs, expected, "one output per job and the draft flag");
}

// What Rust sources open from the repository. A string literal is a path
// into the repository when the code before it in its statement anchors it:
// `include_str!(`/`include_bytes!(` (the file's folder), `CARGO_MANIFEST_DIR`
// (the crate's folder, the literals after it joined in order, so
// `concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/X.md")` and
// `.join("../..").join("docs/X.md")` resolve), or `repo_root(` and
// `workspace_root(` (the repository). A literal that is itself a tracked
// path with a folder in it counts too when its statement opens a path
// (`join(`, `Path::new(`, a read). A literal that names a scratch file
// (`dir.path().join("CLAUDE.md")`) or a message that names a document
// reads nothing from the repository.

/// One string literal: where it starts (its quote or `r`), where it ends
/// (after its closing quote) and its content.
struct Lit {
    at: usize,
    end: usize,
    text: String,
}

/// Every string literal; `code` is the source with comments blanked, for
/// the context before a literal.
fn literals(src: &str) -> (Vec<Lit>, String) {
    let b = src.as_bytes();
    let mut code = b.to_vec();
    let mut out = Vec::new();
    let ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'/' if b.get(i + 1) == Some(&b'/') => {
                while i < b.len() && b[i] != b'\n' {
                    code[i] = b' ';
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                let end = src[i + 2..].find("*/").map_or(b.len(), |e| i + 2 + e + 2);
                for c in &mut code[i..end] {
                    if *c != b'\n' {
                        *c = b' ';
                    }
                }
                i = end;
            }
            b'\'' => {
                if b.get(i + 1) == Some(&b'\\') {
                    // Past the quote, the backslash and the escaped
                    // character, so `'\''` ends at its own closing quote.
                    i += 3;
                    while i < b.len() && b[i] != b'\'' {
                        i += 1;
                    }
                    i += 1;
                } else if b.get(i + 2) == Some(&b'\'') {
                    i += 3;
                } else {
                    i += 1;
                }
            }
            b'r' if (i == 0
                || !ident(b[i - 1])
                || (b[i - 1] == b'b' && (i < 2 || !ident(b[i - 2]))))
                && matches!(b.get(i + 1), Some(b'"') | Some(b'#')) =>
            {
                let mut j = i + 1;
                while b.get(j) == Some(&b'#') {
                    j += 1;
                }
                if b.get(j) != Some(&b'"') {
                    i += 1;
                    continue;
                }
                let hashes = j - i - 1;
                let close = format!("\"{}", "#".repeat(hashes));
                let start = j + 1;
                let end = src[start..].find(&close).map_or(b.len(), |e| start + e);
                let after = (end + close.len()).min(b.len());
                out.push(Lit {
                    at: i,
                    end: after,
                    text: src[start..end].to_string(),
                });
                i = after;
            }
            b'"' => {
                let start = i + 1;
                let mut j = start;
                while j < b.len() && b[j] != b'"' {
                    j += if b[j] == b'\\' { 2 } else { 1 };
                }
                let end = j.min(b.len());
                out.push(Lit {
                    at: i,
                    end: (end + 1).min(b.len()),
                    text: src[start..end].to_string(),
                });
                i = end + 1;
            }
            _ => i += 1,
        }
    }
    (out, String::from_utf8_lossy(&code).into_owned())
}

/// Lexical `..` and `.` resolution; a symlink is resolved later.
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// `code[from..to]` without whitespace, `from` moved to a char boundary.
fn squeezed(code: &str, from: usize, to: usize) -> String {
    let to = to.min(code.len());
    let from = (from.min(to)..to)
        .find(|i| code.is_char_boundary(*i))
        .unwrap_or(to);
    code[from..to]
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect()
}

/// The last `n` characters of `code[..at]` that are not whitespace, however
/// much whitespace (a blanked comment included) sits between them.
fn tokens_before(code: &str, at: usize, n: usize) -> String {
    let at = (0..=at.min(code.len()))
        .rev()
        .find(|i| code.is_char_boundary(*i))
        .unwrap_or(0);
    let mut tail: Vec<char> = code[..at]
        .chars()
        .rev()
        .filter(|c| !c.is_whitespace())
        .take(n)
        .collect();
    tail.reverse();
    tail.into_iter().collect()
}

/// The `include_str!` and `include_bytes!` targets of a source, relative to
/// its folder: a literal, or a `concat!` of literals only. Each is
/// `(first literal, last literal, path)`.
fn include_targets(lits: &[Lit], code: &str) -> Vec<(usize, usize, String)> {
    let mut out = Vec::new();
    let mut k = 0;
    while k < lits.len() {
        // Long enough for the longest form, `include_bytes!(concat!(`.
        let before = tokens_before(code, lits[k].at, 32);
        let direct = before.ends_with("include_str!(") || before.ends_with("include_bytes!(");
        let concat = before.ends_with("include_str!(concat!(")
            || before.ends_with("include_bytes!(concat!(");
        if !direct && !concat {
            k += 1;
            continue;
        }
        let mut path = lits[k].text.clone();
        let mut last = k;
        if concat {
            while last + 1 < lits.len() && squeezed(code, lits[last].end, lits[last + 1].at) == ","
            {
                last += 1;
                path.push_str(&lits[last].text);
            }
            let next = lits.get(last + 1).map_or(code.len(), |l| l.at);
            let rest = squeezed(code, lits[last].end, next);
            if !(rest.starts_with(')') || rest.starts_with(",)")) {
                // A part that is not a literal: nothing to resolve.
                k = last + 1;
                continue;
            }
        }
        out.push((k, last, path));
        k = last + 1;
    }
    out
}

/// `(source, name)`: a literal in a source that anchors paths at the
/// repository or its crate, equal to a tracked path, that names a scratch
/// file the source writes in a folder of its own, never one it reads from
/// the repository.
const SCRATCH: [(&str, &str); 1] = [
    // A scratch project's README.
    ("crates/apb-cli/tests/suite/eval_cli_test.rs", "README.md"),
];

/// The paths a Rust file's literals open, absolute but not yet resolved.
fn opened_paths(root: &Path, file: &Path, src: &str, tracked: &BTreeSet<String>) -> Vec<PathBuf> {
    let (lits, code) = literals(src);
    let dir = file.parent().expect("dir");
    let crate_dir = {
        let mut d = dir.to_path_buf();
        while !d.join("Cargo.toml").exists() && d.pop() && d.starts_with(root) {}
        d
    };
    let mut out = Vec::new();
    let mut in_include = vec![false; lits.len()];
    for (first, last, path) in include_targets(&lits, &code) {
        out.push(dir.join(path));
        in_include[first..=last].fill(true);
    }
    // A file that anchors a path at the repository or its crate may bind
    // the anchor or the name first and join them later (`let root =
    // repo_root();`, `const DOC: &str = "docs/X.md";`): there, every
    // literal that names a tracked file is a read.
    let anchored = ["repo_root(", "workspace_root(", "CARGO_MANIFEST_DIR"]
        .iter()
        .any(|a| code.contains(a));
    for (k, lit) in lits.iter().enumerate() {
        let (at, text) = (lit.at, lit.text.as_str());
        if in_include[k]
            || text.is_empty()
            || text.chars().any(char::is_whitespace)
            || text == "CARGO_MANIFEST_DIR"
        {
            continue;
        }
        let name = text.trim_start_matches("./");
        let scratch = SCRATCH
            .iter()
            .any(|(source, n)| *n == name && file.ends_with(source));
        if anchored && tracked.contains(name) && !scratch {
            out.push(root.join(name));
        }
        // The statement before the literal, at most 600 bytes of it.
        let from = at.saturating_sub(600);
        let mut from = (from..at).find(|i| code.is_char_boundary(*i)).unwrap_or(at);
        if let Some(semi) = code[from..at].rfind(';') {
            from += semi + 1;
        }
        let ctx = &code[from..at];
        // Only the end of a chain is opened: `.join("docs").join("X.md")`
        // opens X.md, not the folder.
        let next = lits.get(k + 1).map_or(code.len(), |l| l.at);
        let after: String = squeezed(&code, lit.end.min(next), next)
            .chars()
            .filter(|c| *c != ')')
            .collect();
        if after.starts_with(".join(") || after == "," {
            continue;
        }
        // The literals of the statement after an anchor, joined in order.
        let joined = |anchor_at: usize, base: &Path| -> PathBuf {
            let mut p = base.to_path_buf();
            for l in &lits[..=k] {
                if l.at > anchor_at && !l.text.is_empty() && l.text != "CARGO_MANIFEST_DIR" {
                    p.push(l.text.trim_start_matches('/'));
                }
            }
            p
        };
        if let Some(a) = ctx.rfind("CARGO_MANIFEST_DIR") {
            out.push(joined(from + a, &crate_dir));
        }
        for anchor in ["repo_root(", "workspace_root("] {
            if let Some(a) = ctx.rfind(anchor) {
                out.push(joined(from + a, root));
            }
        }
        const OPENS: [&str; 8] = [
            "join(",
            "Path::new(",
            "PathBuf::from(",
            "read_to_string(",
            "fs::read(",
            "open(",
            "canonicalize(",
            "exists(",
        ];
        if text.contains('/') && tracked.contains(name) && OPENS.iter().any(|o| ctx.contains(o)) {
            out.push(root.join(name));
        }
    }
    out
}

/// The files a crate's manifest packs from outside `src/`: its `readme`
/// and the plain entries of its `include` (a `dir/**` entry is the folder),
/// relative to the crate. Only the `[package]` table counts, an `include`
/// array is read to its closing `]` across lines, and a `#` comment outside
/// a quoted string is ignored.
fn manifest_packs(manifest: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut table = "";
    let mut open: Option<String> = None;
    for raw in manifest.lines() {
        let line = &raw[..unquoted(raw, '#').unwrap_or(raw.len())];
        let line = line.trim();
        if let Some(array) = open.as_mut() {
            array.push_str(line);
            array.push('\n');
            if unquoted(line, ']').is_some() {
                quoted_entries(array, &mut out);
                open = None;
            }
            continue;
        }
        if line.starts_with('[') {
            table = line;
            continue;
        }
        if table != "[package]" {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key.trim() {
            "readme" => quoted_entries(value, &mut out),
            "include" if unquoted(value, ']').is_none() => open = Some(value.to_string()),
            "include" => quoted_entries(value, &mut out),
            _ => {}
        }
    }
    assert!(open.is_none(), "an include array that does not close");
    out
}

/// The byte offset of the first `c` outside a double-quoted string.
fn unquoted(line: &str, c: char) -> Option<usize> {
    let mut quoted = false;
    let mut escaped = false;
    for (i, ch) in line.char_indices() {
        if escaped {
            escaped = false;
        } else if quoted && ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            quoted = !quoted;
        } else if !quoted && ch == c {
            return Some(i);
        }
    }
    None
}

/// The plain quoted entries of a value (a `dir/**` entry is the folder).
fn quoted_entries(value: &str, out: &mut Vec<String>) {
    for (i, part) in value.split('"').enumerate() {
        if i % 2 == 1 {
            let entry = part.strip_suffix("/**").unwrap_or(part);
            if !entry.contains(['*', '?', '[']) {
                out.push(entry.to_string());
            }
        }
    }
}

/// The tracked files a path covers: itself, or the files below it. A path
/// that does not exist covers nothing; `strict` makes that a failure (an
/// `include_str!` target or an embedded link that does not resolve).
fn covered(root: &Path, files: &[String], target: &Path, strict: bool) -> Vec<String> {
    let real = match target.canonicalize() {
        Ok(r) => r,
        Err(e) if strict => panic!("{} does not resolve: {e}", target.display()),
        Err(_) => match normalize(target).canonicalize() {
            Ok(r) => r,
            Err(_) => return Vec::new(),
        },
    };
    let Ok(rel) = real.strip_prefix(root) else {
        return Vec::new();
    };
    let rel = rel.to_string_lossy().to_string();
    if rel.is_empty() {
        // The repository itself: a base, not a read.
        return Vec::new();
    }
    let prefix = format!("{rel}/");
    files
        .iter()
        .filter(|f| **f == rel || f.starts_with(&prefix))
        .cloned()
        .collect()
}

#[test]
fn the_scan_finds_what_a_source_opens_and_not_what_it_only_names() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().canonicalize().expect("root");
    let krate = root.join("crates/x");
    std::fs::create_dir_all(krate.join("tests")).expect("mkdir");
    std::fs::write(krate.join("Cargo.toml"), "").expect("write");
    let file = krate.join("tests/t.rs");
    let tracked: BTreeSet<String> = ["docs/A.md", "docs/B.md", "README.md"]
        .into_iter()
        .map(str::to_string)
        .collect();
    let rel = |src: &str| -> BTreeSet<String> {
        opened_paths(&root, &file, src, &tracked)
            .into_iter()
            .map(|p| {
                normalize(&p)
                    .strip_prefix(&root)
                    .expect("inside")
                    .to_string_lossy()
                    .to_string()
            })
            .collect()
    };
    let one = |s: &str| -> BTreeSet<String> { [s.to_string()].into_iter().collect() };
    assert_eq!(
        rel("const T: &str = include_str!(\n    \"../../../docs/A.md\"\n);"),
        one("docs/A.md"),
        "a wrapped include_str!"
    );
    assert_eq!(
        rel(&format!(
            "const T: &str = include_str!(/* {} */ \"../../../docs/B.md\");",
            "x".repeat(120)
        )),
        one("docs/B.md"),
        "a long block comment before the literal"
    );
    assert_eq!(
        rel("let p = concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/../../docs/A.md\");"),
        one("docs/A.md"),
        "concat! of CARGO_MANIFEST_DIR"
    );
    assert_eq!(
        rel(
            "let t = read_to_string(\n    Path::new(env!(\"CARGO_MANIFEST_DIR\"))\n        .join(\"../..\")\n        .join(\"README.md\"),\n);"
        ),
        one("README.md"),
        "a join chain from CARGO_MANIFEST_DIR"
    );
    assert_eq!(
        rel("let t = fs::read(repo_root().join(\"docs\").join(\"A.md\"));"),
        one("docs/A.md"),
        "only the end of a chain"
    );
    assert_eq!(
        rel("let p = concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/../..\", \"/docs/B.md\");"),
        one("docs/B.md"),
        "only the last part of a concat!"
    );
    assert_eq!(
        rel("let t = fs::read(repo_root().join(\"CLAUDE.md\"));"),
        one("CLAUDE.md"),
        "a root file through repo_root()"
    );
    assert_eq!(
        rel("let t = fs::read(root.join(\"docs/B.md\"));"),
        one("docs/B.md"),
        "a tracked path with a folder"
    );
    assert!(
        rel("std::fs::write(dir.path().join(\"CLAUDE.md\"), \"x\"); // repo_root(\"README.md\")\nassert!(msg.contains(\"see docs/A.md\"));\nassert!(text.contains(\"docs/B.md\"));")
            .is_empty(),
        "a scratch file, a comment and a message read nothing"
    );
    assert_eq!(
        rel("let root = repo_root();\nlet t = std::fs::read_to_string(root.join(\"README.md\"));"),
        one("README.md"),
        "a root file through a bound root"
    );
    assert_eq!(
        rel(
            "const DOC: &str = \"docs/A.md\";\nfn f() { let _ = fs::read_to_string(repo_root().join(DOC)); }"
        ),
        one("docs/A.md"),
        "a path through a const"
    );
    assert_eq!(
        rel("const T: &str = include_str!(concat!(\"../../../docs/\", \"A.md\"));"),
        one("docs/A.md"),
        "an include_str! of a concat! of literals"
    );
    assert_eq!(
        rel("const T: &[u8] = include_bytes!(\"../../../docs/A B.md\");"),
        one("docs/A B.md"),
        "an include whose name holds a space"
    );
    assert_eq!(
        rel("let q = ['\\'', '\"'];\nconst T: &str = include_str!(\"../../../docs/B.md\");"),
        one("docs/B.md"),
        "an escaped quote char keeps the scan in step"
    );
}

#[test]
fn every_scratch_exception_names_a_literal_of_its_source() {
    for (source, name) in SCRATCH {
        let text = std::fs::read_to_string(repo_root().join(source)).expect(source);
        assert!(
            literals(&text).0.iter().any(|l| l.text == name),
            "{source} no longer names {name}: drop the exception"
        );
    }
}

#[test]
fn only_real_rust_embed_attributes_name_a_folder() {
    let src = "// #[folder = \"commented\"]\nconst S: &str = \"#[folder = \\\"quoted\\\"]\";\n#[derive(RustEmbed)]\n#[folder = \"real/dir\"]\nstruct A;";
    assert_eq!(code_folders(src), vec!["real/dir".to_string()]);
}

#[test]
fn a_manifest_packs_its_readme_and_plain_include_entries() {
    let m = "[package]\nname = \"x\"\nreadme = \"README.md\"\ninclude = [\"src/**\", \"embedded/**\", \"LICENSE\", \"a/*.md\"]\n";
    assert_eq!(
        manifest_packs(m),
        ["README.md", "src", "embedded", "LICENSE"].map(str::to_string)
    );
}

#[test]
fn a_manifest_include_array_is_read_across_lines_in_the_package_table_only() {
    let m = "[package]\nname = \"x\" # \"not/a/path\"\ninclude = [\n  \"src/**\",\n  # \"commented/out\"\n  \"dashboard/**\", # \"also/not\"\n  \"LICENSE\",\n]\n\n[package.metadata.x]\ninclude = [\"elsewhere\"]\n";
    assert_eq!(
        manifest_packs(m),
        ["src", "dashboard", "LICENSE"].map(str::to_string)
    );
}

#[test]
fn a_link_or_include_that_does_not_resolve_fails_the_scan() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().canonicalize().expect("root");
    let missing = root.join("gone.md");
    let strict = std::panic::catch_unwind(|| covered(&root, &[], &missing, true));
    assert!(
        strict.is_err(),
        "a strict target that does not resolve panics"
    );
    assert!(covered(&root, &[], &missing, false).is_empty());
}

#[test]
fn nothing_compiled_in_embedded_or_read_by_a_source_is_prose() {
    let Some(files) = tracked() else { return };
    let root = repo_root();
    let rules = rules();
    let tracked_set: BTreeSet<String> = files.iter().cloned().collect();
    let mut read: BTreeSet<String> = BTreeSet::new();
    for rel in &files {
        let path = root.join(rel);
        // Every link under crates/ (the embedded links, a crate's LICENSE):
        // each must resolve.
        if rel.starts_with("crates/")
            && std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink())
        {
            read.extend(covered(&root, &files, &path, true));
        }
        // What a crate's manifest packs: each must resolve.
        if rel.starts_with("crates/")
            && rel.matches('/').count() == 2
            && rel.ends_with("/Cargo.toml")
        {
            let manifest = std::fs::read_to_string(&path).expect("manifest");
            for entry in manifest_packs(&manifest) {
                read.extend(covered(
                    &root,
                    &files,
                    &path.parent().expect("dir").join(entry),
                    true,
                ));
            }
        }
        // Every Rust source but this file (its literals are test data) and
        // the prose lint (it reads every document; it is what the prose
        // job runs).
        if !rel.ends_with(".rs")
            || rel.ends_with("/ci_paths_test.rs")
            || rel.ends_with("/prose_lint_test.rs")
        {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        for target in opened_paths(&root, &path, &text, &tracked_set) {
            read.extend(covered(&root, &files, &target, false));
        }
        // An include_str!/include_bytes! target must resolve.
        let (lits, code) = literals(&text);
        for (_, _, target) in include_targets(&lits, &code) {
            read.extend(covered(
                &root,
                &files,
                &path.parent().expect("dir").join(target),
                true,
            ));
        }
        // A rust-embed folder must resolve.
        let crate_dir: PathBuf = rel.split('/').take(2).collect();
        for folder in code_folders(&text) {
            read.extend(covered(
                &root,
                &files,
                &root.join(&crate_dir).join(folder),
                true,
            ));
        }
    }
    let read: Vec<String> = read.into_iter().collect();
    assert!(
        read.iter().any(|f| f == "docs/HOWTO-authoring.md")
            && read.iter().any(|f| f == "docs/MCP.md")
            && read.iter().any(|f| f == "llms.txt")
            && read.iter().any(|f| f.starts_with("bundled/")),
        "the scan finds what is known to be compiled in or read: {read:?}"
    );
    // Such a file needs the tests and the crate packing to run on its own
    // change, whatever its class is called.
    let needs = set(&["test_linux", "crates"]);
    let short: Vec<String> = read
        .iter()
        .filter(|p| {
            rules
                .jobs
                .get(rules.class_of(p))
                .is_none_or(|jobs| !needs.is_subset(jobs))
        })
        .map(|p| format!("{p} (rule {})", rules.rule_of(p).map_or("-", |r| &r.0)))
        .collect();
    assert!(
        short.is_empty(),
        "compiled in, embedded, packed or read by a source, so its class in .github/ci-paths.txt must run test_linux and crates:\n{}",
        short.join("\n")
    );
}

/// The `#[folder = "..."]` attributes of rust-embed, outside comments and
/// string literals.
fn code_folders(text: &str) -> Vec<String> {
    let (lits, code) = literals(text);
    lits.iter()
        .filter(|l| squeezed(&code, l.at.saturating_sub(40), l.at).ends_with("#[folder="))
        .map(|l| l.text.clone())
        .collect()
}

// The script itself, on Linux (bash 4 and GNU timeout).

#[cfg(target_os = "linux")]
mod script {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;

    fn script() -> PathBuf {
        repo_root().join("scripts/ci-changes.sh")
    }

    fn run(args: &[&str], stdin: &[u8], env: &[(&str, &Path)]) -> String {
        let mut cmd = Command::new("bash");
        cmd.arg(script())
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("run the script");
        // Written from its own thread: the script answers while it reads,
        // and a full output pipe would otherwise stop both sides.
        let mut pipe = child.stdin.take().expect("stdin");
        let input = stdin.to_vec();
        let writer = std::thread::spawn(move || pipe.write_all(&input));
        let out = child.wait_with_output().expect("wait");
        // A script that refuses its rules answers without reading stdin.
        match writer.join().expect("writer") {
            Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => panic!("write stdin: {e}"),
            _ => {}
        }
        assert!(
            out.status.success(),
            "ci-changes.sh {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).expect("utf-8 output")
    }

    fn nul(paths: &[&str]) -> Vec<u8> {
        paths
            .iter()
            .flat_map(|p| [p.as_bytes(), b"\0"].concat())
            .collect()
    }

    /// The parsed output: wanted jobs, the draft flag and the error line.
    /// Every job, the flag and `class` appear exactly once.
    struct Out {
        want: BTreeSet<String>,
        draft_skipped: bool,
        error: Option<String>,
    }

    fn parse(out: &str) -> Out {
        let mut want = BTreeSet::new();
        let mut seen = BTreeSet::new();
        let mut error = None;
        let mut draft_skipped = None;
        for line in out.lines() {
            let (k, v) = line.split_once('=').expect("key=value");
            assert!(seen.insert(k.to_string()), "{k} twice: {out}");
            match k {
                "error" => error = Some(v.to_string()),
                "class" => {}
                "draft_skipped_macos" => {
                    assert!(v == "true" || v == "false", "{line}");
                    draft_skipped = Some(v == "true");
                }
                _ => {
                    assert!(JOBS.contains(&k), "unknown output {k}");
                    assert!(v == "true" || v == "false", "{line}");
                    if v == "true" {
                        want.insert(k.to_string());
                    }
                }
            }
        }
        for job in JOBS {
            assert!(seen.contains(job), "{job} has a line: {out}");
        }
        assert!(seen.contains("class"), "{out}");
        Out {
            want,
            draft_skipped: draft_skipped.expect("draft_skipped_macos line"),
            error,
        }
    }

    #[test]
    fn the_script_and_the_copy_of_its_matcher_agree_on_every_tracked_path() {
        let Some(files) = tracked() else { return };
        let rules = rules();
        let input: Vec<u8> = files
            .iter()
            .flat_map(|p| [p.as_bytes(), b"\0"].concat())
            .collect();
        let explained: Vec<(String, String, String)> = run(&["explain"], &input, &[])
            .split('\0')
            .filter(|r| !r.is_empty())
            .map(|r| {
                let mut f = r.splitn(3, '\t');
                let class = f.next().expect("class").to_string();
                let rule = f.next().expect("rule").to_string();
                let path = f.next().expect("path").to_string();
                (class, rule, path)
            })
            .collect();
        assert_eq!(explained.len(), files.len());
        for ((class, rule, path), file) in explained.iter().zip(&files) {
            assert_eq!(path, file);
            let mine = rules.rule_of(path);
            assert_eq!(rule, mine.map_or("-", |r| r.0.as_str()), "{path}");
            assert_eq!(class, rules.class_of(path), "{path}");
        }
    }

    #[test]
    fn what_cannot_be_told_apart_runs_everything() {
        for (what, input, args) in [
            ("an unknown path", nul(&["new-top-level-file"]), vec![]),
            ("an empty change", Vec::new(), vec![]),
            ("--all", nul(&["docs/CLI.md"]), vec!["--all"]),
            (
                "a rename out of crates/ (both sides are listed)",
                nul(&["crates/apb-core/notes.md", "docs/notes.md"]),
                vec![],
            ),
            ("a deep unknown path", nul(&["src/README.md"]), vec![]),
        ] {
            let out = parse(&run(&args, &input, &[]));
            assert_eq!(out.want, full(), "{what}");
            assert_eq!(out.error, None, "{what}");
            assert!(!out.draft_skipped, "{what}");
        }
    }

    #[test]
    fn a_rules_file_that_does_not_read_runs_everything() {
        let temp = tempfile::tempdir().expect("tempdir");
        let missing = temp.path().join("missing.txt");
        let write = |name: &str, text: &str| {
            let p = temp.path().join(name);
            std::fs::write(&p, text).expect("write");
            p
        };
        let bad = write("bad.txt", "jobs full web\ndocs/ prose\n");
        let unknown_job = write("unknown-job.txt", "jobs full web deploy\n");
        // A bracket or a backslash, in a glob or a folder rule, and a
        // whitespace-only line: the copy of the reader refuses them too.
        let bracket = write(
            "bracket.txt",
            "jobs full web\njobs prose prose\ndocs/[a-c].md prose\n",
        );
        let folder_bracket = write(
            "folder-bracket.txt",
            "jobs full web\njobs prose prose\ndocs/[a/]/ prose\n",
        );
        let backslash = write(
            "backslash.txt",
            "jobs full web\njobs prose prose\ndocs/\\*.md prose\n",
        );
        let blank = write(
            "blank.txt",
            "jobs full web\njobs prose prose\n  \ndocs/ prose\n",
        );
        for rules in [
            &missing,
            &bad,
            &unknown_job,
            &bracket,
            &folder_bracket,
            &backslash,
            &blank,
        ] {
            let out = run(
                &["--draft"],
                &nul(&["docs/CLI.md"]),
                &[("CI_PATHS_FILE", rules)],
            );
            let parsed = parse(&out);
            assert_eq!(parsed.want, full(), "{}: {out}", rules.display());
            assert!(parsed.error.is_some(), "{out}");
            assert!(
                !parsed.draft_skipped,
                "fail closed runs macOS on a draft too"
            );
        }
    }

    #[test]
    fn a_change_runs_the_union_of_its_classes() {
        let prose = set(&["prose"]);
        let docs_read = set(&["test_linux", "crates"]);
        let web = set(&["web", "lint", "crates", "test_linux"]);
        for (what, paths, expected) in [
            (
                "plain text",
                vec!["docs/CLI.md", "README.md"],
                prose.clone(),
            ),
            (
                "an openspec change",
                vec!["openspec/project.md"],
                prose.clone(),
            ),
            (
                "spaces and a newline in a path",
                vec!["docs/a b/c\nd.md"],
                prose.clone(),
            ),
            (
                "a document compiled in",
                vec!["docs/HOWTO-authoring.md"],
                docs_read.clone(),
            ),
            ("llms.txt", vec!["llms.txt"], docs_read.clone()),
            (
                "a compiled document and plain text",
                vec!["docs/MCP.md", "docs/CLI.md"],
                docs_read.clone(),
            ),
            ("the dashboard", vec!["web/src/lib/x.ts"], web.clone()),
            // Its dependencies and bundler settings reach the macOS jobs'
            // native packages.
            ("the dashboard's manifest", vec!["web/package.json"], full()),
            ("the dashboard's lock file", vec!["web/bun.lock"], full()),
            ("the bundler settings", vec!["web/vite.config.ts"], full()),
            (
                "the dashboard and a compiled document",
                vec!["web/src/lib/x.ts", "docs/MCP.md"],
                web.union(&docs_read).cloned().collect(),
            ),
            (
                "a test fixture under crates/",
                vec!["crates/apb-core/tests/fixtures/valid.yaml", "docs/CLI.md"],
                full(),
            ),
            ("a workflow", vec![".github/workflows/ci.yml"], full()),
            ("the rules file", vec![".github/ci-paths.txt"], full()),
            ("this script", vec!["scripts/ci-changes.sh"], full()),
        ] {
            let out = parse(&run(&[], &nul(&paths), &[]));
            assert_eq!(out.want, expected, "{what}");
            assert_eq!(out.error, None, "{what}");
            assert!(!out.draft_skipped, "{what}");
        }
    }

    #[test]
    fn a_draft_leaves_only_the_macos_leg_out_and_says_so() {
        let out = parse(&run(
            &["--draft"],
            &nul(&["crates/apb-core/src/lib.rs"]),
            &[],
        ));
        let mut expected = full();
        expected.remove("test_macos");
        assert_eq!(out.want, expected);
        assert!(
            out.draft_skipped,
            "the aggregate must learn the leg was left out"
        );
        // A change that never wanted macOS loses nothing on a draft.
        let out = parse(&run(&["--draft"], &nul(&["docs/CLI.md"]), &[]));
        assert_eq!(out.want, set(&["prose"]));
        assert!(!out.draft_skipped);
        let out = parse(&run(&["--draft"], &nul(&["web/src/x.ts"]), &[]));
        assert!(!out.draft_skipped);
        // An empty change is `full`, so a draft leaves the macOS leg out
        // and says so: its run fails the aggregate, as any draft's that
        // wanted the leg does.
        let out = parse(&run(&["--draft"], &[], &[]));
        let mut expected = full();
        expected.remove("test_macos");
        assert_eq!(out.want, expected);
        assert!(out.draft_skipped);
    }

    #[test]
    fn a_workflow_output_that_cannot_be_written_fails_the_job() {
        let temp = tempfile::tempdir().expect("tempdir");
        let workflow = |args: &[&Path]| {
            Command::new("bash")
                .arg(script())
                .arg("workflow")
                .args(args)
                .current_dir(repo_root())
                .env("EVENT", "push")
                .stdin(Stdio::null())
                .output()
                .expect("run workflow")
                .status
        };
        // An output file in a folder that does not exist: the job fails
        // (and the aggregate with it) rather than pass with no outputs.
        let status = workflow(&[&temp.path().join("missing/output")]);
        assert!(!status.success(), "{status}");
        // No output file named.
        assert_eq!(workflow(&[]).code(), Some(2));
        // The same run with a writable file succeeds.
        let output = temp.path().join("output");
        assert!(workflow(&[&output]).success());
        assert_eq!(
            parse(&std::fs::read_to_string(&output).expect("output")).want,
            full()
        );
    }

    // The glue of `workflow` end to end: a scratch repository whose HEAD is
    // a real merge commit, a stand-in `gh` that logs its calls, and a
    // stand-in `git` that can fail one subcommand.

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .current_dir(dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout)
            .expect("utf-8")
            .trim()
            .to_string()
    }

    struct Sim {
        temp: tempfile::TempDir,
        work: PathBuf,
        bin: PathBuf,
    }

    fn write_exe(path: &Path, body: &str) {
        std::fs::write(path, body).expect("write");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }

    impl Sim {
        /// A base and a pull request head that adds `files`, checked out as
        /// the merge commit a pull request run sees.
        fn new(files: &[&str]) -> Sim {
            let temp = tempfile::tempdir().expect("tempdir");
            let work = temp.path().join("work");
            std::fs::create_dir_all(work.join("scripts")).expect("mkdir");
            std::fs::create_dir_all(work.join(".github")).expect("mkdir");
            std::fs::copy(
                repo_root().join(".github/ci-paths.txt"),
                work.join(".github/ci-paths.txt"),
            )
            .expect("rules");
            std::fs::copy(script(), work.join("scripts/ci-changes.sh")).expect("script");
            git(&work, &["init", "-q"]);
            git(&work, &["add", "-A"]);
            git(&work, &["commit", "-qm", "base"]);
            git(&work, &["checkout", "-qb", "pr"]);
            for f in files {
                let p = work.join(f);
                std::fs::create_dir_all(p.parent().expect("dir")).expect("mkdir");
                std::fs::write(&p, "x\n").expect("write");
            }
            git(&work, &["add", "-A"]);
            git(&work, &["commit", "-qm", "change"]);
            git(&work, &["checkout", "-q", "--detach", "main"]);
            git(&work, &["merge", "-q", "--no-ff", "-m", "merge", "pr"]);
            let bin = temp.path().join("bin");
            std::fs::create_dir_all(&bin).expect("mkdir");
            let sim = Sim { temp, work, bin };
            sim.gh("exit 1");
            sim
        }

        /// The stand-in `gh`: logs its arguments, then runs `body`.
        fn gh(&self, body: &str) {
            let log = self.temp.path().join("gh.log");
            write_exe(
                &self.bin.join("gh"),
                &format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$*\" >>'{}'\n{body}\n",
                    log.display()
                ),
            );
        }

        fn gh_calls(&self) -> String {
            std::fs::read_to_string(self.temp.path().join("gh.log")).unwrap_or_default()
        }

        /// A `git` that fails `diff` and passes everything else on.
        fn git_failing_diff(&self) {
            let real = String::from_utf8(
                Command::new("sh")
                    .args(["-c", "command -v git"])
                    .output()
                    .expect("which git")
                    .stdout,
            )
            .expect("utf-8");
            write_exe(
                &self.bin.join("git"),
                &format!(
                    "#!/bin/sh\n[ \"$1\" = diff ] && exit 128\nexec '{}' \"$@\"\n",
                    real.trim()
                ),
            );
        }

        /// Runs `workflow` as the `changes` job does for a pull request
        /// into main: the output file and the log (stdout and stderr).
        fn run(&self, env: &[(&str, &str)]) -> (String, String) {
            self.run_unset(env, &[])
        }

        /// As `run`, with the variables of `unset` removed.
        fn run_unset(&self, env: &[(&str, &str)], unset: &[&str]) -> (String, String) {
            let output = self.temp.path().join("output");
            std::fs::write(&output, "").expect("output");
            let path = format!(
                "{}:{}",
                self.bin.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let mut cmd = Command::new("bash");
            cmd.args(["scripts/ci-changes.sh", "workflow"])
                .arg(&output)
                .current_dir(&self.work)
                .env("PATH", path)
                .env("EVENT", "pull_request")
                .env("BASE_REF", "main")
                .env("DRAFT", "false")
                .env("PR", "338")
                .env("REPO", "o/r")
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE");
            for (k, v) in env {
                cmd.env(k, v);
            }
            for k in unset {
                cmd.env_remove(k);
            }
            let out = cmd.output().expect("run workflow");
            let log = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(out.status.success(), "{log}");
            (std::fs::read_to_string(&output).expect("output"), log)
        }
    }

    #[test]
    fn the_workflow_classifies_the_merge_commit_and_asks_the_api_about_a_draft() {
        let code = Sim::new(&["crates/x/lib.rs"]);
        let (out, log) = code.run(&[]);
        let parsed = parse(&out);
        assert_eq!(parsed.want, full(), "{log}");
        assert_eq!(parsed.error, None, "{log}");
        assert!(code.gh_calls().is_empty(), "not a draft: no API call");

        // The event says draft and the API agrees: macOS is left out, said so.
        code.gh("echo true");
        let (out, log) = code.run(&[("DRAFT", "true")]);
        let parsed = parse(&out);
        let mut no_macos = full();
        no_macos.remove("test_macos");
        assert_eq!(parsed.want, no_macos, "{log}");
        assert!(parsed.draft_skipped, "{log}");
        assert_eq!(
            code.gh_calls().trim(),
            "api repos/o/r/pulls/338 --jq .draft"
        );

        // A re-run of a draft's run after the pull request was marked ready:
        // the stored event says draft, the API says not.
        for answer in [
            "echo false",
            "echo null",
            "echo 'true false'",
            "exit 1",
            "echo true; exit 1",
        ] {
            code.gh(answer);
            let parsed = parse(&code.run(&[("DRAFT", "true")]).0);
            assert_eq!(parsed.want, full(), "gh: {answer}");
            assert!(!parsed.draft_skipped, "gh: {answer}");
        }

        // A pull request that is not named is never looked up.
        let calls = code.gh_calls().lines().count();
        code.gh("echo true");
        for (pr, repo) in [
            ("", "o/r"),
            ("0", "o/r"),
            ("1;x", "o/r"),
            ("338", "o/r?x=1"),
            ("338", ""),
        ] {
            let parsed = parse(&code.run(&[("DRAFT", "true"), ("PR", pr), ("REPO", repo)]).0);
            assert_eq!(parsed.want, full(), "{pr} {repo}");
        }
        assert_eq!(code.gh_calls().lines().count(), calls, "no lookup");

        // A push to main runs everything, draft flag or not.
        let parsed = parse(&code.run(&[("EVENT", "push"), ("DRAFT", "true")]).0);
        assert_eq!(parsed.want, full());
        assert_eq!(parsed.error, None);

        // A text-only pull request runs the prose job alone.
        let text = Sim::new(&["docs/CLI.md"]);
        let parsed = parse(&text.run(&[]).0);
        assert_eq!(parsed.want, set(&["prose"]));
    }

    #[test]
    fn a_pull_request_into_another_branch_runs_everything() {
        // A text-only head on top of another branch: its diff against that
        // branch is prose, but its checks would count for a pull request of
        // the same head into main.
        let text = Sim::new(&["docs/CLI.md"]);
        assert_eq!(parse(&text.run(&[]).0).want, set(&["prose"]), "into main");
        for base in ["feature", "", "Main", "main ", "refs/heads/main", "main/x"] {
            let (out, log) = text.run(&[("BASE_REF", base)]);
            let parsed = parse(&out);
            assert_eq!(parsed.want, full(), "base {base:?}: {log}");
            assert_eq!(parsed.error, None, "base {base:?}");
            assert!(!parsed.draft_skipped, "base {base:?}");
            assert!(log.contains("does not target main"), "{log}");
        }
        let parsed = parse(&text.run_unset(&[], &["BASE_REF"]).0);
        assert_eq!(parsed.want, full(), "no base ref");

        // The draft rule applies as it does to any `full` change: the API
        // confirms a draft, the macOS leg is left out and said so.
        text.gh("echo true");
        let (out, log) = text.run(&[("BASE_REF", "feature"), ("DRAFT", "true")]);
        let parsed = parse(&out);
        let mut no_macos = full();
        no_macos.remove("test_macos");
        assert_eq!(parsed.want, no_macos, "{log}");
        assert!(parsed.draft_skipped, "{log}");
        text.gh("echo false");
        let parsed = parse(&text.run(&[("BASE_REF", "feature"), ("DRAFT", "true")]).0);
        assert_eq!(parsed.want, full());
        assert!(!parsed.draft_skipped);
    }

    #[test]
    fn every_failure_of_the_workflow_runs_everything_and_exits_zero() {
        let sim = Sim::new(&["docs/CLI.md"]);
        sim.gh("echo true");
        // The diff does not read after the merge commit did.
        sim.git_failing_diff();
        let (out, log) = sim.run(&[("DRAFT", "true")]);
        let parsed = parse(&out);
        assert_eq!(parsed.want, full(), "{log}");
        assert!(parsed.error.is_some(), "{log}");
        assert!(!parsed.draft_skipped, "{log}");
        std::fs::remove_file(sim.bin.join("git")).expect("rm git");

        // No temporary file.
        let (out, log) = sim.run(&[("TMPDIR", "/nonexistent/apb-ci-paths")]);
        let parsed = parse(&out);
        assert_eq!(parsed.want, full(), "{log}");
        assert!(parsed.error.is_some(), "{log}");

        // HEAD is a single-parent commit, not a merge.
        git(&sim.work, &["checkout", "-q", "--detach", "pr"]);
        let (out, log) = sim.run(&[("DRAFT", "true")]);
        let parsed = parse(&out);
        assert_eq!(parsed.want, full(), "{log}");
        assert!(parsed.error.is_some(), "{log}");
        assert!(!parsed.draft_skipped);

        // Not a repository at all.
        std::fs::remove_dir_all(sim.work.join(".git")).expect("rm .git");
        let parsed = parse(&sim.run(&[]).0);
        assert_eq!(parsed.want, full());
        assert!(parsed.error.is_some());
    }

    #[test]
    fn a_file_name_cannot_write_an_output_line() {
        // A newline in a name followed by what would be an output line.
        let sim = Sim::new(&["docs/x\ntest_macos=false\nprose=false.md"]);
        let (out, log) = sim.run(&[]);
        let parsed = parse(&out);
        assert_eq!(parsed.want, set(&["prose"]), "{out}\n{log}");
        assert!(!out.contains(".md"), "no path reaches the output: {out}");
        let sim = Sim::new(&["crates/x/lib.rs", "docs/y\ntest_macos=false"]);
        let parsed = parse(&sim.run(&[]).0);
        assert_eq!(parsed.want, full());
    }
}
