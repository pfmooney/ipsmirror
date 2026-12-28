// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use ips_catalog::Package;
use ips_manifest::{Manifest, Payload, PayloadError};
use ips_types::{ContentHash, Digest, Fmri, HashAlgorithm};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, named_params, params};

use super::files::{CONTENT_DIGEST_COLUMNS, FILE_DIGEST_COLUMNS, digests};
use super::{Database, Repo, conversion_error, current_id, fmri, parsed, parsed_option, repo_id};
use crate::verify::{Digests, Expected, Measured, Requirement};
use crate::{Error, RepoName, Result};

pub(crate) struct ManifestRow {
    /// Changes when the manifest is replaced.
    pub id: i64,
    /// Always has a publisher.
    pub fmri: Fmri,
    pub size: u64,
    pub sha1: ContentHash,
}

impl Database {
    /// Looks up a package in the current catalog. The FMRI needs a version,
    /// but not a publisher.
    pub fn catalog_package(&self, repo: &RepoName, fmri: &Fmri) -> Result<Option<Package>> {
        let conn = self.lock();
        let package = conn
            .prepare_cached(
                "SELECT * FROM catalog_package WHERE repo_id = ?1 AND stem = ?2 AND version = ?3
                    AND publisher = ifnull(?4, publisher)",
            )?
            .query_row(lookup_params(&conn, repo, fmri)?, package)
            .optional()?;
        Ok(package)
    }

    /// Packages of the current catalog without a manifest, or with one that
    /// differs from what the catalog says.
    pub fn missing_manifests(&self, repo: &RepoName) -> Result<Vec<Package>> {
        let conn = self.lock();
        let mut query = conn.prepare_cached(
            "SELECT c.* FROM catalog_package c
            LEFT JOIN package p USING (repo_id, stem, version, publisher)
            WHERE c.repo_id = ?
                AND (p.id IS NULL OR p.manifest_sha1 <> ifnull(c.manifest_sha1, p.manifest_sha1))",
        )?;
        let packages = query.query_map([repo_id(&conn, repo)?], package)?;
        Ok(packages.collect::<Result<_, _>>()?)
    }

