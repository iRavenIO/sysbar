//! Software drawing into an ARGB8888 shm buffer: rectangles, bars and text.

use std::collections::HashMap;
use std::fs;

use ab_glyph::{point, Font, FontVec, PxScale, ScaleFont};

use crate::clean::{Item, Kind};
use crate::procs::Row;
use crate::stats::{Level, Metric, Scale};

/// Samples kept per chart (2 s apart: two minutes).
pub const HISTORY: usize = 60;

/// Colours as 0xAARRGGBB, taken from the current Omarchy theme.
pub struct Theme {
    pub bg: u32,
    pub sep: u32,
    pub label: u32,
    pub fg: u32,
    pub ok: u32,
    pub warn: u32,
    pub alert: u32,
}

fn hex(map: &HashMap<String, u32>, key: &str, fallback: u32) -> u32 {
    map.get(key).copied().unwrap_or(fallback)
}

impl Theme {
    pub fn load() -> Self {
        let mut map = HashMap::new();
        let path = std::env::var("HOME").unwrap_or_default() + "/.local/state/omarchy/current/theme/colors.toml";
        for line in fs::read_to_string(path).unwrap_or_default().lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            let v = v.trim().trim_matches('"');
            if let Some(h) = v.strip_prefix('#') {
                if let Ok(rgb) = u32::from_str_radix(h, 16) {
                    map.insert(k.trim().to_string(), 0xff00_0000 | rgb);
                }
            }
        }
        Theme {
            bg: hex(&map, "dark_background", 0xff16_1622),
            sep: hex(&map, "lighter_background", 0xff31_3244),
            label: hex(&map, "dark_foreground", 0xff6c_7086),
            fg: hex(&map, "foreground", 0xffcd_d6f4),
            ok: hex(&map, "accent", 0xff89_b4fa),
            warn: hex(&map, "yellow", 0xfff9_e2af),
            alert: hex(&map, "red", 0xfff3_8ba8),
        }
    }

    pub fn level(&self, l: Level) -> u32 {
        match l {
            Level::Ok => self.ok,
            Level::Warn => self.warn,
            Level::Alert => self.alert,
        }
    }
}

pub struct Canvas<'a> {
    pub buf: &'a mut [u8],
    pub w: i32,
    pub h: i32,
}

fn mix(dst: u32, src: u32, a: u32) -> u32 {
    let ch = |s: u32| -> u32 {
        let d = (dst >> s) & 0xff;
        let c = (src >> s) & 0xff;
        ((c * a + d * (255 - a)) / 255) << s
    };
    0xff00_0000 | ch(16) | ch(8) | ch(0)
}

impl Canvas<'_> {
    fn px(&mut self, x: i32, y: i32) -> Option<&mut [u8]> {
        if x < 0 || y < 0 || x >= self.w || y >= self.h {
            return None;
        }
        let i = ((y * self.w + x) * 4) as usize;
        Some(&mut self.buf[i..i + 4])
    }

    pub fn blend(&mut self, x: i32, y: i32, color: u32, alpha: u32) {
        if let Some(p) = self.px(x, y) {
            let dst = u32::from_le_bytes([p[0], p[1], p[2], p[3]]);
            p.copy_from_slice(&mix(dst, color, alpha).to_le_bytes());
        }
    }

    pub fn fill(&mut self, x: i32, y: i32, w: i32, h: i32, color: u32) {
        let bytes = color.to_le_bytes();
        for yy in y.max(0)..(y + h).min(self.h) {
            for xx in x.max(0)..(x + w).min(self.w) {
                let i = ((yy * self.w + xx) * 4) as usize;
                self.buf[i..i + 4].copy_from_slice(&bytes);
            }
        }
    }

    pub fn fill_alpha(&mut self, x: i32, y: i32, w: i32, h: i32, color: u32, alpha: u32) {
        for yy in y..y + h {
            for xx in x..x + w {
                self.blend(xx, yy, color, alpha);
            }
        }
    }
}

