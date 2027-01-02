//! Live download speed and time-left estimates from progress events.
//!
//! The rate is measured over the last few seconds rather than since the download started, so the
//! speed and estimate follow slowdowns, stalls and resumed downloads.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// How far back the rate looks.
const WINDOW: Duration = Duration::from_secs(8);
/// Shortest span that gives a rate worth showing.
const MIN_SPAN: Duration = Duration::from_millis(1500);

/// Byte counts seen recently for one download.
#[derive(Clone, Debug)]
pub struct DownloadMeter {
    samples: VecDeque<(Instant, u64)>,
    /// The last sample restarted the count; the next one replaces it as the baseline.
    rebase_next: bool,
}

impl DownloadMeter {
    pub fn new(done: u64) -> Self {
        Self::starting_at(done, Instant::now())
    }

    fn starting_at(done: u64, at: Instant) -> Self {
        let mut samples = VecDeque::new();
        samples.push_back((at, done));
        Self { samples, rebase_next: false }
    }

    /// Records the download's byte count now.
    pub fn record(&mut self, done: u64) {
        self.record_at(done, Instant::now());
    }

    fn record_at(&mut self, done: u64, at: Instant) {
        // The count went backwards (a restarted file or a resumed download): measure afresh.
        if self.samples.back().is_some_and(|&(_, last)| done < last) {
            self.samples.clear();
            self.rebase_next = true;
        } else if std::mem::take(&mut self.rebase_next) {
            // A resumed download first reports 0 bytes, then the bytes already on disk; using
            // the 0 as the baseline would show those as a huge burst of speed.
            self.samples.clear();
        }
        self.samples.push_back((at, done));
        while self.samples.len() > 2
            && self
                .samples
                .get(1)
                .is_some_and(|&(t, _)| at.duration_since(t) >= WINDOW)
        {
            self.samples.pop_front();
        }
    }

    /// Bytes per second over the recent window, measured up to now so a stall shows as slowing.
    pub fn rate(&self) -> Option<f64> {
        self.rate_at(Instant::now())
    }

    fn rate_at(&self, now: Instant) -> Option<f64> {
        let &(t0, d0) = self.samples.front()?;
        let &(_, d1) = self.samples.back()?;
        let span = now.saturating_duration_since(t0);
        if span < MIN_SPAN || d1 <= d0 {
            return None;
        }
        let rate = (d1 - d0) as f64 / span.as_secs_f64();
        (rate.is_finite() && rate > 0.0).then_some(rate)
    }

    /// `" · 42.3 MB/s · ~6m 05s left"`, or as much of it as is known.
    pub fn summary(&self, done: u64, total: u64) -> String {
        self.summary_at(done, total, Instant::now())
    }

    fn summary_at(&self, done: u64, total: u64, now: Instant) -> String {
        let Some(rate) = self.rate_at(now) else {
            return String::new();
        };
        let mut out = format!(" · {}", format_rate(rate));
        if total > done {
            let secs = ((total - done) as f64 / rate).round() as u64;
            out.push_str(&format!(" · ~{} left", format_eta_secs(secs)));
        }
        out
    }

    /// Hover text with the rate in megabits per second, as internet plans are sold.
    pub fn rate_tooltip(&self) -> Option<String> {
        let rate = self.rate()?;
        Some(format!(
            "{} ({:.0} Mbit/s), averaged over the last few seconds",
            format_rate(rate),
            rate * 8.0 / 1_000_000.0
        ))
    }
}

/// `Paused — Qwen 7B — 3.2 GB / 18.5 GB (17%)`.
pub fn paused_status(name: &str, done: u64, total: u64) -> String {
    if total > 0 {
        let pct = (done as f64 / total as f64 * 100.0).clamp(0.0, 100.0);
        format!(
            "Paused — {name} — {} / {} ({pct:.0}%)",
            crate::format::format_bytes_compact(done),
            crate::format::format_bytes_compact(total)
        )
    } else {
        format!("Paused — {name}")
    }
}

