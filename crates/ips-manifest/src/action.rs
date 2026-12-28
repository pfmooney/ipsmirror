// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::str::FromStr;

const WHITESPACE: [char; 3] = [' ', '\t', '\n'];
const QUOTES: [char; 2] = ['"', '\''];

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ActionError {
    #[error("invalid action type {0:?}")]
    InvalidKind(String),
    #[error("action has no attributes")]
    NoAttributes,
    #[error("attribute has no name")]
    MissingKey,
    #[error("attribute has no value")]
    MissingValue,
    #[error("whitespace in attribute name")]
    WhitespaceInKey,
    #[error("quote in attribute name")]
    QuoteInKey,
    #[error("quoted value is not terminated")]
    UnfinishedQuote,
    #[error("action has two different hashes")]
    ConflictingHash,
}

/// One manifest entry: a type, possibly a hash, and `key=value` attributes.
///
/// Neither the type nor its attributes are checked, so that manifests using
/// action types added in the future can be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Action {
    kind: String,
    hash: Option<String>,
    attrs: Vec<(String, String)>,
}

impl Action {
    /// The action type, such as `file` or `depend`.
    pub fn kind(&self) -> &str {
        &self.kind
    }

    /// The hash naming the content, unvalidated. It is usually positional, but
    /// may also have been given as `hash=`.
    pub fn hash(&self) -> Option<&str> {
        self.hash.as_deref()
    }

    /// All attributes in their original order, with a repeated attribute
    /// listed once for each value.
    pub fn attrs(&self) -> impl Iterator<Item = (&str, &str)> {
        self.attrs.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    /// All values of an attribute.
    pub fn values(&self, key: &str) -> impl Iterator<Item = &str> {
        self.attrs().filter(move |(k, _)| *k == key).map(|(_, v)| v)
    }

    /// The first value of an attribute.
    pub fn value(&self, key: &str) -> Option<&str> {
        self.values(key).next()
    }

    /// Name and values of the package attribute defined by a `set` action.
    pub fn as_attribute(&self) -> Option<(&str, impl Iterator<Item = &str>)> {
        if self.kind != "set" {
            return None;
        }
        if let (Some(name), Some(_)) = (self.value("name"), self.value("value")) {
            return Some((name, self.values("value")));
        }
        // `set name=foo value=bar` can be shortened to `set foo=bar`.
        let (name, _) = self.attrs().next()?;
        self.attrs()
            .all(|(key, _)| key == name)
            .then(|| (name, self.values(name)))
    }
}

/// Parses a single action, without support for line continuations.
impl FromStr for Action {
    type Err = ActionError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (kind, mut rest) = s
            .find(WHITESPACE)
            .map(|end| s.split_at(end))
            .ok_or(ActionError::NoAttributes)?;
        if kind.is_empty() || kind.contains(|c| c == '=' || QUOTES.contains(&c)) {
            return Err(ActionError::InvalidKind(kind.to_owned()));
        }
        let mut hash: Option<String> = None;
        let mut attrs: Vec<(String, String)> = Vec::new();
        let mut after_quoted = false;

        loop {
            rest = rest.trim_start_matches(WHITESPACE);
            if rest.is_empty() {
                break;
            }

            // Adjacent quoted strings form a single value.
            if after_quoted
                && rest.starts_with(QUOTES)
                && let Some((_, value)) = attrs.last_mut()
            {
                rest = parse_quoted(rest, value)?;
                continue;
            }

            let end = rest
                .find(|c| c == '=' || WHITESPACE.contains(&c) || QUOTES.contains(&c))
                .ok_or(ActionError::MissingValue)?;
            let (key, tail) = rest.split_at(end);
            let Some(tail) = tail.strip_prefix('=') else {
                if tail.starts_with(QUOTES) {
                    return Err(ActionError::QuoteInKey);
                }
                if hash.is_some() || !attrs.is_empty() {
                    return Err(ActionError::WhitespaceInKey);
                }
                hash = Some(key.to_owned());
                rest = tail;
                continue;
            };
            if key.is_empty() {
                return Err(ActionError::MissingKey);
            }
            if tail.is_empty() || tail.starts_with(WHITESPACE) {
                return Err(ActionError::MissingValue);
            }

            let mut value = String::new();
            after_quoted = tail.starts_with(QUOTES);
            if after_quoted {
                rest = parse_quoted(tail, &mut value)?;
            } else {
                let end = tail.find(WHITESPACE).unwrap_or(tail.len());
                value.push_str(&tail[..end]);
                rest = &tail[end..];
            }
            attrs.push((key.to_owned(), value));
        }

        if attrs.is_empty() {
            return Err(if hash.is_some() {
                ActionError::MissingValue
            } else {
                ActionError::NoAttributes
            });
        }

        // The hash can also be written as an attribute.
        for (_, value) in attrs.extract_if(.., |(key, _)| key == "hash") {
            if hash.as_ref().is_some_and(|hash| *hash != value) {
                return Err(ActionError::ConflictingHash);
            }
            hash = Some(value);
        }

