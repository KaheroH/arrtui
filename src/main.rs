//! arrtui: terminal UI for the nixflix media stack (the *arr apps, SABnzbd, Jellyfin, Seerr).

mod act;
mod api;
mod app;
mod bench;
mod config;
mod demo;
mod gfx;
mod logs;
mod metrics;
mod model;
mod nixcfg;
mod services;
mod systemd;
mod telemetry;
mod ui;

use std::{io::Write as _, sync::Arc, time::Duration};

use color_eyre::eyre::{Context as _, Result};
use crossterm::{
    event::EventStream,
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use futures::StreamExt;
use ratatui::DefaultTerminal;

use crate::{
    app::App,
    nixcfg::External,
    telemetry::{new_trace_id, Telemetry},
};

const USAGE: &str = "usage: arrtui [--layout auto|small|large] [--graphics auto|kitty|halfblocks|off] [demo-graphics [--image PATH]] [bench-graphics [--iterations N] [--image PATH]]
       arrtui act request|status film|series|anime|album|artist [--dry-run]   (task JSON on stdin; for tend)";

struct Cli {
    layout: Option<config::LayoutMode>,
    graphics: Option<config::GraphicsMode>,
    demo: bool,
    bench: bool,
    iterations: usize,
    image: Option<std::path::PathBuf>,
}

fn parse_cli() -> std::result::Result<Cli, String> {
    let mut cli = Cli { layout: None, graphics: None, demo: false, bench: false, iterations: 30, image: None };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--layout" => cli.layout = Some(args.next().ok_or("--layout needs a value")?.parse()?),
            "--graphics" => cli.graphics = Some(args.next().ok_or("--graphics needs a value")?.parse()?),
            "--image" => cli.image = Some(args.next().ok_or("--image needs a path")?.into()),
            "demo-graphics" => cli.demo = true,
            "bench-graphics" => cli.bench = true,
            "--iterations" => {
                cli.iterations = args.next().ok_or("--iterations needs a number")?.parse().map_err(|e| format!("--iterations: {e}"))?
            }
            "-h" | "--help" => return Err(USAGE.into()),
            o => return Err(format!("unknown argument {o:?}\n{USAGE}")),
        }
    }
    Ok(cli)
}

#[tokio::main]
async fn main() -> Result<()> {
    // `arrtui act …` is headless: no terminal, its own log file, and one outcome on stdout.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("act") {
        color_eyre::install()?;
        let _tel = telemetry::init_with("arrtui-act")?;
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let cfg = config::Config::load()?;
        let clients = api::Clients::build(&cfg);
        let r = act::main(&args[1..], &clients).await;
        if let Err(e) = &r {
            tracing::error!(error = ?e, "arrtui act exited with error");
        }
        return r;
    }
    let cli = match parse_cli() {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("{msg}");
            std::process::exit(2);
        }
    };
    color_eyre::install()?;
    let Telemetry { _guard, flow, status, dir } = telemetry::init()?;
    // Live theme reload for every mode; palette logs why if it cannot watch, and the theme
    // stays as loaded.
    let _theme_watch = palette::watch().ok();
    // reqwest is built without a default TLS provider. ring keeps the build free of cmake
    // (aws-lc-rs needs it); rustls deprecates ring only for lacking post-quantum key exchange,
    // and TLS is used solely to download public poster images.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    if provider.install_default().is_err() {
        tracing::warn!("a rustls crypto provider was already installed");
    }
    let mut cfg = config::Config::load()?;
    if let Some(l) = cli.layout {
        tracing::info!(layout = ?l, "layout from --layout, overriding config");
        cfg.layout.mode = l;
    }
    if let Some(g) = cli.graphics {
        tracing::info!(graphics = ?g, "graphics from --graphics, overriding config");
        cfg.graphics.mode = g;
    }
    let cfg = Arc::new(cfg);

    if cli.bench {
        // Own terminal setup: the bench queries the terminal itself and counts written bytes.
        let _ = ratatui::init();
        let r = bench::run(cli.iterations, cli.image, &dir);
        ratatui::restore();
        match r {
            Ok(report) => print!("{report}"),
            Err(e) => return Err(e),
        }
        return Ok(());
    }
    let mut terminal = ratatui::init();
    // The capability query reads replies from stdin, so it runs before the event reader exists.
    let gfx = gfx::Gfx::detect(&cfg.graphics);
    if cli.demo {
        let r = demo::run(&mut terminal, gfx, cli.image).await;
        ratatui::restore();
        return r;
    }
    let clients = Arc::new(api::Clients::build(&cfg));
    let result = run(&mut terminal, cfg, clients, status, dir, gfx, flow).await;
    ratatui::restore();
    if let Err(e) = &result {
        tracing::error!(error = ?e, "arrtui exited with error");
    } else {
        tracing::info!("arrtui exited");
    }
    result
}

