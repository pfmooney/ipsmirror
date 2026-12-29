// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Tests that kill a child process, which is this test binary again

use std::cell::RefCell;
use std::io::{BufRead, BufReader, Lines};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::{env, thread};

use super::*;

const DIR: &str = "IPSMIRROR_CRASH_DIR";
const ACTION: &str = "IPSMIRROR_CRASH_ACTION";
const POINT: &str = "IPSMIRROR_CRASH_POINT";

const OLD: &str = "pkg://pub/old@1,5.11:20260101T000000Z";
const NEW: &str = "pkg://pub/new@1,5.11:20260201T000000Z";

thread_local! {
    static INTERLUDE: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
}

/// Runs a function when this thread next gets to a named point.
pub fn at_next_point(f: impl FnOnce() + 'static) {
    INTERLUDE.set(Some(Box::new(f)));
}

/// Called by the code under test at the named points.
pub fn reached(point: &str) {
    if let Some(interlude) = INTERLUDE.take() {
        interlude();
    }
    if env::var(POINT).is_ok_and(|wanted| wanted == point) {
        report("reached");
        loop {
            thread::park();
        }
    }
}

fn report(line: &str) {
    // The test harness may have left an unfinished line.
    println!("\n{line}");
}

struct Process {
    child: Child,
    output: Lines<BufReader<ChildStdout>>,
}

impl Process {
    fn start(dir: &Path, action: &str, point: &str) -> Self {
        let mut child = Command::new(env::current_exe().unwrap())
            .args(["--exact", "tests::crash::child_process", "--nocapture"])
            .env(DIR, dir)
            .env(ACTION, action)
            .env(POINT, point)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let output = BufReader::new(child.stdout.take().unwrap()).lines();
        Self { child, output }
    }

    fn wait_for(&mut self, line: &str) {
        let found = self.output.any(|output| output.unwrap() == line);
        assert!(found, "child ended without {line:?}");
    }
}

