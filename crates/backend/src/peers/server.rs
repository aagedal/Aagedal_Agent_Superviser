//! The peer API other machines call, over mutual TLS.
//!
//! - `POST /pair/v1/start`, `POST /pair/v1/confirm`: pairing, only while a code is open here.
//! - everything under `/peer/v1/`: only for pinned (paired) certificates, and only what this
//!   machine granted the caller.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use axum::body::Body;
use axum::extract::{Extension, Path, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tower::ServiceExt;

use super::client::{ConfirmRequest, ConfirmResponse, StartRequest, StartResponse};
use super::identity::{Identity, fingerprint, id_from_fingerprint};
use super::{PairRefusal, PairedPeer, PeerInfo, PeerModel, TaskGrant, tls};
use crate::events::AppEvent;
use crate::state::App;

/// Largest request body relayed to the guard (long conversations with images are large).
const MAX_BODY: usize = 64 << 20;

#[derive(Clone)]
pub(crate) struct ServerState {
    pub app: Arc<App>,
    pub http: reqwest::Client,
}

/// Who is on the other end of a connection.
#[derive(Clone)]
pub(crate) struct Conn {
    pub fingerprint: String,
    #[allow(dead_code)]
    pub remote: SocketAddr,
}

pub(crate) fn error(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

pub async fn start(
    app: Arc<App>,
    identity: Arc<Identity>,
    port: u16,
) -> anyhow::Result<(u16, tokio::sync::oneshot::Sender<()>, tokio::task::JoinHandle<()>)> {
    let listener = TcpListener::bind(("0.0.0.0", port))
        .await
        .with_context(|| format!("port {port} is in use; choose another in Settings → Machines"))?;
    let port = listener.local_addr()?.port();
    let acceptor = TlsAcceptor::from(tls::server_config(&identity)?);
    let http = reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(5))
        .read_timeout(Duration::from_secs(600))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let router = router(ServerState { app, http });
    let (tx, mut rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut rx => break,
                accepted = listener.accept() => {
                    let Ok((tcp, remote)) = accepted else { continue };
                    let acceptor = acceptor.clone();
                    let router = router.clone();
                    tokio::spawn(async move {
                        let Ok(Ok(stream)) = tokio::time::timeout(Duration::from_secs(10), acceptor.accept(tcp)).await else {
                            return;
                        };
                        let Some(fp) = stream
                            .get_ref()
                            .1
                            .peer_certificates()
                            .and_then(|c| c.first())
                            .map(|c| fingerprint(c.as_ref()))
                        else {
                            return;
                        };
                        let svc = router.layer(Extension(Conn { fingerprint: fp, remote }));
                        let hyper_svc = hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                            svc.clone().oneshot(req)
                        });
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(TokioIo::new(stream), hyper_svc)
                            .await;
                    });
                }
            }
        }
    });
    Ok((port, tx, task))
}

pub(crate) fn router(state: ServerState) -> Router {
    Router::new()
        .route("/pair/v1/start", post(pair_start))
        .route("/pair/v1/confirm", post(pair_confirm))
        .route("/peer/v1/info", get(info))
        .route("/peer/v1/openai/{*rest}", any(openai))
        .merge(crate::peer_tasks::routes())
        .merge(crate::peer_updates::routes())
        .with_state(state)
}

fn refusal(app: &App, r: PairRefusal) -> Response {
    let name = app.peer_display_name();
    match r {
        PairRefusal::NoCode => error(
            StatusCode::FORBIDDEN,
            format!("No pairing code is open on {name}. Choose Pair a machine there, then try again."),
        ),
        PairRefusal::WrongCode => error(
            StatusCode::FORBIDDEN,
            "The code didn't match. Check the code on the other machine and try again.",
        ),
        PairRefusal::Rejected => error(StatusCode::BAD_REQUEST, "Pairing failed; start again with a new code."),
        PairRefusal::Unavailable => error(StatusCode::SERVICE_UNAVAILABLE, "Pairing isn't available right now."),
    }
}

