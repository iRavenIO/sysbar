//! Every process on the machine as a tree, read straight from /proc, and how
//! each part may be closed.
//!
//! Top level: one group per app (all its windows), all Claude Code sessions,
//! your services, the desktop, and the system (other users, root). Inside a
//! group are its instances (an app window, a session, a service), inside those
//! the processes. Anything may be closed except what would break the session:
//! the desktop core, the processes named in core.txt, and a terminal that has a
//! Claude session running inside it (closing it would end Claude by accident).
//! A group closes only when everything in it may be closed.
//!
//! Root and other users' processes close through the sysbar-close helper
//! (contrib/install-close.sh); without it they stay locked.
//!
//! The rows add up to the bar: zram's compressed swap and what no process owns
//! (kernel, page tables, shared memory) are rows too. Memory is counted the way
//! the RAM tile counts "used": private RAM (RssAnon), not RSS, which counts
//! shared libraries and cached files again in every process.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::process::{Command, Stdio};
use std::time::Instant;

use crate::stats;

/// This user's desktop core: never closed (as in /proc/PID/comm, 15 chars max).
const DESKTOP_CORE: &[&str] = &[
    "Hyprland", "Xwayland", "quickshell", "sysbar", "systemd", "pipewire", "pipewire-pulse", "wireplumber",
    "xdg-desktop-por", "uwsm", "dbus-broker", "dbus-daemon", "dbus-broker-lau",
];

/// Shells, terminals and launchers: an app is named after what runs inside them.
const WRAPPERS: &[&str] = &["foot", "alacritty", "kitty", "ghostty", "bash", "zsh", "fish", "sh", "tmux", "tmux: server", "tmux: client", "xdg-terminal-ex", "uwsm-app", "systemd"];

/// The root helper and the list of what it refuses, as installed.
const HELPER: &str = "/usr/local/sbin/sysbar-close";
const CORE_LIST: &str = "/usr/local/share/sysbar/core.txt";

/// A process, identified by pid and start time so a reused pid is never hit.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Pid {
    pub pid: i32,
    start: u64,
}

/// One step of closing something.
#[derive(Clone, Debug)]
pub enum Act {
    /// A process of this user: signalled directly.
    Own(Pid),
    /// A process of another user: through the root helper.
    Root(Pid),
    /// A service of this user: `systemctl --user stop`, so it stays stopped.
    UserUnit(String),
    /// A system service: through the root helper.
    RootUnit(String),
}

pub struct Node {
    pub key: String,
    pub name: String,
    /// Processes inside.
    pub procs: usize,
    /// Private RAM in bytes, counted like the RAM tile's "used".
    pub ram: u64,
    /// Share of the whole machine, like the CPU tile; None until a second scan.
    pub cpu: Option<f32>,
    pub gpu: bool,
    /// How to close it; None when it is locked.
    pub close: Option<Vec<Act>>,
    /// Why it is locked.
    pub why: &'static str,
    /// Claude sessions closing it would end.
    pub agents: usize,
    /// Runs as another user, so it closes as root.
    pub root: bool,
    /// Every process inside, to see when closing is done.
    pub pids: Vec<Pid>,
    pub children: Vec<Node>,
}

/// One scan: the tree, heaviest first, and the totals as the bar reads them.
/// The top-level rows add up to the totals.
pub struct Snapshot {
    pub roots: Vec<Node>,
    pub ram: u64,
    pub cpu: Option<f32>,
}

/// A row as shown: the node, how deep it sits, and whether it is open.
pub struct Row<'a> {
    pub node: &'a Node,
    pub depth: usize,
    pub open: bool,
}

impl Snapshot {
    pub fn empty() -> Self {
        Snapshot { roots: Vec::new(), ram: 0, cpu: None }
    }

