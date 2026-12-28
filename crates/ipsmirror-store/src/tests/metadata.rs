// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::rc::Rc;
use std::thread;
use std::time::SystemTime;

use super::crash::at_next_point;
use super::*;

const A1: &str = "pkg://pub/a@1,5.11:20260101T000000Z";
const A2: &str = "pkg://pub/a@2,5.11:20260201T000000Z";
const B1: &str = "pkg://pub/dir/b@1,5.11:20260301T000000Z";

fn open_with_repo() -> (TempDir, Store, RepoName) {
    let (dir, store) = open();
    let repo = add_empty_repo(&store, "os/core");
    (dir, store, repo)
}

fn modified(file: &File) -> Option<SystemTime> {
    file.metadata().unwrap().modified().ok()
}

#[test]
fn repo_sources() {
    let (dir, store, repo) = open_with_repo();
    let other = super::repo("other");
    let current = |store: &Store| {
        let repos = store.db().repos().unwrap().by_name.into_iter();
        repos
            .map(|(name, repo)| (name, repo.sources().clone()))
            .collect::<BTreeMap<_, _>>()
    };
    let old = sources("http://main", &["http://mirror"]);
    assert_eq!(current(&store), [(repo.clone(), old.clone())].into());
    let new = sources("http://new", &["http://b", "http://a"]);
    let error = store.add_repo(&repo, &new).unwrap_err();
    assert!(matches!(error, Error::RepoExists(name) if name == repo));
    let error = store.set_sources(&other, &new).unwrap_err();
    assert!(matches!(error, Error::UnknownRepo(_)));
    assert_eq!(current(&store)[&repo], old);

    let catalog = Catalog::new(&[package(A1, &manifest(A1, &[]))]);
    catalog.put(&store, &repo).unwrap();
    put_package(&store, &repo, A1, &[]);
    let first = store.set_sources(&repo, &new).unwrap();
    let alone = sources("http://main", &[]);
    let second = store.add_repo(&other, &alone).unwrap();
    assert!(second.number > first.number);
    assert_eq!((first.by_name.len(), second.by_name.len()), (1, 2));
    drop(store);
    let store = Store::open(dir.path(), true).unwrap();
    assert_eq!(
        current(&store),
        [(repo.clone(), new), (other.clone(), alone)].into()
    );
    assert_eq!(attrs(&store, &repo).unwrap(), catalog.attrs);
    assert_eq!(store.db().status().unwrap().repos[0].manifests, 1);

    drop(store.remove_repo(&other).unwrap());
    assert!(store.remove_repo(&repo).unwrap().by_name.is_empty());
    // The old mirrors do not come back.
    add_empty_repo(&store, "os/core");
    assert_eq!(current(&store)[&repo], old);
}

#[test]
fn catalog_switch() {
    let (dir, store, repo) = open_with_repo();
    let find = |name| store.find_catalog_file(&repo, name).unwrap();
    assert!(find("catalog.attrs").is_none());
    assert!(store.db().publisher(&repo).unwrap().is_none());
    let old = Catalog::new(&[package(A1, b"")]);
    let new = Catalog::new(&[package(A2, b""), package(B1, b"")]);
    old.put(&store, &repo).unwrap();
    let base = find("catalog.base.C").unwrap();
    assert!(find("../1/catalog.base.C").is_none());
    new.put(&store, &repo).unwrap();
    assert_eq!(catalogs_on_disk(&store, &repo), 1);

    // What was opened before stays readable.
    assert_eq!(modified(&base), Some(UNIX_EPOCH + MODIFIED));
    assert_eq!(read(base), old.base);

    assert_eq!(attrs(&store, &repo).unwrap(), new.attrs);
    let again = store.new_catalog(&repo, written(&store, &new.attrs), false);
    assert!(again.unwrap().is_none());
    assert_eq!(store.db().missing_manifests(&repo).unwrap().len(), 2);
    assert_eq!(store.db().publisher(&repo).unwrap().unwrap(), "pub");
    drop(store);
    let store = Store::open(dir.path(), true).unwrap();
    assert_eq!(attrs(&store, &repo).unwrap(), new.attrs);
    check_invariants(&store);
}

