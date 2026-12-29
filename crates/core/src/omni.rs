//! Full-duplex Omni-modal sidecar runtime (`OpenBMB/llama.cpp-omni` — `llama-omni-server`)
//! for native local audio+vision streaming models such as **MiniCPM-o 5.5** (`openbmb/MiniCPM-o-5_5-gguf`).
//!
//! Follows the same supervision & resolution conventions as `moeshift.rs` and `runtime.rs`:
//! - Resolves `llama-omni-server` via `SUPERVISER_OMNI_SERVER`, app bundle resources,
//!   app-managed builds (`<data>/runtimes/llama.cpp-omni/`), or `PATH`.
//! - Supports optional external endpoint override via `SUPERVISER_OMNI_URL` (for users already
//!   running `llama-omni-server` or `vllm-omni` locally).
//! - Discovers local MiniCPM-o GGUF model folders in `<data>/models/`, Hugging Face cache,
//!   LM Studio, and `SUPERVISER_OMNI_MODEL_DIR`.
//! - Supervises `llama-omni-server` on a loopback-only ephemeral port with process-group cleanup.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

use crate::paths::Paths;
use crate::runtime::{format_log_tail_snippet, kill_process_group_sync, stop_child_group};

/// Overrides where the `llama-omni-server` executable is found.
pub const BINARY_ENV: &str = "SUPERVISER_OMNI_SERVER";

/// Optional override pointing directly at an already-running local `llama-omni-server` URL
/// (e.g. `http://127.0.0.1:19080`). Must be a loopback URL to preserve strict local privacy.
pub const EXTERNAL_URL_ENV: &str = "SUPERVISER_OMNI_URL";

/// Optional explicit MiniCPM-o GGUF model directory override.
pub const MODEL_DIR_ENV: &str = "SUPERVISER_OMNI_MODEL_DIR";

/// Official Hugging Face GGUF repo for MiniCPM-o 5.5.
pub const MINICPM_O_5_5_GGUF_REPO: &str = "openbmb/MiniCPM-o-5_5-gguf";

/// Upstream GitHub repository for the pure-C++ omni inference server.
pub const LLAMA_CPP_OMNI_REPO: &str = "https://github.com/OpenBMB/llama.cpp-omni.git";

const BUNDLED_FOLDER: &str = "llama.cpp-omni";

/// Resolved `llama-omni-server` binary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OmniRuntimeInfo {
    pub path: PathBuf,
    pub source: String,
}

/// Discovered local MiniCPM-o GGUF model directory ready for `llama-omni-server`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OmniModelInfo {
    pub name: String,
    pub dir: PathBuf,
    pub gguf_file: PathBuf,
    pub size_bytes: u64,
    pub has_audio_encoder: bool,
    pub has_vision_encoder: bool,
}

/// Overall Phase 2 Omni Full-Duplex readiness snapshot shown to the UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OmniStatus {
    pub runtime: Option<OmniRuntimeInfo>,
    pub external_url: Option<String>,
    pub models: Vec<OmniModelInfo>,
}

impl OmniStatus {
    /// Returns `true` when either an external loopback server URL or a local binary + model exist.
    pub fn is_ready(&self) -> bool {
        self.external_url.is_some() || (self.runtime.is_some() && !self.models.is_empty())
    }
}

/// Returns a validated loopback-only `SUPERVISER_OMNI_URL` if configured.
pub fn external_omni_url() -> Option<String> {
    let raw = std::env::var(EXTERNAL_URL_ENV).ok()?;
    let trimmed = raw.trim().trim_end_matches('/').to_string();
    if is_loopback_http_url(&trimmed) {
        Some(trimmed)
    } else {
        tracing::warn!(
            "ignoring non-loopback {EXTERNAL_URL_ENV} value `{trimmed}` to keep audio local"
        );
        None
    }
}

/// Validates that a URL targets strictly loopback HTTP(S) (`127.0.0.1`, `localhost`, `[::1]`).
pub fn is_loopback_http_url(raw: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(raw.trim()) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    url.host_str().is_some_and(|h| {
        h.eq_ignore_ascii_case("localhost") || h == "127.0.0.1" || h == "[::1]"
    })
}

