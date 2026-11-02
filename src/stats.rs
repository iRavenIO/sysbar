//! Reads system state from /proc, statvfs and /dev/kmsg. No subprocesses.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::time::{Duration, Instant};

/// Once a metric goes into alert, keep showing it as alert until it has been
/// back to normal for this long. Stops the flashing from flapping and lets a
/// slow-decaying number (the load average) settle before the tile calms down.
const ALERT_HOLD: Duration = Duration::from_secs(300);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Level {
    Ok,
    Warn,
    Alert,
}

/// Top of a chart.
#[derive(Clone, Copy, Debug)]
pub enum Scale {
    Fixed(f32),
    /// The largest value in view, but never below the floor.
    Auto { floor: f32 },
}

#[derive(Debug)]
pub struct Metric {
    pub label: &'static str,
    pub value: String,
    /// One value per chart line (NET has two: down and up).
    pub series: Vec<f32>,
    pub scale: Scale,
    /// Line colour per series, 0xAARRGGBB.
    pub colors: &'static [u32],
    pub level: Level,
}

// One colour per chart, distinct on a dark background (Catppuccin Mocha hues).
const BLUE: &[u32] = &[0xff89_b4fa];
const GREEN: &[u32] = &[0xffa6_e3a1];
const PINK: &[u32] = &[0xfff5_c2e7];
const PEACH: &[u32] = &[0xfffa_b387];
const YELLOW: &[u32] = &[0xfff9_e2af];
const TEAL: &[u32] = &[0xff94_e2d5];
const NET: &[u32] = &[0xff74_c7ec, 0xffcb_a6f7]; // sapphire down, mauve up
const LAVENDER: &[u32] = &[0xffb4_befe];
const RED: &[u32] = &[0xfff3_8ba8];

/// Smallest NET chart scale (bytes/s), so idle chatter stays a flat line.
const NET_FLOOR: f32 = 64.0 * 1024.0;

pub struct Collector {
    prev_cpu: Option<(u64, u64)>,
    prev_net: Option<(u64, u64, Instant)>,
    cpu_hot: u32,
    ncpu: f32,
    kmsg: Option<File>,
    pattern: String,
    /// Kernel log records read so far (a sign that /dev/kmsg works).
    pub kmsg_records: u64,
    pub gpu_errors: u32,
    /// GPU errors that arrived since the previous sample.
    pub gpu_new: u32,
    /// When each metric was last genuinely in alert, so a display alert can be
    /// held for ALERT_HOLD after it recovers.
    alert_hold: HashMap<&'static str, Instant>,
    /// The raw memory-critical reason at the last sample, before the hold is
    /// applied — the incident popup follows real memory state, not the hold.
    pub mem_incident: Option<String>,
}

fn level(v: f32, warn: f32, alert: f32) -> Level {
    if v >= alert {
        Level::Alert
    } else if v >= warn {
        Level::Warn
    } else {
        Level::Ok
    }
}

/// RAM and swap in GiB: total, available, swap total, swap used.
pub fn meminfo() -> Option<(f64, f64, f64, f64)> {
    let text = fs::read_to_string("/proc/meminfo").ok()?;
    let (mut total, mut avail, mut stotal, mut sfree) = (0.0, 0.0, 0.0, 0.0);
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let key = it.next()?;
        let kb: f64 = it.next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
        match key {
            "MemTotal:" => total = kb,
            "MemAvailable:" => avail = kb,
            "SwapTotal:" => stotal = kb,
            "SwapFree:" => sfree = kb,
            _ => {}
        }
    }
    let gib = 1024.0 * 1024.0;
    Some((total / gib, avail / gib, stotal / gib, (stotal - sfree) / gib))
}

/// `avg10` of the "some" or "full" line of a /proc/pressure file.
fn pressure(path: &str, kind: &str) -> f32 {
    let text = fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .find(|l| l.starts_with(kind))
        .and_then(|l| l.split_whitespace().find_map(|f| f.strip_prefix("avg10=")))
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.0)
}

