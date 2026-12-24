//! Terminal graphics.
//!
//! - Kitty graphics protocol: images are sent once and placed with Unicode placeholders, so they
//!   live in ratatui's cell buffer and kitty composites them on the GPU.
//! - Half-blocks: the same images approximated with `▀` cells (2 pixels per cell, 24-bit colour).
//! - Text: no images; callers draw glyphs (`●`, eighth blocks, `▁▂▃` sparklines) instead.
//!
//! Generated images (dots, bars, charts) are drawn with tiny-skia at the terminal's real cell size
//! in pixels, so lines stay anti-aliased at any font size.

use std::{
    collections::{hash_map::DefaultHasher, HashMap},
    hash::{Hash, Hasher},
    time::Instant,
};

use image::{imageops::FilterType, DynamicImage, RgbaImage};
use ratatui::{
    layout::Rect,
    style::Style,
    Frame,
};
use ratatui::layout::Size;
use ratatui_image::{
    picker::{cap_parser::QueryStdioOptions, Capability, Picker, ProtocolType},
    protocol::{kitty::Kitty, Protocol},
    Image, Resize,
};
use tiny_skia::{
    FillRule, GradientStop, LineCap, LineJoin, LinearGradient, Paint, PathBuilder, Pixmap, Point,
    SpreadMode, Stroke, Transform,
};

use crate::config::{Fallback, GraphicsConfig, GraphicsMode};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GfxMode {
    Kitty,
    Halfblocks,
    Text,
}

impl GfxMode {
    pub fn label(self) -> &'static str {
        match self {
            GfxMode::Kitty => "kitty graphics",
            GfxMode::Halfblocks => "half-blocks",
            GfxMode::Text => "text",
        }
    }
}

pub type Rgb = [u8; 3];

// Role colours from the live theme (KaheroH/palette). Each call reads the current theme, so the
// next frame after a reload uses the new colours.
pub fn ok() -> Rgb {
    palette::current().roles.ok.array()
}
pub fn warn() -> Rgb {
    palette::current().roles.warn.array()
}
pub fn error() -> Rgb {
    palette::current().roles.error.array()
}
pub fn muted() -> Rgb {
    palette::current().roles.muted.array()
}
pub fn info() -> Rgb {
    palette::current().roles.info.array()
}
pub fn bg() -> Rgb {
    palette::current().roles.bg.array()
}

/// A generated image (dot, bar, chart) not drawn for this many frames is dropped. Data images are
/// rarely redrawn once their data moved on; 10 frames is ~10 s at the 1 s tick and covers a quick
/// tab switch and back.
const SPEC_IDLE_FRAMES: u64 = 10;
/// Posters kept encoded, most recently drawn first (Library back-and-forth).
const PICTURES_KEPT: usize = 8;
/// Upper bound on cached image data, counted as decoded RGBA (what kitty stores per image).
const CACHE_BYTES: usize = 48 << 20;

/// Graphic classes the link budget switches on or off independently.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Dot,
    Bar,
    Sparkline,
    Chart,
    Poster,
}

impl Kind {
    const ALL: [Kind; 5] = [Kind::Dot, Kind::Bar, Kind::Sparkline, Kind::Chart, Kind::Poster];

    fn name(self) -> &'static str {
        match self {
            Kind::Dot => "status dots",
            Kind::Bar => "progress bars",
            Kind::Sparkline => "log sparklines",
            Kind::Chart => "chart strips",
            Kind::Poster => "posters",
        }
    }

    /// Images sent together when this class updates, and each one's size in cells, as the
    /// layouts draw them (`cols` = terminal width).
    fn update_shape(self, cols: u16) -> (u32, u32, u32) {
        match self {
            Kind::Dot => (1, 2, 1),
            Kind::Bar => (1, 12, 1),
            // Status view: 9 log sparklines (14 cells) plus 6 metric rows in the detail
            // (~30 cells each), counted as 14-cell equivalents.
            Kind::Sparkline => (22, 14, 1),
            Kind::Chart => (1, cols.saturating_sub(2) as u32, 4),
            Kind::Poster => (1, 18, 13),
        }
    }

    /// zlib-compressed base64 bytes / raw base64 bytes, measured by `bench-graphics`
    /// (kitty 0.51.1, 15×31 px cells, 60 updates each): chart 72 042 / 2 103 322,
    /// sparklines 68 979 / 315 008, bars 3 250 / 31 579, poster 359 558 / 583 384.
    /// Dots: 4 colours, each sent once per session.
    fn zlib_ratio(self) -> f64 {
        match self {
            Kind::Dot => 0.10,
            Kind::Bar => 0.10,
            Kind::Sparkline => 0.22,
            Kind::Chart => 0.034,
            Kind::Poster => 0.62,
        }
    }

    /// Predicted bytes on the wire for one update of this class.
    fn predicted_bytes(self, cols: u16, cw: u32, ch: u32) -> f64 {
        let (n, w, h) = self.update_shape(cols);
        let raw_b64 = (n * w * h * cw * ch * 4) as f64 * 4.0 / 3.0;
        raw_b64 * self.zlib_ratio()
    }
}

