//! Plain data the UI renders. Workers build these; the UI never touches JSON.

use serde_json::Value;

use crate::services::ServiceId;

/// A titled table of facts. Used by the dashboard detail and the config view.
#[derive(Clone, Debug, Default)]
pub struct Section {
    pub title: String,
    pub header: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

impl Section {
    pub fn new(title: impl Into<String>, header: &[&str]) -> Self {
        Self {
            title: title.into(),
            header: header.iter().map(|s| s.to_string()).collect(),
            rows: Vec::new(),
        }
    }
    pub fn kv(title: impl Into<String>, pairs: Vec<(&str, String)>) -> Self {
        let mut s = Self::new(title, &["key", "value"]);
        s.rows = pairs.into_iter().map(|(k, v)| vec![k.to_string(), v]).collect();
        s
    }
    pub fn row(&mut self, cells: Vec<String>) {
        self.rows.push(cells);
    }
}

/// Dashboard line for one service's HTTP side.
#[derive(Clone, Debug, Default)]
pub struct Summary {
    pub version: String,
    /// Count of entries in the service's own health endpoint, where it has one.
    pub health_count: Option<usize>,
    pub sections: Vec<Section>,
}

/// Where a search result can be added.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddTarget {
    Series,
    Anime,
    Movie,
    Artist,
}

impl AddTarget {
    pub fn service(self) -> ServiceId {
        match self {
            AddTarget::Series => ServiceId::Sonarr,
            AddTarget::Anime => ServiceId::SonarrAnime,
            AddTarget::Movie => ServiceId::Radarr,
            AddTarget::Artist => ServiceId::Lidarr,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            AddTarget::Series => "TV (Sonarr)",
            AddTarget::Anime => "Anime (Sonarr anime)",
            AddTarget::Movie => "Movie (Radarr)",
            AddTarget::Artist => "Artist (Lidarr)",
        }
    }
    pub fn monitor_options(self) -> &'static [&'static str] {
        match self {
            AddTarget::Series | AddTarget::Anime => {
                &["all", "future", "missing", "existing", "firstSeason", "lastSeason", "pilot", "none"]
            }
            AddTarget::Movie => &["movieOnly", "movieAndCollection", "none"],
            // Lidarr's MonitorTypes and NewItemMonitorTypes, as its add-artist form offers them.
            AddTarget::Artist => &["all", "future", "missing", "existing", "first", "latest", "none"],
        }
    }
    /// `monitorNewItems` (Lidarr only: which albums released later get monitored).
    pub fn new_item_options(self) -> &'static [&'static str] {
        match self {
            AddTarget::Artist => &["all", "new", "none"],
            _ => &[],
        }
    }
}

#[derive(Clone, Debug)]
pub struct LookupItem {
    pub title: String,
    pub year: Option<i64>,
    /// Network (series) or studio (movie).
    pub origin: String,
    pub seasons: Option<usize>,
    pub status: String,
    pub external_id: String,
    pub in_library: bool,
    pub overview: String,
    /// Poster served by the *arr itself (`/MediaCoverProxy/...`), fetched with the API key.
    pub poster_local: Option<String>,
    /// Poster on the metadata provider's CDN (needs internet).
    pub poster_remote: Option<String>,
    /// The exact lookup object; POSTed back with add options filled in.
    pub raw: Value,
}

#[derive(Clone, Debug)]
pub struct Profile {
    pub id: i64,
    pub name: String,
}

#[derive(Clone, Debug)]
pub struct AddOptions {
    pub profiles: Vec<Profile>,
    pub root_folders: Vec<String>,
    /// Lidarr only; "None" is left out, as Lidarr's own add form does.
    pub metadata_profiles: Vec<Profile>,
}

/// What the add form sends besides the lookup object.
#[derive(Clone, Debug)]
pub struct AddChoice {
    pub profile_id: i64,
    pub metadata_profile_id: Option<i64>,
    pub root_folder: String,
    pub monitor: &'static str,
    pub new_items: Option<&'static str>,
    pub search: bool,
}

#[derive(Clone, Debug)]
pub struct LibItem {
    pub id: i64,
    pub title: String,
    pub year: Option<i64>,
    pub monitored: bool,
    /// e.g. "12/24" episodes, "yes"/"no" for a movie file.
    pub have: String,
    pub size: f64,
    pub path: String,
    pub status: String,
    pub overview: String,
    /// `/MediaCover/<id>/poster.jpg?lastWrite=...` relative to the service's base URL.
    pub poster: Option<String>,
    /// Radarr: the movie's file, when it has one.
    pub file: Option<FileInfo>,
}

