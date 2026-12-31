//! Rendering, in two configurations:
//!
//! - Large: list and detail together (side by side from 140 columns, stacked below that), every
//!   column.
//! - Small: one pane at a time. The list fills the screen; Enter opens the detail full-screen and
//!   Esc goes back. Low-priority columns are dropped.
//!
//! The header is one line: a breadcrumb of where you are (view › service › drill-down) and the
//! view numbers on the right.
//!
//! Graphics (dots, progress bars, charts, posters) go through `Gfx`; in text mode the same slots
//! get glyphs instead.

use ratatui::{
    layout::{Constraint, Flex, Layout, Rect},
    style::{Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Cell, Clear, Paragraph, Row, Table, TableState, Wrap},
    Frame,
};
use palette::tui::{self as p, chrome};
use unicode_width::UnicodeWidthStr;

use crate::{
    api::human_bytes,
    app::{AddForm, App, Depth, Field, GroupSort, Input, Modal, PosterState, Profile, Tab},
    gfx::{self, Gfx, Spec},
    logs::{Level, LevelSource},
    model::{PosterSrc, Section},
    services::ServiceId,
};

/// Large profile: list and detail side by side from this width, stacked below it.
const SIDE_BY_SIDE: u16 = 140;

fn level_style(l: Level) -> Style {
    match l {
        Level::Trace | Level::Debug => Style::new().fg(p::muted()),
        Level::Info => Style::new(),
        Level::Warn => Style::new().fg(p::warn()),
        Level::Error | Level::Fatal => Style::new().fg(p::error()).bold(),
    }
}

fn state_rgb(active: &str) -> gfx::Rgb {
    match active {
        "active" => gfx::ok(),
        "failed" => gfx::error(),
        "activating" | "deactivating" | "reloading" => gfx::warn(),
        _ => gfx::muted(),
    }
}

fn state_style(s: &str) -> Style {
    Style::new().fg(gfx::rgb(state_rgb(s)))
}

fn block(title: impl Into<String>) -> Block<'static> {
    chrome::block(chrome::title(title.into()), false)
}

/// A pane that takes the cursor's keys: `accent` border.
fn focused_block(title: impl Into<String>) -> Block<'static> {
    chrome::block(chrome::title(title.into()), true)
}

fn trunc(s: &str, w: usize) -> String {
    if s.width() <= w {
        return s.to_string();
    }
    let mut out = String::new();
    for ch in s.chars() {
        if out.width() + 1 >= w {
            break;
        }
        out.push(ch);
    }
    out.push('…');
    out
}

/// Sections as lines: aligned columns when they fit, else one `header: value` line per cell.
pub fn section_lines(sections: &[Section], width: u16) -> Vec<Line<'static>> {
    let width = width.saturating_sub(2) as usize;
    let mut out = Vec::new();
    for s in sections {
        out.push(Line::from(Span::styled(s.title.clone(), Style::new().bold().underlined())));
        if s.rows.is_empty() {
            out.push(Line::from(Span::styled("  (none)", Style::new().fg(p::muted()))));
            out.push(Line::default());
            continue;
        }
        let n = s.header.len();
        let mut widths: Vec<usize> = s.header.iter().map(|h| h.width()).collect();
        for r in &s.rows {
            for (i, c) in r.iter().enumerate().take(n) {
                widths[i] = widths[i].max(c.width());
            }
        }
        // Aligned columns if everything but the last column fits; the last one wraps.
        let total: usize = widths.iter().take(n.saturating_sub(1)).sum::<usize>() + 2 * n + 12;
        let is_kv = s.header == ["key", "value"] || s.header == ["property", "value"] || s.header == ["line", "text"];
        if total <= width || is_kv {
            if !is_kv {
                let h = s
                    .header
                    .iter()
                    .enumerate()
                    .map(|(i, h)| format!("{:w$}", h, w = widths[i]))
                    .collect::<Vec<_>>()
                    .join("  ");
                out.push(Line::from(Span::styled(format!("  {h}"), Style::new().fg(p::muted()))));
            }
            for r in &s.rows {
                let mut spans = vec![Span::raw("  ")];
                for (i, c) in r.iter().enumerate().take(n) {
                    let last = i + 1 == n;
                    let txt = if last { c.clone() } else { format!("{:w$}  ", c, w = widths[i]) };
                    let style = if i == 0 && is_kv { Style::new().fg(p::info()) } else { Style::new() };
                    spans.push(Span::styled(txt, style));
                }
                out.push(Line::from(spans));
            }
        } else {
            for r in &s.rows {
                for (i, c) in r.iter().enumerate().take(n) {
                    if c.is_empty() {
                        continue;
                    }
                    let prefix = if i == 0 { "• " } else { "  " };
                    out.push(Line::from(vec![
                        Span::raw(prefix),
                        Span::styled(format!("{}: ", s.header[i]), Style::new().fg(p::muted())),
                        Span::raw(c.clone()),
                    ]));
                }
            }
        }
        out.push(Line::default());
    }
    out
}

fn detail(f: &mut Frame, area: Rect, title: &str, lines: Vec<Line<'static>>, scroll: u16) {
    let p = Paragraph::new(lines).block(block(title)).wrap(Wrap { trim: false }).scroll((scroll, 0));
    f.render_widget(p, area);
}

fn hl() -> Style {
    chrome::selected(true)
}

/// Which panes a tab draws this frame.
struct Panes {
    list: Option<Rect>,
    detail: Option<Rect>,
}

fn panes(app: &App, area: Rect, list_pct: u16) -> Panes {
    match app.profile {
        Profile::Small if app.detail => Panes { list: None, detail: Some(area) },
        Profile::Small => Panes { list: Some(area), detail: None },
        Profile::Large => {
            let [a, b] = if area.width >= SIDE_BY_SIDE {
                Layout::horizontal([Constraint::Percentage(list_pct), Constraint::Percentage(100 - list_pct)]).areas(area)
            } else {
                Layout::vertical([Constraint::Percentage(list_pct), Constraint::Percentage(100 - list_pct)]).areas(area)
            };
            Panes { list: Some(a), detail: Some(b) }
        }
    }
}

fn detail_title(app: &App, t: &str) -> String {
    if app.profile == Profile::Small { format!("{t}  (Esc back)") } else { t.to_string() }
}

/// Cell rectangles of column `col` for the visible rows of a table drawn in `inner` with a
/// one-line header, matching ratatui's own column layout (`Flex::Start`, spacing 1).
fn column_cells(inner: Rect, widths: &[Constraint], col: usize, offset: usize, rows: usize) -> Vec<(usize, Rect)> {
    let cols = Layout::horizontal(widths.to_vec()).flex(Flex::Start).spacing(1).split(Rect { height: 1, ..inner });
    let Some(c) = cols.get(col) else { return vec![] };
    let visible = inner.height.saturating_sub(1) as usize;
    (offset..rows.min(offset + visible))
        .map(|i| (i, Rect { x: c.x, y: inner.y + 1 + (i - offset) as u16, width: c.width, height: 1 }))
        .collect()
}

fn table<'a>(rows: Vec<Row<'a>>, widths: &[Constraint], header: Vec<&'a str>, title: String) -> Table<'a> {
    Table::new(rows, widths.to_vec())
        .header(Row::new(header).style(Style::new().fg(p::muted())))
        .row_highlight_style(hl())
        .flex(Flex::Start)
        .column_spacing(1)
        .block(focused_block(title))
}

/// A chart strip: image chart in graphics mode, `▁▂▃` sparkline in text mode.
fn chart_strip(f: &mut Frame, gfx: &mut Gfx, area: Rect, title: String, series: &[(&[f64], gfx::Rgb)]) {
    let b = block(title);
    let inner = b.inner(area);
    f.render_widget(b, area);
    if !gfx.spec(f, inner, &Spec::Chart(series)) {
        let mut lines = Vec::new();
        for (vals, c) in series {
            lines.push(Line::from(Span::styled(gfx::text_sparkline(vals, inner.width as usize), Style::new().fg(gfx::rgb(*c)))));
        }
        f.render_widget(Paragraph::new(lines), inner);
    }
}

pub fn draw(f: &mut Frame, app: &mut App) {
    app.resolve_profile(f.area().width);
    let mut gfx = std::mem::take(&mut app.gfx);
    gfx.begin_frame();
    if app.flow_open {
        // Full screen: flowmap draws its own header and key footer.
        app.flow.render(f, f.area());
    } else {
        let [head, body, foot] = chrome::frame(f, f.area());
        draw_breadcrumb(f, head, app);
        match app.tab {
            Tab::Status => draw_dashboard(f, body, app, &mut gfx),
            Tab::Media => draw_media(f, body, app, &mut gfx),
            Tab::Activity => draw_queue(f, body, app, &mut gfx),
            Tab::Logs => draw_logs(f, body, app, &mut gfx),
            Tab::Config => draw_config(f, body, app),
        }
        draw_footer(f, foot, app);
    }

    match &app.modal {
        Some(Modal::Help) => draw_help(f, app, &gfx),
        Some(Modal::Confirm { text, .. }) => {
            let mut lines: Vec<Line> = text.lines().map(|l| Line::from(l.to_string())).collect();
            lines.push(Line::default());
            lines.push(Line::from("y / Enter: yes    n / Esc: no".fg(p::muted())));
            let w = 76u16;
            let wrapped: u16 = lines.iter().map(|l| (l.width() as u16).div_ceil(w - 2).max(1)).sum();
            let area = centered(f.area(), w, wrapped + 2);
            f.render_widget(Clear, area);
            f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }).block(focused_block("Confirm")), area);
        }
        Some(Modal::Add(form)) => draw_add_form(f, form),
        None => {}
    }
    app.gfx = gfx;
}

