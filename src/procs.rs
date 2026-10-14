//! Where the RAM and CPU the bar shows go, read straight from /proc, and which
//! of it may be closed to relieve the system.
//!
//! A closable app is one systemd scope under app.slice: what the desktop
//! launched (a browser, a terminal window). A scope holding a protected process
//! (the desktop itself, or a Claude session) is split by session id, and only
//! the parts without one are offered as apps: closing a tmux pane must never
//! take Claude with it by accident.
//!
//! Each Claude session, with everything it started, is its own row. It may be
//! closed too, but the popup warns first that the agent's work stops.
//!
//! Everything else is shown locked, so the rows add up to the bar: each
//! service, the desktop, and what no process owns (kernel, page tables, zram,
//! shared memory). Memory is counted the way the RAM tile counts "used":
//! private RAM (RssAnon), not RSS, which counts shared libraries and cached
//! files again in every process.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::time::Instant;

use crate::stats;

/// Process names never offered for closing (as in /proc/PID/comm, 15 chars max).
const PROTECTED: &[&str] = &[
    "Hyprland", "Xwayland", "quickshell", "sysbar", "systemd", "pipewire", "pipewire-pulse", "wireplumber",
    "xdg-desktop-por", "uwsm", "dbus-broker", "dbus-daemon", "claude",
];

/// Shells, terminals and launchers: an app is named after what runs inside them.
const WRAPPERS: &[&str] = &["foot", "alacritty", "kitty", "ghostty", "bash", "zsh", "fish", "sh", "tmux", "tmux: server", "tmux: client", "xdg-terminal-ex", "uwsm-app", "systemd"];

/// Closable apps always shown, however heavy the locked groups are.
const MIN_CLOSABLE: usize = 3;

/// RAM that zram's compressed swap takes (mem_used_total of every zram device).
fn zram_ram() -> u64 {
    let Ok(dir) = fs::read_dir("/sys/block") else { return 0 };
    dir.flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("zram"))
        .filter_map(|e| fs::read_to_string(e.path().join("mm_stat")).ok())
        .filter_map(|t| t.split_whitespace().nth(2)?.parse::<u64>().ok())
        .sum()
}

/// A process, identified by pid and start time so a reused pid is never hit.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Pid {
    pub pid: i32,
    start: u64,
}

pub struct App {
    pub key: String,
    pub name: String,
    pub count: usize,
    /// Private RAM in bytes, counted like the RAM tile's "used".
    pub ram: u64,
    /// Share of the whole machine, like the CPU tile; None until a second scan.
    pub cpu: Option<f32>,
    pub gpu: bool,
    /// Offered for closing. Locked rows are shown only so the numbers add up.
    pub closable: bool,
    /// A Claude session: closing it stops that agent, so the popup warns first.
    pub agent: bool,
    /// Empty for locked rows, so they can never be signalled.
    pub pids: Vec<Pid>,
}

/// One scan: the rows, heaviest first, and the totals as the bar reads them.
/// The rows add up to the totals.
pub struct Snapshot {
    pub rows: Vec<App>,
    pub ram: u64,
    pub cpu: Option<f32>,
}

struct Proc {
    id: Pid,
    comm: String,
    ppid: i32,
    sid: i32,
    uid: u32,
    ticks: u64,
    ram: u64,
    cgroup: String,
}

