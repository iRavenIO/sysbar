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
//! `sysbar --show` opens the popup by hand (Super Alt Delete).

mod draw;
mod procs;
mod stats;

use std::collections::HashSet;
use std::io::{BufRead, BufReader};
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

use draw::{Canvas, Painter, PopupView, Theme, HISTORY, POPUP_H, POPUP_ROWS, POPUP_W};
use stats::{Collector, Metric};

/// Row height in logical pixels.
const HEIGHT: u32 = 22;
/// The Omarchy bar's layer namespace; the row must be made after it.
const BAR_NAMESPACE: &str = "omarchy-bar";
/// The popup's title when it is opened by hand.
const SHOW_REASON: &str = "Everything running, heaviest first";

/// What the side threads tell the event loop.
enum Note {
    /// The bar's layer opened again.
    BarOpened,
    /// `sysbar --show` asked for the popup.
    Show,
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
    snap: procs::Snapshot,
    /// Keys of the open groups.
    open: HashSet<String>,
    /// The selected row, by index into the rows in view and by key, so it
    /// stays on the same thing when the list is scanned again.
    sel: usize,
    sel_key: Option<String>,
    /// First row in view.
    scroll: usize,
    armed: bool,
    /// Why the selected row cannot be closed, after Enter on it.
    note: Option<&'static str>,
    /// Opened by hand: closing it starts no snooze.
    manual: bool,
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
    exit: bool,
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
/// time the bar's layer opens. Reconnects after a lost socket; without Hyprland
/// it just ends, and the row stays where it is.
fn watch_bar(tx: channel::Sender<Note>) {
    let path = match (std::env::var("XDG_RUNTIME_DIR"), std::env::var("HYPRLAND_INSTANCE_SIGNATURE")) {
        (Ok(run), Ok(sig)) => format!("{run}/hypr/{sig}/.socket2.sock"),
        _ => return,
    };
    let want = format!("openlayer>>{BAR_NAMESPACE}");
    std::thread::spawn(move || loop {
        if let Ok(stream) = UnixStream::connect(&path) {
            for line in BufReader::new(stream).lines() {
                let Ok(line) = line else { break };
                if line == want && tx.send(Note::BarOpened).is_err() {
                    return;
                }
            }
        }
        std::thread::sleep(Duration::from_secs(5));
    });
}

/// The abstract socket `sysbar --show` writes to, one per user.
fn show_addr() -> std::io::Result<SocketAddr> {
    SocketAddr::from_abstract_name(format!("sysbar-{}", unsafe { libc::getuid() }).as_bytes())
}

/// Waits on its own thread for `sysbar --show`; all it can do is open the popup.
fn watch_show(tx: channel::Sender<Note>) {
    let Ok(sock) = show_addr().and_then(|a| UnixDatagram::bind_addr(&a)) else {
        eprintln!("sysbar: show socket: {}", std::io::Error::last_os_error());
        return;
    };
    std::thread::spawn(move || {
        let mut buf = [0u8; 16];
        while let Ok(n) = sock.recv(&mut buf) {
            if &buf[..n] == b"show" && tx.send(Note::Show).is_err() {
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
            self.refresh_apps();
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
            snap: procs::Snapshot::empty(),
            open: HashSet::new(),
            sel: 0,
            sel_key: None,
            scroll: 0,
            armed: false,
            note: None,
            manual: false,
        });
        self.refresh_apps();
    }

    /// Opens the popup by hand, snooze or not; an open one stays as it is.
    fn show(&mut self, qh: &QueueHandle<Self>) {
        if self.popup.is_some() {
            return;
        }
        self.open_popup(qh, SHOW_REASON.into());
        if let Some(p) = self.popup.as_mut() {
            p.manual = true;
        }
    }

    fn dismiss(&mut self) {
        let manual = self.popup.as_ref().is_some_and(|p| p.manual);
        self.popup = None;
        self.pointer_in_popup = false;
        self.hovered = None;
        if !manual {
            self.snooze_until = Some(Instant::now() + SNOOZE);
        }
    }

    fn refresh_apps(&mut self) {
        let Some(p) = self.popup.as_mut() else { return };
        let closing: Vec<String> = self.closing.iter().map(|c| c.key.clone()).collect();
        p.snap = self.scanner.scan(&closing);
        let rows = p.snap.rows(&p.open);
        match p.sel_key.as_ref().and_then(|k| rows.iter().position(|r| &r.node.key == k)) {
            Some(i) => p.sel = i,
            None => {
                p.sel = p.sel.min(rows.len().saturating_sub(1));
                p.sel_key = rows.get(p.sel).map(|r| r.node.key.clone());
                p.armed = false;
            }
        }
        p.scroll = keep_in_view(p.sel, p.scroll, rows.len());
    }

    /// First Enter arms the selected row, the second closes it. A locked row
    /// says why instead.
    fn choose(&mut self) {
        let Some(p) = self.popup.as_mut() else { return };
        let rows = p.snap.rows(&p.open);
        let Some(n) = rows.get(p.sel).map(|r| r.node) else { return };
        match &n.close {
            None => p.note = Some(n.why),
            Some(_) if !p.armed => p.armed = true,
            Some(acts) => {
                procs::terminate(acts);
                self.closing.push(Closing { key: n.key.clone(), name: n.name.clone(), acts: acts.clone(), pids: n.pids.clone(), since: Instant::now() });
                p.armed = false;
            }
        }
        if p.armed || p.note.is_some() {
            self.draw_popup();
        } else {
            self.refresh_apps();
            self.draw_popup();
        }
    }

    fn select(&mut self, i: usize) {
        let Some(p) = self.popup.as_mut() else { return };
        let rows = p.snap.rows(&p.open);
        let i = i.min(rows.len().saturating_sub(1));
        if i != p.sel {
            p.sel = i;
            p.sel_key = rows.get(i).map(|r| r.node.key.clone());
            p.armed = false;
            p.note = None;
        }
        p.scroll = keep_in_view(p.sel, p.scroll, rows.len());
        self.draw_popup();
    }

    fn step(&mut self, by: isize) {
        let Some(sel) = self.popup.as_ref().map(|p| p.sel) else { return };
        self.select(sel.saturating_add_signed(by));
    }

    /// Right: open the selected group, or go into it when it is open.
    /// Left: fold it, or go to the group it is in.
    fn open_fold(&mut self, open: bool) {
        let Some(p) = self.popup.as_mut() else { return };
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
        if i == p.sel {
            let is_open = p.snap.rows(&p.open).get(i).is_some_and(|r| r.open);
            self.open_fold(!is_open);
        } else {
            self.select(i);
        }
    }

    fn hover(&mut self, y: f64) {
        if !self.pointer_in_popup {
            return;
        }
        let in_view = self.popup.as_ref().map_or(0, |p| p.snap.rows(&p.open).len().saturating_sub(p.scroll).min(POPUP_ROWS));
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
        let status = match self.closing.last() {
            Some(c) => format!("Closing {}\u{2026}", c.name),
            None => String::new(),
        };
        let status = match (status.is_empty(), p.note) {
            (true, Some(why)) => format!("Locked: {why}"),
            _ => status,
        };
        let rows = p.snap.rows(&p.open);
        let view = PopupView { reason: &p.reason, rows: &rows, ram: p.snap.ram, cpu: p.snap.cpu, sel: p.sel, scroll: p.scroll, armed: p.armed, status: &status };
        let mut cv = Canvas { buf: data, w, h };
        draw::render_popup(&mut cv, &mut self.painter, &self.theme, &view, s);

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
        // Keys reach us only while the popup has keyboard focus. The keymap fd
        // in the Keymap event is closed when the event is dropped.
        let wl_keyboard::Event::Key { key, state: WEnum::Value(wl_keyboard::KeyState::Pressed), .. } = event else { return };
        if app.popup.is_none() {
            return;
        }
        let page = POPUP_ROWS as isize - 1;
        match key {
            KEY_ESC => app.dismiss(),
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

    // `sysbar --show`: ask the running sysbar to open the popup.
    if std::env::args().any(|a| a == "--show") {
        let sent = show_addr().and_then(|a| UnixDatagram::unbound()?.send_to_addr(b"show", &a));
        if let Err(e) = sent {
            eprintln!("sysbar: is sysbar running? {e}");
            std::process::exit(1);
        }
        return;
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
    let (notes, rx): (_, Channel<Note>) = channel::channel();
    watch_bar(notes.clone());
    watch_show(notes);
    let note_qh = qh.clone();
    event_loop
        .handle()
        .insert_source(rx, move |event, _, app: &mut App| match event {
            channel::Event::Msg(Note::BarOpened) => app.remake_row(&note_qh),
            channel::Event::Msg(Note::Show) => app.show(&note_qh),
            channel::Event::Closed => {}
        })
        .expect("sysbar: notes");

    sd_notify("READY=1");
    while !app.exit {
        event_loop.dispatch(None, &mut app).expect("sysbar: dispatch");
    }
}