/// Link to the terminal as measured at start-up.
#[derive(Clone, Copy, Debug)]
pub struct Link {
    pub rtt_ms: f64,
    pub mbit_s: f64,
}

struct Entry {
    proto: Protocol,
    /// Frame number this entry was last drawn in.
    last: u64,
    /// Decoded RGBA size.
    bytes: usize,
    /// Image id in kitty, so it can be deleted there when evicted.
    kitty_id: Option<u32>,
    picture: bool,
}

pub struct Gfx {
    pub mode: GfxMode,
    /// The terminal itself answered the kitty graphics query (independent of `mode`).
    pub kitty_reported: bool,
    picker: Picker,
    /// What detection found, for the help screen and the demo: (key, value).
    pub facts: Vec<(String, String)>,
    bg: Option<Rgb>,
    cache: HashMap<u64, Entry>,
    frame: u64,
    next_id: u32,
    /// Kitty image ids to delete, written after the next frame (`take_deletes`).
    deletes: Vec<u32>,
    /// Kitty transmission medium, from the capability query.
    compress: bool,
    shm: bool,
    /// Classes allowed by the link budget (all, unless a measured link says otherwise).
    allowed: [bool; 5],
}

impl Default for Gfx {
    /// Text mode, no terminal query. Stands in while the renderer borrows the real one.
    fn default() -> Self {
        Gfx::new(Picker::halfblocks(), GfxMode::Text, None, Vec::new())
    }
}

/// What to draw in one image slot. Generated at the slot's pixel size.
#[derive(Clone, Debug)]
pub enum Spec<'a> {
    /// A state dot with a soft halo.
    Dot(Rgb),
    /// A thin rounded progress bar, fraction 0..=1.
    Bar(f64, Rgb),
    /// Line charts sharing one y scale; the first series gets an area fill.
    Chart(&'a [(&'a [f64], Rgb)]),
}

impl Spec<'_> {
    fn key(&self, h: &mut DefaultHasher) {
        match self {
            Spec::Dot(c) => (0u8, c).hash(h),
            Spec::Bar(f, c) => (1u8, (f * 200.0).round() as i64, c).hash(h),
            Spec::Chart(series) => {
                2u8.hash(h);
                for (vals, c) in series.iter() {
                    c.hash(h);
                    for v in vals.iter() {
                        ((v * 100.0).round() as i64).hash(h);
                    }
                }
            }
        }
    }
}

