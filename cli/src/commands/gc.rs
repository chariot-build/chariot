use std::io::stdout;

use anyhow::{Context, Result};
use chariot_core::{collect_all_hashes, workdir::WorkDirectory};
use chariot_rootfs::{RootFS, RootFSGetError};

use crate::{
    args::{GcOptions, PurgeOptions},
    cache::Cache,
    cli_config::CliConfig,
    config::{load_profile_config, read_project_config_and_dir},
    gc::{GcPlan, GcReport, PurgeTargets, collect_cache, collect_profiles, collect_rootfs},
};

pub fn run_gc(options: GcOptions, local_config: &CliConfig) -> Result<()> {
    let GcOptions {
        cache: cache_path,
        rootfs: rootfs_path,
        project_config: project_config_path,
    } = options;

    let plan = GcPlan::from_config(&local_config.gc);
    let mut report = GcReport::default();

    let cache = Cache::get(&cache_path)?;
    collect_profiles(&plan, &cache, &mut report)?;
    refresh_profiles(&cache, &project_config_path, local_config)?;
    collect_cache(&plan, &cache, &mut report)?;

    if let Some(rootfs) = open_rootfs(&rootfs_path)? {
        collect_rootfs(&plan, &rootfs, &mut stdout(), &mut report)?;
    }

    report.print();
    Ok(())
}

pub fn run_purge(options: PurgeOptions) -> Result<()> {
    let PurgeOptions {
        cache: cache_path,
        rootfs: rootfs_path,
        profiles,
        store,
        build_dirs,
        logs,
        depsets,
        pkgsets,
        package_cache,
    } = options;

    let all = !(profiles || store || build_dirs || logs || depsets || pkgsets || package_cache);
    let plan = GcPlan::purge(PurgeTargets {
        profiles: all || profiles,
        store: all || store,
        build_dirs: all || build_dirs,
        logs: all || logs,
        depsets: all || depsets,
        pkgsets: all || pkgsets,
        package_cache: all || package_cache,
    });
    let mut report = GcReport::default();

    if plan.touches_cache() {
        let cache = Cache::get(&cache_path)?;
        collect_profiles(&plan, &cache, &mut report)?;
        collect_cache(&plan, &cache, &mut report)?;
    }

    if plan.touches_rootfs()
        && let Some(rootfs) = open_rootfs(&rootfs_path)?
    {
        collect_rootfs(&plan, &rootfs, &mut stdout(), &mut report)?;
    }

    report.print();
    Ok(())
}

fn open_rootfs(path: &std::path::Path) -> Result<Option<RootFS>> {
    match RootFS::get(path) {
        Ok(Some(rootfs)) => Ok(Some(rootfs)),
        Ok(None) => {
            println!("no intact rootfs found at {}, skipping", path.display());
            Ok(None)
        }
        Err(RootFSGetError::RootFSVersionMismatch { expected, found }) => {
            println!(
                "rootfs at {} is outdated (version `{found}`, expected `{expected}`), skipping",
                path.display()
            );
            Ok(None)
        }
        Err(err) => Err(err).context("Failed to get rootfs"),
    }
}

fn refresh_profiles(cache: &Cache, project_config_path: &std::path::Path, local_config: &CliConfig) -> Result<()> {
    let workdir_parent = cache.open_workdir_parent()?;
    let local_sources_workdir = WorkDirectory::create(&workdir_parent)?;

    let (project_config, config_dir) = read_project_config_and_dir(project_config_path)?;

    for (arch, options) in cache.1.all_cached_profiles()? {
        let config = load_profile_config(
            &project_config,
            &config_dir,
            arch.clone(),
            options.clone(),
            local_sources_workdir.path(),
            local_config.get_source_overrides(),
        )?;

        let hashes = collect_all_hashes(&config)
            .into_iter()
            .map(|(cat, hash)| (cat.to_string(), hash))
            .collect();
        let packages = config.packages.iter().map(|pkg| (pkg.platform, pkg.name.as_str())).collect();
        cache
            .1
            .cache_profile(false, false, &arch, &options.iter().collect(), &hashes, &packages)?;
    }

    Ok(())
}