/// ` arrtui │ Media › Sonarr › Andor › Season 1 │ 1 2 3 4 5`: the breadcrumb, then the view
/// numbers with the current one marked.
fn draw_breadcrumb(f: &mut Frame, area: Rect, app: &App) {
    let idx = Tab::ALL.iter().position(|t| *t == app.tab).unwrap_or(0);
    let views: Vec<Span> = (0..Tab::ALL.len())
        .map(|i| {
            let s = format!("{} ", i + 1);
            if i == idx { Span::styled(s, Style::new().fg(p::accent()).bold()) } else { Span::styled(s, Style::new().fg(p::subtle())) }
        })
        .collect();
    // " arrtui" + two separators + the view numbers.
    let fixed = 7 + 6 + Tab::ALL.len() * 2;

    let crumbs = app.breadcrumb();
    let sep = " › ";
    let avail = (area.width as usize).saturating_sub(fixed);
    // Drop crumbs after the view name from the left until the rest fits.
    let mut skip = 1;
    while skip < crumbs.len() {
        let rest: usize = crumbs[skip..].iter().map(|c| c.width() + sep.len()).sum();
        if crumbs[0].width() + rest + if skip > 1 { 4 } else { 0 } <= avail {
            break;
        }
        skip += 1;
    }
    let mut spans = vec![Span::styled(crumbs[0].clone(), Style::new().fg(p::info()).bold())];
    if skip > 1 {
        spans.push(Span::styled(format!("{sep}…"), Style::new().fg(p::muted())));
    }
    let n = crumbs.len();
    for (i, c) in crumbs.iter().enumerate().skip(skip) {
        spans.push(Span::styled(sep, Style::new().fg(p::muted())));
        let st = if i + 1 == n { Style::new().bold() } else { Style::new() };
        spans.push(Span::styled(trunc(c, avail.saturating_sub(crumbs[0].width() + 4)), st));
    }
    f.render_widget(chrome::bar(chrome::header("arrtui", [Line::from(spans), Line::from(views)])), area);
}

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    Rect { x: area.x + (area.width - w) / 2, y: area.y + (area.height - h) / 2, width: w, height: h }
}

fn hints(app: &App, tab: Tab) -> String {
    let small = app.profile == Profile::Small;
    match (tab, small) {
        (Tab::Status, false) => "n/e select  N/E scroll  h host  Enter config  l logs  r refresh".into(),
        (Tab::Status, true) => "Enter open  h host  c config  l logs".into(),
        (Tab::Media, _) => media_hints(app),
        (Tab::Activity, false) => "n/e select  h history  p/P pause/resume SAB  N/E scroll".into(),
        (Tab::Activity, true) => "Enter open  h history  p/P pause/resume".into(),
        (Tab::Logs, false) => "g group/raw  s service  v level  / text  o sort  f follow  c clear".into(),
        (Tab::Logs, true) => "Enter open  g group  s svc  v level  / text".into(),
        (Tab::Config, false) => "n/e or h/i service  o edit  d diff  b build  R switch  S jf scan  N/E scroll".into(),
        (Tab::Config, true) => "Enter open  o edit  d diff  b build  R switch".into(),
    }
}

fn media_hints(app: &App) -> String {
    let small = app.profile == Profile::Small;
    let leaf = if small { "o detail  " } else { "" };
    if app.lib.adding && app.lib.stack.is_empty() {
        return if small { "/ query  Enter open, Enter again add  Esc back".into() } else { "/ query  n/e select  Enter add  Esc back".into() };
    }
    let marks = if matches!(app.lib.stack.last(), Some(Depth::Releases { .. })) { "" } else { "Space mark  v range  V all  " };
    let h: String = match app.lib.stack.last() {
        None => match app.lib_service() {
            ServiceId::Radarr => format!("{leaf}a add  m monitor  s search  I releases  x delete file  t service  / filter"),
            ServiceId::Lidarr => format!("Enter/i albums  {leaf}a add  m monitor  s search  t service  / filter"),
            _ => format!("Enter/i seasons  {leaf}a add  m monitor  s search  t service  / filter"),
        },
        Some(Depth::Seasons { .. }) => format!("Enter/i episodes  {leaf}m monitor  s search  I releases  Esc/h back"),
        Some(Depth::Episodes { .. }) => format!("{leaf}m monitor  s search  I releases  x delete file  Esc/h back"),
        Some(Depth::Albums { .. }) => format!("Enter/i tracks  {leaf}m monitor  s search  I releases  Esc/h back"),
        Some(Depth::Tracks { .. }) => format!("{leaf}x delete file  Esc/h back"),
        Some(Depth::Releases { .. }) => format!("{leaf}g grab  r query again  Esc/h back"),
    };
    if small && app.lib.show_queue {
        return "w back to the list".into();
    }
    let h = if small { format!("{h}  w queue") } else { h };
    if app.marks().is_empty() { format!("{marks}{h}") } else { format!("Esc clear marks  {marks}{h}") }
}

/// Large layout: carve the queue strip off the bottom of the list pane and draw it. Its
/// height follows the row count (at most a third of the pane); no rows, no strip.
fn with_queue_strip(f: &mut Frame, app: &App, p: Panes) -> Panes {
    let Some(list) = p.list else { return p };
    if app.profile == Profile::Small {
        return p;
    }
    let rows = match app.media_queue() {
        Some(Ok(v)) if !v.is_empty() => v.len() as u16,
        Some(Err(_)) => 2,
        _ => return p,
    };
    let h = (rows + 3).min(list.height / 3).max(4);
    if list.height < h + 6 {
        return p;
    }
    let [top, strip] = Layout::vertical([Constraint::Min(6), Constraint::Length(h)]).areas(list);
    draw_queue_strip(f, strip, app);
    Panes { list: Some(top), detail: p.detail }
}

/// The shown service's queue. Rows of the item under the cursor are marked `▶` and bold.
fn draw_queue_strip(f: &mut Frame, area: Rect, app: &App) {
    let id = app.lib_service();
    let small = app.profile == Profile::Small;
    let link = match app.lib.live.get(&id) {
        Some(crate::api::live::State::Up) => "live".to_string(),
        Some(crate::api::live::State::Connecting) => "connecting, polling every 5 s".to_string(),
        Some(crate::api::live::State::Down(r)) => format!("polling every 5 s – live: {r}"),
        None => "polling every 5 s – live not started".to_string(),
    };
    let back = if small { "  (w back)" } else { "" };
    let rows = match app.media_queue() {
        None => {
            f.render_widget(Paragraph::new("loading…").block(block(format!("{} queue · {link}{back}", id.label()))), area);
            return;
        }
        Some(Err(e)) => {
            f.render_widget(
                Paragraph::new(e.clone()).fg(p::error()).wrap(Wrap { trim: false }).block(block(format!("{} queue · {link}{back}", id.label()))),
                area,
            );
            return;
        }
        Some(Ok(v)) => v,
    };
    let cur = app.cursor_item();
    let mine = |r: &&crate::model::QueueRow| r.item_id.is_some() && r.item_id == cur;
    let here = rows.iter().filter(mine).count();
    let title = format!("{} queue — {} · {} for the cursor item, listed first · {link}{back}", id.label(), rows.len(), here);
    // The cursor item's rows go first (service order otherwise), so they're visible however
    // short the strip is.
    let body: Vec<Row> = rows
        .iter()
        .filter(mine)
        .chain(rows.iter().filter(|r| !mine(r)))
        .map(|r| {
            let mine = r.item_id.is_some() && r.item_id == cur;
            let pct = r.progress.map(|p| format!("{p:.0}%")).unwrap_or_default();
            let mut c = vec![Cell::from(if mine { "▶" } else { "" }), Cell::from(r.status.clone()), Cell::from(pct)];
            if !small {
                c.push(Cell::from(r.left.clone()));
                c.push(Cell::from(r.eta.clone()));
            }
            c.push(Cell::from(r.title.clone()));
            let row = Row::new(c);
            if mine { row.style(Style::new().bold().fg(p::warn())) } else { row }
        })
        .collect();
    let (h, w) = if small {
        (vec!["", "status", "%", "title"], vec![Constraint::Length(1), Constraint::Length(22), Constraint::Length(4), Constraint::Fill(1)])
    } else {
        (
            vec!["", "status", "%", "left", "eta", "title"],
            vec![
                Constraint::Length(1),
                Constraint::Length(30),
                Constraint::Length(4),
                Constraint::Length(10),
                Constraint::Length(11),
                Constraint::Fill(1),
            ],
        )
    };
    f.render_widget(table(body, &w, h, title), area);
}

/// Queue rows of one item with their raw status lines, for the detail pane.
fn item_queue_section(app: &App, item: i64) -> Option<Section> {
    let Some(Ok(rows)) = app.media_queue() else { return None };
    let mut kv: Vec<(&str, String)> = Vec::new();
    for r in rows.iter().filter(|r| r.item_id == Some(item)) {
        kv.push(("download", r.title.clone()));
        kv.push(("status", r.status.clone()));
        kv.push(("progress", format!("{} · {} left · eta {}", r.progress.map(|p| format!("{p:.0}%")).unwrap_or_default(), r.left, r.eta)));
        kv.push(("client", r.client.clone()));
        for m in &r.messages {
            kv.push(("message", m.clone()));
        }
    }
    (!kv.is_empty()).then(|| Section::kv("Queue (this item)", kv))
}

/// One line: the prompt being typed, else the last action's result, else a recent warning or
/// error, else the keys.
fn draw_footer(f: &mut Frame, area: Rect, app: &App) {
    let mode = match app.input {
        Some(Input::SearchQuery) => Some(format!(" query> {}▏ (Enter search, Esc stop)", app.search.query)),
        Some(Input::LibraryFilter) => Some(format!(" filter> {}▏ (Enter keep, Esc clear)", app.lib.filter)),
        Some(Input::LogFilter) => Some(format!(" filter> {}▏ (Enter keep, Esc clear)", app.logs.filter)),
        None => None,
    };
    let small = app.profile == Profile::Small;
    let recent = app.status.get().filter(|s| (chrono::Local::now() - s.at).num_seconds() < chrome::PROBLEM_SECS as i64);
    let line = if let Some(m) = mode {
        Line::from(m.fg(p::warn()))
    } else if let Some((msg, err, _)) = &app.flash {
        Line::from(Span::styled(format!(" {msg}"), Style::new().fg(if *err { p::error() } else { p::ok() })))
    } else if let Some(s) = recent {
        chrome::problem(&s.at.format("%H:%M:%S").to_string(), s.level, s.text)
    } else if small && app.detail && app.tab != Tab::Media {
        chrome::hints("Esc back  n/e scroll  ? help")
    } else if small && app.detail {
        chrome::hints(format!("Esc back  n/e scroll  {}", media_hints(app)))
    } else {
        chrome::hints(format!("? help  T flow  q quit  {}", hints(app, app.tab)))
    };
    f.render_widget(chrome::bar(line), area);
}

