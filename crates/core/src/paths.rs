//! Where the app keeps its state.

use std::path::{Path, PathBuf};

use anyhow::Context;

/// Names the guard treats as the app's own control surface (self-protection): the bundle
/// identifier, which is also the state directory's name, and the app's names.
pub const PROTECTED_NAMES: &[&str] = &["me.aagedal.AgentSuperviser", "AgentSuperviser", "Agent Superviser", "agent-superviser"];

#[derive(Debug, Clone)]
pub struct Paths {
    pub data: PathBuf,
    /// What can be deleted at any time: `~/Library/Caches/<bundle id>` on macOS.
    pub cache: PathBuf,
}

impl Paths {
    pub fn new() -> anyhow::Result<Self> {
        let dirs = directories::ProjectDirs::from("me", "aagedal", "AgentSuperviser")
            .context("no home directory to keep app data in")?;
        Ok(Self { data: dirs.data_dir().to_path_buf(), cache: dirs.cache_dir().to_path_buf() })
    }

    /// Everything under `data`, the cache too.
    pub fn at(data: impl Into<PathBuf>) -> Self {
        let data = data.into();
        Self { cache: data.join("cache"), data }
    }

    pub fn models(&self) -> PathBuf {
        self.data.join("models")
    }
    /// The judge's model, apart from the chat models so it is never offered as one.
    pub fn judge_model(&self) -> PathBuf {
        self.data.join("judge")
    }
    pub fn journal(&self) -> PathBuf {
        self.data.join("guard").join("calls.jsonl")
    }
    pub fn logs(&self) -> PathBuf {
        self.data.join("logs")
    }
    /// The key harnesses send to the guard. OpenCode reads it with `{file:…}`.
    pub fn local_api_key(&self) -> PathBuf {
        self.data.join("keys").join("local-api-key")
    }
    /// A per-project guard API key file bound to `project_id` so sandboxed processes cannot drop
    /// `/projects/<id>` or impersonate another project.
    pub fn project_api_key(&self, project_id: &str) -> PathBuf {
        let sanitized: String = project_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            .collect();
        let safe = if sanitized.is_empty() { "default" } else { sanitized.as_str() };
        self.data.join("keys").join(format!("project-{safe}.key"))
    }
    /// The key the guard sends to llama-server, which no one else is given.
    pub fn upstream_api_key(&self) -> PathBuf {
        self.data.join("keys").join("upstream-api-key")
    }
    /// The guard's Unix socket for Linux VMs. Socket paths are short (macOS `sun_path` max is
    /// 103 bytes), so a long home folder falls back to a short hashed socket name inside a
    /// per-user temporary folder (never directly inside world-writable `/tmp`).
    pub fn guard_socket(&self) -> PathBuf {
        self.short_unix_socket("guard.sock", "as")
    }

    /// The host HTTP CONNECT egress proxy's Unix socket for Linux VMs running on the internal
    /// `superviser-local` network (allowing domain-allowlisted HTTPS without exposing direct NAT).
    pub fn egress_socket(&self) -> PathBuf {
        self.short_unix_socket("egress.sock", "as-eg")
    }

    fn short_unix_socket(&self, filename: &str, prefix: &str) -> PathBuf {
        let preferred = self.data.join(filename);
        if preferred.as_os_str().len() <= 100 {
            return preferred;
        }
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(self.data.as_os_str().as_encoded_bytes());
        let tag = hex::encode(&digest[..6]);
        let name = format!("{prefix}-{tag}.sock");
        let tmp = std::env::temp_dir();
        let is_world_tmp = tmp == Path::new("/tmp")
            || tmp == Path::new("/private/tmp")
            || tmp == Path::new("/var/tmp")
            || tmp == Path::new("/private/var/tmp");
        if !is_world_tmp {
            let candidate = tmp.join(&name);
            if candidate.as_os_str().len() <= 100 {
                return candidate;
            }
        }
        #[cfg(unix)]
        {
            unsafe extern "C" {
                fn geteuid() -> u32;
            }
            // Short per-user subdirectory under /tmp (created 0o700 when binding).
            let uid = unsafe { geteuid() };
            PathBuf::from(format!("/tmp/as-{uid}")).join(name)
        }
        #[cfg(not(unix))]
        {
            tmp.join(name)
        }
    }

