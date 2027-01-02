// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! What the server keeps while it runs, and its scans.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use jiff::Timestamp;
use tokio::sync::{Notify, Semaphore, watch};
use tracing::{error, warn};

use crate::{
    config::{Config, UserConfig},
    covers::Covers,
    db::Db,
    files,
    lookup::Lookup,
    pairing::Pairings,
    scan, systemd,
    uploads::Uploads,
};

pub struct App {
    db: Mutex<Db>,
    pub covers: Covers,
    pub lookup: Lookup,
    pub pairings: Pairings,
    pub pairing: bool,
    pub behind_proxy: bool,
    /// Held while a cover is read: large ones take a lot of memory.
    pub resizing: Semaphore,
    pub users: BTreeMap<String, UserConfig>,
    pub libraries: BTreeMap<String, PathBuf>,
    /// None when they're off.
    pub uploads: Option<Uploads>,
    scan_interval: Duration,
    /// The newest change, for clients that wait for one; negative when stopping.
    changed: watch::Sender<i64>,
    rescan: Notify,
    /// Held during a scan, and while files are being moved around.
    scan_lock: tokio::sync::Mutex<()>,
    scans: Mutex<Scans>,
}

#[derive(Clone, Default)]
pub struct Scans {
    pub scanning: bool,
    pub ended: Option<Timestamp>,
    pub problems: Vec<String>,
    /// No scans until then, or until told otherwise.
    paused: Option<Instant>,
}

impl App {
    pub fn new(config: &Config) -> Result<App> {
        let state = config.state_dir();
        std::fs::create_dir_all(&state).with_context(|| format!("making {}", state.display()))?;
        Self::with(config, Db::open(&state.join("play-by-play.db"))?)
    }

    /// One that keeps its data in this database.
    pub fn with(config: &Config, mut db: Db) -> Result<App> {
        let state = config.state_dir();
        let libraries: Vec<&str> = config.libraries.keys().map(String::as_str).collect();
        db.keep_libraries(&libraries)?;
        let seq = db.seq()?;
        Ok(App {
            db: Mutex::new(db),
            covers: Covers::new(&state, &config.cache_dir())?,
            lookup: Lookup::new(&config.audible_region)?,
            pairings: Pairings::default(),
            pairing: config.pairing,
            behind_proxy: config.behind_proxy,
            resizing: Semaphore::new(2),
            users: config.users.clone(),
            libraries: config.libraries.clone(),
            uploads: config
                .uploads
                .as_ref()
                .and_then(|name| Some(Uploads::new(name, config.libraries.get(name)?))),
            scan_interval: Duration::from_secs(config.scan_interval),
            changed: watch::Sender::new(seq),
            rescan: Notify::new(),
            scan_lock: tokio::sync::Mutex::new(()),
            scans: Mutex::default(),
        })
    }

    /// The database. Its queries are quick, so they run where they're asked.
    pub fn db(&self) -> MutexGuard<'_, Db> {
        // A panic leaves no half-done change: SQLite rolls the transaction back.
        self.db.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether a file is still a regular one in a library: someone could have put a
    /// link in its place since the last scan.
    pub fn has(&self, path: &Path) -> bool {
        path.symlink_metadata().is_ok_and(|m| m.is_file())
            && self
                .libraries
                .values()
                .any(|root| path.starts_with(root) && files::is_inside(path, root))
    }

    /// Deletes what was given up on or isn't needed any more.
    fn tidy(&self) -> Result<()> {
        if let Some(uploads) = &self.uploads {
            uploads.clean();
        }
        // Before the covers are listed: one being set now is too new to go.
        let in_use = self.db().covers_in_use()?;
        self.covers.tidy(&in_use);
        Ok(())
    }

    pub fn scans(&self) -> MutexGuard<'_, Scans> {
        self.scans.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Lets waiting clients know of a change.
    pub fn announce(&self) {
        match self.db().seq() {
            Ok(seq) => {
                self.changed.send_if_modified(|last| {
                    let new = *last >= 0 && *last != seq;
                    if new {
                        *last = seq;
                    }
                    new
                });
            }
            Err(e) => warn!("reading the latest change: {e:#}"),
        }
    }

    pub fn changes(&self) -> watch::Receiver<i64> {
        self.changed.subscribe()
    }

    /// Ends the answers that wait for changes.
    pub fn stop(&self) {
        self.changed.send_replace(-1);
    }

    pub fn request_scan(&self) {
        self.rescan.notify_one();
    }

    /// Waits for a running scan to end and keeps others from starting.
    pub async fn pause_scans(&self, most: Duration) {
        let _no_scan = self.scan_lock.lock().await;
        self.scans().paused = Some(Instant::now() + most);
    }

    /// Keeps scans from starting while files are added. None when they're paused, as
    /// something else is moving files then.
    pub async fn hold_library(&self) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        let held = self.scan_lock.lock().await;
        let paused = self
            .scans()
            .paused
            .is_some_and(|until| until > Instant::now());
        (!paused).then_some(held)
    }

    pub fn resume_scans(&self) {
        self.scans().paused = None;
        self.request_scan();
    }

    /// Looks for changes in every library.
    pub async fn scan(self: &Arc<Self>) {
        let _only_one = self.scan_lock.lock().await;
        if self
            .scans()
            .paused
            .is_some_and(|until| until > Instant::now())
        {
            return;
        }
        self.scans().scanning = true;
        let app = self.clone();
        let tidied = tokio::task::spawn_blocking(move || app.tidy()).await;
        if let Err(e) = tidied.map_err(Into::into).flatten() {
            error!("tidying up: {e:#}");
        }
        let mut problems = Vec::new();
        for (name, root) in self.libraries.clone() {
            let app = self.clone();
            let done =
                tokio::task::spawn_blocking(move || scan::run(&name, &root, || app.db())).await;
            match done.map_err(Into::into).flatten() {
                Ok(found) => problems.extend(found),
                Err(e) => {
                    error!("{e:#}");
                    problems.push(format!("{e:#}"));
                }
            }
            self.announce();
        }
        let books = self.db().books().map_or(0, |b| b.len());
        systemd::status(&match problems.len() {
            0 => format!("{books} books"),
            n => format!("{books} books, {n} problems in the last scan"),
        });
        let mut scans = self.scans();
        scans.scanning = false;
        scans.ended = Some(Timestamp::now());
        scans.problems = problems;
    }

    /// Scans now and then, and when asked.
    pub async fn keep_scanning(self: Arc<Self>) {
        loop {
            self.scan().await;
            tokio::select! {
                () = tokio::time::sleep(self.scan_interval) => {}
                () = self.rescan.notified() => {}
            }
        }
    }
}