fn draw_dashboard(f: &mut Frame, area: Rect, app: &mut App, gfx: &mut Gfx) {
    let small = app.profile == Profile::Small;
    let live = app.metrics_live();
    // Large: the host strip (parent of every service) on one line above the table.
    let area = if small {
        area
    } else {
        let [strip, rest] = Layout::vertical([Constraint::Length(1), Constraint::Min(3)]).areas(area);
        draw_host_strip(f, strip, app, &live);
        rest
    };
    let p = match app.profile {
        Profile::Large if area.width < SIDE_BY_SIDE => {
            // Stacked: the table gets exactly its rows (header + 9 services + borders).
            let [a, b] = Layout::vertical([Constraint::Length(ServiceId::ALL.len() as u16 + 3), Constraint::Min(3)]).areas(area);
            Panes { list: Some(a), detail: Some(b) }
        }
        _ => panes(app, area, 58),
    };
    let rates = if small { Default::default() } else { app.chart_rates_by_service().0 };
    let (metric_all, metric_at) = app.chart_metrics();
    let sys = app.dash.sys.as_ref();
    let mut states = Vec::new();

    if let Some(list) = p.list {
        let mut rows = Vec::new();
        for id in ServiceId::ALL {
            let (state, since, failed) = match sys {
                Some(Ok(s)) => {
                    let u = s.main.get(&id);
                    let st = u.map(|u| format!("{}/{}", u.get("ActiveState"), u.get("SubState"))).unwrap_or_default();
                    // "Fri 2026-12-18 10:22:13 CST" -> "12-18 10:22"
                    let since = u
                        .map(|u| {
                            let parts: Vec<&str> = u.get("ActiveEnterTimestamp").split_whitespace().collect();
                            match (parts.get(1), parts.get(2)) {
                                (Some(d), Some(t)) => format!("{} {}", d.get(5..).unwrap_or(d), t.get(..5).unwrap_or(t)),
                                _ => String::new(),
                            }
                        })
                        .unwrap_or_default();
                    (st, since, s.failed(id))
                }
                _ => (String::new(), String::new(), 0),
            };
            let (ver, health) = match app.dash.summaries.get(&id) {
                Some(Ok(s)) => (s.version.clone(), s.health_count.map(|n| n.to_string()).unwrap_or("-".into())),
                Some(Err(_)) => ("error".into(), "-".into()),
                None if id.api() == crate::services::ApiKind::None => ("-".into(), "-".into()),
                None => ("…".into(), "".into()),
            };
            let active = state.split('/').next().unwrap_or("").to_string();
            states.push(active.clone());
            let dot = if gfx.images() { String::new() } else { "●".into() };
            let mut cells = vec![
                Cell::from(dot).style(state_style(&active)),
                Cell::from(if small { id.short() } else { id.label() }),
                Cell::from(state.clone()).style(state_style(&active)),
            ];
            let _ = since;
            let ver_style = if app.dash.summaries.get(&id).is_some_and(|r| r.is_err()) { Style::new().fg(p::error()) } else { Style::new() };
            cells.push(Cell::from(ver).style(ver_style));
            if !small {
                cells.push(Cell::from(health).style(if health_nonzero(app, id) { Style::new().fg(p::warn()) } else { Style::new() }));
            }
            cells.push(Cell::from(failed.to_string()).style(if failed > 0 { Style::new().fg(p::error()).bold() } else { Style::new().fg(p::muted()) }));
            if !small {
                let u = live.units.get(&id);
                let last = |v: Option<&Vec<f64>>| v.and_then(|v| v.last().copied());
                cells.push(Cell::from(last(u.map(|u| &u.cpu)).map(|c| format!("{c:.1}")).unwrap_or_default()));
                cells.push(Cell::from(last(u.map(|u| &u.mem)).map(short_bytes).unwrap_or_default()));
                cells.push(Cell::from(last(u.map(|u| &u.net_in)).map(|b| format!("{}/s", short_bytes(b))).unwrap_or_default()));
                let spark = match (gfx.images(), rates.get(&id)) {
                    (false, Some((all, _))) => gfx::text_sparkline(all, 14),
                    _ => String::new(),
                };
                cells.push(Cell::from(spark).style(Style::new().fg(gfx::rgb(gfx::info()))));
            }
            rows.push(Row::new(cells));
        }
        let (header, widths): (Vec<&str>, Vec<Constraint>) = if small {
            (
                vec!["", "svc", "unit", "http", "fail"],
                vec![Constraint::Length(2), Constraint::Length(4), Constraint::Length(16), Constraint::Fill(1), Constraint::Length(4)],
            )
        } else {
            (
                vec!["", "service", "unit state", "http version", "hlth", "fail", "cpu%", "mem", "net in", "log/min 60m"],
                vec![
                    Constraint::Length(2),
                    Constraint::Length(12),
                    Constraint::Length(15),
                    Constraint::Fill(1),
                    Constraint::Length(4),
                    Constraint::Length(4),
                    Constraint::Length(5),
                    Constraint::Length(5),
                    Constraint::Length(7),
                    Constraint::Length(14),
                ],
            )
        };
        let title = match &app.clients.key_error {
            Some(e) => format!("Services — API key: {e}"),
            None => "Services".into(),
        };
        let t = table(rows, &widths, header, title);
        let inner = block("").inner(list);
        f.render_stateful_widget(t, list, &mut app.dash.table);
        let offset = app.dash.table.offset();
        if gfx.images() {
            for (i, cell) in column_cells(inner, &widths, 0, offset, ServiceId::ALL.len()) {
                gfx.spec(f, cell, &Spec::Dot(state_rgb(&states[i])));
            }
            if !small {
                for (i, cell) in column_cells(inner, &widths, 9, offset, ServiceId::ALL.len()) {
                    if let Some((all, warn)) = rates.get(&ServiceId::ALL[i]) {
                        gfx.spec(f, cell, &Spec::Chart(&[(all, gfx::info()), (warn, gfx::warn())]));
                    }
                }
            }
        }
    }

    if let Some(det) = p.detail {
        if app.dash.host {
            draw_host_detail(f, det, app, gfx);
            return;
        }
        let id = ServiceId::ALL[app.dash.table.selected().unwrap_or(0)];
        let us = metric_all.units.get(&id).cloned().unwrap_or_default();
        let rows = [
            ("cpu", &us.cpu, gfx::info(), Fmt::Pct),
            ("mem", &us.mem, gfx::ok(), Fmt::Bytes),
            ("net in", &us.net_in, gfx::info(), Fmt::Rate),
            ("net out", &us.net_out, gfx::warn(), Fmt::Rate),
            ("disk rd", &us.disk_r, gfx::ok(), Fmt::Rate),
            ("disk wr", &us.disk_w, gfx::warn(), Fmt::Rate),
        ];
        let det = metric_block(f, gfx, det, app, metric_at, &rows);
        let mut sections = unit_sections(app, id);
        sections.extend(counter_sections(app, id));
        match app.dash.summaries.get(&id) {
            Some(Ok(s)) => sections.extend(s.sections.iter().cloned()),
            Some(Err(e)) => sections.push(Section::kv("HTTP", vec![("error", e.clone())])),
            None => {}
        }
        match sys {
            Some(Ok(s)) => sections.extend(s.sections(id)),
            Some(Err(e)) => sections.push(Section::kv("systemctl", vec![("error", e.clone())])),
            None => {}
        }
        let base = app.cfg.base_url(id).unwrap_or_else(|| "no HTTP endpoint".into());
        let title = detail_title(app, &format!("{} — {}", id.label(), base));
        detail(f, det, &title, section_lines(&sections, det.width), app.dash.scroll);
    }
}

/// How a metric row's numbers are written.
#[derive(Clone, Copy)]
enum Fmt {
    Pct,
    Bytes,
    Rate,
}

impl Fmt {
    fn show(self, v: f64) -> String {
        match self {
            Fmt::Pct => format!("{v:.1}%"),
            Fmt::Bytes => human_bytes(v),
            Fmt::Rate => format!("{}/s", human_bytes(v)),
        }
    }
}

/// `424M`, `5.7G`: bytes in at most 5 columns, for table cells.
fn short_bytes(b: f64) -> String {
    const U: [&str; 5] = ["B", "K", "M", "G", "T"];
    let (mut v, mut u) = (b + 0.0, 0);
    while v >= 1000.0 && u < U.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if v < 10.0 && u > 0 { format!("{v:.1}{}", U[u]) } else { format!("{v:.0}{}", U[u]) }
}

/// Stacked one-row charts on a shared time axis (the samples since arrtui started, up to an
/// hour), with the last and highest value of each. Returns the area left below the block.
fn metric_block(f: &mut Frame, gfx: &mut Gfx, area: Rect, app: &App, at: chrono::DateTime<chrono::Local>, rows: &[(&str, &Vec<f64>, gfx::Rgb, Fmt)]) -> Rect {
    let h = (rows.len() as u16 + 2).min(area.height.saturating_sub(3));
    if h < 3 {
        return area;
    }
    let [top, rest] = Layout::vertical([Constraint::Length(h), Constraint::Min(0)]).areas(area);
    let span = match (app.metrics.samples.front(), app.metrics.samples.back()) {
        (Some(a), Some(b)) => {
            let m = (b.wall - a.wall).num_minutes();
            format!("{} – {} ({m} min, {} s samples)", a.wall.format("%H:%M"), b.wall.format("%H:%M"), crate::metrics::SAMPLE_EVERY.as_secs())
        }
        _ => "no samples yet".into(),
    };
    let b = block(format!("Metrics {span} · chart at {}", at.format("%H:%M:%S")));
    let inner = b.inner(top);
    f.render_widget(b, top);
    for (k, (label, vals, color, fmt)) in rows.iter().enumerate().take(inner.height as usize) {
        let line = Rect { y: inner.y + k as u16, height: 1, ..inner };
        let [l, c, v] = Layout::horizontal([Constraint::Length(10), Constraint::Fill(1), Constraint::Length(26)]).areas(line);
        f.render_widget(Paragraph::new(Span::styled(*label, Style::new().fg(p::muted()))), l);
        let max = vals.iter().copied().fold(0.0, f64::max);
        let value = match vals.last() {
            Some(last) => format!("{} max {}", fmt.show(*last), fmt.show(max)),
            None => "-".into(),
        };
        f.render_widget(Paragraph::new(value).alignment(ratatui::layout::Alignment::Right), v);
        if vals.len() >= 2 && !gfx.spec(f, c, &Spec::Chart(&[(vals.as_slice(), *color)])) {
            f.render_widget(Paragraph::new(Span::styled(gfx::text_sparkline(vals, c.width as usize), Style::new().fg(gfx::rgb(*color)))), c);
        }
    }
    rest
}

/// Raw cgroup totals of the selected unit, from the last sample.
fn unit_sections(app: &App, id: ServiceId) -> Vec<Section> {
    let Some(u) = app.metrics.last().and_then(|s| s.units.get(&id)) else { return vec![] };
    let b = |v: Option<u64>| v.map(|x| human_bytes(x as f64)).unwrap_or_else(|| "[not set]".into());
    let n = |v: Option<u64>| v.map(|x| x.to_string()).unwrap_or_else(|| "[not set]".into());
    vec![Section::kv(
        "Unit resources (systemctl show, since unit start)",
        vec![
            ("MemoryCurrent", b(u.mem)),
            ("MemoryPeak", b(u.mem_peak)),
            ("CPUUsageNSec", u.cpu_ns.map(|ns| format!("{:.1} s", ns as f64 / 1e9)).unwrap_or_else(|| "[not set]".into())),
            ("IPIngressBytes", b(u.ip_in)),
            ("IPEgressBytes", b(u.ip_out)),
            ("IOReadBytes", b(u.io_r)),
            ("IOWriteBytes", b(u.io_w)),
            ("TasksCurrent", n(u.tasks)),
            ("NRestarts", n(u.restarts)),
        ],
    )]
}

