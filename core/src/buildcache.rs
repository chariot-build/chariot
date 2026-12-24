use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
};

use chariot_util::{
    fs::{FileSystemError, dir_entries, force_rm, make_path},
    lock::{DirLock, LockExclusive, LockShared, would_block},
};

use crate::config::package::PackagePlatform;

const CONTENT_SUBDIR: &str = "content";

pub struct BuildCache {
    path: PathBuf,
}

impl BuildCache {
    pub fn get(path: impl AsRef<Path>) -> Result<Self, FileSystemError> {
        make_path(&path)?;

        Ok(Self {
            path: path.as_ref().to_path_buf(),
        })
    }

    fn dir_path(&self, platform: PackagePlatform, arch: &str, name: &str) -> PathBuf {
        self.path.join(format!("{}.{}.{}", platform, name, arch))
    }

    pub fn prune(&self, live: &HashSet<(PackagePlatform, String)>) -> Result<usize, FileSystemError> {
        let _build_cache_lock = DirLock::exclusive(&self.path)?;

        let mut removed = 0;
        for entry in dir_entries(&self.path)? {
            if live.iter().any(|(platform, name)| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(format!("{}.{}.", platform, name).as_str())
            }) {
                continue;
            }

            let _lock = match DirLock::exclusive_noblock(entry.path()) {
                result if would_block(&result) => continue,
                result => result,
            }?;

            force_rm(entry.path())?;
            removed += 1;
        }

        Ok(removed)
    }
}

pub struct BuildDirectory {
    _dir_lock: DirLock<LockShared>,
    exclusive_lock: Option<DirLock<LockExclusive>>,
    build_cache: Arc<BuildCache>,
    platform: PackagePlatform,
    arch: String,
    name: String,
}

impl BuildDirectory {
    fn get(build_cache: &Arc<BuildCache>, platform: PackagePlatform, arch: &str, name: &str, exclusive: bool) -> Result<Self, FileSystemError> {
        let _build_cache_lock = DirLock::shared(&build_cache.path);

        let path = build_cache.dir_path(platform, arch, name);
        let content_path = path.join(CONTENT_SUBDIR);
        make_path(&content_path)?;

        let exclusive_lock = match exclusive {
            true => Some(DirLock::exclusive(content_path)?),
            false => None,
        };
        let shared_lock = DirLock::shared_noblock(path)?;

        Ok(Self {
            _dir_lock: shared_lock,
            exclusive_lock,
            build_cache: build_cache.clone(),
            platform,
            arch: arch.to_string(),
            name: name.to_string(),
        })
    }

    pub fn get_rw(build_cache: &Arc<BuildCache>, platform: PackagePlatform, arch: &str, name: &str) -> Result<Self, FileSystemError> {
        BuildDirectory::get(build_cache, platform, arch, name, true)
    }

    pub fn get_ro(build_cache: &Arc<BuildCache>, platform: PackagePlatform, arch: &str, name: &str) -> Result<Self, FileSystemError> {
        BuildDirectory::get(build_cache, platform, arch, name, false)
    }

    pub fn path(&self) -> PathBuf {
        self.build_cache.dir_path(self.platform, &self.arch, &self.name).join(CONTENT_SUBDIR)
    }

    pub fn is_writable(&self) -> bool {
        self.exclusive_lock.is_some()
    }
}
