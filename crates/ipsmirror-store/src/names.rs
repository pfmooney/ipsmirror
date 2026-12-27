// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::fmt;
use std::str::FromStr;

use ips_types::{ContentHash, Fmri};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid repository name {0:?}")]
pub struct RepoNameError(String);

/// The name of a repository, such as `omnios/151060/core`.
///
/// Segments consist of ASCII letters, digits and `-._~+`, and do not start
/// with a dot.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RepoName(String);

impl RepoName {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// As names cannot contain a `%`, no two of them share a directory.
    pub(crate) fn dir_name(&self) -> String {
        self.0.replace('/', "%2F")
    }

    pub(crate) fn from_dir_name(name: &str) -> Option<Self> {
        name.replace("%2F", "/").parse().ok()
    }
}

impl FromStr for RepoName {
    type Err = RepoNameError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let is_valid_segment = |segment: &str| {
            !segment.is_empty()
                && !segment.starts_with('.')
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._~+".contains(&b))
        };
        let name = Self(s.to_owned());
        // 255 bytes is the usual limit for file names.
        if s.split('/').all(is_valid_segment) && name.dir_name().len() <= 255 {
            Ok(name)
        } else {
            Err(RepoNameError(name.0))
        }
    }
}

impl fmt::Display for RepoName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Identifies a stored package content file.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FileKey {
    /// The name that manifests use for the content.
    pub name: ContentHash,
    /// The SHA-256 hash of the file itself, if there already was another file
    /// for this name when it was stored.
    pub variant: Option<ContentHash>,
}

/// Identifies a stored manifest on disk.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ManifestKey {
    pub repo: RepoName,
    /// Present unless the encoded FMRI exceeded the path budget and was hashed.
    pub fmri: Option<Fmri>,
    pub sha1: ContentHash,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_round_trip() {
        for s in ["core", "omnios/151060/core", "a..b/~c+d"] {
            let name: RepoName = s.parse().unwrap();
            assert!(!name.dir_name().contains('/'));
            assert_eq!(RepoName::from_dir_name(&name.dir_name()), Some(name));
        }
    }

    #[test]
    fn rejects_hostile_names() {
        for s in [
            "",
            "/",
            "/etc",
            "a/",
            "a//b",
            ".",
            "..",
            "../a",
            "a/../b",
            "a/.b",
            "a%2Fb",
            "a\\b",
            "a b",
            "a\0",
            "a\n",
            "caf\u{e9}",
            &"x".repeat(256),
            &["x"; 100].join("/"),
        ] {
            assert!(s.parse::<RepoName>().is_err(), "{s:?}");
        }
    }
}
