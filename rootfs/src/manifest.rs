use std::{
    collections::{HashMap, HashSet},
    fmt::{self, Display, Formatter},
    fs,
    io::{self},
    str::FromStr,
    time::Duration,
};

use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use url::Url;

/// Describes the manifest revision. If the manifest format changes
/// in a backwards incompatible way, this revision should be bumped.
pub const ROOTFS_MANIFEST_REVISION: i64 = 8;

const MANIFEST_URL_VERSION_PLACEHOLDER: &str = "@VERSION@";
const MANIFEST_URL_ARCH_PLACEHOLDER: &str = "@ARCH@";
const MANIFEST_URL_MANIFESTREVISION_PLACEHOLDER: &str = "@MANIFESTREVISION@";
pub const PLACEHOLDER_ROOT_PACKAGES: &str = "@ROOT_PACKAGES@";
pub const PLACEHOLDER_PACKAGE: &str = "@PACKAGE@";
const MANIFEST_KEY_REVISION: &str = "manifest_revision";

#[derive(Debug, Clone, PartialEq, Hash, Deserialize, Serialize)]
pub struct ManifestFetchSpec {
    pub url: String,
    pub version: String,
    pub hash: String,
}

#[derive(Deserialize)]
pub struct ManifestCommands {
    pub setup: String,
    pub pkg_download: String,
    pub pkg_install: String,
    pub pkg_cache_purge: String,
}

#[derive(Deserialize)]
pub struct ArchiveSpec {
    pub url: String,
    pub hash: String,
    pub compression: String,
    pub subdir: Option<String>,
}

#[derive(Deserialize)]
pub struct ManifestPackages {
    pub root: HashSet<String>,
    pub binary_map: HashMap<String, String>,
}

#[derive(Deserialize)]
pub struct Manifest {
    #[serde(default)]
    pub directories: Vec<String>,

    #[serde(default)]
    pub files: Vec<String>,

    #[serde(default)]
    pub archives: Vec<ArchiveSpec>,

    pub commands: ManifestCommands,
    pub packages: ManifestPackages,
}

#[derive(Error, Debug)]
pub enum ManifestFetchError {
    #[error(transparent)]
    Request(#[from] reqwest::Error),

    #[error("Failed to get manifest at `{}`", path)]
    FailedLocalManifest { path: String, source: io::Error },

    #[error("Manifest URL `{}` is invalid", url)]
    InvalidManifestURL { url: String, source: url::ParseError },

    #[error("Manifest URL `{}` is invalid (no version placeholder)", url)]
    InvalidManifestURLMissingVersion { url: String },

    #[error("Manifest URL `{}` is invalid (no arch placeholder)", url)]
    InvalidManifestURLMissingArch { url: String },

    #[error("Manifest is missing or has an invalid revision")]
    InvalidManifestRevision,

    #[error("Malformed rootfs manifest")]
    MalformedManifest(#[source] toml::de::Error),

    #[error("Manifest revision does not match current supported revision, expected `{}`, got `{}`", expected, found)]
    ManifestRevisionMismatch { expected: i64, found: i64 },

    #[error("Manifest hash does not match, expected `{}`, got `{}`", expected, found)]
    HashMismatch { expected: String, found: String },

    #[error("Malformed rootfs manifest data")]
    MalformedData(#[source] io::Error),

    #[error("Setup command is missing root packages placeholder")]
    SetupMissingRootPackagesPlaceholder,

    #[error("Package download command is missing package placeholder")]
    DownloadMissingPackagePlaceholder,

    #[error("Package install command is missing package placeholder")]
    InstallMissingPackagePlaceholder,
}

impl Display for ManifestFetchSpec {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Manifest {{ origin: `{}`, version: `{}`, hash: `{}` }}",
            self.url, self.version, self.hash
        )
    }
}

impl Manifest {
    pub fn fetch(spec: &ManifestFetchSpec) -> Result<Manifest, ManifestFetchError> {
        let is_remote = spec.url.starts_with("http://") || spec.url.starts_with("https://");

        if !spec.url.contains(MANIFEST_URL_VERSION_PLACEHOLDER) {
            return Err(ManifestFetchError::InvalidManifestURLMissingVersion { url: spec.url.clone() });
        }

        if !spec.url.contains(MANIFEST_URL_ARCH_PLACEHOLDER) {
            return Err(ManifestFetchError::InvalidManifestURLMissingArch { url: spec.url.clone() });
        }

        let path = spec
            .url
            .replace(MANIFEST_URL_VERSION_PLACEHOLDER, &spec.version)
            .replace(MANIFEST_URL_ARCH_PLACEHOLDER, std::env::consts::ARCH)
            .replace(MANIFEST_URL_MANIFESTREVISION_PLACEHOLDER, &ROOTFS_MANIFEST_REVISION.to_string());

        let manifest_data = if is_remote {
            let url = Url::from_str(&path).map_err(|err| ManifestFetchError::InvalidManifestURL {
                url: spec.url.clone(),
                source: err,
            })?;

            let client = Client::builder().connect_timeout(Duration::from_secs(10)).build()?;
            io::read_to_string(client.get(url).send()?.error_for_status()?).map_err(ManifestFetchError::MalformedData)?
        } else {
            fs::read_to_string(&path).map_err(|source| ManifestFetchError::FailedLocalManifest { path, source })?
        };

        let manifest_table = manifest_data.parse::<toml::Table>().map_err(ManifestFetchError::MalformedManifest)?;

        let manifest_revision = match manifest_table.get(MANIFEST_KEY_REVISION).and_then(|err| err.as_integer()) {
            None => return Err(ManifestFetchError::InvalidManifestRevision),
            Some(version) => version,
        };

        if ROOTFS_MANIFEST_REVISION != manifest_revision {
            return Err(ManifestFetchError::ManifestRevisionMismatch {
                expected: ROOTFS_MANIFEST_REVISION,
                found: manifest_revision,
            });
        }

        let found_hash = {
            let mut hasher = Sha256::new();
            hasher.update(&manifest_data);
            hex::encode(hasher.finalize())
        };

        if spec.hash != found_hash {
            return Err(ManifestFetchError::HashMismatch {
                expected: spec.hash.clone(),
                found: found_hash,
            });
        }

        let manifest = toml::from_str::<Manifest>(&manifest_data).map_err(ManifestFetchError::MalformedManifest)?;

        if !manifest.commands.setup.contains(PLACEHOLDER_ROOT_PACKAGES) {
            return Err(ManifestFetchError::SetupMissingRootPackagesPlaceholder);
        }

        if !manifest.commands.pkg_download.contains(PLACEHOLDER_PACKAGE) {
            return Err(ManifestFetchError::DownloadMissingPackagePlaceholder);
        }

        if !manifest.commands.pkg_install.contains(PLACEHOLDER_PACKAGE) {
            return Err(ManifestFetchError::InstallMissingPackagePlaceholder);
        }

        Ok(manifest)
    }
}