/// Directory where Agent Superviser stores its app-managed `llama-omni-server` build.
pub fn managed_runtime_dir(paths: &Paths) -> PathBuf {
    paths.data.join("runtimes").join(BUNDLED_FOLDER)
}

/// Resolves the `llama-omni-server` executable if available on this machine.
pub fn resolve_omni_server(paths: &Paths) -> Option<OmniRuntimeInfo> {
    let bin_name = if cfg!(windows) {
        "llama-omni-server.exe"
    } else {
        "llama-omni-server"
    };

    if let Ok(env_path) = std::env::var(BINARY_ENV) {
        let p = PathBuf::from(env_path.trim());
        if p.is_file() {
            return Some(OmniRuntimeInfo {
                path: p,
                source: format!("env ({BINARY_ENV})"),
            });
        }
    }

    // Bundled inside macOS .app (`Contents/Resources/llama.cpp-omni/llama-omni-server`).
    if let Ok(exe) = std::env::current_exe()
        && let Some(macos_dir) = exe.parent()
    {
        let bundled = macos_dir
            .join("../Resources")
            .join(BUNDLED_FOLDER)
            .join(bin_name);
        if bundled.is_file() {
            return Some(OmniRuntimeInfo {
                path: bundled,
                source: "bundled".into(),
            });
        }
    }

    // App-managed build under `<data>/runtimes/llama.cpp-omni/`.
    let managed = managed_runtime_dir(paths).join(bin_name);
    if managed.is_file() {
        return Some(OmniRuntimeInfo {
            path: managed,
            source: "managed".into(),
        });
    }

    // PATH fallback.
    if let Ok(found) = which::which(bin_name) {
        return Some(OmniRuntimeInfo {
            path: found,
            source: "PATH".into(),
        });
    }

    None
}

/// Scans standard local model locations for MiniCPM-o GGUF model folders (preferring 5.5 over 4.5).
pub fn discover_omni_models(paths: &Paths) -> Vec<OmniModelInfo> {
    let mut candidates: Vec<PathBuf> = Vec::new();

    if let Ok(env_dir) = std::env::var(MODEL_DIR_ENV) {
        let p = PathBuf::from(env_dir.trim());
        if p.is_dir() {
            candidates.push(p);
        }
    }

    // 1. Agent Superviser's own models dir
    collect_minicpm_dirs(&paths.models(), 3, &mut candidates);

    // 2. Hugging Face Hub cache (`~/.cache/huggingface/hub/models--openbmb--MiniCPM-o*`)
    if let Some(home) = directories::BaseDirs::new().map(|b| b.home_dir().to_path_buf()) {
        let hf_hub = std::env::var("HF_HOME")
            .map(|h| PathBuf::from(h).join("hub"))
            .unwrap_or_else(|_| home.join(".cache/huggingface/hub"));
        if let Ok(entries) = std::fs::read_dir(&hf_hub) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                if name.contains("minicpm-o") {
                    let snaps = entry.path().join("snapshots");
                    if let Ok(snaps_rd) = std::fs::read_dir(&snaps) {
                        for snap in snaps_rd.flatten() {
                            if snap.path().is_dir() {
                                candidates.push(snap.path());
                            }
                        }
                    }
                }
            }
        }
        // LM Studio / llama.cpp cache folders
        collect_minicpm_dirs(&home.join(".lmstudio/models"), 3, &mut candidates);
        collect_minicpm_dirs(&home.join("Library/Caches/llama.cpp"), 2, &mut candidates);
    }

    let mut seen_dirs = std::collections::HashSet::new();
    let mut found = Vec::new();
    for dir in candidates {
        let canon = std::fs::canonicalize(&dir).unwrap_or(dir);
        if !seen_dirs.insert(canon.clone()) {
            continue;
        }
        if let Some(info) = inspect_omni_model_dir(&canon) {
            found.push(info);
        }
    }

    // Prefer MiniCPM-o 5.5 first, then larger quants (higher fidelity).
    found.sort_by(|a, b| {
        let a_55 = a.name.to_ascii_lowercase().contains("5.5")
            || a.name.to_ascii_lowercase().contains("5_5");
        let b_55 = b.name.to_ascii_lowercase().contains("5.5")
            || b.name.to_ascii_lowercase().contains("5_5");
        b_55.cmp(&a_55).then_with(|| b.size_bytes.cmp(&a.size_bytes))
    });
    found
}