/// `850 kB/s`, `42.3 MB/s`, `1.2 GB/s` (decimal units, like the sizes shown beside them).
pub fn format_rate(bytes_per_sec: f64) -> String {
    let b = bytes_per_sec.max(0.0);
    if b >= 1e9 {
        format!("{:.1} GB/s", b / 1e9)
    } else if b >= 1e6 {
        format!("{:.1} MB/s", b / 1e6)
    } else if b >= 1e3 {
        format!("{:.0} kB/s", b / 1e3)
    } else {
        format!("{b:.0} B/s")
    }
}

/// `45s`, `12m 05s`, `1h 12m`, `2d 3h`.
pub fn format_eta_secs(secs: u64) -> String {
    const MIN: u64 = 60;
    const HOUR: u64 = 60 * MIN;
    const DAY: u64 = 24 * HOUR;
    if secs < MIN {
        format!("{secs}s")
    } else if secs < HOUR {
        format!("{}m {:02}s", secs / MIN, secs % MIN)
    } else if secs < DAY {
        format!("{}h {}m", secs / HOUR, (secs % HOUR) / MIN)
    } else {
        format!("{}d {}h", secs / DAY, (secs % DAY) / HOUR)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eta_shows_hours_and_days() {
        assert_eq!(format_eta_secs(45), "45s");
        assert_eq!(format_eta_secs(60), "1m 00s");
        assert_eq!(format_eta_secs(725), "12m 05s");
        assert_eq!(format_eta_secs(3599), "59m 59s");
        assert_eq!(format_eta_secs(3600), "1h 0m");
        assert_eq!(format_eta_secs(4320), "1h 12m");
        assert_eq!(format_eta_secs(2 * 86_400 + 3 * 3600 + 59), "2d 3h");
    }

    #[test]
    fn rates_use_decimal_units() {
        assert_eq!(format_rate(512.0), "512 B/s");
        assert_eq!(format_rate(850_000.0), "850 kB/s");
        assert_eq!(format_rate(42_300_000.0), "42.3 MB/s");
        assert_eq!(format_rate(1_200_000_000.0), "1.2 GB/s");
    }

    #[test]
    fn rate_follows_the_recent_window() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut m = DownloadMeter::starting_at(0, t0);
        assert_eq!(m.rate_at(at(1)), None, "too early to tell");
        // 10 MB/s for 20 s, then 1 MB/s.
        for s in 1..=20 {
            m.record_at(s * 10_000_000, at(s));
        }
        let fast = m.rate_at(at(20)).unwrap();
        assert!((fast - 10e6).abs() < 0.5e6, "{fast}");
        for s in 21..=40 {
            m.record_at(200_000_000 + (s - 20) * 1_000_000, at(s));
        }
        let slow = m.rate_at(at(40)).unwrap();
        assert!((slow - 1e6).abs() < 0.3e6, "old samples drop out: {slow}");
        // A stall shows as slowing down even without new events.
        assert!(m.rate_at(at(80)).unwrap() < slow / 4.0);
    }

    #[test]
    fn summary_includes_hours_left_and_resets_on_restart() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut m = DownloadMeter::starting_at(0, t0);
        m.record_at(2_000_000, at(2));
        // 1 MB/s with ~7.2 GB left.
        assert_eq!(
            m.summary_at(2_000_000, 7_202_000_000, at(2)),
            " · 1.0 MB/s · ~2h 0m left"
        );
        m.record_at(1_000, at(3));
        assert_eq!(m.summary_at(1_000, 10_000, at(3)), "", "restarted file measures afresh");
    }

    #[test]
    fn resumed_bytes_on_disk_are_not_counted_as_speed() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut m = DownloadMeter::starting_at(5_000_000_000, t0);
        // Resume: a 0-byte start event, then the 5 GB already on disk, then 1 MB/s.
        m.record_at(0, at(1));
        m.record_at(5_000_000_000, at(2));
        m.record_at(5_002_000_000, at(4));
        let rate = m.rate_at(at(4)).unwrap();
        assert!((rate - 1e6).abs() < 0.1e6, "{rate}");
    }
}