/// A rasterised glyph: offset from the pen (x) and from the baseline (y), size, coverage, advance.
#[derive(Clone)]
struct Glyph {
    dx: i32,
    dy: i32,
    w: usize,
    h: usize,
    coverage: Vec<u8>,
    advance: f32,
}

/// Text drawing with glyphs rasterised on first use and cached (ab_glyph parses
/// the font lazily, so a large Nerd Font costs only the glyphs actually drawn).
pub struct Painter {
    font: FontVec,
    px: f32,
    cache: HashMap<char, Glyph>,
}

impl Painter {
    pub fn new(font: FontVec) -> Self {
        Painter { font, px: 0.0, cache: HashMap::new() }
    }

    pub fn set_size(&mut self, px: f32) {
        if px != self.px {
            self.px = px;
            self.cache.clear();
        }
    }

    fn glyph(&mut self, c: char) -> Glyph {
        let (font, px) = (&self.font, self.px);
        self.cache
            .entry(c)
            .or_insert_with(|| {
                let scaled = font.as_scaled(PxScale::from(px));
                let id = font.glyph_id(c);
                let advance = scaled.h_advance(id);
                let Some(outline) = font.outline_glyph(id.with_scale_and_position(px, point(0.0, 0.0))) else {
                    return Glyph { dx: 0, dy: 0, w: 0, h: 0, coverage: Vec::new(), advance };
                };
                let b = outline.px_bounds();
                let (w, h) = (b.width() as usize, b.height() as usize);
                let mut coverage = vec![0u8; w * h];
                outline.draw(|x, y, v| {
                    if let Some(c) = coverage.get_mut(y as usize * w + x as usize) {
                        *c = (v.clamp(0.0, 1.0) * 255.0) as u8;
                    }
                });
                Glyph { dx: b.min.x as i32, dy: b.min.y as i32, w, h, coverage, advance }
            })
            .clone()
    }

    pub fn width(&mut self, text: &str) -> i32 {
        text.chars().map(|c| self.glyph(c).advance).sum::<f32>().ceil() as i32
    }

    /// Draws `text` with its baseline at `base`; returns the pen position after it.
    pub fn text(&mut self, cv: &mut Canvas, x: i32, base: i32, text: &str, color: u32) -> i32 {
        let mut pen = x as f32;
        for c in text.chars() {
            let g = self.glyph(c);
            let (gx, gy) = (pen.round() as i32 + g.dx, base + g.dy);
            for row in 0..g.h {
                for col in 0..g.w {
                    let a = g.coverage[row * g.w + col] as u32;
                    if a > 0 {
                        cv.blend(gx + col as i32, gy + row as i32, color, a);
                    }
                }
            }
            pen += g.advance;
        }
        pen.ceil() as i32
    }

    pub fn ascent(&self) -> f32 {
        self.font.as_scaled(PxScale::from(self.px)).ascent()
    }
}

/// A line from (x0, y0) to (x1, y1), `t` pixels thick.
fn line(cv: &mut Canvas, x0: f32, y0: f32, x1: f32, y1: f32, t: i32, color: u32) {
    let steps = (x1 - x0).abs().max((y1 - y0).abs()).ceil().max(1.0) as i32;
    for k in 0..=steps {
        let f = k as f32 / steps as f32;
        let (x, y) = (x0 + (x1 - x0) * f, y0 + (y1 - y0) * f);
        cv.fill(x.round() as i32 - t / 2, y.round() as i32 - t / 2, t, t, color);
    }
}

