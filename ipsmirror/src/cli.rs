// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The command line, and the client side of the admin interface

use std::fmt::Write;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, bail};
use axum::body::{Body, to_bytes};
use axum::http::Request;
use axum::http::header::{CONTENT_TYPE, HOST};
use clap::{Parser, Subcommand};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::net::UnixStream;

use crate::admin::socket_path;
use crate::api::{PruneRequest, Repo, Status, Usage};

/// Caching mirror server for IPS package repositories
#[derive(Debug, Parser)]
#[command(version)]
pub struct Cli {
    /// Configuration file, also used to find the running server
    #[arg(
        long,
        global = true,
        value_name = "FILE",
        default_value = "/etc/ipsmirror.toml"
    )]
    pub config: PathBuf,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run the server
    Serve,
    #[command(flatten)]
    Admin(AdminCommand),
}

/// What the running server is asked to do.
#[derive(Debug, Subcommand)]
pub enum AdminCommand {
    /// Manage the repositories
    #[command(subcommand)]
    Repo(RepoCommand),
    /// Check a repository for a new catalog now, and wait for the result
    Refresh { name: String },
    /// Show what is stored, and how refreshing the catalogs went
    Status,
    /// Remove package files that meet all given criteria
    ///
    /// Files that are also used by packages outside the selection are kept.
    /// An AGE is a number of hours or days, such as 12h or 90d.
    Prune(PruneRequest),
}

#[derive(Debug, Subcommand)]
pub enum RepoCommand {
    /// Add a repository, and start fetching its catalog
    ///
    /// Whether this worked is shown by `status`.
    Add(Repo),
    /// Replace the main URL and all mirrors of a repository
    Set(Repo),
    /// Remove a repository, but not the package files
    Remove { name: String },
    /// List name, main URL and mirrors, one repository per line
    List,
}

impl AdminCommand {
    /// Returns the output.
    pub async fn run(self, state_dir: &Path) -> anyhow::Result<String> {
        let socket = &socket_path(state_dir);
        match self {
            Self::Repo(RepoCommand::Add(repo)) => {
                call::<()>(socket, "/repo/add", &repo).await?;
            }
            Self::Repo(RepoCommand::Set(repo)) => {
                call::<()>(socket, "/repo/set", &repo).await?;
            }
            Self::Repo(RepoCommand::Remove { name }) => {
                call::<()>(socket, "/repo/remove", &name).await?;
            }
            Self::Repo(RepoCommand::List) => {
                let repos: Vec<Repo> = call(socket, "/repo/list", &()).await?;
                return Ok(repos.iter().map(repo_line).collect());
            }
            Self::Refresh { name } => {
                call::<()>(socket, "/refresh", &name).await?;
            }
            Self::Status => {
                let status = call(socket, "/status", &()).await?;
                return Ok(status_text(&status)?);
            }
            Self::Prune(request) => {
                let Usage { count, bytes } = call(socket, "/prune", &request).await?;
                let done = if request.dry_run {
                    "would remove"
                } else {
                    "removed"
                };
                return Ok(format!("{done} {count} files, {bytes} bytes\n"));
            }
        }
        Ok(String::new())
    }
}

/// Neither names nor URLs contain spaces.
fn repo_line(repo: &Repo) -> String {
    let mut line = format!("{} {}", repo.name, repo.url);
    for mirror in &repo.mirrors {
        line.push(' ');
        line.push_str(mirror);
    }
    line.push('\n');
    line
}

fn status_text(status: &Status) -> Result<String, std::fmt::Error> {
    let time = |time: Option<SystemTime>| time.map_or("never".to_owned(), httpdate::fmt_http_date);
    let usage = |usage: &Usage| format!("{} ({})", usage.count, human_size(usage.bytes));
    let mut text = String::new();
    for repo in &status.repos {
        writeln!(text, "{}", repo.name)?;
        writeln!(text, "  catalog:       {} packages", repo.catalog_packages)?;
        writeln!(text, "  last check:    {}", time(repo.last_check))?;
        writeln!(text, "  last success:  {}", time(repo.last_success))?;
        if let Some(error) = &repo.last_error {
            writeln!(text, "  last error:    {error}")?;
        }
        writeln!(text, "  manifests:     {}", usage(&repo.manifests))?;
        writeln!(text, "  files:         {}\n", usage(&repo.files))?;
    }
    writeln!(text, "files in total:  {}", usage(&status.files))?;
    Ok(text)
}

fn human_size(bytes: u64) -> String {
    let mut size = bytes as f64;
    let mut units = ["KiB", "MiB", "GiB"].iter();
    let mut unit = "bytes";
    while size >= 1024.0
        && let Some(next) = units.next()
    {
        size /= 1024.0;
        unit = next;
    }
    let decimals = if unit == "bytes" { 0 } else { 1 };
    format!("{size:.decimals$} {unit}")
}

/// Makes a request to the running server.
async fn call<Reply: DeserializeOwned>(
    socket: &Path,
    path: &str,
    request: &impl Serialize,
) -> anyhow::Result<Reply> {
    let stream = UnixStream::connect(socket).await.map_err(|error| {
        let problem = match error.kind() {
            ErrorKind::NotFound | ErrorKind::ConnectionRefused => "the server is not running",
            ErrorKind::PermissionDenied => "only the user of the server and root have access",
            _ => "cannot connect to the server",
        };
        anyhow::Error::new(error).context(format!("{problem} ({})", socket.display()))
    })?;
    let request = Request::post(path)
        .header(HOST, "localhost")
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(request)?))?;
    let exchange = async {
        let (mut sender, connection) = http1::handshake(TokioIo::new(stream)).await?;
        tokio::spawn(connection);
        let response = sender.send_request(request).await?;
        let status = response.status();
        let body = to_bytes(Body::new(response.into_body()), usize::MAX).await?;
        anyhow::Ok((status, body))
    };
    let (status, body) = exchange
        .await
        .context("lost the connection to the server, which may still complete the operation")?;
    if !status.is_success() {
        bail!("{}", String::from_utf8_lossy(&body));
    }
    serde_json::from_slice(&body).context("unexpected answer from the server")
}
