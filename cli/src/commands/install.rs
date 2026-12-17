use std::{
    io::{sink, stdout},
    path::Path,
};

use anyhow::Result;
use chariot_core::{
    config::package::PackagePlatform,
    xbps::{InstallablePackage, install_packages},
};
use chariot_util::fs::make_path;

use crate::{
    args::InstallOptions,
    build::{find_package, prepare_build, run_build},
    cache::Cache,
    cli_config::CliConfig,
    gc::{GcPlan, collect},
    reporter::Reporter,
};

pub fn run(install_opts: InstallOptions, local_config: &CliConfig) -> Result<()> {
    let cache = Cache::get(&install_opts.common_build_opts.config_opts.cache)?;
    let (reporter, render_handle) = Reporter::new(install_opts.common_build_opts.simple_output, cache.logs().start_run());

    let mode = install_opts.execution_opts.failure_mode();
    let (ctx, config, _local_sources_workdir) = prepare_build(&cache, install_opts.common_build_opts, local_config, &reporter)?;

    let platform = if install_opts.tool {
        PackagePlatform::Host
    } else {
        PackagePlatform::Target
    };
    let mut selected_packages = Vec::new();
    for name in &install_opts.packages {
        selected_packages.push(find_package(&config, platform, name)?);
    }

    let manager = run_build(&ctx, reporter, &selected_packages, &[], mode)?;

    drop(render_handle);

    make_path(&install_opts.dest)?;

    // All selected packages share the requested platform, so they also share an architecture.
    let arch = match selected_packages.first() {
        Some(package) => package.get_arch(),
        None => return Ok(()),
    };
    let installable_packages = selected_packages
        .iter()
        .map(|pkg| InstallablePackage {
            name: &pkg.name,
            version: &pkg.version,
            revision: pkg.revision,
            repo_dirs: manager.package_install_paths(pkg),
        })
        .collect::<Vec<_>>();

    install_packages(
        &ctx,
        None,
        &installable_packages,
        arch,
        Path::new(&install_opts.dest),
        false,
        install_opts.force,
        &mut stdout(),
    )?;

    if local_config.gc.auto() {
        collect(&GcPlan::from_config(&local_config.gc), &cache, &ctx.rootfs, &mut sink())?;
    }

    Ok(())
}
