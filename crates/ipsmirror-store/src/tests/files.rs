// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::io::ErrorKind;
use std::sync::Arc;
use std::thread;

use super::*;

const CONTENT: &[u8] = b"some content, some content, some content";

fn is_mismatch(result: Result<()>) -> bool {
    matches!(result, Err(Error::Rejected(Rejection::Mismatch)))
}

#[test]
fn round_trip() {
    let (dir, store) = open();
    let data = gzip(CONTENT, 6);
    let payload = payload(CONTENT, &data);
    let repo = add_repo(&store, "r", std::slice::from_ref(&payload));
    assert_eq!(find_file(&store, &repo, &payload), None);
    put_file(&store, &repo, &payload, &data).unwrap();
    assert_eq!(find_file(&store, &repo, &payload).unwrap(), data);

    let name = payload.name.as_str();
    let path = path(&store, "files")
        .join(&name[..2])
        .join(&name[2..4])
        .join(name);
    assert_eq!(fs::read(path).unwrap(), data);
    drop(store);
    let store = Store::open(dir.path(), true).unwrap();
    assert_eq!(find_file(&store, &repo, &payload).unwrap(), data);
    check_invariants(&store);
}

#[test]
fn readable_while_written() {
    let (_dir, store) = open();
    let data = gzip(CONTENT, 6);
    let payload = payload(CONTENT, &data);
    let repo = add_repo(&store, "r", std::slice::from_ref(&payload));
    let wanted = store.wanted_file(&repo, &payload.name).unwrap();
    let budget = Budget::new(data.len() as u64);
    let mut writer = store.new_file(&budget).unwrap();
    let mut reader = writer.reader().unwrap();
    let mut seen = Vec::new();

    writer.write_all(&data[..10]).unwrap();
    reader.read_to_end(&mut seen).unwrap();
    assert_eq!(seen.len() as u64, writer.written());
    writer.write_all(&data[10..]).unwrap();
    store.commit_file(&wanted, writer).unwrap();
    reader.read_to_end(&mut seen).unwrap();
    assert_eq!(seen, data);
}

#[test]
fn dropped_writer_leaves_nothing() {
    let (_dir, store) = open();
    let writer = written(&store, b"some");
    assert_eq!(entries(&path(&store, "tmp")), 1);
    drop(writer);
    check_invariants(&store);
}

#[test]
fn writers_share_a_budget() {
    let (_dir, store) = open();
    let budget = Budget::new(10);
    let mut writers = [(); 2].map(|()| store.new_file(&budget).unwrap());
    writers[0].write_all(b"12345").unwrap();
    writers[1].write_all(b"1234").unwrap();
    let error = writers[0].write_all(b"12").unwrap_err();
    assert_eq!(error.kind(), ErrorKind::FileTooLarge);
    assert_eq!(writers[0].written(), 5);
    writers[1].write_all(b"1").unwrap();
}

#[test]
fn rejects_corrupt_data() {
    let (_dir, store) = open();
    let data = gzip(CONTENT, 6);
    let mut corrupt = data.clone();
    corrupt[20] ^= 1;
    for (name, payload) in [
        ("full", payload(CONTENT, &data)),
        ("plain", plain_payload(CONTENT)),
    ] {
        let repo = add_repo(&store, name, std::slice::from_ref(&payload));
        for bad in [&corrupt, &data[..data.len() - 1], b"", &gzip(b"other", 6)] {
            assert!(is_mismatch(put_file(&store, &repo, &payload, bad)));
        }
    }
    check_invariants(&store);
    assert_eq!(store.disk().files().count(), 0);
}

