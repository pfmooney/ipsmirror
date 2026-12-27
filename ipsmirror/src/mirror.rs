// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Fetches what is missing in the store, or may be outdated
//!
//! Everything is fetched by tasks of its own, which carry on if the requests
//! that started them are cancelled. What they store goes through [`Store`],
//! which refuses it if the repository was removed or changed meanwhile.

use std::collections::HashMap;
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, SystemTime};

use anyhow::ensure;
use axum::http::{HeaderValue, StatusCode};
use futures_util::{StreamExt, TryStreamExt, stream};
use ips_catalog::Package;
use ips_types::ContentHash;
use ipsmirror_fetch::{
    Client, Error as FetchError, Fetch, Priority, Request, Response, Size, SourceConfig, Upstream,
};
use ipsmirror_store::{Budget, Error as StoreError, FileWriter, Rejection, Repo, RepoName, Store};
use tokio::sync::{Semaphore, watch};
use tokio::task::spawn_blocking;
use tokio::time::{Instant, timeout_at};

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

/// All repositories with their sources.
pub struct Mirror {
    store: Arc<Store>,
    config: Arc<Config>,
    /// `None` with the `offline` setting.
    client: Option<Client>,
    /// Has a permit for each search that clients may still start.
    pub(crate) searches: Arc<Semaphore>,
    /// Created on first use, and replaced when the sources have changed. The
    /// database decides which repositories exist.
    live: Mutex<HashMap<RepoName, Arc<LiveRepo>>>,
}

