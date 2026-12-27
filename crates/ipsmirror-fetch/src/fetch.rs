// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::fmt;
use std::num::NonZeroU16;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use reqwest::header::{CONTENT_TYPE, HeaderValue, IF_MODIFIED_SINCE, LAST_MODIFIED};
use reqwest::{StatusCode, Url};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::{Instant, sleep, timeout};
use tracing::debug;

use crate::source::{Permit, Rank, Source, TEST_SIZE, Trial};
use crate::{Error, Priority, Request, Size, SourceConfig};

/// Short, as clients may have to wait this long to find out that a source is
/// down.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// How long to wait for a response to start, or for more of its body.
const STALL_TIMEOUT: Duration = Duration::from_secs(10);

/// The wait before asking the main source a second time.
const RETRY_DELAY: Duration = Duration::from_millis(500);

/// How long a source may take for the body to pass a test.
const TEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Waits for a response or for more of its body.
///
/// The client's own timeout for this would also count the time between two
/// waits, and thus blame the source if the caller is slow.
pub(crate) async fn receive<T>(
    url: &str,
    data: impl Future<Output = reqwest::Result<T>>,
) -> Result<T, Error> {
    let url = || url.to_owned();
    match timeout(STALL_TIMEOUT, data).await {
        Ok(result) => result.map_err(|error| Error::Http {
            url: url(),
            error: error.without_url(),
        }),
        Err(_) => Err(Error::Timeout { url: url() }),
    }
}

/// The connection pool and total request limit shared by all repos.
#[derive(Debug, Clone)]
pub struct Client {
    http: reqwest::Client,
    slots: Arc<Semaphore>,
    /// Has a single permit, as tests in the background could otherwise use up all
    /// slots, and block clients.
    tests: Arc<Semaphore>,
}

impl Client {
    /// Allows up to `max_requests` requests in parallel, over all sources. This
    /// should be more than any source allows, as one that is slow could otherwise
    /// block all others. Not included are the probes of sources that are down,
    /// at most one small request for each.
    pub fn new(max_requests: NonZeroU16) -> Result<Self, Error> {
        // The number of idle connections needs no limit of its own: they are
        // only opened for requests, whose number is limited.
        // Auto-decompression features must remain disabled on `reqwest` so
        // gzipped package files are received verbatim without `Accept-Encoding`.
        let http = reqwest::Client::builder()
            .user_agent(concat!("ipsmirror/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(CONNECT_TIMEOUT)
            // Adaptive HTTP/2 flow-control window avoids capping high-BDP WAN
            // downloads to the fixed 64 KiB default.
            .http2_adaptive_window(true)
            // Drops dead HTTP/2 connections (including idle ones), which would
            // otherwise stall live requests. Not all systems have a TCP timeout
            // for that.
            .http2_keep_alive_interval(STALL_TIMEOUT)
            .http2_keep_alive_timeout(CONNECT_TIMEOUT)
            .http2_keep_alive_while_idle(true)
            .referer(false)
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 10 {
                    attempt.error("too many redirects")
                } else if attempt
                    .previous()
                    .last()
                    .is_some_and(|prev| prev.scheme() == "https")
                    && attempt.url().scheme() != "https"
                {
                    attempt.error("refusing redirect from https to non-https")
                } else {
                    attempt.follow()
                }
            }))
            .build()
            .map_err(Error::Client)?;
        Ok(Self {
            http,
            slots: Arc::new(Semaphore::new(max_requests.get().into())),
            tests: Arc::new(Semaphore::new(1)),
        })
    }
}

/// The sources of one repo.
#[derive(Debug)]
pub struct Upstream {
    client: Client,
    main: Arc<Source>,
    mirrors: Vec<Arc<Source>>,
}

impl Upstream {
    pub fn new(
        client: Client,
        main: &SourceConfig,
        mirrors: &[SourceConfig],
    ) -> Result<Self, Error> {
        Ok(Self {
            main: Arc::new(Source::new(main, true, &client.http)?),
            mirrors: mirrors
                .iter()
                .map(|mirror| Source::new(mirror, false, &client.http).map(Arc::new))
                .collect::<Result<_, _>>()?,
            client,
        })
    }

