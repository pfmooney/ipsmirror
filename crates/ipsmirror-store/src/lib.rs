// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! On-disk and SQLite state for ipsmirror
//!
//! A state directory contains:
//!
//! ```text
//! layout                             version of this layout
//! state.db                           SQLite database
//! tmp/                               incomplete files, removed when opening
//! files/aa/bb/aabbcc...              package contents, as received
//! files/aa/bb/aabbcc....<SHA-256>    the same content in other bytes
//! repos/<repo>/catalog/<number>/     a catalog; the database knows which
//! repos/<repo>/manifests/<package>   manifests
//! ```
//!
//! [`Disk`] handles the files and [`Database`] the records about them, both
//! without knowing the other. [`Store`] keeps the two consistent.

mod claims;
mod db;
mod disk;
mod error;
mod names;
mod store;
#[cfg(test)]
mod tests;
mod verify;

use std::time::SystemTime;

pub use db::{
    Database, FileFilter, FileId, FileInfo, RefreshState, Repo, RepoStatus, Sources, Status,
};
pub use disk::{Disk, DiskFile, FileWriter};
pub use error::{Error, Rejection, Result};
pub use names::{FileKey, RepoName, RepoNameError};
pub use store::Store;

/// Metadata as received from upstream: a manifest or a catalog file.
#[derive(Debug, Clone, Copy)]
pub struct Document<'a> {
    pub content: &'a [u8],
    /// The `Last-Modified` header. It becomes the modification time of the
    /// file, which is the time of the download otherwise.
    pub last_modified: Option<SystemTime>,
}
