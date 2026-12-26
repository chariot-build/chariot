use std::{
    collections::{BTreeMap, BTreeSet},
    fs::read_to_string,
    path::{Path, PathBuf},
};

use chariot_util::fs::FileSystemError;
use serde::Deserialize;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("Failed to read project config")]
    ReadProjectConfig(#[source] FileSystemError),

    #[error("Failed to parse project config")]
    ParseProjectConfig(#[source] toml::de::Error),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootFSConfig {
    pub version: String,
    pub hash: String,
    /// HTTP(S) URL template or local manifest path; defaults to the Chariot CDN.
    pub url: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct GlobalEnvironment {
    pub target_prefix: Option<String>,
    #[serde(default)]
    pub native_packages: BTreeSet<String>,
    #[serde(default)]
    pub environment_variables: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    pub lua_path: Option<PathBuf>,
    pub rootfs: RootFSConfig,
    #[serde(default)]
    pub global_environment: GlobalEnvironment,
}

pub fn read_project_config(path: impl AsRef<Path>) -> Result<ProjectConfig, ConfigError> {
    let project_config_text = read_to_string(&path).map_err(|err| {
        ConfigError::ReadProjectConfig(FileSystemError::ReadFile {
            path: path.as_ref().to_path_buf(),
            source: err,
        })
    })?;

    toml::from_str::<ProjectConfig>(&project_config_text).map_err(ConfigError::ParseProjectConfig)
}
