// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! What `pbp` uses: the API as an admin, and a few things only the
//! machine's own root may do. It's on a socket only root and the service's user
//! can open.

use std::{
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use tokio::net::UnixListener;

use crate::{
    api::{self, Body, Error},
    app::App,
    db::OnDisk,
    import::{self, Import, ImportReport},
    model::NewDevice,
};

#[derive(Serialize, Deserialize)]
pub struct AddDevice {
    pub name: String,
    pub user: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct Backup {
    /// How many to keep.
    pub keep: usize,
}

/// What `organize` goes by.
#[derive(Serialize, Deserialize)]
pub struct Shelves {
    pub libraries: std::collections::BTreeMap<String, PathBuf>,
    pub books: Vec<OnDisk>,
}

type Shared = State<Arc<App>>;

async fn add_device(
    State(app): Shared,
    Body(body): Body<AddDevice>,
) -> Result<Json<NewDevice>, Error> {
    api::add_device(&app, &body.name, body.user.as_deref()).map(Json)
}

/// Writes a copy of the database, and deletes the oldest ones over `keep`.
pub fn back_up(app: &App, folder: &Path, keep: usize, now: Timestamp) -> Result<PathBuf> {
    fs::create_dir_all(folder)?;
    let name = now.strftime("play-by-play-%Y%m%dT%H%M%SZ.db").to_string();
    let path = folder.join(name);
    app.db().back_up(&path)?;
    let mut all: Vec<PathBuf> = fs::read_dir(folder)?
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| {
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            name.starts_with("play-by-play-") && name.ends_with(".db")
        })
        .collect();
    all.sort();
    for old in &all[..all.len().saturating_sub(keep.max(1))] {
        fs::remove_file(old)?;
    }
    Ok(path)
}

async fn backup(
    State((app, folder)): State<(Arc<App>, PathBuf)>,
    Body(body): Body<Backup>,
) -> Result<Json<PathBuf>, Error> {
    let work = move || back_up(&app, &folder, body.keep, Timestamp::now());
    Ok(Json(tokio::task::spawn_blocking(work).await??))
}

async fn run_import(
    State(app): Shared,
    Body(body): Body<Import>,
) -> Result<Json<ImportReport>, Error> {
    let worker = app.clone();
    let work = move || import::run(&mut worker.db(), &body, Timestamp::now());
    let results = tokio::task::spawn_blocking(work).await??;
    app.announce();
    Ok(Json(results))
}

/// Holds off scans, so none finds books halfway, and says where everything is.
async fn start_organizing(State(app): Shared) -> Result<Json<Shelves>, Error> {
    app.pause_scans(Duration::from_secs(60 * 60)).await;
    let books = app.db().on_disk()?;
    Ok(Json(Shelves {
        libraries: app.libraries.clone(),
        books,
    }))
}

async fn stop_organizing(State(app): Shared) -> Response {
    app.resume_scans();
    ().into_response()
}

pub fn router(app: &Arc<App>, backups: PathBuf) -> Router {
    let backups = Router::new()
        .route("/backup", post(backup))
        .with_state((app.clone(), backups));
    let control = Router::new()
        .route("/devices", post(add_device))
        .route("/import", post(run_import))
        .route("/organize", get(start_organizing).delete(stop_organizing))
        .layer(DefaultBodyLimit::max(512 * 1024 * 1024))
        .with_state(app.clone())
        .merge(backups);
    api::control_routes(app).nest("/control", control)
}

/// Binds the socket in a folder nobody else can enter, then moves it into place,
/// so there's no moment when others can open it.
pub fn bind(path: &Path) -> Result<UnixListener> {
    let folder = path
        .parent()
        .context("the control socket is in no folder")?;
    fs::create_dir_all(folder)?;
    let private = folder.join(format!(".control-{}", std::process::id()));
    let _ = fs::remove_dir_all(&private);
    fs::DirBuilder::new().mode(0o700).create(&private)?;
    let bind = || -> Result<UnixListener> {
        let staged = private.join("s");
        let listener = UnixListener::bind(&staged)?;
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o600))?;
        // Takes the place of one left behind by a crash.
        fs::rename(&staged, path)?;
        Ok(listener)
    };
    let bound = bind().with_context(|| format!("making {}", path.display()));
    let _ = fs::remove_dir_all(&private);
    bound
}
