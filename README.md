# arrtui

A terminal UI for the nixflix stack on `htpc`: Sonarr, Sonarr anime, Radarr, Lidarr, Prowlarr, SABnzbd, Jellyfin, Seerr and Recyclarr. It runs on `htpc` itself, so from a laptop or from Termux on a phone you SSH in and run `arrtui`. Every key is a single key, with no Ctrl or Alt chords.

The top line is a breadcrumb of where you are (`Media › Sonarr › Monk › Season 1 › releases: Monk S01E01`) with the view numbers `1 2 3 4 5` on the right, the current one highlighted. When the path is wider than the screen, the middle crumbs collapse to `…`.

## Layouts

There are two layouts. Large shows list and detail together (side by side from 140 columns, stacked below that) with every column. Small shows one pane at a time: the list fills the screen, Enter opens the selected item's detail full-screen, and Esc goes back. Low-priority columns are dropped.

The layout is picked by terminal width on every frame: Small below `layout.small_below` columns (default 100), Large otherwise. `--layout small|large` or `layout.mode` pins one, and `L` cycles small → large → auto while running.

## Graphics

In kitty, arrtui draws with the kitty graphics protocol: status dots, progress bars, the SABnzbd speed and log-rate charts, per-service log sparklines, and posters on the Media details. Images go through Unicode placeholders, so each one is transmitted once and then redrawn as ordinary cells.

At start-up arrtui queries the terminal. If kitty graphics are answered it uses them, otherwise it uses `graphics.fallback`: `text` (default; `●`, `▁▂▃` sparklines, `█` bars, poster URL as a line) or `halfblocks` (`▀` cells with 24-bit colour, two pixels per cell). `--graphics auto|kitty|halfblocks|off` or `graphics.mode` overrides the query, and the `?` screen lists what was detected and why that mode was chosen. tmux is not passed through, so inside tmux the fallback applies.

`arrtui demo-graphics [--image PATH]` draws the same poster, chart, bars and dots with all three renderers side by side (one at a time below 90 columns, Tab to switch). Without `--image` it uses the first `folder.jpg`/`poster.jpg` under `/data/media/{tv,movies,anime}`.

Kitty images go over shared memory when the terminal runs on `htpc` itself (it reads `/dev/shm`), otherwise zlib-compressed over the tty. Raw base64 is never chosen when either is available. Over a link without shared memory (SSH), arrtui measures the link at start-up: three DA1 round trips and a 144 KB kitty `a=q` load-test (nothing stored). For each graphic class it predicts the bytes of one update from the cell size and the compression ratios measured by `bench-graphics`. If the transfer at the measured rate would exceed `graphics.budget_ms` (default 25), it draws that class as text. The `?` screen and the log list the link figures and each class's decision.

Charts (log rates, status sparklines, SABnzbd speed) take new data every 15 s, and their titles say when (`chart at HH:MM:SS`). Changing the Logs service filter shows the new chart at once. Text figures in titles, such as the current speed, stay live.

Encoded images are cached. A generated image (dot, bar, chart) that isn't drawn for 10 frames is dropped, posters beyond the 8 most recently drawn are dropped, and decoded RGBA is capped at 48 MB. Dropped images are deleted in kitty too (`a=d,d=I`). Decoded posters in memory are capped at 32 (≤ 300×450 each).

`arrtui bench-graphics [--iterations N] [--image PATH]` measures every graphic with every renderer the terminal supports (text, half-blocks, kitty raw, kitty zlib, kitty shared memory). For each frame it records CPU build time, draw + flush time, the wait until the terminal answers DA1, bytes written, and the memory growth of arrtui and of the local kitty process. Each case is drawn N times with fresh data, then once unchanged. Results go to `~/.local/state/arrtui/logs/bench-<time>.{jsonl,txt}`.

Posters come from the service's `/api/v3/mediacover/…` (the bare `/MediaCover` path only accepts a browser session and redirects to `/login`). Lookup results not yet in the library carry only the remote URL (TheTVDB, TMDB), fetched directly unless `graphics.remote_posters = false`. `graphics.posters = false` turns posters off.

