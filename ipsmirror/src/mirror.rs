// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Fetches what is missing in the store, or may be outdated
//!
//! Everything is fetched by tasks of its own, which carry on if the requests
//! that started them are cancelled. What they store goes through [`Store`],
//! which refuses it if the repository was removed or changed meanwhile.

use std::collections::{BTreeMap, HashMap};
use std::future::pending;
use std::mem::take;
use std::panic::resume_unwind;
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, SystemTime};

use anyhow::{Context, bail, ensure};
use axum::http::{HeaderValue, StatusCode};
use futures_util::{StreamExt, TryStreamExt, stream};
use ips_catalog::Package;
use ipsmirror_fetch::{
    Client, Error as FetchError, Fetch, Priority, Request, Response, Size, SourceConfig, Upstream,
    parse_source_url,
};
use ipsmirror_store::{
    Budget, Error as StoreError, FileWriter, Rejection, Repo, RepoName, Repos, Sources, Store,
    WantedFile,
};
use tokio::sync::{Semaphore, watch};
use tokio::task::{JoinHandle, spawn_blocking};
use tokio::time::{Instant, timeout_at};
use tokio_util::task::AbortOnDropHandle;

use crate::config::Config;
use crate::download::{Attempt, judge, receive};

pub const ATTRS: &str = "catalog.attrs";

/// Limits what is received for a catalog with all its files. The files of a repo
/// with 837 package versions add up to 0.95 MB, so this is for almost a million.
const MAX_CATALOG: u64 = if cfg!(test) { MIB } else { 1024 * MIB };
const MAX_MANIFEST: u64 = 64 * MIB;
/// Search results are kept in memory.
const MAX_SEARCH: u64 = 16 * MIB;
const MIB: u64 = 1024 * 1024;

/// All repositories with their sources, which can only be changed through this
/// while the server runs.
pub struct Mirror {
    store: Arc<Store>,
    config: Arc<Config>,
    /// `None` with the `offline` setting.
    client: Option<Client>,
    /// Has a permit for each search that clients may still start.
    pub(crate) searches: Arc<Semaphore>,
    table: Mutex<Table>,
}

pub type LiveRepos = BTreeMap<RepoName, Arc<LiveRepo>>;

/// The repositories as they were after a change of the database.
#[derive(Default)]
struct Table {
    repos: Arc<LiveRepos>,
    /// A task of each repository that fetches missing manifests. It ends when
    /// the repository is removed or gets other sources.
    fetchers: HashMap<RepoName, AbortOnDropHandle<()>>,
    /// See [`Repos::number`].
    number: u64,
}

