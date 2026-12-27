// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::fmt;
use std::net::Ipv6Addr;
use std::str::FromStr;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};

use crate::{Version, VersionError};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FmriError {
    #[error("no '/' after the publisher in {0:?}")]
    UnterminatedPublisher(String),
    #[error("invalid publisher {0:?}")]
    Publisher(String),
    #[error("invalid package name {0:?}")]
    Stem(String),
    #[error("invalid package version")]
    Version(#[from] VersionError),
    #[error("percent-encoded package name is not UTF-8")]
    Encoding,
}

/// Everything except the unreserved URL characters.
const ESCAPED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// A package identifier: `pkg://publisher/stem@version`.
///
/// Publisher and version are optional. All parts are validated, so an `Fmri`
/// never holds control characters, empty path segments, or segments starting
/// with a dot. Lengths are not limited.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Fmri {
    publisher: Option<String>,
    stem: String,
    version: Option<Version>,
}

impl Fmri {
    pub fn new(
        publisher: Option<&str>,
        stem: &str,
        version: Option<Version>,
    ) -> Result<Self, FmriError> {
        if let Some(publisher) = publisher.filter(|p| !is_valid_publisher(p)) {
            return Err(FmriError::Publisher(publisher.to_owned()));
        }
        if !stem.split('/').all(is_valid_stem_segment) {
            return Err(FmriError::Stem(stem.to_owned()));
        }
        Ok(Self {
            publisher: publisher.map(str::to_owned),
            stem: stem.to_owned(),
            version,
        })
    }

    pub fn publisher(&self) -> Option<&str> {
        self.publisher.as_deref()
    }

    /// The package name, such as `compress/gzip`.
    pub fn stem(&self) -> &str {
        &self.stem
    }

    pub fn version(&self) -> Option<&Version> {
        self.version.as_ref()
    }

    /// Encodes stem and version, without publisher, as one URL path segment.
    /// The result is also safe to use as a file name if it is not too long.
    pub fn to_url_segment(&self) -> String {
        let mut segment = utf8_percent_encode(&self.stem, ESCAPED).to_string();
        if let Some(version) = &self.version {
            segment.push('@');
            segment.extend(utf8_percent_encode(&version.to_string(), ESCAPED));
        }
        segment
    }

    /// Decodes a URL path segment and parses the result.
    pub fn from_url_segment(segment: &str) -> Result<Self, FmriError> {
        // Invalid escapes are left in place by the decoder. They are caught
        // when parsing, as no part of an FMRI can contain a '%'.
        percent_decode_str(segment)
            .decode_utf8()
            .map_err(|_| FmriError::Encoding)?
            .parse()
    }
}

/// Accepts host names, and IPv6 addresses in brackets.
pub fn is_valid_publisher(s: &str) -> bool {
    if let Some(address) = s.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return address.parse::<Ipv6Addr>().is_ok();
    }
    !s.starts_with('.')
        && !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
}

fn is_valid_stem_segment(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_alphanumeric())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'+'))
}

/// Accepts the forms `pkg://publisher/stem`, `//publisher/stem`, `pkg:/stem`,
/// `/stem` and `stem`, each optionally followed by `@version`.
impl FromStr for Fmri {
    type Err = FmriError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (name, version) = match s.rsplit_once('@') {
            Some((name, version)) => (name, Some(version.parse()?)),
            None => (s, None),
        };
        let path = name
            .strip_prefix("pkg:")
            .filter(|path| path.starts_with('/'))
            .unwrap_or(name);
        let (publisher, stem) = if let Some(rest) = path.strip_prefix("//") {
            let (publisher, stem) = rest
                .split_once('/')
                .ok_or_else(|| FmriError::UnterminatedPublisher(s.to_owned()))?;
            // An empty publisher (`pkg:///stem`) means none was specified.
            (Some(publisher).filter(|p| !p.is_empty()), stem)
        } else {
            (None, path.strip_prefix('/').unwrap_or(path))
        };
        Self::new(publisher, stem, version)
    }
}

