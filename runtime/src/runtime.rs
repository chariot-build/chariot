use std::{
    collections::HashMap,
    ffi::{CString, OsStr, c_uint},
    fs::{File, create_dir_all, metadata, remove_dir, remove_file, write},
    io::{ErrorKind, Write},
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd},
        unix::ffi::OsStrExt,
    },
    panic,
    path::{Component, Path, PathBuf},
};

use nix::{
    errno::Errno,
    fcntl::OFlag,
    libc,
    mount::{MntFlags, MsFlags, mount, umount2},
    poll::{PollFd, PollFlags, PollTimeout, poll},
    sched::{CloneFlags, unshare},
    sys::{
        statvfs::statvfs,
        wait::{WaitStatus, waitpid},
    },
    unistd::{
        ForkResult, Gid, Pid, Uid, chdir, dup2_stderr, dup2_stdin, dup2_stdout, execve, fork, getegid, geteuid, pipe2, pivot_root, read, setgid,
        setuid,
    },
};

use crate::{Mount, MountKind, RuntimeError, StderrTarget};

pub(crate) struct Command {
    candidates: Vec<CString>,
    argv: Vec<CString>,
    envp: Vec<CString>,
}

impl Command {
    pub(crate) fn new<'a>(args: impl IntoIterator<Item = &'a str>, environment: &HashMap<&OsStr, &OsStr>) -> Result<Self, RuntimeError> {
        let cstring = |bytes: &[u8]| CString::new(bytes).map_err(|_| RuntimeError::InvalidCommand);

        let argv = args.into_iter().map(|arg| cstring(arg.as_bytes())).collect::<Result<Vec<_>, _>>()?;
        let envp = environment
            .iter()
            .map(|(key, value)| cstring(&[key.as_bytes(), b"=", value.as_bytes()].concat()))
            .collect::<Result<Vec<_>, _>>()?;

        let program = argv.first().ok_or(RuntimeError::InvalidCommand)?;
        let candidates = if program.as_bytes().contains(&b'/') {
            vec![program.clone()]
        } else {
            let search_path = environment.get(OsStr::new("PATH")).map_or(&b""[..], |path| path.as_bytes());
            search_path
                .split(|&byte| byte == b':')
                .map(|dir| {
                    let dir = if dir.is_empty() { &b"."[..] } else { dir };
                    cstring(&[dir, b"/", program.as_bytes()].concat())
                })
                .collect::<Result<_, _>>()?
        };

        Ok(Self { candidates, argv, envp })
    }

    fn exec(&self) -> Errno {
        let mut error = Errno::ENOENT;
        for candidate in &self.candidates {
            match execve(candidate, &self.argv, &self.envp).unwrap_err() {
                Errno::ENOENT | Errno::ENOTDIR => {}
                Errno::EACCES => error = Errno::EACCES,
                errno => return errno,
            }
        }
        error
    }
}

struct Sandbox<'a> {
    rootfs_path: &'a Path,
    uid: Uid,
    gid: Gid,
    cwd: &'a Path,
    mounts: &'a [&'a Mount],
    command: &'a Command,
    network_isolation: bool,
    pipe_stdin: bool,
    stdout: Option<RawFd>,
    stderr: Option<RawFd>,
}

type Stream<'a> = (OwnedFd, &'a mut dyn Write);

fn capture<'a>(streams: &mut Vec<Stream<'a>>, writer: &'a mut dyn Write) -> Result<OwnedFd, RuntimeError> {
    let (read, write) = pipe2(OFlag::O_CLOEXEC).map_err(|errno| RuntimeError::Pipe { errno })?;
    streams.push((read, writer));
    Ok(write)
}

fn forward_output(mut streams: Vec<Stream>) -> Result<(), RuntimeError> {
    let mut buffer = [0; 16 * 1024];
    while !streams.is_empty() {
        let mut fds: Vec<PollFd> = streams.iter().map(|(fd, _)| PollFd::new(fd.as_fd(), PollFlags::POLLIN)).collect();
        match poll(&mut fds, PollTimeout::NONE) {
            Ok(_) | Err(Errno::EINTR) => {}
            Err(errno) => return Err(RuntimeError::Poll { errno }),
        }
        let ready: Vec<bool> = fds.iter().map(|fd| fd.any().unwrap_or(false)).collect();
        drop(fds);

        for index in (0..streams.len()).rev().filter(|&index| ready[index]) {
            let (fd, writer) = &mut streams[index];
            match read(fd.as_fd(), &mut buffer) {
                Ok(0) => drop(streams.remove(index)),
                Ok(count) => writer
                    .write_all(&buffer[..count])
                    .and_then(|_| writer.flush())
                    .map_err(|source| RuntimeError::Write { source })?,
                Err(Errno::EINTR) => {}
                Err(errno) => return Err(RuntimeError::Read { errno }),
            }
        }
    }
    Ok(())
}

