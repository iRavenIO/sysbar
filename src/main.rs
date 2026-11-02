//! sysbar: a thin system monitor row anchored under the Omarchy bar.
//!
//! One wlr-layer-shell surface, drawn in software into shared memory (no GPU),
//! refreshed every two seconds. A virtio GPU error in the kernel log turns the
//! GPU tile red and is said aloud once through `say` (susu).
//!
//! In an incident (a GPU error, or RAM, swap or memory pressure turning red) a
//! popup drops down with everything running, grouped, and offers to close
//! any of it that is safe to close. It must
//! work while the system is struggling, so it lives in this already running
//! process: nothing is started, nothing is waited on, all drawing is software,
//! the process memory is locked, and systemd's watchdog restarts a stuck loop.
//!
//! Hyprland stacks top-anchored layers in the order they were created, so the
//! row sits under the bar only while it is newer. When the bar comes back (a
//! shell restart or reload), Hyprland's event socket says so and the row is
//! made again, which puts it under the bar once more.
//!
//! `sysbar --show` opens the popup by hand (Super Alt Delete). Tab switches it
//! to Free up: memory and disk space that can be freed, with what each costs
//! (`sysbar --free`, Super Alt C). sysbar binds those keys itself, through
//! Hyprland's control socket, again after every config reload.

mod clean;
mod draw;
mod procs;
mod stats;

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixDatagram, UnixStream};
use std::process::Command;
use std::time::{Duration, Instant};

use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_compositor, delegate_layer, delegate_output, delegate_registry, delegate_seat, delegate_shm,
    output::{OutputHandler, OutputState},
    reexports::{
        calloop::{
            channel::{self, Channel},
            timer::{TimeoutAction, Timer},
            EventLoop,
        },
        calloop_wayland_source::WaylandSource,
    },
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{Capability, SeatHandler, SeatState},
    shell::{
        wlr_layer::{Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface, LayerSurfaceConfigure},
        WaylandSurface,
    },
    shm::{
        slot::{Buffer, SlotPool},
        Shm, ShmHandler,
    },
};
use wayland_client::{
    globals::registry_queue_init,
    protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
    Connection, Dispatch, QueueHandle, WEnum,
};

use draw::{Canvas, FreeView, Painter, PopupView, Theme, HISTORY, POPUP_H, POPUP_ROWS, POPUP_W};
use stats::{Collector, Metric};
use xkbcommon::xkb;

/// Row height in logical pixels.
const HEIGHT: u32 = 22;
/// The Omarchy bar's layer namespace; the row must be made after it.
const BAR_NAMESPACE: &str = "omarchy-bar";
/// The popup's title when it is opened by hand.
const SHOW_REASON: &str = "Everything running, heaviest first";

/// sysbar's own keys: keys as Hyprland's Lua writes them, then modmask and
/// key as `hyprctl binds` lists them, sysbar's argument, and a description.
const KEYS: &[(&str, u32, &str, &str, &str)] = &[
    ("SUPER + ALT + Delete", 72, "Delete", "--show", "System processes"),
    ("SUPER + ALT + BACKSPACE", 72, "BACKSPACE", "--show", "System processes"),
    ("SUPER + ALT + C", 72, "C", "--free", "Free up memory and disk"),
];

