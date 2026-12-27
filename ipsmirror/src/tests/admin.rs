// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Tests of admin commands against a real server, over its socket.

use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::SystemTime;

use clap::Parser;
use ips_catalog::Package;
use ipsmirror_store::FileFilter;
use rusqlite::Connection;

use super::mirroring::fake::{FakeServer, Reply};
use super::mirroring::{ATTRS, Site, Unreachable, requests, until};
use super::*;
use crate::admin;
use crate::cli::{Cli, Command};

/// Runs a command line. Errors are returned as they are shown.
async fn run(state: &Path, command: &str) -> Result<String, String> {
    let args = ["ipsmirror"].into_iter().chain(command.split_whitespace());
    let Command::Admin(command) = Cli::try_parse_from(args)
        .map_err(|error| error.to_string())?
        .command
    else {
        panic!("not an admin command");
    };
    let result = command.run(state).await;
    result.map_err(|error| format!("{error:#}"))
}

struct AdminServer {
    state: TempDir,
    server: TestServer,
}

impl AdminServer {
    async fn start(state: TempDir, settings: &str) -> Self {
        let server = TestServer::start(state.path(), settings).await;
        let listener = admin::bind(state.path()).unwrap();
        let router = admin::router(server.mirror.clone());
        tokio::spawn(axum::serve(listener, router).into_future());
        Self { state, server }
    }

    async fn new() -> Self {
        Self::start(tempfile::tempdir().unwrap(), OFFLINE).await
    }

    async fn run(&self, command: &str) -> Result<String, String> {
        run(self.state.path(), command).await
    }

    async fn ok(&self, command: &str) -> String {
        self.run(command).await.unwrap()
    }

    async fn fails(&self, command: &str, expected: &str) {
        let error = self.run(command).await.unwrap_err();
        assert!(error.contains(expected), "{command}: {error}");
    }

    fn file_sizes(&self) -> Vec<u64> {
        let files = self.server.store().db().list_files(&FileFilter::default());
        let mut sizes: Vec<_> = files.unwrap().iter().map(|file| file.size).collect();
        sizes.sort();
        sizes
    }
}

#[tokio::test]
async fn managing_repos() {
    let admin = AdminServer::new().await;
    assert_eq!(admin.ok("repo list").await, "");

    let path = "/repo/a/b/versions/0";
    assert_eq!(admin.server.status(path).await, 404);
    let add = "repo add a/b HTTP://Main:80/x/ --mirror https://two --mirror https://one/";
    assert_eq!(admin.ok(add).await, "");
    assert_eq!(admin.server.status(path).await, 200);
    admin.ok("repo add z http://other").await;
    let list = "a/b http://main/x https://one https://two\nz http://other\n";
    assert_eq!(admin.ok("repo list").await, list);

    admin.fails(add, "repository a/b already exists").await;
    assert_eq!(admin.ok("repo list").await, list);

    assert_eq!(admin.ok("repo set a/b http://new").await, "");
    let list = "a/b http://new\nz http://other\n";
    assert_eq!(admin.ok("repo list").await, list);

    assert_eq!(admin.ok("repo remove a/b").await, "");
    assert_eq!(admin.server.status(path).await, 404);
    assert_eq!(admin.ok("repo list").await, "z http://other\n");

    for command in ["repo remove a/b", "repo set a/b http://new"] {
        admin.fails(command, "unknown repository a/b").await;
    }
}

#[tokio::test]
async fn invalid_repos() {
    let admin = AdminServer::new().await;
    admin.ok("repo add known http://main").await;
    for (args, expected) in [
        ("known ftp://x", "invalid source URL \"ftp://x\""),
        ("known x", "invalid source URL"),
        ("known http://user@x", "invalid source URL"),
        ("known http://x?q", "invalid source URL"),
        ("known http://x#f", "invalid source URL"),
        ("known http://x --mirror y", "invalid source URL \"y\""),
        (
            "known http://x/ --mirror http://y --mirror http://X",
            "http://x is both the main source and a mirror",
        ),
        ("../x http://x", "invalid repository name \"../x\""),
    ] {
        for command in ["add", "set"] {
            admin
                .fails(&format!("repo {command} {args}"), expected)
                .await;
        }
    }
    admin
        .fails("repo remove /", "invalid repository name")
        .await;
    assert_eq!(admin.ok("repo list").await, "known http://main\n");
}

