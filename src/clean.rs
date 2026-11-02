//! Freeing memory and disk space: what can be freed, how much, and what it
//! costs.
//!
//! Two rows do the work by themselves: "Free RAM now" (cached files out of
//! RAM, zram and free memory compacted, swap emptied when it fits) and "Clean
//! everything safe" (every cache, log and old package that comes back by
//! itself). What only you can decide on (downloaded models, the Go module
//! cache, the trash, a cache sysbar does not know) stays a row of its own.
//!
//! Memory is read in a moment from /proc and /sys, so it is read on every
//! tick. The disk is measured by walking folders, which takes a second or
//! two, so it is measured on a worker thread (`spawn_scan`), as is every
//! freeing (`spawn_free`); both send their result back through the event
//! loop's channel. Workers drop sysbar's real-time priority first, so a big
//! delete never competes with the desktop.
//!
//! Caches in your home are deleted by sysbar itself, as you: only the
//! contents of a known folder, never following a link and never leaving the
//! filesystem. What needs root runs contrib/sysbar-clean, which takes one
//! action name from a fixed list and never a path: with sudo and the password
//! typed into the popup, or without a password once install-clean.sh put a
//! root-owned copy in place.

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::stats;

/// The root-owned copy that runs without a password (contrib/install-clean.sh).
const HELPER: &str = "/usr/local/sbin/sysbar-clean";
/// The same script, built in, for sudo with a password.
const SCRIPT: &str = include_str!("../contrib/sysbar-clean");
/// Smaller caches are not worth a row.
const MIN_CACHE: u64 = 20 << 20;
/// The journal is vacuumed down to this.
const JOURNAL_KEEP: u64 = 100 << 20;
/// Swap comes back into RAM only when this much stays available afterwards
/// (the helper checks the same).
const SWAP_MARGIN: u64 = 1 << 30;

/// Known cache folders: name, safe to clean without asking, what it costs.
/// A folder not listed here is left for you to decide on.
const CACHE_COSTS: &[(&str, bool, &str)] = &[
    ("go-build", true, "the next Go build starts from scratch"),
    ("uv", true, "Python packages download again"),
    ("pip", true, "Python packages download again"),
    ("chromium", true, "sites load slower once"),
    ("chromium-headless", true, "sites load slower once"),
    ("yay", true, "AUR packages download again"),
    ("tracker3", true, "file search reindexes"),
    ("next-swc", true, "the next Next.js build downloads it"),
    ("node-gyp", true, "native Node modules download headers"),
    ("bun", true, "Bun packages download again"),
    ("gopls", true, "Go editors reindex once"),
    ("mesa_shader_cache", true, "shaders compile again once"),
    ("thumbnails", true, "thumbnails are made again"),
    ("huggingface", false, "models download again when used"),
    ("kx", false, "kx finds nothing until it reindexes"),
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Memory,
    Disk,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Job {
    /// An action of the sysbar-clean script, by name; runs as root.
    Root(&'static str),
    /// Everything inside a cache folder of this user, deleted as this user.
    Home(PathBuf),
    /// Several, one after the other.
    All(Vec<Job>),
}

impl Job {
    pub fn needs_root(&self) -> bool {
        match self {
            Job::Root(_) => true,
            Job::Home(_) => false,
            Job::All(jobs) => jobs.iter().any(Job::needs_root),
        }
    }
}

/// How a root action becomes root.
pub enum Auth {
    /// No root needed, or the root-owned helper: `sudo -n`, no password.
    None,
    /// The password typed into the popup, for `sudo -S`.
    Password(String),
}

impl Drop for Auth {
    fn drop(&mut self) {
        if let Auth::Password(p) = self {
            wipe(p);
        }
    }
}

/// Overwrites a secret before its memory is given back.
pub fn wipe(s: &mut String) {
    unsafe { s.as_bytes_mut().fill(0) };
    s.clear();
}

#[derive(Clone, Debug)]
pub struct Item {
    pub key: String,
    pub kind: Kind,
    pub name: String,
    /// Bytes it frees, when that is known beforehand.
    pub size: Option<u64>,
    /// What freeing it costs.
    pub cost: String,
    /// None when it is locked.
    pub job: Option<Job>,
    /// Why it is locked.
    pub why: String,
    /// Safe to clean without asking: it goes into "Clean everything safe".
    pub safe: bool,
    /// A row that does several things by itself.
    pub auto: bool,
    /// What an auto row does, for `sysbar --freeable`.
    pub parts: Vec<String>,
}

impl Item {
    fn new(key: &str, kind: Kind, name: &str, size: Option<u64>, cost: &str, job: Job, safe: bool) -> Self {
        Item { key: key.into(), kind, name: name.into(), size, cost: cost.into(), job: Some(job), why: String::new(), safe, auto: false, parts: Vec::new() }
    }

    pub fn lock(&mut self, why: &str) {
        self.job = None;
        self.why = why.into();
    }
}

/// The root-owned helper is installed: root actions need no password.
pub fn helper_installed() -> bool {
    fs::metadata(HELPER).is_ok()
}

pub fn gib(bytes: u64) -> String {
    let g = bytes as f64 / (1u64 << 30) as f64;
    if g >= 1.0 { format!("{g:.1}G") } else { format!("{:.0}M", g * 1024.0) }
}

/// /proc/meminfo in bytes, by field name.
fn meminfo() -> HashMap<String, u64> {
    fs::read_to_string("/proc/meminfo")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let (k, v) = l.split_once(':')?;
            Some((k.to_string(), v.split_whitespace().next()?.parse::<u64>().ok()? * 1024))
        })
        .collect()
}

