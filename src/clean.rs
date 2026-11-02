//! Freeing memory and disk space: what can be freed now, how much, and what
//! it costs.
//!
//! Memory is read in a moment from /proc and /sys, so it is read on every
//! tick. The disk is measured by walking folders, which takes a second or two,
//! so it is measured on a worker thread (`spawn_scan`), as is every freeing
//! (`spawn_free`); both send their result back through the event loop's channel.
//! Workers drop sysbar's real-time priority first, so a big delete never
//! competes with the desktop.
//!
//! Caches in your home are deleted by sysbar itself, as you: only the contents
//! of a known folder, never following a link and never leaving the
//! filesystem. Everything else goes through the sysbar-clean helper, which
//! takes an action name from a fixed list and never a path
//! (contrib/install-clean.sh); without it those rows stay locked.

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::fs;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::stats;

const HELPER: &str = "/usr/local/sbin/sysbar-clean";
const NO_HELPER: &str = "install the root helper (contrib/install-clean.sh)";
/// Smaller caches are not worth a row.
const MIN_CACHE: u64 = 20 << 20;
/// The journal is vacuumed down to this.
const JOURNAL_KEEP: u64 = 100 << 20;
/// Swap comes back into RAM only when this much stays available afterwards.
const SWAP_MARGIN: u64 = 1 << 30;

