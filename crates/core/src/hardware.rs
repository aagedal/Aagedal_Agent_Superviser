//! How much memory a model may use on this machine.

use serde::Serialize;

const GIB: u64 = 1 << 30;

/// Memory left for the OS, the harness and a browser when nothing else limits the model.
const RESERVED: u64 = 4 * GIB;

#[derive(Debug, Clone, Serialize)]
pub struct Hardware {
    pub total_memory: u64,
    /// Bytes a loaded model (weights, KV cache and buffers) may take.
    pub model_budget: u64,
    /// Bytes llama-server may take in all: the loaded model and what it keeps in plain RAM,
    /// which the GPU limit behind `model_budget` doesn't apply to.
    pub ram_budget: u64,
    /// True on Apple Silicon, where the GPU shares system memory.
    pub unified_memory: bool,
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
        Self {
            total_memory: total,
            model_budget: model_budget(total, unified, wired_limit),
            ram_budget: ram_budget(total, unified),
            unified_memory: unified,
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
        }
    }

    /// The budgets left once `bytes` go to something else running beside the model.
    pub fn less(&self, bytes: u64) -> Self {
        Self { model_budget: self.model_budget.saturating_sub(bytes), ram_budget: self.ram_budget.saturating_sub(bytes), ..self.clone() }
    }
}

/// On Apple Silicon, Metal may wire about two thirds of memory up to 36 GB and three quarters
/// above, unless `iogpu.wired_limit_mb` raises it. Elsewhere the model runs from system RAM
/// (or spills to it), so we keep a fixed reserve. Discrete-GPU VRAM is not considered yet.
pub fn model_budget(total: u64, unified: bool, wired_limit: Option<u64>) -> u64 {
    let ram = ram_budget(total, unified);
    if !unified {
        return ram;
    }
    let gpu_limit = wired_limit.unwrap_or(if total <= 36 * GIB { total / 3 * 2 } else { total / 4 * 3 });
    gpu_limit.min(ram)
}

/// Memory left after the reserve; on small Apple Silicon machines, at least half of it.
pub fn ram_budget(total: u64, unified: bool) -> u64 {
    let after_reserve = total.saturating_sub(RESERVED);
    if unified { after_reserve.max(total / 2) } else { after_reserve }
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
        let hardware = Hardware { total_memory: 16 * GIB, model_budget: 10 * GIB, ram_budget: 12 * GIB, unified_memory: true, os: "macos", arch: "aarch64" };
        let left = hardware.less(5 * GIB);
        assert_eq!((left.model_budget, left.ram_budget, left.total_memory), (5 * GIB, 7 * GIB, 16 * GIB));
        assert_eq!(hardware.less(20 * GIB).model_budget, 0);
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
}
