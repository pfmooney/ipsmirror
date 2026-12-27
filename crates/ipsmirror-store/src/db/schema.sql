-- This Source Code Form is subject to the terms of the Mozilla Public
-- License, v. 2.0. If a copy of the MPL was not distributed with this
-- file, You can obtain one at https://mozilla.org/MPL/2.0/.

-- Times are in seconds since 1970.
-- AUTOINCREMENT is used where IDs tell whether a row was replaced, so that they
-- are not reused.

CREATE TABLE repo (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL UNIQUE,
    revision INTEGER NOT NULL DEFAULT 0,    -- changes with the sources
    url TEXT NOT NULL,              -- of the main source
    catalog INTEGER,                -- number of the current catalog
    last_check INTEGER,
    last_success INTEGER,
    last_error TEXT
) STRICT;

CREATE TABLE mirror (
    repo_id INTEGER NOT NULL REFERENCES repo ON DELETE CASCADE,
    url TEXT NOT NULL,
    PRIMARY KEY (repo_id, url)
) STRICT, WITHOUT ROWID;

CREATE TABLE catalog_file (
    repo_id INTEGER NOT NULL REFERENCES repo ON DELETE CASCADE,
    name TEXT NOT NULL,
    size INTEGER NOT NULL,
    PRIMARY KEY (repo_id, name)
) STRICT, WITHOUT ROWID;

-- The packages listed in the catalog.
CREATE TABLE catalog_package (
    repo_id INTEGER NOT NULL REFERENCES repo ON DELETE CASCADE,
    stem TEXT NOT NULL,
    version TEXT NOT NULL,
    publisher TEXT NOT NULL,
    manifest_sha1 TEXT,
    PRIMARY KEY (repo_id, stem, version, publisher)
) STRICT, WITHOUT ROWID;

-- The packages whose manifest is stored.
CREATE TABLE package (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    repo_id INTEGER NOT NULL REFERENCES repo ON DELETE CASCADE,
    stem TEXT NOT NULL,
    version TEXT NOT NULL,
    publisher TEXT NOT NULL,
    published INTEGER,
    manifest_size INTEGER NOT NULL,
    manifest_sha1 TEXT NOT NULL,
    UNIQUE (repo_id, stem, version, publisher)
) STRICT;

-- What manifests say about files. Packages share equal rows.
CREATE TABLE payload (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    size INTEGER,
    compressed_size INTEGER,
    sha1 TEXT,                      -- hashes of the compressed file
    sha256 TEXT,
    sha512t_256 TEXT,
    content_sha1 TEXT,              -- hashes of the uncompressed content
    content_sha256 TEXT,
    content_sha512t_256 TEXT
) STRICT;
-- Has all columns, as many rows can share a name and differ in only one other.
CREATE INDEX payload_key ON payload (name, size, compressed_size, sha1, sha256, sha512t_256,
    content_sha1, content_sha256, content_sha512t_256);

CREATE TABLE package_payload (
    package_id INTEGER NOT NULL REFERENCES package ON DELETE CASCADE,
    payload_id INTEGER NOT NULL REFERENCES payload,
    PRIMARY KEY (package_id, payload_id)
) STRICT, WITHOUT ROWID;
CREATE INDEX package_payload_payload ON package_payload (payload_id);

-- The stored files.
CREATE TABLE file (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    variant TEXT NOT NULL,          -- empty, or equal to sha256
    size INTEGER NOT NULL,
    sha1 TEXT NOT NULL,             -- hashes of the file as it is
    sha256 TEXT NOT NULL,
    sha512t_256 TEXT NOT NULL,
    content_size INTEGER,           -- only set if this had to be verified
    content_sha1 TEXT,
    content_sha256 TEXT,
    content_sha512t_256 TEXT,
    downloaded INTEGER NOT NULL,
    accessed INTEGER,
    UNIQUE (name, variant)
) STRICT;

-- Which files are used by which packages. One matching hash is enough here:
-- unlike when verifying content, a file counts as used if in doubt.
CREATE VIEW file_use AS
SELECT f.id AS file_id, pp.package_id
FROM file f JOIN payload p USING (name) JOIN package_payload pp ON pp.payload_id = p.id
WHERE CASE
    WHEN p.sha1 IS NOT NULL THEN p.sha1 = f.sha1
    WHEN p.sha256 IS NOT NULL THEN p.sha256 = f.sha256
    WHEN p.sha512t_256 IS NOT NULL THEN p.sha512t_256 = f.sha512t_256
    WHEN p.content_sha1 IS NOT NULL THEN
        p.content_sha1 = f.content_sha1 OR f.content_sha1 IS NULL
    WHEN p.content_sha256 IS NOT NULL THEN
        p.content_sha256 = f.content_sha256 OR f.content_sha256 IS NULL
    ELSE
        p.content_sha512t_256 = f.content_sha512t_256 OR f.content_sha512t_256 IS NULL
END;
