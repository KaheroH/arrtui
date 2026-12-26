//! Application state and input handling. Rendering lives in `ui.rs`; slow work runs in
//! spawned actions that report back through `Msg`.

use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use chrono::{DateTime, Local};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use image::DynamicImage;
use ratatui::widgets::TableState;
use tokio::sync::mpsc::UnboundedSender;

use crate::{
    api::{live, Clients},
    config::{Config, LayoutMode},
    gfx::Gfx,
    logs::{Level, Record, Store},
    model::{
        AddOptions, AddTarget, Album, FileTarget, LibItem, LookupItem, MonitorTarget, PosterSrc, QueueRow, Release,
        ReleaseTarget, SearchTarget, Section, SeriesDetail, Summary, Track,
    },
    nixcfg::{self, External},
    services::{ApiKind, ServiceId},
    systemd::{self, Snapshot},
    telemetry::{spawn_action, StatusSink},
};

pub enum Msg {
    Systemd(Result<Snapshot, String>),
    Summary(ServiceId, Result<Summary, String>),
    Lookup(u64, Result<Vec<LookupItem>, String>),
    AddOptions(Result<AddOptions, String>),
    Added(Result<String, String>),
    Done(Result<String, String>),
    Library(ServiceId, Result<Vec<LibItem>, String>),
    Queue(Vec<QueueRow>, Vec<String>),
    SabHistory(Result<Vec<QueueRow>, String>),
    ConfigLive(ServiceId, Result<Vec<Section>, String>),
    Diff(Result<Vec<String>, String>),
    LogBatch(Vec<Record>),
    LogSourceEnded(String),
    Poster(String, Result<Arc<DynamicImage>, String>),
    SabSpeed(f64),
    SeriesDetail(ServiceId, i64, Result<SeriesDetail, String>),
    Albums(ServiceId, i64, Result<Vec<Album>, String>),
    Tracks(ServiceId, i64, Result<Vec<Track>, String>),
    Releases(u64, Result<Vec<Release>, String>),
    /// A monitor toggle, search, grab or delete finished; the Media data it touched is reloaded.
    Changed(Result<String, String>),
    Metrics(Result<crate::metrics::Sample, String>),
    Counters(ServiceId, Result<crate::metrics::Counters, String>),
    /// A SignalR push event from a library service.
    Live(ServiceId, live::Event),
    LiveState(ServiceId, live::State),
    /// One library service's queue, for the Media queue strip.
    MediaQueue(ServiceId, Result<Vec<QueueRow>, String>),
}

/// Push events arrive in bursts (one `trackfile`, `track` and `album` per imported file), so
/// they are collected for `LIVE_DEBOUNCE` and turned into one refetch per kind.
pub const LIVE_DEBOUNCE: Duration = Duration::from_millis(750);
/// Without a live connection, the shown service's queue and library are polled this often.
pub const POLL_QUEUE: Duration = Duration::from_secs(5);
pub const POLL_LIBRARY: Duration = Duration::from_secs(30);

/// Refetches owed to one service, from push events since `due - LIVE_DEBOUNCE`.
#[derive(Debug)]
pub struct Pending {
    pub due: Instant,
    pub queue: bool,
    pub library: bool,
    /// Items whose drill-down data (albums, tracks, episodes, files) changed.
    pub items: BTreeSet<i64>,
    /// Children events that named no item.
    pub children_unknown: bool,
    pub events: u32,
}

/// Charts take new data at most this often. Every change is a new image (re-encoded, and over
/// SSH re-sent: up to 72 KB zlib for a chart strip at 15×31 px cells), and the current-minute bucket
/// changes with every log line.
pub const CHART_REFRESH: std::time::Duration = std::time::Duration::from_secs(15);

type Rates = (Vec<f64>, Vec<f64>);

/// The data each chart currently shows, and when it was taken.
#[derive(Default)]
pub struct ChartSnaps {
    logs: HashMap<Option<ServiceId>, (Instant, DateTime<Local>, Rates)>,
    by_service: Option<(Instant, DateTime<Local>, HashMap<ServiceId, Rates>)>,
    sab: Option<(Instant, DateTime<Local>, Vec<f64>)>,
    metrics: Option<(Instant, DateTime<Local>, crate::metrics::AllSeries)>,
}

/// Whether a snapshot gets replaced: when older than `CHART_REFRESH`, or when it holds nothing
/// to draw yet (start-up, before the log history or the second speed sample arrived).
fn stale(taken: Option<Instant>, empty: bool, live_empty: bool) -> Option<&'static str> {
    match taken {
        None => Some("no snapshot yet"),
        Some(t) if t.elapsed() >= CHART_REFRESH => Some("older than CHART_REFRESH"),
        Some(_) if empty && !live_empty => Some("snapshot empty, live data present"),
        _ => None,
    }
}

/// Decoded posters kept in memory (≤ 300×450 RGBA each, ≤ 540 KB): 32 is ≤ 17 MB.
const POSTERS_KEPT: usize = 32;

type BytesFuture = std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<u8>, String>> + Send>>;

/// The two screen configurations. `Small` shows one pane at a time (list, then Enter for the
/// detail); `Large` shows list and detail together with every column.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Profile {
    Small,
    Large,
}

#[derive(Clone)]
pub enum PosterState {
    Loading,
    Ready(Arc<DynamicImage>),
    Failed(String),
}

/// The five views. Media holds the library, adding and the season/episode/album drill-down;
/// Activity holds the download queue and SABnzbd history.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tab {
    Status,
    Media,
    Activity,
    Logs,
    Config,
}

