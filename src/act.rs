//! `arrtui act request|status <kind>`: the headless actions the tend dispatcher runs when a
//! film, series, album or artist list item is promoted to a task.
//!
//! Both read the task (Taskwarrior export JSON) on stdin and print one `tend::Outcome` line on
//! stdout. Nothing else goes to stdout; logs go to `arrtui-act.<date>.jsonl`.
//!
//! - `request` looks the description up (`Heat (1995)`: a trailing year narrows the match),
//!   takes the first result with that year (or the first result), and adds it with the add
//!   form's defaults (first quality profile, first root folder, first metadata profile, the
//!   first monitor option) and a search. Already in the library counts as requested. The id goes
//!   into `tend_ref` (`radarr:42`), and `--dry-run` stops before the add.
//! - `status` reads `tend_ref` and reports `ready` once every monitored file is imported,
//!   `grabbed` while the queue holds something for it, else `wanted`.

use std::time::Duration;

use color_eyre::eyre::{Result, bail, eyre};
use serde_json::{Value, json};
use tend::{Outcome, State, uda};

use crate::{
    api::{arr::ArrClient, json as j, Clients},
    model::{AddChoice, AddTarget},
    services::ServiceId,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Film,
    Series,
    Anime,
    Album,
    Artist,
}

impl Kind {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "film" | "movie" => Kind::Film,
            "series" | "tv" => Kind::Series,
            "anime" => Kind::Anime,
            "album" => Kind::Album,
            "artist" => Kind::Artist,
            _ => return None,
        })
    }

    fn service(self) -> ServiceId {
        match self {
            Kind::Film => ServiceId::Radarr,
            Kind::Series => ServiceId::Sonarr,
            Kind::Anime => ServiceId::SonarrAnime,
            Kind::Album | Kind::Artist => ServiceId::Lidarr,
        }
    }

    /// `tend_ref` prefix; Lidarr's albums and artists need telling apart.
    fn ref_prefix(self) -> &'static str {
        match self {
            Kind::Film => "radarr",
            Kind::Series => "sonarr",
            Kind::Anime => "sonarr-anime",
            Kind::Album => "lidarr-album",
            Kind::Artist => "lidarr-artist",
        }
    }

    /// What a request monitors. A series or anime starts with its first season only, so only
    /// that is fetched. Later seasons are monitored by hand (`m` in arrtui) when wanted.
    fn monitor(self) -> &'static str {
        let m = match self {
            Kind::Series | Kind::Anime => "firstSeason",
            _ => self.add_target().monitor_options()[0],
        };
        debug_assert!(self.add_target().monitor_options().contains(&m));
        m
    }

    fn add_target(self) -> AddTarget {
        match self {
            Kind::Film => AddTarget::Movie,
            Kind::Series => AddTarget::Series,
            Kind::Anime => AddTarget::Anime,
            Kind::Album | Kind::Artist => AddTarget::Artist,
        }
    }
}

/// `("Heat", Some(1995))` from "Heat (1995)". Only a year in parentheses counts, since a bare
/// trailing number is often the title ("Blade Runner 2049").
pub fn split_year(desc: &str) -> (String, Option<i64>) {
    let d = desc.trim();
    let re = regex::Regex::new(r"^(.*?)\s*\(((?:18|19|20)\d{2})\)$").expect("static regex");
    match re.captures(d) {
        Some(c) if !c[1].trim().is_empty() => (c[1].trim().to_string(), c[2].parse().ok()),
        _ => (d.to_string(), None),
    }
}

pub async fn run(cmd: &str, kind: Kind, dry_run: bool, clients: &Clients) -> Outcome {
    let task = match tend::protocol::read_task() {
        Ok(t) => t,
        Err(e) => return Outcome::new(State::Failed, format!("no task on stdin: {e}")),
    };
    let Some(client) = clients.arr.get(&kind.service()) else {
        return Outcome::new(State::Failed, format!("{} isn't configured in arrtui", kind.service()));
    };
    let r = match cmd {
        "request" => request(&task, kind, dry_run, client).await,
        "lookup" => lookup(&task, kind, client).await,
        _ => status(&task, kind, client).await,
    };
    r.unwrap_or_else(|e| {
        tracing::warn!(error = %e, cmd, ?kind, "act failed");
        Outcome::new(State::Failed, e.to_string())
    })
}

