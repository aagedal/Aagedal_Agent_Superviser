//! The Linux VM backend: OpenCode in a Linux container on Apple's `container` (one
//! lightweight VM per container, on the Virtualization framework), sharing only the
//! project folder. Optional: projects that need macOS tools stay on the macOS sandbox.
//!
//! The image (`Containerfile`: Debian, common build tools and OpenCode at the host's
//! version) is built once per OpenCode version, on first launch: in the Terminal window, or
//! by the chat, which runs `opencode acp` in a VM of its own ([`Vm::command`]).
//! The VM sees the main folder as `/workspace`, the project's other folders under
//! `/folders` (read-only unless the project lets the agent change them), OpenCode's config
//! (read-only) and its own session state; nothing else of the Mac. Blocked programs are
//! left to the guard here. OpenCode reaches models through the guard's
//! Unix socket, which `container` forwards into the VM with its SSH-agent forwarding
//! (`--ssh` forwards whatever `SSH_AUTH_SOCK` names; the user's own agent is never
//! forwarded). A relay in the VM turns it back into `127.0.0.1:8787`. Nothing on the Mac
//! listens on the network for it, so the firewall never asks. With internet off, the VM is
//! on a host-only network.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Context;
use serde::Deserialize;

use crate::hardware::Hardware;
use crate::paths::write_private;
use crate::{opencode, secrets};

use super::{Backend, ExternalHarness, Isolation, Network, Prepared, Request, Setup, shell_quote};
use crate::project::Folder;

const CONTAINERFILE: &str = include_str!("Containerfile");
const SANDBOX_CONTAINERFILE: &str = include_str!("SandboxContainerfile");
const EXTERNAL_HARNESS_CONTAINERFILE: &str = include_str!("ExternalHarnessContainerfile");
const GIT_GUARD_C: &str = include_str!("git_guard.c");
/// Bumped whenever `Containerfile` or `git_guard.c` changes, so images are rebuilt.
const RECIPE: u32 = 7;
const SANDBOX_RECIPE: u32 = 4;
const EXTERNAL_HARNESS_RECIPE: u32 = 2;
const IMAGE: &str = "agent-superviser/opencode";
const SANDBOX_IMAGE: &str = "agent-superviser/sandbox";
const EXTERNAL_HARNESS_IMAGE: &str = "agent-superviser/external-harness";
/// The OpenCode version used when the host's can't be read.
const DEFAULT_OPENCODE: &str = "2.3.2";
/// The host-only network used when internet is off.
const LOCAL_NETWORK: &str = "superviser-local";
const HOME: &str = "/home/agent";
/// Where the relay in the VM serves the guard.
const GUARD_IN_VM: &str = "http://127.0.0.1:8787";
/// Where the main folder appears in the VM.
const WORKSPACE: &str = "/workspace";
/// Where the project's other folders appear in the VM.
const FOLDERS_IN_VM: &str = "/folders";

/// The first macOS major version Apple's `container` supports.
const MIN_MACOS: u32 = 26;
/// Folders not worth searching for project markers.
const SKIPPED: &[&str] = &[".git", "node_modules", "target", "build", "dist", ".build", "Pods", "DerivedData", ".venv"];
const APPLE_PLATFORMS: &[&str] = &[".iOS(", ".macOS(", ".tvOS(", ".watchOS(", ".visionOS(", ".macCatalyst("];

/// Apple's releases of `container`.
pub const RELEASES: &str = "https://github.com/apple/container/releases/latest";
const LATEST_API: &str = "https://api.github.com/repos/apple/container/releases/latest";
/// The installer Apple signs and notarizes (not the unsigned one or debug symbols).
const SIGNED_INSTALLER: &str = "-installer-signed.pkg";
/// Maximum downloaded `.pkg` size accepted for Apple `container` (512 MiB).
const MAX_INSTALLER_BYTES: u64 = 512 << 20;

#[derive(Deserialize)]
struct Release {
    #[serde(default)]
    tag_name: String,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
}

/// Resolved signed macOS installer asset from Apple's `container` GitHub Releases.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerInstallerAsset {
    pub version: String,
    pub filename: String,
    pub url: String,
}

fn is_trusted_container_download_url(url: &str) -> bool {
    url.starts_with("https://github.com/apple/container/releases/download/")
}

fn is_trusted_github_redirect_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    h == "github.com"
        || h == "objects.githubusercontent.com"
        || h == "release-assets.githubusercontent.com"
        || h.ends_with(".githubusercontent.com")
}

/// Locates Apple's `container` binary on `PATH` or at its default `.pkg` install location
/// (`/usr/local/bin/container`), so a freshly installed `.pkg` is detected immediately without
/// restarting Agent Superviser.
pub fn find_container_binary() -> Option<PathBuf> {
    crate::paths::find_program("container").or_else(|| {
        let default_bin = PathBuf::from("/usr/local/bin/container");
        default_bin.is_file().then_some(default_bin)
    })
}

/// Resolves the latest Apple-signed `-installer-signed.pkg` release asset metadata.
pub async fn latest_installer_asset() -> anyhow::Result<ContainerInstallerAsset> {
    let client = reqwest::Client::builder()
        .user_agent(concat!("agent-superviser/", env!("CARGO_PKG_VERSION")))
        .https_only(true)
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(20))
        .build()?;
    let release: Release = client
        .get(LATEST_API)
        .send()
        .await
        .context("fetching latest Apple container release")?
        .error_for_status()
        .context("GitHub releases API returned an error")?
        .json()
        .await
        .context("parsing Apple container release JSON")?;
    let asset = release
        .assets
        .into_iter()
        .find(|a| a.name.ends_with(SIGNED_INSTALLER))
        .context("no signed macOS `.pkg` installer found in latest Apple container release")?;
    anyhow::ensure!(
        crate::managed::is_safe_asset_name(&asset.name),
        "unsafe installer filename: {}",
        asset.name
    );
    anyhow::ensure!(
        is_trusted_container_download_url(&asset.browser_download_url),
        "untrusted installer download URL: {}",
        asset.browser_download_url
    );
    let version = if release.tag_name.trim().is_empty() {
        "latest".to_string()
    } else {
        release.tag_name.trim().to_string()
    };
    Ok(ContainerInstallerAsset {
        version,
        filename: asset.name,
        url: asset.browser_download_url,
    })
}

/// The download link of the latest signed `container` installer, else the release page.
pub async fn installer_url() -> String {
    latest_installer_asset()
        .await
        .map(|a| a.url)
        .unwrap_or_else(|_| RELEASES.to_string())
}

/// Validates `/usr/sbin/pkgutil --check-signature` stdout to ensure the `.pkg` carries a valid
/// trusted Apple Developer distribution signature (rejecting unsigned or tampered packages).
pub fn validate_pkgutil_signature_output(output: &str) -> anyhow::Result<()> {
    let lower = output.to_ascii_lowercase();
    let has_trusted_status = lower.contains("status: signed by a developer certificate issued by apple for distribution")
        || (lower.contains("status: signed") && lower.contains("trusted by macos"));
    let has_apple_chain = lower.contains("developer id installer:")
        && lower.contains("apple root ca");
    anyhow::ensure!(
        has_trusted_status && has_apple_chain,
        "installer package failed Apple signature verification"
    );
    Ok(())
}

/// Verifies that `pkg_path` has a valid Apple-trusted Developer ID Installer signature via
/// `/usr/sbin/pkgutil --check-signature`.
pub fn verify_signed_pkg(pkg_path: &Path) -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    {
        let out = Command::new("/usr/sbin/pkgutil")
            .arg("--check-signature")
            .arg(pkg_path)
            .output()
            .with_context(|| format!("running pkgutil --check-signature on {}", pkg_path.display()))?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        anyhow::ensure!(
            out.status.success(),
            "pkgutil signature check failed: {}",
            stderr.trim()
        );
        validate_pkgutil_signature_output(&stdout)?;
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pkg_path;
        anyhow::bail!("Apple container installer verification is only supported on macOS")
    }
}

/// Downloads the latest Apple-signed `container-*-installer-signed.pkg` into a private staging
/// folder under `paths.data/sandbox/installer/`, verifies its Apple Developer ID signature via
/// `pkgutil --check-signature`, and returns `(version, verified_pkg_path)`.
pub async fn download_and_verify_installer(
    paths: &crate::paths::Paths,
    on_progress: impl Fn(u64, Option<u64>) + Send + 'static,
) -> anyhow::Result<(String, PathBuf)> {
    use futures_util::StreamExt;
    use std::io::Write;

    let asset = latest_installer_asset().await?;
    let installer_dir = paths.data.join("sandbox").join("installer");
    crate::paths::private_dir(&installer_dir)?;
    let part_path = installer_dir.join(format!("{}.part", asset.filename));
    let final_path = installer_dir.join(&asset.filename);
    let _ = std::fs::remove_file(&part_path);

    let redirect_policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 6 {
            return attempt.error("too many redirects");
        }
        let url = attempt.url();
        if url.scheme() != "https" {
            return attempt.error("non-HTTPS redirect rejected");
        }
        if !url
            .host_str()
            .is_some_and(is_trusted_github_redirect_host)
        {
            return attempt.error("redirect to untrusted host rejected");
        }
        attempt.follow()
    });
    let client = reqwest::Client::builder()
        .user_agent(concat!("agent-superviser/", env!("CARGO_PKG_VERSION")))
        .https_only(true)
        .redirect(redirect_policy)
        .connect_timeout(std::time::Duration::from_secs(15))
        .timeout(std::time::Duration::from_secs(300))
        .build()?;

    let resp = client
        .get(&asset.url)
        .send()
        .await
        .context("downloading Apple container installer")?
        .error_for_status()
        .context("Apple container installer download failed")?;
    let total = resp.content_length();
    if let Some(len) = total {
        anyhow::ensure!(
            len <= MAX_INSTALLER_BYTES,
            "installer exceeds maximum allowed size ({MAX_INSTALLER_BYTES} bytes)"
        );
    }

    let mut file = {
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).write(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        opts.open(&part_path)
            .with_context(|| format!("creating {}", part_path.display()))?
    };

    let mut downloaded: u64 = 0;
    let mut stream = resp.bytes_stream();
    let download_res: anyhow::Result<()> = async {
        while let Some(chunk) = stream.next().await {
            let bytes = chunk.context("reading installer download stream")?;
            downloaded = downloaded.saturating_add(bytes.len() as u64);
            anyhow::ensure!(
                downloaded <= MAX_INSTALLER_BYTES,
                "installer download exceeded maximum allowed size"
            );
            file.write_all(&bytes)
                .context("writing installer download")?;
            on_progress(downloaded, total);
        }
        file.flush().context("flushing installer download")?;
        Ok(())
    }
    .await;
    drop(file);
    if let Err(e) = download_res {
        let _ = std::fs::remove_file(&part_path);
        return Err(e);
    }

    let verify_path = part_path.clone();
    let verify_res = tokio::task::spawn_blocking(move || verify_signed_pkg(&verify_path))
        .await
        .context("signature verification worker panicked")?;
    if let Err(e) = verify_res {
        let _ = std::fs::remove_file(&part_path);
        return Err(e);
    }

    std::fs::rename(&part_path, &final_path).with_context(|| {
        format!(
            "moving verified installer {} -> {}",
            part_path.display(),
            final_path.display()
        )
    })?;
    Ok((asset.version, final_path))
}

