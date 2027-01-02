// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! Starts the server and answers connections.
//!
//! axum's own `serve` waits forever for a client that stops halfway, and for any
//! number of them. This one gives up on those, so that a few idle connections can't
//! keep everyone else out.

use std::{
    future::Future,
    io,
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    pin::{Pin, pin},
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use anyhow::Context as _;
use axum::{Router, body::Body, http::Request};
use hyper::{body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    server::graceful::GracefulShutdown,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream, UnixListener},
    sync::Semaphore,
    time::{Instant, Sleep},
};
use tower::ServiceExt;
use tracing::{debug, info, warn};

use crate::{api, app::App, config::Config, control, systemd};

/// The address a request came from.
#[derive(Clone, Copy)]
pub struct Peer(pub IpAddr);

/// How patient the server is.
#[derive(Clone, Copy)]
pub struct Limits {
    /// The most connections at once. Others wait their turn.
    pub connections: usize,
    /// For a request's headers to arrive, and between requests.
    pub headers: Duration,
    /// For a client to take any of an answer. Players that are paused stop reading,
    /// and ask for the rest when they go on.
    pub stalled: Duration,
    /// For answers that are on their way when the server stops.
    pub stopping: Duration,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            connections: 512,
            headers: Duration::from_secs(30),
            stalled: Duration::from_secs(15 * 60),
            stopping: Duration::from_secs(10),
        }
    }
}

/// A connection that fails once nothing could be written for too long.
struct Patient {
    stream: TcpStream,
    most: Duration,
    /// Set while a write is waiting.
    until: Option<Pin<Box<Sleep>>>,
}

