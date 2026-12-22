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

use std::path::{Path, PathBuf};

use gpui_kit::{Bounds, Pixels, Window};

/// Custom protocol scheme registered with `wry` to serve local workspace preview files safely.
pub(super) const PREVIEW_SCHEME: &str = "aspreview";

/// Target currently loaded inside the embedded WebView.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum WebPreviewSource {
    LocalFile {
        rel_path: String,
        root: PathBuf,
        hidden_paths: Vec<String>,
    },
    LocalUrl(String),
}

/// Validates that a URL is an `http://` or `https://` loopback address suitable for live preview.
pub(super) fn is_allowed_local_preview_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"));
    let Some(after_scheme) = rest else {
        return false;
    };
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    matches!(
        host.to_ascii_lowercase().as_str(),
        "localhost" | "127.0.0.1" | "::1"
    )
}

/// Returns `true` when `url` is safe for the embedded preview WebView to navigate to:
/// our `aspreview` custom protocol origin, `about:blank`, or a validated loopback URL.
pub(super) fn is_allowed_webview_navigation(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed == "about:blank" {
        return true;
    }
    let mac_prefix = format!("{PREVIEW_SCHEME}://localhost/");
    let win_http_prefix = format!("http://{PREVIEW_SCHEME}.localhost/");
    let win_https_prefix = format!("https://{PREVIEW_SCHEME}.localhost/");
    if trimmed.starts_with(&mac_prefix)
        || trimmed.starts_with(&win_http_prefix)
        || trimmed.starts_with(&win_https_prefix)
    {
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

/// Pure file resolver backing the `aspreview` custom protocol: enforces canonical root containment
/// and `hidden_paths` rules for both the entry HTML file and every subresource (`style.css`,
/// `game.js`, images, JSON, etc.).
pub(super) fn read_preview_asset(
    root: &Path,
    hidden_paths: &[String],
    uri_path: &str,
) -> Result<(Vec<u8>, &'static str), u16> {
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
    if hidden_paths
        .iter()
        .any(|rule| superviser_core::project::path_matches_rule(&rel_canonical, rule))
    {
        return Err(403);
    }
    const MAX_ASSET_BYTES: u64 = 32 * 1024 * 1024;
    let meta = std::fs::metadata(&canonical_file).map_err(|_| 404u16)?;
    if meta.len() > MAX_ASSET_BYTES {
        return Err(413);
    }
    let bytes = std::fs::read(&canonical_file).map_err(|_| 500u16)?;
    Ok((bytes, mime_type_for_path(&canonical_file)))
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
mod wry_host {
    use super::*;
    use std::borrow::Cow;
    use std::sync::{Arc, RwLock};
    use wry::dpi::{LogicalPosition, LogicalSize};
    use wry::http::{Response, header};
    use wry::{Rect, WebView, WebViewBuilder};

    #[derive(Default)]
    struct ProtocolScope {
        root: Option<PathBuf>,
        hidden_paths: Vec<String>,
    }

    pub(in super::super) struct NativeHtmlPreview {
        webview: Option<WebView>,
        scope: Arc<RwLock<ProtocolScope>>,
        loaded: Option<WebPreviewSource>,
        last_frame: Option<(i32, i32, i32, i32)>,
        visible: bool,
    }

    impl Default for NativeHtmlPreview {
        fn default() -> Self {
            Self {
                webview: None,
                scope: Arc::new(RwLock::new(ProtocolScope::default())),
                loaded: None,
                last_frame: None,
                visible: false,
            }
        }
    }

    impl NativeHtmlPreview {
        pub(in super::super) fn is_supported() -> bool {
            true
        }

        fn ensure_webview(&mut self, window: &Window) -> Option<&WebView> {
            if self.webview.is_none() {
                let scope = self.scope.clone();
                let builder = WebViewBuilder::new()
                    .with_visible(false)
                    .with_devtools(true)
                    .with_bounds(Rect {
                        position: LogicalPosition::new(0.0, 0.0).into(),
                        size: LogicalSize::new(100.0, 100.0).into(),
                    })
                    .with_navigation_handler(|url| is_allowed_webview_navigation(&url))
                    .with_custom_protocol(PREVIEW_SCHEME.to_string(), move |_id, request| {
                        let uri_path = request.uri().path();
                        let (root, hidden) = {
                            let guard = scope.read().unwrap_or_else(|e| e.into_inner());
                            (guard.root.clone(), guard.hidden_paths.clone())
                        };
                        let Some(root) = root else {
                            return Response::builder()
                                .status(404)
                                .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
                                .body(Cow::Borrowed(b"No active preview project." as &[u8]))
                                .unwrap();
                        };
                        match read_preview_asset(&root, &hidden, uri_path) {
                            Ok((bytes, mime)) => Response::builder()
                                .status(200)
                                .header(header::CONTENT_TYPE, mime)
                                .header(header::CACHE_CONTROL, "no-store")
                                .body(Cow::Owned(bytes))
                                .unwrap(),
                            Err(status) => Response::builder()
                                .status(status)
                                .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
                                .body(Cow::Owned(format!("Preview error ({status})").into_bytes()))
                                .unwrap(),
                        }
                    });
                match builder.build_as_child(window) {
                    Ok(wv) => {
                        self.webview = Some(wv);
                        self.visible = false;
                        self.last_frame = None;
                    }
                    Err(e) => {
                        tracing::warn!("failed to create wry embedded preview webview: {e:#}");
                        return None;
                    }
                }
            }
            self.webview.as_ref()
        }

        fn load_into_existing(&mut self, source: &WebPreviewSource) -> bool {
            let url = match source {
                WebPreviewSource::LocalFile {
                    rel_path,
                    root,
                    hidden_paths,
                } => {
                    let mut guard = self.scope.write().unwrap_or_else(|e| e.into_inner());
                    guard.root = Some(root.clone());
                    guard.hidden_paths = hidden_paths.clone();
                    custom_protocol_url(rel_path)
                }
                WebPreviewSource::LocalUrl(url) => {
                    if !is_allowed_local_preview_url(url) {
                        return false;
                    }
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

        pub(in super::super) fn reload(&mut self) {
            if let Some(wv) = self.webview.as_ref() {
                let _ = wv.reload();
            }
        }

        pub(in super::super) fn sync_and_show(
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
            if self.ensure_webview(window).is_none() {
                return;
            }
            if self.loaded.as_ref() != Some(source) && !self.load_into_existing(source) {
                return;
            }
            let x = bounds.origin.x.as_f32().round() as i32;
            let y = bounds.origin.y.as_f32().round() as i32;
            let frame_key = (x, y, w, h);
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

        pub(in super::super) fn hide(&mut self) {
            if let Some(wv) = self.webview.as_ref()
                && self.visible
            {
                let _ = wv.set_visible(false);
                self.visible = false;
            }
        }

        pub(in super::super) fn clear(&mut self) {
            self.hide();
            self.loaded = None;
            let mut guard = self.scope.write().unwrap_or_else(|e| e.into_inner());
            guard.root = None;
            guard.hidden_paths.clear();
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod fallback {
    use super::*;

    #[derive(Default)]
    pub(in super::super) struct NativeHtmlPreview;

    impl NativeHtmlPreview {
        pub(in super::super) fn is_supported() -> bool {
            false
        }

        pub(in super::super) fn reload(&mut self) {}

        pub(in super::super) fn sync_and_show(
            &mut self,
            _window: &Window,
            _bounds: Bounds<Pixels>,
            _source: &WebPreviewSource,
        ) {
        }

        pub(in super::super) fn hide(&mut self) {}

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
}
