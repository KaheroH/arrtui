//! Servarr push events over SignalR (`/signalr/messages`), the channel the services' own web UI
//! uses for live updates.
//!
//! Protocol (ASP.NET Core SignalR, JSON hub protocol over WebSocket):
//! 1. `POST /signalr/messages/negotiate?negotiateVersion=1` → `connectionToken`.
//! 2. WebSocket `GET /signalr/messages?id=<token>` with the `X-Api-Key` header.
//! 3. Send `{"protocol":"json","version":1}` + 0x1E; the server answers `{}` + 0x1E.
//! 4. Frames hold records separated by 0x1E. `type` 1 = invocation (`receiveMessage` with
//!    `{name, body: {action, resource}}`), 6 = ping, 7 = close.
//!
//! Each event is reduced to which kind of data changed and which top-level item (artist,
//! series, movie) it belongs to. The app refetches that data over the REST API, so payload
//! shapes that differ between services or versions never reach the UI.

use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};

use super::{json as j, Http};
use crate::app::Msg;

const RS: char = '\u{1e}';
/// The server drops clients silent for 30 s (SignalR's default `ClientTimeoutInterval`).
const PING_EVERY: Duration = Duration::from_secs(15);
const BACKOFF_MAX: Duration = Duration::from_secs(30);

/// Which data an event says changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// `queue`, `queue/details`, `queue/status`.
    Queue,
    /// `artist`, `series`, `movie`: the library list.
    Library,
    /// `album`, `track`, `trackfile`, `episode`, `episodefile`, `moviefile`: drill-down data.
    Children,
}

#[derive(Clone, Debug)]
pub struct Event {
    pub kind: Kind,
    pub name: String,
    pub action: String,
    /// The artist, series or movie the event belongs to, when the resource names one.
    pub item: Option<i64>,
}

#[derive(Clone, Debug)]
pub enum State {
    Connecting,
    Up,
    Down(String),
}

/// Map one `receiveMessage` argument to an event; `None` for names the Media view doesn't use
/// (`command`, `health`, `version`, `system/task`, …).
pub fn classify(arg: &Value) -> Option<Event> {
    let name = j::s(arg, "name");
    let body = arg.get("body").cloned().unwrap_or(Value::Null);
    let res = body.get("resource").cloned().unwrap_or(Value::Null);
    let (kind, item) = match name.as_str() {
        "queue" | "queue/details" | "queue/status" => (Kind::Queue, None),
        "artist" | "series" | "movie" => (Kind::Library, j::i(&res, "id")),
        "album" | "track" | "trackfile" => (Kind::Children, j::i(&res, "artistId")),
        "episode" | "episodefile" => (Kind::Children, j::i(&res, "seriesId")),
        "moviefile" => (Kind::Children, j::i(&res, "movieId")),
        _ => return None,
    };
    Some(Event { kind, action: j::s(&body, "action"), name, item })
}

/// Split a text frame into records and return the events in it, plus whether the server
/// asked to close (`type` 7).
pub fn parse_frame(text: &str) -> (Vec<Event>, bool) {
    let mut out = Vec::new();
    let mut close = false;
    for rec in text.split(RS).filter(|r| !r.trim().is_empty()) {
        let Ok(v) = serde_json::from_str::<Value>(rec) else {
            tracing::debug!(record_len = rec.len(), "signalr record is not JSON; skipped");
            continue;
        };
        match j::i(&v, "type") {
            Some(1) if j::s(&v, "target") == "receiveMessage" => {
                out.extend(v.get("arguments").map(j::arr).unwrap_or(&[]).iter().filter_map(classify));
            }
            Some(7) => close = true,
            _ => {}
        }
    }
    (out, close)
}

/// Keep one SignalR connection to `http`'s service open for the life of the app, reconnecting
/// with backoff (1 s doubling to 30 s). Sends `Msg::LiveState` on every state change and
/// `Msg::Live` per relevant event.
#[tracing::instrument(name = "live", skip_all, fields(service = %http.service, peer = %http.service))]
pub async fn run(http: Http, tx: UnboundedSender<Msg>) {
    let id = http.service;
    let mut backoff = Duration::from_secs(1);
    loop {
        if tx.send(Msg::LiveState(id, State::Connecting)).is_err() {
            return;
        }
        let started = std::time::Instant::now();
        let reason = match session(&http, &tx).await {
            Ok(()) => "server closed the connection".to_string(),
            Err(e) => e,
        };
        if tx.send(Msg::LiveState(id, State::Down(reason.clone()))).is_err() {
            return;
        }
        // A session that stayed up a while resets the backoff; one that failed at once grows it.
        if started.elapsed() > BACKOFF_MAX {
            backoff = Duration::from_secs(1);
        }
        tracing::warn!(%reason, retry_in_s = backoff.as_secs(), "signalr down; Media polls this service until it reconnects");
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(BACKOFF_MAX);
    }
}