#[tracing::instrument(skip_all, fields(kind = ?kind, dry_run), err(Display))]
async fn request(task: &Value, kind: Kind, dry_run: bool, c: &ArrClient) -> Result<Outcome> {
    if !tend_ref(task).is_empty() {
        tracing::info!(tend_ref = tend_ref(task), "task already has a tend_ref: reporting its status instead of adding again");
        return status(task, kind, c).await;
    }
    let item = find(task, kind, c).await?;
    let title = display_title(kind, &item);
    let item = &item;
    if let Some(id) = j::i(item, "id").filter(|id| *id > 0) {
        tracing::info!(id, "already in the library: recorded, nothing added");
        let mut with_ref = task.clone();
        if let Some(obj) = with_ref.as_object_mut() {
            obj.insert(uda::REF.into(), json!(format!("{}:{id}", kind.ref_prefix())));
        }
        let mut o = status(&with_ref, kind, c).await?;
        o.fields.insert(uda::REF.into(), format!("{}:{id}", kind.ref_prefix()));
        o.summary = format!("{} (was already in the library)", o.summary);
        return Ok(o);
    }
    if dry_run {
        let o = Outcome::new(State::Requested, format!("dry run: would add {title} to {}", c.id));
        return Ok(with_meta(o, task, meta(kind, item, None, task, c).await));
    }
    let id = match kind {
        Kind::Album => add_album(c, item).await?,
        _ => {
            let opts = c.add_options().await?;
            let profile = opts.profiles.first().ok_or_else(|| eyre!("{}: no quality profiles", c.id))?;
            let root = opts.root_folders.first().ok_or_else(|| eyre!("{}: no root folders", c.id))?;
            let target = kind.add_target();
            let choice = AddChoice {
                profile_id: profile.id,
                metadata_profile_id: opts.metadata_profiles.first().map(|p| p.id),
                root_folder: root.clone(),
                monitor: kind.monitor(),
                new_items: target.new_item_options().first().copied(),
                search: true,
            };
            tracing::info!(profile = %profile.name, %root, monitor = choice.monitor, "adding with the add form's defaults (first profile, first root folder, search on) and the monitor option for the kind: a series' first season only, else the form's first option");
            let lookup = crate::model::LookupItem {
                title: title.clone(),
                year: j::i(item, "year"),
                origin: String::new(),
                seasons: None,
                status: String::new(),
                external_id: String::new(),
                in_library: false,
                overview: String::new(),
                poster_local: None,
                poster_remote: None,
                raw: item.clone(),
            };
            c.add(target, &lookup, &choice).await?;
            find_id(c, kind, item).await?
        }
    };
    Ok(Outcome::new(State::Requested, format!("{}: added {title}, searching", c.id)).field(uda::REF, format!("{}:{id}", kind.ref_prefix())))
}

/// The item the task's description names: the first lookup result with the year given in
/// parentheses (`Heat (1995)`), else the first result.
#[tracing::instrument(skip_all, fields(kind = ?kind, term = tracing::field::Empty), err(Display))]
async fn find(task: &Value, kind: Kind, c: &ArrClient) -> Result<Value> {
    let (term, year) = split_year(task["description"].as_str().unwrap_or_default());
    tracing::Span::current().record("term", term.as_str());
    let path = match kind {
        Kind::Album => "/album/lookup",
        Kind::Artist => "/artist/lookup",
        Kind::Film => "/movie/lookup",
        _ => "/series/lookup",
    };
    let results: Value = c.http.get(&format!("{}{path}", c.prefix), &[("term", term.clone())]).await?;
    let list = j::arr(&results);
    let pick = list
        .iter()
        .find(|r| year.is_some_and(|y| j::i(r, "year") == Some(y) || release_year(r) == Some(y)))
        .or_else(|| list.first());
    tracing::info!(results = list.len(), ?year, picked = pick.is_some(), "lookup done: first result with the given year, else the first result");
    pick.cloned().ok_or_else(|| eyre!("{}: no lookup result for {term:?}", c.id))
}

