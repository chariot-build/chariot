use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::{File, canonicalize, read_to_string, write},
    io::{self, Cursor, ErrorKind, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use chariot_runtime::{Mount, MountKind, Overlay, OverlayUpperDirectory, RuntimeError, runtime_execute};
use chariot_util::{
    fs::{FileSystemError, MergeDirectoryError, atomic_write, dir_entries, force_rm, join_contained, make_path, merge_directory},
    lock::{DirLock, LockShared, would_block},
};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tar::Archive;
use thiserror::Error;
use xz2::read::XzDecoder;

use crate::{
    manifest::{Manifest, ManifestFetchError, PLACEHOLDER_PACKAGE, PLACEHOLDER_ROOT_PACKAGES},
    pkgset::PkgSetMeta,
    record::{PkgSetRecord, PkgSetRecordError, read_record},
};

pub use chariot_runtime::StderrTarget;
pub use manifest::ManifestFetchSpec;
pub use pkgset::{CachedPkgSet, GetPkgSetError, PkgSet};
pub use record::PkgSetState;

mod manifest;
mod pkgset;
mod record;

pub const DEFAULT_MANIFESTS_URL: &str = "https://cdn.chariot-build.dev/manifests/@ARCH@/@VERSION@.toml";

const ROOT_UID: u32 = 0;
const ROOT_GID: u32 = 0;

pub const CHARIOT_USER_UID: u32 = 1000;
pub const CHARIOT_USER_GID: u32 = 1000;
pub const CHARIOT_USER_NAME: &str = "chariot";
pub const CHARIOT_USER_GROUP: &str = "chariot";

/// Describes the version of the on-disk rootfs. If the on-disk representation
/// changes in a backwards incompatible way, this version should be bumped.
const ROOTFS_VERSION: i64 = 9;

#[derive(Debug, Error)]
pub enum RootFSInitError {
    #[error(transparent)]
    FileSystem(#[from] FileSystemError),

    #[error(transparent)]
    Runtime(#[from] RuntimeError),

    #[error("RootFS directory `{}` is not empty", .0.display())]
    NotEmpty(PathBuf),

    #[error("Failed to serialize config file")]
    SerializeConfig(#[source] serde_json::Error),

    #[error("RootFS manifest fetch error")]
    ManifestFetch(#[from] ManifestFetchError),

    #[error("RootFS setup command exited with a non-zero code")]
    SetupScript,

    #[error("Failed to install archive `{}`", url)]
    ArchiveInstall { url: String, source: ArchiveInstallError },

    #[error("Invalid path `{}`", path.display())]
    InvalidPath { path: PathBuf, source: io::Error },

    #[error(transparent)]
    Get(#[from] RootFSGetError),

    #[error("RootFS `{}` was replaced by another process during initialization", path.display())]
    RacedInit { path: PathBuf },
}

#[derive(Debug, Error)]
pub enum RootFSGetError {
    #[error(transparent)]
    FileSystem(#[from] FileSystemError),

    #[error("Invalid path `{}`", path.display())]
    InvalidPath { path: PathBuf, source: io::Error },

    #[error("RootFS version mismatch, expected `{}`, got `{}`", expected, found)]
    RootFSVersionMismatch { expected: i64, found: i64 },
}

#[derive(Debug, Error)]
pub enum RootFSExecError {
    #[error(transparent)]
    FileSystem(#[from] FileSystemError),

    #[error(transparent)]
    Runtime(#[from] RuntimeError),
}

#[derive(Debug, Error)]
pub enum ArchiveInstallError {
    #[error(transparent)]
    Http(#[from] reqwest::Error),

    #[error(transparent)]
    FileSystem(#[from] FileSystemError),

    #[error(transparent)]
    MergeDirectory(#[from] MergeDirectoryError),

    #[error("Failed to unpack tar archive to `{}`", to.display())]
    TarUnpack { to: PathBuf, source: io::Error },

    #[error("Hash does not match expected hash, expected `{}`, got `{}`", expected, found)]
    HashMismatch { expected: String, found: String },

    #[error("Unsupported compression requested `{}`", .0)]
    UnknownCompression(String),

    #[error("Zstd decompression error")]
    ZstdDecompression(#[source] io::Error),
}

#[derive(Debug, Error)]
pub enum RootFSPruneError {
    #[error(transparent)]
    FileSystem(#[from] FileSystemError),

    #[error("Failed to read package set record")]
    RecordRead(#[source] PkgSetRecordError),
}

#[derive(Debug, Error)]
pub enum RootFSPurgePackageCacheError {
    #[error(transparent)]
    FileSystem(#[from] FileSystemError),

    #[error(transparent)]
    Runtime(#[from] RuntimeError),

    #[error("Package cache purge command exited with a non-zero code")]
    Command,
}

#[derive(Debug, Error)]
pub enum RootFSListError {
    #[error(transparent)]
    FileSystem(#[from] FileSystemError),

    #[error("Failed to read package set record")]
    RecordRead(#[source] PkgSetRecordError),
}

#[derive(Deserialize, Serialize)]
pub struct CachedManifest {
    pub root_packages: HashSet<String>,
    pub binary_to_package_map: HashMap<String, String>,

    pub command_pkg_download: String,
    pub command_pkg_install: String,
    pub command_pkg_cache_purge: String,
}

#[derive(Deserialize, Serialize)]
pub struct RootFSConfig {
    pub manifest: ManifestFetchSpec,
    pub cached_manifest: CachedManifest,
}

enum RootFSPath {
    CacheDirTag,
    Gitignore,
    Version,
    Config,
    Fs,
    Tmp,
    PackageSets,
    PackageSet(u128),
    PackageSetRecord(u128),
    PackageSetOverlay(u128),
}

fn rootfs_sub_path(rootfs_path: impl AsRef<Path>, sub_path: RootFSPath) -> PathBuf {
    let base = rootfs_path.as_ref();
    match sub_path {
        RootFSPath::CacheDirTag => base.join("CACHEDIR.TAG"),
        RootFSPath::Version => base.join("version"),
        RootFSPath::Gitignore => base.join(".gitignore"),
        RootFSPath::Config => base.join("config.json"),
        RootFSPath::Fs => base.join("fs"),
        RootFSPath::Tmp => base.join(".tmp"),
        RootFSPath::PackageSets => base.join("pkgsets"),
        RootFSPath::PackageSet(hash) => rootfs_sub_path(base, RootFSPath::PackageSets).join(format!("{:x}", hash)),
        RootFSPath::PackageSetRecord(hash) => rootfs_sub_path(base, RootFSPath::PackageSet(hash)).join("record.json"),
        RootFSPath::PackageSetOverlay(hash) => rootfs_sub_path(base, RootFSPath::PackageSet(hash)).join("overlay"),
    }
}

fn install_archive(dest: &Path, tmp_path: &Path, url: &str, compression: &str, hash: &str, subdir: Option<&str>) -> Result<(), ArchiveInstallError> {
    let client = Client::builder().timeout(None).connect_timeout(Duration::from_secs(30)).build()?;
    let archive_data = client.get(url).send()?.error_for_status()?.bytes()?;
    let archive_hash = {
        let mut hasher = Sha256::new();
        hasher.update(&archive_data);
        hex::encode(hasher.finalize())
    };

    if archive_hash != hash.as_ref() {
        return Err(ArchiveInstallError::HashMismatch {
            expected: hash.to_string(),
            found: archive_hash,
        });
    }

    let decompressor: &mut dyn io::Read = match compression.as_ref() {
        "xz" => &mut XzDecoder::new(Cursor::new(archive_data)),
        "zstd" => &mut zstd::Decoder::new(Cursor::new(archive_data)).map_err(|err| ArchiveInstallError::ZstdDecompression(err))?,
        _ => return Err(ArchiveInstallError::UnknownCompression(compression.to_string())),
    };

    let unpack_path = match subdir {
        None => dest,
        Some(_) => tmp_path,
    };

    Archive::new(decompressor)
        .unpack(&unpack_path)
        .map_err(|err| ArchiveInstallError::TarUnpack {
            to: unpack_path.to_path_buf(),
            source: err,
        })?;

    if let Some(subdir) = subdir {
        let from_path = unpack_path.join(subdir);
        merge_directory(&from_path, &dest)?;
        force_rm(unpack_path)?;
    }

    Ok(())
}

pub struct RootFS {
    _lock: DirLock<LockShared>,
    path: PathBuf,
    config: RootFSConfig,
}

impl RootFS {
    pub fn init(path: impl AsRef<Path>, manifest_spec: &ManifestFetchSpec, logger: &mut dyn Write) -> Result<Self, RootFSInitError> {
        make_path(&path)?;

        let path = canonicalize(&path).map_err(|err| RootFSInitError::InvalidPath {
            path: path.as_ref().to_path_buf(),
            source: err,
        })?;

        let rootfs_lock = DirLock::exclusive_noblock(&path)?;

        if !dir_entries(&path)?.is_empty() {
            return Err(RootFSInitError::NotEmpty(path));
        }

        let manifest = Manifest::fetch(&manifest_spec)?;

        let gitignore_path = rootfs_sub_path(&path, RootFSPath::Gitignore);
        write(&gitignore_path, "# Generated by Chariot. DO NOT TOUCH!\n*").map_err(|err| FileSystemError::WriteFile {
            path: gitignore_path.clone(),
            source: err,
        })?;

        let cachedirtag_path = rootfs_sub_path(&path, RootFSPath::CacheDirTag);
        write(&cachedirtag_path, "Signature: 8a477f597d28d172789f06886806bc55\n# Generated by Chariot. DO NOT TOUCH!\n# Further information about what this is at https://bford.info/cachedir/.").map_err(|err| FileSystemError::WriteFile {
            path: cachedirtag_path,
            source: err,
        })?;

        for sub_path in [RootFSPath::Fs, RootFSPath::PackageSets] {
            make_path(rootfs_sub_path(&path, sub_path))?;
        }

        let config = RootFSConfig {
            manifest: manifest_spec.clone(),
            cached_manifest: CachedManifest {
                root_packages: manifest.packages.root,
                binary_to_package_map: manifest.packages.binary_map,
                command_pkg_download: manifest.commands.pkg_download,
                command_pkg_install: manifest.commands.pkg_install,
                command_pkg_cache_purge: manifest.commands.pkg_cache_purge,
            },
        };

        let config_path = rootfs_sub_path(&path, RootFSPath::Config);
        write(
            &config_path,
            serde_json::to_string_pretty(&config).map_err(RootFSInitError::SerializeConfig)?,
        )
        .map_err(|err| FileSystemError::WriteFile {
            path: config_path,
            source: err,
        })?;

        for directory in manifest.directories {
            make_path(join_contained(rootfs_sub_path(&path, RootFSPath::Fs), directory))?;
        }

        for file in manifest.files {
            let file_path = join_contained(rootfs_sub_path(&path, RootFSPath::Fs), file);

            if let Some(parent_path) = file_path.parent() {
                make_path(parent_path)?;
            }

            File::create(&file_path).map_err(|err| FileSystemError::CreateFile {
                path: file_path,
                source: err,
            })?;
        }

        for archive in manifest.archives {
            install_archive(
                &rootfs_sub_path(&path, RootFSPath::Fs),
                &rootfs_sub_path(&path, RootFSPath::Tmp),
                &archive.url,
                &archive.compression,
                &archive.hash,
                archive.subdir.as_deref(),
            )
            .map_err(|err| RootFSInitError::ArchiveInstall {
                url: archive.url,
                source: err,
            })?;
        }

        let setup_command = manifest.commands.setup.replace(
            PLACEHOLDER_ROOT_PACKAGES,
            &config
                .cached_manifest
                .root_packages
                .iter()
                .map(|str| str.as_str())
                .collect::<Vec<_>>()
                .join(" "),
        );
        let exit_code = runtime_execute(
            rootfs_sub_path(&path, RootFSPath::Fs),
            false,
            ROOT_UID,
            ROOT_GID,
            "/",
            &vec![],
            &vec![],
            &HashMap::<&str, &str>::new(),
            false,
            false,
            Some(logger),
            StderrTarget::Merge,
            vec!["bash", "-c", &setup_command],
        )?;
        if exit_code != 0 {
            return Err(RootFSInitError::SetupScript);
        }

        atomic_write(&rootfs_sub_path(&path, RootFSPath::Version), ROOTFS_VERSION.to_string())?;

        force_rm(rootfs_sub_path(&path, RootFSPath::Tmp))?;

        drop(rootfs_lock);

        match Self::get(&path)? {
            Some(rootfs) => Ok(rootfs),
            None => Err(RootFSInitError::RacedInit { path }),
        }
    }

    pub fn get(path: impl AsRef<Path>) -> Result<Option<Self>, RootFSGetError> {
        let path = match canonicalize(&path) {
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(RootFSGetError::InvalidPath {
                    path: path.as_ref().to_path_buf(),
                    source: err,
                });
            }
            Ok(path) => path,
        };

        let rootfs_lock = match DirLock::shared(&path) {
            Err(FileSystemError::Open { source, .. }) if source.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
            Ok(lock) => lock,
        };

        let version_path = rootfs_sub_path(&path, RootFSPath::Version);
        let version = match read_to_string(&version_path) {
            Ok(data) => match data.trim().parse::<i64>() {
                Ok(version) => version,
                Err(_) => return Ok(None),
            },
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(RootFSGetError::FileSystem(FileSystemError::ReadFile {
                    path: version_path,
                    source: err,
                }));
            }
        };

        if version != ROOTFS_VERSION {
            return Err(RootFSGetError::RootFSVersionMismatch {
                expected: ROOTFS_VERSION,
                found: version,
            });
        }

        let config_path = rootfs_sub_path(&path, RootFSPath::Config);
        let config = match read_to_string(&config_path) {
            Ok(data) => match serde_json::from_str::<RootFSConfig>(&data) {
                Ok(config) => config,
                Err(_) => return Ok(None),
            },
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(RootFSGetError::FileSystem(FileSystemError::ReadFile {
                    path: config_path,
                    source: err,
                }));
            }
        };

        Ok(Some(Self {
            _lock: rootfs_lock,
            path,
            config,
        }))
    }

    fn read_pkgset_dirs(&self) -> Result<Vec<(u128, Option<PkgSetRecord>)>, PkgSetRecordError> {
        let mut pkgsets = Vec::new();
        for entry in dir_entries(self.sub_path(RootFSPath::PackageSets))? {
            let meta = entry.metadata().map_err(|err| FileSystemError::Metadata {
                path: entry.path(),
                source: err,
            })?;

            if !meta.is_dir() {
                continue;
            }

            let Some(hash) = entry.file_name().to_str().and_then(|name| u128::from_str_radix(name, 16).ok()) else {
                continue;
            };

            pkgsets.push((hash, read_record(&self.sub_path(RootFSPath::PackageSetRecord(hash)))?));
        }

        Ok(pkgsets)
    }

    fn read_pkgset_records(&self) -> Result<Vec<PkgSetMeta>, PkgSetRecordError> {
        Ok(self
            .read_pkgset_dirs()?
            .into_iter()
            .filter_map(|(hash, record)| record.map(|record| PkgSetMeta::new(hash, record)))
            .collect())
    }

    pub fn list_pkgsets(&self) -> Result<Vec<PkgSetMeta>, RootFSListError> {
        let _pkgsets_lock = DirLock::shared(self.sub_path(RootFSPath::PackageSets))?;

        Ok(self.read_pkgset_records().map_err(RootFSListError::RecordRead)?)
    }

    pub fn prune_pkgsets(&self, predicate: impl Fn(&PkgSetMeta) -> bool) -> Result<(usize, usize, usize), RootFSPruneError> {
        let _pkgsets_lock = DirLock::exclusive(self.sub_path(RootFSPath::PackageSets))?;

        let mut pkgsets = HashMap::new();
        let mut orphaned_pkgsets = Vec::new();
        for (hash, record) in self.read_pkgset_dirs().map_err(RootFSPruneError::RecordRead)? {
            match record {
                None => orphaned_pkgsets.push(hash),
                Some(record) => {
                    pkgsets.insert(hash, PkgSetMeta::new(hash, record));
                }
            }
        }

        let pkgsets_total = pkgsets.len() + orphaned_pkgsets.len();
        let mut pkgsets_removed: usize = 0;
        let mut pkgsets_in_use: usize = 0;

        let referenced_bases = pkgsets.values().filter_map(|meta| meta.base).collect::<HashSet<_>>();

        for hash in orphaned_pkgsets {
            if referenced_bases.contains(&hash) {
                pkgsets_in_use += 1;
                continue;
            }

            let path = self.sub_path(RootFSPath::PackageSet(hash));

            let _lock = match DirLock::exclusive_noblock(&path) {
                result if would_block(&result) => {
                    pkgsets_in_use += 1;
                    continue;
                }
                result => result,
            }?;

            force_rm(&path)?;
            pkgsets_removed += 1;
        }

        let mut dep_counts = HashMap::new();
        for meta in pkgsets.values() {
            if let Some(base) = meta.base {
                *dep_counts.entry(base).or_insert(0) += 1;
            }
        }

        let mut queued_pkgsets = VecDeque::new();
        for hash in pkgsets.keys() {
            if dep_counts.get(hash).copied().unwrap_or(0) > 0 {
                continue;
            }
            queued_pkgsets.push_back(*hash);
        }

        while let Some(pkgset_hash) = queued_pkgsets.pop_front() {
            let Some(pkgset) = pkgsets.get(&pkgset_hash) else {
                continue;
            };

            let path = self.sub_path(RootFSPath::PackageSet(pkgset.hash));

            let _lock = match DirLock::exclusive_noblock(&path) {
                result if would_block(&result) => {
                    pkgsets_in_use += 1;
                    continue;
                }
                result => result,
            }?;

            if !predicate(pkgset) {
                continue;
            }

            force_rm(self.sub_path(RootFSPath::PackageSetRecord(pkgset.hash)))?;
            force_rm(&path)?;
            pkgsets_removed += 1;

            if let Some(base) = pkgset.base {
                if let Some(count) = dep_counts.get_mut(&base) {
                    *count -= 1;
                    if *count == 0 {
                        dep_counts.remove(&base);
                        queued_pkgsets.push_back(base);
                    }
                }
            }
        }

        Ok((pkgsets_total, pkgsets_removed, pkgsets_in_use))
    }

    fn sub_path(&self, sub_path: RootFSPath) -> PathBuf {
        rootfs_sub_path(&self.path, sub_path)
    }

    pub fn get_manifest_spec(&self) -> &ManifestFetchSpec {
        &self.config.manifest
    }

    pub fn lookup_package_of_binary(&self, binary: impl AsRef<str>) -> Option<&String> {
        self.config.cached_manifest.binary_to_package_map.get(binary.as_ref())
    }

    fn lock_fs_shared(&self) -> Result<DirLock<LockShared>, FileSystemError> {
        DirLock::shared(self.sub_path(RootFSPath::Fs))
    }

    fn download_native_package(&self, package: impl AsRef<str>, logger: &mut dyn Write) -> Result<bool, RuntimeError> {
        let exit_code = runtime_execute(
            self.sub_path(RootFSPath::Fs),
            false,
            ROOT_UID,
            ROOT_GID,
            "/",
            &vec![],
            &vec![],
            &HashMap::<&str, &str>::new(),
            false,
            false,
            Some(logger),
            StderrTarget::Merge,
            vec![
                "bash",
                "-c",
                &self
                    .config
                    .cached_manifest
                    .command_pkg_download
                    .replace(PLACEHOLDER_PACKAGE, package.as_ref()),
            ],
        )?;

        Ok(exit_code == 0)
    }

    pub fn purge_package_cache(&self, logger: &mut dyn Write) -> Result<bool, RootFSPurgePackageCacheError> {
        let _fs_lock = match DirLock::exclusive_noblock(self.sub_path(RootFSPath::Fs)) {
            result if would_block(&result) => return Ok(false),
            result => result,
        }?;

        let exit_code = runtime_execute(
            self.sub_path(RootFSPath::Fs),
            false,
            ROOT_UID,
            ROOT_GID,
            "/",
            &vec![],
            &vec![],
            &HashMap::<&str, &str>::new(),
            false,
            false,
            Some(logger),
            StderrTarget::Merge,
            vec!["bash", "-c", &self.config.cached_manifest.command_pkg_cache_purge],
        )?;

        if exit_code != 0 {
            return Err(RootFSPurgePackageCacheError::Command);
        }

        Ok(true)
    }

    fn install_native_package(
        &self,
        base: Option<&CachedPkgSet>,
        install_path: impl AsRef<Path>,
        work_path: impl AsRef<Path>,
        package: impl AsRef<str>,
        logger: &mut dyn Write,
    ) -> Result<bool, RootFSExecError> {
        let _fs_lock = self.lock_fs_shared()?;

        let mut lower_directories = Vec::new();

        let mut base = base;
        while let Some(pkgset) = base {
            lower_directories.push(self.sub_path(RootFSPath::PackageSetOverlay(pkgset.hash())));
            base = pkgset.base.as_deref();
        }

        lower_directories.push(self.sub_path(RootFSPath::Fs));

        let exit_code = runtime_execute(
            self.sub_path(RootFSPath::Fs),
            false,
            ROOT_UID,
            ROOT_GID,
            "/",
            &vec![&Mount {
                dest: PathBuf::new(),
                kind: MountKind::OverlayFS(Overlay {
                    upper_directory: Some(OverlayUpperDirectory {
                        upper_directory: install_path.as_ref().to_path_buf(),
                        work_directory: work_path.as_ref().to_path_buf(),
                    }),
                    lower_directories,
                }),
            }],
            &vec![],
            &HashMap::<&str, &str>::new(),
            false,
            false,
            Some(logger),
            StderrTarget::Merge,
            vec![
                "bash",
                "-c",
                &self
                    .config
                    .cached_manifest
                    .command_pkg_install
                    .replace(PLACEHOLDER_PACKAGE, package.as_ref()),
            ],
        )?;

        return Ok(exit_code == 0);
    }

    pub fn exec(
        self: &Arc<Self>,
        cwd: impl AsRef<Path>,
        mounts: &Vec<&Mount>,
        environment: &HashMap<impl AsRef<str>, impl AsRef<str>>,
        isolate_network: bool,
        stdin: bool,
        stdout: Option<&mut dyn Write>,
        stderr: StderrTarget<'_>,
        args: Vec<impl AsRef<str>>,
        pkgset: Option<&CachedPkgSet>,
        root_readonly: bool,
        root_rw_overlay: Option<OverlayUpperDirectory>,
        root_overlays: Vec<PathBuf>,
    ) -> Result<i32, RootFSExecError> {
        let _fs_lock = self.lock_fs_shared()?;

        let mut early_mounts = Vec::new();

        let mut lower_directories = root_overlays;
        if let Some(pkgset) = pkgset {
            assert!(Arc::ptr_eq(self, &pkgset.rootfs));

            lower_directories.push(self.sub_path(RootFSPath::PackageSetOverlay(pkgset.hash())));

            let mut base = &pkgset.base;
            while let Some(pkgset) = base {
                lower_directories.push(self.sub_path(RootFSPath::PackageSetOverlay(pkgset.hash())));
                base = &pkgset.base;
            }
        }

        let root_readonly = root_readonly || root_rw_overlay.is_none();

        if root_rw_overlay.is_some() || lower_directories.len() > 0 {
            lower_directories.push(self.sub_path(RootFSPath::Fs));

            early_mounts.push(Mount {
                dest: PathBuf::new(),
                kind: MountKind::OverlayFS(Overlay {
                    upper_directory: root_rw_overlay,
                    lower_directories,
                }),
            });
        }

        Ok(runtime_execute(
            self.sub_path(RootFSPath::Fs),
            root_readonly,
            CHARIOT_USER_UID,
            CHARIOT_USER_GID,
            cwd,
            &early_mounts.iter().collect(),
            mounts,
            environment,
            isolate_network,
            stdin,
            stdout,
            stderr,
            args,
        )?)
    }
}
