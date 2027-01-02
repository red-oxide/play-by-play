// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! Works with systemd. Everything here does nothing when it didn't start the server.
//!
//! - it's told when the server is ready, and what it's doing (`Type=notify`)
//! - the watchdog is only told all is well while the database answers
//!   (`WatchdogSec=`)
//! - it can own the listening socket (`LISTEN_FDS`, from a `.socket` unit)
//! - logs go straight to the journal, with their levels

use std::{
    io,
    net::TcpListener,
    os::{
        fd::{AsFd, FromRawFd, RawFd},
        unix::fs::MetadataExt,
    },
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use sd_notify::NotifyState;
use tracing::{debug, warn};

use crate::app::App;

fn notify(states: &[NotifyState]) {
    if let Err(e) = sd_notify::notify(states) {
        warn!("sd_notify: {e}");
    }
}

/// Lets systemd start what waits for this.
pub fn ready(status: &str) {
    notify(&[NotifyState::Ready, NotifyState::Status(status)]);
}

/// Sets what `systemctl status` shows.
pub fn status(status: &str) {
    notify(&[NotifyState::Status(status)]);
}

pub fn stopping() {
    notify(&[NotifyState::Stopping, NotifyState::Status("shutting down")]);
}

/// The listening socket systemd passed on, if there's one.
pub fn listener() -> Result<Option<TcpListener>> {
    let sockets = sd_notify::listen_fds().context("reading LISTEN_FDS")?;
    // SAFETY: systemd hands these over to this process, and `listen_fds` gives each
    // out only once.
    unsafe { first_of(sockets) }
}

/// # Safety
///
/// The descriptors have to be open and nobody else's. The first is the listener's
/// from then on, and the others are left alone.
unsafe fn first_of(
    mut sockets: impl ExactSizeIterator<Item = RawFd>,
) -> Result<Option<TcpListener>> {
    let Some(first) = sockets.next() else {
        return Ok(None);
    };
    if sockets.len() > 0 {
        warn!("systemd passed on more than one socket; using the first");
    }
    // SAFETY: the caller hands it over.
    let listener = unsafe { TcpListener::from_raw_fd(first) };
    let stream = socket2::SockRef::from(&listener).r#type().ok() == Some(socket2::Type::STREAM);
    if listener.local_addr().is_err() || !stream {
        bail!("the socket from systemd isn't a TCP one: use ListenStream= with an address");
    }
    listener.set_nonblocking(true)?;
    Ok(Some(listener))
}

/// Whether errors go to the journal.
pub fn stderr_is_journal() -> bool {
    let Some(stream) = std::env::var_os("JOURNAL_STREAM") else {
        return false;
    };
    let Some((device, inode)) = stream.to_str().and_then(|s| s.split_once(':')) else {
        return false;
    };
    let stat = || -> io::Result<(u64, u64)> {
        let stderr = io::stderr().as_fd().try_clone_to_owned()?;
        let data = std::fs::File::from(stderr).metadata()?;
        Ok((data.dev(), data.ino()))
    };
    stat().is_ok_and(|(d, i)| device.parse() == Ok(d) && inode.parse() == Ok(i))
}

/// Tells the watchdog all is well at twice the pace it wants, as long as the database
/// answers within that. A server that hangs stops doing so, and is restarted.
pub fn spawn_watchdog(app: Arc<App>) {
    let Some(timeout) = sd_notify::watchdog_enabled() else {
        return;
    };
    let every = timeout / 2;
    debug!("telling the watchdog every {every:?}");
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if healthy(&app, every).await {
                notify(&[NotifyState::Watchdog]);
            } else {
                warn!("the database didn't answer within {every:?}; not telling the watchdog");
            }
        }
    });
}