/// What freeing something costs, by cache folder name.
const CACHE_COSTS: &[(&str, &str)] = &[
    ("go-build", "the next Go build starts from scratch"),
    ("huggingface", "models download again when used"),
    ("uv", "Python packages download again"),
    ("pip", "Python packages download again"),
    ("chromium", "sites load slower once"),
    ("chromium-headless", "sites load slower once"),
    ("kx", "kx finds nothing until it reindexes"),
    ("yay", "AUR packages download again"),
    ("tracker3", "file search reindexes"),
    ("next-swc", "the next Next.js build downloads it"),
    ("node-gyp", "native Node modules download headers"),
    ("bun", "Bun packages download again"),
    ("gopls", "Go editors reindex once"),
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Memory,
    Disk,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Job {
    /// An action of the sysbar-clean helper, by name.
    Root(&'static str),
    /// Everything inside a cache folder of this user, deleted as this user.
    Home(PathBuf),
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
}

impl Item {
    fn new(key: &str, kind: Kind, name: &str, size: Option<u64>, cost: &str, job: Job) -> Self {
        Item { key: key.into(), kind, name: name.into(), size, cost: cost.into(), job: Some(job), why: String::new() }
    }

    fn root(key: &str, kind: Kind, name: &str, size: Option<u64>, cost: &str, action: &'static str, helper: bool) -> Self {
        let mut it = Item::new(key, kind, name, size, cost, Job::Root(action));
        if !helper {
            it.lock(NO_HELPER);
        }
        it
    }

    pub fn lock(&mut self, why: &str) {
        self.job = None;
        self.why = why.into();
    }
}

pub fn helper_installed() -> bool {
    fs::metadata(HELPER).is_ok()
}

fn gib(bytes: u64) -> String {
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

/// What memory can be freed now. Cheap: read on every tick.
pub fn memory_items(helper: bool) -> Vec<Item> {
    let m = meminfo();
    let get = |k: &str| m.get(k).copied().unwrap_or(0);
    let mut out = Vec::new();

    // Clean file cache and reclaimable kernel caches; mapped files stay.
    let cache = (get("Buffers") + get("Cached") + get("SReclaimable")).saturating_sub(get("Shmem") + get("Mapped"));
    out.push(Item::root("m:cache", Kind::Memory, "Drop the file cache", Some(cache), "files are read from disk again", "drop-caches", helper));

    if let Some((compressed, used)) = zram() {
        let waste = used.saturating_sub(compressed);
        out.push(Item::root("m:zram", Kind::Memory, "Compact zram", Some(waste), "nothing; a moment of CPU", "zram-compact", helper));
    }

    out.push(Item::root("m:compact", Kind::Memory, "Defragment free memory", None, "nothing; a moment of CPU", "compact-memory", helper));

    let used = swap_used(&m);
    let avail = get("MemAvailable");
    let cost = match zram() {
        Some((compressed, _)) if compressed > 0 => format!("takes {} of RAM for {} of zram", gib(used), gib(compressed)),
        _ => "the desktop is slow while it runs".into(),
    };
    let mut swap = Item::root("m:swap", Kind::Memory, "Bring swap back into RAM", Some(used), &cost, "swap-cycle", helper);
    if used == 0 {
        swap.lock("nothing is in swap");
    } else if used + SWAP_MARGIN > avail {
        swap.lock(&format!("{} swapped but only {} available: it would run out of memory", gib(used), gib(avail)));
    }
    out.push(swap);
    out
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

/// Folders outside ~/.cache that are caches too: (path under home, name, cost).
const HOME_CACHES: &[(&str, &str, &str)] = &[
    ("go/pkg/mod", "Go module cache", "Go modules download again"),
    (".npm/_cacache", "npm cache", "npm packages download again"),
    (".local/share/Trash", "Trash", "what is in it is gone for good"),
];

/// The only folders sysbar empties: a folder right inside ~/.cache, or one of
/// HOME_CACHES.
fn allowed(path: &Path) -> bool {
    let home = home();
    if home.as_os_str().is_empty() || path.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return false;
    }
    path.parent() == Some(&home.join(".cache")) || HOME_CACHES.iter().any(|(p, _, _)| path == home.join(p))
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

/// Disk rows biggest first.
fn by_size(mut v: Vec<Item>) -> Vec<Item> {
    v.sort_by_key(|i| std::cmp::Reverse(i.size));
    v
}

/// What disk space can be freed. Slow (walks folders; after the file cache
/// was dropped, many seconds): run it on a worker. `progress` gets the rows
/// found so far after each one, so they can be shown while it goes on.
pub fn disk_items(helper: bool, mut progress: impl FnMut(Vec<Item>)) -> Vec<Item> {
    let home = home();
    let mut out = Vec::new();

    if let Ok(dir) = fs::read_dir(home.join(".cache")) {
        for e in dir.flatten() {
            let path = e.path();
            if !e.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let Some(size) = measure(&path, false).filter(|s| *s >= MIN_CACHE) else { continue };
            let name = e.file_name().to_string_lossy().into_owned();
            let cost = CACHE_COSTS.iter().find(|(n, _)| *n == name).map_or("the app that uses it fills it again", |(_, c)| c);
            out.push(Item::new(&format!("h:{name}"), Kind::Disk, &format!("~/.cache/{name}"), Some(size), cost, Job::Home(path)));
            progress(by_size(out.clone()));
        }
    }
    for (rel, name, cost) in HOME_CACHES {
        let path = home.join(rel);
        if let Some(size) = measure(&path, false).filter(|s| *s >= MIN_CACHE) {
            out.push(Item::new(&format!("h:{rel}"), Kind::Disk, name, Some(size), cost, Job::Home(path)));
            progress(by_size(out.clone()));
        }
    }

    let dumps = measure(Path::new("/var/lib/systemd/coredump"), false).unwrap_or(0);
    if dumps > 0 {
        out.push(Item::root("r:coredumps", Kind::Disk, "Crash dumps (systemd-coredump)", Some(dumps), "past crashes can no longer be examined", "coredumps", helper));
    }
    let journal = measure(Path::new("/var/log/journal"), false).unwrap_or(0);
    if journal > JOURNAL_KEEP {
        out.push(Item::root("r:journal", Kind::Disk, "System journal, keep 100M", Some(journal - JOURNAL_KEEP), "older system logs are gone", "journal", helper));
    }
    let pkgs = pacman_old();
    if pkgs > 0 {
        out.push(Item::root("r:pacman", Kind::Disk, "Old package versions (pacman)", Some(pkgs), "no downgrade from the local cache", "pacman", helper));
    }

    let mut out = by_size(out);
    // Not a size: it hands space already freed back to the Mac's disk image.
    out.push(Item::root("r:fstrim", Kind::Disk, "Give freed space back to the Mac", None, "nothing; takes a minute", "fstrim", helper));
    out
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

/// Runs the helper and reads what it says. SIGCHLD is ignored in sysbar, so
/// the kernel reaps the child and there is no exit status to wait for: the
/// helper's last line says how it went ("done", or why not).
fn run_helper(action: &str) -> Result<String, String> {
    let mut cmd = Command::new("sudo");
    cmd.args(["-n", HELPER, action]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    // The helper's shell must be able to wait for what it starts.
    unsafe {
        cmd.pre_exec(|| {
            libc::signal(libc::SIGCHLD, libc::SIG_DFL);
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|e| format!("sudo: {e}"))?;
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
        o => Err(last(&err).or(o).unwrap_or_else(|| "the helper said nothing".into())),
    }
}

fn disk_free() -> u64 {
    stats::disk("/").map_or(0, |(_, free)| free as u64)
}

/// Frees what a job names. Ok carries what to tell, e.g. "freed 7.3G".
pub fn run(job: &Job) -> Result<String, String> {
    match job {
        Job::Home(path) => {
            if !allowed(path) {
                return Err(format!("refused: {} is not a known cache", path.display()));
            }
            measure(path, true).map(|n| format!("freed {}", gib(n))).ok_or_else(|| format!("cannot open {}", path.display()))
        }
        Job::Root(action) => {
            let mem = |k: &str| meminfo().get(k).copied().unwrap_or(0);
            let before = match *action {
                "drop-caches" => mem("MemFree"),
                "zram-compact" => zram().map_or(0, |z| z.1),
                "swap-cycle" => swap_used(&meminfo()),
                _ => disk_free(),
            };
            let said = run_helper(action)?;
            Ok(match *action {
                "drop-caches" => format!("freed {}", gib(mem("MemFree").saturating_sub(before))),
                "zram-compact" => format!("freed {}", gib(before.saturating_sub(zram().map_or(0, |z| z.1)))),
                "swap-cycle" => format!("moved {} back into RAM", gib(before.saturating_sub(swap_used(&meminfo())))),
                "compact-memory" => "done".into(),
                "fstrim" => match said.parse::<u64>() {
                    Ok(n) => format!("{} handed back to the Mac", gib(n)),
                    Err(_) => "done".into(),
                },
                _ => format!("freed {}", gib(disk_free().saturating_sub(before))),
            })
        }
    }
}

/// Measures the disk on a worker thread and hands over the rows: as they
/// are found (false), then all of them (true).
pub fn spawn_scan(scanned: impl Fn(Vec<Item>, bool) + Send + 'static) {
    let _ = std::thread::Builder::new().name("sysbar-scan".into()).spawn(move || {
        background();
        let all = disk_items(helper_installed(), |part| scanned(part, false));
        scanned(all, true);
    });
}

/// Frees on a worker thread, then measures the disk again.
pub fn spawn_free(job: Job, freed: impl FnOnce(Result<String, String>) + Send + 'static, scanned: impl Fn(Vec<Item>, bool) + Send + 'static) {
    let _ = std::thread::Builder::new().name("sysbar-free".into()).spawn(move || {
        background();
        freed(run(&job));
        let all = disk_items(helper_installed(), |part| scanned(part, false));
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
        let said = run(&Job::Home(dir.clone())).unwrap();
        assert!(said.starts_with("freed "), "{said}");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        fs::remove_dir(&dir).unwrap();
        assert!(run(&Job::Home(home().join("Documents"))).is_err(), "only known caches");
    }

    #[test]
    fn swap_back_is_locked_when_it_does_not_fit() {
        let items = memory_items(true);
        let swap = items.iter().find(|i| i.key == "m:swap").unwrap();
        let m = meminfo();
        let (used, avail) = (swap_used(&m), m["MemAvailable"]);
        if used + SWAP_MARGIN > avail {
            assert!(swap.job.is_none(), "offered with {used} swapped and {avail} available");
        }
    }
}