    /// The rows in view: every top-level node, and the children of open ones.
    pub fn rows(&self, open: &HashSet<String>) -> Vec<Row<'_>> {
        fn walk<'a>(nodes: &'a [Node], depth: usize, open: &HashSet<String>, out: &mut Vec<Row<'a>>) {
            for n in nodes {
                let is_open = !n.children.is_empty() && open.contains(&n.key);
                out.push(Row { node: n, depth, open: is_open });
                if is_open {
                    walk(&n.children, depth + 1, open, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.roots, 0, open, &mut out);
        out
    }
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
    cpu: Option<f32>,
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
    Some(Proc { id: Pid { pid, start }, comm, ppid, sid, uid, ticks, ram, cgroup, cpu: None })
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

/// The last part of a cgroup path, e.g. "msgtui-serve.service".
fn leaf(cgroup: &str) -> &str {
    cgroup.rsplit('/').next().unwrap_or(cgroup)
}

/// What a Claude session is working in: the last part of its directory.
fn claude_name(pid: i32) -> String {
    let dir = fs::read_link(format!("/proc/{pid}/cwd")).ok();
    match dir.as_ref().and_then(|d| d.file_name()).and_then(|n| n.to_str()) {
        Some(d) => format!("claude: {d}"),
        None => "claude".into(),
    }
}

/// RAM that zram's compressed swap takes (mem_used_total of every zram device).
fn zram_ram() -> u64 {
    let Ok(dir) = fs::read_dir("/sys/block") else { return 0 };
    dir.flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("zram"))
        .filter_map(|e| fs::read_to_string(e.path().join("mm_stat")).ok())
        .filter_map(|t| t.split_whitespace().nth(2)?.parse::<u64>().ok())
        .sum()
}

/// The installed core list: process names and unit patterns never closed.
struct Core {
    comms: Vec<String>,
    units: Vec<String>,
}

impl Core {
    fn load() -> Self {
        let mut c = Core { comms: Vec::new(), units: Vec::new() };
        for line in fs::read_to_string(CORE_LIST).unwrap_or_default().lines() {
            match line.split_once(' ') {
                Some(("comm", name)) => c.comms.push(name.trim().to_string()),
                Some(("unit", pat)) => c.units.push(pat.trim().to_string()),
                _ => {}
            }
        }
        c
    }

    fn comm(&self, comm: &str) -> bool {
        DESKTOP_CORE.contains(&comm) || self.comms.iter().any(|c| c == comm)
    }

    /// Unit patterns are a name or a prefix ending in `*`, as in sysbar-close.
    fn unit(&self, unit: &str) -> bool {
        self.units.iter().any(|p| p.strip_suffix('*').map_or(unit == p, |pre| unit.starts_with(pre)))
    }
}

/// A node made of `children`: sums, and closable only when every child is.
fn parent(key: String, name: String, children: Vec<Node>) -> Node {
    let close = children.iter().map(|c| c.close.clone()).collect::<Option<Vec<_>>>().map(|v| v.concat());
    let why = children.iter().find(|c| c.close.is_none()).map_or("", |c| c.why);
    let mut n = Node {
        key,
        name,
        procs: children.iter().map(|c| c.procs).sum(),
        ram: children.iter().map(|c| c.ram).sum(),
        cpu: children.iter().map(|c| c.cpu).sum(),
        gpu: children.iter().any(|c| c.gpu),
        close,
        why,
        agents: children.iter().map(|c| c.agents).sum(),
        root: children.iter().any(|c| c.root),
        pids: children.iter().flat_map(|c| c.pids.iter().copied()).collect(),
        children,
    };
    n.children.sort_by(|a, b| b.ram.cmp(&a.ram));
    n
}

/// A leaf row that is not a process (zram, kernel).
fn locked_row(key: &str, name: &str, ram: u64, cpu: Option<f32>, why: &'static str) -> Node {
    Node { key: key.into(), name: name.into(), procs: 0, ram, cpu, gpu: false, close: None, why, agents: 0, root: false, pids: Vec::new(), children: Vec::new() }
}

pub struct Scanner {
    prev: HashMap<Pid, u64>,
    prev_cpu: Option<(u64, u64)>,
    last: Option<Instant>,
    hz: f32,
    ncpu: f32,
    uid: u32,
    /// Test mode: only scopes whose name contains this may be closed.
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

