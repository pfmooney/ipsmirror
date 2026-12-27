// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Tests against fake servers. Timeouts are not waited for, but skipped.

mod fake;

use std::error::Error as _;
use std::num::NonZeroU16;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::Duration;

use ips_types::ContentHash;
use ipsmirror_fetch::{
    Client, Error, Fetch, Priority, Request, Response, Size, SourceConfig, Upstream,
};
use tokio::net::TcpSocket;
use tokio::time::{Instant, sleep, timeout};

use fake::{FakeServer, Reply, skip};

const LIMIT: usize = 1024 * 1024;
const MAX_SIZE: Size = Size::AtMost(LIMIT as u64);

fn client(max_requests: u16) -> Client {
    Client::new(NonZeroU16::new(max_requests).unwrap()).unwrap()
}

fn upstream(client: &Client, max_requests: u16, main: &str, mirrors: &[&FakeServer]) -> Upstream {
    let config = |url: &str| SourceConfig {
        url: url.to_owned(),
        max_requests: NonZeroU16::new(max_requests).unwrap(),
    };
    let mirrors: Vec<_> = mirrors.iter().map(|mirror| config(&mirror.url)).collect();
    Upstream::new(client.clone(), &config(main), &mirrors).unwrap()
}

/// An upstream with limits that do not matter.
fn unlimited(main: &FakeServer, mirrors: &[&FakeServer]) -> Upstream {
    upstream(&client(100), 100, &main.url, mirrors)
}

fn file() -> Request {
    Request::File("a".repeat(40).parse::<ContentHash>().unwrap())
}

fn fetch(upstream: &Upstream, request: Request) -> Fetch {
    upstream.fetch(request, Priority::Client, MAX_SIZE)
}

async fn read(response: &mut Response) -> Result<Vec<u8>, Error> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        body.extend(chunk);
    }
    Ok(body)
}

/// Repeats a request until a source sends a complete body.
async fn get(mut fetch: Fetch) -> Result<Vec<u8>, Error> {
    loop {
        let mut response = fetch.next_response().await?;
        if let Ok(body) = read(&mut response).await {
            response.finish(Ok(()));
            return Ok(body);
        }
    }
}

/// Makes a request in the background of the test.
fn spawn_get(upstream: &Upstream, priority: Priority, query: impl ToString) {
    let request = Request::Search(query.to_string());
    tokio::spawn(get(upstream.fetch(request, priority, MAX_SIZE)));
}

/// Gives tasks in the background the time to go on.
async fn settle() {
    sleep(Duration::from_millis(20)).await;
}

/// Waits until `count` returns `expected`, and checks that it stays there.
async fn settles_at(expected: usize, count: impl Fn() -> usize) {
    let reached = async {
        while count() != expected {
            sleep(Duration::from_millis(1)).await;
        }
    };
    if timeout(Duration::from_secs(5), reached).await.is_ok() {
        settle().await;
    }
    assert_eq!(count(), expected);
}

#[tokio::test]
async fn requests_standard_paths() {
    let server = FakeServer::start(|_| Reply::ok("")).await;
    let upstream = unlimited(&server, &[]);
    for (request, path) in [
        (Request::CatalogAttrs, "catalog/1/catalog.attrs"),
        (
            Request::Catalog("catalog.base.C".parse().unwrap()),
            "catalog/1/catalog.base.c",
        ),
        (
            Request::Manifest("pkg://pub/a/b@1.0,5.11-1".parse().unwrap()),
            "manifest/0/a%2fb@1.0%2c5.11-1",
        ),
        (Request::Search("1/a%2Fb?c".into()), "search/1/a%2fb?c"),
        (file(), &format!("file/1/{}", "a".repeat(40))),
    ] {
        get(fetch(&upstream, request)).await.unwrap();
        let head = server.requests().pop().unwrap();
        assert!(head.starts_with(&format!("get /repo/{path} http/1.1\r\n")));
        assert!(!head.contains("accept-encoding"));
    }

    let escape = fetch(&upstream, Request::Search("1/%2e%2e/../../x".into()));
    assert!(matches!(get(escape).await, Err(Error::RequestPath(_))));
    assert_eq!(server.requests().len(), 5);
}

#[tokio::test]
async fn compressed_bodies_are_not_touched() {
    let body = b"\x1f\x8bnot really gzip";
    for encoding in ["gzip", "deflate", "br", "zstd"] {
        let server =
            FakeServer::start(move |_| Reply::ok(body).header("Content-Encoding", encoding)).await;
        let result = get(fetch(&unlimited(&server, &[]), file())).await;
        assert_eq!(result.unwrap(), body, "{encoding}");
        let head = server.requests().pop().unwrap();
        assert!(!head.contains("accept-encoding"), "{head}");
    }
}

