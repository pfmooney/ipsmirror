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
            last_modified: None,
        }
    }

    /// Syncs the complete file, which is still to be verified.
    pub(crate) fn finish(self) -> Result<(Temp, Measured)> {
        if let Some(time) = self.last_modified {
            self.file.set_modified(time).at(self.temp.path())?;
        }
        self.file.sync_all().at(self.temp.path())?;
        Ok((self.temp, self.meter.finish()))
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
        self.budget.take(data.len() as u64)?;
        self.file.write_all(data)?;
        self.meter.update(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