#[test]
fn rejects_wrong_sizes() {
    let (_dir, store) = open();
    let data = gzip(CONTENT, 6);
    let mut wrong = payload(CONTENT, &data);
    wrong.compressed_size = Some(data.len() as u64 + 1);
    let repo = add_repo(&store, "long", std::slice::from_ref(&wrong));
    assert!(is_mismatch(put_file(&store, &repo, &wrong, &data)));

    wrong.compressed_size = Some(data.len() as u64 - 1);
    let repo = add_repo(&store, "short", std::slice::from_ref(&wrong));
    assert!(is_mismatch(put_file(&store, &repo, &wrong, &data)));

    let mut wrong = plain_payload(CONTENT);
    wrong.size = Some(CONTENT.len() as u64 - 1);
    let repo = add_repo(&store, "content", std::slice::from_ref(&wrong));
    assert!(is_mismatch(put_file(&store, &repo, &wrong, &data)));
}

#[test]
fn expected_sizes() {
    let (_dir, store) = open();
    let sized = |size| Payload {
        compressed_size: size,
        ..payload(CONTENT, CONTENT)
    };
    for (name, sizes, exact, max) in [
        ("one", &[Some(5)][..], Some(5), Some(5)),
        ("different", &[Some(5), Some(6)], None, Some(6)),
        ("partly", &[Some(5), None], None, None),
        ("unknown", &[None], None, None),
    ] {
        let payloads: Vec<_> = sizes.iter().map(|size| sized(*size)).collect();
        let repo = add_repo(&store, name, &payloads);
        let wanted = store.wanted_file(&repo, &payloads[0].name).unwrap();
        assert_eq!(
            (wanted.exact_size(), wanted.max_size()),
            (exact, max),
            "{name}"
        );
    }
}

#[test]
fn uncompressed_files() {
    let (_dir, store) = open();
    let mut known = payload(CONTENT, &gzip(CONTENT, 6));
    known.compressed_size = None;
    let plain = plain_payload(CONTENT);
    let strict = add_repo(&store, "strict", std::slice::from_ref(&known));
    let repo = add_repo(&store, "r", std::slice::from_ref(&plain));
    assert!(is_mismatch(put_file(&store, &strict, &known, CONTENT)));
    let mut corrupt = CONTENT.to_vec();
    corrupt[0] ^= 1;
    assert!(is_mismatch(put_file(&store, &repo, &plain, &corrupt)));

    put_file(&store, &repo, &plain, CONTENT).unwrap();
    assert_eq!(find_file(&store, &repo, &plain).unwrap(), CONTENT);
    assert_eq!(find_file(&store, &strict, &known), None);
}

#[test]
fn sha2_checks_are_optional() {
    let data = gzip(CONTENT, 6);
    let wrong = digest(HashAlgorithm::Sha256, b"wrong");
    let mut with_compressed = payload(CONTENT, &data);
    with_compressed.compressed.push(wrong.clone());
    let mut without = plain_payload(CONTENT);
    without.uncompressed.push(wrong.clone());

    for mut payload in [with_compressed, without] {
        let (dir, store) = open();
        let repo = add_repo(&store, "r", std::slice::from_ref(&payload));
        assert!(is_mismatch(put_file(&store, &repo, &payload, &data)));
        drop(store);

        let store = Store::open(dir.path(), false).unwrap();
        put_file(&store, &repo, &payload, &data).unwrap();
        assert_eq!(find_file(&store, &repo, &payload).unwrap(), data);
        // Where there is no SHA-1 hash, the others still count. The name would
        // be one, too.
        payload.name = wrong.value().clone();
        for digests in [&mut payload.compressed, &mut payload.uncompressed] {
            digests.retain(|digest| digest.algorithm() != HashAlgorithm::Sha1);
        }
        let repo = add_repo(&store, "without_sha1", std::slice::from_ref(&payload));
        assert!(is_mismatch(put_file(&store, &repo, &payload, &data)));
    }
}