/// Every zram device's mm_stat: (compressed data, RAM used), summed.
fn zram() -> Option<(u64, u64)> {
    let dir = fs::read_dir("/sys/block").ok()?;
    let mut found = None;
    for e in dir.flatten().filter(|e| e.file_name().to_string_lossy().starts_with("zram")) {
        let Ok(t) = fs::read_to_string(e.path().join("mm_stat")) else { continue };
        let f: Vec<u64> = t.split_whitespace().filter_map(|v| v.parse().ok()).collect();
        if f.len() >= 3 {
            let (c, u) = found.unwrap_or((0, 0));
            found = Some((c + f[1], u + f[2]));
        }
    }
    found
}

fn swap_used(m: &HashMap<String, u64>) -> u64 {
    m.get("SwapTotal").copied().unwrap_or(0).saturating_sub(m.get("SwapFree").copied().unwrap_or(0))
}

/// The memory row: one press frees what RAM can give. Cheap: read on every tick.
pub fn memory_items() -> Vec<Item> {
    let m = meminfo();
    let get = |k: &str| m.get(k).copied().unwrap_or(0);
    // Clean file cache and reclaimable kernel caches; files in use stay.
    let cache = (get("Buffers") + get("Cached") + get("SReclaimable")).saturating_sub(get("Shmem") + get("Mapped"));
    let waste = zram().map_or(0, |(compressed, used)| used.saturating_sub(compressed));
    let used = swap_used(&m);
    let cost = if used > 0 && used + SWAP_MARGIN <= get("MemAvailable") {
        format!("cached files out, memory compacted, {} of swap back", gib(used))
    } else if used > 0 {
        format!("cached files out, memory compacted; {} of swap stays", gib(used))
    } else {
        "cached files out, memory compacted".into()
    };
    let mut it = Item::new("m:free", Kind::Memory, "Free RAM now", Some(cache + waste), &cost, Job::Root("free-ram"), true);
    it.auto = true;
    it.parts = vec!["drop the file cache".into(), "compact zram".into(), "compact free memory".into(), "bring swap back when it fits with 1G to spare".into()];
    vec![it]
}