/// What the side threads tell the event loop.
enum Note {
    /// The bar's layer opened again.
    BarOpened,
    /// `sysbar --show` asked for the popup.
    Show,
    /// `sysbar --free` asked for the Free up list.
    Free,
    /// Disk rows: those measured so far, or (true) all of them.
    Scanned(Vec<clean::Item>, bool),
    /// Freeing finished: what to tell, or why it failed.
    Freed(Result<String, String>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    /// Everything running, as a tree.
    Running,
    /// Memory and disk space that can be freed.
    Free,
}
const TICK: Duration = Duration::from_secs(2);
/// Do not repeat the spoken GPU warning more often than this.
const SAY_EVERY: Duration = Duration::from_secs(600);
const SAY_TEXT: &str = "Warning: the virtual GPU just reported an error. Linux may freeze in the next few minutes. Save your work now.";
/// After "not now", the popup stays away this long.
const SNOOZE: Duration = Duration::from_secs(300);
/// An app asked to quit is ended by force after this.
const GRACE: Duration = Duration::from_secs(3);

// Linux input key codes (the compositor sends these raw; no keymap is needed).
const KEY_ESC: u32 = 1;
const KEY_BACKSPACE: u32 = 14;
const KEY_TAB: u32 = 15;
const KEY_ENTER: u32 = 28;
const KEY_KPENTER: u32 = 96;
const KEY_UP: u32 = 103;
const KEY_DOWN: u32 = 108;
const KEY_LEFT: u32 = 105;
const KEY_RIGHT: u32 = 106;
const KEY_HOME: u32 = 102;
const KEY_END: u32 = 107;
const KEY_PAGEUP: u32 = 104;
const KEY_PAGEDOWN: u32 = 109;
const BTN_LEFT: u32 = 0x110;

struct Popup {
    layer: LayerSurface,
    configured: bool,
    buffer: Option<Buffer>,
    reason: String,
    view: View,
    snap: procs::Snapshot,
    /// Keys of the open groups.
    open: HashSet<String>,
    /// The Free up rows.
    items: Vec<clean::Item>,
    /// The selected row, by index into the rows in view and by key, so it
    /// stays on the same thing when the list is scanned again.
    sel: usize,
    sel_key: Option<String>,
    /// First row in view.
    scroll: usize,
    armed: bool,
    /// Why Enter did nothing on the selected row (it is locked, say).
    note: Option<String>,
    /// Opened by hand: closing it starts no snooze.
    manual: bool,
}

/// A job that needs root, waiting for the password.
struct Asking {
    key: String,
    name: String,
    job: clean::Job,
    password: String,
}

struct Closing {
    key: String,
    name: String,
    acts: Vec<procs::Act>,
    pids: Vec<procs::Pid>,
    since: Instant,
}

struct App {
    registry_state: RegistryState,
    output_state: OutputState,
    seat_state: SeatState,
    compositor: CompositorState,
    layer_shell: LayerShell,
    shm: Shm,
    layer: LayerSurface,
    pool: SlotPool,
    buffer: Option<Buffer>,
    width: u32,
    scale: i32,
    configured: bool,
    collector: Collector,
    metrics: Vec<Metric>,
    history: Vec<Vec<Vec<f32>>>,
    painter: Painter,
    theme: Theme,
    ticks: u64,
    last_say: Option<Instant>,
    popup: Option<Popup>,
    snooze_until: Option<Instant>,
    scanner: procs::Scanner,
    closing: Vec<Closing>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    pointer_in_popup: bool,
    /// The popup row under the pointer.
    hovered: Option<usize>,
    /// The code is locked in RAM.
    locked: bool,
    /// Everything is locked in RAM (needs the raised limit from sysbar-boost).
    locked_all: bool,
    /// The lock limit the last whole lock was tried with.
    tried_limit: u64,
    /// Where workers send their results.
    notes: channel::Sender<Note>,
    /// The disk rows of Free up, once measured.
    disk: Option<Vec<clean::Item>>,
    scanning: bool,
    /// What is being freed: key and name. One thing at a time.
    freeing: Option<(String, String)>,
    /// How the last freeing went.
    free_msg: Option<String>,
    /// Waiting for the password of a root job.
    asking: Option<Asking>,
    /// The keyboard's keymap, for typing the password.
    xkb_state: Option<xkb::State>,
    exit: bool,
}

/// The keys of the rows in view, in order.
fn row_keys(p: &Popup) -> Vec<String> {
    match p.view {
        View::Running => p.snap.rows(&p.open).iter().map(|r| r.node.key.clone()).collect(),
        View::Free => p.items.iter().map(|i| i.key.clone()).collect(),
    }
}

/// The first row in view, moved only as far as needed to show `sel`.
fn keep_in_view(sel: usize, scroll: usize, rows: usize) -> usize {
    let scroll = scroll.min(rows.saturating_sub(POPUP_ROWS));
    if sel < scroll {
        sel
    } else if sel >= scroll + POPUP_ROWS {
        sel + 1 - POPUP_ROWS
    } else {
        scroll
    }
}

/// The row's layer surface: a full-width strip at the top that windows keep clear of.
fn create_row(compositor: &CompositorState, layer_shell: &LayerShell, qh: &QueueHandle<App>) -> LayerSurface {
    let surface = compositor.create_surface(qh);
    let layer = layer_shell.create_layer_surface(qh, surface, Layer::Top, Some("sysbar"), None);
    layer.set_anchor(Anchor::TOP | Anchor::LEFT | Anchor::RIGHT);
    layer.set_size(0, HEIGHT);
    layer.set_exclusive_zone(HEIGHT as i32);
    layer.set_keyboard_interactivity(KeyboardInteractivity::None);
    layer.commit();
    layer
}

/// Follows Hyprland's event socket on its own thread and sends a message each
/// time the bar's layer opens. Binds sysbar's keys on connecting and after
/// every config reload (a reload drops them). Reconnects after a lost socket;
/// without Hyprland it just ends, and the row stays where it is.
fn watch_hyprland(tx: channel::Sender<Note>) {
    let dir = match (std::env::var("XDG_RUNTIME_DIR"), std::env::var("HYPRLAND_INSTANCE_SIGNATURE")) {
        (Ok(run), Ok(sig)) => format!("{run}/hypr/{sig}"),
        _ => return,
    };
    let (events, ctl) = (format!("{dir}/.socket2.sock"), format!("{dir}/.socket.sock"));
    let want = format!("openlayer>>{BAR_NAMESPACE}");
    std::thread::spawn(move || loop {
        if let Ok(stream) = UnixStream::connect(&events) {
            register_keys(&ctl);
            for line in BufReader::new(stream).lines() {
                let Ok(line) = line else { break };
                if line == want && tx.send(Note::BarOpened).is_err() {
                    return;
                }
                if line.starts_with("configreloaded>>") {
                    register_keys(&ctl);
                }
            }
        }
        std::thread::sleep(Duration::from_secs(5));
    });
}

/// One request to Hyprland's control socket, and its answer.
fn hypr_request(ctl: &str, msg: &str) -> Option<String> {
    let mut s = UnixStream::connect(ctl).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    s.set_write_timeout(Some(Duration::from_secs(2))).ok()?;
    s.write_all(msg.as_bytes()).ok()?;
    let mut out = String::new();
    s.read_to_string(&mut out).ok()?;
    Some(out)
}

fn lua_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Binds sysbar's keys through Hyprland's Lua `eval`, each only when that key
/// is not bound yet (by bindings.lua, say), so nothing is bound twice. Nothing
/// is written to a config file. SYSBAR_KEYS=none turns it off.
fn register_keys(ctl: &str) {
    if std::env::var("SYSBAR_KEYS").is_ok_and(|v| v == "none") {
        return;
    }
    let Some(binds) = hypr_request(ctl, "/binds") else { return };
    let mut taken = HashSet::new();
    let mut modmask = None;
    for line in binds.lines().map(str::trim) {
        if let Some(m) = line.strip_prefix("modmask: ") {
            modmask = m.parse::<u32>().ok();
        } else if let (Some(k), Some(m)) = (line.strip_prefix("key: "), modmask) {
            taken.insert((m, k.to_lowercase()));
        }
    }
    // After an install over it, the running file's name ends in " (deleted)".
    let exe = std::env::current_exe().map(|p| p.to_string_lossy().trim_end_matches(" (deleted)").to_string()).unwrap_or_else(|_| "sysbar".into());
    for (keys, mask, key, arg, desc) in KEYS {
        if taken.contains(&(*mask, key.to_lowercase())) {
            continue;
        }
        let cmd = format!("'{}' {arg}", exe.replace('\'', r"'\''"));
        let lua = format!("hl.bind({}, hl.dsp.exec_cmd({}), {{ description = {} }})", lua_str(keys), lua_str(&cmd), lua_str(desc));
        match hypr_request(ctl, &format!("/eval {lua}")) {
            Some(r) if r.trim() == "ok" => eprintln!("sysbar: bound {keys}"),
            r => eprintln!("sysbar: could not bind {keys}: {}", r.unwrap_or_default().trim()),
        }
    }
}

/// The abstract socket `sysbar --show` writes to, one per user.
fn show_addr() -> std::io::Result<SocketAddr> {
    SocketAddr::from_abstract_name(format!("sysbar-{}", unsafe { libc::getuid() }).as_bytes())
}

/// Waits on its own thread for `sysbar --show` and `--free`; all they can do
/// is open the popup.
fn watch_show(tx: channel::Sender<Note>) {
    let Ok(sock) = show_addr().and_then(|a| UnixDatagram::bind_addr(&a)) else {
        eprintln!("sysbar: show socket: {}", std::io::Error::last_os_error());
        return;
    };
    std::thread::spawn(move || {
        let mut buf = [0u8; 16];
        while let Ok(n) = sock.recv(&mut buf) {
            let note = match &buf[..n] {
                b"show" => Note::Show,
                b"free" => Note::Free,
                _ => continue,
            };
            if tx.send(note).is_err() {
                return;
            }
        }
    });
}

/// Keeps sysbar's code (and the libraries it runs) in RAM, so it still answers
/// when memory runs out. Under pressure the kernel drops file-backed code pages
/// first; reading them back is what makes a starved desktop freeze. Data stays
/// unlocked: it fits the 8 MB lock limit only without it, and goes to zram at worst.
fn lock_code() {
    let maps = std::fs::read_to_string("/proc/self/maps").unwrap_or_default();
    let mut locked = 0usize;
    for line in maps.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 6 || f[1] != "r-xp" || !f[5].starts_with('/') {
            continue;
        }
        let Some((a, b)) = f[0].split_once('-') else { continue };
        let (Ok(a), Ok(b)) = (usize::from_str_radix(a, 16), usize::from_str_radix(b, 16)) else { continue };
        if unsafe { libc::mlock(a as *const libc::c_void, b - a) } == 0 {
            locked += b - a;
        } else {
            eprintln!("sysbar: could not lock {}: {}", f[5], std::io::Error::last_os_error());
        }
    }
    eprintln!("sysbar: locked {} KB of code in RAM", locked / 1024);
}