impl Gfx {
    /// Query the terminal (must run in raw mode, before the event reader starts).
    #[tracing::instrument(skip(cfg), fields(cfg_mode = ?cfg.mode, fallback = ?cfg.fallback))]
    pub fn detect(cfg: &GraphicsConfig) -> Gfx {
        let mut facts = vec![("TERM".to_string(), std::env::var("TERM").unwrap_or_default())];
        if cfg.mode == GraphicsMode::Off {
            tracing::info!("graphics off by config; skipping terminal query");
            facts.push(("chosen".into(), "text (graphics = off)".into()));
            return Gfx::new(Picker::halfblocks(), GfxMode::Text, None, facts);
        }
        let started = Instant::now();
        // Transmission: shared memory when the terminal can read this machine's /dev/shm (its own
        // display), else zlib. `bench-graphics` measured raw base64 at 2.1 MB per chart update with
        // 15×31 px cells, against 72 KB zlib and 3.6 KB shared memory.
        let opts = QueryStdioOptions {
            terminal_background_color_osc: true,
            kitty_compression: true,
            kitty_shared_memory_object: if cfg.shared_memory { QueryStdioOptions::probe_kitty_smo() } else { None },
            ..Default::default()
        };
        let mut picker = match Picker::from_query_stdio_with_options(opts) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(error = %e, "terminal capability query failed; assuming no graphics protocol");
                facts.push(("query error".into(), e.to_string()));
                Picker::halfblocks()
            }
        };
        let detected = picker.protocol_type();
        let caps = picker.capabilities().clone();
        let bg = caps.iter().find_map(|c| match c {
            Capability::Background(r, g, b) => Some([*r, *g, *b]),
            _ => None,
        });
        let (mode, reason) = match (cfg.mode, detected) {
            (GraphicsMode::Kitty, _) => (GfxMode::Kitty, "graphics = kitty in config/CLI"),
            (GraphicsMode::Halfblocks, _) => (GfxMode::Halfblocks, "graphics = halfblocks in config/CLI"),
            (_, ProtocolType::Kitty) => (GfxMode::Kitty, "terminal answered the kitty graphics query"),
            (_, _) => match cfg.fallback {
                Fallback::Text => (GfxMode::Text, "no kitty graphics reply; fallback = text"),
                Fallback::Halfblocks => (GfxMode::Halfblocks, "no kitty graphics reply; fallback = halfblocks"),
            },
        };
        match mode {
            GfxMode::Kitty => picker.set_protocol_type(ProtocolType::Kitty),
            _ => picker.set_protocol_type(ProtocolType::Halfblocks),
        }
        let fs = picker.font_size();
        facts.push(("protocol reported".into(), format!("{detected:?}")));
        facts.push(("chosen".into(), format!("{} ({reason})", mode.label())));
        facts.push(("cell size".into(), format!("{}×{} px", fs.width, fs.height)));
        if mode == GfxMode::Kitty {
            let medium = if caps.contains(&Capability::KittySharedMemory) {
                "shared memory (terminal reads /dev/shm on this machine)"
            } else if caps.contains(&Capability::KittyCompression) {
                "zlib (o=z), base64 over the tty"
            } else {
                "raw RGBA, base64 over the tty"
            };
            facts.push(("kitty transmission".into(), medium.into()));
        }
        facts.push((
            "background".into(),
            bg.map(|c| format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2])).unwrap_or("not reported".into()),
        ));
        tracing::info!(
            ?detected,
            chosen = ?mode,
            reason,
            cell_w = fs.width,
            cell_h = fs.height,
            background = ?bg,
            tmux = picker.tmux_detected(),
            elapsed_ms = started.elapsed().as_millis() as u64,
            "graphics mode chosen"
        );
        let mut g = Gfx::new(picker, mode, bg, facts);
        g.kitty_reported = detected == ProtocolType::Kitty;
        if g.mode == GfxMode::Kitty && !g.shm {
            g.apply_budget(cfg.budget_ms);
        }
        g
    }

    /// Over a link without shared memory, every image crosses the tty. Measure the link once and
    /// switch off the classes whose predicted transfer per update exceeds `budget_ms`.
    #[tracing::instrument(skip(self))]
    fn apply_budget(&mut self, budget_ms: f64) {
        let Some(link) = probe_link() else {
            tracing::warn!("link probe got no reply within 2 s; keeping every graphic (no measurement to decide on)");
            self.facts.push(("link".into(), "probe: no reply within 2 s; budget not applied".into()));
            return;
        };
        let cols = crossterm::terminal::size().map(|(c, _)| c).unwrap_or(80);
        let (cw, ch) = self.cell_px();
        self.facts.push(("link".into(), format!("rtt {:.1} ms, {:.1} Mbit/s (144 KB probe)", link.rtt_ms, link.mbit_s)));
        for (i, k) in Kind::ALL.iter().enumerate() {
            let bytes = k.predicted_bytes(cols, cw, ch);
            let ms = bytes * 8.0 / (link.mbit_s * 1e6) * 1e3;
            let on = ms <= budget_ms;
            self.allowed[i] = on;
            tracing::info!(
                kind = k.name(),
                predicted_bytes = bytes as u64,
                transfer_ms = ms,
                budget_ms,
                on,
                "graphic {} because predicted transfer {ms:.1} ms {} budget {budget_ms} ms",
                if on { "kept" } else { "drawn as text" },
                if on { "<=" } else { ">" }
            );
            self.facts.push((
                k.name().into(),
                format!(
                    "{} ({:.0} KB per update, {ms:.1} ms at {:.1} Mbit/s, budget {budget_ms} ms)",
                    if on { "graphics" } else { "text" },
                    bytes / 1000.0,
                    link.mbit_s
                ),
            ));
        }
    }

    pub fn new(picker: Picker, mode: GfxMode, bg: Option<Rgb>, facts: Vec<(String, String)>) -> Gfx {
        let caps = picker.capabilities();
        let (compress, shm) = (caps.contains(&Capability::KittyCompression), caps.contains(&Capability::KittySharedMemory));
        // Image ids are per terminal; start from the clock so two arrtui sessions in one kitty
        // window (rare) don't collide. Kept below 2^24 so the id fits the placeholder colour.
        let seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(1);
        Gfx {
            mode,
            kitty_reported: false,
            picker,
            facts,
            bg,
            cache: HashMap::new(),
            frame: 0,
            next_id: (seed % 0x00F0_0000) + 1,
            deletes: Vec::new(),
            compress,
            shm,
            allowed: [true; 5],
        }
    }

    /// A copy of this renderer forced to another mode (the demo shows several side by side).
    pub fn with_mode(&self, mode: GfxMode) -> Gfx {
        let mut picker = self.picker.clone();
        picker.set_protocol_type(if mode == GfxMode::Kitty { ProtocolType::Kitty } else { ProtocolType::Halfblocks });
        let mut g = Gfx::new(picker, mode, self.bg, self.facts.clone());
        g.kitty_reported = self.kitty_reported;
        g
    }

    /// Cell size in pixels as the picker measured it (for reports).
    pub fn cell_px_pub(&self) -> (u16, u16) {
        let fs = self.picker.font_size();
        (fs.width, fs.height)
    }

    /// Drop every encoded image (the next frame re-encodes and re-transmits).
    pub fn clear_cache(&mut self) {
        let ids = self.cache.drain().filter_map(|(_, e)| e.kitty_id);
        self.deletes.extend(ids);
    }

    /// Start a frame: drop cache entries the policy no longer keeps (see the constants).
    pub fn begin_frame(&mut self) {
        self.frame += 1;
        let now = self.frame;
        let mut drop: Vec<u64> = self
            .cache
            .iter()
            .filter(|(_, e)| !e.picture && now - e.last > SPEC_IDLE_FRAMES)
            .map(|(k, _)| *k)
            .collect();
        let mut pics: Vec<(u64, u64)> = self.cache.iter().filter(|(_, e)| e.picture).map(|(k, e)| (e.last, *k)).collect();
        pics.sort_unstable_by(|a, b| b.cmp(a));
        drop.extend(pics.iter().skip(PICTURES_KEPT).map(|(_, k)| *k));
        let mut total: usize = self.cache.values().map(|e| e.bytes).sum();
        if total > CACHE_BYTES {
            let mut lru: Vec<(u64, u64)> = self.cache.iter().filter(|(_, e)| e.last + 1 < now).map(|(k, e)| (e.last, *k)).collect();
            lru.sort_unstable();
            for (_, k) in lru {
                if total <= CACHE_BYTES {
                    break;
                }
                total -= self.cache[&k].bytes;
                drop.push(k);
            }
        }
        drop.sort_unstable();
        drop.dedup();
        if drop.is_empty() {
            return;
        }
        let mut freed = 0;
        for k in &drop {
            if let Some(e) = self.cache.remove(k) {
                freed += e.bytes;
                self.deletes.extend(e.kitty_id);
            }
        }
        tracing::debug!(
            evicted = drop.len(),
            freed_bytes = freed,
            kept = self.cache.len(),
            kept_bytes = self.cache.values().map(|e| e.bytes).sum::<usize>(),
            "image cache sweep (idle generated images, posters beyond the newest {PICTURES_KEPT}, byte cap)"
        );
    }

    /// Escape sequences deleting evicted images in kitty (frees their storage there). Write them
    /// after a frame; the evicted images are no longer on screen.
    pub fn take_deletes(&mut self) -> Option<String> {
        if self.deletes.is_empty() {
            return None;
        }
        let s: String = self.deletes.drain(..).map(|id| format!("\x1b_Ga=d,d=I,i={id},q=2\x1b\\")).collect();
        Some(s)
    }

    fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = if self.next_id >= 0x00FF_FFFF { 1 } else { self.next_id + 1 };
        id
    }

    pub fn images(&self) -> bool {
        self.mode != GfxMode::Text
    }

    fn cell_px(&self) -> (u32, u32) {
        let fs = self.picker.font_size();
        (fs.width.max(1) as u32, fs.height.max(1) as u32)
    }

    /// Encode `img` (already at the slot's pixel size) for the current mode.
    fn encode(&mut self, img: DynamicImage, area: Rect, fit: bool) -> Option<(Protocol, Option<u32>, usize)> {
        let (cw, ch) = self.cell_px();
        if self.mode == GfxMode::Kitty {
            // Built here rather than by the picker so the id is known and the image can be
            // deleted in kitty when it leaves the cache.
            let (img, cols, rows) = if fit { fit_to_cells(&img, area, cw, ch) } else { (img, area.width, area.height) };
            let bytes = (img.width() * img.height() * 4) as usize;
            let id = self.alloc_id();
            return match Kitty::new(img, Size::new(cols, rows), id, self.picker.tmux_detected(), self.compress, self.shm) {
                Ok(k) => Some((Protocol::Kitty(k), Some(id), bytes)),
                Err(e) => {
                    tracing::warn!(error = %e, w = area.width, h = area.height, "kitty encode failed");
                    None
                }
            };
        }
        let img = flatten(img, self.bg.unwrap_or_else(bg));
        let bytes = (img.width() * img.height() * 4) as usize;
        let resize = if fit { Resize::Scale(Some(FilterType::CatmullRom)) } else { Resize::Fit(None) };
        match self.picker.new_protocol(img, area.as_size(), resize) {
            Ok(p) => Some((p, None, bytes)),
            Err(e) => {
                tracing::warn!(error = %e, w = area.width, h = area.height, mode = ?self.mode, "encoding image failed");
                None
            }
        }
    }

    fn render_cached(&mut self, f: &mut Frame, area: Rect, key: u64, kind: Kind, make: impl FnOnce(u32, u32) -> Option<DynamicImage>) -> bool {
        if !self.images() || area.width == 0 || area.height == 0 || !self.allowed[kind as usize] {
            return false;
        }
        let picture = kind == Kind::Poster;
        let mut h = DefaultHasher::new();
        // The theme generation too, so a theme reload redraws images whose colours are not in `key`
        // (chart baselines, flattened backgrounds).
        (key, area.width, area.height, self.mode, palette::generation()).hash(&mut h);
        let key = h.finish();
        if !self.cache.contains_key(&key) {
            let (cw, ch) = self.cell_px();
            let Some(img) = make(area.width as u32 * cw, area.height as u32 * ch) else { return false };
            let Some((proto, kitty_id, bytes)) = self.encode(img, area, picture) else { return false };
            self.cache.insert(key, Entry { proto, last: self.frame, bytes, kitty_id, picture });
        }
        // Clear inherited modifiers (row highlight REVERSED would swap the placeholder colours
        // kitty uses to identify the image).
        f.buffer_mut().set_style(area, Style::reset());
        let frame = self.frame;
        match self.cache.get_mut(&key) {
            Some(e) => {
                e.last = frame;
                f.render_widget(Image::new(&e.proto).allow_clipping(true), area);
                true
            }
            None => false,
        }
    }

    /// Draw a generated image into `area`. Returns false in text mode (caller draws glyphs).
    pub fn spec(&mut self, f: &mut Frame, area: Rect, spec: &Spec) -> bool {
        let mut h = DefaultHasher::new();
        spec.key(&mut h);
        let key = h.finish();
        let kind = match spec {
            Spec::Dot(_) => Kind::Dot,
            Spec::Bar(..) => Kind::Bar,
            Spec::Chart(_) if area.height <= 1 => Kind::Sparkline,
            Spec::Chart(_) => Kind::Chart,
        };
        self.render_cached(f, area, key, kind, |w, h| Some(draw(spec, w, h)))
    }

    /// Draw a decoded image (a poster) scaled to fit `area`.
    pub fn picture(&mut self, f: &mut Frame, area: Rect, id: &str, img: &DynamicImage) -> bool {
        let mut h = DefaultHasher::new();
        id.hash(&mut h);
        let key = h.finish();
        self.render_cached(f, area, key, Kind::Poster, |_, _| Some(img.clone()))
    }
}