    /// Whether the main source could not be reached when last tried. A source that
    /// was not used yet is assumed to be up.
    pub fn is_main_down(&self) -> bool {
        self.main.is_down()
    }

    /// Whether a request can use the main source now. If it is down, this has it
    /// probed in the background, as requests do.
    pub fn want_main(&self) -> bool {
        self.main.want()
    }

    /// Prepares a request.
    pub fn fetch(&self, request: Request, priority: Priority, size: Size) -> Fetch {
        let mut untried = match request {
            Request::File(_) => self.mirrors.clone(),
            _ => Vec::new(),
        };
        untried.push(self.main.clone());
        Fetch {
            client: self.client.clone(),
            request,
            priority,
            size,
            untried,
            last_resort: Some(self.main.clone()),
        }
    }
}

/// A request that can be repeated until one of the sources has given a
/// satisfying response.
#[derive(Debug)]
pub struct Fetch {
    client: Client,
    request: Request,
    priority: Priority,
    size: Size,
    untried: Vec<Arc<Source>>,
    /// The main source. It gets a second chance once all have been tried, as
    /// nothing can replace it.
    last_resort: Option<Arc<Source>>,
}

impl Fetch {
    /// Returns the response of the best source that was not tried yet. Sources
    /// that fail to give one are skipped.
    ///
    /// Call this again if the body turns out to be incomplete or wrong. It
    /// fails once there is no source left, and does not wait for sources that
    /// are known to be down.
    pub async fn next_response(&mut self) -> Result<Response, Error> {
        self.attempt(None).await
    }

    /// Like [`next_response`](Self::next_response), but returns `None` if there
    /// was no change since the given time, normally a former
    /// [`Response::last_modified`].
    pub async fn next_if_modified(&mut self, since: SystemTime) -> Result<Option<Response>, Error> {
        let response = self.attempt(Some(since)).await?;
        if response.status() == StatusCode::NOT_MODIFIED {
            response.finish(Ok(()));
            return Ok(None);
        }
        Ok(Some(response))
    }

    async fn attempt(&mut self, since: Option<SystemTime>) -> Result<Response, Error> {
        let mut last_error = None;
        while let Some((source, trial, is_retry)) = self.next_source() {
            let url = source.url(&self.request)?;
            // When the source goes down, this ends requests waiting for a permit
            // as well as those already sent. It is checked first, as the former
            // would otherwise get the permits of the latter, and connect.
            let result = tokio::select! {
                biased;
                () = source.goes_down() => continue,
                result = self.request(&source, url, since, trial, is_retry) => result,
            };
            match result {
                Err(error) if !error.is_refusal() => last_error = Some(error),
                Err(error) if !source.is_main() => debug!(%error, "mirror refused a request"),
                result => return result,
            }
        }
        Err(last_error.unwrap_or_else(|| Error::NoSource(self.request.to_string())))
    }

    /// Takes the best source from those left. Also returns the trial if it is due
    /// for one, and whether this is the last resort.
    ///
    /// Sources that have failed are only used if no other is left. They are
    /// tested in the background instead, one at a time, so that no client has to
    /// wait. The others stay due, and are left to later requests.
    fn next_source(&mut self) -> Option<(Arc<Source>, Option<Trial>, bool)> {
        let ranks = self.untried.iter().map(|source| source.rank(self.size));
        let mut ranks: Vec<_> = ranks
            .zip(0..)
            .filter_map(|(rank, index)| Some((rank?, index)))
            .collect();
        ranks.sort_unstable();
        for (_, index) in ranks.iter().skip(1).filter(|r| r.0 == Rank::Recovering) {
            let Ok(turn) = self.client.tests.clone().try_acquire_owned() else {
                break;
            };
            let source = self.untried[*index].clone();
            if let Some(trial) = source.start_trial() {
                tokio::spawn(self.only_from(source.clone()).test(source, trial, turn));
            }
        }
        let Some(&(rank, index)) = ranks.first() else {
            let source = self.last_resort.take_if(|source| !source.is_down())?;
            return Some((source, None, true));
        };
        let source = self.untried.remove(index);
        let trial = (!self.is_search() && matches!(rank, Rank::Due | Rank::Recovering))
            .then(|| source.start_trial())
            .flatten();
        Some((source, trial, false))
    }

