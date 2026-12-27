// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

pub mod crash;
mod files;
mod metadata;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{Read, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use flate2::Compression;
use flate2::write::GzEncoder;
use ips_catalog::Package;
use ips_manifest::Payload;
use ips_types::{Digest, Fmri, HashAlgorithm, Hasher};
use rusqlite::Connection;
use tempfile::TempDir;

use crate::*;

fn digest(algorithm: HashAlgorithm, data: &[u8]) -> Digest {
    let mut hasher = Hasher::new(algorithm);
    hasher.update(data);
    hasher.finish()
}

fn sha1(data: &[u8]) -> Digest {
    digest(HashAlgorithm::Sha1, data)
}

fn gzip(data: &[u8], level: u32) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::new(level));
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

/// A payload with everything known.
fn payload(content: &[u8], transferred: &[u8]) -> Payload {
    let digests = |data| vec![sha1(data), digest(HashAlgorithm::Sha512t256, data)];
    Payload {
        name: sha1(content).value().clone(),
        compressed: digests(transferred),
        uncompressed: digests(content),
        size: Some(content.len() as u64),
        compressed_size: Some(transferred.len() as u64),
    }
}

/// A payload with nothing known about the compressed file.
fn plain_payload(content: &[u8]) -> Payload {
    Payload {
        compressed: Vec::new(),
        compressed_size: None,
        ..payload(content, b"")
    }
}

fn put_file(store: &Store, repo: &RepoName, payload: &Payload, data: &[u8]) -> Result<()> {
    let wanted = store.wanted_file(repo, &payload.name)?.unwrap();
    store.commit_file(&wanted, written(store, data))
}

fn find_file(store: &Store, repo: &RepoName, payload: &Payload) -> Option<Vec<u8>> {
    let wanted = store.wanted_file(repo, &payload.name).unwrap().unwrap();
    store.find_file(&wanted).unwrap().map(read)
}

fn read(mut file: File) -> Vec<u8> {
    let mut data = Vec::new();
    file.read_to_end(&mut data).unwrap();
    data
}

fn list_files(store: &Store) -> Vec<FileInfo> {
    store.db().list_files(&FileFilter::default()).unwrap()
}

fn repo(name: &str) -> RepoName {
    name.parse().unwrap()
}

const MODIFIED: Duration = Duration::from_secs(1_800_000_000);

/// A completely received file.
fn written(store: &Store, content: &[u8]) -> FileWriter {
    let budget = Budget::new(content.len() as u64);
    let mut writer = store.new_file(&budget).unwrap();
    writer.write_all(content).unwrap();
    writer.last_modified = Some(UNIX_EPOCH + MODIFIED);
    writer
}

fn manifest(fmri: &str, payloads: &[Payload]) -> Vec<u8> {
    let mut text = format!("set name=pkg.fmri value={fmri}\nset name=pkg.summary value=\"A b\"\n");
    for payload in payloads {
        write!(text, "file {}", payload.name).unwrap();
        for digest in &payload.compressed {
            match digest.algorithm() {
                HashAlgorithm::Sha1 => write!(text, " chash={}", digest.value()).unwrap(),
                _ => write!(text, " pkg.content-hash=gzip:{digest}").unwrap(),
            }
        }
        for digest in &payload.uncompressed {
            if digest.algorithm() != HashAlgorithm::Sha1 {
                write!(text, " pkg.content-hash=file:{digest}").unwrap();
            }
        }
        if let Some(size) = payload.compressed_size {
            write!(text, " pkg.csize={size}").unwrap();
        }
        if let Some(size) = payload.size {
            write!(text, " pkg.size={size}").unwrap();
        }
        text.push_str(" path=usr/x\n");
    }
    text.into_bytes()
}

fn package(fmri: &str, manifest: &[u8]) -> Package {
    Package {
        fmri: fmri.parse().unwrap(),
        manifest_digest: Some(sha1(manifest)),
    }
}

