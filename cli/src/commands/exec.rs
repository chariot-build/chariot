use std::{
    collections::BTreeSet,
    io::{stderr, stdout},
    path::PathBuf,
};

use anyhow::{Context, Result};
use chariot_core::{
    bash_command,
    buildcache::BuildDirectory,
    config::package::PackagePlatform,
    execenv::{EXECENV_BUILD_DIRECTORY_PATH, ExecEnv, ExecEnvSpec, build_dir_mount},
    workdir::WorkDirectory,
};
use chariot_rootfs::StderrTarget;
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

    let packages = exec_options
        .pkg
        .iter()
        .map(|name| find_package(&config, PackagePlatform::Target, name))
        .collect::<Result<Vec<_>>>()?;

    let tools = exec_options
        .tool
        .iter()
        .map(|name| find_package(&config, PackagePlatform::Host, name))
        .collect::<Result<Vec<_>>>()?;

    let build_env_pkg = exec_options
        .build_env
        .as_deref()
        .map(|name| find_package(&config, PackagePlatform::Target, name).with_context(|| format!("Failed to resolve build_env package `{}`", name)))
        .transpose()?;

    let native_pkgs: BTreeSet<String> = exec_options.native_pkg.iter().cloned().collect();

    let manager = match run_build(
        &ctx,
        reporter.clone(),
        &packages.iter().chain(tools.iter()).copied().collect::<Vec<_>>(),
        build_env_pkg.as_slice(),
        mode,
    ) {
        Ok(manager) => manager,
        Err(err) => {
            drop(render_handle);
            return Err(err);
        }
    };

    let mut spec = match build_env_pkg {
        Some(pkg) => ExecEnvSpec::package(pkg, manager.package_inputs(pkg)),
        None => ExecEnvSpec::default(),
    };
    spec.native_packages.push(&native_pkgs);
    spec.inputs
        .target_packages
        .extend(packages.iter().map(|&pkg| (pkg.as_ref(), manager.package_install_paths(pkg))));
    spec.inputs
        .host_tools
        .extend(tools.iter().map(|&pkg| (pkg.as_ref(), manager.package_install_paths(pkg))));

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
            ExecEnv::assemble(&ctx, &spec, None, Some(mountpoint_overlay), &|hash| reporter.pkgset(id, hash), |key| {
                reporter.depset(id, key)
            })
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
        && !mounts.iter().any(|mount| mount.dest == *EXECENV_BUILD_DIRECTORY_PATH)
    {
        let build_dir = BuildDirectory::get_ro(&ctx.build_cache, pkg.platform, pkg.get_arch(), &pkg.name)
            .with_context(|| format!("Failed to get build directory for build_env package `{}`", pkg.name))?;

        mounts.push(build_dir_mount(&build_dir));

        _build_directories.push(build_dir);
    }

    let environment = exec_options
        .env_var
        .iter()
        .map(|(var, value)| (var.as_str(), value.as_str()))
        .collect::<Vec<_>>();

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
