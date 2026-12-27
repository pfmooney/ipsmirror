// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::path::PathBuf;

use ips_catalog::{CatalogFile, Package};
use ips_types::{ContentHash, Fmri};

use crate::claims::{Claims, Subject};
use crate::db::ManifestRow;
use crate::disk::{Temp, crash_point};
use crate::error::AtPath;
use crate::verify::{
    ATTRS, Measured, Requirement, check_attrs, check_catalog_file, check_file, check_manifest,
};
use crate::{
    Budget, Database, Disk, Error, FileFilter, FileId, FileInfo, FileKey, FileWriter, Rejection,
    Repo, RepoName, Repos, Result, Sources, StagedFile,
};

/// Result of looking up a package content file for a repository.
#[derive(Debug)]
pub enum FileLookup {
    /// Stored on disk and ready to serve.
    Found(File),
    /// Referenced by a stored manifest with usable hashes, but not yet stored.
    Missing,
    /// Not referenced by any stored manifest of the repository with usable hashes.
    Unknown,
}

/// The state of the server: files on disk, and the database about them.
///
/// A file is in place before it gets a database row, and loses the row before
/// it is removed. A crash can thus leave unknown files, but no row without its
/// file. If a file is still found missing or damaged, its row is removed.
///
/// # Threads
///
/// This can be shared by threads. All calls block, on disk I/O or on other
/// calls that change the same file or repository, so async code should use a
/// thread for them. Nothing returned holds a lock.
#[derive(Debug)]
pub struct Store {
    disk: Disk,
    db: Database,
    check_sha2: bool,
    /// Whose files are being moved into place or removed, together with their
    /// rows. Data is written before that. Lookups only make a claim if a file is
    /// not as expected.
    claims: Claims,
}

impl Store {
    /// Opens a state directory, creating it if necessary. This fails while it
    /// is open elsewhere, as the database is then locked.
    ///
    /// With `check_sha2`, files must match all their known hashes. Without it,
    /// SHA-2 hashes are ignored wherever there is also a SHA-1 hash.
    pub fn open(root: impl Into<PathBuf>, check_sha2: bool) -> Result<Self> {
        let disk = Disk::open(root.into())?;
        let db = Database::open(&disk.database_path())?;
        disk.set_up()?;
        for (repo, number) in db.catalogs()? {
            disk.remove_other_catalogs(&repo, number);
        }
        Ok(Self {
            disk,
            db,
            check_sha2,
            claims: Claims::default(),
        })
    }

    /// For everything that only concerns the database.
    pub fn db(&self) -> &Database {
        &self.db
    }

    /// For listing files independently of the database.
    pub fn disk(&self) -> &Disk {
        &self.disk
    }

    /// Starts storing anything: a package file, a manifest or a catalog file.
    pub fn new_file(&self, budget: &Budget) -> Result<FileWriter> {
        self.disk.new_file(budget)
    }

    /// Adds a new repository. Fails with [`Error::RepoExists`] if there already
    /// is one of this name.
    pub fn add_repo(&self, repo: &RepoName, sources: &Sources) -> Result<Repos> {
        let _claim = self.claims.claim([Subject::Repo(repo.clone())]);
        self.db.add_repo(repo, sources)
    }

    /// Replaces the sources of a repository, keeping everything that is stored.
    pub fn set_sources(&self, repo: &RepoName, sources: &Sources) -> Result<Repos> {
        let _claim = self.claims.claim([Subject::Repo(repo.clone())]);
        self.db.set_sources(repo, sources)
    }

    /// Removes a repository with its catalog and manifests. Package contents
    /// are kept, but may then be [unused](crate::FileFilter::unused).
    pub fn remove_repo(&self, repo: &RepoName) -> Result<Repos> {
        let _claim = self.claims.claim([Subject::Repo(repo.clone())]);
        let repos = self.db.delete_repo(repo)?;
        crash_point("rows deleted");
        self.disk.remove_repo(repo);
        Ok(repos)
    }
}

/// Package contents
impl Store {
    /// Looks up what a file has to be like, according to the stored manifests of
    /// the repository. If they disagree, any of them will do.
    ///
    /// Without a manifest that has a usable hash for it, this fails with
    /// [`Error::Unverifiable`].
    pub fn wanted_file(&self, repo: &RepoName, name: &ContentHash) -> Result<WantedFile> {
        let requirements = self.requirements(repo, name)?;
        if requirements.is_empty() {
            return Err(Error::Unverifiable(name.clone()));
        }
        Ok(WantedFile {
            name: name.clone(),
            requirements,
        })
    }

