//! `arrtui bench-graphics`: measures every graphic arrtui draws, in every renderer the terminal
//! supports, inside the real terminal.
//!
//! Per frame it records:
//! - `build`: CPU time inside the draw closure (rasterising, encoding, laying out cells);
//! - `draw`: `build` plus ratatui's diff, the write to the pty and the flush;
//! - `ack`: from the end of the flush until the terminal answers a DA1 query (`CSI c`). Terminals
//!   answer in input order, so the reply means everything before it was parsed (for kitty that
//!   includes decoding and storing the image). Kitty paints on its next refresh after that;
//! - `bytes`: bytes written for the frame.
//!
//! Each case is drawn `iterations` times with fresh data (every image is new, as on a data
//! refresh), then once more unchanged (as on the 1 s tick). Results go to
//! `<log dir>/bench-<time>.jsonl` and to stdout after the terminal is restored.

use std::{
    io::{Read as _, Write},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc,
    },
    time::{Duration, Instant},
};

use color_eyre::eyre::Result;
use image::{imageops::FilterType, DynamicImage};
use ratatui::{
    backend::CrosstermBackend,
    layout::Rect,
    style::{Style, Stylize},
    text::{Line, Span},
    widgets::{Clear, Paragraph},
    Terminal,
};
use ratatui_image::picker::{cap_parser::QueryStdioOptions, Capability, Picker, ProtocolType};
use serde::Serialize;

use crate::gfx::{self, Gfx, GfxMode, Spec};

/// Writer that counts what passes through it.
struct Counting<W: Write> {
    inner: W,
    n: Arc<AtomicU64>,
}

impl<W: Write> Write for Counting<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let k = self.inner.write(buf)?;
        self.n.fetch_add(k as u64, Ordering::Relaxed);
        Ok(k)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

type Term = Terminal<CrosstermBackend<Counting<std::io::Stdout>>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Case {
    Dot,
    Sparkline,
    Bar,
    ChartStrip,
    Poster,
}

impl Case {
    const ALL: [Case; 5] = [Case::Dot, Case::Sparkline, Case::Bar, Case::ChartStrip, Case::Poster];

    /// What one frame of this case contains (mirrors the real layouts).
    fn label(self, w: u16) -> String {
        match self {
            Case::Dot => "status dot 2×1, ×9 (Status)".into(),
            Case::Sparkline => "log sparkline 14×1, ×9 (Status, Large)".into(),
            Case::Bar => "progress bar 12×1, ×20 (Queue)".into(),
            Case::ChartStrip => format!("chart strip {}×4 (Queue, Logs)", w.saturating_sub(2)),
            Case::Poster => "poster 18×13 (Add, Library)".into(),
        }
    }
}

#[derive(Default, Clone, Copy, Serialize)]
struct Frame {
    build_us: u64,
    draw_us: u64,
    ack_us: Option<u64>,
    bytes: u64,
}

impl Frame {
    fn total_us(&self) -> Option<u64> {
        self.ack_us.map(|a| self.draw_us + a)
    }
}

#[derive(Serialize)]
struct Row {
    case: Case,
    label: String,
    renderer: String,
    cols: u16,
    rows: u16,
    cell_px: (u16, u16),
    first: Frame,
    changed: Vec<Frame>,
    unchanged: Frame,
    rss_kb_delta: i64,
    kitty_rss_kb_delta: Option<i64>,
}

struct Stdin {
    rx: mpsc::Receiver<Vec<u8>>,
}

impl Stdin {
    fn start() -> Stdin {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            let mut stdin = std::io::stdin();
            while let Ok(n) = stdin.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        Stdin { rx }
    }

    /// Send DA1 and wait for its reply. Returns the wait, or None after 3 s.
    fn ack(&self, term: &mut Term) -> Option<u64> {
        while self.rx.try_recv().is_ok() {}
        let w = &mut term.backend_mut();
        let started = Instant::now();
        if w.write_all(b"\x1b[c").and_then(|_| Write::flush(w)).is_err() {
            return None;
        }
        let mut got = Vec::new();
        let deadline = started + Duration::from_secs(3);
        loop {
            let left = deadline.checked_duration_since(Instant::now())?;
            got.extend(self.rx.recv_timeout(left).ok()?);
            if let Some(p) = got.windows(3).position(|w| w == b"\x1b[?")
                && got[p..].contains(&b'c')
            {
                return Some(started.elapsed().as_micros() as u64);
            }
        }
    }
}

