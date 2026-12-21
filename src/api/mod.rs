//! HTTP plumbing shared by every service client.

pub mod arr;
pub mod jellyfin;
pub mod live;
pub mod sab;
pub mod seerr;

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use reqwest::{Client, Method};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;
use tracing::{field, Level, Span};

use crate::{
    config::Config,
    services::{ApiKind, ServiceId},
    telemetry::current_trace_id,
};

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("{service}: no API key ({reason})")]
    NoKey { service: ServiceId, reason: String },
    #[error("{service}: {method} {path}: {source}")]
    Transport {
        service: ServiceId,
        method: Method,
        path: String,
        #[source]
        source: reqwest::Error,
    },
    #[error("{service}: {method} {path}: HTTP {status}: {body}")]
    Status {
        service: ServiceId,
        method: Method,
        path: String,
        status: u16,
        body: String,
    },
    #[error("{service}: {path}: decoding response: {source} (body starts: {body_prefix})")]
    Decode {
        service: ServiceId,
        path: String,
        #[source]
        source: serde_json::Error,
        body_prefix: String,
    },
}

#[derive(Clone, Copy, Debug)]
pub enum Auth {
    Header(&'static str),
    Query(&'static str),
}

#[derive(Clone)]
pub struct Http {
    pub service: ServiceId,
    client: Client,
    base: String,
    key: Result<String, String>,
    auth: Auth,
}

fn prefix(bytes: &[u8], n: usize) -> String {
    String::from_utf8_lossy(&bytes[..bytes.len().min(n)]).into_owned()
}

impl Http {
    pub fn new(service: ServiceId, client: Client, base: String, key: Result<String, String>, auth: Auth) -> Self {
        Self { service, client, base, key, auth }
    }

    /// One request. The URL logged and returned in errors never contains the key.
    pub async fn send<B: Serialize + ?Sized>(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<&B>,
        authenticated: bool,
    ) -> Result<Vec<u8>, ApiError> {
        self.send_timeout(method, path, query, body, authenticated, None).await
    }

    /// `send` with a per-request timeout replacing the client's 15 s (interactive search waits
    /// on every indexer).
    #[tracing::instrument(
        name = "http",
        skip_all,
        fields(service = %self.service, peer = %self.service, method = %method, path = %path, timeout_s = timeout.map(|t| t.as_secs()),
               status = field::Empty, bytes = field::Empty, elapsed_ms = field::Empty),
        err(Display, level = "warn")
    )]
    pub async fn send_timeout<B: Serialize + ?Sized>(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<&B>,
        authenticated: bool,
        timeout: Option<Duration>,
    ) -> Result<Vec<u8>, ApiError> {
        let url = format!("{}{}", self.base, path);
        let mut rb = self.client.request(method.clone(), &url).query(query);
        if let Some(t) = timeout {
            rb = rb.timeout(t);
        }
        if authenticated {
            let key = self.key.as_ref().map_err(|e| ApiError::NoKey {
                service: self.service,
                reason: e.clone(),
            })?;
            rb = match self.auth {
                Auth::Header(h) => rb.header(h, key),
                Auth::Query(q) => rb.query(&[(q, key)]),
            };
        }
        if let Some(t) = current_trace_id() {
            rb = rb.header("X-Trace-Id", t);
        }
        if let Some(b) = body {
            rb = rb.json(b);
        }
        let started = Instant::now();
        let transport = |e: reqwest::Error| ApiError::Transport {
            service: self.service,
            method: method.clone(),
            path: path.to_string(),
            source: e.without_url(),
        };
        let resp = rb.send().await.map_err(transport)?;
        let status = resp.status();
        let bytes = resp.bytes().await.map_err(transport)?;
        let span = Span::current();
        span.record("status", status.as_u16());
        span.record("bytes", bytes.len());
        span.record("elapsed_ms", started.elapsed().as_millis() as u64);
        if tracing::enabled!(Level::TRACE) {
            tracing::trace!(body_prefix = %prefix(&bytes, 512), "response body prefix");
        }
        if !status.is_success() {
            return Err(ApiError::Status {
                service: self.service,
                method,
                path: path.to_string(),
                status: status.as_u16(),
                body: prefix(&bytes, 300),
            });
        }
        Ok(bytes.to_vec())
    }

    fn decode<T: DeserializeOwned>(&self, path: &str, bytes: &[u8]) -> Result<T, ApiError> {
        serde_json::from_slice(bytes).map_err(|e| {
            tracing::warn!(service = %self.service, path, error = %e, bytes = bytes.len(), "response did not match expected shape");
            ApiError::Decode {
                service: self.service,
                path: path.to_string(),
                source: e,
                body_prefix: prefix(bytes, 200),
            }
        })
    }

    pub async fn get<T: DeserializeOwned>(&self, path: &str, query: &[(&str, String)]) -> Result<T, ApiError> {
        let b = self.send::<()>(Method::GET, path, query, None, true).await?;
        self.decode(path, &b)
    }

    pub async fn get_public<T: DeserializeOwned>(&self, path: &str) -> Result<T, ApiError> {
        let b = self.send::<()>(Method::GET, path, &[], None, false).await?;
        self.decode(path, &b)
    }

    pub async fn post<B: Serialize + ?Sized>(&self, path: &str, body: &B) -> Result<Value, ApiError> {
        self.with_body(Method::POST, path, body).await
    }