/// Paints the whole row: one equal tile per metric, label + value, then a line chart.
/// `history[i]` holds the samples of metric i, oldest first, each with one value per series.
pub fn render(cv: &mut Canvas, p: &mut Painter, theme: &Theme, metrics: &[Metric], history: &[Vec<Vec<f32>>], scale: i32, blink: bool) {
    cv.fill(0, 0, cv.w, cv.h, theme.bg);
    if metrics.is_empty() {
        return;
    }
    let s = scale;
    let pad = 8 * s;
    p.set_size(12.0 * s as f32);
    let base = ((cv.h as f32 + p.ascent() * 0.72) / 2.0).round() as i32;
    let tile_w = cv.w / metrics.len() as i32;

    for (i, m) in metrics.iter().enumerate() {
        let x0 = i as i32 * tile_w;
        if m.level == Level::Alert && blink {
            cv.fill_alpha(x0, 0, tile_w, cv.h, theme.alert, 70);
        }
        if i > 0 {
            cv.fill(x0, 4 * s, s, cv.h - 8 * s, theme.sep);
        }
        let mut x = p.text(cv, x0 + pad, base, m.label, theme.label);
        let value_color = if m.level == Level::Ok { theme.fg } else { theme.level(m.level) };
        x = p.text(cv, x + 5 * s, base, &m.value, value_color);

        // Chart: what is left of the tile, newest sample on the right edge.
        let cx = x + 8 * s;
        let cw = x0 + tile_w - pad - cx;
        let (cy, ch) = (4 * s, cv.h - 8 * s);
        let hist = &history[i];
        if cw < 8 * s || hist.is_empty() {
            continue;
        }
        cv.fill_alpha(cx, cy, cw, ch, theme.sep, 90);
        let top = match m.scale {
            Scale::Fixed(v) => v,
            Scale::Auto { floor } => hist.iter().flatten().fold(floor, |a, &b| a.max(b)),
        }
        .max(f32::MIN_POSITIVE);
        let step = cw as f32 / (HISTORY - 1) as f32;
        let first = (HISTORY - hist.len()) as f32;
        let point = |j: usize, v: f32| {
            let px = cx as f32 + (first + j as f32) * step;
            let py = (cy + ch - s) as f32 - (v / top).clamp(0.0, 1.0) * (ch - 2 * s) as f32;
            (px, py)
        };
        // Later series are drawn on top; the first one also gets a soft fill below it.
        for k in (0..m.series.len()).rev() {
            let color = m.colors[k.min(m.colors.len() - 1)];
            let pts: Vec<(f32, f32)> = hist.iter().enumerate().map(|(j, v)| point(j, v.get(k).copied().unwrap_or(0.0))).collect();
            if k == 0 {
                for w in pts.windows(2) {
                    let (ax, ay) = w[0];
                    let (bx, by) = w[1];
                    for xx in ax.round() as i32..bx.round() as i32 {
                        let f = (xx as f32 - ax) / (bx - ax).max(1.0);
                        let yy = (ay + (by - ay) * f).round() as i32;
                        cv.fill_alpha(xx, yy, 1, cy + ch - yy, color, 40);
                    }
                }
            }
            if pts.len() == 1 {
                cv.fill(pts[0].0 as i32 - s, pts[0].1 as i32 - s / 2, s, s, color);
            }
            for w in pts.windows(2) {
                line(cv, w[0].0, w[0].1, w[1].0, w[1].1, s, color);
            }
        }
    }
}

/// Popup size in logical pixels.
pub const POPUP_W: u32 = 760;
/// Rows in view; more scroll.
pub const POPUP_ROWS: usize = 20;
const POPUP_HEAD: i32 = 40;
const POPUP_ROW: i32 = 24;
const POPUP_FOOT: i32 = 34;
/// Rows, then the total line, then the keys.
pub const POPUP_H: u32 = (POPUP_HEAD + POPUP_ROW * (POPUP_ROWS as i32 + 1) + POPUP_FOOT) as u32;

/// Which row in view, if any, lies under a logical y position.
pub fn popup_row_at(y: f64, rows: usize) -> Option<usize> {
    let r = ((y as i32 - POPUP_HEAD) as f64 / POPUP_ROW as f64).floor();
    (y as i32 >= POPUP_HEAD && r >= 0.0 && (r as usize) < rows).then_some(r as usize)
}

