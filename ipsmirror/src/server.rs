// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::fs::File;
use std::io;
use std::net::SocketAddr;
use std::os::unix::fs::MetadataExt;
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::Context;
use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, ETAG, IF_MODIFIED_SINCE, IF_NONE_MATCH,
    LAST_MODIFIED,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, Version};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::serve::ListenerExt;
use futures_util::{StreamExt, TryStreamExt, stream};
use ips_search::Query;
use ips_types::Fmri;
use ipsmirror_store::Error;
use percent_encoding::percent_decode_str;
use serde_json::{Map, json};
use socket2::{SockRef, TcpKeepalive};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio_util::io::ReaderStream;

use crate::download::Attempt;
use crate::mirror::{ATTRS, Item, LiveRepo, Mirror, Progress, blocking};
use crate::path::{Endpoint, Target, VERSIONS};
use crate::search::Results;

/// How long requests can take to finish after a shutdown was requested.
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

const TEXT: &str = "text/plain; charset=utf-8";
const FILE: &str = "application/data";
/// Caches may store everything, but have to ask each time. Even manifests can be
/// replaced, files are not named by the hash of what is sent, and what is not
/// found now can be available soon.
const CACHING: HeaderValue = HeaderValue::from_static("no-cache, no-transform");

/// Serves the repositories in the store to clients until `shutdown` completes,
/// and then lets requests finish for a limited time.
pub async fn run(
    mirror: Arc<Mirror>,
    listener: TcpListener,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> io::Result<()> {
    let router = Router::new()
        .route("/repo/{*path}", get(serve))
        .layer(middleware::map_response(set_caching))
        .layer(middleware::from_fn(log_request))
        .with_state(mirror);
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
        result = serve => result,
        () = timeout => {
            tracing::warn!("aborting unfinished requests");
            Ok(())
        }
    }
}

async fn set_caching(mut response: Response) -> Response {
    response.headers_mut().insert(CACHE_CONTROL, CACHING);
    response
}

async fn log_request(
    ConnectInfo(client): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    use tracing::Instrument as _;

    let start = Instant::now();
    let method = request.method().clone();
    let uri = request.uri().to_string();
    let span = tracing::info_span!("http_request", %client, %method, ?uri);
    let response = next.run(request).instrument(span.clone()).await;
    let status = response.status().as_u16();
    let _entered = span.enter();
    tracing::info!(status, elapsed = ?start.elapsed(), "request");
    response
}

