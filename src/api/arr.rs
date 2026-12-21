//! Servarr API (Sonarr, Radarr, Lidarr on v3/v1; Prowlarr on v1).
//!
//! Responses are read as `serde_json::Value` and mapped to model types field by field, so a
//! field one version drops shows up empty instead of failing the whole response.

use std::{collections::HashMap, time::Duration};

use serde_json::{json, Value};

use super::{human_bytes, json as j, ApiError, Http};
use crate::{
    model::{
        AddChoice, AddOptions, AddTarget, Album, Episode, FileInfo, FileTarget, LibItem, LookupItem, MonitorTarget, Profile, QueueRow,
        Release, ReleaseTarget, SearchTarget, Season, Section, SeriesDetail, Summary, Track,
    },
    services::ServiceId,
};

#[derive(Clone)]
pub struct ArrClient {
    pub http: Http,
    pub prefix: &'static str,
    pub id: ServiceId,
}

impl ArrClient {
    fn p(&self, rest: &str) -> String {
        format!("{}{}", self.prefix, rest)
    }

    async fn get(&self, rest: &str, query: &[(&str, String)]) -> Result<Value, ApiError> {
        self.http.get(&self.p(rest), query).await
    }

    /// Status-view counters: queue and wanted totals and root-folder space, or Prowlarr's
    /// per-indexer stats.
    #[tracing::instrument(skip(self), level = "debug", fields(service = %self.id), err(Display))]
    pub async fn counters(&self) -> Result<crate::metrics::Counters, ApiError> {
        use crate::metrics::{Counters, IndexerStat};
        let n = |v: &Value, k: &str| j::i(v, k).unwrap_or(0).max(0) as u64;
        if self.id == ServiceId::Prowlarr {
            let v = self.get("/indexerstats", &[]).await?;
            let stats = v
                .get("indexers")
                .map(j::arr)
                .unwrap_or(&[])
                .iter()
                .map(|x| IndexerStat {
                    name: j::s(x, "indexerName"),
                    queries: n(x, "numberOfQueries"),
                    grabs: n(x, "numberOfGrabs"),
                    failed_queries: n(x, "numberOfFailedQueries"),
                    failed_grabs: n(x, "numberOfFailedGrabs"),
                    avg_ms: n(x, "averageResponseTime"),
                })
                .collect();
            return Ok(Counters::Prowlarr(stats));
        }
        let one = [("pageSize", "1".to_string())];
        let queue = self.get("/queue", &one).await?;
        let missing = self.get("/wanted/missing", &one).await?;
        let cutoff = self.get("/wanted/cutoff", &one).await?;
        let roots = self.get("/rootfolder", &[]).await?;
        Ok(Counters::Arr {
            queue: n(&queue, "totalRecords"),
            missing: n(&missing, "totalRecords"),
            cutoff: n(&cutoff, "totalRecords"),
            roots: j::arr(&roots).iter().map(|r| (j::s(r, "path"), n(r, "freeSpace"), n(r, "totalSpace"))).collect(),
        })
    }

    #[tracing::instrument(skip(self), fields(service = %self.id), err(Display))]
    pub async fn summary(&self) -> Result<Summary, ApiError> {
        let status = self.get("/system/status", &[]).await?;
        let health = self.get("/health", &[]).await?;
        let mut hs = Section::new("Health (from /health)", &["type", "source", "message", "wiki"]);
        for h in j::arr(&health) {
            hs.row(vec![j::s(h, "type"), j::s(h, "source"), j::s(h, "message"), j::s(h, "wikiUrl")]);
        }
        let mut st = Section::kv(
            "System status",
            vec![
                ("version", j::s(&status, "version")),
                ("branch", j::s(&status, "branch")),
                ("start time", j::s(&status, "startTime")),
                ("database", format!("{} {}", j::s(&status, "databaseType"), j::s(&status, "databaseVersion"))),
                ("app data", j::s(&status, "appData")),
            ],
        );
        st.rows.retain(|r| !r[1].trim().is_empty());
        tracing::debug!(health_entries = hs.rows.len(), "summary fetched");
        Ok(Summary {
            version: j::s(&status, "version"),
            health_count: Some(hs.rows.len()),
            sections: vec![hs, st],
        })
    }

