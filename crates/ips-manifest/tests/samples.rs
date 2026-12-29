// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Tests against manifests from a real repository.

use ips_manifest::{Action, Manifest};
use ips_types::HashAlgorithm;

/// Those of a manifest without comments and continued lines.
fn actions(text: &str) -> impl Iterator<Item = Action<'_>> {
    text.lines().map(|line| Action::parse(line).unwrap())
}

#[test]
fn gzip() {
    let text = include_str!("data/gzip.p5m");
    let manifest = Manifest::parse(text.lines()).unwrap();
    assert_eq!(
        manifest.fmri.unwrap().unwrap().to_string(),
        "pkg://omnios/compress/gzip@1.15,5.11-151060.0:20261022T123735Z"
    );
    let has_attribute = |name, value| {
        actions(text).any(|action| {
            let attribute = action.as_attribute();
            attribute.is_some_and(|(n, values)| n == name && values.eq([value]))
        })
    };
    assert!(has_attribute("pkg.summary", "GNU zip"));
    assert!(has_attribute(
        "pkg.description",
        "The GNU Zip (gzip) compression utility"
    ));

    let payloads: Vec<_> = manifest.payloads.into_iter().map(Result::unwrap).collect();
    let with_hash = actions(text).filter(|action| action.hash().is_some());
    assert_eq!(payloads.len(), with_hash.count());
    for payload in &payloads {
        assert!(payload.size.is_some() && payload.compressed_size.is_some());
        let algorithms: Vec<_> = payload.compressed.iter().map(|d| d.algorithm()).collect();
        assert_eq!(algorithms, [HashAlgorithm::Sha1, HashAlgorithm::Sha512t256]);
    }

    let names: Vec<_> = payloads.iter().map(|p| p.name.as_str()).collect();
    let license = "31a3d460bb3c7d98845187c716a30db81c44b615";
    let certificate = "91e5818ecced91a9fe8bae1b6811b72f309155ba";
    assert!(names.contains(&license));
    assert!(names.contains(&certificate));
}

#[test]
fn driver() {
    let text = include_str!("data/e1000g.p5m");
    let manifest = Manifest::parse(text.lines()).unwrap();
    let driver = actions(text).find(|a| a.kind() == "driver").unwrap();
    assert_eq!(driver.value("name"), Some("e1000g"));
    assert!(driver.values("alias").count() > 50);
    assert!(manifest.payloads.iter().all(|p| p.is_ok()));
}

#[test]
fn small_package() {
    let manifest = Manifest::parse(include_str!("data/release-name.p5m").lines()).unwrap();
    let fmri = manifest.fmri.unwrap().unwrap();
    assert_eq!(fmri.stem(), "release/name");
    assert!(manifest.payloads.iter().all(|p| p.is_ok()));
}
