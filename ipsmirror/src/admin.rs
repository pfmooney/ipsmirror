// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The server side of the admin interface

use std::fs::{self, Permissions};
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, bail, ensure};
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{MethodRouter, post};
use axum::{Json, Router};
use ipsmirror_fetch::parse_source_url;
use ipsmirror_store::{FileFilter, RepoName, Sources};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::net::UnixListener;
use tokio::task::spawn_blocking;

use crate::api::{PruneCriteria, PruneRequest, Repo, RepoStatus, Status, Usage};
use crate::mirror::Mirror;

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
        fs::create_dir_all(&dir)?;
        // Also if it existed before. The socket itself may be open to all.
        fs::set_permissions(&dir, Permissions::from_mode(0o700))?;
        match fs::remove_file(&path) {
            Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
            _ => UnixListener::bind(&path),
        }
    };
    bind().with_context(|| format!("cannot create admin socket {}", path.display()))
}

pub fn router(mirror: Arc<Mirror>) -> Router {
    Router::new()
        .route("/repo/add", operation(add_repo))
        .route("/repo/set", operation(set_repo))
        .route("/repo/remove", operation(remove_repo))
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
            let result = spawn_blocking(move || run(&mirror, request)).await;
            respond(result.context("operation failed").flatten())
        },
    )
}

fn respond<Reply>(result: anyhow::Result<Reply>) -> Result<Json<Reply>, (StatusCode, String)> {
    let error = |error| (StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}"));
    result.map(Json).map_err(error)
}

async fn refresh(
    State(mirror): State<Arc<Mirror>>,
    Json(name): Json<String>,
) -> Result<Json<()>, (StatusCode, String)> {
    let result = async { mirror.refresh(&name.parse()?).await };
    respond(result.await)
}

fn add_repo(mirror: &Mirror, repo: Repo) -> anyhow::Result<()> {
    let (name, sources) = parse_repo(&repo)?;
    mirror.store().db().add_repo(&name, &sources)?;
    tracing::info!(%name, ?sources, "repository added");
    // In the background, as the source may not be reachable.
    mirror.start_refresh(&name)?;
    Ok(())
}

fn set_repo(mirror: &Mirror, repo: Repo) -> anyhow::Result<()> {
    let (name, sources) = parse_repo(&repo)?;
    mirror.store().db().set_sources(&name, &sources)?;
    tracing::info!(%name, ?sources, "repository changed");
    mirror.start_refresh(&name)?;
    Ok(())
}

fn parse_repo(repo: &Repo) -> anyhow::Result<(RepoName, Sources)> {
    let mirrors = repo.mirrors.iter().map(|url| parse_source_url(url));
    let sources = Sources {
        main: parse_source_url(&repo.url)?,
        mirrors: mirrors.collect::<Result<_, _>>()?,
    };
    ensure!(
        !sources.mirrors.contains(&sources.main),
        "{} is both the main source and a mirror",
        sources.main
    );
    Ok((repo.name.parse()?, sources))
}

fn remove_repo(mirror: &Mirror, name: String) -> anyhow::Result<()> {
    let name = name.parse()?;
    mirror.store().remove_repo(&name)?;
    tracing::info!(%name, "repository removed");
    mirror.repos_changed()?;
    Ok(())
}

fn list_repos(mirror: &Mirror, (): ()) -> anyhow::Result<Vec<Repo>> {
    let repos = mirror.store().db().repos()?.into_iter();
    Ok(repos
        .map(|(name, sources)| Repo {
            name: name.to_string(),
            url: sources.main,
            mirrors: sources.mirrors.into_iter().collect(),
        })
        .collect())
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
        bail!("at least one criterion is needed to select files");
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
    if filter.unused {
        ensure!(
            filter.repo.is_none() && filter.package.is_none() && filter.published_before.is_none(),
            "unused files have no package, repository or publishing date to select them by"
        );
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