async fn pair_start(
    State(st): State<ServerState>,
    Extension(conn): Extension<Conn>,
    Json(req): Json<StartRequest>,
) -> Response {
    if req.id != id_from_fingerprint(&conn.fingerprint) {
        return error(StatusCode::BAD_REQUEST, "id doesn't match the certificate");
    }
    let Ok(msg) = B64.decode(&req.msg) else {
        return error(StatusCode::BAD_REQUEST, "bad pairing message");
    };
    let own_id = match st.app.peers.identity() {
        Ok(i) => i.id(),
        Err(_) => return refusal(&st.app, PairRefusal::Unavailable),
    };
    let result = st.app.peers.begin_pair(&conn.fingerprint, &req.id, &req.name, &msg);
    st.app.bus.emit(AppEvent::Peers);
    match result {
        Ok((session, reply)) => Json(StartResponse {
            id: own_id,
            name: st.app.peer_display_name(),
            msg: B64.encode(reply),
            session,
        })
        .into_response(),
        Err(r) => refusal(&st.app, r),
    }
}

async fn pair_confirm(
    State(st): State<ServerState>,
    Extension(conn): Extension<Conn>,
    Json(req): Json<ConfirmRequest>,
) -> Response {
    let Ok(tag) = B64.decode(&req.tag) else {
        return error(StatusCode::BAD_REQUEST, "bad pairing tag");
    };
    let result = st.app.peers.confirm_pair(&req.session, &conn.fingerprint, &tag);
    match result {
        Ok((peer, reply)) => {
            tracing::info!("machines: paired with {} ({})", peer.name, peer.id);
            st.app.peers_changed().await;
            Json(ConfirmResponse { tag: B64.encode(reply) }).into_response()
        }
        Err(r) => {
            st.app.bus.emit(AppEvent::Peers);
            refusal(&st.app, r)
        }
    }
}

/// The paired machine on the other end of `conn`, or a 403 (503 while Machines is off) response.
pub(crate) fn paired(app: &App, conn: &Conn) -> Result<PairedPeer, Response> {
    // Connections accepted before Machines was turned off outlive the accept loop.
    if !app.peers.is_running() {
        return Err(error(StatusCode::SERVICE_UNAVAILABLE, "Machines is turned off on this machine."));
    }
    app.peers.peer_by_fingerprint(&conn.fingerprint).ok_or_else(|| {
        error(
            StatusCode::FORBIDDEN,
            format!("This machine isn't paired with {}.", app.peer_display_name()),
        )
    })
}