impl Mirror {
    /// Also starts fetching missing manifests.
    pub async fn new(store: Arc<Store>, config: Config) -> anyhow::Result<Self> {
        let client = (!config.offline).then(|| Client::new(config.max_requests));
        let mirror = Self {
            store: store.clone(),
            client: client.transpose()?,
            searches: Arc::new(Semaphore::new(config.max_searches.get().into())),
            config: Arc::new(config),
            table: Mutex::default(),
        };
        let repos = blocking(move || store.db().repos()).await?;
        mirror.publish(repos);
        Ok(mirror)
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    /// The repositories to route requests to.
    pub fn repos(&self) -> Arc<LiveRepos> {
        lock(&self.table).repos.clone()
    }

    /// Adds a repository, and starts fetching its catalog.
    pub async fn add_repo(
        self: &Arc<Self>,
        name: &RepoName,
        sources: Sources,
    ) -> anyhow::Result<()> {
        let sources = valid(sources)?;
        tracing::info!(%name, ?sources, "adding repository");
        self.change(name, move |store, name| store.add_repo(name, &sources))
            .await
    }

    /// Replaces the sources of a repository, and checks for a new catalog.
    pub async fn set_sources(
        self: &Arc<Self>,
        name: &RepoName,
        sources: Sources,
    ) -> anyhow::Result<()> {
        let sources = valid(sources)?;
        tracing::info!(%name, ?sources, "changing repository");
        self.change(name, move |store, name| store.set_sources(name, &sources))
            .await
    }

    pub async fn remove_repo(self: &Arc<Self>, name: &RepoName) -> anyhow::Result<()> {
        tracing::info!(%name, "removing repository");
        self.change(name, |store, name| store.remove_repo(name))
            .await
    }

    /// Changes a repository in the store, and then here. This is completed even
    /// if the caller is cancelled, as the two would differ otherwise.
    async fn change(
        self: &Arc<Self>,
        name: &RepoName,
        change: impl FnOnce(&Store, &RepoName) -> Result<Repos, StoreError> + Send + 'static,
    ) -> anyhow::Result<()> {
        let (mirror, name) = (self.clone(), name.clone());
        let task = tokio::spawn(async move {
            let (store, changed) = (mirror.store.clone(), name.clone());
            mirror.publish(blocking(move || change(&store, &changed)).await?);
            // In the background, as the source may not be reachable.
            if let Some(live) = mirror.repos().get(&name)
                && !live.is_main_down()
            {
                live.check_catalog(true);
            }
            Ok(())
        });
        join(task).await
    }

    /// Brings the table in line with the database, unless a later change already
    /// did. Repositories that have not changed keep their state.
    fn publish(&self, repos: Repos) {
        let mut table = lock(&self.table);
        if table.number > repos.number {
            return;
        }
        let mut old = take(&mut *table);
        let mut live_repos = LiveRepos::new();
        for (name, repo) in repos.by_name {
            let kept = old.repos.get(&name).filter(|live| live.repo == repo);
            let (live, fetcher) = match kept.cloned().zip(old.fetchers.remove(&name)) {
                Some(kept) => kept,
                None => {
                    let live = Arc::new(self.new_live(repo));
                    let checks = live.catalog_checked.subscribe();
                    let fetcher = tokio::spawn(fetch_manifests(Arc::downgrade(&live), checks));
                    (live, AbortOnDropHandle::new(fetcher))
                }
            };
            table.fetchers.insert(name.clone(), fetcher);
            live_repos.insert(name, live);
        }
        table.repos = Arc::new(live_repos);
        table.number = repos.number;
    }

    fn new_live(&self, repo: Repo) -> LiveRepo {
        let config = |url: &String| SourceConfig {
            url: url.clone(),
            max_requests: self.config.max_requests_per_source,
        };
        // They were valid when they were stored, maybe by an older version.
        let report = |error: &_| tracing::error!(repo = %repo.name(), %error, "cannot use source");
        let mirrors = repo.sources().mirrors.iter();
        let mirrors: Vec<_> = mirrors
            .filter(|url| parse_source_url(url).inspect_err(report).is_ok())
            .map(config)
            .collect();
        let upstream = self.client.as_ref().and_then(|client| {
            Upstream::new(client.clone(), &config(&repo.sources().main), &mirrors)
                .inspect_err(report)
                .ok()
        });
        LiveRepo {
            store: self.store.clone(),
            config: self.config.clone(),
            repo,
            upstream,
            tasks: Mutex::default(),
            last_check: Mutex::default(),
            catalog_checked: watch::Sender::new(()),
        }
    }

    /// Checks for a new catalog regardless of the cooldown, and waits for the
    /// result. Joins a check that is already in progress.
    pub async fn refresh(&self, name: &RepoName) -> anyhow::Result<()> {
        let live = self.repos().get(name).cloned();
        let live = live.ok_or_else(|| StoreError::UnknownRepo(name.clone()))?;
        ensure!(!self.config.offline, "the `offline` setting is on");
        parse_source_url(&live.repo.sources().main).context("cannot use the main source")?;
        ensure!(
            live.want_main(),
            "main source {} is down, and will be checked again: retry in a minute",
            live.repo.sources().main
        );
        let mut check = live.check_catalog(true);
        // Only fails if the server is stopping.
        let outcome = check.outcome.wait_for(Option::is_some).await?.clone();
        match outcome {
            Some(Outcome::Failed(error) | Outcome::NeedsAdmin(error)) => bail!(error),
            Some(Outcome::Ok(_)) | None => Ok(()),
        }
    }
}

/// Checks sources, and returns them in their normal form.
fn valid(sources: Sources) -> anyhow::Result<Sources> {
    let mirrors = sources.mirrors.iter().map(|url| parse_source_url(url));
    let sources = Sources {
        main: parse_source_url(&sources.main)?,
        mirrors: mirrors.collect::<Result<_, _>>()?,
    };
    ensure!(
        !sources.mirrors.contains(&sources.main),
        "{} is both the main source and a mirror",
        sources.main
    );
    Ok(sources)
}

/// Fetches missing manifests now and after each successful check of the catalog.
/// Does not keep the repository, and thus the store, while waiting for one.
async fn fetch_manifests(repo: Weak<LiveRepo>, mut checks: watch::Receiver<()>) {
    while let Some(repo) = repo.upgrade() {
        repo.fetch_missing_manifests().await;
        drop(repo);
        if checks.changed().await.is_err() {
            return;
        }
    }
}

/// What is known and going on about a repository while it has the same sources.
pub struct LiveRepo {
    pub(crate) store: Arc<Store>,
    config: Arc<Config>,
    pub(crate) repo: Repo,
    /// `None` if no source may be contacted, or the URL of the main one is invalid.
    upstream: Option<Upstream>,
    /// What clients wait for. Each has a task, which removes it at the end.
    tasks: Mutex<HashMap<Item, watch::Receiver<Progress>>>,
    last_check: Mutex<Option<Check>>,
    /// Tells [`fetch_manifests`] to look for missing ones.
    catalog_checked: watch::Sender<()>,
}

/// Something to fetch for clients.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Item {
    Manifest(Package),
    /// Requests only share a download while the manifests say the same about it.
    File(Arc<WantedFile>),
}

