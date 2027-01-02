//! Other Agent Superviser machines on the network: finding them, pairing with them, and using
//! what they allow (their models for now; delegated tasks build on the same channel).
//!
//! Local first, and off until turned on in Settings → Machines:
//! - **Discovery** (`discovery`) advertises `_superviser._tcp` over mDNS with only an id, a name,
//!   the app version and whether a pairing code is open. Finding a machine doesn't trust it.
//! - **Pairing** (`pairing`) binds both certificates to an 8-digit code with SPAKE2; each side
//!   then pins the other's certificate fingerprint (`identity`, `tls`).
//! - **Peer API** (`server`) serves paired machines over mutual TLS, admitting only pinned
//!   fingerprints, and only what this machine granted each of them ([`PeerGrants`]; grants are
//!   one-way).
//! - **Tunnel** (`tunnel`) is a loopback endpoint the local guard treats like another model
//!   server, so a paired machine's models appear as `alias@machine` and every tool call is still
//!   checked by the guard on the machine that runs the tools.

pub mod client;
pub mod discovery;
pub mod identity;
pub mod pairing;
pub mod server;
pub mod tls;
pub mod tunnel;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use superviser_core::installed::InstalledModel;
use superviser_core::paths::Paths;

use identity::Identity;
use pairing::PairingWindow;

/// mDNS service type other machines browse for.
pub const SERVICE_TYPE: &str = "_superviser._tcp.local.";
/// Default port of the peer API (TLS). Fixed so a firewall rule or a typed address keeps working.
pub const DEFAULT_PORT: u16 = 47821;
/// Peer API protocol version, bumped on incompatible changes.
pub const PROTOCOL: u32 = 1;
/// How often paired machines are checked while Machines is on.
const POLL_EVERY: Duration = Duration::from_secs(10);
/// Model ids of models on paired machines start with this.
pub const MODEL_PREFIX: &str = "peer:";

/// What one machine lets a paired machine do. Each side sets its own; they are one-way.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerGrants {
    /// Use models that are loaded here.
    #[serde(default)]
    pub models: bool,
    /// Also load models here on demand (may unload others to make room).
    #[serde(default)]
    pub load_models: bool,
    /// Send tasks to run here.
    #[serde(default)]
    pub tasks: TaskGrant,
    /// Update this app when asked: download a release right away, restart once nothing runs.
    #[serde(default)]
    pub updates: bool,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskGrant {
    #[default]
    Off,
    /// Each task waits for approval here.
    Ask,
    /// Tasks start without asking (still under this machine's project rules and sandbox).
    Auto,
}

impl TaskGrant {
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Ask => "Ask each time",
            Self::Auto => "Allow",
        }
    }
}

/// Settings → Machines.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerSettings {
    /// Advertise, discover and serve paired machines. Off by default.
    #[serde(default)]
    pub enabled: bool,
    /// Name shown to other machines (empty: the host name).
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_port")]
    pub port: u16,
}

fn default_port() -> u16 {
    DEFAULT_PORT
}

impl Default for PeerSettings {
    fn default() -> Self {
        Self { enabled: false, name: String::new(), port: DEFAULT_PORT }
    }
}

/// A machine this one paired with.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PairedPeer {
    pub id: String,
    pub name: String,
    /// Pinned certificate fingerprint (hex SHA-256).
    pub fingerprint: String,
    /// Addresses (`host:port`) it was reached at, most recent first; also typed ones.
    #[serde(default)]
    pub addresses: Vec<String>,
    pub paired_at: u64,
    /// What this machine lets it do.
    #[serde(default)]
    pub grants: PeerGrants,
    /// How often tasks go there when no machine is named.
    #[serde(default)]
    pub preference: PeerPreference,
}

/// How often a paired machine is picked for tasks when no machine is named.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PeerPreference {
    Prefer,
    #[default]
    Normal,
    LessOften,
    /// Only when named.
    ManualOnly,
}

impl PeerPreference {
    pub const ALL: [Self; 4] = [Self::Prefer, Self::Normal, Self::LessOften, Self::ManualOnly];

    pub fn label(self) -> &'static str {
        match self {
            Self::Prefer => "Prefer",
            Self::Normal => "Normal",
            Self::LessOften => "Less often",
            Self::ManualOnly => "Only when named",
        }
    }
}

/// A machine seen over mDNS.
#[derive(Debug, Clone)]
pub struct DiscoveredPeer {
    pub id: String,
    pub name: String,
    pub version: String,
    pub addresses: Vec<SocketAddr>,
    /// It has a pairing code open.
    pub pairable: bool,
    pub seen: Instant,
}

