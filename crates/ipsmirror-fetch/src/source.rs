// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::fmt;
use std::mem::{replace, take};
use std::num::NonZeroU16;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use ips_types::WithCauses;
use reqwest::{StatusCode, Url};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, watch};
use tokio::time::{Instant, sleep};
use tracing::{debug, info, warn};

use crate::fetch::receive;
use crate::{Error, Priority, Request, Size};

/// Assumed for bodies of unknown size. Smaller ones are not used to measure
/// throughput, as they often arrive together with the headers.
const TYPICAL_SIZE: u64 = 64 * 1024;

/// How long measurements are trusted. After that, the source is tried again,
/// even if it was slower than others.
const REFRESH_INTERVAL: Duration = Duration::from_secs(300);

/// Files that would take longer than this, going by old measurements, are not used
/// to get new ones.
const MAX_REFRESH_TRANSFER: Duration = Duration::from_secs(10);

/// How long to leave a source alone that failed. Doubles with each further failure.
const MIN_BACKOFF: Duration = Duration::from_secs(5);
const MAX_BACKOFF: Duration = Duration::from_secs(300);

/// The same for a source that passes tests, but then fails a client.
const MAX_CLIENT_BACKOFF: Duration = Duration::from_secs(3600);

/// How much of a file a source has to deliver to pass a test.
pub(crate) const TEST_SIZE: u64 = 1024 * 1024;

/// How long to wait between checks whether a source that is down is back.
const PROBE_INTERVAL: Duration = Duration::from_secs(10);

/// The longest wait before the first probe of a source that is down.
const MAX_PROBE_DELAY: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
pub struct SourceConfig {
    /// The base URL, `http` or `https`.
    pub url: String,
    /// The number of requests that may be made to this source in parallel.
    pub max_requests: NonZeroU16,
}

/// Checks the base URL of a source, and returns it in its normal form, without
/// a slash at the end.
pub fn parse_source_url(url: &str) -> Result<String, Error> {
    Url::parse(url)
        .ok()
        .filter(|url| {
            matches!(url.scheme(), "http" | "https")
                && (url.username(), url.password()) == ("", None)
                && (url.query(), url.fragment()) == (None, None)
        })
        .map(|url| url.as_str().trim_end_matches('/').to_owned())
        .ok_or_else(|| Error::SourceUrl(url.to_owned()))
}

/// Allows one request. Counted until dropped.
pub(crate) struct Permit {
    _source: OwnedSemaphorePermit,
    _total: OwnedSemaphorePermit,
}

/// Consecutive 404s on a mirror before it is treated as failing and backed off.
const MIRROR_NOT_FOUND_THRESHOLD: u32 = 3;

/// Lets the next request try a source if this one ends without telling anything
/// about it, as when it is cancelled or the source lacks the file.
pub(crate) struct Trial {
    source: Arc<Source>,
    /// Until when others leave the source alone because of this.
    due: Instant,
}

impl Trial {
    /// Records that a request made only to test the source went well. Once the
    /// trial ends, a client may try the source. The failure is only forgotten
    /// when that has succeeded.
    pub fn passed_test(&self) {
        if let Some(failure) = &mut self.source.stats().failure {
            failure.passed_test = true;
        }
    }
}

impl Drop for Trial {
    fn drop(&mut self) {
        self.source.stats().cancel_trial(Instant::now(), self.due);
    }
}

pub(crate) struct Source {
    /// For probes.
    http: reqwest::Client,
    base: String,
    is_main: bool,
    slots: Arc<Semaphore>,
    /// Has a single permit, for the background request that is next in line.
    background: Semaphore,
    stats: Mutex<Stats>,
    /// While true, a [`probe`] is running, and requests skip this source.
    down: watch::Sender<bool>,
    /// Lets the probe go ahead, so that there are none while nobody needs the source.
    wanted: Arc<Notify>,
}

impl fmt::Debug for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Source")
            .field("base", &self.base)
            .field("is_main", &self.is_main)
            .field("down", &self.is_down())
            .finish_non_exhaustive()
    }
}