/// The service's API counters, and their change since the first fetch.
fn counter_sections(app: &App, id: ServiceId) -> Vec<Section> {
    use crate::metrics::Counters;
    let Some((at, r)) = app.metrics.counters.get(&id) else { return vec![] };
    let title = format!("Counters (API, every {} s, at {})", crate::metrics::COUNTERS_EVERY.as_secs(), at.format("%H:%M:%S"));
    let c = match r {
        Ok(c) => c,
        Err(e) => return vec![Section::kv(title, vec![("error", e.clone())])],
    };
    let first = app.metrics.first.get(&id);
    let since = first.map(|(t, _)| t.format("%H:%M").to_string()).unwrap_or_default();
    match c {
        Counters::Arr { queue, missing, cutoff, roots } => {
            let mut s = vec![Section::kv(
                title,
                vec![("queue (totalRecords)", queue.to_string()), ("wanted/missing", missing.to_string()), ("wanted/cutoff", cutoff.to_string())],
            )];
            let mut r = Section::new("Root folders (/rootfolder)", &["path", "free", "total"]);
            for (p, free, total) in roots {
                r.row(vec![p.clone(), human_bytes(*free as f64), human_bytes(*total as f64)]);
            }
            s.push(r);
            s
        }
        Counters::Prowlarr(stats) => {
            let before = |name: &str| match first {
                Some((_, Counters::Prowlarr(v))) => v.iter().find(|x| x.name == name).map(|x| x.queries),
                _ => None,
            };
            let h = format!("queries since {since}");
            let mut s = Section::new(format!("{title} – /indexerstats"), &["indexer", "queries", "grabs", "failed q", "failed g", "avg ms", h.as_str()]);
            for x in stats {
                s.row(vec![
                    x.name.clone(),
                    x.queries.to_string(),
                    x.grabs.to_string(),
                    x.failed_queries.to_string(),
                    x.failed_grabs.to_string(),
                    x.avg_ms.to_string(),
                    before(&x.name).map(|b| x.queries.saturating_sub(b).to_string()).unwrap_or_default(),
                ]);
            }
            vec![s]
        }
        Counters::Sab { status, slots, left_mb, disk_free_gb, disk_total_gb } => vec![Section::kv(
            format!("{title} – mode=queue"),
            vec![
                ("status", status.clone()),
                ("noofslots_total", slots.to_string()),
                ("mbleft", format!("{left_mb:.0} MB")),
                ("diskspace1 / diskspacetotal1", format!("{disk_free_gb:.1} / {disk_total_gb:.1} GB")),
            ],
        )],
        Counters::Jellyfin { sessions, playing, transcoding } => vec![Section::kv(
            format!("{title} – /Sessions, active in the last 10 min"),
            vec![
                ("sessions", sessions.to_string()),
                ("with NowPlayingItem", playing.to_string()),
                ("with TranscodingInfo", transcoding.to_string()),
            ],
        )],
    }
}

/// `htpc  load 2.10 1.83 1.51  cpu 6.2% ▂▃▂▅  ram 9.1 GiB / 30.0 GiB  / /data 109 GiB free of 915 GiB  card0 25% vcn 0%`
fn draw_host_strip(f: &mut Frame, area: Rect, app: &App, live: &crate::metrics::AllSeries) {
    let Some(s) = app.metrics.last() else {
        f.render_widget(Paragraph::new(" host: first sample pending".fg(p::muted())), area);
        return;
    };
    let h = &s.host;
    let dim = |t: &str| Span::styled(t.to_string(), Style::new().fg(p::muted()));
    let mut spans = vec![Span::styled(format!(" {} ", h.name), Style::new().bold()), dim(" load "), Span::raw(format!("{:.2} {:.2} {:.2}", h.load[0], h.load[1], h.load[2]))];
    spans.push(dim("  cpu "));
    spans.push(Span::raw(live.host.cpu.last().map(|c| format!("{c:.1}% ")).unwrap_or_default()));
    let hist = crate::metrics::series(&app.metrics.samples).host.cpu;
    spans.push(Span::styled(gfx::text_sparkline(&hist, 10), Style::new().fg(gfx::rgb(gfx::info()))));
    spans.push(dim("  ram "));
    spans.push(Span::raw(format!("{} / {}", human_bytes(h.mem_total.saturating_sub(h.mem_avail) as f64), human_bytes(h.mem_total as f64))));
    for fs in &h.fs {
        spans.push(dim(&format!("  {} ", fs.paths.join(" "))));
        spans.push(Span::raw(format!("{} free of {}", human_bytes(fs.free as f64), human_bytes(fs.total as f64))));
    }
    for g in &h.gpus {
        spans.push(dim(&format!("  {} ", g.card)));
        spans.push(Span::raw(format!("{}%", g.busy.map(|b| b.to_string()).unwrap_or("-".into()))));
        spans.push(dim(" vcn "));
        spans.push(Span::raw(format!("{}%", g.vcn.map(|b| b.to_string()).unwrap_or("-".into()))));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// The host as a whole: CPU, RAM and GPU charts, then the raw figures.
fn draw_host_detail(f: &mut Frame, area: Rect, app: &mut App, gfx: &mut Gfx) {
    let (all, at) = app.chart_metrics();
    let threads = app.metrics.last().map(|s| s.host.threads).unwrap_or(0);
    let cpu_label = format!("cpu/{threads}");
    let mut rows: Vec<(String, Vec<f64>, gfx::Rgb, Fmt)> = vec![(cpu_label, all.host.cpu.clone(), gfx::info(), Fmt::Pct), ("ram".into(), all.host.mem.clone(), gfx::ok(), Fmt::Bytes)];
    for (card, busy, vcn) in &all.host.gpus {
        rows.push((card.clone(), busy.clone(), gfx::warn(), Fmt::Pct));
        rows.push((format!("{card} vcn"), vcn.clone(), gfx::error(), Fmt::Pct));
    }
    let refs: Vec<(&str, &Vec<f64>, gfx::Rgb, Fmt)> = rows.iter().map(|(l, v, c, fm)| (l.as_str(), v, *c, *fm)).collect();
    let rest = metric_block(f, gfx, area, app, at, &refs);
    let mut sections = Vec::new();
    if let Some(s) = app.metrics.last() {
        let h = &s.host;
        sections.push(Section::kv(
            "Host (/proc/loadavg, /proc/meminfo, /proc/stat)",
            vec![
                ("hostname", h.name.clone()),
                ("threads (cpuN lines)", h.threads.to_string()),
                ("load 1 / 5 / 15 min", format!("{:.2} / {:.2} / {:.2}", h.load[0], h.load[1], h.load[2])),
                ("MemTotal", human_bytes(h.mem_total as f64)),
                ("MemAvailable", human_bytes(h.mem_avail as f64)),
                ("cpu chart", format!("% of all {threads} threads, busy = total − idle − iowait jiffies")),
            ],
        ));
        let mut fs = Section::new("Filesystems (statvfs, disk_paths)", &["paths", "free (f_bavail)", "total", "used"]);
        for x in &h.fs {
            let used = if x.total > 0 { format!("{:.0}%", 100.0 - x.free as f64 / x.total as f64 * 100.0) } else { String::new() };
            fs.row(vec![x.paths.join(" "), human_bytes(x.free as f64), human_bytes(x.total as f64), used]);
        }
        sections.push(fs);
        let mut g = Section::new("GPUs (/sys/class/drm/card*/device)", &["card", "PCI slot (lspci -s)", "gpu_busy_percent", "vcn_busy_percent"]);
        for x in &h.gpus {
            let p = |v: Option<f64>| v.map(|v| format!("{v}")).unwrap_or_default();
            g.row(vec![x.card.clone(), x.pci.clone(), p(x.busy), p(x.vcn)]);
        }
        sections.push(g);
    }
    let title = detail_title(app, "Host (h: back to the service)");
    detail(f, rest, &title, section_lines(&sections, rest.width), app.dash.scroll);
}

fn health_nonzero(app: &App, id: ServiceId) -> bool {
    matches!(app.dash.summaries.get(&id), Some(Ok(s)) if s.health_count.unwrap_or(0) > 0)
}

/// Poster on the left (graphics modes) and facts beside or below it.
fn poster_detail(
    f: &mut Frame,
    gfx: &mut Gfx,
    app: &mut App,
    area: Rect,
    title: &str,
    src: Option<PosterSrc>,
    (mut lines, scroll): (Vec<Line<'static>>, u16),
) {
    let b = block(title);
    let inner = b.inner(area);
    f.render_widget(b, area);
    let state = src.as_ref().and_then(|s| app.poster(s));
    let text_area = match (&state, gfx.images()) {
        (Some(st), true) => {
            let side = inner.width >= 48;
            let (pw, ph) = (18u16.min(inner.width), 13u16.min(inner.height));
            let prect = Rect { x: inner.x, y: inner.y, width: pw, height: ph };
            match st {
                PosterState::Ready(img) => {
                    let id = src.as_ref().map(|s| s.key()).unwrap_or_default();
                    gfx.picture(f, prect, &id, img);
                }
                PosterState::Loading => f.render_widget(Paragraph::new("poster loading…".fg(p::muted())), prect),
                PosterState::Failed(e) => {
                    lines.insert(0, Line::from(format!("poster: {e}").fg(p::muted())));
                }
            }
            if matches!(st, PosterState::Failed(_)) {
                inner
            } else if side {
                Rect { x: inner.x + pw + 2, width: inner.width.saturating_sub(pw + 2), ..inner }
            } else {
                Rect { y: inner.y + ph + 1, height: inner.height.saturating_sub(ph + 1), ..inner }
            }
        }
        _ => {
            if let Some(s) = &src {
                let (PosterSrc::Local(_, u) | PosterSrc::Remote(u)) = s;
                lines.push(Line::from(format!("poster: {u}").fg(p::muted())));
            }
            inner
        }
    };
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }).scroll((scroll, 0)), text_area);
}

