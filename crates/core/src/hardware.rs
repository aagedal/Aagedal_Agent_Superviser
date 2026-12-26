//! How much memory a model may use on this machine.

use serde::{Deserialize, Serialize};

const GIB: u64 = 1 << 30;

/// Memory left for the OS, the harness and a browser when nothing else limits the model.
const RESERVED: u64 = 4 * GIB;
/// VRAM headroom kept for the desktop compositor and CUDA/Vulkan runtime context on discrete GPUs
/// (compute scratch buffers are budgeted separately per model in `catalog::fit`).
const VRAM_RESERVED: u64 = 512 << 20;
/// Ignore tiny integrated-GPU carve-outs (< 2 GiB) when probing discrete VRAM.
const MIN_DISCRETE_VRAM: u64 = 2 * GIB;
/// Optional environment override for detected discrete GPU VRAM in GiB (e.g. `SUPERVISER_VRAM_GB=24`).
pub const VRAM_ENV: &str = "SUPERVISER_VRAM_GB";

#[derive(Debug, Clone, Serialize)]
pub struct Hardware {
    pub total_memory: u64,
    /// Total discrete GPU VRAM in bytes when detected on a non-unified machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vram_total: Option<u64>,
    /// Bytes a loaded model's GPU-resident parts (weights, compute buffers, and on-GPU KV cache) may take.
    pub model_budget: u64,
    /// Bytes llama-server may take in host RAM: on unified memory this includes GPU-wired memory;
    /// on discrete GPUs it is separate host DDR RAM available for offloaded KV cache, Engram tables,
    /// and saved conversation prompt caches.
    pub ram_budget: u64,
    /// True on Apple Silicon, where the GPU shares system memory.
    pub unified_memory: bool,
    /// True when this Mac satisfies Splash's hardware and OS floor (Apple M3+ and macOS 26.4+),
    /// or when `SUPERVISER_SPLASH_SERVER` is explicitly set.
    #[serde(default)]
    pub splash_supported: bool,
    /// True when this machine has an NVIDIA Blackwell GPU (`sm_120` / `sm_121`) on Linux or
    /// Windows capable of running Basalt, or when `SUPERVISER_BASALT_SERVER` is explicitly set.
    #[serde(default)]
    pub basalt_supported: bool,
    pub os: &'static str,
    pub arch: &'static str,
}

impl Hardware {
    pub fn detect() -> Self {
        let total = sysinfo::System::new()
            .map(|mut system| {
                system.refresh_memory();
                system.total_memory()
            })
            .unwrap_or(0);
        let unified = cfg!(all(target_os = "macos", target_arch = "aarch64"));
        let wired_limit = if unified { macos_wired_limit() } else { None };
        let vram_total = if unified { None } else { detect_discrete_vram() };
        Self {
            total_memory: total,
            vram_total,
            model_budget: model_budget_with_vram(total, unified, wired_limit, vram_total),
            ram_budget: ram_budget(total, unified),
            unified_memory: unified,
            splash_supported: crate::splash::is_supported_platform(),
            basalt_supported: crate::basalt::is_supported_platform(),
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
        }
    }

    /// True when the machine has discrete GPU VRAM distinct from host system RAM.
    pub fn has_discrete_gpu(&self) -> bool {
        !self.unified_memory && self.vram_total.is_some()
    }

    /// Host RAM consumed by a model that occupies `gpu_bytes` on the GPU and `ram_only_bytes`
    /// exclusively in host RAM (offloaded KV cache, RAM-pinned Engram, prompt cache).
    /// On discrete GPUs, VRAM allocations do not consume host RAM.
    pub fn host_ram_for(&self, gpu_bytes: u64, ram_only_bytes: u64) -> u64 {
        if self.has_discrete_gpu() {
            ram_only_bytes
        } else {
            gpu_bytes.saturating_add(ram_only_bytes)
        }
    }

    /// The budgets left once `bytes` of GPU-resident memory go to something else running beside the model
    /// (such as the safety judge).
    pub fn less(&self, bytes: u64) -> Self {
        let ram_budget = if self.has_discrete_gpu() {
            self.ram_budget
        } else {
            self.ram_budget.saturating_sub(bytes)
        };
        Self {
            model_budget: self.model_budget.saturating_sub(bytes),
            ram_budget,
            ..self.clone()
        }
    }

    /// Returns a copy of `self` with at least `reserve_gb` GiB of host RAM kept free for the OS
    /// and other applications. Passing `None` preserves the system-default budget. Values above
    /// [`Self::max_reserve_gb`] are clamped so migrated settings never zero out the local model
    /// budget on a machine with less RAM.
    pub fn with_reserved_ram(&self, reserve_gb: Option<u32>) -> Self {
        let Some(gb) = reserve_gb else {
            return self.clone();
        };
        let max_gb = self.max_reserve_gb();
        let clamped_gb = if max_gb > 0 { gb.min(max_gb) } else { gb };
        let reserve_bytes = (clamped_gb as u64).saturating_mul(GIB);
        let allowed_ram = self.total_memory.saturating_sub(reserve_bytes);
        let ram_budget = self.ram_budget.min(allowed_ram);
        let model_budget = if self.has_discrete_gpu() {
            self.model_budget
        } else {
            self.model_budget.min(allowed_ram)
        };
        Self {
            model_budget,
            ram_budget,
            ..self.clone()
        }
    }

    /// Minimum whole-GiB host RAM reserve enforced by the OS (wired limit / OS floor).
    pub fn min_reserve_gb(&self) -> u32 {
        let total_gb = (self.total_memory as f64 / GIB as f64).round() as u32;
        if total_gb == 0 {
            return 0;
        }
        let os_floor = 4;
        let unwired_bytes = if self.has_discrete_gpu() {
            self.total_memory.saturating_sub(self.ram_budget)
        } else {
            self.total_memory.saturating_sub(self.model_budget)
        };
        let unwired_gb = (unwired_bytes as f64 / GIB as f64).round() as u32;
        unwired_gb.max(os_floor).min(total_gb.saturating_sub(2).max(1))
    }

    /// Maximum whole-GiB host RAM reserve allowed by the UI and clamping logic, leaving a usable
    /// AI memory floor for local models on this machine.
    pub fn max_reserve_gb(&self) -> u32 {
        let total_gb = (self.total_memory as f64 / GIB as f64).round() as u32;
        if total_gb < 4 {
            return 0;
        }
        let min_gb = self.min_reserve_gb();
        let min_ai_gb = match total_gb {
            0..=8 => 4,
            9..=16 => 6,
            17..=32 => 8,
            33..=48 => 12,
            49..=64 => 16,
            65..=96 => 24,
            _ => (total_gb / 4).max(32),
        };
        total_gb.saturating_sub(min_ai_gb).max(min_gb)
    }

    /// Stepped "Reserve for other apps" presets tailored to this machine's RAM and GPU budget.
    ///
    /// Ordered from lowest reserve (maximum AI memory & context) to highest reserve (heavy
    /// multitasking). Every step produces a strictly smaller AI/RAM budget so there are no
    /// duplicate or no-op notches.
    pub fn reserve_options(&self) -> Vec<ReserveOption> {
        let total_gb = (self.total_memory as f64 / GIB as f64).round() as u32;
        if total_gb < 4 {
            return Vec::new();
        }
        let min_gb = self.min_reserve_gb();
        let max_gb = self.max_reserve_gb();
        let snap: u32 = if total_gb <= 24 {
            2
        } else if total_gb <= 96 {
            4
        } else {
            8
        };
        let snap_val = |v: u32| -> u32 {
            let rounded = ((v + snap / 2) / snap) * snap;
            rounded.clamp(min_gb, max_gb)
        };

        let span = max_gb.saturating_sub(min_gb);
        let mut raw_steps = vec![min_gb];
        if span >= snap * 3 {
            raw_steps.push(snap_val(min_gb + span / 4));
            raw_steps.push(snap_val(min_gb + span / 2));
            raw_steps.push(max_gb);
        } else if span >= snap * 2 {
            raw_steps.push(snap_val(min_gb + span / 2));
            raw_steps.push(max_gb);
        } else if span >= 2 {
            raw_steps.push(max_gb);
        }

        // Deduplicate while ensuring every step after index 0 actually shrinks the budget.
        let mut choices: Vec<(u32, bool, Hardware)> = Vec::new();
        for (i, gb) in raw_steps.into_iter().enumerate() {
            let is_min = i == 0;
            let hw = if is_min {
                self.clone()
            } else {
                self.with_reserved_ram(Some(gb))
            };
            let dominates_prev = choices.last().is_some_and(|(prev_gb, _, prev_hw)| {
                let same_budget = if self.has_discrete_gpu() {
                    hw.ram_budget >= prev_hw.ram_budget
                } else {
                    hw.model_budget >= prev_hw.model_budget
                };
                gb <= *prev_gb || same_budget
            });
            if !dominates_prev {
                choices.push((gb, is_min, hw));
            }
        }

        let copy: &[(&str, &str)] = match choices.len() {
            0 => &[],
            1 => &[("Max AI", "Maximum memory for local models & context")],
            2 => &[
                ("Max AI", "Challenging tasks · No multitasking — maximizes model size & context"),
                ("Balanced", "Everyday work · Balance AI and other apps"),
            ],
            3 => &[
                ("Max AI", "Challenging tasks · No multitasking — maximizes model size & context"),
                ("Balanced", "Everyday work · Balance AI and other apps"),
                ("Multitask", "Simple tasks · Heavy multitasking — keeps generous RAM free"),
            ],
            _ => &[
                ("Max AI", "Challenging tasks · No multitasking — maximizes model size & context"),
                ("Focused", "Advanced tasks · Some multitasking — long context with light apps"),
                ("Balanced", "Everyday work · Balance AI and other apps"),
                ("Multitask", "Simple tasks · Heavy multitasking — keeps generous RAM free"),
            ],
        };

        choices
            .into_iter()
            .zip(copy.iter())
            .map(|((reserve_gb, is_system_min, hw), &(label, summary))| ReserveOption {
                reserve_gb,
                label,
                summary,
                ai_budget: hw.model_budget,
                ram_budget: hw.ram_budget,
                is_system_min,
            })
            .collect()
    }