#[test]
fn failed_catalog_switch() {
    let (_dir, store, repo) = open_with_repo();
    let old = Catalog::new(&[package(A1, b"")]);
    old.put(&store, &repo).unwrap();
    let trigger = "CREATE TEMP TRIGGER t BEFORE INSERT ON catalog_package
        BEGIN SELECT RAISE(FAIL, ''); END";
    store.db().lock().execute_batch(trigger).unwrap();
    let error = Catalog::new(&[package(A2, b"")])
        .put(&store, &repo)
        .unwrap_err();
    assert!(matches!(error, Error::Database(_)));
    assert_eq!(attrs(&store, &repo).unwrap(), old.attrs);
    check_invariants(&store);
}

#[test]
fn catalog_is_always_available() {
    let (_dir, store, repo) = open_with_repo();
    let catalogs = [A1, A2].map(|fmri| Catalog::new(&[package(fmri, b"")]));
    catalogs[0].put(&store, &repo).unwrap();
    thread::scope(|scope| {
        let writer = scope.spawn(|| {
            for i in 0..100 {
                catalogs[i % 2].put(&store, &repo).unwrap();
            }
        });
        while !writer.is_finished() {
            let attrs = attrs(&store, &repo).unwrap();
            assert!(catalogs.iter().any(|catalog| catalog.attrs == attrs));
        }
    });
    check_invariants(&store);
}

#[test]
fn rejects_invalid_catalogs() {
    let (_dir, store, repo) = open_with_repo();
    let good = Catalog::new(&[package(A1, b"")]);
    good.put(&store, &repo).unwrap();
    let other = Catalog::new(&[package(B1, b"")]);
    let put = |files: &[&str]| {
        let attrs = written(&store, &other.attrs);
        let mut new = store.new_catalog(&repo, attrs, false).unwrap().unwrap();
        for name in files {
            new.add(&name.parse().unwrap(), written(&store, &other.base))?;
        }
        store.put_catalog(&current(&store, &repo), new)
    };
    assert!(matches!(
        put(&[]),
        Err(Error::Rejected(Rejection::MissingFile(_)))
    ));
    let error = put(&["catalog.base.C", "catalog.other.C"]);
    assert!(matches!(
        error,
        Err(Error::Rejected(Rejection::UnlistedFile(_)))
    ));

    for index in 0..2 {
        let mut corrupt = Catalog::new(&[package(A2, b"")]);
        [&mut corrupt.attrs, &mut corrupt.base][index][10] ^= 1;
        let error = corrupt.put(&store, &repo).unwrap_err();
        assert!(matches!(
            error,
            Error::Rejected(Rejection::Signature { .. })
        ));
    }
    let error = good.put(&store, &super::repo("unknown")).unwrap_err();
    assert!(matches!(error, Error::UnknownRepo(_)));

    assert_eq!(attrs(&store, &repo).unwrap(), good.attrs);
    check_invariants(&store);
}

#[test]
fn damaged_catalog_reads_as_absent() {
    let (_dir, store, repo) = open_with_repo();
    let catalog = Catalog::new(&[package(A1, b"")]);
    catalog.put(&store, &repo).unwrap();
    let file = path(&store, "repos").join("os%2Fcore/catalog/1/catalog.base.C");
    fs::write(file, "short").unwrap();
    assert!(attrs(&store, &repo).is_some());
    let base = store.find_catalog_file(&repo, "catalog.base.C").unwrap();
    assert!(base.is_none());
    assert!(attrs(&store, &repo).is_none());
    assert_eq!(catalogs_on_disk(&store, &repo), 0);
    assert!(store.db().missing_manifests(&repo).unwrap().is_empty());
    catalog.put(&store, &repo).unwrap();
    check_invariants(&store);
}