impl Patient {
    fn watch<T>(&mut self, done: Poll<io::Result<T>>, cx: &mut Context) -> Poll<io::Result<T>> {
        if done.is_ready() {
            self.until = None;
            return done;
        }
        let most = self.most;
        let until = self
            .until
            .get_or_insert_with(|| Box::pin(tokio::time::sleep_until(Instant::now() + most)));
        match until.as_mut().poll(cx) {
            Poll::Ready(()) => Poll::Ready(Err(io::ErrorKind::TimedOut.into())),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl AsyncRead for Patient {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context,
        buf: &mut ReadBuf,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Patient {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let done = Pin::new(&mut self.stream).poll_write(cx, buf);
        self.watch(done, cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context,
        bufs: &[io::IoSlice],
    ) -> Poll<io::Result<usize>> {
        let done = Pin::new(&mut self.stream).poll_write_vectored(cx, bufs);
        self.watch(done, cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

/// Answers connections until `stop` is done, and then lets answers finish.
pub async fn serve(listener: TcpListener, router: Router, limits: Limits, stop: impl Future) {
    let free = Arc::new(Semaphore::new(limits.connections));
    let graceful = GracefulShutdown::new();
    let mut stop = pin!(stop);
    loop {
        let next = async {
            let slot = free.clone().acquire_owned().await;
            (slot, listener.accept().await)
        };
        let (slot, accepted) = tokio::select! {
            next = next => next,
            _ = &mut stop => break,
        };
        let (stream, peer) = match accepted {
            Ok(accepted) => accepted,
            Err(e) => {
                // Out of file descriptors, say: others may be closed soon.
                warn!("accepting a connection: {e}");
                tokio::time::sleep(Duration::from_millis(500)).await;
                continue;
            }
        };
        // Finds out about devices that left without saying so.
        let _ = socket2::SockRef::from(&stream).set_keepalive(true);
        let _ = stream.set_nodelay(true);
        let router = router.clone();
        let service = service_fn(move |mut request: Request<Incoming>| {
            request.extensions_mut().insert(Peer(peer.ip()));
            router.clone().oneshot(request.map(Body::new))
        });
        let stream = Patient {
            stream,
            most: limits.stalled,
            until: None,
        };
        let connection = http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(limits.headers)
            .serve_connection(TokioIo::new(stream), service);
        let connection = graceful.watch(connection);
        tokio::spawn(async move {
            if let Err(e) = connection.await {
                debug!("a connection ended: {e}");
            }
            drop(slot);
        });
    }
    drop(listener);
    if tokio::time::timeout(limits.stopping, graceful.shutdown())
        .await
        .is_err()
    {
        info!("closing connections that are still busy");
    }
}

/// A server that's ready to answer.
pub struct Server {
    pub app: Arc<App>,
    listener: TcpListener,
    control: UnixListener,
    socket: PathBuf,
    backups: PathBuf,
}

impl Server {
    /// Opens everything. `inherited` is a socket that's listening already.
    pub async fn start(
        config: &Config,
        inherited: Option<std::net::TcpListener>,
    ) -> anyhow::Result<Server> {
        let app = Arc::new(App::new(config)?);
        let socket = config.control_socket();
        let control = control::bind(&socket)?;
        let listener = match inherited {
            Some(listener) => TcpListener::from_std(listener)?,
            None => TcpListener::bind(config.listen)
                .await
                .with_context(|| format!("listening on {}", config.listen))?,
        };
        Ok(Server {
            app,
            listener,
            control,
            socket,
            backups: config.state_dir().join("backups"),
        })
    }

    pub fn address(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Answers and scans until `stop` is done.
    pub async fn run(self, stop: impl Future) -> anyhow::Result<()> {
        let address = self.address()?;
        info!("listening on {address}");
        if self.app.db().devices()?.is_empty() {
            info!("no devices yet: pair one, then run `pbp approve`");
        }
        let routes = control::router(&self.app, self.backups);
        let control = self.control;
        let control = tokio::spawn(async move { axum::serve(control, routes).await });
        systemd::ready(&format!("listening on {address}"));
        systemd::spawn_watchdog(self.app.clone());
        let scans = tokio::spawn(self.app.clone().keep_scanning());
        let stop = async {
            stop.await;
            systemd::stopping();
            self.app.stop();
        };
        serve(
            self.listener,
            api::router(&self.app),
            Limits::default(),
            stop,
        )
        .await;
        scans.abort();
        control.abort();
        let _ = std::fs::remove_file(self.socket);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        sync::oneshot,
        time::timeout,
    };

    async fn start(
        limits: Limits,
    ) -> (SocketAddr, oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
        let slow = || async {
            tokio::time::sleep(Duration::from_millis(400)).await;
            "slow"
        };
        let endless = || async {
            let zeros = std::iter::repeat_with(|| Ok::<_, io::Error>(vec![0_u8; 65536]));
            Body::from_stream(tokio_stream::iter(zeros))
        };
        let router = Router::new()
            .route("/", get(|axum::Extension(Peer(ip)): axum::Extension<Peer>| async move { ip.to_string() }))
            .route("/slow", get(slow))
            .route("/endless", get(endless));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel();
        let serving = tokio::spawn(serve(listener, router, limits, stopped));
        (address, stop, serving)
    }

    fn short() -> Limits {
        Limits {
            connections: 1,
            headers: Duration::from_millis(200),
            stalled: Duration::from_millis(200),
            stopping: Duration::from_millis(1000),
        }
    }

    /// Everything until the server closes the connection.
    async fn rest(stream: &mut TcpStream) -> String {
        let mut all = Vec::new();
        let read = timeout(Duration::from_secs(5), stream.read_to_end(&mut all)).await;
        let _ = read.expect("the server closes it");
        String::from_utf8_lossy(&all).into_owned()
    }

    #[tokio::test]
    async fn someone_who_stops_halfway_doesnt_keep_others_out() {
        let (address, _stop, _serving) = start(short()).await;
        let mut first = TcpStream::connect(address).await.unwrap();
        first.write_all(b"GET / HTTP/1.1\r\nHost:").await.unwrap();
        // There's room for one.
        let mut second = TcpStream::connect(address).await.unwrap();
        second
            .write_all(b"GET / HTTP/1.1\r\nHost: a\r\n\r\n")
            .await
            .unwrap();
        rest(&mut first).await;
        assert!(rest(&mut second).await.ends_with("127.0.0.1"));
    }

    #[tokio::test]
    async fn a_reader_that_stalls_is_let_go_and_a_slow_answer_isnt() {
        let (address, _stop, _serving) = start(short()).await;
        let mut slow = TcpStream::connect(address).await.unwrap();
        slow.write_all(b"GET /slow HTTP/1.1\r\nHost: a\r\n\r\n")
            .await
            .unwrap();
        assert!(rest(&mut slow).await.ends_with("slow"));

        let mut stalled = TcpStream::connect(address).await.unwrap();
        stalled
            .write_all(b"GET /endless HTTP/1.1\r\nHost: a\r\n\r\n")
            .await
            .unwrap();
        // Takes the only place until then.
        let mut next = TcpStream::connect(address).await.unwrap();
        next.write_all(b"GET / HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        assert!(rest(&mut next).await.contains("200 OK"));
    }

    #[tokio::test]
    async fn answers_finish_when_it_stops_but_not_forever() {
        let limits = Limits {
            connections: 2,
            ..short()
        };
        let (address, stop, serving) = start(limits).await;
        let mut slow = TcpStream::connect(address).await.unwrap();
        slow.write_all(b"GET /slow HTTP/1.1\r\nHost: a\r\n\r\n")
            .await
            .unwrap();
        let mut endless = TcpStream::connect(address).await.unwrap();
        endless
            .write_all(b"GET /endless HTTP/1.1\r\nHost: a\r\n\r\n")
            .await
            .unwrap();
        let reading = tokio::spawn(async move {
            let mut buf = vec![0; 65536];
            while endless.read(&mut buf).await.is_ok_and(|n| n > 0) {}
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        stop.send(()).unwrap();
        assert!(rest(&mut slow).await.ends_with("slow"));
        timeout(Duration::from_secs(5), serving)
            .await
            .unwrap()
            .unwrap();
        reading.abort();
    }
}
