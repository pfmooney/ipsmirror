// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::fmt;

use ips_catalog::CatalogFile;
use ips_types::{ContentHash, Fmri};

/// Something to get from upstream. Displayed as the path below the base URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    CatalogAttrs,
    Catalog(CatalogFile),
    Manifest(Fmri),
    /// The only kind that mirrors offer too.
    File(ContentHash),
    /// Path and query string below `search/`, percent-encoded, as sent by the
    /// client.
    Search(String),
}

impl fmt::Display for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CatalogAttrs => f.write_str("catalog/1/catalog.attrs"),
            Self::Catalog(name) => write!(f, "catalog/1/{name}"),
            Self::Manifest(fmri) => write!(f, "manifest/0/{}", fmri.to_url_segment()),
            Self::File(hash) => write!(f, "file/1/{hash}"),
            Self::Search(query) => write!(f, "search/{query}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    /// A client is waiting for the response.
    Client,
    /// Goes behind the requests to the same source that clients wait for.
    Background,
}

/// How large the response body may be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Size {
    /// The actual size, as given by a manifest. Anything else is an error. Also
    /// used to find the source that is fastest for this size.
    Exactly(u64),
    /// Not known, but anything larger is an error.
    AtMost(u64),
}

impl Size {
    pub(crate) fn limit(self) -> u64 {
        let (Self::Exactly(size) | Self::AtMost(size)) = self;
        size
    }

    pub(crate) fn allows(self, size: u64) -> bool {
        match self {
            Self::Exactly(expected) => size == expected,
            Self::AtMost(limit) => size <= limit,
        }
    }
}

impl fmt::Display for Size {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exactly(size) => write!(f, "{size} bytes"),
            Self::AtMost(size) => write!(f, "at most {size} bytes"),
        }
    }
}