fn put_package(store: &Store, repo: &RepoName, fmri: &str, payloads: &[Payload]) {
    let manifest = manifest(fmri, payloads);
    store
        .put_manifest(
            &current(store, repo),
            &package(fmri, &manifest),
            written(store, &manifest),
        )
        .unwrap();
}

fn current(store: &Store, repo: &RepoName) -> Repo {
    store.db().repo(repo).unwrap()
}

fn sources(main: &str, mirrors: &[&str]) -> Sources {
    Sources {
        main: main.to_owned(),
        mirrors: mirrors.iter().map(ToString::to_string).collect(),
    }
}

fn add_empty_repo(store: &Store, name: &str) -> RepoName {
    let repo = repo(name);
    let sources = sources("http://main", &["http://mirror"]);
    drop(store.add_repo(&repo, &sources).unwrap());
    repo
}

/// Adds a repository with one package, which uses the files.
fn add_repo(store: &Store, name: &str, payloads: &[Payload]) -> RepoName {
    let repo = add_empty_repo(store, name);
    put_package(store, &repo, "pkg://pub/x@1,5.11", payloads);
    repo
}

/// Adds a signature to a JSON object, and also returns it.
fn sign(object: &str) -> (Vec<u8>, String) {
    let signature = sha1(format!("{object}\n").as_bytes()).value().to_string();
    let open_object = object.strip_suffix('}').unwrap();
    let signed = format!("{open_object},\"_SIGNATURE\":{{\"sha-1\":\"{signature}\"}}}}\n");
    (signed.into_bytes(), signature)
}

struct Catalog {
    attrs: Vec<u8>,
    base: Vec<u8>,
}

