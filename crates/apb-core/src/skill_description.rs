//! The one-line description of a skill, read from the `description:` key
//! of its `SKILL.md` front matter for the skill inventory
//! ([`crate::skills::list_available`]).
//!
//! The front matter is scanned line by line, never handed to the general
//! YAML parser: the file is repository content, and a scan of a bounded
//! head is linear in its size whatever anchors and aliases it holds. The
//! scan reads a plain scalar (with its indented continuation lines), a
//! single- or double-quoted one and a folded or literal block; an alias
//! gives no description.

use std::path::Path;

use crate::fsutil::beneath::{Beneath, CappedRead};

/// The most characters of a skill description a listing carries.
pub const DESCRIPTION_MAX_CHARS: usize = 160;

/// The most bytes of a `SKILL.md` read for its description: the head of
/// the file, where the front matter lives.
const SKILL_HEAD_BYTES: u64 = 8 * 1024;

/// The description of the skill at `skill_dir`, a canonical path strictly
/// inside the canonical skills root `root` that `beneath` is anchored at:
/// its `SKILL.md`, reached with no link followed at any component, a
/// regular file with one link (a link, a hard link, a directory, a FIFO or
/// a device gives none), read only up to [`SKILL_HEAD_BYTES`].
pub(crate) fn read_description(beneath: &Beneath, root: &Path, skill_dir: &Path) -> Option<String> {
    let rel = skill_dir.strip_prefix(root).ok()?;
    let mut segs = Vec::new();
    for c in rel.components() {
        match c {
            std::path::Component::Normal(seg) => segs.push(seg.to_str()?),
            _ => return None,
        }
    }
    if segs.is_empty() {
        return None;
    }
    segs.push("SKILL.md");
    match beneath.read_regular_head(&segs.join("/"), SKILL_HEAD_BYTES) {
        Ok(CappedRead::Read { bytes, .. }) => description_of(&String::from_utf8_lossy(&bytes)),
        _ => None,
    }
}

/// The lines between a leading `---` line and the next `---` or `...`
/// (the YAML document end); None when the head does not open or close a
/// front matter.
fn front_matter(head: &str) -> Option<Vec<&str>> {
    let mut lines = head.trim_start_matches('\u{feff}').lines();
    if lines.next()?.trim_end() != "---" {
        return None;
    }
    let mut front = Vec::new();
    for line in lines {
        if matches!(line.trim_end(), "---" | "...") {
            return Some(front);
        }
        front.push(line);
    }
    None
}

/// The lines that continue a top-level key's value: blank or indented,
/// up to the next line that starts at the first column.
fn continuation<'a>(lines: &[&'a str]) -> Vec<&'a str> {
    lines
        .iter()
        .take_while(|l| l.trim().is_empty() || l.starts_with([' ', '\t']))
        .copied()
        .collect()
}

/// `value` without its leading anchor (`&name`) and tag (`!tag`).
fn without_properties(mut value: &str) -> &str {
    while value.starts_with(['&', '!']) {
        value = value
            .split_once(char::is_whitespace)
            .map_or("", |(_, rest)| rest)
            .trim_start();
    }
    value
}

/// The character of a `\x`, `\u` or `\U` escape: `digits` hex digits
/// read from `chars`, a control character read as a space; None for a
/// digit that is not hex or a code that is no character.
fn hex_escape(chars: &mut impl Iterator<Item = char>, digits: usize) -> Option<char> {
    let mut code = 0u32;
    for _ in 0..digits {
        code = code * 16 + chars.next()?.to_digit(16)?;
    }
    let c = char::from_u32(code)?;
    Some(if c.is_control() { ' ' } else { c })
}

