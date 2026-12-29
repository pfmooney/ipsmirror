// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::borrow::Cow;

use ips_manifest::Action;

use crate::glob::Glob;
use crate::token::{Token, tokens};

/// A parsed query, by what it finds.
#[derive(Debug)]
pub(crate) enum Expr {
    Actions(Tree<Term>),
    /// Each leaf stands for the packages with an action that it finds.
    Packages(Tree<Tree<Term>>),
}

/// Leaves combined with AND and OR.
#[derive(Debug)]
pub(crate) enum Tree<T> {
    Leaf(T),
    Node(Operator, Box<(Self, Self)>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Operator {
    And,
    Or,
}

/// A word or quoted phrase, with the fields it is restricted to.
#[derive(Debug)]
pub(crate) struct Term {
    package: Option<Glob>,
    kind: Option<String>,
    key: Option<String>,
    token: Glob,
    /// Has to be part of the text of the action.
    phrase: Option<String>,
    /// Is part of the text of any action found, unless that `hides_tokens`.
    needle: String,
}

/// The fields of `package:kind:key:token` before the last one. If empty or `*`,
/// they match anything.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Fields {
    pub package: String,
    pub kind: String,
    pub key: String,
}

/// An action of a certain package, to be searched in.
pub(crate) struct Target<'a> {
    /// The name in lowercase, as `stem@version`.
    package: &'a str,
    /// The text of the action, folded like the query.
    text: &'a str,
    kind: &'a str,
    pub tokens: Vec<Token<'a>>,
}

/// For each token of an action, whether it was found.
type Hits = Vec<bool>;

/// Converts to lowercase if case does not matter.
///
/// This goes by single characters, unlike [`str::to_lowercase`], so that the
/// result for a part of a string is part of the result for all of it. The two
/// lowercase forms of sigma are the same.
pub(crate) fn fold(text: &str, case_sensitive: bool) -> Cow<'_, str> {
    if case_sensitive {
        text.into()
    } else if text.is_ascii() {
        text.to_ascii_lowercase().into()
    } else {
        let chars = text.chars().flat_map(char::to_lowercase);
        chars.map(|c| if c == 'ς' { 'σ' } else { c }).collect()
    }
}

/// Whether some tokens of the action may not appear literally in its text.
pub(crate) fn hides_tokens(line: &str) -> bool {
    // The version of the package may have a default for the build release.
    if line.starts_with("set") && line.contains("fmri") {
        return true;
    }
    // Adjacent quoted strings form a single value. What follows the last quote
    // is not between two of them.
    (line.contains('"') || line.contains('\''))
        && line
            .split(['"', '\''])
            .rev()
            .skip(1)
            .any(|between| between.trim_start().is_empty())
}

impl Expr {
    pub fn join(self, operator: Operator, right: Self) -> Option<Self> {
        match (self, right) {
            (Self::Actions(l), Self::Actions(r)) => Some(Self::Actions(l.join(operator, r))),
            (Self::Packages(l), Self::Packages(r)) => Some(Self::Packages(l.join(operator, r))),
            _ => None,
        }
    }

    /// The conversion by `<...>`.
    pub fn into_packages(self) -> Self {
        match self {
            Self::Actions(tree) => Self::Packages(Tree::Leaf(tree)),
            packages => packages,
        }
    }

    /// Makes each term find packages instead of actions. The terms combined by
    /// an AND may then be found in different actions, unlike within `<...>`.
    pub fn into_packages_by_term(self) -> Self {
        match self {
            Self::Actions(tree) => Self::Packages(tree.map(&Tree::Leaf)),
            packages => packages,
        }
    }
}

impl<T> Tree<T> {
    fn join(self, operator: Operator, right: Self) -> Self {
        Self::Node(operator, Box::new((self, right)))
    }

    fn map<U>(self, f: &impl Fn(T) -> U) -> Tree<U> {
        match self {
            Self::Leaf(leaf) => Tree::Leaf(f(leaf)),
            Self::Node(operator, nodes) => nodes.0.map(f).join(operator, nodes.1.map(f)),
        }
    }

    /// Evaluates the tree, given what is true for its leaves.
    pub fn holds(&self, leaf: &impl Fn(&T) -> bool) -> bool {
        match self {
            Self::Leaf(value) => leaf(value),
            Self::Node(Operator::And, nodes) => nodes.0.holds(leaf) && nodes.1.holds(leaf),
            Self::Node(Operator::Or, nodes) => nodes.0.holds(leaf) || nodes.1.holds(leaf),
        }
    }
}

impl Tree<Term> {
    /// Whether any action of this package can be found. The name is lowercase.
    pub fn may_match_package(&self, package: &str) -> bool {
        self.holds(&|term| term.covers_package(package))
    }

    /// Whether an action with this text, folded like the query, can be found.
    /// This only saves the time to parse those that cannot.
    pub fn may_match_line(&self, text: &str) -> bool {
        self.holds(&|term| text.contains(&term.needle))
    }

    /// Finds tokens of an action. The right side of an AND only has to match
    /// any token of the action, so it is given the hits of the left side to
    /// select from.
    pub fn hits(&self, target: &Target, among: Option<Hits>) -> Hits {
        match self {
            Self::Leaf(term) => term.hits(target, among),
            Self::Node(Operator::And, nodes) => {
                let left = nodes.0.hits(target, among);
                nodes.1.hits(target, Some(left))
            }
            Self::Node(Operator::Or, nodes) => {
                let left = nodes.0.hits(target, among.clone());
                let right = nodes.1.hits(target, among);
                left.into_iter().zip(right).map(|(l, r)| l || r).collect()
            }
        }
    }
}

