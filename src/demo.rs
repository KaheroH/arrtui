//! `arrtui demo-graphics`: the same poster, chart, progress bars, state dots and heading drawn
//! three ways (kitty graphics, half-blocks, text), so the fallback can be chosen by eye.
//! Run it in kitty and in Termux. Below 90 columns it shows one renderer at a time (Tab / ← →).

use std::path::{Path, PathBuf};

use color_eyre::eyre::Result;
use crossterm::event::{Event, EventStream, KeyCode, KeyEventKind};
use futures::StreamExt;
use image::DynamicImage;
use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::{Style, Stylize},
    text::{Line, Span},
    widgets::{Paragraph, Wrap},
    DefaultTerminal, Frame,
};

use crate::gfx::{self, Gfx, GfxMode, Spec};

/// First `poster.jpg`/`folder.jpg` under `dir` (series and movie folders carry one).
fn find_poster(dir: &Path, depth: u32) -> Option<PathBuf> {
    if depth == 0 {
        return None;
    }
    let mut entries: Vec<_> = std::fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in &entries {
        if p.is_file() && matches!(p.file_name().and_then(|n| n.to_str()), Some("poster.jpg" | "folder.jpg")) {
            return Some(p.clone());
        }
    }
    entries.iter().filter(|p| p.is_dir()).find_map(|p| find_poster(p, depth - 1))
}

pub(crate) fn load_poster(explicit: Option<PathBuf>) -> (Option<DynamicImage>, String) {
    let path = explicit.or_else(|| {
        ["/data/media/tv", "/data/media/movies", "/data/media/anime"]
            .iter()
            .find_map(|d| find_poster(Path::new(d), 2))
    });
    match path {
        Some(p) => match image::open(&p) {
            Ok(img) => {
                tracing::info!(path = %p.display(), w = img.width(), h = img.height(), "demo poster loaded");
                (Some(img), p.display().to_string())
            }
            Err(e) => {
                tracing::warn!(path = %p.display(), error = %e, "demo poster unreadable");
                (None, format!("{}: {e}", p.display()))
            }
        },
        None => (None, "no poster found (pass --image PATH)".into()),
    }
}

/// Deterministic sample series: a slow wave with bursts, and a sparse "warnings" series.
fn sample_series() -> (Vec<f64>, Vec<f64>) {
    let all: Vec<f64> = (0..60)
        .map(|i| {
            let x = i as f64;
            8.0 + 5.0 * (x / 7.0).sin() + if i % 13 == 0 { 9.0 } else { 0.0 } + ((i * 37) % 5) as f64
        })
        .collect();
    let warn: Vec<f64> = (0..60).map(|i| if i % 13 == 0 { 4.0 } else if i % 7 == 0 { 1.0 } else { 0.0 }).collect();
    (all, warn)
}

struct Sample {
    poster: Option<DynamicImage>,
    poster_src: String,
    all: Vec<f64>,
    warn: Vec<f64>,
}

