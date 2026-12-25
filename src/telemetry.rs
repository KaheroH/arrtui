//! Logging setup: JSON lines to a daily rolling file, never stdout (the TUI owns the terminal).
//!
//! Every user action runs inside an `action` span that carries a `trace_id`. The same ID is
//! stored in a task-local so HTTP requests (`X-Trace-Id`) and child processes (`ARRTUI_TRACE_ID`)
//! carry it across process boundaries.

use std::{
    fmt::Write as _,
    future::Future,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use chrono::{DateTime, Local};
use color_eyre::eyre::{Context as _, Result};
use tracing::{
    field::{Field, Visit},
    Event, Instrument, Level, Subscriber,
};
use tracing_appender::{
    non_blocking::WorkerGuard,
    rolling::{RollingFileAppender, Rotation},
};
use tracing_subscriber::{
    layer::Context, prelude::*, registry::LookupSpan, EnvFilter, Layer,
};

tokio::task_local! {
    static TRACE_ID: String;
}

/// The trace ID of the action the current task belongs to, if any.
pub fn current_trace_id() -> Option<String> {
    TRACE_ID.try_with(|t| t.clone()).ok()
}

pub fn new_trace_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..16].to_string()
}

/// Run `fut` with `trace_id` set, so its HTTP requests carry it (`X-Trace-Id`). `arrtui act`
/// uses this to continue the trace the tend dispatcher passed in.
pub async fn with_trace<F: Future>(trace_id: String, fut: F) -> F::Output {
    TRACE_ID.scope(trace_id, fut).await
}

/// Run `fut` as one user action: a fresh trace ID, an `action` span, and the task-local set.
pub fn spawn_action<F>(action: &'static str, fut: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    let trace_id = new_trace_id();
    let span = tracing::info_span!("action", action, trace_id = %trace_id);
    span.in_scope(|| tracing::debug!("action started"));
    tokio::spawn(TRACE_ID.scope(trace_id, fut.instrument(span)));
}

/// The last WARN or ERROR arrtui itself emitted, shown in the status bar.
#[derive(Clone, Debug)]
pub struct StatusLine {
    pub level: Level,
    pub at: DateTime<Local>,
    pub text: String,
}

#[derive(Clone, Default)]
pub struct StatusSink(Arc<Mutex<Option<StatusLine>>>);

impl StatusSink {
    pub fn get(&self) -> Option<StatusLine> {
        self.0.lock().ok().and_then(|g| g.clone())
    }
}

struct StatusLayer {
    sink: StatusSink,
}

#[derive(Default)]
struct FlatVisitor {
    message: String,
    fields: String,
}

impl Visit for FlatVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.message, "{value:?}");
        } else {
            let _ = write!(self.fields, " {}={value:?}", field.name());
        }
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message.push_str(value);
        } else {
            let _ = write!(self.fields, " {}={value}", field.name());
        }
    }
}

impl<S> Layer<S> for StatusLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let meta = event.metadata();
        // Level ordering in tracing: ERROR < WARN < INFO < DEBUG < TRACE.
        if *meta.level() > Level::WARN || !meta.target().starts_with("arrtui") {
            return;
        }
        let mut v = FlatVisitor::default();
        event.record(&mut v);
        if let Ok(mut g) = self.sink.0.lock() {
            *g = Some(StatusLine {
                level: *meta.level(),
                at: Local::now(),
                text: format!("{}{}", v.message, v.fields),
            });
        }
    }
}

pub fn log_dir() -> PathBuf {
    dirs::state_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("arrtui")
}

pub struct Telemetry {
    pub _guard: WorkerGuard,
    /// In-memory topology and records for the flow view (`T`).
    pub flow: flowmap::Flow,
    pub status: StatusSink,
    pub dir: PathBuf,
}

/// Filter comes from `ARRTUI_LOG` (EnvFilter syntax), default `info,arrtui=debug`.
pub fn init() -> Result<Telemetry> {
    init_with("arrtui")
}