impl Tab {
    pub const ALL: [Tab; 5] = [Tab::Status, Tab::Media, Tab::Activity, Tab::Logs, Tab::Config];
    pub fn title(self) -> &'static str {
        match self {
            Tab::Status => "Status",
            Tab::Media => "Media",
            Tab::Activity => "Activity",
            Tab::Logs => "Logs",
            Tab::Config => "Config",
        }
    }
    fn index(self) -> usize {
        Tab::ALL.iter().position(|t| *t == self).unwrap_or(0)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Input {
    SearchQuery,
    LibraryFilter,
    LogFilter,
}

#[derive(Clone, Debug)]
pub enum Confirmed {
    Search(ServiceId, SearchTarget),
    Grab(ServiceId, Box<Release>),
    DeleteFile(ServiceId, FileTarget),
    Rebuild(&'static str),
    SabPause(bool),
    JellyfinScan,
}

pub struct AddForm {
    pub target: AddTarget,
    pub item: LookupItem,
    pub opts: Option<Result<AddOptions, String>>,
    pub field: usize,
    pub profile: usize,
    pub metadata: usize,
    pub root: usize,
    pub monitor: usize,
    pub new_items: usize,
    pub search: bool,
    pub submitting: bool,
    pub result: Option<Result<String, String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    Profile,
    Metadata,
    Root,
    Monitor,
    NewItems,
    Search,
    Submit,
}

impl AddForm {
    /// The form's rows for its target: Lidarr adds a metadata profile and `monitorNewItems`.
    pub fn fields(&self) -> &'static [Field] {
        use Field::*;
        match self.target {
            AddTarget::Artist => &[Profile, Metadata, Root, Monitor, NewItems, Search, Submit],
            _ => &[Profile, Root, Monitor, Search, Submit],
        }
    }

    pub fn current(&self) -> Field {
        self.fields()[self.field.min(self.fields().len() - 1)]
    }
}

pub enum Modal {
    Help,
    Confirm { text: String, action: Confirmed },
    Add(Box<AddForm>),
}

#[derive(Default)]
pub struct Dash {
    pub sys: Option<Result<Snapshot, String>>,
    pub summaries: HashMap<ServiceId, Result<Summary, String>>,
    pub table: TableState,
    pub scroll: u16,
    pub last: Option<Instant>,
    /// The detail shows the host (the parent of every service) instead of the selected service.
    pub host: bool,
}

pub struct SearchState {
    pub target: AddTarget,
    pub query: String,
    pub results: Option<Result<Vec<LookupItem>, String>>,
    pub table: TableState,
    pub loading: bool,
    pub req: u64,
    pub scroll: u16,
}

/// One step of the Media drill-down below the library list.
pub enum Depth {
    Seasons { item: LibItem, table: TableState },
    Episodes { item: LibItem, season: i64, table: TableState },
    Albums { item: LibItem, table: TableState },
    Tracks { item: LibItem, album: Album, table: TableState },
    /// Interactive search results for `label` (an episode, season, movie or album).
    Releases { label: String, target: ReleaseTarget, data: Option<Result<Vec<Release>, String>>, req: u64, table: TableState },
}

impl Depth {
    pub fn table(&mut self) -> &mut TableState {
        match self {
            Depth::Seasons { table, .. }
            | Depth::Episodes { table, .. }
            | Depth::Albums { table, .. }
            | Depth::Tracks { table, .. }
            | Depth::Releases { table, .. } => table,
        }
    }
}

#[derive(Default)]
pub struct LibState {
    pub idx: usize,
    pub data: HashMap<ServiceId, Result<Vec<LibItem>, String>>,
    pub filter: String,
    pub table: TableState,
    pub loading: bool,
    /// Search-to-add replaces the library list (uses `App::search`).
    pub adding: bool,
    pub stack: Vec<Depth>,
    pub series: HashMap<(ServiceId, i64), Result<SeriesDetail, String>>,
    pub albums: HashMap<(ServiceId, i64), Result<Vec<Album>, String>>,
    pub tracks: HashMap<(ServiceId, i64), Result<Vec<Track>, String>>,
    pub rel_req: u64,
    pub scroll: u16,
    /// Marked row ids per drill-down depth (index 0 = the library list). Ids, not row numbers,
    /// so marks survive reloads and filters.
    pub marks: Vec<BTreeSet<i64>>,
    /// Row index of the last Space, where `v` starts its range.
    pub anchor: Option<usize>,
    /// Per-service queue for the strip under the list, and when it was fetched.
    pub queue: HashMap<ServiceId, Result<Vec<QueueRow>, String>>,
    pub queue_at: HashMap<ServiceId, Instant>,
    pub library_at: HashMap<ServiceId, Instant>,
    /// SignalR connection state per service; absent = never started (no API key).
    pub live: HashMap<ServiceId, live::State>,
    /// Services whose cached library changed while not shown; reloaded when shown.
    pub stale: HashSet<ServiceId>,
    pub pending: HashMap<ServiceId, Pending>,
    /// Small layout: the queue strip replaces the list (`w`).
    pub show_queue: bool,
}

#[derive(Default)]
pub struct QueueState {
    pub rows: Vec<QueueRow>,
    pub errors: Vec<String>,
    pub history: Option<Result<Vec<QueueRow>, String>>,
    pub show_history: bool,
    pub table: TableState,
    pub last: Option<Instant>,
    pub loading: bool,
    pub scroll: u16,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum GroupSort {
    LastSeen,
    Count,
}

pub struct LogState {
    pub store: Store,
    pub grouped: bool,
    pub service: Option<ServiceId>,
    pub min_level: Level,
    pub filter: String,
    pub follow: bool,
    pub sort: GroupSort,
    pub selected: usize,
    pub scroll: u16,
}

#[derive(Default)]
pub struct ConfState {
    pub idx: usize,
    pub live: HashMap<ServiceId, Result<Vec<Section>, String>>,
    pub module: HashMap<ServiceId, Section>,
    pub loading: bool,
    pub scroll: u16,
    pub diff: Option<Result<Vec<String>, String>>,
    pub show_diff: bool,
    pub last_rebuild: Option<String>,
}

pub struct App {
    pub cfg: Arc<Config>,
    pub clients: Arc<Clients>,
    tx: UnboundedSender<Msg>,
    pub status: StatusSink,
    pub log_dir: PathBuf,
    pub tab: Tab,
    pub quit: bool,
    pub flash: Option<(String, bool, Instant)>,
    pub modal: Option<Modal>,
    pub input: Option<Input>,
    pub external: Option<External>,
    pub dash: Dash,
    pub search: SearchState,
    pub lib: LibState,
    pub queue: QueueState,
    pub logs: LogState,
    pub conf: ConfState,
    pub gfx: Gfx,
    /// Set by the renderer every frame from the pin or the terminal width.
    pub profile: Profile,
    /// `Some` when `--layout`, config or the `L` key fixed the profile.
    pub pin: Option<Profile>,
    /// Small profile: the detail pane is open full-screen.
    pub detail: bool,
    pub posters: HashMap<String, PosterState>,
    /// Ready/failed poster keys, oldest first; bounds `posters` to `POSTERS_KEPT`.
    poster_order: VecDeque<String>,
    /// Whether images can be drawn at all (copied from `gfx` at start-up).
    pub images: bool,
    /// SABnzbd speed samples (KB/s), one per 5 s, last hour.
    pub sab_speed: VecDeque<(DateTime<Local>, f64)>,
    pub charts: ChartSnaps,
    pub metrics: crate::metrics::Metrics,
    /// Topology and trace view of arrtui's own telemetry. Full-screen while `flow_open`.
    pub flow: flowmap::FlowView,
    pub flow_open: bool,
}

/// Move a selection by `delta` within `len` items, clamped.
pub fn step(cur: usize, len: usize, delta: isize) -> usize {
    if len == 0 {
        return 0;
    }
    (cur as isize + delta).clamp(0, len as isize - 1) as usize
}

fn sel(t: &mut TableState, len: usize, delta: isize) {
    let cur = t.selected().unwrap_or(0);
    t.select(if len == 0 { None } else { Some(step(cur, len, delta)) });
}

fn scroll(s: &mut u16, delta: i32) {
    *s = (*s as i32 + delta).max(0) as u16;
}

impl App {
    pub fn new(
        cfg: Arc<Config>,
        clients: Arc<Clients>,
        tx: UnboundedSender<Msg>,
        status: StatusSink,
        log_dir: PathBuf,
        gfx: Gfx,
        flow: flowmap::Flow,
    ) -> Self {
        let mut dash = Dash::default();
        dash.table.select(Some(0));
        let pin = match cfg.layout.mode {
            LayoutMode::Auto => None,
            LayoutMode::Small => Some(Profile::Small),
            LayoutMode::Large => Some(Profile::Large),
        };
        Self {
            images: gfx.images(),
            gfx,
            profile: pin.unwrap_or(Profile::Large),
            pin,
            detail: false,
            posters: HashMap::new(),
            poster_order: VecDeque::new(),
            sab_speed: VecDeque::new(),
            charts: ChartSnaps::default(),
            metrics: Default::default(),
            flow: flowmap::FlowView::new(flow),
            flow_open: false,
            logs: LogState {
                store: Store::new(20_000),
                grouped: true,
                service: None,
                min_level: Level::Info,
                filter: String::new(),
                follow: true,
                sort: GroupSort::LastSeen,
                selected: 0,
                scroll: 0,
            },
            cfg,
            clients,
            tx,
            status,
            log_dir,
            tab: Tab::Status,
            quit: false,
            flash: None,
            modal: None,
            input: None,
            external: None,
            dash,
            search: SearchState {
                target: AddTarget::Series,
                query: String::new(),
                results: None,
                table: TableState::default(),
                loading: false,
                req: 0,
                scroll: 0,
            },
            lib: LibState::default(),
            queue: QueueState::default(),
            conf: ConfState::default(),
        }
    }

    pub fn start(&mut self) {
        let lines = self.cfg.log_history_lines;
        let tx = self.tx.clone();
        let mains = ServiceId::ALL.iter().map(|s| s.unit()).collect();
        spawn_action("log_stream_main", async move { crate::logs::stream("services", mains, lines, tx).await });
        let tx = self.tx.clone();
        spawn_action("log_stream_setup", async move {
            match systemd::related_units().await {
                Ok(units) => crate::logs::stream("setup units", units, lines / 5, tx).await,
                Err(e) => {
                    let _ = tx.send(Msg::LogSourceEnded(format!("listing setup units: {e}")));
                }
            }
        });
        self.refresh_dashboard();
        self.start_speed_sampler();
        self.start_metrics_samplers();
        self.start_live();
    }

    /// One SignalR connection per library service (`api::live`).
    fn start_live(&mut self) {
        if let Some(e) = &self.clients.key_error {
            tracing::info!(reason = %e, "live updates not started: no API key; Media polls instead");
            return;
        }
        for id in ServiceId::LIBRARIES {
            let Some(c) = self.clients.arr.get(&id) else { continue };
            let (http, tx) = (c.http.clone(), self.tx.clone());
            self.lib.live.insert(id, live::State::Connecting);
            spawn_action("live_updates", async move { live::run(http, tx).await });
        }
    }

    /// Units and host every `SAMPLE_EVERY`, API counters every `COUNTERS_EVERY`.
    fn start_metrics_samplers(&mut self) {
        use crate::metrics::{COUNTERS_EVERY, SAMPLE_EVERY};
        let tx = self.tx.clone();
        let paths = self.cfg.disk_paths.clone();
        spawn_action("metrics_sampler", async move {
            let mut tick = tokio::time::interval(SAMPLE_EVERY);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                if tx.send(Msg::Metrics(crate::metrics::sample(&paths).await)).is_err() {
                    break;
                }
            }
        });
        if let Some(e) = &self.clients.key_error {
            tracing::info!(reason = %e, "API counters not sampled: no API key");
            return;
        }
        let tx = self.tx.clone();
        let clients = self.clients.clone();
        spawn_action("counters_sampler", async move {
            let mut tick = tokio::time::interval(COUNTERS_EVERY);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let mut jobs = Vec::new();
                for id in ServiceId::ALL {
                    let (c, tx) = (clients.clone(), tx.clone());
                    jobs.push(tokio::spawn(tracing::Instrument::in_current_span(async move {
                        let r = match id.api() {
                            ApiKind::Arr(_) => match c.arr.get(&id) {
                                Some(a) => a.counters().await,
                                None => return,
                            },
                            ApiKind::Sabnzbd => match &c.sab {
                                Some(s) => s.counters().await,
                                None => return,
                            },
                            ApiKind::Jellyfin => match &c.jellyfin {
                                Some(j) => j.counters().await,
                                None => return,
                            },
                            // Seerr's /request/count answers 403 to the API key; Recyclarr has no API.
                            ApiKind::Seerr | ApiKind::None => return,
                        };
                        let _ = tx.send(Msg::Counters(id, r.map_err(|e| e.to_string())));
                    })));
                }
                for j in jobs {
                    let _ = j.await;
                }
                if tx.is_closed() {
                    break;
                }
            }
        });
    }

    /// Rates from the last two samples only, for the live numbers in the table and host strip.
    pub fn metrics_live(&self) -> crate::metrics::AllSeries {
        let s = &self.metrics.samples;
        let last2: std::collections::VecDeque<_> = s.iter().skip(s.len().saturating_sub(2)).cloned().collect();
        crate::metrics::series(&last2)
    }

    /// Status-view metric charts, refreshed every `CHART_REFRESH`.
    pub fn chart_metrics(&mut self) -> (crate::metrics::AllSeries, DateTime<Local>) {
        let snap = self.charts.metrics.as_ref();
        let empty = snap.is_none_or(|s| s.2.host.cpu.is_empty());
        if let Some(reason) = stale(snap.map(|s| s.0), empty, self.metrics.samples.len() < 2) {
            tracing::debug!(chart = "metrics", samples = self.metrics.samples.len(), reason, "chart data replaced");
            self.charts.metrics = Some((Instant::now(), Local::now(), crate::metrics::series(&self.metrics.samples)));
        }
        let s = self.charts.metrics.as_ref().expect("set above");
        (s.2.clone(), s.1)
    }

    /// Profile for a terminal `width` columns wide: the pin, else `small_below`.
    pub fn resolve_profile(&mut self, width: u16) -> Profile {
        let p = self.pin.unwrap_or(if width < self.cfg.layout.small_below { Profile::Small } else { Profile::Large });
        if p != self.profile {
            tracing::info!(from = ?self.profile, to = ?p, width, small_below = self.cfg.layout.small_below, pinned = self.pin.is_some(), "layout profile changed");
            self.profile = p;
            if p == Profile::Large {
                self.detail = false;
            }
        }
        p
    }

    fn start_speed_sampler(&mut self) {
        let Some(sab) = self.clients.sab.clone() else { return };
        if let Some(e) = &self.clients.key_error {
            tracing::info!(reason = %e, "SABnzbd speed sampler not started: no API key");
            return;
        }
        let tx = self.tx.clone();
        spawn_action("sab_speed_sampler", async move {
            let mut tick = tokio::time::interval(Duration::from_secs(5));
            let mut failures = 0u32;
            loop {
                tick.tick().await;
                match sab.speed().await {
                    Ok(kb) => {
                        failures = 0;
                        if tx.send(Msg::SabSpeed(kb)).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        failures += 1;
                        if failures == 3 {
                            tracing::warn!(error = %e, "SABnzbd speed sampling failing (3 in a row); keeps retrying every 5 s");
                        }
                    }
                }
            }
        });
    }

    /// Poster for `src`, starting a fetch the first time it is asked for.
    pub fn poster(&mut self, src: &PosterSrc) -> Option<PosterState> {
        if !self.images || !self.cfg.graphics.posters {
            return None;
        }
        let key = src.key();
        if let Some(st) = self.posters.get(&key) {
            return Some(st.clone());
        }
        let fetcher: Option<BytesFuture> = match src {
            PosterSrc::Local(id, path) => self.clients.arr.get(id).cloned().map(|c| {
                let path = path.clone();
                Box::pin(async move { c.fetch(&path).await.map_err(|e| e.to_string()) }) as _
            }),
            PosterSrc::Remote(url) if self.cfg.graphics.remote_posters => {
                let client = self.clients.remote.clone();
                let url = url.clone();
                Some(Box::pin(async move { crate::api::fetch_remote(&client, &url).await }) as _)
            }
            PosterSrc::Remote(_) => None,
        };
        let fetcher = fetcher?;
        self.posters.insert(key.clone(), PosterState::Loading);
        let tx = self.tx.clone();
        spawn_action("fetch_poster", async move {
            let started = Instant::now();
            let res = match fetcher.await {
                Ok(bytes) => {
                    let n = bytes.len();
                    match tokio::task::spawn_blocking(move || image::load_from_memory(&bytes)).await {
                        Ok(Ok(img)) => {
                            let (w, h) = (img.width(), img.height());
                            // Keep at most 300×450 in memory; the terminal never needs more.
                            let img = if h > 450 { img.resize(300, 450, image::imageops::FilterType::Triangle) } else { img };
                            tracing::debug!(bytes = n, src_w = w, src_h = h, w = img.width(), h = img.height(), elapsed_ms = started.elapsed().as_millis() as u64, "poster decoded");
                            Ok(Arc::new(img))
                        }
                        Ok(Err(e)) => Err(format!("decoding {n} bytes: {e}")),
                        Err(e) => Err(format!("decode task: {e}")),
                    }
                }
                Err(e) => Err(e),
            };
            if let Err(e) = &res {
                tracing::warn!(error = %e, "poster unavailable");
            }
            let _ = tx.send(Msg::Poster(key, res));
        });
        Some(PosterState::Loading)
    }

    /// Records per minute for the last 60 minutes, oldest first: (all, WARN and above).
    pub fn log_rates(&self, keep: impl Fn(&Record) -> bool) -> (Vec<f64>, Vec<f64>) {
        let now = Local::now();
        let mut all = vec![0.0; 60];
        let mut warn = vec![0.0; 60];
        for r in self.logs.store.records.iter().rev() {
            let age = (now - r.ts).num_minutes();
            if age >= 60 {
                break;
            }
            if age < 0 || !keep(r) {
                continue;
            }
            let i = 59 - age as usize;
            all[i] += 1.0;
            if r.level >= Level::Warn {
                warn[i] += 1.0;
            }
        }
        (all, warn)
    }

    /// `log_rates` for every service in one pass.
    pub fn log_rates_by_service(&self) -> HashMap<ServiceId, (Vec<f64>, Vec<f64>)> {
        let now = Local::now();
        let mut out: HashMap<ServiceId, (Vec<f64>, Vec<f64>)> = HashMap::new();
        for r in self.logs.store.records.iter().rev() {
            let age = (now - r.ts).num_minutes();
            if age >= 60 {
                break;
            }
            if age < 0 {
                continue;
            }
            let e = out.entry(r.service).or_insert_with(|| (vec![0.0; 60], vec![0.0; 60]));
            let i = 59 - age as usize;
            e.0[i] += 1.0;
            if r.level >= Level::Warn {
                e.1[i] += 1.0;
            }
        }
        out
    }

    /// Logs-tab chart data for `svc` (None = all), refreshed every `CHART_REFRESH`.
    pub fn chart_log_rates(&mut self, svc: Option<ServiceId>) -> (Rates, DateTime<Local>) {
        let live = self.log_rates(|r| svc.is_none_or(|s| s == r.service));
        let snap = self.charts.logs.get(&svc);
        let empty = snap.is_none_or(|s| s.2 .0.iter().all(|v| *v == 0.0));
        if let Some(reason) = stale(snap.map(|s| s.0), empty, live.0.iter().all(|v| *v == 0.0)) {
            tracing::debug!(chart = "logs", service = ?svc, reason, "chart data replaced");
            self.charts.logs.insert(svc, (Instant::now(), Local::now(), live));
        }
        let s = &self.charts.logs[&svc];
        (s.2.clone(), s.1)
    }

    /// Status-tab sparkline data, refreshed every `CHART_REFRESH`.
    pub fn chart_rates_by_service(&mut self) -> (HashMap<ServiceId, Rates>, DateTime<Local>) {
        let snap = self.charts.by_service.as_ref();
        let empty = snap.is_none_or(|s| s.2.is_empty());
        if let Some(reason) = stale(snap.map(|s| s.0), empty, self.logs.store.records.is_empty()) {
            tracing::debug!(chart = "status sparklines", reason, "chart data replaced");
            self.charts.by_service = Some((Instant::now(), Local::now(), self.log_rates_by_service()));
        }
        let s = self.charts.by_service.as_ref().expect("set above");
        (s.2.clone(), s.1)
    }

    /// SABnzbd speed samples for the Queue chart, refreshed every `CHART_REFRESH`.
    pub fn chart_sab_speeds(&mut self) -> (Vec<f64>, DateTime<Local>) {
        let snap = self.charts.sab.as_ref();
        let empty = snap.is_none_or(|s| s.2.len() < 2);
        if let Some(reason) = stale(snap.map(|s| s.0), empty, self.sab_speed.len() < 2) {
            tracing::debug!(chart = "sab speed", samples = self.sab_speed.len(), reason, "chart data replaced");
            self.charts.sab = Some((Instant::now(), Local::now(), self.sab_speed.iter().map(|(_, v)| *v).collect()));
        }
        let s = self.charts.sab.as_ref().expect("set above");
        (s.2.clone(), s.1)
    }

    fn flash(&mut self, msg: impl Into<String>, error: bool) {
        self.flash = Some((msg.into(), error, Instant::now()));
    }

    // ---------- workers ----------

    fn refresh_dashboard(&mut self) {
        self.dash.last = Some(Instant::now());
        let tx = self.tx.clone();
        let clients = self.clients.clone();
        spawn_action("refresh_dashboard", async move {
            let _ = tx.send(Msg::Systemd(systemd::snapshot().await));
            let mut handles = Vec::new();
            for id in ServiceId::ALL {
                let clients = clients.clone();
                let tx = tx.clone();
                handles.push(tokio::spawn(tracing::Instrument::in_current_span(async move {
                    let res = match id.api() {
                        ApiKind::Arr(_) => match clients.arr.get(&id) {
                            Some(c) => c.summary().await.map_err(|e| e.to_string()),
                            None => return,
                        },
                        ApiKind::Sabnzbd => match &clients.sab {
                            Some(c) => c.summary().await.map_err(|e| e.to_string()),
                            None => return,
                        },
                        ApiKind::Jellyfin => match &clients.jellyfin {
                            Some(c) => c.summary().await.map_err(|e| e.to_string()),
                            None => return,
                        },
                        ApiKind::Seerr => match &clients.seerr {
                            Some(c) => c.summary().await.map_err(|e| e.to_string()),
                            None => return,
                        },
                        ApiKind::None => return,
                    };
                    let _ = tx.send(Msg::Summary(id, res));
                })));
            }
            for h in handles {
                let _ = h.await;
            }
        });
    }

    fn run_lookup(&mut self) {
        let term = self.search.query.trim().to_string();
        if term.is_empty() {
            return;
        }
        let target = self.search.target;
        let Some(client) = self.clients.arr.get(&target.service()).cloned() else { return };
        self.search.req += 1;
        let req = self.search.req;
        self.search.loading = true;
        self.search.results = None;
        let tx = self.tx.clone();
        tracing::info!(%term, target = target.label(), req, "lookup requested");
        spawn_action("lookup", async move {
            let r = client.lookup(target, &term).await.map_err(|e| e.to_string());
            let _ = tx.send(Msg::Lookup(req, r));
        });
    }

    fn open_add_form(&mut self) {
        let Some(Ok(items)) = &self.search.results else { return };
        let Some(item) = self.search.table.selected().and_then(|i| items.get(i)).cloned() else { return };
        let target = self.search.target;
        let Some(client) = self.clients.arr.get(&target.service()).cloned() else { return };
        self.modal = Some(Modal::Add(Box::new(AddForm {
            target,
            item,
            opts: None,
            field: 0,
            profile: 0,
            metadata: 0,
            root: 0,
            monitor: 0,
            new_items: 0,
            search: true,
            submitting: false,
            result: None,
        })));
        let tx = self.tx.clone();
        spawn_action("add_options", async move {
            let _ = tx.send(Msg::AddOptions(client.add_options().await.map_err(|e| e.to_string())));
        });
    }

    fn submit_add(&mut self) {
        let Some(Modal::Add(form)) = &mut self.modal else { return };
        let Some(Ok(opts)) = &form.opts else { return };
        let (Some(profile), Some(root)) = (opts.profiles.get(form.profile), opts.root_folders.get(form.root)) else {
            return;
        };
        let metadata_profile_id = match form.target {
            AddTarget::Artist => match opts.metadata_profiles.get(form.metadata) {
                Some(m) => Some(m.id),
                None => {
                    form.result = Some(Err("Lidarr returned no metadata profile other than \"None\" (GET /metadataprofile)".into()));
                    return;
                }
            },
            _ => None,
        };
        let Some(client) = self.clients.arr.get(&form.target.service()).cloned() else { return };
        form.submitting = true;
        let choice = crate::model::AddChoice {
            profile_id: profile.id,
            metadata_profile_id,
            root_folder: root.clone(),
            monitor: form.target.monitor_options()[form.monitor],
            new_items: form.target.new_item_options().get(form.new_items).copied(),
            search: form.search,
        };
        let (target, item) = (form.target, form.item.clone());
        let tx = self.tx.clone();
        spawn_action("add_item", async move {
            let r = client.add(target, &item, &choice).await.map_err(|e| e.to_string());
            let _ = tx.send(Msg::Added(r));
        });
    }

    pub fn lib_service(&self) -> ServiceId {
        ServiceId::LIBRARIES[self.lib.idx]
    }

    fn refresh_library(&mut self) {
        self.fetch_library(self.lib_service(), true);
    }

    /// `loud` shows "loading…" in the list title; live and poll refreshes stay quiet.
    fn fetch_library(&mut self, id: ServiceId, loud: bool) {
        let Some(client) = self.clients.arr.get(&id).cloned() else { return };
        self.lib.loading |= loud;
        self.lib.library_at.insert(id, Instant::now());
        self.lib.stale.remove(&id);
        let tx = self.tx.clone();
        spawn_action("refresh_library", async move {
            let _ = tx.send(Msg::Library(id, client.library().await.map_err(|e| e.to_string())));
        });
    }

    fn fetch_media_queue(&mut self, id: ServiceId) {
        let Some(client) = self.clients.arr.get(&id).cloned() else { return };
        self.lib.queue_at.insert(id, Instant::now());
        let tx = self.tx.clone();
        spawn_action("media_queue", async move {
            let _ = tx.send(Msg::MediaQueue(id, client.queue().await.map_err(|e| e.to_string())));
        });
    }

    pub fn live_up(&self, id: ServiceId) -> bool {
        matches!(self.lib.live.get(&id), Some(live::State::Up))
    }

    /// Turn the events collected for each service into refetches, once `LIVE_DEBOUNCE` has
    /// passed since the first of them.
    fn flush_live(&mut self) {
        let now = Instant::now();
        let due: Vec<ServiceId> = self.lib.pending.iter().filter(|(_, p)| p.due <= now).map(|(id, _)| *id).collect();
        for id in due {
            let Some(p) = self.lib.pending.remove(&id) else { continue };
            let shown = self.tab == Tab::Media && id == self.lib_service();
            let root = self.lib.stack.first().and_then(depth_item).map(|i| i.id);
            let children_here = p.children_unknown || root.is_some_and(|r| p.items.contains(&r));
            tracing::debug!(
                service = %id, events = p.events, queue = p.queue, library = p.library, items = ?p.items,
                children_unknown = p.children_unknown, shown, ?root, children_here,
                "live events flushed"
            );
            if p.queue {
                self.fetch_media_queue(id);
                if self.tab == Tab::Activity {
                    tracing::debug!("Activity queue refetched because a queue event arrived");
                    self.refresh_queue();
                }
            }
            // Children changes alter the list's counts too (have, size), so both reload the list.
            if p.library || !p.items.is_empty() || p.children_unknown {
                if shown {
                    self.fetch_library(id, false);
                    if children_here || p.library {
                        tracing::debug!("drill-down refetched because its item changed");
                        self.refresh_levels();
                    }
                } else {
                    tracing::debug!(service = %id, "library marked stale: changed while not shown");
                    self.lib.stale.insert(id);
                    self.lib.series.retain(|(s, _), _| *s != id);
                    self.lib.albums.retain(|(s, _), _| *s != id);
                    self.lib.tracks.retain(|(s, _), _| *s != id);
                }
            }
        }
    }

    /// The shown service: reload what's missing or stale, and poll when there's no live
    /// connection.
    fn keep_media_fresh(&mut self) {
        let id = self.lib_service();
        let up = self.live_up(id);
        let old = |m: &HashMap<ServiceId, Instant>, d: Duration| m.get(&id).is_none_or(|t| t.elapsed() >= d);
        // A first load still in flight isn't repeated before the HTTP timeout (15 s).
        let missing = !self.lib.data.contains_key(&id);
        if (missing && old(&self.lib.library_at, Duration::from_secs(15))) || (!missing && self.lib.stale.contains(&id)) {
            self.fetch_library(id, missing);
        } else if !missing && !up && old(&self.lib.library_at, POLL_LIBRARY) {
            tracing::debug!(service = %id, "library polled: no live connection");
            self.fetch_library(id, false);
        }
        if (!up || !self.lib.queue.contains_key(&id)) && old(&self.lib.queue_at, POLL_QUEUE) {
            self.fetch_media_queue(id);
        }
    }

    /// The artist, series or movie under the cursor: the drill-down's root item, else the
    /// library-list row.
    pub fn cursor_item(&self) -> Option<i64> {
        if let Some(i) = self.lib.stack.first().and_then(depth_item) {
            return Some(i.id);
        }
        let list = self.lib_filtered();
        self.lib.table.selected().and_then(|i| list.get(i)).map(|x| x.id)
    }

    /// Queue rows for the shown service.
    pub fn media_queue(&self) -> Option<&Result<Vec<QueueRow>, String>> {
        self.lib.queue.get(&self.lib_service())
    }

    fn refresh_queue(&mut self) {
        self.queue.last = Some(Instant::now());
        self.queue.loading = true;
        let clients = self.clients.clone();
        let tx = self.tx.clone();
        let history = self.queue.show_history;
        spawn_action("refresh_queue", async move {
            let mut rows = Vec::new();
            let mut errors = Vec::new();
            for id in ServiceId::LIBRARIES {
                if let Some(c) = clients.arr.get(&id) {
                    match c.queue().await {
                        Ok(r) => rows.extend(r),
                        Err(e) => errors.push(e.to_string()),
                    }
                }
            }
            if let Some(sab) = &clients.sab {
                match sab.queue().await {
                    Ok(r) => rows.extend(r),
                    Err(e) => errors.push(e.to_string()),
                }
                if history {
                    let _ = tx.send(Msg::SabHistory(sab.history().await.map_err(|e| e.to_string())));
                }
            }
            let _ = tx.send(Msg::Queue(rows, errors));
        });
    }

    pub fn conf_service(&self) -> ServiceId {
        ServiceId::ALL[self.conf.idx]
    }

    fn refresh_config(&mut self, force: bool) {
        let id = self.conf_service();
        self.conf.scroll = 0;
        if force || !self.conf.module.contains_key(&id) {
            self.conf.module.insert(id, nixcfg::module_section(&self.cfg.module_path(), id));
        }
        if !force && self.conf.live.contains_key(&id) {
            return;
        }
        let clients = self.clients.clone();
        let tx = self.tx.clone();
        self.conf.loading = true;
        spawn_action("refresh_config", async move {
            let r = match id.api() {
                ApiKind::Arr(_) => match clients.arr.get(&id) {
                    Some(c) => c.config_sections().await.map_err(|e| e.to_string()),
                    None => Ok(vec![]),
                },
                ApiKind::Sabnzbd => match &clients.sab {
                    Some(c) => c.config_sections().await.map_err(|e| e.to_string()),
                    None => Ok(vec![]),
                },
                ApiKind::Jellyfin => match &clients.jellyfin {
                    Some(c) => c.config_sections().await.map_err(|e| e.to_string()),
                    None => Ok(vec![]),
                },
                ApiKind::Seerr | ApiKind::None => Ok(vec![]),
            };
            let _ = tx.send(Msg::ConfigLive(id, r));
        });
    }

    fn refresh_diff(&mut self) {
        let dir = self.cfg.nix.flake_dir.clone();
        let tx = self.tx.clone();
        spawn_action("git_diff", async move {
            let _ = tx.send(Msg::Diff(nixcfg::diff(&dir).await));
        });
    }

    fn refresh_tab(&mut self) {
        match self.tab {
            Tab::Status => self.refresh_dashboard(),
            Tab::Media if self.lib.adding && self.lib.stack.is_empty() => self.run_lookup(),
            Tab::Media => self.refresh_media(),
            Tab::Activity => self.refresh_queue(),
            Tab::Logs => {}
            Tab::Config => {
                self.refresh_config(true);
                if self.conf.show_diff {
                    self.refresh_diff();
                }
            }
        }
    }

    fn execute(&mut self, action: Confirmed) {
        tracing::info!(?action, "confirmed action");
        let tx = self.tx.clone();
        match action {
            Confirmed::Search(id, target) => {
                let Some(c) = self.clients.arr.get(&id).cloned() else { return };
                spawn_action("search", async move {
                    let _ = tx.send(Msg::Done(c.search(&target).await.map_err(|e| e.to_string())));
                });
            }
            Confirmed::Grab(id, release) => {
                let Some(c) = self.clients.arr.get(&id).cloned() else { return };
                spawn_action("grab_release", async move {
                    let _ = tx.send(Msg::Done(c.grab(&release).await.map_err(|e| e.to_string())));
                });
            }
            Confirmed::DeleteFile(id, target) => {
                let Some(c) = self.clients.arr.get(&id).cloned() else { return };
                spawn_action("delete_file", async move {
                    let _ = tx.send(Msg::Changed(c.delete_file(target).await.map_err(|e| e.to_string())));
                });
            }
            Confirmed::SabPause(p) => {
                let Some(c) = self.clients.sab.clone() else { return };
                spawn_action("sab_pause", async move {
                    let _ = tx.send(Msg::Done(c.set_paused(p).await.map_err(|e| e.to_string())));
                });
            }
            Confirmed::JellyfinScan => {
                let Some(c) = self.clients.jellyfin.clone() else { return };
                spawn_action("jellyfin_scan", async move {
                    let _ = tx.send(Msg::Done(c.scan_libraries().await.map_err(|e| e.to_string())));
                });
            }
            Confirmed::Rebuild(action) => {
                self.external = Some(External::Rebuild {
                    flake_dir: self.cfg.nix.flake_dir.clone(),
                    host: self.cfg.nix.host.clone(),
                    action,
                });
            }
        }
    }

    /// Called by main after an external command returns.
    pub fn after_external(&mut self, ext: &External, outcome: Result<String, String>) {
        match ext {
            External::Edit { .. } => {
                self.conf.module.clear();
                self.refresh_config(false);
                self.conf.show_diff = true;
                self.refresh_diff();
            }
            External::Rebuild { .. } => {
                self.conf.last_rebuild = Some(match &outcome {
                    Ok(s) | Err(s) => s.clone(),
                });
                self.conf.live.clear();
                self.refresh_config(true);
                self.refresh_dashboard();
            }
        }
        match outcome {
            Ok(s) => self.flash(s, false),
            Err(s) => self.flash(s, true),
        }
    }

    // ---------- messages ----------

    pub fn on_msg(&mut self, msg: Msg) {
        match msg {
            Msg::Systemd(s) => self.dash.sys = Some(s),
            Msg::Metrics(Ok(s)) => self.metrics.push(s),
            Msg::Metrics(Err(e)) => tracing::warn!(error = %e, "metrics sample failed; the next one runs in 5 s"),
            Msg::Counters(id, r) => {
                if let Err(e) = &r {
                    tracing::debug!(service = %id, error = %e, "counters fetch failed");
                }
                self.metrics.set_counters(id, r);
            }
            Msg::Summary(id, r) => {
                self.dash.summaries.insert(id, r);
            }
            Msg::Lookup(req, r) => {
                if req == self.search.req {
                    self.search.loading = false;
                    self.search.table.select(match &r {
                        Ok(v) if !v.is_empty() => Some(0),
                        _ => None,
                    });
                    self.search.results = Some(r);
                    self.search.scroll = 0;
                }
            }
            Msg::AddOptions(r) => {
                if let Some(Modal::Add(f)) = &mut self.modal {
                    f.opts = Some(r);
                }
            }
            Msg::Added(r) => {
                if let Some(Modal::Add(f)) = &mut self.modal {
                    f.submitting = false;
                    f.result = Some(r.clone());
                }
                match r {
                    Ok(s) => self.flash(s, false),
                    Err(e) => self.flash(e, true),
                }
            }
            Msg::Done(r) => match r {
                Ok(s) => self.flash(s, false),
                Err(e) => self.flash(e, true),
            },
            Msg::Library(id, r) => {
                self.lib.loading = false;
                // Live reloads can add or reorder rows; keep the cursor on the same item.
                let shown = id == self.lib_service();
                let before = if shown {
                    let list = self.lib_filtered();
                    self.lib.table.selected().and_then(|i| list.get(i)).map(|x| x.id)
                } else {
                    None
                };
                self.lib.data.insert(id, r);
                if shown {
                    let list = self.lib_filtered();
                    let n = list.len();
                    let at = before.and_then(|b| list.iter().position(|x| x.id == b));
                    let cur = self.lib.table.selected().unwrap_or(0);
                    self.lib.table.select((n > 0).then(|| at.unwrap_or(cur.min(n - 1))));
                }
            }
            Msg::MediaQueue(id, r) => {
                if let Ok(rows) = &r {
                    tracing::debug!(service = %id, rows = rows.len(), "media queue updated");
                }
                self.lib.queue.insert(id, r);
            }
            Msg::LiveState(id, st) => {
                tracing::debug!(service = %id, state = ?st, "live state");
                let was_up = self.live_up(id);
                self.lib.live.insert(id, st);
                // Events missed while down: reload everything for this service once it's back.
                if !was_up && self.live_up(id) && self.lib.data.contains_key(&id) {
                    let p = self.lib.pending.entry(id).or_insert_with(|| Pending {
                        due: Instant::now(),
                        queue: false,
                        library: false,
                        items: BTreeSet::new(),
                        children_unknown: false,
                        events: 0,
                    });
                    p.queue = true;
                    p.library = true;
                    p.children_unknown = true;
                }
            }
            Msg::Live(id, e) => {
                let p = self.lib.pending.entry(id).or_insert_with(|| Pending {
                    due: Instant::now() + LIVE_DEBOUNCE,
                    queue: false,
                    library: false,
                    items: BTreeSet::new(),
                    children_unknown: false,
                    events: 0,
                });
                p.events += 1;
                match (e.kind, e.item) {
                    (live::Kind::Queue, _) => p.queue = true,
                    (live::Kind::Library, _) => p.library = true,
                    (live::Kind::Children, Some(i)) => {
                        p.items.insert(i);
                    }
                    (live::Kind::Children, None) => p.children_unknown = true,
                }
                self.flush_live();
            }
            Msg::Queue(rows, errors) => {
                self.queue.loading = false;
                self.queue.rows = rows;
                self.queue.errors = errors;
                let len = self.queue_len();
                let cur = self.queue.table.selected().unwrap_or(0);
                self.queue.table.select((len > 0).then(|| cur.min(len - 1)));
            }
            Msg::SabHistory(r) => self.queue.history = Some(r),
            Msg::ConfigLive(id, r) => {
                self.conf.loading = false;
                self.conf.live.insert(id, r);
            }
            Msg::Diff(r) => self.conf.diff = Some(r),
            Msg::LogBatch(batch) => {
                let n = batch.len();
                for r in batch {
                    self.logs.store.push(r);
                }
                self.logs.store.settle();
                if !self.logs.follow && !self.logs.grouped {
                    // Newest-first list: keep the same record selected as new ones arrive on top.
                    self.logs.selected += n;
                }
            }
            Msg::LogSourceEnded(e) => self.logs.store.source_error = Some(e),
            Msg::Poster(key, r) => {
                self.poster_order.push_back(key.clone());
                while self.poster_order.len() > POSTERS_KEPT {
                    if let Some(old) = self.poster_order.pop_front() {
                        self.posters.remove(&old);
                        tracing::debug!(evicted = %old, kept = POSTERS_KEPT, "poster dropped from memory (oldest loaded)");
                    }
                }
                self.posters.insert(
                    key,
                    match r {
                        Ok(img) => PosterState::Ready(img),
                        Err(e) => PosterState::Failed(e),
                    },
                );
            }
            Msg::SeriesDetail(id, item, r) => {
                self.lib.series.insert((id, item), r);
                self.clamp_level();
            }
            Msg::Albums(id, artist, r) => {
                self.lib.albums.insert((id, artist), r);
                self.clamp_level();
            }
            Msg::Tracks(id, album, r) => {
                self.lib.tracks.insert((id, album), r);
                self.clamp_level();
            }
            Msg::Releases(req, r) => {
                if let Some(Depth::Releases { data, req: want, table, .. }) = self.lib.stack.last_mut()
                    && *want == req
                {
                    table.select(match &r {
                        Ok(v) if !v.is_empty() => Some(0),
                        _ => None,
                    });
                    *data = Some(r);
                }
            }
            Msg::Changed(r) => {
                let ok = r.is_ok();
                match r {
                    Ok(s) => self.flash(s, false),
                    Err(e) => self.flash(e, true),
                }
                if ok {
                    self.refresh_media();
                }
            }
            Msg::SabSpeed(kb) => {
                if self.sab_speed.len() == 720 {
                    self.sab_speed.pop_front();
                }
                self.sab_speed.push_back((Local::now(), kb));
            }
        }
    }

    pub fn queue_len(&self) -> usize {
        if self.queue.show_history {
            self.queue.history.as_ref().and_then(|h| h.as_ref().ok()).map_or(0, Vec::len)
        } else {
            self.queue.rows.len()
        }
    }

    pub fn on_tick(&mut self) {
        if let Some((_, _, at)) = &self.flash
            && at.elapsed() > Duration::from_secs(8) {
                self.flash = None;
            }
        let stale = |t: Option<Instant>, secs| t.is_none_or(|t| t.elapsed() > Duration::from_secs(secs));
        match self.tab {
            Tab::Status if stale(self.dash.last, 15) => self.refresh_dashboard(),
            Tab::Activity if stale(self.queue.last, 5) => self.refresh_queue(),
            Tab::Media => self.keep_media_fresh(),
            _ => {}
        }
        self.flush_live();
    }

    // ---------- input ----------

    pub fn on_event(&mut self, ev: Event) {
        let Event::Key(key) = ev else { return };
        if key.kind != KeyEventKind::Press {
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        if self.input.is_some() {
            self.on_input_key(key);
            return;
        }
        if self.modal.is_some() {
            self.on_modal_key(key);
            return;
        }
        if self.flow_open {
            self.on_flow_key(key);
            return;
        }
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('T') => {
                self.flow_open = true;
                tracing::info!(tab = ?self.tab, "flow view opened by key");
            }
            KeyCode::Char('?') => self.modal = Some(Modal::Help),
            KeyCode::Char(c @ '1'..='5') => self.switch_tab(Tab::ALL[c as usize - '1' as usize]),
            KeyCode::Tab | KeyCode::Char(']') => self.switch_tab(Tab::ALL[(self.tab.index() + 1) % 5]),
            KeyCode::BackTab | KeyCode::Char('[') => self.switch_tab(Tab::ALL[(self.tab.index() + 4) % 5]),
            KeyCode::Char('r') => self.refresh_tab(),
            KeyCode::Char('L') => {
                self.pin = match self.pin {
                    None => Some(Profile::Small),
                    Some(Profile::Small) => Some(Profile::Large),
                    Some(Profile::Large) => None,
                };
                let msg = match self.pin {
                    Some(p) => format!("layout: {p:?} (pinned; L cycles small → large → auto)"),
                    None => format!("layout: auto (small below {} columns)", self.cfg.layout.small_below),
                };
                tracing::info!(pin = ?self.pin, "layout pin changed by key");
                self.flash(msg, false);
            }
            KeyCode::Esc | KeyCode::Backspace if self.detail => {
                self.detail = false;
                if self.tab == Tab::Status && self.profile == Profile::Small {
                    self.dash.host = false;
                }
            }
            _ => self.on_tab_key(key),
        }
    }

    fn reset_detail_scroll(&mut self) {
        match self.tab {
            Tab::Status => self.dash.scroll = 0,
            Tab::Media => {
                self.search.scroll = 0;
                self.lib.scroll = 0;
            }
            Tab::Activity => self.queue.scroll = 0,
            Tab::Logs => self.logs.scroll = 0,
            Tab::Config => self.conf.scroll = 0,
        }
    }

    fn switch_tab(&mut self, t: Tab) {
        tracing::debug!(from = ?self.tab, to = ?t, "tab switched");
        self.tab = t;
        self.detail = false;
        match t {
            Tab::Media => self.keep_media_fresh(),
            Tab::Activity => self.refresh_queue(),
            Tab::Config => self.refresh_config(false),
            _ => {}
        }
    }

    fn on_input_key(&mut self, key: KeyEvent) {
        let Some(which) = self.input else { return };
        let buf = match which {
            Input::SearchQuery => &mut self.search.query,
            Input::LibraryFilter => &mut self.lib.filter,
            Input::LogFilter => &mut self.logs.filter,
        };
        match key.code {
            KeyCode::Char(c) => buf.push(c),
            KeyCode::Backspace => {
                buf.pop();
            }
            KeyCode::Esc => {
                if which != Input::SearchQuery {
                    buf.clear();
                }
                self.input = None;
            }
            KeyCode::Enter => {
                self.input = None;
                if which == Input::SearchQuery {
                    self.run_lookup();
                }
            }
            _ => {}
        }
        match which {
            Input::LibraryFilter => self.lib.table.select(Some(0)),
            Input::LogFilter => self.logs.selected = 0,
            Input::SearchQuery => {}
        }
    }

    /// The flow view gets every key first. What it leaves: Esc, q and T close it, ? opens help,
    /// and anything else is dropped so a stray key can't act on the hidden tab.
    fn on_flow_key(&mut self, key: KeyEvent) {
        if self.flow.handle_key(key) {
            return;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('T') => {
                self.flow_open = false;
                tracing::info!(key = ?key.code, "flow view closed, back to the tab");
            }
            KeyCode::Char('?') => self.modal = Some(Modal::Help),
            code => tracing::debug!(key = ?code, "key ignored: the flow view doesn't bind it and the tab underneath is hidden"),
        }
    }

    fn on_modal_key(&mut self, key: KeyEvent) {
        match self.modal.take() {
            Some(Modal::Help) => {}
            Some(Modal::Confirm { text, action }) => match key.code {
                KeyCode::Char('y') | KeyCode::Enter => self.execute(action),
                KeyCode::Char('n') | KeyCode::Esc | KeyCode::Char('q') => {}
                _ => self.modal = Some(Modal::Confirm { text, action }),
            },
            Some(Modal::Add(mut f)) => {
                if key.code == KeyCode::Esc || (f.result.as_ref().is_some_and(|r| r.is_ok()) && key.code == KeyCode::Enter) {
                    return;
                }
                let (np, nr, nmd) = match &f.opts {
                    Some(Ok(o)) => (o.profiles.len(), o.root_folders.len(), o.metadata_profiles.len()),
                    _ => (0, 0, 0),
                };
                let nm = f.target.monitor_options().len();
                let nn = f.target.new_item_options().len();
                let nf = f.fields().len();
                let cycle = |v: &mut usize, n: usize, d: isize| {
                    if n > 0 {
                        *v = (*v as isize + d).rem_euclid(n as isize) as usize;
                    }
                };
                let delta = match key.code {
                    KeyCode::Left | KeyCode::Char('h') => -1,
                    KeyCode::Right | KeyCode::Char('i') | KeyCode::Char(' ') => 1,
                    _ => 0,
                };
                match key.code {
                    KeyCode::Up | KeyCode::Char('e') | KeyCode::BackTab => f.field = step(f.field, nf, -1),
                    KeyCode::Down | KeyCode::Char('n') | KeyCode::Tab => f.field = step(f.field, nf, 1),
                    KeyCode::Enter if f.current() == Field::Submit && !f.submitting => {
                        self.modal = Some(Modal::Add(f));
                        self.submit_add();
                        return;
                    }
                    KeyCode::Enter => f.field = step(f.field, nf, 1),
                    _ if delta != 0 => match f.current() {
                        Field::Profile => cycle(&mut f.profile, np, delta),
                        Field::Metadata => cycle(&mut f.metadata, nmd, delta),
                        Field::Root => cycle(&mut f.root, nr, delta),
                        Field::Monitor => cycle(&mut f.monitor, nm, delta),
                        Field::NewItems => cycle(&mut f.new_items, nn, delta),
                        Field::Search => f.search = !f.search,
                        Field::Submit => {}
                    },
                    _ => {}
                }
                self.modal = Some(Modal::Add(f));
            }
            None => {}
        }
    }

    fn confirm(&mut self, text: String, action: Confirmed) {
        self.modal = Some(Modal::Confirm { text, action });
    }

    fn on_tab_key(&mut self, key: KeyEvent) {
        // Classic Colemak: n down, e up, N/E scroll the detail (h and i are left and right).
        let down = matches!(key.code, KeyCode::Down | KeyCode::Char('n'));
        let up = matches!(key.code, KeyCode::Up | KeyCode::Char('e'));
        let mut d: isize = if down { 1 } else if up { -1 } else { 0 };
        let mut sd: i32 = match key.code {
            KeyCode::PageDown | KeyCode::Char('N') => 5,
            KeyCode::PageUp | KeyCode::Char('E') => -5,
            _ => 0,
        };
        if self.tab == Tab::Media {
            self.on_media_key(key, d, sd);
            return;
        }
        if self.profile == Profile::Small {
            if !self.detail {
                // Small profile, list showing: Enter opens the detail full-screen.
                if key.code == KeyCode::Enter {
                    self.detail = true;
                    self.reset_detail_scroll();
                    return;
                }
            } else if d != 0 {
                // Detail showing: n/e scroll it one line instead of moving the selection.
                sd = d as i32;
                d = 0;
            }
        }
        match self.tab {
            Tab::Status => {
                if d != 0 {
                    sel(&mut self.dash.table, ServiceId::ALL.len(), d);
                    self.dash.scroll = 0;
                }
                scroll(&mut self.dash.scroll, sd);
                let id = ServiceId::ALL[self.dash.table.selected().unwrap_or(0)];
                match key.code {
                    KeyCode::Enter | KeyCode::Char('c') => {
                        self.conf.idx = ServiceId::ALL.iter().position(|s| *s == id).unwrap_or(0);
                        self.switch_tab(Tab::Config);
                        self.detail = self.profile == Profile::Small;
                    }
                    KeyCode::Char('l') => {
                        self.logs.service = Some(id);
                        self.logs.selected = 0;
                        self.switch_tab(Tab::Logs);
                    }
                    KeyCode::Char('h') => {
                        self.dash.host = !self.dash.host;
                        self.dash.scroll = 0;
                        // Small: the host view replaces the list, like a detail.
                        if self.profile == Profile::Small {
                            self.detail = self.dash.host;
                        }
                        tracing::debug!(host = self.dash.host, "Status detail switched between host and service");
                    }
                    _ => {}
                }
            }
            Tab::Activity => {
                let len = self.queue_len();
                if d != 0 {
                    sel(&mut self.queue.table, len, d);
                    self.queue.scroll = 0;
                }
                scroll(&mut self.queue.scroll, sd);
                match key.code {
                    KeyCode::Char('h') | KeyCode::Char('H') => {
                        self.queue.show_history = !self.queue.show_history;
                        self.queue.table.select(Some(0));
                        self.refresh_queue();
                    }
                    KeyCode::Char('p') => self.confirm("Pause the SABnzbd queue?".into(), Confirmed::SabPause(true)),
                    KeyCode::Char('P') => self.confirm("Resume the SABnzbd queue?".into(), Confirmed::SabPause(false)),
                    _ => {}
                }
            }
            Tab::Logs => self.on_logs_key(key, d, sd),
            Tab::Media => {} // handled by on_media_key
            Tab::Config => {
                let n = ServiceId::ALL.len();
                if d != 0 || matches!(key.code, KeyCode::Left | KeyCode::Right | KeyCode::Char('h') | KeyCode::Char('i')) {
                    let delta = if d != 0 { d } else if matches!(key.code, KeyCode::Left | KeyCode::Char('h')) { -1 } else { 1 };
                    self.conf.idx = (self.conf.idx as isize + delta).rem_euclid(n as isize) as usize;
                    self.refresh_config(false);
                }
                scroll(&mut self.conf.scroll, sd);
                match key.code {
                    // `o` opens the module, since e moves up.
                    KeyCode::Char('o') => {
                        let file = self.cfg.module_path();
                        let line = std::fs::read_to_string(&file)
                            .ok()
                            .and_then(|c| nixcfg::find_attr_line(&c, self.conf_service()));
                        self.external = Some(External::Edit { file, line });
                    }
                    KeyCode::Char('d') => {
                        self.conf.show_diff = !self.conf.show_diff;
                        self.conf.scroll = 0;
                        if self.conf.show_diff {
                            self.refresh_diff();
                        }
                    }
                    KeyCode::Char('b') => self.execute(Confirmed::Rebuild("build")),
                    KeyCode::Char('R') => self.confirm(
                        format!(
                            "Run `sudo nixos-rebuild switch --flake {}#{}`?",
                            self.cfg.nix.flake_dir.display(),
                            self.cfg.nix.host
                        ),
                        Confirmed::Rebuild("switch"),
                    ),
                    KeyCode::Char('S') if self.conf_service() == ServiceId::Jellyfin => {
                        self.confirm("POST /Library/Refresh (scan all Jellyfin libraries)?".into(), Confirmed::JellyfinScan)
                    }
                    _ => {}
                }
            }
        }
    }

    fn on_logs_key(&mut self, key: KeyEvent, d: isize, sd: i32) {
        let lg = &mut self.logs;
        if d != 0 {
            lg.follow = false;
            lg.selected = (lg.selected as isize + d).max(0) as usize;
            lg.scroll = 0;
        }
        scroll(&mut lg.scroll, sd);
        match key.code {
            KeyCode::Char('g') => {
                lg.grouped = !lg.grouped;
                lg.selected = 0;
            }
            KeyCode::Char('s') => {
                lg.service = match lg.service {
                    None => Some(ServiceId::ALL[0]),
                    Some(s) => {
                        let i = ServiceId::ALL.iter().position(|x| *x == s).unwrap_or(0);
                        ServiceId::ALL.get(i + 1).copied()
                    }
                };
                lg.selected = 0;
            }
            KeyCode::Char('v') => {
                let i = Level::ALL.iter().position(|l| *l == lg.min_level).unwrap_or(0);
                lg.min_level = Level::ALL[(i + 1) % Level::ALL.len()];
                lg.selected = 0;
            }
            KeyCode::Char('/') => self.input = Some(Input::LogFilter),
            KeyCode::Char('f') | KeyCode::Char('G') | KeyCode::Home => {
                lg.follow = true;
                lg.selected = 0;
            }
            KeyCode::Char('o') => lg.sort = if lg.sort == GroupSort::LastSeen { GroupSort::Count } else { GroupSort::LastSeen },
            KeyCode::Char('c') => {
                lg.service = None;
                lg.min_level = Level::Info;
                lg.filter.clear();
                lg.selected = 0;
            }
            _ => {}
        }
    }

    // ---------- media ----------

    /// Where adding goes for the Media service in view (Lidarr: no add flow in arrtui).
    pub fn add_target(&self) -> Option<AddTarget> {
        match self.lib_service() {
            ServiceId::Sonarr => Some(AddTarget::Series),
            ServiceId::SonarrAnime => Some(AddTarget::Anime),
            ServiceId::Radarr => Some(AddTarget::Movie),
            ServiceId::Lidarr => Some(AddTarget::Artist),
            _ => None,
        }
    }

    fn client(&self) -> Option<crate::api::arr::ArrClient> {
        self.clients.arr.get(&self.lib_service()).cloned()
    }

    fn fetch_series(&mut self, item: i64) {
        let id = self.lib_service();
        let Some(c) = self.client() else { return };
        let tx = self.tx.clone();
        spawn_action("fetch_series_detail", async move {
            let _ = tx.send(Msg::SeriesDetail(id, item, c.series_detail(item).await.map_err(|e| e.to_string())));
        });
    }

    fn fetch_albums(&mut self, artist: i64) {
        let id = self.lib_service();
        let Some(c) = self.client() else { return };
        let tx = self.tx.clone();
        spawn_action("fetch_albums", async move {
            let _ = tx.send(Msg::Albums(id, artist, c.albums(artist).await.map_err(|e| e.to_string())));
        });
    }

    fn fetch_tracks(&mut self, album: i64) {
        let id = self.lib_service();
        let Some(c) = self.client() else { return };
        let tx = self.tx.clone();
        spawn_action("fetch_tracks", async move {
            let _ = tx.send(Msg::Tracks(id, album, c.tracks(album).await.map_err(|e| e.to_string())));
        });
    }

    fn fetch_releases(&mut self) {
        let Some(c) = self.client() else { return };
        self.lib.rel_req += 1;
        let req = self.lib.rel_req;
        let Some(Depth::Releases { target, data, req: r, .. }) = self.lib.stack.last_mut() else { return };
        *data = None;
        *r = req;
        let target = target.clone();
        let tx = self.tx.clone();
        tracing::info!(?target, req, "interactive search requested");
        spawn_action("interactive_search", async move {
            let _ = tx.send(Msg::Releases(req, c.releases(&target).await.map_err(|e| e.to_string())));
        });
    }

    /// Reload the library list and every level of the drill-down (after a change).
    fn refresh_media(&mut self) {
        self.refresh_library();
        self.refresh_levels();
    }

    /// Reload every level of the drill-down.
    fn refresh_levels(&mut self) {
        let mut series = Vec::new();
        let mut albums = Vec::new();
        let mut tracks = Vec::new();
        for l in &self.lib.stack {
            match l {
                Depth::Seasons { item, .. } | Depth::Episodes { item, .. } => series.push(item.id),
                Depth::Albums { item, .. } => albums.push(item.id),
                Depth::Tracks { album, .. } => tracks.push(album.id),
                Depth::Releases { .. } => {}
            }
        }
        series.dedup();
        for i in series {
            self.fetch_series(i);
        }
        for i in albums {
            self.fetch_albums(i);
        }
        for i in tracks {
            self.fetch_tracks(i);
        }
    }

    fn push_level(&mut self, mut l: Depth) {
        l.table().select(Some(0));
        // Keep this level's marks, drop any left from a deeper level opened earlier.
        self.lib.marks.truncate(self.lib.stack.len() + 1);
        self.lib.anchor = None;
        self.lib.stack.push(l);
        self.detail = false;
        self.lib.scroll = 0;
    }

    /// Keep each level's selection inside its (possibly reloaded) list.
    fn clamp_level(&mut self) {
        let n = self.level_len();
        if let Some(l) = self.lib.stack.last_mut() {
            let t = l.table();
            let cur = t.selected().unwrap_or(0);
            t.select((n > 0).then(|| cur.min(n - 1)));
        }
    }

    pub fn series_detail(&self, item: i64) -> Option<&Result<SeriesDetail, String>> {
        self.lib.series.get(&(self.lib_service(), item))
    }

    /// Episodes of `season` for the series `item`, in order.
    pub fn season_episodes(&self, item: i64, season: i64) -> Vec<&crate::model::Episode> {
        match self.series_detail(item) {
            Some(Ok(d)) => d.episodes.iter().filter(|e| e.season == season).collect(),
            _ => vec![],
        }
    }

    pub fn artist_albums(&self, artist: i64) -> Option<&Result<Vec<Album>, String>> {
        self.lib.albums.get(&(self.lib_service(), artist))
    }

    pub fn album_tracks(&self, album: i64) -> Option<&Result<Vec<Track>, String>> {
        self.lib.tracks.get(&(self.lib_service(), album))
    }

    /// Rows in the current drill-down level.
    pub fn level_len(&self) -> usize {
        match self.lib.stack.last() {
            None => 0,
            Some(Depth::Seasons { item, .. }) => match self.series_detail(item.id) {
                Some(Ok(d)) => d.seasons.len(),
                _ => 0,
            },
            Some(Depth::Episodes { item, season, .. }) => self.season_episodes(item.id, *season).len(),
            Some(Depth::Albums { item, .. }) => self.artist_albums(item.id).and_then(|r| r.as_ref().ok()).map_or(0, Vec::len),
            Some(Depth::Tracks { album, .. }) => self.album_tracks(album.id).and_then(|r| r.as_ref().ok()).map_or(0, Vec::len),
            Some(Depth::Releases { data, .. }) => data.as_ref().and_then(|r| r.as_ref().ok()).map_or(0, Vec::len),
        }
    }

    fn level_sel(&self) -> usize {
        match self.lib.stack.last() {
            Some(
                Depth::Seasons { table, .. }
                | Depth::Episodes { table, .. }
                | Depth::Albums { table, .. }
                | Depth::Tracks { table, .. }
                | Depth::Releases { table, .. },
            ) => table.selected().unwrap_or(0),
            None => self.lib.table.selected().unwrap_or(0),
        }
    }

    /// Path shown in the header: view, then where the Media drill-down is.
    pub fn breadcrumb(&self) -> Vec<String> {
        let mut out = vec![self.tab.title().to_string()];
        match self.tab {
            Tab::Status if self.dash.host => {
                out.push(self.metrics.last().map(|s| s.host.name.clone()).filter(|n| !n.is_empty()).unwrap_or_else(|| "host".into()))
            }
            Tab::Status => out.push(ServiceId::ALL[self.dash.table.selected().unwrap_or(0)].label().to_string()),
            Tab::Media => {
                out.push(self.lib_service().label().to_string());
                if self.lib.adding && self.lib.stack.is_empty() {
                    out.push(if self.search.query.is_empty() { "add".into() } else { format!("add \"{}\"", self.search.query) });
                } else if !self.lib.filter.is_empty() && self.lib.stack.is_empty() {
                    out.push(format!("filter \"{}\"", self.lib.filter));
                }
                for l in &self.lib.stack {
                    match l {
                        Depth::Seasons { item, .. } | Depth::Albums { item, .. } => out.push(item.title.clone()),
                        Depth::Episodes { season, .. } => {
                            out.push(if *season == 0 { "Specials".into() } else { format!("Season {season}") })
                        }
                        Depth::Tracks { album, .. } => out.push(album.title.clone()),
                        Depth::Releases { label, .. } => out.push(format!("releases: {label}")),
                    }
                }
                let (vis, hidden) = self.visible_marks();
                if !vis.is_empty() || hidden > 0 {
                    out.push(if hidden > 0 { format!("{} marked ({hidden} hidden)", vis.len()) } else { format!("{} marked", vis.len()) });
                }
                if self.detail {
                    out.push("detail".into());
                }
            }
            Tab::Activity => out.push(if self.queue.show_history { "SABnzbd history".into() } else { "queue".into() }),
            Tab::Logs => {
                out.push(if self.logs.grouped { "patterns".into() } else { "records".into() });
                out.push(format!(
                    "svc={} lvl≥{}",
                    self.logs.service.map(|s| s.name()).unwrap_or("all"),
                    self.logs.min_level.label()
                ));
            }
            Tab::Config => {
                out.push(self.conf_service().label().to_string());
                if self.conf.show_diff {
                    out.push("git diff".into());
                }
            }
        }
        out
    }

    fn on_media_key(&mut self, key: KeyEvent, mut d: isize, mut sd: i32) {
        // The levels read left to right, so i goes in (as Enter) and h comes back (as Esc).
        let key = match key.code {
            KeyCode::Char('i') => KeyEvent::new(KeyCode::Enter, key.modifiers),
            KeyCode::Char('h') => KeyEvent::new(KeyCode::Esc, key.modifiers),
            _ => key,
        };
        let small = self.profile == Profile::Small;
        if self.detail && d != 0 {
            sd = d as i32;
            d = 0;
        }
        scroll(if self.lib.adding && self.lib.stack.is_empty() { &mut self.search.scroll } else { &mut self.lib.scroll }, sd);
        let esc = matches!(key.code, KeyCode::Esc | KeyCode::Backspace);
        let svc = self.lib_service();

        // Search-to-add.
        if self.lib.adding && self.lib.stack.is_empty() {
            let len = self.search.results.as_ref().and_then(|r| r.as_ref().ok()).map_or(0, Vec::len);
            if d != 0 {
                sel(&mut self.search.table, len, d);
                self.search.scroll = 0;
            }
            match key.code {
                _ if esc => {
                    self.lib.adding = false;
                    tracing::debug!("left add mode");
                }
                KeyCode::Char('/') => self.input = Some(Input::SearchQuery),
                KeyCode::Enter if small && !self.detail => self.detail = true,
                KeyCode::Enter | KeyCode::Char('a') => self.open_add_form(),
                _ => {}
            }
            return;
        }

        if d != 0 {
            if self.lib.stack.is_empty() {
                let n = self.lib_filtered().len();
                sel(&mut self.lib.table, n, d);
            } else {
                let n = self.level_len();
                if let Some(l) = self.lib.stack.last_mut() {
                    sel(l.table(), n, d);
                }
            }
            self.lib.scroll = 0;
        }
        if small && !self.lib.adding && (key.code == KeyCode::Char('w') || (esc && self.lib.show_queue)) {
            // Small layout: the queue strip is one key away and replaces the list.
            self.lib.show_queue = !self.lib.show_queue && !esc;
            self.detail = false;
            tracing::debug!(show_queue = self.lib.show_queue, "media queue toggled");
            return;
        }
        if esc {
            let n = self.marks().len();
            if n > 0 {
                self.marks_mut().clear();
                self.lib.anchor = None;
                tracing::debug!(cleared = n, "Esc cleared the marks; a second Esc leaves the level");
                return;
            }
            if self.lib.stack.pop().is_some() {
                self.lib.marks.truncate(self.lib.stack.len() + 1);
                self.lib.anchor = None;
                tracing::debug!(depth = self.lib.stack.len(), "media level closed");
            }
            return;
        }
        let i = self.level_sel();
        if let KeyCode::Char(c @ (' ' | 'v' | 'V')) = key.code {
            return self.on_mark_key(c, i);
        }
        if key.code == KeyCode::Char('o') && small && !self.detail {
            // Small layout: Enter drills down on non-leaf levels, so `o` opens the detail pane.
            self.detail = true;
            self.lib.scroll = 0;
            return;
        }
        // `Some` while each arm builds its action, so borrows of `self.lib` end before acting.
        enum Act {
            Push(Box<Depth>),
            Monitor(MonitorTarget, bool, String),
            Search(SearchTarget, String),
            Releases(ReleaseTarget, String),
            Delete(FileTarget, String),
            Grab(Box<Release>),
            Detail,
            Info(&'static str),
        }
        // Rows the action covers: the marked rows still visible, or the cursor row when nothing
        // is marked. Enter, `I` (interactive search) and `g` (grab) always use the cursor row.
        let idx = self.chosen_idx(i);
        if idx.is_empty() && matches!(key.code, KeyCode::Char('m' | 's' | 'x')) {
            tracing::debug!(marked = self.marks().len(), "action refused: every marked row is hidden by the filter");
            return self.flash("every marked row is hidden by the filter: clear the filter or Esc to clear the marks", true);
        }
        let many = idx.len() > 1;
        let act: Option<Act> = match self.lib.stack.last() {
            None => {
                let list = self.lib_filtered();
                let Some(item) = list.get(i).map(|x| (*x).clone()) else {
                    return self.on_media_list_key(key);
                };
                let items: Vec<LibItem> = idx.iter().filter_map(|&k| list.get(k).map(|x| (*x).clone())).collect();
                let ids: Vec<i64> = items.iter().map(|x| x.id).collect();
                let label = match items.as_slice() {
                    [one] => format!("\"{}\"", one.title),
                    _ => format!("{} {}", items.len(), noun(svc)),
                };
                match key.code {
                    KeyCode::Enter => match svc {
                        ServiceId::Radarr if small && !self.detail => Some(Act::Detail),
                        ServiceId::Radarr => None,
                        ServiceId::Lidarr => Some(Act::Push(Box::new(Depth::Albums { item, table: TableState::default() }))),
                        _ => Some(Act::Push(Box::new(Depth::Seasons { item, table: TableState::default() }))),
                    },
                    KeyCode::Char('m') => {
                        let on = items.iter().any(|x| !x.monitored);
                        Some(Act::Monitor(MonitorTarget::Items(ids), on, label))
                    }
                    KeyCode::Char('s') => Some(Act::Search(SearchTarget::Items(ids), format!("{label} (everything missing)"))),
                    KeyCode::Char('I') if svc == ServiceId::Radarr => {
                        Some(Act::Releases(ReleaseTarget::Movie(item.id), item.title.clone()))
                    }
                    KeyCode::Char('I') => Some(Act::Info("interactive search runs per season or episode (Sonarr) or album (Lidarr): Enter, then I")),
                    KeyCode::Char('x') if svc == ServiceId::Radarr => {
                        let files: Vec<(String, crate::model::FileInfo)> =
                            items.iter().filter_map(|x| x.file.clone().map(|f| (x.title.clone(), f))).collect();
                        match files.is_empty() {
                            true => Some(Act::Info(if many { "none of the marked movies has a file" } else { "this movie has no file" })),
                            false => Some(Act::Delete(FileTarget::Movies(files.iter().map(|(_, f)| f.id).collect()), describe_files(&files))),
                        }
                    }
                    KeyCode::Char('x') => Some(Act::Info("files are deleted per episode (Sonarr) or track (Lidarr): Enter to drill down")),
                    _ => return self.on_media_list_key(key),
                }
            }
            Some(Depth::Seasons { item, .. }) => {
                let Some(Ok(det)) = self.series_detail(item.id) else { return };
                let Some(cur) = det.seasons.get(i).cloned() else { return };
                let chosen: Vec<&crate::model::Season> = idx.iter().filter_map(|&k| det.seasons.get(k)).collect();
                let numbers: Vec<i64> = chosen.iter().map(|x| x.number).collect();
                let label = match numbers.as_slice() {
                    [n] => format!("{} season {n}", item.title),
                    _ => format!("{}: {} seasons ({})", item.title, numbers.len(), join_ids(&numbers)),
                };
                let episode_ids: Vec<i64> = det.episodes.iter().filter(|e| numbers.contains(&e.season)).map(|e| e.id).collect();
                match key.code {
                    KeyCode::Enter => Some(Act::Push(Box::new(Depth::Episodes { item: item.clone(), season: cur.number, table: TableState::default() }))),
                    KeyCode::Char('m') => {
                        let on = chosen.iter().any(|x| !x.monitored);
                        Some(Act::Monitor(MonitorTarget::Seasons { series_id: item.id, seasons: numbers, episode_ids }, on, label))
                    }
                    KeyCode::Char('s') => Some(Act::Search(SearchTarget::Seasons { series_id: item.id, seasons: numbers }, label)),
                    KeyCode::Char('I') => Some(Act::Releases(
                        ReleaseTarget::Season { series_id: item.id, season: cur.number },
                        format!("{} season {}", item.title, cur.number),
                    )),
                    KeyCode::Char('x') => Some(Act::Info("files are deleted per episode: Enter, then x")),
                    _ => None,
                }
            }
            Some(Depth::Episodes { item, season, .. }) => {
                let eps = self.season_episodes(item.id, *season);
                let Some(cur) = eps.get(i).map(|e| (*e).clone()) else { return };
                let chosen: Vec<crate::model::Episode> = idx.iter().filter_map(|&k| eps.get(k).map(|e| (*e).clone())).collect();
                let ids: Vec<i64> = chosen.iter().map(|e| e.id).collect();
                let ep = |e: &crate::model::Episode| format!("{} S{:02}E{:02}", item.title, e.season, e.number);
                let label = match chosen.as_slice() {
                    [one] => ep(one),
                    _ => format!("{} S{season:02}: {} episodes ({})", item.title, chosen.len(), join_ids(&chosen.iter().map(|e| e.number).collect::<Vec<_>>())),
                };
                match key.code {
                    KeyCode::Enter if small && !self.detail => Some(Act::Detail),
                    KeyCode::Char('m') => {
                        let on = chosen.iter().any(|e| !e.monitored);
                        Some(Act::Monitor(MonitorTarget::Episodes(ids), on, label))
                    }
                    KeyCode::Char('s') => Some(Act::Search(SearchTarget::Episodes(ids), label)),
                    KeyCode::Char('I') => Some(Act::Releases(ReleaseTarget::Episode(cur.id), ep(&cur))),
                    KeyCode::Char('x') => {
                        let files: Vec<(String, crate::model::FileInfo)> =
                            chosen.iter().filter_map(|e| e.file.clone().map(|f| (ep(e), f))).collect();
                        match files.is_empty() {
                            true => Some(Act::Info(if many { "none of the marked episodes has a file" } else { "this episode has no file" })),
                            false => Some(Act::Delete(FileTarget::Episodes(files.iter().map(|(_, f)| f.id).collect()), describe_files(&files))),
                        }
                    }
                    _ => None,
                }
            }
            Some(Depth::Albums { item, .. }) => {
                let Some(Ok(albums)) = self.artist_albums(item.id) else { return };
                let Some(cur) = albums.get(i).cloned() else { return };
                let chosen: Vec<&Album> = idx.iter().filter_map(|&k| albums.get(k)).collect();
                let ids: Vec<i64> = chosen.iter().map(|a| a.id).collect();
                let label = match chosen.as_slice() {
                    [one] => format!("{} – {}", item.title, one.title),
                    _ => format!("{}: {} albums", item.title, chosen.len()),
                };
                match key.code {
                    KeyCode::Enter => Some(Act::Push(Box::new(Depth::Tracks { item: item.clone(), album: cur, table: TableState::default() }))),
                    KeyCode::Char('m') => {
                        let on = chosen.iter().any(|a| !a.monitored);
                        Some(Act::Monitor(MonitorTarget::Albums(ids), on, label))
                    }
                    KeyCode::Char('s') => Some(Act::Search(SearchTarget::Albums(ids), label)),
                    KeyCode::Char('I') => Some(Act::Releases(ReleaseTarget::Album(cur.id), format!("{} – {}", item.title, cur.title))),
                    KeyCode::Char('x') => Some(Act::Info("files are deleted per track: Enter, then x")),
                    _ => None,
                }
            }
            Some(Depth::Tracks { album, .. }) => {
                let Some(Ok(tracks)) = self.album_tracks(album.id) else { return };
                if tracks.get(i).is_none() {
                    return;
                }
                let chosen: Vec<&Track> = idx.iter().filter_map(|&k| tracks.get(k)).collect();
                match key.code {
                    KeyCode::Enter if small && !self.detail => Some(Act::Detail),
                    KeyCode::Char('m') | KeyCode::Char('s') | KeyCode::Char('I') => {
                        Some(Act::Info("Lidarr monitors and searches whole albums: Esc, then m / s / I on the album"))
                    }
                    KeyCode::Char('x') => {
                        let files: Vec<(String, crate::model::FileInfo)> = chosen
                            .iter()
                            .filter_map(|t| t.file.clone().map(|f| (format!("track {} {}", t.number, t.title), f)))
                            .collect();
                        match files.is_empty() {
                            true => Some(Act::Info(if many { "none of the marked tracks has a file" } else { "this track has no file" })),
                            false => Some(Act::Delete(FileTarget::Tracks(files.iter().map(|(_, f)| f.id).collect()), describe_files(&files))),
                        }
                    }
                    _ => None,
                }
            }
            Some(Depth::Releases { data, .. }) => {
                let r = data.as_ref().and_then(|d| d.as_ref().ok()).and_then(|v| v.get(i)).cloned();
                match (key.code, r) {
                    (KeyCode::Enter, Some(_)) if small && !self.detail => Some(Act::Detail),
                    (KeyCode::Char('g'), Some(r)) => Some(Act::Grab(Box::new(r))),
                    (KeyCode::Char('r'), _) => {
                        self.fetch_releases();
                        None
                    }
                    _ => None,
                }
            }
        };
        let Some(act) = act else { return };
        match act {
            Act::Push(l) => {
                let l = *l;
                // Fetch what the new level lists, unless it is already loaded.
                match &l {
                    Depth::Seasons { item, .. } if !self.lib.series.contains_key(&(svc, item.id)) => self.fetch_series(item.id),
                    Depth::Albums { item, .. } if !self.lib.albums.contains_key(&(svc, item.id)) => self.fetch_albums(item.id),
                    Depth::Tracks { album, .. } if !self.lib.tracks.contains_key(&(svc, album.id)) => self.fetch_tracks(album.id),
                    _ => {}
                }
                self.push_level(l);
            }
            Act::Detail => {
                self.detail = true;
                self.lib.scroll = 0;
            }
            Act::Info(m) => self.flash(m, false),
            Act::Monitor(target, on, label) => {
                let Some(c) = self.client() else { return };
                let tx = self.tx.clone();
                tracing::info!(?target, monitored = on, %label, "monitor toggle requested");
                self.flash(format!("{} {label}…", if on { "monitoring" } else { "unmonitoring" }), false);
                spawn_action("set_monitored", async move {
                    let _ = tx.send(Msg::Changed(c.set_monitored(&target, on).await.map_err(|e| e.to_string())));
                });
            }
            Act::Search(target, label) => {
                // Mirrors ArrClient::search: commands that take one id are sent once per id.
                let cmds = match (&target, svc) {
                    (SearchTarget::Items(_), ServiceId::Radarr) => 1,
                    (SearchTarget::Items(v), _) => v.len(),
                    (SearchTarget::Seasons { seasons, .. }, _) => seasons.len(),
                    _ => 1,
                };
                let n = if cmds > 1 { format!(" ({cmds} commands)") } else { String::new() };
                self.confirm(format!("POST {} /command{n}: automatic search for {label}?", svc.label()), Confirmed::Search(svc, target))
            }
            Act::Releases(target, label) => {
                self.push_level(Depth::Releases { label, target, data: None, req: 0, table: TableState::default() });
                self.fetch_releases();
            }
            Act::Delete(target, what) => self.confirm(
                format!("DELETE from disk through {}? This cannot be undone.\n{what}", svc.label()),
                Confirmed::DeleteFile(svc, target),
            ),
            Act::Grab(r) => {
                let text = format!(
                    "Grab through {}?\n{}\n{} · {} · {} · {}{}",
                    svc.label(),
                    r.title,
                    r.quality,
                    crate::api::human_bytes(r.size),
                    r.indexer,
                    r.protocol,
                    if r.approved { String::new() } else { format!("\nrejected by {}: {}", svc.label(), r.rejections.join("; ")) }
                );
                self.confirm(text, Confirmed::Grab(svc, r));
            }
        }
    }

    pub fn marks(&self) -> &BTreeSet<i64> {
        static EMPTY: BTreeSet<i64> = BTreeSet::new();
        self.lib.marks.get(self.lib.stack.len()).unwrap_or(&EMPTY)
    }

    fn marks_mut(&mut self) -> &mut BTreeSet<i64> {
        let d = self.lib.stack.len();
        if self.lib.marks.len() <= d {
            self.lib.marks.resize_with(d + 1, BTreeSet::new);
        }
        &mut self.lib.marks[d]
    }

    /// Ids of the current level's rows, in display order (empty for releases: not markable).
    pub fn level_ids(&self) -> Vec<i64> {
        match self.lib.stack.last() {
            None => self.lib_filtered().iter().map(|x| x.id).collect(),
            Some(Depth::Seasons { item, .. }) => match self.series_detail(item.id) {
                Some(Ok(d)) => d.seasons.iter().map(|x| x.number).collect(),
                _ => vec![],
            },
            Some(Depth::Episodes { item, season, .. }) => self.season_episodes(item.id, *season).iter().map(|e| e.id).collect(),
            Some(Depth::Albums { item, .. }) => self.artist_albums(item.id).and_then(|r| r.as_ref().ok()).map_or(vec![], |v| v.iter().map(|a| a.id).collect()),
            Some(Depth::Tracks { album, .. }) => self.album_tracks(album.id).and_then(|r| r.as_ref().ok()).map_or(vec![], |v| v.iter().map(|t| t.id).collect()),
            Some(Depth::Releases { .. }) => vec![],
        }
    }

    /// Row indices an action covers: visible marked rows, or `[cursor]` when nothing is marked.
    fn chosen_idx(&self, cursor: usize) -> Vec<usize> {
        let marks = self.marks();
        if marks.is_empty() {
            return vec![cursor];
        }
        let ids = self.level_ids();
        let out: Vec<usize> = ids.iter().enumerate().filter(|(_, id)| marks.contains(id)).map(|(k, _)| k).collect();
        if out.len() < marks.len() {
            tracing::debug!(marked = marks.len(), visible = out.len(), "acting on visible marked rows only; the rest are hidden by the filter");
        }
        out
    }

    /// Marked rows that are visible (the filter can hide some), and the count of hidden ones.
    pub fn visible_marks(&self) -> (Vec<usize>, usize) {
        let marks = self.marks();
        if marks.is_empty() {
            return (vec![], 0);
        }
        let v = self.chosen_idx(0);
        let hidden = marks.len() - v.len();
        (v, hidden)
    }

    /// Space toggles the cursor row and moves down, `v` marks from the last Space to the
    /// cursor, `V` marks every visible row (or clears them when all are marked).
    fn on_mark_key(&mut self, c: char, cursor: usize) {
        let ids = self.level_ids();
        if ids.is_empty() {
            if matches!(self.lib.stack.last(), Some(Depth::Releases { .. })) {
                self.flash("releases are grabbed one at a time", false);
            }
            return;
        }
        let Some(&id) = ids.get(cursor) else { return };
        match c {
            ' ' => {
                let m = self.marks_mut();
                let on = m.insert(id);
                if !on {
                    m.remove(&id);
                }
                self.lib.anchor = Some(cursor);
                let n = ids.len();
                match self.lib.stack.last_mut() {
                    Some(l) => sel(l.table(), n, 1),
                    None => sel(&mut self.lib.table, n, 1),
                }
                self.lib.scroll = 0;
            }
            'v' => {
                let from = self.lib.anchor.unwrap_or(cursor).min(ids.len() - 1);
                let (a, b) = (from.min(cursor), from.max(cursor));
                self.marks_mut().extend(&ids[a..=b]);
                self.lib.anchor = Some(cursor);
            }
            _ => {
                let all = ids.iter().all(|x| self.marks().contains(x));
                let m = self.marks_mut();
                if all {
                    for x in &ids {
                        m.remove(x);
                    }
                } else {
                    m.extend(&ids);
                }
            }
        }
        tracing::debug!(key = %c, cursor, marked = self.marks().len(), depth = self.lib.stack.len(), "marks changed");
    }

    /// Facts about the marked rows as a whole (the selection's scope), for the detail pane.
    pub fn selection_facts(&self) -> Option<Vec<(&'static str, String)>> {
        use crate::api::human_bytes;
        let (idx, hidden) = self.visible_marks();
        if idx.is_empty() && hidden == 0 {
            return None;
        }
        let frac = |a: usize, b: usize| format!("{a}/{b}");
        let mut out: Vec<(&'static str, String)> = match self.lib.stack.last() {
            None => {
                let list = self.lib_filtered();
                let v: Vec<&&LibItem> = idx.iter().filter_map(|&k| list.get(k)).collect();
                vec![
                    ("marked", v.len().to_string()),
                    ("monitored", frac(v.iter().filter(|x| x.monitored).count(), v.len())),
                    ("size on disk", human_bytes(v.iter().map(|x| x.size).sum())),
                ]
            }
            Some(Depth::Seasons { item, .. }) => {
                let Some(Ok(d)) = self.series_detail(item.id) else { return None };
                let v: Vec<_> = idx.iter().filter_map(|&k| d.seasons.get(k)).collect();
                vec![
                    ("marked seasons", v.len().to_string()),
                    ("monitored", frac(v.iter().filter(|x| x.monitored).count(), v.len())),
                    ("episode files", frac(v.iter().map(|x| x.files as usize).sum(), v.iter().map(|x| x.total as usize).sum())),
                    ("size on disk", human_bytes(v.iter().map(|x| x.size).sum())),
                ]
            }
            Some(Depth::Episodes { item, season, .. }) => {
                let eps = self.season_episodes(item.id, *season);
                let v: Vec<_> = idx.iter().filter_map(|&k| eps.get(k)).collect();
                vec![
                    ("marked episodes", v.len().to_string()),
                    ("monitored", frac(v.iter().filter(|e| e.monitored).count(), v.len())),
                    ("with files", frac(v.iter().filter(|e| e.file.is_some()).count(), v.len())),
                    ("size of files", human_bytes(v.iter().filter_map(|e| e.file.as_ref()).map(|f| f.size).sum())),
                ]
            }
            Some(Depth::Albums { item, .. }) => {
                let Some(Ok(a)) = self.artist_albums(item.id) else { return None };
                let v: Vec<_> = idx.iter().filter_map(|&k| a.get(k)).collect();
                vec![
                    ("marked albums", v.len().to_string()),
                    ("monitored", frac(v.iter().filter(|x| x.monitored).count(), v.len())),
                    ("track files", frac(v.iter().map(|x| x.files as usize).sum(), v.iter().map(|x| x.tracks as usize).sum())),
                    ("size on disk", human_bytes(v.iter().map(|x| x.size).sum())),
                ]
            }
            Some(Depth::Tracks { album, .. }) => {
                let Some(Ok(t)) = self.album_tracks(album.id) else { return None };
                let v: Vec<_> = idx.iter().filter_map(|&k| t.get(k)).collect();
                let secs: i64 = v.iter().map(|x| x.duration_ms / 1000).sum();
                vec![
                    ("marked tracks", v.len().to_string()),
                    ("with files", frac(v.iter().filter(|x| x.file.is_some()).count(), v.len())),
                    ("size of files", human_bytes(v.iter().filter_map(|x| x.file.as_ref()).map(|f| f.size).sum())),
                    ("length", format!("{}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)),
                ]
            }
            Some(Depth::Releases { .. }) => return None,
        };
        if hidden > 0 {
            out.push(("hidden by filter", hidden.to_string()));
        }
        Some(out)
    }

    /// Library-list keys that don't need a selected item.
    fn on_media_list_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('/') => self.input = Some(Input::LibraryFilter),
            KeyCode::Char('t') => {
                self.lib.idx = (self.lib.idx + 1) % ServiceId::LIBRARIES.len();
                self.lib.table.select(Some(0));
                self.lib.stack.clear();
                self.lib.marks.clear();
                self.lib.anchor = None;
                self.lib.adding = false;
                self.detail = false;
                self.lib.show_queue = false;
                self.keep_media_fresh();
            }
            KeyCode::Char('a') => match self.add_target() {
                Some(t) => {
                    if self.search.target != t {
                        self.search.target = t;
                        self.search.results = None;
                    }
                    self.lib.adding = true;
                    self.detail = false;
                    self.input = Some(Input::SearchQuery);
                    tracing::debug!(target = t.label(), "entered add mode");
                }
                None => self.flash("adding: this service has no add flow", true),
            },
            _ => {}
        }
    }

    pub fn lib_filtered(&self) -> Vec<&LibItem> {
        let f = self.lib.filter.to_lowercase();
        match self.lib.data.get(&self.lib_service()) {
            Some(Ok(items)) => items.iter().filter(|i| f.is_empty() || i.title.to_lowercase().contains(&f)).collect(),
            _ => vec![],
        }
    }

    /// Indices into `logs.store.records`, newest first, after filters.
    pub fn log_records(&self) -> Vec<usize> {
        let lg = &self.logs;
        let f = lg.filter.to_lowercase();
        lg.store
            .records
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, r)| {
                r.level >= lg.min_level
                    && lg.service.is_none_or(|s| s == r.service)
                    && (f.is_empty() || r.message.to_lowercase().contains(&f) || r.component.to_lowercase().contains(&f))
            })
            .map(|(i, _)| i)
            .collect()
    }

    pub fn log_groups(&self) -> Vec<&crate::logs::Group> {
        let lg = &self.logs;
        let f = lg.filter.to_lowercase();
        let mut v: Vec<_> = lg
            .store
            .groups
            .values()
            .filter(|g| {
                g.key.level >= lg.min_level
                    && lg.service.is_none_or(|s| s == g.key.service)
                    && (f.is_empty()
                        || g.key.pattern.to_lowercase().contains(&f)
                        || g.key.component.to_lowercase().contains(&f)
                        || g.last_message.to_lowercase().contains(&f))
            })
            .collect();
        match lg.sort {
            GroupSort::LastSeen => v.sort_by_key(|g| std::cmp::Reverse(g.last)),
            GroupSort::Count => v.sort_by(|a, b| b.count.cmp(&a.count).then(b.last.cmp(&a.last))),
        }
        v
    }
}

