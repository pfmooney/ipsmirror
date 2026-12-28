// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::fmt;
use std::str::FromStr;

use crate::{Timestamp, TimestampError};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VersionError {
    #[error("invalid dotted number sequence {0:?}")]
    DotSequence(String),
    #[error("package versions cannot have fractional seconds")]
    FractionalSeconds,
    #[error(transparent)]
    Timestamp(#[from] TimestampError),
}

/// A sequence of numbers such as `0.5.11`, compared element by element.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct DotSequence(Vec<u64>);

impl FromStr for DotSequence {
    type Err = VersionError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.split('.')
            .map(|part| {
                // `u64::from_str` would also accept a leading '+'.
                if !part.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                let value: u64 = part.parse().ok()?;
                (value == 0 || !part.starts_with('0')).then_some(value)
            })
            .collect::<Option<_>>()
            .map(Self)
            .ok_or_else(|| VersionError::DotSequence(s.to_owned()))
    }
}

impl fmt::Display for DotSequence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, n) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(".")?;
            }
            write!(f, "{n}")?;
        }
        Ok(())
    }
}

/// A package version: `release[,build_release][-branch][:timestamp]`.
///
/// An omitted build release means `5.11`, and is always written out.
///
/// The build release has no meaning for ordering in IPS. It is compared last
/// here, only so that ordering agrees with equality.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Version {
    // The derived ordering depends on the order of these fields.
    release: DotSequence,
    branch: Option<DotSequence>,
    timestamp: Option<Timestamp>,
    build_release: DotSequence,
}

impl Version {
    /// The version of the component itself, such as `1.15`.
    pub fn release(&self) -> impl fmt::Display {
        &self.release
    }

    pub fn build_release(&self) -> impl fmt::Display {
        &self.build_release
    }

    /// The time of publication.
    pub fn timestamp(&self) -> Option<Timestamp> {
        self.timestamp
    }
}

impl FromStr for Version {
    type Err = VersionError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (s, timestamp) = split_optional(s, ':');
        let (s, branch) = split_optional(s, '-');
        let (release, build_release) = split_optional(s, ',');

        let timestamp = match timestamp {
            Some(raw) => {
                let parsed: Timestamp = raw.parse()?;
                if raw.contains('.') {
                    return Err(VersionError::FractionalSeconds);
                }
                Some(parsed)
            }
            None => None,
        };
        Ok(Self {
            release: release.parse()?,
            branch: branch.map(str::parse).transpose()?,
            timestamp,
            build_release: match build_release {
                Some(build_release) => build_release.parse()?,
                None => DotSequence(vec![5, 11]),
            },
        })
    }
}

fn split_optional(s: &str, separator: char) -> (&str, Option<&str>) {
    match s.split_once(separator) {
        Some((head, tail)) => (head, Some(tail)),
        None => (s, None),
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{},{}", self.release, self.build_release)?;
        if let Some(branch) = &self.branch {
            write!(f, "-{branch}")?;
        }
        if let Some(timestamp) = &self.timestamp {
            write!(f, ":{timestamp}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(s: &str) -> Version {
        s.parse().unwrap()
    }

    #[test]
    fn timestamp() {
        let timestamp = version("1.0-1:20261022T141522Z").timestamp().unwrap();
        assert_eq!(timestamp.to_string(), "20261022T141522Z");
        assert_eq!(version("1.0-1").timestamp(), None);
    }

    #[test]
    fn round_trip() {
        for s in [
            "1,5.11",
            "0.5.11,5.10-0.111",
            "1.35,5.11:20261022T123808Z",
            "1.35,5.11-151060.0:20261022T123808Z",
        ] {
            assert_eq!(version(s).to_string(), s);
        }
    }

    #[test]
    fn parts() {
        let version = version("1.0,5.12-2");
        assert_eq!(version.release().to_string(), "1.0");
        assert_eq!(version.build_release().to_string(), "5.12");
    }

    #[test]
    fn omitted_build_release() {
        assert_eq!(version("1.0-2").to_string(), "1.0,5.11-2");
        assert_eq!(version("1.0-2"), version("1.0,5.11-2"));
    }

    #[test]
    fn ordering() {
        let ascending = [
            "1.2",
            "1.2-1",
            "1.2-1:20260101T000000Z",
            "1.2-1:20260101T000001Z",
            "1.2-1.0",
            "1.2-2:20200101T000000Z",
            "1.2.0",
            "1.10",
            "2",
        ];
        for pair in ascending.windows(2) {
            assert!(version(pair[0]) < version(pair[1]), "{pair:?}");
        }
        // A higher build release does not make a version newer.
        assert!(version("1.0,6.0-1") < version("1.0,5.11-2"));
        // Build release breaks ties when everything else matches.
        assert!(version("1.0,5.10-1") < version("1.0,5.11-1"));
        assert_eq!(
            version("18446744073709551615").to_string(),
            "18446744073709551615,5.11"
        );
    }

    #[test]
    fn rejects_invalid() {
        assert!(matches!(
            "1.0:not.a.time".parse::<Version>(),
            Err(VersionError::Timestamp(_))
        ));
        assert_eq!(
            "1.0:20260101T000000.000000Z".parse::<Version>(),
            Err(VersionError::FractionalSeconds)
        );
        for s in [
            "",
            ",5.11",
            "-1",
            ":20260101T000000Z",
            "1.",
            ".1",
            "1..2",
            "01.2",
            "+1",
            "1.a",
            "1.0,",
            "1.0-",
            "1.0-1-2",
            "1.0-1,5.11",
            "1.0:",
            "1.0:20260101T000000.000000Z",
            "1.0:20260101T000000.000001Z",
            "1.0:20261301T000000Z",
            "1.0 ",
            "1.0\n",
            "1.0/..",
            "18446744073709551616",
            "99999999999999999999999",
        ] {
            assert!(s.parse::<Version>().is_err(), "{s:?}");
        }
    }
}