fn rss_kb(pid: &str) -> Option<i64> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    s.lines().find(|l| l.starts_with("VmRSS:"))?.split_whitespace().nth(1)?.parse().ok()
}

/// The nearest ancestor process named `kitty`, if the terminal runs on this machine.
fn kitty_pid() -> Option<String> {
    let mut pid = std::process::id().to_string();
    for _ in 0..12 {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let (l, r) = (stat.find('(')?, stat.rfind(')')?);
        // nixpkgs wraps the binary, so the process is `.kitty-wrapped`.
        if matches!(&stat[l + 1..r], "kitty" | ".kitty-wrapped") {
            return Some(pid);
        }
        pid = stat[r + 2..].split_whitespace().nth(1)?.to_string();
        if pid == "0" || pid == "1" {
            return None;
        }
    }
    None
}

/// Small deterministic generator so each iteration's data differ.
struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> f64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 33) as f64 / (1u64 << 31) as f64
    }
    fn series(&mut self, n: usize, scale: f64) -> Vec<f64> {
        (0..n).map(|_| (self.next() * scale).floor()).collect()
    }
}

struct Data {
    dots: Vec<gfx::Rgb>,
    spark: Vec<(Vec<f64>, Vec<f64>)>,
    bars: Vec<f64>,
    chart: (Vec<f64>, Vec<f64>),
    poster_id: String,
}

fn data(seed: u64) -> Data {
    let mut r = Lcg(seed.wrapping_mul(7919) + 1);
    let palette = [gfx::ok(), gfx::warn(), gfx::error(), gfx::muted()];
    Data {
        dots: (0..9).map(|i| palette[(i + seed as usize) % 4]).collect(),
        spark: (0..9).map(|_| (r.series(60, 40.0), r.series(60, 5.0))).collect(),
        bars: (0..20).map(|_| r.next()).collect(),
        chart: (r.series(60, 900.0), r.series(60, 30.0)),
        poster_id: format!("poster-{seed}"),
    }
}

fn draw_case(f: &mut ratatui::Frame, g: &mut Gfx, case: Case, d: &Data, poster: Option<&DynamicImage>) {
    let a = f.area();
    match case {
        Case::Dot => {
            for (i, c) in d.dots.iter().enumerate() {
                let r = Rect::new(1, 1 + i as u16, 2, 1);
                if !g.spec(f, r, &Spec::Dot(*c)) {
                    f.render_widget(Paragraph::new("●").fg(gfx::rgb(*c)), r);
                }
            }
        }
        Case::Sparkline => {
            for (i, (all, warn)) in d.spark.iter().enumerate() {
                let r = Rect::new(1, 1 + i as u16, 14, 1);
                if !g.spec(f, r, &Spec::Chart(&[(all, gfx::info()), (warn, gfx::warn())])) {
                    f.render_widget(Paragraph::new(gfx::text_sparkline(all, 14)).fg(gfx::rgb(gfx::info())), r);
                }
            }
        }
        Case::Bar => {
            for (i, frac) in d.bars.iter().enumerate() {
                let r = Rect::new(1, 1 + i as u16, 12, 1);
                if !g.spec(f, r, &Spec::Bar(*frac, gfx::info())) {
                    f.render_widget(Paragraph::new(gfx::text_bar(*frac, 12)).fg(gfx::rgb(gfx::info())), r);
                }
            }
        }
        Case::ChartStrip => {
            let r = Rect::new(1, 1, a.width.saturating_sub(2), 4);
            let (all, warn) = &d.chart;
            if !g.spec(f, r, &Spec::Chart(&[(all, gfx::info()), (warn, gfx::warn())])) {
                let w = r.width as usize;
                f.render_widget(
                    Paragraph::new(vec![
                        Line::from(Span::styled(gfx::text_sparkline(all, w), Style::new().fg(gfx::rgb(gfx::info())))),
                        Line::from(Span::styled(gfx::text_sparkline(warn, w), Style::new().fg(gfx::rgb(gfx::warn())))),
                    ]),
                    r,
                );
            }
        }
        Case::Poster => {
            let r = Rect::new(1, 1, 18.min(a.width), 13.min(a.height));
            let drawn = poster.is_some_and(|p| g.picture(f, r, &d.poster_id, p));
            if !drawn {
                f.render_widget(Paragraph::new(format!("poster: /MediaCover/{}/poster-250.jpg", d.poster_id)).fg(palette::tui::muted()), r);
            }
        }

    }
}

