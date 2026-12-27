// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Status, and selection of what to prune

use std::time::SystemTime;

use rusqlite::types::Value;
use rusqlite::{OptionalExtension, Row, ToSql, named_params};

use super::files::file_key;
use super::{Database, Repo, current_id, from_seconds, now, parsed, repo_id, time, to_seconds};
use crate::{FileKey, RepoName, Result};

/// Identifies a stored file until it is removed. Never reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileId(pub(crate) i64);

/// Selects files that meet all given conditions.
///
/// Conditions on packages must hold for all packages that use a file, so that
/// it is not selected if others need it too. They never select unused files.
#[derive(Debug, Clone, Default)]
pub struct FileFilter {
    /// A pattern for package names with `*`, `?` and `[...]`, which also match
    /// slashes.
    pub package: Option<String>,
    pub repo: Option<RepoName>,
    pub published_before: Option<SystemTime>,
    /// Not used by any package. No file meets this and a condition on packages.
    pub unused: bool,
    pub min_size: Option<u64>,
    pub downloaded_before: Option<SystemTime>,
    /// Files that were never accessed count from their download.
    pub accessed_before: Option<SystemTime>,
}

/// A stored package content file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileInfo {
    pub id: FileId,
    pub key: FileKey,
    pub size: u64,
    pub downloaded: SystemTime,
    pub accessed: Option<SystemTime>,
}

/// The outcome of past attempts to refresh a catalog.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RefreshState {
    pub last_check: Option<SystemTime>,
    pub last_success: Option<SystemTime>,
    /// Unset by a success.
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoStatus {
    pub repo: RepoName,
    pub refresh: RefreshState,
    /// Number of packages in the current catalog.
    pub catalog_packages: u64,
    pub manifests: u64,
    pub manifest_bytes: u64,
    /// Stored files that are used by this repository, and maybe by others.
    pub files: u64,
    pub file_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub repos: Vec<RepoStatus>,
    /// All stored files, each counted once.
    pub files: u64,
    pub file_bytes: u64,
}

impl Database {
    /// Records that a refresh was attempted just now.
    pub fn record_refresh(&self, repo: &Repo, result: Result<(), &str>) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE repo SET last_check = :now, last_error = :error,
                last_success = iif(:error IS NULL, :now, last_success)
            WHERE id = :id",
            named_params! {
                ":now": now(),
                ":error": result.err(),
                ":id": current_id(&conn, repo)?,
            },
        )?;
        Ok(())
    }

    pub fn refresh_state(&self, repo: &RepoName) -> Result<RefreshState> {
        let conn = self.lock();
        let id = repo_id(&conn, repo)?;
        Ok(conn.query_row("SELECT * FROM repo WHERE id = ?", [id], refresh_state)?)
    }

    /// Lists stored files, ordered by key.
    pub fn list_files(&self, filter: &FileFilter) -> Result<Vec<FileInfo>> {
        let conn = self.lock();
        let mut query = conn.prepare_cached(LIST_FILES_SQL)?;
        let files = query.query_map(&filter_params(filter).each_ref().map(as_param), file_info)?;
        Ok(files.collect::<Result<_, _>>()?)
    }

    /// Deletes those of the files that exist and meet the filter, and returns
    /// them.
    pub(crate) fn delete_files(
        &self,
        ids: &[FileId],
        filter: &FileFilter,
    ) -> Result<Vec<FileInfo>> {
        self.durable_transaction(|tx| {
            let mut delete = tx.prepare_cached(DELETE_FILES_SQL)?;
            let filter = filter_params(filter);
            let mut params = filter.each_ref().map(as_param).to_vec();
            let mut deleted = Vec::new();
            for id in ids {
                params.push((":id", &id.0));
                deleted.extend(delete.query_row(&*params, file_info).optional()?);
                params.pop();
            }
            Ok(deleted)
        })
    }

    pub fn status(&self) -> Result<Status> {
        let conn = self.lock();
        let mut query = conn.prepare_cached(
            "SELECT repo.*,
                (SELECT count(*) FROM catalog_package WHERE repo_id = repo.id) AS catalog_packages,
                (SELECT count(*) FROM package WHERE repo_id = repo.id) AS manifests,
                (SELECT ifnull(sum(manifest_size), 0) FROM package WHERE repo_id = repo.id)
                    AS manifest_bytes,
                count(used.size) AS files,
                ifnull(sum(used.size), 0) AS file_bytes
            FROM repo LEFT JOIN (
                SELECT DISTINCT repo_id, file.id, size
                FROM file JOIN file_use ON file_id = file.id JOIN package ON package.id = package_id
            ) AS used ON used.repo_id = repo.id
            GROUP BY repo.id ORDER BY repo.name",
        )?;
        let repos = query.query_map([], |row| {
            Ok(RepoStatus {
                repo: parsed(row, "name")?,
                refresh: refresh_state(row)?,
                catalog_packages: row.get("catalog_packages")?,
                manifests: row.get("manifests")?,
                manifest_bytes: row.get("manifest_bytes")?,
                files: row.get("files")?,
                file_bytes: row.get("file_bytes")?,
            })
        })?;
        let repos = repos.collect::<Result<_, _>>()?;
        let sql = "SELECT count(*), ifnull(sum(size), 0) FROM file";
        let (files, file_bytes) = conn.query_row(sql, [], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(Status {
            repos,
            files,
            file_bytes,
        })
    }
}