pub(crate) fn runtime_execute_bare(
    rootfs_path: &Path,
    uid: Uid,
    gid: Gid,
    cwd: &Path,
    mounts: &[&Mount],
    command: &Command,
    network_isolation: bool,
    pipe_stdin: bool,
    stdout: Option<&mut dyn Write>,
    stderr: StderrTarget<'_>,
) -> Result<i32, RuntimeError> {
    let mut streams = Vec::with_capacity(2);
    let stdout = stdout.map(|writer| capture(&mut streams, writer)).transpose()?;
    let (stderr, merge_stderr) = match stderr {
        StderrTarget::Capture(writer) => (Some(capture(&mut streams, writer)?), false),
        StderrTarget::Merge => (None, true),
        StderrTarget::Discard => (None, false),
    };

    let stdout_fd = stdout.as_ref().map(|fd| fd.as_raw_fd());
    let stderr_fd = match &stderr {
        Some(fd) => Some(fd.as_raw_fd()),
        None if merge_stderr => stdout_fd,
        None => None,
    };

    match unsafe { fork() }.map_err(|errno| RuntimeError::Fork { errno })? {
        ForkResult::Parent { child } => {
            drop((stdout, stderr));
            forward_output(streams)?;
            let status = wait(child).map_err(|errno| RuntimeError::WaitPID { errno })?;
            exit_code(status).ok_or(RuntimeError::InvalidWaitStatus { status })
        }
        ForkResult::Child => {
            close_inherited_fds([stdout_fd, stderr_fd]);
            Sandbox {
                rootfs_path,
                uid,
                gid,
                cwd,
                mounts,
                command,
                network_isolation,
                pipe_stdin,
                stdout: stdout_fd,
                stderr: stderr_fd,
            }
            .enter_user_namespace()
        }
    }
}

fn wait(pid: Pid) -> nix::Result<WaitStatus> {
    loop {
        match waitpid(pid, None) {
            Err(Errno::EINTR) => continue,
            result => return result,
        }
    }
}

fn exit_code(status: WaitStatus) -> Option<i32> {
    match status {
        WaitStatus::Exited(_, code) => Some(code),
        WaitStatus::Signaled(_, signal, _) => Some(128 + signal as i32),
        _ => None,
    }
}

fn exit(code: i32) -> ! {
    unsafe { libc::_exit(code) }
}

fn supervise(child: Pid) -> ! {
    let status = wait(child).expect("waitpid failed");
    exit(exit_code(status).expect("waitpid returned invalid wait status"))
}

fn set_panic_hook(stage: &'static str) {
    panic::set_hook(Box::new(move |info| {
        eprintln!(
            "Chariot runtime ({stage} process) panic `{}`",
            info.payload_as_str().unwrap_or("no message")
        );
        exit(1);
    }));
}

fn close_inherited_fds(extra: [Option<RawFd>; 2]) {
    fn close_fd_range(from: c_uint, to: c_uint) {
        unsafe { libc::syscall(libc::SYS_close_range, from, to, 0) };
    }

    let mut keep = [0, 1, 2, 0, 0];
    let mut kept = 3;
    for fd in extra.into_iter().flatten() {
        keep[kept] = fd;
        kept += 1;
    }

    let keep = &mut keep[..kept];
    keep.sort_unstable();

    let mut low: RawFd = 0;
    for &fd in keep.iter() {
        if fd > low {
            close_fd_range(low as c_uint, (fd - 1) as c_uint);
        }
        low = fd + 1;
    }
    close_fd_range(low as c_uint, c_uint::MAX);
}

