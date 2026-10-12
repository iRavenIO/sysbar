//! The apps that may be closed to relieve the system, read straight from /proc.
//!
//! An app is one systemd scope under app.slice: what the desktop launched
//! (a browser, a terminal window). Services are left out, since systemd would
//! only start them again. A scope holding a protected process (the desktop
//! itself, or a Claude session) is split by session id, and only the parts
//! without one are offered: closing a tmux pane must never take Claude with it.

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::time::Instant;

/// Process names never offered for closing (as in /proc/PID/comm, 15 chars max).
const PROTECTED: &[&str] = &[
    "Hyprland", "Xwayland", "quickshell", "sysbar", "systemd", "pipewire", "pipewire-pulse", "wireplumber",
    "xdg-desktop-por", "uwsm", "dbus-broker", "dbus-daemon", "claude",
];

/// Shells, terminals and launchers: an app is named after what runs inside them.
const WRAPPERS: &[&str] = &["foot", "alacritty", "kitty", "ghostty", "bash", "zsh", "fish", "sh", "tmux", "tmux: server", "tmux: client", "xdg-terminal-ex", "uwsm-app", "systemd"];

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
    pub rss: u64,
    /// Share of the whole machine, like the CPU tile; None until a second scan.
    pub cpu: Option<f32>,
    pub gpu: bool,
    pub pids: Vec<Pid>,
}

struct Proc {
    id: Pid,
    comm: String,
    ppid: i32,
    sid: i32,
    ticks: u64,
    rss: u64,
    cgroup: String,
}

fn read_proc(pid: i32, uid: u32, page: u64) -> Option<Proc> {
    let dir = format!("/proc/{pid}");
    if fs::metadata(&dir).ok()?.uid() != uid {
        return None;
    }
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
    let rss = fs::read_to_string(format!("{dir}/statm")).ok()?.split_whitespace().nth(1)?.parse::<u64>().ok()? * page;
    let cgroup = fs::read_to_string(format!("{dir}/cgroup")).ok()?.lines().find_map(|l| l.strip_prefix("0::"))?.to_string();
    Some(Proc { id: Pid { pid, start }, comm, ppid, sid, ticks, rss, cgroup })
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

pub struct Scanner {
    prev: HashMap<Pid, u64>,
    last: Option<Instant>,
    hz: f32,
    page: u64,
    ncpu: f32,
    /// Test mode: offer only scopes whose name contains this.
    only: Option<String>,
}

impl Scanner {
    pub fn new() -> Self {
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f32;
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(1) as u64;
        let ncpu = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) as f32;
        let only = std::env::var("SYSBAR_TEST_ONLY").ok().filter(|v| !v.is_empty());
        Scanner { prev: HashMap::new(), last: None, hz, page, ncpu, only }
    }

    /// Forget CPU history, so a scan after a long pause does not average over it.
    pub fn reset(&mut self) {
        self.prev.clear();
        self.last = None;
    }

    /// The heaviest closable apps, biggest memory first.
    pub fn scan(&mut self, limit: usize) -> Vec<App> {
        let uid = unsafe { libc::getuid() };
        let procs: Vec<Proc> = fs::read_dir("/proc")
            .map(|d| d.flatten().filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok()).collect::<Vec<_>>())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|pid| read_proc(pid, uid, self.page))
            .collect();

        let now = Instant::now();
        let dt = self.last.map(|t| now.duration_since(t).as_secs_f32());
        let ticks: HashMap<Pid, u64> = procs.iter().map(|p| (p.id, p.ticks)).collect();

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
        // A Claude session and everything it started (language servers, tools).
        let protected = |p: &Proc| {
            PROTECTED.contains(&p.comm.as_str()) || ancestors(p).iter().any(|a| by_pid.get(a).is_some_and(|q| q.comm == "claude"))
        };
        // The outermost process in the group that is not a shell or terminal.
        let name_of = |members: &[&Proc]| {
            let biggest = members.iter().max_by_key(|p| p.rss).unwrap();
            let inside: Vec<i32> = members.iter().map(|p| p.id.pid).collect();
            ancestors(biggest)
                .iter()
                .filter(|a| inside.contains(a))
                .filter_map(|a| by_pid.get(a))
                .filter(|q| !WRAPPERS.contains(&q.comm.as_str()))
                .last()
                .map_or(biggest.comm.clone(), |q| q.comm.clone())
        };

        let mut scopes: HashMap<&str, Vec<&Proc>> = HashMap::new();
        for p in &procs {
            let offered = self.only.as_deref().map_or(true, |o| p.cgroup.contains(o));
            if offered && p.cgroup.contains("/app.slice/") && p.cgroup.ends_with(".scope") {
                scopes.entry(p.cgroup.as_str()).or_default().push(p);
            }
        }

        let mut groups: Vec<(String, Vec<&Proc>)> = Vec::new();
        for (cg, members) in scopes {
            if !members.iter().any(|p| protected(p)) {
                groups.push((cg.to_string(), members));
                continue;
            }
            let mut by_sid: HashMap<i32, Vec<&Proc>> = HashMap::new();
            for p in members {
                by_sid.entry(p.sid).or_default().push(p);
            }
            for (sid, part) in by_sid {
                if !part.iter().any(|p| protected(p)) {
                    groups.push((format!("{cg}#{sid}"), part));
                }
            }
        }

        let mut apps: Vec<App> = groups
            .into_iter()
            .map(|(key, members)| {
                let cpu = dt.filter(|d| *d > 0.2).map(|d| {
                    let used: u64 = members.iter().map(|p| p.ticks.saturating_sub(*self.prev.get(&p.id).unwrap_or(&p.ticks))).sum();
                    100.0 * used as f32 / self.hz / d / self.ncpu
                });
                App {
                    key,
                    name: name_of(&members),
                    count: members.len(),
                    rss: members.iter().map(|p| p.rss).sum(),
                    cpu,
                    gpu: false,
                    pids: members.iter().map(|p| p.id).collect(),
                }
            })
            .collect();
        apps.sort_by(|a, b| b.rss.cmp(&a.rss));
        apps.truncate(limit);
        for a in &mut apps {
            a.gpu = a.pids.iter().any(|p| uses_gpu(p.pid));
        }

        self.prev = ticks;
        self.last = Some(now);
        apps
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