#[tokio::test]
async fn conditional_requests() {
    let date = "Sun, 20 Dec 2026 22:44:29 GMT";
    let server = FakeServer::start(move |path| match path {
        "/repo/catalog/1/catalog.attrs" => Reply::status(304),
        _ => Reply::ok("new").header("Last-Modified", date),
    })
    .await;
    let upstream = unlimited(&server, &[]);

    let mut response = fetch(&upstream, file()).next_response().await.unwrap();
    assert_eq!(read(&mut response).await.unwrap(), b"new");
    assert_eq!(response.content_length(), Some(3));
    let since = response.last_modified().unwrap();

    let mut unchanged = fetch(&upstream, Request::CatalogAttrs);
    assert!(unchanged.next_if_modified(since).await.unwrap().is_none());
    let head = server.requests().pop().unwrap();
    assert!(head.contains(&format!("if-modified-since: {}\r\n", date.to_lowercase())));

    let mut changed = fetch(&upstream, file());
    assert!(changed.next_if_modified(since).await.unwrap().is_some());
}

#[tokio::test]
async fn follows_redirects_up_to_a_limit() {
    let target = FakeServer::start(|_| Reply::ok("moved")).await;
    let location = format!("{}/elsewhere", target.url);
    let server = FakeServer::start(move |path| match path {
        "/repo/catalog/1/catalog.attrs" => Reply::status(302).header("Location", path),
        _ => Reply::status(301).header("Location", &location),
    })
    .await;
    let upstream = unlimited(&server, &[]);
    assert_eq!(get(fetch(&upstream, file())).await.unwrap(), b"moved");

    let error = get(fetch(&upstream, Request::CatalogAttrs)).await;
    assert!(matches!(error, Err(Error::Http { error, .. }) if error.is_redirect()));
}

/// Broken mirrors are skipped, and avoided by the requests after that.
#[tokio::test]
async fn moves_on_from_failing_mirrors() {
    let replies: [fn(&str) -> Reply; 4] = [
        |_| Reply::status(503),
        |_| Reply::ok("complete").truncated(),
        |_| Reply::ok(vec![0; LIMIT + 1]),
        |_| Reply::ok(vec![0; LIMIT + 1]).without_length(),
    ];
    for reply in replies {
        let mirror = FakeServer::start(reply).await;
        let main = FakeServer::start(|_| Reply::ok("complete")).await;
        let upstream = unlimited(&main, &[&mirror]);
        for _ in 0..3 {
            let body = get(fetch(&upstream, file())).await.unwrap();
            assert_eq!(body, b"complete");
        }
        assert_eq!(mirror.requests().len(), 1);
        assert_eq!(main.requests().len(), 3);

        // It gets another chance later.
        skip(10).await;
        get(fetch(&upstream, file())).await.unwrap();
        assert_eq!(mirror.requests().len(), 2);
    }
}

#[tokio::test]
async fn caller_can_reject_a_response() {
    let mirror = FakeServer::start(|_| Reply::ok("corrupt")).await;
    let main = FakeServer::start(|_| Reply::ok("good")).await;
    let upstream = unlimited(&main, &[&mirror]);

    let mut request = fetch(&upstream, file());
    let mut response = request.next_response().await.unwrap();
    assert_eq!(read(&mut response).await.unwrap(), b"corrupt");
    response.finish(Err(&std::io::Error::other("wrong hash")));
    let mut response = request.next_response().await.unwrap();
    assert_eq!(read(&mut response).await.unwrap(), b"good");

    get(fetch(&upstream, file())).await.unwrap();
    assert_eq!(mirror.requests().len(), 1);
}

#[tokio::test]
async fn file_missing_on_mirror() {
    let mirror = FakeServer::start(|_| Reply::status(404)).await;
    let main = FakeServer::start(|_| Reply::ok("found")).await;
    let upstream = unlimited(&main, &[&mirror]);
    for _ in 0..10 {
        assert_eq!(get(fetch(&upstream, file())).await.unwrap(), b"found");
    }
    // It gets more than one chance, but not many.
    assert_eq!((mirror.requests().len(), main.requests().len()), (3, 10));
}