/// The lock limit every user gets; sysbar-boost raises sysbar's above it.
const DEFAULT_MEMLOCK: u64 = 8 << 20;

fn memlock_limit() -> u64 {
    let mut r = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    if unsafe { libc::getrlimit(libc::RLIMIT_MEMLOCK, &mut r) } != 0 {
        return 0;
    }
    r.rlim_cur as u64
}

/// Locks all of sysbar's memory, now and later, so nothing it needs in an
/// incident can be paged out. Pages are locked as they are first touched
/// (MCL_ONFAULT), so reserved but unused space costs no RAM.
fn lock_all() -> bool {
    let ok = unsafe { libc::mlockall(libc::MCL_CURRENT | libc::MCL_FUTURE | libc::MCL_ONFAULT) } == 0;
    if ok {
        eprintln!("sysbar: all memory locked in RAM");
    } else {
        eprintln!("sysbar: could not lock all memory: {}", std::io::Error::last_os_error());
    }
    ok
}

/// Tells systemd we are alive (Type=notify with WatchdogSec). Never blocks.
fn sd_notify(msg: &str) {
    let Ok(path) = std::env::var("NOTIFY_SOCKET") else { return };
    let addr = match path.strip_prefix('@') {
        Some(name) => SocketAddr::from_abstract_name(name.as_bytes()),
        None => SocketAddr::from_pathname(&path),
    };
    if let (Ok(sock), Ok(addr)) = (UnixDatagram::unbound(), addr) {
        let _ = sock.set_nonblocking(true);
        let _ = sock.send_to_addr(msg.as_bytes(), &addr);
    }
}

impl App {
    fn tick(&mut self, qh: &QueueHandle<Self>) {
        sd_notify("WATCHDOG=1");
        self.ticks += 1;
        if self.ticks % 30 == 0 {
            self.theme = Theme::load();
        }
        self.metrics = self.collector.sample();
        self.history.resize_with(self.metrics.len(), Vec::new);
        for (h, m) in self.history.iter_mut().zip(&self.metrics) {
            if h.len() == HISTORY {
                h.remove(0);
            }
            h.push(m.series.clone());
        }
        if self.collector.gpu_new > 0 && self.last_say.map_or(true, |t| t.elapsed() >= SAY_EVERY) {
            self.last_say = Some(Instant::now());
            // Detached: never block drawing on speech.
            let _ = Command::new("say").arg(SAY_TEXT).spawn();
        }

        self.closing.retain(|c| {
            if !procs::any_alive(&c.pids) {
                return false;
            }
            if c.since.elapsed() >= GRACE {
                procs::kill(&c.acts);
                return false;
            }
            true
        });

        if let Some(reason) = self.incident() {
            if self.popup.is_none() && self.snooze_until.map_or(true, |t| Instant::now() >= t) {
                self.open_popup(qh, reason);
            } else if let Some(p) = self.popup.as_mut() {
                p.reason = reason;
                p.manual = false;
            }
        }
        if self.popup.is_some() {
            self.refresh();
            self.draw_popup();
        }
        self.draw(qh);

        if self.configured && !self.locked_all {
            let limit = memlock_limit();
            if limit > DEFAULT_MEMLOCK && limit != self.tried_limit {
                self.tried_limit = limit;
                self.locked_all = lock_all();
            }
            if !self.locked_all && !self.locked {
                self.locked = true;
                lock_code();
            }
        }
    }