#[test]
fn manifest_life_cycle() {
    let (_dir, store, repo) = open_with_repo();
    let missing = || store.db().missing_manifests(&repo).unwrap();
    let text = manifest(A1, &[]);
    let old = package(A1, &text);
    Catalog::new(std::slice::from_ref(&old))
        .put(&store, &repo)
        .unwrap();
    assert_eq!(missing(), std::slice::from_ref(&old));
    let current_manifests = || {
        let list = |publisher| store.catalog_manifests(&repo, publisher).unwrap();
        assert_eq!(list(Some("other")).count(), 0);
        let read = |(_, file): (_, Result<Option<File>>)| file.unwrap().map(read);
        list(None).map(read).collect::<Vec<_>>()
    };
    let short_fmri = "a@1,5.11:20260101T000000Z".parse().unwrap();
    let find = || store.find_manifest(&repo, &short_fmri).unwrap();
    let listed = store.db().catalog_package(&repo, &short_fmri).unwrap();
    assert_eq!(listed.as_ref(), Some(&old));
    assert!(find().is_none());

    store
        .put_manifest(&current(&store, &repo), &old, written(&store, &text))
        .unwrap();
    assert!(missing().is_empty());
    let found = find().unwrap();
    assert_eq!(modified(&found), Some(UNIX_EPOCH + MODIFIED));
    assert_eq!(read(found), text);
    assert_eq!(current_manifests(), [Some(text.clone())]);

    // The same version was signed again upstream.
    let new_text = [&text[..], b"set name=x value=y\n"].concat();
    let new = package(A1, &new_text);
    Catalog::new(std::slice::from_ref(&new))
        .put(&store, &repo)
        .unwrap();
    assert_eq!(missing(), std::slice::from_ref(&new));
    assert!(find().is_none());
    assert_eq!(current_manifests(), []);
    store
        .put_manifest(&current(&store, &repo), &new, written(&store, &new_text))
        .unwrap();
    assert_eq!(read(find().unwrap()), new_text);
    // The download of the old one took longer.
    store
        .put_manifest(&current(&store, &repo), &old, written(&store, &text))
        .unwrap();
    assert_eq!(read(find().unwrap()), new_text);
    assert_eq!(current_manifests(), [Some(new_text)]);
    assert!(missing().is_empty());

    // What vanishes from the catalog stays available.
    Catalog::new(&[]).put(&store, &repo).unwrap();
    assert!(missing().is_empty());
    assert!(find().is_some());
    assert_eq!(current_manifests(), []);
    check_invariants(&store);

    let on_disk = store.disk().manifests().unwrap().next().unwrap().unwrap();
    fs::write(on_disk.path, "short").unwrap();
    assert!(find().is_none());
    check_invariants(&store);
}

#[test]
fn rejects_wrong_manifests() {
    let (_dir, store, repo) = open_with_repo();
    let text = manifest(A1, &[]);
    let unlisted = |fmri| Package {
        manifest_digest: None,
        ..package(fmri, b"")
    };
    let put = |package, text| match store.put_manifest(
        &current(&store, &repo),
        &package,
        written(&store, text),
    ) {
        Err(Error::Rejected(rejection)) => rejection,
        result => panic!("{result:?}"),
    };
    assert!(matches!(put(package(A1, &text), b"x"), Rejection::Mismatch));
    assert!(matches!(
        put(package(A1, b"\xff"), b"\xff"),
        Rejection::Encoding(_)
    ));
    assert!(matches!(
        put(package(A1, b"x"), b"x"),
        Rejection::Manifest(_)
    ));
    assert!(matches!(put(unlisted(A2), &text), Rejection::WrongPackage));
    assert!(matches!(put(unlisted(A1), b""), Rejection::WrongPackage));
    let other = manifest(&A1.replace("pub", "other"), &[]);
    assert!(matches!(put(unlisted(A1), &other), Rejection::WrongPackage));
    assert_eq!(manifest_rows(&store), []);
    // Old ones do not name a publisher. With a digest, the catalog decides.
    let nameless = manifest(&A1.replace("//pub", ""), &[]);
    for (package, text) in [(unlisted(A1), &nameless), (package(A1, &other), &other)] {
        let writer = written(&store, text);
        store
            .put_manifest(&current(&store, &repo), &package, writer)
            .unwrap();
    }
    store
        .put_manifest(
            &current(&store, &repo),
            &unlisted(A1),
            written(&store, &text),
        )
        .unwrap();
}