/// Opens a verified Apple `container` `.pkg` directly in macOS Installer.app.
pub fn open_installer_pkg(pkg_path: &Path) -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    {
        let status = Command::new("/usr/bin/open")
            .arg(pkg_path)
            .status()
            .context("launching macOS Installer")?;
        anyhow::ensure!(status.success(), "macOS Installer failed to open");
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pkg_path;
        anyhow::bail!("macOS Installer is only available on macOS")
    }
}

/// Starts Apple `container`'s system service and installs the default Linux kernel if missing.
pub fn bootstrap_system_after_install() -> anyhow::Result<()> {
    let container = find_container_binary()
        .context("Apple's `container` binary was not found after installation")?;
    run(&container, &["system", "start", "--enable-kernel-install"])?;
    Ok(())
}

/// Whether `container` is missing on an Apple Silicon Mac running macOS 26+ (eligible for 1-click
/// in-app download & installation).
pub fn can_auto_install() -> bool {
    tool_missing()
}

/// Whether `container` is missing (rather than the Mac being too old for it).
fn tool_missing() -> bool {
    cfg!(all(target_os = "macos", target_arch = "aarch64"))
        && macos_major().is_some_and(|v| v >= MIN_MACOS)
        && find_container_binary().is_none()
}

pub struct LinuxVm;

fn macos_major() -> Option<u32> {
    static VERSION: OnceLock<Option<u32>> = OnceLock::new();
    *VERSION.get_or_init(|| {
        let out = std::process::Command::new("/usr/bin/sw_vers").arg("-productVersion").output().ok()?;
        String::from_utf8_lossy(&out.stdout).trim().split('.').next()?.parse().ok()
    })
}

/// Why a project needs macOS's own tools, if it does: an Xcode project or workspace,
/// CocoaPods, or a Swift package for Apple platforms (within two levels of the root).
pub fn needs_macos_tools(project: &Path) -> Option<String> {
    let mut stack = vec![(project.to_path_buf(), 0)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".xcodeproj") || name.ends_with(".xcworkspace") {
                return Some(format!("it has an Xcode project ({name})"));
            }
            if name == "Podfile" {
                return Some("it uses CocoaPods".into());
            }
            if name == "Package.swift"
                && let Ok(manifest) = std::fs::read_to_string(entry.path())
                && APPLE_PLATFORMS.iter().any(|p| manifest.contains(p))
            {
                return Some("it's a Swift package for Apple platforms".into());
            }
            if depth < 2
                && !SKIPPED.contains(&name.as_str())
                && entry.file_type().is_ok_and(|t| t.is_dir())
            {
                stack.push((entry.path(), depth + 1));
            }
        }
    }
    None
}

impl Backend for LinuxVm {
    fn isolation(&self) -> Isolation {
        Isolation::LinuxVm
    }

    fn label(&self) -> &'static str {
        "Linux VM"
    }

    fn available(&self) -> Result<(), String> {
        if !cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            return Err("needs a Mac with Apple silicon".into());
        }
        if macos_major().is_none_or(|v| v < MIN_MACOS) {
            return Err(format!("needs macOS {MIN_MACOS} or later"));
        }
        if find_container_binary().is_none() {
            return Err("needs Apple's container tool (github.com/apple/container)".into());
        }
        Ok(())
    }

    fn setup(&self) -> Option<Setup> {
        tool_missing().then_some(Setup {
            needs: "Apple's container tool",
            url: RELEASES,
            steps: &[
                "Open the downloaded installer (container-…-installer-signed.pkg) and follow it; it asks for your password.",
                "Then run `container system start` once in Terminal. It may offer to download a Linux kernel: say yes.",
            ],
        })
    }

    fn suits(&self, project: &Path) -> Result<(), String> {
        match needs_macos_tools(project) {
            Some(why) => Err(format!("{why}, which needs macOS tools")),
            None => Ok(()),
        }
    }

    fn prepare(&self, request: &Request, stem: &str) -> anyhow::Result<Prepared> {
        match request.harness {
            ExternalHarness::OpenCode => {
                let model = request.model.clone().context("start a model first: OpenCode in the VM needs one to talk to")?;
                let vm = Vm::new(request, stem, Use::Terminal)?;
                // OpenCode's config in the VM: the guard through the relay, and the running model.
                let setup = provider_setup(request.guard_path, vec![model.clone()], Some(model.alias));
                let config = vm.dir.join("config").join("opencode.json");
                write_private(&config, opencode::apply("", &setup)?.as_bytes())?;
                let c = shell_quote(&vm.container.display().to_string());
                let quoted = |args: &[String]| args.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ");
                let name = shell_quote(&vm.name(Use::Terminal));
                let command = format!(
                    "{c} system start --enable-kernel-install >/dev/null || exit 1\n\
                     if ! {c} image inspect {image} >/dev/null 2>&1; then\n\
                     \x20 echo 'First start: building the Linux environment once (a few minutes)…'\n\
                     \x20 {c} {build} || exit 1\n\
                     fi\n\
                     {c} stop {name} >/dev/null 2>&1\n\
                     SSH_AUTH_SOCK={socket} exec {c} run -it --name {name} {options} {image}",
                    image = shell_quote(&vm.image),
                    build = quoted(&vm.build_args()),
                    socket = shell_quote(&vm.socket.display().to_string()),
                    options = quoted(&vm.options),
                );
                let mut banner = vec!["OpenCode runs in a Linux VM. Only this folder is shared (as /workspace); the rest of your Mac isn't visible.".into()];
                banner.extend(vm_folders(request.related).iter().map(|(folder, target)| format!("{} is shared as {target}.", folder.path.display())));
                Ok(Prepared { banner, command, files: vec![config, vm.context.join("Containerfile")] })
            }
            ExternalHarness::Shell => {
                let vm = Vm::new(request, stem, Use::Shell)?;
                let c = shell_quote(&vm.container.display().to_string());
                let quoted = |args: &[String]| args.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ");
                let name = shell_quote(&format!("superviser-shell-{stem}"));
                let base_url = format!("{GUARD_IN_VM}{}/v1", request.guard_path);
                let anthropic_base = format!("{GUARD_IN_VM}{}", request.guard_path);
                let model_export = request
                    .model
                    .as_ref()
                    .map(|m| format!("export SUPERVISER_MODEL={}; ", shell_quote(&m.alias)))
                    .unwrap_or_default();
                let init_cmd = format!(
                    "export OPENAI_BASE_URL={base_url} ANTHROPIC_BASE_URL={anthropic_base} \
                     OPENAI_API_KEY=\"$(cat {HOME}/.config/opencode/guard-key)\" \
                     SUPERVISER_API_KEY=\"$(cat {HOME}/.config/opencode/guard-key)\" \
                     ANTHROPIC_API_KEY=\"$(cat {HOME}/.config/opencode/guard-key)\" \
                     ANTHROPIC_AUTH_TOKEN=\"$(cat {HOME}/.config/opencode/guard-key)\"; \
                     {model_export}exec /bin/bash -i",
                    base_url = shell_quote(&base_url),
                    anthropic_base = shell_quote(&anthropic_base),
                );
                let command = format!(
                    "{c} system start --enable-kernel-install >/dev/null || exit 1\n\
                     if ! {c} image inspect {image} >/dev/null 2>&1; then\n\
                     \x20 echo 'First start: building the Linux environment once (a few minutes)…'\n\
                     \x20 {c} {build} || exit 1\n\
                     fi\n\
                     {c} stop {name} >/dev/null 2>&1\n\
                     SSH_AUTH_SOCK={socket} exec {c} run -it --name {name} {options} {image} /bin/sh -c {init_cmd}",
                    image = shell_quote(&vm.image),
                    build = quoted(&vm.build_args()),
                    socket = shell_quote(&vm.socket.display().to_string()),
                    options = quoted(&vm.options),
                    init_cmd = shell_quote(&init_cmd),
                );
                let mut banner = vec![
                    "Sandboxed shell in a Linux VM. Only this folder is shared (as /workspace); the rest of your Mac isn't visible.".into(),
                    format!("Guarded project API inside VM: {base_url} (OPENAI_BASE_URL / ANTHROPIC_BASE_URL pre-configured)."),
                ];
                banner.extend(vm_folders(request.related).iter().map(|(folder, target)| format!("{} is shared as {target}.", folder.path.display())));
                Ok(Prepared { banner, command, files: vec![vm.context.join("Containerfile")] })
            }
            other => anyhow::bail!(
                "{} runs host macOS binaries and requires the macOS sandbox backend (switch this project's isolation to macOS sandbox, or open a Sandboxed Shell inside the Linux VM).",
                other.label()
            ),
        }
    }
}

/// What a VM runs OpenCode for. Each gets its own VM and session state: two VMs can't
/// safely share OpenCode's database through the shared folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Use {
    /// OpenCode's own interface, in a Terminal window.
    Terminal,
    /// `opencode acp`, behind the chat window.
    Chat,
    /// Interactive sandboxed shell in a Terminal window.
    Shell,
}