/// Bytes on disk under the open directory `fd`, which is consumed. Links are
/// never followed and other filesystems never entered. With `delete`,
/// everything inside is removed (read-only folders made writable first, as Go
/// leaves them) and the result is what was freed.
fn walk(fd: libc::c_int, dev: u64, delete: bool) -> u64 {
    let dir = unsafe { libc::fdopendir(fd) };
    if dir.is_null() {
        unsafe { libc::close(fd) };
        return 0;
    }
    let mut names: Vec<CString> = Vec::new();
    loop {
        let e = unsafe { libc::readdir64(dir) };
        if e.is_null() {
            break;
        }
        let name = unsafe { CStr::from_ptr((*e).d_name.as_ptr()) };
        if name.to_bytes() != b"." && name.to_bytes() != b".." {
            names.push(name.to_owned());
        }
    }
    let fd = unsafe { libc::dirfd(dir) };
    let mut total = 0u64;
    for name in &names {
        let mut st: libc::stat64 = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatat64(fd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 || st.st_dev != dev {
            continue;
        }
        let size = st.st_blocks as u64 * 512;
        if st.st_mode & libc::S_IFMT == libc::S_IFDIR {
            let sub = unsafe { libc::openat(fd, name.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
            if sub < 0 {
                continue;
            }
            if delete && st.st_mode & 0o700 != 0o700 {
                unsafe { libc::fchmod(sub, (st.st_mode & 0o7777) | 0o700) };
            }
            total += walk(sub, dev, delete);
            if !delete || unsafe { libc::unlinkat(fd, name.as_ptr(), libc::AT_REMOVEDIR) } == 0 {
                total += size;
            }
        } else if !delete || (unsafe { libc::unlinkat(fd, name.as_ptr(), 0) } == 0 && st.st_nlink <= 1) {
            total += size;
        }
    }
    unsafe { libc::closedir(dir) };
    total
}

/// Measures (or empties) a folder; None when it cannot be opened.
fn measure(path: &Path, delete: bool) -> Option<u64> {
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if fd < 0 {
        return None;
    }
    let mut st: libc::stat64 = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat64(fd, &mut st) } != 0 {
        unsafe { libc::close(fd) };
        return None;
    }
    Some(walk(fd, st.st_dev, delete))
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

/// Folders outside ~/.cache that sysbar empties too: path under home, name,
/// safe to clean without asking, what it costs.
const HOME_CACHES: &[(&str, &str, bool, &str)] = &[
    (".npm/_cacache", "npm cache", true, "npm packages download again"),
    ("go/pkg/mod", "Go module cache", false, "Go modules download again; no offline builds"),
    (".local/share/Trash", "Trash", false, "what is in it is gone for good"),
];

/// The only folders sysbar empties: a folder right inside ~/.cache, or one of
/// HOME_CACHES.
fn allowed(path: &Path) -> bool {
    let home = home();
    if home.as_os_str().is_empty() || path.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return false;
    }
    path.parent() == Some(&home.join(".cache")) || HOME_CACHES.iter().any(|(p, _, _, _)| path == home.join(p))
}

/// Installed package names, from pacman's database.
fn installed_packages() -> HashSet<String> {
    let Ok(dir) = fs::read_dir("/var/lib/pacman/local") else { return HashSet::new() };
    dir.flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            let mut it = n.rsplitn(3, '-');
            let (_rel, _ver, name) = (it.next()?, it.next()?, it.next()?);
            Some(name.to_string())
        })
        .collect()
}

/// What `paccache -rk1` and `paccache -ruk0` would delete: every version but
/// the newest of an installed package, and all of an uninstalled one.
fn pacman_old() -> u64 {
    let Ok(dir) = fs::read_dir("/var/cache/pacman/pkg") else { return 0 };
    let installed = installed_packages();
    let mut by_name: HashMap<String, Vec<(std::time::SystemTime, u64)>> = HashMap::new();
    let mut sigs: HashMap<String, u64> = HashMap::new();
    let mut pkgs: Vec<(String, std::time::SystemTime, u64)> = Vec::new();
    for e in dir.flatten() {
        let file = e.file_name().to_string_lossy().into_owned();
        let Ok(md) = e.metadata() else { continue };
        if !md.is_file() || !file.contains(".pkg.tar") {
            continue;
        }
        if let Some(base) = file.strip_suffix(".sig") {
            sigs.insert(base.to_string(), md.len());
        } else {
            pkgs.push((file, md.modified().unwrap_or(std::time::UNIX_EPOCH), md.len()));
        }
    }
    for (file, time, len) in pkgs {
        let stem = file.split(".pkg.tar").next().unwrap_or(&file);
        let mut it = stem.rsplitn(4, '-');
        let (Some(_arch), Some(_rel), Some(_ver), Some(name)) = (it.next(), it.next(), it.next(), it.next()) else { continue };
        let size = len + sigs.get(&file).copied().unwrap_or(0);
        by_name.entry(name.to_string()).or_default().push((time, size));
    }
    by_name
        .into_iter()
        .map(|(name, mut v)| {
            v.sort_by_key(|e| std::cmp::Reverse(e.0));
            let keep = usize::from(installed.contains(&name));
            v.iter().skip(keep).map(|(_, s)| s).sum::<u64>()
        })
        .sum()
}

