// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Everything about files on disk: layout, durable changes, and verification
//! of contents while they are written. Knows nothing about the database.

mod catalog;
mod writer;

use std::fs::{self, File};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};

use ips_types::{ContentHash, Fmri};

use crate::error::AtPath;
use crate::verify::Requirement;
use crate::{Document, Error, FileKey, RepoName, Result};

pub use writer::FileWriter;

const LAYOUT_VERSION: &str = "1\n";

/// The files of a state directory.
///
/// Everything is complete and synced before it is moved to its place, and
/// moves are synced too.
#[derive(Debug)]
pub struct Disk {
    root: PathBuf,
}

/// A file found on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskFile<K> {
    pub path: PathBuf,
    pub size: u64,
    /// What is stored under this path, unless it is not a valid one.
    pub key: Option<K>,
}

impl Disk {
    /// Checks that a directory is suitable, or creates it. This does not
    /// change an existing one, as it may be in use by another process.
    pub(crate) fn open(root: PathBuf) -> Result<Self> {
        fs::create_dir_all(&root).at(&root)?;
        let path = root.join("layout");
        match if_exists(fs::read_to_string(&path)).at(&path)? {
            Some(version) if version == LAYOUT_VERSION => {}
            Some(version) => return Err(Error::UnknownLayout(version.trim_end().to_owned())),
            None => {
                // These can exist if a crash interrupted the first start.
                let is_ours = |path: &PathBuf| {
                    let name = path.file_name().unwrap_or_default().to_string_lossy();
                    name == "layout.new" || name.starts_with("state.db")
                };
                if !list(&root)?.iter().all(is_ours) {
                    return Err(Error::NotAStateDirectory(root));
                }
            }
        }
        Ok(Self { root })
    }

    /// Creates what is missing and removes leftover temporary files. No other
    /// process may be using the directory.
    pub(crate) fn set_up(&self) -> Result<()> {
        let path = self.root.join("layout");
        if !path.try_exists().at(&path)? {
            let new = self.root.join("layout.new");
            let mut file = File::create(&new).at(&new)?;
            file.write_all(LAYOUT_VERSION.as_bytes()).at(&new)?;
            file.sync_all().at(&new)?;
            fs::rename(&new, &path).at(&path)?;
        }
        remove(&self.tmp())?;
        for dir in [self.tmp(), self.files_dir(), self.repos_dir()] {
            fs::create_dir_all(&dir).at(&dir)?;
        }
        sync_dir(&self.root)
    }

    pub(crate) fn database_path(&self) -> PathBuf {
        self.root.join("state.db")
    }

    fn tmp(&self) -> PathBuf {
        self.root.join("tmp")
    }

    fn files_dir(&self) -> PathBuf {
        self.root.join("files")
    }

    fn repos_dir(&self) -> PathBuf {
        self.root.join("repos")
    }

    fn manifests_dir(&self, repo: &RepoName) -> PathBuf {
        self.repos_dir().join(repo.dir_name()).join("manifests")
    }
}

/// Package contents
impl Disk {
    pub(crate) fn new_file(
        &self,
        name: ContentHash,
        requirements: Vec<Requirement>,
    ) -> Result<FileWriter> {
        let (temp, file) = Temp::file(&self.tmp())?;
        Ok(FileWriter::new(name, requirements, temp, file))
    }

    pub(crate) fn place_file(&self, temp: Temp, key: &FileKey) -> Result<()> {
        temp.move_to(&self.files_dir(), &file_path(key))
    }

    /// Returns `None` if the file is missing or has another size.
    pub(crate) fn open_file(&self, key: &FileKey, size: u64) -> Result<Option<File>> {
        open_exact(&self.files_dir().join(file_path(key)), size)
    }

    /// To be used once nothing refers to the file, so that failing to remove
    /// it does no harm. Returns whether the file is gone.
    pub(crate) fn remove_file(&self, key: &FileKey) -> bool {
        remove_or_warn(&self.files_dir().join(file_path(key)))
    }

    /// Lists everything in the place for package contents, ordered by key.
    pub fn files(&self) -> impl Iterator<Item = Result<DiskFile<FileKey>>> {
        let dir = self.files_dir();
        walk(dir.clone()).map(move |entry| {
            let (path, size) = entry?;
            let key = path.strip_prefix(&dir).ok().and_then(parse_file_path);
            Ok(DiskFile { path, size, key })
        })
    }
}

/// Manifests, which are identified by an FMRI with publisher and version
impl Disk {
    pub(crate) fn write_manifest(&self, document: &Document) -> Result<Temp> {
        let (temp, file) = Temp::file(&self.tmp())?;
        write_document(file, document).at(temp.path())?;
        Ok(temp)
    }

    pub(crate) fn place_manifest(&self, temp: Temp, repo: &RepoName, fmri: &Fmri) -> Result<()> {
        let relative = Path::new(&repo.dir_name())
            .join("manifests")
            .join(manifest_path(fmri));
        temp.move_to(&self.repos_dir(), &relative)
    }