/// Wait for a DA1 reply on stdin (raw mode, nothing else reading). Returns false on timeout.
fn wait_da1(deadline: Instant) -> bool {
    let mut got = Vec::new();
    let mut buf = [0u8; 512];
    loop {
        let left = deadline.saturating_duration_since(Instant::now()).as_millis() as i32;
        if left <= 0 {
            return false;
        }
        let mut pfd = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd; read into a stack buffer of the given length.
        let ready = unsafe { libc::poll(&mut pfd, 1, left) };
        if ready <= 0 {
            return false;
        }
        let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            return false;
        }
        got.extend_from_slice(&buf[..n as usize]);
        if let Some(p) = got.windows(3).position(|w| w == b"\x1b[?")
            && got[p..].contains(&b'c')
        {
            return true;
        }
    }
}

/// Round trip and throughput to the terminal: three bare DA1 queries (minimum = rtt), then a
/// kitty `a=q` (load-test, nothing stored, `q=2` no reply) carrying 144 KB of incompressible
/// pixels followed by DA1. Terminals answer in order, so the second wait covers the transfer.
#[tracing::instrument(ret)]
pub fn probe_link() -> Option<Link> {
    use std::io::Write as _;
    let mut out = std::io::stdout();
    let deadline = Instant::now() + std::time::Duration::from_secs(2);
    let mut rtt = f64::MAX;
    for _ in 0..3 {
        let t = Instant::now();
        out.write_all(b"\x1b[c").ok()?;
        out.flush().ok()?;
        if !wait_da1(deadline) {
            return None;
        }
        rtt = rtt.min(t.elapsed().as_secs_f64() * 1e3);
    }
    // 192×192 RGBA of xorshift noise: zlib cannot shrink it, so its size on the wire is known.
    let (w, h) = (192u32, 192u32);
    let mut x: u32 = 0x9e37_79b9;
    let raw: Vec<u8> = (0..w * h * 4)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect();
    let b64 = base64_encode(&raw);
    let mut seq = String::with_capacity(b64.len() + 4096);
    let chunks: Vec<&[u8]> = b64.as_bytes().chunks(4096).collect();
    for (i, c) in chunks.iter().enumerate() {
        let more = u8::from(i + 1 < chunks.len());
        let c = std::str::from_utf8(c).ok()?;
        if i == 0 {
            seq += &format!("\x1b_Ga=q,q=2,i=16777215,f=32,s={w},v={h},m={more};{c}\x1b\\");
        } else {
            seq += &format!("\x1b_Gm={more};{c}\x1b\\");
        }
    }
    let t = Instant::now();
    out.write_all(seq.as_bytes()).ok()?;
    out.write_all(b"\x1b[c").ok()?;
    out.flush().ok()?;
    if !wait_da1(deadline) {
        return None;
    }
    let total = t.elapsed().as_secs_f64() * 1e3;
    let xfer = (total - rtt).max(0.05);
    let mbit_s = seq.len() as f64 * 8.0 / (xfer / 1e3) / 1e6;
    tracing::debug!(probe_bytes = seq.len(), total_ms = total, rtt_ms = rtt, "link probe timings");
    Some(Link { rtt_ms: rtt, mbit_s })
}