/// `lookup`: what `request` would find, as metadata only. Nothing is added or searched for,
/// whatever the item: it's for something watched or heard elsewhere and logged ad hoc. An item
/// already in the library gets its `tend_ref`, and the details only library items have.
#[tracing::instrument(skip_all, fields(kind = ?kind), err(Display))]
async fn lookup(task: &Value, kind: Kind, c: &ArrClient) -> Result<Outcome> {
    let item = find(task, kind, c).await?;
    let title = display_title(kind, &item);
    let id = j::i(&item, "id").filter(|id| *id > 0);
    tracing::info!(in_library = id.is_some(), %title, "lookup only: fields from the result, nothing added");
    let summary = match id {
        Some(_) => format!("{}: found {title} in the library, nothing added", c.id),
        None => format!("{}: looked up {title}, nothing added", c.id),
    };
    let mut o = Outcome::new(State::Ready, summary);
    if let Some(id) = id {
        o = o.field(uda::REF, format!("{}:{id}", kind.ref_prefix()));
    }
    let found = meta(kind, &item, id, task, c).await;
    Ok(with_meta(o, task, found))
}

/// Lidarr adds an album with its artist nested: the artist unmonitored except for this album.
async fn add_album(c: &ArrClient, item: &Value) -> Result<i64> {
    let opts = c.add_options().await?;
    let profile = opts.profiles.first().ok_or_else(|| eyre!("lidarr: no quality profiles"))?;
    let root = opts.root_folders.first().ok_or_else(|| eyre!("lidarr: no root folders"))?;
    let meta = opts.metadata_profiles.first().ok_or_else(|| eyre!("lidarr: no metadata profile besides None"))?;
    let mut body = item.clone();
    let obj = body.as_object_mut().ok_or_else(|| eyre!("album lookup result isn't an object"))?;
    obj.insert("monitored".into(), json!(true));
    obj.insert("addOptions".into(), json!({ "searchForNewAlbum": true }));
    if let Some(artist) = obj.get_mut("artist").and_then(Value::as_object_mut) {
        artist.insert("qualityProfileId".into(), json!(profile.id));
        artist.insert("metadataProfileId".into(), json!(meta.id));
        artist.insert("rootFolderPath".into(), json!(root));
        artist.insert("monitored".into(), json!(true));
        artist.insert("monitorNewItems".into(), json!("none"));
        artist.insert("addOptions".into(), json!({ "monitor": "none", "searchForMissingAlbums": false }));
    } else {
        bail!("album lookup result has no artist to add it under");
    }
    tracing::info!(profile = %profile.name, %root, metadata = %meta.name, "adding the album with its artist monitoring nothing else");
    let resp = c.http.post(&format!("{}/album", c.prefix), &body).await?;
    j::i(&resp, "id").ok_or_else(|| eyre!("lidarr: add album answered without an id"))
}

/// The library id of what was just added, matched on its external id.
async fn find_id(c: &ArrClient, kind: Kind, item: &Value) -> Result<i64> {
    let (path, key) = match kind {
        Kind::Film => ("/movie", "tmdbId"),
        Kind::Artist => ("/artist", "foreignArtistId"),
        _ => ("/series", "tvdbId"),
    };
    let want = item.get(key).cloned().unwrap_or(Value::Null);
    let lib: Value = c.http.get(&format!("{}{path}", c.prefix), &[]).await?;
    j::arr(&lib)
        .iter()
        .find(|r| r.get(key) == Some(&want))
        .and_then(|r| j::i(r, "id"))
        .ok_or_else(|| eyre!("{}: added, but not found in the library by {key}", c.id))
}

