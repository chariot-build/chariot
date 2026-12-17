use std::{collections::BTreeSet, hash::Hash, io::Write, sync::Arc};

use chariot_runtime::RuntimeError;
use chariot_util::{
    fs::{FileSystemError, deduplicate, dir_size, force_rm, force_rm_contents, make_path},
    lock::{DirLock, LockShared},
};
use thiserror::Error;
use xxhash_rust::xxh3::Xxh3;

use crate::{
    RootFS, RootFSExecError, RootFSPath,
    record::{PkgSetRecord, PkgSetRecordError, PkgSetState, read_record, write_record},
};

#[derive(Debug, Error)]
pub enum GetPkgSetError {
    #[error(transparent)]
    FileSystem(#[from] FileSystemError),

    #[error(transparent)]
    Runtime(#[from] RuntimeError),

    #[error(transparent)]
    Exec(#[from] RootFSExecError),

    #[error("Failed to read package set record")]
    RecordRead(#[source] PkgSetRecordError),

    #[error("Failed to write package set record")]
    RecordWrite(#[source] PkgSetRecordError),

    #[error("Failed to download native package `{}`", name)]
    DownloadPackageError { name: String },

    #[error("Failed to install native package `{}`", name)]
    InstallPackageError { name: String },

    #[error(
        "Package set record `{:x}` does not describe the requested package set (this likely means a hash collision occured)",
        hash
    )]
    RecordMismatch { hash: u128 },
}

#[derive(Clone)]
pub struct PkgSet {
    base: Option<Arc<PkgSet>>,
    packages: BTreeSet<String>,
}

impl PkgSet {
    pub fn new(base: Option<Arc<PkgSet>>, packages: &BTreeSet<impl AsRef<str>>) -> Option<Arc<Self>> {
        if packages.is_empty() {
            return base;
        }

        Some(Arc::new(Self {
            base,
            packages: packages.iter().map(|pkg| pkg.as_ref().to_string()).collect(),
        }))
    }

    pub fn new_single(package: impl AsRef<str>) -> Arc<Self> {
        Arc::new(Self {
            base: None,
            packages: BTreeSet::from([package.as_ref().to_string()]),
        })
    }

    pub fn hash(&self) -> u128 {
        let mut hasher = Xxh3::new();
        self.base.as_ref().map(|pkgset| pkgset.hash()).hash(&mut hasher);
        self.packages.hash(&mut hasher);
        hasher.digest128()
    }
}

pub struct PkgSetMeta {
    pub hash: u128,
    pub base: Option<u128>,
    pub size: Option<u64>,
    pub state: PkgSetState,
    pub packages: BTreeSet<String>,
}

impl PkgSetMeta {
    pub(super) fn new(hash: u128, record: PkgSetRecord) -> Self {
        Self {
            hash,
            base: record.base,
            size: record.size,
            state: record.state,
            packages: record.packages,
        }
    }
}

pub struct CachedPkgSet {
    pub rootfs: Arc<RootFS>,
    _lock: DirLock<LockShared>,
    pub(super) base: Option<Arc<CachedPkgSet>>,
    hash: u128,
}

impl CachedPkgSet {
    pub fn get(rootfs: &Arc<RootFS>, pkgset: Option<&PkgSet>, logger: &dyn Fn(u128) -> Box<dyn Write>) -> Result<Option<Arc<Self>>, GetPkgSetError> {
        let pkgset = match pkgset {
            None => return Ok(None),
            Some(pkgset) => pkgset,
        };

        let hash = pkgset.hash();

        let base = Self::get(rootfs, pkgset.base.as_deref(), logger)?;
        let base_hash = base.as_ref().map(|base| base.hash);

        let _pkgsets_lock = DirLock::exclusive(rootfs.sub_path(RootFSPath::PackageSets))?;

        let pkgset_record_path = rootfs.sub_path(RootFSPath::PackageSetRecord(hash));

        let mut record = match read_record(&pkgset_record_path).map_err(GetPkgSetError::RecordRead)? {
            Some(record) => {
                if record.base != base_hash || record.packages != pkgset.packages {
                    return Err(GetPkgSetError::RecordMismatch { hash });
                }

                if record.state == PkgSetState::Deduplicated {
                    return Ok(Some(Arc::new(Self {
                        rootfs: rootfs.clone(),
                        _lock: DirLock::shared_noblock(rootfs.sub_path(RootFSPath::PackageSet(hash)))?,
                        base,
                        hash,
                    })));
                }

                record
            }
            None => {
                let pkgset_path = rootfs.sub_path(RootFSPath::PackageSet(hash));
                make_path(&pkgset_path)?;
                force_rm_contents(&pkgset_path, None)?;

                let record = PkgSetRecord {
                    base: base_hash,
                    packages: pkgset.packages.clone(),
                    state: PkgSetState::Uninitialized,
                    size: None,
                };

                write_record(&pkgset_record_path, &record).map_err(GetPkgSetError::RecordWrite)?;

                record
            }
        };

        let overlay_path = rootfs.sub_path(RootFSPath::PackageSetOverlay(hash));

        if record.state != PkgSetState::Installed {
            let mut logger = logger(hash);

            {
                let _rootfs_lock = DirLock::exclusive(rootfs.sub_path(RootFSPath::Fs))?;
                for pkg in &pkgset.packages {
                    if !rootfs.download_native_package(pkg, &mut logger)? {
                        return Err(GetPkgSetError::DownloadPackageError { name: pkg.to_string() });
                    }
                }
            }

            make_path(&overlay_path)?;
            force_rm_contents(&overlay_path, None)?;

            let workdir_path = rootfs.sub_path(RootFSPath::PackageSet(hash)).join(".work");
            make_path(&workdir_path)?;
            force_rm_contents(&workdir_path, None)?;

            for pkg in &pkgset.packages {
                if !rootfs.install_native_package(base.as_deref(), &overlay_path, &workdir_path, pkg, &mut logger)? {
                    return Err(GetPkgSetError::InstallPackageError { name: pkg.to_string() });
                }
            }

            force_rm(workdir_path)?;

            record.state = PkgSetState::Installed;
            record.size = Some(dir_size(&overlay_path)?);
            write_record(&pkgset_record_path, &record).map_err(GetPkgSetError::RecordWrite)?;
        }

        let tmp_path = rootfs.sub_path(RootFSPath::PackageSet(hash)).join(".tmp");
        force_rm(&tmp_path)?;

        for other in rootfs.read_pkgset_records().map_err(GetPkgSetError::RecordRead)? {
            if other.hash == hash || other.state != PkgSetState::Deduplicated {
                continue;
            }

            // TODO: we could choose to only deduplicate against pkgsets that share packages, but base might have to be taken into consideration etc.

            deduplicate(rootfs.sub_path(RootFSPath::PackageSetOverlay(other.hash)), &overlay_path, &tmp_path)?;
        }

        record.state = PkgSetState::Deduplicated;
        write_record(&pkgset_record_path, &record).map_err(GetPkgSetError::RecordWrite)?;

        Ok(Some(Arc::new(Self {
            rootfs: rootfs.clone(),
            _lock: DirLock::shared_noblock(rootfs.sub_path(RootFSPath::PackageSet(hash)))?,
            base,
            hash,
        })))
    }

    pub fn hash(&self) -> u128 {
        self.hash
    }
}