fn base64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                s.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                s.push('=');
            }
        }
    }
    s
}

/// Scale `img` to fit `area` keeping its aspect ratio, then pad it (transparent, bottom/right) to
/// whole cells, so kitty places it 1:1 without its own scaling. Returns the image and its cells.
fn fit_to_cells(img: &DynamicImage, area: Rect, cw: u32, ch: u32) -> (DynamicImage, u16, u16) {
    let (aw, ah) = (area.width as u32 * cw, area.height as u32 * ch);
    let scale = (aw as f64 / img.width().max(1) as f64).min(ah as f64 / img.height().max(1) as f64);
    let (tw, th) = (((img.width() as f64 * scale) as u32).max(1), ((img.height() as f64 * scale) as u32).max(1));
    let scaled = img.resize_exact(tw, th, FilterType::CatmullRom);
    let (cols, rows) = (tw.div_ceil(cw).min(area.width as u32), th.div_ceil(ch).min(area.height as u32));
    let mut canvas = RgbaImage::new(cols * cw, rows * ch);
    image::imageops::overlay(&mut canvas, &scaled.to_rgba8(), 0, 0);
    (DynamicImage::ImageRgba8(canvas), cols as u16, rows as u16)
}

/// Composite onto a solid background (half-blocks have no alpha).
fn flatten(img: DynamicImage, bg: Rgb) -> DynamicImage {
    let mut rgba = img.to_rgba8();
    for p in rgba.pixels_mut() {
        let a = p[3] as u32;
        for i in 0..3 {
            p[i] = ((p[i] as u32 * a + bg[i] as u32 * (255 - a)) / 255) as u8;
        }
        p[3] = 255;
    }
    DynamicImage::ImageRgba8(rgba)
}