impl Mirror {
    /// Also starts fetching missing manifests.
    pub fn new(store: Arc<Store>, config: Config) -> anyhow::Result<Self> {
        let client = (!config.offline).then(|| Client::new(config.max_requests));
        let mirror = Self {
            store,
            client: client.transpose()?,
            searches: Arc::new(Semaphore::new(config.max_searches.get().into())),
            config: Arc::new(config),
            live: Mutex::default(),
        };
        mirror.repos_changed()?;
        Ok(mirror)
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Brings the live state in line with the database, and starts fetching
    /// missing manifests for new repositories and sources. To be called after
    /// changes. Without that, they are only noticed when clients need something
    /// that is not stored. This blocks.
    pub fn repos_changed(&self) -> Result<(), StoreError> {
        let repos = self.store.db().repos()?;
        lock(&self.live).retain(|name, _| repos.contains_key(name));
        for name in repos.keys() {
            match self.live(name) {
                Err(StoreError::UnknownRepo(_)) => {}
                result => drop(result?),
            }
        }
        Ok(())
    }

    /// The state for the current sources of a repository. This blocks.
    pub fn live(&self, name: &RepoName) -> Result<Arc<LiveRepo>, StoreError> {
        let repo = self.store.db().repo(name)?;
        let mut live = lock(&self.live);
        // It is newer if the repository has changed again since the lookup.
        if let Some(live) = live.get(name)
            && live.repo.version() >= repo.version()
        {
            return Ok(live.clone());
        }
        let new = self.new_live(repo);
        live.insert(name.clone(), new.clone());
        Ok(new)
    }

    fn new_live(&self, repo: Repo) -> Arc<LiveRepo> {
        let config = |url: &String| SourceConfig {
            url: url.clone(),
            max_requests: self.config.max_requests_per_source,
        };
        let mirrors: Vec<_> = repo.sources().mirrors.iter().map(config).collect();
        let upstream = self.client.as_ref().and_then(|client| {
            Upstream::new(client.clone(), &config(&repo.sources().main), &mirrors)
                .inspect_err(
                    |error| tracing::error!(repo = %repo.name(), %error, "cannot use sources"),
                )
                .ok()
        });
        let (catalog_checked, checks) = watch::channel(());
        let live = Arc::new(LiveRepo {
            store: self.store.clone(),
            config: self.config.clone(),
            repo,
            upstream,
            tasks: Mutex::default(),
            last_check: Mutex::default(),
            catalog_checked,
        });
        tokio::spawn(fetch_manifests(Arc::downgrade(&live), checks));
        live
    }

    /// Brings the live state of one repository in line with the database, and
    /// starts a check for a new catalog, unless this is `offline`. This blocks.
    pub fn start_refresh(&self, name: &RepoName) -> Result<(), StoreError> {
        let live = self.live(name)?;
        if !live.is_main_down() {
            live.check_catalog(true);
        }
        Ok(())
    }

    /// Checks for a new catalog regardless of the cooldown, and waits for the
    /// result. Joins a check that is already in progress.
    pub async fn refresh(self: &Arc<Self>, name: &RepoName) -> anyhow::Result<()> {
        let live = blocking({
            let (mirror, name) = (self.clone(), name.clone());
            move || mirror.live(&name)
        });
        let live = live.await?;
        ensure!(!self.config.offline, "the `offline` setting is on");
        ensure!(
            !live.is_main_down(),
            "main source {} is down, and is used again once it responds",
            live.repo.sources().main
        );
        let mut check = live.check_catalog(true);
        // Waiting only fails if the task has panicked.
        let outcome = check.outcome.wait_for(Option::is_some).await?.clone();
        outcome.transpose().map_err(anyhow::Error::msg)?;
        Ok(())
    }
}

/// Fetches missing manifests now and after each successful check of the
/// catalog, until the repository is dropped.
async fn fetch_manifests(repo: Weak<LiveRepo>, mut checks: watch::Receiver<()>) {
    loop {
        let Some(repo) = repo.upgrade() else {
            return;
        };
        // In its own task, so that a panic does not end this one.
        let name = repo.repo.name().clone();
        let fetch = tokio::spawn(async move { repo.fetch_missing_manifests().await });
        if let Err(error) = fetch.await {
            tracing::error!(repo = %name, %error, "bug while fetching manifests");
        }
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
    /// `None` if no source may be contacted.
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
    File(ContentHash),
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

/// The `Last-Modified` time of the catalog that is now stored, to ask for later
/// changes, or the text of an error with its causes.
type Outcome = Result<Option<SystemTime>, String>;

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
        let entry = TaskEntry {
            repo: self.clone(),
            item,
        };
        tokio::spawn(async move {
            let outcome = entry.repo.fetch_item(&entry.item, &sender).await;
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
            Item::File(name) => self.download(name, progress).await,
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

/// Removes an item from `tasks` on drop, thus also after a panic.
struct TaskEntry {
    repo: Arc<LiveRepo>,
    item: Item,
}

impl Drop for TaskEntry {
    fn drop(&mut self) {
        lock(&self.repo.tasks).remove(&self.item);
    }
}

fn is_refusal(error: &anyhow::Error) -> bool {
    error
        .downcast_ref()
        .is_some_and(|error: &FetchError| error.is_refusal())
        || matches!(
            error.downcast_ref(),
            Some(StoreError::Unverifiable(_) | StoreError::UnknownRepo(_))
        )
}

/// Catalogs
impl LiveRepo {
    /// Checks for a new catalog if the last check was long enough ago, and waits
    /// for the result for a limited time.
    ///
    /// The time counts from the start of the check, so that a source that does
    /// not respond delays clients only once.
    pub async fn refresh_if_due(self: &Arc<Self>) -> Result<(), StoreError> {
        if self.is_main_down() {
            return Ok(());
        }
        let check = self.check_catalog(false);
        if self.wait_for(check.clone()).await && !self.blocking(Self::has_catalog).await? {
            // It was damaged since, and only another check can replace it.
            let is_same = |last: &mut Check| last.outcome.same_channel(&check.outcome);
            lock(&self.last_check).take_if(is_same);
            self.wait_for(self.check_catalog(false)).await;
        }
        Ok(())
    }

    /// Returns whether the check was successful, as far as that is known in time.
    async fn wait_for(&self, mut check: Check) -> bool {
        let deadline = check.started + Duration::from_secs(self.config.refresh_timeout.into());
        let outcome = timeout_at(deadline, check.outcome.wait_for(Option::is_some)).await;
        matches!(outcome, Ok(Ok(outcome)) if matches!(*outcome, Some(Ok(_))))
    }

    fn is_main_down(&self) -> bool {
        self.upstream.as_ref().is_none_or(Upstream::is_main_down)
    }

    /// Returns the check that is in progress, or a new one. Unless forced, the
    /// last one also counts until the cooldown is over, and the new one only
    /// asks for changes. Without a stored catalog, there is no cooldown after a
    /// failure, except for one that only an admin can resolve.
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
            if !force && let Some(Ok(last_modified)) = &*last.outcome.borrow() {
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
            let outcome = repo.update_catalog(since).await;
            let needs_admin = outcome.as_ref().is_err_and(|error| {
                matches!(
                    error.downcast_ref(),
                    Some(StoreError::Rejected(Rejection::SeveralPublishers(..)))
                )
            });
            let outcome = outcome.map_err(|error| format!("{error:#}"));
            repo.record_check(outcome.clone()).await;
            if outcome.is_ok() {
                repo.catalog_checked.send_replace(());
            } else if !needs_admin && let Ok(false) = repo.blocking(Self::has_catalog).await {
                // There is nothing to serve during a cooldown.
                *lock(&repo.last_check) = None;
            }
            sender.send_replace(Some(outcome));
        });
        check
    }

    async fn record_check(self: &Arc<Self>, outcome: Outcome) {
        if let Err(error) = &outcome {
            tracing::warn!(repo = %self.repo.name(), error, "cannot refresh catalog");
        }
        let recorded = self.blocking(move |live| {
            let result = outcome.as_ref().map(|_| ()).map_err(String::as_str);
            live.store.db().record_refresh(&live.repo, result)
        });
        match recorded.await {
            Ok(()) | Err(StoreError::RepoChanged(_)) => {}
            Err(error) => {
                let error = &error as &dyn std::error::Error;
                tracing::error!(repo = %self.repo.name(), error, "cannot save refresh state");
            }
        }
    }

    /// Fetches the catalog if it has changed.
    async fn update_catalog(
        self: &Arc<Self>,
        since: Option<SystemTime>,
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
            let new = live.store.new_catalog(live.repo.name(), attrs);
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
                anyhow::Ok((name, response, file))
            })
            .buffer_unordered(self.parallel_requests());
        let files: Vec<_> = downloads.try_collect().await?;
        // Only now, as downloads would time out if not polled meanwhile.
        let stored = self.blocking(move |live| {
            for (name, response, file) in files {
                judge(response, catalog.add(&name, file))?;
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
                let error = &error as &dyn std::error::Error;
                tracing::warn!(repo = %self.repo.name(), error, "cannot list missing manifests");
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

/// Runs a function on a thread for blocking calls. It is not cancelled. If it
/// panics, so does the caller, which ends one task or connection.
pub async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    spawn_blocking(f).await.expect("blocking call panicked")
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().expect("no panics while locked")
}
