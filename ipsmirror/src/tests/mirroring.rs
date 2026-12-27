// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Tests of fetching from fake sources. Timeouts are not waited for, but
//! skipped.

#[path = "../../../crates/ipsmirror-fetch/tests/fake/mod.rs"]
pub mod fake;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::time::Duration;

use ips_catalog::Package;
use tokio::net::TcpSocket;
use tokio::time::{sleep, timeout};

use self::fake::{FakeServer, Reply, skip};
use super::*;
use crate::mirror::{Item, Progress};

pub const ATTRS: &str = "catalog/1/catalog.attrs";
const SMALL: &[u8] = b"a small file";
const MEDIUM: &[u8] = &[b'x'; 100_000];

fn sha1(data: &[u8]) -> String {
    let mut hasher = Hasher::new(HashAlgorithm::Sha1);
    hasher.update(data);
    hasher.finish().value().to_string()
}

fn file_path(content: &[u8]) -> String {
    format!("file/1/{}", sha1(content))
}

fn manifest_path(name: &str) -> String {
    format!("manifest/0/{name}@1%2C5.11%3A20260101T000000Z")
}

/// What a source has: a package for each name, all with the same files.
#[derive(Clone)]
pub struct Site {
    names: Vec<String>,
    files: Vec<Vec<u8>>,
    has_file_sizes: bool,
}

impl Site {
    pub fn new(names: &[&str], files: &[&[u8]]) -> Self {
        Self {
            names: names.iter().map(ToString::to_string).collect(),
            files: files.iter().map(|file| file.to_vec()).collect(),
            has_file_sizes: true,
        }
    }

    fn manifest(&self, name: &str) -> Vec<u8> {
        let mut text =
            format!("set name=pkg.fmri value=pkg://omnios/{name}@1,5.11:20260101T000000Z\n");
        for file in &self.files {
            let hash = sha1(file);
            text += &format!("file {hash} chash={hash} path=x");
            if self.has_file_sizes {
                text += &format!(" pkg.csize={}", file.len());
            }
            text += "\n";
        }
        text.into_bytes()
    }

    fn base(&self) -> Vec<u8> {
        let package = |name: &String| {
            let hash = sha1(&self.manifest(name));
            let version = json!({"version": "1,5.11:20260101T000000Z", "signature-sha-1": hash});
            (name.clone(), json!([version]))
        };
        let packages: Map<_, _> = self.names.iter().map(package).collect();
        sign(json!({"omnios": packages}))
    }

    /// A handler for a fake server.
    fn reply(&self, path: &str) -> Reply {
        let path = path.strip_prefix("/repo/").unwrap();
        let name = self.names.iter().find(|name| manifest_path(name) == path);
        let file = self.files.iter().find(|file| file_path(file) == path);
        let content = match path {
            ATTRS => attrs(&self.base()),
            "catalog/1/catalog.base.C" => self.base(),
            _ => match (name, file) {
                (Some(name), _) => self.manifest(name),
                (_, Some(file)) => file.clone(),
                _ => return Reply::status(404),
            },
        };
        Reply::ok(content).header("Last-Modified", MODIFIED)
    }

    pub async fn start(&self) -> FakeServer {
        let site = self.clone();
        FakeServer::start(move |path| site.reply(path)).await
    }

    async fn start_paused(&self) -> FakeServer {
        let site = self.clone();
        FakeServer::start_paused(move |path| site.reply(path)).await
    }

    /// Stores the catalog and all manifests, but no files.
    fn fill(&self, store: &Store) {
        let repo = REPO.parse().unwrap();
        put_catalog(store, &repo, &self.base(), MODIFIED_SECONDS);
        let repo = store.db().repo(&repo).unwrap();
        for package in store.db().missing_manifests(repo.name()).unwrap() {
            let manifest = self.manifest(package.fmri.stem());
            let writer = written(store, &manifest, MODIFIED_SECONDS);
            store.put_manifest(&repo, &package, writer).unwrap();
        }
    }
}

fn sources(main: &str, mirrors: &[&FakeServer]) -> Sources {
    Sources {
        main: main.to_owned(),
        mirrors: mirrors.iter().map(|mirror| mirror.url.clone()).collect(),
    }
}

/// Starts a server for `REPO`, which already has the metadata of `site`.
async fn start(
    settings: &str,
    site: Option<&Site>,
    main: &str,
    mirrors: &[&FakeServer],
) -> (TempDir, TestServer) {
    let fill = |store: &Store| {
        if let Some(site) = site {
            site.fill(store);
        }
    };
    start_with(settings, &sources(main, mirrors), fill).await
}

/// Starts a server that only has the catalog of `site`, and fetches the manifests.
async fn start_with_catalog(
    settings: &str,
    site: &Site,
    main: &FakeServer,
) -> (TempDir, TestServer) {
    let repo = REPO.parse().unwrap();
    let fill = |store: &Store| put_catalog(store, &repo, &site.base(), MODIFIED_SECONDS);
    start_with(settings, &sources(&main.url, &[]), fill).await
}

/// Starts a server for `REPO`, after calling a function with its store.
async fn start_with(
    settings: &str,
    sources: &Sources,
    fill: impl FnOnce(&Store),
) -> (TempDir, TestServer) {
    let state = tempfile::tempdir().unwrap();
    let store = Store::open(state.path(), true).unwrap();
    let repo = REPO.parse().unwrap();
    drop(store.add_repo(&repo, sources).unwrap());
    fill(&store);
    drop(store);
    let server = TestServer::start(state.path(), settings).await;
    (state, server)
}

/// A source that refuses connections. Its port is not used by anything else, as
/// long as this exists.
pub struct Unreachable {
    pub url: String,
    _socket: TcpSocket,
}