fn draw_media(f: &mut Frame, area: Rect, app: &mut App, gfx: &mut Gfx) {
    if app.lib.adding && app.lib.stack.is_empty() {
        draw_add(f, area, app, gfx);
    } else if app.profile == Profile::Small && app.lib.show_queue {
        draw_queue_strip(f, area, app);
    } else if app.lib.stack.is_empty() {
        draw_library(f, area, app, gfx);
    } else {
        draw_depth(f, area, app);
    }
}

fn draw_add(f: &mut Frame, area: Rect, app: &mut App, gfx: &mut Gfx) {
    let small = app.profile == Profile::Small;
    let body = if small && app.detail {
        area
    } else {
        let [bar, rest] = Layout::vertical([Constraint::Length(3), Constraint::Min(3)]).areas(area);
        let q = if app.search.query.is_empty() { "(press / to type)".to_string() } else { app.search.query.clone() };
        f.render_widget(
            Paragraph::new(Line::from(vec![Span::styled(format!("{}  ", app.search.target.label()), Style::new().fg(p::info())), Span::raw(q)]))
                .block(focused_block("Add — lookup")),
            bar,
        );
        rest
    };
    let p = panes(app, body, 55);
    if let Some(list) = p.list {
        match &app.search.results {
            None if app.search.loading => f.render_widget(Paragraph::new("searching…").block(block("Results")), list),
            None => f.render_widget(Paragraph::new("").block(block("Results")), list),
            Some(Err(e)) => f.render_widget(Paragraph::new(e.clone()).fg(p::error()).wrap(Wrap { trim: false }).block(block("Results")), list),
            Some(Ok(items)) => {
                let rows: Vec<Row> = items
                    .iter()
                    .map(|i| {
                        let mut c = vec![Cell::from(i.title.clone()), Cell::from(i.year.map(|y| y.to_string()).unwrap_or_default())];
                        if !small {
                            c.push(Cell::from(i.origin.clone()));
                            c.push(Cell::from(i.seasons.map(|s| s.to_string()).unwrap_or_default()));
                        }
                        c.push(Cell::from(if i.in_library { "in library" } else { "" }).fg(p::ok()));
                        Row::new(c)
                    })
                    .collect();
                let (h, w) = if small {
                    (vec!["title", "year", ""], vec![Constraint::Fill(1), Constraint::Length(4), Constraint::Length(10)])
                } else {
                    (
                        vec!["title", "year", origin_label(app.search.target), "seasons", ""],
                        vec![Constraint::Fill(1), Constraint::Length(4), Constraint::Length(16), Constraint::Length(7), Constraint::Length(10)],
                    )
                };
                let n = items.len();
                f.render_stateful_widget(table(rows, &w, h, format!("Results ({n})")), list, &mut app.search.table);
            }
        }
    }
    if let Some(det) = p.detail {
        let item = match (&app.search.results, app.search.table.selected()) {
            (Some(Ok(items)), Some(i)) => items.get(i).cloned(),
            _ => None,
        };
        let title = detail_title(app, if small { "Detail — Enter add" } else { "Detail" });
        match item {
            Some(it) => {
                let mut s = Section::kv(
                    "Lookup result",
                    vec![
                        ("title", it.title.clone()),
                        ("year", it.year.map(|y| y.to_string()).unwrap_or_default()),
                        ("id", it.external_id.clone()),
                        ("status", it.status.clone()),
                        (origin_label(app.search.target), it.origin.clone()),
                        ("seasons", it.seasons.map(|s| s.to_string()).unwrap_or_default()),
                        ("in library", it.in_library.to_string()),
                    ],
                );
                s.rows.retain(|r| !r[1].is_empty());
                let mut lines = section_lines(&[s], det.width.saturating_sub(20));
                lines.push(Line::from(it.overview.clone()));
                let src = it
                    .poster_local
                    .clone()
                    .map(|p| PosterSrc::Local(app.search.target.service(), p))
                    .or_else(|| it.poster_remote.clone().map(PosterSrc::Remote));
                let scroll = app.search.scroll;
                poster_detail(f, gfx, app, det, &title, src, (lines, scroll));
            }
            None => detail(f, det, &title, vec![], 0),
        }
    }
}

/// What the lookup's `origin` column holds for each target.
fn origin_label(t: crate::model::AddTarget) -> &'static str {
    match t {
        crate::model::AddTarget::Movie => "studio",
        crate::model::AddTarget::Artist => "type · disambiguation",
        _ => "network",
    }
}

fn draw_add_form(f: &mut Frame, form: &AddForm) {
    // Header, blank, fields, blank, button, hint, a result line and its blank, borders.
    let area = centered(f.area(), 72, form.fields().len() as u16 + 8);
    f.render_widget(Clear, area);
    let mut lines = vec![Line::from(vec![
        Span::styled(form.target.label(), Style::new().fg(p::info())),
        Span::raw(match form.item.year {
            Some(y) => format!("  {} ({y})", form.item.title),
            None => format!("  {}", form.item.title),
        }),
    ])];
    lines.push(Line::default());
    match &form.opts {
        None => lines.push(Line::from("loading quality profiles and root folders…")),
        Some(Err(e)) => lines.push(Line::from(e.clone()).fg(p::error())),
        Some(Ok(o)) => {
            let profile = |v: &[crate::model::Profile], i: usize| v.get(i).map(|p| format!("{} (id {})", p.name, p.id)).unwrap_or("(none)".into());
            for (i, field) in form.fields().iter().enumerate() {
                let (k, v) = match field {
                    Field::Profile => ("quality profile", profile(&o.profiles, form.profile)),
                    Field::Metadata => ("metadata profile", profile(&o.metadata_profiles, form.metadata)),
                    Field::Root => ("root folder", o.root_folders.get(form.root).cloned().unwrap_or("(none)".into())),
                    Field::Monitor => ("monitor", form.target.monitor_options()[form.monitor].to_string()),
                    Field::NewItems => ("monitorNewItems", form.target.new_item_options().get(form.new_items).unwrap_or(&"").to_string()),
                    Field::Search => (if form.target == crate::model::AddTarget::Artist { "search missing" } else { "search on add" }, form.search.to_string()),
                    Field::Submit => continue,
                };
                let st = if form.field == i { hl() } else { Style::new() };
                lines.push(Line::from(vec![Span::styled(format!("{k:>16}  "), Style::new().fg(p::muted())), Span::styled(format!("◀ {v} ▶"), st)]));
            }
            lines.push(Line::default());
            let st = if form.current() == Field::Submit { hl().bold() } else { Style::new().bold() };
            let label = if form.submitting { "[ adding… ]" } else { "[ Add ]" };
            lines.push(Line::from(Span::styled(format!("{:>18}{label}", ""), st)));
        }
    }
    if let Some(r) = &form.result {
        lines.push(Line::default());
        lines.push(match r {
            Ok(s) => Line::from(format!("{s}  (Enter/Esc close)")).fg(p::ok()),
            Err(e) => Line::from(e.clone()).fg(p::error()),
        });
    }
    lines.push(Line::from("n/e field  h/i change  Enter next/submit  Esc close".fg(p::muted())));
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }).block(focused_block("Add")), area);
}

fn draw_library(f: &mut Frame, area: Rect, app: &mut App, gfx: &mut Gfx) {
    let id = ServiceId::LIBRARIES[app.lib.idx];
    let small = app.profile == Profile::Small;
    let p = panes(app, area, 62);
    let p = with_queue_strip(f, app, p);
    if let Some(Err(e)) = app.lib.data.get(&id) {
        let e = e.clone();
        f.render_widget(Paragraph::new(e).fg(p::error()).wrap(Wrap { trim: false }).block(block(format!("{} library", id.label()))), area);
        return;
    }
    let items: Vec<crate::model::LibItem> = app.lib_filtered().into_iter().cloned().collect();
    if let Some(list) = p.list {
        let total = match app.lib.data.get(&id) {
            Some(Ok(v)) => v.len(),
            _ => 0,
        };
        let title = format!(
            "{} library — {}/{} shown{}{}",
            id.label(),
            items.len(),
            total,
            if app.lib.filter.is_empty() { String::new() } else { format!(" — filter \"{}\"", app.lib.filter) },
            if app.lib.loading { " — loading…" } else { "" }
        );
        let rows: Vec<Vec<Cell>> = items
            .iter()
            .map(|i| {
                let mut c = vec![
                    Cell::from(i.title.clone()),
                    Cell::from(i.year.map(|y| y.to_string()).unwrap_or_default()),
                    Cell::from(if i.monitored { "mon" } else { "-" }),
                    Cell::from(i.have.clone()),
                ];
                if !small {
                    c.push(Cell::from(human_bytes(i.size)));
                    c.push(Cell::from(i.status.clone()));
                }
                c
            })
            .collect();
        let (h, w) = if small {
            (vec!["title", "year", "mon", "have"], vec![Constraint::Fill(1), Constraint::Length(4), Constraint::Length(3), Constraint::Length(14)])
        } else {
            (
                vec!["title", "year", "mon", "have", "size", "status"],
                vec![
                    Constraint::Fill(1),
                    Constraint::Length(4),
                    Constraint::Length(3),
                    Constraint::Length(16),
                    Constraint::Length(10),
                    Constraint::Length(10),
                ],
            )
        };
        let (rows, w, h) = with_marks(app, rows, w, h);
        f.render_stateful_widget(table(rows, &w, h, title), list, &mut app.lib.table);
    }
    if let Some(det) = p.detail {
        let title = detail_title(app, "Item");
        match app.lib.table.selected().and_then(|i| items.get(i)) {
            Some(it) => {
                let mut s = Section::kv(
                    "Library item",
                    vec![
                        ("title", it.title.clone()),
                        ("year", it.year.map(|y| y.to_string()).unwrap_or_default()),
                        ("id", it.id.to_string()),
                        ("monitored", it.monitored.to_string()),
                        ("have", it.have.clone()),
                        ("size on disk", human_bytes(it.size)),
                        ("status", it.status.clone()),
                        ("path", it.path.clone()),
                        ("file", it.file.as_ref().map(|f| f.path.clone()).unwrap_or_default()),
                        ("file quality", it.file.as_ref().map(|f| f.quality.clone()).unwrap_or_default()),
                        ("file id", it.file.as_ref().map(|f| f.id.to_string()).unwrap_or_default()),
                    ],
                );
                s.rows.retain(|r| !r[1].is_empty());
                let mut secs = vec![s];
                secs.extend(item_queue_section(app, it.id));
                if let Some(sel) = app.selection_facts() {
                    secs.insert(0, Section::kv("Selection (marked rows)", sel));
                }
                let mut lines = section_lines(&secs, det.width.saturating_sub(20));
                lines.push(Line::from(it.overview.clone()));
                let src = it.poster.clone().map(|p| PosterSrc::Local(id, p));
                poster_detail(f, gfx, app, det, &title, src, (lines, 0));
            }
            None => detail(f, det, &title, vec![], 0),
        }
    }
}

