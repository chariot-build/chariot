use std::{
    collections::HashMap,
    fs::{exists, read_to_string},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::Result;
use chariot_config::SourceOverride;
use serde::Deserialize;

use crate::args::LocalConfigFormat;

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

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LogsConfig {
    pub keep: Option<usize>,
    pub max_age_days: Option<u64>,
}

impl LogsConfig {
    pub fn max_age(&self) -> Option<Duration> {
        self.max_age_days.map(|days| Duration::from_secs(days * 24 * 60 * 60))
    }

    pub fn keep(&self) -> Option<usize> {
        match (self.keep, self.max_age_days) {
            (None, None) => Some(DEFAULT_LOGS_KEEP),
            (keep, _) => keep,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct CliConfig {
    pub pkgs: HashMap<String, PackageConfig>,
    pub tools: HashMap<String, PackageConfig>,
    pub source_overrides: HashMap<String, OverrideConfig>,
    pub disable_pruning: bool,
    pub logs: LogsConfig,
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

    let config = match format {
        LocalConfigFormat::Toml => toml::from_str::<CliConfig>(&data)?,
        LocalConfigFormat::Json => serde_json::from_str::<CliConfig>(&data)?,
    };

    Ok(config)
}