impl Catalog {
    fn new(packages: &[Package]) -> Self {
        let mut by_stem = BTreeMap::<_, Vec<_>>::new();
        for package in packages {
            by_stem
                .entry(package.fmri.stem())
                .or_default()
                .push(format!(
                    r#"{{"version":"{}","signature-sha-1":"{}"}}"#,
                    package.fmri.version().unwrap(),
                    package.manifest_digest.as_ref().unwrap().value(),
                ));
        }
        let stems: Vec<_> = by_stem
            .iter()
            .map(|(stem, versions)| format!(r#""{stem}":[{}]"#, versions.join(",")))
            .collect();
        let (base, signature) = sign(&format!(r#"{{"pub":{{{}}}}}"#, stems.join(",")));
        let (attrs, _) = sign(&format!(
            r#"{{"created":null,"last-modified":null,"package-count":1,"package-version-count":1,"parts":{{"catalog.base.C":{{"signature-sha-1":"{signature}"}}}},"updates":{{}},"version":1}}"#
        ));
        Self { attrs, base }
    }

    fn put(&self, store: &Store, repo: &RepoName) -> Result<()> {
        self.put_as(store, &store.db().repo(repo)?)
    }

    fn put_as(&self, store: &Store, repo: &Repo) -> Result<()> {
        // Nothing is left to do if it is the current one.
        if let Some(mut new) = store.new_catalog(repo.name(), written(store, &self.attrs), false)? {
            new.add(
                &"catalog.base.C".parse().unwrap(),
                written(store, &self.base),
            )?;
            store.put_catalog(repo, new)?;
        }
        Ok(())
    }
}

/// The current `catalog.attrs`.
fn attrs(store: &Store, repo: &RepoName) -> Option<Vec<u8>> {
    store
        .find_catalog_file(repo, "catalog.attrs")
        .unwrap()
        .map(read)
}

/// A path in the state directory.
fn path(store: &Store, relative: &str) -> PathBuf {
    store.disk().database_path().with_file_name(relative)
}

fn entries(dir: &Path) -> usize {
    fs::read_dir(dir).unwrap().count()
}

/// Repository, FMRI and hash of all manifests in the database.
fn manifest_rows(store: &Store) -> Vec<(RepoName, Fmri, String)> {
    let conn = store.db().lock();
    let mut query = conn
        .prepare(
            "SELECT name, format('pkg://%s/%s@%s', publisher, stem, version), manifest_sha1
            FROM package JOIN repo ON repo.id = repo_id",
        )
        .unwrap();
    let rows = query.query_map([], |row| {
        let text = |i| row.get::<_, String>(i);
        Ok((
            text(0)?.parse().unwrap(),
            text(1)?.parse().unwrap(),
            text(2)?,
        ))
    });
    rows.unwrap().map(Result::unwrap).collect()
}

/// Checks what has to be true whenever nothing is going on.
fn check_invariants(store: &Store) {
    assert_eq!(entries(&path(store, "tmp")), 0);

    let on_disk: Vec<_> = store.disk().files().map(Result::unwrap).collect();
    for info in list_files(store) {
        let found = on_disk
            .iter()
            .find(|file| file.key.as_ref() == Some(&info.key));
        let content = fs::read(&found.unwrap().path).unwrap();
        let rows = store.db().files_named(&info.key.name).unwrap();
        let row = rows.iter().find(|row| row.id == info.id).unwrap();
        assert_eq!(content.len() as u64, row.file.size);
        assert_eq!(Some(sha1(&content).value()), row.file.digests.sha1.as_ref());
    }

    let on_disk: Vec<_> = store
        .disk()
        .manifests()
        .unwrap()
        .map(Result::unwrap)
        .collect();
    for (repo, fmri, sha1_known) in manifest_rows(store) {
        let found = on_disk.iter().find(|manifest| {
            manifest.key.as_ref().is_some_and(|key| {
                key.repo == repo
                    && key.sha1.as_str() == sha1_known
                    && key.fmri.as_ref().is_none_or(|f| f == &fmri)
            })
        });
        let content = fs::read(&found.unwrap().path).unwrap();
        assert_eq!(sha1(&content).value().as_str(), sha1_known);
    }

    for status in store.db().status().unwrap().repos {
        if attrs(store, &status.repo).is_some() {
            let base = store.find_catalog_file(&status.repo, "catalog.base.C");
            assert!(base.unwrap().is_some());
            assert_eq!(catalogs_on_disk(store, &status.repo), 1);
        }
    }
}

fn catalogs_on_disk(store: &Store, repo: &RepoName) -> usize {
    entries(&path(store, "repos").join(repo.dir_name()).join("catalog"))
}

fn open() -> (TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), true).unwrap();
    (dir, store)
}

#[test]
fn only_one_user() {
    let (dir, store) = open();
    let writer = written(&store, b"a");
    assert!(matches!(
        Store::open(dir.path(), true),
        Err(Error::InUse(_))
    ));
    // The failed attempt must not have cleaned up what is being worked on.
    assert!(writer.reader().is_ok());
    drop((writer, store));
    Store::open(dir.path(), true).unwrap();
}

#[test]
fn unknown_versions() {
    let (dir, store) = open();
    drop(store);
    let layout = dir.path().join("layout");
    let known = fs::read(&layout).unwrap();
    for bad in ["1\n", "3\n"] {
        fs::write(&layout, bad).unwrap();
        let error = Store::open(dir.path(), true).unwrap_err();
        assert!(matches!(error, Error::UnknownLayout(version) if version == bad.trim_end()));
    }

    fs::write(&layout, known).unwrap();
    for version in [1, 2, 4] {
        let db_path = dir.path().join("state.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.pragma_update(None, "journal_mode", "DELETE").unwrap();
        conn.pragma_update(None, "user_version", version).unwrap();
        drop(conn);
        let error = Store::open(dir.path(), true).unwrap_err();
        assert!(matches!(error, Error::UnknownSchema(found) if found == version));
        // Unknown-schema database must not have been mutated to WAL mode.
        assert!(!dir.path().join("state.db-wal").exists());
        let conn = Connection::open(&db_path).unwrap();
        let mode: String = conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "delete");
    }
}

#[test]
fn foreign_directory() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("precious"), "").unwrap();
    let error = Store::open(dir.path(), true).unwrap_err();
    assert!(matches!(error, Error::NotAStateDirectory(_)));
    assert_eq!(entries(dir.path()), 1);
}