    /// Verifies a completely written file, and makes it available.
    ///
    /// If other bytes are already stored under the name, which repositories
    /// can disagree about, both are kept.
    pub fn commit_file(&self, wanted: &WantedFile, writer: FileWriter) -> Result<()> {
        let WantedFile { name, requirements } = wanted;
        let (temp, file) = writer.finish()?;
        let content = check_file(requirements, &file, temp.path())?;
        crash_point("file synced");

        let _claim = self.claims.claim([Subject::File(name.clone())]);
        let mut others = self.db.files_named(name)?;
        if let Some(index) = others.iter().position(|other| other.file == file) {
            let same = others.swap_remove(index);
            if self.disk.open_file(&same.key, file.size)?.is_some() {
                return match &content {
                    Some(content) => self.db.set_content(same.id, content),
                    None => Ok(()),
                };
            }
            self.remove_damaged(same.id)?;
        }

        let is_taken = others.iter().any(|other| other.key.variant.is_none());
        let key = FileKey {
            name: name.clone(),
            variant: file.digests.sha256.clone().filter(|_| is_taken),
        };
        self.disk.place_file(temp, &key)?;
        crash_point("file in place");
        self.db
            .insert_file(&key, &file, content.as_ref())
            .inspect_err(|_| {
                self.disk.remove_file(&key);
            })
    }

    /// Looks up a file for a repository, distinguishing between a stored file,
    /// a known-but-unstored file, and an unknown/unverifiable hash.
    ///
    /// The returned file stays readable if it is removed from the store meanwhile.
    pub fn lookup_file(&self, repo: &RepoName, name: &ContentHash) -> Result<FileLookup> {
        let requirements = self.requirements(repo, name)?;
        if requirements.is_empty() {
            return Ok(FileLookup::Unknown);
        }
        let stored = self.db.files_named(name)?;
        let mut damaged = HashSet::new();
        for requirement in &requirements {
            for row in &stored {
                if damaged.contains(&row.id)
                    || !requirement.accepts(&row.file, row.content.as_ref())
                {
                    continue;
                }
                crash_point("file row found");
                if let Some(file) = self.disk.open_file(&row.key, row.file.size)? {
                    // If the row is gone, this may be another file already.
                    if self.db.file_accessed(row.id) {
                        return Ok(FileLookup::Found(file));
                    }
                } else {
                    damaged.insert(row.id);
                    let _claim = self.claims.claim([Subject::File(name.clone())]);
                    if self.remove_damaged(row.id)? {
                        tracing::warn!(%name, "stored file is gone or damaged");
                    }
                }
            }
        }
        Ok(FileLookup::Missing)
    }

    /// Opens a file that is as the stored manifests of the repository describe
    /// it. If they disagree, the latest package is preferred.
    ///
    /// The file stays readable if it is removed from the store meanwhile.
    pub fn find_file(&self, repo: &RepoName, name: &ContentHash) -> Result<Option<File>> {
        match self.lookup_file(repo, name)? {
            FileLookup::Found(file) => Ok(Some(file)),
            FileLookup::Missing | FileLookup::Unknown => Ok(None),
        }
    }

    /// Removes the files that meet the filter, and returns them. One that no
    /// longer does when its turn comes is kept.
    ///
    /// Fails with [`Error::NotDeleted`] if some are left on disk, after trying
    /// to remove all.
    pub fn remove_files(&self, filter: &FileFilter) -> Result<Vec<FileInfo>> {
        let (mut removed, mut left) = (Vec::new(), 0);
        // In batches, so that others do not have to wait for too long.
        for files in self.db.list_files(filter)?.chunks(128) {
            crash_point("files selected");
            let names = files.iter().map(|file| file.key.name.clone());
            let _claim = self.claims.claim(names.map(Subject::File));
            let ids: Vec<_> = files.iter().map(|file| file.id).collect();
            let deleted = self.db.delete_files(&ids, filter)?;
            left += self.unlink_files(&deleted);
            removed.extend(deleted);
        }
        if left > 0 {
            let removed = removed.len();
            return Err(Error::NotDeleted { left, removed });
        }
        Ok(removed)
    }

    /// Removes a file that turned out to be damaged. As IDs are not reused, this
    /// cannot affect one that was stored later. The name must be claimed.
    /// Returns whether a row was actually deleted.
    fn remove_damaged(&self, id: FileId) -> Result<bool> {
        let deleted = self.db.delete_files(&[id], &FileFilter::default())?;
        self.unlink_files(&deleted);
        Ok(!deleted.is_empty())
    }

    /// Deletes files that have lost their rows. Returns how many are left.
    fn unlink_files(&self, files: &[FileInfo]) -> usize {
        crash_point("rows deleted");
        let mut left = 0;
        for file in files {
            if !self.disk.remove_file(&file.key) {
                left += 1;
            }
            crash_point("unlinked");
        }
        left
    }

