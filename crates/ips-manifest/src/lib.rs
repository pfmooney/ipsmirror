// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Parser for IPS package manifests

mod action;
mod payload;

use ips_types::{Fmri, FmriError};

pub use action::{Action, ActionError};
pub use payload::{Payload, PayloadError};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid action on line {line}")]
pub struct ParseError {
    /// The last line of the action, counted from 1.
    pub line: usize,
    pub source: ActionError,
}

/// A parsed manifest: the list of actions that make up a package.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Manifest {
    actions: Vec<Action>,
}

impl Manifest {
    /// Parses the lines of a manifest, given without their line endings, as
    /// from [`str::lines`] or [`BufRead::lines`](std::io::BufRead::lines).
    pub fn parse<L: AsRef<str>>(lines: impl IntoIterator<Item = L>) -> Result<Self, ParseError> {
        Self::try_parse(lines.into_iter().map(Ok))
    }

    /// Like [`parse`](Self::parse), for lines that can fail to be read. Stops
    /// at the first error of either kind.
    pub fn try_parse<L: AsRef<str>, E: From<ParseError>>(
        lines: impl IntoIterator<Item = Result<L, E>>,
    ) -> Result<Self, E> {
        let mut actions = Vec::new();
        let mut continued = String::new();

        for (index, text) in lines.into_iter().enumerate() {
            let text = text?;
            let text = text.as_ref().trim_start();
            if let Some(text) = text.strip_suffix('\\') {
                continued.push_str(text);
                continue;
            }

            let action = if continued.is_empty() {
                parse_line(text)
            } else {
                continued.push_str(text);
                let action = parse_line(&continued);
                continued.clear();
                action
            };
            let line = index + 1;
            actions.extend(action.map_err(|source| ParseError { line, source })?);
        }

        // Clients ignore a last line that is continued, so it is not an error.
        Ok(Self { actions })
    }

    pub fn actions(&self) -> &[Action] {
        &self.actions
    }

    /// The first value of a package attribute. If several actions set the
    /// attribute, the last of them counts.
    pub fn attribute(&self, name: &str) -> Option<&str> {
        self.actions
            .iter()
            .rev()
            .filter_map(Action::as_attribute)
            .find(|(n, _)| *n == name)
            .and_then(|(_, mut values)| values.next())
    }

    /// The package this manifest belongs to, if it says so.
    pub fn fmri(&self) -> Option<Result<Fmri, FmriError>> {
        self.attribute("pkg.fmri")
            .or_else(|| self.attribute("fmri")) // very old manifests
            .map(str::parse)
    }

    /// Every file that has to be fetched to install the package: the contents
    /// of files and licenses, signing certificates, and their chains.
    ///
    /// Contents used by several actions are listed once for each use.
    pub fn payloads(&self) -> impl Iterator<Item = Result<Payload, PayloadError>> {
        self.actions.iter().flat_map(payload::payloads)
    }
}

fn parse_line(text: &str) -> Result<Option<Action>, ActionError> {
    if text.is_empty() || text.starts_with('#') {
        return Ok(None);
    }
    text.parse().map(Some)
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::io::{self, BufRead};

    use super::*;

    #[test]
    fn comments_blank_lines_and_continuations() {
        let manifest = Manifest::parse(
            concat!(
                "# comment\n",
                "\n",
                "   \t\n",
                "  # indented, continued \\\n",
                "set name=still value=comment\n",
                "set name=pkg.summary \\\n",
                "    value=\"foo\"\r\n",
                "set name=pkg.description value=\"foo \" \\\n",
                "    \"bar baz\"",
            )
            .lines(),
        )
        .unwrap();
        assert_eq!(manifest.actions().len(), 2);
        assert_eq!(manifest.attribute("pkg.summary"), Some("foo"));
        assert_eq!(manifest.attribute("pkg.description"), Some("foo bar baz"));
    }

    #[test]
    fn errors_have_line_numbers() {
        let error =
            Manifest::parse("set name=a value=b\n\nset name=a \\\n value\n".lines()).unwrap_err();
        assert_eq!(error.line, 4);
        assert_eq!(error.source, ActionError::MissingValue);
    }

    #[test]
    fn ignores_unfinished_continuation() {
        for end in ["\\", "set name=c value=d \\"] {
            let manifest = Manifest::parse(["set name=a value=b", end]).unwrap();
            assert_eq!(manifest.actions().len(), 1);
        }
    }

    #[test]
    fn attributes() {
        let manifest = Manifest::parse(
            concat!(
                "set name=variant.arch value=i386 value=sparc\n",
                "set name=twice value=1\n",
                "set name=twice value=2\n",
                "set short=form\n",
                "set fmri=pkg:/a@1.0\n",
                "set name=novalue other=x\n",
                "dir name=twice value=3 path=usr\n",
            )
            .lines(),
        )
        .unwrap();
        assert_eq!(manifest.attribute("variant.arch"), Some("i386"));
        assert_eq!(manifest.attribute("twice"), Some("2"));
        assert_eq!(manifest.attribute("short"), Some("form"));
        assert_eq!(manifest.attribute("novalue"), None);
        assert_eq!(
            manifest.fmri().unwrap().unwrap().to_string(),
            "pkg:/a@1.0,5.11"
        );
    }

    #[test]
    fn progressive_input() {
        let parse = |text: &'static [u8]| {
            Manifest::try_parse(
                text.lines()
                    .map(|line| line.map_err(Box::<dyn Error>::from)),
            )
        };
        let manifest = parse(b"set name=a \\\r\n value=b\r\n").unwrap();
        assert_eq!(manifest.attribute("a"), Some("b"));

        let not_utf8 = parse(b"set name=a value=b\n\xff\n").unwrap_err();
        assert!(not_utf8.is::<io::Error>());
        let malformed = parse(b"set name=a value=b\nfile\n").unwrap_err();
        assert!(malformed.is::<ParseError>());
    }

    #[test]
    fn empty() {
        let manifest = Manifest::parse("".lines()).unwrap();
        assert!(manifest.actions().is_empty());
        assert!(manifest.fmri().is_none());
        assert_eq!(manifest.payloads().count(), 0);
    }
}
