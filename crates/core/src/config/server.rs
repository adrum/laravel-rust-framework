//! The `server` configuration section.

use std::num::NonZeroU16;
use std::path::PathBuf;

use super::{Env, Section};
use crate::time::ExactDuration;

/// The address the server listens on, its request limits, and how it shuts down.
///
/// [`Server::from_env`] reads the section from the environment. On
/// [Laravel Cloud](https://cloud.laravel.com), whose pods are IPv6-only, the server listens on
/// `::` and on the port in Cloud's `PORT` variable, unless `SERVER_HOST` or `SERVER_PORT` is
/// set.
#[derive(Debug, Clone, PartialEq, Eq, Section)]
pub struct Server {
    /// The address to listen on, read from `SERVER_HOST`. Set it to `0.0.0.0` to listen on every
    /// interface, as a container needs. On Laravel Cloud, the default is `::`.
    #[env(with = host_from_env, default = "127.0.0.1")]
    pub host: String,
    /// The port to listen on, read from `SERVER_PORT`. On Laravel Cloud, the default is the
    /// value of `PORT`.
    #[env(with = port_from_env, default = 8000)]
    pub port: u16,
    /// A Unix domain socket to listen on instead of `host` and `port`, read from
    /// `SERVER_SOCKET`, such as `/run/example-app/server.sock`. A web server on the same machine,
    /// such as nginx, forwards requests to it. Unix-like systems only.
    #[env("SERVER_SOCKET")]
    pub socket: Option<PathBuf>,
    /// The permissions of the Unix domain socket, in octal, read from `SERVER_SOCKET_MODE`, such
    /// as `660` to let the socket's group connect. A web server running as another user needs
    /// permission to write to the socket. Unset, the socket's permissions follow the process's
    /// umask.
    #[env("SERVER_SOCKET_MODE")]
    pub socket_mode: Option<SocketMode>,
    /// How long requests in progress may take to finish after the server receives a signal to
    /// stop. Keep it under your platform's own limit, such as Kubernetes' 30-second grace period.
    #[env("SERVER_SHUTDOWN_TIMEOUT", seconds, default = 20)]
    pub shutdown_timeout: ExactDuration,
    /// How many connections the server holds open at once, or `0` for no limit. Past the limit,
    /// new connections wait to be accepted until an open one closes. A connection serves one
    /// request at a time, so the limit also caps how many requests run at once, and the memory
    /// they use.
    #[env("SERVER_MAX_CONNECTIONS", default = 8192)]
    pub max_connections: usize,
    /// How many files one request may upload. The body limit caps the total size of the files
    /// but not their number, and the server writes each upload to a temporary file. A request
    /// with more files fails with a `413` response.
    #[env("SERVER_MAX_FILE_UPLOADS", default = 20)]
    pub max_file_uploads: usize,
    /// How many fields, not counting files, one URL-encoded or multipart form may send. A request
    /// with more fields fails with a `413` response.
    #[env("SERVER_MAX_INPUT_VARS", default = 1000)]
    pub max_input_vars: usize,
}

/// Permission bits for a Unix domain socket, written in octal, such as `660` or `0o660`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SocketMode(u32);

impl SocketMode {
    /// The permission bits, such as `0o660`.
    #[must_use]
    pub const fn bits(self) -> u32 {
        self.0
    }
}

impl std::str::FromStr for SocketMode {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let digits = text.trim().trim_start_matches("0o");
        u32::from_str_radix(digits, 8)
            .ok()
            .filter(|bits| *bits <= 0o777)
            .map(Self)
            .ok_or_else(|| "expected octal permissions such as `660`".to_owned())
    }
}

fn host_from_env(env: &Env) -> Option<String> {
    env.get("SERVER_HOST")
        .or_else(|| is_laravel_cloud(env).then(|| "::".to_owned()))
}

fn port_from_env(env: &Env) -> Option<u16> {
    if !is_laravel_cloud(env) || env.get::<String>("SERVER_PORT").is_some() {
        return env.get("SERVER_PORT");
    }

    // An invalid `PORT` is Cloud's to set, not the application's, so it keeps the default...
    env.get::<String>("PORT")?
        .parse::<NonZeroU16>()
        .ok()
        .map(NonZeroU16::get)
}