/// How far a task has got with an [`Item`].
#[derive(Clone)]
pub enum Progress {
    /// No source has answered yet.
    Waiting,
    /// Only used for files.
    Receiving(Attempt),
    Stored,
    /// It is not part of the repository, or the main source refused it.
    Refused,
    Failed,
}

/// A check for a new catalog, in progress as long as `outcome` is not closed.
#[derive(Clone)]
struct Check {
    started: Instant,
    outcome: watch::Receiver<Option<Outcome>>,
}

/// The outcome of a check. Errors are the text of one with its causes.
#[derive(Clone)]
enum Outcome {
    /// The `Last-Modified` time of the catalog that is now stored, to ask for
    /// later changes.
    Ok(Option<SystemTime>),
    Failed(String),
    /// Trying again is of no use before an admin has changed the sources.
    NeedsAdmin(String),
}

/// A response that is not stored.
pub struct Fetched {
    pub status: StatusCode,
    pub content_type: Option<HeaderValue>,
    pub content: Vec<u8>,
}

/// Fetching items for clients
impl LiveRepo {
    /// Starts fetching something that is not stored, or joins those who already
    /// wait for it. The channel is closed after the last change.
    pub fn fetch(self: &Arc<Self>, item: Item) -> watch::Receiver<Progress> {
        let mut tasks = lock(&self.tasks);
        if let Some(progress) = tasks.get(&item) {
            return progress.clone();
        }
        let (sender, receiver) = watch::channel(Progress::Waiting);
        tasks.insert(item.clone(), receiver.clone());
        drop(tasks);
        let repo = self.clone();
        tokio::spawn(async move {
            let outcome = repo.fetch_item(&item, &sender).await;
            // First, so that a client that tries again at once does not get the
            // same outcome.
            lock(&repo.tasks).remove(&item);
            sender.send_replace(outcome);
        });
        receiver
    }

    async fn fetch_item(
        self: &Arc<Self>,
        item: &Item,
        progress: &watch::Sender<Progress>,
    ) -> Progress {
        let result = match item {
            Item::Manifest(package) => self.fetch_manifest(package, Priority::Client).await,
            Item::File(wanted) => self.download(wanted, progress).await,
        };
        match result {
            Ok(()) => Progress::Stored,
            Err(error) if is_refusal(&error) => Progress::Refused,
            Err(error) => {
                // This is expected for each request while the sources are down.
                if !matches!(error.downcast_ref(), Some(FetchError::NoSource(_))) {
                    let error = format_args!("{error:#}");
                    tracing::warn!(repo = %self.repo.name(), %error, "cannot fetch for client");
                }
                Progress::Failed
            }
        }
    }

    /// Runs a query at the main source.
    pub async fn search(&self, query: String) -> Result<Fetched, FetchError> {
        let size = Size::AtMost(MAX_SEARCH);
        let mut fetch = self.request(Request::Search(query), Priority::Client, size)?;
        let mut response = fetch.next_response().await?;
        loop {
            let error = match read(&mut response).await {
                Ok(content) => {
                    return Ok(Fetched {
                        status: response.status(),
                        content_type: response.content_type().cloned(),
                        content,
                    });
                }
                Err(error) => error,
            };
            response = match fetch.next_response().await {
                Err(FetchError::NoSource(_)) => return Err(error),
                result => result?,
            };
        }
    }

    pub(crate) fn request(
        &self,
        request: Request,
        priority: Priority,
        size: Size,
    ) -> Result<Fetch, FetchError> {
        match &self.upstream {
            Some(upstream) => Ok(upstream.fetch(request, priority, size)),
            None => Err(FetchError::NoSource(request.to_string())),
        }
    }