    /// Live settings as the service reports them. Read-only: nixflix rewrites them on rebuild.
    #[tracing::instrument(skip(self), fields(service = %self.id), err(Display))]
    pub async fn config_sections(&self) -> Result<Vec<Section>, ApiError> {
        let mut out = Vec::new();
        if self.id == ServiceId::Prowlarr {
            let indexers = self.get("/indexer", &[]).await?;
            let statuses = self.get("/indexerstatus", &[]).await?;
            let mut s = Section::new("Indexers", &["id", "name", "enabled", "protocol", "priority", "disabled till", "last failure"]);
            for ix in j::arr(&indexers) {
                let id = j::i(ix, "id");
                let st = j::arr(&statuses).iter().find(|s| j::i(s, "indexerId") == id);
                s.row(vec![
                    id.map(|i| i.to_string()).unwrap_or_default(),
                    j::s(ix, "name"),
                    j::s(ix, "enable"),
                    j::s(ix, "protocol"),
                    j::s(ix, "priority"),
                    st.map(|s| j::s(s, "disabledTill")).unwrap_or_default(),
                    st.map(|s| j::s(s, "mostRecentFailure")).unwrap_or_default(),
                ]);
            }
            out.push(s);
            let apps = self.get("/applications", &[]).await?;
            let mut s = Section::new("Applications", &["name", "implementation", "sync level", "enabled"]);
            for a in j::arr(&apps) {
                s.row(vec![j::s(a, "name"), j::s(a, "implementation"), j::s(a, "syncLevel"), j::s(a, "enable")]);
            }
            out.push(s);
        } else {
            let profiles = self.get("/qualityprofile", &[]).await?;
            let mut s = Section::new("Quality profiles", &["id", "name", "upgrades", "cutoff"]);
            for p in j::arr(&profiles) {
                s.row(vec![j::s(p, "id"), j::s(p, "name"), j::s(p, "upgradeAllowed"), j::s(p, "cutoff")]);
            }
            out.push(s);
            let roots = self.get("/rootfolder", &[]).await?;
            let mut s = Section::new("Root folders", &["path", "free", "accessible"]);
            for r in j::arr(&roots) {
                s.row(vec![
                    j::s(r, "path"),
                    j::f(r, "freeSpace").map(human_bytes).unwrap_or_default(),
                    j::s(r, "accessible"),
                ]);
            }
            out.push(s);
        }
        let clients = self.get("/downloadclient", &[]).await?;
        let mut s = Section::new("Download clients", &["name", "implementation", "protocol", "enabled", "priority"]);
        for c in j::arr(&clients) {
            s.row(vec![j::s(c, "name"), j::s(c, "implementation"), j::s(c, "protocol"), j::s(c, "enable"), j::s(c, "priority")]);
        }
        out.push(s);
        tracing::debug!(sections = out.len(), "config fetched");
        Ok(out)
    }

    #[tracing::instrument(skip(self), fields(service = %self.id, records = tracing::field::Empty), err(Display))]
    pub async fn queue(&self) -> Result<Vec<QueueRow>, ApiError> {
        let page = self
            .get("/queue", &[("page", "1".into()), ("pageSize", "200".into())])
            .await?;
        let mut rows = Vec::new();
        for r in page.get("records").map(j::arr).unwrap_or(&[]) {
            let size = j::f(r, "size").unwrap_or(0.0);
            let left = j::f(r, "sizeleft").unwrap_or(0.0);
            let mut messages = Vec::new();
            if !j::s(r, "errorMessage").is_empty() {
                messages.push(format!("errorMessage: {}", j::s(r, "errorMessage")));
            }
            for m in r.get("statusMessages").map(j::arr).unwrap_or(&[]) {
                for line in m.get("messages").map(j::arr).unwrap_or(&[]) {
                    messages.push(format!("{}: {}", j::s(m, "title"), line.as_str().unwrap_or_default()));
                }
            }
            let tracked = [j::s(r, "trackedDownloadState"), j::s(r, "trackedDownloadStatus")]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("/");
            rows.push(QueueRow {
                source: self.id,
                title: j::s(r, "title"),
                status: if tracked.is_empty() { j::s(r, "status") } else { format!("{} {}", j::s(r, "status"), tracked) },
                progress: (size > 0.0).then(|| (size - left) / size * 100.0),
                left: human_bytes(left),
                eta: j::s(r, "timeleft"),
                client: j::s(r, "downloadClient"),
                messages,
                item_id: ["artistId", "seriesId", "movieId"].iter().find_map(|k| j::i(r, k)),
            });
        }
        tracing::Span::current().record("records", rows.len());
        Ok(rows)
    }