impl Term {
    pub fn word(fields: Fields, word: &str, case_sensitive: bool) -> Self {
        Self::new(fields, word, None, case_sensitive)
    }

    /// A phrase is found by its first word.
    pub fn phrase(fields: Fields, words: &[String], case_sensitive: bool) -> Self {
        let phrase = fold(&words.join(" "), case_sensitive).into_owned();
        let mut start = words.first().cloned().unwrap_or_default();
        if words.len() > 1 {
            start.push('*');
        }
        Self::new(fields, &start, Some(phrase), case_sensitive)
    }

    fn new(fields: Fields, token: &str, phrase: Option<String>, case_sensitive: bool) -> Self {
        let restriction = |field: String| (!matches!(field.as_str(), "" | "*")).then_some(field);
        let token = Glob::new(&fold(token, case_sensitive));
        let needle = phrase.clone().unwrap_or_else(|| needle(&token));
        Self {
            package: restriction(fields.package)
                .map(|package| Glob::new(&(package.to_lowercase() + "*"))),
            kind: restriction(fields.kind),
            key: restriction(fields.key),
            token,
            phrase,
            needle,
        }
    }

    fn covers_package(&self, package: &str) -> bool {
        self.package.as_ref().is_none_or(|p| p.matches(package))
    }

    fn hits(&self, target: &Target, among: Option<Hits>) -> Hits {
        let tokens = &target.tokens;
        let found = |token: &Token| self.token.matches(&token.text);
        let covered = self.covers_package(target.package)
            && self.kind.as_ref().is_none_or(|k| k == target.kind)
            && self.phrase.as_ref().is_none_or(|p| target.text.contains(p));
        let mut hits = match among {
            _ if !covered => return vec![false; tokens.len()],
            Some(hits) if tokens.iter().any(found) => hits,
            Some(_) => return vec![false; tokens.len()],
            None => tokens.iter().map(found).collect(),
        };
        if let Some(key) = &self.key {
            for (hit, token) in hits.iter_mut().zip(tokens) {
                *hit &= key == token.key;
            }
        }
        hits
    }
}

impl<'a> Target<'a> {
    pub fn new(package: &'a str, text: &'a str, action: &'a Action, case_sensitive: bool) -> Self {
        let mut tokens = tokens(action);
        for token in &mut tokens {
            if let Cow::Owned(folded) = fold(&token.text, case_sensitive) {
                token.text = folded.into();
            }
        }
        Self {
            package,
            text,
            kind: action.kind(),
            tokens,
        }
    }
}

/// The longest string that is certain to be part of the text of an action with
/// a matching token.
fn needle(token: &Glob) -> String {
    token
        .literals()
        .flat_map(|literal| {
            // These may be escaped in the action.
            literal
                .split(['"', '\'', '\\'])
                // Paths are stored without the initial slash.
                .map(|part| part.strip_prefix('/').unwrap_or(part).to_owned())
                .collect::<Vec<_>>()
        })
        .max_by_key(String::len)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse;

    /// Searches for parts of all tokens, and expects that no line with a match
    /// would have been skipped.
    #[test]
    fn skips_only_lines_without_matches() {
        let manifests = [
            include_str!("../tests/data/example.p5m"),
            include_str!("../tests/data/odd.p5m"),
        ];
        let actions: Vec<(&str, Action)> = manifests
            .into_iter()
            .flat_map(str::lines)
            .filter_map(|line| Some((line, Action::parse(line).ok()?)))
            .collect();

        let mut patterns = Vec::new();
        for (_, action) in &actions {
            for Token { text, .. } in tokens(action) {
                let chars: Vec<char> = text.chars().filter(|c| *c != ' ').collect();
                let start: String = chars[..chars.len().div_ceil(2)].iter().collect();
                let end: String = chars[chars.len() / 2..].iter().collect();
                patterns.push(text.replace(' ', "?"));
                patterns.push(text.replace(' ', "?").to_uppercase());
                patterns.push(format!("{start}*"));
                patterns.push(format!("*{end}"));
                patterns.push(format!("*{end} OR nothing"));
                patterns.push(format!("{start}* AND *{end}"));
            }
        }

        let mut skipped = 0;
        for pattern in patterns {
            for case_sensitive in [false, true] {
                // Some have quotes at the end, or colons in them.
                let Ok(Expr::Actions(tree)) = parse(&pattern.replace(':', "\\:"), case_sensitive)
                else {
                    continue;
                };
                for (line, action) in &actions {
                    let text = fold(line, case_sensitive);
                    if tree.may_match_line(&text) || hides_tokens(line) {
                        continue;
                    }
                    skipped += 1;
                    let target = Target::new("a@1", &text, action, case_sensitive);
                    let hits = tree.hits(&target, None);
                    assert!(!hits.contains(&true), "{pattern} in {line}");
                }
            }
        }
        assert!(skipped > 0);
    }

    #[test]
    fn hidden_tokens() {
        for line in [
            "set name=pkg.fmri value=a@1",
            "set name=a value=\"b\" \"c\"",
            "set name=a value='b'\"c\"",
            "set name=a value=\"b\\\"\" \"c\"",
        ] {
            assert!(hides_tokens(line), "{line}");
        }
        for line in [
            "depend fmri=a type=require",
            "set name=a value=\"b c\"",
            "set name=\"a\" value='b'",
            "set name=a value=\"it's\"",
        ] {
            assert!(!hides_tokens(line), "{line}");
        }
    }

    #[test]
    fn needles() {
        for (pattern, expected) in [
            ("*", ""),
            ("/usr/bin/x", "usr/bin/x"),
            ("ab*/bin?[xyz]", "bin"),
            ("it's\"\\", "it"),
        ] {
            assert_eq!(needle(&Glob::new(pattern)), expected);
        }
    }
}