    /// Constructs a synthetic discrete-GPU PC profile (useful in tests and sizing examples).
    pub fn discrete_pc(vram_total: u64, total_memory: u64) -> Self {
        let vram = (vram_total >= MIN_DISCRETE_VRAM).then_some(vram_total);
        Self {
            total_memory,
            vram_total: vram,
            model_budget: model_budget_with_vram(total_memory, false, None, vram),
            ram_budget: ram_budget(total_memory, false),
            unified_memory: false,
            splash_supported: false,
            basalt_supported: false,
            os: "linux",
            arch: "x86_64",
        }
    }

    /// Constructs a synthetic NVIDIA Blackwell PC profile (`sm_120`, Basalt-capable).
    pub fn blackwell_pc(vram_total: u64, total_memory: u64) -> Self {
        Self {
            basalt_supported: true,
            ..Self::discrete_pc(vram_total, total_memory)
        }
    }
}

/// One stepped "Reserve for other apps" preset tailored to a machine's RAM and GPU budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReserveOption {
    /// Whole GiB reserved for the OS and other applications.
    pub reserve_gb: u32,
    /// Compact label for the stepped selector (`Max AI`, `Focused`, `Balanced`, `Multitask`).
    pub label: &'static str,
    /// Plain-English multitasking description for tooltips and subtitles.
    pub summary: &'static str,
    /// Resulting GPU/model memory budget in bytes.
    pub ai_budget: u64,
    /// Resulting host RAM budget in bytes.
    pub ram_budget: u64,
    /// True when this step corresponds to the system's minimum reserve (`reserved_ram_gb = None`).
    pub is_system_min: bool,
}

/// On Apple Silicon, Metal may wire about two thirds of memory up to 36 GB and three quarters
/// above, unless `iogpu.wired_limit_mb` raises it. On discrete-GPU machines, weights and GPU
/// buffers are bounded by VRAM (less a small display/runtime reserve); without a detected discrete
/// GPU, the model runs from system RAM after the OS reserve.
pub fn model_budget(total: u64, unified: bool, wired_limit: Option<u64>) -> u64 {
    model_budget_with_vram(total, unified, wired_limit, None)
}

pub fn model_budget_with_vram(total: u64, unified: bool, wired_limit: Option<u64>, vram_total: Option<u64>) -> u64 {
    let ram = ram_budget(total, unified);
    if !unified {
        return match vram_total {
            Some(vram) => vram.saturating_sub(VRAM_RESERVED),
            None => ram,
        };
    }
    let gpu_limit = wired_limit.unwrap_or(if total <= 36 * GIB { total / 3 * 2 } else { total / 4 * 3 });
    gpu_limit.min(ram)
}

/// Memory left after the reserve; on small Apple Silicon machines, at least half of it.
pub fn ram_budget(total: u64, unified: bool) -> u64 {
    let after_reserve = total.saturating_sub(RESERVED);
    if unified { after_reserve.max(total / 2) } else { after_reserve }
}

fn parse_vram_env(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let gb: f64 = trimmed.parse().ok()?;
    if !gb.is_finite() || gb <= 0.0 {
        return None;
    }
    let bytes = (gb * GIB as f64).round() as u64;
    (bytes >= MIN_DISCRETE_VRAM).then_some(bytes)
}

/// Parses `nvidia-smi --query-gpu=compute_cap --format=csv,noheader,nounits` output
/// (e.g. `"12.0"` for RTX 50-series `sm_120`, `"12.1"` for DGX/RTX Spark `sm_121`) and
/// returns `true` when at least one GPU reports NVIDIA Blackwell (`compute_cap >= 12.0`).
pub fn parse_nvidia_blackwell_support(output: &str) -> bool {
    for line in output.lines() {
        let token = line.split_whitespace().next().unwrap_or("").trim().trim_end_matches(',');
        let Some((maj_str, min_str)) = token.split_once('.') else {
            continue;
        };
        let Ok(major) = maj_str.parse::<u32>() else {
            continue;
        };
        let Ok(_minor) = min_str.parse::<u32>() else {
            continue;
        };
        if major >= 12 {
            return true;
        }
    }
    false
}

/// Parses `nvidia-smi --query-gpu=memory.total --format=csv,noheader,nounits` output (MiB per line)
/// into total VRAM bytes across GPUs.
pub fn parse_nvidia_smi_mib(output: &str) -> Option<u64> {
    let mut total_bytes: u64 = 0;
    for line in output.lines() {
        let token = line.split_whitespace().next().unwrap_or("").trim().trim_end_matches(',');
        let Ok(mib) = token.parse::<u64>() else {
            continue;
        };
        let bytes = mib.saturating_mul(1 << 20);
        if bytes >= MIN_DISCRETE_VRAM {
            total_bytes = total_bytes.saturating_add(bytes);
        }
    }
    (total_bytes >= MIN_DISCRETE_VRAM).then_some(total_bytes)
}

fn detect_discrete_vram() -> Option<u64> {
    if let Ok(raw) = std::env::var(VRAM_ENV) {
        return parse_vram_env(&raw);
    }
    let mut cmd = std::process::Command::new("nvidia-smi");
    cmd.args(["--query-gpu=memory.total", "--format=csv,noheader,nounits"]);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    if let Ok(out) = cmd.output()
        && out.status.success()
        && let Some(vram) = parse_nvidia_smi_mib(&String::from_utf8_lossy(&out.stdout))
    {
        return Some(vram);
    }
    #[cfg(target_os = "linux")]
    if let Some(vram) = detect_linux_drm_vram() {
        return Some(vram);
    }
    #[cfg(target_os = "windows")]
    if let Some(vram) = detect_windows_registry_vram() {
        return Some(vram);
    }
    None
}

#[cfg(target_os = "linux")]
fn detect_linux_drm_vram() -> Option<u64> {
    let mut total_bytes: u64 = 0;
    let entries = std::fs::read_dir("/sys/class/drm").ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else { continue };
        if !name_str.starts_with("card") || name_str.contains('-') {
            continue;
        }
        let vram_path = entry.path().join("device/mem_info_vram_total");
        let Ok(text) = std::fs::read_to_string(vram_path) else { continue };
        let Ok(bytes) = text.trim().parse::<u64>() else { continue };
        if bytes >= MIN_DISCRETE_VRAM {
            total_bytes = total_bytes.saturating_add(bytes);
        }
    }
    (total_bytes >= MIN_DISCRETE_VRAM).then_some(total_bytes)
}

#[cfg(target_os = "windows")]
fn detect_windows_registry_vram() -> Option<u64> {
    use std::os::windows::process::CommandExt;
    let out = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-Command",
            "Get-ItemProperty -Path 'HKLM:\\SYSTEM\\ControlSet001\\Control\\Class\\{4d36e968-e325-11ce-bfc1-08002be10318}\\0*' -Name 'HardwareInformation.qwMemorySize' -ErrorAction SilentlyContinue | ForEach-Object { $_.'HardwareInformation.qwMemorySize' }",
        ])
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let mut total_bytes: u64 = 0;
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Ok(bytes) = line.trim().parse::<u64>() else { continue };
        if bytes >= MIN_DISCRETE_VRAM {
            total_bytes = total_bytes.saturating_add(bytes);
        }
    }
    (total_bytes >= MIN_DISCRETE_VRAM).then_some(total_bytes)
}

