// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Everything about the SQLite database. Knows nothing about files on disk.

mod files;
mod packages;
mod query;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::str::FromStr;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ips_catalog::Package;
use ips_types::Fmri;
use rusqlite::types::Type;
use rusqlite::{
    Connection, ErrorCode, OptionalExtension, Row, Transaction, TransactionBehavior, params,
};

use crate::verify::ATTRS;
use crate::{Error, RepoName, Result};

pub(crate) use packages::ManifestRow;
pub use query::{FileFilter, FileId, FileInfo, RefreshState, RepoStatus, Status};

/// To be raised with every change of the schema.
const SCHEMA_VERSION: i64 = 3;

/// The records about repositories, packages and files.
///
/// There is a single connection, which threads take turns to use. It keeps the
/// database locked, so that no other process can use the state directory.
#[derive(Debug)]
pub struct Database {
    conn: Mutex<Connection>,
}

impl Database {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        match open_exclusive(path) {
            Ok(conn) => Ok(Self {
                conn: Mutex::new(conn),
            }),
            Err(Error::Database(error))
                if error.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) =>
            {
                Err(Error::InUse(path.to_owned()))
            }
            Err(error) => Err(error),
        }
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().expect("no panics while locked")
    }

    /// Runs a transaction that a power failure may undo. Later transactions
    /// are then undone too.
    fn transaction<T>(&self, f: impl FnOnce(&Transaction) -> Result<T>) -> Result<T> {
        transaction(&mut self.lock(), f)
    }

    /// Runs a transaction that is on disk when this returns. This is needed if
    /// files are to be deleted afterwards, and for what users enter.
    fn durable_transaction<T>(&self, f: impl FnOnce(&Transaction) -> Result<T>) -> Result<T> {
        let mut conn = self.lock();
        conn.pragma_update(None, "synchronous", "FULL")?;
        let result = transaction(&mut conn, f);
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        result
    }
}

/// Where a repository is fetched from. The URLs are not checked here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sources {
    pub main: String,
    pub mirrors: BTreeSet<String>,
}

/// A repository as it was when it was looked up.
///
/// What was fetched from its sources can only be stored while it still has
/// them, and was not removed. Otherwise, this fails with
/// [`Error::RepoChanged`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repo {
    name: RepoName,
    sources: Sources,
    /// ID and revision. Neither is ever reused, and later ones are greater.
    pub(crate) version: (i64, i64),
}

impl Repo {
    pub fn name(&self) -> &RepoName {
        &self.name
    }

    pub fn sources(&self) -> &Sources {
        &self.sources
    }
}

/// All repositories at one point in time.
///
/// Every change of them returns the result, which must not be ignored where a
/// copy is kept.
#[derive(Debug)]
#[must_use]
pub struct Repos {
    /// Increases with each change, as long as the database is open.
    pub number: u64,
    pub by_name: BTreeMap<RepoName, Repo>,
}

/// Repositories and their catalogs
impl Database {
    /// Fails with [`Error::RepoExists`] if there already is one of this name.
    pub(crate) fn add_repo(&self, repo: &RepoName, sources: &Sources) -> Result<Repos> {
        self.durable_transaction(|tx| {
            let added = tx.execute(
                "INSERT INTO repo (name, url) VALUES (?, ?) ON CONFLICT DO NOTHING",
                [repo.as_str(), &sources.main],
            )?;
            if added == 0 {
                return Err(Error::RepoExists(repo.clone()));
            }
            insert_mirrors(tx, tx.last_insert_rowid(), sources)?;
            repos(tx)
        })
    }

    /// Replaces the sources of a repository, and keeps all that is stored.
    pub(crate) fn set_sources(&self, repo: &RepoName, sources: &Sources) -> Result<Repos> {
        self.durable_transaction(|tx| {
            let id = repo_id(tx, repo)?;
            tx.execute(
                "UPDATE repo SET url = ?, revision = revision + 1 WHERE id = ?",
                params![sources.main, id],
            )?;
            tx.execute("DELETE FROM mirror WHERE repo_id = ?", [id])?;
            insert_mirrors(tx, id, sources)?;
            repos(tx)
        })
    }

    pub fn repos(&self) -> Result<Repos> {
        repos(&self.lock())
    }

    pub fn repo(&self, name: &RepoName) -> Result<Repo> {
        let repo = self.repos()?.by_name.remove(name);
        repo.ok_or_else(|| Error::UnknownRepo(name.clone()))
    }

