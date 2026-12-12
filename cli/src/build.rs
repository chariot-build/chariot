use std::{
    collections::{BTreeSet, HashMap, HashSet},
    io::{Write, stderr},
    sync::Arc,
};

use anyhow::{Context, Result, bail};
use chariot_core::{
    CoreContext,
    config::{
        Config,
        package::{Package, PackagePlatform},
        source::Source,
    },
    executor::{BuildManager, FailureMode},
    graph::BuildGraphBuilder,
    jobserver::JobServer,
    tracer::Tracer,
    workdir::WorkDirectory,
};
use chariot_rootfs::{CachedPkgSet, DEFAULT_MANIFESTS_URL, ManifestFetchSpec, PkgSet, RootFS, RootFSGetError, RootFSInitError};
use chariot_util::fs::force_rm_contents;
use dialoguer::Confirm;
use log::warn;

use crate::{
    args::CommonBuildOptions,
    cache::Cache,
    cli_config::CliConfig,
    config::{ResolvedProfile, resolve_profile},
    terminal::Terminal,
};

pub fn find_package<'a>(config: &'a Config, platform: PackagePlatform, name: &str) -> Result<&'a Arc<Package>> {
    config
        .packages
        .iter()
        .find(|pkg| pkg.platform == platform && pkg.name == name)
        .with_context(|| format!("Could not find {} package `{}`", platform.to_string(), name))
}

pub fn run_build<'a>(
    ctx: &'a CoreContext,
    tracer: Arc<dyn Tracer>,
    root_packages: &[&Arc<Package>],
    root_sources: &[&Arc<Source>],
    failure_mode: FailureMode,
) -> Result<BuildManager<'a>> {
    let mut builder = BuildGraphBuilder::new();
    for &pkg in root_packages {
        builder.add_root_package(pkg);
    }
    for &source in root_sources {
        builder.add_root_source(source);
    }
    let graph = builder.finish();

    let manager = BuildManager::new(ctx, graph, tracer);
    let report = manager.execute(failure_mode);
    if !report.is_success() {
        bail!(
            "build failed: {} task(s) failed, {} skipped (see above for details)",
            report.failed.len(),
            report.skipped.len()
        );
    }

    Ok(manager)
}