    /// Why the popup should open now, if it should.
    fn incident(&self) -> Option<String> {
        if self.collector.gpu_new > 0 {
            return Some("GPU error: the desktop may freeze soon".into());
        }
        self.collector.mem_incident.clone()
    }

    fn open_popup(&mut self, qh: &QueueHandle<Self>, reason: String) {
        let surface = self.compositor.create_surface(qh);
        let layer = self.layer_shell.create_layer_surface(qh, surface, Layer::Overlay, Some("sysbar-popup"), None);
        layer.set_anchor(Anchor::TOP);
        layer.set_size(POPUP_W, POPUP_H);
        layer.set_exclusive_zone(0);
        layer.set_margin(6, 0, 0, 0);
        layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        layer.wl_surface().set_buffer_scale(self.scale.max(1));
        layer.commit();
        self.scanner.reset();
        self.popup = Some(Popup {
            layer,
            configured: false,
            buffer: None,
            reason,
            view: View::Running,
            snap: procs::Snapshot::empty(),
            open: HashSet::new(),
            items: Vec::new(),
            sel: 0,
            sel_key: None,
            scroll: 0,
            armed: false,
            note: None,
            manual: false,
        });
        self.refresh();
    }

    /// Opens the popup by hand on `view`, snooze or not; an open one switches
    /// to it.
    fn show(&mut self, qh: &QueueHandle<Self>, view: View) {
        if self.popup.is_none() {
            self.open_popup(qh, SHOW_REASON.into());
            if let Some(p) = self.popup.as_mut() {
                p.manual = true;
            }
        }
        if self.popup.as_ref().is_some_and(|p| p.view != view) {
            self.switch_view();
        }
    }

    /// Tab: from the process list to Free up and back.
    fn switch_view(&mut self) {
        self.cancel_asking();
        let Some(p) = self.popup.as_mut() else { return };
        p.view = match p.view {
            View::Running => View::Free,
            View::Free => View::Running,
        };
        p.sel = 0;
        p.sel_key = None;
        p.scroll = 0;
        p.armed = false;
        p.note = None;
        if p.view == View::Free {
            self.free_msg = None;
            self.scan_disk();
        } else {
            // CPU shares would average over the time spent away.
            self.scanner.reset();
        }
        self.refresh();
        self.draw_popup();
    }

    /// Measures the disk on a worker; the rows arrive as Note::Scanned.
    fn scan_disk(&mut self) {
        if self.scanning || self.freeing.is_some() {
            return;
        }
        self.scanning = true;
        let tx = self.notes.clone();
        clean::spawn_scan(move |items, done| {
            let _ = tx.send(Note::Scanned(items, done));
        });
    }

    fn scanned(&mut self, items: Vec<clean::Item>, done: bool) {
        self.disk = Some(items);
        self.scanning = !done;
        self.refresh();
        self.draw_popup();
    }

    fn freed(&mut self, result: Result<String, String>) {
        let Some((key, name)) = self.freeing.take() else { return };
        // Gone until the disk is measured again, which follows by itself.
        if let Some(d) = self.disk.as_mut() {
            d.retain(|i| i.key != key);
        }
        self.scanning = true;
        match &result {
            Ok(m) => eprintln!("sysbar: freed {name}: {m}"),
            Err(e) => eprintln!("sysbar: {name} not freed: {e}"),
        }
        self.free_msg = Some(match result {
            Ok(m) => format!("{name}: {m}"),
            Err(e) => format!("{name}: not freed: {e}"),
        });
        self.refresh();
        self.draw_popup();
    }

    /// The Free up rows: memory read now, the disk as last measured.
    fn free_items(&self) -> Vec<clean::Item> {
        let mut items = clean::memory_items();
        items.extend(self.disk.iter().flatten().cloned());
        if let Some((key, _)) = &self.freeing {
            for it in items.iter_mut().filter(|i| &i.key == key) {
                it.lock("being freed\u{2026}");
            }
        }
        items
    }

    fn dismiss(&mut self) {
        self.cancel_asking();
        let manual = self.popup.as_ref().is_some_and(|p| p.manual);
        self.popup = None;
        self.pointer_in_popup = false;
        self.hovered = None;
        if !manual {
            self.snooze_until = Some(Instant::now() + SNOOZE);
        }
    }

    /// Reads the rows of the view again, keeping the selection on the same thing.
    fn refresh(&mut self) {
        let Some(view) = self.popup.as_ref().map(|p| p.view) else { return };
        let items = (view == View::Free).then(|| self.free_items());
        let Some(p) = self.popup.as_mut() else { return };
        match items {
            Some(items) => p.items = items,
            None => {
                let closing: Vec<String> = self.closing.iter().map(|c| c.key.clone()).collect();
                p.snap = self.scanner.scan(&closing);
            }
        }
        let keys = row_keys(p);
        match p.sel_key.as_ref().and_then(|k| keys.iter().position(|r| r == k)) {
            Some(i) => p.sel = i,
            None => {
                p.sel = p.sel.min(keys.len().saturating_sub(1));
                p.sel_key = keys.get(p.sel).cloned();
                p.armed = false;
            }
        }
        p.scroll = keep_in_view(p.sel, p.scroll, keys.len());
    }

