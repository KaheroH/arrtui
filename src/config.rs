//! arrtui's own settings: `~/.config/arrtui/config.toml`, every key optional.
//!
//! ```toml
//! host = "127.0.0.1"
//! api_key_file = "/run/secrets/arrtui_api_key"
//! log_history_lines = 5000
//! disk_paths = ["/", "/data"]  # Status view host strip: free space per filesystem (deduplicated)
//! [ports]
//! sonarr = 8989
//! [nix]
//! flake_dir = "~/.config/nixos"
//! host = "htpc"
//! module = "modules/nixflix/default.nix"
//! [layout]
//! mode = "auto"          # auto | small | large  (CLI: --layout)
//! small_below = 100      # auto picks `small` below this many columns
//! [graphics]
//! mode = "auto"          # auto | kitty | halfblocks | off  (CLI: --graphics)
//! fallback = "text"      # what `auto` uses when the terminal has no kitty graphics: text | halfblocks
//! posters = true
//! remote_posters = true  # fetch search-result posters from image.tmdb.org / artworks.thetvdb.com
//! budget_ms = 25.0       # over a link without shared memory (SSH), a graphic whose predicted
//!                        # transfer per update exceeds this is drawn as text instead
//! shared_memory = true   # offer kitty the /dev/shm transmission (only works on the same machine)
//! ```

use std::{collections::HashMap, path::PathBuf};

use color_eyre::eyre::{Context as _, Result};
use serde::Deserialize;

use crate::services::ServiceId;

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub host: String,
    pub api_key_file: PathBuf,
    pub log_history_lines: u32,
    pub disk_paths: Vec<String>,
    pub ports: HashMap<String, u16>,
    pub nix: NixConfig,
    pub layout: LayoutConfig,
    pub graphics: GraphicsConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LayoutMode {
    Auto,
    Small,
    Large,
}

impl std::str::FromStr for LayoutMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "auto" => Ok(Self::Auto),
            "small" => Ok(Self::Small),
            "large" => Ok(Self::Large),
            o => Err(format!("layout must be auto, small or large, got {o:?}")),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LayoutConfig {
    pub mode: LayoutMode,
    pub small_below: u16,
}

impl Default for LayoutConfig {
    fn default() -> Self {
        Self { mode: LayoutMode::Auto, small_below: 100 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GraphicsMode {
    Auto,
    Kitty,
    Halfblocks,
    Off,
}

impl std::str::FromStr for GraphicsMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "auto" => Ok(Self::Auto),
            "kitty" => Ok(Self::Kitty),
            "halfblocks" => Ok(Self::Halfblocks),
            "off" => Ok(Self::Off),
            o => Err(format!("graphics must be auto, kitty, halfblocks or off, got {o:?}")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Fallback {
    Text,
    Halfblocks,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GraphicsConfig {
    pub mode: GraphicsMode,
    pub fallback: Fallback,
    pub posters: bool,
    pub remote_posters: bool,
    pub budget_ms: f64,
    pub shared_memory: bool,
}

impl Default for GraphicsConfig {
    fn default() -> Self {
        Self { mode: GraphicsMode::Auto, fallback: Fallback::Text, posters: true, remote_posters: true, budget_ms: 25.0, shared_memory: true }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NixConfig {
    pub flake_dir: PathBuf,
    pub host: String,
    pub module: PathBuf,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".into(),
            api_key_file: "/run/secrets/arrtui_api_key".into(),
            log_history_lines: 5000,
            disk_paths: vec!["/".into(), "/data".into()],
            ports: HashMap::new(),
            nix: NixConfig::default(),
            layout: LayoutConfig::default(),
            graphics: GraphicsConfig::default(),
        }
    }
}

impl Default for NixConfig {
    fn default() -> Self {
        Self {
            flake_dir: "~/.config/nixos".into(),
            host: "htpc".into(),
            module: "modules/nixflix/default.nix".into(),
        }
    }
}

fn expand_tilde(p: &std::path::Path) -> PathBuf {
    match p.strip_prefix("~") {
        Ok(rest) => dirs::home_dir().unwrap_or_default().join(rest),
        Err(_) => p.to_path_buf(),
    }
}

impl Config {
    pub fn path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("~/.config"))
            .join("arrtui/config.toml")
    }

    #[tracing::instrument(err)]
    pub fn load() -> Result<Self> {
        let path = Self::path();
        let mut cfg: Config = match std::fs::read_to_string(&path) {
            Ok(s) => toml::from_str(&s).wrap_err_with(|| format!("parsing {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::info!(path = %path.display(), "no config file, using built-in defaults");
                Config::default()
            }
            Err(e) => return Err(e).wrap_err_with(|| format!("reading {}", path.display())),
        };
        if let Ok(p) = std::env::var("ARRTUI_API_KEY_FILE") {
            tracing::info!(path = %p, "api_key_file taken from ARRTUI_API_KEY_FILE, overriding config");
            cfg.api_key_file = p.into();
        }
        cfg.api_key_file = expand_tilde(&cfg.api_key_file);
        cfg.nix.flake_dir = expand_tilde(&cfg.nix.flake_dir);
        tracing::info!(
            host = %cfg.host,
            api_key_file = %cfg.api_key_file.display(),
            flake_dir = %cfg.nix.flake_dir.display(),
            nix_host = %cfg.nix.host,
            port_overrides = cfg.ports.len(),
            layout = ?cfg.layout.mode,
            small_below = cfg.layout.small_below,
            graphics = ?cfg.graphics.mode,
            fallback = ?cfg.graphics.fallback,
            "config loaded"
        );
        Ok(cfg)
    }

    pub fn port(&self, id: ServiceId) -> Option<u16> {
        self.ports.get(id.name()).copied().or(id.default_port())
    }

    pub fn base_url(&self, id: ServiceId) -> Option<String> {
        self.port(id).map(|p| format!("http://{}:{}", self.host, p))
    }

    pub fn module_path(&self) -> PathBuf {
        self.nix.flake_dir.join(&self.nix.module)
    }

    /// The key is read once at startup. Failure is kept as text and shown, not fatal.
    #[tracing::instrument(skip(self), fields(path = %self.api_key_file.display()))]
    pub fn read_api_key(&self) -> std::result::Result<String, String> {
        match std::fs::read_to_string(&self.api_key_file) {
            Ok(s) if !s.trim().is_empty() => {
                tracing::info!(key_len = s.trim().len(), "api key read");
                Ok(s.trim().to_string())
            }
            Ok(_) => {
                tracing::warn!("api key file is empty");
                Err(format!("{}: file is empty", self.api_key_file.display()))
            }
            Err(e) => {
                tracing::warn!(error = %e, "api key unreadable; authenticated calls will be skipped");
                Err(format!("{}: {e}", self.api_key_file.display()))
            }
        }
    }
}
