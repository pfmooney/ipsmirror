// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::mem;

use crate::QueryError;
use crate::expr::{Expr, Fields, Operator, Term, Tree};

/// Limits the number of words, as pkg5 does. No word has more than one term.
const MAX_WORDS: usize = 100;

/// Limits the length, as the time to compare a pattern depends on it.
const MAX_LENGTH: usize = 1024;

/// Limits the number of brackets, ANDs and ORs together, and thereby the depth of
/// the recursion. Clients put each AND and OR into parentheses, so this is
/// enough for as many words as are allowed.
const MAX_EXPRESSIONS: usize = 200;

#[derive(Debug, PartialEq, Eq)]
enum Lexeme {
    Word(String),
    /// `package:kind:key:token`, where the token may be empty.
    Field(Fields, String),
    Operator(Operator),
    Quote(char),
    Open,
    Close,
    /// The `<` of `<...>` or `pkgs<...>`.
    OpenPackages,
    ClosePackages,
}

/// Parses the text of a query.
///
/// ```text
/// expression = sequence [("AND" | "OR") expression]
/// sequence   = operand+
/// operand    = word | field [word | phrase] | phrase
///            | "(" expression ")" | "<" expression ">"
/// phrase     = "'" word+ "'" | '"' word+ '"'
/// ```
///
/// A sequence is the same as an AND, but binds tighter. AND and OR have the same
/// precedence and group to the right: `a AND b OR c` is `a AND (b OR c)`.
pub(crate) fn parse(text: &str, case_sensitive: bool) -> Result<Expr, QueryError> {
    if text.len() > MAX_LENGTH || text.split(' ').count() > MAX_WORDS {
        return Err(QueryError::TooLong);
    }
    let mut parser = Parser {
        rest: text,
        next: None,
        expressions: 0,
        case_sensitive,
    };
    parser.advance()?;
    let expr = parser.expression()?;
    match parser.next {
        None => Ok(expr),
        Some(_) => Err(QueryError::Syntax),
    }
}

struct Parser<'a> {
    rest: &'a str,
    /// The next lexeme, which was already removed from `rest`.
    next: Option<Lexeme>,
    expressions: usize,
    case_sensitive: bool,
}

impl Parser<'_> {
    /// Returns the next lexeme, and reads the one after it.
    fn advance(&mut self) -> Result<Option<Lexeme>, QueryError> {
        let next = next_lexeme(&mut self.rest)?;
        Ok(mem::replace(&mut self.next, next))
    }

    fn expect(&mut self, lexeme: Lexeme) -> Result<(), QueryError> {
        if self.advance()? == Some(lexeme) {
            Ok(())
        } else {
            Err(QueryError::Syntax)
        }
    }

    fn expression(&mut self) -> Result<Expr, QueryError> {
        self.expressions += 1;
        if self.expressions > MAX_EXPRESSIONS {
            return Err(QueryError::TooLong);
        }
        let left = self.sequence()?;
        let Some(Lexeme::Operator(operator)) = self.next else {
            return Ok(left);
        };
        self.advance()?;
        let right = self.expression()?;
        left.join(operator, right).ok_or(QueryError::MixedResults)
    }

    fn sequence(&mut self) -> Result<Expr, QueryError> {
        let mut expr = self.operand()?;
        while !matches!(
            self.next,
            None | Some(Lexeme::Operator(_) | Lexeme::Close | Lexeme::ClosePackages)
        ) {
            expr = expr
                .join(Operator::And, self.operand()?)
                .ok_or(QueryError::MixedResults)?;
        }
        Ok(expr)
    }

    fn operand(&mut self) -> Result<Expr, QueryError> {
        let term = match self.advance()? {
            Some(Lexeme::Word(word)) => self.word(Fields::default(), &word),
            Some(Lexeme::Quote(quote)) => self.phrase(Fields::default(), quote)?,
            Some(Lexeme::Field(fields, token)) => self.field(fields, &token)?,
            Some(Lexeme::Open) => {
                let expr = self.expression()?;
                self.expect(Lexeme::Close)?;
                return Ok(expr);
            }
            Some(Lexeme::OpenPackages) => {
                let expr = self.expression()?;
                self.expect(Lexeme::ClosePackages)?;
                return Ok(expr.into_packages());
            }
            _ => return Err(QueryError::Syntax),
        };
        Ok(Expr::Actions(Tree::Leaf(term)))
    }

    /// Fields without a token apply to a word or phrase that follows.
    fn field(&mut self, fields: Fields, token: &str) -> Result<Term, QueryError> {
        if !token.is_empty() {
            return Ok(self.word(fields, token));
        }
        match self.next {
            Some(Lexeme::Word(_) | Lexeme::Quote(_)) => match self.advance()? {
                Some(Lexeme::Quote(quote)) => self.phrase(fields, quote),
                Some(Lexeme::Word(word)) => Ok(self.word(fields, &word)),
                _ => Err(QueryError::Syntax),
            },
            // The grammar of pkg5 allows this, but it then fails.
            Some(Lexeme::Field(..)) => Err(QueryError::Syntax),
            _ => Ok(self.word(fields, "*")),
        }
    }

    fn word(&self, fields: Fields, word: &str) -> Term {
        Term::word(fields, word, self.case_sensitive)
    }

    /// Parses the rest of a phrase after its opening quote.
    fn phrase(&mut self, fields: Fields, quote: char) -> Result<Term, QueryError> {
        let mut words = Vec::new();
        loop {
            match self.advance()? {
                Some(Lexeme::Word(word)) => words.push(word),
                Some(Lexeme::Quote(end)) if end == quote && !words.is_empty() => {
                    return Ok(Term::phrase(fields, &words, self.case_sensitive));
                }
                _ => return Err(QueryError::Syntax),
            }
        }
    }
}

