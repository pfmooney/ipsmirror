// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Checks of downloaded data, before it is stored

use std::collections::BTreeMap;
use std::io::{self, Read};

use ips_catalog::{CatalogAttrs, CatalogFile, CatalogPart, Package};
use ips_manifest::Manifest;
use ips_types::{ContentHash, Digest, Fmri, HashAlgorithm, Hasher};

use crate::{Document, Rejection, Result};

pub(crate) const ATTRS: &str = "catalog.attrs";
/// The part that lists all packages.
const BASE: &str = "catalog.base.C";

/// The hashes of one piece of data, as far as they are known.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Digests {
    pub sha1: Option<ContentHash>,
    pub sha256: Option<ContentHash>,
    pub sha512t_256: Option<ContentHash>,
}

impl Digests {
    /// Returns `None` if there are different hashes for one algorithm.
    pub fn new(digests: &[Digest]) -> Option<Self> {
        let mut result = Self::default();
        for digest in digests {
            let known = match digest.algorithm() {
                HashAlgorithm::Sha1 => &mut result.sha1,
                HashAlgorithm::Sha256 => &mut result.sha256,
                HashAlgorithm::Sha512t256 => &mut result.sha512t_256,
            };
            if known.get_or_insert_with(|| digest.value().clone()) != digest.value() {
                return None;
            }
        }
        Some(result)
    }

    /// SHA-1, SHA-256 and SHA-512/256 in text form.
    pub fn as_strs(&self) -> [Option<&str>; 3] {
        [&self.sha1, &self.sha256, &self.sha512t_256]
            .map(|hash| hash.as_ref().map(ContentHash::as_str))
    }

    fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Whether `actual` has all of these hashes.
    fn accept(&self, actual: &Self) -> bool {
        let same =
            |expected: &Option<ContentHash>, actual| expected.is_none() || expected == actual;
        same(&self.sha1, &actual.sha1)
            && same(&self.sha256, &actual.sha256)
            && same(&self.sha512t_256, &actual.sha512t_256)
    }
}

/// Size and hashes of some data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Measured {
    pub size: u64,
    pub digests: Digests,
}

/// Computes a [`Measured`] from data as it is streamed.
#[derive(Debug)]
pub(crate) struct Meter {
    size: u64,
    hashers: [Hasher; 3],
}

impl Meter {
    pub fn new() -> Self {
        Self {
            size: 0,
            hashers: [
                HashAlgorithm::Sha1,
                HashAlgorithm::Sha256,
                HashAlgorithm::Sha512t256,
            ]
            .map(Hasher::new),
        }
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn update(&mut self, data: &[u8]) {
        self.size += data.len() as u64;
        for hasher in &mut self.hashers {
            hasher.update(data);
        }
    }

    pub fn finish(self) -> Measured {
        let [sha1, sha256, sha512t_256] = self
            .hashers
            .map(|hasher| Some(hasher.finish().value().clone()));
        Measured {
            size: self.size,
            digests: Digests {
                sha1,
                sha256,
                sha512t_256,
            },
        }
    }
}

impl Measured {
    pub fn read(mut data: impl Read) -> io::Result<Self> {
        let mut meter = Meter::new();
        let mut buffer = vec![0; 64 * 1024];
        loop {
            match data.read(&mut buffer)? {
                0 => return Ok(meter.finish()),
                count => meter.update(&buffer[..count]),
            }
        }
    }
}

/// What is known about some data before it was received.
#[derive(Debug)]
pub(crate) struct Expected {
    pub size: Option<u64>,
    pub digests: Digests,
}

impl Expected {
    fn accepts(&self, actual: &Measured) -> bool {
        self.size.is_none_or(|size| size == actual.size) && self.digests.accept(&actual.digests)
    }
}

/// What a manifest says about a file.
#[derive(Debug)]
pub(crate) struct Requirement {
    /// The file as transferred. Clients insist on these hashes if there are
    /// any.
    pub file: Expected,
    /// The content, which may have been transferred with or without
    /// compression. This only matters without hashes for `file`.
    pub content: Expected,
}

impl Requirement {
    /// Without any hash, nothing can be accepted.
    pub fn is_verifiable(&self) -> bool {
        !self.file.digests.is_empty() || !self.content.digests.is_empty()
    }

    /// Whether a file can only be verified by its content.
    pub fn needs_content(&self) -> bool {
        self.file.digests.is_empty()
    }

    /// Drops SHA-2 hashes where there is also a SHA-1 hash.
    pub fn drop_extra_sha2(&mut self) {
        for digests in [&mut self.file.digests, &mut self.content.digests] {
            if digests.sha1.is_some() {
                digests.sha256 = None;
                digests.sha512t_256 = None;
            }
        }
    }

    /// Checks a file, whose content is only known if that was needed before.
    pub fn accepts(&self, file: &Measured, content: Option<&Measured>) -> bool {
        self.file.accepts(file)
            && (!self.needs_content()
                || content.is_some_and(|content| self.content.accepts(content)))
    }
}

/// Checks a manifest, and returns it with its actual hash.
pub(crate) fn check_manifest(
    package: &Package,
    content: &[u8],
) -> Result<(Manifest, ContentHash), Rejection> {
    let mut hasher = Hasher::new(HashAlgorithm::Sha1);
    hasher.update(content);
    let sha1 = hasher.finish();
    let expected = package.manifest_digest.as_ref();
    if expected.is_some_and(|expected| *expected != sha1) {
        return Err(Rejection::Mismatch);
    }
    let manifest = Manifest::parse(str::from_utf8(content)?.lines())?;
    let is_same = |fmri: &Fmri| {
        fmri.stem() == package.fmri.stem() && fmri.version() == package.fmri.version()
    };
    match manifest.fmri() {
        Some(Ok(fmri)) if is_same(&fmri) => {}
        None if expected.is_some() => {}
        _ => return Err(Rejection::WrongPackage),
    }
    Ok((manifest, sha1.value().clone()))
}

/// Checks a catalog, and returns the packages it lists.
pub(crate) fn check_catalog(
    attrs: &Document,
    files: &BTreeMap<CatalogFile, Document>,
) -> Result<Vec<Package>, Rejection> {
    check_signature(ATTRS, attrs, None)?;
    let listed = CatalogAttrs::parse(attrs.content)?.files;
    for (name, document) in files {
        let info = listed
            .get(name)
            .ok_or_else(|| Rejection::UnlistedFile(name.to_string()))?;
        check_signature(name.as_str(), document, info.signature.as_ref())?;
    }
    for name in listed.keys() {
        if name.as_str().starts_with("catalog.") && !files.contains_key(name) {
            return Err(Rejection::MissingPart(name.to_string()));
        }
    }

    let (_, base) = files
        .iter()
        .find(|(name, _)| name.as_str() == BASE)
        .ok_or_else(|| Rejection::MissingPart(BASE.to_owned()))?;
    let part = CatalogPart::parse(base.content)?;
    let valid = part.packages().filter_map(|package| {
        package
            .inspect_err(|error| {
                tracing::warn!(
                    error = error as &dyn std::error::Error,
                    "ignoring invalid catalog entry"
                )
            })
            .ok()
    });
    Ok(valid.collect())
}

fn check_signature(
    name: &str,
    document: &Document,
    listed: Option<&Digest>,
) -> Result<(), Rejection> {
    ips_catalog::verify(document.content, listed)
        .map(|_| ())
        .map_err(|source| Rejection::Signature {
            file: name.to_owned(),
            source,
        })
}
