// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::borrow::Borrow;
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use ips_types::{Digest, HashAlgorithm, Timestamp};
use serde::Deserialize;

use crate::CatalogError;

/// The name of a catalog part (`catalog.base.C`) or update log
/// (`update.20261220T22Z.C`), validated to be safe as a file name.
///
/// `catalog.attrs` is not a valid value, as it is neither.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CatalogFile(String);

impl CatalogFile {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn parse_part(s: &str) -> Result<Self, CatalogError> {
        let mut fields = s.splitn(3, '.');
        let valid = matches!(
            (fields.next(), fields.next(), fields.next()),
            (Some("catalog"), Some(part), Some(locale)) if is_word(part) && is_locale(locale)
        );
        if valid && s.len() <= 255 {
            Ok(Self(s.to_owned()))
        } else {
            Err(CatalogError::FileName(s.to_owned()))
        }
    }

    fn parse_update(s: &str) -> Result<Self, CatalogError> {
        let mut fields = s.splitn(3, '.');
        let valid = matches!(
            (fields.next(), fields.next(), fields.next()),
            (Some("update"), Some(hour), Some(locale)) if is_hour(hour) && is_locale(locale)
        );
        if valid && s.len() <= 255 {
            Ok(Self(s.to_owned()))
        } else {
            Err(CatalogError::FileName(s.to_owned()))
        }
    }
}

impl FromStr for CatalogFile {
    type Err = CatalogError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_part(s).or_else(|_| Self::parse_update(s))
    }
}

fn is_word(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// Accepts names like `C` and `sr_RS.UTF-8@latin`.
fn is_locale(s: &str) -> bool {
    s.split(['.', '@']).all(is_word)
}

/// Checks for a valid calendar date and hour in the format `YYYYMMDDTHHZ`.
fn is_hour(s: &str) -> bool {
    s.len() == 12
        && s.is_ascii()
        && s.ends_with('Z')
        && format!("{}0000Z", &s[..11]).parse::<Timestamp>().is_ok()
}

impl Borrow<str> for CatalogFile {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CatalogFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What `catalog.attrs` says about another catalog file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileInfo {
    pub last_modified: Option<Timestamp>,
    /// To be passed to [`verify`](crate::verify) with the content of the file.
    pub signature: Option<Digest>,
}

/// The content of `catalog.attrs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogAttrs {
    pub last_modified: Option<Timestamp>,
    /// A catalog without any may lack `catalog.base.C`.
    pub package_version_count: Option<u64>,
    /// All parts and update logs.
    pub files: BTreeMap<CatalogFile, FileInfo>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct RawAttrs {
    last_modified: Option<String>,
    package_version_count: Option<u64>,
    parts: BTreeMap<String, RawFileInfo>,
    updates: BTreeMap<String, RawFileInfo>,
    version: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct RawFileInfo {
    last_modified: Option<String>,
    #[serde(
        default,
        rename = "signature-sha-1",
        deserialize_with = "non_null_string"
    )]
    signature: Option<String>,
}

impl CatalogAttrs {
    /// Parses `catalog.attrs`, without verifying its signature.
    pub fn parse(json: &[u8]) -> Result<Self, CatalogError> {
        let raw: RawAttrs = serde_json::from_slice(json)?;
        if raw.version != 1 {
            return Err(CatalogError::UnsupportedVersion(raw.version));
        }
        let mut files = BTreeMap::new();
        for (name, info) in raw.parts {
            files.insert(CatalogFile::parse_part(&name)?, info.try_into()?);
        }
        for (name, info) in raw.updates {
            files.insert(CatalogFile::parse_update(&name)?, info.try_into()?);
        }
        Ok(Self {
            last_modified: timestamp(raw.last_modified)?,
            package_version_count: raw.package_version_count,
            files,
        })
    }
}

impl TryFrom<RawFileInfo> for FileInfo {
    type Error = CatalogError;

    fn try_from(raw: RawFileInfo) -> Result<Self, Self::Error> {
        Ok(Self {
            last_modified: timestamp(raw.last_modified)?,
            signature: raw.signature.as_deref().map(sha1).transpose()?,
        })
    }
}

fn timestamp(value: Option<String>) -> Result<Option<Timestamp>, CatalogError> {
    Ok(value.as_deref().map(str::parse).transpose()?)
}

pub(crate) fn sha1(value: &str) -> Result<Digest, CatalogError> {
    Ok(Digest::new(HashAlgorithm::Sha1, value.parse()?)?)
}

pub(crate) fn non_null_string<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names() {
        for s in [
            "catalog.base.C",
            "catalog.summary.sr_RS.UTF-8@latin",
            "update.20261220T22Z.C",
        ] {
            assert_eq!(s.parse::<CatalogFile>().unwrap().as_str(), s);
        }
        for s in [
            "",
            "catalog.attrs",
            "catalog.base",
            "catalog.base.",
            "catalog..C",
            "catalog.base..",
            "catalog.base.C/../../x",
            "catalog./.C",
            "catalog.base.C\0",
            "catalog.base.C\n",
            "../catalog.base.C",
            "update.20261220T22.C",
            "update.2026122\u{0660}T2Z.C",
            "update.00009999T99Z.C",
            "update.20260229T12Z.C",
            "other.base.C",
            &format!("catalog.base.{}", "x".repeat(300)),
        ] {
            assert!(s.parse::<CatalogFile>().is_err(), "{s:?}");
        }
    }

    fn attrs(parts: &str, updates: &str, version: u64) -> Result<CatalogAttrs, CatalogError> {
        CatalogAttrs::parse(
            format!(
                r#"{{"last-modified":null,"parts":{parts},"updates":{updates},
                "version":{version},"unknown":[]}}"#
            )
            .as_bytes(),
        )
    }

    #[test]
    fn optional_values() {
        let attrs = attrs(r#"{"catalog.base.C":{}}"#, "{}", 1).unwrap();
        assert_eq!(attrs.last_modified, None);
        assert_eq!(attrs.package_version_count, None);
        let info = &attrs.files["catalog.base.C"];
        assert_eq!((info.last_modified, &info.signature), (None, &None));
    }

    #[test]
    fn empty_catalog() {
        let json = br#"{"last-modified":null,"package-version-count":0,"parts":{},"updates":{},"version":1}"#;
        let attrs = CatalogAttrs::parse(json).unwrap();
        assert_eq!(attrs.package_version_count, Some(0));
        assert!(attrs.files.is_empty());
    }

    #[test]
    fn rejects_invalid() {
        for (parts, updates, version) in [
            ("{}", "{}", 2),
            ("[]", "{}", 1),
            (r#"{"../x":{}}"#, "{}", 1),
            (r#"{"catalog.attrs":{}}"#, "{}", 1),
            (r#"{"catalog.base.C":{"signature-sha-1":"x"}}"#, "{}", 1),
            (r#"{"catalog.base.C":{"signature-sha-1":null}}"#, "{}", 1),
            (r#"{"catalog.base.C":{"last-modified":"x"}}"#, "{}", 1),
            (r#"{"update.20261220T22Z.C":{}}"#, "{}", 1),
            ("{}", r#"{"catalog.base.C":{}}"#, 1),
        ] {
            assert!(
                attrs(parts, updates, version).is_err(),
                "{parts} {updates} {version}"
            );
        }
    }
}