async fn run(
    terminal: &mut DefaultTerminal,
    cfg: Arc<config::Config>,
    clients: Arc<api::Clients>,
    status: telemetry::StatusSink,
    log_dir: std::path::PathBuf,
    gfx: gfx::Gfx,
    flow: flowmap::Flow,
) -> Result<()> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(cfg, clients, tx, status, log_dir, gfx, flow);
    app.start();
    let mut events = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_secs(1));

    loop {
        terminal.draw(|f| ui::draw(f, &mut app)).wrap_err("drawing frame")?;
        if let Some(d) = app.gfx.take_deletes() {
            // Frees images evicted from the cache in kitty too; they are already off screen.
            terminal.backend_mut().write_all(d.as_bytes()).wrap_err("writing kitty deletes")?;
            terminal.backend_mut().flush().wrap_err("flushing kitty deletes")?;
        }
        tokio::select! {
            ev = events.next() => match ev {
                Some(Ok(ev)) => app.on_event(ev),
                Some(Err(e)) => {
                    tracing::error!(error = %e, "terminal event stream error");
                    return Err(e).wrap_err("reading terminal events");
                }
                None => break,
            },
            Some(msg) = rx.recv() => {
                app.on_msg(msg);
                while let Ok(m) = rx.try_recv() {
                    app.on_msg(m);
                }
            }
            _ = tick.tick() => app.on_tick(),
        }
        if let Some(ext) = app.external.take() {
            // The event reader must stop before the child gets the terminal, or it steals keys.
            drop(events);
            let outcome = suspend_and_run(terminal, &ext, &app.log_dir).await;
            events = EventStream::new();
            app.after_external(&ext, outcome);
        }
        if app.quit {
            break;
        }
    }
    Ok(())
}

/// Leave the TUI, run `ext` attached to the real terminal, come back.
#[tracing::instrument(skip(terminal, log_dir), fields(trace_id = tracing::field::Empty, external = %ext.describe()))]
async fn suspend_and_run(terminal: &mut DefaultTerminal, ext: &External, log_dir: &std::path::Path) -> Result<String, String> {
    let trace_id = new_trace_id();
    tracing::Span::current().record("trace_id", trace_id.as_str());
    let _ = disable_raw_mode();
    let _ = execute!(std::io::stdout(), LeaveAlternateScreen);
    let started = std::time::Instant::now();

    let outcome = match ext {
        External::Edit { file, line } => {
            let editor = std::env::var("VISUAL").or_else(|_| std::env::var("EDITOR")).unwrap_or_else(|_| "nano".into());
            tracing::info!(%editor, file = %file.display(), ?line, "editor chosen from $VISUAL/$EDITOR (fallback nano)");
            let mut cmd = tokio::process::Command::new(&editor);
            if let Some(l) = line {
                cmd.arg(format!("+{l}"));
            }
            cmd.arg(file).env("ARRTUI_TRACE_ID", &trace_id);
            match cmd.status().await {
                Ok(s) if s.success() => Ok(format!("{editor} exited 0; diff shown (d to toggle)")),
                Ok(s) => Err(format!("{editor} exited {s}")),
                Err(e) => Err(format!("spawning {editor}: {e}")),
            }
        }
        External::Rebuild { flake_dir, host, action } => {
            let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
            let log = log_dir.join(format!("rebuild-{stamp}-{trace_id}.log"));
            let target = format!("{}#{}", flake_dir.display(), host);
            // `build` needs no root; `switch` goes through sudo so it can prompt on this tty.
            let rebuild = if *action == "switch" { "sudo nixos-rebuild" } else { "nixos-rebuild" };
            let script = format!(
                "set -o pipefail; echo '$ {rebuild} {action} --flake {target}'; {rebuild} {action} --flake '{target}' 2>&1 | tee '{}'",
                log.display()
            );
            tracing::info!(action, %target, log = %log.display(), "rebuild starting");
            let status = tokio::process::Command::new("bash")
                .arg("-c")
                .arg(&script)
                .env("ARRTUI_TRACE_ID", &trace_id)
                .status()
                .await;
            let elapsed = started.elapsed().as_secs();
            let res = match status {
                Ok(s) if s.success() => Ok(format!("nixos-rebuild {action}: exit 0 in {elapsed}s; log {}", log.display())),
                Ok(s) => Err(format!("nixos-rebuild {action}: {s} after {elapsed}s; log {}", log.display())),
                Err(e) => Err(format!("spawning bash for nixos-rebuild: {e}")),
            };
            println!("\n{}\nPress Enter to return to arrtui.", match &res { Ok(s) | Err(s) => s });
            let _ = std::io::stdout().flush();
            let mut buf = String::new();
            let _ = std::io::stdin().read_line(&mut buf);
            res
        }
    };

    match &outcome {
        Ok(s) => tracing::info!(elapsed_ms = started.elapsed().as_millis() as u64, result = %s, "external command finished"),
        Err(s) => tracing::warn!(elapsed_ms = started.elapsed().as_millis() as u64, result = %s, "external command failed"),
    }
    let _ = execute!(std::io::stdout(), EnterAlternateScreen, Clear(ClearType::All));
    let _ = enable_raw_mode();
    // Not `terminal.clear()`: it queries the cursor position over stdin first, which can fail
    // right after the event reader was dropped, and then returns before resetting its buffer.
    // A blank frame makes ratatui's previous buffer match the cleared screen instead.
    if let Err(e) = terminal.draw(|f| f.render_widget(ratatui::widgets::Clear, f.area())) {
        tracing::warn!(error = %e, "blank frame after resume failed; screen may show stale cells until resize");
    }
    outcome
}
