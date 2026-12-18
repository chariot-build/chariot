use std::{
    collections::{BTreeSet, HashMap},
    io::{stderr, stdout},
    path::PathBuf,
    sync::Arc,
};

use anyhow::{Context, Result};
use chariot_core::{
    bash_command,
    buildcache::BuildDirectory,
    config::{
        package::{Package, PackagePlatform},
        source::Source,
    },
    execenv::ExecEnv,
    package::PACKAGE_BUILD_DIR,
    workdir::WorkDirectory,
};
use chariot_rootfs::{CachedPkgSet, PkgSet, StderrTarget};
use chariot_runtime::{Mount, MountKind, OverlayUpperDirectory};
use chariot_util::fs::make_path;

use crate::{
    args::ExecOptions,
    build::{find_package, prepare_build, run_build},
    cache::Cache,
    cli_config::CliConfig,
    reporter::{Activity, Reporter},
};

pub fn run(exec_options: ExecOptions, local_config: &CliConfig) -> Result<()> {
    let cache = Cache::get(&exec_options.common_build_opts.config_opts.cache)?;
    let (reporter, render_handle) = Reporter::new(exec_options.common_build_opts.simple_output, cache.logs().start_run());

    let mode = exec_options.execution_opts.failure_mode();
    let (ctx, config, _local_sources_workdir) = prepare_build(&cache, exec_options.common_build_opts, local_config, &reporter)?;

    let mut packages = exec_options
        .pkg
        .iter()
        .map(|name| find_package(&config, PackagePlatform::Target, name))
        .collect::<Result<Vec<_>>>()?;

    let mut tools = exec_options
        .tool
        .iter()
        .map(|name| find_package(&config, PackagePlatform::Host, name))
        .collect::<Result<Vec<_>>>()?;

    let build_env_pkg = exec_options
        .build_env
        .as_deref()
        .map(|name| find_package(&config, PackagePlatform::Target, name).with_context(|| format!("Failed to resolve build_env package `{}`", name)))
        .transpose()?;

    let native_pkgs: BTreeSet<String> = exec_options
        .native_pkg
        .iter()
        .cloned()
        .chain(build_env_pkg.iter().flat_map(|pkg| pkg.dependencies.native.iter().cloned()))
        .collect();

    let pkgset = reporter.activity(
        Activity {
            label: String::from("exec environment package set"),
            log: None,
        },
        |id| CachedPkgSet::get(&ctx.rootfs, PkgSet::new(None, &native_pkgs).as_deref(), &|hash| reporter.pkgset(id, hash)),
    )?;

    if let Some(pkg) = build_env_pkg {
        for dep in &pkg.dependencies.packages {
            packages.push(dep);
        }
        for dep in &pkg.dependencies.tools {
            tools.push(dep);
        }
    }

    let source_deps: Vec<&Arc<Source>> = build_env_pkg
        .map(|pkg| pkg.dependencies.sources.iter().chain(pkg.source.as_ref()).collect())
        .unwrap_or_default();

    let manager = match run_build(
        &ctx,
        reporter.clone(),
        &packages.iter().chain(tools.iter()).copied().collect::<Vec<_>>(),
        &source_deps,
        mode,
    ) {
        Ok(manager) => manager,
        Err(err) => {
            drop(render_handle);
            return Err(err);
        }
    };

    let target_packages: Vec<(&Package, Vec<PathBuf>)> = packages.iter().map(|&pkg| (pkg.as_ref(), manager.package_install_paths(pkg))).collect();
    let host_tools: Vec<(&Package, Vec<PathBuf>)> = tools.iter().map(|&pkg| (pkg.as_ref(), manager.package_install_paths(pkg))).collect();
    let sources: Vec<(&Source, Vec<PathBuf>)> = source_deps.iter().map(|source| (source.as_ref(), manager.source_paths(source))).collect();
    let source = build_env_pkg
        .map(|pkg| pkg.source.as_ref().map(|source| (source.as_ref(), manager.source_paths(source))))
        .flatten();

    let mountpoint_overlay_workdir = WorkDirectory::create(&ctx.workdir_parent)?;
    let mountpoint_overlay_overlay_path = mountpoint_overlay_workdir.path().join("mountpoint_overlay");
    let mountpoint_overlay_work_path = mountpoint_overlay_workdir.path().join("work");
    make_path(&mountpoint_overlay_overlay_path)?;
    make_path(&mountpoint_overlay_work_path)?;
    let mountpoint_overlay = OverlayUpperDirectory {
        upper_directory: mountpoint_overlay_overlay_path,
        work_directory: mountpoint_overlay_work_path,
    };

    let exec_env = reporter.activity(
        Activity {
            label: String::from("exec environment"),
            log: None,
        },
        |id| {
            ExecEnv::assemble(
                &ctx,
                |key| reporter.depset(id, key),
                None,
                pkgset,
                source,
                &sources,
                &target_packages,
                &host_tools,
                false,
                Some(mountpoint_overlay),
            )
        },
    )?;

    let mut mounts = exec_options
        .mount
        .into_iter()
        .map(|(from, to, read_only, is_file)| Mount {
            dest: PathBuf::from(to),
            kind: MountKind::Bind {
                from: PathBuf::from(from),
                read_only,
                is_file,
            },
        })
        .collect::<Vec<_>>();

    let mut _build_directories = Vec::new();
    for (dest, pkg_name) in exec_options.build_dir {
        let build_dir = BuildDirectory::get_ro(&ctx.build_cache, PackagePlatform::Target, &config.global_env.target_arch, &pkg_name)
            .with_context(|| format!("Failed to get build directory for package `{}`", pkg_name))?;

        mounts.push(Mount {
            dest: PathBuf::from(dest),
            kind: MountKind::Bind {
                from: build_dir.path(),
                read_only: true,
                is_file: false,
            },
        });

        _build_directories.push(build_dir);
    }

    if let Some(pkg) = build_env_pkg
        && !mounts.iter().any(|mount| mount.dest == PathBuf::from(PACKAGE_BUILD_DIR))
    {
        let build_dir = BuildDirectory::get_ro(&ctx.build_cache, pkg.platform, pkg.get_arch(), &pkg.name)
            .with_context(|| format!("Failed to get build directory for build_env package `{}`", pkg.name))?;

        mounts.push(Mount {
            dest: PathBuf::from(PACKAGE_BUILD_DIR),
            kind: MountKind::Bind {
                from: build_dir.path(),
                read_only: true,
                is_file: false,
            },
        });

        _build_directories.push(build_dir);
    }

    let environment: HashMap<&str, &str> = build_env_pkg
        .into_iter()
        .flat_map(|pkg| {
            pkg.global_env
                .global_environment_variables
                .iter()
                .chain(&pkg.environment_variables)
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .chain([("BUILD_DIR", PACKAGE_BUILD_DIR), ("PREFIX", pkg.get_prefix()), ("ARCH", pkg.get_arch())])
        })
        .chain(exec_options.env_var.iter().map(|(var, value)| (var.as_str(), value.as_str())))
        .collect();

    drop(render_handle);

    let mut stderr_handle = stderr();
    let mut stdout_handle = stdout();
    exec_env.exec(
        exec_options.cwd,
        mounts.iter().collect(),
        &environment,
        exec_options.isolate_network,
        exec_options.stdin,
        match exec_options.no_stdout {
            true => None,
            false => Some(&mut stdout_handle),
        },
        match exec_options.no_stderr {
            true => StderrTarget::Discard,
            false => StderrTarget::Capture(&mut stderr_handle),
        },
        bash_command(&exec_options.command),
    )?;

    Ok(())
}
