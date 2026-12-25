//! Background RAM/CPU sampling from /proc, so API calls return a cached value
//! instantly instead of blocking on a CPU-delta measurement.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};
use std::{fs, io};

use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

/// USER_HZ, the unit of utime/stime in /proc/[pid]/stat.
static CLOCK_TICKS: LazyLock<f64> = LazyLock::new(|| {
    // SAFETY: sysconf has no preconditions.
    match unsafe { nix::libc::sysconf(nix::libc::_SC_CLK_TCK) } {
        ticks if ticks > 0 => ticks as f64,
        _ => 100.0,
    }
});

#[derive(Debug, Default, Clone, Copy)]
pub struct Metrics {
    pub rss_bytes: u64,
    /// Not normalized per core (like top/ps), so it can exceed 100.
    pub cpu_percent: f64,
}

/// Samples one process group until dropped. The whole group, because the
/// process procd started is often just a shell or launcher script.
pub struct MetricsSampler {
    latest: Arc<Mutex<Metrics>>,
    task: JoinHandle<()>,
}

impl MetricsSampler {
    pub fn spawn(pgid: u32, interval: Duration) -> Self {
        let latest = Arc::new(Mutex::new(Metrics::default()));
        let shared = Arc::clone(&latest);
        let task = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
            let mut last: Option<(HashMap<u32, u64>, Instant)> = None;
            let mut warned = false;
            loop {
                // The first tick fires immediately, so RSS is available right away.
                ticker.tick().await;
                let sample = match read_group(pgid) {
                    Ok(group) => {
                        let now = Instant::now();
                        let cpu_percent = match &last {
                            Some((last_ticks, last_time)) => {
                                let elapsed = now.duration_since(*last_time).as_secs_f64();
                                let used = used_ticks(last_ticks, &group.cpu_ticks) as f64 / *CLOCK_TICKS;
                                if elapsed > 0.0 { used / elapsed * 100.0 } else { 0.0 }
                            }
                            None => 0.0,
                        };
                        last = Some((group.cpu_ticks, now));
                        Metrics { rss_bytes: group.rss_bytes, cpu_percent }
                    }
                    Err(e) => {
                        if !warned {
                            warned = true;
                            eprintln!("[metrics] /proc unavailable for process group {pgid}, reporting zero values: {e}");
                        }
                        Metrics::default()
                    }
                };
                *shared.lock().unwrap_or_else(PoisonError::into_inner) = sample;
            }
        });
        Self { latest, task }
    }

    pub fn snapshot(&self) -> Metrics {
        *self.latest.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for MetricsSampler {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Debug, Default)]
struct Group {
    rss_bytes: u64,
    /// utime+stime per pid.
    cpu_ticks: HashMap<u32, u64>,
}

/// Ticks used between two samples, per pid: a sum over the group would drop
/// whenever a member exits. A new member's ticks all fall into the interval.
fn used_ticks(before: &HashMap<u32, u64>, now: &HashMap<u32, u64>) -> u64 {
    now.iter().map(|(pid, ticks)| ticks.saturating_sub(before.get(pid).copied().unwrap_or(0))).sum()
}

/// Fails only if /proc itself can't be read. Processes that disappear while
/// scanning are skipped.
fn read_group(pgid: u32) -> io::Result<Group> {
    let mut group = Group::default();
    for entry in fs::read_dir("/proc")? {
        let Some(pid) = entry.ok().and_then(|e| e.file_name().to_str()?.parse::<u32>().ok()) else { continue };
        let Some((member_of, ticks)) = fs::read(format!("/proc/{pid}/stat")).ok().and_then(|d| parse_stat(&d)) else { continue };
        if member_of == pgid {
            group.cpu_ticks.insert(pid, ticks);
            group.rss_bytes += read_rss_bytes(pid).unwrap_or(0);
        }
    }
    Ok(group)
}

/// Process group and utime+stime (fields 5, 14 and 15 per proc(5)). The comm
/// field is parenthesized and may contain spaces, parentheses and arbitrary
/// bytes, so parsing starts after the last ')'.
fn parse_stat(data: &[u8]) -> Option<(u32, u64)> {
    let after_comm = &data[data.iter().rposition(|b| *b == b')')? + 1..];
    // after_comm starts at field 3 (state), so field N is at index N-3.
    let fields: Vec<&str> = std::str::from_utf8(after_comm).ok()?.split_whitespace().collect();
    let field = |n: usize| fields.get(n - 3)?.parse::<u64>().ok();
    Some((u32::try_from(field(5)?).ok()?, field(14)? + field(15)?))
}

/// None for a process that is gone or a zombie (no VmRSS line).
fn read_rss_bytes(pid: u32) -> Option<u64> {
    let data = fs::read(format!("/proc/{pid}/status")).ok()?;
    let kb: u64 = String::from_utf8_lossy(&data)
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    Some(kb * 1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_stat_with_odd_names() {
        let stat = b"42 (a) b \xff) S 1 40 40 0 -1 4194560 100 0 0 0 7 5 0 0 20 0 1 0 100 0 0";
        assert_eq!(parse_stat(stat), Some((40, 12)));
        assert_eq!(parse_stat(b"42 (x) S 1"), None);
    }

    #[test]
    fn cpu_is_counted_per_pid() {
        let before = HashMap::from([(1, 100), (2, 5000)]);
        // 2 exited, 3 is new.
        assert_eq!(used_ticks(&before, &HashMap::from([(1, 110), (3, 4)])), 14);
    }
}