    #[tracing::instrument(skip(self), fields(service = %self.id, results = tracing::field::Empty), err(Display))]
    pub async fn lookup(&self, target: AddTarget, term: &str) -> Result<Vec<LookupItem>, ApiError> {
        let path = match target {
            AddTarget::Movie => "/movie/lookup",
            AddTarget::Artist => "/artist/lookup",
            _ => "/series/lookup",
        };
        let v = self.get(path, &[("term", term.to_string())]).await?;
        let items: Vec<LookupItem> = j::arr(&v)
            .iter()
            .map(|r| LookupItem {
                title: match target {
                    AddTarget::Artist => j::s(r, "artistName"),
                    _ => j::s(r, "title"),
                },
                year: j::i(r, "year").filter(|y| *y > 0),
                origin: match target {
                    AddTarget::Movie => j::s(r, "studio"),
                    AddTarget::Artist => {
                        [j::s(r, "artistType"), j::s(r, "disambiguation")].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ")
                    }
                    _ => j::s(r, "network"),
                },
                seasons: r.get("seasons").and_then(Value::as_array).map(|s| {
                    s.iter().filter(|x| j::i(x, "seasonNumber").unwrap_or(0) > 0).count()
                }),
                status: j::s(r, "status"),
                external_id: match target {
                    AddTarget::Movie => format!("tmdb:{}", j::s(r, "tmdbId")),
                    AddTarget::Artist => format!("musicbrainz:{}", j::s(r, "foreignArtistId")),
                    _ => format!("tvdb:{}", j::s(r, "tvdbId")),
                },
                in_library: j::i(r, "id").unwrap_or(0) > 0,
                overview: j::s(r, "overview"),
                poster_local: poster_image(r, "url").filter(|u| u.starts_with('/')),
                poster_remote: poster_image(r, "remoteUrl")
                    .or_else(|| Some(j::s(r, "remotePoster")).filter(|s| !s.is_empty())),
                raw: r.clone(),
            })
            .collect();
        tracing::Span::current().record("results", items.len());
        Ok(items)
    }

    #[tracing::instrument(skip(self), fields(service = %self.id), err(Display))]
    pub async fn add_options(&self) -> Result<AddOptions, ApiError> {
        let profiles = self.get("/qualityprofile", &[]).await?;
        let roots = self.get("/rootfolder", &[]).await?;
        let metadata = if self.id == ServiceId::Lidarr { self.get("/metadataprofile", &[]).await? } else { Value::Null };
        let opts = AddOptions {
            metadata_profiles: j::arr(&metadata)
                .iter()
                .filter(|p| j::s(p, "name") != "None")
                .filter_map(|p| Some(Profile { id: j::i(p, "id")?, name: j::s(p, "name") }))
                .collect(),
            profiles: j::arr(&profiles)
                .iter()
                .filter_map(|p| Some(Profile { id: j::i(p, "id")?, name: j::s(p, "name") }))
                .collect(),
            root_folders: j::arr(&roots).iter().map(|r| j::s(r, "path")).collect(),
        };
        tracing::debug!(
            profiles = opts.profiles.len(),
            root_folders = opts.root_folders.len(),
            metadata_profiles = opts.metadata_profiles.len(),
            "add options fetched (metadata profile \"None\" left out, as Lidarr's add form does)"
        );
        Ok(opts)
    }

    #[tracing::instrument(skip(self, item), fields(service = %self.id, title = %item.title, external_id = %item.external_id), err(Display))]
    pub async fn add(&self, target: AddTarget, item: &LookupItem, choice: &AddChoice) -> Result<String, ApiError> {
        let AddChoice { profile_id, metadata_profile_id, root_folder, monitor, new_items, search } = choice;
        let Some((path, body)) = add_body(target, &item.raw, choice) else {
            return Err(ApiError::Decode {
                service: self.id,
                path: "lookup item".into(),
                source: serde::de::Error::custom("lookup result is not a JSON object"),
                body_prefix: String::new(),
            });
        };
        let resp = self.http.post(&self.p(path), &body).await?;
        let title = Some(j::s(&resp, "title")).filter(|t| !t.is_empty()).unwrap_or_else(|| j::s(&resp, "artistName"));
        let msg = format!(
            "{}: added \"{}\" id={} path={}",
            self.id,
            title,
            j::s(&resp, "id"),
            j::s(&resp, "path")
        );
        tracing::info!(id = ?j::i(&resp, "id"), path = %j::s(&resp, "path"), profile_id, ?metadata_profile_id, %root_folder, %monitor, ?new_items, search, "item added");
        Ok(msg)
    }