/// A media file as the service records it (episode, movie or track file).
#[derive(Clone, Debug, Default)]
pub struct FileInfo {
    pub id: i64,
    pub quality: String,
    pub size: f64,
    pub path: String,
}

/// One season of a series, from `series.seasons[]`.
#[derive(Clone, Debug)]
pub struct Season {
    pub number: i64,
    pub monitored: bool,
    /// `statistics.episodeFileCount` / `episodeCount` / `totalEpisodeCount`.
    pub files: i64,
    pub episodes: i64,
    pub total: i64,
    pub size: f64,
}

#[derive(Clone, Debug)]
pub struct Episode {
    pub id: i64,
    pub season: i64,
    pub number: i64,
    pub title: String,
    pub air_date: String,
    pub monitored: bool,
    pub file: Option<FileInfo>,
}

/// Seasons and every episode of one series.
#[derive(Clone, Debug)]
pub struct SeriesDetail {
    pub seasons: Vec<Season>,
    pub episodes: Vec<Episode>,
}

#[derive(Clone, Debug)]
pub struct Album {
    pub id: i64,
    pub title: String,
    pub kind: String,
    pub release_date: String,
    pub monitored: bool,
    pub files: i64,
    pub tracks: i64,
    pub size: f64,
}

#[derive(Clone, Debug)]
pub struct Track {
    pub id: i64,
    /// Lidarr sends `trackNumber` as a string ("A1" on vinyl releases).
    pub number: String,
    pub title: String,
    pub duration_ms: i64,
    pub file: Option<FileInfo>,
}

/// One indexer result from `GET /release` (interactive search).
#[derive(Clone, Debug)]
pub struct Release {
    pub guid: String,
    pub indexer_id: i64,
    pub indexer: String,
    pub title: String,
    pub quality: String,
    pub size: f64,
    pub age_hours: f64,
    pub protocol: String,
    pub seeders: Option<i64>,
    pub leechers: Option<i64>,
    pub custom_format_score: Option<i64>,
    pub approved: bool,
    pub rejections: Vec<String>,
}

/// What a monitor toggle applies to.
#[derive(Clone, Debug)]
pub enum MonitorTarget {
    /// Series, movies or artists (the service's `*/editor` endpoint).
    Items(Vec<i64>),
    Episodes(Vec<i64>),
    /// Seasons of one series, plus the episodes in them.
    Seasons { series_id: i64, seasons: Vec<i64>, episode_ids: Vec<i64> },
    Albums(Vec<i64>),
}

/// What an automatic search command covers.
#[derive(Clone, Debug)]
pub enum SearchTarget {
    Items(Vec<i64>),
    Episodes(Vec<i64>),
    Seasons { series_id: i64, seasons: Vec<i64> },
    Albums(Vec<i64>),
}

/// What an interactive search lists releases for.
#[derive(Clone, Debug)]
pub enum ReleaseTarget {
    Episode(i64),
    Season { series_id: i64, season: i64 },
    Movie(i64),
    Album(i64),
}

impl ReleaseTarget {
    pub fn query(&self) -> Vec<(&'static str, String)> {
        match self {
            ReleaseTarget::Episode(id) => vec![("episodeId", id.to_string())],
            ReleaseTarget::Season { series_id, season } => {
                vec![("seriesId", series_id.to_string()), ("seasonNumber", season.to_string())]
            }
            ReleaseTarget::Movie(id) => vec![("movieId", id.to_string())],
            ReleaseTarget::Album(id) => vec![("albumId", id.to_string())],
        }
    }
}

/// Which file a delete removes.
#[derive(Clone, Debug)]
pub enum FileTarget {
    Episodes(Vec<i64>),
    Movies(Vec<i64>),
    Tracks(Vec<i64>),
}

/// Where a poster comes from. The string form is the cache key.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PosterSrc {
    Local(ServiceId, String),
    Remote(String),
}

impl PosterSrc {
    pub fn key(&self) -> String {
        match self {
            PosterSrc::Local(id, p) => format!("{id}:{p}"),
            PosterSrc::Remote(u) => u.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct QueueRow {
    pub source: ServiceId,
    pub title: String,
    pub status: String,
    pub progress: Option<f64>,
    pub left: String,
    pub eta: String,
    pub client: String,
    /// Raw status lines from the service, one per entry.
    pub messages: Vec<String>,
    /// The artist, series or movie the download belongs to (`artistId` / `seriesId` /
    /// `movieId`); `None` for SABnzbd rows.
    pub item_id: Option<i64>,
}
