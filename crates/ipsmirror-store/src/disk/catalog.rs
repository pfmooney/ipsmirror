// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::fs::File;
use std::path::{Path, PathBuf};

use super::{Disk, Temp, list, open_exact, remove_or_warn};
use crate::{RepoName, Result};

/// Catalogs, which are kept in numbered directories
impl Disk {
    /// Moves a catalog to its place, and returns its new number. That of the
    /// current one is not reused, even if its files are gone.
    pub(crate) fn place_catalog(
        &self,
        temp: Temp,
        repo: &RepoName,
        current: Option<i64>,
    ) -> Result<i64> {
        let relative = Path::new(&repo.dir_name()).join("catalog");
        let others = list(&self.repos_dir().join(&relative))?;
        let used = others.iter().filter_map(|path| number(path));
        let last = used.chain(current).max();
        let number = last.unwrap_or(0) + 1;
        temp.move_to(&self.repos_dir(), &relative.join(number.to_string()))?;
        Ok(number)
    }

    /// Returns `None` if the file is missing or has another size.
    pub(crate) fn open_catalog_file(
        &self,
        repo: &RepoName,
        number: i64,
        name: &str,
        size: u64,
    ) -> Result<Option<File>> {
        open_exact(&self.catalog_dir(repo, number).join(name), size)
    }

    /// See [`remove_file`](Self::remove_file).
    pub(crate) fn remove_catalog(&self, repo: &RepoName, number: i64) {
        remove_or_warn(&self.catalog_dir(repo, number));
    }

    /// Removes catalogs that were replaced, or left behind by a crash.
    pub(crate) fn remove_other_catalogs(&self, repo: &RepoName, current: i64) {
        match list(&self.catalogs_dir(repo)) {
            Ok(paths) => paths
                .iter()
                .filter(|path| number(path) != Some(current))
                .for_each(|path| {
                    remove_or_warn(path);
                }),
            Err(error) => tracing::warn!(
                error = &error as &dyn std::error::Error,
                "cannot remove old catalogs"
            ),
        }
    }

    fn catalogs_dir(&self, repo: &RepoName) -> PathBuf {
        self.repos_dir().join(repo.dir_name()).join("catalog")
    }

    fn catalog_dir(&self, repo: &RepoName, number: i64) -> PathBuf {
        self.catalogs_dir(repo).join(number.to_string())
    }
}

fn number(path: &Path) -> Option<i64> {
    path.file_name()?.to_str()?.parse().ok()
}
