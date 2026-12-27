use std::{
    collections::HashMap,
    fs::{exists, read_to_string},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::Result;
use chariot_config::SourceOverride;
use serde::Deserialize;

use crate::{args::LocalConfigFormat, reporter::warning_line};

const DEFAULT_TOML_PATH: &str = ".chariot.toml";
const DEFAULT_JSON_PATH: &str = ".chariot.json";
const DEFAULT_LOGS_KEEP: usize = 1;

#[derive(Deserialize, Clone)]
#[serde(untagged)]
pub enum OverrideConfig {
    Simple(PathBuf),
    Detailed {
        path: PathBuf,

        #[serde(default)]
        patch: bool,

        #[serde(default)]
        prepare: bool,
    },
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct PackageConfig {
    pub enable_build_cache: bool,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
pub enum Never {
    Never,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(untagged, expecting = "a number of days or \"never\"")]
pub enum MaxAge {
    Days(u64),
    Never(Never),
}

impl MaxAge {
    fn duration(self) -> Option<Duration> {
        match self {
            Self::Days(days) => Some(Duration::from_secs(days * 24 * 60 * 60)),
            Self::Never(_) => None,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct GcToggleConfig {
    pub enabled: Option<bool>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct GcProfilesConfig {
    pub enabled: Option<bool>,
    pub max_age_days: Option<MaxAge>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct GcLogsConfig {
    pub enabled: Option<bool>,
    pub max_age_days: Option<MaxAge>,
    pub keep: Option<usize>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct GcConfig {
    pub auto: Option<bool>,
    pub enabled: Option<bool>,
    pub max_age_days: Option<MaxAge>,
    pub profiles: GcProfilesConfig,
    pub store: GcToggleConfig,
    pub build_dirs: GcToggleConfig,
    pub logs: GcLogsConfig,
    pub package_cache: GcToggleConfig,
}

pub struct GcLogsPolicy {
    pub max_age: Option<Duration>,
    pub keep: Option<usize>,
}

impl GcConfig {
    pub fn auto(&self) -> bool {
        self.auto.unwrap_or(true)
    }

    fn enabled(&self, enabled: Option<bool>) -> bool {
        enabled.or(self.enabled).unwrap_or(true)
    }

    fn max_age(&self, max_age: Option<MaxAge>) -> Option<Duration> {
        max_age.or(self.max_age_days).and_then(MaxAge::duration)
    }

    pub fn profiles(&self) -> Option<Duration> {
        match self.enabled(self.profiles.enabled) {
            true => self.max_age(self.profiles.max_age_days),
            false => None,
        }
    }

    pub fn store(&self) -> bool {
        self.enabled(self.store.enabled)
    }

    pub fn build_dirs(&self) -> bool {
        self.enabled(self.build_dirs.enabled)
    }

    pub fn package_cache(&self) -> bool {
        self.enabled(self.package_cache.enabled)
    }

    pub fn logs(&self) -> Option<GcLogsPolicy> {
        if !self.enabled(self.logs.enabled) {
            return None;
        }

        let max_age = self.max_age(self.logs.max_age_days);
        Some(GcLogsPolicy {
            max_age,
            keep: match (self.logs.keep, max_age) {
                (None, None) => Some(DEFAULT_LOGS_KEEP),
                (keep, _) => keep,
            },
        })
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct DepSetsConfig {
    pub enable_cache: bool,
    pub enable_dedup: Option<bool>,
}

impl DepSetsConfig {
    pub fn dedup(&self) -> bool {
        self.enable_dedup.unwrap_or(true)
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct CliConfig {
    pub pkgs: HashMap<String, PackageConfig>,
    pub tools: HashMap<String, PackageConfig>,
    pub source_overrides: HashMap<String, OverrideConfig>,
    pub depsets: DepSetsConfig,
    pub gc: GcConfig,
}

impl CliConfig {
    pub fn get_source_overrides(&self) -> Vec<SourceOverride> {
        self.source_overrides
            .iter()
            .map(|(name, config)| match config {
                OverrideConfig::Simple(path) => SourceOverride {
                    name: name.clone(),
                    path: path.clone(),
                    patched: false,
                    prepared: false,
                },
                OverrideConfig::Detailed { path, patch, prepare } => SourceOverride {
                    name: name.clone(),
                    path: path.clone(),
                    patched: *patch,
                    prepared: *prepare,
                },
            })
            .collect()
    }
}

impl LocalConfigFormat {
    fn default_path(&self) -> PathBuf {
        match self {
            Self::Toml => PathBuf::from(DEFAULT_TOML_PATH),
            Self::Json => PathBuf::from(DEFAULT_JSON_PATH),
        }
    }
}

pub fn parse_cli_config(format: Option<LocalConfigFormat>, path: Option<impl AsRef<Path>>) -> Result<CliConfig> {
    let (path, format) = match path {
        Some(path) => (path.as_ref().to_path_buf(), format.unwrap()),
        None => {
            let format = match format {
                None => {
                    if exists(DEFAULT_TOML_PATH)? {
                        LocalConfigFormat::Toml
                    } else {
                        LocalConfigFormat::Json
                    }
                }
                Some(format) => format,
            };

            (format.default_path(), format)
        }
    };

    if !exists(&path)? {
        return Ok(CliConfig::default());
    }

    let data = read_to_string(&path)?;

    let mut unknown_keys = Vec::new();
    let mut on_unknown = |key: serde_ignored::Path| unknown_keys.push(key.to_string());

    let config: CliConfig = match format {
        LocalConfigFormat::Toml => serde_ignored::deserialize(toml::Deserializer::parse(&data)?, &mut on_unknown)?,
        LocalConfigFormat::Json => serde_ignored::deserialize(&mut serde_json::Deserializer::from_str(&data), &mut on_unknown)?,
    };

    for key in unknown_keys {
        if format != LocalConfigFormat::Json || !key.starts_with('_') {
            eprintln!("{}", warning_line(&format!("Unknown key `{key}` in local config `{}`", path.display())));
        }
    }

    Ok(config)
}