fn macos_wired_limit() -> Option<u64> {
    let out = std::process::Command::new("/usr/sbin/sysctl").args(["-n", "iogpu.wired_limit_mb"]).output().ok()?;
    let mb: u64 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
    (mb > 0).then(|| mb.checked_mul(1024 * 1024)).flatten()
}

/// Live host memory breakdown used to decide whether background automation (such as PR watch
/// auto-fix) can safely auto-load a local model without pushing the system into swap or
/// starving active user apps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SystemMemorySnapshot {
    /// Total physical RAM in bytes.
    pub total: u64,
    /// Non-purgeable application memory in bytes (on macOS: `Anonymous - Purgeable`, matching
    /// Activity Monitor's "App Memory").
    pub app_memory: u64,
    /// Kernel / GPU wired memory in bytes (cannot be paged out).
    pub wired: u64,
    /// RAM currently occupied by the VM compressor in bytes (`0` on platforms without it).
    pub compressed: u64,
    /// Swap currently used in bytes.
    pub swap_used: u64,
    /// Kernel VM pressure level (`1` = normal, `2` = warn, `4` = critical on macOS).
    pub pressure_level: u32,
}

/// Why a background auto-load was declined based on current host memory pressure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackgroundLoadBlock {
    SwapInUse { swap_used: u64 },
    ElevatedPressure { level: u32 },
    InsufficientFreeMemory { available: u64, required: u64 },
}

impl BackgroundLoadBlock {
    /// Human-readable explanation suitable for system notifications and watch status.
    pub fn reason(&self) -> String {
        match *self {
            Self::SwapInUse { swap_used } => {
                format!("swap is in use ({})", format_bytes_human(swap_used))
            }
            Self::ElevatedPressure { level } => {
                let label = if level >= 4 { "critical" } else { "elevated" };
                format!("system memory pressure is {label}")
            }
            Self::InsufficientFreeMemory { available, required } => format!(
                "only {} free system memory after headroom (needs {})",
                format_bytes_human(available),
                format_bytes_human(required)
            ),
        }
    }
}

