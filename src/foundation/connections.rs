use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::serve::Listener;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// A listener the server accepts connections from, such as a TCP or Unix domain socket.
pub(super) trait Transport: Listener {
    /// Where the server answers, as the console shows it.
    fn location(&self) -> io::Result<String>;

    /// Tune a connection the listener just accepted.
    fn accepted(stream: &Self::Io);

    /// The peer's address, as requests see it.
    fn peer(address: Self::Addr) -> SocketAddr;
}

impl Transport for TcpListener {
    fn location(&self) -> io::Result<String> {
        Ok(format!("http://{}", self.local_addr()?))
    }

    fn accepted(stream: &TcpStream) {
        // Send each response chunk as soon as it's written, rather than wait to fill a packet...
        let _ = stream.set_nodelay(true);
    }

    fn peer(address: SocketAddr) -> SocketAddr {
        address
    }
}

/// A listener that accepts a connection only while fewer than its limit are open.
///
/// Connections past the limit wait in the operating system's accept queue, where they cost the
/// process no memory, until an open connection closes.
pub(super) struct LimitedListener<L> {
    listener: L,
    open: Option<Arc<Semaphore>>,
}

impl<L: Transport> LimitedListener<L> {
    /// Accept at most `max` connections at once, or any number when `max` is `0`.
    pub(super) fn new(listener: L, max: usize) -> Self {
        Self {
            listener,
            open: (max > 0).then(|| Arc::new(Semaphore::new(max.min(Semaphore::MAX_PERMITS)))),
        }
    }
}

impl<L: Transport> Listener for LimitedListener<L> {
    type Io = Connection<L::Io>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Connection<L::Io>, SocketAddr) {
        // The semaphore is never closed, so acquiring only waits...
        let permit = match &self.open {
            Some(open) => Arc::clone(open).acquire_owned().await.ok(),
            None => None,
        };
        let (stream, address) = Listener::accept(&mut self.listener).await;
        L::accepted(&stream);

        (
            Connection {
                stream,
                _permit: permit,
            },
            L::peer(address),
        )
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr().map(L::peer)
    }
}

/// An accepted connection, which frees its place under the limit when hyper drops it, including
/// after an upgrade or a streamed response.
pub(super) struct Connection<S> {
    stream: S,
    _permit: Option<OwnedSemaphorePermit>,
}

impl<S: AsyncRead + Unpin> AsyncRead for Connection<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Connection<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

#[cfg(unix)]
pub(super) use unix::UnixSocket;

