use crate::console::ConsoleInternals as _;

use super::{Listening, Log, TLS_ON_SOCKET, serve};
use crate::config::reverb::Reverb;
use crate::console::{Commands, Console, clap, trap_stop};

pub fn register(commands: &mut Commands) {
    commands.add::<Start>();
}

/// Start the Reverb server.
#[derive(clap::Parser)]
#[command(name = "reverb:start")]
struct Start {
    /// The address to listen on, instead of the Reverb configuration's.
    #[arg(long, value_name = "ADDRESS")]
    host: Option<String>,
    /// The port to listen on, instead of the Reverb configuration's.
    #[arg(long, value_name = "PORT")]
    port: Option<u16>,
    /// The Unix domain socket to listen on, instead of a host and port.
    #[arg(long, value_name = "SOCKET", conflicts_with_all = ["host", "port"])]
    socket: Option<std::path::PathBuf>,
    /// A path to prefix every route with, instead of the Reverb configuration's.
    #[arg(long, value_name = "PATH")]
    path: Option<String>,
    /// Show each connection, subscription, and message.
    #[arg(long)]
    debug: bool,
}

impl Start {
    /// Apply the command line's options over the configuration's. A host or port given on the
    /// command line listens on TCP, even when the configuration names a socket.
    fn configure(&self, settings: &mut Reverb) {
        if let Some(host) = &self.host {
            settings.host.clone_from(host);
        }
        if let Some(port) = self.port {
            settings.port = port;
        }
        if let Some(path) = &self.path {
            settings.path.clone_from(path);
        }

        if self.socket.is_some() {
            settings.socket.clone_from(&self.socket);
        } else if self.host.is_some() || self.port.is_some() {
            settings.socket = None;
        }
    }
}

#[cfg(unix)]
fn bind_socket(socket: &std::path::Path, settings: &Reverb) -> std::io::Result<Listening> {
    super::socket::UnixSocket::bind(socket, settings.socket_mode).map(Listening::from)
}

#[cfg(not(unix))]
fn bind_socket(_socket: &std::path::Path, _settings: &Reverb) -> std::io::Result<Listening> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "Unix domain sockets are only supported on Unix-like systems",
    ))
}

#[crate::console::command(long_running)]
impl Start {
    async fn handle(self, console: &mut Console) -> crate::Result<u8> {
        use crate::ErrorContext as _;

        if console.is_captured() {
            console.error("the `reverb:start` command requires the application's binary");
            return Ok(1);
        }

        let mut settings = crate::config().reverb.clone();
        self.configure(&mut settings);
        if settings.apps.is_empty() {
            console.error(
                "no Reverb application is configured; set `REVERB_APP_ID`, `REVERB_APP_KEY`, and `REVERB_APP_SECRET`",
            );
            return Ok(1);
        }
        if settings
            .apps
            .iter()
            .any(|app| app.id.is_empty() || app.key.is_empty() || app.secret.is_empty())
        {
            console.error("each Reverb application needs an ID, a key, and a secret");
            return Ok(1);
        }

        if settings.socket.is_some() && settings.tls.is_some() {
            console.error(TLS_ON_SOCKET);
            return Ok(1);
        }

        let tls = settings
            .tls
            .as_ref()
            .map(|tls| super::tls::config(tls, &crate::config().app.base_path))
            .transpose()?;
        #[cfg(unix)]
        raise_open_file_limit();
        let mut stop = trap_stop(console)?;
        let path = match settings.path.trim_matches('/') {
            "" => String::new(),
            path => format!("/{path}"),
        };
        let (listener, location): (Listening, String) = match &settings.socket {
            Some(socket) => {
                let listener = bind_socket(socket, &settings)
                    .with_context(|| format!("failed to listen on `{}`", socket.display()))?;
                let location = match path.as_str() {
                    "" => format!("unix:{}", socket.display()),
                    path => format!("unix:{}` under `{path}", socket.display()),
                };
                (listener, location)
            }
            None => {
                let address = (settings.host.as_str(), settings.port);
                let listener = tokio::net::TcpListener::bind(address)
                    .await
                    .with_context(|| format!("failed to listen on `{}:{}`", settings.host, settings.port))?;
                let scheme = if tls.is_some() { "wss" } else { "ws" };
                let location = format!("{scheme}://{}{path}", listener.local_addr()?);
                (listener.into(), location)
            }
        };
        let (log, mut activities) = if self.debug {
            let (log, activities) = Log::new();
            (log, Some(activities))
        } else {
            (Log::default(), None)
        };

        console.info(format!("Reverb running at `{location}`. Press Ctrl+C to stop."));

        let server = serve(listener, &settings, tls, log, async move {
            let _ = stop.wait_for(|stopped| *stopped).await;
        });
        let mut server = std::pin::pin!(server);
        loop {
            tokio::select! {
                result = &mut server => {
                    result?;
                    break;
                }
                Some(activity) = async { activities.as_mut()?.recv().await } => {
                    if activity.is_failure() {
                        console.warn(activity.to_string());
                    } else {
                        console.info(activity.to_string());
                    }
                }
            }
        }

        Ok(0)
    }
}

/// Raises the process's limit on open files as far as the system allows, since every connection
/// holds one. Systems often start processes with a limit of 1024 or fewer.
#[cfg(unix)]
fn raise_open_file_limit() {
    // SAFETY: both calls only read and write the limit on this stack...
    unsafe {
        let mut limit: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) != 0 {
            return;
        }
        // macOS refuses a limit above `OPEN_MAX`, whatever the hard limit...
        let most = if cfg!(target_os = "macos") {
            limit.rlim_max.min(10_240)
        } else {
            limit.rlim_max
        };
        if limit.rlim_cur < most {
            limit.rlim_cur = most;
            libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn configured(arguments: &[&str], socket: Option<&str>) -> Reverb {
        use clap::Parser as _;

        let start = Start::try_parse_from(std::iter::once("reverb:start").chain(arguments.iter().copied())).unwrap();
        let mut settings = Reverb {
            socket: socket.map(PathBuf::from),
            ..Reverb::default()
        };
        start.configure(&mut settings);

        settings
    }

    #[test]
    fn reverb_listens_on_the_socket_unless_a_host_or_port_is_given() {
        let socket = |settings: Reverb| settings.socket.map(|path| path.display().to_string());

        assert_eq!(
            socket(configured(&[], Some("/run/reverb.sock"))).as_deref(),
            Some("/run/reverb.sock")
        );
        assert_eq!(socket(configured(&[], None)), None);
        assert_eq!(
            socket(configured(&["--socket", "/tmp/cli.sock"], Some("/run/reverb.sock"))).as_deref(),
            Some("/tmp/cli.sock")
        );
        assert_eq!(
            socket(configured(&["--host", "127.0.0.1"], Some("/run/reverb.sock"))),
            None
        );
        assert_eq!(socket(configured(&["--port", "9000"], Some("/run/reverb.sock"))), None);
    }

    #[test]
    fn reverb_refuses_a_socket_with_a_host_or_port() {
        use clap::Parser as _;

        for arguments in [["--host", "0.0.0.0"], ["--port", "9000"]] {
            let error = Start::try_parse_from(
                ["reverb:start", "--socket", "/tmp/reverb.sock"]
                    .into_iter()
                    .chain(arguments),
            )
            .err()
            .unwrap();

            assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
    }
}