/// Names of the chat's VMs start with this.
const CHAT_PREFIX: &str = "superviser-chat-";
/// Names of containerized external subscription harness VMs start with this.
const EXTERNAL_HARNESS_PREFIX: &str = "superviser-ext-";
/// Names of ephemeral built-in harness bash VMs start with this.
const EPHEMERAL_SHELL_PREFIX: &str = "superviser-bash-";

static EPHEMERAL_SHELL_SEQ: AtomicU64 = AtomicU64::new(1);

/// The OpenCode provider settings for a VM: the guard through the relay, and the key file
/// mounted with OpenCode's config.
pub fn provider_setup(guard_path: &str, models: Vec<opencode::SetupModel>, default_model: Option<String>) -> opencode::Setup {
    opencode::Setup {
        base_url: format!("{GUARD_IN_VM}{guard_path}/v1"),
        api_key_file: PathBuf::from(format!("{HOME}/.config/opencode/guard-key")),
        models,
        default_model,
    }
}

/// A project's VM, ready to run: the image to run (built when missing), what to share and
/// how to reach the guard. The Terminal window and the chat start it the same way.
pub struct Vm {
    pub container: PathBuf,
    pub image: String,
    version: String,
    context: PathBuf,
    /// Its files on the Mac: OpenCode's config and session state.
    dir: PathBuf,
    stem: String,
    /// The guard's socket, forwarded into the VM.
    pub socket: PathBuf,
    /// `container run` options, between `run` and the image, without `--name` or terminal flags.
    pub options: Vec<String>,
}

impl Vm {
    /// Checks the project's folders, starts `container`'s services, and writes the image
    /// recipe and the key OpenCode sends the guard. `request.opencode` is passed in
    /// `OPENCODE_CONFIG_CONTENT`.
    pub fn new(request: &Request, stem: &str, purpose: Use) -> anyhow::Result<Self> {
        anyhow::ensure!(!stem.is_empty() && stem.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')), "bad VM stem");
        for folder in std::iter::once(request.project).chain(request.related.iter().map(|f| f.path.as_path())) {
            let path = folder.display().to_string();
            anyhow::ensure!(!path.contains(':') && !path.contains(','), "the Linux VM can't share {path}: its path has ':' or ','");
        }
        let container = find_container_binary().context("Apple's container tool isn't installed")?;
        run(&container, &["system", "start", "--enable-kernel-install"])?;
        let network = network_name(&container, request.network)?;

        let sandbox = request.paths.data.join("sandbox");
        let context = sandbox.join("image");
        write_private(&context.join("Containerfile"), CONTAINERFILE.as_bytes())?;
        write_private(&context.join("git_guard.c"), GIT_GUARD_C.as_bytes())?;
        let version = opencode_version();
        let image = format!("{IMAGE}:{version}-{RECIPE}");

        let dir = sandbox.join(format!("vm-{stem}"));
        let (config, state) = match purpose {
            Use::Terminal => (dir.join("config"), dir.join("state")),
            Use::Chat => (dir.join("chat-config"), dir.join("chat-state")),
            Use::Shell => (dir.join("shell-config"), dir.join("shell-state")),
        };
        let key = match request
            .guard_path
            .strip_prefix("/projects/")
            .and_then(|rest| rest.split('/').next())
            .filter(|id| !id.is_empty())
        {
            Some(project_id) => secrets::project_api_key(request.paths, project_id)?,
            None => secrets::local_api_key(request.paths)?,
        };
        write_private(&config.join("guard-key"), key.as_bytes())?;
        crate::paths::private_dir(&state)?;

        let hardware = Hardware::detect();
        let cpus = std::thread::available_parallelism().map_or(2, |n| (n.get() / 2).max(2));
        let memory_gib = (hardware.total_memory >> 30).div_ceil(4).clamp(2, 16);
        let mut options: Vec<String> = ["--rm", "--ssh", "--network", &network, "--cpus", &cpus.to_string(), "--memory", &format!("{memory_gib}G")]
            .map(String::from)
            .into();
        // The VM doesn't mount the host's global opencode.json, so never pass host MCP entries into it.
        // Also restrict `enabled_providers` to `superviser` so sandboxed OpenCode cannot bypass the guard.
        let opencode_cfg = vm_opencode_config(request.opencode);
        options.extend(["--env".into(), format!("OPENCODE_CONFIG_CONTENT={opencode_cfg}")]);
        append_path_rule_envs(&mut options, request.hidden_paths, request.write_protected_paths);
        options.extend(["--volume".into(), format!("{}:{WORKSPACE}", request.project.display())]);
        append_git_readonly_overlays(&mut options, request.project, WORKSPACE)?;
        for (folder, target) in vm_folders(request.related) {
            let readonly = if folder.writable { "" } else { ",readonly" };
            options.extend(["--mount".into(), format!("type=bind,source={},target={target}{readonly}", folder.path.display())]);
            if folder.writable {
                append_git_readonly_overlays(&mut options, &folder.path, &target)?;
            }
        }
        options.extend(["--mount".into(), format!("type=bind,source={},target={HOME}/.config/opencode,readonly", config.display())]);
        options.extend(["--volume".into(), format!("{}:{HOME}/.local/share/opencode", state.display())]);
        options.extend(["--workdir".into(), WORKSPACE.into()]);
        Ok(Self { container, image, version, context, dir, stem: stem.to_string(), socket: request.guard_socket.to_path_buf(), options })
    }

    /// The container's name for `purpose`.
    pub fn name(&self, purpose: Use) -> String {
        match purpose {
            Use::Terminal => format!("superviser-{}", self.stem),
            Use::Chat => format!("{CHAT_PREFIX}{}", self.stem),
            Use::Shell => format!("superviser-shell-{}", self.stem),
        }
    }

    /// `container` arguments that build the image.
    fn build_args(&self) -> Vec<String> {
        let containerfile = self.context.join("Containerfile").display().to_string();
        let version = format!("OPENCODE_VERSION={}", self.version);
        ["build", "--progress", "plain", "-t", &self.image, "--build-arg", &version, "-f", &containerfile, &self.context.display().to_string()].map(String::from).into()
    }

    pub fn has_image(&self) -> bool {
        Command::new(&self.container).args(["image", "inspect", &self.image]).output().is_ok_and(|out| out.status.success())
    }

    /// The command that builds the image (a few minutes, once per OpenCode version).
    pub fn build_command(&self) -> Command {
        let mut command = Command::new(&self.container);
        command.args(self.build_args());
        command
    }

    /// The command that runs `args` in the VM, its standard input and output the program's
    /// own (no terminal). The VM is named for `purpose`, after stopping one left by that name.
    pub fn command(&self, purpose: Use, args: &[&str]) -> Command {
        let name = self.name(purpose);
        stop(&self.container, &name);
        let mut command = Command::new(&self.container);
        command.args(["run", "-i", "--name", &name]).args(&self.options).arg(&self.image).args(args).env("SSH_AUTH_SOCK", &self.socket);
        command
    }
}

/// Lightweight Linux VM sandbox for the built-in harness's shell commands (no OpenCode inside).
pub struct ShellVm {
    container: PathBuf,
    image: String,
    context: PathBuf,
    options: Vec<String>,
}

impl ShellVm {
    /// Prepares the Linux VM image recipe and mount flags for `project` and `related`.
    pub fn new(
        paths: &crate::paths::Paths,
        project: &Path,
        related: &[Folder],
        network: Network,
    ) -> anyhow::Result<Self> {
        Self::new_with_rules(paths, project, related, network, &[], &[])
    }

    /// Prepares the Linux VM image recipe and mount flags for `project` and `related`, wiring
    /// `hidden_paths` and `write_protected_paths` into `superviser-git-guard`.
    pub fn new_with_rules(
        paths: &crate::paths::Paths,
        project: &Path,
        related: &[Folder],
        network: Network,
        hidden_paths: &[String],
        write_protected_paths: &[String],
    ) -> anyhow::Result<Self> {
        for folder in std::iter::once(project).chain(related.iter().map(|f| f.path.as_path())) {
            let path = folder.display().to_string();
            anyhow::ensure!(
                !path.contains(':') && !path.contains(','),
                "the Linux VM can't share {path}: its path has ':' or ','"
            );
        }
        let container = find_container_binary().context("Apple's container tool isn't installed")?;
        run(&container, &["system", "start", "--enable-kernel-install"])?;
        let net = network_name(&container, network)?;

        let context = paths.data.join("sandbox").join("harness-image");
        write_private(&context.join("Containerfile"), SANDBOX_CONTAINERFILE.as_bytes())?;
        write_private(&context.join("git_guard.c"), GIT_GUARD_C.as_bytes())?;
        let image = format!("{SANDBOX_IMAGE}:{SANDBOX_RECIPE}");

        let hardware = Hardware::detect();
        let cpus = std::thread::available_parallelism().map_or(2, |n| (n.get() / 2).max(2));
        let memory_gib = (hardware.total_memory >> 30).div_ceil(4).clamp(2, 16);
        let mut options: Vec<String> = [
            "--rm",
            "--network",
            &net,
            "--cpus",
            &cpus.to_string(),
            "--memory",
            &format!("{memory_gib}G"),
        ]
        .map(String::from)
        .into();
        append_path_rule_envs(&mut options, hidden_paths, write_protected_paths);
        options.extend(["--volume".into(), format!("{}:{WORKSPACE}", project.display())]);
        append_git_readonly_overlays(&mut options, project, WORKSPACE)?;
        for (folder, target) in vm_folders(related) {
            let readonly = if folder.writable { "" } else { ",readonly" };
            options.extend([
                "--mount".into(),
                format!("type=bind,source={},target={target}{readonly}", folder.path.display()),
            ]);
            if folder.writable {
                append_git_readonly_overlays(&mut options, &folder.path, &target)?;
            }
        }
        options.extend(["--workdir".into(), WORKSPACE.into()]);

        Ok(Self { container, image, context, options })
    }

    pub fn has_image(&self) -> bool {
        Command::new(&self.container)
            .args(["image", "inspect", &self.image])
            .output()
            .is_ok_and(|out| out.status.success())
    }

    /// Builds the lightweight Linux sandbox image if it hasn't been built yet.
    pub fn ensure_image(&self) -> anyhow::Result<()> {
        if self.has_image() {
            return Ok(());
        }
        let containerfile = self.context.join("Containerfile").display().to_string();
        let ctx = self.context.display().to_string();
        run(
            &self.container,
            &["build", "--progress", "plain", "-t", &self.image, "-f", &containerfile, &ctx],
        )?;
        Ok(())
    }

