//! Jellyfin REST API.

use serde_json::Value;

use super::{json as j, ApiError, Http};
use crate::model::{Section, Summary};

#[derive(Clone)]
pub struct JellyfinClient {
    pub http: Http,
}

impl JellyfinClient {
    /// Status-view counters from `/Sessions` (active in the last 10 min): sessions, those with a
    /// `NowPlayingItem`, and those with a `TranscodingInfo`.
    #[tracing::instrument(skip(self), level = "debug", err(Display))]
    pub async fn counters(&self) -> Result<crate::metrics::Counters, ApiError> {
        let v: Value = self.http.get("/Sessions", &[("activeWithinSeconds", "600".into())]).await?;
        let s = j::arr(&v);
        let has = |k: &str| s.iter().filter(|x| x.get(k).is_some_and(|v| !v.is_null())).count();
        Ok(crate::metrics::Counters::Jellyfin { sessions: s.len(), playing: has("NowPlayingItem"), transcoding: has("TranscodingInfo") })
    }

    #[tracing::instrument(skip(self), err(Display))]
    pub async fn summary(&self) -> Result<Summary, ApiError> {
        let info: Value = self.http.get("/System/Info", &[]).await?;
        let sessions: Value = self.http.get("/Sessions", &[("activeWithinSeconds", "600".into())]).await?;
        let mut s = Section::new("Sessions active in last 10 min", &["user", "client", "device", "now playing"]);
        for se in j::arr(&sessions) {
            let np = se
                .get("NowPlayingItem")
                .map(|n| {
                    let series = j::s(n, "SeriesName");
                    if series.is_empty() { j::s(n, "Name") } else { format!("{series} – {}", j::s(n, "Name")) }
                })
                .unwrap_or_default();
            s.row(vec![j::s(se, "UserName"), j::s(se, "Client"), j::s(se, "DeviceName"), np]);
        }
        let mut st = Section::kv(
            "System info",
            vec![
                ("server name", j::s(&info, "ServerName")),
                ("version", j::s(&info, "Version")),
                ("restart pending", j::s(&info, "HasPendingRestart")),
                ("update available", j::s(&info, "HasUpdateAvailable")),
                ("log path", j::s(&info, "LogPath")),
            ],
        );
        st.rows.retain(|r| !r[1].is_empty());
        Ok(Summary { version: j::s(&info, "Version"), health_count: None, sections: vec![s, st] })
    }

    #[tracing::instrument(skip(self), err(Display))]
    pub async fn config_sections(&self) -> Result<Vec<Section>, ApiError> {
        let folders: Value = self.http.get("/Library/VirtualFolders", &[]).await?;
        let mut lib = Section::new("Libraries", &["name", "type", "locations", "refresh"]);
        for f in j::arr(&folders) {
            let locs = f
                .get("Locations")
                .map(j::arr)
                .unwrap_or(&[])
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            lib.row(vec![j::s(f, "Name"), j::s(f, "CollectionType"), locs, j::s(f, "RefreshStatus")]);
        }
        let tasks: Value = self.http.get("/ScheduledTasks", &[("isHidden", "false".into())]).await?;
        let mut ts = Section::new("Scheduled tasks", &["name", "state", "last result", "last end (UTC)"]);
        for t in j::arr(&tasks) {
            let last = t.get("LastExecutionResult").cloned().unwrap_or(Value::Null);
            ts.row(vec![j::s(t, "Name"), j::s(t, "State"), j::s(&last, "Status"), j::s(&last, "EndTimeUtc")]);
        }
        Ok(vec![lib, ts])
    }

    #[tracing::instrument(skip(self), err(Display))]
    pub async fn scan_libraries(&self) -> Result<String, ApiError> {
        self.http.post("/Library/Refresh", &serde_json::json!({})).await?;
        tracing::info!("library refresh requested");
        Ok("jellyfin: POST /Library/Refresh accepted".into())
    }
}