    /// First Enter arms the selected row, the second closes it. A locked row
    /// says why instead.
    fn choose(&mut self) {
        if self.popup.as_ref().is_some_and(|p| p.view == View::Free) {
            return self.choose_free();
        }
        let Some(p) = self.popup.as_mut() else { return };
        let rows = p.snap.rows(&p.open);
        let Some(n) = rows.get(p.sel).map(|r| r.node) else { return };
        match &n.close {
            None => p.note = Some(format!("Locked: {}", n.why)),
            Some(_) if !p.armed => p.armed = true,
            Some(acts) => {
                procs::terminate(acts);
                self.closing.push(Closing { key: n.key.clone(), name: n.name.clone(), acts: acts.clone(), pids: n.pids.clone(), since: Instant::now() });
                p.armed = false;
            }
        }
        if !p.armed && p.note.is_none() {
            self.refresh();
        }
        self.draw_popup();
    }

    /// The same in Free up: the second Enter frees the row, on a worker.
    fn choose_free(&mut self) {
        let busy = self.freeing.is_some();
        let Some(p) = self.popup.as_mut() else { return };
        let Some(it) = p.items.get(p.sel) else { return };
        match (&it.job, busy, p.armed) {
            (None, _, _) => p.note = Some(format!("Locked: {}", it.why)),
            (Some(_), true, _) => p.note = Some("Wait: one thing is freed at a time".into()),
            (Some(_), false, false) => p.armed = true,
            (Some(job), false, true) => {
                let (key, name, job) = (it.key.clone(), it.name.clone(), job.clone());
                p.armed = false;
                self.free_msg = None;
                if job.needs_root() && !clean::helper_installed() {
                    // Root, and no password-free helper: ask for the password first.
                    self.asking = Some(Asking { key, name, job, password: String::new() });
                } else {
                    self.start_free(key, name, job, clean::Auth::None);
                }
            }
        }
        self.draw_popup();
    }

    /// Frees on a worker; the result arrives as Note::Freed.
    fn start_free(&mut self, key: String, name: String, job: clean::Job, auth: clean::Auth) {
        eprintln!("sysbar: freeing {name}");
        self.freeing = Some((key, name));
        let (a, b) = (self.notes.clone(), self.notes.clone());
        clean::spawn_free(
            job,
            auth,
            move |r| {
                let _ = a.send(Note::Freed(r));
            },
            move |items, done| {
                let _ = b.send(Note::Scanned(items, done));
            },
        );
        self.refresh();
    }

    /// A key while the password is asked for: Enter runs the job with it,
    /// Esc gives up, Backspace takes a letter back, anything else is typed.
    fn password_key(&mut self, key: u32) {
        let Some(a) = self.asking.as_mut() else { return };
        match key {
            KEY_ESC => self.cancel_asking(),
            KEY_ENTER | KEY_KPENTER if !a.password.is_empty() => {
                let Some(mut a) = self.asking.take() else { return };
                let password = std::mem::take(&mut a.password);
                self.start_free(a.key.clone(), a.name.clone(), a.job.clone(), clean::Auth::Password(password));
            }
            KEY_BACKSPACE => {
                a.password.pop();
            }
            _ => {
                let typed = self.xkb_state.as_ref().map(|st| st.key_get_utf8(xkb::Keycode::new(key + 8))).unwrap_or_default();
                a.password.extend(typed.chars().filter(|c| !c.is_control()));
            }
        }
        self.draw_popup();
    }

    fn cancel_asking(&mut self) {
        if let Some(mut a) = self.asking.take() {
            clean::wipe(&mut a.password);
        }
    }

    fn select(&mut self, i: usize) {
        let Some(p) = self.popup.as_mut() else { return };
        let keys = row_keys(p);
        let i = i.min(keys.len().saturating_sub(1));
        if i != p.sel {
            p.sel = i;
            p.sel_key = keys.get(i).cloned();
            p.armed = false;
            p.note = None;
        }
        p.scroll = keep_in_view(p.sel, p.scroll, keys.len());
        self.draw_popup();
    }

    fn step(&mut self, by: isize) {
        let Some(sel) = self.popup.as_ref().map(|p| p.sel) else { return };
        self.select(sel.saturating_add_signed(by));
    }

    /// Right: open the selected group, or go into it when it is open.
    /// Left: fold it, or go to the group it is in.
    fn open_fold(&mut self, open: bool) {
        let Some(p) = self.popup.as_mut().filter(|p| p.view == View::Running) else { return };
        let rows = p.snap.rows(&p.open);
        let Some(r) = rows.get(p.sel) else { return };
        let (key, depth, has_children, is_open) = (r.node.key.clone(), r.depth, !r.node.children.is_empty(), r.open);
        let parent = rows[..p.sel].iter().rposition(|q| q.depth + 1 == depth);
        drop(rows);
        match (open, has_children, is_open) {
            (true, true, false) => {
                p.open.insert(key);
            }
            (true, true, true) => return self.step(1),
            (false, true, true) => {
                p.open.remove(&key);
            }
            (false, _, _) => {
                if let Some(i) = parent {
                    return self.select(i);
                }
            }
            _ => {}
        }
        p.armed = false;
        p.note = None;
        self.draw_popup();
    }

