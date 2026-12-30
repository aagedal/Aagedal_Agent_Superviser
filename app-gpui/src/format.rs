//! Shared compact formatting helpers for bytes, token counts, and durations.

/// Formats a byte count cleanly (`B`, `KB`, `MB`, `GB`, `TB`).
pub fn format_bytes_compact(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    const TB: f64 = GB * 1024.0;
    let b = bytes as f64;
    // Promote one unit early wherever the lower unit's precision would round up to 1024
    // (e.g. 1_048_575 B is "1.0 MB", not "1024.0 KB").
    if b >= TB - GB * 0.005 {
        format!("{:.2} TB", b / TB)
    } else if b >= GB - MB * 0.05 {
        format!("{:.2} GB", b / GB)
    } else if b >= MB - KB * 0.05 {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Formats a token count compactly (`950`, `12.4k`, `125k`, `2.50M`).
pub fn format_tokens_compact(n: u64) -> String {
    // Thresholds sit where the lower branch would round up into the next unit
    // (`999_500` → "1000k", `99_950` → "100.0k"), so promote those values instead.
    if n >= 999_500 {
        format!("{:.2}M", n as f64 / 1_000_000.0)
    } else if n >= 99_950 {
        format!("{}k", (n + 500) / 1_000)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// Formats milliseconds compactly (`420ms`, `1.6s`, `1m 5s`).
pub fn format_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 59_950 {
        format!("{:.1}s", ms as f64 / 1_000.0)
    } else {
        // Round to the nearest second so `59_950..60_000` reads "1m 0s", not "60.0s".
        let secs = (ms + 500) / 1_000;
        format!("{}m {}s", secs / 60, secs % 60)
    }
}

/// Formats milliseconds with a space before `ms` (`42 ms`, `1.6s`, `1m 5s`).
pub fn format_duration_ms_spaced(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms} ms")
    } else {
        format_duration_ms(ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_bytes_tokens_and_durations() {
        assert_eq!(format_bytes_compact(512), "512 B");
        assert_eq!(format_bytes_compact(2048), "2.0 KB");
        assert_eq!(format_bytes_compact(5 * 1024 * 1024), "5.0 MB");
        assert_eq!(format_tokens_compact(950), "950");
        assert_eq!(format_tokens_compact(12_400), "12.4k");
        assert_eq!(format_tokens_compact(125_400), "125k");
        assert_eq!(format_tokens_compact(2_500_000), "2.50M");
        assert_eq!(format_duration_ms(250), "250ms");
        assert_eq!(format_duration_ms_spaced(42), "42 ms");
        assert_eq!(format_duration_ms(2_500), "2.5s");
        assert_eq!(format_duration_ms(65_000), "1m 5s");
    }

    #[test]
    fn rounding_never_overflows_into_the_next_unit() {
        assert_eq!(format_bytes_compact(1_048_524), "1023.9 KB");
        assert_eq!(format_bytes_compact(1_048_575), "1.0 MB");
        assert_eq!(format_bytes_compact(1024 * 1024 * 1024 - 1), "1.00 GB");
        assert_eq!(format_bytes_compact(1024u64.pow(4) - 1), "1.00 TB");
        assert_eq!(format_tokens_compact(99_949), "99.9k");
        assert_eq!(format_tokens_compact(99_950), "100k");
        assert_eq!(format_tokens_compact(999_499), "999k");
        assert_eq!(format_tokens_compact(999_500), "1.00M");
        assert_eq!(format_tokens_compact(999_999), "1.00M");
        assert_eq!(format_tokens_compact(1_000_000), "1.00M");
        assert_eq!(format_duration_ms(59_949), "59.9s");
        assert_eq!(format_duration_ms(59_950), "1m 0s");
        assert_eq!(format_duration_ms(59_999), "1m 0s");
        assert_eq!(format_duration_ms(60_000), "1m 0s");
    }
}