    /// Builds a uniquely named `Command` executing `shell_cmd` via `/bin/bash -lc` inside a fresh
    /// ephemeral VM, returning `(vm_name, command)` so callers can explicitly `stop_instance` on
    /// timeout or cancellation (killing `container run` alone leaves the VM running).
    pub fn named_shell_command(&self, shell_cmd: &str) -> (String, Command) {
        let seq = EPHEMERAL_SHELL_SEQ.fetch_add(1, Ordering::Relaxed);
        let name = format!("{EPHEMERAL_SHELL_PREFIX}{}-{seq}", std::process::id());
        let mut command = Command::new(&self.container);
        command
            .args(["run", "--name", &name])
            .args(&self.options)
            .arg(&self.image)
            .args(["/bin/bash", "-lc", shell_cmd]);
        (name, command)
    }

    /// Builds a `Command` executing `shell_cmd` via `/bin/bash -lc` inside a fresh ephemeral VM.
    pub fn shell_command(&self, shell_cmd: &str) -> Command {
        self.named_shell_command(shell_cmd).1
    }

    /// Stops an ephemeral VM instance started by [`Self::named_shell_command`].
    pub fn stop_instance(&self, name: &str) {
        stop(&self.container, name);
    }
}

/// Hardened Linux VM for external subscription ACP harnesses (`Claude`, `Codex`, `OpenCode Go`).
///
/// Runs the official pinned CLI + ACP adapter inside an isolated Apple `container` Linux VM
/// with:
/// - `--read-only` root filesystem + `--tmpfs /tmp` and `--tmpfs /var/tmp`;
/// - dropped Linux capabilities (`--cap-drop ALL`, re-adding only `SETUID`/`SETGID`/`DAC_OVERRIDE`
///   needed by the root socat relay to drop to uid 1000 inside `superviser-git-guard`);
/// - `--network superviser-local --no-dns`: zero direct internet/DNS escape; all outbound HTTPS
///   traverses the forwarded host zero-MITM CONNECT egress proxy (`egress.sock`);
/// - an isolated per-provider auth directory (`paths.data/sandbox/provider-auth/<provider>`) so
///   the harness authenticates officially inside the VM without touching host Keychain or `$HOME`;
/// - per-project isolated cache/state directories so projects never cross-contaminate.
pub struct ExternalHarnessVm {
    pub container: PathBuf,
    pub image: String,
    pub provider: crate::providers::SubscriptionProvider,
    context: PathBuf,
    stem: String,
    pub egress_socket: PathBuf,
    pub options: Vec<String>,
    opencode_version: String,
}

impl ExternalHarnessVm {
    /// Returns `true` for subscription providers that can run inside the Linux VM container.
    /// (`Antigravity` ships a macOS-native `agy` CLI and uses hardened macOS Seatbelt instead.)
    pub fn supports(provider: crate::providers::SubscriptionProvider) -> bool {
        matches!(
            provider,
            crate::providers::SubscriptionProvider::Claude
                | crate::providers::SubscriptionProvider::Codex
                | crate::providers::SubscriptionProvider::OpenCodeGo
        )
    }

    /// Host directory storing the isolated in-VM login credentials for `provider`.
    pub fn provider_auth_dir(
        paths: &crate::paths::Paths,
        provider: crate::providers::SubscriptionProvider,
    ) -> PathBuf {
        paths.data.join("sandbox").join("provider-auth").join(provider.id())
    }

    /// Prepares the container recipe, per-provider auth dir, per-project state/cache dirs, and
    /// hardened `container run` flags for `provider`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        paths: &crate::paths::Paths,
        provider: crate::providers::SubscriptionProvider,
        project: &Path,
        related: &[Folder],
        hidden_paths: &[String],
        write_protected_paths: &[String],
        opencode_config: Option<&serde_json::Value>,
        disable_telemetry: bool,
        stem: &str,
    ) -> anyhow::Result<Self> {
        use crate::providers::SubscriptionProvider;
        anyhow::ensure!(
            Self::supports(provider),
            "{} does not have a Linux VM container runner; use macOS sandbox isolation.",
            provider.label()
        );
        anyhow::ensure!(
            !stem.is_empty()
                && stem
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
            "bad VM stem"
        );
        for folder in std::iter::once(project).chain(related.iter().map(|f| f.path.as_path())) {
            let path = folder.display().to_string();
            anyhow::ensure!(
                !path.contains(':') && !path.contains(','),
                "the Linux VM can't share {path}: its path has ':' or ','"
            );
        }

        let container = find_container_binary()
            .context("Apple's container tool isn't installed")?;
        run(&container, &["system", "start", "--enable-kernel-install"])?;
        // Always attach the `--internal` host-only network so outbound traffic MUST pass through
        // the host zero-MITM CONNECT egress proxy (zero direct internet or DNS bypass).
        let net = network_name(&container, Network::LocalOnly)?;

        let sandbox = paths.data.join("sandbox");
        let context = sandbox.join("external-harness-image");
        write_private(
            &context.join("Containerfile"),
            EXTERNAL_HARNESS_CONTAINERFILE.as_bytes(),
        )?;
        write_private(&context.join("git_guard.c"), GIT_GUARD_C.as_bytes())?;
        let oc_ver = opencode_version();
        let image = format!("{EXTERNAL_HARNESS_IMAGE}:v{EXTERNAL_HARNESS_RECIPE}-{oc_ver}");

        let auth_dir = Self::provider_auth_dir(paths, provider);
        crate::paths::private_dir(&auth_dir)?;
        let proj_dir = sandbox.join(format!("vm-ext-{stem}-{}", provider.id()));
        let cache_dir = proj_dir.join("cache");
        let state_dir = proj_dir.join("state");
        crate::paths::private_dir(&cache_dir)?;
        crate::paths::private_dir(&state_dir)?;

        let hardware = Hardware::detect();
        let cpus = std::thread::available_parallelism().map_or(2, |n| (n.get() / 2).max(2));
        let memory_gib = (hardware.total_memory >> 30).div_ceil(4).clamp(2, 16);

        let mut options: Vec<String> = [
            "--rm",
            "--ssh",
            "--read-only",
            "--tmpfs",
            "/tmp",
            "--tmpfs",
            "/var/tmp",
            "--cap-drop",
            "ALL",
            "--cap-add",
            "SETUID",
            "--cap-add",
            "SETGID",
            "--cap-add",
            "DAC_OVERRIDE",
            "--network",
            &net,
            "--no-dns",
            "--cpus",
            &cpus.to_string(),
            "--memory",
            &format!("{memory_gib}G"),
        ]
        .map(String::from)
        .into();

        if disable_telemetry {
            for &(k, v) in crate::providers::PRIVACY_OPT_OUT_ENV {
                options.extend(["--env".into(), format!("{k}={v}")]);
            }
        }
        append_path_rule_envs(&mut options, hidden_paths, write_protected_paths);

        // Per-provider isolated auth volume & provider-specific supervision env vars.
        match provider {
            SubscriptionProvider::Claude => {
                options.extend([
                    "--volume".into(),
                    format!("{}:{HOME}/.claude", auth_dir.display()),
                    "--env".into(),
                    format!("CLAUDE_CONFIG_DIR={HOME}/.claude"),
                    "--env".into(),
                    "ACP_PERMISSION_MODE=default".into(),
                ]);
            }
            SubscriptionProvider::Codex => {
                options.extend([
                    "--volume".into(),
                    format!("{}:{HOME}/.codex", auth_dir.display()),
                    "--env".into(),
                    format!("CODEX_HOME={HOME}/.codex"),
                    "--env".into(),
                    "INITIAL_AGENT_MODE=workspace-write".into(),
                    "--env".into(),
                    "MODEL_PROVIDER=openai".into(),
                ]);
            }
            SubscriptionProvider::OpenCodeGo => {
                options.extend([
                    "--volume".into(),
                    format!("{}:{HOME}/.local/share/opencode", auth_dir.display()),
                    "--volume".into(),
                    format!("{}:{HOME}/.local/state/opencode", state_dir.display()),
                ]);
                if let Some(cfg) = opencode_config
                    && !cfg.is_null()
                {
                    options.extend(["--env".into(), format!("OPENCODE_CONFIG_CONTENT={cfg}")]);
                }
            }
            SubscriptionProvider::Antigravity => unreachable!(),
        }

        // Per-project isolated cache + workspace + attached folders + `.git` read-only overlays.
        options.extend(["--volume".into(), format!("{}:{HOME}/.cache", cache_dir.display())]);
        options.extend(["--volume".into(), format!("{}:{WORKSPACE}", project.display())]);
        append_git_readonly_overlays(&mut options, project, WORKSPACE)?;
        for (folder, target) in vm_folders(related) {
            let readonly = if folder.writable { "" } else { ",readonly" };
            options.extend([
                "--mount".into(),
                format!(
                    "type=bind,source={},target={target}{readonly}",
                    folder.path.display()
                ),
            ]);
            if folder.writable {
                append_git_readonly_overlays(&mut options, &folder.path, &target)?;
            }
        }
        options.extend(["--workdir".into(), WORKSPACE.into()]);

        Ok(Self {
            container,
            image,
            provider,
            context,
            stem: stem.to_string(),
            egress_socket: paths.egress_socket(),
            options,
            opencode_version: oc_ver,
        })
    }

    pub fn name(&self) -> String {
        format!(
            "{EXTERNAL_HARNESS_PREFIX}{}-{}",
            self.provider.id(),
            self.stem
        )
    }

    fn build_args(&self) -> Vec<String> {
        let containerfile = self.context.join("Containerfile").display().to_string();
        [
            "build",
            "--progress",
            "plain",
            "-t",
            &self.image,
            "--build-arg",
            &format!("CLAUDE_CODE_VERSION={}", crate::providers::PINNED_CLAUDE_CODE_VERSION),
            "--build-arg",
            &format!("CLAUDE_ACP_VERSION={}", crate::providers::PINNED_CLAUDE_ACP_VERSION),
            "--build-arg",
            &format!("CODEX_CLI_VERSION={}", crate::providers::PINNED_CODEX_CLI_VERSION),
            "--build-arg",
            &format!("CODEX_ACP_VERSION={}", crate::providers::PINNED_CODEX_ACP_VERSION),
            "--build-arg",
            &format!("OPENCODE_VERSION={}", self.opencode_version),
            "-f",
            &containerfile,
            &self.context.display().to_string(),
        ]
        .map(String::from)
        .into()
    }