    /// Calls a function that blocks, normally in the store.
    pub(crate) async fn blocking<T: Send + 'static>(
        self: &Arc<Self>,
        f: impl FnOnce(&Self) -> T + Send + 'static,
    ) -> T {
        let repo = self.clone();
        blocking(move || f(&repo)).await
    }
}

fn is_refusal(error: &anyhow::Error) -> bool {
    error
        .downcast_ref()
        .is_some_and(|error: &FetchError| error.is_refusal())
        || matches!(error.downcast_ref(), Some(StoreError::UnknownRepo(_)))
}

/// Catalogs
impl LiveRepo {
    /// Checks for a new catalog if the last check was long enough ago, and waits
    /// for the result for a limited time.
    ///
    /// The time counts from the start of the check, so that a source that does
    /// not respond delays clients only once.
    pub async fn refresh_if_due(self: &Arc<Self>) -> Result<(), StoreError> {
        if !self.want_main() {
            return Ok(());
        }
        let check = self.check_catalog(false);
        let is_old = check.outcome.borrow().is_some();
        let may_repair = match self.wait_for(check.clone()).await {
            Some(Outcome::Ok(_)) => true,
            // There was a catalog when it failed, as the check would not have
            // been kept otherwise.
            Some(Outcome::Failed(_)) => is_old,
            Some(Outcome::NeedsAdmin(_)) | None => false,
        };
        if may_repair && !self.blocking(Self::has_catalog).await? {
            // It was damaged since, and only another check can replace it.
            let is_same = |last: &mut Check| last.outcome.same_channel(&check.outcome);
            lock(&self.last_check).take_if(is_same);
            self.wait_for(self.check_catalog(false)).await;
        }
        Ok(())
    }

    /// Returns the outcome if it is known in time.
    async fn wait_for(&self, mut check: Check) -> Option<Outcome> {
        let deadline = check.started + Duration::from_secs(self.config.refresh_timeout.into());
        let outcome = timeout_at(deadline, check.outcome.wait_for(Option::is_some)).await;
        outcome.ok()?.ok()?.clone()
    }

    fn is_main_down(&self) -> bool {
        self.upstream.as_ref().is_none_or(Upstream::is_main_down)
    }

    /// Like [`Upstream::want_main`].
    fn want_main(&self) -> bool {
        self.upstream.as_ref().is_some_and(Upstream::want_main)
    }

    /// Returns the check that is in progress, or a new one. Unless forced, the
    /// last one also counts until the cooldown is over, and the new one only
    /// asks for changes. A forced one also repairs the stored catalog.
    ///
    /// Without a stored catalog, there is no cooldown after a failure, except
    /// for one that only an admin can resolve.
    fn check_catalog(self: &Arc<Self>, force: bool) -> Check {
        let mut last_check = lock(&self.last_check);
        let mut since = None;
        if let Some(last) = &*last_check {
            let is_running = last.outcome.has_changed().is_ok();
            let cooldown = Duration::from_secs(self.config.refresh_cooldown.into());
            if is_running || !force && last.started.elapsed() < cooldown {
                return last.clone();
            }
            // Without a former success, these sources may never have had the
            // stored catalog. The time would then mean nothing to them.
            if !force && let Some(Outcome::Ok(last_modified)) = &*last.outcome.borrow() {
                since = *last_modified;
            }
        }
        let (sender, outcome) = watch::channel(None);
        let check = Check {
            started: Instant::now(),
            outcome,
        };
        *last_check = Some(check.clone());
        drop(last_check);

        let repo = self.clone();
        tokio::spawn(async move {
            let outcome = match repo.update_catalog(since, force).await {
                Ok(last_modified) => Outcome::Ok(last_modified),
                Err(error)
                    if matches!(
                        error.downcast_ref(),
                        Some(StoreError::Rejected(Rejection::SeveralPublishers(..)))
                    ) =>
                {
                    Outcome::NeedsAdmin(format!("{error:#}"))
                }
                Err(error) => Outcome::Failed(format!("{error:#}")),
            };
            repo.record_check(&outcome).await;
            match &outcome {
                Outcome::Ok(_) => {
                    repo.catalog_checked.send_replace(());
                }
                Outcome::Failed(_) => {
                    if let Ok(false) = repo.blocking(Self::has_catalog).await {
                        // There is nothing to serve during a cooldown.
                        *lock(&repo.last_check) = None;
                    }
                }
                Outcome::NeedsAdmin(_) => {}
            }
            sender.send_replace(Some(outcome));
        });
        check
    }

