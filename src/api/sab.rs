//! SABnzbd `/api?mode=...` endpoints.

use serde_json::Value;

use super::{human_bytes, json as j, ApiError, Http};
use crate::{
    model::{QueueRow, Section, Summary},
    services::ServiceId,
};

#[derive(Clone)]
pub struct SabClient {
    pub http: Http,
}

/// Keys whose values are never shown, whatever SABnzbd returns for them.
fn is_secret(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    k.contains("password") || k.contains("api_key") || k.contains("nzb_key") || k.contains("apikey") || k == "username"
}

impl SabClient {
    async fn mode(&self, mode: &str, extra: &[(&str, String)]) -> Result<Value, ApiError> {
        let mut q = vec![("mode", mode.to_string()), ("output", "json".to_string())];
        q.extend(extra.iter().cloned());
        self.http.get("/api", &q).await
    }

    #[tracing::instrument(skip(self), err(Display))]
    pub async fn summary(&self) -> Result<Summary, ApiError> {
        let version: Value = self
            .http
            .get_public("/api?mode=version&output=json")
            .await?;
        let q = self.mode("queue", &[("limit", "0".into())]).await?;
        let q = q.get("queue").cloned().unwrap_or(Value::Null);
        let s = Section::kv(
            "Queue",
            vec![
                ("status", j::s(&q, "status")),
                ("paused", j::s(&q, "paused")),
                ("speed", j::s(&q, "speed")),
                ("items", j::s(&q, "noofslots_total")),
                ("left", format!("{} MB", j::s(&q, "mbleft"))),
                ("time left", j::s(&q, "timeleft")),
                ("disk free (complete)", format!("{} GB", j::s(&q, "diskspace2"))),
                ("disk free (incomplete)", format!("{} GB", j::s(&q, "diskspace1"))),
            ],
        );
        let warnings = self.mode("warnings", &[]).await?;
        let mut w = Section::new("Warnings (mode=warnings)", &["time", "type", "text"]);
        for item in warnings.get("warnings").map(j::arr).unwrap_or(&[]) {
            match item {
                Value::String(s) => w.row(vec![String::new(), String::new(), s.clone()]),
                other => w.row(vec![j::s(other, "time"), j::s(other, "type"), j::s(other, "text")]),
            }
        }
        Ok(Summary {
            version: j::s(&version, "version"),
            health_count: Some(w.rows.len()),
            sections: vec![w, s],
        })
    }

    /// Status-view counters from `mode=queue`.
    #[tracing::instrument(skip(self), level = "debug", err(Display))]
    pub async fn counters(&self) -> Result<crate::metrics::Counters, ApiError> {
        let q = self.mode("queue", &[("limit", "0".into())]).await?;
        let q = q.get("queue").cloned().unwrap_or(Value::Null);
        let f = |k: &str| j::s(&q, k).parse::<f64>().unwrap_or(0.0);
        Ok(crate::metrics::Counters::Sab {
            status: j::s(&q, "status"),
            slots: j::i(&q, "noofslots_total").unwrap_or(0).max(0) as u64,
            left_mb: f("mbleft"),
            disk_free_gb: f("diskspace1"),
            disk_total_gb: f("diskspacetotal1"),
        })
    }

    /// Current download speed in KB/s (`mode=queue`, `kbpersec`), for the speed chart.
    #[tracing::instrument(skip(self), level = "debug", err(Display, level = "debug"))]
    pub async fn speed(&self) -> Result<f64, ApiError> {
        let q = self.mode("queue", &[("limit", "0".into())]).await?;
        Ok(q.get("queue").map(|q| j::s(q, "kbpersec")).and_then(|s| s.parse().ok()).unwrap_or(0.0))
    }

    #[tracing::instrument(skip(self), err(Display))]
    pub async fn queue(&self) -> Result<Vec<QueueRow>, ApiError> {
        let q = self.mode("queue", &[]).await?;
        let slots = q.get("queue").and_then(|q| q.get("slots")).map(j::arr).unwrap_or(&[]);
        let rows = slots
            .iter()
            .map(|s| QueueRow {
                source: ServiceId::Sabnzbd,
                title: j::s(s, "filename"),
                status: j::s(s, "status"),
                progress: j::s(s, "percentage").parse().ok(),
                left: format!("{} MB", j::s(s, "mbleft")),
                eta: j::s(s, "timeleft"),
                client: format!("cat={} prio={}", j::s(s, "cat"), j::s(s, "priority")),
                messages: vec![format!("nzo_id: {}", j::s(s, "nzo_id"))],
                item_id: None,
            })
            .collect::<Vec<_>>();
        tracing::debug!(slots = rows.len(), "sab queue fetched");
        Ok(rows)
    }