#[tokio::test]
async fn main_source_failures() {
    let server = FakeServer::start(|path| match path {
        "/repo/catalog/1/catalog.attrs" => Reply::status(404),
        "/repo/search/1/x" => Reply::status(500),
        "/repo/search/1/y" => Reply::status(429),
        _ => Reply::ok("complete").truncated(),
    })
    .await;
    let upstream = unlimited(&server, &[]);

    let missing = get(fetch(&upstream, Request::CatalogAttrs)).await;
    assert!(matches!(missing, Err(Error::Status { status, .. }) if status == 404));
    assert_eq!(server.requests().len(), 1);

    let failing = get(fetch(&upstream, Request::Search("1/x".into()))).await;
    assert!(matches!(failing, Err(Error::Status { status, .. }) if status == 500));
    assert_eq!(server.requests().len(), 3);

    let busy = get(fetch(&upstream, Request::Search("1/y".into()))).await;
    assert!(!busy.unwrap_err().is_refusal());
    assert_eq!(server.requests().len(), 5);

    let truncated = get(fetch(&upstream, file())).await;
    assert!(matches!(truncated, Err(Error::NoSource(_))));
    assert_eq!(server.requests().len(), 7);
}

#[tokio::test]
async fn refused_connections() {
    // The port is taken, but nothing listens on it yet.
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let url = format!("http://{}/repo", socket.local_addr().unwrap());
    let mirror = FakeServer::start(|path| match path.contains("aaaa") {
        true => Reply::ok("mirrored"),
        false => Reply::status(404),
    })
    .await;
    let upstream = upstream(&client(1), 1, &url, &[&mirror]);
    assert!(!upstream.is_main_down());

    let error = get(fetch(&upstream, Request::CatalogAttrs)).await;
    let error = error.unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("request for {url}/catalog/1/catalog.attrs failed")
    );
    assert!(!error.source().unwrap().to_string().contains(&url));
    assert!(!error.is_refusal());
    assert!(upstream.is_main_down());

    // Only the mirror is asked now. That it lacks a file does not mean that the
    // main source does.
    let missing = Request::File("b".repeat(40).parse().unwrap());
    let error = get(fetch(&upstream, missing)).await.unwrap_err();
    assert!(matches!(error, Error::NoSource(_)) && !error.is_refusal());
    assert_eq!(get(fetch(&upstream, file())).await.unwrap(), b"mirrored");

    let server = FakeServer::listen(socket.listen(16).unwrap(), |_| Reply::ok("back"));
    server.reply(100);
    settle().await;
    skip(10).await;
    // One probe may have been for all requests so far, so there has to be another.
    settles_at(0, || (!upstream.want_main()).into()).await;
    let body = get(fetch(&upstream, Request::CatalogAttrs)).await;
    assert_eq!(body.unwrap(), b"back");
}

#[tokio::test]
async fn source_that_never_answers() {
    let server = FakeServer::start_paused(|_| Reply::ok("back")).await;
    let upstream = upstream(&client(100), 2, &server.url, &[]);
    let probes = || {
        let is_probe = |head: &String| head.starts_with("get /repo/versions/0/ ");
        server.requests().into_iter().filter(is_probe).count()
    };

    // Requests that still wait for a permit then give up too.
    let requests: Vec<_> = (0..10)
        .map(|_| tokio::spawn(get(fetch(&upstream, file()))))
        .collect();
    settles_at(2, || server.requests().len()).await;
    skip(10).await;
    for request in requests {
        assert!(request.await.unwrap().is_err());
    }
    assert!(upstream.is_main_down());

    // Those that waited did not even connect. The third connection is a probe's.
    settles_at(3, || server.connections()).await;
    // While it is down, only the probes contact it.
    for count in 1..5 {
        settles_at(count, probes).await;
        let start = Instant::now();
        let error = get(fetch(&upstream, file())).await.unwrap_err();
        assert!(matches!(error, Error::NoSource(_)));
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_eq!(server.requests().len(), 2 + count);
        // Until the probe has timed out, and the next one may follow.
        skip(10).await;
        settle().await;
        skip(10).await;
    }
    // That one was wanted by the last request. No more follow without others.
    settles_at(5, probes).await;
    for _ in 0..10 {
        skip(600).await;
        settle().await;
    }
    assert_eq!(probes(), 5);

    server.reply(100);
    assert!(upstream.is_main_down());
    assert!(!upstream.want_main());
    settles_at(0, || upstream.is_main_down().into()).await;
    assert_eq!(get(fetch(&upstream, file())).await.unwrap(), b"back");
}

#[tokio::test]
async fn probing_ends_with_the_upstream() {
    let server = FakeServer::start_paused(|_| Reply::ok("")).await;
    let upstream = unlimited(&server, &[]);
    let request = tokio::spawn(get(fetch(&upstream, file())));
    settles_at(1, || server.requests().len()).await;
    skip(10).await;
    assert!(request.await.unwrap().is_err());
    settles_at(2, || server.requests().len()).await;

    drop(upstream);
    skip(100).await;
    settles_at(2, || server.requests().len()).await;
}

