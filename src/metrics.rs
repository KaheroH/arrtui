//! Resource and counter metrics for the Status view, kept in memory since arrtui started.
//!
//! - Units: systemd cgroup accounting from `systemctl show` (CPUUsageNSec, MemoryCurrent,
//!   MemoryPeak, IOReadBytes, IOWriteBytes, IPIngressBytes, IPEgressBytes, TasksCurrent,
//!   NRestarts). See systemd.resource-control(5).
//! - Host: /proc/stat, /proc/meminfo, /proc/loadavg (proc(5)), statvfs(3) on the configured
//!   paths, and amdgpu's `gpu_busy_percent` / `vcn_busy_percent` under /sys/class/drm/card*/device.
//! - Counters: each service's API (queue, wanted, root folders, indexer stats, sessions).
//!
//! Counters that only grow (CPU time, bytes) become rates from consecutive samples. A drop
//! (the unit restarted and its counters reset) gives a 0 for that interval.

use std::{
    collections::{HashMap, VecDeque},
    time::{Duration, Instant},
};

use chrono::{DateTime, Local};
use tokio::process::Command;

use crate::{services::ServiceId, telemetry::current_trace_id};

/// Units and host are sampled this often (one `systemctl show`, a few /proc and sysfs reads).
pub const SAMPLE_EVERY: Duration = Duration::from_secs(5);
/// API counters are fetched this often (several HTTP requests per service).
pub const COUNTERS_EVERY: Duration = Duration::from_secs(60);
/// Samples kept: one hour.
pub const KEEP: usize = 3600 / 5;

const PROPS: &str = "Id,CPUUsageNSec,MemoryCurrent,MemoryPeak,IOReadBytes,IOWriteBytes,IPIngressBytes,IPEgressBytes,TasksCurrent,NRestarts";

/// Raw cgroup counters of one unit. `None` where systemd reports `[not set]` (accounting off).
#[derive(Clone, Debug, Default)]
pub struct UnitRaw {
    pub cpu_ns: Option<u64>,
    pub mem: Option<u64>,
    pub mem_peak: Option<u64>,
    pub io_r: Option<u64>,
    pub io_w: Option<u64>,
    pub ip_in: Option<u64>,
    pub ip_out: Option<u64>,
    pub tasks: Option<u64>,
    pub restarts: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct FsUse {
    /// Every configured path on this filesystem (same `st_dev`).
    pub paths: Vec<String>,
    pub free: u64,
    pub total: u64,
}

#[derive(Clone, Debug)]
pub struct GpuUse {
    pub card: String,
    /// `PCI_SLOT_NAME` from the device's uevent (look it up with `lspci -s`).
    pub pci: String,
    pub busy: Option<f64>,
    pub vcn: Option<f64>,
}

#[derive(Clone, Debug, Default)]
pub struct HostRaw {
    pub name: String,
    /// /proc/stat `cpu` line: busy and total jiffies (busy = total − idle − iowait).
    pub cpu_busy: u64,
    pub cpu_total: u64,
    pub threads: usize,
    pub mem_total: u64,
    pub mem_avail: u64,
    pub load: [f64; 3],
    pub fs: Vec<FsUse>,
    pub gpus: Vec<GpuUse>,
}

#[derive(Clone, Debug)]
pub struct Sample {
    pub at: Instant,
    pub wall: DateTime<Local>,
    pub units: HashMap<ServiceId, UnitRaw>,
    pub host: HostRaw,
}

#[derive(Clone, Debug)]
pub struct IndexerStat {
    pub name: String,
    pub queries: u64,
    pub grabs: u64,
    pub failed_queries: u64,
    pub failed_grabs: u64,
    pub avg_ms: u64,
}

/// Per-service counters from its API.
#[derive(Clone, Debug)]
pub enum Counters {
    Arr { queue: u64, missing: u64, cutoff: u64, roots: Vec<(String, u64, u64)> },
    Prowlarr(Vec<IndexerStat>),
    Sab { status: String, slots: u64, left_mb: f64, disk_free_gb: f64, disk_total_gb: f64 },
    Jellyfin { sessions: usize, playing: usize, transcoding: usize },
}

/// Everything sampled since start.
#[derive(Default)]
pub struct Metrics {
    pub samples: VecDeque<Sample>,
    pub counters: HashMap<ServiceId, (DateTime<Local>, Result<Counters, String>)>,
    /// The first successful counters per service, for "since arrtui start" differences.
    pub first: HashMap<ServiceId, (DateTime<Local>, Counters)>,
}

impl Metrics {
    pub fn push(&mut self, s: Sample) {
        if self.samples.len() == KEEP {
            self.samples.pop_front();
        }
        self.samples.push_back(s);
    }