pub fn prepare_build(
    cache: &Cache,
    build_opts: CommonBuildOptions,
    local_config: &CliConfig,
    terminal: Option<&Arc<Terminal>>,
) -> Result<(CoreContext, Config, WorkDirectory)> {
    let ResolvedProfile {
        workdir_parent,
        local_sources_workdir,
        base_config,
        config,
    } = resolve_profile(cache, build_opts.config_opts, local_config)?;

    let existing_rootfs = match RootFS::get(&build_opts.rootfs) {
        Err(RootFSGetError::RootFSVersionMismatch { expected, found }) => {
            warn!("Rootfs version `{found}` is outdated (expected `{expected}`), reinitializing");
            None
        }
        result => result.context("Failed to get rootfs")?,
    };

    let rootfs = Arc::new(match existing_rootfs {
        None => {
            let (bar, writer): (Option<usize>, &mut dyn Write) = match terminal {
                Some(terminal) => {
                    let bar = terminal.add_bar(format!("Initializing rootfs `{}`", base_config.rootfs.version));

                    terminal.set_bar_message(bar, "Downloading...");

                    (Some(bar), &mut terminal.get_bar_writer(bar))
                }
                None => (None, &mut stderr()),
            };

            let manifest_spec = ManifestFetchSpec {
                url: base_config.rootfs.url.unwrap_or(String::from(DEFAULT_MANIFESTS_URL)),
                version: base_config.rootfs.version.clone(),
                hash: base_config.rootfs.hash.clone(),
            };
            let rootfs = match RootFS::init(&build_opts.rootfs, &manifest_spec, writer) {
                Err(RootFSInitError::NotEmpty(path)) => {
                    if let Some(terminal) = terminal
                        && let Some(bar) = bar
                    {
                        terminal.remove_bar(bar);
                    }

                    let ok = Confirm::new()
                            .default(false)
                            .with_prompt(format!("RootFS is not empty. It must be wiped before RootFS can be initialized. Proceed? (BEWARE THIS WILL DELETE EVERYTHING IN `{}`)", path.display()))
                            .interact()?;

                    if !ok {
                        bail!("Failed to initialize rootfs. The directory is not empty.");
                    }

                    force_rm_contents(path, None).context("Failed to wipe rootfs directory")?;

                    let (bar, writer): (Option<usize>, &mut dyn Write) = match terminal {
                        Some(terminal) => {
                            let bar = terminal.add_bar(format!("Initializing rootfs `{}`", base_config.rootfs.version));

                            terminal.set_bar_message(bar, "Downloading...");

                            (Some(bar), &mut terminal.get_bar_writer(bar))
                        }
                        None => (None, &mut stderr()),
                    };

                    let result = RootFS::init(&build_opts.rootfs, &manifest_spec, writer);

                    if let Some(terminal) = terminal
                        && let Some(bar) = bar
                    {
                        terminal.remove_bar(bar);
                    }

                    result
                }
                result => {
                    if let Some(terminal) = terminal
                        && let Some(bar) = bar
                    {
                        terminal.remove_bar(bar);
                    }

                    result
                }
            }.context("Failed to initialize rootfs")?;

            rootfs
        }
        Some(rootfs) => {
            let hash = &rootfs.get_manifest_spec().hash;
            let version = &rootfs.get_manifest_spec().version;

            let version_match = version == &base_config.rootfs.version;
            let hash_match = hash == &base_config.rootfs.hash;

            if !version_match && !hash_match {
                bail!(
                    "Rootfs manifest version mismatch (current `{}`, wanted `{}). Delete current rootfs at convenience",
                    hash,
                    base_config.rootfs.hash
                );
            }

            if !version_match {
                warn!("Suspicious rootfs, version mismatch but hashes match")
            }

            if !hash_match {
                bail!("Rootfs hash mismatch, expected `{}`, got `{}`", base_config.rootfs.hash, hash);
            }

            rootfs
        }
    });

    let store = Arc::new(cache.open_store()?);
    let ledger = Arc::new(cache.open_ledger()?);
    let build_cache = Arc::new(cache.open_build_cache()?);

    let mut binary_to_pkgset: HashMap<&str, Option<Arc<CachedPkgSet>>> = HashMap::new();
    for binary in ["bsdtar", "unzip", "git", "patch", "sha256sum", "wget"] {
        let Some(pkg) = rootfs.lookup_package_of_binary(binary) else {
            bail!("This rootfs manifest is missing a required package mapping for the `{}` binary", binary);
        };

        let (bar, writer): (Option<usize>, &mut dyn Write) = match terminal {
            Some(terminal) => {
                let bar = terminal.add_bar(format!("Fetching {} package set", pkg));
                (Some(bar), &mut terminal.get_bar_writer(bar))
            }
            None => (None, &mut stderr()),
        };

        binary_to_pkgset.insert(
            binary,
            CachedPkgSet::get(&rootfs, PkgSet::new(None, &BTreeSet::from([pkg])).as_ref(), writer)?,
        );

        if let Some(terminal) = terminal
            && let Some(bar) = bar
        {
            terminal.remove_bar(bar);
        }
    }

    let mut build_cache_enabled = HashSet::new();
    for (platform, name, pkg) in local_config
        .pkgs
        .iter()
        .map(|(name, pkg)| (PackagePlatform::Target, name, pkg))
        .chain(local_config.tools.iter().map(|(name, tool)| (PackagePlatform::Host, name, tool)))
    {
        if pkg.enable_build_cache {
            build_cache_enabled.insert((platform, name.clone()));
        }
    }

    let jobserver = JobServer::create(&workdir_parent, build_opts.parallelism).context("Failed to create jobserver")?;

    let ctx = CoreContext {
        build_cache_enabled,
        parallelism: build_opts.parallelism,
        jobserver,
        bsdtar_pkgset: binary_to_pkgset.remove("bsdtar").unwrap(),
        unzip_pkgset: binary_to_pkgset.remove("unzip").unwrap(),
        git_pkgset: binary_to_pkgset.remove("git").unwrap(),
        patch_pkgset: binary_to_pkgset.remove("patch").unwrap(),
        sha256sum_pkgset: binary_to_pkgset.remove("sha256sum").unwrap(),
        wget_pkgset: binary_to_pkgset.remove("wget").unwrap(),
        store,
        ledger,
        workdir_parent,
        build_cache,
        rootfs,
    };

    Ok((ctx, config, local_sources_workdir))
}
