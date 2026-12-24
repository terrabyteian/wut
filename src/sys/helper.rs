//! Memory of processes the kernel will not let us read directly.
//!
//! Without root, libproc refuses every process owned by someone else. Their
//! CPU and disk use can be had from their coalition (see `coalition`), but
//! physical footprint cannot. `top` is setuid root and will answer for anyone,
//! so one long-lived `top` with a slow beat fills the gap. A reading costs
//! about 75 ms of CPU, more than ten of our own samples, hence the slow beat.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

use crate::fast::Map;

/// One report from `top`, by pid.
pub struct TopReading {
    /// Physical footprint in bytes.
    pub memory: Map<i32, u64>,
    /// Cores used since the previous report; empty in the first one.
    pub cpu: Map<i32, f64>,
}

static TOP: Mutex<Option<Child>> = Mutex::new(None);

/// Follows a `top` that reports every `every` seconds, until `emit` returns false.
pub fn watch_top(every: u32, emit: impl Fn(TopReading) -> bool + Send + 'static) {
    std::thread::spawn(move || loop {
        if follow_top(every, &emit) == Some(false) {
            return;
        }
        std::thread::sleep(Duration::from_secs(10)); // it died; do not spin
    });
}

/// `top` would notice our exit by itself, but only at its next report.
pub fn stop() {
    if let Some(mut child) = TOP.lock().ok().and_then(|mut t| t.take()) {
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn follow_top(every: u32, emit: &impl Fn(TopReading) -> bool) -> Option<bool> {
    let every = every.to_string();
    let mut child = Command::new("/usr/bin/top")
        .args([
            "-l",
            "0",
            "-s",
            &every,
            "-F",
            "-R",
            "-o",
            "pid",
            "-stats",
            "pid,mem,cpu",
        ])
        .env("LC_ALL", "C") // a decimal comma would not parse
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let out = child.stdout.take()?;
    *TOP.lock().ok()? = Some(child);
    let mut first = true;
    let (mut memory, mut cores) = (Map::default(), Map::default());
    for line in BufReader::new(out).lines() {
        let Some((pid, bytes, cpu)) = top_row(&line.ok()?) else {
            continue;
        };
        memory.insert(pid, bytes);
        // The first report has nothing to compare with and always says 0.
        if !first {
            cores.insert(pid, cpu / 100.0);
        }
        // Sorted by descending pid, so the kernel closes each report.
        if pid == 0 {
            first = false;
            let (memory, cpu) = (std::mem::take(&mut memory), std::mem::take(&mut cores));
            if !emit(TopReading { memory, cpu }) {
                return Some(false);
            }
        }
    }
    None
}

/// `<pid> <memory> <cpu>`, or `None` for the lines of top's header.
fn top_row(line: &str) -> Option<(i32, u64, f64)> {
    let words: Vec<&str> = line.split_whitespace().collect();
    let [pid, memory, cpu] = words[..] else {
        return None;
    };
    Some((pid.parse().ok()?, parse_size(memory)?, cpu.parse().ok()?))
}

/// `874M`, `1399M+`, `4336K-` → bytes. The sign is top's trend marker.
fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim_end_matches(['+', '-']);
    let unit = s.chars().last()?;
    let shift = match unit {
        'B' => 0,
        'K' => 10,
        'M' => 20,
        'G' => 30,
        'T' => 40,
        _ => return None,
    };
    let n: f64 = s[..s.len() - 1].parse().ok()?;
    Some((n * (1u64 << shift) as f64) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_top_rows_and_skips_its_header() {
        assert_eq!(top_row("418    874M   30.7 "), Some((418, 874 << 20, 30.7)));
        assert_eq!(top_row("0      1399M+ 9.7"), Some((0, 1399 << 20, 9.7)));
        assert_eq!(top_row("9 4336K- 0.0"), Some((9, 4336 << 10, 0.0)));
        for header in [
            "Processes: 980 total, 3 running",
            "PID    MEM    %CPU",
            "",
            "2026/12/23 22:11:13",
        ] {
            assert_eq!(top_row(header), None);
        }
    }
}