fn collect_minicpm_dirs(root: &Path, max_depth: usize, out: &mut Vec<PathBuf>) {
    if max_depth == 0 || !root.is_dir() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let lower = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if lower.contains("minicpm-o") || lower.contains("minicpm_o") {
            out.push(path);
        } else {
            collect_minicpm_dirs(&path, max_depth - 1, out);
        }
    }
}

fn inspect_omni_model_dir(dir: &Path) -> Option<OmniModelInfo> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut main_gguf: Option<(PathBuf, u64)> = None;
    let mut has_audio = false;
    let mut has_vision = false;

    let mut stack = vec![(dir.to_path_buf(), 0usize)];
    while let Some((cur, depth)) = stack.pop() {
        if depth > 2 {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(&cur) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                let dname = entry.file_name().to_string_lossy().to_ascii_lowercase();
                if matches!(dname.as_str(), "audio" | "apm") {
                    has_audio = true;
                } else if matches!(dname.as_str(), "vision" | "vpm") {
                    has_vision = true;
                }
                stack.push((p, depth + 1));
                continue;
            }
            if !p.is_file() {
                continue;
            }
            let fname = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if !fname.ends_with(".gguf") {
                continue;
            }
            // `fs::metadata` follows symlinks (Hugging Face cache snapshots link into `blobs/`);
            // `DirEntry::metadata` would report the link's own few-byte size on Unix.
            let size = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
            if fname.contains("audio") || fname.contains("apm") {
                has_audio = true;
                continue;
            }
            if fname.contains("mmproj") || fname.contains("vision") || fname.contains("vpm") {
                has_vision = true;
                continue;
            }
            if fname.contains("tts") || fname.contains("token2wav") || fname.contains("vocoder") {
                continue;
            }
            // Largest non-projector GGUF is the main LLM backbone.
            if main_gguf.as_ref().is_none_or(|(_, best)| size > *best) {
                main_gguf = Some((p, size));
            }
        }
    }
    drop(entries);

    let (gguf_file, size_bytes) = main_gguf?;
    // Require at least 1 GB for an actual MiniCPM-o backbone (filters tiny draft/test files).
    if size_bytes < 1_000_000_000 {
        return None;
    }
    let name_src = gguf_file
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("MiniCPM-o");
    let display_name = if name_src.to_ascii_lowercase().contains("5_5")
        || name_src.to_ascii_lowercase().contains("5.5")
    {
        format!("MiniCPM-o 5.5 ({name_src})")
    } else {
        name_src.to_string()
    };

    Some(OmniModelInfo {
        name: display_name,
        dir: dir.to_path_buf(),
        gguf_file,
        size_bytes,
        has_audio_encoder: has_audio,
        has_vision_encoder: has_vision,
    })
}

/// Returns the current Phase 2 Omni Full-Duplex availability snapshot.
pub fn status(paths: &Paths) -> OmniStatus {
    OmniStatus {
        runtime: resolve_omni_server(paths),
        external_url: external_omni_url(),
        models: discover_omni_models(paths),
    }
}

