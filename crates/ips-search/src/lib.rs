// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Search in IPS package manifests
//!
//! This answers the queries of `pkg search -r`. A depot looks them up in an
//! index, while this goes through the text of the manifests, one at a time. The
//! results are the same, with these exceptions:
//!
//! - They are in the order of the manifests, instead of that of the index.
//! - Something found by both sides of an OR is only listed once.
//! - If a phrase continues outside of the value that its first word was found in,
//!   the value is still shown as the match, and not the phrase.
//! - Phrases of several words also work if case matters.
//! - Queries that make the depot fail are either answered or refused.
//! - Actions of more than 1 MiB are skipped, as parsing them takes many times
//!   their size in memory.

mod expr;
mod glob;
mod parser;
mod token;

use std::rc::Rc;
use std::str::FromStr;
use std::{fmt, ptr};

use ips_manifest::Action;
use ips_types::Fmri;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

use crate::expr::{Expr, Target, Term, Tree, fold, hides_tokens};

/// The first line of a response with results.
pub const HEADER: &str = "Return from search v1\n";

/// In bytes, without the end of the line.
const MAX_ACTION: usize = 1024 * 1024;

/// What Python's `quote` escapes.
const ESCAPED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'/')
    .remove(b'_')
    .remove(b'.')
    .remove(b'-')
    .remove(b'~');

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum QueryError {
    #[error("query lacks one of its five fields")]
    MissingField,
    #[error("invalid {name} {value:?} in query")]
    InvalidField { name: &'static str, value: String },
    #[error("query is too long or complex")]
    TooLong,
    #[error("syntax error in query")]
    Syntax,
    #[error("AND and OR need two sides that both find actions, or both packages")]
    MixedResults,
}

/// A parsed `search/1` query.
#[derive(Debug)]
pub struct Query {
    case_sensitive: bool,
    limit: Option<usize>,
    start: usize,
    expr: Expr,
}

/// Parses the last segment of the request path after it was percent-decoded:
/// `case_sensitive_returntype_limit_start_text`, as in `False_2_None_None_gzip`.
impl FromStr for Query {
    type Err = QueryError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut fields = s.splitn(5, '_');
        let mut field = || fields.next().ok_or(QueryError::MissingField);
        let (case, return_type, limit, start, text) =
            (field()?, field()?, field()?, field()?, field()?);

        let invalid = |name, value: &str| QueryError::InvalidField {
            name,
            value: value.to_owned(),
        };
        let number = |name, value: &str| match value {
            "None" => Ok(None),
            _ => value.parse().map(Some).map_err(|_| invalid(name, value)),
        };
        let case_sensitive = match case {
            "True" => true,
            "False" => false,
            _ => return Err(invalid("case sensitivity", case)),
        };
        let limit = number("number of results", limit)?;
        let start = number("start", start)?.unwrap_or(0);
        let expr = match return_type {
            "1" => parser::parse(text, case_sensitive)?.into_packages_by_term(),
            // Packages are also found if the text asks for them, by `<...>`.
            "2" => parser::parse(text, case_sensitive)?,
            _ => return Err(invalid("return type", return_type)),
        };
        Ok(Self {
            case_sensitive,
            limit,
            start,
            expr,
        })
    }
}

impl Query {
    /// How many results the client wants at most, of those from all packages.
    pub fn limit(&self) -> Option<usize> {
        self.limit
    }

    /// How many results to skip before the first one that is returned.
    pub fn start(&self) -> usize {
        self.start
    }

    /// Searches the lines of the manifest of one package.
    ///
    /// Actions are searched as the iterator advances. Malformed actions are skipped,
    /// which includes those continued on another line, as a depot does not join
    /// these either.
    ///
    /// Many lines can be read before there is a result, or the search ends. To
    /// cancel it meanwhile, end the lines.
    pub fn search<'a, L: Iterator<Item = &'a str> + Clone>(
        &'a self,
        fmri: &Fmri,
        lines: L,
    ) -> impl Iterator<Item = Match<'a>> + use<'a, L> {
        let package: Rc<str> = match fmri.version() {
            Some(version) => format!("{}@{version}", fmri.stem()).into(),
            None => fmri.stem().into(),
        };
        let (actions, found) = match &self.expr {
            Expr::Actions(tree) => (Some(self.actions(tree, &package, lines)), false),
            Expr::Packages(tree) => {
                let any = |tree: &Tree<Term>| {
                    let mut actions = self.actions(tree, &package, lines.clone());
                    actions.next().is_some()
                };
                (None, tree.holds(&any))
            }
        };
        let result = found.then(|| Match {
            count: 1,
            package: package.clone(),
            action: None,
        });
        actions
            .into_iter()
            .flatten()
            .flat_map(move |found| found.into_matches(&package))
            .chain(result)
    }