    /// Process ids of the model servers running, so a later run can stop them if this one dies.
    pub fn run(&self) -> PathBuf {
        self.data.join("run")
    }

    /// Which model each chat uses.
    pub fn chat_models(&self) -> PathBuf {
        self.data.join("chat-models.json")
    }

    /// Chats put away out of the chat list.
    pub fn archived_chats(&self) -> PathBuf {
        self.data.join("archived-chats.json")
    }

    /// Chats snoozed until a future Unix timestamp (`project/chat` → wake_at_unix_secs).
    pub fn snoozed_chats(&self) -> PathBuf {
        self.data.join("snoozed-chats.json")
    }

    /// Subscription threads paused by a usage limit until it resets (`project/chat` → pause).
    pub fn limit_pauses(&self) -> PathBuf {
        self.data.join("limit-pauses.json")
    }

    /// Chats pinned to the top of the sidebar.
    pub fn pinned_chats(&self) -> PathBuf {
        self.data.join("pinned-chats.json")
    }

    /// Legacy settled-chats file (`settled-chats.json`), migrated automatically into
    /// `archived-chats.json` on startup.
    pub fn settled_chats(&self) -> PathBuf {
        self.data.join("settled-chats.json")
    }

    /// Per-chat linked Git worktree assignments (`project/chat` → worktree path + branch).
    pub fn chat_worktrees(&self) -> PathBuf {
        self.data.join("chat-worktrees.json")
    }

    /// Which thread started each agent-created thread (`project/chat` → parent project + thread).
    pub fn chat_parents(&self) -> PathBuf {
        self.data.join("chat-parents.json")
    }

    /// Custom user-assigned chat thread titles (`project/chat` → title).
    pub fn chat_titles(&self) -> PathBuf {
        self.data.join("chat-titles.json")
    }

    /// Observed per-model performance statistics (decode tok/s and average tokens per task),
    /// remembered across restarts for the model picker.
    pub fn model_stats(&self) -> PathBuf {
        self.data.join("model-stats.json")
    }

    /// Persistent daily local usage history (tokens, requests, per-model totals, guard counts).
    pub fn usage_history(&self) -> PathBuf {
        self.data.join("usage-history.json")
    }

    /// Root folder where per-thread Git worktrees are checked out. Kept outside `paths.data` and
    /// `paths.cache` (which macOS Seatbelt hides from the sandbox) so sandboxed agents can read,
    /// edit, and build inside their own worktree while the main checkout stays untouched.
    pub fn worktrees_dir(&self) -> PathBuf {
        if let Some(home) = directories::BaseDirs::new().map(|d| d.home_dir().to_path_buf()) {
            home.join(".agent-superviser").join("worktrees")
        } else {
            self.data.with_file_name("agent-superviser-worktrees")
        }
    }

    /// Each model's last conversation, saved by llama-server so it needn't be read again.
    pub fn saved_conversations(&self) -> PathBuf {
        self.cache.join("conversations")
    }

    /// Cached MCP tool schemas keyed by config fingerprint so turns start on-demand with zero idle RAM.
    pub fn mcp_schema_cache(&self) -> PathBuf {
        self.cache.join("mcp-tool-schemas.json")
    }

    /// Persisted sub-agent timelines and transcripts, by project and parent chat.
    pub fn subagents_dir(&self) -> PathBuf {
        self.data.join("subagents")
    }

    /// Turn-level workspace checkpoints (git tree SHAs), by project and chat.
    pub fn checkpoints_dir(&self) -> PathBuf {
        self.data.join("checkpoints")
    }

