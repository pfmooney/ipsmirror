// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use ips_types::{ContentHash, Fmri, is_valid_publisher};
use ipsmirror_store::RepoName;

/// The response to `versions/0`, which lists what [`Endpoint::parse`] accepts.
pub const VERSIONS: &str = concat!(
    "pkg-server ipsmirror/",
    env!("CARGO_PKG_VERSION"),
    "\n",
    "catalog 1\n",
    "file 0 1\n",
    "manifest 0 1\n",
    "publisher 0 1\n",
    "search 1\n",
    "status 0\n",
    "versions 0\n",
);

/// What a URL path refers to.
#[derive(Debug, PartialEq, Eq)]
pub struct Target {
    pub repo: RepoName,
    pub publisher: Option<String>,
    pub endpoint: Endpoint,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Endpoint {
    Versions,
    Publisher,
    Status,
    /// The name of a catalog file, which can be any string.
    Catalog(String),
    /// Has a version, and the publisher from the path.
    Manifest(Fmri),
    File(ContentHash),
    /// The path below `search/`, percent-encoded.
    Search(String),
}

impl Target {
    /// Parses a path that was not percent-decoded:
    /// `/repo/{repo name}/[{publisher}/]{endpoint}/{version}[/{argument}]`.
    ///
    /// If this is possible with several repository names, the longest is used.
    pub fn parse<'a>(path: &str, repos: impl IntoIterator<Item = &'a RepoName>) -> Option<Self> {
        let path = path.strip_prefix("/repo/")?;
        repos
            .into_iter()
            .filter_map(|repo| {
                let rest = path.strip_prefix(repo.as_str())?.strip_prefix('/')?;
                let (publisher, endpoint) = parse_rest(rest)?;
                Some((repo, publisher, endpoint))
            })
            .max_by_key(|(repo, ..)| repo.as_str().len())
            .map(|(repo, publisher, endpoint)| {
                let publisher = publisher.map(str::to_owned).or_else(|| match &endpoint {
                    Endpoint::Manifest(fmri) => fmri.publisher().map(str::to_owned),
                    _ => None,
                });
                Self {
                    repo: repo.clone(),
                    publisher,
                    endpoint,
                }
            })
    }
}

fn parse_rest(rest: &str) -> Option<(Option<&str>, Endpoint)> {
    if let Some(endpoint) = Endpoint::parse(rest, None) {
        return Some((None, endpoint));
    }
    let (publisher, rest) = rest.split_once('/')?;
    if !is_valid_publisher(publisher) {
        return None;
    }
    Some((Some(publisher), Endpoint::parse(rest, Some(publisher))?))
}