impl Source {
    pub fn new(
        config: &SourceConfig,
        is_main: bool,
        http: &reqwest::Client,
    ) -> Result<Self, Error> {
        Ok(Self {
            http: http.clone(),
            base: parse_source_url(&config.url)?,
            is_main,
            slots: Arc::new(Semaphore::new(config.max_requests.get().into())),
            background: Semaphore::new(1),
            stats: Mutex::new(Stats::new(Instant::now())),
            down: watch::Sender::new(false),
            wanted: Arc::default(),
        })
    }

    pub fn is_main(&self) -> bool {
        self.is_main
    }

    pub fn url(&self, request: &Request) -> Result<Url, Error> {
        let path = request.to_string();
        let operation = path.split('/').next().unwrap_or_default();
        // Parsing resolves "..", which a search from a client may contain.
        Url::parse(&format!("{}/{path}", self.base))
            .ok()
            .filter(|url| {
                url.as_str()
                    .starts_with(&format!("{}/{operation}/", self.base))
            })
            .ok_or(Error::RequestPath(path))
    }

    /// Waits until the limits for this source and in total allow a request.
    ///
    /// Clients go first at this source, but not in the queue for the total, where
    /// one background request of every other source may be ahead of them.
    /// Semaphores are first come, first served. Background requests thus queue
    /// separately, and only the first of them gets in line with those from
    /// clients. It keeps its turn until it has both permits, so that no more
    /// than one can occupy a slot here while waiting for the total limit.
    pub async fn acquire(&self, total: &Arc<Semaphore>, priority: Priority) -> Permit {
        const OPEN: &str = "semaphores are never closed";
        let _turn = match priority {
            Priority::Client => None,
            Priority::Background => Some(self.background.acquire().await.expect(OPEN)),
        };
        Permit {
            _source: self.slots.clone().acquire_owned().await.expect(OPEN),
            _total: total.clone().acquire_owned().await.expect(OPEN),
        }
    }

    pub fn is_down(&self) -> bool {
        *self.down.borrow()
    }

    /// Whether a request can use this source now. If it is down, this has it
    /// probed as soon as the wait since the last probe is over.
    pub fn want(&self) -> bool {
        let is_up = !self.is_down();
        if !is_up {
            self.wanted.notify_one();
        }
        is_up
    }

    pub async fn goes_down(&self) {
        // Cannot fail, as `self` has the sender.
        let _ = self.down.subscribe().wait_for(|down| *down).await;
    }

    /// Returns `None` if the source is down, which is then probed.
    pub fn rank(&self, size: Size) -> Option<Rank> {
        let size = match size {
            Size::Exactly(size) => size,
            Size::AtMost(_) => TYPICAL_SIZE,
        };
        self.want().then(|| self.stats().rank(Instant::now(), size))
    }

    /// To be called when the source was picked as [`Rank::Due`] or
    /// [`Rank::Recovering`], before waiting for a permit. Returns `None` if another
    /// request was faster to start one.
    pub fn start_trial(self: &Arc<Self>) -> Option<Trial> {
        let due = self.stats().picked(Instant::now())?;
        Some(Trial {
            source: self.clone(),
            due,
        })
    }

    /// Records that there was a response, whatever its status.
    pub fn answered(&self) {
        self.stats().answered = Some(Instant::now());
    }

    /// Records how much of a body has arrived so far, and in what time.
    pub fn progressed(&self, latency: Duration, size: u64, transfer: Duration) {
        self.stats().progressed(latency, size, transfer);
    }

    /// Records a complete and correct response. `transfer` is `None` when the
    /// caller paused longer than the network, so throughput is not updated.
    pub fn succeeded(&self, latency: Duration, size: u64, transfer: Option<Duration>) {
        self.stats()
            .succeeded(Instant::now(), latency, size, transfer);
    }

    /// Records a client error (4xx refusal) from a mirror. Non-404 errors back
    /// off immediately; repeated 404s back off once the threshold is reached so
    /// a stale or moved mirror does not stay ranked first permanently.
    pub fn mirror_refused(&self, started: Instant, error: &Error) {
        let is_not_found =
            matches!(error, Error::Status { status, .. } if *status == StatusCode::NOT_FOUND);
        let mut stats = self.stats();
        if is_not_found {
            stats.mirror_not_found += 1;
            if stats.mirror_not_found < MIRROR_NOT_FOUND_THRESHOLD {
                return;
            }
        }
        let previous = stats.failed(Instant::now(), started);
        drop(stats);
        self.log_failure(previous, error);
    }