/// One slow response does not mean that the source is down.
#[tokio::test]
async fn timeout_while_others_get_answers() {
    let server = FakeServer::start_paused(|_| Reply::ok("")).await;
    let upstream = unlimited(&server, &[]);
    let first = tokio::spawn(get(fetch(&upstream, file())));
    settles_at(1, || server.requests().len()).await;
    let second = tokio::spawn(get(fetch(&upstream, file())));
    settles_at(2, || server.requests().len()).await;
    // This goes to the request that came first.
    server.reply(1);
    first.await.unwrap().unwrap();

    // The second one times out, and is repeated.
    skip(10).await;
    settles_at(3, || server.requests().len()).await;
    assert!(!upstream.is_main_down());
    server.reply(2);
    second.await.unwrap().unwrap();
}

/// There is no limit on the total time as long as data keeps coming.
#[tokio::test]
async fn only_stalled_bodies_time_out() {
    let server = FakeServer::start(|_| Reply::ok(vec![0; 1000]).stalled()).await;
    let upstream = unlimited(&server, &[]);
    let mut response = fetch(&upstream, file()).next_response().await.unwrap();
    skip(3600).await;
    assert_eq!(response.chunk().await.unwrap().unwrap().len(), 500);

    let more = tokio::spawn(async move { response.chunk().await });
    skip(9).await;
    settles_at(0, || more.is_finished().into()).await;
    skip(1).await;
    assert!(more.await.unwrap().is_err());
    assert!(!upstream.is_main_down());
}

/// The caller may be busy for long, for instance with a slow disk.
#[tokio::test]
async fn slow_caller_is_not_held_against_the_source() {
    let main = FakeServer::start(|_| Reply::ok(vec![0; 1000]).slow(1, 0)).await;
    let mirror = FakeServer::start(|_| Reply::ok("mirror").slow(6, 0)).await;
    let upstream = unlimited(&main, &[&mirror]);
    get(fetch(&upstream, file())).await.unwrap();
    for _ in 0..3 {
        let mut response = fetch(&upstream, file()).next_response().await.unwrap();
        skip(11).await;
        while response.chunk().await.unwrap().is_some() {
            skip(11).await;
        }
        response.finish(Ok(()));
    }
    assert!(!upstream.is_main_down());
    // The mirror only got the first request, as it was new.
    assert_eq!((mirror.requests().len(), main.requests().len()), (1, 3));
}

#[tokio::test]
async fn source_that_only_answers_probes() {
    let server = FakeServer::start(|path| match path {
        "/repo/versions/0/" => Reply::ok(""),
        _ => Reply::ok("too late").slow(11, 0),
    })
    .await;
    let down = |upstream: &Upstream| usize::from(upstream.is_main_down());

    let upstream = unlimited(&server, &[]);
    assert!(get(fetch(&upstream, file())).await.is_err());
    settles_at(0, || down(&upstream)).await;
    assert!(get(fetch(&upstream, file())).await.is_err());
    // From the second time on, clients are spared for longer and longer.
    settles_at(1, || down(&upstream)).await;
    skip(5).await;
    settles_at(0, || down(&upstream)).await;

    // Searches may take long without anything being wrong.
    let upstream = unlimited(&server, &[]);
    let search = Request::Search("1/x".into());
    assert!(get(fetch(&upstream, search)).await.is_err());
    assert!(!upstream.is_main_down());
}

/// Probes get an answer, so clients would find out again and again otherwise.
#[tokio::test]
async fn source_whose_bodies_always_stall() {
    let server = FakeServer::start(|path| match path {
        "/repo/versions/0/" => Reply::ok(""),
        _ => Reply::ok("too late").slow(0, 11),
    })
    .await;
    let files = || {
        let is_file = |head: &String| head.starts_with("get /repo/file/");
        server.requests().into_iter().filter(is_file).count()
    };
    let upstream = unlimited(&server, &[]);
    let down = || usize::from(upstream.is_main_down());

    // Backoff, and the total number of requests before it.
    for (seconds, requests) in [(5, 2), (10, 3), (20, 4), (40, 5), (60, 6), (60, 7)] {
        assert!(get(fetch(&upstream, file())).await.is_err());
        assert!(get(fetch(&upstream, file())).await.is_err());
        assert_eq!(files(), requests);
        skip(seconds - 1).await;
        settles_at(1, down).await;
        skip(1).await;
        settles_at(0, down).await;
    }
}

#[tokio::test]
async fn isolated_stall() {
    let stalled = AtomicBool::new(false);
    let server = FakeServer::start(move |_| match stalled.swap(true, Relaxed) {
        false => Reply::ok("too late").slow(0, 11),
        true => Reply::ok("good"),
    })
    .await;
    let upstream = unlimited(&server, &[]);
    assert_eq!(get(fetch(&upstream, file())).await.unwrap(), b"good");
    assert!(!upstream.is_main_down());
}