#[test]
fn long_package_name() {
    let (_dir, store, repo) = open_with_repo();
    let fmri = format!("pkg://pub/{}x@1,5.11", "a+/".repeat(300));
    put_package(&store, &repo, &fmri, &[]);
    let found = store.find_manifest(&repo, &fmri.parse().unwrap()).unwrap();
    assert_eq!(read(found.unwrap()), manifest(&fmri, &[]));
    check_invariants(&store);
}

#[test]
fn payloads_of_a_repo() {
    let (_dir, store, repo) = open_with_repo();
    let other = add_empty_repo(&store, "other");
    let (old, new) = (payload(b"x", b"old"), payload(b"x", b"new"));
    put_package(&store, &repo, A2, std::slice::from_ref(&new));
    put_package(
        &store,
        &repo,
        A1,
        &[old.clone(), old.clone(), payload(b"y", b"y")],
    );
    let name = old.name;
    let former = payload(b"x", b"former");
    put_package(&store, &repo, "pkg://former/x@1,5.11", &[former]);
    let find = |repo| {
        let found = store.db().requirements(repo, &name).unwrap();
        let hashes = found.into_iter().map(|r| r.file.digests.sha1.unwrap());
        hashes.collect::<Vec<_>>()
    };
    let [new, old, former] =
        [&b"new"[..], b"old", b"former"].map(|data| sha1(data).value().clone());
    let all = [new.clone(), old.clone(), former];
    assert_eq!(find(&repo), all);
    Catalog::new(&[]).put(&store, &repo).unwrap();
    assert_eq!(find(&repo), all);
    // Older packages of the publisher count without being in the catalog.
    let catalog = Catalog::new(&[package(B1, b"")]);
    catalog.put(&store, &repo).unwrap();
    assert_eq!(find(&repo), [new, old]);
    assert!(find(&other).is_empty());
}

#[test]
fn invalid_payloads_are_left_out() {
    let (_dir, store, repo) = open_with_repo();
    let good = payload(b"good", b"good");
    let mut huge = payload(b"huge", b"huge");
    huge.size = Some(u64::MAX);
    let mut contradictory = payload(b"bad", b"bad");
    contradictory.compressed.push(sha1(b"other"));
    let mut text = manifest(A1, &[good.clone(), huge.clone(), contradictory.clone()]);
    text.extend(b"file nohash path=x\n");
    store
        .put_manifest(
            &current(&store, &repo),
            &package(A1, &text),
            written(&store, &text),
        )
        .unwrap();
    let count = |payload: Payload| {
        let found = store.db().requirements(&repo, &payload.name);
        found.unwrap().len()
    };
    assert_eq!([good, huge, contradictory].map(count), [1, 0, 0]);
}

/// Stores files with sizes from 1 to 6, and packages using them.
fn set_up_shared_files(store: &Store, repo: &RepoName, other: &RepoName) -> [Payload; 6] {
    let contents: [&[u8]; 6] = [b"1", b"22", b"333", b"4444", b"55555", b"666666"];
    let payloads = contents.map(|content| payload(content, content));
    // All files are needed by a manifest when they are stored.
    let temporary = add_repo(store, "temporary", &payloads);
    for (payload, content) in payloads.iter().zip(contents) {
        put_file(store, &temporary, payload, content).unwrap();
    }
    drop(store.remove_repo(&temporary).unwrap());

    let [only_a, both, both_repos, _unused, differing, undated] = payloads.clone();
    let mut different_bytes = differing.clone();
    different_bytes.compressed = vec![sha1(b"different")];
    let a1 = [only_a, both.clone(), both_repos.clone(), differing];
    put_package(store, repo, A1, &a1);
    put_package(store, repo, B1, &[both]);
    put_package(store, other, A1, &[both_repos, different_bytes]);
    put_package(store, other, "pkg://pub/undated@1,5.11", &[undated]);
    payloads
}

