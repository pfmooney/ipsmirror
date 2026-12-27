// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Tests against catalog files from a real repository.

use ips_catalog::{CatalogAttrs, CatalogPart, SignatureError, verify};

const ATTRS: &[u8] = include_bytes!("data/catalog.attrs");
const BASE: &[u8] = include_bytes!("data/catalog.base.C");
const UPDATE: &[u8] = include_bytes!("data/update.20261210T17Z.C");

#[test]
fn attrs() {
    verify(ATTRS, None).unwrap();
    let attrs = CatalogAttrs::parse(ATTRS).unwrap();
    assert_eq!(
        attrs.last_modified.unwrap().to_string(),
        "20261220T224429.984946Z"
    );
    assert_eq!(attrs.package_version_count, Some(837));
    let names: Vec<_> = attrs.files.keys().map(|name| name.as_str()).collect();
    assert_eq!(
        names,
        [
            "catalog.base.C",
            "catalog.dependency.C",
            "catalog.summary.C",
            "update.20261102T13Z.C",
            "update.20261108T16Z.C",
            "update.20261123T12Z.C",
            "update.20261201T16Z.C",
            "update.20261210T17Z.C",
            "update.20261220T22Z.C",
        ]
    );
}

#[test]
fn signatures() {
    let attrs = CatalogAttrs::parse(ATTRS).unwrap();
    for (name, content) in [("catalog.base.C", BASE), ("update.20261210T17Z.C", UPDATE)] {
        let listed = attrs.files[name].signature.as_ref();
        assert_eq!(verify(content, listed).as_ref().ok(), listed);

        let mut corrupt = content.to_vec();
        corrupt[content.len() / 2] ^= 1;
        assert!(matches!(
            verify(&corrupt, listed),
            Err(SignatureError::Mismatch { .. })
        ));
    }
}

#[test]
fn base_part() {
    let part = CatalogPart::parse(BASE).unwrap();
    let packages: Vec<_> = part.packages().collect::<Result<_, _>>().unwrap();
    assert_eq!(packages.len(), 837);
    for package in &packages {
        assert!(package.manifest_digest.is_some());
        assert_eq!(package.fmri.publisher(), Some("omnios"));
    }
    // The versions of each package are listed in ascending order.
    for pair in packages.windows(2) {
        let [a, b] = [&pair[0].fmri, &pair[1].fmri];
        assert!(a.stem() != b.stem() || a.version() < b.version());
    }
}
