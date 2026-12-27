// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Requests and responses of the admin interface
//!
//! All operations are POST requests with JSON bodies. Where the request or
//! response is `()`, the body is `null`. Errors have a status other than 200,
//! and a message as plain text.
//!
//! | Path           | Request          | Response      |
//! |----------------|------------------|---------------|
//! | `/repo/add`    | [`Repo`]         | `()`          |
//! | `/repo/set`    | [`Repo`]         | `()`          |
//! | `/repo/remove` | name as `String` | `()`          |
//! | `/repo/list`   | `()`             | `Vec<Repo>`   |
//! | `/refresh`     | name as `String` | `()`          |
//! | `/status`      | `()`             | [`Status`]    |
//! | `/prune`       | [`PruneRequest`] | [`Usage`]     |
//!
//! Requests are also the arguments of the commands, with the comments on their
//! fields as help texts.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::Args;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Serializes `Option<SystemTime>` as signed Unix epoch seconds (`Option<i64>`),
/// matching SQLite storage and supporting pre-1970 timestamps cleanly.
mod epoch_seconds {
    use super::*;

    pub fn serialize<S: Serializer>(
        time: &Option<SystemTime>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let secs = time.map(|t| match t.duration_since(UNIX_EPOCH) {
            Ok(after) => i64::try_from(after.as_secs()).unwrap_or(i64::MAX),
            Err(before) => {
                let d = before.duration();
                let secs = d.as_secs().saturating_add(u64::from(d.subsec_nanos() > 0));
                i64::try_from(secs).map_or(i64::MIN, |s| -s)
            }
        });
        secs.serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<SystemTime>, D::Error> {
        let secs: Option<i64> = Option::deserialize(deserializer)?;
        Ok(secs.map(|s| {
            let dist = Duration::from_secs(s.unsigned_abs());
            if s < 0 {
                UNIX_EPOCH - dist
            } else {
                UNIX_EPOCH + dist
            }
        }))
    }
}

/// A repository, and the URLs it is fetched from.
#[derive(Debug, Args, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Repo {
    /// Path in the URLs for clients, such as omnios/151060/core
    pub name: String,
    /// Main source, for metadata and package files
    ///
    /// A repository has a single publisher. If the source has several, the URL has
    /// to include one of them: http://host/repo/publisher
    pub url: String,
    /// Additional source for package files. Can be repeated
    #[arg(long = "mirror", value_name = "URL")]
    pub mirrors: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Status {
    pub repos: Vec<RepoStatus>,
    /// All package files, each counted once.
    pub files: Usage,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RepoStatus {
    pub name: String,
    #[serde(default, with = "epoch_seconds")]
    pub last_check: Option<SystemTime>,
    #[serde(default, with = "epoch_seconds")]
    pub last_success: Option<SystemTime>,
    /// Unset by a success.
    pub last_error: Option<String>,
    /// Number of packages in the current catalog.
    pub catalog_packages: u64,
    pub manifests: Usage,
    /// Package files used by this repository, and maybe by others.
    pub files: Usage,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Usage {
    pub count: u64,
    pub bytes: u64,
}

/// Removes package files. The response tells how many were selected.
#[derive(Debug, Args, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PruneRequest {
    #[command(flatten)]
    pub criteria: PruneCriteria,
    /// Only show how much would be removed
    #[arg(long)]
    pub dry_run: bool,
}

/// Selects files that meet all given criteria. There must be at least one.
///
/// Those on packages must hold for all packages that use a file.
#[derive(Debug, Default, PartialEq, Args, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PruneCriteria {
    /// Package name, or a pattern with *, ? and [...]
    #[arg(long, value_name = "PATTERN")]
    pub package: Option<String>,
    /// Used only by packages of this repository
    #[arg(long, value_name = "NAME")]
    pub repo: Option<String>,
    /// Published longer ago than this
    #[arg(long, value_name = "AGE", value_parser = parse_age)]
    #[serde(default, with = "epoch_seconds")]
    pub published_before: Option<SystemTime>,
    /// Downloaded longer ago than this
    #[arg(long, value_name = "AGE", value_parser = parse_age)]
    #[serde(default, with = "epoch_seconds")]
    pub downloaded_before: Option<SystemTime>,
    /// Last sent to a client, or else downloaded, longer ago than this
    #[arg(long, value_name = "AGE", value_parser = parse_age)]
    #[serde(default, with = "epoch_seconds")]
    pub accessed_before: Option<SystemTime>,
    /// Size in bytes, or with K, M or G appended
    #[arg(long, value_name = "SIZE", value_parser = parse_size)]
    pub min_size: Option<u64>,
    /// Not used by any package
    #[arg(long)]
    pub unused: bool,
}

/// Returns the point in time that long ago.
fn parse_age(text: &str) -> Result<SystemTime, &'static str> {
    // Minutes are left out, as `m` could be taken for months.
    let seconds = parse_quantity(text, &[("h", 3600), ("d", 24 * 3600)]);
    seconds
        .and_then(|seconds| SystemTime::now().checked_sub(Duration::from_secs(seconds)))
        .ok_or("expected a number of hours or days, such as 12h or 90d")
}

fn parse_size(text: &str) -> Result<u64, &'static str> {
    parse_quantity(
        text,
        &[
            ("K", 1 << 10),
            ("k", 1 << 10),
            ("M", 1 << 20),
            ("m", 1 << 20),
            ("G", 1 << 30),
            ("g", 1 << 30),
            ("", 1),
        ],
    )
    .ok_or("expected a number of bytes, or one with K, M or G appended")
}

fn parse_quantity(text: &str, units: &[(&str, u64)]) -> Option<u64> {
    let (number, factor) = units
        .iter()
        .find_map(|(unit, factor)| Some((text.strip_suffix(unit)?, factor)))?;
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    number.parse::<u64>().ok()?.checked_mul(*factor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pre_1970_timestamps_round_trip() {
        let req = PruneRequest {
            criteria: PruneCriteria {
                published_before: Some(parse_age("30000d").unwrap()),
                ..Default::default()
            },
            dry_run: true,
        };
        let json = serde_json::to_vec(&req).unwrap();
        let decoded: PruneRequest = serde_json::from_slice(&json).unwrap();
        assert!(decoded.criteria.published_before.unwrap() < UNIX_EPOCH);
    }

    #[test]
    fn quantity_parsing_edge_cases() {
        assert_eq!(parse_size("0"), Ok(0));
        assert_eq!(parse_size("1k"), Ok(1024));
        assert_eq!(parse_size("2m"), Ok(2 << 20));
        assert_eq!(parse_size("1G"), Ok(1 << 30));
        assert!(parse_size("+10K").is_err());
        assert!(parse_age("+5d").is_err());
    }
}
