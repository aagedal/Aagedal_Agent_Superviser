//! Host memory pressure and per-process memory, read with direct system calls.
//!
//! Under memory pressure a new process may fail to start, so nothing here spawns one: the
//! pressure level comes from `sysctlbyname` and each process's memory from `proc_pid_rusage`
//! (its physical footprint, the number Activity Monitor shows as "Memory"). Other platforms
//! report no pressure level and no footprints.

use std::collections::HashSet;

/// macOS `kern.memorystatus_vm_pressure_level`, as a level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum PressureLevel {
    #[default]
    Normal,
    Warning,
    Critical,
}

impl PressureLevel {
    /// Maps the kernel's raw value (`1` normal, `2` warning, `4` critical).
    pub fn from_raw(raw: u32) -> Self {
        match raw {
            0 | 1 => Self::Normal,
            2 | 3 => Self::Warning,
            _ => Self::Critical,
        }
    }

    pub fn is_elevated(self) -> bool {
        self != Self::Normal
    }
}

/// The raw kernel pressure level (`1` normal, `2` warning, `4` critical), or `None` where the
/// platform has none or the call fails.
pub fn pressure_level_raw() -> Option<u32> {
    #[cfg(target_os = "macos")]
    {
        let mut value: u32 = 0;
        let mut size = std::mem::size_of::<u32>();
        // SAFETY: the name is a NUL-terminated C string, `value` is a writable u32 and `size`
        // holds its length; the kernel writes at most `size` bytes.
        let rc = unsafe {
            libc::sysctlbyname(
                c"kern.memorystatus_vm_pressure_level".as_ptr(),
                (&mut value as *mut u32).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        (rc == 0 && size == std::mem::size_of::<u32>()).then_some(value)
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// The current pressure level, or `None` where it can't be read.
pub fn pressure_level() -> Option<PressureLevel> {
    pressure_level_raw().map(PressureLevel::from_raw)
}

/// A process's physical footprint in bytes (macOS `ri_phys_footprint`), or `None` if it has
/// exited, isn't ours to inspect, or the platform has no such number.
pub fn physical_footprint(pid: u32) -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        let pid = i32::try_from(pid).ok()?;
        // SAFETY: `rusage_info_v2` is plain old data, so all-zero is a valid value.
        let mut info: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a writable `rusage_info_v2`, the struct the V2 flavor fills in.
        let rc = unsafe {
            libc::proc_pid_rusage(
                pid,
                libc::RUSAGE_INFO_V2,
                (&mut info as *mut libc::rusage_info_v2).cast(),
            )
        };
        (rc == 0 && info.ri_phys_footprint > 0).then_some(info.ri_phys_footprint)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
        None
    }
}

/// Direct children of `pid` (empty where the platform can't list them).
pub fn child_pids(pid: u32) -> Vec<u32> {
    #[cfg(target_os = "macos")]
    {
        let Ok(ppid) = i32::try_from(pid) else {
            return Vec::new();
        };
        let mut capacity = 64usize;
        loop {
            let mut buf = vec![0i32; capacity];
            let bytes = i32::try_from(capacity * std::mem::size_of::<i32>()).unwrap_or(i32::MAX);
            // SAFETY: `buf` holds `capacity` i32s and `bytes` is its size in bytes.
            let n = unsafe { libc::proc_listchildpids(ppid, buf.as_mut_ptr().cast(), bytes) };
            if n <= 0 {
                return Vec::new();
            }
            let n = n as usize;
            // A full buffer may have cut the list short: grow and ask again.
            if n >= capacity && capacity < 16_384 {
                capacity *= 4;
                continue;
            }
            buf.truncate(n.min(capacity));
            return buf.into_iter().filter(|&p| p > 0).map(|p| p as u32).collect();
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
        Vec::new()
    }
}

/// `pid` and all its descendants, parents before children. `seen` stops cycles and lets a
/// caller keep processes it already counted out of later trees.
pub fn process_tree(pid: u32, seen: &mut HashSet<u32>) -> Vec<u32> {
    let mut out = Vec::new();
    let mut stack = vec![pid];
    while let Some(next) = stack.pop() {
        if !seen.insert(next) {
            continue;
        }
        out.push(next);
        stack.extend(child_pids(next));
    }
    out
}

/// The physical footprint of `pid` plus its descendants that aren't in `seen` yet (and marks
/// them seen). `None` when `pid` was already counted or could not be read.
pub fn tree_footprint(pid: u32, seen: &mut HashSet<u32>) -> Option<u64> {
    if seen.contains(&pid) {
        return None;
    }
    let own = physical_footprint(pid)?;
    let children: u64 = process_tree(pid, seen)
        .into_iter()
        .skip(1)
        .filter_map(physical_footprint)
        .sum();
    Some(own.saturating_add(children))
}

/// A process's short name (its executable name, as `ps -c` shows it).
pub fn process_name(pid: u32) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let pid = i32::try_from(pid).ok()?;
        let mut buf = [0u8; 256];
        // SAFETY: `buf` is writable for its full length, which is passed as the size.
        let n = unsafe { libc::proc_name(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
        if n <= 0 {
            return None;
        }
        let name = String::from_utf8_lossy(&buf[..n as usize]).trim().to_string();
        (!name.is_empty()).then_some(name)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
        None
    }
}

/// Memory as people read it: `21.4 GB`, `640 MB`.
pub fn format_memory(bytes: u64) -> String {
    crate::hardware::format_bytes_human(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_levels_map_like_the_kernel_reports_them() {
        assert_eq!(PressureLevel::from_raw(1), PressureLevel::Normal);
        assert_eq!(PressureLevel::from_raw(2), PressureLevel::Warning);
        assert_eq!(PressureLevel::from_raw(4), PressureLevel::Critical);
        assert_eq!(PressureLevel::from_raw(0), PressureLevel::Normal);
        assert!(!PressureLevel::Normal.is_elevated());
        assert!(PressureLevel::Warning.is_elevated());
        assert!(PressureLevel::Critical > PressureLevel::Warning);
    }

    #[test]
    fn formats_memory_with_one_decimal_gigabyte() {
        assert_eq!(format_memory((21.4 * (1u64 << 30) as f64) as u64), "21.4 GB");
        assert_eq!(format_memory(640 * 1024 * 1024), "640 MB");
        assert_eq!(format_memory(3 * (1 << 30)), "3.0 GB");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn reads_level_and_own_footprint_without_spawning() {
        let level = pressure_level_raw().expect("macOS reports a pressure level");
        assert!(matches!(level, 1 | 2 | 4), "unexpected level {level}");
        let own = physical_footprint(std::process::id()).expect("own footprint");
        assert!(own > 1024 * 1024);
        let mut seen = HashSet::new();
        let tree = tree_footprint(std::process::id(), &mut seen).unwrap();
        assert!(tree > 1024 * 1024, "footprints move between reads, so only check it is sane");
        assert!(seen.contains(&std::process::id()));
        assert!(process_name(std::process::id()).is_some());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn lists_a_spawned_child() {
        let mut child = std::process::Command::new("/bin/sleep").arg("5").spawn().unwrap();
        let pid = child.id();
        let kids = child_pids(std::process::id());
        let _ = child.kill();
        let _ = child.wait();
        assert!(kids.contains(&pid), "{kids:?} should contain {pid}");
    }
}
