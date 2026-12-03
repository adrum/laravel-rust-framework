use std::sync::LazyLock;

use md5::{Digest, Md5};
use serde::Serialize;

use crate::config::broadcasting::Reverb;
use crate::crypt::hmac;
use crate::http::client::{self, Client};

static CLIENT: LazyLock<Client> = LazyLock::new(Client::for_provider);

/// The client for the connection: one shared client over TCP, or one per socket, since a client's
/// connections all go to the socket it was built for.
fn client(settings: &Reverb) -> Client {
    match &settings.socket {
        None => CLIENT.clone(),
        #[cfg(unix)]
        Some(socket) => socket_client(socket),
        #[cfg(not(unix))]
        Some(_) => CLIENT.clone(),
    }
}

#[cfg(unix)]
fn socket_client(socket: &std::path::Path) -> Client {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::Mutex;

    static CLIENTS: LazyLock<Mutex<HashMap<PathBuf, Client>>> = LazyLock::new(Mutex::default);

    let mut clients = CLIENTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    clients
        .entry(socket.to_owned())
        .or_insert_with(|| {
            let socket = socket.to_owned();
            Client::for_provider().configure_transport(move |transport| transport.unix_socket(socket.clone()))
        })
        .clone()
}

#[derive(Serialize)]
pub struct Event<'a> {
    #[doc(hidden)]
    pub name: &'a str,
    #[doc(hidden)]
    pub channels: &'a [String],
    #[doc(hidden)]
    pub data: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[doc(hidden)]
    pub socket_id: Option<&'a str>,
}

impl<'a> std::fmt::Debug for Event<'a> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Event").finish_non_exhaustive()
    }
}

pub async fn publish(settings: &Reverb, message: &super::Message) -> crate::Result<()> {
    let path = format!("/apps/{}/events", settings.app_id);
    let endpoint = format!("{}{path}", settings.endpoint.trim_end_matches('/'));

    let client = client(settings);
    for channels in message.channels.chunks(100) {
        let body = serde_json::to_vec(&Event {
            name: &message.name,
            channels,
            data: &message.data,
            socket_id: message.socket.as_deref(),
        })?;
        let query = signed_query(settings, &path, &body, crate::now().timestamp().as_second());
        let response = client
            .post(&endpoint)
            .query(query)
            .body(body, "application/json")
            .timeout(*settings.timeout)
            .send()
            .await
            .map_err(|error| failed(error, "couldn't send the broadcast to Reverb"))?;
        if !response.successful() {
            let reason = format!("Reverb refused the broadcast with HTTP {}", response.status().as_u16());
            return Err(failed(client::Error::Status(Box::new(response)), reason));
        }
    }

    Ok(())
}

/// The error, with the HTTP client's error as its source, which says why without the signed
/// query string and lets a queued broadcast tell a refusal from an outage...
fn failed(error: client::Error, reason: impl std::fmt::Display + Send + Sync + 'static) -> crate::Error {
    use crate::error::ErrorInternals as _;

    crate::Error::wrap(error, reason)
}

pub fn signed_query(settings: &Reverb, path: &str, body: &[u8], timestamp: i64) -> Vec<(&'static str, String)> {
    let mut query = vec![
        ("auth_key", settings.key.clone()),
        ("auth_timestamp", timestamp.to_string()),
        ("auth_version", "1.0".into()),
        ("body_md5", hex::encode(Md5::digest(body))),
    ];
    let canonical = query
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join("&");
    query.push((
        "auth_signature",
        hmac::sign(settings.secret.as_bytes(), [format!("POST\n{path}\n{canonical}")]),
    ));

    query
}