    /// The whole tree. Nodes whose key is in `skip` (being closed) are locked.
    pub fn scan(&mut self, skip: &[String]) -> Snapshot {
        let mut procs: Vec<Proc> = fs::read_dir("/proc")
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
        for p in &mut procs {
            p.cpu = dt.map(|d| {
                let used = p.ticks.saturating_sub(*self.prev.get(&p.id).unwrap_or(&p.ticks));
                100.0 * used as f32 / self.hz / d / self.ncpu
            });
        }
        self.prev = procs.iter().map(|p| (p.id, p.ticks)).collect();
        self.prev_cpu = cpu_now;
        self.last = Some(now);

        let core = Core::load();
        let helper = fs::metadata(HELPER).is_ok() && fs::metadata(CORE_LIST).is_ok();
        let uid = self.uid;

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
        // Processes a Claude session runs inside (its terminal, tmux, shell):
        // closing one would end that session by accident.
        let mut hosts: HashSet<i32> = HashSet::new();
        for p in procs.iter().filter(|p| p.comm == "claude") {
            hosts.extend(ancestors(p).into_iter().skip(1).filter(|a| by_pid.get(a).is_some_and(|q| claude_root(q).is_none())));
        }

        // One process as a leaf row.
        let leaf_of = |p: &Proc| {
            let mine = p.uid == uid;
            let why: &'static str = if core.comm(&p.comm) {
                "part of the desktop or system core"
            } else if hosts.contains(&p.id.pid) {
                "a Claude session runs inside it; close the session first"
            } else if !mine && !helper {
                "runs as another user; install the root helper (contrib/install-close.sh)"
            } else {
                ""
            };
            let close = why.is_empty().then(|| vec![if mine { Act::Own(p.id) } else { Act::Root(p.id) }]);
            Node {
                key: format!("p:{}:{}", p.id.pid, p.id.start),
                name: format!("{}  {}", p.comm, p.id.pid),
                procs: 1,
                ram: p.ram,
                cpu: p.cpu,
                gpu: mine && uses_gpu(p.id.pid),
                close,
                why,
                agents: usize::from(p.comm == "claude" && claude_root(p) == Some(p.id.pid)),
                root: !mine,
                pids: vec![p.id],
                children: Vec::new(),
            }
        };
        // A set of processes as one row with the processes inside; `unit`
        // replaces the per-process close with stopping the service.
        let instance = |key: String, name: String, members: &[&Proc], unit: Option<Act>| {
            let mut n = parent(key, name, members.iter().map(|p| leaf_of(p)).collect());
            if n.close.is_some() {
                if let Some(u) = unit {
                    n.close = Some(vec![u]);
                }
            }
            n
        };
        // The outermost process in a set that is not a shell or terminal.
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

        let mut claude: HashMap<i32, Vec<&Proc>> = HashMap::new();
        let mut scopes: HashMap<(&str, i32), Vec<&Proc>> = HashMap::new();
        let mut services: HashMap<&str, Vec<&Proc>> = HashMap::new();
        let mut desktop: Vec<&Proc> = Vec::new();
        let mut system: HashMap<&str, Vec<&Proc>> = HashMap::new();
        let mut split: HashSet<&str> = HashSet::new();
        for p in procs.iter().filter(|p| !is_kernel_thread(p)) {
            if let Some(root) = claude_root(p) {
                claude.entry(root).or_default().push(p);
            } else if p.uid != uid {
                system.entry(p.cgroup.as_str()).or_default().push(p);
            } else if p.cgroup.contains("/app.slice/") && p.cgroup.ends_with(".scope") {
                // A scope hosting Claude (a tmux server) is split by session,
                // so its other panes can still be closed one by one.
                if hosts.contains(&p.id.pid) {
                    split.insert(p.cgroup.as_str());
                }
                scopes.entry((p.cgroup.as_str(), p.sid)).or_default().push(p);
            } else if p.cgroup.ends_with(".service") {
                services.entry(p.cgroup.as_str()).or_default().push(p);
            } else {
                desktop.push(p);
            }
        }

        let mut roots: Vec<Node> = Vec::new();

        if !claude.is_empty() {
            let sessions: Vec<Node> = claude.iter().map(|(root, members)| instance(format!("claude#{root}"), claude_name(*root), members, None)).collect();
            let n = sessions.len();
            roots.push(parent("g:claude".into(), format!("Claude Code ({n} session{})", if n == 1 { "" } else { "s" }), sessions));
        }