/// Removes the first lexeme from `text`.
fn next_lexeme(text: &mut &str) -> Result<Option<Lexeme>, QueryError> {
    let start = text.trim_start_matches(' ');
    let Some(first) = start.chars().next() else {
        return Ok(None);
    };
    if let Some((name, rest)) = start.split_once('<')
        && let Some(prefix) = "pkgs".get(..name.len())
        && prefix.eq_ignore_ascii_case(name)
    {
        *text = rest;
        return Ok(Some(Lexeme::OpenPackages));
    }

    let run = start.split(char::is_whitespace).next().unwrap_or_default();
    // Up to the last colon, brackets and quotes are part of a field.
    let token_start = match run.rfind(':') {
        Some(colon) if !matches!(first, '\'' | '"' | '(' | '>') => colon + 1,
        _ => 0,
    };
    let word_len = match first {
        '>' => 0,
        _ => token_start + token_len(&run[token_start..]),
    };
    if word_len > 0 {
        let (word, rest) = start.split_at(word_len);
        *text = rest;
        return Ok(Some(match word {
            "AND" => Lexeme::Operator(Operator::And),
            "OR" => Lexeme::Operator(Operator::Or),
            _ => split_fields(word),
        }));
    }

    *text = &start[first.len_utf8()..];
    match first {
        '(' => Ok(Some(Lexeme::Open)),
        ')' => Ok(Some(Lexeme::Close)),
        '>' => Ok(Some(Lexeme::ClosePackages)),
        '\'' | '"' => Ok(Some(Lexeme::Quote(first))),
        // Only spaces can separate words.
        _ => Err(QueryError::Syntax),
    }
}

/// The length of the token at the start of `run`, which has no whitespace. It
/// extends to the end, except for any closing brackets and quotes there.
fn token_len(run: &str) -> usize {
    let Some(first) = run.chars().next() else {
        return 0;
    };
    let end = run.trim_end_matches([')', '>', '\'', '"']).len();
    match first {
        '(' | '\'' | '"' => 0,
        ')' | '>' if end == 0 => 0,
        _ => end,
    }
}