#[tracing::instrument(skip_all, fields(kind = ?kind, tend_ref = tend_ref(task)), err(Display))]
async fn status(task: &Value, kind: Kind, c: &ArrClient) -> Result<Outcome> {
    let r = tend_ref(task);
    let id: i64 = r
        .strip_prefix(kind.ref_prefix())
        .and_then(|s| s.strip_prefix(':'))
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| eyre!("tend_ref {r:?} isn't {}:<id>", kind.ref_prefix()))?;
    let path = match kind {
        Kind::Film => format!("/movie/{id}"),
        Kind::Album => format!("/album/{id}"),
        Kind::Artist => format!("/artist/{id}"),
        _ => format!("/series/{id}"),
    };
    let item: Value = match c.http.get(&format!("{}{path}", c.prefix), &[]).await {
        Ok(v) => v,
        Err(crate::api::ApiError::Status { status: 404, .. }) => {
            return Ok(Outcome::new(State::Failed, format!("{}: {id} is no longer in the library", c.id)));
        }
        Err(e) => return Err(e.into()),
    };
    let title = display_title(kind, &item);
    let found = meta(kind, &item, Some(id), task, c).await;
    let o = progress(kind, id, &item, &title, c).await?;
    Ok(with_meta(o, task, found))
}

/// What a tend entry can show about the thing: year, runtime, genres, overview, a series'
/// episodes, an album's artist and tracks, a film's director. Statistics (episodes, tracks) and
/// credits exist only for library items, so a lookup (`library_id` None) gives less.
#[tracing::instrument(skip_all, fields(kind = ?kind, library_id))]
async fn meta(kind: Kind, item: &Value, library_id: Option<i64>, task: &Value, c: &ArrClient) -> Vec<(&'static str, String)> {
    let mut out: Vec<(&'static str, String)> = vec![];
    let mut put = |k: &'static str, v: Option<String>| {
        if let Some(v) = v.filter(|v| !v.is_empty() && v != "0") {
            out.push((k, v));
        }
    };
    let year = j::i(item, "year").filter(|y| *y > 0).or_else(|| release_year(item));
    let genres = j::arr(item.get("genres").unwrap_or(&Value::Null)).iter().filter_map(Value::as_str).take(4).collect::<Vec<_>>().join(", ");
    put(uda::GENRES, Some(genres));
    put(uda::OVERVIEW, Some(one_line(&j::s(item, "overview"), 600)));
    match kind {
        Kind::Film => {
            put(uda::RELEASED, year.map(|y| y.to_string()));
            put(uda::RUNTIME, j::i(item, "runtime").map(|m| m.to_string()));
        }
        Kind::Series | Kind::Anime => {
            put(uda::RELEASED, year.map(|y| y.to_string()));
            put(uda::RUNTIME, j::i(item, "runtime").map(|m| m.to_string()));
            // Specials (season 0) aren't counted: they're rarely watched in order.
            let episodes: i64 = j::arr(item.get("seasons").unwrap_or(&Value::Null))
                .iter()
                .filter(|s| j::i(s, "seasonNumber").unwrap_or(0) > 0)
                .filter_map(|s| s.get("statistics").and_then(|st| j::i(st, "totalEpisodeCount")))
                .sum();
            put(uda::EPISODES_TOTAL, Some(episodes.to_string()));
        }
        Kind::Album => {
            put(uda::RELEASED, year.map(|y| y.to_string()));
            put(uda::ARTIST, item.get("artist").map(|a| j::s(a, "artistName")));
            let stats = item.get("statistics").unwrap_or(&Value::Null);
            put(uda::TRACKS, j::i(stats, "totalTrackCount").or_else(|| j::i(stats, "trackCount")).map(|t| t.to_string()));
        }
        Kind::Artist => {}
    }
    let has = |k: &str| task.get(k).is_some_and(|v| !v.is_null() && v != "");
    if kind == Kind::Film
        && let Some(id) = library_id
        && !has(uda::DIRECTOR)
    {
        match c.http.get::<Value>(&format!("{}/credit", c.prefix), &[("movieId", id.to_string())]).await {
            Ok(credits) => {
                let directors: Vec<String> = j::arr(&credits).iter().filter(|p| j::s(p, "job") == "Director").map(|p| j::s(p, "personName")).collect();
                put(uda::DIRECTOR, Some(directors.join(", ")));
            }
            Err(e) => tracing::warn!(error = %e, "credits didn't load, so the director is left out"),
        }
    }
    tracing::debug!(found = out.len(), "metadata read from the item");
    out
}