## Views

Keys are classic Colemak: `n`/`e` move the selection, `N`/`E` scroll the detail, and `h`/`i` move left and right (a form's choices, Config's services, and out of and into Media's levels). The arrows, Tab, Enter and Esc work too.

| # | View | Source |
|---|---|---|
| 1 | Status | `systemctl show`/`list-units`, each service's `/system/status` and `/health` (SABnzbd: `mode=warnings`), cgroup accounting, /proc, sysfs, and API counters |
| 2 | Media | Library, drill-down and add, per service (`t` cycles Sonarr, Sonarr anime, Radarr, Lidarr) |
| 3 | Activity | Each *arr `/queue` plus SABnzbd `mode=queue`; `h` switches to SABnzbd history |
| 4 | Logs | `journalctl -o json --follow` for every service unit and its nixflix setup oneshots |
| 5 | Config | The service's block from `modules/nixflix/default.nix` (secret literals masked), live settings from the API, and unit state |

### Status

The Large layout opens with a one-line host strip: load averages, CPU, RAM, free space per filesystem in `disk_paths` (paths on the same filesystem are listed together), and each GPU's `gpu_busy_percent` and `vcn_busy_percent`. The services table adds the unit's CPU (% of one core, as `systemd-cgtop` shows it), MemoryCurrent and network-in rate. The selected service's detail stacks one-row charts on a shared time axis (CPU, memory, network in and out, disk read and write) with the last and highest values. Below them come the unit's raw cgroup totals from `systemctl show` and the API counters:

- Sonarr, Radarr and Lidarr: `/queue`, `/wanted/missing` and `/wanted/cutoff` totals, and `/rootfolder` free and total space.
- Prowlarr: `/indexerstats` per indexer, plus the queries since arrtui started.
- SABnzbd: `mode=queue` status, items, MB left and disk space.
- Jellyfin: `/Sessions` active in the last 10 minutes, those with a `NowPlayingItem` and those with a `TranscodingInfo`.

`h` swaps the detail for the host: CPU (% of all threads), RAM used (MemTotal − MemAvailable) and per-GPU charts, then the raw figures with their sources. In the Small layout, the host view replaces the list, and Esc goes back.

Units and host are sampled every 5 s and API counters every 60 s. The last hour stays in memory and is lost on quit. Rates come from consecutive cgroup counters, and a counter that drops (the unit restarted) gives 0 for that interval. Units without accounting show `[not set]`. Seerr has no counters, because its `/request/count` answers 403 to the API key.

### Media

Enter goes down a level and Esc comes back up: series › seasons › episodes in Sonarr, artist › albums › tracks in Lidarr. Radarr movies have no level below the list. `i` goes down a level too, and `h` comes back up. On every level, `I` opens an interactive search for the selection, as a releases level of its own.

| Level | Lists | Keys and the request each one sends |
|---|---|---|
| Library | `/series`, `/movie`, `/artist` | `m` `PUT /series\|movie\|artist/editor {monitored}` · `s` `SeriesSearch` / `MoviesSearch` / `ArtistSearch` · Radarr: `I` releases, `x` `DELETE /moviefile/{id}` · `a` add · `/` filter |
| Seasons | `/series/{id}` seasons, with `/episode` and `/episodefile` | `m` `PUT /series/{id}` with the season's flag, then `PUT /episode/monitor` for its episodes · `s` `SeasonSearch` · `I` `GET /release?seriesId&seasonNumber` |
| Episodes | the season's episodes and their files | `m` `PUT /episode/monitor` · `s` `EpisodeSearch` · `I` `GET /release?episodeId` · `x` `DELETE /episodefile/{id}` |
| Albums | `/album?artistId` | `m` `PUT /album/monitor` · `s` `AlbumSearch` · `I` `GET /release?albumId` |
| Tracks | `/track?albumId` with `/trackfile` | `x` `DELETE /trackfile/{id}` (Lidarr monitors and searches by album) |
| Releases | `GET /release` (the service queries every indexer; up to 120 s) | `g` `POST /release {guid, indexerId}` · `r` query again |

Space marks the cursor row and moves down, `v` marks from the last Space to the cursor, and `V` marks every visible row (or clears them when all are marked). With rows marked, `m`, `s` and `x` act on every visible marked row: `m` monitors them all if any is unmonitored, otherwise unmonitors them all. Enter, `I` and `g` always use the cursor row. Marks are kept per level by id, so they survive reloads, and a filter that hides marked rows shows `N marked (M hidden)` in the breadcrumb. Hidden rows are left out of actions. While marks exist, the detail pane starts with the selection's totals (count, monitored, files, size). Esc clears the marks before it leaves the level. Requests with several ids go out as one request where the API takes a list (`*/editor`, `/episode/monitor`, `/album/monitor`, `MoviesSearch`, `EpisodeSearch`, `AlbumSearch`, `DELETE /episodefile|moviefile|trackfile/bulk`). `SeriesSearch`, `ArtistSearch` and `SeasonSearch` take one id, so those go out as one command per row, and the confirm says how many.

In the Small layout, `o` opens the detail pane on any level, because Enter drills down where there is a level below.

Monitor toggles apply at once. Searches, grabs and deletes ask first, and the confirm shows the request and the file path, quality and size. Releases are sorted approved first, then by custom format score, then by size, and the detail lists the service's rejection reasons verbatim. After a change the library and every open level are fetched again.

The library updates live. arrtui keeps one SignalR connection per service (`/signalr/messages`, the channel the services' own web UI uses), authenticated with the `X-Api-Key` header. Events are collected for 750 ms and then turned into refetches over the REST API: `queue*` events refetch the queue, `artist`/`series`/`movie` events the library list, and `album`, `track`, `trackfile`, `episode`, `episodefile` and `moviefile` events the list plus any open level of the item they name. A service not in view is marked stale and reloaded when you switch to it. The cursor stays on the same item when rows are added or reordered. If the connection is down, Media polls the shown service instead, every 5 s for the queue and every 30 s for the library, and reconnects with a backoff from 1 s up to 30 s. After a reconnect everything for that service is fetched once.

Under the list (Large layout) a strip shows the shown service's `/queue`. Its height follows the row count, up to a third of the pane, and it's hidden when the queue is empty. Rows for the item under the cursor (the drill-down's artist, series or movie on deeper levels) are marked `▶` and listed first. The title says how many rows there are, how many belong to the cursor item, and whether the connection is live or polling, with the error if it's down. The detail pane adds a "Queue (this item)" section with each of those downloads' status, progress, client and the service's raw status messages. In the Small layout `w` swaps the list for the strip, and `w` or Esc swaps it back.

`a` switches the Media view to add: it opens the query line, runs `series/lookup`, `movie/lookup` or `artist/lookup` for the service in view, and Enter on a result opens the add form. The form has a quality profile, root folder, monitor option and search toggle, then sends `POST /series`, `/movie` or `/artist`. For Lidarr the form adds a metadata profile and `monitorNewItems` (all, new, none). It follows Lidarr's own add-artist form: the metadata profile "None" isn't offered, `monitored` is always true, and `monitor` (all, future, missing, existing, first, latest, none) picks the albums. Esc goes back to the library.

The Logs view has two modes. Grouped collapses messages by pattern (numbers, paths, GUIDs and quoted strings become tokens) and shows a count, first and last seen, and units. Raw shows every record, newest first. A record's level comes from the app's own line prefix where it has one, and otherwise from journald's `PRIORITY`. The detail pane says which source was used.

Config is read-only through the APIs because nixflix rewrites those settings on every rebuild. In the Config view, `o` opens the Nix module in `$VISUAL`/`$EDITOR` at the service's block, `d` shows `git diff` for the flake, `b` runs `nixos-rebuild build`, and `R` runs `sudo nixos-rebuild switch` once you confirm. Both rebuilds run in the real terminal (so sudo can prompt), and their output is also written to `~/.local/state/arrtui/logs/rebuild-<time>-<trace>.log`.

## tend actions

`arrtui act` is what the tend dispatcher runs for the film, series, anime, album and artist types. It reads the task as JSON on stdin and prints one tend outcome, with no TUI:

```
arrtui act request film|series|anime|album|artist [--dry-run]
arrtui act status  film|series|anime|album|artist
arrtui act lookup  film|series|anime|album|artist
```

`request` looks the description up (`Heat (1995)`: a year in parentheses picks between matches, and albums are `Title by Artist`) and adds it with the add form's defaults: the first quality profile, root folder and metadata profile, monitoring as the form's first option (a series or anime: its first season only, so only that is fetched; later seasons are `m` in arrtui), and a search started. Something already in the library isn't added twice, and its status is reported instead. `--dry-run` stops before the add. The reply sets `tend_ref` (`radarr:42`, `sonarr-anime:7`, `lidarr-album:…`).

`lookup` is the same search with nothing added, for something watched or heard elsewhere and logged ad hoc (`tend_stage:logged`): it replies `ready` with the fields below, and sets `tend_ref` only when the item is already in the library.

All three also fill in what the task doesn't have yet: `released`, `genres` and `overview` for everything, `runtime` for films and series, a film's `director` (from `/credit`, library items only), a series' `episodes_total` (seasons 1 and up, library items only, since lookups have no statistics), and an album's `artist` and `tracks`. A value already on the task is kept, so one edited in forgelink isn't put back.

`status` reads that ref back: `ready` once there's a file, `grabbed` with its progress while it's in the download queue, `wanted` otherwise, and `failed` when the item is gone. The dispatcher follows it every 15 minutes until it's ready. Logs go to `arrtui-act.<UTC date>.jsonl`, under the trace ID from `TEND_TRACE_ID`.

## Files

- Settings: `~/.config/arrtui/config.toml`, every key optional. Defaults match `htpc`, and the keys are documented in `src/config.rs`. Example with the disk, layout and graphics defaults:

  ```toml
  disk_paths = ["/", "/data"]  # host strip: free space per filesystem

  [layout]
  mode = "auto"        # auto | small | large
  small_below = 100

  [graphics]
  mode = "auto"        # auto | kitty | halfblocks | off
  fallback = "text"    # text | halfblocks
  posters = true
  remote_posters = true
  budget_ms = 25.0     # SSH: classes whose predicted transfer per update exceeds this are drawn as text
  shared_memory = true # offer kitty /dev/shm transmission (same machine only)
  ```
- API key: `/run/secrets/arrtui_api_key`, or `ARRTUI_API_KEY_FILE`.
- arrtui's own log: `~/.local/state/arrtui/logs/arrtui.<UTC date>.jsonl`, with the filter set by `ARRTUI_LOG` (default `info,arrtui=debug`). Each user action has a `trace_id`. It's sent as `X-Trace-Id` on HTTP requests and as `ARRTUI_TRACE_ID` to child processes.

## Install

The package is `package.nix`, and the flake exposes it as `packages.x86_64-linux.default`. Once the repo has a commit, add it to the NixOS flake:

```nix
# flake.nix inputs
arrtui = {
  url = "git+file:///home/kaheroh/ghq/github.com/KaheroH/arrtui";
  inputs.nixpkgs.follows = "nixpkgs";
};

# in the htpc home-manager or system packages
inputs.arrtui.packages.${pkgs.system}.default
```

## Dependencies

Everything is Rust. Live updates use `tokio-tungstenite` without TLS (plain `ws://` to the local services); the SignalR JSON hub protocol on top of it is hand-written in `src/api/live.rs` (about 200 lines) rather than taken from a SignalR client crate. `ratatui-image` is built without its `chafa` feature, which would link the chafa C library. HTTPS (remote posters only) uses rustls with the `ring` provider rather than reqwest's default `aws-lc-rs`, which needs cmake and a C toolchain at build time. rustls marks `ring` deprecated because it lacks post-quantum key exchange.