    async fn record_check(self: &Arc<Self>, outcome: &Outcome) {
        let error = match outcome {
            Outcome::Ok(_) => None,
            Outcome::Failed(error) | Outcome::NeedsAdmin(error) => {
                tracing::warn!(repo = %self.repo.name(), error, "cannot refresh catalog");
                Some(error.clone())
            }
        };
        let recorded = self.blocking(move |live| {
            let result = match &error {
                Some(error) => Err(error.as_str()),
                None => Ok(()),
            };
            live.store.db().record_refresh(&live.repo, result)
        });
        match recorded.await {
            Ok(()) | Err(StoreError::RepoChanged(_)) => {}
            Err(error) => {
                let error = ips_types::WithCauses(&error);
                tracing::error!(repo = %self.repo.name(), %error, "cannot save refresh state");
            }
        }
    }

    /// Fetches the catalog if it has changed, or in any case if forced.
    #[tracing::instrument(skip_all, fields(repo = %self.repo.name()))]
    async fn update_catalog(
        self: &Arc<Self>,
        since: Option<SystemTime>,
        force: bool,
    ) -> anyhow::Result<Option<SystemTime>> {
        let has_catalog = self.blocking(Self::has_catalog).await?;
        let size = Size::AtMost(MAX_CATALOG);
        let budget = Budget::new(MAX_CATALOG);
        let mut fetch = self.request(Request::CatalogAttrs, Priority::Client, size)?;
        let response = match since.filter(|_| has_catalog) {
            Some(since) => match fetch.next_if_modified(since).await? {
                Some(response) => response,
                None => return Ok(Some(since)),
            },
            None => fetch.next_response().await?,
        };
        let (response, attrs) = self.save(&mut fetch, response, &budget).await?;
        let last_modified = response.last_modified();
        let new = self.blocking(move |live| {
            let new = live.store.new_catalog(live.repo.name(), attrs, force);
            judge(response, new)
        });
        let Some(mut catalog) = new.await? else {
            return Ok(last_modified);
        };

        let names: Vec<_> = catalog.missing().cloned().collect();
        let downloads = stream::iter(names)
            .map(|name| async {
                let request = Request::Catalog(name.clone());
                let mut fetch = self.request(request, Priority::Client, size)?;
                let response = fetch.next_response().await?;
                let (response, file) = self.save(&mut fetch, response, &budget).await?;
                // There can be hundreds, too many to keep them all open.
                let staged = self.blocking(move |_| file.stage()).await?;
                anyhow::Ok((name, response, staged))
            })
            .buffer_unordered(self.parallel_requests());
        let files: Vec<_> = downloads.try_collect().await?;
        // Only now, as downloads would time out if not polled meanwhile.
        let stored = self.blocking(move |live| {
            for (name, response, file) in files {
                judge(response, catalog.add_staged(&name, file))?;
            }
            live.store.put_catalog(&live.repo, catalog)
        });
        stored.await?;
        tracing::info!(repo = %self.repo.name(), "catalog updated");
        Ok(last_modified)
    }

    fn has_catalog(&self) -> Result<bool, StoreError> {
        let attrs = self.store.find_catalog_file(self.repo.name(), ATTRS)?;
        Ok(attrs.is_some())
    }

    fn parallel_requests(&self) -> usize {
        self.config.max_requests_per_source.get().into()
    }
}

/// Manifests
impl LiveRepo {
    /// Each is tried once. After an outage or other failures, the next
    /// successful check of the catalog leads to another attempt.
    async fn fetch_missing_manifests(self: &Arc<Self>) {
        if self.is_main_down() {
            return;
        }
        let missing = self.blocking(|live| live.store.db().missing_manifests(live.repo.name()));
        let missing = match missing.await {
            Ok(missing) => missing,
            Err(error) => {
                let error = ips_types::WithCauses(&error);
                tracing::warn!(repo = %self.repo.name(), %error, "cannot list missing manifests");
                return;
            }
        };
        let count = missing.len();
        let results = stream::iter(missing)
            .map(|package| async move { self.fetch_manifest(&package, Priority::Background).await })
            .buffer_unordered(self.parallel_requests());
        let mut results = pin!(results);
        let (mut failures, mut last_error) = (0, None);
        while let Some(result) = results.next().await {
            let Err(error) = result else {
                continue;
            };
            // Local problems, or a change of the repo, concern all of them.
            let is_local = !error.is::<FetchError>()
                && !matches!(error.downcast_ref(), Some(StoreError::Rejected(_)));
            failures += 1;
            last_error = Some(error);
            if is_local || self.is_main_down() {
                break;
            }
        }
        if let Some(error) = last_error {
            let error = format_args!("{error:#}");
            tracing::warn!(repo = %self.repo.name(), count, failures, %error, "cannot fetch all manifests");
        } else if count > 0 {
            tracing::info!(repo = %self.repo.name(), count, "fetched manifests");
        }
    }