    pub fn has_image(&self) -> bool {
        Command::new(&self.container)
            .args(["image", "inspect", &self.image])
            .output()
            .is_ok_and(|out| out.status.success())
    }

    pub fn build_command(&self) -> Command {
        let mut command = Command::new(&self.container);
        command.args(self.build_args());
        command
    }

    /// ACP stdio server args inside the container for this provider.
    pub fn acp_args(&self) -> &'static [&'static str] {
        use crate::providers::SubscriptionProvider;
        match self.provider {
            SubscriptionProvider::Claude => &["claude-agent-acp"],
            SubscriptionProvider::Codex => &["codex-acp"],
            SubscriptionProvider::OpenCodeGo => &["opencode", "acp"],
            SubscriptionProvider::Antigravity => &[],
        }
    }

    /// Builds the `container run -i ...` command that runs this provider's ACP server inside the
    /// hardened Linux VM with `SSH_AUTH_SOCK` bound to the host zero-MITM CONNECT egress socket.
    pub fn acp_command(&self) -> Command {
        let name = self.name();
        stop(&self.container, &name);
        let mut command = Command::new(&self.container);
        command
            .args(["run", "-i", "--name", &name])
            .args(&self.options)
            .arg(&self.image)
            .args(self.acp_args())
            .env("SSH_AUTH_SOCK", &self.egress_socket);
        command
    }

    /// Generates an interactive Terminal `.command` script that runs the provider's official login
    /// flow (`claude auth login`, `codex login`, `opencode auth login`) *inside* the Linux VM so
    /// credentials stay isolated in `provider-auth/<provider>` and never touch the host Keychain.
    pub fn login_script(&self) -> String {
        use crate::providers::SubscriptionProvider;
        let login_cmd = match self.provider {
            SubscriptionProvider::Claude => "claude auth login",
            SubscriptionProvider::Codex => "codex login",
            SubscriptionProvider::OpenCodeGo => "opencode auth login",
            SubscriptionProvider::Antigravity => "true",
        };
        let c = shell_quote(&self.container.display().to_string());
        let quoted = |args: &[String]| {
            args.iter()
                .map(|a| shell_quote(a))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let name = shell_quote(&format!("superviser-login-{}", self.provider.id()));
        let image = shell_quote(&self.image);
        let build = quoted(&self.build_args());
        let socket = shell_quote(&self.egress_socket.display().to_string());
        let options = quoted(&self.options);
        let label = self.provider.label();
        format!(
            "#!/bin/zsh -l\n\
             # Generated by Agent Superviser: isolated Linux VM login for {label}.\n\
             printf '\\033]0;{label} (Linux VM Login)\\007'\n\
             echo 'Signing in to {label} inside the isolated Linux VM…'\n\
             echo 'Credentials stay in Agent Superviser'\\''s isolated provider volume (no host Keychain access).'\n\
             echo\n\
             {c} system start --enable-kernel-install >/dev/null || exit 1\n\
             if ! {c} image inspect {image} >/dev/null 2>&1; then\n\
               echo 'First start: building the Linux harness environment once (a few minutes)…'\n\
               {c} {build} || exit 1\n\
             fi\n\
             {c} stop {name} >/dev/null 2>&1\n\
             SSH_AUTH_SOCK={socket} {c} run -it --name {name} {options} {image} {login_cmd}\n\
             rc=$?\n\
             echo\n\
             if [ $rc -eq 0 ]; then\n\
               echo 'Signed in. You can close this window and return to Agent Superviser.'\n\
             else\n\
               echo \"Sign-in exited with code $rc.\"\n\
             fi\n\
             exit $rc\n"
        )
    }
}

/// Stops the VM called `name`, if it runs. Stopping `container run` alone leaves it running.
pub fn stop(container: &Path, name: &str) {
    let _ = Command::new(container).args(["stop", "--time", "2", name]).output();
}

/// Stops chat and ephemeral bash VMs an earlier run of the app left (it was killed, or crashed).
pub fn stop_chat_leftovers() {
    let Some(container) = find_container_binary() else { return };
    let Ok(listed) = run(&container, &["list", "--quiet"]) else { return };
    for name in listed
        .lines()
        .map(str::trim)
        .filter(|n| {
            n.starts_with(CHAT_PREFIX)
                || n.starts_with(EXTERNAL_HARNESS_PREFIX)
                || n.starts_with(EPHEMERAL_SHELL_PREFIX)
        })
    {
        tracing::info!("stopping a VM left from an earlier run ({name})");
        stop(&container, name);
    }
}

/// The Mac path of `path` as the VM sees it: under `/workspace` (the main folder) or a
/// related folder's place under `/folders`. `None` for other paths or traversal attempts.
pub fn host_path(main: &Path, related: &[Folder], path: &Path) -> Option<PathBuf> {
    let safe_rest = |rest: &Path| {
        rest.components()
            .all(|c| matches!(c, std::path::Component::Normal(_) | std::path::Component::CurDir))
    };
    if let Ok(rest) = path.strip_prefix(WORKSPACE) {
        return safe_rest(rest).then(|| main.join(rest));
    }
    vm_folders(related).into_iter().find_map(|(folder, target)| {
        let rest = path.strip_prefix(&target).ok()?;
        safe_rest(rest).then(|| folder.path.join(rest))
    })
}

/// Where the project's folders appear in the VM, main first.
pub fn vm_paths(related: &[Folder]) -> (String, Vec<String>) {
    (WORKSPACE.into(), vm_folders(related).into_iter().map(|(_, target)| target).collect())
}

/// Where each of `related` appears in the VM: `/folders/<name>`, numbered when names repeat.
fn vm_folders(related: &[Folder]) -> Vec<(&Folder, String)> {
    let mut used: Vec<String> = Vec::new();
    related
        .iter()
        .map(|folder| {
            let base = folder.path.file_name().map_or("folder".into(), |n| n.to_string_lossy().into_owned());
            let mut name = base.clone();
            let mut n = 2;
            while used.contains(&name) {
                name = format!("{base}-{n}");
                n += 1;
            }
            used.push(name.clone());
            (folder, format!("{FOLDERS_IN_VM}/{name}"))
        })
        .collect()
}

/// Runs `container ARGS`, failing with its output.
fn run(container: &Path, args: &[&str]) -> anyhow::Result<String> {
    let out = Command::new(container).args(args).output().with_context(|| format!("running container {}", args.join(" ")))?;
    anyhow::ensure!(out.status.success(), "container {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The network to attach: the default (NAT) one, or a host-only one when internet is off.
fn network_name(container: &Path, network: Network) -> anyhow::Result<String> {
    if network == Network::Internet {
        return Ok("default".into());
    }
    if run(container, &["network", "inspect", LOCAL_NETWORK]).is_err() {
        run(container, &["network", "create", "--internal", LOCAL_NETWORK])?;
    }
    Ok(LOCAL_NETWORK.into())
}

fn vm_opencode_config(raw: &serde_json::Value) -> serde_json::Value {
    let mut cfg = if raw.is_object() {
        raw.clone()
    } else {
        serde_json::json!({})
    };
    if let Some(obj) = cfg.as_object_mut() {
        obj.remove("mcp");
    }
    cfg["enabled_providers"] = serde_json::json!([opencode::PROVIDER_ID]);
    cfg
}

const GUARD_HIDDEN_PATHS_ENV: &str = "SUPERVISER_HIDDEN_PATHS";
const GUARD_WRITE_PROTECTED_PATHS_ENV: &str = "SUPERVISER_WRITE_PROTECTED_PATHS";

/// Encodes normalized workspace-relative rules as a single-line comma-separated string for
/// `superviser-git-guard`, percent-encoding `,` and `%` so rules with commas remain lossless.
fn encode_guard_rules(rules: &[String]) -> Option<String> {
    let mut encoded = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for raw in rules {
        let Some(norm) = crate::project::normalize_path_rule(raw) else {
            continue;
        };
        if !seen.insert(norm.clone()) {
            continue;
        }
        let mut item = String::with_capacity(norm.len());
        for ch in norm.chars() {
            match ch {
                '%' => item.push_str("%25"),
                ',' => item.push_str("%2C"),
                other => item.push(other),
            }
        }
        encoded.push(item);
    }
    (!encoded.is_empty()).then(|| encoded.join(","))
}

/// Appends `--env SUPERVISER_HIDDEN_PATHS=...` and `--env SUPERVISER_WRITE_PROTECTED_PATHS=...`
/// flags to `container run` options so `superviser-git-guard` enforces them inside the VM.
fn append_path_rule_envs(
    options: &mut Vec<String>,
    hidden_paths: &[String],
    write_protected_paths: &[String],
) {
    if let Some(val) = encode_guard_rules(hidden_paths) {
        options.extend(["--env".into(), format!("{GUARD_HIDDEN_PATHS_ENV}={val}")]);
    }
    if let Some(val) = encode_guard_rules(write_protected_paths) {
        options.extend([
            "--env".into(),
            format!("{GUARD_WRITE_PROTECTED_PATHS_ENV}={val}"),
        ]);
    }
}

/// All 8 ASCII case variants of `.git` mounted read-only on case-insensitive APFS VirtioFS
/// as defense-in-depth alongside the in-VM `superviser-git-guard` seccomp supervisor.
const GIT_CASE_VARIANTS: &[&str] = &[
    ".git", ".giT", ".gIt", ".gIT", ".Git", ".GiT", ".GIt", ".GIT",
];

/// Maximum number of directories scanned when discovering existing nested `.git` entries.
const MAX_GIT_SCAN_DIRS: usize = 50_000;

/// Returns `true` if `name` matches `.git` after ASCII case folding and stripping Unicode
/// default-ignorable / invisible code points (matching APFS case-insensitive comparison).
pub(crate) fn is_git_metadata_name(name: &str) -> bool {
    let mut folded = [0u8; 4];
    let mut len = 0usize;
    for ch in name.chars() {
        let cp = ch as u32;
        let ignorable = cp <= 0x001F
            || cp == 0x007F
            || matches!(
                cp,
                0x00AD
                    | 0x034F
                    | 0x061C
                    | 0x115F..=0x1160
                    | 0x17B4..=0x17B5
                    | 0x180B..=0x180F
                    | 0x200B..=0x200F
                    | 0x202A..=0x202E
                    | 0x2060..=0x206F
                    | 0x3164
                    | 0xFE00..=0xFE0F
                    | 0xFEFF
                    | 0xFFA0
                    | 0xFFF0..=0xFFF8
                    | 0xE0000..=0xE0FFF
            );
        if ignorable {
            continue;
        }
        if !ch.is_ascii() || len >= 4 {
            return false;
        }
        folded[len] = ch.to_ascii_lowercase() as u8;
        len += 1;
    }
    len == 4 && &folded == b".git"
}

/// Best-effort detection of whether `host_root` lives on a case-insensitive filesystem
/// (default macOS APFS). Uses inode identity on an existing alphabetic child entry so it
/// never mutates `host_root`.
fn is_case_insensitive_fs(host_root: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(entries) = std::fs::read_dir(host_root) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.bytes().any(|b| b.is_ascii_alphabetic()) {
                    continue;
                }
                let flipped: String = name
                    .chars()
                    .map(|c| {
                        if c.is_ascii_lowercase() {
                            c.to_ascii_uppercase()
                        } else if c.is_ascii_uppercase() {
                            c.to_ascii_lowercase()
                        } else {
                            c
                        }
                    })
                    .collect();
                if flipped == name {
                    continue;
                }
                if let Ok(orig_meta) = std::fs::symlink_metadata(entry.path()) {
                    return match std::fs::symlink_metadata(host_root.join(&flipped)) {
                        Ok(flip_meta) => {
                            orig_meta.dev() == flip_meta.dev() && orig_meta.ino() == flip_meta.ino()
                        }
                        Err(_) => false,
                    };
                }
            }
        }
    }
    #[cfg(not(unix))]
    let _ = host_root;
    cfg!(target_os = "macos")
}

