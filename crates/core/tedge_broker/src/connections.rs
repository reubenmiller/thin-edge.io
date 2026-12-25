//! Accepting connections, within limits
//!
//! The clients of all listeners count towards `max_connections`, so that the
//! broker keeps file descriptors for its own files, and clients that connect
//! without end run into the limit rather than into the end of the memory.
//!
//! Each listener has at most [MAX_LOGINS] clients that have not logged in yet.
//! While it has, it accepts no others: they wait in the backlog of the socket
//! until a login succeeds, fails or times out. So a crowd of clients that comes
//! back at once is let in bit by bit, and clients that never log in hold up the
//! others of their listener only, with little memory.

use std::cell::RefCell;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tracing::debug;
use tracing::warn;

/// A connection, whatever its transport. The code that serves clients takes it as
/// `dyn`, to be compiled once instead of for each transport: that is 50 KiB each
pub(crate) trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

/// Clients of a listener that have not logged in yet, at a time
const MAX_LOGINS: usize = 128;

/// How long to wait after accepting a connection failed, typically for want of
/// file descriptors
const RETRY_ACCEPT: Duration = Duration::from_millis(100);

/// How often a listener that cannot accept clients says so, at most
const WARN_INTERVAL: Duration = Duration::from_secs(60);

/// The open connections of all listeners
pub(crate) struct Connections {
    max: usize,
    open: AtomicUsize,
}

impl Connections {
    pub fn new(max: Option<usize>) -> Arc<Self> {
        Arc::new(Connections {
            max: max.unwrap_or_else(default_max),
            open: AtomicUsize::new(0),
        })
    }

    fn open(self: &Arc<Self>) -> Option<OpenConnection> {
        let open = self.open.fetch_add(1, Ordering::Relaxed);
        let connection = OpenConnection(self.clone());
        (open < self.max).then_some(connection)
    }
}

/// The file descriptors that the process may open, but for some that the broker
/// needs for its own files: 128 of 1024, and 1024 of 65,536
fn default_max() -> usize {
    #[cfg(unix)]
    let files = nix::sys::resource::getrlimit(nix::sys::resource::Resource::RLIMIT_NOFILE)
        .map_or(1024, |(soft, _)| {
            usize::try_from(soft).unwrap_or(usize::MAX)
        });
    #[cfg(not(unix))]
    let files = 65_536;
    let files = files.min(65_536);
    files - (files / 8).max(64.min(files / 2)).min(1024)
}

/// Counts as open until it is dropped
struct OpenConnection(Arc<Connections>);

impl Drop for OpenConnection {
    fn drop(&mut self) {
        self.0.open.fetch_sub(1, Ordering::Relaxed);
    }
}

tokio::task_local! {
    static ADMITTED: Admission;
}

/// The client served by this task has logged in, or needs no login
pub(crate) fn logged_in() {
    // Not set for connections that no listener accepted, as in tests
    let _ = ADMITTED.try_with(|admission| admission.login.take());
}

/// A connection within the limits
pub(crate) struct Admission {
    _connection: OpenConnection,
    /// Held until the client has logged in
    login: RefCell<Option<OwnedSemaphorePermit>>,
}

impl Admission {
    /// Serves the connection, which counts towards the limits until `serve` is done
    ///
    /// Not an async function, which would take the memory of `serve` twice.
    pub fn serve<F: Future<Output = ()>>(self, serve: F) -> impl Future<Output = ()> {
        ADMITTED.scope(self, serve)
    }
}

/// Accepts the connections of one listener
pub(crate) struct Acceptor {
    listener: TcpListener,
    connections: Arc<Connections>,
    logins: Arc<Semaphore>,
    /// What connects, for the log
    clients: &'static str,
    warned: Mutex<Option<Instant>>,
}

impl Acceptor {
    pub fn new(
        listener: TcpListener,
        connections: &Arc<Connections>,
        clients: &'static str,
    ) -> Self {
        Acceptor {
            listener,
            connections: connections.clone(),
            logins: Arc::new(Semaphore::new(MAX_LOGINS)),
            clients,
            warned: Mutex::new(None),
        }
    }