    #[tracing::instrument(skip(self), err(Display))]
    pub async fn history(&self) -> Result<Vec<QueueRow>, ApiError> {
        let h = self.mode("history", &[("limit", "50".into())]).await?;
        let slots = h.get("history").and_then(|q| q.get("slots")).map(j::arr).unwrap_or(&[]);
        let rows = slots
            .iter()
            .map(|s| {
                let completed = j::i(s, "completed")
                    .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
                    .map(|t| t.with_timezone(&chrono::Local).format("%m-%d %H:%M").to_string())
                    .unwrap_or_default();
                let mut messages = vec![format!("storage: {}", j::s(s, "storage"))];
                if !j::s(s, "fail_message").is_empty() {
                    messages.insert(0, format!("fail_message: {}", j::s(s, "fail_message")));
                }
                for line in s.get("stage_log").map(j::arr).unwrap_or(&[]) {
                    for act in line.get("actions").map(j::arr).unwrap_or(&[]) {
                        messages.push(format!("{}: {}", j::s(line, "name"), act.as_str().unwrap_or_default()));
                    }
                }
                QueueRow {
                    source: ServiceId::Sabnzbd,
                    title: j::s(s, "name"),
                    status: j::s(s, "status"),
                    progress: None,
                    left: j::f(s, "bytes").map(human_bytes).unwrap_or_default(),
                    eta: completed,
                    client: format!("cat={}", j::s(s, "category")),
                    messages,
                    item_id: None,
                }
            })
            .collect::<Vec<_>>();
        tracing::debug!(slots = rows.len(), "sab history fetched");
        Ok(rows)
    }

    #[tracing::instrument(skip(self), err(Display))]
    pub async fn set_paused(&self, pause: bool) -> Result<String, ApiError> {
        let v = self.mode(if pause { "pause" } else { "resume" }, &[]).await?;
        tracing::info!(pause, response = %v, "sab pause state changed");
        Ok(format!("sabnzbd: mode={} status={}", if pause { "pause" } else { "resume" }, j::s(&v, "status")))
    }

    #[tracing::instrument(skip(self), err(Display))]
    pub async fn config_sections(&self) -> Result<Vec<Section>, ApiError> {
        let c = self.mode("get_config", &[]).await?;
        let c = c.get("config").cloned().unwrap_or(Value::Null);
        let mut out = Vec::new();
        if let Some(misc) = c.get("misc").and_then(Value::as_object) {
            let wanted = [
                "download_dir", "complete_dir", "bandwidth_max", "bandwidth_perc", "cache_limit",
                "host", "port", "pre_check", "direct_unpack", "enable_par_cleanup",
            ];
            let mut s = Section::new("misc (subset)", &["key", "value"]);
            for k in wanted {
                if let Some(v) = misc.get(k) {
                    s.row(vec![k.into(), v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())]);
                }
            }
            out.push(s);
        }
        let mut s = Section::new("Servers", &["name", "host", "port", "ssl", "conns", "prio", "enabled"]);
        for sv in c.get("servers").map(j::arr).unwrap_or(&[]) {
            s.row(vec![
                j::s(sv, "displayname"),
                j::s(sv, "host"),
                j::s(sv, "port"),
                j::s(sv, "ssl"),
                j::s(sv, "connections"),
                j::s(sv, "priority"),
                j::s(sv, "enable"),
            ]);
        }
        out.push(s);
        let mut s = Section::new("Categories", &["name", "dir", "priority", "pp", "script"]);
        for cat in c.get("categories").map(j::arr).unwrap_or(&[]) {
            s.row(vec![j::s(cat, "name"), j::s(cat, "dir"), j::s(cat, "priority"), j::s(cat, "pp"), j::s(cat, "script")]);
        }
        out.push(s);
        for sec in &mut out {
            for row in &mut sec.rows {
                if row.len() == 2 && is_secret(&row[0]) {
                    row[1] = "<hidden>".into();
                }
            }
        }
        Ok(out)
    }
}
