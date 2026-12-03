//! Listening on a Unix domain socket, whose file the server replaces when it's stale and removes
//! when it stops.

use std::io;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use axum::serve::Listener;
use tokio::net::{UnixListener, UnixStream};

use crate::config::reverb::SocketMode;

/// A Unix domain socket, whose file the server removes when it stops listening.
pub(super) struct UnixSocket {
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
    pub(super) fn bind(path: impl AsRef<Path>, mode: Option<SocketMode>) -> io::Result<Self> {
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
        let ours =
            std::fs::symlink_metadata(&self.path).is_ok_and(|metadata| (metadata.dev(), metadata.ino()) == self.file);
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A socket path in `/tmp`, since macOS's temporary directory is too long for a socket path...
    struct SocketPath(PathBuf);

    impl SocketPath {
        fn new() -> Self {
            Self(PathBuf::from(format!("/tmp/reverb-{}.sock", crate::str::uuid7())))
        }
    }

    impl Drop for SocketPath {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[tokio::test]
    async fn a_socket_left_behind_by_a_stopped_server_is_replaced() {
        let path = SocketPath::new();
        drop(std::os::unix::net::UnixListener::bind(&path.0).unwrap());

        let socket = UnixSocket::bind(&path.0, None).unwrap();

        UnixStream::connect(&path.0).await.unwrap();
        drop(socket);
    }

    #[tokio::test]
    async fn a_socket_another_server_listens_on_is_left_alone() {
        let path = SocketPath::new();
        let other = std::os::unix::net::UnixListener::bind(&path.0).unwrap();

        let error = UnixSocket::bind(&path.0, None).err().unwrap();

        assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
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
        let path = SocketPath::new();
        let socket = UnixSocket::bind(&path.0, Some("660".parse().unwrap())).unwrap();

        let permissions = std::fs::metadata(&path.0).unwrap().permissions();

        assert_eq!(permissions.mode() & 0o777, 0o660);
        drop(socket);
    }

    #[tokio::test]
    async fn the_socket_is_removed_when_the_server_stops_listening() {
        let path = SocketPath::new();
        let socket = UnixSocket::bind(&path.0, None).unwrap();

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

        UnixStream::connect(&path.0).await.unwrap();
        drop(new);
    }
}