fn select(store: &Store, filter: FileFilter) -> Vec<u64> {
    let files = store.db().list_files(&filter).unwrap();
    let mut sizes: Vec<_> = files.iter().map(|file| file.size).collect();
    sizes.sort();
    sizes
}

#[test]
fn filters() {
    let (dir, store, repo) = open_with_repo();
    let other = add_empty_repo(&store, "other");
    let payloads = set_up_shared_files(&store, &repo, &other);
    let any = FileFilter::default;
    let package = |pattern: &str| Some(pattern.to_owned());
    let february = Some(UNIX_EPOCH + Duration::from_secs(1_769_904_000));
    for (filter, expected) in [
        (any(), &[1, 2, 3, 4, 5, 6][..]),
        (
            FileFilter {
                package: package("a"),
                ..any()
            },
            &[1, 3, 5],
        ),
        (
            FileFilter {
                package: package("dir*"),
                ..any()
            },
            &[],
        ),
        (
            FileFilter {
                package: package("*[ab]"),
                ..any()
            },
            &[1, 2, 3, 5],
        ),
        (
            FileFilter {
                repo: Some(repo.clone()),
                ..any()
            },
            &[1, 2, 5],
        ),
        (
            FileFilter {
                repo: Some(super::repo("unknown")),
                ..any()
            },
            &[],
        ),
        (
            FileFilter {
                published_before: february,
                ..any()
            },
            &[1, 3, 5],
        ),
        (
            FileFilter {
                package: package("a"),
                repo: Some(repo.clone()),
                published_before: february,
                min_size: Some(2),
                ..any()
            },
            &[5],
        ),
        (
            FileFilter {
                unused: true,
                ..any()
            },
            &[4],
        ),
        (
            FileFilter {
                unused: true,
                repo: Some(repo.clone()),
                ..any()
            },
            &[],
        ),
        (
            FileFilter {
                min_size: Some(4),
                ..any()
            },
            &[4, 5, 6],
        ),
    ] {
        assert_eq!(select(&store, filter.clone()), expected, "{filter:?}");
    }

    // Move everything into the past, then use one file.
    let sql = "UPDATE file SET downloaded = 1";
    store.db().lock().execute_batch(sql).unwrap();
    find_file(&store, &repo, &payloads[1]).unwrap();
    drop(store);
    let store = Store::open(dir.path(), true).unwrap();
    let recently = Some(SystemTime::now() - Duration::from_secs(1000));
    let not_accessed = FileFilter {
        accessed_before: recently,
        ..any()
    };
    assert_eq!(select(&store, not_accessed), [1, 3, 4, 5, 6]);
    let downloaded = FileFilter {
        downloaded_before: recently,
        ..any()
    };
    assert_eq!(select(&store, downloaded).len(), 6);
}

#[test]
fn removal() {
    let (_dir, store, repo) = open_with_repo();
    let other = add_empty_repo(&store, "other");
    set_up_shared_files(&store, &repo, &other);
    let catalog = Catalog::new(&[package(A1, b"")]);
    catalog.put(&store, &repo).unwrap();

    let status = store.db().status().unwrap();
    assert_eq!((status.files, status.file_bytes), (6, 21));
    let counts = status
        .repos
        .iter()
        .map(|r| (&r.repo, r.manifests, r.files, r.file_bytes));
    assert_eq!(
        counts.collect::<Vec<_>>(),
        [(&repo, 2, 4, 11), (&other, 2, 2, 9)]
    );

    drop(store.remove_repo(&repo).unwrap());
    assert!(matches!(
        store.remove_repo(&repo),
        Err(Error::UnknownRepo(_))
    ));
    assert_eq!(store.disk().manifests().unwrap().count(), 2);
    assert!(attrs(&store, &repo).is_none());
    check_invariants(&store);

    let unused = FileFilter {
        unused: true,
        ..Default::default()
    };
    assert_eq!(store.remove_files(&unused).unwrap().len(), 4);
    assert_eq!(store.remove_files(&unused).unwrap().len(), 0);
    assert_eq!(select(&store, FileFilter::default()), [3, 6]);
    assert_eq!(store.disk().files().count(), 2);

    add_empty_repo(&store, "os/core");
    catalog.put(&store, &repo).unwrap();
    check_invariants(&store);
}