    #[tracing::instrument(skip(self), fields(service = %self.id, items = tracing::field::Empty), err(Display))]
    pub async fn library(&self) -> Result<Vec<LibItem>, ApiError> {
        let path = match self.id {
            ServiceId::Radarr => "/movie",
            ServiceId::Lidarr => "/artist",
            _ => "/series",
        };
        let v = self.get(path, &[]).await?;
        let mut items: Vec<LibItem> = j::arr(&v)
            .iter()
            .map(|r| {
                let stats = r.get("statistics").cloned().unwrap_or(Value::Null);
                let (title, have, size) = match self.id {
                    ServiceId::Radarr => (
                        j::s(r, "title"),
                        if j::b(r, "hasFile").unwrap_or(false) { "file".into() } else { "missing".into() },
                        j::f(r, "sizeOnDisk").unwrap_or(0.0),
                    ),
                    ServiceId::Lidarr => (
                        j::s(r, "artistName"),
                        format!("{}/{} tracks", j::s(&stats, "trackFileCount"), j::s(&stats, "totalTrackCount")),
                        j::f(&stats, "sizeOnDisk").unwrap_or(0.0),
                    ),
                    _ => (
                        j::s(r, "title"),
                        format!("{}/{} eps", j::s(&stats, "episodeFileCount"), j::s(&stats, "episodeCount")),
                        j::f(&stats, "sizeOnDisk").unwrap_or(0.0),
                    ),
                };
                LibItem {
                    id: j::i(r, "id").unwrap_or(0),
                    title,
                    year: j::i(r, "year").filter(|y| *y > 0),
                    monitored: j::b(r, "monitored").unwrap_or(false),
                    have,
                    size,
                    path: j::s(r, "path"),
                    status: j::s(r, "status"),
                    overview: j::s(r, "overview"),
                    poster: poster_image(r, "url").filter(|u| u.starts_with('/')).map(|u| smaller_cover(&u)),
                    file: r.get("movieFile").filter(|f| f.is_object()).and_then(file_info),
                }
            })
            .collect();
        items.sort_by_key(|a| a.title.to_lowercase());
        tracing::Span::current().record("items", items.len());
        Ok(items)
    }

    /// Raw bytes of a path on this service (posters), authenticated with the API key.
    #[tracing::instrument(skip(self), fields(service = %self.id), err(Display))]
    pub async fn fetch(&self, path: &str) -> Result<Vec<u8>, ApiError> {
        let api_path = api_cover_path(self.prefix, path);
        tracing::debug!(%api_path, "chose API route: /MediaCover without a session cookie redirects to /login");
        self.http.send::<()>(reqwest::Method::GET, &api_path, &[], None, true).await
    }

    /// Seasons and episodes of a series, with each episode's file joined in.
    #[tracing::instrument(skip(self), fields(service = %self.id, seasons = tracing::field::Empty, episodes = tracing::field::Empty), err(Display))]
    pub async fn series_detail(&self, series_id: i64) -> Result<SeriesDetail, ApiError> {
        let q = [("seriesId", series_id.to_string())];
        let series = self.get(&format!("/series/{series_id}"), &[]).await?;
        let eps = self.get("/episode", &q).await?;
        let files = self.get("/episodefile", &q).await?;
        let files: HashMap<i64, FileInfo> = j::arr(&files).iter().filter_map(file_info).map(|f| (f.id, f)).collect();
        let mut seasons: Vec<Season> = series
            .get("seasons")
            .map(j::arr)
            .unwrap_or(&[])
            .iter()
            .map(|x| {
                let st = x.get("statistics").cloned().unwrap_or(Value::Null);
                Season {
                    number: j::i(x, "seasonNumber").unwrap_or(0),
                    monitored: j::b(x, "monitored").unwrap_or(false),
                    files: j::i(&st, "episodeFileCount").unwrap_or(0),
                    episodes: j::i(&st, "episodeCount").unwrap_or(0),
                    total: j::i(&st, "totalEpisodeCount").unwrap_or(0),
                    size: j::f(&st, "sizeOnDisk").unwrap_or(0.0),
                }
            })
            .collect();
        // Specials (season 0) last, like the Sonarr UI.
        seasons.sort_by_key(|x| if x.number == 0 { i64::MAX } else { x.number });
        let mut episodes: Vec<Episode> = j::arr(&eps)
            .iter()
            .map(|e| Episode {
                id: j::i(e, "id").unwrap_or(0),
                season: j::i(e, "seasonNumber").unwrap_or(0),
                number: j::i(e, "episodeNumber").unwrap_or(0),
                title: j::s(e, "title"),
                air_date: j::s(e, "airDate"),
                monitored: j::b(e, "monitored").unwrap_or(false),
                file: j::i(e, "episodeFileId").filter(|id| *id > 0).and_then(|id| files.get(&id).cloned()),
            })
            .collect();
        episodes.sort_by_key(|e| (e.season, e.number));
        let span = tracing::Span::current();
        span.record("seasons", seasons.len());
        span.record("episodes", episodes.len());
        Ok(SeriesDetail { seasons, episodes })
    }

