//! Cross-platform embedded HTML/Web preview host powered by Tauri's `wry` crate.
//!
//! Embeds a real native child WebView (`WKWebView` on macOS, `WebView2` on Windows) directly over
//! the GPUI Preview tab's layout bounds via `raw-window-handle` (`build_as_child`), while keeping
//! Linux free of `webkit2gtk`/`gtk3` system build dependencies (falling back cleanly to the source
//! & external-browser workflow on Linux).
//!
//! Security & modern web support:
//! - Local workspace files are served through a dedicated `aspreview` custom protocol instead of
//!   `file://`, so ES modules (`<script type="module">`), `fetch()`, Canvas, CSS, and relative
//!   assets work identically across macOS and Windows without `file://` CORS failures.
//! - Every custom-protocol request is canonicalized against the active project/worktree root and
//!   checked against the project's `hidden_paths` privacy rules (returning `403 Forbidden` for
//!   hidden files or traversal attempts).
//! - Navigation is strictly restricted to the custom `aspreview` origin, `about:blank`, and
//!   loopback dev-server URLs (`localhost`, `127.0.0.1`, `[::1]`).

#![cfg_attr(not(any(target_os = "macos", target_os = "windows")), allow(dead_code))]

use std::path::{Path, PathBuf};

use gpui_kit::{Bounds, Pixels, Window};

/// Custom protocol scheme registered with `wry` to serve local workspace preview files safely.
pub(super) const PREVIEW_SCHEME: &str = "aspreview";

/// Virtual route inside `aspreview` serving scoped shared `state.json` for validated Project Apps.
pub(super) const APP_STATE_ROUTE: &str = "/__superviser_app_state__";

/// Virtual route inside `aspreview` serving the active rendered document preview page
/// (see `doc_preview.rs`). Served with the documents' strict no-script, no-fetch CSP.
pub(super) const DOCUMENT_PREVIEW_ROUTE: &str = "/__superviser_document_preview__";

/// Initialization script injected into the embedded Preview WebView.
/// Exposes `window.superviserApp` ONLY when viewing a validated `.superviser/apps/<slug>/` app
/// over the `aspreview` origin (never on localhost dev servers or ordinary HTML files).
#[cfg(any(target_os = "macos", target_os = "windows"))]
const APP_BRIDGE_INIT_SCRIPT: &str = r#"(function() {
  if (window.superviserApp) return;
  const isPreview = location.protocol === 'aspreview:' || location.hostname === 'aspreview.localhost';
  if (!isPreview) return;
  const match = location.pathname.match(/^\/\.superviser\/apps\/([a-z0-9][a-z0-9_-]*)\//);
  if (!match) return;
  const slug = match[1];
  let lastRev = 0;
  window.superviserApp = Object.freeze({
    slug,
    getRev() { return lastRev; },
    async getStateWithMeta() {
      const res = await fetch('/__superviser_app_state__', { cache: 'no-store' });
      if (!res.ok) throw new Error('Failed to load workspace app state (' + res.status + ')');
      const revHdr = Number(res.headers.get('X-Superviser-State-Rev') || '0');
      if (Number.isFinite(revHdr)) lastRev = revHdr;
      const state = await res.json();
      return { rev: lastRev, state };
    },
    async getState() {
      const { state } = await this.getStateWithMeta();
      return state;
    },
    async setState(state, opts) {
      if (!window.ipc || typeof window.ipc.postMessage !== 'function') {
        throw new Error('Workspace app state bridge is unavailable.');
      }
      const msg = { type: 'set_state', slug, state };
      if (opts && Number.isInteger(opts.expectedRev)) {
        msg.expectedRev = opts.expectedRev;
      }
      window.ipc.postMessage(JSON.stringify(msg));
      return state;
    }
  });
})();"#;

/// Target currently loaded inside the embedded WebView.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum WebPreviewSource {
    LocalFile {
        rel_path: String,
        root: PathBuf,
        hidden_paths: Vec<String>,
        write_protected_paths: Vec<String>,
        /// Populated ONLY when previewing a validated `.superviser/apps/<slug>/` workspace app.
        app_slug: Option<String>,
        /// Owning project ID used to emit `ProjectAppEvent::StateUpdated` on WebView writes.
        project_id: Option<String>,
    },
    LocalUrl(String),
    /// A rendered office-document page held in memory; `key` changes whenever `html` does.
    Document {
        key: String,
        html: std::sync::Arc<str>,
    },
}

/// Validates that a URL is an `http://` or `https://` loopback address suitable for live preview.
pub(super) fn is_allowed_local_preview_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return false;
    }
    let Ok(url) = reqwest::Url::parse(trimmed) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    if !url.port().is_some_and(|p| p > 0) {
        return false;
    }
    url.host_str().is_some_and(|host| {
        host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "[::1]"
    })
}

