use anyhow::Result;
use chariot_core::config::package::PackagePlatform;

use crate::{
    args::BuildOptions,
    build::{find_package, prepare_build, run_build},
    cache::{Cache, prune_store_and_ledger},
    cli_config::CliConfig,
    reporter::Reporter,
};

pub fn run(build_opts: BuildOptions, local_config: &CliConfig) -> Result<()> {
    let cache = Cache::get(&build_opts.common_build_opts.config_opts.cache)?;
    let (reporter, render_handle) = Reporter::new(build_opts.common_build_opts.simple_output, cache.logs().start_run());

    let mode = build_opts.execution_opts.failure_mode();
    let (ctx, config, _local_sources_workdir) = prepare_build(&cache, build_opts.common_build_opts, local_config, &reporter)?;

    let platform = if build_opts.tool {
        PackagePlatform::Host
    } else {
        PackagePlatform::Target
    };
    let mut selected_packages = Vec::new();
    for name in &build_opts.packages {
        selected_packages.push(find_package(&config, platform, name)?);
    }

    if let Err(err) = run_build(&ctx, reporter, &selected_packages, &[], mode) {
        drop(render_handle);
        return Err(err);
    }

    if !local_config.disable_pruning {
        let live_hashes = cache.1.all_cached_hashes()?;
        prune_store_and_ledger(&ctx.store, &ctx.ledger, &live_hashes)?;
        cache.prune_logs(&local_config.logs)?;
        ctx.build_cache.prune(&cache.1.all_cached_packages()?)?;
    }

    Ok(())
}