        // Apps: scopes merged back unless split, then grouped by name.
        let mut parts: HashMap<String, Vec<&Proc>> = HashMap::new();
        for ((cg, sid), members) in scopes {
            let key = if split.contains(cg) { format!("{cg}#{sid}") } else { cg.to_string() };
            parts.entry(key).or_default().extend(members);
        }
        let mut apps: HashMap<String, Vec<Node>> = HashMap::new();
        for (key, members) in parts {
            let name = name_of(&members);
            let n = instance(key.clone(), format!("{name}  {}", members.iter().map(|p| p.id.pid).min().unwrap_or(0)), &members, None);
            apps.entry(name).or_default().push(n);
        }
        for (name, mut list) in apps {
            if list.len() == 1 {
                // One instance: the app row holds its processes directly.
                let mut n = list.pop().unwrap();
                n.name = name;
                roots.push(n);
            } else {
                let count = list.len();
                roots.push(parent(format!("g:app:{name}"), format!("{name} ({count} running)"), list));
            }
        }

        if !services.is_empty() {
            let list: Vec<Node> = services
                .iter()
                .map(|(cg, members)| {
                    let unit = leaf(cg);
                    instance(format!("u:{cg}"), unit.trim_end_matches(".service").to_string(), members, Some(Act::UserUnit(unit.to_string())))
                })
                .collect();
            let n = list.len();
            roots.push(parent("g:services".into(), format!("Your services ({n})"), list));
        }

        if !desktop.is_empty() {
            let list: Vec<Node> = desktop.iter().map(|p| leaf_of(p)).collect();
            roots.push(parent("g:desktop".into(), "Desktop".into(), list));
        }

        if !system.is_empty() {
            let list: Vec<Node> = system
                .iter()
                .map(|(cg, members)| {
                    let unit = leaf(cg);
                    let act = (unit.ends_with(".service") && helper).then(|| Act::RootUnit(unit.to_string()));
                    let mut n = instance(format!("r:{cg}"), unit.trim_end_matches(".service").to_string(), members, act);
                    if unit.ends_with(".service") && core.unit(unit) {
                        n.close = None;
                        n.why = "part of the system core";
                    }
                    n
                })
                .collect();
            let n = list.len();
            roots.push(parent("g:system".into(), format!("System ({n})"), list));
        }

        // Being closed: shown, but not offered again.
        fn lock_skipped(n: &mut Node, skip: &[String]) {
            if skip.contains(&n.key) {
                n.close = None;
                n.why = "closing\u{2026}";
            }
            for c in &mut n.children {
                lock_skipped(c, skip);
            }
        }
        // Test mode: only what lies inside a scope named SYSBAR_TEST_ONLY closes.
        fn test_lock(n: &mut Node, only: &str, inside: bool) {
            let inside = inside || n.key.contains(only);
            for c in &mut n.children {
                test_lock(c, only, inside);
            }
            if !inside {
                n.close = None;
                n.why = "test mode: only SYSBAR_TEST_ONLY scopes close";
            }
        }
        for n in &mut roots {
            lock_skipped(n, skip);
            if let Some(o) = self.only.as_deref() {
                test_lock(n, o, false);
            }
        }
        roots.sort_by(|a, b| b.ram.cmp(&a.ram));

        let zram = zram_ram();
        if zram > 0 {
            roots.push(locked_row("zram", "swap in RAM (zram)", zram, None, "compressed swap; it shrinks as programs free memory"));
        }
        let listed_ram: u64 = roots.iter().map(|a| a.ram).sum();
        let listed_cpu: Option<f32> = roots.iter().filter(|a| a.key != "zram").map(|a| a.cpu).sum();
        roots.push(locked_row(
            "kernel",
            "kernel & shared memory",
            total_ram.saturating_sub(listed_ram),
            total_cpu.zip(listed_cpu).map(|(t, l)| (t - l).max(0.0)),
            "the kernel's own memory and CPU, not a program",
        ));
        Snapshot { roots, ram: total_ram, cpu: total_cpu }
    }
}