    /// The same request in the background, to one source.
    fn only_from(&self, source: Arc<Source>) -> Self {
        Self {
            client: self.client.clone(),
            request: self.request.clone(),
            priority: Priority::Background,
            size: self.size,
            untried: vec![source],
            last_resort: None,
        }
    }

    /// Tests the source that the trial is for. Errors are recorded where they
    /// occur, except for a body that keeps arriving, but too slowly.
    async fn test(mut self, source: Arc<Source>, trial: Trial, _turn: OwnedSemaphorePermit) {
        let Ok(mut response) = self.next_response().await else {
            return;
        };
        let body = async {
            while response.received < TEST_SIZE && response.chunk().await?.is_some() {}
            Ok::<_, Error>(())
        };
        match timeout(TEST_TIMEOUT, body).await {
            Ok(Ok(())) => trial.passed_test(),
            Ok(Err(_)) => {}
            Err(_) => {
                let url = response.url.clone();
                source.failed(response.started, &Error::Timeout { url });
            }
        }
    }

    /// Searches can take long, and tell nothing about how files are served.
    fn is_search(&self) -> bool {
        matches!(self.request, Request::Search(_))
    }

    async fn request(
        &self,
        source: &Arc<Source>,
        url: Url,
        since: Option<SystemTime>,
        trial: Option<Trial>,
        is_retry: bool,
    ) -> Result<Response, Error> {
        let mut request = self.client.http.get(url.clone());
        if let Some(since) = since {
            request = request.header(IF_MODIFIED_SINCE, httpdate::fmt_http_date(since));
        }
        if is_retry {
            sleep(RETRY_DELAY).await;
        }

        let measured = (!self.is_search()).then(|| source.clone());

        let permit = source.acquire(&self.client.slots, self.priority).await;
        let started = Instant::now();
        let http = match receive(url.as_str(), request.send()).await {
            Ok(response) => response,
            Err(error) => {
                let is_connect = matches!(&error, Error::Http { error, .. } if error.is_connect());
                if is_connect || error.is_timeout() && !self.is_search() {
                    source.unreachable(started, &error);
                } else if let Some(source) = measured {
                    source.failed(started, &error);
                }
                return Err(error);
            }
        };
        source.answered();
        if let Err(error) = self.check(&http, since.is_some()) {
            if let Some(source) = measured {
                if !error.is_refusal() {
                    source.failed(started, &error);
                } else if !source.is_main() {
                    source.mirror_refused(started, &error);
                }
            }
            return Err(error);
        }
        let now = Instant::now();
        let complete = http.status() == StatusCode::NOT_MODIFIED;
        Ok(Response {
            url: url.to_string(),
            content_length: http.content_length(),
            http,
            measured,
            _trial: trial,
            permit: Some(permit),
            size: self.size,
            started,
            latency: now.saturating_duration_since(started),
            received: 0,
            transfer: Duration::ZERO,
            caller_time: Duration::ZERO,
            last_chunk_end: now,
            complete,
            errored: false,
        })
    }

    /// Decides by the headers whether the body is wanted.
    fn check(&self, response: &reqwest::Response, conditional: bool) -> Result<(), Error> {
        let url = || response.url().to_string();
        let status = response.status();
        if conditional && status == StatusCode::NOT_MODIFIED {
            return Ok(());
        }
        let ok = status == StatusCode::OK || (self.is_search() && status == StatusCode::NO_CONTENT);
        if !ok {
            return Err(Error::Status { url: url(), status });
        }
        match response.content_length() {
            Some(size) if !self.size.allows(size) => Err(Error::WrongSize {
                url: url(),
                expected: self.size,
            }),
            _ => Ok(()),
        }
    }
}

