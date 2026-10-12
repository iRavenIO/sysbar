//! sysbar: a thin system monitor row anchored under the Omarchy bar.
//!
//! One wlr-layer-shell surface, drawn in software into shared memory (no GPU),
//! refreshed every two seconds. A virtio GPU error in the kernel log turns the
//! GPU tile red and is said aloud once through `say` (susu).

mod draw;
mod stats;

use std::process::Command;
use std::time::{Duration, Instant};

use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_compositor, delegate_layer, delegate_output, delegate_registry, delegate_shm,
    output::{OutputHandler, OutputState},
    reexports::{
        calloop::{
            timer::{TimeoutAction, Timer},
            EventLoop,
        },
        calloop_wayland_source::WaylandSource,
    },
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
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
    protocol::{wl_output, wl_shm, wl_surface},
    Connection, QueueHandle,
};

use draw::{Canvas, Painter, Theme, HISTORY};
use stats::{Collector, Metric};

/// Row height in logical pixels.
const HEIGHT: u32 = 22;
const TICK: Duration = Duration::from_secs(2);
/// Do not repeat the spoken GPU warning more often than this.
const SAY_EVERY: Duration = Duration::from_secs(600);
const SAY_TEXT: &str = "Warning: the virtual GPU just reported an error. Linux may freeze in the next few minutes. Save your work now.";

struct App {
    registry_state: RegistryState,
    output_state: OutputState,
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
    exit: bool,
}

impl App {
    fn tick(&mut self, qh: &QueueHandle<Self>) {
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
        self.draw(qh);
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
}

impl CompositorHandler for App {
    fn scale_factor_changed(&mut self, _: &Connection, qh: &QueueHandle<Self>, _: &wl_surface::WlSurface, new_factor: i32) {
        if new_factor != self.scale {
            self.scale = new_factor;
            self.draw(qh);
        }
    }
    fn transform_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: wl_output::Transform) {}
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}
    fn surface_enter(&mut self, _: &Connection, qh: &QueueHandle<Self>, _: &wl_surface::WlSurface, output: &wl_output::WlOutput) {
        if let Some(info) = self.output_state.info(output) {
            if info.scale_factor != self.scale {
                self.scale = info.scale_factor;
                self.draw(qh);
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
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.exit = true;
    }
    fn configure(&mut self, _: &Connection, qh: &QueueHandle<Self>, _: &LayerSurface, configure: LayerSurfaceConfigure, _: u32) {
        self.width = configure.new_size.0;
        self.configured = true;
        self.draw(qh);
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
    registry_handlers![OutputState];
}

delegate_compositor!(App);
delegate_output!(App);
delegate_shm!(App);
delegate_layer!(App);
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

    let conn = Connection::connect_to_env().expect("sysbar: no Wayland display");
    let (globals, event_queue) = registry_queue_init::<App>(&conn).expect("sysbar: registry");
    let qh = event_queue.handle();

    let compositor = CompositorState::bind(&globals, &qh).expect("sysbar: wl_compositor missing");
    let layer_shell = LayerShell::bind(&globals, &qh).expect("sysbar: layer shell missing");
    let shm = Shm::bind(&globals, &qh).expect("sysbar: wl_shm missing");

    let surface = compositor.create_surface(&qh);
    let layer = layer_shell.create_layer_surface(&qh, surface, Layer::Top, Some("sysbar"), None);
    layer.set_anchor(Anchor::TOP | Anchor::LEFT | Anchor::RIGHT);
    layer.set_size(0, HEIGHT);
    layer.set_exclusive_zone(HEIGHT as i32);
    layer.set_keyboard_interactivity(KeyboardInteractivity::None);
    layer.commit();

    let pool = SlotPool::new(512 * 1024, &shm).expect("sysbar: shm pool");
    let mut app = App {
        registry_state: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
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
        painter: Painter::new(load_font()),
        theme: Theme::load(),
        ticks: 0,
        last_say: None,
        exit: false,
    };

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

    while !app.exit {
        event_loop.dispatch(None, &mut app).expect("sysbar: dispatch");
    }
}