    /// The publisher of all packages in the current catalog, if there are any.
    pub fn publisher(&self, repo: &RepoName) -> Result<Option<String>> {
        let conn = self.lock();
        let publisher = conn
            .prepare_cached("SELECT publisher FROM catalog_package WHERE repo_id = ? LIMIT 1")?
            .query_row([repo_id(&conn, repo)?], |row| row.get(0))
            .optional()?;
        Ok(publisher)
    }

    /// Fails unless the repository still is what it was. Returns the number of
    /// its current catalog.
    pub(crate) fn check_repo(&self, repo: &Repo) -> Result<Option<i64>> {
        let conn = self.lock();
        let id = current_id(&conn, repo)?;
        let sql = "SELECT catalog FROM repo WHERE id = ?";
        Ok(conn.query_row(sql, [id], |row| row.get(0))?)
    }

    pub(crate) fn delete_repo(&self, repo: &RepoName) -> Result<Repos> {
        self.durable_transaction(|tx| {
            tx.execute("DELETE FROM repo WHERE id = ?", [repo_id(tx, repo)?])?;
            packages::delete_unused_payloads(tx)?;
            repos(tx)
        })
    }

    /// All repositories and the number of their current catalog, if any.
    pub(crate) fn catalogs(&self) -> Result<Vec<(RepoName, Option<i64>)>> {
        let conn = self.lock();
        let mut query = conn.prepare("SELECT name, catalog FROM repo")?;
        let repos = query.query_map([], |row| Ok((parsed(row, "name")?, row.get("catalog")?)))?;
        Ok(repos.collect::<Result<_, _>>()?)
    }

    /// Whether the packages of a catalog are known. Its files may be damaged.
    pub fn has_catalog(&self, repo: &RepoName) -> Result<bool> {
        Ok(self.catalog_file(repo, ATTRS)?.is_some())
    }

    /// The number of the current catalog, and the size of one of its files.
    pub(crate) fn catalog_file(&self, repo: &RepoName, name: &str) -> Result<Option<(i64, u64)>> {
        let conn = self.lock();
        let mut query = conn.prepare_cached(
            "SELECT catalog, size FROM catalog_file JOIN repo ON repo.id = repo_id
            WHERE repo.name = ? AND catalog_file.name = ?",
        )?;
        let file = query.query_row([repo.as_str(), name], |row| Ok((row.get(0)?, row.get(1)?)));
        Ok(file.optional()?)
    }

    pub(crate) fn replace_catalog(
        &self,
        repo: &Repo,
        number: i64,
        sizes: &BTreeMap<String, u64>,
        packages: &[Package],
    ) -> Result<()> {
        self.durable_transaction(|tx| {
            let repo_id = current_id(tx, repo)?;
            clear_catalog(tx, repo_id)?;
            tx.execute(
                "UPDATE repo SET catalog = ? WHERE id = ?",
                [number, repo_id],
            )?;
            let mut insert = tx.prepare_cached("INSERT INTO catalog_file VALUES (?, ?, ?)")?;
            for (name, size) in sizes {
                insert.execute(params![repo_id, name, size])?;
            }
            let mut insert =
                tx.prepare_cached("INSERT OR REPLACE INTO catalog_package VALUES (?, ?, ?, ?, ?)")?;
            for package in packages {
                let digest = package.manifest_digest.as_ref();
                insert.execute(params![
                    repo_id,
                    package.fmri.stem(),
                    package.fmri.version().map(ToString::to_string),
                    package.fmri.publisher(),
                    digest.map(|digest| digest.value().as_str()),
                ])?;
            }
            Ok(())
        })
    }

    pub(crate) fn clear_catalog(&self, repo: &RepoName) -> Result<()> {
        self.durable_transaction(|tx| clear_catalog(tx, repo_id(tx, repo)?))
    }
}

fn open_exclusive(path: &Path) -> Result<Connection> {
    let mut conn = Connection::open(path)?;
    conn.busy_timeout(Duration::ZERO)?;
    conn.set_prepared_statement_cache_capacity(64);
    // With exclusive mode set before WAL is first used, no shared memory is
    // needed. The lock is taken by the first access, and kept.
    conn.pragma_update(None, "locking_mode", "EXCLUSIVE")?;
    conn.pragma_update(None, "foreign_keys", true)?;

    // Check schema version before switching to WAL mode so an unknown-schema
    // database is not mutated before we refuse it.
    let version: i64 = {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version != 0 && version != SCHEMA_VERSION {
            return Err(Error::UnknownSchema(version));
        }
        tx.commit()?;
        version
    };

    conn.pragma_update(None, "journal_mode", "WAL")?;
    if version == 0 {
        conn.pragma_update(None, "synchronous", "FULL")?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(include_str!("db/schema.sql"))?;
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        tx.commit()?;
    }
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    Ok(conn)
}