fn frame(term: &mut Term, input: &Stdin, n: &AtomicU64, g: &mut Gfx, draw: impl FnOnce(&mut ratatui::Frame, &mut Gfx)) -> Result<Frame> {
    let before = n.load(Ordering::Relaxed);
    let mut build = 0;
    let t = Instant::now();
    term.draw(|f| {
        let b = Instant::now();
        g.begin_frame();
        draw(f, g);
        build = b.elapsed().as_micros() as u64;
    })?;
    // Same order as the app: deletes of evicted images go out right after the frame.
    if let Some(d) = g.take_deletes() {
        term.backend_mut().write_all(d.as_bytes())?;
        Write::flush(term.backend_mut())?;
    }
    let draw_us = t.elapsed().as_micros() as u64;
    let bytes = n.load(Ordering::Relaxed) - before;
    let ack_us = input.ack(term);
    Ok(Frame { build_us: build, draw_us, ack_us, bytes })
}

fn query(opts: QueryStdioOptions) -> Option<Picker> {
    match Picker::from_query_stdio_with_options(opts) {
        Ok(p) => Some(p),
        Err(e) => {
            tracing::warn!(error = %e, "bench: terminal query failed");
            None
        }
    }
}

/// Renderers to compare: text and half-blocks always; kitty (raw, zlib, shared memory) when the
/// terminal answers each capability.
fn renderers() -> Vec<(String, Gfx)> {
    let base = || QueryStdioOptions { terminal_background_color_osc: true, ..Default::default() };
    let plain = query(base());
    let zlib = query(QueryStdioOptions { kitty_compression: true, ..base() });
    let shm = query(QueryStdioOptions { kitty_shared_memory_object: QueryStdioOptions::probe_kitty_smo(), ..base() });
    let mut out = Vec::new();
    let Some(plain) = plain else {
        out.push(("text".into(), Gfx::default()));
        return out;
    };
    let caps = plain.capabilities().clone();
    let bg = caps.iter().find_map(|c| match c {
        Capability::Background(r, g, b) => Some([*r, *g, *b]),
        _ => None,
    });
    let mk = |mut p: Picker, mode: GfxMode| {
        p.set_protocol_type(if mode == GfxMode::Kitty { ProtocolType::Kitty } else { ProtocolType::Halfblocks });
        let mut g = Gfx::new(p, mode, bg, Vec::new());
        g.kitty_reported = mode == GfxMode::Kitty;
        g
    };
    out.push(("text".into(), mk(plain.clone(), GfxMode::Text)));
    out.push(("half-blocks".into(), mk(plain.clone(), GfxMode::Halfblocks)));
    if plain.protocol_type() == ProtocolType::Kitty {
        out.push(("kitty raw".into(), mk(plain, GfxMode::Kitty)));
        if let Some(z) = zlib.filter(|p| p.capabilities().contains(&Capability::KittyCompression)) {
            out.push(("kitty zlib".into(), mk(z, GfxMode::Kitty)));
        }
        if let Some(s) = shm.filter(|p| p.capabilities().contains(&Capability::KittySharedMemory)) {
            out.push(("kitty shm".into(), mk(s, GfxMode::Kitty)));
        }
    }
    out
}