pub(crate) fn info_for(app: &App, peer: &PairedPeer) -> PeerInfo {
    let mut models = Vec::new();
    if peer.grants.models {
        for (m, ctx) in app.loaded_models() {
            models.push(PeerModel {
                id: m.id.clone(),
                alias: m.alias.clone(),
                name: m.model.name.clone(),
                context: ctx,
                loaded: true,
                installed: serde_json::to_value(&m).ok(),
            });
        }
        if peer.grants.load_models {
            for m in app.installed() {
                if models.iter().any(|x| x.id == m.id) {
                    continue;
                }
                let Some(fit) = app.fit(&m.model) else { continue };
                models.push(PeerModel {
                    id: m.id.clone(),
                    alias: m.alias.clone(),
                    name: m.model.name.clone(),
                    context: fit.context,
                    loaded: false,
                    installed: serde_json::to_value(&m).ok(),
                });
            }
        }
    }
    let (has_loaded_model, has_installed_model, tasks_running) = crate::peer_tasks::load_info(app);
    let projects = if peer.grants.tasks == TaskGrant::Off { Vec::new() } else { app.peer_projects() };
    PeerInfo {
        protocol: super::PROTOCOL,
        id: app.peers.identity().map(|i| i.id()).unwrap_or_default(),
        name: app.peer_display_name(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        grants: peer.grants.clone(),
        total_memory: app.hardware.total_memory,
        busy_calls: app.active_call_count(),
        has_loaded_model,
        has_installed_model,
        tasks_running,
        models,
        projects,
        update: Some(app.update_info()),
    }
}

async fn info(State(st): State<ServerState>, Extension(conn): Extension<Conn>) -> Response {
    match paired(&st.app, &conn) {
        Ok(peer) => Json(info_for(&st.app, &peer)).into_response(),
        Err(r) => r,
    }
}

/// Model endpoints a paired machine may call (the guard enforces the same list for relay keys).
pub(crate) fn relay_path_allowed(method: &Method, path: &str) -> bool {
    match *method {
        Method::GET => path == "/v1/models",
        Method::POST => matches!(
            path,
            "/v1/chat/completions" | "/v1/completions" | "/v1/messages" | "/v1/messages/count_tokens" | "/v1/responses"
        ),
        _ => false,
    }
}

async fn openai(
    State(st): State<ServerState>,
    Extension(conn): Extension<Conn>,
    Path(rest): Path<String>,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let app = &st.app;
    let peer = match paired(app, &conn) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let name = app.peer_display_name();
    if !peer.grants.models {
        return error(StatusCode::FORBIDDEN, format!("{name} doesn't share its models with this machine."));
    }
    let path = format!("/{}", rest.trim_start_matches('/'));
    if !relay_path_allowed(&method, &path) {
        return error(StatusCode::NOT_FOUND, "not a model endpoint");
    }
    let Some(guard_addr) = app.guard.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|g| g.addr) else {
        return error(StatusCode::SERVICE_UNAVAILABLE, format!("Agent Superviser's server isn't running on {name}."));
    };
    let bytes = match axum::body::to_bytes(body, MAX_BODY).await {
        Ok(b) => b,
        Err(_) => return error(StatusCode::PAYLOAD_TOO_LARGE, "request too large"),
    };
    if method == Method::POST {
        let model = serde_json::from_slice::<Value>(&bytes)
            .ok()
            .and_then(|v| v.get("model").and_then(Value::as_str).map(str::to_string));
        let Some(model) = model else {
            return error(StatusCode::BAD_REQUEST, "name a model");
        };
        let loaded = app.loaded_models().iter().any(|(m, _)| m.alias == model || m.id == model);
        if !loaded && !peer.grants.load_models {
            return error(StatusCode::CONFLICT, format!("{model} isn't loaded on {name}."));
        }
    }
    let mut req = st
        .http
        .request(method.clone(), format!("http://{guard_addr}{path}"))
        .bearer_auth(app.peers.relay_key(&peer.id))
        .body(bytes);
    for h in [header::CONTENT_TYPE, header::ACCEPT] {
        if let Some(v) = headers.get(&h) {
            req = req.header(h, v);
        }
    }
    if let Some(v) = headers.get("anthropic-version") {
        req = req.header("anthropic-version", v);
    }
    relay_response(req.send().await)
}

/// Streams a relayed upstream response back unchanged (status, content type, body).
pub(crate) fn relay_response(result: reqwest::Result<reqwest::Response>) -> Response {
    let resp = match result {
        Ok(r) => r,
        Err(e) => return error(StatusCode::BAD_GATEWAY, format!("model server unreachable: {e}")),
    };
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let content_type = resp.headers().get(reqwest::header::CONTENT_TYPE).cloned();
    let mut out = Response::new(Body::from_stream(resp.bytes_stream()));
    *out.status_mut() = status;
    if let Some(ct) = content_type
        && let Ok(v) = header::HeaderValue::from_bytes(ct.as_bytes())
    {
        out.headers_mut().insert(header::CONTENT_TYPE, v);
    }
    out.headers_mut().insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-cache"));
    out
}
