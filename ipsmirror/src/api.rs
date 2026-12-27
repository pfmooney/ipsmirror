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

use std::time::{Duration, SystemTime};

use clap::Args;
use serde::{Deserialize, Serialize};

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
    pub last_check: Option<SystemTime>,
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
    pub published_before: Option<SystemTime>,
    /// Downloaded longer ago than this
    #[arg(long, value_name = "AGE", value_parser = parse_age)]
    pub downloaded_before: Option<SystemTime>,
    /// Last sent to a client, or else downloaded, longer ago than this
    #[arg(long, value_name = "AGE", value_parser = parse_age)]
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
        &[("K", 1 << 10), ("M", 1 << 20), ("G", 1 << 30), ("", 1)],
    )
    .ok_or("expected a number of bytes, or one with K, M or G appended")
}

fn parse_quantity(text: &str, units: &[(&str, u64)]) -> Option<u64> {
    let (number, factor) = units
        .iter()
        .find_map(|(unit, factor)| Some((text.strip_suffix(unit)?, factor)))?;
    number.parse::<u64>().ok()?.checked_mul(*factor)
}