fn format_bytes_human(bytes: u64) -> String {
    if bytes >= GIB {
        format!("{:.1} GB", bytes as f64 / GIB as f64)
    } else if bytes >= (1 << 20) {
        format!("{:.0} MB", bytes as f64 / (1u64 << 20) as f64)
    } else if bytes >= 1024 {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

impl SystemMemorySnapshot {
    /// Reads current host memory, compression, wired, swap, and pressure metrics.
    /// Returns `None` if host memory metrics cannot be read reliably.
    pub fn detect() -> Option<Self> {
        #[cfg(target_os = "macos")]
        {
            Self::detect_macos()
        }
        #[cfg(not(target_os = "macos"))]
        {
            let mut system = sysinfo::System::new().ok()?;
            system.refresh_memory();
            let total = system.total_memory();
            if total == 0 {
                return None;
            }
            Some(Self {
                total,
                app_memory: system.used_memory(),
                wired: 0,
                compressed: 0,
                swap_used: system.used_swap(),
                pressure_level: 1,
            })
        }
    }

    #[cfg(target_os = "macos")]
    fn detect_macos() -> Option<Self> {
        let total = std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", "hw.memsize"])
            .output()
            .ok()
            .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<u64>().ok())
            .or_else(|| {
                let mut system = sysinfo::System::new().ok()?;
                system.refresh_memory();
                let t = system.total_memory();
                (t > 0).then_some(t)
            })?;

        let vm_out = std::process::Command::new("/usr/bin/vm_stat").output().ok()?;
        if !vm_out.status.success() {
            return None;
        }
        let (app_memory, wired, compressed) =
            parse_macos_vm_stat(&String::from_utf8_lossy(&vm_out.stdout))?;

        let swap_out = std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", "vm.swapusage"])
            .output()
            .ok()?;
        let swap_used = if swap_out.status.success() {
            parse_macos_swap_used(&String::from_utf8_lossy(&swap_out.stdout))?
        } else {
            return None;
        };

        let pressure_level = std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", "kern.memorystatus_vm_pressure_level"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<u32>().ok())
            .unwrap_or(1);

        Some(Self { total, app_memory, wired, compressed, swap_used, pressure_level })
    }

    /// Activity Monitor's "Memory Used": non-purgeable app memory + wired + compressed.
    pub fn effective_used(&self) -> u64 {
        self.app_memory
            .saturating_add(self.wired)
            .saturating_add(self.compressed)
    }

    /// Physical free + file cache + purgeable memory available without paging apps to swap.
    pub fn reclaimable_free(&self) -> u64 {
        self.total.saturating_sub(self.effective_used())
    }

    /// Headroom left untouched for macOS and active apps so a background auto-load never triggers swap.
    pub fn background_headroom_reserve(&self) -> u64 {
        RESERVED.max(self.total / 8).min(self.total)
    }

    /// Bytes safely available for a background model load right now.
    pub fn background_available(&self) -> u64 {
        self.reclaimable_free()
            .saturating_sub(self.background_headroom_reserve())
    }

    /// Evaluates whether a background task may auto-load a model requiring `required_bytes`.
    pub fn can_background_load(&self, required_bytes: u64) -> Result<(), BackgroundLoadBlock> {
        if self.swap_used > 0 {
            return Err(BackgroundLoadBlock::SwapInUse { swap_used: self.swap_used });
        }
        if self.pressure_level > 1 {
            return Err(BackgroundLoadBlock::ElevatedPressure { level: self.pressure_level });
        }
        let available = self.background_available();
        if required_bytes > available {
            return Err(BackgroundLoadBlock::InsufficientFreeMemory {
                available,
                required: required_bytes,
            });
        }
        Ok(())
    }
}

/// Parses macOS `vm_stat` output into `(app_memory, wired, compressed)` in bytes.
pub fn parse_macos_vm_stat(output: &str) -> Option<(u64, u64, u64)> {
    let mut lines = output.lines();
    let header = lines.next()?;
    let page_size: u64 = header
        .split("page size of ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|n| n.parse::<u64>().ok())
        .unwrap_or(if cfg!(target_arch = "aarch64") { 16_384 } else { 4_096 });

    let mut anonymous: Option<u64> = None;
    let mut purgeable: u64 = 0;
    let mut wired: Option<u64> = None;
    let mut compressed: u64 = 0;
    let mut active: u64 = 0;

    for line in lines {
        let Some((key, val)) = line.split_once(':') else {
            continue;
        };
        let count_str = val.trim().trim_end_matches('.');
        let Ok(pages) = count_str.parse::<u64>() else {
            continue;
        };
        match key.trim() {
            "Anonymous pages" => anonymous = Some(pages),
            "Pages purgeable" => purgeable = pages,
            "Pages wired down" => wired = Some(pages),
            "Pages occupied by compressor" => compressed = pages,
            "Pages active" => active = pages,
            _ => {}
        }
    }

    let wired_pages = wired?;
    // Prefer `Anonymous pages - Pages purgeable` (Activity Monitor's exact App Memory formula),
    // falling back to `Pages active` on older macOS outputs without `Anonymous pages`.
    let app_pages = anonymous.unwrap_or(active).saturating_sub(purgeable);
    Some((
        app_pages.saturating_mul(page_size),
        wired_pages.saturating_mul(page_size),
        compressed.saturating_mul(page_size),
    ))
}

/// Parses `sysctl -n vm.swapusage` (`total = 2048.00M  used = 356.88M  free = ...`) into bytes used.
pub fn parse_macos_swap_used(output: &str) -> Option<u64> {
    let after_used = output.split("used =").nth(1)?;
    let token = after_used.split_whitespace().next()?.trim();
    if token.is_empty() {
        return None;
    }
    let (num_str, mult): (&str, f64) = match token.as_bytes().last().copied() {
        Some(b'T' | b't') => (&token[..token.len() - 1], 1024.0 * 1024.0 * 1024.0 * 1024.0),
        Some(b'G' | b'g') => (&token[..token.len() - 1], 1024.0 * 1024.0 * 1024.0),
        Some(b'M' | b'm') => (&token[..token.len() - 1], 1024.0 * 1024.0),
        Some(b'K' | b'k') => (&token[..token.len() - 1], 1024.0),
        Some(b'B' | b'b') => (&token[..token.len() - 1], 1.0),
        _ => (token, 1.0),
    };
    let val: f64 = num_str.parse().ok()?;
    if !val.is_finite() || val < 0.0 {
        return None;
    }
    Some((val * mult).round() as u64)
}

/// Live host telemetry snapshot for the floating workspace info panel (CPU, GPU, memory, disk, hostname).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SystemMetrics {
    pub host_name: String,
    /// Aggregate CPU utilization percentage (`0.0..=100.0`).
    pub cpu_percent: f32,
    /// Aggregate GPU utilization percentage (`0.0..=100.0`) when supported by the host OS/driver.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_percent: Option<f32>,
    /// Used physical RAM in bytes (Activity Monitor–equivalent on macOS).
    pub memory_used: u64,
    /// Total physical RAM in bytes.
    pub memory_total: u64,
    /// Used space on the volume hosting the active workspace (or root volume) in bytes.
    pub disk_used: u64,
    /// Total space on that volume in bytes.
    pub disk_total: u64,
    /// Mount point label for the sampled volume (e.g. `"/"` or `"/System/Volumes/Data"`).
    pub disk_mount: String,
}

/// Stateful collector that reuses `sysinfo::System` and `sysinfo::Disks` so CPU usage deltas
/// are accurate and polling stays in-process with zero subprocess overhead.
pub struct SystemMetricsCollector {
    system: Option<sysinfo::System>,
    disks: Option<sysinfo::Disks>,
    host_name: String,
    sample_count: u64,
}

impl Default for SystemMetricsCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemMetricsCollector {
    pub fn new() -> Self {
        let mut system = sysinfo::System::new().ok();
        if let Some(sys) = system.as_mut() {
            sys.refresh_cpu_usage();
            sys.refresh_memory();
        }
        let disks = sysinfo::Disks::new_with_refreshed_list().ok();
        let host_name = normalize_host_name(sysinfo::System::host_name().ok().as_deref());
        Self {
            system,
            disks,
            host_name,
            sample_count: 0,
        }
    }

    /// Samples current CPU %, memory usage, and disk usage for `workspace_path` (or the root volume).
    pub fn sample(&mut self, workspace_path: Option<&std::path::Path>) -> SystemMetrics {
        self.sample_count = self.sample_count.wrapping_add(1);
        let (cpu_percent, memory_used, memory_total) = if let Some(sys) = self.system.as_mut() {
            sys.refresh_cpu_usage();
            sys.refresh_memory();
            let cpu = sys.global_cpu_usage();
            let cpu_clamped = if cpu.is_finite() { cpu.clamp(0.0, 100.0) } else { 0.0 };
            (cpu_clamped, sys.used_memory(), sys.total_memory())
        } else {
            (0.0, 0, 0)
        };

        // Refresh disk stats on the first sample and periodically (every 5th tick) so we keep
        // I/O negligible while still reflecting builds/downloads promptly.
        if let Some(disks) = self.disks.as_mut() {
            if self.sample_count == 1 || self.sample_count.is_multiple_of(5) {
                disks.refresh(true);
            }
        } else {
            self.disks = sysinfo::Disks::new_with_refreshed_list().ok();
        }

        let (disk_used, disk_total, disk_mount) = self
            .disks
            .as_ref()
            .and_then(|disks| pick_disk_stats(disks, workspace_path))
            .unwrap_or_else(|| (0, 0, String::new()));

        let gpu_percent = sample_gpu_percent();

        SystemMetrics {
            host_name: self.host_name.clone(),
            cpu_percent,
            gpu_percent,
            memory_used,
            memory_total,
            disk_used,
            disk_total,
            disk_mount,
        }
    }
}

/// Parses one or more newline-separated GPU utilization percentages (e.g. from `nvidia-smi` or
/// Linux sysfs `gpu_busy_percent`), returning the maximum active GPU percentage clamped to `0..=100`.
#[cfg(any(test, target_os = "linux", target_os = "windows"))]
fn parse_gpu_percent_lines(raw: &str) -> Option<f32> {
    let mut max_pct: Option<f32> = None;
    for line in raw.lines() {
        let trimmed = line.trim().trim_end_matches('%').trim();
        if let Ok(val) = trimmed.parse::<f32>()
            && val.is_finite()
        {
            let clamped = val.clamp(0.0, 100.0);
            max_pct = Some(max_pct.map_or(clamped, |prev| prev.max(clamped)));
        }
    }
    max_pct
}

/// Samples current GPU utilization percentage (`0.0..=100.0`) using in-process OS counters on macOS
/// (IOKit `IOAccelerator` `PerformanceStatistics`), sysfs / `nvidia-smi` on Linux, and `nvidia-smi`
/// on Windows.
#[cfg(target_os = "macos")]
fn sample_gpu_percent() -> Option<f32> {
    use std::ffi::{CStr, c_char, c_void};

    type CFAllocatorRef = *const c_void;
    type CFDictionaryRef = *const c_void;
    type CFMutableDictionaryRef = *mut c_void;
    type CFStringRef = *const c_void;
    type CFNumberRef = *const c_void;
    type CFTypeRef = *const c_void;
    type CFTypeID = usize;
    type KernReturn = i32;
    type MachPort = u32;
    type IoIterator = u32;
    type IoObject = u32;

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_CF_NUMBER_SINT64_TYPE: isize = 4;
    const K_CF_NUMBER_FLOAT64_TYPE: isize = 6;
    const KERN_SUCCESS: KernReturn = 0;

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOServiceMatching(name: *const c_char) -> CFMutableDictionaryRef;
        fn IOServiceGetMatchingServices(
            main_port: MachPort,
            matching: CFDictionaryRef,
            existing: *mut IoIterator,
        ) -> KernReturn;
        fn IOIteratorNext(iterator: IoIterator) -> IoObject;
        fn IORegistryEntryCreateCFProperties(
            entry: IoObject,
            properties: *mut CFMutableDictionaryRef,
            allocator: CFAllocatorRef,
            options: u32,
        ) -> KernReturn;
        fn IOObjectRelease(object: IoObject) -> KernReturn;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(
            alloc: CFAllocatorRef,
            c_str: *const c_char,
            encoding: u32,
        ) -> CFStringRef;
        fn CFDictionaryGetValue(the_dict: CFDictionaryRef, key: *const c_void) -> *const c_void;
        fn CFGetTypeID(cf: CFTypeRef) -> CFTypeID;
        fn CFDictionaryGetTypeID() -> CFTypeID;
        fn CFNumberGetTypeID() -> CFTypeID;
        fn CFNumberGetValue(
            number: CFNumberRef,
            the_type: isize,
            value_ptr: *mut c_void,
        ) -> u8;
        fn CFRelease(cf: CFTypeRef);
    }

    unsafe fn cf_dict_get_percent(dict: CFDictionaryRef, key: &CStr) -> Option<f32> {
        let cf_key = unsafe {
            CFStringCreateWithCString(std::ptr::null(), key.as_ptr(), K_CF_STRING_ENCODING_UTF8)
        };
        if cf_key.is_null() {
            return None;
        }
        let val = unsafe { CFDictionaryGetValue(dict, cf_key) };
        unsafe { CFRelease(cf_key) };
        if val.is_null() || unsafe { CFGetTypeID(val) != CFNumberGetTypeID() } {
            return None;
        }
        let mut int_val: i64 = 0;
        if unsafe {
            CFNumberGetValue(
                val,
                K_CF_NUMBER_SINT64_TYPE,
                (&mut int_val as *mut i64).cast::<c_void>(),
            )
        } != 0
        {
            return Some((int_val as f32).clamp(0.0, 100.0));
        }
        let mut float_val: f64 = 0.0;
        if unsafe {
            CFNumberGetValue(
                val,
                K_CF_NUMBER_FLOAT64_TYPE,
                (&mut float_val as *mut f64).cast::<c_void>(),
            )
        } != 0
            && float_val.is_finite()
        {
            return Some((float_val as f32).clamp(0.0, 100.0));
        }
        None
    }

    unsafe {
        let matching = IOServiceMatching(c"IOAccelerator".as_ptr());
        if matching.is_null() {
            return None;
        }
        let mut iter: IoIterator = 0;
        if IOServiceGetMatchingServices(0, matching.cast_const(), &mut iter) != KERN_SUCCESS {
            return None;
        }
        let perf_key = CFStringCreateWithCString(
            std::ptr::null(),
            c"PerformanceStatistics".as_ptr(),
            K_CF_STRING_ENCODING_UTF8,
        );
        if perf_key.is_null() {
            IOObjectRelease(iter);
            return None;
        }

        let mut max_util: Option<f32> = None;
        loop {
            let service = IOIteratorNext(iter);
            if service == 0 {
                break;
            }
            let mut props: CFMutableDictionaryRef = std::ptr::null_mut();
            if IORegistryEntryCreateCFProperties(service, &mut props, std::ptr::null(), 0)
                == KERN_SUCCESS
                && !props.is_null()
            {
                let perf_val = CFDictionaryGetValue(props.cast_const(), perf_key);
                if !perf_val.is_null() && CFGetTypeID(perf_val) == CFDictionaryGetTypeID() {
                    let util = cf_dict_get_percent(perf_val, c"Device Utilization %")
                        .or_else(|| cf_dict_get_percent(perf_val, c"Renderer Utilization %"))
                        .or_else(|| cf_dict_get_percent(perf_val, c"Tiler Utilization %"));
                    if let Some(u) = util {
                        max_util = Some(max_util.map_or(u, |prev| prev.max(u)));
                    }
                }
                CFRelease(props.cast_const());
            }
            IOObjectRelease(service);
        }

        CFRelease(perf_key);
        IOObjectRelease(iter);
        max_util
    }
}