#[tokio::test]
async fn status() {
    let admin = AdminServer::new().await;
    assert_eq!(admin.ok("status").await, "files in total:  0 (0 bytes)\n");

    let store = admin.server.store();
    let [repo, failing] = [REPO, "x"].map(|name| name.parse().unwrap());
    admin.ok(&format!("repo add {REPO} http://main")).await;
    admin.ok("repo add x http://main").await;
    fill(store, &repo);
    for (repo, result) in [(&repo, Ok(())), (&failing, Err("no luck"))] {
        let repo = store.db().repo(repo).unwrap();
        store.db().record_refresh(&repo, result).unwrap();
    }

    let packages = CatalogPart::parse(BASE).unwrap().packages().count();
    let time = |repo| {
        let state = store.db().refresh_state(repo).unwrap();
        httpdate::fmt_http_date(state.last_check.unwrap())
    };
    let expected = format!(
        "{REPO}
  catalog:       {packages} packages
  last check:    {0}
  last success:  {0}
  manifests:     1 ({1:.1} KiB)
  files:         1 ({2} bytes)

x
  catalog:       0 packages
  last check:    {3}
  last success:  never
  last error:    no luck
  manifests:     0 (0 bytes)
  files:         0 (0 bytes)

files in total:  1 ({2} bytes)
",
        time(&repo),
        MANIFEST.len() as f64 / 1024.0,
        FILE.len(),
        time(&failing),
    );
    assert_eq!(admin.ok("status").await, expected);
}

/// Stores a package that uses one file of the given size.
fn add_package(store: &Store, repo: &RepoName, fmri: &str, size: usize) {
    let content = vec![b'x'; size];
    let mut hasher = Hasher::new(HashAlgorithm::Sha1);
    hasher.update(&content);
    let hash = hasher.finish().value().clone();
    let manifest = format!("set name=pkg.fmri value={fmri}\nfile {hash} path=x pkg.size={size}\n");
    let package = Package {
        fmri: fmri.parse().unwrap(),
        manifest_digest: None,
    };
    store
        .put_manifest(
            &store.db().repo(repo).unwrap(),
            &package,
            written(store, manifest.as_bytes(), 0),
        )
        .unwrap();
    let wanted = store.wanted_file(repo, &hash).unwrap().unwrap();
    store
        .commit_file(&wanted, written(store, &content, 0))
        .unwrap();
}

/// The sizes tell which file is which:
///
/// | Size | Used by      | Published | Downloaded  | Accessed   |
/// |------|--------------|-----------|-------------|------------|
/// | 10   | `web/old`, a | 2020      | 50 days ago | never      |
/// | 2000 | `web/new`, a | 2999      | 50 days ago | 5 days ago |
/// | 30   | `lib/new`, b | 2999      | 5 days ago  | never      |
/// | 40   | nothing      |           | 50 days ago | never      |
async fn server_with_files() -> AdminServer {
    let state = tempfile::tempdir().unwrap();
    let store = Store::open(state.path(), true).unwrap();
    let [a, b, removed] = ["a", "b", "removed"].map(|name| add_repo(&store, name));
    add_package(&store, &a, "pkg://p/web/old@1,5.11-1:20200101T000000Z", 10);
    add_package(
        &store,
        &a,
        "pkg://p/web/new@1,5.11-1:29990101T000000Z",
        2000,
    );
    add_package(&store, &b, "pkg://p/lib/new@1,5.11-1:29990101T000000Z", 30);
    add_package(&store, &removed, "pkg://p/x@1,5.11-1:20200101T000000Z", 40);
    drop(store.remove_repo(&removed).unwrap());
    drop(store);

    let days_ago = |days: u64| {
        let time = SystemTime::now() - Duration::from_secs(days * 24 * 3600);
        time.duration_since(UNIX_EPOCH).unwrap().as_secs()
    };
    let database = Connection::open(state.path().join("state.db")).unwrap();
    for (condition, column, days) in [
        ("size != 30", "downloaded", 50),
        ("size = 30", "downloaded", 5),
        ("size = 2000", "accessed", 5),
    ] {
        let sql = format!("UPDATE file SET {column} = ? WHERE {condition}");
        database.execute(&sql, [days_ago(days)]).unwrap();
    }
    drop(database);
    AdminServer::start(state, OFFLINE).await
}

