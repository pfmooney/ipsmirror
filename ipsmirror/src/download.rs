// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Package files, which are stored and sent to clients at the same time

use std::error::Error;
use std::fs::File;
use std::io::{self, ErrorKind, Write as _};
use std::os::unix::fs::FileExt as _;
use std::sync::Arc;

use futures_util::{Stream, stream};
use ips_types::ContentHash;
use ipsmirror_fetch::{Priority, Request, Response, Size};
use ipsmirror_store::{Error as StoreError, FileWriter};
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
    pub(crate) async fn download(
        self: &Arc<Self>,
        name: &ContentHash,
        progress: &watch::Sender<Progress>,
    ) -> anyhow::Result<()> {
        let find = {
            let name = name.clone();
            move |live: &Self| live.store.find_file(&live.repo.name, &name)
        };
        if self.blocking(find).await?.is_some() {
            return Ok(());
        }
        let mut writer = self.new_file(name).await?;
        let size = writer.expected_size();
        let mut fetch = self.request(
            Request::File(name.clone()),
            Priority::Client,
            size.map_or(Size::AtMost(MAX_FILE), Size::Exactly),
        )?;
        loop {
            let mut response = fetch.next_response().await?;
            let verdict = self.receive(&mut response, writer, size, progress).await?;
            match verdict {
                Ok(()) => {
                    response.finish(Ok(()));
                    return Ok(());
                }
                Err(error) => response.finish(Err(&*error)),
            }
            progress.send_replace(Progress::Waiting);
            writer = self.new_file(name).await?;
        }
    }

    async fn new_file(self: &Arc<Self>, name: &ContentHash) -> Result<FileWriter, StoreError> {
        let name = name.clone();
        self.blocking(move |live| live.store.new_file(&live.repo.name, &name))
            .await
    }

    /// Stores a response. The inner result tells whether it was as it should be,
    /// the outer one whether there was a local problem.
    async fn receive(
        self: &Arc<Self>,
        response: &mut Response,
        mut writer: FileWriter,
        size: Option<u64>,
        progress: &watch::Sender<Progress>,
    ) -> anyhow::Result<Result<(), Box<dyn Error + Send + Sync>>> {
        let file;
        (writer, file) = blocking(move || {
            let file = writer.reader();
            (writer, file)
        })
        .await;
        let (sender, received) = watch::channel(Received::default());
        progress.send_replace(Progress::Receiving(Attempt {
            size: size.or(response.content_length()),
            file: Arc::new(file?),
            received,
        }));

        loop {
            let chunk = match response.chunk().await {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break,
                Err(error) => return Ok(Err(error.into())),
            };
            let result;
            (writer, result) = blocking(move || {
                let result = writer.write_all(&chunk);
                (writer, result)
            })
            .await;
            match result {
                Err(error) if error.kind() == ErrorKind::FileTooLarge => {
                    return Ok(Err(error.into()));
                }
                result => result?,
            }
            sender.send_replace(Received {
                available: writer.written().saturating_sub(1),
                complete: false,
            });
        }

        let available = writer.written();
        let committed = self.blocking(move |live| live.store.commit_file(writer));
        match committed.await {
            Err(StoreError::Rejected(rejection)) => return Ok(Err(rejection.into())),
            result => result?,
        }
        sender.send_replace(Received {
            available,
            complete: true,
        });
        Ok(Ok(()))
    }
}