impl Endpoint {
    fn parse(path: &str, publisher: Option<&str>) -> Option<Self> {
        let mut parts = path.splitn(3, '/');
        let (name, version) = (parts.next()?, parts.next()?);
        let argument = parts.next().unwrap_or_default();
        Some(match (name, version, argument) {
            ("versions", "0", "") => Self::Versions,
            ("publisher", "0" | "1", "") => Self::Publisher,
            ("status", "0", "") => Self::Status,
            ("catalog", "1", name) => Self::Catalog(name.to_owned()),
            ("manifest", "0" | "1", fmri) => {
                let fmri = Fmri::from_url_segment(fmri).ok()?;
                let version = fmri.version()?.clone();
                let effective_publisher = match (publisher, fmri.publisher()) {
                    (Some(path_pub), Some(fmri_pub)) if path_pub != fmri_pub => return None,
                    (Some(p), _) | (None, Some(p)) => Some(p),
                    (None, None) => None,
                };
                Self::Manifest(Fmri::new(effective_publisher, fmri.stem(), Some(version)).ok()?)
            }
            ("file", "0" | "1", hash) => Self::File(hash.parse().ok()?),
            ("search", "1", query) => Self::Search(format!("1/{query}")),
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "47c99df2ece1b3540639738b089e775f3c4e1d65";

    /// Returns the repository, the publisher and the endpoint.
    fn parse(path: &str) -> Option<(String, Option<String>, Endpoint)> {
        let repos = ["a", "a/b", "a/b/c", "a/file", "ab"].map(|name| name.parse().unwrap());
        let target = Target::parse(path, &repos)?;
        Some((target.repo.to_string(), target.publisher, target.endpoint))
    }

    #[test]
    fn repo_names() {
        for (path, repo, publisher) in [
            ("a/status/0", "a", None),
            ("a/pub/status/0", "a", Some("pub")),
            ("a/b/status/0", "a/b", None),
            ("a/b/c/status/0", "a/b/c", None),
            ("a/b/pub/status/0", "a/b", Some("pub")),
            ("a/b/c/pub/status/0/", "a/b/c", Some("pub")),
            ("ab/status/0", "ab", None),
            // Endpoints of `a`, although `a/file` is a repository.
            (&format!("a/file/1/{HASH}"), "a", None),
            (&format!("a/file/file/1/{HASH}"), "a/file", None),
        ] {
            let (actual_repo, actual_publisher, _) = parse(&format!("/repo/{path}")).unwrap();
            let actual = (&*actual_repo, actual_publisher.as_deref());
            assert_eq!(actual, (repo, publisher), "{path}");
        }
    }

    #[test]
    fn encoded_names() {
        let expected: Fmri = "pkg://pub/library/c++@1,5.11-1:20260101T000000Z"
            .parse()
            .unwrap();
        let segment = "library%2Fc%2B%2B@1%2C5.11-1%3A20260101T000000Z";
        assert_eq!(segment, expected.to_url_segment());
        // Reverse proxies may decode some of it.
        for segment in [segment, "library/c++@1,5.11-1:20260101T000000Z"] {
            let (_, _, endpoint) = parse(&format!("/repo/a/pub/manifest/0/{segment}")).unwrap();
            assert_eq!(endpoint, Endpoint::Manifest(expected.clone()));
        }
    }

    #[test]
    fn advertised_versions() {
        let argument = |name| match name {
            "file" => HASH,
            "manifest" => "x@1",
            _ => "",
        };
        for name in [
            "abandon",
            "add",
            "admin",
            "append",
            "catalog",
            "close",
            "feed",
            "file",
            "index",
            "info",
            "manifest",
            "open",
            "p5i",
            "publisher",
            "search",
            "status",
            "syspub",
            "versions",
        ] {
            let line = VERSIONS.lines().find_map(|line| {
                let (listed, versions) = line.split_once(' ')?;
                (listed == name).then_some(versions)
            });
            let advertised: Vec<_> = line.unwrap_or_default().split_whitespace().collect();
            for version in ["0", "1", "2", "3", "00", "x", ""] {
                let path = format!("/repo/a/{name}/{version}/{}", argument(name));
                assert_eq!(
                    parse(&path).is_some(),
                    advertised.contains(&version),
                    "{path}"
                );
            }
        }
    }

    #[test]
    fn rejects_others() {
        for path in [
            "",
            "/",
            "/repo",
            "/repo/",
            "/repo/a",
            "/repo/a/",
            "/repo/a/status",
            "/repo/a/status/0/x",
            "/repo/A/status/0",
            "/repo/abc/status/0",
            "/repo//a/status/0",
            "/repo/a/pub/x/status/0",
            "/repo/a/%66ile/1/47c99df2ece1b3540639738b089e775f3c4e1d65",
            "/repo/a/file/1/../../state.db",
            "/repo/a/file/1/47C99DF2ECE1B3540639738B089E775F3C4E1D65",
            "/repo/a/manifest/0/x",
            "/repo/a/manifest/0/..%2F..%2Fx@1",
            "/repo/a/manifest/0/x%00@1",
            "/repo/a/manifest/0/x%ff@1",
            "/repo/a/../manifest/0/x@1",
            "/repo/a//versions/0",
            "/repo/a//status/0",
            "/repo/a//catalog/1/catalog.attrs",
            "/repo/a/bad!pub/versions/0",
            "/repo/a/.hidden/versions/0",
            "/repo/a/pub/manifest/0/pkg%3A%2F%2Fother%2Fx@1",
        ] {
            assert_eq!(parse(path), None, "{path}");
        }
    }

    #[test]
    fn embedded_manifest_publisher_is_preserved() {
        let (_, publisher, endpoint) = parse("/repo/a/manifest/0/pkg%3A%2F%2Fother%2Fx@1").unwrap();
        assert_eq!(publisher.as_deref(), Some("other"));
        assert_eq!(
            endpoint,
            Endpoint::Manifest("pkg://other/x@1".parse().unwrap())
        );

        let (_, publisher, endpoint) =
            parse("/repo/a/pub/manifest/0/pkg%3A%2F%2Fpub%2Fx@1").unwrap();
        assert_eq!(publisher.as_deref(), Some("pub"));
        assert_eq!(
            endpoint,
            Endpoint::Manifest("pkg://pub/x@1".parse().unwrap())
        );
    }
}
