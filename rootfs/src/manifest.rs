use std::{
    collections::{HashMap, HashSet},
    fmt::{self, Display, Formatter},
    fs,
    io::{self, Read},
    path::PathBuf,
    str::FromStr,
    time::Duration,
};

use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use url::Url;

/// Describes the manifest version. If the manifest format changes
/// in a backwards incompatible way, this version should be bumped.
pub const ROOTFS_MANIFEST_VERSION: i64 = 7;

const MANIFEST_URL_VERSION_PLACEHOLDER: &str = "@VERSION@";
const MANIFEST_URL_ARCH_PLACEHOLDER: &str = "@ARCH@";
pub const PLACEHOLDER_ROOT_PACKAGES: &str = "@ROOT_PACKAGES@";
pub const PLACEHOLDER_PACKAGE: &str = "@PACKAGE@";
const MANIFEST_KEY_VERSION: &str = "manifest_version";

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

    #[error("Manifest URL `{}` is invalid", url)]
    InvalidManifestURL { url: String, source: url::ParseError },

    #[error("Manifest URL `{}` is invalid (no version placeholder)", url)]
    InvalidManifestURLMissingVersion { url: String },

    #[error("Manifest URL `{}` is invalid (no arch placeholder)", url)]
    InvalidManifestURLMissingArch { url: String },

    #[error("Failed to read local manifest `{}`", path.display())]
    LocalManifestRead { path: PathBuf, source: io::Error },

    #[error("Manifest is missing or has an invalid version")]
    InvalidManifestVersion,

    #[error("Malformed rootfs manifest")]
    MalformedManifest(#[source] toml::de::Error),

    #[error("Manifest version does not match current supported version, expected `{}`, got `{}`", expected, found)]
    ManifestVersionMismatch { expected: i64, found: i64 },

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
        // Origins with a URL scheme are fetched over HTTP(S), anything else is a local path.
        let manifest_data = match spec.url.contains("://") {
            true => fetch_remote(spec)?,
            false => fetch_local(spec)?,
        };

        Self::parse(&manifest_data, &spec.hash)
    }

    fn parse(manifest_data: &str, expected_hash: &str) -> Result<Manifest, ManifestFetchError> {
        let manifest_table = manifest_data.parse::<toml::Table>().map_err(ManifestFetchError::MalformedManifest)?;

        let manifest_version = match manifest_table.get(MANIFEST_KEY_VERSION).and_then(|err| err.as_integer()) {
            None => return Err(ManifestFetchError::InvalidManifestVersion),
            Some(version) => version,
        };

        if ROOTFS_MANIFEST_VERSION != manifest_version {
            return Err(ManifestFetchError::ManifestVersionMismatch {
                expected: ROOTFS_MANIFEST_VERSION,
                found: manifest_version,
            });
        }

        let found_hash = {
            let mut hasher = Sha256::new();
            hasher.update(manifest_data);
            hex::encode(hasher.finalize())
        };

        if expected_hash != found_hash {
            return Err(ManifestFetchError::HashMismatch {
                expected: expected_hash.to_string(),
                found: found_hash,
            });
        }

        let manifest = toml::from_str::<Manifest>(manifest_data).map_err(ManifestFetchError::MalformedManifest)?;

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

fn expand_placeholders(template: &str, version: &str) -> String {
    template
        .replace(MANIFEST_URL_VERSION_PLACEHOLDER, version)
        .replace(MANIFEST_URL_ARCH_PLACEHOLDER, std::env::consts::ARCH)
}

fn fetch_remote(spec: &ManifestFetchSpec) -> Result<String, ManifestFetchError> {
    if !spec.url.contains(MANIFEST_URL_VERSION_PLACEHOLDER) {
        return Err(ManifestFetchError::InvalidManifestURLMissingVersion { url: spec.url.clone() });
    }

    if !spec.url.contains(MANIFEST_URL_ARCH_PLACEHOLDER) {
        return Err(ManifestFetchError::InvalidManifestURLMissingArch { url: spec.url.clone() });
    }

    let url = Url::from_str(&expand_placeholders(&spec.url, &spec.version)).map_err(|err| ManifestFetchError::InvalidManifestURL {
        url: spec.url.clone(),
        source: err,
    })?;

    let client = Client::builder().connect_timeout(Duration::from_secs(10)).build()?;
    let mut manifest_data = String::new();
    client
        .get(url)
        .send()?
        .error_for_status()?
        .read_to_string(&mut manifest_data)
        .map_err(ManifestFetchError::MalformedData)?;

    Ok(manifest_data)
}

fn fetch_local(spec: &ManifestFetchSpec) -> Result<String, ManifestFetchError> {
    let path = PathBuf::from(expand_placeholders(&spec.url, &spec.version));
    fs::read_to_string(&path).map_err(|source| ManifestFetchError::LocalManifestRead { path, source })
}

#[cfg(test)]
mod tests {
    use std::{
        env, fs,
        io::{ErrorKind, Read, Write},
        net::TcpListener,
        path::{Path, PathBuf},
        process,
        sync::{
            Mutex,
            atomic::{AtomicU64, Ordering},
        },
        thread,
        time::{Duration, Instant},
    };

    use sha2::{Digest, Sha256};

    use super::{Manifest, ManifestFetchError, ManifestFetchSpec};

    const VALID_MANIFEST: &str = r#"manifest_version = 7

[commands]
setup = "echo @ROOT_PACKAGES@"
pkg_download = "echo @PACKAGE@"
pkg_install = "echo @PACKAGE@"
pkg_cache_purge = "true"

[packages]
root = ["base"]

[packages.binary_map]
wget = "wget"
"#;

    static TEMP_DIR_ID: AtomicU64 = AtomicU64::new(0);
    static CWD_LOCK: Mutex<()> = Mutex::new(());

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let id = TEMP_DIR_ID.fetch_add(1, Ordering::Relaxed);
            let path = env::temp_dir().join(format!("chariot-manifest-test-{name}-{}-{id}", process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn write(&self, relative: &str, contents: &str) -> PathBuf {
            let path = self.0.join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&path, contents).unwrap();
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct CwdGuard(PathBuf);

    impl CwdGuard {
        fn enter(path: &Path) -> Self {
            let previous = env::current_dir().unwrap();
            env::set_current_dir(path).unwrap();
            Self(previous)
        }
    }

    impl Drop for CwdGuard {
        fn drop(&mut self) {
            let _ = env::set_current_dir(&self.0);
        }
    }

    fn sha256_hex(data: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(data.as_bytes());
        hex::encode(hasher.finalize())
    }

    fn make_spec(origin: impl Into<String>, version: &str, manifest: &str) -> ManifestFetchSpec {
        ManifestFetchSpec {
            url: origin.into(),
            version: version.to_string(),
            hash: sha256_hex(manifest),
        }
    }

    fn fetch_err(spec: &ManifestFetchSpec) -> ManifestFetchError {
        match Manifest::fetch(spec) {
            Ok(_) => panic!("expected manifest fetch to fail"),
            Err(err) => err,
        }
    }

    #[test]
    fn fetch_local_relative_to_cwd() {
        let temp = TempDir::new("relative");
        temp.write("manifests/test.toml", VALID_MANIFEST);

        let _cwd_lock = CWD_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let _cwd = CwdGuard::enter(&temp.0);

        let spec = make_spec("manifests/test.toml", "distro/2026-12", VALID_MANIFEST);
        let manifest = Manifest::fetch(&spec).unwrap();

        assert_eq!(manifest.commands.setup, "echo @ROOT_PACKAGES@");
        assert!(manifest.packages.root.contains("base"));
        assert_eq!(manifest.packages.binary_map.get("wget").map(String::as_str), Some("wget"));
    }

    #[test]
    fn fetch_local_absolute_path_with_placeholders() {
        let temp = TempDir::new("absolute");
        let version = "distro/2026-12";
        temp.write(&format!("{}/{version}.toml", env::consts::ARCH), VALID_MANIFEST);

        let template = format!("{}/@ARCH@/@VERSION@.toml", temp.0.display());
        let spec = make_spec(template, version, VALID_MANIFEST);
        let manifest = Manifest::fetch(&spec).unwrap();

        assert_eq!(manifest.commands.pkg_cache_purge, "true");
    }

    #[test]
    fn fetch_local_missing_file() {
        let temp = TempDir::new("missing");
        let missing = temp.0.join("missing.toml");
        let spec = make_spec(missing.to_string_lossy(), "distro/2026-12", VALID_MANIFEST);

        match fetch_err(&spec) {
            ManifestFetchError::LocalManifestRead { path, source } => {
                assert_eq!(path, missing);
                assert_eq!(source.kind(), ErrorKind::NotFound);
            }
            err => panic!("unexpected error: {err:?}"),
        }
    }

    #[test]
    fn fetch_local_malformed_and_mismatched_manifest() {
        let temp = TempDir::new("invalid");

        let malformed_data = "this is not toml = [";
        let malformed = temp.write("malformed.toml", malformed_data);
        let malformed_spec = make_spec(malformed.to_string_lossy(), "distro/2026-12", malformed_data);
        match fetch_err(&malformed_spec) {
            ManifestFetchError::MalformedManifest(_) => {}
            err => panic!("unexpected error: {err:?}"),
        }

        let valid = temp.write("valid.toml", VALID_MANIFEST);
        let mismatch_spec = ManifestFetchSpec {
            url: valid.to_string_lossy().into_owned(),
            version: "distro/2026-12".to_string(),
            hash: "0".repeat(64),
        };
        match fetch_err(&mismatch_spec) {
            ManifestFetchError::HashMismatch { expected, found } => {
                assert_eq!(expected, "0".repeat(64));
                assert_eq!(found, sha256_hex(VALID_MANIFEST));
            }
            err => panic!("unexpected error: {err:?}"),
        }
    }

    #[test]
    fn fetch_http_validates_url_template() {
        let spec = make_spec("https://example.invalid/manifest.toml", "distro/2026-12", VALID_MANIFEST);
        match fetch_err(&spec) {
            ManifestFetchError::InvalidManifestURLMissingVersion { url } => {
                assert_eq!(url, "https://example.invalid/manifest.toml");
            }
            err => panic!("unexpected error: {err:?}"),
        }

        let spec = make_spec("https://example.invalid/@VERSION@.toml", "distro/2026-12", VALID_MANIFEST);
        match fetch_err(&spec) {
            ManifestFetchError::InvalidManifestURLMissingArch { url } => {
                assert_eq!(url, "https://example.invalid/@VERSION@.toml");
            }
            err => panic!("unexpected error: {err:?}"),
        }

        let spec = make_spec("https://[invalid/@ARCH@/@VERSION@.toml", "distro/2026-12", VALID_MANIFEST);
        match fetch_err(&spec) {
            ManifestFetchError::InvalidManifestURL { url, .. } => {
                assert_eq!(url, "https://[invalid/@ARCH@/@VERSION@.toml");
            }
            err => panic!("unexpected error: {err:?}"),
        }
    }

    #[test]
    fn fetch_http_template() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            let (mut stream, _) = loop {
                match listener.accept() {
                    Ok(connection) => break connection,
                    Err(err) if err.kind() == ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "timed out waiting for manifest request");
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(err) => panic!("failed to accept connection: {err}"),
                }
            };

            stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut request = Vec::new();
            let mut buffer = [0; 1024];
            loop {
                let read = stream.read(&mut buffer).unwrap();
                assert_ne!(read, 0, "connection closed before request headers were complete");
                request.extend_from_slice(&buffer[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }

            let request = String::from_utf8(request).unwrap();
            let request_line = request.lines().next().unwrap().to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                VALID_MANIFEST.len(),
                VALID_MANIFEST
            );
            stream.write_all(response.as_bytes()).unwrap();
            stream.flush().unwrap();
            request_line
        });

        let spec = make_spec(format!("http://{address}/@ARCH@/@VERSION@.toml"), "distro/2026-12", VALID_MANIFEST);
        let manifest = Manifest::fetch(&spec).unwrap();
        let request_line = server.join().unwrap();

        assert_eq!(request_line, format!("GET /{}/distro/2026-12.toml HTTP/1.1", env::consts::ARCH));
        assert!(manifest.packages.root.contains("base"));
    }
}
