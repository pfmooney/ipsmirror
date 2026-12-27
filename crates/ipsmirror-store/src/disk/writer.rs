// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::fs::File;
use std::io::{self, ErrorKind, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use super::Temp;
use crate::Result;
use crate::error::AtPath;
use crate::verify::{Measured, Meter};

/// How many bytes may still be written, by all writers that share this. What
/// was written to files that are deleted again also counts.
#[derive(Debug, Clone)]
pub struct Budget(Arc<AtomicU64>);

impl Budget {
    pub fn new(bytes: u64) -> Self {
        Self(Arc::new(AtomicU64::new(bytes)))
    }

    fn take(&self, bytes: u64) -> io::Result<()> {
        let subtract = |left: u64| left.checked_sub(bytes);
        self.0
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, subtract)
            .map(|_| ())
            .map_err(|_| io::Error::new(ErrorKind::FileTooLarge, "size limit exceeded"))
    }
}

/// A completely written and synced temporary file whose descriptor has been
/// closed. Deleted on drop unless passed to the store.
#[derive(Debug)]
pub struct StagedFile {
    pub(crate) temp: Temp,
    pub(crate) measured: Measured,
}

/// Anything being stored, from [`Store::new_file`](crate::Store::new_file).
///
/// Data goes to a temporary file, which is deleted on drop unless the store has
/// accepted it. Writing more than the [`Budget`] allows fails with
/// [`ErrorKind::FileTooLarge`].
#[derive(Debug)]
pub struct FileWriter {
    temp: Temp,
    file: File,
    meter: Meter,
    budget: Budget,
    failed: bool,
    /// The `Last-Modified` header. If set, it becomes the modification time of
    /// the file.
    pub last_modified: Option<SystemTime>,
}

impl FileWriter {
    pub(super) fn new(temp: Temp, file: File, budget: Budget) -> Self {
        Self {
            temp,
            file,
            meter: Meter::new(),
            budget,
            failed: false,
            last_modified: None,
        }
    }

    /// Syncs the complete file and closes its file descriptor, returning a
    /// [`StagedFile`] ready to be verified and stored.
    pub fn stage(self) -> Result<StagedFile> {
        if self.failed {
            return Err(io::Error::other("cannot finish file after write error"))
                .at(self.temp.path());
        }
        if let Some(time) = self.last_modified
            && let Err(error) = self.file.set_modified(time)
        {
            tracing::warn!(
                path = %self.temp.path().display(),
                error = &error as &dyn std::error::Error,
                "cannot set modification time"
            );
        }
        self.file.sync_all().at(self.temp.path())?;
        drop(self.file);
        Ok(StagedFile {
            temp: self.temp,
            measured: self.meter.finish(),
        })
    }

    /// Syncs the complete file, which is still to be verified.
    pub(crate) fn finish(self) -> Result<(Temp, Measured)> {
        let staged = self.stage()?;
        Ok((staged.temp, staged.measured))
    }

    /// Opens the file for reading what was written so far, and what will be.
    /// The handle stays valid when the file is committed or deleted.
    pub fn reader(&self) -> Result<File> {
        File::open(self.temp.path()).at(self.temp.path())
    }

    /// The number of bytes that readers can expect to find.
    pub fn written(&self) -> u64 {
        self.meter.size()
    }
}

impl Write for FileWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.failed {
            return Err(io::Error::other("previous write failed"));
        }
        self.budget.take(data.len() as u64)?;
        if let Err(error) = self.file.write_all(data) {
            self.failed = true;
            return Err(error);
        }
        self.meter.update(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