    /// Albums of a Lidarr artist, newest first.
    #[tracing::instrument(skip(self), fields(service = %self.id, albums = tracing::field::Empty), err(Display))]
    pub async fn albums(&self, artist_id: i64) -> Result<Vec<Album>, ApiError> {
        let v = self.get("/album", &[("artistId", artist_id.to_string())]).await?;
        let mut out: Vec<Album> = j::arr(&v)
            .iter()
            .map(|a| {
                let st = a.get("statistics").cloned().unwrap_or(Value::Null);
                Album {
                    id: j::i(a, "id").unwrap_or(0),
                    title: j::s(a, "title"),
                    kind: j::s(a, "albumType"),
                    release_date: j::s(a, "releaseDate").chars().take(10).collect(),
                    monitored: j::b(a, "monitored").unwrap_or(false),
                    files: j::i(&st, "trackFileCount").unwrap_or(0),
                    tracks: j::i(&st, "totalTrackCount").or_else(|| j::i(&st, "trackCount")).unwrap_or(0),
                    size: j::f(&st, "sizeOnDisk").unwrap_or(0.0),
                }
            })
            .collect();
        out.sort_by(|a, b| b.release_date.cmp(&a.release_date));
        tracing::Span::current().record("albums", out.len());
        Ok(out)
    }

    /// Tracks of one Lidarr album, with each track's file joined in.
    #[tracing::instrument(skip(self), fields(service = %self.id, tracks = tracing::field::Empty), err(Display))]
    pub async fn tracks(&self, album_id: i64) -> Result<Vec<Track>, ApiError> {
        let q = [("albumId", album_id.to_string())];
        let v = self.get("/track", &q).await?;
        let files = self.get("/trackfile", &q).await?;
        let files: HashMap<i64, FileInfo> = j::arr(&files).iter().filter_map(file_info).map(|f| (f.id, f)).collect();
        let mut out: Vec<Track> = j::arr(&v)
            .iter()
            .map(|t| Track {
                id: j::i(t, "id").unwrap_or(0),
                number: j::s(t, "trackNumber"),
                title: j::s(t, "title"),
                duration_ms: j::i(t, "duration").unwrap_or(0),
                file: j::i(t, "trackFileId").filter(|id| *id > 0).and_then(|id| files.get(&id).cloned()),
            })
            .collect();
        out.sort_by_key(|t| (t.number.parse::<i64>().unwrap_or(i64::MAX), t.number.clone()));
        tracing::Span::current().record("tracks", out.len());
        Ok(out)
    }

    /// Turn monitoring on or off.
    #[tracing::instrument(skip(self), fields(service = %self.id), err(Display))]
    pub async fn set_monitored(&self, target: &MonitorTarget, on: bool) -> Result<String, ApiError> {
        let what = match target {
            MonitorTarget::Items(ids) => {
                let (path, key) = match self.id {
                    ServiceId::Radarr => ("/movie/editor", "movieIds"),
                    ServiceId::Lidarr => ("/artist/editor", "artistIds"),
                    _ => ("/series/editor", "seriesIds"),
                };
                self.http.put(&self.p(path), &json!({ key: ids, "monitored": on })).await?;
                format!("{} {}(s)", ids.len(), key.trim_end_matches("Ids"))
            }
            MonitorTarget::Episodes(ids) => {
                self.http.put(&self.p("/episode/monitor"), &json!({ "episodeIds": ids, "monitored": on })).await?;
                format!("{} episode(s)", ids.len())
            }
            MonitorTarget::Seasons { series_id, seasons, episode_ids } => {
                // The season flags live on the series object; the episodes carry their own flags,
                // which the Sonarr UI sets together with the season. Do both, in one PUT each.
                let path = self.p(&format!("/series/{series_id}"));
                let mut series: Value = self.http.get(&path, &[]).await?;
                if let Some(arr) = series.get_mut("seasons").and_then(Value::as_array_mut) {
                    for x in arr.iter_mut().filter(|x| j::i(x, "seasonNumber").is_some_and(|n| seasons.contains(&n))) {
                        x["monitored"] = json!(on);
                    }
                }
                self.http.put(&path, &series).await?;
                if !episode_ids.is_empty() {
                    self.http.put(&self.p("/episode/monitor"), &json!({ "episodeIds": episode_ids, "monitored": on })).await?;
                }
                tracing::debug!(series_id, ?seasons, episodes = episode_ids.len(), "season flags set on series, then on their episodes");
                format!("{} season(s) and their {} episode(s)", seasons.len(), episode_ids.len())
            }
            MonitorTarget::Albums(ids) => {
                self.http.put(&self.p("/album/monitor"), &json!({ "albumIds": ids, "monitored": on })).await?;
                format!("{} album(s)", ids.len())
            }
        };
        tracing::info!(target = ?target, monitored = on, "monitoring changed");
        Ok(format!("{}: {what} {}", self.id, if on { "monitored" } else { "unmonitored" }))
    }