/// Whether a file meets a [`FileFilter`].
macro_rules! is_selected {
    () => {
        "size >= ifnull(:min_size, 0)
    AND (:downloaded IS NULL OR downloaded < :downloaded)
    AND (:accessed IS NULL OR ifnull(accessed, downloaded) < :accessed)
    AND CASE
        WHEN :unused THEN coalesce(:package, :repo, :published) IS NULL
            AND NOT EXISTS (SELECT 1 FROM file_use WHERE file_id = file.id)
        WHEN coalesce(:package, :repo, :published) IS NULL THEN true
        -- Whether all uses meet the conditions, or NULL without any.
        ELSE (
            SELECT min(stem GLOB ifnull(:package, '*')
                AND repo.name = ifnull(:repo, repo.name)
                AND (:published IS NULL OR ifnull(published < :published, false)))
            FROM file_use JOIN package ON package.id = package_id
                JOIN repo ON repo.id = repo_id
            WHERE file_id = file.id)
        END"
    };
}

const LIST_FILES_SQL: &str = concat!(
    "SELECT * FROM file WHERE ",
    is_selected!(),
    " ORDER BY name, variant"
);

const DELETE_FILES_SQL: &str = concat!(
    "DELETE FROM file WHERE id = :id AND ",
    is_selected!(),
    " RETURNING *"
);

type Param<T> = (&'static str, T);

fn filter_params(filter: &FileFilter) -> [Param<Value>; 7] {
    let seconds = |time: Option<SystemTime>| time.map(to_seconds).into();
    let repo = filter.repo.as_ref().map(ToString::to_string);
    let size = |size| i64::try_from(size).unwrap_or(i64::MAX);
    [
        (":package", filter.package.clone().into()),
        (":repo", repo.into()),
        (":published", seconds(filter.published_before)),
        (":unused", filter.unused.into()),
        (":min_size", filter.min_size.map(size).into()),
        (":downloaded", seconds(filter.downloaded_before)),
        (":accessed", seconds(filter.accessed_before)),
    ]
}

fn as_param((name, value): &Param<Value>) -> Param<&dyn ToSql> {
    (name, value)
}

fn file_info(row: &Row) -> rusqlite::Result<FileInfo> {
    Ok(FileInfo {
        id: FileId(row.get("id")?),
        key: file_key(row)?,
        size: row.get("size")?,
        downloaded: from_seconds(row.get("downloaded")?),
        accessed: time(row, "accessed")?,
    })
}

fn refresh_state(row: &Row) -> rusqlite::Result<RefreshState> {
    Ok(RefreshState {
        last_check: time(row, "last_check")?,
        last_success: time(row, "last_success")?,
        last_error: row.get("last_error")?,
    })
}