    /// What a file can be verified with.
    fn requirements(&self, repo: &RepoName, name: &ContentHash) -> Result<Vec<Requirement>> {
        let mut requirements = self.db.requirements(repo, name)?;
        requirements.retain(Requirement::is_verifiable);
        if !self.check_sha2 {
            requirements
                .iter_mut()
                .for_each(Requirement::drop_extra_sha2);
        }
        Ok(requirements)
    }
}

/// Manifests
impl Store {
    /// Verifies and stores a manifest, replacing an older one of the package.
    ///
    /// It must have the digest listed in the catalog. If there is none, the
    /// manifest itself must name the package. If the catalog has changed, and
    /// lists another digest by now, this does nothing.
    pub fn put_manifest(&self, repo: &Repo, package: &Package, writer: FileWriter) -> Result<()> {
        let fmri = &package.fmri;
        if fmri.publisher().is_none() || fmri.version().is_none() {
            return Err(Error::IncompleteFmri(fmri.to_string()));
        }
        let (temp, file) = writer.finish()?;
        crash_point("manifest synced");

        let name = repo.name();
        let _claim = self.claims.claim([Subject::Repo(name.clone())]);
        self.db.check_repo(repo)?;
        // Due to the claim, only one per repository is in memory at a time.
        let manifest = check_manifest(package, &temp.read()?, &file.digests)?;
        let sha1 = file
            .digests
            .sha1
            .as_ref()
            .expect("Meter always computes SHA-1");
        let listed = self.db.catalog_package(name, fmri)?;
        let digest = listed.and_then(|package| package.manifest_digest);
        if digest.is_some_and(|digest| digest.value() != sha1) {
            return Ok(());
        }
        if let Some(row) = self.db.manifest(name, fmri)?
            && &row.sha1 == sha1
            && self
                .disk
                .open_manifest(name, fmri, &row.sha1, row.size)?
                .is_some()
        {
            return Ok(());
        }
        // Manifest filenames include their SHA-1, so the new file is placed
        // first, swapped atomically in one database transaction, and any
        // superseded file is unlinked afterwards.
        self.disk.place_manifest(temp, name, fmri, sha1)?;
        crash_point("manifest in place");
        let old_sha1 = self
            .db
            .replace_package(repo, fmri, &manifest, &file)
            .inspect_err(|_| self.disk.remove_manifest(name, fmri, sha1))?;
        crash_point("manifest switched");
        if let Some(old_sha1) = old_sha1
            && &old_sha1 != sha1
        {
            self.disk.remove_manifest(name, fmri, &old_sha1);
        }
        Ok(())
    }

    /// Opens the manifest of a package. The FMRI needs a version, but not a
    /// publisher.
    ///
    /// A manifest that differs from the one in the current catalog is not
    /// returned, as clients would reject it.
    pub fn find_manifest(&self, repo: &RepoName, fmri: &Fmri) -> Result<Option<File>> {
        let Some(row) = self.db.manifest(repo, fmri)? else {
            return Ok(None);
        };
        let file = self
            .disk
            .open_manifest(repo, &row.fmri, &row.sha1, row.size)?;
        // If the row is gone, this may be another manifest already.
        let is_same = |current: ManifestRow| current.id == row.id;
        if file.is_some() && self.db.manifest(repo, &row.fmri)?.is_some_and(is_same) {
            return Ok(file);
        }

        // Either the manifest was just replaced, or it is damaged.
        let _claim = self.claims.claim([Subject::Repo(repo.clone())]);
        let Some(row) = self.db.manifest(repo, fmri)? else {
            return Ok(None);
        };
        let file = self
            .disk
            .open_manifest(repo, &row.fmri, &row.sha1, row.size)?;
        if file.is_none() {
            tracing::warn!(%repo, fmri = %row.fmri, "stored manifest is missing or damaged");
            self.db.delete_package(repo, &row.fmri)?;
            self.disk.remove_manifest(repo, &row.fmri, &row.sha1);
        }
        Ok(file)
    }
}

/// Catalogs
impl Store {
    /// Opens a file of the current catalog: `catalog.attrs`, a part, or an
    /// update log. It stays readable if the catalog is replaced meanwhile.
    pub fn find_catalog_file(&self, repo: &RepoName, name: &str) -> Result<Option<File>> {
        let Some((number, size)) = self.db.catalog_file(repo, name)? else {
            return Ok(None);
        };
        let file = self.disk.open_catalog_file(repo, number, name, size)?;
        if file.is_some() {
            return Ok(file);
        }

        // Either the catalog was just replaced, or it is damaged.
        let _claim = self.claims.claim([Subject::Repo(repo.clone())]);
        let Some((number, size)) = self.db.catalog_file(repo, name)? else {
            return Ok(None);
        };
        let file = self.disk.open_catalog_file(repo, number, name, size)?;
        if file.is_none() {
            tracing::warn!(%repo, name, "stored catalog is damaged");
            self.db.clear_catalog(repo)?;
            self.disk.remove_catalog(repo, number);
        }
        Ok(file)
    }

