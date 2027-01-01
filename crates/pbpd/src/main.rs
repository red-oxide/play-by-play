// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! Runs the server.

use std::{io::IsTerminal, path::PathBuf, sync::Arc};

use anyhow::{Context, Result};
use clap::Parser;
use pbpd::{api, app::App, config::Config, control};
use sd_notify::NotifyState;
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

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

/// Tells systemd, when it started this.
fn notify(state: NotifyState) {
    if let Err(problem) = sd_notify::notify(&[state]) {
        warn!("sd_notify: {problem}");
    }
}

async fn stopped(app: Arc<App>) {
    let mut terminate = signal(SignalKind::terminate()).expect("signals can be handled");
    tokio::select! {
        _ = terminate.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    notify(NotifyState::Stopping);
    app.stop();
}

#[tokio::main]
async fn main() -> Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .without_time()
        .with_ansi(std::io::stderr().is_terminal())
        .with_writer(std::io::stderr)
        .init();

    let args = Args::parse();
    let config = Config::load(&args.config)?;
    if args.check {
        println!(
            "{}: ok, {} libraries",
            args.config.display(),
            config.libraries.len()
        );
        return Ok(());
    }
    let app = Arc::new(App::new(&config)?);
    let socket = config.control_socket();
    let control = control::bind(&socket)?;
    let routes = control::router(&app, config.state_dir().join("backups"));
    tokio::spawn(async move { axum::serve(control, routes).await });

    let listener = TcpListener::bind(config.listen)
        .await
        .with_context(|| format!("listening on {}", config.listen))?;
    info!("listening on {}", listener.local_addr()?);
    if app.db().devices()?.is_empty() {
        info!("no devices yet: pair one, then run `pbp approve`");
    }
    notify(NotifyState::Ready);
    tokio::spawn(app.clone().keep_scanning());
    axum::serve(listener, api::router(&app))
        .with_graceful_shutdown(stopped(app))
        .await?;
    let _ = std::fs::remove_file(socket);
    Ok(())
}