fn color(c: Rgb, alpha: f32) -> tiny_skia::Color {
    tiny_skia::Color::from_rgba8(c[0], c[1], c[2], (alpha.clamp(0.0, 1.0) * 255.0) as u8)
}

fn paint(c: Rgb, alpha: f32) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color(color(c, alpha));
    p.anti_alias = true;
    p
}

fn to_image(p: &Pixmap) -> DynamicImage {
    let mut img = RgbaImage::new(p.width(), p.height());
    for (dst, src) in img.pixels_mut().zip(p.pixels()) {
        let c = src.demultiply();
        *dst = image::Rgba([c.red(), c.green(), c.blue(), c.alpha()]);
    }
    DynamicImage::ImageRgba8(img)
}

/// Render a spec at `w`×`h` pixels on a transparent background.
pub fn draw(spec: &Spec, w: u32, h: u32) -> DynamicImage {
    let Some(mut pm) = Pixmap::new(w.max(1), h.max(1)) else {
        return DynamicImage::new_rgba8(1, 1);
    };
    let (wf, hf) = (w as f32, h as f32);
    let id = Transform::identity();
    match spec {
        Spec::Dot(c) => {
            let r = wf.min(hf) * 0.22;
            let (cx, cy) = (hf.min(wf) * 0.5, hf * 0.5);
            if let Some(halo) = PathBuilder::from_circle(cx, cy, r * 1.9) {
                pm.fill_path(&halo, &paint(*c, 0.16), FillRule::Winding, id, None);
            }
            if let Some(dot) = PathBuilder::from_circle(cx, cy, r) {
                pm.fill_path(&dot, &paint(*c, 0.95), FillRule::Winding, id, None);
            }
        }
        Spec::Bar(frac, c) => {
            let t = (hf * 0.24).max(2.0);
            let (x0, x1, cy) = (t / 2.0 + 1.0, wf - t / 2.0 - 1.0, hf * 0.5);
            let stroke = Stroke { width: t, line_cap: LineCap::Round, ..Default::default() };
            let mut track = PathBuilder::new();
            track.move_to(x0, cy);
            track.line_to(x1.max(x0 + 0.1), cy);
            if let Some(p) = track.finish() {
                pm.stroke_path(&p, &paint(*c, 0.20), &stroke, id, None);
            }
            let end = x0 + (x1 - x0) * frac.clamp(0.0, 1.0) as f32;
            if end > x0 + 0.5 {
                let mut fill = PathBuilder::new();
                fill.move_to(x0, cy);
                fill.line_to(end, cy);
                let mut p = paint(*c, 1.0);
                if let Some(g) = LinearGradient::new(
                    Point::from_xy(x0, cy),
                    Point::from_xy(end, cy),
                    vec![GradientStop::new(0.0, color(*c, 0.55)), GradientStop::new(1.0, color(*c, 1.0))],
                    SpreadMode::Pad,
                    id,
                ) {
                    p.shader = g;
                }
                if let Some(path) = fill.finish() {
                    pm.stroke_path(&path, &p, &stroke, id, None);
                }
            }
        }
        Spec::Chart(series) => {
            let max = series
                .iter()
                .flat_map(|(v, _)| v.iter().copied())
                .fold(0.0_f64, f64::max)
                .max(1e-9);
            let lw = (hf / 22.0).clamp(1.2, 2.5);
            let (top, bottom) = (lw * 1.5, hf - lw);
            let base = PathBuilder::from_rect(tiny_skia::Rect::from_xywh(0.0, bottom, wf, 1.0).unwrap_or_else(|| {
                tiny_skia::Rect::from_xywh(0.0, 0.0, 1.0, 1.0).unwrap()
            }));
            pm.fill_path(&base, &paint(muted(), 0.18), FillRule::Winding, id, None);
            for (si, (vals, c)) in series.iter().enumerate() {
                if vals.len() < 2 {
                    continue;
                }
                let n = vals.len() as f32 - 1.0;
                let pt = |i: usize, v: f64| {
                    (i as f32 / n * (wf - lw) + lw / 2.0, bottom - (v / max) as f32 * (bottom - top))
                };
                let mut line = PathBuilder::new();
                for (i, v) in vals.iter().enumerate() {
                    let (x, y) = pt(i, *v);
                    if i == 0 { line.move_to(x, y) } else { line.line_to(x, y) }
                }
                if si == 0 {
                    let mut area = PathBuilder::new();
                    area.move_to(pt(0, 0.0).0, bottom);
                    for (i, v) in vals.iter().enumerate() {
                        let (x, y) = pt(i, *v);
                        area.line_to(x, y);
                    }
                    area.line_to(pt(vals.len() - 1, 0.0).0, bottom);
                    area.close();
                    if let (Some(a), Some(g)) = (
                        area.finish(),
                        LinearGradient::new(
                            Point::from_xy(0.0, top),
                            Point::from_xy(0.0, bottom),
                            vec![GradientStop::new(0.0, color(*c, 0.32)), GradientStop::new(1.0, color(*c, 0.02))],
                            SpreadMode::Pad,
                            id,
                        ),
                    ) {
                        let mut p = paint(*c, 1.0);
                        p.shader = g;
                        pm.fill_path(&a, &p, FillRule::Winding, id, None);
                    }
                }
                if let Some(l) = line.finish() {
                    let stroke = Stroke { width: lw, line_cap: LineCap::Round, line_join: LineJoin::Round, ..Default::default() };
                    pm.stroke_path(&l, &paint(*c, 0.95), &stroke, id, None);
                }
            }
        }
    }
    to_image(&pm)
}

