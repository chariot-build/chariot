use std::{
    collections::HashMap,
    error::Error,
    ffi::{OsStr, OsString},
    fmt::{self, Debug, Display, Formatter},
    fs::canonicalize,
    io::{self, Write},
    iter,
    path::{Path, PathBuf},
};

use nix::{
    errno::Errno,
    sys::wait::WaitStatus,
    unistd::{Gid, Uid},
};

use crate::runtime::{Command, runtime_execute_bare};

#[cfg(not(target_os = "linux"))]
compile_error!("Chariot runtime only supports linux.");

const FILESYSTEMS: &[(&str, &str)] = &[
    ("/dev/pts", "devpts"),
    ("/dev/shm", "tmpfs"),
    ("/run", "tmpfs"),
    ("/tmp", "tmpfs"),
    ("/proc", "proc"),
];

const BOUND_DEVICE_FILES: &[&str] = &["tty", "random", "urandom", "null", "zero", "full"];

const RESOLV_CONF_PATH: &str = "/etc/resolv.conf";

mod runtime;

#[derive(Debug, Clone)]
pub struct OverlayUpperDirectory {
    pub work_directory: PathBuf,
    pub upper_directory: PathBuf,
}

#[derive(Debug, Clone)]
pub struct Overlay {
    pub upper_directory: Option<OverlayUpperDirectory>,

    /// Layers descend by index, index 0 is the topmost etc
    pub lower_directories: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
pub enum MountKind {
    Bind { from: PathBuf, read_only: bool, is_file: bool },
    Remount { readonly: bool },
    FS { fstype: String },
    OverlayFS(Overlay),
}

#[derive(Debug, Clone)]
pub struct Mount {
    pub dest: PathBuf,
    pub kind: MountKind,
}

pub enum StderrTarget<'a> {
    Discard,
    Merge,
    Capture(&'a mut dyn Write),
}

#[derive(Debug)]
pub enum RuntimeError {
    Read { errno: Errno },
    Write { source: io::Error },
    Pipe { errno: Errno },
    Poll { errno: Errno },
    Fork { errno: Errno },
    WaitPID { errno: Errno },
    InvalidWaitStatus { status: WaitStatus },
    InvalidCommand,
}

impl Error for RuntimeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Read { errno } | Self::Pipe { errno } | Self::Poll { errno } | Self::Fork { errno } | Self::WaitPID { errno } => Some(errno),
            Self::Write { source } => Some(source),
            Self::InvalidWaitStatus { .. } | Self::InvalidCommand => None,
        }
    }
}

impl Display for RuntimeError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            RuntimeError::Read { .. } => write!(f, "Failed to read from output pipe"),
            RuntimeError::Write { .. } => write!(f, "Failed to write to log writer"),
            RuntimeError::Pipe { .. } => write!(f, "Failed to create output pipe"),
            RuntimeError::Poll { .. } => write!(f, "Failed to poll on output pipe"),
            RuntimeError::Fork { .. } => write!(f, "Failed to fork"),
            RuntimeError::WaitPID { .. } => write!(f, "WaitPID failed on child fork"),
            RuntimeError::InvalidWaitStatus { .. } => write!(f, "Runtime returned an invalid wait status"),
            RuntimeError::InvalidCommand => write!(f, "Command is empty or contains a NUL byte"),
        }
    }
}

impl Overlay {
    fn data_string(&self) -> OsString {
        assert!(!self.lower_directories.is_empty(), "Overlay must contain at least one lower directory");

        let mut data = OsString::from("lowerdir=");
        for (i, dir) in self.lower_directories.iter().enumerate() {
            if i > 0 {
                data.push(":");
            }
            data.push(dir);
        }
        if let Some(upper) = &self.upper_directory {
            data.push(",upperdir=");
            data.push(&upper.upper_directory);
            data.push(",workdir=");
            data.push(&upper.work_directory);
        }
        data.push(",userxattr");
        data
    }
}

impl Mount {
    fn bind(dest: impl Into<PathBuf>, from: impl Into<PathBuf>, read_only: bool, is_file: bool) -> Self {
        Self {
            dest: dest.into(),
            kind: MountKind::Bind {
                from: from.into(),
                read_only,
                is_file,
            },
        }
    }

    fn fs(dest: impl Into<PathBuf>, fstype: &str) -> Self {
        Self {
            dest: dest.into(),
            kind: MountKind::FS { fstype: fstype.to_string() },
        }
    }
}

pub fn runtime_execute(
    rootfs_path: impl AsRef<Path>,
    root_readonly: bool,
    uid: u32,
    gid: u32,
    cwd: impl AsRef<Path>,
    early_mounts: &Vec<&Mount>,
    late_mounts: &Vec<&Mount>,
    environment: &HashMap<impl AsRef<str>, impl AsRef<str>>,
    network_isolation: bool,
    stdin: bool,
    stdout: Option<&mut dyn Write>,
    stderr: StderrTarget<'_>,
    args: Vec<impl AsRef<str>>,
) -> Result<i32, RuntimeError> {
    let path = match uid {
        0 => "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin",
        _ => "/usr/local/bin:/usr/bin:/bin",
    };
    let mut env: HashMap<&OsStr, &OsStr> = HashMap::from([
        ("HOME".as_ref(), cwd.as_ref().as_os_str()),
        ("PATH".as_ref(), path.as_ref()),
        ("LD_LIBRARY_PATH".as_ref(), "/usr/local/lib64:/usr/local/lib:/usr/lib64:/usr/lib".as_ref()),
        ("LANG".as_ref(), "en_US.UTF-8".as_ref()),
        ("TERM".as_ref(), "xterm-256color".as_ref()),
    ]);
    env.extend(environment.iter().map(|(k, v)| (OsStr::new(k.as_ref()), OsStr::new(v.as_ref()))));

    let command = Command::new(args.iter().map(|arg| arg.as_ref()), &env)?;

    let mut system_mounts = Vec::new();
    if !network_isolation && let Ok(resolv_conf) = canonicalize(RESOLV_CONF_PATH) {
        system_mounts.push(Mount::bind(RESOLV_CONF_PATH, resolv_conf, true, true));
    }
    for device in BOUND_DEVICE_FILES {
        let path = Path::new("/dev").join(device);
        system_mounts.push(Mount::bind(&path, &path, false, true));
    }
    for (path, fstype) in FILESYSTEMS {
        system_mounts.push(Mount::fs(path, fstype));
    }

    let root_bind = Mount::bind("", rootfs_path.as_ref(), true, false);
    let root_remount = Mount {
        dest: PathBuf::new(),
        kind: MountKind::Remount { readonly: root_readonly },
    };

    let mounts: Vec<&Mount> = iter::once(&root_bind)
        .chain(early_mounts.iter().copied())
        .chain(&system_mounts)
        .chain(late_mounts.iter().copied())
        .chain(iter::once(&root_remount))
        .collect();

    runtime_execute_bare(
        rootfs_path.as_ref(),
        Uid::from_raw(uid),
        Gid::from_raw(gid),
        cwd.as_ref(),
        &mounts,
        &command,
        network_isolation,
        stdin,
        stdout,
        stderr,
    )
}