/// `prefix` names the log file, so `arrtui act` runs from the tend dispatcher (`arrtui-act`)
/// never interleave lines with an open TUI's.
pub fn init_with(prefix: &str) -> Result<Telemetry> {
    let dir = log_dir().join("logs");
    std::fs::create_dir_all(&dir).wrap_err_with(|| format!("creating log dir {}", dir.display()))?;
    let appender = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix(prefix)
        .filename_suffix("jsonl")
        .max_log_files(14)
        .build(&dir)
        .wrap_err("building rolling file appender")?;
    let (writer, guard) = tracing_appender::non_blocking(appender);

    let filter = EnvFilter::try_from_env("ARRTUI_LOG")
        .unwrap_or_else(|_| EnvFilter::new("info,arrtui=debug"));
    // Same directives as the file layer, so the flow view shows exactly what the log file has.
    let flow_filter = EnvFilter::try_from_env("ARRTUI_LOG")
        .unwrap_or_else(|_| EnvFilter::new("info,arrtui=debug"));
    let (flow_layer, flow) = flowmap::layer(&topology());
    let status = StatusSink::default();

    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .json()
                .with_current_span(true)
                .with_span_list(true)
                .with_writer(writer)
                .with_filter(filter),
        )
        .with(StatusLayer { sink: status.clone() })
        .with(flow_layer.with_filter(flow_filter))
        .with(tracing_error::ErrorLayer::default())
        .init();

    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!(panic = %info, trace_id = ?current_trace_id(), "panic");
        prev(info);
    }));

    tracing::info!(log_dir = %dir.display(), version = env!("CARGO_PKG_VERSION"), "telemetry initialised");
    tracing::debug!(capacity = flowmap::DEFAULT_CAPACITY, "flow layer installed with the file layer's filter");
    Ok(Telemetry { _guard: guard, flow, status, dir })
}

/// arrtui's components, left to right in the direction data flows: the UI starts actions, host
/// collectors and API clients run them, API clients go through the shared HTTP helper, and every
/// span with a `peer` field (services, journald, systemctl, git, poster CDN) lands in Services.
/// `arrtui` alone catches the binary root (main.rs) and any module not listed.
pub fn topology() -> flowmap::Topology {
    flowmap::Topology::new("arrtui")
        .column("UI")
        .node("ui", "UI loop", &["arrtui::app", "arrtui::ui", "arrtui::gfx"])
        .node("actions", "actions", &["arrtui::telemetry"])
        .node("act", "tend act", &["arrtui::act"])
        .node("main", "main", &["arrtui"])
        .column("Host")
        .node("systemd", "systemd", &["arrtui::systemd"])
        .node("logs", "journal logs", &["arrtui::logs"])
        .node("metrics", "metrics", &["arrtui::metrics"])
        .node("nixcfg", "nix config", &["arrtui::nixcfg", "arrtui::config"])
        // Loads ~/.config/theme/palette.toml and reloads it on change; its spans carry
        // peer = "theme_file", which lands in Services.
        .node("palette", "theme", &["palette"])
        .column("Clients")
        .node("arr", "*arr API", &["arrtui::api::arr"])
        .node("sab", "SABnzbd API", &["arrtui::api::sab"])
        .node("jellyfin-api", "Jellyfin API", &["arrtui::api::jellyfin"])
        .node("seerr-api", "Seerr API", &["arrtui::api::seerr"])
        .node("live", "SignalR live", &["arrtui::api::live"])
        .column("HTTP")
        .node("http", "HTTP", &["arrtui::api"])
        .externals("Services")
}

#[cfg(test)]
mod flow_tests {
    use ratatui::{backend::TestBackend, Terminal};
    use tracing_subscriber::prelude::*;

    /// Spans on arrtui's real targets land on the declared nodes, peers create Services nodes,
    /// and the view renders them. Prints the screen for eyeballing with `--nocapture`.
    #[test]
    fn topology_places_real_targets() {
        let (layer, flow) = flowmap::layer(&super::topology());
        let sub = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(sub, || {
            let action = tracing::info_span!(target: "arrtui::telemetry", "action", action = "refresh_queue", trace_id = "0123456789abcdef");
            let _a = action.enter();
            tracing::info!(target: "arrtui::app", tab = "Activity", "refresh requested");
            let call = tracing::info_span!(target: "arrtui::api::sab", "queue");
            let _c = call.enter();
            let http = tracing::info_span!(target: "arrtui::api", "http", service = "sabnzbd", peer = "sabnzbd", method = "GET", path = "/api");
            let _h = http.enter();
            tracing::warn!(target: "arrtui::api", status = 503, "HTTP 503 from sabnzbd");
            drop(_h);
            drop(_c);
            let sys = tracing::debug_span!(target: "arrtui::systemd", "run", peer = "systemctl");
            let _s = sys.enter();
            tracing::debug!(target: "arrtui::systemd", units = 9, "systemctl show parsed");
        });
        let mut view = flowmap::FlowView::new(flow.clone());
        let mut term = Terminal::new(TestBackend::new(150, 44)).unwrap();
        term.draw(|f| view.render(f, f.area())).unwrap();
        let buf = term.backend().buffer();
        let screen: String = (0..buf.area.height)
            .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect::<String>() + "\n")
            .collect();
        println!("{screen}");
        for want in ["UI loop", "SABnzbd API", "HTTP", "sabnzbd", "systemctl", "Services"] {
            assert!(screen.contains(want), "missing {want}");
        }
        let (_, warn, _) = flow.health_counts();
        assert_eq!(warn, 1, "the HTTP node has one warning");
    }
}
