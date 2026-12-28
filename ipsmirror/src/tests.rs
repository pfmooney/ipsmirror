// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Tests with a real server, whose store has a part of a real repository. Those
//! in this file are about local state, and run with the `offline` setting.

mod admin;
mod mirroring;
mod search;

use std::collections::BTreeSet;
use std::fs;
use std::io::Write as _;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use ips_catalog::CatalogPart;
use ips_types::{HashAlgorithm, Hasher};
use ipsmirror_store::{Budget, FileWriter, RepoName, Sources, Store};
use serde_json::{Map, Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;

use crate::config::Config;
use crate::mirror::Mirror;
use crate::server::{self, SHUTDOWN_TIMEOUT};

const OFFLINE: &str = "offline = true";

const REPO: &str = "omnios/151060/core";
const BASE: &[u8] = include_bytes!("../../crates/ips-catalog/tests/data/catalog.base.C");
const MANIFEST: &[u8] = include_bytes!("../../crates/ips-manifest/tests/data/release-name.p5m");
const MANIFEST_PATH: &str = "manifest/0/release%2Fname@0.5.11%2C5.11-151060.8%3A20261218T185023Z";
const FILE: &[u8] = include_bytes!("../tests/data/47c99df2ece1b3540639738b089e775f3c4e1d65");
const FILE_PATH: &str = "file/1/47c99df2ece1b3540639738b089e775f3c4e1d65";
const CACHE_CONTROL: &str = "no-cache, no-transform";
const MODIFIED: &str = "Sun, 20 Dec 2026 22:44:29 GMT";

const MODIFIED_SECONDS: u64 = 1_797_806_669;

/// A completely received file.
fn written(store: &Store, content: &[u8], modified: u64) -> FileWriter {
    let budget = Budget::new(content.len() as u64);
    let mut writer = store.new_file(&budget).unwrap();
    writer.write_all(content).unwrap();
    writer.last_modified = Some(UNIX_EPOCH + Duration::from_secs(modified));
    writer
}

/// Adds a signature, as catalog files need it.
fn sign(content: Value) -> Vec<u8> {
    let content = content.to_string();
    let mut hasher = Hasher::new(HashAlgorithm::Sha1);
    hasher.update(content.as_bytes());
    hasher.update(b"\n");
    let signature = hasher.finish();
    let content = content.strip_suffix('}').unwrap();
    let signature = signature.value();
    format!("{content},\"_SIGNATURE\":{{\"sha-1\":\"{signature}\"}}}}\n").into_bytes()
}

/// A `catalog.attrs` that lists only the base part.
fn attrs(base: &[u8]) -> Vec<u8> {
    let base = ips_catalog::verify(base, None).unwrap();
    sign(json!({
        "parts": {"catalog.base.C": {"signature-sha-1": base.value().as_str()}},
        "updates": {},
        "version": 1,
    }))
}

fn add_repo(store: &Store, name: &str) -> RepoName {
    let repo = name.parse().unwrap();
    let sources = Sources {
        main: "http://main.example".to_owned(),
        mirrors: ["http://mirror.example".to_owned()].into(),
    };
    drop(store.add_repo(&repo, &sources).unwrap());
    repo
}

fn put_catalog(store: &Store, repo: &RepoName, base: &[u8], modified: u64) {
    let attrs = written(store, &attrs(base), modified);
    let Some(mut catalog) = store.new_catalog(repo, attrs, false).unwrap() else {
        return; // It is already the current one.
    };
    let name = "catalog.base.C".parse().unwrap();
    catalog.add(&name, written(store, base, modified)).unwrap();
    let repo = store.db().repo(repo).unwrap();
    store.put_catalog(&repo, catalog).unwrap();
}

/// Adds the catalog, one manifest, and one of its two files.
fn fill(store: &Store, repo: &RepoName) {
    put_catalog(store, repo, BASE, MODIFIED_SECONDS);
    let part = CatalogPart::parse(BASE).unwrap();
    let package = part
        .packages()
        .map(Result::unwrap)
        .filter(|package| package.fmri.stem() == "release/name")
        .last()
        .unwrap();
    store
        .put_manifest(
            &store.db().repo(repo).unwrap(),
            &package,
            written(store, MANIFEST, MODIFIED_SECONDS),
        )
        .unwrap();
    let name = FILE_PATH.rsplit('/').next().unwrap().parse().unwrap();
    let wanted = store.wanted_file(repo, &name).unwrap().unwrap();
    let writer = written(store, FILE, MODIFIED_SECONDS);
    store.commit_file(&wanted, writer).unwrap();
}

struct TestServer {
    mirror: Arc<Mirror>,
    address: SocketAddr,
    shutdown: oneshot::Sender<()>,
    task: JoinHandle<std::io::Result<()>>,
}

impl TestServer {
    async fn start(state: &Path, settings: &str) -> Self {
        // Both are not used here, but have to be there.
        let required = "listen = \"[::1]:0\"\nstate_dir = \"\"\n";
        let config: Config = toml::from_str(&format!("{required}{settings}")).unwrap();
        let store = Arc::new(Store::open(state, true).unwrap());
        let mirror = Arc::new(Mirror::new(store, config).await.unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (shutdown, stopped) = oneshot::channel();
        let task = tokio::spawn(server::run(mirror.clone(), listener, async {
            let _ = stopped.await;
        }));
        Self {
            mirror,
            address,
            shutdown,
            task,
        }
    }

    /// Serves `REPO`, and `omnios` without content.
    async fn new() -> (TempDir, Self) {
        let state = tempfile::tempdir().unwrap();
        let store = Store::open(state.path(), true).unwrap();
        fill(&store, &add_repo(&store, REPO));
        add_repo(&store, "omnios");
        drop(store);
        let server = Self::start(state.path(), OFFLINE).await;
        (state, server)
    }

    fn store(&self) -> &Store {
        self.mirror.store()
    }

    async fn stop(self) {
        self.shutdown.send(()).unwrap();
        self.task.await.unwrap().unwrap();
    }

    async fn connect(&self) -> TcpStream {
        TcpStream::connect(self.address).await.unwrap()
    }

    async fn request(&self, method: &str, path: &str, headers: &str) -> Reply {
        let mut connection = self.connect().await;
        send(&mut connection, method, path, headers).await;
        Reply::read(&mut connection, method == "HEAD").await
    }

    /// Requests something from `REPO`.
    async fn get(&self, path: &str) -> Reply {
        self.request("GET", &format!("/repo/{REPO}/{path}"), "")
            .await
    }

    async fn status(&self, path: &str) -> u16 {
        self.request("GET", path, "").await.status
    }
}

async fn send(connection: &mut TcpStream, method: &str, path: &str, headers: &str) {
    let request = format!("{method} {path} HTTP/1.1\r\nHost: test\r\n{headers}\r\n");
    connection.write_all(request.as_bytes()).await.unwrap();
}

#[derive(Debug, PartialEq)]
struct Reply {
    status: u16,
    head: String,
    body: Vec<u8>,
}

impl Reply {
    async fn read(connection: &mut TcpStream, is_head: bool) -> Self {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(connection.read_u8().await.unwrap());
        }
        let mut reply = Self {
            status: str::from_utf8(&head[9..12]).unwrap().parse().unwrap(),
            head: String::from_utf8(head).unwrap(),
            body: Vec::new(),
        };
        if !is_head && !matches!(reply.status, 204 | 304) {
            let size = reply.header("content-length").unwrap().parse().unwrap();
            reply.body.resize(size, 0);
            connection.read_exact(&mut reply.body).await.unwrap();
        }
        reply
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.head
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
    }
}

#[tokio::test]
async fn stored_files() {
    let (_state, server) = TestServer::new().await;
    let attrs = attrs(BASE);
    let text = "text/plain; charset=utf-8";
    for (path, content, content_type) in [
        ("catalog/1/catalog.attrs", &*attrs, text),
        ("catalog/1/catalog.base.C", BASE, text),
        (MANIFEST_PATH, MANIFEST, text),
        (&MANIFEST_PATH.replace("/0/", "/1/"), MANIFEST, text),
        (FILE_PATH, FILE, "application/data"),
        (&FILE_PATH.replace("/1/", "/0/"), FILE, "application/data"),
    ] {
        for path in [path.to_owned(), format!("omnios/{path}")] {
            let reply = server.get(&path).await;
            assert_eq!(reply.status, 200, "{path}");
            assert!(reply.body == content, "{path}");
            assert_eq!(reply.header("content-type"), Some(content_type));
            assert_eq!(reply.header("content-encoding"), None);
            assert_eq!(reply.header("cache-control"), Some(CACHE_CONTROL));
            let modified = reply.header("last-modified").unwrap();
            assert!(modified == MODIFIED || content == FILE);

            let path = format!("/repo/{REPO}/{path}");
            let head = server.request("HEAD", &path, "").await;
            assert_eq!(head.status, 200);
            for name in ["content-length", "content-type", "last-modified"] {
                assert_eq!(head.header(name), reply.header(name));
            }
            let known = format!("If-Modified-Since: {modified}\r\n");
            assert_eq!(server.request("GET", &path, &known).await.status, 304);
        }
    }
}

#[tokio::test]
async fn caches_have_to_ask_each_time() {
    let (_state, server) = TestServer::new().await;
    let known = format!("If-Modified-Since: {MODIFIED}\r\n");
    for (method, path, headers, status) in [
        ("GET", "catalog/1/catalog.base.C", &*known, 304),
        ("GET", "versions/0", "", 200),
        ("GET", "search/1/x", "", 400),
        ("GET", "search/1/False_2_None_None_nothing", "", 204),
        ("POST", "versions/0", "", 405),
    ] {
        let path = format!("/repo/{REPO}/{path}");
        let reply = server.request(method, &path, headers).await;
        assert_eq!(reply.status, status, "{path}");
        assert_eq!(reply.header("cache-control"), Some(CACHE_CONTROL));
    }
    // Not even a repository
    let reply = server.request("GET", "/", "").await;
    assert_eq!(reply.status, 404);
    assert_eq!(reply.header("cache-control"), Some(CACHE_CONTROL));
}

#[tokio::test]
async fn conditional_requests() {
    let (_state, server) = TestServer::new().await;
    let path = format!("/repo/{REPO}/catalog/1/catalog.base.C");
    for (since, status) in [
        (MODIFIED, 304),
        ("Sun, 20 Dec 2026 22:44:30 GMT", 200),
        ("yesterday", 200),
    ] {
        let header = format!("If-Modified-Since: {since}\r\n");
        for method in ["GET", "HEAD"] {
            let reply = server.request(method, &path, &header).await;
            assert_eq!(reply.status, status, "{since}");
            assert_eq!(reply.header("last-modified"), Some(MODIFIED));
        }
    }

    // Same-second update gets a different ETag and does not falsely return 304.
    let etag_before = server
        .request("GET", &path, "")
        .await
        .header("etag")
        .unwrap()
        .to_owned();
    let inm = format!("If-None-Match: {etag_before}\r\n");
    assert_eq!(server.request("GET", &path, &inm).await.status, 304);

    // The source went back to an older catalog (or same-second replacement).
    let repo = REPO.parse().unwrap();
    let base = sign(json!({"omnios": {"x": [{"version": "1,5.11"}]}}));
    put_catalog(server.store(), &repo, &base, MODIFIED_SECONDS - 1);
    assert_eq!(server.request("GET", &path, &inm).await.status, 200);
    let header = format!("If-Modified-Since: {MODIFIED}\r\n");
    let reply = server.request("GET", &path, &header).await;
    assert_eq!(reply.status, 200);
    let modified = reply.header("last-modified");
    assert_eq!(modified, Some("Sun, 20 Dec 2026 22:44:28 GMT"));
}

#[tokio::test]
async fn generated_documents() {
    let (_state, server) = TestServer::new().await;
    let versions = server.get("versions/0/").await;
    assert!(versions.body.starts_with(b"pkg-server ipsmirror/"));
    assert_eq!(server.get("omnios/versions/0").await.body, versions.body);

    let publisher = json!({"alias": null, "name": "omnios", "packages": [], "repositories": []});
    let publishers = json!({"packages": [], "publishers": [publisher], "version": 1});
    let status = json!({
        "repository": {"publishers": {"omnios": {"status": "online"}}, "status": "online"},
        "version": 1,
    });
    for (path, content_type, expected) in [
        ("publisher/0/", "application/vnd.pkg5.info", &publishers),
        ("publisher/1", "application/vnd.pkg5.info", &publishers),
        ("status/0", "application/json; charset=utf-8", &status),
    ] {
        for path in [path.to_owned(), format!("omnios/{path}")] {
            let reply = server.get(&path).await;
            assert_eq!(
                (reply.status, reply.header("content-type")),
                (200, Some(content_type))
            );
            let body: Value = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(body, *expected);
        }
    }

    // The other repository has no catalog.
    assert_eq!(server.status("/repo/omnios/publisher/0/").await, 503);
    assert_eq!(server.status("/repo/omnios/status/0").await, 200);
}

#[tokio::test]
async fn empty_catalog() {
    let (_state, server) = TestServer::new().await;
    let base = sign(json!({"omnios": {}}));
    let repo = REPO.parse().unwrap();
    put_catalog(server.store(), &repo, &base, MODIFIED_SECONDS);
    for path in [
        "catalog/1/catalog.base.C",
        "omnios/catalog/1/catalog.base.C",
    ] {
        let reply = server.get(path).await;
        assert_eq!((reply.status, reply.body), (200, base.clone()));
    }
}

#[tokio::test]
async fn repos_change_while_serving() {
    let state = tempfile::tempdir().unwrap();
    let server = TestServer::start(state.path(), OFFLINE).await;
    assert_eq!(server.get("versions/0/").await.status, 404);
    let repo: RepoName = REPO.parse().unwrap();
    let sources = Sources {
        main: "http://main.example".to_owned(),
        mirrors: BTreeSet::new(),
    };
    server
        .mirror
        .add_repo(&repo, sources.clone())
        .await
        .unwrap();
    assert_eq!(server.get("versions/0/").await.status, 200);
    fill(server.store(), &repo);
    assert_eq!(server.get(FILE_PATH).await.status, 200);

    // Another one takes over the URLs with the prefix of the publisher.
    let live = server.mirror.repos()[&repo].clone();
    let path = format!("omnios/{FILE_PATH}");
    assert_eq!(server.get(&path).await.status, 200);
    let nested = format!("{REPO}/omnios").parse().unwrap();
    server.mirror.add_repo(&nested, sources).await.unwrap();
    assert_eq!(server.get(&path).await.status, 404);
    server.mirror.remove_repo(&nested).await.unwrap();
    assert_eq!(server.get(&path).await.status, 200);
    assert!(Arc::ptr_eq(&server.mirror.repos()[&repo], &live));

    server.mirror.remove_repo(&repo).await.unwrap();
    for path in ["versions/0/", "catalog/1/catalog.attrs", FILE_PATH] {
        assert_eq!(server.get(path).await.status, 404);
    }
}

/// Whatever the order, the server ends up with what is in the database.
#[tokio::test]
async fn concurrent_changes_of_repos() {
    let state = tempfile::tempdir().unwrap();
    let server = TestServer::start(state.path(), OFFLINE).await;
    let mut changes = JoinSet::new();
    for task in 0..8 {
        let mirror = server.mirror.clone();
        changes.spawn(async move {
            let sources = |main: &str| Sources {
                main: main.to_owned(),
                mirrors: BTreeSet::new(),
            };
            let own = format!("own{task}").parse().unwrap();
            let shared = "shared".parse().unwrap();
            mirror.add_repo(&own, sources("http://new")).await.unwrap();
            for index in 0..50 {
                let main = format!("http://host/{index}");
                mirror.set_sources(&own, sources(&main)).await.unwrap();
                // The other tasks may be faster.
                let _ = mirror.add_repo(&shared, sources("http://old")).await;
                let _ = mirror.set_sources(&shared, sources("http://new")).await;
                let _ = mirror.remove_repo(&shared).await;
                assert_eq!(mirror.repos()[&own].repo.sources().main, main);
            }
        });
    }
    changes.join_all().await;
    let repos = server.mirror.repos();
    let repos: Vec<_> = repos.values().map(|live| live.repo.clone()).collect();
    let stored = server.store().db().repos().unwrap().by_name;
    assert_eq!(repos.len(), 8);
    assert!(repos.iter().eq(stored.values()));
}

#[tokio::test]
async fn not_available() {
    let (_state, server) = TestServer::new().await;
    for path in [
        "file/1/0000000000000000000000000000000000000000",
        "manifest/0/x@1",
        "catalog/1/catalog.summary.C",
        "catalog/1/",
        // Another publisher
        "other/publisher/0",
        "other/catalog/1/catalog.attrs",
        "other/catalog/1/catalog.base.C",
        "other/search/1/False_2_None_None_x",
        "other/status/0",
        &format!("other/{MANIFEST_PATH}"),
        &format!("other/{FILE_PATH}"),
        // Embedded wrong publisher in FMRI
        "manifest/0/pkg%3A%2F%2Fother%2Frelease%2Fname@0.5.11%2C5.11-151060.8%3A20261218T185023Z",
        // Empty/invalid publisher segments
        "/versions/0",
        "bad!pub/versions/0",
        // Hostile
        "catalog/1/../catalog.attrs",
        "catalog/1/..%2F..%2F..%2Fstate.db",
        "catalog/1/../../../../state.db",
        &"x/".repeat(10_000),
    ] {
        let reply = server.get(path).await;
        assert_eq!((reply.status, reply.body.len()), (404, 0), "{path}");
    }
    for path in [
        "file/1/6e779d3fbc2fb8c609481e129b46bbbf131a5bb9",
        "manifest/0/compress%2Fgzip@1.15%2C5.11-151060.0%3A20261022T123735Z",
    ] {
        let reply = server.get(path).await;
        assert_eq!((reply.status, reply.body.len()), (503, 0), "{path}");
    }
    // Without a catalog, nothing is known about these.
    for path in [
        "manifest/0/x@1",
        "catalog/1/catalog.attrs",
        "search/1/False_2_None_None_x",
    ] {
        assert_eq!(server.status(&format!("/repo/omnios/{path}")).await, 503);
    }
    for path in [
        "/",
        "/repo/unknown/versions/0",
        &format!("/repo/omnios/{FILE_PATH}"),
    ] {
        assert_eq!(server.status(path).await, 404, "{path}");
    }
    let path = format!("/repo/{REPO}/{FILE_PATH}");
    assert_eq!(server.request("POST", &path, "").await.status, 405);
}

#[tokio::test]
async fn errors_have_no_details() {
    let (state, server) = TestServer::new().await;
    let path = "repos/omnios%2F151060%2Fcore/catalog/1/catalog.base.C";
    let path = state.path().join(path);
    fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(&path, &path).unwrap();
    let reply = server.get("catalog/1/catalog.base.C").await;
    assert_eq!((reply.status, reply.body.len()), (500, 0));
}

#[tokio::test]
async fn restart() {
    let (state, server) = TestServer::new().await;
    let paths = [
        "publisher/0/",
        "status/0",
        "catalog/1/catalog.attrs",
        MANIFEST_PATH,
        FILE_PATH,
    ];
    let mut before = Vec::new();
    for path in paths {
        before.push(server.get(path).await.body);
    }
    server.stop().await;

    let server = TestServer::start(state.path(), OFFLINE).await;
    for (path, before) in paths.iter().zip(before) {
        assert!(server.get(path).await.body == before, "{path}");
    }
}

#[tokio::test]
async fn parallel_persistent_connections() {
    let (_state, server) = TestServer::new().await;
    let mut clients = JoinSet::new();
    for _ in 0..20 {
        let mut connection = server.connect().await;
        clients.spawn(async move {
            for (path, content) in [("catalog/1/catalog.base.C", BASE), (FILE_PATH, FILE)].repeat(5)
            {
                send(&mut connection, "GET", &format!("/repo/{REPO}/{path}"), "").await;
                assert!(Reply::read(&mut connection, false).await.body == content);
            }
        });
    }
    clients.join_all().await;
}

#[tokio::test]
async fn shutdown_lets_requests_finish() {
    let (_state, server) = TestServer::new().await;
    let _idle = server.connect().await;
    let mut connection = server.connect().await;
    let path = format!("/repo/{REPO}/catalog/1/catalog.base.C");
    send(&mut connection, "GET", &path, "").await;
    let first = connection.read_u8().await.unwrap();
    let address = server.address;
    server.shutdown.send(()).unwrap();

    let mut reply = vec![first];
    connection.read_to_end(&mut reply).await.unwrap();
    assert!(reply.ends_with(BASE));
    server.task.await.unwrap().unwrap();
    assert!(TcpStream::connect(address).await.is_err());
}

/// The paused clock advances when there is nothing else to do.
#[tokio::test(start_paused = true)]
async fn shutdown_does_not_wait_forever() {
    let (_state, server) = TestServer::new().await;
    let mut connection = server.connect().await;
    connection.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();
    // The server has accepted the other connection once this is answered.
    assert_eq!(server.status("/").await, 404);
    let start = Instant::now();
    server.stop().await;
    assert!(start.elapsed() >= SHUTDOWN_TIMEOUT);
}
