use std::{
    collections::HashMap,
    fmt::Display,
    fs::File,
    hash::Hash,
    io::{self, Read, Seek, SeekFrom, Write, sink},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use chariot_core::{
    config::{
        package::{Package, PackagePlatform},
        source::Source,
    },
    graph::TaskKind,
};
use chariot_rootfs::ManifestFetchSpec;
use clap::ValueEnum;
use console::{strip_ansi_codes, style};
use xxhash_rust::xxh3::Xxh3;

use crate::{
    cache::logs::RunLogs,
    terminal::{BarWriter, RenderHandle, Terminal},
};

const FAILURE_LOG_MAX_LINES: usize = 100;
const FAILURE_LOG_MAX_BYTES: u64 = 256 * 1024;
const PKGSET_LOG_STEP: &str = "pull";
const DEPSET_LOG_STEP: &str = "install";
const RENDER_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, ValueEnum)]
pub enum LogKind {
    #[value(alias = "package")]
    Pkg,
    Tool,
    Source,
    Rootfs,
    Pkgset,
    Depset,
}

impl LogKind {
    pub fn key(self) -> &'static str {
        match self {
            Self::Pkg => "pkg",
            Self::Tool => "tool",
            Self::Source => "source",
            Self::Rootfs => "rootfs",
            Self::Pkgset => "pkgset",
            Self::Depset => "depset",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Pkg => "package",
            Self::Tool => "tool",
            Self::Source => "source",
            Self::Rootfs => "rootfs",
            Self::Pkgset => "package set",
            Self::Depset => "dependency set",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::value_variants().iter().copied().find(|kind| kind.key() == key)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LogRef {
    pub kind: LogKind,
    pub hash: u128,
}

impl LogRef {
    pub fn task(kind: &TaskKind) -> Self {
        match kind {
            TaskKind::Package { package, .. } => Self::package(package),
            TaskKind::Source { source } => Self::source(source),
        }
    }

    pub fn package(package: &Package) -> Self {
        Self {
            kind: match package.platform {
                PackagePlatform::Host => LogKind::Tool,
                PackagePlatform::Target => LogKind::Pkg,
            },
            hash: package.get_package_hash(),
        }
    }

    pub fn source(source: &Source) -> Self {
        Self {
            kind: LogKind::Source,
            hash: source.get_full_hash(),
        }
    }

    pub fn rootfs(spec: &ManifestFetchSpec) -> Self {
        let mut hasher = Xxh3::new();
        spec.hash(&mut hasher);

        Self {
            kind: LogKind::Rootfs,
            hash: hasher.digest128(),
        }
    }

    pub fn pkgset(hash: u128) -> Self {
        Self { kind: LogKind::Pkgset, hash }
    }

    pub fn depset(key: u128) -> Self {
        Self {
            kind: LogKind::Depset,
            hash: key,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ActivityId(usize);

pub struct Activity {
    pub label: String,
    pub log: Option<LogRef>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    CacheHit,
    Finished,
    Failed { message: String },
    Skipped,
}

struct ActivityState {
    label: String,
    log: Option<LogRef>,
    bar: Option<usize>,
    last_log: Option<PathBuf>,
}

#[derive(Default)]
struct Progress {
    cached: usize,
    completed: usize,
    total: usize,
}

pub struct Reporter {
    terminal: Arc<Terminal>,
    logs: RunLogs,
    next_id: AtomicUsize,
    activities: Mutex<HashMap<ActivityId, ActivityState>>,
    progress: Mutex<Progress>,
}

impl Reporter {
    pub fn new(simple: bool, logs: RunLogs) -> (Arc<Self>, RenderHandle) {
        let terminal = Arc::new(Terminal::new(simple));
        let render_handle = terminal.spawn_renderer(RENDER_INTERVAL);

        let reporter = Self {
            terminal,
            logs,
            next_id: AtomicUsize::new(0),
            activities: Mutex::new(HashMap::new()),
            progress: Mutex::new(Progress::default()),
        };

        (Arc::new(reporter), render_handle)
    }

    pub fn register(&self, activity: Activity) -> ActivityId {
        let id = ActivityId(self.next_id.fetch_add(1, Ordering::Relaxed));

        self.activities.lock().unwrap().insert(
            id,
            ActivityState {
                label: activity.label,
                log: activity.log,
                bar: None,
                last_log: None,
            },
        );
        self.update_progress(|progress| progress.total += 1);

        id
    }

    pub fn start(&self, id: ActivityId) {
        let mut activities = self.activities.lock().unwrap();
        let Some(state) = activities.get_mut(&id) else { return };

        self.bar_for(state);

        if !self.terminal.is_tty() {
            self.terminal.println(format!("* started: {}", state.label));
        }
    }

    pub fn finish(&self, id: ActivityId, outcome: Outcome) {
        let Some(state) = self.activities.lock().unwrap().remove(&id) else {
            return;
        };

        match outcome {
            Outcome::CacheHit => {
                if !self.terminal.is_tty() {
                    self.terminal.println(format!("* cache hit: {}", state.label));
                }

                self.update_progress(|progress| {
                    progress.completed += 1;
                    progress.cached += 1;
                });
            }
            Outcome::Finished => {
                let elapsed = state
                    .bar
                    .and_then(|bar| self.terminal.get_bar_elapsed(bar))
                    .map(|elapsed| format!(" in {}", format_duration(elapsed)))
                    .unwrap_or_default();

                self.terminal.println(
                    style(format!("* completed{}: {}", elapsed, state.label))
                        .dim()
                        .green()
                        .for_stderr()
                        .to_string(),
                );

                self.update_progress(|progress| progress.completed += 1);
            }
            Outcome::Skipped => {
                self.terminal
                    .println(style(format!("* skipped: {}", state.label)).dim().yellow().for_stderr().to_string());
            }
            Outcome::Failed { message } => {
                self.terminal
                    .println(style(format!("* failed: {}: {}", state.label, message)).red().for_stderr().to_string());

                if let Some(path) = &state.last_log {
                    if let Some(tail) = log_tail(path) {
                        self.terminal.println(style(tail).for_stderr().to_string());
                    }

                    self.terminal
                        .println(style(format!("full log: {}", path.display())).dim().for_stderr().to_string());
                }
            }
        }

        if let Some(bar) = state.bar {
            self.terminal.remove_bar(bar);
        }
    }

    pub fn activity<T, E: Display>(&self, activity: Activity, work: impl FnOnce(ActivityId) -> Result<T, E>) -> Result<T, E> {
        let id = self.register(activity);
        self.start(id);

        let result = work(id);
        self.finish(
            id,
            match &result {
                Ok(_) => Outcome::Finished,
                Err(err) => Outcome::Failed { message: err.to_string() },
            },
        );

        result
    }

    pub fn step(&self, id: ActivityId, step: &str) -> Box<dyn Write> {
        self.writer(id, None, step)
    }

    pub fn pkgset(&self, id: ActivityId, hash: u128) -> Box<dyn Write> {
        self.writer(id, Some(LogRef::pkgset(hash)), PKGSET_LOG_STEP)
    }

    pub fn depset(&self, id: ActivityId, key: u128) -> Box<dyn Write> {
        self.writer(id, Some(LogRef::depset(key)), DEPSET_LOG_STEP)
    }

    pub fn warn(&self, message: &str) {
        self.terminal.println(warning_line(message));
    }

    fn writer(&self, id: ActivityId, log: Option<LogRef>, step: &str) -> Box<dyn Write> {
        let mut activities = self.activities.lock().unwrap();
        let Some(state) = activities.get_mut(&id) else {
            return Box::new(sink());
        };

        let file = log.or(state.log).and_then(|log| match self.logs.open(log.kind.key(), log.hash, step) {
            Ok((path, file)) => {
                state.last_log = Some(path);
                Some(file)
            }
            Err(err) => {
                self.warn(&format!("Failed to open log of step `{}` of {}: {}", step, state.label, err));
                None
            }
        });

        Box::new(LogWriter {
            inner: self.terminal.get_bar_writer(self.bar_for(state)),
            file,
        })
    }

    fn bar_for(&self, state: &mut ActivityState) -> usize {
        *state.bar.get_or_insert_with(|| self.terminal.add_bar(state.label.clone()))
    }

    fn update_progress(&self, update: impl FnOnce(&mut Progress)) {
        let mut progress = self.progress.lock().unwrap();
        update(&mut progress);

        self.terminal.set_footer(format!(
            "{}/{} tasks done ({} cache hits)",
            progress.completed, progress.total, progress.cached
        ));
    }
}

pub fn warning_line(message: &str) -> String {
    format!("{} {}", style("warning:").yellow().bold().for_stderr(), message)
}

pub fn error_line(message: &str) -> String {
    format!("{} {}", style("error:").red().bold().for_stderr(), message)
}

struct LogWriter {
    inner: BarWriter,
    file: Option<File>,
}

impl Write for LogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buf)?;

        if let Some(file) = &mut self.file
            && file.write_all(&buf[..written]).is_err()
        {
            self.file = None;
        }

        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(file) = &mut self.file {
            let _ = file.flush();
        }

        self.inner.flush()
    }
}

fn log_tail(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let length = file.metadata().ok()?.len();

    let from = length.saturating_sub(FAILURE_LOG_MAX_BYTES);
    file.seek(SeekFrom::Start(from)).ok()?;

    let mut data = Vec::new();
    file.read_to_end(&mut data).ok()?;

    let text = String::from_utf8_lossy(&data);
    let text = strip_ansi_codes(&text);

    let mut lines = text.lines().collect::<Vec<_>>();
    if from > 0 && !lines.is_empty() {
        lines.remove(0);
    }

    let skipped = lines.len().saturating_sub(FAILURE_LOG_MAX_LINES);
    let tail = &lines[skipped..];
    if tail.iter().all(|line| line.trim().is_empty()) {
        return None;
    }

    let rule = "-".repeat(10);
    let heading = match from > 0 || skipped > 0 {
        true => format!("last {} lines of log", tail.len()),
        false => String::from("log"),
    };

    Some(format!("{rule} {heading} {rule}\n{}\n{rule} end of log {rule}", tail.join("\n")))
}

fn format_duration(d: Duration) -> String {
    let total = d.as_secs();
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);

    match (h, m) {
        (0, 0) => format!("{s}s"),
        (0, _) => format!("{m}m {s}s"),
        _ => format!("{h}h {m}m {s}s"),
    }
}