    pub fn set_counters(&mut self, id: ServiceId, r: Result<Counters, String>) {
        let now = Local::now();
        if let Ok(c) = &r {
            self.first.entry(id).or_insert_with(|| (now, c.clone()));
        }
        self.counters.insert(id, (now, r));
    }

    pub fn last(&self) -> Option<&Sample> {
        self.samples.back()
    }
}

/// Rates of one unit, one value per sample interval.
#[derive(Clone, Debug, Default)]
pub struct UnitSeries {
    /// Percent of one core (as `systemd-cgtop` and `top` show it).
    pub cpu: Vec<f64>,
    /// Bytes (MemoryCurrent at each sample, not a rate).
    pub mem: Vec<f64>,
    pub net_in: Vec<f64>,
    pub net_out: Vec<f64>,
    pub disk_r: Vec<f64>,
    pub disk_w: Vec<f64>,
}

#[derive(Clone, Debug, Default)]
pub struct HostSeries {
    /// Percent of all threads.
    pub cpu: Vec<f64>,
    /// Bytes used (MemTotal − MemAvailable).
    pub mem: Vec<f64>,
    /// Per card: (card, busy %, vcn %).
    pub gpus: Vec<(String, Vec<f64>, Vec<f64>)>,
}

#[derive(Clone, Debug, Default)]
pub struct AllSeries {
    pub units: HashMap<ServiceId, UnitSeries>,
    pub host: HostSeries,
}

/// Per-second rate between two counter readings; a drop (counter reset) is 0.
fn rate(a: Option<u64>, b: Option<u64>, secs: f64) -> f64 {
    match (a, b) {
        (Some(a), Some(b)) if b >= a && secs > 0.0 => (b - a) as f64 / secs,
        _ => 0.0,
    }
}

pub fn series(samples: &VecDeque<Sample>) -> AllSeries {
    let mut out = AllSeries::default();
    let pairs: Vec<(&Sample, &Sample)> = samples.iter().zip(samples.iter().skip(1)).collect();
    for id in ServiceId::ALL {
        let mut s = UnitSeries::default();
        for (a, b) in &pairs {
            let (Some(ua), Some(ub)) = (a.units.get(&id), b.units.get(&id)) else { continue };
            let secs = b.at.duration_since(a.at).as_secs_f64();
            s.cpu.push(rate(ua.cpu_ns, ub.cpu_ns, secs) / 1e9 * 100.0);
            s.mem.push(ub.mem.unwrap_or(0) as f64);
            s.net_in.push(rate(ua.ip_in, ub.ip_in, secs));
            s.net_out.push(rate(ua.ip_out, ub.ip_out, secs));
            s.disk_r.push(rate(ua.io_r, ub.io_r, secs));
            s.disk_w.push(rate(ua.io_w, ub.io_w, secs));
        }
        if !s.cpu.is_empty() {
            out.units.insert(id, s);
        }
    }
    for (a, b) in &pairs {
        let (ha, hb) = (&a.host, &b.host);
        let total = hb.cpu_total.saturating_sub(ha.cpu_total);
        let busy = hb.cpu_busy.saturating_sub(ha.cpu_busy);
        out.host.cpu.push(if total > 0 { busy as f64 / total as f64 * 100.0 } else { 0.0 });
        out.host.mem.push(hb.mem_total.saturating_sub(hb.mem_avail) as f64);
    }
    if let Some(last) = samples.back() {
        for g in &last.host.gpus {
            let pick = |f: fn(&GpuUse) -> Option<f64>| -> Vec<f64> {
                samples.iter().skip(1).map(|s| s.host.gpus.iter().find(|x| x.card == g.card).and_then(f).unwrap_or(0.0)).collect()
            };
            out.host.gpus.push((g.card.clone(), pick(|x| x.busy), pick(|x| x.vcn)));
        }
    }
    out
}

fn num(v: &str) -> Option<u64> {
    v.trim().parse().ok().filter(|n| *n != u64::MAX)
}

fn parse_units(text: &str) -> HashMap<ServiceId, UnitRaw> {
    let mut out = HashMap::new();
    for block in text.split("\n\n").filter(|b| !b.trim().is_empty()) {
        let p: HashMap<&str, &str> = block.lines().filter_map(|l| l.split_once('=')).collect();
        let Some(id) = p.get("Id").and_then(|u| ServiceId::from_unit(u)) else { continue };
        let g = |k: &str| p.get(k).and_then(|v| num(v));
        out.insert(
            id,
            UnitRaw {
                cpu_ns: g("CPUUsageNSec"),
                mem: g("MemoryCurrent"),
                mem_peak: g("MemoryPeak"),
                io_r: g("IOReadBytes"),
                io_w: g("IOWriteBytes"),
                ip_in: g("IPIngressBytes"),
                ip_out: g("IPEgressBytes"),
                tasks: g("TasksCurrent"),
                restarts: g("NRestarts"),
            },
        );
    }
    out
}

/// `cpu  user nice system idle iowait irq softirq steal ...` → (busy, total, threads).
fn parse_stat(text: &str) -> Option<(u64, u64, usize)> {
    let line = text.lines().find(|l| l.starts_with("cpu "))?;
    let v: Vec<u64> = line.split_whitespace().skip(1).take(8).filter_map(|x| x.parse().ok()).collect();
    if v.len() < 5 {
        return None;
    }
    let total: u64 = v.iter().sum();
    let idle = v[3] + v[4];
    let threads = text.lines().filter(|l| l.starts_with("cpu") && l.as_bytes().get(3).is_some_and(u8::is_ascii_digit)).count();
    Some((total - idle, total, threads))
}

/// (MemTotal, MemAvailable) in bytes.
fn parse_meminfo(text: &str) -> (u64, u64) {
    let kb = |k: &str| {
        text.lines()
            .find(|l| l.starts_with(k))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0)
            * 1024
    };
    (kb("MemTotal:"), kb("MemAvailable:"))
}

