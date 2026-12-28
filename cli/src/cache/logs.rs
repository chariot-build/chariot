use std::{
    collections::{HashMap, hash_map::Entry},
    fs::{File, OpenOptions, create_dir, exists},
    io::ErrorKind,
    path::{Path, PathBuf},
    process,
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use chariot_util::{
    fs::{FileSystemError, dir_entries, force_rm, make_path},
    lock::{DirLock, LockShared, would_block},
};
use jiff::{Timestamp, civil, tz::TimeZone};

const LOG_SUFFIX: &str = ".log";
const NAME_SEPARATOR: char = '-';
const RUN_SEPARATOR: char = '.';
const TIMESTAMP_LENGTH: usize = 16;
const TIMESTAMP_FORMAT: &str = "%Y%m%dT%H%M%SZ";

pub struct Logs {
    path: PathBuf,
}

pub struct LogRun {
    pub key: String,
    pub hash: String,
    pub id: String,
    pub path: PathBuf,
    pub running: bool,
    pub logs: Vec<(String, PathBuf)>,
}

impl LogRun {
    pub fn order(&self) -> (&str, u64) {
        parse_run_id(&self.id).unwrap_or((&self.id, 0))
    }

    pub fn started(&self) -> Option<Timestamp> {
        let (timestamp, _) = parse_run_id(&self.id)?;
        Some(
            civil::DateTime::strptime(TIMESTAMP_FORMAT, timestamp)
                .ok()?
                .to_zoned_datetime(TimeZone::UTC)
                .ok()?
                .timestamp(),
        )
    }
}

impl Logs {
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
        }
    }

    pub fn start_run(&self) -> RunLogs {
        RunLogs {
            path: self.path.clone(),
            id: format!("{}{RUN_SEPARATOR}{}", format_timestamp(SystemTime::now()), process::id()),
            dirs: Mutex::new(HashMap::new()),
        }
    }

    pub fn prune(&self, max_age: Option<Duration>, keep: Option<usize>) -> Result<usize, FileSystemError> {
        let cutoff = max_age.map(|max_age| format_timestamp(SystemTime::now().checked_sub(max_age).unwrap_or(UNIX_EPOCH)));

        let mut removed = 0;
        let mut grouped: HashMap<(String, String), Vec<LogRun>> = HashMap::new();
        for run in self.all_runs()? {
            grouped.entry((run.key.clone(), run.hash.clone())).or_default().push(run);
        }

        for runs in grouped.into_values() {
            let keep_from = keep.map_or(0, |keep| runs.len().saturating_sub(keep));

            for (index, run) in runs.into_iter().enumerate() {
                if index >= keep_from && cutoff.as_ref().is_none_or(|cutoff| run.order().0 > cutoff.as_str()) {
                    continue;
                }

                let _lock = match DirLock::exclusive_noblock(&run.path) {
                    result if would_block(&result) => continue,
                    result => result,
                }?;

                force_rm(&run.path)?;
                removed += 1;
            }
        }

        Ok(removed)
    }

    pub fn all_runs(&self) -> Result<Vec<LogRun>, FileSystemError> {
        if !path_exists(&self.path)? {
            return Ok(Vec::new());
        }

        let mut runs = Vec::new();
        for entry in dir_entries(&self.path)? {
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }

            let name = entry.file_name().to_string_lossy().into_owned();
            let Some((key, hash, id)) = parse_run_dir_name(&name) else {
                continue;
            };

            let path = entry.path();

            runs.push(LogRun {
                key: key.to_string(),
                hash: hash.to_string(),
                id: id.to_string(),
                logs: step_logs(&path)?,
                running: is_locked(&path),
                path,
            });
        }

        runs.sort_by(|a, b| (&a.key, &a.hash, a.order()).cmp(&(&b.key, &b.hash, b.order())));

        Ok(runs)
    }
}

pub struct RunLogs {
    path: PathBuf,
    id: String,
    dirs: Mutex<HashMap<(String, u128), RunDir>>,
}

struct RunDir {
    path: PathBuf,
    _lock: DirLock<LockShared>,
}

impl RunLogs {
    pub fn open(&self, key: &str, hash: u128, step: &str) -> Result<(PathBuf, File), FileSystemError> {
        let dir = match self.dirs.lock().unwrap().entry((key.to_string(), hash)) {
            Entry::Occupied(entry) => entry.get().path.clone(),
            Entry::Vacant(entry) => entry.insert(self.claim_dir(key, hash)?).path.clone(),
        };

        let path = dir.join(format!("{step}{LOG_SUFFIX}"));
        let file = OpenOptions::new()
            .append(true)
            .create(true)
            .open(&path)
            .map_err(|err| FileSystemError::Open {
                path: path.clone(),
                source: err,
            })?;

        Ok((path, file))
    }

    fn claim_dir(&self, key: &str, hash: u128) -> Result<RunDir, FileSystemError> {
        make_path(&self.path)?;

        let path = self.path.join(format!("{key}{NAME_SEPARATOR}{hash:x}{NAME_SEPARATOR}{}", self.id));
        create_dir(&path).map_err(|err| FileSystemError::CreateDirAll {
            path: path.clone(),
            source: err,
        })?;

        match DirLock::shared(&path) {
            Err(FileSystemError::Open { source, .. }) if source.kind() == ErrorKind::NotFound => self.claim_dir(key, hash),
            result => Ok(RunDir { _lock: result?, path }),
        }
    }
}

fn is_locked(dir: &Path) -> bool {
    would_block(&DirLock::exclusive_noblock(dir))
}

fn step_logs(dir: impl AsRef<Path>) -> Result<Vec<(String, PathBuf)>, FileSystemError> {
    let mut logs = Vec::new();
    for entry in dir_entries(&dir)? {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(step) = name.strip_suffix(LOG_SUFFIX) else {
            continue;
        };

        let modified = entry.metadata().and_then(|meta| meta.modified()).unwrap_or(UNIX_EPOCH);

        logs.push((modified, step.to_string(), entry.path()));
    }

    logs.sort();

    Ok(logs.into_iter().map(|(_, step, path)| (step, path)).collect())
}

fn path_exists(path: impl AsRef<Path>) -> Result<bool, FileSystemError> {
    exists(&path).map_err(|err| FileSystemError::Exists {
        path: path.as_ref().to_path_buf(),
        source: err,
    })
}

fn parse_run_dir_name(name: &str) -> Option<(&str, &str, &str)> {
    let mut parts = name.rsplitn(3, NAME_SEPARATOR);
    let id = parts.next()?;
    let hash = parts.next()?;
    let key = parts.next()?;

    parse_run_id(id)?;

    Some((key, hash, id))
}

fn parse_run_id(id: &str) -> Option<(&str, u64)> {
    let (timestamp, pid) = id.split_at_checked(TIMESTAMP_LENGTH)?;

    match pid {
        "" => Some((timestamp, 0)),
        pid => Some((timestamp, pid.strip_prefix(RUN_SEPARATOR)?.parse().ok()?)),
    }
}

fn format_timestamp(time: SystemTime) -> String {
    Timestamp::try_from(time)
        .unwrap_or(Timestamp::UNIX_EPOCH)
        .strftime(TIMESTAMP_FORMAT)
        .to_string()
}