#[cfg(target_os = "linux")]
fn sample_gpu_percent() -> Option<f32> {
    use std::sync::atomic::{AtomicBool, Ordering};
    static NVIDIA_SMI_MISSING: AtomicBool = AtomicBool::new(false);

    let mut max_pct: Option<f32> = None;
    if let Ok(entries) = std::fs::read_dir("/sys/class/drm") {
        for entry in entries.flatten() {
            let path = entry.path().join("device/gpu_busy_percent");
            if let Ok(raw) = std::fs::read_to_string(path)
                && let Some(val) = parse_gpu_percent_lines(&raw)
            {
                max_pct = Some(max_pct.map_or(val, |prev| prev.max(val)));
            }
        }
    }
    if max_pct.is_some() {
        return max_pct;
    }
    if NVIDIA_SMI_MISSING.load(Ordering::Relaxed) {
        return None;
    }
    let out = match std::process::Command::new("nvidia-smi")
        .args(["--query-gpu=utilization.gpu", "--format=csv,noheader,nounits"])
        .output()
    {
        Ok(out) => out,
        Err(e) => {
            if e.kind() == std::io::ErrorKind::NotFound {
                NVIDIA_SMI_MISSING.store(true, Ordering::Relaxed);
            }
            return None;
        }
    };
    if !out.status.success() {
        return None;
    }
    parse_gpu_percent_lines(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(target_os = "windows")]
fn sample_gpu_percent() -> Option<f32> {
    use std::os::windows::process::CommandExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    static NVIDIA_SMI_MISSING: AtomicBool = AtomicBool::new(false);
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    if NVIDIA_SMI_MISSING.load(Ordering::Relaxed) {
        return None;
    }
    let out = match std::process::Command::new("nvidia-smi")
        .args(["--query-gpu=utilization.gpu", "--format=csv,noheader,nounits"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    {
        Ok(out) => out,
        Err(e) => {
            if e.kind() == std::io::ErrorKind::NotFound {
                NVIDIA_SMI_MISSING.store(true, Ordering::Relaxed);
            }
            return None;
        }
    };
    if !out.status.success() {
        return None;
    }
    parse_gpu_percent_lines(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn sample_gpu_percent() -> Option<f32> {
    None
}

fn normalize_host_name(raw: Option<&str>) -> String {
    let trimmed = raw.unwrap_or("").trim();
    let stripped = trimmed
        .strip_suffix(".local")
        .or_else(|| trimmed.strip_suffix(".lan"))
        .unwrap_or(trimmed)
        .trim();
    if stripped.is_empty() {
        if cfg!(target_os = "macos") {
            "This Mac".into()
        } else {
            "Local machine".into()
        }
    } else {
        stripped.to_string()
    }
}

fn pick_disk_stats(
    disks: &[sysinfo::Disk],
    workspace_path: Option<&std::path::Path>,
) -> Option<(u64, u64, String)> {
    let entries: Vec<(std::path::PathBuf, u64, u64)> = disks
        .iter()
        .filter(|d| d.total_space() > 0)
        .map(|d| (d.mount_point().to_path_buf(), d.total_space(), d.available_space()))
        .collect();
    let (mount, total, avail) = select_best_disk_entry(&entries, workspace_path)?;
    let used = total.saturating_sub(*avail);
    Some((used, *total, mount.display().to_string()))
}

fn select_best_disk_entry<'a>(
    entries: &'a [(std::path::PathBuf, u64, u64)],
    workspace_path: Option<&std::path::Path>,
) -> Option<&'a (std::path::PathBuf, u64, u64)> {
    if entries.is_empty() {
        return None;
    }
    // Prefer the mounted volume with the longest path prefix matching `workspace_path`.
    if let Some(target) = workspace_path
        && let Some(best) = entries
            .iter()
            .filter(|(mount, _, _)| target.starts_with(mount))
            .max_by_key(|(mount, total, _)| (mount.as_os_str().len(), *total))
    {
        return Some(best);
    }
    // On macOS, `/System/Volumes/Data` (or `/`) is the primary user volume.
    if let Some(data_vol) = entries.iter().find(|(mount, _, _)| {
        mount == std::path::Path::new("/System/Volumes/Data") || mount == std::path::Path::new("/")
    }) {
        return Some(data_vol);
    }
    entries.iter().max_by_key(|(_, total, _)| *total)
}

/// Controls inference speed and thermal behavior to reduce fan noise and heat during long runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThermalMode {
    /// Full speed with no artificial pauses or power-saving runtime caps (default).
    #[default]
    FullSpeed,
    /// Full speed while cool; automatically inserts cooling pauses between consecutive agent
    /// turns when the host reports elevated thermal pressure or an NVIDIA GPU runs hot.
    Auto,
    /// Lower fan noise: applies cooler `llama-server` flags (`--poll 0`, `--prio -1`, capped
    /// prefill batch size & CPU threads) plus moderate cooling pauses (~65% duty cycle) between
    /// back-to-back inference calls.
    Quiet,
    /// Maximum cooling for laptops and warm rooms: cooler `llama-server` flags plus longer
    /// cooling pauses (~40% duty cycle) between back-to-back inference calls.
    Cool,
}

impl ThermalMode {
    pub const ALL: &'static [Self] = &[Self::FullSpeed, Self::Auto, Self::Quiet, Self::Cool];

    pub fn label(self) -> &'static str {
        match self {
            Self::FullSpeed => "Full speed",
            Self::Auto => "Auto (on heat)",
            Self::Quiet => "Quiet",
            Self::Cool => "Cool",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::FullSpeed => "Full",
            Self::Auto => "Auto",
            Self::Quiet => "Quiet",
            Self::Cool => "Cool",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::FullSpeed => {
                "Maximum performance with no artificial pauses or power-saving caps."
            }
            Self::Auto => {
                "Runs at full speed while cool; automatically adds short GPU cooling pauses between agent turns if macOS thermal pressure rises or an NVIDIA GPU exceeds 70 °C."
            }
            Self::Quiet => {
                "Reduces fan noise with cooler llama-server flags (--poll 0, low priority, capped prefill batch & CPU threads), Splash Energy Mode (--gpu-share 75), and ~65% duty-cycle cooling pauses between back-to-back turns."
            }
            Self::Cool => {
                "Keeps laptops and GPUs cool during long sessions with aggressive prefill/thread caps, Splash Power Saver (--gpu-share 50), and ~40% duty-cycle cooling pauses between back-to-back turns."
            }
        }
    }

    pub fn as_u8(self) -> u8 {
        match self {
            Self::FullSpeed => 0,
            Self::Auto => 1,
            Self::Quiet => 2,
            Self::Cool => 3,
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Auto,
            2 => Self::Quiet,
            3 => Self::Cool,
            _ => Self::FullSpeed,
        }
    }

    /// True when `llama-server` should be launched with lower-heat runtime flags
    /// (`--poll 0`, `--prio -1`, capped prefill batch & CPU threads).
    pub fn uses_cool_runtime_flags(self) -> bool {
        matches!(self, Self::Quiet | Self::Cool)
    }

    /// Splash 1.8.1+ `--gpu-share` percentage (`50..=100`) to pass at startup (`None` for 100%).
    pub fn splash_gpu_share(self) -> Option<u8> {
        match self {
            Self::FullSpeed | Self::Auto => None,
            Self::Quiet => Some(75),
            Self::Cool => Some(50),
        }
    }

    /// Live `POST /v1/gpu-share` percentage (`50..=100`) pushed to running Splash servers when
    /// switching Thermal Mode without restarting.
    pub fn splash_live_gpu_share_percent(self) -> u8 {
        self.splash_gpu_share().unwrap_or(100)
    }

    /// Returns `(batch_size, ubatch_size)` caps to limit peak prompt-prefill power spikes.
    pub fn cool_batch_sizes(self) -> Option<(u32, u32)> {
        match self {
            Self::Quiet => Some((1024, 256)),
            Self::Cool => Some((512, 128)),
            Self::FullSpeed | Self::Auto => None,
        }
    }

    /// Returns capped CPU thread count for `llama-server` when running in Quiet or Cool mode.
    pub fn cool_threads(self, logical_cpus: usize) -> Option<u32> {
        if logical_cpus == 0 {
            return None;
        }
        let target = match self {
            Self::Quiet => (logical_cpus / 2).max(2),
            Self::Cool => (logical_cpus / 3).max(2),
            Self::FullSpeed | Self::Auto => return None,
        };
        u32::try_from(target.min(logical_cpus)).ok()
    }

    /// Computes how long to let the GPU/CPU cool after an inference request that lasted `elapsed`.
    pub fn cooldown_for(self, elapsed: std::time::Duration, thermal: ThermalLevel) -> std::time::Duration {
        let secs = elapsed.as_secs_f64();
        if !secs.is_finite() || secs <= 0.0 {
            return std::time::Duration::ZERO;
        }
        let (min_elapsed, ratio, cap_secs) = match self {
            Self::FullSpeed => return std::time::Duration::ZERO,
            Self::Quiet => (0.5, 0.54, 8.0),
            Self::Cool => (0.3, 1.50, 15.0),
            Self::Auto => match thermal {
                ThermalLevel::Nominal => return std::time::Duration::ZERO,
                ThermalLevel::Warm => (0.5, 0.25, 3.0),
                ThermalLevel::Hot => (0.3, 1.00, 10.0),
                ThermalLevel::Critical => (0.2, 2.00, 18.0),
            },
        };
        if secs < min_elapsed {
            return std::time::Duration::ZERO;
        }
        std::time::Duration::from_secs_f64((secs * ratio).min(cap_secs))
    }
}

/// Coarse host thermal state used by [`ThermalMode::Auto`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThermalLevel {
    #[default]
    Nominal,
    Warm,
    Hot,
    Critical,
}

