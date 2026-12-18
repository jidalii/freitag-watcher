//! Settings from `freitag.toml`, with defaults for anything left out.

use anyhow::{bail, Context, Result};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};

/// The file the watcher looks for in the current directory.
pub const DEFAULT_FILE: &str = "freitag.toml";
/// The starter config written by `freitag-watcher init`.
pub const EXAMPLE: &str = include_str!("../config.example.toml");

/// Shortest allowed quick-scan interval.
pub const MIN_INTERVAL: Duration = Duration::from_secs(10);
/// Largest page the store's product API serves.
pub const MAX_PAGE_SIZE: u32 = 500;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub models: Vec<String>,
    pub currency: Currency,
    pub database: PathBuf,
    pub scan: ScanConfig,
    pub full_scan: FullScanConfig,
    pub notify: NotifyConfig,
    pub server: ServerConfig,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScanConfig {
    #[serde(with = "humantime_serde")]
    pub interval: Duration,
    pub jitter_percent: u8,
    pub page_size: u32,
    pub window: [u32; 2],
    pub all_hours: bool,
    pub weekends: bool,
    #[serde(with = "humantime_serde")]
    pub outside_window: Option<Duration>,
    pub concurrency: usize,
    #[serde(with = "humantime_serde")]
    pub timeout: Duration,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct FullScanConfig {
    pub enabled: bool,
    #[serde(with = "humantime_serde")]
    pub every: Duration,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct NotifyConfig {
    pub desktop: bool,
    pub sold_out: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerConfig {
    pub enabled: bool,
    pub addr: SocketAddr,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            models: ["F306", "F155", "F553", "F14", "F41", "F42"]
                .map(String::from)
                .to_vec(),
            currency: Currency::Usd,
            database: PathBuf::from("data/freitag.db"),
            scan: ScanConfig::default(),
            full_scan: FullScanConfig::default(),
            notify: NotifyConfig::default(),
            server: ServerConfig::default(),
        }
    }
}

impl Default for ScanConfig {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(15 * 60),
            jitter_percent: 10,
            page_size: 48,
            window: [3, 12],
            all_hours: false,
            weekends: false,
            outside_window: None,
            concurrency: 4,
            timeout: Duration::from_secs(20),
        }
    }
}

impl Default for FullScanConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            every: Duration::from_secs(24 * 3600),
        }
    }
}

impl Default for NotifyConfig {
    fn default() -> Self {
        Self {
            desktop: true,
            sold_out: false,
        }
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            addr: SocketAddr::from(([127, 0, 0, 1], 8787)),
        }
    }
}

impl Config {
    /// Parse a TOML document. Relative paths stay relative; see [`Config::load`].
    pub fn from_toml(text: &str) -> Result<Self> {
        Ok(toml::from_str(text)?)
    }

    /// Read the config file: `explicit` if given (it must exist), else
    /// `./freitag.toml` if present, else built-in defaults. Returns the file used.
    pub fn load(explicit: Option<&Path>) -> Result<(Self, Option<PathBuf>)> {
        let path = match explicit {
            Some(path) => Some(path.to_path_buf()),
            None => Some(PathBuf::from(DEFAULT_FILE)).filter(|path| path.exists()),
        };
        let Some(path) = path else {
            return Ok((Self::default(), None));
        };
        let text =
            fs::read_to_string(&path).with_context(|| format!("Reading {}", path.display()))?;
        let mut config =
            Self::from_toml(&text).with_context(|| format!("Invalid config {}", path.display()))?;
        // A relative database path is relative to the config file, so the
        // watcher finds the same database whichever directory it starts in.
        if config.database.is_relative() {
            if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
                config.database = dir.join(&config.database);
            }
        }
        Ok((config, Some(path)))
    }

    /// Normalise model codes and reject settings that cannot work.
    pub fn validate(&mut self) -> Result<()> {
        let mut unique = BTreeSet::new();
        let mut models = Vec::new();
        for model in &self.models {
            let model = model.trim().to_ascii_uppercase();
            if model.is_empty() {
                continue;
            }
            if !is_model_code(&model) {
                bail!("Invalid model number {model:?} (expected something like F14 or F14-PP)");
            }
            if unique.insert(model.clone()) {
                models.push(model);
            }
        }
        if models.is_empty() {
            bail!("No models to watch; add some to `models`");
        }
        self.models = models;

        let scan = &self.scan;
        if scan.interval < MIN_INTERVAL {
            bail!(
                "scan.interval must be at least {}",
                humantime::format_duration(MIN_INTERVAL)
            );
        }
        if let Some(outside) = scan.outside_window {
            if outside < MIN_INTERVAL {
                bail!(
                    "scan.outside_window must be at least {}",
                    humantime::format_duration(MIN_INTERVAL)
                );
            }
        }
        if scan.jitter_percent > 50 {
            bail!("scan.jitter_percent must be 50 or less");
        }
        if !(1..=MAX_PAGE_SIZE).contains(&scan.page_size) {
            bail!("scan.page_size must be between 1 and {MAX_PAGE_SIZE}");
        }
        let [start, end] = scan.window;
        if start >= end || end > 24 {
            bail!("scan.window must be [start, end) hours with 0 <= start < end <= 24");
        }
        if !(1..=16).contains(&scan.concurrency) {
            bail!("scan.concurrency must be between 1 and 16");
        }
        if scan.timeout < Duration::from_secs(1) {
            bail!("scan.timeout must be at least 1s");
        }
        if self.full_scan.every < Duration::from_secs(10 * 60) {
            bail!("full_scan.every must be at least 10m");
        }
        Ok(())
    }
}