/// Appends read-only bind-mount overlays for `.git` (directory or worktree file) at `host_root`
/// AND any nested git repos/submodules beneath `host_root` so an agent inside the Linux VM cannot
/// plant git hooks, filters, `commondir`, or `core.fsmonitor`/`core.sshCommand` that would execute
/// on the host.
///
/// On case-insensitive APFS VirtioFS, binds all 8 ASCII case variants (`.git`, `.GIT`, `.Git`, …)
/// read-only onto the same host inode as Layer 1 defense-in-depth alongside the in-VM kernel
/// `superviser-git-guard` seccomp supervisor (which also blocks Unicode default-ignorable variants,
/// newly created `.git` dirs when none existed at VM start, and newly created nested `.git` dirs).
///
/// Never follows symlinks.
fn append_git_readonly_overlays(
    options: &mut Vec<String>,
    host_root: &Path,
    vm_root: &str,
) -> anyhow::Result<()> {
    append_git_readonly_overlays_with_mode(
        options,
        host_root,
        vm_root,
        is_case_insensitive_fs(host_root),
    )
}

fn validate_git_entry(git_entry: &Path, display_prefix: &str) -> anyhow::Result<()> {
    let meta = std::fs::symlink_metadata(git_entry)
        .with_context(|| format!("inspecting {}", git_entry.display()))?;
    if meta.file_type().is_symlink() {
        anyhow::bail!("refusing to mount {display_prefix}: .git is a symlink");
    }
    if meta.is_file() {
        return Ok(());
    }
    if !meta.is_dir() {
        anyhow::bail!(
            "refusing to mount {display_prefix}: .git is neither a regular file nor a directory"
        );
    }

    // Validate key child entries are not symlinks before exposing `.git` read-only.
    for rel in [
        "config",
        "config.worktree",
        "commondir",
        "hooks",
        "modules",
        "worktrees",
        "info",
        "info/attributes",
    ] {
        let candidate = git_entry.join(rel);
        match std::fs::symlink_metadata(&candidate) {
            Ok(m) if m.file_type().is_symlink() => {
                anyhow::bail!(
                    "refusing to mount {display_prefix}: .git/{rel} is a symlink"
                );
            }
            Ok(_) | Err(_) => {}
        }
    }
    Ok(())
}