async fn healthy(app: &Arc<App>, within: Duration) -> bool {
    let app = app.clone();
    let check = tokio::task::spawn_blocking(move || app.db().ping());
    matches!(tokio::time::timeout(within, check).await, Ok(Ok(Ok(()))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Config, db::Db};
    use std::{
        net::UdpSocket,
        os::{fd::IntoRawFd, unix::net::UnixDatagram},
        sync::mpsc,
    };

    fn app(folder: &std::path::Path) -> Arc<App> {
        let config = format!(
            "state_dir = '{0}'\n[libraries]\nbooks = '{0}'",
            folder.display()
        );
        let config = Config::parse(&config).unwrap();
        Arc::new(App::with(&config, Db::in_memory().unwrap()).unwrap())
    }

    /// Holds the database until it's dropped.
    fn wedge(app: &Arc<App>) -> mpsc::Sender<()> {
        let app = app.clone();
        let (held, is_held) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        std::thread::spawn(move || {
            let _db = app.db();
            held.send(()).unwrap();
            let _ = released.recv();
        });
        is_held.recv().unwrap();
        release
    }

    #[test]
    fn only_a_tcp_socket_is_taken() {
        // SAFETY: there are none.
        assert!(unsafe { first_of([].into_iter()) }.unwrap().is_none());
        let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = tcp.local_addr().unwrap();
        // SAFETY: handed over here.
        let listener = unsafe { first_of([tcp.into_raw_fd()].into_iter()) };
        assert_eq!(listener.unwrap().unwrap().local_addr().unwrap(), address);
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap().into_raw_fd();
        // SAFETY: handed over here.
        assert!(unsafe { first_of([udp].into_iter()) }.is_err());
    }

    /// Speaks systemd's side. In one test, as the variables are the whole process's.
    #[test]
    fn systemd_is_kept_up_to_date() {
        assert!(listener().unwrap().is_none());
        assert!(!stderr_is_journal());
        ready("nobody hears this");

        let folder = tempfile::tempdir().unwrap();
        let socket = UnixDatagram::bind(folder.path().join("notify")).unwrap();
        let stderr = std::fs::File::from(io::stderr().as_fd().try_clone_to_owned().unwrap());
        let stderr = stderr.metadata().unwrap();
        let set = |name: &str, value: &str| {
            // SAFETY: no other test in this binary reads or changes these.
            unsafe { std::env::set_var(name, value) }
        };
        set("JOURNAL_STREAM", "garbage");
        assert!(!stderr_is_journal());
        set("JOURNAL_STREAM", "1:2");
        assert!(!stderr_is_journal());
        set(
            "JOURNAL_STREAM",
            &format!("{}:{}", stderr.dev(), stderr.ino()),
        );
        assert!(stderr_is_journal());
        set(
            "NOTIFY_SOCKET",
            folder.path().join("notify").to_str().unwrap(),
        );
        set("WATCHDOG_USEC", "200000");
        set("WATCHDOG_PID", &std::process::id().to_string());

        let wait = |most: u64| {
            socket
                .set_read_timeout(Some(Duration::from_millis(most)))
                .unwrap();
            let mut buffer = [0; 256];
            let size = socket.recv(&mut buffer).ok()?;
            Some(String::from_utf8_lossy(&buffer[..size]).into_owned())
        };
        ready("listening");
        assert_eq!(wait(5000).unwrap(), "READY=1\nSTATUS=listening\n");
        status("3 books");
        assert_eq!(wait(5000).unwrap(), "STATUS=3 books\n");
        stopping();
        assert_eq!(wait(5000).unwrap(), "STOPPING=1\nSTATUS=shutting down\n");

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let app = app(folder.path());
        let release = wedge(&app);
        runtime.block_on(async { spawn_watchdog(app) });
        assert_eq!(wait(500), None, "the database is stuck");
        drop(release);
        assert_eq!(wait(5000).unwrap(), "WATCHDOG=1\n");
        runtime.shutdown_background();

        for name in [
            "NOTIFY_SOCKET",
            "WATCHDOG_USEC",
            "WATCHDOG_PID",
            "JOURNAL_STREAM",
        ] {
            // SAFETY: as above.
            unsafe { std::env::remove_var(name) };
        }
    }
}