/// A quoted scalar that opens with `quote` at the start of `text`, up to
/// its closing quote; None when it never closes or holds an escape YAML
/// does not define. A double-quoted one takes YAML's backslash escapes: the
/// hex and unicode ones decode (a control character reads as a space), the
/// named ones read as a space, `\"`, `\\`, `\/`, `\ ` and an escaped tab
/// as themselves, and an escaped line break joins the lines with nothing.
/// A single-quoted one takes a doubled quote.
fn quoted(text: &str, quote: char) -> Option<String> {
    let mut out = String::new();
    let mut chars = text.chars().skip(1);
    while let Some(c) = chars.next() {
        match c {
            '\\' if quote == '"' => match chars.next()? {
                '\n' => {}
                'x' => out.push(hex_escape(&mut chars, 2)?),
                'u' => out.push(hex_escape(&mut chars, 4)?),
                'U' => out.push(hex_escape(&mut chars, 8)?),
                'n' | 't' | 'r' | '0' | 'a' | 'b' | 'e' | 'f' | 'v' | 'N' | '_' | 'L' | 'P' => {
                    out.push(' ')
                }
                literal @ ('"' | '\\' | '/' | ' ' | '\t') => out.push(literal),
                _ => return None,
            },
            c if c == quote => {
                if quote == '\'' && chars.clone().next() == Some('\'') {
                    chars.next();
                    out.push('\'');
                } else {
                    return Some(out);
                }
            }
            c => out.push(c),
        }
    }
    None
}

/// A plain scalar's text on one line, without a comment: one that starts
/// the line, or one after a space or a tab.
fn plain(line: &str) -> &str {
    let line = line.trim();
    if line.starts_with('#') {
        return "";
    }
    let cut = line
        .match_indices('#')
        .find(|(i, _)| line[..*i].ends_with([' ', '\t']))
        .map_or(line.len(), |(i, _)| i);
    line[..cut].trim()
}

/// The value of the top-level `description:` key, or None: the key must be
/// followed by a space, a tab or the end of the line.
fn description_line<'a>(front: &[&'a str]) -> Option<(usize, &'a str)> {
    front.iter().enumerate().find_map(|(i, l)| {
        l.strip_prefix("description:")
            .filter(|rest| rest.is_empty() || rest.starts_with([' ', '\t']))
            .map(|rest| (i, rest))
    })
}

/// The `description:` of a `SKILL.md` head on one line (whitespace
/// collapsed) and cut to [`DESCRIPTION_MAX_CHARS`]. None without a closed
/// front matter, without a top-level `description:` key, for an alias or
/// an unclosed quote, or without any text. A value that starts on the
/// next line is read the same way as one on the key's line.
pub(crate) fn description_of(head: &str) -> Option<String> {
    let front = front_matter(head)?;
    let (at, first) = description_line(&front)?;
    let rest = &front[at + 1..];
    // The key line without its anchor or tag, its end kept for a quoted
    // value; when only a comment or nothing is left, the value starts on the
    // first later line that is not blank, a comment or a lone anchor or tag
    // (at any column), and must be indented to belong to the key.
    let first = without_properties(first.trim_start());
    let (first, more) = if plain_or_marked(first).is_empty() {
        let mut start = 0;
        loop {
            let line = *rest.get(start)?;
            start += 1;
            if plain_or_marked(line).is_empty() {
                continue;
            }
            if !line.starts_with([' ', '\t']) {
                return None;
            }
            let value = without_properties(line.trim_start());
            if !plain_or_marked(value).is_empty() {
                break (value, continuation(&rest[start..]));
            }
        }
    } else {
        (first, continuation(rest))
    };
    let text = if first.starts_with('*') {
        return None;
    } else if first.starts_with(['"', '\'']) {
        // Only the indentation of a continuation line goes: an escaped space
        // at a line end stays a space.
        let whole = std::iter::once(first)
            .chain(more.iter().map(|l| l.trim_start()))
            .collect::<Vec<_>>()
            .join("\n");
        quoted(&whole, first.chars().next()?)?
    } else if first.starts_with(['>', '|']) {
        more.join(" ")
    } else {
        std::iter::once(plain(first))
            .chain(more.iter().map(|l| plain(l)))
            .collect::<Vec<_>>()
            .join(" ")
    };
    one_line(&text)
}

