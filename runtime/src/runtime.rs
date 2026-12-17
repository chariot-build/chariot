use std::{
    collections::HashMap,
    ffi::{CString, OsStr, c_uint},
    fs::{File, create_dir_all, metadata, remove_dir, remove_file, write},
    io::{ErrorKind, Write},
    os::{
        fd::{AsFd, AsRawFd, OwnedFd, RawFd},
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
    sys::wait::{WaitStatus, waitpid},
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

enum StderrDest {
    Pipe(OwnedFd),
    MergeWithStdout,
    Null,
}

// Closes every descriptor inherited from the build process except stdio and
// `extra`, which holds the pipe ends the program is going to be wired up to.
//
// Only the innermost process of the fork chain execs, so `O_CLOEXEC` never
// fires for the supervisors in between. Without this they keep a copy of every
// descriptor the build process had open, including locks taken by other task
// threads: an flock lives as long as the last copy of its descriptor, so those
// locks would stay held for as long as the container runs.
fn close_inherited_fds(extra: [Option<RawFd>; 2]) {
    // Stdio is kept open: the supervisors report panics through stderr, and a
    // piped stdin arrives on descriptor zero.
    let mut keep = [0, 1, 2, 0, 0];
    let mut kept = 3;
    for fd in extra.into_iter().flatten() {
        keep[kept] = fd;
        kept += 1;
    }

    let keep = &mut keep[..kept];
    keep.sort_unstable();

    // Closing the gaps between the kept descriptors avoids having to move them
    // to fixed numbers first.
    let mut low: RawFd = 0;
    for &fd in keep.iter() {
        if fd > low {
            close_fd_range(low as c_uint, (fd - 1) as c_uint);
        }
        low = fd + 1;
    }
    close_fd_range(low as c_uint, c_uint::MAX);
}

fn close_fd_range(from: c_uint, to: c_uint) {
    // A single syscall, which is what makes this usable after forking from a
    // multithreaded process; walking `/proc/self/fd` would not be.
    unsafe { libc::syscall(libc::SYS_close_range, from, to, 0) };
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

pub(super) fn runtime_execute_bare(
    rootfs_path: impl AsRef<Path>,
    uid: Uid,
    gid: Gid,
    cwd: impl AsRef<Path>,
    mounts: Vec<&Mount>,
    command: &Command,
    network_isolation: bool,
    pipe_stdin: bool,
    stdout: Option<&mut dyn Write>,
    stderr: StderrTarget<'_>,
) -> Result<i32, RuntimeError> {
    let mut streams = Vec::with_capacity(2);
    let stdout_write = stdout.map(|writer| capture(&mut streams, writer)).transpose()?;
    let (stderr_write, merge_stderr) = match stderr {
        StderrTarget::Capture(writer) => (Some(capture(&mut streams, writer)?), false),
        StderrTarget::Merge => (None, true),
        StderrTarget::Discard => (None, false),
    };

    let fork_result = unsafe { fork() }.map_err(|errno| RuntimeError::Fork { errno })?;
    match fork_result {
        ForkResult::Parent { child: child_pid } => {
            drop((stdout_write, stderr_write));
            forward_output(streams)?;
            let status = wait(child_pid).map_err(|errno| RuntimeError::WaitPID { errno })?;
            exit_code(status).ok_or(RuntimeError::InvalidWaitStatus { status })
        }
        ForkResult::Child => {
            let stderr_fd = match stderr_write {
                Some(write_fd) => StderrDest::Pipe(write_fd),
                None if merge_stderr && stdout_write.is_some() => StderrDest::MergeWithStdout,
                None => StderrDest::Null,
            };
            let stdout_fd = stdout_write;

            close_inherited_fds([
                stdout_fd.as_ref().map(|fd| fd.as_raw_fd()),
                match &stderr_fd {
                    StderrDest::Pipe(fd) => Some(fd.as_raw_fd()),
                    StderrDest::MergeWithStdout | StderrDest::Null => None,
                },
            ]);

            child(
                rootfs_path,
                network_isolation,
                uid,
                gid,
                cwd.as_ref(),
                mounts,
                command,
                pipe_stdin,
                stdout_fd,
                stderr_fd,
            )
        }
    }
}

fn child(
    rootfs_path: impl AsRef<Path>,
    network_isolation: bool,
    uid: Uid,
    gid: Gid,
    cwd: &Path,
    mounts: Vec<&Mount>,
    command: &Command,
    pipe_stdin: bool,
    stdout_fd: Option<OwnedFd>,
    stderr_fd: StderrDest,
) -> ! {
    panic::set_hook(Box::new(|info| {
        eprintln!(
            "Chariot runtime (child process) panic `{}`",
            info.payload_as_str().unwrap_or("no message")
        );
        exit(1);
    }));

    let euid = geteuid();
    let egid = getegid();

    unshare(CloneFlags::CLONE_NEWUSER | CloneFlags::CLONE_NEWPID).expect("unshare user and pid failed");

    write("/proc/self/setgroups", "deny").expect("setgroups write failed");
    write("/proc/self/gid_map", format!("{} {} 1", gid, egid)).expect("gid_map write failed");
    write("/proc/self/uid_map", format!("{} {} 1", uid, euid)).expect("uid_map write failed");

    setgid(gid).expect("setgid failed");
    setuid(uid).expect("setuid failed");

    let fork_result = unsafe { fork() }.expect("init process fork failed");
    match fork_result {
        ForkResult::Parent { child: child_pid } => {
            let status = waitpid(child_pid, None).expect("waitpid failed");

            if let Some(code) = exit_code(status) {
                exit(code);
            }

            panic!("waitpid returned invalid wait status");
        }
        ForkResult::Child => init(rootfs_path, network_isolation, cwd, mounts, command, pipe_stdin, stdout_fd, stderr_fd),
    }
}

fn init(
    rootfs_path: impl AsRef<Path>,
    network_isolation: bool,
    cwd: &Path,
    mounts: Vec<&Mount>,
    command: &Command,
    pipe_stdin: bool,
    stdout_fd: Option<OwnedFd>,
    stderr_fd: StderrDest,
) -> ! {
    panic::set_hook(Box::new(|info| {
        eprintln!("Chariot runtime (init process) panic `{}`", info.payload_as_str().unwrap_or("no message"));
        exit(1);
    }));

    unshare(CloneFlags::CLONE_NEWNS).expect("unshare mounts failed");
    if network_isolation {
        unshare(CloneFlags::CLONE_NEWNET).expect("unshare network failed");
    }

    mount(None::<&str>, "/", None::<&str>, MsFlags::MS_REC | MsFlags::MS_PRIVATE, None::<&str>).expect("private mount of `/` failed");

    // Helpers
    let relative_rootfs_path = |path: &Path| -> PathBuf {
        let mut rootfs_relative_path = rootfs_path.as_ref().to_path_buf();

        for component in path.components() {
            match component {
                Component::Prefix(_) | Component::RootDir | Component::CurDir => {}
                Component::ParentDir => rootfs_relative_path.push(Component::ParentDir),
                Component::Normal(component) => rootfs_relative_path.push(component),
            }
        }

        rootfs_relative_path
    };

    let ensure_mountpoint = |mount: &Mount| {
        let is_file = match mount.kind {
            MountKind::Bind { is_file, .. } => is_file,
            _ => false,
        };

        let path = relative_rootfs_path(&mount.dest);
        match metadata(&path) {
            Ok(meta) => match (is_file, meta.is_dir()) {
                (true, true) => remove_dir(&path).expect("prepare_mount failed: remove_dir failed"),
                (false, false) => remove_file(&path).expect("prepare_mount failed: remove_file failed"),
                _ => return,
            },
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => panic!("prepare_mount failed: metadata failed: {err}"),
        }

        if is_file {
            if let Some(parent) = path.parent() {
                create_dir_all(parent).expect("prepare_mount failed: parent creation failed");
            }
            File::create(&path).expect("prepare_mount failed: file creation failed");
        } else {
            create_dir_all(&path).expect("prepare_mount failed: dir creation failed");
        }
    };

    let do_mount = |mount_config: &Mount| {
        let dest_path = relative_rootfs_path(&mount_config.dest);
        match &mount_config.kind {
            MountKind::Bind { from, read_only, .. } => {
                mount(Some(from), &dest_path, None::<&str>, MsFlags::MS_BIND | MsFlags::MS_REC, None::<&str>).expect("configured bind mount failed");
                if *read_only {
                    mount(
                        None::<&str>,
                        &dest_path,
                        None::<&str>,
                        MsFlags::MS_BIND | MsFlags::MS_REMOUNT | MsFlags::MS_RDONLY,
                        None::<&str>,
                    )
                    .expect("configured bind mount failed (readonly remount)");
                }
            }
            MountKind::Remount { readonly } => {
                let mut flags = MsFlags::MS_BIND | MsFlags::MS_REMOUNT;
                if *readonly {
                    flags |= MsFlags::MS_RDONLY;
                }

                mount(None::<&str>, &relative_rootfs_path(&mount_config.dest), None::<&str>, flags, None::<&str>).expect("configured remount failed");
            }
            MountKind::FS { fstype } => {
                mount(None::<&str>, &dest_path, Some(fstype.as_str()), MsFlags::empty(), None::<&str>).expect("configured fs mount failed");
            }
            MountKind::OverlayFS(overlay) => {
                mount(
                    None::<&str>,
                    &dest_path,
                    Some("overlay"),
                    MsFlags::empty(),
                    Some(overlay.data_string().as_os_str()),
                )
                .expect("configured overlayfs mount failed");
            }
        }
    };

    // Create mounts
    for mount in &mounts {
        ensure_mountpoint(mount);
        do_mount(mount);
    }

    // Enter rootfs
    chdir(rootfs_path.as_ref()).expect("rootfs chdir failed");
    pivot_root(".", ".").expect("pivot_root failed");
    umount2(".", MntFlags::MNT_DETACH).expect("old root unmount failed");
    chdir(&Path::new("/").join(cwd)).expect("cwd chdir failed");

    // Run program
    match unsafe { fork() }.expect("program fork failed") {
        ForkResult::Parent { child: child_pid } => {
            let status = waitpid(child_pid, None).expect("waitpid failed");

            if let Some(code) = exit_code(status) {
                exit(code);
            }

            panic!("waitpid returned invalid wait status");
        }
        ForkResult::Child => program(command, pipe_stdin, stdout_fd, stderr_fd),
    };
}

fn program(command: &Command, pipe_stdin: bool, stdout_fd: Option<OwnedFd>, stderr_fd: StderrDest) -> ! {
    panic::set_hook(Box::new(|info| {
        eprintln!(
            "Chariot runtime (program process) panic `{}`",
            info.payload_as_str().unwrap_or("no message")
        );
        exit(1);
    }));

    if !pipe_stdin {
        let dev_null = File::options().read(true).open("/dev/null").expect("open /dev/null failed");
        dup2_stdin(dev_null.as_fd()).expect("dup2 stdin failed");
    }

    match &stdout_fd {
        Some(fd) => dup2_stdout(fd.as_fd()).expect("dup2 stdout failed"),
        None => {
            let dev_null = File::options().write(true).open("/dev/null").expect("open /dev/null failed");
            dup2_stdout(dev_null.as_fd()).expect("dup2 stdout failed");
        }
    }

    match stderr_fd {
        StderrDest::Pipe(fd) => dup2_stderr(fd.as_fd()).expect("dup2 stderr failed"),
        StderrDest::MergeWithStdout => {
            let fd = stdout_fd.as_ref().expect("stderr merge requested without a stdout pipe");
            dup2_stderr(fd.as_fd()).expect("dup2 stderr failed");
        }
        StderrDest::Null => {
            let dev_null = File::options().write(true).open("/dev/null").expect("open /dev/null failed");
            dup2_stderr(dev_null.as_fd()).expect("dup2 stderr failed");
        }
    }

    let errno = command.exec();
    panic!("error while executing program: {errno}");
}