    /// Queue an automatic search command.
    #[tracing::instrument(skip(self), fields(service = %self.id), err(Display))]
    pub async fn search(&self, target: &SearchTarget) -> Result<String, ApiError> {
        // MoviesSearch, EpisodeSearch and AlbumSearch take id lists; SeriesSearch, ArtistSearch
        // and SeasonSearch take one id, so those become one command each.
        let bodies: Vec<Value> = match (target, self.id) {
            (SearchTarget::Items(ids), ServiceId::Radarr) => vec![json!({ "name": "MoviesSearch", "movieIds": ids })],
            (SearchTarget::Items(ids), ServiceId::Lidarr) => {
                ids.iter().map(|id| json!({ "name": "ArtistSearch", "artistId": id })).collect()
            }
            (SearchTarget::Items(ids), _) => ids.iter().map(|id| json!({ "name": "SeriesSearch", "seriesId": id })).collect(),
            (SearchTarget::Episodes(ids), _) => vec![json!({ "name": "EpisodeSearch", "episodeIds": ids })],
            (SearchTarget::Seasons { series_id, seasons }, _) => seasons
                .iter()
                .map(|s| json!({ "name": "SeasonSearch", "seriesId": series_id, "seasonNumber": s }))
                .collect(),
            (SearchTarget::Albums(ids), _) => vec![json!({ "name": "AlbumSearch", "albumIds": ids })],
        };
        tracing::debug!(commands = bodies.len(), "search split into commands by what each command accepts");
        let mut ids = Vec::new();
        let mut name = String::new();
        for body in &bodies {
            let resp = self.http.post(&self.p("/command"), body).await?;
            name = j::s(&resp, "name");
            tracing::info!(command = %name, command_id = ?j::i(&resp, "id"), status = %j::s(&resp, "status"), "search command queued");
            ids.push(j::s(&resp, "id"));
        }
        Ok(format!("{}: {} × {name} queued, command id(s) {}", self.id, bodies.len(), ids.join(", ")))
    }

    /// Interactive search: every release the indexers return, with the service's verdict.
    /// The service queries each indexer before answering, so this waits up to 120 s.
    #[tracing::instrument(skip(self), fields(service = %self.id, releases = tracing::field::Empty, approved = tracing::field::Empty), err(Display))]
    pub async fn releases(&self, target: &ReleaseTarget) -> Result<Vec<Release>, ApiError> {
        let v: Value = self.http.get_slow(&self.p("/release"), &target.query(), Duration::from_secs(120)).await?;
        let mut out: Vec<Release> = j::arr(&v).iter().map(release).collect();
        // Approved first, then the service's own order key (custom format score), then size.
        out.sort_by(|a, b| {
            b.approved
                .cmp(&a.approved)
                .then(b.custom_format_score.unwrap_or(0).cmp(&a.custom_format_score.unwrap_or(0)))
                .then(b.size.total_cmp(&a.size))
        });
        let span = tracing::Span::current();
        span.record("releases", out.len());
        span.record("approved", out.iter().filter(|r| r.approved).count());
        Ok(out)
    }

    /// Send one release from an interactive search to the download client.
    #[tracing::instrument(skip(self, r), fields(service = %self.id, title = %r.title, indexer = %r.indexer), err(Display))]
    pub async fn grab(&self, r: &Release) -> Result<String, ApiError> {
        self.http.post(&self.p("/release"), &json!({ "guid": r.guid, "indexerId": r.indexer_id })).await?;
        tracing::info!(size = r.size, quality = %r.quality, approved = r.approved, "release grabbed");
        Ok(format!("{}: grabbed \"{}\" from {}", self.id, r.title, r.indexer))
    }

