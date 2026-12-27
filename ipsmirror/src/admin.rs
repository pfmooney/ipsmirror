// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The server side of the admin interface

use std::fs::{self, DirBuilder, Permissions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, bail};
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{MethodRouter, post};
use axum::{Json, Router};
use ipsmirror_fetch::Error as FetchError;
use ipsmirror_store::{Error as StoreError, FileFilter, RepoNameError, Sources};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::net::UnixListener;
use tokio::sync::oneshot;

use crate::api::{PruneCriteria, PruneRequest, Repo, RepoStatus, Status, Usage};
use crate::mirror::{Mirror, blocking};
use crate::server::SHUTDOWN_TIMEOUT;

/// The socket for admin commands. Paths of sockets cannot be long.
pub fn socket_path(state_dir: &Path) -> PathBuf {
    state_dir.join("admin/socket")
}

/// Creates the socket, which only our user can connect to.
///
/// The store must be open. As this keeps other servers out of the state
/// directory, a socket that already exists is not in use.
pub fn bind(state_dir: &Path) -> anyhow::Result<UnixListener> {
    let path = socket_path(state_dir);
    let bind = || {
        let dir = state_dir.join("admin");
        DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
        // It may have been there before, but not as a link to somewhere else.
        if !fs::symlink_metadata(&dir)?.is_dir() {
            return Err(ErrorKind::NotADirectory.into());
        }
        fs::set_permissions(&dir, Permissions::from_mode(0o700))?;
        match fs::remove_file(&path) {
            Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        let listener = UnixListener::bind(&path)?;
        // On illumos, a process may have the privilege to enter any directory,
        // but not to write to any file.
        fs::set_permissions(&path, Permissions::from_mode(0o600))?;
        Ok(listener)
    };
    bind().with_context(|| format!("cannot create admin socket {}", path.display()))
}

/// Serves admin requests until `shutdown` completes, and then lets them finish
/// for a limited time.
pub async fn run(
    mirror: Arc<Mirror>,
    listener: UnixListener,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> io::Result<()> {
    let (stopping, stopped) = oneshot::channel();
    let serve = axum::serve(listener, router(mirror)).with_graceful_shutdown(async {
        shutdown.await;
        let _ = stopping.send(());
    });
    let timeout = async {
        let _ = stopped.await;
        tokio::time::sleep(SHUTDOWN_TIMEOUT).await;
    };
    tokio::select! {
        result = serve => result,
        () = timeout => {
            tracing::warn!("aborting unfinished admin requests");
            Ok(())
        }
    }
}

pub fn router(mirror: Arc<Mirror>) -> Router {
    Router::new()
        .route("/repo/add", post(add_repo))
        .route("/repo/set", post(set_repo))
        .route("/repo/remove", post(remove_repo))
        .route("/repo/list", operation(list_repos))
        .route("/refresh", post(refresh))
        .route("/status", operation(status))
        .route("/prune", operation(prune))
        .with_state(mirror)
}

fn operation<Request, Reply>(
    run: fn(&Mirror, Request) -> anyhow::Result<Reply>,
) -> MethodRouter<Arc<Mirror>>
where
    Request: DeserializeOwned + Send + 'static,
    Reply: Serialize + Send + 'static,
{
    post(
        async move |State(mirror): State<Arc<Mirror>>, Json(request): Json<Request>| {
            respond(blocking(move || run(&mirror, request)).await)
        },
    )
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct BadRequest(&'static str);

fn respond<Reply>(result: anyhow::Result<Reply>) -> Result<Json<Reply>, (StatusCode, String)> {
    result.map(Json).map_err(|error| {
        let status = classify_error(&error);
        let message = format!("{error:#}");
        // Others are due to the request, or were logged where they occurred.
        if status == StatusCode::INTERNAL_SERVER_ERROR && error.is::<StoreError>() {
            tracing::error!(error = %message, "admin operation failed");
        }
        (status, message)
    })
}

fn classify_error(error: &anyhow::Error) -> StatusCode {
    if error.is::<BadRequest>()
        || error.is::<RepoNameError>()
        || matches!(error.downcast_ref(), Some(FetchError::SourceUrl(_)))
    {
        return StatusCode::BAD_REQUEST;
    }
    if let Some(store) = error.downcast_ref::<StoreError>() {
        return match store {
            StoreError::UnknownRepo(_) => StatusCode::NOT_FOUND,
            StoreError::RepoExists(_) => StatusCode::CONFLICT,
            StoreError::IncompleteFmri(_) => StatusCode::BAD_REQUEST,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
    }
    StatusCode::INTERNAL_SERVER_ERROR
}

async fn refresh(
    State(mirror): State<Arc<Mirror>>,
    Json(name): Json<String>,
) -> Result<Json<()>, (StatusCode, String)> {
    let result = async { mirror.refresh(&name.parse()?).await };
    respond(result.await)
}

async fn add_repo(
    State(mirror): State<Arc<Mirror>>,
    Json(repo): Json<Repo>,
) -> Result<Json<()>, (StatusCode, String)> {
    let result = async { mirror.add_repo(&repo.name.parse()?, sources(repo)).await };
    respond(result.await)
}

async fn set_repo(
    State(mirror): State<Arc<Mirror>>,
    Json(repo): Json<Repo>,
) -> Result<Json<()>, (StatusCode, String)> {
    let result = async { mirror.set_sources(&repo.name.parse()?, sources(repo)).await };
    respond(result.await)
}

fn sources(repo: Repo) -> Sources {
    Sources {
        main: repo.url,
        mirrors: repo.mirrors.into_iter().collect(),
    }
}

async fn remove_repo(
    State(mirror): State<Arc<Mirror>>,
    Json(name): Json<String>,
) -> Result<Json<()>, (StatusCode, String)> {
    let result = async { mirror.remove_repo(&name.parse()?).await };
    respond(result.await)
}

fn list_repos(mirror: &Mirror, (): ()) -> anyhow::Result<Vec<Repo>> {
    let repos = mirror.repos();
    let repos = repos.values().map(|live| Repo {
        name: live.repo.name().to_string(),
        url: live.repo.sources().main.clone(),
        mirrors: live.repo.sources().mirrors.iter().cloned().collect(),
    });
    Ok(repos.collect())
}

fn status(mirror: &Mirror, (): ()) -> anyhow::Result<Status> {
    let status = mirror.store().db().status()?;
    let repos = status.repos.into_iter().map(|repo| RepoStatus {
        name: repo.repo.to_string(),
        last_check: repo.refresh.last_check,
        last_success: repo.refresh.last_success,
        last_error: repo.refresh.last_error,
        catalog_packages: repo.catalog_packages,
        manifests: Usage {
            count: repo.manifests,
            bytes: repo.manifest_bytes,
        },
        files: Usage {
            count: repo.files,
            bytes: repo.file_bytes,
        },
    });
    Ok(Status {
        repos: repos.collect(),
        files: Usage {
            count: status.files,
            bytes: status.file_bytes,
        },
    })
}

fn prune(mirror: &Mirror, request: PruneRequest) -> anyhow::Result<Usage> {
    let criteria = request.criteria;
    if criteria == PruneCriteria::default() {
        bail!(BadRequest(
            "at least one criterion is needed to select files"
        ));
    }
    let filter = FileFilter {
        repo: criteria.repo.map(|repo| repo.parse()).transpose()?,
        package: criteria.package,
        published_before: criteria.published_before,
        downloaded_before: criteria.downloaded_before,
        accessed_before: criteria.accessed_before,
        min_size: criteria.min_size,
        unused: criteria.unused,
    };
    if let Some(repo) = &filter.repo {
        // Most likely a typing error, which selecting nothing would hide.
        mirror.store().db().refresh_state(repo)?;
    }
    if filter.unused
        && !(filter.repo.is_none() && filter.package.is_none() && filter.published_before.is_none())
    {
        bail!(BadRequest(
            "unused files have no package, repository or publishing date to select them by"
        ));
    }
    let files = if request.dry_run {
        mirror.store().db().list_files(&filter)?
    } else {
        tracing::info!(?filter, "pruning");
        mirror.store().remove_files(&filter)?
    };
    let usage = Usage {
        count: files.len() as u64,
        bytes: files.iter().map(|file| file.size).sum(),
    };
    if !request.dry_run {
        tracing::info!(files = usage.count, bytes = usage.bytes, "pruned");
    }
    Ok(usage)
}
