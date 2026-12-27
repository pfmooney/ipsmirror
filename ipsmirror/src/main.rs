// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Caching mirror server for IPS package repositories

mod admin;
mod api;
mod cli;
mod config;
mod download;
mod mirror;
mod path;
mod server;
#[cfg(test)]
mod tests;

use std::io::{self, Write};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::Parser;
use ipsmirror_store::Store;
use tokio::net::TcpListener;
use tokio::runtime::Runtime;
use tokio::signal::unix::{SignalKind, signal};

use cli::{Cli, Command};
use config::Config;
use mirror::Mirror;

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ipsmirror: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> anyhow::Result<()> {
    let config = Config::read(&cli.config)?;
    let runtime = Runtime::new()?;
    let result = runtime.block_on(async {
        match cli.command {
            Command::Serve => serve(config).await,
            Command::Admin(command) => {
                let output = command.run(&config.state_dir).await?;
                io::stdout()
                    .write_all(output.as_bytes())
                    .context("cannot write output")
            }
        }
    });
    // Blocking calls cannot be cancelled. The store copes with being killed.
    runtime.shutdown_timeout(Duration::from_secs(1));
    result
}

async fn serve(config: Config) -> anyhow::Result<()> {
    tracing_subscriber::fmt().with_writer(io::stderr).init();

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
    let admin_listener = admin::bind(&config.state_dir)?;
    let mirror = Arc::new(Mirror::new(Arc::new(store), config).await?);
    tokio::select! {
        result = server::run(mirror.clone(), listener, shutdown) => result?,
        _ = axum::serve(admin_listener, admin::router(mirror)) => {}
    }
    Ok(())
}