    /// Isolated Python virtual environment managed by the app for `mlx-lm`.
    pub fn mlx_venv(&self) -> PathBuf {
        self.data.join("mlx-venv")
    }

    /// App-managed standalone `uv` executable bootstrapped on demand for MLX and Basalt setup.
    pub fn managed_uv(&self) -> PathBuf {
        #[cfg(windows)]
        {
            self.data.join("bin").join("uv.exe")
        }
        #[cfg(not(windows))]
        {
            self.data.join("bin").join("uv")
        }
    }

    /// App-managed auto-updated `llama.cpp` builds (`<data>/llama.cpp/<tag>/llama-server` + `current`).
    pub fn managed_llama_dir(&self) -> PathBuf {
        self.data.join("llama.cpp")
    }

    /// App-managed out-of-band Entropy harness sidecar builds (`<data>/entropy/<tag>/entropy` + `current`).
    pub fn managed_entropy_dir(&self) -> PathBuf {
        self.data.join("entropy")
    }

    /// App-managed on-demand Splash builds (`<data>/splash/<tag>/splash` + `current`).
    pub fn managed_splash_dir(&self) -> PathBuf {
        self.data.join("splash")
    }

    /// App-managed MoEShift builds (`<data>/moeshift/<tag>/moeshift` + `current`).
    pub fn managed_moeshift_dir(&self) -> PathBuf {
        self.data.join("moeshift")
    }

    /// App-managed on-demand Basalt builds (`<data>/basalt/<tag>/bin/basalt` + `current`).
    pub fn managed_basalt_dir(&self) -> PathBuf {
        self.data.join("basalt")
    }

    /// App-managed on-demand `kiwix-serve` sidecar (`<data>/kiwix/<version>/kiwix-serve` + `current`).
    pub fn managed_kiwix_dir(&self) -> PathBuf {
        self.data.join("kiwix")
    }

    /// Persistent Basalt conversation disk cache (`<cache>/basalt-conversations`).
    pub fn basalt_cache_dir(&self) -> PathBuf {
        self.cache.join("basalt-conversations")
    }

    /// Writable Splash prepared-model data folder (`SPLASH_DATA_DIR`).
    pub fn splash_data_dir(&self) -> PathBuf {
        self.data.join("splash-data")
    }

    /// Persistent Splash SSD prefix cache (`~/Library/Caches/<bundle id>/splash-prefix-cache`).
    pub fn splash_prefix_cache(&self) -> PathBuf {
        self.cache.join("splash-prefix-cache")
    }

    /// Persisted weekly runtime auto-update check state (`llama.cpp` + MLX).
    pub fn runtime_updates_state(&self) -> PathBuf {
        self.data.join("runtime-updates.json")
    }

    /// Persisted app self-update check state (`<data>/app-update.json`).
    pub fn app_update_state(&self) -> PathBuf {
        self.data.join("app-update.json")
    }

    /// Staging cache directory for downloaded app update installers (`<cache>/app-update`).
    pub fn app_update_cache_dir(&self) -> PathBuf {
        self.cache.join("app-update")
    }

    /// Offline Kiwix ZIM knowledge libraries (`<data>/knowledge/<key>/<release>/<file>.zim`).
    pub fn knowledge(&self) -> PathBuf {
        self.data.join("knowledge")
    }

    /// Offline Agent Guide / Skill Packs (`<data>/knowledge/packs/<key>/`).
    pub fn knowledge_packs_dir(&self) -> PathBuf {
        self.knowledge().join("packs")
    }

    /// Persisted offline knowledge library catalog, active snapshots, and update settings.
    pub fn knowledge_state(&self) -> PathBuf {
        self.knowledge().join("state.json")
    }

    /// Persisted per-chat offline knowledge citations (`<data>/knowledge/citations/<project>/<chat>.json`).
    pub fn knowledge_citations_dir(&self) -> PathBuf {
        self.knowledge().join("citations")
    }

    /// Per-turn token stats saved with built-in harness chats.
    pub fn turn_stats_dir(&self) -> PathBuf {
        self.data.join("turn_stats")
    }