fn gib(bytes: u64) -> String {
    let g = bytes as f64 / (1u64 << 30) as f64;
    if g >= 1.0 { format!("{g:.1}G") } else { format!("{:.0}M", g * 1024.0) }
}

pub struct PopupView<'a> {
    pub reason: &'a str,
    pub rows: &'a [Row<'a>],
    /// Totals, read like the bar.
    pub ram: u64,
    pub cpu: Option<f32>,
    pub sel: usize,
    pub scroll: usize,
    /// The selected row waits for a second Enter.
    pub armed: bool,
    pub status: &'a str,
}

/// What the second Enter will do to the selected row.
fn close_hint(n: &crate::procs::Node) -> String {
    match (n.agents, n.root) {
        (1, _) => "Enter again: ends this Claude session".into(),
        (a, _) if a > 1 => format!("Enter again: ends {a} Claude sessions"),
        (_, true) => "Enter again: closes it as root".into(),
        _ if n.procs > 1 => format!("Enter again: closes all {}", n.procs),
        _ => "Enter again to close".into(),
    }
}

/// The process list: everything running as a tree, heaviest first. Rows that
/// may be closed are bright, locked ones dim; the total line reads like the bar.
pub fn render_popup(cv: &mut Canvas, p: &mut Painter, theme: &Theme, v: &PopupView, scale: i32) {
    let s = scale;
    cv.fill(0, 0, cv.w, cv.h, theme.alert);
    cv.fill(2 * s, 2 * s, cv.w - 4 * s, cv.h - 4 * s, theme.bg);
    let pad = 14 * s;
    p.set_size(13.0 * s as f32);
    let mid = |top: i32, h: i32, p: &Painter| top + ((h as f32 + p.ascent() * 0.72) / 2.0).round() as i32;

    let head = mid(0, POPUP_HEAD * s, p);
    p.text(cv, pad, head, v.reason, theme.alert);

    let right = cv.w - pad - 6 * s;
    let (col_gpu, col_cpu) = (right - p.width("GPU"), right - 70 * s);
    let col_ram = col_cpu - 90 * s;
    let (wr, wc) = (p.width("RAM"), p.width("CPU"));
    p.text(cv, col_cpu - 20 * s - wr, head, "RAM", theme.label);
    p.text(cv, col_gpu - 20 * s - wc, head, "CPU", theme.label);
    let figures = |cv: &mut Canvas, p: &mut Painter, base: i32, ram: u64, cpu: Option<f32>, color: u32| {
        let ram = gib(ram);
        let x = col_cpu - 20 * s - p.width(&ram);
        p.text(cv, x, base, &ram, color);
        if let Some(c) = cpu {
            let cpu = format!("{c:.0}%");
            let x = col_gpu - 20 * s - p.width(&cpu);
            p.text(cv, x, base, &cpu, color);
        }
    };
    for (i, r) in v.rows.iter().enumerate().skip(v.scroll).take(POPUP_ROWS) {
        let n = r.node;
        let top = (POPUP_HEAD + POPUP_ROW * (i - v.scroll) as i32) * s;
        let selected = i == v.sel;
        if selected {
            cv.fill_alpha(4 * s, top, cv.w - 14 * s, POPUP_ROW * s, if v.armed { theme.alert } else { theme.sep }, if v.armed { 90 } else { 255 });
        }
        let base = mid(top, POPUP_ROW * s, p);
        let fg = if n.close.is_some() { theme.fg } else { theme.label };
        let x = pad + 18 * s * r.depth as i32;
        let marker = match (n.children.is_empty(), r.open) {
            (true, _) => "  ",
            (false, true) => "\u{25be} ",
            (false, false) => "\u{25b8} ",
        };
        let x = p.text(cv, x, base, marker, if selected { theme.alert } else { theme.label });
        let x = p.text(cv, x, base, &n.name, fg);
        if !n.children.is_empty() && n.procs > 1 {
            p.text(cv, x + 8 * s, base, &format!("{}p", n.procs), theme.label);
        }
        if selected && v.armed {
            let hint = close_hint(n);
            let hx = col_ram - p.width(&hint) - 10 * s;
            let hw = p.width(&hint);
            cv.fill(hx - 6 * s, top + 2 * s, hw + 12 * s, (POPUP_ROW - 4) * s, theme.bg);
            p.text(cv, hx, base, &hint, theme.alert);
        }
        figures(cv, p, base, n.ram, n.cpu, fg);
        if n.gpu {
            p.text(cv, col_gpu, base, "GPU", theme.warn);
        }
    }

    let total_top = scroll_bar(cv, theme, v.rows.len(), v.scroll, s);
    cv.fill(pad, total_top, cv.w - 2 * pad, s, theme.sep);
    let base = mid(total_top, POPUP_ROW * s, p);
    p.text(cv, pad, base, "  total, as the bar shows it", theme.fg);
    figures(cv, p, base, v.ram, v.cpu, theme.fg);

    let foot_top = total_top + POPUP_ROW * s;
    let foot = mid(foot_top, POPUP_FOOT * s, p);
    let keys = "\u{2191}\u{2193} move   \u{2192} open   \u{2190} fold   Enter close   Tab free up   Esc   dim: locked";
    let (text, color) = if v.status.is_empty() { (keys, theme.label) } else { (v.status, theme.warn) };
    p.text(cv, pad, foot, text, color);
}