#[test]
fn long_names() {
    let (_dir, store) = open();
    let data = gzip(CONTENT, 6);
    let sha256 = digest(HashAlgorithm::Sha256, CONTENT);
    let mut payload = Payload {
        name: sha256.value().clone(),
        uncompressed: Vec::new(),
        ..plain_payload(CONTENT)
    };
    let repo = add_repo(&store, "r", std::slice::from_ref(&payload));
    let error = put_file(&store, &repo, &payload, &data).unwrap_err();
    assert!(matches!(error, Error::Unverifiable(name) if name == payload.name));

    payload.uncompressed.push(sha256);
    let repo = add_repo(&store, "usable", std::slice::from_ref(&payload));
    put_file(&store, &repo, &payload, &data).unwrap();
    assert_eq!(find_file(&store, &repo, &payload).unwrap(), data);
    check_invariants(&store);
}

#[test]
fn variants() {
    let (_dir, store) = open();
    let (fast, best) = (gzip(CONTENT, 1), gzip(CONTENT, 9));
    let (a, b) = (payload(CONTENT, &fast), payload(CONTENT, &best));
    let in_a = add_repo(&store, "a", std::slice::from_ref(&a));
    let in_b = add_repo(&store, "b", std::slice::from_ref(&b));
    put_file(&store, &in_a, &a, &fast).unwrap();
    assert_eq!(find_file(&store, &in_b, &b), None);
    put_file(&store, &in_b, &b, &best).unwrap();
    put_file(&store, &in_b, &b, &best).unwrap();
    assert_eq!(find_file(&store, &in_a, &a).unwrap(), fast);
    assert_eq!(find_file(&store, &in_b, &b).unwrap(), best);

    let rows: Vec<_> = list_files(&store)
        .into_iter()
        .map(|file| Some(file.key))
        .collect();
    let on_disk: Vec<_> = store.disk().files().map(|file| file.unwrap().key).collect();
    assert_eq!(rows, on_disk);
    let variants: Vec<_> = rows.into_iter().map(|key| key.unwrap().variant).collect();
    let sha256 = digest(HashAlgorithm::Sha256, &best).value().clone();
    assert_eq!(variants, [None, Some(sha256)]);

    // The content was not verified yet, but here nothing else is known.
    let plain = plain_payload(CONTENT);
    let repo = add_repo(&store, "plain", std::slice::from_ref(&plain));
    assert_eq!(find_file(&store, &repo, &plain), None);
    put_file(&store, &repo, &plain, &best).unwrap();
    assert_eq!(find_file(&store, &repo, &plain).unwrap(), best);
    assert_eq!(list_files(&store).len(), 2);
    check_invariants(&store);
}

#[test]
fn damaged_files_read_as_absent() {
    let (_dir, store) = open();
    let data = gzip(CONTENT, 6);
    let payload = payload(CONTENT, &data);
    let repo = add_repo(&store, "r", std::slice::from_ref(&payload));
    let damages: [fn(&Path); 3] = [
        |path| fs::remove_file(path).unwrap(),
        |path| fs::write(path, "short").unwrap(),
        |path| fs::remove_dir_all(path.parent().unwrap().parent().unwrap()).unwrap(),
    ];
    for damage in damages {
        put_file(&store, &repo, &payload, &data).unwrap();
        let path = store.disk().files().next().unwrap().unwrap().path;
        damage(&path);
        assert_eq!(find_file(&store, &repo, &payload), None);
        assert!(list_files(&store).is_empty());
        assert!(!path.exists());

        // Storing it again also works if nobody has noticed.
        put_file(&store, &repo, &payload, &data).unwrap();
        damage(&path);
        put_file(&store, &repo, &payload, &data).unwrap();
        assert_eq!(find_file(&store, &repo, &payload).unwrap(), data);
        check_invariants(&store);
    }
}

#[test]
fn failed_commits_leave_nothing() {
    let (_dir, store) = open();
    let payload = payload(CONTENT, CONTENT);
    let repo = add_repo(&store, "r", std::slice::from_ref(&payload));
    let in_the_way = path(&store, "files").join(&payload.name.as_str()[..2]);
    fs::write(&in_the_way, "").unwrap();
    let error = put_file(&store, &repo, &payload, CONTENT).unwrap_err();
    assert!(matches!(error, Error::Io { .. }));
    check_invariants(&store);
    fs::remove_file(in_the_way).unwrap();

    let trigger = "CREATE TEMP TRIGGER t BEFORE INSERT ON file BEGIN SELECT RAISE(FAIL, ''); END";
    store.db().lock().execute_batch(trigger).unwrap();
    let error = put_file(&store, &repo, &payload, CONTENT).unwrap_err();
    assert!(matches!(error, Error::Database(_)));
    check_invariants(&store);
    assert_eq!(store.disk().files().count(), 0);
}

