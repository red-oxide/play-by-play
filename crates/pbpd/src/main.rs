// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! Runs the server.

use std::{io::IsTerminal, path::PathBuf};

use anyhow::Result;
use clap::Parser;
use pbpd::{config::Config, server::Server, systemd};
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::{EnvFilter, layer::SubscriberExt, util::SubscriberInitExt};

/// An audiobook and ebook server that keeps one place in both.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// The configuration.
    #[arg(short, long, env = "PBP_CONFIG", default_value = "play-by-play.toml")]
    config: PathBuf,
    /// Check the configuration and exit.
    #[arg(long)]
    check: bool,
}

fn start_logging() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    if systemd::stderr_is_journal() {
        match tracing_journald::layer() {
            Ok(journal) => {
                let journal = journal.with_syslog_identifier("pbpd".into());
                tracing_subscriber::registry()
                    .with(filter)
                    .with(journal)
                    .init();
                return;
            }
            Err(e) => eprintln!("can't reach the journal, so logging to stderr: {e}"),
        }
    }
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .without_time()
        .with_ansi(std::io::stderr().is_terminal())
        .with_writer(std::io::stderr)
        .init();
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    start_logging();
    let config = Config::load(&args.config)?;
    if args.check {
        println!(
            "{}: ok, {} libraries",
            args.config.display(),
            config.libraries.len()
        );
        return Ok(());
    }
    let mut terminate = signal(SignalKind::terminate())?;
    let server = Server::start(&config, systemd::listener()?).await?;
    let stop = async {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    };
    server.run(stop).await
}