    /// Local speech-to-text models (Whisper GGML, Parakeet ONNX, Silero VAD) and settings.
    pub fn speech(&self) -> PathBuf {
        self.data.join("speech")
    }

    /// Directory containing downloaded STT and VAD models (`<data>/speech/models/<id>/`).
    pub fn speech_models(&self) -> PathBuf {
        self.speech().join("models")
    }

    /// Persisted speech settings (active model, language, VAD toggle, capture preferences).
    pub fn speech_state(&self) -> PathBuf {
        self.speech().join("state.json")
    }

    /// Persisted live RSS news feeds and weather tool settings (`<data>/feeds/state.json`).
    pub fn feeds_state(&self) -> PathBuf {
        self.data.join("feeds").join("state.json")
    }

    pub fn settings(&self) -> PathBuf {
        self.data.join("settings.json")
    }
}

/// A program bundled with the app (Tauri puts them beside its executable, in the `.app`'s
/// `Contents/MacOS` and in `target/<profile>` when developing).
pub fn bundled(name: &str) -> Option<PathBuf> {
    let program = bundled_dir()?.join(name);
    program.is_file().then_some(program)
}

/// A folder bundled with the app: in the `.app`'s `Contents/Resources/<folder>`, or beside
/// the executable when developing.
pub fn bundled_folder(folder: &str) -> Option<PathBuf> {
    let dir = bundled_dir()?;
    [dir.join("../Resources").join(folder), dir.join(folder)].into_iter().find(|p| p.is_dir())
}

/// A program bundled with the app in a folder of its own (with the libraries it needs): in the
/// `.app`'s `Contents/Resources/<folder>`, or beside the executable when developing.
pub fn bundled_in(folder: &str, name: &str) -> Option<PathBuf> {
    let dir = bundled_dir()?;
    [dir.join("../Resources").join(folder).join(name), dir.join(folder).join(name)].into_iter().find(|p| p.is_file())
}

/// Finds a program on `PATH`, falling back to the user's login-shell `PATH` and common
/// Homebrew / local bin folders (needed when launched from Finder on macOS, where `PATH`
/// only contains `/usr/bin:/bin`).
pub fn find_program(name: &str) -> Option<PathBuf> {
    which::which(name).ok().or_else(|| crate::sandbox::seatbelt::find_binary(name))
}

/// The folder the app's executable and its bundled programs are in.
pub fn bundled_dir() -> Option<PathBuf> {
    std::env::current_exe().ok()?.parent().map(Path::to_path_buf)
}

/// Creates `dir` (and any missing parents) readable by the owner only.
pub fn private_dir(dir: &Path) -> std::io::Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("refusing to follow symlink for private dir {}", dir.display()),
            ));
        }
        if !meta.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("{} exists and is not a directory", dir.display()),
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
        return Ok(());
    }
    let mut to_restrict = Vec::new();
    let mut cur = Some(dir);
    while let Some(p) = cur {
        if p.as_os_str().is_empty() || p.exists() {
            break;
        }
        to_restrict.push(p.to_path_buf());
        cur = p.parent();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o700);
        for created in &to_restrict {
            let _ = std::fs::set_permissions(created, perms.clone());
        }
        std::fs::set_permissions(dir, perms)?;
    }
    #[cfg(not(unix))]
    let _ = to_restrict;
    Ok(())
}

/// Writes `contents` to `path` readable by the owner only, replacing it atomically.
pub fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        private_dir(parent)?;
    }
    let mut nonce = [0u8; 8];
    getrandom::fill(&mut nonce).map_err(|e| std::io::Error::other(e.to_string()))?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = path.with_file_name(format!(".{name}.{}.{}.tmp", std::process::id(), hex::encode(nonce)));
    let write_result = (|| -> std::io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&tmp)?;
        std::io::Write::write_all(&mut file, contents)?;
        std::io::Write::flush(&mut file)?;
        Ok(())
    })();
    if let Err(e) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}