/// Splits a word at its colons, except for those escaped by a backslash.
fn split_fields(word: &str) -> Lexeme {
    let mut fields = Vec::new();
    let mut last = String::new();
    for c in word.chars() {
        if c != ':' {
            last.push(c);
        } else if last.ends_with('\\') {
            last.pop();
            last.push(c);
        } else {
            fields.push(mem::take(&mut last));
        }
    }
    let Some(key) = fields.pop() else {
        return Lexeme::Word(last);
    };
    let kind = fields.pop().unwrap_or_default();
    // Any more fields before these are ignored, as by pkg5.
    let package = fields.pop().unwrap_or_default();
    Lexeme::Field(Fields { package, kind, key }, last)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lexemes(mut text: &str) -> Vec<Lexeme> {
        let next = || next_lexeme(&mut text).unwrap();
        std::iter::from_fn(next).collect()
    }

    fn word(s: &str) -> Lexeme {
        Lexeme::Word(s.to_owned())
    }

    fn field([package, kind, key, token]: [&str; 4]) -> Lexeme {
        let [package, kind, key] = [package, kind, key].map(str::to_owned);
        Lexeme::Field(Fields { package, kind, key }, token.to_owned())
    }

    #[test]
    fn brackets_and_quotes() {
        use Lexeme::{Close, ClosePackages, Open, OpenPackages, Quote};
        for (text, expected) in [
            ("a  b", vec![word("a"), word("b")]),
            (
                "((a) b)",
                vec![Open, Open, word("a"), Close, word("b"), Close],
            ),
            ("<a>", vec![OpenPackages, word("a"), ClosePackages]),
            ("pKg<p<", vec![OpenPackages, OpenPackages]),
            ("kg<a", vec![word("kg<a")]),
            (
                "'a \"b\"'",
                vec![
                    Quote('\''),
                    word("a"),
                    Quote('"'),
                    word("b"),
                    Quote('"'),
                    Quote('\''),
                ],
            ),
            // Only at the end of a word they are separate.
            ("a)b(c'd>e", vec![word("a)b(c'd>e")]),
            (")a", vec![word(")a")]),
            ("a>)", vec![word("a"), ClosePackages, Close]),
            (
                "AND and OR",
                vec![
                    Lexeme::Operator(Operator::And),
                    word("and"),
                    Lexeme::Operator(Operator::Or),
                ],
            ),
            ("\u{e9})", vec![word("\u{e9}"), Close]),
        ] {
            assert_eq!(lexemes(text), expected, "{text}");
        }
    }

    #[test]
    fn fields() {
        for (text, expected) in [
            (":", vec![field(["", "", "", ""])]),
            ("k:t)", vec![field(["", "", "k", "t"]), Lexeme::Close]),
            ("a:k:t", vec![field(["", "a", "k", "t"])]),
            ("p:a:k:t", vec![field(["p", "a", "k", "t"])]),
            ("x:p:a:k:t", vec![field(["p", "a", "k", "t"])]),
            (
                "k:'t'",
                vec![
                    field(["", "", "k", ""]),
                    Lexeme::Quote('\''),
                    word("t"),
                    Lexeme::Quote('\''),
                ],
            ),
            (r"a\:b:c\:d", vec![field(["", "", "a:b", "c:d"])]),
            (r"a\:b\c", vec![word(r"a:b\c")]),
            (r"\:", vec![word(":")]),
        ] {
            assert_eq!(lexemes(text), expected, "{text}");
        }
    }

    #[test]
    fn rejects_invalid() {
        for text in [
            "",
            " ",
            "AND",
            "a AND",
            "OR a",
            "a AND OR b",
            "()",
            "(a",
            "a)",
            "<a",
            "a>",
            "<a)",
            "'a",
            "''",
            "'a\"",
            "'a:b c'",
            "'a AND b'",
            "a\tb",
            "a: b:c",
            "Intel(R)",
        ] {
            assert_eq!(parse(text, false).err(), Some(QueryError::Syntax), "{text}");
        }
    }

    #[test]
    fn limits() {
        for text in [
            "a ".repeat(MAX_WORDS),
            "a".repeat(MAX_LENGTH + 1),
            "(".repeat(MAX_LENGTH),
            "<".repeat(MAX_LENGTH),
        ] {
            assert_eq!(parse(&text, false).err(), Some(QueryError::TooLong));
        }
        assert!(parse(&vec!["a"; MAX_WORDS].join(" "), false).is_ok());
        // As sent by clients.
        let operators = MAX_WORDS / 2 - 1;
        let nested = "(:::a AND ".repeat(operators) + ":::b" + &")".repeat(operators);
        assert!(parse(&nested, false).is_ok());
    }
}