/// What the library list holds, for labels.
fn noun(svc: ServiceId) -> &'static str {
    match svc {
        ServiceId::Radarr => "movies",
        ServiceId::Lidarr => "artists",
        _ => "series",
    }
}

/// `1, 2, 5` – or the first eight and a count when longer.
fn join_ids(v: &[i64]) -> String {
    let mut s: Vec<String> = v.iter().take(8).map(i64::to_string).collect();
    if v.len() > 8 {
        s.push(format!("… {} more", v.len() - 8));
    }
    s.join(", ")
}

/// Confirm text for deleting files: one line per file (first six), then the count and total.
fn describe_files(files: &[(String, crate::model::FileInfo)]) -> String {
    use crate::api::human_bytes;
    if let [(label, f)] = files {
        return format!("{label}: {} ({}, {})", f.path, f.quality, human_bytes(f.size));
    }
    let total: f64 = files.iter().map(|(_, f)| f.size).sum();
    let mut out = format!("{} files, {} in total:", files.len(), human_bytes(total));
    for (label, f) in files.iter().take(6) {
        out.push_str(&format!("\n  {label}: {} ({})", f.path, human_bytes(f.size)));
    }
    if files.len() > 6 {
        out.push_str(&format!("\n  … and {} more", files.len() - 6));
    }
    out
}