fn read_proc(pid: i32) -> Option<Proc> {
    let dir = format!("/proc/{pid}");
    let stat = fs::read_to_string(format!("{dir}/stat")).ok()?;
    let (head, rest) = stat.rsplit_once(')')?;
    let comm = head.split_once('(')?.1.to_string();
    // Fields after "comm)": state ppid pgrp session tty tpgid flags minflt cminflt majflt cmajflt utime stime ...
    let f: Vec<&str> = rest.split_whitespace().collect();
    let num = |i: usize| f.get(i).and_then(|v| v.parse::<u64>().ok());
    let ppid = num(1)? as i32;
    let sid = num(3)? as i32;
    let ticks = num(11)? + num(12)?;
    let start = num(19)?;
    // status, unlike smaps, never waits on the process's memory map lock.
    let status = fs::read_to_string(format!("{dir}/status")).ok()?;
    let field = |key: &str| status.lines().find_map(|l| l.strip_prefix(key)).and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok());
    let uid = field("Uid:")? as u32;
    // Kernel threads have no memory of their own and no RssAnon line.
    let ram = field("RssAnon:").unwrap_or(0) * 1024;
    let cgroup = fs::read_to_string(format!("{dir}/cgroup")).ok()?.lines().find_map(|l| l.strip_prefix("0::"))?.to_string();
    Some(Proc { id: Pid { pid, start }, comm, ppid, sid, uid, ticks, ram, cgroup })
}

fn uses_gpu(pid: i32) -> bool {
    let Ok(fds) = fs::read_dir(format!("/proc/{pid}/fd")) else { return false };
    fds.flatten().any(|fd| fs::read_link(fd.path()).is_ok_and(|t| t.starts_with("/dev/dri/")))
}

fn alive(p: Pid) -> bool {
    fs::read_to_string(format!("/proc/{}/stat", p.pid))
        .ok()
        .and_then(|s| s.rsplit_once(')').and_then(|(_, r)| r.split_whitespace().nth(19).map(str::to_string)))
        .is_some_and(|st| st == p.start.to_string())
}

fn is_kernel_thread(p: &Proc) -> bool {
    p.id.pid == 2 || p.ppid == 2
}

/// The unit a service process belongs to, e.g. "msgtui-serve" for
/// ".../app.slice/msgtui-serve.service".
fn service_of(cgroup: &str) -> Option<&str> {
    cgroup.rsplit('/').next()?.strip_suffix(".service")
}

/// What a Claude session is working in: the last part of its directory.
fn claude_name(pid: i32) -> String {
    let dir = fs::read_link(format!("/proc/{pid}/cwd")).ok();
    match dir.as_ref().and_then(|d| d.file_name()).and_then(|n| n.to_str()) {
        Some(d) => format!("claude: {d}"),
        None => "claude".into(),
    }
}

pub struct Scanner {
    prev: HashMap<Pid, u64>,
    prev_cpu: Option<(u64, u64)>,
    last: Option<Instant>,
    hz: f32,
    ncpu: f32,
    uid: u32,
    /// Test mode: offer only scopes whose name contains this.
    only: Option<String>,
}