        Ok(Self {
            kind: kind.to_owned(),
            hash,
            attrs,
        })
    }
}

/// Appends the quoted string at the start of `s` to `value`, and returns what
/// follows it. Only the quote in use and the backslash itself can be escaped;
/// other backslashes are literal.
fn parse_quoted<'a>(s: &'a str, value: &mut String) -> Result<&'a str, ActionError> {
    let mut chars = s.chars();
    let quote = chars.next().ok_or(ActionError::UnfinishedQuote)?;
    let mut rest = chars.as_str();
    loop {
        let end = rest
            .find(['\\', quote])
            .ok_or(ActionError::UnfinishedQuote)?;
        value.push_str(&rest[..end]);
        let mut chars = rest[end..].chars();
        if chars.next() == Some(quote) {
            return Ok(chars.as_str());
        }
        let escaped = chars.next().ok_or(ActionError::UnfinishedQuote)?;
        if escaped != '\\' && escaped != quote {
            value.push('\\');
        }
        value.push(escaped);
        rest = chars.as_str();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn action(s: &str) -> Action {
        s.parse().unwrap()
    }

    fn error(s: &str) -> ActionError {
        s.parse::<Action>().unwrap_err()
    }

    #[test]
    fn hash_and_attributes() {
        let a = action("file abc path=usr/bin/x  mode=0555\talias=a alias=b=c alias='d e'");
        assert_eq!(a.kind(), "file");
        assert_eq!(a.hash(), Some("abc"));
        assert_eq!(a.value("path"), Some("usr/bin/x"));
        assert_eq!(a.value("alias"), Some("a"));
        assert_eq!(a.values("alias").collect::<Vec<_>>(), ["a", "b=c", "d e"]);
        assert_eq!(a.value("missing"), None);
        assert_eq!(a.attrs().count(), 5);
    }

    #[test]
    fn unknown_type() {
        let a = action("frobnicate abc x=1");
        assert_eq!((a.kind(), a.hash()), ("frobnicate", Some("abc")));
    }

    #[test]
    fn quoting() {
        for (input, expected) in [
            (r#"set v="""#, ""),
            (r#"set v="a b""#, "a b"),
            (r#"set v='a "b" c'"#, r#"a "b" c"#),
            (r#"set v="it's""#, "it's"),
            (r#"set v="a \"b\"""#, r#"a "b""#),
            (r#"set v='a \'b\''"#, "a 'b'"),
            (r#"set v="a\\b""#, r"a\b"),
            (r#"set v="a\nb\'""#, r"a\nb\'"),
            (r"set v=a\\b", r"a\\b"),
            (r#"set v=a"b"#, r#"a"b"#),
            ("set v=\"a \" \t'b'\"c\"", "a bc"),
            (r#"set v="a""b""#, "ab"),
            ("set v=\"caf\u{e9} \\\u{e9}\"", "caf\u{e9} \\\u{e9}"),
        ] {
            assert_eq!(action(input).value("v"), Some(expected), "{input}");
        }
    }

    #[test]
    fn concatenation_applies_to_last_value() {
        let a = action(r#"set v="a" v="b" "c" w=1"#);
        assert_eq!(a.values("v").collect::<Vec<_>>(), ["a", "bc"]);
        assert_eq!(a.value("w"), Some("1"));
    }

    #[test]
    fn hash_as_attribute() {
        assert_eq!(action("file path=x hash=abc").hash(), Some("abc"));
        assert_eq!(action("file path=x hash=abc").value("hash"), None);
        assert_eq!(action("file abc path=x hash=\"abc\"").hash(), Some("abc"));
        assert_eq!(
            error("file abc path=x hash=abd"),
            ActionError::ConflictingHash
        );
    }

    #[test]
    fn malformed() {
        for (input, expected) in [
            ("", ActionError::NoAttributes),
            ("file", ActionError::NoAttributes),
            ("file ", ActionError::NoAttributes),
            ("file abc", ActionError::MissingValue),
            ("file abc ", ActionError::MissingValue),
            (" ", ActionError::InvalidKind(String::new())),
            (" file path=x", ActionError::InvalidKind(String::new())),
            ("a=b path=x", ActionError::InvalidKind("a=b".to_owned())),
            (
                "fi\"le path=x",
                ActionError::InvalidKind("fi\"le".to_owned()),
            ),
            ("file path=", ActionError::MissingValue),
            ("file path= mode=1", ActionError::MissingValue),
            ("file =x", ActionError::MissingKey),
            ("file path=x abc mode=1", ActionError::WhitespaceInKey),
            ("file abc def path=x", ActionError::WhitespaceInKey),
            ("file pa\"th=x", ActionError::QuoteInKey),
            ("file path=x \"y\"", ActionError::QuoteInKey),
            ("file path=\"x", ActionError::UnfinishedQuote),
            ("file path=\"x\\", ActionError::UnfinishedQuote),
            ("file path=\"x\\\"", ActionError::UnfinishedQuote),
        ] {
            assert_eq!(error(input), expected, "{input}");
        }
    }
}
