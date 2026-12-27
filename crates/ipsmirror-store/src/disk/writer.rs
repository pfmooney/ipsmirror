// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::path::Path;

use flate2::read::MultiGzDecoder;
use ips_types::ContentHash;

use super::Temp;
use crate::error::AtPath;
use crate::verify::{Measured, Meter, Requirement};
use crate::{Rejection, Result};

/// A package content file being stored, from
/// [`Store::new_file`](crate::Store::new_file).
///
/// Data goes to a temporary file, which is deleted on drop unless it was
/// passed to [`Store::commit_file`](crate::Store::commit_file). Writing more
/// than the expected size fails with [`ErrorKind::FileTooLarge`].
#[derive(Debug)]
pub struct FileWriter {
    name: ContentHash,
    requirements: Vec<Requirement>,
    /// Only known if it is for all requirements.
    max_size: Option<u64>,
    temp: Temp,
    file: File,
    meter: Meter,
}

/// A file that was completely written and verified.
#[derive(Debug)]
pub(crate) struct CompleteFile {
    pub name: ContentHash,
    pub temp: Temp,
    pub file: Measured,
    /// Size and hashes of the uncompressed content, if these were needed.
    pub content: Option<Measured>,
}

impl FileWriter {
    pub(super) fn new(
        name: ContentHash,
        requirements: Vec<Requirement>,
        temp: Temp,
        file: File,
    ) -> Self {
        let sizes: Option<Vec<u64>> = requirements.iter().map(|r| r.file.size).collect();
        Self {
            name,
            requirements,
            max_size: sizes.and_then(|sizes| sizes.into_iter().max()),
            temp,
            file,
            meter: Meter::new(),
        }
    }

    /// Verifies and syncs the file.
    pub(crate) fn finish(self) -> Result<CompleteFile> {
        let file = self.meter.finish();
        let content = verify(&self.requirements, &file, self.temp.path())?;
        self.file.sync_all().at(self.temp.path())?;
        Ok(CompleteFile {
            name: self.name,
            temp: self.temp,
            file,
            content,
        })
    }

    /// Opens the file for reading what was written so far, and what will be.
    /// The handle stays valid when the file is committed or deleted.
    pub fn reader(&self) -> Result<File> {
        File::open(self.temp.path()).at(self.temp.path())
    }

    /// The size that the file must have, if the manifests agree on one.
    pub fn expected_size(&self) -> Option<u64> {
        let (first, others) = self.requirements.split_first()?;
        let size = first.file.size?;
        others
            .iter()
            .all(|r| r.file.size == Some(size))
            .then_some(size)
    }

    /// The number of bytes that readers can expect to find.
    pub fn written(&self) -> u64 {
        self.meter.size()
    }
}

impl Write for FileWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let size = self.meter.size().saturating_add(data.len() as u64);
        if self.max_size.is_some_and(|max| size > max) {
            return Err(ErrorKind::FileTooLarge.into());
        }
        let count = self.file.write(data)?;
        self.meter.update(&data[..count]);
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Checks a complete file. If size and hashes of its content were needed for
/// this, they are returned.
fn verify(requirements: &[Requirement], file: &Measured, path: &Path) -> Result<Option<Measured>> {
    let accepted = |content| requirements.iter().any(|r| r.accepts(file, content));
    if accepted(None) {
        return Ok(None);
    }
    if accepted(Some(file)) {
        return Ok(Some(file.clone()));
    }

    // The largest acceptable size limits what a small file can expand to.
    // Where it is unknown, only time is at stake, as the output is not kept.
    let content_sizes = requirements
        .iter()
        .filter(|r| r.needs_content())
        .map(|r| r.content.size.unwrap_or(u64::MAX));
    let Some(max_size) = content_sizes.max() else {
        return Err(Rejection::Mismatch.into());
    };
    let compressed = File::open(path).at(path)?;
    let content = MultiGzDecoder::new(compressed).take(max_size.saturating_add(1));
    match Measured::read(content) {
        Ok(content) if accepted(Some(&content)) => Ok(Some(content)),
        // Errors of the system have a code, those of the decoder do not.
        Err(error) if error.raw_os_error().is_some() => Err(error).at(path),
        _ => Err(Rejection::Mismatch.into()),
    }
}
