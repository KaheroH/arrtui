//! Unit state from `systemctl`. Read-only; no D-Bus dependency.

use std::collections::HashMap;

use tokio::process::Command;

use crate::{model::Section, services::ServiceId, telemetry::current_trace_id};

#[derive(Clone, Debug, Default)]
pub struct UnitStatus {
    pub props: HashMap<String, String>,
}

impl UnitStatus {
    pub fn get(&self, k: &str) -> &str {
        self.props.get(k).map(String::as_str).unwrap_or("")
    }
}

#[derive(Clone, Debug)]
pub struct RelatedUnit {
    pub unit: String,
    pub load: String,
    pub active: String,
    pub sub: String,
    pub description: String,
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub main: HashMap<ServiceId, UnitStatus>,
    pub related: HashMap<ServiceId, Vec<RelatedUnit>>,
    pub timer: UnitStatus,
}

const PROPS: &str = "Id,ActiveState,SubState,Result,ActiveEnterTimestamp,NRestarts,MainPID,MemoryCurrent,NextElapseUSecRealtime,LastTriggerUSec";

#[tracing::instrument(level = "debug", fields(peer = "systemctl"))]
async fn run(args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new("systemctl");
    cmd.args(args).kill_on_drop(true);
    if let Some(t) = current_trace_id() {
        cmd.env("ARRTUI_TRACE_ID", t);
    }
    let out = cmd.output().await.map_err(|e| format!("spawning systemctl: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        tracing::warn!(?args, status = %out.status, stderr = %err, "systemctl failed");
        return Err(format!("systemctl {}: {} {}", args.first().unwrap_or(&""), out.status, err));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn parse_show(text: &str) -> Vec<UnitStatus> {
    text.split("\n\n")
        .filter(|b| !b.trim().is_empty())
        .map(|block| UnitStatus {
            props: block
                .lines()
                .filter_map(|l| l.split_once('='))
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        })
        .collect()
}

#[tracing::instrument(err(Display))]
pub async fn snapshot() -> Result<Snapshot, String> {
    let mut units: Vec<String> = ServiceId::ALL.iter().map(|s| s.unit()).collect();
    units.push("recyclarr.timer".into());
    let mut args = vec!["show", "--property", PROPS, "--"];
    args.extend(units.iter().map(String::as_str));
    let shown = parse_show(&run(&args).await?);

    let mut snap = Snapshot::default();
    for st in shown {
        let id = st.get("Id").to_string();
        if id == "recyclarr.timer" {
            snap.timer = st;
        } else if let Some(sid) = ServiceId::from_unit(&id) {
            snap.main.insert(sid, st);
        }
    }

    let patterns: Vec<String> = ServiceId::ALL.iter().map(|s| format!("{}*", s.name())).collect();
    let mut args = vec!["list-units", "--all", "--plain", "--no-legend", "--no-pager", "--"];
    args.extend(patterns.iter().map(String::as_str));
    for line in run(&args).await?.lines() {
        let mut parts = line.split_whitespace();
        let (Some(unit), Some(load), Some(active), Some(sub)) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let description = parts.collect::<Vec<_>>().join(" ");
        if let Some(sid) = ServiceId::from_unit(unit) {
            snap.related.entry(sid).or_default().push(RelatedUnit {
                unit: unit.into(),
                load: load.into(),
                active: active.into(),
                sub: sub.into(),
                description,
            });
        }
    }
    let failed: usize = snap.related.values().flatten().filter(|u| u.active == "failed").count();
    tracing::debug!(main = snap.main.len(), related = snap.related.values().map(Vec::len).sum::<usize>(), failed, "systemd snapshot");
    Ok(snap)
}

/// Every loaded unit belonging to a service other than its main `.service` (setup oneshots,
/// timers), by exact name, for journalctl.
#[tracing::instrument(err(Display))]
pub async fn related_units() -> Result<Vec<String>, String> {
    let patterns: Vec<String> = ServiceId::ALL.iter().map(|s| format!("{}-*", s.name())).collect();
    let mut args = vec!["list-units", "--all", "--plain", "--no-legend", "--no-pager", "--"];
    args.extend(patterns.iter().map(String::as_str));
    let mains: Vec<String> = ServiceId::ALL.iter().map(|s| s.unit()).collect();
    let units: Vec<String> = run(&args)
        .await?
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .filter(|u| ServiceId::from_unit(u).is_some() && !mains.iter().any(|m| m == u))
        .map(str::to_string)
        .collect();
    tracing::debug!(count = units.len(), "related units listed");
    Ok(units)
}

impl Snapshot {
    pub fn failed(&self, id: ServiceId) -> usize {
        self.related.get(&id).map(|v| v.iter().filter(|u| u.active == "failed").count()).unwrap_or(0)
    }

    pub fn sections(&self, id: ServiceId) -> Vec<Section> {
        let mut out = Vec::new();
        if let Some(st) = self.main.get(&id) {
            let mut s = Section::new(format!("systemctl show {}", id.unit()), &["property", "value"]);
            for k in PROPS.split(',') {
                let v = st.get(k);
                if !v.is_empty() && v != "[not set]" && !k.starts_with("NextElapse") && !k.starts_with("LastTrigger") {
                    s.row(vec![k.into(), v.into()]);
                }
            }
            out.push(s);
        }
        if id == ServiceId::Recyclarr {
            let mut s = Section::new("systemctl show recyclarr.timer", &["property", "value"]);
            for k in ["ActiveState", "SubState", "NextElapseUSecRealtime", "LastTriggerUSec", "Result"] {
                s.row(vec![k.into(), self.timer.get(k).into()]);
            }
            out.push(s);
        }
        if let Some(rel) = self.related.get(&id) {
            let mut s = Section::new("Related units", &["unit", "load", "active", "sub", "description"]);
            for u in rel {
                s.row(vec![u.unit.clone(), u.load.clone(), u.active.clone(), u.sub.clone(), u.description.clone()]);
            }
            out.push(s);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_show_blocks() {
        let t = "Id=a.service\nActiveState=active\n\nId=b.service\nActiveState=failed\n";
        let v = parse_show(t);
        assert_eq!(v.len(), 2);
        assert_eq!(v[1].get("ActiveState"), "failed");
    }
}