/// What a paired machine reports about itself (`GET /peer/v1/info`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PeerInfo {
    pub protocol: u32,
    pub id: String,
    pub name: String,
    pub version: String,
    /// What it lets the asking machine do.
    pub grants: PeerGrants,
    pub total_memory: u64,
    /// Model calls in flight there.
    #[serde(default)]
    pub busy_calls: usize,
    /// Whether any model is loaded there (tasks run on its own models).
    #[serde(default)]
    pub has_loaded_model: bool,
    /// Whether it has models it could load for a task.
    #[serde(default)]
    pub has_installed_model: bool,
    /// Tasks from other machines running there.
    #[serde(default)]
    pub tasks_running: usize,
    /// Models the asking machine may use there (empty without the models grant).
    #[serde(default)]
    pub models: Vec<PeerModel>,
    /// Project names tasks can be sent to (empty without the tasks grant).
    #[serde(default)]
    pub projects: Vec<PeerProject>,
    /// Its app update state, so machines can be kept on the same version (`None` from versions
    /// before remote updates).
    #[serde(default)]
    pub update: Option<crate::peer_updates::UpdateInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PeerModel {
    /// Installed model id there.
    pub id: String,
    pub alias: String,
    pub name: String,
    pub context: u64,
    pub loaded: bool,
    /// Its `InstalledModel`, so the chat can show and size it like a local one. Kept as JSON so a
    /// newer machine's extra fields don't hide the whole list.
    #[serde(default)]
    pub installed: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerProject {
    pub id: String,
    pub name: String,
    /// `git remote get-url origin`, so a task can be matched to the same repository.
    #[serde(default)]
    pub remote: Option<String>,
}

/// Live state of a paired machine.
#[derive(Debug, Clone, Default)]
pub struct PeerLive {
    pub online: bool,
    pub address: Option<String>,
    pub info: Option<PeerInfo>,
    pub error: Option<String>,
    pub checked: Option<Instant>,
}

/// A paired machine for the UI.
#[derive(Debug, Clone)]
pub struct PeerView {
    pub peer: PairedPeer,
    pub live: PeerLive,
}

/// A model on a paired machine, as the local app sees it.
#[derive(Debug, Clone)]
pub struct RemoteModel {
    /// `peer:<peer id>:<model id there>`.
    pub id: String,
    pub peer_id: String,
    pub peer_name: String,
    /// `alias@machine`, what local harnesses ask the guard for.
    pub local_alias: String,
    pub remote_alias: String,
    pub context: u64,
    pub loaded: bool,
    pub installed: InstalledModel,
}

/// Why the responder refused a pairing step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PairRefusal {
    /// No pairing code is open (or it expired or ran out of attempts).
    NoCode,
    /// The code didn't match.
    WrongCode,
    /// Malformed or mismatched messages.
    Rejected,
    Unavailable,
}

pub(crate) struct PendingPair {
    key: Vec<u8>,
    initiator_fp: String,
    initiator_id: String,
    initiator_name: String,
    responder_id: String,
    created: Instant,
}

struct Runtime {
    port: u16,
    tunnel: tunnel::Tunnel,
    advertiser: Option<discovery::Advertiser>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    server_shutdown: Option<tokio::sync::oneshot::Sender<()>>,
}

#[derive(Default)]
struct Inner {
    paired: Vec<PairedPeer>,
    live: HashMap<String, PeerLive>,
    discovered: HashMap<String, DiscoveredPeer>,
    window: Option<PairingWindow>,
    pending: HashMap<String, PendingPair>,
    relay_keys: HashMap<String, String>,
    clients: HashMap<String, reqwest::Client>,
    runtime: Option<Runtime>,
    error: Option<String>,
}

pub struct Peers {
    store_path: PathBuf,
    keys_dir: PathBuf,
    identity: OnceLock<Arc<Identity>>,
    inner: Mutex<Inner>,
}

pub(crate) fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// `Big Box` → `big-box`, for `alias@big-box`.
pub fn slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let out = out.trim_end_matches('-').to_string();
    if out.is_empty() { "machine".into() } else { out }
}

pub fn is_remote_model_id(id: &str) -> bool {
    id.starts_with(MODEL_PREFIX)
}

pub(crate) fn random_token() -> String {
    let mut bytes = [0u8; 24];
    let _ = getrandom::fill(&mut bytes);
    identity::hex(&bytes)
}