fn append_git_readonly_overlays_with_mode(
    options: &mut Vec<String>,
    host_root: &Path,
    vm_root: &str,
    case_insensitive: bool,
) -> anyhow::Result<()> {
    let mut queue: std::collections::VecDeque<(PathBuf, String)> =
        std::collections::VecDeque::from([(host_root.to_path_buf(), String::new())]);
    let mut discovered: Vec<(PathBuf, String, String)> = Vec::new();
    let mut scanned = 0usize;

    while let Some((dir, rel_dir)) = queue.pop_front() {
        scanned += 1;
        if scanned > MAX_GIT_SCAN_DIRS {
            tracing::warn!(
                root = %host_root.display(),
                limit = MAX_GIT_SCAN_DIRS,
                "Linux VM .git overlay scan hit directory limit; deep nested repos rely on LD_PRELOAD git guard"
            );
            break;
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        let mut children: Vec<_> = entries.flatten().collect();
        children.sort_by_key(|e| e.file_name());
        for entry in children {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if is_git_metadata_name(&name) {
                discovered.push((path, rel_dir.clone(), name));
                // Never descend into `.git` itself.
                continue;
            }
            if meta.file_type().is_symlink() || !meta.is_dir() {
                continue;
            }
            let next_rel = if rel_dir.is_empty() {
                name
            } else {
                format!("{rel_dir}/{name}")
            };
            queue.push_back((path, next_rel));
        }
    }

    for (git_entry, rel_parent, actual_name) in discovered {
        let display_prefix = if rel_parent.is_empty() {
            host_root.display().to_string()
        } else {
            format!("{}/{rel_parent}", host_root.display())
        };
        validate_git_entry(&git_entry, &display_prefix)?;

        let src_str = git_entry.display().to_string();
        anyhow::ensure!(
            !src_str.contains(':') && !src_str.contains(','),
            "refusing to mount {display_prefix}: .git path contains ':' or ','"
        );
        let target_parent = if rel_parent.is_empty() {
            vm_root.to_string()
        } else {
            format!("{vm_root}/{rel_parent}")
        };
        anyhow::ensure!(
            !target_parent.contains(':') && !target_parent.contains(','),
            "refusing to mount {display_prefix}: nested .git target contains ':' or ','"
        );

        let mut mounted_variants: Vec<String> = Vec::new();
        if case_insensitive {
            for variant in GIT_CASE_VARIANTS {
                mounted_variants.push((*variant).to_string());
            }
            if !mounted_variants.iter().any(|v| v == &actual_name) {
                mounted_variants.push(actual_name);
            }
        } else {
            mounted_variants.push(actual_name);
        }

        for variant in mounted_variants {
            options.extend([
                "--mount".into(),
                format!(
                    "type=bind,source={src_str},target={target_parent}/{variant},readonly"
                ),
            ]);
        }
    }

    Ok(())
}

/// The host's OpenCode version (`v2.3.0` → `2.3.0`), so the VM runs the same one.
fn opencode_version() -> String {
    opencode::version()
        .map(|v| v.trim_start_matches(['v', 'V']).to_string())
        .filter(|v| !v.is_empty() && v.chars().all(|c| c.is_ascii_digit() || c == '.'))
        .unwrap_or_else(|| DEFAULT_OPENCODE.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apple_projects_need_macos_tools() {
        let root = std::env::temp_dir().join(format!("superviser-markers-{}", std::process::id()));
        let case = |name: &str, files: &[(&str, &str)]| {
            let dir = root.join(name);
            for (path, contents) in files {
                let file = dir.join(path);
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(file, contents).unwrap();
            }
            std::fs::create_dir_all(&dir).unwrap();
            needs_macos_tools(&dir)
        };
        assert!(case("xcode", &[("App/App.xcodeproj/project.pbxproj", "")]).unwrap().contains("Xcode"));
        assert!(case("pods", &[("Podfile", "")]).is_some());
        assert!(case("swift-ios", &[("Package.swift", "platforms: [.iOS(.v17)]")]).is_some());
        assert!(case("swift-server", &[("Package.swift", "let package = Package(name: \"api\")")]).is_none());
        assert!(case("rust", &[("Cargo.toml", ""), ("src/main.rs", "")]).is_none());
        // Markers in dependencies don't count.
        assert!(case("deps", &[("node_modules/x/Podfile", "")]).is_none());
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn related_folders_get_distinct_names() {
        let folder = |p: &str| Folder { path: p.into(), writable: false };
        let related = [folder("/a/docs"), folder("/b/docs"), folder("/c/api")];
        let names: Vec<String> = vm_folders(&related).into_iter().map(|(_, t)| t).collect();
        assert_eq!(names, ["/folders/docs", "/folders/docs-2", "/folders/api"]);
    }

    #[test]
    fn vm_paths_map_back_to_the_mac() {
        let related = [Folder { path: "/a/docs".into(), writable: false }, Folder { path: "/b/docs".into(), writable: true }];
        let main = Path::new("/Users/a/app");
        let host = |p: &str| host_path(main, &related, Path::new(p));
        assert_eq!(host("/workspace/src/main.rs"), Some(PathBuf::from("/Users/a/app/src/main.rs")));
        assert_eq!(host("/folders/docs/a.md"), Some(PathBuf::from("/a/docs/a.md")));
        assert_eq!(host("/folders/docs-2/b.md"), Some(PathBuf::from("/b/docs/b.md")));
        assert_eq!(host("/workspaces/x"), None);
        assert_eq!(host("/workspace/../../etc/passwd"), None);
        assert_eq!(host("/folders/docs/../secret"), None);
        assert_eq!(host("/etc/passwd"), None);
        assert_eq!(vm_paths(&related), ("/workspace".into(), vec!["/folders/docs".into(), "/folders/docs-2".into()]));
    }

    #[cfg(unix)]
    #[test]
    fn git_readonly_overlays_protect_config_hooks_modules_and_worktree_files() {
        let root = std::env::temp_dir().join(format!("superviser-git-overlay-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join(".git/hooks")).unwrap();
        std::fs::create_dir_all(repo.join(".git/modules/sub")).unwrap();
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        std::fs::write(repo.join(".git/config"), "[core]\n").unwrap();
        let mut opts = Vec::new();
        append_git_readonly_overlays(&mut opts, &repo, "/workspace").unwrap();
        let joined = opts.join(" ");
        assert!(
            joined.contains("target=/workspace/.git,readonly"),
            "expected whole .git directory mounted readonly to block APFS case-folding and commondir creation: {joined}"
        );

        let wt = root.join("worktree");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), "gitdir: /some/where\n").unwrap();
        let mut wt_opts = Vec::new();
        append_git_readonly_overlays(&mut wt_opts, &wt, "/workspace").unwrap();
        assert!(wt_opts.join(" ").contains("target=/workspace/.git,readonly"));

        // Symlinked `.git` or `.git/hooks` is refused rather than followed or skipped.
        #[cfg(unix)]
        {
            let sym_repo = root.join("sym-repo");
            std::fs::create_dir_all(&sym_repo).unwrap();
            std::os::unix::fs::symlink(repo.join(".git"), sym_repo.join(".git")).unwrap();
            let mut sym_opts = Vec::new();
            assert!(append_git_readonly_overlays(&mut sym_opts, &sym_repo, "/workspace").is_err());

            let sym_hooks = root.join("sym-hooks");
            std::fs::create_dir_all(sym_hooks.join(".git")).unwrap();
            std::os::unix::fs::symlink(repo.join(".git/hooks"), sym_hooks.join(".git/hooks")).unwrap();
            let mut sym_hooks_opts = Vec::new();
            assert!(append_git_readonly_overlays(&mut sym_hooks_opts, &sym_hooks, "/workspace").is_err());
        }

        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn vm_opencode_config_strips_mcp_and_restricts_enabled_providers() {
        let cfg = vm_opencode_config(&serde_json::json!({
            "mcp": { "host_tool": { "type": "local" } },
            "permission": { "webfetch": "deny" }
        }));
        assert!(cfg.get("mcp").is_none());
        assert_eq!(cfg["permission"]["webfetch"], "deny");
        assert_eq!(cfg["enabled_providers"], serde_json::json!([opencode::PROVIDER_ID]));
    }

    #[cfg(unix)]
    #[test]
    fn git_readonly_overlays_cover_case_variants_and_nested_repos() {
        let root = std::env::temp_dir().join(format!(
            "superviser-git-nested-overlay-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join(".git/hooks")).unwrap();
        std::fs::create_dir_all(repo.join("packages/sub/.git/hooks")).unwrap();
        std::fs::create_dir_all(repo.join("vendor/wt")).unwrap();
        std::fs::write(repo.join("vendor/wt/.git"), "gitdir: ../../.git/modules/wt\n").unwrap();

        // Case-insensitive mode (macOS APFS): mounts all 8 ASCII case variants for root + nested repos.
        let mut apfs_opts = Vec::new();
        append_git_readonly_overlays_with_mode(&mut apfs_opts, &repo, "/workspace", true).unwrap();
        let joined = apfs_opts.join(" ");
        for variant in GIT_CASE_VARIANTS {
            assert!(
                joined.contains(&format!("target=/workspace/{variant},readonly")),
                "missing root APFS case variant {variant}: {joined}"
            );
            assert!(
                joined.contains(&format!("target=/workspace/packages/sub/{variant},readonly")),
                "missing nested repo APFS case variant {variant}: {joined}"
            );
            assert!(
                joined.contains(&format!("target=/workspace/vendor/wt/{variant},readonly")),
                "missing nested worktree APFS case variant {variant}: {joined}"
            );
        }

        // Case-sensitive mode: mounts exact `.git` only (never creates uppercase mount targets).
        let mut cs_opts = Vec::new();
        append_git_readonly_overlays_with_mode(&mut cs_opts, &repo, "/workspace", false).unwrap();
        let cs_joined = cs_opts.join(" ");
        assert!(cs_joined.contains("target=/workspace/.git,readonly"));
        assert!(cs_joined.contains("target=/workspace/packages/sub/.git,readonly"));
        assert!(cs_joined.contains("target=/workspace/vendor/wt/.git,readonly"));
        assert!(!cs_joined.contains("target=/workspace/.GIT,readonly"));

        // Non-git folder: adds no mount targets (never pollutes host with a placeholder `.git`).
        let non_git = root.join("non-git");
        std::fs::create_dir_all(&non_git).unwrap();
        let mut empty_opts = Vec::new();
        append_git_readonly_overlays_with_mode(&mut empty_opts, &non_git, "/workspace", true).unwrap();
        assert!(empty_opts.is_empty());
        assert!(!non_git.join(".git").exists());

        // Unicode default-ignorable and case-variant matcher.
        assert!(is_git_metadata_name(".git"));
        assert!(is_git_metadata_name(".GIT"));
        assert!(is_git_metadata_name(".Git"));
        assert!(is_git_metadata_name(".\u{200d}git"));
        assert!(is_git_metadata_name(".git\u{feff}"));
        assert!(is_git_metadata_name(".\u{00ad}GiT"));
        assert!(!is_git_metadata_name(".gitignore"));
        assert!(!is_git_metadata_name(".github"));

        std::fs::remove_dir_all(root).ok();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn git_guard_seccomp_blocks_case_variants_unicode_new_and_nested_git() {
        let Some(gcc) = crate::paths::find_program("gcc") else {
            return;
        };
        let root = std::env::temp_dir().join(format!(
            "superviser-git-guard-integ-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let ws = root.join("workspace");
        let empty_ws = root.join("empty_ws");
        let scratch = root.join("scratch");
        std::fs::create_dir_all(ws.join(".git/hooks")).unwrap();
        std::fs::write(ws.join(".git/config"), "[core]\n").unwrap();
        std::fs::create_dir_all(ws.join("sub/nested/.git")).unwrap();
        std::fs::write(ws.join("sub/nested/.git/config"), "[core]\n").unwrap();
        std::fs::create_dir_all(&empty_ws).unwrap();
        std::fs::create_dir_all(&scratch).unwrap();

        let src = root.join("git_guard.c");
        let bin = root.join("superviser-git-guard");
        std::fs::write(&src, GIT_GUARD_C).unwrap();
        let compile = Command::new(&gcc)
            .args(["-O2", "-Wall", "-Wextra", "-Werror", "-pthread", "-o"])
            .arg(&bin)
            .arg(&src)
            .output()
            .unwrap();
        assert!(
            compile.status.success(),
            "gcc failed: {}",
            String::from_utf8_lossy(&compile.stderr)
        );

        let self_test = Command::new(&bin).arg("--self-test").output().unwrap();
        assert!(
            self_test.status.success(),
            "git_guard --self-test failed: {}",
            String::from_utf8_lossy(&self_test.stderr)
        );

        let run_guarded = |script: &str| {
            Command::new(&bin)
                .arg("--protect-root")
                .arg(&ws)
                .arg("--protect-root")
                .arg(&empty_ws)
                .arg("--")
                .args(["/bin/sh", "-c", script])
                .output()
                .unwrap()
        };

        // 1. Normal workspace writes and read-only `.git/config` reads SUCCEED.
        let ok = run_guarded(&format!(
            "cat {ws}/.git/config >/dev/null && echo ok > {ws}/hello.txt && mkdir -p {ws}/src && echo hi > {ws}/src/main.rs && echo out > /dev/stdout",
            ws = ws.display()
        ));
        let ok_stderr = String::from_utf8_lossy(&ok.stderr);
        if !ok.status.success() && ok_stderr.contains("Device or resource busy") {
            // Outer test sandbox already owns the single allowed SECCOMP_RET_USER_NOTIF listener
            // on this process tree; compilation and `--self-test` above already verified the binary.
            std::fs::remove_dir_all(root).ok();
            return;
        }
        assert!(
            ok.status.success(),
            "expected normal writes + readonly .git read to succeed: {ok_stderr}"
        );
        assert_eq!(std::fs::read_to_string(ws.join("hello.txt")).unwrap().trim(), "ok");

        // 2. Writing `.git/config` directly is BLOCKED.
        let blocked_exact = run_guarded(&format!("echo pwn >> {}/{}", ws.display(), ".git/config"));
        assert!(!blocked_exact.status.success());

        // 3. Case-variant `.GIT` / `.Git` creation or writes are BLOCKED.
        let blocked_upper = run_guarded(&format!("mkdir {}/.GIT", ws.display()));
        assert!(!blocked_upper.status.success());
        assert!(!ws.join(".GIT").exists());

        let blocked_mixed = run_guarded(&format!("mkdir {}/.Git", ws.display()));
        assert!(!blocked_mixed.status.success());
        assert!(!ws.join(".Git").exists());

        // 4. APFS Unicode default-ignorable `.git` variant (`.\u{200d}git`) is BLOCKED.
        let zwj_path = ws.join(".\u{200d}git");
        let blocked_zwj = run_guarded(&format!("mkdir '{}'", zwj_path.display()));
        assert!(!blocked_zwj.status.success());
        assert!(!zwj_path.exists());

        // 5. Creating `.git` when none existed at VM start is BLOCKED.
        let blocked_new = run_guarded(&format!(
            "mkdir {0}/.git && printf '[core]\\nfsmonitor = id\\n' > {0}/.git/config",
            empty_ws.display()
        ));
        assert!(!blocked_new.status.success());
        assert!(!empty_ws.join(".git").exists());

        // 6. Modifying existing nested `.git` AND creating new nested `foo/.git` are BLOCKED.
        let blocked_nested_existing = run_guarded(&format!(
            "echo pwn >> {}/sub/nested/.git/config",
            ws.display()
        ));
        assert!(!blocked_nested_existing.status.success());

        let blocked_nested_new = run_guarded(&format!(
            "mkdir -p {0}/pkg && mkdir {0}/pkg/.git",
            ws.display()
        ));
        assert!(!blocked_nested_new.status.success());
        assert!(!ws.join("pkg/.git").exists());

        // 7. Rename trick (`mv staged .git` and `mv .git .git.bak`) is BLOCKED.
        let blocked_rename_in = run_guarded(&format!(
            "mkdir -p {0}/staged && mv {0}/staged {0}/.git",
            empty_ws.display()
        ));
        assert!(!blocked_rename_in.status.success());
        assert!(!empty_ws.join(".git").exists());

        let blocked_rename_out = run_guarded(&format!(
            "mv {0}/.git {0}/.git.bak",
            ws.display()
        ));
        assert!(!blocked_rename_out.status.success());
        assert!(ws.join(".git").is_dir());

        // 8. Symlink write-through (`ln -s ws/.git/config scratch/link && echo pwn > scratch/link`) is BLOCKED.
        let blocked_symlink = run_guarded(&format!(
            "ln -s {0}/.git/config {1}/sneaky && echo pwn >> {1}/sneaky",
            ws.display(),
            scratch.display()
        ));
        assert!(!blocked_symlink.status.success());
        assert_eq!(std::fs::read_to_string(ws.join(".git/config")).unwrap(), "[core]\n");

        // 9. Hardlink to `.git/config` is BLOCKED.
        let blocked_hardlink = run_guarded(&format!(
            "ln {0}/.git/config {0}/hardlinked_cfg",
            ws.display()
        ));
        assert!(!blocked_hardlink.status.success());
        assert!(!ws.join("hardlinked_cfg").exists());

        // 10. Container-local scratch `.git` (outside protected roots) STILL WORKS (e.g. `cargo`/temp git clones).
        let ok_scratch = run_guarded(&format!(
            "mkdir -p {0}/.git && echo local > {0}/.git/config",
            scratch.display()
        ));
        assert!(
            ok_scratch.status.success(),
            "expected container-local scratch .git to remain writable: {}",
            String::from_utf8_lossy(&ok_scratch.stderr)
        );

        // 11. Tracee umask is not double-applied by supervisor (umask 0000 creates 0666 file).
        let ok_umask = run_guarded(&format!(
            "umask 0000 && touch {0}/umask_test",
            ws.display()
        ));
        assert!(ok_umask.status.success());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(ws.join("umask_test")).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o666, "expected tracee umask 0000 to yield 0666, got {mode:o}");
        }

        // 12. Namespace/mount creation (`unshare`) is denied in-kernel so tracee cannot
        // bind-mount `/workspace` outside protected roots.
        let blocked_unshare = run_guarded("unshare -Ur true 2>/dev/null");
        assert!(!blocked_unshare.status.success(), "unshare must be blocked by seccomp");

        // 13. Protected repo/harness configs are read-only while hidden_paths deny both reads and writes
        // and write_protected_paths allow reads but deny writes.
        std::fs::create_dir_all(ws.join(".claude")).unwrap();
        std::fs::write(ws.join(".claude/settings.json"), "{}\n").unwrap();
        std::fs::write(ws.join(".gitmodules"), "[submodule]\n").unwrap();
        std::fs::write(ws.join(".env"), "SECRET=1\n").unwrap();
        std::fs::create_dir_all(ws.join("tests")).unwrap();
        std::fs::write(ws.join("tests/unit.rs"), "fn ok() {}\n").unwrap();

        let run_with_rules = |script: &str| {
            Command::new(&bin)
                .env(GUARD_HIDDEN_PATHS_ENV, ".env,.env.*,secrets/")
                .env(GUARD_WRITE_PROTECTED_PATHS_ENV, "tests/,.github/workflows/")
                .arg("--protect-root")
                .arg(&ws)
                .arg("--")
                .args(["/bin/sh", "-c", script])
                .output()
                .unwrap()
        };

        assert!(!run_with_rules(&format!("echo x >> {}/.gitmodules", ws.display())).status.success());
        assert!(run_with_rules(&format!("cat {}/.gitmodules >/dev/null", ws.display())).status.success());
        assert!(!run_with_rules(&format!("echo x >> {}/.claude/settings.json", ws.display())).status.success());
        assert!(run_with_rules(&format!("cat {}/.claude/settings.json >/dev/null", ws.display())).status.success());
        assert!(!run_with_rules(&format!("echo x > {}/opencode.json", ws.display())).status.success());
        assert!(!run_with_rules(&format!("cat {}/.env >/dev/null", ws.display())).status.success());
        assert!(!run_with_rules(&format!("echo x >> {}/.env", ws.display())).status.success());
        assert!(run_with_rules(&format!("cat {}/tests/unit.rs >/dev/null", ws.display())).status.success());
        assert!(!run_with_rules(&format!("echo x >> {}/tests/unit.rs", ws.display())).status.success());

        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn path_rule_env_wiring_normalizes_escapes_and_omits_empty_rules() {
        let mut empty_opts = Vec::new();
        append_path_rule_envs(&mut empty_opts, &[], &["../escape".into(), "   ".into()]);
        assert!(empty_opts.is_empty());

        let mut opts = Vec::new();
        append_path_rule_envs(
            &mut opts,
            &[
                " ./.env ".into(),
                ".env.*".into(),
                "secrets\\".into(),
                ".env".into(),
                "a,b%c.key".into(),
                "../bad".into(),
            ],
            &[
                "tests/".into(),
                "/.github/workflows/".into(),
                "CODEOWNERS".into(),
            ],
        );
        assert_eq!(
            opts,
            vec![
                "--env",
                "SUPERVISER_HIDDEN_PATHS=.env,.env.*,secrets/,a%2Cb%25c.key",
                "--env",
                "SUPERVISER_WRITE_PROTECTED_PATHS=tests/,.github/workflows/,CODEOWNERS",
            ]
        );
    }

    #[test]
    fn available_exactly_when_container_is_installed() {
        let installed = find_container_binary().is_some() && cfg!(all(target_os = "macos", target_arch = "aarch64")) && macos_major().is_some_and(|v| v >= MIN_MACOS);
        assert_eq!(LinuxVm.available().is_ok(), installed);
        assert_eq!(LinuxVm.setup().is_some(), !installed && tool_missing());
    }

    #[test]
    fn validates_pkgutil_apple_signature_and_trusted_urls() {
        assert!(is_trusted_container_download_url(
            "https://github.com/apple/container/releases/download/0.4.0/container-0.4.0-installer-signed.pkg"
        ));
        assert!(!is_trusted_container_download_url(
            "https://evil.example/container-0.4.0-installer-signed.pkg"
        ));
        assert!(is_trusted_github_redirect_host("objects.githubusercontent.com"));
        assert!(!is_trusted_github_redirect_host("evil-githubusercontent.com"));

        let valid_pkgutil = "\
Package \"container-0.4.0-installer-signed.pkg\":
   Status: signed by a developer certificate issued by Apple for distribution
   Notarization: trusted by the Apple notary service
   Signed with a trusted timestamp on: 2026-09-01 12:00:00 +0000
   Certificate Chain:
    1. Developer ID Installer: Apple Inc. (XXXXXXXXXX)
    2. Developer ID Certification Authority
    3. Apple Root CA
";
        assert!(validate_pkgutil_signature_output(valid_pkgutil).is_ok());

        let unsigned_pkgutil = "Package \"bad.pkg\":\n   Status: package is invalid (checksum did not verify)\n";
        assert!(validate_pkgutil_signature_output(unsigned_pkgutil).is_err());

        let untrusted_cert = "Status: signed by an untrusted certificate\nDeveloper ID Installer: Fake\n";
        assert!(validate_pkgutil_signature_output(untrusted_cert).is_err());
    }

    #[test]
    fn external_harness_login_script_is_valid_shell() {
        use crate::providers::SubscriptionProvider;
        let vm = ExternalHarnessVm {
            container: PathBuf::from("/usr/local/bin/container"),
            image: "superviser-harness:test".into(),
            provider: SubscriptionProvider::Claude,
            context: PathBuf::from("/tmp/as-test-context"),
            stem: "test".into(),
            egress_socket: PathBuf::from("/tmp/as-test-egress.sock"),
            options: vec!["--rm".into()],
            opencode_version: "0.0.0".into(),
        };
        let script = vm.login_script();
        assert!(script.contains("Agent Superviser'\\''s isolated provider volume"), "{script}");
        #[cfg(unix)]
        {
            let out = std::process::Command::new("/bin/sh")
                .args(["-n", "-c", &script])
                .output()
                .expect("run /bin/sh");
            assert!(out.status.success(), "syntax error: {}\n{script}", String::from_utf8_lossy(&out.stderr));
        }
    }

    #[test]
    fn external_harness_vm_supports_linux_capable_providers_and_pins_packages() {
        use crate::providers::SubscriptionProvider;
        assert!(ExternalHarnessVm::supports(SubscriptionProvider::Claude));
        assert!(ExternalHarnessVm::supports(SubscriptionProvider::Codex));
        assert!(ExternalHarnessVm::supports(SubscriptionProvider::OpenCodeGo));
        assert!(!ExternalHarnessVm::supports(SubscriptionProvider::Antigravity));

        let paths = crate::paths::Paths::at("/tmp/as-test-data");
        assert_eq!(
            ExternalHarnessVm::provider_auth_dir(&paths, SubscriptionProvider::Claude),
            PathBuf::from("/tmp/as-test-data")
                .join("sandbox")
                .join("provider-auth")
                .join("claude")
        );
        assert!(EXTERNAL_HARNESS_CONTAINERFILE.contains("@anthropic-ai/claude-code@${CLAUDE_CODE_VERSION}"));
        assert!(EXTERNAL_HARNESS_CONTAINERFILE.contains("@agentclientprotocol/claude-agent-acp@${CLAUDE_ACP_VERSION}"));
        assert!(EXTERNAL_HARNESS_CONTAINERFILE.contains("@openai/codex@${CODEX_CLI_VERSION}"));
        assert!(EXTERNAL_HARNESS_CONTAINERFILE.contains("@agentclientprotocol/codex-acp@${CODEX_ACP_VERSION}"));
        assert!(EXTERNAL_HARNESS_CONTAINERFILE.contains("FROM docker.io/library/node:22-"));
        assert!(EXTERNAL_HARNESS_CONTAINERFILE.contains("superviser-git-guard"));
        assert!(EXTERNAL_HARNESS_CONTAINERFILE.contains("HTTPS_PROXY=http://127.0.0.1:8788"));
    }
}
