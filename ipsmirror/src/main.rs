// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Caching mirror server for IPS package repositories

mod admin;
mod api;
mod cli;
mod config;
mod download;
mod logging;
mod mirror;
mod path;
mod search;
mod server;
#[cfg(test)]
mod tests;

use std::fs;
use std::io::{self, Write};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::Parser;
use ipsmirror_store::Store;
use tokio::net::TcpListener;
use tokio::runtime::{Builder, Runtime};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;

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
    match cli.command {
        Command::Serve => {
            let mut config = Config::read(&cli.config)?;
            if let Some(state_dir) = cli.state_dir {
                config.state_dir = state_dir;
            }
            let runtime = Runtime::new()?;
            let result = runtime.block_on(serve(config));
            // Blocking calls cannot be cancelled. The store copes with being killed.
            runtime.shutdown_timeout(Duration::from_secs(1));
            result
        }
        Command::Admin(command) => {
            let state_dir = match cli.state_dir {
                Some(state_dir) => state_dir,
                None => Config::read(&cli.config)?.state_dir,
            };
            let runtime = Builder::new_current_thread().enable_all().build()?;
            let output = runtime.block_on(command.run(&state_dir))?;
            io::stdout()
                .write_all(output.as_bytes())
                .context("cannot write output")
        }
    }
}

async fn serve(config: Config) -> anyhow::Result<()> {
    let logging = logging::init(config.log_format, &config.log_filter)?;
    let store = Store::open(&config.state_dir, config.check_sha2)
        .context("cannot open the state directory")?;
    // Not earlier: it may be in the state directory, which has to be empty at
    // first, and it may belong to a server that is still running.
    if let Some(path) = &config.trace_file
        && let Err(error) = logging.trace_to(path)
    {
        tracing::warn!(
            error = format_args!("{error:#}"),
            "continuing without a trace"
        );
    }

    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut next_signal = async || {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
    };
    let listener = TcpListener::bind(config.listen)
        .await
        .with_context(|| format!("cannot listen on {}", config.listen))?;
    let address = listener.local_addr()?;
    let state_dir = config.state_dir.clone();
    let admin_listener = admin::bind(&state_dir)?;
    let mirror = Arc::new(Mirror::new(Arc::new(store), config).await?);
    tracing::info!(%address, "listening");

    // Set by a signal, or when one of the servers fails, to stop the others.
    let stop = watch::Sender::new(false);
    let stopping = || {
        let mut stop = stop.subscribe();
        async move {
            let _ = stop.wait_for(|stop| *stop).await;
        }
    };
    let clients = async {
        let result = server::run(mirror.clone(), listener, stopping()).await;
        stop.send_replace(true);
        result.context("cannot serve clients")
    };
    let admins = async {
        let result = admin::run(mirror.clone(), admin_listener, stopping()).await;
        stop.send_replace(true);
        result.context("cannot serve admin commands")
    };
    let signals = async {
        next_signal().await;
        stop.send_replace(true);
        next_signal().await;
        tracing::warn!("second signal, not waiting for requests to finish");
    };
    let result = tokio::select! {
        (clients, admins) = async { tokio::join!(clients, admins) } => clients.and(admins),
        () = signals => Ok(()),
    };
    // No other server can have replaced it, as `mirror` keeps the store open.
    let _ = fs::remove_file(admin::socket_path(&state_dir));
    result
}
