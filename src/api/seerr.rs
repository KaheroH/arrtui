//! Seerr (Overseerr/Jellyseerr lineage) API: status and request counts only.

use serde_json::Value;

use super::{json as j, ApiError, Http};
use crate::model::{Section, Summary};

#[derive(Clone)]
pub struct SeerrClient {
    pub http: Http,
}

impl SeerrClient {
    #[tracing::instrument(skip(self), err(Display))]
    pub async fn summary(&self) -> Result<Summary, ApiError> {
        let status: Value = self.http.get_public("/api/v1/status").await?;
        let mut sections = vec![Section::kv(
            "Status",
            vec![
                ("version", j::s(&status, "version")),
                ("commit", j::s(&status, "commitTag")),
                ("update available", j::s(&status, "updateAvailable")),
                ("restart required", j::s(&status, "restartRequired")),
            ],
        )];
        match self.http.get::<Value>("/api/v1/request/count", &[]).await {
            Ok(c) => {
                let mut s = Section::new("Requests (/request/count)", &["key", "value"]);
                if let Some(o) = c.as_object() {
                    for (k, v) in o {
                        s.row(vec![k.clone(), v.to_string()]);
                    }
                }
                sections.push(s);
            }
            Err(e) => sections.push(Section::kv("Requests", vec![("error", e.to_string())])),
        }
        Ok(Summary { version: j::s(&status, "version"), health_count: None, sections })
    }
}