pub fn disk(path: &str) -> Option<(f64, f64)> {
    let cpath = std::ffi::CString::new(path).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(cpath.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let total = st.f_blocks as f64 * st.f_frsize as f64;
    let free = st.f_bavail as f64 * st.f_frsize as f64;
    Some((total, free))
}

/// Total received and sent bytes over the real interfaces. Tunnels, bridges and
/// container links are skipped: their traffic also crosses the real link.
fn net_bytes() -> (u64, u64) {
    let text = fs::read_to_string("/proc/net/dev").unwrap_or_default();
    let (mut rx, mut tx) = (0, 0);
    for line in text.lines().skip(2) {
        let Some((name, rest)) = line.split_once(':') else { continue };
        let name = name.trim();
        if ["lo", "tailscale", "docker", "br-", "veth", "virbr", "wg"].iter().any(|p| name.starts_with(p)) {
            continue;
        }
        let f: Vec<u64> = rest.split_whitespace().filter_map(|v| v.parse().ok()).collect();
        if f.len() >= 9 {
            rx += f[0];
            tx += f[8];
        }
    }
    (rx, tx)
}

/// Idle and total jiffies of all CPUs from /proc/stat (iowait counts as idle).
pub fn cpu_times() -> Option<(u64, u64)> {
    let text = fs::read_to_string("/proc/stat").ok()?;
    let nums: Vec<u64> = text.lines().next()?.split_whitespace().skip(1).take(8).filter_map(|v| v.parse().ok()).collect();
    if nums.len() < 5 {
        return None;
    }
    Some((nums[3] + nums[4], nums.iter().sum()))
}

/// Busy share of all CPUs between two `cpu_times` readings, as the CPU tile shows it.
pub fn busy_pct(prev: (u64, u64), now: (u64, u64)) -> f32 {
    let (pi, pt) = prev;
    let (i, t) = now;
    if t <= pt {
        return 0.0;
    }
    (100.0 * (1.0 - i.saturating_sub(pi) as f32 / (t - pt) as f32)).clamp(0.0, 100.0)
}

/// Bytes per second as a short label: 850, 12K, 1.2M.
fn rate(b: f32) -> String {
    match b {
        b if b >= 10.0 * 1024.0 * 1024.0 => format!("{:.0}M", b / 1048576.0),
        b if b >= 1024.0 * 1024.0 => format!("{:.1}M", b / 1048576.0),
        b if b >= 1024.0 => format!("{:.0}K", b / 1024.0),
        b => format!("{b:.0}"),
    }
}

/// A kmsg record ("prio,seq,usec,flags;message") reporting a GPU error.
fn is_gpu_error(record: &str, pattern: &str) -> bool {
    let msg = record.split_once(';').map(|(_, m)| m).unwrap_or(record);
    msg.contains(pattern) && msg.contains("ERROR")
}

impl Collector {
    pub fn new() -> Self {
        let ncpu = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) as f32;
        let kmsg = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open("/dev/kmsg")
            .ok();
        let pattern = std::env::var("SYSBAR_GPU_PATTERN").unwrap_or_else(|_| "virtio_gpu".into());
        let mut c = Collector { prev_cpu: None, prev_net: None, cpu_hot: 0, ncpu, kmsg, pattern, kmsg_records: 0, gpu_errors: 0, gpu_new: 0, alert_hold: HashMap::new(), mem_incident: None };
        // Count what this boot already logged, without calling it new.
        c.read_kmsg();
        c.gpu_new = 0;
        c
    }

    fn read_kmsg(&mut self) {
        let Some(f) = self.kmsg.as_mut() else { return };
        let mut buf = [0u8; 8192];
        loop {
            match f.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    // One record per read: "prio,seq,usec,flags;message".
                    self.kmsg_records += 1;
                    if is_gpu_error(&String::from_utf8_lossy(&buf[..n]), &self.pattern) {
                        self.gpu_errors += 1;
                        self.gpu_new += 1;
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                // Records were overwritten before we read them; carry on.
                Err(e) if e.raw_os_error() == Some(libc::EPIPE) => continue,
                Err(_) => {
                    self.kmsg = None;
                    break;
                }
            }
        }
    }

    fn cpu(&mut self) -> f32 {
        let Some((idle, total)) = cpu_times() else { return 0.0 };
        let pct = match self.prev_cpu {
            Some(prev) => busy_pct(prev, (idle, total)),
            None => 0.0,
        };
        self.prev_cpu = Some((idle, total));
        pct
    }

    fn net(&mut self) -> (f32, f32) {
        let (rx, tx) = net_bytes();
        let now = Instant::now();
        let r = match self.prev_net {
            Some((prx, ptx, t)) => {
                let dt = now.duration_since(t).as_secs_f32().max(0.001);
                (rx.saturating_sub(prx) as f32 / dt, tx.saturating_sub(ptx) as f32 / dt)
            }
            None => (0.0, 0.0),
        };
        self.prev_net = Some((rx, tx, now));
        r
    }

    pub fn sample(&mut self) -> Vec<Metric> {
        let mut out = Vec::with_capacity(9);

        let cpu = self.cpu();
        self.cpu_hot = if cpu >= 80.0 { self.cpu_hot + 1 } else { 0 };
        out.push(Metric {
            label: "CPU",
            value: format!("{cpu:.0}%"),
            series: vec![cpu],
            scale: Scale::Fixed(100.0),
            colors: BLUE,
            // A short spike is normal; five samples (10 s) in a row is not.
            level: if self.cpu_hot >= 5 { Level::Alert } else if cpu >= 80.0 { Level::Warn } else { Level::Ok },
        });

        let (total, avail, stotal, sused) = meminfo().unwrap_or((0.0, 0.0, 0.0, 0.0));
        let used = total - avail;
        out.push(Metric {
            label: "RAM",
            value: format!("{used:.1}/{total:.0}G"),
            series: vec![used as f32],
            scale: Scale::Fixed(total as f32),
            colors: GREEN,
            level: if avail < 1.5 { Level::Alert } else if avail < 3.0 { Level::Warn } else { Level::Ok },
        });
        out.push(Metric {
            label: "SWAP",
            value: format!("{sused:.1}G"),
            series: vec![sused as f32],
            scale: Scale::Fixed(stotal.max(1.0) as f32),
            colors: PINK,
            level: if stotal > 0.0 && sused / stotal > 0.5 {
                Level::Alert
            } else if sused > 0.0625 {
                Level::Warn
            } else {
                Level::Ok
            },
        });

        // Pressure stall: share of time tasks waited for memory / for disk and file IO.
        let pmem = pressure("/proc/pressure/memory", "some");
        out.push(Metric {
            label: "MEM PSI",
            value: format!("{pmem:.0}%"),
            series: vec![pmem],
            scale: Scale::Fixed(100.0),
            colors: PEACH,
            level: level(pmem, 5.0, 10.0),
        });
        let pio = pressure("/proc/pressure/io", "full");
        out.push(Metric {
            label: "IO",
            value: format!("{pio:.0}%"),
            series: vec![pio],
            scale: Scale::Fixed(100.0),
            colors: YELLOW,
            level: level(pio, 10.0, 20.0),
        });

        let load: f32 = fs::read_to_string("/proc/loadavg")
            .ok()
            .and_then(|t| t.split_whitespace().next().and_then(|v| v.parse().ok()))
            .unwrap_or(0.0);
        out.push(Metric {
            label: "LOAD",
            value: format!("{load:.1}"),
            series: vec![load],
            scale: Scale::Fixed(self.ncpu),
            colors: TEAL,
            level: level(load, self.ncpu * 0.75, self.ncpu),
        });

        let (down, up) = self.net();
        out.push(Metric {
            label: "NET",
            value: format!("\u{2193}{} \u{2191}{}", rate(down), rate(up)),
            series: vec![down.max(0.0), up.max(0.0)],
            scale: Scale::Auto { floor: NET_FLOOR },
            colors: NET,
            level: Level::Ok,
        });

        let (dtotal, dfree) = disk("/").unwrap_or((1.0, 1.0));
        let free_pct = (100.0 * dfree / dtotal) as f32;
        out.push(Metric {
            label: "DISK",
            value: format!("{:.0}G free", dfree / 1e9),
            series: vec![100.0 - free_pct],
            scale: Scale::Fixed(100.0),
            colors: LAVENDER,
            level: if free_pct < 10.0 { Level::Alert } else if free_pct < 20.0 { Level::Warn } else { Level::Ok },
        });

        self.gpu_new = 0;
        self.read_kmsg();
        out.push(Metric {
            label: "GPU",
            value: match (self.kmsg.is_some(), self.gpu_errors) {
                (false, _) => "no log".into(),
                (true, 0) => "ok".into(),
                (true, n) => format!("{n} ERR"),
            },
            series: vec![self.gpu_new as f32],
            scale: Scale::Fixed(1.0),
            colors: RED,
            level: if self.gpu_errors > 0 { Level::Alert } else { Level::Ok },
        });

        // The incident popup tracks real memory state, so read it before the hold.
        self.mem_incident = out
            .iter()
            .find(|m| m.level == Level::Alert && matches!(m.label, "RAM" | "SWAP" | "MEM PSI"))
            .map(|m| format!("Memory critical: {} {}", m.label, m.value));

        // Hold the display alert for ALERT_HOLD after a metric recovers, so the
        // tile keeps flashing until it has been normal for five minutes.
        let now = Instant::now();
        for m in &mut out {
            m.level = self.hold(m.label, m.level, now);
        }

        out
    }

    /// The level to display for one metric: a genuine alert passes through and
    /// is remembered; once it recovers it still reads as alert until ALERT_HOLD
    /// has elapsed, then it is released to its real level.
    fn hold(&mut self, label: &'static str, level: Level, now: Instant) -> Level {
        if level == Level::Alert {
            self.alert_hold.insert(label, now);
            Level::Alert
        } else if self.alert_hold.get(label).is_some_and(|t| now.duration_since(*t) < ALERT_HOLD) {
            Level::Alert
        } else {
            self.alert_hold.remove(label);
            level
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_error_records() {
        let real = "3,1234,5678901,-;[drm:virtio_gpu_dequeue_ctrl_func [virtio_gpu]] *ERROR* response 0x1200 (command 0x106)\n";
        assert!(is_gpu_error(real, "virtio_gpu"));
        assert!(!is_gpu_error("6,1,2,-;virtio_gpu virtio1: features: +virgl +edid\n", "virtio_gpu"));
        assert!(!is_gpu_error("3,5,6,-;usb 1-1: ERROR -32\n", "virtio_gpu"));
        // The prefix must not count: only the message part is matched.
        assert!(!is_gpu_error("3,5,6,ERROR=virtio_gpu;all fine\n", "virtio_gpu"));
    }

    #[test]
    fn alert_is_held_then_released() {
        let mut c = Collector::new();
        let t0 = Instant::now();
        // A genuine alert shows as alert and is remembered.
        assert_eq!(c.hold("LOAD", Level::Alert, t0), Level::Alert);
        // Recovered, but inside the hold window: still shown as alert (keeps flashing).
        assert_eq!(c.hold("LOAD", Level::Ok, t0 + Duration::from_secs(240)), Level::Alert);
        // A brief dip does not reset the clock; still held just before the window ends.
        assert_eq!(c.hold("LOAD", Level::Warn, t0 + Duration::from_secs(299)), Level::Alert);
        // Past the window: released to the real level.
        assert_eq!(c.hold("LOAD", Level::Ok, t0 + Duration::from_secs(301)), Level::Ok);
        // Stays released once clear.
        assert_eq!(c.hold("LOAD", Level::Warn, t0 + Duration::from_secs(400)), Level::Warn);
        // A fresh alert re-arms the hold from its own moment.
        assert_eq!(c.hold("LOAD", Level::Alert, t0 + Duration::from_secs(500)), Level::Alert);
        assert_eq!(c.hold("LOAD", Level::Ok, t0 + Duration::from_secs(799)), Level::Alert);
        assert_eq!(c.hold("LOAD", Level::Ok, t0 + Duration::from_secs(801)), Level::Ok);
    }
}