/// Model numbers look like `F14`, `R202`, `RF690` or `F14-PP`.
pub fn is_model_code(model: &str) -> bool {
    let (base, suffix) = match model.split_once('-') {
        Some((base, suffix)) => (base, Some(suffix)),
        None => (model, None),
    };
    let letters = base.bytes().take_while(u8::is_ascii_uppercase).count();
    let digits = &base[letters..];
    (1..=3).contains(&letters)
        && !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
        && suffix.is_none_or(|s| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        })
}

/// Each currency maps to one regional FREITAG store. Stock is shared between them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Currency {
    /// US dollar (US store).
    #[default]
    Usd,
    /// Chinese yuan (China store).
    Cny,
    /// Swiss franc (Switzerland store).
    Chf,
    /// Euro (Germany store).
    Eur,
    /// British pound (UK store).
    Gbp,
    /// Japanese yen (Japan store).
    Jpy,
}

impl Currency {
    /// Country the store API prices for, sent as `coFE-Custom-Configuration`.
    pub fn country(self) -> &'static str {
        match self {
            Self::Usd => "US",
            Self::Cny => "CN",
            Self::Chf => "CH",
            Self::Eur => "DE",
            Self::Gbp => "GB",
            Self::Jpy => "JP",
        }
    }

    /// Path prefix of the storefront, e.g. `en_US`.
    pub fn locale(self) -> &'static str {
        match self {
            Self::Usd => "en_US",
            Self::Cny => "en_CN",
            Self::Chf => "en_CH",
            Self::Eur => "en_DE",
            Self::Gbp => "en_GB",
            Self::Jpy => "en_JP",
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Usd => "USD",
            Self::Cny => "CNY",
            Self::Chf => "CHF",
            Self::Eur => "EUR",
            Self::Gbp => "GBP",
            Self::Jpy => "JPY",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_file_matches_defaults() {
        let example = Config::from_toml(EXAMPLE).unwrap();
        let default = Config::default();
        assert_eq!(
            serde_json::to_value(&example).unwrap(),
            serde_json::to_value(&default).unwrap()
        );
    }

    #[test]
    fn empty_file_gives_defaults() {
        let mut config = Config::from_toml("").unwrap();
        config.validate().unwrap();
        assert_eq!(config.models.len(), 6);
        assert_eq!(config.scan.interval, Duration::from_secs(900));
        assert!(config.server.enabled);
    }

    #[test]
    fn parses_durations_and_normalises_models() {
        let mut config = Config::from_toml(
            r#"
            models = ["f14", "F14", " f14-pp ", "rf690"]
            currency = "cny"
            [scan]
            interval = "30s"
            outside_window = "2h"
            [full_scan]
            every = "12h"
            "#,
        )
        .unwrap();
        config.validate().unwrap();
        assert_eq!(config.models, ["F14", "F14-PP", "RF690"]);
        assert_eq!(config.currency, Currency::Cny);
        assert_eq!(config.scan.interval, Duration::from_secs(30));
        assert_eq!(config.scan.outside_window, Some(Duration::from_secs(7200)));
        assert_eq!(config.full_scan.every, Duration::from_secs(12 * 3600));
    }

    #[test]
    fn rejects_bad_values() {
        assert!(Config::from_toml("unknown = 1").is_err());
        assert!(Config::from_toml("[scan]\ninterval = \"soon\"").is_err());
        for toml in [
            "models = [\"dexter\"]",
            "models = []",
            "[scan]\ninterval = \"5s\"",
            "[scan]\nwindow = [12, 3]",
            "[scan]\npage_size = 1000",
            "[full_scan]\nevery = \"1m\"",
        ] {
            let mut config = Config::from_toml(toml).unwrap();
            assert!(config.validate().is_err(), "{toml} should be rejected");
        }
    }

    #[test]
    fn model_codes() {
        for ok in ["F14", "F306", "R202", "RF690", "F14-PP", "A010"] {
            assert!(is_model_code(ok), "{ok}");
        }
        for bad in ["F", "14", "F14-", "FOUR14", "F1A", "f14"] {
            assert!(!is_model_code(bad), "{bad}");
        }
    }

    #[test]
    fn relative_database_follows_the_config_file() {
        let dir = std::env::temp_dir().join(format!("freitag-config-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("freitag.toml");
        fs::write(&path, "database = \"db/x.db\"").unwrap();
        let (config, used) = Config::load(Some(&path)).unwrap();
        assert_eq!(used.as_deref(), Some(path.as_path()));
        assert_eq!(config.database, dir.join("db/x.db"));
        fs::remove_dir_all(dir).unwrap();
    }
}
