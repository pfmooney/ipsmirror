// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::fs;
use std::net::SocketAddr;
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use serde::Deserialize;

use crate::logging::{LogFormat, validate_filter};

/// Settings of the server itself. Repositories are in the database.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub listen: SocketAddr,
    pub state_dir: PathBuf,
    /// Whether files must match their SHA-2 hashes if there is a SHA-1 hash.
    #[serde(default = "enabled")]
    pub check_sha2: bool,
    /// Never contact any source.
    #[serde(default)]
    pub offline: bool,
    /// The number of parallel requests to sources, in total and to each. The
    /// total should be higher, so that a slow source does not block others. With
    /// a total of 1, even the test of a source that has failed can delay clients.
    #[serde(default = "max_requests")]
    pub max_requests: NonZeroU16,
    #[serde(default = "max_requests_per_source")]
    pub max_requests_per_source: NonZeroU16,
    /// The number of parallel searches by clients. Each keeps a processor busy,
    /// or waits for its client. Further ones are refused.
    #[serde(default = "max_searches")]
    pub max_searches: NonZeroU16,
    /// Seconds until a catalog is checked for changes again.
    #[serde(default = "refresh_cooldown")]
    pub refresh_cooldown: u32,
    /// Seconds that clients wait for such a check before they get the last
    /// known catalog. They give up on their own after 30 seconds.
    #[serde(default = "refresh_timeout")]
    pub refresh_timeout: u32,
    /// Output format for stderr logs: `text`, `logfmt`, or `json`.
    #[serde(default)]
    pub log_format: LogFormat,
    /// Default tracing filter (e.g. `info`, `ipsmirror=debug,warn`).
    /// Overridden by `RUST_LOG` when set.
    #[serde(default = "default_log_filter")]
    pub log_filter: String,
    /// Optional path to write Perfetto/Chrome Trace Event JSON spans and events.
    pub trace_file: Option<PathBuf>,
}

impl Config {
    pub fn read(path: &Path) -> anyhow::Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("cannot read configuration {}", path.display()))?;
        let config: Self = toml::from_str(&text)
            .with_context(|| format!("invalid configuration {}", path.display()))?;
        config
            .validate()
            .with_context(|| format!("invalid configuration {}", path.display()))?;
        Ok(config)
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        ensure!(
            !self.state_dir.as_os_str().is_empty(),
            "`state_dir` must not be empty"
        );
        ensure!(
            self.max_requests >= self.max_requests_per_source,
            "`max_requests` ({}) must be at least `max_requests_per_source` ({})",
            self.max_requests,
            self.max_requests_per_source
        );
        validate_filter(&self.log_filter)?;
        Ok(())
    }
}

fn default_log_filter() -> String {
    "info".to_owned()
}

fn enabled() -> bool {
    true
}

fn max_requests() -> NonZeroU16 {
    const { NonZeroU16::new(64).unwrap() }
}

fn max_requests_per_source() -> NonZeroU16 {
    const { NonZeroU16::new(16).unwrap() }
}

fn max_searches() -> NonZeroU16 {
    const { NonZeroU16::new(8).unwrap() }
}

fn refresh_cooldown() -> u32 {
    300
}

fn refresh_timeout() -> u32 {
    5
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> anyhow::Result<Config> {
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(file.path(), text).unwrap();
        Config::read(file.path())
    }

    #[test]
    fn defaults() {
        let config = read("listen = \"[::1]:8080\"\nstate_dir = \"/state\"\n").unwrap();
        assert_eq!(config.listen.port(), 8080);
        assert_eq!(config.state_dir, Path::new("/state"));
        assert!(config.check_sha2 && !config.offline);
        assert!(config.max_requests > config.max_requests_per_source);
    }

    #[test]
    fn errors_name_the_problem() {
        for (text, expected) in [
            ("state_dir = \"/state\"\n", "`listen`"),
            ("listen = \"nowhere\"\n", "socket address"),
            ("colour = 1\n", "`colour`"),
            ("listen = \"[::1]:8080\"\nstate_dir = \"\"\n", "`state_dir`"),
            (
                "listen = \"[::1]:8080\"\nstate_dir = \"/state\"\nmax_requests = 4\n",
                "`max_requests`",
            ),
            (
                "listen = \"[::1]:8080\"\nstate_dir = \"/state\"\nlog_format = \"xml\"\n",
                "log_format",
            ),
            (
                "listen = \"[::1]:8080\"\nstate_dir = \"/state\"\nlog_filter = \"[bad\"\n",
                "log_filter",
            ),
        ] {
            let error = format!("{:#}", read(text).unwrap_err());
            assert!(error.contains(expected), "{error}");
        }
        for setting in ["refresh_timeout", "refresh_cooldown"] {
            let text = format!(
                "listen = \"[::1]:0\"\nstate_dir = \"/state\"\n{setting} = {}",
                i64::MAX
            );
            let error = format!("{:#}", read(&text).unwrap_err());
            assert!(error.contains(setting), "{error}");
        }
        let error = Config::read("/nonexistent/file".as_ref()).unwrap_err();
        assert!(error.to_string().contains("/nonexistent/file"));
    }
}