fn is_custom_protocol_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    #[cfg(target_os = "windows")]
    {
        let win_http_prefix = format!("http://{PREVIEW_SCHEME}.localhost/");
        let win_https_prefix = format!("https://{PREVIEW_SCHEME}.localhost/");
        trimmed.starts_with(&win_http_prefix) || trimmed.starts_with(&win_https_prefix)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let mac_prefix = format!("{PREVIEW_SCHEME}://localhost/");
        trimmed.starts_with(&mac_prefix)
    }
}

/// Returns `true` when `url` is safe for the embedded preview WebView to navigate to:
/// our `aspreview` custom protocol origin, `about:blank`, or a validated loopback URL.
pub(super) fn is_allowed_webview_navigation(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed == "about:blank" {
        return true;
    }
    if is_custom_protocol_url(trimmed) {
        return true;
    }
    is_allowed_local_preview_url(trimmed)
}

/// Builds the platform-appropriate `wry` custom-protocol URL for a workspace-relative path.
pub(super) fn custom_protocol_url(rel_path: &str) -> String {
    let clean = rel_path.trim_start_matches('/');
    let encoded = percent_encode_path(clean);
    #[cfg(target_os = "windows")]
    {
        format!("http://{PREVIEW_SCHEME}.localhost/{encoded}")
    }
    #[cfg(not(target_os = "windows"))]
    {
        format!("{PREVIEW_SCHEME}://localhost/{encoded}")
    }
}

/// Normalizes a user-typed localhost URL (e.g. `localhost:3000` -> `http://localhost:3000`).
pub(super) fn normalize_local_preview_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };
    is_allowed_local_preview_url(&candidate).then_some(candidate)
}

/// Validates and canonicalizes a local HTML/SVG preview path, ensuring it stays strictly inside
/// `project_root`.
pub(super) fn resolve_local_html_preview_path(
    project_root: &Path,
    rel_path: &str,
) -> anyhow::Result<(PathBuf, PathBuf)> {
    let canonical_root = std::fs::canonicalize(project_root)?;
    let candidate = canonical_root.join(rel_path);
    let canonical_file = std::fs::canonicalize(&candidate)?;
    if !canonical_file.starts_with(&canonical_root) {
        anyhow::bail!("Preview path escapes project root.");
    }
    if !canonical_file.is_file() {
        anyhow::bail!("Preview target is not a regular file.");
    }
    let ext = canonical_file
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if !matches!(ext.as_str(), "html" | "htm" | "svg") {
        anyhow::bail!("Unsupported web preview extension: .{ext}");
    }
    Ok((canonical_file, canonical_root))
}

