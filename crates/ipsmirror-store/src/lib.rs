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
//! repos/<repo>/catalog/<number>/          a catalog; the database knows which
//! repos/<repo>/manifests/<package>+<sha1> manifests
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

pub use db::{
    Database, FileFilter, FileId, FileInfo, RefreshState, Repo, RepoStatus, Repos, Sources, Status,
};
pub use disk::{Budget, Disk, DiskFile, FileWriter, StagedFile};
pub use error::{Error, Rejection, Result};
pub use names::{FileKey, ManifestKey, RepoName, RepoNameError};
pub use store::{FileLookup, NewCatalog, Store, WantedFile};