    /// Starts storing a new catalog with its `catalog.attrs`, which is verified.
    /// Returns `None` if this is the current catalog.
    pub fn new_catalog(&self, repo: &RepoName, attrs: FileWriter) -> Result<Option<NewCatalog>> {
        self.db.repo(repo)?;
        let (temp, file) = attrs.finish()?;
        let missing = check_attrs(&temp.read()?)?;
        if let Some((number, _)) = self.db.catalog_file(repo, ATTRS)?
            && let Some(current) = self.find_catalog_file(repo, ATTRS)?
        {
            let path = self.disk.catalog_file_path(repo, number, ATTRS);
            if Measured::read(current).at(&path)? == file {
                return Ok(None);
            }
        }
        let dir = self.disk.new_dir()?;
        temp.move_into(&dir, ATTRS)?;
        Ok(Some(NewCatalog {
            dir,
            missing,
            sizes: [(ATTRS.to_owned(), file.size)].into(),
            packages: Vec::new(),
        }))
    }

    /// Replaces the current catalog with a new one, to which all files must
    /// have been added. All packages must have the same publisher.
    pub fn put_catalog(&self, repo: &Repo, catalog: NewCatalog) -> Result<()> {
        if let Some(name) = catalog.missing().next() {
            return Err(Rejection::MissingFile(name.to_string()).into());
        }
        let mut publishers = catalog.packages.iter().filter_map(|p| p.fmri.publisher());
        if let Some(first) = publishers.next()
            && let Some(other) = publishers.find(|other| *other != first)
        {
            return Err(Rejection::SeveralPublishers(first.into(), other.into()).into());
        }

        let name = repo.name();
        let _claim = self.claims.claim([Subject::Repo(name.clone())]);
        let current = self.db.check_repo(repo)?;
        let number = self.disk.place_catalog(catalog.dir, name, current)?;
        crash_point("catalog in place");
        self.db
            .replace_catalog(repo, number, &catalog.sizes, &catalog.packages)
            .inspect_err(|_| self.disk.remove_catalog(name, number))?;
        crash_point("catalog switched");
        self.disk.remove_other_catalogs(name, Some(number));
        Ok(())
    }
}

/// What is known about a package file that is to be stored.
#[derive(Debug)]
pub struct WantedFile {
    name: ContentHash,
    requirements: Vec<Requirement>,
}

impl WantedFile {
    /// The size that the file must have, if the manifests agree on one.
    pub fn exact_size(&self) -> Option<u64> {
        let (first, others) = self.requirements.split_first()?;
        let size = first.file.size?;
        others
            .iter()
            .all(|r| r.file.size == Some(size))
            .then_some(size)
    }

    /// The largest size that any manifest allows, if all of them have one.
    pub fn max_size(&self) -> Option<u64> {
        let mut requirements = self.requirements.iter();
        requirements.try_fold(0, |max: u64, r| Some(max.max(r.file.size?)))
    }
}

/// A catalog being stored, from [`Store::new_catalog`]. It is deleted on drop
/// unless it was passed to [`Store::put_catalog`].
#[derive(Debug)]
pub struct NewCatalog {
    dir: Temp,
    missing: BTreeMap<CatalogFile, ips_catalog::FileInfo>,
    sizes: BTreeMap<String, u64>,
    packages: Vec<Package>,
}

impl NewCatalog {
    /// The files that `catalog.attrs` lists, without those already added.
    pub fn missing(&self) -> impl Iterator<Item = &CatalogFile> {
        self.missing.keys()
    }

    /// Verifies and adds a file from an open [`FileWriter`].
    pub fn add(&mut self, name: &CatalogFile, writer: FileWriter) -> Result<()> {
        self.add_staged(name, writer.stage()?)
    }

    /// Verifies and adds a file that was already synced and closed with
    /// [`FileWriter::stage`].
    pub fn add_staged(&mut self, name: &CatalogFile, file: StagedFile) -> Result<()> {
        let info = self
            .missing
            .get(name)
            .ok_or_else(|| Rejection::UnlistedFile(name.to_string()))?;
        let StagedFile { temp, measured } = file;
        if let Some(packages) = check_catalog_file(name, &temp.read()?, info)? {
            self.packages = packages;
        }
        temp.move_into(&self.dir, name.as_str())?;
        self.missing.remove(name);
        self.sizes.insert(name.to_string(), measured.size);
        Ok(())
    }
}