/// The value on the key's line, trimmed, with a comment-only value read as
/// empty; a quoted value is kept whole (its `#` is text).
fn plain_or_marked(value: &str) -> &str {
    let value = value.trim();
    if value.starts_with('#') { "" } else { value }
}

/// `text` with its whitespace collapsed, cut to [`DESCRIPTION_MAX_CHARS`]
/// characters (the cut marked `...`); None when nothing is left.
fn one_line(text: &str) -> Option<String> {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        return None;
    }
    if line.chars().count() <= DESCRIPTION_MAX_CHARS {
        return Some(line);
    }
    let cut: String = line.chars().take(DESCRIPTION_MAX_CHARS - 3).collect();
    Some(format!("{}...", cut.trim_end()))
}

#[cfg(test)]
mod tests {
    use super::description_of;

    fn of(front: &str) -> Option<String> {
        description_of(&format!("---\n{front}---\n# Body\n"))
    }

    #[test]
    fn plain_quoted_and_block_scalars_are_read() {
        assert_eq!(
            of("name: x\ndescription: Reviews a diff # a comment\n").as_deref(),
            Some("Reviews a diff")
        );
        assert_eq!(
            of("description: \"Ships \\\"fast\\\"\n  and safe\"\n").as_deref(),
            Some("Ships \"fast\" and safe")
        );
        assert_eq!(
            of("description: 'It''s # not a comment'\n").as_deref(),
            Some("It's # not a comment")
        );
        assert_eq!(
            of("description: |-\n  Line one\n\n  Line two\nname: x\n").as_deref(),
            Some("Line one Line two")
        );
        assert_eq!(
            of("description: &d !!str Anchored text\n").as_deref(),
            Some("Anchored text")
        );
    }

    #[test]
    fn what_gives_no_description() {
        // An alias, an unclosed quote, a nested key, an empty value.
        assert_eq!(of("base: &b Text\ndescription: *b\n"), None);
        assert_eq!(of("description: \"never closed\n"), None);
        assert_eq!(of("meta:\n  description: nested\n"), None);
        assert_eq!(of("description:\n"), None);
        assert_eq!(description_of("description: no front matter\n"), None);
    }

    /// A head full of anchors and aliases that a YAML parser would expand
    /// is scanned in one pass: the description after it is still read.
    #[test]
    fn an_alias_bomb_in_the_head_is_only_scanned() {
        let mut front = String::from(
            "a: &a [\"lol\",\"lol\",\"lol\",\"lol\",\"lol\",\"lol\",\"lol\",\"lol\",\"lol\"]\n",
        );
        for (name, prev) in [
            ("b", "a"),
            ("c", "b"),
            ("d", "c"),
            ("e", "d"),
            ("f", "e"),
            ("g", "f"),
            ("h", "g"),
            ("i", "h"),
        ] {
            let refs = vec![format!("*{prev}"); 9].join(",");
            front.push_str(&format!("{name}: &{name} [{refs}]\n"));
        }
        front.push_str("description: Survives the bomb\n");
        assert!(front.len() < 8 * 1024);
        let started = std::time::Instant::now();
        assert_eq!(of(&front).as_deref(), Some("Survives the bomb"));
        // Expanded, the aliases would take minutes; read as refused, far
        // less than this bound on a machine of any speed.
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
    }