/// The disk rows from what was found: one "Clean everything safe" row for
/// all that is safe, then everything else biggest first, to free by hand.
fn disk_rows(found: &[Item], fstrim: bool) -> Vec<Item> {
    let (safe, rest): (Vec<&Item>, Vec<&Item>) = found.iter().partition(|i| i.safe && i.job.is_some());
    let mut out = Vec::new();
    if !safe.is_empty() {
        let mut jobs: Vec<Job> = safe.iter().filter_map(|i| i.job.clone()).collect();
        if fstrim {
            // Last: hands what was just freed back to the Mac's disk image.
            jobs.push(Job::Root("fstrim"));
        }
        let size = safe.iter().filter_map(|i| i.size).sum();
        let cost = format!("{} caches, old packages and logs; they come back by themselves", safe.len());
        let mut it = Item::new("d:safe", Kind::Disk, "Clean everything safe", Some(size), &cost, Job::All(jobs), true);
        it.auto = true;
        it.parts = safe.iter().map(|i| format!("{} {}", i.name, i.size.map_or(String::new(), gib))).collect();
        out.push(it);
    }
    let mut rest: Vec<Item> = rest.into_iter().cloned().collect();
    rest.sort_by_key(|i| std::cmp::Reverse(i.size));
    out.extend(rest);
    out
}

/// What disk space can be freed. Slow (walks folders; after the file cache
/// was dropped, many seconds): run it on a worker. `progress` gets the rows
/// found so far after each one, so they can be shown while it goes on.
pub fn disk_items(mut progress: impl FnMut(Vec<Item>)) -> Vec<Item> {
    let home = home();
    let mut found = Vec::new();

    if let Ok(dir) = fs::read_dir(home.join(".cache")) {
        for e in dir.flatten() {
            let path = e.path();
            if !e.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let Some(size) = measure(&path, false).filter(|s| *s >= MIN_CACHE) else { continue };
            let name = e.file_name().to_string_lossy().into_owned();
            let (safe, cost) = CACHE_COSTS.iter().find(|(n, _, _)| *n == name).map_or((false, "unknown to sysbar: the app that uses it fills it again"), |(_, s, c)| (*s, *c));
            found.push(Item::new(&format!("h:{name}"), Kind::Disk, &format!("~/.cache/{name}"), Some(size), cost, Job::Home(path), safe));
            progress(disk_rows(&found, false));
        }
    }
    for (rel, name, safe, cost) in HOME_CACHES {
        let path = home.join(rel);
        if let Some(size) = measure(&path, false).filter(|s| *s >= MIN_CACHE) {
            found.push(Item::new(&format!("h:{rel}"), Kind::Disk, name, Some(size), cost, Job::Home(path), *safe));
            progress(disk_rows(&found, false));
        }
    }

    let dumps = measure(Path::new("/var/lib/systemd/coredump"), false).unwrap_or(0);
    if dumps > 0 {
        found.push(Item::new("r:coredumps", Kind::Disk, "Crash dumps", Some(dumps), "past crashes can no longer be examined", Job::Root("coredumps"), true));
    }
    let journal = measure(Path::new("/var/log/journal"), false).unwrap_or(0);
    if journal > JOURNAL_KEEP {
        found.push(Item::new("r:journal", Kind::Disk, "System journal, keep 100M", Some(journal - JOURNAL_KEEP), "older system logs are gone", Job::Root("journal"), true));
    }
    let pkgs = pacman_old();
    if pkgs > 0 {
        found.push(Item::new("r:pacman", Kind::Disk, "Old package versions", Some(pkgs), "no downgrade from the local cache", Job::Root("pacman"), true));
    }
    disk_rows(&found, true)
}

/// Lowers the calling thread: normal scheduling instead of real time, nice
/// 10, lowest disk priority. Only lowering, which needs no privilege; what
/// it starts inherits it.
fn background() {
    unsafe {
        let tid = libc::gettid();
        let p = libc::sched_param { sched_priority: 0 };
        libc::sched_setscheduler(tid, libc::SCHED_OTHER, &p);
        libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, 10);
        // IOPRIO_WHO_PROCESS, best effort, level 7.
        libc::syscall(libc::SYS_ioprio_set, 1, tid, (2 << 13) | 7);
    }
}

