// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Downloads to the store, and package files that are sent to clients meanwhile

use std::fs::File;
use std::io::{self, Write as _};
use std::os::unix::fs::FileExt as _;
use std::sync::Arc;

use futures_util::{Stream, stream};
use ips_types::ContentHash;
use ipsmirror_fetch::{Error as FetchError, Priority, Request, Response, Size};
use ipsmirror_store::{Budget, Error as StoreError, FileWriter};
use tokio::sync::watch;

use crate::mirror::{LiveRepo, Progress, blocking};

/// For files whose size is not in the manifest.
const MAX_FILE: u64 = 4 * 1024 * 1024 * 1024;

const CHUNK_SIZE: u64 = 64 * 1024;

/// What one source has sent of a file so far.
#[derive(Clone)]
pub struct Attempt {
    /// The size of the complete file, if known.
    pub size: Option<u64>,
    file: Arc<File>,
    /// Closed without being `complete` if the attempt has failed.
    received: watch::Receiver<Received>,
}

#[derive(Clone, Copy, Default)]
struct Received {
    /// How much clients can read. Until the file is verified, this leaves out
    /// the last byte, so that nobody takes a wrong file for complete.
    available: u64,
    complete: bool,
}

impl Attempt {
    /// Streams the file as it arrives. This fails if the attempt does.
    pub fn content(self) -> impl Stream<Item = io::Result<Vec<u8>>> {
        stream::try_unfold((self, 0), |(mut attempt, offset)| async move {
            let received = attempt
                .received
                .wait_for(|received| received.available > offset || received.complete)
                .await
                .map(|received| *received)
                .map_err(|_| io::Error::other("download failed"))?;
            let size = (received.available - offset).min(CHUNK_SIZE);
            if size == 0 {
                return Ok(None);
            }
            let file = attempt.file.clone();
            let chunk = blocking(move || {
                let mut chunk = vec![0; size as usize];
                file.read_exact_at(&mut chunk, offset).map(|()| chunk)
            });
            Ok(Some((chunk.await?, (attempt, offset + size))))
        })
    }
}

impl LiveRepo {
    /// Fetches and stores a file, from one source after the other until one has
    /// sent the right content.
    #[tracing::instrument(skip_all, fields(repo = %self.repo.name(), %name))]
    pub(crate) async fn download(
        self: &Arc<Self>,
        name: &ContentHash,
        progress: &watch::Sender<Progress>,
    ) -> anyhow::Result<()> {
        let look_up = {
            let name = name.clone();
            move |live: &Self| match live.store.find_file(live.repo.name(), &name)? {
                Some(_) => Ok(None),
                None => live.store.wanted_file(live.repo.name(), &name).map(Some),
            }
        };
        let Some(wanted) = self.blocking(look_up).await? else {
            return Ok(());
        };
        let wanted = Arc::new(wanted);
        let size = wanted.exact_size();
        let max_size = wanted.max_size().unwrap_or(MAX_FILE);
        let mut fetch = self.request(
            Request::File(name.clone()),
            Priority::Client,
            size.map_or(Size::AtMost(max_size), Size::Exactly),
        )?;
        let mut last_error: Option<anyhow::Error> = None;
        loop {
            let mut response = match fetch.next_response().await {
                Ok(response) => response,
                Err(FetchError::NoSource(_)) if last_error.is_some() => {
                    return Err(last_error.unwrap());
                }
                Err(error) => return Err(error.into()),
            };
            let create = move |live: &Self| {
                let writer = live.store.new_file(&Budget::new(max_size))?;
                let file = writer.reader()?;
                Ok::<_, StoreError>((writer, file))
            };
            let (writer, file) = self.blocking(create).await?;
            let (sender, received) = watch::channel(Received::default());
            progress.send_replace(Progress::Receiving(Attempt {
                size: size.or(response.content_length()),
                file: Arc::new(file),
                received,
            }));
            let on_progress = |written: u64| {
                sender.send_replace(Received {
                    available: written.saturating_sub(1),
                    complete: false,
                });
            };
            match receive(&mut response, writer, on_progress).await? {
                Ok(writer) => {
                    let available = writer.written();
                    let wanted = wanted.clone();
                    let committed = self.blocking(move |live| {
                        judge(response, live.store.commit_file(&wanted, writer))
                    });
                    match committed.await {
                        Err(error @ StoreError::Rejected(_)) => last_error = Some(error.into()),
                        result => {
                            result?;
                            sender.send_replace(Received {
                                available,
                                complete: true,
                            });
                            return Ok(());
                        }
                    }
                }
                Err(error) => last_error = Some(error.into()),
            }
            progress.send_replace(Progress::Waiting);
        }
    }
}

/// Writes the body of a response to a file, and reports how much there is of it.
/// The inner error is that of the source, the outer one a local problem or an
/// exceeded [`Budget`].
pub(crate) async fn receive(
    response: &mut Response,
    mut writer: FileWriter,
    on_progress: impl Fn(u64),
) -> io::Result<Result<FileWriter, FetchError>> {
    loop {
        let chunk = match response.chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => return Ok(Ok(writer)),
            Err(error) => return Ok(Err(error)),
        };
        writer = blocking(move || writer.write_all(&chunk).map(|()| writer)).await?;
        on_progress(writer.written());
    }
}

/// Tells the source what the store thinks of its response. Local problems, or a
/// change of the repository, say nothing about the source.
pub(crate) fn judge<T>(response: Response, result: Result<T, StoreError>) -> Result<T, StoreError> {
    match &result {
        Ok(_) => response.finish(Ok(())),
        Err(StoreError::Rejected(rejection)) => response.finish(Err(rejection)),
        Err(_) => {}
    }
    result
}
