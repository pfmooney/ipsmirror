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

/// What a mirror has to know from a manifest.
#[derive(Debug)]
pub struct Manifest {
    /// The package this manifest belongs to, if it says so.
    pub fmri: Option<Result<Fmri, FmriError>>,
    /// Every file that has to be fetched to install the package: the contents
    /// of files and licenses, signing certificates, and their chains.
    ///
    /// Contents used by several actions are listed once for each use.
    pub payloads: Vec<Result<Payload, PayloadError>>,
}

impl Manifest {
    /// Parses the lines of a manifest, given without their line endings, as
    /// from [`str::lines`]. All actions have to be valid.
    pub fn parse<'a>(lines: impl IntoIterator<Item = &'a str>) -> Result<Self, ParseError> {
        let mut builder = Builder::default();
        let mut continued = String::new();

        for (index, text) in lines.into_iter().enumerate() {
            let text = text.trim_start();
            if let Some(text) = text.strip_suffix('\\') {
                continued.push_str(text);
                continue;
            }

            let added = if continued.is_empty() {
                builder.add(text)
            } else {
                continued.push_str(text);
                let added = builder.add(&continued);
                continued.clear();
                added
            };
            let line = index + 1;
            added.map_err(|source| ParseError { line, source })?;
        }

        // Clients ignore a last line that is continued, so it is not an error.
        Ok(Self {
            fmri: builder.fmri.or(builder.old_fmri),
            payloads: builder.payloads,
        })
    }
}

#[derive(Default)]
struct Builder {
    fmri: Option<Result<Fmri, FmriError>>,
    /// From the attribute that very old manifests have instead.
    old_fmri: Option<Result<Fmri, FmriError>>,
    payloads: Vec<Result<Payload, PayloadError>>,
}

impl Builder {
    fn add(&mut self, line: &str) -> Result<(), ActionError> {
        if line.is_empty() || line.starts_with('#') {
            return Ok(());
        }
        let action = Action::parse(line)?;
        if let Some((name, mut values)) = action.as_attribute() {
            // If several actions set the attribute, the last of them counts.
            match name {
                "pkg.fmri" => self.fmri = values.next().map(str::parse),
                "fmri" => self.old_fmri = values.next().map(str::parse),
                _ => {}
            }
        }
        self.payloads.extend(payload::payloads(&action));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Manifest {
        Manifest::parse(text.lines()).unwrap()
    }

    fn fmri(text: &str) -> Option<String> {
        parse(text).fmri.map(|fmri| fmri.unwrap().to_string())
    }

    #[test]
    fn comments_blank_lines_and_continuations() {
        let text = concat!(
            "# comment\n",
            "\n",
            "   \t\n",
            "  # indented, continued \\\n",
            "not an action\n",
            "set name=pkg.fmri \\\r\n",
            "    value=\"pkg:/a\" \\\n",
            "    \"@1.0\"",
        );
        assert_eq!(fmri(text).unwrap(), "pkg:/a@1.0,5.11");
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
        for end in ["\\", "set name=pkg.fmri value=pkg:/b@1 \\"] {
            let text = format!("set name=pkg.fmri value=pkg:/a@1\n{end}");
            assert_eq!(fmri(&text).unwrap(), "pkg:/a@1,5.11");
        }
    }

    #[test]
    fn package_name() {
        for (text, expected) in [
            ("", None),
            ("set name=x value=pkg:/a@1", None),
            ("depend fmri=pkg:/a@1 type=require", None),
            ("set fmri=pkg:/a@1", Some("pkg:/a@1,5.11")),
            (
                "set pkg.fmri=pkg:/a@1\nset name=fmri value=pkg:/b@1",
                Some("pkg:/a@1,5.11"),
            ),
            (
                "set name=pkg.fmri value=pkg:/a@1\nset name=pkg.fmri value=pkg:/b@1 value=pkg:/c@1",
                Some("pkg:/b@1,5.11"),
            ),
        ] {
            assert_eq!(fmri(text).as_deref(), expected, "{text}");
        }
        assert!(parse("set name=pkg.fmri value=@").fmri.unwrap().is_err());
    }
}