impl ThermalLevel {
    pub fn label(self) -> &'static str {
        match self {
            Self::Nominal => "Cool",
            Self::Warm => "Warm",
            Self::Hot => "Hot",
            Self::Critical => "Critical",
        }
    }
}

/// Snapshot of host GPU/SoC thermal pressure.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThermalStatus {
    pub level: ThermalLevel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_temp_c: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Parses `sysctl -n machdep.xcpm.cpu_thermal_level` output (`0..=100`) into a [`ThermalLevel`].
pub fn parse_macos_thermal_level(stdout: &str) -> Option<ThermalLevel> {
    let val: u32 = stdout.trim().parse().ok()?;
    Some(match val {
        0 => ThermalLevel::Nominal,
        1..=35 => ThermalLevel::Warm,
        36..=70 => ThermalLevel::Hot,
        _ => ThermalLevel::Critical,
    })
}

/// Parses `nvidia-smi --query-gpu=temperature.gpu --format=csv,noheader,nounits` output into the
/// hottest GPU's temperature in Celsius and corresponding [`ThermalLevel`].
pub fn parse_nvidia_temp_c(stdout: &str) -> Option<(u32, ThermalLevel)> {
    let max_c = stdout
        .lines()
        .filter_map(|line| line.trim().parse::<u32>().ok())
        .max()?;
    let level = match max_c {
        0..=69 => ThermalLevel::Nominal,
        70..=77 => ThermalLevel::Warm,
        78..=84 => ThermalLevel::Hot,
        _ => ThermalLevel::Critical,
    };
    Some((max_c, level))
}

/// Probes current host thermal status (in-process `NSProcessInfo.thermalState` on macOS for both
/// Apple Silicon and Intel, or NVIDIA GPU temp via `nvidia-smi` on Linux/Windows).
pub fn probe_thermal_status() -> ThermalStatus {
    #[cfg(target_os = "macos")]
    {
        use objc2_foundation::{NSProcessInfo, NSProcessInfoThermalState};
        let state = NSProcessInfo::processInfo().thermalState();
        let level = match state {
            NSProcessInfoThermalState::Nominal => ThermalLevel::Nominal,
            NSProcessInfoThermalState::Fair => ThermalLevel::Warm,
            NSProcessInfoThermalState::Serious => ThermalLevel::Hot,
            NSProcessInfoThermalState::Critical => ThermalLevel::Critical,
            _ => ThermalLevel::Nominal,
        };
        let detail = match level {
            ThermalLevel::Nominal => None,
            other => Some(format!("macOS thermal pressure: {}", other.label())),
        };
        ThermalStatus {
            level,
            gpu_temp_c: None,
            detail,
        }
    }
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    {
        if !NVIDIA_SMI_MISSING.load(std::sync::atomic::Ordering::Relaxed) {
            let mut cmd = std::process::Command::new("nvidia-smi");
            cmd.args(["--query-gpu=temperature.gpu", "--format=csv,noheader,nounits"]);
            #[cfg(target_os = "windows")]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
            }
            match cmd.output() {
                Ok(out)
                    if out.status.success()
                        && let Some((temp_c, level)) =
                            parse_nvidia_temp_c(&String::from_utf8_lossy(&out.stdout)) =>
                {
                    return ThermalStatus {
                        level,
                        gpu_temp_c: Some(temp_c),
                        detail: Some(format!("GPU {temp_c} °C")),
                    };
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    NVIDIA_SMI_MISSING.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                _ => {}
            }
        }
        ThermalStatus::default()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        ThermalStatus::default()
    }
}

/// Shared runtime thermal pacer used by the local guard proxy to insert 0%-GPU cooling pauses
/// between back-to-back inference requests when [`ThermalMode`] is active.
pub struct ThermalPacer {
    mode: std::sync::atomic::AtomicU8,
    cooldown_until: std::sync::Mutex<Option<std::time::Instant>>,
    cached_thermal: std::sync::Arc<std::sync::Mutex<(Option<std::time::Instant>, ThermalStatus)>>,
    #[cfg(not(target_os = "macos"))]
    refresh_in_flight: std::sync::Arc<std::sync::atomic::AtomicBool>,
    total_cooldown_ms: std::sync::atomic::AtomicU64,
}

impl ThermalPacer {
    const THERMAL_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(5);

    pub fn new(mode: ThermalMode) -> Self {
        Self {
            mode: std::sync::atomic::AtomicU8::new(mode.as_u8()),
            cooldown_until: std::sync::Mutex::new(None),
            cached_thermal: std::sync::Arc::new(std::sync::Mutex::new((
                None,
                ThermalStatus::default(),
            ))),
            #[cfg(not(target_os = "macos"))]
            refresh_in_flight: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            total_cooldown_ms: std::sync::atomic::AtomicU64::new(0),
        }
    }

    pub fn mode(&self) -> ThermalMode {
        ThermalMode::from_u8(self.mode.load(std::sync::atomic::Ordering::Relaxed))
    }

    pub fn set_mode(&self, mode: ThermalMode) {
        self.mode.store(mode.as_u8(), std::sync::atomic::Ordering::Relaxed);
        if mode == ThermalMode::FullSpeed {
            *self.cooldown_until.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }

    pub fn total_cooldown_ms(&self) -> u64 {
        self.total_cooldown_ms.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn thermal_status(&self) -> ThermalStatus {
        let now = std::time::Instant::now();
        let cached = {
            let guard = self.cached_thermal.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ts) = guard.0
                && now.saturating_duration_since(ts) < Self::THERMAL_CACHE_TTL
            {
                return guard.1.clone();
            }
            guard.1.clone()
        };
        #[cfg(target_os = "macos")]
        {
            let _ = cached;
            // In-process NSProcessInfo query (microseconds, no subprocess).
            let fresh = probe_thermal_status();
            let mut guard = self.cached_thermal.lock().unwrap_or_else(|e| e.into_inner());
            *guard = (Some(now), fresh.clone());
            fresh
        }
        #[cfg(not(target_os = "macos"))]
        {
            // Never block GPUI render or Tokio worker threads on `nvidia-smi`: return the cached
            // reading immediately and refresh asynchronously at most once in flight.
            if self
                .refresh_in_flight
                .compare_exchange(
                    false,
                    true,
                    std::sync::atomic::Ordering::AcqRel,
                    std::sync::atomic::Ordering::Relaxed,
                )
                .is_ok()
            {
                let cache = std::sync::Arc::clone(&self.cached_thermal);
                let flag = std::sync::Arc::clone(&self.refresh_in_flight);
                let run = move || {
                    let fresh = probe_thermal_status();
                    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
                    *guard = (Some(std::time::Instant::now()), fresh);
                    flag.store(false, std::sync::atomic::Ordering::Release);
                };
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn_blocking(run);
                } else {
                    let flag_err = std::sync::Arc::clone(&self.refresh_in_flight);
                    if std::thread::Builder::new()
                        .name("thermal-probe".into())
                        .spawn(run)
                        .is_err()
                    {
                        flag_err.store(false, std::sync::atomic::Ordering::Release);
                    }
                }
            }
            cached
        }
    }