#[cfg(unix)]
mod unix {
    use std::io;
    use std::net::{Ipv4Addr, SocketAddr};
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, PermissionsExt as _};
    use std::path::{Path, PathBuf};

    use axum::serve::Listener;
    use tokio::net::{UnixListener, UnixStream};

    use super::Transport;
    use crate::config::server::SocketMode;

    /// A Unix domain socket, whose file the server removes when it stops listening.
    pub(in crate::foundation) struct UnixSocket {
        listener: UnixListener,
        path: PathBuf,
        file: (u64, u64),
    }

    impl UnixSocket {
        /// Listen on the socket at `path`, replacing a socket left behind by a server that stopped,
        /// and give it `mode`'s permissions, if any.
        ///
        /// Fails, without removing anything, when another server listens on the socket or when
        /// something other than a socket is at `path`.
        pub(in crate::foundation) fn bind(path: impl AsRef<Path>, mode: Option<SocketMode>) -> io::Result<Self> {
            let path = path.as_ref();
            remove_stale_socket(path)?;
            let listener = UnixListener::bind(path)?;
            let metadata = std::fs::symlink_metadata(path)?;
            let socket = Self {
                listener,
                path: path.to_owned(),
                file: (metadata.dev(), metadata.ino()),
            };

            if let Some(mode) = mode {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode.bits()))?;
            }

            Ok(socket)
        }
    }

    fn remove_stale_socket(path: &Path) -> io::Result<()> {
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };

        if !metadata.file_type().is_socket() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("`{}` already exists and isn't a socket", path.display()),
            ));
        }

        match std::os::unix::net::UnixStream::connect(path) {
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("another server is already listening on `{}`", path.display()),
            )),
            Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => std::fs::remove_file(path),
            Err(error) => Err(error),
        }
    }

    impl Drop for UnixSocket {
        fn drop(&mut self) {
            // A server started in this one's place may already listen on a new socket at the path...
            let ours = std::fs::symlink_metadata(&self.path)
                .is_ok_and(|metadata| (metadata.dev(), metadata.ino()) == self.file);
            if ours {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }

    impl Listener for UnixSocket {
        type Io = UnixStream;
        type Addr = tokio::net::unix::SocketAddr;

        async fn accept(&mut self) -> (UnixStream, Self::Addr) {
            Listener::accept(&mut self.listener).await
        }

        fn local_addr(&self) -> io::Result<Self::Addr> {
            Listener::local_addr(&self.listener)
        }
    }

    impl Transport for UnixSocket {
        fn location(&self) -> io::Result<String> {
            Ok(format!("unix:{}", self.path.display()))
        }

        fn accepted(_stream: &UnixStream) {}

        /// Only processes on the same machine can reach a Unix domain socket, so its peers are
        /// loopback clients, as they'd be for a proxy forwarding to `127.0.0.1`.
        fn peer(_address: Self::Addr) -> SocketAddr {
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn accepted_connections_have_nodelay_set() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut listener = LimitedListener::new(listener, 0);

        let _client = TcpStream::connect(address).await.unwrap();
        let (connection, _) = Listener::accept(&mut listener).await;

        assert!(connection.stream.nodelay().unwrap());
    }

    #[cfg(unix)]
    mod unix {
        use std::io;
        use std::path::PathBuf;

        use super::super::UnixSocket;
        use super::*;

        /// A socket path in `/tmp`, since macOS's temporary directory is too long for a socket path...
        struct SocketPath(PathBuf);

        impl SocketPath {
            fn new() -> Self {
                Self(PathBuf::from(format!("/tmp/laravel-{}.sock", crate::str::uuid7())))
            }
        }

        impl Drop for SocketPath {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }

        #[tokio::test]
        async fn unix_peers_are_seen_as_loopback_clients() {
            let path = SocketPath::new();
            let mut listener = LimitedListener::new(UnixSocket::bind(&path.0, None).unwrap(), 0);

            let _client = tokio::net::UnixStream::connect(&path.0).await.unwrap();
            let (_, peer) = Listener::accept(&mut listener).await;

            assert_eq!(peer, SocketAddr::from(([127, 0, 0, 1], 0)));
        }

        #[tokio::test]
        async fn a_socket_left_behind_by_a_stopped_server_is_replaced() {
            let path = SocketPath::new();
            drop(std::os::unix::net::UnixListener::bind(&path.0).unwrap());
            assert!(path.0.exists(), "a dropped listener leaves its socket behind");

            let socket = UnixSocket::bind(&path.0, None).unwrap();

            tokio::net::UnixStream::connect(&path.0).await.unwrap();
            drop(socket);
        }

        #[tokio::test]
        async fn a_socket_another_server_listens_on_is_left_alone() {
            let path = SocketPath::new();
            let other = std::os::unix::net::UnixListener::bind(&path.0).unwrap();

            let error = UnixSocket::bind(&path.0, None).err().unwrap();

            assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
            assert!(error.to_string().contains("another server"), "{error}");
            std::os::unix::net::UnixStream::connect(&path.0).unwrap();
            drop(other);
        }

        #[tokio::test]
        async fn a_file_that_isnt_a_socket_is_left_alone() {
            let path = SocketPath::new();
            std::fs::write(&path.0, "keep me").unwrap();

            let error = UnixSocket::bind(&path.0, None).err().unwrap();

            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(std::fs::read_to_string(&path.0).unwrap(), "keep me");
        }

        #[tokio::test]
        async fn the_socket_is_given_the_configured_permissions() {
            use std::os::unix::fs::PermissionsExt as _;

            for bits in [0o600, 0o660, 0o666] {
                let path = SocketPath::new();
                let mode = format!("{bits:o}").parse().unwrap();
                let socket = UnixSocket::bind(&path.0, Some(mode)).unwrap();

                let permissions = std::fs::metadata(&path.0).unwrap().permissions();
                assert_eq!(permissions.mode() & 0o777, bits);
                drop(socket);
            }
        }

        #[tokio::test]
        async fn a_path_too_long_for_a_socket_is_reported() {
            let path = format!("/tmp/{}.sock", "a".repeat(120));

            let error = UnixSocket::bind(&path, None).err().unwrap();

            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{error}");
        }

        #[tokio::test]
        async fn a_missing_directory_is_reported_without_creating_it() {
            let directory = PathBuf::from(format!("/tmp/laravel-{}", crate::str::uuid7()));

            let error = UnixSocket::bind(directory.join("server.sock"), None).err().unwrap();

            assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
            assert!(!directory.exists());
        }

        #[tokio::test]
        async fn the_socket_is_removed_when_the_server_stops_listening() {
            let path = SocketPath::new();
            let socket = UnixSocket::bind(&path.0, None).unwrap();
            assert!(path.0.exists());

            drop(socket);

            assert!(!path.0.exists());
        }

        #[tokio::test]
        async fn a_socket_a_newer_server_created_at_the_path_is_left_alone() {
            let path = SocketPath::new();
            let old = UnixSocket::bind(&path.0, None).unwrap();
            std::fs::remove_file(&path.0).unwrap();
            let new = UnixSocket::bind(&path.0, None).unwrap();

            drop(old);

            tokio::net::UnixStream::connect(&path.0).await.unwrap();
            drop(new);
        }
    }
}