/// Add the metadata the task doesn't have yet. What's there already stays, so a value edited
/// in forgelink (`f`) isn't put back on the next status check.
fn with_meta(mut o: Outcome, task: &Value, found: Vec<(&'static str, String)>) -> Outcome {
    let has = |k: &str| task.get(k).is_some_and(|v| !v.is_null() && v != "");
    let (keep, fill): (Vec<_>, Vec<_>) = found.into_iter().partition(|(k, _)| has(k));
    tracing::info!(filled = fill.len(), kept = keep.len(), "metadata: filling what the task is missing, keeping what it has");
    for (k, v) in fill {
        o.fields.insert(k.into(), v);
    }
    o
}

/// Whitespace folded to single spaces and the text cut at `max` characters, for a string UDA
/// written through `task modify`.
fn one_line(s: &str, max: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", &flat[..at]),
        None => flat,
    }
}

/// Where the thing is: imported, downloading, or waiting for a release.
async fn progress(kind: Kind, id: i64, item: &Value, title: &str, c: &ArrClient) -> Result<Outcome> {
    let stats = item.get("statistics").cloned().unwrap_or(Value::Null);
    let (have, total) = match kind {
        Kind::Film => (u64::from(j::b(item, "hasFile").unwrap_or(false)), 1),
        Kind::Album | Kind::Artist => (j::i(&stats, "trackFileCount").unwrap_or(0) as u64, j::i(&stats, "trackCount").or_else(|| j::i(&stats, "totalTrackCount")).unwrap_or(0) as u64),
        _ => (j::i(&stats, "episodeFileCount").unwrap_or(0) as u64, j::i(&stats, "episodeCount").unwrap_or(0) as u64),
    };
    let unit = match kind {
        Kind::Film => "",
        Kind::Album | Kind::Artist => " tracks",
        _ => " episodes",
    };
    let counts = if kind == Kind::Film { String::new() } else { format!(" {have}/{total}{unit}") };
    if total > 0 && have >= total {
        return Ok(Outcome::new(State::Ready, format!("{}: {title} imported{counts}", c.id)));
    }
    let key = match kind {
        Kind::Film => "movieId",
        Kind::Album => "albumId",
        Kind::Artist => "artistId",
        _ => "seriesId",
    };
    let queue: Value = c.http.get(&format!("{}/queue", c.prefix), &[("pageSize", "200".into())]).await?;
    let rows: Vec<&Value> = queue.get("records").map(j::arr).unwrap_or(&[]).iter().filter(|q| j::i(q, key) == Some(id)).collect();
    if rows.is_empty() {
        if total == 0 && kind != Kind::Film {
            return Ok(Outcome::new(State::Wanted, format!("{}: {title} has nothing monitored{counts}", c.id)));
        }
        return Ok(Outcome::new(State::Wanted, format!("{}: {title} monitored, no release yet{counts}", c.id)));
    }
    let (size, left) = rows.iter().fold((0.0, 0.0), |(s, l), q| (s + j::f(q, "size").unwrap_or(0.0), l + j::f(q, "sizeleft").unwrap_or(0.0)));
    let pct = if size > 0.0 { ((size - left) / size * 100.0).round() as u64 } else { 0 };
    Ok(Outcome::new(State::Grabbed, format!("{}: {title} downloading {pct}% ({} in queue){counts}", c.id, rows.len())))
}

