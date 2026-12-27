// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::fs::File;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, IF_MODIFIED_SINCE, LAST_MODIFIED,
};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::serve::ListenerExt;
use futures_util::TryStreamExt;
use ipsmirror_store::{Error, Store};
use serde_json::{Map, json};
use socket2::{SockRef, TcpKeepalive};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio_util::io::ReaderStream;

use crate::path::{Endpoint, Target, VERSIONS};

/// How long requests can take to finish after a shutdown was requested.
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

const TEXT: &str = "text/plain; charset=utf-8";
/// For what stays the same as long as it exists.
const IMMUTABLE: &str = "must-revalidate, no-transform, max-age=31536000";
/// For everything else. Caches may store it, but have to ask each time.
const CHANGING: &str = "no-cache, no-transform";

/// Serves the repositories in the store to clients until `shutdown` completes,
/// and then lets requests finish for a limited time.
pub async fn run(
    store: Arc<Store>,
    listener: TcpListener,
    shutdown: impl Future<Output = ()> + Send + 'static,
) {
    let router = Router::new()
        .route("/repo/{*path}", get(serve))
        .layer(middleware::from_fn(log_request))
        .with_state(store);
    // Connections to clients that vanished would otherwise stay open forever.
    let keepalive = TcpKeepalive::new().with_time(Duration::from_secs(60));
    let listener = listener.tap_io(move |connection| {
        // Headers and content are often sent separately. Without `nodelay`, the
        // content would wait until the client has confirmed the headers.
        let result = connection
            .set_nodelay(true)
            .and_then(|()| SockRef::from(&*connection).set_tcp_keepalive(&keepalive));
        if let Err(error) = result {
            tracing::warn!(%error, "cannot set socket options");
        }
    });
    let (stopping, stopped) = oneshot::channel();
    let serve = axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async {
        shutdown.await;
        tracing::info!("shutting down");
        let _ = stopping.send(());
    });
    let timeout = async {
        let _ = stopped.await;
        tokio::time::sleep(SHUTDOWN_TIMEOUT).await;
    };
    tokio::select! {
        _ = serve => {}
        () = timeout => tracing::warn!("aborting unfinished requests"),
    }
}

async fn log_request(
    ConnectInfo(client): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    let start = Instant::now();
    let method = request.method().clone();
    let uri = request.uri().to_string();
    let response = next.run(request).await;
    let status = response.status().as_u16();
    tracing::info!(%client, %method, ?uri, status, elapsed = ?start.elapsed(), "request");
    response
}

async fn serve(State(store): State<Arc<Store>>, uri: Uri, headers: HeaderMap) -> Response {
    let requested = uri.clone();
    let answer = tokio::task::spawn_blocking(move || answer(&store, &requested, &headers)).await;
    match answer.context("request failed").flatten() {
        Ok(Some(response)) => response,
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        // The repository was removed meanwhile.
        Err(error) if matches!(error.downcast_ref(), Some(Error::UnknownRepo(_))) => {
            StatusCode::NOT_FOUND.into_response()
        }
        Err(error) => {
            let error = format_args!("{error:#}");
            tracing::error!(uri = ?uri.to_string(), %error, "cannot answer request");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Answers from the local state. Returns `None` for what is not there.
fn answer(store: &Store, uri: &Uri, headers: &HeaderMap) -> anyhow::Result<Option<Response>> {
    let repos = store.db().repos()?;
    let Some(target) = Target::parse(uri.path(), repos.keys()) else {
        return Ok(None);
    };
    let repo = &target.repo;
    let (file, content_type, cache_control) = match &target.endpoint {
        Endpoint::Versions => return Ok(Some(generated(TEXT, VERSIONS))),
        Endpoint::Publisher => {
            let publishers = publishers(store, &target)?;
            return Ok((!publishers.is_empty()).then(|| publisher_info(&publishers)));
        }
        Endpoint::Status => return Ok(Some(status(&publishers(store, &target)?))),
        Endpoint::Catalog(name) => (store.find_catalog_file(repo, name)?, TEXT, CHANGING),
        Endpoint::Manifest(fmri) => (store.find_manifest(repo, fmri)?, TEXT, IMMUTABLE),
        Endpoint::File(name) => (store.find_file(repo, name)?, "application/data", IMMUTABLE),
    };
    let response = file.map(|file| stored(file, content_type, cache_control, uri, headers));
    response.transpose().context("cannot read stored file")
}

/// The publishers in the catalog, or only the requested one.
fn publishers(store: &Store, target: &Target) -> ipsmirror_store::Result<Vec<String>> {
    let mut publishers = store.db().publishers(&target.repo)?;
    if let Some(requested) = &target.publisher {
        publishers.retain(|publisher| publisher == requested);
    }
    Ok(publishers)
}

/// Without origins and mirrors, clients keep using the server they asked.
fn publisher_info(publishers: &[String]) -> Response {
    let publishers: Vec<_> = publishers
        .iter()
        .map(|name| json!({"alias": null, "name": name, "packages": [], "repositories": []}))
        .collect();
    let info = json!({"packages": [], "publishers": publishers, "version": 1});
    generated("application/vnd.pkg5.info", info.to_string())
}

fn status(publishers: &[String]) -> Response {
    let publishers: Map<_, _> = publishers
        .iter()
        .map(|name| (name.clone(), json!({"status": "online"})))
        .collect();
    let status = json!({
        "repository": {"publishers": publishers, "status": "online"},
        "version": 1,
    });
    generated("application/json; charset=utf-8", status.to_string())
}

fn generated(content_type: &'static str, body: impl Into<Body>) -> Response {
    let headers = [(CONTENT_TYPE, content_type), (CACHE_CONTROL, CHANGING)];
    (headers, body.into()).into_response()
}

/// Streams a file, unless the client already has it.
fn stored(
    file: File,
    content_type: &'static str,
    cache_control: &'static str,
    uri: &Uri,
    request: &HeaderMap,
) -> io::Result<Response> {
    let metadata = file.metadata()?;
    let modified = httpdate::fmt_http_date(metadata.modified()?);
    // Not whether it is older, as an older catalog can replace a newer one.
    let is_known = request
        .get(IF_MODIFIED_SINCE)
        .is_some_and(|known| known == modified.as_str());
    let headers = [
        (CONTENT_TYPE, content_type.to_owned()),
        (CACHE_CONTROL, cache_control.to_owned()),
        (LAST_MODIFIED, modified),
        (CONTENT_LENGTH, metadata.len().to_string()),
    ];
    if is_known {
        return Ok((StatusCode::NOT_MODIFIED, headers).into_response());
    }
    let uri = uri.to_string();
    let content = ReaderStream::with_capacity(tokio::fs::File::from_std(file), 64 * 1024)
        .inspect_err(move |error| tracing::error!(?uri, %error, "cannot read stored file"));
    Ok((headers, Body::from_stream(content)).into_response())
}