fn is_laravel_cloud(env: &Env) -> bool {
    env.get("LARAVEL_CLOUD").unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    fn server(vars: &[(&str, &str)]) -> (Server, Env) {
        let env = Env::from_iter(vars.iter().copied());

        (Server::from_env(&env), env)
    }

    #[rstest]
    #[case::cloud_with_port(&[("LARAVEL_CLOUD", "1"), ("PORT", "8080")], "::", 8080)]
    #[case::cloud_without_port(&[("LARAVEL_CLOUD", "1")], "::", 8000)]
    #[case::cloud_with_invalid_port(&[("LARAVEL_CLOUD", "true"), ("PORT", "http")], "::", 8000)]
    #[case::cloud_with_port_zero(&[("LARAVEL_CLOUD", "1"), ("PORT", "0")], "::", 8000)]
    #[case::cloud_with_explicit_host(
        &[("LARAVEL_CLOUD", "1"), ("PORT", "8080"), ("SERVER_HOST", "0.0.0.0")],
        "0.0.0.0",
        8080
    )]
    #[case::cloud_with_explicit_port(
        &[("LARAVEL_CLOUD", "1"), ("PORT", "8080"), ("SERVER_PORT", "9000")],
        "::",
        9000
    )]
    #[case::cloud_with_both_explicit(
        &[("LARAVEL_CLOUD", "1"), ("PORT", "8080"), ("SERVER_HOST", "127.0.0.1"), ("SERVER_PORT", "9000")],
        "127.0.0.1",
        9000
    )]
    #[case::cloud_switched_off(&[("LARAVEL_CLOUD", "0"), ("PORT", "8080")], "127.0.0.1", 8000)]
    #[case::not_cloud(&[("PORT", "8080")], "127.0.0.1", 8000)]
    #[case::not_cloud_with_explicit(&[("SERVER_HOST", "0.0.0.0"), ("SERVER_PORT", "9000")], "0.0.0.0", 9000)]
    fn laravel_cloud_defaults_to_its_host_and_port(
        #[case] vars: &[(&str, &str)],
        #[case] host: &str,
        #[case] port: u16,
    ) {
        let (server, env) = server(vars);

        assert_eq!((server.host.as_str(), server.port), (host, port));
        assert!(env.validate().is_ok());
    }

    #[rstest]
    #[case::unset(&[], None)]
    #[case::set(&[("SERVER_SOCKET", "/run/app/server.sock")], Some("/run/app/server.sock"))]
    #[case::set_on_cloud(&[("LARAVEL_CLOUD", "1"), ("SERVER_SOCKET", "/tmp/app.sock")], Some("/tmp/app.sock"))]
    fn the_socket_is_read_from_the_environment(#[case] vars: &[(&str, &str)], #[case] socket: Option<&str>) {
        let (server, env) = server(vars);

        assert_eq!(server.socket, socket.map(PathBuf::from));
        assert!(env.validate().is_ok());
    }

    #[rstest]
    #[case("660", 0o660)]
    #[case("0660", 0o660)]
    #[case("0o666", 0o666)]
    #[case("777", 0o777)]
    fn socket_modes_are_read_in_octal(#[case] text: &str, #[case] bits: u32) {
        let (server, env) = server(&[("SERVER_SOCKET_MODE", text)]);

        assert_eq!(server.socket_mode.map(SocketMode::bits), Some(bits));
        assert!(env.validate().is_ok());
    }

    #[rstest]
    #[case("rw-rw----")]
    #[case("1777")]
    #[case("680")]
    fn invalid_socket_modes_are_reported(#[case] text: &str) {
        let (server, env) = server(&[("SERVER_SOCKET_MODE", text)]);

        assert_eq!(server.socket_mode, None);
        assert!(env.validate().is_err());
    }

    #[test]
    fn an_invalid_server_port_on_cloud_is_still_reported() {
        let (server, env) = server(&[("LARAVEL_CLOUD", "1"), ("PORT", "8080"), ("SERVER_PORT", "eighty")]);

        assert_eq!(server.port, 8000);
        assert!(env.validate().is_err());
    }
}
