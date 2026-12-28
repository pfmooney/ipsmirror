// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::ops::RangeInclusive;

/// A pattern as in Python's `fnmatch`: `*`, `?`, `[a-z]` and `[!a-z]`. There is
/// no escape character, and a `[` without its `]` stands for itself.
#[derive(Debug)]
pub(crate) struct Glob(Vec<Item>);

#[derive(Debug)]
enum Item {
    AnyString,
    AnyChar,
    Char(char),
    Set {
        negated: bool,
        ranges: Vec<RangeInclusive<char>>,
    },
}

impl Glob {
    pub fn new(pattern: &str) -> Self {
        let mut items = Vec::new();
        let mut rest = pattern.chars();
        while let Some(c) = rest.next() {
            items.push(match c {
                '*' => Item::AnyString,
                '?' => Item::AnyChar,
                '[' => match parse_set(rest.as_str()) {
                    Some((set, tail)) => {
                        rest = tail.chars();
                        set
                    }
                    None => Item::Char(c),
                },
                _ => Item::Char(c),
            });
        }
        Self(items)
    }

    /// Whether the pattern matches all of `text`.
    pub fn matches(&self, text: &str) -> bool {
        let mut items = self.0.as_slice();
        let mut text = text.chars();
        // What follows the last `*`, and the text it is tried on next. Earlier
        // ones never have to be tried again, so this takes quadratic time at most.
        let mut retry = None;
        loop {
            match items {
                [] if text.as_str().is_empty() => return true,
                [] => {}
                [Item::AnyString] => return true,
                [Item::AnyString, tail @ ..] => {
                    items = tail;
                    retry = Some((tail, text.clone()));
                    continue;
                }
                [item, tail @ ..] => match text.next() {
                    Some(c) if item.matches(c) => {
                        items = tail;
                        continue;
                    }
                    Some(_) => {}
                    None => return false,
                },
            }
            let Some((after, skipped)) = &mut retry else {
                return false;
            };
            if skipped.next().is_none() {
                return false;
            }
            items = after;
            text = skipped.clone();
        }
    }

    /// All strings without special characters that any match has to contain.
    pub fn literals(&self) -> impl Iterator<Item = String> {
        self.0
            .split(|item| !matches!(item, Item::Char(_)))
            .map(|run| {
                run.iter()
                    .filter_map(|item| match item {
                        Item::Char(c) => Some(*c),
                        _ => None,
                    })
                    .collect()
            })
    }
}

impl Item {
    fn matches(&self, c: char) -> bool {
        match self {
            Self::AnyString | Self::AnyChar => true,
            Self::Char(expected) => c == *expected,
            Self::Set { negated, ranges } => ranges.iter().any(|r| r.contains(&c)) != *negated,
        }
    }
}

/// Parses a set without its opening bracket, and returns what follows it.
fn parse_set(s: &str) -> Option<(Item, &str)> {
    let (negated, s) = match s.strip_prefix('!') {
        Some(s) => (true, s),
        None => (false, s),
    };
    // A bracket directly at the start is part of the set.
    let first = s.chars().next()?.len_utf8();
    let end = first + s[first..].find(']')?;

    let mut ranges = Vec::new();
    let mut members = s[..end].chars();
    while let Some(start) = members.next() {
        let mut range = members.clone();
        ranges.push(match (range.next(), range.next()) {
            (Some('-'), Some(last)) => {
                members = range;
                start..=last
            }
            _ => start..=start,
        });
    }
    Some((Item::Set { negated, ranges }, &s[end + 1..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching() {
        for (pattern, matching, others) in [
            ("abc", &["abc"][..], &["", "ab", "abcd", "xabc"][..]),
            ("", &[""], &["a"]),
            ("*", &["", "a", "\u{e9}\n"], &[]),
            ("a?c", &["abc", "a\u{e9}c"], &["ac", "abbc"]),
            ("a*c", &["ac", "abc", "acbc"], &["acb", "bac"]),
            ("*ab*ba*", &["abba", "xabxbax"], &["aba", "baab"]),
            ("**a**", &["a", "bab"], &["", "b"]),
            ("*a?", &["ab", "aab", "abac"], &["a", "abc"]),
            ("[ab]c", &["ac", "bc"], &["c", "cc", "abc"]),
            ("[!ab]c", &["cc", "!c"], &["ac", "c"]),
            ("[a-c-]", &["a", "b", "c", "-"], &["d"]),
            ("[-a]", &["-", "a"], &["b"]),
            ("[c-a]", &[], &["a", "b", "c", "-"]),
            ("[]]", &["]"], &["[", "[]]"]),
            ("[!]]", &["a"], &["]"]),
            ("[[]", &["["], &["[["]),
            ("[a", &["[a"], &["a"]),
            ("[]", &["[]"], &["]"]),
            ("[!]", &["[!]"], &["a"]),
            ("\\*", &["\\", "\\a"], &["*"]),
        ] {
            let glob = Glob::new(pattern);
            for text in matching {
                assert!(glob.matches(text), "{pattern} {text}");
            }
            for text in others {
                assert!(!glob.matches(text), "{pattern} {text}");
            }
        }
    }

    #[test]
    fn many_wildcards() {
        let glob = Glob::new(&("*a".repeat(1000) + "b"));
        assert!(!glob.matches(&"a".repeat(10_000)));
    }

    #[test]
    fn literals() {
        let literals: Vec<_> = Glob::new("ab*c[x]?d[").literals().collect();
        assert_eq!(literals, ["ab", "c", "", "d["]);
    }
}
