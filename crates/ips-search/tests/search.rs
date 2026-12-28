// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Behaviour that clients rely on, mostly taken from the tests of pkg5.

use std::iter::repeat_n;

use ips_search::{Query, QueryError};
use ips_types::Fmri;

const EXAMPLE: (&str, &str) = (
    "pkg://test/pa/example_pkg@1.0,5.11-0:20261022T123735Z",
    include_str!("data/example.p5m"),
);
const ODD: (&str, &str) = ("odd@2.0:20261023T123735Z", include_str!("data/odd.p5m"));

fn search(query: &str) -> Result<Vec<String>, QueryError> {
    let query: Query = query.parse()?;
    let results = [EXAMPLE, ODD].map(|(name, manifest)| {
        let fmri: Fmri = name.parse().unwrap();
        let matches = query.search(&fmri, manifest.lines());
        matches
            .flat_map(|found| repeat_n(found.to_string(), found.count))
            .collect::<Vec<_>>()
    });
    Ok(results.concat())
}

/// Checks the value and action type of each result.
fn check(prefix: &str, cases: &[(&str, &[&str])]) {
    for (text, expected) in cases {
        let results = search(&format!("{prefix}{text}")).unwrap();
        let results: Vec<_> = results
            .iter()
            .map(|line| {
                let mut words = line.split(' ').skip(3);
                format!("{} {}", words.next().unwrap(), words.next().unwrap())
            })
            .collect();
        assert_eq!(results, *expected, "{text}");
    }
}

#[test]
fn complete_results() {
    assert_eq!(
        search("False_2_None_None_:set::fun").unwrap(),
        [
            "0 2 pkg:/pa/example_pkg@1.0,5.11-0:20261022T123735Z whee%20fun \
             set name=description value=\"FOOO bAr O OO OOO\" value=\"whee fun\"\n"
        ]
    );
    let packages = [
        "0 1 pkg:/pa/example_pkg@1.0,5.11-0:20261022T123735Z\n",
        "0 1 pkg:/odd@2.0,5.11:20261023T123735Z\n",
    ];
    assert_eq!(search("False_1_None_None_*e*").unwrap(), packages);
    assert_eq!(search("False_2_None_None_<*e*>").unwrap(), packages);
}

#[test]
fn words() {
    check(
        "False_2_None_None_",
        &[
            ("example_path", &["basename file"]),
            (
                "example_pkg",
                &["test/pa/example_pkg set", "require-any depend"],
            ),
            ("pa/example_pkg", &["test/pa/example_pkg set"]),
            ("test/pa/example_pkg", &["test/pa/example_pkg set"]),
            ("example", &["mediator link"]),
            ("7.0", &["mediator-version link"]),
            ("/bin", &["path dir"]),
            ("bin", &["basename dir"]),
            ("/usr/bin/gmake", &["path file"]),
            ("usr/bin/gmake", &[]),
            ("*/bin/gmake", &["path file"]),
            ("badfoo", &["basename dir"]),
            ("4851433", &["4851433 set"]),
            ("6556919", &["6556919%206627937 set", "6556919 set"]),
            ("6556?19", &["6556919%206627937 set", "6556919 set"]),
            // One result for each word that matches.
            (
                "sort",
                &["sort%20null%20-n%20-m%20-t%20sort%200x86%20separator set"; 2],
            ),
            ("OpEnSsL", &["basename dir"]),
            ("OpEnS*", &["basename dir"]),
            (
                "*caf\u{c9}*",
                &["Caf%C3%A9%20%C4%B0stanbul%20%CE%91%CE%A3.%CE%B1 set"],
            ),
            ("*sha512t_256*", &["pkg.content-hash file"; 2]),
            (
                "a686473102ba73bd7920fc0ab1d97e00a24ed704",
                &["a686473102ba73bd7920fc0ab1d97e00a24ed704 file", "hash file"],
            ),
            (
                "svc\\:/milestone/multi-user-server\\:default",
                &["svc%3A/milestone/multi-user-server%3Adefault set"],
            ),
            ("\\:", &[]),
            ("SUNWcsl", &["require depend"]),
            ("SUNWcsl@0.5.11-0.89", &["require depend"]),
            ("Sound", &["Applications/Sound%20and%20Video set"]),
            ("Developer/C", &["Developer/C set"]),
            ("foobar", &["foobar%20bazquux set"]),
            ("bazquux", &["foobar%20bazquux set"]),
            ("\\", &["it%27s%20a%20%22test%22%20%5C%20here set"]),
            ("[*]", &["%5D%20%5B%20%2A%20%3F set"]),
            ("[]]", &["%5D%20%5B%20%2A%20%3F set"]),
            ("FO[]O]O", &["FOOO%20bAr%20O%20OO%20OOO set"]),
            ("a_non_existent_token", &[]),
        ],
    );
}

#[test]
fn sigma() {
    let fmri = "pkg:/a@1".parse().unwrap();
    for text in ["ΟΣ", "ος", "οσ", "*Σ", "*ς", "'ΟΣ x'", "'ος x'", "'οσ x'"] {
        let query: Query = format!("False_2_None_None_{text}").parse().unwrap();
        for word in ["ΟΣ", "ος", "οσ"] {
            let line = format!("set name=a value=\"{word} x\"");
            assert_eq!(
                query.search(&fmri, line.lines()).count(),
                1,
                "{text} {word}"
            );
        }
    }
}

