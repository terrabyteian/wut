//! Numbers as short, fixed-shape text, so columns do not jitter.

use std::time::Duration;

fn scaled(n: f64, step: f64, units: &[&str]) -> String {
    let mut n = n.max(0.0);
    let mut i = 0;
    // 999.5 would print as "1000", so it already belongs to the next unit.
    while n >= 999.5 && i + 1 < units.len() {
        n /= step;
        i += 1;
    }
    // Decimals only where they carry information.
    if i > 0 && (n < 9.95 || (i >= 3 && n < 99.95)) {
        format!("{n:.1} {}", units[i])
    } else {
        format!("{n:.0} {}", units[i])
    }
}

/// Memory, in powers of 1024 like Activity Monitor and htop.
pub fn bytes(n: u64) -> String {
    scaled(n as f64, 1024.0, &["B", "KB", "MB", "GB", "TB"])
}

/// Disk and network, in powers of 1000 like Finder and link speeds.
pub fn decimal(n: f64) -> String {
    scaled(n, 1000.0, &["B", "KB", "MB", "GB", "TB"])
}

/// Percent of one core.
pub fn percent(cores: f64) -> String {
    format!("{:.1}%", cores * 100.0)
}

/// The two largest units.
pub fn duration(d: Duration) -> String {
    let s = d.as_secs();
    let (days, h, m) = (s / 86400, s / 3600 % 24, s / 60 % 60);
    match () {
        _ if days > 0 => format!("{days}d {h}h"),
        _ if h > 0 => format!("{h}h {m}m"),
        _ if m > 0 => format!("{m}m {}s", s % 60),
        _ => format!("{s}s"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_never_need_more_than_four_digits() {
        assert_eq!(bytes(0), "0 B");
        assert_eq!(bytes(1023), "1.0 KB");
        assert_eq!(bytes(874 << 20), "874 MB");
        assert_eq!(bytes(1023 << 20), "1.0 GB");
        assert_eq!(bytes(43_500_000_000), "40.5 GB");
        assert_eq!(decimal(1_250_000.0), "1.2 MB");
        assert_eq!(decimal(12_300_000.0), "12 MB");
        assert_eq!(decimal(999_600.0), "1.0 MB");
    }

    #[test]
    fn durations_show_two_units() {
        assert_eq!(duration(Duration::from_secs(59)), "59s");
        assert_eq!(duration(Duration::from_secs(3 * 3600 + 120)), "3h 2m");
        assert_eq!(duration(Duration::from_secs(22 * 86400 + 5)), "22d 0h");
    }
}
