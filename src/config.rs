//! Configuration handling for shaztui.
//!
//! The config lives at `~/.config/shaztui/config.toml` and is created with
//! sensible defaults on first run. Parsing is intentionally forgiving: a broken
//! config falls back to defaults rather than preventing the TUI from starting.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Start capturing and identifying as soon as the TUI opens.
    pub auto_listen: bool,
    /// Length of the rolling audio window used for automatic identification.
    pub sample_window_secs: u64,
    /// Optional AcoustID key, reserved for future enrichment providers.
    pub acoustid_api_key: Option<String>,
    /// Optional shell hook executed with `x`. Receives SHAZTUI_TITLE,
    /// SHAZTUI_ARTIST, SHAZTUI_ALBUM environment variables.
    pub on_match_cmd: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            auto_listen: true,
            sample_window_secs: 8,
            acoustid_api_key: None,
            on_match_cmd: None,
        }
    }
}

pub fn config_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("shaztui")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

pub fn data_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("shaztui")
}

pub fn db_path() -> PathBuf {
    data_dir().join("shaztui.db")
}

impl Config {
    /// Load the config, creating it with defaults if absent. Never fails: a
    /// malformed config results in defaults so the app can always start.
    pub fn load() -> Self {
        match Self::load_or_create() {
            Ok(cfg) => cfg,
            Err(err) => {
                eprintln!("shaztui: could not load config ({err}), using defaults");
                Self::default()
            }
        }
    }

    pub fn load_or_create() -> Result<Self> {
        let path = config_path();
        if path.exists() {
            let text = fs::read_to_string(&path)
                .with_context(|| format!("reading {}", path.display()))?;
            let cfg: Config = toml::from_str(&text)
                .with_context(|| format!("parsing {}", path.display()))?;
            return Ok(cfg);
        }

        let cfg = Config::default();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let mut text = String::from(
            "# shaztui configuration\n# auto_listen: begin capturing desktop audio on startup\n# sample_window_secs: rolling window used for automatic identification\n",
        );
        text.push_str(&toml::to_string_pretty(&cfg)?);
        fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
        Ok(cfg)
    }
}