impl fmt::Display for Fmri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.publisher {
            Some(publisher) => write!(f, "pkg://{publisher}/{}", self.stem)?,
            None => write!(f, "pkg:/{}", self.stem)?,
        }
        if let Some(version) = &self.version {
            write!(f, "@{version}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = "pkg://omnios/compress/gzip@1.15,5.11-151060.0:20261022T123735Z";
    const SEGMENT: &str = "compress%2Fgzip@1.15%2C5.11-151060.0%3A20261022T123735Z";

    #[test]
    fn components() {
        let fmri: Fmri = FULL.parse().unwrap();
        assert_eq!(fmri.publisher(), Some("omnios"));
        assert_eq!(fmri.stem(), "compress/gzip");
        assert_eq!(
            fmri.version().unwrap().to_string(),
            "1.15,5.11-151060.0:20261022T123735Z"
        );
        assert_eq!(fmri.to_string(), FULL);
    }

    #[test]
    fn accepted_forms() {
        for (input, expected) in [
            ("pkg://pub.example.org/a/b", "pkg://pub.example.org/a/b"),
            ("//pub/a/b", "pkg://pub/a/b"),
            ("//[2001:DB8::1]/a@1", "pkg://[2001:DB8::1]/a@1,5.11"),
            ("pkg:///a/b", "pkg:/a/b"),
            ("pkg:/a/b", "pkg:/a/b"),
            ("/a/b", "pkg:/a/b"),
            ("a/b@1.0", "pkg:/a/b@1.0,5.11"),
            ("library/c++/sigc++", "pkg:/library/c++/sigc++"),
        ] {
            assert_eq!(input.parse::<Fmri>().unwrap().to_string(), expected);
        }
    }

    #[test]
    fn rejects_invalid() {
        for s in [
            "",
            "@1.0",
            "a@",
            "a@latest",
            "a@1.0@1.0",
            "pkg:",
            "pkg:a",
            "pkg:/",
            "pkg://pub",
            "pkg://pub/",
            "pkg://../a",
            "pkg://p_b/a",
            "pkg://p b/a",
            "pkg://2001:db8::1/a",
            "pkg://[2001:db8::1/a",
            "pkg://[..]/a",
            "pkg://[::1/../::1]/a",
            "pkg://[::1%25eth0]/a",
            "..",
            "../a",
            "a/../b",
            "a/./b",
            "a//b",
            "a/",
            "//a",
            "a/.hidden",
            "a\\b",
            "a b",
            "a\0",
            "a\n",
            "a%2Fb",
            "caf\u{e9}",
        ] {
            assert!(s.parse::<Fmri>().is_err(), "{s:?}");
        }
    }

    #[test]
    fn url_segment_round_trip() {
        let fmri = Fmri::from_url_segment(SEGMENT).unwrap();
        assert_eq!(fmri.stem(), "compress/gzip");
        assert_eq!(fmri.to_url_segment(), SEGMENT);

        let plus: Fmri = "library/c++@1".parse().unwrap();
        assert_eq!(plus.to_url_segment(), "library%2Fc%2B%2B@1%2C5.11");
        assert_eq!(
            Fmri::from_url_segment(&plus.to_url_segment()).unwrap(),
            plus
        );
    }

    #[test]
    fn url_segment_rejects_invalid() {
        for s in [
            "%2E%2E%2Fetc",
            "a%2F..%2Fb",
            "a%00",
            "a%0A",
            "a%",
            "a%zz",
            "a%252Fb",
            "a%ff",
        ] {
            assert!(Fmri::from_url_segment(s).is_err(), "{s:?}");
        }
    }

    #[test]
    fn empty_publisher_in_new_is_rejected() {
        assert_eq!(
            Fmri::new(Some(""), "a", None),
            Err(FmriError::Publisher(String::new()))
        );
        assert!(!is_valid_publisher(""));
        assert!(!is_valid_publisher(".example"));
        assert!(!is_valid_publisher("bad!pub"));
        assert!(is_valid_publisher("omnios"));
        assert!(is_valid_publisher("[::1]"));
    }
}