fn statvfs(path: &str) -> Option<(u64, u64)> {
    let c = std::ffi::CString::new(path).ok()?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a valid NUL-terminated path and `s` is a properly sized out-parameter.
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return None;
    }
    // The field types are c_ulong / fsblkcnt_t: u64 here, narrower on other targets.
    #[allow(clippy::unnecessary_cast)]
    let f = s.f_frsize as u64;
    #[allow(clippy::unnecessary_cast)]
    Some((s.f_bavail as u64 * f, s.f_blocks as u64 * f))
}

fn filesystems(paths: &[String]) -> Vec<FsUse> {
    use std::os::unix::fs::MetadataExt;
    let mut out: Vec<(u64, FsUse)> = Vec::new();
    for p in paths {
        let Ok(dev) = std::fs::metadata(p).map(|m| m.dev()) else { continue };
        if let Some((_, fs)) = out.iter_mut().find(|(d, _)| *d == dev) {
            fs.paths.push(p.clone());
            continue;
        }
        if let Some((free, total)) = statvfs(p) {
            out.push((dev, FsUse { paths: vec![p.clone()], free, total }));
        }
    }
    out.into_iter().map(|(_, f)| f).collect()
}

fn gpus() -> Vec<GpuUse> {
    let Ok(rd) = std::fs::read_dir("/sys/class/drm") else { return vec![] };
    let mut out: Vec<GpuUse> = rd
        .filter_map(Result::ok)
        .filter_map(|e| {
            let card = e.file_name().to_string_lossy().into_owned();
            let n = card.strip_prefix("card")?;
            if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let dev = e.path().join("device");
            let read = |f: &str| std::fs::read_to_string(dev.join(f)).ok();
            let busy = read("gpu_busy_percent").and_then(|v| v.trim().parse().ok());
            let vcn = read("vcn_busy_percent").and_then(|v| v.trim().parse().ok());
            if busy.is_none() && vcn.is_none() {
                return None;
            }
            let pci = read("uevent")
                .and_then(|u| u.lines().find_map(|l| l.strip_prefix("PCI_SLOT_NAME=").map(str::to_string)))
                .unwrap_or_default();
            Some(GpuUse { card, pci, busy, vcn })
        })
        .collect();
    out.sort_by(|a, b| a.card.cmp(&b.card));
    out
}

