use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
    io::Write,
    iter,
    path::{Path, PathBuf},
    sync::Arc,
};

use chariot_rootfs::{CachedPkgSet, RootFSExecError};
use chariot_runtime::{Mount, MountKind, Overlay, OverlayUpperDirectory, StderrTarget};
use chariot_util::{fs::FileSystemError, hash::hash_directory};
use thiserror::Error;
use xxhash_rust::xxh3::Xxh3;

use crate::{
    CoreContext, HOST_ARCH,
    config::{
        package::{Package, PackagePlatform},
        source::Source,
    },
    depset::{DepSet, DepSetError, DepSetRoot, DepSetSpec},
    xbps::{InstallablePackage, XBPSPackageInstallError, install_packages},
};

pub const EXECENV_SOURCE_DIRECTORY_PATH: &str = "/chariot/source";
pub const EXECENV_SOURCES_DIRECTORY_PATH: &str = "/chariot/sources";
pub const EXECENV_SYSROOT_DIRECTORY_PATH: &str = "/chariot/sysroot";
pub const EXECENV_JOBSERVER_PATH: &str = "/chariot/jobserver";
pub const EXECENV_SOURCE_DATE_EPOCH: i64 = 315532800;

#[derive(Debug, Error)]
pub enum CreateExecEnvError {
    #[error(transparent)]
    FileSystem(#[from] FileSystemError),

    #[error("Failed to install {} packages `{}`", platform.to_string(), names.join(", "))]
    PackageInstall {
        platform: PackagePlatform,
        names: Vec<String>,
        source: DepSetError<XBPSPackageInstallError>,
    },
}

fn get_depset(
    ctx: &CoreContext,
    platform: PackagePlatform,
    arch: &str,
    pkgset: Option<&CachedPkgSet>,
    packages: &[(&Package, Vec<PathBuf>)],
    root: Option<DepSetRoot>,
    install_logger: &mut impl FnMut(u128) -> Box<dyn Write>,
) -> Result<DepSet, CreateExecEnvError> {
    assert!(packages.iter().all(|(pkg, _)| pkg.platform == platform));

    let mut installable_packages = packages
        .iter()
        .map(|(pkg, paths)| InstallablePackage {
            name: &pkg.name,
            version: &pkg.version,
            revision: pkg.revision,
            repo_dirs: paths.clone(),
        })
        .collect::<Vec<_>>();
    installable_packages.sort_by_key(|pkg| (pkg.name, pkg.version, pkg.revision));

    let key = {
        let mut hasher = Xxh3::new();
        platform.hash(&mut hasher);
        arch.hash(&mut hasher);
        for pkg in &installable_packages {
            pkg.name.hash(&mut hasher);
            pkg.version.hash(&mut hasher);
            pkg.revision.hash(&mut hasher);
            for repo_dir in &pkg.repo_dirs {
                repo_dir.file_name().hash(&mut hasher);
            }
        }
        if platform == PackagePlatform::Host {
            pkgset.map(CachedPkgSet::hash).hash(&mut hasher);
            ctx.rootfs.get_manifest_spec().hash(&mut hasher);
        }
        hasher.digest128()
    };

    let mut members = installable_packages
        .iter()
        .flat_map(|pkg| &pkg.repo_dirs)
        .filter_map(|repo_dir| repo_dir.file_name())
        .map(|name| name.to_string_lossy().to_string())
        .collect::<Vec<_>>();
    members.sort();
    members.dedup();

    let spec = DepSetSpec {
        platform,
        key,
        members,
        root,
    };

    DepSet::get(ctx.depset_cache.as_deref(), &ctx.workdir_parent, spec, |path| {
        install_packages(
            ctx,
            pkgset,
            &installable_packages,
            arch,
            path,
            platform == PackagePlatform::Host,
            false,
            &mut install_logger(key),
        )
    })
    .map_err(|err| CreateExecEnvError::PackageInstall {
        platform,
        names: packages.iter().map(|(pkg, _)| pkg.name.clone()).collect(),
        source: err,
    })
}

pub struct ExecEnv<'a> {
    pub ctx: &'a CoreContext,
    pub pkgset: Option<Arc<CachedPkgSet>>,
    pub source: Option<Vec<PathBuf>>,
    pub sources: HashMap<String, Vec<PathBuf>>,
    pub sysroot: Option<DepSet>,
    pub tool_overlay: Option<DepSet>,
    pub root_readonly: bool,
    pub root_rw_overlay: Option<OverlayUpperDirectory>,
}

impl<'a> ExecEnv<'a> {
    pub fn assemble(
        ctx: &'a CoreContext,
        mut install_logger: impl FnMut(u128) -> Box<dyn Write>,
        depset_root: Option<DepSetRoot>,
        pkgset: Option<Arc<CachedPkgSet>>,
        source: Option<(&Source, Vec<PathBuf>)>,
        sources: &[(&Source, Vec<PathBuf>)],
        target_packages: &[(&Package, Vec<PathBuf>)],
        host_tools: &[(&Package, Vec<PathBuf>)],
        root_readonly: bool,
        root_rw_overlay: Option<OverlayUpperDirectory>,
    ) -> Result<ExecEnv<'a>, CreateExecEnvError> {
        let sysroot = match target_packages.first() {
            None => None,
            Some((first, _)) => Some(get_depset(
                ctx,
                PackagePlatform::Target,
                first.get_arch(),
                None,
                target_packages,
                depset_root,
                &mut install_logger,
            )?),
        };

        let tool_overlay = match host_tools.is_empty() {
            true => None,
            false => Some(get_depset(
                ctx,
                PackagePlatform::Host,
                HOST_ARCH,
                pkgset.as_deref(),
                host_tools,
                depset_root,
                &mut install_logger,
            )?),
        };