/// What was fetched from former sources must not be stored any more, even if
/// they change while that is in progress.
#[test]
fn outdated_repos() {
    let (_dir, store, name) = open_with_repo();
    let store = std::sync::Arc::new(store);
    let text = manifest(A1, &[]);
    let package = package(A1, &text);
    let catalog = Catalog::new(std::slice::from_ref(&package));
    let put_catalog = |repo: &Repo| catalog.put_as(&store, repo);
    let put_manifest = |repo: &Repo| store.put_manifest(repo, &package, written(&store, &text));

    // Change sources before the operation acquires the repo claim (e.g. while
    // downloading/syncing). `set_sources` itself acquires `Subject::Repo`, so
    // once `put_manifest`/`put_catalog` holds the claim they serialize cleanly.
    let mut repos = vec![current(&store, &name)];
    for put in [&put_catalog as &dyn Fn(&Repo) -> Result<()>, &put_manifest] {
        at_next_point({
            let (store, name) = (store.clone(), name.clone());
            move || {
                drop(
                    store
                        .set_sources(&name, &sources("http://new", &[]))
                        .unwrap(),
                );
            }
        });
        let result = put(&repos[0]);
        assert!(matches!(result, Err(Error::RepoChanged(_))), "{result:?}");
        assert!(attrs(&store, &name).is_none());
        assert_eq!(manifest_rows(&store), []);
        assert_eq!(store.disk().manifests().unwrap().count(), 0);
        check_invariants(&store);
        repos.insert(0, current(&store, &name));
        assert!(repos[0].version > repos[1].version);
    }
    assert_eq!(*repos[0].sources(), sources("http://new", &[]));

    // Replacing an *existing* manifest with an outdated `Repo` handle must keep
    // the previously stored manifest intact.
    put_package(&store, &name, A1, &[]);
    let old_repo = current(&store, &name);
    drop(
        store
            .set_sources(&name, &sources("http://newer", &[]))
            .unwrap(),
    );
    let updated_text = manifest(A1, &[payload(b"z", b"z")]);
    let updated_pkg = super::package(A1, &updated_text);
    let result = store.put_manifest(&old_repo, &updated_pkg, written(&store, &updated_text));
    assert!(matches!(result, Err(Error::RepoChanged(_))), "{result:?}");
    let found = store.find_manifest(&name, &A1.parse().unwrap()).unwrap();
    assert_eq!(read(found.unwrap()), text);
    assert_eq!(store.disk().manifests().unwrap().count(), 1);
    check_invariants(&store);

    drop(store.remove_repo(&name).unwrap());
    let new = current(&store, &add_empty_repo(&store, name.as_str()));
    assert!(new.version > repos[0].version);
    for repo in repos {
        assert!(matches!(put_catalog(&repo), Err(Error::RepoChanged(_))));
        assert!(matches!(put_manifest(&repo), Err(Error::RepoChanged(_))));
        assert!(matches!(
            store.db().record_refresh(&repo, Ok(())),
            Err(Error::RepoChanged(_))
        ));
    }
    let state = store.db().refresh_state(&name).unwrap();
    assert_eq!(state, RefreshState::default());
    put_catalog(&new).unwrap();
}