    fn actions<'a, 'm, L: Iterator<Item = &'m str>>(
        &'a self,
        tree: &'a Tree<Term>,
        package: &str,
        lines: L,
    ) -> impl Iterator<Item = Found<'m>> + use<'a, 'm, L> {
        let package = package.to_lowercase();
        tree.may_match_package(&package)
            .then(|| lines.map(str::trim))
            .into_iter()
            .flatten()
            .filter(|line| line.len() <= MAX_ACTION)
            .filter_map(move |line| {
                let text = fold(line, self.case_sensitive);
                if !tree.may_match_line(&text) && !hides_tokens(line) {
                    return None;
                }
                let action: Action = line.parse().ok()?;
                let target = Target::new(&package, &text, &action, self.case_sensitive);
                let hits = tree.hits(&target, None);
                let found = target.tokens.iter().zip(hits).filter(|(_, hit)| *hit);

                // All words of a value refer to the same string. Comparing the text
                // for each of them would take quadratic time for a long one.
                let mut values: Vec<(&str, usize)> = Vec::new();
                for (token, _) in found {
                    match values.last_mut() {
                        Some((last, count)) if ptr::eq(*last, token.value) => *count += 1,
                        _ => values.push((token.value, 1)),
                    }
                }
                (!values.is_empty()).then(|| Found {
                    line,
                    values: values
                        .into_iter()
                        .map(|(value, count)| (value.to_owned(), count))
                        .collect(),
                })
            })
    }
}

/// An action that was found.
struct Found<'a> {
    line: &'a str,
    /// The values that matched, each with the number of times in a row. An
    /// attribute with a long text has as many results as it has matching words.
    values: Vec<(String, usize)>,
}

impl<'a> Found<'a> {
    fn into_matches(self, package: &Rc<str>) -> impl Iterator<Item = Match<'a>> + use<'a> {
        let package = package.clone();
        self.values.into_iter().map(move |(value, count)| Match {
            count,
            package: package.clone(),
            action: Some((value, self.line)),
        })
    }
}

/// One or more equal results. Displayed as one of them, which is a complete line
/// of the response.
///
/// This has the whole action, and an action can have a result for each of its
/// words. All of them together may thus not fit into memory.
#[derive(Debug)]
pub struct Match<'a> {
    pub count: usize,
    /// As `stem@version`.
    package: Rc<str>,
    /// The value that matched, and the text of the action. `None` if the result
    /// is the package.
    action: Option<(String, &'a str)>,
}

impl fmt::Display for Match<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        // Clients know which publisher they asked, so it is left out.
        let package = &self.package;
        match &self.action {
            Some((value, line)) => {
                let value = utf8_percent_encode(value, ESCAPED);
                writeln!(f, "0 2 pkg:/{package} {value} {line}")
            }
            None => writeln!(f, "0 1 pkg:/{package}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The value of an action is stored once, no matter how many of its words
    /// were found, or by which terms.
    #[test]
    fn long_values() {
        let count = 10_000;
        let value = "z y ".repeat(count);
        let manifest = format!("set other=z name=x value=\"{value}\"");
        for text in ["*", "'z name=x' OR y"] {
            let query: Query = format!("False_2_None_None_{text}").parse().unwrap();
            let Expr::Actions(tree) = &query.expr else {
                panic!("{text} finds packages");
            };
            let found: Vec<_> = query.actions(tree, "a@1", manifest.lines()).collect();
            let [Found { values, .. }] = found.as_slice() else {
                panic!("{text} finds {} actions", found.len());
            };
            assert!(*values == [(value.clone(), 2 * count)], "{text}");
        }
    }
}