async fn serve(
    State(mirror): State<Arc<Mirror>>,
    method: Method,
    uri: Uri,
    version: Version,
    headers: HeaderMap,
) -> Response {
    match respond(&mirror, &method, &uri, version, &headers).await {
        Ok(response) => response,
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

/// Answers from the local state as far as possible, and otherwise gets what is
/// missing first.
async fn respond(
    mirror: &Arc<Mirror>,
    method: &Method,
    uri: &Uri,
    version: Version,
    headers: &HeaderMap,
) -> anyhow::Result<Response> {
    let look_up = async |refreshed| {
        let (mirror, uri, headers) = (mirror.clone(), uri.clone(), headers.clone());
        blocking(move || answer(&mirror, &uri, &headers, refreshed)).await
    };
    let mut answer = look_up(false).await?;
    if let Answer::AfterRefresh(repo) = answer {
        repo.refresh_if_due().await?;
        answer = look_up(true).await?;
    }
    let status = match answer {
        Answer::Ready(response) => return Ok(response),
        Answer::NotFound => StatusCode::NOT_FOUND,
        Answer::AfterRefresh(_) => StatusCode::SERVICE_UNAVAILABLE,
        Answer::Search(repo, publisher, query) => {
            return Ok(search(mirror, repo, publisher, query).await);
        }
        Answer::Fetch(repo, item) => {
            let mut progress = repo.fetch(item);
            let progress = progress.wait_for(|progress| match progress {
                Progress::Waiting => false,
                // HEAD responses drop the body without polling it, so they must
                // wait for verification (`Progress::Stored`) instead of
                // returning an unverified 200 OK. HTTP/1.0 clients also cannot
                // tell an aborted response from a complete one without a known
                // nonzero size.
                Progress::Receiving(attempt) => {
                    *method != Method::HEAD
                        && (attempt.size > Some(0) || version > Version::HTTP_10)
                }
                _ => true,
            });
            // Waiting only fails if the server is stopping.
            let progress = progress.await.map(|progress| progress.clone());
            match progress.unwrap_or(Progress::Failed) {
                Progress::Receiving(attempt) => return Ok(incoming(attempt)),
                Progress::Stored => match look_up(true).await? {
                    Answer::Ready(response) => return Ok(response),
                    Answer::NotFound => StatusCode::NOT_FOUND,
                    _ => StatusCode::SERVICE_UNAVAILABLE,
                },
                Progress::Refused => StatusCode::NOT_FOUND,
                Progress::Waiting | Progress::Failed => StatusCode::SERVICE_UNAVAILABLE,
            }
        }
    };
    Ok(status.into_response())
}

/// What the local state says about a request.
enum Answer {
    Ready(Response),
    NotFound,
    /// The catalog is needed, but may be outdated, or there is none.
    AfterRefresh(Arc<LiveRepo>),
    Fetch(Arc<LiveRepo>, Item),
    /// Of the packages of a publisher, if one was requested.
    Search(Arc<LiveRepo>, Option<String>, Query),
}

fn answer(
    mirror: &Mirror,
    uri: &Uri,
    headers: &HeaderMap,
    refreshed: bool,
) -> anyhow::Result<Answer> {
    let store = mirror.store();
    let repos = mirror.repos();
    let Some(target) = Target::parse(uri.path(), repos.keys()) else {
        return Ok(Answer::NotFound);
    };
    let repo = &target.repo;
    let live = &repos[repo];
    let without_catalog = || {
        Ok(match store.find_catalog_file(repo, ATTRS)? {
            Some(_) => Answer::NotFound,
            None => Answer::AfterRefresh(live.clone()),
        })
    };
    // Before the check of the publisher, which may be that of a newer catalog.
    if !refreshed && matches!(&target.endpoint, Endpoint::Catalog(name) if name == ATTRS) {
        return Ok(Answer::AfterRefresh(live.clone()));
    }
    // Without packages, any could be the right one.
    let publisher = match target.endpoint {
        Endpoint::Versions => None,
        _ => store.db().publisher(repo)?,
    };
    if let (Some(requested), Some(publisher)) = (&target.publisher, &publisher)
        && requested != publisher
    {
        return Ok(Answer::NotFound);
    }
    let (file, content_type) = match &target.endpoint {
        Endpoint::Versions => return Ok(Answer::Ready(generated(TEXT, VERSIONS))),
        Endpoint::Publisher => {
            let Some(publisher) = publisher else {
                return without_catalog();
            };
            return Ok(Answer::Ready(publisher_info(&publisher)));
        }
        Endpoint::Status => return Ok(Answer::Ready(status(publisher))),
        Endpoint::Catalog(name) => {
            let Some(file) = store.find_catalog_file(repo, name)? else {
                return without_catalog();
            };
            (file, TEXT)
        }
        Endpoint::Manifest(fmri) => {
            // There may still be manifests of a former publisher.
            let fmri = match publisher {
                Some(_) => &Fmri::new(publisher.as_deref(), fmri.stem(), fmri.version().cloned())?,
                None => fmri,
            };
            if let Some(file) = store.find_manifest(repo, fmri)? {
                (file, TEXT)
            } else if let Some(package) = store.db().catalog_package(repo, fmri)? {
                return Ok(Answer::Fetch(live.clone(), Item::Manifest(package)));
            } else {
                return without_catalog();
            }
        }
        Endpoint::File(name) => {
            let Some(wanted) = store.wanted_file(repo, name)? else {
                return Ok(Answer::NotFound);
            };
            let Some(file) = store.find_file(&wanted)? else {
                return Ok(Answer::Fetch(live.clone(), Item::File(wanted.into())));
            };
            (file, FILE)
        }
        Endpoint::Search(query) => {
            let query = percent_decode_str(query).decode_utf8().ok();
            // A `?` that is not escaped would cut off a part of it.
            let query = query.filter(|_| uri.query().is_none());
            return Ok(match query.and_then(|query| query.parse().ok()) {
                None => Answer::Ready(StatusCode::BAD_REQUEST.into_response()),
                // Its files are not needed, and may be damaged.
                Some(_) if !store.db().has_catalog(repo)? => Answer::AfterRefresh(live.clone()),
                Some(query) => Answer::Search(live.clone(), target.publisher.clone(), query),
            });
        }
    };
    let response = stored(file, content_type, uri, headers);
    Ok(Answer::Ready(response.context("cannot read stored file")?))
}

/// Streams a file that is still being fetched.
fn incoming(attempt: Attempt) -> Response {
    let headers = [(CONTENT_TYPE, FILE)];
    // A response without content would be complete before the file is verified.
    let size = attempt.size.filter(|size| *size > 0);
    let size = size.map(|size| [(CONTENT_LENGTH, size.to_string())]);
    (headers, size, Body::from_stream(attempt.content())).into_response()
}

/// Searches in the stored manifests. The status depends on whether anything is
/// found, so this waits for the first results.
async fn search(
    mirror: &Mirror,
    repo: Arc<LiveRepo>,
    publisher: Option<String>,
    query: Query,
) -> Response {
    let Ok(permit) = mirror.searches.clone().try_acquire_owned() else {
        tracing::warn!("too many searches");
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let mut results = Results::new(repo, publisher, query, permit);
    let first = match results.next().await {
        Ok(Some(first)) => first,
        Ok(None) => return StatusCode::NO_CONTENT.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let first = stream::iter([ips_search::HEADER.to_owned(), first]).map(Ok::<_, io::Error>);
    let others = stream::try_unfold(results, |mut results| async {
        let next = results.next().await?;
        Ok(next.map(|next| (next, results)))
    });
    generated(TEXT, Body::from_stream(first.chain(others)))
}

/// Without origins and mirrors, clients keep using the server they asked.
fn publisher_info(name: &str) -> Response {
    let publisher = json!({"alias": null, "name": name, "packages": [], "repositories": []});
    let info = json!({"packages": [], "publishers": [publisher], "version": 1});
    generated("application/vnd.pkg5.info", info.to_string())
}

fn status(publisher: Option<String>) -> Response {
    let publishers: Map<_, _> = publisher
        .map(|name| (name, json!({"status": "online"})))
        .into_iter()
        .collect();
    let status = json!({
        "repository": {"publishers": publishers, "status": "online"},
        "version": 1,
    });
    generated("application/json; charset=utf-8", status.to_string())
}

fn generated(content_type: &'static str, body: impl Into<Body>) -> Response {
    ([(CONTENT_TYPE, content_type)], body.into()).into_response()
}

/// Streams a file, unless the client already has it.
fn stored(
    file: File,
    content_type: &'static str,
    uri: &Uri,
    request: &HeaderMap,
) -> io::Result<Response> {
    let metadata = file.metadata()?;
    let mtime = metadata.modified()?;
    let modified = httpdate::fmt_http_date(mtime);
    let mtime_nanos = mtime.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    // Stored files, catalogs, and manifests are replaced copy-on-write, so
    // (inode, size, mtime) uniquely identifies a specific stored version even
    // across same-second updates.
    let etag = format!(
        "\"{:x}-{:x}-{:x}\"",
        metadata.ino(),
        metadata.len(),
        mtime_nanos
    );
    // Per RFC 9110 §13.1.3, If-None-Match takes precedence over If-Modified-Since.
    let is_known = match request.get(IF_NONE_MATCH).and_then(|v| v.to_str().ok()) {
        Some(tags) => tags
            .split(',')
            .map(str::trim)
            .any(|tag| tag == "*" || tag == etag || tag.strip_prefix("W/") == Some(etag.as_str())),
        None => request
            .get(IF_MODIFIED_SINCE)
            .is_some_and(|known| known == modified.as_str()),
    };
    let headers = [
        (CONTENT_TYPE, content_type.to_owned()),
        (ETAG, etag),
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