async fn session(http: &Http, tx: &UnboundedSender<Msg>) -> Result<(), String> {
    let id = http.service;
    let key = http.key.as_ref().map_err(|e| format!("no API key ({e})"))?;
    let Some(host) = http.base.strip_prefix("http://") else {
        return Err(format!("base URL {} is not http://; WebSocket over TLS is not built in", http.base));
    };

    let resp = http
        .client
        .post(format!("{}/signalr/messages/negotiate", http.base))
        .query(&[("negotiateVersion", "1")])
        .header("X-Api-Key", key)
        .send()
        .await
        .map_err(|e| format!("negotiate: {e}"))?;
    let status = resp.status();
    let body: Value = resp.json().await.map_err(|e| format!("negotiate: HTTP {status}: decoding: {e}"))?;
    let token = j::s(&body, "connectionToken");
    if !status.is_success() || token.is_empty() {
        return Err(format!("negotiate: HTTP {status}, connectionToken empty: {}", token.is_empty()));
    }
    tracing::debug!(%status, "signalr negotiated");

    // The token goes in the query (the protocol requires it); the key only in a header, so
    // neither the logged URL nor errors carry it.
    let url = format!("ws://{host}/signalr/messages");
    let mut req = format!("{url}?id={token}").into_client_request().map_err(|e| format!("request {url}: {e}"))?;
    req.headers_mut().insert("X-Api-Key", key.parse().map_err(|_| "API key is not a valid header value".to_string())?);
    let (ws, _) = tokio::time::timeout(Duration::from_secs(5), tokio_tungstenite::connect_async(req))
        .await
        .map_err(|_| format!("connect {url}: timed out after 5 s"))?
        .map_err(|e| format!("connect {url}: {e}"))?;
    let (mut sink, mut stream) = ws.split();

    sink.send(Message::text(format!("{{\"protocol\":\"json\",\"version\":1}}{RS}")))
        .await
        .map_err(|e| format!("handshake send: {e}"))?;
    match tokio::time::timeout(Duration::from_secs(5), stream.next()).await {
        Ok(Some(Ok(Message::Text(t)))) if t.trim_end_matches(RS).trim() == "{}" => {}
        Ok(Some(Ok(m))) => return Err(format!("handshake: unexpected reply: {}", m.to_text().unwrap_or("<binary>"))),
        Ok(Some(Err(e))) => return Err(format!("handshake: {e}")),
        Ok(None) => return Err("handshake: connection closed".into()),
        Err(_) => return Err("handshake: no reply in 5 s".into()),
    }
    tracing::info!("signalr connected; Media updates for this service are pushed");
    if tx.send(Msg::LiveState(id, State::Up)).is_err() {
        return Ok(());
    }

    let mut ping = tokio::time::interval(PING_EVERY);
    ping.tick().await;
    let mut received = 0u64;
    loop {
        tokio::select! {
            _ = ping.tick() => {
                sink.send(Message::text(format!("{{\"type\":6}}{RS}"))).await.map_err(|e| format!("ping: {e}"))?;
            }
            m = stream.next() => match m {
                Some(Ok(Message::Text(t))) => {
                    let (events, close) = parse_frame(&t);
                    for e in events {
                        received += 1;
                        tracing::trace!(name = %e.name, action = %e.action, item = ?e.item, kind = ?e.kind, "signalr event");
                        if tx.send(Msg::Live(id, e)).is_err() {
                            return Ok(());
                        }
                    }
                    if close {
                        tracing::info!(received, "signalr close record from server");
                        return Ok(());
                    }
                }
                Some(Ok(Message::Close(f))) => {
                    tracing::info!(received, frame = ?f, "websocket closed by server");
                    return Ok(());
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(format!("read: {e}")),
                None => return Ok(()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_split_and_classify() {
        let f = concat!(
            r#"{"type":1,"target":"receiveMessage","arguments":[{"body":{"action":"updated","resource":{"id":816,"artistId":15,"albumId":638}},"name":"trackfile"}]}"#,
            "\u{1e}",
            r#"{"type":6}"#,
            "\u{1e}",
            r#"{"type":1,"target":"receiveMessage","arguments":[{"body":{"action":"sync"},"name":"queue"}]}"#,
            "\u{1e}",
            r#"{"type":1,"target":"receiveMessage","arguments":[{"body":{"action":"updated","resource":{"id":3}},"name":"command"}]}"#,
            "\u{1e}",
            r#"{"type":1,"target":"receiveMessage","arguments":[{"body":{"action":"updated","resource":{"id":4,"artistName":"WILLOW"}},"name":"artist"}]}"#,
            "\u{1e}",
        );
        let (ev, close) = parse_frame(f);
        assert!(!close);
        let got: Vec<_> = ev.iter().map(|e| (e.kind, e.name.as_str(), e.item)).collect();
        assert_eq!(got, vec![(Kind::Children, "trackfile", Some(15)), (Kind::Queue, "queue", None), (Kind::Library, "artist", Some(4))]);
        assert!(parse_frame("{\"type\":7}\u{1e}").1);
    }
}