    /// Delete a media file from disk through the service.
    #[tracing::instrument(skip(self), fields(service = %self.id), err(Display))]
    pub async fn delete_file(&self, target: FileTarget) -> Result<String, ApiError> {
        let (base, key, ids) = match &target {
            FileTarget::Episodes(ids) => ("/episodefile", "episodeFileIds", ids),
            FileTarget::Movies(ids) => ("/moviefile", "movieFileIds", ids),
            FileTarget::Tracks(ids) => ("/trackfile", "trackFileIds", ids),
        };
        // One file: DELETE {base}/{id}. Several: DELETE {base}/bulk {key: [...]}, one request.
        let path = match ids.as_slice() {
            [id] => {
                let path = format!("{base}/{id}");
                self.http.delete(&self.p(&path)).await?;
                path
            }
            _ => {
                let path = format!("{base}/bulk");
                self.http.delete_body(&self.p(&path), &json!({ key: ids })).await?;
                path
            }
        };
        tracing::info!(target = ?target, files = ids.len(), "file(s) deleted");
        Ok(format!("{}: DELETE {path} ({} file(s)) done", self.id, ids.len()))
    }
}

/// The POST path and body that add `raw` (a lookup result) with the form's choices.
fn add_body(target: AddTarget, raw: &Value, choice: &AddChoice) -> Option<(&'static str, Value)> {
    let mut body = raw.clone();
    let obj = body.as_object_mut()?;
    let (monitor, search) = (choice.monitor, choice.search);
    obj.insert("qualityProfileId".into(), json!(choice.profile_id));
    obj.insert("rootFolderPath".into(), json!(choice.root_folder));
    obj.insert("monitored".into(), json!(monitor != "none"));
    let path = match target {
        AddTarget::Movie => {
            obj.insert("minimumAvailability".into(), json!("released"));
            obj.insert("addOptions".into(), json!({ "monitor": monitor, "searchForMovie": search }));
            "/movie"
        }
        AddTarget::Artist => {
            // Lidarr's add form always sends monitored = true; `monitor` decides the albums.
            obj.insert("monitored".into(), json!(true));
            obj.insert("metadataProfileId".into(), json!(choice.metadata_profile_id));
            obj.insert("monitorNewItems".into(), json!(choice.new_items.unwrap_or("all")));
            obj.insert("addOptions".into(), json!({ "monitor": monitor, "searchForMissingAlbums": search }));
            "/artist"
        }
        AddTarget::Series | AddTarget::Anime => {
            obj.insert("seasonFolder".into(), json!(true));
            obj.insert("seriesType".into(), json!(if target == AddTarget::Anime { "anime" } else { "standard" }));
            obj.insert(
                "addOptions".into(),
                json!({ "monitor": monitor, "searchForMissingEpisodes": search, "searchForCutoffUnmetEpisodes": false }),
            );
            "/series"
        }
    };
    Some((path, body))
}

fn file_info(f: &Value) -> Option<FileInfo> {
    Some(FileInfo {
        id: j::i(f, "id")?,
        quality: f.pointer("/quality/quality/name").and_then(Value::as_str).unwrap_or_default().to_string(),
        size: j::f(f, "size").unwrap_or(0.0),
        path: Some(j::s(f, "relativePath")).filter(|p| !p.is_empty()).unwrap_or_else(|| j::s(f, "path")),
    })
}

fn release(r: &Value) -> Release {
    // v3 sends rejections as strings; newer APIs as objects with a `reason`.
    let rejections = r
        .get("rejections")
        .map(j::arr)
        .unwrap_or(&[])
        .iter()
        .map(|x| x.as_str().map(str::to_string).unwrap_or_else(|| j::s(x, "reason")))
        .filter(|s| !s.is_empty())
        .collect();
    Release {
        guid: j::s(r, "guid"),
        indexer_id: j::i(r, "indexerId").unwrap_or(0),
        indexer: j::s(r, "indexer"),
        title: j::s(r, "title"),
        quality: r.pointer("/quality/quality/name").and_then(Value::as_str).unwrap_or_default().to_string(),
        size: j::f(r, "size").unwrap_or(0.0),
        age_hours: j::f(r, "ageHours").or_else(|| j::f(r, "age").map(|d| d * 24.0)).unwrap_or(0.0),
        protocol: j::s(r, "protocol"),
        seeders: j::i(r, "seeders"),
        leechers: j::i(r, "leechers"),
        custom_format_score: j::i(r, "customFormatScore"),
        approved: j::b(r, "approved").unwrap_or(false),
        rejections,
    }
}