#[tracing::instrument(skip_all, fields(iterations))]
pub fn run(iterations: usize, image: Option<std::path::PathBuf>, log_dir: &std::path::Path) -> Result<String> {
    // Poster: decode and shrink once, as the app does off the UI thread.
    let t = Instant::now();
    let (poster, poster_src) = crate::demo::load_poster(image);
    let poster = poster.map(|p| if p.width() > 300 || p.height() > 450 { p.resize(300, 450, FilterType::CatmullRom) } else { p });
    let poster_prep_us = t.elapsed().as_micros() as u64;
    tracing::info!(poster_prep_us, %poster_src, "bench poster prepared (decode + resize to ≤300×450)");

    let renderers = renderers();
    let input = Stdin::start();
    let n = Arc::new(AtomicU64::new(0));
    let mut term: Term = Terminal::new(CrosstermBackend::new(Counting { inner: std::io::stdout(), n: n.clone() }))?;
    let size = term.size()?;
    let kitty = kitty_pid();
    let me = std::process::id().to_string();
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let path = log_dir.join(format!("bench-{stamp}.jsonl"));
    let mut out = std::fs::File::create(&path)?;
    let mut rows = Vec::new();

    for (name, mut g) in renderers {
        let cell = g.cell_px_pub();
        for case in Case::ALL {
            // Clean slate: empty screen, kitty images deleted, empty cache.
            g.clear_cache();
            term.draw(|f| f.render_widget(Clear, f.area()))?;
            if let Some(d) = g.take_deletes() {
                term.backend_mut().write_all(d.as_bytes())?;
            }
            input.ack(&mut term);
            let (rss0, krss0) = (rss_kb(&me), kitty.as_deref().and_then(rss_kb));

            let first = frame(&mut term, &input, &n, &mut g, |f, g| draw_case(f, g, case, &data(0), poster.as_ref()))?;
            let mut changed = Vec::new();
            for i in 1..=iterations as u64 {
                let d = data(i);
                changed.push(frame(&mut term, &input, &n, &mut g, |f, g| draw_case(f, g, case, &d, poster.as_ref()))?);
            }
            let last = data(iterations as u64);
            let unchanged = frame(&mut term, &input, &n, &mut g, |f, g| draw_case(f, g, case, &last, poster.as_ref()))?;
            let row = Row {
                case,
                label: case.label(size.width),
                renderer: name.clone(),
                cols: size.width,
                rows: size.height,
                cell_px: cell,
                first,
                changed,
                unchanged,
                rss_kb_delta: rss_kb(&me).zip(rss0).map(|(a, b)| a - b).unwrap_or(0),
                kitty_rss_kb_delta: kitty.as_deref().and_then(rss_kb).zip(krss0).map(|(a, b)| a - b),
            };
            tracing::info!(case = ?case, renderer = %name, first_us = ?first.total_us(), "bench case done");
            serde_json::to_writer(&mut out, &row)?;
            writeln!(out)?;
            rows.push(row);
        }
    }
    term.draw(|f| f.render_widget(Clear, f.area()))?;
    let _ = term.backend_mut().write_all(b"\x1b_Ga=d,d=A\x1b\\");
    let text = report(&rows, &path, poster_prep_us, &poster_src, kitty.is_some());
    std::fs::write(path.with_extension("txt"), &text)?;
    tracing::info!(report = %path.with_extension("txt").display(), "bench finished");
    Ok(text)
}

fn pct(v: &mut [u64], p: f64) -> u64 {
    if v.is_empty() {
        return 0;
    }
    v.sort_unstable();
    v[((v.len() - 1) as f64 * p).round() as usize]
}

fn ms(us: u64) -> String {
    format!("{:.2}", us as f64 / 1000.0)
}

fn report(rows: &[Row], path: &std::path::Path, poster_prep_us: u64, poster_src: &str, local_kitty: bool) -> String {
    let mut s = String::new();
    if let Some(r) = rows.first() {
        s += &format!("terminal {}×{} cells, cell {}×{} px, TERM={}\n", r.cols, r.rows, r.cell_px.0, r.cell_px.1, std::env::var("TERM").unwrap_or_default());
    }
    s += &format!("poster {poster_src}: decode + resize {} ms (off the UI thread in the app)\n", ms(poster_prep_us));
    s += "times in ms; total = draw (build + diff + write + flush) + terminal ack (DA1 reply)\n";
    s += "changed = new data every frame (median / p95 of the iterations); unchg B = bytes for a redraw with the same data\n";
    s += "rss KB = growth over the case (first + changed frames) of arrtui / of the kitty process\n\n";
    s += &format!(
        "{:<40} {:<12} {:>9} {:>9} {:>9} {:>9} {:>10} {:>10} {:>9} {:>9}\n",
        "case", "renderer", "first", "chg med", "chg p95", "build med", "bytes/chg", "unchg B", "rss KB", if local_kitty { "kitty KB" } else { "" }
    );
    for r in rows {
        let mut tot: Vec<u64> = r.changed.iter().filter_map(Frame::total_us).collect();
        let mut build: Vec<u64> = r.changed.iter().map(|f| f.build_us).collect();
        let mut bytes: Vec<u64> = r.changed.iter().map(|f| f.bytes).collect();
        s += &format!(
            "{:<40} {:<12} {:>9} {:>9} {:>9} {:>9} {:>10} {:>10} {:>9} {:>9}\n",
            r.label,
            r.renderer,
            r.first.total_us().map(ms).unwrap_or("timeout".into()),
            ms(pct(&mut tot.clone(), 0.5)),
            ms(pct(&mut tot, 0.95)),
            ms(pct(&mut build, 0.5)),
            pct(&mut bytes, 0.5),
            r.unchanged.bytes,
            r.rss_kb_delta,
            r.kitty_rss_kb_delta.map(|k| k.to_string()).unwrap_or_default(),
        );
    }
    s += &format!("\nraw frames: {}\n", path.display());
    s
}