fn mon(on: bool) -> Cell<'static> {
    if on { Cell::from("●").fg(p::ok()) } else { Cell::from("○").fg(p::muted()) }
}

fn file_cell(f: Option<&crate::model::FileInfo>) -> Cell<'static> {
    match f {
        Some(f) => Cell::from(format!("{} {}", f.quality, human_bytes(f.size))),
        None => Cell::from("missing").fg(p::muted()),
    }
}

fn age(hours: f64) -> String {
    if hours < 48.0 { format!("{hours:.0}h") } else { format!("{:.0}d", hours / 24.0) }
}

fn file_rows(f: Option<&crate::model::FileInfo>) -> Vec<(&'static str, String)> {
    match f {
        Some(f) => vec![
            ("file", f.path.clone()),
            ("quality", f.quality.clone()),
            ("size", human_bytes(f.size)),
            ("file id", f.id.to_string()),
        ],
        None => vec![("file", "none".into())],
    }
}

/// Prepend the mark column (`▌` on marked rows, which also turn yellow).
fn with_marks<'a>(
    app: &App,
    rows: Vec<Vec<Cell<'a>>>,
    mut widths: Vec<Constraint>,
    mut header: Vec<&'a str>,
) -> (Vec<Row<'a>>, Vec<Constraint>, Vec<&'a str>) {
    let ids = app.level_ids();
    let marks = app.marks();
    widths.insert(0, Constraint::Length(1));
    header.insert(0, "");
    let rows = rows
        .into_iter()
        .enumerate()
        .map(|(k, mut c)| {
            let marked = ids.get(k).is_some_and(|id| marks.contains(id));
            c.insert(0, if marked { Cell::from("▌").fg(p::warn()) } else { Cell::from(" ") });
            let r = Row::new(c);
            if marked { r.style(Style::new().fg(p::warn())) } else { r }
        })
        .collect();
    (rows, widths, header)
}

/// A list that is loading or failed, in place of a table.
fn placeholder(f: &mut Frame, area: Rect, title: String, state: Option<&String>, loading: &str) {
    let p = match state {
        Some(e) => Paragraph::new(e.clone()).fg(p::error()),
        None => Paragraph::new(loading.to_string()).fg(p::muted()),
    };
    f.render_widget(p.wrap(Wrap { trim: false }).block(block(title)), area);
}

/// Seasons, episodes, albums, tracks or releases: whichever level of the Media drill-down is open.
fn draw_depth(f: &mut Frame, area: Rect, app: &mut App) {
    let small = app.profile == Profile::Small;
    let p = panes(app, area, 62);
    let p = with_queue_strip(f, app, p);
    let w = p.detail.map(|d| d.width).unwrap_or(80);
    let mut rows: Vec<Vec<Cell>> = Vec::new();
    let mut header: Vec<&str> = Vec::new();
    let mut widths: Vec<Constraint> = Vec::new();
    let mut title: String;
    let mut facts: Vec<Section> = Vec::new();
    let mut extra: Vec<Line> = Vec::new();
    let mut problem: Option<(Option<String>, &str)> = None;
    let sel = |t: &TableState| t.selected().unwrap_or(0);
    match app.lib.stack.last() {
        None => return,
        Some(Depth::Seasons { item, table }) => {
            title = format!("{} — seasons", item.title);
            match app.series_detail(item.id) {
                Some(Ok(d)) => {
                    title = format!("{} — {} seasons", item.title, d.seasons.len());
                    header = vec!["mon", "season", "files", "eps", "total", "size"];
                    widths = vec![Constraint::Length(3), Constraint::Fill(1), Constraint::Length(5), Constraint::Length(5), Constraint::Length(5), Constraint::Length(10)];
                    for x in &d.seasons {
                        rows.push(vec![
                            mon(x.monitored),
                            Cell::from(if x.number == 0 { "Specials".into() } else { format!("Season {}", x.number) }),
                            Cell::from(x.files.to_string()),
                            Cell::from(x.episodes.to_string()),
                            Cell::from(x.total.to_string()),
                            Cell::from(human_bytes(x.size)),
                        ]);
                    }
                    if let Some(x) = d.seasons.get(sel(table)) {
                        facts.push(Section::kv(
                            "Season (series.seasons[])",
                            vec![
                                ("season", x.number.to_string()),
                                ("monitored", x.monitored.to_string()),
                                ("episodeFileCount", x.files.to_string()),
                                ("episodeCount", x.episodes.to_string()),
                                ("totalEpisodeCount", x.total.to_string()),
                                ("sizeOnDisk", human_bytes(x.size)),
                            ],
                        ));
                        let mut eps = Section::new("Episodes", &["ep", "mon", "file"]);
                        for e in d.episodes.iter().filter(|e| e.season == x.number) {
                            eps.row(vec![
                                e.number.to_string(),
                                if e.monitored { "yes" } else { "no" }.into(),
                                e.file.as_ref().map(|f| f.quality.clone()).unwrap_or_else(|| "missing".into()),
                            ]);
                        }
                        facts.push(eps);
                    }
                }
                Some(Err(e)) => problem = Some((Some(e.clone()), "")),
                None => problem = Some((None, "loading /series, /episode, /episodefile…")),
            }
        }
        Some(Depth::Episodes { item, season, table }) => {
            let eps = app.season_episodes(item.id, *season);
            title = format!("{} — {} — {} episodes, {} with files", item.title, if *season == 0 { "Specials".into() } else { format!("Season {season}") }, eps.len(), eps.iter().filter(|e| e.file.is_some()).count());
            header = if small { vec!["mon", "ep", "title", "file"] } else { vec!["mon", "ep", "title", "aired", "file"] };
            widths = if small {
                vec![Constraint::Length(3), Constraint::Length(3), Constraint::Fill(1), Constraint::Length(12)]
            } else {
                vec![Constraint::Length(3), Constraint::Length(3), Constraint::Fill(1), Constraint::Length(10), Constraint::Length(22)]
            };
            for e in &eps {
                let mut c = vec![mon(e.monitored), Cell::from(e.number.to_string()), Cell::from(e.title.clone())];
                if !small {
                    c.push(Cell::from(e.air_date.clone()));
                }
                c.push(if small { Cell::from(e.file.as_ref().map(|f| f.quality.clone()).unwrap_or_else(|| "missing".into())) } else { file_cell(e.file.as_ref()) });
                rows.push(c);
            }
            if let Some(e) = eps.get(sel(table)) {
                let mut kv = vec![
                    ("episode", format!("S{:02}E{:02}", e.season, e.number)),
                    ("title", e.title.clone()),
                    ("aired", e.air_date.clone()),
                    ("monitored", e.monitored.to_string()),
                    ("episode id", e.id.to_string()),
                ];
                kv.extend(file_rows(e.file.as_ref()));
                facts.push(Section::kv("Episode", kv));
            }
            if app.series_detail(item.id).is_none() {
                problem = Some((None, "loading…"));
            }
        }
        Some(Depth::Albums { item, table }) => {
            title = format!("{} — albums", item.title);
            match app.artist_albums(item.id) {
                Some(Ok(albums)) => {
                    title = format!("{} — {} albums", item.title, albums.len());
                    header = if small { vec!["mon", "title", "tracks"] } else { vec!["mon", "title", "type", "released", "tracks", "size"] };
                    widths = if small {
                        vec![Constraint::Length(3), Constraint::Fill(1), Constraint::Length(7)]
                    } else {
                        vec![Constraint::Length(3), Constraint::Fill(1), Constraint::Length(8), Constraint::Length(10), Constraint::Length(7), Constraint::Length(10)]
                    };
                    for a in albums {
                        let mut c = vec![mon(a.monitored), Cell::from(a.title.clone())];
                        if !small {
                            c.push(Cell::from(a.kind.clone()));
                            c.push(Cell::from(a.release_date.clone()));
                        }
                        c.push(Cell::from(format!("{}/{}", a.files, a.tracks)));
                        if !small {
                            c.push(Cell::from(human_bytes(a.size)));
                        }
                        rows.push(c);
                    }
                    if let Some(a) = albums.get(sel(table)) {
                        facts.push(Section::kv(
                            "Album",
                            vec![
                                ("title", a.title.clone()),
                                ("type", a.kind.clone()),
                                ("released", a.release_date.clone()),
                                ("monitored", a.monitored.to_string()),
                                ("trackFileCount", a.files.to_string()),
                                ("totalTrackCount", a.tracks.to_string()),
                                ("sizeOnDisk", human_bytes(a.size)),
                                ("album id", a.id.to_string()),
                            ],
                        ));
                    }
                }
                Some(Err(e)) => problem = Some((Some(e.clone()), "")),
                None => problem = Some((None, "loading /album…")),
            }
        }
        Some(Depth::Tracks { item, album, table }) => {
            title = format!("{} – {} — tracks", item.title, album.title);
            match app.album_tracks(album.id) {
                Some(Ok(tracks)) => {
                    title = format!("{} – {} — {} tracks, {} with files", item.title, album.title, tracks.len(), tracks.iter().filter(|t| t.file.is_some()).count());
                    header = vec!["#", "title", "length", "file"];
                    widths = vec![Constraint::Length(4), Constraint::Fill(1), Constraint::Length(6), Constraint::Length(if small { 10 } else { 22 })];
                    for t in tracks {
                        let secs = t.duration_ms / 1000;
                        rows.push(vec![
                            Cell::from(t.number.clone()),
                            Cell::from(t.title.clone()),
                            Cell::from(format!("{}:{:02}", secs / 60, secs % 60)),
                            file_cell(t.file.as_ref()),
                        ]);
                    }
                    if let Some(t) = tracks.get(sel(table)) {
                        let mut kv = vec![("track", t.number.clone()), ("title", t.title.clone()), ("track id", t.id.to_string())];
                        kv.extend(file_rows(t.file.as_ref()));
                        facts.push(Section::kv("Track", kv));
                    }
                }
                Some(Err(e)) => problem = Some((Some(e.clone()), "")),
                None => problem = Some((None, "loading /track, /trackfile…")),
            }
        }
        Some(Depth::Releases { label, data, table, .. }) => {
            title = format!("Releases — {label}");
            match data {
                Some(Ok(v)) => {
                    title = format!("Releases — {label} — {} found, {} approved", v.len(), v.iter().filter(|r| r.approved).count());
                    header = if small { vec!["ok", "quality", "size", "title"] } else { vec!["ok", "quality", "size", "age", "peers", "score", "indexer", "title"] };
                    widths = if small {
                        vec![Constraint::Length(2), Constraint::Length(12), Constraint::Length(9), Constraint::Fill(1)]
                    } else {
                        vec![
                            Constraint::Length(2),
                            Constraint::Length(14),
                            Constraint::Length(9),
                            Constraint::Length(5),
                            Constraint::Length(7),
                            Constraint::Length(5),
                            Constraint::Length(14),
                            Constraint::Fill(1),
                        ]
                    };
                    for r in v {
                        let ok = if r.approved { Cell::from("✓").fg(p::ok()) } else { Cell::from("✗").fg(p::error()) };
                        let mut c = vec![ok, Cell::from(r.quality.clone()), Cell::from(human_bytes(r.size))];
                        if !small {
                            c.push(Cell::from(age(r.age_hours)));
                            c.push(Cell::from(match (r.seeders, r.leechers) {
                                (Some(s), Some(l)) if r.protocol == "torrent" => format!("{s}/{l}"),
                                _ => "-".into(),
                            }));
                            c.push(Cell::from(r.custom_format_score.map(|x| x.to_string()).unwrap_or_default()));
                            c.push(Cell::from(r.indexer.clone()));
                        }
                        c.push(Cell::from(r.title.clone()));
                        rows.push(c);
                    }
                    if let Some(r) = v.get(sel(table)) {
                        facts.push(Section::kv(
                            "Release",
                            vec![
                                ("title", r.title.clone()),
                                ("quality", r.quality.clone()),
                                ("size", human_bytes(r.size)),
                                ("age", age(r.age_hours)),
                                ("protocol", r.protocol.clone()),
                                ("indexer", format!("{} (id {})", r.indexer, r.indexer_id)),
                                ("seeders/leechers", format!("{}/{}", r.seeders.map(|x| x.to_string()).unwrap_or("-".into()), r.leechers.map(|x| x.to_string()).unwrap_or("-".into()))),
                                ("custom format score", r.custom_format_score.map(|x| x.to_string()).unwrap_or_default()),
                                ("approved", r.approved.to_string()),
                            ],
                        ));
                        let mut rj = Section::new("Rejections (verbatim)", &["reason"]);
                        for x in &r.rejections {
                            rj.row(vec![x.clone()]);
                        }
                        facts.push(rj);
                        extra.push(Line::from(format!("guid: {}", r.guid).fg(p::muted())));
                    }
                }
                Some(Err(e)) => problem = Some((Some(e.clone()), "")),
                None => problem = Some((None, "GET /release: the service is querying every indexer (waits up to 120 s)…")),
            }
        }
    }
    let dtitle = detail_title(app, "Detail");
    let scroll = app.lib.scroll;
    if let Some(list) = p.list {
        match problem {
            Some((err, loading)) if rows.is_empty() => placeholder(f, list, title, err.as_ref(), loading),
            _ => {
                let (rows, widths, header) = with_marks(app, rows, widths, header);
                let t = table(rows, &widths, header, title);
                if let Some(l) = app.lib.stack.last_mut() {
                    f.render_stateful_widget(t, list, l.table());
                }
            }
        }
    }
    if let Some(sel) = app.selection_facts() {
        facts.insert(0, Section::kv("Selection (marked rows)", sel));
    }
    if let Some(i) = app.cursor_item() {
        facts.extend(item_queue_section(app, i));
    }
    if let Some(det) = p.detail {
        let mut lines = section_lines(&facts, w);
        lines.extend(extra);
        detail(f, det, &dtitle, lines, scroll);
    }
}