impl Sandbox<'_> {
    fn enter_user_namespace(&self) -> ! {
        set_panic_hook("child");

        let euid = geteuid();
        let egid = getegid();

        unshare(CloneFlags::CLONE_NEWUSER | CloneFlags::CLONE_NEWPID).expect("unshare user and pid failed");

        write("/proc/self/setgroups", "deny").expect("setgroups write failed");
        write("/proc/self/gid_map", format!("{} {} 1", self.gid, egid)).expect("gid_map write failed");
        write("/proc/self/uid_map", format!("{} {} 1", self.uid, euid)).expect("uid_map write failed");

        setgid(self.gid).expect("setgid failed");
        setuid(self.uid).expect("setuid failed");

        match unsafe { fork() }.expect("init process fork failed") {
            ForkResult::Parent { child } => supervise(child),
            ForkResult::Child => self.init(),
        }
    }

    fn init(&self) -> ! {
        set_panic_hook("init");

        unshare(CloneFlags::CLONE_NEWNS).expect("unshare mounts failed");
        if self.network_isolation {
            unshare(CloneFlags::CLONE_NEWNET).expect("unshare network failed");
        }

        mount(None::<&str>, "/", None::<&str>, MsFlags::MS_REC | MsFlags::MS_PRIVATE, None::<&str>).expect("private mount of `/` failed");

        for mount in self.mounts {
            let dest = self.in_rootfs(&mount.dest);
            ensure_mountpoint(&dest, mount);
            apply_mount(&dest, mount);
        }

        chdir(self.rootfs_path).expect("rootfs chdir failed");
        pivot_root(".", ".").expect("pivot_root failed");
        umount2(".", MntFlags::MNT_DETACH).expect("old root unmount failed");
        chdir(&Path::new("/").join(self.cwd)).expect("cwd chdir failed");

        match unsafe { fork() }.expect("program fork failed") {
            ForkResult::Parent { child } => supervise(child),
            ForkResult::Child => self.program(),
        }
    }

    fn program(&self) -> ! {
        set_panic_hook("program");

        let dev_null = File::options().read(true).write(true).open("/dev/null").expect("open /dev/null failed");
        let output = |fd: Option<RawFd>| fd.map_or(dev_null.as_fd(), |fd| unsafe { BorrowedFd::borrow_raw(fd) });

        if !self.pipe_stdin {
            dup2_stdin(&dev_null).expect("dup2 stdin failed");
        }
        dup2_stdout(output(self.stdout)).expect("dup2 stdout failed");
        dup2_stderr(output(self.stderr)).expect("dup2 stderr failed");

        let errno = self.command.exec();
        panic!("error while executing program: {errno}");
    }

    fn in_rootfs(&self, path: &Path) -> PathBuf {
        let mut result = self.rootfs_path.to_path_buf();
        for component in path.components() {
            match component {
                Component::Prefix(_) | Component::RootDir | Component::CurDir => {}
                Component::ParentDir | Component::Normal(_) => result.push(component),
            }
        }
        result
    }
}

fn ensure_mountpoint(path: &Path, mount: &Mount) {
    let is_file = matches!(mount.kind, MountKind::Bind { is_file: true, .. });

    match metadata(path) {
        Ok(meta) => match (is_file, meta.is_dir()) {
            (true, true) => remove_dir(path).expect("prepare_mount failed: remove_dir failed"),
            (false, false) => remove_file(path).expect("prepare_mount failed: remove_file failed"),
            _ => return,
        },
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => panic!("prepare_mount failed: metadata failed: {err}"),
    }

    if is_file {
        if let Some(parent) = path.parent() {
            create_dir_all(parent).expect("prepare_mount failed: parent creation failed");
        }
        File::create(path).expect("prepare_mount failed: file creation failed");
    } else {
        create_dir_all(path).expect("prepare_mount failed: dir creation failed");
    }
}

fn apply_mount(dest: &Path, config: &Mount) {
    let remount_flags = |read_only: bool| {
        let locked_flags =
            MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC | MsFlags::MS_NOATIME | MsFlags::MS_NODIRATIME | MsFlags::MS_RELATIME;
        let current_flags = statvfs(dest).expect("statvfs of mount failed").flags();
        let mut flags = MsFlags::MS_BIND | MsFlags::MS_REMOUNT | (MsFlags::from_bits_truncate(current_flags.bits()) & locked_flags);
        flags.set(MsFlags::MS_RDONLY, read_only);
        flags
    };

    match &config.kind {
        MountKind::Bind { from, read_only, .. } => {
            mount(Some(from), dest, None::<&str>, MsFlags::MS_BIND | MsFlags::MS_REC, None::<&str>).expect("configured bind mount failed");
            if *read_only {
                mount(None::<&str>, dest, None::<&str>, remount_flags(true), None::<&str>).expect("configured bind mount failed (readonly remount)");
            }
        }
        MountKind::Remount { readonly } => {
            mount(None::<&str>, dest, None::<&str>, remount_flags(*readonly), None::<&str>).expect("configured remount failed");
        }
        MountKind::FS { fstype } => {
            mount(None::<&str>, dest, Some(fstype.as_str()), MsFlags::empty(), None::<&str>).expect("configured fs mount failed");
        }
        MountKind::OverlayFS(overlay) => {
            mount(
                None::<&str>,
                dest,
                Some("overlay"),
                MsFlags::empty(),
                Some(overlay.data_string().as_os_str()),
            )
            .expect("configured overlayfs mount failed");
        }
    }
}