/// The scroll bar beside the rows, when not everything fits; returns where
/// the rows end.
fn scroll_bar(cv: &mut Canvas, theme: &Theme, rows: usize, scroll: usize, s: i32) -> i32 {
    let (list_top, list_h) = (POPUP_HEAD * s, POPUP_ROW * POPUP_ROWS as i32 * s);
    if rows > POPUP_ROWS {
        let total = rows as i32;
        let bar_h = (list_h * POPUP_ROWS as i32 / total).max(8 * s);
        let bar_y = list_top + (list_h - bar_h) * scroll as i32 / (total - POPUP_ROWS as i32).max(1);
        cv.fill(cv.w - 8 * s, list_top, 3 * s, list_h, theme.sep);
        cv.fill(cv.w - 8 * s, bar_y, 3 * s, bar_h, theme.label);
    }
    list_top + list_h
}

/// `text` ending at `x`.
fn right(cv: &mut Canvas, p: &mut Painter, x: i32, base: i32, text: &str, color: u32) {
    let w = p.width(text);
    p.text(cv, x - w, base, text, color);
}

/// `text` cut to `width` pixels, with an ellipsis when it was cut.
fn fit(p: &mut Painter, text: &str, width: i32) -> String {
    if p.width(text) <= width {
        return text.to_string();
    }
    let mut out = String::new();
    for c in text.chars() {
        out.push(c);
        if p.width(&out) + p.width("\u{2026}") > width {
            out.pop();
            break;
        }
    }
    out + "\u{2026}"
}

pub struct FreeView<'a> {
    pub items: &'a [Item],
    pub sel: usize,
    pub scroll: usize,
    pub armed: bool,
    /// Disk measured: rows of the disk are in the list.
    pub measured: bool,
    /// Memory and disk free now.
    pub ram_free: u64,
    pub disk_free: u64,
    /// Root jobs ask for the password (no password-free helper installed).
    pub password: bool,
    pub status: &'a str,
}

