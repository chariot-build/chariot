use std::{
    collections::HashSet,
    fs::rename,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use chariot_util::{
    fs::{FileSystemError, deduplicate, dir_entries, force_rm, make_path},
    lock::{DirLock, LockShared, would_block},
};
use rusqlite::{Connection, params};
use thiserror::Error;

use crate::{
    config::package::PackagePlatform,
    workdir::{WorkDirectory, WorkDirectoryParent},
};

const SETS_SUBDIR: &str = "sets";
const INDEX_FILENAME: &str = "index.db";

#[derive(Debug, Error)]
pub enum DepSetCacheError {
    #[error(transparent)]
    FileSystem(#[from] FileSystemError),

    #[error(transparent)]
    Database(#[from] rusqlite::Error),
}

#[derive(Debug, Error)]
pub enum DepSetError<E: std::error::Error + 'static> {
    #[error(transparent)]
    FileSystem(#[from] FileSystemError),

    #[error(transparent)]
    Database(#[from] rusqlite::Error),

    #[error(transparent)]
    Install(E),

    #[error(transparent)]
    Cache(#[from] DepSetCacheError),
}

#[derive(Clone, Copy)]
pub struct DepSetRoot<'a> {
    pub category: &'a str,
    pub hash: u128,
}

pub struct DepSetSpec<'a> {
    pub platform: PackagePlatform,
    pub key: u128,
    pub members: Vec<String>,
    pub root: Option<DepSetRoot<'a>>,
}

pub struct DepSetCache {
    sets_path: PathBuf,
    index: Mutex<Connection>,
    deduplicate: bool,
}

impl DepSetCache {
    pub fn get(path: impl AsRef<Path>, deduplicate: bool) -> Result<Self, DepSetCacheError> {
        let sets_path = path.as_ref().join(SETS_SUBDIR);
        make_path(&sets_path)?;

        let conn = Connection::open(path.as_ref().join(INDEX_FILENAME))?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS roots (
                category TEXT NOT NULL,
                hash BLOB NOT NULL,
                platform TEXT NOT NULL,
                key BLOB NOT NULL,
                PRIMARY KEY(category, hash, platform)
            ) STRICT;

            CREATE TABLE IF NOT EXISTS members (
                key BLOB NOT NULL,
                member TEXT NOT NULL,
                PRIMARY KEY(key, member)
            ) STRICT;

            CREATE INDEX IF NOT EXISTS members_by_member ON members(member);
            ",
        )?;

        Ok(Self {
            sets_path,
            index: Mutex::new(conn),
            deduplicate,
        })
    }

    fn entry_path(&self, key: u128) -> PathBuf {
        self.sets_path.join(format!("{:x}", key))
    }

    fn add_root(&self, root: &DepSetRoot, platform: PackagePlatform, key: u128) -> Result<(), rusqlite::Error> {
        self.index.lock().unwrap().execute(
            "REPLACE INTO roots (category, hash, platform, key) VALUES (?, ?, ?, ?)",
            params![root.category, root.hash.to_be_bytes(), platform.to_string(), key.to_be_bytes()],
        )?;
        Ok(())
    }

    fn add_members(&self, key: u128, members: &[String]) -> Result<(), rusqlite::Error> {
        let conn = self.index.lock().unwrap();
        let tx = conn.unchecked_transaction()?;
        for member in members {
            tx.execute(
                "INSERT OR IGNORE INTO members (key, member) VALUES (?, ?)",
                params![key.to_be_bytes(), member],
            )?;
        }
        tx.commit()
    }

    fn sharing_keys(&self, key: u128, members: &[String]) -> Result<HashSet<u128>, rusqlite::Error> {
        let conn = self.index.lock().unwrap();
        let mut stmt = conn.prepare("SELECT key FROM members WHERE member = ? AND key != ?")?;

        let mut keys = HashSet::new();
        for member in members {
            for other in stmt.query_map(params![member, key.to_be_bytes()], |row| row.get::<usize, [u8; 16]>(0))? {
                keys.insert(u128::from_be_bytes(other?));
            }
        }
        Ok(keys)
    }

    fn deduplicate(&self, path: &Path, key: u128, members: &[String], workdir_parent: &Arc<WorkDirectoryParent>) -> Result<(), DepSetCacheError> {
        let tmp_workdir = WorkDirectory::create(workdir_parent)?;
        let tmp_path = tmp_workdir.path().join("link");

        for other in self.sharing_keys(key, members)? {
            if let Some(backing) = self.open(other)? {
                deduplicate(backing.path(), path, &tmp_path)?;
            }
        }

        Ok(())
    }

    pub fn prune(&self, live: &HashSet<(&str, u128)>) -> Result<usize, DepSetCacheError> {
        let _sets_lock = DirLock::exclusive(&self.sets_path)?;

        let live_keys = {
            let conn = self.index.lock().unwrap();
            let tx = conn.unchecked_transaction()?;

            let roots = tx
                .prepare("SELECT category, hash FROM roots")?
                .query_map([], |row| {
                    Ok((row.get::<usize, String>(0)?, u128::from_be_bytes(row.get::<usize, [u8; 16]>(1)?)))
                })?
                .collect::<Result<Vec<_>, _>>()?;

            for (category, hash) in roots {
                if !live.contains(&(category.as_str(), hash)) {
                    tx.execute("DELETE FROM roots WHERE category = ? AND hash = ?", params![category, hash.to_be_bytes()])?;
                }
            }

            let live_keys = tx
                .prepare("SELECT DISTINCT key FROM roots")?
                .query_map([], |row| Ok(u128::from_be_bytes(row.get::<usize, [u8; 16]>(0)?)))?
                .collect::<Result<HashSet<_>, _>>()?;

            tx.commit()?;
            live_keys
        };

        let mut removed = 0;
        for entry in dir_entries(&self.sets_path)? {
            let key = u128::from_str_radix(&entry.file_name().to_string_lossy(), 16).ok();
            if key.is_some_and(|key| live_keys.contains(&key)) {
                continue;
            }

            let _lock = match DirLock::exclusive_noblock(entry.path()) {
                result if would_block(&result) => continue,
                result => result,
            }?;

            force_rm(entry.path())?;
            removed += 1;

            if let Some(key) = key {
                self.index
                    .lock()
                    .unwrap()
                    .execute("DELETE FROM members WHERE key = ?", params![key.to_be_bytes()])?;
            }
        }

        Ok(removed)
    }

    fn open(&self, key: u128) -> Result<Option<DepSetBacking>, FileSystemError> {
        let _sets_lock = DirLock::shared(&self.sets_path)?;

        let entry_path = self.entry_path(key);
        match DirLock::shared_noblock(&entry_path) {
            Ok(lock) => Ok(Some(DepSetBacking::Cached {
                _lock: lock,
                path: entry_path,
            })),
            Err(FileSystemError::Open { source, .. }) if source.kind() == ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn insert(&self, workdir: WorkDirectory, key: u128) -> Result<DepSetBacking, FileSystemError> {
        let entry_path = self.entry_path(key);

        let sets_lock = DirLock::shared(&self.sets_path)?;
        let rename_error = match rename(workdir.path(), &entry_path) {
            Ok(()) => {
                return Ok(DepSetBacking::Cached {
                    _lock: workdir.persist().relock_shared_noblock()?,
                    path: entry_path,
                });
            }
            Err(err) => err,
        };
        drop(sets_lock);

        if matches!(rename_error.kind(), ErrorKind::DirectoryNotEmpty | ErrorKind::AlreadyExists)
            && let Some(backing) = self.open(key)?
        {
            return Ok(backing);
        }

        Err(FileSystemError::Rename {
            from: workdir.path(),
            to: entry_path,
            source: rename_error,
        })
    }
}

enum DepSetBacking {
    Cached { _lock: DirLock<LockShared>, path: PathBuf },
    Transient(WorkDirectory),
}

impl DepSetBacking {
    fn path(&self) -> PathBuf {
        match self {
            Self::Cached { path, .. } => path.clone(),
            Self::Transient(workdir) => workdir.path(),
        }
    }
}

pub struct DepSet {
    backing: DepSetBacking,
    key: u128,
}

impl DepSet {
    pub fn get<E: std::error::Error + 'static>(
        cache: Option<&DepSetCache>,
        workdir_parent: &Arc<WorkDirectoryParent>,
        spec: DepSetSpec,
        install: impl FnOnce(&Path) -> Result<(), E>,
    ) -> Result<Self, DepSetError<E>> {
        let DepSetSpec {
            platform,
            key,
            members,
            root,
        } = spec;

        let Some(cache) = cache else {
            let workdir = WorkDirectory::create(workdir_parent)?;
            install(&workdir.path()).map_err(DepSetError::Install)?;
            return Ok(Self {
                backing: DepSetBacking::Transient(workdir),
                key,
            });
        };

        let backing = match cache.open(key)? {
            Some(backing) => backing,
            None => {
                let workdir = WorkDirectory::create(workdir_parent)?;
                install(&workdir.path()).map_err(DepSetError::Install)?;

                if cache.deduplicate {
                    cache.deduplicate(&workdir.path(), key, &members, workdir_parent)?;
                }

                let backing = cache.insert(workdir, key)?;
                cache.add_members(key, &members)?;
                backing
            }
        };

        if let Some(root) = root {
            cache.add_root(&root, platform, key)?;
        }

        Ok(Self { backing, key })
    }

    pub fn path(&self) -> PathBuf {
        self.backing.path()
    }

    pub fn key(&self) -> u128 {
        self.key
    }
}