    /// The reviewer's inputs: the document-end marker closes the front
    /// matter; the key needs a space or the end of the line after its
    /// colon; a comment is no text; a value on the next line goes through
    /// the same alias, quote, block and plain readings.
    #[test]
    fn the_scanner_cases_read_as_yaml_does() {
        let cases: &[(&str, Option<&str>)] = &[
            (
                "---\nname: demo\n...\n\ndescription: From body or doc 2\n---\n",
                None,
            ),
            (
                "---\nname: demo\ndescription: Real description\n...\n# Body\n",
                Some("Real description"),
            ),
            (
                "---\ndescription:short: Brief\ndescription: Full\n---\n",
                Some("Full"),
            ),
            ("---\nname: x\ndescription: # TODO\n---\n", None),
            (
                "---\ndescription: Reviews diffs\t# note\n---\n",
                Some("Reviews diffs"),
            ),
            (
                "---\ndescription:\n  \"Review diffs: #1\"\n---\n",
                Some("Review diffs: #1"),
            ),
            ("---\ndescription:\n  *alias\n---\n", None),
            ("---\ndescription:\n  >-\n    Hello\n---\n", Some("Hello")),
            (
                "---\ndescription:\n  Plain on\n  two lines\n---\n",
                Some("Plain on two lines"),
            ),
            ("---\ndescription:\tTabbed\n---\n", Some("Tabbed")),
            // A comment line before the value, and a key line that holds
            // only an anchor or a tag.
            (
                "---\ndescription:\n  # note\n  \"Review diffs: #1\"\n---\n",
                Some("Review diffs: #1"),
            ),
            ("---\ndescription:\n  # note\n  *alias\n---\n", None),
            (
                "---\ndescription:\n  # note\n  >-\n    Hello\n---\n",
                Some("Hello"),
            ),
            (
                "---\ndescription: &d\n  \"Review diffs: #1\"\n---\n",
                Some("Review diffs: #1"),
            ),
            (
                "---\ndescription: !!str\n  >-\n    Hello\n---\n",
                Some("Hello"),
            ),
            // Blank lines and a comment at the first column before a value
            // on a later line; a `#` inside quoted or block text stays text.
            (
                "---\ndescription:\n# annotation\n  \"Review code\"\n---\n",
                Some("Review code"),
            ),
            (
                "---\ndescription:\n\n# annotation\n\n  >\n    Has # inside\n---\n",
                Some("Has # inside"),
            ),
            ("---\ndescription:\n# annotation\nname: x\n---\n", None),
            // A line holding only a tag or an anchor before the value.
            (
                "---\ndescription:\n  !!str\n  >\n    Has # inside\n---\n",
                Some("Has # inside"),
            ),
            ("---\ndescription:\n  &d\n  *alias\n---\n", None),
        ];
        for (head, want) in cases {
            assert_eq!(description_of(head).as_deref(), *want, "{head:?}");
        }
    }

    /// Double-quoted escapes: hex and unicode escapes decode (a control
    /// character reads as a space), an escaped line break joins the lines
    /// with nothing, `\"` and `\\` stay; a bad escape gives no description.
    #[test]
    fn double_quoted_escapes_decode() {
        let cases: &[(&str, Option<&str>)] = &[
            ("description: \"Review code\"\n", Some("Review code")),
            ("description: \"caf\\xE9\"\n", Some("caf\u{e9}")),
            ("description: \"\\u00e9t\\u00e9\"\n", Some("\u{e9}t\u{e9}")),
            (
                "description: \"smile \\U0001F600\"\n",
                Some("smile \u{1f600}"),
            ),
            ("description: \"a\\x07b\"\n", Some("a b")),
            ("description: \"foo\\\n  bar\"\n", Some("foobar")),
            (
                "description: \"say \\\"hi\\\" \\\\ done\"\n",
                Some("say \"hi\" \\ done"),
            ),
            ("description: \"bad \\xZZ\"\n", None),
            ("description: \"bad \\uD800\"\n", None),
            // An escaped space before the line end stays a space.
            ("description: \"foo\\ \n  bar\"\n", Some("foo bar")),
            ("description: \"a\n  foo\\ \n  bar\"\n", Some("a foo bar")),
            // An escape YAML does not define gives none; the literal ones stay.
            ("description: \"bad \\q\"\n", None),
            ("description: \"a\\/b\\ c\"\n", Some("a/b c")),
        ];
        for (front, want) in cases {
            let head = format!("---\n{front}---\n");
            assert_eq!(description_of(&head).as_deref(), *want, "{front:?}");
        }
    }
}
