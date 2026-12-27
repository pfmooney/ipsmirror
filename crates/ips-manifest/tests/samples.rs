// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Tests against manifests from a real repository.

use ips_manifest::Manifest;
use ips_types::HashAlgorithm;

#[test]
fn gzip() {
    let manifest = Manifest::parse(include_str!("data/gzip.p5m").lines()).unwrap();
    assert_eq!(
        manifest.fmri().unwrap().unwrap().to_string(),
        "pkg://omnios/compress/gzip@1.15,5.11-151060.0:20261022T123735Z"
    );
    assert_eq!(manifest.attribute("pkg.summary"), Some("GNU zip"));
    assert_eq!(
        manifest.attribute("pkg.description"),
        Some("The GNU Zip (gzip) compression utility")
    );
    assert_eq!(manifest.attribute("publisher"), Some("sa@omnios.org"));

    let payloads: Vec<_> = manifest.payloads().collect::<Result<_, _>>().unwrap();
    let with_hash = manifest.actions().iter().filter(|a| a.hash().is_some());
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
    let manifest = Manifest::parse(include_str!("data/e1000g.p5m").lines()).unwrap();
    let driver = manifest
        .actions()
        .iter()
        .find(|a| a.kind() == "driver")
        .unwrap();
    assert_eq!(driver.value("name"), Some("e1000g"));
    assert!(driver.values("alias").count() > 50);
    assert!(manifest.payloads().all(|p| p.is_ok()));
}

#[test]
fn small_package() {
    let manifest = Manifest::parse(include_str!("data/release-name.p5m").lines()).unwrap();
    let fmri = manifest.fmri().unwrap().unwrap();
    assert_eq!(fmri.stem(), "release/name");
    assert!(manifest.payloads().all(|p| p.is_ok()));
}