/// The built-in script, written where only this user can reach it, for sudo
/// to run with a password.
fn script_file() -> Result<PathBuf, String> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).ok_or("no XDG_RUNTIME_DIR")?;
    let path = dir.join("sysbar-clean");
    let _ = fs::remove_file(&path);
    let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o700).custom_flags(libc::O_NOFOLLOW).open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    f.write_all(SCRIPT.as_bytes()).map_err(|e| e.to_string())?;
    let _ = f.set_permissions(fs::Permissions::from_mode(0o700));
    Ok(path)
}

/// Runs a root action and reads what it says. SIGCHLD is ignored in sysbar,
/// so the kernel reaps the child and there is no exit status to wait for:
/// the script's last line says how it went ("done", or why not).
fn run_root(action: &str, auth: &Auth) -> Result<String, String> {
    let mut cmd = Command::new("sudo");
    match auth {
        Auth::Password(_) => {
            let script = script_file()?;
            // -k: always read the password, never a cached sudo login.
            cmd.args(["-S", "-k", "-p", "", "/bin/sh"]).arg(script).arg(action);
        }
        Auth::None => {
            cmd.args(["-n", HELPER, action]);
        }
    }
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    // The script's shell must be able to wait for what it starts.
    unsafe {
        cmd.pre_exec(|| {
            libc::signal(libc::SIGCHLD, libc::SIG_DFL);
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|e| format!("sudo: {e}"))?;
    if let (Some(mut stdin), Auth::Password(p)) = (child.stdin.take(), auth) {
        let mut line = p.clone() + "\n";
        let _ = stdin.write_all(line.as_bytes());
        wipe(&mut line);
    }
    let (mut out, mut err) = (String::new(), String::new());
    if let Some(mut o) = child.stdout.take() {
        let _ = o.read_to_string(&mut out);
    }
    if let Some(mut e) = child.stderr.take() {
        let _ = e.read_to_string(&mut err);
    }
    let last = |t: &str| t.lines().map(str::trim).rfind(|l| !l.is_empty()).map(str::to_string);
    match last(&out) {
        Some(l) if l == "done" || l.starts_with("done ") => Ok(l.trim_start_matches("done").trim().to_string()),
        _ if err.contains("incorrect password") || err.contains("Sorry, try again") => Err("wrong password".into()),
        o => Err(last(&err).or(o).unwrap_or_else(|| "sudo said nothing".into())),
    }
}

fn disk_free() -> u64 {
    stats::disk("/").map_or(0, |(_, free)| free as u64)
}

fn mem_free() -> u64 {
    meminfo().get("MemFree").copied().unwrap_or(0)
}

/// Frees what a job names. Ok carries what to tell, e.g. "freed 7.3G".
pub fn run(job: &Job, auth: &Auth) -> Result<String, String> {
    match job {
        Job::Home(path) => {
            if !allowed(path) {
                return Err(format!("refused: {} is not a known cache", path.display()));
            }
            measure(path, true).map(|n| format!("freed {}", gib(n))).ok_or_else(|| format!("cannot open {}", path.display()))
        }
        Job::Root("free-ram") => {
            let before = mem_free();
            let said = run_root("free-ram", auth)?;
            let freed = format!("{} more RAM free", gib(mem_free().saturating_sub(before)));
            Ok(if said.is_empty() { freed } else { format!("{freed}, {said}") })
        }
        Job::Root("fstrim") => {
            let said = run_root("fstrim", auth)?;
            Ok(said.parse::<u64>().map_or("done".into(), |n| format!("{} handed back to the Mac", gib(n))))
        }
        Job::Root(action) => {
            let before = disk_free();
            run_root(action, auth)?;
            Ok(format!("freed {}", gib(disk_free().saturating_sub(before))))
        }
        Job::All(jobs) => {
            let before = disk_free();
            let mut failed: Vec<String> = Vec::new();
            for j in jobs {
                match run(j, auth) {
                    // A wrong password fails every root part the same way: say it once.
                    Err(e) if e == "wrong password" => return Err(e),
                    Err(e) => failed.push(e),
                    Ok(_) => {}
                }
            }
            let freed = gib(disk_free().saturating_sub(before));
            match failed.len() {
                0 => Ok(format!("freed {freed}")),
                n if n == jobs.len() => Err(failed.join("; ")),
                n => Ok(format!("freed {freed}; {n} not freed: {}", failed[0])),
            }
        }
    }
}

/// Measures the disk on a worker thread and hands over the rows: as they
/// are found (false), then all of them (true).
pub fn spawn_scan(scanned: impl Fn(Vec<Item>, bool) + Send + 'static) {
    let _ = std::thread::Builder::new().name("sysbar-scan".into()).spawn(move || {
        background();
        let all = disk_items(|part| scanned(part, false));
        scanned(all, true);
    });
}

/// Frees on a worker thread, then measures the disk again.
pub fn spawn_free(job: Job, auth: Auth, freed: impl FnOnce(Result<String, String>) + Send + 'static, scanned: impl Fn(Vec<Item>, bool) + Send + 'static) {
    let _ = std::thread::Builder::new().name("sysbar-free".into()).spawn(move || {
        background();
        let result = run(&job, &auth);
        drop(auth);
        freed(result);
        let all = disk_items(|part| scanned(part, false));
        scanned(all, true);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_caches_are_allowed() {
        let home = home();
        assert!(allowed(&home.join(".cache/go-build")));
        assert!(allowed(&home.join("go/pkg/mod")));
        assert!(!allowed(&home.join(".cache")));
        assert!(!allowed(&home.join(".cache/a/b")));
        assert!(!allowed(&home.join(".cache/../Documents")));
        assert!(!allowed(&home));
        assert!(!allowed(Path::new("/etc")));
    }

    #[test]
    fn walk_empties_a_folder_without_following_links() {
        let base = std::env::temp_dir().join(format!("sysbar-walk-{}", std::process::id()));
        let keep = base.join("keep");
        let dir = base.join("dir");
        fs::create_dir_all(dir.join("ro/inner")).unwrap();
        fs::create_dir_all(&keep).unwrap();
        fs::write(keep.join("precious"), vec![1u8; 10000]).unwrap();
        fs::write(dir.join("a"), vec![1u8; 10000]).unwrap();
        fs::write(dir.join("ro/inner/b"), vec![1u8; 10000]).unwrap();
        std::os::unix::fs::symlink(&keep, dir.join("link")).unwrap();
        // Read-only, as Go leaves its module cache.
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir.join("ro/inner"), fs::Permissions::from_mode(0o555)).unwrap();
        fs::set_permissions(dir.join("ro"), fs::Permissions::from_mode(0o555)).unwrap();

        let size = measure(&dir, false).unwrap();
        assert!(size >= 20000, "measured {size}");
        let freed = measure(&dir, true).unwrap();
        assert!(freed >= 20000, "freed {freed}");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0, "the folder is empty");
        assert!(keep.join("precious").exists(), "a link's target is untouched");
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_home_cache_is_emptied_and_kept() {
        let dir = home().join(format!(".cache/sysbar-test-{}", std::process::id()));
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/a"), vec![1u8; 1 << 20]).unwrap();
        let said = run(&Job::Home(dir.clone()), &Auth::None).unwrap();
        assert!(said.starts_with("freed "), "{said}");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        fs::remove_dir(&dir).unwrap();
        assert!(run(&Job::Home(home().join("Documents")), &Auth::None).is_err(), "only known caches");
    }

    #[test]
    fn safe_rows_go_into_one_and_the_rest_stay() {
        let home = |n: &str, size: u64, safe: bool| Item::new(n, Kind::Disk, n, Some(size << 20), "", Job::Home(PathBuf::from(n)), safe);
        let mut locked = home("locked", 900, true);
        locked.lock("why");
        let rows = disk_rows(&[home("a", 100, true), home("models", 500, false), home("b", 50, true), locked], true);
        let keys: Vec<&str> = rows.iter().map(|r| r.key.as_str()).collect();
        assert_eq!(keys, ["d:safe", "locked", "models"]);
        assert_eq!(rows[0].size, Some(150 << 20));
        let Some(Job::All(jobs)) = &rows[0].job else { panic!("one job for all") };
        assert_eq!(jobs.len(), 3, "a, b and fstrim");
        assert_eq!(jobs.last(), Some(&Job::Root("fstrim")));
        assert!(rows[0].job.as_ref().unwrap().needs_root());
        assert!(!rows[2].job.as_ref().unwrap().needs_root());
    }
}