        Ok(Self {
            ctx,
            pkgset,
            source: source.map(|(_, paths)| paths.clone()),
            sources: sources.iter().map(|(source, paths)| (source.name.clone(), paths.clone())).collect(),
            sysroot,
            tool_overlay,
            root_readonly,
            root_rw_overlay,
        })
    }

    pub fn compute_deps_hash(&self) -> Result<u128, FileSystemError> {
        let mut hasher = Xxh3::new();

        match &self.source {
            Some(paths) => {
                hasher.write_u8(1);
                for path in paths {
                    hash_directory(path, &mut hasher)?;
                }
            }
            None => hasher.write_u8(0),
        }

        let mut names = self.sources.keys().collect::<Vec<_>>();
        names.sort();
        for name in names {
            name.hash(&mut hasher);
            for path in &self.sources[name] {
                hash_directory(path, &mut hasher)?;
            }
        }

        for depset in [&self.sysroot, &self.tool_overlay] {
            match depset {
                Some(depset) => {
                    hasher.write_u8(1);
                    hasher.write_u128(depset.key());
                }
                None => hasher.write_u8(0),
            }
        }

        Ok(hasher.digest128())
    }

    pub fn exec(
        &self,
        cwd: impl AsRef<Path>,
        mounts: Vec<&Mount>,
        environment: &HashMap<impl AsRef<str>, impl AsRef<str>>,
        isolate_network: bool,
        stdin: bool,
        stdout: Option<&mut dyn Write>,
        stderr: StderrTarget<'_>,
        args: Vec<impl AsRef<str>>,
    ) -> Result<i32, RootFSExecError> {
        let source_mounts = iter::chain(
            self.sources
                .iter()
                .map(|(name, paths)| (PathBuf::from(EXECENV_SOURCES_DIRECTORY_PATH).join(name), paths)),
            self.source.as_ref().map(|paths| (PathBuf::from(EXECENV_SOURCE_DIRECTORY_PATH), paths)),
        )
        .map(|(dest, paths)| Mount {
            dest,
            kind: match paths.len() {
                1 => MountKind::Bind {
                    from: paths[0].clone(),
                    read_only: true,
                    is_file: false,
                },
                _ => MountKind::OverlayFS(Overlay {
                    upper_directory: None,
                    lower_directories: paths.iter().cloned().rev().collect(),
                }),
            },
        })
        .collect::<Vec<_>>();

        let sysroot_mounts = match &self.sysroot {
            Some(sysroot) => vec![Mount {
                dest: PathBuf::from(EXECENV_SYSROOT_DIRECTORY_PATH),
                kind: MountKind::Bind {
                    from: sysroot.path(),
                    read_only: true,
                    is_file: false,
                },
            }],
            None => vec![
                Mount {
                    dest: PathBuf::from(EXECENV_SYSROOT_DIRECTORY_PATH),
                    kind: MountKind::FS {
                        fstype: String::from("tmpfs"),
                    },
                },
                Mount {
                    dest: PathBuf::from(EXECENV_SYSROOT_DIRECTORY_PATH),
                    kind: MountKind::Remount { readonly: true },
                },
            ],
        };

        let jobserver_mount = Mount {
            dest: PathBuf::from(EXECENV_JOBSERVER_PATH),
            kind: MountKind::Bind {
                from: self.ctx.jobserver.path().to_path_buf(),
                read_only: false,
                is_file: true,
            },
        };

        let mountpoint_mount = Mount {
            dest: PathBuf::from("/chariot"),
            kind: MountKind::FS {
                fstype: String::from("tmpfs"),
            },
        };

        let mountpoint_readonly_remount = Mount {
            dest: PathBuf::from("/chariot"),
            kind: MountKind::Remount { readonly: true },
        };

        let mut final_mounts = vec![&mountpoint_mount];
        for source_mount in &source_mounts {
            final_mounts.push(source_mount);
        }
        for sysroot_mount in &sysroot_mounts {
            final_mounts.push(sysroot_mount);
        }
        final_mounts.push(&jobserver_mount);
        for mount in mounts {
            final_mounts.push(mount);
        }
        final_mounts.push(&mountpoint_readonly_remount);

        let parallelism_string = self.ctx.parallelism.to_string();
        let source_date_epoch_string = EXECENV_SOURCE_DATE_EPOCH.to_string();
        let makeflags_string = format!("--jobserver-auth=fifo:{} -j{}", EXECENV_JOBSERVER_PATH, self.ctx.jobserver.total());

        let mut base_env = HashMap::from([
            ("SOURCES_DIR", EXECENV_SOURCES_DIRECTORY_PATH),
            ("SYSROOT_DIR", EXECENV_SYSROOT_DIRECTORY_PATH),
            ("PARALLELISM", &parallelism_string),
            ("SOURCE_DATE_EPOCH", &source_date_epoch_string),
            ("MAKEFLAGS", &makeflags_string),
        ]);

        if self.source.is_some() {
            base_env.insert("SOURCE_DIR", EXECENV_SOURCE_DIRECTORY_PATH);
        }

        self.ctx.rootfs.exec(
            cwd,
            &final_mounts,
            &base_env
                .into_iter()
                .chain(environment.iter().map(|(k, v)| (k.as_ref(), v.as_ref())))
                .collect(),
            isolate_network,
            stdin,
            stdout,
            stderr,
            args,
            self.pkgset.as_deref(),
            self.root_readonly,
            self.root_rw_overlay.clone(),
            match &self.tool_overlay {
                None => Vec::new(),
                Some(depset) => vec![depset.path()],
            },
        )
    }
}