fn column(f: &mut Frame, area: Rect, g: &mut Gfx, s: &Sample, title: &str) {
    let b = palette::tui::chrome::block(palette::tui::chrome::title(title), false);
    let inner = b.inner(area);
    f.render_widget(b, area);
    if g.mode == GfxMode::Kitty && !g.kitty_reported {
        f.render_widget(
            Paragraph::new("This terminal did not answer the kitty graphics query, so nothing is drawn here (placeholders would show as boxes).")
                .wrap(Wrap { trim: false })
                .fg(palette::tui::muted()),
            inner,
        );
        return;
    }
    let rows = Layout::vertical([
        Constraint::Length(13), // poster
        Constraint::Length(1),
        Constraint::Length(1), // chart label
        Constraint::Length(5), // chart
        Constraint::Length(1),
        Constraint::Length(3), // bars
        Constraint::Length(1),
        Constraint::Length(1), // dots
        Constraint::Length(1),
        Constraint::Length(2), // heading
        Constraint::Min(0),
    ])
    .split(inner);

    // Poster
    let prect = Rect { width: rows[0].width.min(18), ..rows[0] };
    match &s.poster {
        Some(img) if g.images() => {
            g.picture(f, prect, &s.poster_src, img);
        }
        Some(_) => f.render_widget(Paragraph::new("(text mode: no image)\nposter file:\n".to_string() + &s.poster_src).wrap(Wrap { trim: false }).fg(palette::tui::muted()), rows[0]),
        None => f.render_widget(Paragraph::new(s.poster_src.clone()).wrap(Wrap { trim: false }).fg(palette::tui::muted()), rows[0]),
    }

    // Chart
    f.render_widget(Paragraph::new("records/min (blue) and WRN+ (amber), 60 points".fg(palette::tui::muted())), rows[2]);
    if !g.spec(f, rows[3], &Spec::Chart(&[(&s.all, gfx::info()), (&s.warn, gfx::warn())])) {
        let w = rows[3].width as usize;
        f.render_widget(
            Paragraph::new(vec![
                Line::from(Span::styled(gfx::text_sparkline(&s.all, w), Style::new().fg(gfx::rgb(gfx::info())))),
                Line::from(Span::styled(gfx::text_sparkline(&s.warn, w), Style::new().fg(gfx::rgb(gfx::warn())))),
            ]),
            rows[3],
        );
    }

    // Bars
    for (i, frac) in [0.25, 0.6, 0.95].iter().enumerate() {
        let r = Rect { y: rows[5].y + i as u16, height: 1, ..rows[5] };
        let [label, bar] = Layout::horizontal([Constraint::Length(5), Constraint::Length(14)]).areas(r);
        f.render_widget(Paragraph::new(format!("{:>3.0}%", frac * 100.0)), label);
        if !g.spec(f, bar, &Spec::Bar(*frac, gfx::info())) {
            f.render_widget(Paragraph::new(gfx::text_bar(*frac, bar.width as usize)).fg(gfx::rgb(gfx::info())), bar);
        }
    }

    // Dots
    let mut x = rows[7].x;
    for (c, label) in [(gfx::ok(), "active"), (gfx::warn(), "activating"), (gfx::error(), "failed"), (gfx::muted(), "inactive")] {
        let dot = Rect { x, width: 2, ..rows[7] };
        if !g.spec(f, dot, &Spec::Dot(c)) {
            f.render_widget(Paragraph::new("●").fg(gfx::rgb(c)), dot);
        }
        let lw = label.len() as u16 + 1;
        if x + 2 + lw > rows[7].right() {
            break;
        }
        f.render_widget(Paragraph::new(label).fg(palette::tui::muted()), Rect { x: x + 2, width: lw, ..rows[7] });
        x += 2 + lw;
    }

}

pub async fn run(terminal: &mut DefaultTerminal, gfx: Gfx, image: Option<PathBuf>) -> Result<()> {
    let (poster, poster_src) = load_poster(image);
    let (all, warn) = sample_series();
    let sample = Sample { poster, poster_src, all, warn };
    let mut renderers = [
        (gfx.with_mode(GfxMode::Kitty), "Kitty graphics"),
        (gfx.with_mode(GfxMode::Halfblocks), "Half-blocks"),
        (gfx.with_mode(GfxMode::Text), "Text"),
    ];
    let mut page = 0usize;
    let mut events = EventStream::new();
    loop {
        terminal.draw(|f| {
            let area = f.area();
            let facts: Vec<Line> = std::iter::once(Line::from("arrtui demo-graphics — q quits, Tab / ← → switch column when narrow".bold()))
                .chain(gfx.facts.iter().map(|(k, v)| Line::from(format!("{k}: {v}"))))
                .chain(std::iter::once(Line::from(format!("poster: {}", sample.poster_src))))
                .collect();
            let fh = facts.len() as u16;
            let [head, body] = Layout::vertical([Constraint::Length(fh), Constraint::Min(10)]).areas(area);
            f.render_widget(Paragraph::new(facts).wrap(Wrap { trim: false }), head);
            for (g, _) in renderers.iter_mut() {
                g.begin_frame();
            }
            if area.width >= 90 {
                let cols = Layout::horizontal([Constraint::Ratio(1, 3); 3]).split(body);
                for (i, (g, title)) in renderers.iter_mut().enumerate() {
                    column(f, cols[i], g, &sample, title);
                }
            } else {
                let (g, title) = &mut renderers[page];
                column(f, body, g, &sample, &format!("{title} ({}/3)", page + 1));
            }
        })?;
        for (g, _) in renderers.iter_mut() {
            if let Some(d) = g.take_deletes() {
                use std::io::Write as _;
                terminal.backend_mut().write_all(d.as_bytes())?;
                terminal.backend_mut().flush()?;
            }
        }
        match events.next().await {
            Some(Ok(Event::Key(k))) if k.kind == KeyEventKind::Press => match k.code {
                KeyCode::Char('q') | KeyCode::Esc => break,
                KeyCode::Tab | KeyCode::Right | KeyCode::Char('i') => page = (page + 1) % 3,
                KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => page = (page + 2) % 3,
                _ => {}
            },
            Some(Ok(_)) => {}
            Some(Err(e)) => return Err(e.into()),
            None => break,
        }
    }
    Ok(())
}