    /// Records the failure of a request sent at `started`.
    pub fn failed(&self, started: Instant, error: &(dyn std::error::Error + 'static)) {
        let previous = self.stats().failed(Instant::now(), started);
        self.log_failure(previous, error);
    }

    /// Only the first failure after a success is worth a warning.
    fn log_failure(&self, previous: Duration, error: &(dyn std::error::Error + 'static)) {
        if previous.is_zero() {
            warn!(source = self.base, error = %WithCauses(error), "source failed");
        } else {
            debug!(source = self.base, error = %WithCauses(error), "source failed");
        }
    }

    /// Records that there was no response to a request sent at `started`. The
    /// source is then considered down until it answers a probe, unless it has
    /// answered other requests in the meantime.
    pub fn unreachable(
        self: &Arc<Self>,
        started: Instant,
        error: &(dyn std::error::Error + 'static),
    ) {
        let mut stats = self.stats();
        let answers = stats.answered.is_some_and(|at| at >= started);
        let previous = stats.failed(Instant::now(), started);
        drop(stats);
        if answers {
            self.log_failure(previous, error);
        } else {
            self.mark_down(previous, error);
        }
    }

    /// Records that the body stopped arriving for a request sent at `started`.
    /// This can happen, but if the last request before it failed too, the source
    /// is considered down, as it would keep delaying clients.
    pub fn stalled(self: &Arc<Self>, started: Instant, error: &(dyn std::error::Error + 'static)) {
        let mut stats = self.stats();
        let failed_before = matches!(&stats.failure, Some(f) if f.at < started);
        let previous = stats.failed(Instant::now(), started);
        drop(stats);
        if failed_before {
            self.mark_down(previous, error);
        } else {
            self.log_failure(previous, error);
        }
    }

    /// A source may answer probes, but no other requests. To keep these from
    /// finding out about it again and again, probes only start after `delay`.
    /// Once it is up, it still ranks behind working sources until it has passed a
    /// test.
    fn mark_down(self: &Arc<Self>, delay: Duration, error: &(dyn std::error::Error + 'static)) {
        if !self.down.send_if_modified(|down| !replace(down, true)) {
            return self.log_failure(delay, error);
        }
        warn!(source = self.base, error = %WithCauses(error), "source is down");
        // The request that failed wanted it.
        self.wanted.notify_one();
        tokio::spawn(probe(
            Arc::downgrade(self),
            self.down.subscribe(),
            self.wanted.clone(),
            self.http.clone(),
            delay.min(MAX_PROBE_DELAY),
        ));
    }

    fn stats(&self) -> MutexGuard<'_, Stats> {
        self.stats.lock().expect("no panics while locked")
    }
}

/// Marks the source as up again once it answers, with whatever status. This is
/// the only place to do so, thus there is just one such task per source.
async fn probe(
    source: Weak<Source>,
    mut down: watch::Receiver<bool>,
    wanted: Arc<Notify>,
    http: reqwest::Client,
    delay: Duration,
) {
    let Some(url) = source.upgrade().map(|s| format!("{}/versions/0/", s.base)) else {
        return;
    };
    let answer = async {
        sleep(delay).await;
        loop {
            wanted.notified().await;
            if receive(&url, http.get(&url).send()).await.is_ok() {
                break;
            }
            sleep(PROBE_INTERVAL).await;
        }
    };
    tokio::select! {
        () = answer => {
            if let Some(source) = source.upgrade() {
                info!(source = source.base, "source is up again");
                source.down.send_replace(false);
            }
        }
        // Nothing else changes the value, so this means the source was dropped.
        _ = down.changed() => {}
    }
}

/// Orders the sources for a request, best first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Rank {
    /// New, passed a test, or not measured for a while: due to be tried.
    Due,
    /// Expected time to get the file.
    Working(Duration),
    /// Has failed, and is due for a test.
    Recovering,
    Failing,
}

struct Stats {
    /// Averages. The second is for `TYPICAL_SIZE` bytes.
    latency: Option<Duration>,
    transfer: Option<Duration>,
    /// How many times longer than expected a transfer in progress takes. At
    /// least 1.
    slowdown: f64,
    /// Whether the next measurement replaces the averages, as they are old.
    outdated: bool,
    /// When a request last got a response.
    answered: Option<Instant>,
    /// Set from a failure until the next success.
    failure: Option<Failure>,
    /// Consecutive 404 responses on a mirror since the last success.
    mirror_not_found: u32,
    /// When to give the source a try regardless of the above.
    due: Instant,
}

struct Failure {
    at: Instant,
    backoff: Duration,
    passed_test: bool,
}

impl Stats {
    fn new(now: Instant) -> Self {
        Self {
            latency: None,
            transfer: None,
            slowdown: 1.0,
            outdated: false,
            answered: None,
            failure: None,
            mirror_not_found: 0,
            due: now,
        }
    }

    fn rank(&self, now: Instant, size: u64) -> Rank {
        let is_due = |size| now >= self.due && self.expected_transfer(size) < MAX_REFRESH_TRANSFER;
        match &self.failure {
            Some(f) if !f.passed_test && is_due(size.min(TEST_SIZE)) => Rank::Recovering,
            Some(f) if !f.passed_test => Rank::Failing,
            _ if is_due(size) => Rank::Due,
            Some(_) => Rank::Failing,
            None => Rank::Working(self.expected(size).map_or(Duration::MAX, |expected| {
                Duration::try_from_secs_f64(expected.as_secs_f64() * self.slowdown)
                    .unwrap_or(Duration::MAX)
            })),
        }
    }

    /// Goes by the averages only. Returns `None` if there are none yet.
    fn expected(&self, size: u64) -> Option<Duration> {
        Some(self.latency?.saturating_add(self.expected_transfer(size)))
    }

    fn expected_transfer(&self, size: u64) -> Duration {
        scale(self.transfer.unwrap_or_default(), size, TYPICAL_SIZE)
    }

    /// A source that is due gets only one request to prove itself. The others
    /// go by what was known before until that has succeeded.
    /// Returns when the next one gets its turn if nothing is heard of this one, or
    /// `None` if the source is not due.
    fn picked(&mut self, now: Instant) -> Option<Instant> {
        if now < self.due {
            return None;
        }
        self.outdated = true;
        self.due = now + REFRESH_INTERVAL;
        Some(self.due)
    }

    /// Has no effect if there was a success or failure since, which both change
    /// `due` too.
    fn cancel_trial(&mut self, now: Instant, due: Instant) {
        if self.due == due {
            self.due = now;
        }
    }

    fn progressed(&mut self, latency: Duration, size: u64, transfer: Duration) {
        if self.transfer.is_none() && size >= TYPICAL_SIZE {
            // Until now, all of the transfer was unexpected.
            self.transfer = Some(scale(transfer, TYPICAL_SIZE, size));
            self.slowdown = 1.0;
        }
        if let Some(expected) = self.expected(size) {
            let actual = latency.saturating_add(transfer);
            let ratio = actual.div_duration_f64(expected.max(Duration::from_millis(1)));
            if ratio.is_finite() {
                self.slowdown = self.slowdown.max(ratio);
            }
        }
    }

    fn succeeded(
        &mut self,
        now: Instant,
        mut latency: Duration,
        size: u64,
        transfer: Option<Duration>,
    ) {
        if size < TYPICAL_SIZE
            && let Some(transfer) = transfer
        {
            // Too small to tell the throughput, but if it took long nevertheless,
            // that must not go unnoticed.
            latency = latency.saturating_add(transfer.saturating_sub(self.expected_transfer(size)));
        }
        if take(&mut self.outdated) {
            self.latency = None;
            // A small file cannot replace the throughput, which is therefore
            // trusted less each time. Otherwise, a source that has become faster
            // might never get a larger file again.
            self.transfer = self
                .transfer
                .filter(|_| size < TYPICAL_SIZE || transfer.is_none())
                .map(|old| old / 2);
        }
        let average =
            |old: Option<Duration>, new| Some(old.map_or(new, |old| old.saturating_add(new) / 2));
        self.latency = average(self.latency, latency);
        if size >= TYPICAL_SIZE
            && let Some(transfer) = transfer
        {
            self.transfer = average(self.transfer, scale(transfer, TYPICAL_SIZE, size));
        }
        self.slowdown = 1.0;
        self.due = now + REFRESH_INTERVAL;
        self.failure = None;
        self.mirror_not_found = 0;
    }

    /// Returns the backoff before this failure, which is zero for the first after
    /// a success. A request sent before the last failure tells nothing new, so
    /// parallel ones count only once.
    fn failed(&mut self, now: Instant, started: Instant) -> Duration {
        let (previous, backoff) = match &self.failure {
            Some(failure) if started <= failure.at => return failure.backoff,
            Some(failure) => {
                let max = if failure.passed_test {
                    MAX_CLIENT_BACKOFF
                } else {
                    MAX_BACKOFF.max(failure.backoff)
                };
                (failure.backoff, (failure.backoff * 2).min(max))
            }
            None => (Duration::ZERO, MIN_BACKOFF),
        };
        self.failure = Some(Failure {
            at: now,
            backoff,
            passed_test: false,
        });
        self.due = now + backoff;
        previous
    }
}

/// Converts the time for `from` bytes to that for `to` bytes.
fn scale(time: Duration, to: u64, from: u64) -> Duration {
    Duration::try_from_secs_f64(time.as_secs_f64() * to as f64 / from as f64)
        .unwrap_or(Duration::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);
    const KIB: u64 = 1024;

    fn measured(latency: Duration, size: u64, transfer: Duration) -> Stats {
        let now = Instant::now();
        let mut stats = Stats::new(now);
        stats.succeeded(now, latency, size, Some(transfer));
        stats
    }

    fn expected(stats: &Stats, size: u64) -> Duration {
        match stats.rank(Instant::now(), size) {
            Rank::Working(time) => time,
            rank => panic!("{rank:?}"),
        }
    }

    #[test]
    fn expected_time_depends_on_size() {
        let near = measured(10 * MS, 640 * KIB, 1000 * MS);
        assert_eq!(expected(&near, 0), 10 * MS);
        assert_eq!(expected(&near, 128 * KIB), 210 * MS);
        assert!(expected(&near, u64::MAX) > 1_000_000 * MS);
        let far = measured(100 * MS, 640 * KIB, 10 * MS);
        assert!(expected(&near, 32 * KIB) < expected(&far, 32 * KIB));
        assert!(expected(&near, 128 * KIB) > expected(&far, 128 * KIB));
    }

    #[test]
    fn small_bodies_do_not_affect_throughput() {
        let mut stats = measured(10 * MS, 64 * KIB, 640 * MS);
        // As fast as expected, and faster.
        stats.succeeded(Instant::now(), 10 * MS, KIB, Some(10 * MS));
        stats.succeeded(Instant::now(), 10 * MS, KIB, Some(MS));
        assert_eq!(expected(&stats, 64 * KIB), 650 * MS);
        // One that is slow does count, but not as low throughput.
        stats.succeeded(Instant::now(), 10 * MS, KIB, Some(110 * MS));
        assert_eq!(expected(&stats, 64 * KIB), 700 * MS);
    }

    #[test]
    fn slow_transfers_count_while_in_progress() {
        let mut stats = measured(10 * MS, 64 * KIB, 100 * MS);
        stats.progressed(10 * MS, 32 * KIB, 50 * MS);
        assert_eq!(expected(&stats, 0), 10 * MS);
        stats.progressed(10 * MS, 32 * KIB, 590 * MS);
        assert_eq!(expected(&stats, 0), 100 * MS);
        assert_eq!(expected(&stats, 64 * KIB), 1100 * MS);
        stats.succeeded(Instant::now(), 10 * MS, 64 * KIB, Some(100 * MS));
        assert_eq!(expected(&stats, 0), 10 * MS);
    }

    #[test]
    fn zero_expected_duration_does_not_pin_slowdown() {
        let mut stats = measured(Duration::ZERO, 0, Duration::ZERO);
        stats.progressed(Duration::ZERO, 1024, 5 * MS);
        assert!(stats.slowdown.is_finite());
        assert_ne!(expected(&stats, 1024), Duration::MAX);
    }

    #[test]
    fn slightly_slow_large_transfer_hardly_affects_small_files() {
        let mut stats = measured(20 * MS, 10240 * KIB, 1000 * MS);
        stats.progressed(20 * MS, 200 * 1024 * KIB, 25_000 * MS);
        assert!(expected(&stats, 4 * KIB) < 30 * MS);
    }

    #[test]
    fn first_throughput_comes_from_a_transfer_in_progress() {
        let mut stats = measured(10 * MS, 0, Duration::ZERO);
        stats.progressed(10 * MS, 32 * KIB, 50 * MS);
        stats.progressed(10 * MS, 64 * KIB, 100 * MS);
        assert_eq!(expected(&stats, 0), 10 * MS);
        assert_eq!(expected(&stats, 128 * KIB), 210 * MS);
    }

    #[test]
    fn slow_source_is_measured_again_with_a_small_file() {
        let mut stats = measured(10 * MS, 64 * KIB, 6400 * MS);
        let later = Instant::now() + REFRESH_INTERVAL;
        assert_eq!(stats.rank(later, KIB), Rank::Due);
        let expected = Duration::from_millis(1_024_010);
        assert_eq!(stats.rank(later, 10240 * KIB), Rank::Working(expected));

        // The small file must not make it look fast for large ones.
        stats.picked(later);
        stats.succeeded(later, 10 * MS, KIB, Some(100 * MS));
        let expected = Duration::from_millis(512_010);
        assert_eq!(stats.rank(later, 10240 * KIB), Rank::Working(expected));
    }

    #[test]
    fn slow_first_transfer_attracts_no_large_files() {
        let now = Instant::now();
        let mut stats = Stats::new(now);
        stats.picked(now);
        stats.progressed(10 * MS, 64 * KIB, 6400 * MS);
        assert_ne!(stats.rank(now + REFRESH_INTERVAL, 10240 * KIB), Rank::Due);
    }

    #[test]
    fn one_request_at_a_time_tries_a_source_that_is_due() {
        let now = Instant::now();
        let mut stats = Stats::new(now);
        assert_eq!(stats.rank(now, 0), Rank::Due);
        stats.picked(now);
        assert_eq!(stats.rank(now, 0), Rank::Working(Duration::MAX));
        stats.succeeded(now, 900 * MS, 0, Some(Duration::ZERO));

        // Old measurements stay until there is a new one, which replaces them.
        let later = now + REFRESH_INTERVAL;
        assert_eq!(stats.rank(later, 0), Rank::Due);
        stats.picked(later);
        assert_eq!(stats.rank(later, 0), Rank::Working(900 * MS));
        stats.succeeded(later, 10 * MS, 0, Some(Duration::ZERO));
        assert_eq!(stats.rank(later, 0), Rank::Working(10 * MS));
    }

    #[test]
    fn backs_off_until_success() {
        let mut now = Instant::now();
        let mut stats = Stats::new(now);
        assert_eq!(stats.failed(now, now - MS), Duration::ZERO);
        assert_eq!(stats.rank(now, 0), Rank::Failing);
        // Another request from the same time does not count.
        assert_eq!(stats.failed(now + MS, now - MS), MIN_BACKOFF);

        for backoff in [5, 10, 20, 40, 80, 160, 300, 300] {
            let backoff = Duration::from_secs(backoff);
            assert_eq!(stats.due, now + backoff);
            now = stats.due;
            assert_eq!(stats.rank(now, 0), Rank::Recovering);
            stats.picked(now);
            assert_eq!(stats.rank(now, 0), Rank::Failing);
            assert_eq!(stats.failed(now, now), backoff);
        }
        stats.succeeded(now, MS, 0, Some(Duration::ZERO));
        assert_eq!(stats.rank(now, 0), Rank::Working(MS));
        assert_eq!(stats.failed(now, now), Duration::ZERO);
    }

    #[test]
    fn passing_a_test_does_not_shorten_the_backoff() {
        let now = Instant::now();
        let mut stats = Stats::new(now);
        stats.failed(now, now);
        let now = now + MIN_BACKOFF;
        assert_eq!(stats.rank(now, 0), Rank::Recovering);
        stats.failure.as_mut().unwrap().passed_test = true;
        assert_eq!(stats.rank(now, 0), Rank::Due);

        // A client got a wrong file, for example.
        stats.failed(now, now);
        assert_eq!(stats.rank(now + MIN_BACKOFF, 0), Rank::Failing);
        assert_eq!(stats.rank(now + 2 * MIN_BACKOFF, 0), Rank::Recovering);
    }

    #[test]
    fn failing_clients_despite_tests_is_worse() {
        let mut now = Instant::now();
        let mut stats = Stats::new(now);
        stats.failed(now, now);
        for _ in 0..12 {
            now = stats.due;
            stats.failure.as_mut().unwrap().passed_test = true;
            stats.failed(now, now);
        }
        assert_eq!(stats.due, now + MAX_CLIENT_BACKOFF);
        // Failing a test does not make up for it.
        now = stats.due;
        stats.failed(now, now);
        assert_eq!(stats.due, now + MAX_CLIENT_BACKOFF);
    }

    #[test]
    fn cancelled_trials_do_not_undo_what_others_found_out() {
        let now = Instant::now();
        let mut stats = Stats::new(now);
        let due = stats.picked(now).unwrap();
        stats.cancel_trial(now, due);
        assert_eq!(stats.rank(now, 0), Rank::Due);

        let due = stats.picked(now).unwrap();
        stats.failed(now, now);
        stats.cancel_trial(now, due);
        assert_eq!(stats.rank(now, 0), Rank::Failing);

        // Another trial may have begun if this one took very long.
        let mut stats = Stats::new(now);
        let due = stats.picked(now).unwrap();
        stats.picked(due).unwrap();
        stats.cancel_trial(due, due);
        assert_eq!(stats.rank(due, 0), Rank::Working(Duration::MAX));
    }

    #[test]
    fn only_one_of_two_simultaneous_requests_gets_the_trial() {
        let config = SourceConfig {
            url: "http://host".into(),
            max_requests: NonZeroU16::MIN,
        };
        let source = Arc::new(Source::new(&config, false, &reqwest::Client::new()).unwrap());
        source.failed(Instant::now(), &std::io::Error::other("failed"));
        source.stats().due = Instant::now();

        // Both choose the source before either starts a trial.
        let rank = || source.rank(Size::Exactly(0)).unwrap();
        assert_eq!([rank(), rank()], [Rank::Recovering; 2]);
        let first = source.start_trial();
        let second = source.start_trial();
        assert!(first.is_some());
        assert!(second.is_none());

        drop(second);
        assert_eq!(rank(), Rank::Failing);
        drop(first);
        assert_eq!(rank(), Rank::Recovering);
        assert!(source.start_trial().is_some());
    }

    #[test]
    fn source_urls() {
        let http = reqwest::Client::new();
        for (url, valid) in [
            ("https://host/repo/", true),
            ("ftp://host/repo", false),
            ("http://host/repo?a", false),
            ("http://host/repo#a", false),
            ("http://user@host/repo", false),
            ("http://:password@host/repo", false),
        ] {
            let config = SourceConfig {
                url: url.into(),
                max_requests: NonZeroU16::MIN,
            };
            assert_eq!(Source::new(&config, true, &http).is_ok(), valid, "{url}");
        }
    }

    #[tokio::test]
    async fn probed_by_a_single_task() {
        let http = reqwest::Client::new();
        let config = SourceConfig {
            url: "http://127.0.0.1:1".into(),
            max_requests: NonZeroU16::MIN,
        };
        let source = Arc::new(Source::new(&config, true, &http).unwrap());
        for _ in 0..3 {
            let error = std::io::Error::other("refused");
            source.unreachable(Instant::now(), &error);
            tokio::time::sleep(MS).await;
            assert!(source.is_down());
            assert_eq!(source.down.receiver_count(), 1);
        }
    }
}
