use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    hash::{Hash, Hasher},
    io::Write,
    iter,
    path::{Path, PathBuf},
    sync::Arc,
};

use chariot_rootfs::{CachedPkgSet, GetPkgSetError, PkgSet, RootFSExecError};
use chariot_runtime::{Mount, MountKind, Overlay, OverlayUpperDirectory, StderrTarget};
use chariot_util::{fs::FileSystemError, hash::hash_directory};
use thiserror::Error;
use xxhash_rust::xxh3::Xxh3;

use crate::{
    CoreContext, HOST_ARCH,
    buildcache::BuildDirectory,
    config::{
        Dependencies, GlobalEnvironment,
        package::{Package, PackagePlatform},
        source::{Source, SourcePrepare},
    },
    depset::{DepSet, DepSetError, DepSetRoot, DepSetSpec},
    xbps::{InstallablePackage, XBPSPackageInstallError, install_packages},
};

pub const EXECENV_BUILD_DIRECTORY_PATH: &str = "/chariot/build";
pub const EXECENV_SOURCE_DIRECTORY_PATH: &str = "/chariot/source";
pub const EXECENV_SOURCES_DIRECTORY_PATH: &str = "/chariot/sources";
pub const EXECENV_SYSROOT_DIRECTORY_PATH: &str = "/chariot/sysroot";
pub const EXECENV_JOBSERVER_PATH: &str = "/chariot/jobserver";
pub const EXECENV_SOURCE_DATE_EPOCH: i64 = 315532800;

#[derive(Debug, Error)]
pub enum CreateExecEnvError {
    #[error(transparent)]
    FileSystem(#[from] FileSystemError),

    #[error(transparent)]
    GetPkgSet(#[from] GetPkgSetError),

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

pub fn build_dir_mount(build_dir: &BuildDirectory) -> Mount {
    Mount {
        dest: PathBuf::from(EXECENV_BUILD_DIRECTORY_PATH),
        kind: MountKind::Bind {
            from: build_dir.path(),
            read_only: !build_dir.is_writable(),
            is_file: false,
        },
    }
}

#[derive(Default)]
pub struct ExecEnvInputs<'a> {
    pub source: Option<(&'a Source, Vec<PathBuf>)>,
    pub sources: Vec<(&'a Source, Vec<PathBuf>)>,
    pub target_packages: Vec<(&'a Package, Vec<PathBuf>)>,
    pub host_tools: Vec<(&'a Package, Vec<PathBuf>)>,
}

#[derive(Default)]
pub struct ExecEnvSpec<'a> {
    pub native_packages: Vec<&'a BTreeSet<String>>,
    pub inputs: ExecEnvInputs<'a>,
    pub environment: HashMap<&'a str, &'a str>,
}

impl<'a> ExecEnvSpec<'a> {
    pub fn package(package: &'a Package, inputs: ExecEnvInputs<'a>) -> Self {
        let mut spec = Self::recipe(&package.global_env, &package.dependencies, &package.environment_variables, inputs);
        spec.environment.extend([
            ("BUILD_DIR", EXECENV_BUILD_DIRECTORY_PATH),
            ("PREFIX", package.get_prefix()),
            ("ARCH", package.get_arch()),
        ]);
        spec
    }

    pub fn prepare(prepare: &'a SourcePrepare, inputs: ExecEnvInputs<'a>) -> Self {
        Self::recipe(&prepare.global_env, &prepare.dependencies, &prepare.environment_variables, inputs)
    }

    fn recipe(
        global_env: &'a GlobalEnvironment,
        dependencies: &'a Dependencies,
        environment_variables: &'a BTreeMap<String, String>,
        inputs: ExecEnvInputs<'a>,
    ) -> Self {
        Self {
            native_packages: vec![&global_env.global_native_packages, &dependencies.native],
            inputs,
            environment: global_env
                .global_environment_variables
                .iter()
                .chain(environment_variables)
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect(),
        }
    }
}

pub struct ExecEnv<'a> {
    ctx: &'a CoreContext,
    pkgset: Option<Arc<CachedPkgSet>>,
    source: Option<Vec<PathBuf>>,
    sources: HashMap<String, Vec<PathBuf>>,
    sysroot: Option<DepSet>,
    tool_overlay: Option<DepSet>,
    environment: HashMap<&'a str, &'a str>,
    root_rw_overlay: Option<OverlayUpperDirectory>,
}

impl<'a> ExecEnv<'a> {
    pub fn assemble(
        ctx: &'a CoreContext,
        spec: &ExecEnvSpec<'a>,
        depset_root: Option<DepSetRoot>,
        root_rw_overlay: Option<OverlayUpperDirectory>,
        pkgset_logger: &dyn Fn(u128) -> Box<dyn Write>,
        mut install_logger: impl FnMut(u128) -> Box<dyn Write>,
    ) -> Result<ExecEnv<'a>, CreateExecEnvError> {
        let inputs = &spec.inputs;

        let pkgset = CachedPkgSet::get(
            &ctx.rootfs,
            spec.native_packages
                .iter()
                .fold(None, |base, packages| PkgSet::new(base, *packages))
                .as_deref(),
            pkgset_logger,
        )?;

        let sysroot = match inputs.target_packages.first() {
            None => None,
            Some((first, _)) => Some(get_depset(
                ctx,
                PackagePlatform::Target,
                first.get_arch(),
                None,
                &inputs.target_packages,
                depset_root,
                &mut install_logger,
            )?),
        };

        let tool_overlay = match inputs.host_tools.is_empty() {
            true => None,
            false => Some(get_depset(
                ctx,
                PackagePlatform::Host,
                HOST_ARCH,
                pkgset.as_deref(),
                &inputs.host_tools,
                depset_root,
                &mut install_logger,
            )?),
        };

        Ok(Self {
            ctx,
            pkgset,
            source: inputs.source.as_ref().map(|(_, paths)| paths.clone()),
            sources: inputs
                .sources
                .iter()
                .map(|(source, paths)| (source.name.clone(), paths.clone()))
                .collect(),
            sysroot,
            tool_overlay,
            environment: spec.environment.clone(),
            root_rw_overlay,
        })
    }

    pub fn sysroot(&self) -> Option<&DepSet> {
        self.sysroot.as_ref()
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
        environment: &[(&str, &str)],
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

        let mut final_env = HashMap::from([
            ("SOURCES_DIR", EXECENV_SOURCES_DIRECTORY_PATH),
            ("SYSROOT_DIR", EXECENV_SYSROOT_DIRECTORY_PATH),
            ("PARALLELISM", &parallelism_string),
            ("SOURCE_DATE_EPOCH", &source_date_epoch_string),
            ("MAKEFLAGS", &makeflags_string),
        ]);

        if self.source.is_some() {
            final_env.insert("SOURCE_DIR", EXECENV_SOURCE_DIRECTORY_PATH);
        }

        final_env.extend(self.environment.iter().map(|(k, v)| (*k, *v)));
        final_env.extend(environment.iter().map(|(k, v)| (*k, *v)));

        self.ctx.rootfs.exec(
            cwd,
            &final_mounts,
            &final_env,
            isolate_network,
            stdin,
            stdout,
            stderr,
            args,
            self.pkgset.as_deref(),
            self.root_rw_overlay.is_none(),
            self.root_rw_overlay.clone(),
            match &self.tool_overlay {
                None => Vec::new(),
                Some(depset) => vec![depset.path()],
            },
        )
    }
}