/// A response whose body is still to be read with [`chunk`](Self::chunk).
///
/// It counts towards the limits on parallel requests until the end of the body
/// was reached, or it is dropped. Pass the result to [`finish`](Self::finish).
pub struct Response {
    url: String,
    http: reqwest::Response,
    /// The source, if the response counts in its statistics.
    measured: Option<Arc<Source>>,
    _trial: Option<Trial>,
    /// `None` after the end of the body or an error.
    permit: Option<Permit>,
    content_length: Option<u64>,
    size: Size,
    started: Instant,
    latency: Duration,
    received: u64,
    /// The time spent waiting for the body, without that taken by the caller.
    transfer: Duration,
    /// Elapsed time between `chunk()` calls, used to detect caller-bound reads.
    caller_time: Duration,
    last_chunk_end: Instant,
    complete: bool,
    errored: bool,
}

impl fmt::Debug for Response {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Response")
            .field("url", &self.url)
            .field("status", &self.http.status())
            .field("content_length", &self.content_length)
            .field("received", &self.received)
            .field("complete", &self.complete)
            .finish_non_exhaustive()
    }
}

impl Response {
    /// Tells whether a search had results (200) or not (204).
    pub fn status(&self) -> StatusCode {
        self.http.status()
    }

    /// The size of the body, if known in advance.
    pub fn content_length(&self) -> Option<u64> {
        self.content_length
    }

    pub fn content_type(&self) -> Option<&HeaderValue> {
        self.http.headers().get(CONTENT_TYPE)
    }

    pub fn last_modified(&self) -> Option<SystemTime> {
        let value = self.http.headers().get(LAST_MODIFIED)?;
        httpdate::parse_http_date(value.to_str().ok()?).ok()
    }

    /// Returns the next part of the body exactly as received, or `None` at its
    /// end. After an error, the response is of no further use.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>, Error> {
        if self.errored {
            return Err(Error::NoSource(self.url.clone()));
        }
        if self.complete {
            return Ok(None);
        }
        self.caller_time = self
            .caller_time
            .saturating_add(self.last_chunk_end.elapsed());
        let waiting = Instant::now();
        let error = match receive(&self.url, self.http.chunk()).await {
            Ok(Some(chunk)) => {
                self.received += chunk.len() as u64;
                self.transfer = self.transfer.saturating_add(waiting.elapsed());
                self.last_chunk_end = Instant::now();
                if self.received <= self.size.limit() {
                    if let Some(source) = &self.measured {
                        source.progressed(self.latency, self.received, self.transfer);
                    }
                    return Ok(Some(chunk));
                }
                self.wrong_size()
            }
            Ok(None) if self.size.allows(self.received) => {
                self.complete = true;
                self.permit = None;
                return Ok(None);
            }
            Ok(None) => self.wrong_size(),
            Err(error) => error,
        };
        self.errored = true;
        self.permit = None;
        match self.measured.take() {
            Some(source) if error.is_timeout() => source.stalled(self.started, &error),
            Some(source) => source.failed(self.started, &error),
            None => {}
        }
        Err(error)
    }

    fn wrong_size(&self) -> Error {
        Error::WrongSize {
            url: self.url.clone(),
            expected: self.size,
        }
    }

    /// Records whether the source sent complete and correct data. Without this,
    /// as when a request is cancelled, the response tells nothing about it.
    pub fn finish(self, result: Result<(), &(dyn std::error::Error + 'static)>) {
        let Some(source) = self.measured else {
            return;
        };
        match result {
            Ok(()) if self.complete => {
                // Skip throughput update if caller pauses between chunks
                // dominated waiting for the network.
                let transfer = (self.caller_time <= self.transfer).then_some(self.transfer);
                source.succeeded(self.latency, self.received, transfer);
            }
            Ok(()) => {}
            Err(error) => source.failed(self.started, error),
        }
    }
}