    /// Returns `None` if the file is missing or has another size.
    pub(crate) fn open_manifest(
        &self,
        repo: &RepoName,
        fmri: &Fmri,
        size: u64,
    ) -> Result<Option<File>> {
        open_exact(&self.manifests_dir(repo).join(manifest_path(fmri)), size)
    }

    /// See [`remove_file`](Self::remove_file).
    pub(crate) fn remove_manifest(&self, repo: &RepoName, fmri: &Fmri) {
        remove_or_warn(&self.manifests_dir(repo).join(manifest_path(fmri)));
    }

    /// Removes the manifests and catalogs of a repository.
    pub(crate) fn remove_repo(&self, repo: &RepoName) {
        remove_or_warn(&self.repos_dir().join(repo.dir_name()));
    }

    /// Lists everything in the places for manifests, in no useful order.
    pub fn manifests(&self) -> Result<impl Iterator<Item = Result<DiskFile<(RepoName, Fmri)>>>> {
        let repos = list(&self.repos_dir())?;
        Ok(repos.into_iter().flat_map(|repo_dir| {
            let name = repo_dir.file_name().and_then(|name| name.to_str());
            let repo = name.and_then(RepoName::from_dir_name);
            let dir = repo_dir.join("manifests");
            walk(dir.clone()).map(move |entry| {
                let (path, size) = entry?;
                let fmri = path.strip_prefix(&dir).ok().and_then(parse_manifest_path);
                let key = repo.clone().zip(fmri);
                Ok(DiskFile { path, size, key })
            })
        }))
    }
}

fn file_path(key: &FileKey) -> PathBuf {
    let name = key.name.as_str();
    let file_name = match &key.variant {
        Some(variant) => format!("{name}.{variant}"),
        None => name.to_owned(),
    };
    [&name[..2], &name[2..4], &file_name].iter().collect()
}

fn parse_file_path(path: &Path) -> Option<FileKey> {
    let file_name = path.file_name()?.to_str()?;
    let (name, variant) = match file_name.split_once('.') {
        Some((name, variant)) => (name, Some(variant.parse().ok()?)),
        None => (file_name, None),
    };
    let name = name.parse().ok()?;
    let key = FileKey { name, variant };
    (file_path(&key) == path).then_some(key)
}

/// The file name is `publisher@stem@version`, percent-encoded. If that is too
/// long, it is split into directories, whose names end in the otherwise unused
/// character `+`.
fn manifest_path(fmri: &Fmri) -> PathBuf {
    let publisher = fmri.publisher().unwrap_or_default();
    let mut rest = &*format!("{publisher}@{}", fmri.to_url_segment());
    let mut path = PathBuf::new();
    while rest.len() > 200 {
        let (head, tail) = rest.split_at(200);
        path.push(format!("{head}+"));
        rest = tail;
    }
    path.join(rest)
}

fn parse_manifest_path(path: &Path) -> Option<Fmri> {
    let name = path.to_str()?.replace("+/", "");
    let (publisher, segment) = name.split_once('@')?;
    let fmri = Fmri::from_url_segment(segment).ok()?;
    let version = fmri.version()?.clone();
    let fmri = Fmri::new(Some(publisher), fmri.stem(), Some(version)).ok()?;
    (manifest_path(&fmri) == path).then_some(fmri)
}

/// Writes and syncs a file, which gets the original modification time.
fn write_document(mut file: File, document: &Document) -> io::Result<()> {
    file.write_all(document.content)?;
    if let Some(time) = document.last_modified {
        file.set_modified(time)?;
    }
    file.sync_all()
}

/// A temporary file or directory, deleted on drop unless it was moved.
#[derive(Debug)]
pub(crate) struct Temp {
    path: PathBuf,
    moved: bool,
}

impl Temp {
    fn file(tmp: &Path) -> Result<(Self, File)> {
        let path = Self::new_path(tmp);
        let file = File::create_new(&path).at(&path)?;
        Ok((Self { path, moved: false }, file))
    }

    fn dir(tmp: &Path) -> Result<Self> {
        let path = Self::new_path(tmp);
        fs::create_dir(&path).at(&path)?;
        Ok(Self { path, moved: false })
    }

    fn new_path(tmp: &Path) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let count = COUNTER.fetch_add(1, Ordering::Relaxed);
        tmp.join(format!("{}-{count}", process::id()))
    }

    fn path(&self) -> &Path {
        &self.path
    }

    /// Durably moves this to `base/relative`, creating missing directories.
    /// The content must have been synced.
    fn move_to(mut self, base: &Path, relative: &Path) -> Result<()> {
        let mut dir = base.to_owned();
        for component in relative.parent().into_iter().flatten() {
            let parent = dir.clone();
            dir.push(component);
            match fs::create_dir(&dir) {
                Ok(()) => sync_dir(&parent)?,
                // If another thread did this just now, it may not be synced yet.
                // At worst, a power failure then makes a file read as absent.
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error).at(&dir),
            }
        }
        let target = base.join(relative);
        fs::rename(&self.path, &target).at(&target)?;
        self.moved = true;
        crash_point("renamed");
        sync_dir(&dir)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        if !self.moved {
            remove_or_warn(&self.path);
        }
    }
}

