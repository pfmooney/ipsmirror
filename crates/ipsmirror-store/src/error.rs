// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::io;
use std::path::{Path, PathBuf};
use std::str::Utf8Error;

use ips_catalog::{CatalogError, SignatureError};
use ips_types::ContentHash;

use crate::RepoName;

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("cannot access {path}")]
    Io { path: PathBuf, source: io::Error },
    #[error("database error")]
    Database(#[from] rusqlite::Error),
    #[error("{0} is in use by another server")]
    InUse(PathBuf),
    #[error("{0} is neither empty nor a state directory")]
    NotAStateDirectory(PathBuf),
    #[error("unknown state directory layout {0:?}")]
    UnknownLayout(String),
    #[error(
        "the state directory is from another version of ipsmirror (database schema {0}) and \
         cannot be used; start with a new one and add the repositories again"
    )]
    UnknownSchema(i64),
    #[error("unknown repository {0}")]
    UnknownRepo(RepoName),
    /// What was to be stored came from sources that no longer count.
    #[error("repository {0} was removed or changed meanwhile")]
    RepoChanged(RepoName),
    #[error("repository {0} already exists")]
    RepoExists(RepoName),
    /// No stored manifest of the repository has a usable hash for the file.
    #[error("nothing is known to verify {0} with")]
    Unverifiable(ContentHash),
    /// They are no longer in the database, and thus not used anymore.
    #[error("{left} of {removed} removed files are left on disk, see the log of the server")]
    NotDeleted { left: usize, removed: usize },
    #[error("{0} lacks a publisher or version")]
    IncompleteFmri(String),
    /// The data offered is not acceptable, which is the fault of its source.
    /// All other errors are local problems.
    #[error(transparent)]
    Rejected(#[from] Rejection),
}

/// Why downloaded data was not stored.
#[derive(Debug, thiserror::Error)]
pub enum Rejection {
    #[error("content does not have the expected size and hashes")]
    Mismatch,
    #[error("manifest is not UTF-8")]
    Encoding(#[from] Utf8Error),
    #[error("invalid manifest")]
    Manifest(#[from] ips_manifest::ParseError),
    #[error("manifest belongs to another package")]
    WrongPackage,
    #[error(transparent)]
    Catalog(#[from] CatalogError),
    #[error("cannot verify {file}")]
    Signature {
        file: String,
        source: SignatureError,
    },
    #[error("catalog file {0} is missing")]
    MissingFile(String),
    #[error("{0} is not listed in catalog.attrs")]
    UnlistedFile(String),
    #[error(
        "the catalog has packages of several publishers, such as {0} and {1}; add the one to \
         mirror to the URL of the main source, as in http://host/repo/{0}"
    )]
    SeveralPublishers(String, String),
}

/// Adds the path to an I/O error.
pub(crate) trait AtPath<T> {
    fn at(self, path: &Path) -> Result<T>;
}

impl<T> AtPath<T> for io::Result<T> {
    fn at(self, path: &Path) -> Result<T> {
        self.map_err(|source| Error::Io {
            path: path.to_owned(),
            source,
        })
    }
}