// ---------- text-mode equivalents ----------

/// `▁▂▃▄▅▆▇█` sparkline of `vals` squeezed into `width` columns (max per column).
pub fn text_sparkline(vals: &[f64], width: usize) -> String {
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    if vals.is_empty() || width == 0 {
        return String::new();
    }
    let cols: Vec<f64> = (0..width)
        .map(|c| {
            let a = c * vals.len() / width;
            let b = ((c + 1) * vals.len() / width).max(a + 1).min(vals.len());
            vals[a..b].iter().copied().fold(0.0, f64::max)
        })
        .collect();
    let max = cols.iter().copied().fold(0.0, f64::max);
    cols.iter()
        .map(|v| if max <= 0.0 || *v <= 0.0 { ' ' } else { BARS[((v / max) * 7.0).round() as usize] })
        .collect()
}

/// Eighth-block progress bar, `width` columns.
pub fn text_bar(frac: f64, width: usize) -> String {
    const PARTS: [char; 8] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉'];
    let total = (frac.clamp(0.0, 1.0) * width as f64 * 8.0).round() as usize;
    let mut s = "█".repeat(total / 8);
    if total / 8 < width {
        s.push(PARTS[total % 8]);
        s.push_str(&" ".repeat(width - total / 8 - 1));
    }
    s
}