fn transaction<T>(conn: &mut Connection, f: impl FnOnce(&Transaction) -> Result<T>) -> Result<T> {
    let tx = conn.transaction()?;
    let value = f(&tx)?;
    tx.commit()?;
    Ok(value)
}

fn repos(conn: &Connection) -> Result<Repos> {
    let mut query = conn.prepare_cached(
        "SELECT repo.*, mirror.url AS mirror FROM repo LEFT JOIN mirror ON repo_id = repo.id",
    )?;
    let mut rows = query.query([])?;
    let mut by_name = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let name: RepoName = parsed(row, "name")?;
        let repo = Repo {
            name: name.clone(),
            sources: Sources {
                main: row.get("url")?,
                mirrors: BTreeSet::new(),
            },
            version: (row.get("id")?, row.get("revision")?),
        };
        let repo = by_name.entry(name).or_insert(repo);
        repo.sources
            .mirrors
            .extend(row.get::<_, Option<_>>("mirror")?);
    }
    Ok(Repos {
        number: conn.total_changes(),
        by_name,
    })
}

fn repo_id(conn: &Connection, repo: &RepoName) -> Result<i64> {
    conn.prepare_cached("SELECT id FROM repo WHERE name = ?")?
        .query_row([repo.as_str()], |row| row.get(0))
        .optional()?
        .ok_or_else(|| Error::UnknownRepo(repo.clone()))
}

/// Fails unless the repository still is what it was.
fn current_id(conn: &Connection, repo: &Repo) -> Result<i64> {
    conn.prepare_cached("SELECT id FROM repo WHERE id = ? AND revision = ?")?
        .query_row(repo.version, |row| row.get(0))
        .optional()?
        .ok_or_else(|| Error::RepoChanged(repo.name.clone()))
}

fn insert_mirrors(tx: &Transaction, repo_id: i64, sources: &Sources) -> Result<()> {
    let mut insert = tx.prepare_cached("INSERT INTO mirror VALUES (?, ?)")?;
    for url in &sources.mirrors {
        insert.execute(params![repo_id, url])?;
    }
    Ok(())
}

fn clear_catalog(tx: &Transaction, id: i64) -> Result<()> {
    tx.execute("UPDATE repo SET catalog = NULL WHERE id = ?", [id])?;
    tx.execute("DELETE FROM catalog_file WHERE repo_id = ?", [id])?;
    tx.execute("DELETE FROM catalog_package WHERE repo_id = ?", [id])?;
    Ok(())
}

fn conversion_error(error: impl std::error::Error + Send + Sync + 'static) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(0, Type::Text, Box::new(error))
}

/// Reads a column with the text form of a type.
fn parsed<T>(row: &Row, column: &str) -> rusqlite::Result<T>
where
    T: FromStr<Err: std::error::Error + Send + Sync + 'static>,
{
    row.get_ref(column)?
        .as_str()?
        .parse()
        .map_err(conversion_error)
}

fn parsed_option<T>(row: &Row, column: &str) -> rusqlite::Result<Option<T>>
where
    T: FromStr<Err: std::error::Error + Send + Sync + 'static>,
{
    let text = row.get_ref(column)?.as_str_or_null()?;
    text.map(str::parse).transpose().map_err(conversion_error)
}

/// Reads the columns that identify a package.
fn fmri(row: &Row) -> rusqlite::Result<Fmri> {
    let publisher = row.get_ref("publisher")?.as_str()?;
    let stem = row.get_ref("stem")?.as_str()?;
    Fmri::new(Some(publisher), stem, Some(parsed(row, "version")?)).map_err(conversion_error)
}

fn time(row: &Row, column: &str) -> rusqlite::Result<Option<SystemTime>> {
    Ok(row.get::<_, Option<i64>>(column)?.map(from_seconds))
}

fn now() -> i64 {
    to_seconds(SystemTime::now())
}

fn to_seconds(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_secs()).unwrap_or(i64::MAX),
        Err(before) => {
            let duration = before.duration();
            let secs = duration
                .as_secs()
                .saturating_add(u64::from(duration.subsec_nanos() > 0));
            i64::try_from(secs).map_or(i64::MIN, |s| -s)
        }
    }
}

fn from_seconds(seconds: i64) -> SystemTime {
    let distance = Duration::from_secs(seconds.unsigned_abs());
    if seconds < 0 {
        UNIX_EPOCH - distance
    } else {
        UNIX_EPOCH + distance
    }
}