    /// Remaining cooling pause right now (zero when FullSpeed or no active cooldown window).
    pub fn cooldown_remaining(&self) -> std::time::Duration {
        if self.mode() == ThermalMode::FullSpeed {
            return std::time::Duration::ZERO;
        }
        let now = std::time::Instant::now();
        let guard = self.cooldown_until.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .map(|until| until.saturating_duration_since(now))
            .unwrap_or(std::time::Duration::ZERO)
    }

    /// Sleeps asynchronously if a prior inference turn scheduled a cooling window that has not
    /// yet elapsed. Returns immediately when the user paused naturally between prompts.
    pub async fn wait_if_cooling(&self) {
        let wait = self.cooldown_remaining();
        if !wait.is_zero() {
            self.total_cooldown_ms.fetch_add(
                wait.as_millis().min(u64::MAX as u128) as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
            tokio::time::sleep(wait).await;
        }
    }

    /// Records the completion of one inference request and schedules a cooling window if needed.
    pub fn record_inference_duration(&self, elapsed: std::time::Duration) {
        let mode = self.mode();
        if mode == ThermalMode::FullSpeed {
            return;
        }
        let thermal = if mode == ThermalMode::Auto {
            self.thermal_status().level
        } else {
            ThermalLevel::Nominal
        };
        let cooldown = mode.cooldown_for(elapsed, thermal);
        if cooldown.is_zero() {
            return;
        }
        let until = std::time::Instant::now() + cooldown;
        let mut guard = self.cooldown_until.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(match *guard {
            Some(prev) => prev.max(until),
            None => until,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apple_silicon_budgets() {
        // 8 GB: the 4 GB reserve is tighter than the GPU limit.
        assert_eq!(model_budget(8 * GIB, true, None), 4 * GIB);
        assert_eq!(model_budget(16 * GIB, true, None), 16 * GIB / 3 * 2);
        assert_eq!(model_budget(64 * GIB, true, None), 48 * GIB);
        assert_eq!(model_budget(64 * GIB, true, Some(56 * GIB)), 56 * GIB);
        // A raised wired limit still leaves the reserve.
        assert_eq!(model_budget(64 * GIB, true, Some(64 * GIB)), 60 * GIB);
    }

    #[test]
    fn ram_budget_is_beyond_the_gpu_limit() {
        assert_eq!(ram_budget(64 * GIB, true), 60 * GIB);
        assert_eq!(ram_budget(16 * GIB, true), 12 * GIB);
        assert_eq!(ram_budget(8 * GIB, true), 4 * GIB);
        assert_eq!(ram_budget(32 * GIB, false), 28 * GIB);
    }

    #[test]
    fn less_takes_from_both_budgets() {
        let hardware = Hardware { total_memory: 16 * GIB, vram_total: None, model_budget: 10 * GIB, ram_budget: 12 * GIB, unified_memory: true, splash_supported: false, basalt_supported: false, os: "macos", arch: "aarch64" };
        let left = hardware.less(5 * GIB);
        assert_eq!((left.model_budget, left.ram_budget, left.total_memory), (5 * GIB, 7 * GIB, 16 * GIB));
        assert_eq!(hardware.less(20 * GIB).model_budget, 0);
    }

    #[test]
    fn discrete_gpu_splits_vram_and_host_ram_budgets() {
        let pc = Hardware::discrete_pc(24 * GIB, 64 * GIB);
        assert!(pc.has_discrete_gpu());
        assert_eq!(pc.vram_total, Some(24 * GIB));
        assert_eq!(pc.model_budget, 24 * GIB - VRAM_RESERVED);
        assert_eq!(pc.ram_budget, 60 * GIB);
        // GPU-resident memory does not consume host RAM on discrete GPUs.
        assert_eq!(pc.host_ram_for(22 * GIB, 13 * GIB), 13 * GIB);
        let after_judge = pc.less(5 * GIB);
        assert_eq!(after_judge.model_budget, pc.model_budget - 5 * GIB);
        assert_eq!(after_judge.ram_budget, 60 * GIB);

        assert_eq!(parse_nvidia_smi_mib("24576\n"), Some(24 * GIB));
        assert_eq!(parse_nvidia_smi_mib("24576\n24576\n"), Some(48 * GIB));
        assert_eq!(parse_nvidia_smi_mib("512\n"), None);
        assert_eq!(parse_vram_env("24"), Some(24 * GIB));
        assert_eq!(parse_vram_env("0"), None);
    }

    #[test]
    fn other_platforms_keep_a_reserve() {
        assert_eq!(model_budget(32 * GIB, false, None), 28 * GIB);
        assert_eq!(model_budget(2 * GIB, false, None), 0);
    }

    #[test]
    fn parses_macos_vm_stat_and_swapusage() {
        let sample = "\
Mach Virtual Memory Statistics: (page size of 16384 bytes)
Pages free:                                   445013.
Pages active:                                1327713.
Pages wired down:                             341372.
Pages purgeable:                                9648.
Anonymous pages:                             1139095.
Pages occupied by compressor:                 205050.
";
        let (app, wired, compressed) = parse_macos_vm_stat(sample).unwrap();
        assert_eq!(app, (1_139_095 - 9_648) * 16_384);
        assert_eq!(wired, 341_372 * 16_384);
        assert_eq!(compressed, 205_050 * 16_384);

        assert_eq!(
            parse_macos_swap_used("total = 0.00M  used = 0.00M  free = 0.00M  (encrypted)"),
            Some(0)
        );
        assert_eq!(
            parse_macos_swap_used("total = 2048.00M  used = 356.88M  free = 1691.12M  (encrypted)"),
            Some((356.88 * 1024.0 * 1024.0_f64).round() as u64)
        );
        assert_eq!(
            parse_macos_swap_used("total = 4.00G  used = 1.50G  free = 2.50G"),
            Some((1.5 * 1024.0 * 1024.0 * 1024.0_f64).round() as u64)
        );
    }

    #[test]
    fn background_load_blocks_on_swap_pressure_or_insufficient_headroom() {
        let base = SystemMemorySnapshot {
            total: 64 * GIB,
            app_memory: 18 * GIB,
            wired: 6 * GIB,
            compressed: 2 * GIB,
            swap_used: 0,
            pressure_level: 1,
        };
        // 64 - 26 = 38 GiB reclaimable, minus 8 GiB reserve (total/8) = 30 GiB available.
        assert_eq!(base.effective_used(), 26 * GIB);
        assert_eq!(base.reclaimable_free(), 38 * GIB);
        assert_eq!(base.background_headroom_reserve(), 8 * GIB);
        assert_eq!(base.background_available(), 30 * GIB);
        assert_eq!(base.can_background_load(24 * GIB), Ok(()));

        // Needs more than available headroom -> blocked.
        assert_eq!(
            base.can_background_load(32 * GIB),
            Err(BackgroundLoadBlock::InsufficientFreeMemory {
                available: 30 * GIB,
                required: 32 * GIB,
            })
        );

        // Any swap used -> blocked immediately.
        let with_swap = SystemMemorySnapshot { swap_used: 128 << 20, ..base };
        assert_eq!(
            with_swap.can_background_load(4 * GIB),
            Err(BackgroundLoadBlock::SwapInUse { swap_used: 128 << 20 })
        );

        // Elevated kernel pressure -> blocked immediately.
        let high_pressure = SystemMemorySnapshot { pressure_level: 2, ..base };
        assert_eq!(
            high_pressure.can_background_load(4 * GIB),
            Err(BackgroundLoadBlock::ElevatedPressure { level: 2 })
        );
    }

    #[test]
    fn normalizes_host_name_and_picks_workspace_disk() {
        assert_eq!(normalize_host_name(Some("Mac-J0Y6L29KGP.local")), "Mac-J0Y6L29KGP");
        assert_eq!(normalize_host_name(Some("omarchy.lan")), "omarchy");
        assert_eq!(normalize_host_name(Some("  workstation  ")), "workstation");
        assert!(!normalize_host_name(None).is_empty());
        assert!(!normalize_host_name(Some("   ")).is_empty());

        let entries = vec![
            (std::path::PathBuf::from("/"), 1_000, 400),
            (std::path::PathBuf::from("/Volumes/Work"), 2_000, 500),
            (std::path::PathBuf::from("/System/Volumes/Data"), 1_000, 300),
        ];
        let picked = select_best_disk_entry(
            &entries,
            Some(std::path::Path::new("/Volumes/Work/repo")),
        )
        .unwrap();
        assert_eq!(picked.0, std::path::PathBuf::from("/Volumes/Work"));

        let fallback = select_best_disk_entry(&entries, None).unwrap();
        assert_eq!(fallback.0, std::path::PathBuf::from("/"));
    }

    #[test]
    fn reserve_options_are_monotonic_and_respect_wired_limit() {
        // 64 GB Mac with default 48 GB wired limit (16 GB minimum reserve).
        let mac64 = Hardware {
            total_memory: 64 * GIB,
            vram_total: None,
            model_budget: model_budget(64 * GIB, true, None),
            ram_budget: ram_budget(64 * GIB, true),
            unified_memory: true,
            splash_supported: false,
            basalt_supported: false,
            os: "macos",
            arch: "aarch64",
        };
        let opts = mac64.reserve_options();
        assert_eq!(opts.len(), 4);
        assert_eq!(opts[0].reserve_gb, 16);
        assert!(opts[0].is_system_min);
        assert_eq!(opts[0].ai_budget, 48 * GIB);
        for pair in opts.windows(2) {
            assert!(pair[0].reserve_gb < pair[1].reserve_gb);
            assert!(pair[0].ai_budget > pair[1].ai_budget);
        }

        // Applying a 32 GB reserve trims unified model_budget to 32 GB.
        let reserved = mac64.with_reserved_ram(Some(32));
        assert_eq!(reserved.model_budget, 32 * GIB);
        assert_eq!(reserved.ram_budget, 32 * GIB);
        // None leaves hardware unchanged.
        assert_eq!(mac64.with_reserved_ram(None).model_budget, mac64.model_budget);

        // 64 GB Mac with raised wired limit (58 GB) starts at 6 GB reserve.
        let mac64_raised = Hardware {
            model_budget: model_budget(64 * GIB, true, Some(58 * GIB)),
            ..mac64.clone()
        };
        let raised_opts = mac64_raised.reserve_options();
        assert_eq!(raised_opts[0].reserve_gb, 6);
        assert_eq!(raised_opts[0].ai_budget, 58 * GIB);

        // Discrete-GPU PC trims host RAM budget without shrinking dedicated VRAM.
        let pc = Hardware::discrete_pc(24 * GIB, 64 * GIB);
        let pc_reserved = pc.with_reserved_ram(Some(32));
        assert_eq!(pc_reserved.model_budget, pc.model_budget);
        assert_eq!(pc_reserved.ram_budget, 32 * GIB);
        let pc_opts = pc.reserve_options();
        assert_eq!(pc_opts.len(), 4);
        assert_eq!(pc_opts[0].reserve_gb, 4);
        for pair in pc_opts.windows(2) {
            assert!(pair[0].ram_budget > pair[1].ram_budget);
        }

        // Oversized migrated reserve (e.g. 48 GB from a 64 GB Mac applied to a 16 GB Mac)
        // is clamped to max_reserve_gb() rather than zeroing out local model budget.
        let mac16 = Hardware {
            total_memory: 16 * GIB,
            vram_total: None,
            model_budget: model_budget(16 * GIB, true, None),
            ram_budget: ram_budget(16 * GIB, true),
            unified_memory: true,
            splash_supported: false,
            basalt_supported: false,
            os: "macos",
            arch: "aarch64",
        };
        let clamped = mac16.with_reserved_ram(Some(48));
        assert_eq!(clamped.model_budget, 6 * GIB);
    }

    #[test]
    fn parses_nvidia_blackwell_compute_capability() {
        assert!(parse_nvidia_blackwell_support("12.0\n"));
        assert!(parse_nvidia_blackwell_support("12.1\n"));
        assert!(parse_nvidia_blackwell_support("8.9\n12.0\n"));
        assert!(!parse_nvidia_blackwell_support("8.9\n"));
        assert!(!parse_nvidia_blackwell_support("8.6\n9.0\n"));
        assert!(!parse_nvidia_blackwell_support(""));
        assert!(!parse_nvidia_blackwell_support("NVIDIA-SMI has failed"));

        let bw = Hardware::blackwell_pc(24 * GIB, 64 * GIB);
        assert!(bw.basalt_supported);
        assert!(bw.has_discrete_gpu());
    }

    #[test]
    fn thermal_mode_parsers_cooldowns_and_pacer_behave_as_expected() {
        use std::time::Duration;

        assert_eq!(parse_macos_thermal_level("0\n"), Some(ThermalLevel::Nominal));
        assert_eq!(parse_macos_thermal_level("20\n"), Some(ThermalLevel::Warm));
        assert_eq!(parse_macos_thermal_level("55\n"), Some(ThermalLevel::Hot));
        assert_eq!(parse_macos_thermal_level("90\n"), Some(ThermalLevel::Critical));
        assert_eq!(parse_macos_thermal_level("n/a"), None);

        assert_eq!(parse_nvidia_temp_c("62\n"), Some((62, ThermalLevel::Nominal)));
        assert_eq!(parse_nvidia_temp_c("74\n"), Some((74, ThermalLevel::Warm)));
        assert_eq!(parse_nvidia_temp_c("55\n81\n"), Some((81, ThermalLevel::Hot)));
        assert_eq!(parse_nvidia_temp_c("88\n"), Some((88, ThermalLevel::Critical)));

        assert_eq!(ThermalMode::FullSpeed.cooldown_for(Duration::from_secs(10), ThermalLevel::Critical), Duration::ZERO);
        assert_eq!(ThermalMode::Auto.cooldown_for(Duration::from_secs(10), ThermalLevel::Nominal), Duration::ZERO);
        assert!(ThermalMode::Auto.cooldown_for(Duration::from_secs(10), ThermalLevel::Hot) >= Duration::from_secs(9));
        assert_eq!(ThermalMode::Quiet.cooldown_for(Duration::from_secs(100), ThermalLevel::Nominal), Duration::from_secs(8));
        assert_eq!(ThermalMode::Cool.cooldown_for(Duration::from_secs(100), ThermalLevel::Nominal), Duration::from_secs(15));

        assert_eq!(ThermalMode::FullSpeed.cool_threads(16), None);
        assert_eq!(ThermalMode::Quiet.cool_threads(16), Some(8));
        assert_eq!(ThermalMode::Cool.cool_threads(16), Some(5));
        assert_eq!(ThermalMode::FullSpeed.splash_gpu_share(), None);
        assert_eq!(ThermalMode::Auto.splash_gpu_share(), None);
        assert_eq!(ThermalMode::Quiet.splash_gpu_share(), Some(75));
        assert_eq!(ThermalMode::Cool.splash_gpu_share(), Some(50));
        assert_eq!(ThermalMode::FullSpeed.splash_live_gpu_share_percent(), 100);
        assert_eq!(ThermalMode::Quiet.splash_live_gpu_share_percent(), 75);
        assert_eq!(ThermalMode::Cool.splash_live_gpu_share_percent(), 50);

        let pacer = ThermalPacer::new(ThermalMode::Cool);
        pacer.record_inference_duration(Duration::from_secs(2));
        assert!(pacer.cooldown_remaining() > Duration::from_secs(2));
        // Switching back to FullSpeed immediately clears any pending cooldown.
        pacer.set_mode(ThermalMode::FullSpeed);
        assert_eq!(pacer.cooldown_remaining(), Duration::ZERO);
    }

    #[test]
    fn parses_and_clamps_gpu_utilization_lines() {
        assert_eq!(parse_gpu_percent_lines("42\n"), Some(42.0));
        assert_eq!(parse_gpu_percent_lines("18%\n73%\n"), Some(73.0));
        assert_eq!(parse_gpu_percent_lines("120\n"), Some(100.0));
        assert_eq!(parse_gpu_percent_lines("n/a\n"), None);
    }
}