/// Starts closing: asks every process to quit and stops the services.
pub fn terminate(acts: &[Act]) {
    for a in acts {
        match a {
            Act::Own(p) => signal(*p, libc::SIGTERM),
            Act::Root(p) => root_helper(&["term", &p.pid.to_string(), &p.start.to_string()]),
            Act::UserUnit(u) => spawn("systemctl", &["--user", "stop", "--no-block", u]),
            Act::RootUnit(u) => root_helper(&["stop", u]),
        }
    }
}

/// Ends whatever did not quit when asked. Services are left to systemd.
pub fn kill(acts: &[Act]) {
    for a in acts {
        match a {
            Act::Own(p) => signal(*p, libc::SIGKILL),
            Act::Root(p) if alive(*p) => root_helper(&["kill", &p.pid.to_string(), &p.start.to_string()]),
            _ => {}
        }
    }
}

pub fn any_alive(pids: &[Pid]) -> bool {
    pids.iter().any(|p| alive(*p))
}

fn signal(p: Pid, sig: i32) {
    if alive(p) {
        unsafe { libc::kill(p.pid, sig) };
    }
}

/// Started and forgotten: never wait on another program (SIGCHLD is ignored,
/// so the kernel reaps it).
fn spawn(cmd: &str, args: &[&str]) {
    let _ = Command::new(cmd).args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
}

fn root_helper(args: &[&str]) {
    let mut all = vec!["-n", HELPER];
    all.extend_from_slice(args);
    spawn("sudo", &all);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn find<'a>(nodes: &'a [Node], pred: &dyn Fn(&Node) -> bool) -> Option<&'a Node> {
        nodes.iter().find_map(|n| if pred(n) { Some(n) } else { find(&n.children, pred) })
    }

    #[test]
    fn a_process_row_closes_its_process() {
        let mut child = Command::new("sleep").arg("300").spawn().unwrap();
        let pid = child.id() as i32;
        let snap = Scanner::new().scan(&[]);
        let row = find(&snap.roots, &|n| n.children.is_empty() && n.pids.iter().any(|p| p.pid == pid)).expect("sleep is listed");
        let acts = row.close.clone().expect("a plain sleep may be closed");
        terminate(&acts);
        let status = child.wait().unwrap();
        assert_eq!(std::os::unix::process::ExitStatusExt::signal(&status), Some(libc::SIGTERM));
    }

    #[test]
    fn rows_add_up_to_the_total() {
        let snap = Scanner::new().scan(&[]);
        let sum: u64 = snap.roots.iter().map(|n| n.ram).sum();
        // The kernel row is the remainder, so the sum matches unless the
        // processes alone exceed "used" (then it is clamped at zero).
        assert!(sum >= snap.ram, "rows {sum} < total {}", snap.ram);
        // A group is exactly the sum of what is in it.
        for n in snap.roots.iter().filter(|n| !n.children.is_empty()) {
            assert_eq!(n.ram, n.children.iter().map(|c| c.ram).sum::<u64>(), "{}", n.name);
        }
    }

    #[test]
    fn a_user_service_is_stopped() {
        let unit = format!("sysbar-test-{}.service", std::process::id());
        let ok = Command::new("systemd-run").args(["--user", "--quiet", "--unit", &unit, "sleep", "300"]).status().map(|s| s.success()).unwrap_or(false);
        if !ok {
            eprintln!("no user systemd; skipped");
            return;
        }
        std::thread::sleep(Duration::from_millis(300));
        let snap = Scanner::new().scan(&[]);
        let row = find(&snap.roots, &|n| n.key.ends_with(&format!("/{unit}"))).expect("the service is listed");
        let acts = row.close.clone().expect("a test service may be closed");
        assert!(matches!(acts.as_slice(), [Act::UserUnit(u)] if *u == unit));
        terminate(&acts);
        let mut active = true;
        for _ in 0..30 {
            std::thread::sleep(Duration::from_millis(100));
            let out = Command::new("systemctl").args(["--user", "is-active", &unit]).output().unwrap();
            if String::from_utf8_lossy(&out.stdout).trim() != "active" {
                active = false;
                break;
            }
        }
        assert!(!active, "{unit} still active");
    }
}
