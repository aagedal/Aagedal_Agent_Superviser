//! Talking to other machines: pairing (initiator side) and pinned requests to paired ones.

use std::time::Duration;

use anyhow::{Context, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde::{Deserialize, Serialize};

use super::identity::{Identity, fingerprint, id_from_fingerprint};
use super::{PairedPeer, PeerGrants, PeerInfo, pairing, tls};

#[derive(Serialize, Deserialize)]
pub(crate) struct StartRequest {
    pub id: String,
    pub name: String,
    pub msg: String,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct StartResponse {
    pub id: String,
    pub name: String,
    pub msg: String,
    pub session: String,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct ConfirmRequest {
    pub session: String,
    pub tag: String,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct ConfirmResponse {
    pub tag: String,
}

fn base_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(4))
        .read_timeout(Duration::from_secs(600))
        .redirect(reqwest::redirect::Policy::none())
}

/// A client that presents this machine's certificate and accepts only `fingerprint` as the server.
pub fn pinned_client(identity: &Identity, fingerprint: &str) -> anyhow::Result<reqwest::Client> {
    Ok(base_builder()
        .use_preconfigured_tls(tls::client_config(identity, Some(fingerprint.to_string()))?)
        .build()?)
}

fn server_fingerprint(resp: &reqwest::Response) -> anyhow::Result<String> {
    let cert = resp
        .extensions()
        .get::<reqwest::tls::TlsInfo>()
        .and_then(|i| i.peer_certificate())
        .context("the other machine presented no certificate")?;
    Ok(fingerprint(cert))
}

async fn error_text(resp: reqwest::Response) -> String {
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    serde_json::from_str::<serde_json::Value>(&body)
        .ok()
        .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
        .unwrap_or_else(|| format!("{status}"))
}

/// Initiator side of pairing (see [`pairing`]). Returns the paired machine, with no grants yet.
pub async fn pair(identity: &Identity, my_name: &str, address: &str, code: &str) -> anyhow::Result<PairedPeer> {
    let client = base_builder()
        .timeout(Duration::from_secs(20))
        .tls_info(true)
        .use_preconfigured_tls(tls::client_config(identity, None)?)
        .build()?;
    let my_id = identity.id();
    let (state, msg) = pairing::start_initiator(code);
    let resp = client
        .post(format!("https://{address}/pair/v1/start"))
        .json(&StartRequest { id: my_id.clone(), name: my_name.to_string(), msg: B64.encode(msg) })
        .send()
        .await
        .with_context(|| format!("couldn't reach {address}. Is Machines turned on there?"))?;
    let server_fp = server_fingerprint(&resp)?;
    if !resp.status().is_success() {
        bail!("{}", error_text(resp).await);
    }
    let start: StartResponse = resp.json().await.context("unexpected answer from the other machine")?;
    if start.id != id_from_fingerprint(&server_fp) {
        bail!("the other machine's id doesn't match its certificate");
    }
    let key = pairing::finish(state, &B64.decode(&start.msg)?)?;
    let transcript = pairing::transcript(&identity.fingerprint, &server_fp, &my_id, &start.id);
    let tag = pairing::confirm_tag(&key, pairing::Role::Initiator, &transcript);
    let resp = client
        .post(format!("https://{address}/pair/v1/confirm"))
        .json(&ConfirmRequest { session: start.session, tag: B64.encode(tag) })
        .send()
        .await?;
    if server_fingerprint(&resp)? != server_fp {
        bail!("the other machine's certificate changed while pairing");
    }
    if !resp.status().is_success() {
        bail!("{}", error_text(resp).await);
    }
    let confirm: ConfirmResponse = resp.json().await.context("unexpected answer from the other machine")?;
    if !pairing::verify_tag(&key, pairing::Role::Responder, &transcript, &B64.decode(&confirm.tag)?) {
        bail!("couldn't verify the other machine; try again with a new code");
    }
    Ok(PairedPeer {
        id: start.id,
        name: start.name.trim().chars().take(64).collect::<String>(),
        fingerprint: server_fp,
        addresses: vec![address.to_string()],
        paired_at: super::now_secs(),
        grants: PeerGrants::default(),
        preference: Default::default(),
    })
}

pub async fn fetch_info(client: &reqwest::Client, address: &str) -> anyhow::Result<PeerInfo> {
    let resp = client
        .get(format!("https://{address}/peer/v1/info"))
        .timeout(Duration::from_secs(6))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("{}", short_error(&e)))?;
    if !resp.status().is_success() {
        bail!("{}", error_text(resp).await);
    }
    let info: PeerInfo = resp.json().await.context("unexpected answer")?;
    if info.protocol != super::PROTOCOL {
        bail!("it runs an incompatible version ({}); update both machines", info.version);
    }
    Ok(info)
}

pub(crate) fn short_error(e: &reqwest::Error) -> String {
    let text = format!("{e:#}");
    if text.contains("certificate changed") {
        "its certificate changed since pairing; pair it again".into()
    } else if e.is_timeout() {
        "timed out".into()
    } else if e.is_connect() {
        "not reachable".into()
    } else {
        text
    }
}