/// Percent-encodes path segments while preserving `/` separators so spaces and unicode filenames
/// round-trip cleanly through custom-protocol URIs.
fn percent_encode_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for byte in path.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(byte as char);
            }
            _ => {
                use std::fmt::Write;
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

/// Decodes `%XX` sequences in a URI path segment, rejecting invalid escapes and embedded NULs.
pub(super) fn percent_decode_path(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            let val = ((hi << 4) | lo) as u8;
            if val == 0 {
                return None;
            }
            out.push(val);
            i += 3;
        } else {
            if bytes[i] == 0 {
                return None;
            }
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Infers a clean MIME type for workspace assets served via the `aspreview` custom protocol.
pub(super) fn mime_type_for_path(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" | "cjs" => "application/javascript; charset=utf-8",
        "json" | "map" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "wasm" => "application/wasm",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "txt" | "md" => "text/plain; charset=utf-8",
        "xml" => "application/xml; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn has_git_dir_component(rel: &str) -> bool {
    Path::new(rel).components().any(|c| match c {
        std::path::Component::Normal(s) => s
            .to_str()
            .is_some_and(|seg| seg.eq_ignore_ascii_case(".git")),
        _ => false,
    })
}

/// Pure file resolver backing the `aspreview` custom protocol: enforces canonical root containment,
/// `.git/` blocking, and `hidden_paths` rules for both the entry HTML file and every subresource
/// (`style.css`, `game.js`, images, JSON, etc.).
pub(super) fn read_preview_asset(
    root: &Path,
    hidden_paths: &[String],
    uri_path: &str,
) -> Result<(Vec<u8>, &'static str), u16> {
    use std::io::Read as _;

    let decoded = percent_decode_path(uri_path).ok_or(400u16)?;
    let trimmed = decoded.trim_start_matches('/');
    let rel_req = if trimmed.is_empty() {
        "index.html"
    } else {
        trimmed
    };
    if Path::new(rel_req).components().any(|c| {
        matches!(
            c,
            std::path::Component::ParentDir
                | std::path::Component::RootDir
                | std::path::Component::Prefix(_)
        )
    }) {
        return Err(403);
    }
    if has_git_dir_component(rel_req)
        || hidden_paths
            .iter()
            .any(|rule| superviser_core::project::path_matches_rule(rel_req, rule))
    {
        return Err(403);
    }
    let canonical_root = std::fs::canonicalize(root).map_err(|_| 404u16)?;
    let candidate = canonical_root.join(rel_req);
    let canonical_file = std::fs::canonicalize(&candidate).map_err(|_| 404u16)?;
    if !canonical_file.starts_with(&canonical_root) {
        return Err(403);
    }
    if !canonical_file.is_file() {
        return Err(404);
    }
    let rel_canonical = canonical_file
        .strip_prefix(&canonical_root)
        .map_err(|_| 403u16)?
        .to_string_lossy()
        .replace('\\', "/");
    if has_git_dir_component(&rel_canonical)
        || hidden_paths
            .iter()
            .any(|rule| superviser_core::project::path_matches_rule(&rel_canonical, rule))
    {
        return Err(403);
    }
    const MAX_ASSET_BYTES: u64 = 32 * 1024 * 1024;
    let file = std::fs::File::open(&canonical_file).map_err(|_| 404u16)?;
    let meta = file.metadata().map_err(|_| 404u16)?;
    if !meta.is_file() {
        return Err(404);
    }
    if meta.len() > MAX_ASSET_BYTES {
        return Err(413);
    }
    let mut bytes = Vec::with_capacity((meta.len() as usize).min(1024 * 1024));
    file.take(MAX_ASSET_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| 500u16)?;
    if bytes.len() as u64 > MAX_ASSET_BYTES {
        return Err(413);
    }
    Ok((bytes, mime_type_for_path(&canonical_file)))
}

/// Pure scoped state-read handler for `GET /__superviser_app_state__`.
/// Returns `(json_bytes, state_rev)`. Rejects non-app previews with `403 Forbidden`.
pub(super) fn read_scoped_app_state_bytes(
    root: &Path,
    hidden_paths: &[String],
    app_slug: Option<&str>,
) -> Result<(Vec<u8>, u64), u16> {
    let Some(slug) = app_slug else {
        return Err(403);
    };
    let snap = superviser_backend::read_project_app_state_with_rev(root, hidden_paths, slug)
        .map_err(|_| 403u16)?;
    let bytes = serde_json::to_vec(&snap.state).map_err(|_| 500u16)?;
    Ok((bytes, snap.rev))
}

/// Pure scoped state-write handler for `window.ipc.postMessage({ type: 'set_state', slug, state, expectedRev? })`.
/// Rejects non-app previews, mismatched slugs, invalid JSON, revision conflicts, schema failures,
/// or write-protected/symlinked paths.
pub(super) fn handle_scoped_app_state_ipc(
    root: &Path,
    hidden_paths: &[String],
    write_protected_paths: &[String],
    active_slug: Option<&str>,
    raw_body: &str,
) -> anyhow::Result<String> {
    let Some(expected_slug) = active_slug else {
        anyhow::bail!("App state writes are disabled for non-app previews.");
    };
    let payload: serde_json::Value =
        serde_json::from_str(raw_body).map_err(|e| anyhow::anyhow!("Invalid IPC JSON: {e}"))?;
    let kind = payload.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if kind != "set_state" {
        anyhow::bail!("Unsupported IPC message type: {kind}");
    }
    let msg_slug = payload
        .get("slug")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("Missing app slug in IPC message."))?;
    if msg_slug != expected_slug {
        anyhow::bail!("IPC app slug `{msg_slug}` does not match active app `{expected_slug}`.");
    }
    let state = payload
        .get("state")
        .ok_or_else(|| anyhow::anyhow!("Missing `state` field in IPC message."))?;
    let expected_rev = payload
        .get("expectedRev")
        .or_else(|| payload.get("expected_rev"))
        .and_then(|v| v.as_u64());
    superviser_backend::write_project_app_state_checked(
        root,
        hidden_paths,
        write_protected_paths,
        expected_slug,
        state,
        expected_rev,
    )?;
    Ok(expected_slug.to_string())
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
mod wry_host {
    use super::*;
    use std::borrow::Cow;
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::{Arc, RwLock};
    use wry::dpi::{LogicalPosition, LogicalSize};
    use wry::http::{Response, header};
    use wry::{Rect, WebContext, WebView, WebViewBuilder};

    /// Restricts embedded workspace HTML/SVG previews so untrusted scripts cannot exfiltrate
    /// local workspace assets to remote internet origins while still permitting local assets,
    /// inline scripts/styles, Canvas/WebGL, and localhost dev-server APIs.
    const PREVIEW_CSP: &str = "default-src 'self' 'unsafe-inline' 'unsafe-eval' data: blob:; \
        connect-src 'self' data: blob: http://localhost:* https://localhost:* http://127.0.0.1:* https://127.0.0.1:* http://[::1]:* https://[::1]:* ws://localhost:* ws://127.0.0.1:* ws://[::1]:*; \
        form-action 'self'; \
        frame-ancestors 'self'";

    #[derive(Default)]
    struct ProtocolScope {
        root: Option<PathBuf>,
        hidden_paths: Vec<String>,
        write_protected_paths: Vec<String>,
        app_slug: Option<String>,
        project_id: Option<String>,
        /// Page served on `DOCUMENT_PREVIEW_ROUTE` while a document preview is loaded.
        document_html: Option<Arc<str>>,
    }

    pub(in super::super) struct NativeHtmlPreview {
        webview: Option<WebView>,
        #[allow(dead_code)]
        web_context: Option<WebContext>,
        scope: Arc<RwLock<ProtocolScope>>,
        loaded: Option<WebPreviewSource>,
        last_frame: Option<(i32, i32, i32, i32, u32)>,
        visible: bool,
        initializing: bool,
        init_failed: bool,
        pending_sync: Option<(Bounds<Pixels>, WebPreviewSource)>,
    }

    impl Default for NativeHtmlPreview {
        fn default() -> Self {
            Self {
                webview: None,
                web_context: None,
                scope: Arc::new(RwLock::new(ProtocolScope::default())),
                loaded: None,
                last_frame: None,
                visible: false,
                initializing: false,
                init_failed: false,
                pending_sync: None,
            }
        }
    }

    impl NativeHtmlPreview {
        pub(in super::super) fn new() -> Self {
            Self::default()
        }

        pub(in super::super) fn is_supported() -> bool {
            true
        }

        fn build_webview(
            window: &Window,
            scope: Arc<RwLock<ProtocolScope>>,
            tokio_handle: tokio::runtime::Handle,
            bus: superviser_backend::EventBus,
            data_dir: Option<PathBuf>,
        ) -> wry::Result<(WebView, WebContext)> {
            if let Some(ref dir) = data_dir {
                let _ = std::fs::create_dir_all(dir);
            }
            let mut web_context = WebContext::new(data_dir);
            let nav_scope = Arc::clone(&scope);
            let ipc_scope = Arc::clone(&scope);
            let ipc_handle = tokio_handle.clone();
            let builder = WebViewBuilder::new_with_web_context(&mut web_context)
                .with_visible(false)
                .with_incognito(true)
                .with_devtools(true)
                .with_initialization_script(APP_BRIDGE_INIT_SCRIPT)
                .with_bounds(Rect {
                    position: LogicalPosition::new(0.0, 0.0).into(),
                    size: LogicalSize::new(100.0, 100.0).into(),
                })
                .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny)
                .with_navigation_handler(move |url| {
                    if !is_allowed_webview_navigation(&url) {
                        return false;
                    }
                    // Disarm the custom-protocol workspace scope whenever navigating away from
                    // the custom protocol so localhost pages navigated via JS cannot fetch
                    // local workspace files or app state through `aspreview`.
                    if !is_custom_protocol_url(&url) {
                        let mut guard = nav_scope.write().unwrap_or_else(|e| e.into_inner());
                        guard.root = None;
                        guard.hidden_paths.clear();
                        guard.write_protected_paths.clear();
                        guard.app_slug = None;
                        guard.project_id = None;
                        guard.document_html = None;
                    }
                    true
                })
                .with_ipc_handler(move |request| {
                    let body = request.body().clone();
                    let (root, hidden, protected, app_slug, project_id) = {
                        let guard = ipc_scope.read().unwrap_or_else(|e| e.into_inner());
                        (
                            guard.root.clone(),
                            guard.hidden_paths.clone(),
                            guard.write_protected_paths.clone(),
                            guard.app_slug.clone(),
                            guard.project_id.clone(),
                        )
                    };
                    let Some(root) = root else {
                        return;
                    };
                    let bus_bg = bus.clone();
                    ipc_handle.spawn_blocking(move || {
                        match handle_scoped_app_state_ipc(
                            &root,
                            &hidden,
                            &protected,
                            app_slug.as_deref(),
                            &body,
                        ) {
                            Ok(slug) => {
                                if let Some(project_id) = project_id {
                                    bus_bg.emit(superviser_backend::AppEvent::ProjectApp(
                                        superviser_backend::ProjectAppEvent::StateUpdated {
                                            project_id,
                                            slug,
                                            source: superviser_backend::ProjectAppStateSource::WebView,
                                        },
                                    ));
                                }
                            }
                            Err(e) => {
                                tracing::warn!("workspace app state IPC rejected: {e:#}");
                            }
                        }
                    });
                })
                .with_asynchronous_custom_protocol(
                    PREVIEW_SCHEME.to_string(),
                    move |_id, request, responder| {
                        let uri_path = request.uri().path().to_string();
                        if uri_path == DOCUMENT_PREVIEW_ROUTE {
                            let html = scope
                                .read()
                                .unwrap_or_else(|e| e.into_inner())
                                .document_html
                                .clone();
                            let resp = match html {
                                Some(html) => Response::builder()
                                    .status(200)
                                    .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
                                    .header(header::CACHE_CONTROL, "no-store")
                                    .header(
                                        header::CONTENT_SECURITY_POLICY,
                                        superviser_docs::PREVIEW_PAGE_CSP,
                                    )
                                    .body(Cow::Owned(html.as_bytes().to_vec()))
                                    .unwrap(),
                                None => Response::builder()
                                    .status(404)
                                    .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
                                    .body(Cow::Borrowed(b"No document preview." as &[u8]))
                                    .unwrap(),
                            };
                            responder.respond(resp);
                            return;
                        }
                        let (root, hidden, app_slug) = {
                            let guard = scope.read().unwrap_or_else(|e| e.into_inner());
                            (
                                guard.root.clone(),
                                guard.hidden_paths.clone(),
                                guard.app_slug.clone(),
                            )
                        };
                        let Some(root) = root else {
                            let resp = Response::builder()
                                .status(404)
                                .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
                                .body(Cow::Borrowed(b"No active preview project." as &[u8]))
                                .unwrap();
                            responder.respond(resp);
                            return;
                        };
                        tokio_handle.spawn_blocking(move || {
                            let resp = if uri_path == APP_STATE_ROUTE {
                                match read_scoped_app_state_bytes(&root, &hidden, app_slug.as_deref()) {
                                    Ok((bytes, rev)) => Response::builder()
                                        .status(200)
                                        .header(
                                            header::CONTENT_TYPE,
                                            "application/json; charset=utf-8",
                                        )
                                        .header(header::CACHE_CONTROL, "no-store")
                                        .header("X-Superviser-State-Rev", rev.to_string())
                                        .header(header::CONTENT_SECURITY_POLICY, PREVIEW_CSP)
                                        .body(Cow::Owned(bytes))
                                        .unwrap(),
                                    Err(status) => Response::builder()
                                        .status(status)
                                        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
                                        .body(Cow::Owned(
                                            format!("App state error ({status})").into_bytes(),
                                        ))
                                        .unwrap(),
                                }
                            } else {
                                match read_preview_asset(&root, &hidden, &uri_path) {
                                    Ok((bytes, mime)) => Response::builder()
                                        .status(200)
                                        .header(header::CONTENT_TYPE, mime)
                                        .header(header::CACHE_CONTROL, "no-store")
                                        .header(header::CONTENT_SECURITY_POLICY, PREVIEW_CSP)
                                        .body(Cow::Owned(bytes))
                                        .unwrap(),
                                    Err(status) => Response::builder()
                                        .status(status)
                                        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
                                        .body(Cow::Owned(
                                            format!("Preview error ({status})").into_bytes(),
                                        ))
                                        .unwrap(),
                                }
                            };
                            responder.respond(resp);
                        });
                    },
                );
            let wv = builder.build_as_child(window)?;
            Ok((wv, web_context))
        }

        fn load_into_existing(&mut self, source: &WebPreviewSource) -> bool {
            let url = match source {
                WebPreviewSource::LocalFile {
                    rel_path,
                    root,
                    hidden_paths,
                    write_protected_paths,
                    app_slug,
                    project_id,
                } => {
                    let mut guard = self.scope.write().unwrap_or_else(|e| e.into_inner());
                    guard.root = Some(root.clone());
                    guard.hidden_paths = hidden_paths.clone();
                    guard.write_protected_paths = write_protected_paths.clone();
                    guard.app_slug = app_slug.clone();
                    guard.project_id = project_id.clone();
                    guard.document_html = None;
                    custom_protocol_url(rel_path)
                }
                WebPreviewSource::Document { key, html } => {
                    // Documents never get workspace access: disarm the project scope.
                    let mut guard = self.scope.write().unwrap_or_else(|e| e.into_inner());
                    guard.root = None;
                    guard.hidden_paths.clear();
                    guard.write_protected_paths.clear();
                    guard.app_slug = None;
                    guard.project_id = None;
                    guard.document_html = Some(html.clone());
                    format!(
                        "{}?v={}",
                        custom_protocol_url(DOCUMENT_PREVIEW_ROUTE),
                        percent_encode_path(key)
                    )
                }
                WebPreviewSource::LocalUrl(url) => {
                    if !is_allowed_local_preview_url(url) {
                        return false;
                    }
                    // Disarm the custom protocol whenever switching away from local files so
                    // a localhost page cannot read files or app state from the previously previewed project.
                    let mut guard = self.scope.write().unwrap_or_else(|e| e.into_inner());
                    guard.root = None;
                    guard.hidden_paths.clear();
                    guard.write_protected_paths.clear();
                    guard.app_slug = None;
                    guard.project_id = None;
                    guard.document_html = None;
                    url.clone()
                }
            };
            let Some(wv) = self.webview.as_ref() else {
                return false;
            };
            match wv.load_url(&url) {
                Ok(()) => {
                    self.loaded = Some(source.clone());
                    true
                }
                Err(e) => {
                    tracing::warn!("wry preview load_url({url}) failed: {e:#}");
                    false
                }
            }
        }

        fn sync_existing(
            &mut self,
            window: &Window,
            bounds: Bounds<Pixels>,
            source: &WebPreviewSource,
        ) {
            let w = bounds.size.width.as_f32().round() as i32;
            let h = bounds.size.height.as_f32().round() as i32;
            if w < 16 || h < 16 {
                self.hide();
                return;
            }
            if self.loaded.as_ref() != Some(source) && !self.load_into_existing(source) {
                return;
            }
            let x = bounds.origin.x.as_f32().round() as i32;
            let y = bounds.origin.y.as_f32().round() as i32;
            let scale_bits = window.scale_factor().to_bits();
            let frame_key = (x, y, w, h, scale_bits);
            if let Some(wv) = self.webview.as_ref() {
                if self.last_frame != Some(frame_key) {
                    let _ = wv.set_bounds(Rect {
                        position: LogicalPosition::new(x as f64, y as f64).into(),
                        size: LogicalSize::new(w as f64, h as f64).into(),
                    });
                    self.last_frame = Some(frame_key);
                }
                if !self.visible {
                    let _ = wv.set_visible(true);
                    self.visible = true;
                }
            }
        }

        pub(in super::super) fn reload(&mut self) {
            if let Some(wv) = self.webview.as_ref() {
                let _ = wv.reload();
            }
        }

        /// Pushes a live `superviser-app-state` DOM event into the active WebView when the
        /// currently loaded Project App matches `slug` (so agent state writes update the UI live).
        pub(in super::super) fn notify_app_state_changed(&self, slug: &str) {
            let matches_loaded = matches!(
                &self.loaded,
                Some(WebPreviewSource::LocalFile {
                    app_slug: Some(active),
                    ..
                }) if active == slug
            );
            if matches_loaded && let Some(wv) = self.webview.as_ref() {
                let _ = wv.evaluate_script(
                    "window.dispatchEvent(new CustomEvent('superviser-app-state'));",
                );
            }
        }

        /// Synchronizes bounds and source for an existing WebView, or defers one-time WebView
        /// creation outside GPUI's `paint` callback so Windows WebView2's message pump cannot
        /// re-enter `RefCell::borrow_mut()` or GPUI painting.
        #[allow(clippy::too_many_arguments)]
        pub(in super::super) fn sync_or_defer(
            host: &Rc<RefCell<Self>>,
            window: &mut Window,
            cx: &mut gpui_kit::App,
            bounds: Bounds<Pixels>,
            source: &WebPreviewSource,
            tokio_handle: tokio::runtime::Handle,
            bus: superviser_backend::EventBus,
            data_dir: Option<PathBuf>,
        ) {
            let Ok(mut guard) = host.try_borrow_mut() else {
                return;
            };
            let w = bounds.size.width.as_f32().round() as i32;
            let h = bounds.size.height.as_f32().round() as i32;
            if w < 16 || h < 16 {
                guard.pending_sync = None;
                guard.hide();
                return;
            }
            if guard.webview.is_some() {
                guard.sync_existing(window, bounds, source);
                return;
            }
            if guard.init_failed {
                return;
            }
            guard.pending_sync = Some((bounds, source.clone()));
            if guard.initializing {
                return;
            }
            guard.initializing = true;
            let scope = guard.scope.clone();
            drop(guard);

            let host_deferred = Rc::clone(host);
            window.defer(cx, move |window, _cx| {
                // Build outside any `RefCell` borrow so synchronous Win32 message pumping in
                // WebView2 cannot panic on re-entrant `render()` / `paint()`.
                let built = Self::build_webview(window, scope, tokio_handle, bus, data_dir);
                if let Ok(mut guard) = host_deferred.try_borrow_mut() {
                    guard.initializing = false;
                    match built {
                        Ok((wv, web_ctx)) => {
                            guard.webview = Some(wv);
                            guard.web_context = Some(web_ctx);
                            guard.visible = false;
                            guard.last_frame = None;
                            if let Some((b, src)) = guard.pending_sync.take() {
                                guard.sync_existing(window, b, &src);
                            }
                        }
                        Err(e) => {
                            tracing::warn!("failed to create wry embedded preview webview: {e:#}");
                            guard.init_failed = true;
                            guard.pending_sync = None;
                        }
                    }
                }
            });
        }

        pub(in super::super) fn hide(&mut self) {
            self.pending_sync = None;
            if let Some(wv) = self.webview.as_ref()
                && self.visible
            {
                let _ = wv.set_visible(false);
                self.visible = false;
                // A hidden WebView can stay the window's first responder; hand keys back to GPUI.
                let _ = wv.focus_parent();
            }
        }

        /// Gives keyboard focus back to the GPUI view after the user clicked into the WebView.
        ///
        /// Once the native WebView becomes the window's first responder, AppKit keeps sending it
        /// every keystroke, even after a click on GPUI content: GPUI's view never asks to become
        /// first responder on its own. Typing into a GPUI text field then only beeps.
        pub(in super::super) fn release_keyboard_focus(&self) {
            if let Some(wv) = self.webview.as_ref() {
                let _ = wv.focus_parent();
            }
        }

        pub(in super::super) fn clear(&mut self) {
            self.hide();
            self.loaded = None;
            {
                let mut guard = self.scope.write().unwrap_or_else(|e| e.into_inner());
                guard.root = None;
                guard.hidden_paths.clear();
                guard.write_protected_paths.clear();
                guard.app_slug = None;
                guard.project_id = None;
                guard.document_html = None;
            }
            if let Some(wv) = self.webview.as_ref() {
                let _ = wv.load_url("about:blank");
            }
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod fallback {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    pub(in super::super) struct NativeHtmlPreview;

    impl NativeHtmlPreview {
        pub(in super::super) fn new() -> Self {
            Self
        }

        pub(in super::super) fn is_supported() -> bool {
            false
        }

        pub(in super::super) fn reload(&mut self) {}

        pub(in super::super) fn notify_app_state_changed(&self, _slug: &str) {}

        #[allow(clippy::too_many_arguments)]
        pub(in super::super) fn sync_or_defer(
            _host: &Rc<RefCell<Self>>,
            _window: &mut Window,
            _cx: &mut gpui_kit::App,
            _bounds: Bounds<Pixels>,
            _source: &WebPreviewSource,
            _tokio_handle: tokio::runtime::Handle,
            _bus: superviser_backend::EventBus,
            _data_dir: Option<PathBuf>,
        ) {
        }

        pub(in super::super) fn hide(&mut self) {}

        pub(in super::super) fn release_keyboard_focus(&self) {}

        pub(in super::super) fn clear(&mut self) {}
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
pub(super) use wry_host::NativeHtmlPreview;
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub(super) use fallback::NativeHtmlPreview;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_and_normalizes_loopback_preview_urls() {
        assert!(is_allowed_local_preview_url("http://localhost:3000"));
        assert!(is_allowed_local_preview_url("http://127.0.0.1:5173/app?a=1"));
        assert!(is_allowed_local_preview_url("https://[::1]:8443/"));
        assert!(!is_allowed_local_preview_url("https://example.com"));
        assert!(!is_allowed_local_preview_url("http://localhost@evil.com"));
        assert!(!is_allowed_local_preview_url("http://[::1]evil.com/"));
        assert!(!is_allowed_local_preview_url("http://localhost:notaport"));
        assert!(!is_allowed_local_preview_url("http://localhost:0/"));
        assert!(!is_allowed_local_preview_url("file:///etc/passwd"));
        assert_eq!(
            normalize_local_preview_url("localhost:5173/demo"),
            Some("http://localhost:5173/demo".into())
        );
        assert_eq!(normalize_local_preview_url("evil.com"), None);
    }

    #[test]
    fn navigation_guard_allows_only_preview_origin_blank_and_loopback() {
        assert!(is_allowed_webview_navigation("about:blank"));
        assert!(is_allowed_webview_navigation(&custom_protocol_url(
            "index.html"
        )));
        assert!(is_allowed_webview_navigation("http://localhost:5173/"));
        assert!(!is_allowed_webview_navigation("https://evil.example/phish"));
        assert!(!is_allowed_webview_navigation("file:///etc/passwd"));
    }

    #[test]
    fn custom_protocol_asset_reader_enforces_root_containment_and_hidden_paths() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-wry-preview-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(dir.join("index.html"), "<html><canvas/></html>").unwrap();
        std::fs::write(dir.join("assets/my game.js"), "console.log('ok');").unwrap();
        std::fs::write(dir.join(".env"), "SECRET=123").unwrap();

        let hidden = vec![".env".to_string()];
        let (html_bytes, html_mime) = read_preview_asset(&dir, &hidden, "/index.html").unwrap();
        assert_eq!(html_mime, "text/html; charset=utf-8");
        assert!(String::from_utf8_lossy(&html_bytes).contains("<canvas/>"));

        let (js_bytes, js_mime) =
            read_preview_asset(&dir, &hidden, "/assets/my%20game.js").unwrap();
        assert_eq!(js_mime, "application/javascript; charset=utf-8");
        assert_eq!(js_bytes, b"console.log('ok');");

        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join(".git/config"), "[core]\n").unwrap();
        assert_eq!(read_preview_asset(&dir, &hidden, "/.git/config"), Err(403));
        assert_eq!(read_preview_asset(&dir, &hidden, "/.env"), Err(403));
        assert_eq!(
            read_preview_asset(&dir, &hidden, "/../etc/passwd"),
            Err(403)
        );
        assert_eq!(read_preview_asset(&dir, &hidden, "/missing.js"), Err(404));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolves_local_html_preview_inside_project_root_only() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-html-preview-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let html = dir.join("index.html");
        std::fs::write(&html, "<html><body>Hi</body></html>").unwrap();
        let rs = dir.join("main.rs");
        std::fs::write(&rs, "fn main() {}").unwrap();

        let (resolved, root) = resolve_local_html_preview_path(&dir, "index.html").unwrap();
        assert!(resolved.starts_with(&root));
        assert!(resolve_local_html_preview_path(&dir, "main.rs").is_err());
        assert!(resolve_local_html_preview_path(&dir, "../etc/passwd").is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scoped_app_state_bridge_enforces_slug_and_blocks_non_app_previews() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-html-preview-app-state-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        superviser_backend::create_project_app(
            &dir,
            &[],
            &[],
            superviser_backend::CreateProjectAppRequest {
                slug: "checklist".into(),
                name: "Checklist".into(),
                description: String::new(),
                entry: None,
                html: "<h1>Checklist</h1>".into(),
                initial_state: Some(serde_json::json!({"done": false})),
                state_schema: None,
                overwrite_state: false,
            },
        )
        .unwrap();

        // Ordinary non-app HTML previews cannot read or write state.
        assert_eq!(read_scoped_app_state_bytes(&dir, &[], None), Err(403));
        assert!(
            handle_scoped_app_state_ipc(
                &dir,
                &[],
                &[],
                None,
                r#"{"type":"set_state","slug":"checklist","state":{"done":true}}"#,
            )
            .is_err()
        );

        // Mismatched slug is rejected.
        assert!(
            handle_scoped_app_state_ipc(
                &dir,
                &[],
                &[],
                Some("checklist"),
                r#"{"type":"set_state","slug":"other","state":{"done":true}}"#,
            )
            .is_err()
        );

        // Matching slug reads and writes cleanly, bumping rev and honoring expectedRev.
        let (initial, rev1) = read_scoped_app_state_bytes(&dir, &[], Some("checklist")).unwrap();
        assert_eq!(rev1, 1);
        let initial_val: serde_json::Value = serde_json::from_slice(&initial).unwrap();
        assert_eq!(initial_val["done"], serde_json::json!(false));

        // Stale expectedRev is rejected.
        assert!(
            handle_scoped_app_state_ipc(
                &dir,
                &[],
                &[],
                Some("checklist"),
                r#"{"type":"set_state","slug":"checklist","state":{"done":true},"expectedRev":0}"#,
            )
            .is_err()
        );

        let saved_slug = handle_scoped_app_state_ipc(
            &dir,
            &[],
            &[],
            Some("checklist"),
            r#"{"type":"set_state","slug":"checklist","state":{"done":true},"expectedRev":1}"#,
        )
        .unwrap();
        assert_eq!(saved_slug, "checklist");

        let (updated, rev2) = read_scoped_app_state_bytes(&dir, &[], Some("checklist")).unwrap();
        assert_eq!(rev2, 2);
        let updated_val: serde_json::Value = serde_json::from_slice(&updated).unwrap();
        assert_eq!(updated_val["done"], serde_json::json!(true));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
