// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Checks of downloaded data, before it is stored

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use flate2::read::MultiGzDecoder;
use ips_catalog::{CatalogAttrs, CatalogFile, CatalogPart, FileInfo, Package};
use ips_manifest::Manifest;
use ips_types::{ContentHash, Digest, Fmri, HashAlgorithm, Hasher};

use crate::error::AtPath;
use crate::{Rejection, Result};

pub(crate) const ATTRS: &str = "catalog.attrs";
/// The part that lists all packages.
const BASE: &str = "catalog.base.C";

/// The hashes of one piece of data, as far as they are known.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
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
#[derive(Debug, PartialEq, Eq, Hash)]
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
#[derive(Debug, PartialEq, Eq, Hash)]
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

/// Upper bound on decompressed size when a manifest omits `pkg.size`.
/// Prevents a small gzip bomb from spinning a blocking worker indefinitely.
const MAX_UNBOUNDED_CONTENT_SIZE: u64 = 4 * 1024 * 1024 * 1024;

/// Checks a complete file. If size and hashes of its content were needed for
/// this, they are returned.
pub(crate) fn check_file(
    requirements: &[Requirement],
    file: &Measured,
    path: &Path,
) -> Result<Option<Measured>> {
    let accepted = |content| requirements.iter().any(|r| r.accepts(file, content));
    if accepted(None) {
        return Ok(None);
    }
    if accepted(Some(file)) {
        return Ok(Some(file.clone()));
    }

    // The largest acceptable size limits what a small file can expand to.
    // Only consider requirements whose compressed-file constraints (e.g. csize)
    // already match, so mismatched files are rejected without decompressing.
    let content_sizes = requirements
        .iter()
        .filter(|r| r.needs_content() && r.file.accepts(file))
        .map(|r| r.content.size.unwrap_or(MAX_UNBOUNDED_CONTENT_SIZE));
    let Some(max_size) = content_sizes.max() else {
        return Err(Rejection::Mismatch.into());
    };
    let compressed = File::open(path).at(path)?;
    let content = MultiGzDecoder::new(compressed).take(max_size.saturating_add(1));
    match Measured::read(content) {
        Ok(content) if accepted(Some(&content)) => Ok(Some(content)),
        // Errors of the system have a code, those of the decoder do not.
        Err(error) if error.raw_os_error().is_some() => Err(error).at(path),
        _ => Err(Rejection::Mismatch.into()),
    }
}

/// Checks a manifest, given with its actual hashes.
pub(crate) fn check_manifest(
    package: &Package,
    content: &[u8],
    actual: &Digests,
) -> Result<Manifest, Rejection> {
    let expected = package.manifest_digest.as_ref();
    if let Some(expected) = expected {
        let actual_value = match expected.algorithm() {
            HashAlgorithm::Sha1 => actual.sha1.as_ref(),
            HashAlgorithm::Sha256 => actual.sha256.as_ref(),
            HashAlgorithm::Sha512t256 => actual.sha512t_256.as_ref(),
        };
        if actual_value != Some(expected.value()) {
            return Err(Rejection::Mismatch);
        }
    }
    let manifest = Manifest::parse(str::from_utf8(content)?.lines())?;
    let is_same = |fmri: &Fmri| {
        fmri.stem() == package.fmri.stem()
            && fmri.version() == package.fmri.version()
            // Old manifests do not name one.
            && (expected.is_some()
                || fmri.publisher().is_none()
                || fmri.publisher() == package.fmri.publisher())
    };
    match manifest.fmri() {
        Some(Ok(fmri)) if is_same(&fmri) => {}
        None if expected.is_some() => {}
        _ => return Err(Rejection::WrongPackage),
    }
    Ok(manifest)
}

/// Checks `catalog.attrs`, and returns the files it lists.
pub(crate) fn check_attrs(content: &[u8]) -> Result<BTreeMap<CatalogFile, FileInfo>, Rejection> {
    check_signature(ATTRS, content, None)?;
    let attrs = CatalogAttrs::parse(content)?;
    let has_base = attrs.files.keys().any(|name| name.as_str() == BASE);
    if !has_base && attrs.package_version_count != Some(0) {
        return Err(Rejection::MissingFile(BASE.to_owned()));
    }
    Ok(attrs.files)
}

/// Checks another file of a catalog. For the one that lists all packages, these
/// are returned.
pub(crate) fn check_catalog_file(
    name: &CatalogFile,
    content: &[u8],
    info: &FileInfo,
) -> Result<Option<Vec<Package>>, Rejection> {
    check_signature(name.as_str(), content, info.signature.as_ref())?;
    if name.as_str() != BASE {
        return Ok(None);
    }
    let part = CatalogPart::parse(content)?;
    let valid = part.packages().filter_map(|package| {
        package
            .inspect_err(|error| {
                tracing::warn!(
                    error = %ips_types::WithCauses(error),
                    "ignoring invalid catalog entry"
                )
            })
            .ok()
    });
    Ok(Some(valid.collect()))
}

fn check_signature(name: &str, content: &[u8], listed: Option<&Digest>) -> Result<(), Rejection> {
    ips_catalog::verify(content, listed)
        .map(|_| ())
        .map_err(|source| Rejection::Signature {
            file: name.to_owned(),
            source,
        })
}