fn draw_queue(f: &mut Frame, area: Rect, app: &mut App, gfx: &mut Gfx) {
    let small = app.profile == Profile::Small;
    let (speeds, taken) = app.chart_sab_speeds();
    let body = if speeds.len() >= 2 && !(small && app.detail) {
        let h = if small { 4 } else { 6 };
        let [chart, rest] = Layout::vertical([Constraint::Length(h), Constraint::Min(3)]).areas(area);
        // "now" is the latest sample (text, live); the chart and max are the snapshot.
        let now = app.sab_speed.back().map(|(_, v)| *v).unwrap_or(0.0);
        let max = speeds.iter().copied().fold(0.0, f64::max);
        let mins = (speeds.len() * 5).div_ceil(60);
        let title = format!(
            "SABnzbd speed — now {}/s, max {}/s, {} samples / {mins} min, chart at {}",
            human_bytes(now * 1024.0),
            human_bytes(max * 1024.0),
            speeds.len(),
            taken.format("%H:%M:%S")
        );
        chart_strip(f, gfx, chart, title, &[(&speeds, gfx::ok())]);
        rest
    } else {
        area
    };
    let p = panes(app, body, 60);
    let (rows_src, title): (Vec<_>, String) = if app.queue.show_history {
        match &app.queue.history {
            Some(Ok(h)) => (h.clone(), format!("SABnzbd history ({})", h.len())),
            Some(Err(e)) => (vec![], format!("SABnzbd history — {e}")),
            None => (vec![], "SABnzbd history — loading…".into()),
        }
    } else {
        let errs = if app.queue.errors.is_empty() { String::new() } else { format!(" — {} source error(s)", app.queue.errors.len()) };
        (app.queue.rows.clone(), format!("Queue ({}){errs}", app.queue.rows.len()))
    };
    if let Some(list) = p.list {
        let bar_w: u16 = if small { 6 } else { 12 };
        let rows: Vec<Row> = rows_src
            .iter()
            .map(|r| {
                let bar = match (gfx.images(), r.progress) {
                    (false, Some(pr)) => gfx::text_bar(pr / 100.0, bar_w as usize),
                    _ => String::new(),
                };
                let mut c = vec![
                    Cell::from(r.source.short()),
                    Cell::from(r.title.clone()),
                    Cell::from(bar).style(Style::new().fg(gfx::rgb(gfx::info()))),
                ];
                if !small {
                    c.push(Cell::from(r.progress.map(|p| format!("{p:.0}%")).unwrap_or_default()));
                    c.push(Cell::from(r.status.clone()));
                    c.push(Cell::from(r.left.clone()));
                    c.push(Cell::from(r.eta.clone()));
                }
                let warn = r.messages.iter().any(|m| !m.starts_with("nzo_id") && !m.starts_with("storage"));
                Row::new(c).style(if warn { Style::new().fg(p::warn()) } else { Style::new() })
            })
            .collect();
        let (h, w) = if small {
            (vec!["src", "title", "progress"], vec![Constraint::Length(3), Constraint::Fill(1), Constraint::Length(bar_w)])
        } else {
            let eta = if app.queue.show_history { "completed" } else { "eta" };
            (
                vec!["src", "title", "progress", "%", "status", "left/size", eta],
                vec![
                    Constraint::Length(3),
                    Constraint::Fill(1),
                    Constraint::Length(bar_w),
                    Constraint::Length(4),
                    Constraint::Length(22),
                    Constraint::Length(10),
                    Constraint::Length(11),
                ],
            )
        };
        let inner = block("").inner(list);
        f.render_stateful_widget(table(rows, &w, h, title), list, &mut app.queue.table);
        if gfx.images() {
            let offset = app.queue.table.offset();
            for (i, cell) in column_cells(inner, &w, 2, offset, rows_src.len()) {
                if let Some(pr) = rows_src[i].progress {
                    gfx.spec(f, cell, &Spec::Bar(pr / 100.0, gfx::info()));
                }
            }
        }
    }
    if let Some(det) = p.detail {
        let mut sections = Vec::new();
        if let Some(r) = app.queue.table.selected().and_then(|i| rows_src.get(i)) {
            let mut s = Section::kv(
                "Item",
                vec![
                    ("source", r.source.label().to_string()),
                    ("title", r.title.clone()),
                    ("status", r.status.clone()),
                    ("progress", r.progress.map(|p| format!("{p:.1}%")).unwrap_or_default()),
                    ("left/size", r.left.clone()),
                    ("eta/completed", r.eta.clone()),
                    ("client", r.client.clone()),
                ],
            );
            s.rows.retain(|r| !r[1].is_empty());
            sections.push(s);
            let mut m = Section::new("Messages (verbatim)", &["message"]);
            for line in &r.messages {
                m.row(vec![line.clone()]);
            }
            sections.push(m);
        }
        if !app.queue.errors.is_empty() {
            let mut s = Section::new("Source errors", &["error"]);
            for e in &app.queue.errors {
                s.row(vec![e.clone()]);
            }
            sections.push(s);
        }
        detail(f, det, &detail_title(app, "Detail"), section_lines(&sections, det.width), app.queue.scroll);
    }
}