impl Drop for Process {
    /// Sends SIGKILL.
    fn drop(&mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

/// Not a test itself, but what the child processes run.
#[test]
fn child_process() {
    let Ok(dir) = env::var(DIR) else {
        return;
    };
    let store = Store::open(dir, true).unwrap();
    match &*env::var(ACTION).unwrap() {
        "churn" => churn(&store),
        action => act(&store, action).unwrap(),
    }
}

fn content(i: usize) -> Vec<u8> {
    format!("content {i} ").repeat(100 * i + 1).into_bytes()
}

/// All levels are acceptable, as only the hash of the content is known.
fn put_content(store: &Store, i: usize, level: u32) {
    let content = content(i);
    let data = gzip(&content, level);
    put_file(store, &repo("a/b"), &plain_payload(&content), &data).unwrap();
}

/// What the manifest of `OLD` has after "replace manifest". As the catalog
/// lists it from the start, the one before is outdated.
fn replacement() -> Payload {
    payload(b"y", b"y")
}

fn old_catalog() -> Catalog {
    Catalog::new(&[package(OLD, &manifest(OLD, &[replacement()]))])
}

fn new_catalog() -> Catalog {
    Catalog::new(&[package(NEW, b"")])
}

fn set_up() -> TempDir {
    let (dir, store) = open();
    let repo = add_empty_repo(&store, "a/b");
    let mut payloads: Vec<_> = (0..10).map(|i| plain_payload(&content(i))).collect();
    payloads.push(payload(b"x", b"x"));
    put_package(&store, &repo, NEW, &payloads);
    put_package(&store, &repo, OLD, &payloads[10..]);
    for i in 0..3 {
        put_content(&store, i, 6);
    }
    old_catalog().put(&store, &repo).unwrap();
    dir
}

fn act(store: &Store, action: &str) -> Result<()> {
    let repo = repo("a/b");
    match action {
        "write file" => {
            let payload = payload(b"x", b"x");
            let wanted = store.wanted_file(&repo, &payload.name)?.unwrap();
            let writer = written(store, b"x");
            reached("file written");
            store.commit_file(&wanted, writer)
        }
        "add variant" => {
            put_content(store, 1, 1);
            Ok(())
        }
        "remove files" => store.remove_files(&FileFilter::default()).map(|_| ()),
        "replace manifest" => {
            // Of the same size as the old one, so that only the hash differs.
            put_package(store, &repo, OLD, &[replacement()]);
            Ok(())
        }
        "replace catalog" => new_catalog().put(store, &repo),
        "replace lost catalog" => {
            let new = new_catalog();
            let attrs = written(store, &new.attrs);
            let mut catalog = store.new_catalog(&repo, attrs, false)?.unwrap();
            let name = "catalog.base.C".parse().unwrap();
            catalog.add(&name, written(store, &new.base))?;
            fs::remove_dir_all(path(store, "repos/a%2Fb/catalog")).unwrap();
            store.put_catalog(&store.db().repo(&repo)?, catalog)
        }
        "remove repo" => store.remove_repo(&repo).map(drop),
        _ => unreachable!("{action}"),
    }
}

/// Kills a child at the given point of an action, and returns the store as it
/// was left.
fn crash(action: &str, point: &str) -> (TempDir, Store) {
    let dir = set_up();
    let mut process = Process::start(dir.path(), action, point);
    process.wait_for("reached");
    drop(process);

    let store = Store::open(dir.path(), true).unwrap();
    check_invariants(&store);
    (dir, store)
}

#[test]
fn killed_at_every_point() {
    for (action, points) in [
        (
            "write file",
            &["file written", "file synced", "renamed", "file in place"][..],
        ),
        ("add variant", &["renamed", "file in place"]),
        ("remove files", &["rows deleted", "unlinked"]),
        (
            "replace manifest",
            &[
                "manifest synced",
                "renamed",
                "manifest in place",
                "manifest switched",
            ],
        ),
    ] {
        for point in points {
            let (_dir, store) = crash(action, point);
            // What was interrupted can be done again.
            act(&store, action).unwrap();
            check_invariants(&store);
        }
    }
}

#[test]
fn killed_while_replacing_a_catalog() {
    for (point, expected) in [
        ("renamed", old_catalog()),
        ("catalog in place", old_catalog()),
        ("catalog switched", new_catalog()),
    ] {
        let (_dir, store) = crash("replace catalog", point);
        assert_eq!(
            attrs(&store, &repo("a/b")).unwrap(),
            expected.attrs,
            "{point}"
        );
        act(&store, "replace catalog").unwrap();
        check_invariants(&store);
    }
}

/// The new files have the same names and sizes as the lost ones, which the
/// database still refers to.
#[test]
fn killed_while_replacing_a_lost_catalog() {
    let (_dir, store) = crash("replace lost catalog", "catalog in place");
    assert_eq!(attrs(&store, &repo("a/b")), None);
}

#[test]
fn killed_while_removing_a_repo() {
    let (_dir, store) = crash("remove repo", "rows deleted");
    assert!(store.db().status().unwrap().repos.is_empty());
    // The files that were left are not in the way of adding it again.
    let repo = add_empty_repo(&store, "a/b");
    put_package(&store, &repo, OLD, &[]);
    new_catalog().put(&store, &repo).unwrap();
    assert_eq!(attrs(&store, &repo).unwrap(), new_catalog().attrs);
}

/// Adds and removes files until killed.
fn churn(store: &Store) {
    for level in (1..=9).cycle() {
        for i in 0..10 {
            put_content(store, i, level);
        }
        let half = FileFilter {
            min_size: Some(list_files(store)[5].size),
            ..FileFilter::default()
        };
        store.remove_files(&half).unwrap();
        new_catalog().put(store, &repo("a/b")).unwrap();
        report("round");
    }
}

/// Where this kills the child is up to chance, but the outcome is not.
#[test]
fn killed_anywhere() {
    let dir = set_up();
    for delay in 0..10 {
        let mut process = Process::start(dir.path(), "churn", "");
        process.wait_for("round");
        thread::sleep(Duration::from_millis(delay));
        drop(process);
        check_invariants(&Store::open(dir.path(), true).unwrap());
    }
}
