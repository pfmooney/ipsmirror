// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Caching mirror server for IPS package repositories

mod config;
mod download;
mod mirror;
mod path;
mod server;
#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::time::Duration;
use std::{env, io};

use anyhow::{Context, bail};
use ipsmirror_store::Store;
use tokio::net::TcpListener;
use tokio::runtime::Runtime;
use tokio::signal::unix::{SignalKind, signal};

use config::Config;
use mirror::Mirror;

fn main() -> anyhow::Result<()> {
    let runtime = Runtime::new()?;
    let result = runtime.block_on(run());
    // Blocking calls cannot be cancelled. The store copes with being killed.
    runtime.shutdown_timeout(Duration::from_secs(1));
    result
}

async fn run() -> anyhow::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [config] = &args[..] else {
        bail!("usage: ipsmirror <configuration file>");
    };
    tracing_subscriber::fmt().with_writer(io::stderr).init();

    let config = Config::read(config.as_ref())?;
    let store = Store::open(&config.state_dir, config.check_sha2)
        .context("cannot open the state directory")?;

    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let shutdown = async move {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
    };
    let listener = TcpListener::bind(config.listen)
        .await
        .with_context(|| format!("cannot listen on {}", config.listen))?;
    tracing::info!(address = %config.listen, "listening");
    let mirror = Mirror::new(Arc::new(store), config)?;
    server::run(Arc::new(mirror), listener, shutdown).await;
    Ok(())
}