#[tokio::test]
async fn pruning() {
    let admin = server_with_files().await;
    // Each selects something else, so that none can be mistaken for another.
    for (criterion, count, bytes) in [
        ("--package web/*", 2, 2010),
        ("--repo b", 1, 30),
        ("--published-before 90d", 1, 10),
        ("--downloaded-before 20d", 3, 2050),
        ("--accessed-before 480h", 2, 50),
        ("--min-size 1K", 1, 2000),
        ("--unused", 1, 40),
    ] {
        let output = admin.ok(&format!("prune {criterion} --dry-run")).await;
        let expected = format!("would remove {count} files, {bytes} bytes\n");
        assert_eq!(output, expected, "{criterion}");
    }
    assert_eq!(admin.file_sizes(), [10, 30, 40, 2000]);

    let output = admin.ok("prune --repo a --min-size 11").await;
    assert_eq!(output, "removed 1 files, 2000 bytes\n");
    assert_eq!(admin.file_sizes(), [10, 30, 40]);

    // Pre-1970 cutoff (30000d ago) serializes cleanly without failing on SystemTime.
    let output = admin.ok("prune --published-before 30000d --dry-run").await;
    assert_eq!(output, "would remove 0 files, 0 bytes\n");
}

#[tokio::test]
async fn refuses_to_prune() {
    let admin = server_with_files().await;
    for (args, expected) in [
        ("", "at least one criterion is needed"),
        ("--dry-run", "at least one criterion is needed"),
        ("--repo c", "unknown repository c"),
        ("--unused --repo a", "unused files have no package"),
        ("--accessed-before 90", "expected a number of hours or days"),
        ("--accessed-before 3m", "expected a number of hours or days"),
        ("--accessed-before -3d", "unexpected argument"),
        (
            "--accessed-before 999999999999999999d",
            "expected a number of hours or days",
        ),
        ("--min-size 1T", "expected a number of bytes"),
    ] {
        admin.fails(&format!("prune {args}"), expected).await;
    }
    assert_eq!(admin.file_sizes().len(), 4);
}

#[tokio::test]
async fn socket() {
    let state = tempfile::tempdir().unwrap();
    let dir = state.path().join("admin");
    let stopped = "the server is not running";
    assert!(
        run(state.path(), "status")
            .await
            .unwrap_err()
            .contains(stopped)
    );

    // As left by an earlier run, but open to everyone.
    drop(Store::open(state.path(), true).unwrap());
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).unwrap();
    drop(UnixListener::bind(dir.join("socket")).unwrap());
    assert!(
        run(state.path(), "status")
            .await
            .unwrap_err()
            .contains(stopped)
    );

    let admin = AdminServer::start(state, OFFLINE).await;
    admin.ok("status").await;
    let permissions = fs::metadata(&dir).unwrap().permissions();
    assert_eq!(permissions.mode() & 0o777, 0o700);
    let sock_perms = fs::metadata(dir.join("socket")).unwrap().permissions();
    assert_eq!(sock_perms.mode() & 0o777, 0o600);

    // Symlinked admin directory must be rejected by `admin::bind`.
    let sym_state = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(target.path(), sym_state.path().join("admin")).unwrap();
    assert!(admin::bind(sym_state.path()).is_err());

    struct RestorePermissions<'a>(&'a Path, fs::Permissions);
    impl Drop for RestorePermissions<'_> {
        fn drop(&mut self) {
            let _ = fs::set_permissions(self.0, self.1.clone());
        }
    }
    let _restore = RestorePermissions(&dir, permissions);
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap();
    // This does not stop root.
    if fs::read_dir(&dir).is_err() {
        admin.fails("status", "only the user of the server").await;
    }
}