/// One source has a lower latency, the other a higher throughput. It does not
/// matter which of them is the main source.
#[tokio::test]
async fn prefers_the_source_that_is_faster_for_the_size() {
    let small = file();
    let large = Request::File("b".repeat(40).parse().unwrap());
    let body = |path: &str| match path.contains("bbbb") {
        true => Reply::ok(vec![0; 100_000]),
        false => Reply::ok("small"),
    };
    let near = FakeServer::start(move |path| body(path).slow(1, 2)).await;
    let far = FakeServer::start(move |path| body(path).slow(4, 0)).await;
    for (main, mirror) in [(&near, &far), (&far, &near)] {
        let upstream = unlimited(main, &[mirror]);
        let requests = || (near.requests().len(), far.requests().len());
        // Both are new, so each gets a request to measure it.
        let before = requests();
        for _ in 0..2 {
            get(fetch(&upstream, large.clone())).await.unwrap();
        }
        assert_eq!(requests(), (before.0 + 1, before.1 + 1));

        let size = Size::Exactly(100_000);
        get(upstream.fetch(large.clone(), Priority::Client, size))
            .await
            .unwrap();
        assert_eq!(requests(), (before.0 + 1, before.1 + 2));
        let size = Size::Exactly(5);
        get(upstream.fetch(small.clone(), Priority::Client, size))
            .await
            .unwrap();
        assert_eq!(requests(), (before.0 + 2, before.1 + 2));
    }
}

/// A trickling source is avoided by new requests, but only by those.
#[tokio::test]
async fn slow_transfers_count_while_in_progress() {
    let mirror = FakeServer::start_paused(|path| match path.contains("bbbb") {
        true => Reply::ok("trickling").slow(0, 5),
        false => Reply::ok("mirror"),
    })
    .await;
    let main = FakeServer::start(|_| Reply::ok("main").slow(1, 0)).await;
    let upstream = unlimited(&main, &[&mirror]);
    mirror.reply(2);
    for body in ["mirror", "main", "mirror"] {
        let result = get(fetch(&upstream, file())).await;
        assert_eq!(result.unwrap(), body.as_bytes());
    }

    let trickling = Request::File("b".repeat(40).parse().unwrap());
    mirror.reply(2);
    let mut request = fetch(&upstream, trickling);
    let mut response = request.next_response().await.unwrap();
    response.chunk().await.unwrap().unwrap();
    assert_eq!(get(fetch(&upstream, file())).await.unwrap(), b"main");
    mirror.reply(3);
    assert_eq!(read(&mut response).await.unwrap(), b"ckling");
}

/// Neither slow nor failing searches say anything about files.
#[tokio::test]
async fn searches_do_not_affect_the_choice_for_files() {
    let main = FakeServer::start(|path| match path {
        "/repo/search/1/slow" => Reply::ok("result").slow(8, 0),
        "/repo/search/1/timeout" => Reply::ok("result").slow(11, 0),
        "/repo/search/1/broken" => Reply::ok("result").truncated(),
        "/repo/search/1/error" => Reply::status(500),
        _ => Reply::ok("main"),
    })
    .await;
    let mirror = FakeServer::start(|_| Reply::ok("mirror").slow(1, 0)).await;
    let upstream = unlimited(&main, &[&mirror]);
    for body in ["mirror", "main"] {
        let result = get(fetch(&upstream, file())).await;
        assert_eq!(result.unwrap(), body.as_bytes());
    }
    for query in ["slow", "timeout", "broken", "error"] {
        let search = Request::Search(format!("1/{query}"));
        assert_eq!(get(fetch(&upstream, search)).await.is_ok(), query == "slow");
        assert_eq!(get(fetch(&upstream, file())).await.unwrap(), b"main");
    }
}

#[tokio::test]
async fn search_does_not_count_as_measurement() {
    let main = FakeServer::start(|_| Reply::ok("main")).await;
    let mirror = FakeServer::start(|_| Reply::ok("mirror").slow(1, 0)).await;
    let upstream = unlimited(&main, &[&mirror]);
    let search = Request::Search("1/x".into());
    get(fetch(&upstream, search)).await.unwrap();
    for body in ["mirror", "main", "main"] {
        let result = get(fetch(&upstream, file())).await;
        assert_eq!(result.unwrap(), body.as_bytes());
    }
}