impl Peers {
    pub fn new(paths: &Paths) -> Self {
        let store_path = paths.data.join("peers.json");
        let paired = std::fs::read(&store_path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Vec<PairedPeer>>(&b).ok())
            .unwrap_or_default();
        Self {
            store_path,
            keys_dir: paths.data.join("keys"),
            identity: OnceLock::new(),
            inner: Mutex::new(Inner { paired, ..Inner::default() }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn identity(&self) -> anyhow::Result<Arc<Identity>> {
        if let Some(id) = self.identity.get() {
            return Ok(id.clone());
        }
        let id = Arc::new(Identity::load_or_create(&self.keys_dir)?);
        Ok(self.identity.get_or_init(|| id).clone())
    }

    fn save(&self, paired: &[PairedPeer]) {
        match serde_json::to_vec_pretty(paired) {
            Ok(bytes) => {
                if let Err(e) = superviser_core::paths::write_private(&self.store_path, &bytes) {
                    tracing::warn!("saving paired machines: {e}");
                }
            }
            Err(e) => tracing::warn!("saving paired machines: {e}"),
        }
    }

    pub fn is_running(&self) -> bool {
        self.lock().runtime.is_some()
    }

    /// Port the peer API listens on while running.
    pub fn port(&self) -> Option<u16> {
        self.lock().runtime.as_ref().map(|r| r.port)
    }

    /// Why Machines couldn't start, if it couldn't.
    pub fn error(&self) -> Option<String> {
        self.lock().error.clone()
    }

    pub fn paired(&self) -> Vec<PairedPeer> {
        self.lock().paired.clone()
    }

    pub fn paired_peer(&self, id: &str) -> Option<PairedPeer> {
        self.lock().paired.iter().find(|p| p.id == id).cloned()
    }

    pub fn peer_by_fingerprint(&self, fp: &str) -> Option<PairedPeer> {
        self.lock().paired.iter().find(|p| p.fingerprint == fp).cloned()
    }

    pub fn views(&self) -> Vec<PeerView> {
        let inner = self.lock();
        inner
            .paired
            .iter()
            .map(|p| PeerView { peer: p.clone(), live: inner.live.get(&p.id).cloned().unwrap_or_default() })
            .collect()
    }

    pub fn live(&self, id: &str) -> Option<PeerLive> {
        self.lock().live.get(id).cloned()
    }

    /// Machines seen on the network that aren't paired yet.
    pub fn discovered_unpaired(&self) -> Vec<DiscoveredPeer> {
        let inner = self.lock();
        let mut out: Vec<DiscoveredPeer> = inner
            .discovered
            .values()
            .filter(|d| !inner.paired.iter().any(|p| p.id == d.id))
            .cloned()
            .collect();
        out.sort_by_key(|d| d.name.to_lowercase());
        out
    }

    pub fn discovered(&self, id: &str) -> Option<DiscoveredPeer> {
        self.lock().discovered.get(id).cloned()
    }

    pub(crate) fn set_discovered(&self, peer: DiscoveredPeer) {
        self.lock().discovered.insert(peer.id.clone(), peer);
    }

    pub(crate) fn remove_discovered(&self, id: &str) {
        self.lock().discovered.remove(id);
    }

    /// Opens a pairing code for the next machine that pairs with this one.
    pub fn open_pairing(&self, grants: PeerGrants) -> String {
        let window = PairingWindow::new(grants);
        let code = window.code.clone();
        let mut inner = self.lock();
        inner.window = Some(window);
        inner.pending.clear();
        if let Some(rt) = &inner.runtime
            && let Some(adv) = &rt.advertiser
        {
            adv.set_pairable(true);
        }
        code
    }

    pub fn close_pairing(&self) {
        let mut inner = self.lock();
        inner.window = None;
        inner.pending.clear();
        if let Some(rt) = &inner.runtime
            && let Some(adv) = &rt.advertiser
        {
            adv.set_pairable(false);
        }
    }

    /// The open pairing code, seconds left and attempts left.
    pub fn pairing_window(&self) -> Option<(String, u64, u8)> {
        let mut inner = self.lock();
        match &inner.window {
            Some(w) if w.is_open() => Some((
                w.code.clone(),
                w.expires.saturating_duration_since(Instant::now()).as_secs(),
                w.attempts_left,
            )),
            Some(_) => {
                inner.window = None;
                None
            }
            None => None,
        }
    }

    pub fn set_grants(&self, id: &str, grants: PeerGrants) {
        let mut inner = self.lock();
        if let Some(p) = inner.paired.iter_mut().find(|p| p.id == id) {
            p.grants = grants;
        }
        let paired = inner.paired.clone();
        drop(inner);
        self.save(&paired);
    }

    pub fn set_preference(&self, id: &str, preference: PeerPreference) {
        let mut inner = self.lock();
        if let Some(p) = inner.paired.iter_mut().find(|p| p.id == id) {
            p.preference = preference;
        }
        let paired = inner.paired.clone();
        drop(inner);
        self.save(&paired);
    }

    pub fn rename(&self, id: &str, name: &str) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        let mut inner = self.lock();
        if let Some(p) = inner.paired.iter_mut().find(|p| p.id == id) {
            p.name = name.to_string();
        }
        let paired = inner.paired.clone();
        drop(inner);
        self.save(&paired);
    }

    /// Unpairs a machine: its fingerprint is no longer admitted and its models disappear.
    pub fn forget(&self, id: &str) {
        let mut inner = self.lock();
        inner.paired.retain(|p| p.id != id);
        inner.live.remove(id);
        inner.clients.remove(id);
        inner.relay_keys.remove(id);
        let paired = inner.paired.clone();
        drop(inner);
        self.save(&paired);
    }

    /// Adds an address to try for a paired machine (typed by the user, e.g. a Tailscale name).
    pub fn add_address(&self, id: &str, address: &str) {
        let address = address.trim().to_string();
        if address.is_empty() {
            return;
        }
        let mut inner = self.lock();
        if let Some(p) = inner.paired.iter_mut().find(|p| p.id == id) {
            p.addresses.retain(|a| a != &address);
            p.addresses.insert(0, address);
            p.addresses.truncate(6);
        }
        let paired = inner.paired.clone();
        drop(inner);
        self.save(&paired);
    }

    pub(crate) fn upsert_paired(&self, peer: PairedPeer) {
        let mut inner = self.lock();
        // A machine keeps its id across pairings only if its certificate is the same.
        inner.paired.retain(|p| p.id != peer.id && p.fingerprint != peer.fingerprint);
        inner.clients.remove(&peer.id);
        inner.paired.push(peer);
        let paired = inner.paired.clone();
        drop(inner);
        self.save(&paired);
    }

    /// The key a paired machine's relayed model calls carry to the local guard.
    pub(crate) fn relay_key(&self, peer_id: &str) -> String {
        let mut inner = self.lock();
        inner.relay_keys.entry(peer_id.to_string()).or_insert_with(random_token).clone()
    }

    /// Relay keys (key → stats label) of machines allowed to use this machine's models.
    pub fn guard_relay_keys(&self) -> HashMap<String, String> {
        if !self.is_running() {
            return HashMap::new();
        }
        let allowed: Vec<PairedPeer> = self.lock().paired.iter().filter(|p| p.grants.models).cloned().collect();
        allowed.into_iter().map(|p| (self.relay_key(&p.id), format!("Peer · {}", p.name))).collect()
    }

    /// An HTTPS client that only talks to this paired machine (pinned certificate).
    pub fn client(&self, peer_id: &str) -> anyhow::Result<reqwest::Client> {
        if let Some(c) = self.lock().clients.get(peer_id) {
            return Ok(c.clone());
        }
        let peer = self.paired_peer(peer_id).ok_or_else(|| anyhow::anyhow!("that machine isn't paired"))?;
        let identity = self.identity()?;
        let client = client::pinned_client(&identity, &peer.fingerprint)?;
        self.lock().clients.insert(peer_id.to_string(), client.clone());
        Ok(client)
    }

    /// Where a paired machine answered last (or should be tried first).
    pub fn address(&self, peer_id: &str) -> Option<String> {
        let inner = self.lock();
        if let Some(a) = inner.live.get(peer_id).and_then(|l| l.address.clone()) {
            return Some(a);
        }
        candidates(&inner, peer_id).into_iter().next()
    }

    fn candidates(&self, peer_id: &str) -> Vec<String> {
        candidates(&self.lock(), peer_id)
    }

    /// Responder side of pairing, step 1: spends an attempt of the open code and answers the
    /// initiator's SPAKE2 message. Returns a session token and this machine's message.
    pub(crate) fn begin_pair(
        &self,
        initiator_fp: &str,
        initiator_id: &str,
        initiator_name: &str,
        initiator_msg: &[u8],
    ) -> Result<(String, Vec<u8>), PairRefusal> {
        let responder_id = self.identity().map_err(|_| PairRefusal::Unavailable)?.id();
        let mut inner = self.lock();
        let code = match inner.window.as_mut() {
            Some(w) if w.is_open() => {
                w.attempts_left -= 1;
                w.code.clone()
            }
            _ => return Err(PairRefusal::NoCode),
        };
        let (msg, key) = pairing::respond(&code, initiator_msg).map_err(|_| PairRefusal::Rejected)?;
        let session = random_token();
        inner.pending.retain(|_, p| p.created.elapsed() < Duration::from_secs(60));
        inner.pending.insert(
            session.clone(),
            PendingPair {
                key,
                initiator_fp: initiator_fp.to_string(),
                initiator_id: initiator_id.to_string(),
                initiator_name: initiator_name.trim().chars().take(64).collect(),
                responder_id,
                created: Instant::now(),
            },
        );
        Ok((session, msg))
    }

    /// Responder side of pairing, step 2: checks the initiator's tag, pairs, and returns this
    /// machine's tag.
    pub(crate) fn confirm_pair(&self, session: &str, fp: &str, tag: &[u8]) -> Result<(PairedPeer, Vec<u8>), PairRefusal> {
        let own_fp = self.identity().map_err(|_| PairRefusal::Unavailable)?.fingerprint.clone();
        let mut inner = self.lock();
        let pending = inner.pending.remove(session).ok_or(PairRefusal::NoCode)?;
        let grants = match &inner.window {
            Some(w) if Instant::now() < w.expires => w.grants.clone(),
            _ => return Err(PairRefusal::NoCode),
        };
        if pending.initiator_fp != fp || pending.created.elapsed() > Duration::from_secs(60) {
            return Err(PairRefusal::Rejected);
        }
        let t = pairing::transcript(&pending.initiator_fp, &own_fp, &pending.initiator_id, &pending.responder_id);
        if !pairing::verify_tag(&pending.key, pairing::Role::Initiator, &t, tag) {
            if inner.window.as_ref().is_some_and(|w| w.attempts_left == 0) {
                inner.window = None;
                if let Some(rt) = &inner.runtime
                    && let Some(adv) = &rt.advertiser
                {
                    adv.set_pairable(false);
                }
            }
            return Err(PairRefusal::WrongCode);
        }
        let reply = pairing::confirm_tag(&pending.key, pairing::Role::Responder, &t);
        let name = if pending.initiator_name.is_empty() { "Machine".to_string() } else { pending.initiator_name.clone() };
        let peer = PairedPeer {
            id: pending.initiator_id.clone(),
            name,
            fingerprint: pending.initiator_fp.clone(),
            addresses: Vec::new(),
            paired_at: now_secs(),
            grants,
            preference: PeerPreference::default(),
        };
        inner.window = None;
        inner.pending.clear();
        if let Some(rt) = &inner.runtime
            && let Some(adv) = &rt.advertiser
        {
            adv.set_pairable(false);
        }
        drop(inner);
        self.upsert_paired(peer.clone());
        Ok((peer, reply))
    }

    /// Models on paired machines that this machine may use.
    pub fn remote_models(&self) -> Vec<RemoteModel> {
        let inner = self.lock();
        let mut out = Vec::new();
        for p in &inner.paired {
            let Some(live) = inner.live.get(&p.id) else { continue };
            let Some(info) = live.info.as_ref().filter(|_| live.online) else { continue };
            if !info.grants.models {
                continue;
            }
            let machine = slug(&p.name);
            for m in &info.models {
                let Some(mut installed) =
                    m.installed.clone().and_then(|v| serde_json::from_value::<InstalledModel>(v).ok())
                else {
                    continue;
                };
                let local_alias = format!("{}@{machine}", m.alias);
                installed.id = format!("{MODEL_PREFIX}{}:{}", p.id, m.id);
                installed.alias = local_alias.clone();
                installed.model.name = format!("{} · {}", m.name, p.name);
                installed.dir = PathBuf::new();
                out.push(RemoteModel {
                    id: installed.id.clone(),
                    peer_id: p.id.clone(),
                    peer_name: p.name.clone(),
                    local_alias,
                    remote_alias: m.alias.clone(),
                    context: m.context,
                    loaded: m.loaded,
                    installed,
                });
            }
        }
        out
    }

    pub fn remote_model(&self, id: &str) -> Option<RemoteModel> {
        if !is_remote_model_id(id) {
            return None;
        }
        self.remote_models().into_iter().find(|m| m.id == id)
    }

    /// Guard upstreams for models on paired machines, by local alias.
    pub fn upstream_targets(&self) -> Vec<(String, superviser_guard::UpstreamTarget)> {
        let Some((addr, key)) = self.lock().runtime.as_ref().map(|r| (r.tunnel.addr, r.tunnel.key.clone())) else {
            return Vec::new();
        };
        self.remote_models()
            .into_iter()
            .map(|m| {
                let target = superviser_guard::UpstreamTarget::with_model_override(
                    format!("http://{addr}/peer/{}", m.peer_id),
                    Some(m.remote_alias.clone()),
                )
                .with_api_key(Some(key.clone()));
                (m.local_alias, target)
            })
            .collect()
    }

    fn set_live(&self, id: &str, live: PeerLive) -> bool {
        let mut inner = self.lock();
        let before = inner.live.get(id).map(|l| (l.online, l.info.clone(), l.error.clone()));
        let after = (live.online, live.info.clone(), live.error.clone());
        if live.online
            && let Some(addr) = &live.address
            && let Some(p) = inner.paired.iter_mut().find(|p| p.id == id)
            && p.addresses.first() != Some(addr)
        {
            p.addresses.retain(|a| a != addr);
            p.addresses.insert(0, addr.clone());
            p.addresses.truncate(6);
            let paired = inner.paired.clone();
            inner.live.insert(id.to_string(), live);
            drop(inner);
            self.save(&paired);
            return before.as_ref() != Some(&after);
        }
        inner.live.insert(id.to_string(), live);
        before.as_ref() != Some(&after)
    }

    /// Starts discovery, the peer API and the model tunnel. Does nothing if already running.
    pub async fn start(self: &Arc<Self>, app: &Arc<crate::state::App>) -> anyhow::Result<()> {
        if self.is_running() {
            return Ok(());
        }
        let settings = app.settings.lock().unwrap_or_else(|e| e.into_inner()).peers.clone();
        let identity = self.identity()?;
        let result = async {
            let (port, shutdown, server_task) = server::start(app.clone(), identity.clone(), settings.port).await?;
            let tunnel = tunnel::Tunnel::start(self.clone()).await?;
            let advertiser = if std::env::var_os("SUPERVISER_NO_MDNS").is_some() {
                None
            } else {
                match discovery::Advertiser::start(
                &identity.id(),
                &app.peer_display_name(),
                port,
                self.pairing_window().is_some(),
            ) {
                    Ok(a) => Some(a),
                    Err(e) => {
                        tracing::warn!("machines: mDNS unavailable ({e:#}); add machines by address");
                        None
                    }
                }
            };
            let mut tasks = vec![server_task];
            if let Some(adv) = &advertiser {
                tasks.push(discovery::browse(adv, app.clone(), identity.id()));
            }
            tasks.push(tokio::spawn(poll_loop(app.clone())));
            anyhow::Ok(Runtime { port, tunnel, advertiser, tasks, server_shutdown: Some(shutdown) })
        }
        .await;
        match result {
            Ok(rt) => {
                let mut inner = self.lock();
                inner.runtime = Some(rt);
                inner.error = None;
                Ok(())
            }
            Err(e) => {
                self.lock().error = Some(format!("{e:#}"));
                Err(e)
            }
        }
    }

    /// Stops everything `start` started; paired machines stay paired.
    pub fn stop(&self) {
        let mut inner = self.lock();
        if let Some(mut rt) = inner.runtime.take() {
            if let Some(tx) = rt.server_shutdown.take() {
                let _ = tx.send(());
            }
            for t in rt.tasks.drain(..) {
                t.abort();
            }
            rt.tunnel.stop();
            if let Some(adv) = rt.advertiser.take() {
                adv.stop();
            }
        }
        inner.discovered.clear();
        inner.live.clear();
        inner.pending.clear();
        inner.window = None;
    }

    /// Pairs with the machine at `address` using the code it shows.
    pub async fn pair_with(&self, app: &Arc<crate::state::App>, address: &str, code: &str) -> anyhow::Result<PairedPeer> {
        let code = pairing::normalize_code(code).ok_or_else(|| anyhow::anyhow!("Enter the 8-digit code shown on the other machine."))?;
        let identity = self.identity()?;
        let address = normalize_address(address);
        let mut peer = client::pair(&identity, &app.peer_display_name(), &address, &code).await?;
        // Keep grants from an earlier pairing with the same machine.
        if let Some(old) = self.paired_peer(&peer.id).filter(|o| o.fingerprint == peer.fingerprint) {
            peer.grants = old.grants;
            peer.preference = old.preference;
        }
        self.upsert_paired(peer.clone());
        Ok(peer)
    }

    /// Checks one paired machine now; returns whether anything about it changed.
    pub async fn check(&self, peer_id: &str) -> bool {
        let Ok(client) = self.client(peer_id) else { return false };
        let mut last_err = None;
        for address in self.candidates(peer_id) {
            match client::fetch_info(&client, &address).await {
                Ok(info) => {
                    return self.set_live(
                        peer_id,
                        PeerLive { online: true, address: Some(address), info: Some(info), error: None, checked: Some(Instant::now()) },
                    );
                }
                Err(e) => last_err = Some(format!("{e:#}")),
            }
        }
        self.set_live(
            peer_id,
            PeerLive {
                online: false,
                address: None,
                info: None,
                error: Some(last_err.unwrap_or_else(|| "No address known yet. It shows up when it's on this network, or add its address.".into())),
                checked: Some(Instant::now()),
            },
        )
    }
}

fn candidates(inner: &Inner, peer_id: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(d) = inner.discovered.get(peer_id) {
        for a in &d.addresses {
            out.push(a.to_string());
        }
    }
    if let Some(p) = inner.paired.iter().find(|p| p.id == peer_id) {
        for a in &p.addresses {
            if !out.contains(a) {
                out.push(a.clone());
            }
        }
    }
    out
}

/// `host` → `host:47821`; keeps a given port and bracketed IPv6.
pub fn normalize_address(address: &str) -> String {
    let a = address.trim().trim_start_matches("https://").trim_start_matches("http://").trim_end_matches('/');
    if a.parse::<SocketAddr>().is_ok() {
        return a.to_string();
    }
    if let Ok(ip) = a.parse::<std::net::IpAddr>() {
        return SocketAddr::new(ip, DEFAULT_PORT).to_string();
    }
    match a.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') && port.parse::<u16>().is_ok() => a.to_string(),
        _ => format!("{a}:{DEFAULT_PORT}"),
    }
}

async fn poll_loop(app: Arc<crate::state::App>) {
    loop {
        let ids: Vec<String> = app.peers.paired().into_iter().map(|p| p.id).collect();
        let mut changed = false;
        for id in ids {
            changed |= app.peers.check(&id).await;
        }
        // Drop machines not heard from in a while (mDNS removals can be missed).
        {
            let mut inner = app.peers.lock();
            let before = inner.discovered.len();
            inner.discovered.retain(|_, d| d.seen.elapsed() < Duration::from_secs(15 * 60));
            changed |= inner.discovered.len() != before;
            let before = inner.pending.len();
            inner.pending.retain(|_, p| p.created.elapsed() < Duration::from_secs(60));
            let _ = before;
        }
        if changed {
            app.peers_changed().await;
        }
        if crate::peer_tasks::tick(&app).await {
            app.bus.emit(crate::events::AppEvent::Peers);
        }
        tokio::time::sleep(POLL_EVERY).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::App;

    fn test_app(tag: &str) -> Arc<App> {
        let dir = std::env::temp_dir().join(format!("peers-{tag}-{}-{}", std::process::id(), random_token()));
        let app = Arc::new(App::new_with_paths(Paths::at(&dir), false).unwrap());
        {
            let mut s = app.settings.lock().unwrap();
            s.peers = PeerSettings { enabled: true, name: tag.to_string(), port: 0 };
        }
        app
    }

    /// Two machines pair over real mutual TLS with a code, then only what was granted works.
    #[tokio::test]
    async fn pairs_with_a_code_and_enforces_grants() {
        // SAFETY: tests in this module don't read the environment concurrently with this write.
        unsafe { std::env::set_var("SUPERVISER_NO_MDNS", "1") };
        let a = test_app("Alpha");
        let b = test_app("Big Box");
        a.peers.start(&a).await.unwrap();
        b.peers.start(&b).await.unwrap();
        let b_addr = format!("127.0.0.1:{}", b.peers.port().unwrap());

        // No code open: refused.
        let err = a.peers.pair_with(&a, &b_addr, "12345678").await.unwrap_err();
        assert!(format!("{err:#}").contains("No pairing code is open"), "{err:#}");

        // Wrong code: refused and the attempt is spent.
        let code = b.peers.open_pairing(PeerGrants { models: true, tasks: TaskGrant::Ask, ..Default::default() });
        let wrong = if code == "00000000" { "00000001" } else { "00000000" };
        let err = a.peers.pair_with(&a, &b_addr, wrong).await.unwrap_err();
        assert!(format!("{err:#}").contains("didn't match"), "{err:#}");
        assert_eq!(b.peers.pairing_window().unwrap().2, pairing::CODE_ATTEMPTS - 1);
        assert!(a.peers.paired().is_empty() && b.peers.paired().is_empty());

        // Right code: both pin each other; grants are one-way.
        let peer_b = a.peers.pair_with(&a, &b_addr, &code).await.unwrap();
        assert_eq!(peer_b.name, "Big Box");
        assert_eq!(peer_b.fingerprint, b.peers.identity().unwrap().fingerprint);
        assert_eq!(peer_b.grants, PeerGrants::default());
        let peer_a = b.peers.paired().pop().unwrap();
        assert_eq!(peer_a.name, "Alpha");
        assert_eq!(peer_a.fingerprint, a.peers.identity().unwrap().fingerprint);
        assert!(peer_a.grants.models && peer_a.grants.tasks == TaskGrant::Ask);
        assert!(b.peers.pairing_window().is_none(), "a used code closes");

        // A sees what B lets it do; B sees nothing from A.
        a.peers.check(&peer_b.id).await;
        let info = a.peers.live(&peer_b.id).unwrap().info.unwrap();
        assert!(info.grants.models && info.grants.tasks == TaskGrant::Ask);
        assert!(info.models.is_empty(), "nothing is loaded on B");
        b.peers.add_address(&peer_a.id, &format!("127.0.0.1:{}", a.peers.port().unwrap()));
        b.peers.check(&peer_a.id).await;
        let back = b.peers.live(&peer_a.id).unwrap().info.unwrap();
        assert_eq!(back.grants, PeerGrants::default());

        // Model calls: B's guard isn't running in this test, so the relay answers 503; without
        // the models grant it's a 403 before that.
        let client = a.peers.client(&peer_b.id).unwrap();
        let url = format!("https://{b_addr}/peer/v1/openai/v1/chat/completions");
        let body = r#"{"model":"x","messages":[]}"#;
        let resp = client.post(&url).body(body).send().await.unwrap();
        assert_eq!(resp.status(), 503);
        let resp = client.post(format!("https://{b_addr}/peer/v1/openai/projects/p/v1/chat/completions")).body(body).send().await.unwrap();
        assert_eq!(resp.status(), 404);
        b.peers.set_grants(&peer_a.id, PeerGrants::default());
        let resp = client.post(&url).body(body).send().await.unwrap();
        assert_eq!(resp.status(), 403);

        // An unpaired machine with its own certificate gets nothing.
        let stranger = Identity::ephemeral();
        let c = client::pinned_client(&stranger, &peer_b.fingerprint).unwrap();
        let resp = c.get(format!("https://{b_addr}/peer/v1/info")).send().await.unwrap();
        assert_eq!(resp.status(), 403);

        // A client pinned to the wrong fingerprint refuses B.
        let c = client::pinned_client(&a.peers.identity().unwrap(), &"0".repeat(64)).unwrap();
        assert!(client::fetch_info(&c, &b_addr).await.is_err());

        // Forgetting unpins.
        b.peers.forget(&peer_a.id);
        a.peers.check(&peer_b.id).await;
        let live = a.peers.live(&peer_b.id).unwrap();
        assert!(!live.online);
        assert!(live.error.unwrap().contains("isn't paired"));
        a.peers.stop();
        b.peers.stop();
    }

    #[test]
    fn slugs_and_addresses() {
        assert_eq!(slug("Big Box"), "big-box");
        assert_eq!(slug("  Truls's MacBook Pro  "), "truls-s-macbook-pro");
        assert_eq!(slug("!!!"), "machine");
        assert_eq!(normalize_address("192.168.1.5"), "192.168.1.5:47821");
        assert_eq!(normalize_address("192.168.1.5:9000"), "192.168.1.5:9000");
        assert_eq!(normalize_address("https://big-box.tail1234.ts.net/"), "big-box.tail1234.ts.net:47821");
        assert_eq!(normalize_address("big-box:9000"), "big-box:9000");
        assert_eq!(normalize_address("fe80::1"), "[fe80::1]:47821");
        assert_eq!(normalize_address("[2001:db8::5]:47821"), "[2001:db8::5]:47821");
    }

    #[test]
    fn grants_default_to_nothing_and_settings_to_off() {
        let g = PeerGrants::default();
        assert!(!g.models && !g.load_models && g.tasks == TaskGrant::Off && !g.updates);
        let s: PeerSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(s, PeerSettings::default());
        assert!(!s.enabled);
        assert_eq!(s.port, DEFAULT_PORT);
    }
}