/// The Free up list: the two rows that do it all by themselves, a line, then
/// what you decide on, biggest first. What can be freed is bright, with what
/// freeing it costs; locked rows are dim and say why.
pub fn render_free(cv: &mut Canvas, p: &mut Painter, theme: &Theme, v: &FreeView, scale: i32) {
    let s = scale;
    cv.fill(0, 0, cv.w, cv.h, theme.ok);
    cv.fill(2 * s, 2 * s, cv.w - 4 * s, cv.h - 4 * s, theme.bg);
    let pad = 14 * s;
    p.set_size(13.0 * s as f32);
    let mid = |top: i32, h: i32, p: &Painter| top + ((h as f32 + p.ascent() * 0.72) / 2.0).round() as i32;

    let col_name = pad + 48 * s;
    let col_size = pad + 400 * s;
    let col_cost = col_size + 18 * s;
    let cost_w = cv.w - pad - 6 * s - col_cost;

    let head = mid(0, POPUP_HEAD * s, p);
    p.text(cv, pad, head, "Free up memory and disk", theme.ok);
    right(cv, p, col_size, head, "SIZE", theme.label);
    p.text(cv, col_cost, head, "WHAT IT COSTS", theme.label);

    for (i, it) in v.items.iter().enumerate().skip(v.scroll).take(POPUP_ROWS) {
        let top = (POPUP_HEAD + POPUP_ROW * (i - v.scroll) as i32) * s;
        let selected = i == v.sel;
        if selected {
            cv.fill_alpha(4 * s, top, cv.w - 14 * s, POPUP_ROW * s, if v.armed { theme.alert } else { theme.sep }, if v.armed { 90 } else { 255 });
        }
        if i > 0 && v.items[i - 1].auto && !it.auto && i > v.scroll {
            cv.fill(pad, top, cv.w - 2 * pad, s, theme.sep);
        }
        let base = mid(top, POPUP_ROW * s, p);
        let fg = if it.job.is_some() { theme.fg } else { theme.label };
        let tag = match it.kind {
            Kind::Memory => "RAM",
            Kind::Disk => "DISK",
        };
        p.text(cv, pad, base, tag, if selected { theme.ok } else { theme.label });
        let size = it.size.map_or(String::new(), gib);
        let size_w = p.width(&size);
        let name = fit(p, &it.name, col_size - col_name - size_w - 12 * s);
        p.text(cv, col_name, base, &name, fg);
        right(cv, p, col_size, base, &size, fg);
        let (note, color) = if selected && v.armed {
            let root = v.password && it.job.as_ref().is_some_and(|j| j.needs_root());
            (if root { "Enter again, then your password" } else { "Enter again to free it" }.to_string(), theme.alert)
        } else if it.job.is_none() {
            (it.why.clone(), theme.label)
        } else {
            (it.cost.clone(), theme.label)
        };
        let note = fit(p, &note, cost_w);
        p.text(cv, col_cost, base, &note, color);
    }

    let total_top = scroll_bar(cv, theme, v.items.len(), v.scroll, s);
    cv.fill(pad, total_top, cv.w - 2 * pad, s, theme.sep);
    let base = mid(total_top, POPUP_ROW * s, p);
    let reachable: u64 = v.items.iter().filter(|i| i.kind == Kind::Disk && i.job.is_some()).filter_map(|i| i.size).sum();
    if v.measured {
        p.text(cv, col_name, base, "all the disk rows", theme.fg);
        let r = gib(reachable);
        right(cv, p, col_size, base, &r, theme.fg);
    } else {
        p.text(cv, col_name, base, "measuring the disk\u{2026}", theme.label);
    }
    let free = format!("free now: {} RAM, {} disk", gib(v.ram_free), gib(v.disk_free));
    p.text(cv, col_cost, base, &free, theme.label);

    let foot_top = total_top + POPUP_ROW * s;
    let foot = mid(foot_top, POPUP_FOOT * s, p);
    let keys = "\u{2191}\u{2193} move   Enter or click twice: free   Tab running apps   Esc   dim: locked";
    let (text, color) = if v.status.is_empty() { (keys, theme.label) } else { (v.status, theme.warn) };
    p.text(cv, pad, foot, text, color);
}