#[tokio::test]
async fn exact_sizes() {
    let server = FakeServer::start(|path| match path.contains("bbbb") {
        true => Reply::ok("1234567").without_length(),
        false => Reply::ok("1234567"),
    })
    .await;
    let upstream = unlimited(&server, &[]);
    let request = |size| upstream.fetch(file(), Priority::Client, Size::Exactly(size));
    assert_eq!(get(request(7)).await.unwrap(), b"1234567");
    for size in [6, 10] {
        assert!(request(size).next_response().await.is_err());
    }

    let unsized_file = Request::File("b".repeat(40).parse().unwrap());
    for (size, valid) in [(6, false), (7, true), (10, false)] {
        let size = Size::Exactly(size);
        let mut request = upstream.fetch(unsized_file.clone(), Priority::Client, size);
        let mut response = request.next_response().await.unwrap();
        assert_eq!(read(&mut response).await.is_ok(), valid);
    }
}

#[tokio::test]
async fn uses_a_slow_source_if_there_is_no_other() {
    let server = FakeServer::start(|_| Reply::ok("trickling").slow(9, 9)).await;
    let upstream = unlimited(&server, &[]);
    for _ in 0..2 {
        assert_eq!(get(fetch(&upstream, file())).await.unwrap(), b"trickling");
    }
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn connections_are_reused() {
    let server = FakeServer::start(|_| Reply::ok(vec![0; 100_000])).await;
    let upstream = upstream(&client(100), 4, &server.url, &[]);
    for _ in 0..20 {
        get(fetch(&upstream, file())).await.unwrap();
    }
    assert_eq!(server.connections(), 1);

    for i in 0..200 {
        spawn_get(&upstream, Priority::Client, i);
    }
    settles_at(220, || server.requests().len()).await;
    assert_eq!(server.connections(), 4);
}

#[tokio::test]
async fn limits_hold_per_source_and_in_total() {
    let client = client(5);
    let a = FakeServer::start_paused(|_| Reply::ok("")).await;
    let b = FakeServer::start_paused(|_| Reply::ok("")).await;
    let upstream_a = upstream(&client, 3, &a.url, &[]);
    let upstream_b = upstream(&client, 3, &b.url, &[]);

    let total = || a.requests().len() + b.requests().len();

    for i in 0..10 {
        spawn_get(&upstream_a, Priority::Client, i);
    }
    settles_at(3, total).await;
    for i in 0..10 {
        spawn_get(&upstream_b, Priority::Client, i);
    }
    settles_at(5, total).await;
    assert_eq!(b.requests().len(), 2);

    // Each reply makes room for one more request.
    a.reply(1);
    settles_at(6, total).await;
    a.reply(100);
    b.reply(100);
    settles_at(20, total).await;
}

#[tokio::test]
async fn clients_overtake_background_requests() {
    let server = FakeServer::start_paused(|_| Reply::ok("")).await;
    let upstream = upstream(&client(100), 4, &server.url, &[]);
    for i in 0..5000 {
        spawn_get(&upstream, Priority::Background, format!("background/{i}"));
    }
    // Without clients, the background requests can use all slots.
    settles_at(4, || server.requests().len()).await;

    for i in 0..3 {
        spawn_get(&upstream, Priority::Client, format!("client/{i}"));
    }
    // Lets them get in line.
    sleep(Duration::from_millis(20)).await;
    server.reply(4);
    settles_at(8, || server.requests().len()).await;
    // Only the one that was already next in line goes first.
    let requests = server.requests();
    let is_client = |head: &&String| head.starts_with("get /repo/search/client/");
    assert_eq!(requests[4..].iter().filter(is_client).count(), 3);
}

/// Background requests that wait for the total limit occupy just one slot.
#[tokio::test]
async fn background_requests_leave_slots_to_clients() {
    let client = client(1);
    let other = FakeServer::start_paused(|_| Reply::ok("")).await;
    let server = FakeServer::start(|_| Reply::ok("")).await;
    let blocking = upstream(&client, 1, &other.url, &[]);
    let upstream = upstream(&client, 2, &server.url, &[]);
    spawn_get(&blocking, Priority::Client, "blocking");
    settles_at(1, || other.requests().len()).await;

    for i in 0..5 {
        spawn_get(&upstream, Priority::Background, format!("background/{i}"));
    }
    sleep(Duration::from_millis(20)).await;
    spawn_get(&upstream, Priority::Client, "client");
    sleep(Duration::from_millis(20)).await;
    other.reply(1);
    settles_at(6, || server.requests().len()).await;
    assert!(server.requests()[1].starts_with("get /repo/search/client "));
}

#[tokio::test]
async fn dropping_a_request_frees_its_permit() {
    let server = FakeServer::start(|path| match path {
        "/repo/catalog/1/catalog.attrs" => Reply::ok("x".repeat(100)).stalled(),
        _ => Reply::ok("done"),
    })
    .await;
    let upstream = upstream(&client(1), 1, &server.url, &[]);

    // The permit is held while the body is incomplete.
    let mut request = fetch(&upstream, Request::CatalogAttrs);
    let mut response = request.next_response().await.unwrap();
    response.chunk().await.unwrap().unwrap();
    for priority in [Priority::Background, Priority::Client] {
        let waiting = get(upstream.fetch(file(), priority, MAX_SIZE));
        // Giving up the wait must not use up the turn in the queue.
        let result = timeout(Duration::from_millis(50), waiting).await;
        assert!(result.is_err());
    }
    drop(response);

    // The end of the body frees it as well, even if the response is kept.
    for priority in [Priority::Background, Priority::Client] {
        let mut request = upstream.fetch(file(), priority, MAX_SIZE);
        let mut response = request.next_response().await.unwrap();
        assert_eq!(read(&mut response).await.unwrap(), b"done");
        assert_eq!(get(fetch(&upstream, file())).await.unwrap(), b"done");
    }
}

#[tokio::test]
async fn cancelled_trial_does_not_banish_new_mirror() {
    let mirror = FakeServer::start_paused(|_| Reply::ok("mirror")).await;
    let main = FakeServer::start(|_| Reply::ok("main").slow(2, 0)).await;
    let upstream = unlimited(&main, &[&mirror]);

    // Start a trial on the new mirror and drop it mid-flight.
    let mut trial = fetch(&upstream, file());
    let pending = tokio::spawn(async move { trial.next_response().await });
    settles_at(1, || mirror.requests().len()).await;
    pending.abort();
    let _ = pending.await;

    // The mirror should still be tried on the next request instead of being
    // banished for REFRESH_INTERVAL.
    mirror.reply(10);
    assert_eq!(get(fetch(&upstream, file())).await.unwrap(), b"mirror");
}

#[tokio::test]
async fn mirror_returning_persistent_4xx_backs_off() {
    let broken = Arc::new(AtomicBool::new(false));
    let mirror = FakeServer::start({
        let broken = broken.clone();
        move |_| match broken.load(Relaxed) {
            false => Reply::ok("mirror"),
            true => Reply::status(403),
        }
    })
    .await;
    let main = FakeServer::start(|_| Reply::ok("main").slow(2, 0)).await;
    let upstream = unlimited(&main, &[&mirror]);

    // Measure both sources; mirror is faster.
    assert_eq!(get(fetch(&upstream, file())).await.unwrap(), b"mirror");
    assert_eq!(get(fetch(&upstream, file())).await.unwrap(), b"main");
    assert_eq!(get(fetch(&upstream, file())).await.unwrap(), b"mirror");

    // Now the mirror starts returning 403; it should back off immediately.
    broken.store(true, Relaxed);
    let before = mirror.requests().len();
    for _ in 0..3 {
        assert_eq!(get(fetch(&upstream, file())).await.unwrap(), b"main");
    }
    assert_eq!(mirror.requests().len(), before + 1);
}

#[tokio::test]
async fn non_200_success_rejected_for_files_and_allowed_for_search() {
    let server = FakeServer::start(|_| Reply::status(204)).await;
    let upstream = unlimited(&server, &[]);
    let err = fetch(&upstream, file()).next_response().await.unwrap_err();
    assert!(matches!(err, Error::Status { status, .. } if status == 204));
    let search = fetch(&upstream, Request::Search("1/x".into()))
        .next_response()
        .await
        .unwrap();
    assert_eq!(search.status(), 204);
}

#[tokio::test]
async fn failed_mirror_gets_one_test_at_a_time() {
    let fails = Arc::new(AtomicBool::new(true));
    let mirror_fails = fails.clone();
    let mirror = FakeServer::start(move |_| match mirror_fails.load(Relaxed) {
        true => Reply::status(500),
        false => Reply::ok("mirror").stalled(),
    })
    .await;
    let main = FakeServer::start(|_| Reply::ok("main")).await;
    let upstream = unlimited(&main, &[&mirror]);
    assert_eq!(get(fetch(&upstream, file())).await.unwrap(), b"main");
    fails.store(false, Relaxed);
    skip(5).await;

    // Many clients at once cause a single test.
    for _ in 0..20 {
        assert_eq!(get(fetch(&upstream, file())).await.unwrap(), b"main");
    }
    settles_at(2, || mirror.requests().len()).await;
}

/// It never stalls, but must neither pass nor occupy a permit for long.
#[tokio::test]
async fn failed_mirror_that_trickles() {
    let fails = AtomicBool::new(true);
    let mirror = FakeServer::start_paused(move |_| match fails.swap(false, Relaxed) {
        true => Reply::status(500),
        false => Reply::ok("trickles").slow(0, 0),
    })
    .await;
    let main = FakeServer::start(|_| Reply::ok("main")).await;
    let upstream = unlimited(&main, &[&mirror]);
    mirror.reply(1);
    assert_eq!(get(fetch(&upstream, file())).await.unwrap(), b"main");

    skip(5).await;
    assert_eq!(get(fetch(&upstream, file())).await.unwrap(), b"main");
    settles_at(2, || mirror.requests().len()).await;
    // The headers, and the quarters of the body.
    mirror.reply(1);
    for _ in 0..4 {
        sleep(Duration::from_millis(20)).await;
        skip(9).await;
        mirror.reply(1);
    }
    settle().await;

    // It has failed the test, and is thus left alone for longer.
    assert_eq!(get(fetch(&upstream, file())).await.unwrap(), b"main");
    settles_at(2, || mirror.requests().len()).await;
    skip(10).await;
    let body = timeout(Duration::from_secs(5), get(fetch(&upstream, file()))).await;
    assert_eq!(
        body.expect("must not wait for the mirror").unwrap(),
        b"main"
    );
    settles_at(3, || mirror.requests().len()).await;
}

/// Tests must not use up the total limit, as clients would have to wait for them.
#[tokio::test]
async fn failed_mirrors_are_tested_one_at_a_time() {
    let start_mirror = || {
        let fails = AtomicBool::new(true);
        FakeServer::start_paused(move |_| match fails.swap(false, Relaxed) {
            true => Reply::status(500),
            false => Reply::ok("trickles").slow(0, 0),
        })
    };
    let (a, b) = (start_mirror().await, start_mirror().await);
    let main = FakeServer::start(|_| Reply::ok("main")).await;
    let upstream = upstream(&client(2), 1, &main.url, &[&a, &b]);
    let tests = || a.requests().len() + b.requests().len() - 2;
    a.reply(1);
    b.reply(1);
    assert_eq!(get(fetch(&upstream, file())).await.unwrap(), b"main");

    skip(5).await;
    assert_eq!(get(fetch(&upstream, file())).await.unwrap(), b"main");
    // The headers, and a quarter of the body.
    a.reply(2);
    b.reply(2);
    settle().await;
    let other = Request::File("b".repeat(40).parse().unwrap());
    let body = timeout(Duration::from_secs(5), get(fetch(&upstream, other))).await;
    assert_eq!(body.expect("must not wait for tests").unwrap(), b"main");
    settles_at(1, tests).await;

    // The other one gets its turn after that.
    a.reply(100);
    b.reply(100);
    let both_tested = async {
        while a.requests().len() < 2 || b.requests().len() < 2 {
            get(fetch(&upstream, file())).await.unwrap();
            settle().await;
        }
    };
    timeout(Duration::from_secs(5), both_tested).await.unwrap();
}

/// A mirror that answers probes, but no other requests, makes a client wait once.
/// Then it is only tested in the background, until it works again.
#[tokio::test]
async fn failed_mirror_is_tested_in_the_background() {
    let works = Arc::new(AtomicBool::new(false));
    let mirror_works = works.clone();
    let mirror = FakeServer::start(move |path| match path {
        "/repo/versions/0/" => Reply::ok(""),
        _ if mirror_works.load(Relaxed) => Reply::ok("mirror"),
        _ => Reply::ok("mirror").stalled(),
    })
    .await;
    let main = FakeServer::start(|_| Reply::ok("main")).await;
    let upstream = unlimited(&main, &[&mirror]);
    let tests = || {
        let is_file = |head: &String| head.contains("/repo/file/");
        mirror.requests().into_iter().filter(is_file).count()
    };
    let client = async || {
        let body = timeout(Duration::from_secs(5), get(fetch(&upstream, file()))).await;
        // Lets a test in the background begin.
        sleep(Duration::from_millis(10)).await;
        body.expect("must not wait for the mirror").unwrap()
    };

    let first = tokio::spawn(get(fetch(&upstream, file())));
    settles_at(1, tests).await;
    skip(10).await;
    assert_eq!(first.await.unwrap().unwrap(), b"main");

    // Nothing happens without clients.
    skip(3600).await;
    settles_at(1, tests).await;
    for _ in 0..60 {
        assert_eq!(client().await, b"main");
        skip(60).await;
    }
    assert!((8..=20).contains(&tests()), "{}", tests());

    works.store(true, Relaxed);
    skip(300).await;
    // The probe has to succeed first if the source is down.
    let mut bodies = Vec::new();
    for _ in 0..10 {
        bodies.push(client().await);
        skip(60).await;
    }
    assert_eq!(bodies[0], b"main");
    // Not always, as both are about equally fast.
    assert!(bodies.contains(&b"mirror".to_vec()));
}
