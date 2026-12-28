// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Tests of searches in the stored manifests

use std::os::unix::fs::symlink;

use super::mirroring::fake::skip;
use super::mirroring::{Outcome, Site, Unreachable, finish, promptly, settle, start, until};
use super::*;
use crate::search::SEARCH_TIMEOUT;

const HEADER: &str = "Return from search v1\n";

/// For a site with [`many_results`], this has more than fit into socket buffers.
const LARGE: &str = "search/1/False_2_None_None_y";

const ONE_SEARCH: &str = "offline = true\nmax_searches = 1";

/// Packages with an attribute that is found as often as it has words, each time
/// with its full value: the size of the results is quadratic.
fn many_results(packages: &[&str], words: usize) -> Site {
    let mut site = Site::new(packages, &[]);
    site.actions = format!("set name=x value=\"{}\"\n", "y ".repeat(words));
    site
}

/// Has more results for [`LARGE`] than fit into memory, and takes far too long to
/// search by [`slow`].
fn endless() -> Site {
    let mut site = many_results(&["a"], 500_000);
    let line = format!("set name=x value={}\n", "a".repeat(5_000));
    site.actions += &line.repeat(2_000);
    site
}

/// Finds nothing.
fn slow(return_type: u8) -> String {
    let word = "a".repeat(1_000);
    format!("search/1/False_{return_type}_None_None_*{word}[b]*")
}

/// Waits until this many searches are possible.
async fn has_room_for(server: &TestServer, count: usize) {
    promptly(until(|| {
        server.mirror.searches.available_permits() == count
    }))
    .await;
}

#[tokio::test]
async fn queries() {
    let mut site = Site::new(&["a", "b", "dir/c"], &[]);
    site.actions = "dir path=usr/x\n".to_owned();
    let main = site.start().await;
    let down = Unreachable::new();
    for url in [&main.url, &down.url] {
        let (_state, server) = start("", Some(&site), url, &[]).await;
        for (query, status, packages) in [
            ("False_2_None_None_x", 200, &["a", "b", "dir/c"][..]),
            ("False_2_1_None_x", 200, &["a"]),
            ("False_2_1_1_x", 200, &["b"]),
            ("False_2_None_1_x", 200, &["b", "dir/c"]),
            ("False_2_None_3_x", 204, &[]),
            ("False_2_0_None_x", 204, &[]),
            ("False_2_None_None_nothing", 204, &[]),
            // Decoded once, also if a proxy has already done some of it.
            ("False_2_None_None_dir%2Fc:::x", 200, &["dir/c"]),
            ("False_2_None_None_dir/c:::x", 200, &["dir/c"]),
            ("False_2_None_None_dir%252Fc:::x", 204, &[]),
            ("", 400, &[]),
            ("x", 400, &[]),
            ("False_3_None_None_x", 400, &[]),
            ("False_2_None_None_%ff", 400, &[]),
            ("False_2_None_None_x?y", 400, &[]),
            ("../../../x", 400, &[]),
        ] {
            let mut body = String::new();
            for package in packages {
                let fmri = format!("pkg:/{package}@1,5.11:20260101T000000Z");
                body += &format!("0 2 {fmri} basename dir path=usr/x\n");
            }
            if !body.is_empty() {
                body.insert_str(0, HEADER);
            }
            let outcome = server.try_get(&format!("search/1/{query}")).await;
            let body = Some(body.into_bytes());
            assert_eq!(outcome, Outcome { status, body }, "{query}");
        }

        let path = format!("/repo/{REPO}/omnios/search/1/False_1_None_None_x");
        let head = server.request("HEAD", &path, "").await;
        assert_eq!(head.status, 200);
        let content_type = head.header("content-type");
        assert_eq!(content_type, Some("text/plain; charset=utf-8"));
        assert_eq!(head.header("cache-control"), Some(CACHE_CONTROL));
    }
    assert_eq!(main.connections(), 0);
}

#[tokio::test]
async fn only_stored_manifests_of_the_catalog() {
    let [old, new] = [["a", "b"], ["b", "c"]].map(|names| Site::new(&names, &[b"file"]));
    let (_state, server) = start(OFFLINE, Some(&old), "http://main", &[]).await;
    let repo = REPO.parse().unwrap();
    put_catalog(server.store(), &repo, &new.base(), MODIFIED_SECONDS);
    let path = "search/1/False_1_None_None_x";
    let expected = format!("{HEADER}0 1 pkg:/b@1,5.11:20260101T000000Z\n");
    let expected = Outcome::complete(expected.as_bytes());
    assert_eq!(server.try_get(path).await, expected);

    for manifest in server.store().disk().manifests().unwrap() {
        fs::remove_file(manifest.unwrap().path).unwrap();
    }
    assert_eq!(server.try_get(path).await.status, 204);
}

