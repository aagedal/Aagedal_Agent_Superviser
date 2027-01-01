//! Loopback endpoint the local guard uses as the "model server" for models on paired machines:
//! `http://127.0.0.1:<port>/peer/<peer id>/v1/...` is forwarded over pinned mutual TLS to that
//! machine's `/peer/v1/openai/v1/...`. The guard sends its per-upstream key, so nothing else on
//! this machine can use the tunnel.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode, header};
use axum::response::Response;
use tokio::net::TcpListener;

use super::Peers;
use super::server::{error, relay_path_allowed, relay_response};

const MAX_BODY: usize = 64 << 20;

pub struct Tunnel {
    pub addr: SocketAddr,
    pub key: String,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
}

#[derive(Clone)]
struct TunnelState {
    peers: Arc<Peers>,
    key: String,
}

impl Tunnel {
    pub async fn start(peers: Arc<Peers>) -> anyhow::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        let key = format!("sk-peer-tunnel-{}", super::random_token());
        let app = Router::new().fallback(forward).with_state(TunnelState { peers, key: key.clone() });
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = rx.await;
                })
                .await;
        });
        Ok(Self { addr, key, shutdown: Some(tx) })
    }

    pub fn stop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

/// `/peer/<id>/v1/chat/completions` → (`<id>`, `/v1/chat/completions`).
fn split(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("/peer/")?;
    let (id, tail) = rest.split_at(rest.find('/')?);
    (!id.is_empty()).then_some((id, tail))
}

async fn forward(State(st): State<TunnelState>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let presented = parts
        .headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    if presented.is_empty() || !constant_eq(presented.as_bytes(), st.key.as_bytes()) {
        return error(StatusCode::UNAUTHORIZED, "wrong key");
    }
    let Some((peer_id, path)) = split(parts.uri.path()) else {
        return error(StatusCode::NOT_FOUND, "unknown machine");
    };
    let path = path.trim_end_matches('/').to_string();
    if !relay_path_allowed(&parts.method, &path) {
        return error(StatusCode::NOT_FOUND, "not a model endpoint");
    }
    let peer_id = peer_id.to_string();
    let Some(peer) = st.peers.paired_peer(&peer_id) else {
        return error(StatusCode::NOT_FOUND, "that machine is no longer paired");
    };
    let (Ok(client), Some(address)) = (st.peers.client(&peer_id), st.peers.address(&peer_id)) else {
        return error(StatusCode::BAD_GATEWAY, format!("{} isn't reachable right now", peer.name));
    };
    let bytes = match axum::body::to_bytes(body, MAX_BODY).await {
        Ok(b) => b,
        Err(_) => return error(StatusCode::PAYLOAD_TOO_LARGE, "request too large"),
    };
    let method = if parts.method == Method::GET { reqwest::Method::GET } else { reqwest::Method::POST };
    let mut req = client.request(method, format!("https://{address}/peer/v1/openai{path}")).body(bytes);
    for h in [header::CONTENT_TYPE, header::ACCEPT] {
        if let Some(v) = parts.headers.get(&h) {
            req = req.header(h.as_str(), v.as_bytes());
        }
    }
    if let Some(v) = parts.headers.get("anthropic-version") {
        req = req.header("anthropic-version", v.as_bytes());
    }
    let result = req.send().await;
    if let Err(e) = &result {
        tracing::warn!("machines: relaying to {} failed: {e}", peer.name);
        return error(StatusCode::BAD_GATEWAY, format!("{} isn't reachable right now", peer.name));
    }
    relay_response(result)
}

fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_peer_paths() {
        assert_eq!(split("/peer/abc123/v1/chat/completions"), Some(("abc123", "/v1/chat/completions")));
        assert_eq!(split("/peer/abc123/v1/models"), Some(("abc123", "/v1/models")));
        assert_eq!(split("/peer//v1/models"), None);
        assert_eq!(split("/v1/models"), None);
        assert_eq!(split("/peer/abc"), None);
    }
}