    /// A click selects a row; a click on the selected row opens or folds it.
    fn click(&mut self) {
        let Some(i) = self.hovered else { return };
        let Some(p) = self.popup.as_ref() else { return };
        let i = p.scroll + i;
        if i == p.sel && p.view == View::Running {
            let is_open = p.snap.rows(&p.open).get(i).is_some_and(|r| r.open);
            self.open_fold(!is_open);
        } else if i == p.sel && self.asking.is_none() {
            // Free up: a click on the selected row is Enter.
            self.choose();
        } else {
            self.select(i);
        }
    }

    fn hover(&mut self, y: f64) {
        if !self.pointer_in_popup {
            return;
        }
        let in_view = self.popup.as_ref().map_or(0, |p| row_keys(p).len().saturating_sub(p.scroll).min(POPUP_ROWS));
        self.hovered = draw::popup_row_at(y, in_view);
    }

    /// Makes the row again so it is stacked under a bar that was just made.
    fn remake_row(&mut self, qh: &QueueHandle<Self>) {
        self.layer = create_row(&self.compositor, &self.layer_shell, qh);
        self.buffer = None;
        self.configured = false;
    }

    fn draw(&mut self, _qh: &QueueHandle<Self>) {
        if !self.configured || self.width == 0 {
            return;
        }
        let s = self.scale.max(1);
        let (w, h) = (self.width as i32 * s, HEIGHT as i32 * s);
        let Ok((buffer, data)) = self.pool.create_buffer(w, h, w * 4, wl_shm::Format::Argb8888) else { return };
        let blink = self.ticks % 2 == 0;
        let mut cv = Canvas { buf: data, w, h };
        draw::render(&mut cv, &mut self.painter, &self.theme, &self.metrics, &self.history, s, blink);

        let surface = self.layer.wl_surface();
        surface.set_buffer_scale(s);
        surface.damage_buffer(0, 0, w, h);
        if buffer.attach_to(surface).is_ok() {
            self.layer.commit();
            self.buffer = Some(buffer);
        }
    }

    fn draw_popup(&mut self) {
        let s = self.scale.max(1);
        let Some(p) = self.popup.as_mut() else { return };
        if !p.configured {
            return;
        }
        let (w, h) = (POPUP_W as i32 * s, POPUP_H as i32 * s);
        let Ok((buffer, data)) = self.pool.create_buffer(w, h, w * 4, wl_shm::Format::Argb8888) else { return };
        let mut cv = Canvas { buf: data, w, h };
        if p.view == View::Free {
            let status = match (&self.asking, &self.freeing, &p.note, &self.free_msg) {
                (Some(a), _, _, _) => format!("{} needs root. Password: {}_   Enter runs it, Esc cancels", a.name, "\u{2022}".repeat(a.password.chars().count())),
                (None, Some((_, name)), _, _) => format!("Freeing {name}\u{2026}"),
                (None, None, Some(note), _) => note.clone(),
                (None, None, None, Some(msg)) => msg.clone(),
                _ => String::new(),
            };
            let ram_free = stats::meminfo().map_or(0, |(_, avail, _, _)| (avail * (1u64 << 30) as f64) as u64);
            let disk_free = stats::disk("/").map_or(0, |(_, free)| free as u64);
            let view = FreeView { items: &p.items, sel: p.sel, scroll: p.scroll, armed: p.armed, measured: self.disk.is_some() && !self.scanning, ram_free, disk_free, password: !clean::helper_installed(), status: &status };
            draw::render_free(&mut cv, &mut self.painter, &self.theme, &view, s);
        } else {
            let status = match (self.closing.last(), &p.note) {
                (Some(c), _) => format!("Closing {}\u{2026}", c.name),
                (None, Some(note)) => note.clone(),
                _ => String::new(),
            };
            let rows = p.snap.rows(&p.open);
            let view = PopupView { reason: &p.reason, rows: &rows, ram: p.snap.ram, cpu: p.snap.cpu, sel: p.sel, scroll: p.scroll, armed: p.armed, status: &status };
            draw::render_popup(&mut cv, &mut self.painter, &self.theme, &view, s);
        }

        let surface = p.layer.wl_surface();
        surface.set_buffer_scale(s);
        surface.damage_buffer(0, 0, w, h);
        if buffer.attach_to(surface).is_ok() {
            p.layer.commit();
            p.buffer = Some(buffer);
        }
    }

    fn is_popup(&self, surface: &wl_surface::WlSurface) -> bool {
        self.popup.as_ref().is_some_and(|p| p.layer.wl_surface() == surface)
    }
}