fn tend_ref(task: &Value) -> &str {
    task.get(uda::REF).and_then(Value::as_str).unwrap_or("")
}

fn release_year(r: &Value) -> Option<i64> {
    r.get("releaseDate").and_then(Value::as_str).and_then(|d| d.get(..4)).and_then(|y| y.parse().ok())
}

fn display_title(kind: Kind, r: &Value) -> String {
    let year = j::i(r, "year").filter(|y| *y > 0).or_else(|| release_year(r)).map(|y| format!(" ({y})")).unwrap_or_default();
    match kind {
        Kind::Artist => j::s(r, "artistName"),
        Kind::Album => {
            let by = r.get("artist").map(|a| j::s(a, "artistName")).filter(|s| !s.is_empty()).map(|a| format!(" by {a}")).unwrap_or_default();
            format!("{}{by}{year}", j::s(r, "title"))
        }
        _ => format!("{}{year}", j::s(r, "title")),
    }
}

/// Entry point for `arrtui act …`, after telemetry and TLS are set up.
pub async fn main(args: &[String], clients: &Clients) -> Result<()> {
    let (cmd, kind) = match (args.first().map(String::as_str), args.get(1).and_then(|k| Kind::parse(k))) {
        (Some(c @ ("request" | "status" | "lookup")), Some(k)) => (c.to_string(), k),
        _ => bail!("usage: arrtui act request|status|lookup film|series|anime|album|artist [--dry-run]"),
    };
    let dry_run = args.iter().any(|a| a == "--dry-run");
    let trace_id = tend::protocol::trace_from_env();
    let adopted = trace_id.is_some();
    let trace_id = trace_id.unwrap_or_else(crate::telemetry::new_trace_id);
    let span = tracing::info_span!("act", cmd = %cmd, ?kind, trace_id = %trace_id);
    let outcome = crate::telemetry::with_trace(trace_id, async {
        tracing::info!(adopted, "act started: trace from TEND_TRACE_ID when the dispatcher passed one");
        // The dispatcher has its own timeout; this one keeps a hung service from outliving it.
        match tokio::time::timeout(Duration::from_secs(120), run(&cmd, kind, dry_run, clients)).await {
            Ok(o) => o,
            Err(_) => Outcome::new(State::Failed, "timed out after 120 s"),
        }
    })
    .instrument(span)
    .await;
    tracing::info!(state = %outcome.state, summary = %outcome.summary, "outcome");
    outcome.emit();
    Ok(())
}

use tracing::Instrument as _;

#[cfg(test)]
mod tests {
    #[test]
    fn a_series_is_requested_with_its_first_season_only() {
        use super::Kind;
        assert_eq!(Kind::Series.monitor(), "firstSeason");
        assert_eq!(Kind::Anime.monitor(), "firstSeason");
        assert_eq!(Kind::Film.monitor(), "movieOnly");
        assert_eq!(Kind::Artist.monitor(), "all");
    }

    #[test]
    fn overviews_fold_to_one_line_and_cut() {
        assert_eq!(super::one_line("A  man\n\nwalks.", 600), "A man walks.");
        assert_eq!(super::one_line("abcdef", 3), "abc…");
    }

    #[test]
    fn years_come_off_the_end() {
        assert_eq!(super::split_year("Heat (1995)"), ("Heat".into(), Some(1995)));
        assert_eq!(super::split_year("Blade Runner 2049"), ("Blade Runner 2049".into(), None));
        assert_eq!(super::split_year("Dune (2021)"), ("Dune".into(), Some(2021)));
        assert_eq!(super::split_year("1917"), ("1917".into(), None));
        assert_eq!(super::split_year("Dune"), ("Dune".into(), None));
    }
}