#[test]
fn case_sensitive() {
    check(
        "True_2_None_None_",
        &[
            ("fooo", &[]),
            ("fo*", &["foobar%20bazquux set", "name user"]),
            ("FOOO", &["FOOO%20bAr%20O%20OO%20OOO set"]),
            ("bar", &["name group"]),
            ("'FOOO bAr'", &["FOOO%20bAr%20O%20OO%20OOO set"]),
            ("'FOOO bar'", &[]),
            // Except for package names.
            ("EXAM:dir:path:", &[]),
            ("PA/exam:dir:path:/bin", &["path dir"]),
        ],
    );
}

#[test]
fn fields() {
    check(
        "False_2_None_None_",
        &[
            ("::com.sun.service.random_test:", &["42 set", "79 set"]),
            (
                "depend::",
                &[
                    "require depend",
                    "require depend",
                    "require-any depend",
                    "require-any depend",
                    "require-any depend",
                ],
            ),
            ("depend:require:", &["require depend"; 2]),
            ("dir::/bin/example_dir", &["path dir"]),
            ("pa/exam:::e*path", &["basename file"]),
            ("*exam*:::e*path", &["basename file"]),
            ("odd:::e*path", &[]),
            ("pa/example_pkg@1.0:file:path:*", &["path file"]),
            ("ignored:odd:file:path:*gmake", &["path file"]),
            (":link:mediator:example", &["mediator link"]),
            (
                "set:org.opensolaris.smf.fmri:svc\\:*",
                &["svc%3A/milestone/multi-user-server%3Adefault set"],
            ),
            ("dir:: /bin", &["path dir"]),
        ],
    );
}

#[test]
fn phrases() {
    check(
        "False_2_None_None_",
        &[
            (
                "\"sort 0x86\"",
                &["sort%20null%20-n%20-m%20-t%20sort%200x86%20separator set"; 2],
            ),
            (
                "set::'image packaging'",
                &["Image%20Packaging%20System set"],
            ),
            ("exam:set::'image packaging'", &[]),
            ("'OpEnSsL'", &["basename dir"]),
            (
                "'Applications/Sound and Video'",
                &["Applications/Sound%20and%20Video set"],
            ),
            // Phrases are compared to the text of the action.
            ("'/bin'", &[]),
            ("'6556919 value=6627937'", &["6556919 set"]),
        ],
    );
}

#[test]
fn combinations() {
    let bug = "4851433 set";
    check(
        "False_2_None_None_",
        &[
            ("(example_path)", &["basename file"]),
            ("e* AND *path", &["basename file"]),
            ("4851433 AND 4725245", &[bug]),
            ("4851433 4725245", &[bug]),
            ("4725245 AND 4851433", &["4725245 set"]),
            ("42 AND 4641790", &[]),
            ("4851433 AND 4725245 OR example_path", &[bug]),
            ("4851433 AND (4725245 OR example_path)", &[bug]),
            (
                "(4851433 AND 4725245) OR example_path",
                &["basename file", bug],
            ),
            ("4851433 4725245 OR example_path", &["basename file", bug]),
            ("4851433 OR 4725245", &["4725245 set", bug]),
            ("42 OR 4*2 OR 42", &["42 set"]),
            ("set::42 79", &["42 set"]),
            ("set::42 set::79", &["42 set"]),
            // Fields on the right side restrict what the left side found.
            ("42 AND ::other:79", &[]),
        ],
    );
    // Packages can combine different actions, but not within `<...>`.
    for (query, count) in [
        ("False_2_None_None_<42> AND <example_path>", 1),
        ("False_2_None_None_<42> AND <gmake>", 0),
        ("False_2_None_None_<42> OR PKGS<gmake>", 2),
        ("False_2_None_None_<42 AND example_path>", 0),
        ("False_1_None_None_42 AND example_path", 1),
        ("False_1_None_None_<42 AND example_path>", 0),
        ("False_1_None_None_42 OR gmake", 2),
    ] {
        assert_eq!(search(query).unwrap().len(), count, "{query}");
    }
}

#[test]
fn limits() {
    let query: Query = "False_2_10_20_x".parse().unwrap();
    assert_eq!((query.limit(), query.start()), (Some(10), 20));
    let query: Query = "False_2_None_None_x".parse().unwrap();
    assert_eq!((query.limit(), query.start()), (None, 0));
}

#[test]
fn invalid_queries() {
    for query in ["", "zlib", "False_2_None_None"] {
        assert_eq!(search(query), Err(QueryError::MissingField), "{query}");
    }
    for query in [
        "false_2_None_None_x",
        "False_0_None_None_x",
        "False_2_x_None_x",
        "False_2_None_-1_x",
        "False_2_99999999999999999999_None_x",
    ] {
        let error = search(query).unwrap_err();
        assert!(matches!(error, QueryError::InvalidField { .. }), "{query}");
    }
    for text in ["<e*> AND e*", "e* AND <e*>", "<e*> OR e*", "e* <e*>"] {
        for return_type in [1, 2] {
            let query = format!("False_{return_type}_None_None_{text}");
            assert_eq!(search(&query), Err(QueryError::MixedResults), "{query}");
        }
    }
}

#[test]
fn huge_actions_are_skipped() {
    let query: Query = "False_2_None_None_x".parse().unwrap();
    let fmri = "a@1".parse().unwrap();
    for (padding, found) in [(1_000_000, 1), (1 << 20, 0)] {
        let manifest = format!("dir path=x comment={}\n", "y".repeat(padding));
        assert_eq!(query.search(&fmri, manifest.lines()).count(), found);
    }
}