/// The library item a drill-down level belongs to (`None` for interactive search results).
fn depth_item(d: &Depth) -> Option<&LibItem> {
    match d {
        Depth::Seasons { item, .. } | Depth::Episodes { item, .. } | Depth::Albums { item, .. } | Depth::Tracks { item, .. } => Some(item),
        Depth::Releases { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::FileInfo;

    fn app() -> App {
        // As main does (see there for why ring); a second install in the process is refused.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let cfg = Arc::new(Config::default());
        let clients = Arc::new(Clients::build(&cfg));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let (_layer, flow) = flowmap::layer(&crate::telemetry::topology());
        let gfx = crate::gfx::Gfx::new(ratatui_image::picker::Picker::halfblocks(), crate::gfx::GfxMode::Text, None, vec![]);
        App::new(cfg, clients, tx, StatusSink::default(), std::env::temp_dir(), gfx, flow)
    }

    fn press(app: &mut App, c: char) {
        app.on_event(Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)));
    }

    /// Classic Colemak: n/e move, i/h go in and out of Media's levels, o edits in Config.
    #[test]
    fn keys_are_colemak() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _g = rt.enter();
        let mut a = app();
        assert_eq!(a.tab, Tab::Status);
        press(&mut a, 'n');
        press(&mut a, 'n');
        assert_eq!(a.dash.table.selected(), Some(2));
        press(&mut a, 'e');
        assert_eq!(a.dash.table.selected(), Some(1));
        for c in ['j', 'k'] {
            press(&mut a, c);
        }
        assert_eq!(a.dash.table.selected(), Some(1), "j and k no longer move");

        a.tab = Tab::Media;
        a.marks_mut().insert(7);
        press(&mut a, 'h');
        assert!(a.marks().is_empty(), "h is Esc on Media: it clears the marks first");

        a.tab = Tab::Config;
        let before = a.conf.idx;
        press(&mut a, 'i');
        assert_ne!(a.conf.idx, before, "i steps to the next service");
        press(&mut a, 'o');
        assert!(matches!(a.external, Some(External::Edit { .. })), "o opens the module in the editor");
    }

    fn file(id: i64, gib: f64) -> FileInfo {
        FileInfo { id, quality: "WEBDL-1080p".into(), size: gib * 1024f64.powi(3), path: format!("S01/e{id}.mkv") }
    }

    #[test]
    fn delete_text_lists_first_six_and_total() {
        let one = describe_files(&[("Monk S01E01".into(), file(1, 1.5))]);
        assert_eq!(one, "Monk S01E01: S01/e1.mkv (WEBDL-1080p, 1.5 GiB)");
        let many: Vec<_> = (1..=8).map(|i| (format!("E{i}"), file(i, 1.0))).collect();
        let t = describe_files(&many);
        assert!(t.starts_with("8 files, 8.0 GiB in total:"), "{t}");
        assert_eq!(t.lines().count(), 1 + 6 + 1);
        assert!(t.ends_with("… and 2 more"));
    }

    #[test]
    fn id_lists_cap_at_eight() {
        assert_eq!(join_ids(&[1, 2, 4]), "1, 2, 4");
        assert_eq!(join_ids(&(1..=10).collect::<Vec<_>>()), "1, 2, 3, 4, 5, 6, 7, 8, … 2 more");
    }

    #[test]
    fn empty_sum_is_zero_bytes() {
        assert_eq!(crate::api::human_bytes(std::iter::empty::<f64>().sum()), "0 B");
    }
}