fn sync_dir(path: &Path) -> Result<()> {
    File::open(path).and_then(|dir| dir.sync_all()).at(path)
}

/// Opens a file, unless it is missing or does not have the given size.
fn open_exact(path: &Path, size: u64) -> Result<Option<File>> {
    let open = || {
        let file = File::open(path)?;
        let metadata = file.metadata()?;
        Ok((metadata.is_file() && metadata.len() == size).then_some(file))
    };
    if_exists(open()).map(Option::flatten).at(path)
}

/// Removes a file or directory tree, if it exists.
fn remove(path: &Path) -> Result<()> {
    let remove = || {
        if fs::symlink_metadata(path)?.is_dir() {
            fs::remove_dir_all(path)
        } else {
            fs::remove_file(path)
        }
    };
    if_exists(remove()).map(|_| ()).at(path)
}

/// For files that nothing refers to, so that leaving them is not an error.
/// Returns whether the file is gone.
fn remove_or_warn(path: &Path) -> bool {
    let removed = remove(path).inspect_err(|error| {
        tracing::warn!(
            error = error as &dyn std::error::Error,
            "cannot remove unused file"
        );
    });
    removed.is_ok()
}

fn if_exists<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(None)
        }
        result => result.map(Some),
    }
}

/// The entries of a directory in byte order. A missing directory is empty.
fn list(dir: &Path) -> Result<Vec<PathBuf>> {
    let read =
        || -> io::Result<Vec<_>> { fs::read_dir(dir)?.map(|entry| Ok(entry?.path())).collect() };
    let mut paths = if_exists(read()).at(dir)?.unwrap_or_default();
    paths.sort();
    Ok(paths)
}

/// All files below a directory with their sizes, in byte order within each
/// directory. Files that disappear meanwhile are left out.
fn walk(dir: PathBuf) -> impl Iterator<Item = Result<(PathBuf, u64)>> {
    let mut pending = vec![dir];
    std::iter::from_fn(move || {
        while let Some(path) = pending.pop() {
            match if_exists(fs::symlink_metadata(&path)).at(&path) {
                Ok(Some(metadata)) if metadata.is_dir() => match list(&path) {
                    Ok(entries) => pending.extend(entries.into_iter().rev()),
                    Err(error) => return Some(Err(error)),
                },
                Ok(Some(metadata)) => return Some(Ok((path, metadata.len()))),
                Ok(None) => {}
                Err(error) => return Some(Err(error)),
            }
        }
        None
    })
}

#[cfg(not(test))]
pub(crate) fn crash_point(_name: &str) {}

/// Lets tests kill the process here, or do something else meanwhile.
#[cfg(test)]
pub(crate) fn crash_point(name: &str) {
    crate::tests::crash::reached(name);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_paths() {
        let name = "ab".repeat(20);
        let variant = "c".repeat(64);
        for path in [format!("ab/ab/{name}"), format!("ab/ab/{name}.{variant}")] {
            let key = parse_file_path(Path::new(&path)).unwrap();
            assert_eq!(file_path(&key), Path::new(&path));
        }
        for path in [
            name.clone(),
            format!("ab/cd/{name}"),
            format!("ab/ab/{name}."),
            format!("ab/ab/{name}.x"),
            "ab/ab/x".to_owned(),
        ] {
            assert_eq!(parse_file_path(Path::new(&path)), None, "{path}");
        }
    }

    #[test]
    fn manifest_paths() {
        let long = "a+/".repeat(300);
        let mut paths = Vec::new();
        for fmri in [
            "pkg://pub/a/b@1,5.11:20260101T000000Z".to_owned(),
            format!("pkg://pub/{long}x@1,5.11"),
            format!("pkg://pub/{long}y@1,5.11"),
            format!(
                "pkg://{}/a@1.{},5.11",
                "p".repeat(300),
                ["1"; 300].join(".")
            ),
        ] {
            let fmri: Fmri = fmri.parse().unwrap();
            let path = manifest_path(&fmri);
            assert!(path.iter().all(|component| component.len() <= 255));
            assert_eq!(parse_manifest_path(&path), Some(fmri));
            paths.push(path);
        }
        assert!(!paths[1].starts_with(&paths[2]) && paths[1] != paths[2]);
        for path in ["x", "pub@a", "pub@a@1", "pub@a/b@1%2C5.11"] {
            assert_eq!(parse_manifest_path(Path::new(path)), None, "{path}");
        }
    }
}
