//! Remote ACP v2 transport over WebSocket (`ws://`/`wss://`) and Streamable HTTP/SSE
//! (`http://`/`https://`) backed by `agent-client-protocol-http`.
//!
//! Because `agentpool-rs`'s ACP worker runs on `smol` while `agent-client-protocol-http`
//! relies on `reqwest` / `tokio`, [`RemoteAcpTransport`] drives the inner HTTP/WebSocket
//! [`ConnectionDriver`] on a compact lazily-initialized Tokio runtime and bridges frames
//! through `agent_client_protocol::Channel`.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use agent_client_protocol::{Agent, Channel, Client, ConnectTo, ConnectionDriver, Error as AcpError};
use agent_client_protocol_http::HttpClient;
use anyhow::Context as _;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};

use super::super::profiles::is_remote_acp_url;

static REMOTE_TOKIO_RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

fn remote_tokio_handle() -> &'static tokio::runtime::Handle {
    REMOTE_TOKIO_RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("acp-remote-io")
                .enable_all()
                .build()
                .expect("failed to initialize Tokio runtime for remote ACP transport")
        })
        .handle()
}

/// Returns `true` if `url` specifies a non-root path segment (e.g. `/acp`, `/ws`, `/api/v2/acp`).
///
/// Bare origins like `ws://localhost:8765` or `https://agent.example/` return `false` so
/// [`HttpClient::builder`] appends the ACP default `/acp` path automatically, while explicit
/// custom paths are preserved verbatim via [`HttpClient::builder_with_endpoint`].
pub(crate) fn has_explicit_url_path(url: &str) -> bool {
    let trimmed = url.trim();
    let Some((_, after_scheme)) = trimmed.split_once("://") else {
        return false;
    };
    let before_query = after_scheme
        .split(['?', '#'])
        .next()
        .unwrap_or(after_scheme);
    match before_query.split_once('/') {
        Some((_, path_rest)) => !path_rest.trim_matches('/').is_empty(),
        None => false,
    }
}

/// Build a [`RemoteAcpTransport`] for a `ws://`, `wss://`, `http://`, or `https://` ACP endpoint.
pub(crate) fn build_remote_transport(
    url: &str,
    bearer_token: Option<&str>,
    headers: &BTreeMap<String, String>,
) -> anyhow::Result<RemoteAcpTransport> {
    let trimmed_url = url.trim();
    if !is_remote_acp_url(trimmed_url) {
        anyhow::bail!(
            "Invalid remote ACP URL `{trimmed_url}` (expected ws://, wss://, http://, or https://)"
        );
    }

    let mut header_map = HeaderMap::new();
    let mut has_authorization = false;
    for (name, value) in headers {
        let header_name = HeaderName::from_bytes(name.trim().as_bytes())
            .with_context(|| format!("Invalid HTTP header name `{name}`"))?;
        if header_name == AUTHORIZATION {
            has_authorization = true;
        }
        let mut header_val = HeaderValue::from_str(value.trim())
            .with_context(|| format!("Invalid HTTP header value for `{name}`"))?;
        if header_name == AUTHORIZATION {
            header_val.set_sensitive(true);
        }
        header_map.insert(header_name, header_val);
    }

    if let Some(token) = bearer_token.map(str::trim).filter(|t| !t.is_empty())
        && !has_authorization
    {
        let mut auth_val = HeaderValue::from_str(&format!("Bearer {token}"))
            .context("Invalid bearer token for Authorization header")?;
        auth_val.set_sensitive(true);
        header_map.insert(AUTHORIZATION, auth_val);
    }

    let builder = if has_explicit_url_path(trimmed_url) {
        HttpClient::builder_with_endpoint(trimmed_url)
    } else {
        HttpClient::builder(trimmed_url)
    };

    let client = if header_map.is_empty() {
        builder.build()
    } else {
        builder
            .configure_http(move |http| http.default_headers(header_map))
            .build()
    }
    .with_context(|| format!("Failed to configure remote ACP client for `{trimmed_url}`"))?;

    Ok(RemoteAcpTransport { client })
}

/// Executor-bridged wrapper around [`HttpClient`] that runs its I/O driver on Tokio while
/// exposing a `smol`-compatible [`ConnectTo<Client>`] implementation.
pub(crate) struct RemoteAcpTransport {
    client: HttpClient,
}

struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl ConnectTo<Client> for RemoteAcpTransport {
    async fn connect_to(self, client: impl ConnectTo<Agent>) -> Result<(), AcpError> {
        let (channel, transport) = ConnectTo::<Client>::into_channel_and_future(self);
        let transport = transport.expect("RemoteAcpTransport owns its driver");
        smol::future::race(client.connect_to(channel), transport).await
    }

    fn into_channel_and_future(self) -> (Channel, Option<ConnectionDriver>) {
        let handle = remote_tokio_handle();
        let (channel, inner_driver) = {
            let _guard = handle.enter();
            ConnectTo::<Client>::into_channel_and_future(self.client)
        };
        let Some(inner_driver) = inner_driver else {
            return (channel, None);
        };

        let join_handle = AbortOnDrop(handle.spawn(inner_driver));
        let bridged_driver = ConnectionDriver::new(async move {
            let mut guard = join_handle;
            match (&mut guard.0).await {
                Ok(res) => res,
                Err(join_err) if join_err.is_cancelled() => Ok(()),
                Err(join_err) => Err(AcpError::internal_error()
                    .data(format!("Remote ACP transport task failed: {join_err}"))),
            }
        });
        (channel, Some(bridged_driver))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_explicit_url_paths_vs_bare_origins() {
        assert!(!has_explicit_url_path("ws://localhost:8765"));
        assert!(!has_explicit_url_path("ws://localhost:8765/"));
        assert!(!has_explicit_url_path("https://agent.example?foo=1"));
        assert!(has_explicit_url_path("ws://localhost:8765/acp"));
        assert!(has_explicit_url_path("wss://contexter.example/api/acp"));
        assert!(has_explicit_url_path("http://127.0.0.1:9000/ws?token=x"));
    }

    #[test]
    fn builds_remote_transport_for_ws_and_http_with_bearer_and_headers() {
        let mut headers = BTreeMap::new();
        headers.insert("X-Workspace".into(), "demo".into());

        assert!(build_remote_transport("ws://127.0.0.1:8765", Some("secret"), &headers).is_ok());
        assert!(
            build_remote_transport("https://example.com/custom/acp", None, &headers).is_ok()
        );
        assert!(build_remote_transport("ftp://example.com/acp", None, &BTreeMap::new()).is_err());
        assert!(
            build_remote_transport("not a url", None, &BTreeMap::new()).is_err()
        );
    }
}