fn draw_logs(f: &mut Frame, area: Rect, app: &mut App, gfx: &mut Gfx) {
    let small = app.profile == Profile::Small;
    let svc_filter = app.logs.service;
    let svc = svc_filter.map(|s| s.name()).unwrap_or("all");
    let body = if small && app.detail {
        area
    } else {
        let ((all, warn), taken) = app.chart_log_rates(svc_filter);
        let h = if small { 4 } else { 6 };
        let [chart, rest] = Layout::vertical([Constraint::Length(h), Constraint::Min(3)]).areas(area);
        let total: f64 = all.iter().sum();
        let wtotal: f64 = warn.iter().sum();
        let max = all.iter().copied().fold(0.0, f64::max);
        let title = format!(
            "records/min, last 60 min, svc={svc} — {total:.0} total, {wtotal:.0} WRN+ (amber), max {max:.0}/min, chart at {}",
            taken.format("%H:%M:%S")
        );
        chart_strip(f, gfx, chart, title, &[(&all, gfx::info()), (&warn, gfx::warn())]);
        rest
    };
    let p = panes(app, body, 62);
    let store = &app.logs.store;
    let first = store.records.front().map(|r| r.ts.format("%m-%d %H:%M:%S").to_string()).unwrap_or_default();
    let filt = if app.logs.filter.is_empty() { String::new() } else { format!(" text~\"{}\"", app.logs.filter) };
    let src_err = store.source_error.as_ref().map(|e| format!(" — {e}")).unwrap_or_default();
    let visible = p.list.map(|l| l.height.saturating_sub(3) as usize).unwrap_or(1);
    let det_w = p.detail.map(|d| d.width).unwrap_or(80);

    let mut lines = Vec::new();
    let mut dtitle = "Detail".to_string();
    if app.logs.grouped {
        let groups = app.log_groups();
        let n = groups.len();
        let sel = app.logs.selected.min(n.saturating_sub(1));
        if let Some(list) = p.list {
            let start = sel.saturating_sub(visible.saturating_sub(1));
            let rows: Vec<Row> = groups
                .iter()
                .skip(start)
                .take(visible)
                .map(|g| {
                    let mut c = vec![
                        Cell::from(g.count.to_string()),
                        Cell::from(g.key.level.label()).style(level_style(g.key.level)),
                        Cell::from(g.key.service.short()),
                    ];
                    if !small {
                        c.push(Cell::from(g.last.format("%m-%d %H:%M:%S").to_string()));
                        c.push(Cell::from(trunc(&g.key.component, 28)));
                    }
                    c.push(Cell::from(g.key.pattern.clone()));
                    Row::new(c)
                })
                .collect();
            let (h, w) = if small {
                (vec!["n", "lvl", "svc", "pattern"], vec![Constraint::Length(5), Constraint::Length(3), Constraint::Length(3), Constraint::Fill(1)])
            } else {
                (
                    vec!["count", "lvl", "svc", "last seen", "component", "pattern"],
                    vec![
                        Constraint::Length(6),
                        Constraint::Length(3),
                        Constraint::Length(3),
                        Constraint::Length(14),
                        Constraint::Length(28),
                        Constraint::Fill(1),
                    ],
                )
            };
            let sort = if app.logs.sort == GroupSort::Count { "count" } else { "last seen" };
            let title = format!(
                "Log patterns {n} — svc={svc} lvl>={}{filt} sort={sort} — {} records since {first}{src_err}",
                app.logs.min_level.label(),
                store.records.len() as u64 + store.evicted
            );
            let mut ts = TableState::default().with_selected((n > 0).then(|| sel - start));
            f.render_stateful_widget(table(rows, &w, h, title), list, &mut ts);
        }
        if let Some(g) = groups.get(sel) {
            dtitle = "Pattern".into();
            let s = Section::kv(
                "Group",
                vec![
                    ("service", g.key.service.label().to_string()),
                    ("level", format!("{:?}", g.key.level)),
                    ("component", g.key.component.clone()),
                    ("count", g.count.to_string()),
                    ("first seen", g.first.format("%Y-%m-%d %H:%M:%S%.3f").to_string()),
                    ("last seen", g.last.format("%Y-%m-%d %H:%M:%S%.3f").to_string()),
                    ("units", g.units.join(", ")),
                    ("pattern", g.key.pattern.clone()),
                ],
            );
            lines = section_lines(&[s], det_w);
            lines.push(Line::from("Most recent message:".bold()));
            lines.push(Line::from(g.last_message.clone()));
            lines.push(Line::default());
            lines.push(Line::from(
                format!("journalctl -u {} --since '{}'", g.units.first().cloned().unwrap_or_default(), g.first.format("%Y-%m-%d %H:%M:%S"))
                    .fg(p::muted()),
            ));
        }
        app.logs.selected = sel;
    } else {
        let idxs = app.log_records();
        let n = idxs.len();
        let sel = if app.logs.follow { 0 } else { app.logs.selected.min(n.saturating_sub(1)) };
        let store = &app.logs.store;
        if let Some(list) = p.list {
            let start = sel.saturating_sub(visible.saturating_sub(1));
            let rows: Vec<Row> = idxs
                .iter()
                .skip(start)
                .take(visible)
                .map(|&i| {
                    let r = &store.records[i];
                    let mut c = vec![
                        Cell::from(r.ts.format(if small { "%H:%M:%S" } else { "%m-%d %H:%M:%S%.3f" }).to_string()),
                        Cell::from(r.level.label()).style(level_style(r.level)),
                        Cell::from(r.service.short()),
                    ];
                    if !small {
                        c.push(Cell::from(trunc(&r.component, 24)));
                    }
                    c.push(Cell::from(r.message.clone()));
                    Row::new(c)
                })
                .collect();
            let (h, w) = if small {
                (vec!["time", "lvl", "svc", "message"], vec![Constraint::Length(8), Constraint::Length(3), Constraint::Length(3), Constraint::Fill(1)])
            } else {
                (
                    vec!["time", "lvl", "svc", "component", "message"],
                    vec![Constraint::Length(18), Constraint::Length(3), Constraint::Length(3), Constraint::Length(24), Constraint::Fill(1)],
                )
            };
            let title = format!(
                "Log records {n} — svc={svc} lvl>={}{filt}{} — newest first{src_err}",
                app.logs.min_level.label(),
                if app.logs.follow { " — following" } else { "" }
            );
            let mut ts = TableState::default().with_selected((n > 0).then(|| sel - start));
            f.render_stateful_widget(table(rows, &w, h, title), list, &mut ts);
        }
        if let Some(&i) = idxs.get(sel) {
            let r = &store.records[i];
            dtitle = "Record".into();
            let s = Section::kv(
                "Record",
                vec![
                    ("time", r.ts.format("%Y-%m-%d %H:%M:%S%.6f").to_string()),
                    ("unit", r.unit.clone()),
                    ("pid", r.pid.clone()),
                    ("level", format!("{:?}", r.level)),
                    (
                        "level from",
                        match r.level_source {
                            LevelSource::Line => "line prefix",
                            LevelSource::Continuation => "previous line of same unit (<50 ms)",
                            LevelSource::Priority => "journald PRIORITY",
                        }
                        .to_string(),
                    ),
                    ("component", r.component.clone()),
                ],
            );
            lines = section_lines(&[s], det_w);
            lines.push(Line::from(r.message.clone()));
        }
        app.logs.selected = sel;
    }
    if let Some(det) = p.detail {
        detail(f, det, &detail_title(app, &dtitle), lines, app.logs.scroll);
    }
}

fn draw_config(f: &mut Frame, area: Rect, app: &mut App) {
    let id = app.conf_service();
    let (list, det) = match app.profile {
        Profile::Small if app.detail => (None, Some(area)),
        Profile::Small => (Some(area), None),
        Profile::Large => {
            let [a, b] = Layout::horizontal([Constraint::Length(18), Constraint::Min(20)]).areas(area);
            (Some(a), Some(b))
        }
    };
    if let Some(list) = list {
        let rows: Vec<Row> = ServiceId::ALL.iter().map(|s| Row::new(vec![s.label()])).collect();
        let mut ts = TableState::default().with_selected(Some(app.conf.idx));
        f.render_stateful_widget(Table::new(rows, [Constraint::Fill(1)]).row_highlight_style(hl()).block(focused_block("Service")), list, &mut ts);
    }
    let Some(det) = det else { return };

    if app.conf.show_diff {
        let lines: Vec<Line> = match &app.conf.diff {
            None => vec![Line::from("running git diff…")],
            Some(Err(e)) => vec![Line::from(e.clone()).fg(p::error())],
            Some(Ok(l)) => l
                .iter()
                .map(|s| {
                    let st = if s.starts_with('+') && !s.starts_with("+++") {
                        Style::new().fg(p::ok())
                    } else if s.starts_with('-') && !s.starts_with("---") {
                        Style::new().fg(p::error())
                    } else if s.starts_with("@@") || s.starts_with('$') {
                        Style::new().fg(p::info())
                    } else {
                        Style::new()
                    };
                    Line::from(Span::styled(s.clone(), st))
                })
                .collect(),
        };
        detail(f, det, &detail_title(app, "git diff (d: back)"), lines, app.conf.scroll);
        return;
    }

    let mut sections = Vec::new();
    if let Some(r) = &app.conf.last_rebuild {
        sections.push(Section::kv("Last nixos-rebuild", vec![("result", r.clone())]));
    }
    if let Some(m) = app.conf.module.get(&id) {
        sections.push(m.clone());
    }
    match app.conf.live.get(&id) {
        Some(Ok(v)) => {
            for s in v {
                let mut s = s.clone();
                s.title = format!("Live: {}", s.title);
                sections.push(s);
            }
        }
        Some(Err(e)) => sections.push(Section::kv("Live (API)", vec![("error", e.clone())])),
        None if app.conf.loading => sections.push(Section::kv("Live (API)", vec![("state", "loading…".into())])),
        None => {}
    }
    if let Some(Ok(s)) = &app.dash.sys {
        sections.extend(s.sections(id));
    }
    let title = detail_title(app, &format!("{} — Nix module, live settings, units", id.label()));
    detail(f, det, &title, section_lines(&sections, det.width), app.conf.scroll);
}

fn draw_help(f: &mut Frame, app: &App, gfx: &Gfx) {
    let area = centered(f.area(), 88, 40);
    f.render_widget(Clear, area);
    let mut lines: Vec<Line> = vec![
        Line::from("Global".bold()),
        Line::from("  1-5 views  Tab/] next  Shift-Tab/[ prev  n/e select  N/E scroll  r refresh  L layout  T flow  ? help  q quit"),
        Line::from("  T flow    arrtui's own topology, logs and traces; arrows/h n e i select, Enter trace, Esc/q/T close"),
        Line::from(format!(
            "  layout: {:?}{} (auto: small below {} columns)",
            app.profile,
            if app.pin.is_some() { " pinned" } else { "" },
            app.cfg.layout.small_below
        )),
        Line::default(),
    ];
    for t in Tab::ALL {
        lines.push(Line::from(format!("{} {}", Tab::ALL.iter().position(|x| *x == t).unwrap_or(0) + 1, t.title()).bold()));
        if t == Tab::Media {
            for l in [
                "  library   Enter/i drill down  a add  m monitor  s search  I releases (Radarr)  x delete file (Radarr)  t service  / filter",
                "  seasons   Enter/i episodes  m monitor season + its episodes  s season search  I season releases",
                "  episodes  m monitor  s search  I releases  x delete file",
                "  albums    Enter/i tracks  m monitor  s search  I releases      tracks  x delete file",
                "  releases  g grab (confirm)  r query again      Esc/h goes up one level",
                "  marks     Space mark + down  v mark from last Space to cursor  V all/none  Esc clears marks first",
                "            m s x then act on every visible marked row; Enter, I and g use the cursor row",
            ] {
                lines.push(Line::from(l));
            }
        } else {
            lines.push(Line::from(format!("  {}", hints(app, t))));
        }
    }
    lines.push(Line::default());
    lines.push(Line::from("Graphics".bold()));
    for (k, v) in &gfx.facts {
        lines.push(Line::from(format!("  {k}: {v}")));
    }
    lines.push(Line::default());
    lines.push(Line::from("Files".bold()));
    lines.push(Line::from(format!("  arrtui log:  {}/arrtui.<UTC date>.jsonl", app.log_dir.display())));
    lines.push(Line::from(format!("  rebuild log: {}/rebuild-<time>-<trace>.log", app.log_dir.display())));
    lines.push(Line::from(format!("  nix module:  {}", app.cfg.module_path().display())));
    lines.push(Line::from(format!("  settings:    {}", crate::config::Config::path().display())));
    lines.push(Line::from(format!("  api key:     {}", app.cfg.api_key_file.display())));
    lines.push(Line::default());
    lines.push(Line::from("any key closes".fg(p::muted())));
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }).block(focused_block("Help")), area);
}
