//! Journald records for every service, normalised to one shape and grouped by message pattern.
//!
//! Source: `journalctl -o json --follow`, given explicit unit names. Two streams run: the main
//! service units, and nixflix's `<name>-*` setup oneshots (listed by systemctl). Globs in `-u`
//! made journalctl take ~20 s on a 4 GB journal versus ~0.3 s for explicit names. Levels come from the app's own line prefix when it has one,
//! else from journald's PRIORITY. The record keeps which one was used (`level_source`).

use std::{
    collections::{HashMap, VecDeque},
    process::Stdio,
    sync::LazyLock,
    time::{Duration, Instant},
};

use chrono::{DateTime, Local, TimeZone};
use regex::Regex;
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    sync::mpsc::UnboundedSender,
};

use crate::{app::Msg, services::ServiceId, telemetry::current_trace_id};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
    Fatal,
}

impl Level {
    pub const ALL: [Level; 6] = [Level::Trace, Level::Debug, Level::Info, Level::Warn, Level::Error, Level::Fatal];

    pub fn label(self) -> &'static str {
        match self {
            Level::Trace => "TRC",
            Level::Debug => "DBG",
            Level::Info => "INF",
            Level::Warn => "WRN",
            Level::Error => "ERR",
            Level::Fatal => "FTL",
        }
    }

    fn parse(s: &str) -> Option<Level> {
        Some(match s.to_ascii_lowercase().as_str() {
            "trace" | "vrb" | "verbose" | "trc" => Level::Trace,
            "debug" | "dbg" => Level::Debug,
            "info" | "inf" | "information" => Level::Info,
            "warn" | "wrn" | "warning" => Level::Warn,
            "error" | "err" => Level::Error,
            "fatal" | "ftl" | "critical" | "crit" => Level::Fatal,
            _ => return None,
        })
    }

    /// syslog priority (0 emerg … 7 debug).
    fn from_priority(p: u8) -> Level {
        match p {
            0..=2 => Level::Fatal,
            3 => Level::Error,
            4 => Level::Warn,
            5 | 6 => Level::Info,
            _ => Level::Debug,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LevelSource {
    /// Parsed from the app's line prefix (`[Warn]`, `[WRN]`, `::WARNING::`, ...).
    Line,
    /// Inherited from the preceding line of the same unit (stack traces, continuation lines).
    Continuation,
    /// journald PRIORITY field.
    Priority,
}

#[derive(Clone, Debug)]
pub struct Record {
    pub ts: DateTime<Local>,
    pub service: ServiceId,
    pub unit: String,
    pub pid: String,
    pub level: Level,
    pub level_source: LevelSource,
    pub component: String,
    pub message: String,
}

static ANSI: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[[0-9;]*m").unwrap());
/// Servarr: `[Info] RssSyncService: Starting RSS Sync`
static ARR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[(Trace|Debug|Info|Warn|Error|Fatal)\]\s+([^:]+?):\s?(.*)$").unwrap());
/// Jellyfin (Serilog): `[16:41:08] [INF] [36] Some.Logger: message`
static SERILOG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:\[\d{2}:\d{2}:\d{2}\]\s+)?\[(VRB|DBG|INF|WRN|ERR|FTL)\]\s+(?:\[\d+\]\s+)?(?:([\w.`<>\[\]]+):\s)?(.*)$").unwrap()
});
/// SABnzbd: `2026-12-19 16:33:39,540::INFO::[nzbqueue:241] Saving queue`
static SAB: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\S+ \S+::(DEBUG|INFO|WARNING|ERROR|CRITICAL)::\[([^\]]+)\]\s?(.*)$").unwrap()
});
/// Seerr (winston): `2026-12-20T00:21:00.009Z [debug][Jobs]: Starting scheduled job`
static WINSTON: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\S+\s+\[(\w+)\]\[([^\]]+)\]:\s?(.*)$").unwrap());

struct Parsed {
    level: Level,
    component: String,
    message: String,
}

fn parse_line(service: ServiceId, msg: &str) -> Option<Parsed> {
    let caps = match service {
        ServiceId::Sabnzbd => SAB.captures(msg),
        ServiceId::Seerr => WINSTON.captures(msg),
        ServiceId::Jellyfin | ServiceId::Recyclarr => SERILOG.captures(msg),
        _ => ARR.captures(msg),
    }
    .or_else(|| ARR.captures(msg))
    .or_else(|| SERILOG.captures(msg))?;
    Some(Parsed {
        level: Level::parse(caps.get(1)?.as_str())?,
        component: caps.get(2).map(|m| m.as_str().to_string()).unwrap_or_default(),
        message: caps.get(3).map(|m| m.as_str().to_string()).unwrap_or_default(),
    })
}

fn message_of(v: &Value) -> String {
    match v.get("MESSAGE") {
        Some(Value::String(s)) => s.clone(),
        // journald emits non-UTF-8 messages as a byte array.
        Some(Value::Array(bytes)) => {
            let b: Vec<u8> = bytes.iter().filter_map(|x| x.as_u64().map(|n| n as u8)).collect();
            String::from_utf8_lossy(&b).into_owned()
        }
        _ => String::new(),
    }
}

/// Turns journald JSON lines into records, remembering the last parsed level per unit.
#[derive(Default)]
pub struct Parser {
    last: HashMap<String, (DateTime<Local>, Level, String)>,
}

impl Parser {
    pub fn parse(&mut self, line: &str) -> Option<Record> {
        let v: Value = serde_json::from_str(line).ok()?;
        let unit = v.get("_SYSTEMD_UNIT").and_then(Value::as_str).unwrap_or("").to_string();
        let unit = if unit.is_empty() {
            v.get("UNIT").and_then(Value::as_str).unwrap_or("").to_string()
        } else {
            unit
        };
        let service = ServiceId::from_unit(&unit)?;
        let us: i64 = v.get("__REALTIME_TIMESTAMP")?.as_str()?.parse().ok()?;
        let ts = Local.timestamp_micros(us).single()?;
        let raw = ANSI.replace_all(&message_of(&v), "").into_owned();
        let priority: u8 = v.get("PRIORITY").and_then(Value::as_str).and_then(|p| p.parse().ok()).unwrap_or(6);
        let pid = v.get("_PID").and_then(Value::as_str).unwrap_or("").to_string();

        let (level, level_source, component, message) = if let Some(p) = parse_line(service, &raw) {
            self.last.insert(unit.clone(), (ts, p.level, p.component.clone()));
            (p.level, LevelSource::Line, p.component, p.message)
        } else if let Some((prev_ts, lvl, comp)) = self
            .last
            .get(&unit)
            .filter(|(t, lvl, _)| (ts - *t).num_milliseconds().abs() < 50 && *lvl >= Level::Warn)
            .cloned()
        {
            let _ = prev_ts;
            (lvl, LevelSource::Continuation, comp, raw)
        } else {
            let ident = v.get("SYSLOG_IDENTIFIER").and_then(Value::as_str).unwrap_or("").to_string();
            (Level::from_priority(priority), LevelSource::Priority, ident, raw)
        };
        Some(Record { ts, service, unit, pid, level, level_source, component, message })
    }
}

static FP_RULES: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    [
        (r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}", "<guid>"),
        (r"https?://\S+", "<url>"),
        (r"(?:/[^\s/\]\[\)'\x22]+)+/?", "<path>"),
        (r"\x22[^\x22]*\x22", "<str>"),
        (r"'[^']*'", "<str>"),
        (r"\b[0-9a-fA-F]{12,}\b", "<hex>"),
        (r"\b\d+(?:[.,:]\d+)*\b", "<n>"),
    ]
    .into_iter()
    .map(|(r, t)| (Regex::new(r).unwrap(), t))
    .collect()
});

/// The message with variable parts (numbers, paths, GUIDs, quoted strings) replaced by tokens.
pub fn fingerprint(msg: &str) -> String {
    let mut s: String = msg.chars().take(400).collect();
    for (re, tok) in FP_RULES.iter() {
        s = re.replace_all(&s, *tok).into_owned();
    }
    s
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct GroupKey {
    pub service: ServiceId,
    pub level: Level,
    pub component: String,
    pub pattern: String,
}

#[derive(Clone, Debug)]
pub struct Group {
    pub key: GroupKey,
    pub count: u64,
    pub first: DateTime<Local>,
    pub last: DateTime<Local>,
    pub units: Vec<String>,
    pub last_message: String,
}

pub struct Store {
    pub records: VecDeque<Record>,
    pub groups: HashMap<GroupKey, Group>,
    pub cap: usize,
    pub evicted: u64,
    pub source_error: Option<String>,
    unsorted: bool,
}

impl Store {
    pub fn new(cap: usize) -> Self {
        Self { records: VecDeque::with_capacity(cap), groups: HashMap::new(), cap, evicted: 0, source_error: None, unsorted: false }
    }

    pub fn push(&mut self, r: Record) {
        let key = GroupKey {
            service: r.service,
            level: r.level,
            component: r.component.clone(),
            pattern: fingerprint(&r.message),
        };
        let g = self.groups.entry(key.clone()).or_insert_with(|| Group {
            key,
            count: 0,
            first: r.ts,
            last: r.ts,
            units: Vec::new(),
            last_message: String::new(),
        });
        g.count += 1;
        g.first = g.first.min(r.ts);
        g.last = g.last.max(r.ts);
        if !g.units.contains(&r.unit) {
            g.units.push(r.unit.clone());
        }
        g.last_message = r.message.clone();
        if self.records.len() == self.cap {
            self.records.pop_front();
            self.evicted += 1;
        }
        let out_of_order = self.records.back().is_some_and(|b| b.ts > r.ts);
        self.records.push_back(r);
        if out_of_order {
            self.unsorted = true;
        }
    }

    /// Two journal streams interleave; restore time order once per batch if needed.
    pub fn settle(&mut self) {
        if self.unsorted {
            self.records.make_contiguous().sort_by_key(|r| r.ts);
            self.unsorted = false;
        }
    }
}

/// Stream journald for `units` into the app until the process exits. Sends batches.
#[tracing::instrument(skip(tx, units), fields(peer = "journald", units = units.len()))]
pub async fn stream(label: &'static str, units: Vec<String>, history_lines: u32, tx: UnboundedSender<Msg>) {
    if units.is_empty() {
        tracing::info!("no units to follow");
        return;
    }
    let mut cmd = Command::new("journalctl");
    cmd.args(["-o", "json", "--follow", "--no-pager", "--lines"])
        .arg(history_lines.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for u in &units {
        cmd.arg("-u").arg(u);
    }
    if let Some(t) = current_trace_id() {
        cmd.env("ARRTUI_TRACE_ID", t);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error = %e, "could not spawn journalctl");
            let _ = tx.send(Msg::LogSourceEnded(format!("{label}: spawning journalctl: {e}")));
            return;
        }
    };
    tracing::info!(pid = ?child.id(), history_lines, "journalctl started");
    let stdout = child.stdout.take().expect("stdout piped");
    let stderr = child.stderr.take().expect("stderr piped");
    let mut lines = BufReader::new(stdout).lines();
    let mut parser = Parser::default();
    let mut batch = Vec::new();
    let mut last_flush = Instant::now();
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    let (mut total, mut skipped) = (0u64, 0u64);
    loop {
        tokio::select! {
            line = lines.next_line() => match line {
                Ok(Some(l)) => {
                    total += 1;
                    match parser.parse(&l) {
                        Some(r) => batch.push(r),
                        None => skipped += 1,
                    }
                    if batch.len() >= 1000 {
                        let _ = tx.send(Msg::LogBatch(std::mem::take(&mut batch)));
                        last_flush = Instant::now();
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    tracing::error!(error = %e, "reading journalctl output");
                    break;
                }
            },
            _ = tick.tick() => {
                if !batch.is_empty() && last_flush.elapsed() >= Duration::from_millis(200) {
                    tracing::trace!(records = batch.len(), total, skipped, "log batch flushed");
                    if tx.send(Msg::LogBatch(std::mem::take(&mut batch))).is_err() {
                        break;
                    }
                    last_flush = Instant::now();
                }
            }
        }
    }
    let mut err = String::new();
    let _ = tokio::io::AsyncReadExt::read_to_string(&mut BufReader::new(stderr), &mut err).await;
    let status = child.wait().await.map(|s| s.to_string()).unwrap_or_else(|e| e.to_string());
    tracing::warn!(%status, stderr = %err.trim(), total, skipped, "journalctl exited");
    let _ = tx.send(Msg::LogSourceEnded(format!("{label}: journalctl exited ({status}) {}", err.trim())));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn j(unit: &str, msg: &str, prio: u8, us: i64) -> String {
        serde_json::json!({
            "_SYSTEMD_UNIT": unit, "MESSAGE": msg, "PRIORITY": prio.to_string(),
            "__REALTIME_TIMESTAMP": us.to_string(), "_PID": "1"
        })
        .to_string()
    }

    #[test]
    fn parses_each_format() {
        let mut p = Parser::default();
        let r = p.parse(&j("sonarr.service", "[Warn] RssSyncService: boom", 6, 1)).unwrap();
        assert_eq!((r.level, r.component.as_str(), r.message.as_str()), (Level::Warn, "RssSyncService", "boom"));

        let r = p
            .parse(&j("jellyfin.service", "[16:41:08] [ERR] [36] Jellyfin.Server.X: bad", 6, 1))
            .unwrap();
        assert_eq!((r.level, r.component.as_str()), (Level::Error, "Jellyfin.Server.X"));

        let r = p
            .parse(&j("sabnzbd.service", "2026-12-19 16:33:39,540::WARNING::[nzbqueue:241] Saving queue", 6, 1))
            .unwrap();
        assert_eq!((r.level, r.component.as_str(), r.message.as_str()), (Level::Warn, "nzbqueue:241", "Saving queue"));

        let r = p
            .parse(&j("seerr.service", "2026-12-20T00:21:00.009Z [\x1b[34mdebug\x1b[39m][Jobs]: Starting", 6, 1))
            .unwrap();
        assert_eq!((r.level, r.component.as_str()), (Level::Debug, "Jobs"));

        let r = p.parse(&j("recyclarr.service", "[INF] sonarr_anime: Completed", 6, 1)).unwrap();
        assert_eq!(r.level, Level::Info);

        let r = p.parse(&j("sonarr-setup.service", "Configuration updated successfully", 3, 1)).unwrap();
        assert_eq!((r.service, r.level, r.level_source), (ServiceId::Sonarr, Level::Error, LevelSource::Priority));
    }

    #[test]
    fn continuation_inherits_warn_level() {
        let mut p = Parser::default();
        p.parse(&j("radarr.service", "[Error] ImportService: failed", 6, 1_000)).unwrap();
        let r = p.parse(&j("radarr.service", "   at Foo.Bar()", 6, 2_000)).unwrap();
        assert_eq!((r.level, r.level_source), (Level::Error, LevelSource::Continuation));
    }

    #[test]
    fn fingerprint_masks_variables() {
        assert_eq!(
            fingerprint("Moved job 20d25f4f-6279-4fb1-a3d3-11b1252620a8 to archive"),
            "Moved job <guid> to archive"
        );
        assert_eq!(
            fingerprint("Reports found: 100, Reports grabbed: 0"),
            "Reports found: <n>, Reports grabbed: <n>"
        );
        assert_eq!(fingerprint("Import /data/media/tv/X (2022)/a.mkv failed"), "Import <path> (<n>)<path> failed");
    }

    #[test]
    fn store_groups_and_caps() {
        let mut s = Store::new(2);
        let mut p = Parser::default();
        for i in 0..3 {
            s.push(p.parse(&j("sonarr.service", &format!("[Info] X: item {i}"), 6, i)).unwrap());
        }
        assert_eq!(s.records.len(), 2);
        assert_eq!(s.evicted, 1);
        assert_eq!(s.groups.len(), 1);
        assert_eq!(s.groups.values().next().unwrap().count, 3);
    }
}