/// One sample of every unit and the host.
#[tracing::instrument(skip(fs_paths), fields(peer = "systemctl"), err(Display))]
pub async fn sample(fs_paths: &[String]) -> Result<Sample, String> {
    let mut cmd = Command::new("systemctl");
    let units: Vec<String> = ServiceId::ALL.iter().map(|s| s.unit()).collect();
    cmd.args(["show", "--property", PROPS, "--"]).args(&units).kill_on_drop(true);
    if let Some(t) = current_trace_id() {
        cmd.env("ARRTUI_TRACE_ID", t);
    }
    let out = cmd.output().await.map_err(|e| format!("spawning systemctl: {e}"))?;
    if !out.status.success() {
        return Err(format!("systemctl show: {} {}", out.status, String::from_utf8_lossy(&out.stderr).trim()));
    }
    let units = parse_units(&String::from_utf8_lossy(&out.stdout));

    let read = |p: &str| std::fs::read_to_string(p).unwrap_or_default();
    let (cpu_busy, cpu_total, threads) = parse_stat(&read("/proc/stat")).unwrap_or_default();
    let (mem_total, mem_avail) = parse_meminfo(&read("/proc/meminfo"));
    let la: Vec<f64> = read("/proc/loadavg").split_whitespace().take(3).filter_map(|x| x.parse().ok()).collect();
    let host = HostRaw {
        name: read("/proc/sys/kernel/hostname").trim().to_string(),
        cpu_busy,
        cpu_total,
        threads,
        mem_total,
        mem_avail,
        load: [la.first().copied().unwrap_or(0.0), la.get(1).copied().unwrap_or(0.0), la.get(2).copied().unwrap_or(0.0)],
        fs: filesystems(fs_paths),
        gpus: gpus(),
    };
    let unset: Vec<&str> = units
        .iter()
        .filter(|(_, u)| u.cpu_ns.is_none() || u.ip_in.is_none() || u.io_r.is_none())
        .map(|(id, _)| id.name())
        .collect();
    tracing::trace!(units = units.len(), ?unset, gpus = host.gpus.len(), filesystems = host.fs.len(), "metrics sample");
    Ok(Sample { at: Instant::now(), wall: Local::now(), units, host })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(base: Instant, secs: u64, cpu_ns: u64, ip_in: u64) -> Sample {
        let mut units = HashMap::new();
        units.insert(ServiceId::Sonarr, UnitRaw { cpu_ns: Some(cpu_ns), ip_in: Some(ip_in), mem: Some(100), ..Default::default() });
        Sample {
            at: base + Duration::from_secs(secs),
            wall: Local::now(),
            units,
            host: HostRaw { cpu_busy: secs * 10, cpu_total: secs * 40, ..Default::default() },
        }
    }

    #[test]
    fn rates_from_counters_and_reset_is_zero() {
        let b = Instant::now();
        let v: VecDeque<Sample> = [s(b, 0, 0, 0), s(b, 5, 2_500_000_000, 5000), s(b, 10, 1_000, 0)].into();
        let a = series(&v);
        let u = &a.units[&ServiceId::Sonarr];
        assert_eq!(u.cpu, vec![50.0, 0.0]); // 2.5 s CPU over 5 s = 50 % of one core; then a reset
        assert_eq!(u.net_in, vec![1000.0, 0.0]);
        assert_eq!(a.host.cpu, vec![25.0, 25.0]);
    }

    #[test]
    fn parses_proc_files() {
        let stat = "cpu  10 0 10 70 10 0 0 0 0 0\ncpu0 5 0 5 35 5 0 0 0 0 0\ncpu1 5 0 5 35 5 0 0 0 0 0\nintr 1\n";
        assert_eq!(parse_stat(stat), Some((20, 100, 2)));
        assert_eq!(parse_meminfo("MemTotal:  1000 kB\nMemFree: 1 kB\nMemAvailable:   250 kB\n"), (1_024_000, 256_000));
    }

    #[test]
    fn unset_properties_are_none() {
        let u = parse_units("Id=sonarr.service\nCPUUsageNSec=[not set]\nMemoryCurrent=42\nIPIngressBytes=18446744073709551615\n");
        let r = &u[&ServiceId::Sonarr];
        assert_eq!((r.cpu_ns, r.mem, r.ip_in), (None, Some(42), None));
    }
}
