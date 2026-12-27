// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::Deserialize;

/// Settings of the server itself. Repositories are in the database.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub listen: SocketAddr,
    pub state_dir: PathBuf,
    /// Whether files must match their SHA-2 hashes if there is a SHA-1 hash.
    #[serde(default = "enabled")]
    pub check_sha2: bool,
}

impl Config {
    pub fn read(path: &Path) -> anyhow::Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("cannot read configuration {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("invalid configuration {}", path.display()))
    }
}

fn enabled() -> bool {
    true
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
        assert!(config.check_sha2);
    }

    #[test]
    fn errors_name_the_problem() {
        for (text, expected) in [
            ("state_dir = \"/state\"\n", "`listen`"),
            ("listen = \"nowhere\"\n", "socket address"),
            ("colour = 1\n", "`colour`"),
        ] {
            let error = format!("{:#}", read(text).unwrap_err());
            assert!(error.contains(expected), "{error}");
        }
        let error = Config::read("/nonexistent/file".as_ref()).unwrap_err();
        assert!(error.to_string().contains("/nonexistent/file"));
    }
}
