// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Parser and verifier for IPS v1 catalogs
//!
//! A catalog is a set of JSON files. [`CatalogAttrs`] lists the others: parts,
//! each holding some of the metadata of every package version, and update
//! logs, which record recent changes to the parts.

mod attrs;
mod part;
mod signature;

use ips_types::{FmriError, HashError, TimestampError};

pub use attrs::{CatalogAttrs, CatalogFile, FileInfo};
pub use part::{CatalogPart, Package};
pub use signature::{SignatureError, verify};

#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    #[error("invalid catalog JSON")]
    Json(#[from] serde_json::Error),
    #[error("unsupported catalog version {0}")]
    UnsupportedVersion(u64),
    #[error("invalid catalog file name {0:?}")]
    FileName(String),
    #[error(transparent)]
    Fmri(#[from] FmriError),
    #[error(transparent)]
    Hash(#[from] HashError),
    #[error(transparent)]
    Timestamp(#[from] TimestampError),
}