    pub async fn put<B: Serialize + ?Sized>(&self, path: &str, body: &B) -> Result<Value, ApiError> {
        self.with_body(Method::PUT, path, body).await
    }

    pub async fn delete(&self, path: &str) -> Result<(), ApiError> {
        self.send::<()>(Method::DELETE, path, &[], None, true).await.map(|_| ())
    }

    pub async fn delete_body<B: Serialize + ?Sized>(&self, path: &str, body: &B) -> Result<(), ApiError> {
        self.send(Method::DELETE, path, &[], Some(body), true).await.map(|_| ())
    }

    async fn with_body<B: Serialize + ?Sized>(&self, method: Method, path: &str, body: &B) -> Result<Value, ApiError> {
        let b = self.send(method, path, &[], Some(body), true).await?;
        if b.is_empty() {
            return Ok(Value::Null);
        }
        self.decode(path, &b)
    }

    pub async fn get_slow<T: DeserializeOwned>(&self, path: &str, query: &[(&str, String)], timeout: Duration) -> Result<T, ApiError> {
        let b = self.send_timeout::<()>(Method::GET, path, query, None, true, Some(timeout)).await?;
        self.decode(path, &b)
    }
}

/// One client per service, built once from config.
pub struct Clients {
    pub arr: HashMap<ServiceId, arr::ArrClient>,
    pub sab: Option<sab::SabClient>,
    pub jellyfin: Option<jellyfin::JellyfinClient>,
    pub seerr: Option<seerr::SeerrClient>,
    pub key_error: Option<String>,
    /// HTTPS client for poster CDNs (no API key). Separate so local calls never use TLS.
    pub remote: Client,
}

impl Clients {
    #[tracing::instrument(skip_all)]
    pub fn build(cfg: &Config) -> Self {
        let key = cfg.read_api_key();
        let client = Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .connect_timeout(std::time::Duration::from_secs(3))
            // Servarr answers unauthenticated non-API paths with 302 → /login; following it would
            // turn an auth failure into a 200 HTML page. Surface the 302 instead.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("reqwest client with static settings");
        let mut arr = HashMap::new();
        let (mut sab_c, mut jf, mut seerr_c) = (None, None, None);
        for id in ServiceId::ALL {
            let Some(base) = cfg.base_url(id) else { continue };
            let mk = |auth| Http::new(id, client.clone(), base.clone(), key.clone(), auth);
            match id.api() {
                ApiKind::Arr(prefix) => {
                    arr.insert(id, arr::ArrClient { http: mk(Auth::Header("X-Api-Key")), prefix, id });
                }
                ApiKind::Sabnzbd => sab_c = Some(sab::SabClient { http: mk(Auth::Query("apikey")) }),
                ApiKind::Jellyfin => jf = Some(jellyfin::JellyfinClient { http: mk(Auth::Header("X-Emby-Token")) }),
                ApiKind::Seerr => seerr_c = Some(seerr::SeerrClient { http: mk(Auth::Header("X-Api-Key")) }),
                ApiKind::None => {}
            }
            tracing::debug!(service = %id, base = %base, "client configured");
        }
        let remote = Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .user_agent(concat!("arrtui/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("reqwest client with static settings");
        Self { arr, sab: sab_c, jellyfin: jf, seerr: seerr_c, key_error: key.err(), remote }
    }
}

/// Helpers for pulling fields out of loosely-typed JSON.
pub mod json {
    use serde_json::Value;

    pub fn s(v: &Value, k: &str) -> String {
        match v.get(k) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => String::new(),
            Some(other) => other.to_string(),
        }
    }
    pub fn i(v: &Value, k: &str) -> Option<i64> {
        v.get(k).and_then(Value::as_i64)
    }
    pub fn f(v: &Value, k: &str) -> Option<f64> {
        v.get(k).and_then(Value::as_f64)
    }
    pub fn b(v: &Value, k: &str) -> Option<bool> {
        v.get(k).and_then(Value::as_bool)
    }
    pub fn arr(v: &Value) -> &[Value] {
        v.as_array().map(Vec::as_slice).unwrap_or(&[])
    }
}

/// GET an absolute URL (poster CDN). Errors carry the host only, not the full URL.
#[tracing::instrument(skip(client), fields(peer = "poster-cdn", host = tracing::field::Empty, status = tracing::field::Empty, bytes = tracing::field::Empty), err(Display, level = "warn"))]
pub async fn fetch_remote(client: &Client, url: &str) -> Result<Vec<u8>, String> {
    let host = reqwest::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default();
    Span::current().record("host", host.as_str());
    let resp = client.get(url).send().await.map_err(|e| format!("{host}: {}", e.without_url()))?;
    let status = resp.status();
    Span::current().record("status", status.as_u16());
    let bytes = resp.bytes().await.map_err(|e| format!("{host}: {}", e.without_url()))?;
    Span::current().record("bytes", bytes.len());
    if !status.is_success() {
        return Err(format!("{host}: HTTP {}", status.as_u16()));
    }
    Ok(bytes.to_vec())
}

pub fn human_bytes(b: f64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    // + 0.0 turns -0.0 (an empty f64 sum) into 0.0.
    let mut v = b + 0.0;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{v:.0} {}", UNITS[u]) } else { format!("{v:.1} {}", UNITS[u]) }
}
