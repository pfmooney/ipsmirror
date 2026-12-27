// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use ips_types::ContentHash;
use rusqlite::{Connection, OptionalExtension, Row, params};

use super::{Database, FileId, now, parsed, parsed_option};
use crate::verify::{Digests, Measured};
use crate::{FileKey, Result};

pub(super) const FILE_DIGEST_COLUMNS: [&str; 3] = ["sha1", "sha256", "sha512t_256"];
pub(super) const CONTENT_DIGEST_COLUMNS: [&str; 3] =
    ["content_sha1", "content_sha256", "content_sha512t_256"];

pub(crate) struct FileRow {
    pub id: FileId,
    pub key: FileKey,
    pub file: Measured,
    /// Only known if it had to be verified.
    pub content: Option<Measured>,
}

impl Database {
    /// All variants stored under a name.
    pub(crate) fn files_named(&self, name: &ContentHash) -> Result<Vec<FileRow>> {
        let conn = self.lock();
        let mut query = conn.prepare_cached("SELECT * FROM file WHERE name = ?")?;
        let rows = query.query_map([name.as_str()], |row| {
            let content = match row.get("content_size")? {
                Some(size) => Some(Measured {
                    size,
                    digests: digests(row, CONTENT_DIGEST_COLUMNS)?,
                }),
                None => None,
            };
            Ok(FileRow {
                id: FileId(row.get("id")?),
                key: file_key(row)?,
                file: Measured {
                    size: row.get("size")?,
                    digests: digests(row, FILE_DIGEST_COLUMNS)?,
                },
                content,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub(crate) fn insert_file(
        &self,
        key: &FileKey,
        file: &Measured,
        content: Option<&Measured>,
    ) -> Result<()> {
        let [sha1, sha256, sha512t_256] = file.digests.as_strs();
        self.transaction(|tx| {
            tx.prepare_cached(
                "INSERT INTO file (name, variant, size, sha1, sha256, sha512t_256, downloaded)
                VALUES (?, ?, ?, ?, ?, ?, ?)",
            )?
            .execute(params![
                key.name.as_str(),
                key.variant.as_ref().map_or("", ContentHash::as_str),
                file.size,
                sha1,
                sha256,
                sha512t_256,
                now(),
            ])?;
            match content {
                Some(content) => set_content(tx, FileId(tx.last_insert_rowid()), content),
                None => Ok(()),
            }
        })
    }

    pub(crate) fn set_content(&self, id: FileId, content: &Measured) -> Result<()> {
        set_content(&self.lock(), id, content)
    }

    /// Records an access, and returns whether the file still has its row.
    pub(crate) fn file_accessed(&self, id: FileId) -> bool {
        let conn = self.lock();
        let update = "UPDATE file SET accessed = ? WHERE id = ?";
        match conn.execute(update, [now(), id.0]) {
            Ok(count) => count > 0,
            // A full disk must not prevent reading, so verify existence with a
            // read-only query if updating `accessed` fails.
            Err(error) => {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "cannot save access time"
                );
                conn.prepare_cached("SELECT 1 FROM file WHERE id = ?")
                    .and_then(|mut q| q.query_row([id.0], |_| Ok(())).optional())
                    .map_or(true, |row| row.is_some())
            }
        }
    }
}

fn set_content(conn: &Connection, id: FileId, content: &Measured) -> Result<()> {
    let [sha1, sha256, sha512t_256] = content.digests.as_strs();
    conn.prepare_cached(
        "UPDATE file SET content_size = ?, content_sha1 = ?, content_sha256 = ?,
            content_sha512t_256 = ? WHERE id = ?",
    )?
    .execute(params![content.size, sha1, sha256, sha512t_256, id.0])?;
    Ok(())
}

pub(super) fn file_key(row: &Row) -> rusqlite::Result<FileKey> {
    Ok(FileKey {
        name: parsed(row, "name")?,
        variant: match row.get_ref("variant")?.as_str()? {
            "" => None,
            _ => Some(parsed(row, "variant")?),
        },
    })
}

/// Reads the three digest columns named in `columns`.
pub(super) fn digests(row: &Row, columns: [&str; 3]) -> rusqlite::Result<Digests> {
    Ok(Digests {
        sha1: parsed_option(row, columns[0])?,
        sha256: parsed_option(row, columns[1])?,
        sha512t_256: parsed_option(row, columns[2])?,
    })
}