#[tokio::test]
async fn long_socket_path() {
    let dir = tempfile::tempdir().unwrap();
    let start = dir.path().as_os_str().len() + "//admin/socket".len();
    // The longest possible path depends on the system.
    let works = (start..120).map(|length| {
        let state = dir.path().join("x".repeat(length - start + 1));
        let bound = admin::bind(&state);
        let connected = UnixStream::connect(admin::socket_path(&state));
        assert_eq!(bound.is_ok(), connected.is_ok());
        bound.is_ok()
    });
    let works: Vec<_> = works.collect();
    assert!(works.contains(&true) && works.contains(&false));
}

#[tokio::test]
async fn lost_connection() {
    let state = tempfile::tempdir().unwrap();
    fs::create_dir(state.path().join("admin")).unwrap();
    let listener = UnixListener::bind(admin::socket_path(state.path())).unwrap();
    let server = tokio::task::spawn_blocking(move || drop(listener.accept().unwrap()));
    let error = run(state.path(), "repo remove a").await.unwrap_err();
    assert!(error.contains("may still complete"), "{error}");
    server.await.unwrap();
}

#[tokio::test]
async fn catalogs_are_fetched() {
    let (a, b) = (Site::new(&["a"], &[]), Site::new(&["b1", "b2"], &[]));
    let (main_a, main_b) = (a.start().await, b.start().await);
    let admin = AdminServer::start(tempfile::tempdir().unwrap(), "").await;
    let has_packages = |count| {
        let status = admin.server.store().db().status().unwrap();
        status.repos[0].catalog_packages == count
    };
    admin.ok(&format!("repo add {REPO} {}", main_a.url)).await;
    until(|| has_packages(1)).await;
    let checks = || {
        let paths = requests(&main_a);
        paths.iter().filter(|path| *path == ATTRS).count()
    };
    // This may join the first check, but the next one cannot.
    admin.ok(&format!("refresh {REPO}")).await;
    let before = checks();
    admin.ok(&format!("refresh {REPO}")).await;
    assert_eq!(checks(), before + 1);

    admin.ok(&format!("repo set {REPO} {}", main_b.url)).await;
    until(|| has_packages(2)).await;
    admin.ok(&format!("refresh {REPO}")).await;
    assert_eq!(checks(), before + 1);

    let live = Arc::downgrade(&admin.server.mirror.repos()[&REPO.parse().unwrap()]);
    admin.ok(&format!("repo remove {REPO}")).await;
    until(|| live.strong_count() == 0).await;
}

#[tokio::test]
async fn failed_refresh() {
    let admin = AdminServer::start(tempfile::tempdir().unwrap(), "").await;
    let broken = FakeServer::start(|_| Reply::status(404)).await;
    admin.ok(&format!("repo add broken {}", broken.url)).await;
    admin
        .fails("refresh broken", "responded with status 404")
        .await;

    let down = Unreachable::new();
    admin.ok(&format!("repo add down {}", down.url)).await;
    let last_error = || {
        let state = admin
            .server
            .store()
            .db()
            .refresh_state(&"down".parse().unwrap());
        state.unwrap().last_error
    };
    until(|| last_error().is_some()).await;
    let expected = format!("main source {} is down", down.url);
    admin.fails("refresh down", &expected).await;
    // The status still has the cause.
    assert!(last_error().unwrap().contains("refused"));

    admin.fails("refresh x", "unknown repository x").await;
    admin.fails("refresh /", "invalid repository name").await;

    let admin = AdminServer::new().await;
    admin.ok(&format!("repo add a {}", broken.url)).await;
    admin.fails("refresh a", "`offline` setting").await;
    assert!(admin.ok("status").await.contains("last check:    never"));
}

#[tokio::test(start_paused = true)]
async fn server_that_does_not_respond() {
    let state = tempfile::tempdir().unwrap();
    let _listener = admin::bind(state.path()).unwrap();
    let error = run(state.path(), "status").await.unwrap_err();
    assert!(error.contains("does not respond"), "{error}");
}
