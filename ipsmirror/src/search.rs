// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Searches in the stored manifests, whose results are sent to a client meanwhile

use std::fs::File;
use std::io::{self, Read as _};
use std::mem::take;
use std::sync::Arc;
use std::time::Duration;

use ips_search::Query;
use ipsmirror_store::Error as StoreError;
use tokio::sync::{OwnedSemaphorePermit, mpsc};
use tokio::task::spawn_blocking;
use tokio::time::{Instant, timeout_at};
use tokio_util::task::AbortOnDropHandle;

use crate::mirror::LiveRepo;

/// How long a search can take, with the time to send its results. This limits
/// what queries that were made for it can cost, and how long a client that does
/// not read occupies one of the places for searches.
pub const SEARCH_TIMEOUT: Duration = Duration::from_secs(60);

/// How many bytes of results to collect before sending them.
const BATCH_SIZE: usize = 64 * 1024;

/// Complete lines, or `None` after the last one. If the channel is closed without
/// that, results are missing.
type Batch = Option<String>;

/// The results of a search, which ends if this is dropped.
pub struct Results {
    batches: mpsc::Receiver<Batch>,
    _relay: AbortOnDropHandle<()>,
}

impl Results {
    /// Starts a search, which has a thread of its own and keeps the permit until
    /// that ends. If a publisher is given, only its packages are searched.
    pub fn new(
        repo: Arc<LiveRepo>,
        publisher: Option<String>,
        query: Query,
        permit: OwnedSemaphorePermit,
    ) -> Self {
        let deadline = Instant::now() + SEARCH_TIMEOUT;
        let (found, mut batches) = mpsc::channel(1);
        let (sender, receiver) = mpsc::channel(1);
        let name = repo.repo.name().clone();
        spawn_blocking(move || {
            let _permit = permit;
            if let Err(error) = search(&repo, publisher.as_deref(), &query, &found) {
                let error = format_args!("{error:#}");
                tracing::error!(repo = %repo.repo.name(), %error, "cannot search");
            }
        });
        // The thread cannot limit how long it waits for the client. It stops when
        // the end of this task closes its channel, be it due to the timeout, a
        // client that is gone, or the shutdown of the server.
        let relay = tokio::spawn(async move {
            let relay = async {
                while let Some(batch) = batches.recv().await {
                    if sender.send(batch).await.is_err() {
                        break;
                    }
                }
            };
            if timeout_at(deadline, relay).await.is_err() {
                tracing::warn!(repo = %name, "search takes too long");
            }
        });
        Self {
            batches: receiver,
            _relay: AbortOnDropHandle::new(relay),
        }
    }

    /// Returns further results, or `None` if there are no more. Fails if the
    /// search did.
    pub async fn next(&mut self) -> io::Result<Batch> {
        let batch = self.batches.recv().await;
        batch.ok_or_else(|| io::Error::other("search failed"))
    }
}

/// Goes through the manifests of the current catalog. Stops early if the channel
/// is closed.
fn search(
    repo: &LiveRepo,
    publisher: Option<&str>,
    query: &Query,
    found: &mpsc::Sender<Batch>,
) -> anyhow::Result<()> {
    let (store, name) = (&repo.store, repo.repo.name());
    let mut missing = store.db().missing_manifests(name)?.len();
    let mut skip = query.start();
    let mut left = query.limit().unwrap_or(usize::MAX);
    let mut manifest = String::new();
    for (fmri, file) in store.catalog_manifests(name, publisher)? {
        if left == 0 || found.is_closed() {
            break;
        }
        match read(file, &mut manifest) {
            Ok(true) => {}
            Ok(false) => {
                missing += 1;
                continue;
            }
            // This would concern all others as well.
            Err(error) if is_out_of_files(&error) => return Err(error),
            Err(error) => {
                let error = format_args!("{error:#}");
                tracing::warn!(repo = %name, %fmri, %error, "cannot read stored manifest");
                missing += 1;
                continue;
            }
        }
        let lines = manifest.lines().take_while(|_| !found.is_closed());
        let mut batch = String::new();
        for result in query.search(&fmri, lines) {
            if found.is_closed() {
                break;
            }
            let skipped = skip.min(result.count);
            skip -= skipped;
            let count = left.min(result.count - skipped);
            if count == 0 {
                continue;
            }
            let line = result.to_string();
            for _ in 0..count {
                batch += &line;
                if batch.len() >= BATCH_SIZE && found.blocking_send(Some(take(&mut batch))).is_err()
                {
                    break;
                }
            }
            left -= count;
            if left == 0 {
                break;
            }
        }
        if !batch.is_empty() {
            let _ = found.blocking_send(Some(batch));
        }
    }
    if missing > 0 {
        tracing::info!(repo = %name, missing, "searched without the missing manifests");
    }
    // If the repo was removed meanwhile, all further manifests were missing.
    store.db().repo(name)?;
    let _ = found.blocking_send(None);
    Ok(())
}

/// Replaces the text by the content of a manifest, or returns `false` if there is
/// none.
fn read(file: Result<Option<File>, StoreError>, text: &mut String) -> anyhow::Result<bool> {
    let Some(mut file) = file? else {
        return Ok(false);
    };
    text.clear();
    file.read_to_string(text)?;
    Ok(true)
}

fn is_out_of_files(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref(),
        Some(StoreError::Io { source, .. })
            if matches!(source.raw_os_error(), Some(libc::EMFILE | libc::ENFILE))
    )
}