    /// What the stored manifests of a repository say about a file, those of
    /// the latest packages first. There is only one entry unless they differ.
    ///
    /// Manifests of a former publisher do not count, as its files may be
    /// compressed in another way. As long as [`Self::publisher`] is not known,
    /// all do.
    pub(crate) fn requirements(
        &self,
        repo: &RepoName,
        name: &ContentHash,
    ) -> Result<Vec<Requirement>> {
        let conn = self.lock();
        let mut query = conn.prepare_cached(REQUIREMENTS)?;
        let rows = query.query_map(params![name.as_str(), repo_id(&conn, repo)?], |row| {
            Ok(Requirement {
                file: Expected {
                    size: row.get("compressed_size")?,
                    digests: digests(row, FILE_DIGEST_COLUMNS)?,
                },
                content: Expected {
                    size: row.get("size")?,
                    digests: digests(row, CONTENT_DIGEST_COLUMNS)?,
                },
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Finds a stored manifest that does not contradict the current catalog.
    pub(crate) fn manifest(&self, repo: &RepoName, fmri: &Fmri) -> Result<Option<ManifestRow>> {
        let conn = self.lock();
        let row = conn
            .prepare_cached(
                "SELECT p.* FROM package p
                LEFT JOIN catalog_package c USING (repo_id, stem, version, publisher)
                WHERE p.repo_id = ?1 AND p.stem = ?2 AND p.version = ?3
                    AND p.publisher = ifnull(?4, p.publisher)
                    AND p.manifest_sha1 = ifnull(c.manifest_sha1, p.manifest_sha1)
                ORDER BY (c.repo_id IS NOT NULL) DESC",
            )?
            .query_row(lookup_params(&conn, repo, fmri)?, manifest_row)
            .optional()?;
        Ok(row)
    }

    /// The stored manifests of all packages in the current catalog, ordered by
    /// package, without those that differ from what the catalog says. If a
    /// publisher is given, all others are left out.
    pub(crate) fn catalog_manifests(
        &self,
        repo: &RepoName,
        publisher: Option<&str>,
    ) -> Result<Vec<ManifestRow>> {
        let conn = self.lock();
        let mut query = conn.prepare_cached(
            "SELECT p.* FROM catalog_package c
            JOIN package p USING (repo_id, stem, version, publisher)
            WHERE c.repo_id = ?1 AND c.publisher = ifnull(?2, c.publisher)
                AND p.manifest_sha1 = ifnull(c.manifest_sha1, p.manifest_sha1)
            ORDER BY c.stem, c.version",
        )?;
        let rows = query.query_map(params![repo_id(&conn, repo)?, publisher], manifest_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Atomically replaces any existing manifest row for `fmri` with `manifest`,
    /// returning the SHA-1 of the replaced manifest if one existed.
    pub(crate) fn replace_package(
        &self,
        repo: &Repo,
        fmri: &Fmri,
        manifest: &Manifest,
        file: &Measured,
    ) -> Result<Option<ContentHash>> {
        let version = fmri
            .version()
            .ok_or_else(|| Error::IncompleteFmri(fmri.to_string()))?;
        let version_str = version.to_string();
        let published = version.timestamp().map(|time| time.unix_seconds());
        self.durable_transaction(|tx| {
            let repo_id = current_id(tx, repo)?;
            let existing: Option<(i64, ContentHash)> = tx
                .prepare_cached(
                    "SELECT id, manifest_sha1 FROM package
                    WHERE repo_id = ? AND stem = ? AND version = ? AND publisher = ?",
                )?
                .query_row(
                    params![repo_id, fmri.stem(), &version_str, fmri.publisher()],
                    |row| Ok((row.get("id")?, parsed(row, "manifest_sha1")?)),
                )
                .optional()?;

            let mut old_payloads = Vec::new();
            let old_sha1 = if let Some((old_id, old_sha1)) = existing {
                old_payloads = package_payload_ids(tx, old_id)?;
                tx.prepare_cached("DELETE FROM package WHERE id = ?")?
                    .execute([old_id])?;
                Some(old_sha1)
            } else {
                None
            };

            tx.prepare_cached(
                "INSERT INTO package (repo_id, stem, version, publisher, published,
                    manifest_size, manifest_sha1)
                VALUES (:repo_id, :stem, :version, :publisher, :published, :size, :sha1)",
            )?
            .execute(named_params! {
                ":repo_id": repo_id,
                ":stem": fmri.stem(),
                ":version": &version_str,
                ":publisher": fmri.publisher(),
                ":published": published,
                ":size": file.size,
                ":sha1": file.digests.sha1.as_ref().map(ContentHash::as_str),
            })?;
            insert_payloads(tx, tx.last_insert_rowid(), manifest.payloads())?;
            delete_orphaned_payloads(tx, &old_payloads)?;
            Ok(old_sha1)
        })
    }

    /// Deletes a package if it exists, along with any payloads no longer used.
    pub(crate) fn delete_package(&self, repo: &RepoName, fmri: &Fmri) -> Result<()> {
        self.durable_transaction(|tx| {
            let id: Option<i64> = tx
                .prepare_cached(
                    "SELECT id FROM package WHERE repo_id = ? AND stem = ? AND version = ?
                        AND publisher = ?",
                )?
                .query_row(lookup_params(tx, repo, fmri)?, |row| row.get(0))
                .optional()?;
            if let Some(id) = id {
                let payloads = package_payload_ids(tx, id)?;
                tx.prepare_cached("DELETE FROM package WHERE id = ?")?
                    .execute([id])?;
                delete_orphaned_payloads(tx, &payloads)?;
            }
            Ok(())
        })
    }
}

/// Reads a row of `catalog_package`.
fn package(row: &Row) -> rusqlite::Result<Package> {
    let sha1 = parsed_option(row, "manifest_sha1")?;
    let digest = sha1.map(|sha1| Digest::new(HashAlgorithm::Sha1, sha1));
    Ok(Package {
        fmri: fmri(row)?,
        manifest_digest: digest.transpose().map_err(conversion_error)?,
    })
}

/// Reads a row of `package`.
fn manifest_row(row: &Row) -> rusqlite::Result<ManifestRow> {
    Ok(ManifestRow {
        id: row.get("id")?,
        fmri: fmri(row)?,
        size: row.get("manifest_size")?,
        sha1: parsed(row, "manifest_sha1")?,
    })
}

/// Repository, stem, version and publisher.
fn lookup_params<'a>(
    conn: &Connection,
    repo: &RepoName,
    fmri: &'a Fmri,
) -> Result<(i64, &'a str, String, Option<&'a str>)> {
    let version = fmri
        .version()
        .ok_or_else(|| Error::IncompleteFmri(fmri.to_string()))?;
    let repo_id = repo_id(conn, repo)?;
    Ok((repo_id, fmri.stem(), version.to_string(), fmri.publisher()))
}

/// The `CROSS JOIN` has SQLite start with the name. It would otherwise go through
/// all packages of the repository.
const REQUIREMENTS: &str = "SELECT payload.* FROM payload
    JOIN package_payload ON payload_id = payload.id
    CROSS JOIN package ON package.id = package_id
    WHERE payload.name = ?1 AND repo_id = ?2 AND publisher = ifnull(
        (SELECT c.publisher FROM catalog_package c WHERE c.repo_id = ?2 LIMIT 1),
        publisher)
    GROUP BY payload.id ORDER BY max(published) DESC";

const FIND_PAYLOAD: &str = "SELECT id FROM payload
    WHERE name = ? AND size IS ? AND compressed_size IS ?
        AND sha1 IS ? AND sha256 IS ? AND sha512t_256 IS ?
        AND content_sha1 IS ? AND content_sha256 IS ? AND content_sha512t_256 IS ?";

/// Stores file references. Invalid ones are left out: these files cannot be
/// fetched, but the manifest is still useful.
fn insert_payloads(
    tx: &Transaction,
    package_id: i64,
    payloads: impl Iterator<Item = Result<Payload, PayloadError>>,
) -> Result<()> {
    let mut select = tx.prepare_cached(FIND_PAYLOAD)?;
    let mut insert = tx.prepare_cached(
        "INSERT INTO payload (name, size, compressed_size, sha1, sha256, sha512t_256,
            content_sha1, content_sha256, content_sha512t_256)
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )?;
    let mut link = tx.prepare_cached("INSERT OR IGNORE INTO package_payload VALUES (?, ?)")?;

    for payload in payloads {
        let payload = match payload {
            Ok(payload) => payload,
            Err(error) => {
                tracing::warn!(
                    error = %ips_types::WithCauses(&error),
                    "ignoring invalid file reference in manifest"
                );
                continue;
            }
        };
        let digests = Digests::new(&payload.compressed).zip(Digests::new(&payload.uncompressed));
        let is_storable = |size: u64| i64::try_from(size).is_ok();
        let sizes_fit =
            payload.size.is_none_or(is_storable) && payload.compressed_size.is_none_or(is_storable);
        let Some((file, content)) = digests.filter(|_| sizes_fit) else {
            tracing::warn!(name = %payload.name, "ignoring contradictory file reference");
            continue;
        };
        let [sha1, sha256, sha512t_256] = file.as_strs();
        let [content_sha1, content_sha256, content_sha512t_256] = content.as_strs();
        let values = params![
            payload.name.as_str(),
            payload.size,
            payload.compressed_size,
            sha1,
            sha256,
            sha512t_256,
            content_sha1,
            content_sha256,
            content_sha512t_256,
        ];
        let id = match select.query_row(values, |row| row.get(0)).optional()? {
            Some(id) => id,
            None => insert.insert(values)?,
        };
        link.execute([package_id, id])?;
    }
    Ok(())
}

fn package_payload_ids(tx: &Transaction, package_id: i64) -> Result<Vec<i64>> {
    let mut query =
        tx.prepare_cached("SELECT payload_id FROM package_payload WHERE package_id = ?")?;
    let ids = query.query_map([package_id], |row| row.get(0))?;
    Ok(ids.collect::<Result<_, _>>()?)
}

fn delete_orphaned_payloads(tx: &Transaction, payload_ids: &[i64]) -> Result<()> {
    if payload_ids.is_empty() {
        return Ok(());
    }
    let mut delete = tx.prepare_cached(
        "DELETE FROM payload WHERE id = ?1
            AND NOT EXISTS (SELECT 1 FROM package_payload WHERE payload_id = ?1)",
    )?;
    for &id in payload_ids {
        delete.execute([id])?;
    }
    Ok(())
}

pub(super) fn delete_unused_payloads(tx: &Transaction) -> Result<()> {
    tx.execute(
        "DELETE FROM payload WHERE id NOT IN (SELECT payload_id FROM package_payload)",
        [],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Otherwise, many files with the same name would take quadratic time.
    #[test]
    fn payloads_are_found_by_all_columns() {
        let db = Database::open(":memory:".as_ref()).unwrap();
        let sql = format!("EXPLAIN QUERY PLAN {FIND_PAYLOAD}");
        let plan: String = db
            .lock()
            .query_row(&sql, [None::<i64>; 9], |row| row.get("detail"))
            .unwrap();
        assert!(plan.contains("content_sha512t_256=?"), "{plan}");
    }

    /// Every request for a file needs these.
    #[test]
    fn requirements_are_found_by_name() {
        let db = Database::open(":memory:".as_ref()).unwrap();
        let sql = format!("EXPLAIN QUERY PLAN {REQUIREMENTS}");
        let plan: String = db
            .lock()
            .query_row(&sql, [None::<i64>; 2], |row| row.get("detail"))
            .unwrap();
        assert!(
            plan.contains("payload") && plan.contains("(name=?"),
            "{plan}"
        );
    }
}