/// Builds and installs `llama-omni-server` from `OpenBMB/llama.cpp-omni` into
/// `<data>/runtimes/llama.cpp-omni/` using `git` + `cmake` (Metal auto-enabled on macOS).
pub async fn install_omni_runtime(paths: &Paths) -> anyhow::Result<OmniRuntimeInfo> {
    let dest_dir = managed_runtime_dir(paths);
    let src_dir = paths.data.join("tmp").join("llama-cpp-omni-src");
    tokio::task::spawn_blocking(move || -> anyhow::Result<OmniRuntimeInfo> {
        if which::which("git").is_err() {
            bail!("`git` is required to clone OpenBMB/llama.cpp-omni.");
        }
        if which::which("cmake").is_err() {
            bail!("`cmake` is required to build llama-omni-server (install via `brew install cmake`).");
        }
        std::fs::create_dir_all(&dest_dir)
            .with_context(|| format!("creating {}", dest_dir.display()))?;
        if let Some(parent) = src_dir.parent() {
            std::fs::create_dir_all(parent)?;
        }

        if src_dir.join(".git").exists() {
            let st = std::process::Command::new("git")
                .args(["pull", "--ff-only"])
                .current_dir(&src_dir)
                .status()
                .context("updating OpenBMB/llama.cpp-omni checkout")?;
            if !st.success() {
                tracing::warn!("git pull failed on llama.cpp-omni; continuing with existing checkout");
            }
        } else {
            let _ = std::fs::remove_dir_all(&src_dir);
            let out = std::process::Command::new("git")
                .args(["clone", "--depth", "1", "--recursive", LLAMA_CPP_OMNI_REPO])
                .arg(&src_dir)
                .output()
                .context("cloning OpenBMB/llama.cpp-omni")?;
            if !out.status.success() {
                bail!(
                    "git clone failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
        }

        let build_dir = src_dir.join("build");
        let cfg_out = std::process::Command::new("cmake")
            .args(["-B"])
            .arg(&build_dir)
            .args(["-DCMAKE_BUILD_TYPE=Release"])
            .current_dir(&src_dir)
            .output()
            .context("configuring llama.cpp-omni with cmake")?;
        if !cfg_out.status.success() {
            bail!(
                "cmake configure failed: {}",
                String::from_utf8_lossy(&cfg_out.stderr).trim()
            );
        }

        let jobs = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .to_string();
        let build_out = std::process::Command::new("cmake")
            .args(["--build"])
            .arg(&build_dir)
            .args(["--target", "llama-omni-server", "-j", &jobs])
            .current_dir(&src_dir)
            .output()
            .context("building llama-omni-server")?;
        if !build_out.status.success() {
            bail!(
                "cmake build failed: {}",
                String::from_utf8_lossy(&build_out.stderr).trim()
            );
        }

        let bin_name = if cfg!(windows) {
            "llama-omni-server.exe"
        } else {
            "llama-omni-server"
        };
        let built_bin = [
            build_dir.join("bin").join(bin_name),
            build_dir.join("bin/Release").join(bin_name),
            build_dir.join(bin_name),
        ]
        .into_iter()
        .find(|p| p.is_file())
        .ok_or_else(|| anyhow::anyhow!("Built binary `{bin_name}` not found in build output."))?;

        // Copy executable + any sibling shared libraries (`.dylib` / `.so` / `.dll`).
        let bin_dir = built_bin.parent().unwrap_or(&build_dir);
        if let Ok(entries) = std::fs::read_dir(bin_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if !p.is_file() {
                    continue;
                }
                let fname = entry.file_name().to_string_lossy().to_string();
                let is_lib = fname.ends_with(".dylib")
                    || fname.ends_with(".so")
                    || fname.contains(".so.")
                    || fname.ends_with(".dll")
                    || fname.ends_with(".metallib");
                if is_lib {
                    let _ = std::fs::copy(&p, dest_dir.join(&fname));
                }
            }
        }
        let dest_bin = dest_dir.join(bin_name);
        std::fs::copy(&built_bin, &dest_bin)
            .with_context(|| format!("copying {} to {}", built_bin.display(), dest_bin.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dest_bin, std::fs::Permissions::from_mode(0o755));
        }

        Ok(OmniRuntimeInfo {
            path: dest_bin,
            source: "managed".into(),
        })
    })
    .await
    .context("llama-omni-server build worker panicked")?
}

/// Supervised local `llama-omni-server` process bound strictly to `127.0.0.1`.
pub struct OmniServer {
    child: tokio::process::Child,
    pub port: u16,
    pub base_url: String,
    pub log_path: PathBuf,
}

impl OmniServer {
    /// Spawns `llama-omni-server` on an ephemeral loopback port and waits until `/health` responds.
    pub async fn start(binary: &Path, log_path: PathBuf) -> anyhow::Result<Self> {
        let port = pick_ephemeral_loopback_port()?;
        if let Some(parent) = log_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let log_file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .with_context(|| format!("opening {}", log_path.display()))?;
        let stderr_file = log_file.try_clone()?;

        let mut cmd = tokio::process::Command::new(binary);
        cmd.args(["--host", "127.0.0.1", "--port", &port.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(stderr_file))
            .kill_on_drop(true);
        if let Some(bin_dir) = binary.parent() {
            cmd.current_dir(bin_dir);
        }
        #[cfg(unix)]
        {
            cmd.process_group(0);
        }

        let mut child = cmd
            .spawn()
            .with_context(|| format!("spawning {}", binary.display()))?;

        let base_url = format!("http://127.0.0.1:{port}");
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()?;

        let deadline = Instant::now() + Duration::from_secs(30);
        let mut ready = false;
        while Instant::now() < deadline {
            if let Some(exit) = child.try_wait()? {
                let tail = format_log_tail_snippet(&log_path).unwrap_or_default();
                bail!("llama-omni-server exited early ({exit}):\n{tail}");
            }
            for probe in [format!("{base_url}/health"), format!("{base_url}/v1/health")] {
                if let Ok(resp) = client.get(&probe).send().await
                    && (resp.status().is_success() || resp.status().as_u16() == 503)
                {
                    ready = true;
                    break;
                }
            }
            if ready {
                break;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        if !ready {
            let pgid = child.id();
            stop_child_group(&mut child, pgid).await;
            let tail = format_log_tail_snippet(&log_path).unwrap_or_default();
            bail!("llama-omni-server did not become ready in time:\n{tail}");
        }

        Ok(Self {
            child,
            port,
            base_url,
            log_path,
        })
    }

    pub async fn stop(&mut self) {
        let pgid = self.child.id();
        stop_child_group(&mut self.child, pgid).await;
    }
}

impl Drop for OmniServer {
    fn drop(&mut self) {
        kill_process_group_sync(self.child.id());
    }
}

fn pick_ephemeral_loopback_port() -> anyhow::Result<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .context("binding ephemeral loopback port for llama-omni-server")?;
    Ok(listener.local_addr()?.port())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn detects_backbone_symlinked_from_hf_cache_blobs() {
        let root = std::env::temp_dir().join(format!("superviser-omni-hf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let blobs = root.join("blobs");
        let snap = root.join("snapshots").join("abc123");
        std::fs::create_dir_all(&blobs).unwrap();
        std::fs::create_dir_all(&snap).unwrap();
        // Sparse, so it takes no real disk space.
        let blob = blobs.join("deadbeef");
        std::fs::File::create(&blob).unwrap().set_len(1_200_000_000).unwrap();
        std::os::unix::fs::symlink(&blob, snap.join("MiniCPM-o-4_5-Q4_K_M.gguf")).unwrap();

        let info = inspect_omni_model_dir(&snap);
        let _ = std::fs::remove_dir_all(&root);
        let info = info.expect("symlinked backbone should be detected");
        assert_eq!(info.size_bytes, 1_200_000_000);
    }

    #[test]
    fn loopback_url_validator_rejects_remote_hosts() {
        assert!(is_loopback_http_url("http://127.0.0.1:19080"));
        assert!(is_loopback_http_url("http://localhost:8040"));
        assert!(is_loopback_http_url("http://[::1]:19080"));
        assert!(!is_loopback_http_url("https://example.com:19080"));
        assert!(!is_loopback_http_url("http://192.168.1.5:19080"));
        assert!(!is_loopback_http_url("ws://127.0.0.1:19080"));
    }
}