/// Replacing a manifest is atomic: a concurrent `remove_files` must not prune
/// files still used by the package, and orphan payloads are cleaned up.
#[test]
fn manifest_replacement_is_atomic_against_prune() {
    let (_dir, store, repo) = open_with_repo();
    let store = std::sync::Arc::new(store);
    let kept = payload(b"kept", b"kept");
    let dropped = payload(b"dropped", b"dropped");
    put_package(&store, &repo, A1, &[kept.clone(), dropped.clone()]);
    put_file(&store, &repo, &kept, b"kept").unwrap();
    put_file(&store, &repo, &dropped, b"dropped").unwrap();

    // Run `prune --unused` right at `"manifest in place"` (before DB swap).
    let replacement_text = manifest(A1, std::slice::from_ref(&kept));
    let replacement_pkg = package(A1, &replacement_text);
    at_next_point({
        let (store, repo, kept) = (store.clone(), repo.clone(), kept.clone());
        move || {
            // Skip "manifest synced", fire at "manifest in place".
            at_next_point(move || {
                let unused = FileFilter {
                    unused: true,
                    ..Default::default()
                };
                assert!(store.remove_files(&unused).unwrap().is_empty());
                assert!(find_file(&store, &repo, &kept).is_some());
            });
        }
    });
    store
        .put_manifest(
            &current(&store, &repo),
            &replacement_pkg,
            written(&store, &replacement_text),
        )
        .unwrap();

    // Only the old manifest file was removed; `kept` is still present, `dropped` is now unused.
    assert_eq!(store.disk().manifests().unwrap().count(), 1);
    assert_eq!(find_file(&store, &repo, &kept).unwrap(), b"kept");
    let unused = FileFilter {
        unused: true,
        ..Default::default()
    };
    let removed = store.remove_files(&unused).unwrap();
    assert_eq!(removed.len(), 1);
    assert_eq!(removed[0].key.name, dropped.name);

    // Orphan payload row for `dropped` was cleaned up on replacement.
    let payload_count: i64 = store
        .db()
        .lock()
        .query_row("SELECT count(*) FROM payload", [], |row| row.get(0))
        .unwrap();
    assert_eq!(payload_count, 1);
    check_invariants(&store);
}

/// A file verified by its compressed hash in one repo is not pruned while
/// another repo references it only by uncompressed content hash.
#[test]
fn uncompressed_payload_protects_compressed_verified_file() {
    let (_dir, store, repo) = open_with_repo();
    let other = add_empty_repo(&store, "other");
    let content = b"shared content across repos";
    let compressed = gzip(content, 6);
    let with_chash = payload(content, &compressed);
    let plain = plain_payload(content);

    put_package(&store, &repo, A1, std::slice::from_ref(&with_chash));
    put_package(&store, &other, A1, std::slice::from_ref(&plain));
    put_file(&store, &repo, &with_chash, &compressed).unwrap();

    // Pruning files used only by `repo` must spare the file because `other`
    // references it by uncompressed hash.
    let only_repo = FileFilter {
        repo: Some(repo.clone()),
        ..Default::default()
    };
    assert!(store.remove_files(&only_repo).unwrap().is_empty());

    // Even after removing `repo`, the file is not unused while `other` needs it.
    drop(store.remove_repo(&repo).unwrap());
    let unused = FileFilter {
        unused: true,
        ..Default::default()
    };
    assert!(store.remove_files(&unused).unwrap().is_empty());
    check_invariants(&store);
}

/// Startup cleans orphan catalog directories even when `repo.catalog IS NULL`.
#[test]
fn startup_cleans_orphan_catalogs_when_null() {
    let (dir, store, repo) = open_with_repo();
    let orphan = path(&store, "repos")
        .join(repo.dir_name())
        .join("catalog/1");
    fs::create_dir_all(&orphan).unwrap();
    fs::write(orphan.join("catalog.attrs"), b"orphan").unwrap();
    drop(store);

    let store = Store::open(dir.path(), true).unwrap();
    assert_eq!(catalogs_on_disk(&store, &repo), 0);
    check_invariants(&store);
}