impl Scanner {
    pub fn new() -> Self {
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f32;
        let ncpu = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) as f32;
        let uid = unsafe { libc::getuid() };
        let only = std::env::var("SYSBAR_TEST_ONLY").ok().filter(|v| !v.is_empty());
        Scanner { prev: HashMap::new(), prev_cpu: None, last: None, hz, ncpu, uid, only }
    }

    /// Forget CPU history, so a scan after a long pause does not average over it.
    pub fn reset(&mut self) {
        self.prev.clear();
        self.prev_cpu = None;
        self.last = None;
    }

    /// At most `limit` rows, heaviest first: the heaviest closable apps (never
    /// fewer than MIN_CLOSABLE when there are that many), the heaviest locked
    /// groups, then "everything else" and what no process owns. Apps whose key
    /// is in `skip` (being closed) are not offered again.
    pub fn scan(&mut self, limit: usize, skip: &[String]) -> Snapshot {
        let procs: Vec<Proc> = fs::read_dir("/proc")
            .map(|d| d.flatten().filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok()).collect::<Vec<_>>())
            .unwrap_or_default()
            .into_iter()
            .filter_map(read_proc)
            .collect();

        let now = Instant::now();
        let dt = self.last.map(|t| now.duration_since(t).as_secs_f32()).filter(|d| *d > 0.2);
        let cpu_now = stats::cpu_times();
        let total_cpu = match (self.prev_cpu, cpu_now, dt) {
            (Some(prev), Some(cur), Some(_)) => Some(stats::busy_pct(prev, cur)),
            _ => None,
        };
        let total_ram = stats::meminfo().map_or(0, |(total, avail, _, _)| ((total - avail).max(0.0) * (1u64 << 30) as f64) as u64);

        let by_pid: HashMap<i32, &Proc> = procs.iter().map(|p| (p.id.pid, p)).collect();
        let ancestors = |p: &Proc| {
            let mut chain = vec![p.id.pid];
            let mut cur = p.ppid;
            while let Some(q) = by_pid.get(&cur).filter(|_| chain.len() < 64) {
                chain.push(q.id.pid);
                cur = q.ppid;
            }
            chain
        };
        // The outermost Claude this process runs under (itself included), if any.
        let claude_root = |p: &Proc| ancestors(p).into_iter().filter(|a| by_pid.get(a).is_some_and(|q| q.comm == "claude")).last();
        // A Claude session and everything it started (language servers, tools).
        let protected = |p: &Proc| PROTECTED.contains(&p.comm.as_str()) || claude_root(p).is_some();
        // The outermost process in the group that is not a shell or terminal.
        let name_of = |members: &[&Proc]| {
            let biggest = members.iter().max_by_key(|p| p.ram).unwrap();
            let inside: Vec<i32> = members.iter().map(|p| p.id.pid).collect();
            ancestors(biggest)
                .iter()
                .filter(|a| inside.contains(a))
                .filter_map(|a| by_pid.get(a))
                .filter(|q| !WRAPPERS.contains(&q.comm.as_str()))
                .last()
                .map_or(biggest.comm.clone(), |q| q.comm.clone())
        };

        // Closable candidates: this user's app scopes.
        let mut scopes: HashMap<&str, Vec<&Proc>> = HashMap::new();
        for p in &procs {
            if p.uid == self.uid && p.cgroup.contains("/app.slice/") && p.cgroup.ends_with(".scope") {
                scopes.entry(p.cgroup.as_str()).or_default().push(p);
            }
        }
        let mut closable: Vec<(String, Vec<&Proc>)> = Vec::new();
        let mut taken: HashSet<i32> = HashSet::new();
        for (cg, members) in scopes {
            let offered = self.only.as_deref().map_or(true, |o| cg.contains(o));
            if !offered {
                continue;
            }
            let mut parts: Vec<(String, Vec<&Proc>)> = Vec::new();
            if !members.iter().any(|p| protected(p)) {
                parts.push((cg.to_string(), members));
            } else {
                let mut by_sid: HashMap<i32, Vec<&Proc>> = HashMap::new();
                for p in members {
                    by_sid.entry(p.sid).or_default().push(p);
                }
                for (sid, part) in by_sid {
                    if !part.iter().any(|p| protected(p)) {
                        parts.push((format!("{cg}#{sid}"), part));
                    }
                }
            }
            for (key, part) in parts {
                taken.extend(part.iter().map(|p| p.id.pid));
                closable.push((key, part));
            }
        }

        // Everything else, in locked groups.
        let mut locked: HashMap<String, (String, Vec<&Proc>)> = HashMap::new();
        for p in &procs {
            if taken.contains(&p.id.pid) || is_kernel_thread(p) {
                continue;
            }
            let (key, name) = if let Some(root) = claude_root(p) {
                (format!("claude#{root}"), claude_name(root))
            } else if let Some(unit) = service_of(&p.cgroup) {
                (format!("service#{unit}"), unit.to_string())
            } else {
                ("desktop".into(), "desktop & system".into())
            };
            locked.entry(key).or_insert_with(|| (name, Vec::new())).1.push(p);
        }

        let cpu_of = |members: &[&Proc]| {
            dt.map(|d| {
                let used: u64 = members.iter().map(|p| p.ticks.saturating_sub(*self.prev.get(&p.id).unwrap_or(&p.ticks))).sum();
                100.0 * used as f32 / self.hz / d / self.ncpu
            })
        };
        let mut groups: Vec<App> = closable
            .into_iter()
            .map(|(key, members)| App {
                name: name_of(&members),
                count: members.len(),
                ram: members.iter().map(|p| p.ram).sum(),
                cpu: cpu_of(&members),
                gpu: false,
                agent: false,
                closable: !skip.contains(&key),
                pids: members.iter().map(|p| p.id).collect(),
                key,
            })
            .chain(locked.into_iter().map(|(key, (name, members))| {
                // A Claude session may be closed, with a warning; the rest stays locked.
                let agent = key.starts_with("claude#");
                App {
                    count: members.len(),
                    ram: members.iter().map(|p| p.ram).sum(),
                    cpu: cpu_of(&members),
                    gpu: false,
                    agent,
                    closable: agent && !skip.contains(&key),
                    pids: if agent { members.iter().map(|p| p.id).collect() } else { Vec::new() },
                    key,
                    name,
                }
            }))
            .collect();
        groups.sort_by(|a, b| b.ram.cmp(&a.ram));

        // Room for "everything else", zram and "kernel & shared" at the end.
        let room = limit.saturating_sub(3);
        let must: HashSet<String> = groups.iter().filter(|a| a.closable).take(MIN_CLOSABLE.min(room)).map(|a| a.key.clone()).collect();
        let mut free = room - must.len();
        let (mut rows, mut rest): (Vec<App>, Vec<App>) = (Vec::new(), Vec::new());
        for a in groups {
            if must.contains(&a.key) {
                rows.push(a);
            } else if free > 0 {
                free -= 1;
                rows.push(a);
            } else {
                rest.push(a);
            }
        }
        if !rest.is_empty() {
            let cpu = rest.iter().map(|a| a.cpu).sum::<Option<f32>>();
            rows.push(App {
                key: "rest".into(),
                name: format!("everything else ({} more)", rest.len()),
                count: rest.iter().map(|a| a.count).sum(),
                ram: rest.iter().map(|a| a.ram).sum(),
                cpu,
                gpu: false,
                agent: false,
                closable: false,
                pids: Vec::new(),
            });
        }
        let zram = zram_ram();
        if zram > 0 {
            rows.push(App {
                key: "zram".into(),
                name: "swap in RAM (zram)".into(),
                count: 0,
                ram: zram,
                cpu: None,
                gpu: false,
                agent: false,
                closable: false,
                pids: Vec::new(),
            });
        }
        let listed_ram: u64 = rows.iter().map(|a| a.ram).sum();
        let listed_cpu: Option<f32> = rows.iter().filter(|a| a.key != "zram").map(|a| a.cpu).sum();
        rows.push(App {
            key: "kernel".into(),
            name: "kernel & shared memory".into(),
            count: 0,
            ram: total_ram.saturating_sub(listed_ram),
            cpu: total_cpu.zip(listed_cpu).map(|(t, l)| (t - l).max(0.0)),
            gpu: false,
            agent: false,
            closable: false,
            pids: Vec::new(),
        });
        for a in rows.iter_mut().filter(|a| a.closable) {
            a.gpu = a.pids.iter().any(|p| uses_gpu(p.pid));
        }

        self.prev = procs.iter().map(|p| (p.id, p.ticks)).collect();
        self.prev_cpu = cpu_now;
        self.last = Some(now);
        Snapshot { rows, ram: total_ram, cpu: total_cpu }
    }
}

/// Asks every process of the app to quit.
pub fn terminate(pids: &[Pid]) {
    signal(pids, libc::SIGTERM);
}

/// Ends whatever did not quit when asked.
pub fn kill(pids: &[Pid]) {
    signal(pids, libc::SIGKILL);
}

pub fn any_alive(pids: &[Pid]) -> bool {
    pids.iter().any(|p| alive(*p))
}

fn signal(pids: &[Pid], sig: i32) {
    for p in pids {
        if alive(*p) {
            unsafe { libc::kill(p.pid, sig) };
        }
    }
}
