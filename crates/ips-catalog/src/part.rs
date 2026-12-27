// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::collections::BTreeMap;
use std::fmt;

use ips_types::{Digest, Fmri, FmriError};
use serde::Deserialize;
use serde::de::{IgnoredAny, MapAccess, Visitor};

use crate::CatalogError;
use crate::attrs::{non_null_string, sha1};

/// One package version, as listed in a catalog.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Package {
    /// Produced by [`CatalogPart::packages`] with both a publisher and a version.
    pub fmri: Fmri,
    /// SHA-1 of the complete manifest file. Only `catalog.base.C` has these.
    pub manifest_digest: Option<Digest>,
}

/// A parsed catalog part: package versions by publisher and name.
#[derive(Debug, Clone)]
pub struct CatalogPart(Vec<(String, BTreeMap<String, Vec<RawEntry>>)>);

#[derive(Debug, Clone, Deserialize)]
struct RawEntry {
    version: String,
    #[serde(
        default,
        rename = "signature-sha-1",
        deserialize_with = "non_null_string"
    )]
    manifest_digest: Option<String>,
}

struct RawPart(Vec<(String, BTreeMap<String, Vec<RawEntry>>)>);

impl<'de> Deserialize<'de> for RawPart {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PartVisitor;

        impl<'de> Visitor<'de> for PartVisitor {
            type Value = RawPart;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a catalog part JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut publishers = BTreeMap::new();
                while let Some(key) = map.next_key::<String>()? {
                    // Such keys hold metadata about the file instead of a publisher.
                    if key.starts_with('_') {
                        let _: IgnoredAny = map.next_value()?;
                    } else {
                        let stems: BTreeMap<String, Vec<RawEntry>> = map.next_value()?;
                        publishers.insert(key, stems);
                    }
                }
                Ok(RawPart(publishers.into_iter().collect()))
            }
        }

        deserializer.deserialize_map(PartVisitor)
    }
}

impl CatalogPart {
    /// Parses a part, without verifying its signature.
    pub fn parse(json: &[u8]) -> Result<Self, CatalogError> {
        let raw: RawPart = serde_json::from_slice(json)?;
        Ok(Self(raw.0))
    }

    /// All listed package versions, each validated separately.
    pub fn packages(&self) -> impl Iterator<Item = Result<Package, CatalogError>> {
        self.0.iter().flat_map(|(publisher, stems)| {
            stems.iter().flat_map(move |(stem, entries)| {
                entries
                    .iter()
                    .map(move |entry| package(publisher, stem, entry))
            })
        })
    }
}

fn package(publisher: &str, stem: &str, entry: &RawEntry) -> Result<Package, CatalogError> {
    let version = entry.version.parse().map_err(FmriError::from)?;
    Ok(Package {
        fmri: Fmri::new(Some(publisher), stem, Some(version))?,
        manifest_digest: entry.manifest_digest.as_deref().map(sha1).transpose()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PART: &str = r#"{
        "_FEATURE": ["x"],
        "pub1": {
            "../b": [{"version": "1"}],
            "a": [
                {"version": "1,5.11:20260101T000000Z", "actions": ["set name=a value=\"b\""]},
                {"version": "2", "signature-sha-1": "a9993e364706816aba3e25717850c26c9cd0d89d"}
            ]
        },
        "pub2": {"a": [{"version": "x"}]},
        "_SIGNATURE": {}
    }"#;

    #[test]
    fn invalid_entries_do_not_affect_others() {
        let part = CatalogPart::parse(PART.as_bytes()).unwrap();
        let packages: Vec<_> = part.packages().collect();
        let [Err(_), Ok(first), Ok(second), Err(_)] = &packages[..] else {
            panic!("{packages:?}")
        };
        assert_eq!(
            first.fmri.to_string(),
            "pkg://pub1/a@1,5.11:20260101T000000Z"
        );
        assert_eq!(first.manifest_digest, None);
        assert!(second.manifest_digest.is_some());
    }

    #[test]
    fn rejects_invalid() {
        for json in [
            "",
            "[]",
            "{",
            r#"{"p":[]}"#,
            r#"{"p":{"a":[{}]}}"#,
            r#"{"p":{"a":[{"version":"1","signature-sha-1":null}]}}"#,
        ] {
            assert!(CatalogPart::parse(json.as_bytes()).is_err(), "{json}");
        }
        assert_eq!(CatalogPart::parse(b"{}").unwrap().packages().count(), 0);
    }
}