    /// Clients and the background task may both fetch the same manifest. It is
    /// enough if one of them succeeds.
    async fn fetch_manifest(
        self: &Arc<Self>,
        package: &Package,
        priority: Priority,
    ) -> anyhow::Result<()> {
        if self.has_manifest(package).await? {
            return Ok(());
        }
        match self.request_manifest(package, priority).await {
            Err(_) if self.has_manifest(package).await? => Ok(()),
            result => result,
        }
    }

    async fn has_manifest(self: &Arc<Self>, package: &Package) -> Result<bool, StoreError> {
        let fmri = package.fmri.clone();
        let find = move |live: &Self| live.store.find_manifest(live.repo.name(), &fmri);
        Ok(self.blocking(find).await?.is_some())
    }

    #[tracing::instrument(skip_all, fields(repo = %self.repo.name(), fmri = %package.fmri))]
    async fn request_manifest(
        self: &Arc<Self>,
        package: &Package,
        priority: Priority,
    ) -> anyhow::Result<()> {
        let request = Request::Manifest(package.fmri.clone());
        let mut fetch = self.request(request, priority, Size::AtMost(MAX_MANIFEST))?;
        let response = fetch.next_response().await?;
        let budget = Budget::new(MAX_MANIFEST);
        let (response, manifest) = self.save(&mut fetch, response, &budget).await?;
        let package = package.clone();
        let stored = self.blocking(move |live| {
            let stored = live.store.put_manifest(&live.repo, &package, manifest);
            judge(response, stored)
        });
        Ok(stored.await?)
    }

    /// Saves metadata in a temporary file, and asks again if the response breaks
    /// off. The returned response still needs a verdict on the content.
    async fn save(
        self: &Arc<Self>,
        fetch: &mut Fetch,
        mut response: Response,
        budget: &Budget,
    ) -> anyhow::Result<(Response, FileWriter)> {
        loop {
            let budget = budget.clone();
            let writer = self.blocking(move |live| live.store.new_file(&budget));
            let error = match receive(&mut response, writer.await?, |_| ()).await? {
                Ok(mut writer) => {
                    writer.last_modified = response.last_modified();
                    return Ok((response, writer));
                }
                Err(error) => error,
            };
            response = match fetch.next_response().await {
                Err(FetchError::NoSource(_)) => return Err(error.into()),
                result => result?,
            };
        }
    }
}

async fn read(response: &mut Response) -> Result<Vec<u8>, FetchError> {
    let mut content = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        content.extend_from_slice(&chunk);
    }
    Ok(content)
}

/// Runs a function on a thread for blocking calls. It is not cancelled.
pub async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    join(spawn_blocking(f)).await
}

async fn join<T>(task: JoinHandle<T>) -> T {
    match task.await {
        Ok(value) => value,
        Err(error) => match error.try_into_panic() {
            // Only in tests, as a panic otherwise ends the process.
            Ok(panic) => resume_unwind(panic),
            // The runtime is shutting down, and drops the caller next.
            Err(_) => pending().await,
        },
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().expect("no panics while locked")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn late_changes_do_not_undo_newer_ones() {
        let state = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(state.path(), true).unwrap());
        let config = "listen = \"[::1]:0\"\nstate_dir = \"\"\noffline = true\n";
        let mirror = Arc::new(
            Mirror::new(store.clone(), toml::from_str(config).unwrap())
                .await
                .unwrap(),
        );
        let name = "a".parse().unwrap();
        let sources = Sources {
            main: "http://main".to_owned(),
            mirrors: Default::default(),
        };
        let before = store.db().repos().unwrap();
        mirror.add_repo(&name, sources).await.unwrap();
        let present = store.db().repos().unwrap();
        mirror.publish(before);
        assert!(mirror.repos().contains_key(&name));
        mirror.remove_repo(&name).await.unwrap();
        mirror.publish(present);
        assert!(mirror.repos().is_empty());
    }
}