impl Unreachable {
    pub fn new() -> Self {
        let socket = TcpSocket::new_v4().unwrap();
        socket.bind(([127, 0, 0, 1], 0).into()).unwrap();
        Self {
            url: format!("http://{}/repo", socket.local_addr().unwrap()),
            _socket: socket,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Outcome {
    status: u16,
    /// `None` if the response was aborted, so that clients know.
    body: Option<Vec<u8>>,
}

impl Outcome {
    fn complete(body: &[u8]) -> Self {
        Self {
            status: 200,
            body: Some(body.to_vec()),
        }
    }
}

/// Reads what is left of a response, whose first bytes were read before.
async fn finish(mut connection: TcpStream, mut reply: Vec<u8>) -> Outcome {
    let end = timeout(Duration::from_secs(60), connection.read_to_end(&mut reply));
    let ended = end.await.expect("response does not end").is_ok();
    let length = reply.windows(4).position(|end| end == b"\r\n\r\n").unwrap();
    let body = reply.split_off(length + 4);
    let head = String::from_utf8(reply).unwrap().to_lowercase();
    let body = if head.contains("transfer-encoding: chunked") {
        unchunk(&body)
    } else if let Some((_, length)) = head.split_once("content-length: ") {
        let length: usize = length.lines().next().unwrap().parse().unwrap();
        assert!(body.len() <= length);
        (body.len() == length).then_some(body)
    } else {
        ended.then_some(body)
    };
    Outcome {
        status: head[9..12].parse().unwrap(),
        body,
    }
}

fn unchunk(mut data: &[u8]) -> Option<Vec<u8>> {
    let mut content = Vec::new();
    loop {
        let end = data.windows(2).position(|end| end == b"\r\n")?;
        let size = usize::from_str_radix(str::from_utf8(&data[..end]).unwrap(), 16).unwrap();
        let chunk = data.get(end + 2..end + 4 + size)?;
        if size == 0 {
            return Some(content);
        }
        content.extend_from_slice(&chunk[..size]);
        data = &data[end + 4 + size..];
    }
}

impl TestServer {
    async fn open(&self, path: &str) -> TcpStream {
        let mut connection = self.connect().await;
        let path = format!("/repo/{REPO}/{path}");
        send(&mut connection, "GET", &path, "Connection: close\r\n").await;
        connection
    }

    /// Unlike `get`, this copes with aborted responses.
    async fn try_get(&self, path: &str) -> Outcome {
        finish(self.open(path).await, Vec::new()).await
    }

    /// Requests something in the background.
    async fn spawn_get(&self, path: &str) -> JoinHandle<Outcome> {
        tokio::spawn(finish(self.open(path).await, Vec::new()))
    }

    /// Requests a file until the response is complete, as clients do.
    async fn retry_get(&self, path: &str) -> Outcome {
        for _ in 0..10 {
            let outcome = self.try_get(path).await;
            if outcome.body.is_some() {
                return outcome;
            }
        }
        panic!("no complete response");
    }

    async fn set_sources(&self, main: &str) {
        let repo = REPO.parse().unwrap();
        self.mirror
            .set_sources(&repo, sources(main, &[]))
            .await
            .unwrap();
    }

    fn has_file(&self, content: &[u8]) -> bool {
        let name = sha1(content).parse().unwrap();
        self.store()
            .disk()
            .files()
            .any(|file| file.unwrap().key.unwrap().name == name)
    }

    fn missing_manifests(&self) -> Vec<Package> {
        self.store()
            .db()
            .missing_manifests(&REPO.parse().unwrap())
            .unwrap()
    }

    fn last_error(&self) -> Option<String> {
        let state = self.store().db().refresh_state(&REPO.parse().unwrap());
        state.unwrap().last_error
    }
}

fn temporary_files(state: &TempDir) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(state.path().join("tmp")).unwrap();
    entries.map(|entry| entry.unwrap().path()).collect()
}

/// The paths requested from a source so far, without those of probes.
pub fn requests(source: &FakeServer) -> Vec<String> {
    let paths = source.requests().into_iter().map(|head| {
        let path = head.split(' ').nth(1).unwrap();
        path.strip_prefix("/repo/").unwrap().to_owned()
    });
    paths.filter(|path| path != "versions/0/").collect()
}

pub async fn until(condition: impl Fn() -> bool) {
    let reached = async {
        while !condition() {
            sleep(Duration::from_millis(1)).await;
        }
    };
    let limit = Duration::from_secs(60);
    timeout(limit, reached).await.expect("does not happen");
}

/// Gives something that must not happen the time to do so.
async fn settle() {
    sleep(Duration::from_millis(30)).await;
}

/// Fails if this has to wait for a timeout.
async fn promptly<T>(future: impl Future<Output = T>) -> T {
    let limit = Duration::from_millis(4500);
    timeout(limit, future).await.expect("takes too long")
}

#[tokio::test]
async fn everything_is_fetched_once_and_kept() {
    let site = Site::new(&["a", "b"], &[SMALL]);
    let main = site.start().await;
    let (state, server) = start("", None, &main.url, &[]).await;

    let base = site.base();
    let file = file_path(SMALL);
    let publisher = server.get("publisher/0/").await;
    assert_eq!(publisher.status, 200);
    let expected = [
        (ATTRS.to_owned(), attrs(&base)),
        ("catalog/1/catalog.base.C".to_owned(), base),
        (manifest_path("a"), site.manifest("a")),
        (manifest_path("b"), site.manifest("b")),
        (file, SMALL.to_vec()),
        ("publisher/0/".to_owned(), publisher.body),
    ];
    for (path, content) in &expected {
        let reply = server.get(path).await;
        assert_eq!(reply.body, *content, "{path}");
        assert_eq!(reply.header("cache-control"), Some(CACHE_CONTROL));
    }
    until(|| server.missing_manifests().is_empty()).await;
    let reply = server.get(ATTRS).await;
    assert_eq!(reply.header("last-modified"), Some(MODIFIED));
    let requested = requests(&main);
    for path in requested
        .iter()
        .filter(|path| !path.starts_with("manifest"))
    {
        let count = requested.iter().filter(|other| *other == path).count();
        assert_eq!(count, 1, "{path}");
    }
    server.stop().await;

    let down = Unreachable::new();
    for settings in ["", OFFLINE] {
        let server = TestServer::start(state.path(), settings).await;
        server.set_sources(&down.url).await;
        for (path, content) in &expected {
            let reply = promptly(server.get(path)).await;
            assert_eq!(reply.body, *content, "{path}");
        }
        server.stop().await;
    }
}

#[tokio::test]
async fn simultaneous_requests_share_a_download() {
    let site = Site::new(&["a"], &[SMALL]);
    let main = site.start_paused().await;
    let (_state, server) = start("", Some(&site), &main.url, &[]).await;
    let mut clients = Vec::new();
    for _ in 0..20 {
        clients.push(server.spawn_get(&file_path(SMALL)).await);
    }
    until(|| requests(&main).len() == 1).await;
    settle().await;
    main.reply(100);
    for client in clients {
        assert_eq!(client.await.unwrap(), Outcome::complete(SMALL));
    }
    assert_eq!(
        server.try_get(&file_path(SMALL)).await,
        Outcome::complete(SMALL)
    );
    assert_eq!(requests(&main), [file_path(SMALL)]);
}

#[tokio::test]
async fn download_continues_without_clients() {
    let site = Site::new(&["a"], &[MEDIUM]);
    let slow = site.clone();
    let main = FakeServer::start_paused(move |path| slow.reply(path).slow(0, 0)).await;
    let (_state, server) = start("", Some(&site), &main.url, &[]).await;

    let mut gone = server.open(&file_path(MEDIUM)).await;
    // The headers and half of the content.
    main.reply(3);
    let mut start = vec![0; 40_000];
    gone.read_exact(&mut start).await.unwrap();
    drop(gone);
    let mut late = server.open(&file_path(MEDIUM)).await;
    late.read_exact(&mut start).await.unwrap();
    settle().await;
    assert!(!server.has_file(MEDIUM));

    main.reply(2);
    until(|| server.has_file(MEDIUM)).await;
    assert_eq!(finish(late, start).await, Outcome::complete(MEDIUM));
    assert_eq!(requests(&main).len(), 1);
}

/// A package is signed again, and its file compressed again, during a download.
#[tokio::test]
async fn file_changes_during_a_download() {
    let (old, new) = (MEDIUM, &[b'y'; 90_000][..]);
    let path = file_path(SMALL);
    let fill = |store: &Store, file: &[u8]| {
        let fmri = "pkg://omnios/a@1,5.11:20260101T000000Z";
        let (hash, chash) = (sha1(SMALL), sha1(file));
        let manifest =
            format!("set name=pkg.fmri value={fmri}\nfile {hash} chash={chash} path=x\n");
        let digest = sha1(manifest.as_bytes());
        let version = json!({"version": "1,5.11:20260101T000000Z", "signature-sha-1": digest});
        let base = sign(json!({"omnios": {"a": [version]}}));
        let repo = REPO.parse().unwrap();
        put_catalog(store, &repo, &base, MODIFIED_SECONDS);
        let package = store.db().missing_manifests(&repo).unwrap().remove(0);
        let writer = written(store, manifest.as_bytes(), MODIFIED_SECONDS);
        let repo = store.db().repo(&repo).unwrap();
        store.put_manifest(&repo, &package, writer).unwrap();
    };
    let has_new = Arc::new(AtomicBool::new(false));
    let main = FakeServer::start_paused({
        let has_new = has_new.clone();
        move |_| {
            Reply::ok(if has_new.load(Ordering::Relaxed) {
                new
            } else {
                old
            })
            .slow(0, 0)
        }
    })
    .await;
    let sources = sources(&main.url, &[]);
    let (_state, server) = start_with("", &sources, |store| fill(store, old)).await;

    let mut first = server.open(&path).await;
    main.reply(3);
    let mut start = vec![0; 40_000];
    first.read_exact(&mut start).await.unwrap();

    fill(server.store(), new);
    has_new.store(true, Ordering::Relaxed);
    let repo = REPO.parse().unwrap();
    let wanted = server
        .store()
        .wanted_file(&repo, &sha1(SMALL).parse().unwrap());
    let later = [server.spawn_get(&path).await, server.spawn_get(&path).await];
    until(|| requests(&main).len() == 2).await;
    settle().await;
    main.reply(100);
    assert_eq!(finish(first, start).await, Outcome::complete(old));
    for client in later {
        assert_eq!(client.await.unwrap(), Outcome::complete(new));
    }

    // The same for one that has looked before the file was stored.
    let live = server.mirror.repos()[&repo].clone();
    let mut progress = live.fetch(Item::File(wanted.unwrap().unwrap().into()));
    let stored = progress.wait_for(|progress| matches!(progress, Progress::Stored));
    assert!(stored.await.is_ok());
    assert_eq!(requests(&main).len(), 2);
}

#[tokio::test]
async fn slow_clients_do_not_matter() {
    // More than fits into socket buffers.
    let content: Vec<u8> = (0..2_000_000_u32).flat_map(u32::to_le_bytes).collect();
    let site = Site::new(&["a"], &[&content]);
    let main = site.start_paused().await;
    let (_state, server) = start("", Some(&site), &main.url, &[]).await;

    let socket = TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(4096).unwrap();
    let mut slow = socket.connect(server.address).await.unwrap();
    let path = format!("/repo/{REPO}/{}", file_path(&content));
    send(&mut slow, "GET", &path, "Connection: close\r\n").await;
    let fast = server.spawn_get(&file_path(&content)).await;
    settle().await;
    main.reply(1);

    let first = slow.read_u8().await.unwrap();
    assert!(fast.await.unwrap() == Outcome::complete(&content));
    until(|| server.has_file(&content)).await;
    assert!(finish(slow, vec![first]).await == Outcome::complete(&content));
    assert_eq!(requests(&main).len(), 1);
}

#[tokio::test]
async fn bad_sources() {
    check_bad_sources(true).await;
}

#[tokio::test]
async fn bad_sources_and_unknown_size() {
    check_bad_sources(false).await;
}

/// Whatever goes wrong, clients can tell a bad response from a good one.
async fn check_bad_sources(has_file_sizes: bool) {
    let site = Site {
        has_file_sizes,
        ..Site::new(&["a"], &[MEDIUM])
    };
    let corrupt = move || Reply::ok([&MEDIUM[1..], b"y"].concat());
    let good = site.start().await;
    let corrupt_mirror = FakeServer::start(move |_| corrupt()).await;
    let unsized_mirror = FakeServer::start(move |_| corrupt().without_length()).await;
    let short = FakeServer::start(move |_| Reply::ok(&MEDIUM[1..])).await;
    let empty = FakeServer::start(|_| Reply::ok("")).await;
    let long = FakeServer::start(move |_| Reply::ok(vec![b'x'; MEDIUM.len() + 1])).await;
    let truncated = FakeServer::start(move |_| Reply::ok(MEDIUM).truncated()).await;
    let cut_off = FakeServer::start(move |_| Reply::ok(&MEDIUM[1..]).without_length()).await;
    let missing = FakeServer::start(|_| Reply::status(404)).await;
    let bad = [
        &corrupt_mirror,
        &unsized_mirror,
        &short,
        &empty,
        &long,
        &truncated,
        &cut_off,
        &missing,
    ];

    // Mirrors that were not tried yet go first.
    let (_state, server) = start("", Some(&site), &good.url, &bad).await;
    let path = file_path(MEDIUM);
    let requested = server.spawn_get(&path).await;
    assert!(server.retry_get(&path).await == Outcome::complete(MEDIUM));
    let first = requested.await.unwrap();
    assert!(first.body.is_none_or(|body| body == MEDIUM));
    for source in bad.into_iter().chain([&good]) {
        assert_eq!(requests(source), [&*path]);
    }

    for source in bad {
        let (_state, server) = start("", Some(&site), &source.url, &[]).await;
        let outcome = server.try_get(&path).await;
        assert!(outcome.status != 200 || outcome.body.is_none());
        assert!(!server.has_file(MEDIUM));
    }
}

/// They cannot tell the end of a response from its failure.
#[tokio::test]
async fn old_clients_do_not_get_files_of_unknown_size() {
    let site = Site {
        has_file_sizes: false,
        ..Site::new(&["a"], &[SMALL])
    };
    for (content, has_length, status) in [
        (&b"wrong"[..], false, "503"),
        (b"", true, "503"),
        (SMALL, false, "200"),
    ] {
        let reply = move || match has_length {
            true => Reply::ok(content),
            false => Reply::ok(content).without_length(),
        };
        let main = FakeServer::start(move |_| reply()).await;
        let (_state, server) = start("", Some(&site), &main.url, &[]).await;
        let mut connection = server.connect().await;
        let request = format!("GET /repo/{REPO}/{} HTTP/1.0\r\n\r\n", file_path(SMALL));
        connection.write_all(request.as_bytes()).await.unwrap();
        let mut reply = String::new();
        connection.read_to_string(&mut reply).await.unwrap();
        assert!(reply[9..].starts_with(status), "{reply}");
        assert_eq!(
            reply.ends_with(str::from_utf8(SMALL).unwrap()),
            status == "200"
        );
    }
}

#[tokio::test]
async fn refused_or_unavailable() {
    let site = Site::new(&["a"], &[SMALL]);
    let unknown = file_path(b"unknown");
    let known = [file_path(SMALL), manifest_path("a")];
    for (status, expected) in [(404, 404), (403, 404), (500, 503), (503, 503)] {
        let main = FakeServer::start(move |_| Reply::status(status)).await;
        let (_state, server) = start("", None, &main.url, &[]).await;
        // Only the catalog, thus the file is unknown.
        let repo = REPO.parse().unwrap();
        put_catalog(server.store(), &repo, &site.base(), MODIFIED_SECONDS);
        assert_eq!(server.try_get(&known[1]).await.status, expected);
        assert_eq!(server.try_get(&manifest_path("b")).await.status, 404);
        // Caches must not keep this, as the file is known later.
        for method in ["GET", "HEAD"] {
            let path = format!("/repo/{REPO}/{}", known[0]);
            let reply = server.request(method, &path, "").await;
            assert_eq!(reply.status, 404);
            assert_eq!(reply.header("cache-control"), Some(CACHE_CONTROL));
        }
        assert!(
            requests(&main)
                .iter()
                .all(|path| *path == known[1].to_lowercase())
        );

        site.fill(server.store());
        let files = || {
            let requests = requests(&main);
            requests
                .iter()
                .filter(|path| path.starts_with("file"))
                .count()
        };
        assert_eq!(server.try_get(&unknown).await.status, 404);
        assert_eq!(files(), 0);
        assert_eq!(server.try_get(&known[0]).await.status, expected);
        assert!(files() > 0);
    }

    let down = Unreachable::new();
    let (_state, server) = start("", Some(&site), &down.url, &[]).await;
    for _ in 0..3 {
        let reply = promptly(server.try_get(&known[0])).await;
        assert_eq!(reply.status, 503);
    }
    assert_eq!(server.try_get(&unknown).await.status, 404);

    // Mirrors are enough for files.
    let mirror = site.start().await;
    let (_state, server) = start("", Some(&site), &down.url, &[&mirror]).await;
    assert_eq!(server.try_get(&known[0]).await, Outcome::complete(SMALL));
}

#[tokio::test]
async fn catalog_checks() {
    let version = Arc::new(AtomicU16::new(0));
    let sites = [Site::new(&["a"], &[]), Site::new(&["a", "b"], &[])];
    let main = {
        let (version, sites) = (version.clone(), sites.clone());
        FakeServer::start(move |path| match version.load(Ordering::Relaxed) {
            304 if path.ends_with("attrs") => Reply::status(304),
            500 => Reply::status(500),
            // The same time each time, so changes are found by content.
            number => sites[usize::from(number % 2)].reply(path),
        })
        .await
    };
    let (state, server) = start("", None, &main.url, &[]).await;
    let catalogs = sites.map(|site| Outcome::complete(&attrs(&site.base())));
    let expect = async |requested: usize, catalog: &Outcome| {
        for _ in 0..3 {
            assert_eq!(server.try_get(ATTRS).await, *catalog);
        }
        until(|| server.missing_manifests().is_empty()).await;
        let requests = requests(&main);
        let attrs = requests.iter().filter(|path| *path == ATTRS).count();
        let parts = requests
            .iter()
            .filter(|path| path.starts_with("catalog/"))
            .count()
            - attrs;
        assert_eq!(attrs, requested);
        parts
    };
    assert_eq!(expect(1, &catalogs[0]).await, 1);
    version.store(1, Ordering::Relaxed);
    skip(290).await;
    assert_eq!(expect(1, &catalogs[0]).await, 1);
    skip(20).await;
    assert_eq!(expect(2, &catalogs[1]).await, 2);

    // Not changed, which the source can say in two ways.
    skip(301).await;
    assert_eq!(expect(3, &catalogs[1]).await, 2);
    version.store(304, Ordering::Relaxed);
    skip(301).await;
    assert_eq!(expect(4, &catalogs[1]).await, 2);
    let conditional = || -> Vec<_> {
        let since = format!("if-modified-since: {}", MODIFIED.to_lowercase());
        let requests = main.requests().into_iter();
        let attrs = requests.filter(|head| head.contains("attrs"));
        attrs.map(|head| head.contains(&since)).collect()
    };
    assert_eq!(conditional(), [false, true, true, true]);
    assert_eq!(server.last_error(), None);

    // The cooldown also applies to failures. The source gets a second chance.
    version.store(500, Ordering::Relaxed);
    skip(301).await;
    assert_eq!(expect(6, &catalogs[1]).await, 2);
    let error = server.last_error().unwrap();
    assert!(error.contains("500"), "{error}");
    version.store(0, Ordering::Relaxed);
    skip(290).await;
    assert_eq!(expect(6, &catalogs[1]).await, 2);
    skip(20).await;
    assert_eq!(expect(7, &catalogs[0]).await, 3);
    assert_eq!(server.last_error(), None);

    // The stored catalog is lost, so that "not modified" would not help.
    fs::remove_dir_all(state.path().join("repos/omnios%2F151060%2Fcore/catalog")).unwrap();
    skip(301).await;
    assert_eq!(expect(8, &catalogs[0]).await, 4);
    assert_eq!(conditional()[4..], [true, true, false, false]);
}

/// There is no cooldown for its replacement.
#[tokio::test]
async fn damaged_catalog() {
    let site = Site::new(&["a"], &[]);
    let main = site.start_paused().await;
    let (state, server) = start("", None, &main.url, &[]).await;
    // Two files and a manifest.
    main.reply(3);
    assert_eq!(server.try_get(ATTRS).await.status, 200);
    until(|| server.missing_manifests().is_empty()).await;

    let base = "catalog/1/catalog.base.C";
    let live = server.mirror.repos()[&REPO.parse().unwrap()].clone();
    for (path, others) in [(ATTRS, 0), (base, 0), (ATTRS, 10), (base, 10)] {
        let before = requests(&main).len();
        fs::remove_dir_all(state.path().join("repos/omnios%2F151060%2Fcore/catalog")).unwrap();
        // All of these find the old check before any can replace it.
        let mut refreshes = JoinSet::new();
        for _ in 0..others {
            let live = live.clone();
            refreshes.spawn(async move { live.refresh_if_due().await });
        }
        let client = server.spawn_get(path).await;
        until(|| requests(&main).len() == before + 1).await;
        settle().await;
        main.reply(2);
        assert_eq!(promptly(client).await.unwrap().status, 200);
        for result in promptly(refreshes.join_all()).await {
            result.unwrap();
        }
        assert_eq!(requests(&main).len(), before + 2);
    }
    let requests = main.requests();
    assert!(!requests.iter().any(|head| head.contains("if-modified")));
}

/// The source has the same package from two publishers, who have compressed the
/// same file in different ways. Each also has a file of its own.
#[tokio::test]
async fn one_publisher_per_repo() {
    let shared = file_path(SMALL);
    let compressed = |publisher: &str| format!("compressed by {publisher}").into_bytes();
    let manifest = move |publisher: &str| {
        let fmri = format!("pkg://{publisher}/a@1,5.11:20260101T000000Z");
        let (shared, chash) = (sha1(SMALL), sha1(&compressed(publisher)));
        let own = sha1(publisher.as_bytes());
        format!(
            "set name=pkg.fmri value={fmri}\nfile {shared} chash={chash} path=x\n\
            file {own} chash={own} path=y\n"
        )
        .into_bytes()
    };
    let base = move |publishers: &[&str]| {
        let packages = publishers.iter().map(|publisher| {
            let hash = sha1(&manifest(publisher));
            let version = json!({"version": "1,5.11:20260101T000000Z", "signature-sha-1": hash});
            (publisher.to_string(), json!({"a": [version]}))
        });
        sign(packages.collect::<Map<_, _>>().into())
    };
    let main = FakeServer::start(move |path| {
        let path = path.strip_prefix("/repo/").unwrap();
        let (publishers, path) = match path.split_once('/').unwrap() {
            ("one", path) => (&["one"][..], path),
            ("two", path) => (&["two"][..], path),
            _ => (&["one", "two"][..], path),
        };
        Reply::ok(match path {
            ATTRS => attrs(&base(publishers)),
            "catalog/1/catalog.base.C" => base(publishers),
            _ if path.starts_with("file/") => compressed(publishers[0]),
            _ => manifest(publishers[0]),
        })
    })
    .await;
    let (_state, server) = start("", None, &main.url, &[]).await;
    // Asking again would not help, unless an admin does it.
    for _ in 0..3 {
        assert_eq!(server.try_get(ATTRS).await.status, 503);
    }
    assert_eq!(requests(&main).len(), 2);
    let error = server.last_error().unwrap();
    assert!(error.contains("http://host/repo/one"), "{error}");
    let refreshed = server.mirror.refresh(&REPO.parse().unwrap()).await;
    assert_eq!(refreshed.unwrap_err().to_string(), error);
    assert_eq!(requests(&main).len(), 4);

    let path = manifest_path("a");
    for (publisher, other) in [("one", "two"), ("two", "one")] {
        server
            .set_sources(&format!("{}/{publisher}", main.url))
            .await;
        // The first request waits for the new catalog.
        let expected = Outcome::complete(&attrs(&base(&[publisher])));
        let prefixed = format!("{publisher}/{ATTRS}");
        assert_eq!(server.try_get(&prefixed).await, expected);
        let expected = Outcome::complete(&manifest(publisher));
        for path in [&path, &format!("{publisher}/{path}")] {
            assert_eq!(server.try_get(path).await, expected);
        }
        let expected = Outcome::complete(&compressed(publisher));
        let prefixed = format!("{publisher}/{shared}");
        for path in [&shared, &prefixed] {
            assert_eq!(server.try_get(path).await, expected);
        }
        let requests = requests(&main);
        assert_eq!(requests.iter().filter(|path| **path == prefixed).count(), 1);
        for path in [ATTRS, &path, "search/1/x"] {
            let path = format!("{other}/{path}");
            assert_eq!(server.try_get(&path).await.status, 404, "{path}");
        }
        let foreign = file_path(other.as_bytes());
        assert_eq!(server.try_get(&foreign).await.status, 404);
        let versions = format!("{other}/versions/0");
        assert_eq!(server.try_get(&versions).await.status, 200);
    }
    // The catalog of another repository is kept if this one becomes ambiguous.
    server.set_sources(&main.url).await;
    let expected = Outcome::complete(&attrs(&base(&["two"])));
    assert_eq!(server.try_get(ATTRS).await, expected);
}

#[tokio::test]
async fn slow_check() {
    let old = Site::new(&["a"], &[]);
    let new = Site::new(&["a", "b"], &[]);
    let [old_attrs, new_attrs] = [&old, &new].map(|site| Outcome::complete(&attrs(&site.base())));
    let main = new.start_paused().await;
    let (_state, server) = start("", Some(&old), &main.url, &[]).await;
    let mut clients = Vec::new();
    for _ in 0..5 {
        clients.push(server.spawn_get(ATTRS).await);
    }
    until(|| requests(&main).len() == 1).await;
    settle().await;
    skip(4).await;
    settle().await;
    assert!(clients.iter().all(|client| !client.is_finished()));
    skip(1).await;
    for client in clients {
        assert_eq!(promptly(client).await.unwrap(), old_attrs);
    }
    // The check goes on, but nobody waits for it any more.
    assert_eq!(promptly(server.try_get(ATTRS)).await, old_attrs);
    main.reply(100);
    until(|| server.missing_manifests().is_empty() && requests(&main).len() > 2).await;
    assert_eq!(server.try_get(ATTRS).await, new_attrs);
    assert_eq!(
        requests(&main).iter().filter(|path| *path == ATTRS).count(),
        1
    );
}

#[tokio::test]
async fn never_wait_for_checks() {
    let old = Site::new(&["a"], &[]);
    let new = Site::new(&["a", "b"], &[]);
    let main = new.start_paused().await;
    let settings = "refresh_timeout = 0";
    let (_state, server) = start(settings, Some(&old), &main.url, &[]).await;
    for _ in 0..2 {
        let outcome = promptly(server.try_get(ATTRS)).await;
        assert_eq!(outcome, Outcome::complete(&attrs(&old.base())));
        until(|| requests(&main).len() == 1).await;
    }
    main.reply(100);
    until(|| requests(&main).contains(&manifest_path("b").to_lowercase())).await;
    let outcome = server.try_get(ATTRS).await;
    assert_eq!(outcome, Outcome::complete(&attrs(&new.base())));

    let main = new.start_paused().await;
    let (_state, server) = start(settings, None, &main.url, &[]).await;
    assert_eq!(server.try_get(ATTRS).await.status, 503);
}

#[tokio::test]
async fn first_catalog() {
    let site = Site::new(&["a"], &[]);
    for path in [
        ATTRS,
        "catalog/1/catalog.base.C",
        "publisher/0",
        &manifest_path("a"),
    ] {
        let main = site.start_paused().await;
        let (_state, server) = start("", None, &main.url, &[]).await;
        let client = server.spawn_get(path).await;
        until(|| requests(&main).len() == 1).await;
        main.reply(100);
        assert_eq!(client.await.unwrap().status, 200, "{path}");

        let main = site.start_paused().await;
        let (_state, server) = start("", None, &main.url, &[]).await;
        let client = server.spawn_get(path).await;
        until(|| requests(&main).len() == 1).await;
        settle().await;
        skip(5).await;
        assert_eq!(promptly(client).await.unwrap().status, 503, "{path}");
        assert_eq!(promptly(server.try_get(path)).await.status, 503);
    }

    // Without a catalog, there is no cooldown after a failure.
    let works = Arc::new(AtomicBool::new(false));
    let main = {
        let works = works.clone();
        FakeServer::start(move |path| match works.load(Ordering::Relaxed) {
            true => site.reply(path),
            false => Reply::status(500),
        })
        .await
    };
    let (_state, server) = start("", None, &main.url, &[]).await;
    assert_eq!(server.try_get(ATTRS).await.status, 503);
    works.store(true, Ordering::Relaxed);
    assert_eq!(server.try_get(ATTRS).await.status, 200);
}

#[tokio::test]
async fn outage() {
    let content = b"not stored";
    let site = Site::new(&["a"], &[SMALL, content]);
    let expected = Outcome::complete(&attrs(&site.base()));
    // Accepts connections, but never responds.
    let main = site.start_paused().await;
    let (_state, server) = start("", Some(&site), &main.url, &[]).await;
    let client = server.spawn_get(ATTRS).await;
    until(|| requests(&main).len() == 1).await;
    settle().await;
    skip(5).await;
    assert_eq!(promptly(client).await.unwrap(), expected);
    assert_eq!(promptly(server.try_get(ATTRS)).await, expected);
    // Now the fetch engine gives up too.
    skip(5).await;
    until(|| server.last_error().is_some()).await;

    let before = requests(&main).len();
    let error = server.last_error();
    skip(301).await;
    for _ in 0..3 {
        assert_eq!(promptly(server.try_get(ATTRS)).await, expected);
        assert_eq!(
            promptly(server.try_get(&manifest_path("a"))).await.status,
            200
        );
        assert_eq!(
            promptly(server.try_get(&file_path(content))).await.status,
            503
        );
    }
    assert_eq!(requests(&main).len(), before);
    // Not even an attempt was made.
    assert_eq!(server.last_error(), error);

    main.reply(100);
    // Until a probe is answered.
    let mut outcome = server.try_get(&file_path(content)).await;
    for _ in 0..100 {
        if outcome.status == 200 {
            break;
        }
        settle().await;
        skip(10).await;
        outcome = server.try_get(&file_path(content)).await;
    }
    assert_eq!(outcome, Outcome::complete(content));
}

/// Clients that only ask for the catalog, and admins, make no request to a source
/// that is down. It still has to be noticed that the source is back.
#[tokio::test]
async fn catalog_checks_have_a_source_probed() {
    let old = Site::new(&["a"], &[]);
    let new = Site::new(&["a", "b"], &[]);
    let repo: RepoName = REPO.parse().unwrap();
    for by_admin in [false, true] {
        let main = new.start_paused().await;
        let (_state, server) = start("", Some(&old), &main.url, &[]).await;
        let client = server.spawn_get(ATTRS).await;
        until(|| requests(&main).len() == 1).await;
        skip(10).await;
        client.await.unwrap();
        until(|| server.last_error().is_some()).await;

        // The first probe times out, and no other follows by itself.
        until(|| main.requests().len() == 2).await;
        for _ in 0..5 {
            skip(301).await;
            settle().await;
        }
        assert_eq!(main.requests().len(), 2);

        main.reply(100);
        if by_admin {
            let error = server.mirror.refresh(&repo).await.unwrap_err();
            assert!(error.to_string().contains("is down"), "{error}");
        } else {
            let expected = Outcome::complete(&attrs(&old.base()));
            assert_eq!(promptly(server.try_get(ATTRS)).await, expected);
        }
        until(|| main.requests().len() == 3).await;
        settle().await;
        let expected = Outcome::complete(&attrs(&new.base()));
        assert_eq!(promptly(server.try_get(ATTRS)).await, expected);
    }
}

#[tokio::test]
async fn forced_refresh() {
    let site = Site::new(&["a"], &[]);
    let main = site.start_paused().await;
    let (_state, server) = start("", None, &main.url, &[]).await;
    let repo: RepoName = REPO.parse().unwrap();
    let refresh = || {
        let (mirror, repo) = (server.mirror.clone(), repo.clone());
        tokio::spawn(async move { mirror.refresh(&repo).await })
    };
    let both = [refresh(), refresh()];
    until(|| requests(&main).len() == 1).await;
    main.reply(100);
    for result in both {
        result.await.unwrap().unwrap();
    }
    refresh().await.unwrap().unwrap();
    let count = requests(&main).iter().filter(|path| *path == ATTRS).count();
    assert_eq!(count, 2);
    // A source that reuses a date could claim that nothing has changed.
    let requests = main.requests();
    assert!(!requests.iter().any(|head| head.contains("if-modified")));

    until(|| server.missing_manifests().is_empty()).await;
    let down = Unreachable::new();
    server.set_sources(&down.url).await;
    let error = refresh().await.unwrap().unwrap_err().to_string();
    assert!(
        error.contains("127.0.0.1") && error.contains("refused"),
        "{error}"
    );
    assert_eq!(server.last_error(), Some(error));
    let error = server
        .mirror
        .refresh(&"x".parse().unwrap())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("unknown repository"));
}

/// Damage that keeps the size of a file is not noticed otherwise.
#[tokio::test]
async fn forced_refresh_repairs_the_catalog() {
    let site = Site::new(&["a"], &[]);
    let bad_base = Arc::new(AtomicBool::new(false));
    let main = FakeServer::start({
        let (site, bad_base) = (site.clone(), bad_base.clone());
        move |path| match path.ends_with("catalog.base.C") && bad_base.load(Ordering::Relaxed) {
            true => Reply::ok("{}"),
            false => site.reply(path),
        }
    })
    .await;
    let (state, server) = start("", Some(&site), &main.url, &[]).await;
    let repo: RepoName = REPO.parse().unwrap();
    let repo_dir = state.path().join("repos/omnios%2F151060%2Fcore/catalog");
    let base_path = || {
        let dir = fs::read_dir(&repo_dir).unwrap().next().unwrap().unwrap();
        dir.path().join("catalog.base.C")
    };
    let mut damaged = site.base();
    damaged[5] ^= 1;

    fs::write(base_path(), &damaged).unwrap();
    server.mirror.refresh(&repo).await.unwrap();
    assert_eq!(fs::read(base_path()).unwrap(), site.base());

    fs::remove_file(base_path()).unwrap();
    server.mirror.refresh(&repo).await.unwrap();
    assert_eq!(fs::read(base_path()).unwrap(), site.base());

    bad_base.store(true, Ordering::Relaxed);
    let error = server.mirror.refresh(&repo).await.unwrap_err();
    assert_eq!(server.last_error(), Some(error.to_string()));
    assert_eq!(fs::read(base_path()).unwrap(), site.base());
}

#[tokio::test]
async fn incomplete_catalog_is_not_stored() {
    let old = Site::new(&["a"], &[]);
    let new = Site::new(&["a", "b"], &[]);
    let other = Site::new(&["c"], &[]);
    let mixed = move |path: &str| match path.ends_with("attrs") {
        true => new.reply(path),
        false => other.reply(path),
    };
    let main = FakeServer::start(mixed).await;
    let (state, server) = start("", Some(&old), &main.url, &[]).await;
    let outcome = server.try_get(ATTRS).await;
    assert_eq!(outcome, Outcome::complete(&attrs(&old.base())));
    assert!(server.last_error().unwrap().contains("catalog.base.C"));
    assert!(temporary_files(&state).is_empty());
}

/// Attributes without any parts.
fn attrs_without_parts(count: Option<u64>) -> Vec<u8> {
    sign(json!({"package-version-count": count, "parts": {}, "updates": {}, "version": 1}))
}

#[tokio::test]
async fn catalog_without_packages_or_parts() {
    let filled = Site::new(&["a"], &[]);
    for old in [None, Some(&filled)] {
        let new = attrs_without_parts(Some(0));
        let expected = Outcome::complete(&new);
        let main = FakeServer::start(move |_| Reply::ok(new.clone())).await;
        let (_state, server) = start("", old, &main.url, &[]).await;
        assert_eq!(server.try_get(ATTRS).await, expected);
        assert_eq!(server.last_error(), None);
        for path in ["catalog/1/catalog.base.C", "publisher/0/", "publisher/1/"] {
            assert_eq!(server.try_get(path).await.status, 404, "{path}");
        }
    }
}

#[tokio::test]
async fn catalog_with_packages_needs_parts() {
    let old = Site::new(&["a"], &[]);
    for count in [None, Some(1)] {
        let main = FakeServer::start(move |_| Reply::ok(attrs_without_parts(count))).await;
        let (_state, server) = start("", Some(&old), &main.url, &[]).await;
        let expected = Outcome::complete(&attrs(&old.base()));
        assert_eq!(server.try_get(ATTRS).await, expected);
        assert!(server.last_error().unwrap().contains("catalog.base.C"));
    }
}

#[tokio::test]
async fn metadata_is_requested_again_if_it_breaks_off() {
    let site = Site::new(&["a"], &[]);
    let is_first = AtomicBool::new(true);
    let main = {
        let site = site.clone();
        FakeServer::start(move |path| {
            let reply = site.reply(path);
            match path.ends_with("base.C") && is_first.swap(false, Ordering::Relaxed) {
                true => reply.truncated(),
                false => reply,
            }
        })
        .await
    };
    let (_state, server) = start("", None, &main.url, &[]).await;
    assert_eq!(server.try_get(ATTRS).await.status, 200);
    let base = "catalog/1/catalog.base.C";
    assert_eq!(server.try_get(base).await, Outcome::complete(&site.base()));
    assert_eq!(
        requests(&main)[..3],
        [ATTRS, &base.to_lowercase(), &base.to_lowercase()]
    );
}

#[tokio::test]
async fn invalid_attrs_are_not_followed() {
    let site = Site::new(&["a"], &[]);
    let mut attrs = attrs(&site.base());
    // In the signature.
    let index = attrs.len() - 5;
    attrs[index] ^= 1;
    let main = FakeServer::start(move |_| Reply::ok(attrs.clone())).await;
    let (state, server) = start("", None, &main.url, &[]).await;
    assert_eq!(server.try_get(ATTRS).await.status, 503);
    assert_eq!(requests(&main), [ATTRS]);
    assert!(temporary_files(&state).is_empty());
}

/// None of the files is too large, or ever complete.
#[tokio::test]
async fn too_large_catalog_fails_early() {
    let main = FakeServer::start(|path| match path.ends_with("attrs") {
        true => Reply::ok(sign(json!({
            "parts": {"catalog.base.C": {}, "catalog.x.C": {}, "catalog.y.C": {}},
            "updates": {},
            "version": 1,
        }))),
        false => Reply::ok(vec![b' '; 900 * 1024]).without_length().stalled(),
    })
    .await;
    let old = Site::new(&["a"], &[]);
    let (state, server) = start("", Some(&old), &main.url, &[]).await;
    let outcome = promptly(server.try_get(ATTRS)).await;
    assert_eq!(outcome, Outcome::complete(&attrs(&old.base())));
    assert_eq!(server.last_error().unwrap(), "size limit exceeded");
    assert_eq!(requests(&main).len(), 4);
    until(|| temporary_files(&state).is_empty()).await;
}

/// Even a complete response only counts for a source if it is correct.
#[tokio::test]
async fn bad_metadata_counts_against_its_source() {
    let files: [&[u8]; 4] = [b"1", b"2", b"3", b"4"];
    let site = Site::new(&["a", "wrong"], &files);
    let is_wrong = Arc::new(AtomicBool::new(true));
    let main = {
        let (site, is_wrong) = (site.clone(), is_wrong.clone());
        FakeServer::start(move |path| {
            match path.contains("wrong") && is_wrong.load(Ordering::Relaxed) {
                true => Reply::ok("wrong"),
                false => site.reply(path),
            }
        })
        .await
    };
    let mirror = site.clone();
    let mirror = FakeServer::start(move |path| mirror.reply(path).slow(1, 0)).await;
    let (state, server) = start("", None, &main.url, &[&mirror]).await;
    assert_eq!(server.get(ATTRS).await.status, 200);
    until(|| server.missing_manifests().len() == 1).await;

    let get = async |file| server.try_get(&file_path(file)).await;
    let is_sent_to_main = |file| requests(&main).contains(&file_path(file));
    // New sources go first. This one then has a latency of a second.
    assert_eq!(get(files[0]).await, Outcome::complete(files[0]));
    assert!(!is_sent_to_main(files[0]));

    let wrong = manifest_path("wrong");
    assert_eq!(server.try_get(&wrong).await.status, 503);
    assert_eq!(get(files[1]).await, Outcome::complete(files[1]));
    assert!(!is_sent_to_main(files[1]));

    is_wrong.store(false, Ordering::Relaxed);
    assert_eq!(server.try_get(&wrong).await.status, 200);
    assert_eq!(get(files[2]).await, Outcome::complete(files[2]));
    assert!(is_sent_to_main(files[2]));

    // Local problems say nothing about a source.
    let (dir, elsewhere) = (state.path().join("files"), state.path().join("elsewhere"));
    std::fs::rename(&dir, &elsewhere).unwrap();
    assert_ne!(get(files[3]).await, Outcome::complete(files[3]));
    std::fs::rename(&elsewhere, &dir).unwrap();
    assert_eq!(get(files[3]).await, Outcome::complete(files[3]));
    assert!(requests(&main).ends_with(&[file_path(files[3]), file_path(files[3])]));
}

/// Starts a server that fetches 20 manifests, up to two at a time, and a source
/// which has received the first two requests.
async fn start_fetching_manifests() -> (TempDir, TestServer, FakeServer, Site) {
    let names: Vec<_> = (0..20).map(|i| format!("p{i:02}")).collect();
    let names: Vec<_> = names.iter().map(String::as_str).collect();
    let site = Site::new(&names, &[]);
    let main = site.start_paused().await;
    let settings = "max_requests_per_source = 2";
    let (state, server) = start_with_catalog(settings, &site, &main).await;
    until(|| requests(&main).len() == 2).await;
    (state, server, main, site)
}

#[tokio::test]
async fn manifests_are_fetched_once() {
    let (_state, server, main, site) = start_fetching_manifests().await;
    let last = manifest_path("p19");
    let mut clients = Vec::new();
    for _ in 0..5 {
        clients.push(server.spawn_get(&last).await);
    }
    while !requests(&main).contains(&last.to_lowercase()) {
        main.reply(1);
        settle().await;
    }
    main.reply(2);
    for client in clients {
        let outcome = promptly(client).await.unwrap();
        assert_eq!(outcome, Outcome::complete(&site.manifest("p19")));
    }
    main.reply(100);
    until(|| server.missing_manifests().is_empty()).await;
    let unique: BTreeSet<_> = requests(&main).into_iter().collect();
    assert_eq!((unique.len(), requests(&main).len()), (20, 20));
}

#[tokio::test]
async fn client_benefits_from_background_fetch() {
    let site = Site::new(&["a"], &[]);
    let is_first = AtomicBool::new(true);
    let main = {
        let site = site.clone();
        FakeServer::start_paused(move |path| match is_first.swap(false, Ordering::Relaxed) {
            true => site.reply(path),
            false => Reply::status(404),
        })
        .await
    };
    let (_state, server) = start_with_catalog("", &site, &main).await;
    until(|| requests(&main).len() == 1).await;
    let client = server.spawn_get(&manifest_path("a")).await;
    until(|| requests(&main).len() == 2).await;
    main.reply(1);
    until(|| server.missing_manifests().is_empty()).await;
    main.reply(1);
    let expected = Outcome::complete(&site.manifest("a"));
    assert_eq!(client.await.unwrap(), expected);
}

#[tokio::test]
async fn queued_downloads_do_not_open_files() {
    let files: [&[u8]; 4] = [b"1", b"2", b"3", b"4"];
    let site = Site::new(&["a"], &files);
    let main = site.start_paused().await;
    let settings = "max_requests_per_source = 1";
    let (state, server) = start(settings, Some(&site), &main.url, &[]).await;
    let mut clients = Vec::new();
    for file in files {
        clients.push(server.spawn_get(&file_path(file)).await);
    }
    until(|| requests(&main).len() == 1).await;
    settle().await;
    assert!(temporary_files(&state).is_empty());
    main.reply(4);
    for (client, file) in clients.into_iter().zip(files) {
        assert_eq!(client.await.unwrap(), Outcome::complete(file));
    }
}

#[tokio::test]
async fn sources_change_while_fetching_manifests() {
    let (_state, server, main, _) = start_fetching_manifests().await;
    server.set_sources(&Unreachable::new().url).await;
    main.reply(100);
    settle().await;
    assert!(requests(&main).len() < 10);
    assert_eq!(server.missing_manifests().len(), 20);
}

#[tokio::test]
async fn local_problems_stop_fetching_manifests() {
    let (state, server, main, _) = start_fetching_manifests().await;
    std::fs::remove_dir_all(state.path().join("tmp")).unwrap();
    main.reply(100);
    settle().await;
    assert!(requests(&main).len() < 10);
    assert_eq!(server.missing_manifests().len(), 20);
}

#[tokio::test]
async fn bad_manifests_are_not_retried_at_once() {
    let site = Site::new(&["refused", "wrong", "good"], &[]);
    let main = {
        let site = site.clone();
        FakeServer::start(move |path| match path {
            _ if path.contains("refused") => Reply::status(404),
            _ if path.contains("wrong") => Reply::ok("wrong"),
            _ => site.reply(path),
        })
        .await
    };
    let (_state, server) = start("", None, &main.url, &[]).await;
    assert_eq!(server.get(ATTRS).await.status, 200);
    let manifests = || {
        requests(&main)
            .iter()
            .filter(|path| path.starts_with("manifest"))
            .count()
    };
    until(|| manifests() == 3 && server.missing_manifests().len() == 2).await;
    settle().await;
    assert_eq!(manifests(), 3);
    assert_eq!(server.try_get(&manifest_path("refused")).await.status, 404);
    assert_eq!(server.try_get(&manifest_path("wrong")).await.status, 503);

    // The next check tries again, although the catalog is the same.
    skip(301).await;
    assert_eq!(server.get(ATTRS).await.status, 200);
    until(|| manifests() == 7).await;
}

#[tokio::test]
async fn offline() {
    let site = Site::new(&["a"], &[SMALL]);
    let main = site.start().await;
    let (_state, server) = start(OFFLINE, Some(&site), &main.url, &[&main]).await;
    for (path, status) in [
        (ATTRS, 200),
        (&manifest_path("a"), 200),
        (&file_path(SMALL), 503),
        (&file_path(b"unknown"), 404),
        ("search/1/x", 503),
    ] {
        assert_eq!(server.try_get(path).await.status, status, "{path}");
    }
    assert!(server.mirror.refresh(&REPO.parse().unwrap()).await.is_err());
    settle().await;
    assert_eq!(main.connections(), 0);
}

#[tokio::test]
async fn sources_change_during_a_refresh() {
    let old = Site::new(&["old"], &[]);
    let new = Site::new(&["new"], &[]);
    let old_main = old.start_paused().await;
    let new_main = new.start().await;
    let (_state, server) = start("", None, &old_main.url, &[]).await;
    let client = server.spawn_get(ATTRS).await;
    until(|| requests(&old_main).len() == 1).await;
    server.set_sources(&new_main.url).await;
    let expected = Outcome::complete(&attrs(&new.base()));
    // This does not have to wait for the old check.
    assert_eq!(server.try_get(ATTRS).await, expected);

    old_main.reply(100);
    assert_eq!(client.await.unwrap(), expected);
    settle().await;
    assert_eq!(server.try_get(ATTRS).await, expected);
    assert_eq!(server.last_error(), None);
    until(|| server.missing_manifests().is_empty()).await;
}

#[tokio::test]
async fn repo_removed_during_a_refresh() {
    let site = Site::new(&["a"], &[]);
    let main = site.start_paused().await;
    let (_state, server) = start("", None, &main.url, &[]).await;
    let client = server.spawn_get(ATTRS).await;
    until(|| requests(&main).len() == 1).await;
    let repo: RepoName = REPO.parse().unwrap();
    server.mirror.remove_repo(&repo).await.unwrap();
    assert_eq!(server.try_get(ATTRS).await.status, 404);
    // Another one of the same name.
    let down = Unreachable::new();
    let sources = sources(&down.url, &[]);
    server.mirror.add_repo(&repo, sources).await.unwrap();

    main.reply(100);
    assert_eq!(client.await.unwrap().status, 503);
    settle().await;
    assert_eq!(server.try_get(ATTRS).await.status, 503);
    assert!(server.missing_manifests().is_empty());
}

#[tokio::test]
async fn repo_changes_during_a_download() {
    let site = Site::new(&["a"], &[MEDIUM]);
    let path = file_path(MEDIUM);
    let new_main = site.start().await;
    for remove in [true, false] {
        let slow = site.clone();
        let main = FakeServer::start_paused(move |path| slow.reply(path).slow(0, 0)).await;
        let (_state, server) = start("", Some(&site), &main.url, &[]).await;
        let mut client = server.open(&path).await;
        main.reply(3);
        let mut start = vec![0; 40_000];
        client.read_exact(&mut start).await.unwrap();

        let expected = if remove {
            server
                .mirror
                .remove_repo(&REPO.parse().unwrap())
                .await
                .unwrap();
            404
        } else {
            server.set_sources(&new_main.url).await;
            200
        };
        assert_eq!(server.try_get(&path).await.status, expected);
        main.reply(2);
        // It is a valid file nevertheless.
        assert_eq!(finish(client, start).await, Outcome::complete(MEDIUM));
        assert_eq!(server.try_get(&path).await.status, expected);
    }
}

#[tokio::test]
async fn shutdown_during_a_download() {
    let site = Site::new(&["a"], &[MEDIUM]);
    let slow = site.clone();
    let main = FakeServer::start_paused(move |path| slow.reply(path).slow(0, 0)).await;
    let (_state, server) = start("", Some(&site), &main.url, &[]).await;
    let mut client = server.open(&file_path(MEDIUM)).await;
    main.reply(3);
    let mut start = vec![0; 40_000];
    client.read_exact(&mut start).await.unwrap();
    server.shutdown.send(()).unwrap();
    settle().await;
    skip(SHUTDOWN_TIMEOUT.as_secs()).await;
    promptly(server.task).await.unwrap().unwrap();
}

#[tokio::test]
async fn searches() {
    let main = FakeServer::start(|path| match path {
        "/repo/search/1/False_2_None_None_a%2Fb" => {
            Reply::ok("results").header("Content-Type", "text/plain; charset=utf-8")
        }
        "/repo/search/1/x?y=z" => Reply::ok("x").without_length(),
        "/repo/search/1/none" => Reply::status(204),
        "/repo/search/1/truncated" => Reply::ok("results").truncated(),
        "/repo/search/1/broken" => Reply::status(500),
        _ => Reply::status(400),
    })
    .await;
    let (_state, server) = start("", None, &main.url, &[]).await;
    let path = format!("/repo/{REPO}/omnios/search/1/False_2_None_None_a%2Fb");
    let reply = server.request("GET", &path, "Connection: close\r\n").await;
    assert_eq!((reply.status, &*reply.body), (200, &b"results"[..]));
    assert_eq!(
        reply.header("content-type"),
        Some("text/plain; charset=utf-8")
    );
    assert_eq!(reply.header("cache-control"), Some(CACHE_CONTROL));

    let empty = Some(Vec::new());
    for (query, status, body) in [
        ("x?y=z", 200, Some(b"x".to_vec())),
        ("none", 204, empty.clone()),
        ("truncated", 503, empty.clone()),
        ("broken", 503, empty.clone()),
        ("wrong", 400, empty.clone()),
        ("../../../x", 400, empty.clone()),
    ] {
        let outcome = server.try_get(&format!("search/1/{query}")).await;
        assert_eq!(outcome, Outcome { status, body }, "{query}");
    }
    let down = Unreachable::new();
    let (_state, server) = start("", None, &down.url, &[]).await;
    assert_eq!(server.try_get("search/1/x").await.status, 503);
}

#[tokio::test]
async fn too_many_searches() {
    // More than fits into socket buffers.
    let results = vec![b'x'; 12 << 20];
    let expected = Outcome::complete(&results);
    let main = FakeServer::start(move |path| match path {
        "/repo/search/1/x" => Reply::ok(results.clone()),
        _ => Reply::status(500),
    })
    .await;
    let (_state, server) = start("max_searches = 1", None, &main.url, &[]).await;
    let other = "other".parse().unwrap();
    let sources = sources(&main.url, &[]);
    server.mirror.add_repo(&other, sources).await.unwrap();

    let mut slow = server.open("search/1/x").await;
    slow.read_u8().await.unwrap();
    settle().await;
    assert_eq!(server.try_get("search/1/x").await.status, 503);
    assert_eq!(server.status("/repo/other/search/1/x").await, 503);
    let requests = requests(&main).into_iter();
    assert_eq!(
        requests.filter(|path| path.starts_with("search")).count(),
        1
    );

    drop(slow);
    let retry = async {
        while server.try_get("search/1/x").await != expected {
            settle().await;
        }
    };
    promptly(retry).await;
    assert_eq!(server.try_get("search/1/broken").await.status, 503);
    assert!(server.try_get("search/1/x").await == expected);
}

/// They cannot be added, but may be left from an older version.
#[tokio::test]
async fn unusable_sources_in_the_database() {
    let site = Site::new(&["a"], &[]);
    let main = site.start().await;
    let mut sources = sources(&main.url, &[]);
    sources.mirrors.insert("nonsense".to_owned());
    let (_state, server) = start_with("", &sources, |_| {}).await;
    assert_eq!(server.try_get(ATTRS).await.status, 200);

    sources.main = "nonsense".to_owned();
    let (_state, server) = start_with("", &sources, |_| {}).await;
    assert_eq!(server.try_get(ATTRS).await.status, 503);
    let error = server.mirror.refresh(&REPO.parse().unwrap()).await;
    let error = format!("{:#}", error.unwrap_err());
    assert!(error.contains("invalid source URL \"nonsense\""), "{error}");
}

/// HEAD on an unstored file must wait for verification rather than returning
/// an unverified 200 OK while streaming.
#[tokio::test]
async fn head_on_unstored_file_verifies_content() {
    let site = Site::new(&["a"], &[SMALL]);
    let corrupt = FakeServer::start(|_| Reply::ok(vec![b'!'; SMALL.len()])).await;
    let (_state, server) = start("", Some(&site), &corrupt.url, &[]).await;
    let path = format!("/repo/{REPO}/{}", file_path(SMALL));
    let head = server.request("HEAD", &path, "").await;
    assert_eq!(head.status, 503);

    let good = site.start().await;
    let (_state, server) = start("", Some(&site), &good.url, &[]).await;
    let head = server.request("HEAD", &path, "").await;
    assert_eq!(head.status, 200);
    assert_eq!(
        head.header("content-length"),
        Some(SMALL.len().to_string().as_str())
    );
}

/// A catalog damaged after a failed refresh must still be repaired immediately
/// in spite of the cooldown.
#[tokio::test]
async fn damaged_catalog_repaired_after_failed_refresh() {
    let site = Site::new(&["a"], &[]);
    let fail = Arc::new(AtomicBool::new(true));
    let main = FakeServer::start({
        let (site, fail) = (site.clone(), fail.clone());
        move |path| {
            if fail.load(Ordering::Relaxed) {
                Reply::status(500)
            } else {
                site.reply(path)
            }
        }
    })
    .await;
    let (state, server) = start("refresh_cooldown = 300", Some(&site), &main.url, &[]).await;
    // Triggers a check that fails transiently while the stored catalog is good,
    // starting the 300s cooldown with a cached failure.
    assert_eq!(server.try_get(ATTRS).await.status, 200);
    assert!(server.last_error().is_some());

    // Now the upstream recovers, and the local catalog becomes damaged.
    fail.store(false, Ordering::Relaxed);
    let base_path = state
        .path()
        .join("repos/omnios%2F151060%2Fcore/catalog/1/catalog.base.C");
    fs::write(&base_path, b"corrupt").unwrap();
    // Requesting the catalog must repair it immediately instead of returning 503
    // for the rest of the 300s cooldown.
    let expected = Outcome::complete(&site.base());
    assert_eq!(server.try_get("catalog/1/catalog.base.C").await, expected);
}

#[tokio::test]
async fn failed_first_check_is_shared() {
    let main = FakeServer::start_paused(|_| Reply::status(500)).await;
    let (_state, server) = start("", None, &main.url, &[]).await;
    let mut clients = Vec::new();
    for _ in 0..5 {
        clients.push(server.spawn_get(ATTRS).await);
    }
    settle().await;
    main.reply(100);
    for client in clients {
        assert_eq!(client.await.unwrap().status, 503);
    }
    // Each request is tried twice at the main source.
    assert_eq!(requests(&main).len(), 2);
}

#[tokio::test]
async fn new_sources_end_failing_background_requests() {
    let names: Vec<_> = (0..20).map(|i| format!("p{i}")).collect();
    let names: Vec<_> = names.iter().map(String::as_str).collect();
    let site = Site::new(&names, &[]);
    let main = FakeServer::start_paused(|_| Reply::status(404)).await;
    let settings = "max_requests_per_source = 2";
    let (_state, server) = start_with_catalog(settings, &site, &main).await;
    until(|| !requests(&main).is_empty()).await;
    server.set_sources(&Unreachable::new().url).await;
    main.reply(100);
    settle().await;
    assert!(requests(&main).len() <= 2);
}
