//! Native embedded HTML/Web preview host for the Workspace Dock's Preview tab.
//!
//! On macOS, embeds a real `WKWebView` (via `WebKit.framework` and `objc2`) positioned directly
//! over the GPUI Preview tab's layout bounds so local HTML/SVG files (with CSS, JS, Canvas,
//! keyboard & mouse input) and `localhost` dev servers render live inside the app.
//!
//! Security:
//! - Local files are canonicalized and strictly confined to the active project/worktree root.
//! - Network URLs are restricted to loopback hosts (`localhost`, `127.0.0.1`, `[::1]`).
//! - The native view is automatically hidden whenever Preview is inactive, Source mode is active,
//!   any modal/popover overlay is open, or the user switches away from Chat mode.

use std::path::{Path, PathBuf};

use gpui_kit::{Bounds, Pixels};

/// Target currently loaded inside the native WebView.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum WebPreviewSource {
    LocalFile { file: PathBuf, root: PathBuf },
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
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("");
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

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use objc2::rc::{Allocated, Retained};
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    use objc2::msg_send;
    use objc2_app_kit::{NSApplication, NSView};
    use objc2_foundation::{MainThreadMarker, NSPoint, NSRect, NSSize, NSString};

    #[link(name = "WebKit", kind = "framework")]
    unsafe extern "C" {}

    pub(in super::super) struct NativeHtmlPreview {
        webview: Option<Retained<NSView>>,
        loaded: Option<WebPreviewSource>,
        last_frame: Option<(f64, f64, f64, f64)>,
        visible: bool,
    }

    impl Default for NativeHtmlPreview {
        fn default() -> Self {
            Self {
                webview: None,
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

        fn find_host_content_view(mtm: MainThreadMarker) -> Option<Retained<NSView>> {
            let app = NSApplication::sharedApplication(mtm);
            let win: Option<Retained<AnyObject>> = unsafe { msg_send![&app, keyWindow] };
            let win = win.or_else(|| unsafe { msg_send![&app, mainWindow] });
            if let Some(w) = win {
                let cv: Option<Retained<NSView>> = unsafe { msg_send![&*w, contentView] };
                if cv.is_some() {
                    return cv;
                }
            }
            let ordered: Option<Retained<AnyObject>> = unsafe { msg_send![&app, orderedWindows] };
            if let Some(arr) = ordered {
                let count: usize = unsafe { msg_send![&*arr, count] };
                for i in 0..count {
                    let w: Option<Retained<AnyObject>> =
                        unsafe { msg_send![&*arr, objectAtIndex: i] };
                    if let Some(w) = w {
                        let visible: Bool = unsafe { msg_send![&*w, isVisible] };
                        if visible.as_bool() {
                            let cv: Option<Retained<NSView>> =
                                unsafe { msg_send![&*w, contentView] };
                            if cv.is_some() {
                                return cv;
                            }
                        }
                    }
                }
            }
            None
        }

        fn ensure_webview(&mut self, mtm: MainThreadMarker) -> Option<Retained<NSView>> {
            if let Some(existing) = self.webview.as_ref() {
                // Re-attach if the superview was detached (e.g. window recreated).
                let has_superview: Option<Retained<NSView>> =
                    unsafe { msg_send![&**existing, superview] };
                if has_superview.is_none()
                    && let Some(cv) = Self::find_host_content_view(mtm)
                {
                    cv.addSubview(existing);
                }
                return Some(existing.clone());
            }

            let cv = Self::find_host_content_view(mtm)?;
            let cfg_cls = AnyClass::get(c"WKWebViewConfiguration")?;
            let wk_cls = AnyClass::get(c"WKWebView")?;
            let wk: Option<Retained<NSView>> = unsafe {
                let cfg_alloc: Allocated<AnyObject> = msg_send![cfg_cls, alloc];
                let cfg: Option<Retained<AnyObject>> = msg_send![cfg_alloc, init];
                let cfg = cfg?;
                let wk_alloc: Allocated<NSView> = msg_send![wk_cls, alloc];
                let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(100.0, 100.0));
                msg_send![wk_alloc, initWithFrame: frame, configuration: &*cfg]
            };
            let wk = wk?;
            wk.setHidden(true);
            cv.addSubview(&wk);
            self.webview = Some(wk.clone());
            self.visible = false;
            Some(wk)
        }

        pub(in super::super) fn load(&mut self, source: WebPreviewSource) -> bool {
            let Some(mtm) = MainThreadMarker::new() else {
                return false;
            };
            let Some(wk) = self.ensure_webview(mtm) else {
                return false;
            };
            let ok = match &source {
                WebPreviewSource::LocalFile { file, root } => {
                    let Some(url_cls) = AnyClass::get(c"NSURL") else {
                        return false;
                    };
                    let file_str = NSString::from_str(&file.to_string_lossy());
                    let root_str = NSString::from_str(&root.to_string_lossy());
                    unsafe {
                        let file_url: Option<Retained<AnyObject>> = msg_send![
                            url_cls,
                            fileURLWithPath: &*file_str,
                            isDirectory: Bool::NO
                        ];
                        let root_url: Option<Retained<AnyObject>> = msg_send![
                            url_cls,
                            fileURLWithPath: &*root_str,
                            isDirectory: Bool::YES
                        ];
                        if let (Some(fu), Some(ru)) = (file_url, root_url) {
                            let _: Option<Retained<AnyObject>> = msg_send![
                                &*wk,
                                loadFileURL: &*fu,
                                allowingReadAccessToURL: &*ru
                            ];
                            true
                        } else {
                            false
                        }
                    }
                }
                WebPreviewSource::LocalUrl(url) => {
                    if !is_allowed_local_preview_url(url) {
                        return false;
                    }
                    let (Some(url_cls), Some(req_cls)) =
                        (AnyClass::get(c"NSURL"), AnyClass::get(c"NSURLRequest"))
                    else {
                        return false;
                    };
                    let ns_url_str = NSString::from_str(url);
                    unsafe {
                        let ns_url: Option<Retained<AnyObject>> =
                            msg_send![url_cls, URLWithString: &*ns_url_str];
                        if let Some(u) = ns_url {
                            let req: Option<Retained<AnyObject>> =
                                msg_send![req_cls, requestWithURL: &*u];
                            if let Some(r) = req {
                                let _: Option<Retained<AnyObject>> =
                                    msg_send![&*wk, loadRequest: &*r];
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    }
                }
            };
            if ok {
                self.loaded = Some(source);
            }
            ok
        }

        pub(in super::super) fn reload(&mut self) {
            if let Some(wk) = self.webview.as_ref() {
                unsafe {
                    let _: Option<Retained<AnyObject>> = msg_send![&**wk, reload];
                }
            }
        }

        pub(in super::super) fn sync_and_show(
            &mut self,
            bounds: Bounds<Pixels>,
            source: &WebPreviewSource,
        ) {
            let Some(mtm) = MainThreadMarker::new() else {
                return;
            };
            let w = bounds.size.width.as_f32() as f64;
            let h = bounds.size.height.as_f32() as f64;
            if w < 16.0 || h < 16.0 {
                self.hide();
                return;
            }
            if self.loaded.as_ref() != Some(source) {
                if !self.load(source.clone()) {
                    return;
                }
            }
            let Some(wk) = self.ensure_webview(mtm) else {
                return;
            };
            let superview: Option<Retained<NSView>> = unsafe { msg_send![&*wk, superview] };
            let Some(cv) = superview else {
                return;
            };
            let cv_bounds = cv.bounds();
            let is_flipped: Bool = unsafe { msg_send![&*cv, isFlipped] };
            let x = bounds.origin.x.as_f32() as f64;
            let y_top = bounds.origin.y.as_f32() as f64;
            let y = if is_flipped.as_bool() {
                y_top
            } else {
                (cv_bounds.size.height - y_top - h).max(0.0)
            };
            let frame_key = (x.round(), y.round(), w.round(), h.round());
            if self.last_frame != Some(frame_key) {
                wk.setFrame(NSRect::new(
                    NSPoint::new(frame_key.0, frame_key.1),
                    NSSize::new(frame_key.2, frame_key.3),
                ));
                self.last_frame = Some(frame_key);
            }
            if !self.visible {
                wk.setHidden(false);
                self.visible = true;
            }
        }

        pub(in super::super) fn hide(&mut self) {
            if let Some(wk) = self.webview.as_ref()
                && self.visible
            {
                wk.setHidden(true);
                self.visible = false;
            }
        }

        pub(in super::super) fn clear(&mut self) {
            self.hide();
            self.loaded = None;
        }
    }

    impl Drop for NativeHtmlPreview {
        fn drop(&mut self) {
            if MainThreadMarker::new().is_some()
                && let Some(wk) = self.webview.take()
            {
                wk.setHidden(true);
                wk.removeFromSuperview();
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod fallback {
    use super::*;

    #[derive(Default)]
    pub(in super::super) struct NativeHtmlPreview;

    impl NativeHtmlPreview {
        pub(in super::super) fn is_supported() -> bool {
            false
        }

        pub(in super::super) fn load(&mut self, _source: WebPreviewSource) -> bool {
            false
        }

        pub(in super::super) fn reload(&mut self) {}

        pub(in super::super) fn sync_and_show(
            &mut self,
            _bounds: Bounds<Pixels>,
            _source: &WebPreviewSource,
        ) {
        }

        pub(in super::super) fn hide(&mut self) {}

        pub(in super::super) fn clear(&mut self) {}
    }
}

#[cfg(target_os = "macos")]
pub(super) use macos::NativeHtmlPreview;
#[cfg(not(target_os = "macos"))]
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