#[test]
fn files_that_cannot_be_deleted() {
    let (_dir, store) = open();
    let payloads = [payload(b"a", b"a"), payload(b"b", b"b")];
    let repo = add_repo(&store, "r", &payloads);
    put_file(&store, &repo, &payloads[0], b"a").unwrap();
    put_file(&store, &repo, &payloads[1], b"b").unwrap();
    let paths: Vec<_> = store
        .disk()
        .files()
        .map(|file| file.unwrap().path)
        .collect();
    // A link to itself, which not even root can follow.
    let dir = paths[0].parent().unwrap();
    fs::remove_dir_all(dir).unwrap();
    std::os::unix::fs::symlink(dir, dir).unwrap();

    let error = store.remove_files(&FileFilter::default()).unwrap_err();
    assert!(matches!(
        error,
        Error::NotDeleted {
            left: 1,
            removed: 2
        }
    ));
    assert!(list_files(&store).is_empty());
    assert!(!paths[1].exists());
}

#[test]
fn concurrent_use_of_one_file() {
    let (_dir, store) = open();
    let data = gzip(CONTENT, 6);
    let payload = payload(CONTENT, &data);
    let repo = add_repo(&store, "r", std::slice::from_ref(&payload));
    thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                for _ in 0..50 {
                    put_file(&store, &repo, &payload, &data).unwrap();
                    if let Some(found) = find_file(&store, &repo, &payload) {
                        assert_eq!(found, data);
                    }
                }
            });
        }
        scope.spawn(|| {
            for _ in 0..100 {
                store.remove_files(&FileFilter::default()).unwrap();
            }
        });
    });
    put_file(&store, &repo, &payload, &data).unwrap();
    assert_eq!(list_files(&store).len(), 1);
    assert_eq!(store.disk().files().count(), 1);
    check_invariants(&store);
}

#[test]
fn file_replaced_during_lookup() {
    let (_dir, store) = open();
    let store = Arc::new(store);
    // Both have the same name and size, and get the same path.
    let (a, b) = (payload(CONTENT, b"a"), payload(CONTENT, b"b"));
    let in_a = add_repo(&store, "a", std::slice::from_ref(&a));
    let in_b = add_repo(&store, "b", std::slice::from_ref(&b));
    put_file(&store, &in_a, &a, b"a").unwrap();
    crash::at_next_point({
        let (store, in_b, b) = (store.clone(), in_b.clone(), b.clone());
        move || {
            store.remove_files(&FileFilter::default()).unwrap();
            put_file(&store, &in_b, &b, b"b").unwrap();
        }
    });
    assert_eq!(find_file(&store, &in_a, &a), None);
    assert_eq!(find_file(&store, &in_b, &b).unwrap(), b"b");
    check_invariants(&store);
}

#[test]
fn lookup_file_distinguishes_unknown_and_missing() {
    let (_dir, store) = open();
    let data = gzip(CONTENT, 6);
    let known = payload(CONTENT, &data);
    let unknown = sha1(b"not in any manifest").value().clone();
    let repo = add_repo(&store, "r", std::slice::from_ref(&known));
    assert!(matches!(
        store.lookup_file(&repo, &unknown).unwrap(),
        FileLookup::Unknown
    ));
    assert!(matches!(
        store.lookup_file(&repo, &known.name).unwrap(),
        FileLookup::Missing
    ));
    put_file(&store, &repo, &known, &data).unwrap();
    assert!(matches!(
        store.lookup_file(&repo, &known.name).unwrap(),
        FileLookup::Found(_)
    ));
}