pub fn rgb(c: Rgb) -> ratatui::style::Color {
    ratatui::style::Color::Rgb(c[0], c[1], c[2])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_rfc4648() {
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
    }

    #[test]
    fn prediction_matches_bench() {
        // bench-graphics at 213 columns, 15×31 px cells: chart strip zlib 72 042 bytes/update.
        let chart = Kind::Chart.predicted_bytes(213, 15, 31);
        assert!((chart - 72_042.0).abs() / 72_042.0 < 0.05, "{chart}");
    }

    #[test]
    fn text_fallbacks() {
        assert_eq!(text_bar(0.5, 4), "██  ");
        assert_eq!(text_bar(1.0, 3), "███");
        assert_eq!(text_bar(0.0, 2), "  ");
        assert_eq!(text_sparkline(&[0.0, 1.0, 2.0, 4.0], 4), " ▃▅█");
    }

    #[test]
    fn draws_at_requested_size() {
        for spec in [Spec::Dot(ok()), Spec::Bar(0.4, info()), Spec::Chart(&[(&[1.0, 3.0, 2.0], info())])] {
            let img = draw(&spec, 40, 21);
            assert_eq!((img.width(), img.height()), (40, 21));
            assert!(img.to_rgba8().pixels().any(|p| p[3] > 0), "{spec:?} drew nothing");
        }
    }
}