impl CompositorHandler for App {
    fn scale_factor_changed(&mut self, _: &Connection, qh: &QueueHandle<Self>, _: &wl_surface::WlSurface, new_factor: i32) {
        if new_factor != self.scale {
            self.scale = new_factor;
            self.draw(qh);
            self.draw_popup();
        }
    }
    fn transform_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: wl_output::Transform) {}
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}
    fn surface_enter(&mut self, _: &Connection, qh: &QueueHandle<Self>, _: &wl_surface::WlSurface, output: &wl_output::WlOutput) {
        if let Some(info) = self.output_state.info(output) {
            if info.scale_factor != self.scale {
                self.scale = info.scale_factor;
                self.draw(qh);
                self.draw_popup();
            }
        }
    }
    fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl LayerShellHandler for App {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        if self.is_popup(layer.wl_surface()) {
            self.cancel_asking();
            self.popup = None;
        } else {
            self.exit = true;
        }
    }
    fn configure(&mut self, _: &Connection, qh: &QueueHandle<Self>, layer: &LayerSurface, configure: LayerSurfaceConfigure, _: u32) {
        if self.is_popup(layer.wl_surface()) {
            if let Some(p) = self.popup.as_mut() {
                p.configured = true;
            }
            self.draw_popup();
            return;
        }
        self.width = configure.new_size.0;
        self.configured = true;
        self.draw(qh);
    }
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
    fn new_capability(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat, capability: Capability) {
        if capability == Capability::Keyboard && self.keyboard.is_none() {
            self.keyboard = Some(seat.get_keyboard(qh, ()));
        }
        if capability == Capability::Pointer && self.pointer.is_none() {
            self.pointer = Some(seat.get_pointer(qh, ()));
        }
    }
    fn remove_capability(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat, capability: Capability) {
        if capability == Capability::Keyboard {
            if let Some(k) = self.keyboard.take() {
                k.release();
            }
        }
        if capability == Capability::Pointer {
            if let Some(p) = self.pointer.take() {
                p.release();
            }
        }
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for App {
    fn event(app: &mut Self, _: &wl_keyboard::WlKeyboard, event: wl_keyboard::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        // Keys reach us only while the popup has keyboard focus. The keymap
        // turns them into letters for the password; the keys below are raw
        // codes and need none.
        let key = match event {
            wl_keyboard::Event::Keymap { format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1), fd, size } => {
                let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
                if let Ok(Some(km)) = unsafe { xkb::Keymap::new_from_fd(&ctx, fd, size as usize, xkb::KEYMAP_FORMAT_TEXT_V1, xkb::KEYMAP_COMPILE_NO_FLAGS) } {
                    app.xkb_state = Some(xkb::State::new(&km));
                }
                return;
            }
            wl_keyboard::Event::Modifiers { mods_depressed, mods_latched, mods_locked, group, .. } => {
                if let Some(st) = app.xkb_state.as_mut() {
                    st.update_mask(mods_depressed, mods_latched, mods_locked, 0, 0, group);
                }
                return;
            }
            wl_keyboard::Event::Key { key, state: WEnum::Value(wl_keyboard::KeyState::Pressed), .. } => key,
            _ => return,
        };
        if app.popup.is_none() {
            return;
        }
        if app.asking.is_some() {
            return app.password_key(key);
        }
        let page = POPUP_ROWS as isize - 1;
        match key {
            KEY_ESC => app.dismiss(),
            KEY_TAB => app.switch_view(),
            KEY_ENTER | KEY_KPENTER => app.choose(),
            KEY_UP => app.step(-1),
            KEY_DOWN => app.step(1),
            KEY_PAGEUP => app.step(-page),
            KEY_PAGEDOWN => app.step(page),
            KEY_HOME => app.select(0),
            KEY_END => app.select(usize::MAX),
            KEY_RIGHT => app.open_fold(true),
            KEY_LEFT => app.open_fold(false),
            _ => {}
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for App {
    fn event(app: &mut Self, _: &wl_pointer::WlPointer, event: wl_pointer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            wl_pointer::Event::Enter { surface, surface_y, .. } => {
                app.pointer_in_popup = app.is_popup(&surface);
                app.hover(surface_y);
            }
            wl_pointer::Event::Leave { .. } => {
                app.pointer_in_popup = false;
                app.hovered = None;
            }
            wl_pointer::Event::Motion { surface_y, .. } => app.hover(surface_y),
            wl_pointer::Event::Axis { axis: WEnum::Value(wl_pointer::Axis::VerticalScroll), value, .. } if app.pointer_in_popup => {
                app.step(if value > 0.0 { 3 } else { -3 });
            }
            wl_pointer::Event::Button { button: BTN_LEFT, state: WEnum::Value(wl_pointer::ButtonState::Pressed), .. } => {
                if app.pointer_in_popup {
                    app.click();
                }
            }
            _ => {}
        }
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

delegate_compositor!(App);
delegate_output!(App);
delegate_shm!(App);
delegate_layer!(App);
delegate_seat!(App);
delegate_registry!(App);

fn load_font() -> ab_glyph::FontVec {
    let path = std::env::var("SYSBAR_FONT").ok().or_else(|| {
        let out = Command::new("fc-match").args(["-f", "%{file}", "monospace"]).output().ok()?;
        String::from_utf8(out.stdout).ok().filter(|p| !p.is_empty())
    });
    let data = path.and_then(|p| std::fs::read(p).ok()).expect("sysbar: no font found (set SYSBAR_FONT)");
    ab_glyph::FontVec::try_from_vec(data).expect("sysbar: font did not load")
}

fn main() {
    // `sysbar --once`: print one sample and exit (no Wayland needed).
    if std::env::args().any(|a| a == "--once") {
        let mut c = Collector::new();
        c.sample();
        std::thread::sleep(Duration::from_secs(1));
        for m in c.sample() {
            println!("{:<8} {:<16} {:?} {:?}", m.label, m.value, m.series, m.level);
        }
        println!("kmsg records read: {}", c.kmsg_records);
        return;
    }
    // `sysbar --apps`: the popup's tree, all open ("x" marks what may be closed).
    if std::env::args().any(|a| a == "--apps") {
        let mut s = procs::Scanner::new();
        s.scan(&[]);
        std::thread::sleep(Duration::from_secs(1));
        let snap = s.scan(&[]);
        fn all(nodes: &[procs::Node], open: &mut HashSet<String>) {
            for n in nodes {
                open.insert(n.key.clone());
                all(&n.children, open);
            }
        }
        let mut open = HashSet::new();
        if std::env::args().any(|a| a == "--all") {
            all(&snap.roots, &mut open);
        } else {
            open.extend(snap.roots.iter().map(|n| n.key.clone()));
        }
        for r in snap.rows(&open) {
            let n = r.node;
            let mark = if n.close.is_some() { "x" } else { " " };
            let name = format!("{}{}", "  ".repeat(r.depth), n.name);
            println!("{mark} {name:<40} {:>4}p {:>6}M {:>5.1}%{}{}", n.procs, n.ram >> 20, n.cpu.unwrap_or(0.0), if n.root { " root" } else { "" }, if n.agents > 0 { format!(" agents={}", n.agents) } else { String::new() });
        }
        println!("  {:<40} {:>5} {:>6}M {:>5.1}%", "total (as the bar)", "", snap.ram >> 20, snap.cpu.unwrap_or(0.0));
        return;
    }

    // `sysbar --freeable`: the Free up rows ("x" marks what may be freed).
    if std::env::args().any(|a| a == "--freeable") {
        let mut items = clean::memory_items();
        items.extend(clean::disk_items(|_| {}));
        for it in items {
            let mark = if it.job.is_some() { "x" } else { " " };
            let size = it.size.map_or(String::new(), clean::gib);
            let note = if it.job.is_some() { it.cost } else { format!("locked: {}", it.why) };
            let root = if it.job.as_ref().is_some_and(|j| j.needs_root()) { " (root)" } else { "" };
            println!("{mark} {:<4} {:<40} {size:>7}  {note}{root}", if it.kind == clean::Kind::Memory { "RAM" } else { "DISK" }, it.name);
            for part in &it.parts {
                println!("         - {part}");
            }
        }
        return;
    }

    // `sysbar --show` / `--free`: ask the running sysbar to open the popup.
    for (arg, msg) in [("--show", b"show"), ("--free", b"free")] {
        if std::env::args().any(|a| a == arg) {
            let sent = show_addr().and_then(|a| UnixDatagram::unbound()?.send_to_addr(msg, &a));
            if let Err(e) = sent {
                eprintln!("sysbar: is sysbar running? {e}");
                std::process::exit(1);
            }
            return;
        }
    }

    // One malloc arena: the side threads then reserve no 64 MB arenas of their
    // own, which keeps the whole-memory lock small.
    unsafe { libc::mallopt(libc::M_ARENA_MAX, 1) };

    let conn = Connection::connect_to_env().expect("sysbar: no Wayland display");
    let (globals, event_queue) = registry_queue_init::<App>(&conn).expect("sysbar: registry");
    let qh = event_queue.handle();

    let compositor = CompositorState::bind(&globals, &qh).expect("sysbar: wl_compositor missing");
    let layer_shell = LayerShell::bind(&globals, &qh).expect("sysbar: layer shell missing");
    let shm = Shm::bind(&globals, &qh).expect("sysbar: wl_shm missing");

    let layer = create_row(&compositor, &layer_shell, &qh);

    // Room for the row and the popup, so an incident needs no new memory to draw.
    let pool = SlotPool::new(8 * 1024 * 1024, &shm).expect("sysbar: shm pool");
    let font = load_font();
    // `say` is started and forgotten; let the kernel reap it.
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_IGN) };
    let (notes, rx): (_, Channel<Note>) = channel::channel();

    let mut app = App {
        registry_state: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
        seat_state: SeatState::new(&globals, &qh),
        compositor,
        layer_shell,
        shm,
        layer,
        pool,
        buffer: None,
        width: 0,
        scale: 1,
        configured: false,
        collector: Collector::new(),
        metrics: Vec::new(),
        history: Vec::new(),
        painter: Painter::new(font),
        theme: Theme::load(),
        ticks: 0,
        last_say: None,
        popup: None,
        snooze_until: None,
        scanner: procs::Scanner::new(),
        closing: Vec::new(),
        keyboard: None,
        pointer: None,
        pointer_in_popup: false,
        hovered: None,
        locked: false,
        locked_all: false,
        tried_limit: 0,
        notes: notes.clone(),
        disk: None,
        scanning: false,
        freeing: None,
        free_msg: None,
        asking: None,
        xkb_state: None,
        exit: false,
    };
    // SYSBAR_TEST_POPUP="text": open the popup at start, to see how it looks;
    // with SYSBAR_TEST_ONLY=name it offers only scopes with that name (dummies).
    if let Ok(reason) = std::env::var("SYSBAR_TEST_POPUP") {
        app.open_popup(&qh, reason);
    }

    let mut event_loop: EventLoop<App> = EventLoop::try_new().expect("sysbar: event loop");
    WaylandSource::new(conn.clone(), event_queue).insert(event_loop.handle()).expect("sysbar: wayland source");
    let tick_qh = qh.clone();
    event_loop
        .handle()
        .insert_source(Timer::immediate(), move |_, _, app: &mut App| {
            app.tick(&tick_qh);
            TimeoutAction::ToDuration(TICK)
        })
        .expect("sysbar: timer");
    watch_hyprland(notes.clone());
    watch_show(notes);
    let note_qh = qh.clone();
    event_loop
        .handle()
        .insert_source(rx, move |event, _, app: &mut App| match event {
            channel::Event::Msg(Note::BarOpened) => app.remake_row(&note_qh),
            channel::Event::Msg(Note::Show) => app.show(&note_qh, View::Running),
            channel::Event::Msg(Note::Free) => app.show(&note_qh, View::Free),
            channel::Event::Msg(Note::Scanned(items, done)) => app.scanned(items, done),
            channel::Event::Msg(Note::Freed(result)) => app.freed(result),
            channel::Event::Closed => {}
        })
        .expect("sysbar: notes");

    sd_notify("READY=1");
    while !app.exit {
        event_loop.dispatch(None, &mut app).expect("sysbar: dispatch");
    }
}