#[tokio::test]
async fn unreadable_manifests_are_left_out() {
    let site = Site::new(&["a", "b", "c"], &[]);
    let (_state, server) = start(OFFLINE, Some(&site), "http://main", &[]).await;
    for file in server.store().disk().manifests().unwrap() {
        let file = file.unwrap();
        let fmri = file.key.unwrap().fmri.unwrap();
        if fmri.stem() == "a" {
            // The size is all that is checked when it is opened.
            let size = fs::metadata(&file.path).unwrap().len();
            fs::write(&file.path, vec![0xff; size as usize]).unwrap();
        } else if fmri.stem() == "b" {
            // Cannot be opened, not even by root.
            fs::remove_file(&file.path).unwrap();
            symlink(&file.path, &file.path).unwrap();
        }
    }
    let expected = format!("{HEADER}0 1 pkg:/c@1,5.11:20260101T000000Z\n");
    let expected = Outcome::complete(expected.as_bytes());
    let path = "search/1/False_1_None_None_pkg.fmri:*";
    assert_eq!(server.try_get(path).await, expected);
}

/// A search does not need them. If it had the catalog replaced, there would be
/// nothing left to search while the source is down.
#[tokio::test]
async fn damaged_catalog_files_do_not_matter() {
    let site = Site::new(&["a"], &[]);
    let (state, server) = start(OFFLINE, Some(&site), "http://main", &[]).await;
    fs::remove_dir_all(state.path().join("repos/omnios%2F151060%2Fcore/catalog")).unwrap();
    for _ in 0..2 {
        let path = "search/1/False_1_None_None_pkg.fmri:*";
        assert_eq!(server.try_get(path).await.status, 200);
    }
}

#[tokio::test]
async fn parts_of_the_results() {
    let site = many_results(&["a", "b"], 3);
    let (_state, server) = start(OFFLINE, Some(&site), "http://main", &[]).await;
    for (limit, start, found) in [
        ("None", 0, "aaabbb"),
        ("None", 2, "abbb"),
        ("2", 2, "ab"),
        ("2", 0, "aa"),
        ("3", 3, "bbb"),
        ("9", 5, "b"),
        ("None", 6, ""),
    ] {
        let path = format!("search/1/False_2_{limit}_{start}_y");
        let body = server.try_get(&path).await.body.unwrap();
        let body = String::from_utf8(body).unwrap();
        let results = body.lines().skip(1);
        let packages: String = results
            .map(|line| &line["0 2 pkg:/".len()..][..1])
            .collect();
        assert_eq!(packages, found, "{path}");
    }

    // Those that are skipped cost little, no matter how large they are.
    let site = many_results(&["a"], 500_000);
    let (_state, server) = start(OFFLINE, Some(&site), "http://main", &[]).await;
    let path = "search/1/False_2_None_1000000000_y";
    assert_eq!(promptly(server.try_get(path)).await.status, 204);
}

/// This is also noticed while there are no results to send.
#[tokio::test]
async fn clients_that_leave_make_room() {
    let site = endless();
    let (_state, server) = start(ONE_SEARCH, Some(&site), "http://main", &[]).await;
    for path in [LARGE, &slow(1), &slow(2)] {
        let client = server.open(path).await;
        has_room_for(&server, 0).await;
        assert_eq!(server.try_get(path).await.status, 503);
        drop(client);
        has_room_for(&server, 1).await;
    }
}

#[tokio::test]
async fn searches_have_a_deadline() {
    let site = endless();
    let (_state, server) = start(ONE_SEARCH, Some(&site), "http://main", &[]).await;
    let aborted = Outcome {
        status: 200,
        body: None,
    };
    let failed = Outcome {
        status: 503,
        body: Some(Vec::new()),
    };
    // The first client only reads the start of the response before that.
    for (path, read, expected) in [(LARGE, 1, aborted), (&slow(2), 0, failed)] {
        let mut client = server.open(path).await;
        let mut start = vec![0; read];
        client.read_exact(&mut start).await.unwrap();
        has_room_for(&server, 0).await;
        // Leaves time for a slow machine to get here.
        let half = SEARCH_TIMEOUT.as_secs() / 2;
        skip(half).await;
        settle().await;
        has_room_for(&server, 0).await;
        skip(half).await;
        has_room_for(&server, 1).await;
        let outcome = promptly(finish(client, start)).await;
        assert!(outcome == expected, "{path}: {}", outcome.status);
    }
}

/// The results are incomplete then, and must not look otherwise.
#[tokio::test]
async fn removed_repo_aborts_searches() {
    // About 20 MB for each package.
    let site = many_results(&["a", "b"], 3_000);
    let (_state, server) = start(ONE_SEARCH, Some(&site), "http://main", &[]).await;
    let mut client = server.open(LARGE).await;
    let mut start = vec![0];
    client.read_exact(&mut start).await.unwrap();
    server
        .mirror
        .remove_repo(&REPO.parse().unwrap())
        .await
        .unwrap();
    assert!(finish(client, start).await.body.is_none());
}

/// The runtime waits for all threads at the end of the test.
#[tokio::test]
async fn shutdown_during_searches() {
    let site = endless();
    let settings = "offline = true\nmax_searches = 2";
    let (_state, server) = start(settings, Some(&site), "http://main", &[]).await;
    let _clients = [server.open(LARGE).await, server.open(&slow(2)).await];
    has_room_for(&server, 0).await;
    server.shutdown.send(()).unwrap();
    settle().await;
    skip(SHUTDOWN_TIMEOUT.as_secs()).await;
    promptly(server.task).await.unwrap().unwrap();
}