/// Catalogs with packages from multiple publishers are rejected, and empty
/// catalogs without `catalog.base.C` are accepted.
#[test]
fn several_publishers_and_empty_catalog() {
    let (_dir, store, repo) = open_with_repo();
    let (base, sig) = sign(r#"{"pub1":{"a":[{"version":"1"}]},"pub2":{"b":[{"version":"1"}]}}"#);
    let (attrs_bytes, _) = sign(&format!(
        r#"{{"created":null,"last-modified":null,"package-count":2,"package-version-count":2,"parts":{{"catalog.base.C":{{"signature-sha-1":"{sig}"}}}},"updates":{{}},"version":1}}"#
    ));
    let mut new = store
        .new_catalog(&repo, written(&store, &attrs_bytes), false)
        .unwrap()
        .unwrap();
    new.add(&"catalog.base.C".parse().unwrap(), written(&store, &base))
        .unwrap();
    let err = store.put_catalog(&current(&store, &repo), new).unwrap_err();
    assert!(matches!(
        err,
        Error::Rejected(Rejection::SeveralPublishers(_, _))
    ));

    let (empty_attrs, _) = sign(
        r#"{"created":null,"last-modified":null,"package-count":0,"package-version-count":0,"parts":{},"updates":{},"version":1}"#,
    );
    let new = store
        .new_catalog(&repo, written(&store, &empty_attrs), false)
        .unwrap()
        .unwrap();
    store.put_catalog(&current(&store, &repo), new).unwrap();
    assert_eq!(attrs(&store, &repo).unwrap(), empty_attrs);
    assert!(store.db().publisher(&repo).unwrap().is_none());
}

/// A file that another repository starts to use in the meantime is kept.
#[test]
fn file_reused_during_removal() {
    let (_dir, store, repo) = open_with_repo();
    let store = Rc::new(store);
    let payloads = [payload(b"a", b"a"), payload(b"bb", b"bb")];
    put_package(&store, &repo, A1, &payloads);
    put_file(&store, &repo, &payloads[0], b"a").unwrap();
    put_file(&store, &repo, &payloads[1], b"bb").unwrap();
    at_next_point({
        let (store, payload) = (store.clone(), payloads[0].clone());
        move || drop(add_repo(&store, "other", &[payload]))
    });
    let filter = FileFilter {
        repo: Some(repo.clone()),
        ..FileFilter::default()
    };
    let removed = store.remove_files(&filter).unwrap();
    assert_eq!(
        removed.iter().map(|file| file.size).collect::<Vec<_>>(),
        [2]
    );
    assert_eq!(select(&store, FileFilter::default()), [1]);
    check_invariants(&store);
}

/// Otherwise, the files it lists would be unknown for a moment.
#[test]
fn same_manifest_again() {
    let (_dir, store, repo) = open_with_repo();
    let id = || {
        let row = store.db().manifest(&repo, &A1.parse().unwrap());
        row.unwrap().unwrap().id
    };
    put_package(&store, &repo, A1, &[]);
    let first = id();
    put_package(&store, &repo, A1, &[]);
    assert_eq!(id(), first);
    put_package(&store, &repo, A1, &[payload(b"x", b"x")]);
    assert_ne!(id(), first);
}

#[test]
fn refresh_state() {
    let (_dir, store, repo) = open_with_repo();
    let state = || store.db().refresh_state(&repo).unwrap();
    assert_eq!(state(), RefreshState::default());
    store
        .db()
        .record_refresh(&current(&store, &repo), Err("timeout"))
        .unwrap();
    assert!(state().last_check.is_some() && state().last_success.is_none());
    assert_eq!(state().last_error.as_deref(), Some("timeout"));
    store
        .db()
        .record_refresh(&current(&store, &repo), Ok(()))
        .unwrap();
    assert!(state().last_success.is_some() && state().last_error.is_none());
}