    /// The next connection, without an [Admission] if there are too many. Can
    /// be cancelled without losing a connection.
    pub async fn accept(&self) -> (TcpStream, SocketAddr, Option<Admission>) {
        loop {
            let Ok(login) = self.logins.clone().acquire_owned().await else {
                // The semaphore is never closed
                return std::future::pending().await;
            };
            let (stream, peer) = match self.listener.accept().await {
                Ok(accepted) => accepted,
                // Typically running out of file descriptors: keep serving the
                // existing clients and retry shortly instead of exiting.
                Err(e) => {
                    self.warn(format_args!(
                        "Failed to accept a connection of {} client: {e}",
                        self.clients
                    ));
                    tokio::time::sleep(RETRY_ACCEPT).await;
                    continue;
                }
            };
            if let Err(e) = stream.set_nodelay(true) {
                debug!("Cannot set TCP_NODELAY for {peer}: {e}");
            }
            let admission = self.connections.open().map(|connection| Admission {
                _connection: connection,
                login: RefCell::new(Some(login)),
            });
            if admission.is_none() {
                self.warn(format_args!(
                    "Refusing {} client {peer}: {} clients are connected, as many as allowed (max_connections)",
                    self.clients, self.connections.max
                ));
            }
            return (stream, peer, admission);
        }
    }

    /// Logs a warning, unless there was one a short while ago
    fn warn(&self, message: std::fmt::Arguments) {
        let mut warned = self.warned.lock().unwrap();
        if warned.is_none_or(|at| at.elapsed() >= WARN_INTERVAL) {
            warn!("{message}");
            *warned = Some(Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::timeout;

    const SOON: Duration = Duration::from_millis(200);

    async fn acceptor(max: usize) -> (Acceptor, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let acceptor = Acceptor::new(listener, &Connections::new(Some(max)), "a test");
        (acceptor, address)
    }

    #[tokio::test]
    async fn connections_above_the_limit_are_refused_until_one_closes() {
        let (acceptor, address) = acceptor(2).await;
        let mut clients = Vec::new();
        let mut admissions = Vec::new();
        for admitted in [true, true, false, false] {
            clients.push(TcpStream::connect(address).await.unwrap());
            let (_, _, admission) = acceptor.accept().await;
            assert_eq!(admission.is_some(), admitted);
            admissions.extend(admission);
        }
        admissions.pop();
        clients.push(TcpStream::connect(address).await.unwrap());
        assert!(acceptor.accept().await.2.is_some());
    }

    #[tokio::test]
    async fn clients_wait_while_too_many_have_not_logged_in() {
        let (acceptor, address) = acceptor(10_000).await;
        let mut clients = Vec::new();
        let mut admissions = Vec::new();
        for _ in 0..MAX_LOGINS {
            clients.push(TcpStream::connect(address).await.unwrap());
            admissions.extend(acceptor.accept().await.2);
        }
        let waiting = TcpStream::connect(address).await.unwrap();
        assert!(timeout(SOON, acceptor.accept()).await.is_err());

        // One logs in and stays connected
        let (stay, stayed) = tokio::sync::oneshot::channel::<()>();
        let connected = tokio::spawn(admissions.pop().unwrap().serve(async {
            logged_in();
            let _ = stayed.await;
        }));
        let (_, peer, admission) = timeout(SOON, acceptor.accept()).await.unwrap();
        assert_eq!(peer, waiting.local_addr().unwrap());
        assert!(admission.is_some());

        let _also_waiting = TcpStream::connect(address).await.unwrap();
        assert!(timeout(SOON, acceptor.accept()).await.is_err());
        // One closes without having logged in
        admissions.pop().unwrap().serve(async {}).await;
        timeout(SOON, acceptor.accept()).await.unwrap();
        stay.send(()).unwrap();
        connected.await.unwrap();
    }

    #[test]
    fn the_default_leaves_file_descriptors_for_the_broker() {
        let max = default_max();
        assert!(max > 0 && max <= 65_536 - 1024, "{max}");
    }
}