/// `images[]` entry with `coverType == "poster"`, field `field` (`url` or `remoteUrl`).
fn poster_image(item: &Value, field: &str) -> Option<String> {
    item.get("images")?
        .as_array()?
        .iter()
        .find(|i| i.get("coverType").and_then(Value::as_str) == Some("poster"))
        .map(|i| j::s(i, field))
        .filter(|s| !s.is_empty())
}

/// `/MediaCover/2/poster-250.jpg?h=…` → `/api/v3/mediacover/2/poster-250.jpg?h=…`. The API route
/// accepts `X-Api-Key`; the bare `/MediaCover` route only accepts a browser session.
fn api_cover_path(prefix: &str, path: &str) -> String {
    match path.strip_prefix("/MediaCover/") {
        Some(rest) => format!("{prefix}/mediacover/{rest}"),
        None => path.to_string(),
    }
}

/// Servarr keeps resized covers next to the original: `poster.jpg` → `poster-250.jpg`.
fn smaller_cover(url: &str) -> String {
    url.replacen("/poster.jpg", "/poster-250.jpg", 1)
}

#[cfg(test)]
mod tests {
    #[test]
    fn artist_add_body_matches_lidarr_form() {
        let raw = serde_json::json!({ "artistName": "Radiohead", "foreignArtistId": "a74b1b7f", "monitored": false });
        let choice = AddChoice {
            profile_id: 1,
            metadata_profile_id: Some(2),
            root_folder: "/data/media/music".into(),
            monitor: "none",
            new_items: Some("new"),
            search: true,
        };
        let (path, b) = add_body(AddTarget::Artist, &raw, &choice).unwrap();
        assert_eq!(path, "/artist");
        assert_eq!(b["foreignArtistId"], "a74b1b7f");
        assert_eq!(b["monitored"], true, "Lidarr's form sends monitored=true even with monitor=none");
        assert_eq!(b["qualityProfileId"], 1);
        assert_eq!(b["metadataProfileId"], 2);
        assert_eq!(b["rootFolderPath"], "/data/media/music");
        assert_eq!(b["monitorNewItems"], "new");
        assert_eq!(b["addOptions"], serde_json::json!({ "monitor": "none", "searchForMissingAlbums": true }));
        assert!(add_body(AddTarget::Artist, &serde_json::json!([]), &choice).is_none());
    }

    use super::*;

    #[test]
    fn release_rejections_both_shapes() {
        let v3 = json!({"guid": "g", "indexerId": 2, "title": "t", "approved": false, "rejections": ["Not wanted"],
                        "quality": {"quality": {"name": "WEBDL-1080p"}}, "size": 10.0, "ageHours": 5.5});
        let r = release(&v3);
        assert_eq!(r.rejections, vec!["Not wanted"]);
        assert_eq!(r.quality, "WEBDL-1080p");
        assert_eq!(r.indexer_id, 2);
        let v5 = json!({"rejections": [{"reason": "Size", "type": "permanent"}], "age": 2});
        let r = release(&v5);
        assert_eq!(r.rejections, vec!["Size"]);
        assert_eq!(r.age_hours, 48.0);
    }

    #[test]
    fn release_query_params() {
        assert_eq!(ReleaseTarget::Season { series_id: 13, season: 1 }.query(), vec![("seriesId", "13".to_string()), ("seasonNumber", "1".to_string())]);
        assert_eq!(ReleaseTarget::Album(4).query(), vec![("albumId", "4".to_string())]);
    }

    #[test]
    fn cover_goes_through_api() {
        assert_eq!(api_cover_path("/api/v3", "/MediaCover/2/poster-250.jpg?h=ab"), "/api/v3/mediacover/2/poster-250.jpg?h=ab");
        assert_eq!(api_cover_path("/api/v1", "/other"), "/other");
    }

    #[test]
    fn picks_poster_and_smaller_variant() {
        let v = serde_json::json!({"images": [
            {"coverType": "banner", "url": "/MediaCover/3/banner.jpg"},
            {"coverType": "poster", "url": "/MediaCover/3/poster.jpg?lastWrite=1", "remoteUrl": "https://x/p.jpg"}
        ]});
        assert_eq!(poster_image(&v, "url").as_deref(), Some("/MediaCover/3/poster.jpg?lastWrite=1"));
        assert_eq!(poster_image(&v, "remoteUrl").as_deref(), Some("https://x/p.jpg"));
        assert_eq!(smaller_cover("/MediaCover/3/poster.jpg?lastWrite=1"), "/MediaCover/3/poster-250.jpg?lastWrite=1");
    }
}
